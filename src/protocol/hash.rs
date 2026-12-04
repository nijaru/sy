use super::codec::{decode_control, encode_control};
use super::{RelativeWirePath, Result, MAX_WIRE_PATH_BYTES};
use crate::endpoint::existing::FingerprintOptions;
use bytes::Bytes;
use serde::{Deserialize, Serialize};

// Path length prefix, u64 size, identity and five preservation booleans.
pub(super) const MAX_HASH_REQUEST_BYTES: usize = MAX_WIRE_PATH_BYTES + 3 + 10 + 32 + 5;
pub(super) const MAX_HASH_RESULT_BYTES: usize = 10 + 4 * 32;

pub const HASH_DIGEST_LEN: usize = 32;
pub const HASH_IDENTITY_LEN: usize = 32;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WireHashRequest {
    pub path: RelativeWirePath,
    file_size: u64,
    identity: [u8; HASH_IDENTITY_LEN],
    preservation: FingerprintOptions,
}

impl WireHashRequest {
    pub const fn new(
        path: RelativeWirePath,
        file_size: u64,
        identity: [u8; HASH_IDENTITY_LEN],
        preservation: FingerprintOptions,
    ) -> Self {
        Self {
            path,
            file_size,
            identity,
            preservation,
        }
    }

    pub const fn file_size(&self) -> u64 {
        self.file_size
    }

    pub const fn identity(&self) -> &[u8; HASH_IDENTITY_LEN] {
        &self.identity
    }

    pub const fn preservation(&self) -> FingerprintOptions {
        self.preservation
    }

    pub fn encode(&self) -> Result<Bytes> {
        encode_control(self, MAX_HASH_REQUEST_BYTES)
    }

    pub fn decode(payload: &[u8]) -> Result<Self> {
        decode_control(payload, MAX_HASH_REQUEST_BYTES)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct WireHashResult {
    file_size: u64,
    identity: [u8; HASH_IDENTITY_LEN],
    digest: [u8; HASH_DIGEST_LEN],
    preservation: [u8; HASH_DIGEST_LEN],
    binding: [u8; HASH_DIGEST_LEN],
}

impl WireHashResult {
    pub const fn new(
        file_size: u64,
        identity: [u8; HASH_IDENTITY_LEN],
        digest: [u8; HASH_DIGEST_LEN],
        preservation: [u8; HASH_DIGEST_LEN],
        binding: [u8; HASH_DIGEST_LEN],
    ) -> Self {
        Self {
            file_size,
            identity,
            digest,
            preservation,
            binding,
        }
    }

    pub const fn file_size(self) -> u64 {
        self.file_size
    }

    pub const fn identity(self) -> [u8; HASH_IDENTITY_LEN] {
        self.identity
    }

    pub const fn digest(self) -> [u8; HASH_DIGEST_LEN] {
        self.digest
    }

    pub const fn preservation(self) -> [u8; HASH_DIGEST_LEN] {
        self.preservation
    }

    pub const fn binding(self) -> [u8; HASH_DIGEST_LEN] {
        self.binding
    }

    pub fn encode(self) -> Result<Bytes> {
        encode_control(&self, MAX_HASH_RESULT_BYTES)
    }

    pub fn decode(payload: &[u8]) -> Result<Self> {
        decode_control(payload, MAX_HASH_RESULT_BYTES)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::ProtocolError;
    use proptest::prelude::*;

    fn path() -> RelativeWirePath {
        RelativeWirePath::from_components([b"dir".as_slice(), b"f\xff".as_slice()]).unwrap()
    }

    fn exact<T: std::fmt::Debug + PartialEq>(
        payload: &[u8],
        expected: &T,
        decode: fn(&[u8]) -> Result<T>,
    ) {
        assert_eq!(&decode(payload).unwrap(), expected);
        for length in 0..payload.len() {
            assert!(decode(&payload[..length]).is_err(), "prefix {length}");
        }
        let mut trailing = payload.to_vec();
        trailing.push(0);
        assert!(decode(&trailing).is_err());
    }

    #[test]
    fn hash_request_uses_typed_postcard_fields() {
        for selection in 0..32 {
            let flags: [bool; 5] = std::array::from_fn(|bit| selection & (1 << bit) != 0);
            let [permissions, times, xattrs, acls, bsd_flags] = flags;
            let options = FingerprintOptions {
                permissions,
                times,
                xattrs,
                acls,
                bsd_flags,
            };
            let path = path();
            let payload =
                postcard::to_allocvec(&(path.as_encoded(), 42_u64, [7_u8; 32], flags)).unwrap();
            let request = WireHashRequest::new(path, 42, [7; 32], options);
            assert_eq!(request.encode().unwrap().as_ref(), payload);
            exact(&payload, &request, WireHashRequest::decode);
            assert_eq!(request.preservation(), options);
        }
    }

    #[test]
    fn hash_result_uses_typed_postcard_fields() {
        let payload =
            postcard::to_allocvec(&(42_u64, [7_u8; 32], [9_u8; 32], [8_u8; 32], [6_u8; 32]))
                .unwrap();
        let result = WireHashResult::new(42, [7; 32], [9; 32], [8; 32], [6; 32]);
        assert_eq!(result.encode().unwrap().as_ref(), payload);
        exact(&payload, &result, WireHashResult::decode);
        assert_eq!(result.identity(), [7; 32]);
        assert_eq!(result.digest(), [9; 32]);
        assert_eq!(result.preservation(), [8; 32]);
        assert_eq!(result.binding(), [6; 32]);
    }

    #[test]
    fn hash_preservation_requires_five_strict_booleans() {
        for field in 0..5 {
            for invalid in 2..=u8::MAX {
                let mut flags = [0_u8; 5];
                flags[field] = invalid;
                let payload =
                    postcard::to_allocvec(&(path().as_encoded(), 42_u64, [7_u8; 32], flags))
                        .unwrap();
                assert!(WireHashRequest::decode(&payload).is_err());
            }
        }
    }

    #[test]
    fn hash_bounds_paths_and_aggregate_before_deserialization() {
        let first = vec![b'a'; u16::MAX as usize];
        let second = vec![b'b'; MAX_WIRE_PATH_BYTES - 6 - first.len()];
        let path =
            RelativeWirePath::from_components([first.as_slice(), second.as_slice()]).unwrap();
        let request = WireHashRequest::new(path, u64::MAX, [7; 32], FingerprintOptions::default());
        let payload = request.encode().unwrap();
        assert_eq!(payload.len(), MAX_HASH_REQUEST_BYTES);
        assert_eq!(WireHashRequest::decode(&payload).unwrap(), request);
        let result = WireHashResult::new(u64::MAX, [7; 32], [9; 32], [8; 32], [6; 32]);
        let payload = result.encode().unwrap();
        assert_eq!(payload.len(), MAX_HASH_RESULT_BYTES);
        assert_eq!(WireHashResult::decode(&payload).unwrap(), result);

        for invalid_path in [vec![0, 1, 0, 0], vec![b'a'; MAX_WIRE_PATH_BYTES + 1]] {
            let payload =
                postcard::to_allocvec(&(invalid_path.as_slice(), 0_u64, [7_u8; 32], [false; 5]))
                    .unwrap();
            assert!(payload.len() <= MAX_HASH_REQUEST_BYTES);
            assert!(WireHashRequest::decode(&payload).is_err());
        }
        let huge_claim = postcard::to_allocvec(&u64::MAX).unwrap();
        assert!(WireHashRequest::decode(&huge_claim).is_err());
        assert!(matches!(
            WireHashRequest::decode(&vec![255; MAX_HASH_REQUEST_BYTES + 1]),
            Err(ProtocolError::PayloadTooLarge { .. })
        ));
        assert!(matches!(
            WireHashResult::decode(&[255; MAX_HASH_RESULT_BYTES + 1]),
            Err(ProtocolError::PayloadTooLarge { .. })
        ));
    }

    proptest! {
        #[test]
        fn arbitrary_hash_payloads_never_panic(payload in prop::collection::vec(any::<u8>(), 0..4096)) {
            let _ = WireHashRequest::decode(&payload);
            let _ = WireHashResult::decode(&payload);
        }

        #[test]
        fn hash_messages_preserve_all_scalars(size in any::<u64>(), identity in any::<[u8; 32]>(), digest in any::<[u8; 32]>(), preservation in any::<[u8; 32]>(), binding in any::<[u8; 32]>()) {
            let request = WireHashRequest::new(path(), size, identity, FingerprintOptions::default());
            prop_assert_eq!(WireHashRequest::decode(&request.encode().unwrap()).unwrap(), request);
            let result = WireHashResult::new(size, identity, digest, preservation, binding);
            prop_assert_eq!(WireHashResult::decode(&result.encode().unwrap()).unwrap(), result);
        }
    }
}
