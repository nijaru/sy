//! Bounded declarations and commands for one retained hardlink-group stream.
use super::codec::{decode_control, encode_control};
use super::{
    ProtocolError, RelativeWirePath, Result, WireEntryKind, WireFileBegin, MAX_WIRE_PATH_BYTES,
};
use bytes::Bytes;
use serde::de::{Error as _, SeqAccess, Visitor};
use serde::ser::SerializeTuple;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

pub(super) const MAX_GROUP_OPEN_BYTES: usize = MAX_WIRE_PATH_BYTES + 63;
pub(super) const MAX_GROUP_SEAL_BYTES: usize = 42;
pub(super) const MAX_GROUP_STEP_BYTES: usize = 43;
pub(super) const MAX_GROUP_RESULT_BYTES: usize = 75;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum WireGroupRole {
    Destination,
    /// Readless selected-name validation, completed before main capture.
    SourceCandidates,
}

/// SOURCE probes carry an original candidate basis; DEST metadata carries only
/// closed setter values and an address. Byte groups adopt a ready FILE instead.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct WireGroupOpen {
    pub role: WireGroupRole,
    pub xattrs: bool,
    pub acls: bool,
    pub source_flags: bool,
    pub file: WireFileBegin,
}
impl WireGroupOpen {
    fn validate(&self) -> Result<()> {
        validate_probe_fields(self.role, self.xattrs, self.acls, self.source_flags)?;
        match self.role {
            WireGroupRole::SourceCandidates
                if self.file.basis().is_none()
                    || self.file.unix_mode().is_some()
                    || self.file.modified().is_some()
                    || self.file.bsd_flags().is_some() =>
            {
                Err(invalid(
                    "source candidate probe cannot request data or metadata",
                ))
            }
            WireGroupRole::Destination
                if self.file.basis().is_some()
                    || self
                        .file
                        .unix_mode()
                        .is_some_and(|mode| mode & !0o7777 != 0)
                    || self.source_flags != self.file.bsd_flags().is_some() =>
            {
                Err(invalid("invalid closed destination metadata"))
            }
            _ => Ok(()),
        }
    }

    pub fn encode(&self) -> Result<Bytes> {
        self.validate()?;
        encode_control(self, MAX_GROUP_OPEN_BYTES)
    }

    pub fn decode(payload: &[u8]) -> Result<Self> {
        decode_control(payload, MAX_GROUP_OPEN_BYTES)
    }
}

fn validate_probe_fields(
    role: WireGroupRole,
    xattrs: bool,
    acls: bool,
    source_flags: bool,
) -> Result<()> {
    if role == WireGroupRole::SourceCandidates && (xattrs || acls || source_flags) {
        return Err(invalid(
            "source candidate probe cannot request data or metadata",
        ));
    }
    Ok(())
}

impl<'de> Deserialize<'de> for WireGroupOpen {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        struct OpenVisitor;
        impl<'de> Visitor<'de> for OpenVisitor {
            type Value = WireGroupOpen;
            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("a bounded group opener")
            }
            fn visit_seq<A: SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> std::result::Result<Self::Value, A::Error> {
                let role = seq
                    .next_element()?
                    .ok_or_else(|| A::Error::invalid_length(0, &self))?;
                let xattrs = seq
                    .next_element()?
                    .ok_or_else(|| A::Error::invalid_length(1, &self))?;
                let acls = seq
                    .next_element()?
                    .ok_or_else(|| A::Error::invalid_length(2, &self))?;
                let source_flags = seq
                    .next_element()?
                    .ok_or_else(|| A::Error::invalid_length(3, &self))?;
                // Reject SOURCE setter requests before owning the nested path.
                validate_probe_fields(role, xattrs, acls, source_flags)
                    .map_err(A::Error::custom)?;
                let file = seq
                    .next_element()?
                    .ok_or_else(|| A::Error::invalid_length(4, &self))?;
                let open = WireGroupOpen {
                    role,
                    xattrs,
                    acls,
                    source_flags,
                    file,
                };
                open.validate().map_err(A::Error::custom)?;
                Ok(open)
            }
        }
        deserializer.deserialize_tuple(5, OpenVisitor)
    }
}

/// One physical member per frame. An absent expectation is valid only for a
/// destination; source declarations always carry a regular-file observation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WireGroupMember {
    pub ordinal: u64,
    pub observation: Option<(WireEntryKind, [u8; 32])>,
    pub path: RelativeWirePath,
}

impl WireGroupMember {
    pub(crate) const MAX_ENCODED_BYTES: usize = MAX_WIRE_PATH_BYTES + 47;

    pub fn encode(&self) -> Result<Bytes> {
        encode_control(self, Self::MAX_ENCODED_BYTES)
    }

    pub fn decode(payload: &[u8]) -> Result<Self> {
        decode_control(payload, Self::MAX_ENCODED_BYTES)
    }
}

/// Exact ordered declaration transcript. This is a live-stream commitment,
/// separate from the controller's original sealed plan catalogue.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WireGroupSeal {
    pub count: u64,
    pub digest: [u8; 32],
}

impl WireGroupSeal {
    pub fn encode(self) -> Result<Bytes> {
        encode_control(&self, MAX_GROUP_SEAL_BYTES)
    }
    pub fn decode(payload: &[u8]) -> Result<Self> {
        decode_control(payload, MAX_GROUP_SEAL_BYTES)
    }
}

fn validate_count(count: u64) -> Result<()> {
    if count == 0 {
        return Err(invalid("empty group seal"));
    }
    Ok(())
}

impl Serialize for WireGroupSeal {
    fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        validate_count(self.count).map_err(serde::ser::Error::custom)?;
        let mut tuple = serializer.serialize_tuple(2)?;
        tuple.serialize_element(&self.count)?;
        tuple.serialize_element(&self.digest)?;
        tuple.end()
    }
}

impl<'de> Deserialize<'de> for WireGroupSeal {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        struct SealVisitor;
        impl<'de> Visitor<'de> for SealVisitor {
            type Value = WireGroupSeal;
            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("a nonempty group seal")
            }
            fn visit_seq<A: SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> std::result::Result<Self::Value, A::Error> {
                let count = seq
                    .next_element()?
                    .ok_or_else(|| A::Error::invalid_length(0, &self))?;
                validate_count(count).map_err(A::Error::custom)?;
                let digest = seq
                    .next_element()?
                    .ok_or_else(|| A::Error::invalid_length(1, &self))?;
                Ok(WireGroupSeal { count, digest })
            }
        }
        deserializer.deserialize_tuple(2, SealVisitor)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum WireGroupStep {
    Prepare,
    /// Readless comparison; a negative result releases this stream before backups.
    Compare,
    Publish(u64),
    Finish(WireGroupSeal),
    /// Quiescent control phases acknowledge cancellation. During population,
    /// cancellation is terminal: the session drains owned work without an
    /// Aborted receipt or any promise to roll back published members.
    Abort,
}

impl WireGroupStep {
    pub fn encode(self) -> Result<Bytes> {
        encode_control(&self, MAX_GROUP_STEP_BYTES)
    }
    pub fn decode(payload: &[u8]) -> Result<Self> {
        decode_control(payload, MAX_GROUP_STEP_BYTES)
    }
}

/// Replies distinguish observational member progress from final all-member
/// certification. An early publication identity must never be a removal proof.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum WireGroupResult {
    Declarations(WireGroupSeal),
    DestinationReady {
        publish: bool,
        size: u64,
        digest: Option<[u8; 32]>,
        literal_bytes: u64,
        reused_bytes: u64,
    },
    Published(u64),
    DestinationComplete {
        seal: WireGroupSeal,
        identity: [u8; 32],
    },
    Aborted,
}

impl WireGroupResult {
    pub fn encode(self) -> Result<Bytes> {
        encode_control(&self, MAX_GROUP_RESULT_BYTES)
    }
    pub fn decode(payload: &[u8]) -> Result<Self> {
        decode_control(payload, MAX_GROUP_RESULT_BYTES)
    }
}

fn invalid(reason: &'static str) -> ProtocolError {
    ProtocolError::InvalidField {
        field: "hardlink_group",
        reason,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn independent_typed_open_fixture() {
        let path = RelativeWirePath::from_components([b"f\xff".as_slice()]).unwrap();
        let payload = postcard::to_allocvec(&(
            1_u32,
            false,
            false,
            false,
            (
                9_u64,
                Some((9_u64, [7_u8; 32])),
                None::<u32>,
                None::<(i64, u32)>,
                None::<u32>,
                path.as_encoded(),
            ),
        ))
        .unwrap();
        let expected = WireGroupOpen {
            role: WireGroupRole::SourceCandidates,
            xattrs: false,
            acls: false,
            source_flags: false,
            file: WireFileBegin::delta(path, 9, crate::protocol::WireFileBasis::new(9, [7; 32])),
        };
        assert_eq!(WireGroupOpen::decode(&payload).unwrap(), expected);
        assert_eq!(expected.encode().unwrap().as_ref(), payload);
    }

    #[test]
    fn independent_typed_member_fixture() {
        let path = RelativeWirePath::from_components([b"f\xff".as_slice()]).unwrap();
        let payload =
            postcard::to_allocvec(&(12_u64, Some((0_u32, [7_u8; 32])), path.as_encoded())).unwrap();
        assert_eq!(
            WireGroupMember::decode(&payload).unwrap(),
            WireGroupMember {
                ordinal: 12,
                path,
                observation: Some((WireEntryKind::File, [7; 32])),
            }
        );
        assert_eq!(
            WireGroupMember::decode(&payload)
                .unwrap()
                .encode()
                .unwrap()
                .as_ref(),
            payload
        );
    }

    #[test]
    fn independent_typed_seal_fixture() {
        let payload = postcard::to_allocvec(&(2_u64, [4_u8; 32])).unwrap();
        assert_eq!(
            WireGroupSeal::decode(&payload).unwrap(),
            WireGroupSeal {
                count: 2,
                digest: [4; 32]
            }
        );
    }

    #[test]
    fn independent_typed_step_fixture() {
        let payload = postcard::to_allocvec(&1_u32).unwrap();
        assert_eq!(
            WireGroupStep::decode(&payload).unwrap(),
            WireGroupStep::Compare
        );
    }

    #[test]
    fn independent_typed_result_fixture() {
        let payload = postcard::to_allocvec(&(3_u32, (2_u64, [4_u8; 32]), [8_u8; 32])).unwrap();
        assert_eq!(
            WireGroupResult::decode(&payload).unwrap(),
            WireGroupResult::DestinationComplete {
                seal: WireGroupSeal {
                    count: 2,
                    digest: [4; 32]
                },
                identity: [8; 32],
            }
        );
    }

    fn path() -> RelativeWirePath {
        RelativeWirePath::from_components([b"f\xff".as_slice()]).unwrap()
    }

    fn probe() -> WireGroupOpen {
        WireGroupOpen {
            role: WireGroupRole::SourceCandidates,
            xattrs: false,
            acls: false,
            source_flags: false,
            file: WireFileBegin::delta(path(), 9, crate::protocol::WireFileBasis::new(8, [7; 32])),
        }
    }

    fn destination() -> WireGroupOpen {
        WireGroupOpen {
            role: WireGroupRole::Destination,
            xattrs: true,
            acls: true,
            source_flags: true,
            file: WireFileBegin::whole(path(), 9)
                .with_metadata(Some(0o640), Some((-1, 999_999_999)))
                .unwrap()
                .with_bsd_flags(Some(0)),
        }
    }

    fn invalid_open(open: WireGroupOpen) {
        assert!(open.encode().is_err());
        // Public fields may be changed after construction. Serialize them
        // independently of encode's outgoing validation to exercise admission.
        let payload = postcard::to_allocvec(&open).unwrap();
        assert!(WireGroupOpen::decode(&payload).is_err());
        assert!(postcard::from_bytes::<WireGroupOpen>(&payload).is_err());
    }

    #[test]
    fn metadata_open_preserves_presence_and_rejects_role_field_mismatches() {
        for xattrs in [false, true] {
            for acls in [false, true] {
                for flags in [None, Some(0), Some(u32::MAX)] {
                    let open = WireGroupOpen {
                        xattrs,
                        acls,
                        source_flags: flags.is_some(),
                        file: destination().file.with_bsd_flags(flags),
                        ..destination()
                    };
                    let encoded = open.encode().unwrap();
                    assert_eq!(WireGroupOpen::decode(&encoded).unwrap(), open);
                    assert_eq!(
                        postcard::from_bytes::<WireGroupOpen>(&encoded).unwrap(),
                        open
                    );
                    for end in 0..encoded.len() {
                        assert!(WireGroupOpen::decode(&encoded[..end]).is_err());
                    }
                    let mut trailing = encoded.to_vec();
                    trailing.push(0);
                    assert!(WireGroupOpen::decode(&trailing).is_err());
                }
            }
        }
        for file in [
            WireFileBegin::delta(path(), 9, crate::protocol::WireFileBasis::new(8, [7; 32]))
                .with_bsd_flags(Some(0)),
            WireFileBegin::whole(path(), 9)
                .with_metadata(Some(0o100640), None)
                .unwrap()
                .with_bsd_flags(Some(0)),
            WireFileBegin::whole(path(), 9),
        ] {
            invalid_open(WireGroupOpen {
                file,
                ..destination()
            });
        }
        invalid_open(WireGroupOpen {
            source_flags: false,
            ..destination()
        });
        for mode in [None, Some(0), Some(0o7777)] {
            let open = WireGroupOpen {
                file: WireFileBegin::whole(path(), 0)
                    .with_metadata(mode, None)
                    .unwrap(),
                source_flags: false,
                ..destination()
            };
            assert_eq!(
                WireGroupOpen::decode(&open.encode().unwrap()).unwrap(),
                open
            );
        }
    }

    #[test]
    fn candidate_probe_is_readless_and_has_no_setter_fields() {
        let open = probe();
        let encoded = open.encode().unwrap();
        assert_eq!(WireGroupOpen::decode(&encoded).unwrap(), open);
        for end in 0..encoded.len() {
            assert!(WireGroupOpen::decode(&encoded[..end]).is_err());
        }
        for (xattrs, acls, source_flags) in [
            (true, false, false),
            (false, true, false),
            (false, false, true),
        ] {
            invalid_open(WireGroupOpen {
                xattrs,
                acls,
                source_flags,
                ..open.clone()
            });
        }
        for file in [
            open.file.clone().with_metadata(Some(0), None).unwrap(),
            open.file.clone().with_metadata(None, Some((0, 0))).unwrap(),
            open.file.clone().with_bsd_flags(Some(0)),
            WireFileBegin::whole(path(), 9),
        ] {
            invalid_open(WireGroupOpen {
                file,
                ..open.clone()
            });
        }
        // Refuse SOURCE setter intent before reading the missing nested file.
        let prefix = postcard::to_allocvec(&(1_u32, true, false, false)).unwrap();
        assert_eq!(
            postcard::from_bytes::<WireGroupOpen>(&prefix).unwrap_err(),
            postcard::Error::SerdeDeCustom
        );
    }

    #[test]
    fn member_and_commands_require_complete_exact_payloads() {
        let path = RelativeWirePath::from_components([b"member".as_slice()]).unwrap();
        for observation in [
            None,
            Some((WireEntryKind::File, [7; 32])),
            Some((WireEntryKind::Directory, [8; 32])),
            Some((WireEntryKind::Symlink, [9; 32])),
        ] {
            let member = WireGroupMember {
                ordinal: 12,
                path: path.clone(),
                observation,
            };
            let encoded = member.encode().unwrap();
            assert_eq!(WireGroupMember::decode(&encoded).unwrap(), member);
            for end in 0..encoded.len() {
                assert!(WireGroupMember::decode(&encoded[..end]).is_err());
            }
            let mut trailing = encoded.to_vec();
            trailing.push(0);
            assert!(WireGroupMember::decode(&trailing).is_err());
        }
        for command in [
            WireGroupStep::Prepare,
            WireGroupStep::Compare,
            WireGroupStep::Publish(3),
            WireGroupStep::Finish(WireGroupSeal {
                count: 4,
                digest: [9; 32],
            }),
            WireGroupStep::Abort,
        ] {
            let encoded = command.encode().unwrap();
            assert_eq!(WireGroupStep::decode(&encoded).unwrap(), command);
            for end in 0..encoded.len() {
                assert!(WireGroupStep::decode(&encoded[..end]).is_err());
            }
            let mut trailing = encoded.to_vec();
            trailing.push(0);
            assert!(WireGroupStep::decode(&trailing).is_err());
        }
    }

    #[test]
    fn replies_distinguish_progress_from_final_certification() {
        let seal = WireGroupSeal {
            count: 2,
            digest: [4; 32],
        };
        for reply in [
            WireGroupResult::Declarations(seal),
            WireGroupResult::DestinationReady {
                publish: false,
                size: 9,
                digest: None,
                literal_bytes: 0,
                reused_bytes: 0,
            },
            WireGroupResult::DestinationReady {
                publish: true,
                size: 9,
                digest: Some([3; 32]),
                literal_bytes: 5,
                reused_bytes: 4,
            },
            WireGroupResult::Published(1),
            WireGroupResult::DestinationComplete {
                seal,
                identity: [8; 32],
            },
            WireGroupResult::Aborted,
        ] {
            let encoded = reply.encode().unwrap();
            assert_eq!(WireGroupResult::decode(&encoded).unwrap(), reply);
            for end in 0..encoded.len() {
                assert!(WireGroupResult::decode(&encoded[..end]).is_err());
            }
            let mut trailing = encoded.to_vec();
            trailing.push(0);
            assert!(WireGroupResult::decode(&trailing).is_err());
        }
    }

    fn maximum_path() -> RelativeWirePath {
        RelativeWirePath::from_components([
            vec![b'a'; 65_535],
            vec![b'b'; MAX_WIRE_PATH_BYTES - 65_535 - 6],
        ])
        .unwrap()
    }

    #[test]
    fn exact_maximum_valid_controls_fit_their_own_budgets() {
        let open = WireGroupOpen {
            file: WireFileBegin::delta(
                maximum_path(),
                u64::MAX,
                crate::protocol::WireFileBasis::new(u64::MAX, [255; 32]),
            ),
            ..probe()
        };
        let payload = open.encode().unwrap();
        assert_eq!(payload.len(), MAX_GROUP_OPEN_BYTES);
        assert_eq!(WireGroupOpen::decode(&payload).unwrap(), open);
        let member = WireGroupMember {
            ordinal: u64::MAX,
            path: maximum_path(),
            observation: Some((WireEntryKind::Symlink, [255; 32])),
        };
        let payload = member.encode().unwrap();
        assert_eq!(payload.len(), WireGroupMember::MAX_ENCODED_BYTES);
        assert_eq!(WireGroupMember::decode(&payload).unwrap(), member);
        let seal = WireGroupSeal {
            count: u64::MAX,
            digest: [255; 32],
        };
        let payload = seal.encode().unwrap();
        assert_eq!(payload.len(), MAX_GROUP_SEAL_BYTES);
        assert_eq!(WireGroupSeal::decode(&payload).unwrap(), seal);
        for end in 0..payload.len() {
            assert!(WireGroupSeal::decode(&payload[..end]).is_err());
        }
        let mut trailing = payload.to_vec();
        trailing.push(0);
        assert!(WireGroupSeal::decode(&trailing).is_err());
        let step = WireGroupStep::Finish(seal);
        let payload = step.encode().unwrap();
        assert_eq!(payload.len(), MAX_GROUP_STEP_BYTES);
        assert_eq!(WireGroupStep::decode(&payload).unwrap(), step);
        let result = WireGroupResult::DestinationComplete {
            seal,
            identity: [255; 32],
        };
        let payload = result.encode().unwrap();
        assert_eq!(payload.len(), MAX_GROUP_RESULT_BYTES);
        assert_eq!(WireGroupResult::decode(&payload).unwrap(), result);
        let dest = WireGroupOpen {
            file: WireFileBegin::whole(maximum_path(), u64::MAX)
                .with_metadata(Some(0o7777), Some((i64::MIN, 999_999_999)))
                .unwrap()
                .with_bsd_flags(Some(u32::MAX)),
            ..destination()
        };
        assert_eq!(
            WireGroupOpen::decode(&dest.encode().unwrap()).unwrap(),
            dest
        );
    }

    #[test]
    fn aggregate_admission_precedes_group_deserialization() {
        assert!(matches!(
            WireGroupOpen::decode(&vec![255; MAX_GROUP_OPEN_BYTES + 1]),
            Err(ProtocolError::PayloadTooLarge { .. })
        ));
        assert!(matches!(
            WireGroupMember::decode(&vec![255; WireGroupMember::MAX_ENCODED_BYTES + 1]),
            Err(ProtocolError::PayloadTooLarge { .. })
        ));
        assert!(matches!(
            WireGroupSeal::decode(&[255; MAX_GROUP_SEAL_BYTES + 1]),
            Err(ProtocolError::PayloadTooLarge { .. })
        ));
        assert!(matches!(
            WireGroupStep::decode(&[255; MAX_GROUP_STEP_BYTES + 1]),
            Err(ProtocolError::PayloadTooLarge { .. })
        ));
        assert!(matches!(
            WireGroupResult::decode(&[255; MAX_GROUP_RESULT_BYTES + 1]),
            Err(ProtocolError::PayloadTooLarge { .. })
        ));
    }

    #[test]
    fn seals_cannot_be_empty_even_nested_or_through_direct_serde() {
        let seal = WireGroupSeal {
            count: 0,
            digest: [0; 32],
        };
        assert!(seal.encode().is_err());
        assert!(postcard::to_allocvec(&seal).is_err());
        assert!(WireGroupStep::Finish(seal).encode().is_err());
        for reply in [
            WireGroupResult::Declarations(seal),
            WireGroupResult::DestinationComplete {
                seal,
                identity: [0; 32],
            },
        ] {
            assert!(reply.encode().is_err());
        }
        let payload = postcard::to_allocvec(&(0_u64, [0_u8; 32])).unwrap();
        assert!(WireGroupSeal::decode(&payload).is_err());
        assert!(postcard::from_bytes::<WireGroupSeal>(&payload).is_err());
        let payload = postcard::to_allocvec(&(3_u32, (0_u64, [0_u8; 32]))).unwrap();
        assert!(WireGroupStep::decode(&payload).is_err());
        assert!(postcard::from_bytes::<WireGroupStep>(&payload).is_err());
        for tag in [0_u32, 3] {
            let payload = postcard::to_allocvec(&(tag, (0_u64, [0_u8; 32]), [0_u8; 32])).unwrap();
            assert!(WireGroupResult::decode(&payload).is_err());
            assert!(postcard::from_bytes::<WireGroupResult>(&payload).is_err());
            let prefix = postcard::to_allocvec(&(tag, 0_u64)).unwrap();
            assert_eq!(
                postcard::from_bytes::<WireGroupResult>(&prefix).unwrap_err(),
                postcard::Error::SerdeDeCustom
            );
        }
        assert_eq!(
            postcard::from_bytes::<WireGroupSeal>(&[0]).unwrap_err(),
            postcard::Error::SerdeDeCustom
        );
        assert_eq!(
            postcard::from_bytes::<WireGroupStep>(&[3, 0]).unwrap_err(),
            postcard::Error::SerdeDeCustom
        );
        let seal = WireGroupSeal {
            count: 1,
            digest: [0; 32],
        };
        assert_eq!(
            WireGroupSeal::decode(&seal.encode().unwrap()).unwrap(),
            seal
        );
    }

    #[test]
    fn primitive_fixtures_cover_every_step_and_reply_variant() {
        let seal = WireGroupSeal {
            count: 4,
            digest: [9; 32],
        };
        for (step, payload) in [
            (
                WireGroupStep::Prepare,
                postcard::to_allocvec(&0_u32).unwrap(),
            ),
            (
                WireGroupStep::Compare,
                postcard::to_allocvec(&1_u32).unwrap(),
            ),
            (
                WireGroupStep::Publish(3),
                postcard::to_allocvec(&(2_u32, 3_u64)).unwrap(),
            ),
            (
                WireGroupStep::Finish(seal),
                postcard::to_allocvec(&(3_u32, (4_u64, [9_u8; 32]))).unwrap(),
            ),
            (WireGroupStep::Abort, postcard::to_allocvec(&4_u32).unwrap()),
        ] {
            assert_eq!(step.encode().unwrap().as_ref(), payload);
            assert_eq!(WireGroupStep::decode(&payload).unwrap(), step);
        }
        for (reply, payload) in [
            (
                WireGroupResult::Declarations(seal),
                postcard::to_allocvec(&(0_u32, (4_u64, [9_u8; 32]))).unwrap(),
            ),
            (
                WireGroupResult::DestinationReady {
                    publish: false,
                    size: 9,
                    digest: None,
                    literal_bytes: 0,
                    reused_bytes: 0,
                },
                postcard::to_allocvec(&(1_u32, false, 9_u64, None::<[u8; 32]>, 0_u64, 0_u64))
                    .unwrap(),
            ),
            (
                WireGroupResult::DestinationReady {
                    publish: true,
                    size: 9,
                    digest: Some([3; 32]),
                    literal_bytes: 5,
                    reused_bytes: 4,
                },
                postcard::to_allocvec(&(1_u32, true, 9_u64, Some([3_u8; 32]), 5_u64, 4_u64))
                    .unwrap(),
            ),
            (
                WireGroupResult::Published(1),
                postcard::to_allocvec(&(2_u32, 1_u64)).unwrap(),
            ),
            (
                WireGroupResult::DestinationComplete {
                    seal,
                    identity: [8; 32],
                },
                postcard::to_allocvec(&(3_u32, (4_u64, [9_u8; 32]), [8_u8; 32])).unwrap(),
            ),
            (
                WireGroupResult::Aborted,
                postcard::to_allocvec(&4_u32).unwrap(),
            ),
        ] {
            assert_eq!(reply.encode().unwrap().as_ref(), payload);
            assert_eq!(WireGroupResult::decode(&payload).unwrap(), reply);
        }
    }

    #[test]
    fn unknown_variants_and_invalid_boolean_option_tags_are_refused() {
        for tag in 2_u32..=255 {
            let payload = postcard::to_allocvec(&tag).unwrap();
            assert!(postcard::from_bytes::<WireGroupRole>(&payload).is_err());
            assert!(WireGroupOpen::decode(&payload).is_err());
            assert!(postcard::from_bytes::<WireGroupOpen>(&payload).is_err());
        }
        for tag in 5_u32..=255 {
            let payload = postcard::to_allocvec(&tag).unwrap();
            assert!(WireGroupStep::decode(&payload).is_err());
            assert!(postcard::from_bytes::<WireGroupStep>(&payload).is_err());
            assert!(WireGroupResult::decode(&payload).is_err());
            assert!(postcard::from_bytes::<WireGroupResult>(&payload).is_err());
        }
        for tag in 3_u32..=255 {
            let payload =
                postcard::to_allocvec(&(0_u64, Some((tag, [0_u8; 32])), path().as_encoded()))
                    .unwrap();
            assert!(WireGroupMember::decode(&payload).is_err());
            assert!(postcard::from_bytes::<WireGroupMember>(&payload).is_err());
        }
        for tag in 2_u8..=255 {
            for (xattrs, acls, flags) in [(tag, 1, 1), (1, tag, 1), (1, 1, tag)] {
                let payload =
                    postcard::to_allocvec(&(0_u32, xattrs, acls, flags, destination().file))
                        .unwrap();
                assert!(WireGroupOpen::decode(&payload).is_err());
                assert!(postcard::from_bytes::<WireGroupOpen>(&payload).is_err());
            }
            let payload =
                postcard::to_allocvec(&(1_u32, tag, 9_u64, None::<[u8; 32]>, 0_u64, 0_u64))
                    .unwrap();
            assert!(WireGroupResult::decode(&payload).is_err());
            assert!(postcard::from_bytes::<WireGroupResult>(&payload).is_err());
            let payload =
                postcard::to_allocvec(&(1_u32, true, 9_u64, tag, [0_u8; 32], 0_u64, 0_u64))
                    .unwrap();
            assert!(WireGroupResult::decode(&payload).is_err());
            assert!(postcard::from_bytes::<WireGroupResult>(&payload).is_err());
            let payload =
                postcard::to_allocvec(&(0_u64, tag, (0_u32, [0_u8; 32]), path().as_encoded()))
                    .unwrap();
            assert!(WireGroupMember::decode(&payload).is_err());
            assert!(postcard::from_bytes::<WireGroupMember>(&payload).is_err());
        }
    }

    #[test]
    fn nested_paths_and_timestamps_remain_bounded_and_validated() {
        let mut oversized_path = Vec::new();
        oversized_path.extend_from_slice(&2_u16.to_be_bytes());
        for component in [vec![255; 65_535], vec![0; MAX_WIRE_PATH_BYTES - 65_535 - 5]] {
            oversized_path
                .extend_from_slice(&u16::try_from(component.len()).unwrap().to_be_bytes());
            oversized_path.extend_from_slice(&component);
        }
        assert_eq!(oversized_path.len(), MAX_WIRE_PATH_BYTES + 1);
        for raw_path in [
            vec![0, 0],
            vec![0, 1, 0, 0],
            vec![0, 1, 0, 2, b'x'],
            oversized_path,
        ] {
            let payload =
                postcard::to_allocvec(&(0_u64, None::<(u32, [u8; 32])>, raw_path.as_slice()))
                    .unwrap();
            assert!(payload.len() <= WireGroupMember::MAX_ENCODED_BYTES);
            assert!(WireGroupMember::decode(&payload).is_err());
            assert_eq!(
                postcard::from_bytes::<WireGroupMember>(&payload).unwrap_err(),
                postcard::Error::SerdeDeCustom
            );
            for role in [0_u32, 1] {
                let basis = (role == 1).then_some((0_u64, [0_u8; 32]));
                let payload = postcard::to_allocvec(&(
                    role,
                    false,
                    false,
                    false,
                    (
                        0_u64,
                        basis,
                        None::<u32>,
                        None::<(i64, u32)>,
                        None::<u32>,
                        raw_path.as_slice(),
                    ),
                ))
                .unwrap();
                assert!(payload.len() <= MAX_GROUP_OPEN_BYTES);
                assert!(WireGroupOpen::decode(&payload).is_err());
                assert_eq!(
                    postcard::from_bytes::<WireGroupOpen>(&payload).unwrap_err(),
                    postcard::Error::SerdeDeCustom
                );
            }
        }
        let mut huge_path = postcard::to_allocvec(&(0_u64, None::<(u32, [u8; 32])>)).unwrap();
        huge_path.extend(postcard::to_allocvec(&usize::MAX).unwrap());
        assert!(WireGroupMember::decode(&huge_path).is_err());
        let invalid_time_prefix = postcard::to_allocvec(&(
            0_u32,
            false,
            false,
            false,
            (
                0_u64,
                None::<(u64, [u8; 32])>,
                None::<u32>,
                Some((0_i64, 1_000_000_000_u32)),
            ),
        ))
        .unwrap();
        assert!(WireGroupOpen::decode(&invalid_time_prefix).is_err());
        assert_eq!(
            postcard::from_bytes::<WireGroupOpen>(&invalid_time_prefix).unwrap_err(),
            postcard::Error::SerdeDeCustom
        );
    }

    proptest! {
        #[test]
        fn group_scalar_and_native_path_values_round_trip(
            ordinal in any::<u64>(), basis_size in any::<u64>(), count in any::<u64>(),
            identity in any::<[u8; 32]>(),
            stamp in (any::<i64>(), 0_u32..1_000_000_000),
            mode in prop::option::of(0_u32..=0o7777),
            flags in prop::option::of(any::<u32>()),
            choices in (any::<bool>(), any::<bool>(), any::<bool>(), any::<bool>(), any::<bool>()),
            components in prop::collection::vec(prop::collection::vec(any::<u8>(), 1..64), 1..8),
        ) {
            let path = RelativeWirePath::from_components(&components).unwrap();
            let (source, xattrs, acls, observed, publish) = choices;
            let basis = source.then_some((basis_size, identity));
            let mode = if source { None } else { mode };
            let modified = (!source).then_some(stamp);
            let flags = if source { None } else { flags };
            let file = if source {
                WireFileBegin::delta(path.clone(), ordinal,
                    crate::protocol::WireFileBasis::new(basis_size, identity))
            } else {
                WireFileBegin::whole(path.clone(), ordinal)
                    .with_metadata(mode, modified).unwrap().with_bsd_flags(flags)
            };
            let open = WireGroupOpen {
                role: if source { WireGroupRole::SourceCandidates } else { WireGroupRole::Destination },
                xattrs: !source && xattrs, acls: !source && acls,
                source_flags: flags.is_some(), file,
            };
            let expected = postcard::to_allocvec(&(
                u32::from(source), !source && xattrs, !source && acls, flags.is_some(),
                (ordinal, basis, mode, modified, flags, path.as_encoded()),
            )).unwrap();
            let encoded = open.encode().unwrap();
            prop_assert_eq!(encoded.as_ref(), expected);
            prop_assert_eq!(WireGroupOpen::decode(&encoded).unwrap(), open.clone());
            prop_assert_eq!(postcard::from_bytes::<WireGroupOpen>(&encoded).unwrap(), open);
            let (kind, tag) = match ordinal % 3 {
                0 => (WireEntryKind::File, 0_u32),
                1 => (WireEntryKind::Directory, 1_u32),
                _ => (WireEntryKind::Symlink, 2_u32),
            };
            let member = WireGroupMember {
                ordinal, path: path.clone(),
                observation: observed.then_some((kind, identity)),
            };
            let expected = postcard::to_allocvec(&(ordinal, observed.then_some((tag, identity)), path.as_encoded())).unwrap();
            let encoded = member.encode().unwrap();
            prop_assert_eq!(encoded.as_ref(), expected);
            prop_assert_eq!(WireGroupMember::decode(&encoded).unwrap(), member.clone());
            prop_assert_eq!(postcard::from_bytes::<WireGroupMember>(&encoded).unwrap(), member);
            let seal = WireGroupSeal { count: count.max(1), digest: identity };
            let encoded = seal.encode().unwrap();
            prop_assert_eq!(encoded.as_ref(), postcard::to_allocvec(&(count.max(1), identity)).unwrap());
            prop_assert_eq!(WireGroupSeal::decode(&encoded).unwrap(), seal);
            prop_assert_eq!(postcard::from_bytes::<WireGroupSeal>(&encoded).unwrap(), seal);
            let step = match ordinal % 5 {
                0 => WireGroupStep::Prepare,
                1 => WireGroupStep::Compare,
                2 => WireGroupStep::Publish(ordinal),
                3 => WireGroupStep::Finish(seal),
                _ => WireGroupStep::Abort,
            };
            let encoded = step.encode().unwrap();
            prop_assert_eq!(WireGroupStep::decode(&encoded).unwrap(), step);
            prop_assert_eq!(postcard::from_bytes::<WireGroupStep>(&encoded).unwrap(), step);
            // Accounting and capture-summary relationships belong to actual
            // operation owners, not this envelope's scalar decoder.
            let reply = WireGroupResult::DestinationReady {
                publish, size: ordinal, digest: observed.then_some(identity),
                literal_bytes: basis_size, reused_bytes: count,
            };
            let encoded = reply.encode().unwrap();
            prop_assert_eq!(encoded.as_ref(),
                postcard::to_allocvec(&(1_u32, publish, ordinal, observed.then_some(identity), basis_size, count)).unwrap());
            prop_assert_eq!(WireGroupResult::decode(&encoded).unwrap(), reply);
            prop_assert_eq!(postcard::from_bytes::<WireGroupResult>(&encoded).unwrap(), reply);
        }

        #[test]
        fn untrusted_group_messages_never_panic(payload in prop::collection::vec(any::<u8>(), 0..8192)) {
            let _ = WireGroupOpen::decode(&payload);
            let _ = WireGroupMember::decode(&payload);
            let _ = WireGroupSeal::decode(&payload);
            let _ = WireGroupStep::decode(&payload);
            let _ = WireGroupResult::decode(&payload);
        }
    }
}
