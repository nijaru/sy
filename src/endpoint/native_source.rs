//! One held input version spans preservation and every native/streaming strategy.
//! Returning the input owner, rather than a bare FD, prevents fallback or a
//! second byte pass from silently adopting a newer version.
use crate::endpoint::local_identity;
use crate::engine::domain::{EntryIdentity, EntryKind, RelativePath};
use crate::error::{Result, SyncError};
use crate::rooted_fs::source_read::SourceRead;
use crate::rooted_fs::RootedFs;
use std::fs::File;

#[cfg(all(test, unix))]
mod tests;

enum Input {
    Unopened {
        file: File,
        rooted: Option<RootedFs>,
    },
    Source(SourceRead<'static>),
    Local(File),
}

/// The strict opening observation moves with the same FD from acquisition into
/// capture. It owns no descriptor and cannot acquire or reopen an input.
pub(crate) struct FileVersion {
    metadata: super::FileMetadata,
    identity: Option<EntryIdentity>,
    // The strict I/O token covers ctime, link count and mode, but not these
    // fields from the scan identity. Keep them across the opening-to-read
    // interval, even on filesystems with coarse timestamp granularity.
    #[cfg(unix)]
    owner: (u32, u32),
    #[cfg(target_os = "macos")]
    flags: u32,
}

impl FileVersion {
    #[cfg(any(unix, test))]
    pub(crate) fn capture(file: &File) -> Result<Self> {
        let metadata = file.metadata()?;
        Self::capture_from_metadata(&metadata)
    }

    pub(crate) fn capture_from_metadata(metadata: &std::fs::Metadata) -> Result<Self> {
        if !metadata.is_file() {
            return Err(SyncError::Config(
                "native source is not a regular file".into(),
            ));
        }
        let identity = local_identity::metadata_identity(metadata, EntryKind::File);
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;
        Ok(Self {
            identity,
            #[cfg(unix)]
            owner: (metadata.uid(), metadata.gid()),
            #[cfg(target_os = "macos")]
            flags: std::os::macos::fs::MetadataExt::st_flags(metadata),
            metadata: super::FileMetadata {
                size: metadata.len(),
                modified: metadata.modified()?,
                is_dir: false,
                is_symlink: false,
                #[cfg(unix)]
                mode: metadata.mode(),
            },
        })
    }

    #[cfg(unix)]
    pub(crate) fn metadata(&self) -> &super::FileMetadata {
        &self.metadata
    }

    #[cfg(unix)]
    pub(crate) fn identity_bytes(&self) -> Option<[u8; 32]> {
        self.identity.map(|identity| *identity.as_bytes())
    }

    pub(crate) fn verify(&self, file: &File, path: &RelativePath) -> Result<()> {
        self.verify_metadata(&file.metadata()?, path)
    }

    pub(crate) fn verify_metadata(
        &self,
        metadata: &std::fs::Metadata,
        path: &RelativePath,
    ) -> Result<()> {
        let same = local_identity::metadata_identity(metadata, EntryKind::File) == self.identity;
        #[cfg(unix)]
        let same = {
            use std::os::unix::fs::MetadataExt;
            same && (metadata.uid(), metadata.gid()) == self.owner
        };
        #[cfg(target_os = "macos")]
        let same = same && std::os::macos::fs::MetadataExt::st_flags(metadata) == self.flags;
        if !same {
            return Err(SyncError::SourceChanged {
                path: path.as_path().to_path_buf(),
            });
        }
        Ok(())
    }
}

pub struct NativeSource {
    input: Input,
    version: FileVersion,
    path: RelativePath,
    preservation: Option<[u8; 32]>,
    binding: Option<[u8; 32]>,
}

impl std::fmt::Debug for NativeSource {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("NativeSource")
            .field("path", &self.path)
            .finish_non_exhaustive()
    }
}

impl NativeSource {
    #[cfg(any(unix, test))]
    pub(crate) fn new(file: File, rooted: Option<RootedFs>, path: RelativePath) -> Result<Self> {
        let version = FileVersion::capture(&file)?;
        Self::from_opening(file, rooted, path, version)
    }

    pub(crate) fn from_opening(
        file: File,
        rooted: Option<RootedFs>,
        path: RelativePath,
        version: FileVersion,
    ) -> Result<Self> {
        let binding = rooted
            .as_ref()
            .map(|rooted| rooted.source_input_binding_blocking(&path))
            .transpose()
            .map_err(super::local::map_source_rooted_fs_error)?;
        let input = Self {
            binding,
            input: Input::Unopened { file, rooted },
            version,
            path,
            preservation: None,
        };
        input.verify_version()?;
        Ok(input)
    }

    pub(super) fn with_preservation(mut self, digest: [u8; 32]) -> Self {
        self.preservation = Some(digest);
        self
    }

    pub(crate) fn file(&self) -> &File {
        match &self.input {
            Input::Unopened { file, .. } | Input::Local(file) => file,
            Input::Source(read) => read.file(),
        }
    }

    pub(crate) fn metadata(&self) -> &super::FileMetadata {
        &self.version.metadata
    }

    pub(super) fn opened_by_direct_tree(&self, owner: &RootedFs, path: &RelativePath) -> bool {
        &self.path == path
            && matches!(&self.input, Input::Unopened { rooted: Some(rooted), .. }
                if rooted.uses_direct_source_address() && rooted.same_source_run(owner))
    }

    fn verify_version(&self) -> Result<()> {
        if let (
            Some(binding),
            Input::Unopened {
                rooted: Some(rooted),
                ..
            },
        ) = (self.binding, &self.input)
        {
            if rooted
                .source_input_binding_blocking(&self.path)
                .map_err(super::local::map_source_rooted_fs_error)?
                != binding
            {
                return Err(super::local::map_source_rooted_fs_error(
                    rooted.changed_source_read(&self.path),
                ));
            }
        }
        let result = self.version.verify(self.file(), &self.path);
        if matches!(&result, Err(SyncError::SourceChanged { .. })) {
            let changed = match &self.input {
                Input::Unopened {
                    rooted: Some(rooted),
                    ..
                } => Some(rooted.changed_source_read(&self.path)),
                Input::Source(read) => Some(read.changed()),
                _ => None,
            };
            if let Some(error) = changed {
                return Err(super::local::map_source_rooted_fs_error(error));
            }
        }
        result
    }

    pub(crate) fn verify(&self) -> Result<()> {
        self.verify_version()?;
        let Input::Source(read) = &self.input else {
            return Ok(());
        };
        read.verify()
            .map_err(super::local::map_source_rooted_fs_error)?;
        // Binding replay may perform native lookups. Keep the same opening
        // version on both sides; an edit during that check is still in-window.
        self.verify_version()
    }

    pub(crate) fn read_preservation(
        &self,
        request: super::source_capture::CaptureRequest,
    ) -> Result<(super::io::Preservation, Option<u32>)> {
        if !request.preservation.xattrs && !request.preservation.acl && !request.flags {
            // No metadata read to bracket. Opening, byte access and closing
            // each validate the same version independently.
            return Ok((super::io::Preservation::default(), None));
        }
        self.verify()?;
        let capture = |read: &SourceRead<'_>| {
            let xattrs = request
                .preservation
                .xattrs
                .then(|| read.xattrs())
                .transpose()?;
            let acl = request
                .preservation
                .acl
                .then(|| read.acl())
                .transpose()?
                .map(|acl| acl.unwrap_or_default());
            let flags = request.flags.then(|| read.bsd_flags()).transpose()?;
            Ok::<_, crate::rooted_fs::RootedFsError>((
                super::io::Preservation { xattrs, acl },
                flags,
            ))
        };
        let captured = match &self.input {
            Input::Unopened {
                file,
                rooted: Some(rooted),
            } => {
                let read = rooted
                    .begin_source_input_read_blocking(&self.path, file)
                    .map_err(super::local::map_source_rooted_fs_error)?;
                let captured = capture(&read).map_err(super::local::map_source_rooted_fs_error)?;
                read.finish()
                    .map_err(super::local::map_source_rooted_fs_error)?;
                captured
            }
            Input::Source(read) => {
                capture(read).map_err(super::local::map_source_rooted_fs_error)?
            }
            Input::Unopened { rooted: None, .. } | Input::Local(_) => {
                return Err(SyncError::Config(
                    "input cannot bind requested preservation to its held file".into(),
                ));
            }
        };
        self.verify()?;
        Ok(captured)
    }

    fn begin(self) -> Result<Self> {
        self.verify()?;
        // Admission is lazy, but never resets the opening version captured by
        // `new`, including across preservation, fallback and second passes.
        let input = match self.input {
            Input::Unopened {
                file,
                rooted: Some(rooted),
            } => Input::Source(
                rooted
                    .begin_owned_source_input_read_blocking(self.path.clone(), file)
                    .map_err(super::local::map_source_rooted_fs_error)?,
            ),
            Input::Unopened { file, rooted: None } => Input::Local(file),
            input => input,
        };
        Ok(Self { input, ..self })
    }

    /// Run blocking IO and retain the same input version for subsequent passes.
    pub fn read<T>(self, read: impl FnOnce(&File) -> std::io::Result<T>) -> Result<(Self, T)> {
        let input = self.begin()?;
        let value = read(input.file())?;
        input.verify()?;
        Ok((input, value))
    }

    /// The direct native strategy relies on the qualified read window, not
    /// the weaker descriptor-only check of a capture never admitted for bytes.
    pub(super) fn finish_direct(self) -> Result<super::source_input::ClosedInput> {
        if !matches!(self.input, Input::Source(_)) {
            return Err(SyncError::Config(
                "direct transfer did not consume a rooted input".into(),
            ));
        }
        self.finish()
    }

    /// Verify completion and close the actual input before prepared work escapes.
    pub(crate) fn finish(self) -> Result<super::source_input::ClosedInput> {
        self.verify()?;
        Ok(super::source_input::ClosedInput {
            version: self.version.identity.map(|identity| *identity.as_bytes()),
            preservation: self.preservation,
        })
    }
}
