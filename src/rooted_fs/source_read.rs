//! Operation-owned strict evidence for actual SOURCE byte/preservation reads.
//! Retaining a file descriptor is not retaining a read window: backup and
//! publication must run after their caller has finished and released its read.
use super::*;

// Borrowing avoids an extra FD for synchronous native work. An async reader
// instead moves its file into an owned window shared with its blocking jobs.
enum ReadFile<'a> {
    Borrowed(&'a File),
    Owned(File),
}

impl ReadFile<'_> {
    fn file(&self) -> &File {
        match self {
            Self::Borrowed(file) => file,
            Self::Owned(file) => file,
        }
    }
}

enum ReadBinding {
    Original(crate::engine::domain::SourceReference),
    Input,
}

pub(crate) struct SourceRead<'a> {
    // Strict metadata version captured from the actual opened read handle.
    #[cfg(unix)]
    opening: source_observations::NativeObservation,
    file: ReadFile<'a>,
    rooted: RootedFs,
    binding: ReadBinding,
    path: RelativePath,
}

impl<'a> SourceRead<'a> {
    fn begin(
        rooted: RootedFs,
        path: RelativePath,
        file: ReadFile<'a>,
        binding: ReadBinding,
    ) -> Result<Self> {
        #[cfg(unix)]
        {
            // Keep this baseline through all byte and preservation reads.
            let opening = source_observations::NativeObservation::from_stat(&stat_fd(
                file.file().as_raw_fd(),
            )?)?;
            let read = Self {
                opening,
                file,
                rooted,
                binding,
                path,
            };
            read.verify()?;
            Ok(read)
        }
        #[cfg(not(unix))]
        {
            let _ = (rooted, path, file, binding);
            Err(RootedFsError::UnsupportedPlatform)
        }
    }

    fn begin_opened_direct(
        rooted: RootedFs,
        path: RelativePath,
        file: ReadFile<'a>,
    ) -> Result<Self> {
        #[cfg(unix)]
        {
            let opening = source_observations::NativeObservation::from_stat(&stat_fd(
                file.file().as_raw_fd(),
            )?)?;
            Ok(Self {
                opening,
                file,
                rooted,
                binding: ReadBinding::Input,
                path,
            })
        }
        #[cfg(not(unix))]
        {
            let _ = (rooted, path, file);
            Err(RootedFsError::UnsupportedPlatform)
        }
    }

    pub(crate) fn file(&self) -> &File {
        self.file.file()
    }

    /// Also available to a shared async window, after each completed blocking
    /// read and at EOF. Abandoned IO must never manufacture successful EOF.
    pub(crate) fn verify(&self) -> Result<()> {
        #[cfg(unix)]
        {
            if self.opening
                != source_observations::NativeObservation::from_stat(&stat_fd(
                    self.file().as_raw_fd(),
                )?)?
            {
                return Err(self.rooted.changed_source_read(&self.path));
            }
            match self.binding {
                ReadBinding::Original(reference) => self
                    .rooted
                    .validate_source_reader_reference_blocking(reference, self.file())?,
                ReadBinding::Input => self
                    .rooted
                    .validate_source_input_file_blocking(&self.path, self.file())?,
            }
            if self.opening
                != source_observations::NativeObservation::from_stat(&stat_fd(
                    self.file().as_raw_fd(),
                )?)?
            {
                return Err(self.rooted.changed_source_read(&self.path));
            }
            Ok(())
        }
        #[cfg(not(unix))]
        Err(RootedFsError::UnsupportedPlatform)
    }

    pub(crate) fn changed(&self) -> RootedFsError {
        self.rooted.changed_source_read(&self.path)
    }

    /// Success is explicit and fallible. Dropping on an error/cancellation only
    /// releases admission, and is never usable as completion evidence.
    pub(crate) fn finish(self) -> Result<()> {
        self.verify()
    }

    // Combined preservation reads share this handle and its version window.
    pub(crate) fn xattrs(&self) -> Result<Vec<(OsString, Vec<u8>)>> {
        read_xattrs_from_file(self.file())
    }

    pub(crate) fn acl(&self) -> Result<Option<String>> {
        self.rooted.read_acl_from_file(self.file())
    }

    pub(crate) fn bsd_flags(&self) -> Result<u32> {
        self.rooted.read_open_file_bsd_flags_blocking(self.file())
    }
}

impl RootedFs {
    pub(crate) fn begin_original_source_read_blocking<'a>(
        &self,
        path: &RelativePath,
        file: &'a File,
    ) -> Result<Option<SourceRead<'a>>> {
        #[cfg(unix)]
        if self.is_source_authority() {
            return self.begin_source_read_blocking(path, file).map(Some);
        }
        #[cfg(not(unix))]
        let _ = (path, file);
        Ok(None)
    }

    pub(crate) fn begin_source_read_blocking<'a>(
        &self,
        path: &RelativePath,
        file: &'a File,
    ) -> Result<SourceRead<'a>> {
        let reference = self.source_reference_blocking(path)?;
        SourceRead::begin(
            self.clone(),
            path.clone(),
            ReadFile::Borrowed(file),
            ReadBinding::Original(reference),
        )
    }

    pub(crate) fn begin_source_input_read_blocking<'a>(
        &self,
        path: &RelativePath,
        file: &'a File,
    ) -> Result<SourceRead<'a>> {
        if !self.uses_direct_source_address() {
            self.source_reference_blocking(path)?;
        }
        SourceRead::begin(
            self.clone(),
            path.clone(),
            ReadFile::Borrowed(file),
            ReadBinding::Input,
        )
    }

    /// Begin a read window for a direct-tree source descriptor that was just
    /// opened and verified by `open_source_input_blocking`. Completion still
    /// runs the full `finish()` binding and version check after byte reads.
    pub(crate) fn begin_direct_source_input_read_blocking<'a>(
        &self,
        path: &RelativePath,
        file: &'a File,
    ) -> Result<SourceRead<'a>> {
        if !self.uses_direct_source_address() {
            return self.begin_source_input_read_blocking(path, file);
        }
        SourceRead::begin_opened_direct(self.clone(), path.clone(), ReadFile::Borrowed(file))
    }

    pub(crate) fn begin_owned_source_input_read_blocking(
        &self,
        path: RelativePath,
        file: File,
    ) -> Result<SourceRead<'static>> {
        if !self.uses_direct_source_address() {
            self.source_reference_blocking(&path)?;
        }
        SourceRead::begin(
            self.clone(),
            path,
            ReadFile::Owned(file),
            ReadBinding::Input,
        )
    }
}

#[cfg(all(test, unix))]
#[path = "source_read_tests.rs"]
mod tests;
