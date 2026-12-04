//! Real OpenSSH CLI tests against a Linux peer with coreutils and a current sy.
//!
//! Set SY_TEST_SSH_HOST, SY_TEST_SSH_ROOT (an owned remote scratch directory),
//! and SY_TEST_SSH_SHA256 (the expected remote PATH binary's SHA-256).
//! Run: cargo test --test sync_ssh test_ssh_ -- --ignored --test-threads=1
//! No alias, installation, SSH configuration or existing remote directory is changed.

#![cfg(unix)]

use serde_json::Value;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::Path;
use std::process::{Command, Output};
use tempfile::TempDir;

fn nul_names(bytes: &[u8]) -> Vec<String> {
    let mut names: Vec<_> = bytes
        .split(|b| *b == 0)
        .filter(|name| !name.is_empty())
        .map(|name| String::from_utf8(name.to_vec()).unwrap())
        .collect();
    names.sort();
    names
}

fn quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

struct Peer {
    host: String,
    base: String,
    sha256: String,
}

impl Peer {
    fn validate(host: String, base: String, sha256: String) -> Result<Self, &'static str> {
        if host.is_empty()
            || host.starts_with('-')
            || host
                .rsplit('@')
                .next()
                .is_none_or(|host| host.is_empty() || host.starts_with('-'))
            || !host
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b".-_@".contains(&b))
            || host.matches('@').count() > 1
            || host
                .split_once('@')
                .is_some_and(|(user, _)| user.is_empty())
        {
            return Err("SY_TEST_SSH_HOST must be an SSH alias, optionally user@alias");
        }
        let base = base.trim_end_matches('/').to_owned();
        if !Path::new(&base).is_absolute()
            || !Path::new(&base)
                .components()
                .any(|part| matches!(part, std::path::Component::Normal(_)))
            || base.chars().any(char::is_control)
            || Path::new(&base)
                .components()
                .any(|part| matches!(part, std::path::Component::ParentDir))
        {
            return Err("SY_TEST_SSH_ROOT must name an absolute owned scratch directory, not /");
        }
        if sha256.len() != 64 || !sha256.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err("SY_TEST_SSH_SHA256 must identify the intended remote candidate binary");
        }
        Ok(Self {
            host,
            base,
            sha256: sha256.to_ascii_lowercase(),
        })
    }

    fn configured() -> Self {
        let required = |key| {
            std::env::var(key).unwrap_or_else(|_| panic!("set {key} before running real SSH tests"))
        };
        Self::validate(
            required("SY_TEST_SSH_HOST"),
            required("SY_TEST_SSH_ROOT"),
            required("SY_TEST_SSH_SHA256"),
        )
        .expect("invalid SSH qualification configuration")
    }

    fn login_command(&self, script: &str) -> Command {
        let mut command = Command::new("ssh");
        command.args([
            "-o",
            "BatchMode=yes",
            "-o",
            "StrictHostKeyChecking=yes",
            "-o",
            "ConnectTimeout=10",
            "-o",
            "ServerAliveInterval=5",
            "-o",
            "ServerAliveCountMax=2",
            "--",
            &self.host,
            script,
        ]);
        command
    }

    fn command(&self, script: &str) -> Command {
        self.login_command(&format!("/bin/sh -c {}", quote(script)))
    }

    fn checked(&self, script: &str) -> Vec<u8> {
        let output = self.command(script).output().expect("launch real OpenSSH");
        assert!(
            output.status.success(),
            "SSH command failed: {script}\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
        output.stdout
    }

    fn verify_binary(&self) {
        // Resolve through the same account shell as `sy __serve`, not a sh
        // subprocess with potentially different PATH or function definitions.
        let output = self
            .login_command("type sy | head -n1; command -v sy")
            .output()
            .expect("inspect remote account-shell resolution");
        assert!(
            output.status.success(),
            "remote account-shell resolution failed ({}): {}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
        let program = account_binary(&output.stdout)
            .expect("remote sy must resolve directly to an external PATH binary");
        let version = self
            .login_command("sy --version")
            .output()
            .expect("check remote sy version");
        assert!(
            version.status.success(),
            "remote version probe failed ({}): {}",
            version.status,
            String::from_utf8_lossy(&version.stderr)
        );
        assert_eq!(
            std::str::from_utf8(&version.stdout).expect("remote version is UTF-8"),
            concat!("sy ", env!("CARGO_PKG_VERSION"), "\n"),
            "remote PATH must contain this sy version before any fixture is created"
        );
        let output = self.checked(&format!("sha256sum -- {}", quote(program)));
        let text = std::str::from_utf8(&output).expect("remote binary identity is UTF-8");
        let mut lines = text.lines();
        assert_eq!(
            lines
                .next()
                .and_then(|line| line.split_ascii_whitespace().next()),
            Some(self.sha256.as_str()),
            "remote PATH sy is not the intended candidate"
        );
        assert!(
            lines.next().is_none(),
            "unexpected remote binary identity output"
        );
    }
}

fn account_binary(output: &[u8]) -> Result<&str, &'static str> {
    let text = std::str::from_utf8(output).map_err(|_| "non-UTF-8 account-shell output")?;
    let mut lines = text.lines();
    let kind = lines.next().ok_or("missing executable kind")?;
    let path = lines.next().ok_or("missing executable path")?;
    if lines.next().is_some()
        || !Path::new(path).is_absolute()
        || path.chars().any(char::is_control)
        || kind != format!("sy is {path}")
    {
        return Err("unexpected account-shell function, alias or executable path");
    }
    Ok(path)
}

fn created_root(base: &str, output: &[u8]) -> Result<String, &'static str> {
    let text = std::str::from_utf8(output).map_err(|_| "non-UTF-8 mktemp output")?;
    let root = text.strip_suffix('\n').ok_or("missing mktemp terminator")?;
    let prefix = format!("{base}/sy-ssh-");
    let suffix = root
        .strip_prefix(&prefix)
        .ok_or("mktemp escaped the selected scratch directory")?;
    if suffix.len() != 12 || !suffix.bytes().all(|b| b.is_ascii_alphanumeric()) {
        return Err("unexpected mktemp directory name");
    }
    Ok(root.to_owned())
}

struct Remote {
    peer: Peer,
    root: String,
}

impl Remote {
    fn create() -> Self {
        let peer = Peer::configured();
        peer.verify_binary();
        let output = peer.checked(&format!(
            "mktemp -d -- {}",
            quote(&format!("{}/sy-ssh-XXXXXXXXXXXX", peer.base))
        ));
        let root =
            created_root(&peer.base, &output).expect("validate newly created remote directory");
        eprintln!("owned SSH fixture: {}:{root}", peer.host);
        Self { peer, root }
    }

    fn path(&self, name: &str) -> String {
        assert!(Path::new(name)
            .components()
            .all(|part| matches!(part, std::path::Component::Normal(_))));
        if name.is_empty() {
            format!("{}/destination", self.root)
        } else {
            format!("{}/destination/{name}", self.root)
        }
    }

    fn endpoint(&self) -> String {
        format!("{}:{}/", self.peer.host, self.path(""))
    }

    fn read(&self, name: &str) -> Vec<u8> {
        self.peer
            .checked(&format!("cat -- {}", quote(&self.path(name))))
    }

    fn names(&self) -> Vec<String> {
        let bytes = self.peer.checked(&format!(
            "find {} -mindepth 1 -maxdepth 1 -printf '%f\\0'",
            quote(&self.path(""))
        ));
        nul_names(&bytes)
    }

    fn descendants(&self) -> Vec<String> {
        nul_names(&self.peer.checked(&format!(
            "find {} -mindepth 1 -printf '%P\\0'",
            quote(&self.root)
        )))
    }

    fn assert_regular(&self, name: &str) {
        assert_eq!(
            self.peer.checked(&format!(
                "LC_ALL=C stat -c '%F' -- {}",
                quote(&self.path(name))
            )),
            b"regular file\n"
        );
    }

    fn file_stamp(&self, name: &str) -> Vec<u8> {
        self.peer.checked(&format!(
            "LC_ALL=C stat -c '%d:%i:%h:%f:%s:%y:%z' -- {}",
            quote(&self.path(name))
        ))
    }

    fn finish(self) -> Result<(), String> {
        let output = self
            .peer
            .command(&format!("rm -rf -- {}", quote(&self.root)))
            .output()
            .map_err(|error| format!("cleanup {}:{}: {error}", self.peer.host, self.root))?;
        if output.status.success() {
            Ok(())
        } else {
            Err(format!(
                "cleanup {}:{} failed: {}",
                self.peer.host,
                self.root,
                String::from_utf8_lossy(&output.stderr)
            ))
        }
    }
}

// Cleanup is explicit and joined, including on assertion failure. No SSH work
// runs in Drop and no guessed PID path is ever pruned before fixture creation.
fn with_remote(test: impl FnOnce(&Remote)) {
    let remote = Remote::create();
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| test(&remote)));
    let cleanup = remote.finish();
    match result {
        Ok(()) => cleanup.expect("remove the owned SSH fixture"),
        Err(panic) => {
            if let Err(error) = cleanup {
                eprintln!("{error}");
            }
            std::panic::resume_unwind(panic);
        }
    }
}

fn sy(source: &str, destination: &str, options: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_sy"))
        .args(["--json", "--contimeout", "10", source, destination])
        .args(options)
        .output()
        .expect("run real sy CLI")
}

fn summary(output: Output) -> Value {
    assert!(
        output.status.success(),
        "sy failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let record: Value = serde_json::from_slice(
        output
            .stdout
            .split(|b| *b == b'\n')
            .rfind(|line| !line.is_empty())
            .expect("CLI summary"),
    )
    .unwrap();
    assert_eq!(record["type"], "summary");
    record
}

fn local_source() -> TempDir {
    TempDir::new().unwrap()
}

fn push(source: &Path, remote: &Remote, options: &[&str]) -> Value {
    summary(sy(
        &format!("{}/", source.display()),
        &remote.endpoint(),
        options,
    ))
}

fn change_mtime(path: &Path) {
    let metadata = std::fs::metadata(path).unwrap();
    let old = filetime::FileTime::from_last_modification_time(&metadata);
    filetime::set_file_mtime(
        path,
        filetime::FileTime::from_unix_time(old.unix_seconds() + 2, old.nanoseconds()),
    )
    .unwrap();
}

#[test]
fn ssh_fixture_configuration_and_created_names_fail_closed() {
    let digest = "a".repeat(64);
    assert!(Peer::validate(
        "user@desktop".into(),
        "/tmp/owned path/".into(),
        digest.clone()
    )
    .is_ok());
    for host in [
        "",
        "-F",
        "@desktop",
        "user@-F",
        "a@b@c",
        "a b",
        "host;echo",
        "host\n",
    ] {
        assert!(Peer::validate(host.into(), "/tmp/owned".into(), digest.clone()).is_err());
    }
    for root in [
        "",
        "/",
        "/.",
        "/././",
        "relative",
        "/tmp/../elsewhere",
        "/tmp/owned\n",
    ] {
        assert!(Peer::validate("desktop".into(), root.into(), digest.clone()).is_err());
    }
    for hash in ["", "abc", &"g".repeat(64)] {
        assert!(Peer::validate("desktop".into(), "/tmp/owned".into(), hash.into()).is_err());
    }
    assert_eq!(
        created_root("/tmp/owned path", b"/tmp/owned path/sy-ssh-A1b2C3d4E5f6\n").unwrap(),
        "/tmp/owned path/sy-ssh-A1b2C3d4E5f6"
    );
    for output in [
        b"/tmp/elsewhere/sy-ssh-A1b2C3d4E5f6\n".as_slice(),
        b"/tmp/owned path/sy-ssh-old\n",
        b"/tmp/owned path/sy-ssh-A1b2C3d4E5f6/child\n",
        b"/tmp/owned path/sy-ssh-A1b2C3d4E5f6\nextra\n",
    ] {
        assert!(created_root("/tmp/owned path", output).is_err());
    }
}

#[test]
fn ssh_fixture_account_shell_must_select_the_hashed_executable() {
    assert_eq!(
        account_binary(b"sy is /opt/sy\n/opt/sy\n").unwrap(),
        "/opt/sy"
    );
    for output in [
        b"sy is a function with definition\n/opt/sy\n".as_slice(),
        b"sy is an alias for other\n/opt/sy\n",
        b"sy is /other\n/opt/sy\n",
        b"sy is bin/sy\nbin/sy\n",
        b"banner\nsy is /opt/sy\n/opt/sy\n",
    ] {
        assert!(account_binary(output).is_err());
    }
}

#[test]
fn ssh_fixture_shell_arguments_are_literal() {
    for value in ["", "plain", "a b", "quote'and\"double", "$(exit 19);*\\\n"] {
        let output = Command::new("/bin/sh")
            .args(["-c", &format!("printf %s {}", quote(value))])
            .output()
            .unwrap();
        assert!(output.status.success());
        assert_eq!(output.stdout, value.as_bytes());
    }
}

fn local_file_stamp(path: &Path) -> (u64, u64, u64, u32, u64, i64, i64, i64, i64) {
    let stat = std::fs::symlink_metadata(path).unwrap();
    (
        stat.dev(),
        stat.ino(),
        stat.nlink(),
        stat.mode(),
        stat.size(),
        stat.mtime(),
        stat.mtime_nsec(),
        stat.ctime(),
        stat.ctime_nsec(),
    )
}

#[test]
#[ignore = "requires explicit SSH host, owned scratch root and candidate SHA-256"]
fn test_ssh_remove_source_hardlinks_keeps_unselected_alias() {
    with_remote(|remote| {
        let source = local_source();
        let outside = TempDir::new().unwrap();
        let retained = outside.path().join("unselected");
        std::fs::write(source.path().join("a"), b"SOURCE").unwrap();
        std::fs::hard_link(source.path().join("a"), source.path().join("b")).unwrap();
        std::fs::hard_link(source.path().join("a"), &retained).unwrap();
        let before = std::fs::metadata(&retained).unwrap();
        assert_eq!(before.nlink(), 3);

        push(source.path(), remote, &["-aH", "--remove-source-files"]);

        assert!(source.path().is_dir());
        assert_eq!(std::fs::read_dir(source.path()).unwrap().count(), 0);
        assert_eq!(std::fs::read(&retained).unwrap(), b"SOURCE");
        let after = std::fs::metadata(&retained).unwrap();
        assert_eq!(after.nlink(), 1);
        assert_eq!(
            (
                after.dev(),
                after.ino(),
                after.mode(),
                after.len(),
                after.mtime(),
                after.mtime_nsec()
            ),
            (
                before.dev(),
                before.ino(),
                before.mode(),
                before.len(),
                before.mtime(),
                before.mtime_nsec()
            )
        );
        remote.assert_regular("a");
        remote.assert_regular("b");
        assert_eq!(remote.read("a"), b"SOURCE");
        assert_eq!(remote.read("b"), b"SOURCE");
        let identities = remote.peer.checked(&format!(
            "stat -c '%d:%i:%h' -- {} {}",
            quote(&remote.path("a")),
            quote(&remote.path("b"))
        ));
        let text = std::str::from_utf8(&identities).unwrap();
        let records: Vec<_> = text.lines().collect();
        assert_eq!(records.len(), 2);
        assert_eq!(records[0], records[1]);
        assert!(records[0].ends_with(":2"));
        assert_eq!(
            remote.descendants(),
            ["destination", "destination/a", "destination/b"]
        );
    });
}

#[test]
#[ignore = "requires explicit SSH host, owned scratch root and candidate SHA-256"]
fn test_ssh_preflight_refusal_retains_all_source_aliases() {
    with_remote(|remote| {
        let source = local_source();
        std::fs::write(source.path().join("a"), b"SOURCE").unwrap();
        std::fs::hard_link(source.path().join("a"), source.path().join("b")).unwrap();
        let before = local_file_stamp(&source.path().join("a"));
        remote.peer.checked(&format!(
            "mkdir -p -- {} && printf %s keeper > {}",
            quote(&remote.path("b")),
            quote(&remote.path("b/keeper"))
        ));
        let keeper = remote.file_stamp("b/keeper");

        let output = sy(
            &format!("{}/", source.path().display()),
            &remote.endpoint(),
            &["-aH", "--remove-source-files"],
        );

        assert!(!output.status.success());
        let error = String::from_utf8_lossy(&output.stderr);
        assert!(
            error.contains("non-empty directory") && error.contains("--delete"),
            "{error}"
        );
        for name in ["a", "b"] {
            assert_eq!(local_file_stamp(&source.path().join(name)), before);
            assert_eq!(std::fs::read(source.path().join(name)).unwrap(), b"SOURCE");
        }
        assert_eq!(remote.file_stamp("b/keeper"), keeper);
        assert_eq!(remote.read("b/keeper"), b"keeper");
        let descendants = remote.descendants();
        let mut expected = vec!["destination", "destination/b", "destination/b/keeper"];
        if descendants.iter().any(|name| name == "destination/a") {
            remote.assert_regular("a");
            assert_eq!(remote.read("a"), b"SOURCE");
            expected.push("destination/a");
            expected.sort();
        }
        assert_eq!(descendants, expected);
    });
}

#[test]
#[ignore = "requires explicit SSH host, owned scratch root and candidate SHA-256"]
fn test_ssh_followed_removal_retires_selected_link_not_referent() {
    with_remote(|remote| {
        let source = local_source();
        let referent = source.path().join("referent");
        let selected = source.path().join("selected");
        std::fs::write(&referent, b"actual SOURCE input").unwrap();
        std::os::unix::fs::symlink("referent", &selected).unwrap();
        let before = local_file_stamp(&referent);
        remote
            .peer
            .checked(&format!("mkdir -- {}", quote(&remote.path(""))));

        summary(sy(
            selected.to_str().unwrap(),
            &format!("{}:{}", remote.peer.host, remote.path("copy")),
            &["-a", "--copy-links", "--remove-source-files"],
        ));

        assert_eq!(
            std::fs::symlink_metadata(&selected).unwrap_err().kind(),
            std::io::ErrorKind::NotFound
        );
        assert_eq!(local_file_stamp(&referent), before);
        assert_eq!(std::fs::read(&referent).unwrap(), b"actual SOURCE input");
        remote.assert_regular("copy");
        assert_eq!(remote.read("copy"), b"actual SOURCE input");
        assert_eq!(remote.descendants(), ["destination", "destination/copy"]);
    });
}

#[test]
#[ignore = "requires explicit SSH host, owned scratch root and candidate SHA-256"]
fn test_ssh_checksum_verified_existing_file_can_be_removed_without_transfer() {
    with_remote(|remote| {
        let source = local_source();
        let file = source.path().join("file");
        std::fs::write(&file, b"SOURCE").unwrap();
        push(source.path(), remote, &["-a"]);
        remote.assert_regular("file");
        let before = remote.file_stamp("file");

        // Quick equality alone is not removal eligibility.
        let result = push(
            source.path(),
            remote,
            &["-a", "--checksum", "--remove-source-files"],
        );

        assert_eq!(result["bytes_transferred"], 0);
        assert_eq!(
            std::fs::symlink_metadata(&file).unwrap_err().kind(),
            std::io::ErrorKind::NotFound
        );
        assert!(source.path().is_dir());
        assert_eq!(remote.file_stamp("file"), before);
        assert_eq!(remote.read("file"), b"SOURCE");
        assert_eq!(remote.descendants(), ["destination", "destination/file"]);
    });
}

#[test]
#[ignore = "requires explicit SSH host, owned scratch root and candidate SHA-256"]
fn test_ssh_quick_equal_unequal_bytes_do_not_authorize_source_removal() {
    with_remote(|remote| {
        let source = local_source();
        let file = source.path().join("file");
        std::fs::write(&file, b"SOURCE").unwrap();
        let metadata = std::fs::metadata(&file).unwrap();
        let mode = metadata.mode() & 0o7777;
        let timestamp = format!("{}.{:09}", metadata.mtime(), metadata.mtime_nsec());
        let actual = remote.peer.checked(&format!(
            "mkdir -- {} && printf %s OLDOLD > {} && chmod -- {mode:o} {} && touch -m -d {} -- {} && stat -c '%s %a' -- {} && date -r {} '+%s.%N'",
            quote(&remote.path("")), quote(&remote.path("file")), quote(&remote.path("file")),
            quote(&format!("@{timestamp}")), quote(&remote.path("file")), quote(&remote.path("file")), quote(&remote.path("file"))
        ));
        assert_eq!(actual, format!("6 {mode:o}\n{timestamp}\n").as_bytes());
        let source_before = local_file_stamp(&file);
        remote.assert_regular("file");
        let old_before = remote.file_stamp("file");

        // This is unverified quick equality, not a removal-verifier mismatch.
        let result = push(source.path(), remote, &["-a", "--remove-source-files"]);

        assert_eq!(result["bytes_transferred"], 0);
        assert_eq!(local_file_stamp(&file), source_before);
        assert_eq!(std::fs::read(&file).unwrap(), b"SOURCE");
        assert_eq!(remote.file_stamp("file"), old_before);
        assert_eq!(remote.read("file"), b"OLDOLD");
        assert_eq!(remote.descendants(), ["destination", "destination/file"]);
    });
}

#[test]
#[ignore = "requires explicit SSH host, owned scratch root and candidate SHA-256"]
fn test_ssh_push_single_file() {
    with_remote(|remote| {
        let source = local_source();
        std::fs::write(source.path().join("file.txt"), b"hello world").unwrap();
        push(source.path(), remote, &["-a"]);
        assert_eq!(remote.read("file.txt"), b"hello world");
    });
}

#[test]
#[ignore = "requires explicit SSH host, owned scratch root and candidate SHA-256"]
fn test_ssh_push_directory() {
    with_remote(|remote| {
        let source = local_source();
        std::fs::create_dir(source.path().join("subdir")).unwrap();
        std::fs::write(source.path().join("file1.txt"), b"file1").unwrap();
        std::fs::write(source.path().join("subdir/file2.txt"), b"file2").unwrap();
        push(source.path(), remote, &["-a"]);
        assert_eq!(remote.read("file1.txt"), b"file1");
        assert_eq!(remote.read("subdir/file2.txt"), b"file2");
    });
}

#[test]
#[ignore = "requires explicit SSH host, owned scratch root and candidate SHA-256"]
fn test_ssh_pull() {
    with_remote(|remote| {
        remote.peer.checked(&format!(
            "mkdir -- {} && printf %s 'remote file' > {}",
            quote(&remote.path("")),
            quote(&remote.path("file.txt"))
        ));
        let destination = TempDir::new().unwrap();
        summary(sy(
            &remote.endpoint(),
            &format!("{}/", destination.path().display()),
            &["-a"],
        ));
        assert_eq!(
            std::fs::read(destination.path().join("file.txt")).unwrap(),
            b"remote file"
        );
    });
}

#[test]
#[ignore = "requires explicit SSH host, owned scratch root and candidate SHA-256"]
fn test_ssh_incremental() {
    with_remote(|remote| {
        let source = local_source();
        std::fs::write(source.path().join("file1.txt"), b"original").unwrap();
        std::fs::write(source.path().join("file2.txt"), b"unchanged").unwrap();
        push(source.path(), remote, &["-a"]);
        std::fs::write(source.path().join("file1.txt"), b"modified").unwrap();
        change_mtime(&source.path().join("file1.txt"));
        let result = push(source.path(), remote, &["-a"]);
        assert_eq!(result["files_updated"], 1);
        assert_eq!(result["files_created"], 0);
        assert_eq!(remote.read("file1.txt"), b"modified");
        assert_eq!(remote.read("file2.txt"), b"unchanged");
    });
}

#[test]
#[ignore = "requires explicit SSH host, owned scratch root and candidate SHA-256"]
fn test_ssh_changed_file() {
    with_remote(|remote| {
        let source = local_source();
        let mut data = vec![7; 1024 * 1024];
        let path = source.path().join("large.bin");
        std::fs::write(&path, &data).unwrap();
        push(source.path(), remote, &["-a"]);
        data[0] = 1;
        data[1000] = 2;
        std::fs::write(&path, &data).unwrap();
        change_mtime(&path);
        push(source.path(), remote, &["-a"]);
        assert_eq!(remote.read("large.bin"), data);
    });
}

#[test]
#[ignore = "requires explicit SSH host, owned scratch root and candidate SHA-256"]
fn test_ssh_delete() {
    with_remote(|remote| {
        let source = local_source();
        std::fs::write(source.path().join("keep.txt"), b"keep").unwrap();
        std::fs::write(source.path().join("remove.txt"), b"remove").unwrap();
        push(source.path(), remote, &["-a", "--delete"]);
        std::fs::remove_file(source.path().join("remove.txt")).unwrap();
        push(source.path(), remote, &["-a", "--delete", "--max-delete=1"]);
        assert_eq!(remote.names(), ["keep.txt"]);
        assert_eq!(remote.read("keep.txt"), b"keep");
    });
}

#[test]
#[ignore = "requires explicit SSH host, owned scratch root and candidate SHA-256"]
fn test_ssh_dry_run() {
    with_remote(|remote| {
        let source = local_source();
        std::fs::write(source.path().join("file.txt"), b"content").unwrap();
        push(source.path(), remote, &["-a", "--dry-run"]);
        remote
            .peer
            .checked(&format!("test ! -e {}", quote(&remote.path(""))));
    });
}

#[test]
#[ignore = "requires explicit SSH host, owned scratch root and candidate SHA-256"]
fn test_ssh_symlink() {
    with_remote(|remote| {
        let source = local_source();
        std::fs::write(source.path().join("target.txt"), b"target content").unwrap();
        std::os::unix::fs::symlink("target.txt", source.path().join("link.txt")).unwrap();
        push(source.path(), remote, &["-a"]);
        assert_eq!(
            remote
                .peer
                .checked(&format!("readlink -- {}", quote(&remote.path("link.txt")))),
            b"target.txt\n"
        );
        assert_eq!(remote.read("link.txt"), b"target content");
    });
}

#[test]
#[ignore = "requires explicit SSH host, owned scratch root and candidate SHA-256"]
fn test_ssh_compress() {
    with_remote(|remote| {
        let source = local_source();
        let data = "hello world ".repeat(10000);
        std::fs::write(source.path().join("compressible.txt"), &data).unwrap();
        push(source.path(), remote, &["-a", "-z"]);
        assert_eq!(remote.read("compressible.txt"), data.as_bytes());
    });
}

#[test]
#[ignore = "requires explicit SSH host, owned scratch root and candidate SHA-256"]
fn test_ssh_max_delete() {
    with_remote(|remote| {
        let source = local_source();
        for i in 0..10 {
            std::fs::write(
                source.path().join(format!("file{i}.txt")),
                format!("content{i}"),
            )
            .unwrap();
        }
        push(source.path(), remote, &["-a", "--delete"]);
        let original: Vec<_> = (0..10).map(|i| format!("file{i}.txt")).collect();
        assert_eq!(remote.names(), original);
        for i in 1..10 {
            std::fs::remove_file(source.path().join(format!("file{i}.txt"))).unwrap();
        }
        let output = sy(
            &format!("{}/", source.path().display()),
            &remote.endpoint(),
            &["-a", "--delete", "--max-delete=50%"],
        );
        assert!(
            !output.status.success(),
            "deletion limit must refuse the entire candidate set"
        );
        let error = String::from_utf8_lossy(&output.stderr);
        assert!(
            error.contains("threshold") || error.contains("max-delete"),
            "{error}"
        );
        assert_eq!(
            remote.names(),
            original,
            "refused deletion cannot partially remove candidates"
        );
        push(
            source.path(),
            remote,
            &["-a", "--delete", "--max-delete=50%", "--force-delete"],
        );
        assert_eq!(remote.names(), ["file0.txt"]);
        assert_eq!(remote.read("file0.txt"), b"content0");
    });
}

#[test]
#[ignore = "requires explicit SSH host, owned scratch root and candidate SHA-256"]
fn test_ssh_exclude() {
    with_remote(|remote| {
        let source = local_source();
        std::fs::write(source.path().join("keep.txt"), b"keep").unwrap();
        std::fs::write(source.path().join("skip.log"), b"skip").unwrap();
        push(source.path(), remote, &["-a", "--exclude=*.log"]);
        assert_eq!(remote.names(), ["keep.txt"]);
        assert_eq!(remote.read("keep.txt"), b"keep");
    });
}

#[test]
#[ignore = "requires explicit SSH host, owned scratch root and candidate SHA-256"]
fn test_ssh_special_chars() {
    with_remote(|remote| {
        let source = local_source();
        for (name, data) in [
            ("file with spaces.txt", "spaces"),
            ("file-with-dashes.txt", "dashes"),
            ("file.with.dots.txt", "dots"),
        ] {
            std::fs::write(source.path().join(name), data).unwrap();
        }
        push(source.path(), remote, &["-a"]);
        for (name, data) in [
            ("file with spaces.txt", "spaces"),
            ("file-with-dashes.txt", "dashes"),
            ("file.with.dots.txt", "dots"),
        ] {
            assert_eq!(remote.read(name), data.as_bytes());
        }
    });
}

#[test]
#[ignore = "requires explicit SSH host, owned scratch root and candidate SHA-256"]
fn test_ssh_empty_file() {
    with_remote(|remote| {
        let source = local_source();
        std::fs::write(source.path().join("empty.txt"), b"").unwrap();
        push(source.path(), remote, &["-a"]);
        assert_eq!(remote.names(), ["empty.txt"]);
        assert!(remote.read("empty.txt").is_empty());
    });
}

#[test]
#[ignore = "requires explicit SSH host, owned scratch root and candidate SHA-256"]
fn test_ssh_idempotent() {
    with_remote(|remote| {
        let source = local_source();
        std::fs::write(source.path().join("file.txt"), b"content").unwrap();
        push(source.path(), remote, &["-a"]);
        let identity = remote.peer.checked(&format!(
            "stat -c '%d %i' -- {}",
            quote(&remote.path("file.txt"))
        ));
        let result = push(source.path(), remote, &["-a"]);
        for field in ["files_created", "files_updated", "bytes_transferred"] {
            assert_eq!(result[field], 0, "{field}");
        }
        assert_eq!(
            remote.peer.checked(&format!(
                "stat -c '%d %i' -- {}",
                quote(&remote.path("file.txt"))
            )),
            identity
        );
        assert_eq!(remote.read("file.txt"), b"content");
    });
}

#[test]
#[ignore = "requires explicit SSH host, owned scratch root and candidate SHA-256"]
fn test_ssh_preserve_permissions() {
    with_remote(|remote| {
        let source = local_source();
        std::fs::write(source.path().join("script.sh"), b"#!/bin/sh\necho hello").unwrap();
        std::fs::set_permissions(
            source.path().join("script.sh"),
            std::fs::Permissions::from_mode(0o755),
        )
        .unwrap();
        push(source.path(), remote, &["--preserve-permissions"]);
        assert_eq!(
            remote.peer.checked(&format!(
                "stat -c %a -- {}",
                quote(&remote.path("script.sh"))
            )),
            b"755\n"
        );
    });
}

#[test]
#[ignore = "requires explicit SSH host, owned scratch root and candidate SHA-256"]
fn test_ssh_nanosecond_mtime() {
    with_remote(|remote| {
        let source = local_source();
        let path = source.path().join("file.txt");
        std::fs::write(&path, b"content").unwrap();
        filetime::set_file_mtime(
            &path,
            filetime::FileTime::from_unix_time(1234567890, 123456789),
        )
        .unwrap();
        push(source.path(), remote, &["--preserve-times"]);
        let output = remote.peer.checked(&format!(
            "stat -c '%Y %y' -- {}",
            quote(&remote.path("file.txt"))
        ));
        let text = String::from_utf8(output).unwrap();
        assert!(
            text.starts_with("1234567890 ") && text.contains(".123456789 "),
            "{text}"
        );
    });
}

#[test]
#[ignore = "requires explicit SSH host, owned scratch root and candidate SHA-256"]
fn test_ssh_large_file() {
    with_remote(|remote| {
        let source = local_source();
        let data = vec![0xAB; 100 * 1024 * 1024];
        std::fs::write(source.path().join("large.bin"), &data).unwrap();
        push(source.path(), remote, &["-a"]);
        assert_eq!(remote.read("large.bin"), data);
    });
}

#[test]
#[ignore = "requires explicit SSH host, owned scratch root and candidate SHA-256"]
fn test_ssh_many_files() {
    with_remote(|remote| {
        let source = local_source();
        for i in 0..1000 {
            std::fs::write(
                source.path().join(format!("file_{i:04}.txt")),
                format!("content_{i}"),
            )
            .unwrap();
        }
        push(source.path(), remote, &["-a"]);
        let expected_names: Vec<_> = (0..1000).map(|i| format!("file_{i:04}.txt")).collect();
        assert_eq!(remote.names(), expected_names);
        let bytes = remote.peer.checked(&format!("cd {} && for file in ./file_*.txt; do printf '%s\\0' \"$file\"; cat -- \"$file\" || exit; printf '\\0'; done", quote(&remote.path(""))));
        let mut expected = Vec::new();
        for i in 0..1000 {
            expected.extend_from_slice(format!("./file_{i:04}.txt\0content_{i}\0").as_bytes());
        }
        assert_eq!(bytes, expected);
    });
}

#[test]
#[ignore = "requires explicit SSH host, owned scratch root and candidate SHA-256"]
fn test_ssh_include_filter() {
    with_remote(|remote| {
        let source = local_source();
        for (name, data) in [
            ("include.rs", "fn main() {}"),
            ("include.txt", "text"),
            ("exclude.log", "log data"),
            ("exclude.tmp", "temp"),
        ] {
            std::fs::write(source.path().join(name), data).unwrap();
        }
        push(
            source.path(),
            remote,
            &[
                "-a",
                "--include",
                "*.rs",
                "--include",
                "*.txt",
                "--exclude",
                "*",
            ],
        );
        assert_eq!(remote.names(), ["include.rs", "include.txt"]);
        assert_eq!(remote.read("include.rs"), b"fn main() {}");
        assert_eq!(remote.read("include.txt"), b"text");
    });
}
