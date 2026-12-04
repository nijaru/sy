#![cfg(unix)]

use futures::TryStreamExt;
use std::num::NonZeroUsize;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use sy::endpoint::local_entry_scan::local_entry_stream;
use sy::engine::controller::{preflight_sync, SyncController, SyncPlanExecutor};
use sy::engine::delete_plan::{DeleteAction, DeleteLimit, DeletePolicy};
use sy::engine::domain::{Entry, EntryIdentity, RelativePath, SyncOp};
use sy::engine::executor::SyncExecutor;
use sy::engine::finalize_journal::FinalizeMetadata;
use sy::engine::planner::{ComparisonPolicy, ExecutionPolicy};
use sy::engine::scan::ScanRequest;
use sy::engine::scheduler::{ResourceBudget, Scheduler};
use sy::engine::work::{WorkItem, WorkResult};
use sy::protocol::Operation;
use sy::remote::router::RouterConfig;
use sy::remote::runtime::ClientRemoteSession;

#[derive(Clone, Copy, Debug)]
enum Direction {
    Local,
    Push,
    Pull,
}
#[derive(Clone, Copy, Debug)]
enum Mutation {
    None,
    SourceDirectorySwap,
    DestinationDirectorySwap,
    DestinationSymlink,
}

struct BeforeFinalize<E> {
    inner: E,
    source: PathBuf,
    destination: PathBuf,
    outside: PathBuf,
    mutation: Mutation,
    prepared_parents: Vec<PathBuf>,
}
impl<E: SyncPlanExecutor> SyncPlanExecutor for BeforeFinalize<E> {
    type Action = E::Action;
    type Error = E::Error;
    fn close_mutation_admission(&self) {
        self.inner.close_mutation_admission();
    }
    fn cancel_mutations(&self) {
        self.inner.cancel_mutations();
    }
    async fn prepare_destination_for_create(
        &self,
        create: &sy::engine::domain::RelativePath,
    ) -> Result<(), E::Error> {
        self.inner.prepare_destination_for_create(create).await
    }
    fn lower(
        &self,
        op: SyncOp,
        policy: ExecutionPolicy,
    ) -> Result<Option<WorkItem<E::Action>>, E::Error> {
        self.inner.lower(op, policy)
    }
    fn is_directory_action(&self, action: &E::Action) -> bool {
        self.inner.is_directory_action(action)
    }
    async fn prepare_existing_directory(
        &self,
        source: &Entry,
        path: &RelativePath,
        expected: EntryIdentity,
        allow_narrow: bool,
    ) -> std::result::Result<EntryIdentity, Self::Error> {
        self.inner
            .prepare_existing_directory(source, path, expected, allow_narrow)
            .await
    }
    fn supports_whole_hardlink_groups(&self) -> bool {
        self.inner.supports_whole_hardlink_groups()
    }
    async fn execute_hardlink_group(
        &self,
        group: &mut sy::engine::hardlink_runtime::HardlinkGroupPlan<'_>,
        policy: ExecutionPolicy,
    ) -> Result<Option<()>, E::Error> {
        for parent in &self.prepared_parents {
            assert!(
                parent.is_dir(),
                "group work preceded preparation of {parent:?}"
            );
        }
        self.inner.execute_hardlink_group(group, policy).await
    }
    async fn execute(&self, item: WorkItem<E::Action>) -> Result<WorkResult, E::Error> {
        if !self.inner.is_directory_action(item.action()) {
            for parent in &self.prepared_parents {
                assert!(
                    parent.is_dir(),
                    "leaf work preceded preparation of {parent:?}"
                );
            }
        }
        self.inner.execute(item).await
    }
    async fn execute_delete(
        &self,
        action: DeleteAction,
    ) -> Result<sy::engine::domain::RemovalOutcome, E::Error> {
        self.inner.execute_delete(action).await
    }
    async fn execute_finalize(&self, metadata: FinalizeMetadata) -> Result<(), E::Error> {
        if metadata.path.as_path() == Path::new("dir") {
            let root = if matches!(self.mutation, Mutation::SourceDirectorySwap) {
                &self.source
            } else {
                &self.destination
            };
            if !matches!(self.mutation, Mutation::None) {
                std::fs::rename(root.join("dir"), root.join("held-dir")).unwrap();
                if matches!(self.mutation, Mutation::DestinationSymlink) {
                    std::os::unix::fs::symlink(&self.outside, root.join("dir")).unwrap();
                } else {
                    std::fs::create_dir(root.join("dir")).unwrap();
                    std::fs::set_permissions(
                        root.join("dir"),
                        std::fs::Permissions::from_mode(0o755),
                    )
                    .unwrap();
                }
            }
        }
        self.inner.execute_finalize(metadata).await
    }
    async fn finish_deferred_source_removals(&self) -> Result<(), E::Error> {
        self.inner.finish_deferred_source_removals().await
    }
    async fn close_source_removals(&self) -> Result<u64, E::Error> {
        self.inner.close_source_removals().await
    }
    async fn remove_unchanged_source(
        &self,
        source: &Entry,
        destination: &Entry,
        policy: ExecutionPolicy,
    ) -> Result<(), E::Error> {
        self.inner
            .remove_unchanged_source(source, destination, policy)
            .await
    }
}

async fn qualify_push_directories(client: &ClientRemoteSession, paths: &[&str]) {
    use sy::engine::namespace::NamespaceParent;
    let namespace = client
        .request_handle()
        .begin_namespace_qualification()
        .await
        .unwrap();
    namespace.qualify(NamespaceParent::Root).await.unwrap();
    for path in paths {
        namespace
            .qualify(NamespaceParent::Directory(
                sy::engine::domain::RelativePath::new(*path).unwrap(),
            ))
            .await
            .unwrap();
    }
    namespace.seal().await.unwrap();
}

fn mode(path: &Path) -> u32 {
    std::fs::metadata(path).unwrap().permissions().mode() & 0o7777
}
fn xattr_name() -> &'static str {
    if cfg!(target_os = "linux") {
        "user.sy-directory"
    } else {
        "sy-directory"
    }
}

#[tokio::test]
async fn directory_finalization_captures_actual_source_metadata_not_scan_scalars() {
    for direction in [Direction::Local, Direction::Push, Direction::Pull] {
        for existing in [false, true] {
            run_case(
                direction,
                existing,
                Mutation::None,
                ComparisonPolicy {
                    preserve_permissions: true,
                    preserve_times: true,
                    ..Default::default()
                },
                false,
                false,
                true,
            )
            .await;
        }
    }
}

async fn run_case(
    direction: Direction,
    existing: bool,
    mutation: Mutation,
    policy: ComparisonPolicy,
    acl: bool,
    flags: bool,
    poison_scan: bool,
) {
    let source = tempfile::tempdir().unwrap();
    let destination = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    std::fs::create_dir(source.path().join("dir")).unwrap();
    std::fs::write(source.path().join("dir/child"), b"child content").unwrap();
    std::fs::set_permissions(
        source.path().join("dir"),
        std::fs::Permissions::from_mode(0o750),
    )
    .unwrap();
    filetime::set_file_mtime(
        source.path().join("dir"),
        filetime::FileTime::from_unix_time(1_600_000_000, 123),
    )
    .unwrap();
    xattr::set(source.path().join("dir"), xattr_name(), b"source-directory").unwrap();
    let skipped = existing && (policy.ignore_existing || policy.update_only);
    if existing {
        std::fs::create_dir(destination.path().join("dir")).unwrap();
        std::fs::write(destination.path().join("dir/obsolete"), b"delete me").unwrap();
        std::fs::set_permissions(
            destination.path().join("dir"),
            std::fs::Permissions::from_mode(if skipped { 0o700 } else { 0o755 }),
        )
        .unwrap();
        filetime::set_file_mtime(
            destination.path().join("dir"),
            filetime::FileTime::from_unix_time(1_700_000_000, 456),
        )
        .unwrap();
        xattr::set(
            destination.path().join("dir"),
            xattr_name(),
            b"destination-directory",
        )
        .unwrap();
    }
    std::fs::write(outside.path().join("sentinel"), b"outside untouched").unwrap();
    let outside_mode = mode(outside.path());
    #[cfg(all(target_os = "linux", feature = "acl"))]
    if acl {
        let dir = source.path().join("dir");
        assert!(std::process::Command::new("setfacl")
            .args([
                "-m",
                "u:12345:rwx,m::r-x,d:u::rwx,d:g::r-x,d:o::---,d:u:12345:rwx,d:m::r-x"
            ])
            .arg(&dir)
            .status()
            .unwrap()
            .success());
        // New destination directories inherit a different ACL. Final replay
        // must replace it, including defaults, without losing the mode mask.
        let target = if existing {
            destination.path().join("dir")
        } else {
            destination.path().to_path_buf()
        };
        assert!(std::process::Command::new("setfacl")
            .args(["-m", "d:u::rwx,d:g::rwx,d:o::---,d:u:12346:rwx,d:m::rwx"])
            .arg(target)
            .status()
            .unwrap()
            .success());
    }
    #[cfg(target_os = "macos")]
    if flags {
        // SAFETY: path is a live NUL-terminated directory name.
        let path = std::ffi::CString::new(source.path().join("dir").as_os_str().as_encoded_bytes())
            .unwrap();
        assert_eq!(
            unsafe { libc::chflags(path.as_ptr(), libc::UF_IMMUTABLE) },
            0
        );
    }
    let mut request = ScanRequest::default();
    request.metadata.unix_mode = true;
    let authority = sy::endpoint::source_root::SourceRoot::open(source.path().to_path_buf())
        .await
        .unwrap();
    let mut source_entries = authority
        .entries(request)
        .try_collect::<Vec<_>>()
        .await
        .unwrap();
    let destination_entries = local_entry_stream(destination.path().to_path_buf(), request)
        .try_collect::<Vec<_>>()
        .await
        .unwrap();
    let stream = |entries: Vec<Entry>| -> sy::engine::reconcile::EntryStream {
        sy::engine::reconcile::EntryStream::new(futures::stream::iter(entries.into_iter().map(Ok)))
    };
    let rooted = sy::rooted_fs::RootedFs::open(destination.path().into())
        .await
        .unwrap();
    let (_rooted, namespace) = rooted.with_namespace_qualification().await.unwrap();
    if poison_scan {
        for entry in &mut source_entries {
            if entry.is_directory() {
                entry.unix_mode = Some(0o777);
                entry.modified = sy::engine::domain::Timestamp::new(1, 0).unwrap();
            }
        }
    }
    let plan = preflight_sync(
        stream(source_entries),
        stream(destination_entries),
        policy,
        Some(DeletePolicy {
            limit: DeleteLimit::Percentage(100),
            force: false,
        }),
        sy::engine::namespace::NamespacePreflight::new(&namespace),
        |_| true,
    )
    .await
    .unwrap();
    let scheduler = Scheduler::new(ResourceBudget::default()).unwrap();
    let wrap = |inner| BeforeFinalize {
        inner,
        source: source.path().to_path_buf(),
        destination: destination.path().to_path_buf(),
        outside: outside.path().to_path_buf(),
        mutation,
        prepared_parents: Vec::new(),
    };
    let result = match direction {
        Direction::Local => {
            SyncController::new(
                wrap(
                    SyncExecutor::new(
                        sy::endpoint::execution::EndpointPair::Local {
                            source: authority,
                            destination: (sy::endpoint::local::LocalEndpoint::new(
                                destination.path().to_path_buf(),
                            ))
                            .into(),
                        },
                        scheduler,
                    )
                    .with_xattrs(true)
                    .with_acls(acl)
                    .with_bsd_flags(flags),
                ),
                NonZeroUsize::new(2).unwrap(),
            )
            .execute(plan)
            .await
        }
        Direction::Push | Direction::Pull => {
            let (client_io, server_io) = tokio::io::duplex(64 * 1024);
            let (cr, cw) = tokio::io::split(client_io);
            let (sr, sw) = tokio::io::split(server_io);
            let server = tokio::spawn(sy::remote::serve::serve_transport(
                sr,
                sw,
                RouterConfig::default(),
            ));
            let (operation, root) = if matches!(direction, Direction::Push) {
                (Operation::Push, destination.path())
            } else {
                (Operation::Pull, source.path())
            };
            let client = ClientRemoteSession::connect(
                cr,
                cw,
                match operation {
                    sy::protocol::Operation::Pull => sy::remote::operand::SessionQuery::Source {
                        path: root,
                        contents: true,
                        intent: Default::default(),
                    },
                    operation => sy::remote::operand::SessionQuery::Destination {
                        assume_exclusive_destination: false,
                        path: root,
                        source: sy::rooted_fs::operand::SourceShape::Directory { basename: None },
                        preview: operation == sy::protocol::Operation::PreviewPush,
                        intent: Default::default(),
                    },
                },
                RouterConfig::default(),
            )
            .await
            .unwrap();
            if matches!(direction, Direction::Push) {
                qualify_push_directories(&client, &["dir"]).await;
            }
            if matches!(direction, Direction::Pull) {
                // PULL originals belong to the serving session, not the local
                // fixture scan used to build the direction-neutral plan.
                client
                    .request_handle()
                    .scan(request)
                    .await
                    .unwrap()
                    .try_collect::<Vec<_>>()
                    .await
                    .unwrap();
            }
            let result = if matches!(direction, Direction::Push) {
                let executor = SyncExecutor::new(
                    sy::endpoint::execution::EndpointPair::Push {
                        source: authority,
                        destination: client.request_handle(),
                    },
                    scheduler,
                )
                .with_xattrs(true)
                .with_acls(acl)
                .with_bsd_flags(flags);
                SyncController::new(
                    BeforeFinalize {
                        inner: executor,
                        source: source.path().to_path_buf(),
                        destination: destination.path().to_path_buf(),
                        outside: outside.path().to_path_buf(),
                        mutation,
                        prepared_parents: Vec::new(),
                    },
                    NonZeroUsize::new(2).unwrap(),
                )
                .execute(plan)
                .await
            } else {
                let executor = SyncExecutor::new(
                    sy::endpoint::execution::EndpointPair::Pull {
                        source: client.request_handle(),
                        destination: (destination.path().to_path_buf()).into(),
                    },
                    scheduler,
                )
                .with_xattrs(true)
                .with_acls(acl)
                .with_bsd_flags(flags);
                SyncController::new(
                    BeforeFinalize {
                        inner: executor,
                        source: source.path().to_path_buf(),
                        destination: destination.path().to_path_buf(),
                        outside: outside.path().to_path_buf(),
                        mutation,
                        prepared_parents: Vec::new(),
                    },
                    NonZeroUsize::new(2).unwrap(),
                )
                .execute(plan)
                .await
            };
            server.abort();
            let _ = server.await;
            result
        }
    };
    assert_eq!(
        result.is_ok(),
        matches!(mutation, Mutation::None),
        "{direction:?}/{existing}/{mutation:?}: {result:?}"
    );
    assert_eq!(mode(outside.path()), outside_mode);
    assert_eq!(
        std::fs::read(outside.path().join("sentinel")).unwrap(),
        b"outside untouched"
    );
    let published = if matches!(
        mutation,
        Mutation::DestinationDirectorySwap | Mutation::DestinationSymlink
    ) {
        destination.path().join("held-dir")
    } else {
        destination.path().join("dir")
    };
    assert_eq!(
        std::fs::read(published.join("child")).unwrap(),
        b"child content"
    );
    assert!(!published.join("obsolete").exists());
    if matches!(mutation, Mutation::None) {
        assert_eq!(
            mode(&published),
            if policy.preserve_permissions {
                if skipped {
                    0o700
                } else {
                    0o750
                }
            } else {
                0o755
            }
        );
        assert_eq!(
            xattr::get(&published, xattr_name()).unwrap().unwrap(),
            if skipped {
                b"destination-directory".as_slice()
            } else {
                b"source-directory".as_slice()
            }
        );
        if policy.preserve_times {
            let modified = filetime::FileTime::from_last_modification_time(
                &std::fs::metadata(&published).unwrap(),
            );
            assert_eq!(
                (modified.unix_seconds(), modified.nanoseconds()),
                if skipped {
                    (1_700_000_000, 456)
                } else {
                    (1_600_000_000, 123)
                }
            );
        }
        #[cfg(target_os = "macos")]
        if flags {
            use std::os::macos::fs::MetadataExt;
            assert_ne!(
                std::fs::metadata(&published).unwrap().st_flags() & libc::UF_IMMUTABLE,
                0
            );
        }
        #[cfg(all(target_os = "linux", feature = "acl"))]
        if acl {
            let entries = exacl::getfacl(&published, None).unwrap();
            assert!(entries
                .iter()
                .any(|entry| entry.flags.contains(exacl::Flag::DEFAULT)));
            assert!(entries.iter().any(|entry| entry.name == "12345"));
            assert!(!entries.iter().any(|entry| entry.name == "12346"));
            let mask = entries
                .iter()
                .find(|entry| {
                    entry.kind == exacl::AclEntryKind::Mask
                        && !entry.flags.contains(exacl::Flag::DEFAULT)
                })
                .unwrap();
            assert_eq!(mask.perms, exacl::Perm::READ | exacl::Perm::EXECUTE);
        }
    } else {
        assert!(result
            .unwrap_err()
            .to_string()
            .contains("committed directory finalization"));
        if matches!(mutation, Mutation::DestinationDirectorySwap) {
            assert_eq!(mode(&destination.path().join("dir")), 0o755);
        }
    }
    #[cfg(target_os = "macos")]
    if flags {
        for path in [source.path().join("dir"), published] {
            let path = std::ffi::CString::new(path.as_os_str().as_encoded_bytes()).unwrap();
            // SAFETY: path is live and NUL-terminated; clear fixture flags for cleanup.
            assert_eq!(unsafe { libc::chflags(path.as_ptr(), 0) }, 0);
        }
    }
}

#[tokio::test]
async fn interleaved_hardlink_parents_are_prepared_before_leaves_and_finalized_last() {
    use std::os::unix::fs::MetadataExt;

    let source = tempfile::tempdir().unwrap();
    let destination = tempfile::tempdir().unwrap();
    for parent in ["a", "z", "z/inner"] {
        std::fs::create_dir(source.path().join(parent)).unwrap();
    }
    for (name, bytes) in [("one", b"first".as_slice()), ("two", b"second".as_slice())] {
        std::fs::write(source.path().join("a").join(name), bytes).unwrap();
        std::fs::hard_link(
            source.path().join("a").join(name),
            source.path().join("z/inner").join(name),
        )
        .unwrap();
    }
    for parent in ["a", "z", "z/inner"] {
        std::fs::set_permissions(
            source.path().join(parent),
            std::fs::Permissions::from_mode(0o750),
        )
        .unwrap();
        filetime::set_file_mtime(
            source.path().join(parent),
            filetime::FileTime::from_unix_time(1_600_000_000, 123),
        )
        .unwrap();
    }
    let authority = sy::endpoint::source_root::SourceRoot::open(source.path().into())
        .await
        .unwrap();
    let mut request = ScanRequest::default();
    request.metadata.unix_mode = true;
    request.metadata.hardlink_group = true;
    let rooted = sy::rooted_fs::RootedFs::open(destination.path().into())
        .await
        .unwrap();
    let (_rooted, namespace) = rooted.with_namespace_qualification().await.unwrap();
    let mut plan = preflight_sync(
        authority.entries(request),
        local_entry_stream(destination.path().into(), request),
        ComparisonPolicy {
            preserve_permissions: true,
            preserve_times: true,
            ..Default::default()
        },
        None,
        sy::engine::namespace::NamespacePreflight::new(&namespace),
        |_| true,
    )
    .await
    .unwrap();
    plan.seal_hardlink_membership().await.unwrap();
    let summary = SyncController::new(
        BeforeFinalize {
            inner: SyncExecutor::new(
                sy::endpoint::execution::EndpointPair::Local {
                    source: authority,
                    destination: (sy::endpoint::local::LocalEndpoint::new(
                        destination.path().into(),
                    ))
                    .into(),
                },
                Scheduler::new(ResourceBudget::default()).unwrap(),
            )
            .with_hardlinks(true),
            source: source.path().into(),
            destination: destination.path().into(),
            outside: destination.path().into(),
            mutation: Mutation::None,
            prepared_parents: vec![
                destination.path().join("a"),
                destination.path().join("z/inner"),
            ],
        },
        NonZeroUsize::new(1).unwrap(),
    )
    .execute(plan)
    .await
    .unwrap();
    assert_eq!(
        (summary.planned_operations, summary.main_operations),
        (7, 7)
    );
    assert_eq!((summary.dirs_created, summary.finalized_metadata), (3, 3));
    assert_eq!((summary.files_created, summary.literal_bytes), (4, 11));
    for parent in ["a", "z", "z/inner"] {
        let path = destination.path().join(parent);
        assert_eq!(mode(&path), 0o750);
        let modified =
            filetime::FileTime::from_last_modification_time(&std::fs::metadata(path).unwrap());
        assert_eq!(
            (modified.unix_seconds(), modified.nanoseconds()),
            (1_600_000_000, 123)
        );
    }
    for name in ["one", "two"] {
        let first = std::fs::metadata(destination.path().join("a").join(name)).unwrap();
        let second = std::fs::metadata(destination.path().join("z/inner").join(name)).unwrap();
        assert_eq!((first.dev(), first.ino()), (second.dev(), second.ino()));
        assert_eq!(first.nlink(), 2);
        assert_eq!(
            std::fs::read(destination.path().join("a").join(name)).unwrap(),
            std::fs::read(source.path().join("a").join(name)).unwrap(),
        );
    }
}

#[tokio::test]
async fn directory_finalization_refuses_destination_substitutions() {
    for direction in [Direction::Local, Direction::Push, Direction::Pull] {
        for existing in [false, true] {
            for mutation in [
                Mutation::None,
                Mutation::DestinationDirectorySwap,
                Mutation::DestinationSymlink,
            ] {
                run_case(
                    direction,
                    existing,
                    mutation,
                    ComparisonPolicy {
                        preserve_permissions: true,
                        preserve_times: true,
                        ..Default::default()
                    },
                    false,
                    false,
                    false,
                )
                .await;
            }
        }
    }
}
#[tokio::test]
async fn source_directory_swap_is_refused_before_required_final_preservation() {
    for direction in [Direction::Local, Direction::Push, Direction::Pull] {
        for existing in [false, true] {
            run_case(
                direction,
                existing,
                Mutation::SourceDirectorySwap,
                ComparisonPolicy {
                    preserve_permissions: true,
                    preserve_times: true,
                    ..Default::default()
                },
                false,
                false,
                false,
            )
            .await;
        }
    }
}

#[tokio::test]
async fn existing_directory_optional_preservation_is_not_lost_without_mode_or_time_changes() {
    for direction in [Direction::Local, Direction::Push, Direction::Pull] {
        run_case(
            direction,
            true,
            Mutation::None,
            ComparisonPolicy::default(),
            false,
            false,
            false,
        )
        .await;
    }
}
#[tokio::test]
async fn skipped_directory_policy_restores_destination_not_source_metadata() {
    for direction in [Direction::Local, Direction::Push, Direction::Pull] {
        for update in [false, true] {
            run_case(
                direction,
                true,
                Mutation::None,
                ComparisonPolicy {
                    ignore_existing: !update,
                    update_only: update,
                    preserve_permissions: true,
                    preserve_times: true,
                    ..Default::default()
                },
                false,
                false,
                false,
            )
            .await;
        }
    }
}
/// Child publication or strong parity is not removal authority until the
/// containing directory's required finalization succeeds.
#[tokio::test]
async fn failed_parent_finalization_retains_published_and_unchanged_sources() {
    for direction in [Direction::Local, Direction::Push] {
        for (unchanged, symlink) in [(false, false), (true, false), (false, true)] {
            let source = tempfile::tempdir().unwrap();
            let destination = tempfile::tempdir().unwrap();
            let outside = tempfile::tempdir().unwrap();
            for root in [source.path(), destination.path()] {
                std::fs::create_dir(root.join("dir")).unwrap();
            }
            std::fs::set_permissions(
                source.path().join("dir"),
                std::fs::Permissions::from_mode(0o750),
            )
            .unwrap();
            let child = source.path().join("dir/child");
            if symlink {
                std::os::unix::fs::symlink("target", &child).unwrap();
            } else {
                std::fs::write(&child, b"verified child").unwrap();
            }
            if unchanged {
                let old = destination.path().join("dir/child");
                std::fs::copy(&child, &old).unwrap();
                filetime::set_file_mtime(
                    &old,
                    filetime::FileTime::from_last_modification_time(
                        &std::fs::metadata(&child).unwrap(),
                    ),
                )
                .unwrap();
            }
            let authority =
                sy::endpoint::source_root::SourceRoot::open(source.path().to_path_buf())
                    .await
                    .unwrap();
            let mut request = ScanRequest::default();
            request.metadata.unix_mode = true;
            let source_entries = authority
                .entries(request)
                .try_collect::<Vec<_>>()
                .await
                .unwrap();
            let destination_entries = local_entry_stream(destination.path().to_path_buf(), request)
                .try_collect::<Vec<_>>()
                .await
                .unwrap();
            let stream = |entries: Vec<Entry>| {
                sy::engine::reconcile::EntryStream::new(futures::stream::iter(
                    entries.into_iter().map(Ok),
                ))
            };
            let rooted = sy::rooted_fs::RootedFs::open(destination.path().into())
                .await
                .unwrap();
            let (_rooted, namespace) = rooted.with_namespace_qualification().await.unwrap();
            let plan = preflight_sync(
                stream(source_entries),
                stream(destination_entries),
                ComparisonPolicy {
                    preserve_permissions: true,
                    ..Default::default()
                },
                None,
                sy::engine::namespace::NamespacePreflight::new(&namespace),
                |_| true,
            )
            .await
            .unwrap();
            let scheduler = Scheduler::new(ResourceBudget::default()).unwrap();
            let wrap = |inner| BeforeFinalize {
                inner,
                source: source.path().to_path_buf(),
                destination: destination.path().to_path_buf(),
                outside: outside.path().to_path_buf(),
                mutation: Mutation::DestinationDirectorySwap,
                prepared_parents: Vec::new(),
            };
            let result = match direction {
                Direction::Local => {
                    SyncController::new(
                        wrap(
                            SyncExecutor::new(
                                sy::endpoint::execution::EndpointPair::Local {
                                    source: authority,
                                    destination: (sy::endpoint::local::LocalEndpoint::new(
                                        destination.path().to_path_buf(),
                                    ))
                                    .into(),
                                },
                                scheduler,
                            )
                            .with_remove_source_files(true)
                            .unwrap(),
                        ),
                        NonZeroUsize::new(2).unwrap(),
                    )
                    .execute(plan)
                    .await
                }
                Direction::Push => {
                    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
                    let (cr, cw) = tokio::io::split(client_io);
                    let (sr, sw) = tokio::io::split(server_io);
                    let server = tokio::spawn(sy::remote::serve::serve_transport(
                        sr,
                        sw,
                        RouterConfig::default(),
                    ));
                    let client = ClientRemoteSession::connect(
                        cr,
                        cw,
                        sy::remote::operand::SessionQuery::Destination {
                            assume_exclusive_destination: false,
                            path: destination.path(),
                            source: sy::rooted_fs::operand::SourceShape::Directory {
                                basename: None,
                            },
                            preview: false,
                            intent: Default::default(),
                        },
                        RouterConfig::default(),
                    )
                    .await
                    .unwrap();
                    qualify_push_directories(&client, &["dir"]).await;
                    let executor = SyncExecutor::new(
                        sy::endpoint::execution::EndpointPair::Push {
                            source: authority,
                            destination: client.request_handle(),
                        },
                        scheduler,
                    )
                    .with_remove_source_files(true)
                    .unwrap();
                    let result = SyncController::new(
                        BeforeFinalize {
                            inner: executor,
                            source: source.path().to_path_buf(),
                            destination: destination.path().to_path_buf(),
                            outside: outside.path().to_path_buf(),
                            mutation: Mutation::DestinationDirectorySwap,
                            prepared_parents: Vec::new(),
                        },
                        NonZeroUsize::new(2).unwrap(),
                    )
                    .execute(plan)
                    .await;
                    server.abort();
                    let _ = server.await;
                    result
                }
                Direction::Pull => unreachable!(),
            };
            assert!(result.is_err(), "{direction:?}/{unchanged}/{symlink}");
            assert!(
                child.symlink_metadata().is_ok(),
                "source removal preceded parent finalization: {direction:?}/{unchanged}/{symlink}"
            );
            let published = destination.path().join("held-dir/child");
            if symlink {
                assert_eq!(std::fs::read_link(&published).unwrap(), Path::new("target"));
                assert_eq!(std::fs::read_link(&child).unwrap(), Path::new("target"));
            } else {
                assert_eq!(std::fs::read(&published).unwrap(), b"verified child");
                assert_eq!(
                    std::fs::read(&child).unwrap(),
                    b"verified child",
                    "source removal preceded parent finalization: {direction:?}/{unchanged}"
                );
            }
        }
    }
}

#[cfg(all(target_os = "linux", feature = "acl"))]
#[tokio::test]
async fn directory_default_and_inherited_acls_preserve_requested_mode_mask() {
    for direction in [Direction::Local, Direction::Push, Direction::Pull] {
        for existing in [false, true] {
            run_case(
                direction,
                existing,
                Mutation::None,
                ComparisonPolicy {
                    preserve_permissions: true,
                    ..Default::default()
                },
                true,
                false,
                false,
            )
            .await;
        }
    }
}
#[cfg(target_os = "macos")]
#[tokio::test]
async fn immutable_directory_flags_follow_child_work_and_deletion() {
    for direction in [Direction::Local, Direction::Push, Direction::Pull] {
        for existing in [false, true] {
            run_case(
                direction,
                existing,
                Mutation::None,
                ComparisonPolicy {
                    preserve_permissions: true,
                    ..Default::default()
                },
                false,
                true,
                false,
            )
            .await;
        }
    }
}
