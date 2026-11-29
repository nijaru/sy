//! SOURCE placement and closed metadata capture. Byte strategies retain their
//! native/connected implementations; this role never publishes a destination.
use super::connected::ConnectedSource;
use super::source_capture::CaptureRequest;
use super::source_metadata::CapturedMetadata;
use super::source_root::SourceRoot;
use super::Endpoint;
use crate::engine::domain::Entry;

pub(crate) enum Source<'a> {
    Native(&'a SourceRoot),
    Connected(ConnectedSource<'a>),
}

#[derive(Debug, thiserror::Error)]
pub enum SourceError {
    #[error(transparent)]
    Local(#[from] crate::error::SyncError),
    #[error(transparent)]
    Session(#[from] crate::remote::runtime::RemoteSessionError),
    #[error(transparent)]
    Preservation(#[from] crate::remote::transfer::RemoteTransferError),
}

impl Source<'_> {
    pub(crate) fn validate_link(&self) -> Result<(), SourceError> {
        if let Self::Connected(endpoint) = self {
            endpoint.validate_link()?;
        }
        Ok(())
    }

    pub(crate) async fn capture_link(
        &self,
        candidate: &Entry,
    ) -> Result<super::source_link::CapturedLink, SourceError> {
        self.validate_link()?;
        Ok(match self {
            Self::Native(root) => {
                super::source_link::CapturedLink::open_candidate(root.rooted(), candidate.clone())
                    .await?
            }
            Self::Connected(endpoint) => endpoint.capture_link(candidate).await?,
        })
    }

    pub(crate) fn validate_metadata(&self, request: CaptureRequest) -> Result<(), SourceError> {
        match self {
            Self::Native(root) => {
                crate::protocol::PreservationRequest {
                    xattrs: request.preservation.xattrs,
                    acls: request.preservation.acl,
                    flags: request.flags,
                    ..Default::default()
                }
                .validate(root.endpoint().capabilities())?;
            }
            Self::Connected(endpoint) => endpoint.validate_metadata(request)?,
        }
        Ok(())
    }

    pub(crate) async fn capture_metadata(
        &self,
        candidate: &Entry,
        request: CaptureRequest,
    ) -> Result<CapturedMetadata, SourceError> {
        self.capture(candidate, request.into()).await
    }

    pub(crate) async fn capture_directory_access(
        &self,
        candidate: &Entry,
    ) -> Result<CapturedMetadata, SourceError> {
        self.capture(
            candidate,
            super::source_metadata::MetadataCaptureRequest::DirectoryAccess,
        )
        .await
    }

    async fn capture(
        &self,
        candidate: &Entry,
        request: super::source_metadata::MetadataCaptureRequest,
    ) -> Result<CapturedMetadata, SourceError> {
        self.validate_metadata(request.preservation())?;
        Ok(match self {
            Self::Native(root) => {
                CapturedMetadata::open_candidate(root.rooted(), candidate.clone(), request).await?
            }
            Self::Connected(endpoint) => endpoint.capture_metadata(candidate, request).await?,
        })
    }
}
