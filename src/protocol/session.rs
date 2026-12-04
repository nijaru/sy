use super::codec::{decode_control, encode_control};
use super::{CapabilitySet, ProtocolError, Result, WirePath, MAX_WIRE_PATH_BYTES};
use super::{OperandRequest, ResolvedOperand, SourceShape};
use bytes::Bytes;
use serde::{Deserialize, Serialize};

// Ready dominates the budget: two bounded paths (three-byte length prefixes),
// two u64 varints, six tags, and two bounded upload-window bytes. Open has four operand tags and seven policy/intent
// booleans, so its maximum is smaller even with both paths present.
pub(crate) const MAX_SIGNATURE_UPLOAD_CREDIT: u8 = 16;
pub(super) const MAX_SESSION_BYTES: usize = 2 * (MAX_WIRE_PATH_BYTES + 3) + 28;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Operation {
    Push,
    Pull,
    /// Read-only destination inspection, including an observed absent root.
    PreviewPush,
}

/// Mandatory preservation support, even when synchronization has no work.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PreservationRequest {
    pub xattrs: bool,
    pub acls: bool,
    pub hardlinks: bool,
    pub flags: bool,
    pub permissions: bool,
}

/// Requirements accepted by one session, not permissions for individual RPCs.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionIntent {
    pub preservation: PreservationRequest,
    pub follow_source_symlinks: bool,
}

/// Opens the remote endpoint in the initial client flight.
///
/// The operand path is encoded in the native encoding declared in
/// `ClientHello`. Its role and source shape determine the actual held root.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionOpen {
    pub operation: Operation,
    pub path: WirePath,
    pub operand: OperandRequest,
    pub intent: SessionIntent,
    pub assume_exclusive_destination: bool,
}

impl SessionOpen {
    fn validate(&self) -> Result<()> {
        if self.operation == Operation::Pull && self.assume_exclusive_destination {
            return Err(ProtocolError::InvalidMessage(
                "a remote source has no destination mount policy",
            ));
        }
        if matches!(
            (&self.operation, &self.operand),
            (Operation::Pull, OperandRequest::Source { .. })
                | (
                    Operation::Push | Operation::PreviewPush,
                    OperandRequest::Destination { .. }
                )
        ) {
            Ok(())
        } else {
            Err(ProtocolError::InvalidMessage(
                "operand role disagrees with operation",
            ))
        }
    }

    pub fn encode(&self) -> Result<Bytes> {
        self.validate()?;
        encode_control(self, MAX_SESSION_BYTES)
    }

    pub fn decode(payload: &[u8]) -> Result<Self> {
        let open: Self = decode_control(payload, MAX_SESSION_BYTES)?;
        open.validate()?;
        Ok(open)
    }
}

/// Reports the resolved physical query and its held or pending root authority.
/// Name rules are qualified separately for each containing destination parent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionReady {
    pub capabilities: CapabilitySet,
    /// Timestamp comparison resolution for this endpoint. Zero means unknown.
    pub modtime_precision_ns: u64,
    pub resolved: ResolvedOperand,
    pub source_shape: Option<SourceShape>,
    pub pending: bool,
    /// The source basename selects a directory operation outside the entry tree.
    pub copied_root: bool,
    /// Number of full signature batches reserved across all PULL streams.
    pub signature_upload_credit: u8,
    /// Independent limit on concurrent PULL basis builders.
    pub signature_builder_window: u8,
}

impl SessionReady {
    pub const fn new(capabilities: CapabilitySet, modtime_precision_ns: u64) -> Self {
        Self {
            capabilities,
            modtime_precision_ns,
            resolved: ResolvedOperand::Tree,
            source_shape: None,
            pending: false,
            copied_root: false,
            signature_upload_credit: 0,
            signature_builder_window: 0,
        }
    }

    pub(crate) fn validate_for(&self, open: &SessionOpen) -> Result<()> {
        let valid = match (&open.operand, &self.source_shape, &self.resolved) {
            (
                OperandRequest::Source { contents },
                Some(SourceShape::Directory { basename }),
                ResolvedOperand::Tree,
            ) => !self.pending && (!contents || basename.is_none()),
            (
                OperandRequest::Source { .. },
                Some(SourceShape::Leaf { name }),
                ResolvedOperand::Entry { name: selected },
            ) => !self.pending && name == selected,
            (
                OperandRequest::Destination {
                    source: SourceShape::Directory { .. },
                },
                None,
                ResolvedOperand::Tree,
            )
            | (
                OperandRequest::Destination {
                    source: SourceShape::Leaf { .. },
                },
                None,
                ResolvedOperand::Entry { .. },
            ) => true,
            _ => false,
        };
        let shape = match &open.operand {
            OperandRequest::Source { .. } => self.source_shape.as_ref(),
            OperandRequest::Destination { source } => Some(source),
        };
        let copied = matches!(shape, Some(SourceShape::Directory { basename: Some(_) }));
        let upload = open.operation == Operation::Pull
            && self
                .capabilities
                .contains(CapabilitySet::DELTA_PULL | CapabilitySet::BLAKE3);
        if upload != (self.signature_upload_credit != 0) {
            return Err(ProtocolError::InvalidMessage(
                "signature upload window disagrees with session role or capabilities",
            ));
        }
        if valid && self.copied_root == copied {
            Ok(())
        } else {
            Err(ProtocolError::InvalidMessage(
                "resolved operand disagrees with request",
            ))
        }
    }

    fn validate_credit(&self) -> Result<()> {
        if self.signature_upload_credit > MAX_SIGNATURE_UPLOAD_CREDIT
            || self.signature_builder_window > MAX_SIGNATURE_UPLOAD_CREDIT
            || (self.signature_upload_credit == 0) != (self.signature_builder_window == 0)
        {
            return Err(ProtocolError::InvalidMessage(
                "invalid PULL signature upload credit",
            ));
        }
        Ok(())
    }

    pub fn encode(&self) -> Result<Bytes> {
        self.validate_credit()?;
        encode_control(self, MAX_SESSION_BYTES)
    }

    pub fn decode(payload: &[u8]) -> Result<Self> {
        let ready: Self = decode_control(payload, MAX_SESSION_BYTES)?;
        ready.validate_credit()?;
        Ok(ready)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::MAX_WIRE_PATH_BYTES;

    #[test]
    fn session_open_round_trip_preserves_sender_native_root() {
        for operation in [Operation::Push, Operation::Pull, Operation::PreviewPush] {
            let open = SessionOpen {
                assume_exclusive_destination: false,
                operation,
                path: WirePath::new(Bytes::from_static(&[b'C', 0, b':', 0, b'\\', 0])).unwrap(),
                operand: match operation {
                    crate::protocol::Operation::Pull => {
                        crate::protocol::OperandRequest::Source { contents: true }
                    }
                    _ => crate::protocol::OperandRequest::Destination {
                        source: crate::protocol::SourceShape::Directory { basename: None },
                    },
                },
                intent: Default::default(),
            };
            let decoded = SessionOpen::decode(&open.encode().unwrap()).unwrap();
            assert_eq!(decoded, open);
        }
    }

    #[test]
    fn session_open_rejects_truncation_and_trailing_data() {
        let open = SessionOpen {
            assume_exclusive_destination: false,
            operation: Operation::Push,
            path: WirePath::new(Bytes::from_static(b"/srv/data")).unwrap(),
            operand: crate::protocol::OperandRequest::Destination {
                source: crate::protocol::SourceShape::Directory { basename: None },
            },
            intent: Default::default(),
        };
        let encoded = open.encode().unwrap();
        for len in 0..encoded.len() {
            assert!(SessionOpen::decode(&encoded[..len]).is_err());
        }
        let mut trailing = encoded.to_vec();
        trailing.push(0);
        assert!(SessionOpen::decode(&trailing).is_err());
    }

    #[test]
    fn ready_credit_requires_a_bounded_window_and_a_delta_source_role() {
        let open = SessionOpen {
            operation: Operation::Pull,
            path: WirePath::new(b"source".to_vec()).unwrap(),
            operand: OperandRequest::Source { contents: true },
            intent: SessionIntent::default(),
            assume_exclusive_destination: false,
        };
        let mut ready = SessionReady::new(CapabilitySet::DELTA_PULL | CapabilitySet::BLAKE3, 0);
        ready.source_shape = Some(SourceShape::Directory { basename: None });
        assert!(ready.validate_for(&open).is_err());
        ready.signature_upload_credit = 1;
        ready.signature_builder_window = 2;
        ready.validate_for(&open).unwrap();
        ready.capabilities.remove(CapabilitySet::DELTA_PULL);
        assert!(ready.validate_for(&open).is_err());
        for (credit, builders) in [(0, 2), (1, 0), (17, 2), (1, 17)] {
            ready.signature_upload_credit = credit;
            ready.signature_builder_window = builders;
            assert!(ready.encode().is_err());
            let unchecked = postcard::to_allocvec(&ready).unwrap();
            assert!(SessionReady::decode(&unchecked).is_err());
        }
    }

    #[test]
    fn session_ready_round_trip_retains_future_capability_bits() {
        let ready = SessionReady::new(CapabilitySet::from_bits_retain(1_u64 << 63), 1);
        let decoded = SessionReady::decode(&ready.encode().unwrap()).unwrap();
        assert_eq!(decoded, ready);
    }

    #[test]
    fn session_fields_reject_invalid_tags_lengths_roles_and_truncation() {
        let name = WirePath::new(b"name\xff".to_vec()).unwrap();
        let open = SessionOpen {
            assume_exclusive_destination: false,
            operation: Operation::Push,
            path: WirePath::new(b"/target".to_vec()).unwrap(),
            operand: OperandRequest::Destination {
                source: SourceShape::Leaf { name: name.clone() },
            },
            intent: Default::default(),
        };
        let encoded = open.encode().unwrap();
        assert_eq!(SessionOpen::decode(&encoded).unwrap(), open);
        for len in 0..encoded.len() {
            assert!(SessionOpen::decode(&encoded[..len]).is_err());
        }
        let root = b"/target".as_slice();
        let leaf = name.as_bytes();
        let oversized = vec![b'x'; MAX_WIRE_PATH_BYTES + 1];
        for invalid in [
            postcard::to_allocvec(&(3_u8, root, 1_u8, 1_u8, leaf)).unwrap(),
            postcard::to_allocvec(&(0_u8, root, 2_u8)).unwrap(),
            postcard::to_allocvec(&(0_u8, root, 1_u8, 2_u8)).unwrap(),
            postcard::to_allocvec(&(1_u8, root, 0_u8, 2_u8)).unwrap(),
            postcard::to_allocvec(&(1_u8, root, 1_u8, 1_u8, leaf)).unwrap(),
            postcard::to_allocvec(&(0_u8, root, 0_u8, true)).unwrap(),
            postcard::to_allocvec(&(2_u8, root, 0_u8, false)).unwrap(),
            postcard::to_allocvec(&(0_u8, oversized.as_slice(), 1_u8, 0_u8, 0_u8)).unwrap(),
            postcard::to_allocvec(&(0_u8, root, 1_u8, 1_u8, oversized.as_slice())).unwrap(),
            postcard::to_allocvec(&(0_u8, root, 1_u8, 0_u8, 1_u8, oversized.as_slice())).unwrap(),
        ] {
            let mut invalid = invalid;
            invalid.extend_from_slice(&[0; 7]);
            assert!(SessionOpen::decode(&invalid).is_err());
        }
        let mut huge_root = vec![0];
        huge_root.extend(postcard::to_allocvec(&u64::MAX).unwrap());
        assert!(SessionOpen::decode(&huge_root).is_err());
        let mut invalid = open.clone();
        invalid.operation = Operation::Pull;
        assert!(invalid.encode().is_err());
        let mut ready = SessionReady::new(CapabilitySet::BLAKE3, 0);
        ready.resolved = ResolvedOperand::Entry { name: name.clone() };
        ready.source_shape = Some(SourceShape::Leaf { name });
        let encoded = ready.encode().unwrap();
        assert_eq!(SessionReady::decode(&encoded).unwrap(), ready);
        for len in 0..encoded.len() {
            assert!(SessionReady::decode(&encoded[..len]).is_err());
        }
        let mut trailing = encoded.to_vec();
        trailing.push(0);
        assert!(SessionReady::decode(&trailing).is_err());
        for invalid in [
            postcard::to_allocvec(&(0_u64, 0_u64, 2_u8)).unwrap(),
            postcard::to_allocvec(&(0_u64, 0_u64, 0_u8, 2_u8, false)).unwrap(),
            postcard::to_allocvec(&(0_u64, 0_u64, 0_u8, 1_u8, 2_u8, false)).unwrap(),
            postcard::to_allocvec(&(0_u64, 0_u64, 0_u8, 1_u8, 0_u8, 2_u8, false)).unwrap(),
            postcard::to_allocvec(&(0_u64, 0_u64, 0_u8, 0_u8, 2_u8)).unwrap(),
            postcard::to_allocvec(&(0_u64, 0_u64, 1_u8, oversized.as_slice(), 0_u8, false))
                .unwrap(),
            postcard::to_allocvec(&(0_u64, 0_u64, 0_u8, 1_u8, 1_u8, oversized.as_slice(), false))
                .unwrap(),
            postcard::to_allocvec(&(
                0_u64,
                0_u64,
                0_u8,
                1_u8,
                0_u8,
                1_u8,
                oversized.as_slice(),
                false,
            ))
            .unwrap(),
        ] {
            assert!(SessionReady::decode(&invalid).is_err());
        }
        let mut huge_name = vec![0, 0, 1];
        huge_name.extend(postcard::to_allocvec(&u64::MAX).unwrap());
        assert!(SessionReady::decode(&huge_name).is_err());
    }

    #[test]
    fn session_intent_preserves_each_requirement_and_rejects_invalid_booleans() {
        for bits in 0_u8..128 {
            let intent = SessionIntent {
                preservation: PreservationRequest {
                    permissions: bits & 32 != 0,
                    xattrs: bits & 1 != 0,
                    acls: bits & 2 != 0,
                    hardlinks: bits & 4 != 0,
                    flags: bits & 8 != 0,
                },
                follow_source_symlinks: bits & 16 != 0,
            };
            let open = SessionOpen {
                assume_exclusive_destination: bits & 64 != 0,
                operation: Operation::Push,
                path: WirePath::new(b"/source".to_vec()).unwrap(),
                operand: OperandRequest::Destination {
                    source: SourceShape::Directory { basename: None },
                },
                intent,
            };
            let payload = postcard::to_allocvec(&(
                0_u8,
                b"/source".as_slice(),
                1_u8,
                0_u8,
                0_u8,
                bits & 1 != 0,
                bits & 2 != 0,
                bits & 4 != 0,
                bits & 8 != 0,
                bits & 32 != 0,
                bits & 16 != 0,
                bits & 64 != 0,
            ))
            .unwrap();
            assert_eq!(open.encode().unwrap().as_ref(), payload);
            assert_eq!(SessionOpen::decode(&payload).unwrap(), open);
            for field in payload.len() - 7..payload.len() {
                let mut invalid = payload.clone();
                invalid[field] = 2;
                assert!(SessionOpen::decode(&invalid).is_err());
            }
        }
    }

    #[test]
    fn session_controls_use_typed_postcard_fields() {
        let name = b"name\xff".as_slice();
        let open = SessionOpen {
            assume_exclusive_destination: false,
            operation: Operation::Push,
            path: WirePath::new(b"/target".to_vec()).unwrap(),
            operand: OperandRequest::Destination {
                source: SourceShape::Leaf {
                    name: WirePath::new(name.to_vec()).unwrap(),
                },
            },
            intent: Default::default(),
        };
        let payload = postcard::to_allocvec(&(
            0_u8,
            b"/target".as_slice(),
            1_u8,
            1_u8,
            name,
            false,
            false,
            false,
            false,
            false,
            false,
            false,
        ))
        .unwrap();
        assert_eq!(open.encode().unwrap().as_ref(), payload);
        assert_eq!(SessionOpen::decode(&payload).unwrap(), open);
        let mut ready = SessionReady::new(CapabilitySet::from_bits_retain(1_u64 << 63), u64::MAX);
        ready.resolved = ResolvedOperand::Entry {
            name: WirePath::new(name.to_vec()).unwrap(),
        };
        ready.source_shape = Some(SourceShape::Leaf {
            name: WirePath::new(name.to_vec()).unwrap(),
        });
        let payload = postcard::to_allocvec(&(
            ready.capabilities.bits(),
            u64::MAX,
            1_u8,
            name,
            1_u8,
            1_u8,
            name,
            false,
            false,
            0_u8,
            0_u8,
        ))
        .unwrap();
        assert_eq!(ready.encode().unwrap().as_ref(), payload);
        assert_eq!(SessionReady::decode(&payload).unwrap(), ready);
    }

    #[test]
    fn session_payload_bound_precedes_field_decoding() {
        let maximum = 2 * MAX_WIRE_PATH_BYTES + 34;
        let payload = vec![0; maximum + 1];
        assert!(
            matches!(SessionOpen::decode(&payload), Err(ProtocolError::PayloadTooLarge { len, max }) if len == payload.len() && max == maximum)
        );
        assert!(
            matches!(SessionReady::decode(&payload), Err(ProtocolError::PayloadTooLarge { len, max }) if len == payload.len() && max == maximum)
        );
    }

    #[test]
    fn maximum_session_fields_fit_the_derived_budget() {
        let name = WirePath::new(vec![0xff; MAX_WIRE_PATH_BYTES]).unwrap();
        let open = SessionOpen {
            assume_exclusive_destination: false,
            operation: Operation::PreviewPush,
            path: name.clone(),
            operand: OperandRequest::Destination {
                source: SourceShape::Directory {
                    basename: Some(name.clone()),
                },
            },
            intent: Default::default(),
        };
        let payload = open.encode().unwrap();
        assert_eq!(payload.len(), 2 * MAX_WIRE_PATH_BYTES + 17);
        assert_eq!(SessionOpen::decode(&payload).unwrap(), open);
        // Exercise the encoding budget independently of the request-specific
        // shape checks performed before accepting a Ready in a real session.
        let mut ready = SessionReady::new(CapabilitySet::from_bits_retain(u64::MAX), u64::MAX);
        ready.resolved = ResolvedOperand::Entry { name: name.clone() };
        ready.source_shape = Some(SourceShape::Directory {
            basename: Some(name),
        });
        ready.pending = true;
        ready.copied_root = true;
        let payload = ready.encode().unwrap();
        assert_eq!(payload.len(), 2 * MAX_WIRE_PATH_BYTES + 34);
        assert_eq!(SessionReady::decode(&payload).unwrap(), ready);
    }
}
