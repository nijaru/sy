//! Main-group publication and independent optional SOURCE retirement.
use super::*;
use crate::engine::group::CompletedGroup;
use crate::engine::hardlink_runtime::intent::destination;
use crate::engine::hardlink_runtime::{GroupError, HardlinkGroupPlan};

impl SyncExecutor {
    pub(super) async fn execute_whole_group(
        &self,
        group: &mut HardlinkGroupPlan<'_>,
        policy: ExecutionPolicy,
    ) -> Result<()> {
        let permit = self
            .scheduler
            .acquire(ResourceRequest {
                active_files: 1,
                buffered_bytes: FILE_WORKING_SET,
                metadata_ops: 1,
                cpu_tasks: 1,
                network_writes: self.endpoints.network_writes(),
            })
            .await?;
        self.endpoints.validate_destination().await?;
        let mut options = self.file_options();
        options.verify |= self.remove_source_files;
        let completed = crate::engine::group::prepare(
            self.endpoints.source(),
            self.endpoints.destination(),
            group,
            policy,
            options,
            self.backup.clone(),
        )
        .await?
        .publish(group, self.reporter.as_deref())
        .await?;
        // Retirement hashing has independent admission, never a nested permit.
        drop(permit);
        if self.remove_source_files {
            self.defer_completed_group(group, &completed, policy)
                .await
                .map_err(|error| ExecutionError::GroupRetirement(Box::new(error)))?;
        }
        Ok(())
    }

    async fn defer_completed_group(
        &self,
        group: &HardlinkGroupPlan<'_>,
        completed: &CompletedGroup,
        policy: ExecutionPolicy,
    ) -> Result<()> {
        if let Some(size) = completed.retained_size() {
            return self
                .defer_retained_group(group, completed, policy, size)
                .await;
        }
        let _permit = self
            .scheduler
            .acquire(ResourceRequest {
                metadata_ops: 1,
                network_writes: self.endpoints.network_writes(),
                ..Default::default()
            })
            .await?;
        let mut members = group.members().await?;
        while let Some(member) = members.next().await? {
            let receipt = completed.receipt(&member).await?;
            self.remove_committed_source(&receipt, member.source())
                .await?;
        }
        Ok(())
    }

    // OLD supplied the bytes. These independent fingerprints are not copied
    // SOURCE receipts, and cannot authorize removal until the terminal replay.
    async fn defer_retained_group(
        &self,
        group: &HardlinkGroupPlan<'_>,
        completed: &CompletedGroup,
        policy: ExecutionPolicy,
        size: u64,
    ) -> Result<()> {
        let source_root = self.native_source("SOURCE removal")?;
        let options = self.fingerprint_options(policy);
        let _permit = self
            .scheduler
            .acquire(ResourceRequest {
                active_files: 1,
                buffered_bytes: options.buffered_bytes(),
                metadata_ops: 1,
                cpu_tasks: 1,
                network_writes: self.endpoints.network_writes(),
            })
            .await?;
        let mut members = group.members().await?;
        let first = members
            .next()
            .await?
            .ok_or(GroupError::Invalid("empty group"))?;
        let mut old = destination(&first)
            .cloned()
            .ok_or(GroupError::Invalid("missing retained OLD"))?;
        old.identity = Some(completed.proof(&first).await?.identity);
        old.size = size;
        let mut source_proof =
            existing::fingerprint(source_root.rooted(), first.source().clone(), options).await?;
        let mut destination_proof = self
            .endpoints
            .fingerprint_destination(&old, options)
            .await?;
        let mut members = group.members().await?;
        while let Some(member) = members.next().await? {
            let mut old = destination(&member)
                .cloned()
                .ok_or(GroupError::Invalid("missing retained OLD"))?;
            old.identity = Some(completed.proof(&member).await?.identity);
            old.size = size;
            let source = member.source().clone();
            let root = source_root.rooted();
            source_proof.binding = tokio::task::spawn_blocking(move || {
                existing::validate_path(&root, &source)?;
                root.entry_binding_blocking(&source.path)
                    .map_err(ExistingDestinationError::from)
            })
            .await
            .map_err(|error| crate::rooted_fs::RootedFsError::Worker(error.to_string()))??;
            destination_proof.binding = self
                .endpoints
                .revalidate_existing(
                    &old,
                    old.identity
                        .ok_or(GroupError::Invalid("missing completed identity"))?,
                )
                .await?;
            match existing::receipt(member.source(), &old, source_proof, destination_proof) {
                Ok(receipt) => self
                    .source_removals
                    .append_existing(member.source(), &receipt)
                    .await
                    .map_err(|error| {
                        ExecutionError::SourceRemoval(
                            source_root.path().join(member.source().path.as_path()),
                            std::io::Error::other(error),
                        )
                    })?,
                // Retaining OLD did not copy SOURCE. Unequal bytes or the
                // very same binding supply no independent removal eligibility.
                Err(
                    ExistingDestinationError::ContentMismatch(_)
                    | ExistingDestinationError::SameBinding(_),
                ) => {}
                Err(error) => return Err(error.into()),
            }
        }
        Ok(())
    }
}
