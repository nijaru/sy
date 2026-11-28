//! Bounded directory pins for synchronous sibling work. Keep native publication
//! in the ordinary staging owner; only replace repeated ancestry resolution.
use super::*;
use source_access::NativeObservation;

// Deep paths use the ordinary constant-FD traversal instead. A batch retains at
// most this many ancestor pins per endpoint, independent of file/tree counts.
pub(crate) const MAX_PINNED_DEPTH: usize = 16;

fn source_error(rooted: &RootedFs, path: &RelativePath, error: RootedFsError) -> RootedFsError {
    match error {
        RootedFsError::DestinationChanged(_) => rooted.changed_source_read(path),
        RootedFsError::Io(ref io)
            if matches!(
                io.raw_os_error(),
                Some(libc::ENOENT | libc::ENOTDIR | libc::ELOOP)
            ) =>
        {
            rooted.changed_source_read(path)
        }
        RootedFsError::RootChanged(_) => {
            rooted
                .source
                .failed
                .store(source_access::SourceState::ROOT_CHANGED, Ordering::Release);
            error
        }
        error => error,
    }
}

pub(crate) struct BatchDirectory {
    path: PathBuf,
    pub(super) directory: Arc<OwnedFd>,
    // Each edge is checked by name through its original parent, detecting an
    // ancestor rename/replacement without reopening the ancestor chain.
    edges: Vec<(Arc<OwnedFd>, OsString, libc::stat)>,
    root: libc::stat,
}

impl BatchDirectory {
    fn open(rooted: &RootedFs, path: &Path) -> Result<Self> {
        if path.components().count() > MAX_PINNED_DEPTH {
            return Err(RootedFsError::InvalidRelativePath);
        }
        let root = stat_fd(rooted.root_fd.as_raw_fd())?;
        let mut directory = Arc::clone(&rooted.root_fd);
        let mut edges = Vec::with_capacity(path.components().count());
        for component in path.components() {
            let Component::Normal(name) = component else {
                return Err(RootedFsError::InvalidRelativePath);
            };
            let child = Arc::new(open_dir_at(directory.as_raw_fd(), name)?);
            let observed = stat_fd(child.as_raw_fd())?;
            edges.push((directory, name.to_owned(), observed));
            directory = child;
        }
        let held = Self {
            path: path.to_owned(),
            directory,
            edges,
            root,
        };
        held.verify(rooted)?;
        Ok(held)
    }

    pub(super) fn verify(&self, rooted: &RootedFs) -> Result<()> {
        // Keep local operator-path continuity as well as held-root confinement.
        // Reuse the captured root identity: no repeated root open/fstat pair.
        if rooted.verify_destination_address || rooted.source_path_continuity {
            self.verify_root_path(rooted)?;
        }
        for (parent, name, expected) in &self.edges {
            let named = stat_at_optional(parent.as_raw_fd(), name)?;
            if !named.is_some_and(|named| staging::same_inode(expected, &named)) {
                return Err(RootedFsError::DestinationChanged(self.path.clone()));
            }
        }
        Ok(())
    }

    pub(super) fn verify_root_path(&self, rooted: &RootedFs) -> Result<()> {
        // The batch retains the original root FD, so its captured inode cannot
        // be recycled. Private root staging needs this same pathname check,
        // without another fstat of that unchanged descriptor.
        verify_root_path_identity_values(&rooted.root_path, self.root.st_dev, self.root.st_ino)
    }

    fn leaf<'a>(&self, path: &'a RelativePath) -> Result<&'a OsStr> {
        if path.as_path().parent() != Some(self.path.as_path()) {
            return Err(RootedFsError::InvalidRelativePath);
        }
        path.as_path()
            .file_name()
            .ok_or(RootedFsError::InvalidRelativePath)
    }

    pub(crate) fn open_source(
        &self,
        rooted: &RootedFs,
        path: &RelativePath,
    ) -> Result<BatchSource> {
        rooted.check_source_run()?;
        let leaf = self.leaf(path)?;
        let file = open_file_at(self.directory.as_raw_fd(), leaf)
            .map_err(|error| source_error(rooted, path, error))?;
        let stat = stat_fd(file.as_raw_fd())?;
        if stat.st_mode & libc::S_IFMT != libc::S_IFREG {
            return Err(rooted.changed_source_read(path));
        }
        let opening = NativeObservation::from_stat(&stat)?;
        let metadata = RootedFs::metadata_from_stat(&stat)?;
        // finish_source checks both the FD and its name against this opening
        // version. An extra opening name stat cannot strengthen that bracket.
        // The held directory is revalidated there before SOURCE closes.
        #[cfg(test)]
        rooted.pause_mutation(PublicationPausePoint::AfterSourceBinding);
        #[cfg(test)]
        rooted.pause_mutation(PublicationPausePoint::AfterSourceValidation);
        Ok(BatchSource {
            file,
            stat,
            metadata,
            opening,
        })
    }

    pub(crate) fn finish_source(
        &self,
        rooted: &RootedFs,
        path: &RelativePath,
        source: BatchSource,
    ) -> Result<()> {
        rooted.check_source_run()?;
        self.verify(rooted)
            .map_err(|error| source_error(rooted, path, error))?;
        let current = NativeObservation::from_stat(&stat_fd(source.file.as_raw_fd())?)?;
        let named = stat_at_optional(self.directory.as_raw_fd(), self.leaf(path)?)?;
        if current != source.opening
            || !named.is_some_and(|named| {
                NativeObservation::from_stat(&named).ok() == Some(source.opening)
            })
        {
            return Err(rooted.changed_source_read(path));
        }
        // Consuming the read owner closes SOURCE before metadata/publication.
        drop(source);
        Ok(())
    }

    pub(crate) fn ordinary_destination(
        &self,
        rooted: &RootedFs,
        path: &RelativePath,
        expected: ExpectedDestination,
    ) -> Result<bool> {
        if matches!(expected, ExpectedDestination::Absent) {
            return Ok(true);
        }
        let ExpectedDestination::Unchanged(identity) = expected else {
            return Ok(false);
        };
        let clean = rooted
            .retirement
            .lock()
            .map_err(|_| std::io::Error::other("retirement authority lock poisoned"))?
            .is_clean();
        let named = stat_at_optional(self.directory.as_raw_fd(), self.leaf(path)?)?;
        Ok(clean
            && named.is_some_and(|stat| {
                stat.st_nlink == 1
                    && stat.st_mode & libc::S_IFMT == libc::S_IFREG
                    && identity_from_stat(&stat) == Some(identity)
            }))
    }

    pub(crate) fn fresh_stage(
        self: &Arc<Self>,
        rooted: &RootedFs,
        path: &RelativePath,
        expected: ExpectedDestination,
        source_parent: &Self,
        source_entry: &crate::engine::domain::Entry,
        source: &File,
    ) -> Result<super::fresh_copy::FreshLocalFile> {
        rooted.require_writable()?;
        // Preparation writes private staging only. Publication validates these
        // directory pins after admission, immediately before touching DST.
        let leaf = self.leaf(path)?.to_owned();
        let mut transaction = rooted.begin_namespace_in_parent_blocking(
            path.as_path(),
            expected,
            StagingOrigin::Created,
            Arc::clone(&self.directory),
            leaf,
        )?;
        transaction.batch_parent = Some(Arc::clone(self));
        super::fresh_copy::FreshLocalFile::new(
            transaction,
            source_parent.directory.as_raw_fd(),
            source_parent.leaf(&source_entry.path)?,
            source,
            source_entry.size,
        )
    }
}

pub(crate) struct BatchSource {
    pub(crate) file: File,
    pub(crate) stat: libc::stat,
    pub(crate) metadata: crate::endpoint::FileMetadata,
    opening: NativeObservation,
}

impl RootedFs {
    pub(crate) fn source_batch_directory(
        &self,
        path: &RelativePath,
    ) -> Result<Arc<BatchDirectory>> {
        self.check_source_run()?;
        self.verify_source_root_path_blocking()?;
        let parent = path
            .as_path()
            .parent()
            .ok_or(RootedFsError::InvalidRelativePath)?;
        BatchDirectory::open(self, parent)
            .map(Arc::new)
            .map_err(|error| source_error(self, path, error))
    }

    pub(crate) fn destination_batch_directory(
        &self,
        path: &RelativePath,
    ) -> Result<Arc<BatchDirectory>> {
        self.require_writable()?;
        self.verify_root_path_blocking()?;
        let parent = path
            .as_path()
            .parent()
            .ok_or(RootedFsError::InvalidRelativePath)?;
        if !parent.as_os_str().is_empty() {
            match self.resolve_local_staging_parent_blocking(parent)? {
                namespace::QualifiedDirectory::Open(_) => {}
                _ => self.ensure_directories_blocking(parent)?,
            }
        }
        let held = BatchDirectory::open(self, parent)?;
        // Bind these pins to the original DestinationNamespace observations.
        self.verify_parent_binding_blocking(path.as_path(), &held.directory)?;
        Ok(Arc::new(held))
    }
}
