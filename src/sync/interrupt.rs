use super::policy::map_io;
use crate::error::Result;
use std::future::Future;

#[cfg(feature = "ssh")]
use {
    super::{policy::sync_reporter, SyncConfig},
    std::sync::Arc,
    sy::remote::{runtime::ClientRemoteHandle, ssh::SshCompletionError},
    sy::sync::output::SyncReporter,
};

#[cfg(feature = "ssh")]
pub(super) struct SshRun {
    pub reporter: Arc<SyncReporter>,
    pub interrupt: Interrupt,
}

#[cfg(feature = "ssh")]
impl SshRun {
    pub(super) fn start(config: &SyncConfig) -> Result<Self> {
        Ok(Self {
            reporter: sync_reporter(config),
            interrupt: Interrupt::listen()?,
        })
    }

    #[cfg(test)]
    pub(super) fn for_test(config: &SyncConfig) -> Self {
        Self {
            reporter: sync_reporter(config),
            interrupt: Interrupt(None),
        }
    }
}

#[cfg(unix)]
type Signal = tokio::signal::unix::Signal;
#[cfg(windows)]
type Signal = tokio::signal::windows::CtrlC;

/// Register before starting owned work. One listener spans local planning
/// and execution, or the SSH handshake through the connector's final exit.
pub(super) struct Interrupt(Option<Signal>);

impl Interrupt {
    pub(super) fn listen() -> Result<Self> {
        #[cfg(unix)]
        let signal = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt());
        #[cfg(windows)]
        let signal = tokio::signal::windows::ctrl_c();
        Ok(Self(Some(signal.map_err(map_io)?)))
    }

    pub(super) async fn wait(&mut self) {
        if let Some(signal) = &mut self.0 {
            if signal.recv().await.is_some() {
                return;
            }
        }
        std::future::pending().await
    }

    pub(super) async fn controller_stop(&mut self) -> std::io::Result<()> {
        self.wait().await;
        Ok(())
    }

    pub(super) async fn during_local_preflight<T>(
        &mut self,
        stop_work: impl FnOnce(),
        preflight: impl Future<Output = Result<T>>,
    ) -> Result<T> {
        tokio::pin!(preflight);
        tokio::select! {
            biased;
            () = self.wait() => {
                stop_work();
                // Do not drop the planner: it owns both scan producers and
                // may be awaiting fallible native work.
                let interrupted = "local sync interrupted before execution";
                match preflight.await {
                    Ok(_) => Err(std::io::Error::new(std::io::ErrorKind::Interrupted, interrupted).into()),
                    Err(error) => Err(map_io(anyhow::Error::new(error).context(interrupted))),
                }
            }
            result = &mut preflight => result,
        }
    }

    #[cfg(feature = "ssh")]
    pub(super) async fn during_preflight<T>(
        &mut self,
        remote: &ClientRemoteHandle,
        preflight: impl Future<Output = Result<T>>,
    ) -> Result<T> {
        tokio::pin!(preflight);
        tokio::select! {
            biased;
            () = self.wait() => {
                // Stop new requests and wake any in-flight ones, but keep
                // polling the owner so native work and scanners can drain.
                remote.cancel_requests();
                match preflight.await {
                    Ok(_) => Err(map_io(SshCompletionError::Interrupted)),
                    Err(error) => Err(map_io(anyhow::Error::new(error)
                        .context(SshCompletionError::Interrupted))),
                }
            }
            result = &mut preflight => result,
        }
    }
}
