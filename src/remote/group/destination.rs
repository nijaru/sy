//! Bounded DEST declarations, one native prepared owner, and final member proofs.
#[cfg(all(test, unix))]
#[path = "destination_tests.rs"]
mod tests;

use super::declarations::{Cursor, Declarations};
use super::{next_frame, send_result, GroupError, Result};
use crate::endpoint::destination::{DestinationError, MetadataUpdate};
use crate::endpoint::destination_group::NativeGroup;
use crate::endpoint::io::Preservation;
use crate::endpoint::ExpectedDestination;
use crate::engine::domain::{EntryIdentity, EntryKind, RelativePath, Timestamp};
use crate::protocol::{
    FrameKind, PlatformOs, ResolvedOperand, StreamId, WireAcl, WireEntryKind, WireFileBegin,
    WireGroupMember, WireGroupOpen, WireGroupResult, WireGroupRole, WireGroupSeal, WireGroupStep,
    WireXattrResult,
};
use crate::remote::path::decode_relative_path;
use crate::remote::router::{IncomingStream, RouterSender, StreamInbox};
use crate::rooted_fs::{MetadataPreservation, RootedFs, RootedFsError};
use std::sync::Arc;

fn destination_error(error: DestinationError) -> GroupError {
    GroupError::Destination(Box::new(error))
}
async fn joined<T: Send + 'static>(work: impl FnOnce() -> Result<T> + Send + 'static) -> Result<T> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|error| GroupError::Worker(error.to_string()))?
}

struct Destination {
    rooted: Arc<RootedFs>,
    declarations: Declarations,
    cursor: Cursor,
    first: RelativePath,
    first_observation: Option<(WireEntryKind, [u8; 32])>,
    owner: Option<NativeGroup>,
    flags: Option<u32>,
    confirmed: u64,
    metadata: Option<MetadataUpdate>,
}
fn observation(member: &WireGroupMember) -> Option<(EntryKind, EntryIdentity)> {
    member.observation.map(|(kind, identity)| {
        (
            match kind {
                WireEntryKind::File => EntryKind::File,
                WireEntryKind::Directory => EntryKind::Directory,
                WireEntryKind::Symlink => EntryKind::Symlink,
            },
            EntryIdentity::from_bytes(identity),
        )
    })
}
fn expected(member: &WireGroupMember) -> ExpectedDestination {
    observation(member).map_or(ExpectedDestination::Absent, |(_, identity)| {
        ExpectedDestination::Unchanged(identity)
    })
}
impl Destination {
    fn new(
        rooted: Arc<RootedFs>,
        mut declarations: Declarations,
        seal: WireGroupSeal,
        path: RelativePath,
        peer: PlatformOs,
    ) -> Result<Self> {
        declarations.seal(seal)?;
        let mut cursor = declarations.cursor()?;
        let first = declarations
            .next(&mut cursor)?
            .ok_or(GroupError::Phase("empty destination declarations"))?;
        if decode_relative_path(first.path, peer)? != path {
            return Err(GroupError::Phase(
                "destination opener differs from first declaration",
            ));
        }
        let cursor = declarations.cursor()?;
        Ok(Self {
            rooted,
            declarations,
            cursor,
            first: path,
            first_observation: first.observation,
            owner: None,
            flags: None,
            confirmed: 0,
            metadata: None,
        })
    }
    fn validate_member(&self, member: &WireGroupMember, peer: PlatformOs) -> Result<RelativePath> {
        self.rooted.verify_root_path_blocking()?;
        let relative = decode_relative_path(member.path.clone(), peer)?;
        match observation(member) {
            Some((kind, identity)) => self
                .rooted
                .verify_retired_destination_blocking(&relative, kind, identity)?,
            None if self.rooted.path_identity_blocking(&relative)?.is_some() => {
                return Err(
                    RootedFsError::DestinationChanged(relative.as_path().to_path_buf()).into(),
                )
            }
            None => {}
        }
        if let Some(update) = &self.metadata {
            let Some((EntryKind::File, identity)) = observation(member) else {
                return Err(GroupError::Phase("missing unchanged OLD"));
            };
            if self
                .rooted
                .metadata_group_noop_blocking(&relative, identity, update)?
                .is_none()
            {
                return Err(
                    RootedFsError::DestinationChanged(relative.as_path().to_path_buf()).into(),
                );
            }
        }
        Ok(relative)
    }
    fn validate_all(&mut self, peer: PlatformOs, coalesced: bool) -> Result<()> {
        let mut cursor = self.declarations.cursor()?;
        let mut common = None;
        while let Some(member) = self.declarations.next(&mut cursor)? {
            self.validate_member(&member, peer)?;
            if coalesced {
                let Some((EntryKind::File, identity)) = observation(&member) else {
                    return Err(GroupError::Phase("retained group requires regular members"));
                };
                let identity = self
                    .rooted
                    .retired_destination_identity_blocking(identity)?;
                if common.is_some_and(|common| common != identity) {
                    return Err(GroupError::Phase(
                        "retained group is not natively coalesced",
                    ));
                }
                common = Some(identity);
            }
        }
        Ok(())
    }
    fn prepare_metadata(
        &mut self,
        open: &WireGroupOpen,
        preservation: Preservation,
        compare: bool,
        peer: PlatformOs,
        admission: Arc<crate::endpoint::publication::PublicationAdmission>,
    ) -> Result<WireGroupResult> {
        self.validate_all(peer, true)?;
        let Some((WireEntryKind::File, identity)) = self.first_observation else {
            return Err(GroupError::Phase("retained group requires regular OLD"));
        };
        let identity = EntryIdentity::from_bytes(identity);
        let update = MetadataUpdate {
            unix_mode: open.file.unix_mode(),
            modified: modified(&open.file)?,
            preservation,
            flags: open.file.bsd_flags(),
        };
        let preservation = MetadataPreservation {
            xattrs: update.preservation.xattrs.as_deref(),
            acl: update.preservation.acl.as_deref(),
            bsd_flags: update.flags,
        };
        preservation.validate()?;
        let observed = self
            .rooted
            .observe_metadata_destination_blocking(&self.first, identity)?;
        let size = observed.size()?;
        if self
            .rooted
            .metadata_group_noop_blocking(&self.first, identity, &update)?
            .is_some()
        {
            self.metadata = Some(update);
            return Ok(WireGroupResult::DestinationReady {
                publish: false,
                size,
                digest: None,
                literal_bytes: 0,
                reused_bytes: 0,
            });
        }
        if compare {
            return Ok(WireGroupResult::DestinationReady {
                publish: true,
                size,
                digest: None,
                literal_bytes: 0,
                reused_bytes: 0,
            });
        }
        let isolated = self.rooted.prepare_metadata_isolation_blocking(
            observed,
            update.unix_mode,
            update.modified,
            &preservation,
            true,
            None,
        )?;
        self.flags = isolated.flags;
        self.owner = Some(NativeGroup::for_session(
            isolated.staged.into_group_blocking()?,
            Arc::clone(&self.rooted),
            admission,
            Some(isolated.retained),
        ));
        Ok(WireGroupResult::DestinationReady {
            publish: true,
            size,
            digest: None,
            literal_bytes: 0,
            reused_bytes: size,
        })
    }
    fn command(
        &mut self,
        step: WireGroupStep,
        seal: WireGroupSeal,
        peer: PlatformOs,
    ) -> Result<Command> {
        match step {
            WireGroupStep::Publish(ordinal) if ordinal == self.confirmed => {
                let member = self
                    .declarations
                    .next(&mut self.cursor)?
                    .ok_or(GroupError::Phase("extra destination publication"))?;
                let path = self.validate_member(&member, peer)?;
                Ok(Command::Publish {
                    ordinal,
                    path,
                    expected: expected(&member),
                })
            }
            WireGroupStep::Finish(supplied) if supplied == seal => {
                if self.confirmed != seal.count
                    || self.declarations.next(&mut self.cursor)?.is_some()
                {
                    return Err(GroupError::Phase("destination publication incomplete"));
                }
                if self.owner.is_none() {
                    self.validate_all(peer, true)?;
                }
                Ok(Command::Finish)
            }
            WireGroupStep::Abort => Ok(Command::Abort),
            _ => Err(GroupError::Phase(
                "destination command, ordinal or seal mismatch",
            )),
        }
    }
    async fn abort(mut self) -> Result<()> {
        if let Some(owner) = self.owner.take() {
            owner.abort().await.map_err(destination_error)?;
        }
        Ok(())
    }
}
enum Command {
    Publish {
        ordinal: u64,
        path: RelativePath,
        expected: ExpectedDestination,
    },
    Finish,
    Abort,
}
fn modified(begin: &WireFileBegin) -> Result<Option<Timestamp>> {
    begin
        .modified()
        .map(|(seconds, nanoseconds)| {
            Timestamp::new(seconds, nanoseconds)
                .map_err(|_| GroupError::Phase("invalid intended mtime"))
        })
        .transpose()
}

async fn declarations(
    inbox: &mut StreamInbox,
    sender: &RouterSender,
    peer: PlatformOs,
    resolved: &ResolvedOperand,
    ready: &mut Option<crate::remote::transfer::population::ReadyReconstruction>,
) -> Result<Option<(Declarations, WireGroupSeal)>> {
    let reservation = sender.reserve_scratch();
    let mut declarations =
        joined(move || Declarations::with_reservation(reservation).map_err(Into::into)).await?;
    loop {
        let routed = next_frame(inbox).await?;
        match routed.frame().kind() {
            FrameKind::GroupMember => {
                crate::remote::runtime::scope::authorize(resolved, routed.frame(), peer)?;
                let member = WireGroupMember::decode(routed.frame().payload())?;
                declarations = joined(move || {
                    declarations.append(&member)?;
                    Ok(declarations)
                })
                .await?;
            }
            FrameKind::GroupMembersEnd => {
                return Ok(Some((
                    declarations,
                    WireGroupSeal::decode(routed.frame().payload())?,
                )))
            }
            FrameKind::GroupStep
                if WireGroupStep::decode(routed.frame().payload())? == WireGroupStep::Abort
                    && ready.is_some() =>
            {
                let captured = ready
                    .take()
                    .ok_or(GroupError::Phase("missing prepared creator"))?;
                joined(move || captured.abort_blocking().map_err(Into::into)).await?;
                inbox.retire_admission();
                send_result(sender, inbox.stream_id(), WireGroupResult::Aborted).await?;
                return Ok(None);
            }
            _ => return Err(GroupError::Phase("expected destination declarations")),
        }
    }
}
async fn metadata(
    inbox: &mut StreamInbox,
    open: &WireGroupOpen,
) -> Result<Option<(Preservation, bool)>> {
    let mut preservation = Preservation::default();
    loop {
        let routed = next_frame(inbox).await?;
        match routed.frame().kind() {
            FrameKind::FileXattrs if open.xattrs && preservation.xattrs.is_none() => {
                preservation.xattrs = Some(
                    WireXattrResult::decode(routed.frame().payload())?
                        .entries()
                        .iter()
                        .map(|value| {
                            Ok((
                                crate::engine::native_path::decode(value.name())?.into_os_string(),
                                value.value().to_vec(),
                            ))
                        })
                        .collect::<std::io::Result<_>>()?,
                );
            }
            FrameKind::FileAcls if open.acls && preservation.acl.is_none() => {
                preservation.acl =
                    Some(WireAcl::decode(routed.frame().payload())?.text().to_owned())
            }
            FrameKind::GroupStep => match WireGroupStep::decode(routed.frame().payload())? {
                step @ (WireGroupStep::Prepare | WireGroupStep::Compare)
                    if preservation.xattrs.is_some() == open.xattrs
                        && preservation.acl.is_some() == open.acls =>
                {
                    return Ok(Some((preservation, step == WireGroupStep::Compare)))
                }
                WireGroupStep::Abort => return Ok(None),
                _ => {
                    return Err(GroupError::Phase(
                        "destination metadata incomplete or invalid preparation",
                    ))
                }
            },
            _ => {
                return Err(GroupError::Phase(
                    "unexpected or duplicate destination metadata",
                ))
            }
        }
    }
}

pub(super) async fn serve(
    rooted: RootedFs,
    incoming: IncomingStream,
    sender: &RouterSender,
    peer: PlatformOs,
    resolved: ResolvedOperand,
) -> Result<()> {
    let IncomingStream { first, mut inbox } = incoming;
    let stream = inbox.stream_id();
    if first.frame().kind() != FrameKind::GroupOpen
        || first.frame().stream_id() != stream
        || !first.frame().flags().is_empty()
    {
        return Err(GroupError::Phase(
            "invalid destination opener stream or flags",
        ));
    }
    let open = WireGroupOpen::decode(first.frame().payload())?;
    if open.role != WireGroupRole::Destination
        || open.source_flags != open.file.bsd_flags().is_some()
        || open.file.basis().is_some()
    {
        return Err(GroupError::Phase(
            "destination metadata role or fields mismatch",
        ));
    }
    drop(first);
    let Some((declarations, seal)) =
        declarations(&mut inbox, sender, peer, &resolved, &mut None).await?
    else {
        return Err(GroupError::Phase("missing declarations"));
    };
    let path = decode_relative_path(open.file.path.clone(), peer)?;
    let native =
        joined(move || Destination::new(Arc::new(rooted), declarations, seal, path, peer)).await?;
    let mut native = Some(native);
    let mut published = 0;
    let result = async {
        send_result(sender, stream, WireGroupResult::Declarations(seal)).await?;
        let Some((preservation, compare)) = metadata(&mut inbox, &open).await? else {
            let owner = native
                .take()
                .ok_or(GroupError::Phase("destination ownership"))?;
            owner.abort().await?;
            inbox.retire_admission();
            send_result(sender, stream, WireGroupResult::Aborted).await?;
            return Ok(());
        };
        let mut owner = native
            .take()
            .ok_or(GroupError::Phase("destination ownership"))?;
        let admission = sender.publication_admission();
        let (owner, ready) = joined(move || {
            let ready = owner.prepare_metadata(&open, preservation, compare, peer, admission);
            Ok((owner, ready))
        })
        .await?;
        native = Some(owner);
        let ready = ready?;
        let effects = matches!(
            ready,
            WireGroupResult::DestinationReady { publish: true, .. }
        );
        if compare && effects {
            complete_operation(native.take(), Ok(()), 0).await?;
            drop(inbox);
            send_result(sender, stream, ready).await?;
            return Ok(());
        }
        send_result(sender, stream, ready).await?;
        publication_loop(
            &mut native,
            &mut inbox,
            sender,
            peer,
            seal,
            effects,
            &mut published,
        )
        .await
    }
    .await;
    report_failure(
        sender,
        stream,
        complete_operation(native, result, published).await,
    )
    .await
}

/// Flush the existing stream Error frame before failing the session. A client
/// waiting for a publication reply must not lose the cause to orderly EOF.
async fn report_failure(sender: &RouterSender, stream: StreamId, result: Result<()>) -> Result<()> {
    if let Err(error) = &result {
        sender.flush_stream_error(stream, &error.to_string()).await;
    }
    result
}

async fn finish_proofs(
    mut owner: Destination,
    seal: WireGroupSeal,
    peer: PlatformOs,
) -> Result<(Destination, Result<WireGroupResult>)> {
    let finalized = match owner.owner.take() {
        Some(group) => match group.finish(owner.first.clone(), owner.flags).await {
            Ok(finalized) => Some(finalized),
            Err(error) => return Ok((owner, Err(destination_error(error)))),
        },
        None => None,
    };
    joined(move || {
        let result = (|| {
            if finalized
                .as_ref()
                .is_some_and(|finalized| finalized.member_count() != seal.count)
            {
                return Err(GroupError::Phase("native group member count mismatch"));
            }
            let mut cursor = owner.declarations.cursor()?;
            let mut identity = None;
            while let Some(member) = owner.declarations.next(&mut cursor)? {
                let path = decode_relative_path(member.path.clone(), peer)?;
                let current = match &finalized {
                    Some(finalized) => {
                        finalized
                            .proof_blocking(&path)
                            .map_err(destination_error)?
                            .identity
                    }
                    None => {
                        owner.validate_member(&member, peer)?;
                        let (_, old) = observation(&member)
                            .ok_or(GroupError::Phase("missing unchanged OLD"))?;
                        owner.rooted.retired_destination_identity_blocking(old)?
                    }
                };
                if identity.is_some_and(|identity| identity != current) {
                    return Err(GroupError::Phase("final group identities differ"));
                }
                identity = Some(current);
            }
            Ok(WireGroupResult::DestinationComplete {
                seal,
                identity: *identity
                    .ok_or(GroupError::Phase("empty final proof"))?
                    .as_bytes(),
            })
        })();
        Ok((owner, result))
    })
    .await
}

async fn publication_loop(
    native: &mut Option<Destination>,
    inbox: &mut StreamInbox,
    sender: &RouterSender,
    peer: PlatformOs,
    seal: WireGroupSeal,
    effects: bool,
    published: &mut u64,
) -> Result<()> {
    let stream = inbox.stream_id();
    loop {
        let routed = next_frame(inbox).await?;
        if routed.frame().kind() != FrameKind::GroupStep {
            return Err(GroupError::Phase(
                "expected destination publication or completion",
            ));
        }
        let step = WireGroupStep::decode(routed.frame().payload())?;
        drop(routed);
        let mut owner = native
            .take()
            .ok_or(GroupError::Phase("destination ownership"))?;
        let (owner, command) = joined(move || {
            let command = owner.command(step, seal, peer);
            Ok((owner, command))
        })
        .await?;
        *native = Some(owner);
        let reply: Result<_> = match command? {
            Command::Publish {
                ordinal,
                path,
                expected,
            } => {
                let owner = native
                    .as_mut()
                    .ok_or(GroupError::Phase("destination ownership"))?;
                if let Some(group) = &mut owner.owner {
                    let publication = group
                        .publish_member(path, expected)
                        .await
                        .map_err(destination_error)?;
                    if publication.confirmed {
                        owner.confirmed += 1;
                    }
                    publication
                        .outcome
                        .map(|()| WireGroupResult::Published(ordinal))
                        .map_err(destination_error)
                } else {
                    owner.confirmed += 1;
                    Ok(WireGroupResult::Published(ordinal))
                }
            }
            Command::Finish => {
                let owner = native
                    .take()
                    .ok_or(GroupError::Phase("destination ownership"))?;
                let (owner, reply) = finish_proofs(owner, seal, peer).await?;
                *native = Some(owner);
                reply
            }
            Command::Abort => {
                native
                    .take()
                    .ok_or(GroupError::Phase("destination ownership"))?
                    .abort()
                    .await?;
                Ok(WireGroupResult::Aborted)
            }
        };
        if effects {
            if let Some(owner) = native {
                *published = owner.confirmed;
            }
        }
        let reply = reply?;
        let finished = matches!(
            reply,
            WireGroupResult::DestinationComplete { .. } | WireGroupResult::Aborted
        );
        let partial_abort = reply == WireGroupResult::Aborted && *published != 0;
        if finished && !partial_abort {
            if let Some(owner) = native.take() {
                owner.abort().await?;
            }
            inbox.retire_admission();
        }
        send_result(sender, stream, reply).await?;
        if partial_abort {
            return Err(GroupError::Phase("group aborted after publication"));
        }
        if finished {
            return Ok(());
        }
    }
}
async fn complete_operation(
    native: Option<Destination>,
    result: Result<()>,
    published: u64,
) -> Result<()> {
    let cleanup = match native {
        Some(owner) => owner.abort().await,
        None => Ok(()),
    };
    let result = match (result, cleanup) {
        (Err(operation), Err(cleanup)) => Err(GroupError::Cleanup {
            operation: Box::new(operation),
            cleanup: Box::new(cleanup),
        }),
        (result, Ok(())) => result,
        (Ok(()), Err(cleanup)) => Err(cleanup),
    };
    result.map_err(|source| {
        if published == 0 {
            source
        } else {
            GroupError::PartialPublication {
                published,
                source: Box::new(source),
            }
        }
    })
}

pub(crate) async fn serve_prepared(
    ready: crate::remote::transfer::population::ReadyReconstruction,
    inbox: &mut StreamInbox,
    sender: &RouterSender,
    peer: PlatformOs,
    resolved: ResolvedOperand,
) -> Result<crate::engine::work::TransferSummary> {
    let summary = ready.captured_summary();
    let mut ready = Some(ready);
    let mut native = None;
    let mut published = 0;
    let result = async {
        let Some((declarations, seal)) =
            declarations(inbox, sender, peer, &resolved, &mut ready).await?
        else {
            return Ok(());
        };
        let captured = ready
            .take()
            .ok_or(GroupError::Phase("missing prepared creator"))?;
        let admission = sender.publication_admission();
        let owner = joined(move || {
            let (rooted, path, expected) = captured.group_target();
            let validate = (|| {
                let mut owner = Destination::new(Arc::new(rooted), declarations, seal, path, peer)?;
                if owner.first_observation.map(|(_, identity)| identity)
                    != expected.map(|basis| basis.identity())
                {
                    return Err(GroupError::Phase(
                        "adopted first declaration differs from capture",
                    ));
                }
                owner.validate_all(peer, false)?;
                Ok(owner)
            })();
            let mut owner = match validate {
                Ok(owner) => owner,
                Err(operation) => {
                    return match captured.abort_blocking() {
                        Ok(()) => Err(operation),
                        Err(cleanup) => Err(GroupError::Cleanup {
                            operation: Box::new(operation),
                            cleanup: Box::new(cleanup.into()),
                        }),
                    }
                }
            };
            let (stage, _, flags) = captured.into_staged_blocking()?;
            owner.owner = Some(NativeGroup::for_session(
                stage.into_group_blocking()?,
                Arc::clone(&owner.rooted),
                admission,
                None,
            ));
            owner.flags = flags;
            Ok(owner)
        })
        .await?;
        native = Some(owner);
        send_result(
            sender,
            inbox.stream_id(),
            WireGroupResult::Declarations(seal),
        )
        .await?;
        send_result(
            sender,
            inbox.stream_id(),
            WireGroupResult::DestinationReady {
                publish: true,
                size: summary.file_size,
                digest: Some(summary.digest),
                literal_bytes: summary.literal_bytes,
                reused_bytes: summary.reused_bytes,
            },
        )
        .await?;
        publication_loop(&mut native, inbox, sender, peer, seal, true, &mut published).await
    }
    .await;
    let result = if let Some(ready) = ready {
        let cleanup = joined(move || ready.abort_blocking().map_err(Into::into)).await;
        match (result, cleanup) {
            (Err(operation), Err(cleanup)) => Err(GroupError::Cleanup {
                operation: Box::new(operation),
                cleanup: Box::new(cleanup),
            }),
            (result, Ok(())) => result,
            (Ok(()), Err(cleanup)) => Err(cleanup),
        }
    } else {
        result
    };
    report_failure(
        sender,
        inbox.stream_id(),
        complete_operation(native, result, published).await,
    )
    .await?;
    Ok(summary)
}
