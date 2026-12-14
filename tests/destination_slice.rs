//! Destination-driven slice over process pipes. A PATH shim replaces OpenSSH
//! by exec'ing the same binary's private agent, exercising the real framed
//! stdio protocol without a network.
#![cfg(unix)]

use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;

fn write_ssh_shim(directory: &Path) -> std::path::PathBuf {
    let bin = std::path::Path::new(env!("CARGO_BIN_EXE_sy"));
    let shim_dir = directory.join("bin");
    std::fs::create_dir_all(&shim_dir).unwrap();
    let shim = shim_dir.join("ssh");
    let script = format!(
        "#!/bin/sh\nwhile [ $# -gt 0 ]; do if [ \"$1\" = \"--\" ]; then shift; break; fi; shift; done\nexec {} __destination_serve\n",
        bin.display()
    );
    std::fs::write(&shim, script).unwrap();
    std::fs::set_permissions(&shim, std::fs::Permissions::from_mode(0o755)).unwrap();
    shim_dir
}

fn run_slice(shim_dir: &Path, args: &[String]) -> std::process::Output {
    let path = format!(
        "{}:{}",
        shim_dir.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    Command::new(env!("CARGO_BIN_EXE_sy"))
        .args(["-a", "--no-perms"])
        .args(args)
        .env("PATH", path)
        .env("SY_DESTINATION_DRIVEN", "1")
        .output()
        .unwrap()
}

fn seed(root: &Path) {
    std::fs::create_dir_all(root.join("a")).unwrap();
    std::fs::write(root.join("a/file.txt"), b"new").unwrap();
    std::fs::write(root.join("fresh.txt"), b"fresh").unwrap();
}

#[test]
fn pull_slice_publishes_over_pipe() {
    let scratch = tempfile::tempdir().unwrap();
    let source = scratch.path().join("src");
    let destination = scratch.path().join("dst");
    seed(&source);
    std::fs::create_dir_all(destination.join("a")).unwrap();
    std::fs::write(destination.join("a/file.txt"), b"old").unwrap();
    let shim_dir = write_ssh_shim(scratch.path());
    let output = run_slice(
        &shim_dir,
        &[
            format!("user@localhost:{}/", source.display()),
            destination.display().to_string(),
        ],
    );
    assert!(
        output.status.success(),
        "pull failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        std::fs::read(destination.join("a/file.txt")).unwrap(),
        b"new"
    );
    assert_eq!(
        std::fs::read(destination.join("fresh.txt")).unwrap(),
        b"fresh"
    );
    assert_no_staging_leftovers(&destination);
}

#[test]
fn push_slice_publishes_over_pipe() {
    let scratch = tempfile::tempdir().unwrap();
    let source = scratch.path().join("src");
    let destination = scratch.path().join("dst");
    seed(&source);
    std::fs::create_dir_all(destination.join("a")).unwrap();
    std::fs::write(destination.join("a/file.txt"), b"old").unwrap();
    let shim_dir = write_ssh_shim(scratch.path());
    let output = run_slice(
        &shim_dir,
        &[
            format!("{}/", source.display()),
            format!("user@localhost:{}/", destination.display()),
        ],
    );
    assert!(
        output.status.success(),
        "push failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        std::fs::read(destination.join("a/file.txt")).unwrap(),
        b"new"
    );
    assert_eq!(
        std::fs::read(destination.join("fresh.txt")).unwrap(),
        b"fresh"
    );
    assert_no_staging_leftovers(&destination);
}

fn assert_no_staging_leftovers(destination: &Path) {
    for entry in std::fs::read_dir(destination).unwrap() {
        let entry = entry.unwrap();
        assert!(
            !entry
                .file_name()
                .to_string_lossy()
                .starts_with(".sy-stage-"),
            "staging directory left behind: {}",
            entry.path().display()
        );
    }
}
