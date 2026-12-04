//! Bounded readless selected-name probe. All authority closes before its ACK.
#[cfg(all(test, unix))]
#[path = "source_tests.rs"]
mod tests;
use super::declarations::Declarations;
use super::{next_frame, send_result, GroupError, Result};
use crate::engine::domain::EntryIdentity;
use crate::protocol::{
    FrameKind, PlatformOs, ResolvedOperand, WireEntryKind, WireGroupMember, WireGroupOpen,
    WireGroupResult, WireGroupRole, WireGroupSeal,
};
use crate::remote::path::decode_relative_path;
use crate::remote::router::{IncomingStream, RouterSender};
use crate::remote::source_file::SourceObservation;
use crate::rooted_fs::RootedFs;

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
        return Err(GroupError::Phase("invalid group opener stream or flags"));
    }
    let open = WireGroupOpen::decode(first.frame().payload())?;
    if open.role != WireGroupRole::SourceCandidates {
        return Err(GroupError::Phase("invalid source candidate role"));
    }
    drop(first);
    let reservation = sender.reserve_scratch();
    let mut declarations =
        tokio::task::spawn_blocking(move || Declarations::with_reservation(reservation))
            .await
            .map_err(|error| GroupError::Worker(error.to_string()))??;
    let sealed = loop {
        let routed = next_frame(&mut inbox).await?;
        let frame = routed.frame();
        match frame.kind() {
            FrameKind::GroupMember => {
                crate::remote::runtime::scope::authorize(&resolved, frame, peer)?;
                let member = WireGroupMember::decode(frame.payload())?;
                if !matches!(member.observation, Some((WireEntryKind::File, _))) {
                    return Err(GroupError::Phase("source member requires file identity"));
                }
                declarations = tokio::task::spawn_blocking(move || {
                    declarations.append(&member)?;
                    Ok::<_, GroupError>(declarations)
                })
                .await
                .map_err(|error| GroupError::Worker(error.to_string()))??;
            }
            FrameKind::GroupMembersEnd => break WireGroupSeal::decode(frame.payload())?,
            _ => return Err(GroupError::Phase("expected source declarations")),
        }
    };
    tokio::task::spawn_blocking(move || {
        declarations.seal(sealed)?;
        let basis = open
            .file
            .basis()
            .ok_or(GroupError::Phase("source observation missing"))?;
        let mut cursor = declarations.cursor()?;
        let first = declarations
            .next(&mut cursor)?
            .ok_or(GroupError::Phase("empty source declarations"))?;
        if first.path != open.file.path
            || first.observation != Some((WireEntryKind::File, basis.identity()))
            || basis.file_size() != open.file.file_size()
        {
            return Err(GroupError::Phase(
                "source opener differs from first declaration",
            ));
        }
        let source = SourceObservation::capture_blocking(
            rooted,
            decode_relative_path(first.path, peer)?,
            EntryIdentity::from_bytes(basis.identity()),
            basis.file_size(),
        )?;
        let mut cursor = declarations.cursor()?;
        while let Some(member) = declarations.next(&mut cursor)? {
            let Some((WireEntryKind::File, identity)) = member.observation else {
                return Err(GroupError::Phase("source member requires file identity"));
            };
            source.validate_member_blocking(
                &decode_relative_path(member.path, peer)?,
                EntryIdentity::from_bytes(identity),
            )?;
        }
        source.validate_blocking()?;
        drop(source);
        drop(declarations);
        Ok::<_, GroupError>(())
    })
    .await
    .map_err(|error| GroupError::Worker(error.to_string()))??;
    inbox.retire_admission();
    send_result(sender, stream, WireGroupResult::Declarations(sealed)).await
}
