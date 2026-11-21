use super::*;
use futures::StreamExt;

fn fixture() -> (tempfile::TempDir, RootedFs, RelativePath) {
    let fixture = tempfile::tempdir().unwrap();
    let source = fixture.path().join("source");
    std::fs::create_dir(&source).unwrap();
    std::fs::write(source.join("file"), b"ORIGIN!").unwrap();
    filetime::set_file_mtime(
        source.join("file"),
        filetime::FileTime::from_unix_time(1_600_000_000, 123),
    )
    .unwrap();
    let root = crate::endpoint::source_root::SourceRoot::open_blocking(source).unwrap();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let entries =
        runtime.block_on(async { root.entries(Default::default()).collect::<Vec<_>>().await });
    assert_eq!(entries.len(), 1);
    assert!(entries[0].is_ok());
    (fixture, root.rooted(), RelativePath::new("file").unwrap())
}

#[test]
fn restored_mtime_does_not_hide_an_in_window_byte_change() {
    let (_fixture, source, path) = fixture();
    let file = source.open_source_following_blocking(&path).unwrap();
    let original_mtime = filetime::FileTime::from_last_modification_time(&file.metadata().unwrap());
    let read = source.begin_source_read_blocking(&path, &file).unwrap();
    let mut bytes = Vec::new();
    std::io::Read::read_to_end(&mut read.file(), &mut bytes).unwrap();
    assert_eq!(bytes, b"ORIGIN!");
    std::fs::write(source.root_path().join("file"), b"CHANGED").unwrap();
    filetime::set_file_mtime(source.root_path().join("file"), original_mtime).unwrap();
    assert!(matches!(
        read.finish(),
        Err(RootedFsError::SourceBindingChanged(_))
    ));
    assert!(matches!(
        source.validate_catalogued_source_blocking(&path),
        Err(RootedFsError::SourceRaceCutoff)
    ));
}

#[test]
fn restored_mtime_cannot_replace_the_original_version_before_or_between_reads() {
    use std::os::unix::fs::MetadataExt;

    for completed_read in [false, true] {
        let (_fixture, source, path) = fixture();
        let file = source.open_source_following_blocking(&path).unwrap();
        if completed_read {
            let read = source.begin_source_read_blocking(&path, &file).unwrap();
            let mut bytes = Vec::new();
            std::io::Read::read_to_end(&mut read.file(), &mut bytes).unwrap();
            assert_eq!(bytes, b"ORIGIN!");
            read.finish().unwrap();
        }
        let before = file.metadata().unwrap();
        let original_mtime = filetime::FileTime::from_last_modification_time(&before);
        std::fs::write(source.root_path().join("file"), b"CHANGED").unwrap();
        filetime::set_file_mtime(source.root_path().join("file"), original_mtime).unwrap();
        let after = file.metadata().unwrap();
        assert_eq!(before.ino(), after.ino());
        assert_eq!(before.len(), after.len());
        assert_eq!(
            original_mtime,
            filetime::FileTime::from_last_modification_time(&after)
        );
        assert_ne!(
            (before.ctime(), before.ctime_nsec()),
            (after.ctime(), after.ctime_nsec())
        );

        let result = source.begin_source_read_blocking(&path, &file);
        assert!(
            matches!(result, Err(RootedFsError::SourceBindingChanged(_))),
            "a fresh read window must not adopt changed bytes (prior read: {completed_read})"
        );
        assert!(matches!(
            source.validate_catalogued_source_blocking(&path),
            Err(RootedFsError::SourceRaceCutoff)
        ));
    }
}

#[test]
fn unregistered_link_retirement_between_reads_does_not_create_a_continuation() {
    use std::os::unix::fs::MetadataExt;

    let (fixture, source, path) = fixture();
    let file = source.open_source_following_blocking(&path).unwrap();
    let before = file.metadata().unwrap();
    source
        .begin_source_read_blocking(&path, &file)
        .unwrap()
        .finish()
        .unwrap();
    let alias = fixture.path().join("foreign-alias");
    std::fs::hard_link(source.root_path().join("file"), &alias).unwrap();
    std::fs::remove_file(alias).unwrap();
    let after = file.metadata().unwrap();
    assert_eq!(before.nlink(), after.nlink());
    assert_ne!(
        (before.ctime(), before.ctime_nsec()),
        (after.ctime(), after.ctime_nsec())
    );
    assert!(matches!(
        source.begin_source_read_blocking(&path, &file),
        Err(RootedFsError::SourceBindingChanged(_))
    ));
}

#[test]
fn directory_binding_does_not_authorize_fresh_preservation_after_capture() {
    let fixture = tempfile::tempdir().unwrap();
    let directory = fixture.path().join("directory");
    std::fs::create_dir(&directory).unwrap();
    let root =
        crate::endpoint::source_root::SourceRoot::open_blocking(fixture.path().to_path_buf())
            .unwrap();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let entries =
        runtime.block_on(async { root.entries(Default::default()).collect::<Vec<_>>().await });
    assert_eq!(entries.len(), 1);
    assert!(entries[0].is_ok());
    let source = root.rooted();
    let path = RelativePath::new("directory").unwrap();
    let file = File::open(&directory).unwrap();
    xattr::set(&directory, "user.sy-original-directory", b"changed").unwrap();
    // Binding continuity is not a claim that requested preservation is current.
    source.validate_source_observation_blocking(&path).unwrap();
    assert!(matches!(
        source.begin_source_read_blocking(&path, &file),
        Err(RootedFsError::SourceBindingChanged(_))
    ));
}

#[test]
fn preservation_edits_during_a_read_are_not_link_bookkeeping() {
    let (_fixture, source, path) = fixture();
    let file = source.open_source_following_blocking(&path).unwrap();
    let read = source.begin_source_read_blocking(&path, &file).unwrap();
    xattr::set(
        source.root_path().join("file"),
        "user.sy-read-window",
        b"changed",
    )
    .unwrap();
    assert!(matches!(
        read.finish(),
        Err(RootedFsError::SourceBindingChanged(_))
    ));
}

#[test]
fn source_references_reject_foreign_runs_and_missing_ordinals_without_rebasing() {
    use crate::engine::domain::SourceReference;

    let (_fixture, source, path) = fixture();
    let (_other_fixture, other, _) = fixture();
    let file = source.open_source_following_blocking(&path).unwrap();
    let reference = source.source_reference_blocking(&path).unwrap();
    let foreign = other.source_reference_blocking(&path).unwrap();
    assert_ne!(reference.run(), foreign.run());
    for invalid in [foreign, SourceReference::new(*reference.run(), u64::MAX)] {
        assert!(matches!(
            source.validate_source_reader_reference_blocking(invalid, &file),
            Err(RootedFsError::SourceReferenceMismatch)
        ));
    }
    source
        .validate_source_reader_reference_blocking(reference, &file)
        .unwrap();
}

#[test]
fn a_finished_window_releases_admission_even_when_its_file_stays_open() {
    let (_fixture, source, path) = fixture();
    let file = source.open_source_following_blocking(&path).unwrap();
    source
        .begin_source_read_blocking(&path, &file)
        .unwrap()
        .finish()
        .unwrap();
    let old = Arc::new(file.try_clone().unwrap());
    let (done, completion) = std::sync::mpsc::channel();
    std::thread::scope(|scope| {
        scope.spawn(|| {
            drop(source.source_activity.write(old).unwrap());
            done.send(()).unwrap();
        });
        completion
            .recv_timeout(std::time::Duration::from_secs(10))
            .unwrap();
    });
    // The retained FD is still usable; it did not retain a byte-read lease.
    source
        .begin_source_read_blocking(&path, &file)
        .unwrap()
        .finish()
        .unwrap();
}
