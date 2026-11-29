use super::*;
use futures::TryStreamExt;
use std::os::unix::fs::PermissionsExt;

#[tokio::test]
async fn incompatible_metadata_input_cuts_off_basic_and_extended_capture_owners() {
    for extended in [false, true] {
        let source = tempfile::tempdir().unwrap();
        let path = source.path().join("file");
        std::fs::write(&path, b"original").unwrap();
        let root = crate::endpoint::source_root::SourceRoot::open(source.path().into())
            .await
            .unwrap();
        let candidate = root
            .entries(Default::default())
            .try_collect::<Vec<_>>()
            .await
            .unwrap()
            .pop()
            .unwrap();
        std::fs::write(&path, b"longer current input").unwrap();
        let result = CapturedMetadata::open_candidate(
            root.rooted(),
            candidate.clone(),
            CaptureRequest {
                preservation: crate::endpoint::io::PreservationRequest {
                    xattrs: extended,
                    acl: false,
                },
                flags: false,
            }
            .into(),
        )
        .await;
        assert!(matches!(result, Err(SyncError::SourceChanged { .. })));
        assert!(
            matches!(
                root.rooted().validate_source_path_blocking(&candidate.path),
                Err(crate::rooted_fs::RootedFsError::SourceRaceCutoff)
            ),
            "extended={extended}"
        );
        assert_eq!(std::fs::read(&path).unwrap(), b"longer current input");
    }
}

#[tokio::test]
async fn directory_metadata_change_during_capture_cannot_pass_with_restored_mtime() {
    use crate::rooted_fs::{PublicationPause, PublicationPausePoint};
    let source = tempfile::tempdir().unwrap();
    let path = source.path().join("dir");
    std::fs::create_dir(&path).unwrap();
    let name = if cfg!(target_os = "linux") {
        "user.sy-capture"
    } else {
        "sy-capture"
    };
    xattr::set(&path, name, b"first").unwrap();
    let root = crate::endpoint::source_root::SourceRoot::open(source.path().into())
        .await
        .unwrap();
    let candidate = root
        .entries(Default::default())
        .try_collect::<Vec<_>>()
        .await
        .unwrap()
        .pop()
        .unwrap();
    let before =
        filetime::FileTime::from_last_modification_time(&std::fs::metadata(&path).unwrap());
    let rooted = root.rooted();
    let (reached, wait) = tokio::sync::oneshot::channel();
    let (resume, input) = std::sync::mpsc::channel();
    // The second binding validation is after preservation was read from the
    // actual held FD, before that input's completion checks.
    rooted.pause_mutation_at(
        1,
        PublicationPause {
            point: PublicationPausePoint::AfterSourceValidation,
            reached,
            resume: input,
        },
    );
    let capture = tokio::spawn(CapturedMetadata::open_candidate(
        rooted,
        candidate,
        CaptureRequest {
            preservation: crate::endpoint::io::PreservationRequest {
                xattrs: true,
                acl: false,
            },
            flags: false,
        }
        .into(),
    ));
    tokio::time::timeout(std::time::Duration::from_secs(5), wait)
        .await
        .unwrap()
        .unwrap();
    xattr::set(&path, name, b"later").unwrap();
    filetime::set_file_mtime(&path, before).unwrap();
    resume.send(()).unwrap();
    let result = tokio::time::timeout(std::time::Duration::from_secs(5), capture)
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(result, Err(SyncError::SourceChanged { .. })));
    assert_eq!(xattr::get(path, name).unwrap().unwrap(), b"later");
}

#[tokio::test]
async fn directory_capture_resolves_actual_basic_and_extended_metadata_in_one_closed_window() {
    for extended in [false, true] {
        let source = tempfile::tempdir().unwrap();
        let path = source.path().join("dir");
        std::fs::create_dir(&path).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o750)).unwrap();
        let name = if cfg!(target_os = "linux") {
            "user.sy-capture"
        } else {
            "sy-capture"
        };
        xattr::set(&path, name, b"captured").unwrap();
        let root = crate::endpoint::source_root::SourceRoot::open(source.path().into())
            .await
            .unwrap();
        let mut candidate = root
            .entries(Default::default())
            .try_collect::<Vec<_>>()
            .await
            .unwrap()
            .pop()
            .unwrap();
        assert!(candidate.is_directory());
        candidate.unix_mode = Some(0o777);
        candidate.modified = crate::engine::domain::Timestamp::UNIX_EPOCH;
        // A directory is not an immutable tree snapshot. Actual time is
        // captured now, not inherited from discovery or an earlier read.
        filetime::set_file_mtime(&path, filetime::FileTime::from_unix_time(1600000000, 123))
            .unwrap();
        let captured = CapturedMetadata::open_candidate(
            root.rooted(),
            candidate,
            CaptureRequest {
                preservation: crate::endpoint::io::PreservationRequest {
                    xattrs: extended,
                    acl: extended && cfg!(feature = "acl"),
                },
                flags: false,
            }
            .into(),
        )
        .await
        .unwrap();
        assert!(captured.metadata.is_dir);
        assert!(!captured.metadata.is_symlink);
        assert_eq!(captured.metadata.size, 0);
        assert_eq!(captured.metadata.mode & 0o7777, 0o750);
        assert_eq!(
            crate::engine::domain::Timestamp::from_system_time(captured.metadata.modified).unwrap(),
            crate::engine::domain::Timestamp::new(1600000000, 123).unwrap()
        );
        if extended {
            assert!(captured
                .preservation
                .xattrs
                .as_ref()
                .unwrap()
                .iter()
                .any(|(key, value)| key == name && value == b"captured"));
            assert_eq!(captured.preservation.acl.is_some(), cfg!(feature = "acl"));
        } else {
            assert!(captured.preservation.xattrs.is_none());
            assert!(captured.preservation.acl.is_none());
        }
        // The returned capsule is only owned values, independent of later
        // SOURCE metadata or namespace changes.
        std::fs::rename(&path, source.path().join("held")).unwrap();
        std::fs::create_dir(&path).unwrap();
        xattr::set(source.path().join("held"), name, b"later").unwrap();
        if extended {
            assert!(captured
                .preservation
                .xattrs
                .unwrap()
                .iter()
                .any(|(key, value)| key == name && value == b"captured"));
        }
    }
}
