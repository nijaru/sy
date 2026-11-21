//! Concrete DEST group adapters retain the original private creator through completion.
use super::destination::DestinationError;
use super::publication::PublicationAdmission;
use super::ExpectedDestination;
use crate::engine::domain::RelativePath;
use crate::rooted_fs::{
    MetadataObservation, PublishedFileProof, RootedFinalizedGroup, RootedFs, RootedFsError,
    RootedStagedGroup,
};
use std::sync::Arc;

type Result<T> = std::result::Result<T, DestinationError>;

pub(crate) enum GroupDestination {
    Native(NativeGroup),
    Connected(Box<crate::remote::group::destination_client::DestinationGroup>),
}

pub(crate) async fn prepare_connected_metadata(
    remote: &crate::remote::runtime::ClientRemoteHandle,
    group: &crate::engine::hardlink_runtime::HardlinkGroupPlan<'_>,
    update: super::destination::MetadataUpdate,
    compare: bool,
) -> Result<
    Option<(
        Box<crate::remote::group::destination_client::DestinationGroup>,
        crate::remote::group::destination_client::DestinationReady,
    )>,
> {
    use crate::protocol::{WireFileBegin, WireGroupOpen, WireGroupRole};
    let mut members = group
        .members()
        .await
        .map_err(|error| DestinationError::Group(Box::new(error)))?;
    let first = members
        .next()
        .await
        .map_err(|error| DestinationError::Group(Box::new(error)))?
        .ok_or_else(|| {
            group_error(crate::remote::group::GroupError::Phase(
                "empty metadata group",
            ))
        })?;
    let old = crate::engine::hardlink_runtime::intent::destination(&first).ok_or_else(|| {
        group_error(crate::remote::group::GroupError::Phase(
            "missing metadata OLD",
        ))
    })?;
    let file = WireFileBegin::whole(
        crate::remote::path::encode_relative_path(first.path().as_path())
            .map_err(|error| DestinationError::Group(Box::new(error)))?,
        old.size,
    )
    .with_metadata(
        update.unix_mode,
        update
            .modified
            .map(|time| (time.seconds(), time.nanoseconds())),
    )
    .map_err(|error| DestinationError::Group(Box::new(error)))?
    .with_bsd_flags(update.flags);
    let mut owner = crate::remote::group::destination_client::DestinationGroup::open(
        remote.sender(),
        WireGroupOpen {
            role: WireGroupRole::Destination,
            xattrs: update.preservation.xattrs.is_some(),
            acls: update.preservation.acl.is_some(),
            source_flags: update.flags.is_some(),
            file,
        },
    )
    .await
    .map_err(group_error)?;
    let result = async {
        owner.declare_destination(first.path(), Some(old)).await?;
        while let Some(member) = members
            .next()
            .await
            .map_err(|error| crate::remote::group::GroupError::Worker(error.to_string()))?
        {
            owner
                .declare_destination(
                    member.path(),
                    crate::engine::hardlink_runtime::intent::destination(&member),
                )
                .await?;
        }
        if compare {
            owner.compare(update.preservation).await
        } else {
            owner.prepare(update.preservation).await?.ok_or(
                crate::remote::group::GroupError::Phase("missing metadata readiness"),
            )
        }
    }
    .await;
    match result {
        Ok(ready) if compare && ready.publish => Ok(None),
        Ok(ready) => Ok(Some((Box::new(owner), ready))),
        Err(operation) => match owner.abort().await {
            Ok(()) => Err(group_error(operation)),
            Err(cleanup) => Err(group_error(crate::remote::group::GroupError::Cleanup {
                operation: Box::new(operation),
                cleanup: Box::new(cleanup),
            })),
        },
    }
}

pub(crate) enum FinalizedGroup {
    Native(FinalizedNativeGroup),
    Connected {
        identity: crate::engine::domain::EntryIdentity,
        count: u64,
    },
}

fn group_error(error: crate::remote::group::GroupError) -> DestinationError {
    DestinationError::Group(Box::new(error))
}

impl GroupDestination {
    pub(crate) async fn publish_member(
        &mut self,
        path: RelativePath,
        expected: ExpectedDestination,
    ) -> Result<MemberPublication> {
        match self {
            Self::Native(owner) => owner.publish_member(path, expected).await,
            Self::Connected(owner) => {
                // The bounded declarations retain address and expected OLD.
                owner.publish_next().await.map_err(group_error)?;
                Ok(MemberPublication {
                    confirmed: true,
                    outcome: Ok(()),
                })
            }
        }
    }

    pub(crate) async fn abort(self) -> Result<()> {
        match self {
            Self::Native(owner) => owner.abort().await,
            Self::Connected(owner) => owner.abort().await.map_err(group_error),
        }
    }

    pub(crate) async fn finish(
        self,
        path: RelativePath,
        flags: Option<u32>,
    ) -> Result<FinalizedGroup> {
        match self {
            Self::Native(owner) => owner.finish(path, flags).await.map(FinalizedGroup::Native),
            Self::Connected(owner) => {
                let count = owner.declaration_count();
                owner
                    .finish()
                    .await
                    .map(|identity| FinalizedGroup::Connected { identity, count })
                    .map_err(group_error)
            }
        }
    }
}

impl FinalizedGroup {
    pub(crate) fn member_count(&self) -> u64 {
        match self {
            Self::Native(owner) => owner.member_count(),
            Self::Connected { count, .. } => *count,
        }
    }
    pub(crate) async fn proof(&self, path: RelativePath) -> Result<PublishedFileProof> {
        match self {
            Self::Native(owner) => owner.proof(path).await,
            Self::Connected { identity, .. } => Ok(PublishedFileProof {
                path,
                identity: *identity,
            }),
        }
    }
}

pub(crate) struct NativeGroup {
    owner: Option<Box<RootedStagedGroup>>,
    rooted: Arc<RootedFs>,
    admission: Arc<PublicationAdmission>,
    _close_admission: Option<CloseAdmission>,
    retained: Option<Arc<MetadataObservation>>,
}

pub(crate) struct MemberPublication {
    pub confirmed: bool,
    pub outcome: Result<()>,
}

pub(crate) struct FinalizedNativeGroup {
    owner: Arc<RootedFinalizedGroup>,
    rooted: Arc<RootedFs>,
}

pub(crate) enum RetainedGroupPreparation {
    Unchanged(NativeMetadataGroup),
    Isolated {
        destination: NativeGroup,
        flags: Option<u32>,
        size: u64,
    },
}

pub(crate) struct NativeMetadataGroup {
    rooted: Arc<RootedFs>,
    update: Arc<super::destination::MetadataUpdate>,
}

impl NativeMetadataGroup {
    pub(crate) async fn unchanged(
        rooted: Arc<RootedFs>,
        old: &crate::engine::domain::Entry,
        update: super::destination::MetadataUpdate,
    ) -> Result<Option<Self>> {
        let candidate = Self {
            rooted,
            update: Arc::new(update),
        };
        Ok(candidate.proof(old).await?.map(|_| candidate))
    }

    pub(crate) async fn prepare(
        rooted: Arc<RootedFs>,
        old: crate::engine::domain::Entry,
        update: super::destination::MetadataUpdate,
        verify: bool,
        limiter: Option<Arc<std::sync::Mutex<crate::sync::ratelimit::RateLimiter>>>,
    ) -> Result<RetainedGroupPreparation> {
        let unchanged = Self {
            rooted: Arc::clone(&rooted),
            update: Arc::new(update),
        };
        if unchanged.proof(&old).await?.is_some() {
            return Ok(RetainedGroupPreparation::Unchanged(unchanged));
        }
        let update = unchanged.update;
        joined(move || {
            rooted.verify_root_path_blocking()?;
            let expected = old.identity.ok_or_else(|| {
                RootedFsError::DestinationChanged(old.path.as_path().to_path_buf())
            })?;
            let observed = rooted.observe_metadata_destination_blocking(&old.path, expected)?;
            let size = observed.size()?;
            let isolated = rooted.prepare_metadata_isolation_blocking(
                observed,
                update.unix_mode,
                update.modified,
                &crate::rooted_fs::MetadataPreservation {
                    xattrs: update.preservation.xattrs.as_deref(),
                    acl: update.preservation.acl.as_deref(),
                    bsd_flags: update.flags,
                },
                verify,
                limiter.as_ref(),
            )?;
            let owner = isolated.staged.into_group_blocking()?;
            let mut destination = NativeGroup::new(owner, rooted);
            destination.retained = Some(Arc::new(isolated.retained));
            Ok(RetainedGroupPreparation::Isolated {
                destination,
                flags: isolated.flags,
                size,
            })
        })
        .await
    }

    pub(crate) async fn proof(
        &self,
        old: &crate::engine::domain::Entry,
    ) -> Result<Option<PublishedFileProof>> {
        let rooted = Arc::clone(&self.rooted);
        let update = Arc::clone(&self.update);
        let path = old.path.clone();
        let expected = old
            .identity
            .ok_or_else(|| RootedFsError::DestinationChanged(path.as_path().to_path_buf()))?;
        joined(move || {
            rooted
                .metadata_group_noop_blocking(&path, expected, &update)
                .map_err(Into::into)
        })
        .await
    }
}

impl NativeGroup {
    pub(crate) fn new(owner: RootedStagedGroup, rooted: Arc<RootedFs>) -> Self {
        let admission = Arc::new(PublicationAdmission::default());
        Self {
            owner: Some(Box::new(owner)),
            rooted,
            _close_admission: Some(CloseAdmission(Arc::clone(&admission))),
            admission,
            retained: None,
        }
    }

    pub(crate) fn for_session(
        owner: RootedStagedGroup,
        rooted: Arc<RootedFs>,
        admission: Arc<PublicationAdmission>,
        retained: Option<crate::rooted_fs::MetadataObservation>,
    ) -> Self {
        Self {
            owner: Some(Box::new(owner)),
            rooted,
            admission,
            _close_admission: None,
            retained: retained.map(Arc::new),
        }
    }

    pub(crate) async fn publish_member(
        &mut self,
        path: RelativePath,
        expected: ExpectedDestination,
    ) -> Result<MemberPublication> {
        let effect = self.rooted.admit_visible_effect().await?;
        let mut owner = self
            .owner
            .take()
            .ok_or(RootedFsError::IncompleteStagedGroup)?;
        let rooted = Arc::clone(&self.rooted);
        let admission = Arc::clone(&self.admission);
        let retained = self.retained.clone();
        let (owner, publication) = joined(move || {
            let _effect = effect;
            let before = owner.published_members();
            let result = rooted.verify_root_path_blocking().and_then(|()| {
                owner.publish_member_blocking(&path, expected, &admission, || {
                    rooted.verify_root_path_blocking()?;
                    if let Some(retained) = &retained {
                        retained.verify_preserved_at(&rooted, &path)?;
                    }
                    Ok(())
                })
            });
            let confirmed = owner.published_members() > before;
            let outcome = result.map_err(DestinationError::from).and_then(|_| {
                super::local::verify_committed_root(
                    &rooted,
                    &rooted.root_path().join(path.as_path()),
                )
                .map_err(Into::into)
            });
            Ok((owner, MemberPublication { confirmed, outcome }))
        })
        .await?;
        self.owner = Some(owner);
        Ok(publication)
    }

    pub(crate) async fn abort(mut self) -> Result<()> {
        let owner = self
            .owner
            .take()
            .ok_or(RootedFsError::IncompleteStagedGroup)?;
        joined(move || owner.abort_blocking().map_err(Into::into)).await
    }

    pub(crate) async fn finish(
        mut self,
        path: RelativePath,
        flags: Option<u32>,
    ) -> Result<FinalizedNativeGroup> {
        let owner = self
            .owner
            .take()
            .ok_or(RootedFsError::IncompleteStagedGroup)?;
        let rooted = Arc::clone(&self.rooted);
        let admission = Arc::clone(&self.admission);
        let finalized = joined(move || {
            if let Err(operation) = rooted.verify_root_path_blocking() {
                return match owner.abort_blocking() {
                    Ok(()) => Err(operation.into()),
                    Err(abort) => Err(crate::error::SyncError::StagingAbortFailed {
                        operation: operation.to_string(),
                        abort: abort.to_string(),
                    }
                    .into()),
                };
            }
            let finalized = owner.finish_blocking(path.clone(), flags, admission)?;
            super::local::verify_committed_root(&rooted, &rooted.root_path().join(path.as_path()))?;
            Ok(finalized)
        })
        .await?;
        Ok(FinalizedNativeGroup {
            owner: Arc::new(finalized),
            rooted: self.rooted,
        })
    }
}

impl FinalizedNativeGroup {
    pub(crate) fn proof_blocking(&self, path: &RelativePath) -> Result<PublishedFileProof> {
        super::local::verify_committed_root(
            &self.rooted,
            &self.rooted.root_path().join(path.as_path()),
        )?;
        let proof = self.owner.proof_for_member_blocking(path)?;
        super::local::verify_committed_root(
            &self.rooted,
            &self.rooted.root_path().join(path.as_path()),
        )?;
        Ok(proof)
    }
    pub(crate) fn member_count(&self) -> u64 {
        self.owner.member_count()
    }

    pub(crate) async fn proof(&self, path: RelativePath) -> Result<PublishedFileProof> {
        let finalized = Self {
            owner: Arc::clone(&self.owner),
            rooted: Arc::clone(&self.rooted),
        };
        joined(move || finalized.proof_blocking(&path)).await
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::io::Write;
    use std::os::unix::fs::PermissionsExt;

    #[tokio::test]
    async fn inner_postcommit_failures_keep_member_confirmation_despite_cleanup_failure() {
        for previous in [false, true] {
            let destination = tempfile::tempdir().unwrap();
            let rooted = Arc::new(
                RootedFs::open(destination.path().to_path_buf())
                    .await
                    .unwrap(),
            );
            let worker_root = Arc::clone(&rooted);
            let mut group = tokio::task::spawn_blocking(move || {
                let mut staged = worker_root
                    .begin_staged_file_blocking(&RelativePath::new("first").unwrap())
                    .unwrap();
                staged.file_mut().write_all(b"captured").unwrap();
                staged.apply_metadata_blocking(Some(0o600), None).unwrap();
                staged.staged_hash_blocking().unwrap();
                NativeGroup::new(staged.into_group_blocking().unwrap(), worker_root)
            })
            .await
            .unwrap();
            if previous {
                let first = group
                    .publish_member(
                        RelativePath::new("first").unwrap(),
                        ExpectedDestination::Absent,
                    )
                    .await
                    .unwrap();
                assert!(first.confirmed);
                first.outcome.unwrap();
            }
            let (reached, waiting) = tokio::sync::oneshot::channel();
            let (resume, resumed) = std::sync::mpsc::channel();
            rooted.pause_mutation_at(
                0,
                crate::rooted_fs::PublicationPause {
                    point: crate::rooted_fs::PublicationPausePoint::AfterPublication,
                    reached,
                    resume: resumed,
                },
            );
            let path = if previous { "second" } else { "first" };
            let worker = tokio::spawn(async move {
                let publication = group
                    .publish_member(
                        RelativePath::new(path).unwrap(),
                        ExpectedDestination::Absent,
                    )
                    .await
                    .unwrap();
                let cleanup = group.abort().await;
                (publication, cleanup)
            });
            let paused = tokio::time::timeout(std::time::Duration::from_secs(5), waiting).await;
            // The rename/link already succeeded. Corrupting the creator's mode
            // now must fail its final seal without erasing the observed effect.
            let changed = std::fs::set_permissions(
                destination.path().join(path),
                std::fs::Permissions::from_mode(0o400),
            );
            let _ = resume.send(());
            let (publication, cleanup) =
                tokio::time::timeout(std::time::Duration::from_secs(5), worker)
                    .await
                    .unwrap()
                    .unwrap();
            assert!(matches!(paused, Ok(Ok(()))));
            changed.unwrap();
            assert!(
                publication.confirmed,
                "committed effect hidden by {:?}",
                publication.outcome
            );
            assert!(
                matches!(publication.outcome,
                    Err(DestinationError::Rooted(RootedFsError::PartialGroupPublication { committed_members, source, .. }))
                        if committed_members == 1 + u64::from(previous)
                            && matches!(*source, RootedFsError::CommittedFinalizationFailed { .. })
                ),
                "committed count or post-commit cause was lost"
            );
            assert!(
                cleanup.is_err(),
                "unsafe changed anchor was silently retired"
            );
            assert_eq!(
                std::fs::read(destination.path().join(path)).unwrap(),
                b"captured"
            );
            assert_eq!(
                std::fs::metadata(destination.path().join(path))
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o7777,
                0o400
            );
        }
    }
}

struct CloseAdmission(Arc<PublicationAdmission>);
impl Drop for CloseAdmission {
    fn drop(&mut self) {
        self.0.close();
    }
}
async fn joined<T: Send + 'static>(work: impl FnOnce() -> Result<T> + Send + 'static) -> Result<T> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|error| RootedFsError::Worker(error.to_string()))?
}
