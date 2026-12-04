use super::codec::{decode_control, encode_control};
use super::{ProtocolError, RelativeWirePath, Result, MAX_WIRE_PATH_BYTES};
use bytes::Bytes;
use serde::de::{Error as _, SeqAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize};

pub const TRANSFER_DIGEST_LEN: usize = 32;
pub const TRANSFER_BASIS_IDENTITY_LEN: usize = 32;
pub const MAX_TRANSFER_DATA_SIZE: usize = 256 * 1024;
pub const MAX_DELTA_COPY_SIZE: u32 = 1024 * 1024;

const MAX_FILE_ACK_BYTES: usize = 32;
// Path prefix, size, optional basis, mode, timestamp and BSD flags.
pub(super) const MAX_FILE_BEGIN_BYTES: usize = MAX_WIRE_PATH_BYTES + 3 + 10 + 43 + 6 + 16 + 6;
pub(super) const MAX_DELTA_COPY_BYTES: usize = 10 + 3;
pub(super) const MAX_FILE_END_BYTES: usize = 10 + TRANSFER_DIGEST_LEN;

/// Successful file publication ACK: identity of the original held staged inode
/// after publication, cleanup and required finalization. Fixed size and typed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct WireFileAck {
    identity: [u8; 32],
}

impl WireFileAck {
    pub const fn new(identity: [u8; 32]) -> Self {
        Self { identity }
    }

    pub const fn identity(self) -> [u8; 32] {
        self.identity
    }

    pub fn encode(self) -> Result<Bytes> {
        encode_control(&self, MAX_FILE_ACK_BYTES)
    }

    pub fn decode(payload: &[u8]) -> Result<Self> {
        decode_control(payload, MAX_FILE_ACK_BYTES)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct WireFileBasis {
    file_size: u64,
    identity: [u8; TRANSFER_BASIS_IDENTITY_LEN],
}

impl WireFileBasis {
    pub const fn new(file_size: u64, identity: [u8; TRANSFER_BASIS_IDENTITY_LEN]) -> Self {
        Self {
            file_size,
            identity,
        }
    }

    pub const fn file_size(self) -> u64 {
        self.file_size
    }

    pub const fn identity(self) -> [u8; TRANSFER_BASIS_IDENTITY_LEN] {
        self.identity
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct WireFileBegin {
    file_size: u64,
    basis: Option<WireFileBasis>,
    unix_mode: Option<u32>,
    modified: Option<(i64, u32)>,
    bsd_flags: Option<u32>,
    pub path: RelativeWirePath,
}

impl WireFileBegin {
    pub const fn whole(path: RelativeWirePath, file_size: u64) -> Self {
        Self {
            file_size,
            basis: None,
            unix_mode: None,
            modified: None,
            bsd_flags: None,
            path,
        }
    }

    pub const fn delta(path: RelativeWirePath, file_size: u64, basis: WireFileBasis) -> Self {
        Self {
            file_size,
            basis: Some(basis),
            unix_mode: None,
            modified: None,
            bsd_flags: None,
            path,
        }
    }

    pub fn with_metadata(
        mut self,
        unix_mode: Option<u32>,
        modified: Option<(i64, u32)>,
    ) -> Result<Self> {
        validate_modified(modified)?;
        self.unix_mode = unix_mode;
        self.modified = modified;
        Ok(self)
    }

    pub fn with_bsd_flags(mut self, flags: Option<u32>) -> Self {
        self.bsd_flags = flags;
        self
    }

    pub const fn bsd_flags(&self) -> Option<u32> {
        self.bsd_flags
    }

    pub const fn file_size(&self) -> u64 {
        self.file_size
    }

    pub const fn basis(&self) -> Option<WireFileBasis> {
        self.basis
    }

    pub const fn unix_mode(&self) -> Option<u32> {
        self.unix_mode
    }

    pub const fn modified(&self) -> Option<(i64, u32)> {
        self.modified
    }

    pub fn encode(&self) -> Result<Bytes> {
        encode_control(self, MAX_FILE_BEGIN_BYTES)
    }

    pub fn decode(payload: &[u8]) -> Result<Self> {
        decode_control(payload, MAX_FILE_BEGIN_BYTES)
    }
}

impl<'de> Deserialize<'de> for WireFileBegin {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        struct BeginVisitor;

        impl<'de> Visitor<'de> for BeginVisitor {
            type Value = WireFileBegin;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("a bounded file begin")
            }

            fn visit_seq<A: SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> std::result::Result<Self::Value, A::Error> {
                let file_size = seq
                    .next_element()?
                    .ok_or_else(|| A::Error::invalid_length(0, &self))?;
                let basis = seq
                    .next_element()?
                    .ok_or_else(|| A::Error::invalid_length(1, &self))?;
                let unix_mode = seq
                    .next_element()?
                    .ok_or_else(|| A::Error::invalid_length(2, &self))?;
                let modified = seq
                    .next_element()?
                    .ok_or_else(|| A::Error::invalid_length(3, &self))?;
                // Refuse invalid metadata before owning the bounded path.
                validate_modified(modified).map_err(A::Error::custom)?;
                let bsd_flags = seq
                    .next_element()?
                    .ok_or_else(|| A::Error::invalid_length(4, &self))?;
                let path = seq
                    .next_element()?
                    .ok_or_else(|| A::Error::invalid_length(5, &self))?;
                Ok(WireFileBegin {
                    file_size,
                    basis,
                    unix_mode,
                    modified,
                    bsd_flags,
                    path,
                })
            }
        }

        deserializer.deserialize_tuple(6, BeginVisitor)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WireData(Bytes);

impl WireData {
    pub fn new(data: impl Into<Bytes>) -> Result<Self> {
        let data = data.into();
        validate_data_len(data.len())?;
        Ok(Self(data))
    }

    pub fn decode(payload: &[u8]) -> Result<Self> {
        validate_data_len(payload.len())?;
        Ok(Self(Bytes::copy_from_slice(payload)))
    }

    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }

    pub fn into_bytes(self) -> Bytes {
        self.0
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct WireDeltaCopy {
    basis_offset: u64,
    len: u32,
}

impl WireDeltaCopy {
    pub fn new(basis_offset: u64, len: u32) -> Result<Self> {
        if len == 0 {
            return Err(ProtocolError::InvalidField {
                field: "delta_copy_len",
                reason: "copy length must be non-zero",
            });
        }
        if len > MAX_DELTA_COPY_SIZE {
            return Err(ProtocolError::InvalidField {
                field: "delta_copy_len",
                reason: "copy length exceeds the protocol maximum",
            });
        }
        basis_offset
            .checked_add(u64::from(len))
            .ok_or(ProtocolError::InvalidField {
                field: "delta_copy_range",
                reason: "copy range overflows u64",
            })?;
        Ok(Self { basis_offset, len })
    }

    pub const fn basis_offset(self) -> u64 {
        self.basis_offset
    }

    pub const fn copy_len(self) -> u32 {
        self.len
    }

    pub fn end(self) -> Result<u64> {
        self.basis_offset
            .checked_add(u64::from(self.len))
            .ok_or(ProtocolError::InvalidField {
                field: "delta_copy_range",
                reason: "copy range overflows u64",
            })
    }

    pub fn encode(self) -> Result<Bytes> {
        encode_control(&self, MAX_DELTA_COPY_BYTES)
    }

    pub fn decode(payload: &[u8]) -> Result<Self> {
        decode_control(payload, MAX_DELTA_COPY_BYTES)
    }
}

impl<'de> Deserialize<'de> for WireDeltaCopy {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        let (basis_offset, len) = <(u64, u32)>::deserialize(deserializer)?;
        Self::new(basis_offset, len).map_err(serde::de::Error::custom)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct WireFileEnd {
    file_size: u64,
    digest: [u8; TRANSFER_DIGEST_LEN],
}

impl WireFileEnd {
    pub const fn new(file_size: u64, digest: [u8; TRANSFER_DIGEST_LEN]) -> Self {
        Self { file_size, digest }
    }

    pub const fn file_size(self) -> u64 {
        self.file_size
    }

    pub const fn digest(self) -> [u8; TRANSFER_DIGEST_LEN] {
        self.digest
    }

    pub fn encode(self) -> Result<Bytes> {
        encode_control(&self, MAX_FILE_END_BYTES)
    }

    pub fn decode(payload: &[u8]) -> Result<Self> {
        decode_control(payload, MAX_FILE_END_BYTES)
    }
}

fn validate_modified(modified: Option<(i64, u32)>) -> Result<()> {
    if modified.is_some_and(|(_, nanoseconds)| nanoseconds >= 1_000_000_000) {
        return Err(ProtocolError::InvalidField {
            field: "modified_nanoseconds",
            reason: "nanoseconds must be below 1,000,000,000",
        });
    }
    Ok(())
}

fn validate_data_len(len: usize) -> Result<()> {
    if len == 0 {
        return Err(ProtocolError::InvalidField {
            field: "data",
            reason: "data payload must be non-empty",
        });
    }
    if len > MAX_TRANSFER_DATA_SIZE {
        return Err(ProtocolError::PayloadTooLarge {
            len,
            max: MAX_TRANSFER_DATA_SIZE,
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn path() -> RelativeWirePath {
        RelativeWirePath::from_components([b"f\xff".as_slice()]).unwrap()
    }

    fn reject_prefixes_and_tail<T: std::fmt::Debug>(
        payload: &[u8],
        decode: fn(&[u8]) -> Result<T>,
    ) {
        for len in 0..payload.len() {
            assert!(decode(&payload[..len]).is_err(), "accepted prefix {len}");
        }
        let mut trailing = payload.to_vec();
        trailing.push(0);
        assert!(decode(&trailing).is_err());
    }

    #[test]
    fn file_begin_uses_typed_postcard_fields() {
        let path = path();
        let begin = WireFileBegin::delta(path.clone(), 123, WireFileBasis::new(456, [7; 32]))
            .with_metadata(Some(0o100640), Some((-1, 999_999_999)))
            .unwrap()
            .with_bsd_flags(Some(0));
        let fixture = postcard::to_allocvec(&(
            123_u64,
            Some((456_u64, [7_u8; 32])),
            Some(0o100640_u32),
            Some((-1_i64, 999_999_999_u32)),
            Some(0_u32),
            path.as_encoded(),
        ))
        .unwrap();
        assert_eq!(WireFileBegin::decode(&fixture).unwrap(), begin);
        assert_eq!(begin.encode().unwrap().as_ref(), fixture);
        reject_prefixes_and_tail(&fixture, WireFileBegin::decode);
    }

    #[test]
    fn delta_copy_uses_typed_postcard_fields() {
        let copy = WireDeltaCopy::new(4096, 8192).unwrap();
        let fixture = postcard::to_allocvec(&(4096_u64, 8192_u32)).unwrap();
        assert_eq!(WireDeltaCopy::decode(&fixture).unwrap(), copy);
        assert_eq!(copy.encode().unwrap().as_ref(), fixture);
        assert_eq!(copy.basis_offset(), 4096);
        assert_eq!(copy.copy_len(), 8192);
        assert_eq!(copy.end().unwrap(), 12_288);
        reject_prefixes_and_tail(&fixture, WireDeltaCopy::decode);
    }

    #[test]
    fn file_end_uses_typed_postcard_fields() {
        let end = WireFileEnd::new(123, [0xa5; 32]);
        let fixture = postcard::to_allocvec(&(123_u64, [0xa5_u8; 32])).unwrap();
        assert_eq!(WireFileEnd::decode(&fixture).unwrap(), end);
        assert_eq!(end.encode().unwrap().as_ref(), fixture);
        assert_eq!(end.file_size(), 123);
        assert_eq!(end.digest(), [0xa5; 32]);
        reject_prefixes_and_tail(&fixture, WireFileEnd::decode);
    }

    #[test]
    fn publication_ack_uses_typed_postcard_fields() {
        let ack = WireFileAck::new([7; 32]);
        let fixture = postcard::to_allocvec(&([7_u8; 32],)).unwrap();
        assert_eq!(WireFileAck::decode(&fixture).unwrap(), ack);
        assert_eq!(ack.encode().unwrap().as_ref(), fixture);
        assert_eq!(ack.identity(), [7; 32]);
        reject_prefixes_and_tail(&fixture, WireFileAck::decode);
    }

    #[test]
    fn file_begin_preserves_optional_metadata_and_basis() {
        for basis in [None, Some(WireFileBasis::new(0, [0; 32]))] {
            for mode in [None, Some(0), Some(0o100640), Some(u32::MAX)] {
                for modified in [None, Some((0, 0)), Some((i64::MIN, 999_999_999))] {
                    for flags in [None, Some(0), Some(u32::MAX)] {
                        let begin = match basis {
                            None => WireFileBegin::whole(path(), 123),
                            Some(basis) => WireFileBegin::delta(path(), 123, basis),
                        }
                        .with_metadata(mode, modified)
                        .unwrap()
                        .with_bsd_flags(flags);
                        let encoded = begin.encode().unwrap();
                        let decoded = WireFileBegin::decode(&encoded).unwrap();
                        assert_eq!(decoded, begin);
                        assert_eq!(decoded.file_size(), 123);
                        assert_eq!(decoded.basis(), basis);
                        assert_eq!(decoded.unix_mode(), mode);
                        assert_eq!(decoded.modified(), modified);
                        assert_eq!(decoded.bsd_flags(), flags);
                        reject_prefixes_and_tail(&encoded, WireFileBegin::decode);
                        if let Some(basis) = basis {
                            assert_eq!(basis.file_size(), 0);
                            assert_eq!(basis.identity(), [0; 32]);
                        }
                    }
                }
            }
        }
        let begin = WireFileBegin::whole(path(), 0)
            .with_metadata(Some(1), Some((2, 3)))
            .unwrap()
            .with_bsd_flags(Some(4))
            .with_metadata(None, None)
            .unwrap()
            .with_bsd_flags(None);
        assert_eq!(begin, WireFileBegin::whole(path(), 0));
    }

    #[test]
    fn file_begin_rejects_invalid_metadata_before_owning_the_path() {
        for nanos in [1_000_000_000, u32::MAX] {
            assert!(WireFileBegin::whole(path(), 0)
                .with_metadata(None, Some((0, nanos)))
                .is_err());
            let prefix = postcard::to_allocvec(&(
                0_u64,
                None::<(u64, [u8; 32])>,
                None::<u32>,
                Some((0_i64, nanos)),
            ))
            .unwrap();
            // No flags or path bytes follow: semantic refusal must precede
            // deserializing either remaining field, not merely hit truncation.
            assert_eq!(
                postcard::from_bytes::<WireFileBegin>(&prefix).unwrap_err(),
                postcard::Error::SerdeDeCustom
            );
            let fixture = postcard::to_allocvec(&(
                0_u64,
                None::<(u64, [u8; 32])>,
                None::<u32>,
                Some((0_i64, nanos)),
                None::<u32>,
                path().as_encoded(),
            ))
            .unwrap();
            assert!(WireFileBegin::decode(&fixture).is_err());
            assert!(postcard::from_bytes::<WireFileBegin>(&fixture).is_err());
        }
        let encoded = WireFileBegin::whole(path(), 0).encode().unwrap();
        // Each absent optional field has its own discriminant, not a bitmask.
        for index in 1..=4 {
            for value in 2..=u8::MAX {
                let mut invalid = encoded.to_vec();
                invalid[index] = value;
                assert!(WireFileBegin::decode(&invalid).is_err());
                assert!(postcard::from_bytes::<WireFileBegin>(&invalid).is_err());
            }
        }
    }

    #[test]
    fn transfer_controls_enforce_field_and_aggregate_budgets() {
        let maximum_path = RelativeWirePath::from_components([
            vec![b'x'; 65_535],
            vec![b'y'; MAX_WIRE_PATH_BYTES - 65_535 - 6],
        ])
        .unwrap();
        assert_eq!(maximum_path.as_encoded().len(), MAX_WIRE_PATH_BYTES);
        let maximum = WireFileBegin::delta(
            maximum_path,
            u64::MAX,
            WireFileBasis::new(u64::MAX, [255; 32]),
        )
        .with_metadata(Some(u32::MAX), Some((i64::MIN, 999_999_999)))
        .unwrap()
        .with_bsd_flags(Some(u32::MAX));
        let encoded = maximum.encode().unwrap();
        assert_eq!(encoded.len(), MAX_FILE_BEGIN_BYTES);
        assert_eq!(WireFileBegin::decode(&encoded).unwrap(), maximum);

        for malformed in [
            vec![0, 0],
            vec![0, 1, 0, 0],
            vec![0, 1, 0, 1],
            vec![0, 1, 0, 1, b'x', 0],
            vec![0; MAX_WIRE_PATH_BYTES + 1],
        ] {
            let fixture = postcard::to_allocvec(&(
                0_u64,
                None::<(u64, [u8; 32])>,
                None::<u32>,
                None::<(i64, u32)>,
                None::<u32>,
                malformed.as_slice(),
            ))
            .unwrap();
            assert!(fixture.len() < MAX_FILE_BEGIN_BYTES);
            assert!(WireFileBegin::decode(&fixture).is_err());
        }
        let mut huge_claim = vec![0; 5];
        huge_claim.extend(postcard::to_allocvec(&u64::MAX).unwrap());
        assert!(WireFileBegin::decode(&huge_claim).is_err());
        assert!(matches!(
            WireFileBegin::decode(&vec![255; MAX_FILE_BEGIN_BYTES + 1]),
            Err(ProtocolError::PayloadTooLarge {
                max: MAX_FILE_BEGIN_BYTES,
                ..
            })
        ));

        let copy = WireDeltaCopy::new(
            u64::MAX - u64::from(MAX_DELTA_COPY_SIZE),
            MAX_DELTA_COPY_SIZE,
        )
        .unwrap();
        assert_eq!(copy.encode().unwrap().len(), MAX_DELTA_COPY_BYTES);
        assert_eq!(
            WireDeltaCopy::decode(&copy.encode().unwrap()).unwrap(),
            copy
        );
        assert_eq!(copy.end().unwrap(), u64::MAX);
        assert!(matches!(
            WireDeltaCopy::decode(&[255; MAX_DELTA_COPY_BYTES + 1]),
            Err(ProtocolError::PayloadTooLarge {
                max: MAX_DELTA_COPY_BYTES,
                ..
            })
        ));
        let end = WireFileEnd::new(u64::MAX, [255; 32]);
        assert_eq!(end.encode().unwrap().len(), MAX_FILE_END_BYTES);
        assert_eq!(WireFileEnd::decode(&end.encode().unwrap()).unwrap(), end);
        assert!(matches!(
            WireFileEnd::decode(&[255; MAX_FILE_END_BYTES + 1]),
            Err(ProtocolError::PayloadTooLarge {
                max: MAX_FILE_END_BYTES,
                ..
            })
        ));
        assert_eq!(
            WireFileAck::new([255; 32]).encode().unwrap().len(),
            MAX_FILE_ACK_BYTES
        );
        assert!(matches!(
            WireFileAck::decode(&[255; MAX_FILE_ACK_BYTES + 1]),
            Err(ProtocolError::PayloadTooLarge {
                max: MAX_FILE_ACK_BYTES,
                ..
            })
        ));
    }

    #[test]
    fn delta_copy_invariants_hold_through_direct_deserialization() {
        for (offset, len) in [
            (0, 0),
            (0, MAX_DELTA_COPY_SIZE + 1),
            (0, u32::MAX),
            (u64::MAX, 1),
            (u64::MAX - 1, 2),
        ] {
            let fixture = postcard::to_allocvec(&(offset, len)).unwrap();
            assert!(WireDeltaCopy::new(offset, len).is_err());
            assert!(WireDeltaCopy::decode(&fixture).is_err());
            assert!(postcard::from_bytes::<WireDeltaCopy>(&fixture).is_err());
        }
        for (offset, len) in [(0, 1), (0, MAX_DELTA_COPY_SIZE), (u64::MAX - 1, 1)] {
            let fixture = postcard::to_allocvec(&(offset, len)).unwrap();
            let expected = WireDeltaCopy::new(offset, len).unwrap();
            assert_eq!(WireDeltaCopy::decode(&fixture).unwrap(), expected);
            assert_eq!(
                postcard::from_bytes::<WireDeltaCopy>(&fixture).unwrap(),
                expected
            );
        }
    }

    #[test]
    fn data_chunks_remain_raw_bounded_and_nonempty() {
        for len in [0, 1, MAX_TRANSFER_DATA_SIZE, MAX_TRANSFER_DATA_SIZE + 1] {
            let bytes = vec![255; len];
            let decoded = WireData::decode(&bytes);
            let constructed = WireData::new(bytes.clone());
            if (1..=MAX_TRANSFER_DATA_SIZE).contains(&len) {
                let decoded = decoded.unwrap();
                assert_eq!(decoded.as_bytes(), bytes);
                assert_eq!(decoded.into_bytes(), constructed.unwrap().into_bytes());
            } else {
                assert!(decoded.is_err());
                assert!(constructed.is_err());
            }
        }
    }

    proptest! {
        #[test]
        fn arbitrary_transfer_payloads_never_panic(payload in prop::collection::vec(any::<u8>(), 0..4096)) {
            let _ = WireFileBegin::decode(&payload);
            let _ = WireData::decode(&payload);
            let _ = WireDeltaCopy::decode(&payload);
            let _ = WireFileEnd::decode(&payload);
            let _ = WireFileAck::decode(&payload);
        }

        #[test]
        fn transfer_scalar_boundaries_round_trip(
            size in any::<u64>(), basis_size in any::<u64>(), identity in any::<[u8; 32]>(),
            mode in prop::option::of(any::<u32>()), seconds in any::<i64>(),
            nanos in 0..1_000_000_000_u32, flags in prop::option::of(any::<u32>()),
            len in 1..=MAX_DELTA_COPY_SIZE, offset_seed in any::<u64>(),
        ) {
            let begin = WireFileBegin::delta(path(), size, WireFileBasis::new(basis_size, identity))
                .with_metadata(mode, Some((seconds, nanos))).unwrap().with_bsd_flags(flags);
            prop_assert_eq!(WireFileBegin::decode(&begin.encode().unwrap()).unwrap(), begin);
            let end = WireFileEnd::new(size, identity);
            prop_assert_eq!(WireFileEnd::decode(&end.encode().unwrap()).unwrap(), end);
            let ack = WireFileAck::new(identity);
            prop_assert_eq!(WireFileAck::decode(&ack.encode().unwrap()).unwrap(), ack);
            let offset = offset_seed.min(u64::MAX - u64::from(len));
            let copy = WireDeltaCopy::new(offset, len).unwrap();
            prop_assert_eq!(WireDeltaCopy::decode(&copy.encode().unwrap()).unwrap(), copy);
            prop_assert_eq!(copy.end().unwrap(), offset + u64::from(len));
        }
    }
}
