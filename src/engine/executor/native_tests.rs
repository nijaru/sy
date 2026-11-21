use super::*;
use crate::endpoint::destination::Destination;
use crate::endpoint::{transfer::TransferOptions, Endpoint};
use crate::engine::delete_plan::DeleteAction;
use crate::engine::domain::EntryKind;
use crate::engine::domain::Timestamp;
use crate::engine::domain::{EntryIdentity, SyncOp};
use crate::engine::scheduler::ResourceBudget;
use std::path::Path;

fn rel(path: &str) -> RelativePath {
    RelativePath::new(path).unwrap()
}

#[cfg(unix)]
#[tokio::test]
async fn empty_removal_journal_still_checks_completed_destination_root() {
    use futures::TryStreamExt;
    for publish in [false, true] {
        let fixture = tempfile::tempdir().unwrap();
        let input = fixture.path().join("source");
        let destination = fixture.path().join("destination");
        let retained = fixture.path().join("retained");
        std::fs::create_dir(&input).unwrap();
        std::fs::create_dir(&destination).unwrap();
        std::fs::write(input.join("file"), b"SOURCE").unwrap();
        let source = crate::endpoint::source_root::SourceRoot::open(input.clone())
            .await
            .unwrap();
        let entry = source
            .entries(Default::default())
            .try_collect::<Vec<_>>()
            .await
            .unwrap()
            .remove(0);
        let endpoint = crate::endpoint::local::LocalEndpoint::new(destination.clone());
        endpoint.rooted_fs(false).await.unwrap();
        let executor = SyncExecutor::new(
            crate::endpoint::execution::EndpointPair::Local {
                source,
                destination: (endpoint).into(),
            },
            Scheduler::new(ResourceBudget::default()).unwrap(),
        );
        if publish {
            let work = WorkLocation::Native
                .lower(
                    SyncOp::Create {
                        destination_path: entry.path.clone(),
                        source: entry,
                    },
                    Default::default(),
                    false,
                )
                .unwrap()
                .unwrap();
            executor.execute(work).await.unwrap();
            assert_eq!(std::fs::read(destination.join("file")).unwrap(), b"SOURCE");
        }
        std::fs::rename(&destination, &retained).unwrap();
        std::fs::create_dir(&destination).unwrap();
        std::fs::write(destination.join("foreign"), b"FOREIGN").unwrap();
        let completion = executor.finish_deferred_source_removals().await;
        assert!(
            matches!(completion,
                    Err(ExecutionError::Rooted(crate::rooted_fs::RootedFsError::RootChanged(ref path)))
                    if path == &destination),
            "empty removal journal lost operator-root continuity: {completion:?}"
        );
        assert_eq!(std::fs::read(input.join("file")).unwrap(), b"SOURCE");
        assert_eq!(
            std::fs::read(destination.join("foreign")).unwrap(),
            b"FOREIGN"
        );
        assert_eq!(std::fs::read_dir(&destination).unwrap().count(), 1);
        assert_eq!(
            std::fs::read_dir(&retained).unwrap().count(),
            usize::from(publish)
        );
    }
}

#[cfg(unix)]
#[tokio::test]
async fn empty_completion_does_not_acquire_pending_destination() {
    let source = tempfile::tempdir().unwrap();
    let parent = tempfile::tempdir().unwrap();
    let destination = parent.path().join("absent/nested");
    let endpoint = crate::endpoint::local::LocalEndpoint::new(destination);
    endpoint.destination_authority().await.unwrap();
    let executor = SyncExecutor::new(
        crate::endpoint::execution::EndpointPair::Local {
            source: crate::endpoint::source_root::SourceRoot::open(source.path().into())
                .await
                .unwrap(),
            destination: (endpoint).into(),
        },
        Scheduler::new(ResourceBudget::default()).unwrap(),
    );
    executor.finish_deferred_source_removals().await.unwrap();
    assert_eq!(std::fs::read_dir(parent.path()).unwrap().count(), 0);
}

#[cfg(unix)]
#[tokio::test]
async fn admitted_metadata_root_loss_is_committed_and_keeps_source() {
    use futures::TryStreamExt;
    use std::os::unix::fs::PermissionsExt;
    let fixture = tempfile::tempdir().unwrap();
    let input = fixture.path().join("source");
    let destination = fixture.path().join("destination");
    let held = fixture.path().join("held");
    std::fs::create_dir(&input).unwrap();
    std::fs::create_dir(&destination).unwrap();
    std::fs::write(input.join("file"), b"SOURCE").unwrap();
    std::fs::write(destination.join("file"), b"OLDOLD").unwrap();
    std::fs::set_permissions(input.join("file"), std::fs::Permissions::from_mode(0o600)).unwrap();
    std::fs::set_permissions(
        destination.join("file"),
        std::fs::Permissions::from_mode(0o644),
    )
    .unwrap();
    let source_root = crate::endpoint::source_root::SourceRoot::open(input.clone())
        .await
        .unwrap();
    let request = crate::engine::scan::ScanRequest {
        metadata: crate::engine::scan::EntryMetadataRequest {
            unix_mode: true,
            ..Default::default()
        },
        ..Default::default()
    };
    let source = source_root
        .entries(request)
        .try_collect::<Vec<_>>()
        .await
        .unwrap()
        .remove(0);
    let endpoint = crate::endpoint::local::LocalEndpoint::new(destination.clone());
    let rooted = endpoint.rooted_fs(false).await.unwrap();
    let observed = rooted
        .entry_stream(request)
        .try_collect::<Vec<_>>()
        .await
        .unwrap()
        .remove(0);
    let work = WorkLocation::Native
        .lower(
            SyncOp::Metadata {
                source,
                destination: observed,
            },
            ExecutionPolicy {
                preserve_permissions: true,
                preserve_times: false,
            },
            false,
        )
        .unwrap()
        .unwrap();
    let (reached, ready) = tokio::sync::oneshot::channel();
    let (resume, wait) = std::sync::mpsc::channel();
    rooted.pause_mutation_at(
        0,
        crate::rooted_fs::PublicationPause {
            point: crate::rooted_fs::PublicationPausePoint::AfterAdmission,
            reached,
            resume: wait,
        },
    );
    let executor = SyncExecutor::new(
        crate::endpoint::execution::EndpointPair::Local {
            source: source_root,
            destination: (endpoint).into(),
        },
        Scheduler::new(ResourceBudget::default()).unwrap(),
    )
    .with_remove_source_files(true)
    .unwrap();
    let task = tokio::spawn(async move { executor.execute(work).await });
    tokio::time::timeout(std::time::Duration::from_secs(5), ready)
        .await
        .unwrap()
        .unwrap();
    std::fs::rename(&destination, &held).unwrap();
    std::fs::create_dir(&destination).unwrap();
    std::fs::write(destination.join("file"), b"FOREIGN").unwrap();
    let foreign = std::fs::metadata(destination.join("file"))
        .unwrap()
        .permissions()
        .mode();
    resume.send(()).unwrap();
    let result = tokio::time::timeout(std::time::Duration::from_secs(5), task)
        .await
        .unwrap()
        .unwrap();
    assert!(
        matches!(
            result,
            Err(ExecutionError::Metadata(
                crate::engine::metadata::MetadataError::Destination(
                    crate::endpoint::destination::DestinationError::Local(
                        crate::error::SyncError::CommittedRootChanged { .. }
                    )
                )
            ))
        ),
        "{result:?}"
    );
    assert_eq!(std::fs::read(held.join("file")).unwrap(), b"OLDOLD");
    assert_eq!(
        std::fs::metadata(held.join("file"))
            .unwrap()
            .permissions()
            .mode()
            & 0o7777,
        0o600
    );
    assert_eq!(std::fs::read(destination.join("file")).unwrap(), b"FOREIGN");
    assert_eq!(
        std::fs::metadata(destination.join("file"))
            .unwrap()
            .permissions()
            .mode(),
        foreign
    );
    assert_eq!(std::fs::read(input.join("file")).unwrap(), b"SOURCE");
}

#[cfg(unix)]
#[tokio::test]
async fn planned_publication_rejects_replaced_root_with_identical_leaf_alias() {
    use futures::TryStreamExt;
    let parent = tempfile::tempdir().unwrap();
    let source_root = parent.path().join("source");
    let destination_root = parent.path().join("destination");
    let foreign = parent.path().join("foreign");
    let held = parent.path().join("held");
    for root in [&source_root, &destination_root, &foreign] {
        std::fs::create_dir(root).unwrap();
    }
    std::fs::write(source_root.join("file"), b"new bytes").unwrap();
    std::fs::write(destination_root.join("file"), b"old bytes").unwrap();
    // Establish the alias before scanning, so nlink/ctime cannot expose a
    // fresh-path executor's adoption of the foreign root.
    std::fs::hard_link(destination_root.join("file"), foreign.join("file")).unwrap();
    let authority = crate::endpoint::source_root::SourceRoot::open(source_root.clone())
        .await
        .unwrap();
    let request = crate::engine::scan::ScanRequest {
        metadata: crate::engine::scan::EntryMetadataRequest {
            unix_mode: true,
            ..Default::default()
        },
        ..Default::default()
    };
    let source = authority
        .entries(request)
        .try_collect::<Vec<_>>()
        .await
        .unwrap()
        .remove(0);
    let endpoint = crate::endpoint::local::LocalEndpoint::new(destination_root.clone());
    let rooted = endpoint.rooted_fs(false).await.unwrap();
    let destination = rooted
        .entry_stream(request)
        .try_collect::<Vec<_>>()
        .await
        .unwrap()
        .remove(0);
    let executor = SyncExecutor::new(
        crate::endpoint::execution::EndpointPair::Local {
            source: authority,
            destination: (endpoint).into(),
        },
        Scheduler::new(ResourceBudget::default()).unwrap(),
    )
    .with_remove_source_files(true)
    .unwrap();
    let work = WorkLocation::Native
        .lower(
            SyncOp::Update {
                source,
                destination,
            },
            ExecutionPolicy::default(),
            false,
        )
        .unwrap()
        .unwrap();
    std::fs::rename(&destination_root, &held).unwrap();
    std::fs::rename(&foreign, &destination_root).unwrap();
    assert!(executor.execute(work).await.is_err());
    for root in [&held, &destination_root] {
        assert_eq!(std::fs::read(root.join("file")).unwrap(), b"old bytes");
        assert_eq!(
            std::fs::read_dir(root).unwrap().count(),
            1,
            "no leaked private staging"
        );
    }
    assert_eq!(
        std::fs::read(source_root.join("file")).unwrap(),
        b"new bytes"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn copied_source_retirement_requires_strong_preparation_without_verify() {
    use futures::TryStreamExt;
    for paced in [false, true] {
        for remove in [false, true] {
            let input = tempfile::tempdir().unwrap();
            let output = tempfile::tempdir().unwrap();
            std::fs::write(input.path().join("input"), b"captured bytes").unwrap();
            let source = crate::endpoint::source_root::SourceRoot::open(input.path().into())
                .await
                .unwrap();
            let entry = source
                .entries(Default::default())
                .try_collect::<Vec<_>>()
                .await
                .unwrap()
                .remove(0);
            let executor = SyncExecutor::new(
                crate::endpoint::execution::EndpointPair::Local {
                    source,
                    destination: (crate::endpoint::local::LocalEndpoint::new(output.path().into()))
                        .into(),
                },
                Scheduler::new(ResourceBudget::default()).unwrap(),
            )
            .with_remove_source_files(remove)
            .unwrap()
            .with_rate_limiter(paced.then(|| {
                Arc::new(std::sync::Mutex::new(
                    crate::sync::ratelimit::RateLimiter::new(1_u64 << 40),
                ))
            }));
            let destination = crate::engine::domain::RelativePath::new("output").unwrap();
            let completed = crate::engine::file::prepare_file(
                executor.endpoints.source(),
                executor.endpoints.destination(),
                FilePlan {
                    source: &entry,
                    destination_path: &destination,
                    old: None,
                    metadata: Default::default(),
                },
                executor.file_options(),
                None,
            )
            .await
            .unwrap()
            .publish()
            .await
            .unwrap();
            assert_eq!(
                completed.receipt.validate_source_removal(&entry).is_ok(),
                remove,
                "strong preparation with --verify off: paced={paced}, remove={remove}"
            );
            assert_eq!(
                std::fs::read(output.path().join("output")).unwrap(),
                b"captured bytes"
            );
            if remove {
                executor
                    .remove_committed_source(&completed.receipt, &entry)
                    .await
                    .unwrap();
                assert!(input.path().join("input").exists());
                executor.finish_deferred_source_removals().await.unwrap();
                assert!(!input.path().join("input").exists());
            }
        }
    }
}

#[cfg(unix)]
#[tokio::test]
async fn copied_source_retirement_uses_actual_input_version_after_scan() {
    use futures::TryStreamExt;
    for (paced, followed) in [(false, false), (true, false), (false, true), (true, true)] {
        let input = tempfile::tempdir().unwrap();
        let output = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(input.path().join("input"), b"captured bytes").unwrap();
        std::fs::hard_link(input.path().join("input"), outside.path().join("alias")).unwrap();
        let (source, entries) = if followed {
            use crate::rooted_fs::operand::{BoundSource, SourceShape};
            let selected = input.path().join("selected");
            std::os::unix::fs::symlink(input.path().join("input"), &selected).unwrap();
            let bound = BoundSource::open_local_following(selected, false)
                .await
                .unwrap();
            let SourceShape::Leaf { name } = bound.shape else {
                panic!("not a selected file")
            };
            let source =
                crate::endpoint::source_root::SourceRoot::from_rooted(bound.rooted).unwrap();
            let entries = source.selected_entries(
                name,
                crate::engine::scan::ScanRequest {
                    follow_symlinks: true,
                    ..Default::default()
                },
                false,
            );
            (source, entries)
        } else {
            let source = crate::endpoint::source_root::SourceRoot::open(input.path().into())
                .await
                .unwrap();
            let entries = source.entries(Default::default());
            (source, entries)
        };
        let entry = entries.try_collect::<Vec<_>>().await.unwrap().remove(0);
        // Discovery is not the input version. This changes ctime/nlink but
        // not the candidate's name, inode or semantic identity.
        std::fs::remove_file(outside.path().join("alias")).unwrap();
        let executor = SyncExecutor::new(
            crate::endpoint::execution::EndpointPair::Local {
                source,
                destination: (crate::endpoint::local::LocalEndpoint::new(output.path().into()))
                    .into(),
            },
            Scheduler::new(ResourceBudget::default()).unwrap(),
        )
        .with_remove_source_files(true)
        .unwrap()
        .with_follow_symlinks(followed)
        .unwrap()
        .with_rate_limiter(paced.then(|| {
            Arc::new(std::sync::Mutex::new(
                crate::sync::ratelimit::RateLimiter::new(1_u64 << 40),
            ))
        }));
        let destination = crate::engine::domain::RelativePath::new("output").unwrap();
        let completed = crate::engine::file::prepare_file(
            executor.endpoints.source(),
            executor.endpoints.destination(),
            FilePlan {
                source: &entry,
                destination_path: &destination,
                old: None,
                metadata: Default::default(),
            },
            executor.file_options(),
            None,
        )
        .await
        .unwrap()
        .publish()
        .await
        .unwrap();
        assert_eq!(
            std::fs::read(output.path().join("output")).unwrap(),
            b"captured bytes"
        );
        executor
            .remove_committed_source(&completed.receipt, &entry)
            .await
            .unwrap();
        assert!(input.path().join(entry.path.as_path()).exists());
        executor.finish_deferred_source_removals().await.unwrap();
        assert!(
            std::fs::symlink_metadata(input.path().join(entry.path.as_path())).is_err(),
            "paced={paced}, followed={followed}"
        );
        if followed {
            assert_eq!(
                std::fs::read(input.path().join("input")).unwrap(),
                b"captured bytes"
            );
        }
    }
}

#[cfg(unix)]
#[tokio::test]
async fn closed_copied_source_version_is_not_replaced_by_terminal_observation() {
    use futures::TryStreamExt;
    for change in ["bytes", "xattr", "foreign-link", "destination-retirement"] {
        let input = tempfile::tempdir().unwrap();
        let output = tempfile::tempdir().unwrap();
        let path = input.path().join("input");
        std::fs::write(&path, b"captured bytes").unwrap();
        std::fs::hard_link(&path, output.path().join("alias")).unwrap();
        let source = crate::endpoint::source_root::SourceRoot::open(input.path().into())
            .await
            .unwrap();
        let entry = source
            .entries(Default::default())
            .try_collect::<Vec<_>>()
            .await
            .unwrap()
            .remove(0);
        let effects = crate::rooted_fs::local_source_effects::LocalSourceEffects::seal(&source)
            .await
            .unwrap();
        let (destination, namespace) =
            crate::endpoint::local::LocalEndpoint::new(output.path().into())
                .with_namespace_qualification()
                .await
                .unwrap();
        namespace
            .qualify(crate::engine::namespace::NamespaceParent::Root)
            .await
            .unwrap();
        namespace.seal().await.unwrap();
        let destination = destination
            .with_local_source_effects(effects)
            .await
            .unwrap();
        let executor = SyncExecutor::new(
            crate::endpoint::execution::EndpointPair::Local {
                source,
                destination: (destination).into(),
            },
            Scheduler::new(ResourceBudget::default()).unwrap(),
        )
        .with_remove_source_files(true)
        .unwrap();
        let destination = crate::engine::domain::RelativePath::new("output").unwrap();
        let completed = crate::engine::file::prepare_file(
            executor.endpoints.source(),
            executor.endpoints.destination(),
            FilePlan {
                source: &entry,
                destination_path: &destination,
                old: None,
                metadata: Default::default(),
            },
            executor.file_options(),
            None,
        )
        .await
        .unwrap()
        .publish()
        .await
        .unwrap();
        executor
            .remove_committed_source(&completed.receipt, &entry)
            .await
            .unwrap();
        match change {
            "bytes" => {
                let mtime = filetime::FileTime::from_last_modification_time(
                    &std::fs::metadata(&path).unwrap(),
                );
                std::fs::write(&path, b"changed! bytes").unwrap();
                filetime::set_file_mtime(&path, mtime).unwrap();
            }
            "xattr" => xattr::set(&path, "user.sy-after-close", b"foreign").unwrap(),
            "foreign-link" => std::fs::hard_link(&path, input.path().join("new-alias")).unwrap(),
            "destination-retirement" => {
                let endpoint = &executor.endpoints.native_destination().unwrap().endpoint();
                let rooted = endpoint.rooted_fs(false).await.unwrap();
                let alias = crate::engine::domain::RelativePath::new("alias").unwrap();
                let identity = rooted.path_identity_blocking(&alias).unwrap().unwrap().1;
                let mut writer = endpoint
                    .begin_write(
                        alias.as_path(),
                        crate::endpoint::ExpectedDestination::Unchanged(identity),
                    )
                    .await
                    .unwrap();
                writer.write(b"unrelated replacement").await.unwrap();
                writer.commit().await.unwrap();
            }
            _ => unreachable!(),
        }
        assert!(
            executor.finish_deferred_source_removals().await.is_err(),
            "{change}"
        );
        assert!(path.exists(), "{change}: SOURCE must be retained");
        assert_eq!(
            std::fs::read(output.path().join("output")).unwrap(),
            b"captured bytes"
        );
        assert_eq!(
            std::fs::read(&path).unwrap(),
            if change == "bytes" {
                b"changed! bytes".as_slice()
            } else {
                b"captured bytes".as_slice()
            }
        );
    }
}

#[cfg(unix)]
#[tokio::test]
async fn replaced_publication_or_root_cannot_authorize_source_removal() {
    use futures::TryStreamExt;
    for change_root in [false, true] {
        let retained = tempfile::tempdir().unwrap();
        let source_root = tempfile::tempdir().unwrap();
        let destination_root = tempfile::tempdir().unwrap();
        std::fs::write(source_root.path().join("input"), b"published bytes").unwrap();
        let authority =
            crate::endpoint::source_root::SourceRoot::open(source_root.path().to_path_buf())
                .await
                .unwrap();
        let source = authority
            .entries(Default::default())
            .try_collect::<Vec<_>>()
            .await
            .unwrap()
            .remove(0);
        let source_endpoint = authority.endpoint();
        let destination_endpoint =
            crate::endpoint::local::LocalEndpoint::new(destination_root.path().to_path_buf());
        let result = crate::endpoint::transfer::transfer_file(
            &source_endpoint,
            source.path.as_path(),
            &destination_endpoint,
            std::path::Path::new("renamed"),
            TransferOptions {
                update: false,
                verify: true,
                follow_symlinks: false,
                rate_limiter: None,
                identity: crate::endpoint::transfer::TransferIdentity {
                    source: crate::endpoint::transfer::SourceExpectation::Scanned(
                        source.identity.unwrap(),
                    ),
                    destination: crate::endpoint::ExpectedDestination::Absent,
                },
                preservation: crate::endpoint::io::Preservation::default(),
                preservation_request: crate::endpoint::io::PreservationRequest::default(),
                preserve_flags: false,
                metadata: crate::endpoint::transfer::MetadataIntent {
                    preserve_times: true,
                    ..Default::default()
                },
            },
        )
        .await
        .unwrap();
        assert_eq!(
            result.verification,
            crate::endpoint::io::VerificationStatus::Verified
        );
        let executor = SyncExecutor::new(
            crate::endpoint::execution::EndpointPair::Local {
                source: authority,
                destination: (destination_endpoint).into(),
            },
            Scheduler::new(ResourceBudget::default()).unwrap(),
        )
        .with_remove_source_files(true)
        .unwrap();
        if change_root {
            let rooted = executor
                .endpoints
                .native_destination()
                .unwrap()
                .rooted()
                .await
                .unwrap();
            std::fs::rename(destination_root.path(), retained.path().join("held")).unwrap();
            std::fs::create_dir(destination_root.path()).unwrap();
            // The held leaf/proof is still valid. Only the local operator
            // address has changed; that alone must prohibit source unlink.
            result
                .receipt
                .revalidate_destination_blocking(&rooted)
                .unwrap();
        } else {
            std::fs::rename(
                destination_root.path().join("renamed"),
                destination_root.path().join("saved"),
            )
            .unwrap();
        }
        std::fs::write(
            destination_root.path().join("renamed"),
            b"foreign replacement",
        )
        .unwrap();
        assert!(executor
            .remove_committed_source(&result.receipt, &source)
            .await
            .is_err());
        assert_eq!(
            std::fs::read(source_root.path().join("input")).unwrap(),
            b"published bytes"
        );
        assert_eq!(
            std::fs::read(destination_root.path().join("renamed")).unwrap(),
            b"foreign replacement"
        );
        if change_root {
            assert_eq!(
                std::fs::read(retained.path().join("held/renamed")).unwrap(),
                b"published bytes"
            );
        }
    }
}

#[cfg(unix)]
#[tokio::test]
async fn replaced_symlink_publication_keeps_source() {
    use futures::TryStreamExt;
    let source_root = tempfile::tempdir().unwrap();
    let destination_root = tempfile::tempdir().unwrap();
    std::os::unix::fs::symlink("target", source_root.path().join("input")).unwrap();
    let authority =
        crate::endpoint::source_root::SourceRoot::open(source_root.path().to_path_buf())
            .await
            .unwrap();
    let source = authority
        .entries(Default::default())
        .try_collect::<Vec<_>>()
        .await
        .unwrap()
        .remove(0);
    let executor = SyncExecutor::new(
        crate::endpoint::execution::EndpointPair::Local {
            source: authority,
            destination: (crate::endpoint::local::LocalEndpoint::new(
                destination_root.path().to_path_buf(),
            ))
            .into(),
        },
        Scheduler::new(ResourceBudget::default()).unwrap(),
    )
    .with_remove_source_files(true)
    .unwrap();
    let receipt = crate::engine::link::prepare(
        executor.endpoints.source(),
        executor.endpoints.destination(),
        crate::engine::link::LinkPlan {
            source: &source,
            destination_path: &rel("renamed"),
            old: None,
            preserve_times: false,
        },
        Arc::clone(&executor.run_admission),
        None,
    )
    .await
    .unwrap()
    .publish()
    .await
    .unwrap();
    std::fs::remove_file(destination_root.path().join("renamed")).unwrap();
    std::os::unix::fs::symlink("foreign", destination_root.path().join("renamed")).unwrap();
    assert!(executor
        .remove_committed_source(&receipt, &source)
        .await
        .is_err());
    assert_eq!(
        std::fs::read_link(source_root.path().join("input")).unwrap(),
        Path::new("target")
    );
    assert_eq!(
        std::fs::read_link(destination_root.path().join("renamed")).unwrap(),
        Path::new("foreign")
    );
}

#[cfg(unix)]
#[tokio::test]
async fn unchanged_removal_reuses_the_executors_retirement_authority() {
    use futures::TryStreamExt;
    use xattr::FileExt;
    for foreign_edit in [false, true] {
        let source_root = tempfile::tempdir().unwrap();
        let destination_root = tempfile::tempdir().unwrap();
        std::fs::write(source_root.path().join("a"), b"new bytes").unwrap();
        std::fs::write(source_root.path().join("b"), b"old bytes").unwrap();
        std::fs::write(destination_root.path().join("a"), b"old bytes").unwrap();
        std::fs::hard_link(
            destination_root.path().join("a"),
            destination_root.path().join("b"),
        )
        .unwrap();
        let mut request = crate::engine::scan::ScanRequest::default();
        request.metadata.unix_mode = true;
        let authority =
            crate::endpoint::source_root::SourceRoot::open(source_root.path().to_path_buf())
                .await
                .unwrap();
        let sources: Vec<Entry> = authority.entries(request).try_collect().await.unwrap();
        let destinations: Vec<Entry> = crate::endpoint::local_entry_scan::local_entry_stream(
            destination_root.path().to_path_buf(),
            request,
        )
        .try_collect()
        .await
        .unwrap();
        let executor = SyncExecutor::new(
            crate::endpoint::execution::EndpointPair::Local {
                source: authority,
                destination: (crate::endpoint::local::LocalEndpoint::new(
                    destination_root.path().to_path_buf(),
                ))
                .into(),
            },
            Scheduler::new(ResourceBudget::default()).unwrap(),
        )
        .with_remove_source_files(true)
        .unwrap();
        let update = WorkLocation::Native
            .lower(
                SyncOp::Update {
                    source: sources[0].clone(),
                    destination: destinations[0].clone(),
                },
                ExecutionPolicy::default(),
                false,
            )
            .unwrap()
            .unwrap();
        executor.execute(update).await.unwrap();
        if foreign_edit {
            std::fs::File::open(destination_root.path().join("b"))
                .unwrap()
                .set_xattr("user.sy-foreign", b"foreign")
                .unwrap();
        }
        let result = executor
            .remove_unchanged_source(&sources[1], &destinations[1], ExecutionPolicy::default())
            .await;
        if foreign_edit {
            assert!(result.is_err());
            assert_eq!(
                std::fs::read(source_root.path().join("b")).unwrap(),
                b"old bytes"
            );
        } else {
            result.unwrap();
            assert!(source_root.path().join("b").exists());
            executor.finish_deferred_source_removals().await.unwrap();
            assert!(!source_root.path().join("b").exists());
        }
        assert_eq!(
            std::fs::read(destination_root.path().join("a")).unwrap(),
            b"new bytes"
        );
        assert_eq!(
            std::fs::read(destination_root.path().join("b")).unwrap(),
            b"old bytes"
        );
    }
}

#[cfg(unix)]
#[tokio::test]
async fn hardlink_members_preserve_group_fidelity_and_observed_entries() {
    use futures::TryStreamExt;
    use std::io::Write;
    use std::os::unix::fs::MetadataExt;
    // Actual per-name publication keeps the captured private payload;
    // later SOURCE edits cannot veto it. Late DEST changes still refuse.
    for race in 0..4 {
        let source_root = tempfile::tempdir().unwrap();
        let dest_root = tempfile::tempdir().unwrap();
        std::fs::write(source_root.path().join("a"), b"new").unwrap();
        std::fs::hard_link(source_root.path().join("a"), source_root.path().join("b")).unwrap();
        if race != 3 {
            std::fs::write(dest_root.path().join("b"), b"old").unwrap();
        }
        let mut request = crate::engine::scan::ScanRequest::default();
        request.metadata.hardlink_group = true;
        request.metadata.unix_mode = true;
        let authority =
            crate::endpoint::source_root::SourceRoot::open(source_root.path().to_path_buf())
                .await
                .unwrap();
        let entries: Vec<Entry> = authority.entries(request).try_collect().await.unwrap();
        let rooted = crate::rooted_fs::RootedFs::open(dest_root.path().to_path_buf())
            .await
            .unwrap();
        let destination = crate::endpoint::local_entry_scan::local_entry_stream(
            dest_root.path().to_path_buf(),
            request,
        )
        .try_next()
        .await
        .unwrap();
        let mut staged = rooted
            .begin_staged_file_with_expectation_blocking(
                &entries[0].path,
                crate::endpoint::ExpectedDestination::Absent,
            )
            .unwrap();
        staged.file_mut().write_all(b"new").unwrap();
        staged
            .apply_metadata_blocking(entries[0].unix_mode, None)
            .unwrap();
        staged.staged_hash_blocking().unwrap();
        let mut owner = staged.into_group_blocking().unwrap();
        let admission = Arc::new(crate::endpoint::publication::PublicationAdmission::default());
        owner
            .publish_member_blocking(
                &entries[0].path,
                crate::endpoint::ExpectedDestination::Absent,
                &admission,
                || rooted.verify_root_path_blocking(),
            )
            .unwrap();
        if race == 1 {
            std::fs::write(source_root.path().join("b"), b"bad").unwrap();
        } else if race >= 2 {
            std::fs::write(dest_root.path().join("b"), b"foreign").unwrap();
        }
        let expected = destination.map_or(crate::endpoint::ExpectedDestination::Absent, |entry| {
            crate::endpoint::ExpectedDestination::Unchanged(entry.identity.unwrap())
        });
        let result = owner.publish_member_blocking(&entries[1].path, expected, &admission, || {
            rooted.verify_root_path_blocking()
        });
        assert_eq!(std::fs::read(dest_root.path().join("a")).unwrap(), b"new");
        if race >= 2 {
            assert!(result.is_err());
            owner.abort_blocking().unwrap();
            let expected: &[u8] = b"foreign";
            assert_eq!(std::fs::read(dest_root.path().join("b")).unwrap(), expected);
        } else {
            result.unwrap();
            let completed = owner
                .finish_blocking(entries[0].path.clone(), None, admission)
                .unwrap();
            for entry in &entries {
                completed.proof_for_member_blocking(&entry.path).unwrap();
            }
            assert_eq!(
                std::fs::metadata(dest_root.path().join("a")).unwrap().ino(),
                std::fs::metadata(dest_root.path().join("b")).unwrap().ino()
            );
        }
        assert!(source_root.path().join("b").exists());
        assert_eq!(std::fs::read_dir(dest_root.path()).unwrap().count(), 2);
    }
}

#[cfg(unix)]
async fn execute_test_group(executor: &SyncExecutor, operations: Vec<SyncOp>) {
    let mut journal = crate::engine::plan_journal::PlanJournal::new()
        .await
        .unwrap();
    for operation in operations {
        journal.append(&operation).await.unwrap();
    }
    let mut journal = journal.seal().await.unwrap();
    let mut membership = crate::engine::hardlink_preflight::HardlinkCommitments::default();
    while let Some(record) = journal.next_record().await.unwrap() {
        membership.collect(record).await.unwrap();
    }
    let mut catalogue = membership.seal().await.unwrap();
    catalogue.revalidate(&journal).await.unwrap();
    journal.rewind().unwrap();
    let operation = journal.next().await.unwrap().unwrap();
    let key = *operation.source().hardlink_group.unwrap().as_bytes();
    let mut group =
        crate::engine::hardlink_runtime::HardlinkGroupPlan::new(&catalogue, &journal, key)
            .await
            .unwrap();
    executor
        .execute_whole_group(&mut group, ExecutionPolicy::default())
        .await
        .unwrap();
    group.finish().await.unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn deferred_hardlink_source_removal_failure_retains_group() {
    use futures::TryStreamExt;

    for replace_destination in [false, true] {
        let source_root = tempfile::tempdir().unwrap();
        let dest_root = tempfile::tempdir().unwrap();
        std::fs::write(source_root.path().join("a"), b"new").unwrap();
        std::fs::hard_link(source_root.path().join("a"), source_root.path().join("b")).unwrap();
        let mut request = crate::engine::scan::ScanRequest::default();
        request.metadata.hardlink_group = true;
        request.metadata.unix_mode = true;
        let authority =
            crate::endpoint::source_root::SourceRoot::open(source_root.path().to_path_buf())
                .await
                .unwrap();
        let entries: Vec<Entry> = authority.entries(request).try_collect().await.unwrap();
        let executor = SyncExecutor::new(
            crate::endpoint::execution::EndpointPair::Local {
                source: authority,
                destination: (crate::endpoint::local::LocalEndpoint::new(
                    dest_root.path().to_path_buf(),
                ))
                .into(),
            },
            Scheduler::new(ResourceBudget::default()).unwrap(),
        )
        .with_hardlinks(true)
        .with_remove_source_files(true)
        .unwrap();

        execute_test_group(
            &executor,
            entries
                .into_iter()
                .map(|source| SyncOp::Create {
                    destination_path: source.path.clone(),
                    source,
                })
                .collect(),
        )
        .await;
        let raced_root = if replace_destination {
            dest_root.path()
        } else {
            source_root.path()
        };
        std::fs::remove_file(raced_root.join("b")).unwrap();
        std::fs::write(raced_root.join("b"), b"bad").unwrap();

        assert!(executor.finish_deferred_source_removals().await.is_err());
        assert!(source_root.path().join("a").exists());
        assert!(source_root.path().join("b").exists());
        assert_eq!(std::fs::read(raced_root.join("b")).unwrap(), b"bad");
    }
}

#[cfg(unix)]
#[tokio::test]
async fn verified_existing_hardlink_removal_waits_for_all_destination_proofs() {
    use futures::TryStreamExt;
    for race in [0, 1, 2] {
        let source_root = tempfile::tempdir().unwrap();
        let destination_root = tempfile::tempdir().unwrap();
        let foreign = tempfile::tempdir().unwrap();
        let retained = tempfile::tempdir().unwrap();
        for root in [source_root.path(), destination_root.path()] {
            std::fs::write(root.join("a"), b"same").unwrap();
            std::fs::hard_link(root.join("a"), root.join("b")).unwrap();
        }
        if race == 2 {
            for name in ["a", "b"] {
                std::fs::hard_link(
                    destination_root.path().join(name),
                    foreign.path().join(name),
                )
                .unwrap();
            }
        }
        let mut request = crate::engine::scan::ScanRequest::default();
        request.metadata.hardlink_group = true;
        let authority =
            crate::endpoint::source_root::SourceRoot::open(source_root.path().to_path_buf())
                .await
                .unwrap();
        let sources: Vec<Entry> = authority.entries(request).try_collect().await.unwrap();
        let destinations: Vec<Entry> = crate::endpoint::local_entry_scan::local_entry_stream(
            destination_root.path().to_path_buf(),
            request,
        )
        .try_collect()
        .await
        .unwrap();
        let executor = SyncExecutor::new(
            crate::endpoint::execution::EndpointPair::Local {
                source: authority,
                destination: (crate::endpoint::local::LocalEndpoint::new(
                    destination_root.path().to_path_buf(),
                ))
                .into(),
            },
            Scheduler::new(ResourceBudget::default()).unwrap(),
        )
        .with_hardlinks(true)
        .with_remove_source_files(true)
        .unwrap();
        for (source, destination) in sources.iter().zip(&destinations) {
            executor
                .remove_unchanged_source(source, destination, ExecutionPolicy::default())
                .await
                .unwrap();
            assert!(source_root.path().join("a").exists());
            assert!(source_root.path().join("b").exists());
        }
        if race == 1 {
            std::fs::remove_file(destination_root.path().join("b")).unwrap();
            std::fs::write(destination_root.path().join("b"), b"foreign").unwrap();
        } else if race == 2 {
            std::fs::rename(destination_root.path(), retained.path().join("held")).unwrap();
            std::fs::rename(foreign.path(), destination_root.path()).unwrap();
        }
        let result = executor.finish_deferred_source_removals().await;
        assert_eq!(result.is_err(), race != 0);
        assert_eq!(source_root.path().join("a").exists(), race != 0);
        assert_eq!(source_root.path().join("b").exists(), race != 0);
        if race == 2 {
            for name in ["a", "b"] {
                assert_eq!(
                    std::fs::read(destination_root.path().join(name)).unwrap(),
                    b"same"
                );
                assert_eq!(
                    std::fs::read(retained.path().join("held").join(name)).unwrap(),
                    b"same"
                );
            }
        }
    }
}

#[cfg(unix)]
#[tokio::test]
async fn symlink_lowering_and_execution_preserve_racing_entries() {
    for update in [false, true] {
        for directory in [false, true] {
            let source_root = tempfile::TempDir::new().unwrap();
            let dest_root = tempfile::TempDir::new().unwrap();
            let path = dest_root.path().join("link");
            let source = Entry::symlink(rel("link"), PathBuf::from("new"), Timestamp::UNIX_EPOCH);
            let op = if update {
                std::os::unix::fs::symlink("old", &path).unwrap();
                let mut destination =
                    Entry::symlink(rel("link"), PathBuf::from("old"), Timestamp::UNIX_EPOCH);
                destination.identity = crate::endpoint::local_identity::metadata_identity(
                    &std::fs::symlink_metadata(&path).unwrap(),
                    EntryKind::Symlink,
                );
                SyncOp::Update {
                    source,
                    destination,
                }
            } else {
                SyncOp::Create {
                    destination_path: source.path.clone(),
                    source,
                }
            };
            let work = WorkLocation::Native
                .lower(op, ExecutionPolicy::default(), false)
                .unwrap()
                .unwrap();
            if update {
                std::fs::remove_file(&path).unwrap();
            }
            if directory {
                std::fs::create_dir(&path).unwrap();
                std::fs::write(path.join("child"), b"raced").unwrap();
            } else {
                std::fs::write(&path, b"raced").unwrap();
            }
            let executor = SyncExecutor::new(
                crate::endpoint::execution::EndpointPair::Local {
                    source: crate::endpoint::source_root::SourceRoot::open(
                        source_root.path().to_path_buf(),
                    )
                    .await
                    .unwrap(),
                    destination: (crate::endpoint::local::LocalEndpoint::new(
                        dest_root.path().to_path_buf(),
                    ))
                    .into(),
                },
                Scheduler::new(ResourceBudget::default()).unwrap(),
            );
            assert!(executor.execute(work).await.is_err());
            let retained = if directory { path.join("child") } else { path };
            assert_eq!(std::fs::read(retained).unwrap(), b"raced");
            assert_eq!(std::fs::read_dir(dest_root.path()).unwrap().count(), 1);
        }
    }
}

#[cfg(unix)]
#[tokio::test]
async fn replacement_backup_rejects_changed_destination_without_touching_backup() {
    for symlink in [false, true] {
        let source = tempfile::tempdir().unwrap();
        let destination = tempfile::tempdir().unwrap();
        let path = destination.path().join("file");
        let backup = destination.path().join("file~");
        std::fs::write(&path, b"scanned").unwrap();
        std::fs::write(&backup, b"previous backup").unwrap();
        let expected = crate::endpoint::local_identity::identity_for_metadata(
            &std::fs::symlink_metadata(&path).unwrap(),
        );
        let target = source.path().join("target");
        std::fs::write(&target, b"raced contents").unwrap();
        if symlink {
            std::fs::remove_file(&path).unwrap();
            std::os::unix::fs::symlink(&target, &path).unwrap();
        } else {
            std::fs::write(&path, b"raced contents").unwrap();
        }
        let endpoint = crate::endpoint::local::LocalEndpoint::new(destination.path().to_path_buf());
        let policy = FileBackup::local(destination.path(), None, "~".into(), None).unwrap();
        assert!(policy
            .prepare(
                &Destination::Native(&endpoint),
                &rel("file"),
                expected.unwrap()
            )
            .await
            .is_err());
        assert_eq!(std::fs::read(&backup).unwrap(), b"previous backup");
        assert_eq!(std::fs::read(&path).unwrap(), b"raced contents");
        assert_eq!(std::fs::read(&target).unwrap(), b"raced contents");
        if symlink {
            assert_eq!(std::fs::read_link(&path).unwrap(), target);
        }
    }
}

#[tokio::test]
async fn local_execute_delete_validates_identity() {
    let temp_src = tempfile::TempDir::new().unwrap();
    let temp_dst = tempfile::TempDir::new().unwrap();
    let file_path = temp_dst.path().join("file");
    let dir_path = temp_dst.path().join("dir");
    std::fs::write(&file_path, b"delete target").unwrap();
    std::fs::create_dir(&dir_path).unwrap();

    let file_meta = std::fs::symlink_metadata(&file_path).unwrap();
    let file_id =
        crate::endpoint::local_identity::metadata_identity(&file_meta, EntryKind::File).unwrap();

    let dir_meta = std::fs::symlink_metadata(&dir_path).unwrap();
    let dir_id =
        crate::endpoint::local_identity::metadata_identity(&dir_meta, EntryKind::Directory)
            .unwrap();

    let scheduler = Scheduler::new(ResourceBudget::default()).unwrap();
    let executor = SyncExecutor::new(
        crate::endpoint::execution::EndpointPair::Local {
            source: crate::endpoint::source_root::SourceRoot::open(temp_src.path().to_path_buf())
                .await
                .unwrap(),
            destination: (crate::endpoint::local::LocalEndpoint::new(
                temp_dst.path().to_path_buf(),
            ))
            .into(),
        },
        scheduler,
    );

    // Vanished entry succeeds idempotently.
    executor
        .execute_delete(DeleteAction {
            path: rel("missing"),
            kind: EntryKind::File,
            identity: Some(file_id),
        })
        .await
        .unwrap();

    // Mismatched file identity fails and preserves the file.
    let wrong_id = EntryIdentity::from_bytes([123; 32]);
    let err = executor
        .execute_delete(DeleteAction {
            path: rel("file"),
            kind: EntryKind::File,
            identity: Some(wrong_id),
        })
        .await
        .unwrap_err();
    assert!(matches!(
        err,
        ExecutionError::Delete(crate::engine::delete::DeleteError::Destination(
            crate::endpoint::destination::DestinationError::Rooted(
                crate::rooted_fs::RootedFsError::DestinationChanged(_)
            )
        ))
    ));
    assert!(file_path.exists());

    // Type mismatch fails.
    let err = executor
        .execute_delete(DeleteAction {
            path: rel("file"),
            kind: EntryKind::Directory,
            identity: Some(file_id),
        })
        .await
        .unwrap_err();
    assert!(matches!(
        err,
        ExecutionError::Delete(crate::engine::delete::DeleteError::Destination(
            crate::endpoint::destination::DestinationError::Rooted(
                crate::rooted_fs::RootedFsError::DestinationChanged(_)
            )
        ))
    ));
    assert!(file_path.exists());

    // Matching file identity deletes successfully.
    executor
        .execute_delete(DeleteAction {
            path: rel("file"),
            kind: EntryKind::File,
            identity: Some(file_id),
        })
        .await
        .unwrap();
    assert!(!file_path.exists());

    // Mismatched directory identity fails and preserves the directory.
    let err = executor
        .execute_delete(DeleteAction {
            path: rel("dir"),
            kind: EntryKind::Directory,
            identity: Some(wrong_id),
        })
        .await
        .unwrap_err();
    assert!(matches!(
        err,
        ExecutionError::Delete(crate::engine::delete::DeleteError::Destination(
            crate::endpoint::destination::DestinationError::Rooted(
                crate::rooted_fs::RootedFsError::DestinationChanged(_)
            )
        ))
    ));
    assert!(dir_path.exists());

    // Matching directory identity deletes successfully.
    executor
        .execute_delete(DeleteAction {
            path: rel("dir"),
            kind: EntryKind::Directory,
            identity: Some(dir_id),
        })
        .await
        .unwrap();
    assert!(!dir_path.exists());
}
