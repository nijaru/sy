//! Ordinary native files use the same staging/publication owner on long-lived
//! OS workers. Policy exceptions return unstarted to `execute`.
use super::*;
use crate::endpoint::{Endpoint, ExpectedDestination};
use crate::engine::controller::{DirectoryBatchResult, SyncPlanExecutor};
use crate::engine::work::TransferSummary;
use crate::rooted_fs::batch::BatchDirectory;
use std::os::fd::AsRawFd;

impl SyncExecutor {
    pub(super) fn batch_key<'a>(
        &self,
        action: &'a Action,
    ) -> Option<(&'a std::path::Path, &'a std::path::Path)> {
        let Action::TransferFile {
            source,
            destination_path,
            destination,
            ..
        } = action
        else {
            return None;
        };
        if source.hardlink_group.is_some()
            || self.compression.is_some()
            || destination
                .as_ref()
                .is_some_and(|old| !old.is_file() || old.identity.is_none())
            || !crate::engine::file::can_use_direct_local_fast_path(
                &self.endpoints.source(),
                &self.endpoints.destination(),
                source,
                destination.as_ref(),
                &self.file_options(),
                self.backup.as_ref(),
            )
        {
            return None;
        }
        let source_parent = source.path.as_path().parent()?;
        let destination_parent = destination_path.as_path().parent()?;
        // Root siblings need no extra pins. For nested files, keep the
        // ordinary constant-descriptor path in a constrained process.
        let depth_limit = match crate::resource::ProcessProfile::current() {
            crate::resource::ProcessProfile::Normal => crate::rooted_fs::batch::MAX_PINNED_DEPTH,
            crate::resource::ProcessProfile::Constrained => 0,
        };
        if source_parent.components().count() > depth_limit
            || destination_parent.components().count() > depth_limit
        {
            return None;
        }
        Some((source_parent, destination_parent))
    }

    pub(super) fn batch_blocking(
        &self,
        items: Vec<WorkItem<Action>>,
        runtime: &tokio::runtime::Handle,
    ) -> Vec<DirectoryBatchResult<Action, ExecutionError>> {
        // Files run sequentially within a batch. Reserve the maximum request
        // once, and retain it with the directory pins through the whole batch.
        // Waiting OS workers therefore retain neither descriptors nor stages.
        let resources = items.iter().map(WorkItem::resources).fold(
            ResourceRequest::default(),
            |bound, item| ResourceRequest {
                active_files: bound.active_files.max(item.active_files),
                buffered_bytes: bound.buffered_bytes.max(item.buffered_bytes),
                metadata_ops: bound.metadata_ops.max(item.metadata_ops),
                cpu_tasks: bound.cpu_tasks.max(item.cpu_tasks),
                network_writes: bound.network_writes.max(item.network_writes),
            },
        );
        let _permit = match runtime.block_on(self.scheduler.acquire(resources)) {
            Ok(permit) => permit,
            Err(error) => {
                self.cancel_mutations();
                return vec![DirectoryBatchResult::Completed(Err(error.into()))];
            }
        };
        let mut results = Vec::with_capacity(items.len());
        let mut directories = None;
        for item in items {
            let result = (|| -> Result<Option<TransferSummary>> {
                item.action().validate()?;
                let _work = self
                    .run_admission
                    .admit()
                    .map_err(|_| crate::rooted_fs::RootedFsError::CommitCancelled)?;
                if self.run_admission.is_closed() {
                    return Err(crate::rooted_fs::RootedFsError::CommitCancelled.into());
                }
                let Action::TransferFile {
                    source,
                    destination_path,
                    ..
                } = item.action()
                else {
                    return Ok(None);
                };
                if directories.is_none() {
                    let source_root = self.native_source("directory batch")?.rooted();
                    let destination_root = self
                        .endpoints
                        .native_destination()
                        .and_then(|destination| destination.endpoint().acquired_rooted_fs())
                        .ok_or_else(|| {
                            crate::error::SyncError::Config(
                                "directory batch needs an acquired destination".into(),
                            )
                        })?
                        .clone();
                    let source_parent = source_root.source_batch_directory(&source.path)?;
                    let destination_parent =
                        destination_root.destination_batch_directory(destination_path)?;
                    directories = Some((
                        source_root,
                        destination_root,
                        source_parent,
                        destination_parent,
                    ));
                }
                let (source_root, destination_root, source_parent, destination_parent) =
                    directories.as_ref().ok_or_else(|| {
                        crate::error::SyncError::Config("missing batch directories".into())
                    })?;
                self.copy_batch_file(
                    source_root,
                    destination_root,
                    source_parent,
                    destination_parent,
                    item.action(),
                )
            })();
            match result {
                Ok(Some(summary)) => results.push(DirectoryBatchResult::Completed(Ok(
                    WorkResult::Transfer(summary),
                ))),
                Ok(None) => results.push(DirectoryBatchResult::Fallback(item)),
                Err(error) => {
                    // Cut off sibling admission immediately on the OS worker,
                    // before the async coordinator next polls its results.
                    self.cancel_mutations();
                    results.push(DirectoryBatchResult::Completed(Err(error)));
                    break;
                }
            }
        }
        results
    }

    fn copy_batch_file(
        &self,
        source_root: &crate::rooted_fs::RootedFs,
        destination_root: &crate::rooted_fs::RootedFs,
        source_parent: &BatchDirectory,
        destination_parent: &Arc<BatchDirectory>,
        action: &Action,
    ) -> Result<Option<TransferSummary>> {
        let Action::TransferFile {
            source,
            destination_path,
            destination,
            metadata,
        } = action
        else {
            return Ok(None);
        };
        let expected = destination
            .as_ref()
            .map_or(ExpectedDestination::Absent, |old| {
                ExpectedDestination::Unchanged(
                    old.identity
                        .expect("batch qualification requires destination identity"),
                )
            });
        if !destination_parent.ordinary_destination(destination_root, destination_path, expected)? {
            return Ok(None);
        }
        let input = source_parent.open_source(source_root, &source.path)?;
        if input.metadata.size != source.size
            || crate::endpoint::source_identity::stat_identity(
                &input.stat,
                crate::engine::domain::EntryKind::File,
            ) != source.identity
        {
            return Err(source_root.changed_source_read(&source.path).into());
        }
        let source_endpoint = self.native_source("directory batch")?;
        let destination_endpoint = self
            .endpoints
            .native_destination()
            .expect("batch requires native destination")
            .endpoint();
        if source_endpoint.endpoint().capabilities().sparse
            && destination_endpoint.capabilities().sparse
            && source.size > 4096
            && u64::try_from(input.stat.st_blocks)
                .map_err(|error| crate::error::SyncError::Io(std::io::Error::other(error)))?
                .saturating_mul(512)
                < source.size.saturating_sub(4096)
            && crate::endpoint::local::sparse_extent_map_has_holes(
                input.file.as_raw_fd(),
                source.size,
            )
            .unwrap_or(false)
        {
            return Ok(None);
        }
        let resolved = metadata
            .resolve(&input.metadata)
            .map_err(crate::engine::file::FileError::from)?;
        let mut staged = destination_parent.fresh_stage(
            destination_root,
            destination_path,
            expected,
            source_parent,
            source,
            &input.file,
        )?;
        let prepared = (|| -> std::result::Result<u64, crate::rooted_fs::RootedFsError> {
            let bytes = staged.copy_bytes(&input.file, source.size)?;
            if bytes != source.size {
                return Err(source_root.changed_source_read(&source.path));
            }
            source_parent.finish_source(source_root, &source.path, input)?;
            Ok(bytes)
        })();
        let bytes = match prepared {
            Ok(bytes) => bytes,
            Err(operation) => {
                return Err(match staged.abort() {
                    Ok(()) => operation,
                    Err(abort) => crate::rooted_fs::RootedFsError::StagingOperationAbortFailed {
                        operation: operation.to_string(),
                        abort: abort.to_string(),
                    },
                }
                .into())
            }
        };
        // SOURCE is closed before opening a clone or setting metadata.
        let mut staged = staged.into_staged()?;
        if let Err(operation) = staged
            .apply_metadata_blocking(resolved.unix_mode, resolved.modified)
            .and_then(|()| staged.prepare_publication_blocking())
        {
            return Err(match staged.abort() {
                Ok(()) => operation,
                Err(abort) => crate::rooted_fs::RootedFsError::StagingOperationAbortFailed {
                    operation: operation.to_string(),
                    abort: abort.to_string(),
                },
            }
            .into());
        }
        staged.commit_finalized_blocking(&self.run_admission)?;
        crate::engine::file::report_transfer(
            self.reporter.as_deref(),
            destination.is_some(),
            destination_path,
            source.size,
            bytes,
            false,
        );
        Ok(Some(TransferSummary {
            file_size: source.size,
            digest: [0; 32],
            literal_bytes: bytes,
            reused_bytes: 0,
        }))
    }
}
