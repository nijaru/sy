//! Ordinary metadata actions choose observation, qualified in-place setters, or
//! private OLD-byte isolation. Low-level inode setters never gain shared access.
use super::*;

impl RootedFs {
    pub(crate) fn apply_metadata_action_blocking(
        &self,
        relative: &RelativePath,
        kind: EntryKind,
        expected: EntryIdentity,
        unix_mode: Option<u32>,
        modified: Option<Timestamp>,
        preservation: &MetadataPreservation<'_>,
    ) -> Result<EntryIdentity> {
        if kind != EntryKind::File {
            return self.apply_observed_preservation_blocking(
                relative,
                kind,
                expected,
                unix_mode,
                modified,
                preservation,
            );
        }
        #[cfg(unix)]
        {
            self.require_writable()?;
            self.verify_root_path_blocking()?;
            let expected = self.retired_destination_identity_blocking(expected)?;
            let (parent, leaf) = self.open_parent_blocking(relative.as_path())?;
            let before = stat_at_optional(parent.as_raw_fd(), &leaf)?
                .filter(|stat| {
                    stat.st_mode & libc::S_IFMT == libc::S_IFREG
                        && identity_from_stat(stat) == Some(expected)
                })
                .ok_or_else(|| {
                    RootedFsError::DestinationChanged(relative.as_path().to_path_buf())
                })?;
            self.verify_parent_binding_blocking(relative.as_path(), &parent)?;
            // As with a byte update, absence of SOURCE permission preservation
            // retains the qualified OLD mode. An explicit final ACL may not
            // silently replace it, in either the in-place or isolated strategy.
            #[allow(clippy::unnecessary_cast)] // libc mode widths differ across Unix.
            let unix_mode = Some(unix_mode.unwrap_or(before.st_mode as u32 & 0o7777));
            if self.observed_destination_preservation_matches_blocking(
                relative,
                expected,
                unix_mode,
                modified,
                preservation,
            )? {
                return self.retired_destination_identity_blocking(expected);
            }
            if before.st_nlink == 1 {
                // This is a strategy qualification BEFORE setters, not recovery
                // from a failed (possibly partly applied) metadata operation.
                let qualified = self.require_source_effect_blocking(SourceEffect {
                    kind: SourceEffectKind::InodeMetadata,
                    parent: parent.as_raw_fd(),
                    name: &leaf,
                    object: None,
                    path: relative.as_path(),
                });
                match qualified {
                    Ok(()) => {
                        return self.apply_observed_preservation_blocking(
                            relative,
                            kind,
                            expected,
                            unix_mode,
                            modified,
                            preservation,
                        );
                    }
                    Err(RootedFsError::SourceEffectUnqualified(_)) => {}
                    Err(error) => return Err(error),
                }
            }
            let isolated = self.prepare_metadata_isolation_blocking(
                MetadataObservation {
                    before,
                    parent,
                    leaf,
                    path: relative.clone(),
                },
                unix_mode,
                modified,
                preservation,
                false,
                None,
            )?;
            let IsolatedMetadata {
                staged,
                retained,
                flags,
            } = isolated;
            let published = staged.commit_prepared(None, || {
                self.verify_root_path_blocking()?;
                retained.verify_preserved_at(self, relative)
            })?;
            Ok(published.finalize_blocking(flags)?.identity)
        }
        #[cfg(not(unix))]
        {
            Err(RootedFsError::UnsupportedPlatform)
        }
    }
}

/// DEST-only observation: parent authority and scalar OLD state, never a data
/// reader. Own link retirements may change ctime/nlink, but not retained fields.
pub(crate) struct MetadataObservation {
    #[cfg(unix)]
    before: libc::stat,
    #[cfg(unix)]
    parent: OwnedFd,
    #[cfg(unix)]
    leaf: OsString,
    #[cfg(unix)]
    path: RelativePath,
}

pub(crate) struct IsolatedMetadata {
    pub(crate) staged: RootedStagedFile,
    pub(crate) retained: MetadataObservation,
    pub(crate) flags: Option<u32>,
}

impl MetadataObservation {
    #[cfg(unix)]
    pub(crate) fn size(&self) -> Result<u64> {
        u64::try_from(self.before.st_size)
            .map_err(|_| RootedFsError::DestinationChanged(self.path.as_path().to_path_buf()))
    }

    #[cfg(not(unix))]
    pub(crate) fn size(&self) -> Result<u64> {
        Err(RootedFsError::UnsupportedPlatform)
    }

    #[cfg(unix)]
    fn mode(&self) -> u32 {
        #[allow(clippy::unnecessary_cast)]
        {
            self.before.st_mode as u32 & 0o7777
        }
    }

    pub(crate) fn verify_preserved_at(&self, rooted: &RootedFs, path: &RelativePath) -> Result<()> {
        #[cfg(unix)]
        {
            let verify = |parent: &OwnedFd, leaf: &OsStr| {
                if !stat_at_optional(parent.as_raw_fd(), leaf)?
                    .is_some_and(|named| staging::same_preserved_state(&self.before, &named))
                {
                    return Err(RootedFsError::DestinationChanged(
                        path.as_path().to_path_buf(),
                    ));
                }
                rooted.verify_parent_binding_blocking(path.as_path(), parent)
            };
            if path == &self.path {
                verify(&self.parent, &self.leaf)
            } else {
                let (parent, leaf) = rooted.open_parent_blocking(path.as_path())?;
                verify(&parent, &leaf)
            }
        }
        #[cfg(not(unix))]
        {
            let _ = (rooted, path);
            Err(RootedFsError::UnsupportedPlatform)
        }
    }
}

impl RootedFs {
    pub(crate) fn observe_metadata_destination_blocking(
        &self,
        path: &RelativePath,
        expected: EntryIdentity,
    ) -> Result<MetadataObservation> {
        #[cfg(unix)]
        {
            self.require_writable()?;
            self.verify_root_path_blocking()?;
            let expected = self.retired_destination_identity_blocking(expected)?;
            let (parent, leaf) = self.open_parent_blocking(path.as_path())?;
            let before = stat_at_optional(parent.as_raw_fd(), &leaf)?
                .filter(|stat| {
                    stat.st_mode & libc::S_IFMT == libc::S_IFREG
                        && identity_from_stat(stat) == Some(expected)
                })
                .ok_or_else(|| RootedFsError::DestinationChanged(path.as_path().to_path_buf()))?;
            self.verify_parent_binding_blocking(path.as_path(), &parent)?;
            Ok(MetadataObservation {
                before,
                parent,
                leaf,
                path: path.clone(),
            })
        }
        #[cfg(not(unix))]
        {
            let _ = (path, expected);
            Err(RootedFsError::UnsupportedPlatform)
        }
    }

    pub(crate) fn metadata_group_noop_blocking(
        &self,
        path: &RelativePath,
        expected: EntryIdentity,
        update: &crate::endpoint::destination::MetadataUpdate,
    ) -> Result<Option<PublishedFileProof>> {
        #[cfg(unix)]
        {
            let observed = self.observe_metadata_destination_blocking(path, expected)?;
            let mode = Some(update.unix_mode.unwrap_or(observed.mode()));
            if !self.observed_destination_preservation_matches_blocking(
                path,
                expected,
                mode,
                update.modified,
                &MetadataPreservation {
                    xattrs: update.preservation.xattrs.as_deref(),
                    acl: update.preservation.acl.as_deref(),
                    bsd_flags: update.flags,
                },
            )? {
                return Ok(None);
            }
            observed.verify_preserved_at(self, path)?;
            self.verify_root_path_blocking()?;
            Ok(Some(PublishedFileProof {
                path: path.clone(),
                identity: self.retired_destination_identity_blocking(expected)?,
            }))
        }
        #[cfg(not(unix))]
        {
            let _ = (path, expected, update);
            Err(RootedFsError::UnsupportedPlatform)
        }
    }

    pub(crate) fn prepare_metadata_isolation_blocking(
        &self,
        retained: MetadataObservation,
        unix_mode: Option<u32>,
        modified: Option<Timestamp>,
        preservation: &MetadataPreservation<'_>,
        verify_bytes: bool,
        limiter: Option<&Arc<std::sync::Mutex<crate::sync::ratelimit::RateLimiter>>>,
    ) -> Result<IsolatedMetadata> {
        #[cfg(unix)]
        {
            let path = &retained.path;
            let before = &retained.before;
            let verify = |original: &File| -> Result<()> {
                if !staging::same_observation(before, &stat_fd(original.as_raw_fd())?)
                    || !stat_at_optional(retained.parent.as_raw_fd(), &retained.leaf)?
                        .is_some_and(|named| staging::same_observation(before, &named))
                {
                    return Err(RootedFsError::DestinationChanged(
                        path.as_path().to_path_buf(),
                    ));
                }
                self.verify_parent_binding_blocking(path.as_path(), &retained.parent)
            };
            let original = open_file_at(retained.parent.as_raw_fd(), &retained.leaf)?;
            verify(&original)?;
            drop(self.admit_validated_observation_blocking(None)?);
            let mut staged = self.begin_staged_file_with_expectation_blocking(
                path,
                ExpectedDestination::Unchanged(identity_from_stat(before).ok_or_else(|| {
                    RootedFsError::DestinationChanged(path.as_path().to_path_buf())
                })?),
            )?;
            let prepare = (|| -> Result<()> {
                let size = retained.size()?;
                let digest = if verify_bytes {
                    use std::io::{Seek, SeekFrom};
                    let mut input = &original;
                    input.seek(SeekFrom::Start(0))?;
                    Some(
                        crate::endpoint::existing::hash_observed_bytes(&mut input, size, path)
                            .map_err(|error| match error {
                                crate::endpoint::existing::ExistingDestinationError::Io(error) => {
                                    RootedFsError::Io(error)
                                }
                                _ => {
                                    RootedFsError::DestinationChanged(path.as_path().to_path_buf())
                                }
                            })?,
                    )
                } else {
                    None
                };
                copy_old_bytes(&original, staged.file_mut(), size, limiter)?;
                if staged.file.metadata()?.len() != size {
                    return Err(RootedFsError::DestinationChanged(
                        path.as_path().to_path_buf(),
                    ));
                }
                staged.copy_retained_metadata_blocking(
                    &original,
                    crate::endpoint::io::PreservationRequest {
                        xattrs: preservation.xattrs.is_some(),
                        acl: preservation.acl.is_some(),
                    },
                )?;
                staged.apply_preservation_blocking(
                    Some(unix_mode.unwrap_or(retained.mode())),
                    modified,
                    preservation.xattrs,
                    preservation.acl,
                )?;
                if let Some(digest) = digest {
                    if staged.staged_hash_blocking()?.as_bytes() != &digest {
                        return Err(RootedFsError::StagingEntryChanged(
                            path.as_path().to_path_buf(),
                        ));
                    }
                }
                verify(&original)?;
                staged.prepare_publication_blocking()
            })();
            if let Err(operation) = prepare {
                return Err(staged.namespace.abort_after(operation));
            }
            #[cfg(target_os = "macos")]
            let flags = Some(preservation.bsd_flags.unwrap_or(before.st_flags));
            #[cfg(not(target_os = "macos"))]
            let flags = preservation.bsd_flags;
            drop(original); // No OLD reader survives preparation.
            Ok(IsolatedMetadata {
                staged,
                retained,
                flags,
            })
        }
        #[cfg(not(unix))]
        {
            let _ = (
                retained,
                unix_mode,
                modified,
                preservation,
                verify_bytes,
                limiter,
            );
            Err(RootedFsError::UnsupportedPlatform)
        }
    }
}

#[cfg(unix)]
fn copy_old_bytes(
    original: &File,
    staged: &mut File,
    size: u64,
    limiter: Option<&Arc<std::sync::Mutex<crate::sync::ratelimit::RateLimiter>>>,
) -> Result<()> {
    use std::io::{Seek, SeekFrom};
    let mut input = original;
    input.seek(SeekFrom::Start(0))?;
    if let Some(limiter) = limiter {
        return copy_paced_old_extent(&mut input, staged, size, limiter);
    }
    #[cfg(target_os = "linux")]
    if crate::endpoint::local::clone_native_file_blocking(original, staged)? {
        return Ok(());
    }
    if crate::endpoint::local::copy_sparse_native_file_blocking(original, staged)?.is_none() {
        #[cfg(target_os = "macos")]
        crate::endpoint::local::copy_native_file_blocking(original, staged)?;
        #[cfg(not(target_os = "macos"))]
        {
            use std::io::Read;
            input.seek(SeekFrom::Start(0))?;
            let copied = std::io::copy(&mut input.by_ref().take(size), staged)?;
            if copied != size || input.read(&mut [0])? != 0 {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "OLD extent changed during copying",
                )
                .into());
            }
        }
    }
    Ok(())
}

#[cfg(unix)]
fn copy_paced_old_extent(
    mut input: impl std::io::Read,
    output: &mut impl std::io::Write,
    size: u64,
    limiter: &Arc<std::sync::Mutex<crate::sync::ratelimit::RateLimiter>>,
) -> Result<()> {
    let mut buffer = [0; 64 * 1024];
    let mut remaining = size;
    while remaining != 0 {
        let amount =
            usize::try_from(remaining.min(buffer.len() as u64)).map_err(std::io::Error::other)?;
        let count = input.read(&mut buffer[..amount])?;
        if count == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "OLD extent shrank during copying",
            )
            .into());
        }
        remaining -= u64::try_from(count).map_err(std::io::Error::other)?;
        let delay = limiter
            .lock()
            .map_err(|_| std::io::Error::other("rate limiter poisoned"))?
            .consume(u64::try_from(count).map_err(std::io::Error::other)?);
        std::thread::sleep(delay);
        output.write_all(&buffer[..count])?;
    }
    if input.read(&mut [0])? != 0 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "OLD extent grew during copying",
        )
        .into());
    }
    Ok(())
}

#[cfg(all(test, unix))]
mod tests {
    #[test]
    fn paced_old_copy_is_bounded_by_the_observed_extent() {
        struct Growing {
            read: u64,
        }
        impl std::io::Read for Growing {
            fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
                self.read += out.len() as u64;
                assert!(self.read <= 1024 * 1024 + 1, "OLD copy chased growth");
                out.fill(b'x');
                Ok(out.len())
            }
        }
        let limiter = std::sync::Arc::new(std::sync::Mutex::new(
            crate::sync::ratelimit::RateLimiter::new(u64::MAX),
        ));
        let mut input = Growing { read: 0 };
        let mut output = Vec::new();
        assert!(
            matches!(super::copy_paced_old_extent(&mut input, &mut output, 1024 * 1024, &limiter),
            Err(RootedFsError::Io(error)) if error.kind() == std::io::ErrorKind::InvalidData)
        );
        assert_eq!(input.read, 1024 * 1024 + 1);
        assert_eq!(output.len(), 1024 * 1024);
        let mut exact = Vec::new();
        super::copy_paced_old_extent(b"OLD".as_slice(), &mut exact, 3, &limiter).unwrap();
        assert_eq!(exact, b"OLD");
        assert!(
            matches!(super::copy_paced_old_extent(b"OL".as_slice(), &mut Vec::new(), 3, &limiter),
            Err(RootedFsError::Io(error)) if error.kind() == std::io::ErrorKind::UnexpectedEof)
        );
    }

    use super::*;
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    #[tokio::test]
    async fn satisfied_shared_metadata_needs_no_readable_old_input() {
        let fixture = tempfile::tempdir().unwrap();
        let path = RelativePath::new("file").unwrap();
        let output = fixture.path().join("file");
        std::fs::write(&output, b"OLD").unwrap();
        std::fs::hard_link(&output, fixture.path().join("alias")).unwrap();
        std::fs::set_permissions(&output, std::fs::Permissions::from_mode(0o000)).unwrap();
        // SAFETY: geteuid has no arguments or memory preconditions.
        if unsafe { libc::geteuid() } != 0 {
            assert_eq!(
                File::open(&output).unwrap_err().kind(),
                std::io::ErrorKind::PermissionDenied
            );
        }
        let rooted = RootedFs::open(fixture.path().into()).await.unwrap();
        let expected = rooted.path_identity_blocking(&path).unwrap().unwrap().1;
        let identity = rooted
            .apply_metadata_action_blocking(
                &path,
                EntryKind::File,
                expected,
                Some(0),
                None,
                &MetadataPreservation::default(),
            )
            .unwrap();
        assert_eq!(identity, expected);
        assert_eq!(
            rooted.path_identity_blocking(&path).unwrap().unwrap().1,
            expected
        );
        assert_eq!(std::fs::read_dir(fixture.path()).unwrap().count(), 2);
    }

    #[tokio::test]
    async fn isolated_metadata_retains_old_state_and_applies_explicit_overrides() {
        for replace in [false, true] {
            let fixture = tempfile::tempdir().unwrap();
            let output = fixture.path().join("file");
            let alias = fixture.path().join("alias");
            std::fs::write(&output, b"OLD payload, not SOURCE bytes").unwrap();
            std::fs::set_permissions(&output, std::fs::Permissions::from_mode(0o600)).unwrap();
            xattr::set(&output, "user.sy-old", b"old attribute").unwrap();
            #[cfg(feature = "acl")]
            {
                #[cfg(target_os = "linux")]
                let mut entries = exacl::from_mode(0o600);
                #[cfg(not(target_os = "linux"))]
                let mut entries = Vec::new();
                #[cfg(target_os = "macos")]
                let principal = "ffffeeee-dddd-cccc-bbbb-aaaa00000001";
                #[cfg(not(target_os = "macos"))]
                let principal = "12345";
                entries.push(exacl::AclEntry::allow_user(
                    principal,
                    exacl::Perm::READ,
                    exacl::Flag::empty(),
                ));
                #[cfg(target_os = "linux")]
                entries.push(exacl::AclEntry::allow_mask(
                    exacl::Perm::empty(),
                    exacl::Flag::empty(),
                ));
                exacl::setfacl(&[&output], &entries, None).unwrap();
            }
            std::fs::hard_link(&output, &alias).unwrap();
            let old = File::open(&output).unwrap();
            let before = old.metadata().unwrap();
            let old_attrs = read_xattrs_from_file(&old).unwrap();
            #[cfg(feature = "acl")]
            let old_acl = exacl::getfacl(&output, None).unwrap();
            let rooted = RootedFs::open(fixture.path().into()).await.unwrap();
            let path = RelativePath::new("file").unwrap();
            let expected = rooted.path_identity_blocking(&path).unwrap().unwrap().1;
            let mut wanted_attrs = old_attrs.clone();
            wanted_attrs.retain(|(name, _)| name != "user.sy-old");
            wanted_attrs.push((OsString::from("user.sy-new"), b"SOURCE attribute".to_vec()));
            let identity = rooted
                .apply_metadata_action_blocking(
                    &path,
                    EntryKind::File,
                    expected,
                    replace.then_some(0o640),
                    Some(Timestamp::UNIX_EPOCH),
                    &MetadataPreservation {
                        xattrs: replace.then_some(wanted_attrs.as_slice()),
                        // Explicit clearing must supersede the retained native ACL.
                        acl: if cfg!(feature = "acl") && replace {
                            Some("")
                        } else {
                            None
                        },
                        bsd_flags: None,
                    },
                )
                .unwrap();
            let after = std::fs::metadata(&output).unwrap();
            assert_ne!(after.ino(), before.ino());
            assert_eq!((after.uid(), after.gid()), (before.uid(), before.gid()));
            assert_eq!(after.mode() & 0o7777, if replace { 0o640 } else { 0o600 });
            assert_eq!((after.mtime(), after.mtime_nsec()), (0, 0));
            assert_eq!(
                rooted.path_identity_blocking(&path).unwrap().unwrap().1,
                identity
            );
            assert_eq!(
                std::fs::read(&output).unwrap(),
                b"OLD payload, not SOURCE bytes"
            );
            assert_eq!(
                std::fs::read(&alias).unwrap(),
                b"OLD payload, not SOURCE bytes"
            );
            assert_eq!(old.metadata().unwrap().mode(), before.mode());
            assert_eq!(read_xattrs_from_file(&old).unwrap(), old_attrs);
            assert_eq!(
                xattr::get(&output, "user.sy-old").unwrap(),
                if replace {
                    None
                } else {
                    Some(b"old attribute".to_vec())
                }
            );
            assert_eq!(
                xattr::get(&output, "user.sy-new").unwrap(),
                replace.then(|| b"SOURCE attribute".to_vec())
            );
            #[cfg(feature = "acl")]
            {
                assert_eq!(exacl::getfacl(&alias, None).unwrap(), old_acl);
                if replace {
                    #[cfg(target_os = "linux")]
                    assert_eq!(
                        exacl::getfacl(&output, None).unwrap(),
                        exacl::from_mode(0o640)
                    );
                    #[cfg(target_os = "macos")]
                    assert!(exacl::getfacl(&output, None).unwrap().is_empty());
                } else {
                    assert_eq!(exacl::getfacl(&output, None).unwrap(), old_acl);
                }
            }
            assert_eq!(std::fs::read_dir(fixture.path()).unwrap().count(), 2);
        }
    }

    #[cfg(target_os = "linux")]
    fn access_acl(mask: u16) -> Vec<u8> {
        // Linux UAPI v2: owner, named user, owning group, mask, other.
        // The kernel, not this fixture, supplies the independent reference.
        let mut value = 2_u32.to_le_bytes().to_vec();
        for (tag, permissions, id) in [
            (1_u16, 6_u16, u32::MAX),
            (2, 6, 12345),
            (4, 0, u32::MAX),
            (16, mask, u32::MAX),
            (32, 0, u32::MAX),
        ] {
            value.extend_from_slice(&tag.to_le_bytes());
            value.extend_from_slice(&permissions.to_le_bytes());
            value.extend_from_slice(&id.to_le_bytes());
        }
        value
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn linux_native_xattrs_then_old_mode_matches_kernel_and_is_idempotent() {
        use xattr::FileExt;
        for shared in [false, true] {
            for source_acl in [false, true] {
                let fixture = tempfile::tempdir().unwrap();
                let destination = fixture.path().join("destination");
                std::fs::create_dir(&destination).unwrap();
                let output = destination.join("file");
                let source = fixture.path().join("source");
                let reference = fixture.path().join("reference");
                let alias = fixture.path().join("alias");
                for file in [&output, &reference, &source] {
                    std::fs::write(file, b"OLD").unwrap();
                    std::fs::set_permissions(file, std::fs::Permissions::from_mode(0o600)).unwrap();
                }
                xattr::set(&output, "system.posix_acl_access", &access_acl(0)).unwrap();
                if shared {
                    std::fs::hard_link(&output, &alias).unwrap();
                }
                let before = std::fs::metadata(&output).unwrap();
                if source_acl {
                    xattr::set(&source, "system.posix_acl_access", &access_acl(4)).unwrap();
                }
                xattr::set(&source, "user.sy-new", b"SOURCE attribute").unwrap();
                let wanted = read_xattrs_from_file(&File::open(&source).unwrap()).unwrap();
                // Independent native reference for exact -X followed by OLD
                // mode. Raw -X selects/removes native ACLs even without -A.
                let held = File::open(&reference).unwrap();
                for (name, value) in &wanted {
                    held.set_xattr(name, value).unwrap();
                }
                for name in held.list_xattr().unwrap() {
                    if !wanted.iter().any(|(wanted, _)| *wanted == name) {
                        held.remove_xattr(name).unwrap();
                    }
                }
                held.set_permissions(std::fs::Permissions::from_mode(0o600))
                    .unwrap();
                let expected_attrs: std::collections::BTreeMap<_, _> =
                    read_xattrs_from_file(&held).unwrap().into_iter().collect();
                let rooted = RootedFs::open(destination.clone()).await.unwrap();
                let path = RelativePath::new("file").unwrap();
                let expected = rooted.path_identity_blocking(&path).unwrap().unwrap().1;
                let preservation = MetadataPreservation {
                    xattrs: Some(&wanted),
                    ..Default::default()
                };
                let identity = rooted
                    .apply_metadata_action_blocking(
                        &path,
                        EntryKind::File,
                        expected,
                        None,
                        None,
                        &preservation,
                    )
                    .unwrap();
                let actual: std::collections::BTreeMap<_, _> =
                    read_xattrs_from_file(&File::open(&output).unwrap())
                        .unwrap()
                        .into_iter()
                        .collect();
                assert_eq!(
                    std::fs::metadata(&output).unwrap().mode() & 0o7777,
                    0o600,
                    "shared={shared}, native SOURCE ACL={source_acl}"
                );
                assert_eq!(actual, expected_attrs);
                assert_eq!(std::fs::read(&output).unwrap(), b"OLD");
                assert_eq!(
                    rooted
                        .apply_metadata_action_blocking(
                            &path,
                            EntryKind::File,
                            identity,
                            None,
                            None,
                            &preservation
                        )
                        .unwrap(),
                    identity,
                    "satisfied native canonicalization must avoid setters"
                );
                if shared {
                    let retained = std::fs::metadata(&alias).unwrap();
                    assert_eq!(
                        (retained.ino(), retained.mode()),
                        (before.ino(), before.mode())
                    );
                    assert_eq!(
                        xattr::get(&alias, "system.posix_acl_access").unwrap(),
                        Some(access_acl(0))
                    );
                    assert_eq!(std::fs::read(&alias).unwrap(), b"OLD");
                } else {
                    assert_eq!(std::fs::metadata(&output).unwrap().ino(), before.ino());
                }
                assert_eq!(std::fs::read_dir(&destination).unwrap().count(), 1);
            }
        }
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn linux_invalid_native_acl_cannot_be_normalized_into_a_noop() {
        let fixture = tempfile::tempdir().unwrap();
        let output = fixture.path().join("file");
        std::fs::write(&output, b"OLD").unwrap();
        xattr::set(&output, "system.posix_acl_access", &access_acl(0)).unwrap();
        std::fs::hard_link(&output, fixture.path().join("alias")).unwrap();
        let mut attributes = read_xattrs_from_file(&File::open(&output).unwrap()).unwrap();
        let invalid = &mut attributes
            .iter_mut()
            .find(|(name, _)| name == "system.posix_acl_access")
            .unwrap()
            .1;
        // The owner permission field is overwritten by chmod projection. Its
        // invalid high bits must not disappear into an apparently valid NoOp.
        invalid[6..8].copy_from_slice(&u16::MAX.to_le_bytes());
        let rooted = RootedFs::open(fixture.path().into()).await.unwrap();
        let path = RelativePath::new("file").unwrap();
        let expected = rooted.path_identity_blocking(&path).unwrap().unwrap().1;
        let result = rooted.apply_metadata_action_blocking(
            &path,
            EntryKind::File,
            expected,
            None,
            None,
            &MetadataPreservation {
                xattrs: Some(&attributes),
                ..Default::default()
            },
        );
        assert!(
            matches!(result, Err(RootedFsError::Io(ref error)) if error.raw_os_error() == Some(libc::EINVAL)),
            "{result:?}"
        );
        assert_eq!(
            rooted.path_identity_blocking(&path).unwrap().unwrap().1,
            expected
        );
        assert_eq!(std::fs::read(&output).unwrap(), b"OLD");
        assert_eq!(
            xattr::get(&output, "system.posix_acl_access").unwrap(),
            Some(access_acl(0))
        );
        assert_eq!(std::fs::read_dir(fixture.path()).unwrap().count(), 2);
    }

    #[cfg(all(target_os = "linux", feature = "acl"))]
    #[tokio::test]
    async fn linux_conflicting_acl_cannot_replace_shared_old_or_its_fallback_mode() {
        let fixture = tempfile::tempdir().unwrap();
        let output = fixture.path().join("file");
        std::fs::write(&output, b"OLD").unwrap();
        std::fs::set_permissions(&output, std::fs::Permissions::from_mode(0o600)).unwrap();
        std::fs::hard_link(&output, fixture.path().join("alias")).unwrap();
        let rooted = RootedFs::open(fixture.path().into()).await.unwrap();
        let path = RelativePath::new("file").unwrap();
        let expected = rooted.path_identity_blocking(&path).unwrap().unwrap().1;
        let mut entries = exacl::from_mode(0o640);
        entries.push(exacl::AclEntry::allow_user(
            "12345",
            exacl::Perm::READ,
            exacl::Flag::empty(),
        ));
        entries.push(exacl::AclEntry::allow_mask(
            exacl::Perm::READ,
            exacl::Flag::empty(),
        ));
        let text = exacl::to_string(&entries).unwrap();
        let result = rooted.apply_metadata_action_blocking(
            &path,
            EntryKind::File,
            expected,
            None,
            None,
            &MetadataPreservation {
                acl: Some(&text),
                ..Default::default()
            },
        );
        assert!(
            matches!(
                result,
                Err(RootedFsError::PreservationModeConflict {
                    expected: 0o600,
                    actual: 0o640
                })
            ),
            "{result:?}"
        );
        assert_eq!(
            rooted.path_identity_blocking(&path).unwrap().unwrap().1,
            expected
        );
        assert_eq!(std::fs::read(&output).unwrap(), b"OLD");
        assert_eq!(std::fs::read_dir(fixture.path()).unwrap().count(), 2);
    }

    #[tokio::test]
    async fn isolated_metadata_cancellation_aborts_before_publication() {
        let fixture = tempfile::tempdir().unwrap();
        let output = fixture.path().join("file");
        std::fs::write(&output, b"OLD").unwrap();
        std::fs::set_permissions(&output, std::fs::Permissions::from_mode(0o600)).unwrap();
        std::fs::hard_link(&output, fixture.path().join("alias")).unwrap();
        let mut rooted = RootedFs::open(fixture.path().into()).await.unwrap();
        let path = RelativePath::new("file").unwrap();
        let expected = rooted.path_identity_blocking(&path).unwrap().unwrap().1;
        let admission = Arc::new(PublicationAdmission::default());
        rooted.bind_run_mutations(Arc::clone(&admission));
        let (reached, ready) = tokio::sync::oneshot::channel();
        let (resume, wait) = std::sync::mpsc::channel();
        rooted.pause_mutation_at(
            0,
            PublicationPause {
                point: PublicationPausePoint::AfterPrivateFileCreation,
                reached,
                resume: wait,
            },
        );
        let observer = rooted.clone();
        let task = tokio::task::spawn_blocking(move || {
            rooted.apply_metadata_action_blocking(
                &path,
                EntryKind::File,
                expected,
                Some(0o640),
                None,
                &MetadataPreservation::default(),
            )
        });
        tokio::time::timeout(std::time::Duration::from_secs(5), ready)
            .await
            .unwrap()
            .unwrap();
        admission.close();
        resume.send(()).unwrap();
        let result = tokio::time::timeout(std::time::Duration::from_secs(5), task)
            .await
            .unwrap()
            .unwrap();
        assert!(
            matches!(result, Err(RootedFsError::CommitCancelled)),
            "{result:?}"
        );
        assert_eq!(
            observer
                .path_identity_blocking(&RelativePath::new("file").unwrap())
                .unwrap()
                .unwrap()
                .1,
            expected
        );
        assert_eq!(std::fs::read(&output).unwrap(), b"OLD");
        assert_eq!(
            std::fs::read_dir(fixture.path()).unwrap().count(),
            2,
            "cleanup must finish before cancellation returns"
        );
    }

    #[tokio::test]
    async fn isolation_refuses_changed_old_and_joins_abort_before_returning() {
        for cleanup_failure in [false, true] {
            let fixture = tempfile::tempdir().unwrap();
            let output = fixture.path().join("file");
            std::fs::write(&output, b"OLD").unwrap();
            std::fs::set_permissions(&output, std::fs::Permissions::from_mode(0o600)).unwrap();
            std::fs::hard_link(&output, fixture.path().join("alias")).unwrap();
            let rooted = RootedFs::open(fixture.path().into()).await.unwrap();
            let path = RelativePath::new("file").unwrap();
            let expected = rooted.path_identity_blocking(&path).unwrap().unwrap().1;
            let (reached, ready) = tokio::sync::oneshot::channel();
            let (resume, wait) = std::sync::mpsc::channel();
            rooted.pause_mutation_at(
                0,
                PublicationPause {
                    point: PublicationPausePoint::AfterPrivateFileCreation,
                    reached,
                    resume: wait,
                },
            );
            let task = tokio::task::spawn_blocking(move || {
                rooted.apply_metadata_action_blocking(
                    &path,
                    EntryKind::File,
                    expected,
                    Some(0o640),
                    None,
                    &MetadataPreservation::default(),
                )
            });
            tokio::time::timeout(std::time::Duration::from_secs(5), ready)
                .await
                .unwrap()
                .unwrap();
            xattr::set(&output, "user.sy-foreign-edit", b"not our metadata").unwrap();
            let private = std::fs::read_dir(fixture.path())
                .unwrap()
                .map(|entry| entry.unwrap().path())
                .find(|path| path.is_dir())
                .unwrap();
            if cleanup_failure {
                std::fs::write(private.join("foreign"), b"keep me").unwrap();
            }
            resume.send(()).unwrap();
            let result = tokio::time::timeout(std::time::Duration::from_secs(5), task)
                .await
                .unwrap()
                .unwrap();
            if cleanup_failure {
                assert!(
                    matches!(result, Err(RootedFsError::StagingOperationAbortFailed { ref operation, ref abort }) if operation.contains("changed") && !abort.is_empty()),
                    "{result:?}"
                );
                assert_eq!(std::fs::read(private.join("foreign")).unwrap(), b"keep me");
            } else {
                assert!(
                    matches!(result, Err(RootedFsError::DestinationChanged(_))),
                    "{result:?}"
                );
                assert!(!private.exists(), "abort returned before private cleanup");
            }
            assert_eq!(std::fs::read(&output).unwrap(), b"OLD");
            assert_eq!(std::fs::metadata(&output).unwrap().mode() & 0o7777, 0o600);
            assert_eq!(std::fs::metadata(&output).unwrap().nlink(), 2);
            assert_eq!(
                xattr::get(&output, "user.sy-foreign-edit").unwrap(),
                Some(b"not our metadata".to_vec())
            );
        }
    }
}
