//! Protocol admission narrows a held parent FD to the operator-selected leaf.
//! Private staging and explicit backup destinations remain handler-owned effects.
use crate::protocol::{
    AcquireRoot, Frame, FrameKind, PlatformOs, ProtocolError, RelativeWirePath, ResolvedOperand,
    WireDirectoryMetadata, WireFileBegin, WireFileFetchRequest, WireHashRequest, WireMetadata,
    WireMutation, WirePath, WireScanRequest, WireScanScope, WireSignatureRequest,
    WireSourceMetadataRead, DIRECTORY_FINALIZE,
};
use crate::remote::path::{
    decode_relative_path, encode_relative_path, ensure_compatible_path_encoding, RemotePathError,
};

#[derive(Debug)]
pub enum RequestedScope {
    Tree,
    Entry(WirePath),
    Path(RelativeWirePath),
}

#[derive(Debug, thiserror::Error)]
pub enum ScopeError {
    #[error("selected operand scope mismatch for {kind:?}: selected {selected:?}, requested {requested:?}")]
    ScopeMismatch {
        kind: FrameKind,
        selected: WirePath,
        requested: RequestedScope,
    },
    #[error(transparent)]
    Protocol(#[from] ProtocolError),
    #[error(transparent)]
    Path(#[from] RemotePathError),
    #[error(transparent)]
    Operand(#[from] crate::remote::RemoteError),
}

pub(crate) fn authorize(
    resolved: &ResolvedOperand,
    frame: &Frame,
    peer: PlatformOs,
) -> Result<(), ScopeError> {
    let ResolvedOperand::Entry { name } = resolved else {
        return Ok(());
    };
    ensure_compatible_path_encoding(peer)?;
    let selected = crate::remote::operand::decode_name(name.clone())?;
    let selected_wire = encode_relative_path(selected.as_path())?;
    let mismatch = |requested| ScopeError::ScopeMismatch {
        kind: frame.kind(),
        selected: name.clone(),
        requested,
    };
    let require_selected = |path: RelativeWirePath| {
        // Compare canonical wire components, not Path::components(), which can
        // erase spellings such as chosen/. within a malicious native component.
        if path == selected_wire {
            Ok(())
        } else {
            Err(mismatch(RequestedScope::Path(path)))
        }
    };
    let payload = frame.payload();
    let path = match frame.kind() {
        FrameKind::ScanRequest => {
            return match WireScanRequest::decode(payload)?.scope {
                WireScanScope::Entry(requested) if requested == *name => Ok(()),
                WireScanScope::Entry(requested) => Err(mismatch(RequestedScope::Entry(requested))),
                WireScanScope::Tree | WireScanScope::ProfiledTree => {
                    Err(mismatch(RequestedScope::Tree))
                }
            };
        }
        FrameKind::NamespaceRequest => {
            return match crate::protocol::WireNamespaceRequest::decode(payload)? {
                crate::protocol::WireNamespaceRequest::QualifyUniform(_)
                | crate::protocol::WireNamespaceRequest::QualifyParents(_)
                | crate::protocol::WireNamespaceRequest::QualifyNewParents(_)
                | crate::protocol::WireNamespaceRequest::CheckCopiedRootCreate
                | crate::protocol::WireNamespaceRequest::LookupSpelling(_)
                | crate::protocol::WireNamespaceRequest::ProveSpelling { .. } => {
                    Err(mismatch(RequestedScope::Tree))
                }
                // COPY backup destinations already have explicit root-confined
                // authority. Parent profiles grant no sibling SOURCE data,
                // metadata-setter or removal access.
                crate::protocol::WireNamespaceRequest::QualifyBackup(_)
                | crate::protocol::WireNamespaceRequest::ValidateBackupAddress(_)
                | crate::protocol::WireNamespaceRequest::Begin
                | crate::protocol::WireNamespaceRequest::Seal
                | crate::protocol::WireNamespaceRequest::Qualify(
                    crate::protocol::WireNamespaceParent::Root,
                ) => Ok(()),
                crate::protocol::WireNamespaceRequest::CheckParentsWrite(paths)
                | crate::protocol::WireNamespaceRequest::SealWithWrites(paths) => {
                    paths.into_iter().try_for_each(require_selected)
                }
                crate::protocol::WireNamespaceRequest::BackupInputSize(path, _) => {
                    require_selected(path)
                }
                crate::protocol::WireNamespaceRequest::Qualify(
                    crate::protocol::WireNamespaceParent::Directory(path),
                ) => Err(mismatch(RequestedScope::Path(path))),
            };
        }
        FrameKind::AcquireRoot => AcquireRoot::decode(payload)?.create,
        FrameKind::SourceIgnoreRequest => {
            crate::protocol::WireSourceIgnoreRequest::decode(payload)?.path
        }
        FrameKind::HashRequest => WireHashRequest::decode(payload)?.path,
        FrameKind::SignatureRequest => WireSignatureRequest::decode(payload)?.path,
        FrameKind::FetchPage | FrameKind::FetchDirectoryPage | FrameKind::PublishPage => {
            return Err(mismatch(RequestedScope::Tree))
        }
        FrameKind::FileFetchRequest => WireFileFetchRequest::decode(payload)?.path,
        FrameKind::DeltaFetchRequest => {
            crate::protocol::WireDeltaFetchRequest::decode(payload)?
                .source
                .path
        }
        FrameKind::FileBegin => WireFileBegin::decode(payload)?.path,
        FrameKind::GroupOpen => crate::protocol::WireGroupOpen::decode(payload)?.file.path,
        FrameKind::GroupMember => crate::protocol::WireGroupMember::decode(payload)?.path,
        FrameKind::Metadata => match payload.first() {
            Some(&DIRECTORY_FINALIZE) => WireDirectoryMetadata::decode(payload)?.path,
            Some(&crate::protocol::LINK_CAPTURE) => {
                crate::protocol::WireLinkCapture::decode(payload)?.path
            }
            Some(&crate::protocol::METADATA_CAPTURE) => {
                crate::protocol::WireMetadataCapture::decode(payload)?.path
            }
            _ => WireMetadata::decode(payload)?.path,
        },
        FrameKind::Mutation => {
            let mutation = WireMutation::decode(payload)?;
            if mutation.is_respelling() {
                return Err(mismatch(RequestedScope::Tree));
            }
            if let Some(source) = mutation.copy_source() {
                require_selected(source.clone())?;
                // Backups may write a separate root-confined slot, never the
                // selected leaf itself (including normalized aliases).
                if decode_relative_path(mutation.path.clone(), peer)? == selected {
                    return Err(mismatch(RequestedScope::Path(mutation.path)));
                }
                return Ok(());
            }
            mutation.path
        }
        FrameKind::XattrRequest | FrameKind::AclRequest | FrameKind::BsdFlagsRequest => {
            WireSourceMetadataRead::decode(payload)?.path().clone()
        }
        // Direction/opener validation runs before scope admission.
        _ => return Err(ProtocolError::InvalidMessage("unsupported scoped opener").into()),
    };
    require_selected(path)
}
