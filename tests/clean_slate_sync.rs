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
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, content).unwrap();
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
fn symlink_source_errors_after_earlier_work() {
    let base = tree("late");
    let src = base.join("src");
    let dst = base.join("dst");
    write(&src.join("a.txt"), "kept");
    std::os::unix::fs::symlink("a.txt", src.join("zlink")).unwrap();
    let out = run(&[
        &(src.to_string_lossy().to_string() + "/"),
        &dst.to_string_lossy(),
    ]);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("zlink"));
    assert_eq!(fs::read_to_string(dst.join("a.txt")).unwrap(), "kept");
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
