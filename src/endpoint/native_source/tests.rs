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
