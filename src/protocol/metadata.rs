use super::acl::MAX_ACL_CONTROL_BYTES;
use super::codec::{decode_control, encode_control};
use super::xattr::MAX_XATTR_CONTROL_BYTES;
use super::{
    ProtocolError, RelativeWirePath, Result, WireAcl, WireEntryKind, WireXattrResult,
    MAX_WIRE_PATH_BYTES,
};
use bytes::Bytes;
use serde::de::{Error as _, SeqAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize};

// The xattr contribution is a conservative bound, not an attainable maximum.
const MAX_METADATA_CONTROL_BYTES: usize = 34
    + 6
    + 16
    + 6
    + 1
    + MAX_XATTR_CONTROL_BYTES
    + 1
    + MAX_ACL_CONTROL_BYTES
    + 3
    + MAX_WIRE_PATH_BYTES;

/// An existing DEST observation, checked by the native endpoint before setters.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum WireMetadataTarget {
    Observed {
        kind: WireEntryKind,
        identity: [u8; 32],
    },
}

impl WireMetadataTarget {
    fn kind(self) -> WireEntryKind {
        match self {
            Self::Observed { kind, .. } => kind,
        }
    }
}

/// One bounded metadata-only update for an existing destination entry.
///
/// Optional fields express engine policy, including explicit empty preservation.
/// Symlinks support only no-follow modification time, never permissions.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct WireMetadata {
    // Observed's typed variant tag also distinguishes this Metadata operation
    // from directory finalization and the two read-only SOURCE captures.
    target: WireMetadataTarget,
    unix_mode: Option<u32>,
    modified: Option<(i64, u32)>,
    bsd_flags: Option<u32>,
    xattrs: Option<WireXattrResult>,
    acl: Option<WireAcl>,
    pub path: RelativeWirePath,
}

impl WireMetadata {
    pub fn new(
        path: RelativeWirePath,
        target: WireMetadataTarget,
        unix_mode: Option<u32>,
        modified: Option<(i64, u32)>,
        xattrs: Option<WireXattrResult>,
        acl: Option<WireAcl>,
        bsd_flags: Option<u32>,
    ) -> Result<Self> {
        let metadata = Self {
            path,
            target,
            unix_mode,
            modified,
            xattrs,
            acl,
            bsd_flags,
        };
        metadata.validate()?;
        Ok(metadata)
    }

    pub const fn target(&self) -> WireMetadataTarget {
        self.target
    }
    pub const fn unix_mode(&self) -> Option<u32> {
        self.unix_mode
    }
    pub const fn modified(&self) -> Option<(i64, u32)> {
        self.modified
    }
    pub fn xattrs(&self) -> Option<&WireXattrResult> {
        self.xattrs.as_ref()
    }
    pub fn acl(&self) -> Option<&WireAcl> {
        self.acl.as_ref()
    }
    pub const fn bsd_flags(&self) -> Option<u32> {
        self.bsd_flags
    }

    pub fn encode(&self) -> Result<Bytes> {
        self.validate()?;
        encode_control(self, MAX_METADATA_CONTROL_BYTES)
    }

    pub fn decode(payload: &[u8]) -> Result<Self> {
        decode_control(payload, MAX_METADATA_CONTROL_BYTES)
    }

    fn validate(&self) -> Result<()> {
        validate_fields(
            self.target,
            self.unix_mode,
            self.modified,
            self.bsd_flags,
            self.xattrs.is_some(),
            self.acl.is_some(),
        )
    }
}

fn validate_fields(
    target: WireMetadataTarget,
    unix_mode: Option<u32>,
    modified: Option<(i64, u32)>,
    bsd_flags: Option<u32>,
    xattrs: bool,
    acl: bool,
) -> Result<()> {
    validate_scalars(target, unix_mode, modified, bsd_flags)?;
    if unix_mode.is_none() && modified.is_none() && !xattrs && !acl && bsd_flags.is_none() {
        return Err(invalid("metadata request must contain at least one field"));
    }
    if target.kind() == WireEntryKind::Symlink && (xattrs || acl) {
        return Err(invalid("symlinks support only no-follow modification time"));
    }
    Ok(())
}

fn validate_scalars(
    target: WireMetadataTarget,
    unix_mode: Option<u32>,
    modified: Option<(i64, u32)>,
    bsd_flags: Option<u32>,
) -> Result<()> {
    if modified.is_some_and(|(_, nanos)| nanos >= 1_000_000_000) {
        return Err(ProtocolError::InvalidField {
            field: "modified_nanoseconds",
            reason: "nanoseconds must be below 1,000,000,000",
        });
    }
    if target.kind() == WireEntryKind::Symlink
        && (unix_mode.is_some() || modified.is_none() || bsd_flags.is_some())
    {
        return Err(invalid("symlinks support only no-follow modification time"));
    }
    Ok(())
}

impl<'de> Deserialize<'de> for WireMetadata {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        struct MetadataVisitor;
        impl<'de> Visitor<'de> for MetadataVisitor {
            type Value = WireMetadata;
            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("a bounded observed destination metadata update")
            }
            fn visit_seq<A: SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> std::result::Result<Self::Value, A::Error> {
                let target = seq
                    .next_element()?
                    .ok_or_else(|| A::Error::invalid_length(0, &self))?;
                let unix_mode = seq
                    .next_element()?
                    .ok_or_else(|| A::Error::invalid_length(1, &self))?;
                let modified = seq
                    .next_element()?
                    .ok_or_else(|| A::Error::invalid_length(2, &self))?;
                let bsd_flags = seq
                    .next_element()?
                    .ok_or_else(|| A::Error::invalid_length(3, &self))?;
                validate_scalars(target, unix_mode, modified, bsd_flags)
                    .map_err(A::Error::custom)?;
                let xattrs: Option<WireXattrResult> = seq
                    .next_element()?
                    .ok_or_else(|| A::Error::invalid_length(4, &self))?;
                let acl: Option<WireAcl> = seq
                    .next_element()?
                    .ok_or_else(|| A::Error::invalid_length(5, &self))?;
                // Validate semantic presence before owning the final bounded path.
                validate_fields(
                    target,
                    unix_mode,
                    modified,
                    bsd_flags,
                    xattrs.is_some(),
                    acl.is_some(),
                )
                .map_err(A::Error::custom)?;
                let path = seq
                    .next_element()?
                    .ok_or_else(|| A::Error::invalid_length(6, &self))?;
                Ok(WireMetadata {
                    target,
                    unix_mode,
                    modified,
                    bsd_flags,
                    xattrs,
                    acl,
                    path,
                })
            }
        }
        deserializer.deserialize_tuple(7, MetadataVisitor)
    }
}

fn invalid(reason: &'static str) -> ProtocolError {
    ProtocolError::InvalidField {
        field: "metadata_fields",
        reason,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn observed(kind: WireEntryKind) -> WireMetadataTarget {
        WireMetadataTarget::Observed {
            kind,
            identity: [42; 32],
        }
    }

    fn path() -> RelativeWirePath {
        RelativeWirePath::from_components([b"dir".as_slice(), b"entry".as_slice()]).unwrap()
    }

    #[test]
    fn metadata_matches_independent_typed_fields() {
        let path = RelativeWirePath::from_components([b"dir\xff".as_slice(), b"entry".as_slice()])
            .unwrap();
        let attrs = vec![(b"user.test".as_slice(), b"value".as_slice())];
        let payload = postcard::to_allocvec(&(
            (0_u32, 0_u32, [42_u8; 32]),
            Some(0o100640_u32),
            Some((-1_i64, 999_999_999_u32)),
            Some(1_u32),
            Some(&attrs),
            Some("allow::user:42:read"),
            path.as_encoded(),
        ))
        .unwrap();
        let expected = WireMetadata::new(
            path,
            observed(WireEntryKind::File),
            Some(0o100640),
            Some((-1, 999_999_999)),
            Some(
                WireXattrResult::new(vec![super::super::WireXattr::new(
                    Bytes::from_static(b"user.test"),
                    Bytes::from_static(b"value"),
                )
                .unwrap()])
                .unwrap(),
            ),
            Some(WireAcl::new("allow::user:42:read".to_owned()).unwrap()),
            Some(1),
        )
        .unwrap();
        assert_eq!(WireMetadata::decode(&payload).unwrap(), expected);
        assert_eq!(expected.encode().unwrap().as_ref(), payload);
    }

    #[test]
    fn metadata_round_trip_preserves_requested_fields() {
        let metadata = WireMetadata::new(
            path(),
            observed(WireEntryKind::File),
            Some(0o100640),
            Some((-1, 999_999_999)),
            Some(
                WireXattrResult::new(vec![super::super::WireXattr::new(
                    bytes::Bytes::from_static(b"user.test"),
                    bytes::Bytes::from_static(b"value"),
                )
                .unwrap()])
                .unwrap(),
            ),
            Some(WireAcl::new("allow::user:42:read".to_owned()).unwrap()),
            Some(1),
        )
        .unwrap();
        assert_eq!(
            WireMetadata::decode(&metadata.encode().unwrap()).unwrap(),
            metadata
        );
    }

    #[test]
    fn metadata_rejects_empty_symlink_mode_and_invalid_time() {
        assert!(WireMetadata::new(
            path(),
            observed(WireEntryKind::File),
            None,
            None,
            None,
            None,
            None
        )
        .is_err());
        assert!(WireMetadata::new(
            path(),
            observed(WireEntryKind::Symlink),
            Some(0o777),
            None,
            None,
            None,
            None
        )
        .is_err());
        assert!(WireMetadata::new(
            path(),
            observed(WireEntryKind::Directory),
            None,
            Some((0, 1_000_000_000)),
            None,
            None,
            None,
        )
        .is_err());
    }

    #[test]
    fn decoder_rejects_truncation_and_trailing_data() {
        let encoded = WireMetadata::new(
            path(),
            observed(WireEntryKind::Directory),
            Some(0o755),
            Some((1, 2)),
            Some(WireXattrResult::new(vec![]).unwrap()),
            Some(WireAcl::new(String::new()).unwrap()),
            Some(0),
        )
        .unwrap()
        .encode()
        .unwrap();
        for len in 0..encoded.len() {
            assert!(WireMetadata::decode(&encoded[..len]).is_err());
        }
        let mut trailing = encoded.to_vec();
        trailing.push(0);
        assert!(WireMetadata::decode(&trailing).is_err());
    }

    #[test]
    fn malformed_preservation_cannot_accept_a_valid_mode_prefix() {
        let header = (
            (0_u32, 0_u32, [42_u8; 32]),
            Some(0o600_u32),
            None::<(i64, u32)>,
            None::<u32>,
        );
        let mut attrs = postcard::to_allocvec(&header).unwrap();
        attrs.push(1); // present xattr set, not an encoded byte blob
        attrs.extend(postcard::to_allocvec(&(crate::protocol::MAX_XATTR_ENTRIES + 1)).unwrap());
        assert!(WireMetadata::decode(&attrs).is_err());
        assert_eq!(
            postcard::from_bytes::<WireMetadata>(&attrs).unwrap_err(),
            postcard::Error::SerdeDeCustom
        );
        let oversized = "x".repeat(crate::protocol::MAX_ACL_TEXT_BYTES + 1);
        let acl = postcard::to_allocvec(&(header, None::<u8>, Some(oversized.as_str()))).unwrap();
        assert!(acl.len() <= MAX_METADATA_CONTROL_BYTES);
        assert!(WireMetadata::decode(&acl).is_err());
        assert_eq!(
            postcard::from_bytes::<WireMetadata>(&acl).unwrap_err(),
            postcard::Error::SerdeDeCustom
        );
        assert!(matches!(
            WireMetadata::decode(&vec![255; MAX_METADATA_CONTROL_BYTES + 1]),
            Err(ProtocolError::PayloadTooLarge { .. })
        ));
    }

    #[test]
    fn optional_presence_is_exact_and_keeps_the_observed_destination() {
        let mut payloads = std::collections::HashSet::new();
        for kind in [
            WireEntryKind::File,
            WireEntryKind::Directory,
            WireEntryKind::Symlink,
        ] {
            for mask in 1_u8..32 {
                let value = WireMetadata::new(
                    path(),
                    observed(kind),
                    (mask & 1 != 0).then_some(0),
                    (mask & 2 != 0).then_some((0, 0)),
                    (mask & 4 != 0).then(|| WireXattrResult::new(vec![]).unwrap()),
                    (mask & 8 != 0).then(|| WireAcl::new(String::new()).unwrap()),
                    (mask & 16 != 0).then_some(0),
                );
                if kind == WireEntryKind::Symlink && mask != 2 {
                    assert!(value.is_err());
                    continue;
                }
                let value = value.unwrap();
                let encoded = value.encode().unwrap();
                assert_eq!(
                    encoded[0], 0,
                    "observed metadata must not alias another Metadata operation"
                );
                assert!(
                    payloads.insert(encoded.clone()),
                    "presence or entry kind was erased"
                );
                assert_eq!(WireMetadata::decode(&encoded).unwrap(), value);
                assert_eq!(
                    postcard::from_bytes::<WireMetadata>(&encoded).unwrap(),
                    value
                );
            }
        }
    }

    #[test]
    fn private_metadata_invariants_also_hold_through_direct_serde() {
        let valid = WireMetadata::new(
            path(),
            observed(WireEntryKind::File),
            Some(0),
            None,
            None,
            None,
            None,
        )
        .unwrap();
        let mut invalid = vec![
            WireMetadata {
                unix_mode: None,
                ..valid.clone()
            },
            WireMetadata {
                modified: Some((0, 1_000_000_000)),
                ..valid.clone()
            },
        ];
        for (mode, modified, attrs, acl, flags) in [
            (Some(0), Some((0, 0)), None, None, None),
            (None, None, None, None, None),
            (
                None,
                Some((0, 0)),
                Some(WireXattrResult::new(vec![]).unwrap()),
                None,
                None,
            ),
            (
                None,
                Some((0, 0)),
                None,
                Some(WireAcl::new(String::new()).unwrap()),
                None,
            ),
            (None, Some((0, 0)), None, None, Some(0)),
        ] {
            invalid.push(WireMetadata {
                target: observed(WireEntryKind::Symlink),
                unix_mode: mode,
                modified,
                xattrs: attrs,
                acl,
                bsd_flags: flags,
                ..valid.clone()
            });
        }
        for value in invalid {
            assert!(value.encode().is_err());
            let payload = postcard::to_allocvec(&value).unwrap();
            assert!(WireMetadata::decode(&payload).is_err());
            assert_eq!(
                postcard::from_bytes::<WireMetadata>(&payload).unwrap_err(),
                postcard::Error::SerdeDeCustom
            );
        }
        let invalid_time = postcard::to_allocvec(&(
            (0_u32, 0_u32, [42_u8; 32]),
            Some(0_u32),
            Some((0_i64, 1_000_000_000_u32)),
            None::<u32>,
        ))
        .unwrap();
        assert_eq!(
            postcard::from_bytes::<WireMetadata>(&invalid_time).unwrap_err(),
            postcard::Error::SerdeDeCustom
        );
        let empty_without_path = postcard::to_allocvec(&(
            (0_u32, 0_u32, [42_u8; 32]),
            None::<u32>,
            None::<(i64, u32)>,
            None::<u32>,
            None::<u8>,
            None::<u8>,
        ))
        .unwrap();
        assert_eq!(
            postcard::from_bytes::<WireMetadata>(&empty_without_path).unwrap_err(),
            postcard::Error::SerdeDeCustom
        );
    }

    fn rejects_wire_and_direct(payload: &[u8]) {
        assert!(WireMetadata::decode(payload).is_err());
        assert!(postcard::from_bytes::<WireMetadata>(payload).is_err());
    }

    #[test]
    fn target_kind_and_all_optional_fields_use_strict_typed_tags() {
        let relative = path();
        let attrs = vec![(b"user.a".as_slice(), b"value".as_slice())];
        for tag in 1_u32..=255 {
            let payload = postcard::to_allocvec(&(
                (tag, 0_u32, [42_u8; 32]),
                Some(0_u32),
                Some((0_i64, 0_u32)),
                Some(0_u32),
                Some(&attrs),
                Some(""),
                relative.as_encoded(),
            ))
            .unwrap();
            rejects_wire_and_direct(&payload);
        }
        for kind in 3_u32..=255 {
            let payload = postcard::to_allocvec(&(
                (0_u32, kind, [42_u8; 32]),
                Some(0_u32),
                Some((0_i64, 0_u32)),
                Some(0_u32),
                Some(&attrs),
                Some(""),
                relative.as_encoded(),
            ))
            .unwrap();
            rejects_wire_and_direct(&payload);
        }
        let target = (0_u32, 0_u32, [42_u8; 32]);
        for tag in 2_u8..=255 {
            // Each payload has the complete valid Some body and all following
            // fields: refusal cannot be an incidental missing-body error.
            for payload in [
                postcard::to_allocvec(&(
                    target,
                    tag,
                    0_u32,
                    Some((0_i64, 0_u32)),
                    Some(0_u32),
                    Some(&attrs),
                    Some(""),
                    relative.as_encoded(),
                ))
                .unwrap(),
                postcard::to_allocvec(&(
                    target,
                    Some(0_u32),
                    tag,
                    (0_i64, 0_u32),
                    Some(0_u32),
                    Some(&attrs),
                    Some(""),
                    relative.as_encoded(),
                ))
                .unwrap(),
                postcard::to_allocvec(&(
                    target,
                    Some(0_u32),
                    Some((0_i64, 0_u32)),
                    tag,
                    0_u32,
                    Some(&attrs),
                    Some(""),
                    relative.as_encoded(),
                ))
                .unwrap(),
                postcard::to_allocvec(&(
                    target,
                    Some(0_u32),
                    Some((0_i64, 0_u32)),
                    Some(0_u32),
                    tag,
                    &attrs,
                    Some(""),
                    relative.as_encoded(),
                ))
                .unwrap(),
                postcard::to_allocvec(&(
                    target,
                    Some(0_u32),
                    Some((0_i64, 0_u32)),
                    Some(0_u32),
                    Some(&attrs),
                    tag,
                    "",
                    relative.as_encoded(),
                ))
                .unwrap(),
            ] {
                rejects_wire_and_direct(&payload);
            }
        }
    }

    #[test]
    fn nested_field_limits_are_not_hidden_by_the_aggregate_budget() {
        let header = (
            (0_u32, 0_u32, [42_u8; 32]),
            Some(0_u32),
            None::<(i64, u32)>,
            None::<u32>,
        );
        let value = vec![0; crate::protocol::MAX_XATTR_TOTAL_BYTES];
        let attrs = vec![(b"a".as_slice(), value.as_slice())]; // name + value exceeds total by one
        let payload =
            postcard::to_allocvec(&(header, Some(&attrs), None::<&str>, path().as_encoded()))
                .unwrap();
        assert!(payload.len() <= MAX_METADATA_CONTROL_BYTES);
        assert_eq!(
            postcard::from_bytes::<WireMetadata>(&payload).unwrap_err(),
            postcard::Error::SerdeDeCustom
        );
        assert!(WireMetadata::decode(&payload).is_err());
        let mut oversized_path = Vec::new();
        oversized_path.extend_from_slice(&2_u16.to_be_bytes());
        for component in [vec![255; 65_535], vec![0; MAX_WIRE_PATH_BYTES - 65_535 - 5]] {
            oversized_path
                .extend_from_slice(&u16::try_from(component.len()).unwrap().to_be_bytes());
            oversized_path.extend_from_slice(&component);
        }
        assert_eq!(oversized_path.len(), MAX_WIRE_PATH_BYTES + 1);
        for raw_path in [
            vec![0, 0],
            vec![0, 1, 0, 0],
            vec![0, 1, 0, 2, b'x'],
            oversized_path,
        ] {
            let payload =
                postcard::to_allocvec(&(header, None::<u8>, None::<&str>, raw_path.as_slice()))
                    .unwrap();
            assert!(payload.len() <= MAX_METADATA_CONTROL_BYTES);
            assert_eq!(
                postcard::from_bytes::<WireMetadata>(&payload).unwrap_err(),
                postcard::Error::SerdeDeCustom
            );
            assert!(WireMetadata::decode(&payload).is_err());
        }
        let mut huge_path = postcard::to_allocvec(&(header, None::<u8>, None::<&str>)).unwrap();
        huge_path.extend(postcard::to_allocvec(&usize::MAX).unwrap());
        rejects_wire_and_direct(&huge_path);
    }

    #[test]
    fn bounded_preservation_and_scalar_extremes_fit_the_conservative_envelope() {
        let path = RelativeWirePath::from_components([
            vec![255; 65_535],
            vec![0; MAX_WIRE_PATH_BYTES - 65_535 - 6],
        ])
        .unwrap();
        let attrs = WireXattrResult::new(
            (0..crate::protocol::MAX_XATTR_ENTRIES)
                .map(|_| {
                    super::super::WireXattr::new(Bytes::from_static(b"x"), vec![0; 127]).unwrap()
                })
                .collect(),
        )
        .unwrap();
        let metadata = WireMetadata::new(
            path,
            observed(WireEntryKind::File),
            Some(u32::MAX),
            Some((i64::MIN, 999_999_999)),
            Some(attrs),
            Some(WireAcl::new("x".repeat(crate::protocol::MAX_ACL_TEXT_BYTES)).unwrap()),
            Some(u32::MAX),
        )
        .unwrap();
        let encoded = metadata.encode().unwrap();
        assert!(encoded.len() <= MAX_METADATA_CONTROL_BYTES);
        assert_eq!(WireMetadata::decode(&encoded).unwrap(), metadata);
        assert_eq!(
            postcard::from_bytes::<WireMetadata>(&encoded).unwrap(),
            metadata
        );
    }

    proptest! {
        #[test]
        fn observed_metadata_round_trips_dynamic_demands_without_losing_presence_or_identity(
            identity in any::<[u8; 32]>(),
            directory in any::<bool>(),
            components in prop::collection::vec(prop::collection::vec(any::<u8>(), 1..64), 1..8),
            mode in prop::option::of(any::<u32>()),
            modified in prop::option::of((any::<i64>(), 0_u32..1_000_000_000)),
            value in prop::option::of(prop::collection::vec(any::<u8>(), 0..256)),
            acl in prop::option::of("[a-z: \\n]{0,128}"),
            flags in prop::option::of(any::<u32>()),
        ) {
            prop_assume!(mode.is_some() || modified.is_some() || value.is_some() || acl.is_some() || flags.is_some());
            let xattrs = value.map(|value| WireXattrResult::new(vec![super::super::WireXattr::new(Bytes::from_static(b"user.demand"), value).unwrap()]).unwrap());
            let metadata = WireMetadata::new(
                RelativeWirePath::from_components(components).unwrap(), WireMetadataTarget::Observed { kind: if directory { WireEntryKind::Directory } else { WireEntryKind::File }, identity },
                mode, modified, xattrs, acl.map(|acl| WireAcl::new(acl).unwrap()), flags,
            ).unwrap();
            let encoded = metadata.encode().unwrap();
            prop_assert_eq!(WireMetadata::decode(&encoded).unwrap(), metadata.clone());
            prop_assert_eq!(postcard::from_bytes::<WireMetadata>(&encoded).unwrap(), metadata);
        }

        #[test]
        fn arbitrary_metadata_payloads_never_panic(payload in prop::collection::vec(any::<u8>(), 0..4096)) {
            let _ = WireMetadata::decode(&payload);
        }
    }
}
