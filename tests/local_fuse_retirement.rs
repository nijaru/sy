//! Opt-in tests for a permission-enforcing Linux FUSE mount. The caller owns
//! SY_TEST_FUSE_ROOT; all test data is created in a fresh subdirectory.
#![cfg(target_os = "linux")]

use std::fs;
use std::mem::MaybeUninit;
use std::os::fd::AsRawFd;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::process::{Command, Output};
use tempfile::TempDir;

fn fuse_scratch() -> TempDir {
    let root = std::env::var_os("SY_TEST_FUSE_ROOT")
        .expect("set SY_TEST_FUSE_ROOT to an owned FUSE directory");
    let root = Path::new(&root);
    assert!(root.is_absolute() && root != Path::new("/"));
    let directory = fs::File::open(root).unwrap();
    let mut status = MaybeUninit::<libc::statfs>::zeroed();
    // SAFETY: the directory descriptor is held and status is writable.
    assert_eq!(
        unsafe { libc::fstatfs(directory.as_raw_fd(), status.as_mut_ptr()) },
        0
    );
    // SAFETY: successful fstatfs initialized the zeroed buffer.
    let kind = unsafe { status.assume_init() }.f_type;
    assert_eq!(i128::from(kind), i128::from(libc::FUSE_SUPER_MAGIC));
    tempfile::tempdir_in(root).unwrap()
}

fn run(source: &Path, destination: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_sy"))
        .args(args)
        .arg(source)
        .arg(destination)
        .output()
        .unwrap()
}

fn success(output: Output) {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
#[ignore = "requires SY_TEST_FUSE_ROOT on a permission-enforcing FUSE mount"]
fn retires_shared_old_bindings_across_directories() {
    let source = tempfile::tempdir().unwrap();
    let fuse = fuse_scratch();
    let destination = fuse.path();
    for directory in [
        source.path().join("left"),
        source.path().join("right"),
        destination.join("left"),
        destination.join("right"),
        destination.join("retained"),
    ] {
        fs::create_dir(directory).unwrap();
    }
    fs::write(source.path().join("left/x"), b"NEW").unwrap();
    fs::hard_link(source.path().join("left/x"), source.path().join("right/y")).unwrap();
    fs::write(destination.join("left/x"), b"OLD").unwrap();
    fs::hard_link(destination.join("left/x"), destination.join("right/y")).unwrap();
    fs::hard_link(destination.join("left/x"), destination.join("retained/old")).unwrap();
    success(run(
        &source.path().join("."),
        destination,
        &["-aH", "--ignore-times"],
    ));
    let left = destination.join("left/x");
    let right = destination.join("right/y");
    assert_eq!(fs::read(&left).unwrap(), b"NEW");
    assert_eq!(fs::read(&right).unwrap(), b"NEW");
    assert_eq!(
        left.metadata().unwrap().ino(),
        right.metadata().unwrap().ino()
    );
    assert_eq!(fs::read(destination.join("retained/old")).unwrap(), b"OLD");
    assert_eq!(
        destination.join("retained/old").metadata().unwrap().nlink(),
        1
    );
    success(run(
        &source.path().join("."),
        destination,
        &["-aH", "--checksum", "--delete", "--force-delete"],
    ));
    assert!(!destination.join("retained").exists());
}

#[test]
#[ignore = "requires SY_TEST_FUSE_ROOT on a permission-enforcing FUSE mount"]
fn removes_source_aliases_and_a_terminal_link_without_adopting_an_outside_name() {
    let fuse = fuse_scratch();
    let destination = tempfile::tempdir().unwrap();
    let source = fuse.path().join("source");
    fs::create_dir_all(source.join("sub")).unwrap();
    fs::write(source.join("first"), b"DATA").unwrap();
    fs::hard_link(source.join("first"), source.join("sub/second")).unwrap();
    let outside = fuse.path().join("outside");
    fs::hard_link(source.join("first"), &outside).unwrap();
    success(run(
        &source.join("."),
        destination.path(),
        &["-aH", "--remove-source-files"],
    ));
    assert!(!source.join("first").exists());
    assert!(!source.join("sub/second").exists());
    assert_eq!(fs::read(destination.path().join("first")).unwrap(), b"DATA");
    assert_eq!(
        fs::read(destination.path().join("sub/second")).unwrap(),
        b"DATA"
    );
    assert_eq!(fs::read(&outside).unwrap(), b"DATA");
    assert_eq!(outside.metadata().unwrap().nlink(), 1);
}

#[test]
#[ignore = "requires SY_TEST_FUSE_ROOT on a permission-enforcing FUSE mount"]
fn selected_replacement_can_verify_a_nested_read_only_witness() {
    let fuse = fuse_scratch();
    let source = tempfile::tempdir().unwrap();
    let input = source.path().join("input");
    fs::write(&input, b"NEW").unwrap();
    let output = fuse.path().join("output");
    let retained = fuse.path().join("nested/retained");
    fs::create_dir(retained.parent().unwrap()).unwrap();
    fs::write(&output, b"OLD").unwrap();
    fs::hard_link(&output, &retained).unwrap();
    success(run(&input, &output, &["--ignore-times"]));
    assert_eq!(fs::read(&output).unwrap(), b"NEW");
    assert_eq!(fs::read(&retained).unwrap(), b"OLD");
    assert_eq!(retained.metadata().unwrap().nlink(), 1);
}

#[test]
#[ignore = "requires SY_TEST_FUSE_ROOT on a permission-enforcing FUSE mount"]
fn refuses_unverifiable_shared_destination_before_publishing() {
    let fuse = fuse_scratch();
    let source = tempfile::tempdir().unwrap();
    let input = source.path().join("input");
    fs::write(&input, b"NEW").unwrap();
    let scope = fuse.path().join("scope");
    fs::create_dir(&scope).unwrap();
    let output = scope.join("output");
    let other = fuse.path().join("outside");
    fs::write(&output, b"OLD").unwrap();
    fs::hard_link(&output, &other).unwrap();
    let result = run(&input, &output, &["--ignore-times"]);
    let stderr = String::from_utf8_lossy(&result.stderr);
    assert!(
        !result.status.success() && stderr.contains("no surviving hardlink could be verified"),
        "{stderr}"
    );
    assert_eq!(fs::read(&output).unwrap(), b"OLD");
    assert_eq!(fs::read(&other).unwrap(), b"OLD");
    assert_eq!(output.metadata().unwrap().nlink(), 2);
    assert_eq!(fs::read_dir(scope).unwrap().count(), 1);
}
