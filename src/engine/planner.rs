use super::domain::{ContentComparison, Entry, EntryKind, SkipReason, SyncOp};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ComparisonMode {
    /// Size and modification timestamp, matching the fast default sync model.
    #[default]
    Quick,
    /// Size only.
    SizeOnly,
    /// BLAKE3/content comparison when sizes match.
    Checksum,
    /// Treat every existing non-directory entry as changed.
    Always,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ComparisonPolicy {
    pub mode: ComparisonMode,
    pub modify_window: u64,
    pub destination_mtime: DestinationMtime,
    pub ignore_existing: bool,
    pub existing_only: bool,
    pub update_only: bool,
    pub preserve_permissions: bool,
    pub preserve_times: bool,
}

/// The native representation used for comparison, in whole seconds or
/// subsecond increments. Custody and readback continue to use exact timestamps.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct DestinationMtime {
    pub seconds: u64,
    pub nanoseconds: u32,
}

impl DestinationMtime {
    fn project(self, time: super::domain::Timestamp) -> i128 {
        let whole = i128::from(time.seconds());
        if self.seconds > 0 {
            let step = i128::from(self.seconds);
            whole.div_euclid(step) * step * NANOS_PER_SECOND
        } else {
            let step = i128::from(self.nanoseconds.max(1));
            whole * NANOS_PER_SECOND + i128::from(time.nanoseconds()) / step * step
        }
    }
}

const NANOS_PER_SECOND: i128 = 1_000_000_000;

/// Preservation policy attached to a completed semantic plan.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ExecutionPolicy {
    pub preserve_permissions: bool,
    pub preserve_times: bool,
}

/// Policy for the independent, pathless operand-root operation.
#[derive(Debug, Clone, Copy)]
pub struct CopiedRootPolicy {
    pub(crate) allow_create: bool,
    pub(crate) allow_update: bool,
    pub(crate) preservation: ExecutionPolicy,
}

impl CopiedRootPolicy {
    pub(crate) fn prepares(self, present: bool) -> bool {
        present || self.allow_create
    }

    pub(crate) fn preserves(self, present: bool) -> bool {
        self.prepares(present) && (!present || self.allow_update)
    }

    pub(crate) fn final_preservation(self, present: bool) -> ExecutionPolicy {
        if self.preserves(present) {
            self.preservation
        } else {
            ExecutionPolicy::default()
        }
    }
}

/// Runtime receipt for the independent, pathless operand-root operation.
#[derive(Debug, Clone, Copy)]
pub struct CopiedRootPlan {
    pub(crate) mode: Option<u32>,
    pub(crate) preserve_time: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlanDecision {
    Ready(SyncOp),
    NeedContentComparison { source: Entry, destination: Entry },
}

/// Plans one source-backed path without choosing a byte-transfer strategy.
///
/// `NeedContentComparison` is deliberately explicit: the engine controller can
/// request local hashes or remote signatures/hashes only for entries that
/// actually require them, keeping reconciliation itself free of endpoint I/O.
pub fn plan_entry(
    source: Entry,
    destination: Option<Entry>,
    destination_path: super::domain::RelativePath,
    policy: ComparisonPolicy,
) -> PlanDecision {
    let Some(destination) = destination else {
        return PlanDecision::Ready(if policy.existing_only {
            SyncOp::Skip {
                source,
                reason: SkipReason::MissingDestination,
            }
        } else {
            SyncOp::Create {
                source,
                destination_path,
            }
        });
    };

    if policy.ignore_existing {
        return PlanDecision::Ready(SyncOp::Skip {
            source,
            reason: SkipReason::ExistingOnly,
        });
    }

    if policy.update_only
        && source.is_file()
        && destination.is_file()
        && destination.modified > source.modified
    {
        return PlanDecision::Ready(SyncOp::Skip {
            source,
            reason: SkipReason::DestinationNewer,
        });
    }

    if source.kind != destination.kind {
        return PlanDecision::Ready(SyncOp::Replace {
            source,
            destination,
        });
    }

    match source.kind {
        EntryKind::Directory => PlanDecision::Ready(metadata_or_skip(
            source,
            destination,
            policy,
            ContentComparison::Unverified,
        )),
        EntryKind::Symlink => {
            if source.symlink_target != destination.symlink_target {
                PlanDecision::Ready(SyncOp::Update {
                    source,
                    destination,
                })
            } else {
                PlanDecision::Ready(metadata_or_skip(
                    source,
                    destination,
                    policy,
                    ContentComparison::Unverified,
                ))
            }
        }
        EntryKind::File => plan_file(source, destination, policy),
    }
}

pub fn finish_content_comparison(
    source: Entry,
    destination: Entry,
    contents_equal: bool,
    policy: ComparisonPolicy,
) -> SyncOp {
    debug_assert_eq!(source.kind, EntryKind::File);
    debug_assert_eq!(destination.kind, EntryKind::File);

    if contents_equal {
        metadata_or_skip(source, destination, policy, ContentComparison::Blake3)
    } else {
        SyncOp::Update {
            source,
            destination,
        }
    }
}

fn plan_file(source: Entry, destination: Entry, policy: ComparisonPolicy) -> PlanDecision {
    match policy.mode {
        ComparisonMode::Always => PlanDecision::Ready(SyncOp::Update {
            source,
            destination,
        }),
        ComparisonMode::SizeOnly => {
            if source.size == destination.size {
                PlanDecision::Ready(metadata_or_skip(
                    source,
                    destination,
                    policy,
                    ContentComparison::Unverified,
                ))
            } else {
                PlanDecision::Ready(SyncOp::Update {
                    source,
                    destination,
                })
            }
        }
        ComparisonMode::Quick => {
            if source.size == destination.size
                && quick_mtime_equal_on_mount(
                    source.modified,
                    destination.modified,
                    policy.modify_window,
                    policy.destination_mtime,
                )
            {
                PlanDecision::Ready(metadata_or_skip(
                    source,
                    destination,
                    policy,
                    ContentComparison::Unverified,
                ))
            } else {
                PlanDecision::Ready(SyncOp::Update {
                    source,
                    destination,
                })
            }
        }
        ComparisonMode::Checksum => {
            if source.size != destination.size {
                PlanDecision::Ready(SyncOp::Update {
                    source,
                    destination,
                })
            } else {
                PlanDecision::NeedContentComparison {
                    source,
                    destination,
                }
            }
        }
    }
}

fn quick_mtime_equal_on_mount(
    source: super::domain::Timestamp,
    destination: super::domain::Timestamp,
    window_seconds: u64,
    mount: DestinationMtime,
) -> bool {
    let difference = mount.project(source) - DestinationMtime::default().project(destination);
    difference.abs() <= i128::from(window_seconds) * NANOS_PER_SECOND
}

fn metadata_or_skip(
    source: Entry,
    destination: Entry,
    policy: ComparisonPolicy,
    comparison: ContentComparison,
) -> SyncOp {
    // Symlink modes differ between Unix platforms and are not portable mutable
    // metadata. Permission preservation applies to regular files/directories.
    let permission_change = policy.preserve_permissions
        && !source.is_symlink()
        && source.unix_mode != destination.unix_mode;
    let time_change = policy.preserve_times
        && !quick_mtime_equal_on_mount(
            source.modified,
            destination.modified,
            0,
            policy.destination_mtime,
        );

    if permission_change || time_change {
        SyncOp::Metadata {
            source,
            destination,
        }
    } else {
        SyncOp::Unchanged {
            source,
            destination,
            comparison,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::domain::{RelativePath, Timestamp};
    use std::path::PathBuf;

    fn timestamp(seconds: i64) -> Timestamp {
        Timestamp::new(seconds, 0).unwrap()
    }

    fn file(path: &str, size: u64, modified: i64) -> Entry {
        Entry::file(RelativePath::new(path).unwrap(), size, timestamp(modified))
    }

    #[test]
    fn fat_quick_comparison_matches_the_stored_bucket_only() {
        let mut policy = ComparisonPolicy {
            destination_mtime: DestinationMtime {
                seconds: 2,
                nanoseconds: 1,
            },
            preserve_times: true,
            ..ComparisonPolicy::default()
        };
        let path = RelativePath::new("file").unwrap();
        let mut source = file("file", 4, 101);
        source.modified = Timestamp::new(101, 999_999_999).unwrap();
        assert!(matches!(
            plan_entry(
                source.clone(),
                Some(file("file", 4, 100)),
                path.clone(),
                policy
            ),
            PlanDecision::Ready(SyncOp::Unchanged { .. })
        ));
        assert!(matches!(
            plan_entry(
                source.clone(),
                Some(file("file", 4, 102)),
                path.clone(),
                policy
            ),
            PlanDecision::Ready(SyncOp::Update { .. })
        ));
        policy.modify_window = 2;
        assert!(matches!(
            plan_entry(source, Some(file("file", 4, 102)), path, policy),
            PlanDecision::Ready(SyncOp::Metadata { .. })
        ));
    }

    #[test]
    fn missing_destination_creates_without_extra_io() {
        assert!(matches!(
            plan_entry(
                file("a", 3, 1),
                None,
                RelativePath::new("a").unwrap(),
                ComparisonPolicy::default()
            ),
            PlanDecision::Ready(SyncOp::Create { .. })
        ));
    }

    #[test]
    fn existing_only_skips_missing_but_updates_existing_destination() {
        let policy = ComparisonPolicy {
            existing_only: true,
            mode: ComparisonMode::Always,
            ..ComparisonPolicy::default()
        };
        assert!(matches!(
            plan_entry(
                file("missing", 8, 1),
                None,
                RelativePath::new("missing").unwrap(),
                policy
            ),
            PlanDecision::Ready(SyncOp::Skip {
                reason: SkipReason::MissingDestination,
                ..
            })
        ));
        assert!(matches!(
            plan_entry(
                file("a", 8, 1),
                Some(file("a", 9, 2)),
                RelativePath::new("a").unwrap(),
                policy
            ),
            PlanDecision::Ready(SyncOp::Update { .. })
        ));
    }

    #[test]
    fn type_change_is_semantic_replace() {
        let source = Entry::symlink(
            RelativePath::new("entry").unwrap(),
            PathBuf::from("target"),
            timestamp(1),
        );
        let destination = file("entry", 6, 1);
        assert!(matches!(
            plan_entry(
                source,
                Some(destination),
                RelativePath::new("entry").unwrap(),
                ComparisonPolicy::default()
            ),
            PlanDecision::Ready(SyncOp::Replace { .. })
        ));
    }

    #[test]
    fn checksum_mode_requests_content_only_when_sizes_match() {
        let policy = ComparisonPolicy {
            mode: ComparisonMode::Checksum,
            ..ComparisonPolicy::default()
        };
        assert!(matches!(
            plan_entry(
                file("a", 8, 1),
                Some(file("a", 8, 2)),
                RelativePath::new("a").unwrap(),
                policy
            ),
            PlanDecision::NeedContentComparison { .. }
        ));
        assert!(matches!(
            plan_entry(
                file("a", 8, 1),
                Some(file("a", 9, 2)),
                RelativePath::new("a").unwrap(),
                policy
            ),
            PlanDecision::Ready(SyncOp::Update { .. })
        ));
    }

    #[test]
    fn equal_content_can_still_require_metadata() {
        let mut source = file("a", 8, 1);
        source.unix_mode = Some(0o755);
        let mut destination = file("a", 8, 2);
        destination.unix_mode = Some(0o644);
        let policy = ComparisonPolicy {
            mode: ComparisonMode::Checksum,
            preserve_permissions: true,
            ..ComparisonPolicy::default()
        };

        assert!(matches!(
            finish_content_comparison(source, destination, true, policy),
            SyncOp::Metadata { .. }
        ));
    }

    #[test]
    fn update_only_short_circuits_newer_destination() {
        let policy = ComparisonPolicy {
            update_only: true,
            mode: ComparisonMode::Always,
            ..ComparisonPolicy::default()
        };
        assert!(matches!(
            plan_entry(
                file("a", 8, 1),
                Some(file("a", 9, 2)),
                RelativePath::new("a").unwrap(),
                policy
            ),
            PlanDecision::Ready(SyncOp::Skip {
                reason: SkipReason::DestinationNewer,
                ..
            })
        ));
    }
}
