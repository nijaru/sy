//! Read-only destination qualification. Native effects retain the server's
//! original catalogue; a returned profile is only collision-preflight input.
use crate::engine::controller::PreflightStop;
use crate::engine::domain::{EntryIdentity, RelativePath};
use crate::engine::namespace::{
    NamespaceParent, NamespaceQualification, NamespaceSemantics, SpellingLookup,
};
use crate::protocol::{
    CapabilitySet, Frame, FrameFlags, FrameKind, PlatformOs, ProtocolError, RelativeWirePath,
    ResolvedOperand, StreamId, WireMountCapabilities, WireNamespaceParent, WireNamespaceRequest,
    WireNamespaceResult, MAX_NAMESPACE_PARENTS, MAX_NAMESPACE_PARENT_BYTES,
};
use crate::remote::path::{
    decode_relative_path, encode_relative_path, ensure_compatible_path_encoding, RemotePathError,
};
use crate::remote::router::{IncomingStream, RouterSender, SharedRouterError, StreamInbox};
use futures::{stream::FuturesOrdered, StreamExt};
use std::collections::{BTreeSet, HashMap};
use std::path::Path;
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};

#[derive(Debug, thiserror::Error)]
pub enum NamespaceRpcError {
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Protocol(#[from] ProtocolError),
    #[error(transparent)]
    Path(#[from] RemotePathError),
    #[error(transparent)]
    Native(#[from] crate::rooted_fs::RootedFsError),
    #[error(transparent)]
    Qualification(#[from] crate::engine::namespace::NamespacePreflightError),
    #[error("could not qualify destination parent {path}: {source}")]
    BatchParent {
        path: RelativePath,
        source: crate::engine::namespace::NamespacePreflightError,
    },
    #[error("namespace router failed: {0}")]
    Router(#[from] SharedRouterError),
    #[error("remote namespace request refused: {0}")]
    Peer(String),
    #[error("namespace stream ended before {0:?}")]
    MissingFrame(FrameKind),
}

type Result<T> = std::result::Result<T, NamespaceRpcError>;

/// Upper bound on client-side retention of observed destination parent
/// profiles. Retaining a non-uniform parent's observed profile avoids
/// re-qualifying it for every child entry.
/// Parents beyond this bound fall back to re-qualifying (the previous
/// behavior), so a pathological tree cannot grow the cache without limit.
const PROFILE_CACHE_LIMIT: usize = 32 * 1024;

#[derive(Clone)]
pub(super) struct NamespaceHandler {
    pub(super) authority: Arc<dyn NamespaceQualification>,
    pub(super) sender: RouterSender,
    pub(super) peer: PlatformOs,
    pub(super) resolved: ResolvedOperand,
    pub(super) tree_spelling: bool,
    pub(super) parent_batch: bool,
    pub(super) new_parent_batch: bool,
    pub(super) seal_writes: bool,
}

#[derive(Clone, Copy)]
enum ParentBatchKind {
    Observed,
    New,
}

impl NamespaceHandler {
    pub(super) async fn serve(&self, incoming: IncomingStream) -> Result<()> {
        let (request, inbox) = decode_request(incoming)?;
        if !self.tree_spelling
            && matches!(
                request,
                WireNamespaceRequest::LookupSpelling(_)
                    | WireNamespaceRequest::ProveSpelling { .. }
            )
        {
            return Err(ProtocolError::InvalidMessage(
                "tree spelling was not enabled for this run",
            )
            .into());
        }
        let backup = matches!(&request, WireNamespaceRequest::QualifyBackup(_));
        let reply = match request {
            WireNamespaceRequest::Begin => {
                return Err(ProtocolError::InvalidMessage(
                    "namespace begin bypassed drain barrier",
                )
                .into());
            }
            WireNamespaceRequest::Qualify(parent) | WireNamespaceRequest::QualifyBackup(parent) => {
                let parent = match parent {
                    WireNamespaceParent::Root => NamespaceParent::Root,
                    WireNamespaceParent::Directory(path) => {
                        if !backup && matches!(self.resolved, ResolvedOperand::Entry { .. }) {
                            return Err(ProtocolError::InvalidMessage(
                                "selected leaf namespace query escaped its containing root",
                            )
                            .into());
                        }
                        NamespaceParent::Directory(decode_relative_path(path, self.peer)?)
                    }
                };
                let root = matches!(parent, NamespaceParent::Root);
                let semantics = self.authority.qualify(parent.clone()).await?;
                let mount = self.authority.wire_mount(parent).await?;
                if !backup
                    && root
                    && self.authority.uniform_semantics() == Some(semantics)
                    && self.authority.uniform_wire_mount() == Some(mount)
                {
                    WireNamespaceResult::QualifiedUniform(semantics.into(), mount)
                } else {
                    WireNamespaceResult::Qualified(semantics.into(), mount)
                }
            }
            WireNamespaceRequest::QualifyParents(paths) => {
                self.qualify_parents(paths, inbox.stream_id(), ParentBatchKind::Observed)
                    .await?
            }
            WireNamespaceRequest::QualifyNewParents(paths) => {
                self.qualify_parents(paths, inbox.stream_id(), ParentBatchKind::New)
                    .await?
            }
            WireNamespaceRequest::QualifyUniform(paths) => {
                if matches!(self.resolved, ResolvedOperand::Entry { .. }) {
                    return Err(ProtocolError::InvalidMessage(
                        "selected leaf namespace query escaped its containing root",
                    )
                    .into());
                }
                let profile =
                    self.authority
                        .uniform_semantics()
                        .ok_or(ProtocolError::InvalidMessage(
                            "namespace is no longer uniform",
                        ))?;
                let mount =
                    self.authority
                        .uniform_wire_mount()
                        .ok_or(ProtocolError::InvalidMessage(
                            "namespace is no longer uniform",
                        ))?;
                for path in paths {
                    self.sender.check_active()?;
                    let parent = NamespaceParent::Directory(decode_relative_path(path, self.peer)?);
                    if self.authority.qualify(parent.clone()).await? != profile
                        || self.authority.wire_mount(parent).await? != mount
                    {
                        return Err(ProtocolError::InvalidMessage(
                            "namespace uniform profile changed",
                        )
                        .into());
                    }
                }
                if self.authority.uniform_semantics() != Some(profile)
                    || self.authority.uniform_wire_mount() != Some(mount)
                {
                    return Err(ProtocolError::InvalidMessage(
                        "namespace uniform filesystem changed",
                    )
                    .into());
                }
                WireNamespaceResult::UniformRegistered
            }
            WireNamespaceRequest::CheckCopiedRootCreate => {
                self.authority.qualify_copied_root_create().await?;
                WireNamespaceResult::ParentsWritable
            }
            WireNamespaceRequest::ValidateBackupAddress(path) => {
                let path = decode_relative_path(path, self.peer)?;
                self.authority.qualify_namespace_write(&path).await?;
                self.authority.validate_backup_address(path).await?;
                WireNamespaceResult::BackupAddressValidated
            }
            WireNamespaceRequest::CheckParentsWrite(paths) => {
                self.check_parents_write(paths).await?;
                WireNamespaceResult::ParentsWritable
            }
            WireNamespaceRequest::BackupInputSize(path, identity) => {
                let path = decode_relative_path(path, self.peer)?;
                if let ResolvedOperand::Entry { name } = &self.resolved {
                    if super::operand::decode_name(name.clone()).map_err(std::io::Error::other)?
                        != path
                    {
                        return Err(ProtocolError::InvalidMessage(
                            "backup input escaped selected operand",
                        )
                        .into());
                    }
                }
                let size = self
                    .authority
                    .backup_input_size(&crate::engine::delete_plan::DeleteAction {
                        path,
                        kind: crate::engine::domain::EntryKind::File,
                        identity: Some(crate::engine::domain::EntryIdentity::from_bytes(identity)),
                    })
                    .await?;
                WireNamespaceResult::BackupSize(size)
            }
            WireNamespaceRequest::LookupSpelling(path) => {
                let path = decode_relative_path(path, self.peer)?;
                let binding = match self.authority.lookup_tree_spelling(&path).await? {
                    Some(binding) => Some((
                        encode_relative_path(binding.observed.as_path())?,
                        *binding.identity.as_bytes(),
                    )),
                    None => None,
                };
                WireNamespaceResult::SpellingLookup(binding)
            }
            WireNamespaceRequest::ProveSpelling {
                old,
                desired,
                identity,
            } => {
                let old = decode_relative_path(old, self.peer)?;
                let desired = decode_relative_path(desired, self.peer)?;
                self.authority
                    .prove_tree_spelling(&old, &desired, EntryIdentity::from_bytes(identity))
                    .await?;
                WireNamespaceResult::SpellingProved
            }
            WireNamespaceRequest::Seal => {
                self.authority.seal().await?;
                WireNamespaceResult::Sealed
            }
            WireNamespaceRequest::SealWithWrites(paths) => {
                if !self.seal_writes {
                    return Err(ProtocolError::InvalidMessage(
                        "combined namespace seal was not enabled for this session",
                    )
                    .into());
                }
                self.check_parents_write(paths).await?;
                self.sender.check_active()?;
                self.authority.seal().await?;
                WireNamespaceResult::Sealed
            }
        };
        reply_and_ack(&self.sender, inbox, reply).await
    }

    async fn check_parents_write(&self, paths: Vec<RelativeWirePath>) -> Result<()> {
        let mut decoded = Vec::with_capacity(paths.len());
        for path in paths {
            self.sender.check_active()?;
            decoded.push(decode_relative_path(path, self.peer)?);
        }
        self.authority.qualify_namespace_writes(&decoded).await?;
        Ok(())
    }

    async fn qualify_parents(
        &self,
        paths: Vec<RelativeWirePath>,
        stream: StreamId,
        kind: ParentBatchKind,
    ) -> Result<WireNamespaceResult> {
        let enabled = match kind {
            ParentBatchKind::Observed => self.parent_batch,
            ParentBatchKind::New => self.new_parent_batch,
        };
        if !enabled || self.tree_spelling || self.resolved != ResolvedOperand::Tree {
            return Err(ProtocolError::InvalidMessage(
                "parent batching was not enabled for this run",
            )
            .into());
        }
        let paths = paths
            .into_iter()
            .map(|path| decode_relative_path(path, self.peer))
            .collect::<std::result::Result<Vec<_>, _>>()?;
        let mut profiles = Vec::with_capacity(paths.len());
        for path in paths {
            self.sender.check_active()?;
            // Do not race transport closure against this admitted native walk.
            let qualified = match kind {
                ParentBatchKind::Observed => self.authority.wire_qualify_observed_parent(&path),
                ParentBatchKind::New => self.authority.wire_qualify_new_parent(&path),
            };
            match qualified.await {
                Ok(profile) => profiles.push(profile),
                Err(source) => {
                    let error = NamespaceRpcError::BatchParent { path, source };
                    self.sender
                        .flush_stream_error(stream, &error.to_string())
                        .await;
                    return Err(error);
                }
            }
        }
        Ok(WireNamespaceResult::QualifiedParents(profiles))
    }
}

/// Decode and release the opener's shared frame/byte permits before waiting
/// for filesystem work or for other handlers at a run boundary.
pub(super) fn decode_request(
    incoming: IncomingStream,
) -> Result<(WireNamespaceRequest, StreamInbox)> {
    let IncomingStream { first, inbox } = incoming;
    require_frame(
        first.frame(),
        inbox.stream_id(),
        FrameKind::NamespaceRequest,
        FrameFlags::FINAL,
    )?;
    let request = WireNamespaceRequest::decode(first.frame().payload())?;
    drop(first);
    Ok((request, inbox))
}

pub(super) async fn reply_and_ack(
    sender: &RouterSender,
    mut inbox: StreamInbox,
    reply: WireNamespaceResult,
) -> Result<()> {
    let id = inbox.stream_id();
    sender
        .send(Frame::new(
            FrameKind::NamespaceResult,
            FrameFlags::FINAL | FrameFlags::ACK_REQUIRED,
            id,
            reply.encode()?,
        )?)
        .await?;
    let ack = receive(&mut inbox, FrameKind::Ack).await?;
    require_frame(ack.frame(), id, FrameKind::Ack, FrameFlags::empty())?;
    if !ack.frame().payload().is_empty() {
        return Err(
            ProtocolError::InvalidMessage("namespace acknowledgement has a payload").into(),
        );
    }
    Ok(())
}

pub(super) async fn begin(
    sender: RouterSender,
    peer: PlatformOs,
    selected_leaf: bool,
    pending_root: bool,
    capabilities: CapabilitySet,
) -> Result<RemoteNamespaceQualification> {
    let can_batch = !pending_root
        && !selected_leaf
        && capabilities.contains(CapabilitySet::NAMESPACE_PARENT_BATCH);
    let can_batch_new = capabilities.contains(CapabilitySet::NAMESPACE_NEW_PARENT_BATCH);
    // The peer may not have an idle timeout even if we do.
    let no_timeout = !sender.has_idle_timeout();
    let (tree_spelling, parent_batch, new_parent_batch) =
        request_checked(&sender, WireNamespaceRequest::Begin, |reply| match reply {
            WireNamespaceResult::Begun => Ok((false, false, false)),
            WireNamespaceResult::BegunWithSpelling
                if capabilities.contains(CapabilitySet::TREE_SPELLING)
                    && !selected_leaf
                    && peer == PlatformOs::Macos =>
            {
                Ok((true, false, false))
            }
            WireNamespaceResult::BegunNonUniform if can_batch => {
                Ok((false, no_timeout, no_timeout && can_batch_new))
            }
            WireNamespaceResult::BegunUniformNewParents
                if can_batch
                    && can_batch_new
                    && capabilities.contains(CapabilitySet::NAMESPACE_UNIFORM_NEW_PARENTS) =>
            {
                Ok((false, false, no_timeout))
            }
            _ => Err(ProtocolError::InvalidMessage("namespace begin got wrong-phase reply").into()),
        })
        .await?;
    let scan_profiles =
        parent_batch && capabilities.contains(CapabilitySet::NAMESPACE_SCAN_PROFILES);
    Ok(RemoteNamespaceQualification {
        sender,
        peer,
        backup: false,
        selected_leaf,
        tree_spelling,
        parent_batch,
        new_parent_batch,
        scan_profiles,
        scan_profile_batches: scan_profiles
            && capabilities.contains(CapabilitySet::NAMESPACE_SCAN_PROFILE_BATCHES),
        seal_writes: no_timeout && capabilities.contains(CapabilitySet::NAMESPACE_SEAL_WRITES),
        pending_copied_root: false,
        planning: Mutex::new(PlanningState::default()),
        #[cfg(unix)]
        mount_policy: Default::default(),
    })
}

/// The owning ClientRemoteSession must outlive preflight and execution. This
/// handle cannot establish or refresh native destination observations itself.
pub(super) struct RemoteNamespaceQualification {
    sender: RouterSender,
    peer: PlatformOs,
    backup: bool,
    selected_leaf: bool,
    tree_spelling: bool,
    parent_batch: bool,
    new_parent_batch: bool,
    scan_profiles: bool,
    scan_profile_batches: bool,
    seal_writes: bool,
    pending_copied_root: bool,
    planning: Mutex<PlanningState>,
    #[cfg(unix)]
    mount_policy: crate::rooted_fs::DestinationMountPolicy,
}

#[derive(Default)]
struct PlanningCache {
    profile: Option<(NamespaceSemantics, WireMountCapabilities)>,
    recent: Option<(NamespaceParent, (NamespaceSemantics, WireMountCapabilities))>,
    profiles: HashMap<NamespaceParent, CachedParentProfile>,
    writable_parent: Option<NamespaceParent>,
    new_parents_qualified: bool,
    root_write_queued: bool,
    uniform: ParentBatch,
    writable: ParentBatch,
    spool: Option<tokio::fs::File>,
    reservation: Option<super::scratch::ScratchReservation>,
    spool_bytes: u64,
    batches: u64,
}

#[derive(Clone, Copy)]
struct CachedParentProfile {
    profile: (NamespaceSemantics, WireMountCapabilities),
    missing_from_root: bool,
}

enum PlanningState {
    Ready(Box<PlanningCache>),
    InFlight,
    Sealed,
    Failed,
}

impl Default for PlanningState {
    fn default() -> Self {
        Self::Ready(Box::default())
    }
}

/// The single planning driver owns the cache through I/O. An error or a
/// cancelled future must not make partially drained state available again.
struct PlanningLease<'a> {
    slot: &'a Mutex<PlanningState>,
    cache: Option<Box<PlanningCache>>,
}

impl PlanningLease<'_> {
    fn cache(&mut self) -> &mut PlanningCache {
        self.cache.as_deref_mut().expect("active planning lease")
    }

    fn ready<T>(mut self, value: T) -> T {
        let cache = self.cache.take().expect("active planning lease");
        *self.slot.lock().unwrap() = PlanningState::Ready(cache);
        value
    }

    fn seal(mut self) {
        self.cache.take();
        *self.slot.lock().unwrap() = PlanningState::Sealed;
    }
}

impl Drop for PlanningLease<'_> {
    fn drop(&mut self) {
        if self.cache.is_some() {
            *self.slot.lock().unwrap() = PlanningState::Failed;
        }
    }
}

#[derive(Default)]
struct ParentBatch {
    paths: Vec<RelativeWirePath>,
    bytes: usize,
}

impl ParentBatch {
    fn push(&mut self, path: RelativeWirePath) -> Option<Vec<RelativeWirePath>> {
        let bytes = path.as_encoded().len() + 3;
        let full = if self.paths.len() == MAX_NAMESPACE_PARENTS
            || self.bytes + bytes > MAX_NAMESPACE_PARENT_BYTES
        {
            self.take()
        } else {
            None
        };
        self.bytes += bytes;
        self.paths.push(path);
        full
    }

    fn take(&mut self) -> Option<Vec<RelativeWirePath>> {
        self.bytes = 0;
        (!self.paths.is_empty()).then(|| std::mem::take(&mut self.paths))
    }
}

impl PlanningCache {
    fn install_parent_profiles(
        &mut self,
        profiles: Vec<(NamespaceParent, crate::protocol::WireParentProfile)>,
        kind: ParentBatchKind,
    ) {
        for (parent, (semantics, mount)) in profiles {
            if self.profiles.len() == PROFILE_CACHE_LIMIT {
                break;
            }
            let missing_from_root = matches!(kind, ParentBatchKind::New);
            self.profiles.insert(
                parent,
                CachedParentProfile {
                    profile: (semantics.into(), mount),
                    missing_from_root,
                },
            );
            self.new_parents_qualified |= missing_from_root;
        }
    }

    async fn spill(&mut self, sender: &RouterSender, batch: WireNamespaceRequest) -> Result<()> {
        let payload = batch.encode()?;
        self.reservation
            .get_or_insert_with(|| sender.reserve_scratch())
            .grow(payload.len() as u64 + 4)?;
        if self.spool.is_none() {
            let file = tokio::task::spawn_blocking(tempfile::tempfile)
                .await
                .map_err(|error| std::io::Error::other(error.to_string()))??;
            self.spool = Some(tokio::fs::File::from_std(file));
        }
        let file = self.spool.as_mut().expect("spool initialized above");
        file.write_u32(
            u32::try_from(payload.len())
                .map_err(|_| ProtocolError::InvalidMessage("namespace batch length overflow"))?,
        )
        .await?;
        file.write_all(&payload).await?;
        self.spool_bytes = self
            .spool_bytes
            .checked_add(payload.len() as u64 + 4)
            .ok_or(ProtocolError::InvalidMessage(
                "namespace spool length overflow",
            ))?;
        self.batches = self
            .batches
            .checked_add(1)
            .ok_or(ProtocolError::InvalidMessage(
                "namespace batch count overflow",
            ))?;
        Ok(())
    }
}

impl RemoteNamespaceQualification {
    async fn send_parent_batch(&self, batch: WireNamespaceRequest) -> Result<()> {
        let expected = match &batch {
            WireNamespaceRequest::QualifyUniform(_) => WireNamespaceResult::UniformRegistered,
            WireNamespaceRequest::CheckParentsWrite(_) => WireNamespaceResult::ParentsWritable,
            _ => return Err(ProtocolError::InvalidMessage("invalid namespace spool batch").into()),
        };
        request_checked(&self.sender, batch, |reply| {
            if reply != expected {
                return Err(ProtocolError::InvalidMessage(
                    "namespace registration got wrong-phase reply",
                )
                .into());
            }
            Ok(())
        })
        .await
    }

    fn preflight_batch_window(&self) -> usize {
        // The new-parent extension identifies peers that support this phase's
        // multiplexed preflight. Keep the legacy path and explicit timeout
        // behavior single-stream.
        if self.new_parent_batch {
            self.sender.preflight_window().get()
        } else {
            1
        }
    }

    async fn flush_parents(&self, cache: &mut PlanningCache) -> Result<()> {
        // These checks need to complete before seal, not before processing the
        // next entry. Wide trees spill both kinds of batches to one file.
        let window = self.preflight_batch_window();
        let mut requests = FuturesOrdered::new();
        if let Some(file) = &mut cache.spool {
            file.flush().await?;
            if file.metadata().await?.len() != cache.spool_bytes {
                return Err(ProtocolError::InvalidMessage("namespace spool extent changed").into());
            }
            file.seek(std::io::SeekFrom::Start(0)).await?;
            let mut consumed = 0_u64;
            for _ in 0..cache.batches {
                let length = file.read_u32().await? as usize;
                if length == 0 || length > crate::protocol::MAX_WIRE_PATH_BYTES + 5 {
                    return Err(ProtocolError::InvalidMessage(
                        "namespace spool batch exceeds bound",
                    )
                    .into());
                }
                let mut payload = vec![0; length];
                file.read_exact(&mut payload).await?;
                requests.push_back(self.send_parent_batch(WireNamespaceRequest::decode(&payload)?));
                if requests.len() == window {
                    requests
                        .next()
                        .await
                        .expect("a full batch queue is nonempty")?;
                }
                consumed += length as u64 + 4;
            }
            if consumed != cache.spool_bytes {
                return Err(ProtocolError::InvalidMessage("namespace spool count changed").into());
            }
        }
        for batch in [
            cache
                .uniform
                .take()
                .map(WireNamespaceRequest::QualifyUniform),
            cache
                .writable
                .take()
                .map(WireNamespaceRequest::CheckParentsWrite),
        ]
        .into_iter()
        .flatten()
        {
            requests.push_back(self.send_parent_batch(batch));
            if requests.len() == window {
                requests
                    .next()
                    .await
                    .expect("a full batch queue is nonempty")?;
            }
        }
        while let Some(result) = requests.next().await {
            result?;
        }
        cache.spool.take();
        cache.reservation.take();
        cache.batches = 0;
        cache.spool_bytes = 0;
        Ok(())
    }
}

pub(super) fn backup(sender: RouterSender, peer: PlatformOs) -> RemoteNamespaceQualification {
    RemoteNamespaceQualification {
        sender,
        peer,
        backup: true,
        selected_leaf: false,
        tree_spelling: false,
        parent_batch: false,
        new_parent_batch: false,
        scan_profiles: false,
        scan_profile_batches: false,
        seal_writes: false,
        pending_copied_root: false,
        planning: Mutex::new(PlanningState::default()),
        #[cfg(unix)]
        mount_policy: Default::default(),
    }
}

impl RemoteNamespaceQualification {
    fn planning_lease(&self) -> Result<PlanningLease<'_>> {
        let mut slot = self.planning.lock().unwrap();
        let phase = match &*slot {
            PlanningState::Ready(_) => {
                let PlanningState::Ready(cache) =
                    std::mem::replace(&mut *slot, PlanningState::InFlight)
                else {
                    unreachable!("the planning slot is locked")
                };
                return Ok(PlanningLease {
                    slot: &self.planning,
                    cache: Some(cache),
                });
            }
            PlanningState::InFlight => "namespace planning operation already in flight",
            PlanningState::Sealed => "namespace planning is already sealed",
            PlanningState::Failed => "namespace planning has failed",
        };
        Err(ProtocolError::InvalidMessage(phase).into())
    }

    pub(super) fn with_pending_copied_root(mut self, pending_copied_root: bool) -> Self {
        self.pending_copied_root = pending_copied_root;
        self
    }

    #[cfg(unix)]
    pub(super) fn with_mount_policy(
        mut self,
        policy: crate::rooted_fs::DestinationMountPolicy,
    ) -> Self {
        self.mount_policy = policy;
        self
    }

    async fn profile(
        &self,
        native_parent: NamespaceParent,
    ) -> Result<(NamespaceSemantics, WireMountCapabilities)> {
        let parent = native_parent.clone();
        ensure_compatible_path_encoding(self.peer)?;
        if self.selected_leaf && matches!(parent, NamespaceParent::Directory(_)) {
            return Err(ProtocolError::InvalidMessage(
                "selected leaf namespace query escaped its containing root",
            )
            .into());
        }
        let root = matches!(parent, NamespaceParent::Root);
        let parent = match parent {
            NamespaceParent::Root => WireNamespaceParent::Root,
            NamespaceParent::Directory(path) => {
                WireNamespaceParent::Directory(encode_relative_path(path.as_path())?)
            }
        };
        let mut lease = self.planning_lease()?;
        let cache = lease.cache();
        if let Some((previous, profile)) = &cache.recent {
            if *previous == native_parent {
                let profile = *profile;
                return Ok(lease.ready(profile));
            }
        }
        // Individually qualified parents are already registered natively,
        // including proved-absent parents on a uniform destination.
        if let Some(cached) = cache.profiles.get(&native_parent) {
            let profile = cached.profile;
            cache.recent = Some((native_parent, profile));
            return Ok(lease.ready(profile));
        }
        if let Some(profile) = cache.profile {
            if let WireNamespaceParent::Directory(path) = parent {
                if let Some(full) = cache.uniform.push(path) {
                    cache
                        .spill(&self.sender, WireNamespaceRequest::QualifyUniform(full))
                        .await?;
                }
            }
            cache.recent = Some((native_parent, profile));
            return Ok(lease.ready(profile));
        }
        let message = if self.backup {
            WireNamespaceRequest::QualifyBackup(parent)
        } else {
            WireNamespaceRequest::Qualify(parent)
        };
        let profile = match request(&self.sender, message).await? {
            WireNamespaceResult::Qualified(semantics, mount) => (semantics.into(), mount),
            WireNamespaceResult::QualifiedUniform(semantics, mount) if root && !self.backup => {
                let profile = (semantics.into(), mount);
                cache.profile = Some(profile);
                profile
            }
            _ => {
                return Err(ProtocolError::InvalidMessage(
                    "namespace qualify got wrong-phase reply",
                )
                .into())
            }
        };
        if cache.profiles.len() < PROFILE_CACHE_LIMIT {
            cache.profiles.insert(
                native_parent.clone(),
                CachedParentProfile {
                    profile,
                    missing_from_root: false,
                },
            );
        }
        cache.recent = Some((native_parent, profile));
        Ok(lease.ready(profile))
    }

    async fn prime(
        &self,
        parents: BTreeSet<RelativePath>,
        stop: &PreflightStop,
        kind: ParentBatchKind,
    ) -> Result<()> {
        let enabled = match kind {
            ParentBatchKind::Observed => self.parent_batch,
            ParentBatchKind::New => self.new_parent_batch,
        };
        if !enabled || parents.is_empty() {
            return Ok(());
        }
        ensure_compatible_path_encoding(self.peer)?;
        let mut lease = self.planning_lease()?;
        let mut batch = ParentBatch::default();
        let mut keys = Vec::new();
        let mut requests = FuturesOrdered::new();
        // OLD scans with profiles normally do not need this fallback. Keep its
        // one-stream behavior; the initial-copy prediction path can pipeline.
        let window = if matches!(kind, ParentBatchKind::New) {
            // Independent predictions can use the same bounded window as spelling lookups.
            self.sender.preflight_window().get()
        } else {
            1
        };
        for parent in parents {
            let key = NamespaceParent::Directory(parent);
            if lease.cache().profiles.contains_key(&key) {
                continue;
            }
            let NamespaceParent::Directory(path) = &key else {
                unreachable!()
            };
            if let Some(paths) = batch.push(encode_relative_path(path.as_path())?) {
                requests.push_back(self.prime_batch(paths, std::mem::take(&mut keys), stop, kind));
                if requests.len() == window {
                    let result = requests
                        .next()
                        .await
                        .expect("a full batch queue is nonempty")?;
                    lease.cache().install_parent_profiles(result, kind);
                }
            }
            keys.push(key);
        }
        if let Some(paths) = batch.take() {
            requests.push_back(self.prime_batch(paths, keys, stop, kind));
        }
        while let Some(result) = requests.next().await {
            lease.cache().install_parent_profiles(result?, kind);
        }
        lease.ready(());
        Ok(())
    }

    async fn prime_batch(
        &self,
        paths: Vec<RelativeWirePath>,
        keys: Vec<NamespaceParent>,
        stop: &PreflightStop,
        kind: ParentBatchKind,
    ) -> Result<Vec<(NamespaceParent, crate::protocol::WireParentProfile)>> {
        if stop.is_stopped() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::Interrupted,
                "namespace planning stopped",
            )
            .into());
        }
        let expected = paths.len();
        let request = match kind {
            ParentBatchKind::Observed => WireNamespaceRequest::QualifyParents(paths),
            ParentBatchKind::New => WireNamespaceRequest::QualifyNewParents(paths),
        };
        let profiles = request_checked(&self.sender, request, |reply| match reply {
            WireNamespaceResult::QualifiedParents(profiles) if profiles.len() == expected => {
                Ok(profiles)
            }
            _ => Err(ProtocolError::InvalidMessage(
                "namespace parent batch got wrong reply or count",
            )
            .into()),
        })
        .await?;
        debug_assert_eq!(keys.len(), expected);
        Ok(keys.into_iter().zip(profiles).collect())
    }

    async fn mount(
        &self,
        path: &RelativePath,
    ) -> crate::engine::namespace::Result<WireMountCapabilities> {
        self.profile(output_parent(path))
            .await
            .map(|(_, mount)| mount)
            .map_err(qualification_error)
    }
}

#[cfg(unix)]
use crate::engine::domain::EntryKind;
use crate::engine::namespace::Result as PreflightResult;
use futures::future::BoxFuture;

fn output_parent(path: &RelativePath) -> NamespaceParent {
    path.parent()
        .map_or(NamespaceParent::Root, NamespaceParent::Directory)
}

impl NamespaceQualification for RemoteNamespaceQualification {
    fn wants_scan_profiles(&self) -> bool {
        self.scan_profiles
    }

    fn wants_scan_profile_batches(&self) -> bool {
        self.scan_profile_batches
    }

    fn seed_scan_profiles(
        &self,
        directories: Vec<RelativePath>,
        profiles: Vec<crate::protocol::WireParentProfile>,
    ) -> PreflightResult<()> {
        let limit = if self.scan_profile_batches {
            crate::protocol::scan::MAX_BATCHED_SCAN_PROFILES
        } else {
            crate::protocol::scan::MAX_SCAN_PROFILES
        };
        if !self.scan_profiles || profiles.len() != directories.len() + 1 || profiles.len() > limit
        {
            return Err(qualification_error(
                ProtocolError::InvalidMessage("invalid scan profiles for this run").into(),
            ));
        }
        let mut lease = self.planning_lease().map_err(qualification_error)?;
        let cache = lease.cache();
        if !cache.profiles.is_empty() || cache.profile.is_some() {
            return Err(qualification_error(
                ProtocolError::InvalidMessage("scan profiles must initialize the planning cache")
                    .into(),
            ));
        }
        let keys = std::iter::once(NamespaceParent::Root)
            .chain(directories.into_iter().map(NamespaceParent::Directory));
        cache
            .profiles
            .extend(
                keys.zip(
                    profiles
                        .into_iter()
                        .map(|(semantics, mount)| CachedParentProfile {
                            profile: (semantics.into(), mount),
                            missing_from_root: false,
                        }),
                ),
            );
        lease.ready(());
        Ok(())
    }

    fn wants_scanned_parents(&self) -> bool {
        self.parent_batch
    }

    fn prime_scanned_parents<'a>(
        &'a self,
        parents: BTreeSet<RelativePath>,
        stop: &'a PreflightStop,
    ) -> BoxFuture<'a, PreflightResult<()>> {
        Box::pin(async move {
            self.prime(parents, stop, ParentBatchKind::Observed)
                .await
                .map_err(qualification_error)
        })
    }

    fn wants_new_parents(&self) -> bool {
        self.new_parent_batch
    }

    fn prime_new_parents<'a>(
        &'a self,
        parents: BTreeSet<RelativePath>,
        stop: &'a PreflightStop,
    ) -> BoxFuture<'a, PreflightResult<()>> {
        Box::pin(async move {
            self.prime(parents, stop, ParentBatchKind::New)
                .await
                .map_err(qualification_error)
        })
    }

    fn checks_tree_spelling(&self) -> bool {
        self.tree_spelling
    }

    fn spelling_lookup_window(&self) -> std::num::NonZeroUsize {
        self.sender.preflight_window()
    }

    fn lookup_tree_spelling<'a>(
        &'a self,
        path: &'a RelativePath,
    ) -> BoxFuture<'a, PreflightResult<Option<SpellingLookup>>> {
        Box::pin(async move {
            let lookup = async {
                ensure_compatible_path_encoding(self.peer)?;
                let path = encode_relative_path(path.as_path())?;
                match request(&self.sender, WireNamespaceRequest::LookupSpelling(path)).await? {
                    WireNamespaceResult::SpellingLookup(None) => Ok(None),
                    WireNamespaceResult::SpellingLookup(Some((observed, identity))) => {
                        Ok(Some(SpellingLookup {
                            observed: decode_relative_path(observed, self.peer)?,
                            identity: EntryIdentity::from_bytes(identity),
                        }))
                    }
                    _ => Err(ProtocolError::InvalidMessage(
                        "spelling lookup got wrong-phase reply",
                    )
                    .into()),
                }
            };
            lookup.await.map_err(qualification_error)
        })
    }

    fn prove_tree_spelling<'a>(
        &'a self,
        old: &'a RelativePath,
        desired: &'a RelativePath,
        expected: EntryIdentity,
    ) -> BoxFuture<'a, PreflightResult<()>> {
        Box::pin(async move {
            let prove = async {
                ensure_compatible_path_encoding(self.peer)?;
                let proof = WireNamespaceRequest::ProveSpelling {
                    old: encode_relative_path(old.as_path())?,
                    desired: encode_relative_path(desired.as_path())?,
                    identity: *expected.as_bytes(),
                };
                match request(&self.sender, proof).await? {
                    WireNamespaceResult::SpellingProved => Ok(()),
                    _ => Err(
                        ProtocolError::InvalidMessage("spelling proof got wrong-phase reply")
                            .into(),
                    ),
                }
            };
            prove.await.map_err(qualification_error)
        })
    }

    fn qualify(
        &self,
        parent: NamespaceParent,
    ) -> BoxFuture<'_, PreflightResult<NamespaceSemantics>> {
        Box::pin(async move {
            self.profile(parent)
                .await
                .map(|(semantics, _)| semantics)
                .map_err(qualification_error)
        })
    }

    #[cfg(unix)]
    fn destination_mtime<'a>(
        &'a self,
        path: &'a RelativePath,
    ) -> BoxFuture<'a, PreflightResult<crate::engine::planner::DestinationMtime>> {
        Box::pin(async move {
            let mount = crate::fs_util::namespace::MountCapabilities::from(self.mount(path).await?);
            Ok(crate::engine::planner::DestinationMtime {
                seconds: u64::from(mount.mtime_granularity_secs),
                nanoseconds: mount.mtime_granularity_nanos(),
            })
        })
    }

    #[cfg(unix)]
    fn qualify_output<'a>(
        &'a self,
        path: &'a RelativePath,
        kind: EntryKind,
        size: u64,
    ) -> BoxFuture<'a, PreflightResult<()>> {
        Box::pin(async move {
            self.mount_policy
                .validate_output(self.mount(path).await?.into(), path, kind, size)?;
            Ok(())
        })
    }

    fn qualify_directory_replacement<'a>(
        &'a self,
        path: &'a RelativePath,
    ) -> BoxFuture<'a, PreflightResult<()>> {
        Box::pin(async move {
            if !self.mount(path).await?.supports_old_preserving_exchange {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::Unsupported,
                    format!(
                        "destination mount does not support old-preserving exchange for {path}"
                    ),
                )
                .into());
            }
            Ok(())
        })
    }

    fn qualify_copied_root_create(&self) -> BoxFuture<'_, PreflightResult<()>> {
        Box::pin(async move {
            if self.pending_copied_root {
                let result = request(&self.sender, WireNamespaceRequest::CheckCopiedRootCreate)
                    .await
                    .map_err(qualification_error)?;
                if result != WireNamespaceResult::ParentsWritable {
                    return Err(qualification_error(
                        ProtocolError::InvalidMessage(
                            "copied root write check got wrong-phase reply",
                        )
                        .into(),
                    ));
                }
            }
            Ok(())
        })
    }

    fn qualify_namespace_write<'a>(
        &'a self,
        path: &'a RelativePath,
    ) -> BoxFuture<'a, PreflightResult<()>> {
        Box::pin(async move {
            let mut parent = output_parent(path);
            let mut lease = self.planning_lease().map_err(qualification_error)?;
            let cache = lease.cache();
            let mut address = path.as_path();
            if cache
                .profiles
                .get(&parent)
                .is_some_and(|profile| profile.missing_from_root)
            {
                // New-parent qualification proved every prefix below this
                // present root absent. Only the root needs a write-access
                // probe; seal still rechecks each of those original absences.
                address = Path::new(
                    path.as_path()
                        .iter()
                        .next()
                        .expect("nonempty relative path"),
                );
                parent = NamespaceParent::Root;
            }
            let shared_root =
                cache.new_parents_qualified && matches!(parent, NamespaceParent::Root);
            if !(shared_root && cache.root_write_queued)
                && cache.writable_parent.as_ref() != Some(&parent)
            {
                let path =
                    encode_relative_path(address).map_err(|e| qualification_error(e.into()))?;
                // An explicit idle deadline bounds each native check, not
                // the sum of several individually progressing checks.
                if self.sender.has_idle_timeout() {
                    self.send_parent_batch(WireNamespaceRequest::CheckParentsWrite(vec![path]))
                        .await
                        .map_err(qualification_error)?;
                } else if let Some(full) = cache.writable.push(path) {
                    cache
                        .spill(&self.sender, WireNamespaceRequest::CheckParentsWrite(full))
                        .await
                        .map_err(qualification_error)?;
                }
                cache.writable_parent = Some(parent);
                cache.root_write_queued |= shared_root;
            }
            lease.ready(());
            Ok(())
        })
    }

    #[cfg(unix)]
    fn validate_delete_backup<'a>(
        &'a self,
        output: &'a RelativePath,
        main: &'a dyn NamespaceQualification,
        input: &'a crate::engine::delete_plan::DeleteAction,
    ) -> BoxFuture<'a, PreflightResult<()>> {
        Box::pin(async move {
            let mount =
                crate::fs_util::namespace::MountCapabilities::from(self.mount(output).await?);
            if mount.max_file_size.is_some() {
                mount.validate_size(output.as_path(), main.backup_input_size(input).await?)?;
            }
            Ok(())
        })
    }

    fn backup_input_size<'a>(
        &'a self,
        input: &'a crate::engine::delete_plan::DeleteAction,
    ) -> BoxFuture<'a, PreflightResult<u64>> {
        Box::pin(async move {
            // The native backup check reads through a registered input parent.
            // Unlike ordinary writes, it needs that authority before sealing.
            let mut lease = self.planning_lease().map_err(qualification_error)?;
            self.flush_parents(lease.cache())
                .await
                .map_err(qualification_error)?;
            let path = encode_relative_path(input.path.as_path())
                .map_err(|e| qualification_error(e.into()))?;
            let identity = input
                .identity
                .ok_or_else(|| std::io::Error::other("backup input needs a scanned identity"))?;
            match request(
                &self.sender,
                WireNamespaceRequest::BackupInputSize(path, *identity.as_bytes()),
            )
            .await
            .map_err(qualification_error)?
            {
                WireNamespaceResult::BackupSize(size) => Ok(lease.ready(size)),
                _ => Err(qualification_error(
                    ProtocolError::InvalidMessage("backup size check got wrong-phase reply").into(),
                )),
            }
        })
    }

    fn validate_backup_address(
        &self,
        path: crate::engine::domain::RelativePath,
    ) -> futures::future::BoxFuture<'_, crate::engine::namespace::Result<()>> {
        Box::pin(async move {
            let result = async {
                ensure_compatible_path_encoding(self.peer)?;
                let path = encode_relative_path(path.as_path())?;
                match request(
                    &self.sender,
                    WireNamespaceRequest::ValidateBackupAddress(path),
                )
                .await?
                {
                    WireNamespaceResult::BackupAddressValidated => Ok(()),
                    _ => Err(ProtocolError::InvalidMessage(
                        "backup address validation got wrong-phase reply",
                    )
                    .into()),
                }
            }
            .await;
            result.map_err(qualification_error)
        })
    }

    fn seal(&self) -> futures::future::BoxFuture<'_, crate::engine::namespace::Result<()>> {
        Box::pin(async move {
            let result = async {
                let mut lease = self.planning_lease()?;
                let cache = lease.cache();
                // Only fold a single final write batch. If earlier or uniform
                // batches are waiting, preserve the bounded parallel flush.
                let seal =
                    if self.seal_writes && cache.batches == 0 && cache.uniform.paths.is_empty() {
                        cache.writable.take().map_or(
                            WireNamespaceRequest::Seal,
                            WireNamespaceRequest::SealWithWrites,
                        )
                    } else {
                        self.flush_parents(cache).await?;
                        WireNamespaceRequest::Seal
                    };
                match request(&self.sender, seal).await {
                    Ok(WireNamespaceResult::Sealed) => {
                        lease.seal();
                        Ok(())
                    }
                    Ok(_) => Err(ProtocolError::InvalidMessage(
                        "namespace seal got wrong-phase reply",
                    )
                    .into()),
                    Err(error) => Err(error),
                }
            }
            .await;
            result.map_err(qualification_error)
        })
    }
}

fn qualification_error(
    error: NamespaceRpcError,
) -> crate::engine::namespace::NamespacePreflightError {
    crate::engine::namespace::NamespacePreflightError::Io(std::io::Error::other(error))
}

struct NamespaceExchange<'a>(Option<&'a RouterSender>);

impl Drop for NamespaceExchange<'_> {
    fn drop(&mut self) {
        if let Some(sender) = self.0 {
            sender.fail(Arc::new(super::router::RouterError::SessionFailed(
                "namespace request ended without a trusted acknowledgement".into(),
            )));
        }
    }
}

async fn request(
    sender: &RouterSender,
    request: WireNamespaceRequest,
) -> Result<WireNamespaceResult> {
    request_checked(sender, request, Ok).await
}

async fn request_checked<T>(
    sender: &RouterSender,
    request: WireNamespaceRequest,
    check_reply: impl FnOnce(WireNamespaceResult) -> Result<T>,
) -> Result<T> {
    let payload = request.encode()?;
    let mut inbox = sender.open_stream()?;
    let id = inbox.stream_id();
    let opener = Frame::new(FrameKind::NamespaceRequest, FrameFlags::FINAL, id, payload)?;
    // Once we start sending, the peer may own a stream waiting for its ACK.
    // Keep this guard live until the ACK actually flushes.
    let mut exchange = NamespaceExchange(Some(sender));
    sender.send(opener).await?;
    let frame = receive(&mut inbox, FrameKind::NamespaceResult).await?;
    if let Some(error) = super::router::stream_error(frame.frame()) {
        return Err(NamespaceRpcError::Peer(error));
    }
    require_frame(
        frame.frame(),
        id,
        FrameKind::NamespaceResult,
        FrameFlags::FINAL | FrameFlags::ACK_REQUIRED,
    )?;
    let reply = check_reply(WireNamespaceResult::decode(frame.frame().payload())?)?;
    drop(frame);
    sender
        .send(Frame::new(
            FrameKind::Ack,
            FrameFlags::empty(),
            id,
            bytes::Bytes::new(),
        )?)
        .await?;
    exchange.0 = None;
    Ok(reply)
}

async fn receive(
    inbox: &mut StreamInbox,
    expected: FrameKind,
) -> Result<crate::remote::router::RoutedFrame> {
    inbox
        .recv()
        .await?
        .ok_or(NamespaceRpcError::MissingFrame(expected))
}

fn require_frame(frame: &Frame, id: StreamId, kind: FrameKind, flags: FrameFlags) -> Result<()> {
    if frame.stream_id() != id || frame.kind() != kind || frame.flags() != flags {
        return Err(ProtocolError::InvalidMessage("invalid namespace frame or flags").into());
    }
    Ok(())
}

#[cfg(all(test, unix))]
#[path = "namespace/batch_tests.rs"]
mod batch_tests;

#[cfg(test)]
mod tests {
    use super::*;

    use std::sync::atomic::{AtomicUsize, Ordering};

    struct Authority {
        uniform: bool,
        seals: AtomicUsize,
        parents: std::sync::Mutex<Vec<NamespaceParent>>,
        writes: AtomicUsize,
        backups: AtomicUsize,
    }
    impl NamespaceQualification for Authority {
        fn uniform_wire_mount(&self) -> Option<WireMountCapabilities> {
            self.uniform.then(crate::protocol::test_mount)
        }

        fn wire_mount(
            &self,
            _parent: NamespaceParent,
        ) -> BoxFuture<'_, PreflightResult<WireMountCapabilities>> {
            Box::pin(async { Ok(crate::protocol::test_mount()) })
        }

        fn uniform_semantics(&self) -> Option<NamespaceSemantics> {
            self.uniform.then_some(NamespaceSemantics::BYTE_EXACT)
        }
        fn qualify(
            &self,
            parent: NamespaceParent,
        ) -> futures::future::BoxFuture<'_, crate::engine::namespace::Result<NamespaceSemantics>>
        {
            Box::pin(async move {
                let profile = if !self.uniform && matches!(parent, NamespaceParent::Directory(_)) {
                    NamespaceSemantics::CASE_AND_NORMALIZATION_FOLDED
                } else {
                    NamespaceSemantics::BYTE_EXACT
                };
                self.parents.lock().unwrap().push(parent);
                Ok(profile)
            })
        }
        fn qualify_namespace_write<'a>(
            &'a self,
            path: &'a crate::engine::domain::RelativePath,
        ) -> BoxFuture<'a, PreflightResult<()>> {
            Box::pin(async move {
                self.writes.fetch_add(1, Ordering::SeqCst);
                if path.as_path() == Path::new("unwritable") {
                    return Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied).into());
                }
                Ok(())
            })
        }
        fn validate_backup_address(
            &self,
            _: crate::engine::domain::RelativePath,
        ) -> futures::future::BoxFuture<'_, crate::engine::namespace::Result<()>> {
            Box::pin(async {
                self.backups.fetch_add(1, Ordering::SeqCst);
                Ok(())
            })
        }
        fn seal(&self) -> futures::future::BoxFuture<'_, crate::engine::namespace::Result<()>> {
            Box::pin(async {
                // One immediate backup check plus the 96 batched write checks.
                assert_eq!(self.writes.load(Ordering::SeqCst), 97);
                self.seals.fetch_add(1, Ordering::SeqCst);
                Ok(())
            })
        }
    }

    #[tokio::test]
    async fn combined_seal_refuses_unnegotiated_or_unwritable_batches_without_sealing() {
        use crate::protocol::write_frame;
        use crate::remote::router::{FrameRouter, RouterConfig, RouterRole};

        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            for negotiated in [false, true] {
                let (io, mut peer) = tokio::io::duplex(4096);
                let (reader, writer) = tokio::io::split(io);
                let mut server =
                    FrameRouter::start(reader, writer, RouterRole::Server, RouterConfig::default())
                        .unwrap();
                let authority = Arc::new(Authority {
                    uniform: false,
                    seals: AtomicUsize::new(0),
                    parents: std::sync::Mutex::default(),
                    writes: AtomicUsize::new(0),
                    backups: AtomicUsize::new(0),
                });
                let handler = NamespaceHandler {
                    authority: authority.clone(),
                    sender: server.sender(),
                    peer: crate::protocol::Platform::current().os,
                    resolved: ResolvedOperand::Tree,
                    tree_spelling: false,
                    parent_batch: false,
                    new_parent_batch: false,
                    seal_writes: negotiated,
                };
                let request = WireNamespaceRequest::SealWithWrites(vec![encode_relative_path(
                    Path::new("unwritable"),
                )
                .unwrap()]);
                write_frame(
                    &mut peer,
                    &Frame::new(
                        FrameKind::NamespaceRequest,
                        FrameFlags::FINAL,
                        StreamId::new(1),
                        request.encode().unwrap(),
                    )
                    .unwrap(),
                )
                .await
                .unwrap();
                assert!(handler
                    .serve(server.incoming().recv().await.unwrap().unwrap())
                    .await
                    .is_err());
                assert_eq!(
                    authority.writes.load(Ordering::SeqCst),
                    usize::from(negotiated)
                );
                assert_eq!(authority.seals.load(Ordering::SeqCst), 0);
                let _ = server.shutdown().await;
            }
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn dropping_planning_while_ack_is_blocked_closes_admission() {
        use crate::protocol::{read_frame, write_frame};
        use crate::remote::router::{FrameRouter, RouterConfig, RouterRole};

        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            let (io, mut peer) = tokio::io::duplex(4096);
            let (reader, writer) = tokio::io::split(io);
            let mut client =
                FrameRouter::start(reader, writer, RouterRole::Client, RouterConfig::default())
                    .unwrap();
            let sender = client.sender();
            let namespace = backup(sender.clone(), crate::protocol::Platform::current().os);
            let block_ack = sender.hold_outbound_completion();
            let mut profile = Box::pin(namespace.profile(NamespaceParent::Root));
            assert!(futures::poll!(&mut profile).is_pending());
            let opener = read_frame(&mut peer).await.unwrap();
            let reply = WireNamespaceResult::Qualified(
                NamespaceSemantics::BYTE_EXACT.into(),
                crate::protocol::test_mount(),
            );
            write_frame(
                &mut peer,
                &Frame::new(
                    FrameKind::NamespaceResult,
                    FrameFlags::FINAL | FrameFlags::ACK_REQUIRED,
                    opener.stream_id(),
                    reply.encode().unwrap(),
                )
                .unwrap(),
            )
            .await
            .unwrap();
            // The router reads in order: Pong proves the result was routed.
            write_frame(
                &mut peer,
                &Frame::control(FrameKind::Ping, bytes::Bytes::new()).unwrap(),
            )
            .await
            .unwrap();
            assert_eq!(read_frame(&mut peer).await.unwrap().kind(), FrameKind::Pong);
            assert!(futures::poll!(&mut profile).is_pending());
            assert!(namespace
                .profile(NamespaceParent::Root)
                .await
                .unwrap_err()
                .to_string()
                .contains("in flight"));
            drop(profile);
            drop(block_ack);
            assert!(sender.open_stream().is_err());
            assert!(matches!(
                *namespace.planning.lock().unwrap(),
                PlanningState::Failed
            ));
            assert!(client.finish().await.is_err());
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn parent_profiles_and_writes_are_batched_before_seal() {
        use crate::remote::router::{FrameRouter, RouterConfig, RouterRole};
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            for uniform in [false, true] {
                let (client_io, server_io) = tokio::io::duplex(64 * 1024);
                let (cr, cw) = tokio::io::split(client_io);
                let (sr, sw) = tokio::io::split(server_io);
                let mut client =
                    FrameRouter::start(cr, cw, RouterRole::Client, RouterConfig::default())
                        .unwrap();
                let mut server =
                    FrameRouter::start(sr, sw, RouterRole::Server, RouterConfig::default())
                        .unwrap();
                let authority = Arc::new(Authority {
                    uniform,
                    seals: AtomicUsize::new(0),
                    parents: Default::default(),
                    writes: AtomicUsize::new(0),
                    backups: AtomicUsize::new(0),
                });
                let native = authority.clone();
                let directory_rpcs = Arc::new(AtomicUsize::new(0));
                let write_rpcs = Arc::new(AtomicUsize::new(0));
                let count = directory_rpcs.clone();
                let writes = write_rpcs.clone();
                let server_task = tokio::spawn(async move {
                    let handler = NamespaceHandler {
                        authority: native,
                        sender: server.sender(),
                        peer: crate::protocol::Platform::current().os,
                        resolved: ResolvedOperand::Tree,
                        tree_spelling: false,
                        parent_batch: false,
                        new_parent_batch: false,
                        seal_writes: false,
                    };
                    while let Some(incoming) = server.incoming().recv().await.unwrap() {
                        let request =
                            WireNamespaceRequest::decode(incoming.first.frame().payload()).unwrap();
                        let seal = request == WireNamespaceRequest::Seal;
                        if matches!(
                            request,
                            WireNamespaceRequest::Qualify(WireNamespaceParent::Directory(_))
                        ) {
                            count.fetch_add(1, Ordering::SeqCst);
                        }
                        if matches!(request, WireNamespaceRequest::CheckParentsWrite(_)) {
                            writes.fetch_add(1, Ordering::SeqCst);
                        }
                        if request == WireNamespaceRequest::Begin {
                            let (_, inbox) = decode_request(incoming).unwrap();
                            reply_and_ack(&handler.sender, inbox, WireNamespaceResult::Begun)
                                .await
                                .unwrap();
                        } else {
                            handler.serve(incoming).await.unwrap();
                        }
                        if seal {
                            break;
                        }
                    }
                    server.finish().await.unwrap();
                });
                let mut namespace = begin(
                    client.sender(),
                    crate::protocol::Platform::current().os,
                    false,
                    false,
                    CapabilitySet::empty(),
                )
                .await
                .unwrap();
                assert_eq!(
                    namespace.qualify(NamespaceParent::Root).await.unwrap(),
                    NamespaceSemantics::BYTE_EXACT
                );
                #[cfg(unix)]
                {
                    let path = RelativePath::new("file").unwrap();
                    assert_eq!(namespace.destination_mtime(&path).await.unwrap().seconds, 2);
                    assert!(namespace
                        .qualify_output(&path, EntryKind::File, u64::from(u32::MAX))
                        .await
                        .is_ok());
                    assert!(namespace
                        .qualify_output(&path, EntryKind::File, u64::from(u32::MAX) + 1)
                        .await
                        .is_err());
                    assert!(namespace
                        .qualify_output(&path, EntryKind::Symlink, 0)
                        .await
                        .is_err());
                    assert!(namespace
                        .qualify_directory_replacement(&path)
                        .await
                        .is_err());
                    let device = RelativePath::new("LPT1.txt").unwrap();
                    assert!(namespace
                        .qualify_output(&device, EntryKind::File, 0)
                        .await
                        .is_err());
                }
                for n in 0..96 {
                    for file in ["first", "second"] {
                        let path =
                            crate::engine::domain::RelativePath::new(format!("dir{n}/{file}"))
                                .unwrap();
                        namespace.qualify_namespace_write(&path).await.unwrap();
                    }
                    let profile = namespace
                        .qualify(NamespaceParent::Directory(
                            crate::engine::domain::RelativePath::new(format!("dir{n}")).unwrap(),
                        ))
                        .await
                        .unwrap();
                    assert_eq!(
                        profile,
                        if uniform {
                            NamespaceSemantics::BYTE_EXACT
                        } else {
                            NamespaceSemantics::CASE_AND_NORMALIZATION_FOLDED
                        }
                    );
                }
                if uniform {
                    assert_eq!(
                        authority.parents.lock().unwrap().len(),
                        1,
                        "uniform qualification sent registration before seal"
                    );
                }
                assert_eq!(write_rpcs.load(Ordering::SeqCst), 0);
                assert!(!namespace.wants_scanned_parents());
                {
                    let slot = namespace.planning.lock().unwrap();
                    let PlanningState::Ready(cache) = &*slot else {
                        panic!("planning not ready")
                    };
                    assert!(cache.spool.is_some());
                    assert_eq!(cache.batches, if uniform { 2 } else { 1 });
                }
                // Local guards must run before consulting the cached hint.
                namespace.selected_leaf = true;
                assert!(namespace
                    .qualify(NamespaceParent::Directory(
                        crate::engine::domain::RelativePath::new("forbidden").unwrap()
                    ))
                    .await
                    .is_err());
                namespace.selected_leaf = false;
                namespace.peer = PlatformOs::Windows;
                #[cfg(unix)]
                assert!(namespace.qualify(NamespaceParent::Root).await.is_err());
                namespace.peer = crate::protocol::Platform::current().os;
                namespace
                    .validate_backup_address(
                        crate::engine::domain::RelativePath::new("file~").unwrap(),
                    )
                    .await
                    .unwrap();
                namespace.seal().await.unwrap();
                assert!(matches!(
                    *namespace.planning.lock().unwrap(),
                    PlanningState::Sealed
                ));
                assert!(namespace.qualify(NamespaceParent::Root).await.is_err());
                assert_eq!(
                    directory_rpcs.load(Ordering::SeqCst),
                    if uniform { 0 } else { 96 }
                );
                assert_eq!(authority.parents.lock().unwrap().len(), 97);
                assert_eq!(write_rpcs.load(Ordering::SeqCst), 2);
                assert_eq!(authority.seals.load(Ordering::SeqCst), 1);
                assert_eq!(authority.backups.load(Ordering::SeqCst), 1);
                drop(namespace);
                client.finish().await.unwrap();
                server_task.await.unwrap();
            }
        })
        .await
        .unwrap();
    }

    #[test]
    fn backup_namespace_frames_require_exact_readonly_flags() {
        let id = StreamId::new(1);
        for (kind, required) in [
            (FrameKind::NamespaceRequest, FrameFlags::FINAL),
            (
                FrameKind::NamespaceResult,
                FrameFlags::FINAL | FrameFlags::ACK_REQUIRED,
            ),
            (FrameKind::Ack, FrameFlags::empty()),
        ] {
            for flags in [
                FrameFlags::empty(),
                FrameFlags::FINAL,
                FrameFlags::FINAL | FrameFlags::ACK_REQUIRED,
                FrameFlags::from_bits_retain(0x80),
            ] {
                let frame = Frame::new(kind, flags, id, bytes::Bytes::new()).unwrap();
                assert_eq!(
                    require_frame(&frame, id, kind, required).is_ok(),
                    flags == required
                );
            }
        }
    }
}
