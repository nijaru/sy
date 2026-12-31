#![cfg(windows)]

use std::fs::{self, File, OpenOptions};
use std::io::Read;
use std::os::windows::fs::OpenOptionsExt;
use std::path::Path;
use std::process::Command;
use std::time::{Duration, UNIX_EPOCH};

fn run(src: &Path, dst: &Path, flags: &[&str], success: bool) -> String {
    let out = Command::new(env!("CARGO_BIN_EXE_sy"))
        .args(flags)
        .arg(src)
        .arg(dst)
        .output()
        .unwrap();
    assert_eq!(out.status.success(), success, "{out:?}");
    String::from_utf8(out.stdout).unwrap()
}

#[test]
fn copy_repeat_and_replace() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("source");
    let dst = tmp.path().join("new/destination");
    let name = "nested/Δ long filename 🪟.bin";
    fs::create_dir_all(src.join("nested")).unwrap();
    fs::write(src.join(name), b"first").unwrap();
    let time = UNIX_EPOCH + Duration::new(1700000000, 123456700);
    File::options()
        .write(true)
        .open(src.join(name))
        .unwrap()
        .set_modified(time)
        .unwrap();
    let contents = src.join("");
    run(&contents, &dst, &["-t", "--dry-run"], true);
    assert!(!dst.exists());
    run(&contents, &dst, &["-t"], true);
    assert_eq!(fs::read(dst.join(name)).unwrap(), b"first");
    assert_eq!(
        fs::metadata(dst.join(name)).unwrap().modified().unwrap(),
        time
    );
    assert_eq!(
        fs::metadata(dst.join("nested"))
            .unwrap()
            .modified()
            .unwrap(),
        fs::metadata(src.join("nested"))
            .unwrap()
            .modified()
            .unwrap()
    );
    let mut slash = src.as_os_str().to_owned();
    slash.push("/");
    assert!(run(Path::new(&slash), &dst, &["-t"], true).contains("1 skipped"));
    fs::write(src.join(name), b"replacement").unwrap();
    let mut reader = File::open(dst.join(name)).unwrap();
    run(&contents, &dst, &["-t"], true);
    let mut old = Vec::new();
    reader.read_to_end(&mut old).unwrap();
    assert_eq!(old, b"first");
    assert_eq!(fs::read(dst.join(name)).unwrap(), b"replacement");
}

#[test]
fn locked_file_and_named_streams_survive() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("a");
    let dst = tmp.path().join("destination");
    fs::write(&src, b"new contents").unwrap();
    fs::write(&dst, b"old").unwrap();
    let reader = OpenOptions::new()
        .read(true)
        .share_mode(3)
        .open(&dst)
        .unwrap();
    run(&src, &dst, &["-t"], false);
    assert_eq!(fs::read(&dst).unwrap(), b"old");
    assert_eq!(fs::read_dir(tmp.path()).unwrap().count(), 2);
    drop(reader);
    run(&src, &dst, &["-t"], true);
    assert_eq!(fs::read(&dst).unwrap(), b"new contents");
    fs::write(tmp.path().join("destination:extra"), b"private").unwrap();
    fs::write(&src, b"changed").unwrap();
    run(&src, &dst, &["-t"], false);
    assert_eq!(
        fs::read(tmp.path().join("destination:extra")).unwrap(),
        b"private"
    );
    assert_eq!(fs::read(&dst).unwrap(), b"new contents");
    run(&dst, &tmp.path().join("c"), &[], false);
    assert!(!tmp.path().join("c").exists());
}

#[test]
fn filters_and_metadata_only_update() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("tree");
    let dst = tmp.path().join("copy");
    fs::create_dir_all(src.join("sub")).unwrap();
    fs::write(src.join("sub/skip"), b"excluded").unwrap();
    fs::write(src.join("sub/keep"), b"contents").unwrap();
    let args = ["-t", "--exclude", "sub/skip", "--size-only"];
    run(&src, &dst, &args, true);
    assert!(!dst.join("tree/sub/skip").exists());
    let time = UNIX_EPOCH + Duration::from_secs(1610000000);
    File::options()
        .write(true)
        .open(src.join("sub/keep"))
        .unwrap()
        .set_modified(time)
        .unwrap();
    assert!(run(&src, &dst, &args, true).contains("0 bytes"));
    assert_eq!(
        fs::metadata(dst.join("tree/sub/keep"))
            .unwrap()
            .modified()
            .unwrap(),
        time
    );
}

#[test]
fn refuses_junctions_and_unsupported_options() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("src");
    let outside = tmp.path().join("outside");
    fs::create_dir(&src).unwrap();
    fs::create_dir(&outside).unwrap();
    fs::write(src.join("item"), b"new").unwrap();
    let link = tmp.path().join("junction");
    assert!(Command::new("cmd.exe")
        .args(["/d", "/c", "mklink", "/J"])
        .arg(&link)
        .arg(&outside)
        .status()
        .unwrap()
        .success());
    run(&src.join(""), &link.join("child"), &[], false);
    assert_eq!(fs::read_dir(&outside).unwrap().count(), 0);
    let dst = tmp.path().join("dst");
    for flag in ["-a", "-p", "--delete", "--remove-source-files"] {
        run(&src, &dst, &[flag], false);
        assert!(!dst.exists());
    }
}
