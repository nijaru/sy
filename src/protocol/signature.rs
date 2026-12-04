use super::codec::{decode_control, encode_control};
use super::{ProtocolError, RelativeWirePath, Result, MAX_WIRE_PATH_BYTES};
use bytes::Bytes;
use serde::{Deserialize, Deserializer, Serialize};

// Valid block sizes need at most three Postcard varint bytes.
pub(super) const MAX_SIGNATURE_REQUEST_BYTES: usize = MAX_WIRE_PATH_BYTES + 3 + 3 + 32 + 10;
pub const MAX_SIGNATURE_BATCH_RECORDS: usize = 512;
pub const SIGNATURE_RECORD_BYTES: usize = 4 + STRONG_SIGNATURE_LEN;
pub const MAX_SIGNATURE_BATCH_BYTES: usize = MAX_SIGNATURE_BATCH_RECORDS * SIGNATURE_RECORD_BYTES;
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
    pub basis_size: u64,
    pub expected_identity: [u8; BASIS_IDENTITY_LEN],
}

impl WireSignatureRequest {
    pub fn encode(&self) -> Result<Bytes> {
        self.validate()?;
        encode_control(self, MAX_SIGNATURE_REQUEST_BYTES)
    }

    pub fn decode(payload: &[u8]) -> Result<Self> {
        let request: Self = decode_control(payload, MAX_SIGNATURE_REQUEST_BYTES)?;
        request.validate()?;
        Ok(request)
    }

    fn validate(&self) -> Result<()> {
        super::WireDeltaFetchRequest::validate_basis(self.block_size, self.basis_size)
    }
}

/// Raw packed records. The request supplies the block geometry and stream
/// order supplies the index, including the final partial block.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SignatureBatch(Bytes);

impl SignatureBatch {
    pub fn record_count(payload_len: usize) -> Result<usize> {
        if payload_len == 0
            || payload_len > MAX_SIGNATURE_BATCH_BYTES
            || !payload_len.is_multiple_of(SIGNATURE_RECORD_BYTES)
        {
            return Err(ProtocolError::InvalidMessage(
                "invalid signature batch length",
            ));
        }
        Ok(payload_len / SIGNATURE_RECORD_BYTES)
    }

    pub fn decode(payload: Bytes) -> Result<Self> {
        Self::record_count(payload.len())?;
        Ok(Self(payload))
    }

    pub fn into_payload(self) -> Bytes {
        self.0
    }

    pub fn records(&self) -> impl ExactSizeIterator<Item = (u32, [u8; STRONG_SIGNATURE_LEN])> + '_ {
        self.0
            .as_chunks::<SIGNATURE_RECORD_BYTES>()
            .0
            .iter()
            .map(|record| {
                let (weak, strong) = record.split_at(4);
                (
                    u32::from_le_bytes(weak.try_into().expect("fixed weak checksum")),
                    strong.try_into().expect("fixed strong checksum"),
                )
            })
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

    #[test]
    fn batch_records_are_fixed_width_little_endian() {
        let raw = [0x78, 0x56, 0x34, 0x12]
            .into_iter()
            .chain([9; 16])
            .collect::<Vec<_>>();
        let batch = SignatureBatch::decode(Bytes::copy_from_slice(&raw)).unwrap();
        assert_eq!(
            batch.records().collect::<Vec<_>>(),
            vec![(0x1234_5678, [9; 16])]
        );
        assert_eq!(batch.into_payload().as_ref(), raw);
        for size in [
            0,
            1,
            19,
            21,
            MAX_SIGNATURE_BATCH_BYTES - 1,
            MAX_SIGNATURE_BATCH_BYTES + 20,
        ] {
            assert!(SignatureBatch::decode(Bytes::from(vec![0; size])).is_err());
        }
        assert_eq!(
            SignatureBatch::record_count(MAX_SIGNATURE_BATCH_BYTES).unwrap(),
            512
        );
    }

    #[test]
    fn request_and_end_round_trip_with_bounded_basis_geometry() {
        let request = WireSignatureRequest {
            path: RelativeWirePath::from_components([b"basis"]).unwrap(),
            basis_size: 4097,
            block_size: SignatureBlockSize::new(4096).unwrap(),
            expected_identity: [7; 32],
        };
        let payload = request.encode().unwrap();
        assert_eq!(WireSignatureRequest::decode(&payload).unwrap(), request);
        for length in 0..payload.len() {
            assert!(WireSignatureRequest::decode(&payload[..length]).is_err());
        }
        assert!(WireSignatureRequest {
            basis_size: u64::MAX,
            ..request
        }
        .encode()
        .is_err());
        for (bytes, blocks) in [(0, 0), (4097, 2)] {
            let end = WireSignatureEnd::new(bytes, blocks, [7; 32]).unwrap();
            let payload = end.encode().unwrap();
            assert_eq!(WireSignatureEnd::decode(&payload).unwrap(), end);
            for length in 0..payload.len() {
                assert!(WireSignatureEnd::decode(&payload[..length]).is_err());
            }
        }
    }
}
