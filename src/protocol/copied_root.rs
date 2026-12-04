use super::codec::{decode_control, encode_control};
use super::{ProtocolError, Result};
use crate::engine::domain::Timestamp;
use crate::rooted_fs::operand::CopiedRootMetadata;
use crate::rooted_fs::DirectoryAccess;
use bytes::Bytes;
use serde::{Deserialize, Serialize};

// A tag, option tags, a bounded mode and a pair of timestamp varints.
pub(super) const MAX_COPIED_ROOT_BYTES: usize = 24;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum CopiedRootRequest {
    Inspect,
    Prepare {
        access: Option<DirectoryAccess>,
    },
    Finalize {
        mode: Option<u32>,
        modified: Option<(i64, u32)>,
    },
}

impl CopiedRootRequest {
    pub(crate) fn finalize(mode: Option<u32>, modified: Option<Timestamp>) -> Self {
        Self::Finalize {
            mode,
            modified: modified.map(|value| (value.seconds(), value.nanoseconds())),
        }
    }

    fn validate(self) -> Result<()> {
        match self {
            Self::Inspect => Ok(()),
            Self::Prepare { access } => {
                if access.is_some_and(|value| value.source_acl.is_some()) {
                    return Err(ProtocolError::InvalidMessage(
                        "unexpected copied root ACL proof",
                    ));
                }
                validate_mode(access.map(|access| access.source_mode))
            }
            Self::Finalize { mode, modified } => {
                validate_mode(mode)?;
                modified.map(decode_timestamp).transpose()?;
                Ok(())
            }
        }
    }

    pub(crate) fn encode(self) -> Result<Bytes> {
        self.validate()?;
        encode_control(&self, MAX_COPIED_ROOT_BYTES)
    }

    pub(crate) fn decode(payload: &[u8]) -> Result<Self> {
        let request: Self = decode_control(payload, MAX_COPIED_ROOT_BYTES)?;
        request.validate()?;
        Ok(request)
    }
}

pub(crate) fn encode_metadata(metadata: CopiedRootMetadata) -> Result<Bytes> {
    validate_mode(Some(metadata.mode))?;
    encode_control(
        &(
            metadata.mode,
            metadata.modified.seconds(),
            metadata.modified.nanoseconds(),
        ),
        MAX_COPIED_ROOT_BYTES,
    )
}

pub(crate) fn decode_metadata(payload: &[u8]) -> Result<CopiedRootMetadata> {
    let (mode, seconds, nanoseconds) = decode_control(payload, MAX_COPIED_ROOT_BYTES)?;
    validate_mode(Some(mode))?;
    Ok(CopiedRootMetadata {
        mode,
        modified: decode_timestamp((seconds, nanoseconds))?,
    })
}

fn validate_mode(mode: Option<u32>) -> Result<()> {
    if mode.is_some_and(|mode| mode > 0o7777) {
        return Err(ProtocolError::InvalidMessage("invalid copied root mode"));
    }
    Ok(())
}

pub(crate) fn decode_timestamp((seconds, nanoseconds): (i64, u32)) -> Result<Timestamp> {
    Timestamp::new(seconds, nanoseconds)
        .map_err(|_| ProtocolError::InvalidMessage("invalid copied root timestamp"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn copied_root_control_is_exact_and_bounded() {
        let request = CopiedRootRequest::Finalize {
            mode: Some(0o7777),
            modified: Some((i64::MAX, 999_999_999)),
        };
        let encoded = request.encode().unwrap();
        assert_eq!(CopiedRootRequest::decode(&encoded).unwrap(), request);
        let mut trailing = encoded.to_vec();
        trailing.push(0);
        assert!(CopiedRootRequest::decode(&trailing).is_err());
        for prefix in 0..encoded.len() {
            assert!(CopiedRootRequest::decode(&encoded[..prefix]).is_err());
        }
        let invalid = CopiedRootRequest::Prepare {
            access: Some(DirectoryAccess {
                source_mode: 0o10000,
                allow_narrow: true,
                source_acl: None,
            }),
        };
        let encoded = encode_control(&invalid, MAX_COPIED_ROOT_BYTES).unwrap();
        assert!(CopiedRootRequest::decode(&encoded).is_err());
        let invalid = CopiedRootRequest::Finalize {
            mode: None,
            modified: Some((0, 1_000_000_000)),
        };
        let encoded = encode_control(&invalid, MAX_COPIED_ROOT_BYTES).unwrap();
        assert!(CopiedRootRequest::decode(&encoded).is_err());
    }
}
