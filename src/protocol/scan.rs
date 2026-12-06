use super::codec::{decode_control, encode_control};
use super::{RelativeWirePath, Result, WirePath, MAX_WIRE_PATH_BYTES};
use bytes::Bytes;
use serde::{Deserialize, Serialize};

// One scope tag, seven booleans, an Option tag plus a five-byte u32,
// and the selected path's three-byte length prefix.
pub(super) const MAX_SCAN_BYTES: usize = MAX_WIRE_PATH_BYTES + 17;

/// Physical namespace queried by a scan. Entry names use the sender's native
/// path encoding; the endpoint validates exactly one relative component.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum WireScanScope {
    Tree,
    Entry(WirePath),
    ProfiledTree,
}

pub(crate) const MAX_SCAN_PROFILES: usize = 512;
pub(crate) const MAX_BATCHED_SCAN_PROFILES: usize = 4 * MAX_SCAN_PROFILES;
pub(super) const MAX_SCAN_PROFILE_BYTES: usize = 32 * 1024;

/// First the root, then one profile per directory in scan order across frames.
#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct WireScanProfiles(
    #[serde(deserialize_with = "decode_scan_profiles")] pub Vec<super::WireParentProfile>,
);

fn decode_scan_profiles<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<Vec<super::WireParentProfile>, D::Error> {
    super::namespace::decode_profiles::<D, MAX_SCAN_PROFILES>(deserializer)
}

impl WireScanProfiles {
    #[cfg(any(unix, test))]
    pub(crate) fn encode(&self) -> Result<Bytes> {
        if !(1..=MAX_SCAN_PROFILES).contains(&self.0.len()) {
            return Err(super::ProtocolError::InvalidMessage(
                "invalid scan profile count",
            ));
        }
        encode_control(self, MAX_SCAN_PROFILE_BYTES)
    }

    pub(crate) fn decode(payload: &[u8]) -> Result<Self> {
        decode_control(payload, MAX_SCAN_PROFILE_BYTES)
    }
}

/// Request for one ordered metadata enumeration stream.
///
/// This remains separate from `SessionOpen`: opening an endpoint and enumerating
/// it are distinct operations, and future sessions may issue more than one scan.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WireScanRequest {
    pub scope: WireScanScope,
    pub respect_gitignore: bool,
    pub include_git_dir: bool,
    pub follow_symlinks: bool,
    pub max_depth: Option<u32>,
    pub unix_mode: bool,
    pub symlink_target: bool,
    pub identity: bool,
    pub hardlink_group: bool,
}

impl WireScanRequest {
    pub fn encode(&self) -> Result<Bytes> {
        encode_control(self, MAX_SCAN_BYTES)
    }

    pub fn decode(payload: &[u8]) -> Result<Self> {
        decode_control(payload, MAX_SCAN_BYTES)
    }
}

pub(super) const MAX_SPECIAL_ENTRY_BYTES: usize = MAX_WIRE_PATH_BYTES + 4;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SpecialKind {
    Fifo,
    Socket,
    BlockDevice,
    CharDevice,
    Other,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpecialEntry {
    pub relative_path: RelativeWirePath,
    pub special_kind: SpecialKind,
}

impl SpecialEntry {
    pub fn encode(&self) -> Result<Bytes> {
        encode_control(self, MAX_SPECIAL_ENTRY_BYTES)
    }

    pub fn decode(payload: &[u8]) -> Result<Self> {
        decode_control(payload, MAX_SPECIAL_ENTRY_BYTES)
    }
}

/// An enumerated SOURCE name pruned before traversal and never copy authority.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrunedEntry {
    pub relative_path: RelativeWirePath,
    pub kind: super::WireEntryKind,
}

impl PrunedEntry {
    pub fn encode(&self) -> Result<Bytes> {
        encode_control(self, MAX_SPECIAL_ENTRY_BYTES)
    }

    pub fn decode(payload: &[u8]) -> Result<Self> {
        decode_control(payload, MAX_SPECIAL_ENTRY_BYTES)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn source_special_entry_has_checked_kind_and_path_bounds() {
        let path = RelativeWirePath::from_components([b"dir".as_slice(), b"pipe"]).unwrap();
        for kind in [
            SpecialKind::Fifo,
            SpecialKind::Socket,
            SpecialKind::BlockDevice,
            SpecialKind::CharDevice,
            SpecialKind::Other,
        ] {
            let entry = SpecialEntry {
                relative_path: path.clone(),
                special_kind: kind,
            };
            let encoded = entry.encode().unwrap();
            assert_eq!(SpecialEntry::decode(&encoded).unwrap(), entry);
            let mut invalid = encoded.to_vec();
            *invalid.last_mut().unwrap() = 5;
            assert!(SpecialEntry::decode(&invalid).is_err());
            assert!(SpecialEntry::decode(&encoded[..encoded.len() - 1]).is_err());
            invalid.push(0);
            assert!(SpecialEntry::decode(&invalid).is_err());
        }
        let invalid = postcard::to_allocvec(&(b"".as_slice(), 0_u8)).unwrap();
        assert!(SpecialEntry::decode(&invalid).is_err());
        assert!(SpecialEntry::decode(&vec![0; MAX_SPECIAL_ENTRY_BYTES + 1]).is_err());
    }

    #[test]
    fn scan_control_uses_typed_postcard_fields() {
        let name = b"name\xff".as_slice();
        let request = WireScanRequest {
            scope: WireScanScope::Entry(WirePath::new(name.to_vec()).unwrap()),
            respect_gitignore: true,
            include_git_dir: false,
            follow_symlinks: false,
            max_depth: Some(300),
            unix_mode: true,
            symlink_target: false,
            identity: true,
            hardlink_group: false,
        };
        let payload = postcard::to_allocvec(&(
            1_u8,
            name,
            true,
            false,
            false,
            Some(300_u32),
            true,
            false,
            true,
            false,
        ))
        .unwrap();
        assert_eq!(request.encode().unwrap().as_ref(), payload);
        assert_eq!(WireScanRequest::decode(&payload).unwrap(), request);
        for len in 0..payload.len() {
            assert!(WireScanRequest::decode(&payload[..len]).is_err());
        }
        let mut trailing = payload;
        trailing.push(0);
        assert!(WireScanRequest::decode(&trailing).is_err());
    }

    #[test]
    fn scan_profile_trailer_has_checked_bounds_and_no_trailing_data() {
        let example = (
            super::super::WireNamespaceSemantics {
                case: super::super::NameFolding::Unspecified,
                normalization: super::super::NameFolding::Exact,
            },
            super::super::namespace::test_mount(),
        );
        for count in [0, 1, MAX_SCAN_PROFILES, MAX_SCAN_PROFILES + 1] {
            let profiles = WireScanProfiles(vec![example; count]);
            let raw = postcard::to_allocvec(&profiles).unwrap();
            let valid = (1..=MAX_SCAN_PROFILES).contains(&count);
            assert_eq!(profiles.encode().is_ok(), valid);
            assert_eq!(WireScanProfiles::decode(&raw).is_ok(), valid);
            if valid {
                assert_eq!(WireScanProfiles::decode(&raw).unwrap().0, profiles.0);
                assert!(WireScanProfiles::decode(&raw[..raw.len() - 1]).is_err());
                let mut trailing = raw;
                trailing.push(0);
                assert!(WireScanProfiles::decode(&trailing).is_err());
            }
        }
    }

    #[test]
    fn scan_tags_are_strict_and_depth_distinguishes_none_from_zero() {
        let fixture = |scope: u8, flags: [u8; 7], depth: Option<u32>| {
            postcard::to_allocvec(&(
                scope, flags[0], flags[1], flags[2], depth, flags[3], flags[4], flags[5], flags[6],
            ))
            .unwrap()
        };
        for depth in [None, Some(0), Some(u32::MAX)] {
            let request = WireScanRequest::decode(&fixture(0, [0; 7], depth)).unwrap();
            assert_eq!(request.scope, WireScanScope::Tree);
            assert_eq!(request.max_depth, depth);
        }
        let profiled = WireScanRequest::decode(&fixture(2, [0; 7], None)).unwrap();
        assert_eq!(profiled.scope, WireScanScope::ProfiledTree);
        for value in 2..=u8::MAX {
            if value != 2 {
                assert!(WireScanRequest::decode(&fixture(value, [0; 7], None)).is_err());
            }
            for field in 0..7 {
                let mut flags = [0; 7];
                flags[field] = value;
                assert!(WireScanRequest::decode(&fixture(0, flags, None)).is_err());
            }
        }
        // An Option is a typed tag, not a separately stored depth and flag.
        let bad_depth =
            postcard::to_allocvec(&(0_u8, false, false, false, 2_u8, [false; 4])).unwrap();
        assert!(WireScanRequest::decode(&bad_depth).is_err());
    }

    #[test]
    fn selected_path_and_aggregate_budgets_are_bounded() {
        let request = WireScanRequest {
            scope: WireScanScope::Entry(WirePath::new(vec![0xff; MAX_WIRE_PATH_BYTES]).unwrap()),
            respect_gitignore: true,
            include_git_dir: true,
            follow_symlinks: true,
            max_depth: Some(u32::MAX),
            unix_mode: true,
            symlink_target: true,
            identity: true,
            hardlink_group: true,
        };
        let encoded = request.encode().unwrap();
        assert_eq!(encoded.len(), MAX_SCAN_BYTES);
        assert_eq!(WireScanRequest::decode(&encoded).unwrap(), request);
        let oversized = vec![0; MAX_WIRE_PATH_BYTES + 1];
        let payload = postcard::to_allocvec(&(
            1_u8,
            oversized.as_slice(),
            false,
            false,
            false,
            None::<u32>,
            false,
            false,
            false,
            false,
        ))
        .unwrap();
        assert!(WireScanRequest::decode(&payload).is_err());
        let mut huge_claim = vec![1];
        huge_claim.extend(postcard::to_allocvec(&u64::MAX).unwrap());
        assert!(WireScanRequest::decode(&huge_claim).is_err());
        // The message budget wins even over an invalid first enum tag:
        // untrusted fields must not be deserialized before this admission check.
        assert!(matches!(
            WireScanRequest::decode(&vec![255; MAX_SCAN_BYTES + 1]),
            Err(crate::protocol::ProtocolError::PayloadTooLarge { len, max })
                if len == MAX_SCAN_BYTES + 1 && max == MAX_SCAN_BYTES
        ));
    }

    proptest! {
        #[test]
        fn scan_round_trip(
            name in prop::option::of(prop::collection::vec(any::<u8>(), 0..128)),
            flags in any::<[bool; 7]>(),
            max_depth in prop::option::of(any::<u32>()),
        ) {
            let scope = match name {
                Some(name) => WireScanScope::Entry(WirePath::new(name).unwrap()),
                None => WireScanScope::Tree,
            };
            let request = WireScanRequest {
                scope,
                respect_gitignore: flags[0],
                include_git_dir: flags[1],
                follow_symlinks: flags[2],
                max_depth,
                unix_mode: flags[3],
                symlink_target: flags[4],
                identity: flags[5],
                hardlink_group: flags[6],
            };
            prop_assert_eq!(WireScanRequest::decode(&request.encode().unwrap()).unwrap(), request);
        }

        #[test]
        fn arbitrary_scan_controls_never_panic(payload in prop::collection::vec(any::<u8>(), 0..4096)) {
            let _ = WireScanRequest::decode(&payload);
        }
    }
}
