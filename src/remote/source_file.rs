//! Discovery-bound source acquisition for remote byte producers and groups.
//!
//! The held root is namespace authority even if relocated. These native checks
//! detect observable races; they do not provide snapshot isolation or atomic CAS.

use crate::engine::domain::{EntryIdentity, EntryKind, RelativePath};
use crate::rooted_fs::{RootedFs, RootedFsError};
use std::fs::File;
use std::path::PathBuf;

#[derive(Debug, thiserror::Error)]
pub(crate) enum SourceFileError {
    #[error("{0}")]
    Rooted(#[from] RootedFsError),
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Input(#[from] crate::error::SyncError),
    #[error("remote source observation changed since scan: {path:?}")]
    Changed { path: PathBuf },
}

pub(crate) type Result<T> = std::result::Result<T, SourceFileError>;

/// Qualifies original names/objects and the current semantic candidate without
/// freezing discovery's FILE version. The actual opening owns its read version.
pub(crate) struct SourceObservation {
    rooted: RootedFs,
    relative: RelativePath,
    identity: EntryIdentity,
    size: u64,
    binding: [u8; 32],
}

impl SourceObservation {
    pub(crate) fn capture_blocking(
        rooted: RootedFs,
        relative: RelativePath,
        identity: EntryIdentity,
        size: u64,
    ) -> Result<Self> {
        let binding = rooted
            .capture_source_observation_blocking(&relative, identity, size)
            .map_err(|error| changed(error, &relative))?;
        Ok(Self {
            binding,
            rooted,
            relative,
            identity,
            size,
        })
    }

    pub(crate) fn validate_blocking(&self) -> Result<()> {
        if self.rooted.source_input_binding_blocking(&self.relative)? != self.binding {
            return Err(self.rooted.changed_source_read(&self.relative).into());
        }
        self.validate_member_blocking(&self.relative, self.identity)
    }

    pub(crate) fn validate_member_blocking(
        &self,
        relative: &RelativePath,
        expected: EntryIdentity,
    ) -> Result<()> {
        if !cfg!(unix) {
            return Err(RootedFsError::UnsupportedPlatform.into());
        }
        if expected != self.identity {
            return Err(SourceFileError::Changed {
                path: relative.as_path().to_path_buf(),
            });
        }
        self.validate_name_blocking(&self.relative, self.identity)?;
        if relative != &self.relative {
            self.validate_name_blocking(relative, expected)?;
        }
        Ok(())
    }

    fn validate_name_blocking(
        &self,
        relative: &RelativePath,
        expected: EntryIdentity,
    ) -> Result<()> {
        self.rooted
            .capture_source_file_metadata_blocking(relative, expected, self.size, false)
            .map(|_| ())
            .map_err(|error| changed(error, relative))
    }
}

fn changed(error: RootedFsError, relative: &RelativePath) -> SourceFileError {
    match error {
        RootedFsError::DestinationChanged(_) | RootedFsError::SourceBindingChanged(_) => {
            SourceFileError::Changed {
                path: relative.as_path().to_path_buf(),
            }
        }
        error => error.into(),
    }
}

/// Owns a genuine authenticated DATA reader, not a named unlink member.
/// Acquisition remains mandatory-read; candidate-only work uses SourceObservation.
pub(crate) struct SourceFile {
    observation: SourceObservation,
    file: File,
    version: crate::endpoint::FileVersion,
}

impl SourceFile {
    /// Bind preservation and every byte pass to one actual input version.
    pub(crate) fn capture_input_blocking(
        rooted: RootedFs,
        relative: RelativePath,
        identity: EntryIdentity,
        size: u64,
        request: crate::endpoint::source_capture::CaptureRequest,
    ) -> crate::remote::transfer::Result<crate::endpoint::source_capture::SourceCapture> {
        let source = Self::capture_blocking(rooted, relative, identity, size)?;
        let input = crate::endpoint::io::NativeSource::from_opening(
            source.file,
            Some(source.observation.rooted),
            source.observation.relative,
            source.version,
        )?;
        let capture =
            crate::endpoint::source_capture::SourceCapture::capture_blocking(input, request)?;
        if capture.metadata().size != size {
            return Err(
                crate::remote::transfer::RemoteTransferError::SourceChanged {
                    expected_size: size,
                    actual_size: capture.metadata().size,
                },
            );
        }
        Ok(capture)
    }

    pub(crate) fn capture_blocking(
        rooted: RootedFs,
        relative: RelativePath,
        identity: EntryIdentity,
        size: u64,
    ) -> Result<Self> {
        if !cfg!(unix) {
            return Err(RootedFsError::UnsupportedPlatform.into());
        }
        let (file, binding) = rooted
            .capture_source_input_blocking(&relative, identity, size)
            .map_err(|error| changed(error, &relative))?;
        let metadata = file.metadata()?;
        let version = crate::endpoint::FileVersion::capture_from_metadata(&metadata)?;
        let source = Self {
            observation: SourceObservation {
                binding,
                rooted,
                relative,
                identity,
                size,
            },
            file,
            version,
        };
        // The single rooted walk already bound the path binding, leaf
        // identity/size, and descriptor observation. Remaining capture-time
        // checks are descriptor-only; full path revalidation still runs on
        // later member/finish validation through `validate_blocking`.
        let metadata = source.file.metadata()?;
        let observation = &source.observation;
        if !metadata.is_file()
            || metadata.len() != observation.size
            || crate::endpoint::source_identity::metadata_identity(&metadata, EntryKind::File)
                != Some(observation.identity)
        {
            return Err(changed(
                observation
                    .rooted
                    .changed_source_read(&observation.relative),
                &observation.relative,
            ));
        }
        let version_error = |error: crate::error::SyncError| match error {
            crate::error::SyncError::SourceChanged { .. } => changed(
                observation
                    .rooted
                    .changed_source_read(&observation.relative),
                &observation.relative,
            ),
            error => SourceFileError::Input(error),
        };
        source
            .version
            .verify_metadata(&metadata, &observation.relative)
            .map_err(version_error)?;
        source
            .version
            .verify(&source.file, &observation.relative)
            .map_err(version_error)?;
        Ok(source)
    }

    #[cfg(all(test, unix))]
    fn validate_blocking(&self) -> Result<()> {
        // The held descriptor must match both the planned candidate and its
        // opening version. Then prove the current rooted binding still
        // describes that descriptor. A separate name-only candidate replay
        // would recheck the same identity without strengthening this window.
        if !cfg!(unix) {
            return Err(RootedFsError::UnsupportedPlatform.into());
        }
        self.observation
            .validate_blocking()
            .map_err(|error| match error {
                SourceFileError::Rooted(RootedFsError::SourceBindingChanged(_)) => {
                    SourceFileError::Changed {
                        path: self.observation.relative.as_path().to_path_buf(),
                    }
                }
                other => other,
            })?;
        let metadata = self.file.metadata()?;
        let observation = &self.observation;
        if !metadata.is_file()
            || metadata.len() != observation.size
            || crate::endpoint::source_identity::metadata_identity(&metadata, EntryKind::File)
                != Some(observation.identity)
        {
            return Err(changed(
                observation
                    .rooted
                    .changed_source_read(&observation.relative),
                &observation.relative,
            ));
        }
        let version_error = |error| match error {
            crate::error::SyncError::SourceChanged { .. } => changed(
                observation
                    .rooted
                    .changed_source_read(&observation.relative),
                &observation.relative,
            ),
            error => SourceFileError::Input(error),
        };
        // The candidate and the opening version describe different things,
        // but both can be checked against the same descriptor observation.
        self.version
            .verify_metadata(&metadata, &observation.relative)
            .map_err(version_error)?;
        observation
            .rooted
            .validate_source_input_file_blocking(&observation.relative, &self.file)
            .map_err(|error| changed(error, &observation.relative))?;
        self.version
            .verify(&self.file, &observation.relative)
            .map_err(version_error)
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::os::unix::fs::MetadataExt;
    use std::path::Path;

    fn relative(path: &str) -> RelativePath {
        RelativePath::new(PathBuf::from(path)).unwrap()
    }

    fn capture(root: &Path, name: &str) -> SourceFile {
        let rooted = RootedFs::open_blocking_for_worker(root.to_path_buf()).unwrap();
        crate::rooted_fs::test_source::scan_blocking(&rooted);
        let path = relative(name);
        let (_, identity) = rooted.path_identity_blocking(&path).unwrap().unwrap();
        let size = std::fs::metadata(root.join(name)).unwrap().len();
        SourceFile::capture_blocking(rooted, path, identity, size).unwrap()
    }

    #[tokio::test]
    async fn actual_input_after_alias_retirement_keeps_one_strict_read_version() {
        use crate::endpoint::source_capture::CaptureRequest;
        use crate::endpoint::source_root::SourceRoot;
        use crate::rooted_fs::operand::{BoundSource, SourceShape};
        use futures::TryStreamExt;

        for shape in ["ordinary", "selected", "sibling"] {
            for change_during_input in [false, true] {
                let fixture = tempfile::tempdir().unwrap();
                let directory = fixture.path().join("source");
                std::fs::create_dir(&directory).unwrap();
                let target = directory.join("file");
                std::fs::write(&target, b"captured bytes").unwrap();
                xattr::set(&target, "user.sy-input-window", b"captured").unwrap();
                let alias = fixture.path().join("alias");
                std::fs::hard_link(&target, &alias).unwrap();
                if shape != "ordinary" {
                    std::os::unix::fs::symlink("file", directory.join("selected")).unwrap();
                }
                let request = crate::engine::scan::ScanRequest {
                    follow_symlinks: true,
                    ..Default::default()
                };
                let (source, entries) = if shape == "selected" {
                    let bound =
                        BoundSource::open_local_following(directory.join("selected"), false)
                            .await
                            .unwrap();
                    let SourceShape::Leaf { name } = bound.shape else {
                        panic!("leaf")
                    };
                    let source = SourceRoot::from_rooted(bound.rooted).unwrap();
                    let entries = source
                        .selected_entries(name, request, false)
                        .try_collect::<Vec<_>>()
                        .await
                        .unwrap();
                    (source, entries)
                } else {
                    let source = SourceRoot::open(directory).await.unwrap();
                    let entries = source
                        .entries(request)
                        .try_collect::<Vec<_>>()
                        .await
                        .unwrap();
                    (source, entries)
                };
                let name = if shape == "ordinary" {
                    "file"
                } else {
                    "selected"
                };
                let entry = entries
                    .into_iter()
                    .find(|entry| entry.path == relative(name))
                    .unwrap();
                let before = std::fs::metadata(&target).unwrap();
                std::fs::remove_file(&alias).unwrap();
                let opening = std::fs::metadata(&target).unwrap();
                assert_eq!(before.nlink(), opening.nlink() + 1);
                assert_eq!(
                    crate::endpoint::source_identity::metadata_identity(&opening, EntryKind::File),
                    entry.identity
                );
                let capture = SourceFile::capture_input_blocking(
                    source.rooted(),
                    entry.path,
                    entry.identity.unwrap(),
                    entry.size,
                    CaptureRequest {
                        preservation: crate::endpoint::io::PreservationRequest {
                            xattrs: true,
                            acl: false,
                        },
                        flags: false,
                    },
                )
                .unwrap_or_else(|error| panic!("{shape}: {error}"));
                let (input, preservation, _) = capture.into_native_parts();
                assert!(preservation
                    .xattrs
                    .unwrap()
                    .iter()
                    .any(|(name, bytes)| name == "user.sy-input-window" && bytes == b"captured"));
                let (input, bytes) = input
                    .read(|mut file| {
                        let mut bytes = Vec::new();
                        file.read_to_end(&mut bytes)?;
                        Ok(bytes)
                    })
                    .unwrap();
                assert_eq!(bytes, b"captured bytes");
                if change_during_input {
                    std::fs::hard_link(&target, &alias).unwrap();
                    assert!(matches!(
                        input.finish(),
                        Err(crate::error::SyncError::SourceChanged { .. })
                    ));
                } else {
                    input.finish().unwrap();
                    assert_eq!(
                        crate::endpoint::local_identity::metadata_identity(
                            &opening,
                            EntryKind::File
                        ),
                        crate::endpoint::local_identity::metadata_identity(
                            &std::fs::metadata(&target).unwrap(),
                            EntryKind::File
                        )
                    );
                }
                assert_eq!(std::fs::read(&target).unwrap(), b"captured bytes");
            }
        }
    }

    #[test]
    fn ordinary_capture_rejects_changes_between_preservation_and_production() {
        for change_bytes in [false, true] {
            let root = tempfile::tempdir().unwrap();
            let path = root.path().join("file");
            std::fs::write(&path, b"ORIGINAL").unwrap();
            xattr::set(&path, "user.sy-capture", b"original").unwrap();
            let before = std::fs::metadata(&path).unwrap();
            let rooted = RootedFs::open_blocking_for_worker(root.path().to_path_buf()).unwrap();
            crate::rooted_fs::test_source::scan_blocking(&rooted);
            let relative = relative("file");
            let (_, identity) = rooted.path_identity_blocking(&relative).unwrap().unwrap();
            let capture = SourceFile::capture_input_blocking(
                rooted,
                relative,
                identity,
                8,
                crate::endpoint::source_capture::CaptureRequest {
                    preservation: crate::endpoint::io::PreservationRequest {
                        xattrs: true,
                        acl: false,
                    },
                    flags: cfg!(target_os = "macos"),
                },
            )
            .unwrap();
            assert_eq!(capture.metadata().size, before.len());
            assert_eq!(capture.metadata().modified, before.modified().unwrap());
            let (source, preservation, flags) = capture.into_native_parts();
            #[cfg(target_os = "macos")]
            {
                use std::os::macos::fs::MetadataExt;
                assert_eq!(flags, Some(before.st_flags()));
            }
            #[cfg(not(target_os = "macos"))]
            assert_eq!(flags, None);
            assert!(preservation
                .xattrs
                .unwrap()
                .iter()
                .any(|(name, value)| { name == "user.sy-capture" && value == b"original" }));
            if change_bytes {
                std::fs::write(&path, b"MODIFIED").unwrap();
            } else {
                xattr::set(&path, "user.sy-capture", b"modified").unwrap();
            }
            File::open(&path)
                .unwrap()
                .set_modified(before.modified().unwrap())
                .unwrap();
            let (tx, mut rx) = tokio::sync::mpsc::channel(8);
            let result =
                crate::remote::transfer::produce_captured_source(source, 8, None, tx, None);
            assert!(
                result.is_err(),
                "accepted a new input version after capturing metadata: {result:?}"
            );
            assert!(
                rx.try_recv().is_err(),
                "changed input escaped into the byte queue"
            );
        }
    }

    #[tokio::test]
    async fn selected_followed_file_keeps_data_and_named_removal_authority_separate() {
        use crate::endpoint::source_root::SourceRoot;
        use crate::rooted_fs::operand::{BoundSource, SourceShape};
        use futures::TryStreamExt;
        use std::os::unix::fs::PermissionsExt;

        for require_data in [true, false] {
            let root = tempfile::tempdir().unwrap();
            let outside = tempfile::tempdir().unwrap();
            let target = outside.path().join("file");
            let link = root.path().join("selected");
            std::fs::write(&target, b"qualified DATA").unwrap();
            xattr::set(&target, "user.sy-source-reader", b"qualified").unwrap();
            std::fs::set_permissions(
                &target,
                std::fs::Permissions::from_mode(if require_data { 0o600 } else { 0o000 }),
            )
            .unwrap();
            std::os::unix::fs::symlink(&target, &link).unwrap();
            let named_before = std::fs::symlink_metadata(&link).unwrap();
            let data_before = std::fs::metadata(&target).unwrap();
            let bound = BoundSource::open_local_following(link.clone(), false)
                .await
                .unwrap();
            let SourceShape::Leaf { name } = bound.shape else {
                panic!("not selected")
            };
            let source = SourceRoot::from_rooted(bound.rooted).unwrap();
            let entries = source
                .selected_entries(
                    name,
                    crate::engine::scan::ScanRequest {
                        follow_symlinks: true,
                        ..Default::default()
                    },
                    false,
                )
                .try_collect::<Vec<_>>()
                .await
                .unwrap();
            let entry = entries.into_iter().next().unwrap();
            let rooted = source.rooted();
            tokio::task::spawn_blocking(move || {
                let original = SourceObservation::capture_blocking(
                    rooted.clone(),
                    entry.path.clone(),
                    entry.identity.unwrap(),
                    entry.size,
                )
                .unwrap();
                if require_data {
                    let mut reader = SourceFile::capture_blocking(
                        rooted.clone(),
                        entry.path.clone(),
                        entry.identity.unwrap(),
                        entry.size,
                    )
                    .unwrap();
                    let mut bytes = Vec::new();
                    reader.file.read_to_end(&mut bytes).unwrap();
                    reader.validate_blocking().unwrap();
                    assert_eq!(bytes, b"qualified DATA");
                    assert_eq!(
                        reader
                            .file
                            .write_all(b"must not write")
                            .unwrap_err()
                            .raw_os_error(),
                        Some(libc::EBADF)
                    );
                    let capture = SourceFile::capture_input_blocking(
                        rooted.clone(),
                        entry.path.clone(),
                        entry.identity.unwrap(),
                        entry.size,
                        crate::endpoint::source_capture::CaptureRequest {
                            preservation: crate::endpoint::io::PreservationRequest {
                                xattrs: true,
                                acl: cfg!(feature = "acl"),
                            },
                            flags: cfg!(target_os = "macos"),
                        },
                    )
                    .unwrap();
                    let (_, metadata, flags) = capture.into_native_parts();
                    assert!(metadata
                        .xattrs
                        .unwrap()
                        .iter()
                        .any(|(name, value)| name == "user.sy-source-reader"
                            && value == b"qualified"));
                    assert_eq!(metadata.acl.is_some(), cfg!(feature = "acl"));
                    assert_eq!(flags.is_some(), cfg!(target_os = "macos"));
                }
                original
                    .validate_member_blocking(&entry.path, entry.identity.unwrap())
                    .unwrap();
                // Readless support qualification does not waive actual DATA
                // access or grant selected-name unlink authority.
                rooted
                    .check_source_removal_support_blocking(&entry.path)
                    .unwrap();
                let unchanged = |before: &std::fs::Metadata, after: &std::fs::Metadata| {
                    assert_eq!(
                        (
                            before.dev(),
                            before.ino(),
                            before.nlink(),
                            before.ctime(),
                            before.ctime_nsec()
                        ),
                        (
                            after.dev(),
                            after.ino(),
                            after.nlink(),
                            after.ctime(),
                            after.ctime_nsec()
                        )
                    );
                };
                unchanged(&named_before, &std::fs::symlink_metadata(&link).unwrap());
                unchanged(&data_before, &std::fs::metadata(&target).unwrap());
                assert_eq!(std::fs::read_link(&link).unwrap(), target);
                if require_data {
                    std::fs::rename(&link, root.path().join("held")).unwrap();
                    std::os::unix::fs::symlink(&target, &link).unwrap();
                    assert!(matches!(
                        original.validate_blocking(),
                        Err(SourceFileError::Rooted(
                            RootedFsError::SourceBindingChanged(_)
                        ))
                    ));
                } else {
                    assert!(SourceFile::capture_blocking(
                        rooted,
                        entry.path,
                        entry.identity.unwrap(),
                        entry.size
                    )
                    .is_err());
                }
            })
            .await
            .unwrap();
        }
    }

    #[test]
    fn readless_candidate_observation_does_not_waive_data_access() {
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("file"), b"original").unwrap();
        std::fs::set_permissions(
            root.path().join("file"),
            std::fs::Permissions::from_mode(0o000),
        )
        .unwrap();
        let rooted = RootedFs::open_blocking_for_worker(root.path().to_path_buf()).unwrap();
        let path = relative("file");
        crate::rooted_fs::test_source::scan_blocking(&rooted);
        let (_, identity) = rooted.path_identity_blocking(&path).unwrap().unwrap();
        let source =
            SourceObservation::capture_blocking(rooted.clone(), path.clone(), identity, 8).unwrap();
        source.validate_blocking().unwrap();
        assert!(SourceFile::capture_blocking(rooted, path, identity, 8).is_err());
    }

    #[test]
    fn readless_group_rejects_foreign_parent_with_unchanged_original_inode() {
        use std::os::unix::fs::PermissionsExt;
        for symlink_parent in [false, true] {
            let root = tempfile::tempdir().unwrap();
            for dir in ["selected", "alternate"] {
                std::fs::create_dir(root.path().join(dir)).unwrap();
            }
            std::fs::write(root.path().join("selected/file"), b"original").unwrap();
            std::fs::hard_link(
                root.path().join("selected/file"),
                root.path().join("alternate/file"),
            )
            .unwrap();
            std::fs::set_permissions(
                root.path().join("selected/file"),
                std::fs::Permissions::from_mode(0o000),
            )
            .unwrap();
            let rooted = RootedFs::open_blocking_for_worker(root.path().to_path_buf()).unwrap();
            crate::rooted_fs::test_source::scan_blocking(&rooted);
            let path = relative("selected/file");
            let (_, identity) = rooted.path_identity_blocking(&path).unwrap().unwrap();
            let source = SourceObservation::capture_blocking(rooted, path, identity, 8).unwrap();
            std::fs::rename(root.path().join("selected"), root.path().join("held")).unwrap();
            if symlink_parent {
                std::os::unix::fs::symlink("held", root.path().join("selected")).unwrap();
            } else {
                std::fs::rename(root.path().join("alternate"), root.path().join("selected"))
                    .unwrap();
            }
            assert_eq!(
                crate::endpoint::source_identity::metadata_identity(
                    &std::fs::metadata(root.path().join("selected/file")).unwrap(),
                    EntryKind::File
                ),
                Some(identity)
            );
            assert!(source.validate_blocking().is_err());
        }
    }

    #[test]
    fn rejects_wrong_held_fd_even_when_original_name_still_matches() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("file"), b"same bytes").unwrap();
        std::fs::write(root.path().join("other"), b"same bytes").unwrap();
        let mut source = capture(root.path(), "file");
        source.file = capture(root.path(), "other").file;
        assert!(matches!(
            source.validate_blocking(),
            Err(SourceFileError::Changed { .. })
        ));
    }

    #[test]
    fn foreign_parent_with_the_original_inode_cannot_replace_the_opening_binding() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir(root.path().join("selected")).unwrap();
        std::fs::create_dir(root.path().join("alternate")).unwrap();
        std::fs::write(root.path().join("selected/file"), b"original").unwrap();
        std::fs::hard_link(
            root.path().join("selected/file"),
            root.path().join("alternate/file"),
        )
        .unwrap();
        let source = capture(root.path(), "selected/file");
        let original = source.observation.identity;
        std::fs::rename(root.path().join("selected"), root.path().join("held")).unwrap();
        std::fs::rename(root.path().join("alternate"), root.path().join("selected")).unwrap();
        assert_eq!(
            source
                .observation
                .rooted
                .path_identity_blocking(&source.observation.relative)
                .unwrap(),
            Some((EntryKind::File, original)),
            "the named inode observation alone still passes"
        );
        assert_eq!(
            crate::endpoint::source_identity::metadata_identity(
                &source.file.metadata().unwrap(),
                EntryKind::File,
            ),
            Some(original)
        );
        assert!(matches!(
            source.validate_blocking(),
            Err(SourceFileError::Changed { .. })
        ));
        assert_eq!(
            std::fs::read(root.path().join("held/file")).unwrap(),
            b"original"
        );
    }

    #[test]
    fn exact_original_and_member_names_are_checked_without_adopting_fresh_stats() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir(root.path().join("dir")).unwrap();
        std::fs::write(root.path().join("file"), b"original").unwrap();
        std::fs::hard_link(root.path().join("file"), root.path().join("dir/member")).unwrap();
        std::fs::write(root.path().join("other"), b"original").unwrap();
        let source = capture(root.path(), "file");
        source
            .observation
            .validate_member_blocking(&relative("dir/member"), source.observation.identity)
            .unwrap();
        let (_, other) = source
            .observation
            .rooted
            .path_identity_blocking(&relative("other"))
            .unwrap()
            .unwrap();
        assert!(matches!(
            source
                .observation
                .validate_member_blocking(&relative("other"), other),
            Err(SourceFileError::Changed { .. })
        ));
        // Swap an ancestor, not a leaf: the original inode observation remains
        // EXACTLY unchanged, so FD-only validation cannot detect this race.
        std::fs::rename(root.path().join("dir"), root.path().join("old-dir")).unwrap();
        std::fs::create_dir(root.path().join("dir")).unwrap();
        std::fs::write(root.path().join("dir/member"), b"original").unwrap();
        source.validate_blocking().unwrap();
        assert!(matches!(
            source
                .observation
                .validate_member_blocking(&relative("dir/member"), source.observation.identity),
            Err(SourceFileError::Changed { .. })
        ));

        let nested = capture(root.path(), "old-dir/member");
        std::fs::rename(
            root.path().join("old-dir"),
            root.path().join("relocated-dir"),
        )
        .unwrap();
        std::fs::create_dir(root.path().join("old-dir")).unwrap();
        std::fs::write(root.path().join("old-dir/member"), b"original").unwrap();
        assert_eq!(
            crate::endpoint::source_identity::metadata_identity(
                &nested.file.metadata().unwrap(),
                EntryKind::File,
            ),
            Some(nested.observation.identity)
        );
        assert!(matches!(
            nested.validate_blocking(),
            Err(SourceFileError::Changed { .. })
        ));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn native_flags_getter_does_not_reopen_replaced_source_name() {
        use std::os::fd::AsRawFd;
        use std::os::macos::fs::MetadataExt;
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("file");
        std::fs::write(&path, b"original").unwrap();
        let original = File::open(&path).unwrap();
        // SAFETY: setup owns a live regular-file FD; UF_HIDDEN is reversible
        // and does not block cleanup. No transfer code mutates flags.
        assert_eq!(
            unsafe { libc::fchflags(original.as_raw_fd(), libc::UF_HIDDEN) },
            0
        );
        let source = capture(root.path(), "file");
        std::fs::rename(&path, root.path().join("old")).unwrap();
        std::fs::write(&path, b"foreign!").unwrap();
        assert_ne!(
            original.metadata().unwrap().st_flags(),
            std::fs::metadata(&path).unwrap().st_flags()
        );
        assert_eq!(
            source
                .observation
                .rooted
                .read_open_file_bsd_flags_blocking(&source.file)
                .unwrap(),
            original.metadata().unwrap().st_flags()
        );
        assert!(source.validate_blocking().is_err());
    }
}

impl From<SourceFileError> for crate::remote::transfer::RemoteTransferError {
    fn from(error: SourceFileError) -> Self {
        // Preserve SOURCE/root roles at the shared transfer boundary. In
        // particular, a catalogue race must not become an opaque I/O failure.
        match error {
            SourceFileError::Rooted(error) => Self::RootedFs(error),
            SourceFileError::Io(error) => Self::Io(error),
            SourceFileError::Input(error) => Self::Local(error),
            SourceFileError::Changed { path } => {
                Self::RootedFs(RootedFsError::SourceBindingChanged(path))
            }
        }
    }
}
