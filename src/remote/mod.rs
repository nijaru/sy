pub mod acl;
pub mod bsdflags;
#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
#[path = "capabilities_tests.rs"]
mod capabilities_tests;
mod data;
pub(crate) mod delta_pull;
#[cfg(unix)]
pub mod destination_slice;
pub mod fetch;
pub(crate) mod fetch_page;
pub(crate) mod group;
pub mod hash;
mod namespace;
#[cfg(unix)]
pub(crate) mod publish_page;
pub use namespace::NamespaceRpcError;
#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
mod intent_tests;
pub mod operand;
pub mod path;
pub mod preservation;

pub mod router;
pub mod runtime;
pub mod scan;
mod scratch;
pub mod serve;
pub mod signature;
pub(crate) mod source_file;
pub mod source_ignore;
#[cfg(all(test, target_os = "macos"))]
mod source_metadata_tests;
#[cfg(feature = "ssh")]
pub mod ssh;
pub mod transfer;
pub mod xattr;

use crate::endpoint::Capabilities as EndpointCapabilities;
#[cfg(test)]
use crate::protocol::read_frame;
use crate::protocol::{
    negotiate_version, write_frame, CapabilitySet, ClientHello, Frame, FrameKind, Operation,
    Platform, PlatformOs, ProtocolError, ServerHello, SessionIntent, SessionOpen, SessionReady,
    VersionRange, WirePath, SUPPORTED_VERSIONS,
};
use crate::rooted_fs::{RootedFs, RootedFsError};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};

const BUILD_ID: &str = env!("CARGO_PKG_VERSION");
const MAX_SESSION_REFUSAL_BYTES: usize = 2048;

#[derive(Debug, thiserror::Error)]
pub enum RemoteError {
    #[error(transparent)]
    Protocol(#[from] ProtocolError),

    #[error(transparent)]
    Path(#[from] path::RemotePathError),

    #[error(transparent)]
    Io(#[from] std::io::Error),

    #[error(transparent)]
    RootedFs(#[from] RootedFsError),

    #[error("root preparation worker failed: {0}")]
    Worker(#[from] tokio::task::JoinError),

    #[error("expected control frame {expected:?}, got {actual:?}")]
    UnexpectedFrame {
        expected: FrameKind,
        actual: FrameKind,
    },

    #[error("control frame {kind:?} used non-zero stream id {stream_id}")]
    NonControlFrame { kind: FrameKind, stream_id: u32 },

    #[error("control frame {kind:?} used unsupported flags 0x{flags:02x}")]
    ControlFlags { kind: FrameKind, flags: u8 },

    #[error("remote session refused: {0}")]
    SessionRefused(String),

    #[error("cannot bind remote {role} operand: {source}")]
    BindOperand {
        role: &'static str,
        #[source]
        source: RootedFsError,
    },

    #[error("invalid remote root: {0}")]
    InvalidRoot(&'static str),

    #[error("session requires unavailable {feature} preservation")]
    PreservationUnavailable { feature: &'static str },

    #[error("remote SOURCE symlink following is not implemented")]
    SourceFollowingUnsupported,

    #[error("cannot encode a remote root for target platform {0:?}")]
    UnsupportedTargetPlatform(PlatformOs),
}

pub type Result<T> = std::result::Result<T, RemoteError>;

#[derive(Debug, Clone)]
struct ClientSession {
    server: ServerHello,
    capabilities: EndpointCapabilities,
    ready: SessionReady,
}

#[derive(Debug, Clone)]
enum SessionRoot {
    Present(RootedFs),
    Pending(crate::rooted_fs::operand::PendingRoot),
}

#[derive(Debug, Clone)]
struct OpenedServerSession {
    client: ClientHello,
    serial_file_window: bool,
    wide_file_window: bool,
    operation: Operation,
    intent: SessionIntent,
    root: PathBuf,
    rooted: SessionRoot,
    ready: SessionReady,
}

/// Maximum concurrent PULL captures on a wide router. Both endpoints
/// retain their own independent byte and task limits.
pub(crate) const WIDE_PULL_FILES: u32 = 256;

/// Perform the client control-plane handshake over an already-connected
/// transport. No file data is exchanged here.
async fn client_handshake<R, W>(
    reader: &mut R,
    writer: &mut W,
    query: &operand::SessionQuery<'_>,
) -> Result<ClientSession>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let versions = SUPPORTED_VERSIONS;
    let hello = ClientHello::new(
        versions,
        process_capabilities(),
        Platform::current(),
        BUILD_ID,
    )?;
    let open = query.encode(hello.platform.os)?;
    validate_session_intent(
        open.operation,
        open.intent,
        &EndpointCapabilities::from_negotiated_wire(hello.capabilities, 0),
    )?;
    let hello_frame = Frame::control(FrameKind::ClientHello, hello.encode()?)?;
    let open_frame = Frame::control(FrameKind::SessionOpen, open.encode()?)?;
    write_frame(writer, &hello_frame).await?;
    write_frame(writer, &open_frame).await?;
    writer.flush().await?;

    let frame = read_handshake_frame(reader, FrameKind::ServerHello).await?;
    let server = ServerHello::decode(frame.payload())?;
    negotiate_version(versions, VersionRange::exact(server.version))?;
    path::ensure_compatible_path_encoding(server.platform.os)?;

    validate_session_intent(
        query.operation(),
        query.intent(),
        &EndpointCapabilities::from_negotiated_wire(negotiated_capabilities(&hello, &server), 0),
    )?;
    let frame = read_handshake_frame(reader, FrameKind::SessionReady).await?;
    let ready = SessionReady::decode(frame.payload())?;
    ready.validate_for(&open)?;
    if !negotiated_capabilities(&hello, &server).contains(ready.capabilities) {
        return Err(
            ProtocolError::InvalidMessage("session capabilities exceed negotiation").into(),
        );
    }
    let capabilities =
        EndpointCapabilities::from_negotiated_wire(ready.capabilities, ready.modtime_precision_ns);
    validate_session_intent(open.operation, open.intent, &capabilities)?;

    Ok(ClientSession {
        server,
        capabilities,
        ready,
    })
}

/// Perform the server control-plane handshake and pin the
/// requested local root. The data plane starts only after this returns.
#[cfg(test)]
async fn server_handshake<R, W>(reader: &mut R, writer: &mut W) -> Result<OpenedServerSession>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    server_handshake_with(reader, writer, router::RouterConfig::default(), || {}).await
}

async fn server_handshake_with<R, W>(
    reader: &mut R,
    writer: &mut W,
    router_config: router::RouterConfig,
    before_operand_access: impl FnOnce(),
) -> Result<OpenedServerSession>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let frame = read_handshake_frame(reader, FrameKind::ClientHello).await?;
    let client = ClientHello::decode(frame.payload())?;

    let mut capabilities = process_capabilities();
    if router_config.idle_timeout.is_some() {
        capabilities.remove(
            CapabilitySet::NAMESPACE_SEAL_WRITES | CapabilitySet::NAMESPACE_UNIFORM_NEW_PARENTS,
        );
    }
    if crate::resource::ProcessProfile::current() == crate::resource::ProcessProfile::Constrained {
        capabilities.insert(CapabilitySet::SERIAL_FILE_WINDOW);
    } else if router_config.idle_timeout.is_none()
        && router_config.max_active_streams >= 256
        && crate::resource::ProcessProfile::supports_wide_transfers()
    {
        capabilities.insert(CapabilitySet::WIDE_PUSH_WINDOW);
        capabilities
            .insert(CapabilitySet::WIDE_FILE_WINDOW | CapabilitySet::BOUNDED_PREFLIGHT_READS);
    }
    if !capabilities.contains(CapabilitySet::WIDE_PUSH_WINDOW) {
        capabilities.remove(
            CapabilitySet::PUSH_DIRECTORY_PAGE
                | CapabilitySet::PUBLISH_PAGE
                | CapabilitySet::MKDIR_CHAINS
                | CapabilitySet::FINALIZE_CHAINS
                | CapabilitySet::FETCH_PAGE
                | CapabilitySet::DIRECTORY_PAGE,
        );
    }
    let server = ServerHello::new(
        SUPPORTED_VERSIONS.max,
        capabilities,
        Platform::current(),
        BUILD_ID,
    )?;
    let hello = Frame::control(FrameKind::ServerHello, server.encode()?)?;
    if client.versions != SUPPORTED_VERSIONS {
        // The hello prefix is still readable by peers with a different
        // session schema. No SessionOpen bytes are consumed on this path.
        if write_frame(writer, &hello).await.is_ok() {
            let _ = writer.flush().await;
        }
        return Err(ProtocolError::NoCompatibleVersion {
            client: client.versions,
            server: SUPPORTED_VERSIONS,
        }
        .into());
    }
    let opened =
        open_server_session(reader, client, server, router_config, before_operand_access).await;
    let ready = match &opened {
        Ok(session) => Frame::control(FrameKind::SessionReady, session.ready.encode()?)?,
        Err(error) => {
            let detail: String = error
                .to_string()
                .chars()
                .map(|ch| if ch.is_control() { ' ' } else { ch })
                .scan(0, |len, ch| {
                    *len += ch.len_utf8();
                    (*len <= MAX_SESSION_REFUSAL_BYTES).then_some(ch)
                })
                .collect();
            Frame::control(FrameKind::Error, detail)?
        }
    };
    // Reply in one flight for success and refusal. Preserve the original
    // server-side cause if the client already closed its receive end.
    let replied = async {
        write_frame(writer, &hello).await?;
        write_frame(writer, &ready).await?;
        writer.flush().await?;
        Ok::<_, RemoteError>(())
    }
    .await;
    opened.and_then(|session| replied.map(|()| session))
}

async fn open_server_session(
    reader: &mut (impl AsyncRead + Unpin),
    client: ClientHello,
    server: ServerHello,
    router_config: router::RouterConfig,
    before_operand_access: impl FnOnce(),
) -> Result<OpenedServerSession> {
    path::ensure_compatible_path_encoding(client.platform.os)?;
    let frame = read_handshake_frame(reader, FrameKind::SessionOpen).await?;
    let open = SessionOpen::decode(frame.payload())?;
    let capabilities = negotiated_capabilities(&client, &server);
    validate_session_intent(
        open.operation,
        open.intent,
        &EndpointCapabilities::from_negotiated_wire(capabilities, 0),
    )?;
    let native_path = decode_native_root(open.path)?;
    let source_shape = match &open.operand {
        crate::protocol::OperandRequest::Destination { source } => {
            Some(operand::decode_shape(source.clone())?)
        }
        crate::protocol::OperandRequest::Source { .. } => None,
    };
    before_operand_access();
    let path = expand_tilde(native_path);
    let (rooted, resolved, source_shape, copied_root) = match open.operand {
        crate::protocol::OperandRequest::Source { contents } => {
            let source = crate::rooted_fs::operand::BoundSource::open(path, contents)
                .await
                .map_err(|source| RemoteError::BindOperand {
                    role: "source",
                    source,
                })?;
            let resolved = match &source.shape {
                crate::rooted_fs::operand::SourceShape::Directory { .. } => {
                    crate::protocol::ResolvedOperand::Tree
                }
                crate::rooted_fs::operand::SourceShape::Leaf { name } => {
                    crate::protocol::ResolvedOperand::Entry {
                        name: encode_target_root(name.as_path(), Platform::current().os)?,
                    }
                }
            };
            let shape = operand::native_shape(&source.shape)?;
            let copied = matches!(
                shape,
                crate::protocol::SourceShape::Directory { basename: Some(_) }
            );
            (
                SessionRoot::Present(source.rooted),
                resolved,
                Some(shape),
                copied,
            )
        }
        crate::protocol::OperandRequest::Destination { .. } => {
            let destination = crate::rooted_fs::operand::BoundDestination::open(
                path,
                source_shape.expect("destination shape was validated"),
            )
            .await
            .map_err(|source| RemoteError::BindOperand {
                role: "destination",
                source,
            })?;
            #[cfg(unix)]
            let destination = {
                destination.with_mount_policy(destination_mount_policy(
                    open.intent,
                    open.assume_exclusive_destination,
                ))
            };
            let resolved = match destination.name {
                None => crate::protocol::ResolvedOperand::Tree,
                Some(name) => crate::protocol::ResolvedOperand::Entry {
                    name: encode_target_root(name.as_path(), Platform::current().os)?,
                },
            };
            let copied = destination.root.is_copied_root();
            let root = match destination.root {
                crate::rooted_fs::operand::DestinationRoot::Present(rooted) => {
                    SessionRoot::Present(rooted)
                }
                crate::rooted_fs::operand::DestinationRoot::Pending(pending) => {
                    SessionRoot::Pending(pending)
                }
            };
            (root, resolved, None, copied)
        }
    };
    let root = match &rooted {
        SessionRoot::Present(rooted) => rooted.root_path().to_path_buf(),
        SessionRoot::Pending(pending) => pending.path().to_path_buf(),
    };

    // Native stat timestamp fields do not certify filesystem timestamp precision.
    let modtime_precision_ns = 0;
    let mut ready = SessionReady::new(capabilities, modtime_precision_ns);
    ready.resolved = resolved;
    ready.source_shape = source_shape;
    ready.pending = matches!(rooted, SessionRoot::Pending(_));
    ready.copied_root = copied_root;
    if open.operation == Operation::Pull
        && capabilities.contains(CapabilitySet::DELTA_PULL | CapabilitySet::BLAKE3)
    {
        ready.signature_upload_credit = router_config.signature_upload_credit();
        ready.signature_builder_window = router_config.signature_builder_window();
    }
    Ok(OpenedServerSession {
        client,
        serial_file_window: server
            .capabilities
            .contains(CapabilitySet::SERIAL_FILE_WINDOW),
        wide_file_window: server
            .capabilities
            .contains(CapabilitySet::WIDE_FILE_WINDOW),
        operation: open.operation,
        intent: open.intent,
        root,
        rooted,
        ready,
    })
}

#[cfg(unix)]
fn destination_mount_policy(
    intent: SessionIntent,
    assume_exclusive: bool,
) -> crate::rooted_fs::DestinationMountPolicy {
    let preserve = intent.preservation;
    crate::rooted_fs::DestinationMountPolicy {
        assume_exclusive,
        preserve_posix_metadata: preserve.permissions
            || preserve.xattrs
            || preserve.acls
            || preserve.flags,
        preserve_hardlinks: preserve.hardlinks,
    }
}

pub(crate) fn validate_session_intent(
    operation: Operation,
    intent: SessionIntent,
    capabilities: &EndpointCapabilities,
) -> Result<()> {
    if operation == Operation::Pull && intent.follow_source_symlinks {
        return Err(RemoteError::SourceFollowingUnsupported);
    }
    if let Some(feature) = intent.preservation.missing_feature(capabilities) {
        return Err(RemoteError::PreservationUnavailable { feature });
    }
    Ok(())
}

async fn read_handshake_frame<R: AsyncRead + Unpin>(
    reader: &mut R,
    expected: FrameKind,
) -> Result<Frame> {
    let header = crate::protocol::read_frame_header(reader)
        .await?
        .ok_or(ProtocolError::CleanEof)?;
    let refused = expected == FrameKind::SessionReady && header.kind == FrameKind::Error;
    if header.kind != expected && !refused {
        return Err(RemoteError::UnexpectedFrame {
            expected,
            actual: header.kind,
        });
    }
    if !header.stream_id.is_control() {
        return Err(RemoteError::NonControlFrame {
            kind: header.kind,
            stream_id: header.stream_id.get(),
        });
    }
    if !header.flags.is_empty() {
        return Err(RemoteError::ControlFlags {
            kind: header.kind,
            flags: header.flags.bits(),
        });
    }
    if refused {
        if !(1..=MAX_SESSION_REFUSAL_BYTES).contains(&header.payload_len) {
            return Err(ProtocolError::InvalidMessage("invalid session refusal length").into());
        }
        let frame = header.read_body(reader).await?;
        let detail = std::str::from_utf8(frame.payload())
            .ok()
            .filter(|text| !text.chars().any(char::is_control))
            .ok_or(ProtocolError::InvalidMessage(
                "invalid session refusal text",
            ))?;
        return Err(RemoteError::SessionRefused(detail.to_owned()));
    }
    Ok(header.read_body(reader).await?)
}

fn process_capabilities() -> CapabilitySet {
    // Advertise protocol operations, not merely endpoint-local capabilities.
    let mut capabilities =
        CapabilitySet::BLAKE3 | CapabilitySet::RAW_PATHS | CapabilitySet::MULTIPLEXING;
    let os = Platform::current().os;

    // Rolling-signature basis reads are advertised only where RootedFs can
    // enforce held-directory-FD confinement and the native path encoding has been
    // validated. Linux and macOS are the supported cross-OS family for 0.5.
    if supports_rolling_signatures(os) {
        capabilities.insert(CapabilitySet::ROLLING_SIGNATURES | CapabilitySet::DELTA_PULL);
    }
    // File transfers now reconstruct into a same-directory no-follow staging
    // file and rename it through the held parent descriptor after verification.
    if supports_staged_files(os) {
        capabilities.insert(CapabilitySet::STAGED_WRITE | CapabilitySet::ATOMIC_REPLACE);
    }
    // Hardlink creation is owned end to end: the `Hardlink` mutation links
    // through held parent descriptors (no-follow, regular-file verified),
    // and the push/pull/local executors deduplicate scanned hardlink groups.
    if supports_hardlinks(os) {
        capabilities.insert(CapabilitySet::HARDLINK);
    }
    // Extended attributes are read and written through held descriptors with
    // the same no-follow leaf discipline, and every executor mirrors the
    // source set onto the destination after a content or metadata mutation.
    if supports_xattrs(os) {
        capabilities.insert(CapabilitySet::XATTR);
    }
    // Access-control lists are owned the same way: Linux reuses exacl on a
    // `/proc/self/fd` alias of the held no-follow leaf, macOS drives fd
    // syscalls directly, and every executor mirrors the source list after a
    // mutation. Advertised only where the implementation exists, i.e. with
    // the `acl` feature on the Unix data-plane family.
    if acl_advertised_for(os) {
        capabilities.insert(CapabilitySet::ACL);
    }
    // BSD file flags are a single confined word (fchflags through the held
    // no-follow leaf) mirrored by every executor after a mutation. Only
    // macOS implements them; elsewhere `-F` is refused up front.
    if supports_bsd_flags(os) {
        capabilities.insert(CapabilitySet::BSD_FLAGS);
    }
    if cfg!(unix) {
        capabilities.insert(
            CapabilitySet::PUSH_DIRECTORY_PAGE
                | CapabilitySet::PUBLISH_PAGE
                | CapabilitySet::MKDIR_CHAINS
                | CapabilitySet::FINALIZE_CHAINS
                | CapabilitySet::FETCH_PAGE
                | CapabilitySet::DIRECTORY_PAGE,
        );
    }
    // Compressed Data frames are decodable wherever zstd is linked, which is
    // everywhere this crate builds.
    capabilities.insert(
        CapabilitySet::ZSTD
            | CapabilitySet::TREE_SPELLING
            | CapabilitySet::PRUNED_SOURCE_ENTRIES
            | CapabilitySet::NAMESPACE_PARENT_BATCH
            | CapabilitySet::NAMESPACE_NEW_PARENT_BATCH
            | CapabilitySet::NAMESPACE_SCAN_PROFILES
            | CapabilitySet::NAMESPACE_SEAL_WRITES
            | CapabilitySet::NAMESPACE_SCAN_PROFILE_BATCHES
            | CapabilitySet::NAMESPACE_UNIFORM_NEW_PARENTS,
    );
    capabilities
}

fn negotiated_capabilities(client: &ClientHello, server: &ServerHello) -> CapabilitySet {
    let mut capabilities = client.capabilities & server.capabilities;
    // Server resource hints are not mutually enabled operations.
    capabilities.remove(
        CapabilitySet::SERIAL_FILE_WINDOW
            | CapabilitySet::WIDE_PUSH_WINDOW
            | CapabilitySet::WIDE_FILE_WINDOW
            | CapabilitySet::BOUNDED_PREFLIGHT_READS,
    );
    // A common text codec does not translate POSIX UID/GID entries into
    // macOS UUID principals (or ordered allow/deny ACEs into POSIX policy).
    if !matches!(
        (client.platform.os, server.platform.os),
        (PlatformOs::Linux, PlatformOs::Linux) | (PlatformOs::Macos, PlatformOs::Macos)
    ) {
        capabilities.remove(CapabilitySet::ACL);
    }
    capabilities
}

const fn supports_rolling_signatures(os: PlatformOs) -> bool {
    matches!(os, PlatformOs::Linux | PlatformOs::Macos)
}

const fn supports_staged_files(os: PlatformOs) -> bool {
    matches!(os, PlatformOs::Linux | PlatformOs::Macos)
}

const fn supports_hardlinks(os: PlatformOs) -> bool {
    matches!(os, PlatformOs::Linux | PlatformOs::Macos)
}

/// Extended-attribute access is descriptor-based and only compiled on Unix;
/// both supported 0.5 data-plane platforms advertise it.
const fn supports_xattrs(os: PlatformOs) -> bool {
    matches!(os, PlatformOs::Linux | PlatformOs::Macos)
}

/// Access-control confinement matches xattrs (held no-follow leaf on both
/// data-plane platforms), but the implementation additionally requires the
/// `acl` feature that links exacl/libacl. The capability is inserted under
/// that feature gate at the call site.
#[cfg(any(test, all(unix, feature = "acl")))]
const fn supports_acls(os: PlatformOs) -> bool {
    matches!(os, PlatformOs::Linux | PlatformOs::Macos)
}

/// BSD-flags access is a single confined word available only on macOS
/// (`fchflags`/`st_flags`); no feature gate is involved.
const fn supports_bsd_flags(os: PlatformOs) -> bool {
    matches!(os, PlatformOs::Macos)
}

/// Whether this build advertises the ACL capability for `os`: the
/// implementation exists only with the `acl` feature on the Unix data-plane
/// family.
const fn acl_advertised_for(os: PlatformOs) -> bool {
    #[cfg(all(unix, feature = "acl"))]
    {
        supports_acls(os)
    }
    #[cfg(not(all(unix, feature = "acl")))]
    {
        let _ = os;
        false
    }
}

#[cfg(unix)]
fn decode_native_root(root: WirePath) -> Result<PathBuf> {
    use std::os::unix::ffi::OsStringExt;

    let bytes = root.into_bytes();
    if bytes.is_empty() {
        return Err(RemoteError::InvalidRoot("root path is empty"));
    }
    if bytes.contains(&0) {
        return Err(RemoteError::InvalidRoot("root path contains NUL"));
    }
    Ok(PathBuf::from(OsString::from_vec(bytes.to_vec())))
}

#[cfg(windows)]
fn decode_native_root(root: WirePath) -> Result<PathBuf> {
    use std::os::windows::ffi::OsStringExt;

    let bytes = root.into_bytes();
    if bytes.is_empty() || bytes.len() % 2 != 0 {
        return Err(RemoteError::InvalidRoot(
            "Windows root must contain complete UTF-16 code units",
        ));
    }
    let units = bytes
        .chunks_exact(2)
        .map(|chunk| u16::from_le_bytes([chunk[0], chunk[1]]))
        .collect::<Vec<_>>();
    if units.contains(&0) {
        return Err(RemoteError::InvalidRoot("root path contains NUL"));
    }
    Ok(PathBuf::from(OsString::from_wide(&units)))
}

#[cfg(not(any(unix, windows)))]
fn decode_native_root(_root: WirePath) -> Result<PathBuf> {
    Err(RemoteError::InvalidRoot(
        "native root decoding is unsupported on this platform",
    ))
}

#[cfg(unix)]
fn encode_target_root(root: &Path, target: PlatformOs) -> Result<WirePath> {
    use std::os::unix::ffi::OsStrExt;

    match target {
        PlatformOs::Linux | PlatformOs::Macos => {
            Ok(WirePath::new(root.as_os_str().as_bytes().to_vec())?)
        }
        PlatformOs::Windows => {
            let value = root.to_str().ok_or(RemoteError::InvalidRoot(
                "non-Unicode Unix path cannot target Windows",
            ))?;
            let mut bytes = Vec::with_capacity(value.len() * 2);
            for unit in value.encode_utf16() {
                bytes.extend_from_slice(&unit.to_le_bytes());
            }
            Ok(WirePath::new(bytes)?)
        }
        PlatformOs::Other(_) => Err(RemoteError::UnsupportedTargetPlatform(target)),
    }
}

#[cfg(windows)]
fn encode_target_root(root: &Path, target: PlatformOs) -> Result<WirePath> {
    use std::os::windows::ffi::OsStrExt;

    match target {
        PlatformOs::Windows => {
            let mut bytes = Vec::new();
            for unit in root.as_os_str().encode_wide() {
                bytes.extend_from_slice(&unit.to_le_bytes());
            }
            Ok(WirePath::new(bytes)?)
        }
        PlatformOs::Linux | PlatformOs::Macos => {
            let value = root.to_str().ok_or(RemoteError::InvalidRoot(
                "non-Unicode Windows path cannot target Unix",
            ))?;
            Ok(WirePath::new(value.as_bytes().to_vec())?)
        }
        PlatformOs::Other(_) => Err(RemoteError::UnsupportedTargetPlatform(target)),
    }
}

#[cfg(not(any(unix, windows)))]
fn encode_target_root(_root: &Path, target: PlatformOs) -> Result<WirePath> {
    Err(RemoteError::UnsupportedTargetPlatform(target))
}

#[cfg(unix)]
fn expand_tilde(path: PathBuf) -> PathBuf {
    use std::os::unix::ffi::{OsStrExt, OsStringExt};

    let bytes = path.as_os_str().as_bytes();
    let rest = if bytes == b"~" {
        Some(&b""[..])
    } else {
        bytes.strip_prefix(b"~/").map(|mut rest| {
            while let Some(suffix) = rest.strip_prefix(b"/") {
                rest = suffix;
            }
            rest
        })
    };

    match (rest, dirs::home_dir()) {
        (Some([]), Some(home)) => home,
        (Some(rest), Some(home)) => home.join(OsString::from_vec(rest.to_vec())),
        _ => path,
    }
}

#[cfg(not(unix))]
fn expand_tilde(path: PathBuf) -> PathBuf {
    let value = path.to_string_lossy().into_owned();
    if value == "~" {
        dirs::home_dir().unwrap_or(path)
    } else if let Some(rest) = value
        .strip_prefix("~/")
        .or_else(|| value.strip_prefix("~\\"))
    {
        let rest = rest.trim_start_matches(['/', '\\']);
        dirs::home_dir().map_or(path, |home| {
            if rest.is_empty() {
                home
            } else {
                home.join(rest)
            }
        })
    } else {
        path
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remote_tilde_paths_keep_redundant_separators_under_home() {
        let home = dirs::home_dir().expect("test requires a home directory");
        for (input, relative) in [
            ("~", ""),
            ("~/", ""),
            ("~//", ""),
            ("~/backup", "backup"),
            ("~//backup/", "backup/"),
            ("~///a/b", "a/b"),
        ] {
            assert_eq!(
                expand_tilde(PathBuf::from(input)),
                home.join(relative),
                "{input}"
            );
        }
        assert_eq!(expand_tilde(PathBuf::from("/backup")), Path::new("/backup"));
    }

    #[tokio::test]
    async fn control_plane_round_trip_opens_root_after_platform_negotiation() {
        let root = tempfile::TempDir::new().unwrap();
        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let (mut client_reader, mut client_writer) = tokio::io::split(client_io);
        let (mut server_reader, mut server_writer) = tokio::io::split(server_io);

        let server =
            tokio::spawn(
                async move { server_handshake(&mut server_reader, &mut server_writer).await },
            );
        let client = client_handshake(
            &mut client_reader,
            &mut client_writer,
            &crate::remote::operand::SessionQuery::Destination {
                assume_exclusive_destination: false,
                path: root.path(),
                source: crate::rooted_fs::operand::SourceShape::Directory { basename: None },
                preview: false,
                intent: Default::default(),
            },
        )
        .await
        .unwrap();
        let opened = server.await.unwrap().unwrap();

        assert_eq!(client.server.version, SUPPORTED_VERSIONS.max);
        assert_eq!(opened.operation, Operation::Push);
        assert_eq!(opened.root, root.path());
        let SessionRoot::Present(rooted) = opened.rooted else {
            panic!("missing root authority")
        };
        assert_eq!(rooted.root_path(), root.path());
        let capabilities = &client.capabilities;
        assert!(capabilities.blake3);
        assert!(capabilities.raw_paths);
        assert!(capabilities.multiplexing);
        assert_eq!(
            capabilities.rolling_signatures,
            supports_rolling_signatures(Platform::current().os)
        );
        assert_eq!(
            capabilities.atomic_rename,
            supports_staged_files(Platform::current().os)
        );
        assert_eq!(
            capabilities.staged_write,
            supports_staged_files(Platform::current().os)
        );
        assert_eq!(
            capabilities.staged_verify,
            supports_staged_files(Platform::current().os)
        );
        assert!(!capabilities.random_read);
        assert!(!capabilities.random_write);
        assert!(!capabilities.reflink);
        assert!(!capabilities.sparse);
        assert_eq!(
            capabilities.preserve_xattrs,
            supports_xattrs(Platform::current().os)
        );
        assert_eq!(
            capabilities.preserve_acls,
            acl_advertised_for(Platform::current().os),
        );
        assert_eq!(
            capabilities.preserve_hardlinks,
            supports_hardlinks(Platform::current().os)
        );
        assert_eq!(
            capabilities.preserve_flags,
            supports_bsd_flags(Platform::current().os),
        );
        assert!(capabilities.zstd);
    }

    #[test]
    fn process_capabilities_are_runtime_backed_and_peer_bounded() {
        let local = process_capabilities();
        assert!(local.contains(CapabilitySet::BLAKE3));
        assert!(local.contains(CapabilitySet::RAW_PATHS));
        assert!(local.contains(CapabilitySet::MULTIPLEXING));
        assert_eq!(
            local.contains(CapabilitySet::ATOMIC_REPLACE),
            supports_staged_files(Platform::current().os)
        );
        assert_eq!(
            local.contains(CapabilitySet::STAGED_WRITE),
            supports_staged_files(Platform::current().os)
        );
        assert_eq!(
            local.contains(CapabilitySet::HARDLINK),
            supports_hardlinks(Platform::current().os)
        );
        assert!(!local.intersects(
            CapabilitySet::RANDOM_READ
                | CapabilitySet::RANDOM_WRITE
                | CapabilitySet::REFLINK
                | CapabilitySet::SPARSE
        ));
        assert_eq!(
            local.contains(CapabilitySet::BSD_FLAGS),
            supports_bsd_flags(Platform::current().os),
        );
        assert_eq!(
            local.contains(CapabilitySet::ACL),
            acl_advertised_for(Platform::current().os)
        );

        let peer = CapabilitySet::BLAKE3 | CapabilitySet::MULTIPLEXING;
        let client =
            ClientHello::new(SUPPORTED_VERSIONS, peer, Platform::current(), "client").unwrap();
        let server =
            ServerHello::new(SUPPORTED_VERSIONS.max, local, Platform::current(), "server").unwrap();
        assert_eq!(negotiated_capabilities(&client, &server), peer);
    }

    #[test]
    fn rolling_signatures_are_scoped_to_tested_os_family() {
        assert!(supports_rolling_signatures(PlatformOs::Linux));
        assert!(supports_rolling_signatures(PlatformOs::Macos));
        assert!(!supports_rolling_signatures(PlatformOs::Windows));
        assert!(!supports_rolling_signatures(PlatformOs::Other(4)));
    }

    #[test]
    fn staged_files_are_scoped_to_tested_os_family() {
        assert!(supports_staged_files(PlatformOs::Linux));
        assert!(supports_staged_files(PlatformOs::Macos));
        assert!(!supports_staged_files(PlatformOs::Windows));
        assert!(!supports_staged_files(PlatformOs::Other(4)));
    }

    #[test]
    fn hardlinks_are_scoped_to_tested_os_family() {
        assert!(supports_hardlinks(PlatformOs::Linux));
        assert!(supports_hardlinks(PlatformOs::Macos));
        assert!(!supports_hardlinks(PlatformOs::Windows));
        assert!(!supports_hardlinks(PlatformOs::Other(4)));
    }

    #[test]
    fn xattrs_are_scoped_to_tested_os_family() {
        assert!(supports_xattrs(PlatformOs::Linux));
        assert!(supports_xattrs(PlatformOs::Macos));
        assert!(!supports_xattrs(PlatformOs::Windows));
        assert!(!supports_xattrs(PlatformOs::Other(4)));
    }

    #[test]
    fn bsd_flags_are_macos_only() {
        assert!(!supports_bsd_flags(PlatformOs::Linux));
        assert!(supports_bsd_flags(PlatformOs::Macos));
        assert!(!supports_bsd_flags(PlatformOs::Windows));
        assert!(!supports_bsd_flags(PlatformOs::Other(4)));
    }

    #[test]
    fn acls_are_scoped_to_tested_os_family() {
        assert!(supports_acls(PlatformOs::Linux));
        assert!(supports_acls(PlatformOs::Macos));
        assert!(!supports_acls(PlatformOs::Windows));
        assert!(!supports_acls(PlatformOs::Other(4)));
    }

    #[tokio::test]
    async fn startup_pipelines_two_frames_per_flush() {
        use std::pin::Pin;
        use std::task::{Context, Poll};

        struct CountFlushes<W>(W, usize);
        impl<W: AsyncWrite + Unpin> AsyncWrite for CountFlushes<W> {
            fn poll_write(
                mut self: Pin<&mut Self>,
                cx: &mut Context<'_>,
                bytes: &[u8],
            ) -> Poll<std::io::Result<usize>> {
                Pin::new(&mut self.0).poll_write(cx, bytes)
            }

            fn poll_flush(
                mut self: Pin<&mut Self>,
                cx: &mut Context<'_>,
            ) -> Poll<std::io::Result<()>> {
                match Pin::new(&mut self.0).poll_flush(cx) {
                    Poll::Ready(Ok(())) => {
                        self.1 += 1;
                        Poll::Ready(Ok(()))
                    }
                    other => other,
                }
            }

            fn poll_shutdown(
                mut self: Pin<&mut Self>,
                cx: &mut Context<'_>,
            ) -> Poll<std::io::Result<()>> {
                Pin::new(&mut self.0).poll_shutdown(cx)
            }
        }

        let fixture = tempfile::tempdir().unwrap();
        let pending = fixture.path().join("pending");
        let (client, server) = tokio::io::duplex(4096);
        let (mut cr, cw) = tokio::io::split(client);
        let (mut sr, sw) = tokio::io::split(server);
        let mut cw = CountFlushes(cw, 0);
        let mut sw = CountFlushes(sw, 0);
        let query = operand::SessionQuery::Destination {
            path: &pending,
            source: crate::rooted_fs::operand::SourceShape::Directory { basename: None },
            preview: true,
            intent: SessionIntent {
                preservation: crate::protocol::PreservationRequest {
                    permissions: true,
                    ..Default::default()
                },
                ..Default::default()
            },
            assume_exclusive_destination: true,
        };
        let (client, server) = tokio::join!(
            client_handshake(&mut cr, &mut cw, &query),
            server_handshake(&mut sr, &mut sw),
        );
        assert_eq!((cw.1, sw.1), (1, 1));
        assert!(client.unwrap().ready.pending);
        assert!(server.unwrap().intent.preservation.permissions);
        assert!(!pending.exists());
    }

    #[tokio::test]
    async fn push_session_binds_absence_without_creating_root() {
        let parent = tempfile::TempDir::new().unwrap();
        let root = parent.path().join("missing").join("nested");
        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let (mut client_reader, mut client_writer) = tokio::io::split(client_io);
        let (mut server_reader, mut server_writer) = tokio::io::split(server_io);

        let server =
            tokio::spawn(
                async move { server_handshake(&mut server_reader, &mut server_writer).await },
            );
        client_handshake(
            &mut client_reader,
            &mut client_writer,
            &crate::remote::operand::SessionQuery::Destination {
                assume_exclusive_destination: false,
                path: &root,
                source: crate::rooted_fs::operand::SourceShape::Directory { basename: None },
                preview: false,
                intent: Default::default(),
            },
        )
        .await
        .unwrap();
        let opened = server.await.unwrap().unwrap();
        assert!(matches!(opened.rooted, SessionRoot::Pending(_)));
        assert!(!root.parent().unwrap().exists());
    }

    #[tokio::test]
    async fn incompatible_client_is_rejected_before_root_creation() {
        let parent = tempfile::TempDir::new().unwrap();
        let root = parent.path().join("must-not-be-created");
        let old = VersionRange::exact(crate::protocol::ProtocolVersion { major: 4, minor: 3 });
        let (mut client_io, server_io) = tokio::io::duplex(64 * 1024);
        let (mut reader, mut writer) = tokio::io::split(server_io);
        let hello =
            ClientHello::new(old, process_capabilities(), Platform::current(), "old").unwrap();
        write_frame(
            &mut client_io,
            &Frame::control(FrameKind::ClientHello, hello.encode().unwrap()).unwrap(),
        )
        .await
        .unwrap();
        // Even a pipelined root-mutating request must not get past negotiation.
        let open = SessionOpen {
            assume_exclusive_destination: false,
            operation: Operation::Push,
            path: encode_target_root(&root, Platform::current().os).unwrap(),
            operand: crate::protocol::OperandRequest::Destination {
                source: crate::protocol::SourceShape::Directory { basename: None },
            },
            intent: Default::default(),
        };
        write_frame(
            &mut client_io,
            &Frame::control(FrameKind::SessionOpen, open.encode().unwrap()).unwrap(),
        )
        .await
        .unwrap();
        let accesses = std::cell::Cell::new(0);
        let error = server_handshake_with(&mut reader, &mut writer, Default::default(), || {
            accesses.set(accesses.get() + 1)
        })
        .await
        .unwrap_err();
        assert_eq!(accesses.get(), 0);
        assert!(error.to_string().contains("client 4.3, server 5.0"));
        let prefix = read_frame(&mut client_io).await.unwrap();
        assert_eq!(prefix.kind(), FrameKind::ServerHello);
        assert_eq!(
            ServerHello::decode(prefix.payload()).unwrap().version,
            SUPPORTED_VERSIONS.max
        );
        assert!(
            matches!(error, RemoteError::Protocol(ProtocolError::NoCompatibleVersion { client, server }) if client == old && server == SUPPORTED_VERSIONS)
        );
        assert!(!root.exists());
    }

    #[tokio::test]
    async fn incompatible_server_is_rejected_before_accepting_ready() {
        let root = tempfile::TempDir::new().unwrap();
        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let (mut client_reader, mut client_writer) = tokio::io::split(client_io);
        let (mut reader, mut writer) = tokio::io::split(server_io);
        let server = tokio::spawn(async move {
            let hello = read_frame(&mut reader).await.unwrap();
            assert_eq!(
                ClientHello::decode(hello.payload()).unwrap().versions,
                SUPPORTED_VERSIONS
            );
            let response = ServerHello::new(
                crate::protocol::ProtocolVersion { major: 4, minor: 3 },
                process_capabilities(),
                Platform::current(),
                "old",
            )
            .unwrap();
            write_frame(
                &mut writer,
                &Frame::control(FrameKind::ServerHello, response.encode().unwrap()).unwrap(),
            )
            .await
            .unwrap();
            writer.flush().await.unwrap();
            // A legacy peer stops at its version prefix. The pipelined bytes
            // remain unread by its operand decoder.
            0
        });
        let result = client_handshake(
            &mut client_reader,
            &mut client_writer,
            &crate::remote::operand::SessionQuery::Destination {
                assume_exclusive_destination: false,
                path: root.path(),
                source: crate::rooted_fs::operand::SourceShape::Directory { basename: None },
                preview: false,
                intent: Default::default(),
            },
        )
        .await;
        drop(client_reader);
        drop(client_writer);
        let received = server.await.unwrap();
        assert!(matches!(
            result,
            Err(RemoteError::Protocol(
                ProtocolError::NoCompatibleVersion { .. }
            ))
        ));
        assert_eq!(received, 0);
    }

    #[tokio::test]
    async fn obsolete_fixed_width_client_cannot_reach_operand_binding() {
        let parent = tempfile::TempDir::new().unwrap();
        let root = parent.path().join("must-not-be-bound");
        for (major, minor) in [(3_u16, 13_u16), (4, 0)] {
            let version = [major.to_be_bytes(), minor.to_be_bytes()].concat();
            let mut payload = version.repeat(2);
            payload.extend_from_slice(&0_u64.to_be_bytes());
            payload.extend_from_slice(&[1, 2, 0, 1, b'x']);
            let (mut peer, server_io) = tokio::io::duplex(4096);
            let (mut reader, mut writer) = tokio::io::split(server_io);
            write_frame(
                &mut peer,
                &Frame::control(FrameKind::ClientHello, payload).unwrap(),
            )
            .await
            .unwrap();
            let open = SessionOpen {
                assume_exclusive_destination: false,
                operation: Operation::Push,
                path: encode_target_root(&root, Platform::current().os).unwrap(),
                operand: crate::protocol::OperandRequest::Destination {
                    source: crate::protocol::SourceShape::Directory { basename: None },
                },
                intent: Default::default(),
            };
            write_frame(
                &mut peer,
                &Frame::control(FrameKind::SessionOpen, open.encode().unwrap()).unwrap(),
            )
            .await
            .unwrap();
            let error = server_handshake(&mut reader, &mut writer)
                .await
                .unwrap_err();
            assert!(
                matches!(error, RemoteError::Protocol(_)),
                "obsolete {major}.{minor} reached beyond schema negotiation: {error:?}"
            );
            assert!(!root.exists());
        }
    }

    #[tokio::test]
    async fn malformed_session_fields_are_rejected_before_operand_binding() {
        let parent = tempfile::TempDir::new().unwrap();
        let root = parent.path().join("must-not-be-bound");
        let wire_root = encode_target_root(&root, Platform::current().os).unwrap();
        let path = wire_root.as_bytes();
        let oversized = vec![b'x'; crate::protocol::MAX_WIRE_PATH_BYTES + 1];
        let mut huge_root = vec![0];
        huge_root.extend(postcard::to_allocvec(&u64::MAX).unwrap());
        for payload in [
            postcard::to_allocvec(&(3_u8, path, 1_u8, 0_u8, 0_u8)).unwrap(),
            postcard::to_allocvec(&(0_u8, path, 0_u8, true)).unwrap(),
            postcard::to_allocvec(&(1_u8, path, 1_u8, 1_u8, b"name".as_slice())).unwrap(),
            postcard::to_allocvec(&(0_u8, path, 1_u8, 2_u8)).unwrap(),
            postcard::to_allocvec(&(0_u8, oversized.as_slice(), 1_u8, 0_u8, 0_u8)).unwrap(),
            postcard::to_allocvec(&(0_u8, path, 1_u8, 1_u8, oversized.as_slice())).unwrap(),
            postcard::to_allocvec(&(0_u8, path, 1_u8, 0_u8, 1_u8, oversized.as_slice())).unwrap(),
            huge_root,
        ] {
            let mut payload = payload;
            payload.extend_from_slice(&[0; 7]);
            let (mut peer, server_io) = tokio::io::duplex(4096);
            let (mut reader, mut writer) = tokio::io::split(server_io);
            let accesses = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let probe = accesses.clone();
            let server = tokio::spawn(async move {
                server_handshake_with(&mut reader, &mut writer, Default::default(), || {
                    probe.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                })
                .await
            });
            let hello = ClientHello::new(
                SUPPORTED_VERSIONS,
                process_capabilities(),
                Platform::current(),
                "peer",
            )
            .unwrap();
            write_frame(
                &mut peer,
                &Frame::control(FrameKind::ClientHello, hello.encode().unwrap()).unwrap(),
            )
            .await
            .unwrap();
            write_frame(
                &mut peer,
                &Frame::control(FrameKind::SessionOpen, payload).unwrap(),
            )
            .await
            .unwrap();
            drop(peer);
            let result = server.await.unwrap();
            assert_eq!(accesses.load(std::sync::atomic::Ordering::Relaxed), 0);
            assert!(
                matches!(result, Err(RemoteError::Protocol(_))),
                "malformed control reached native binding: {result:?}"
            );
            assert!(!root.exists());
        }
    }

    #[tokio::test]
    async fn hello_frame_roles_are_checked_before_binding_or_accepting_the_session() {
        let parent = tempfile::TempDir::new().unwrap();
        let root = parent.path().join("must-not-be-bound");
        for kind in [FrameKind::ServerHello, FrameKind::SessionOpen] {
            let (mut peer, server_io) = tokio::io::duplex(4096);
            let (mut reader, mut writer) = tokio::io::split(server_io);
            let hello = ClientHello::new(
                SUPPORTED_VERSIONS,
                process_capabilities(),
                Platform::current(),
                "peer",
            )
            .unwrap();
            write_frame(
                &mut peer,
                &Frame::control(kind, hello.encode().unwrap()).unwrap(),
            )
            .await
            .unwrap();
            let error = server_handshake(&mut reader, &mut writer)
                .await
                .unwrap_err();
            assert!(
                matches!(error, RemoteError::UnexpectedFrame { expected: FrameKind::ClientHello, actual } if actual == kind)
            );
            assert!(!root.exists());
        }
        for kind in [FrameKind::ClientHello, FrameKind::SessionReady] {
            let (client_io, server_io) = tokio::io::duplex(4096);
            let (mut client_reader, mut client_writer) = tokio::io::split(client_io);
            let (mut reader, mut writer) = tokio::io::split(server_io);
            let peer = tokio::spawn(async move {
                let request = read_frame(&mut reader).await.unwrap();
                ClientHello::decode(request.payload()).unwrap();
                let hello = ServerHello::new(
                    SUPPORTED_VERSIONS.max,
                    process_capabilities(),
                    Platform::current(),
                    "peer",
                )
                .unwrap();
                write_frame(
                    &mut writer,
                    &Frame::control(kind, hello.encode().unwrap()).unwrap(),
                )
                .await
                .unwrap();
                writer.flush().await.unwrap();
                let open = read_frame(&mut reader).await.unwrap();
                assert_eq!(open.kind(), FrameKind::SessionOpen);
                SessionOpen::decode(open.payload()).unwrap();
            });
            let result = client_handshake(
                &mut client_reader,
                &mut client_writer,
                &crate::remote::operand::SessionQuery::Destination {
                    assume_exclusive_destination: false,
                    path: &root,
                    source: crate::rooted_fs::operand::SourceShape::Directory { basename: None },
                    preview: false,
                    intent: Default::default(),
                },
            )
            .await;
            drop(client_reader);
            drop(client_writer);
            peer.await.unwrap();
            assert!(
                matches!(result, Err(RemoteError::UnexpectedFrame { expected: FrameKind::ServerHello, actual }) if actual == kind)
            );
            assert!(!root.exists());
        }
    }

    #[tokio::test]
    async fn rejects_non_control_hello() {
        let (client_io, server_io) = tokio::io::duplex(4096);
        let (_client_reader, mut client_writer) = tokio::io::split(client_io);
        let (mut server_reader, mut server_writer) = tokio::io::split(server_io);
        let hello = ClientHello::new(
            SUPPORTED_VERSIONS,
            process_capabilities(),
            Platform::current(),
            BUILD_ID,
        )
        .unwrap();
        let frame = Frame::new(
            FrameKind::ClientHello,
            crate::protocol::FrameFlags::empty(),
            crate::protocol::StreamId::new(1),
            hello.encode().unwrap(),
        )
        .unwrap();
        write_frame(&mut client_writer, &frame).await.unwrap();
        client_writer.flush().await.unwrap();

        let error = server_handshake(&mut server_reader, &mut server_writer)
            .await
            .unwrap_err();
        assert!(matches!(error, RemoteError::NonControlFrame { .. }));
    }
}
