//! Native destination facts for SOURCE exclusion, never effect permission.
//! Capturing these facts performs no SOURCE validation and grants no effect.
use super::*;

pub(super) struct NativeFootprint {
    pub(super) parent: native_object::NativeObjectKey,
    pub(super) objects: Vec<native_object::NativeObjectKey>,
    pub(super) additional: SourcePolicyCheck,
    pub(super) empty_directory: Option<empty_directory::EmptyDirectory>,
}

impl SourceEffect<'_> {
    pub(super) fn capture_footprint(&self) -> Result<NativeFootprint> {
        let unknown = || RootedFsError::SourceEffectUnqualified(self.path.to_path_buf());
        let parent = effect_key(self.parent, None)?.ok_or_else(unknown)?;
        // The containing namespace must stay outside the live SOURCE tree.
        // Selected-leaf parent anchors remain neutral. An unequal object key
        // is not ancestry evidence for retirement or directory policy setters.
        let mut objects = vec![parent];
        let mut empty_directory = None;
        let mut additional = SourcePolicyCheck::None;
        match self.kind {
            SourceEffectKind::LeafPublication | SourceEffectKind::NamespaceRetirement => {
                if let Some(stat) = stat_at_optional(self.parent, self.name)? {
                    let old = match stat.st_mode & libc::S_IFMT {
                        libc::S_IFREG | libc::S_IFLNK => {
                            effect_key(self.parent, Some(self.name))?.ok_or_else(unknown)?
                        }
                        libc::S_IFDIR => {
                            if matches!(self.kind, SourceEffectKind::LeafPublication) {
                                let directory =
                                    empty_directory::EmptyDirectory::capture(self, stat)?;
                                let object = directory.object;
                                empty_directory = Some(directory);
                                object
                            } else {
                                // Retirement only attempts rmdir: the kernel
                                // retains children, including completed backups.
                                // Still exclude the actual OLD directory from
                                // protected SOURCE objects before that attempt.
                                effect_key(self.parent, Some(self.name))?.ok_or_else(unknown)?
                            }
                        }
                        _ => return Err(unknown()),
                    };
                    // Retiring a distinct leaf name never writes the OLD
                    // inode's bytes or preservation metadata. Its incidental
                    // link-count/ctime changes do not require inode exclusion.
                    if stat.st_mode & libc::S_IFMT == libc::S_IFDIR {
                        objects.push(old);
                    }
                } else if matches!(self.kind, SourceEffectKind::NamespaceRetirement) {
                    return Err(unknown());
                }
            }
            SourceEffectKind::PrivateLeafMetadata => {
                let fd = self.object.ok_or_else(unknown)?;
                let kind = stat_fd(fd)?.st_mode & libc::S_IFMT;
                if !matches!(kind, libc::S_IFREG | libc::S_IFLNK) {
                    return Err(unknown());
                }
                let object = effect_key(fd, None)?.ok_or_else(unknown)?;
                if kind == libc::S_IFLNK {
                    additional = SourcePolicyCheck::OperatorLinks(object);
                }
                objects.push(object);
            }
            SourceEffectKind::SymlinkMetadata => {
                let opened = if self.object.is_none() {
                    Some(open_symlink_at(self.parent, self.name)?)
                } else {
                    None
                };
                let fd = self
                    .object
                    .or_else(|| opened.as_ref().map(AsRawFd::as_raw_fd))
                    .ok_or_else(unknown)?;
                let held = stat_fd(fd)?;
                let named = stat_at_optional(self.parent, self.name)?.ok_or_else(unknown)?;
                let object = effect_key(fd, None)?.ok_or_else(unknown)?;
                if held.st_mode & libc::S_IFMT != libc::S_IFLNK
                    || held.st_nlink != 1
                    || !staging::same_observation(&held, &named)
                    || effect_key(self.parent, Some(self.name))? != Some(object)
                {
                    return Err(unknown());
                }
                additional = SourcePolicyCheck::OperatorLinks(object);
                objects.push(object);
            }
            SourceEffectKind::PrivateDirectoryMetadata => {
                let fd = self.object.ok_or_else(unknown)?;
                let held = stat_fd(fd)?;
                let named = stat_at_optional(self.parent, self.name)?.ok_or_else(unknown)?;
                if held.st_mode & libc::S_IFMT != libc::S_IFDIR
                    || !staging::same_inode(&held, &named)
                    || crate::fs_util::directory_stream::DirectoryStream::open(fd)?
                        .next()
                        .transpose()?
                        .is_some()
                {
                    return Err(unknown());
                }
                let object = effect_key(fd, None)?.ok_or_else(unknown)?;
                if effect_key(self.parent, Some(self.name))? != Some(object) {
                    return Err(unknown());
                }
                objects.push(object);
            }
            SourceEffectKind::DirectoryNamespaceChange => {
                if stat_at_optional(self.parent, self.name)?.is_some() {
                    return Err(unknown());
                }
            }
            SourceEffectKind::InodeMetadata => {
                let named = stat_at_optional(self.parent, self.name)?.ok_or_else(unknown)?;
                // Regular objects cannot contain SOURCE ancestors. Directories
                // still require live scope and operator-ancestor exclusion.
                if named.st_mode & libc::S_IFMT != libc::S_IFREG || named.st_nlink != 1 {
                    return Err(unknown());
                }
                let named_key = effect_key(self.parent, Some(self.name))?.ok_or_else(unknown)?;
                if let Some(fd) = self.object {
                    if stat_fd(fd)?.st_mode & libc::S_IFMT != libc::S_IFREG
                        || effect_key(fd, None)? != Some(named_key)
                    {
                        return Err(unknown());
                    }
                }
                objects.push(named_key);
            }
            SourceEffectKind::DirectoryPolicy => {
                let named = stat_at_optional(self.parent, self.name)?.ok_or_else(unknown)?;
                let opened = if self.object.is_none() {
                    Some(source_observations::operator::directory_at(
                        self.parent,
                        self.name,
                    )?)
                } else {
                    None
                };
                let fd = self
                    .object
                    .or_else(|| opened.as_ref().map(AsRawFd::as_raw_fd))
                    .ok_or_else(unknown)?;
                let held = stat_fd(fd)?;
                let object = effect_key(fd, None)?.ok_or_else(unknown)?;
                if held.st_mode & libc::S_IFMT != libc::S_IFDIR
                    || !staging::same_inode(&held, &named)
                    || effect_key(self.parent, Some(self.name))? != Some(object)
                {
                    return Err(unknown());
                }
                additional = SourcePolicyCheck::DirectoryAncestors(object);
                objects.push(object);
            }
            SourceEffectKind::DirectoryTimestamp => {
                let named = stat_at_optional(self.parent, self.name)?.ok_or_else(unknown)?;
                if named.st_mode & libc::S_IFMT != libc::S_IFDIR {
                    return Err(unknown());
                }
                let named_key = effect_key(self.parent, Some(self.name))?.ok_or_else(unknown)?;
                if let Some(fd) = self.object {
                    let held = stat_fd(fd)?;
                    if held.st_mode & libc::S_IFMT != libc::S_IFDIR
                        || !staging::same_inode(&held, &named)
                        || effect_key(fd, None)? != Some(named_key)
                    {
                        return Err(unknown());
                    }
                }
                // futimens affects this inode's timestamps only. Live scope
                // exclusion suffices, unlike an ancestor's permissions,
                // inherited policy, namespace changes or recursive retirement.
                objects.push(named_key);
            }
            SourceEffectKind::LinkCountChange | SourceEffectKind::OwnedLinkCountChange => {
                // Borrowing a visible FD does not establish shared-inode
                // ownership. Only a genuine group creator can account for an
                // exact multi-link topology; all ordinary callers need nlink=1.
                let fd = self.object.ok_or_else(unknown)?;
                let held = stat_fd(fd)?;
                let named = stat_at_optional(self.parent, self.name)?.ok_or_else(unknown)?;
                if held.st_mode & libc::S_IFMT != libc::S_IFREG
                    || (matches!(self.kind, SourceEffectKind::LinkCountChange)
                        && held.st_nlink != 1)
                    || !staging::same_observation(&held, &named)
                {
                    return Err(unknown());
                }
                let object = effect_key(fd, None)?.ok_or_else(unknown)?;
                if effect_key(self.parent, Some(self.name))? != Some(object) {
                    return Err(unknown());
                }
                objects.push(object);
            }
            SourceEffectKind::Unknown => return Err(unknown()),
        }
        Ok(NativeFootprint {
            parent,
            objects,
            additional,
            empty_directory,
        })
    }
}
