use super::codec::{decode_control, encode_control};
use super::{ProtocolError, RelativeWirePath, Result, MAX_WIRE_PATH_BYTES};
use bytes::Bytes;
use serde::{Deserialize, Deserializer, Serialize};

// Valid block sizes need at most three Postcard varint bytes.
pub(super) const MAX_SIGNATURE_REQUEST_BYTES: usize = MAX_WIRE_PATH_BYTES + 3 + 3 + 32;
pub(super) const MAX_SIGNATURE_BYTES: usize = 10 + 3 + 5 + STRONG_SIGNATURE_LEN;
pub(super) const MAX_SIGNATURE_END_BYTES: usize = 10 + 10 + BASIS_IDENTITY_LEN;

pub const MIN_SIGNATURE_BLOCK_SIZE: u32 = 4 * 1024;
pub const MAX_SIGNATURE_BLOCK_SIZE: u32 = 1024 * 1024;
pub const STRONG_SIGNATURE_LEN: usize = 16;
const BASIS_IDENTITY_LEN: usize = 32;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(transparent)]
pub struct SignatureBlockSize(u32);

impl<'de> Deserialize<'de> for SignatureBlockSize {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        Self::new(u32::deserialize(deserializer)?).map_err(serde::de::Error::custom)
    }
}

impl SignatureBlockSize {
    pub fn new(bytes: u32) -> Result<Self> {
        if bytes < MIN_SIGNATURE_BLOCK_SIZE {
            return Err(ProtocolError::InvalidField {
                field: "signature_block_size",
                reason: "block size is below the protocol minimum",
            });
        }
        if bytes > MAX_SIGNATURE_BLOCK_SIZE {
            return Err(ProtocolError::InvalidField {
                field: "signature_block_size",
                reason: "block size exceeds the protocol maximum",
            });
        }
        if !bytes.is_power_of_two() {
            return Err(ProtocolError::InvalidField {
                field: "signature_block_size",
                reason: "block size must be a power of two",
            });
        }
        Ok(Self(bytes))
    }

    pub const fn get(self) -> u32 {
        self.0
    }
}

impl TryFrom<usize> for SignatureBlockSize {
    type Error = ProtocolError;

    fn try_from(bytes: usize) -> Result<Self> {
        let bytes = u32::try_from(bytes).map_err(|_| ProtocolError::InvalidField {
            field: "signature_block_size",
            reason: "block size exceeds u32",
        })?;
        Self::new(bytes)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WireSignatureRequest {
    pub path: RelativeWirePath,
    pub block_size: SignatureBlockSize,
    pub expected_identity: [u8; BASIS_IDENTITY_LEN],
}

impl WireSignatureRequest {
    pub fn encode(&self) -> Result<Bytes> {
        encode_control(self, MAX_SIGNATURE_REQUEST_BYTES)
    }

    pub fn decode(payload: &[u8]) -> Result<Self> {
        decode_control(payload, MAX_SIGNATURE_REQUEST_BYTES)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct WireSignature {
    index: u64,
    size: u32,
    weak: u32,
    strong: [u8; STRONG_SIGNATURE_LEN],
}

impl WireSignature {
    pub fn new(
        index: u64,
        size: u32,
        weak: u32,
        strong: [u8; STRONG_SIGNATURE_LEN],
    ) -> Result<Self> {
        if size == 0 || size > MAX_SIGNATURE_BLOCK_SIZE {
            return Err(ProtocolError::InvalidField {
                field: "signature_size",
                reason: "signature block size must be within protocol bounds",
            });
        }
        Ok(Self {
            index,
            size,
            weak,
            strong,
        })
    }

    pub const fn index(self) -> u64 {
        self.index
    }

    pub const fn size(self) -> u32 {
        self.size
    }

    pub const fn weak(self) -> u32 {
        self.weak
    }

    pub const fn strong(self) -> [u8; STRONG_SIGNATURE_LEN] {
        self.strong
    }

    pub fn encode(self) -> Result<Bytes> {
        encode_control(&self, MAX_SIGNATURE_BYTES)
    }

    pub fn decode(payload: &[u8]) -> Result<Self> {
        decode_control(payload, MAX_SIGNATURE_BYTES)
    }
}

impl<'de> Deserialize<'de> for WireSignature {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        let (index, size, weak, strong) = Deserialize::deserialize(deserializer)?;
        Self::new(index, size, weak, strong).map_err(serde::de::Error::custom)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct WireSignatureEnd {
    file_size: u64,
    block_count: u64,
    basis_identity: [u8; BASIS_IDENTITY_LEN],
}

impl WireSignatureEnd {
    pub fn new(
        file_size: u64,
        block_count: u64,
        basis_identity: [u8; BASIS_IDENTITY_LEN],
    ) -> Result<Self> {
        if (file_size == 0) != (block_count == 0) {
            return Err(ProtocolError::InvalidField {
                field: "signature_end",
                reason: "empty file size and block count must agree",
            });
        }
        Ok(Self {
            file_size,
            block_count,
            basis_identity,
        })
    }

    pub const fn file_size(self) -> u64 {
        self.file_size
    }

    pub const fn block_count(self) -> u64 {
        self.block_count
    }

    pub const fn basis_identity(self) -> [u8; BASIS_IDENTITY_LEN] {
        self.basis_identity
    }

    pub fn encode(self) -> Result<Bytes> {
        encode_control(&self, MAX_SIGNATURE_END_BYTES)
    }

    pub fn decode(payload: &[u8]) -> Result<Self> {
        decode_control(payload, MAX_SIGNATURE_END_BYTES)
    }
}

impl<'de> Deserialize<'de> for WireSignatureEnd {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        let (file_size, block_count, basis_identity) = Deserialize::deserialize(deserializer)?;
        Self::new(file_size, block_count, basis_identity).map_err(serde::de::Error::custom)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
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
    fn signature_request_uses_typed_postcard_fields() {
        let path = path();
        let payload = postcard::to_allocvec(&(path.as_encoded(), 4096_u32, [7_u8; 32])).unwrap();
        let request = WireSignatureRequest {
            path,
            block_size: SignatureBlockSize::new(4096).unwrap(),
            expected_identity: [7; 32],
        };
        assert_eq!(request.encode().unwrap().as_ref(), payload);
        exact(&payload, &request, WireSignatureRequest::decode);
    }

    #[test]
    fn signature_record_uses_typed_postcard_fields() {
        let payload =
            postcard::to_allocvec(&(7_u64, 4096_u32, 0x1234_5678_u32, [9_u8; 16])).unwrap();
        let signature = WireSignature::new(7, 4096, 0x1234_5678, [9; 16]).unwrap();
        assert_eq!(signature.encode().unwrap().as_ref(), payload);
        exact(&payload, &signature, WireSignature::decode);
    }

    #[test]
    fn signature_end_uses_typed_postcard_fields() {
        for (size, count) in [(0_u64, 0_u64), (4097, 2)] {
            let payload = postcard::to_allocvec(&(size, count, [9_u8; 32])).unwrap();
            let end = WireSignatureEnd::new(size, count, [9; 32]).unwrap();
            assert_eq!(end.encode().unwrap().as_ref(), payload);
            exact(&payload, &end, WireSignatureEnd::decode);
        }
    }

    #[test]
    fn signature_private_invariants_hold_even_through_direct_serde() {
        for invalid in [
            0_u32,
            1024,
            4095,
            4097,
            MAX_SIGNATURE_BLOCK_SIZE + 1,
            u32::MAX,
        ] {
            assert!(SignatureBlockSize::new(invalid).is_err());
            assert!(postcard::from_bytes::<SignatureBlockSize>(
                &postcard::to_allocvec(&invalid).unwrap()
            )
            .is_err());
            let payload =
                postcard::to_allocvec(&(path().as_encoded(), invalid, [7_u8; 32])).unwrap();
            assert!(WireSignatureRequest::decode(&payload).is_err());
        }
        for power in 12..=20 {
            let size = 1_u32 << power;
            let block = SignatureBlockSize::new(size).unwrap();
            assert_eq!(
                postcard::from_bytes::<SignatureBlockSize>(&postcard::to_allocvec(&size).unwrap())
                    .unwrap(),
                block
            );
        }
        for invalid in [0, MAX_SIGNATURE_BLOCK_SIZE + 1, u32::MAX] {
            assert!(WireSignature::new(0, invalid, 0, [0; 16]).is_err());
            let payload = postcard::to_allocvec(&(0_u64, invalid, 0_u32, [0_u8; 16])).unwrap();
            assert!(WireSignature::decode(&payload).is_err());
            assert!(postcard::from_bytes::<WireSignature>(&payload).is_err());
        }
        for (size, count) in [(0_u64, 1_u64), (1, 0), (u64::MAX, 0), (0, u64::MAX)] {
            assert!(WireSignatureEnd::new(size, count, [0; 32]).is_err());
            let payload = postcard::to_allocvec(&(size, count, [0_u8; 32])).unwrap();
            assert!(WireSignatureEnd::decode(&payload).is_err());
            assert!(postcard::from_bytes::<WireSignatureEnd>(&payload).is_err());
        }
    }

    #[test]
    fn signature_controls_bound_paths_and_aggregate_before_deserialization() {
        let first = vec![b'a'; u16::MAX as usize];
        let second = vec![b'b'; MAX_WIRE_PATH_BYTES - 6 - first.len()];
        let path =
            RelativeWirePath::from_components([first.as_slice(), second.as_slice()]).unwrap();
        let request = WireSignatureRequest {
            path,
            block_size: SignatureBlockSize::new(MAX_SIGNATURE_BLOCK_SIZE).unwrap(),
            expected_identity: [7; 32],
        };
        let payload = request.encode().unwrap();
        assert_eq!(payload.len(), MAX_SIGNATURE_REQUEST_BYTES);
        assert_eq!(WireSignatureRequest::decode(&payload).unwrap(), request);
        let signature =
            WireSignature::new(u64::MAX, MAX_SIGNATURE_BLOCK_SIZE, u32::MAX, [9; 16]).unwrap();
        let payload = signature.encode().unwrap();
        assert_eq!(payload.len(), MAX_SIGNATURE_BYTES);
        assert_eq!(WireSignature::decode(&payload).unwrap(), signature);
        let end = WireSignatureEnd::new(u64::MAX, u64::MAX, [9; 32]).unwrap();
        let payload = end.encode().unwrap();
        assert_eq!(payload.len(), MAX_SIGNATURE_END_BYTES);
        assert_eq!(WireSignatureEnd::decode(&payload).unwrap(), end);

        for invalid_path in [vec![0, 1, 0, 0], vec![b'a'; MAX_WIRE_PATH_BYTES + 1]] {
            let payload = postcard::to_allocvec(&(
                invalid_path.as_slice(),
                MIN_SIGNATURE_BLOCK_SIZE,
                [7_u8; 32],
            ))
            .unwrap();
            assert!(payload.len() <= MAX_SIGNATURE_REQUEST_BYTES);
            assert!(WireSignatureRequest::decode(&payload).is_err());
        }
        assert!(WireSignatureRequest::decode(&postcard::to_allocvec(&u64::MAX).unwrap()).is_err());
        assert!(matches!(
            WireSignatureRequest::decode(&vec![255; MAX_SIGNATURE_REQUEST_BYTES + 1]),
            Err(ProtocolError::PayloadTooLarge { .. })
        ));
        assert!(matches!(
            WireSignature::decode(&[255; MAX_SIGNATURE_BYTES + 1]),
            Err(ProtocolError::PayloadTooLarge { .. })
        ));
        assert!(matches!(
            WireSignatureEnd::decode(&[255; MAX_SIGNATURE_END_BYTES + 1]),
            Err(ProtocolError::PayloadTooLarge { .. })
        ));
    }

    proptest! {
        #[test]
        fn arbitrary_signature_payloads_never_panic(payload in prop::collection::vec(any::<u8>(), 0..4096)) {
            let _ = WireSignatureRequest::decode(&payload);
            let _ = WireSignature::decode(&payload);
            let _ = WireSignatureEnd::decode(&payload);
        }

        #[test]
        fn signature_messages_preserve_all_scalars(index in any::<u64>(), size in 1..=MAX_SIGNATURE_BLOCK_SIZE, weak in any::<u32>(), strong in any::<[u8;16]>(), identity in any::<[u8;32]>()) {
            let signature = WireSignature::new(index, size, weak, strong).unwrap();
            prop_assert_eq!(WireSignature::decode(&signature.encode().unwrap()).unwrap(), signature);
            let end = WireSignatureEnd::new(u64::from(size), index.max(1), identity).unwrap();
            prop_assert_eq!(WireSignatureEnd::decode(&end.encode().unwrap()).unwrap(), end);
        }
    }
}
