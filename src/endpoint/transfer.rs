//! Capability-driven file transfer selection for the v0.5 architecture.
//!
//! The common path prefers endpoint-native filesystem primitives when both
//! sides expose native paths. Generic endpoint pairs fall back to bounded
//! staged streaming. Local updates may use a reflink clone + patch when that
//! reduces physical writes; non-COW local files use a normal whole-file copy.

use super::native_source::NativeSource;
use crate::endpoint::io::{
    copy_file_streaming_from_reader, ExpectedDestination, PreparedFile, Preservation,
    PreservationRequest, StreamCopyPolicy, VerificationStatus,
};
use crate::endpoint::receipt::PublishedDestinationReceipt;
use crate::endpoint::{Endpoint, FileMetadata};
use crate::error::{Result, SyncError};
#[cfg(target_os = "linux")]
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use sy::engine::domain::{EntryIdentity, RelativePath, Timestamp};

const TRANSFER_BUFFER_SIZE: usize = 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransferStrategy {
    NativeSparseCopy,
    ReflinkPatch,
    NativeWholeCopy,
    Streaming,
}

#[derive(Debug, Clone)]
pub struct TransferOptions {
    pub update: bool,
    pub verify: bool,
    /// Explicit source-follow intent. Native following requires original
    /// SOURCE qualification; guards and readers never reopen a lexical target.
    pub follow_symlinks: bool,
    /// Optional shared bandwidth pacing in bytes per second (`--bwlimit`).
    /// When set, native kernel fast paths (fs::copy, reflink) are bypassed:
    /// pacing requires bytes to flow through this process where the token
    /// bucket can meter them.
    pub rate_limiter: Option<std::sync::Arc<std::sync::Mutex<crate::sync::ratelimit::RateLimiter>>>,
    /// Identity expectations checked while capturing SOURCE and at publication of DESTINATION.
    pub identity: TransferIdentity,
    /// Preservation payload read from the validated source; applied to staging
    /// before commit so a failure aborts instead of committing bare content.
    pub preservation: Preservation,
    /// Attributes to capture from the same opened source file that supplies
    /// bytes. Requested fields replace the corresponding payload values.
    pub preservation_request: PreservationRequest,
    /// Capture flags from the actual byte handle; rename-incompatible values
    /// are applied on the owner's held published inode.
    pub preserve_flags: bool,
    /// Policy resolved against the captured input, never discovery scalars.
    pub metadata: MetadataIntent,
}

/// Mode selection is policy; SOURCE values are read only from the captured input.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ModeIntent {
    #[default]
    Source,
    Exact(u32),
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MetadataIntent {
    pub mode: ModeIntent,
    pub preserve_times: bool,
}

/// Concrete metadata after resolving intent against the actual captured input.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ResolvedMetadata {
    pub unix_mode: Option<u32>,
    pub modified: Option<Timestamp>,
}

impl MetadataIntent {
    pub fn resolve(self, captured: &FileMetadata) -> Result<ResolvedMetadata> {
        #[cfg(unix)]
        let unix_mode = Some(match self.mode {
            ModeIntent::Source => captured.mode & 0o7777,
            ModeIntent::Exact(mode) => mode,
        });
        #[cfg(not(unix))]
        let unix_mode = match self.mode {
            ModeIntent::Source => None,
            ModeIntent::Exact(_) => {
                return Err(SyncError::Config(
                    "Unix mode preservation is not supported on this platform".into(),
                ))
            }
        };
        let modified = if self.preserve_times {
            Some(
                Timestamp::from_system_time(captured.modified).ok_or_else(|| {
                    SyncError::Config(
                        "captured SOURCE timestamp is outside the supported range".into(),
                    )
                })?,
            )
        } else {
            None
        };
        Ok(ResolvedMetadata {
            unix_mode,
            modified,
        })
    }
}

impl ResolvedMetadata {
    pub fn staged(self) -> Result<super::io::StagedMetadata> {
        Ok(super::io::StagedMetadata {
            modified: self
                .modified
                .map(|time| {
                    time.to_system_time().ok_or_else(|| {
                        SyncError::Config(
                            "requested timestamp is outside the supported range".into(),
                        )
                    })
                })
                .transpose()?,
            unix_mode: self.unix_mode,
        })
    }
}

fn verify_open_source_identity(
    file: &std::fs::File,
    expected: Option<EntryIdentity>,
    path: &RelativePath,
    rooted: Option<&crate::rooted_fs::RootedFs>,
) -> Result<()> {
    let Some(expected) = expected else {
        return Ok(());
    };
    let actual = match rooted {
        Some(rooted) => rooted
            .source_file_identity_blocking(file)
            .map_err(super::local::map_source_rooted_fs_error)?,
        None => crate::endpoint::local_identity::metadata_identity(
            &file.metadata()?,
            sy::engine::domain::EntryKind::File,
        ),
    };
    if actual != Some(expected) {
        return Err(match rooted {
            Some(rooted) => {
                super::local::map_source_rooted_fs_error(rooted.changed_source_read(path))
            }
            None => SyncError::SourceChanged {
                path: path.as_path().to_path_buf(),
            },
        });
    }
    Ok(())
}

fn verify_open_source_size(file: &std::fs::File, expected_size: u64, path: &Path) -> Result<()> {
    if file.metadata()?.len() != expected_size {
        return Err(SyncError::SourceChanged {
            path: path.to_path_buf(),
        });
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn verify_open_destination_identity(
    file: &std::fs::File,
    expected: EntryIdentity,
    path: &Path,
) -> Result<()> {
    let metadata = file.metadata()?;
    let actual = crate::endpoint::local_identity::metadata_identity(
        &metadata,
        sy::engine::domain::EntryKind::File,
    );
    if actual != Some(expected) {
        return Err(SyncError::DestinationChanged {
            path: path.to_path_buf(),
        });
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TransferResult {
    pub bytes_written: u64,
    pub strategy: TransferStrategy,
    pub verification: VerificationStatus,
    pub receipt: PublishedDestinationReceipt,
}

#[derive(Debug)]
struct NativeTransferResult {
    bytes_written: u64,
    prepared: PreparedFile,
    closed: super::source_input::ClosedInput,
    source_digest: Option<[u8; 32]>,
}

enum NativeCopyAttempt {
    Prepared(NativeTransferResult),
    Unsupported(Box<NativeSource>),
}

/// Completed byte and metadata preparation, with no retained SOURCE input.
#[derive(Debug)]
#[must_use = "prepared transfers must be published or aborted"]
pub struct PreparedTransfer {
    copy: NativeTransferResult,
    strategy: TransferStrategy,
    source: RelativePath,
    destination: RelativePath,
    source_identity: Option<EntryIdentity>,
    file_size: u64,
}

impl PreparedTransfer {
    pub(crate) fn into_prepared(
        self,
    ) -> (
        PreparedFile,
        crate::engine::work::TransferSummary,
        Option<super::source_input::CopiedInput>,
    ) {
        (
            self.copy.prepared,
            crate::engine::work::TransferSummary {
                file_size: self.file_size,
                digest: self.copy.source_digest.unwrap_or([0; 32]),
                literal_bytes: self.copy.bytes_written,
                reused_bytes: 0,
            },
            self.copy.closed.with_integrity(self.copy.source_digest),
        )
    }

    pub async fn publish(self) -> Result<TransferResult> {
        let (verification, publication) = self.copy.prepared.publish().await?;
        let receipt = PublishedDestinationReceipt::for_file(
            self.source,
            self.destination,
            self.source_identity,
            &verification,
            publication,
            self.copy.closed.with_integrity(self.copy.source_digest),
        );
        Ok(TransferResult {
            bytes_written: self.copy.bytes_written,
            strategy: self.strategy,
            verification,
            receipt,
        })
    }

    pub async fn abort(self) -> Result<()> {
        self.copy.prepared.abort().await
    }
}

struct NativeStagedCopyPolicy {
    metadata: FileMetadata,
    staged_metadata: super::io::StagedMetadata,
    expected_destination: ExpectedDestination,
    verify: bool,
    checks: CaptureValidation,
    preservation: Preservation,
    final_flags: Option<u32>,
}

#[cfg(target_os = "linux")]
struct NativeReflinkPatchPolicy {
    source_path: PathBuf,
    metadata: FileMetadata,
    staged_metadata: super::io::StagedMetadata,
    expected_destination: ExpectedDestination,
    verify: bool,
    checks: CaptureValidation,
    preservation: Preservation,
    final_flags: Option<u32>,
}

/// Expected SOURCE identity while capturing a file.
#[derive(Debug, Clone, Copy)]
pub enum SourceExpectation {
    /// Scan-time identity: validated at capture start and completion.
    Scanned(EntryIdentity),
    /// No scan observation exists (single-file copy): capture an identity at
    /// capture start and validate it at completion to detect mid-capture edits.
    SnapshotAtOpen,
    /// No observation is available; source race checks are skipped and the
    /// weaker guarantee is the caller's documented limitation.
    Unverified,
}

/// Scan-time identity expectations for one transfer.
#[derive(Debug, Clone, Copy)]
pub struct TransferIdentity {
    pub source: SourceExpectation,
    pub destination: ExpectedDestination,
}

impl TransferIdentity {
    /// No race observations at all. Only for callers that genuinely cannot
    /// observe identity on their platform.
    pub const fn unverified() -> Self {
        Self {
            source: SourceExpectation::Unverified,
            destination: ExpectedDestination::Unverified,
        }
    }
}

/// One observed identity state of a path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Observation {
    Identified(EntryIdentity),
    /// The platform cannot produce identity tokens (weaker guarantee).
    Unidentified,
    Missing,
}

fn observe(path: &Path, follow_symlinks: bool) -> Result<Observation> {
    let metadata = if follow_symlinks {
        std::fs::metadata(path)
    } else {
        std::fs::symlink_metadata(path)
    };
    match metadata {
        Ok(metadata) => Ok(
            match crate::endpoint::local_identity::identity_for_metadata(&metadata) {
                Some(identity) => Observation::Identified(identity),
                None => Observation::Unidentified,
            },
        ),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Observation::Missing),
        Err(error) => Err(SyncError::Io(error)),
    }
}

#[derive(Debug, Clone)]
struct SourceCheck {
    path: PathBuf,
    follow_symlinks: bool,
    identity: EntryIdentity,
}

/// Deterministic race injection before capture completion checks.
/// Production callers pass `None`;
/// unit tests inject filesystem mutations here to exercise abort paths.
type RaceHook = std::sync::Arc<dyn Fn() + Send + Sync>;

/// Which validation point is running.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CheckPoint {
    /// Right after expectation resolution, before any staging work.
    Open,
    /// After SOURCE bytes finish, before returning prepared work.
    Captured,
}

#[derive(Clone)]
enum CaptureValidation {
    /// Opening already qualified this exact candidate. Native copying must
    /// finish the same rooted read window before returning its stage.
    Direct(EntryIdentity),
    Replay(Box<SourceCaptureChecks>),
}

impl CaptureValidation {
    fn expected_source_identity(&self) -> Option<EntryIdentity> {
        match self {
            Self::Direct(identity) => Some(*identity),
            Self::Replay(checks) => checks.expected_source_identity(),
        }
    }
}

/// SOURCE checks that must finish before prepared work escapes.
///
/// Destination expectations are
/// passed unchanged to the endpoint transaction, which owns rooted validation
/// before staging and publication; a lexical destination stat is not authority.
#[derive(Clone)]
struct SourceCaptureChecks {
    source: Option<SourceCheck>,
    source_rooted: Option<crate::rooted_fs::RootedFs>,
    source_relative: RelativePath,
    test_hook: Option<RaceHook>,
}

fn require_native(path: Option<&Path>, role: &str) -> Result<PathBuf> {
    path.map(Path::to_path_buf).ok_or_else(|| {
        SyncError::Config(format!(
            "endpoint cannot re-observe {role} identity for transfer race checks"
        ))
    })
}

impl SourceCaptureChecks {
    fn resolve(
        identity: TransferIdentity,
        source_rooted: Option<crate::rooted_fs::RootedFs>,
        source_relative: RelativePath,
        source_native: Option<&Path>,
        follow_symlinks: bool,
        test_hook: Option<RaceHook>,
    ) -> Result<Self> {
        let source = match identity.source {
            SourceExpectation::Scanned(expected) => {
                let path = require_native(source_native, "source")?;
                Some(SourceCheck {
                    path,
                    follow_symlinks,
                    identity: expected,
                })
            }
            SourceExpectation::SnapshotAtOpen => {
                let path = require_native(source_native, "source")?;
                let observation = if follow_symlinks {
                    match source_rooted.as_ref() {
                        Some(rooted) => rooted
                            .source_input_identity_blocking(&source_relative)
                            .map_err(super::local::map_source_rooted_fs_error)?
                            .map_or(Observation::Unidentified, Observation::Identified),
                        None => observe(&path, true)?,
                    }
                } else {
                    match source_rooted.as_ref() {
                        Some(rooted) => rooted
                            .path_identity_blocking(&source_relative)
                            .map_err(super::local::map_source_rooted_fs_error)?
                            .map_or(Observation::Missing, |(_, identity)| {
                                Observation::Identified(identity)
                            }),
                        None => observe(&path, false)?,
                    }
                };
                match observation {
                    Observation::Identified(identity) => Some(SourceCheck {
                        path,
                        follow_symlinks,
                        identity,
                    }),
                    Observation::Missing => {
                        return Err(SyncError::SourceChanged { path });
                    }
                    Observation::Unidentified => None,
                }
            }
            SourceExpectation::Unverified => None,
        };
        Ok(Self {
            source,
            source_rooted,
            source_relative,
            test_hook,
        })
    }

    /// Check SOURCE before accepting its capture. Destination checks remain
    /// independent and run again when the prepared file is published.
    fn verify_source(&self, checkpoint: CheckPoint) -> Result<()> {
        if checkpoint == CheckPoint::Captured {
            if let Some(hook) = &self.test_hook {
                hook();
            }
        }
        if let Some(rooted) = &self.source_rooted {
            rooted
                .verify_root_path_blocking()
                .and_then(|()| rooted.validate_source_input_binding_blocking(&self.source_relative))
                .map_err(|error| {
                    if matches!(
                        error,
                        crate::rooted_fs::RootedFsError::SourceBindingChanged(_)
                    ) {
                        SyncError::SourceChanged {
                            path: self.source.as_ref().map_or_else(
                                || rooted.root_path().join(self.source_relative.as_path()),
                                |source| source.path.clone(),
                            ),
                        }
                    } else {
                        super::local::map_source_rooted_fs_error(error)
                    }
                })?;
        }
        if let Some(expected) = &self.source {
            let matches = if let Some(rooted) = self.source_rooted.as_ref() {
                if expected.follow_symlinks {
                    rooted
                        .source_input_identity_blocking(&self.source_relative)
                        .map_err(super::local::map_source_rooted_fs_error)?
                        == Some(expected.identity)
                } else {
                    rooted
                        .path_identity_blocking(&self.source_relative)
                        .map_err(super::local::map_source_rooted_fs_error)?
                        == Some((crate::engine::domain::EntryKind::File, expected.identity))
                }
            } else {
                observe(&expected.path, expected.follow_symlinks)?
                    == Observation::Identified(expected.identity)
            };
            if !matches {
                return Err(match &self.source_rooted {
                    Some(rooted) => super::local::map_source_rooted_fs_error(
                        rooted.changed_source_read(&self.source_relative),
                    ),
                    None => SyncError::SourceChanged {
                        path: expected.path.clone(),
                    },
                });
            }
        }
        Ok(())
    }

    fn expected_source_identity(&self) -> Option<EntryIdentity> {
        self.source.as_ref().map(|source| source.identity)
    }
}

#[cfg(test)]
pub(crate) async fn transfer_file(
    source: &dyn Endpoint,
    source_path: &Path,
    dest: &dyn Endpoint,
    dest_path: &Path,
    options: TransferOptions,
) -> Result<TransferResult> {
    prepare_file(source, source_path, dest, dest_path, options)
        .await?
        .publish()
        .await
}

/// Capture bytes and requested metadata into a private destination file.
/// Publication is explicit and does not access SOURCE again.
pub async fn prepare_file(
    source: &dyn Endpoint,
    source_path: &Path,
    dest: &dyn Endpoint,
    dest_path: &Path,
    options: TransferOptions,
) -> Result<PreparedTransfer> {
    prepare_file_inner(source, source_path, dest, dest_path, options, None, None).await
}

/// Transfer with a deterministic race hook for unit tests.
#[cfg(test)]
pub(crate) async fn transfer_file_with_hook(
    source: &dyn Endpoint,
    source_path: &Path,
    dest: &dyn Endpoint,
    dest_path: &Path,
    options: TransferOptions,
    test_hook: RaceHook,
) -> Result<TransferResult> {
    prepare_file_inner(
        source,
        source_path,
        dest,
        dest_path,
        options,
        Some(test_hook),
        None,
    )
    .await?
    .publish()
    .await
}

pub(crate) async fn prepare_captured_file(
    source: &super::local::LocalEndpoint,
    source_path: &Path,
    dest: &dyn Endpoint,
    dest_path: &Path,
    options: TransferOptions,
    capture: super::source_capture::SourceCapture,
) -> Result<PreparedTransfer> {
    prepare_file_inner(
        source,
        source_path,
        dest,
        dest_path,
        options,
        None,
        Some(QualifiedCapture {
            capture,
            owner: source.acquired_rooted_fs(),
        }),
    )
    .await
}

struct QualifiedCapture<'a> {
    capture: super::source_capture::SourceCapture,
    owner: Option<&'a crate::rooted_fs::RootedFs>,
}

async fn prepare_file_inner(
    source: &dyn Endpoint,
    source_path: &Path,
    dest: &dyn Endpoint,
    dest_path: &Path,
    options: TransferOptions,
    test_hook: Option<RaceHook>,
    capture: Option<QualifiedCapture<'_>>,
) -> Result<PreparedTransfer> {
    let source_caps = source.capabilities();
    let dest_caps = dest.capabilities();

    tracing::trace!(
        source = ?source.endpoint_type(),
        dest = ?dest.endpoint_type(),
        source_streaming = source_caps.streaming_read,
        dest_staged = dest_caps.staged_write,
        dest_atomic = dest_caps.atomic_rename,
        dest_server_copy = dest_caps.server_side_copy,
        dest_mtime_precision_ns = dest_caps.modtime_precision.as_nanos(),
        verify = options.verify,
        "selecting transfer strategy"
    );

    // Race checks need re-observable native paths; strategies below may still
    // prefer streaming. Native strategy selection additionally requires the
    // bytes to flow through this process when pacing is requested.
    let source_native = source.native_path(source_path);
    let dest_native = dest.native_path(dest_path);
    let source_relative = RelativePath::new(source_path.to_path_buf())
        .map_err(|error| SyncError::Config(error.to_string()))?;
    let expected_destination = options.identity.destination;
    let dest_relative = RelativePath::new(dest_path.to_path_buf())
        .map_err(|error| SyncError::Config(error.to_string()))?;

    let native_strategy = options.rate_limiter.is_none()
        && source_native.is_some()
        && dest_native.is_some()
        && dest_caps.atomic_rename
        && !options.follow_symlinks;
    let direct_identity = match (&capture, options.identity.source) {
        (
            Some(QualifiedCapture {
                capture,
                owner: Some(owner),
            }),
            SourceExpectation::Scanned(identity),
        ) if native_strategy
            && test_hook.is_none()
            && capture.matches_direct_candidate(owner, &source_relative, identity) =>
        {
            Some(identity)
        }
        _ => None,
    };
    let checks = if let Some(identity) = direct_identity {
        CaptureValidation::Direct(identity)
    } else {
        let source_rooted = source.source_rooted_authority().await?;
        let source_for_checks = source_relative.clone();
        let checks = tokio::task::spawn_blocking(move || {
            let checks = SourceCaptureChecks::resolve(
                options.identity,
                source_rooted,
                source_for_checks,
                source_native.as_deref(),
                options.follow_symlinks,
                test_hook,
            )?;
            checks.verify_source(CheckPoint::Open)?;
            Ok::<_, SyncError>(checks)
        })
        .await
        .map_err(|error| SyncError::Io(std::io::Error::other(error)))??;
        CaptureValidation::Replay(Box::new(checks))
    };
    let capture = match capture {
        Some(QualifiedCapture { capture, .. }) => capture,
        None => {
            source
                .capture_file(
                    source_path,
                    options.follow_symlinks,
                    super::source_capture::CaptureRequest {
                        preservation: options.preservation_request,
                        flags: options.preserve_flags,
                    },
                )
                .await?
        }
    };
    let (mut source_file, captured, final_flags) = capture.into_native_parts();
    if let CaptureValidation::Replay(checks) = &checks {
        verify_open_source_identity(
            source_file.file(),
            checks.expected_source_identity(),
            &source_relative,
            checks.source_rooted.as_ref(),
        )?;
    }
    let metadata = source_file.metadata().clone();
    let staged_metadata = options.metadata.resolve(&metadata)?.staged()?;
    let mut preservation = options.preservation;
    if options.preservation_request.xattrs {
        preservation.xattrs = captured.xattrs;
    }
    if options.preservation_request.acl {
        preservation.acl = captured.acl;
    }

    let expected_source = checks.expected_source_identity();
    let file_size = metadata.size;
    let prepared_transfer = move |copy, strategy| PreparedTransfer {
        copy,
        strategy,
        source: source_relative.clone(),
        destination: dest_relative.clone(),
        source_identity: expected_source,
        file_size,
    };

    if native_strategy {
        let sparse_candidate = if source_caps.sparse && dest_caps.sparse {
            match native_file_is_sparse(source_file.file()) {
                Ok(true) => {
                    source
                        .native_file_has_sparse_holes(source_file.file())
                        .await?
                }
                Ok(false) => false,
                Err(error) => {
                    tracing::debug!("native sparse candidate check failed: {error}");
                    false
                }
            }
        } else {
            false
        };
        if sparse_candidate {
            let attempt = native_sparse_staged_copy(
                source_file,
                source_path,
                dest,
                dest_path,
                NativeStagedCopyPolicy {
                    metadata: metadata.clone(),
                    staged_metadata,
                    expected_destination,
                    verify: options.verify,
                    checks: checks.clone(),
                    preservation: preservation.clone(),
                    final_flags,
                },
            )
            .await?;
            source_file = match attempt {
                NativeCopyAttempt::Prepared(result) => {
                    return Ok(prepared_transfer(
                        result,
                        TransferStrategy::NativeSparseCopy,
                    ));
                }
                NativeCopyAttempt::Unsupported(file) => *file,
            };
        }

        #[cfg(target_os = "linux")]
        if options.update
            && metadata.size >= 16 * 1024 * 1024
            && source_caps.random_read
            && dest_caps.random_write
            && dest_caps.reflink
        {
            let attempt = reflink_patch(
                source_file,
                dest,
                dest_path,
                NativeReflinkPatchPolicy {
                    source_path: source_path.to_path_buf(),
                    metadata: metadata.clone(),
                    staged_metadata,
                    expected_destination,
                    verify: options.verify,
                    checks: checks.clone(),
                    preservation: preservation.clone(),
                    final_flags,
                },
            )
            .await?;
            source_file = match attempt {
                NativeCopyAttempt::Prepared(result) => {
                    return Ok(prepared_transfer(result, TransferStrategy::ReflinkPatch));
                }
                NativeCopyAttempt::Unsupported(file) => *file,
            };
        }

        let result = native_whole_staged_copy(
            source_file,
            source_path,
            dest,
            dest_path,
            NativeStagedCopyPolicy {
                metadata,
                staged_metadata,
                expected_destination,
                verify: options.verify,
                checks,
                preservation,
                final_flags,
            },
        )
        .await?;
        return Ok(prepared_transfer(result, TransferStrategy::NativeWholeCopy));
    }

    if source_caps.streaming_read && dest_caps.staged_write {
        if options.verify && !dest_caps.staged_verify {
            return Err(SyncError::Config(format!(
                "{:?} destination cannot verify staged bytes before commit",
                dest.endpoint_type()
            )));
        }

        let mut reader = super::source_reader::SourceReader::new(source_file);
        let expected_identity = checks.expected_source_identity();
        let expected_size = metadata.size;
        let result = copy_file_streaming_from_reader(
            &mut reader,
            source_path,
            dest,
            dest_path,
            &StreamCopyPolicy {
                metadata: &metadata,
                staged_metadata: &staged_metadata,
                verify: options.verify,
                expected_destination,
                rate_limiter: options.rate_limiter.as_ref(),
                preservation: &preservation,
                flags: final_flags,
            },
        )
        .await?;
        let closed = match reader.into_closed() {
            Ok(closed) => closed,
            Err(error) => {
                let operation = SyncError::Io(error);
                result.prepared.abort_for(&operation).await?;
                return Err(operation);
            }
        };
        let (prepared, _) = finish_source_capture(
            result.prepared,
            checks,
            None,
            expected_identity,
            expected_size,
            source_path.to_path_buf(),
        )
        .await?;
        return Ok(prepared_transfer(
            NativeTransferResult {
                bytes_written: result.bytes_written,
                prepared,
                closed,
                source_digest: result.source_digest,
            },
            TransferStrategy::Streaming,
        ));
    }

    Err(SyncError::Config(format!(
        "no safe transfer strategy for {:?} -> {:?}",
        source.endpoint_type(),
        dest.endpoint_type()
    )))
}

async fn native_whole_staged_copy(
    mut source_file: NativeSource,
    source_path: &Path,
    dest: &dyn Endpoint,
    dest_path: &Path,
    policy: NativeStagedCopyPolicy,
) -> Result<NativeTransferResult> {
    let expected_hash = if policy.verify {
        let native_source = source_file;
        let (source, hash) =
            tokio::task::spawn_blocking(move || native_source.read(hash_native_open_file))
                .await
                .map_err(|error| SyncError::Io(std::io::Error::other(error.to_string())))??;
        source_file = source;
        Some(hash)
    } else {
        None
    };
    let mut writer = dest
        .begin_write(dest_path, policy.expected_destination)
        .await?;
    let (source_file, bytes_written) = match writer.copy_from_native_file(source_file).await {
        Ok(copied) => copied,
        Err(operation) => {
            crate::endpoint::io::abort_staged_writer(writer, &operation).await?;
            return Err(operation);
        }
    };
    if bytes_written != policy.metadata.size {
        let operation = SyncError::SourceChanged {
            path: source_path.to_path_buf(),
        };
        crate::endpoint::io::abort_staged_writer(writer, &operation).await?;
        return Err(operation);
    }

    let prepared = crate::endpoint::io::prepare_staged_file(
        writer,
        &policy.staged_metadata,
        &policy.preservation,
        expected_hash,
        policy.final_flags,
    )
    .await?
    .into_prepared()?;
    let expected_source = policy.checks.expected_source_identity();
    let (prepared, closed) = finish_source_capture(
        prepared,
        policy.checks,
        Some(source_file),
        expected_source,
        policy.metadata.size,
        source_path.to_path_buf(),
    )
    .await?;

    Ok(NativeTransferResult {
        bytes_written,
        prepared,
        closed: closed.expect("native preparation closes its held input"),
        source_digest: expected_hash.map(|hash| *hash.as_bytes()),
    })
}

#[cfg(target_os = "linux")]
fn native_file_supports_reflink(file: &std::fs::File) -> std::io::Result<bool> {
    use std::os::fd::AsRawFd;
    let mut stat = std::mem::MaybeUninit::<libc::statfs>::zeroed();
    // SAFETY: file's descriptor is live; stat is writable for one statfs.
    if unsafe { libc::fstatfs(file.as_raw_fd(), stat.as_mut_ptr()) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: reserved fields were zeroed; fstatfs initialized the result fields.
    let stat = unsafe { stat.assume_init() };
    Ok(matches!(stat.f_type, 0x9123683E | 0x58465342)) // Btrfs or XFS.
}

#[cfg(target_os = "linux")]
async fn reflink_patch(
    source_file: NativeSource,
    dest: &dyn Endpoint,
    dest_path: &Path,
    policy: NativeReflinkPatchPolicy,
) -> Result<NativeCopyAttempt> {
    let NativeReflinkPatchPolicy {
        source_path,
        metadata,
        staged_metadata,
        expected_destination,
        verify,
        checks,
        preservation,
        final_flags,
    } = policy;
    let ExpectedDestination::Unchanged(scanned_identity) = expected_destination else {
        return Ok(NativeCopyAttempt::Unsupported(Box::new(source_file)));
    };
    let Some((destination_basis, expected_destination_identity)) = (match dest
        .open_native_basis(dest_path, scanned_identity)
        .await
    {
        Ok(file) => file,
        Err(SyncError::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => {
            return Err(SyncError::DestinationChanged {
                path: dest_path.to_path_buf(),
            });
        }
        Err(error) => {
            tracing::debug!("could not open reflink basis, falling back to whole copy: {error}");
            return Ok(NativeCopyAttempt::Unsupported(Box::new(source_file)));
        }
    }) else {
        return Ok(NativeCopyAttempt::Unsupported(Box::new(source_file)));
    };
    let destination_path = dest_path.to_path_buf();

    // Reflink patching trades an extra destination read for fewer physical
    // writes. Keep it conservative until the benchmark suite tunes this.
    let native_source = source_file;
    let (source_file, destination_basis, ratio) = tokio::task::spawn_blocking(move || {
        let mut destination_basis = destination_basis;
        verify_open_destination_identity(
            &destination_basis,
            expected_destination_identity,
            &destination_path,
        )?;
        // Qualify the actual held basis, including submounts, not its former
        // lexical name (which may now designate an unrelated filesystem).
        let (source_file, ratio) = native_source.read(|source_file| {
            let ratio = if destination_basis.metadata()?.nlink() > 1
                || !native_file_supports_reflink(&destination_basis)?
            {
                Ok(None)
            } else {
                sy::transfer::ratio::estimate_change_ratio_files(
                    source_file,
                    &mut destination_basis,
                    TRANSFER_BUFFER_SIZE,
                    Some(16),
                    Some(0.25),
                )
                .map(Some)
            };
            // Sampling IO errors may choose whole copy. A failed strict SOURCE
            // window is different: propagate it instead of falling back.
            Ok(ratio)
        })?;
        Ok::<_, SyncError>((source_file, destination_basis, ratio))
    })
    .await
    .map_err(|error| SyncError::Io(std::io::Error::other(error.to_string())))??;
    let ratio = match ratio {
        Ok(Some(ratio)) if ratio.use_delta => ratio,
        Ok(_) => return Ok(NativeCopyAttempt::Unsupported(Box::new(source_file))),
        Err(error) => {
            tracing::debug!("reflink change sampling failed: {error}");
            return Ok(NativeCopyAttempt::Unsupported(Box::new(source_file)));
        }
    };
    tracing::debug!(
        changed = %ratio.change_ratio_percent(),
        "using reflink patch strategy"
    );

    let (source_file, expected_hash) = if verify {
        let native_source = source_file;
        tokio::task::spawn_blocking(move || {
            native_source
                .read(hash_native_open_file)
                .map(|(file, hash)| (file, Some(hash)))
        })
        .await
        .map_err(|error| SyncError::Io(std::io::Error::other(error.to_string())))??
    } else {
        (source_file, None)
    };

    let mut writer = dest.begin_write(dest_path, expected_destination).await?;
    let (source_file, destination_basis, bytes_written) = match writer
        .reflink_patch_from_native_files(source_file, destination_basis, metadata.size)
        .await
    {
        Ok(result) => result,
        Err(SyncError::Io(error)) if error.kind() == std::io::ErrorKind::UnexpectedEof => {
            let operation = SyncError::SourceChanged {
                path: source_path.to_path_buf(),
            };
            crate::endpoint::io::abort_staged_writer(writer, &operation).await?;
            return Err(operation);
        }
        Err(operation) => {
            crate::endpoint::io::abort_staged_writer(writer, &operation).await?;
            return Err(operation);
        }
    };
    let basis_path = dest_path.to_path_buf();
    let basis_validated = tokio::task::spawn_blocking(move || {
        verify_open_destination_identity(
            &destination_basis,
            expected_destination_identity,
            &basis_path,
        )
    })
    .await
    .map_err(|error| SyncError::Io(std::io::Error::other(error)))
    .and_then(|result| result);
    if let Err(operation) = basis_validated {
        crate::endpoint::io::abort_staged_writer(writer, &operation).await?;
        return Err(operation);
    }
    let Some(bytes_written) = bytes_written else {
        writer.abort().await?;
        return Ok(NativeCopyAttempt::Unsupported(Box::new(source_file)));
    };

    let prepared = crate::endpoint::io::prepare_staged_file(
        writer,
        &staged_metadata,
        &preservation,
        expected_hash,
        final_flags,
    )
    .await?
    .into_prepared()?;
    let expected_source = checks.expected_source_identity();
    let (prepared, closed) = finish_source_capture(
        prepared,
        checks,
        Some(source_file),
        expected_source,
        metadata.size,
        source_path,
    )
    .await?;

    Ok(NativeCopyAttempt::Prepared(NativeTransferResult {
        bytes_written,
        prepared,
        closed: closed.expect("native preparation closes its held input"),
        source_digest: expected_hash.map(|hash| *hash.as_bytes()),
    }))
}

#[cfg(unix)]
fn native_file_is_sparse(file: &std::fs::File) -> std::io::Result<bool> {
    use std::os::unix::fs::MetadataExt;
    let metadata = file.metadata()?;
    let allocated = metadata.blocks().saturating_mul(512);
    Ok(metadata.len() > 4096 && allocated < metadata.len().saturating_sub(4096))
}

#[cfg(not(unix))]
fn native_file_is_sparse(_file: &std::fs::File) -> std::io::Result<bool> {
    Ok(false)
}

async fn native_sparse_staged_copy(
    mut source_file: NativeSource,
    source_path: &Path,
    dest: &dyn Endpoint,
    dest_path: &Path,
    policy: NativeStagedCopyPolicy,
) -> Result<NativeCopyAttempt> {
    let expected_hash = if policy.verify {
        let native_source = source_file;
        let (source, hash) =
            tokio::task::spawn_blocking(move || native_source.read(hash_native_open_file))
                .await
                .map_err(|error| SyncError::Io(std::io::Error::other(error.to_string())))??;
        source_file = source;
        Some(hash)
    } else {
        None
    };

    let mut writer = dest
        .begin_write(dest_path, policy.expected_destination)
        .await?;
    let (source_file, bytes_written) = match writer.copy_sparse_from_native_file(source_file).await
    {
        Ok(copied) => copied,
        Err(SyncError::Io(error)) if error.kind() == std::io::ErrorKind::UnexpectedEof => {
            let operation = SyncError::SourceChanged {
                path: source_path.to_path_buf(),
            };
            crate::endpoint::io::abort_staged_writer(writer, &operation).await?;
            return Err(operation);
        }
        Err(operation) => {
            crate::endpoint::io::abort_staged_writer(writer, &operation).await?;
            return Err(operation);
        }
    };
    let Some(bytes_written) = bytes_written else {
        writer.abort().await?;
        return Ok(NativeCopyAttempt::Unsupported(Box::new(source_file)));
    };

    let source_size = match source_file.file().metadata() {
        Ok(metadata) => metadata.len(),
        Err(error) => {
            let operation = SyncError::Io(error);
            crate::endpoint::io::abort_staged_writer(writer, &operation).await?;
            return Err(operation);
        }
    };
    if source_size != policy.metadata.size {
        let operation = SyncError::SourceChanged {
            path: source_path.to_path_buf(),
        };
        crate::endpoint::io::abort_staged_writer(writer, &operation).await?;
        return Err(operation);
    }
    let prepared = crate::endpoint::io::prepare_staged_file(
        writer,
        &policy.staged_metadata,
        &policy.preservation,
        expected_hash,
        policy.final_flags,
    )
    .await?
    .into_prepared()?;
    let expected_source = policy.checks.expected_source_identity();
    let (prepared, closed) = finish_source_capture(
        prepared,
        policy.checks,
        Some(source_file),
        expected_source,
        policy.metadata.size,
        source_path.to_path_buf(),
    )
    .await?;

    Ok(NativeCopyAttempt::Prepared(NativeTransferResult {
        bytes_written,
        prepared,
        closed: closed.expect("native preparation closes its held input"),
        source_digest: expected_hash.map(|hash| *hash.as_bytes()),
    }))
}

async fn finish_source_capture(
    prepared: PreparedFile,
    checks: CaptureValidation,
    file: Option<NativeSource>,
    expected: Option<EntryIdentity>,
    size: u64,
    path: PathBuf,
) -> Result<(PreparedFile, Option<super::source_input::ClosedInput>)> {
    let captured = tokio::task::spawn_blocking(move || {
        let checks = match checks {
            CaptureValidation::Direct(_) => {
                return file
                    .ok_or_else(|| {
                        SyncError::Config("direct transfer lost its rooted input".into())
                    })?
                    .finish_direct()
                    .map(Some)
            }
            CaptureValidation::Replay(checks) => checks,
        };
        checks.verify_source(CheckPoint::Captured)?;
        if let Some(file) = &file {
            verify_open_source_identity(
                file.file(),
                expected,
                &checks.source_relative,
                checks.source_rooted.as_ref(),
            )?;
            verify_open_source_size(file.file(), size, &path)?;
        }
        file.map(NativeSource::finish).transpose()
    })
    .await
    .map_err(|error| SyncError::Io(std::io::Error::other(error)))
    .and_then(|result| result);
    match captured {
        Ok(closed) => Ok((prepared, closed)),
        Err(operation) => {
            prepared.abort_for(&operation).await?;
            Err(operation)
        }
    }
}

fn hash_native_open_file(mut file: &std::fs::File) -> std::io::Result<blake3::Hash> {
    use std::io::{Read, Seek, SeekFrom};

    file.seek(SeekFrom::Start(0))?;
    let mut buffer = vec![0_u8; TRANSFER_BUFFER_SIZE];
    let mut hasher = blake3::Hasher::new();

    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }

    file.seek(SeekFrom::End(0))?;
    Ok(hasher.finalize())
}

#[cfg(all(test, unix))]
#[path = "transfer_tests.rs"]
mod tests;
