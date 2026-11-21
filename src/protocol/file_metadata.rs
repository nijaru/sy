use super::codec::{decode_control, encode_control};
use super::{ProtocolError, Result};
use crate::engine::domain::Timestamp;
use bytes::Bytes;
use serde::{Deserialize, Serialize};

// Size 10 + optional permission mode 3 + timestamp 15 + optional BSD flags 6.
pub(super) const MAX_FILE_METADATA_BYTES: usize = 34;

/// Actual metadata of the same captured input that produces a fetched file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct WireFileMetadata {
    size: u64,
    #[serde(deserialize_with = "deserialize_mode")]
    unix_mode: Option<u32>,
    modified: Timestamp,
    bsd_flags: Option<u32>,
}

fn validate_mode(mode: Option<u32>) -> Result<Option<u32>> {
    if mode.is_some_and(|mode| mode & !0o7777 != 0) {
        return Err(ProtocolError::InvalidField {
            field: "file_metadata_mode",
            reason: "mode contains non-permission bits",
        });
    }
    Ok(mode)
}

fn deserialize_mode<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<Option<u32>, D::Error> {
    validate_mode(Option::<u32>::deserialize(deserializer)?).map_err(serde::de::Error::custom)
}

impl WireFileMetadata {
    pub fn new(
        size: u64,
        unix_mode: Option<u32>,
        modified: Timestamp,
        bsd_flags: Option<u32>,
    ) -> Result<Self> {
        Ok(Self {
            size,
            unix_mode: validate_mode(unix_mode)?,
            modified,
            bsd_flags,
        })
    }

    pub const fn size(self) -> u64 {
        self.size
    }
    pub const fn unix_mode(self) -> Option<u32> {
        self.unix_mode
    }
    pub const fn modified(self) -> Timestamp {
        self.modified
    }
    pub const fn bsd_flags(self) -> Option<u32> {
        self.bsd_flags
    }

    pub fn encode(self) -> Result<Bytes> {
        encode_control(&self, MAX_FILE_METADATA_BYTES)
    }

    pub fn decode(payload: &[u8]) -> Result<Self> {
        decode_control(payload, MAX_FILE_METADATA_BYTES)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn independent_scalar_fixture_matches_captured_metadata() {
        let fixture = postcard::to_allocvec(&(
            u64::MAX,
            Some(0o7777_u32),
            i64::MIN,
            999_999_999_u32,
            Some(u32::MAX),
        ))
        .unwrap();
        let metadata = WireFileMetadata::new(
            u64::MAX,
            Some(0o7777),
            Timestamp::new(i64::MIN, 999_999_999).unwrap(),
            Some(u32::MAX),
        )
        .unwrap();
        assert_eq!(fixture.len(), 34);
        assert_eq!(WireFileMetadata::decode(&fixture).unwrap(), metadata);
        assert_eq!(metadata.encode().unwrap().as_ref(), fixture);
    }

    #[test]
    fn primitive_extremes_and_pre_epoch_fraction_round_trip() {
        for seconds in [i64::MIN, -1, 0, i64::MAX] {
            let metadata = WireFileMetadata::new(
                u64::MAX,
                Some(0o7777),
                Timestamp::new(seconds, 999_999_999).unwrap(),
                Some(u32::MAX),
            )
            .unwrap();
            assert_eq!(
                WireFileMetadata::decode(&metadata.encode().unwrap()).unwrap(),
                metadata
            );
        }
    }

    #[test]
    fn direct_serde_preserves_private_mode_and_timestamp_invariants() {
        let invalid_mode_prefix = postcard::to_allocvec(&(8_u64, Some(0o100644_u32))).unwrap();
        assert_eq!(
            postcard::from_bytes::<WireFileMetadata>(&invalid_mode_prefix).unwrap_err(),
            postcard::Error::SerdeDeCustom
        );
        assert!(WireFileMetadata::new(8, Some(0o100644), Timestamp::UNIX_EPOCH, None).is_err());
        for nanos in [1_000_000_000_u32, u32::MAX] {
            let invalid = postcard::to_allocvec(&(8_u64, None::<u32>, i64::MIN, nanos)).unwrap();
            assert_eq!(
                postcard::from_bytes::<WireFileMetadata>(&invalid).unwrap_err(),
                postcard::Error::SerdeDeCustom
            );
            let timestamp = postcard::to_allocvec(&(i64::MIN, nanos)).unwrap();
            assert_eq!(
                postcard::from_bytes::<Timestamp>(&timestamp).unwrap_err(),
                postcard::Error::SerdeDeCustom
            );
        }
        for mode in [None, Some(0), Some(0o7777)] {
            for flags in [None, Some(0), Some(u32::MAX)] {
                let value = WireFileMetadata::new(8, mode, Timestamp::UNIX_EPOCH, flags).unwrap();
                let bytes = value.encode().unwrap();
                assert_eq!(
                    postcard::from_bytes::<WireFileMetadata>(&bytes).unwrap(),
                    value
                );
                assert_eq!(postcard::to_allocvec(&value).unwrap(), bytes);
                assert_eq!(WireFileMetadata::decode(&bytes).unwrap().unix_mode(), mode);
                assert_eq!(WireFileMetadata::decode(&bytes).unwrap().bsd_flags(), flags);
            }
        }
    }

    #[test]
    fn fixed_budget_and_optional_tags_are_strict() {
        let largest = WireFileMetadata::new(
            u64::MAX,
            Some(0o7777),
            Timestamp::new(i64::MIN, 999_999_999).unwrap(),
            Some(u32::MAX),
        )
        .unwrap();
        assert_eq!(largest.encode().unwrap().len(), MAX_FILE_METADATA_BYTES);
        assert!(matches!(
            WireFileMetadata::decode(&[0xff; MAX_FILE_METADATA_BYTES + 1]),
            Err(ProtocolError::PayloadTooLarge { len: 35, max: 34 })
        ));
        for tag in 2..=u8::MAX {
            // Complete bodies remain after each bad presence tag.
            assert!(WireFileMetadata::decode(&[8, tag, 0, 0, 0, 0]).is_err());
            assert!(WireFileMetadata::decode(&[8, 0, 0, 0, tag, 0]).is_err());
        }
    }

    proptest::proptest! {
        #[test]
        fn native_scalar_values_match_independent_postcard(
            size in proptest::prelude::any::<u64>(),
            mode in proptest::option::of(0_u32..=0o7777),
            seconds in proptest::prelude::any::<i64>(),
            nanos in 0_u32..1_000_000_000,
            flags in proptest::option::of(proptest::prelude::any::<u32>()),
        ) {
            let modified = Timestamp::new(seconds, nanos).unwrap();
            let value = WireFileMetadata::new(size, mode, modified, flags).unwrap();
            let fixture = postcard::to_allocvec(&(size, mode, seconds, nanos, flags)).unwrap();
            let encoded = value.encode().unwrap();
            proptest::prop_assert_eq!(encoded.as_ref(), fixture.as_slice());
            proptest::prop_assert_eq!(WireFileMetadata::decode(&fixture).unwrap(), value);
            proptest::prop_assert_eq!(postcard::from_bytes::<WireFileMetadata>(&fixture).unwrap(), value);
            let time_bytes = postcard::to_allocvec(&(seconds, nanos)).unwrap();
            let encoded_time = postcard::to_allocvec(&modified).unwrap();
            proptest::prop_assert_eq!(encoded_time.as_slice(), time_bytes.as_slice());
            proptest::prop_assert_eq!(postcard::from_bytes::<Timestamp>(&time_bytes).unwrap(), modified);
        }
    }

    #[test]
    fn malformed_truncated_oversized_and_trailing_metadata_is_refused() {
        let valid = WireFileMetadata::new(8, None, Timestamp::UNIX_EPOCH, None)
            .unwrap()
            .encode()
            .unwrap();
        for length in 0..valid.len() {
            assert!(WireFileMetadata::decode(&valid[..length]).is_err());
        }
        let mut trailing = valid.to_vec();
        trailing.push(0);
        assert!(WireFileMetadata::decode(&trailing).is_err());
        assert!(WireFileMetadata::decode(&[0; MAX_FILE_METADATA_BYTES + 1]).is_err());
        for (mode, nanos) in [(Some(0o100644_u32), 0_u32), (None, 1_000_000_000)] {
            let invalid = (8_u64, mode, 0_i64, nanos, None::<u32>);
            assert!(WireFileMetadata::decode(&postcard::to_allocvec(&invalid).unwrap()).is_err());
        }
    }
}
