//! Bounded, read-only SOURCE symlink capture on a Metadata stream.
use super::codec::{decode_control, encode_control};
use super::{ProtocolError, RelativeWirePath, Result, WirePath, MAX_WIRE_PATH_BYTES};
use crate::engine::domain::Timestamp;
use bytes::Bytes;
use serde::de::{Error as _, SeqAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

pub(crate) const LINK_CAPTURE: u8 = 8;
const MAX_REQUEST: usize = 1 + 32 + 3 + MAX_WIRE_PATH_BYTES;
const MAX_RESULT: usize = 15 + 3 + MAX_WIRE_PATH_BYTES;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct WireLinkCapture {
    pub path: RelativeWirePath,
    pub identity: [u8; 32],
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct WireLinkCaptureResult {
    pub target: WirePath,
    pub modified: Timestamp,
}

impl Serialize for WireLinkCapture {
    fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        (LINK_CAPTURE, self.identity, &self.path).serialize(serializer)
    }
}
impl<'de> Deserialize<'de> for WireLinkCapture {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        struct LinkVisitor;
        impl<'de> Visitor<'de> for LinkVisitor {
            type Value = WireLinkCapture;
            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("an observed SOURCE symlink capture")
            }
            fn visit_seq<A: SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> std::result::Result<Self::Value, A::Error> {
                let tag: u8 = seq
                    .next_element()?
                    .ok_or_else(|| A::Error::invalid_length(0, &self))?;
                if tag != LINK_CAPTURE {
                    return Err(A::Error::custom("invalid SOURCE symlink capture operation"));
                }
                let identity = seq
                    .next_element()?
                    .ok_or_else(|| A::Error::invalid_length(1, &self))?;
                let path = seq
                    .next_element()?
                    .ok_or_else(|| A::Error::invalid_length(2, &self))?;
                Ok(WireLinkCapture { path, identity })
            }
        }
        deserializer.deserialize_tuple(3, LinkVisitor)
    }
}
impl Serialize for WireLinkCaptureResult {
    fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        require_target(&self.target).map_err(serde::ser::Error::custom)?;
        (self.modified, &self.target).serialize(serializer)
    }
}
impl<'de> Deserialize<'de> for WireLinkCaptureResult {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        let (modified, target) = Deserialize::deserialize(deserializer)?;
        require_target(&target).map_err(serde::de::Error::custom)?;
        Ok(Self { target, modified })
    }
}

fn require_target(target: &WirePath) -> Result<()> {
    if target.as_bytes().is_empty() {
        Err(ProtocolError::InvalidMessage(
            "empty captured SOURCE symlink target",
        ))
    } else {
        Ok(())
    }
}

impl WireLinkCapture {
    pub fn encode(&self) -> Result<Bytes> {
        encode_control(self, MAX_REQUEST)
    }
    pub fn decode(payload: &[u8]) -> Result<Self> {
        decode_control(payload, MAX_REQUEST)
    }
}
impl WireLinkCaptureResult {
    pub fn encode(&self) -> Result<Bytes> {
        encode_control(self, MAX_RESULT)
    }
    pub fn decode(payload: &[u8]) -> Result<Self> {
        decode_control(payload, MAX_RESULT)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn independent_typed_link_request_fixture() {
        let path = RelativeWirePath::from_components([b"link\xff".as_slice()]).unwrap();
        let fixture =
            postcard::to_allocvec(&(LINK_CAPTURE, [7_u8; 32], path.as_encoded())).unwrap();
        let result = WireLinkCapture::decode(&fixture).unwrap();
        assert_eq!(result.path, path);
        assert_eq!(result.identity, [7; 32]);
        assert_eq!(result.encode().unwrap().as_ref(), fixture);
    }

    #[test]
    fn independent_typed_link_result_fixture() {
        let target = b"../target\0\xff".as_slice();
        let fixture = postcard::to_allocvec(&((-1_i64, 999_999_999_u32), target)).unwrap();
        let result = WireLinkCaptureResult::decode(&fixture).unwrap();
        assert_eq!(result.target.as_bytes(), target);
        assert_eq!(result.modified, Timestamp::new(-1, 999_999_999).unwrap());
        assert_eq!(result.encode().unwrap().as_ref(), fixture);
    }

    #[test]
    fn exact_budgets_and_direct_serde_keep_native_bytes() {
        let request = WireLinkCapture {
            path: RelativeWirePath::from_components([
                vec![255; 65_535],
                vec![0; MAX_WIRE_PATH_BYTES - 65_535 - 6],
            ])
            .unwrap(),
            identity: [255; 32],
        };
        let encoded = request.encode().unwrap();
        assert_eq!(encoded.len(), MAX_REQUEST);
        assert_eq!(
            postcard::from_bytes::<WireLinkCapture>(&encoded).unwrap(),
            request
        );
        let result = WireLinkCaptureResult {
            target: WirePath::new(vec![255; MAX_WIRE_PATH_BYTES]).unwrap(),
            modified: Timestamp::new(i64::MIN, 999_999_999).unwrap(),
        };
        let encoded = result.encode().unwrap();
        assert_eq!(encoded.len(), MAX_RESULT);
        assert_eq!(
            postcard::from_bytes::<WireLinkCaptureResult>(&encoded).unwrap(),
            result
        );
        assert!(
            matches!(WireLinkCapture::decode(&vec![255; MAX_REQUEST + 1]),
            Err(ProtocolError::PayloadTooLarge { len, max }) if len == MAX_REQUEST + 1 && max == MAX_REQUEST)
        );
        assert!(
            matches!(WireLinkCaptureResult::decode(&vec![255; MAX_RESULT + 1]),
            Err(ProtocolError::PayloadTooLarge { len, max }) if len == MAX_RESULT + 1 && max == MAX_RESULT)
        );
    }

    #[test]
    fn direct_serde_refuses_invalid_operation_scalars_and_target() {
        for tag in 0..=u8::MAX {
            if tag != LINK_CAPTURE {
                assert_eq!(
                    postcard::from_bytes::<WireLinkCapture>(&[tag]).unwrap_err(),
                    postcard::Error::SerdeDeCustom
                );
            }
        }
        // Scalar refusal precedes even a missing target body.
        let prefix = postcard::to_allocvec(&(0_i64, 1_000_000_000_u32)).unwrap();
        assert_eq!(
            postcard::from_bytes::<WireLinkCaptureResult>(&prefix).unwrap_err(),
            postcard::Error::SerdeDeCustom
        );
        let empty = WireLinkCaptureResult {
            target: WirePath::new(Bytes::new()).unwrap(),
            modified: Timestamp::UNIX_EPOCH,
        };
        assert!(empty.encode().is_err());
        assert!(postcard::to_allocvec(&empty).is_err());
        let empty = postcard::to_allocvec(&((0_i64, 0_u32), b"".as_slice())).unwrap();
        assert!(postcard::from_bytes::<WireLinkCaptureResult>(&empty).is_err());
        let too_long = vec![255_u8; MAX_WIRE_PATH_BYTES + 1];
        let bytes = postcard::to_allocvec(&((0_i64, 0_u32), too_long.as_slice())).unwrap();
        assert!(bytes.len() < MAX_RESULT);
        assert!(WireLinkCaptureResult::decode(&bytes).is_err());
        assert!(postcard::from_bytes::<WireLinkCaptureResult>(&bytes).is_err());
        let malformed =
            postcard::to_allocvec(&(LINK_CAPTURE, [7_u8; 32], b"bad".as_slice())).unwrap();
        assert!(WireLinkCapture::decode(&malformed).is_err());
    }

    proptest::proptest! {
        #[test]
        fn opaque_native_targets_and_paths_match_independent_schema(
            component in proptest::collection::vec(proptest::prelude::any::<u8>(), 1..256),
            target in proptest::collection::vec(proptest::prelude::any::<u8>(), 1..1024),
            identity in proptest::prelude::any::<[u8; 32]>(),
            seconds in proptest::prelude::any::<i64>(),
            nanos in 0_u32..1_000_000_000,
        ) {
            let request = WireLinkCapture { path: RelativeWirePath::from_components([component]).unwrap(), identity };
            let fixture = postcard::to_allocvec(&(LINK_CAPTURE, identity, request.path.as_encoded())).unwrap();
            let encoded = request.encode().unwrap();
            proptest::prop_assert_eq!(encoded.as_ref(), fixture.as_slice());
            proptest::prop_assert_eq!(WireLinkCapture::decode(&fixture).unwrap(), request);
            let result = WireLinkCaptureResult { target: WirePath::new(target).unwrap(), modified: Timestamp::new(seconds, nanos).unwrap() };
            let fixture = postcard::to_allocvec(&((seconds, nanos), result.target.as_bytes())).unwrap();
            let encoded = result.encode().unwrap();
            proptest::prop_assert_eq!(encoded.as_ref(), fixture.as_slice());
            proptest::prop_assert_eq!(WireLinkCaptureResult::decode(&fixture).unwrap(), result);
        }

        #[test]
        fn arbitrary_captures_never_panic(bytes in proptest::collection::vec(proptest::prelude::any::<u8>(), 0..4096)) {
            let _ = WireLinkCapture::decode(&bytes);
            let _ = WireLinkCaptureResult::decode(&bytes);
        }
    }

    #[test]
    fn link_capsule_preserves_opaque_targets_and_signed_time_and_refuses_malformed_data() {
        let request = WireLinkCapture {
            path: RelativeWirePath::from_components([b"link\xff".as_slice()]).unwrap(),
            identity: [7; 32],
        };
        let encoded = request.encode().unwrap();
        let decoded = WireLinkCapture::decode(&encoded).unwrap();
        assert_eq!(decoded.path, request.path);
        assert_eq!(decoded.identity, request.identity);
        let time = Timestamp::new(-1, 999_999_999).unwrap();
        let result = WireLinkCaptureResult {
            target: WirePath::new(Bytes::from_static(b"../dangling\xff")).unwrap(),
            modified: time,
        };
        let encoded_result = result.encode().unwrap();
        let decoded = WireLinkCaptureResult::decode(&encoded_result).unwrap();
        assert_eq!(decoded.target, result.target);
        assert_eq!(decoded.modified, time);
        for len in 0..encoded.len() {
            assert!(WireLinkCapture::decode(&encoded[..len]).is_err());
        }
        for len in 0..encoded_result.len() {
            assert!(WireLinkCaptureResult::decode(&encoded_result[..len]).is_err());
        }
        let mut trailing = encoded.to_vec();
        trailing.push(0);
        assert!(WireLinkCapture::decode(&trailing).is_err());
        let mut trailing = encoded_result.to_vec();
        trailing.push(0);
        assert!(WireLinkCaptureResult::decode(&trailing).is_err());
        for (target, nanoseconds) in [(b"".as_slice(), 0), (b"target", 1_000_000_000)] {
            let malformed = postcard::to_allocvec(&((0_i64, nanoseconds), target)).unwrap();
            assert!(WireLinkCaptureResult::decode(&malformed).is_err());
        }
        assert!(WireLinkCapture::decode(&vec![0; MAX_REQUEST + 1]).is_err());
        assert!(WireLinkCaptureResult::decode(&vec![0; MAX_RESULT + 1]).is_err());
    }
}
