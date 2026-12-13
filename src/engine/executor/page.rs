//! One joined native writer per ready page, never one open stage per request.
use super::*;
use crate::engine::controller::SyncPlanExecutor;
use crate::engine::file::FileError;
use crate::remote::fetch_page::{self, Capture};
use crate::remote::publish_page;
use crate::rooted_fs::RootedFsError;

#[cfg(all(test, feature = "ssh"))]
mod tests;

impl SyncExecutor {
    pub(super) async fn run_page(
        self: &Arc<Self>,
        items: Vec<WorkItem<Action>>,
    ) -> Result<Vec<Result<WorkResult>>> {
        if let EndpointPair::Push {
            source,
            destination,
        } = &self.endpoints
        {
            for item in &items {
                item.action().validate()?;
            }
            let root = source.clone();
            let peer = destination.peer_platform();
            let reader = self
                .page_workers
                .as_ref()
                .expect("page mode")
                .acquire()
                .await
                .map_err(|_| RootedFsError::CommitCancelled)?;
            let orders =
                tokio::task::spawn_blocking(move || publish_page::capture(root, peer, items))
                    .await
                    .map_err(|e| RootedFsError::Worker(e.to_string()))?
                    .map_err(FileError::from)?;
            drop(reader);
            let receipt =
                publish_page::publish(&destination.sender(), &orders, &self.run_admission)
                    .await
                    .map_err(FileError::from)?;
            let mut results = Vec::with_capacity(orders.files.len());
            for (path, summary) in orders.files.into_iter().take(receipt.confirmed) {
                crate::engine::file::report_transfer(
                    self.reporter.as_deref(),
                    false,
                    &path,
                    summary.file_size,
                    summary.literal_bytes,
                    false,
                );
                results.push(Ok(WorkResult::Transfer(summary)));
            }
            if let Some(detail) = receipt.failure {
                self.cancel_mutations();
                results.push(Err(FileError::from(
                    crate::remote::transfer::RemoteTransferError::PeerPublication(detail),
                )
                .into()));
            }
            return Ok(results);
        }
        let EndpointPair::Pull {
            source: remote,
            destination,
        } = &self.endpoints
        else {
            return Err(ExecutionError::NativeDestinationRequired);
        };
        let root = destination.rooted().await?;
        let mut parent = None;
        let mut has_siblings = false;
        let mut requests = Vec::with_capacity(items.len());
        for item in &items {
            item.action().validate()?;
            let Action::TransferFile {
                source,
                destination_path,
                ..
            } = item.action()
            else {
                return Err(
                    crate::error::SyncError::Config("invalid file page action".into()).into(),
                );
            };
            let directory = destination_path.as_path().parent();
            has_siblings |= parent.replace(directory) == Some(directory);
            requests.push(fetch_page::request(source).map_err(FileError::from)?);
        }
        let captures = fetch_page::fetch(&remote.sender(), remote.peer_platform(), &requests)
            .await
            .map_err(FileError::from)?;
        let _writer = self
            .page_workers
            .as_ref()
            .expect("page mode")
            .acquire()
            .await
            .map_err(|_| RootedFsError::CommitCancelled)?;
        // Drain only the page's own pool, not a fresh tree's session pool.
        // Keep the writer permit until cleanup has joined, even on failure.
        let cleanup = if has_siblings {
            root.sibling_staging()
        } else {
            None
        };
        let root = cleanup.clone().unwrap_or(root);
        let executor = Arc::clone(self);
        let result = tokio::task::spawn_blocking(move || {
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
        .await;
        let mut results = match result {
            Ok(results) => results,
            Err(error) => {
                self.cancel_mutations();
                vec![Err(RootedFsError::Worker(error.to_string()).into())]
            }
        };
        if let Some(root) = cleanup {
            if let Err(error) = root.drain_staging().await {
                self.cancel_mutations();
                results.push(Err(error.into()));
            }
        }
        Ok(results)
    }

    fn apply_capture(
        &self,
        root: &crate::rooted_fs::RootedFs,
        action: Action,
        capture: Capture,
    ) -> Result<WorkResult> {
        let Action::TransferFile {
            destination_path,
            destination,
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
        let stage = match destination {
            None => root.begin_verified_create_blocking(&destination_path)?,
            Some(old) => {
                let identity = old
                    .identity
                    .ok_or_else(|| FileError::MissingDestination(old.path))?;
                // Directory preparation has drained. Open the sealed parent once;
                // an update must not enter the recursive mkdir path or recreate it.
                root.verify_root_path_blocking()?;
                root.begin_staged_file_with_expectation_blocking(
                    &destination_path,
                    crate::endpoint::ExpectedDestination::Unchanged(identity),
                )?
            }
        };
        let stage = crate::remote::transfer::prepare_literal(
            stage,
            resolved,
            &capture.bytes,
            &capture.summary.digest,
        )
        .map_err(FileError::from)?;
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
