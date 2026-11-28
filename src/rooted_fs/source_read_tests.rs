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
    let read = source
        .begin_source_input_read_blocking(&path, &file)
        .unwrap();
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
        source.validate_source_path_blocking(&path),
        Err(RootedFsError::SourceRaceCutoff)
    ));
}

#[test]
fn preservation_edits_during_a_read_are_not_link_bookkeeping() {
    let (_fixture, source, path) = fixture();
    let file = source.open_source_following_blocking(&path).unwrap();
    let read = source
        .begin_source_input_read_blocking(&path, &file)
        .unwrap();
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
