//! Actual input custody: metadata and preservation belong to the byte handle,
//! not to discovery or independently reopened SOURCE paths.
use super::io::{Preservation, PreservationRequest};
use super::native_source::NativeSource;
use super::FileMetadata;
use crate::error::Result;

#[derive(Debug, Clone, Copy, Default)]
pub struct CaptureRequest {
    pub preservation: PreservationRequest,
    pub flags: bool,
}

/// The native input keeps its opening version through metadata capture and all
/// subsequent byte passes. Splitting population inputs never creates a new
/// baseline; the original input must still be finished before publication.
#[derive(Debug)]
pub struct SourceCapture {
    input: NativeSource,
    preservation: Preservation,
    flags: Option<u32>,
    candidate_identity: Option<crate::engine::domain::EntryIdentity>,
}

impl SourceCapture {
    /// Qualify a discovery candidate and acquire its actual native input on the
    /// opening worker. The returned owner spans preservation and every byte pass.
    pub(crate) async fn open_candidate(
        root: super::source_root::SourceRoot,
        source: crate::engine::domain::Entry,
        request: CaptureRequest,
    ) -> crate::remote::transfer::Result<Self> {
        tokio::task::spawn_blocking(move || Self::open_candidate_blocking(root, source, request))
            .await
            .map_err(|error| {
                crate::remote::transfer::RemoteTransferError::ProducerJoin(error.to_string())
            })?
    }

    pub(crate) fn open_candidate_blocking(
        root: super::source_root::SourceRoot,
        source: crate::engine::domain::Entry,
        request: CaptureRequest,
    ) -> crate::remote::transfer::Result<Self> {
        if !source.is_file() {
            return Err(crate::remote::transfer::RemoteTransferError::InvalidSource);
        }
        let identity = source
            .identity
            .ok_or(crate::remote::transfer::RemoteTransferError::MissingSourceIdentity)?;
        let mut input = crate::remote::source_file::SourceFile::capture_input_blocking(
            root.rooted(),
            source.path,
            identity,
            source.size,
            request,
        )?;
        input.candidate_identity = Some(identity);
        Ok(input)
    }

    pub(crate) fn capture_blocking(input: NativeSource, request: CaptureRequest) -> Result<Self> {
        let (mut preservation, flags) = input.read_preservation(request)?;
        let fingerprint =
            super::source_input::preservation_digest(input.metadata(), &mut preservation, flags);
        Ok(Self {
            input: input.with_preservation(fingerprint),
            preservation,
            flags,
            candidate_identity: None,
        })
    }

    pub(super) fn matches_direct_candidate(
        &self,
        owner: &crate::rooted_fs::RootedFs,
        path: &crate::engine::domain::RelativePath,
        identity: crate::engine::domain::EntryIdentity,
    ) -> bool {
        owner.uses_direct_source_address()
            && self.candidate_identity == Some(identity)
            && self.input.opened_by_direct_tree(owner, path)
    }

    pub(crate) fn metadata(&self) -> &FileMetadata {
        self.input.metadata()
    }

    pub(crate) fn into_native_parts(self) -> (NativeSource, Preservation, Option<u32>) {
        (self.input, self.preservation, self.flags)
    }
}
