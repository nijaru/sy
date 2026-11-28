//! Native operator-address provenance. This is binding-only evidence, not
//! SOURCE membership or permission to inspect siblings/ancestor file data.
use super::*;
use crate::rooted_fs::local_source_effects::{
    namespace_binding::NamespaceEffect, native_object::effect_key,
};
use crate::rooted_fs::operand::{BoundSource, SourceShape};
use std::collections::VecDeque;

const MAX_STEPS: usize = 4096;
const MAX_RESOLUTION_BYTES: usize = crate::protocol::MAX_WIRE_PATH_BYTES;
const MAX_LINKS: usize = 40;

struct SelectedLink {
    parent: OwnedFd,
    name: OsString,
    named: NativeObservation,
    target: LinkTarget,
    prefix_records: usize,
}

#[derive(Clone, Copy)]
struct OriginalFollowedLeaf {
    observation: [u8; 32],
    // The final native parent/name in the operator tape, not SOURCE membership
    // or a new operational root. Its parent chain remains binding-only evidence.
    terminal: u64,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum LeafData {
    CurrentRun,
    NewRun,
}

#[derive(Clone, Copy)]
enum ReplayPurpose<'a> {
    Address(LeafData),
    /// Original names, link literals and physical objects, not FILE data history.
    Bindings,
    Root,
    DirectoryPolicy {
        object: NativeObjectKey,
        #[cfg(target_os = "linux")]
        device: libc::dev_t,
    },
    SymlinkEffect(NativeObjectKey),
    NamespaceEffect(NamespaceEffect<'a>),
}

enum ReplayedAddress {
    Address(Option<Box<TerminalBinding>>),
    Root(OwnedFd),
}

pub(super) struct OriginalAddress {
    cwd: Option<Arc<OwnedFd>>,
    // One locator per operator step, bounded by MAX_STEPS rather than tree
    // size. Records are still read and checked from scratch on every replay.
    locators: Box<[[u8; 48]]>,
    start: u64,
    end: u64,
    root: u64,
    followed_leaf: Option<OriginalFollowedLeaf>,
}

fn record_key(ordinal: u64) -> [u8; 32] {
    let mut hash = blake3::Hasher::new();
    hash.update(b"sy/source-operator-address/ordinal/v1\0");
    hash.update(&ordinal.to_le_bytes());
    *hash.finalize().as_bytes()
}

/// Ancestors need search/metadata authority, not directory enumeration. The
/// selected tree's read descriptor is acquired separately through this cursor.
pub(in crate::rooted_fs) fn directory_at(parent: RawFd, name: &OsStr) -> Result<OwnedFd> {
    let name = component_cstring(name)?;
    #[cfg(target_os = "linux")]
    let access = libc::O_PATH;
    #[cfg(target_os = "macos")]
    let access = libc::O_SEARCH;
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    return Err(RootedFsError::UnsupportedPlatform);
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        // SAFETY: parent is held (or AT_FDCWD), name is live; no link is followed.
        let fd = unsafe {
            libc::openat(
                parent,
                name.as_ptr(),
                access | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if fd < 0 {
            return Err(io::Error::last_os_error().into());
        }
        // SAFETY: successful openat returned a fresh exclusively owned FD.
        Ok(unsafe { OwnedFd::from_raw_fd(fd) })
    }
}

fn components(path: &Path, budget: &mut usize) -> Result<VecDeque<OsString>> {
    let bytes = path.as_os_str().as_bytes();
    *budget = budget.checked_add(bytes.len()).ok_or_else(invalid)?;
    if bytes.contains(&0) {
        return Err(RootedFsError::PathContainsNul);
    }
    if *budget > MAX_RESOLUTION_BYTES {
        return Err(invalid().into());
    }
    // Do not use Path::components: '..' and '.' retain native traversal meaning,
    // including after a symlink target, rather than lexical cancellation.
    Ok(bytes
        .split(|byte| *byte == b'/')
        .filter(|name| !name.is_empty())
        .map(|name| OsStr::from_bytes(name).to_os_string())
        .collect())
}

fn push(
    records: &mut Vec<Observation>,
    name: OsString,
    named: NativeObservation,
    effective: NativeObservation,
    target: Option<LinkTarget>,
) -> Result<()> {
    if records.len() == MAX_STEPS {
        return Err(invalid().into());
    }
    let parent = if records.is_empty() {
        [0; 32]
    } else {
        record_key(records.len() as u64 - 1)
    };
    records.push(Observation {
        objects: super::object_versions::ObjectIds::default(),
        parent,
        name,
        named,
        effective,
        followed: target.is_some(),
        object_key: None,
        followed_object_key: None,
        target,
        resolution_start: 0,
        resolution: Vec::new(),
    });
    Ok(())
}

pub(in crate::rooted_fs) fn acquire(
    path: PathBuf,
    contents: bool,
    follow: bool,
) -> Result<BoundSource> {
    if path.as_os_str().is_empty() {
        return Err(io::Error::from_raw_os_error(libc::ENOENT).into());
    }
    let absolute = path.is_absolute();
    let start = directory_at(libc::AT_FDCWD, OsStr::new(if absolute { "/" } else { "." }))?;
    let (cwd, mut directory) = if absolute {
        (None, start)
    } else {
        let directory = start.try_clone()?;
        (Some(Arc::new(start)), directory)
    };
    let native = NativeObservation::from_stat(&stat_fd(directory.as_raw_fd())?)?;
    let mut records = Vec::new();
    push(&mut records, OsString::new(), native, native, None)?;
    let mut budget = 0;
    let mut pending = components(&path, &mut budget)?;
    let requires_directory =
        path.as_os_str().as_bytes().ends_with(b"/") || path.as_os_str().as_bytes().ends_with(b"/.");
    let mut links = 0;
    let mut leaf = None;
    let mut selected_link: Option<SelectedLink> = None;
    let mut followed_leaf = None;
    while let Some(name) = pending.pop_front() {
        let named =
            NativeObservation::from_stat(&stat_at_no_follow(directory.as_raw_fd(), &name)?)?;
        let last = pending.is_empty();
        if last
            && named.kind != libc::S_IFDIR as u64
            && !requires_directory
            && !(named.kind == libc::S_IFLNK as u64 && follow)
        {
            if let Some(selected) = selected_link.take() {
                let mut original = inspect_selected(
                    selected.parent.as_raw_fd(),
                    Path::new(&selected.name),
                    named,
                    object_key(directory.as_raw_fd(), Some(&name))?,
                )?;
                if !original.named.matches(selected.named, true)
                    || original.target.as_ref() != Some(&selected.target)
                    || !original.effective.matches(named, true)
                {
                    return Err(RootedFsError::RootChanged(path));
                }
                original.objects = super::object_versions::ObjectIds::selected(
                    selected.parent.as_raw_fd(),
                    &original,
                    directory.as_raw_fd(),
                )?;
                // Retain the entire native target resolution, including its
                // terminal parent/name. The operational ROOT remains the
                // ORIGINAL selected link's parent, never its effective parent.
                push(&mut records, name, named, named, None)?;
                followed_leaf = Some((
                    selected.prefix_records as u64 - 1,
                    OriginalFollowedLeaf {
                        observation: key([0; 32], &selected.name),
                        terminal: records.len() as u64 - 1,
                    },
                ));
                directory = selected.parent;
                leaf = Some((selected.name, original));
            } else {
                let original = super::object_versions::inspect_captured(
                    ResolutionRoot::Held(directory.as_raw_fd()),
                    directory.as_raw_fd(),
                    Path::new(&name),
                    false,
                )?;
                if !original.named.matches(named, true) {
                    return Err(RootedFsError::RootChanged(path));
                }
                leaf = Some((name, original));
            }
            break;
        }
        if named.kind == libc::S_IFLNK as u64 {
            links += 1;
            if links > MAX_LINKS {
                return Err(io::Error::from_raw_os_error(libc::ELOOP).into());
            }
            let target = target_at(directory.as_raw_fd(), &name)?;
            let after =
                NativeObservation::from_stat(&stat_at_no_follow(directory.as_raw_fd(), &name)?)?;
            if !named.matches(after, true) || target_at(directory.as_raw_fd(), &name)? != target {
                return Err(RootedFsError::RootChanged(path));
            }
            if last && !requires_directory && selected_link.is_none() {
                selected_link = Some(SelectedLink {
                    parent: directory.try_clone()?,
                    name: name.clone(),
                    named,
                    target: target.clone(),
                    prefix_records: records.len(),
                });
            }
            let mut expansion = components(&target, &mut budget)?;
            push(&mut records, name, named, named, Some(target.clone()))?;
            if target.is_absolute() {
                directory = directory_at(libc::AT_FDCWD, OsStr::new("/"))?;
                let root = NativeObservation::from_stat(&stat_fd(directory.as_raw_fd())?)?;
                push(&mut records, OsString::from("/"), root, root, None)?;
            }
            expansion.append(&mut pending);
            pending = expansion;
            continue;
        }
        if named.kind != libc::S_IFDIR as u64 {
            return Err(io::Error::from_raw_os_error(libc::ENOTDIR).into());
        }
        let next = directory_at(directory.as_raw_fd(), &name)?;
        let opened = NativeObservation::from_stat(&stat_fd(next.as_raw_fd())?)?;
        let after = stat_at_no_follow(directory.as_raw_fd(), &name)?;
        if !named.same_binding(opened) || !named.same_binding_as_stat(&after) {
            return Err(RootedFsError::RootChanged(path));
        }
        push(&mut records, name, named, opened, None)?;
        directory = next;
    }
    drop(selected_link);
    // Acquire the actual tree/leaf-parent FD through the original resolution,
    // never by reopening the operator pathname after classification.
    let root_fd = open_dir_at(directory.as_raw_fd(), OsStr::new("."))?;
    let held = NativeObservation::from_stat(&stat_fd(root_fd.as_raw_fd())?)?;
    if !held.same_binding_as_stat(&stat_fd(directory.as_raw_fd())?) {
        return Err(RootedFsError::RootChanged(path));
    }
    drop(directory);
    let (root_path, shape) = match &leaf {
        Some((leaf, _)) => {
            let name = RelativePath::new(PathBuf::from(leaf))
                .map_err(|_| RootedFsError::InvalidRelativePath)?;
            let parent = path
                .parent()
                .filter(|parent| !parent.as_os_str().is_empty())
                .unwrap_or(Path::new("."));
            (parent.to_path_buf(), SourceShape::Leaf { name })
        }
        None => {
            let basename = if contents {
                None
            } else {
                path.file_name()
                    .map(|name| RelativePath::new(PathBuf::from(name)))
                    .transpose()
                    .map_err(|_| RootedFsError::InvalidRelativePath)?
            };
            (path, SourceShape::Directory { basename })
        }
    };
    // The ephemeral transcript is bounded by operand bytes, 40 link hops and
    // MAX_STEPS, not tree size. Delay ALL scratch writes until its actual held
    // root qualifies the scratch location; then discard the temporary records.
    let guard = File::from(root_fd.try_clone()?);
    crate::engine::scan_sort::validate_scratch_root(&guard, &tempfile::env::temp_dir())?;
    drop(guard);
    let mut catalogue = Catalogue::new(root_fd.as_raw_fd())?;
    let start = catalogue.end;
    let count = records.len() as u64;
    let locators = records
        .iter()
        .map(|record| catalogue.append_observation(record))
        .collect::<Result<Box<[_]>>>()?;
    drop(records);
    catalogue.operator = Some(OriginalAddress {
        cwd,
        locators,
        start,
        end: catalogue.end,
        root: followed_leaf.map_or(count - 1, |(parent, _)| parent),
        followed_leaf: followed_leaf.map(|(_, leaf)| leaf),
    });
    if let Some((name, original)) = leaf {
        catalogue.insert(key([0; 32], &name), &original)?;
    }
    let mut rooted = RootedFs::from_operand_fd(root_path, root_fd);
    catalogue.begin()?;
    catalogue.validate_operator(&rooted, LeafData::CurrentRun)?;
    catalogue.healthy = true;
    rooted.source_path_continuity = true;
    *rooted
        .source_observations
        .lock()
        .map_err(|_| RootedFsError::SourceCatalogueTerminal)? =
        CatalogueState::Active(Box::new(catalogue));
    Ok(BoundSource { rooted, shape })
}

impl Catalogue {
    pub(super) fn selected_terminal(
        &mut self,
        rooted: &RootedFs,
        path: &Path,
    ) -> Result<Option<TerminalBinding>> {
        self.selected_terminal_for_binding(rooted, path, BindingCheck::Original(true))
    }

    pub(super) fn selected_terminal_for_binding(
        &mut self,
        rooted: &RootedFs,
        path: &Path,
        check: BindingCheck,
    ) -> Result<Option<TerminalBinding>> {
        let Some(leaf) = self
            .operator
            .as_ref()
            .and_then(|address| address.followed_leaf)
        else {
            return Ok(None);
        };
        if leaf.observation != path_key(path) {
            return Ok(None);
        }
        if self.scope != Some(SourceRootProtection::SelectedLeafAnchor)
            || self.selected != Some(path_key(path))
        {
            return Err(RootedFsError::SourceFollowUnsupported(path.to_path_buf()));
        }
        match check {
            BindingCheck::Original(_) => self.replay_address(rooted, LeafData::CurrentRun),
            BindingCheck::Input => {
                let result = self.walk_operator(rooted, ReplayPurpose::Bindings);
                match self.operator_result(rooted, result)? {
                    ReplayedAddress::Address(terminal) => Ok(terminal.map(|terminal| *terminal)),
                    ReplayedAddress::Root(_) => Err(invalid().into()),
                }
            }
        }
    }

    fn validate_operator(
        &mut self,
        rooted: &RootedFs,
        data: LeafData,
    ) -> Result<Option<TerminalBinding>> {
        match self.walk_operator(rooted, ReplayPurpose::Address(data))? {
            ReplayedAddress::Address(terminal) => Ok(terminal.map(|terminal| *terminal)),
            ReplayedAddress::Root(_) => Err(invalid().into()),
        }
    }

    fn walk_operator(
        &mut self,
        rooted: &RootedFs,
        purpose: ReplayPurpose<'_>,
    ) -> Result<ReplayedAddress> {
        let data = match purpose {
            ReplayPurpose::Address(data) => data,
            ReplayPurpose::Bindings
            | ReplayPurpose::Root
            | ReplayPurpose::DirectoryPolicy { .. }
            | ReplayPurpose::SymlinkEffect(_)
            | ReplayPurpose::NamespaceEffect(_) => LeafData::CurrentRun,
        };
        let address = self
            .operator
            .as_ref()
            .ok_or(RootedFsError::SourceCatalogueTerminal)?;
        let (count, start, end, root) = (
            address.locators.len() as u64,
            address.start,
            address.end,
            address.root,
        );
        let cwd = address.cwd.clone();
        let leaf = address.followed_leaf;
        let target = leaf.map(|leaf| leaf.terminal);
        if count == 0
            || count > MAX_STEPS as u64
            || start >= end
            || end > self.end
            || root >= count
            || match target {
                Some(target) => target != count - 1 || root + 1 >= target,
                None => root != count - 1,
            }
        {
            return Err(invalid().into());
        }
        let original_leaf = leaf
            .map(|leaf| -> Result<_> {
                self.get(leaf.observation)?.ok_or_else(|| invalid().into())
            })
            .transpose()?;
        if let Some(original) = &original_leaf {
            if original.parent != [0; 32]
                || key([0; 32], &original.name) != leaf.ok_or_else(invalid)?.observation
                || !original.followed
                || original.named.kind != libc::S_IFLNK as u64
                || original.effective.kind == libc::S_IFDIR as u64
            {
                return Err(invalid().into());
            }
        }
        let mut cursor = None;
        let mut terminal_data = None;
        let mut namespace_excluded = true;
        let mut offset = start;
        let mut previous = [0; 32];
        for ordinal in 0..count {
            let key = record_key(ordinal);
            let locator = self.operator.as_ref().ok_or_else(invalid)?.locators[ordinal as usize];
            let record_offset = u64::from_le_bytes(locator[..8].try_into().map_err(|_| invalid())?);
            let length = u64::from_le_bytes(locator[8..16].try_into().map_err(|_| invalid())?);
            offset = offset.checked_add(length).ok_or_else(invalid)?;
            if record_offset != offset - length || offset > end {
                return Err(invalid().into());
            }
            // Authenticate before decoding names/targets or making any syscall
            // selected by scratch contents. Count/exhaustion stay run-owned.
            let record = self.read_locator(locator)?;
            if record.parent != previous
                || record.object_key.is_some()
                || record.followed_object_key.is_some()
            {
                return Err(invalid().into());
            }
            if target.is_some() && ordinal == root + 1 {
                let original = original_leaf.as_ref().ok_or_else(invalid)?;
                if record.name != original.name
                    || record.named != original.named
                    || record.target != original.target
                    || !record.followed
                {
                    return Err(invalid().into());
                }
            }
            // A followed selected leaf leaves this original LINK parent in
            // the middle of the tape. Its FD never becomes the target parent.
            if target.is_some()
                && ordinal == root
                && !record
                    .effective
                    .same_binding_as_stat(&stat_fd(rooted.root_fd.as_raw_fd())?)
            {
                return Err(RootedFsError::RootChanged(
                    rooted.root_path.as_ref().clone(),
                ));
            }
            if ordinal == 0 || record.name == OsStr::new("/") {
                if record.target.is_some()
                    || record.followed
                    || (ordinal == 0 && !record.name.is_empty())
                {
                    return Err(invalid().into());
                }
                let next = directory_at(
                    libc::AT_FDCWD,
                    OsStr::new(if ordinal == 0 && cwd.is_some() {
                        "."
                    } else {
                        "/"
                    }),
                )?;
                if !record
                    .effective
                    .same_binding_as_stat(&stat_fd(next.as_raw_fd())?)
                {
                    return Err(RootedFsError::RootChanged(
                        rooted.root_path.as_ref().clone(),
                    ));
                }
                cursor = Some(if ordinal == 0 {
                    match &cwd {
                        Some(cwd) => {
                            if !record
                                .effective
                                .same_binding_as_stat(&stat_fd(cwd.as_raw_fd())?)
                            {
                                return Err(RootedFsError::RootChanged(
                                    rooted.root_path.as_ref().clone(),
                                ));
                            }
                            cwd.try_clone()?
                        }
                        None => next,
                    }
                } else {
                    next
                });
            } else {
                let directory = cursor.as_ref().ok_or_else(invalid)?;
                let current = NativeObservation::from_stat(&stat_at_no_follow(
                    directory.as_raw_fd(),
                    &record.name,
                )?)?;
                // Only a successor may release the prior FILE data identity.
                // The terminal native name and all original DIR/LINK bindings
                // remain authoritative; FILE object/data is captured per run,
                // just as for an ordinary selected FILE (including replacement).
                let refresh_file = data == LeafData::NewRun
                    && target == Some(ordinal)
                    && record.named.kind == libc::S_IFREG as u64;
                let matches = if refresh_file {
                    current.kind == libc::S_IFREG as u64
                } else {
                    record.named.matches(
                        current,
                        record.followed
                            || (target == Some(ordinal)
                                && !matches!(
                                    purpose,
                                    ReplayPurpose::Bindings | ReplayPurpose::NamespaceEffect(_)
                                )),
                    )
                };
                if !matches {
                    if data == LeafData::CurrentRun
                        && target == Some(ordinal)
                        && record.named.kind == libc::S_IFREG as u64
                        && current.kind == libc::S_IFREG as u64
                    {
                        return Err(self.changed(
                            original_leaf
                                .as_ref()
                                .ok_or_else(invalid)?
                                .name
                                .clone()
                                .into(),
                        ));
                    }
                    return Err(RootedFsError::RootChanged(
                        rooted.root_path.as_ref().clone(),
                    ));
                }
                if let ReplayPurpose::NamespaceEffect(binding) = purpose {
                    if record.named.kind != libc::S_IFDIR as u64 {
                        // Compare this authenticated prefix binding to DEST;
                        // never use this projection to capture a SOURCE input.
                        if namespace_excluded {
                            namespace_excluded = match effect_key(directory.as_raw_fd(), None)? {
                                Some(parent) => binding.excludes_name(
                                    directory.as_raw_fd(),
                                    parent,
                                    &record.name,
                                )?,
                                None => false,
                            };
                        }
                        // A denied destination name is not a reason to skip
                        // validation of later source bindings in this replay.
                    }
                }
                if let Some(target) = &record.target {
                    if !record.followed
                        || record.named.kind != libc::S_IFLNK as u64
                        || target_at(directory.as_raw_fd(), &record.name)? != *target
                        || !record.named.matches(
                            NativeObservation::from_stat(&stat_at_no_follow(
                                directory.as_raw_fd(),
                                &record.name,
                            )?)?,
                            true,
                        )
                    {
                        return Err(RootedFsError::RootChanged(
                            rooted.root_path.as_ref().clone(),
                        ));
                    }
                    if let ReplayPurpose::SymlinkEffect(candidate) = purpose {
                        let object = effect_key(directory.as_raw_fd(), Some(&record.name))?
                            .ok_or_else(|| {
                                RootedFsError::SourceEffectUnqualified(
                                    rooted.root_path.as_ref().clone(),
                                )
                            })?;
                        if object.may_alias(candidate) {
                            return Err(RootedFsError::SourceEffectUnqualified(
                                rooted.root_path.as_ref().clone(),
                            ));
                        }
                    }
                } else if target == Some(ordinal) {
                    let original = original_leaf.as_ref().ok_or_else(invalid)?;
                    if record.followed
                        || record.named.kind == libc::S_IFDIR as u64
                        || record.named.kind == libc::S_IFLNK as u64
                        || record.named != record.effective
                        || !original.effective.matches(record.effective, true)
                    {
                        return Err(invalid().into());
                    }
                    // stat_at_no_follow above reached the final target through
                    // every authenticated ORIGINAL native ancestor. Its FILE
                    // observation can seed a new run, never repair this run.
                    // Retain only this temporary qualified parent/name. No
                    // ROOT, mutation or removal authority is created.
                    terminal_data = Some(TerminalBinding {
                        parent: directory.try_clone()?,
                        name: record.name.clone(),
                        object_key: object_key(directory.as_raw_fd(), Some(&record.name))?,
                        stat: stat_at_no_follow(directory.as_raw_fd(), &record.name)?,
                    });
                    if data == LeafData::CurrentRun
                        && terminal_data.as_ref().ok_or_else(invalid)?.object_key
                            != original.followed_object_key
                    {
                        return Err(self.changed(original.name.clone().into()));
                    }
                    if !current.matches(
                        NativeObservation::from_stat(
                            &terminal_data.as_ref().ok_or_else(invalid)?.stat,
                        )?,
                        true,
                    ) {
                        return Err(self.changed(original.name.clone().into()));
                    }
                } else {
                    if record.followed || record.named.kind != libc::S_IFDIR as u64 {
                        return Err(invalid().into());
                    }
                    // The last directory is already genuinely held. Binding
                    // validation needs named metadata, not fresh search/read
                    // permission on that root (e.g. a later mode-000 census).
                    if ordinal == count - 1
                        && matches!(
                            purpose,
                            ReplayPurpose::Address(_)
                                | ReplayPurpose::Bindings
                                | ReplayPurpose::NamespaceEffect(_)
                        )
                    {
                        let after = stat_at_no_follow(directory.as_raw_fd(), &record.name)?;
                        if !record.named.same_binding_as_stat(&after)
                            || !record
                                .effective
                                .same_binding_as_stat(&stat_fd(rooted.root_fd.as_raw_fd())?)
                        {
                            return Err(RootedFsError::RootChanged(
                                rooted.root_path.as_ref().clone(),
                            ));
                        }
                        if offset != end {
                            return Err(invalid().into());
                        }
                        if !namespace_excluded {
                            return Err(RootedFsError::SourceEffectUnqualified(
                                rooted.root_path.as_ref().clone(),
                            ));
                        }
                        return Ok(ReplayedAddress::Address(None));
                    }
                    let next = directory_at(directory.as_raw_fd(), &record.name)?;
                    let after = stat_at_no_follow(directory.as_raw_fd(), &record.name)?;
                    if !record.named.same_binding_as_stat(&after)
                        || !record
                            .effective
                            .same_binding_as_stat(&stat_fd(next.as_raw_fd())?)
                    {
                        return Err(RootedFsError::RootChanged(
                            rooted.root_path.as_ref().clone(),
                        ));
                    }
                    cursor = Some(next);
                }
            }
            if let ReplayPurpose::DirectoryPolicy {
                object: candidate,
                #[cfg(target_os = "linux")]
                device,
            } = purpose
            {
                let fd = cursor.as_ref().ok_or_else(invalid)?.as_raw_fd();
                // Protect logical ancestors before a symlink as well as
                // physical ones. On Linux an unqualified directory in a
                // different device view (e.g. a container's overlay root)
                // need not expose a native handle. Bind views of the same
                // directory retain st_dev and still require the native check.
                let overlaps = match effect_key(fd, None)? {
                    Some(object) => object.may_alias(candidate),
                    #[cfg(target_os = "linux")]
                    None => stat_fd(fd)?.st_dev == device,
                    #[cfg(not(target_os = "linux"))]
                    None => true,
                };
                if overlaps {
                    return Err(RootedFsError::SourceEffectUnqualified(
                        rooted.root_path.as_ref().clone(),
                    ));
                }
            }
            if ordinal == root
                && !matches!(
                    purpose,
                    ReplayPurpose::Address(_)
                        | ReplayPurpose::Bindings
                        | ReplayPurpose::NamespaceEffect(_)
                )
            {
                if ordinal == count - 1 && offset != end {
                    return Err(invalid().into());
                }
                // The root-address exception ends here, even when the original
                // operand followed a selected FILE outside this LINK parent.
                return Ok(ReplayedAddress::Root(cursor.ok_or_else(invalid)?));
            }
            previous = key;
        }
        if offset != end
            || (target.is_none()
                && native_stat_binding(&stat_fd(cursor.as_ref().ok_or_else(invalid)?.as_raw_fd())?)
                    != native_stat_binding(&stat_fd(rooted.root_fd.as_raw_fd())?))
        {
            return Err(RootedFsError::RootChanged(
                rooted.root_path.as_ref().clone(),
            ));
        }
        if !namespace_excluded {
            return Err(RootedFsError::SourceEffectUnqualified(
                rooted.root_path.as_ref().clone(),
            ));
        }
        Ok(ReplayedAddress::Address(terminal_data.map(Box::new)))
    }
}

impl CatalogueState {
    fn validate_operator(
        &mut self,
        rooted: &RootedFs,
        data: LeafData,
    ) -> Result<Option<TerminalBinding>> {
        self.active()?.begin()?;
        let observed = self.replay_operator(rooted, data)?;
        self.active()?.healthy = true;
        Ok(observed)
    }

    /// The inventory batch owns the locked, unhealthy catalogue until both
    /// original-address barriers and all native bindings have succeeded.
    pub(super) fn validate_original_bindings(&mut self, rooted: &RootedFs) -> Result<()> {
        let catalogue = self.active()?;
        let result = catalogue.walk_operator(rooted, ReplayPurpose::Bindings);
        catalogue.operator_result(rooted, result).map(|_| ())
    }

    fn replay_operator(
        &mut self,
        rooted: &RootedFs,
        data: LeafData,
    ) -> Result<Option<TerminalBinding>> {
        self.active()?.replay_address(rooted, data)
    }
}

impl Catalogue {
    fn operator_changed(&mut self, rooted: &RootedFs) -> RootedFsError {
        let path = rooted.root_path.as_ref().clone();
        let Ok(mut lifetime) = self.lifetime.lock() else {
            return RootedFsError::SourceCatalogueTerminal;
        };
        *lifetime = Some(path.clone());
        RootedFsError::RootChanged(path)
    }

    /// `inspect_selected` observes only the original named LINK, never the
    /// effective FILE's mutable DATA. Its failures cannot authorize CHILD retry.
    pub(super) fn original_link_result(
        &mut self,
        rooted: &RootedFs,
        path: &Path,
        result: Result<Observation>,
    ) -> Result<Observation> {
        let observed = match result {
            Err(RootedFsError::SourceBindingChanged(_)) => {
                return Err(self.operator_changed(rooted));
            }
            result => result?,
        };
        let original = self.require(path)?;
        if !original.named.matches(observed.named, true) || original.target != observed.target {
            return Err(self.operator_changed(rooted));
        }
        Ok(observed)
    }

    fn replay_address(
        &mut self,
        rooted: &RootedFs,
        data: LeafData,
    ) -> Result<Option<TerminalBinding>> {
        let result = self.validate_operator(rooted, data);
        self.operator_result(rooted, result)
    }

    /// A native object AND mounted view must corroborate the original held
    /// ROOT. This permits a read-only reset, not namespace ancestry claims.
    pub(super) fn qualify_absolute_root(
        &mut self,
        rooted: &RootedFs,
        address: &LinkTarget,
        path: &Path,
    ) -> Result<following::RootReset> {
        let unsupported = || RootedFsError::SourceFollowUnsupported(path.to_path_buf());
        let original = self.require(Path::new(""))?;
        let expected_key = original.object_key.ok_or_else(unsupported)?;
        let matches_root = |fd| -> Result<bool> {
            Ok(original.effective.same_binding_as_stat(&stat_fd(fd)?)
                && object_key(fd, None)? == Some(expected_key))
        };
        let has_operator = self.operator.is_some();
        let result = (|| {
            if !matches_root(rooted.root_fd.as_raw_fd())? {
                return Err(RootedFsError::RootChanged(
                    rooted.root_path.as_ref().clone(),
                ));
            }
            if has_operator {
                let ReplayedAddress::Root(reached) =
                    self.walk_operator(rooted, ReplayPurpose::Root)?
                else {
                    return Err(invalid().into());
                };
                if !matches_root(reached.as_raw_fd())? {
                    return Err(RootedFsError::RootChanged(
                        rooted.root_path.as_ref().clone(),
                    ));
                }
            }
            Ok(())
        })();
        self.operator_result(rooted, result)?;
        if !has_operator || address.as_os_str() != rooted.root_path.as_os_str() {
            // A returned pathname is only a candidate. Do not walk arbitrary
            // target prefixes or adopt a new ROOT after pathname projection.
            if following::native_root_address(rooted.root_fd.as_raw_fd())?.as_ref() != Some(address)
            {
                return Err(unsupported());
            }
            let result = (|| {
                let mut budget = 0;
                let mut cursor = directory_at(libc::AT_FDCWD, OsStr::new("/"))?;
                for name in components(address, &mut budget)? {
                    cursor = directory_at(cursor.as_raw_fd(), &name)?;
                }
                if !matches_root(cursor.as_raw_fd())?
                    || following::native_root_address(rooted.root_fd.as_raw_fd())?.as_ref()
                        != Some(address)
                {
                    return Err(unsupported());
                }
                Ok(())
            })();
            result.map_err(|error| match error {
                RootedFsError::Io(error)
                    if matches!(
                        error.raw_os_error(),
                        Some(libc::ENOENT | libc::ENOTDIR | libc::ELOOP)
                    ) =>
                {
                    unsupported()
                }
                error => error,
            })?;
        }
        Ok(following::RootReset {
            address: address.clone(),
            named: original.effective,
            object_key: expected_key,
        })
    }

    pub(super) fn excludes_operator_ancestors(
        &mut self,
        rooted: &RootedFs,
        candidate: NativeObjectKey,
        #[cfg(target_os = "linux")] device: libc::dev_t,
    ) -> Result<bool> {
        if self.operator.is_none() {
            return Ok(false);
        }
        let result = self.walk_operator(
            rooted,
            ReplayPurpose::DirectoryPolicy {
                object: candidate,
                #[cfg(target_os = "linux")]
                device,
            },
        );
        match self.operator_result(rooted, result) {
            Ok(_) => Ok(true),
            // An overlapping/unqualified effect is not damaged SOURCE evidence.
            Err(RootedFsError::SourceEffectUnqualified(_)) => Ok(false),
            Err(error) => Err(error),
        }
    }

    pub(super) fn excludes_operator_namespace(
        &mut self,
        rooted: &RootedFs,
        binding: NamespaceEffect<'_>,
    ) -> Result<bool> {
        if self.operator.is_none() {
            return Ok(true);
        }
        let result = self.walk_operator(rooted, ReplayPurpose::NamespaceEffect(binding));
        match self.operator_result(rooted, result) {
            Ok(_) => Ok(true),
            Err(RootedFsError::SourceEffectUnqualified(_)) => Ok(false),
            Err(error) => Err(error),
        }
    }

    pub(super) fn excludes_operator_links(
        &mut self,
        rooted: &RootedFs,
        candidate: NativeObjectKey,
    ) -> Result<bool> {
        if self.operator.is_none() {
            // Held-only roots have no original operator-prefix LINK bindings.
            return Ok(true);
        }
        let result = self.walk_operator(rooted, ReplayPurpose::SymlinkEffect(candidate));
        match self.operator_result(rooted, result) {
            Ok(_) => Ok(true),
            Err(RootedFsError::SourceEffectUnqualified(_)) => Ok(false),
            Err(error) => Err(error),
        }
    }

    fn operator_result<T>(&mut self, rooted: &RootedFs, result: Result<T>) -> Result<T> {
        // Failed native lookup is a root-change error, not permission to retry
        // acquisition. Scratch/authentication errors keep their typed cause.
        match result {
            Err(RootedFsError::RootChanged(_)) => Err(self.operator_changed(rooted)),
            Err(RootedFsError::Io(error))
                if matches!(
                    error.raw_os_error(),
                    Some(libc::ENOENT | libc::ENOTDIR | libc::ELOOP)
                ) =>
            {
                Err(self.operator_changed(rooted))
            }
            Err(error) => Err(error),
            Ok(observed) => Ok(observed),
        }
    }
}

#[cfg(test)]
#[path = "operator_tests.rs"]
mod tests;

impl RootedFs {
    /// Read-only operations use the authenticated terminal cursor, never a
    /// lexical reopen. The target parent/name cannot authorize selected unlink.
    fn with_source_follow_binding<T>(
        &self,
        path: &RelativePath,
        follow: bool,
        read: impl FnOnce(RawFd, &OsStr, &libc::stat) -> Result<T>,
    ) -> Result<T> {
        self.with_source_binding(path, follow, BindingCheck::Original(true), read)
    }

    fn with_source_input_binding<T>(
        &self,
        path: &RelativePath,
        read: impl FnOnce(RawFd, &OsStr, &libc::stat) -> Result<T>,
    ) -> Result<T> {
        self.with_source_binding(path, true, BindingCheck::Input, read)
    }

    fn with_source_binding<T>(
        &self,
        path: &RelativePath,
        follow: bool,
        check: BindingCheck,
        read: impl FnOnce(RawFd, &OsStr, &libc::stat) -> Result<T>,
    ) -> Result<T> {
        self.verify_source_root_path_blocking()?;
        if self.uses_direct_source_address() {
            {
                let mut owner = self
                    .source_observations
                    .lock()
                    .map_err(|_| RootedFsError::SourceCatalogueTerminal)?;
                if matches!(*owner, CatalogueState::Unstarted) {
                    return Err(RootedFsError::SourceFollowUnsupported(
                        path.as_path().to_path_buf(),
                    ));
                }
                owner.active()?;
            }
            let (parent, name) = self.direct_input_parent(path)?;
            let stat = stat_at_no_follow(parent.as_raw_fd(), &name)
                .map_err(|error| self.direct_input_error(path, error))?;
            if follow && stat.st_mode & libc::S_IFMT == libc::S_IFLNK {
                return Err(RootedFsError::SourceFollowUnsupported(
                    path.as_path().to_path_buf(),
                ));
            }
            let before = NativeObservation::from_stat(&stat)?;
            #[cfg(test)]
            self.pause_mutation(PublicationPausePoint::AfterSourceBinding);
            #[cfg(test)]
            self.pause_mutation(PublicationPausePoint::AfterSourceValidation);
            let value = read(parent.as_raw_fd(), &name, &stat).map_err(|error| match error {
                RootedFsError::SourceBindingChanged(_) => self.changed_source_read(path),
                other => other,
            })?;
            self.verify_source_root_path_blocking()?;
            let (after_parent, after_name) = self.direct_input_parent(path)?;
            let after_stat = stat_at_no_follow(after_parent.as_raw_fd(), &after_name)
                .map_err(|error| self.direct_input_error(path, error))?;
            let after = NativeObservation::from_stat(&after_stat)?;
            if !before.matches(after, true) {
                return Err(self.changed_source_read(path));
            }
            return Ok(value);
        }
        let mut owner = self
            .source_observations
            .lock()
            .map_err(|_| RootedFsError::SourceCatalogueTerminal)?;
        if matches!(*owner, CatalogueState::Unstarted) {
            return Err(RootedFsError::SourceFollowUnsupported(
                path.as_path().to_path_buf(),
            ));
        }
        let c = owner.active()?;
        c.begin()?;
        let original = c.require(path.as_path())?;
        if follow && original.named.kind == libc::S_IFLNK as u64 && !original.followed {
            return Err(RootedFsError::SourceFollowUnsupported(
                path.as_path().to_path_buf(),
            ));
        }
        let result = c.native_binding(self, path.as_path(), check);
        let binding = c
            .native_result(result)?
            .ok_or(RootedFsError::InvalidRelativePath)?;
        #[cfg(test)]
        self.pause_mutation(PublicationPausePoint::AfterSourceBinding);
        if matches!(check, BindingCheck::Original(_))
            && !original
                .effective
                .matches(NativeObservation::from_stat(&binding.stat)?, true)
        {
            return Err(c.changed(path.as_path().to_path_buf()));
        }
        #[cfg(test)]
        self.pause_mutation(PublicationPausePoint::AfterSourceValidation);
        let result = read(binding.parent.as_raw_fd(), &binding.name, &binding.stat);
        let value = c.native_result(result)?;
        let result = c.native_binding(self, path.as_path(), check);
        let after = c
            .native_result(result)?
            .ok_or(RootedFsError::InvalidRelativePath)?;
        if matches!(check, BindingCheck::Input)
            && NativeObservation::from_stat(&binding.stat)?
                != NativeObservation::from_stat(&after.stat)?
        {
            return Err(c.changed(path.as_path().to_path_buf()));
        }
        if self.source_path_continuity && matches!(check, BindingCheck::Original(_)) {
            c.replay_address(self, LeafData::CurrentRun)?;
        }
        c.healthy = true;
        Ok(value)
    }

    pub(crate) fn source_input_identity_blocking(
        &self,
        path: &RelativePath,
    ) -> Result<Option<EntryIdentity>> {
        self.with_source_input_binding(path, |_, _, stat| {
            let kind = match stat.st_mode & libc::S_IFMT {
                libc::S_IFDIR => EntryKind::Directory,
                libc::S_IFLNK => EntryKind::Symlink,
                _ => EntryKind::File,
            };
            Ok(crate::endpoint::source_identity::stat_identity(stat, kind))
        })
    }

    pub(crate) fn source_metadata_following_blocking(
        &self,
        path: &RelativePath,
    ) -> Result<crate::endpoint::FileMetadata> {
        self.source_scan_metadata_blocking(path, true)
    }

    pub(crate) fn source_scan_metadata_blocking(
        &self,
        path: &RelativePath,
        follow: bool,
    ) -> Result<crate::endpoint::FileMetadata> {
        self.with_source_follow_binding(path, follow, |_, _, stat| Self::metadata_from_stat(stat))
    }

    /// All basic fields come from one actual no-follow stat under the retained
    /// terminal parent. macOS O_EVTONLY still requires read permission, so basic
    /// metadata must not open the leaf at all. This grants no payload authority.
    pub(crate) fn capture_source_file_metadata_blocking(
        &self,
        path: &RelativePath,
        expected: EntryIdentity,
        size: u64,
        flags: bool,
    ) -> Result<(crate::endpoint::FileMetadata, Option<u32>)> {
        self.with_source_input_binding(path, |_, _, stat| {
            if stat.st_mode & libc::S_IFMT != libc::S_IFREG
                || crate::endpoint::source_identity::stat_identity(stat, EntryKind::File)
                    != Some(expected)
                || u64::try_from(stat.st_size).ok() != Some(size)
            {
                return Err(RootedFsError::SourceBindingChanged(
                    path.as_path().to_path_buf(),
                ));
            }
            #[cfg(target_os = "macos")]
            let flags = flags.then_some(stat.st_flags);
            #[cfg(not(target_os = "macos"))]
            let flags = if flags {
                return Err(RootedFsError::UnsupportedPlatform);
            } else {
                None
            };
            Ok((Self::metadata_from_stat(stat)?, flags))
        })
    }

    /// Capture directory metadata without retaining a SOURCE input. Extended
    /// fields share one qualified FD and one strict current-version window;
    /// earlier descendant activity is not an immutable directory snapshot.
    pub(crate) fn capture_source_directory_metadata_blocking(
        &self,
        path: &RelativePath,
        expected: EntryIdentity,
        request: super::super::DirectoryPreservationRequest,
    ) -> Result<(
        crate::endpoint::FileMetadata,
        super::super::DirectoryPreservation,
    )> {
        let changed = || RootedFsError::SourceBindingChanged(path.as_path().to_path_buf());
        let (metadata, version, file, flags) =
            self.with_source_follow_binding(path, true, |parent, name, stat| {
                if stat.st_mode & libc::S_IFMT != libc::S_IFDIR
                    || crate::endpoint::source_identity::stat_identity(stat, EntryKind::Directory)
                        != Some(expected)
                {
                    return Err(changed());
                }
                let mut metadata = Self::metadata_from_stat(stat)?;
                // Directory byte extent is not a transport input or a plan size.
                metadata.size = 0;
                #[cfg(target_os = "macos")]
                let flags = request.bsd_flags.then_some(stat.st_flags);
                #[cfg(not(target_os = "macos"))]
                let flags = if request.bsd_flags {
                    return Err(RootedFsError::UnsupportedPlatform);
                } else {
                    None
                };
                let version = NativeObservation::from_stat(stat)?;
                let file = if request.xattrs || request.acl {
                    let file = File::from(
                        super::super::scan::open_dir_at(parent, name, path.as_path()).map_err(
                            |error| match error {
                                super::super::scan::RootedScanError::Metadata {
                                    source, ..
                                } => source_read_race(source.into(), path.as_path()),
                                error => io::Error::other(error).into(),
                            },
                        )?,
                    );
                    let opened = stat_fd(file.as_raw_fd())?;
                    if NativeObservation::from_stat(&opened)? != version {
                        return Err(changed());
                    }
                    metadata = Self::metadata_from_stat(&opened)?;
                    metadata.size = 0;
                    Some(file)
                } else {
                    None
                };
                Ok((metadata, version, file, flags))
            })?;
        let Some(file) = file else {
            return Ok((
                metadata,
                super::super::DirectoryPreservation {
                    bsd_flags: flags,
                    ..Default::default()
                },
            ));
        };
        // Track native activity during this actual read without treating the
        // discovery version as an immutable directory snapshot. Registration
        // must happen after the qualified opening releases its binding lock.
        let lease = self.source_activity.read(&file)?;
        let xattrs = request
            .xattrs
            .then(|| super::super::read_xattrs_from_file(&file))
            .transpose()?;
        let acl = request
            .acl
            .then(|| self.read_acl_from_file(&file))
            .transpose()?
            .map(|acl| acl.unwrap_or_default());
        if !lease.verify(&file)? {
            return Err(changed());
        }
        self.with_source_follow_binding(path, true, |_, _, stat| {
            if NativeObservation::from_stat(stat)? != version
                || NativeObservation::from_stat(&stat_fd(file.as_raw_fd())?)? != version
            {
                return Err(changed());
            }
            Ok(())
        })?;
        drop(lease);
        drop(file);
        Ok((
            metadata,
            super::super::DirectoryPreservation {
                xattrs,
                acl,
                bsd_flags: flags,
            },
        ))
    }

    pub(crate) fn open_source_following_blocking(&self, path: &RelativePath) -> Result<File> {
        self.open_source_bound_file(path, BindingCheck::Original(true))
    }

    pub(crate) fn open_source_input_blocking(&self, path: &RelativePath) -> Result<File> {
        if self.uses_direct_source_address() {
            self.verify_source_root_path_blocking()?;
            let (parent, name) = self.direct_input_parent(path)?;
            let before = self.direct_regular_stat(parent.as_raw_fd(), &name, path)?;
            #[cfg(test)]
            self.pause_mutation(PublicationPausePoint::AfterSourceValidation);
            let file = open_file_at(parent.as_raw_fd(), &name)
                .map_err(|error| self.direct_input_error(path, error))?;
            if NativeObservation::from_stat(&before)?
                != NativeObservation::from_stat(&stat_fd(file.as_raw_fd())?)?
            {
                return Err(self.changed_source_read(path));
            }
            return Ok(file);
        }
        self.open_source_bound_file(path, BindingCheck::Input)
    }

    fn direct_input_error(&self, path: &RelativePath, error: RootedFsError) -> RootedFsError {
        match source_read_race(error, path.as_path()) {
            RootedFsError::SourceBindingChanged(_) => self.changed_source_read(path),
            other => other,
        }
    }

    fn direct_input_parent(&self, path: &RelativePath) -> Result<(OwnedFd, OsString)> {
        self.open_parent_blocking(path.as_path())
            .map_err(|error| self.direct_input_error(path, error))
    }

    fn direct_input_stat(&self, path: &RelativePath) -> Result<libc::stat> {
        self.verify_source_root_path_blocking()?;
        let (parent, name) = self.direct_input_parent(path)?;
        self.direct_regular_stat(parent.as_raw_fd(), &name, path)
    }

    fn direct_regular_stat(
        &self,
        parent: RawFd,
        name: &OsStr,
        path: &RelativePath,
    ) -> Result<libc::stat> {
        let stat = stat_at_no_follow(parent, name)
            .map_err(|error| self.direct_input_error(path, error))?;
        if stat.st_mode & libc::S_IFMT != libc::S_IFREG {
            return Err(self.changed_source_read(path));
        }
        Ok(stat)
    }

    pub(crate) fn source_input_removal_state_blocking(
        &self,
        path: &RelativePath,
    ) -> Result<(EntryIdentity, HardlinkSourceState)> {
        self.with_source_input_binding(path, |_, _, stat| {
            let version = crate::endpoint::local_identity::stat_identity(stat, EntryKind::File)
                .ok_or_else(|| RootedFsError::SourceBindingChanged(path.as_path().to_path_buf()))?;
            Ok((version, hardlink_state_from_stat(stat, path.as_path())?))
        })
    }

    pub(crate) fn validate_source_input_binding_blocking(&self, path: &RelativePath) -> Result<()> {
        if self.uses_direct_source_address() {
            return self.direct_input_stat(path).map(|_| ());
        }
        self.with_source_input_binding(path, |_, _, _| Ok(()))
    }

    pub(crate) fn validate_source_input_file_blocking(
        &self,
        path: &RelativePath,
        file: &File,
    ) -> Result<()> {
        if self.uses_direct_source_address() {
            let named = NativeObservation::from_stat(&self.direct_input_stat(path)?)?;
            if named != NativeObservation::from_stat(&stat_fd(file.as_raw_fd())?)? {
                return Err(self.changed_source_read(path));
            }
            return Ok(());
        }
        self.with_source_input_binding(path, |_, _, stat| {
            if NativeObservation::from_stat(stat)?
                != NativeObservation::from_stat(&stat_fd(file.as_raw_fd())?)?
            {
                return Err(RootedFsError::SourceBindingChanged(
                    path.as_path().to_path_buf(),
                ));
            }
            Ok(())
        })
    }

    fn open_source_bound_file(&self, path: &RelativePath, check: BindingCheck) -> Result<File> {
        self.with_source_binding(path, true, check, |parent, name, stat| {
            if stat.st_mode & libc::S_IFMT != libc::S_IFREG {
                return Err(RootedFsError::NotRegularFile(path.as_path().to_path_buf()));
            }
            let file = open_file_at(parent, name)
                .map_err(|error| source_read_race(error, path.as_path()))?;
            let opened = NativeObservation::from_stat(&stat_fd(file.as_raw_fd())?)?;
            let named = NativeObservation::from_stat(
                &stat_at_no_follow(parent, name)
                    .map_err(|error| source_read_race(error, path.as_path()))?,
            )?;
            let expected = NativeObservation::from_stat(stat)?;
            if !expected.matches(opened, true) || !expected.matches(named, true) {
                return Err(RootedFsError::SourceBindingChanged(
                    path.as_path().to_path_buf(),
                ));
            }
            Ok(file)
        })
    }

    pub(crate) fn source_entry_metadata_blocking(
        &self,
        path: &RelativePath,
        request: crate::engine::scan::ScanRequest,
    ) -> Result<crate::engine::domain::Entry> {
        self.with_source_follow_binding(path, request.follow_symlinks, |parent, name, stat| {
            Self::source_entry_from_scan_stat(parent, name, path, request, *stat)
        })
    }

    pub(crate) fn source_entry_from_scan_stat(
        parent: RawFd,
        name: &OsStr,
        path: &RelativePath,
        request: crate::engine::scan::ScanRequest,
        stat: libc::stat,
    ) -> Result<crate::engine::domain::Entry> {
        use super::super::scan::RootedScanError;
        super::super::scan::source_metadata_entry(parent, name, path, request, stat).map_err(
            |error| match error {
                RootedScanError::EntryChanged(_) | RootedScanError::UnstableSymlink(_) => {
                    RootedFsError::SourceBindingChanged(path.as_path().to_path_buf())
                }
                RootedScanError::Metadata { source, .. }
                    if matches!(
                        source.raw_os_error(),
                        Some(libc::ENOENT | libc::ENOTDIR | libc::ELOOP)
                    ) =>
                {
                    RootedFsError::SourceBindingChanged(path.as_path().to_path_buf())
                }
                error => io::Error::other(error).into(),
            },
        )
    }

    /// A new run may observe fresh FILE data and tree children, but never
    /// reacquire operator ancestry or the original selected LINK. Authenticate
    /// and copy original ROOT/DIR/LINK records through the same held descriptor.
    pub(crate) fn next_source_run_blocking(&self) -> Result<Self> {
        self.source_successor_blocking(false)
    }

    pub(crate) fn retry_source_run_blocking(&self) -> Result<Self> {
        let result = self.source_successor_blocking(true);
        if result.is_err() {
            // Failed authentication/native replay is terminal even if someone
            // later restores scratch bytes or operator spellings.
            if let Ok(mut owner) = self.source_observations.lock() {
                if let CatalogueState::Active(catalogue) = &mut *owner {
                    catalogue.run = RunState::Terminal;
                }
            }
        }
        result
    }

    fn source_successor_blocking(&self, retry: bool) -> Result<Self> {
        let mut owner = self
            .source_observations
            .lock()
            .map_err(|_| RootedFsError::SourceCatalogueTerminal)?;
        let original = if retry {
            let CatalogueState::Active(original) = &mut *owner else {
                return Err(RootedFsError::SourceCatalogueTerminal);
            };
            original.check_lifetime()?;
            if original.cancelled.load(Ordering::Acquire)
                || original.run != RunState::SourceRace
                || original.scanning
            {
                return Err(RootedFsError::SourceCatalogueTerminal);
            }
            original
        } else {
            owner.active()?
        };
        if original.scanning {
            original.begin()?;
            return Err(RootedFsError::SourceCatalogueTerminal);
        }
        let data = if retry || original.completed {
            LeafData::NewRun
        } else {
            LeafData::CurrentRun
        };
        // Only this successor transition releases FILE data evidence. Normal
        // begin rejects failure; retry requires a classified terminal race and
        // authenticated provenance, never reviving the failed run.
        let terminal_data = if retry {
            // Authenticate the full retained catalogue without opening CHILD
            // names or repairing scratch. No failed-run observations go live.
            original.check_scratch_extents()?;
            for ordinal in 0..original.count {
                let (key, observation, _) = original.original_at(ordinal)?;
                original.original_path(key, &observation)?;
            }
            original.replay_address(self, data)?
        } else {
            owner.validate_operator(self, data)?
        };
        let CatalogueState::Active(original) = &mut *owner else {
            return Err(RootedFsError::SourceCatalogueTerminal);
        };
        if !retry {
            original.begin()?;
        }
        if !retry && !original.completed {
            original.healthy = true;
            return Ok(self.clone());
        }
        let address = original
            .operator
            .as_ref()
            .ok_or(RootedFsError::SourceOperatorUncaptured)?;
        let cwd = address.cwd.clone();
        let count = address.locators.len();
        let root_ordinal = address.root;
        let leaf = address.followed_leaf;
        let root = original.require(Path::new(""))?;
        let original_leaf = leaf
            .map(|leaf| -> Result<_> {
                let mut record = original.get(leaf.observation)?.ok_or_else(invalid)?;
                let terminal = terminal_data.as_ref().ok_or_else(invalid)?;
                record.effective = NativeObservation::from_stat(&terminal.stat)?;
                record.followed_object_key = terminal.object_key;
                record.objects.effective = super::object_versions::qualify(
                    terminal.parent.as_raw_fd(),
                    terminal.object_key,
                    record.effective,
                )?;
                Ok(record)
            })
            .transpose()?;
        let guard = File::from(self.root_fd.try_clone()?);
        crate::engine::scan_sort::validate_scratch_root(&guard, &tempfile::env::temp_dir())?;
        drop(guard);
        let mut next = Catalogue::empty()?;
        next.lifetime = original.lifetime.clone();
        next.insert([0; 32], &root)?;
        let start = next.end;
        let mut locators = Vec::with_capacity(count);
        let address = original.operator.as_ref().ok_or_else(invalid)?;
        for (ordinal, &locator) in address.locators.iter().enumerate() {
            let mut record = original.read_locator(locator)?;
            if leaf.is_some_and(|leaf| leaf.terminal == ordinal as u64) {
                let observed = NativeObservation::from_stat(
                    &terminal_data.as_ref().ok_or_else(invalid)?.stat,
                )?;
                record.named = observed;
                record.effective = observed;
            }
            locators.push(next.append_observation(&record)?);
        }
        next.operator = Some(OriginalAddress {
            cwd,
            locators: locators.into_boxed_slice(),
            start,
            end: next.end,
            root: root_ordinal,
            followed_leaf: leaf,
        });
        if let Some(original_leaf) = original_leaf {
            next.insert(leaf.ok_or_else(invalid)?.observation, &original_leaf)?;
        }
        next.begin()?;
        next.replay_address(self, LeafData::CurrentRun)?;
        next.healthy = true;
        if !retry {
            original.healthy = true;
        }
        let mut rooted = self.clone();
        rooted.source_observations = Arc::new(std::sync::Mutex::new(CatalogueState::Active(
            Box::new(next),
        )));
        Ok(rooted)
    }

    pub(in crate::rooted_fs) fn validate_operator_address_blocking(&self) -> Result<()> {
        let mut owner = self
            .source_observations
            .lock()
            .map_err(|_| RootedFsError::SourceCatalogueTerminal)?;
        owner.active()?.begin()?;
        owner.validate_original_bindings(self)?;
        owner.active()?.healthy = true;
        Ok(())
    }
}
