//! Native destination spelling through the real CLI. No mounted fixtures.
#![cfg(target_os = "macos")]

use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn sync(source: &Path, destination: &Path, options: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_sy"))
        .arg(format!("{}/", source.display()))
        .arg(destination)
        .args(options)
        .output()
        .unwrap()
}

fn diagnostic(output: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

fn names(parent: &Path) -> Vec<String> {
    let mut names: Vec<_> = fs::read_dir(parent)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    names
}

fn fixture(old: &str, desired: &str) -> Option<(tempfile::TempDir, PathBuf, PathBuf)> {
    let work = tempfile::tempdir().unwrap();
    let source = work.path().join("src");
    let destination = work.path().join("dst");
    for path in [&source, &destination] {
        fs::create_dir_all(path.join("exact-parent")).unwrap();
    }
    fs::write(
        source.join("exact-parent").join(desired),
        b"unchanged bytes",
    )
    .unwrap();
    fs::write(
        destination.join("exact-parent").join(old),
        b"unchanged bytes",
    )
    .unwrap();
    let parent = destination.join("exact-parent");
    if !parent.join(desired).exists() || names(&parent) != [old] {
        eprintln!("fixture volume does not preserve {old:?} and fold to {desired:?}");
        return None;
    }
    Some((work, source, destination))
}

#[test]
fn preview_matches_execution_and_only_a_genuine_extra_is_deleted() {
    for (old, desired, limit) in [
        ("FILE", "file", "--max-delete=1"),
        ("file", "FILE", "--max-delete=50%"),
        ("e\u{301}", "é", "--max-delete=1"),
        ("é", "e\u{301}", "--max-delete=50%"),
    ] {
        let Some((_work, source, destination)) = fixture(old, desired) else {
            continue;
        };
        let source_parent = source.join("exact-parent");
        let parent = destination.join("exact-parent");
        let observed = parent.join(old);
        let inode = fs::metadata(&observed).unwrap().ino();
        fs::write(parent.join("stale"), b"remove").unwrap();
        fs::write(parent.join("protected"), b"leave").unwrap();
        let time = filetime::FileTime::from_unix_time(1_600_000_000, 0);
        // Directory metadata is initially satisfied. Rename and delete must
        // still put the matched parent on the finalization journal.
        for path in [
            &source_parent,
            &parent,
            &source_parent.join(desired),
            &observed,
        ] {
            filetime::set_file_mtime(path, time).unwrap();
        }
        let preview = sync(
            &source,
            &destination,
            &["-nit", "--delete", limit, "--exclude=protected"],
        );
        let text = diagnostic(&preview);
        let event = format!("exact-parent/{old} -> exact-parent/{desired}");
        assert!(preview.status.success(), "{text}");
        assert_eq!(text.matches(&event).count(), 1, "{text}");
        assert!(text.contains("stale"), "{text}");
        assert!(names(&parent).iter().any(|name| name == old));
        assert!(parent.join("stale").exists());
        let actual = sync(
            &source,
            &destination,
            &["-it", "--delete", limit, "--exclude=protected"],
        );
        let text = diagnostic(&actual);
        assert!(actual.status.success(), "{text}");
        assert_eq!(text.matches(&event).count(), 1, "{text}");
        let mut expected = [desired, "protected"];
        expected.sort();
        assert_eq!(names(&parent), expected);
        let new = parent.join(desired);
        assert_eq!(fs::metadata(&new).unwrap().ino(), inode);
        assert_eq!(fs::read(new).unwrap(), b"unchanged bytes");
        assert_eq!(
            filetime::FileTime::from_last_modification_time(&fs::metadata(&parent).unwrap()),
            time
        );
        let again = sync(
            &source,
            &destination,
            &["-it", "--delete", limit, "--exclude=protected"],
        );
        let text = diagnostic(&again);
        assert!(again.status.success(), "{text}");
        assert!(
            !text.contains(" -> ") && !text.contains("exact-parent/"),
            "{text}"
        );
    }
}

#[test]
fn unsupported_options_or_changed_bytes_fail_preflight_in_both_modes() {
    for options in [
        &["--backup"][..],
        &["-H"],
        &["--remove-source-files"],
        &["-X"],
        &[],
    ] {
        let Some((_work, source, destination)) = fixture("FILE", "file") else {
            return;
        };
        if options.is_empty() {
            fs::write(source.join("exact-parent/file"), b"changed bytes").unwrap();
        }
        fs::write(source.join("a-new"), b"must not publish before admission").unwrap();
        let parent = destination.join("exact-parent");
        for mode in ["-ni", "-i"] {
            let mut args = vec![mode, "--checksum"];
            args.extend_from_slice(options);
            let output = sync(&source, &destination, &args);
            let text = diagnostic(&output);
            assert!(!output.status.success(), "{options:?}: {text}");
            assert!(text.contains("cannot respell"), "{options:?}: {text}");
            assert!(!destination.join("a-new").exists());
            assert_eq!(names(&parent), ["FILE"]);
            assert_eq!(fs::read(parent.join("FILE")).unwrap(), b"unchanged bytes");
        }
    }
}

#[test]
fn ignored_existing_alias_is_not_deleted_or_renamed() {
    let Some((_work, source, destination)) = fixture("FILE", "file") else {
        return;
    };
    for skip in ["--ignore-existing", "--exclude=file"] {
        let output = sync(&source, &destination, &[skip, "--delete", "--max-delete=0"]);
        assert!(output.status.success(), "{}", diagnostic(&output));
        assert_eq!(names(&destination.join("exact-parent")), ["FILE"]);
    }
}
