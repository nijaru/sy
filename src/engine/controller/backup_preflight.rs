use super::*;
use crate::engine::backup::BackupAddress;
use crate::engine::namespace::{NamespaceCollisionDetector, NamespacePreflight};
use futures::StreamExt;

struct Declarations<'a> {
    preflight: &'a NamespacePreflight<'a>,
    main: NamespaceCollisionDetector,
    retained_backups: crate::engine::delete_plan::BackupRetention,
    deletion_enabled: bool,
    external: Option<(
        NamespaceCollisionDetector,
        crate::rooted_fs::DestinationNamespace,
    )>,
}
impl Declarations<'_> {
    fn address(&self, path: &RelativePath) -> Result<Option<BackupAddress>> {
        let Some(backup) = &self.preflight.backup else {
            return Ok(None);
        };
        let address = backup
            .policy
            .destination(path)
            .map_err(|error| ControllerError::backend("backup address", error))?;
        if matches!(&address, BackupAddress::Main(output) if output == path) {
            return Err(ControllerError::backend(
                "backup address",
                crate::rooted_fs::RootedFsError::BackupAliasesSource(path.as_path().to_path_buf()),
            ));
        }
        Ok(Some(address))
    }

    async fn retain(&mut self, address: &BackupAddress) -> Result<()> {
        if !self.deletion_enabled {
            return Ok(());
        }
        if let BackupAddress::Main(output) = address {
            self.retained_backups
                .record(output.clone())
                .await
                .map_err(DeletePlanError::from)?;
        }
        Ok(())
    }

    async fn validate_output(&mut self, address: BackupAddress) -> Result<()> {
        let backup = self.preflight.backup.as_ref().expect("declared backup");
        match address {
            BackupAddress::Main(output) => {
                self.main.record(&output, backup.qualification).await?;
                self.main.record_backup_claim(&output).await?;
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
                    let (qualification, mut entries) = root
                        .prepare()
                        .await
                        .map_err(|error| ControllerError::backend("backup root", error))?;
                    let mut detector = NamespaceCollisionDetector::new();
                    let result = async {
                        while let Some(entry) = entries.next().await {
                            let entry = entry.map_err(|error| ControllerError::Backend {
                                phase: "backup scan",
                                source: error,
                            })?;
                            detector.record(&entry.path, &qualification).await?;
                        }
                        Ok::<_, ControllerError>(())
                    }
                    .await;
                    let drained = entries.close().await;
                    result?;
                    drained.map_err(|error| ControllerError::Backend {
                        phase: "backup scan drain",
                        source: error,
                    })?;
                    self.external = Some((detector, qualification));
                }
                let (detector, qualification) = self.external.as_mut().ok_or_else(|| {
                    ControllerError::backend(
                        "backup namespace",
                        std::io::Error::other("missing prepared backup namespace"),
                    )
                })?;
                detector.record(&path, qualification).await?;
                qualification.validate_backup_address(path).await?;
            }
        }
        Ok(())
    }
}

pub(super) async fn complete(
    mut plan: SyncPlan,
    detector: NamespaceCollisionDetector,
    preflight: &NamespacePreflight<'_>,
) -> Result<SyncPlan> {
    let mut declarations = tokio::sync::Mutex::new(Declarations {
        preflight,
        main: detector,
        retained_backups: crate::engine::delete_plan::BackupRetention::default(),
        deletion_enabled: plan.delete.is_some(),
        external: None,
    });
    if preflight.backup.is_some() {
        plan.validate_operations(|operation| {
            let declarations = &declarations;
            async move {
                let candidate = match operation {
                    SyncOp::Update { destination, .. } | SyncOp::Replace { destination, .. }
                        if destination.is_file() =>
                    {
                        Some(destination.path)
                    }
                    SyncOp::Metadata {
                        source,
                        destination,
                    }
                    | SyncOp::Unchanged {
                        source,
                        destination,
                        ..
                    } if source.is_file()
                        && destination.is_file()
                        && preflight
                            .backup
                            .as_ref()
                            .is_some_and(|backup| backup.potential_hardlinks) =>
                    {
                        Some(destination.path)
                    }
                    _ => None,
                };
                if let Some(path) = candidate {
                    let mut declarations = declarations.lock().await;
                    if let Some(address) = declarations.address(&path)? {
                        declarations.retain(&address).await?;
                        declarations.validate_output(address).await?;
                    }
                }
                Ok(())
            }
        })
        .await?;
        if let Some(delete) = &mut plan.delete {
            delete
                .validate_actions(|action| {
                    let declarations = &declarations;
                    async move {
                        if action.kind == crate::engine::domain::EntryKind::File {
                            let mut declarations = declarations.lock().await;
                            if let Some(address) = declarations.address(&action.path)? {
                                declarations.retain(&address).await?;
                            }
                        }
                        Ok::<_, ControllerError>(())
                    }
                })
                .await?;
        }
    }
    if let Some(delete) = &mut plan.delete {
        delete
            .retain_backups(std::mem::take(&mut declarations.get_mut().retained_backups))
            .await?;
        // A slot retained for rotation is not a deletion input. Only check
        // native spellings and claim outputs of actions that can execute.
        if preflight.backup.is_some() {
            delete
                .validate_actions(|action| {
                    let declarations = &declarations;
                    async move {
                        if action.kind == crate::engine::domain::EntryKind::File {
                            let mut declarations = declarations.lock().await;
                            if let Some(address) = declarations.address(&action.path)? {
                                declarations.validate_output(address).await?;
                            }
                        }
                        Ok::<_, ControllerError>(())
                    }
                })
                .await?;
        }
        delete.enforce_policy()?;
    }
    let declarations = declarations.into_inner();
    declarations.main.finish().await?;
    if let Some((detector, qualification)) = declarations.external {
        detector.finish().await?;
        // All collision proofs must complete before either native owner seals.
        preflight.destination.seal().await?;
        qualification.seal().await?;
    } else {
        preflight.destination.seal().await?;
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
        // Ordinary unchanged work does not reserve a backup; -H may publish
        // that same member for topology repair and must reserve its old bytes.
        for (changed, hardlinks, planned_alias, fails) in [
            (true, false, false, true),
            (true, false, true, true),
            (false, false, false, false),
            (false, true, false, true),
        ] {
            let mut source = vec![file("a", if changed { 2 } else { 1 })];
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
                "changed={changed} H={hardlinks} planned={planned_alias}"
            );
            if fails {
                assert!(matches!(result, Err(ControllerError::Namespace(_))));
            }
        }
    }
}
