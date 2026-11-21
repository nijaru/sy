//! Descriptor-free completion of an actual input, separate from name authority
//! and destination publication. Only explicit verified close supplies a version.
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ClosedInput {
    pub version: Option<[u8; 32]>,
    pub preservation: Option<[u8; 32]>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct CopiedInput {
    pub input: ClosedInput,
    pub digest: [u8; 32],
}

impl ClosedInput {
    pub(crate) fn with_integrity(self, digest: Option<[u8; 32]>) -> Option<CopiedInput> {
        digest.map(|digest| CopiedInput {
            input: self,
            digest,
        })
    }
}

pub(super) fn preservation_digest(
    metadata: &super::FileMetadata,
    preservation: &mut super::io::Preservation,
    flags: Option<u32>,
) -> [u8; 32] {
    let mut hash = blake3::Hasher::new();
    hash.update(b"sy/captured-source-preservation/v1\0");
    hash.update(&metadata.size.to_le_bytes());
    #[cfg(unix)]
    hash.update(&metadata.mode.to_le_bytes());
    let (before_epoch, modified) = match metadata.modified.duration_since(std::time::UNIX_EPOCH) {
        Ok(duration) => (false, duration),
        Err(error) => (true, error.duration()),
    };
    hash.update(&[u8::from(before_epoch)]);
    hash.update(&modified.as_secs().to_le_bytes());
    hash.update(&modified.subsec_nanos().to_le_bytes());
    // Presence is the requested selection, including satisfied-empty captures.
    hash.update(&[u8::from(preservation.xattrs.is_some())]);
    if let Some(attributes) = &mut preservation.xattrs {
        attributes.sort_unstable_by(|left, right| {
            left.0.as_encoded_bytes().cmp(right.0.as_encoded_bytes())
        });
        hash.update(&(attributes.len() as u64).to_le_bytes());
        for (name, value) in attributes {
            field(&mut hash, name.as_encoded_bytes());
            field(&mut hash, value);
        }
    }
    hash.update(&[u8::from(preservation.acl.is_some())]);
    if let Some(acl) = &preservation.acl {
        field(&mut hash, acl.as_bytes());
    }
    hash.update(&[u8::from(flags.is_some())]);
    if let Some(flags) = flags {
        hash.update(&flags.to_le_bytes());
    }
    *hash.finalize().as_bytes()
}

fn field(hash: &mut blake3::Hasher, value: &[u8]) {
    hash.update(&(value.len() as u64).to_le_bytes());
    hash.update(value);
}
