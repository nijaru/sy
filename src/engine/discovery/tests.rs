use super::*;
use crate::engine::domain::EntryIdentity;
use proptest::prelude::*;
use std::path::PathBuf;

fn entry(name: &str) -> Entry {
    Entry::file(
        RelativePath::new(name).unwrap(),
        123,
        Timestamp::new(-1, 456).unwrap(),
    )
}

async fn capture(entries: &[Entry]) -> Replay {
    let mut capture = EntryCapture::new().await.unwrap();
    for entry in entries {
        capture.append(entry).await.unwrap();
    }
    capture.replay().await.unwrap()
}

#[tokio::test]
async fn completed_capture_preserves_entry_metadata_and_native_names() {
    let mut file = entry("file");
    file.unix_mode = Some(0o100640);
    file.identity = Some(EntryIdentity::from_bytes([1; 32]));
    file.hardlink_group = Some(EntryIdentity::from_bytes([2; 32]));
    let directory = Entry::directory(RelativePath::new("dir").unwrap(), Timestamp::UNIX_EPOCH);
    let link = Entry::symlink(
        RelativePath::new("link").unwrap(),
        PathBuf::from("../target"),
        file.modified,
    );
    let mut entries = vec![file, directory, link];
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStringExt;
        let raw = std::ffi::OsString::from_vec(vec![b'n', 0xff]);
        entries.push(Entry::symlink(
            RelativePath::new(PathBuf::from(raw.clone())).unwrap(),
            PathBuf::from(raw),
            Timestamp::UNIX_EPOCH,
        ));
    }
    entries.sort_by(|left, right| left.path.cmp(&right.path));
    let mut replay = capture(&entries).await;
    for expected in entries {
        assert_eq!(replay.next().await.unwrap(), Some(expected));
    }
    assert!(replay.next().await.unwrap().is_none());
    assert!(capture(&[]).await.next().await.unwrap().is_none());
}

fn record(path: &[u8]) -> Record<'_> {
    Record {
        path,
        kind: Kind::File,
        size: 1,
        seconds: 0,
        nanoseconds: 0,
        mode: None,
        target: None,
        identity: None,
        hardlink_group: None,
    }
}

#[test]
fn records_reject_invalid_fields_and_trailing_bytes() {
    for path in ["", "../outside", "/absolute", "nul\0name"] {
        let bytes = native_path::encode(Path::new(path).as_os_str());
        assert!(decode(&postcard::to_allocvec(&record(&bytes)).unwrap()).is_err());
    }
    let path = native_path::encode(Path::new("file").as_os_str());
    let mut valid = record(&path);
    valid.nanoseconds = 1_000_000_000;
    assert!(decode(&postcard::to_allocvec(&valid).unwrap()).is_err());
    let mut payload = encode(&entry("a")).unwrap();
    payload.push(0);
    assert!(decode(&payload).is_err());
}

#[tokio::test]
async fn invalid_entry_order_cannot_seal_partial_discovery() {
    for name in ["a", "b"] {
        let mut capture = EntryCapture::new().await.unwrap();
        capture.append(&entry("b")).await.unwrap();
        assert!(capture.append(&entry(name)).await.is_err());
        assert!(capture.seal().await.is_err());
    }
}

#[test]
fn oversized_paths_are_rejected_before_capture() {
    let huge = "a".repeat(MAX_PATH_BYTES + 1);
    assert!(encode(&entry(&huge)).is_err());
    let mut link = entry("a");
    link.kind = EntryKind::Symlink;
    link.symlink_target = Some(PathBuf::from(huge));
    assert!(encode(&link).is_err());
}

proptest! {
    #[test]
    fn arbitrary_record_bytes_do_not_panic(bytes in proptest::collection::vec(any::<u8>(), 0..1024)) {
        let _ = decode(&bytes);
    }
}

#[cfg(unix)]
async fn scratch(replay: &Replay) -> std::fs::File {
    replay
        .file
        .get_ref()
        .try_clone()
        .await
        .unwrap()
        .into_std()
        .await
}

#[cfg(unix)]
#[tokio::test]
async fn damaged_payload_and_oversized_lengths_fail_terminally() {
    use std::os::unix::fs::FileExt;
    for header in [false, true] {
        let mut replay = capture(&[entry("a")]).await;
        let file = scratch(&replay).await;
        if header {
            file.write_all_at(&u32::MAX.to_be_bytes(), 0).unwrap();
        } else {
            file.write_all_at(&[0xff], HEADER_BYTES).unwrap();
        }
        assert!(replay.next().await.is_err());
        assert!(replay.next().await.is_err());
    }
}

#[cfg(unix)]
#[tokio::test]
async fn incomplete_records_and_appended_bytes_are_not_successful_eof() {
    use std::os::unix::fs::FileExt;
    for length in [0, 3, HEADER_BYTES, u64::MAX] {
        let mut replay = capture(&[entry("a")]).await;
        let file = scratch(&replay).await;
        if length == u64::MAX {
            file.write_all_at(b"extra", replay.end).unwrap();
            assert_eq!(replay.next().await.unwrap(), Some(entry("a")));
        } else {
            file.set_len(length).unwrap();
        }
        assert!(replay.next().await.is_err());
    }
}

#[cfg(unix)]
#[tokio::test]
async fn record_reordering_is_detected() {
    use std::os::unix::fs::FileExt;
    let mut replay = capture(&[entry("a"), entry("b")]).await;
    let file = scratch(&replay).await;
    let record_length = HEADER_BYTES + u64::try_from(encode(&entry("a")).unwrap().len()).unwrap();
    let mut second = vec![0; usize::try_from(record_length).unwrap()];
    file.read_exact_at(&mut second, record_length).unwrap();
    file.write_all_at(&second, 0).unwrap();
    assert!(replay.next().await.is_err());
}
