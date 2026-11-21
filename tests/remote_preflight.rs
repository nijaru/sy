//! Exercise scan/RPC interleaving through the real CLI and agent stdio. The
//! SSH shim changes only process launch; both sides use the production protocol.
#![cfg(unix)]

use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;
use tokio::process::Command;

fn write_tree(root: &Path, prefix: &str) {
    for index in 0..512 {
        std::fs::write(root.join(format!("{prefix}-{index:04}")), b"payload").unwrap();
    }
}

async fn preview_remote(push: bool, checksum: bool, delete: bool) {
    let fixture = tempfile::tempdir().unwrap();
    let source = fixture.path().join("source");
    let destination = fixture.path().join("destination");
    std::fs::create_dir(&source).unwrap();
    std::fs::create_dir(&destination).unwrap();
    write_tree(&source, "z-source");
    write_tree(
        &destination,
        if delete { "b-destination" } else { "z-source" },
    );
    if checksum {
        // Hold the first comparison long enough for scan ingress to fill a
        // receive window. The remaining scan entries must not block its reply.
        let bytes = vec![b'a'; 32 * 1024 * 1024];
        std::fs::write(source.join("000-first"), &bytes).unwrap();
        std::fs::write(destination.join("000-first"), &bytes).unwrap();
    }

    let shim = fixture.path().join("ssh");
    std::fs::write(&shim, "#!/bin/sh\nexec \"$SY_TEST_BINARY\" __serve\n").unwrap();
    std::fs::set_permissions(&shim, std::fs::Permissions::from_mode(0o700)).unwrap();
    let mut paths = vec![fixture.path().to_path_buf()];
    paths.extend(std::env::split_paths(
        &std::env::var_os("PATH").unwrap_or_default(),
    ));
    let binary = env!("CARGO_BIN_EXE_sy");
    let mut command = Command::new(binary);
    command
        .env("PATH", std::env::join_paths(paths).unwrap())
        .env("SY_TEST_BINARY", binary)
        .args(["--dry-run", "--timeout", "5"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    if checksum {
        command.arg("--checksum");
    }
    if delete {
        command.args(["--delete", "--force-delete"]);
    }
    if push {
        command
            .arg(format!("{}/", source.display()))
            .arg(format!("stdio-test:{}", destination.display()));
    } else {
        command
            .arg(format!("stdio-test:{}/", source.display()))
            .arg(&destination);
    }
    let output = tokio::time::timeout(Duration::from_secs(20), command.output())
        .await
        .expect("preflight did not terminate")
        .unwrap();
    assert!(
        output.status.success(),
        "preflight failed: stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
    assert!(String::from_utf8_lossy(&output.stdout).contains("Dry-run complete"));
    assert_eq!(
        std::fs::read_dir(&destination).unwrap().count(),
        512 + usize::from(checksum)
    );
}

#[tokio::test]
async fn wide_push_can_qualify_namespaces_without_consuming_the_scan() {
    preview_remote(true, false, false).await;
}

#[tokio::test]
async fn wide_pull_can_hash_without_consuming_the_scan() {
    preview_remote(false, true, false).await;
}

#[tokio::test]
async fn wide_pull_can_query_source_ignore_without_consuming_the_scan() {
    preview_remote(false, false, true).await;
}
