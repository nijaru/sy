use super::*;
use crate::engine::backup::BackupAddress;
use crate::engine::delete_plan::BackupRetention;
use crate::engine::namespace::{
    BackupNamespace, NamespaceCollisionDetector, NamespacePreflight, NamespaceQualification,
};
use futures::StreamExt;

struct Declarations<'a> {
    backup: &'a BackupNamespace<'a>,
    stop: &'a PreflightStop,
    main: NamespaceCollisionDetector,
    retained_backups: Option<BackupRetention>,
    external: Option<(
        NamespaceCollisionDetector,
        crate::rooted_fs::DestinationNamespace,
    )>,
}
impl Declarations<'_> {
    fn address(&self, path: &RelativePath) -> Result<BackupAddress> {
        let address = self
            .backup
            .policy
            .destination(path)
            .map_err(|error| ControllerError::backend("backup address", error))?;
        if matches!(&address, BackupAddress::Main(output) if output == path) {
            return Err(ControllerError::backend(
                "backup address",
                crate::rooted_fs::RootedFsError::BackupAliasesSource(path.as_path().to_path_buf()),
            ));
        }
        Ok(address)
    }

    async fn retain(&mut self, address: &BackupAddress) -> Result<()> {
        if let (Some(retained), BackupAddress::Main(output)) = (&mut self.retained_backups, address)
        {
            retained
                .record(output.clone())
                .await
                .map_err(DeletePlanError::from)?;
        }
        Ok(())
    }

    async fn validate_output(
        &mut self,
        address: BackupAddress,
        size: u64,
        deletion: Option<&super::DeleteAction>,
    ) -> Result<()> {
        let backup = self.backup;
        match address {
            BackupAddress::Main(output) => {
                self.main.record(&output, backup.qualification).await?;
                self.main.record_backup_claim(&output).await?;
                backup
                    .qualification
                    .qualify_output(&output, crate::engine::domain::EntryKind::File, size)
                    .await?;
                if let Some(input) = deletion {
                    backup
                        .qualification
                        .validate_delete_backup(&output, backup.qualification, input)
                        .await?;
                }
                backup.qualification.validate_backup_address(output).await?;
            }
            BackupAddress::FixedRoot(path) => {
                if self.external.is_none() {
                    let root = backup.external.ok_or_else(|| {
                        ControllerError::backend(
                            "backup root",
                            std::io::Error::other("missing original backup authority"),
                        )
                    })?;
                    let (qualification, entries) = root
                        .prepare()
                        .await
                        .map_err(|error| ControllerError::backend("backup root", error))?;
                    let detector = scan_external(entries, &qualification, self.stop).await?;
                    self.external = Some((detector, qualification));
                }
                let (detector, qualification) = self.external.as_mut().ok_or_else(|| {
                    ControllerError::backend(
                        "backup namespace",
                        std::io::Error::other("missing prepared backup namespace"),
                    )
                })?;
                detector.record(&path, qualification).await?;
                qualification
                    .qualify_output(&path, crate::engine::domain::EntryKind::File, size)
                    .await?;
                if let Some(input) = deletion {
                    qualification
                        .validate_delete_backup(&path, backup.qualification, input)
                        .await?;
                }
                qualification.validate_backup_address(path).await?;
            }
        }
        Ok(())
    }
}

async fn scan_external(
    entries: EntryStream,
    qualification: &dyn NamespaceQualification,
    stop: &PreflightStop,
) -> Result<NamespaceCollisionDetector> {
    let mut entries = stop.watch(entries);
    let mut detector = NamespaceCollisionDetector::new();
    let result = async {
        while let Some(entry) = entries.next().await {
            let entry = entry.map_err(|source| ControllerError::Backend {
                phase: "backup scan",
                source,
            })?;
            detector.record(&entry.path, qualification).await?;
        }
        Ok::<_, ControllerError>(())
    }
    .await;
    let drained = entries
        .close()
        .await
        .map_err(|source| EngineError::Endpoint {
            side: crate::engine::reconcile::Side::Destination,
            source,
        });
    match (result, drained) {
        (Err(operation), Err(drain)) => Err(ControllerError::PreflightDrain {
            operation: Box::new(operation),
            drain,
        }),
        (Err(operation), _) => Err(operation),
        (_, Err(drain)) => Err(drain.into()),
        (Ok(()), Ok(())) => Ok(detector),
    }
}

pub(super) async fn complete(
    mut plan: SyncPlan,
    detector: NamespaceCollisionDetector,
    preflight: &NamespacePreflight<'_>,
    stop: &PreflightStop,
) -> Result<SyncPlan> {
    stop.check()?;
    // A copied root can be created even with no planned child creation.
    if plan.copied_root.allow_create && plan.first_create.is_none() {
        preflight.destination.qualify_copied_root_create().await?;
    }
    let Some(backup) = &preflight.backup else {
        if let Some(delete) = &mut plan.delete {
            delete
                .validate_actions(|action| async move {
                    stop.check()?;
                    preflight
                        .destination
                        .qualify_namespace_write(&action.path)
                        .await?;
                    Ok::<_, ControllerError>(())
                })
                .await?;
        }
        detector.finish().await?;
        preflight.destination.seal().await?;
        return Ok(plan);
    };

    let mut declarations = Declarations {
        backup,
        stop,
        main: detector,
        retained_backups: plan.delete.is_some().then(BackupRetention::default),
        external: None,
    };
    while let Some(operation) = plan.reader.next().await? {
        stop.check()?;
        let possible_repair = backup.potential_hardlinks
            && crate::engine::hardlink_preflight::selected_member(&operation);
        let candidate = match operation {
            SyncOp::Update { destination, .. } | SyncOp::Replace { destination, .. }
                if destination.is_file() =>
            {
                Some((destination.path, destination.size))
            }
            SyncOp::Metadata { destination, .. } | SyncOp::Unchanged { destination, .. }
                if possible_repair && destination.is_file() =>
            {
                Some((destination.path, destination.size))
            }
            _ => None,
        };
        if let Some((path, size)) = candidate {
            let address = declarations.address(&path)?;
            declarations.retain(&address).await?;
            declarations.validate_output(address, size, None).await?;
        }
    }
    plan.reader.rewind()?;

    if let Some(delete) = &mut plan.delete {
        while let Some(action) = delete.next_action().await? {
            stop.check()?;
            if action.kind == crate::engine::domain::EntryKind::File {
                let address = declarations.address(&action.path)?;
                declarations.retain(&address).await?;
            }
        }
        delete.rewind_actions().await?;
        stop.check()?;
        let retained = declarations
            .retained_backups
            .take()
            .expect("a delete plan has a retention index");
        delete.retain_backups(retained).await?;
        // A slot retained for rotation is not a deletion input. Only check
        // native spellings and claim outputs of actions that can execute.
        while let Some(action) = delete.next_action().await? {
            stop.check()?;
            preflight
                .destination
                .qualify_namespace_write(&action.path)
                .await?;
            if action.kind == crate::engine::domain::EntryKind::File {
                let address = declarations.address(&action.path)?;
                declarations
                    .validate_output(address, 0, Some(&action))
                    .await?;
            }
        }
        delete.rewind_actions().await?;
        delete.enforce_policy()?;
    }
    stop.check()?;
    declarations.main.finish().await?;
    // All collision proofs must complete before either native owner seals.
    let external = if let Some((detector, qualification)) = declarations.external {
        detector.finish().await?;
        Some(qualification)
    } else {
        None
    };
    preflight.destination.seal().await?;
    if let Some(qualification) = external {
        qualification.seal().await?;
    }
    Ok(plan)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::domain::{Entry, Timestamp};
    use crate::engine::namespace::{
        BackupNamespace, FixedNamespaceQualification, NamespaceSemantics,
    };

    fn entries(mut entries: Vec<Entry>) -> EntryStream {
        entries.sort_by(|a, b| a.path.cmp(&b.path));
        EntryStream::new(futures::stream::iter(entries.into_iter().map(Ok)))
    }
    fn file(path: &str, size: u64) -> Entry {
        Entry::file(
            RelativePath::new(path).unwrap(),
            size,
            Timestamp::UNIX_EPOCH,
        )
    }

    #[tokio::test]
    async fn interrupted_external_backup_scan_closes_and_joins_its_producer() {
        let (request_stop, stop) = PreflightStop::channel();
        let (entered, waiting) = tokio::sync::oneshot::channel();
        let (release, blocked) = std::sync::mpsc::channel();
        let entries = EntryStream::spawn_blocking(1, move |tx| {
            entered.send(()).unwrap();
            blocked.recv().unwrap();
            assert!(tx.blocking_send(Ok(file("not admitted", 1))).is_err());
            Ok(())
        });
        let qualification = FixedNamespaceQualification(NamespaceSemantics::BYTE_EXACT);
        let mut scan = std::pin::pin!(scan_external(entries, &qualification, &stop));
        waiting.await.unwrap();
        assert!(futures::poll!(&mut scan).is_pending());
        request_stop.send_replace(true);
        assert!(
            futures::poll!(&mut scan).is_pending(),
            "returned without a joined producer"
        );
        release.send(()).unwrap();
        let result = scan.await;
        assert!(
            matches!(result, Err(ControllerError::Backend { phase: "backup scan", source })
                if source.downcast_ref::<std::io::Error>()
                    .is_some_and(|error| error.kind() == std::io::ErrorKind::Interrupted))
        );
    }

    #[tokio::test]
    async fn backup_outputs_are_retained_before_count_limits_and_preview_replay() {
        let qualification = FixedNamespaceQualification(NamespaceSemantics::BYTE_EXACT);
        let policy = crate::engine::backup::BackupPolicy::in_root(None, "~".into());
        let mut plan = preflight_sync(
            entries(vec![file("keep", 2)]),
            entries(vec![
                file("keep", 1),
                file("keep~", 1),
                Entry::directory(RelativePath::new("stale").unwrap(), Timestamp::UNIX_EPOCH),
                file("stale/child", 1),
                file("stale/child~", 1),
            ]),
            ComparisonPolicy::default(),
            Some(DeletePolicy {
                limit: crate::engine::delete_plan::DeleteLimit::Count(1),
                force: false,
            }),
            NamespacePreflight::new(&qualification).with_backup(BackupNamespace {
                policy: &policy,
                qualification: &qualification,
                external: None,
                potential_hardlinks: false,
            }),
            |_| true,
        )
        .await
        .unwrap();
        assert_eq!(plan.delete_candidates(), 1);
        let delete = plan.delete.as_mut().unwrap();
        for _ in 0..2 {
            let mut paths = Vec::new();
            delete
                .validate_actions(|action| {
                    paths.push(action.path);
                    futures::future::ready(Ok::<_, ControllerError>(()))
                })
                .await
                .unwrap();
            assert_eq!(paths, vec![RelativePath::new("stale/child").unwrap()]);
        }
    }

    #[tokio::test]
    async fn retained_rotation_slot_is_not_a_backup_input() {
        let qualification = FixedNamespaceQualification(NamespaceSemantics::BYTE_EXACT);
        let policy = crate::engine::backup::BackupPolicy::in_root(None, ".bak".into());
        let plan = preflight_sync(
            entries(vec![file("report", 2), file("report.bak.bak", 1)]),
            entries(vec![
                file("report", 1),
                file("report.bak", 1),
                file("report.bak.bak", 1),
            ]),
            ComparisonPolicy::default(),
            Some(DeletePolicy {
                limit: crate::engine::delete_plan::DeleteLimit::Count(1),
                force: false,
            }),
            NamespacePreflight::new(&qualification).with_backup(BackupNamespace {
                policy: &policy,
                qualification: &qualification,
                external: None,
                potential_hardlinks: false,
            }),
            |_| true,
        )
        .await
        .unwrap();
        // A hypothetical deletion of report.bak would back up into a live
        // name, but report.bak must instead be retained as the rotation slot.
        assert_eq!(plan.delete_candidates(), 0);
    }

    #[tokio::test]
    async fn backup_cannot_reserve_away_its_own_deletion_input() {
        let qualification = FixedNamespaceQualification(NamespaceSemantics::BYTE_EXACT);
        let policy = crate::engine::backup::BackupPolicy::in_root(None, String::new());
        let result = preflight_sync(
            entries(vec![]),
            entries(vec![file("old", 1)]),
            ComparisonPolicy::default(),
            Some(DeletePolicy {
                limit: crate::engine::delete_plan::DeleteLimit::Unlimited,
                force: false,
            }),
            NamespacePreflight::new(&qualification).with_backup(BackupNamespace {
                policy: &policy,
                qualification: &qualification,
                external: None,
                potential_hardlinks: false,
            }),
            |_| true,
        )
        .await;
        assert!(
            matches!(result, Err(ControllerError::Backend { phase: "backup address", source })
            if matches!(source.downcast_ref::<crate::rooted_fs::RootedFsError>(),
                Some(crate::rooted_fs::RootedFsError::BackupAliasesSource(path)) if path == std::path::Path::new("old")))
        );
    }

    #[tokio::test]
    async fn regular_file_to_symlink_backup_cannot_alias_a_kept_name() {
        let qualification =
            FixedNamespaceQualification(NamespaceSemantics::CASE_AND_NORMALIZATION_FOLDED);
        let policy = crate::engine::backup::BackupPolicy::in_root(None, "~".into());
        let source = Entry::symlink(
            RelativePath::new("foo").unwrap(),
            "target".into(),
            Timestamp::UNIX_EPOCH,
        );
        let result = preflight_sync(
            entries(vec![source]),
            entries(vec![file("foo", 1), file("FOO~", 1)]),
            ComparisonPolicy::default(),
            None,
            NamespacePreflight::new(&qualification).with_backup(BackupNamespace {
                policy: &policy,
                qualification: &qualification,
                external: None,
                potential_hardlinks: false,
            }),
            |_| true,
        )
        .await;
        assert!(matches!(result, Err(ControllerError::Namespace(_))));
    }

    #[tokio::test]
    async fn backup_names_constrain_kept_planned_and_potential_group_names() {
        let qualification =
            FixedNamespaceQualification(NamespaceSemantics::CASE_AND_NORMALIZATION_FOLDED);
        let policy = crate::engine::backup::BackupPolicy::in_root(None, "~".into());
        // -H can publish an unchanged group member for topology repair, but
        // enabling the flag alone cannot turn a single-link file into a member.
        for (changed, hardlinks, grouped, planned_alias, fails) in [
            (true, false, false, false, true),
            (true, false, false, true, true),
            (false, false, true, false, false),
            (false, true, false, false, false),
            (false, true, true, false, true),
        ] {
            let mut source = vec![file("a", if changed { 2 } else { 1 })];
            if grouped {
                let id = crate::engine::domain::EntryIdentity::from_bytes([7; 32]);
                source[0].identity = Some(id);
                source[0].hardlink_group = Some(id);
            }
            let mut destination = vec![file("a", 1)];
            if planned_alias {
                source.push(file("A~", 1));
            } else {
                destination.push(file("A~", 1));
            }
            let namespace = NamespacePreflight::new(&qualification).with_backup(BackupNamespace {
                policy: &policy,
                qualification: &qualification,
                external: None,
                potential_hardlinks: hardlinks,
            });
            let result = preflight_sync(
                entries(source),
                entries(destination),
                ComparisonPolicy::default(),
                None,
                namespace,
                |_| true,
            )
            .await;
            assert_eq!(
                result.is_err(),
                fails,
                "changed={changed} H={hardlinks} grouped={grouped} planned={planned_alias}"
            );
            if fails {
                assert!(matches!(result, Err(ControllerError::Namespace(_))));
            }
        }
    }
}
