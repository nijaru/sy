use super::*;
use std::io::{Read, Seek, SeekFrom};

#[test]
fn rooted_opening_version_cuts_off_before_preservation_registration() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("file");
    std::fs::write(&path, b"original").unwrap();
    let rooted = RootedFs::open_blocking_for_worker(directory.path().into()).unwrap();
    crate::rooted_fs::test_source::scan_blocking(&rooted);
    let relative = RelativePath::new("file").unwrap();
    let file = rooted.open_source_input_blocking(&relative).unwrap();
    let input = NativeSource::new(file, Some(rooted.clone()), relative.clone()).unwrap();
    xattr::set(&path, "user.sy-before-preservation", b"later").unwrap();
    let result = input.read_preservation(super::super::source_capture::CaptureRequest {
        preservation: super::super::io::PreservationRequest {
            xattrs: true,
            acl: false,
        },
        flags: false,
    });
    assert!(matches!(result, Err(SyncError::SourceChanged { .. })));
    assert!(matches!(
        rooted.validate_catalogued_source_blocking(&relative),
        Err(crate::rooted_fs::RootedFsError::SourceRaceCutoff)
    ));
    assert_eq!(std::fs::read(path).unwrap(), b"original");
}

#[test]
fn direct_input_rejects_parent_substitution_with_the_same_file_bytes() {
    let root = tempfile::tempdir().unwrap();
    std::fs::create_dir(root.path().join("dir")).unwrap();
    std::fs::write(root.path().join("dir/file"), b"original").unwrap();
    let mut rooted = RootedFs::open_blocking_for_worker(root.path().into()).unwrap();
    rooted.use_direct_source_address();
    crate::rooted_fs::test_source::scan_blocking(&rooted);
    let path = RelativePath::new("dir/file").unwrap();
    let file = rooted.open_source_input_blocking(&path).unwrap();
    let input = NativeSource::new(file, Some(rooted), path).unwrap();
    let changed = input.read(|_| {
        std::fs::rename(root.path().join("dir"), root.path().join("moved"))?;
        std::fs::create_dir(root.path().join("dir"))?;
        std::fs::write(root.path().join("dir/file"), b"original")
    });
    assert!(matches!(changed, Err(SyncError::SourceChanged { .. })));
}

#[test]
fn direct_completion_rejects_a_rebound_input_after_the_byte_pass() {
    let root = tempfile::tempdir().unwrap();
    let name = root.path().join("file");
    std::fs::write(&name, b"original").unwrap();
    let mut rooted = RootedFs::open_blocking_for_worker(root.path().into()).unwrap();
    rooted.use_direct_source_address();
    crate::rooted_fs::test_source::scan_blocking(&rooted);
    let relative = RelativePath::new("file").unwrap();
    let file = rooted.open_source_input_blocking(&relative).unwrap();
    let input = NativeSource::new(file, Some(rooted), relative).unwrap();
    let (input, ()) = input.read(|mut file| file.read_exact(&mut [0; 8])).unwrap();
    std::fs::rename(&name, root.path().join("held")).unwrap();
    std::fs::write(&name, b"original").unwrap();
    assert!(matches!(
        input.finish_direct(),
        Err(SyncError::SourceChanged { .. })
    ));
}

#[test]
fn input_version_survives_successful_sampling_and_fallback() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("file");
    std::fs::write(&path, b"original").unwrap();
    let input = NativeSource::new(
        File::open(&path).unwrap(),
        None,
        RelativePath::new("file").unwrap(),
    )
    .unwrap();
    let modified = filetime::FileTime::from_system_time(input.metadata().modified);
    let (input, ()) = input
        .read(|mut file| {
            let mut sample = [0; 3];
            file.read_exact(&mut sample)?;
            assert_eq!(&sample, b"ori");
            file.seek(SeekFrom::Start(0))?;
            Ok(())
        })
        .unwrap();
    std::fs::write(&path, b"modified").unwrap();
    filetime::set_file_mtime(&path, modified).unwrap();
    let result = input.read(|mut file| {
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)?;
        Ok(bytes)
    });
    assert!(
        matches!(result, Err(SyncError::SourceChanged { .. })),
        "fallback adopted a newer input after sampling"
    );
}

#[test]
fn input_version_starts_before_the_first_byte_operation() {
    for preservation_change in [false, true] {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("file");
        std::fs::write(&path, b"original").unwrap();
        let file = File::open(&path).unwrap();
        let modified = filetime::FileTime::from_last_modification_time(&file.metadata().unwrap());
        let input = NativeSource::new(file, None, RelativePath::new("file").unwrap()).unwrap();
        if preservation_change {
            xattr::set(&path, "user.sy-input", b"changed").unwrap();
        } else {
            std::fs::write(&path, b"modified").unwrap();
            filetime::set_file_mtime(&path, modified).unwrap();
        }
        let result = input.read(|mut file| {
            let mut bytes = Vec::new();
            file.read_to_end(&mut bytes)?;
            Ok(bytes)
        });
        assert!(
            matches!(result, Err(SyncError::SourceChanged { .. })),
            "input adopted a change before its first read"
        );
    }
}
