//! Closed SOURCE symlink input. Link text is opaque data, never a path to open.
use crate::engine::domain::{Entry, EntryKind, Timestamp};
use crate::error::{Result, SyncError};
use crate::rooted_fs::RootedFs;
use std::path::PathBuf;

pub(crate) struct CapturedLink {
    pub target: PathBuf,
    pub modified: Timestamp,
}

impl CapturedLink {
    pub(crate) async fn open_candidate(rooted: RootedFs, candidate: Entry) -> Result<Self> {
        let capture = rooted
            .admit_source_capture()
            .await
            .map_err(super::local::map_source_rooted_fs_error)?;
        tokio::task::spawn_blocking(move || {
            let _capture = capture;
            let expected = candidate
                .identity
                .filter(|_| candidate.kind == EntryKind::Symlink)
                .ok_or_else(|| {
                    SyncError::Config(
                        "SOURCE link capture requires a bound symlink candidate".into(),
                    )
                })?;
            // This existing no-follow operation retains the qualified terminal
            // parent across stat/readlink/stat and validates name/ancestry before
            // returning. Its target and timestamp belong to that actual window.
            let captured = rooted
                .source_entry_metadata_blocking(&candidate.path, Default::default())
                .map_err(super::local::map_source_rooted_fs_error)?;
            if captured.kind != EntryKind::Symlink || captured.identity != Some(expected) {
                return Err(SyncError::SourceChanged {
                    path: candidate.path.as_path().into(),
                });
            }
            let target = captured
                .symlink_target
                .ok_or_else(|| SyncError::Config("captured symlink has no target".into()))?;
            Ok(Self {
                target,
                modified: captured.modified,
            })
        })
        .await
        .map_err(|error| SyncError::Config(format!("SOURCE link worker failed: {error}")))?
    }
}
