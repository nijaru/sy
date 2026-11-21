//! Bounded destination-only directory finalization on a Metadata stream.
use super::acl::MAX_ACL_CONTROL_BYTES;
use super::codec::{decode_control, encode_control};
use super::xattr::MAX_XATTR_CONTROL_BYTES;
use super::{
    ProtocolError, RelativeWirePath, Result, WireAcl, WireXattrResult, MAX_WIRE_PATH_BYTES,
};
use crate::engine::domain::Timestamp;
use bytes::Bytes;
use serde::de::{Error as _, SeqAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

pub const DIRECTORY_FINALIZE: u8 = 5;
// The xattr contribution is conservative, not an attainable maximum.
const MAX_REQUEST: usize = 1
    + 32
    + 3
    + 16
    + 1
    + MAX_XATTR_CONTROL_BYTES
    + 1
    + MAX_ACL_CONTROL_BYTES
    + 6
    + 3
    + MAX_WIRE_PATH_BYTES;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WireDirectoryPreservation {
    pub xattrs: Option<WireXattrResult>,
    pub acl: Option<WireAcl>,
    pub flags: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WireDirectoryMetadata {
    pub path: RelativeWirePath,
    pub identity: [u8; 32],
    pub mode: Option<u32>,
    pub modified: Option<Timestamp>,
    pub preservation: WireDirectoryPreservation,
}

impl Serialize for WireDirectoryMetadata {
    fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        validate_mode(self.mode).map_err(serde::ser::Error::custom)?;
        (
            DIRECTORY_FINALIZE,
            self.identity,
            self.mode,
            self.modified,
            &self.preservation,
            &self.path,
        )
            .serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for WireDirectoryMetadata {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        struct DirectoryVisitor;
        impl<'de> Visitor<'de> for DirectoryVisitor {
            type Value = WireDirectoryMetadata;
            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("a bound destination directory finalization")
            }
            fn visit_seq<A: SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> std::result::Result<Self::Value, A::Error> {
                let tag: u8 = seq
                    .next_element()?
                    .ok_or_else(|| A::Error::invalid_length(0, &self))?;
                if tag != DIRECTORY_FINALIZE {
                    return Err(A::Error::custom("invalid directory finalization operation"));
                }
                let identity = seq
                    .next_element()?
                    .ok_or_else(|| A::Error::invalid_length(1, &self))?;
                let mode = seq
                    .next_element()?
                    .ok_or_else(|| A::Error::invalid_length(2, &self))?;
                validate_mode(mode).map_err(A::Error::custom)?;
                let modified = seq
                    .next_element()?
                    .ok_or_else(|| A::Error::invalid_length(3, &self))?;
                let preservation = seq
                    .next_element()?
                    .ok_or_else(|| A::Error::invalid_length(4, &self))?;
                let path = seq
                    .next_element()?
                    .ok_or_else(|| A::Error::invalid_length(5, &self))?;
                Ok(WireDirectoryMetadata {
                    path,
                    identity,
                    mode,
                    modified,
                    preservation,
                })
            }
        }
        deserializer.deserialize_tuple(6, DirectoryVisitor)
    }
}

impl WireDirectoryMetadata {
    pub fn encode(&self) -> Result<Bytes> {
        encode_control(self, MAX_REQUEST)
    }
    pub fn decode(payload: &[u8]) -> Result<Self> {
        decode_control(payload, MAX_REQUEST)
    }
}

fn validate_mode(mode: Option<u32>) -> Result<()> {
    if mode.is_some_and(|mode| mode & !0o7777 != 0) {
        Err(ProtocolError::InvalidMessage(
            "invalid directory finalization mode",
        ))
    } else {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::super::{WireXattr, MAX_ACL_TEXT_BYTES, MAX_XATTR_ENTRIES, MAX_XATTR_TOTAL_BYTES};
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn independent_typed_finalization_fixture() {
        let path = RelativeWirePath::from_components([b"dir\xff".as_slice()]).unwrap();
        let fixture = postcard::to_allocvec(&(
            DIRECTORY_FINALIZE,
            [7_u8; 32],
            Some(0o750_u32),
            Some((-1_i64, 999_999_999_u32)),
            (
                Some(vec![(b"user.a".as_slice(), b"\0\xff".as_slice())]),
                Some("opaque\0ACL"),
                Some(0_u32),
            ),
            path.as_encoded(),
        ))
        .unwrap();
        let decoded = WireDirectoryMetadata::decode(&fixture).unwrap();
        assert_eq!(decoded.path, path);
        assert_eq!(decoded.identity, [7; 32]);
        assert_eq!(decoded.mode, Some(0o750));
        assert_eq!(
            decoded.modified,
            Some(Timestamp::new(-1, 999_999_999).unwrap())
        );
        assert_eq!(
            decoded.preservation.xattrs.as_ref().unwrap().entries()[0].value(),
            b"\0\xff"
        );
        assert_eq!(
            decoded.preservation.acl.as_ref().unwrap().text(),
            "opaque\0ACL"
        );
        assert_eq!(decoded.preservation.flags, Some(0));
        assert_eq!(decoded.encode().unwrap().as_ref(), fixture);
    }

    #[test]
    fn directory_finalization_round_trips_bound_observations_and_explicit_empty_fields() {
        for fields in 0..8 {
            let value = WireDirectoryMetadata {
                path: RelativeWirePath::from_components([b"dir\xff".as_slice()]).unwrap(),
                identity: [42; 32],
                mode: Some(0o750),
                modified: Some(Timestamp::new(-1, 999999999).unwrap()),
                preservation: WireDirectoryPreservation {
                    xattrs: (fields & 1 != 0).then(|| WireXattrResult::new(vec![]).unwrap()),
                    acl: (fields & 2 != 0).then(|| WireAcl::new(String::new()).unwrap()),
                    flags: (fields & 4 != 0).then_some(0),
                },
            };
            let bytes = value.encode().unwrap();
            assert_eq!(WireDirectoryMetadata::decode(&bytes).unwrap(), value);
            for len in 0..bytes.len() {
                assert!(WireDirectoryMetadata::decode(&bytes[..len]).is_err());
            }
            let mut extra = bytes.to_vec();
            extra.push(0);
            assert!(WireDirectoryMetadata::decode(&extra).is_err());
        }
    }

    #[test]
    fn scalar_and_operation_refusals_precede_preservation_and_path_ownership() {
        for tag in 0..=u8::MAX {
            if tag != DIRECTORY_FINALIZE {
                assert_eq!(
                    postcard::from_bytes::<WireDirectoryMetadata>(&[tag]).unwrap_err(),
                    postcard::Error::SerdeDeCustom
                );
            }
        }
        let mode_prefix =
            postcard::to_allocvec(&(DIRECTORY_FINALIZE, [7_u8; 32], Some(0o10000_u32))).unwrap();
        assert_eq!(
            postcard::from_bytes::<WireDirectoryMetadata>(&mode_prefix).unwrap_err(),
            postcard::Error::SerdeDeCustom
        );
        let nanos_prefix = postcard::to_allocvec(&(
            DIRECTORY_FINALIZE,
            [7_u8; 32],
            None::<u32>,
            Some((1_i64, 1_000_000_000_u32)),
        ))
        .unwrap();
        assert_eq!(
            postcard::from_bytes::<WireDirectoryMetadata>(&nanos_prefix).unwrap_err(),
            postcard::Error::SerdeDeCustom
        );
        let invalid = WireDirectoryMetadata {
            path: RelativeWirePath::from_components([b"dir".as_slice()]).unwrap(),
            identity: [7; 32],
            mode: Some(0o10000),
            modified: None,
            preservation: WireDirectoryPreservation::default(),
        };
        assert!(invalid.encode().is_err());
        assert!(postcard::to_allocvec(&invalid).is_err());
    }

    #[test]
    fn nested_bounds_and_aggregate_admission_remain_strict() {
        let path = RelativeWirePath::from_components([b"dir".as_slice()]).unwrap();
        let oversized_acl = "x".repeat(MAX_ACL_TEXT_BYTES + 1);
        let oversized_path = vec![0_u8; MAX_WIRE_PATH_BYTES + 1];
        for (acl, raw_path) in [
            (Some(oversized_acl.as_str()), path.as_encoded()),
            (None, oversized_path.as_slice()),
        ] {
            let fixture = postcard::to_allocvec(&(
                DIRECTORY_FINALIZE,
                [7_u8; 32],
                None::<u32>,
                None::<(i64, u32)>,
                (None::<Vec<(&[u8], &[u8])>>, acl, None::<u32>),
                raw_path,
            ))
            .unwrap();
            assert!(fixture.len() <= MAX_REQUEST);
            assert!(WireDirectoryMetadata::decode(&fixture).is_err());
            assert!(postcard::from_bytes::<WireDirectoryMetadata>(&fixture).is_err());
        }
        // A complete excessive count is rejected before its missing entries.
        let mut count_prefix = postcard::to_allocvec(&(
            DIRECTORY_FINALIZE,
            [7_u8; 32],
            None::<u32>,
            None::<(i64, u32)>,
            1_u8,
        ))
        .unwrap();
        count_prefix.extend(postcard::to_allocvec(&(MAX_XATTR_ENTRIES + 1)).unwrap());
        assert_eq!(
            postcard::from_bytes::<WireDirectoryMetadata>(&count_prefix).unwrap_err(),
            postcard::Error::SerdeDeCustom
        );
        assert!(
            matches!(WireDirectoryMetadata::decode(&vec![255; MAX_REQUEST + 1]),
            Err(ProtocolError::PayloadTooLarge { len, max }) if len == MAX_REQUEST + 1 && max == MAX_REQUEST)
        );
    }

    #[test]
    fn maximum_individual_fields_fit_the_conservative_budget() {
        let value = WireDirectoryMetadata {
            path: RelativeWirePath::from_components([
                vec![255; 65_535],
                vec![0; MAX_WIRE_PATH_BYTES - 65_535 - 6],
            ])
            .unwrap(),
            identity: [255; 32],
            mode: Some(0o7777),
            modified: Some(Timestamp::new(i64::MIN, 999_999_999).unwrap()),
            preservation: WireDirectoryPreservation {
                xattrs: Some(
                    WireXattrResult::new(vec![WireXattr::new(
                        Bytes::from_static(b"a"),
                        vec![255; MAX_XATTR_TOTAL_BYTES - 1],
                    )
                    .unwrap()])
                    .unwrap(),
                ),
                acl: Some(WireAcl::new("a".repeat(MAX_ACL_TEXT_BYTES)).unwrap()),
                flags: Some(u32::MAX),
            },
        };
        assert_eq!(value.path.as_encoded().len(), MAX_WIRE_PATH_BYTES);
        let bytes = value.encode().unwrap();
        assert!(bytes.len() <= MAX_REQUEST);
        assert_eq!(WireDirectoryMetadata::decode(&bytes).unwrap(), value);
        assert_eq!(
            postcard::from_bytes::<WireDirectoryMetadata>(&bytes).unwrap(),
            value
        );
    }

    proptest! {
        #[test]
        fn arbitrary_directory_messages_never_panic(payload in prop::collection::vec(any::<u8>(), 0..4096)) {
            let _ = WireDirectoryMetadata::decode(&payload);
        }

        #[test]
        fn native_scalar_and_presence_values_match_the_typed_schema(
            component in prop::collection::vec(any::<u8>(), 1..256),
            identity in any::<[u8; 32]>(),
            mode in proptest::option::of(0_u32..=0o7777),
            modified in proptest::option::of((any::<i64>(), 0_u32..1_000_000_000)),
            fields in 0_u8..8,
            flags in any::<u32>(),
        ) {
            let path = RelativeWirePath::from_components([component]).unwrap();
            let value = WireDirectoryMetadata {
                path: path.clone(), identity, mode,
                modified: modified.map(|(seconds, nanos)| Timestamp::new(seconds, nanos).unwrap()),
                preservation: WireDirectoryPreservation {
                    xattrs: (fields & 1 != 0).then(|| WireXattrResult::new(vec![]).unwrap()),
                    acl: (fields & 2 != 0).then(|| WireAcl::new(String::new()).unwrap()),
                    flags: (fields & 4 != 0).then_some(flags),
                },
            };
            let fixture = postcard::to_allocvec(&(DIRECTORY_FINALIZE, identity, mode, modified,
                ((fields & 1 != 0).then(Vec::<(&[u8], &[u8])>::new),
                 (fields & 2 != 0).then_some(""), value.preservation.flags), path.as_encoded())).unwrap();
            let encoded = value.encode().unwrap();
            prop_assert_eq!(encoded.as_ref(), fixture.as_slice());
            prop_assert_eq!(WireDirectoryMetadata::decode(&fixture).unwrap(), value.clone());
            prop_assert_eq!(postcard::from_bytes::<WireDirectoryMetadata>(&fixture).unwrap(), value);
        }
    }
}
