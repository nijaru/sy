//! A PUSH page carries explicit, pipelined publish orders, not a preparation
//! receipt. Validate the entire envelope before staging. One writer processes
//! its ordinals in order; independent pages can commit in any order.
use super::path::{decode_relative_path, encode_relative_path, ensure_compatible_path_encoding};
use super::router::{IncomingStream, RouterSender};
use super::transfer::{capture_small_source, ProducerItem, RemoteTransferError as Error, Result};
use crate::endpoint::publication::PublicationAdmission;
use crate::endpoint::source_capture::SourceCapture;
use crate::endpoint::source_root::SourceRoot;
use crate::endpoint::transfer::ResolvedMetadata;
use crate::engine::action::Action;
use crate::engine::domain::{RelativePath, Timestamp};
use crate::engine::work::{TransferSummary, WorkItem};
use crate::protocol::{
    fetch_page as wire, Frame, FrameFlags, FrameKind, PlatformOs, ProtocolError, WireFileBegin,
};
use crate::rooted_fs::{RootedFs, RootedFsError};
use bytes::{BufMut, Bytes, BytesMut};
use std::sync::Arc;
use tokio::sync::Semaphore;

#[cfg(test)]
mod tests;

#[derive(Clone)]
pub(super) struct Limits {
    pages: Arc<Semaphore>,
    writers: Arc<Semaphore>,
}
impl Default for Limits {
    fn default() -> Self {
        Self {
            pages: Arc::new(Semaphore::new(wire::FLIGHT)),
            writers: Arc::new(Semaphore::new(8)),
        }
    }
}

fn invalid() -> Error {
    ProtocolError::InvalidMessage("invalid PUSH publication page").into()
}

// The trailing checksum binds the ordinal, name, metadata and literal. A
// truncated prefix is never a shorter valid request or receipt.
fn seal(mut bytes: BytesMut) -> Bytes {
    let digest = blake3::hash(&bytes);
    bytes.extend_from_slice(digest.as_bytes());
    bytes.freeze()
}
fn checked(bytes: &[u8]) -> Result<&[u8]> {
    let (body, digest) = bytes.split_at(bytes.len().checked_sub(32).ok_or_else(invalid)?);
    if blake3::hash(body).as_bytes() != digest {
        return Err(Error::DigestMismatch);
    }
    Ok(body)
}

pub(crate) struct Orders {
    payload: Bytes,
    pub files: Vec<(RelativePath, TransferSummary)>,
}

pub(crate) fn capture(
    root: SourceRoot,
    peer: PlatformOs,
    items: Vec<WorkItem<Action>>,
) -> Result<Orders> {
    ensure_compatible_path_encoding(peer)?;
    let mut out = BytesMut::new();
    let mut files = Vec::with_capacity(items.len());
    for (id, item) in items.into_iter().enumerate() {
        let Action::TransferFile {
            source,
            destination_path,
            destination: None,
            metadata,
        } = item.into_action()
        else {
            return Err(invalid());
        };
        if source.size > wire::FILE_BYTES || id >= wire::RECORDS {
            return Err(invalid());
        }
        let size = source.size;
        let capture =
            SourceCapture::open_candidate_blocking(root.clone(), source, Default::default())?;
        let resolved = metadata.resolve(capture.metadata())?;
        let begin = WireFileBegin::whole(encode_relative_path(destination_path.as_path())?, size)
            .with_metadata(
                resolved.unix_mode,
                resolved.modified.map(|t| (t.seconds(), t.nanoseconds())),
            )?
            .encode()?;
        if begin.len() > wire::REQUEST_BYTES {
            return Err(invalid());
        }
        let (source, _, _) = capture.into_native_parts();
        let (data, summary, _closed) = capture_small_source(source, size, None)?;
        out.put_u8(id as u8);
        out.put_u16(begin.len() as u16);
        out.extend_from_slice(&begin);
        out.extend_from_slice(&summary.digest);
        match data {
            Some(ProducerItem::Data(bytes)) => out.extend_from_slice(&bytes),
            None => (),
            _ => return Err(invalid()),
        }
        files.push((destination_path, summary));
    }
    Ok(Orders {
        payload: seal(out),
        files,
    })
}

struct Record<'a> {
    path: RelativePath,
    metadata: ResolvedMetadata,
    bytes: &'a [u8],
    digest: [u8; 32],
}
fn decode(payload: &[u8], peer: PlatformOs) -> Result<Vec<Record<'_>>> {
    let mut rest = checked(payload)?;
    let mut records = Vec::new();
    while !rest.is_empty() {
        let header = wire::take(&mut rest, 3)?;
        let len = u16::from_be_bytes([header[1], header[2]]) as usize;
        if records.len() >= wire::RECORDS
            || header[0] as usize != records.len()
            || len > wire::REQUEST_BYTES
        {
            return Err(invalid());
        }
        let begin = WireFileBegin::decode(wire::take(&mut rest, len)?)?;
        if begin.basis().is_some()
            || begin.bsd_flags().is_some()
            || begin.file_size() > wire::FILE_BYTES
        {
            return Err(invalid());
        }
        let metadata = ResolvedMetadata {
            unix_mode: begin.unix_mode(),
            modified: begin
                .modified()
                .map(|(s, n)| Timestamp::new(s, n))
                .transpose()
                .map_err(|_| invalid())?,
        };
        let size = begin.file_size() as usize;
        let path = decode_relative_path(begin.path, peer)?;
        if path.as_path().components().count() > 2
            || records.iter().any(|r: &Record| r.path == path)
        {
            return Err(invalid());
        }
        let digest = wire::take(&mut rest, 32)?;
        let bytes = wire::take(&mut rest, size)?;
        let hash = blake3::hash(bytes);
        if hash.as_bytes() != digest {
            return Err(Error::DigestMismatch);
        }
        records.push(Record {
            path,
            metadata,
            bytes,
            digest: *hash.as_bytes(),
        });
    }
    if records.is_empty() {
        return Err(invalid());
    }
    Ok(records)
}

const COMMITTED: u8 = 1;
const REFUSED: u8 = 2;
const UNCERTAIN: u8 = 3;
const FINALIZATION_FAILED: u8 = 4;
const NOT_STARTED: u8 = 5;

pub(crate) struct Receipt {
    pub confirmed: usize,
    pub failure: Option<String>,
}

fn receipt(
    request: blake3::Hash,
    count: usize,
    confirmed: usize,
    failure: Option<(u8, String)>,
) -> Bytes {
    let mut out = BytesMut::new();
    out.extend_from_slice(request.as_bytes());
    for id in 0..count {
        out.put_u8(id as u8);
        out.put_u8(if id < confirmed {
            COMMITTED
        } else if id == confirmed {
            failure.as_ref().expect("failed record").0
        } else {
            NOT_STARTED
        });
    }
    if let Some((_, detail)) = failure {
        out.extend_from_slice(&detail.as_bytes()[..detail.floor_char_boundary(4096)]);
    }
    seal(out)
}

fn verify(
    payload: &[u8],
    request: blake3::Hash,
    files: &[(RelativePath, TransferSummary)],
) -> Result<Receipt> {
    let mut rest = checked(payload)?;
    if wire::take(&mut rest, 32)? != request.as_bytes() {
        return Err(invalid());
    }
    let mut failed = None;
    for (id, (path, _)) in files.iter().enumerate() {
        let pair = wire::take(&mut rest, 2)?;
        if pair[0] as usize != id {
            return Err(invalid());
        }
        match (failed.is_some(), pair[1]) {
            (false, COMMITTED) | (true, NOT_STARTED) => (),
            (false, status @ (REFUSED | UNCERTAIN | FINALIZATION_FAILED)) => {
                failed = Some((id, path, status))
            }
            _ => return Err(invalid()),
        }
    }
    let detail = std::str::from_utf8(rest).map_err(|_| invalid())?;
    if let Some((id, path, status)) = failed {
        if detail.is_empty() {
            return Err(invalid());
        }
        let state = match status {
            REFUSED => "refused",
            UNCERTAIN => "may have committed",
            _ => "committed but finalization failed",
        };
        Ok(Receipt {
            confirmed: id,
            failure: Some(format!(
                "{path} {state} after {id} confirmed, {} not started: {detail}",
                files.len() - id - 1
            )),
        })
    } else {
        Ok(Receipt {
            confirmed: files.len(),
            failure: (!detail.is_empty()).then(|| {
                format!(
                    "all {} files committed; cleanup failed: {detail}",
                    files.len()
                )
            }),
        })
    }
}

pub(crate) async fn publish(
    sender: &RouterSender,
    orders: &Orders,
    run: &PublicationAdmission,
) -> Result<Receipt> {
    let mut inbox = sender.open_stream()?;
    let id = inbox.stream_id();
    let digest = blake3::hash(&orders.payload);
    let frame = Frame::new(
        FrameKind::PublishPage,
        FrameFlags::empty(),
        id,
        orders.payload.clone(),
    )?;
    // All sources are closed. A cancelled admission discards the entire
    // unsent page; after dispatch no missing response permits replay.
    let destination = sender.publication_admission();
    let mut permits = Vec::with_capacity(orders.files.len());
    for _ in &orders.files {
        permits.push((
            run.admit().map_err(|_| RootedFsError::CommitCancelled)?,
            destination
                .admit()
                .map_err(|_| RootedFsError::CommitCancelled)?,
        ));
    }
    let exchange = async {
        sender.send(frame).await?;
        let response = inbox.recv().await?.ok_or(Error::UnexpectedStreamEnd {
            stream_id: id.get(),
        })?;
        let frame = response.frame();
        if frame.kind() != FrameKind::PublishPageResult || !frame.flags().is_empty() {
            return Err(invalid());
        }
        verify(frame.payload(), digest, &orders.files)
    }
    .await;
    exchange.map_err(|error| {
        Error::PeerPublication(format!(
            "publication unconfirmed for {:?}: {error}",
            orders
                .files
                .iter()
                .map(|(p, _)| p.as_path())
                .collect::<Vec<_>>()
        ))
    })
}

pub(super) async fn serve(
    root: RootedFs,
    peer: PlatformOs,
    incoming: IncomingStream,
    sender: &RouterSender,
    limits: Limits,
) -> Result<()> {
    let id = incoming.stream_id();
    // Charge the complete request before releasing router byte permits.
    let page = limits.pages.try_acquire().map_err(|_| invalid())?;
    let payload = incoming.first.frame().payload().clone();
    drop(incoming.first);
    let slot = limits
        .writers
        .acquire_owned()
        .await
        .expect("writer pool stays open");
    let root = root.for_publication_page();
    let worker = root.clone();
    let admission = sender.publication_admission();
    let result = tokio::task::spawn_blocking(move || {
        let records = decode(&payload, peer)?;
        let count = records.len();
        let mut confirmed = 0;
        let mut failure = None;
        for record in records {
            let result = (|| -> Result<()> {
                let _work = admission
                    .admit()
                    .map_err(|_| RootedFsError::CommitCancelled)?;
                let stage = super::transfer::prepare_literal(
                    worker.begin_verified_create_blocking(&record.path)?,
                    record.metadata,
                    record.bytes,
                    &record.digest,
                )?;
                stage.commit_finalized_blocking(&admission).map_err(|e| {
                    super::transfer::population::publication_failure(&record.path, e)
                })?;
                Ok(())
            })();
            if let Err(error) = result {
                admission.close();
                let status = match error {
                    Error::PublishedButFinalizationFailed { .. } => FINALIZATION_FAILED,
                    Error::PublicationUnconfirmed { .. } => UNCERTAIN,
                    _ => REFUSED,
                };
                failure = Some((status, error.to_string()));
                break;
            }
            confirmed += 1;
        }
        Ok::<_, Error>((blake3::hash(&payload), count, confirmed, failure))
    })
    .await
    .map_err(|e| Error::ReconstructionJoin(e.to_string()))
    .and_then(|r| r);
    if result.is_err() {
        sender.publication_admission().close();
    }
    let cleanup = root.drain_staging().await;
    drop(slot);
    let (digest, count, confirmed, mut failure) = result.map_err(|e| match &cleanup {
        Ok(()) => e,
        Err(abort) => Error::PeerPublication(format!("{e}; cleanup failed: {abort}")),
    })?;
    if let Err(error) = cleanup {
        sender.publication_admission().close();
        if let Some((_, detail)) = &mut failure {
            *detail = format!("{detail}; cleanup failed: {error}");
        } else {
            failure = Some((COMMITTED, error.to_string()));
        }
    }
    // A failure receipt is terminal even for a peer that ignores it. Keep
    // the native error if the transport also fails while flushing the result.
    let error = failure.as_ref().map(|(_, message)| message.clone());
    let reply = receipt(digest, count, confirmed, failure);
    drop(page);
    let sent = sender
        .send(Frame::new(
            FrameKind::PublishPageResult,
            FrameFlags::empty(),
            id,
            reply,
        )?)
        .await;
    match (error, sent) {
        (None, result) => Ok(result?),
        (Some(detail), Ok(())) => Err(Error::PeerPublication(detail)),
        (Some(detail), Err(send)) => Err(Error::PeerPublication(format!(
            "{detail}; receipt failed: {send}"
        ))),
    }
}
