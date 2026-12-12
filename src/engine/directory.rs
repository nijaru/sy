//! Directory setup and postorder finalization share one SOURCE/DEST policy.
//! Neither operation is a subtree transaction or permission rollback.
use crate::endpoint::destination::{Destination, DestinationError, MetadataUpdate};
use crate::endpoint::publication::PublicationAdmission;
use crate::endpoint::source::{Source, SourceError};
use crate::endpoint::source_capture::CaptureRequest;
use crate::endpoint::transfer::ModeIntent;
use crate::engine::domain::{Entry, EntryIdentity, RelativePath, Timestamp};
use crate::engine::finalize_journal::{DirectoryTarget, FinalizeMetadata, TimeIntent};
use crate::error::SyncError;
use std::sync::Arc;

#[cfg(all(test, unix))]
mod tests;

#[derive(Debug, thiserror::Error)]
pub enum DirectoryError {
    #[error(transparent)]
    Source(#[from] SourceError),
    #[error(transparent)]
    Destination(#[from] DestinationError),
    #[error(transparent)]
    Admission(#[from] crate::rooted_fs::RootedFsError),
    #[error(transparent)]
    Policy(#[from] SyncError),
    #[error("directory operation requires a bound directory candidate or prepared destination")]
    InvalidShape,
    #[error("connected-to-connected directory work is unsupported")]
    ConnectedToConnected,
    #[error("directory page stopped at '{path}' after {completed} confirmed operations: {source}")]
    PageStopped {
        path: RelativePath,
        completed: usize,
        #[source]
        source: Box<DirectoryError>,
    },
}
type Result<T> = std::result::Result<T, DirectoryError>;

pub(crate) struct DirectoryOptions {
    pub admission: Arc<PublicationAdmission>,
    pub capture: CaptureRequest,
}

#[must_use = "prepared directory creation must be published or discarded"]
pub(crate) struct PreparedDirectory<'a> {
    destination: Destination<'a>,
    path: RelativePath,
    private: bool,
    admission: Arc<PublicationAdmission>,
}

#[must_use = "captured directory metadata must be published or discarded"]
pub(crate) struct PreparedDirectoryMetadata<'a> {
    destination: Destination<'a>,
    path: RelativePath,
    expected: EntryIdentity,
    update: MetadataUpdate,
    admission: Arc<PublicationAdmission>,
}

fn placement(source: &Source<'_>, destination: &Destination<'_>) -> Result<()> {
    if matches!(source, Source::Connected(_)) && destination.connected() {
        return Err(DirectoryError::ConnectedToConnected);
    }
    Ok(())
}

pub(crate) async fn prepare_create<'a>(
    source: Source<'_>,
    destination: Destination<'a>,
    candidate: &Entry,
    path: &RelativePath,
    private: bool,
    options: DirectoryOptions,
) -> Result<PreparedDirectory<'a>> {
    if !candidate.is_directory() || candidate.identity.is_none() {
        return Err(DirectoryError::InvalidShape);
    }
    placement(&source, &destination)?;
    let work = options
        .admission
        .admit()
        .map_err(|_| crate::rooted_fs::RootedFsError::CommitCancelled)?;
    // Refuse unsupported final preservation before exposing a new directory,
    // but acquire its actual requested metadata only at finalization.
    source.validate_metadata(options.capture)?;
    destination.validate_metadata(options.capture)?;
    destination.validate_mutation()?;
    let capture = source
        .capture_metadata(candidate, CaptureRequest::default())
        .await?;
    if !capture.metadata.is_dir {
        return Err(DirectoryError::InvalidShape);
    }
    drop(capture);
    drop(work);
    Ok(PreparedDirectory {
        destination,
        path: path.clone(),
        private,
        admission: options.admission,
    })
}

pub(crate) async fn prepare_finalize<'a>(
    source: Source<'_>,
    destination: Destination<'a>,
    metadata: FinalizeMetadata,
    options: DirectoryOptions,
) -> Result<PreparedDirectoryMetadata<'a>> {
    let expected = finalize_target(&metadata)?;
    placement(&source, &destination)?;
    let work = options
        .admission
        .admit()
        .map_err(|_| crate::rooted_fs::RootedFsError::CommitCancelled)?;
    let request = if metadata.preserve_source {
        options.capture
    } else {
        CaptureRequest::default()
    };
    source.validate_metadata(request)?;
    destination.validate_metadata(request)?;
    let captured = if metadata.preserve_source {
        let mut candidate = Entry::directory(metadata.source_path.clone(), Timestamp::UNIX_EPOCH);
        candidate.identity = Some(metadata.source_identity);
        let captured = source.capture_metadata(&candidate, request).await?;
        if !captured.metadata.is_dir {
            return Err(DirectoryError::InvalidShape);
        }
        Some(captured)
    } else {
        None
    };
    let update = finalize_update(&metadata, captured)?;
    drop(work);
    Ok(PreparedDirectoryMetadata {
        destination,
        path: metadata.path,
        expected,
        update,
        admission: options.admission,
    })
}

fn finalize_target(metadata: &FinalizeMetadata) -> Result<EntryIdentity> {
    let DirectoryTarget::Observed(expected) = metadata.target else {
        return Err(DirectoryError::InvalidShape);
    };
    if (!metadata.preserve_source
        && (metadata.unix_mode == Some(ModeIntent::Source)
            || metadata.modified == Some(TimeIntent::Source)))
        || matches!(metadata.unix_mode, Some(ModeIntent::Exact(value)) if value & !0o7777 != 0)
        || matches!(metadata.modified, Some(TimeIntent::Exact(value)) if value.to_system_time().is_none())
    {
        return Err(DirectoryError::InvalidShape);
    }
    Ok(expected)
}

fn finalize_update(
    metadata: &FinalizeMetadata,
    captured: Option<crate::endpoint::source_metadata::CapturedMetadata>,
) -> Result<MetadataUpdate> {
    let unix_mode = match metadata.unix_mode {
        None => None,
        Some(ModeIntent::Exact(value)) if value & !0o7777 == 0 => Some(value),
        Some(ModeIntent::Exact(_)) => return Err(DirectoryError::InvalidShape),
        Some(ModeIntent::Source) => {
            let Some(captured) = &captured else {
                return Err(DirectoryError::InvalidShape);
            };
            #[cfg(unix)]
            {
                Some(captured.metadata.mode & 0o7777)
            }
            #[cfg(not(unix))]
            {
                let _ = captured;
                return Err(DirectoryError::InvalidShape);
            }
        }
    };
    let modified = match metadata.modified {
        None => None,
        Some(TimeIntent::Exact(value)) => Some(value),
        Some(TimeIntent::Source) => {
            let Some(captured) = &captured else {
                return Err(DirectoryError::InvalidShape);
            };
            Some(
                Timestamp::from_system_time(captured.metadata.modified).ok_or_else(|| {
                    SyncError::Config("SOURCE directory timestamp is out of range".into())
                })?,
            )
        }
    };
    let (preservation, flags) = captured
        .map(|captured| (captured.preservation, captured.flags))
        .unwrap_or_default();
    Ok(MetadataUpdate {
        unix_mode,
        modified,
        preservation,
        flags,
    })
}

// The coordinator owns this queue for a directory-only phase. Endpoint
// placement and the executor's existing resource permits still govern each
// job. Native jobs reuse OS workers without a spawn_blocking hop per entry.
#[cfg(unix)]
mod local_workers {
    use super::*;
    use crate::rooted_fs::{dir_pins::DirPinCache, RootedFsError};
    use std::sync::{mpsc, Mutex};

    type Job = Box<dyn FnOnce(&DirPinCache) + Send>;
    struct Pool {
        jobs: mpsc::SyncSender<Job>,
        threads: Vec<std::thread::JoinHandle<()>>,
    }

    pub(super) struct Phase {
        workers: usize,
        slots: Arc<tokio::sync::Semaphore>,
        pool: Mutex<Option<Pool>>,
    }

    tokio::task_local! {
        pub(super) static PHASE: Arc<Phase>;
    }

    impl Phase {
        pub(super) fn new(window: usize) -> Self {
            let workers = window.clamp(1, 4);
            Self {
                workers,
                slots: Arc::new(tokio::sync::Semaphore::new(workers * 4)),
                pool: Mutex::new(None),
            }
        }

        fn start(&self) -> Pool {
            let (jobs, receive) = mpsc::sync_channel::<Job>(self.workers * 4);
            let receive = Arc::new(Mutex::new(receive));
            let pins = Arc::new(DirPinCache::new());
            let mut threads = Vec::new();
            for _ in 0..self.workers {
                let receive = Arc::clone(&receive);
                let pins = Arc::clone(&pins);
                let thread = std::thread::Builder::new()
                    .name("sy-local-directory".into())
                    .spawn(move || loop {
                        let job = receive
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .recv();
                        let Ok(job) = job else { break };
                        job(&pins);
                    });
                let Ok(thread) = thread else { break };
                threads.push(thread);
            }
            Pool { jobs, threads }
        }

        fn queue(&self, job: Job) -> std::result::Result<(), RootedFsError> {
            self.pool
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .get_or_insert_with(|| self.start())
                .jobs
                .try_send(job)
                .map_err(|error| RootedFsError::Worker(format!("local directory queue: {error}")))
        }

        pub(super) async fn finish(&self) -> std::result::Result<(), RootedFsError> {
            let pool = self
                .pool
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .take();
            if let Some(Pool { jobs, threads }) = pool {
                drop(jobs);
                tokio::task::spawn_blocking(move || {
                    let mut panicked = false;
                    for thread in threads {
                        panicked |= thread.join().is_err();
                    }
                    if panicked {
                        return Err(RootedFsError::Worker(
                            "local directory worker panicked".into(),
                        ));
                    }
                    Ok(())
                })
                .await
                .map_err(|error| RootedFsError::Worker(error.to_string()))??;
            }
            Ok(())
        }
    }

    #[test]
    fn directory_queue_is_bounded_by_the_worker_count() {
        let phase = Phase::new(100_000_000);
        assert_eq!(phase.workers, 4);
        let slots = &phase.slots;
        let permits: Vec<_> = (0..16).map(|_| slots.try_acquire().unwrap()).collect();
        assert!(slots.try_acquire().is_err());
        drop(permits);
        assert_eq!(slots.available_permits(), 16);
    }

    pub(super) async fn run<T: Send + 'static>(
        job: impl FnOnce(Option<&DirPinCache>) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        use crate::resource::ProcessProfile;
        if ProcessProfile::current() == ProcessProfile::Normal {
            if let Ok(phase) = PHASE.try_with(Arc::clone) {
                let slot = Arc::clone(&phase.slots)
                    .acquire_owned()
                    .await
                    .expect("directory queue is open");
                let (reply, receive) = tokio::sync::oneshot::channel();
                phase.queue(Box::new(move |pins| {
                    drop(slot);
                    let result = job(Some(pins));
                    if result.is_err() {
                        pins.invalidate();
                    }
                    let _ = reply.send(result);
                }))?;
                return receive
                    .await
                    .map_err(|error| RootedFsError::Worker(error.to_string()))?;
            }
        }
        tokio::task::spawn_blocking(move || job(None))
            .await
            .map_err(|error| RootedFsError::Worker(error.to_string()))?
    }
}

pub(super) struct DirectoryPhase {
    #[cfg(unix)]
    workers: Arc<local_workers::Phase>,
}

impl DirectoryPhase {
    pub(super) fn new(window: usize) -> Self {
        #[cfg(not(unix))]
        let _ = window;
        Self {
            #[cfg(unix)]
            workers: Arc::new(local_workers::Phase::new(window)),
        }
    }

    pub(super) fn scope<T, F: std::future::Future<Output = T>>(
        &self,
        future: F,
    ) -> impl std::future::Future<Output = T> + use<T, F> {
        #[cfg(unix)]
        return local_workers::PHASE.scope(Arc::clone(&self.workers), future);
        #[cfg(not(unix))]
        future
    }

    pub(super) async fn finish(&self) -> std::result::Result<(), crate::rooted_fs::RootedFsError> {
        #[cfg(unix)]
        self.workers.finish().await?;
        Ok(())
    }
}

#[cfg(unix)]
fn capture_local_directory(
    source: &crate::rooted_fs::RootedFs,
    path: &RelativePath,
    expected: EntryIdentity,
    request: CaptureRequest,
    pins: Option<&crate::rooted_fs::dir_pins::DirPinCache>,
) -> Result<crate::endpoint::source_metadata::CapturedMetadata> {
    let (metadata, preservation, directory_acl) = source
        .capture_source_directory_pinned_blocking(
            path,
            expected,
            crate::rooted_fs::DirectoryPreservationRequest {
                xattrs: request.preservation.xattrs,
                acl: request.preservation.acl,
                bsd_flags: request.flags,
                acl_access: false,
            },
            pins,
        )
        .map_err(crate::endpoint::local::map_source_rooted_fs_error)?;
    Ok(crate::endpoint::source_metadata::CapturedMetadata {
        metadata,
        preservation: crate::endpoint::io::Preservation {
            xattrs: preservation.xattrs,
            acl: preservation.acl,
        },
        flags: preservation.bsd_flags,
        directory_acl,
    })
}

#[cfg(unix)]
mod page;
#[cfg(unix)]
pub(crate) use page::{create_page, finalize_page};

#[cfg(unix)]
fn create_native(
    destination: &crate::rooted_fs::RootedFs,
    path: &RelativePath,
    private: bool,
    pins: Option<&crate::rooted_fs::dir_pins::DirPinCache>,
) -> Result<EntryIdentity> {
    destination.verify_root_path_blocking()?;
    let identity = destination.create_directory_pinned_blocking(path, private, pins)?;
    crate::endpoint::local::verify_committed_root(
        destination,
        &destination.root_path().join(path.as_path()),
    )?;
    Ok(identity)
}

#[cfg(unix)]
fn finalize_native(
    destination: &crate::rooted_fs::RootedFs,
    metadata: &FinalizeMetadata,
    expected: EntryIdentity,
    captured: Option<crate::endpoint::source_metadata::CapturedMetadata>,
    pins: Option<&crate::rooted_fs::dir_pins::DirPinCache>,
) -> Result<()> {
    let update = finalize_update(metadata, captured)?;
    destination.verify_root_path_blocking()?;
    destination.finalize_directory_pinned_blocking(
        &metadata.path,
        expected,
        update.unix_mode,
        update.modified,
        &crate::rooted_fs::DirectoryPreservation {
            xattrs: update.preservation.xattrs,
            acl: update.preservation.acl,
            bsd_flags: update.flags,
        },
        pins,
    )?;
    crate::endpoint::local::verify_committed_root(
        destination,
        &destination.root_path().join(metadata.path.as_path()),
    )?;
    Ok(())
}

/// Local directory operations share a native worker for closed SOURCE capture
/// and destination publication. Connected roles retain the same phase helpers.
pub(crate) async fn create(
    source: Source<'_>,
    destination: Destination<'_>,
    candidate: &Entry,
    path: &RelativePath,
    private: bool,
    options: DirectoryOptions,
) -> Result<EntryIdentity> {
    #[cfg(unix)]
    if let (Source::Native(source), Destination::Native(destination)) = (&source, &destination) {
        let expected = candidate
            .identity
            .filter(|_| candidate.is_directory())
            .ok_or(DirectoryError::InvalidShape)?;
        // Validate requested final preservation before exposing working mode.
        Source::Native(source).validate_metadata(options.capture)?;
        Destination::Native(destination).validate_metadata(options.capture)?;
        let source = source.rooted();
        let destination = destination.rooted_fs(false).await?.as_ref().clone();
        let source_path = candidate.path.clone();
        let path = path.clone();
        return local_workers::run(move |pins| {
            let _work = options
                .admission
                .admit()
                .map_err(|_| crate::rooted_fs::RootedFsError::CommitCancelled)?;
            capture_local_directory(
                &source,
                &source_path,
                expected,
                CaptureRequest::default(),
                pins,
            )?;
            create_native(&destination, &path, private, pins)
        })
        .await;
    }
    prepare_create(source, destination, candidate, path, private, options)
        .await?
        .publish()
        .await
}

pub(crate) async fn prepare_existing(
    source: Source<'_>,
    destination: Destination<'_>,
    candidate: &Entry,
    path: &RelativePath,
    expected: EntryIdentity,
    allow_narrow: bool,
    admission: &PublicationAdmission,
) -> Result<EntryIdentity> {
    if !candidate.is_directory() || candidate.identity.is_none() {
        return Err(DirectoryError::InvalidShape);
    }
    placement(&source, &destination)?;
    let _work = admission
        .admit()
        .map_err(|_| crate::rooted_fs::RootedFsError::CommitCancelled)?;
    let capture = source.capture_directory_access(candidate).await?;
    if !capture.metadata.is_dir {
        return Err(DirectoryError::InvalidShape);
    }
    #[cfg(unix)]
    {
        let access = crate::rooted_fs::DirectoryAccess {
            source_mode: capture.metadata.mode & 0o7777,
            allow_narrow,
            source_acl: capture.directory_acl,
        };
        Ok(destination
            .prepare_existing_directory(path, expected, access)
            .await?)
    }
    #[cfg(not(unix))]
    {
        let _ = (path, expected, allow_narrow);
        Err(crate::rooted_fs::RootedFsError::UnsupportedPlatform.into())
    }
}

pub(crate) async fn finalize(
    source: Source<'_>,
    destination: Destination<'_>,
    metadata: FinalizeMetadata,
    options: DirectoryOptions,
) -> Result<()> {
    #[cfg(unix)]
    if let (Source::Native(source), Destination::Native(destination)) = (&source, &destination) {
        let expected = finalize_target(&metadata)?;
        let request = if metadata.preserve_source {
            options.capture
        } else {
            CaptureRequest::default()
        };
        Source::Native(source).validate_metadata(request)?;
        Destination::Native(destination).validate_metadata(request)?;
        let source = source.rooted();
        let destination = destination.rooted_fs(false).await?.as_ref().clone();
        return local_workers::run(move |pins| {
            let _work = options
                .admission
                .admit()
                .map_err(|_| crate::rooted_fs::RootedFsError::CommitCancelled)?;
            let captured = if metadata.preserve_source {
                Some(capture_local_directory(
                    &source,
                    &metadata.source_path,
                    metadata.source_identity,
                    request,
                    pins,
                )?)
            } else {
                None
            };
            finalize_native(&destination, &metadata, expected, captured, pins)
        })
        .await;
    }
    prepare_finalize(source, destination, metadata, options)
        .await?
        .publish()
        .await
}

impl PreparedDirectory<'_> {
    pub(crate) async fn publish(self) -> Result<EntryIdentity> {
        let _work = self
            .admission
            .admit()
            .map_err(|_| crate::rooted_fs::RootedFsError::CommitCancelled)?;
        Ok(self
            .destination
            .create_directory(&self.path, self.private)
            .await?)
    }
}
impl PreparedDirectoryMetadata<'_> {
    pub(crate) fn into_timestamp(self) -> Result<(EntryIdentity, Timestamp)> {
        if self.update.unix_mode.is_some()
            || !self.update.preservation.is_empty()
            || self.update.flags.is_some()
        {
            return Err(DirectoryError::InvalidShape);
        }
        Ok((
            self.expected,
            self.update.modified.ok_or(DirectoryError::InvalidShape)?,
        ))
    }

    pub(crate) async fn publish(self) -> Result<()> {
        let _work = self
            .admission
            .admit()
            .map_err(|_| crate::rooted_fs::RootedFsError::CommitCancelled)?;
        Ok(self
            .destination
            .finalize_directory(&self.path, self.expected, self.update)
            .await?)
    }
}
