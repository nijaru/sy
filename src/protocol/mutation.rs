use super::codec::{decode_control, encode_control};
use super::{
    ProtocolError, RelativeWirePath, Result, WireEntryKind, WirePath, MAX_WIRE_PATH_BYTES,
};
use crate::engine::domain::RemovalOutcome;
use crate::rooted_fs::DirectoryAccess;
use bytes::Bytes;
use serde::{Deserialize, Deserializer, Serialize};

pub(super) const MAX_MUTATION_CONTROL_BYTES: usize = 2 * MAX_WIRE_PATH_BYTES + 56;
const MAX_MUTATION_RESULT_BYTES: usize = 34;

/// One root-confined destination operation. Its action owns exactly the fields
/// that operation needs; regular-file contents use their own transfer stream.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WireMutation {
    action: WireMutationAction,
    pub path: RelativeWirePath,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum WireMutationAction {
    CreateDirectory {
        private: bool,
    },
    ReplaceSymlink {
        expected_identity: Option<[u8; 32]>,
        #[serde(deserialize_with = "deserialize_modified")]
        modified: Option<(i64, u32)>,
        target: WirePath,
    },
    RemoveFileLike {
        expected_identity: Option<[u8; 32]>,
    },
    RemoveDirectory {
        expected_identity: Option<[u8; 32]>,
    },
    /// Both addresses are beneath the DEST root; this observation identifies
    /// the existing file being copied, not the backup destination or SOURCE.
    CopyFile {
        expected_source_identity: [u8; 32],
        source: RelativeWirePath,
    },
    VerifyPublication {
        #[serde(deserialize_with = "deserialize_verified_kind")]
        kind: WireEntryKind,
        identity: [u8; 32],
    },
    PrepareExistingDirectory {
        expected: [u8; 32],
        access: DirectoryAccess,
    },
    /// Change the literal name of the observed DEST file; no SOURCE path.
    RespellFile {
        old: RelativeWirePath,
        expected: [u8; 32],
    },
    /// Exact endpoint of a direct descent from the request's head path.
    CreateDirectoryChain {
        last: RelativeWirePath,
    },
    FinalizeDirectoryChain {
        deepest: RelativeWirePath,
        #[serde(deserialize_with = "super::directory_chain::decode_members")]
        items: Vec<super::directory_chain::FinalizeChainMember>,
    },
    CreateSiblings {
        #[serde(deserialize_with = "super::directory_chain::decode_members")]
        rest: Vec<RelativeWirePath>,
    },
    FinalizeSiblings {
        #[serde(deserialize_with = "super::directory_chain::decode_members")]
        rest: Vec<RelativeWirePath>,
        #[serde(deserialize_with = "super::directory_chain::decode_members")]
        items: Vec<super::directory_chain::FinalizeChainMember>,
    },
}

impl WireMutationAction {
    fn validate(&self) -> Result<()> {
        match self {
            Self::ReplaceSymlink { modified, .. } => validate_modified(*modified),
            Self::VerifyPublication { kind, .. } => validate_verified_kind(*kind),
            Self::PrepareExistingDirectory { access, .. } if access.source_mode > 0o7777 => Err(
                ProtocolError::InvalidMessage("invalid directory access mode"),
            ),
            _ => Ok(()),
        }
    }
}

impl WireMutation {
    pub const fn create_directory(path: RelativeWirePath) -> Self {
        Self::create_directory_with_access(path, false)
    }

    pub(crate) const fn create_directory_with_access(
        path: RelativeWirePath,
        private: bool,
    ) -> Self {
        Self {
            action: WireMutationAction::CreateDirectory { private },
            path,
        }
    }

    pub(crate) fn directory_page(
        path: RelativeWirePath,
        rest: Vec<RelativeWirePath>,
        timestamps: Option<Vec<super::directory_chain::FinalizeChainMember>>,
    ) -> Self {
        let action = match timestamps {
            None => WireMutationAction::CreateSiblings { rest },
            Some(items) => WireMutationAction::FinalizeSiblings { rest, items },
        };
        Self { action, path }
    }

    pub(crate) const fn create_directory_chain(
        path: RelativeWirePath,
        last: RelativeWirePath,
    ) -> Self {
        Self {
            action: WireMutationAction::CreateDirectoryChain { last },
            path,
        }
    }

    pub(crate) fn finalize_directory_chain(
        path: RelativeWirePath,
        deepest: RelativeWirePath,
        items: Vec<super::directory_chain::FinalizeChainMember>,
    ) -> Self {
        Self {
            action: WireMutationAction::FinalizeDirectoryChain { deepest, items },
            path,
        }
    }

    fn validate(&self) -> Result<()> {
        use super::directory_chain::{MAX_CHAIN_PATH_BYTES, MAX_DIRECTORY_CHAIN};
        if let WireMutationAction::CreateSiblings { rest }
        | WireMutationAction::FinalizeSiblings { rest, .. } = &self.action
        {
            let mut seen = std::collections::HashSet::new();
            if !(1..MAX_DIRECTORY_CHAIN).contains(&rest.len())
                || std::iter::once(&self.path).chain(rest).any(|path| {
                    path.component_count() != 1
                        || path.as_encoded().len() > MAX_CHAIN_PATH_BYTES
                        || !seen.insert(path.as_encoded())
                })
            {
                return Err(ProtocolError::InvalidMessage("invalid directory siblings"));
            }
            if let WireMutationAction::FinalizeSiblings { items, .. } = &self.action {
                if items.len() != rest.len() + 1
                    || items
                        .iter()
                        .any(|item| item.modified.to_system_time().is_none())
                {
                    return Err(ProtocolError::InvalidMessage("invalid sibling timestamps"));
                }
            }
        }
        let endpoint = match &self.action {
            WireMutationAction::CreateDirectoryChain { last } => Some(last),
            WireMutationAction::FinalizeDirectoryChain { deepest, items } => {
                if !(2..=MAX_DIRECTORY_CHAIN).contains(&items.len())
                    || items
                        .iter()
                        .any(|item| item.modified.to_system_time().is_none())
                {
                    return Err(ProtocolError::InvalidMessage(
                        "invalid finalizer chain items",
                    ));
                }
                Some(deepest)
            }
            _ => None,
        };
        if endpoint.is_some_and(|endpoint| {
            self.path.as_encoded().len() > MAX_CHAIN_PATH_BYTES
                || endpoint.as_encoded().len() > MAX_CHAIN_PATH_BYTES
        }) {
            return Err(ProtocolError::InvalidMessage(
                "directory chain path exceeds its byte bound",
            ));
        }
        self.action.validate()
    }

    pub(crate) const fn prepare_existing_directory(
        path: RelativeWirePath,
        expected: [u8; 32],
        access: DirectoryAccess,
    ) -> Self {
        Self {
            action: WireMutationAction::PrepareExistingDirectory { expected, access },
            path,
        }
    }

    pub fn replace_symlink(
        path: RelativeWirePath,
        target: WirePath,
        expected_identity: Option<[u8; 32]>,
        modified: Option<(i64, u32)>,
    ) -> Result<Self> {
        validate_modified(modified)?;
        Ok(Self {
            action: WireMutationAction::ReplaceSymlink {
                expected_identity,
                modified,
                target,
            },
            path,
        })
    }

    pub const fn remove_file_like(
        path: RelativeWirePath,
        expected_identity: Option<[u8; 32]>,
    ) -> Self {
        Self {
            action: WireMutationAction::RemoveFileLike { expected_identity },
            path,
        }
    }

    pub const fn remove_directory(
        path: RelativeWirePath,
        expected_identity: Option<[u8; 32]>,
    ) -> Self {
        Self {
            action: WireMutationAction::RemoveDirectory { expected_identity },
            path,
        }
    }

    pub fn copy_file(
        source: RelativeWirePath,
        path: RelativeWirePath,
        expected_source_identity: [u8; 32],
    ) -> Self {
        Self {
            action: WireMutationAction::CopyFile {
                expected_source_identity,
                source,
            },
            path,
        }
    }

    pub fn verify_publication(
        path: RelativeWirePath,
        identity: [u8; 32],
        kind: WireEntryKind,
    ) -> Result<Self> {
        validate_verified_kind(kind)?;
        Ok(Self {
            action: WireMutationAction::VerifyPublication { kind, identity },
            path,
        })
    }

    pub(crate) const fn respell_file(
        old: RelativeWirePath,
        path: RelativeWirePath,
        expected: [u8; 32],
    ) -> Self {
        Self {
            action: WireMutationAction::RespellFile { old, expected },
            path,
        }
    }

    pub(crate) const fn is_respelling(&self) -> bool {
        matches!(self.action, WireMutationAction::RespellFile { .. })
    }

    pub fn copy_source(&self) -> Option<&RelativeWirePath> {
        match &self.action {
            WireMutationAction::CopyFile { source, .. } => Some(source),
            _ => None,
        }
    }

    pub(crate) fn into_parts(self) -> (RelativeWirePath, WireMutationAction) {
        (self.path, self.action)
    }

    pub fn encode(&self) -> Result<Bytes> {
        self.validate()?;
        encode_control(self, MAX_MUTATION_CONTROL_BYTES)
    }

    pub fn decode(payload: &[u8]) -> Result<Self> {
        let mutation: Self = decode_control(payload, MAX_MUTATION_CONTROL_BYTES)?;
        mutation.validate()?;
        Ok(mutation)
    }
}

/// Actual mutation results, not SOURCE grants or all-work completion receipts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum WireMutationResult {
    DirectoryPrepared([u8; 32]),
    Published {
        kind: WireEntryKind,
        identity: [u8; 32],
    },
    Removed(RemovalOutcome),
    Copied,
    Verified {
        binding: [u8; 32],
    },
    Respelled,
}

impl WireMutationResult {
    pub fn encode(self) -> Result<Bytes> {
        encode_control(&self, MAX_MUTATION_RESULT_BYTES)
    }
    pub fn decode(payload: &[u8]) -> Result<Self> {
        decode_control(payload, MAX_MUTATION_RESULT_BYTES)
    }
}

fn validate_modified(modified: Option<(i64, u32)>) -> Result<()> {
    if modified.is_some_and(|(_, nanos)| nanos >= 1_000_000_000) {
        return Err(ProtocolError::InvalidField {
            field: "modified_nanoseconds",
            reason: "nanoseconds must be less than one second",
        });
    }
    Ok(())
}

fn deserialize_modified<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<Option<(i64, u32)>, D::Error> {
    let modified = Option::<(i64, u32)>::deserialize(deserializer)?;
    validate_modified(modified).map_err(serde::de::Error::custom)?;
    Ok(modified)
}

fn validate_verified_kind(kind: WireEntryKind) -> Result<()> {
    if kind == WireEntryKind::Directory {
        return Err(ProtocolError::InvalidMessage(
            "publication verification requires a file or symlink",
        ));
    }
    Ok(())
}

fn deserialize_verified_kind<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<WireEntryKind, D::Error> {
    let kind = WireEntryKind::deserialize(deserializer)?;
    validate_verified_kind(kind).map_err(serde::de::Error::custom)?;
    Ok(kind)
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn directory_preparation_is_explicit_and_checks_the_access_mode() {
        let request = |mode| {
            WireMutation::prepare_existing_directory(
                path(),
                [4; 32],
                DirectoryAccess {
                    source_mode: mode,
                    allow_narrow: false,
                    source_acl: None,
                },
            )
        };
        for mutation in [
            WireMutation::create_directory_with_access(path(), true),
            request(0o7777),
        ] {
            let encoded = mutation.encode().unwrap();
            assert_eq!(WireMutation::decode(&encoded).unwrap(), mutation);
        }
        let invalid = request(0o10000);
        assert!(invalid.encode().is_err());
        let encoded = encode_control(&invalid, MAX_MUTATION_CONTROL_BYTES).unwrap();
        assert!(WireMutation::decode(&encoded).is_err());
    }

    fn path() -> RelativeWirePath {
        RelativeWirePath::from_components([b"dir".as_slice(), b"entry".as_slice()]).unwrap()
    }

    #[test]
    fn directory_pages_validate_the_entire_group_before_dispatch() {
        use super::super::directory_chain::{FinalizeChainMember, MAX_DIRECTORY_CHAIN};
        let name =
            |i: usize| RelativeWirePath::from_components([format!("d{i}").as_bytes()]).unwrap();
        let timestamp = FinalizeChainMember {
            identity: [1; 32],
            modified: crate::engine::domain::Timestamp::UNIX_EPOCH,
        };
        for items in [None, Some(vec![timestamp; MAX_DIRECTORY_CHAIN])] {
            let request = WireMutation::directory_page(
                name(0),
                (1..MAX_DIRECTORY_CHAIN).map(name).collect(),
                items,
            );
            let bytes = request.encode().unwrap();
            assert_eq!(WireMutation::decode(&bytes).unwrap(), request);
            assert!(WireMutation::decode(&bytes[..bytes.len() - 1]).is_err());
        }
        let nested = RelativeWirePath::from_components([b"a", b"b"]).unwrap();
        for request in [
            WireMutation::directory_page(name(0), vec![], None),
            WireMutation::directory_page(name(0), vec![name(1), name(0)], None),
            WireMutation::directory_page(name(0), vec![nested], None),
            WireMutation::directory_page(
                name(0),
                (1..=MAX_DIRECTORY_CHAIN).map(name).collect(),
                None,
            ),
            WireMutation::directory_page(name(0), vec![name(1)], Some(vec![timestamp; 3])),
        ] {
            assert!(request.encode().is_err());
            assert!(WireMutation::decode(&postcard::to_allocvec(&request).unwrap()).is_err());
        }
    }

    #[test]
    fn mutation_matches_independent_typed_action_and_path() {
        let path = RelativeWirePath::from_components([b"f\xff".as_slice()]).unwrap();
        let payload = postcard::to_allocvec(&(0_u32, false, path.as_encoded())).unwrap();
        assert_eq!(
            WireMutation::decode(&payload).unwrap(),
            WireMutation::create_directory(path)
        );
    }

    #[test]
    fn mutation_round_trips_all_kinds() {
        let target = WirePath::new(Bytes::from_static(b"../target")).unwrap();
        let backup_dir = RelativeWirePath::from_components([b"backup".as_slice()]).unwrap();
        let mutations = [
            WireMutation::create_directory(path()),
            WireMutation::replace_symlink(path(), target.clone(), None, None).unwrap(),
            WireMutation::replace_symlink(path(), target, Some([9; 32]), Some((-10, 123))).unwrap(),
            WireMutation::remove_file_like(path(), None),
            WireMutation::remove_file_like(path(), Some([7; 32])),
            WireMutation::remove_directory(path(), None),
            WireMutation::remove_directory(path(), Some([8; 32])),
            WireMutation::copy_file(path(), backup_dir, [7; 32]),
            WireMutation::verify_publication(path(), [4; 32], WireEntryKind::Symlink).unwrap(),
        ];
        for mutation in mutations {
            assert_eq!(
                WireMutation::decode(&mutation.encode().unwrap()).unwrap(),
                mutation
            );
        }
    }

    #[test]
    fn decoder_rejects_unknown_actions_truncation_and_trailing_data() {
        for mutation in [
            WireMutation::create_directory(path()),
            WireMutation::replace_symlink(
                path(),
                WirePath::new(Bytes::from_static(b"target")).unwrap(),
                Some([9; 32]),
                Some((-10, 123)),
            )
            .unwrap(),
            WireMutation::remove_file_like(path(), Some([7; 32])),
            WireMutation::remove_directory(path(), None),
            WireMutation::copy_file(path(), path(), [7; 32]),
            WireMutation::verify_publication(path(), [4; 32], WireEntryKind::Symlink).unwrap(),
            WireMutation::respell_file(path(), path(), [7; 32]),
        ] {
            let encoded = mutation.encode().unwrap();
            for end in 0..encoded.len() {
                assert!(WireMutation::decode(&encoded[..end]).is_err());
            }
            let mut trailing = encoded.to_vec();
            trailing.push(0);
            assert!(WireMutation::decode(&trailing).is_err());
            assert_eq!(
                postcard::from_bytes::<WireMutation>(&encoded).unwrap(),
                mutation
            );
        }
        for tag in 8_u32..=255 {
            let payload = postcard::to_allocvec(&tag).unwrap();
            assert!(WireMutation::decode(&payload).is_err());
            assert!(postcard::from_bytes::<WireMutation>(&payload).is_err());
        }
        let nanos =
            postcard::to_allocvec(&(1_u32, None::<[u8; 32]>, Some((0_i64, 1_000_000_000_u32))))
                .unwrap();
        assert!(WireMutation::decode(&nanos).is_err());
        assert_eq!(
            postcard::from_bytes::<WireMutation>(&nanos).unwrap_err(),
            postcard::Error::SerdeDeCustom
        );
        let directory = postcard::to_allocvec(&(5_u32, 1_u32)).unwrap();
        assert_eq!(
            postcard::from_bytes::<WireMutation>(&directory).unwrap_err(),
            postcard::Error::SerdeDeCustom
        );
        assert!(
            WireMutation::verify_publication(path(), [0; 32], WireEntryKind::Directory).is_err()
        );
        assert!(WireMutation::replace_symlink(
            path(),
            WirePath::new(Bytes::new()).unwrap(),
            None,
            Some((0, 1_000_000_000))
        )
        .is_err());
        for tag in 2_u8..=255 {
            for payload in [
                postcard::to_allocvec(&(
                    1_u32,
                    tag,
                    [0_u8; 32],
                    None::<(i64, u32)>,
                    b"target".as_slice(),
                    path().as_encoded(),
                ))
                .unwrap(),
                postcard::to_allocvec(&(
                    1_u32,
                    None::<[u8; 32]>,
                    tag,
                    (0_i64, 0_u32),
                    b"target".as_slice(),
                    path().as_encoded(),
                ))
                .unwrap(),
                postcard::to_allocvec(&(2_u32, tag, [0_u8; 32], path().as_encoded())).unwrap(),
                postcard::to_allocvec(&(3_u32, tag, [0_u8; 32], path().as_encoded())).unwrap(),
            ] {
                assert!(WireMutation::decode(&payload).is_err());
                assert!(postcard::from_bytes::<WireMutation>(&payload).is_err());
            }
        }
    }

    #[test]
    fn mutation_results_match_independent_typed_variants_and_exact_payloads() {
        for (result, bytes) in [
            (
                WireMutationResult::DirectoryPrepared([7; 32]),
                postcard::to_allocvec(&(0_u32, [7_u8; 32])).unwrap(),
            ),
            (
                WireMutationResult::Published {
                    kind: WireEntryKind::Symlink,
                    identity: [8; 32],
                },
                postcard::to_allocvec(&(1_u32, 2_u32, [8_u8; 32])).unwrap(),
            ),
            (
                WireMutationResult::Removed(RemovalOutcome::Removed),
                vec![2, 0],
            ),
            (
                WireMutationResult::Removed(RemovalOutcome::AlreadyAbsent),
                vec![2, 1],
            ),
            (
                WireMutationResult::Removed(RemovalOutcome::RetainedNonempty),
                vec![2, 2],
            ),
            (WireMutationResult::Copied, vec![3]),
            (
                WireMutationResult::Verified { binding: [9; 32] },
                postcard::to_allocvec(&(4_u32, [9_u8; 32])).unwrap(),
            ),
            (WireMutationResult::Respelled, vec![5]),
        ] {
            assert_eq!(result.encode().unwrap().as_ref(), bytes);
            assert_eq!(WireMutationResult::decode(&bytes).unwrap(), result);
            assert_eq!(
                postcard::from_bytes::<WireMutationResult>(&bytes).unwrap(),
                result
            );
            for end in 0..bytes.len() {
                assert!(WireMutationResult::decode(&bytes[..end]).is_err());
            }
            let mut trailing = bytes;
            trailing.push(0);
            assert!(WireMutationResult::decode(&trailing).is_err());
        }
        for tag in 6_u32..=255 {
            assert!(WireMutationResult::decode(&postcard::to_allocvec(&tag).unwrap()).is_err());
        }
        for tag in 3_u32..=255 {
            for bytes in [
                postcard::to_allocvec(&(2_u32, tag)).unwrap(),
                postcard::to_allocvec(&(1_u32, tag, [0_u8; 32])).unwrap(),
            ] {
                assert!(WireMutationResult::decode(&bytes).is_err());
                assert!(postcard::from_bytes::<WireMutationResult>(&bytes).is_err());
            }
        }
    }

    #[test]
    fn independent_actions_preserve_both_paths_and_optional_observations() {
        let path = path();
        let source = RelativeWirePath::from_components([b"old\xff".as_slice()]).unwrap();
        let target = WirePath::new(Bytes::from_static(b"../target\xff")).unwrap();
        for (mutation, bytes) in [
            (
                WireMutation::create_directory(path.clone()),
                postcard::to_allocvec(&(0_u32, false, path.as_encoded())).unwrap(),
            ),
            (
                WireMutation::replace_symlink(path.clone(), target.clone(), None, None).unwrap(),
                postcard::to_allocvec(&(
                    1_u32,
                    None::<[u8; 32]>,
                    None::<(i64, u32)>,
                    target.as_bytes(),
                    path.as_encoded(),
                ))
                .unwrap(),
            ),
            (
                WireMutation::replace_symlink(
                    path.clone(),
                    target.clone(),
                    Some([7; 32]),
                    Some((-1, 0)),
                )
                .unwrap(),
                postcard::to_allocvec(&(
                    1_u32,
                    Some([7_u8; 32]),
                    Some((-1_i64, 0_u32)),
                    target.as_bytes(),
                    path.as_encoded(),
                ))
                .unwrap(),
            ),
            (
                WireMutation::remove_file_like(path.clone(), None),
                postcard::to_allocvec(&(2_u32, None::<[u8; 32]>, path.as_encoded())).unwrap(),
            ),
            (
                WireMutation::remove_file_like(path.clone(), Some([7; 32])),
                postcard::to_allocvec(&(2_u32, Some([7_u8; 32]), path.as_encoded())).unwrap(),
            ),
            (
                WireMutation::remove_directory(path.clone(), None),
                postcard::to_allocvec(&(3_u32, None::<[u8; 32]>, path.as_encoded())).unwrap(),
            ),
            (
                WireMutation::remove_directory(path.clone(), Some([8; 32])),
                postcard::to_allocvec(&(3_u32, Some([8_u8; 32]), path.as_encoded())).unwrap(),
            ),
            (
                WireMutation::copy_file(source.clone(), path.clone(), [9; 32]),
                postcard::to_allocvec(&(4_u32, [9_u8; 32], source.as_encoded(), path.as_encoded()))
                    .unwrap(),
            ),
            (
                WireMutation::verify_publication(path.clone(), [4; 32], WireEntryKind::File)
                    .unwrap(),
                postcard::to_allocvec(&(5_u32, 0_u32, [4_u8; 32], path.as_encoded())).unwrap(),
            ),
            (
                WireMutation::verify_publication(path.clone(), [5; 32], WireEntryKind::Symlink)
                    .unwrap(),
                postcard::to_allocvec(&(5_u32, 2_u32, [5_u8; 32], path.as_encoded())).unwrap(),
            ),
        ] {
            assert_eq!(mutation.encode().unwrap().as_ref(), bytes);
            assert_eq!(WireMutation::decode(&bytes).unwrap(), mutation);
            assert_eq!(
                postcard::from_bytes::<WireMutation>(&bytes).unwrap(),
                mutation
            );
        }
        // Empty targets remain opaque wire values; native interpretation owns
        // whether the platform can create such a link.
        let empty =
            WireMutation::replace_symlink(path, WirePath::new(Bytes::new()).unwrap(), None, None)
                .unwrap();
        assert_eq!(
            WireMutation::decode(&empty.encode().unwrap()).unwrap(),
            empty
        );
    }

    #[test]
    fn exact_mutation_and_result_budgets_admit_the_largest_valid_shapes() {
        let maximum = RelativeWirePath::from_components([
            vec![255; 65_535],
            vec![0; MAX_WIRE_PATH_BYTES - 65_535 - 6],
        ])
        .unwrap();
        let symlink = WireMutation::replace_symlink(
            maximum.clone(),
            WirePath::new(vec![255; MAX_WIRE_PATH_BYTES]).unwrap(),
            Some([255; 32]),
            Some((i64::MIN, 999_999_999)),
        )
        .unwrap();
        let bytes = symlink.encode().unwrap();
        assert_eq!(bytes.len(), MAX_MUTATION_CONTROL_BYTES);
        assert_eq!(WireMutation::decode(&bytes).unwrap(), symlink);
        for mutation in [
            WireMutation::copy_file(maximum.clone(), maximum.clone(), [255; 32]),
            WireMutation::respell_file(maximum.clone(), maximum, [255; 32]),
        ] {
            let bytes = mutation.encode().unwrap();
            assert_eq!(bytes.len(), 2 * MAX_WIRE_PATH_BYTES + 39);
            assert_eq!(WireMutation::decode(&bytes).unwrap(), mutation);
        }
        let result = WireMutationResult::Published {
            kind: WireEntryKind::Symlink,
            identity: [255; 32],
        };
        let bytes = result.encode().unwrap();
        assert_eq!(bytes.len(), MAX_MUTATION_RESULT_BYTES);
        assert_eq!(WireMutationResult::decode(&bytes).unwrap(), result);
        assert!(matches!(
            WireMutation::decode(&vec![255; MAX_MUTATION_CONTROL_BYTES + 1]),
            Err(ProtocolError::PayloadTooLarge { .. })
        ));
        assert!(matches!(
            WireMutationResult::decode(&[255; MAX_MUTATION_RESULT_BYTES + 1]),
            Err(ProtocolError::PayloadTooLarge { .. })
        ));
    }

    #[test]
    fn path_and_target_field_bounds_precede_ownership_even_within_aggregate_budget() {
        let mut oversized = Vec::new();
        oversized.extend_from_slice(&2_u16.to_be_bytes());
        for component in [vec![255; 65_535], vec![0; MAX_WIRE_PATH_BYTES - 65_535 - 5]] {
            oversized.extend_from_slice(&u16::try_from(component.len()).unwrap().to_be_bytes());
            oversized.extend_from_slice(&component);
        }
        assert_eq!(oversized.len(), MAX_WIRE_PATH_BYTES + 1);
        for raw in [
            vec![0, 0],
            vec![0, 1, 0, 0],
            vec![0, 1, 0, 2, b'x'],
            oversized,
        ] {
            for bytes in [
                postcard::to_allocvec(&(0_u32, false, raw.as_slice())).unwrap(),
                postcard::to_allocvec(&(4_u32, [0_u8; 32], raw.as_slice(), path().as_encoded()))
                    .unwrap(),
                postcard::to_allocvec(&(4_u32, [0_u8; 32], path().as_encoded(), raw.as_slice()))
                    .unwrap(),
            ] {
                assert!(bytes.len() <= MAX_MUTATION_CONTROL_BYTES);
                assert!(WireMutation::decode(&bytes).is_err());
                assert_eq!(
                    postcard::from_bytes::<WireMutation>(&bytes).unwrap_err(),
                    postcard::Error::SerdeDeCustom
                );
            }
        }
        let target = vec![0; MAX_WIRE_PATH_BYTES + 1];
        let bytes = postcard::to_allocvec(&(
            1_u32,
            None::<[u8; 32]>,
            None::<(i64, u32)>,
            target.as_slice(),
            path().as_encoded(),
        ))
        .unwrap();
        assert!(bytes.len() <= MAX_MUTATION_CONTROL_BYTES);
        assert!(WireMutation::decode(&bytes).is_err());
        assert_eq!(
            postcard::from_bytes::<WireMutation>(&bytes).unwrap_err(),
            postcard::Error::SerdeDeCustom
        );
        for mut prefix in [
            postcard::to_allocvec(&(0_u32, false)).unwrap(),
            postcard::to_allocvec(&(1_u32, None::<[u8; 32]>, None::<(i64, u32)>)).unwrap(),
            postcard::to_allocvec(&(4_u32, [0_u8; 32])).unwrap(),
        ] {
            prefix.extend(postcard::to_allocvec(&usize::MAX).unwrap());
            assert!(WireMutation::decode(&prefix).is_err());
        }
        let invalid = WireMutation {
            path: path(),
            action: WireMutationAction::ReplaceSymlink {
                target: WirePath::new(Bytes::new()).unwrap(),
                expected_identity: None,
                modified: Some((0, 1_000_000_000)),
            },
        };
        assert!(invalid.encode().is_err());
        let invalid = WireMutation {
            path: path(),
            action: WireMutationAction::VerifyPublication {
                kind: WireEntryKind::Directory,
                identity: [0; 32],
            },
        };
        assert!(invalid.encode().is_err());
    }

    proptest! {
        #[test]
        fn mutation_scalar_and_native_path_values_round_trip(
            identity in prop::option::of(any::<[u8;32]>()),
            modified in prop::option::of((any::<i64>(),0_u32..1_000_000_000)),
            components in prop::collection::vec(prop::collection::vec(any::<u8>(),1..64),1..8),
            target in prop::collection::vec(any::<u8>(),0..1024),
            choice in 0_u8..6,
        ) {
            let path = RelativeWirePath::from_components(components).unwrap();
            let mutation = match choice {
                0=>WireMutation::create_directory(path),
                1=>WireMutation::replace_symlink(path,WirePath::new(target).unwrap(),identity,modified).unwrap(),
                2=>WireMutation::remove_file_like(path,identity),
                3=>WireMutation::remove_directory(path,identity),
                4=>WireMutation::copy_file(path, self::path(),identity.unwrap_or([0;32])),
                _=>WireMutation::verify_publication(path,identity.unwrap_or([0;32]),WireEntryKind::File).unwrap(),
            };
            let bytes = mutation.encode().unwrap();
            prop_assert_eq!(WireMutation::decode(&bytes).unwrap(),mutation.clone());
            prop_assert_eq!(postcard::from_bytes::<WireMutation>(&bytes).unwrap(),mutation);
        }

        #[test]
        fn respell_mutation_matches_v5_tag_and_round_trips(
            old in prop::collection::vec(any::<u8>(), 1..1024),
            desired in prop::collection::vec(any::<u8>(), 1..1024),
            expected in any::<[u8; 32]>(),
        ) {
            let old = RelativeWirePath::from_components([old]).unwrap();
            let desired = RelativeWirePath::from_components([desired]).unwrap();
            let bytes = postcard::to_allocvec(&(7_u32, old.as_encoded(), expected, desired.as_encoded())).unwrap();
            let mutation = WireMutation::respell_file(old, desired, expected);
            let encoded = mutation.encode().unwrap();
            prop_assert_eq!(encoded.as_ref(), bytes.as_slice());
            prop_assert_eq!(WireMutation::decode(&bytes).unwrap(), mutation);
        }

        #[test]
        fn arbitrary_mutation_payloads_never_panic(payload in prop::collection::vec(any::<u8>(), 0..4096)) {
            let _ = WireMutation::decode(&payload);
            let _ = WireMutationResult::decode(&payload);
        }
    }
}
