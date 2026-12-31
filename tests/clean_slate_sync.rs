#![cfg(unix)]
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn tree(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("sy-clean-slate-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn run(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_sy"))
        .args(args)
        .output()
        .unwrap()
}

fn write(path: &Path, content: &str) {
    use std::fs::FileTimes;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{Duration, SystemTime};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, content).unwrap();
    // Coarse-timestamp filesystems can give two sequential writes
    // identical mtimes, which would make same-size files look
    // unchanged to the quick check. Stamp a distinct mtime.
    let slot = COUNTER.fetch_add(1, Ordering::Relaxed);
    let when = SystemTime::UNIX_EPOCH + Duration::from_secs(1_600_000_000 + slot * 2);
    let file = fs::OpenOptions::new().write(true).open(path).unwrap();
    file.set_times(FileTimes::new().set_modified(when)).unwrap();
}

fn set_mtime(path: &Path, when: std::time::SystemTime) {
    use std::fs::FileTimes;
    let file = fs::File::open(path).unwrap();
    file.set_times(FileTimes::new().set_modified(when)).unwrap();
}

fn stdout(output: &Output) -> String {
    String::from_utf8(output.stdout.clone()).unwrap()
}

#[test]
fn contents_copy_creates_then_skips_unchanged() {
    let base = tree("basic");
    let src = base.join("src");
    let dst = base.join("dst");
    write(&src.join("a.txt"), "hello");
    write(&src.join("sub/b.txt"), "world");
    let first = run(&[
        "-a",
        &(src.to_string_lossy().to_string() + "/"),
        &dst.to_string_lossy(),
    ]);
    assert!(
        first.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&first.stderr)
    );
    assert_eq!(fs::read_to_string(dst.join("a.txt")).unwrap(), "hello");
    assert_eq!(fs::read_to_string(dst.join("sub/b.txt")).unwrap(), "world");
    assert!(
        stdout(&first).contains("2 created"),
        "stdout: {}",
        stdout(&first)
    );

    let second = run(&[
        "-a",
        &(src.to_string_lossy().to_string() + "/"),
        &dst.to_string_lossy(),
    ]);
    assert!(second.status.success());
    assert!(
        stdout(&second).contains("2 skipped"),
        "stdout: {}",
        stdout(&second)
    );
    let _ = fs::remove_dir_all(&base);
}

#[cfg(target_os = "linux")]
#[test]
fn non_utf8_directory_operand_preserves_trailing_slash() {
    use std::os::unix::ffi::OsStrExt;
    let base = tree("non-utf8");
    let src = base.join(std::ffi::OsStr::from_bytes(b"src\xff"));
    let dst = base.join("out");
    write(&src.join("data"), "payload");
    let mut contents = src.into_os_string();
    contents.push("/");
    let out = Command::new(env!("CARGO_BIN_EXE_sy"))
        .arg(contents)
        .arg(&dst)
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    assert_eq!(fs::read(dst.join("data")).unwrap(), b"payload");
    fs::remove_dir_all(base).unwrap();
}

#[cfg(target_os = "macos")]
#[test]
fn symlink_xattrs_round_trip_without_touching_target() {
    let base = tree("link-xattr");
    let shim = ssh_shim(&base);
    let src = base.join("source");
    let dst = base.join("dest");
    let target = base.join("target");
    write(&target, "untouched");
    fs::create_dir(&src).unwrap();
    let link = src.join("link");
    std::os::unix::fs::symlink(&target, &link).unwrap();
    let key = "user.sytest";
    xattr::set(&target, key, b"target").unwrap();
    for (i, value) in [Some("first"), Some("next"), None].into_iter().enumerate() {
        if let Some(value) = value {
            xattr::set(&link, key, value.as_bytes()).unwrap();
        } else {
            xattr::remove(&link, key).unwrap();
        }
        let mut from = contents_arg(&src);
        let mut to = contents_arg(&dst);
        match i {
            1 => from = format!("peer:{from}"),
            2 => to = format!("peer:{to}"),
            _ => {}
        }
        let out = run_with_shim(&shim, &["-aX", &from, &to]);
        assert!(out.status.success(), "{out:?}");
        assert_eq!(
            xattr::get(dst.join("link"), key).unwrap().as_deref(),
            value.map(str::as_bytes)
        );
        assert_eq!(fs::read_link(dst.join("link")).unwrap(), target);
        assert_eq!(xattr::get(&target, key).unwrap().unwrap(), b"target");
    }
    fs::remove_dir_all(base).unwrap();
}

#[test]
fn directory_itself_without_trailing_slash() {
    let base = tree("itself");
    let src = base.join("mysrc");
    let dst = base.join("dst");
    write(&src.join("a.txt"), "x");
    let out = run(&[&src.to_string_lossy(), &dst.to_string_lossy()]);
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(fs::read_to_string(dst.join("mysrc/a.txt")).unwrap(), "x");
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn dry_run_writes_nothing() {
    let base = tree("dry");
    let src = base.join("src");
    let dst = base.join("dst");
    write(&src.join("a.txt"), "data");
    let out = run(&[
        "-n",
        &(src.to_string_lossy().to_string() + "/"),
        &dst.to_string_lossy(),
    ]);
    assert!(out.status.success());
    assert!(
        stdout(&out).contains("1 created"),
        "stdout: {}",
        stdout(&out)
    );
    assert!(!dst.exists());
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn relative_file_operands_use_current_directory() {
    let base = tree("relative-file");
    write(&base.join("a.txt"), "relative");
    let out = Command::new(env!("CARGO_BIN_EXE_sy"))
        .current_dir(&base)
        .args(["a.txt", "out.txt"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        fs::read_to_string(base.join("out.txt")).unwrap(),
        "relative"
    );
    assert!(stdout(&out).contains("0 dirs"), "stdout: {}", stdout(&out));
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn overlapping_paths_are_refused_before_writing() {
    let base = tree("overlap");
    let src = base.join("src");
    write(&src.join("a.txt"), "data");
    let contents = contents_arg(&src);
    let nested = src.join("nested");
    let out = run(&["-a", &contents, &nested.to_string_lossy()]);
    assert!(!out.status.success());
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("overlap"),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(!nested.exists());

    let out = run(&["-a", &contents, &src.to_string_lossy()]);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("overlap"));

    let file = src.join("a.txt");
    let out = run(&[&file.to_string_lossy(), &file.to_string_lossy()]);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("overlap"));

    let dest = base.join("dest");
    let backup = src.join("backup");
    let out = run(&[
        "-a",
        "-b",
        &format!("--backup-dir={}", backup.display()),
        &contents,
        &dest.to_string_lossy(),
    ]);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("overlap"));
    assert!(!dest.exists());

    fs::create_dir_all(&dest).unwrap();
    let out = run(&[
        "-a",
        "-b",
        "--backup-dir=.",
        &contents,
        &dest.to_string_lossy(),
    ]);
    assert!(!out.status.success());
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("backup directory"),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn default_modes_preserve_executable_bits_and_existing_modes() {
    let base = tree("modes");
    let src = base.join("src");
    let dst = base.join("dst");
    write(&src.join("run.sh"), "#!/bin/sh\n");
    fs::set_permissions(src.join("run.sh"), fs::Permissions::from_mode(0o700)).unwrap();
    fs::set_permissions(&src, fs::Permissions::from_mode(0o700)).unwrap();
    let contents = contents_arg(&src);
    let out = run(&[&contents, &dst.to_string_lossy()]);
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        fs::metadata(dst.join("run.sh"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o700
    );
    assert_eq!(
        fs::metadata(&dst).unwrap().permissions().mode() & 0o777,
        0o700
    );

    // Updating an existing file without -p keeps its destination mode.
    let src_file = src.join("run.sh");
    let dst_file = dst.join("run.sh");
    fs::set_permissions(&dst_file, fs::Permissions::from_mode(0o644)).unwrap();
    write(&src_file, "#!/bin/sh\necho updated\n");
    let out = run(&[&contents, &dst.to_string_lossy()]);
    assert!(out.status.success());
    assert_eq!(
        fs::metadata(&dst_file).unwrap().permissions().mode() & 0o777,
        0o644
    );
    assert_eq!(
        fs::read_to_string(&dst_file).unwrap(),
        "#!/bin/sh\necho updated\n"
    );

    // With -p the source mode replaces the destination mode.
    fs::set_permissions(&src_file, fs::Permissions::from_mode(0o755)).unwrap();
    write(&src_file, "#!/bin/sh\necho perms\n");
    let out = run(&["-a", &contents, &dst.to_string_lossy()]);
    assert!(out.status.success());
    assert_eq!(
        fs::metadata(&dst_file).unwrap().permissions().mode() & 0o777,
        0o755
    );
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn read_only_directories_sync_with_archive() {
    let base = tree("readonly-dirs");
    let src = base.join("src");
    let dst = base.join("dst");
    write(&src.join("locked/inside.txt"), "secret");
    fs::set_permissions(
        src.join("locked/inside.txt"),
        fs::Permissions::from_mode(0o444),
    )
    .unwrap();
    fs::set_permissions(src.join("locked"), fs::Permissions::from_mode(0o555)).unwrap();
    let contents = contents_arg(&src);
    let out = run(&["-a", &contents, &dst.to_string_lossy()]);
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        fs::metadata(dst.join("locked"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o555
    );
    assert_eq!(
        fs::metadata(dst.join("locked/inside.txt"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o444
    );
    // A second run must be able to descend and finalize the read-only dirs.
    let out = run(&["-a", &contents, &dst.to_string_lossy()]);
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        fs::metadata(dst.join("locked"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o555
    );
    for root in [&src, &dst] {
        fs::set_permissions(root.join("locked"), fs::Permissions::from_mode(0o700)).unwrap();
    }
    fs::remove_dir_all(&base).unwrap();
}

#[test]
fn existing_read_only_destination_dir_is_finalized_with_archive() {
    let base = tree("dest-readonly");
    let src = base.join("src");
    let dst = base.join("dst");
    write(&src.join("sub/new.txt"), "new");
    fs::create_dir_all(dst.join("sub")).unwrap();
    fs::set_permissions(dst.join("sub"), fs::Permissions::from_mode(0o555)).unwrap();
    fs::set_permissions(src.join("sub"), fs::Permissions::from_mode(0o755)).unwrap();
    let contents = contents_arg(&src);
    let out = run(&["-a", &contents, &dst.to_string_lossy()]);
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(fs::read_to_string(dst.join("sub/new.txt")).unwrap(), "new");
    assert_eq!(
        fs::metadata(dst.join("sub")).unwrap().permissions().mode() & 0o777,
        0o755
    );
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn metadata_only_update_isolates_unselected_hardlinks() {
    use std::os::unix::fs::MetadataExt;
    let base = tree("metadata-alias");
    let src = base.join("src");
    let dst = base.join("dst");
    let selected = dst.join("file");
    let other = base.join("outside");
    write(&src.join("file"), "new");
    write(&selected, "old");
    fs::set_permissions(src.join("file"), fs::Permissions::from_mode(0o600)).unwrap();
    fs::set_permissions(&selected, fs::Permissions::from_mode(0o644)).unwrap();
    fs::hard_link(&selected, &other).unwrap();
    let original = fs::metadata(&other).unwrap();
    for dry in [true, false] {
        let mut args = vec!["-p", "--size-only", "--remove-source-files"];
        if dry {
            args.push("-n");
        }
        let from = contents_arg(&src);
        args.extend([from.as_str(), dst.to_str().unwrap()]);
        let out = run(&args);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let metadata = fs::metadata(&selected).unwrap();
        assert_eq!(metadata.ino() == original.ino(), dry);
        assert_eq!(metadata.mode() & 0o777, if dry { 0o644 } else { 0o600 });
        assert_eq!(fs::metadata(&other).unwrap().mode(), original.mode());
        assert_eq!(fs::read_to_string(&selected).unwrap(), "old");
        assert_eq!(fs::read_to_string(src.join("file")).unwrap(), "new");
    }
    fs::remove_dir_all(base).unwrap();
}

#[test]
fn metadata_update_handles_read_only_and_unreadable_files() {
    let base = tree("meta-readonly-update");
    let src = base.join("src");
    let dst = base.join("dst");
    let src_file = src.join("a.txt");
    let dst_file = dst.join("a.txt");
    write(&src_file, "data");
    xattr::set(&src_file, "user.sytest", b"one").unwrap();
    let contents = contents_arg(&src);
    let out = run(&["-a", "-X", &contents, &dst.to_string_lossy()]);
    assert!(out.status.success());
    fs::set_permissions(&dst_file, fs::Permissions::from_mode(0o444)).unwrap();
    fs::set_permissions(&src_file, fs::Permissions::from_mode(0o644)).unwrap();
    xattr::set(&src_file, "user.sytest", b"two").unwrap();
    let out = run(&["-a", "-X", &contents, &dst.to_string_lossy()]);
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        fs::metadata(&dst_file).unwrap().permissions().mode() & 0o777,
        0o644
    );
    assert_eq!(
        xattr::get(&dst_file, "user.sytest").unwrap(),
        Some(b"two".to_vec())
    );

    // A mode-only update must open a mode-000 destination temporarily.
    fs::set_permissions(&dst_file, fs::Permissions::from_mode(0o000)).unwrap();
    let out = run(&["-a", &contents, &dst.to_string_lossy()]);
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        fs::metadata(&dst_file).unwrap().permissions().mode() & 0o777,
        0o644
    );
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn archive_sync_enters_mode_zero_destination_directory() {
    let base = tree("dest-mode-zero");
    let src = base.join("src");
    let dst = base.join("dst");
    write(&src.join("sub/new.txt"), "new");
    fs::set_permissions(src.join("sub"), fs::Permissions::from_mode(0o755)).unwrap();
    fs::create_dir_all(dst.join("sub")).unwrap();
    fs::set_permissions(dst.join("sub"), fs::Permissions::from_mode(0o000)).unwrap();
    let contents = contents_arg(&src);
    let out = run(&["-a", &contents, &dst.to_string_lossy()]);
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(fs::read_to_string(dst.join("sub/new.txt")).unwrap(), "new");
    assert_eq!(
        fs::metadata(dst.join("sub")).unwrap().permissions().mode() & 0o777,
        0o755
    );
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn contents_copy_applies_root_directory_metadata() {
    let base = tree("root-meta");
    let src = base.join("src");
    let dst = base.join("dst");
    write(&src.join("a.txt"), "a");
    let when = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_500_000_000);
    fs::set_permissions(&src, fs::Permissions::from_mode(0o700)).unwrap();
    set_mtime(&src, when);
    fs::create_dir_all(&dst).unwrap();
    fs::set_permissions(&dst, fs::Permissions::from_mode(0o755)).unwrap();
    let contents = contents_arg(&src);
    let out = run(&["-a", &contents, &dst.to_string_lossy()]);
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        fs::metadata(&dst).unwrap().permissions().mode() & 0o777,
        0o700
    );
    assert_eq!(fs::metadata(&dst).unwrap().modified().unwrap(), when);
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn ignore_times_forces_regulare_file_copy() {
    let base = tree("ignore-times");
    let src = base.join("src");
    let dst = base.join("dst");
    write(&src.join("a.txt"), "aaaa");
    let contents = contents_arg(&src);
    let out = run(&["-a", &contents, &dst.to_string_lossy()]);
    assert!(out.status.success());
    fs::write(dst.join("a.txt"), "bbbb").unwrap();
    set_mtime(
        &dst.join("a.txt"),
        fs::metadata(src.join("a.txt")).unwrap().modified().unwrap(),
    );
    let out = run(&["-a", "-I", &contents, &dst.to_string_lossy()]);
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(fs::read_to_string(dst.join("a.txt")).unwrap(), "aaaa");
    assert!(
        stdout(&out).contains("1 updated"),
        "stdout: {}",
        stdout(&out)
    );
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn xattrs_update_and_remove_without_rewriting_content() {
    let base = tree("xattr-update");
    let src = base.join("src");
    let dst = base.join("dst");
    let file = src.join("a.txt");
    let dest_file = dst.join("a.txt");
    write(&file, "data");
    xattr::set(&file, "user.sytest", b"one").unwrap();
    let contents = contents_arg(&src);
    let out = run(&["-a", "-X", &contents, &dst.to_string_lossy()]);
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        xattr::get(&dest_file, "user.sytest").unwrap(),
        Some(b"one".to_vec())
    );
    xattr::set(&file, "user.sytest", b"two").unwrap();
    let out = run(&["-a", "-X", &contents, &dst.to_string_lossy()]);
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        stdout(&out).contains("1 updated"),
        "stdout: {}",
        stdout(&out)
    );
    assert_eq!(
        xattr::get(&dest_file, "user.sytest").unwrap(),
        Some(b"two".to_vec())
    );
    xattr::remove(&file, "user.sytest").unwrap();
    let out = run(&["-a", "-X", &contents, &dst.to_string_lossy()]);
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(xattr::get(&dest_file, "user.sytest").unwrap(), None);
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn directory_extra_xattrs_are_removed() {
    let base = tree("xattr-dir");
    let src = base.join("src");
    let dst = base.join("dst");
    write(&src.join("sub/a.txt"), "a");
    xattr::set(src.join("sub"), "user.sydir", b"src").unwrap();
    let contents = contents_arg(&src);
    let out = run(&["-a", "-X", &contents, &dst.to_string_lossy()]);
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        xattr::get(dst.join("sub"), "user.sydir").unwrap(),
        Some(b"src".to_vec())
    );
    xattr::set(dst.join("sub"), "user.syextra", b"stale").unwrap();
    let out = run(&["-a", "-X", &contents, &dst.to_string_lossy()]);
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(xattr::get(dst.join("sub"), "user.syextra").unwrap(), None);
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn hardlink_topology_is_repaired_when_content_is_unchanged() {
    let base = tree("hardlink-repair");
    let src = base.join("src");
    let dst = base.join("dst");
    write(&src.join("a.txt"), "shared");
    fs::hard_link(src.join("a.txt"), src.join("b.txt")).unwrap();
    let contents = contents_arg(&src);
    let out = run(&["-a", "-H", &contents, &dst.to_string_lossy()]);
    assert!(out.status.success());
    fs::remove_file(dst.join("b.txt")).unwrap();
    fs::copy(dst.join("a.txt"), dst.join("b.txt")).unwrap();
    set_mtime(
        &dst.join("b.txt"),
        fs::metadata(src.join("b.txt")).unwrap().modified().unwrap(),
    );
    use std::os::unix::fs::MetadataExt;
    assert_ne!(
        fs::metadata(dst.join("a.txt")).unwrap().ino(),
        fs::metadata(dst.join("b.txt")).unwrap().ino()
    );
    let out = run(&["-a", "-H", &contents, &dst.to_string_lossy()]);
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        fs::metadata(dst.join("a.txt")).unwrap().ino(),
        fs::metadata(dst.join("b.txt")).unwrap().ino()
    );
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn preserve_times_and_permissions() {
    let base = tree("meta");
    let src = base.join("src");
    let dst = base.join("dst");
    let file = src.join("run.sh");
    write(&file, "#!/bin/sh\n");
    fs::set_permissions(&file, fs::Permissions::from_mode(0o751)).unwrap();
    let out = run(&[
        "-a",
        &(src.to_string_lossy().to_string() + "/"),
        &dst.to_string_lossy(),
    ]);
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let dest_file = dst.join("run.sh");
    assert_eq!(
        fs::metadata(&dest_file).unwrap().permissions().mode() & 0o777,
        0o751
    );
    assert_eq!(
        fs::metadata(&dest_file).unwrap().modified().unwrap(),
        fs::metadata(&file).unwrap().modified().unwrap()
    );
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn symlink_copied_as_symlink() {
    let base = tree("link");
    let src = base.join("src");
    let dst = base.join("dst");
    write(&src.join("a.txt"), "kept");
    std::os::unix::fs::symlink("a.txt", src.join("zlink")).unwrap();
    let contents = src.to_string_lossy().to_string() + "/";
    let out = run(&["-a", &contents, &dst.to_string_lossy()]);
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(fs::read_to_string(dst.join("a.txt")).unwrap(), "kept");
    let dest_link = dst.join("zlink");
    assert!(fs::symlink_metadata(&dest_link)
        .unwrap()
        .file_type()
        .is_symlink());
    assert_eq!(fs::read_link(&dest_link).unwrap(), Path::new("a.txt"));
    let second = run(&["-a", &contents, &dst.to_string_lossy()]);
    assert!(second.status.success());
    assert!(
        stdout(&second).contains("2 skipped"),
        "stdout: {}",
        stdout(&second)
    );
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn destination_symlink_leaf_is_not_followed_or_replaced() {
    let base = tree("destlink");
    let src = base.join("src");
    let dst = base.join("dst");
    let outside = base.join("outside.txt");
    write(&src.join("a.txt"), "replacement");
    fs::create_dir_all(&dst).unwrap();
    write(&outside, "original");
    std::os::unix::fs::symlink(&outside, dst.join("a.txt")).unwrap();
    let out = run(&[
        &(src.to_string_lossy().to_string() + "/"),
        &dst.to_string_lossy(),
    ]);
    assert!(!out.status.success());
    assert_eq!(fs::read_to_string(&outside).unwrap(), "original");
    assert!(fs::symlink_metadata(dst.join("a.txt"))
        .unwrap()
        .file_type()
        .is_symlink());
    let _ = fs::remove_dir_all(&base);
}

fn contents_arg(src: &Path) -> String {
    src.to_string_lossy().to_string() + "/"
}

#[test]
fn exclude_patterns_prune_files_and_dirs() {
    let base = tree("exclude");
    let src = base.join("src");
    let dst = base.join("dst");
    write(&src.join("a.txt"), "a");
    write(&src.join("b.log"), "b");
    write(&src.join("sub/c.log"), "c");
    write(&src.join("sub/d.txt"), "d");
    write(&src.join("build/e.txt"), "e");
    let contents = contents_arg(&src);
    let out = run(&[
        "--exclude",
        "*.log",
        "--exclude=build/",
        &contents,
        &dst.to_string_lossy(),
    ]);
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(dst.join("a.txt").exists());
    assert!(dst.join("sub/d.txt").exists());
    assert!(!dst.join("b.log").exists());
    assert!(!dst.join("sub/c.log").exists());
    assert!(!dst.join("build").exists());
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn include_before_exclude_wins() {
    let base = tree("include");
    let src = base.join("src");
    let dst = base.join("dst");
    write(&src.join("keep.log"), "k");
    write(&src.join("other.log"), "o");
    let contents = contents_arg(&src);
    let out = run(&[
        "--include",
        "keep.log",
        "--exclude",
        "*.log",
        &contents,
        &dst.to_string_lossy(),
    ]);
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(dst.join("keep.log").exists());
    assert!(!dst.join("other.log").exists());
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn ignore_existing_keeps_destination_content() {
    let base = tree("ignore-existing");
    let src = base.join("src");
    let dst = base.join("dst");
    write(&src.join("a.txt"), "new");
    write(&dst.join("a.txt"), "old");
    let contents = contents_arg(&src);
    let out = run(&["--ignore-existing", &contents, &dst.to_string_lossy()]);
    assert!(out.status.success());
    assert_eq!(fs::read_to_string(dst.join("a.txt")).unwrap(), "old");
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn update_only_keeps_newer_destination() {
    let base = tree("update-only");
    let src = base.join("src");
    let dst = base.join("dst");
    write(&src.join("a.txt"), "new-content");
    write(&dst.join("a.txt"), "old-content");
    let contents = contents_arg(&src);
    let out = run(&["-u", &contents, &dst.to_string_lossy()]);
    assert!(out.status.success());
    assert_eq!(
        fs::read_to_string(dst.join("a.txt")).unwrap(),
        "old-content"
    );
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn size_only_skips_same_size_file() {
    let base = tree("size-only");
    let src = base.join("src");
    let dst = base.join("dst");
    write(&src.join("a.txt"), "aaaa");
    let contents = contents_arg(&src);
    let first = run(&["-a", &contents, &dst.to_string_lossy()]);
    assert!(first.status.success());
    write(&dst.join("a.txt"), "bbbb");
    let second = run(&["-a", "--size-only", &contents, &dst.to_string_lossy()]);
    assert!(second.status.success());
    assert!(
        stdout(&second).contains("1 updated"),
        "stdout: {}",
        stdout(&second)
    );
    assert_eq!(fs::read_to_string(dst.join("a.txt")).unwrap(), "bbbb");
    assert_eq!(
        fs::metadata(dst.join("a.txt")).unwrap().modified().unwrap(),
        fs::metadata(src.join("a.txt")).unwrap().modified().unwrap()
    );
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn existing_only_creates_nothing_new() {
    let base = tree("existing-only");
    let src = base.join("src");
    let dst = base.join("dst");
    write(&src.join("a.txt"), "data");
    fs::create_dir_all(&dst).unwrap();
    let contents = contents_arg(&src);
    let out = run(&["--existing-only", &contents, &dst.to_string_lossy()]);
    assert!(out.status.success());
    assert!(
        stdout(&out).contains("1 skipped"),
        "stdout: {}",
        stdout(&out)
    );
    assert!(!dst.join("a.txt").exists());
    let _ = fs::remove_dir_all(&base);
}

fn ssh_shim(base: &Path) -> PathBuf {
    let bin = base.join("bin");
    fs::create_dir_all(&bin).unwrap();
    let script = bin.join("ssh");
    fs::write(&script, "#!/bin/sh\nexec \"$SY_BIN\" __serve\n").unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
    bin
}

fn run_with_shim(shim: &Path, args: &[&str]) -> Output {
    shim_command(shim, args).output().unwrap()
}

fn shim_command(shim: &Path, args: &[&str]) -> Command {
    let path_env = format!(
        "{}:{}",
        shim.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let mut command = Command::new(env!("CARGO_BIN_EXE_sy"));
    command
        .args(args)
        .env("SY_BIN", env!("CARGO_BIN_EXE_sy"))
        .env("PATH", path_env)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    command
}

#[test]
fn ssh_exit_failure_after_transfer_is_not_success() {
    let base = tree("ssh-late-error");
    let shim = ssh_shim(&base);
    fs::write(
        shim.join("ssh"),
        "#!/bin/sh\n\"$SY_BIN\" __serve || exit 1\nexit 42\n",
    )
    .unwrap();
    let src = base.join("src");
    write(&src.join("file"), "payload");
    let from = contents_arg(&src);
    let remote = format!("host:{from}");
    for (name, source, prefix) in [
        ("pull", remote.clone(), ""),
        ("file", format!("{remote}file"), ""),
        ("push", from, "host:"),
    ] {
        let dst = base.join(name);
        fs::create_dir(&dst).unwrap();
        let out = run_with_shim(
            &shim,
            &["-a", &source, &format!("{prefix}{}/", dst.display())],
        );
        assert_eq!(fs::read_to_string(dst.join("file")).unwrap(), "payload");
        assert!(!out.status.success(), "{name} ignored ssh exit");
        let error = String::from_utf8_lossy(&out.stderr);
        assert!(
            error.contains("ssh") && error.contains("42"),
            "{name}: {error}"
        );
    }
    let out = run_with_shim(
        &shim,
        &[
            "-a",
            &format!("{remote}missing"),
            &base.join("missing").to_string_lossy(),
        ],
    );
    assert!(!out.status.success());
    let error = String::from_utf8_lossy(&out.stderr);
    assert!(error.contains("not found"), "{error}");
    fs::remove_dir_all(base).unwrap();
}

#[test]
fn syignore_file_filters_source_tree() {
    let base = tree("syignore");
    let src = base.join("src");
    let dst = base.join("dst");
    write(&src.join("keep.log"), "keep");
    write(&src.join("drop.log"), "drop");
    write(&src.join("a.txt"), "a");
    write(&src.join(".syignore"), "!keep.log\n*.log\n");
    let contents = contents_arg(&src);
    let out = run(&["-a", &contents, &dst.to_string_lossy()]);
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(fs::read_to_string(dst.join("keep.log")).unwrap(), "keep");
    assert!(!dst.join("drop.log").exists());
    assert_eq!(fs::read_to_string(dst.join("a.txt")).unwrap(), "a");
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn syignore_symlink_is_refused() {
    let base = tree("syignore-link");
    let src = base.join("src");
    let dst = base.join("dst");
    let outside = base.join("outside");
    write(&outside, "*\n");
    write(&src.join("a.txt"), "a");
    std::os::unix::fs::symlink(&outside, src.join(".syignore")).unwrap();
    let contents = contents_arg(&src);
    let out = run(&["-a", &contents, &dst.to_string_lossy()]);
    assert!(!out.status.success());
    assert!(!dst.exists());
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn exclude_from_participates_in_argv_order() {
    let base = tree("filter-file");
    let src = base.join("src");
    let dst = base.join("dst");
    let list = base.join("patterns.txt");
    write(&src.join("keep.tmp"), "keep");
    write(&src.join("drop.tmp"), "drop");
    write(&src.join("a.txt"), "a");
    write(&list, "# comment\n*.tmp\n");
    let contents = contents_arg(&src);
    let out = run(&[
        "-a",
        "--include",
        "keep.tmp",
        "--exclude-from",
        &list.to_string_lossy(),
        &contents,
        &dst.to_string_lossy(),
    ]);
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(dst.join("keep.tmp").exists());
    assert!(!dst.join("drop.tmp").exists());
    assert!(dst.join("a.txt").exists());
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn syignore_in_named_source_is_scoped_to_that_mount() {
    let base = tree("syignore-mount");
    let src1 = base.join("src1");
    let src2 = base.join("src2");
    let dst = base.join("dst");
    write(&src1.join("root.log"), "root");
    write(&src1.join("a.txt"), "a");
    write(&src2.join("drop.log"), "drop");
    write(&src2.join("b.txt"), "b");
    write(&src2.join(".syignore"), "*.log\n");
    let out = run(&[
        "-a",
        &format!("{}/", src1.display()),
        &src2.to_string_lossy(),
        &dst.to_string_lossy(),
    ]);
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(dst.join("root.log").exists());
    assert!(!dst.join("src2/drop.log").exists());
    assert!(dst.join("src2/b.txt").exists());
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn remote_pull_over_pipe() {
    let base = tree("pull");
    let shim = ssh_shim(&base);
    let remote_src = base.join("remote-src");
    let dst = base.join("dst");
    write(&remote_src.join("a.txt"), "pulled");
    write(&remote_src.join("sub/b.txt"), "nested");
    std::os::unix::fs::symlink("a.txt", remote_src.join("link")).unwrap();
    let operand = format!("fakehost:{}/", remote_src.display());
    let out = run_with_shim(&shim, &["-a", &operand, &dst.to_string_lossy()]);
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(fs::read_to_string(dst.join("a.txt")).unwrap(), "pulled");
    assert_eq!(fs::read_to_string(dst.join("sub/b.txt")).unwrap(), "nested");
    assert_eq!(fs::read_link(dst.join("link")).unwrap(), Path::new("a.txt"));
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn remote_sync_applies_syignore_in_both_directions() {
    let base = tree("remote-syignore");
    let shim = ssh_shim(&base);
    let remote_src = base.join("remote-src");
    let dst = base.join("dst");
    write(&remote_src.join("keep.log"), "keep");
    write(&remote_src.join("drop.log"), "drop");
    write(&remote_src.join(".syignore"), "drop.log\n");
    let operand = format!("fakehost:{}/", remote_src.display());
    let out = run_with_shim(&shim, &["-a", &operand, &dst.to_string_lossy()]);
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(dst.join("keep.log").exists());
    assert!(!dst.join("drop.log").exists());

    let local_src = base.join("local-src");
    let remote_dst = base.join("remote-dst");
    write(&local_src.join("keep.log"), "keep");
    write(&local_src.join("drop.log"), "drop");
    write(&local_src.join(".syignore"), "drop.log\n");
    let push_operand = format!("fakehost:{}", remote_dst.display());
    let contents = contents_arg(&local_src);
    let out = run_with_shim(&shim, &["-a", &contents, &push_operand]);
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(remote_dst.join("keep.log").exists());
    assert!(!remote_dst.join("drop.log").exists());
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn remote_push_over_pipe() {
    let base = tree("push");
    let shim = ssh_shim(&base);
    let src = base.join("src");
    let remote_dst = base.join("remote-dst");
    write(&src.join("a.txt"), "pushed");
    write(&src.join("sub/b.txt"), "nested");
    let operand = format!("fakehost:{}", remote_dst.display());
    let out = run_with_shim(&shim, &["-a", &contents_arg(&src), &operand]);
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        fs::read_to_string(remote_dst.join("a.txt")).unwrap(),
        "pushed"
    );
    assert_eq!(
        fs::read_to_string(remote_dst.join("sub/b.txt")).unwrap(),
        "nested"
    );
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn remote_roots_preserve_directory_metadata() {
    let base = tree("remote-root-meta");
    let shim = ssh_shim(&base);
    let when = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_500_000_000);
    let remote_src = base.join("remote-src");
    write(&remote_src.join("a.txt"), "a");
    fs::set_permissions(&remote_src, fs::Permissions::from_mode(0o700)).unwrap();
    set_mtime(&remote_src, when);
    let dst = base.join("dst");
    let operand = format!("fakehost:{}/", remote_src.display());
    let out = run_with_shim(&shim, &["-a", &operand, &dst.to_string_lossy()]);
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        fs::metadata(&dst).unwrap().permissions().mode() & 0o777,
        0o700
    );
    assert_eq!(fs::metadata(&dst).unwrap().modified().unwrap(), when);

    let local_src = base.join("local-src");
    write(&local_src.join("b.txt"), "b");
    fs::set_permissions(&local_src, fs::Permissions::from_mode(0o700)).unwrap();
    set_mtime(&local_src, when);
    let remote_dst = base.join("remote-dst");
    let push_operand = format!("fakehost:{}", remote_dst.display());
    let contents = contents_arg(&local_src);
    let out = run_with_shim(&shim, &["-a", &contents, &push_operand]);
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        fs::metadata(&remote_dst).unwrap().permissions().mode() & 0o777,
        0o700
    );
    assert_eq!(fs::metadata(&remote_dst).unwrap().modified().unwrap(), when);
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn remote_named_directory_pull_and_push_keep_basename() {
    let base = tree("remote-named-dir");
    let shim = ssh_shim(&base);
    let remote_src = base.join("remote-src");
    write(&remote_src.join("sub/a.txt"), "a");
    write(&remote_src.join("drop.log"), "drop");
    write(&remote_src.join(".syignore"), "*.log\n");
    fs::set_permissions(&remote_src, fs::Permissions::from_mode(0o700)).unwrap();
    let dst = base.join("dst");
    fs::create_dir_all(&dst).unwrap();
    let operand = format!("fakehost:{}", remote_src.display());
    let out = run_with_shim(&shim, &["-a", &operand, &dst.to_string_lossy()]);
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        fs::read_to_string(dst.join("remote-src/sub/a.txt")).unwrap(),
        "a"
    );
    assert!(!dst.join("remote-src/drop.log").exists());
    assert_eq!(
        fs::metadata(dst.join("remote-src"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o700
    );

    let new_dest = base.join("new-dest");
    let out = run_with_shim(&shim, &["-a", &operand, &new_dest.to_string_lossy()]);
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        fs::read_to_string(new_dest.join("remote-src/sub/a.txt")).unwrap(),
        "a"
    );

    let local_src = base.join("local-src");
    write(&local_src.join("sub/b.txt"), "b");
    write(&local_src.join("drop.log"), "drop");
    write(&local_src.join(".syignore"), "*.log\n");
    fs::set_permissions(&local_src, fs::Permissions::from_mode(0o700)).unwrap();
    let remote_dst = base.join("remote-dst");
    let push_operand = format!("fakehost:{}", remote_dst.display());
    let out = run_with_shim(&shim, &["-a", &local_src.to_string_lossy(), &push_operand]);
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        fs::read_to_string(remote_dst.join("local-src/sub/b.txt")).unwrap(),
        "b"
    );
    assert!(!remote_dst.join("local-src/drop.log").exists());
    assert_eq!(
        fs::metadata(remote_dst.join("local-src"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o700
    );
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn remote_dry_run_and_max_delete_leave_destination_untouched() {
    let base = tree("remote-safe");
    let shim = ssh_shim(&base);
    let remote_src = base.join("remote-src");
    write(&remote_src.join("a.txt"), "new");
    let dst = base.join("dst");
    let operand = format!("fakehost:{}/", remote_src.display());
    let out = run_with_shim(&shim, &["-a", "-n", &operand, &dst.to_string_lossy()]);
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(stdout(&out).contains("1 created"));
    assert!(!dst.exists());

    write(&dst.join("a.txt"), "old");
    write(&dst.join("extra.txt"), "x");
    let out = run_with_shim(
        &shim,
        &[
            "-a",
            "--delete",
            "--max-delete=0",
            &operand,
            &dst.to_string_lossy(),
        ],
    );
    assert!(!out.status.success());
    assert_eq!(fs::read_to_string(dst.join("a.txt")).unwrap(), "old");
    assert!(dst.join("extra.txt").exists());

    let local_src = base.join("local-src");
    write(&local_src.join("b.txt"), "b");
    let remote_dst = base.join("remote-out");
    let push_operand = format!("fakehost:{}", remote_dst.display());
    let contents = contents_arg(&local_src);
    let out = run_with_shim(&shim, &["-a", "-n", &contents, &push_operand]);
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(!remote_dst.exists());

    let new_dir = base.join("remote-file-dir");
    let push_file = format!("fakehost:{}/", new_dir.display());
    let out = run_with_shim(
        &shim,
        &[&local_src.join("b.txt").to_string_lossy(), &push_file],
    );
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(fs::read_to_string(new_dir.join("b.txt")).unwrap(), "b");
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn remote_archive_metadata_hardlinks_and_backups() {
    let base = tree("remote-archive");
    let shim = ssh_shim(&base);
    let remote_src = base.join("remote-src");
    write(&remote_src.join("a.txt"), "shared");
    fs::hard_link(remote_src.join("a.txt"), remote_src.join("b.txt")).unwrap();
    xattr::set(remote_src.join("a.txt"), "user.sytest", b"remote").unwrap();
    std::os::unix::fs::symlink("a.txt", remote_src.join("link")).unwrap();
    let dst = base.join("dst");
    let operand = format!("fakehost:{}/", remote_src.display());
    let out = run_with_shim(&shim, &["-a", "-H", "-X", &operand, &dst.to_string_lossy()]);
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    use std::os::unix::fs::MetadataExt;
    assert_eq!(
        fs::metadata(dst.join("a.txt")).unwrap().ino(),
        fs::metadata(dst.join("b.txt")).unwrap().ino()
    );
    assert_eq!(
        xattr::get(dst.join("a.txt"), "user.sytest").unwrap(),
        Some(b"remote".to_vec())
    );
    assert_eq!(fs::read_link(dst.join("link")).unwrap(), Path::new("a.txt"));

    write(&dst.join("extra.txt"), "gone");
    let out = run_with_shim(
        &shim,
        &[
            "-a",
            "-H",
            "-X",
            "--delete",
            "-b",
            "--backup-dir=backup",
            &operand,
            &dst.to_string_lossy(),
        ],
    );
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(!dst.join("extra.txt").exists());
    assert_eq!(
        fs::read_to_string(dst.join("backup/extra.txt")).unwrap(),
        "gone"
    );

    // Push the same tree shape into a remote destination.
    let local_src = base.join("local-src");
    write(&local_src.join("a.txt"), "pushed");
    fs::hard_link(local_src.join("a.txt"), local_src.join("b.txt")).unwrap();
    xattr::set(local_src.join("a.txt"), "user.sytest", b"pushed").unwrap();
    let remote_dst = base.join("remote-dst");
    let push_operand = format!("fakehost:{}", remote_dst.display());
    let contents = contents_arg(&local_src);
    let out = run_with_shim(&shim, &["-a", "-H", "-X", &contents, &push_operand]);
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        fs::metadata(remote_dst.join("a.txt")).unwrap().ino(),
        fs::metadata(remote_dst.join("b.txt")).unwrap().ino()
    );
    assert_eq!(
        xattr::get(remote_dst.join("a.txt"), "user.sytest").unwrap(),
        Some(b"pushed".to_vec())
    );
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn both_operands_remote_rejected() {
    let out = run(&["a:/x/", "b:/y"]);
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stderr).contains("both operands are remote"));
}

#[test]
fn delete_mirrors_destination_only_entries() {
    let base = tree("delete");
    let src = base.join("src");
    let dst = base.join("dst");
    write(&src.join("keep.txt"), "new");
    write(&dst.join("keep.txt"), "old");
    write(&dst.join("extra.txt"), "x");
    write(&dst.join("extra-dir/inner.txt"), "y");
    let contents = contents_arg(&src);
    let out = run(&["--delete", &contents, &dst.to_string_lossy()]);
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(fs::read_to_string(dst.join("keep.txt")).unwrap(), "new");
    assert!(!dst.join("extra.txt").exists());
    assert!(!dst.join("extra-dir").exists());
    assert!(
        stdout(&out).contains("3 deleted"),
        "stdout: {}",
        stdout(&out)
    );
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn delete_dry_run_counts_without_removing() {
    let base = tree("delete-dry");
    let src = base.join("src");
    let dst = base.join("dst");
    write(&src.join("a.txt"), "a");
    write(&dst.join("extra.txt"), "x");
    let contents = contents_arg(&src);
    let out = run(&["-n", "--delete", &contents, &dst.to_string_lossy()]);
    assert!(out.status.success());
    assert!(
        stdout(&out).contains("1 deleted"),
        "stdout: {}",
        stdout(&out)
    );
    assert!(dst.join("extra.txt").exists());
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn delete_protects_excluded_entries_unless_delete_excluded() {
    let base = tree("delete-excl");
    let src = base.join("src");
    let dst = base.join("dst");
    write(&src.join("a.txt"), "a");
    write(&dst.join("keep.log"), "log");
    let contents = contents_arg(&src);
    let out = run(&[
        "--delete",
        "--exclude",
        "*.log",
        &contents,
        &dst.to_string_lossy(),
    ]);
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(dst.join("keep.log").exists());
    let out = run(&[
        "--delete",
        "--delete-excluded",
        "--exclude",
        "*.log",
        &contents,
        &dst.to_string_lossy(),
    ]);
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(!dst.join("keep.log").exists());
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn late_failure_restores_temporary_directory_access_in_postorder() {
    let base = tree("restore-working-modes");
    let shim = ssh_shim(&base);
    let src = base.join("src");
    write(&src.join("outer/a/new"), "published");
    write(&src.join("outer/z/file"), "conflict");
    for direction in ["local", "push", "pull"] {
        let dst = base.join(direction);
        write(&dst.join("outer/a/extra"), "not deleted");
        fs::create_dir_all(dst.join("outer/z/file")).unwrap();
        // a awaits deletion, z fails while active, and outer must remain
        // accessible until both children have been restored.
        let modes = [("outer/a", 0o555), ("outer/z", 0o500), ("outer", 0)];
        for (name, mode) in modes {
            fs::set_permissions(dst.join(name), fs::Permissions::from_mode(mode)).unwrap();
        }
        let from = format!(
            "{}{}",
            if direction == "pull" { "peer:" } else { "" },
            contents_arg(&src)
        );
        let to = format!(
            "{}{}",
            if direction == "push" { "peer:" } else { "" },
            dst.display()
        );
        let out = run_with_shim(&shim, &["-a", "--delete", &from, &to]);
        assert!(!out.status.success(), "{out:?}");
        for (name, expected) in modes.into_iter().rev() {
            let path = dst.join(name);
            let actual = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
            assert_eq!(actual, expected, "{direction}: {name}");
        }
        assert!(dst.join("outer/a/new").exists());
        assert!(dst.join("outer/a/extra").exists());
    }
    fs::remove_dir_all(base).unwrap();
}

#[test]
fn mirror_waits_for_late_siblings_and_restores_directory_times() {
    let base = tree("late-delete");
    let src = base.join("src");
    let dst = base.join("dst");
    write(&src.join("a/selected"), "publish");
    write(&dst.join("a/extra"), "keep on error");
    write(&src.join("z"), "conflict");
    fs::create_dir(dst.join("z")).unwrap();
    let from = contents_arg(&src);
    let sync = || run(&["-a", "--delete", &from, dst.to_str().unwrap()]);
    let out = sync();
    assert!(!out.status.success());
    assert!(dst.join("a/selected").exists());
    assert!(dst.join("a/extra").exists());
    fs::remove_dir(dst.join("z")).unwrap();
    let out = sync();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(!dst.join("a/extra").exists());
    assert_eq!(
        fs::metadata(dst.join("a")).unwrap().modified().unwrap(),
        fs::metadata(src.join("a")).unwrap().modified().unwrap()
    );
    fs::remove_dir_all(base).unwrap();
}

#[test]
fn suffix_backup_keeps_its_parent_with_an_exact_limit() {
    let base = tree("delete-suffix-parent");
    let src = base.join("src");
    let dst = base.join("dst");
    fs::create_dir(&src).unwrap();
    write(&dst.join("old/file"), "saved");
    let out = run(&[
        "-b",
        "--delete",
        "--max-delete=1",
        &contents_arg(&src),
        &dst.to_string_lossy(),
    ]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(fs::read_to_string(dst.join("old/file~")).unwrap(), "saved");
    assert!(!dst.join("old/file").exists());
    fs::remove_dir_all(base).unwrap();
}

#[test]
fn protected_grandchild_retains_ancestors_but_not_siblings() {
    let base = tree("delete-protected-deep");
    let src = base.join("src");
    let dst = base.join("dst");
    fs::create_dir(&src).unwrap();
    write(&dst.join("outer/inner/keep"), "protected");
    write(&dst.join("outer/inner/drop"), "delete");
    write(&dst.join("outer/last"), "delete");
    for dry in [true, false] {
        let out = run(&[
            if dry { "-n" } else { "-a" },
            "--delete",
            "--max-delete=2",
            "--exclude=keep",
            &contents_arg(&src),
            &dst.to_string_lossy(),
        ]);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(stdout(&out).contains("2 deleted"), "{}", stdout(&out));
        assert_eq!(
            fs::read_to_string(dst.join("outer/inner/keep")).unwrap(),
            "protected"
        );
        assert_eq!(dst.join("outer/inner/drop").exists(), dry);
        assert_eq!(dst.join("outer/last").exists(), dry);
    }
    fs::remove_dir_all(base).unwrap();
}

#[test]
fn max_delete_exact_boundary_nested() {
    let base = tree("max-delete-boundary");
    let src = base.join("src");
    let dst = base.join("dst");
    write(&src.join("keep.txt"), "keep");
    write(&dst.join("keep.txt"), "keep");
    write(&dst.join("sub/a.txt"), "a");
    write(&dst.join("sub/b.txt"), "b");
    write(&dst.join("sub/deep/c.txt"), "c");
    write(&dst.join("top.txt"), "t");
    // Deletable: top.txt, sub/a.txt, sub/b.txt, sub/deep/c.txt,
    // sub/deep/, sub/ = 6 entries. The precheck listings are
    // reused by the sync walk when a limit is set.
    let args = |max: &str| {
        [
            "-a".to_string(),
            "--delete".to_string(),
            format!("--max-delete={max}"),
            src.to_string_lossy().to_string() + "/",
            dst.to_string_lossy().to_string(),
        ]
    };
    let six = args("6");
    let six_refs: Vec<&str> = six.iter().map(String::as_str).collect();
    let out = run(&six_refs);
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(fs::read_to_string(dst.join("keep.txt")).unwrap(), "keep");
    assert!(!dst.join("sub").exists());
    assert!(!dst.join("top.txt").exists());

    write(&src.join("keep.txt"), "changed");
    write(&dst.join("sub/x.txt"), "x");
    write(&dst.join("top.txt"), "t");
    // Deletable now: sub/x.txt, sub/, top.txt = 3 > 2: refuse
    // before any writes.
    let two = args("2");
    let two_refs: Vec<&str> = two.iter().map(String::as_str).collect();
    let out = run(&two_refs);
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("maximum number of deletions exceeded"),
        "stderr: {stderr}"
    );
    assert_eq!(fs::read_to_string(dst.join("keep.txt")).unwrap(), "keep");
    assert_eq!(fs::read_to_string(dst.join("top.txt")).unwrap(), "t");
}

#[test]
fn max_delete_exceeded_writes_nothing() {
    let base = tree("max-delete");
    let src = base.join("src");
    let dst = base.join("dst");
    write(&src.join("a.txt"), "new");
    write(&dst.join("a.txt"), "old");
    write(&dst.join("extra1.txt"), "1");
    write(&dst.join("extra2.txt"), "2");
    let contents = contents_arg(&src);
    let out = run(&[
        "--delete",
        "--max-delete=1",
        &contents,
        &dst.to_string_lossy(),
    ]);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("maximum number of deletions"));
    assert_eq!(fs::read_to_string(dst.join("a.txt")).unwrap(), "old");
    assert!(dst.join("extra1.txt").exists());
    assert!(dst.join("extra2.txt").exists());
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn hardlinks_preserved_with_flag() {
    let base = tree("hardlinks");
    let src = base.join("src");
    let dst = base.join("dst");
    write(&src.join("a.txt"), "shared");
    fs::hard_link(src.join("a.txt"), src.join("b.txt")).unwrap();
    let contents = contents_arg(&src);
    let out = run(&["-H", &contents, &dst.to_string_lossy()]);
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    use std::os::unix::fs::MetadataExt;
    let ino_a = fs::metadata(dst.join("a.txt")).unwrap().ino();
    let ino_b = fs::metadata(dst.join("b.txt")).unwrap().ino();
    assert_eq!(ino_a, ino_b);
    assert_eq!(fs::read_to_string(dst.join("b.txt")).unwrap(), "shared");

    // Without -H the files are copied independently.
    let dst2 = base.join("dst2");
    let out = run(&[&contents, &dst2.to_string_lossy()]);
    assert!(out.status.success());
    let ino_a2 = fs::metadata(dst2.join("a.txt")).unwrap().ino();
    let ino_b2 = fs::metadata(dst2.join("b.txt")).unwrap().ino();
    assert_ne!(ino_a2, ino_b2);
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn xattrs_preserved_with_flag() {
    let base = tree("xattrs");
    let src = base.join("src");
    let dst = base.join("dst");
    write(&src.join("a.txt"), "data");
    xattr::set(src.join("a.txt"), "user.sytest", b"payload").unwrap();
    let contents = contents_arg(&src);
    let out = run(&["-X", &contents, &dst.to_string_lossy()]);
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        xattr::get(dst.join("a.txt"), "user.sytest")
            .unwrap()
            .as_deref(),
        Some(b"payload".as_slice())
    );

    // Without -X no attributes are copied.
    let dst2 = base.join("dst2");
    let out = run(&[&contents, &dst2.to_string_lossy()]);
    assert!(out.status.success());
    assert_eq!(xattr::get(dst2.join("a.txt"), "user.sytest").unwrap(), None);
    let _ = fs::remove_dir_all(&base);
}

fn large_bytes(seed: u8, len: usize) -> Vec<u8> {
    (0..len)
        .map(|i| ((i * 31 + seed as usize) % 256) as u8)
        .collect()
}

#[test]
fn delta_update_large_file() {
    let base = tree("delta");
    let src = base.join("src");
    let dst = base.join("dst");
    let original = large_bytes(7, 2 * 1024 * 1024);
    write(&src.join("big.bin"), "");
    fs::write(src.join("big.bin"), &original).unwrap();
    let contents = contents_arg(&src);
    let first = run(&["-a", &contents, &dst.to_string_lossy()]);
    assert!(
        first.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&first.stderr)
    );
    assert_eq!(fs::read(dst.join("big.bin")).unwrap(), original);

    // Same-size edits in the middle exercise the delta matcher.
    let mut edited = original.clone();
    for byte in &mut edited[800_000..900_000] {
        *byte ^= 0xA5;
    }
    fs::write(src.join("big.bin"), &edited).unwrap();
    let second = run(&["-a", &contents, &dst.to_string_lossy()]);
    assert!(
        second.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&second.stderr)
    );
    assert_eq!(fs::read(dst.join("big.bin")).unwrap(), edited);

    // Growth beyond the old size also round-trips.
    let mut grown = edited.clone();
    grown.extend(large_bytes(99, 100_000));
    fs::write(src.join("big.bin"), &grown).unwrap();
    let third = run(&["-a", &contents, &dst.to_string_lossy()]);
    assert!(
        third.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&third.stderr)
    );
    assert_eq!(fs::read(dst.join("big.bin")).unwrap(), grown);
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn push_batch_reports_publication_failure_with_data_in_flight() {
    let base = tree("batch-backup-error");
    let shim = ssh_shim(&base);
    let src = base.join("src");
    let dst = base.join("dst");
    write(&src.join("a"), "new content");
    fs::write(src.join("b"), vec![5; 900_000]).unwrap();
    write(&dst.join("a"), "old");
    fs::create_dir(dst.join("a~")).unwrap();
    let out = run_with_shim(
        &shim,
        &[
            "-a",
            "-b",
            "--remove-source-files",
            &contents_arg(&src),
            &format!("fake:{}", dst.display()),
        ],
    );
    assert!(!out.status.success());
    let error = String::from_utf8_lossy(&out.stderr);
    assert!(
        error.contains("cannot move destination entry to backup"),
        "{error}"
    );
    assert_eq!(fs::read(dst.join("a")).unwrap(), b"old");
    assert!(!dst.join("b").exists());
    assert!(!tree_has_stage_files(&dst));
    assert!(src.join("a").exists() && src.join("b").exists());
    fs::remove_dir_all(base).unwrap();
}

#[test]
fn deep_walk_reopens_evicted_parents_under_low_fd_limit() {
    let base = tree("limited-fds");
    let src = base.join("src");
    let dst = base.join("dst");
    let mut dir = src.clone();
    for _ in 0..80 {
        // Sorted after the child directory, so the copy needs the parent
        // again after unwinding beyond the descriptor cache.
        write(&dir.join("z"), "content");
        dir.push("d");
    }
    for _ in 0..2 {
        let out = Command::new("/bin/sh")
            .args([
                "-c",
                r#"ulimit -n 32 && exec "$@""#,
                "limited-fds",
                env!("CARGO_BIN_EXE_sy"),
                "-a",
            ])
            .arg(format!("{}/", src.display()))
            .arg(&dst)
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
    }
    for depth in 0..80 {
        assert_eq!(
            fs::read(dst.join("d/".repeat(depth)).join("z")).unwrap(),
            b"content"
        );
    }
    fs::remove_dir_all(base).unwrap();
}

#[test]
fn remote_directory_pages_resume_after_files_and_deep_subtrees() {
    let base = tree("remote-directory-pages");
    let shim = ssh_shim(&base);
    let src = base.join("src");
    let deep = PathBuf::from("a/").join("d/".repeat(70));
    write(&src.join("a/0"), "before descent");
    write(&src.join(&deep).join("leaf"), "deep");
    for i in 0..70 {
        write(&src.join(format!("s{i:02}/file")), &i.to_string());
    }
    for push in [false, true] {
        let dst = base.join(if push { "push" } else { "pull" });
        let from = contents_arg(&src);
        let to = dst.to_string_lossy().into_owned();
        let (from, to) = if push {
            (from, format!("fake:{to}"))
        } else {
            (format!("fake:{from}"), to)
        };
        for extra in [None, Some("--exclude=a/")] {
            let mut args = vec!["-a"];
            args.extend(extra);
            args.extend([from.as_str(), to.as_str()]);
            let result = run_with_shim(&shim, &args);
            assert!(
                result.status.success(),
                "{}",
                String::from_utf8_lossy(&result.stderr)
            );
            if extra.is_none() {
                assert_eq!(fs::read(dst.join("a/0")).unwrap(), b"before descent");
                assert_eq!(fs::read(dst.join(&deep).join("leaf")).unwrap(), b"deep");
                fs::remove_dir_all(dst.join("a")).unwrap();
            } else {
                assert!(!dst.join("a").exists());
            }
            for i in 0..70 {
                assert_eq!(
                    fs::read_to_string(dst.join(format!("s{i:02}/file"))).unwrap(),
                    i.to_string()
                );
            }
        }
    }
    fs::remove_dir_all(base).unwrap();
}

#[test]
fn fresh_sibling_batches_stop_at_existing_files_links_and_byte_limits() {
    use std::os::unix::fs::MetadataExt;

    let base = tree("fresh-siblings");
    let shim = ssh_shim(&base);
    let src = base.join("src");
    for name in ["a", "b", "c", "d", "e", "f", "g"] {
        write(&src.join(name).join("file"), name);
    }
    for name in ["a", "b", "c"] {
        fs::write(
            src.join(name).join("file"),
            vec![name.as_bytes()[0]; 512 * 1024],
        )
        .unwrap();
    }
    fs::hard_link(src.join("e/file"), src.join("f/alias")).unwrap();
    std::os::unix::fs::symlink("../f/file", src.join("g/link")).unwrap();

    for push in [false, true] {
        let dst = base.join(if push { "push" } else { "pull" });
        write(&dst.join("d/file"), "keep");
        let from = contents_arg(&src);
        let to = dst.to_string_lossy().into_owned();
        let (from, to) = if push {
            (from, format!("fake:{to}"))
        } else {
            (format!("fake:{from}"), to)
        };
        let out = run_with_shim(&shim, &["-a", "-H", "-z", "--ignore-existing", &from, &to]);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        for name in ["a", "b", "c", "e", "f", "g"] {
            let path = Path::new(name).join("file");
            assert_eq!(
                fs::read(dst.join(&path)).unwrap(),
                fs::read(src.join(path)).unwrap()
            );
        }
        assert_eq!(fs::read(dst.join("d/file")).unwrap(), b"keep");
        assert_eq!(
            fs::metadata(dst.join("e/file")).unwrap().ino(),
            fs::metadata(dst.join("f/alias")).unwrap().ino()
        );
        assert_eq!(
            fs::read_link(dst.join("g/link")).unwrap(),
            Path::new("../f/file")
        );
    }
    fs::remove_dir_all(base).unwrap();
}

#[test]
fn sparse_sibling_updates_cross_directory_pages_in_both_directions() {
    let base = tree("sparse-siblings");
    let shim = ssh_shim(&base);
    let src = base.join("src");
    for i in 0..1026 {
        let dir = src.join(format!("d{i:04}"));
        write(&dir.join("a"), "same");
        write(&dir.join("b"), "new");
    }
    for push in [false, true] {
        let dst = base.join(if push { "push" } else { "pull" });
        for i in 0..1026 {
            let dir = dst.join(format!("d{i:04}"));
            write(&dir.join("a"), "keep");
            write(&dir.join("aa"), "extra");
            write(&dir.join("b"), if i % 3 == 0 { "old!" } else { "new" });
        }
        let from = contents_arg(&src);
        let to = dst.to_string_lossy().into_owned();
        let (from, to) = if push {
            (from, format!("fake:{to}"))
        } else {
            (format!("fake:{from}"), to)
        };
        let out = run_with_shim(&shim, &["--size-only", "--delete", &from, &to]);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let summary = String::from_utf8_lossy(&out.stdout);
        assert!(
            summary.contains("342 updated, 1710 skipped, 1026 deleted"),
            "{summary}"
        );
        assert!(summary.contains(", 1026 bytes,"), "{summary}");
        for i in 0..1026 {
            let dir = dst.join(format!("d{i:04}"));
            assert_eq!(fs::read(dir.join("a")).unwrap(), b"keep");
            assert_eq!(fs::read(dir.join("b")).unwrap(), b"new");
            assert!(!dir.join("aa").exists());
        }
    }
    fs::remove_dir_all(base).unwrap();
}

#[test]
fn remote_batches_cross_limits_and_respect_selection() {
    let base = tree("remote-batches");
    let shim = ssh_shim(&base);
    let src = base.join("src");
    fs::create_dir(&src).unwrap();
    for i in 0..135 {
        let size = match i {
            0..=2 => 512 * 1024,
            3..=70 => 0,
            _ => i,
        };
        fs::write(src.join(format!("f{i:03}")), vec![i as u8; size]).unwrap();
    }
    for push in [false, true] {
        let dst = base.join(if push { "push" } else { "pull" });
        write(&dst.join("f072"), "keep");
        write(&dst.join("f072-extra"), "prune");
        let from = contents_arg(&src);
        let to = dst.to_string_lossy().into_owned();
        let (from, to) = if push {
            (from, format!("fake:{to}"))
        } else {
            (format!("fake:{from}"), to)
        };
        let result = run_with_shim(
            &shim,
            &[
                "-a",
                "-z",
                "--ignore-existing",
                "--exclude=f074",
                "--delete",
                &from,
                &to,
            ],
        );
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        assert!(!dst.join("f072-extra").exists());
        for i in 0..135 {
            let name = format!("f{i:03}");
            match i {
                72 => assert_eq!(fs::read(dst.join(&name)).unwrap(), b"keep"),
                74 => assert!(!dst.join(&name).exists()),
                _ => assert_eq!(
                    fs::read(src.join(&name)).unwrap(),
                    fs::read(dst.join(&name)).unwrap()
                ),
            }
        }
    }
    fs::remove_dir_all(base).unwrap();
}

#[test]
fn zero_chunks_preserve_offsets_and_trailing_size() {
    let base = tree("zero-chunks");
    let shim = ssh_shim(&base);
    let src = base.join("src");
    fs::create_dir(&src).unwrap();
    let mut data = vec![0; 2 << 20];
    data[65536] = 1;
    data[9 * 65536 - 1] = 2;
    fs::write(src.join("mixed"), &data).unwrap();
    fs::write(src.join("zeros"), vec![0; 65536]).unwrap();
    for mode in ["local", "push", "pull"] {
        let dst = base.join(mode);
        let source = format!(
            "{}{}/",
            if mode == "pull" { "peer:" } else { "" },
            src.display()
        );
        let target = format!(
            "{}{}",
            if mode == "push" { "peer:" } else { "" },
            dst.display()
        );
        for flags in ["-a", "-az", "-a"] {
            if dst.exists() {
                // First replace an unrelated basis via a compressed whole
                // transfer, then reconstruct against a partially matching one.
                let mut basis = if flags == "-az" {
                    vec![9; data.len()]
                } else {
                    data.clone()
                };
                basis[0] = 7;
                fs::write(dst.join("mixed"), basis).unwrap();
            }
            let mut args = vec![flags, "--ignore-times"];
            if flags == "-az" {
                args.push("--no-delta");
            }
            args.extend([source.as_str(), target.as_str()]);
            let out = run_with_shim(&shim, &args);
            assert!(out.status.success(), "{mode}: {out:?}");
            assert!(fs::read(dst.join("mixed")).unwrap() == data);
            assert!(fs::read(dst.join("zeros")).unwrap() == vec![0; 65536]);
        }
    }
    fs::remove_dir_all(base).unwrap();
}

#[test]
fn remote_delta_pull_and_push() {
    let base = tree("remote-delta");
    let shim = ssh_shim(&base);
    let remote_src = base.join("remote-src");
    let dst = base.join("dst");
    let original = large_bytes(3, 2 * 1024 * 1024);
    write(&remote_src.join("big.bin"), "");
    fs::write(remote_src.join("big.bin"), &original).unwrap();
    let pull_operand = format!("fakehost:{}/", remote_src.display());
    let first = run_with_shim(&shim, &["-a", &pull_operand, &dst.to_string_lossy()]);
    assert!(
        first.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&first.stderr)
    );
    assert_eq!(fs::read(dst.join("big.bin")).unwrap(), original);

    let mut edited = original.clone();
    for byte in &mut edited[500_000..650_000] {
        *byte ^= 0x3C;
    }
    fs::write(remote_src.join("big.bin"), &edited).unwrap();
    let second = run_with_shim(&shim, &["-a", &pull_operand, &dst.to_string_lossy()]);
    assert!(
        second.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&second.stderr)
    );
    assert_eq!(fs::read(dst.join("big.bin")).unwrap(), edited);

    // PUSH direction: local source edits flow delta-style to the agent dest.
    let local_src = base.join("local-src");
    let remote_dst = base.join("remote-dst");
    write(&local_src.join("big.bin"), "");
    fs::write(local_src.join("big.bin"), &original).unwrap();
    let push_operand = format!("fakehost:{}", remote_dst.display());
    let contents = contents_arg(&local_src);
    let first = run_with_shim(&shim, &["-a", &contents, &push_operand]);
    assert!(
        first.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&first.stderr)
    );
    fs::write(local_src.join("big.bin"), &edited).unwrap();
    let second = run_with_shim(&shim, &["-a", &contents, &push_operand]);
    assert!(
        second.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&second.stderr)
    );
    assert_eq!(fs::read(remote_dst.join("big.bin")).unwrap(), edited);
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn remote_compression_round_trip() {
    let base = tree("compress");
    let shim = ssh_shim(&base);
    // Highly compressible payload, below the delta threshold.
    let payload = vec![0u8; 512 * 1024];
    let remote_src = base.join("remote-src");
    let dst = base.join("dst");
    write(&remote_src.join("zeros.bin"), "");
    fs::write(remote_src.join("zeros.bin"), &payload).unwrap();
    let pull_operand = format!("fakehost:{}/", remote_src.display());
    let out = run_with_shim(&shim, &["-z", &pull_operand, &dst.to_string_lossy()]);
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(fs::read(dst.join("zeros.bin")).unwrap(), payload);

    let local_src = base.join("local-src");
    let remote_dst = base.join("remote-dst");
    write(&local_src.join("zeros.bin"), "");
    fs::write(local_src.join("zeros.bin"), &payload).unwrap();
    let push_operand = format!("fakehost:{}", remote_dst.display());
    let contents = contents_arg(&local_src);
    let out = run_with_shim(&shim, &["-z", &contents, &push_operand]);
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(fs::read(remote_dst.join("zeros.bin")).unwrap(), payload);
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn max_delete_zero_refuses_without_writes() {
    let base = tree("max-delete-zero");
    let src = base.join("src");
    let dst = base.join("dst");
    write(&src.join("a.txt"), "new");
    write(&dst.join("a.txt"), "old");
    write(&dst.join("extra.txt"), "x");
    let contents = contents_arg(&src);
    let out = run(&[
        "--delete",
        "--max-delete=0",
        &contents,
        &dst.to_string_lossy(),
    ]);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("maximum number of deletions"));
    assert_eq!(fs::read_to_string(dst.join("a.txt")).unwrap(), "old");
    assert!(dst.join("extra.txt").exists());
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn delete_excluded_removes_excluded_source_names() {
    let base = tree("delete-excl-source");
    let src = base.join("src");
    let dst = base.join("dst");
    write(&src.join("a.txt"), "a");
    write(&src.join("keep.log"), "source log");
    write(&src.join("skipdir/inner.txt"), "inner");
    write(&dst.join("keep.log"), "old log");
    write(&dst.join("skipdir/old.txt"), "old dir file");
    let contents = contents_arg(&src);
    let out = run(&[
        "--delete",
        "--exclude",
        "*.log",
        "--exclude",
        "skipdir/",
        &contents,
        &dst.to_string_lossy(),
    ]);
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(dst.join("keep.log").exists());
    assert!(dst.join("skipdir/old.txt").exists());

    let out = run(&[
        "--delete",
        "--delete-excluded",
        "--exclude",
        "*.log",
        "--exclude",
        "skipdir/",
        &contents,
        &dst.to_string_lossy(),
    ]);
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(!dst.join("keep.log").exists());
    assert!(!dst.join("skipdir").exists());
    assert_eq!(fs::read_to_string(dst.join("a.txt")).unwrap(), "a");
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn delete_excluded_honors_max_delete() {
    let base = tree("delete-excl-max");
    let src = base.join("src");
    let dst = base.join("dst");
    write(&src.join("a.txt"), "a");
    write(&src.join("ignored.log"), "source");
    write(&dst.join("ignored.log"), "old");
    write(&dst.join("a.txt"), "old-a");
    let contents = contents_arg(&src);
    let out = run(&[
        "--delete",
        "--delete-excluded",
        "--exclude",
        "*.log",
        "--max-delete=0",
        &contents,
        &dst.to_string_lossy(),
    ]);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("maximum number of deletions"));
    assert_eq!(fs::read_to_string(dst.join("a.txt")).unwrap(), "old-a");
    assert_eq!(fs::read_to_string(dst.join("ignored.log")).unwrap(), "old");
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn backups_cover_symlinks_directories_and_hardlinks() {
    let base = tree("backup-kinds");
    let src = base.join("src");
    let dst = base.join("dst");
    write(&src.join("a.txt"), "shared-new");
    fs::hard_link(src.join("a.txt"), src.join("b.txt")).unwrap();
    std::os::unix::fs::symlink("new-target", src.join("link")).unwrap();
    write(&dst.join("a.txt"), "old-a");
    write(&dst.join("b.txt"), "old-b");
    let target = base.join("outside.txt");
    write(&target, "outside");
    std::os::unix::fs::symlink("old-target", dst.join("link")).unwrap();
    write(&dst.join("gone/file.txt"), "gone");
    let contents = contents_arg(&src);
    let out = run(&[
        "-a",
        "-H",
        "-b",
        "--backup-dir=backup",
        "--delete",
        &contents,
        &dst.to_string_lossy(),
    ]);
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(fs::read_to_string(dst.join("a.txt")).unwrap(), "shared-new");
    assert_eq!(
        fs::read_link(dst.join("link")).unwrap(),
        Path::new("new-target")
    );
    assert_eq!(
        fs::read_to_string(dst.join("backup/a.txt")).unwrap(),
        "old-a"
    );
    assert_eq!(
        fs::read_to_string(dst.join("backup/b.txt")).unwrap(),
        "old-b"
    );
    assert_eq!(
        fs::read_link(dst.join("backup/link")).unwrap(),
        Path::new("old-target")
    );
    assert_eq!(
        fs::read_to_string(dst.join("backup/gone/file.txt")).unwrap(),
        "gone"
    );
    assert!(!dst.join("gone").exists());
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn single_file_backup_uses_destination_name() {
    let base = tree("backup-single");
    let src = base.join("file.txt");
    let dst = base.join("out/renamed.txt");
    write(&src, "new");
    write(&dst, "old");
    let out = run(&["-b", &src.to_string_lossy(), &dst.to_string_lossy()]);
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(fs::read_to_string(&dst).unwrap(), "new");
    assert_eq!(
        fs::read_to_string(base.join("out/renamed.txt~")).unwrap(),
        "old"
    );
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn failed_backup_cleans_up_staging_file() {
    let base = tree("backup-fail");
    let src = base.join("src");
    let dst = base.join("dst");
    write(&src.join("a.txt"), "new");
    write(&dst.join("a.txt"), "old");
    write(&dst.join("backup"), "not a directory");
    // The configured backup directory path resolves to a regular file.
    let contents = contents_arg(&src);
    let out = run(&[
        "-b",
        "--backup-dir=backup",
        &contents,
        &dst.to_string_lossy(),
    ]);
    assert!(!out.status.success());
    assert_eq!(fs::read_to_string(dst.join("a.txt")).unwrap(), "old");
    for entry in fs::read_dir(&dst).unwrap() {
        let name = entry.unwrap().file_name().to_string_lossy().to_string();
        assert!(!name.starts_with(".sy-stage-"), "left stage file: {name}");
    }
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn backup_suffix_keeps_replaced_file() {
    let base = tree("backup-suffix");
    let src = base.join("src");
    let dst = base.join("dst");
    write(&src.join("a.txt"), "new");
    write(&dst.join("a.txt"), "old");
    let contents = contents_arg(&src);
    let out = run(&["-b", &contents, &dst.to_string_lossy()]);
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(fs::read_to_string(dst.join("a.txt")).unwrap(), "new");
    assert_eq!(fs::read_to_string(dst.join("a.txt~")).unwrap(), "old");
    assert!(
        stdout(&out).contains("1 backups"),
        "stdout: {}",
        stdout(&out)
    );
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn backup_dir_collects_updated_and_deleted() {
    let base = tree("backup-dir");
    let src = base.join("src");
    let dst = base.join("dst");
    write(&src.join("a.txt"), "new");
    write(&dst.join("a.txt"), "old");
    write(&dst.join("extra.txt"), "gone");
    let contents = contents_arg(&src);
    let out = run(&[
        "--delete",
        "--backup-dir=backup",
        &contents,
        &dst.to_string_lossy(),
    ]);
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(fs::read_to_string(dst.join("a.txt")).unwrap(), "new");
    assert!(!dst.join("extra.txt").exists());
    assert_eq!(fs::read_to_string(dst.join("backup/a.txt")).unwrap(), "old");
    assert_eq!(
        fs::read_to_string(dst.join("backup/extra.txt")).unwrap(),
        "gone"
    );
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn late_destination_failure_keeps_earlier_sources() {
    let base = tree("remove-after-success");
    let shim = ssh_shim(&base);
    let src = base.join("src");
    write(&src.join("a"), "published");
    write(&src.join("z"), "conflict");
    for mode in ["local", "pull", "push"] {
        let dst = base.join(mode);
        fs::create_dir_all(dst.join("z")).unwrap();
        let mut from = contents_arg(&src);
        let mut to = dst.display().to_string();
        match mode {
            "pull" => from.insert_str(0, "host:"),
            "push" => to.insert_str(0, "host:"),
            _ => {}
        }
        let out = run_with_shim(&shim, &["--remove-source-files", &from, &to]);
        assert!(!out.status.success(), "{mode}");
        assert_eq!(fs::read_to_string(dst.join("a")).unwrap(), "published");
        assert_eq!(fs::read_to_string(src.join("a")).unwrap(), "published");
        assert!(src.join("z").exists());
    }
    fs::remove_dir_all(base).unwrap();
}

#[test]
fn removal_requires_byte_equality_even_after_size_only_link() {
    let base = tree("remove-digest");
    let shim = ssh_shim(&base);
    let src = base.join("src");
    let dst = base.join("dst");
    write(&src.join("a"), "new");
    fs::hard_link(src.join("a"), src.join("b")).unwrap();
    write(&dst.join("a"), "old");
    let out = run_with_shim(
        &shim,
        &[
            "-H",
            "--size-only",
            "--remove-source-files",
            &format!("host:{}", contents_arg(&src)),
            &dst.to_string_lossy(),
        ],
    );
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("differ"));
    assert_eq!(fs::read_to_string(src.join("b")).unwrap(), "new");
    fs::remove_dir_all(base).unwrap();
}

#[test]
fn remove_source_files_local() {
    let base = tree("remove-src");
    let src = base.join("src");
    let dst = base.join("dst");
    write(&src.join("a.txt"), "a");
    write(&src.join("sub/b.txt"), "b");
    let contents = contents_arg(&src);
    let out = run(&["--remove-source-files", &contents, &dst.to_string_lossy()]);
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(fs::read_to_string(dst.join("a.txt")).unwrap(), "a");
    assert_eq!(fs::read_to_string(dst.join("sub/b.txt")).unwrap(), "b");
    assert!(!src.join("a.txt").exists());
    assert!(!src.join("sub/b.txt").exists());
    assert!(src.join("sub").exists());
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn remove_source_files_keeps_unpublished_source() {
    let base = tree("remove-src-fail");
    let src = base.join("src");
    let dst = base.join("dst");
    write(&src.join("a.txt"), "a");
    fs::create_dir_all(dst.join("a.txt")).unwrap();
    let contents = contents_arg(&src);
    let out = run(&["--remove-source-files", &contents, &dst.to_string_lossy()]);
    assert!(!out.status.success());
    assert!(src.join("a.txt").exists());
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn remove_source_files_remote() {
    let base = tree("remove-src-remote");
    let shim = ssh_shim(&base);
    // PULL: the agent removes each source file after the client publishes it.
    let remote_src = base.join("remote-src");
    let dst = base.join("dst");
    write(&remote_src.join("a.txt"), "pulled");
    let pull_operand = format!("fakehost:{}/", remote_src.display());
    let out = run_with_shim(
        &shim,
        &[
            "--remove-source-files",
            &pull_operand,
            &dst.to_string_lossy(),
        ],
    );
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(fs::read_to_string(dst.join("a.txt")).unwrap(), "pulled");
    assert!(!remote_src.join("a.txt").exists());

    // PUSH: the initiator responder removes local sources on agent confirmation.
    let local_src = base.join("local-src");
    let remote_dst = base.join("remote-dst");
    write(&local_src.join("a.txt"), "pushed");
    let push_operand = format!("fakehost:{}", remote_dst.display());
    let contents = contents_arg(&local_src);
    let out = run_with_shim(&shim, &["--remove-source-files", &contents, &push_operand]);
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        fs::read_to_string(remote_dst.join("a.txt")).unwrap(),
        "pushed"
    );
    assert!(!local_src.join("a.txt").exists());
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn multiple_local_sources() {
    let base = tree("multi");
    let src1 = base.join("src1");
    let src2 = base.join("src2");
    let dst = base.join("dst");
    write(&src1.join("a.txt"), "a");
    write(&src2.join("b.txt"), "b");
    write(&src2.join("c.txt"), "c");
    let out = run(&[
        &(src1.to_string_lossy().to_string() + "/"),
        &src2.to_string_lossy(),
        &dst.to_string_lossy(),
    ]);
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(fs::read_to_string(dst.join("a.txt")).unwrap(), "a");
    assert_eq!(fs::read_to_string(dst.join("src2/b.txt")).unwrap(), "b");
    assert_eq!(fs::read_to_string(dst.join("src2/c.txt")).unwrap(), "c");
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn multiple_sources_delete_uses_union() {
    let base = tree("multi-delete");
    let src1 = base.join("src1");
    let src2 = base.join("src2");
    let dst = base.join("dst");
    write(&src1.join("a.txt"), "a");
    write(&src2.join("b.txt"), "b");
    let first = run(&[
        "-a",
        &format!("{}/", src1.display()),
        &src2.to_string_lossy(),
        &dst.to_string_lossy(),
    ]);
    assert!(
        first.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&first.stderr)
    );
    write(&dst.join("extra.txt"), "extra");
    let second = run(&[
        "-a",
        "--delete",
        "-b",
        "--backup-dir=backup",
        &format!("{}/", src1.display()),
        &src2.to_string_lossy(),
        &dst.to_string_lossy(),
    ]);
    assert!(
        second.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&second.stderr)
    );
    assert_eq!(fs::read_to_string(dst.join("a.txt")).unwrap(), "a");
    assert_eq!(fs::read_to_string(dst.join("src2/b.txt")).unwrap(), "b");
    assert!(!dst.join("extra.txt").exists());
    assert_eq!(
        fs::read_to_string(dst.join("backup/extra.txt")).unwrap(),
        "extra"
    );
    assert!(!dst.join("backup/b.txt").exists());
    assert!(
        stdout(&second).contains("1 deleted"),
        "stdout: {}",
        stdout(&second)
    );
    assert!(
        stdout(&second).contains("0 updated"),
        "stdout: {}",
        stdout(&second)
    );
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn multiple_sources_merge_directories_and_reject_collisions() {
    let base = tree("multi-merge");
    let src1 = base.join("src1");
    let src2 = base.join("src2");
    let dst = base.join("dst");
    write(&src1.join("sub/a.txt"), "a");
    write(&src1.join("x.txt"), "x1");
    write(&src2.join("sub/b.txt"), "b");
    let out = run(&[
        "-a",
        &format!("{}/", src1.display()),
        &format!("{}/", src2.display()),
        &dst.to_string_lossy(),
    ]);
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(fs::read_to_string(dst.join("sub/a.txt")).unwrap(), "a");
    assert_eq!(fs::read_to_string(dst.join("sub/b.txt")).unwrap(), "b");
    assert_eq!(fs::read_to_string(dst.join("x.txt")).unwrap(), "x1");

    let src3 = base.join("src3");
    write(&src3.join("x.txt"), "x2");
    let out = run(&[
        "-a",
        &format!("{}/", src1.display()),
        &format!("{}/", src3.display()),
        &dst.to_string_lossy(),
    ]);
    assert!(!out.status.success());
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("different entries"),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(fs::read_to_string(dst.join("x.txt")).unwrap(), "x1");
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn multiple_sources_accept_file_leaves_and_remove_sources() {
    let base = tree("multi-leaves");
    let dir = base.join("dir");
    let leaf = base.join("leaf.txt");
    let dst = base.join("dst");
    write(&dir.join("a.txt"), "a");
    write(&leaf, "leaf");
    let out = run(&[
        "--remove-source-files",
        &format!("{}/", dir.display()),
        &leaf.to_string_lossy(),
        &dst.to_string_lossy(),
    ]);
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(fs::read_to_string(dst.join("a.txt")).unwrap(), "a");
    assert_eq!(fs::read_to_string(dst.join("leaf.txt")).unwrap(), "leaf");
    assert!(!dir.join("a.txt").exists());
    assert!(!leaf.exists());
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn single_file_into_missing_trailing_slash_directory() {
    let base = tree("single-file-slash");
    let src = base.join("file.txt");
    write(&src, "data");
    let new_dir = base.join("newdir");
    let arg = format!("{}/", new_dir.display());
    let out = run(&[&src.to_string_lossy(), &arg]);
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(fs::metadata(&new_dir).unwrap().is_dir());
    assert_eq!(
        fs::read_to_string(new_dir.join("file.txt")).unwrap(),
        "data"
    );
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn remote_file_pull_into_missing_trailing_slash_directory() {
    let base = tree("remote-file-slash");
    let shim = ssh_shim(&base);
    let remote_src = base.join("remote-src");
    write(&remote_src.join("file.txt"), "pulled");
    let new_dir = base.join("newdir");
    let operand = format!("fakehost:{}", remote_src.join("file.txt").display());
    let arg = format!("{}/", new_dir.display());
    let out = run_with_shim(&shim, &[&operand, &arg]);
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(fs::metadata(&new_dir).unwrap().is_dir());
    assert_eq!(
        fs::read_to_string(new_dir.join("file.txt")).unwrap(),
        "pulled"
    );
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn symlink_times_are_preserved_and_repaired() {
    let base = tree("symlink-times");
    let src = base.join("src");
    let dst = base.join("dst");
    write(&src.join("a.txt"), "a");
    std::os::unix::fs::symlink("a.txt", src.join("link")).unwrap();
    let status = Command::new("touch")
        .args([
            "-h",
            "-t",
            "202001010101",
            &src.join("link").to_string_lossy(),
        ])
        .status()
        .unwrap();
    assert!(status.success());
    let contents = contents_arg(&src);
    let out = run(&["-a", &contents, &dst.to_string_lossy()]);
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    use std::os::unix::fs::MetadataExt;
    let src_link = fs::symlink_metadata(src.join("link")).unwrap();
    let dst_link = fs::symlink_metadata(dst.join("link")).unwrap();
    assert_eq!(dst_link.mtime(), src_link.mtime());
    assert_eq!(dst_link.mtime_nsec(), src_link.mtime_nsec());

    // Same target but stale symlink timestamp is repaired in place.
    let status = Command::new("touch")
        .args([
            "-h",
            "-t",
            "201901010101",
            &dst.join("link").to_string_lossy(),
        ])
        .status()
        .unwrap();
    assert!(status.success());
    let out = run(&["-a", &contents, &dst.to_string_lossy()]);
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        stdout(&out).contains("1 updated"),
        "stdout: {}",
        stdout(&out)
    );
    let dst_link = fs::symlink_metadata(dst.join("link")).unwrap();
    assert_eq!(dst_link.mtime(), src_link.mtime());
    assert_eq!(dst_link.mtime_nsec(), src_link.mtime_nsec());
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn remove_source_files_removes_transferred_symlinks() {
    let base = tree("remove-symlink");
    let src = base.join("src");
    let dst = base.join("dst");
    write(&src.join("a.txt"), "a");
    std::os::unix::fs::symlink("a.txt", src.join("link")).unwrap();
    let contents = contents_arg(&src);
    let out = run(&["--remove-source-files", &contents, &dst.to_string_lossy()]);
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(fs::read_link(dst.join("link")).unwrap(), Path::new("a.txt"));
    assert!(!src.join("link").exists());
    assert!(!src.join("a.txt").exists());
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn single_file_to_new_dest_path_and_into_dir() {
    let base = tree("single-file");
    let src = base.join("file.txt");
    write(&src, "data");
    let new_dest = base.join("out/newname.txt");
    let out = run(&[&src.to_string_lossy(), &new_dest.to_string_lossy()]);
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(fs::read_to_string(&new_dest).unwrap(), "data");

    let dir_dest = base.join("dir-dest");
    fs::create_dir_all(&dir_dest).unwrap();
    let out = run(&[&src.to_string_lossy(), &dir_dest.to_string_lossy()]);
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        fs::read_to_string(dir_dest.join("file.txt")).unwrap(),
        "data"
    );
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn remote_single_file_pull_and_push() {
    let base = tree("remote-file");
    let shim = ssh_shim(&base);
    let remote_src = base.join("remote-src");
    let dst = base.join("dst");
    write(&remote_src.join("file.txt"), "pulled-file");
    fs::create_dir_all(&dst).unwrap();
    let operand = format!("fakehost:{}", remote_src.join("file.txt").display());
    let out = run_with_shim(&shim, &[&operand, &dst.to_string_lossy()]);
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        fs::read_to_string(dst.join("file.txt")).unwrap(),
        "pulled-file"
    );

    let local_src = base.join("local-file.txt");
    write(&local_src, "pushed-file");
    let remote_dst = base.join("remote-out/pushed-name.txt");
    let operand = format!("fakehost:{}", remote_dst.display());
    let out = run_with_shim(&shim, &[&local_src.to_string_lossy(), &operand]);
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(fs::read_to_string(&remote_dst).unwrap(), "pushed-file");
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn remote_single_file_pull_ignores_unreadable_sibling() {
    let uid_out = Command::new("id").arg("-u").output().unwrap();
    let uid: u32 = String::from_utf8_lossy(&uid_out.stdout)
        .trim()
        .parse()
        .unwrap_or(1);
    if uid == 0 {
        return; // Root bypasses permission checks.
    }
    let base = tree("remote-file-sibling");
    let shim = ssh_shim(&base);
    let remote_src = base.join("remote-src");
    let dst = base.join("dst");
    write(&remote_src.join("want.txt"), "want");
    write(&remote_src.join("secret.txt"), "secret");
    fs::set_permissions(
        remote_src.join("secret.txt"),
        fs::Permissions::from_mode(0o000),
    )
    .unwrap();
    fs::create_dir_all(&dst).unwrap();
    let operand = format!("fakehost:{}", remote_src.join("want.txt").display());
    let out = run_with_shim(&shim, &["-X", &operand, &dst.to_string_lossy()]);
    let _ = fs::set_permissions(
        remote_src.join("secret.txt"),
        fs::Permissions::from_mode(0o644),
    );
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(fs::read_to_string(dst.join("want.txt")).unwrap(), "want");
    let _ = fs::remove_dir_all(&base);
}

fn acl_probe(path: &std::path::Path) -> bool {
    // Only platforms exposing POSIX ACLs as system.posix_acl_*
    // pseudo-xattrs can carry them through this build; elsewhere
    // (e.g. macOS ACL store) the test is a no-op.
    let set = std::process::Command::new("setfacl")
        .args(["-m", "u:nobody:r--"])
        .arg(path)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status();
    let supported = matches!(set, Ok(status) if status.success())
        && matches!(xattr::get(path, "system.posix_acl_access"), Ok(Some(_)));
    assert!(
        supported || std::env::var_os("SY_REQUIRE_ACL").is_none(),
        "ACL tests require setfacl and a filesystem supporting POSIX ACLs"
    );
    supported
}

fn acl_has_nobody(path: &std::path::Path) -> bool {
    let out = std::process::Command::new("getfacl").arg(path).output();
    matches!(out, Ok(out) if String::from_utf8_lossy(&out.stdout).contains("nobody"))
}

#[test]
#[cfg(target_os = "linux")]
fn acls_mask_preserved_without_perms_under_umask() {
    let base = tree("acl-mask-umask");
    let src = base.join("src");
    let dst = base.join("dst");
    let file = src.join("acl.txt");
    write(&file, "acl-data");
    if !acl_probe(&file) {
        let _ = fs::remove_dir_all(&base);
        return;
    }
    // Narrow the ACL mask; the group triad follows the mask on Linux.
    let set = Command::new("setfacl")
        .args(["-m", "g::r--"])
        .arg(&file)
        .status()
        .unwrap();
    assert!(set.success());
    let out = Command::new("sh")
        .arg("-c")
        .arg("umask 077; exec \"$0\" -A \"$1\" \"$2\"")
        .arg(env!("CARGO_BIN_EXE_sy"))
        .arg(src.to_string_lossy().to_string() + "/")
        .arg(dst.to_string_lossy().to_string())
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let acl = Command::new("getfacl")
        .arg(dst.join("acl.txt"))
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&acl.stdout);
    assert!(text.contains("mask::r--"), "getfacl: {text}");
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn acls_preserved_local_and_remote() {
    let base = tree("acls");
    let src = base.join("src");
    let dst = base.join("dst");
    let file = src.join("acl.txt");
    write(&file, "acl-data");
    if !acl_probe(&file) {
        let _ = fs::remove_dir_all(&base);
        return;
    }
    let contents = contents_arg(&src);
    let out = run(&["-A", &contents, &dst.to_string_lossy()]);
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        acl_has_nobody(&dst.join("acl.txt")),
        "local ACL not preserved"
    );
    let set = std::process::Command::new("setfacl")
        .args(["-x", "u:nobody", "-m", "u:4242:r--"])
        .arg(&file)
        .status()
        .unwrap();
    assert!(set.success());
    let out = run(&["-A", &contents, &dst.to_string_lossy()]);
    assert!(out.status.success());
    let out = std::process::Command::new("getfacl")
        .arg(dst.join("acl.txt"))
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.contains("4242"), "ACL update missing: {text}");
    assert!(!text.contains("nobody"), "stale ACL entry: {text}");
    let clear = std::process::Command::new("setfacl")
        .args(["-b"])
        .arg(&file)
        .status()
        .unwrap();
    assert!(clear.success());
    let out = run(&["-A", &contents, &dst.to_string_lossy()]);
    assert!(out.status.success());
    let out = std::process::Command::new("getfacl")
        .arg(dst.join("acl.txt"))
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(!text.contains("4242"), "ACL removal failed: {text}");

    let shim = ssh_shim(&base);
    let remote_src = base.join("remote-src");
    let file = remote_src.join("acl.txt");
    write(&file, "acl-data");
    assert!(acl_probe(&file));
    let remote_dst = base.join("remote-dst");
    let operand = format!("fakehost:{}/", remote_src.display());
    let out = run_with_shim(&shim, &["-A", &operand, &remote_dst.to_string_lossy()]);
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        acl_has_nobody(&remote_dst.join("acl.txt")),
        "remote ACL not preserved"
    );
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn backup_dir_inside_destination_survives_second_run() {
    let base = tree("backup-dir-in-dest");
    let src = base.join("src");
    let dst = base.join("dst");
    write(&src.join("keep.txt"), "keep");
    write(&dst.join("keep.txt"), "old");
    write(&dst.join("extra.txt"), "extra");
    let args = [
        "-a",
        "--delete",
        "-b",
        "--backup-dir=backup",
        &(src.to_string_lossy().to_string() + "/"),
        &dst.to_string_lossy(),
    ];
    let first = run(&args);
    assert!(
        first.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&first.stderr)
    );
    assert_eq!(fs::read_to_string(dst.join("keep.txt")).unwrap(), "keep");
    assert_eq!(
        fs::read_to_string(dst.join("backup/keep.txt")).unwrap(),
        "old"
    );
    assert_eq!(
        fs::read_to_string(dst.join("backup/extra.txt")).unwrap(),
        "extra"
    );
    let second = run(&args);
    assert!(
        second.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&second.stderr)
    );
    assert_eq!(
        fs::read_to_string(dst.join("backup/extra.txt")).unwrap(),
        "extra"
    );
    assert_eq!(
        fs::read_to_string(dst.join("backup/keep.txt")).unwrap(),
        "old"
    );
}

#[test]
fn backups_never_overwrite_selected_source_names() {
    let base = tree("backup-selected");
    let shim = ssh_shim(&base);
    for mode in ["local", "push", "pull"] {
        for (case, option, selected) in [
            ("delete", "-b", "foo~"),
            ("update", "-b", "foo~"),
            ("directory", "--backup-dir=previous", "previous/foo"),
        ] {
            let root = base.join(mode).join(case);
            let src = root.join("src");
            let dst = root.join("dst");
            write(&src.join(selected), "wanted");
            write(&dst.join("foo"), "old");
            if case == "update" {
                write(&src.join("foo"), "replacement");
            }
            let left = format!(
                "{}{}",
                if mode == "pull" { "host:" } else { "" },
                contents_arg(&src)
            );
            let right = format!(
                "{}{}",
                if mode == "push" { "host:" } else { "" },
                dst.display()
            );
            for flag in ["-an", "-a"] {
                let out = run_with_shim(
                    &shim,
                    &[
                        flag,
                        "--delete",
                        "--remove-source-files",
                        option,
                        &left,
                        &right,
                    ],
                );
                let error = String::from_utf8_lossy(&out.stderr);
                assert_eq!(out.status.code(), Some(1), "{mode} {case} {flag}: {error}");
                assert!(
                    error.contains("conflicts with"),
                    "{mode} {case} {flag}: {error}"
                );
                if flag == "-an" {
                    assert!(!dst.join(selected).exists());
                }
            }
            assert_eq!(fs::read(src.join(selected)).unwrap(), b"wanted");
            assert_eq!(fs::read(dst.join("foo")).unwrap(), b"old");
            if dst.join(selected).exists() {
                assert_eq!(fs::read(dst.join(selected)).unwrap(), b"wanted");
            }
            assert!(!tree_has_stage_files(&dst));
        }
    }
    fs::remove_dir_all(base).unwrap();
}

#[test]
fn backup_rename_to_same_inode_does_not_report_deletion() {
    let base = tree("backup-same-inode");
    let src = base.join("src");
    let dst = base.join("dst");
    fs::create_dir(&src).unwrap();
    write(&dst.join("foo"), "old");
    fs::hard_link(dst.join("foo"), dst.join("foo~")).unwrap();
    let out = run(&[
        "-b",
        "--delete",
        &contents_arg(&src),
        &dst.to_string_lossy(),
    ]);
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(fs::read(dst.join("foo~")).unwrap(), b"old");
    fs::remove_dir_all(base).unwrap();
}

#[test]
fn suffix_backup_collision_does_not_fail() {
    let base = tree("suffix-collision");
    let src = base.join("src");
    let dst = base.join("dst");
    write(&src.join("foo"), "new");
    write(&dst.join("foo"), "old");
    write(&dst.join("foo~"), "ancient");
    let out = run(&[
        "-a",
        "--delete",
        "-b",
        &(src.to_string_lossy().to_string() + "/"),
        &dst.to_string_lossy(),
    ]);
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(fs::read_to_string(dst.join("foo")).unwrap(), "new");
    // Backing up foo replaced the stale foo~ backup in the same run.
    assert_eq!(fs::read_to_string(dst.join("foo~")).unwrap(), "old");
}

#[test]
fn hardlink_skipped_first_is_not_a_copy_source() {
    use std::os::unix::fs::MetadataExt;
    let base = tree("hardlink-skip-first");
    let shim = ssh_shim(&base);
    for (mode, flag) in [
        ("local", "--ignore-existing"),
        ("push", "-u"),
        ("pull", "--ignore-existing"),
    ] {
        let src = base.join(mode).join("src");
        let dst = base.join(mode).join("dst");
        write(&src.join("a"), "source");
        for name in ["b", "c"] {
            fs::hard_link(src.join("a"), src.join(name)).unwrap();
        }
        write(&dst.join("a"), "unrelated");
        let newer = fs::metadata(src.join("a")).unwrap().modified().unwrap()
            + std::time::Duration::from_secs(60);
        set_mtime(&dst.join("a"), newer);
        let from = if mode == "pull" {
            format!("host:{}", contents_arg(&src))
        } else {
            contents_arg(&src)
        };
        let to = if mode == "push" {
            format!("host:{}", dst.display())
        } else {
            dst.display().to_string()
        };
        let out = run_with_shim(
            &shim,
            &["-a", "-H", flag, "--remove-source-files", &from, &to],
        );
        assert!(
            out.status.success(),
            "{mode}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(fs::read_to_string(dst.join("a")).unwrap(), "unrelated");
        assert_eq!(fs::read_to_string(src.join("a")).unwrap(), "source");
        assert_eq!(
            fs::read_to_string(dst.join("b")).unwrap(),
            "source",
            "{mode}"
        );
        assert_eq!(
            fs::metadata(dst.join("b")).unwrap().ino(),
            fs::metadata(dst.join("c")).unwrap().ino()
        );
        assert!(!src.join("b").exists() && !src.join("c").exists());
    }
    fs::remove_dir_all(base).unwrap();
}

#[test]
fn hardlink_last_member_survives_removal_across_directories() {
    use std::os::unix::fs::MetadataExt;
    let base = tree("hardlink-last-member");
    let src = base.join("src");
    let dst = base.join("dst");
    write(&src.join("a"), "source");
    fs::create_dir(src.join("sub")).unwrap();
    fs::hard_link(src.join("a"), src.join("sub/b")).unwrap();
    let out = run(&[
        "-a",
        "-H",
        "--remove-source-files",
        &contents_arg(&src),
        &dst.to_string_lossy(),
    ]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        fs::metadata(dst.join("a")).unwrap().ino(),
        fs::metadata(dst.join("sub/b")).unwrap().ino()
    );
    assert!(!src.join("a").exists() && !src.join("sub/b").exists());
    fs::remove_dir_all(base).unwrap();
}

#[test]
fn unreadable_excluded_sibling_with_xattrs_does_not_abort() {
    let uid_out = Command::new("id").arg("-u").output().unwrap();
    let uid: u32 = String::from_utf8_lossy(&uid_out.stdout)
        .trim()
        .parse()
        .unwrap_or(1);
    if uid == 0 {
        return; // Root bypasses permission checks.
    }
    let base = tree("unreadable-sibling");
    let src = base.join("src");
    let dst = base.join("dst");
    write(&src.join("good.txt"), "good");
    write(&src.join("secret.txt"), "secret");
    fs::set_permissions(src.join("secret.txt"), fs::Permissions::from_mode(0o000)).unwrap();
    let out = run(&[
        "-a",
        "-X",
        "--exclude=secret.txt",
        &(src.to_string_lossy().to_string() + "/"),
        &dst.to_string_lossy(),
    ]);
    let _ = fs::set_permissions(src.join("secret.txt"), fs::Permissions::from_mode(0o644));
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(fs::read_to_string(dst.join("good.txt")).unwrap(), "good");
    assert!(!dst.join("secret.txt").exists());
}

#[test]
fn symlink_destination_root_max_delete_rejected_without_following() {
    let base = tree("symlink-dest-max-delete");
    let src = base.join("src");
    let real = base.join("real");
    let link = base.join("dst-link");
    write(&src.join("f.txt"), "x");
    write(&real.join("victim.txt"), "victim");
    std::os::unix::fs::symlink(&real, &link).unwrap();
    let out = run(&[
        "-a",
        "--delete",
        "--max-delete=0",
        &(src.to_string_lossy().to_string() + "/"),
        &link.to_string_lossy(),
    ]);
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("destination root is a symlink"),
        "stderr: {stderr}"
    );
    assert_eq!(
        fs::read_to_string(real.join("victim.txt")).unwrap(),
        "victim"
    );
}

#[test]
fn empty_user_remote_operand_rejected() {
    let base = tree("empty-user-operand");
    let dst = base.join("dst");
    let out = run(&["-a", "@example.invalid:/tmp/src/", &dst.to_string_lossy()]);
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("no user before '@'"), "stderr: {stderr}");
}

fn tree_has_stage_files(dir: &Path) -> bool {
    let Ok(entries) = fs::read_dir(dir) else {
        return false;
    };
    entries.flatten().any(|entry| {
        let path = entry.path();
        let is_stage = path
            .file_name()
            .map(|name| name.to_string_lossy().starts_with(".sy-stage"))
            .unwrap_or(false);
        is_stage || (path.is_dir() && tree_has_stage_files(&path))
    })
}

#[test]
fn truncated_remote_payload_aborts_publication_and_destructive_work() {
    use std::time::{Duration, Instant};
    let base = tree("remote-truncated");
    let src = base.join("src");
    fs::create_dir_all(&src).unwrap();
    let payload = vec![42u8; 1024 * 1024];
    for push in [true, false] {
        let dst = base.join(if push { "push" } else { "pull" });
        write(&dst.join("extra"), "keep");
        write(&dst.join("payload"), "old");
        fs::write(src.join("payload"), &payload).unwrap();
        let source = format!("{}{}/", if push { "" } else { "peer:" }, src.display());
        let target = format!("{}{}", if push { "peer:" } else { "" }, dst.display());
        let args = ["-a", "--delete", "--remove-source-files", &source, &target];
        let shim = ssh_shim(&base);
        // Cut the source stream inside the second chunk. Both processes
        // stay alive to handle EOF / broken pipe and clean up normally.
        // Forward even short handshake frames immediately.
        let cut = "dd bs=1 count=131072 2>/dev/null";
        let agent = r#""$SY_BIN" __serve"#;
        let (first, second) = if push { (cut, agent) } else { (agent, cut) };
        fs::write(shim.join("ssh"), format!("#!/bin/sh\n{first} | {second}\n")).unwrap();
        let mut child = shim_command(&shim, &args).spawn().unwrap();
        let deadline = Instant::now() + Duration::from_secs(15);
        while child.try_wait().unwrap().is_none() {
            if Instant::now() > deadline {
                child.kill().unwrap();
                child.wait().unwrap();
                panic!("truncated transfer stalled");
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        let out = child.wait_with_output().unwrap();
        assert!(!out.status.success(), "{out:?}");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("Broken pipe") || stderr.contains("cannot read wire reply"),
            "{stderr}"
        );
        assert!(!tree_has_stage_files(&dst));
        assert_eq!(fs::read(dst.join("payload")).unwrap(), b"old");
        assert_eq!(fs::read(dst.join("extra")).unwrap(), b"keep");
        assert_eq!(fs::read(src.join("payload")).unwrap(), payload);

        let retry = run_with_shim(&ssh_shim(&base), &args);
        assert!(retry.status.success(), "{retry:?}");
        assert_eq!(fs::read(dst.join("payload")).unwrap(), payload);
        assert!(!dst.join("extra").exists());
        assert!(!src.join("payload").exists());
    }
    fs::remove_dir_all(base).unwrap();
}

#[test]
fn interrupted_remote_copy_preserves_old_file_and_retries() {
    use std::time::{Duration, Instant};
    let base = tree("remote-interrupt");
    let shim = ssh_shim(&base);
    let src = base.join("src");
    fs::create_dir_all(&src).unwrap();
    let file = src.join("payload");
    for push in [true, false] {
        fs::File::create(&file).unwrap().set_len(128 << 20).unwrap();
        let dst = base.join(if push { "push" } else { "pull" });
        write(&dst.join("payload"), "old");
        let source = format!("{}{}/", if push { "" } else { "peer:" }, src.display());
        let target = format!("{}{}", if push { "peer:" } else { "" }, dst.display());
        let args = ["-a", &source, &target];
        let mut child = shim_command(&shim, &args).spawn().unwrap();
        let deadline = Instant::now() + Duration::from_secs(20);
        let mut interrupted = false;
        while child.try_wait().unwrap().is_none() {
            if !interrupted && tree_has_stage_files(&dst) {
                assert_eq!(unsafe { libc::kill(child.id() as _, libc::SIGTERM) }, 0);
                interrupted = true;
            }
            if Instant::now() > deadline {
                child.kill().unwrap();
                child.wait().unwrap();
                panic!("remote cancellation stalled");
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        let output = child.wait_with_output().unwrap();
        assert!(interrupted && !output.status.success(), "{output:?}");
        assert!(
            String::from_utf8_lossy(&output.stderr).contains("cancelled"),
            "{output:?}"
        );
        assert!(!tree_has_stage_files(&dst));
        assert_eq!(fs::read(dst.join("payload")).unwrap(), b"old");
        write(&file, "replacement");
        let retry = run_with_shim(&shim, &args);
        assert!(retry.status.success(), "{retry:?}");
        assert_eq!(fs::read(dst.join("payload")).unwrap(), b"replacement");
    }
    fs::remove_dir_all(base).unwrap();
}

#[test]
fn sigint_cancels_without_leaving_stage_files() {
    use std::time::{Duration, Instant};
    let base = tree("sigint-cancel");
    let src = base.join("src");
    let dst = base.join("dst");
    fs::create_dir_all(&src).unwrap();
    let payload = vec![0u8; 16 * 1024 * 1024];
    for index in 0..12 {
        fs::write(src.join(format!("big-{index:02}.bin")), &payload).unwrap();
    }
    let mut child = Command::new(env!("CARGO_BIN_EXE_sy"))
        .args([
            "-a",
            &(src.to_string_lossy().to_string() + "/"),
            &dst.to_string_lossy(),
        ])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut interrupted = false;
    loop {
        if matches!(child.try_wait(), Ok(Some(_))) {
            break;
        }
        if !interrupted {
            let started = fs::read_dir(&dst)
                .map(|mut entries| entries.next().is_some())
                .unwrap_or(false);
            if started {
                // SAFETY: the child hasn't been reaped, so its PID can't be reused.
                if unsafe { libc::kill(child.id() as libc::pid_t, libc::SIGINT) } != 0 {
                    panic!("cannot interrupt sy: {}", std::io::Error::last_os_error());
                }
                interrupted = true;
            }
        }
        if Instant::now() > deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("child did not exit after SIGINT");
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let output = child.wait_with_output().unwrap();
    assert!(interrupted, "copy finished before SIGINT could be sent");
    assert!(
        !output.status.success(),
        "stdout: {}",
        String::from_utf8_lossy(&output.stdout)
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("cancelled"), "stderr: {stderr}");
    assert!(
        !tree_has_stage_files(&dst),
        "staging files left behind after cancellation"
    );
    let _ = fs::remove_dir_all(&base);
}
