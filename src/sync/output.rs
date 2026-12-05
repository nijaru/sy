//! Unified per-operation output for the sync engines.
//!
//! One reporter serves `--itemize`, `--json`, and `--perf` on local and remote
//! sync. The reporter owns quiet gating: `--quiet` prints no
//! per-operation lines, and JSON mode implies quiet for human surfaces so
//! stdout belongs to NDJSON events alone. Itemize lines go to stderr in the
//! rsync shape (`<f<`, `<f>`, `*deleting`).

use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::Serialize;

/// What one completed operation did to the destination namespace.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ItemizeOp {
    Create,
    Update,
    Delete,
}

/// Entry kind as the itemize type column reports it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ItemizeKind {
    File,
    Directory,
    Symlink,
}

impl ItemizeKind {
    fn marker(self) -> char {
        match self {
            ItemizeKind::File => 'f',
            ItemizeKind::Directory => 'd',
            ItemizeKind::Symlink => 'L',
        }
    }
}

/// rsync-shaped 11-character itemize field.
///
/// Position 1 is the transfer direction: `>` the destination is receiving
/// this entry, `*` a deletion (rendered as `*deleting` by `operation`).
/// Position 2 is the kind. The remaining attribute positions use `+` for
/// attributes a create establishes; updates print `.` where attribute
/// tracking is not yet wired (never a fake `+`).
fn itemize_field(op: ItemizeOp, kind: ItemizeKind) -> String {
    let (state, filler) = match op {
        ItemizeOp::Create => ('>', "+"),
        ItemizeOp::Update => ('>', "."),
        ItemizeOp::Delete => ('*', "+"),
    };
    let mut field = format!("{state}{}", kind.marker());
    field.push_str(&filler.repeat(9));
    field
}

/// Machine-readable sync events (NDJSON on stdout).
#[derive(Debug, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum SyncEvent {
    /// Emitted once when a run has established both roots. Deliberately no
    /// total-files field: local sync scans in bounded batches and never knows
    /// the tree size up front; `Summary` carries final counts.
    Start {
        #[serde(serialize_with = "super::json_path::serialize_path")]
        source: PathBuf,
        #[serde(serialize_with = "super::json_path::serialize_path")]
        destination: PathBuf,
    },
    /// Sampled activity, not a total or confirmation of a completed phase.
    Planning {
        phase: &'static str,
        entries_seen: u64,
        #[serde(serialize_with = "super::json_path::serialize_path")]
        path: PathBuf,
    },
    Create {
        #[serde(serialize_with = "super::json_path::serialize_path")]
        path: PathBuf,
        size: u64,
        bytes_transferred: u64,
    },
    Update {
        #[serde(serialize_with = "super::json_path::serialize_path")]
        path: PathBuf,
        size: u64,
        bytes_transferred: u64,
        delta_used: bool,
    },
    Respell {
        #[serde(serialize_with = "super::json_path::serialize_path")]
        old_path: PathBuf,
        #[serde(serialize_with = "super::json_path::serialize_path")]
        desired_path: PathBuf,
        dry_run: bool,
    },
    Skip {
        #[serde(serialize_with = "super::json_path::serialize_path")]
        path: PathBuf,
        reason: String,
    },
    Delete {
        #[serde(serialize_with = "super::json_path::serialize_path")]
        path: PathBuf,
    },
    Error {
        #[serde(serialize_with = "super::json_path::serialize_path")]
        path: PathBuf,
        error: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        terminal: Option<bool>,
    },
    /// Final event after all work, including deletion replay and directory
    /// finalization, has finished.
    Summary {
        files_created: usize,
        files_updated: usize,
        files_skipped: usize,
        files_deleted: usize,
        bytes_transferred: u64,
        duration_secs: f64,
        files_verified: usize,
        verification_failures: usize,
    },
    /// `--verify=only` result. Exact counts are independent of bounded examples.
    VerificationResult {
        files_matched: usize,
        #[serde(flatten)]
        counts: crate::sync::VerificationCounts,
        #[serde(serialize_with = "super::json_path::serialize_paths")]
        files_mismatched: Vec<PathBuf>,
        #[serde(serialize_with = "super::json_path::serialize_paths")]
        files_only_in_source: Vec<PathBuf>,
        #[serde(serialize_with = "super::json_path::serialize_paths")]
        files_only_in_dest: Vec<PathBuf>,
        errors: Vec<VerificationError>,
        duration_secs: f64,
        exit_code: i32,
    },
    /// `--perf` wall-clock breakdown. Engines report what they measured;
    /// phases an engine does not separate are zero, never guessed.
    Performance {
        total_duration_secs: f64,
        scan_duration_secs: f64,
        transfer_duration_secs: f64,
        bytes_transferred: u64,
        files_created: u64,
        files_updated: u64,
        files_deleted: u64,
        avg_transfer_speed: f64,
    },
}

#[derive(Debug, Serialize)]
pub struct VerificationError {
    #[serde(serialize_with = "super::json_path::serialize_path")]
    pub path: PathBuf,
    pub error: String,
    pub action: String,
}

impl SyncEvent {
    /// Emit this event as NDJSON on stdout.
    pub fn emit(&self) -> io::Result<()> {
        let json = serde_json::to_string(self).map_err(io::Error::other)?;
        match writeln!(io::stdout().lock(), "{json}") {
            Err(error) if error.kind() == io::ErrorKind::BrokenPipe => Ok(()),
            result => result,
        }
    }
}

#[derive(Default)]
struct OutputError(std::sync::Mutex<Option<io::Error>>);

impl OutputError {
    fn report(&self, event: SyncEvent) {
        self.write(|| event.emit());
    }

    fn write(&self, emit: impl FnOnce() -> io::Result<()>) {
        let mut first = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if first.is_none() {
            *first = emit()
                .err()
                .filter(|error| error.kind() != io::ErrorKind::BrokenPipe);
        }
    }

    fn take(&self) -> io::Result<()> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
            .map_or(Ok(()), Err)
    }
}

/// Wall-clock split a run reports under `--perf`. `transfer` is the mutation
/// phase: main work, deletion replay, and directory finalization.
#[derive(Debug, Clone, Copy, Default)]
pub struct SyncTimings {
    pub scan: Duration,
    pub transfer: Duration,
}

/// Final counters for `finish`. Primitive-typed so the reporter compiles
/// identically from both module-tree roots.
#[derive(Debug, Clone, Copy, Default)]
pub struct SummaryCounts {
    pub files_created: u64,
    pub files_updated: u64,
    pub files_skipped: usize,
    pub files_deleted: usize,
    pub bytes_transferred: u64,
    pub duration_secs: f64,
    pub files_verified: u64,
    pub verification_failures: usize,
}

/// Output surface shared by local, push, and pull execution.
///
/// Built from user flags by each run; all human per-operation output goes to
/// stderr so JSON owns stdout.
pub struct SyncReporter {
    itemize: bool,
    json: bool,
    quiet: bool,
    perf: bool,
    output_error: std::sync::Arc<OutputError>,
}

impl SyncReporter {
    pub fn new(itemize: bool, json: bool, quiet: bool, perf: bool) -> Self {
        // JSON owns stdout: suppress every human surface, including itemize.
        Self {
            itemize,
            json,
            quiet: quiet || json,
            perf,
            output_error: Default::default(),
        }
    }

    /// Whether NDJSON events are emitted.
    pub fn json_enabled(&self) -> bool {
        self.json
    }

    /// Whether the human perf block is printed at the end.
    pub fn perf_enabled(&self) -> bool {
        self.perf
    }

    pub fn planning_observer(
        &self,
    ) -> impl FnMut(crate::engine::reconcile::PlanningPhase, &Path) + Send + 'static {
        use crate::engine::reconcile::PlanningPhase;
        use std::time::{Duration, Instant};
        let json = self.json;
        let output_error = self.output_error.clone();
        let human = self.perf && !self.quiet;
        let mut samples = [(0_u64, None::<Instant>); 3];
        move |phase, path| {
            if !json && !human {
                return;
            }
            let (slot, phase) = match phase {
                PlanningPhase::SourceDiscovery => (0, "source_discovery"),
                PlanningPhase::DestinationDiscovery => (1, "destination_discovery"),
                PlanningPhase::Comparison => (2, "comparison"),
            };
            let (seen, last) = &mut samples[slot];
            *seen = seen.saturating_add(1);
            let now = Instant::now();
            if last.is_some_and(|last| now.duration_since(last) < Duration::from_secs(1)) {
                return;
            }
            *last = Some(now);
            if json {
                output_error.report(SyncEvent::Planning {
                    phase,
                    entries_seen: *seen,
                    path: path.to_path_buf(),
                });
            } else {
                eprintln!("{phase}: {seen} seen ({})", path.display());
            }
        }
    }

    pub fn operation(&self, op: ItemizeOp, kind: ItemizeKind, path: &Path) {
        if !self.itemize || self.quiet {
            return;
        }
        // rsync renders deletions as a bare `*deleting` field.
        if op == ItemizeOp::Delete {
            eprintln!("*deleting   {path}", path = path.display());
        } else {
            eprintln!("{} {}", itemize_field(op, kind), path.display());
        }
    }

    pub fn start(
        &self,
        source: &Path,
        destination: &Path,
        scope: &crate::engine::domain::SyncScope,
        diff: bool,
    ) {
        if self.json {
            self.output_error.report(SyncEvent::Start {
                source: source.to_path_buf(),
                destination: destination.to_path_buf(),
            });
        } else if !self.quiet && *scope == crate::engine::domain::SyncScope::Tree {
            if self.itemize {
                eprintln!("Itemized paths are relative to: {}", destination.display());
            }
            if diff {
                println!("Diff paths are relative to: {}", destination.display());
            }
        }
    }

    /// Report root metadata separately: `.` is display-only, never a work path.
    pub fn copied_root_preservation(&self, mode: bool, time: bool, preview: bool, diff: bool) {
        if self.quiet || (!self.itemize && !diff) {
            return;
        }
        let metadata = match (mode, time) {
            (true, true) => "permissions and modification time",
            (true, false) => "permissions",
            (false, true) => "modification time",
            (false, false) => return,
        };
        let action = if preview {
            "Would preserve"
        } else {
            "Preserved"
        };
        if self.itemize {
            eprintln!("{action} copied root {metadata}: .");
        }
        if diff {
            println!("{action} copied root {metadata}: .");
        }
    }

    pub fn created(&self, kind: ItemizeKind, path: &Path, size: u64, bytes: u64) {
        self.operation(ItemizeOp::Create, kind, path);
        if self.json {
            self.output_error.report(SyncEvent::Create {
                path: path.to_path_buf(),
                size,
                bytes_transferred: bytes,
            });
        }
    }

    pub fn updated(&self, kind: ItemizeKind, path: &Path, size: u64, bytes: u64, delta_used: bool) {
        self.operation(ItemizeOp::Update, kind, path);
        if self.json {
            self.output_error.report(SyncEvent::Update {
                path: path.to_path_buf(),
                size,
                bytes_transferred: bytes,
                delta_used,
            });
        }
    }

    fn itemize_respell(&self, old_path: &Path, desired_path: &Path) {
        eprintln!(
            "*respell    {} -> {}",
            old_path.display(),
            desired_path.display()
        );
    }

    pub fn preview_respell(&self, old_path: &Path, desired_path: &Path, diff: bool) {
        self.report_respelling(old_path, desired_path, true);
        if diff && !self.itemize && !self.quiet && !self.json {
            println!(
                "Would respell: {} -> {}",
                old_path.display(),
                desired_path.display()
            );
        }
    }

    pub fn respelled(&self, old_path: &Path, desired_path: &Path) {
        self.report_respelling(old_path, desired_path, false);
    }

    fn report_respelling(&self, old_path: &Path, desired_path: &Path, dry_run: bool) {
        if self.itemize && !self.quiet {
            self.itemize_respell(old_path, desired_path);
        }
        if self.json {
            self.output_error.report(SyncEvent::Respell {
                old_path: old_path.to_path_buf(),
                desired_path: desired_path.to_path_buf(),
                dry_run,
            });
        }
    }

    /// A planned skip: source unchanged, destination untouched. Itemize
    /// renders the rsync no-change field (`.`).
    pub fn skipped(&self, path: &Path, reason: &str) {
        if !self.itemize || self.quiet {
            return;
        }
        eprintln!(".f........... {path}", path = path.display());
        if self.json {
            self.output_error.report(SyncEvent::Skip {
                path: path.to_path_buf(),
                reason: reason.to_string(),
            });
        }
    }

    pub fn deleted(&self, kind: ItemizeKind, path: &Path) {
        self.operation(ItemizeOp::Delete, kind, path);
        if self.json {
            self.output_error.report(SyncEvent::Delete {
                path: path.to_path_buf(),
            });
        }
    }

    pub fn failed(&self, path: &Path, error: &str) {
        if self.json {
            self.output_error.report(SyncEvent::Error {
                path: path.to_path_buf(),
                error: error.to_string(),
                terminal: None,
            });
        }
    }

    /// Terminal output for a completed run: NDJSON summary, the `--perf`
    /// event, and the human perf block (stderr, quiet-gated).
    ///
    /// Takes a `SummaryCounts` of primitives so callers from either compile of
    /// the module tree share this reporter without a cross-crate type
    /// dependency.
    pub fn finish(&self, counts: &SummaryCounts, timings: SyncTimings) -> io::Result<()> {
        if self.json {
            self.output_error.report(SyncEvent::Summary {
                files_created: counts.files_created as usize,
                files_updated: counts.files_updated as usize,
                files_skipped: counts.files_skipped,
                files_deleted: counts.files_deleted,
                bytes_transferred: counts.bytes_transferred,
                duration_secs: counts.duration_secs,
                files_verified: counts.files_verified as usize,
                verification_failures: counts.verification_failures,
            });
        }
        if !self.perf {
            return self.output_error.take();
        }
        let total_secs = counts.duration_secs;
        let avg = if total_secs > 0.0 {
            counts.bytes_transferred as f64 / total_secs
        } else {
            0.0
        };
        if self.json {
            self.output_error.report(SyncEvent::Performance {
                total_duration_secs: total_secs,
                scan_duration_secs: timings.scan.as_secs_f64(),
                transfer_duration_secs: timings.transfer.as_secs_f64(),
                bytes_transferred: counts.bytes_transferred,
                files_created: counts.files_created,
                files_updated: counts.files_updated,
                files_deleted: counts.files_deleted as u64,
                avg_transfer_speed: avg,
            });
        } else if !self.quiet {
            eprintln!("{}", human_performance(total_secs, timings, avg));
        }
        self.output_error.take()
    }
}

fn human_performance(total_secs: f64, timings: SyncTimings, avg: f64) -> String {
    format!(
        "Performance: total {total_secs:.3}s, scan {:.3}s, transfer {:.3}s, avg {}/s",
        timings.scan.as_secs_f64(),
        timings.transfer.as_secs_f64(),
        crate::resource::format_bytes(avg as u64),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn completion_surfaces_the_first_non_broken_pipe_error() {
        let reporter = SyncReporter::new(false, false, true, false);
        reporter
            .output_error
            .write(|| Err(io::ErrorKind::BrokenPipe.into()));
        reporter
            .finish(&SummaryCounts::default(), SyncTimings::default())
            .unwrap();
        reporter
            .output_error
            .write(|| Err(io::Error::from_raw_os_error(libc::ENOSPC)));
        reporter
            .output_error
            .write(|| Err(io::ErrorKind::PermissionDenied.into()));
        let error = reporter
            .finish(&SummaryCounts::default(), SyncTimings::default())
            .unwrap_err();
        assert_eq!(error.raw_os_error(), Some(libc::ENOSPC));
    }

    #[test]
    fn itemize_field_matches_rsync_shape() {
        // Measured against live rsync (-ai): creates and updates are
        // receiving-direction `>` entries; kind char then nine `+` (create)
        // or `.` (update, attrs not yet tracked) positions.
        assert_eq!(
            itemize_field(ItemizeOp::Create, ItemizeKind::File),
            ">f+++++++++"
        );
        assert_eq!(
            itemize_field(ItemizeOp::Update, ItemizeKind::File),
            ">f........."
        );
        assert_eq!(
            itemize_field(ItemizeOp::Create, ItemizeKind::Directory),
            ">d+++++++++"
        );
        assert_eq!(
            itemize_field(ItemizeOp::Create, ItemizeKind::Symlink),
            ">L+++++++++"
        );
    }

    #[test]
    fn json_implies_quiet() {
        let reporter = SyncReporter::new(true, true, false, false);
        assert!(reporter.json_enabled());
        // itemize+json together: events only, no human lines.
        let plain = SyncReporter::new(true, false, false, false);
        assert!(!plain.quiet_impl_for_test());
        let json = SyncReporter::new(true, true, false, false);
        assert!(json.quiet_impl_for_test());
    }

    impl SyncReporter {
        fn quiet_impl_for_test(&self) -> bool {
            self.quiet
        }
    }

    #[test]
    fn quiet_suppresses_itemize() {
        let reporter = SyncReporter::new(true, false, true, false);
        assert!(reporter.quiet_impl_for_test());
    }

    #[test]
    fn start_event_has_no_total_files() {
        let event = SyncEvent::Start {
            source: PathBuf::from("/src"),
            destination: PathBuf::from("/dst"),
        };
        let json = serde_json::to_string(&event).unwrap();
        assert!(json.contains(r#""type":"start""#));
        assert!(!json.contains("total_files"));
    }

    #[test]
    fn create_and_delete_events_serialize() {
        let create = SyncEvent::Create {
            path: PathBuf::from("f.txt"),
            size: 10,
            bytes_transferred: 10,
        };
        let json = serde_json::to_string(&create).unwrap();
        assert!(json.contains(r#""type":"create""#));
        assert!(json.contains(r#""bytes_transferred":10"#));

        let delete = SyncEvent::Delete {
            path: PathBuf::from("f.txt"),
        };
        assert!(serde_json::to_string(&delete)
            .unwrap()
            .contains(r#""type":"delete""#));
    }

    #[test]
    fn update_event_serializes_delta_flag() {
        let event = SyncEvent::Update {
            path: PathBuf::from("f.txt"),
            size: 20,
            bytes_transferred: 5,
            delta_used: true,
        };
        let json = serde_json::to_string(&event).unwrap();
        assert!(json.contains(r#""delta_used":true"#));
    }

    #[test]
    fn summary_event_serializes() {
        let event = SyncEvent::Summary {
            files_created: 3,
            files_updated: 2,
            files_skipped: 4,
            files_deleted: 1,
            bytes_transferred: 100,
            duration_secs: 1.5,
            files_verified: 5,
            verification_failures: 0,
        };
        let json = serde_json::to_string(&event).unwrap();
        assert!(json.contains(r#""type":"summary""#));
        assert!(json.contains(r#""files_deleted":1"#));
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn json_paths_round_trip_native_names_in_operations_and_verification() {
        #[cfg(unix)]
        let (path, encoded) = {
            use std::os::unix::ffi::OsStringExt;
            (
                PathBuf::from(std::ffi::OsString::from_vec(vec![b'f', 0xff])),
                serde_json::json!({"encoding": "unix_bytes", "bytes": [102, 255]}),
            )
        };
        #[cfg(windows)]
        let (path, encoded) = {
            use std::os::windows::ffi::OsStringExt;
            (
                PathBuf::from(std::ffi::OsString::from_wide(&[102, 0xdc00])),
                serde_json::json!({"encoding": "windows_utf16", "units": [102, 0xdc00]}),
            )
        };
        for event in [
            SyncEvent::Create {
                path: path.clone(),
                size: 1,
                bytes_transferred: 1,
            },
            SyncEvent::Update {
                path: path.clone(),
                size: 1,
                bytes_transferred: 1,
                delta_used: false,
            },
            SyncEvent::Skip {
                path: path.clone(),
                reason: "unchanged".into(),
            },
            SyncEvent::Delete { path: path.clone() },
            SyncEvent::Error {
                path: path.clone(),
                error: "denied".into(),
                terminal: None,
            },
        ] {
            let value = serde_json::to_value(event).unwrap();
            assert_eq!(value["path"], encoded);
        }
        let value = serde_json::to_value(SyncEvent::Start {
            source: path.clone(),
            destination: "Unicode-日".into(),
        })
        .unwrap();
        assert_eq!(value["source"], encoded);
        assert_eq!(value["destination"], "Unicode-日");
        let value = serde_json::to_value(SyncEvent::Respell {
            old_path: path.clone(),
            desired_path: "Unicode-日".into(),
            dry_run: true,
        })
        .unwrap();
        assert_eq!(value["type"], "respell");
        assert_eq!(value["old_path"], encoded);
        assert_eq!(value["desired_path"], "Unicode-日");
        assert_eq!(value["dry_run"], true);
        let value = serde_json::to_value(SyncEvent::VerificationResult {
            files_matched: 0,
            counts: crate::sync::VerificationCounts {
                files_mismatched: 1,
                files_only_in_source: 1,
                files_only_in_dest: 1,
                errors: 1,
            },
            files_mismatched: vec![path.clone()],
            files_only_in_source: vec![path.clone()],
            files_only_in_dest: vec![path.clone()],
            errors: vec![VerificationError {
                path,
                error: "denied".into(),
                action: "verify".into(),
            }],
            duration_secs: 0.0,
            exit_code: 2,
        })
        .unwrap();
        for field in [
            "files_mismatched",
            "files_only_in_source",
            "files_only_in_dest",
        ] {
            assert_eq!(value[field][0], encoded);
        }
        assert_eq!(value["errors"][0]["path"], encoded);
        assert_eq!(value["errors_count"], 1);
    }

    #[test]
    fn human_performance_formats_speed_with_units() {
        let timings = SyncTimings {
            scan: Duration::from_millis(40),
            transfer: Duration::from_millis(546),
        };
        assert_eq!(
            human_performance(0.586, timings, 43_674_966.971_872_51),
            "Performance: total 0.586s, scan 0.040s, transfer 0.546s, avg 41.65 MB/s"
        );
        for (speed, expected) in [(0.0, "0 B/s"), (512.5, "512 B/s"), (1536.0, "1.50 KB/s")] {
            assert!(human_performance(1.0, timings, speed).ends_with(expected));
        }
    }

    #[test]
    fn performance_event_serializes() {
        let event = SyncEvent::Performance {
            total_duration_secs: 2.0,
            scan_duration_secs: 0.5,
            transfer_duration_secs: 1.5,
            bytes_transferred: 1_000,
            files_created: 1,
            files_updated: 1,
            files_deleted: 0,
            avg_transfer_speed: 43_674_966.971_872_51,
        };
        let json = serde_json::to_string(&event).unwrap();
        assert!(json.contains(r#""type":"performance""#));
        assert!(json.contains(r#""scan_duration_secs":0.5"#));
        let value: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(value["avg_transfer_speed"], 43_674_966.971_872_51);
    }
}
