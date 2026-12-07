//! Bounded receipts for an ordered chain of new directories.
use super::codec::{decode_control, encode_control};
use super::{ProtocolError, Result};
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
