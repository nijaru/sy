use super::*;
use std::sync::mpsc;
use std::time::Duration;

#[test]
fn native_effect_does_not_wait_for_readers_and_unrelated_work_progresses() {
    let first = Arc::new(tempfile::tempfile().unwrap());
    let alias = Arc::new(first.try_clone().unwrap());
    let unrelated = Arc::new(tempfile::tempfile().unwrap());
    let activity = Activity::default();
    let read = activity.read(&first).unwrap();
    let (written, writes) = mpsc::channel();
    let (release, released) = mpsc::channel();
    let (read_again, reads) = mpsc::channel();
    std::thread::scope(|scope| {
        let writer_activity = &activity;
        scope.spawn(move || {
            let _write = writer_activity.write(alias).unwrap();
            written.send(()).unwrap();
            released.recv_timeout(Duration::from_secs(10)).unwrap();
        });
        // An active read never occupies the worker needed to finish retirement.
        writes.recv_timeout(Duration::from_secs(10)).unwrap();
        let reader_activity = &activity;
        let later = Arc::clone(&first);
        scope.spawn(move || {
            let _read = reader_activity.read(&later).unwrap();
            read_again.send(()).unwrap();
        });
        drop(activity.write(unrelated).unwrap());
        assert!(reads.try_recv().is_err());
        release.send(()).unwrap();
        reads.recv_timeout(Duration::from_secs(10)).unwrap();
        assert!(read.verify(&first).unwrap());
    });
}

#[test]
fn even_known_native_bookkeeping_cannot_advance_a_running_read() {
    for foreign_edit in [false, true] {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("file");
        let alias = root.path().join("alias");
        std::fs::write(&path, b"original").unwrap();
        std::fs::hard_link(&path, &alias).unwrap();
        let file = Arc::new(File::open(&path).unwrap());
        let activity = Activity::default();
        let read = activity.read(&file).unwrap();
        if foreign_edit {
            let mtime = filetime::FileTime::from_last_modification_time(&file.metadata().unwrap());
            std::fs::write(&path, b"modified").unwrap();
            filetime::set_file_mtime(&path, mtime).unwrap();
        }
        let writer = activity.write(Arc::clone(&file)).unwrap();
        let before = stat_fd(file.as_raw_fd()).unwrap();
        std::fs::remove_file(&alias).unwrap();
        let after = stat_fd(file.as_raw_fd()).unwrap();
        assert!(staging::same_preserved_state(&before, &after));
        assert_eq!(before.st_nlink.checked_sub(1), Some(after.st_nlink));
        drop(writer);
        assert!(!read.verify(&file).unwrap());
        // A later native interval cannot repair the failed fixed observation.
        drop(activity.write(Arc::clone(&file)).unwrap());
        assert!(!read.verify(&file).unwrap());
    }
}

#[test]
fn inactive_files_do_not_accumulate_coordination_state() {
    let activity = Activity::default();
    let active = tempfile::tempfile().unwrap();
    let _read = activity.read(&active).unwrap();
    for _ in 0..256 {
        let file = Arc::new(tempfile::tempfile().unwrap());
        drop(activity.write(file).unwrap());
        // One active SOURCE object and at most this latest expired weak slot.
        assert!(activity.objects.lock().unwrap().len() <= 2);
    }
}
