//! One joined native writer per ready page, never one open stage per request.
use super::*;
use crate::engine::controller::SyncPlanExecutor;
use crate::engine::file::FileError;
use crate::remote::fetch_page::{self, Capture};
use crate::rooted_fs::RootedFsError;
use std::io::Write;

#[cfg(all(test, feature = "ssh"))]
mod tests;

impl SyncExecutor {
    pub(super) async fn run_page(
        self: &Arc<Self>,
        items: Vec<WorkItem<Action>>,
    ) -> Result<Vec<Result<WorkResult>>> {
        let EndpointPair::Pull {
            source: remote,
            destination,
        } = &self.endpoints
        else {
            return Err(ExecutionError::NativeDestinationRequired);
        };
        let root = destination.rooted().await?;
        let mut requests = Vec::with_capacity(items.len());
        for item in &items {
            item.action().validate()?;
            let Action::TransferFile {
                source,
                destination: None,
                ..
            } = item.action()
            else {
                return Err(
                    crate::error::SyncError::Config("invalid file page action".into()).into(),
                );
            };
            requests.push(fetch_page::request(source).map_err(FileError::from)?);
        }
        let captures = fetch_page::fetch(&remote.sender(), remote.peer_platform(), &requests)
            .await
            .map_err(FileError::from)?;
        let _writer = self
            .page_writers
            .as_ref()
            .expect("page mode")
            .acquire()
            .await
            .map_err(|_| RootedFsError::CommitCancelled)?;
        let executor = Arc::clone(self);
        tokio::task::spawn_blocking(move || {
            let mut results = Vec::with_capacity(items.len());
            for (item, capture) in items.into_iter().zip(captures) {
                let result = executor.apply_capture(&root, item.into_action(), capture);
                let failed = result.is_err();
                results.push(result);
                if failed {
                    executor.cancel_mutations();
                    break;
                }
            }
            results
        })
        .await
        .map_err(|error| RootedFsError::Worker(error.to_string()).into())
    }

    fn apply_capture(
        &self,
        root: &crate::rooted_fs::RootedFs,
        action: Action,
        capture: Capture,
    ) -> Result<WorkResult> {
        let Action::TransferFile {
            destination_path,
            metadata,
            ..
        } = action
        else {
            unreachable!("checked page actions")
        };
        let _work = self
            .run_admission
            .admit()
            .map_err(|_| RootedFsError::CommitCancelled)?;
        let resolved = metadata.resolve(&capture.metadata)?;
        let mut stage = root.begin_local_staged_file_blocking(
            &destination_path,
            crate::endpoint::ExpectedDestination::Absent,
        )?;
        let prepare = (|| -> Result<()> {
            stage
                .file_mut()
                .write_all(&capture.bytes)
                .map_err(RootedFsError::Io)?;
            stage.apply_preservation_blocking(resolved.unix_mode, resolved.modified, None, None)?;
            if stage.staged_hash_blocking()?.as_bytes() != &capture.summary.digest {
                return Err(FileError::from(
                    crate::remote::transfer::RemoteTransferError::DigestMismatch,
                )
                .into());
            }
            stage.prepare_publication_blocking()?;
            Ok(())
        })();
        if let Err(operation) = prepare {
            return Err(match stage.abort() {
                Ok(()) => operation,
                Err(abort) => RootedFsError::StagingOperationAbortFailed {
                    operation: operation.to_string(),
                    abort: abort.to_string(),
                }
                .into(),
            });
        }
        stage.commit_finalized_blocking(&self.run_admission)?;
        crate::engine::file::report_transfer(
            self.reporter.as_deref(),
            false,
            &destination_path,
            capture.summary.file_size,
            capture.summary.literal_bytes,
            false,
        );
        Ok(WorkResult::Transfer(capture.summary))
    }
}
