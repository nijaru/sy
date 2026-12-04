use super::codec::{decode_control, encode_control};
use super::{ProtocolError, RelativeWirePath, Result, WirePath, MAX_WIRE_PATH_BYTES};
use bytes::Bytes;
use serde::{
    de::{SeqAccess, Visitor},
    Deserialize, Deserializer, Serialize,
};

const IDENTITY_BYTES: usize = 32;
// The largest valid shape is a symlink with a maximal path and target,
// full scalar widths, mode and identity, but no hardlink group.
pub(super) const MAX_ENTRY_CONTROL_BYTES: usize = 2 * MAX_WIRE_PATH_BYTES + 73;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum WireEntryKind {
    File,
    Directory,
    Symlink,
}

/// Cheap ordered metadata record exchanged during reconciliation.
///
/// Native path components and symlink-target bytes remain opaque at this layer.
/// The endpoint adapter interprets them using the sender platform negotiated in
/// the hello exchange. Expensive metadata and signatures are separate protocol
/// requests and must not be added to this record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct WireEntry {
    pub kind: WireEntryKind,
    pub size: u64,
    pub modified_seconds: i64,
    pub modified_nanoseconds: u32,
    pub unix_mode: Option<u32>,
    pub identity: Option<[u8; IDENTITY_BYTES]>,
    pub hardlink_group: Option<[u8; IDENTITY_BYTES]>,
    pub symlink_target: Option<WirePath>,
    pub path: RelativeWirePath,
}

impl WireEntry {
    pub fn validate(&self) -> Result<()> {
        validate_metadata(
            self.kind,
            self.size,
            self.modified_nanoseconds,
            self.hardlink_group.is_some(),
            self.symlink_target.is_some(),
        )
    }

    pub fn encode(&self) -> Result<Bytes> {
        self.validate()?;
        encode_control(self, MAX_ENTRY_CONTROL_BYTES)
    }

    pub fn decode(payload: &[u8]) -> Result<Self> {
        decode_control(payload, MAX_ENTRY_CONTROL_BYTES)
    }
}

impl<'de> Deserialize<'de> for WireEntry {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        struct EntryVisitor;
        impl<'de> Visitor<'de> for EntryVisitor {
            type Value = WireEntry;
            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("nine bounded scan entry fields")
            }
            fn visit_seq<A: SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> std::result::Result<Self::Value, A::Error> {
                let kind = seq
                    .next_element()?
                    .ok_or_else(|| serde::de::Error::invalid_length(0, &self))?;
                let size = seq
                    .next_element()?
                    .ok_or_else(|| serde::de::Error::invalid_length(1, &self))?;
                let modified_seconds = seq
                    .next_element()?
                    .ok_or_else(|| serde::de::Error::invalid_length(2, &self))?;
                let modified_nanoseconds = seq
                    .next_element()?
                    .ok_or_else(|| serde::de::Error::invalid_length(3, &self))?;
                validate_metadata(kind, size, modified_nanoseconds, false, false)
                    .map_err(serde::de::Error::custom)?;
                let unix_mode = seq
                    .next_element()?
                    .ok_or_else(|| serde::de::Error::invalid_length(4, &self))?;
                let identity = seq
                    .next_element()?
                    .ok_or_else(|| serde::de::Error::invalid_length(5, &self))?;
                let hardlink_group: Option<[u8; IDENTITY_BYTES]> = seq
                    .next_element()?
                    .ok_or_else(|| serde::de::Error::invalid_length(6, &self))?;
                let symlink_target: Option<WirePath> = seq
                    .next_element()?
                    .ok_or_else(|| serde::de::Error::invalid_length(7, &self))?;
                validate_metadata(
                    kind,
                    size,
                    modified_nanoseconds,
                    hardlink_group.is_some(),
                    symlink_target.is_some(),
                )
                .map_err(serde::de::Error::custom)?;
                let path = seq
                    .next_element()?
                    .ok_or_else(|| serde::de::Error::invalid_length(8, &self))?;
                Ok(WireEntry {
                    kind,
                    size,
                    modified_seconds,
                    modified_nanoseconds,
                    unix_mode,
                    identity,
                    hardlink_group,
                    symlink_target,
                    path,
                })
            }
        }
        deserializer.deserialize_tuple(9, EntryVisitor)
    }
}

fn validate_metadata(
    kind: WireEntryKind,
    size: u64,
    nanos: u32,
    hardlink_group: bool,
    symlink_target: bool,
) -> Result<()> {
    if nanos >= 1_000_000_000 {
        return Err(ProtocolError::InvalidField {
            field: "modified_nanoseconds",
            reason: "nanoseconds must be below 1,000,000,000",
        });
    }
    if kind != WireEntryKind::File && hardlink_group {
        return Err(ProtocolError::InvalidField {
            field: "hardlink_group",
            reason: "hardlink group is only valid for regular files",
        });
    }
    if kind != WireEntryKind::Symlink && symlink_target {
        return Err(ProtocolError::InvalidField {
            field: "symlink_target",
            reason: "target is only valid for symlink entries",
        });
    }
    if kind == WireEntryKind::Directory && size != 0 {
        return Err(ProtocolError::InvalidField {
            field: "size",
            reason: "directory entry size must be zero",
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn path() -> RelativeWirePath {
        RelativeWirePath::from_components([b"dir".as_slice(), b"\xffname".as_slice()]).unwrap()
    }

    #[test]
    fn entry_uses_independent_typed_postcard_fields() {
        let path = path();
        for kind in 0_u32..3 {
            let size = if kind == 1 { 0_u64 } else { 42 };
            let group = (kind == 0).then_some([2_u8; 32]);
            let target = (kind == 2).then_some(b"..\0\xff".as_slice());
            let fixture = postcard::to_allocvec(&(
                kind,
                size,
                -1_i64,
                999_999_999_u32,
                Some(0o100640_u32),
                Some([1_u8; 32]),
                group,
                target,
                path.as_encoded(),
            ))
            .unwrap();
            let entry = WireEntry::decode(&fixture).unwrap();
            assert_eq!(entry.path, path);
            assert_eq!(
                entry.kind,
                [
                    WireEntryKind::File,
                    WireEntryKind::Directory,
                    WireEntryKind::Symlink
                ][kind as usize]
            );
            assert_eq!(entry.size, size);
            assert_eq!(entry.modified_seconds, -1);
            assert_eq!(entry.modified_nanoseconds, 999_999_999);
            assert_eq!(entry.unix_mode, Some(0o100640));
            assert_eq!(entry.identity, Some([1; 32]));
            assert_eq!(entry.hardlink_group, group);
            assert_eq!(
                entry.symlink_target.as_ref().map(WirePath::as_bytes),
                target
            );
            assert_eq!(entry.encode().unwrap().as_ref(), fixture);
            for len in 0..fixture.len() {
                assert!(WireEntry::decode(&fixture[..len]).is_err());
            }
            let mut extra = fixture;
            extra.push(0);
            assert!(WireEntry::decode(&extra).is_err());
        }
    }

    #[test]
    fn regular_entry_round_trip() {
        let entry = WireEntry {
            path: path(),
            kind: WireEntryKind::File,
            size: 42,
            modified_seconds: -1,
            modified_nanoseconds: 999_999_999,
            unix_mode: Some(0o644),
            identity: Some([1; IDENTITY_BYTES]),
            hardlink_group: Some([2; IDENTITY_BYTES]),
            symlink_target: None,
        };
        assert_eq!(WireEntry::decode(&entry.encode().unwrap()).unwrap(), entry);
    }

    #[test]
    fn symlink_entry_round_trip_preserves_native_target() {
        let entry = WireEntry {
            path: path(),
            kind: WireEntryKind::Symlink,
            size: 0,
            modified_seconds: 1,
            modified_nanoseconds: 2,
            unix_mode: None,
            identity: Some([3; IDENTITY_BYTES]),
            hardlink_group: None,
            symlink_target: Some(
                WirePath::new(Bytes::from_static(&[b'.', 0, b'.', 0, b'\\', 0])).unwrap(),
            ),
        };
        assert_eq!(WireEntry::decode(&entry.encode().unwrap()).unwrap(), entry);
    }

    #[test]
    fn symlink_entry_may_omit_unrequested_target() {
        let entry = WireEntry {
            path: path(),
            kind: WireEntryKind::Symlink,
            size: 0,
            modified_seconds: 1,
            modified_nanoseconds: 2,
            unix_mode: None,
            identity: None,
            hardlink_group: None,
            symlink_target: None,
        };
        assert_eq!(WireEntry::decode(&entry.encode().unwrap()).unwrap(), entry);
    }

    #[test]
    fn rejects_semantically_invalid_option_combinations() {
        let mut directory = WireEntry {
            path: path(),
            kind: WireEntryKind::Directory,
            size: 0,
            modified_seconds: 0,
            modified_nanoseconds: 0,
            unix_mode: None,
            identity: None,
            hardlink_group: None,
            symlink_target: None,
        };
        directory.hardlink_group = Some([0; IDENTITY_BYTES]);
        assert!(directory.encode().is_err());

        directory.hardlink_group = None;
        directory.symlink_target = Some(WirePath::new(Bytes::from_static(b"target")).unwrap());
        assert!(directory.encode().is_err());

        directory.symlink_target = None;
        directory.size = 1;
        assert!(directory.encode().is_err());
    }

    #[test]
    fn decoder_rejects_truncation_and_trailing_data() {
        let entry = WireEntry {
            path: path(),
            kind: WireEntryKind::File,
            size: 42,
            modified_seconds: 3,
            modified_nanoseconds: 4,
            unix_mode: None,
            identity: None,
            hardlink_group: None,
            symlink_target: None,
        };
        let encoded = entry.encode().unwrap();
        for len in 0..encoded.len() {
            assert!(WireEntry::decode(&encoded[..len]).is_err());
        }
        let mut trailing = encoded.to_vec();
        trailing.push(0);
        assert!(WireEntry::decode(&trailing).is_err());
    }

    #[test]
    fn semantic_invariants_hold_on_encode_and_direct_deserialization() {
        let base = WireEntry {
            kind: WireEntryKind::File,
            size: 0,
            modified_seconds: 0,
            modified_nanoseconds: 0,
            unix_mode: None,
            identity: None,
            hardlink_group: None,
            symlink_target: None,
            path: path(),
        };
        for invalid in [
            WireEntry {
                modified_nanoseconds: 1_000_000_000,
                ..base.clone()
            },
            WireEntry {
                kind: WireEntryKind::Directory,
                size: 1,
                ..base.clone()
            },
            WireEntry {
                kind: WireEntryKind::Directory,
                hardlink_group: Some([0; 32]),
                ..base.clone()
            },
            WireEntry {
                kind: WireEntryKind::Symlink,
                hardlink_group: Some([0; 32]),
                ..base.clone()
            },
            WireEntry {
                symlink_target: Some(WirePath::new(Bytes::new()).unwrap()),
                ..base.clone()
            },
            WireEntry {
                kind: WireEntryKind::Directory,
                symlink_target: Some(WirePath::new(b"target".as_slice()).unwrap()),
                ..base.clone()
            },
        ] {
            assert!(invalid.encode().is_err());
            let payload = postcard::to_allocvec(&invalid).unwrap();
            assert!(WireEntry::decode(&payload).is_err());
            assert_eq!(
                postcard::from_bytes::<WireEntry>(&payload),
                Err(postcard::Error::SerdeDeCustom)
            );
        }
        // Invalid scalar metadata is refused before any optional fields or path
        // are even requested, not merely after a later truncation.
        for prefix in [
            postcard::to_allocvec(&(0_u32, 0_u64, 0_i64, 1_000_000_000_u32)).unwrap(),
            postcard::to_allocvec(&(1_u32, 1_u64, 0_i64, 0_u32)).unwrap(),
        ] {
            assert_eq!(
                postcard::from_bytes::<WireEntry>(&prefix),
                Err(postcard::Error::SerdeDeCustom)
            );
        }
        let explicit_zero = WireEntry {
            unix_mode: Some(0),
            identity: Some([0; 32]),
            hardlink_group: Some([0; 32]),
            ..base.clone()
        };
        assert_ne!(explicit_zero, base);
        assert_eq!(
            WireEntry::decode(&explicit_zero.encode().unwrap()).unwrap(),
            explicit_zero
        );
        for target in [None, Some(WirePath::new(Bytes::new()).unwrap())] {
            let entry = WireEntry {
                kind: WireEntryKind::Symlink,
                symlink_target: target,
                ..base.clone()
            };
            assert_eq!(WireEntry::decode(&entry.encode().unwrap()).unwrap(), entry);
        }
    }

    #[test]
    fn entry_paths_targets_and_aggregate_are_bounded() {
        let first = vec![b'a'; super::super::MAX_WIRE_COMPONENT_BYTES];
        let second = vec![b'b'; MAX_WIRE_PATH_BYTES - 6 - first.len()];
        let max_path =
            RelativeWirePath::from_components([first.as_slice(), second.as_slice()]).unwrap();
        let maximal = WireEntry {
            kind: WireEntryKind::Symlink,
            size: u64::MAX,
            modified_seconds: i64::MIN,
            modified_nanoseconds: 999_999_999,
            unix_mode: Some(u32::MAX),
            identity: Some([255; 32]),
            hardlink_group: None,
            symlink_target: Some(WirePath::new(vec![255; MAX_WIRE_PATH_BYTES]).unwrap()),
            path: max_path,
        };
        let payload = maximal.encode().unwrap();
        assert_eq!(payload.len(), MAX_ENTRY_CONTROL_BYTES);
        assert_eq!(WireEntry::decode(&payload).unwrap(), maximal);
        assert!(matches!(
            WireEntry::decode(&vec![255; MAX_ENTRY_CONTROL_BYTES + 1]),
            Err(ProtocolError::PayloadTooLarge { .. })
        ));

        let mut oversized_path = Vec::new();
        oversized_path.extend_from_slice(&2_u16.to_be_bytes());
        oversized_path.extend_from_slice(&(first.len() as u16).to_be_bytes());
        oversized_path.extend_from_slice(&first);
        oversized_path.extend_from_slice(&((second.len() + 1) as u16).to_be_bytes());
        oversized_path.extend_from_slice(&second);
        oversized_path.push(b'b');
        assert_eq!(oversized_path.len(), MAX_WIRE_PATH_BYTES + 1);
        let oversized_target = vec![0; MAX_WIRE_PATH_BYTES + 1];
        for (wire_path, target) in [
            (oversized_path.as_slice(), None),
            (path().as_encoded(), Some(oversized_target.as_slice())),
            (b"\0\x01\0\0".as_slice(), None),
        ] {
            let payload = postcard::to_allocvec(&(
                2_u32,
                0_u64,
                0_i64,
                0_u32,
                None::<u32>,
                None::<[u8; 32]>,
                None::<[u8; 32]>,
                target,
                wire_path,
            ))
            .unwrap();
            assert!(payload.len() <= MAX_ENTRY_CONTROL_BYTES);
            assert!(WireEntry::decode(&payload).is_err());
            assert_eq!(
                postcard::from_bytes::<WireEntry>(&payload),
                Err(postcard::Error::SerdeDeCustom)
            );
        }
        let claimed_target = postcard::to_allocvec(&(
            2_u32,
            0_u64,
            0_i64,
            0_u32,
            None::<u32>,
            None::<[u8; 32]>,
            None::<[u8; 32]>,
            1_u8,
            usize::MAX,
        ))
        .unwrap();
        assert!(WireEntry::decode(&claimed_target).is_err());
    }

    #[test]
    fn entry_kinds_and_all_option_tags_are_strict() {
        let path = path();
        for tag in 2_u8..=255 {
            let payloads = [
                postcard::to_allocvec(&(
                    0_u32,
                    0_u64,
                    0_i64,
                    0_u32,
                    tag,
                    None::<[u8; 32]>,
                    None::<[u8; 32]>,
                    None::<&[u8]>,
                    path.as_encoded(),
                ))
                .unwrap(),
                postcard::to_allocvec(&(
                    0_u32,
                    0_u64,
                    0_i64,
                    0_u32,
                    None::<u32>,
                    tag,
                    None::<[u8; 32]>,
                    None::<&[u8]>,
                    path.as_encoded(),
                ))
                .unwrap(),
                postcard::to_allocvec(&(
                    0_u32,
                    0_u64,
                    0_i64,
                    0_u32,
                    None::<u32>,
                    None::<[u8; 32]>,
                    tag,
                    None::<&[u8]>,
                    path.as_encoded(),
                ))
                .unwrap(),
                postcard::to_allocvec(&(
                    0_u32,
                    0_u64,
                    0_i64,
                    0_u32,
                    None::<u32>,
                    None::<[u8; 32]>,
                    None::<[u8; 32]>,
                    tag,
                    path.as_encoded(),
                ))
                .unwrap(),
            ];
            for payload in payloads {
                assert!(WireEntry::decode(&payload).is_err());
                assert!(postcard::from_bytes::<WireEntry>(&payload).is_err());
            }
        }
        for kind in 3_u32..=255 {
            let payload = postcard::to_allocvec(&(
                kind,
                0_u64,
                0_i64,
                0_u32,
                None::<u32>,
                None::<[u8; 32]>,
                None::<[u8; 32]>,
                None::<&[u8]>,
                path.as_encoded(),
            ))
            .unwrap();
            assert!(WireEntry::decode(&payload).is_err());
        }
    }

    proptest! {
        #[test]
        fn all_entry_scalars_and_optional_observations_round_trip(
            kind in 0_usize..3, size in any::<u64>(), seconds in any::<i64>(), nanos in 0_u32..1_000_000_000,
            mode in prop::option::of(any::<u32>()), identity in prop::option::of(any::<[u8;32]>()),
            group in prop::option::of(any::<[u8;32]>()), target in prop::option::of(prop::collection::vec(any::<u8>(), 0..1024))
        ) {
            let entry = WireEntry {
                kind: [WireEntryKind::File, WireEntryKind::Directory, WireEntryKind::Symlink][kind],
                size: if kind == 1 {0} else {size}, modified_seconds: seconds, modified_nanoseconds: nanos,
                unix_mode: mode, identity, hardlink_group: if kind == 0 {group} else {None},
                symlink_target: if kind == 2 {target.map(|bytes| WirePath::new(bytes).unwrap())} else {None}, path: path(),
            };
            prop_assert_eq!(WireEntry::decode(&entry.encode().unwrap()).unwrap(), entry);
        }

        #[test]
        fn arbitrary_entry_payload_never_panics(payload in prop::collection::vec(any::<u8>(), 0..4096)) {
            let _ = WireEntry::decode(&payload);
        }
    }
}
