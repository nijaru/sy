//! Bounded receipts for ordered chains and pages of new directories.
use super::codec::{decode_control, encode_control};
use super::{ProtocolError, Result};
use crate::engine::domain::Timestamp;
use bytes::Bytes;
use serde::{Deserialize, Serialize};

pub(crate) const MAX_DIRECTORY_CHAIN: usize = 16;
pub(crate) const MAX_CHAIN_PATH_BYTES: usize = 4096;
const MAX_CHAIN_STOP_BYTES: usize = 1024;
const MAX_CHAIN_RECEIPT_BYTES: usize = 32 * MAX_DIRECTORY_CHAIN + MAX_CHAIN_STOP_BYTES + 8;

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum ChainStop {
    Cancelled,
    Unconfirmed(String),
}

impl ChainStop {
    pub(crate) fn unconfirmed(detail: &str) -> Self {
        Self::Unconfirmed(
            detail
                .chars()
                .map(|ch| if ch.is_control() { ' ' } else { ch })
                .scan(0, |len, ch| {
                    *len += ch.len_utf8();
                    (*len <= MAX_CHAIN_STOP_BYTES).then_some(ch)
                })
                .collect(),
        )
    }
}

#[derive(Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct DirectoryChainReceipt {
    identities: [[u8; 32]; MAX_DIRECTORY_CHAIN],
    completed: u8,
    pub(crate) stop: Option<ChainStop>,
}

impl DirectoryChainReceipt {
    pub(crate) fn confirm(&mut self, identity: [u8; 32]) {
        self.identities[usize::from(self.completed)] = identity;
        self.completed += 1;
    }

    pub(crate) fn confirmed(&self) -> &[[u8; 32]] {
        &self.identities[..usize::from(self.completed)]
    }

    pub(crate) fn encode(&self) -> Result<Bytes> {
        encode_control(self, MAX_CHAIN_RECEIPT_BYTES)
    }

    pub(crate) fn decode(payload: &[u8], expected: usize) -> Result<Self> {
        let receipt: Self = decode_control(payload, MAX_CHAIN_RECEIPT_BYTES)?;
        let done = usize::from(receipt.completed);
        if !(2..=MAX_DIRECTORY_CHAIN).contains(&expected)
            || done > expected
            || (done == expected) != receipt.stop.is_none()
            || receipt.identities[done..].iter().any(|id| *id != [0; 32])
            || matches!(&receipt.stop, Some(ChainStop::Unconfirmed(detail))
                if detail.len() > MAX_CHAIN_STOP_BYTES || detail.chars().any(char::is_control))
        {
            return Err(ProtocolError::InvalidMessage(
                "invalid directory chain receipt",
            ));
        }
        Ok(receipt)
    }
}

#[derive(Debug, Copy, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct FinalizeChainMember {
    pub identity: [u8; 32],
    pub modified: Timestamp,
}

pub(super) fn decode_members<'de, D: serde::Deserializer<'de>, T: Deserialize<'de>>(
    deserializer: D,
) -> std::result::Result<Vec<T>, D::Error> {
    struct Members<T>(std::marker::PhantomData<T>);
    impl<'de, T: Deserialize<'de>> serde::de::Visitor<'de> for Members<T> {
        type Value = Vec<T>;
        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            write!(f, "up to {MAX_DIRECTORY_CHAIN} directory records")
        }
        fn visit_seq<A: serde::de::SeqAccess<'de>>(
            self,
            mut seq: A,
        ) -> std::result::Result<Self::Value, A::Error> {
            let bad_count = || serde::de::Error::custom("invalid directory record count");
            if seq
                .size_hint()
                .is_some_and(|n| !(1..=MAX_DIRECTORY_CHAIN).contains(&n))
            {
                return Err(bad_count());
            }
            let mut items = Vec::new();
            while let Some(item) = seq.next_element()? {
                if items.len() == MAX_DIRECTORY_CHAIN {
                    return Err(bad_count());
                }
                items.push(item);
            }
            if items.is_empty() {
                return Err(bad_count());
            }
            Ok(items)
        }
    }
    deserializer.deserialize_seq(Members(std::marker::PhantomData))
}

#[derive(Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct FinalizeChainReceipt {
    pub completed: u8,
    pub stop: Option<ChainStop>,
}

impl FinalizeChainReceipt {
    const MAX_BYTES: usize = MAX_CHAIN_STOP_BYTES + 8;

    pub(crate) fn encode(&self) -> Result<Bytes> {
        encode_control(self, Self::MAX_BYTES)
    }

    pub(crate) fn decode(payload: &[u8], expected: usize) -> Result<Self> {
        let value: Self = decode_control(payload, Self::MAX_BYTES)?;
        let done = usize::from(value.completed);
        if !(2..=MAX_DIRECTORY_CHAIN).contains(&expected)
            || done > expected
            || (done == expected) != value.stop.is_none()
            || matches!(&value.stop, Some(ChainStop::Unconfirmed(detail))
                if detail.len() > MAX_CHAIN_STOP_BYTES || detail.chars().any(char::is_control))
        {
            return Err(ProtocolError::InvalidMessage(
                "invalid finalizer chain receipt",
            ));
        }
        Ok(value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chain_receipt_distinguishes_known_prefix_and_exact_completion() {
        let mut receipt = DirectoryChainReceipt::default();
        receipt.confirm([7; 32]);
        assert!(DirectoryChainReceipt::decode(&receipt.encode().unwrap(), 2).is_err());
        receipt.stop = Some(ChainStop::Cancelled);
        let payload = receipt.encode().unwrap();
        assert_eq!(
            DirectoryChainReceipt::decode(&payload, 2)
                .unwrap()
                .confirmed(),
            &[[7; 32]]
        );
        receipt.confirm([8; 32]);
        assert!(DirectoryChainReceipt::decode(&receipt.encode().unwrap(), 2).is_err());
        receipt.stop = None;
        assert_eq!(
            DirectoryChainReceipt::decode(&receipt.encode().unwrap(), 2).unwrap(),
            receipt
        );
    }
}
