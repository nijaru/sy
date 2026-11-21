//! SOURCE-owned object versions, derived only while capturing originals.
//! Local physical instances, not potentially colliding global coordinates,
//! determine coalescing. Records share the catalogue's checked private map.
use super::*;
use crate::rooted_fs::storage_identity::{CanonicalObjectKey, QualifiedLocalView, StorageFamily};
use std::os::fd::BorrowedFd;

#[derive(Clone, Copy, Default)]
pub(super) struct ObjectIds {
    pub named: Option<[u8; 32]>,
    pub effective: Option<[u8; 32]>,
}

// Device is only a discriminator within this SOURCE owner's native kernel.
// It is never exported as a cross-host separation certificate. Qualification
// supplies backend, view, subvolume and numeric object coordinates first.
fn local_id(object: CanonicalObjectKey, native: NativeObservation) -> [u8; 32] {
    let mut hash = blake3::Hasher::new();
    hash.update(b"sy/source-object/local-instance/v1\0");
    hash.update(&[match object.storage().family() {
        StorageFamily::Ext => 0,
        StorageFamily::Xfs => 1,
        StorageFamily::Btrfs => 2,
        StorageFamily::Apfs => 3,
    }]);
    hash.update(object.storage().uuid());
    for field in [native.device, object.scope(), object.inode(), native.kind] {
        hash.update(&field.to_le_bytes());
    }
    *hash.finalize().as_bytes()
}

pub(super) fn qualify(
    fd: RawFd,
    object: Option<NativeObjectKey>,
    native: NativeObservation,
) -> Result<Option<[u8; 32]>> {
    let Some(object) = object else {
        return Ok(None);
    };
    // SAFETY: the caller retains the actual captured parent/root descriptor
    // throughout this synchronous query. This does not open SOURCE payloads.
    let fd = unsafe { BorrowedFd::borrow_raw(fd) };
    let Some(view) = QualifiedLocalView::from_fd(fd)? else {
        return Ok(None);
    };
    let Some(object) = view.canonicalize(&object.0) else {
        return Ok(None);
    };
    // Two native queries in a name/stat race must not bind one object's
    // coordinates to another object's strict version.
    if object.inode() != native.inode {
        return Err(invalid().into());
    }
    Ok(Some(local_id(object, native)))
}

impl ObjectIds {
    pub(super) fn capture(
        parent: RawFd,
        original: &Observation,
        terminal: Option<&TerminalBinding>,
    ) -> Result<Self> {
        let named = qualify(parent, original.object_key, original.named)?;
        let effective = if original.followed {
            let terminal = terminal.ok_or_else(invalid)?;
            qualify(
                terminal.parent.as_raw_fd(),
                terminal.object_key,
                original.effective,
            )?
        } else {
            named
        };
        Ok(Self { named, effective })
    }

    pub(super) fn selected(
        parent: RawFd,
        original: &Observation,
        effective_parent: RawFd,
    ) -> Result<Self> {
        Ok(Self {
            named: qualify(parent, original.object_key, original.named)?,
            effective: qualify(
                effective_parent,
                original.followed_object_key,
                original.effective,
            )?,
        })
    }

    pub(super) fn root(
        fd: RawFd,
        native: NativeObservation,
        key: Option<NativeObjectKey>,
    ) -> Result<Self> {
        let named = qualify(fd, key, native)?;
        Ok(Self {
            named,
            effective: named,
        })
    }

    pub(super) fn encode(self, bytes: &mut Vec<u8>) {
        bytes.extend_from_slice(&self.named.unwrap_or([0; 32]));
        bytes.extend_from_slice(&self.effective.unwrap_or([0; 32]));
    }

    pub(super) fn decode(bytes: &mut &[u8]) -> io::Result<Self> {
        let named = take(bytes)?;
        let effective = take(bytes)?;
        Ok(Self {
            named: (named != [0; 32]).then_some(named),
            effective: (effective != [0; 32]).then_some(effective),
        })
    }
}

fn unqualified_id(ordinal: u64, effective: bool) -> [u8; 32] {
    let mut hash = blake3::Hasher::new();
    hash.update(b"sy/source-object/unqualified-original/v1\0");
    hash.update(&ordinal.to_le_bytes());
    hash.update(&[u8::from(effective)]);
    *hash.finalize().as_bytes()
}

fn effective_id(original: &Observation, ordinal: u64) -> [u8; 32] {
    original
        .objects
        .effective
        .unwrap_or_else(|| unqualified_id(ordinal, original.followed))
}

impl Catalogue {
    pub(super) fn capture_object_versions(&mut self, original: &Observation) -> Result<()> {
        let path = self.original_path(
            if self.count == 0 {
                [0; 32]
            } else {
                key(original.parent, &original.name)
            },
            original,
        )?;
        self.check_initial_compatibility(original.named, &path)?;
        if original.followed {
            self.check_initial_compatibility(original.effective, &path)?;
        }
        let named = original
            .objects
            .named
            .unwrap_or_else(|| unqualified_id(self.count, false));
        self.capture_object_version(named, original.named, &path)?;
        self.capture_object_version(
            effective_id(original, self.count),
            original.effective,
            &path,
        )
    }

    // Unqualified metadata coordinates can only refuse incompatible original
    // observations, never coalesce versions or authorize effects.
    // Keep this separate from qualified physical-instance equivalence: unknown
    // native queries must not let a later alias choose a fresh initial version.
    fn check_initial_compatibility(
        &mut self,
        native: NativeObservation,
        path: &Path,
    ) -> Result<()> {
        if native.kind == libc::S_IFDIR as u64 {
            return Ok(());
        }
        let mut hash = blake3::Hasher::new();
        hash.update(b"sy/source-object/potential-initial-version/v1\0");
        for field in [native.device, native.inode, native.kind] {
            hash.update(&field.to_le_bytes());
        }
        let id = *hash.finalize().as_bytes();
        match self.index_record(id)? {
            None => self.set_index_record(id, IndexRecord::InitialVersion(native.version)),
            Some(IndexRecord::InitialVersion(version)) if version == native.version => Ok(()),
            Some(IndexRecord::InitialVersion(_)) => Err(self.changed(path.to_path_buf())),
            Some(_) => Err(invalid().into()),
        }
    }

    fn capture_object_version(
        &mut self,
        id: [u8; 32],
        native: NativeObservation,
        path: &Path,
    ) -> Result<()> {
        match self.index_record(id)? {
            None => self.set_index_record(id, IndexRecord::ObjectVersion(native.version)),
            Some(IndexRecord::ObjectVersion(version)) if version == native.version => Ok(()),
            Some(IndexRecord::ObjectVersion(_)) => Err(self.changed(path.to_path_buf())),
            Some(_) => Err(invalid().into()),
        }
    }

    pub(super) fn original_data_version(
        &mut self,
        original: &Observation,
        ordinal: u64,
    ) -> Result<[u8; 32]> {
        match self.index_record(effective_id(original, ordinal))? {
            Some(IndexRecord::ObjectVersion(version)) if version == original.effective.version => {
                Ok(version)
            }
            _ => Err(invalid().into()),
        }
    }
}

// Capture keeps the resolved terminal parent only through qualification. No FD
// or per-object resident registry survives the original catalogue append.
pub(super) fn inspect_captured(
    root: ResolutionRoot<'_>,
    parent: RawFd,
    path: &Path,
    follow: bool,
) -> Result<Observation> {
    let (mut observed, _, terminal) = inspect_with_stat(root, parent, path, follow)?;
    observed.objects = ObjectIds::capture(parent, &observed, terminal.as_ref())?;
    Ok(observed)
}
