pub use super::native_source::NativeSource;
use crate::endpoint::{Endpoint, FileMetadata};
use crate::error::{Result, SyncError};
use async_trait::async_trait;
use std::fs::File;
use std::path::Path;
use sy::engine::domain::EntryIdentity;
use tokio::io::{AsyncRead, AsyncReadExt};

/// Verification state for a staged transfer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VerificationStatus {
    NotRequested,
    Verified,
    Failed {
        expected: blake3::Hash,
        actual: blake3::Hash,
    },
}

/// Preservation payload read from a validated source before any destination
/// mutation and applied to private staging before commit.
///
/// Applying preservation before commit means a failure aborts staging and the
/// previous destination survives; no entry commits without its requested
/// xattrs/ACLs. BSD/platform flags that can block rename stay post-commit
/// finalization (see the transfer layer).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PreservationRequest {
    pub xattrs: bool,
    pub acl: bool,
}

#[derive(Debug, Clone, Default)]
pub struct Preservation {
    pub xattrs: Option<Vec<(std::ffi::OsString, Vec<u8>)>>,
    pub acl: Option<String>,
}

impl Preservation {
    pub(crate) const fn request(&self) -> PreservationRequest {
        PreservationRequest {
            xattrs: self.xattrs.is_some(),
            acl: self.acl.is_some(),
        }
    }

    pub const fn is_empty(&self) -> bool {
        self.xattrs.is_none() && self.acl.is_none()
    }
}

/// Destination state a staged write must still observe at commit.
#[derive(Debug, Clone, Copy)]
pub enum ExpectedDestination {
    /// A create: the destination path must remain absent through commit.
    Absent,
    /// An update: the destination must still carry the scanned identity.
    Unchanged(EntryIdentity),
    /// Capture the current destination identity when staging begins.
    SnapshotAtOpen,
    /// No scan observation exists; destination race checks are skipped.
    Unverified,
}

/// Verify the staged file's effective mode after preservation application.
///
/// ACL application can rewrite the mode bits it shares (the POSIX mask), so
/// the transfer layer proves the interaction held instead of assuming the
/// order was harmless.
#[cfg(unix)]
pub(crate) fn verify_staged_mode(path: &Path, expected_mode: Option<u32>) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;

    let Some(expected_mode) = expected_mode else {
        return Ok(());
    };
    // `FileMetadata.mode` may carry the full st_mode; permission bits are the
    // contract here.
    let expected = expected_mode & 0o7777;
    let observed = std::fs::symlink_metadata(path)?.permissions().mode() & 0o7777;
    if observed != expected {
        return Err(SyncError::PreservationConflict {
            path: path.to_path_buf(),
            expected,
            actual: observed,
        });
    }
    Ok(())
}

#[cfg(not(unix))]
pub(crate) fn verify_staged_mode(_path: &Path, _expected_mode: Option<u32>) -> Result<()> {
    Ok(())
}

/// Requested effects on private staging, separate from source observations.
/// An absent timestamp leaves the native write time untouched.
#[derive(Debug, Clone, Copy)]
pub struct StagedMetadata {
    pub modified: Option<std::time::SystemTime>,
    pub unix_mode: Option<u32>,
}

impl From<&FileMetadata> for StagedMetadata {
    fn from(metadata: &FileMetadata) -> Self {
        Self {
            modified: Some(metadata.modified),
            unix_mode: {
                #[cfg(unix)]
                {
                    Some(metadata.mode)
                }
                #[cfg(not(unix))]
                {
                    None
                }
            },
        }
    }
}

/// Transactional destination write.
///
/// Implementations write into endpoint-private staging state. The writer must
/// honor the `ExpectedDestination` passed to `Endpoint::begin_write` both when
/// staging begins and immediately before commit. `commit` makes the staged
/// object visible at the destination path and returns its pending original
/// publication owner, not a completion proof. Dropping or aborting a writer
/// before commit must leave the previous destination intact whenever the
/// endpoint can provide atomic replacement semantics.
#[async_trait]
pub trait StagedWriter: Send {
    async fn write(&mut self, data: &[u8]) -> Result<()>;
    /// Apply xattrs, then mode/time, then ACLs, and verify the requested mode.
    /// Keep this one endpoint-owned operation: xattrs may include a native ACL,
    /// while ACL application can change the mode's mask. A final chmod is not
    /// permission to silently rewrite the requested ACL.
    async fn prepare_metadata(
        &mut self,
        metadata: &StagedMetadata,
        preservation: &Preservation,
    ) -> Result<()>;

    /// Hash the bytes currently in staging without making them visible.
    ///
    /// Endpoints that advertise staged verification must return `Some(hash)`.
    async fn staged_hash(&mut self) -> Result<Option<blake3::Hash>> {
        Ok(None)
    }

    /// Copy from an endpoint-provided held file into private staging. This is
    /// reserved for native same-host strategies; generic endpoint pairs use
    /// the bounded async `write` path. The source handle is returned so the
    /// transfer layer can validate the same observation after copying.
    async fn copy_from_native_file(
        &mut self,
        _source: NativeSource,
    ) -> Result<(NativeSource, u64)> {
        Err(SyncError::Config(
            "destination cannot copy from a native source handle".to_string(),
        ))
    }

    /// Attempt a sparse-aware copy from a held source into private staging.
    /// `None` means sparse extents are unavailable or the source has no holes;
    /// in that case staging is unchanged and the returned source can be copied
    /// through `copy_from_native_file` instead. Implementations must not retain
    /// an extent list proportional to file fragmentation.
    async fn copy_sparse_from_native_file(
        &mut self,
        source: NativeSource,
    ) -> Result<(NativeSource, Option<u64>)> {
        Ok((source, None))
    }

    /// Attempt a descriptor-bound reflink patch from a held source and prior
    /// destination into private staging. `None` means the endpoint/platform
    /// cannot safely perform this optimization; staging must remain unchanged
    /// so the caller can abort it and use whole-file copy instead. Return both
    /// handles for post-copy identity checks.
    async fn reflink_patch_from_native_files(
        &mut self,
        source: NativeSource,
        destination_basis: File,
        _source_size: u64,
    ) -> Result<(NativeSource, File, Option<u64>)> {
        Ok((source, destination_basis, None))
    }

    /// Seal staging after bytes and preservation. Publication must validate
    /// this observation rather than refreshing a verification seal.
    async fn prepare_publication(&mut self) -> Result<()>;

    /// Hand the same private creator to native hardlink publication. This is
    /// adoption, not publication; implementations must not reopen a visible
    /// name or link a SOURCE inode. Unsupported adapters abort their stage.
    async fn into_native_group(self: Box<Self>) -> Result<NativeGroupStage> {
        let operation = SyncError::Config("destination cannot adopt native group staging".into());
        self.abort()
            .await
            .map_err(|abort| SyncError::StagingAbortFailed {
                operation: operation.to_string(),
                abort: abort.to_string(),
            })?;
        Err(operation)
    }

    async fn commit(self: Box<Self>) -> Result<Box<dyn PendingPublication>>;

    /// Publish a prepared stage through its required completion boundary.
    /// Adapters may finish without suspending between publication and proof.
    async fn commit_and_finalize(
        self: Box<Self>,
        flags: Option<u32>,
    ) -> Result<sy::rooted_fs::PublishedFileProof> {
        self.commit().await?.finalize(flags).await
    }

    async fn abort(self: Box<Self>) -> Result<()>;
}

/// The original private DEST creator and anchor for native group publication.
/// No SOURCE input is retained; adoption alone makes no member visible.
#[must_use = "native group stages must be published or aborted"]
pub struct NativeGroupStage(pub(crate) sy::rooted_fs::RootedStagedGroup);

/// Owns an already-visible replacement until required finalization succeeds.
///
/// The endpoint retains the original staging authority across this boundary;
/// it must not reopen the published path to acquire mutation ownership. Only
/// `finalize` returns a completion proof. Dropping this owner cannot roll back
/// publication and does not authorize source removal.
#[async_trait]
pub trait PendingPublication: Send + std::fmt::Debug {
    async fn finalize(
        self: Box<Self>,
        flags: Option<u32>,
    ) -> Result<sy::rooted_fs::PublishedFileProof>;
}

/// Abort owned staging while retaining both the operation and cleanup failures.
pub(crate) async fn abort_staged_writer(
    writer: Box<dyn StagedWriter>,
    operation: &SyncError,
) -> Result<()> {
    writer
        .abort()
        .await
        .map_err(|abort| SyncError::StagingAbortFailed {
            operation: operation.to_string(),
            abort: abort.to_string(),
        })
}

/// A completed private file capture. This value retains no SOURCE byte reader,
/// bulk producer or capture-validation callback.
#[must_use = "prepared files must be published or aborted"]
pub struct PreparedFile {
    writer: Box<dyn StagedWriter>,
    verification: VerificationStatus,
    flags: Option<u32>,
}

impl std::fmt::Debug for PreparedFile {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("PreparedFile")
            .field("verification", &self.verification)
            .field("flags", &self.flags)
            .finish_non_exhaustive()
    }
}

impl PreparedFile {
    /// Adopt a stage whose byte strategy has already checked digest, metadata
    /// and publication seal. It uses the ordinary destination publication owner.
    pub(crate) fn verified(writer: Box<dyn StagedWriter>, flags: Option<u32>) -> Self {
        Self {
            writer,
            verification: VerificationStatus::Verified,
            flags,
        }
    }

    /// Adopt a sealed stage when content verification was not requested.
    #[cfg(unix)]
    pub(crate) fn unverified(writer: Box<dyn StagedWriter>, flags: Option<u32>) -> Self {
        Self {
            writer,
            verification: VerificationStatus::NotRequested,
            flags,
        }
    }

    pub fn verification(&self) -> VerificationStatus {
        self.verification
    }

    pub async fn publish(self) -> Result<(VerificationStatus, sy::rooted_fs::PublishedFileProof)> {
        let proof = self.writer.commit_and_finalize(self.flags).await?;
        Ok((self.verification, proof))
    }

    pub(crate) async fn into_native_group(
        self,
    ) -> Result<(sy::rooted_fs::RootedStagedGroup, Option<u32>)> {
        let stage = self.writer.into_native_group().await?;
        Ok((stage.0, self.flags))
    }

    pub async fn abort(self) -> Result<()> {
        self.writer.abort().await
    }

    pub(crate) async fn abort_for(self, operation: &SyncError) -> Result<()> {
        abort_staged_writer(self.writer, operation).await
    }
}

#[derive(Debug)]
pub(crate) enum PreparationOutcome {
    Prepared(PreparedFile),
    VerificationFailed {
        expected: blake3::Hash,
        actual: blake3::Hash,
    },
}

impl PreparationOutcome {
    pub(crate) fn into_prepared(self) -> Result<PreparedFile> {
        match self {
            Self::Prepared(file) => Ok(file),
            Self::VerificationFailed { expected, actual } => Err(SyncError::Config(format!(
                "staged content hash mismatch: expected {expected}, got {actual}"
            ))),
        }
    }
}

/// Apply preservation, verify the staged bytes and seal the private file.
/// Preparation never publishes. A failed preparation aborts only its own stage.
pub(crate) async fn prepare_staged_file(
    mut writer: Box<dyn StagedWriter>,
    metadata: &StagedMetadata,
    preservation: &Preservation,
    expected_hash: Option<blake3::Hash>,
    flags: Option<u32>,
) -> Result<PreparationOutcome> {
    let prepared = async {
        writer.prepare_metadata(metadata, preservation).await?;

        let verification = if let Some(expected) = expected_hash {
            let actual = writer.staged_hash().await?.ok_or_else(|| {
                SyncError::Config("destination cannot verify staged bytes before commit".into())
            })?;
            if expected != actual {
                return Ok(VerificationStatus::Failed { expected, actual });
            }
            VerificationStatus::Verified
        } else {
            VerificationStatus::NotRequested
        };

        writer.prepare_publication().await?;
        Ok(verification)
    }
    .await;

    match prepared {
        Ok(VerificationStatus::Failed { expected, actual }) => {
            let operation =
                format!("staged content hash mismatch: expected {expected}, got {actual}");
            let cause = SyncError::Config(operation);
            // An abort failure means staging cleanup is uncertain and must not
            // be reported as an ordinary verification result.
            abort_staged_writer(writer, &cause).await?;
            Ok(PreparationOutcome::VerificationFailed { expected, actual })
        }
        Ok(verification) => Ok(PreparationOutcome::Prepared(PreparedFile {
            writer,
            verification,
            flags,
        })),
        Err(operation) => {
            abort_staged_writer(writer, &operation).await?;
            Err(operation)
        }
    }
}

/// Result of a bounded streaming copy.
#[derive(Debug)]
pub struct StreamCopyResult {
    pub bytes_written: u64,
    pub prepared: PreparedFile,
    pub(crate) source_digest: Option<[u8; 32]>,
}

/// Inputs for one bounded streaming copy.
pub struct StreamCopyPolicy<'a> {
    /// Original metadata observed for the selected source object, including a
    /// followed symlink target. Size controls bounded copying, not preservation.
    pub metadata: &'a FileMetadata,
    /// Selected effects on staging; absence is not a source-metadata fallback.
    pub staged_metadata: &'a StagedMetadata,
    pub flags: Option<u32>,
    /// Hash bytes as they flow and verify the staged result before commit.
    pub verify: bool,
    /// Destination state required at staging and again at commit.
    pub expected_destination: ExpectedDestination,
    /// Shared `--bwlimit` pacing applied at the userspace byte stream.
    pub rate_limiter:
        Option<&'a std::sync::Arc<std::sync::Mutex<crate::sync::ratelimit::RateLimiter>>>,
    /// Preservation payload applied to private staging.
    pub preservation: &'a Preservation,
}

/// Copy one file between endpoints without whole-file buffering.
///
/// Hashing is opt-in. When verification is requested, the source is hashed as
/// bytes flow through the pipeline and the staged destination is hashed before
/// commit. A mismatch aborts staging and leaves the old destination intact.
///
/// `policy.rate_limiter` optionally paces the copy: each chunk consumes tokens
/// from the shared `--bwlimit` bucket before it is written, so the pacing point
/// is exactly the userspace byte stream (native kernel copies bypass this path
/// entirely when a limit is set).
///
/// EOF must complete source validation. The reader is released before preparing
/// the destination result; publication is a separate destination-only operation.
/// Any error aborts staging.
pub(crate) async fn copy_file_streaming_from_reader(
    mut reader: impl AsyncRead + Unpin + Send,
    source_path: &Path,
    dest: &dyn Endpoint,
    dest_path: &Path,
    policy: &StreamCopyPolicy<'_>,
) -> Result<StreamCopyResult> {
    const BUFFER_SIZE: usize = 1024 * 1024;

    let metadata = policy.metadata;
    let mut writer = dest
        .begin_write(dest_path, policy.expected_destination)
        .await?;
    let mut buffer = vec![0_u8; BUFFER_SIZE];
    let mut hasher = policy.verify.then(blake3::Hasher::new);
    let mut bytes_written = 0_u64;

    loop {
        let read = match reader.read(&mut buffer).await {
            Ok(read) => read,
            Err(error) => {
                let operation = SyncError::Io(error);
                abort_staged_writer(writer, &operation).await?;
                return Err(operation);
            }
        };

        if read == 0 {
            break;
        }
        if read as u64 > metadata.size - bytes_written {
            let operation = SyncError::SourceChanged {
                path: source_path.to_path_buf(),
            };
            abort_staged_writer(writer, &operation).await?;
            return Err(operation);
        }

        if let Some(hasher) = hasher.as_mut() {
            hasher.update(&buffer[..read]);
        }
        if let Some(limiter) = policy.rate_limiter {
            // Discard the poisoned mutex error (which owns the guard) before
            // awaiting staging cleanup; no blocking guard may cross an await.
            let sleep = limiter
                .lock()
                .map(|mut limiter| limiter.consume(read as u64))
                .ok();
            let Some(sleep) = sleep else {
                let operation = SyncError::Config("rate limiter poisoned".to_string());
                abort_staged_writer(writer, &operation).await?;
                return Err(operation);
            };
            if !sleep.is_zero() {
                tokio::time::sleep(sleep).await;
            }
        }
        if let Err(operation) = writer.write(&buffer[..read]).await {
            abort_staged_writer(writer, &operation).await?;
            return Err(operation);
        }
        bytes_written += read as u64;
    }

    if bytes_written != metadata.size {
        let operation = SyncError::SourceChanged {
            path: source_path.to_path_buf(),
        };
        abort_staged_writer(writer, &operation).await?;
        return Err(operation);
    }

    drop(reader);
    let expected_hash = hasher.map(|hasher| hasher.finalize());
    let prepared = prepare_staged_file(
        writer,
        policy.staged_metadata,
        policy.preservation,
        expected_hash,
        policy.flags,
    )
    .await?
    .into_prepared()?;
    Ok(StreamCopyResult {
        bytes_written,
        prepared,
        source_digest: expected_hash.map(|hash| *hash.as_bytes()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::pin::Pin;
    use std::time::SystemTime;

    struct TrackedReader {
        bytes: std::io::Cursor<&'static [u8]>,
        released: std::sync::Arc<std::sync::atomic::AtomicBool>,
    }

    impl AsyncRead for TrackedReader {
        fn poll_read(
            self: Pin<&mut Self>,
            context: &mut std::task::Context<'_>,
            output: &mut tokio::io::ReadBuf<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            Pin::new(&mut self.get_mut().bytes).poll_read(context, output)
        }
    }

    impl Drop for TrackedReader {
        fn drop(&mut self) {
            self.released
                .store(true, std::sync::atomic::Ordering::SeqCst);
        }
    }

    #[tokio::test]
    async fn streaming_preparation_releases_source_reader() {
        use crate::endpoint::local::LocalEndpoint;
        let root = tempfile::tempdir().unwrap();
        let endpoint = LocalEndpoint::new(root.path().to_path_buf());
        let released = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let reader = TrackedReader {
            bytes: std::io::Cursor::new(&b"data"[..]),
            released: released.clone(),
        };
        let metadata = FileMetadata {
            size: 4,
            modified: SystemTime::UNIX_EPOCH,
            is_dir: false,
            is_symlink: false,
            #[cfg(unix)]
            mode: 0o600,
        };
        let copied = copy_file_streaming_from_reader(
            Box::pin(reader),
            Path::new("source"),
            &endpoint,
            Path::new("file"),
            &StreamCopyPolicy {
                metadata: &metadata,
                staged_metadata: &StagedMetadata::from(&metadata),
                flags: None,
                verify: true,
                expected_destination: ExpectedDestination::Absent,
                rate_limiter: None,
                preservation: &Preservation::default(),
            },
        )
        .await
        .unwrap();
        assert!(released.load(std::sync::atomic::Ordering::SeqCst));
        assert!(!root.path().join("file").exists());
        copied.prepared.publish().await.unwrap();
        assert_eq!(std::fs::read(root.path().join("file")).unwrap(), b"data");
    }

    #[tokio::test]
    async fn streaming_length_mismatch_aborts_before_publication() {
        use crate::endpoint::local::LocalEndpoint;

        for size in [3, 5] {
            let root = tempfile::tempdir().unwrap();
            let destination = root.path().join("file");
            std::fs::write(&destination, b"old").unwrap();
            let endpoint = LocalEndpoint::new(root.path().to_path_buf());
            let metadata = FileMetadata {
                size,
                modified: SystemTime::UNIX_EPOCH,
                is_dir: false,
                is_symlink: false,
                #[cfg(unix)]
                mode: 0o600,
            };
            let preservation = Preservation::default();
            let error = copy_file_streaming_from_reader(
                Box::pin(&b"data"[..]),
                Path::new("source"),
                &endpoint,
                Path::new("file"),
                &StreamCopyPolicy {
                    metadata: &metadata,
                    staged_metadata: &StagedMetadata::from(&metadata),
                    flags: None,
                    verify: false,
                    expected_destination: ExpectedDestination::SnapshotAtOpen,
                    rate_limiter: None,
                    preservation: &preservation,
                },
            )
            .await
            .unwrap_err();

            assert!(matches!(error, SyncError::SourceChanged { .. }));
            assert_eq!(std::fs::read(&destination).unwrap(), b"old");
            assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 1);
        }
    }

    #[tokio::test]
    async fn preparation_keeps_old_until_explicit_publication_or_abort() {
        use crate::endpoint::local::LocalEndpoint;

        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("file");
        std::fs::write(&path, b"old").unwrap();
        let endpoint = LocalEndpoint::new(root.path().to_path_buf());
        let mut writer = endpoint
            .begin_write(Path::new("file"), ExpectedDestination::SnapshotAtOpen)
            .await
            .unwrap();
        writer.write(b"bytes").await.unwrap();
        let metadata = FileMetadata {
            size: 5,
            modified: SystemTime::UNIX_EPOCH,
            is_dir: false,
            is_symlink: false,
            #[cfg(unix)]
            mode: 0o640,
        };
        let preservation = Preservation::default();
        let prepared = prepare_staged_file(
            writer,
            &StagedMetadata::from(&metadata),
            &preservation,
            Some(blake3::hash(b"bytes")),
            None,
        )
        .await
        .unwrap()
        .into_prepared()
        .unwrap();

        assert_eq!(prepared.verification(), VerificationStatus::Verified);
        assert_eq!(std::fs::read(&path).unwrap(), b"old");
        prepared.abort().await.unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"old");
        assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 1);

        let copied = copy_file_streaming_from_reader(
            Box::pin(&b"bytes"[..]),
            Path::new("source"),
            &endpoint,
            Path::new("file"),
            &StreamCopyPolicy {
                metadata: &metadata,
                staged_metadata: &StagedMetadata::from(&metadata),
                flags: None,
                verify: true,
                expected_destination: ExpectedDestination::SnapshotAtOpen,
                rate_limiter: None,
                preservation: &preservation,
            },
        )
        .await
        .unwrap();
        assert_eq!(copied.bytes_written, 5);
        assert_eq!(std::fs::read(&path).unwrap(), b"old");
        let (verification, _) = copied.prepared.publish().await.unwrap();
        assert_eq!(verification, VerificationStatus::Verified);
        assert_eq!(std::fs::read(&path).unwrap(), b"bytes");
        assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 1);
    }
}
