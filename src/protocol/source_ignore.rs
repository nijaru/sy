//! Read-only source ignore matching for pull destination deletion protection.
use super::codec::{decode_control, encode_control};
use super::{RelativeWirePath, Result, MAX_WIRE_PATH_BYTES};
use bytes::Bytes;
use serde::{Deserialize, Serialize};

// A three-byte path length and two booleans.
pub(super) const MAX_SOURCE_IGNORE_BYTES: usize = MAX_WIRE_PATH_BYTES + 5;

/// Queries ignore policy under the remote source's held root, not destination
/// policy. The path uses the source's physical name, including for selected leaves.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WireSourceIgnoreRequest {
    pub path: RelativeWirePath,
    pub is_directory: bool,
    pub respect_gitignore: bool,
}

impl WireSourceIgnoreRequest {
    pub fn encode(&self) -> Result<Bytes> {
        encode_control(self, MAX_SOURCE_IGNORE_BYTES)
    }

    pub fn decode(payload: &[u8]) -> Result<Self> {
        decode_control(payload, MAX_SOURCE_IGNORE_BYTES)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct WireSourceIgnoreResult {
    pub protected: bool,
}

impl WireSourceIgnoreResult {
    pub fn encode(&self) -> Result<Bytes> {
        encode_control(self, 1)
    }

    pub fn decode(payload: &[u8]) -> Result<Self> {
        decode_control(payload, 1)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn source_ignore_control_uses_typed_postcard_fields() {
        let path = RelativeWirePath::from_components([b"\xff".as_slice()]).unwrap();
        let request = WireSourceIgnoreRequest {
            path: path.clone(),
            is_directory: false,
            respect_gitignore: true,
        };
        let payload = postcard::to_allocvec(&(path.as_encoded(), false, true)).unwrap();
        assert_eq!(request.encode().unwrap().as_ref(), payload);
        assert_eq!(WireSourceIgnoreRequest::decode(&payload).unwrap(), request);
        for len in 0..payload.len() {
            assert!(WireSourceIgnoreRequest::decode(&payload[..len]).is_err());
        }
        let mut trailing = payload;
        trailing.push(0);
        assert!(WireSourceIgnoreRequest::decode(&trailing).is_err());
    }

    #[test]
    fn request_uses_canonical_path_codec_and_bounded_ownership() {
        for path in [&[0, 0][..], &[0, 1, 0, 0], &[0, 1, 0, 1, b'a', 0]] {
            let payload = postcard::to_allocvec(&(path, false, false)).unwrap();
            assert!(WireSourceIgnoreRequest::decode(&payload).is_err());
        }
        let path = RelativeWirePath::from_components([
            vec![0xff; u16::MAX as usize],
            vec![0; MAX_WIRE_PATH_BYTES - 6 - u16::MAX as usize],
        ])
        .unwrap();
        let request = WireSourceIgnoreRequest {
            path,
            is_directory: true,
            respect_gitignore: true,
        };
        let encoded = request.encode().unwrap();
        assert_eq!(encoded.len(), MAX_SOURCE_IGNORE_BYTES);
        assert_eq!(WireSourceIgnoreRequest::decode(&encoded).unwrap(), request);
        let mut huge_claim = postcard::to_allocvec(&u64::MAX).unwrap();
        huge_claim.extend([0; 2]);
        assert!(WireSourceIgnoreRequest::decode(&huge_claim).is_err());
        assert!(WireSourceIgnoreRequest::decode(&vec![0; MAX_SOURCE_IGNORE_BYTES + 1]).is_err());
    }

    #[test]
    fn all_boolean_fields_are_strict_and_result_is_exactly_one_byte() {
        let path = RelativeWirePath::from_components([b"file".as_slice()]).unwrap();
        assert!(WireSourceIgnoreResult::decode(&[]).is_err());
        for value in 0..=u8::MAX {
            if value <= 1 {
                let result = WireSourceIgnoreResult {
                    protected: value == 1,
                };
                assert_eq!(result.encode().unwrap().as_ref(), &[value]);
                assert_eq!(WireSourceIgnoreResult::decode(&[value]).unwrap(), result);
            } else {
                for (is_directory, respect_gitignore) in [(value, 0_u8), (0, value)] {
                    let payload = postcard::to_allocvec(&(
                        path.as_encoded(),
                        is_directory,
                        respect_gitignore,
                    ))
                    .unwrap();
                    assert!(WireSourceIgnoreRequest::decode(&payload).is_err());
                }
                assert!(WireSourceIgnoreResult::decode(&[value]).is_err());
            }
            assert!(WireSourceIgnoreResult::decode(&[value, 0]).is_err());
        }
    }

    proptest! {
        #[test]
        fn request_round_trip(
            components in prop::collection::vec(prop::collection::vec(any::<u8>(), 1..64), 1..8),
            is_directory in any::<bool>(),
            respect_gitignore in any::<bool>(),
        ) {
            let request = WireSourceIgnoreRequest {
                path: RelativeWirePath::from_components(components).unwrap(),
                is_directory,
                respect_gitignore,
            };
            prop_assert_eq!(WireSourceIgnoreRequest::decode(&request.encode().unwrap()).unwrap(), request);
        }

        #[test]
        fn arbitrary_source_ignore_payloads_never_panic(payload in prop::collection::vec(any::<u8>(), 0..4096)) {
            let _ = WireSourceIgnoreRequest::decode(&payload);
            let _ = WireSourceIgnoreResult::decode(&payload);
        }
    }
}
