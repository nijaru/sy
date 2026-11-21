use super::codec::{decode_control, encode_control};
use super::{ProtocolError, Result};
use bytes::Bytes;
use serde::{
    de::{DeserializeSeed, SeqAccess, Visitor},
    ser::SerializeTuple,
    Deserialize, Deserializer, Serialize, Serializer,
};

/// Separate caps bound values, names, and per-entry allocation overhead.
pub const MAX_XATTR_TOTAL_BYTES: usize = 512 * 1024;
pub const MAX_XATTR_NAME_BYTES: usize = 255;
pub const MAX_XATTR_ENTRIES: usize = 4096;
// Conservative: count prefix, then name/value prefixes per bounded entry.
pub(super) const MAX_XATTR_CONTROL_BYTES: usize = MAX_XATTR_TOTAL_BYTES + 2 + MAX_XATTR_ENTRIES * 5;

/// Opaque native name and value; Unix names never pass through UTF-8.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WireXattr {
    name: Bytes,
    value: Bytes,
}
impl WireXattr {
    pub fn new(name: impl Into<Bytes>, value: impl Into<Bytes>) -> Result<Self> {
        let name = name.into();
        let value = value.into();
        validate_name(&name)?;
        Ok(Self { name, value })
    }
    pub fn name(&self) -> &[u8] {
        &self.name
    }
    pub fn value(&self) -> &[u8] {
        &self.value
    }
}

impl Serialize for WireXattr {
    fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        (self.name.as_ref(), self.value.as_ref()).serialize(serializer)
    }
}

/// Complete bounded xattr set, used for source reads and observed mutations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WireXattrResult {
    entries: Vec<WireXattr>,
}
impl WireXattrResult {
    pub fn new(entries: Vec<WireXattr>) -> Result<Self> {
        validate_entries(&entries)?;
        Ok(Self { entries })
    }
    pub fn entries(&self) -> &[WireXattr] {
        &self.entries
    }
    pub fn encode(&self) -> Result<Bytes> {
        encode_control(self, MAX_XATTR_CONTROL_BYTES)
    }
    pub fn decode(payload: &[u8]) -> Result<Self> {
        decode_control(payload, MAX_XATTR_CONTROL_BYTES)
    }
}

impl Serialize for WireXattrResult {
    fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        struct Entries<'a>(&'a [WireXattr]);
        impl Serialize for Entries<'_> {
            fn serialize<S: Serializer>(
                &self,
                serializer: S,
            ) -> std::result::Result<S::Ok, S::Error> {
                let mut tuple = serializer.serialize_tuple(self.0.len())?;
                for entry in self.0 {
                    tuple.serialize_element(entry)?;
                }
                tuple.end()
            }
        }
        (self.entries.len(), Entries(&self.entries)).serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for WireXattrResult {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        struct SetVisitor;
        impl<'de> Visitor<'de> for SetVisitor {
            type Value = WireXattrResult;
            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("a bounded native attribute count and entry tuple")
            }
            fn visit_seq<A: SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> std::result::Result<Self::Value, A::Error> {
                // Postcard can hide a sequence's size_hint when its body is
                // short. Read the typed count explicitly before allocating.
                let count = seq
                    .next_element()?
                    .ok_or_else(|| serde::de::Error::invalid_length(0, &self))?;
                validate_count(count).map_err(serde::de::Error::custom)?;
                seq.next_element_seed(EntriesSeed(count))?
                    .ok_or_else(|| serde::de::Error::invalid_length(1, &self))
            }
        }
        deserializer.deserialize_tuple(2, SetVisitor)
    }
}

struct EntriesSeed(usize);
impl<'de> DeserializeSeed<'de> for EntriesSeed {
    type Value = WireXattrResult;
    fn deserialize<D: Deserializer<'de>>(
        self,
        deserializer: D,
    ) -> std::result::Result<Self::Value, D::Error> {
        deserializer.deserialize_tuple(self.0, self)
    }
}
impl<'de> Visitor<'de> for EntriesSeed {
    type Value = WireXattrResult;
    fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("the declared number of native attribute byte pairs")
    }
    fn visit_seq<A: SeqAccess<'de>>(
        self,
        mut seq: A,
    ) -> std::result::Result<Self::Value, A::Error> {
        let mut entries = Vec::with_capacity(self.0.min(64));
        let mut total = 0;
        for index in 0..self.0 {
            // Borrow both fields so the enclosing set owns the cumulative
            // budget decision before either field is copied.
            let (name, value): (&[u8], &[u8]) = seq
                .next_element()?
                .ok_or_else(|| serde::de::Error::invalid_length(index, &self))?;
            validate_name(name).map_err(serde::de::Error::custom)?;
            total = add_entry_bytes(total, name.len(), value.len())
                .map_err(serde::de::Error::custom)?;
            entries.push(WireXattr {
                name: Bytes::copy_from_slice(name),
                value: Bytes::copy_from_slice(value),
            });
        }
        Ok(WireXattrResult { entries })
    }
}

fn validate_name(name: &[u8]) -> Result<()> {
    if name.is_empty() || name.contains(&0) {
        return Err(ProtocolError::InvalidField {
            field: "xattr_name",
            reason: "attribute name is empty or contains NUL",
        });
    }
    if name.len() > MAX_XATTR_NAME_BYTES {
        return Err(ProtocolError::XattrNameTooLong {
            len: name.len(),
            max: MAX_XATTR_NAME_BYTES,
        });
    }
    Ok(())
}

fn validate_count(count: usize) -> Result<()> {
    if count > MAX_XATTR_ENTRIES {
        return Err(ProtocolError::TooManyXattrs {
            count,
            max: MAX_XATTR_ENTRIES,
        });
    }
    Ok(())
}

fn add_entry_bytes(total: usize, name_len: usize, value_len: usize) -> Result<usize> {
    let total = total
        .checked_add(name_len)
        .and_then(|n| n.checked_add(value_len))
        .ok_or(ProtocolError::InvalidMessage(
            "xattr payload length overflow",
        ))?;
    if total > MAX_XATTR_TOTAL_BYTES {
        return Err(ProtocolError::XattrPayloadTooLarge {
            len: total,
            max: MAX_XATTR_TOTAL_BYTES,
        });
    }
    Ok(total)
}

fn validate_entries(entries: &[WireXattr]) -> Result<()> {
    validate_count(entries.len())?;
    let mut total = 0_usize;
    for entry in entries {
        total = add_entry_bytes(total, entry.name.len(), entry.value.len())?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn typed_xattr_fixture_matches_independent_binary_pairs() {
        let pairs: &[(&[u8], &[u8])] = &[(b"user.\xff", &[0, 255]), (b"user.empty", b"")];
        let fixture = postcard::to_allocvec(&pairs).unwrap();
        let result = WireXattrResult::decode(&fixture).unwrap();
        assert_eq!(result.entries()[0].name(), pairs[0].0);
        assert_eq!(result.entries()[0].value(), pairs[0].1);
        assert_eq!(result.entries()[1].name(), pairs[1].0);
        assert_eq!(result.entries()[1].value(), pairs[1].1);
        assert_eq!(result.encode().unwrap().as_ref(), fixture);
    }

    #[test]
    fn xattr_sets_preserve_empty_binary_and_non_utf8_fields() {
        let entries = vec![
            WireXattr::new(Bytes::from_static(b"user.empty"), Bytes::new()).unwrap(),
            WireXattr::new(
                Bytes::from_static(b"user.\xff"),
                Bytes::from_static(&[0, 1, 255]),
            )
            .unwrap(),
        ];
        for entries in [vec![], entries] {
            let result = WireXattrResult::new(entries).unwrap();
            let encoded = result.encode().unwrap();
            assert_eq!(WireXattrResult::decode(&encoded).unwrap(), result);
            for len in 0..encoded.len() {
                assert!(WireXattrResult::decode(&encoded[..len]).is_err());
            }
            let mut trailing = encoded.to_vec();
            trailing.push(0);
            assert!(WireXattrResult::decode(&trailing).is_err());
        }
    }
    #[test]
    fn names_and_aggregate_sets_fail_loudly_at_bounds() {
        assert!(WireXattr::new(Bytes::new(), Bytes::new()).is_err());
        assert!(WireXattr::new(Bytes::from_static(b"user\0bad"), Bytes::new()).is_err());
        assert!(matches!(
            WireXattr::new(vec![b'a'; MAX_XATTR_NAME_BYTES + 1], Bytes::new()),
            Err(ProtocolError::XattrNameTooLong { .. })
        ));
        assert!(matches!(
            WireXattrResult::new(vec![WireXattr::new(
                Bytes::from_static(b"user.big"),
                vec![0; MAX_XATTR_TOTAL_BYTES]
            )
            .unwrap()]),
            Err(ProtocolError::XattrPayloadTooLarge { .. })
        ));
    }
    #[test]
    fn count_names_and_cumulative_bytes_are_bounded_even_through_direct_serde() {
        // No entry body exists: the announced count must fail before requesting it.
        let count = postcard::to_allocvec(&(MAX_XATTR_ENTRIES + 1)).unwrap();
        assert_eq!(
            postcard::from_bytes::<WireXattrResult>(&count),
            Err(postcard::Error::SerdeDeCustom)
        );
        assert!(WireXattrResult::decode(&count).is_err());
        assert!(WireXattrResult::new(vec![
            WireXattr::new(b"a".as_slice(), Bytes::new()).unwrap();
            MAX_XATTR_ENTRIES + 1
        ])
        .is_err());

        let long_name = vec![b'a'; MAX_XATTR_NAME_BYTES + 1];
        let value = vec![0; MAX_XATTR_TOTAL_BYTES / 2];
        let too_big = vec![0; MAX_XATTR_TOTAL_BYTES];
        for pairs in [
            vec![(b"".as_slice(), b"".as_slice())],
            vec![(b"a\0b".as_slice(), b"".as_slice())],
            vec![(long_name.as_slice(), b"".as_slice())],
            vec![(b"a".as_slice(), too_big.as_slice())],
            vec![
                (b"a".as_slice(), value.as_slice()),
                (b"b".as_slice(), value.as_slice()),
            ],
        ] {
            let payload = postcard::to_allocvec(&pairs).unwrap();
            assert!(payload.len() <= MAX_XATTR_CONTROL_BYTES);
            assert!(WireXattrResult::decode(&payload).is_err());
            assert_eq!(
                postcard::from_bytes::<WireXattrResult>(&payload),
                Err(postcard::Error::SerdeDeCustom)
            );
        }

        for prefix in [(1_usize, usize::MAX), (1, 1)] {
            let payload = postcard::to_allocvec(&prefix).unwrap();
            assert!(WireXattrResult::decode(&payload).is_err());
        }
        let oversized = vec![0xff; MAX_XATTR_CONTROL_BYTES + 1];
        assert!(matches!(
            WireXattrResult::decode(&oversized),
            Err(ProtocolError::PayloadTooLarge { .. })
        ));
    }

    #[test]
    fn xattr_limits_and_duplicate_order_are_preserved() {
        let name = vec![b'a'; MAX_XATTR_NAME_BYTES];
        let value = vec![0xff; MAX_XATTR_TOTAL_BYTES - name.len()];
        let maximal_bytes =
            WireXattrResult::new(vec![WireXattr::new(name, value).unwrap()]).unwrap();
        let maximal_count = WireXattrResult::new(vec![
            WireXattr::new(b"a".as_slice(), Bytes::new())
                .unwrap();
            MAX_XATTR_ENTRIES
        ])
        .unwrap();
        let ordered_duplicates = WireXattrResult::new(vec![
            WireXattr::new(b"z".as_slice(), b"first".as_slice()).unwrap(),
            WireXattr::new(b"a".as_slice(), b"middle".as_slice()).unwrap(),
            WireXattr::new(b"z".as_slice(), b"last".as_slice()).unwrap(),
        ])
        .unwrap();
        for result in [maximal_bytes, maximal_count, ordered_duplicates] {
            let payload = result.encode().unwrap();
            assert!(payload.len() <= MAX_XATTR_CONTROL_BYTES);
            assert_eq!(WireXattrResult::decode(&payload).unwrap(), result);
            assert_eq!(
                postcard::from_bytes::<WireXattrResult>(&payload).unwrap(),
                result
            );
        }
    }
    proptest! {
        #[test]
        fn native_binary_sets_round_trip_without_reordering(
            pairs in prop::collection::vec(
                (prop::collection::vec(1_u8..=255, 1..=MAX_XATTR_NAME_BYTES),
                 prop::collection::vec(any::<u8>(), 0..1024)), 0..16)
        ) {
            let entries = pairs.iter().map(|(name, value)| WireXattr::new(name.clone(), value.clone()).unwrap()).collect();
            let result = WireXattrResult::new(entries).unwrap();
            let independent = postcard::to_allocvec(&pairs).unwrap();
            let encoded = result.encode().unwrap();
            prop_assert_eq!(encoded.as_ref(), independent.as_slice());
            prop_assert_eq!(WireXattrResult::decode(&independent).unwrap(), result);
        }

        #[test]
        fn arbitrary_xattr_payloads_never_panic(payload in prop::collection::vec(any::<u8>(), 0..8192)) {
            let _ = WireXattrResult::decode(&payload);
        }
    }
}
