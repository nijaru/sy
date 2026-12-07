//! Destination-only directory finalization; SOURCE uses closed metadata capture.
use super::metadata::{RemoteMetadataError, Result};
use crate::engine::domain::{EntryIdentity, RelativePath, Timestamp};
use crate::protocol::{
    Frame, FrameFlags, FrameKind, PlatformOs, ProtocolError, WireDirectoryMetadata,
    WireDirectoryPreservation,
};
#[cfg(unix)]
use crate::protocol::{WireAcl, WireXattr, WireXattrResult};
use crate::remote::path::{
    decode_relative_path, encode_relative_path, ensure_compatible_path_encoding,
};
use crate::remote::router::{IncomingStream, RouterSender};
use crate::rooted_fs::{DirectoryPreservation, RootedFs};
use bytes::Bytes;

fn to_wire(value: &DirectoryPreservation) -> Result<WireDirectoryPreservation> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        let xattrs = value
            .xattrs
            .as_ref()
            .map(|entries| {
                WireXattrResult::new(
                    entries
                        .iter()
                        .map(|(name, value)| {
                            WireXattr::new(
                                Bytes::copy_from_slice(name.as_bytes()),
                                Bytes::copy_from_slice(value),
                            )
                        })
                        .collect::<crate::protocol::Result<Vec<_>>>()?,
                )
            })
            .transpose()?;
        Ok(WireDirectoryPreservation {
            xattrs,
            acl: value.acl.clone().map(WireAcl::new).transpose()?,
            flags: value.bsd_flags,
        })
    }
    #[cfg(not(unix))]
    {
        let _ = value;
        Err(ProtocolError::InvalidMessage("directory preservation requires Unix").into())
    }
}
fn from_wire(value: WireDirectoryPreservation) -> Result<DirectoryPreservation> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStringExt;
        Ok(DirectoryPreservation {
            xattrs: value.xattrs.map(|set| {
                set.entries()
                    .iter()
                    .map(|entry| {
                        (
                            std::ffi::OsString::from_vec(entry.name().to_vec()),
                            entry.value().to_vec(),
                        )
                    })
                    .collect()
            }),
            acl: value.acl.map(|acl| acl.text().to_owned()),
            bsd_flags: value.flags,
        })
    }
    #[cfg(not(unix))]
    {
        let _ = value;
        Err(ProtocolError::InvalidMessage("directory preservation requires Unix").into())
    }
}
async fn request(
    sender: &RouterSender,
    request: WireDirectoryMetadata,
    peer: PlatformOs,
) -> Result<()> {
    ensure_compatible_path_encoding(peer)?;
    let payload = request.encode()?;
    let mut inbox = sender.open_stream()?;
    let id = inbox.stream_id();
    sender
        .send(Frame::new(
            FrameKind::Metadata,
            FrameFlags::FINAL | FrameFlags::ACK_REQUIRED,
            id,
            payload,
        )?)
        .await?;
    let routed = inbox
        .recv()
        .await?
        .ok_or(RemoteMetadataError::UnexpectedStreamEnd {
            stream_id: id.get(),
        })?;
    let frame = routed.frame();
    if frame.stream_id() != id
        || frame.kind() != FrameKind::Ack
        || !frame.flags().is_empty()
        || !frame.payload().is_empty()
    {
        return Err(RemoteMetadataError::InvalidAck);
    }
    Ok(())
}
pub async fn finalize(
    sender: &RouterSender,
    path: &RelativePath,
    expected: EntryIdentity,
    mode: Option<u32>,
    modified: Option<Timestamp>,
    preservation: &DirectoryPreservation,
    peer: PlatformOs,
) -> Result<()> {
    request(
        sender,
        WireDirectoryMetadata {
            path: encode_relative_path(path.as_path())?,
            identity: *expected.as_bytes(),
            mode,
            modified,
            preservation: to_wire(preservation)?,
        },
        peer,
    )
    .await
}
pub async fn serve(
    rooted: RootedFs,
    incoming: IncomingStream,
    sender: &RouterSender,
    peer: PlatformOs,
) -> Result<()> {
    ensure_compatible_path_encoding(peer)?;
    let frame = incoming.first.frame();
    if frame.kind() != FrameKind::Metadata
        || frame.flags() != FrameFlags::FINAL | FrameFlags::ACK_REQUIRED
    {
        return Err(RemoteMetadataError::InvalidAck);
    }
    let id = frame.stream_id();
    let request = WireDirectoryMetadata::decode(frame.payload())?;
    let path = decode_relative_path(request.path, peer)?;
    if request
        .modified
        .is_some_and(|time| time.to_system_time().is_none())
    {
        return Err(
            ProtocolError::InvalidMessage("directory timestamp exceeds native range").into(),
        );
    }
    let expected = EntryIdentity::from_bytes(request.identity);
    let preservation = from_wire(request.preservation)?;
    drop(incoming);
    tokio::task::spawn_blocking(move || {
        apply(
            &rooted,
            &path,
            expected,
            request.mode,
            request.modified,
            &preservation,
        )
    })
    .await
    .map_err(|error| RemoteMetadataError::Worker(error.to_string()))??;
    sender
        .send(Frame::new(
            FrameKind::Ack,
            FrameFlags::empty(),
            id,
            Bytes::new(),
        )?)
        .await?;
    Ok(())
}

pub(super) fn apply(
    rooted: &RootedFs,
    path: &RelativePath,
    expected: EntryIdentity,
    mode: Option<u32>,
    modified: Option<Timestamp>,
    preservation: &DirectoryPreservation,
) -> Result<()> {
    rooted.verify_root_path_blocking()?;
    rooted.finalize_directory_blocking(path, expected, mode, modified, preservation)?;
    crate::endpoint::local::verify_committed_root(
        rooted,
        &rooted.root_path().join(path.as_path()),
    )?;
    Ok(())
}
