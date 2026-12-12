//! Initial operator-selected operand binding. No transfer reopens these paths.
use super::*;
use crate::engine::domain::RelativePath;
#[cfg(unix)]
use crate::path::requires_directory;

mod copied;
#[cfg(unix)]
mod lookup;
#[cfg(unix)]
mod pending;

pub(crate) use copied::CopiedRootMetadata;
#[cfg(unix)]
pub(super) use copied::CopiedRootSlot;

#[derive(Debug, Clone)]
pub enum SourceShape {
    Directory { basename: Option<RelativePath> },
    Leaf { name: RelativePath },
}

#[derive(Debug, Clone)]
pub struct BoundSource {
    pub rooted: RootedFs,
    pub shape: SourceShape,
}

#[derive(Debug, Clone)]
pub enum DestinationRoot {
    Present(RootedFs),
    Pending(PendingRoot),
}

#[cfg(unix)]
#[derive(Clone, Copy)]
enum LocalWrite {
    Copy { follow: bool },
    BackupSlot { follow: bool },
}

#[cfg(unix)]
impl LocalWrite {
    fn follows_lookup(self) -> bool {
        match self {
            Self::Copy { follow } | Self::BackupSlot { follow } => follow,
        }
    }
}

#[derive(Debug, Clone)]
pub struct BoundDestination {
    pub root: DestinationRoot,
    pub name: Option<RelativePath>,
}

/// Permanent parents are not private staging: we do not claim creator-owned
/// cleanup or roll them back. The ancestor descriptor is the sole authority
/// for initial acquisition; once acquired, the root is never adopted again.
#[derive(Debug, Clone)]
pub struct PendingRoot {
    ancestor: RootedFs,
    path: PathBuf,
    copied: bool,
    #[cfg(unix)]
    missing: Vec<OsString>,
}

impl PendingRoot {
    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    pub(crate) fn bind_mutations(&mut self, admission: Arc<PublicationAdmission>, read_only: bool) {
        self.ancestor.bind_session_mutations(admission, read_only);
    }
}

impl BoundDestination {
    #[cfg(unix)]
    pub fn with_mount_policy(mut self, policy: DestinationMountPolicy) -> Self {
        self.root = self.root.with_mount_policy(policy);
        self
    }
}

impl DestinationRoot {
    #[cfg(unix)]
    pub fn with_mount_policy(mut self, policy: DestinationMountPolicy) -> Self {
        match &mut self {
            Self::Present(rooted) => rooted.mount_policy = policy,
            Self::Pending(pending) => pending.ancestor.mount_policy = policy,
        }
        self
    }

    #[cfg(unix)]
    pub(super) fn inherit_backup_ownership(&mut self, main: &RootedFs) {
        let rooted = match self {
            Self::Present(rooted) => rooted,
            Self::Pending(pending) => &mut pending.ancestor,
        };
        rooted.mutation_admission = main.mutation_admission.clone();
        rooted.run_admission = main.run_admission.clone();
        rooted.retirement = Arc::clone(&main.retirement);
        #[cfg(test)]
        {
            rooted.mutation_pause = Arc::clone(&main.mutation_pause);
        }
    }

    #[cfg(unix)]
    pub(super) fn acquire_backup_blocking(
        self,
        local: bool,
        path: &RelativePath,
    ) -> Result<RootedFs> {
        match self {
            Self::Present(rooted) => Ok(rooted),
            Self::Pending(pending) => {
                let prefix: PathBuf = pending.missing.iter().collect();
                let address = prefix.join(path.as_path());
                pending.acquire_checked(local, Some(&address), false)
            }
        }
    }

    pub(crate) fn bind_run_mutations(&mut self, admission: Arc<PublicationAdmission>) {
        match self {
            Self::Present(rooted) => rooted.bind_run_mutations(admission),
            Self::Pending(pending) => pending.ancestor.bind_run_mutations(admission),
        }
    }

    pub(crate) fn bind_mutations(&mut self, admission: Arc<PublicationAdmission>, read_only: bool) {
        match self {
            Self::Present(rooted) => rooted.bind_session_mutations(admission, read_only),
            Self::Pending(pending) => pending.bind_mutations(admission, read_only),
        }
    }

    pub fn require_namespace_qualification(&mut self) {
        match self {
            Self::Present(rooted) => rooted.require_namespace_qualification(),
            Self::Pending(pending) => pending.ancestor.require_namespace_qualification(),
        }
    }

    /// Return the original held authority newly bound to this run's proof.
    #[cfg(unix)]
    pub async fn with_namespace_qualification(self) -> Result<(Self, DestinationNamespace)> {
        match self {
            Self::Present(rooted) => {
                let (rooted, proof) = rooted.with_namespace_qualification().await?;
                Ok((Self::Present(rooted), proof))
            }
            Self::Pending(mut pending) => {
                let prefix: PathBuf = pending.missing.iter().collect();
                let (ancestor, mut proof) = pending.ancestor.with_namespace_prefix(prefix).await?;
                proof.pending_copied_root = pending.copied;
                pending.ancestor = ancestor;
                Ok((Self::Pending(pending), proof))
            }
        }
    }

    #[cfg(not(unix))]
    pub async fn with_namespace_qualification(self) -> Result<(Self, DestinationNamespace)> {
        Err(RootedFsError::UnsupportedPlatform)
    }

    pub fn path(&self) -> &Path {
        match self {
            Self::Present(rooted) => rooted.root_path(),
            Self::Pending(pending) => &pending.path,
        }
    }

    #[cfg(unix)]
    fn enable_local_staging(&mut self) {
        let anchor = match self {
            Self::Present(rooted) => rooted,
            Self::Pending(pending) => &mut pending.ancestor,
        };
        anchor.verify_destination_address = true;
        anchor.staging_pool = Some(Arc::default());
    }

    /// Shared staging avoids retaining a separate directory handle per file.
    pub fn shares_staging_directory(&self) -> bool {
        #[cfg(unix)]
        {
            match self {
                Self::Present(root) => root.staging_pool.is_some(),
                Self::Pending(pending) => pending.ancestor.staging_pool.is_some(),
            }
        }
        #[cfg(not(unix))]
        false
    }

    /// Only share a root stage where a fresh tree already needs root writes.
    /// This hint never replaces discovery, namespace qualification or admission.
    #[cfg(unix)]
    pub async fn with_fresh_pull_staging(mut self) -> Result<Self> {
        use crate::fs_util::namespace::MountClass;
        use crate::resource::ProcessProfile;
        if self.is_copied_root() || ProcessProfile::current() != ProcessProfile::Normal {
            return Ok(self);
        }
        tokio::task::spawn_blocking(move || {
            let anchor = match &self {
                Self::Present(rooted) => rooted,
                Self::Pending(pending) => &pending.ancestor,
            };
            if RootedFs::destination_mount(anchor.root_fd.as_ref())
                .is_ok_and(|mount| mount.class == MountClass::Native)
                && (matches!(self, Self::Pending(_))
                    || matches!(
                        scan::directory_is_empty(anchor.root_fd.as_raw_fd()),
                        Ok(true)
                    ))
            {
                self.enable_local_staging();
            }
            self
        })
        .await
        .map_err(|error| RootedFsError::Worker(error.to_string()))
    }

    /// Refuse obvious local overlap once, before discovery or parent creation.
    /// This compares held identities and ordinary ancestor paths, not mount views.
    #[cfg(unix)]
    pub async fn qualify_local_copy(
        &self,
        source: &crate::endpoint::source_root::SourceRoot,
        scope: &crate::engine::domain::SyncScope,
        follow: bool,
    ) -> Result<(Self, crate::endpoint::source_root::SourceRoot)> {
        let mut destination = self.clone();
        let source = source.clone();
        let scope = scope.clone();
        tokio::task::spawn_blocking(move || {
            let rooted = source.rooted();
            rooted.verify_root_path_blocking()?;
            destination.reject_local_overlap_blocking(
                &rooted,
                &scope,
                LocalWrite::Copy { follow },
            )?;
            destination.enable_local_staging();
            let source = if scope == crate::engine::domain::SyncScope::Tree && !follow {
                source.with_direct_address()
            } else {
                source
            };
            Ok((destination, source))
        })
        .await
        .map_err(|error| RootedFsError::Worker(error.to_string()))?
    }

    /// Hardlink creator custody uses an exclusive staging directory throughout
    /// group publication and bounded final replay.
    pub fn with_private_staging(self) -> Self {
        #[cfg(unix)]
        {
            let mut root = self;
            match &mut root {
                Self::Present(rooted) => rooted.staging_pool = None,
                Self::Pending(pending) => pending.ancestor.staging_pool = None,
            }
            root
        }
        #[cfg(not(unix))]
        self
    }

    /// A suffix backup can retire a distinct hardlink name for the followed
    /// data inode, but must not replace a link used to reach the source.
    #[cfg(unix)]
    pub async fn reject_local_backup_slot_overlap(
        &self,
        source: &crate::endpoint::source_root::SourceRoot,
        selected: RelativePath,
        backup: RelativePath,
        follow: bool,
    ) -> Result<()> {
        let destination = self.clone();
        let source = source.rooted();
        tokio::task::spawn_blocking(move || {
            destination.reject_local_overlap_blocking(
                &source,
                &crate::engine::domain::SyncScope::SelectedLeaf {
                    source: selected,
                    destination: backup,
                },
                LocalWrite::BackupSlot { follow },
            )
        })
        .await
        .map_err(|error| RootedFsError::Worker(error.to_string()))?
    }

    /// Explicit backup directories protect the entire source scope, including
    /// selected leaves. Called before backups or destination writes are admitted.
    #[cfg(unix)]
    pub async fn reject_local_backup_overlap(
        &self,
        source: &crate::endpoint::source_root::SourceRoot,
        selected: Option<RelativePath>,
        follow: bool,
    ) -> Result<()> {
        let destination = self.clone();
        let source = source.rooted();
        tokio::task::spawn_blocking(move || {
            use std::os::unix::fs::MetadataExt;
            let Some(selected) = selected else {
                return destination.reject_local_overlap_blocking(
                    &source,
                    &crate::engine::domain::SyncScope::Tree,
                    LocalWrite::Copy { follow },
                );
            };
            let named = std::fs::canonicalize(source.root_path())?.join(selected.as_path());
            let effective = follow.then(|| std::fs::canonicalize(&named)).transpose()?;
            let target = destination.local_address_blocking()?;
            let target_id = match &destination {
                Self::Present(rooted) => {
                    let stat = stat_fd(rooted.root_fd.as_raw_fd())?;
                    #[allow(clippy::unnecessary_cast)] // Native dev_t widths differ across Unix.
                    let id = (stat.st_dev as u64, stat.st_ino as u64);
                    Some(id)
                }
                Self::Pending(_) => None,
            };
            // Protect the selected link itself as well as any explicitly
            // followed data. Parent siblings never expand the main sync scope.
            for path in std::iter::once(&named).chain(effective.as_ref()) {
                if target.starts_with(path) || path.starts_with(&target) {
                    return Err(RootedFsError::OverlappingLocalRoots(target));
                }
                if let Some(target_id) = target_id {
                    for parent in parent(path).ancestors() {
                        let stat = std::fs::metadata(parent)?;
                        if (stat.dev(), stat.ino()) == target_id {
                            return Err(RootedFsError::OverlappingLocalRoots(target));
                        }
                    }
                }
            }
            destination.reject_operator_overlap_blocking(
                &source,
                &target,
                None,
                follow.then_some(&selected),
            )
        })
        .await
        .map_err(|error| RootedFsError::Worker(error.to_string()))?
    }

    #[cfg(unix)]
    fn local_address_blocking(&self) -> Result<PathBuf> {
        match self {
            Self::Present(rooted) => {
                rooted.verify_root_path_blocking()?;
                Ok(std::fs::canonicalize(rooted.root_path())?)
            }
            Self::Pending(pending) => {
                pending.ancestor.verify_root_path_blocking()?;
                let mut path = std::fs::canonicalize(pending.ancestor.root_path())?;
                path.extend(&pending.missing);
                Ok(path)
            }
        }
    }

    #[cfg(unix)]
    fn reject_local_overlap_blocking(
        &self,
        source: &RootedFs,
        scope: &crate::engine::domain::SyncScope,
        write: LocalWrite,
    ) -> Result<()> {
        use crate::engine::domain::SyncScope;
        use std::os::unix::fs::MetadataExt;
        let destination = self.local_address_blocking()?;
        let source_root = std::fs::canonicalize(source.root_path())?;
        let (source_path, target, destination_leaf, followed_source_leaf) = match scope {
            SyncScope::Tree => (source_root, destination, None, None),
            SyncScope::SelectedLeaf {
                source: name,
                destination: output,
            } => (
                source_root.join(name.as_path()),
                destination.join(output.as_path()),
                Some(output),
                write.follows_lookup().then_some(name),
            ),
        };
        let refused = || RootedFsError::OverlappingLocalRoots(target.clone());
        if source_path == target
            || target.starts_with(&source_path)
            || source_path.starts_with(&target)
        {
            return Err(refused());
        }
        let source_stat = if matches!(write, LocalWrite::Copy { follow: true }) {
            std::fs::metadata(&source_path)?
        } else {
            std::fs::symlink_metadata(&source_path)?
        };
        let source_id = (source_stat.dev(), source_stat.ino());
        // Check comparable object identities too (case/normalization aliases,
        // hardlinks, and directory aliases with ordinary native ancestry).
        for ancestor in target.ancestors() {
            match std::fs::symlink_metadata(ancestor) {
                Ok(stat) if (stat.dev(), stat.ino()) == source_id => return Err(refused()),
                Ok(_) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            }
        }
        if let Self::Present(rooted) = self {
            let stat = stat_fd(rooted.root_fd.as_raw_fd())?;
            #[allow(clippy::unnecessary_cast)] // Native dev_t widths differ across Unix.
            let destination_id = (stat.st_dev as u64, stat.st_ino as u64);
            if matches!(scope, SyncScope::Tree) {
                for ancestor in source_path.ancestors() {
                    let observed = std::fs::metadata(ancestor)?;
                    if (observed.dev(), observed.ino()) == destination_id {
                        return Err(refused());
                    }
                }
            }
        }
        self.reject_operator_overlap_blocking(
            source,
            &target,
            destination_leaf,
            followed_source_leaf,
        )
    }

    #[cfg(unix)]
    fn reject_operator_overlap_blocking(
        &self,
        source: &RootedFs,
        destination: &Path,
        destination_leaf: Option<&RelativePath>,
        followed_source_leaf: Option<&RelativePath>,
    ) -> Result<()> {
        use std::os::unix::fs::MetadataExt;

        // A canonical path alone hides intermediate link hops. Protect the
        // actual source lookup from the effective destination write scope,
        // including aliases on a volume with case or normalization folding.
        let destination_binding = if let Self::Present(rooted) = self {
            let fd = rooted.root_fd.as_raw_fd();
            match destination_leaf {
                // Only treat a selected destination name as an identity-based
                // alias for a lookup link. Leaf/data overlap was checked above.
                Some(name) => stat_at_optional(fd, name.as_path().as_os_str())?
                    .filter(|stat| stat.st_mode & libc::S_IFMT == libc::S_IFLNK),
                None => Some(stat_fd(fd)?),
            }
        } else {
            None
        };
        #[allow(clippy::unnecessary_cast)] // dev_t and ino_t widths differ across Unix.
        let destination_binding =
            destination_binding.map(|stat| (stat.st_dev as u64, stat.st_ino as u64));
        let inspect = |path: &Path, stat: &std::fs::Metadata| {
            if path.starts_with(destination)
                || ((destination_leaf.is_none() || stat.is_symlink())
                    && Some((stat.dev(), stat.ino())) == destination_binding)
            {
                return Err(RootedFsError::OverlappingLocalRoots(
                    destination.to_path_buf(),
                ));
            }
            Ok(())
        };
        let resolved = lookup::inspect_operator_lookup(source.root_path(), inspect)?;
        verify_root_path_identity(&resolved, source.root_fd.as_raw_fd())?;
        if let Some(name) = followed_source_leaf {
            let operator_leaf = source.root_path().join(name.as_path());
            lookup::inspect_operator_lookup(&operator_leaf, inspect)?;
        }
        source.verify_root_path_blocking()
    }

    pub async fn acquire(self) -> Result<RootedFs> {
        self.acquire_with_continuity(false).await
    }

    pub(crate) async fn acquire_local(self) -> Result<RootedFs> {
        self.acquire_with_continuity(true).await
    }

    async fn acquire_with_continuity(self, local: bool) -> Result<RootedFs> {
        match self {
            Self::Present(rooted) => Ok(rooted),
            Self::Pending(pending) => {
                tokio::task::spawn_blocking(move || pending.acquire_blocking(local))
                    .await
                    .map_err(|error| RootedFsError::Worker(error.to_string()))?
            }
        }
    }
}

impl BoundSource {
    /// Local SOURCE binds a held directory during this first
    /// acquisition. Remote `open` below intentionally retains held-root lifetime.
    pub async fn open_local(path: PathBuf, contents: bool) -> Result<Self> {
        Self::acquire_local(path, contents, false).await
    }

    pub async fn open_local_following(path: PathBuf, contents: bool) -> Result<Self> {
        Self::acquire_local(path, contents, true).await
    }

    async fn acquire_local(path: PathBuf, contents: bool, follow: bool) -> Result<Self> {
        tokio::task::spawn_blocking(move || {
            #[cfg(unix)]
            {
                acquire_local_source(path, contents, follow)
            }
            #[cfg(not(unix))]
            {
                let _ = (path, contents, follow);
                Err(RootedFsError::UnsupportedPlatform)
            }
        })
        .await
        .map_err(|error| RootedFsError::Worker(error.to_string()))?
    }

    /// Negotiated remote SOURCE keeps held-root authority, not local operator
    /// continuity. Directory syntax still intentionally follows its root link.
    pub async fn open(path: PathBuf, contents: bool) -> Result<Self> {
        tokio::task::spawn_blocking(move || source_blocking(path, contents))
            .await
            .map_err(|error| RootedFsError::Worker(error.to_string()))?
    }
}

impl BoundDestination {
    pub async fn open(path: PathBuf, shape: SourceShape) -> Result<Self> {
        tokio::task::spawn_blocking(move || destination_blocking(path, shape))
            .await
            .map_err(|error| RootedFsError::Worker(error.to_string()))?
    }
}

#[cfg(unix)]
fn parent(path: &Path) -> &Path {
    path.parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
}

#[cfg(unix)]
fn name(path: &Path) -> Result<RelativePath> {
    RelativePath::new(PathBuf::from(
        path.file_name().ok_or(RootedFsError::InvalidRelativePath)?,
    ))
    .map_err(|_| RootedFsError::InvalidRelativePath)
}

#[cfg(unix)]
fn source_blocking(path: PathBuf, contents: bool) -> Result<BoundSource> {
    let requires_directory = requires_directory(&path);
    if requires_directory {
        let (rooted, shape) = match classify_destination(&path)? {
            DestinationClassification::Directory(rooted) => {
                let basename = if contents {
                    None
                } else {
                    path.file_name().map(|_| name(&path)).transpose()?
                };
                (rooted, SourceShape::Directory { basename })
            }
            DestinationClassification::Leaf { present: true, .. } => {
                return Err(std::io::Error::from_raw_os_error(libc::ENOTDIR).into());
            }
            _ => return Err(std::io::Error::from(std::io::ErrorKind::NotFound).into()),
        };
        return Ok(BoundSource { rooted, shape });
    }
    let Some(leaf) = path.file_name() else {
        return Ok(BoundSource {
            rooted: RootedFs::open_blocking(path)?,
            shape: SourceShape::Directory { basename: None },
        });
    };
    let parent_root = RootedFs::open_blocking(parent(&path).to_path_buf())?;
    let observed = stat_at_optional(parent_root.root_fd.as_raw_fd(), leaf)?
        .ok_or_else(|| std::io::Error::from(std::io::ErrorKind::NotFound))?;
    if observed.st_mode & libc::S_IFMT == libc::S_IFDIR {
        let fd = open_dir_at(parent_root.root_fd.as_raw_fd(), leaf)?;
        let opened = stat_fd(fd.as_raw_fd())?;
        let after = stat_at_optional(parent_root.root_fd.as_raw_fd(), leaf)?;
        if opened.st_dev != observed.st_dev
            || opened.st_ino != observed.st_ino
            || after.is_none_or(|after| {
                after.st_dev != opened.st_dev
                    || after.st_ino != opened.st_ino
                    || after.st_mode & libc::S_IFMT != libc::S_IFDIR
            })
        {
            return Err(RootedFsError::CopySourceChanged(path));
        }
        let basename = if contents { None } else { Some(name(&path)?) };
        Ok(BoundSource {
            rooted: RootedFs::from_operand_fd(path, fd),
            shape: SourceShape::Directory { basename },
        })
    } else {
        Ok(BoundSource {
            rooted: parent_root,
            shape: SourceShape::Leaf { name: name(&path)? },
        })
    }
}

#[cfg(unix)]
fn destination_blocking(path: PathBuf, shape: SourceShape) -> Result<BoundDestination> {
    match shape {
        SourceShape::Directory { basename } => {
            let root = match basename {
                Some(name) => copied_directory_blocking(path, name)?,
                None => destination_root_blocking(path)?,
            };
            Ok(BoundDestination { root, name: None })
        }
        SourceShape::Leaf { name: source_name } => {
            // Following the operator-selected destination directory symlink is
            // intentional, once. Without directory syntax, a dangling or
            // cyclic symlink remains a replaceable leaf.
            let directory_syntax = requires_directory(&path);
            match classify_destination(&path)? {
                DestinationClassification::Directory(rooted) => Ok(BoundDestination {
                    root: DestinationRoot::Present(rooted),
                    name: Some(source_name),
                }),
                DestinationClassification::Leaf {
                    parent: _,
                    present: false,
                }
                | DestinationClassification::MissingParent
                    if directory_syntax =>
                {
                    Ok(BoundDestination {
                        root: destination_root_blocking(path)?,
                        name: Some(source_name),
                    })
                }
                DestinationClassification::Leaf { parent, .. } => Ok(BoundDestination {
                    name: Some(name(&path)?),
                    root: DestinationRoot::Present(parent),
                }),
                DestinationClassification::MissingParent => Ok(BoundDestination {
                    name: Some(name(&path)?),
                    root: destination_root_blocking(parent(&path).to_path_buf())?,
                }),
            }
        }
    }
}

/// The operand is an operator-selected container; its appended basename
/// is a descendant and does not inherit permission to follow a symlink.
#[cfg(unix)]
fn copied_directory_blocking(
    container: PathBuf,
    basename: RelativePath,
) -> Result<DestinationRoot> {
    let Some(Component::Normal(name)) = basename.as_path().components().next() else {
        return Err(RootedFsError::InvalidRelativePath);
    };
    if name != basename.as_path().as_os_str() {
        return Err(RootedFsError::InvalidRelativePath);
    }
    let path = container.join(name);
    match destination_root_blocking(container)? {
        DestinationRoot::Present(parent) => {
            let fd = parent.root_fd.as_raw_fd();
            let Some(observed) = stat_at_optional(fd, name)? else {
                return Ok(DestinationRoot::Pending(PendingRoot {
                    ancestor: parent,
                    path,
                    missing: vec![name.to_owned()],
                    copied: true,
                }));
            };
            if observed.st_mode & libc::S_IFMT != libc::S_IFDIR {
                return Err(std::io::Error::from_raw_os_error(libc::ENOTDIR).into());
            }
            let dir = open_dir_at(fd, name)?;
            let held = stat_fd(dir.as_raw_fd())?;
            let same_directory = |stat: &libc::stat| {
                stat.st_mode & libc::S_IFMT == libc::S_IFDIR
                    && stat.st_dev == held.st_dev
                    && stat.st_ino == held.st_ino
            };
            if !same_directory(&observed)
                || !stat_at_optional(fd, name)?
                    .as_ref()
                    .is_some_and(same_directory)
            {
                return Err(RootedFsError::DestinationChanged(path));
            }
            let mut rooted = RootedFs::from_operand_fd(path, dir);
            rooted.copied_root_slot = Some(Arc::new(CopiedRootSlot::new(
                parent.root_fd,
                name.to_owned(),
            )));
            Ok(DestinationRoot::Present(rooted))
        }
        DestinationRoot::Pending(mut pending) => {
            pending.path = path;
            pending.missing.push(name.to_owned());
            pending.copied = true;
            Ok(DestinationRoot::Pending(pending))
        }
    }
}

#[cfg(unix)]
enum DestinationClassification {
    Directory(RootedFs),
    Leaf { parent: RootedFs, present: bool },
    MissingParent,
}

#[cfg(unix)]
fn classify_destination(path: &Path) -> Result<DestinationClassification> {
    let Some(leaf) = path.file_name() else {
        return Ok(DestinationClassification::Directory(
            RootedFs::open_blocking(path.to_path_buf())?,
        ));
    };
    let parent = match RootedFs::open_blocking(parent(path).to_path_buf()) {
        Ok(parent) => parent,
        Err(RootedFsError::Io(error)) if error.raw_os_error() == Some(libc::ENOENT) => {
            return Ok(DestinationClassification::MissingParent)
        }
        Err(error) => return Err(error),
    };
    let observed = stat_at_optional(parent.root_fd.as_raw_fd(), leaf)?;
    let Some(observed) = observed else {
        return Ok(DestinationClassification::Leaf {
            parent,
            present: false,
        });
    };
    let kind = observed.st_mode & libc::S_IFMT;
    let directory_syntax = requires_directory(path);
    if directory_syntax && !matches!(kind, libc::S_IFDIR | libc::S_IFLNK) {
        return Err(std::io::Error::from_raw_os_error(libc::ENOTDIR).into());
    }
    let child = match kind {
        libc::S_IFDIR => open_dir_at(parent.root_fd.as_raw_fd(), leaf)?,
        libc::S_IFLNK => {
            let leaf_c = component_cstring(leaf)?;
            // SAFETY: held parent and live single-component pathname. Following
            // this operator-selected directory symlink is intentional once.
            let fd = unsafe {
                libc::openat(
                    parent.root_fd.as_raw_fd(),
                    leaf_c.as_ptr(),
                    libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
                )
            };
            if fd < 0 {
                let error = std::io::Error::last_os_error();
                if directory_syntax {
                    return Err(error.into());
                }
                if matches!(
                    error.raw_os_error(),
                    Some(libc::ENOENT | libc::ENOTDIR | libc::ELOOP)
                ) {
                    return Ok(DestinationClassification::Leaf {
                        parent,
                        present: true,
                    });
                }
                return Err(error.into());
            }
            // SAFETY: successful openat returned a fresh owned descriptor.
            unsafe { OwnedFd::from_raw_fd(fd) }
        }
        _ => {
            return Ok(DestinationClassification::Leaf {
                parent,
                present: true,
            })
        }
    };
    let opened = stat_fd(child.as_raw_fd())?;
    let after = stat_at_optional(parent.root_fd.as_raw_fd(), leaf)?;
    if opened.st_mode & libc::S_IFMT != libc::S_IFDIR
        || (kind == libc::S_IFDIR
            && (observed.st_dev != opened.st_dev || observed.st_ino != opened.st_ino))
        || after.is_none_or(|after| identity_from_stat(&after) != identity_from_stat(&observed))
    {
        return Err(RootedFsError::DestinationChanged(path.to_path_buf()));
    }
    Ok(DestinationClassification::Directory(
        RootedFs::from_operand_fd(path.to_path_buf(), child),
    ))
}

#[cfg(unix)]
fn destination_root_blocking(path: PathBuf) -> Result<DestinationRoot> {
    let mut candidate = path.clone();
    let mut missing = Vec::new();
    loop {
        let classification = classify_destination(&candidate)?;
        match classification {
            DestinationClassification::Directory(rooted) => {
                if missing.is_empty() {
                    return Ok(DestinationRoot::Present(rooted));
                }
                missing.reverse();
                return Ok(DestinationRoot::Pending(PendingRoot {
                    ancestor: rooted,
                    path,
                    missing,
                    copied: false,
                }));
            }
            DestinationClassification::Leaf { present: true, .. } => {
                return Err(std::io::Error::from_raw_os_error(libc::ENOTDIR).into())
            }
            DestinationClassification::Leaf {
                parent: ancestor,
                present: false,
            } => {
                missing.push(
                    candidate
                        .file_name()
                        .ok_or(RootedFsError::InvalidRelativePath)?
                        .to_owned(),
                );
                missing.reverse();
                return Ok(DestinationRoot::Pending(PendingRoot {
                    ancestor,
                    path,
                    missing,
                    copied: false,
                }));
            }
            DestinationClassification::MissingParent => {
                let leaf = candidate
                    .file_name()
                    .ok_or(RootedFsError::InvalidRelativePath)?;
                if !matches!(
                    candidate.components().next_back(),
                    Some(Component::Normal(_))
                ) {
                    return Err(RootedFsError::InvalidRelativePath);
                }
                missing.push(leaf.to_owned());
                candidate = parent(&candidate).to_path_buf();
            }
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::io::Read;

    #[tokio::test]
    async fn leaf_destination_with_trailing_slash_binds_pending_directory() {
        let fixture = tempfile::tempdir().unwrap();
        let target = fixture.path().join("newdir/");
        let bound = BoundDestination::open(
            target.clone(),
            SourceShape::Leaf {
                name: RelativePath::new(PathBuf::from("report.txt")).unwrap(),
            },
        )
        .await
        .unwrap();
        assert_eq!(bound.root.path(), target.as_path());
        assert_eq!(
            bound.name.as_ref().map(|n| n.as_path()),
            Some(Path::new("report.txt"))
        );
    }

    #[tokio::test]
    async fn classified_directory_authorities_survive_relocation_but_local_paths_fail() {
        let fixture = tempfile::tempdir().unwrap();
        let path = fixture.path().join("selected");
        let held = fixture.path().join("held");
        let foreign = fixture.path().join("foreign");
        std::fs::create_dir(&path).unwrap();
        std::fs::create_dir(&foreign).unwrap();
        std::fs::write(path.join("file"), b"original").unwrap();
        std::fs::write(foreign.join("file"), b"foreign").unwrap();
        let source = BoundSource::open(path.clone(), false).await.unwrap();
        let destination =
            BoundDestination::open(path.clone(), SourceShape::Directory { basename: None })
                .await
                .unwrap();
        std::fs::rename(&path, &held).unwrap();
        std::os::unix::fs::symlink(&foreign, &path).unwrap();
        let destination = destination.root.acquire().await.unwrap();
        let relative = RelativePath::new("file").unwrap();
        for rooted in [&source.rooted, &destination] {
            let mut bytes = Vec::new();
            rooted
                .open_regular_blocking(&relative)
                .unwrap()
                .read_to_end(&mut bytes)
                .unwrap();
            assert_eq!(bytes, b"original");
            assert!(matches!(
                rooted.verify_root_path_blocking(),
                Err(RootedFsError::RootChanged(_))
            ));
        }
        // A negotiated held root cannot be promoted after classification.
        assert!(matches!(
            crate::endpoint::source_root::SourceRoot::from_rooted(source.rooted),
            Err(RootedFsError::SourceOperatorUncaptured)
        ));
        assert_eq!(std::fs::read(foreign.join("file")).unwrap(), b"foreign");
    }

    #[tokio::test]
    async fn local_tree_copy_requires_disjoint_roots_and_keeps_destination_binding() {
        use crate::endpoint::source_root::SourceRoot;

        let fixture = tempfile::tempdir().unwrap();
        let base = fixture.path().canonicalize().unwrap();
        let source_path = base.join("source");
        std::fs::create_dir(&source_path).unwrap();
        let source = SourceRoot::open(source_path.clone()).await.unwrap();
        let target = base.join("destination");
        let boundary = destination_root_blocking(target.clone()).unwrap();
        let enclosing = destination_root_blocking(base.clone()).unwrap();
        assert!(enclosing
            .qualify_local_copy(&source, &crate::engine::domain::SyncScope::Tree, false,)
            .await
            .is_err());
        let nested = destination_root_blocking(source_path.join("nested")).unwrap();
        assert!(nested
            .qualify_local_copy(&source, &crate::engine::domain::SyncScope::Tree, false,)
            .await
            .is_err());
        let alias = base.join("alias");
        std::os::unix::fs::symlink(&source_path, &alias).unwrap();
        let alias_root = SourceRoot::open(alias.clone()).await.unwrap();
        assert!(boundary
            .qualify_local_copy(&alias_root, &crate::engine::domain::SyncScope::Tree, false)
            .await
            .is_ok());
        let alias_trailing = SourceRoot::open(PathBuf::from(format!("{}/", alias.display())))
            .await
            .unwrap();
        assert!(boundary
            .qualify_local_copy(
                &alias_trailing,
                &crate::engine::domain::SyncScope::Tree,
                false,
            )
            .await
            .is_ok());

        // An ancestor symlink strictly outside destination (like macOS /var -> /private/var)
        // qualifies once its target and symlink entry are verified disjoint from destination.
        let parent_alias = base.join("parent-alias");
        std::os::unix::fs::symlink(&base, &parent_alias).unwrap();
        let via_parent_alias = SourceRoot::open(parent_alias.join("source")).await.unwrap();
        assert!(boundary
            .qualify_local_copy(
                &via_parent_alias,
                &crate::engine::domain::SyncScope::Tree,
                false,
            )
            .await
            .is_ok());

        // A symlink inside destination pointing out to source must still be rejected.
        let dest_dir = base.join("dest-with-link");
        std::fs::create_dir(&dest_dir).unwrap();
        std::os::unix::fs::symlink(&base, dest_dir.join("in-dest")).unwrap();
        let inside_dest_source = SourceRoot::open(dest_dir.join("in-dest/source"))
            .await
            .unwrap();
        let dest_with_link = destination_root_blocking(dest_dir).unwrap();
        assert!(dest_with_link
            .qualify_local_copy(
                &inside_dest_source,
                &crate::engine::domain::SyncScope::Tree,
                false,
            )
            .await
            .is_err());

        let (qualified, direct_source) = boundary
            .qualify_local_copy(&source, &crate::engine::domain::SyncScope::Tree, false)
            .await
            .unwrap();
        direct_source.validate().await.unwrap();
        qualified.acquire_local().await.unwrap();
        let (destination, _) = destination_root_blocking(target.clone())
            .unwrap()
            .qualify_local_copy(&source, &crate::engine::domain::SyncScope::Tree, false)
            .await
            .unwrap();
        let rooted = destination.acquire_local().await.unwrap();
        std::fs::rename(&target, base.join("moved")).unwrap();
        std::fs::create_dir(&target).unwrap();
        let leaf = RelativePath::new("file").unwrap();
        assert!(matches!(
            rooted.begin_staged_file_with_expectation_blocking(&leaf, ExpectedDestination::Absent),
            Err(RootedFsError::RootChanged(_))
        ));
        assert_eq!(std::fs::read_dir(base.join("moved")).unwrap().count(), 0);
        assert_eq!(std::fs::read_dir(&target).unwrap().count(), 0);
        std::fs::rename(base.join("source"), base.join("moved-source")).unwrap();
        std::fs::create_dir(base.join("source")).unwrap();
        assert!(matches!(
            direct_source.validate().await,
            Err(RootedFsError::RootChanged(_))
        ));
    }

    #[tokio::test]
    async fn fresh_pull_pool_follows_root_acquisition_but_not_existing_trees() {
        let fixture = tempfile::tempdir().unwrap();
        let path = fixture.path().join("destination");
        for (present, empty) in [(false, true), (true, true), (true, false)] {
            assert_eq!(path.exists(), present);
            if !empty {
                std::fs::create_dir(path.join("child")).unwrap();
            }
            let root = destination_root_blocking(path.clone())
                .unwrap()
                .with_fresh_pull_staging()
                .await
                .unwrap();
            let shared = root.shares_staging_directory();
            let root = root.acquire_local().await.unwrap();
            assert_eq!(shared, root.staging_pool.is_some());
            let native = RootedFs::destination_mount(root.root_fd.as_ref())
                .unwrap()
                .class
                == crate::fs_util::namespace::MountClass::Native;
            let normal = crate::resource::ProcessProfile::current()
                == crate::resource::ProcessProfile::Normal;
            assert_eq!(root.staging_pool.is_some(), empty && native && normal);
        }
    }

    #[tokio::test]
    async fn local_stage_reuses_only_released_directories_and_drains_them() {
        use crate::endpoint::source_root::SourceRoot;
        let fixture = tempfile::tempdir().unwrap();
        let base = fixture.path().canonicalize().unwrap();
        let source = base.join("source");
        let destination = base.join("destination");
        std::fs::create_dir(&source).unwrap();
        std::fs::create_dir(&destination).unwrap();
        let source = SourceRoot::open(source).await.unwrap();
        let (binding, _) = destination_root_blocking(destination.clone())
            .unwrap()
            .qualify_local_copy(&source, &crate::engine::domain::SyncScope::Tree, false)
            .await
            .unwrap();
        let root = binding.acquire_local().await.unwrap();
        let begin = |name| {
            root.begin_staged_file_with_expectation_blocking(
                &RelativePath::new(name).unwrap(),
                ExpectedDestination::Absent,
            )
            .unwrap()
        };
        let a = begin("a");
        let b = begin("b");
        let directory = a.namespace.staging_dir_name.clone();
        assert_eq!(directory, b.namespace.staging_dir_name);
        assert_ne!(a.namespace.temp_name, b.namespace.temp_name);
        a.commit().unwrap();
        let c = begin("c");
        assert_eq!(c.namespace.staging_dir_name, directory);
        std::fs::write(destination.join("c"), b"late arrival").unwrap();
        assert!(matches!(
            c.commit(),
            Err(RootedFsError::DestinationChanged(_))
        ));
        b.abort().unwrap();
        root.drain_staging().await.unwrap();
        let mut names: Vec<_> = std::fs::read_dir(&destination)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        names.sort();
        assert_eq!(names, ["a", "c"]);
        assert_eq!(
            std::fs::read(destination.join("c")).unwrap(),
            b"late arrival"
        );
    }

    #[tokio::test]
    async fn pending_acquisition_refuses_foreign_names_and_preserves_ancestor_authority() {
        let fixture = tempfile::tempdir().unwrap();
        let ancestor = fixture.path().join("ancestor");
        let moved = fixture.path().join("held");
        std::fs::create_dir(&ancestor).unwrap();
        let binding = BoundDestination::open(
            ancestor.join("missing/nested"),
            SourceShape::Directory { basename: None },
        )
        .await
        .unwrap();
        std::fs::create_dir(ancestor.join("missing")).unwrap();
        std::fs::write(ancestor.join("missing/foreign"), b"keep").unwrap();
        assert!(matches!(
            binding.root.acquire().await,
            Err(RootedFsError::DestinationChanged(_))
        ));
        assert_eq!(
            std::fs::read(ancestor.join("missing/foreign")).unwrap(),
            b"keep"
        );
        assert!(!ancestor.join("missing/nested").exists());
        let binding = BoundDestination::open(
            ancestor.join("new/nested"),
            SourceShape::Directory { basename: None },
        )
        .await
        .unwrap();
        let (root, proof) = binding.root.with_namespace_qualification().await.unwrap();
        use crate::engine::namespace::{NamespaceParent, NamespaceQualification};
        proof.qualify(NamespaceParent::Root).await.unwrap();
        proof.seal().await.unwrap();
        std::fs::rename(&ancestor, &moved).unwrap();
        std::fs::create_dir(&ancestor).unwrap();
        assert!(matches!(
            root.clone().acquire_local().await,
            Err(RootedFsError::RootChanged(_))
        ));
        assert!(!ancestor.join("new").exists());
        assert!(!moved.join("new").exists());
        let root = root.acquire().await.unwrap();
        assert!(moved.join("new/nested").is_dir());
        assert!(!ancestor.join("new").exists());
        assert!(matches!(
            root.verify_root_path_blocking(),
            Err(RootedFsError::RootChanged(_))
        ));
        // Once captured, later replacement cannot be adopted on a retry.
        std::fs::create_dir_all(ancestor.join("new/nested")).unwrap();
        assert!(matches!(
            root.verify_root_path_blocking(),
            Err(RootedFsError::RootChanged(_))
        ));
    }
}

#[cfg(not(unix))]
fn source_blocking(_path: PathBuf, _contents: bool) -> Result<BoundSource> {
    Err(RootedFsError::UnsupportedPlatform)
}
#[cfg(not(unix))]
fn destination_blocking(_path: PathBuf, _shape: SourceShape) -> Result<BoundDestination> {
    Err(RootedFsError::UnsupportedPlatform)
}
#[cfg(not(unix))]
impl PendingRoot {
    fn acquire_blocking(self, _local: bool) -> Result<RootedFs> {
        Err(RootedFsError::UnsupportedPlatform)
    }
}

/// Initial local operand acquisition follows only operator-selected ancestors.
/// Descendant link policy belongs to direct SOURCE operations after this point.
#[cfg(unix)]
pub(super) fn acquire_local_source(
    path: PathBuf,
    contents: bool,
    follow: bool,
) -> Result<BoundSource> {
    let mut source = source_blocking(path.clone(), contents)?;
    if follow {
        if let SourceShape::Leaf { name: selected } = &source.shape {
            let parent = source.rooted.root_fd.as_raw_fd();
            let name = selected.as_path().as_os_str();
            let named = stat_at_no_follow(parent, name)?;
            if named.st_mode & libc::S_IFMT == libc::S_IFLNK {
                let target = super::source_access::target_at(parent, name)?;
                // Resolve the explicitly selected target once. This may be
                // outside the selected link's parent; descendants never gain
                // this exception. Bind and check the actual target descriptor.
                let resolved = std::fs::canonicalize(&path)?;
                let target_parent =
                    RootedFs::open_blocking(super::operand::parent(&resolved).to_path_buf())?;
                let leaf = resolved
                    .file_name()
                    .ok_or(RootedFsError::InvalidRelativePath)?;
                let effective = stat_at_no_follow(target_parent.root_fd.as_raw_fd(), leaf)?;
                let leaf_c = component_cstring(name)?;
                let mut after = MaybeUninit::<libc::stat>::zeroed();
                // SAFETY: held parent, live selected pathname and writable stat.
                if unsafe { libc::fstatat(parent, leaf_c.as_ptr(), after.as_mut_ptr(), 0) } < 0 {
                    return Err(std::io::Error::last_os_error().into());
                }
                // SAFETY: successful fstatat initialized all native fields.
                let after = unsafe { after.assume_init() };
                if source_access::NativeObservation::from_stat(&after)?
                    != source_access::NativeObservation::from_stat(&effective)?
                    || source_access::NativeObservation::from_stat(&named)?
                        != source_access::NativeObservation::from_stat(&stat_at_no_follow(
                            parent, name,
                        )?)?
                {
                    return Err(RootedFsError::RootChanged(path));
                }
                match effective.st_mode & libc::S_IFMT {
                    libc::S_IFDIR => {
                        let fd = open_dir_at(target_parent.root_fd.as_raw_fd(), leaf)?;
                        if !source_access::NativeObservation::from_stat(&effective)?.same_binding(
                            source_access::NativeObservation::from_stat(&stat_fd(fd.as_raw_fd())?)?,
                        ) {
                            return Err(RootedFsError::RootChanged(path));
                        }
                        source = BoundSource {
                            rooted: RootedFs::from_operand_fd(path.clone(), fd),
                            shape: SourceShape::Directory {
                                basename: if contents {
                                    None
                                } else {
                                    Some(
                                        RelativePath::new(PathBuf::from(
                                            path.file_name()
                                                .ok_or(RootedFsError::InvalidRelativePath)?,
                                        ))
                                        .map_err(|_| RootedFsError::InvalidRelativePath)?,
                                    )
                                },
                            },
                        };
                    }
                    libc::S_IFREG => {
                        source.rooted.source = Arc::new(source_access::SourceState {
                            selected_link: Some(Arc::new(source_access::SelectedSourceLink {
                                name: name.to_owned(),
                                target,
                                named: source_access::NativeObservation::from_stat(&named)?,
                                parent: target_parent.root_fd.try_clone()?,
                                leaf: leaf.to_owned(),
                            })),
                            ..Default::default()
                        });
                    }
                    _ => return Err(RootedFsError::NotRegularFile(path)),
                }
            }
        }
    }
    // Session journals may be created before scanning. Validate scratch now,
    // using the actual acquired root, before any temporary files can touch it.
    let guard = File::from(source.rooted.root_fd.try_clone()?);
    crate::engine::scan_sort::validate_scratch_root(&guard, &tempfile::env::temp_dir())?;
    source.rooted.source_path_continuity = true;
    Ok(source)
}
