//! Parent-scoped destination namespace qualification in the exact private protocol.
use super::codec::{decode_control, encode_control};
use super::{RelativeWirePath, Result, MAX_WIRE_PATH_BYTES};
use bytes::Bytes;
use serde::{Deserialize, Serialize};

// Spelling proof: tag, two length-prefixed paths (up to 3 bytes per length), identity.
pub(super) const MAX_NAMESPACE_REQUEST_BYTES: usize = 2 * MAX_WIRE_PATH_BYTES + 39;
// Spelling lookup: tag, option, length-prefixed path and identity.
pub(super) const MAX_NAMESPACE_RESULT_BYTES: usize = MAX_WIRE_PATH_BYTES + 37;
pub(crate) const MAX_NAMESPACE_PARENTS: usize = 64;
pub(crate) const MAX_NAMESPACE_PARENT_BYTES: usize = MAX_WIRE_PATH_BYTES + 3;

/// One name-comparison axis reported for a containing destination parent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum NameFolding {
    /// Names alias only when byte-identical.
    Exact,
    /// The axis folds distinct byte names together.
    Folded,
    /// The server could not determine this axis.
    Unspecified,
}

/// Name-comparison axes returned by one parent qualification, not a tree profile.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct WireNamespaceSemantics {
    pub case: NameFolding,
    pub normalization: NameFolding,
}

/// Filesystem class and effective capabilities of a held destination parent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum WireMountClass {
    Native,
    Fat32,
    Exfat,
    Ntfs3g,
    Ntfs3,
    Fuse,
    Nfs,
    Smb,
    MacFat32,
    MacExfat,
    MacNtfs,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct WireMountCapabilities {
    pub class: WireMountClass,
    pub enforces_private_permissions: bool,
    pub provisional_inode_on_write: bool,
    pub supports_old_preserving_exchange: bool,
    pub supports_no_replace_or_link: bool,
    pub deferred_unlink_semantics: bool,
    pub requires_writeback_before_publish: bool,
    pub windows_name_rules: bool,
    pub max_file_size: Option<u64>,
    pub mtime_granularity_secs: u32,
    pub mount_id: Option<u64>,
}

/// Root is explicit: the relative path codec deliberately excludes empty paths.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum WireNamespaceParent {
    Root,
    Directory(RelativeWirePath),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum WireNamespaceRequest {
    Begin,
    Qualify(WireNamespaceParent),
    /// Destination-only parent observation for an explicit root-confined backup.
    QualifyBackup(WireNamespaceParent),
    ValidateBackupAddress(RelativeWirePath),
    Seal,
    /// Bounded registration of parents whose collision rules came from a
    /// uniform hint. These still enter native custody before seal.
    QualifyUniform(#[serde(deserialize_with = "decode_parents")] Vec<RelativeWirePath>),
    /// Paths identify the containing directories that need namespace writes.
    CheckParentsWrite(#[serde(deserialize_with = "decode_parents")] Vec<RelativeWirePath>),
    BackupInputSize(RelativeWirePath, [u8; 32]),
    CheckCopiedRootCreate,
    LookupSpelling(RelativeWirePath),
    ProveSpelling {
        old: RelativeWirePath,
        desired: RelativeWirePath,
        identity: [u8; 32],
    },
    /// Profiles of non-root parents already observed during discovery.
    QualifyParents(#[serde(deserialize_with = "decode_parents")] Vec<RelativeWirePath>),
    /// Capture and return profiles for directories predicted absent, never OLD.
    QualifyNewParents(#[serde(deserialize_with = "decode_parents")] Vec<RelativeWirePath>),
    /// Check a final bounded write batch before committing the namespace seal.
    SealWithWrites(#[serde(deserialize_with = "decode_parents")] Vec<RelativeWirePath>),
}

impl WireNamespaceRequest {
    pub fn encode(&self) -> Result<Bytes> {
        if let Self::QualifyUniform(paths)
        | Self::CheckParentsWrite(paths)
        | Self::QualifyParents(paths)
        | Self::QualifyNewParents(paths)
        | Self::SealWithWrites(paths) = self
        {
            if !valid_parent_count(paths.len())
                || paths
                    .iter()
                    .map(|p| p.as_encoded().len() + 3)
                    .sum::<usize>()
                    > MAX_NAMESPACE_PARENT_BYTES
            {
                return Err(super::ProtocolError::InvalidMessage(
                    "namespace parents exceed budget",
                ));
            }
        }
        encode_control(self, MAX_NAMESPACE_REQUEST_BYTES)
    }

    pub fn decode(payload: &[u8]) -> Result<Self> {
        decode_control(payload, MAX_NAMESPACE_REQUEST_BYTES)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum WireNamespaceResult {
    Begun,
    Qualified(WireNamespaceSemantics, WireMountCapabilities),
    Sealed,
    BackupAddressValidated,
    QualifiedUniform(WireNamespaceSemantics, WireMountCapabilities),
    UniformRegistered,
    ParentsWritable,
    BackupSize(u64),
    /// The server's tree namespace supports native APFS spelling checks.
    BegunWithSpelling,
    SpellingLookup(Option<(RelativeWirePath, [u8; 32])>),
    SpellingProved,
    QualifiedParents(#[serde(deserialize_with = "decode_parent_profiles")] Vec<WireParentProfile>),
    /// The run can batch qualification of originally observed OLD parents.
    BegunNonUniform,
    /// This uniform run accepts predicted-absent parent batches, not OLD batches.
    BegunUniformNewParents,
}

pub type WireParentProfile = (WireNamespaceSemantics, WireMountCapabilities);

impl WireNamespaceResult {
    pub fn encode(&self) -> Result<Bytes> {
        if matches!(self, Self::QualifiedParents(profiles) if !valid_parent_count(profiles.len())) {
            return Err(super::ProtocolError::InvalidMessage(
                "invalid namespace parent profile count",
            ));
        }
        encode_control(self, MAX_NAMESPACE_RESULT_BYTES)
    }

    pub fn decode(payload: &[u8]) -> Result<Self> {
        decode_control(payload, MAX_NAMESPACE_RESULT_BYTES)
    }
}

fn valid_parent_count(count: usize) -> bool {
    (1..=MAX_NAMESPACE_PARENTS).contains(&count)
}

fn decode_parent_profiles<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<Vec<WireParentProfile>, D::Error> {
    decode_profiles::<D, MAX_NAMESPACE_PARENTS>(deserializer)
}

pub(super) fn decode_profiles<'de, D: serde::Deserializer<'de>, const MAX: usize>(
    deserializer: D,
) -> std::result::Result<Vec<WireParentProfile>, D::Error> {
    struct Profiles<const MAX: usize>;
    impl<'de, const MAX: usize> serde::de::Visitor<'de> for Profiles<MAX> {
        type Value = Vec<WireParentProfile>;
        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            write!(f, "one to {MAX} namespace parent profiles")
        }
        fn visit_seq<A: serde::de::SeqAccess<'de>>(
            self,
            mut seq: A,
        ) -> std::result::Result<Self::Value, A::Error> {
            let bad_count = || serde::de::Error::custom("invalid namespace parent profile count");
            if seq.size_hint().is_some_and(|n| !(1..=MAX).contains(&n)) {
                return Err(bad_count());
            }
            let mut profiles = Vec::new();
            while let Some(profile) = seq.next_element()? {
                if profiles.len() == MAX {
                    return Err(bad_count());
                }
                profiles.push(profile);
            }
            if profiles.is_empty() {
                return Err(bad_count());
            }
            Ok(profiles)
        }
    }
    deserializer.deserialize_seq(Profiles::<MAX>)
}

fn decode_parents<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<Vec<RelativeWirePath>, D::Error> {
    struct Parents;
    impl<'de> serde::de::Visitor<'de> for Parents {
        type Value = Vec<RelativeWirePath>;
        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("at most 64 namespace parents within the path byte budget")
        }
        fn visit_seq<A: serde::de::SeqAccess<'de>>(
            self,
            mut seq: A,
        ) -> std::result::Result<Self::Value, A::Error> {
            if seq.size_hint().is_some_and(|n| !valid_parent_count(n)) {
                return Err(serde::de::Error::custom("invalid namespace parent count"));
            }
            let mut paths = Vec::new();
            let mut total = 0usize;
            while let Some(bytes) = seq.next_element::<&[u8]>()? {
                total = total.saturating_add(bytes.len() + 3);
                if paths.len() == MAX_NAMESPACE_PARENTS || total > MAX_NAMESPACE_PARENT_BYTES {
                    return Err(serde::de::Error::custom("namespace parents exceed budget"));
                }
                paths.push(
                    RelativeWirePath::decode(Bytes::copy_from_slice(bytes))
                        .map_err(serde::de::Error::custom)?,
                );
            }
            if paths.is_empty() {
                return Err(serde::de::Error::custom("empty namespace parent batch"));
            }
            Ok(paths)
        }
    }
    deserializer.deserialize_seq(Parents)
}

#[cfg(test)]
pub(crate) fn test_mount() -> WireMountCapabilities {
    WireMountCapabilities {
        class: WireMountClass::MacFat32,
        enforces_private_permissions: false,
        provisional_inode_on_write: true,
        supports_old_preserving_exchange: false,
        supports_no_replace_or_link: true,
        deferred_unlink_semantics: false,
        requires_writeback_before_publish: false,
        windows_name_rules: true,
        max_file_size: Some(u32::MAX.into()),
        mtime_granularity_secs: 2,
        mount_id: Some(17),
    }
}

#[cfg(test)]
mod tests {
    use super::super::{ProtocolError, MAX_WIRE_COMPONENT_BYTES};
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn requests_use_independent_typed_postcard_variants() {
        let path = RelativeWirePath::from_components([b"a".as_slice(), b"\xff"]).unwrap();
        for (request, fixture) in [
            (
                WireNamespaceRequest::Begin,
                postcard::to_allocvec(&0_u32).unwrap(),
            ),
            (
                WireNamespaceRequest::Qualify(WireNamespaceParent::Root),
                postcard::to_allocvec(&(1_u32, 0_u32)).unwrap(),
            ),
            (
                WireNamespaceRequest::Qualify(WireNamespaceParent::Directory(path.clone())),
                postcard::to_allocvec(&(1_u32, 1_u32, path.as_encoded())).unwrap(),
            ),
            (
                WireNamespaceRequest::QualifyBackup(WireNamespaceParent::Root),
                postcard::to_allocvec(&(2_u32, 0_u32)).unwrap(),
            ),
            (
                WireNamespaceRequest::QualifyBackup(WireNamespaceParent::Directory(path.clone())),
                postcard::to_allocvec(&(2_u32, 1_u32, path.as_encoded())).unwrap(),
            ),
            (
                WireNamespaceRequest::ValidateBackupAddress(path.clone()),
                postcard::to_allocvec(&(3_u32, path.as_encoded())).unwrap(),
            ),
            (
                WireNamespaceRequest::Seal,
                postcard::to_allocvec(&4_u32).unwrap(),
            ),
            (
                WireNamespaceRequest::SealWithWrites(vec![path.clone()]),
                postcard::to_allocvec(&(13_u32, [path.as_encoded()].as_slice())).unwrap(),
            ),
        ] {
            assert_eq!(WireNamespaceRequest::decode(&fixture).unwrap(), request);
            assert_eq!(request.encode().unwrap().as_ref(), fixture);
        }
    }

    #[test]
    fn replies_use_independent_typed_postcard_profiles() {
        use super::super::NameFolding;
        let axes = [
            NameFolding::Exact,
            NameFolding::Folded,
            NameFolding::Unspecified,
        ];
        for case in 0_usize..3 {
            for normalization in 0_usize..3 {
                let fixture = postcard::to_allocvec(&(
                    1_u32,
                    case as u32,
                    normalization as u32,
                    8_u8,
                    false,
                    true,
                    false,
                    true,
                    false,
                    false,
                    true,
                    Some(u64::from(u32::MAX)),
                    2_u64,
                    Some(17_u64),
                ))
                .unwrap();
                let reply = WireNamespaceResult::Qualified(
                    WireNamespaceSemantics {
                        case: axes[case],
                        normalization: axes[normalization],
                    },
                    test_mount(),
                );
                assert_eq!(WireNamespaceResult::decode(&fixture).unwrap(), reply);
                assert_eq!(reply.encode().unwrap().as_ref(), fixture);
                assert!(fixture.len() <= MAX_NAMESPACE_RESULT_BYTES);
                for field in 4..11 {
                    let mut invalid = fixture.clone();
                    invalid[field] = 2;
                    assert!(WireNamespaceResult::decode(&invalid).is_err());
                }
                for end in 0..fixture.len() {
                    assert!(WireNamespaceResult::decode(&fixture[..end]).is_err());
                }
                let mut extra = fixture;
                extra.push(0);
                assert!(WireNamespaceResult::decode(&extra).is_err());
            }
        }
    }

    #[test]
    fn requests_preserve_native_parent_and_require_complete_canonical_payloads() {
        let parent = RelativeWirePath::from_components([b"a".as_slice(), b"\xff"]).unwrap();
        for request in [
            WireNamespaceRequest::Begin,
            WireNamespaceRequest::Qualify(WireNamespaceParent::Root),
            WireNamespaceRequest::Qualify(WireNamespaceParent::Directory(parent.clone())),
            WireNamespaceRequest::QualifyBackup(WireNamespaceParent::Root),
            WireNamespaceRequest::QualifyBackup(WireNamespaceParent::Directory(parent.clone())),
            WireNamespaceRequest::ValidateBackupAddress(parent),
            WireNamespaceRequest::Seal,
            WireNamespaceRequest::CheckCopiedRootCreate,
        ] {
            let encoded = request.encode().unwrap();
            assert_eq!(WireNamespaceRequest::decode(&encoded).unwrap(), request);
            for end in 0..encoded.len() {
                assert!(WireNamespaceRequest::decode(&encoded[..end]).is_err());
            }
            let mut trailing = encoded.to_vec();
            trailing.push(0);
            assert!(WireNamespaceRequest::decode(&trailing).is_err());
        }
        // Unknown request and parent variants, and an empty native component.
        for payload in [&[9][..], &[3], &[1, 2], &[1, 1, 4, 0, 1, 0, 0]] {
            assert!(WireNamespaceRequest::decode(payload).is_err());
        }
    }

    #[test]
    fn namespace_paths_and_aggregate_budgets_are_bounded() {
        let first = vec![b'a'; MAX_WIRE_COMPONENT_BYTES];
        let second = vec![255; MAX_WIRE_PATH_BYTES - 6 - first.len()];
        let path =
            RelativeWirePath::from_components([first.as_slice(), second.as_slice()]).unwrap();
        for (request, expected_len) in [
            (
                WireNamespaceRequest::Qualify(WireNamespaceParent::Directory(path.clone())),
                MAX_WIRE_PATH_BYTES + 5,
            ),
            (
                WireNamespaceRequest::QualifyBackup(WireNamespaceParent::Directory(path.clone())),
                MAX_WIRE_PATH_BYTES + 5,
            ),
            (
                WireNamespaceRequest::ValidateBackupAddress(path.clone()),
                MAX_WIRE_PATH_BYTES + 4,
            ),
            (
                WireNamespaceRequest::ProveSpelling {
                    old: path.clone(),
                    desired: path.clone(),
                    identity: [255; 32],
                },
                MAX_NAMESPACE_REQUEST_BYTES,
            ),
        ] {
            let encoded = request.encode().unwrap();
            assert_eq!(encoded.len(), expected_len);
            assert_eq!(WireNamespaceRequest::decode(&encoded).unwrap(), request);
        }
        let result = WireNamespaceResult::SpellingLookup(Some((path, [255; 32])));
        let encoded = result.encode().unwrap();
        assert_eq!(encoded.len(), MAX_NAMESPACE_RESULT_BYTES);
        assert_eq!(WireNamespaceResult::decode(&encoded).unwrap(), result);
        assert!(matches!(
            WireNamespaceRequest::decode(&vec![255; MAX_NAMESPACE_REQUEST_BYTES + 1]),
            Err(ProtocolError::PayloadTooLarge { .. })
        ));
        assert!(matches!(
            WireNamespaceResult::decode(&vec![255; MAX_NAMESPACE_RESULT_BYTES + 1]),
            Err(ProtocolError::PayloadTooLarge { .. })
        ));

        // A structurally complete native path exceeds its field bound while
        // the backup-address envelope still fits the aggregate request budget.
        let mut oversized_path = Vec::new();
        oversized_path.extend_from_slice(&2_u16.to_be_bytes());
        oversized_path.extend_from_slice(&(first.len() as u16).to_be_bytes());
        oversized_path.extend_from_slice(&first);
        oversized_path.extend_from_slice(&((second.len() + 1) as u16).to_be_bytes());
        oversized_path.extend_from_slice(&second);
        oversized_path.push(255);
        let oversized = postcard::to_allocvec(&(3_u32, oversized_path.as_slice())).unwrap();
        assert_eq!(oversized.len(), MAX_WIRE_PATH_BYTES + 5);
        assert!(WireNamespaceRequest::decode(&oversized).is_err());
        assert_eq!(
            postcard::from_bytes::<WireNamespaceRequest>(&oversized),
            Err(postcard::Error::SerdeDeCustom)
        );
        for raw_path in [b"".as_slice(), b"\0\0", b"\0\x01\0\0", b"\0\x01\0\x02a"] {
            for payload in [
                postcard::to_allocvec(&(1_u32, 1_u32, raw_path)).unwrap(),
                postcard::to_allocvec(&(2_u32, 1_u32, raw_path)).unwrap(),
                postcard::to_allocvec(&(3_u32, raw_path)).unwrap(),
            ] {
                assert!(WireNamespaceRequest::decode(&payload).is_err());
                assert_eq!(
                    postcard::from_bytes::<WireNamespaceRequest>(&payload),
                    Err(postcard::Error::SerdeDeCustom)
                );
            }
        }
        for payload in [
            postcard::to_allocvec(&(1_u32, 1_u32, usize::MAX)).unwrap(),
            postcard::to_allocvec(&(2_u32, 1_u32, usize::MAX)).unwrap(),
            postcard::to_allocvec(&(3_u32, usize::MAX)).unwrap(),
        ] {
            assert!(WireNamespaceRequest::decode(&payload).is_err());
        }
    }

    #[test]
    fn namespace_request_parent_result_and_both_axes_reject_unknown_variants() {
        for tag in 2_u32..=255 {
            for kind in [1_u32, 2_u32] {
                let payload = postcard::to_allocvec(&(kind, tag)).unwrap();
                assert!(WireNamespaceRequest::decode(&payload).is_err());
                assert!(postcard::from_bytes::<WireNamespaceRequest>(&payload).is_err());
            }
        }
        for tag in 3_u32..=255 {
            for (case, normalization) in [(tag, 0_u32), (0_u32, tag)] {
                let profile = postcard::to_allocvec(&(case, normalization)).unwrap();
                assert!(postcard::from_bytes::<WireNamespaceSemantics>(&profile).is_err());
                let reply = postcard::to_allocvec(&(1_u32, case, normalization)).unwrap();
                assert!(WireNamespaceResult::decode(&reply).is_err());
                assert!(postcard::from_bytes::<WireNamespaceResult>(&reply).is_err());
            }
        }
        assert!(WireNamespaceResult::decode(&[9]).is_err());
        assert!(WireNamespaceRequest::decode(&[12]).is_err());
        assert!(WireNamespaceResult::decode(&[11]).is_err());
        assert!(WireNamespaceRequest::decode(&[13]).is_err());
        for tag in 14_u32..=255 {
            let payload = postcard::to_allocvec(&tag).unwrap();
            assert!(WireNamespaceResult::decode(&payload).is_err());
            assert!(WireNamespaceRequest::decode(&payload).is_err());
        }
    }

    proptest! {
        #[test]
        fn namespace_native_components_round_trip(
            kind in 0_usize..7,
            components in prop::collection::vec(prop::collection::vec(any::<u8>(), 1..1024), 1..17),
        ) {
            let path = RelativeWirePath::from_components(&components).unwrap();
            let request = match kind {
                0 => WireNamespaceRequest::Begin,
                1 => WireNamespaceRequest::Qualify(WireNamespaceParent::Root),
                2 => WireNamespaceRequest::Qualify(WireNamespaceParent::Directory(path)),
                3 => WireNamespaceRequest::QualifyBackup(WireNamespaceParent::Root),
                4 => WireNamespaceRequest::QualifyBackup(WireNamespaceParent::Directory(path)),
                5 => WireNamespaceRequest::ValidateBackupAddress(path),
                _ => WireNamespaceRequest::Seal,
            };
            let encoded = request.encode().unwrap();
            prop_assert_eq!(WireNamespaceRequest::decode(&encoded).unwrap(), request.clone());
            prop_assert_eq!(postcard::from_bytes::<WireNamespaceRequest>(&encoded).unwrap(), request);
        }

        #[test]
        fn tree_spelling_controls_match_v5_tags_and_round_trip(
            old in prop::collection::vec(any::<u8>(), 1..1024),
            desired in prop::collection::vec(any::<u8>(), 1..1024),
            identity in any::<[u8; 32]>(),
        ) {
            let old = RelativeWirePath::from_components([old]).unwrap();
            let desired = RelativeWirePath::from_components([desired]).unwrap();
            for (request, bytes) in [
                (WireNamespaceRequest::LookupSpelling(desired.clone()),
                 postcard::to_allocvec(&(9_u32, desired.as_encoded())).unwrap()),
                (WireNamespaceRequest::ProveSpelling { old: old.clone(), desired: desired.clone(), identity },
                 postcard::to_allocvec(&(10_u32, old.as_encoded(), desired.as_encoded(), identity)).unwrap()),
            ] {
                let encoded = request.encode().unwrap();
                prop_assert_eq!(encoded.as_ref(), bytes.as_slice());
                prop_assert_eq!(WireNamespaceRequest::decode(&bytes).unwrap(), request);
            }
            for (reply, bytes) in [
                (WireNamespaceResult::BegunWithSpelling, vec![8]),
                (WireNamespaceResult::SpellingLookup(None), vec![9, 0]),
                (WireNamespaceResult::SpellingLookup(Some((old.clone(), identity))),
                 postcard::to_allocvec(&(9_u32, Some((old.as_encoded(), identity)))).unwrap()),
                (WireNamespaceResult::SpellingProved, vec![10]),
            ] {
                let encoded = reply.encode().unwrap();
                prop_assert_eq!(encoded.as_ref(), bytes.as_slice());
                prop_assert_eq!(WireNamespaceResult::decode(&bytes).unwrap(), reply);
            }
        }

        #[test]
        fn arbitrary_namespace_controls_never_panic(payload in prop::collection::vec(any::<u8>(), 0..4096)) {
            let _ = WireNamespaceRequest::decode(&payload);
            let _ = WireNamespaceResult::decode(&payload);
        }
    }

    #[test]
    fn parent_batches_have_strict_count_byte_and_path_bounds() {
        for (tag, make_request) in [
            (5_u32, WireNamespaceRequest::QualifyUniform as fn(_) -> _),
            (6_u32, WireNamespaceRequest::CheckParentsWrite as fn(_) -> _),
            (11_u32, WireNamespaceRequest::QualifyParents as fn(_) -> _),
            (
                12_u32,
                WireNamespaceRequest::QualifyNewParents as fn(_) -> _,
            ),
            (13_u32, WireNamespaceRequest::SealWithWrites as fn(_) -> _),
        ] {
            let path = RelativeWirePath::from_components([b"dir"]).unwrap();
            let request: WireNamespaceRequest = make_request(vec![path.clone(); 64]);
            let encoded = request.encode().unwrap();
            assert_eq!(WireNamespaceRequest::decode(&encoded).unwrap(), request);
            assert_eq!(
                encoded.as_ref(),
                postcard::to_allocvec(&(tag, vec![path.as_encoded(); 64])).unwrap()
            );
            for end in 0..encoded.len() {
                assert!(WireNamespaceRequest::decode(&encoded[..end]).is_err());
            }
            let mut trailing = encoded.to_vec();
            trailing.push(0);
            assert!(WireNamespaceRequest::decode(&trailing).is_err());
            assert!(make_request(vec![path.clone(); 65]).encode().is_err());
            assert!(make_request(vec![]).encode().is_err());
            let large = RelativeWirePath::from_components([vec![b'a'; 32 * 1024]]).unwrap();
            let oversized = vec![large; 4];
            assert!(make_request(oversized.clone()).encode().is_err());
            for payload in [
                postcard::to_allocvec(&(tag, vec![path; 65])).unwrap(),
                postcard::to_allocvec(&(tag, 0_usize)).unwrap(),
                postcard::to_allocvec(&(tag, usize::MAX)).unwrap(),
                postcard::to_allocvec(&(tag, vec![b"".as_slice()])).unwrap(),
                postcard::to_allocvec(&(tag, oversized)).unwrap(),
            ] {
                assert!(WireNamespaceRequest::decode(&payload).is_err());
            }
        }
    }

    #[test]
    fn qualified_parents_reply_is_bounded_and_positional() {
        let axes = WireNamespaceSemantics {
            case: NameFolding::Folded,
            normalization: NameFolding::Unspecified,
        };
        let profiles = (0..64)
            .map(|id| {
                (
                    axes,
                    WireMountCapabilities {
                        mount_id: Some(id),
                        ..test_mount()
                    },
                )
            })
            .collect::<Vec<_>>();
        let reply = WireNamespaceResult::QualifiedParents(profiles.clone());
        let fixture = postcard::to_allocvec(&(11_u32, &profiles)).unwrap();
        assert_eq!(reply.encode().unwrap().as_ref(), fixture);
        assert_eq!(WireNamespaceResult::decode(&fixture).unwrap(), reply);
        for end in 0..fixture.len() {
            assert!(WireNamespaceResult::decode(&fixture[..end]).is_err());
        }
        let mut trailing = fixture;
        trailing.push(0);
        assert!(WireNamespaceResult::decode(&trailing).is_err());
        for count in [0, 65] {
            let profiles = vec![(axes, test_mount()); count];
            assert!(WireNamespaceResult::decode(
                &postcard::to_allocvec(&(11_u32, &profiles)).unwrap()
            )
            .is_err());
            assert!(WireNamespaceResult::QualifiedParents(profiles)
                .encode()
                .is_err());
        }
        assert!(WireNamespaceResult::decode(
            &postcard::to_allocvec(&(11_u32, usize::MAX)).unwrap()
        )
        .is_err());
    }

    #[test]
    fn replies_validate_phase_and_profile_tags() {
        use super::super::NameFolding;
        for reply in [
            WireNamespaceResult::Begun,
            WireNamespaceResult::BegunNonUniform,
            WireNamespaceResult::Qualified(
                WireNamespaceSemantics {
                    case: NameFolding::Exact,
                    normalization: NameFolding::Unspecified,
                },
                test_mount(),
            ),
            WireNamespaceResult::QualifiedUniform(
                WireNamespaceSemantics {
                    case: NameFolding::Exact,
                    normalization: NameFolding::Exact,
                },
                test_mount(),
            ),
            WireNamespaceResult::UniformRegistered,
            WireNamespaceResult::Sealed,
            WireNamespaceResult::BackupAddressValidated,
        ] {
            let encoded = reply.encode().unwrap();
            assert_eq!(WireNamespaceResult::decode(&encoded).unwrap(), reply);
            for end in 0..encoded.len() {
                assert!(WireNamespaceResult::decode(&encoded[..end]).is_err());
            }
        }
        for (reply, tag) in [
            (WireNamespaceResult::Begun, 0_u32),
            (WireNamespaceResult::BegunNonUniform, 12_u32),
            (WireNamespaceResult::BegunUniformNewParents, 13_u32),
            (WireNamespaceResult::Sealed, 2_u32),
            (WireNamespaceResult::BackupAddressValidated, 3_u32),
        ] {
            assert_eq!(
                reply.encode().unwrap().as_ref(),
                postcard::to_allocvec(&tag).unwrap()
            );
        }
        for payload in [&[4][..], &[1, 0xff], &[0, 0], &[2, 0], &[3, 0]] {
            assert!(WireNamespaceResult::decode(payload).is_err());
        }
    }
}
