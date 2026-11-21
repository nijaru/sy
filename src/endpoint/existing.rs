//! Handle-bound proof for removing a source whose destination already exists.
#[cfg(test)]
use crate::endpoint::local_identity::metadata_identity;
use crate::endpoint::receipt::VerifiedExistingDestinationReceipt;
#[cfg(test)]
use crate::engine::domain::EntryKind;
use crate::engine::domain::{Entry, RelativePath};
use crate::rooted_fs::{RootedFs, RootedFsError};
use std::io::Read;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct FingerprintOptions {
    pub permissions: bool,
    pub times: bool,
    pub xattrs: bool,
    pub acls: bool,
    pub bsd_flags: bool,
}

impl FingerprintOptions {
    pub(crate) const fn buffered_bytes(self) -> u64 {
        // Include bounded metadata sets, encoding validation and container overhead.
        64 * 1024
            + if self.xattrs {
                4 * crate::protocol::MAX_FRAME_PAYLOAD as u64
            } else {
                0
            }
            + if self.acls {
                4 * crate::protocol::MAX_ACL_TEXT_BYTES as u64
            } else {
                0
            }
    }

    pub(crate) const fn bits(self) -> u8 {
        self.permissions as u8
            | (self.times as u8) << 1
            | (self.xattrs as u8) << 2
            | (self.acls as u8) << 3
            | (self.bsd_flags as u8) << 4
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExistingFingerprint {
    pub content: [u8; 32],
    pub preservation: [u8; 32],
    pub binding: [u8; 32],
    pub(crate) version: Option<[u8; 32]>,
}

#[derive(Debug, thiserror::Error)]
pub enum ExistingDestinationError {
    #[error(transparent)]
    Input(#[from] crate::error::SyncError),
    #[error(transparent)]
    Rooted(#[from] RootedFsError),
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error("existing-destination verification worker failed: {0}")]
    Worker(String),
    #[error("source and destination namespace bindings are indistinguishable at {0}; refusing source removal")]
    SameBinding(RelativePath),
    #[error("invalid preservation selection")]
    InvalidSelection,
    #[error("source removal requires matching regular-file observations with identities at {0}")]
    MissingObservation(RelativePath),
    #[error("entry changed since observation at {0}")]
    ObservationChanged(RelativePath),
    #[error("destination content no longer matches source at {0}")]
    ContentMismatch(RelativePath),
    #[error("destination does not preserve the requested source metadata at {0}")]
    PreservationMismatch(RelativePath),
}

pub type Result<T> = std::result::Result<T, ExistingDestinationError>;

pub(crate) async fn observed_flags(
    root: super::source_root::SourceRoot,
    source: Entry,
) -> Result<u32> {
    let expected = source
        .identity
        .ok_or_else(|| ExistingDestinationError::MissingObservation(source.path.clone()))?;
    let capture = root.rooted().admit_source_capture().await?;
    tokio::task::spawn_blocking(move || {
        let _capture = capture;
        root.validate_blocking()?;
        let value =
            root.rooted()
                .read_observed_bsd_flags_blocking(&source.path, source.kind, expected)?;
        root.validate_blocking()?;
        Ok::<_, RootedFsError>(value)
    })
    .await
    .map_err(|error| ExistingDestinationError::Worker(error.to_string()))?
    .map_err(ExistingDestinationError::from)
}

pub(crate) async fn observed_xattrs(
    root: super::source_root::SourceRoot,
    source: Entry,
) -> Result<Vec<(std::ffi::OsString, Vec<u8>)>> {
    let capture = root.rooted().admit_source_capture().await?;
    tokio::task::spawn_blocking(move || {
        let _capture = capture;
        root.validate_blocking()?;
        let value = observed_xattrs_blocking(&root.rooted(), &source)?;
        root.validate_blocking()?;
        Ok(value)
    })
    .await
    .map_err(|error| ExistingDestinationError::Worker(error.to_string()))?
}

pub(crate) async fn observed_acl(
    root: super::source_root::SourceRoot,
    source: Entry,
) -> Result<Option<String>> {
    let capture = root.rooted().admit_source_capture().await?;
    tokio::task::spawn_blocking(move || {
        let _capture = capture;
        root.validate_blocking()?;
        let value = observed_acl_blocking(&root.rooted(), &source)?;
        root.validate_blocking()?;
        Ok(value)
    })
    .await
    .map_err(|error| ExistingDestinationError::Worker(error.to_string()))?
}

pub(crate) async fn fingerprint(
    rooted: RootedFs,
    entry: Entry,
    options: FingerprintOptions,
) -> Result<ExistingFingerprint> {
    let capture = rooted.admit_source_capture().await?;
    tokio::task::spawn_blocking(move || {
        let _capture = capture;
        fingerprint_blocking(&rooted, &entry, options)
    })
    .await
    .map_err(|error| ExistingDestinationError::Worker(error.to_string()))?
}

fn validate_file(
    rooted: &RootedFs,
    file: &std::fs::File,
    entry: &Entry,
) -> Result<std::fs::Metadata> {
    let changed = || ExistingDestinationError::ObservationChanged(entry.path.clone());
    if !entry.is_file() {
        return Err(changed());
    }
    let expected = entry.identity.ok_or_else(changed)?;
    let metadata = rooted
        .observed_regular_metadata_blocking(file, &entry.path, expected)
        .map_err(|error| match error {
            RootedFsError::DestinationChanged(_) => changed(),
            error => error.into(),
        })?;
    if metadata.len() != entry.size {
        return Err(changed());
    }
    Ok(metadata)
}

pub(crate) fn validate_path(rooted: &RootedFs, entry: &Entry) -> Result<()> {
    rooted.verify_source_root_path_blocking()?;
    rooted.validate_source_observation_blocking(&entry.path)?;
    if entry.identity.is_none()
        || rooted.path_identity_blocking(&entry.path)? != entry.identity.map(|id| (entry.kind, id))
    {
        return Err(ExistingDestinationError::ObservationChanged(
            entry.path.clone(),
        ));
    }
    Ok(())
}

fn observed_xattrs_blocking(
    rooted: &RootedFs,
    entry: &Entry,
) -> Result<Vec<(std::ffi::OsString, Vec<u8>)>> {
    let file = rooted.open_observed_regular_blocking(&entry.path)?;
    validate_file(rooted, &file, entry)?;
    let attrs = rooted.read_open_file_xattrs_blocking(&file, &entry.path)?;
    validate_file(rooted, &file, entry)?;
    Ok(attrs)
}

fn observed_acl_blocking(rooted: &RootedFs, entry: &Entry) -> Result<Option<String>> {
    let file = rooted.open_observed_regular_blocking(&entry.path)?;
    validate_file(rooted, &file, entry)?;
    let acl = rooted.read_open_file_acl_blocking(&file, &entry.path)?;
    validate_file(rooted, &file, entry)?;
    Ok(acl)
}

/// Hash exactly the observed byte count and reject either truncation or growth.
/// The caller owns initial/final handle and namespace observation validation.
/// A growing file cannot turn this into an unbounded read-until-EOF workload.
pub(crate) fn hash_observed_bytes(
    reader: &mut impl Read,
    size: u64,
    path: &RelativePath,
) -> Result<[u8; 32]> {
    let mut content = blake3::Hasher::new();
    let mut buffer = [0_u8; 64 * 1024];
    let mut remaining = size;
    while remaining != 0 {
        let limit = usize::try_from(remaining.min(buffer.len() as u64))
            .map_err(|_| ExistingDestinationError::ObservationChanged(path.clone()))?;
        let read = match reader.read(&mut buffer[..limit]) {
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            result => result?,
        };
        if read == 0 {
            return Err(ExistingDestinationError::ObservationChanged(path.clone()));
        }
        content.update(&buffer[..read]);
        remaining -= read as u64;
    }
    let mut extra = [0];
    loop {
        match reader.read(&mut extra) {
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Ok(0) => return Ok(*content.finalize().as_bytes()),
            Ok(_) => return Err(ExistingDestinationError::ObservationChanged(path.clone())),
            Err(error) => return Err(error.into()),
        }
    }
}

fn fingerprint_blocking(
    rooted: &RootedFs,
    entry: &Entry,
    options: FingerprintOptions,
) -> Result<ExistingFingerprint> {
    rooted.verify_source_root_path_blocking()?;
    #[cfg(unix)]
    if rooted.is_source_authority() {
        return fingerprint_source_blocking(rooted, entry, options);
    }
    let file = rooted.open_observed_regular_blocking(&entry.path)?;
    let metadata = validate_file(rooted, &file, entry)?;
    let version = super::local_identity::metadata_identity(&metadata, entry.kind);
    #[cfg(not(unix))]
    let _ = &metadata;
    let content = hash_observed_bytes(&mut &file, entry.size, &entry.path)?;

    let captured = super::io::Preservation {
        xattrs: options
            .xattrs
            .then(|| rooted.read_open_file_xattrs_blocking(&file, &entry.path))
            .transpose()?,
        acl: options
            .acls
            .then(|| rooted.read_open_file_acl_blocking(&file, &entry.path))
            .transpose()?
            .map(|acl| acl.unwrap_or_default()),
    };
    let flags = if options.bsd_flags {
        #[cfg(target_os = "macos")]
        {
            use std::os::macos::fs::MetadataExt;
            Some(metadata.st_flags())
        }
        #[cfg(not(target_os = "macos"))]
        return Err(RootedFsError::UnsupportedPlatform.into());
    } else {
        None
    };
    let preservation = preservation_hash(&metadata, options, captured, flags)?;
    // The held handle and rooted name must still match the scan or its exact
    // recorded own retirement. No fresh stat can advance this authority.
    validate_file(rooted, &file, entry)?;
    rooted.verify_source_root_path_blocking()?;
    if super::local_identity::metadata_identity(&file.metadata()?, entry.kind) != version {
        return Err(ExistingDestinationError::ObservationChanged(
            entry.path.clone(),
        ));
    }
    Ok(ExistingFingerprint {
        content,
        preservation,
        binding: rooted.entry_binding_blocking(&entry.path)?,
        version: version.map(|identity| *identity.as_bytes()),
    })
}

#[cfg(unix)]
fn fingerprint_source_blocking(
    rooted: &RootedFs,
    entry: &Entry,
    options: FingerprintOptions,
) -> Result<ExistingFingerprint> {
    let expected = entry
        .identity
        .ok_or_else(|| ExistingDestinationError::MissingObservation(entry.path.clone()))?;
    let input = super::native_source::NativeSource::new(
        rooted.open_source_input_blocking(&entry.path)?,
        Some(rooted.clone()),
        entry.path.clone(),
    )?;
    if !entry.is_file()
        || input.metadata().size != entry.size
        || rooted.source_file_identity_blocking(input.file())? != Some(expected)
    {
        return Err(rooted.changed_source_read(&entry.path).into());
    }
    let capture = super::source_capture::SourceCapture::capture_blocking(
        input,
        super::source_capture::CaptureRequest {
            preservation: super::io::PreservationRequest {
                xattrs: options.xattrs,
                acl: options.acls,
            },
            flags: options.bsd_flags,
        },
    )?;
    let (input, captured, flags) = capture.into_native_parts();
    let (input, (content, metadata)) = input.read(|file| {
        Ok((
            hash_observed_bytes(&mut &*file, entry.size, &entry.path),
            file.metadata()?,
        ))
    })?;
    let content = content?;
    let preservation = preservation_hash(&metadata, options, captured, flags)?;
    let binding = rooted.entry_binding_blocking(&entry.path)?;
    let closed = input.finish()?;
    Ok(ExistingFingerprint {
        content,
        preservation,
        binding,
        version: closed.version,
    })
}

fn preservation_hash(
    metadata: &std::fs::Metadata,
    options: FingerprintOptions,
    mut captured: super::io::Preservation,
    flags: Option<u32>,
) -> Result<[u8; 32]> {
    #[cfg(not(unix))]
    let _ = metadata;
    let mut hash = blake3::Hasher::new();
    hash.update(b"sy-existing-preservation-v1\0");
    hash.update(&[options.bits()]);
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if options.permissions {
            hash.update(&(metadata.mode() & 0o7777).to_le_bytes());
        }
        if options.times {
            hash.update(&metadata.mtime().to_le_bytes());
            hash.update(&metadata.mtime_nsec().to_le_bytes());
        }
    }
    #[cfg(not(unix))]
    if options.permissions || options.times {
        return Err(RootedFsError::UnsupportedPlatform.into());
    }
    if options.xattrs {
        let attrs = captured
            .xattrs
            .as_mut()
            .ok_or(ExistingDestinationError::InvalidSelection)?;
        attrs.sort_unstable_by(|(left, _), (right, _)| left.cmp(right));
        hash.update(&(attrs.len() as u64).to_le_bytes());
        for (name, value) in attrs {
            hash_field(&mut hash, &crate::engine::native_path::encode(name));
            hash_field(&mut hash, value);
        }
    }
    if options.acls {
        let acl = captured
            .acl
            .as_ref()
            .ok_or(ExistingDestinationError::InvalidSelection)?;
        if acl.is_empty() {
            hash.update(&[0]);
        } else {
            hash.update(&[1]);
            hash_field(&mut hash, acl.as_bytes());
        }
    }
    if options.bsd_flags {
        hash.update(
            &flags
                .ok_or(ExistingDestinationError::InvalidSelection)?
                .to_le_bytes(),
        );
    }
    Ok(*hash.finalize().as_bytes())
}

fn hash_field(hasher: &mut blake3::Hasher, bytes: &[u8]) {
    hasher.update(&(bytes.len() as u64).to_le_bytes());
    hasher.update(bytes);
}

pub(crate) fn receipt(
    source: &Entry,
    destination: &Entry,
    source_fingerprint: ExistingFingerprint,
    destination_fingerprint: ExistingFingerprint,
) -> Result<VerifiedExistingDestinationReceipt> {
    if !source.is_file() || !destination.is_file() {
        return Err(ExistingDestinationError::MissingObservation(
            source.path.clone(),
        ));
    }
    let source_identity = source
        .identity
        .ok_or_else(|| ExistingDestinationError::MissingObservation(source.path.clone()))?;
    let destination_identity = destination
        .identity
        .ok_or_else(|| ExistingDestinationError::MissingObservation(destination.path.clone()))?;
    if source_fingerprint.binding == destination_fingerprint.binding {
        return Err(ExistingDestinationError::SameBinding(source.path.clone()));
    }
    if source_fingerprint.content != destination_fingerprint.content {
        return Err(ExistingDestinationError::ContentMismatch(
            source.path.clone(),
        ));
    }
    if source_fingerprint.preservation != destination_fingerprint.preservation {
        return Err(ExistingDestinationError::PreservationMismatch(
            source.path.clone(),
        ));
    }
    Ok(VerifiedExistingDestinationReceipt::new(
        source.path.clone(),
        destination.path.clone(),
        source_identity,
        destination_identity,
        source_fingerprint,
    ))
}

/// The caller owns destination authorization; this helper confines source unlink.
pub(crate) fn remove_observed_source_blocking(rooted: &RootedFs, source: &Entry) -> Result<()> {
    validate_path(rooted, source)?;
    let expected = source
        .identity
        .ok_or_else(|| ExistingDestinationError::MissingObservation(source.path.clone()))?;
    rooted.remove_source_blocking(&source.path, expected)?;
    Ok(())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::engine::domain::Timestamp;

    async fn remove_existing_at_barrier(
        rooted: RootedFs,
        source: Entry,
        receipt: VerifiedExistingDestinationReceipt,
        destination: RootedFs,
    ) -> std::io::Result<()> {
        let journal = crate::engine::source_removals::SourceRemovalJournal::default();
        journal
            .append_existing(&source, &receipt)
            .await
            .map_err(std::io::Error::other)?;
        let root = crate::endpoint::source_root::SourceRoot::from_rooted(rooted)
            .map_err(std::io::Error::other)?;
        let source_rooted = root.rooted();
        journal
            .replay(root, |proof| {
                let source = source_rooted.clone();
                let destination = destination.clone();
                async move {
                    tokio::task::spawn_blocking(move || {
                        proof.revalidate_local_blocking(&source, &destination)
                    })
                    .await
                    .map_err(std::io::Error::other)?
                }
            })
            .await
            .map(|_| ())
            .map_err(std::io::Error::other)
    }

    #[test]
    fn observed_byte_hash_rejects_truncation_and_unbounded_growth() {
        let path = RelativePath::new("file").unwrap();
        for (payload, size, valid) in [
            (&b""[..], 0, true),
            (&b"bytes"[..], 5, true),
            (&b"bytes"[..], 4, false),
            (&b"bytes"[..], 6, false),
        ] {
            let result = hash_observed_bytes(&mut std::io::Cursor::new(payload), size, &path);
            if valid {
                assert_eq!(result.unwrap(), *blake3::hash(payload).as_bytes());
            } else {
                assert!(matches!(
                    result,
                    Err(ExistingDestinationError::ObservationChanged(_))
                ));
            }
        }
        struct GrowingReader {
            bytes: u64,
        }
        impl std::io::Read for GrowingReader {
            fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
                self.bytes += buffer.len() as u64;
                // Bound failed-test cleanup too: a read-until-EOF regression
                // fails this assertion instead of stranding a worker forever.
                assert!(
                    self.bytes <= 1024 * 1024 + 1,
                    "hashing chased growth beyond the observed extent"
                );
                buffer.fill(b'x');
                Ok(buffer.len())
            }
        }
        let mut growing = GrowingReader { bytes: 0 };
        assert!(matches!(
            hash_observed_bytes(&mut growing, 1024 * 1024, &path),
            Err(ExistingDestinationError::ObservationChanged(_))
        ));
        assert_eq!(growing.bytes, 1024 * 1024 + 1);
    }

    fn observe_file(root: &std::path::Path, name: &str) -> Entry {
        let metadata = std::fs::metadata(root.join(name)).unwrap();
        let mut entry = Entry::file(
            RelativePath::new(name).unwrap(),
            metadata.len(),
            Timestamp::UNIX_EPOCH,
        );
        entry.identity = metadata_identity(&metadata, EntryKind::File);
        entry
    }

    fn observe_source_file(root: &std::path::Path, name: &str) -> Entry {
        let mut entry = observe_file(root, name);
        entry.identity = crate::endpoint::source_identity::metadata_identity(
            &std::fs::metadata(root.join(name)).unwrap(),
            EntryKind::File,
        );
        entry
    }

    fn retired_destination() -> (
        tempfile::TempDir,
        RootedFs,
        Entry,
        ExistingFingerprint,
        std::fs::File,
    ) {
        use std::io::Write;
        let directory = tempfile::tempdir().unwrap();
        std::fs::write(directory.path().join("a"), b"kept bytes").unwrap();
        std::fs::hard_link(directory.path().join("a"), directory.path().join("b")).unwrap();
        let rooted = RootedFs::open_blocking_for_worker(directory.path().to_path_buf()).unwrap();
        let entry = observe_file(directory.path(), "b");
        let held = rooted.open_regular_blocking(&entry.path).unwrap();
        let before = fingerprint_blocking(&rooted, &entry, FingerprintOptions::default()).unwrap();
        let mut replacement = rooted
            .begin_staged_file_with_expectation_blocking(
                &RelativePath::new("a").unwrap(),
                crate::endpoint::ExpectedDestination::Unchanged(entry.identity.unwrap()),
            )
            .unwrap();
        replacement.file_mut().write_all(b"new bytes").unwrap();
        replacement
            .commit()
            .unwrap()
            .finalize_blocking(None)
            .unwrap();
        (directory, rooted, entry, before, held)
    }

    #[test]
    fn fingerprints_accept_own_retirement_but_not_foreign_held_inode_edits() {
        use xattr::FileExt;
        for foreign_edit in [false, true] {
            let (_directory, rooted, entry, before, held) = retired_destination();
            if foreign_edit {
                held.set_xattr("user.sy-foreign", b"foreign").unwrap();
            }
            let after = fingerprint_blocking(&rooted, &entry, FingerprintOptions::default());
            if foreign_edit {
                assert!(matches!(
                    after,
                    Err(ExistingDestinationError::ObservationChanged(_))
                ));
            } else {
                let after = after.unwrap();
                assert_eq!(after.content, before.content);
                assert_eq!(after.preservation, before.preservation);
                assert_eq!(after.binding, before.binding);
                assert_ne!(
                    after.version, before.version,
                    "retirement changes the strict observed version, not content parity"
                );
            }
        }
    }

    #[tokio::test]
    async fn final_existing_destination_check_uses_retirement_not_fresh_stat_authority() {
        use xattr::FileExt;
        for foreign_edit in [false, true] {
            let (_directory, destination_rooted, destination, destination_fingerprint, held) =
                retired_destination();
            let source_directory = tempfile::tempdir().unwrap();
            std::fs::write(source_directory.path().join("input"), b"kept bytes").unwrap();
            let source = observe_source_file(source_directory.path(), "input");
            let source_rooted = crate::endpoint::source_root::SourceRoot::open(
                source_directory.path().to_path_buf(),
            )
            .await
            .unwrap()
            .rooted();
            crate::rooted_fs::test_source::scan(&source_rooted).await;
            let source_fingerprint = fingerprint(
                source_rooted.clone(),
                source.clone(),
                FingerprintOptions::default(),
            )
            .await
            .unwrap();
            let receipt = receipt(
                &source,
                &destination,
                source_fingerprint,
                destination_fingerprint,
            )
            .unwrap();
            if foreign_edit {
                held.set_xattr("user.sy-foreign", b"foreign").unwrap();
            }
            let result =
                remove_existing_at_barrier(source_rooted, source, receipt, destination_rooted)
                    .await;
            if foreign_edit {
                assert!(result.is_err());
                assert_eq!(
                    std::fs::read(source_directory.path().join("input")).unwrap(),
                    b"kept bytes"
                );
            } else {
                result.unwrap();
                assert!(!source_directory.path().join("input").exists());
            }
        }
    }

    #[tokio::test]
    async fn renamed_parity_receipt_keeps_source_and_destination_addresses_distinct() {
        for hardlinked in [false, true] {
            let root = tempfile::TempDir::new().unwrap();
            std::fs::write(root.path().join("input"), b"keep at destination").unwrap();
            if hardlinked {
                std::fs::hard_link(root.path().join("input"), root.path().join("renamed")).unwrap();
            } else {
                std::fs::write(root.path().join("renamed"), b"keep at destination").unwrap();
            }
            let source = observe_source_file(root.path(), "input");
            let destination = observe_file(root.path(), "renamed");
            let destination_rooted = RootedFs::open(root.path().to_path_buf()).await.unwrap();
            let rooted = crate::endpoint::source_root::SourceRoot::open(root.path().to_path_buf())
                .await
                .unwrap()
                .rooted();
            crate::rooted_fs::test_source::scan(&rooted).await;
            let options = FingerprintOptions::default();
            let proof = receipt(
                &source,
                &destination,
                fingerprint(rooted.clone(), source.clone(), options)
                    .await
                    .unwrap(),
                fingerprint(destination_rooted.clone(), destination.clone(), options)
                    .await
                    .unwrap(),
            )
            .unwrap();
            // A hardlink has the same identity; that still cannot turn the
            // destination address into the source this receipt may unlink.
            assert!(remove_existing_at_barrier(
                rooted.clone(),
                destination,
                proof.clone(),
                destination_rooted.clone(),
            )
            .await
            .is_err());
            remove_existing_at_barrier(rooted.clone(), source, proof, destination_rooted)
                .await
                .unwrap();
            assert!(!root.path().join("input").exists());
            assert_eq!(
                std::fs::read(root.path().join("renamed")).unwrap(),
                b"keep at destination"
            );
        }
    }

    #[tokio::test]
    async fn renamed_parity_receipt_revalidates_destination_before_unlink() {
        let root = tempfile::TempDir::new().unwrap();
        for name in ["input", "renamed"] {
            std::fs::write(root.path().join(name), b"verified contents").unwrap();
        }
        let source = observe_source_file(root.path(), "input");
        let destination = observe_file(root.path(), "renamed");
        let destination_rooted = RootedFs::open(root.path().to_path_buf()).await.unwrap();
        let rooted = crate::endpoint::source_root::SourceRoot::open(root.path().to_path_buf())
            .await
            .unwrap()
            .rooted();
        crate::rooted_fs::test_source::scan(&rooted).await;
        let options = FingerprintOptions::default();
        let proof = receipt(
            &source,
            &destination,
            fingerprint(rooted.clone(), source.clone(), options)
                .await
                .unwrap(),
            fingerprint(destination_rooted.clone(), destination.clone(), options)
                .await
                .unwrap(),
        )
        .unwrap();
        std::fs::write(root.path().join("replacement"), b"raced destination").unwrap();
        std::fs::rename(root.path().join("replacement"), root.path().join("renamed")).unwrap();
        assert!(
            remove_existing_at_barrier(rooted.clone(), source, proof, destination_rooted)
                .await
                .is_err()
        );
        assert_eq!(
            std::fs::read(root.path().join("input")).unwrap(),
            b"verified contents"
        );
        assert_eq!(
            std::fs::read(root.path().join("renamed")).unwrap(),
            b"raced destination"
        );
    }

    #[tokio::test]
    async fn source_unlink_refuses_the_original_inode_through_a_raced_symlink_ancestor() {
        let source = tempfile::TempDir::new().unwrap();
        let outside = tempfile::TempDir::new().unwrap();
        std::fs::create_dir(source.path().join("parent")).unwrap();
        std::fs::write(source.path().join("parent/file"), b"keep").unwrap();
        let metadata = std::fs::metadata(source.path().join("parent/file")).unwrap();
        let mut entry = Entry::file(
            RelativePath::new("parent/file").unwrap(),
            metadata.len(),
            Timestamp::UNIX_EPOCH,
        );
        entry.identity = metadata_identity(&metadata, EntryKind::File);
        let rooted = RootedFs::open(source.path().to_path_buf()).await.unwrap();
        std::fs::rename(source.path().join("parent"), outside.path().join("parent")).unwrap();
        std::os::unix::fs::symlink(outside.path().join("parent"), source.path().join("parent"))
            .unwrap();
        assert_eq!(
            entry.identity,
            metadata_identity(
                &std::fs::metadata(outside.path().join("parent/file")).unwrap(),
                EntryKind::File
            )
        );
        assert!(remove_observed_source_blocking(&rooted, &entry).is_err());
        assert_eq!(
            std::fs::read(outside.path().join("parent/file")).unwrap(),
            b"keep"
        );
    }
}
