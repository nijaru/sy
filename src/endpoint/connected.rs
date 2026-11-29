//! Connected file operations. SOURCE owns capture traffic; DEST owns private
//! reconstruction readiness and same-stream publication, never SOURCE reads.
use super::source_capture::SourceCapture;
use crate::engine::domain::{Entry, RelativePath};
use crate::protocol::{FrameKind, StreamId, WireFileBasis};
use crate::remote::fetch::{FetchPolicy, FetchedFile};
use crate::remote::runtime::{ClientRemoteHandle, RemoteSessionError};
use crate::remote::transfer::{
    RemoteTransferError, TransferDestination, TransferMetadata, TransferStreamPolicy,
};
use crate::transfer::delta::BasisIndexLimits;

/// Only a receipt remains after the remote producer's validated FileEnd. It
/// cannot reopen a source or produce more bytes.
pub(crate) struct SourceReceipt {
    sender: crate::remote::router::RouterSender,
    stream: StreamId,
}

impl SourceReceipt {
    pub(crate) fn new(sender: crate::remote::router::RouterSender, stream: StreamId) -> Self {
        Self { sender, stream }
    }

    pub(crate) async fn acknowledge(self) -> Result<(), RemoteTransferError> {
        crate::remote::fetch::acknowledge_fetch(&self.sender, self.stream).await
    }

    pub(crate) async fn cancel(self) {
        if let Err(error) = crate::remote::fetch::cancel_fetch(&self.sender, self.stream).await {
            tracing::warn!(%error, "failed to release captured SOURCE receipt");
        }
    }
}

pub(crate) struct ConnectedSource<'a> {
    pub remote: &'a ClientRemoteHandle,
}

impl ConnectedSource<'_> {
    pub(crate) fn validate_link(&self) -> Result<(), RemoteSessionError> {
        self.remote.require_pull(FrameKind::Metadata)
    }

    pub(crate) async fn capture_link(
        &self,
        candidate: &Entry,
    ) -> Result<super::source_link::CapturedLink, RemoteSessionError> {
        self.validate_link()?;
        crate::remote::runtime::link_capture::request(
            &self.remote.sender(),
            candidate,
            self.remote.peer_platform(),
        )
        .await
        .map_err(Into::into)
    }

    pub(crate) fn validate_metadata(
        &self,
        request: super::source_capture::CaptureRequest,
    ) -> Result<(), RemoteSessionError> {
        self.remote.require_pull(FrameKind::Metadata)?;
        crate::protocol::PreservationRequest {
            xattrs: request.preservation.xattrs,
            acls: request.preservation.acl,
            flags: request.flags,
            ..Default::default()
        }
        .validate(self.remote.capabilities())?;
        Ok(())
    }

    pub(crate) async fn capture_metadata(
        &self,
        source: &Entry,
        request: super::source_metadata::MetadataCaptureRequest,
    ) -> Result<super::source_metadata::CapturedMetadata, RemoteSessionError> {
        self.validate_metadata(request.preservation())?;
        crate::remote::runtime::metadata_capture::request(
            &self.remote.sender(),
            source,
            request,
            self.remote.peer_platform(),
        )
        .await
        .map_err(Into::into)
    }

    pub(crate) fn validate(&self, policy: &FetchPolicy<'_>) -> Result<(), RemoteSessionError> {
        self.remote.require_pull(FrameKind::FileFetchRequest)?;
        crate::protocol::PreservationRequest {
            xattrs: policy.preservation.xattrs,
            acls: policy.preservation.acls,
            flags: policy.preservation.flags,
            ..Default::default()
        }
        .validate(self.remote.capabilities())?;
        if policy.compression.is_some() && !self.remote.capabilities().zstd {
            return Err(RemoteSessionError::PeerLacksZstd);
        }
        Ok(())
    }

    pub(crate) async fn capture_into(
        &self,
        source: &Entry,
        staged: Box<dyn super::io::StagedWriter>,
        policy: FetchPolicy<'_>,
    ) -> Result<(FetchedFile, Box<dyn super::io::StagedWriter>, SourceReceipt), RemoteTransferError>
    {
        let sender = self.remote.sender();
        let (capture, staged) = crate::remote::fetch::fetch_file(
            &sender,
            source,
            self.remote.peer_platform(),
            staged,
            policy,
        )
        .await?;
        let receipt = SourceReceipt::new(sender, capture.payload.stream_id);
        Ok((capture, staged, receipt))
    }
}

pub(crate) struct ConnectedDestination<'a> {
    pub remote: &'a ClientRemoteHandle,
}

impl ConnectedDestination<'_> {
    pub(crate) fn validate(&self, policy: TransferStreamPolicy) -> Result<(), RemoteSessionError> {
        self.remote.require_push(FrameKind::FileBegin)?;
        crate::protocol::PreservationRequest {
            xattrs: policy.preservation.xattrs,
            acls: policy.preservation.acls,
            flags: policy.preserve_flags,
            ..Default::default()
        }
        .validate(self.remote.capabilities())?;
        if policy.compression.is_some() && !self.remote.capabilities().zstd {
            return Err(RemoteSessionError::PeerLacksZstd);
        }
        Ok(())
    }

    pub(crate) async fn prepare_basis(
        &self,
        path: RelativePath,
        old: Option<&Entry>,
        delta_min_size: u64,
        delta_limits: BasisIndexLimits,
    ) -> Result<TransferDestination, RemoteSessionError> {
        let Some(old) = old else {
            return Ok(TransferDestination::create(path));
        };
        let identity = old
            .identity
            .ok_or_else(|| RemoteTransferError::DestinationChanged {
                path: path.as_path().to_path_buf(),
            })?;
        let expectation = WireFileBasis::new(old.size, *identity.as_bytes());
        let index = if delta_candidate(old, delta_min_size, self.remote.capabilities()) {
            self.remote.delta_basis(old, delta_limits).await?
        } else {
            None
        };
        Ok(match index {
            Some(index) => TransferDestination::delta(path, expectation, index),
            None => TransferDestination::whole(path, expectation),
        })
    }

    pub(crate) async fn prepare(
        &self,
        capture: SourceCapture,
        target: TransferDestination,
        metadata: TransferMetadata,
        policy: TransferStreamPolicy,
    ) -> Result<crate::remote::transfer::PreparedRemoteFile, RemoteTransferError> {
        crate::remote::transfer::prepare_captured_file_transfer(
            &self.remote.sender(),
            capture,
            target,
            metadata,
            self.remote.peer_platform(),
            policy,
        )
        .await
    }
}

pub(crate) fn delta_candidate(
    old: &Entry,
    minimum: u64,
    capabilities: &super::Capabilities,
) -> bool {
    old.is_file()
        && old.size >= minimum
        && old.identity.is_some()
        && old.unix_mode.is_none_or(|mode| mode & 0o444 != 0)
        && capabilities.rolling_signatures
}
