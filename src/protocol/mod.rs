mod acl;
mod bsdflags;
mod codec;
pub(crate) mod copied_root;
mod directory;
pub use directory::{WireDirectoryMetadata, WireDirectoryPreservation, DIRECTORY_FINALIZE};
mod entry;
mod fetch;
pub(crate) mod fetch_page;
mod file_metadata;
mod frame;
mod group;
mod handshake;
mod hash;
mod link_capture;
mod metadata;
pub(crate) use link_capture::{WireLinkCapture, WireLinkCaptureResult, LINK_CAPTURE};
mod metadata_capture;
pub(crate) use metadata_capture::{
    WireMetadataCapture, WireMetadataCaptureResult, WireMetadataKind, METADATA_CAPTURE,
};
pub(crate) mod directory_chain;
mod mutation;
mod namespace;
mod path;
pub(crate) mod scan;
mod session;
mod signature;
mod source_ignore;
mod source_metadata;
mod transfer;
mod xattr;

pub use acl::{WireAcl, WireAclResult, MAX_ACL_TEXT_BYTES};
pub use bsdflags::WireBsdFlagsResult;
pub use entry::{WireEntry, WireEntryKind};
pub use fetch::{WireDeltaFetchRequest, WireFetchCompression, WireFileFetchRequest};
pub use file_metadata::WireFileMetadata;
pub use frame::{
    read_frame, read_frame_or_eof, write_frame, Frame, FrameFlags, FrameKind, ReadFrame, StreamId,
    MAX_FRAME_PAYLOAD,
};
pub(crate) use frame::{read_frame_header, FrameHeader};
pub use group::{
    WireGroupMember, WireGroupOpen, WireGroupResult, WireGroupRole, WireGroupSeal, WireGroupStep,
};
pub use handshake::{
    negotiate_version, CapabilitySet, ClientHello, Platform, PlatformArch, PlatformOs,
    ProtocolVersion, ServerHello, VersionRange, PROTOCOL_V5, SUPPORTED_VERSIONS,
};
pub use hash::{WireHashRequest, WireHashResult, HASH_DIGEST_LEN, HASH_IDENTITY_LEN};
pub use metadata::{WireMetadata, WireMetadataTarget};
pub use mutation::WireMutation;
pub(crate) use mutation::{WireMutationAction, WireMutationResult};
#[cfg(test)]
pub(crate) use namespace::test_mount;
pub use namespace::{
    NameFolding, WireMountCapabilities, WireMountClass, WireNamespaceParent, WireNamespaceRequest,
    WireNamespaceResult, WireNamespaceSemantics, WireParentProfile,
};
pub(crate) use namespace::{MAX_NAMESPACE_PARENTS, MAX_NAMESPACE_PARENT_BYTES};
pub use path::{
    RelativeWirePath, WirePath, MAX_WIRE_COMPONENTS, MAX_WIRE_COMPONENT_BYTES, MAX_WIRE_PATH_BYTES,
};
pub use scan::{PrunedEntry, SpecialEntry, SpecialKind, WireScanRequest, WireScanScope};
mod acquire;
pub use acquire::AcquireRoot;
mod operand;
pub use operand::{OperandRequest, ResolvedOperand, SourceShape};
pub(crate) use session::MAX_SIGNATURE_UPLOAD_CREDIT;
pub use session::{Operation, PreservationRequest, SessionIntent, SessionOpen, SessionReady};
pub use signature::{
    SignatureBatch, SignatureBlockSize, WireSignatureEnd, WireSignatureRequest,
    MAX_SIGNATURE_BATCH_BYTES, MAX_SIGNATURE_BLOCK_SIZE, MIN_SIGNATURE_BLOCK_SIZE,
    SIGNATURE_RECORD_BYTES, STRONG_SIGNATURE_LEN,
};
pub use source_ignore::{WireSourceIgnoreRequest, WireSourceIgnoreResult};
pub use source_metadata::WireSourceMetadataRead;
pub use transfer::{
    WireData, WireDeltaCopy, WireFileAck, WireFileBasis, WireFileBegin, WireFileEnd,
    MAX_DELTA_COPY_SIZE, MAX_TRANSFER_DATA_SIZE, TRANSFER_BASIS_IDENTITY_LEN, TRANSFER_DIGEST_LEN,
};
pub use xattr::{
    WireXattr, WireXattrResult, MAX_XATTR_ENTRIES, MAX_XATTR_NAME_BYTES, MAX_XATTR_TOTAL_BYTES,
};

#[derive(Debug, thiserror::Error)]
pub enum ProtocolError {
    #[error("protocol I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("clean end of stream at a frame boundary")]
    CleanEof,

    #[error("frame payload is too large: {len} bytes (maximum {max})")]
    PayloadTooLarge { len: usize, max: usize },

    #[error("unknown frame kind: {0}")]
    UnknownFrameKind(u8),

    #[error("unknown frame flags: 0x{0:02x}")]
    UnknownFrameFlags(u8),

    #[error("frame reserved field must be zero, got 0x{0:04x}")]
    NonZeroReserved(u16),

    #[error("invalid protocol message: {0}")]
    InvalidMessage(&'static str),

    #[error("invalid protocol field {field}: {reason}")]
    InvalidField {
        field: &'static str,
        reason: &'static str,
    },

    #[error("wire path exceeds maximum length: {len} bytes (maximum {max})")]
    PathTooLong { len: usize, max: usize },

    #[error("wire path component exceeds maximum length: {len} bytes (maximum {max})")]
    PathComponentTooLong { len: usize, max: usize },

    #[error("wire path has too many components: {count} (maximum {max})")]
    TooManyPathComponents { count: usize, max: usize },

    #[error("invalid relative wire path: {0}")]
    InvalidRelativePath(&'static str),

    #[error("SSH peers require matching sy protocol versions; update the remote sy binary (client {client}, server {server})")]
    NoCompatibleVersion {
        client: VersionRange,
        server: VersionRange,
    },

    #[error("xattr name exceeds maximum length: {len} bytes (maximum {max})")]
    XattrNameTooLong { len: usize, max: usize },

    #[error("xattr set exceeds maximum size: {len} bytes (maximum {max})")]
    XattrPayloadTooLarge { len: usize, max: usize },

    #[error("too many xattr entries: {count} (maximum {max})")]
    TooManyXattrs { count: usize, max: usize },

    #[error("acl text exceeds maximum size: {len} bytes (maximum {max})")]
    AclTextTooLarge { len: usize, max: usize },
}

pub type Result<T> = std::result::Result<T, ProtocolError>;
