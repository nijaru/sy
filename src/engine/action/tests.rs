use super::*;
use crate::engine::domain::{ContentComparison, EntryIdentity};

#[test]
fn quick_equal_preservation_is_metadata_work_against_the_observed_destination() {
    let source = file("file", 1, 0o600);
    let mut destination = source.clone();
    destination.identity = Some(EntryIdentity::from_bytes([9; 32]));
    let op = SyncOp::Unchanged {
        source: source.clone(),
        destination: destination.clone(),
        comparison: ContentComparison::Unverified,
    };
    for location in [WorkLocation::Native, WorkLocation::Connected] {
        assert!(location
            .lower(op.clone(), ExecutionPolicy::default(), false)
            .unwrap()
            .is_none());
        let work = location
            .lower(op.clone(), ExecutionPolicy::default(), true)
            .unwrap()
            .unwrap();
        assert_eq!(
            work.resources().active_files,
            1,
            "metadata isolation copies OLD as file work"
        );
        assert_eq!(work.resources().buffered_bytes, FILE_WORKING_SET);
        assert_eq!(work.resources().metadata_ops, 1);
        assert!(matches!(work.into_action(), Action::ApplyMetadata {
            source: actual_source, destination: actual_destination,
            policy: ExecutionPolicy { preserve_permissions: false, preserve_times: false }, ..
        } if actual_source == source && actual_destination == destination));
    }
    destination.identity = None;
    assert!(matches!(
        WorkLocation::Native.lower(
            SyncOp::Unchanged {
                source,
                destination,
                comparison: ContentComparison::Unverified
            },
            ExecutionPolicy::default(),
            true,
        ),
        Err(ActionError::MissingDestinationIdentity(_))
    ));
}

#[test]
fn connected_source_or_destination_requires_network_admission() {
    let action = Action::CreateDirectory {
        source: directory("dir", 0o755),
        destination_path: path("dir"),
        private: false,
    };
    assert_eq!(WorkLocation::Native.resources(&action).network_writes, 0);
    assert_eq!(WorkLocation::Connected.resources(&action).network_writes, 1);
}

#[test]
fn validation_rejects_a_destination_observation_for_another_name() {
    let action = Action::TransferFile {
        source: file("source", 1, 0o600),
        destination_path: path("target"),
        destination: Some(file("another", 1, 0o640)),
        metadata: MetadataIntent::default(),
    };
    assert!(matches!(
        action.validate(),
        Err(ActionError::DestinationAddressMismatch(_))
    ));
}

#[test]
fn respell_lowers_to_metadata_work_at_distinct_sibling_paths() {
    let destination = file("target/Wanted", 1, 0o600);
    for (desired, valid) in [
        ("target/wanted", true),
        ("target/Wanted", false),
        ("other/wanted", false),
    ] {
        let source = file(desired, 1, 0o600);
        let desired_path = path(desired);
        let op = SyncOp::Respell {
            source: source.clone(),
            destination: destination.clone(),
            desired_path: desired_path.clone(),
        };
        assert_eq!(op.path(), &destination.path);
        let work = WorkLocation::Native
            .lower(
                op,
                ExecutionPolicy {
                    preserve_permissions: true,
                    preserve_times: true,
                },
                false,
            )
            .unwrap()
            .unwrap();
        assert_eq!(work.resources().metadata_ops, 1);
        assert_eq!(work.resources().active_files, 0);
        let action = work.into_action();
        assert_eq!(
            action,
            Action::Respell {
                old_path: destination.path.clone(),
                desired_path,
                expected: destination.identity.unwrap(),
                source_expected: source.identity.unwrap(),
            },
        );
        assert_eq!(action.validate().is_ok(), valid);
    }
}

#[test]
fn mapped_directory_actions_retain_distinct_source_and_destination_addresses() {
    let op = SyncOp::Create {
        source: directory("source", 0o755),
        destination_path: path("target"),
    };
    for location in [WorkLocation::Native, WorkLocation::Connected] {
        let action = location
            .lower(op.clone(), ExecutionPolicy::default(), false)
            .unwrap()
            .unwrap()
            .into_action();
        assert!(
            matches!(action, Action::CreateDirectory { source, destination_path, .. } if source.path == path("source") && destination_path == path("target"))
        );
    }
}

fn path(value: &str) -> RelativePath {
    RelativePath::new(PathBuf::from(value)).unwrap()
}

fn file(value: &str, size: u64, mode: u32) -> Entry {
    let mut entry = Entry::file(path(value), size, Timestamp::UNIX_EPOCH);
    entry.unix_mode = Some(mode);
    entry.identity = Some(EntryIdentity::from_bytes([7; 32]));
    entry
}

fn directory(value: &str, mode: u32) -> Entry {
    let mut entry = Entry::directory(path(value), Timestamp::UNIX_EPOCH);
    entry.unix_mode = Some(mode);
    entry
}

fn symlink(value: &str, target: &str) -> Entry {
    Entry::symlink(path(value), PathBuf::from(target), Timestamp::UNIX_EPOCH)
}

#[test]
fn metadata_refresh_retains_equal_requested_mode_constraint() {
    for preserve_permissions in [false, true] {
        let mut source = file("file", 1, 0o2640);
        source.modified = Timestamp::new(100, 0).unwrap();
        let destination = file("file", 1, 0o2640);
        let work = WorkLocation::Connected
            .lower(
                SyncOp::Metadata {
                    source,
                    destination,
                },
                ExecutionPolicy {
                    preserve_permissions,
                    preserve_times: true,
                },
                false,
            )
            .unwrap()
            .unwrap();
        let Action::ApplyMetadata { policy, .. } = work.into_action() else {
            panic!("expected observed metadata refresh");
        };
        assert_eq!(policy.preserve_permissions, preserve_permissions);
        assert!(policy.preserve_times);
    }
}

#[test]
fn new_file_gets_sane_commit_mode_without_permission_preservation() {
    let source = file("file", 1, 0o640);
    let lowered = WorkLocation::Connected
        .lower(
            SyncOp::Create {
                destination_path: source.clone().path.clone(),
                source: source.clone(),
            },
            ExecutionPolicy::default(),
            false,
        )
        .unwrap();
    let Action::TransferFile { metadata, .. } = lowered.unwrap().into_action() else {
        panic!("expected file transfer");
    };
    assert_eq!(metadata.mode, ModeIntent::Source);
    assert!(!metadata.preserve_times);
}

#[test]
fn update_without_p_preserves_existing_destination_mode() {
    let source = file("file", 20, 0o755);
    let destination = file("file", 10, 0o600);
    let lowered = WorkLocation::Connected
        .lower(
            SyncOp::Update {
                source,
                destination,
            },
            ExecutionPolicy::default(),
            false,
        )
        .unwrap();
    let Action::TransferFile { metadata, .. } = lowered.unwrap().into_action() else {
        panic!("expected file transfer");
    };
    assert_eq!(metadata.mode, ModeIntent::Exact(0o600));
}

#[test]
fn update_with_preservation_uses_source_mode_and_time() {
    let mut source = file("file", 20, 0o755);
    source.modified = Timestamp::new(123, 456).unwrap();
    let destination = file("file", 10, 0o600);
    let lowered = WorkLocation::Connected
        .lower(
            SyncOp::Update {
                source,
                destination,
            },
            ExecutionPolicy {
                preserve_permissions: true,
                preserve_times: true,
            },
            false,
        )
        .unwrap();
    let Action::TransferFile { metadata, .. } = lowered.unwrap().into_action() else {
        panic!("expected file transfer");
    };
    assert_eq!(metadata.mode, ModeIntent::Source);
    assert!(metadata.preserve_times);
}

#[test]
fn directory_lowering_only_prepares_namespace() {
    let mut source = directory("dir", 0o750);
    source.modified = Timestamp::new(42, 0).unwrap();
    let lowered = WorkLocation::Connected
        .lower(
            SyncOp::Create {
                destination_path: source.path.clone(),
                source,
            },
            ExecutionPolicy {
                preserve_permissions: true,
                preserve_times: true,
            },
            false,
        )
        .unwrap();
    assert!(matches!(
        lowered.unwrap().action(),
        Action::CreateDirectory { .. }
    ));
}

#[test]
fn directory_source_type_transitions_wait_for_subtree_staging() {
    let source = directory("node", 0o755);
    let destination = file("node", 1, 0o644);
    let error = WorkLocation::Connected
        .lower(
            SyncOp::Replace {
                source,
                destination,
            },
            ExecutionPolicy::default(),
            false,
        )
        .unwrap_err();
    assert!(matches!(
        error,
        ActionError::TransactionalDirectoryReplace(_)
    ));
}

#[test]
fn file_over_directory_type_transition_lowers_to_transfer_file() {
    let source = file("node", 1, 0o644);
    let destination = directory("node", 0o755);
    let lowered = WorkLocation::Connected
        .lower(
            SyncOp::Replace {
                source,
                destination,
            },
            ExecutionPolicy::default(),
            false,
        )
        .unwrap();
    assert!(matches!(
        lowered.unwrap().action(),
        Action::TransferFile { .. }
    ));
}

#[test]
fn file_resource_reservation_is_bounded_independent_of_file_size() {
    let source = file("huge", 80 * 1024 * 1024 * 1024, 0o644);
    let lowered = WorkLocation::Connected
        .lower(
            SyncOp::Create {
                destination_path: source.path.clone(),
                source,
            },
            ExecutionPolicy::default(),
            false,
        )
        .unwrap();
    let resources = lowered.unwrap().resources();
    assert_eq!(resources.active_files, 1);
    assert_eq!(resources.buffered_bytes, FILE_WORKING_SET);
    assert_eq!(resources.cpu_tasks, 1);
    assert_eq!(resources.network_writes, 1);
}

#[test]
fn symlink_lowering_preserves_destination_and_requested_time() {
    let source = symlink("link", "../target");
    for destination in [
        None,
        Some(symlink("link", "old")),
        Some(file("link", 1, 0o644)),
        Some(directory("link", 0o755)),
    ] {
        let op = match &destination {
            None => SyncOp::Create {
                destination_path: source.clone().path.clone(),
                source: source.clone(),
            },
            Some(destination) if destination.is_symlink() => SyncOp::Update {
                source: source.clone(),
                destination: destination.clone(),
            },
            Some(destination) => SyncOp::Replace {
                source: source.clone(),
                destination: destination.clone(),
            },
        };
        let policy = ExecutionPolicy {
            preserve_times: true,
            ..ExecutionPolicy::default()
        };
        let push = WorkLocation::Connected
            .lower(op.clone(), policy, false)
            .unwrap()
            .unwrap()
            .into_action();
        let Action::ReplaceSymlink {
            source: pushed,
            destination: push_expected,
            destination_path,
            modified,
        } = push
        else {
            panic!("expected symlink replacement");
        };
        assert_eq!(destination_path, source.path);
        assert_eq!(pushed, source);
        assert_eq!(push_expected, destination);
        assert_eq!(modified, Some(source.modified));
    }
}

#[test]
fn tiny_sources_with_large_delta_bases_keep_the_full_working_set() {
    let mut old = Entry::file(
        RelativePath::new("old").unwrap(),
        20 * 1024 * 1024,
        Timestamp::UNIX_EPOCH,
    );
    old.identity = Some(EntryIdentity::from_bytes([1; 32]));
    old.unix_mode = Some(0o644);
    let minimum = crate::engine::file::DEFAULT_DELTA_MIN_SIZE;
    assert_eq!(connected_file_working_set(1024, None, minimum), 256 * 1024);
    assert_eq!(
        connected_file_working_set(1024, Some(&old), minimum),
        FILE_WORKING_SET
    );
    old.size = minimum - 1;
    assert_eq!(
        connected_file_working_set(1024, Some(&old), minimum),
        256 * 1024
    );
    old.size = minimum;
    assert_eq!(
        connected_file_working_set(1024, Some(&old), minimum),
        FILE_WORKING_SET
    );
    assert_eq!(
        connected_file_working_set(1024 * 1024, None, minimum),
        FILE_WORKING_SET
    );
}
