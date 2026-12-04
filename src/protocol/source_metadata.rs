//! One observation-bound demand request shared by source preservation RPCs.
use super::codec::{decode_control, encode_control};
use super::{ProtocolError, RelativeWirePath, Result, WireEntryKind, MAX_WIRE_PATH_BYTES};
use bytes::Bytes;
use serde::{Deserialize, Serialize};

// A three-byte path length, one entry-kind tag and the fixed observation identity.
pub(super) const MAX_SOURCE_METADATA_BYTES: usize = MAX_WIRE_PATH_BYTES + 3 + 1 + 32;

/// Source-only authority. Destination preservation belongs to `WireMetadata`
/// or directory finalization; there is no standalone path-based write request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct WireSourceMetadataRead {
    path: RelativeWirePath,
    kind: WireEntryKind,
    identity: [u8; 32],
}

impl WireSourceMetadataRead {
    pub fn new(path: RelativeWirePath, kind: WireEntryKind, identity: [u8; 32]) -> Result<Self> {
        if kind == WireEntryKind::Symlink {
            return Err(ProtocolError::InvalidMessage(
                "symlink preservation reads are unsupported",
            ));
        }
        Ok(Self {
            path,
            kind,
            identity,
        })
    }
    pub const fn path(&self) -> &RelativeWirePath {
        &self.path
    }
    pub const fn kind(&self) -> WireEntryKind {
        self.kind
    }
    pub const fn identity(&self) -> [u8; 32] {
        self.identity
    }

    pub fn encode(&self) -> Result<Bytes> {
        encode_control(self, MAX_SOURCE_METADATA_BYTES)
    }

    pub fn decode(payload: &[u8]) -> Result<Self> {
        decode_control(payload, MAX_SOURCE_METADATA_BYTES)
    }
}

impl<'de> Deserialize<'de> for WireSourceMetadataRead {
    fn deserialize<D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> std::result::Result<Self, D::Error> {
        let (path, kind, identity) = Deserialize::deserialize(deserializer)?;
        Self::new(path, kind, identity).map_err(serde::de::Error::custom)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn source_metadata_control_uses_typed_postcard_fields() {
        let path = RelativeWirePath::from_components([b"file\xff".as_slice()]).unwrap();
        for (tag, kind) in [(0_u8, WireEntryKind::File), (1, WireEntryKind::Directory)] {
            let request = WireSourceMetadataRead::new(path.clone(), kind, [7; 32]).unwrap();
            let payload = postcard::to_allocvec(&(path.as_encoded(), tag, [7_u8; 32])).unwrap();
            assert_eq!(request.encode().unwrap().as_ref(), payload);
            assert_eq!(WireSourceMetadataRead::decode(&payload).unwrap(), request);
            for len in 0..payload.len() {
                assert!(WireSourceMetadataRead::decode(&payload[..len]).is_err());
            }
            let mut trailing = payload;
            trailing.push(0);
            assert!(WireSourceMetadataRead::decode(&trailing).is_err());
        }
    }

    #[test]
    fn reads_reject_symlink_and_unknown_kinds_even_through_serde() {
        let path = RelativeWirePath::from_components([b"file".as_slice()]).unwrap();
        assert!(
            WireSourceMetadataRead::new(path.clone(), WireEntryKind::Symlink, [7; 32]).is_err()
        );
        for kind in 2..=u8::MAX {
            let payload = postcard::to_allocvec(&(path.as_encoded(), kind, [7_u8; 32])).unwrap();
            assert!(WireSourceMetadataRead::decode(&payload).is_err());
            // Direct Serde use cannot bypass the constructor's kind restriction.
            assert!(postcard::from_bytes::<WireSourceMetadataRead>(&payload).is_err());
        }
    }

    #[test]
    fn metadata_paths_are_canonical_and_bounded_before_ownership() {
        for path in [&[0, 0][..], &[0, 1, 0, 0], &[0, 1, 0, 1, b'a', 0]] {
            let payload = postcard::to_allocvec(&(path, 0_u8, [0_u8; 32])).unwrap();
            assert!(WireSourceMetadataRead::decode(&payload).is_err());
        }
        let path = RelativeWirePath::from_components([
            vec![0xff; u16::MAX as usize],
            vec![0; MAX_WIRE_PATH_BYTES - 6 - u16::MAX as usize],
        ])
        .unwrap();
        let request =
            WireSourceMetadataRead::new(path, WireEntryKind::Directory, [255; 32]).unwrap();
        let encoded = request.encode().unwrap();
        assert_eq!(encoded.len(), MAX_SOURCE_METADATA_BYTES);
        assert_eq!(WireSourceMetadataRead::decode(&encoded).unwrap(), request);
        let mut huge_claim = postcard::to_allocvec(&u64::MAX).unwrap();
        huge_claim.extend([0; 33]);
        assert!(WireSourceMetadataRead::decode(&huge_claim).is_err());
        assert!(WireSourceMetadataRead::decode(&vec![0; MAX_SOURCE_METADATA_BYTES + 1]).is_err());
    }

    proptest! {
        #[test]
        fn arbitrary_source_metadata_requests_never_panic(payload in prop::collection::vec(any::<u8>(), 0..4096)) {
            let _ = WireSourceMetadataRead::decode(&payload);
        }
    }
}
