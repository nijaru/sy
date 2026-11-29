//! Closed native SOURCE metadata capture. Basic metadata opens no payload
//! reader; requested preservation and its version checks share one actual FD.
use super::io::Preservation;
#[cfg(unix)]
use super::native_source::NativeSource;
use super::source_capture::CaptureRequest;
use crate::engine::domain::Entry;
#[cfg(unix)]
use crate::engine::domain::EntryKind;
use crate::error::{Result, SyncError};

#[cfg(all(test, unix))]
mod tests;

#[derive(Clone, Copy)]
pub(crate) enum MetadataCaptureRequest {
    Preservation(CaptureRequest),
    DirectoryAccess,
}

impl MetadataCaptureRequest {
    pub(crate) fn preservation(self) -> CaptureRequest {
        match self {
            Self::Preservation(request) => request,
            Self::DirectoryAccess => CaptureRequest::default(),
        }
    }

    pub(crate) fn directory_access(self) -> bool {
        matches!(self, Self::DirectoryAccess)
    }
}

impl From<CaptureRequest> for MetadataCaptureRequest {
    fn from(request: CaptureRequest) -> Self {
        Self::Preservation(request)
    }
}

pub(crate) struct CapturedMetadata {
    pub metadata: super::FileMetadata,
    pub preservation: Preservation,
    pub flags: Option<u32>,
    pub directory_acl: Option<[u8; 32]>,
}

impl CapturedMetadata {
    /// Both native and serving SOURCE roles supply their already acquired,
    /// scanned namespace. The rooted operations enforce its candidate binding.
    pub(crate) async fn open_candidate(
        rooted: crate::rooted_fs::RootedFs,
        candidate: Entry,
        request: MetadataCaptureRequest,
    ) -> Result<Self> {
        tokio::task::spawn_blocking(move || Self::capture_blocking(rooted, candidate, request))
            .await
            .map_err(|error| SyncError::Config(format!("SOURCE metadata worker failed: {error}")))?
    }

    #[cfg(unix)]
    pub(crate) fn capture_blocking(
        rooted: crate::rooted_fs::RootedFs,
        candidate: Entry,
        request: MetadataCaptureRequest,
    ) -> Result<Self> {
        let directory_access = request.directory_access();
        let request = request.preservation();
        let changed = || {
            super::local::map_source_rooted_fs_error(rooted.changed_source_read(&candidate.path))
        };
        let expected = candidate
            .identity
            .filter(|_| candidate.is_file() || candidate.is_directory())
            .ok_or_else(|| {
                SyncError::Config(
                    "SOURCE metadata requires a bound file or directory candidate".into(),
                )
            })?;
        if candidate.is_directory() {
            let (metadata, preservation, directory_acl) = rooted
                .capture_source_directory_metadata_blocking(
                    &candidate.path,
                    expected,
                    crate::rooted_fs::DirectoryPreservationRequest {
                        xattrs: request.preservation.xattrs,
                        acl: request.preservation.acl,
                        bsd_flags: request.flags,
                        acl_access: directory_access,
                    },
                )
                .map_err(super::local::map_source_rooted_fs_error)?;
            return Ok(Self {
                metadata,
                preservation: Preservation {
                    xattrs: preservation.xattrs,
                    acl: preservation.acl,
                },
                flags: preservation.bsd_flags,
                directory_acl,
            });
        }
        if !request.preservation.xattrs && !request.preservation.acl {
            let (metadata, flags) = rooted
                .capture_source_file_metadata_blocking(
                    &candidate.path,
                    expected,
                    candidate.size,
                    request.flags,
                )
                .map_err(super::local::map_source_rooted_fs_error)?;
            return Ok(Self {
                metadata,
                preservation: Preservation::default(),
                flags,
                directory_acl: None,
            });
        }
        let file = rooted
            .open_source_input_blocking(&candidate.path)
            .map_err(super::local::map_source_rooted_fs_error)?;
        let input = NativeSource::new(file, Some(rooted.clone()), candidate.path.clone())?;
        let opened = input.file().metadata()?;
        if super::source_identity::metadata_identity(&opened, EntryKind::File) != Some(expected)
            || opened.len() != candidate.size
        {
            return Err(changed());
        }
        let (preservation, flags) = input.read_preservation(request)?;
        let metadata = input.metadata().clone();
        input.finish()?;
        Ok(Self {
            metadata,
            preservation,
            flags,
            directory_acl: None,
        })
    }

    #[cfg(not(unix))]
    pub(crate) fn capture_blocking(
        _rooted: crate::rooted_fs::RootedFs,
        _candidate: Entry,
        _request: MetadataCaptureRequest,
    ) -> Result<Self> {
        Err(SyncError::Config(
            "native SOURCE metadata capture is unsupported".into(),
        ))
    }
}
