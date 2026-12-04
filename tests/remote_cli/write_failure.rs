use std::os::unix::fs::PermissionsExt;
use std::time::Duration;

#[tokio::test]
async fn staged_write_failure_keeps_old_data_and_suppresses_later_effects() {
    let fixture = tempfile::tempdir().unwrap();
    let bin = fixture.path().join("bin");
    std::fs::create_dir(&bin).unwrap();
    let ssh = bin.join("ssh");
    std::fs::write(
        &ssh,
        r#"#!/bin/sh
[ "$#" -eq 5 ] && [ "$1" = -T ] && [ "$2" = -- ] && [ "$3" = test-peer ] && [ "$4" = sy ] && [ "$5" = __serve ] || exit 91
if [ "${SY_TEST_LIMIT_WRITES-}" = peer ]; then
    trap '' XFSZ
    ulimit -f 1024 || exit 92
fi
exec "$SY_TEST_AGENT" __serve
"#,
    )
    .unwrap();
    std::fs::set_permissions(&ssh, std::fs::Permissions::from_mode(0o700)).unwrap();
    let search_path = std::env::join_paths(
        std::iter::once(bin).chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
    )
    .unwrap();
    let binary = env!("CARGO_BIN_EXE_sy");
    let payload = vec![b'y'; 2 * 1024 * 1024];

    for direction in ["local", "push", "pull"] {
        let source = fixture.path().join(format!("{direction}-src"));
        let dest = fixture.path().join(format!("{direction}-dst"));
        std::fs::create_dir(&source).unwrap();
        std::fs::create_dir(&dest).unwrap();
        std::fs::write(source.join("a-first"), b"completed before fault").unwrap();
        std::fs::write(source.join("b-replace"), &payload).unwrap();
        std::fs::write(dest.join("b-replace"), b"OLD").unwrap();
        std::fs::write(dest.join("c-stale"), b"retained after fault").unwrap();
        let src_arg = format!(
            "{}{}/",
            if direction == "pull" {
                "test-peer:"
            } else {
                ""
            },
            source.display()
        );
        let dest_arg = format!(
            "{}{}",
            if direction == "push" {
                "test-peer:"
            } else {
                ""
            },
            dest.display()
        );
        for limit in [true, false] {
            // Limit only the destination writer and convert SIGXFSZ into EFBIG
            // so ordinary cleanup, rather than a process kill, is exercised.
            let mut command = if limit && direction != "push" {
                let mut command = tokio::process::Command::new("/bin/sh");
                command.args([
                    "-c",
                    "trap '' XFSZ; ulimit -f 1024 || exit 92; exec \"$@\"",
                    "limit-writes",
                    binary,
                ]);
                command
            } else {
                tokio::process::Command::new(binary)
            };
            command
                .env("PATH", &search_path)
                .env("SY_TEST_AGENT", binary)
                .env(
                    "SY_TEST_LIMIT_WRITES",
                    if limit && direction == "push" {
                        "peer"
                    } else {
                        ""
                    },
                )
                // Pacing forces the local path to write staged bytes even on a
                // filesystem that could otherwise clone the whole file.
                .args([
                    "-a",
                    "--parallel=1",
                    "--bwlimit=32MB",
                    "--backup",
                    "--backup-mode=simple",
                    "--suffix=.bak",
                    "--delete",
                    "--json",
                ])
                .args([&src_arg, &dest_arg])
                .kill_on_drop(true);
            if direction != "pull" {
                command.arg("--remove-source-files");
            }
            let output = tokio::time::timeout(Duration::from_secs(35), command.output())
                .await
                .unwrap()
                .unwrap();
            let stderr = String::from_utf8_lossy(&output.stderr);
            let stdout = String::from_utf8_lossy(&output.stdout);
            assert_eq!(output.status.success(), !limit, "{direction}: {stderr}");
            assert_eq!(
                stdout.contains(r#""type":"summary""#),
                !limit,
                "{direction}: {stdout}"
            );
            assert_eq!(
                std::fs::read(dest.join("a-first")).unwrap(),
                b"completed before fault"
            );
            assert_eq!(std::fs::read(dest.join("b-replace.bak")).unwrap(), b"OLD");
            if limit {
                let size_error = std::io::Error::from_raw_os_error(libc::EFBIG).to_string();
                assert!(stderr.contains(&size_error), "{direction}: {stderr}");
                assert!(!stderr.contains("id namespace"), "{direction}: {stderr}");
                assert_eq!(std::fs::read(source.join("b-replace")).unwrap(), payload);
                assert_eq!(std::fs::read(dest.join("b-replace")).unwrap(), b"OLD");
                assert_eq!(
                    std::fs::read(dest.join("c-stale")).unwrap(),
                    b"retained after fault"
                );
                assert_eq!(
                    std::fs::read_dir(&dest).unwrap().count(),
                    4,
                    "stage leaked in {direction}"
                );
            } else {
                assert_eq!(std::fs::read(dest.join("b-replace")).unwrap(), payload);
                assert!(!dest.join("c-stale").exists());
                assert_eq!(source.join("b-replace").exists(), direction == "pull");
            }
        }
    }
}
