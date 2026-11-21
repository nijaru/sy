//! SOURCE link capture completes and closes before its single response.
#[cfg(all(test, unix))]
#[path = "link_capture/tests.rs"]
mod tests;
use crate::endpoint::source_link::CapturedLink;
use crate::engine::domain::{Entry, EntryIdentity, Timestamp};
use crate::protocol::{
    Frame, FrameFlags, FrameKind, PlatformOs, StreamId, WireLinkCapture, WireLinkCaptureResult,
};
use crate::remote::path::{
    decode_native_target, decode_relative_path, encode_native_target, encode_relative_path,
    ensure_compatible_path_encoding,
};
use crate::remote::router::RouterSender;
use crate::remote::runtime::metadata::{RemoteMetadataError, Result};
use crate::rooted_fs::RootedFs;

pub(crate) async fn request(
    sender: &RouterSender,
    source: &Entry,
    peer: PlatformOs,
) -> Result<CapturedLink> {
    ensure_compatible_path_encoding(peer)?;
    let identity = source
        .identity
        .filter(|_| source.kind == crate::engine::domain::EntryKind::Symlink)
        .ok_or_else(|| RemoteMetadataError::MissingObservation(source.path.clone()))?;
    let request = WireLinkCapture {
        path: encode_relative_path(source.path.as_path())?,
        identity: *identity.as_bytes(),
    };
    let payload = request.encode()?;
    let mut inbox = sender.open_stream()?;
    let stream = inbox.stream_id();
    sender
        .send(Frame::new(
            FrameKind::Metadata,
            FrameFlags::FINAL | FrameFlags::ACK_REQUIRED,
            stream,
            payload,
        )?)
        .await?;
    let routed = inbox
        .recv()
        .await?
        .ok_or(RemoteMetadataError::UnexpectedStreamEnd {
            stream_id: stream.get(),
        })?;
    let frame = routed.frame();
    if frame.kind() != FrameKind::Ack || !frame.flags().is_empty() || frame.stream_id() != stream {
        return Err(RemoteMetadataError::InvalidAck);
    }
    let result = WireLinkCaptureResult::decode(frame.payload())?;
    if result.modified.to_system_time().is_none() {
        return Err(crate::protocol::ProtocolError::InvalidMessage(
            "captured SOURCE timestamp exceeds native range",
        )
        .into());
    }
    Ok(CapturedLink {
        target: decode_native_target(result.target, peer)?,
        modified: result.modified,
    })
}

pub(crate) async fn serve(
    rooted: RootedFs,
    request: WireLinkCapture,
    stream: StreamId,
    sender: &RouterSender,
    peer: PlatformOs,
) -> Result<()> {
    let path = decode_relative_path(request.path, peer)?;
    let mut candidate = Entry::symlink(path, Default::default(), Timestamp::UNIX_EPOCH);
    candidate.identity = Some(EntryIdentity::from_bytes(request.identity));
    let captured = CapturedLink::open_candidate(rooted, candidate).await?;
    let result = WireLinkCaptureResult {
        target: encode_native_target(&captured.target, peer)?,
        modified: captured.modified,
    };
    sender
        .send(Frame::new(
            FrameKind::Ack,
            FrameFlags::empty(),
            stream,
            result.encode()?,
        )?)
        .await?;
    Ok(())
}
