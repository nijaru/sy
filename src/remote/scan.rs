use crate::engine::domain::{
    Entry, EntryIdentity, EntryKind, InvalidRelativePath, InvalidTimestamp, RelativePath, Timestamp,
};
use crate::engine::reconcile::{BoxError, EntryStream};
use crate::engine::scan::{EntryMetadataRequest, ScanRequest, SpecialFile};
use crate::protocol::{
    Frame, FrameFlags, FrameKind, Platform, PlatformOs, ProtocolError, PrunedEntry,
    RelativeWirePath, SpecialEntry, StreamId, WireEntry, WireEntryKind, WirePath, WireScanRequest,
    WireScanScope,
};
use crate::remote::router::{IncomingStream, RouterSender, SharedRouterError, StreamInbox};
use crate::rooted_fs::RootedFs;
#[cfg(any(unix, test))]
use futures::StreamExt;
use std::ffi::{OsStr, OsString};
use std::path::{Component, Path, PathBuf};

#[derive(Debug, thiserror::Error)]
pub enum RemoteScanError {
    #[error(transparent)]
    Protocol(#[from] ProtocolError),

    #[error("frame router failed: {0}")]
    Router(SharedRouterError),

    #[error(transparent)]
    InvalidRelativePath(#[from] InvalidRelativePath),

    #[error(transparent)]
    InvalidTimestamp(#[from] InvalidTimestamp),

    #[error("scan stream id must be non-zero")]
    ControlStream,

    #[error("expected scan frame {expected:?}, got {actual:?}")]
    UnexpectedFrame {
        expected: FrameKind,
        actual: FrameKind,
    },

    #[error("scan frame arrived on stream {actual}, expected {expected}")]
    StreamMismatch { expected: u32, actual: u32 },

    #[error("scan frame {kind:?} used unsupported flags 0x{flags:02x}")]
    FrameFlags { kind: FrameKind, flags: u8 },

    #[error("EntryEnd must use ACK_REQUIRED and no other flags, got 0x{flags:02x}")]
    EntryEndFlags { flags: u8 },

    #[error("EntryEnd payload must be empty")]
    NonEmptyEntryEnd,

    #[error("scan acknowledgement payload must be empty")]
    NonEmptyAck,

    #[error("scan stream {stream_id} ended before {expected:?}")]
    UnexpectedStreamEnd { stream_id: u32, expected: FrameKind },

    #[error("scan depth {0} exceeds protocol u32 range")]
    DepthTooLarge(usize),

    #[error("wire scan depth {0} cannot be represented by this target")]
    UnsupportedDepth(u32),

    #[error(
        "peer path encoding {peer:?} cannot preserve local ordered-path semantics on {local:?}"
    )]
    UnsupportedPathEncoding { local: PlatformOs, peer: PlatformOs },

    #[error("wire path component is not one native relative-name component")]
    InvalidPathComponent,

    #[error("wire path contains a NUL code unit")]
    PathContainsNul,

    #[error("remote scan scratch I/O failed: {0}")]
    Scratch(#[from] std::io::Error),

    #[error("local metadata scan failed")]
    LocalScan(#[source] BoxError),

    #[error("the remote scan handler does not support follow-symlinks scans yet")]
    RemoteFollowUnsupported,
}

impl From<SharedRouterError> for RemoteScanError {
    fn from(error: SharedRouterError) -> Self {
        Self::Router(error)
    }
}

pub type Result<T> = std::result::Result<T, RemoteScanError>;

use crate::engine::namespace::NamespaceQualification;
use crate::protocol::scan::{WireScanProfiles, MAX_BATCHED_SCAN_PROFILES, MAX_SCAN_PROFILES};

#[derive(Default)]
struct ScanCapture<'a> {
    source: bool,
    pruned_entries: bool,
    profiles: Option<&'a dyn NamespaceQualification>,
}

#[derive(Default)]
pub(super) struct ScanServe {
    pub(super) source: bool,
    pub(super) pruned_entries: bool,
    pub(super) profiles: bool,
    pub(super) profile_batches: bool,
}

/// Keys for a bounded positional trailer. Over-budget scans still complete on
/// the normal replay path; they just omit the profiles.
struct ProfileKeys {
    paths: Option<Vec<RelativePath>>,
    bytes: usize,
    limit: usize,
}

impl ProfileKeys {
    fn new(enabled: bool, batches: bool) -> Self {
        Self {
            paths: enabled.then(Vec::new),
            bytes: 0,
            limit: if batches {
                MAX_BATCHED_SCAN_PROFILES
            } else {
                MAX_SCAN_PROFILES
            },
        }
    }

    fn observe(&mut self, entry: &Entry) {
        let Some(paths) = &mut self.paths else { return };
        if !entry.is_directory() {
            return;
        }
        let bytes = self.bytes + entry.path.as_path().as_os_str().as_encoded_bytes().len();
        if paths.len() + 1 == self.limit || bytes > 1024 * 1024 {
            self.paths = None;
        } else {
            self.bytes = bytes;
            paths.push(entry.path.clone());
        }
    }
}

/// Capture a complete remote scan into private, bounded-memory scratch,
/// then expose its ordered replay as the engine's `EntryStream`.
///
/// No scan frames retain router capacity when this returns. Preflight may pause
/// replay for namespace, hash or ignore RPCs without blocking their responses
/// behind an unconsumed scan. Discovery failure returns no partial entry stream.
pub async fn request_scan(
    sender: &RouterSender,
    request: ScanRequest,
    peer: PlatformOs,
) -> Result<EntryStream> {
    request_scoped_scan(
        sender,
        request,
        WireScanScope::Tree,
        peer,
        ScanCapture::default(),
        |_| {},
    )
    .await
}

/// Inspect exactly one physical name under the negotiated root, without
/// enumerating siblings or descending into a selected directory.
pub async fn request_entry_scan(
    sender: &RouterSender,
    request: ScanRequest,
    path: RelativePath,
    peer: PlatformOs,
) -> Result<EntryStream> {
    request_observed_scan(sender, request, Some(path), peer, false, false, |_| {}).await
}

pub(super) async fn request_observed_scan(
    sender: &RouterSender,
    request: ScanRequest,
    selected: Option<RelativePath>,
    peer: PlatformOs,
    source: bool,
    pruned_entries: bool,
    observe: impl FnMut(&Entry),
) -> Result<EntryStream> {
    let pruned_entries = source && selected.is_none() && pruned_entries;
    let scope = match selected {
        Some(path) => {
            validate_selected_name(path.as_path())?;
            WireScanScope::Entry(encode_native_path(path.as_path())?)
        }
        None => WireScanScope::Tree,
    };
    request_scoped_scan(
        sender,
        request,
        scope,
        peer,
        ScanCapture {
            source,
            pruned_entries,
            profiles: None,
        },
        observe,
    )
    .await
}

pub(super) async fn request_profiled_scan(
    sender: &RouterSender,
    request: ScanRequest,
    peer: PlatformOs,
    namespace: &dyn NamespaceQualification,
    observe: impl FnMut(&Entry),
) -> Result<EntryStream> {
    request_scoped_scan(
        sender,
        request,
        WireScanScope::ProfiledTree,
        peer,
        ScanCapture {
            profiles: Some(namespace),
            ..Default::default()
        },
        observe,
    )
    .await
}

async fn request_scoped_scan(
    sender: &RouterSender,
    request: ScanRequest,
    scope: WireScanScope,
    peer: PlatformOs,
    mode: ScanCapture<'_>,
    observe: impl FnMut(&Entry),
) -> Result<EntryStream> {
    ensure_compatible_path_encoding(peer)?;
    let wire = scan_request_to_wire(request, scope)?;
    let inbox = sender.open_stream()?;
    if mode.source {
        inbox.expect_source_scan()?;
    }
    let stream_id = inbox.stream_id();
    require_data_stream(stream_id)?;

    let frame = Frame::new(
        FrameKind::ScanRequest,
        FrameFlags::empty(),
        stream_id,
        wire.encode()?,
    )?;
    sender.send(frame).await?;

    capture_entry_stream(inbox, sender, peer, mode, observe).await
}

/// Serve one peer-opened scan stream.
///
/// `EntryEnd` is an acknowledged stream boundary. Keeping the peer inbox alive
/// until its ACK arrives prevents a short-lived server/session from tearing down
/// the router while the final metadata frames are still queued for transport.
pub async fn serve_incoming_scan_rooted(
    rooted: RootedFs,
    incoming: IncomingStream,
    sender: &RouterSender,
    peer: PlatformOs,
) -> Result<()> {
    serve_incoming_scan_session(
        super::SessionRoot::Present(rooted),
        incoming,
        sender,
        peer,
        ScanServe::default(),
    )
    .await
}

pub(super) async fn serve_incoming_scan_session(
    root: super::SessionRoot,
    incoming: IncomingStream,
    sender: &RouterSender,
    peer: PlatformOs,
    mut mode: ScanServe,
) -> Result<()> {
    let IncomingStream { first, mut inbox } = incoming;
    let stream_id = inbox.stream_id();
    let first_frame = first.frame();
    require_stream(first_frame, stream_id)?;
    // Validate native selection before admitting ANY producer, including an
    // absent-preview response. Absence cannot turn a malformed path into success.
    let (request, selection, profiles) = decode_scan_request(first_frame, peer)?;
    if profiles
        && (!mode.profiles || mode.source || !matches!(root, super::SessionRoot::Present(_)))
    {
        return Err(
            ProtocolError::InvalidMessage("profiled scan was not enabled for this run").into(),
        );
    }
    mode.profiles = profiles;
    mode.pruned_entries = mode.source && selection.is_none() && mode.pruned_entries;
    // RootedFs scans resolve through held root descriptors without following
    // symlinks (root confinement); a follow-scan is not yet offered remotely.
    // The bit is rejected loudly rather than silently ignored so a client
    // never receives a different namespace than it asked for.
    if request.follow_symlinks {
        return Err(RemoteScanError::RemoteFollowUnsupported);
    }
    drop(first);

    match root {
        super::SessionRoot::Present(rooted) => {
            serve_scan(rooted, request, selection, sender, stream_id, mode).await?
        }
        super::SessionRoot::Pending(_) => {
            sender
                .send(Frame::new(
                    FrameKind::EntryEnd,
                    FrameFlags::ACK_REQUIRED,
                    stream_id,
                    bytes::Bytes::new(),
                )?)
                .await?;
        }
    }
    receive_scan_ack(&mut inbox, stream_id).await
}

#[cfg(test)]
pub async fn serve_incoming_scan(
    root: &Path,
    incoming: IncomingStream,
    sender: &RouterSender,
) -> Result<()> {
    let rooted = RootedFs::open(root.to_path_buf())
        .await
        .map_err(|error| RemoteScanError::LocalScan(Box::new(error)))?;
    serve_incoming_scan_rooted(rooted, incoming, sender, Platform::current().os).await
}

#[cfg(unix)]
async fn serve_scan(
    rooted: RootedFs,
    request: ScanRequest,
    selection: Option<RelativePath>,
    sender: &RouterSender,
    stream_id: StreamId,
    mode: ScanServe,
) -> Result<()> {
    require_data_stream(stream_id)?;
    let mut keys = ProfileKeys::new(mode.profiles, mode.profile_batches);
    let mut entries = match (selection, mode.source) {
        (None, false) => rooted.entry_stream(request),
        (Some(path), false) => rooted.selected_entry_stream(path, request),
        (None, true) => rooted.source_entry_stream(request),
        (Some(path), true) => rooted.selected_source_entry_stream(path, request),
    };

    let sent: Result<()> = tokio::select! {
        biased;
        error = sender.closed() => Err(RemoteScanError::Router(error)),
        result = async {
            while let Some(entry) = entries.next().await {
                let (kind, payload) = match entry {
                    Ok(entry) if entry.is_protected() => {
                        if !mode.pruned_entries {
                            continue;
                        }
                        let wire = PrunedEntry {
                            relative_path: encode_relative_path(entry.path.as_path())?,
                            kind: wire_entry_kind(entry.kind),
                        };
                        (FrameKind::PrunedEntry, wire.encode()?)
                    }
                    Ok(entry) => {
                        keys.observe(&entry);
                        (FrameKind::Entry, entry_to_wire(&entry)?.encode()?)
                    }
                    Err(error) if mode.source => {
                        let special = error.downcast::<SpecialFile>().map_err(RemoteScanError::LocalScan)?;
                        let wire = SpecialEntry {
                            relative_path: crate::remote::path::encode_relative_path(special.path.as_path())
                                .map_err(|error| RemoteScanError::LocalScan(Box::new(error)))?,
                            special_kind: special.kind,
                        };
                        (FrameKind::SpecialEntry, wire.encode()?)
                    }
                    Err(error) => return Err(RemoteScanError::LocalScan(error)),
                };
                let frame = Frame::new(kind, FrameFlags::empty(), stream_id, payload)?;
                sender.send(frame).await?;
            }
            Ok(())
        } => result,
    };
    let closed = entries.close().await.map_err(RemoteScanError::LocalScan);
    sent?;
    closed?;
    if let Some(paths) = keys.paths {
        sender.check_active()?;
        let raw =
            tokio::task::spawn_blocking(move || rooted.original_scan_profiles_blocking(&paths))
                .await
                .map_err(|error| RemoteScanError::LocalScan(Box::new(error)))?
                .map_err(|error| RemoteScanError::LocalScan(Box::new(error)))?;
        for batch in raw.chunks(MAX_SCAN_PROFILES) {
            sender
                .send(Frame::new(
                    FrameKind::ScanProfiles,
                    FrameFlags::empty(),
                    stream_id,
                    WireScanProfiles(batch.to_vec()).encode()?,
                )?)
                .await?;
        }
    }

    let end = Frame::new(
        FrameKind::EntryEnd,
        FrameFlags::ACK_REQUIRED,
        stream_id,
        bytes::Bytes::new(),
    )?;
    sender.send(end).await?;
    Ok(())
}

#[cfg(not(unix))]
async fn serve_scan(
    _rooted: RootedFs,
    _request: ScanRequest,
    _selection: Option<RelativePath>,
    _sender: &RouterSender,
    stream_id: StreamId,
    _mode: ScanServe,
) -> Result<()> {
    require_data_stream(stream_id)?;
    Err(RemoteScanError::LocalScan(Box::new(
        crate::rooted_fs::RootedFsError::UnsupportedPlatform,
    )))
}

async fn receive_scan_ack(inbox: &mut StreamInbox, stream_id: StreamId) -> Result<()> {
    let routed = inbox
        .recv()
        .await?
        .ok_or(RemoteScanError::UnexpectedStreamEnd {
            stream_id: stream_id.get(),
            expected: FrameKind::Ack,
        })?;
    let frame = routed.frame();
    require_stream(frame, stream_id)?;
    require_empty_flags(frame)?;
    if frame.kind() != FrameKind::Ack {
        return Err(RemoteScanError::UnexpectedFrame {
            expected: FrameKind::Ack,
            actual: frame.kind(),
        });
    }
    if !frame.payload().is_empty() {
        return Err(RemoteScanError::NonEmptyAck);
    }
    Ok(())
}

fn decode_scan_request(
    frame: &Frame,
    peer: PlatformOs,
) -> Result<(ScanRequest, Option<RelativePath>, bool)> {
    require_data_stream(frame.stream_id())?;
    require_empty_flags(frame)?;
    if frame.kind() != FrameKind::ScanRequest {
        return Err(RemoteScanError::UnexpectedFrame {
            expected: FrameKind::ScanRequest,
            actual: frame.kind(),
        });
    }
    let wire = WireScanRequest::decode(frame.payload())?;
    let request = wire_to_scan_request(&wire)?;
    let profiles = wire.scope == WireScanScope::ProfiledTree;
    let selection = match wire.scope {
        WireScanScope::Tree | WireScanScope::ProfiledTree => None,
        WireScanScope::Entry(path) => {
            let native = decode_native_path(path, peer)?;
            validate_selected_name(&native)?;
            Some(RelativePath::new(native)?)
        }
    };
    Ok((request, selection, profiles))
}

/// `EntryEnd` acknowledges completed discovery capture, not
/// reconciliation, mutation permission, or destination/source completion.
async fn capture_entry_stream(
    mut inbox: StreamInbox,
    sender: &RouterSender,
    peer: PlatformOs,
    mode: ScanCapture<'_>,
    mut observe: impl FnMut(&Entry),
) -> Result<EntryStream> {
    let stream_id = inbox.stream_id();
    require_data_stream(stream_id)?;
    ensure_compatible_path_encoding(peer)?;
    let mut capture = crate::engine::discovery::EntryCapture::new();
    let mut reservation = sender.reserve_scratch();
    let batches = mode
        .profiles
        .is_some_and(|namespace| namespace.wants_scan_profile_batches());
    let mut keys = ProfileKeys::new(mode.profiles.is_some(), batches);
    let mut profiles = Vec::new();
    loop {
        let routed = inbox
            .recv()
            .await?
            .ok_or(RemoteScanError::UnexpectedStreamEnd {
                stream_id: stream_id.get(),
                expected: FrameKind::EntryEnd,
            })?;
        let frame = routed.frame();
        require_stream(frame, stream_id)?;
        if !profiles.is_empty()
            && !matches!(frame.kind(), FrameKind::ScanProfiles | FrameKind::EntryEnd)
        {
            return Err(ProtocolError::InvalidMessage(
                "scan profile trailer must precede EntryEnd",
            )
            .into());
        }
        match frame.kind() {
            FrameKind::Entry => {
                require_empty_flags(frame)?;
                // Validate untrusted payloads before acknowledging capture.
                // Allow for the native record envelope and transcoding of
                // path bytes while charging each captured entry incrementally.
                reservation.grow(2 * frame.payload().len() as u64 + 128)?;
                let entry = wire_to_entry(WireEntry::decode(frame.payload())?, peer)?;
                drop(routed);
                capture.append(&entry).await?;
                keys.observe(&entry);
                observe(&entry);
            }
            FrameKind::SpecialEntry if mode.source => {
                require_empty_flags(frame)?;
                reservation.grow(2 * frame.payload().len() as u64 + 128)?;
                let special = SpecialEntry::decode(frame.payload())?;
                drop(routed);
                let path = crate::remote::path::decode_relative_path(special.relative_path, peer)
                    .map_err(|error| RemoteScanError::LocalScan(Box::new(error)))?;
                capture
                    .append_special(&SpecialFile {
                        path,
                        kind: special.special_kind,
                    })
                    .await?;
            }
            FrameKind::PrunedEntry if mode.pruned_entries => {
                require_empty_flags(frame)?;
                reservation.grow(2 * frame.payload().len() as u64 + 128)?;
                let pruned = PrunedEntry::decode(frame.payload())?;
                drop(routed);
                let entry = Entry::protected(
                    decode_relative_path(pruned.relative_path, peer)?,
                    native_entry_kind(pruned.kind),
                );
                capture.append(&entry).await?;
                observe(&entry);
            }
            FrameKind::ScanProfiles if mode.profiles.is_some() => {
                require_empty_flags(frame)?;
                let paths = keys.paths.as_ref().ok_or(ProtocolError::InvalidMessage(
                    "scan profile keys exceed budget",
                ))?;
                if !profiles.is_empty() && (!batches || profiles.len() % MAX_SCAN_PROFILES != 0) {
                    return Err(ProtocolError::InvalidMessage(
                        "unexpected scan profile continuation",
                    )
                    .into());
                }
                let raw = WireScanProfiles::decode(frame.payload())?.0;
                if profiles.len() + raw.len() > paths.len() + 1 {
                    return Err(ProtocolError::InvalidMessage(
                        "scan profile count exceeds directories",
                    )
                    .into());
                }
                profiles.extend(raw);
            }
            FrameKind::EntryEnd => {
                require_entry_end_flags(frame)?;
                if !frame.payload().is_empty() {
                    return Err(RemoteScanError::NonEmptyEntryEnd);
                }
                let profiled_paths = if profiles.is_empty() {
                    None
                } else {
                    let paths = keys
                        .paths
                        .take()
                        .ok_or(ProtocolError::InvalidMessage("missing scan profile keys"))?;
                    if profiles.len() != paths.len() + 1 {
                        return Err(ProtocolError::InvalidMessage(
                            "scan profile count does not match directories",
                        )
                        .into());
                    }
                    Some(paths)
                };
                drop(routed);
                let entries = capture.seal().await?;
                if let (Some(namespace), Some(paths)) = (mode.profiles, profiled_paths) {
                    namespace
                        .seed_scan_profiles(paths, profiles)
                        .map_err(|error| RemoteScanError::LocalScan(Box::new(error)))?;
                }
                sender
                    .send(Frame::new(
                        FrameKind::Ack,
                        FrameFlags::empty(),
                        stream_id,
                        bytes::Bytes::new(),
                    )?)
                    .await?;
                return Ok(entries.filter_map(move |entry| {
                    let _hold = &reservation;
                    std::future::ready(Some(entry))
                }));
            }
            actual => {
                return Err(RemoteScanError::UnexpectedFrame {
                    expected: FrameKind::Entry,
                    actual,
                });
            }
        }
    }
}

fn scan_request_to_wire(request: ScanRequest, scope: WireScanScope) -> Result<WireScanRequest> {
    let max_depth = request
        .max_depth
        .map(|depth| u32::try_from(depth).map_err(|_| RemoteScanError::DepthTooLarge(depth)))
        .transpose()?;
    Ok(WireScanRequest {
        scope,
        respect_gitignore: request.respect_gitignore,
        include_git_dir: request.include_git_dir,
        follow_symlinks: request.follow_symlinks,
        max_depth,
        unix_mode: request.metadata.unix_mode,
        symlink_target: request.metadata.symlink_target,
        identity: request.metadata.identity,
        hardlink_group: request.metadata.hardlink_group,
    })
}

fn wire_to_scan_request(request: &WireScanRequest) -> Result<ScanRequest> {
    let max_depth = request
        .max_depth
        .map(|depth| usize::try_from(depth).map_err(|_| RemoteScanError::UnsupportedDepth(depth)))
        .transpose()?;
    Ok(ScanRequest {
        respect_gitignore: request.respect_gitignore,
        include_git_dir: request.include_git_dir,
        follow_symlinks: request.follow_symlinks,
        max_depth,
        metadata: EntryMetadataRequest {
            unix_mode: request.unix_mode,
            symlink_target: request.symlink_target,
            identity: request.identity,
            hardlink_group: request.hardlink_group,
        },
    })
}

#[cfg(any(unix, test))]
fn entry_to_wire(entry: &Entry) -> Result<WireEntry> {
    Ok(WireEntry {
        path: encode_relative_path(entry.path.as_path())?,
        kind: wire_entry_kind(entry.kind),
        size: entry.size,
        modified_seconds: entry.modified.seconds(),
        modified_nanoseconds: entry.modified.nanoseconds(),
        unix_mode: entry.unix_mode,
        identity: entry.identity.map(|identity| *identity.as_bytes()),
        hardlink_group: entry.hardlink_group.map(|group| *group.as_bytes()),
        symlink_target: entry
            .symlink_target
            .as_deref()
            .map(encode_native_path)
            .transpose()?,
    })
}

fn wire_to_entry(entry: WireEntry, peer: PlatformOs) -> Result<Entry> {
    ensure_compatible_path_encoding(peer)?;
    let path = decode_relative_path(entry.path, peer)?;
    let modified = Timestamp::new(entry.modified_seconds, entry.modified_nanoseconds)?;
    let symlink_target = entry
        .symlink_target
        .map(|target| decode_native_path(target, peer))
        .transpose()?;

    Ok(Entry {
        path,
        kind: native_entry_kind(entry.kind),
        size: entry.size,
        modified,
        unix_mode: entry.unix_mode,
        symlink_target,
        identity: entry.identity.map(EntryIdentity::from_bytes),
        hardlink_group: entry.hardlink_group.map(EntryIdentity::from_bytes),
    })
}

#[cfg(any(unix, test))]
fn wire_entry_kind(kind: EntryKind) -> WireEntryKind {
    match kind {
        EntryKind::File => WireEntryKind::File,
        EntryKind::Directory => WireEntryKind::Directory,
        EntryKind::Symlink => WireEntryKind::Symlink,
    }
}

fn native_entry_kind(kind: WireEntryKind) -> EntryKind {
    match kind {
        WireEntryKind::File => EntryKind::File,
        WireEntryKind::Directory => EntryKind::Directory,
        WireEntryKind::Symlink => EntryKind::Symlink,
    }
}

fn require_data_stream(stream_id: StreamId) -> Result<()> {
    if stream_id.is_control() {
        Err(RemoteScanError::ControlStream)
    } else {
        Ok(())
    }
}

fn require_stream(frame: &Frame, stream_id: StreamId) -> Result<()> {
    if frame.stream_id() == stream_id {
        Ok(())
    } else {
        Err(RemoteScanError::StreamMismatch {
            expected: stream_id.get(),
            actual: frame.stream_id().get(),
        })
    }
}

fn require_empty_flags(frame: &Frame) -> Result<()> {
    if frame.flags().is_empty() {
        Ok(())
    } else {
        Err(RemoteScanError::FrameFlags {
            kind: frame.kind(),
            flags: frame.flags().bits(),
        })
    }
}

fn require_entry_end_flags(frame: &Frame) -> Result<()> {
    if frame.flags() == FrameFlags::ACK_REQUIRED {
        Ok(())
    } else {
        Err(RemoteScanError::EntryEndFlags {
            flags: frame.flags().bits(),
        })
    }
}

fn ensure_compatible_path_encoding(peer: PlatformOs) -> Result<()> {
    let local = Platform::current().os;
    if compatible_path_encoding(local, peer) {
        Ok(())
    } else {
        Err(RemoteScanError::UnsupportedPathEncoding { local, peer })
    }
}

fn compatible_path_encoding(local: PlatformOs, peer: PlatformOs) -> bool {
    matches!(
        (local, peer),
        (
            PlatformOs::Linux | PlatformOs::Macos,
            PlatformOs::Linux | PlatformOs::Macos
        ) | (PlatformOs::Windows, PlatformOs::Windows)
    )
}

#[cfg(unix)]
fn encode_relative_path(path: &Path) -> Result<RelativeWirePath> {
    use std::os::unix::ffi::OsStrExt;

    if path
        .components()
        .any(|component| !matches!(component, Component::Normal(_)))
    {
        return Err(RemoteScanError::InvalidPathComponent);
    }
    RelativeWirePath::from_components(path.components().filter_map(|component| match component {
        Component::Normal(name) => Some(name.as_bytes()),
        _ => None,
    }))
    .map_err(RemoteScanError::from)
}

#[cfg(all(windows, test))]
fn encode_relative_path(path: &Path) -> Result<RelativeWirePath> {
    use std::os::windows::ffi::OsStrExt;

    let mut encoded = Vec::new();
    for component in path.components() {
        let Component::Normal(name) = component else {
            return Err(RemoteScanError::InvalidPathComponent);
        };
        let mut bytes = Vec::new();
        for unit in name.encode_wide() {
            bytes.extend_from_slice(&unit.to_le_bytes());
        }
        encoded.push(bytes);
    }
    RelativeWirePath::from_components(encoded).map_err(RemoteScanError::from)
}

#[cfg(all(not(any(unix, windows)), test))]
fn encode_relative_path(_path: &Path) -> Result<RelativeWirePath> {
    Err(RemoteScanError::UnsupportedPathEncoding {
        local: Platform::current().os,
        peer: Platform::current().os,
    })
}

fn decode_relative_path(path: RelativeWirePath, peer: PlatformOs) -> Result<RelativePath> {
    let mut native = PathBuf::new();
    for component in path.components() {
        let name = decode_native_component(component, peer)?;
        validate_native_component(&name)?;
        native.push(name);
    }
    RelativePath::new(native).map_err(RemoteScanError::from)
}

fn validate_selected_name(path: &Path) -> Result<()> {
    let name = path.as_os_str();
    let mut components = path.components();
    match (components.next(), components.next()) {
        // Comparing the spelling also rejects normalized separators and `a/.`.
        (Some(Component::Normal(component)), None) if component == name => Ok(()),
        _ => Err(RemoteScanError::InvalidPathComponent),
    }
}

fn validate_native_component(component: &OsStr) -> Result<()> {
    let mut components = Path::new(component).components();
    match (components.next(), components.next()) {
        (Some(Component::Normal(_)), None) => Ok(()),
        _ => Err(RemoteScanError::InvalidPathComponent),
    }
}

#[cfg(unix)]
fn decode_native_component(bytes: &[u8], peer: PlatformOs) -> Result<OsString> {
    use std::os::unix::ffi::OsStringExt;

    ensure_compatible_path_encoding(peer)?;
    if bytes.contains(&0) {
        return Err(RemoteScanError::PathContainsNul);
    }
    Ok(OsString::from_vec(bytes.to_vec()))
}

#[cfg(windows)]
fn decode_native_component(bytes: &[u8], peer: PlatformOs) -> Result<OsString> {
    use std::os::windows::ffi::OsStringExt;

    ensure_compatible_path_encoding(peer)?;
    if bytes.len() % 2 != 0 {
        return Err(RemoteScanError::InvalidPathComponent);
    }
    let units = bytes
        .chunks_exact(2)
        .map(|chunk| u16::from_le_bytes([chunk[0], chunk[1]]))
        .collect::<Vec<_>>();
    if units.contains(&0) {
        return Err(RemoteScanError::PathContainsNul);
    }
    Ok(OsString::from_wide(&units))
}

#[cfg(not(any(unix, windows)))]
fn decode_native_component(_bytes: &[u8], peer: PlatformOs) -> Result<OsString> {
    Err(RemoteScanError::UnsupportedPathEncoding {
        local: Platform::current().os,
        peer,
    })
}

#[cfg(unix)]
fn encode_native_path(path: &Path) -> Result<WirePath> {
    use std::os::unix::ffi::OsStrExt;

    WirePath::new(path.as_os_str().as_bytes().to_vec()).map_err(RemoteScanError::from)
}

#[cfg(windows)]
fn encode_native_path(path: &Path) -> Result<WirePath> {
    use std::os::windows::ffi::OsStrExt;

    let mut bytes = Vec::new();
    for unit in path.as_os_str().encode_wide() {
        bytes.extend_from_slice(&unit.to_le_bytes());
    }
    WirePath::new(bytes).map_err(RemoteScanError::from)
}

#[cfg(not(any(unix, windows)))]
fn encode_native_path(_path: &Path) -> Result<WirePath> {
    Err(RemoteScanError::UnsupportedPathEncoding {
        local: Platform::current().os,
        peer: Platform::current().os,
    })
}

#[cfg(unix)]
fn decode_native_path(path: WirePath, peer: PlatformOs) -> Result<PathBuf> {
    use std::os::unix::ffi::OsStringExt;

    ensure_compatible_path_encoding(peer)?;
    let bytes = path.into_bytes();
    if bytes.contains(&0) {
        return Err(RemoteScanError::PathContainsNul);
    }
    Ok(PathBuf::from(OsString::from_vec(bytes.to_vec())))
}

#[cfg(windows)]
fn decode_native_path(path: WirePath, peer: PlatformOs) -> Result<PathBuf> {
    use std::os::windows::ffi::OsStringExt;

    ensure_compatible_path_encoding(peer)?;
    let bytes = path.into_bytes();
    if bytes.len() % 2 != 0 {
        return Err(RemoteScanError::InvalidPathComponent);
    }
    let units = bytes
        .chunks_exact(2)
        .map(|chunk| u16::from_le_bytes([chunk[0], chunk[1]]))
        .collect::<Vec<_>>();
    if units.contains(&0) {
        return Err(RemoteScanError::PathContainsNul);
    }
    Ok(PathBuf::from(OsString::from_wide(&units)))
}

#[cfg(not(any(unix, windows)))]
fn decode_native_path(_path: WirePath, peer: PlatformOs) -> Result<PathBuf> {
    Err(RemoteScanError::UnsupportedPathEncoding {
        local: Platform::current().os,
        peer,
    })
}

#[cfg(all(test, unix))]
#[path = "selected_scan_tests.rs"]
mod selected_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::remote::router::{FrameRouter, RouterConfig, RouterRole};
    use crate::remote::{client_handshake, server_handshake};

    #[test]
    fn scan_request_round_trip_matches_engine_request() {
        let request = ScanRequest {
            respect_gitignore: true,
            include_git_dir: true,
            follow_symlinks: false,
            max_depth: Some(7),
            metadata: EntryMetadataRequest {
                unix_mode: true,
                symlink_target: true,
                identity: true,
                hardlink_group: true,
            },
        };
        let decoded =
            wire_to_scan_request(&scan_request_to_wire(request, WireScanScope::Tree).unwrap())
                .unwrap();
        assert_eq!(decoded, request);
    }

    #[test]
    fn rejects_cross_family_ordering() {
        let peer = match Platform::current().os {
            PlatformOs::Windows => PlatformOs::Linux,
            _ => PlatformOs::Windows,
        };
        assert!(matches!(
            ensure_compatible_path_encoding(peer),
            Err(RemoteScanError::UnsupportedPathEncoding { .. })
        ));
    }

    #[tokio::test]
    async fn handshake_and_routed_scan_stream_ordered_entries() {
        let root = tempfile::TempDir::new().unwrap();
        std::fs::create_dir(root.path().join("dir")).unwrap();
        std::fs::write(root.path().join("a"), b"a").unwrap();
        std::fs::write(root.path().join("dir").join("b"), b"b").unwrap();

        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let (mut client_reader, mut client_writer) = tokio::io::split(client_io);
        let (mut server_reader, mut server_writer) = tokio::io::split(server_io);

        let server = tokio::spawn(async move {
            let opened = server_handshake(&mut server_reader, &mut server_writer)
                .await
                .unwrap();
            let mut router = FrameRouter::start(
                server_reader,
                server_writer,
                RouterRole::Server,
                RouterConfig::default(),
            )
            .unwrap();
            let incoming = router.incoming().recv().await.unwrap().unwrap();
            let sender = router.sender();
            serve_incoming_scan(&opened.root, incoming, &sender)
                .await
                .unwrap();
        });

        let session = client_handshake(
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
        let router = FrameRouter::start(
            client_reader,
            client_writer,
            RouterRole::Client,
            RouterConfig::default(),
        )
        .unwrap();
        let sender = router.sender();

        let request = ScanRequest {
            respect_gitignore: false,

            follow_symlinks: false,
            include_git_dir: false,
            max_depth: None,
            metadata: EntryMetadataRequest {
                unix_mode: cfg!(unix),
                symlink_target: true,
                identity: true,
                hardlink_group: false,
            },
        };
        let mut entries = request_scan(&sender, request, session.server.platform.os)
            .await
            .unwrap();
        let mut paths = Vec::new();
        while let Some(entry) = entries.next().await {
            paths.push(entry.unwrap().path.as_path().to_path_buf());
        }
        server.await.unwrap();

        assert_eq!(
            paths,
            vec![
                PathBuf::from("a"),
                PathBuf::from("dir"),
                PathBuf::from("dir/b")
            ]
        );
    }
}
