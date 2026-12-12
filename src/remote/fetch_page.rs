//! Independent file and directory pages. A stream owns one request, one bounded
//! response and one terminal ACK. No destination handle is held during fetch.
use super::path::{decode_relative_path, encode_relative_path, ensure_compatible_path_encoding};
use super::router::{RouterSender, StreamInbox};
use super::source_file::SourceFile;
use super::transfer::{capture_small_source, ProducerItem, RemoteTransferError as Error, Result};
use crate::engine::domain::{Entry, EntryIdentity, Timestamp};
use crate::engine::work::TransferSummary;
use crate::protocol::{
    fetch_page as wire, Frame, FrameFlags, FrameKind, PlatformOs, ProtocolError,
    WireFetchCompression, WireFileFetchRequest, WireFileMetadata,
};
use crate::rooted_fs::RootedFs;
use bytes::{BufMut, Bytes, BytesMut};

#[cfg(all(test, unix))]
mod tests;

pub(crate) struct Capture {
    pub metadata: crate::endpoint::FileMetadata,
    pub summary: TransferSummary,
    pub bytes: Bytes,
}

pub(crate) fn request(source: &Entry) -> Result<WireFileFetchRequest> {
    if !source.is_file() {
        return Err(Error::InvalidSource);
    }
    let identity = source.identity.ok_or(Error::MissingSourceIdentity)?;
    Ok(WireFileFetchRequest::new(
        encode_relative_path(source.path.as_path())?,
        source.size,
        *identity.as_bytes(),
        WireFetchCompression::None,
    ))
}

fn capture(root: RootedFs, peer: PlatformOs, request: Bytes) -> Result<Bytes> {
    let entries = wire::decode(&request)?;
    let mut out = BytesMut::with_capacity(
        32 + entries
            .iter()
            .map(|e| e.file_size() as usize + 68)
            .sum::<usize>(),
    );
    out.extend_from_slice(blake3::hash(&request).as_bytes());
    for (index, entry) in entries.into_iter().enumerate() {
        let path = decode_relative_path(entry.path.clone(), peer)?;
        let input = SourceFile::capture_input_blocking(
            root.clone(),
            path,
            EntryIdentity::from_bytes(entry.identity()),
            entry.file_size(),
            Default::default(),
        )?;
        let (source, _, flags) = input.into_native_parts();
        let actual = source.metadata();
        let modified = Timestamp::from_system_time(actual.modified).ok_or(
            ProtocolError::InvalidMessage("SOURCE timestamp out of range"),
        )?;
        #[cfg(unix)]
        let mode = Some(actual.mode & 0o7777);
        #[cfg(not(unix))]
        let mode = None;
        let metadata = WireFileMetadata::new(actual.size, mode, modified, flags)?.encode()?;
        let (item, summary, _closed) = capture_small_source(source, entry.file_size(), None)?;
        out.put_u8(index as u8);
        out.put_u8(metadata.len() as u8);
        out.extend_from_slice(&metadata);
        out.extend_from_slice(&summary.digest);
        match item {
            Some(ProducerItem::Data(bytes)) => out.extend_from_slice(&bytes),
            None => (),
            _ => {
                return Err(ProtocolError::InvalidMessage("unexpected encoded page literal").into())
            }
        }
    }
    Ok(out.freeze())
}

mod directories;
#[cfg(unix)]
pub(crate) use directories::observe;

pub(super) async fn serve(
    root: RootedFs,
    peer: PlatformOs,
    kind: FrameKind,
    request: Bytes,
    mut inbox: StreamInbox,
    sender: &RouterSender,
    readers: std::sync::Arc<tokio::sync::Semaphore>,
) -> Result<()> {
    let id = inbox.stream_id();
    // Network flight does not determine concurrent filesystem work. Release
    // the reader before sending; the scheduler retains reply credit until ACK.
    let reader = tokio::select! {
        biased;
        error = sender.closed() => return Err(Error::Router(error)),
        permit = readers.acquire_owned() => permit.expect("page reader pool stays open"),
    };
    let response = tokio::task::spawn_blocking(move || {
        let _reader = reader;
        match kind {
            FrameKind::FetchPage => capture(root, peer, request),
            FrameKind::FetchDirectoryPage => directories::capture(root, peer, request),
            _ => unreachable!("only admitted page openers reach this handler"),
        }
    })
    .await
    .map_err(|e| Error::ProducerJoin(e.to_string()))??;
    let frame = Frame::new(
        FrameKind::FetchPageResult,
        FrameFlags::empty(),
        id,
        response,
    )?;
    tokio::select! {
        biased;
        early = inbox.recv() => {
            let early = early?.ok_or(Error::UnexpectedStreamEnd { stream_id: id.get() })?;
            return Err(Error::PrematureFetchFrame(early.frame().kind()));
        }
        sent = sender.send(frame) => sent?,
    }
    super::fetch::receive_fetch_ack(&mut inbox, id).await
}

fn verify(
    payload: &Bytes,
    digest: blake3::Hash,
    requests: &[WireFileFetchRequest],
) -> Result<Vec<Capture>> {
    let mut rest = payload.as_ref();
    if wire::take(&mut rest, 32)? != digest.as_bytes() {
        return Err(Error::DigestMismatch);
    }
    let mut captures = Vec::with_capacity(requests.len());
    for (index, request) in requests.iter().enumerate() {
        let header = wire::take(&mut rest, 2)?;
        if header[0] as usize != index {
            return Err(ProtocolError::InvalidMessage("out-of-order page capture").into());
        }
        let (metadata, _) = super::fetch::decode_metadata(
            wire::take(&mut rest, header[1] as usize)?,
            request.file_size(),
            false,
        )?;
        let digest = wire::take(&mut rest, 32)?;
        let bytes = wire::take(&mut rest, request.file_size() as usize)?;
        let hash = blake3::hash(bytes);
        if hash.as_bytes() != digest {
            return Err(Error::DigestMismatch);
        }
        captures.push(Capture {
            metadata,
            bytes: payload.slice_ref(bytes),
            summary: TransferSummary {
                file_size: request.file_size(),
                digest: *hash.as_bytes(),
                literal_bytes: request.file_size(),
                reused_bytes: 0,
            },
        });
    }
    if !rest.is_empty() {
        return Err(ProtocolError::InvalidMessage("trailing page captures").into());
    }
    Ok(captures)
}

pub(crate) async fn fetch(
    sender: &RouterSender,
    peer: PlatformOs,
    requests: &[WireFileFetchRequest],
) -> Result<Vec<Capture>> {
    exchange(
        sender,
        peer,
        FrameKind::FetchPage,
        wire::encode(requests)?,
        |payload, request| verify(payload, blake3::hash(request), requests),
    )
    .await
}

async fn exchange<T>(
    sender: &RouterSender,
    peer: PlatformOs,
    kind: FrameKind,
    request: Bytes,
    verify_response: impl FnOnce(&Bytes, &[u8]) -> Result<T>,
) -> Result<T> {
    ensure_compatible_path_encoding(peer)?;
    let mut inbox = sender.open_stream()?;
    let id = inbox.stream_id();
    sender
        .send(Frame::new(kind, FrameFlags::empty(), id, request.clone())?)
        .await?;
    let response = inbox.recv().await?.ok_or(Error::UnexpectedStreamEnd {
        stream_id: id.get(),
    })?;
    let frame = response.frame();
    if let Some(detail) = super::router::stream_error(frame) {
        return Err(Error::Peer(detail));
    }
    if frame.kind() != FrameKind::FetchPageResult {
        return Err(Error::UnexpectedFrame {
            expected: FrameKind::FetchPageResult,
            actual: frame.kind(),
        });
    }
    // Drop router capacity before waiting for a writer. The page slot now
    // accounts for the shared allocation until its final slice is consumed.
    let captures = verify_response(frame.payload(), &request)?;
    drop(response);
    // This receipt confirms verified read completion, not local publication.
    super::fetch::acknowledge_fetch(sender, id).await?;
    Ok(captures)
}
