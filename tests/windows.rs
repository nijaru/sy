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
    let dir = tmp.path().join("folder");
    fs::create_dir(&dir).unwrap();
    fs::write(tmp.path().join("folder:extra"), b"private").unwrap();
    run(&dir.join(""), &tmp.path().join("copy"), &[], false);
    assert!(!tmp.path().join("copy").exists());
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
fn cancellation_and_replacement_after_staging() {
    use std::sync::atomic::Ordering;
    use sy::engine::{self, LocalAccess, Observed, Options, SourceAccess, SourceInput, SyncError};

    struct AtOpen<F>(LocalAccess, F);
    impl<F: Fn()> SourceAccess for AtOpen<F> {
        fn list_dir(&mut self, rel: &Path) -> Result<Vec<Observed>, SyncError> {
            self.0.list_dir(rel)
        }
        fn observe(&mut self, rel: &Path) -> Result<Option<Observed>, SyncError> {
            self.0.observe(rel)
        }
        fn read_link(&mut self, rel: &Path) -> Result<std::path::PathBuf, SyncError> {
            self.0.read_link(rel)
        }
        fn open_file(
            &mut self,
            rel: &Path,
            observed: &Observed,
        ) -> Result<Box<dyn SourceInput>, SyncError> {
            (self.1)();
            self.0.open_file(rel, observed)
        }
    }

    for cancel in [true, false] {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("src");
        let dst = tmp.path().join("dst");
        fs::create_dir(&src).unwrap();
        fs::create_dir(&dst).unwrap();
        fs::write(src.join("item"), b"longer source").unwrap();
        let item = dst.join("item");
        fs::write(&item, b"old").unwrap();
        let opts = Options::default();
        let flag = opts.cancelled.clone();
        let mut access = AtOpen(LocalAccess::new(&src, false), || {
            assert!(fs::read_dir(&dst).unwrap().any(|entry| entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with(".sy-stage-")));
            if cancel {
                flag.store(true, Ordering::Release);
            } else {
                let time = fs::metadata(&item).unwrap().modified().unwrap();
                let replacement = tmp.path().join("other");
                fs::write(&replacement, b"new").unwrap();
                File::options()
                    .write(true)
                    .open(&replacement)
                    .unwrap()
                    .set_modified(time)
                    .unwrap();
                fs::rename(replacement, &item).unwrap();
            }
        });
        let result = engine::run_remote(&mut access, &dst, None, opts);
        let error = result.error.unwrap().to_string();
        assert!(
            error.contains(if cancel {
                "cancelled"
            } else {
                "changed during sync"
            }),
            "{error}"
        );
        assert_eq!(
            fs::read(&item).unwrap(),
            if cancel { b"old" } else { b"new" }
        );
        assert_eq!(fs::read_dir(&dst).unwrap().count(), 1);
    }
}

#[test]
fn console_interrupt_discards_unpublished_file() {
    use std::os::windows::process::CommandExt;
    use std::process::Stdio;
    use std::time::Instant;
    use windows_sys::Win32::System::Console::{
        GenerateConsoleCtrlEvent, GetConsoleProcessList, SetConsoleCtrlHandler, CTRL_BREAK_EVENT,
        CTRL_C_EVENT,
    };
    use windows_sys::Win32::System::Threading::CREATE_NEW_CONSOLE;

    // Ctrl+C cannot be targeted at an individual process group. Run the
    // sender and sy together in a private console, never the test runner's.
    const CHILD: &str = "SY_TEST_PRIVATE_CONSOLE";
    if std::env::var_os(CHILD).is_none() {
        let output = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "console_interrupt_discards_unpublished_file",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .creation_flags(CREATE_NEW_CONSOLE)
            .output()
            .unwrap();
        assert!(
            output.status.success() && String::from_utf8_lossy(&output.stdout).contains("1 passed"),
            "{output:?}"
        );
        return;
    }

    unsafe extern "system" fn consume(event: u32) -> i32 {
        i32::from(matches!(event, CTRL_C_EVENT | CTRL_BREAK_EVENT))
    }
    // SAFETY: the helper owns this console. Its static handler isn't inherited
    // by sy, unlike the ignore-Ctrl+C setting, which we clear before spawn.
    unsafe {
        assert_ne!(SetConsoleCtrlHandler(None, 0), 0);
        assert_ne!(SetConsoleCtrlHandler(Some(consume), 1), 0);
    }
    for event in [CTRL_C_EVENT, CTRL_BREAK_EVENT] {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("src");
        let dst = tmp.path().join("dst");
        fs::create_dir(&src).unwrap();
        fs::create_dir(&dst).unwrap();
        fs::write(src.join("a"), b"published").unwrap();
        fs::write(dst.join("b"), b"previous").unwrap();
        // Zero chunks keep the copy in progress without writing a large payload.
        File::create(src.join("b"))
            .unwrap()
            .set_len(1 << 30)
            .unwrap();
        let mut child = Command::new(env!("CARGO_BIN_EXE_sy"))
            .arg("-t")
            .arg(src.join(""))
            .arg(&dst)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(30);
        let mut sent = false;
        while child.try_wait().unwrap().is_none() {
            if Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                panic!("event {event}: sy did not exit; sent={sent}");
            }
            if !sent
                && dst.join("a").exists()
                && fs::read_dir(&dst).unwrap().any(|entry| {
                    entry
                        .unwrap()
                        .file_name()
                        .to_string_lossy()
                        .starts_with(".sy-stage-")
                })
            {
                let mut pids = [0; 2];
                // SAFETY: pids holds exactly two writable process IDs. Do not
                // broadcast unless the console has only the helper and sy.
                let count = unsafe { GetConsoleProcessList(pids.as_mut_ptr(), 2) };
                if count != 2 || !pids.contains(&std::process::id()) || !pids.contains(&child.id())
                {
                    let _ = child.kill();
                    let _ = child.wait();
                    panic!("expected a private two-process console, got {count}: {pids:?}");
                }
                // SAFETY: the event is a valid control code for this private console.
                assert_ne!(
                    unsafe { GenerateConsoleCtrlEvent(event, 0) },
                    0,
                    "{}",
                    std::io::Error::last_os_error()
                );
                sent = true;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        let output = child.wait_with_output().unwrap();
        assert!(sent, "event {event}: missed active stage: {output:?}");
        assert_eq!(output.status.code(), Some(1), "{output:?}");
        assert!(
            String::from_utf8_lossy(&output.stderr).contains("cancelled"),
            "{output:?}"
        );
        assert_eq!(fs::read(dst.join("a")).unwrap(), b"published");
        assert_eq!(fs::metadata(dst.join("b")).unwrap().len(), 8);
        assert_eq!(fs::read(dst.join("b")).unwrap(), b"previous");
        assert_eq!(fs::read_dir(&dst).unwrap().count(), 2);
    }
}

fn spelling_change(source: &str, old: &str) {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("src");
    let dst = tmp.path().join("dst");
    fs::create_dir_all(src.join("Folder")).unwrap();
    fs::create_dir_all(dst.join("Folder")).unwrap();
    fs::write(src.join("Folder").join(source), b"same").unwrap();
    fs::write(dst.join("Folder").join(old), b"same").unwrap();
    let names = |dir: &Path| {
        fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect::<Vec<_>>()
    };
    // Verify the fixture volume itself considers these names aliases.
    assert!(dst.join("Folder").join(source).exists());
    run(&src.join(""), &dst, &["--dry-run", "--size-only"], true);
    assert_eq!(names(&dst.join("Folder")), [old]);
    let out = run(&src.join(""), &dst, &["--size-only"], true);
    assert!(out.contains("0 bytes"), "{out}");
    assert_eq!(names(&dst.join("Folder")), [source]);
    fs::rename(dst.join("Folder"), dst.join("folder")).unwrap();
    assert_eq!(names(&dst), ["folder"]);
    run(&src.join(""), &dst, &["--size-only"], true);
    assert_eq!(names(&dst), ["Folder"]);
    assert!(run(&src.join(""), &dst, &["--size-only"], true).contains("1 skipped"));
}

#[test]
fn explicit_file_name_respects_skip_policy_and_spelling() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("original");
    let dst = tmp.path().join("dst");
    fs::create_dir(&dst).unwrap();
    fs::write(&src, b"same").unwrap();
    fs::write(dst.join("old"), b"same").unwrap();
    let spelling = || {
        fs::read_dir(&dst)
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .file_name()
    };
    run(&src, &dst.join("OLD"), &["--ignore-existing"], true);
    assert_eq!(spelling(), "old");
    let output = run(&src, &dst.join("OLD"), &["--size-only"], true);
    assert!(
        output.contains("1 updated") && output.contains("0 bytes"),
        "{output}"
    );
    assert_eq!(spelling(), "OLD");
}

#[test]
fn case_only_rename() {
    spelling_change("Report.txt", "report.txt");
}

#[test]
fn unicode_alias_uses_ntfs_case_mapping() {
    spelling_change("É.txt", "é.txt");
}

#[test]
fn unicode_lowercase_is_not_a_volume_key() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("src");
    let dst = tmp.path().join("dst");
    fs::create_dir(&src).unwrap();
    fs::create_dir(&dst).unwrap();
    // Kelvin sign and ASCII K have the same Unicode lowercase. Let the
    // volume determine whether the two spellings name distinct files.
    fs::write(src.join("K.txt"), b"kelvin").unwrap();
    fs::write(dst.join("K.txt"), b"ascii").unwrap();
    let aliases = dst.join("K.txt").exists();
    run(&src.join(""), &dst, &["-t"], true);
    assert_eq!(fs::read(dst.join("K.txt")).unwrap(), b"kelvin");
    if !aliases {
        assert_eq!(fs::read(dst.join("K.txt")).unwrap(), b"ascii");
    }
    assert!(run(&src.join(""), &dst, &["-t"], true).contains("1 skipped"));
}

#[test]
fn excluded_entries_need_not_be_copyable() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("src");
    let dst = tmp.path().join("dst");
    let outside = tmp.path().join("outside");
    fs::create_dir(&outside).unwrap();
    for dir in [&src, &dst] {
        fs::create_dir(dir).unwrap();
        fs::write(dir.join("download"), b"data").unwrap();
        fs::write(dir.join("download:extra"), b"private").unwrap();
        assert!(Command::new("cmd.exe")
            .args(["/d", "/c", "mklink", "/J"])
            .arg(dir.join("linked"))
            .arg(&outside)
            .status()
            .unwrap()
            .success());
    }
    fs::write(src.join("keep"), b"wanted").unwrap();
    run(
        &src.join(""),
        &dst,
        &["--exclude", "linked/", "--exclude", "download"],
        true,
    );
    assert_eq!(fs::read(dst.join("keep")).unwrap(), b"wanted");
    assert_eq!(fs::read(dst.join("download:extra")).unwrap(), b"private");
    assert!(fs::read_dir(outside).unwrap().next().is_none());
    run(&src.join(""), &dst, &["--exclude", "download"], false);
    run(&src.join(""), &dst, &["--exclude", "linked/"], false);
}

#[test]
fn dos_alias_cannot_replace_the_long_name() {
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    use windows_sys::Win32::Storage::FileSystem::GetShortPathNameW;
    let tmp = tempfile::tempdir().unwrap();
    let dst = tmp.path().join("dst");
    let src = tmp.path().join("src");
    fs::create_dir(&dst).unwrap();
    fs::create_dir(&src).unwrap();
    let long = dst.join("long destination filename.txt");
    fs::write(&long, b"original").unwrap();
    let name: Vec<_> = long.as_os_str().encode_wide().chain([0]).collect();
    let mut buffer = vec![0u16; 32768];
    // SAFETY: input is NUL-terminated, output holds the stated number of units.
    let len = unsafe { GetShortPathNameW(name.as_ptr(), buffer.as_mut_ptr(), buffer.len() as u32) }
        as usize;
    assert!(
        len > 0 && len < buffer.len(),
        "{}",
        std::io::Error::last_os_error()
    );
    let short = std::path::PathBuf::from(std::ffi::OsString::from_wide(&buffer[..len]));
    let alias = short.file_name().unwrap();
    if Some(alias) == long.file_name() {
        assert!(
            std::env::var_os("SY_REQUIRE_SHORT_NAME").is_none(),
            "fixture has no 8.3 alias"
        );
        eprintln!("no 8.3 aliases on fixture volume");
        return;
    }
    println!("NTFS short name: {alias:?}");
    assert_eq!(fs::read(dst.join(alias)).unwrap(), b"original");
    fs::write(src.join(alias), b"must not replace").unwrap();
    for flags in [&["--dry-run"][..], &[][..]] {
        run(&src.join(""), &dst, flags, false);
        run(&src.join(alias), &dst.join(alias), flags, false);
    }
    assert_eq!(fs::read(&long).unwrap(), b"original");
    assert_eq!(fs::read_dir(&dst).unwrap().count(), 1);
}

#[test]
fn copy_between_ntfs_volumes() {
    let Some(other) = std::env::var_os("SY_SECOND_VOLUME_DIR") else {
        eprintln!("set SY_SECOND_VOLUME_DIR to a directory on a second NTFS drive");
        return;
    };
    let src = tempfile::tempdir().unwrap();
    let dst = tempfile::tempdir_in(other).unwrap();
    assert_ne!(
        src.path().components().next(),
        dst.path().components().next()
    );
    println!("NTFS cross-volume: {:?} -> {:?}", src.path(), dst.path());
    let names = ["z.txt", "A.txt", "Ω.txt", "B.txt", "a2.txt"];
    for name in names {
        fs::write(src.path().join(name), name).unwrap();
    }
    for flags in [&["-t", "--dry-run"][..], &["-t"][..]] {
        let out = run(&src.path().join(""), dst.path(), flags, true);
        assert!(out.contains("5 created"), "{out}");
        if flags.len() == 2 {
            assert_eq!(fs::read_dir(dst.path()).unwrap().count(), 0);
        }
    }
    for name in names {
        assert_eq!(fs::read(dst.path().join(name)).unwrap(), name.as_bytes());
    }
    assert!(run(&src.path().join(""), dst.path(), &["-t"], true).contains("5 skipped"));
}

// Exceeds both the 32,768-entry sort run and the 1,024-entry replay window.
const WIDE: u32 = 33_017;

#[test]
fn wide_listing_round_trips_spilled_names_and_versions() {
    let src = tempfile::tempdir().unwrap();
    let dst = match std::env::var_os("SY_SECOND_VOLUME_DIR") {
        Some(root) => tempfile::tempdir_in(root),
        None => tempfile::tempdir(),
    }
    .unwrap();
    let scratch = tempfile::tempdir().unwrap();
    let name = |i: u32| format!("{i:05}-測試-🪟.bin");
    for i in (0..WIDE).rev() {
        fs::write(src.path().join(name(i)), i.to_le_bytes()).unwrap();
    }
    let sync = || {
        let output = Command::new(env!("CARGO_BIN_EXE_sy"))
            .env("TMP", scratch.path())
            .env("TEMP", scratch.path())
            .arg("-t")
            .arg(src.path().join(""))
            .arg(dst.path())
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        assert!(
            fs::read_dir(scratch.path()).unwrap().next().is_none(),
            "spill file left behind"
        );
        String::from_utf8(output.stdout).unwrap()
    };
    let fresh = sync();
    assert!(fresh.starts_with(&format!("{WIDE} created,")), "{fresh}");
    let repeat = sync();
    assert!(
        repeat.contains(&format!(", {WIDE} skipped,")) && repeat.contains(", 0 bytes,"),
        "{repeat}"
    );
    let edited = [0, 1023, 1024, 16384, 32767, 32768, WIDE - 1];
    for i in edited {
        fs::write(src.path().join(name(i)), b"changed").unwrap();
    }
    let update = sync();
    assert!(
        update.starts_with("0 created, 7 updated, 33010 skipped,")
            && update.contains(", 49 bytes,"),
        "{update}"
    );
    assert_eq!(fs::read_dir(dst.path()).unwrap().count(), WIDE as usize);
    for i in 0..WIDE {
        let path = dst.path().join(name(i));
        let original = i.to_le_bytes();
        let expected: &[u8] = if edited.contains(&i) {
            b"changed"
        } else {
            &original
        };
        assert_eq!(fs::read(&path).unwrap(), expected, "{path:?}");
        assert_eq!(
            fs::metadata(&path).unwrap().modified().unwrap(),
            fs::metadata(src.path().join(name(i)))
                .unwrap()
                .modified()
                .unwrap(),
            "{path:?}"
        );
    }
}

#[test]
fn foreign_sibling_aliases_fail_before_publication() {
    use sy::engine::{self, LocalAccess, Observed, Options, SourceAccess, SourceInput, SyncError};
    // Model a foreign namespace where both spellings are real entries.
    struct Foreign(LocalAccess);
    impl SourceAccess for Foreign {
        fn list_dir(&mut self, rel: &Path) -> Result<Vec<Observed>, SyncError> {
            let mut files = self.0.list_dir(rel)?;
            let mut alias = files.last().unwrap().clone();
            // Split the pair between separate sort runs. Neither the first
            // run nor the tail can detect the collision in isolation.
            for i in 0..WIDE {
                let mut sibling = alias.clone();
                sibling.name = format!("S{i:05}").into();
                files.push(sibling);
            }
            alias.name = "report".into();
            files.push(alias);
            Ok(files)
        }
        fn observe(&mut self, rel: &Path) -> Result<Option<Observed>, SyncError> {
            let mut obs = self.0.observe(rel)?.unwrap();
            obs.identity = None;
            Ok(Some(obs))
        }
        fn read_link(&mut self, rel: &Path) -> Result<std::path::PathBuf, SyncError> {
            self.0.read_link(rel)
        }
        fn open_file(
            &mut self,
            rel: &Path,
            observed: &Observed,
        ) -> Result<Box<dyn SourceInput>, SyncError> {
            self.0.open_file(rel, observed)
        }
    }
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("src");
    let dst = tmp.path().join("dst");
    fs::create_dir(&src).unwrap();
    fs::create_dir(&dst).unwrap();
    fs::write(src.join("AAA"), b"earlier sibling").unwrap();
    fs::write(src.join("Report"), b"original").unwrap();
    for dry_run in [true, false] {
        let result = engine::run_remote(
            &mut Foreign(LocalAccess::new(&src, false)),
            &dst,
            None,
            Options {
                dry_run,
                ..Options::default()
            },
        );
        assert!(
            result
                .error
                .is_some_and(|e| e.to_string().contains("collide")),
            "accepted colliding siblings"
        );
        assert!(fs::read_dir(&dst).unwrap().next().is_none());
    }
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
    run(&src.join(""), &link.join("child"), &["--dry-run"], false);
    run(&src.join(""), &link.join("child"), &[], false);
    assert_eq!(fs::read_dir(&outside).unwrap().count(), 0);
    let dst = tmp.path().join("dst");
    for flag in ["-a", "-p", "--delete", "--remove-source-files"] {
        run(&src, &dst, &[flag], false);
        assert!(!dst.exists());
    }
}
