use crate::remote::operand::SessionQuery;
use crate::remote::router::RouterConfig;
use crate::remote::runtime::ClientRemoteSession;
use crate::ssh::SshTarget;
use anyhow::{Context, Result};
use std::ffi::OsString;
use std::process::{ExitStatus, Stdio};
use std::time::Duration;
use tokio::process::{Child, Command};

/// Owns the OpenSSH child for one remote session.
///
/// Ordinary paths explicitly finish or abort and reap the child. Cancellation
/// drops this owner: router tasks are aborted and `kill_on_drop` kills OpenSSH
/// as emergency cleanup (Tokio provides best-effort reaping on that path).
pub struct SshRemoteSession {
    child: Child,
    remote: ClientRemoteSession,
}

// Completion is not a transfer timeout: even without --timeout, a peer must
// not keep an otherwise completed sync waiting indefinitely for EOF or exit.
const COMPLETION_TIMEOUT: Duration = Duration::from_secs(10);
const CLEANUP_TIMEOUT: Duration = Duration::from_secs(5);
const PEER_CLEANUP_GRACE: Duration = Duration::from_secs(2);

#[derive(Debug, thiserror::Error)]
pub enum SshCompletionError {
    #[error("sync cancelled")]
    Interrupted,
    #[error("OpenSSH exited unsuccessfully after the protocol operation: {0}")]
    ExitStatus(ExitStatus),
    #[error("{handshake:#}; OpenSSH exited during handshake: {status}")]
    HandshakeExit {
        #[source]
        handshake: anyhow::Error,
        status: ExitStatus,
    },
    #[error("OpenSSH session completion exceeded its shutdown deadline")]
    Timeout,
    #[error("OpenSSH session cleanup exceeded its shutdown deadline")]
    CleanupTimeout,
    #[error("{primary:#}; additional SSH failure: {secondary:#}")]
    Multiple {
        #[source]
        primary: anyhow::Error,
        secondary: anyhow::Error,
    },
}

/// SSH session launch options mapped from CLI flags.
#[derive(Debug, Clone, Default)]
pub struct SshLaunchOptions {
    /// `--contimeout`: passed to OpenSSH as `-o ConnectTimeout=N`. `None`
    /// leaves OpenSSH's own default (the system TCP connect timeout).
    pub connect_timeout: Option<u64>,
}

impl SshRemoteSession {
    pub async fn connect(
        target: &SshTarget,
        query: SessionQuery<'_>,
        router_config: RouterConfig,
        launch: SshLaunchOptions,
    ) -> Result<Self> {
        Self::connect_until(target, query, router_config, launch, std::future::pending()).await
    }

    pub async fn connect_until(
        target: &SshTarget,
        query: SessionQuery<'_>,
        router_config: RouterConfig,
        launch: SshLaunchOptions,
        stop: impl std::future::Future<Output = ()> + Send,
    ) -> Result<Self> {
        let mut command = Command::new("ssh");
        command.args(ssh_arguments(target, &launch));
        command.stdin(Stdio::piped());
        command.stdout(Stdio::piped());
        command.stderr(Stdio::inherit());
        Self::connect_command_until(command, query, router_config, stop).await
    }

    #[cfg(test)]
    async fn connect_command(
        command: Command,
        query: SessionQuery<'_>,
        router_config: RouterConfig,
    ) -> Result<Self> {
        Self::connect_command_until(command, query, router_config, std::future::pending()).await
    }

    async fn connect_command_until(
        mut command: Command,
        query: SessionQuery<'_>,
        router_config: RouterConfig,
        stop: impl std::future::Future<Output = ()> + Send,
    ) -> Result<Self> {
        if query.operation() == crate::protocol::Operation::Pull
            && query.intent().follow_source_symlinks
        {
            return Err(crate::remote::RemoteError::SourceFollowingUnsupported.into());
        }
        command.kill_on_drop(true);
        let mut child = command
            .spawn()
            .context("failed to spawn OpenSSH for session")?;
        let connection = tokio::select! {
            biased;
            () = stop => Err(SshCompletionError::Interrupted.into()),
            result = async {
                let writer = child.stdin.take().context("failed to open SSH stdin")?;
                let reader = child.stdout.take().context("failed to open SSH stdout")?;
                ClientRemoteSession::connect(reader, writer, query, router_config)
                    .await
                    .map_err(|error| {
                        use crate::remote::{RemoteError, runtime::RemoteSessionError};
                        let context = format!(
                            "SSH handshake failed (local sy {}, protocol {})",
                            env!("CARGO_PKG_VERSION"),
                            crate::protocol::SUPPORTED_VERSIONS
                        );
                        let context = if matches!(
                            error,
                            RemoteSessionError::Control(
                                RemoteError::SessionRefused(_)
                                | RemoteError::PreservationUnavailable { .. }
                                | RemoteError::SourceFollowingUnsupported
                            )
                        ) {
                            context
                        } else {
                            format!("{context}. SSH peers require matching sy protocol versions; update the remote sy binary on the remote PATH")
                        };
                        anyhow::Error::new(error).context(context)
                    })
            } => result,
        };
        match connection {
            Ok(remote) => Ok(Self { child, remote }),
            Err(error) => {
                if !matches!(
                    error.downcast_ref::<SshCompletionError>(),
                    Some(SshCompletionError::Interrupted)
                ) {
                    // EOF commonly precedes waitpid readiness by a few polls.
                    // Report a natural exit before sending a cleanup signal.
                    if let Ok(Ok(status)) =
                        tokio::time::timeout(Duration::from_millis(200), child.wait()).await
                    {
                        return Err(SshCompletionError::HandshakeExit {
                            handshake: error,
                            status,
                        }
                        .into());
                    }
                }
                Err(match terminate_child(&mut child).await {
                    Ok(()) => error,
                    Err(secondary) => SshCompletionError::Multiple {
                        primary: error,
                        secondary,
                    }
                    .into(),
                })
            }
        }
    }

    pub const fn remote(&self) -> &ClientRemoteSession {
        &self.remote
    }

    /// After all requests complete, close stdin cleanly, join transport actors,
    /// and reap OpenSSH. A valid protocol Ack does not waive its exit status.
    /// Failure here does not roll back already published destination entries.
    pub async fn finish(self) -> Result<()> {
        self.finish_until(std::future::pending()).await
    }

    pub async fn finish_until(
        mut self,
        stop: impl std::future::Future<Output = ()> + Send,
    ) -> Result<()> {
        let mut transport = None;
        let mut reaped = None;
        let mut result = {
            // Keep completed results even if the deadline or interrupt wins
            // while a sibling is still pending. Both waits are resumable.
            let completed = tokio::time::timeout(COMPLETION_TIMEOUT, async {
                tokio::join!(
                    async {
                        transport = Some(self.remote.finish().await);
                    },
                    async {
                        reaped = Some(self.child.wait().await);
                    },
                );
            });
            tokio::select! {
                biased;
                () = stop => Err(SshCompletionError::Interrupted.into()),
                result = completed => result.map_err(|_| SshCompletionError::Timeout.into()),
            }
        };
        let transport_joined = transport.is_some();
        let process_reaped = matches!(reaped, Some(Ok(_)));
        if let Some(transport) = transport {
            result = combine(result, transport.map_err(Into::into));
        }
        if let Some(reaped) = reaped {
            let process = reaped.context("failed to reap OpenSSH").and_then(|status| {
                if status.success() {
                    Ok(())
                } else {
                    Err(SshCompletionError::ExitStatus(status).into())
                }
            });
            result = combine(result, process);
        }
        if !transport_joined || !process_reaped {
            result = combine(
                result,
                self.shutdown(transport_joined, process_reaped).await,
            );
        }
        result
    }

    /// Terminate and reap after an operation error. The caller must retain that
    /// authoritative error rather than replace it with termination/cleanup status.
    pub async fn abort(mut self) -> Result<()> {
        self.shutdown(false, false).await
    }

    async fn shutdown(&mut self, transport_joined: bool, process_reaped: bool) -> Result<()> {
        // Close the pipes so a cooperating peer can drain and clean its stages
        // before we kill an unresponsive connector. Never rejoin a completed
        // transport or treat an exit during abort as a new peer error.
        let (transport, process) = tokio::join!(
            async {
                if !transport_joined {
                    tokio::time::timeout(CLEANUP_TIMEOUT, self.remote.shutdown())
                        .await
                        .map_err(|_| SshCompletionError::CleanupTimeout)?
                        .context("failed to join SSH transport actors")?;
                }
                Ok(())
            },
            async {
                if process_reaped {
                    return Ok(());
                }
                match tokio::time::timeout(PEER_CLEANUP_GRACE, self.child.wait()).await {
                    Ok(Ok(_)) => Ok(()),
                    Ok(Err(error)) => combine(
                        Err(anyhow::Error::new(error).context("failed to reap OpenSSH")),
                        terminate_child(&mut self.child).await,
                    ),
                    Err(_) => terminate_child(&mut self.child).await,
                }
            },
        );
        combine(transport, process)
    }
}

async fn terminate_child(child: &mut Child) -> Result<()> {
    let kill = child.start_kill().context("failed to terminate OpenSSH");
    let reaped = tokio::time::timeout(CLEANUP_TIMEOUT, child.wait())
        .await
        .map_err(|_| anyhow::Error::from(SshCompletionError::CleanupTimeout))
        .and_then(|result| {
            result
                .context("failed to reap terminated OpenSSH")
                .map(|_| ())
        });
    combine(kill, reaped)
}

fn combine(primary: Result<()>, secondary: Result<()>) -> Result<()> {
    match (primary, secondary) {
        (Err(primary), Err(secondary)) => {
            Err(SshCompletionError::Multiple { primary, secondary }.into())
        }
        (Err(error), _) | (_, Err(error)) => Err(error),
        (Ok(()), Ok(())) => Ok(()),
    }
}

fn ssh_arguments(target: &SshTarget, launch: &SshLaunchOptions) -> Vec<OsString> {
    // Terminal line discipline and echo cannot preserve the binary protocol.
    // Disable the remote PTY even when the alias requests one for interactive use.
    let mut args = vec![OsString::from("-T")];

    // Apart from that channel requirement, only explicit command-line overrides
    // are passed. OpenSSH resolves the user's configuration against the alias.
    if let Some(user) = &target.user {
        args.push(OsString::from("-l"));
        args.push(OsString::from(user));
    }
    if let Some(connect_timeout) = launch.connect_timeout {
        args.push(OsString::from("-o"));
        args.push(OsString::from(format!("ConnectTimeout={connect_timeout}")));
    }

    // One argv word alone does not prevent a "-oProxyCommand=..." alias from
    // becoming an OpenSSH option. End option parsing without rewriting the alias;
    // Host matching and all configuration resolution still belong to OpenSSH.
    args.push(OsString::from("--"));
    args.push(target.alias.clone());
    args.push(OsString::from("sy"));
    args.push(OsString::from("__serve"));
    args
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    async fn assert_process_gone(pid: u32) {
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let status = Command::new("/bin/kill")
                    .args(["-0", &pid.to_string()])
                    .stderr(Stdio::null())
                    .status()
                    .await
                    .unwrap();
                if !status.success() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("owned SSH child was not killed/reaped");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn handshake_error_terminates_and_reaps_spawned_process() {
        let root = tempfile::tempdir().unwrap();
        let pid_file = root.path().join("pid");
        let mut command = Command::new("/bin/sh");
        command.args(["-c", "printf '%s' \"$$\" > \"$PID_FILE\"; printf 'invalid handshake header................'; exec /bin/sleep 60"])
            .env("PID_FILE", &pid_file)
            .stdin(Stdio::piped()).stdout(Stdio::piped());
        let error = match SshRemoteSession::connect_command(
            command,
            SessionQuery::Source {
                path: root.path(),
                contents: true,
                intent: Default::default(),
            },
            RouterConfig::default(),
        )
        .await
        {
            Ok(_) => panic!("malformed handshake must fail"),
            Err(error) => error,
        };
        let message = error.to_string();
        assert!(message.contains(&format!(
            "SSH handshake failed (local sy {}, protocol {}",
            env!("CARGO_PKG_VERSION"),
            crate::protocol::SUPPORTED_VERSIONS
        )));
        assert!(message.contains("remote PATH"));
        let pid = std::fs::read_to_string(pid_file).unwrap().parse().unwrap();
        assert_process_gone(pid).await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn handshake_failure_reports_natural_exit_status() {
        let mut command = Command::new("/bin/sh");
        command
            .args(["-c", "exit 42"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped());
        let error = SshRemoteSession::connect_command(
            command,
            SessionQuery::Source {
                path: std::path::Path::new("."),
                contents: true,
                intent: Default::default(),
            },
            RouterConfig::default(),
        )
        .await
        .err()
        .unwrap();
        assert!(matches!(error.downcast_ref::<SshCompletionError>(),
            Some(SshCompletionError::HandshakeExit { status, .. }) if status.code() == Some(42)));
        assert!(error.to_string().contains("SSH handshake failed"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn intent_refusal_terminates_and_reaps_spawned_process() {
        use crate::protocol::{
            CapabilitySet, Frame, FrameKind, Platform, PreservationRequest, ServerHello,
            SessionIntent, SUPPORTED_VERSIONS,
        };
        let root = tempfile::tempdir().unwrap();
        let pid_file = root.path().join("pid");
        let hello_file = root.path().join("hello");
        let hello = ServerHello::new(
            SUPPORTED_VERSIONS.max,
            CapabilitySet::empty(),
            Platform::current(),
            "no-preservation",
        )
        .unwrap();
        let mut wire = Vec::new();
        crate::protocol::write_frame(
            &mut wire,
            &Frame::control(FrameKind::ServerHello, hello.encode().unwrap()).unwrap(),
        )
        .await
        .unwrap();
        std::fs::write(&hello_file, wire).unwrap();
        let mut command = Command::new("/bin/sh");
        command
            .args([
                "-c",
                "printf '%s' \"$$\" > \"$PID_FILE\"; /bin/cat \"$HELLO_FILE\"; exec /bin/sleep 60",
            ])
            .env("PID_FILE", &pid_file)
            .env("HELLO_FILE", &hello_file)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped());
        let result = SshRemoteSession::connect_command(
            command,
            SessionQuery::Source {
                path: &root.path().join("not-bound"),
                contents: true,
                intent: SessionIntent {
                    preservation: PreservationRequest {
                        hardlinks: true,
                        ..Default::default()
                    },
                    ..Default::default()
                },
            },
            RouterConfig::default(),
        )
        .await;
        let error = match result {
            Ok(session) => {
                session.abort().await.unwrap();
                panic!("unavailable minimum was accepted")
            }
            Err(error) => error,
        };
        let pid = std::fs::read_to_string(pid_file).unwrap().parse().unwrap();
        assert_process_gone(pid).await;
        assert!(matches!(
            error.downcast_ref::<crate::remote::runtime::RemoteSessionError>(),
            Some(crate::remote::runtime::RemoteSessionError::Control(
                crate::remote::RemoteError::PreservationUnavailable {
                    feature: "hardlinks"
                }
            ))
        ));
        assert!(!root.path().join("not-bound").exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn completion_retains_transport_failure_and_child_exit_or_deadline() {
        use crate::protocol::{
            write_frame, CapabilitySet, Frame, FrameKind, Platform, ServerHello, SessionReady,
            SourceShape, SUPPORTED_VERSIONS,
        };
        for stalls in [false, true] {
            let root = tempfile::tempdir().unwrap();
            let pid_file = root.path().join("pid");
            let hello_file = root.path().join("hello-ready");
            let failure_file = root.path().join("invalid-control");
            let hello = ServerHello::new(
                SUPPORTED_VERSIONS.max,
                CapabilitySet::empty(),
                Platform::current(),
                "completion-test",
            )
            .unwrap();
            let mut ready = SessionReady::new(CapabilitySet::empty(), 1);
            ready.source_shape = Some(SourceShape::Directory { basename: None });
            let mut wire = Vec::new();
            for (kind, payload) in [
                (FrameKind::ServerHello, hello.encode().unwrap()),
                (FrameKind::SessionReady, ready.encode().unwrap()),
            ] {
                write_frame(&mut wire, &Frame::control(kind, payload).unwrap())
                    .await
                    .unwrap();
            }
            std::fs::write(&hello_file, wire).unwrap();
            let mut invalid = Vec::new();
            write_frame(
                &mut invalid,
                &Frame::control(FrameKind::SessionReady, bytes::Bytes::new()).unwrap(),
            )
            .await
            .unwrap();
            std::fs::write(&failure_file, invalid).unwrap();
            let mut command = Command::new("/bin/sh");
            command.args(["-c", if stalls {
                "printf '%s' \"$$\" > \"$PID_FILE\"; /bin/cat \"$HELLO_FILE\"; /bin/cat >/dev/null; /bin/cat \"$FAILURE_FILE\"; exec /bin/sleep 60"
            } else {
                "printf '%s' \"$$\" > \"$PID_FILE\"; /bin/cat \"$HELLO_FILE\"; /bin/cat >/dev/null; /bin/cat \"$FAILURE_FILE\"; exit 27"
            }])
                .env("PID_FILE", &pid_file).env("HELLO_FILE", &hello_file).env("FAILURE_FILE", &failure_file)
                .stdin(Stdio::piped()).stdout(Stdio::piped());
            let session = SshRemoteSession::connect_command(
                command,
                SessionQuery::Source {
                    path: root.path(),
                    contents: true,
                    intent: Default::default(),
                },
                RouterConfig::default(),
            )
            .await
            .unwrap();
            let error = session.finish().await.unwrap_err();
            let pid = std::fs::read_to_string(pid_file).unwrap().parse().unwrap();
            assert_process_gone(pid).await;
            let rendered = error.to_string();
            assert_eq!(
                rendered
                    .matches("unexpected control frame: SessionReady")
                    .count(),
                1,
                "{rendered}"
            );
            if stalls {
                assert!(
                    rendered.contains("completion exceeded its shutdown deadline"),
                    "{rendered}"
                );
                assert!(
                    !rendered.contains("OpenSSH exited unsuccessfully"),
                    "our termination is not a peer failure: {rendered}"
                );
            } else {
                assert!(
                    rendered.contains("OpenSSH exited unsuccessfully"),
                    "lost peer exit: {rendered}"
                );
                assert!(rendered.contains("27"), "{rendered}");
            }
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn transport_deadline_retains_already_reaped_child_failure() {
        let root = tempfile::tempdir().unwrap();
        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let (reader, writer) = tokio::io::split(client_io);
        let (mut server_reader, mut server_writer) = tokio::io::split(server_io);
        let (remote, opened) = tokio::join!(
            ClientRemoteSession::connect(
                reader,
                writer,
                SessionQuery::Source {
                    path: root.path(),
                    contents: true,
                    intent: Default::default(),
                },
                RouterConfig::default()
            ),
            crate::remote::server_handshake(&mut server_reader, &mut server_writer),
        );
        let opened = opened.unwrap();
        // Keep the independent transport open after a real child's known exit.
        // The process-pipe test above covers the opposite partial-completion order.
        let mut child = Command::new("/bin/sh")
            .args(["-c", "exit 27"])
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let pid = child.id().unwrap();
        assert_eq!(child.wait().await.unwrap().code(), Some(27));
        let session = SshRemoteSession {
            child,
            remote: remote.unwrap(),
        };
        let error = session.finish().await.unwrap_err();
        drop(server_writer);
        drop(server_reader);
        drop(opened);
        assert_process_gone(pid).await;
        let rendered = error.to_string();
        assert!(
            rendered.contains("completion exceeded its shutdown deadline"),
            "{rendered}"
        );
        assert!(
            rendered.contains("OpenSSH exited unsuccessfully"),
            "lost completed child result: {rendered}"
        );
        assert!(rendered.contains("27"), "{rendered}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn drop_and_cancelled_finish_keep_emergency_child_cleanup() {
        use crate::remote::runtime::ServerRemoteSession;
        for cancel_finish in [false, true] {
            let root = tempfile::tempdir().unwrap();
            let (client_io, server_io) = tokio::io::duplex(64 * 1024);
            let (reader, writer) = tokio::io::split(client_io);
            let (server_reader, server_writer) = tokio::io::split(server_io);
            let (client, server) = tokio::join!(
                ClientRemoteSession::connect(
                    reader,
                    writer,
                    crate::remote::operand::SessionQuery::Source {
                        path: root.path(),
                        contents: true,
                        intent: Default::default()
                    },
                    RouterConfig::default()
                ),
                ServerRemoteSession::accept(server_reader, server_writer, RouterConfig::default()),
            );
            let mut server = server.unwrap();
            // Here the duplex holds the negotiated transport open while the
            // real sleeping subprocess exercises only emergency ownership.
            // CLI process-pipe tests cover ordinary responses and exit status.
            let child = Command::new("/bin/sleep")
                .arg("60")
                .kill_on_drop(true)
                .spawn()
                .unwrap();
            let pid = child.id().unwrap();
            let session = SshRemoteSession {
                child,
                remote: client.unwrap(),
            };
            if cancel_finish {
                assert!(
                    tokio::time::timeout(Duration::from_millis(50), session.finish())
                        .await
                        .is_err()
                );
            } else {
                drop(session);
            }
            assert_process_gone(pid).await;
            server.shutdown().await.unwrap();
        }
    }

    #[test]
    fn concurrent_failure_display_keeps_both_context_chains() {
        let error =
            combine(
                Err(anyhow::Error::new(std::io::Error::other("first cause"))
                    .context("first context")),
                Err(anyhow::Error::new(std::io::Error::other("second cause"))
                    .context("second context")),
            )
            .unwrap_err();
        let rendered = error.to_string();
        for cause in [
            "first context",
            "first cause",
            "second context",
            "second cause",
        ] {
            assert!(rendered.contains(cause), "lost {cause}: {rendered}");
        }
    }

    #[test]
    fn launcher_treats_option_looking_alias_as_destination() {
        for alias in ["-p2222", "-oProxyCommand=echo marker", "-Falternate-config"] {
            let target = SshTarget::new(alias, Some("alice".to_owned()));
            assert_eq!(
                ssh_arguments(&target, &SshLaunchOptions::default()),
                ["-T", "-l", "alice", "--", alias, "sy", "__serve"].map(OsString::from)
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn openssh_option_looking_alias_does_not_change_port_or_destination() {
        // -G projects configuration without connecting or executing a proxy.
        // Ignore user/system config only for this child; never rewrite either.
        let target = SshTarget::new("-p2222", None);
        let output = std::process::Command::new("ssh")
            .args(["-G", "-F", "/dev/null"])
            .args(ssh_arguments(&target, &SshLaunchOptions::default()))
            .output()
            .expect("OpenSSH is required for the connector's argument contract");
        if output.status.success() {
            let config = std::str::from_utf8(&output.stdout).unwrap();
            assert!(config.lines().any(|line| line == "host -p2222"), "{config}");
            assert!(config.lines().any(|line| line == "port 22"), "{config}");
        } else {
            let error = String::from_utf8_lossy(&output.stderr);
            assert!(
                error.contains("hostname contains invalid characters"),
                "{error}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn openssh_binary_channel_disables_forced_pty_without_rebuilding_configuration() {
        let target = SshTarget::new("test-peer", Some("alice".to_owned()));
        let launch = SshLaunchOptions {
            connect_timeout: Some(10),
        };
        // Project a conflicting terminal preference without making a connection.
        let output = std::process::Command::new("ssh")
            .args([
                "-G",
                "-F",
                "/dev/null",
                "-o",
                "RequestTTY=force",
                "-o",
                "Compression=yes",
            ])
            .args(ssh_arguments(&target, &launch))
            .output()
            .expect("OpenSSH is required for the connector's channel contract");
        assert!(
            output.status.success(),
            "{}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
        let config = std::str::from_utf8(&output.stdout).unwrap();
        for expected in [
            "requesttty false",
            "host test-peer",
            "user alice",
            "connecttimeout 10",
            "compression yes",
        ] {
            assert!(
                config.lines().any(|line| line == expected),
                "missing {expected}: {config}"
            );
        }
    }

    #[test]
    fn launcher_passes_alias_untouched_with_private_agent() {
        // The alias is one argv word: no shell, no parsing, no reconstruction.
        // Even hostile-looking aliases belong to OpenSSH's own resolution.
        let target = SshTarget::new("host alias;$(touch /tmp/pwn)", Some("alice".to_string()));
        let args = ssh_arguments(&target, &SshLaunchOptions::default());

        assert_eq!(
            &args[args.len() - 3..],
            [
                OsString::from("host alias;$(touch /tmp/pwn)"),
                OsString::from("sy"),
                OsString::from("__serve"),
            ]
        );
        assert_eq!(&args[1..3], [OsString::from("-l"), OsString::from("alice")]);
    }

    #[test]
    fn launcher_defers_configuration_to_openssh() {
        let target = SshTarget::new("gh", None);
        let args = ssh_arguments(&target, &SshLaunchOptions::default());
        let rendered: Vec<String> = args
            .iter()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();

        // Port, identities, jump hosts, control masters, and compression all
        // come from the user's ssh_config; sy must not reconstruct them.
        for reconstructed in ["-p", "-i", "-J", "-C", "-o", "-l"] {
            assert!(
                !rendered.iter().any(|arg| arg == reconstructed),
                "{reconstructed} must not be synthesized from ssh_config"
            );
        }
        // No remote root on argv: roots are protocol data.
        assert!(!rendered.iter().any(|arg| arg.contains("/remote/root")));
        // No user: OpenSSH applies the alias's own User= (or the local user).
        assert_eq!(rendered, vec!["-T", "--", "gh", "sy", "__serve"]);
    }

    #[test]
    fn contimeout_maps_to_openssh_connect_timeout() {
        let target = SshTarget::new("host.example", None);
        let launch = SshLaunchOptions {
            connect_timeout: Some(10),
        };
        let args = ssh_arguments(&target, &launch);
        let options: Vec<String> = args
            .iter()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            options,
            vec![
                "-T",
                "-o",
                "ConnectTimeout=10",
                "--",
                "host.example",
                "sy",
                "__serve"
            ]
        );
    }
}
