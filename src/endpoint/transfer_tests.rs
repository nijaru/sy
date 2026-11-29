use super::*;
use crate::endpoint::local::LocalEndpoint;
use crate::endpoint::local_identity::metadata_identity;
use std::os::unix::fs::PermissionsExt;
use std::sync::Arc;
use sy::engine::domain::EntryKind;

#[test]
fn incompatible_open_input_identity_cuts_off_its_source_owner() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("file");
    std::fs::write(&path, b"original").unwrap();
    let rooted =
        crate::rooted_fs::RootedFs::open_blocking_for_worker(directory.path().into()).unwrap();
    crate::rooted_fs::test_source::scan_blocking(&rooted);
    let relative = RelativePath::new("file").unwrap();
    let (_, expected) = rooted.path_identity_blocking(&relative).unwrap().unwrap();
    let file = std::fs::File::open(&path).unwrap();
    std::fs::write(&path, b"changed and longer").unwrap();
    assert!(matches!(
        verify_open_source_identity(&file, Some(expected), &relative, Some(&rooted)),
        Err(SyncError::SourceChanged { .. })
    ));
    assert!(matches!(
        rooted.validate_source_path_blocking(&relative),
        Err(crate::rooted_fs::RootedFsError::SourceRaceCutoff)
    ));
    assert_eq!(std::fs::read(path).unwrap(), b"changed and longer");
}

const NAME: &str = "file";

fn identity_of(path: &Path) -> EntryIdentity {
    let metadata = std::fs::symlink_metadata(path).unwrap();
    metadata_identity(&metadata, EntryKind::File).unwrap()
}

fn source_identity_of(path: &Path) -> EntryIdentity {
    let metadata = std::fs::symlink_metadata(path).unwrap();
    crate::endpoint::source_identity::metadata_identity(&metadata, EntryKind::File).unwrap()
}

struct Fixture {
    source_root: tempfile::TempDir,
    dest_root: tempfile::TempDir,
}

#[cfg(feature = "acl")]
struct ReplacePathDuringCapture {
    inner: LocalEndpoint,
    root: PathBuf,
    replacement_acl: String,
}

#[cfg(feature = "acl")]
#[async_trait::async_trait]
impl Endpoint for ReplacePathDuringCapture {
    fn endpoint_type(&self) -> crate::endpoint::EndpointType {
        self.inner.endpoint_type()
    }

    fn capabilities(&self) -> &crate::endpoint::Capabilities {
        self.inner.capabilities()
    }

    fn root(&self) -> &Path {
        self.inner.root()
    }

    fn native_path(&self, path: &Path) -> Option<PathBuf> {
        self.inner.native_path(path)
    }

    async fn open_native_file(&self, path: &Path) -> Result<Option<NativeSource>> {
        self.inner.open_native_file(path).await
    }

    async fn capture_file(
        &self,
        path: &Path,
        follow_symlinks: bool,
        request: super::super::source_capture::CaptureRequest,
    ) -> Result<super::super::source_capture::SourceCapture> {
        assert!(!follow_symlinks);
        let input = self.inner.open_native_file(path).await?.unwrap();
        let visible = self.root.join(path);
        let displaced = self.root.join("held-source");
        std::fs::rename(&visible, &displaced)?;
        std::fs::write(&visible, b"replacement bytes")?;
        xattr::set(&visible, "user.sy-transfer", b"replacement")?;
        if request.preservation.acl {
            LocalEndpoint::new(self.root.clone())
                .write_acl(path, &self.replacement_acl)
                .await?;
        }
        tokio::task::spawn_blocking(move || {
            super::super::source_capture::SourceCapture::capture_blocking(input, request)
        })
        .await
        .unwrap()
    }

    async fn exists(&self, path: &Path) -> Result<bool> {
        self.inner.exists(path).await
    }

    async fn metadata(&self, path: &Path) -> Result<FileMetadata> {
        self.inner.metadata(path).await
    }

    async fn remove(&self, path: &Path, recursive: bool) -> Result<()> {
        self.inner.remove(path, recursive).await
    }

    async fn create_dir_all(&self, path: &Path) -> Result<()> {
        self.inner.create_dir_all(path).await
    }

    async fn replace_symlink(
        &self,
        target: &Path,
        dest: &Path,
        expected: ExpectedDestination,
        modified: Option<crate::engine::domain::Timestamp>,
    ) -> Result<()> {
        self.inner
            .replace_symlink(target, dest, expected, modified)
            .await
    }

    async fn create_hardlink(&self, source: &Path, dest: &Path) -> Result<()> {
        self.inner.create_hardlink(source, dest).await
    }
}

/// Metadata and an optional local path cannot replace actual capture.
struct MetadataOnlyEndpoint {
    inner: LocalEndpoint,
    expose_native_path: bool,
}

#[async_trait::async_trait]
impl Endpoint for MetadataOnlyEndpoint {
    fn endpoint_type(&self) -> crate::endpoint::EndpointType {
        self.inner.endpoint_type()
    }

    fn capabilities(&self) -> &crate::endpoint::Capabilities {
        self.inner.capabilities()
    }

    fn root(&self) -> &Path {
        self.inner.root()
    }

    fn native_path(&self, path: &Path) -> Option<PathBuf> {
        self.expose_native_path
            .then(|| self.inner.root().join(path))
    }

    async fn source_rooted_authority(&self) -> Result<Option<crate::rooted_fs::RootedFs>> {
        self.inner.source_rooted_authority().await
    }

    async fn exists(&self, path: &Path) -> Result<bool> {
        self.inner.exists(path).await
    }

    async fn metadata(&self, path: &Path) -> Result<FileMetadata> {
        self.inner.metadata(path).await
    }

    async fn remove(&self, path: &Path, recursive: bool) -> Result<()> {
        self.inner.remove(path, recursive).await
    }

    async fn create_dir_all(&self, path: &Path) -> Result<()> {
        self.inner.create_dir_all(path).await
    }

    async fn replace_symlink(
        &self,
        target: &Path,
        dest: &Path,
        expected: ExpectedDestination,
        modified: Option<crate::engine::domain::Timestamp>,
    ) -> Result<()> {
        self.inner
            .replace_symlink(target, dest, expected, modified)
            .await
    }

    async fn create_hardlink(&self, source: &Path, dest: &Path) -> Result<()> {
        self.inner.create_hardlink(source, dest).await
    }
}

enum OpenRace {
    SwapAncestor,
    RewriteAfterCapture,
}

struct RacedNativeOpen {
    inner: LocalEndpoint,
    race: OpenRace,
}

impl RacedNativeOpen {
    async fn open_raced_file(&self, path: &Path) -> Result<NativeSource> {
        let root = self.inner.root();
        if matches!(self.race, OpenRace::RewriteAfterCapture) {
            let opened = self.inner.open_native_file(path).await?;
            let visible = root.join(path);
            let modified =
                filetime::FileTime::from_last_modification_time(&std::fs::metadata(&visible)?);
            std::fs::write(&visible, b"modified")?;
            filetime::set_file_mtime(&visible, modified)?;
            return opened
                .ok_or_else(|| SyncError::Config("test requires native source handles".into()));
        }
        // Restore the original ancestor after opening a foreign file.
        // Path checks before and after opening cannot detect that reader.
        let visible = root.join("nested");
        let held = root.join("held");
        let replacement = root.join("replacement");
        std::fs::rename(&visible, &held)?;
        std::fs::rename(&replacement, &visible)?;
        let opened = self.inner.open_native_file(path).await;
        std::fs::rename(&visible, &replacement)?;
        std::fs::rename(&held, &visible)?;
        opened?.ok_or_else(|| SyncError::Config("test requires native source handles".into()))
    }
}

#[async_trait::async_trait]
impl Endpoint for RacedNativeOpen {
    fn endpoint_type(&self) -> crate::endpoint::EndpointType {
        self.inner.endpoint_type()
    }

    fn capabilities(&self) -> &crate::endpoint::Capabilities {
        self.inner.capabilities()
    }

    fn root(&self) -> &Path {
        self.inner.root()
    }

    fn native_path(&self, path: &Path) -> Option<PathBuf> {
        self.inner.native_path(path)
    }

    async fn open_native_file(&self, path: &Path) -> Result<Option<NativeSource>> {
        self.open_raced_file(path).await.map(Some)
    }

    async fn exists(&self, path: &Path) -> Result<bool> {
        self.inner.exists(path).await
    }

    async fn metadata(&self, path: &Path) -> Result<FileMetadata> {
        self.inner.metadata(path).await
    }

    async fn remove(&self, path: &Path, recursive: bool) -> Result<()> {
        self.inner.remove(path, recursive).await
    }

    async fn create_dir_all(&self, path: &Path) -> Result<()> {
        self.inner.create_dir_all(path).await
    }

    async fn replace_symlink(
        &self,
        target: &Path,
        dest: &Path,
        expected: ExpectedDestination,
        modified: Option<crate::engine::domain::Timestamp>,
    ) -> Result<()> {
        self.inner
            .replace_symlink(target, dest, expected, modified)
            .await
    }

    async fn create_hardlink(&self, source: &Path, dest: &Path) -> Result<()> {
        self.inner.create_hardlink(source, dest).await
    }
}

impl Fixture {
    fn new() -> Self {
        Self {
            source_root: tempfile::tempdir().unwrap(),
            dest_root: tempfile::tempdir().unwrap(),
        }
    }

    fn source_file(&self) -> PathBuf {
        self.source_root.path().join(NAME)
    }

    fn dest_file(&self) -> PathBuf {
        self.dest_root.path().join(NAME)
    }

    fn source_endpoint(&self) -> LocalEndpoint {
        let source = crate::endpoint::source_root::SourceRoot::open_blocking(
            self.source_root.path().to_path_buf(),
        )
        .unwrap();
        crate::rooted_fs::test_source::scan_blocking(&source.rooted());
        source.endpoint()
    }

    fn dest_endpoint(&self) -> LocalEndpoint {
        LocalEndpoint::new(self.dest_root.path().to_path_buf())
    }

    /// Visible entries in the destination root; staging must be gone after
    /// every abort.
    fn dest_entries(&self) -> usize {
        std::fs::read_dir(self.dest_root.path()).unwrap().count()
    }
}

fn update_identity(fixture: &Fixture) -> TransferIdentity {
    TransferIdentity {
        source: SourceExpectation::Scanned(source_identity_of(&fixture.source_file())),
        destination: ExpectedDestination::Unchanged(identity_of(&fixture.dest_file())),
    }
}

fn create_identity(fixture: &Fixture) -> TransferIdentity {
    TransferIdentity {
        source: SourceExpectation::Scanned(source_identity_of(&fixture.source_file())),
        destination: ExpectedDestination::Absent,
    }
}

fn options(identity: TransferIdentity, update: bool) -> TransferOptions {
    TransferOptions {
        update,
        verify: false,
        follow_symlinks: false,
        rate_limiter: None,
        preservation: Preservation::default(),
        preservation_request: PreservationRequest::default(),
        preserve_flags: false,
        identity,
        metadata: MetadataIntent {
            preserve_times: true,
            ..Default::default()
        },
    }
}

fn streaming_options(identity: TransferIdentity, update: bool) -> TransferOptions {
    TransferOptions {
        rate_limiter: Some(Arc::new(crate::sync::ratelimit::RateLimiter::new(
            std::num::NonZeroU64::new(1_u64 << 40).unwrap(),
        ))),
        ..options(identity, update)
    }
}

fn hook(mutate: impl Fn() + Send + Sync + 'static) -> RaceHook {
    Arc::new(mutate)
}

#[tokio::test]
async fn native_acquisition_version_is_not_reset_before_preparation() {
    for streaming in [false, true] {
        let fixture = Fixture::new();
        std::fs::write(fixture.source_file(), b"original").unwrap();
        std::fs::write(fixture.dest_file(), b"OLD!").unwrap();
        let destination_identity = identity_of(&fixture.dest_file());
        let identity = TransferIdentity {
            source: SourceExpectation::Unverified,
            destination: ExpectedDestination::Unchanged(destination_identity),
        };
        let source = RacedNativeOpen {
            inner: fixture.source_endpoint(),
            race: OpenRace::RewriteAfterCapture,
        };
        let options = if streaming {
            streaming_options(identity, true)
        } else {
            options(identity, true)
        };
        let error = transfer_file(
            &source,
            Path::new(NAME),
            &fixture.dest_endpoint(),
            Path::new(NAME),
            options,
        )
        .await
        .unwrap_err();
        // AsyncRead carries the same typed failure inside io::Error.
        let cause = match &error {
            SyncError::Io(error) => error
                .get_ref()
                .and_then(|error| error.downcast_ref::<SyncError>()),
            error => Some(error),
        };
        assert!(
            matches!(cause, Some(SyncError::SourceChanged { .. })),
            "{error}"
        );
        assert_eq!(std::fs::read(fixture.dest_file()).unwrap(), b"OLD!");
        assert_eq!(identity_of(&fixture.dest_file()), destination_identity);
    }
}

#[cfg(unix)]
#[tokio::test]
async fn original_source_binding_is_required_at_commit_even_when_bytes_and_inode_match() {
    use futures::TryStreamExt;

    for follow in [false, true] {
        let fixture = Fixture::new();
        let root = fixture.source_root.path();
        std::fs::create_dir(root.join("original")).unwrap();
        std::fs::create_dir(root.join("foreign")).unwrap();
        std::fs::write(root.join("original/file"), b"NEW!").unwrap();
        std::fs::hard_link(root.join("original/file"), root.join("foreign/file")).unwrap();
        std::os::unix::fs::symlink("original/file", root.join("link")).unwrap();
        std::fs::write(fixture.dest_file(), b"OLD!").unwrap();
        let authority = if follow {
            let bound = crate::rooted_fs::operand::BoundSource::open_local_following(
                root.join("link"),
                false,
            )
            .await
            .unwrap();
            crate::endpoint::source_root::SourceRoot::from_rooted(bound.rooted).unwrap()
        } else {
            crate::endpoint::source_root::SourceRoot::open(root.to_path_buf())
                .await
                .unwrap()
        };
        let request = crate::engine::scan::ScanRequest {
            follow_symlinks: follow,
            ..Default::default()
        };
        let path = if follow { "link" } else { "original/file" };
        let stream = if follow {
            authority.selected_entries(RelativePath::new("link").unwrap(), request, false)
        } else {
            authority.entries(request)
        };
        let source_entry = stream
            .try_collect::<Vec<_>>()
            .await
            .unwrap()
            .into_iter()
            .find(|entry| entry.path.as_path() == Path::new(path))
            .unwrap();
        let source_identity = source_entry.identity.unwrap();
        let mut transfer_options = options(
            TransferIdentity {
                source: SourceExpectation::Scanned(source_identity),
                destination: ExpectedDestination::Unchanged(identity_of(&fixture.dest_file())),
            },
            true,
        );
        transfer_options.follow_symlinks = follow;
        let root = root.to_path_buf();
        let mutation = hook(move || {
            if follow {
                std::fs::remove_file(root.join("link")).unwrap();
                std::os::unix::fs::symlink("foreign/file", root.join("link")).unwrap();
            } else {
                std::fs::rename(root.join("original"), root.join("held")).unwrap();
                std::fs::rename(root.join("foreign"), root.join("original")).unwrap();
            }
        });
        let error = transfer_file_with_hook(
            &authority.endpoint(),
            Path::new(path),
            &fixture.dest_endpoint(),
            Path::new(NAME),
            transfer_options,
            mutation,
        )
        .await
        .unwrap_err();
        assert!(matches!(error, SyncError::SourceChanged { .. }), "{error}");
        assert_eq!(std::fs::read(fixture.dest_file()).unwrap(), b"OLD!");
        assert_eq!(fixture.dest_entries(), 1, "abort cleans only its own stage");
    }
}

#[cfg(unix)]
#[tokio::test]
async fn requested_xattrs_are_captured_from_the_byte_source() {
    let fixture = Fixture::new();
    std::fs::write(fixture.source_file(), b"NEW!").unwrap();
    xattr::set(fixture.source_file(), "user.sy-transfer", b"bound").unwrap();
    let source = fixture.source_endpoint();
    let destination = fixture.dest_endpoint();
    let mut transfer_options = options(create_identity(&fixture), false);
    transfer_options.preservation_request.xattrs = true;

    transfer_file(
        &source,
        Path::new(NAME),
        &destination,
        Path::new(NAME),
        transfer_options,
    )
    .await
    .unwrap();

    assert!(destination
        .read_xattrs(Path::new(NAME))
        .await
        .unwrap()
        .contains(&(
            std::ffi::OsString::from("user.sy-transfer"),
            b"bound".to_vec()
        )));
}

#[cfg(unix)]
#[tokio::test]
async fn streaming_requested_xattrs_stay_bound_to_the_open_source_file() {
    let fixture = Fixture::new();
    std::fs::write(fixture.source_file(), b"NEW!").unwrap();
    xattr::set(fixture.source_file(), "user.sy-stream", b"bound").unwrap();
    let source = fixture.source_endpoint();
    let destination = fixture.dest_endpoint();
    let mut transfer_options = streaming_options(create_identity(&fixture), false);
    transfer_options.preservation_request.xattrs = true;

    let result = transfer_file(
        &source,
        Path::new(NAME),
        &destination,
        Path::new(NAME),
        transfer_options,
    )
    .await
    .unwrap();

    assert_eq!(result.strategy, TransferStrategy::Streaming);
    assert!(destination
        .read_xattrs(Path::new(NAME))
        .await
        .unwrap()
        .contains(&(
            std::ffi::OsString::from("user.sy-stream"),
            b"bound".to_vec()
        )));
}

#[cfg(feature = "acl")]
async fn assert_preservation_rejects_lost_source_binding(rate_limited: bool) {
    let fixture = Fixture::new();
    std::fs::write(fixture.source_file(), b"original bytes").unwrap();
    xattr::set(fixture.source_file(), "user.sy-transfer", b"original").unwrap();
    let base_acl = exacl::getfacl(fixture.source_file(), None).unwrap();
    let base_acl_text = exacl::to_string(&base_acl).unwrap();
    // SAFETY: getuid has no pointer arguments or other preconditions.
    let uid = unsafe { libc::getuid() };
    let mut original_acl = base_acl;
    original_acl.push(exacl::AclEntry::allow_user(
        &uid.to_string(),
        exacl::Perm::READ,
        exacl::Flag::empty(),
    ));
    exacl::setfacl(&[&fixture.source_file()], &original_acl, None).unwrap();
    let original_acl_text =
        exacl::to_string(&exacl::getfacl(fixture.source_file(), None).unwrap()).unwrap();
    let source = ReplacePathDuringCapture {
        inner: fixture.source_endpoint(),
        root: fixture.source_root.path().to_path_buf(),
        replacement_acl: base_acl_text,
    };
    let identity = TransferIdentity {
        source: SourceExpectation::Unverified,
        destination: ExpectedDestination::Absent,
    };
    let mut transfer_options = if rate_limited {
        streaming_options(identity, false)
    } else {
        options(identity, false)
    };
    transfer_options.preservation_request = PreservationRequest {
        xattrs: true,
        acl: true,
    };
    let error = transfer_file(
        &source,
        Path::new(NAME),
        &fixture.dest_endpoint(),
        Path::new(NAME),
        transfer_options,
    )
    .await
    .unwrap_err();
    // A retained FD is not permission to read preservation after losing
    // its original SOURCE binding, even with legacy unverified byte checks.
    assert!(matches!(error, SyncError::SourceChanged { .. }), "{error}");
    assert!(!fixture.dest_file().exists());
    assert_eq!(fixture.dest_entries(), 0);
    let held = fixture.source_root.path().join("held-source");
    assert_eq!(std::fs::read(&held).unwrap(), b"original bytes");
    assert_eq!(
        std::fs::read(fixture.source_file()).unwrap(),
        b"replacement bytes"
    );
    assert_eq!(
        xattr::get(&held, "user.sy-transfer").unwrap(),
        Some(b"original".to_vec())
    );
    assert_eq!(
        exacl::to_string(&exacl::getfacl(&held, None).unwrap()).unwrap(),
        original_acl_text
    );
}

#[cfg(feature = "acl")]
#[tokio::test]
async fn native_and_streaming_preservation_rejects_lost_source_binding() {
    assert_preservation_rejects_lost_source_binding(false).await;
    assert_preservation_rejects_lost_source_binding(true).await;
}

#[tokio::test]
async fn matching_expectations_commit_with_same_or_renamed_destination() {
    for destination_name in [NAME, "renamed"] {
        let fixture = Fixture::new();
        let destination = fixture.dest_root.path().join(destination_name);
        std::fs::write(fixture.source_file(), b"NEW!").unwrap();
        std::fs::write(&destination, b"OLD!").unwrap();
        let source_identity = source_identity_of(&fixture.source_file());
        let identity = TransferIdentity {
            source: SourceExpectation::Scanned(source_identity),
            destination: ExpectedDestination::Unchanged(identity_of(&destination)),
        };

        let result = transfer_file(
            &fixture.source_endpoint(),
            Path::new(NAME),
            &fixture.dest_endpoint(),
            Path::new(destination_name),
            TransferOptions {
                verify: true,
                ..options(identity, true)
            },
        )
        .await
        .unwrap();

        assert_eq!(result.strategy, TransferStrategy::NativeWholeCopy);
        assert_eq!(std::fs::read(destination).unwrap(), b"NEW!");
        let mut source = crate::engine::domain::Entry::file(
            RelativePath::new(NAME).unwrap(),
            4,
            Timestamp::UNIX_EPOCH,
        );
        source.identity = Some(source_identity);
        assert_eq!(
            result.receipt.destination_path().as_path(),
            Path::new(destination_name)
        );
        result.receipt.validate_source_removal(&source).unwrap();
    }
}

#[tokio::test]
async fn native_whole_copy_refuses_parent_moved_outside_root() {
    let fixture = Fixture::new();
    let source_parent = fixture.source_root.path().join("nested");
    let dest_parent = fixture.dest_root.path().join("nested");
    let moved_parent = fixture.dest_root.path().join("moved");
    std::fs::create_dir(&source_parent).unwrap();
    std::fs::create_dir(&dest_parent).unwrap();
    std::fs::write(source_parent.join(NAME), b"NEW!").unwrap();
    std::fs::write(dest_parent.join(NAME), b"OLD!").unwrap();
    let identity = TransferIdentity {
        source: SourceExpectation::Scanned(source_identity_of(&source_parent.join(NAME))),
        destination: ExpectedDestination::Unchanged(identity_of(&dest_parent.join(NAME))),
    };
    let racing_parent = dest_parent.clone();
    let racing_moved = moved_parent.clone();
    let racing = hook(move || {
        std::fs::rename(&racing_parent, &racing_moved).unwrap();
        std::fs::create_dir(&racing_parent).unwrap();
    });

    let error = transfer_file_with_hook(
        &fixture.source_endpoint(),
        Path::new("nested/file"),
        &fixture.dest_endpoint(),
        Path::new("nested/file"),
        options(identity, true),
        racing,
    )
    .await
    .unwrap_err();

    assert!(matches!(error, SyncError::DestinationChanged { .. }));
    assert_eq!(std::fs::read(moved_parent.join(NAME)).unwrap(), b"OLD!");
    assert!(!dest_parent.join(NAME).exists());
    assert_eq!(std::fs::read_dir(&dest_parent).unwrap().count(), 0);
}

#[cfg(unix)]
#[tokio::test]
async fn copy_links_streaming_uses_target_metadata() {
    let fixture = Fixture::new();
    // An actual operator selection may bind a FILE outside its link's
    // anchor through the original absolute DIR/LINK transcript.
    let target_root = tempfile::tempdir().unwrap();
    let target = target_root.path().join("target");
    std::fs::write(&target, b"target bytes").unwrap();
    std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o600)).unwrap();
    let target_time = filetime::FileTime::from_unix_time(123, 456_000_000);
    filetime::set_file_mtime(&target, target_time).unwrap();
    std::os::unix::fs::symlink(&target, fixture.source_file()).unwrap();
    xattr::set(&target, "user.sy-copy-links", b"preserved").unwrap();
    let identity = TransferIdentity {
        source: SourceExpectation::Scanned(source_identity_of(&target)),
        destination: ExpectedDestination::Absent,
    };
    let mut options = options(identity, false);
    options.follow_symlinks = true;
    options.preservation_request.xattrs = true;
    #[cfg(feature = "acl")]
    let expected_acl = {
        options.preservation_request.acl = true;
        let mut acl = exacl::getfacl(&target, None).unwrap();
        // SAFETY: getuid has no arguments or preconditions.
        let uid = unsafe { libc::getuid() };
        acl.push(exacl::AclEntry::allow_user(
            &uid.to_string(),
            exacl::Perm::READ,
            exacl::Flag::empty(),
        ));
        exacl::setfacl(&[&target], &acl, None).unwrap();
        exacl::to_string(&exacl::getfacl(&target, None).unwrap()).unwrap()
    };
    // POSIX ACL masks are reflected in the source's group mode bits.
    let expected_mode = std::fs::metadata(&target).unwrap().permissions().mode() & 0o7777;

    let bound =
        crate::rooted_fs::operand::BoundSource::open_local_following(fixture.source_file(), false)
            .await
            .unwrap();
    let crate::rooted_fs::operand::SourceShape::Leaf { name } = bound.shape else {
        panic!("expected selected file link")
    };
    let source = crate::endpoint::source_root::SourceRoot::from_rooted(bound.rooted).unwrap();
    use futures::TryStreamExt;
    let entries = source
        .selected_entries(
            name,
            crate::engine::scan::ScanRequest {
                follow_symlinks: true,
                ..Default::default()
            },
            false,
        )
        .try_collect::<Vec<_>>()
        .await
        .unwrap();
    options.identity.source = SourceExpectation::Scanned(entries[0].identity.unwrap());
    let result = transfer_file(
        &source.endpoint(),
        Path::new(NAME),
        &fixture.dest_endpoint(),
        Path::new(NAME),
        options,
    )
    .await
    .unwrap();

    assert_eq!(result.strategy, TransferStrategy::Streaming);
    assert_eq!(std::fs::read(fixture.dest_file()).unwrap(), b"target bytes");
    let metadata = std::fs::metadata(fixture.dest_file()).unwrap();
    assert_eq!(metadata.permissions().mode() & 0o7777, expected_mode);
    assert_eq!(metadata.modified().unwrap(), target_time.into());
    assert_eq!(
        xattr::get(fixture.dest_file(), "user.sy-copy-links").unwrap(),
        Some(b"preserved".to_vec())
    );
    #[cfg(feature = "acl")]
    assert_eq!(
        exacl::to_string(&exacl::getfacl(fixture.dest_file(), None).unwrap()).unwrap(),
        expected_acl
    );
}

#[tokio::test]
async fn direct_candidate_keeps_the_opening_version_until_capture_closes() {
    use crate::endpoint::{source_capture::SourceCapture, source_root::SourceRoot};
    use crate::rooted_fs::{PublicationPause, PublicationPausePoint, RootedFs};
    use futures::TryStreamExt;

    // Change the same inode after its candidate has been checked. The
    // qualified transfer must not adopt that edit as a fresh baseline.
    let fixture = Fixture::new();
    std::fs::write(fixture.source_file(), b"original").unwrap();
    std::fs::write(fixture.dest_file(), b"keep").unwrap();
    let source = SourceRoot::open(fixture.source_root.path().into())
        .await
        .unwrap()
        .with_direct_address();
    let entries: Vec<_> = source
        .entries(Default::default())
        .try_collect()
        .await
        .unwrap();
    let entry = entries.into_iter().next().unwrap();
    let identity = entry.identity.unwrap();
    let capture = SourceCapture::open_candidate(source.clone(), entry.clone(), Default::default())
        .await
        .unwrap();
    assert!(capture.matches_direct_candidate(&source.rooted(), &entry.path, identity));
    let source = source.endpoint();
    let rooted = RootedFs::open(fixture.dest_root.path().into())
        .await
        .unwrap();
    let dest = fixture
        .dest_endpoint()
        .with_rooted_authority(rooted.clone());
    let observed = crate::endpoint::local_identity::identity_for_metadata(
        &std::fs::metadata(fixture.dest_file()).unwrap(),
    )
    .unwrap();
    let policy = options(
        TransferIdentity {
            source: SourceExpectation::Scanned(identity),
            destination: ExpectedDestination::Unchanged(observed),
        },
        true,
    );
    let (reached, reached_rx) = tokio::sync::oneshot::channel();
    let (resume, resume_rx) = std::sync::mpsc::channel();
    rooted.pause_mutation_at(
        0,
        PublicationPause {
            point: PublicationPausePoint::AfterPrivateFileCreation,
            reached,
            resume: resume_rx,
        },
    );
    let worker = tokio::spawn(async move {
        prepare_captured_file(
            &source,
            Path::new(NAME),
            &dest,
            Path::new(NAME),
            policy,
            capture,
        )
        .await
    });
    let reached = tokio::time::timeout(std::time::Duration::from_secs(5), reached_rx).await;
    let modified = filetime::FileTime::from_last_modification_time(
        &std::fs::metadata(fixture.source_file()).unwrap(),
    );
    let edit = std::fs::write(fixture.source_file(), b"modified")
        .and_then(|()| filetime::set_file_mtime(fixture.source_file(), modified));
    drop(resume);
    let result = worker.await.unwrap();
    reached.unwrap().unwrap();
    edit.unwrap();
    assert!(
        matches!(result, Err(SyncError::SourceChanged { .. })),
        "{result:?}"
    );
    assert_eq!(std::fs::read(fixture.dest_file()).unwrap(), b"keep");
    assert_eq!(fixture.dest_entries(), 1);
}

#[tokio::test]
async fn prepared_transfer_publishes_capture_without_reopening_source() {
    for streaming in [false, true] {
        let fixture = Fixture::new();
        std::fs::write(fixture.source_file(), b"NEW!").unwrap();
        std::fs::write(fixture.dest_file(), b"OLD!").unwrap();
        let identity = update_identity(&fixture);
        let mut policy = if streaming {
            streaming_options(identity, true)
        } else {
            options(identity, true)
        };
        policy.verify = true;
        let prepared = prepare_file(
            &fixture.source_endpoint(),
            Path::new(NAME),
            &fixture.dest_endpoint(),
            Path::new(NAME),
            policy,
        )
        .await
        .unwrap();
        assert_eq!(std::fs::read(fixture.dest_file()).unwrap(), b"OLD!");
        std::fs::remove_file(fixture.source_file()).unwrap();
        let result = prepared.publish().await.unwrap();
        assert_eq!(result.bytes_written, 4);
        assert_eq!(result.verification, VerificationStatus::Verified);
        assert_eq!(
            result.strategy,
            if streaming {
                TransferStrategy::Streaming
            } else {
                TransferStrategy::NativeWholeCopy
            },
        );
        assert_eq!(std::fs::read(fixture.dest_file()).unwrap(), b"NEW!");
        assert_eq!(fixture.dest_entries(), 1);
    }
}

#[tokio::test]
async fn prepared_transfer_rechecks_destination_before_publication() {
    let fixture = Fixture::new();
    std::fs::write(fixture.source_file(), b"NEW!").unwrap();
    std::fs::write(fixture.dest_file(), b"OLD!").unwrap();
    let prepared = prepare_file(
        &fixture.source_endpoint(),
        Path::new(NAME),
        &fixture.dest_endpoint(),
        Path::new(NAME),
        options(update_identity(&fixture), true),
    )
    .await
    .unwrap();
    std::fs::rename(fixture.dest_file(), fixture.dest_root.path().join("saved")).unwrap();
    std::fs::write(fixture.dest_file(), b"LATE").unwrap();
    assert!(matches!(
        prepared.publish().await,
        Err(SyncError::DestinationChanged { .. })
    ));
    assert_eq!(std::fs::read(fixture.dest_file()).unwrap(), b"LATE");
    assert_eq!(
        std::fs::read(fixture.dest_root.path().join("saved")).unwrap(),
        b"OLD!"
    );
    assert_eq!(fixture.dest_entries(), 2);
}

#[tokio::test]
async fn streaming_matching_expectations_commit() {
    let fixture = Fixture::new();
    std::fs::write(fixture.source_file(), b"NEW!").unwrap();
    std::fs::write(fixture.dest_file(), b"OLD!").unwrap();
    let identity = update_identity(&fixture);

    let result = transfer_file(
        &fixture.source_endpoint(),
        Path::new(NAME),
        &fixture.dest_endpoint(),
        Path::new(NAME),
        streaming_options(identity, true),
    )
    .await
    .unwrap();

    assert_eq!(result.strategy, TransferStrategy::Streaming);
    assert_eq!(std::fs::read(fixture.dest_file()).unwrap(), b"NEW!");
}

#[tokio::test]
async fn metadata_only_endpoints_cannot_replace_capture_even_when_unverified() {
    let fixture = Fixture::new();
    std::fs::write(fixture.source_file(), b"NEW!").unwrap();
    std::fs::write(fixture.dest_file(), b"OLD!").unwrap();
    let mut source = MetadataOnlyEndpoint {
        inner: fixture.source_endpoint(),
        expose_native_path: true,
    };
    let error = transfer_file(
        &source,
        Path::new(NAME),
        &fixture.dest_endpoint(),
        Path::new(NAME),
        streaming_options(update_identity(&fixture), true),
    )
    .await
    .unwrap_err();
    assert!(matches!(error, SyncError::Config(_)));
    assert_eq!(std::fs::read(fixture.dest_file()).unwrap(), b"OLD!");
    assert_eq!(fixture.dest_entries(), 1);

    source.expose_native_path = false;
    let identity = TransferIdentity {
        source: SourceExpectation::Unverified,
        destination: ExpectedDestination::Unchanged(identity_of(&fixture.dest_file())),
    };
    let result = transfer_file(
        &source,
        Path::new(NAME),
        &fixture.dest_endpoint(),
        Path::new(NAME),
        streaming_options(identity, true),
    )
    .await
    .unwrap_err();
    assert!(matches!(result, SyncError::Config(_)));
    assert_eq!(std::fs::read(fixture.dest_file()).unwrap(), b"OLD!");
    assert_eq!(fixture.dest_entries(), 1);
    assert_eq!(std::fs::read(fixture.source_file()).unwrap(), b"NEW!");
}

#[tokio::test]
async fn streaming_rejects_swapped_source_reader_even_after_ancestor_is_restored() {
    let fixture = Fixture::new();
    let source_parent = fixture.source_root.path().join("nested");
    let replacement_parent = fixture.source_root.path().join("replacement");
    std::fs::create_dir(&source_parent).unwrap();
    std::fs::create_dir(&replacement_parent).unwrap();
    std::fs::write(source_parent.join(NAME), b"NEW!").unwrap();
    std::fs::write(replacement_parent.join(NAME), b"FAKE").unwrap();
    std::fs::write(fixture.dest_file(), b"OLD!").unwrap();
    let scanned_source = source_identity_of(&source_parent.join(NAME));
    let identity = TransferIdentity {
        source: SourceExpectation::Scanned(scanned_source),
        destination: ExpectedDestination::Unchanged(identity_of(&fixture.dest_file())),
    };
    let source = RacedNativeOpen {
        inner: fixture.source_endpoint(),
        race: OpenRace::SwapAncestor,
    };
    // No xattrs/ACLs or verification: only --bwlimit forces streaming.
    let error = transfer_file(
        &source,
        Path::new("nested/file"),
        &fixture.dest_endpoint(),
        Path::new(NAME),
        streaming_options(identity, true),
    )
    .await
    .unwrap_err();

    assert!(matches!(error, SyncError::SourceChanged { .. }));
    assert_eq!(
        source_identity_of(&source_parent.join(NAME)),
        scanned_source
    );
    assert_eq!(std::fs::read(source_parent.join(NAME)).unwrap(), b"NEW!");
    assert_eq!(
        std::fs::read(replacement_parent.join(NAME)).unwrap(),
        b"FAKE"
    );
    assert_eq!(std::fs::read(fixture.dest_file()).unwrap(), b"OLD!");
    assert_eq!(fixture.dest_entries(), 1);
    assert_eq!(
        std::fs::read_dir(fixture.source_root.path())
            .unwrap()
            .count(),
        2
    );
}

#[tokio::test]
async fn requested_file_metadata_is_staged_before_commit() {
    let fixture = Fixture::new();
    std::fs::write(fixture.source_file(), b"NEW!").unwrap();
    std::fs::write(fixture.dest_file(), b"OLD!").unwrap();
    std::fs::set_permissions(
        fixture.source_file(),
        std::fs::Permissions::from_mode(0o600),
    )
    .unwrap();
    std::fs::set_permissions(fixture.dest_file(), std::fs::Permissions::from_mode(0o600)).unwrap();

    let old_time = Timestamp::new(50, 0).unwrap().to_system_time().unwrap();
    let requested_time = Timestamp::new(123, 456_789_000)
        .unwrap()
        .to_system_time()
        .unwrap();
    filetime::set_file_mtime(
        fixture.source_file(),
        filetime::FileTime::from_system_time(requested_time),
    )
    .unwrap();
    filetime::set_file_mtime(
        fixture.dest_file(),
        filetime::FileTime::from_system_time(old_time),
    )
    .unwrap();
    let identity = update_identity(&fixture);
    let dest_file = fixture.dest_file();
    let hook = hook(move || {
        assert_eq!(std::fs::read(&dest_file).unwrap(), b"OLD!");
        let metadata = std::fs::metadata(&dest_file).unwrap();
        assert_eq!(metadata.permissions().mode() & 0o7777, 0o600);
        assert_eq!(metadata.modified().unwrap(), old_time);
    });
    let mut transfer_options = options(identity, true);
    transfer_options.verify = true;
    transfer_options.metadata = MetadataIntent {
        mode: ModeIntent::Exact(0o200),
        preserve_times: true,
    };

    transfer_file_with_hook(
        &fixture.source_endpoint(),
        Path::new(NAME),
        &fixture.dest_endpoint(),
        Path::new(NAME),
        transfer_options,
        hook,
    )
    .await
    .unwrap();

    let metadata = std::fs::metadata(fixture.dest_file()).unwrap();
    assert_eq!(metadata.permissions().mode() & 0o7777, 0o200);
    assert_eq!(metadata.modified().unwrap(), requested_time);
    std::fs::set_permissions(fixture.dest_file(), std::fs::Permissions::from_mode(0o600)).unwrap();
    assert_eq!(std::fs::read(fixture.dest_file()).unwrap(), b"NEW!");
}

#[tokio::test]
async fn scan_to_open_race_detected_without_hook() {
    let fixture = Fixture::new();
    std::fs::write(fixture.source_file(), b"NEW!").unwrap();
    std::fs::write(fixture.dest_file(), b"OLD!").unwrap();
    let decoy = fixture.source_root.path().join("decoy");
    std::fs::write(&decoy, b"decoy content").unwrap();

    // The scanned identity belongs to another entry: the source changed
    // between scan and transfer start.
    let identity = TransferIdentity {
        source: SourceExpectation::Scanned(source_identity_of(&decoy)),
        destination: ExpectedDestination::Unchanged(identity_of(&fixture.dest_file())),
    };

    let error = transfer_file(
        &fixture.source_endpoint(),
        Path::new(NAME),
        &fixture.dest_endpoint(),
        Path::new(NAME),
        options(identity, true),
    )
    .await
    .unwrap_err();

    assert!(matches!(error, SyncError::SourceChanged { .. }));
    assert_eq!(std::fs::read(fixture.dest_file()).unwrap(), b"OLD!");
}

#[tokio::test]
async fn source_size_change_before_commit_aborts_and_preserves_destination() {
    let fixture = Fixture::new();
    std::fs::write(fixture.source_file(), b"NEW!").unwrap();
    std::fs::write(fixture.dest_file(), b"OLD!").unwrap();
    let identity = update_identity(&fixture);
    let source_file = fixture.source_file();
    let racing = hook(move || std::fs::write(&source_file, b"RACED").unwrap());

    let error = transfer_file_with_hook(
        &fixture.source_endpoint(),
        Path::new(NAME),
        &fixture.dest_endpoint(),
        Path::new(NAME),
        options(identity, true),
        racing,
    )
    .await
    .unwrap_err();

    assert!(matches!(error, SyncError::SourceChanged { .. }));
    assert_eq!(std::fs::read(fixture.dest_file()).unwrap(), b"OLD!");
    assert_eq!(fixture.dest_entries(), 1);
}

#[tokio::test]
async fn source_same_size_rewrite_detected() {
    let fixture = Fixture::new();
    std::fs::write(fixture.source_file(), b"NEW!").unwrap();
    std::fs::write(fixture.dest_file(), b"OLD!").unwrap();
    let identity = update_identity(&fixture);
    let source_file = fixture.source_file();
    // Same length, different content and mode: only identity fields catch
    // this, not size comparison.
    let racing = hook(move || {
        std::fs::write(&source_file, b"XXXX").unwrap();
        std::fs::set_permissions(&source_file, std::fs::Permissions::from_mode(0o600)).unwrap();
    });

    let error = transfer_file_with_hook(
        &fixture.source_endpoint(),
        Path::new(NAME),
        &fixture.dest_endpoint(),
        Path::new(NAME),
        options(identity, true),
        racing,
    )
    .await
    .unwrap_err();

    assert!(matches!(error, SyncError::SourceChanged { .. }));
    assert_eq!(std::fs::read(fixture.dest_file()).unwrap(), b"OLD!");
}

#[tokio::test]
async fn source_replacement_before_commit_aborts() {
    let fixture = Fixture::new();
    std::fs::write(fixture.source_file(), b"NEW!").unwrap();
    std::fs::write(fixture.dest_file(), b"OLD!").unwrap();
    let identity = update_identity(&fixture);
    let source_file = fixture.source_file();
    let replacement = fixture.source_root.path().join("replacement");
    let racing = hook(move || {
        std::fs::write(&replacement, b"ZZZZ").unwrap();
        std::fs::rename(&replacement, &source_file).unwrap();
    });

    let error = transfer_file_with_hook(
        &fixture.source_endpoint(),
        Path::new(NAME),
        &fixture.dest_endpoint(),
        Path::new(NAME),
        options(identity, true),
        racing,
    )
    .await
    .unwrap_err();

    assert!(matches!(error, SyncError::SourceChanged { .. }));
    assert_eq!(std::fs::read(fixture.dest_file()).unwrap(), b"OLD!");
}

#[tokio::test]
async fn source_removed_before_commit_aborts() {
    let fixture = Fixture::new();
    std::fs::write(fixture.source_file(), b"NEW!").unwrap();
    std::fs::write(fixture.dest_file(), b"OLD!").unwrap();
    let identity = update_identity(&fixture);
    let source_file = fixture.source_file();
    let racing = hook(move || std::fs::remove_file(&source_file).unwrap());

    let error = transfer_file_with_hook(
        &fixture.source_endpoint(),
        Path::new(NAME),
        &fixture.dest_endpoint(),
        Path::new(NAME),
        options(identity, true),
        racing,
    )
    .await
    .unwrap_err();

    assert!(matches!(error, SyncError::SourceChanged { .. }));
    assert_eq!(std::fs::read(fixture.dest_file()).unwrap(), b"OLD!");
}

#[tokio::test]
async fn source_root_rename_before_commit_aborts() {
    let fixture = Fixture::new();
    std::fs::write(fixture.source_file(), b"NEW!").unwrap();
    std::fs::write(fixture.dest_file(), b"OLD!").unwrap();
    let identity = update_identity(&fixture);
    let old_root = fixture.source_root.path().to_path_buf();
    let moved_root = old_root.with_extension("moved");
    let cleanup_root = moved_root.clone();
    let racing = hook(move || std::fs::rename(&old_root, &moved_root).unwrap());

    let error = transfer_file_with_hook(
        &fixture.source_endpoint(),
        Path::new(NAME),
        &fixture.dest_endpoint(),
        Path::new(NAME),
        options(identity, true),
        racing,
    )
    .await
    .unwrap_err();

    let SyncError::Io(error) = error else {
        panic!("lifetime binding error lost: {error:?}")
    };
    assert!(
        matches!(error.get_ref().and_then(|cause| cause.downcast_ref::<crate::rooted_fs::RootedFsError>()),
        Some(crate::rooted_fs::RootedFsError::RootChanged(path)) if path == fixture.source_root.path())
    );
    assert_eq!(std::fs::read(fixture.dest_file()).unwrap(), b"OLD!");
    std::fs::remove_dir_all(cleanup_root).unwrap();
}

#[tokio::test]
async fn destination_appearing_during_create_aborts() {
    let fixture = Fixture::new();
    std::fs::write(fixture.source_file(), b"NEW!").unwrap();
    let identity = create_identity(&fixture);
    let dest_file = fixture.dest_file();
    let racing = hook(move || std::fs::write(&dest_file, b"KEEP").unwrap());

    let error = transfer_file_with_hook(
        &fixture.source_endpoint(),
        Path::new(NAME),
        &fixture.dest_endpoint(),
        Path::new(NAME),
        options(identity, false),
        racing,
    )
    .await
    .unwrap_err();

    assert!(matches!(error, SyncError::DestinationChanged { .. }));
    assert_eq!(std::fs::read(fixture.dest_file()).unwrap(), b"KEEP");
    assert_eq!(fixture.dest_entries(), 1);
}

#[tokio::test]
async fn destination_appearing_before_transfer_start_aborts() {
    let fixture = Fixture::new();
    std::fs::write(fixture.source_file(), b"NEW!").unwrap();
    let identity = create_identity(&fixture);
    // The raced-in destination exists before the transfer even begins.
    std::fs::write(fixture.dest_file(), b"KEEP").unwrap();

    let error = transfer_file(
        &fixture.source_endpoint(),
        Path::new(NAME),
        &fixture.dest_endpoint(),
        Path::new(NAME),
        options(identity, false),
    )
    .await
    .unwrap_err();

    assert!(matches!(error, SyncError::DestinationChanged { .. }));
    assert_eq!(std::fs::read(fixture.dest_file()).unwrap(), b"KEEP");
}

#[tokio::test]
async fn destination_edit_during_update_aborts_and_preserves_edit() {
    let fixture = Fixture::new();
    std::fs::write(fixture.source_file(), b"NEW!").unwrap();
    std::fs::write(fixture.dest_file(), b"OLD!").unwrap();
    let identity = update_identity(&fixture);
    let dest_file = fixture.dest_file();
    let racing = hook(move || std::fs::write(&dest_file, b"OLD!XX").unwrap());

    let error = transfer_file_with_hook(
        &fixture.source_endpoint(),
        Path::new(NAME),
        &fixture.dest_endpoint(),
        Path::new(NAME),
        options(identity, true),
        racing,
    )
    .await
    .unwrap_err();

    assert!(matches!(error, SyncError::DestinationChanged { .. }));
    assert_eq!(std::fs::read(fixture.dest_file()).unwrap(), b"OLD!XX");
    assert_eq!(fixture.dest_entries(), 1);
}

#[tokio::test]
async fn streaming_path_enforces_commit_checks() {
    let fixture = Fixture::new();
    std::fs::write(fixture.source_file(), b"NEW!").unwrap();
    std::fs::write(fixture.dest_file(), b"OLD!").unwrap();
    let identity = update_identity(&fixture);
    let source_file = fixture.source_file();
    let racing = hook(move || std::fs::write(&source_file, b"RACED").unwrap());

    let error = transfer_file_with_hook(
        &fixture.source_endpoint(),
        Path::new(NAME),
        &fixture.dest_endpoint(),
        Path::new(NAME),
        streaming_options(identity, true),
        racing,
    )
    .await
    .unwrap_err();

    assert!(matches!(error, SyncError::SourceChanged { .. }));
    assert_eq!(std::fs::read(fixture.dest_file()).unwrap(), b"OLD!");
    assert_eq!(fixture.dest_entries(), 1);
}

#[tokio::test]
async fn sparse_path_enforces_commit_checks() {
    let fixture = Fixture::new();
    // Sparse source: preallocated length with a small tail write.
    let source_file = fixture.source_file();
    let file = std::fs::File::create(&source_file).unwrap();
    file.set_len(1024 * 1024).unwrap();
    drop(file);
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .open(&source_file)
        .unwrap();
    use std::io::{Seek, SeekFrom, Write};
    file.seek(SeekFrom::Start(1024 * 1024 - 4)).unwrap();
    file.write_all(b"tail").unwrap();
    drop(file);

    let identity = create_identity(&fixture);
    let dest_file = fixture.dest_file();
    let racing = hook(move || std::fs::write(&dest_file, b"KEEP").unwrap());

    let error = transfer_file_with_hook(
        &fixture.source_endpoint(),
        Path::new(NAME),
        &fixture.dest_endpoint(),
        Path::new(NAME),
        options(identity, false),
        racing,
    )
    .await
    .unwrap_err();

    assert!(matches!(error, SyncError::DestinationChanged { .. }));
    assert_eq!(std::fs::read(fixture.dest_file()).unwrap(), b"KEEP");
    assert_eq!(fixture.dest_entries(), 1);
}

#[tokio::test]
async fn sparse_staged_copy_preserves_logical_bytes_and_verifies() {
    let fixture = Fixture::new();
    let source_path = fixture.source_file();
    let size = 1024 * 1024;
    let mut file = std::fs::File::create(&source_path).unwrap();
    file.set_len(size).unwrap();
    use std::io::{Seek, SeekFrom, Write};
    file.seek(SeekFrom::Start(128 * 1024)).unwrap();
    file.write_all(b"middle").unwrap();
    file.seek(SeekFrom::Start(size - 4)).unwrap();
    file.write_all(b"tail").unwrap();
    drop(file);

    let mut expected = vec![0; size as usize];
    expected[128 * 1024..128 * 1024 + 6].copy_from_slice(b"middle");
    expected[size as usize - 4..].copy_from_slice(b"tail");
    let result = transfer_file(
        &fixture.source_endpoint(),
        Path::new(NAME),
        &fixture.dest_endpoint(),
        Path::new(NAME),
        TransferOptions {
            verify: true,
            ..options(create_identity(&fixture), false)
        },
    )
    .await
    .unwrap();

    assert_eq!(std::fs::read(fixture.dest_file()).unwrap(), expected);
    assert_eq!(result.verification, VerificationStatus::Verified);
    assert!(matches!(
        result.strategy,
        TransferStrategy::NativeSparseCopy | TransferStrategy::NativeWholeCopy
    ));
    if result.strategy == TransferStrategy::NativeSparseCopy {
        assert!(result.bytes_written < size);
    }
}

#[tokio::test]
async fn sparse_staged_copy_preserves_data_before_a_trailing_hole_without_verify() {
    let fixture = Fixture::new();
    let source_path = fixture.source_file();
    let size = 1024 * 1024;
    use std::io::Write;
    let mut file = std::fs::File::create(&source_path).unwrap();
    file.write_all(b"prefix-data").unwrap();
    file.set_len(size).unwrap();
    drop(file);
    let source_endpoint = fixture.source_endpoint();
    let source_handle = source_endpoint
        .open_native_file(Path::new(NAME))
        .await
        .unwrap()
        .unwrap();
    let expects_sparse = native_file_is_sparse(source_handle.file()).unwrap()
        && source_endpoint
            .native_file_has_sparse_holes(source_handle.file())
            .await
            .unwrap();

    let result = transfer_file(
        &source_endpoint,
        Path::new(NAME),
        &fixture.dest_endpoint(),
        Path::new(NAME),
        options(create_identity(&fixture), false),
    )
    .await
    .unwrap();

    let copied = std::fs::read(fixture.dest_file()).unwrap();
    assert_eq!(copied.len(), size as usize);
    assert_eq!(&copied[..b"prefix-data".len()], b"prefix-data");
    assert!(copied[b"prefix-data".len()..].iter().all(|byte| *byte == 0));
    if expects_sparse {
        assert_eq!(result.strategy, TransferStrategy::NativeSparseCopy);
        assert!(result.bytes_written < size);
    }
}

fn cow_fixture() -> Option<Fixture> {
    let fixture = Fixture::new();
    // Reflink needs a COW destination; skip where the filesystem lacks it.
    if crate::fs_util::supports_cow_reflinks(fixture.dest_root.path()) {
        Some(fixture)
    } else {
        None
    }
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn native_basis_uses_only_owned_retirement_to_advance_a_scan_identity() {
    let fixture = Fixture::new();
    let target = fixture.dest_file();
    std::fs::write(&target, b"old bytes").unwrap();
    std::fs::hard_link(&target, fixture.dest_root.path().join("alias")).unwrap();
    let scanned = crate::endpoint::local_identity::identity_for_metadata(
        &std::fs::metadata(&target).unwrap(),
    )
    .unwrap();
    let endpoint = fixture.dest_endpoint();
    let mut alias = endpoint
        .begin_write(Path::new("alias"), ExpectedDestination::Unchanged(scanned))
        .await
        .unwrap();
    alias.write(b"replacement").await.unwrap();
    alias.commit_and_finalize(None).await.unwrap();

    let (basis, expected) = endpoint
        .open_native_basis(Path::new(NAME), scanned)
        .await
        .unwrap()
        .unwrap();
    assert_ne!(expected, scanned);
    verify_open_destination_identity(&basis, expected, &target).unwrap();

    // A fresh native observation is not authority to translate a foreign
    // edit, even though the original old inode remains at this path.
    std::fs::write(&target, b"foreign edit").unwrap();
    let (basis, expected) = endpoint
        .open_native_basis(Path::new(NAME), scanned)
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(
        verify_open_destination_identity(&basis, expected, &target),
        Err(SyncError::DestinationChanged { .. })
    ));
}

/// A large, mostly-unchanged update is eligible for reflink patching on COW
/// filesystems; the strategy must still honor the commit checks.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn reflink_patch_enforces_commit_checks() {
    let Some(fixture) = cow_fixture() else {
        return;
    };
    let size = 16 * 1024 * 1024 + 1;
    let mut content = vec![b'A'; size];
    content[0] = b'B';
    std::fs::write(fixture.source_file(), &content).unwrap();
    content[0] = b'A';
    std::fs::write(fixture.dest_file(), &content).unwrap();
    let identity = update_identity(&fixture);
    let source_file = fixture.source_file();
    let racing = hook(move || std::fs::write(&source_file, b"raced").unwrap());

    let error = transfer_file_with_hook(
        &fixture.source_endpoint(),
        Path::new(NAME),
        &fixture.dest_endpoint(),
        Path::new(NAME),
        options(identity, true),
        racing,
    )
    .await
    .unwrap_err();

    assert!(matches!(error, SyncError::SourceChanged { .. }));
    assert_eq!(std::fs::read(fixture.dest_file()).unwrap().len(), size);
    assert_eq!(fixture.dest_entries(), 1);
}

/// Pins that the reflink branch is actually exercised where COW exists.
#[tokio::test]
async fn reflink_patch_selected_on_cow_filesystems() {
    let Some(fixture) = cow_fixture() else {
        return;
    };
    let size = 16 * 1024 * 1024 + 1;
    let mut source_content = vec![b'A'; size];
    source_content[0] = b'B';
    std::fs::write(fixture.source_file(), &source_content).unwrap();
    let mut dest_content = source_content.clone();
    dest_content[0] = b'A';
    std::fs::write(fixture.dest_file(), &dest_content).unwrap();
    let identity = update_identity(&fixture);

    let result = transfer_file(
        &fixture.source_endpoint(),
        Path::new(NAME),
        &fixture.dest_endpoint(),
        Path::new(NAME),
        options(identity, true),
    )
    .await
    .unwrap();

    #[cfg(target_os = "linux")]
    assert_eq!(result.strategy, TransferStrategy::ReflinkPatch);
    #[cfg(not(target_os = "linux"))]
    assert_eq!(result.strategy, TransferStrategy::NativeWholeCopy);
    assert_eq!(std::fs::read(fixture.dest_file()).unwrap(), source_content);
}

#[tokio::test]
async fn snapshot_expectations_detect_mid_transfer_edits() {
    let fixture = Fixture::new();
    std::fs::write(fixture.source_file(), b"NEW!").unwrap();
    std::fs::write(fixture.dest_file(), b"OLD!").unwrap();
    let identity = TransferIdentity {
        source: SourceExpectation::SnapshotAtOpen,
        destination: ExpectedDestination::SnapshotAtOpen,
    };
    let source_file = fixture.source_file();
    let racing = hook(move || std::fs::write(&source_file, b"RACED").unwrap());

    let error = transfer_file_with_hook(
        &fixture.source_endpoint(),
        Path::new(NAME),
        &fixture.dest_endpoint(),
        Path::new(NAME),
        options(identity, true),
        racing,
    )
    .await
    .unwrap_err();

    assert!(matches!(error, SyncError::SourceChanged { .. }));
    assert_eq!(std::fs::read(fixture.dest_file()).unwrap(), b"OLD!");
}

/// A preservation payload that cannot be applied aborts staging: the old
/// destination survives and no temp file is left behind.
#[tokio::test]
async fn preservation_failure_aborts_and_preserves_destination() {
    let fixture = Fixture::new();
    std::fs::write(fixture.source_file(), b"NEW!").unwrap();
    std::fs::write(fixture.dest_file(), b"OLD!").unwrap();
    let identity = update_identity(&fixture);
    // Oversized attribute names fail in every setxattr implementation.
    let oversized = format!("user.{}", "x".repeat(300));
    let mut opts = options(identity, true);
    opts.preservation = Preservation {
        xattrs: Some(vec![(std::ffi::OsString::from(oversized), vec![1_u8])]),
        acl: None,
    };

    let error = transfer_file(
        &fixture.source_endpoint(),
        Path::new(NAME),
        &fixture.dest_endpoint(),
        Path::new(NAME),
        opts,
    )
    .await
    .unwrap_err();

    assert!(matches!(error, SyncError::Io(_)));
    assert_eq!(std::fs::read(fixture.dest_file()).unwrap(), b"OLD!");
    assert_eq!(fixture.dest_entries(), 1);
}

/// Preservation is applied to staging before commit, so the committed
/// destination already carries the source's attributes.
#[tokio::test]
async fn preservation_is_applied_before_commit() {
    let fixture = Fixture::new();
    std::fs::write(fixture.source_file(), b"NEW!").unwrap();
    xattr::set(fixture.source_file(), "user.sy_test", b"v").unwrap();
    let identity = create_identity(&fixture);
    let mut opts = options(identity, false);
    opts.preservation = Preservation {
        // A complete native source set includes mandatory security labels.
        xattrs: Some(
            fixture
                .source_endpoint()
                .read_xattrs(Path::new(NAME))
                .await
                .unwrap(),
        ),
        acl: None,
    };

    transfer_file(
        &fixture.source_endpoint(),
        Path::new(NAME),
        &fixture.dest_endpoint(),
        Path::new(NAME),
        opts,
    )
    .await
    .unwrap();

    assert_eq!(std::fs::read(fixture.dest_file()).unwrap(), b"NEW!");
    let value = xattr::get(fixture.dest_file(), "user.sy_test").unwrap();
    assert_eq!(value.as_deref(), Some(&b"v"[..]));
}

/// Unparseable ACL text aborts staging rather than committing bare
/// content with broken protection.
#[cfg(all(unix, feature = "acl"))]
#[tokio::test]
async fn invalid_acl_preservation_aborts() {
    let fixture = Fixture::new();
    std::fs::write(fixture.source_file(), b"NEW!").unwrap();
    std::fs::write(fixture.dest_file(), b"OLD!").unwrap();
    let identity = update_identity(&fixture);
    let mut opts = options(identity, true);
    opts.preservation = Preservation {
        xattrs: None,
        acl: Some("not an acl entry".to_string()),
    };

    let error = transfer_file(
        &fixture.source_endpoint(),
        Path::new(NAME),
        &fixture.dest_endpoint(),
        Path::new(NAME),
        opts,
    )
    .await
    .unwrap_err();

    assert!(matches!(error, SyncError::Io(_)));
    assert_eq!(std::fs::read(fixture.dest_file()).unwrap(), b"OLD!");
    assert_eq!(fixture.dest_entries(), 1);
}

#[tokio::test]
async fn unverified_expectations_still_transfer() {
    let fixture = Fixture::new();
    std::fs::write(fixture.source_file(), b"NEW!").unwrap();
    std::fs::write(fixture.dest_file(), b"OLD!").unwrap();

    transfer_file(
        &fixture.source_endpoint(),
        Path::new(NAME),
        &fixture.dest_endpoint(),
        Path::new(NAME),
        options(TransferIdentity::unverified(), true),
    )
    .await
    .unwrap();

    assert_eq!(std::fs::read(fixture.dest_file()).unwrap(), b"NEW!");
}
