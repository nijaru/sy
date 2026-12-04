use super::codec::{decode_control, encode_control};
use super::Result;
use bytes::Bytes;
use serde::{Deserialize, Serialize};

pub(super) const MAX_FLAGS_CONTROL_BYTES: usize = 5;

/// Opaque native BSD flags returned by an observed source read.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WireBsdFlagsResult {
    flags: u32,
}
impl WireBsdFlagsResult {
    pub const fn new(flags: u32) -> Self {
        Self { flags }
    }
    pub const fn flags(&self) -> u32 {
        self.flags
    }
    pub fn encode(&self) -> Result<Bytes> {
        encode_control(self, MAX_FLAGS_CONTROL_BYTES)
    }
    pub fn decode(payload: &[u8]) -> Result<Self> {
        decode_control(payload, MAX_FLAGS_CONTROL_BYTES)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;
    #[test]
    fn typed_flags_fixture_matches_independent_scalar() {
        let flags = u32::MAX;
        let fixture = postcard::to_allocvec(&flags).unwrap();
        let result = WireBsdFlagsResult::decode(&fixture).unwrap();
        assert_eq!(result.flags(), flags);
        assert_eq!(result.encode().unwrap().as_ref(), fixture);
    }

    #[test]
    fn flags_control_budget_and_overflow_are_strict() {
        let encoded = WireBsdFlagsResult::new(u32::MAX).encode().unwrap();
        assert_eq!(encoded.len(), MAX_FLAGS_CONTROL_BYTES);
        for flags in [0, 1, 127, 128, u32::MAX] {
            let fixture = postcard::to_allocvec(&flags).unwrap();
            assert_eq!(WireBsdFlagsResult::decode(&fixture).unwrap().flags(), flags);
        }
        let overflowing = postcard::to_allocvec(&(u64::from(u32::MAX) + 1)).unwrap();
        assert_eq!(overflowing.len(), MAX_FLAGS_CONTROL_BYTES);
        assert!(WireBsdFlagsResult::decode(&overflowing).is_err());
        assert!(matches!(
            WireBsdFlagsResult::decode(&[0xff; MAX_FLAGS_CONTROL_BYTES + 1]),
            Err(super::super::ProtocolError::PayloadTooLarge { .. })
        ));
    }

    proptest! {
        #[test]
        fn flags_results_round_trip_without_accepting_incomplete_or_trailing_values(flags in any::<u32>()) {
            let result = WireBsdFlagsResult::new(flags);
            let encoded = result.encode().unwrap();
            prop_assert_eq!(WireBsdFlagsResult::decode(&encoded).unwrap(), result);
            for len in 0..encoded.len() { prop_assert!(WireBsdFlagsResult::decode(&encoded[..len]).is_err()); }
            let mut extra = encoded.to_vec(); extra.push(0);
            prop_assert!(WireBsdFlagsResult::decode(&extra).is_err());
        }
    }
}
