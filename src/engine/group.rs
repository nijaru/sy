//! Groups use closed SOURCE capture, or closed metadata with retained OLD bytes.
//! Candidate validation, actual input custody and late DEST checks are distinct.
use super::backup::FileBackup;
use super::domain::{Entry, SyncOp};
use super::file::{FileOptions, FilePlan, PreparedGroupInput};
use super::hardlink_runtime::intent::{destination, GroupIntent};
use super::hardlink_runtime::{GroupError, HardlinkGroupPlan};
use super::planner::ExecutionPolicy;
use super::work::{TransferSummary, WorkResult};
use crate::endpoint::connected::SourceReceipt;
use crate::endpoint::destination::{Destination, DestinationError};
use crate::endpoint::destination_group::{
    FinalizedGroup, GroupDestination, NativeGroup, NativeMetadataGroup, RetainedGroupPreparation,
};
use crate::endpoint::io::VerificationStatus;
use crate::endpoint::publication::PublicationAdmission;
use crate::endpoint::receipt::PublishedDestinationReceipt;
use crate::endpoint::source::Source;
use crate::endpoint::source::SourceError;
use crate::endpoint::transfer::{MetadataIntent, ModeIntent};
use crate::endpoint::{Endpoint, ExpectedDestination};
use crate::rooted_fs::RootedFsError;
use std::sync::Arc;

#[derive(Debug, thiserror::Error)]
#[error(transparent)]
pub struct GroupOperationError(GroupCause);

#[derive(Debug, thiserror::Error)]
enum GroupCause {
    #[error(transparent)]
    File(#[from] super::file::FileError),
    #[error(transparent)]
    Membership(#[from] GroupError),
    #[error("{0}")]
    Source(#[from] SourceError),
    #[error("{0}")]
    Candidate(#[from] crate::remote::group::GroupError),
    #[error(transparent)]
    Destination(#[from] DestinationError),
    #[error(transparent)]
    Rooted(#[from] RootedFsError),
    #[error("group published, but the SOURCE acknowledgement failed: {0}")]
    Acknowledgement(#[source] crate::remote::transfer::RemoteTransferError),
    #[error("group operation failed ({operation}); private cleanup also failed ({abort})")]
    Cleanup {
        operation: Box<GroupCause>,
        abort: Box<GroupCause>,
    },
    #[error("group failed after {published} confirmed publications: {source}")]
    Partial {
        published: u64,
        source: Box<GroupCause>,
    },
}
type Result<T> = std::result::Result<T, GroupCause>;

impl GroupOperationError {
    pub(crate) fn is_source_change(&self) -> bool {
        use super::source_change;
        match &self.0 {
            GroupCause::File(error) => error.is_source_change(),
            GroupCause::Source(error) => error.is_source_change(),
            GroupCause::Destination(error) => error.is_source_change(),
            GroupCause::Rooted(error) => source_change::rooted(error),
            GroupCause::Candidate(crate::remote::group::GroupError::Source(error)) => match error {
                crate::remote::source_file::SourceFileError::Changed { .. } => true,
                crate::remote::source_file::SourceFileError::Rooted(error) => {
                    source_change::rooted(error)
                }
                _ => false,
            },
            _ => false,
        }
    }
}

#[must_use = "prepared groups must be published or aborted"]
pub(crate) struct PreparedGroup {
    state: PreparedGroupState,
    run_admission: Arc<PublicationAdmission>,
}

#[expect(
    clippy::large_enum_variant,
    reason = "Only bounded active groups own these inline, descriptor-free input completions; avoid a per-group allocation solely for variant size."
)]
enum PreparedGroupState {
    Publication {
        destination: GroupDestination,
        flags: Option<u32>,
        summary: Option<TransferSummary>,
        bytes: CompletedBytes,
        source_receipt: Option<SourceReceipt>,
        changed: bool,
    },
    Unchanged {
        destination: NativeMetadataGroup,
        size: u64,
    },
}

pub(crate) struct CompletedGroup {
    destination: CompletedDestination,
    bytes: CompletedBytes,
}

enum CompletedDestination {
    Published(FinalizedGroup),
    Unchanged(NativeMetadataGroup),
}

enum CompletedBytes {
    Source(
        VerificationStatus,
        Option<crate::endpoint::source_input::CopiedInput>,
    ),
    Retained {
        size: u64,
    },
}

pub(crate) async fn prepare(
    source: Source<'_>,
    destination_role: Destination<'_>,
    group: &HardlinkGroupPlan<'_>,
    policy: ExecutionPolicy,
    mut options: FileOptions,
    backup: Option<FileBackup>,
) -> std::result::Result<PreparedGroup, GroupOperationError> {
    async {
        let run_admission = Arc::clone(&options.run_admission);
        let _work = run_admission
            .admit()
            .map_err(|_| RootedFsError::CommitCancelled)?;
        if matches!(
            (&source, &destination_role),
            (Source::Connected(_), Destination::Connected(_))
        ) {
            return Err(
                GroupError::Invalid("connected-to-connected groups are unsupported").into(),
            );
        }
        options.hardlinks = false; // This owner, not ordinary-file lowering, owns membership.
        let capabilities = match &destination_role {
            Destination::Native(endpoint) => endpoint.capabilities(),
            Destination::Connected(endpoint) => endpoint.remote.capabilities(),
        };
        if !capabilities.preserve_hardlinks {
            return Err(GroupError::Invalid("destination cannot publish hardlinks").into());
        }
        if let Source::Connected(endpoint) = &source {
            if !endpoint.remote.capabilities().preserve_hardlinks {
                return Err(
                    GroupError::Invalid("source cannot validate hardlink candidates").into(),
                );
            }
        }
        let mut members = group.members().await?;
        let first = members
            .next()
            .await?
            .ok_or(GroupError::Invalid("empty group"))?;
        let mut intent = GroupIntent::new(&first);
        validate_member(&first, first.source())?;
        while let Some(member) = members.next().await? {
            validate_member(&member, first.source())?;
            intent.include(&member);
        }
        if intent.canonical_source {
            super::file::validate_endpoints(&source, &destination_role, &options)?;
        } else {
            source.validate_metadata(options.capture)?;
            destination_role.validate_metadata(options.capture)?;
        }
        let rooted = match &destination_role {
            Destination::Native(endpoint) => Some(
                endpoint
                    .rooted_fs(false)
                    .await
                    .map_err(super::file::FileError::from)?,
            ),
            Destination::Connected(_) => None,
        };
        // A fulfilled retained group has no replacement to back up. This is
        // a closed comparison capsule, like planning metadata: if work remains,
        // discard it and capture setters anew only after all backups finish.
        if !intent.canonical_source && backup.is_some() {
            let captured = source
                .capture_metadata(first.source(), options.capture)
                .await?;
            let update =
                super::metadata::resolve(captured, policy).map_err(super::file::FileError::from)?;
            let old = destination(&first).ok_or(GroupError::Invalid("missing retained OLD"))?;
            if let Some(state) = retained_state(
                &destination_role,
                rooted.as_ref(),
                group,
                old,
                update,
                &options,
                true,
            )
            .await?
            {
                let prepared = PreparedGroup {
                    state,
                    run_admission: Arc::clone(&run_admission),
                };
                if let Err(operation) = probe_candidates(&source, group, first.source()).await {
                    return match prepared.abort().await {
                        Ok(()) => Err(operation),
                        Err(abort) => Err(GroupCause::Cleanup {
                            operation: Box::new(operation),
                            abort: Box::new(abort.0),
                        }),
                    };
                }
                return Ok(prepared);
            }
        }
        if let Some(backup) = backup {
            let mut members = group.members().await?;
            while let Some(member) = members.next().await? {
                if let Some(old) = destination(&member).filter(|old| old.is_file()) {
                    backup
                        .prepare(
                            &destination_role,
                            &old.path,
                            old.identity
                                .ok_or(GroupError::Invalid("missing OLD identity"))?,
                        )
                        .await?;
                }
            }
        }
        let _capture = run_admission
            .admit()
            .map_err(|_| RootedFsError::CommitCancelled)?;
        probe_candidates(&source, group, first.source()).await?;
        // The probe has released its observation, scratch and network stream.
        if !intent.canonical_source {
            let captured = source
                .capture_metadata(first.source(), options.capture)
                .await?;
            let update =
                super::metadata::resolve(captured, policy).map_err(super::file::FileError::from)?;
            let old = destination(&first).ok_or(GroupError::Invalid("missing retained OLD"))?;
            let state = retained_state(
                &destination_role,
                rooted.as_ref(),
                group,
                old,
                update,
                &options,
                false,
            )
            .await?
            .ok_or(GroupError::Invalid("missing retained preparation"))?;
            return Ok(PreparedGroup {
                state,
                run_admission: Arc::clone(&run_admission),
            });
        }
        // Byte reconstructions use one ordinary actual input for all metadata
        // and byte passes. Retained metadata work never reads SOURCE payload.
        let connected = destination_role.connected();
        let file = super::file::prepare_file(
            source,
            destination_role,
            FilePlan {
                source: first.source(),
                destination_path: first.path(),
                old: destination(&first),
                metadata: MetadataIntent {
                    mode: ModeIntent::Source,
                    preserve_times: policy.preserve_times,
                },
            },
            options,
            None,
        )
        .await?;
        if connected {
            let (mut owner, summary, input) = file.into_connected_group().await?;
            let declaration: Result<()> = async {
                let mut members = group.members().await?;
                while let Some(member) = members.next().await? {
                    owner
                        .declare_destination(member.path(), destination(&member))
                        .await?;
                }
                owner.prepare_adopted().await?;
                Ok(())
            }
            .await;
            if let Err(operation) = declaration {
                return match owner.abort().await {
                    Ok(()) => Err(operation),
                    Err(abort) => Err(GroupCause::Cleanup {
                        operation: Box::new(operation),
                        abort: Box::new(abort.into()),
                    }),
                };
            }
            return Ok(PreparedGroup {
                state: PreparedGroupState::Publication {
                    destination: GroupDestination::Connected(Box::new(owner)),
                    flags: None,
                    summary: Some(summary),
                    bytes: CompletedBytes::Source(VerificationStatus::Verified, Some(input)),
                    source_receipt: None,
                    changed: true,
                },
                run_admission: Arc::clone(&run_admission),
            });
        }
        let PreparedGroupInput {
            owner,
            flags,
            summary,
            verification,
            input,
            source_receipt,
        } = file.into_native_group().await?;
        Ok(PreparedGroup {
            state: PreparedGroupState::Publication {
                destination: GroupDestination::Native(NativeGroup::new(
                    owner,
                    rooted.ok_or(GroupError::Invalid("missing native root"))?,
                )),
                flags,
                summary: Some(summary),
                bytes: CompletedBytes::Source(verification, input),
                source_receipt,
                changed: true,
            },
            run_admission: Arc::clone(&run_admission),
        })
    }
    .await
    .map_err(GroupOperationError)
}

async fn retained_state(
    destination_role: &Destination<'_>,
    rooted: Option<&Arc<crate::rooted_fs::RootedFs>>,
    group: &HardlinkGroupPlan<'_>,
    old: &Entry,
    update: crate::endpoint::destination::MetadataUpdate,
    options: &FileOptions,
    compare: bool,
) -> Result<Option<PreparedGroupState>> {
    if let Destination::Connected(endpoint) = destination_role {
        return Ok(
            crate::endpoint::destination_group::prepare_connected_metadata(
                endpoint.remote,
                group,
                update,
                compare,
            )
            .await?
            .map(|(owner, ready)| PreparedGroupState::Publication {
                destination: GroupDestination::Connected(owner),
                flags: None,
                summary: None,
                bytes: CompletedBytes::Retained { size: ready.size },
                source_receipt: None,
                changed: ready.publish,
            }),
        );
    }
    let rooted = Arc::clone(rooted.ok_or(GroupError::Invalid("missing native root"))?);
    if compare {
        return Ok(NativeMetadataGroup::unchanged(rooted, old, update)
            .await?
            .map(|destination| PreparedGroupState::Unchanged {
                destination,
                size: old.size,
            }));
    }
    Ok(Some(
        match NativeMetadataGroup::prepare(
            rooted,
            old.clone(),
            update,
            options.verify,
            options.rate_limiter.clone(),
        )
        .await?
        {
            RetainedGroupPreparation::Unchanged(destination) => PreparedGroupState::Unchanged {
                destination,
                size: old.size,
            },
            RetainedGroupPreparation::Isolated {
                destination,
                flags,
                size,
            } => PreparedGroupState::Publication {
                destination: GroupDestination::Native(destination),
                flags,
                summary: None,
                bytes: CompletedBytes::Retained { size },
                source_receipt: None,
                changed: true,
            },
        },
    ))
}

async fn probe_candidates(
    source: &Source<'_>,
    group: &HardlinkGroupPlan<'_>,
    first: &Entry,
) -> Result<()> {
    let mut probe = source.candidate_probe(first).await?;
    let mut members = group.members().await?;
    while let Some(member) = members.next().await? {
        probe = probe.declare(member.source()).await?;
    }
    Ok(probe.finish().await?)
}

fn validate_member(member: &SyncOp, first: &Entry) -> Result<()> {
    let source = member.source();
    if !source.is_file()
        || source.identity.is_none()
        || source.identity != first.identity
        || source.hardlink_group.is_none()
        || source.hardlink_group != first.hardlink_group
        || destination(member)
            .is_some_and(|old| old.path != *member.path() || old.identity.is_none())
    {
        return Err(GroupError::Invalid("invalid group member").into());
    }
    Ok(())
}

impl PreparedGroup {
    pub(crate) async fn abort(self) -> std::result::Result<(), GroupOperationError> {
        match self.state {
            PreparedGroupState::Unchanged { .. } => Ok(()),
            PreparedGroupState::Publication {
                destination,
                source_receipt,
                ..
            } => {
                let aborted = destination.abort().await;
                if let Some(receipt) = source_receipt {
                    receipt.cancel().await;
                }
                aborted
                    .map_err(GroupCause::from)
                    .map_err(GroupOperationError)
            }
        }
    }

    pub(crate) async fn publish(
        self,
        group: &mut HardlinkGroupPlan<'_>,
        reporter: Option<&crate::sync::output::SyncReporter>,
    ) -> std::result::Result<CompletedGroup, GroupOperationError> {
        let run_admission = Arc::clone(&self.run_admission);
        let _publication = match run_admission.admit() {
            Ok(permit) => permit,
            Err(_) => {
                let operation = GroupCause::Rooted(RootedFsError::CommitCancelled);
                return match self.abort().await {
                    Ok(()) => Err(GroupOperationError(operation)),
                    Err(abort) => Err(GroupOperationError(GroupCause::Cleanup {
                        operation: Box::new(operation),
                        abort: Box::new(abort.0),
                    })),
                };
            }
        };
        let (prepared_destination, flags, summary, bytes, source_receipt, changed) = match self
            .state
        {
            PreparedGroupState::Publication {
                destination,
                flags,
                summary,
                bytes,
                source_receipt,
                changed,
            } => (destination, flags, summary, bytes, source_receipt, changed),
            PreparedGroupState::Unchanged { destination, size } => {
                let result: Result<_> = async {
                    let mut members = group.members().await?;
                    while let Some(member) = members.next().await? {
                        let old = super::hardlink_runtime::intent::destination(&member)
                            .ok_or(GroupError::Invalid("missing unchanged OLD"))?;
                        let proof = destination.proof(old).await?.ok_or_else(|| {
                            RootedFsError::DestinationChanged(member.path().as_path().to_path_buf())
                        })?;
                        group.confirm_member(&member, &proof).await?;
                    }
                    group.verify_complete().await?;
                    Ok(CompletedGroup {
                        destination: CompletedDestination::Unchanged(destination),
                        bytes: CompletedBytes::Retained { size },
                    })
                }
                .await;
                return result.map_err(GroupOperationError);
            }
        };
        let mut destination_owner = Some(prepared_destination);
        let mut published = 0_u64;
        let mut confirmed = 0_u64;
        let result: Result<CompletedGroup> = async {
            let mut members = group.members().await?;
            while let Some(member) = members.next().await? {
                let expected = match destination(&member) {
                    Some(old) => ExpectedDestination::Unchanged(
                        old.identity
                            .ok_or(GroupError::Invalid("missing OLD identity"))?,
                    ),
                    None => ExpectedDestination::Absent,
                };
                let publication = destination_owner
                    .as_mut()
                    .ok_or(GroupError::Invalid("missing group creator"))?
                    .publish_member(member.path().clone(), expected)
                    .await?;
                if publication.confirmed {
                    confirmed = confirmed
                        .checked_add(1)
                        .ok_or(GroupError::Invalid("confirmation count overflow"))?;
                }
                if publication.confirmed && changed {
                    let first = published == 0;
                    published = published
                        .checked_add(1)
                        .ok_or(GroupError::Invalid("publication count overflow"))?;
                    // Report a confirmed name now, even if accounting, a later
                    // member, root check, final flag or final proof fails.
                    if let Some(summary) = summary {
                        super::file::report_transfer(
                            reporter,
                            destination(&member).is_some(),
                            member.path(),
                            summary.file_size,
                            if first { summary.literal_bytes } else { 0 },
                            first && summary.reused_bytes != 0,
                        );
                        group.record_work(
                            &member,
                            if first {
                                WorkResult::Transfer(summary)
                            } else {
                                WorkResult::Metadata
                            },
                        )?;
                    } else {
                        if let Some(reporter) = reporter {
                            let CompletedBytes::Retained { size } = bytes else {
                                return Err(GroupError::Invalid("missing retained extent").into());
                            };
                            reporter.updated(
                                crate::sync::output::ItemizeKind::File,
                                member.path().as_path(),
                                size,
                                0,
                                false,
                            );
                        }
                        group.record_work(&member, WorkResult::Metadata)?;
                    }
                }
                publication.outcome?;
            }
            let first_path = group
                .members()
                .await?
                .next()
                .await?
                .ok_or(GroupError::Invalid("empty group"))?
                .path()
                .clone();
            let finalized = destination_owner
                .take()
                .ok_or(GroupError::Invalid("missing final group creator"))?
                .finish(first_path, flags)
                .await?;
            if finalized.member_count() != confirmed {
                return Err(GroupError::Invalid("native group count disagrees").into());
            }
            let mut members = group.members().await?;
            while let Some(member) = members.next().await? {
                let proof = finalized.proof(member.path().clone()).await?;
                group.confirm_member(&member, &proof).await?;
            }
            group.verify_complete().await?;
            Ok(CompletedGroup {
                destination: CompletedDestination::Published(finalized),
                bytes,
            })
        }
        .await;
        let result = match result {
            Err(operation) => match destination_owner.take() {
                Some(owner) => match owner.abort().await {
                    Ok(()) => Err(operation),
                    Err(abort) => Err(GroupCause::Cleanup {
                        operation: Box::new(operation),
                        abort: Box::new(abort.into()),
                    }),
                },
                None => Err(operation),
            },
            result => result,
        };
        let result = match result {
            Ok(completed) => match source_receipt {
                Some(receipt) => receipt
                    .acknowledge()
                    .await
                    .map(|()| completed)
                    .map_err(GroupCause::Acknowledgement),
                None => Ok(completed),
            },
            Err(operation) => {
                if let Some(receipt) = source_receipt {
                    receipt.cancel().await;
                }
                Err(operation)
            }
        };
        result.map_err(|source| {
            GroupOperationError(if published == 0 {
                source
            } else {
                GroupCause::Partial {
                    published,
                    source: Box::new(source),
                }
            })
        })
    }
}

impl CompletedGroup {
    pub(crate) fn retained_size(&self) -> Option<u64> {
        match self.bytes {
            CompletedBytes::Retained { size } => Some(size),
            _ => None,
        }
    }

    pub(crate) async fn proof(
        &self,
        member: &SyncOp,
    ) -> std::result::Result<crate::rooted_fs::PublishedFileProof, GroupOperationError> {
        let result: Result<_> = async {
            match &self.destination {
                CompletedDestination::Published(finalized) => finalized
                    .proof(member.path().clone())
                    .await
                    .map_err(Into::into),
                CompletedDestination::Unchanged(destination_role) => {
                    let old =
                        destination(member).ok_or(GroupError::Invalid("missing unchanged OLD"))?;
                    destination_role.proof(old).await?.ok_or_else(|| {
                        RootedFsError::DestinationChanged(member.path().as_path().to_path_buf())
                            .into()
                    })
                }
            }
        }
        .await;
        result.map_err(GroupOperationError)
    }

    pub(crate) async fn receipt(
        &self,
        member: &SyncOp,
    ) -> std::result::Result<PublishedDestinationReceipt, GroupOperationError> {
        let CompletedBytes::Source(verification, input) = &self.bytes else {
            return Err(GroupOperationError(
                GroupError::Invalid("retained bytes are not SOURCE verification").into(),
            ));
        };
        let proof = self.proof(member).await?;
        Ok(PublishedDestinationReceipt::for_file(
            member.source().path.clone(),
            member.path().clone(),
            member.source().identity,
            verification,
            proof,
            *input,
        ))
    }
}
