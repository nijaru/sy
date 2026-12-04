#![cfg(unix)]

use futures::TryStreamExt;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use sy::endpoint::{local::LocalEndpoint, source_root::SourceRoot};
use sy::engine::action::WorkLocation;
use sy::engine::domain::{Entry, SyncOp, Timestamp};
use sy::engine::executor::SyncExecutor;
use sy::engine::planner::ExecutionPolicy;
use sy::engine::scan::ScanRequest;
use sy::engine::scheduler::Scheduler;
use sy::protocol::Operation;
use sy::remote::router::RouterConfig;
use sy::remote::runtime::ClientRemoteSession;

async fn file(stream: sy::engine::reconcile::EntryStream) -> Entry {
    stream
        .try_collect::<Vec<_>>()
        .await
        .unwrap()
        .into_iter()
        .find(Entry::is_file)
        .unwrap()
}

fn stamp(path: &std::path::Path) -> (u64, u64, u64, u32, i64, i64, i64, i64) {
    let m = std::fs::metadata(path).unwrap();
    (
        m.dev(),
        m.ino(),
        m.nlink(),
        m.mode(),
        m.mtime(),
        m.mtime_nsec(),
        m.ctime(),
        m.ctime_nsec(),
    )
}

#[tokio::test]
async fn metadata_only_isolates_old_payload_from_an_excluded_source_alias() {
    for operation in [None, Some(Operation::Push), Some(Operation::Pull)] {
        if operation.is_some() && !cfg!(feature = "ssh") {
            continue;
        }
        for mode in [0o000, 0o640] {
            let fixture = tempfile::tempdir().unwrap();
            let source = fixture.path().join("source");
            let destination = fixture.path().join("destination");
            let bin = fixture.path().join("bin");
            for directory in [&source, &destination, &bin] {
                std::fs::create_dir(directory).unwrap();
            }
            let input = source.join("a");
            let alias = source.join("b");
            let output = destination.join("a");
            std::fs::write(&input, b"SOURCE!").unwrap();
            std::fs::write(&alias, b"OLDOLD!").unwrap();
            std::fs::set_permissions(&alias, std::fs::Permissions::from_mode(0o600)).unwrap();
            xattr::set(&alias, "user.sy-old-only", b"unrequested OLD metadata").unwrap();
            filetime::set_file_mtime(&alias, filetime::FileTime::from_unix_time(99, 123)).unwrap();
            #[cfg(target_os = "macos")]
            {
                let path = std::ffi::CString::new(alias.as_os_str().as_encoded_bytes()).unwrap();
                // SAFETY: live NUL-terminated fixture; UF_NODUMP permits cleanup.
                assert_eq!(unsafe { libc::chflags(path.as_ptr(), libc::UF_NODUMP) }, 0);
            }
            std::fs::hard_link(&alias, &output).unwrap();
            filetime::set_file_mtime(&input, filetime::FileTime::from_unix_time(123, 456)).unwrap();
            std::fs::set_permissions(&input, std::fs::Permissions::from_mode(mode)).unwrap();
            let before = stamp(&input);
            let old = stamp(&alias);
            std::fs::write(
                bin.join("ssh"),
                b"#!/bin/sh\nexec \"$SY_TEST_AGENT\" __serve\n",
            )
            .unwrap();
            std::fs::set_permissions(bin.join("ssh"), std::fs::Permissions::from_mode(0o700))
                .unwrap();
            let mut paths = vec![bin];
            paths.extend(std::env::split_paths(&std::env::var_os("PATH").unwrap()));
            let source_operand = format!("{}/", source.display());
            let mut command = tokio::process::Command::new(env!("CARGO_BIN_EXE_sy"));
            command
                .env("PATH", std::env::join_paths(paths).unwrap())
                .env("SY_TEST_AGENT", env!("CARGO_BIN_EXE_sy"))
                .args(["--size-only", "--preserve-permissions", "--exclude", "b"]);
            match operation {
                None => {
                    command.arg(&source_operand).arg(&destination);
                }
                Some(Operation::Push) => {
                    command
                        .arg(&source_operand)
                        .arg(format!("test-peer:{}", destination.display()));
                }
                Some(Operation::Pull) => {
                    command
                        .arg(format!("test-peer:{source_operand}"))
                        .arg(&destination);
                }
                Some(Operation::PreviewPush) => unreachable!("fixture only exercises mutations"),
            }
            let result = tokio::time::timeout(
                std::time::Duration::from_secs(20),
                command.kill_on_drop(true).output(),
            )
            .await
            .unwrap()
            .unwrap();
            assert!(
                result.status.success(),
                "{operation:?}, {mode:o}: {}",
                String::from_utf8_lossy(&result.stderr)
            );
            assert_eq!(stamp(&input), before, "metadata-only work changed SOURCE");
            let after = stamp(&output);
            assert_ne!(
                (after.0, after.1),
                (old.0, old.1),
                "shared OLD must be isolated"
            );
            assert_eq!(after.2, 1);
            assert_eq!(after.3 & 0o7777, mode);
            assert_eq!(
                (after.4, after.5),
                (old.4, old.5),
                "unrequested OLD time was lost"
            );
            let retained = stamp(&alias);
            assert_eq!(
                (retained.0, retained.1, retained.3, retained.4, retained.5),
                (old.0, old.1, old.3, old.4, old.5)
            );
            assert_eq!(retained.2, old.2 - 1);
            assert_eq!(
                xattr::get(&alias, "user.sy-old-only").unwrap(),
                Some(b"unrequested OLD metadata".to_vec())
            );
            #[cfg(target_os = "macos")]
            {
                use std::os::macos::fs::MetadataExt;
                assert_eq!(
                    std::fs::metadata(&output).unwrap().st_flags(),
                    libc::UF_NODUMP
                );
                assert_eq!(
                    std::fs::metadata(&alias).unwrap().st_flags(),
                    libc::UF_NODUMP
                );
            }
            // Only the new DEST inode is made readable for the payload assertion.
            // SOURCE mode000 and the unselected OLD alias must remain untouched.
            std::fs::set_permissions(&output, std::fs::Permissions::from_mode(0o600)).unwrap();
            assert_eq!(std::fs::read(&output).unwrap(), b"OLDOLD!");
            assert_eq!(std::fs::read(&alias).unwrap(), b"OLDOLD!");
            assert_eq!(
                xattr::get(&output, "user.sy-old-only").unwrap(),
                Some(b"unrequested OLD metadata".to_vec())
            );
            assert_eq!(stamp(&input), before);
            assert_eq!(
                std::fs::read_dir(&destination).unwrap().count(),
                1,
                "private stage survived completion"
            );
        }
    }
}

#[tokio::test]
async fn source_metadata_capture_is_readless_and_ignores_exported_scan_values() {
    for operation in [None, Some(Operation::Push), Some(Operation::Pull)] {
        #[cfg(not(target_os = "macos"))]
        let cases = [(0o000, false), (0o640, false)];
        #[cfg(target_os = "macos")]
        let cases = [(0o000, false), (0o640, false), (0o000, true), (0o640, true)];
        for (mode, flags) in cases {
            let source = tempfile::tempdir().unwrap();
            let destination = tempfile::tempdir().unwrap();
            let input = source.path().join("file");
            let output = destination.path().join("file");
            std::fs::write(&input, b"SOURCE!").unwrap();
            std::fs::write(&output, b"OLDOLD!").unwrap();
            let mut old = std::fs::File::open(&output).unwrap();
            filetime::set_file_mtime(&input, filetime::FileTime::from_unix_time(123, 456)).unwrap();
            std::fs::set_permissions(&input, std::fs::Permissions::from_mode(mode)).unwrap();
            #[cfg(target_os = "macos")]
            if flags {
                let path = std::ffi::CString::new(input.as_os_str().as_encoded_bytes()).unwrap();
                // SAFETY: live NUL-terminated fixture; UF_HIDDEN permits cleanup.
                assert_eq!(unsafe { libc::chflags(path.as_ptr(), libc::UF_HIDDEN) }, 0);
            }
            let before = stamp(&input);
            // SAFETY: geteuid has no arguments or memory preconditions.
            if mode == 0 && unsafe { libc::geteuid() } != 0 {
                assert_eq!(
                    std::fs::File::open(&input).unwrap_err().kind(),
                    std::io::ErrorKind::PermissionDenied
                );
            }
            let root = if operation == Some(Operation::Pull) {
                None
            } else {
                Some(SourceRoot::open(source.path().to_path_buf()).await.unwrap())
            };
            let mut request = ScanRequest::default();
            request.metadata.unix_mode = true;
            let destination_entry = file(sy::endpoint::local_entry_scan::local_entry_stream(
                destination.path().to_path_buf(),
                request,
            ))
            .await;
            let work = |mut observed: Entry, location: WorkLocation| {
                observed.unix_mode = Some(0o777);
                observed.modified = Timestamp::new(999, 0).unwrap();
                location
                    .lower(
                        SyncOp::Metadata {
                            source: observed,
                            destination: destination_entry.clone(),
                        },
                        ExecutionPolicy {
                            preserve_permissions: true,
                            preserve_times: true,
                        },
                        false,
                    )
                    .unwrap()
                    .unwrap()
            };
            let scheduler = Scheduler::new(Default::default()).unwrap();
            if let Some(operation) = operation {
                let (client_io, server_io) = tokio::io::duplex(64 * 1024);
                let (cr, cw) = tokio::io::split(client_io);
                let (sr, sw) = tokio::io::split(server_io);
                let config = RouterConfig {
                    max_active_streams: 1,
                    ..Default::default()
                };
                let server = tokio::spawn(sy::remote::serve::serve_transport(sr, sw, config));
                let client = ClientRemoteSession::connect(
                    cr,
                    cw,
                    match operation {
                        sy::protocol::Operation::Pull => {
                            sy::remote::operand::SessionQuery::Source {
                                path: if operation == Operation::Push {
                                    destination.path()
                                } else {
                                    source.path()
                                },
                                contents: true,
                                intent: Default::default(),
                            }
                        }
                        operation => sy::remote::operand::SessionQuery::Destination {
                            assume_exclusive_destination: false,
                            path: if operation == Operation::Push {
                                destination.path()
                            } else {
                                source.path()
                            },
                            source: sy::rooted_fs::operand::SourceShape::Directory {
                                basename: None,
                            },
                            preview: operation == sy::protocol::Operation::PreviewPush,
                            intent: Default::default(),
                        },
                    },
                    config,
                )
                .await
                .unwrap();
                let remote = client.request_handle();
                let result = if operation == Operation::Push {
                    let namespace = remote.begin_namespace_qualification().await.unwrap();
                    namespace
                        .qualify(sy::engine::namespace::NamespaceParent::Root)
                        .await
                        .unwrap();
                    namespace.seal().await.unwrap();
                    let root = root.unwrap();
                    let observed = file(root.entries(request)).await;
                    SyncExecutor::new(
                        sy::endpoint::execution::EndpointPair::Push {
                            source: root,
                            destination: remote,
                        },
                        scheduler,
                    )
                    .with_bsd_flags(flags)
                    .execute(work(observed, WorkLocation::Connected))
                    .await
                    .map_err(|error| format!("{error:?}"))
                } else {
                    let observed = file(remote.scan(request).await.unwrap()).await;
                    SyncExecutor::new(
                        sy::endpoint::execution::EndpointPair::Pull {
                            source: remote,
                            destination: (destination.path().to_path_buf()).into(),
                        },
                        scheduler,
                    )
                    .with_bsd_flags(flags)
                    .execute(work(observed, WorkLocation::Connected))
                    .await
                    .map_err(|error| format!("{error:?}"))
                };
                drop(client);
                let served = tokio::time::timeout(std::time::Duration::from_secs(5), server)
                    .await
                    .unwrap()
                    .unwrap();
                assert!(
                    result.is_ok() && served.is_ok(),
                    "{operation:?} mode={mode:o}: result={result:?}, server={served:?}"
                );
            } else {
                let root = root.unwrap();
                let observed = file(root.entries(request)).await;
                SyncExecutor::new(
                    sy::endpoint::execution::EndpointPair::Local {
                        source: root,
                        destination: (LocalEndpoint::new(destination.path().to_path_buf())).into(),
                    },
                    scheduler,
                )
                .with_bsd_flags(flags)
                .execute(work(observed, WorkLocation::Native))
                .await
                .unwrap();
            }
            let result = std::fs::metadata(&output).unwrap();
            assert_eq!(
                result.mode() & 0o7777,
                mode,
                "{operation:?}, SOURCE mode={mode:o}"
            );
            assert_eq!((result.mtime(), result.mtime_nsec()), (123, 456));
            #[cfg(target_os = "macos")]
            if flags {
                use std::os::macos::fs::MetadataExt;
                assert_eq!(result.st_flags() & libc::UF_HIDDEN, libc::UF_HIDDEN);
            }
            assert_eq!(result.ino(), old.metadata().unwrap().ino());
            let mut bytes = Vec::new();
            std::io::Read::read_to_end(&mut old, &mut bytes).unwrap();
            assert_eq!(
                bytes, b"OLDOLD!",
                "metadata-only work must not copy SOURCE payload"
            );
            assert_eq!(
                stamp(&input),
                before,
                "SOURCE metadata or namespace was changed"
            );
            assert_eq!(std::fs::read_dir(destination.path()).unwrap().count(), 1);
        }
    }
}
