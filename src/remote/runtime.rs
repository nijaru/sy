#[cfg(all(test, unix))]
#[path = "backup_delete_tests.rs"]
mod backup_delete_tests;
#[path = "client.rs"]
mod client;
#[path = "directory.rs"]
mod directory;
#[path = "link_capture.rs"]
pub(crate) mod link_capture;
#[path = "metadata.rs"]
pub(crate) mod metadata;
#[path = "metadata_capture.rs"]
pub(crate) mod metadata_capture;
#[path = "mutation.rs"]
mod mutation;
pub use client::ClientRemoteHandle;
#[path = "scope.rs"]
pub(crate) mod scope;
pub use scope::ScopeError;
#[cfg(all(test, unix))]
#[path = "scope_tests.rs"]
mod scope_tests;

use crate::endpoint::Capabilities as EndpointCapabilities;
use crate::engine::domain::{Entry, EntryIdentity, EntryKind, RelativePath, Timestamp};
use crate::engine::reconcile::EntryStream;
use crate::engine::scan::ScanRequest;
use crate::engine::work::TransferSummary;
use crate::protocol::{
    CapabilitySet, ClientHello, FrameKind, Operation, PlatformOs, ServerHello, SessionReady,
};
use crate::remote::acl::serve_incoming_acl_rooted;
use crate::remote::bsdflags::serve_incoming_bsd_flags_rooted;
use crate::remote::hash::{request_content_hash, serve_incoming_hash_rooted, RemoteHashError};
use crate::remote::router::{
    FrameRouter, IncomingStream, RouterConfig, RouterError, RouterRole, RouterSender,
    SharedRouterError,
};
use crate::remote::scan::serve_incoming_scan_session;
use crate::remote::signature::{
    choose_signature_block_size, request_signatures, serve_incoming_signatures_rooted,
    RemoteSignatureError, SignatureEvent, SignatureStream,
};
use crate::remote::transfer::{
    request_file_transfer, serve_incoming_file_with_commit_slots, RemoteTransferError,
};
use crate::remote::xattr::{request_read_xattrs, serve_incoming_xattr_rooted, RemoteXattrError};
use crate::remote::{server_handshake_with, OpenedServerSession, SessionRoot};
use crate::rooted_fs::RootedFs;
use crate::transfer::delta::{
    BasisBlock, BasisIndex, BasisIndexBuilder, BasisIndexError, BasisIndexLimits,
};
use futures::StreamExt;
use metadata::{request_metadata, serve_incoming_metadata_rooted, RemoteMetadataError};
use mutation::{
    request_copy_file, request_create_directory, request_remove, request_replace_symlink,
    serve_incoming_mutation_rooted, RemoteMutationError,
};
use std::path::Path;
#[cfg(test)]
use std::path::PathBuf;
use tokio::io::{AsyncRead, AsyncWrite};

#[derive(Debug, thiserror::Error)]
pub enum RemoteSessionError {
    #[error(transparent)]
    Control(#[from] crate::remote::RemoteError),

    #[error("SSH application handshake timed out")]
    HandshakeTimeout,

    #[error(transparent)]
    RouterStart(#[from] RouterError),

    #[error("frame router failed: {0}")]
    Router(SharedRouterError),

    #[error("remote request refused: {0}")]
    Peer(String),

    #[error("{cause}")]
    ReplyRequired {
        stream: crate::protocol::StreamId,
        kind: FrameKind,
        #[source]
        cause: Box<RemoteSessionError>,
    },

    #[error("unsupported request opener: {0:?}")]
    UnsupportedRequest(FrameKind),

    #[error("request {kind:?} is invalid for {operation:?} session direction")]
    OperationMismatch {
        operation: Operation,
        kind: FrameKind,
    },

    #[error(transparent)]
    Scope(#[from] ScopeError),

    #[error("pending destination root has no filesystem authority")]
    PendingRoot,

    #[error("compression requested but the peer did not negotiate the ZSTD capability")]
    PeerLacksZstd,

    #[error(transparent)]
    Hash(#[from] RemoteHashError),

    #[error(transparent)]
    SourceIgnore(#[from] crate::remote::source_ignore::SourceIgnoreError),

    #[error(transparent)]
    Namespace(#[from] crate::remote::namespace::NamespaceRpcError),

    #[error(transparent)]
    Signature(#[from] RemoteSignatureError),

    #[error(transparent)]
    Transfer(#[from] RemoteTransferError),

    #[error(transparent)]
    Metadata(#[from] RemoteMetadataError),

    #[error(transparent)]
    Mutation(#[from] RemoteMutationError),

    #[error(transparent)]
    Xattr(#[from] RemoteXattrError),

    #[error(transparent)]
    BasisIndex(#[from] BasisIndexError),

    #[error("remote signature stream failed: {0}")]
    SignatureStream(String),

    #[error("remote signature stream ended without SignatureEnd")]
    MissingSignatureEnd,

    #[error(
        "signature block-size selection changed unexpectedly: expected {expected}, got {actual}"
    )]
    SignatureBlockSizeMismatch { expected: u32, actual: u32 },
}

impl From<SharedRouterError> for RemoteSessionError {
    fn from(error: SharedRouterError) -> Self {
        Self::Router(error)
    }
}

pub type Result<T> = std::result::Result<T, RemoteSessionError>;

pub struct ClientRemoteSession {
    operation: Operation,
    server: ServerHello,
    capabilities: EndpointCapabilities,
    binding: std::sync::Arc<client::ClientRootBinding>,
    router: FrameRouter,
}

impl ClientRemoteSession {
    pub async fn connect<R, W>(
        mut reader: R,
        mut writer: W,
        query: crate::remote::operand::SessionQuery<'_>,
        mut config: RouterConfig,
    ) -> Result<Self>
    where
        R: AsyncRead + Unpin + Send + 'static,
        W: AsyncWrite + Unpin + Send + 'static,
    {
        let handshake = crate::remote::client_handshake(&mut reader, &mut writer, &query);
        let negotiated = match config.idle_timeout {
            Some(timeout) => tokio::time::timeout(timeout, handshake)
                .await
                .map_err(|_| RemoteSessionError::HandshakeTimeout)??,
            None => handshake.await?,
        };
        if negotiated
            .server
            .capabilities
            .contains(crate::protocol::CapabilitySet::WIDE_FILE_WINDOW)
            && config.max_active_streams >= 256
        {
            config.max_active_streams = 512;
        }
        let router = FrameRouter::start_with_signature_credit(
            reader,
            writer,
            RouterRole::Client,
            config,
            negotiated.ready.signature_upload_credit,
            negotiated.ready.signature_builder_window,
            None,
        )?;
        Ok(Self {
            operation: query.operation(),
            server: negotiated.server,
            capabilities: negotiated.capabilities,
            binding: std::sync::Arc::new(client::ClientRootBinding::new(
                negotiated.ready,
                query.intent(),
                #[cfg(unix)]
                query.assumes_exclusive_destination(),
            )),
            router,
        })
    }

    /// Complete an idle transport. The connector supplies the deadline and
    /// checks its own completion (including an SSH child's exit status).
    pub async fn finish(&mut self) -> Result<()> {
        self.router.finish().await.map_err(Into::into)
    }

    pub async fn shutdown(&mut self) -> Result<()> {
        self.router.shutdown().await.map_err(Into::into)
    }

    pub const fn operation(&self) -> Operation {
        self.operation
    }

    pub fn server(&self) -> &ServerHello {
        &self.server
    }

    pub const fn capabilities(&self) -> &EndpointCapabilities {
        &self.capabilities
    }

    pub fn sender(&self) -> RouterSender {
        self.router.sender()
    }

    pub async fn scan(&self, request: ScanRequest) -> crate::remote::scan::Result<EntryStream> {
        self.request_handle().scan(request).await
    }

    pub async fn content_hash(
        &self,
        basis: &Entry,
    ) -> crate::remote::hash::Result<[u8; crate::protocol::HASH_DIGEST_LEN]> {
        crate::remote::hash::require_blake3(&self.capabilities)?;
        request_content_hash(&self.router.sender(), basis, self.server.platform.os).await
    }

    pub async fn signatures(
        &self,
        basis: &Entry,
    ) -> crate::remote::signature::Result<(u32, SignatureStream)> {
        if !self.capabilities.rolling_signatures {
            return Err(RemoteSignatureError::UnsupportedByPeer);
        }
        if !basis.is_file() {
            return Err(RemoteSignatureError::InvalidBasis);
        }
        let identity = basis
            .identity
            .ok_or(RemoteSignatureError::MissingBasisIdentity)?;
        request_signatures(
            &self.router.sender(),
            &basis.path,
            basis.size,
            identity,
            self.server.platform.os,
        )
        .await
    }

    pub async fn delta_basis(
        &self,
        basis: &Entry,
        limits: BasisIndexLimits,
    ) -> Result<Option<BasisIndex>> {
        if !self.capabilities.rolling_signatures {
            return Err(RemoteSignatureError::UnsupportedByPeer.into());
        }
        if !basis.is_file() {
            return Err(RemoteSignatureError::InvalidBasis.into());
        }
        if basis.identity.is_none() {
            return Err(RemoteSignatureError::MissingBasisIdentity.into());
        }

        let block_size = choose_signature_block_size(basis.size);
        let mut builder = BasisIndexBuilder::new(block_size, limits)?;
        let max_blocks = u64::try_from(limits.max_blocks).unwrap_or(u64::MAX);
        let expected_blocks = basis.size.div_ceil(u64::from(block_size));
        if expected_blocks > max_blocks {
            return Ok(None);
        }

        let (actual_block_size, mut signatures) = self.signatures(basis).await?;
        if actual_block_size != block_size {
            return Err(RemoteSessionError::SignatureBlockSizeMismatch {
                expected: block_size,
                actual: actual_block_size,
            });
        }

        let mut over_limit = false;
        loop {
            let Some(event) = signatures.next().await else {
                return Err(RemoteSessionError::MissingSignatureEnd);
            };
            let event =
                event.map_err(|error| RemoteSessionError::SignatureStream(error.to_string()))?;
            match event {
                SignatureEvent::Block(block) if !over_limit => {
                    let block = BasisBlock {
                        index: block.index,
                        size: block.size,
                        weak: block.weak,
                        strong: block.strong,
                    };
                    match builder.push(block) {
                        Ok(()) => {}
                        Err(BasisIndexError::TooManyBlocks { .. }) => over_limit = true,
                        Err(error) => return Err(error.into()),
                    }
                }
                SignatureEvent::Block(_) => {}
                SignatureEvent::End(_) => break,
            }
        }

        if over_limit {
            Ok(None)
        } else {
            Ok(Some(builder.finish()))
        }
    }

    pub async fn transfer_file(
        &self,
        source_root: crate::endpoint::source_root::SourceRoot,
        source: Entry,
        destination: crate::remote::transfer::TransferDestination,
    ) -> Result<TransferSummary> {
        self.require_push(FrameKind::FileBegin)?;
        request_file_transfer(
            &self.router.sender(),
            source_root,
            source,
            destination,
            self.server.platform.os,
        )
        .await
        .map_err(Into::into)
    }

    pub async fn apply_metadata(
        &self,
        metadata: crate::protocol::WireMetadata,
    ) -> Result<EntryIdentity> {
        self.require_push(FrameKind::Metadata)?;
        request_metadata(&self.router.sender(), metadata, self.server.platform.os)
            .await
            .map_err(Into::into)
    }

    pub async fn create_directory(&self, path: &RelativePath) -> Result<EntryIdentity> {
        self.require_push(FrameKind::Mutation)?;
        request_create_directory(&self.router.sender(), path, self.server.platform.os)
            .await
            .map_err(Into::into)
    }

    pub async fn replace_symlink(
        &self,
        path: &RelativePath,
        target: &Path,
        expected_identity: Option<EntryIdentity>,
        modified: Option<Timestamp>,
    ) -> Result<crate::rooted_fs::PublishedEntryProof> {
        self.require_push(FrameKind::Mutation)?;
        request_replace_symlink(
            &self.router.sender(),
            path,
            target,
            expected_identity,
            modified,
            self.server.platform.os,
        )
        .await
        .map_err(Into::into)
    }

    pub async fn remove(
        &self,
        path: &RelativePath,
        is_directory: bool,
        expected_identity: Option<EntryIdentity>,
    ) -> Result<crate::engine::domain::RemovalOutcome> {
        self.require_push(FrameKind::Mutation)?;
        request_remove(
            &self.router.sender(),
            path,
            is_directory,
            expected_identity,
            self.server.platform.os,
        )
        .await
        .map_err(Into::into)
    }

    /// Server-side copy beneath the pinned root. `--backup` uses this to
    /// preserve soon-to-be-replaced or deleted destination files; the same
    /// request is the seed of the object-native copy transfer strategy.
    pub async fn copy_file(
        &self,
        source: &RelativePath,
        destination: &RelativePath,
        expected_source_identity: EntryIdentity,
    ) -> Result<()> {
        self.require_push(FrameKind::Mutation)?;
        request_copy_file(
            &self.router.sender(),
            source,
            destination,
            expected_source_identity,
            self.server.platform.os,
        )
        .await
        .map_err(Into::into)
    }

    /// Read the remote source's attributes for the required observation (`-X`).
    pub async fn read_xattrs(
        &self,
        path: &RelativePath,
        kind: EntryKind,
        expected: EntryIdentity,
    ) -> Result<Vec<(std::ffi::OsString, Vec<u8>)>> {
        request_read_xattrs(
            &self.router.sender(),
            path,
            kind,
            expected,
            self.server.platform.os,
        )
        .await
        .map_err(Into::into)
    }

    fn require_push(&self, kind: FrameKind) -> Result<()> {
        if self.operation == Operation::Push {
            Ok(())
        } else {
            Err(RemoteSessionError::OperationMismatch {
                operation: self.operation,
                kind,
            })
        }
    }
}

pub enum IncomingRequest {
    AcquireRoot(IncomingStream),
    CopiedRoot(CopiedRootCommand),
    NamespaceBegin(IncomingStream),
    Namespace(IncomingStream),
    Scan(IncomingStream),
    SourceIgnore(IncomingStream),
    Hash(IncomingStream),
    Signatures(IncomingStream),
    File(IncomingStream),
    FileFetch(IncomingStream),
    FetchPage(IncomingStream),
    #[cfg(unix)]
    PublishPage(IncomingStream),
    Group(IncomingStream),
    Metadata(IncomingStream),
    Mutation(IncomingStream),
    Xattr(IncomingStream),
    Acl(IncomingStream),
    BsdFlags(IncomingStream),
}

#[derive(Clone)]
pub struct ServerScanHandler {
    rooted: SessionRoot,
    source: bool,
    pruned_entries: bool,
    scan_profiles: bool,
    scan_profile_batches: bool,
    sender: RouterSender,
    peer: PlatformOs,
}

impl ServerScanHandler {
    pub async fn serve(&self, incoming: IncomingStream) -> crate::remote::scan::Result<()> {
        serve_incoming_scan_session(
            self.rooted.clone(),
            incoming,
            &self.sender,
            self.peer,
            crate::remote::scan::ScanServe {
                source: self.source,
                pruned_entries: self.pruned_entries,
                profiles: self.scan_profiles,
                profile_batches: self.scan_profile_batches,
            },
        )
        .await
    }
}

#[derive(Clone)]
pub struct ServerHashHandler {
    rooted: RootedFs,
    sender: RouterSender,
    peer: PlatformOs,
}

impl ServerHashHandler {
    pub async fn serve(&self, incoming: IncomingStream) -> crate::remote::hash::Result<()> {
        serve_incoming_hash_rooted(self.rooted.clone(), incoming, &self.sender, self.peer).await
    }
}

/// Signature requests share the root descriptor opened at SessionOpen. Cloning
/// this handler duplicates authority to that same held directory, not the root
/// pathname.
#[derive(Clone)]
pub struct ServerSignatureHandler {
    rooted: RootedFs,
    sender: RouterSender,
    peer: PlatformOs,
}

impl ServerSignatureHandler {
    pub async fn serve(&self, incoming: IncomingStream) -> crate::remote::signature::Result<()> {
        serve_incoming_signatures_rooted(self.rooted.clone(), incoming, &self.sender, self.peer)
            .await
    }
}

/// File reconstruction shares the root descriptor opened at SessionOpen, so a
/// later rename or symlink replacement of the root pathname cannot redirect a
/// transfer.
#[derive(Clone)]
pub struct ServerFileHandler {
    rooted: RootedFs,
    sender: RouterSender,
    peer: PlatformOs,
    group_scope: Option<crate::protocol::ResolvedOperand>,
    acls_supported: bool,
    commit_slots: Option<std::sync::Arc<tokio::sync::Semaphore>>,
}

impl ServerFileHandler {
    #[cfg(unix)]
    pub(super) async fn publish_page(
        &self,
        incoming: IncomingStream,
        limits: super::publish_page::Limits,
    ) -> crate::remote::transfer::Result<()> {
        super::publish_page::serve(
            self.rooted.clone(),
            self.peer,
            incoming,
            &self.sender,
            limits,
        )
        .await
    }

    pub async fn serve(
        &self,
        incoming: IncomingStream,
    ) -> crate::remote::transfer::Result<TransferSummary> {
        serve_incoming_file_with_commit_slots(
            self.rooted.clone(),
            incoming,
            &self.sender,
            self.peer,
            self.group_scope.clone(),
            self.acls_supported,
            self.commit_slots.as_deref(),
        )
        .await
    }
}

/// Metadata-only updates use the same session-pinned root descriptor and never
/// resolve the root pathname after SessionOpen.
#[derive(Clone)]
pub struct ServerMetadataHandler {
    rooted: RootedFs,
    sender: RouterSender,
    peer: PlatformOs,
}

impl ServerMetadataHandler {
    pub async fn serve(&self, incoming: IncomingStream) -> metadata::Result<()> {
        serve_incoming_metadata_rooted(self.rooted.clone(), incoming, &self.sender, self.peer).await
    }
}

/// Namespace mutations use the same session-pinned root descriptor as file
/// reconstruction. The mutation request never reopens the root pathname.
#[derive(Clone)]
pub struct ServerMutationHandler {
    rooted: RootedFs,
    sender: RouterSender,
    peer: PlatformOs,
    tree_spelling: bool,
    directory_chains: CapabilitySet,
}

impl ServerMutationHandler {
    pub async fn serve(&self, incoming: IncomingStream) -> mutation::Result<()> {
        serve_incoming_mutation_rooted(
            self.rooted.clone(),
            incoming,
            &self.sender,
            self.peer,
            self.tree_spelling,
            self.directory_chains,
        )
        .await
    }
}

/// Observation-bound source xattr reads use the session-pinned root.
#[derive(Clone)]
pub struct ServerXattrHandler {
    rooted: RootedFs,
    sender: RouterSender,
    peer: PlatformOs,
}

impl ServerXattrHandler {
    pub async fn serve(&self, incoming: IncomingStream) -> crate::remote::xattr::Result<()> {
        serve_incoming_xattr_rooted(self.rooted.clone(), incoming, &self.sender, self.peer).await
    }
}

/// Observation-bound source ACL reads use the session-pinned root.
#[derive(Clone)]
pub struct ServerAclHandler {
    rooted: RootedFs,
    sender: RouterSender,
    peer: PlatformOs,
}

impl ServerAclHandler {
    pub async fn serve(&self, incoming: IncomingStream) -> crate::remote::acl::Result<()> {
        serve_incoming_acl_rooted(self.rooted.clone(), incoming, &self.sender, self.peer).await
    }
}

/// Observation-bound source flag reads use the session-pinned root.
#[derive(Clone)]
pub struct ServerBsdFlagsHandler {
    rooted: RootedFs,
    sender: RouterSender,
    peer: PlatformOs,
}

impl ServerBsdFlagsHandler {
    pub async fn serve(&self, incoming: IncomingStream) -> crate::remote::bsdflags::Result<()> {
        serve_incoming_bsd_flags_rooted(self.rooted.clone(), incoming, &self.sender, self.peer)
            .await
    }
}

pub struct CopiedRootCommand {
    request: crate::protocol::copied_root::CopiedRootRequest,
    pub(super) inbox: crate::remote::router::StreamInbox,
}

enum CopiedDestinationPhase {
    Initial,
    Prepared { mode: Option<u32> },
    Finalized,
}

pub struct ServerRemoteSession {
    opened: OpenedServerSession,
    router: FrameRouter,
    copied_destination_phase: CopiedDestinationPhase,
    namespace: Option<RunNamespace>,
}

struct RunNamespace {
    commit_slots: Option<std::sync::Arc<tokio::sync::Semaphore>>,
    authority: std::sync::Arc<dyn crate::engine::namespace::NamespaceQualification>,
    tree_spelling: bool,
    parent_batch: bool,
    new_parent_batch: bool,
}

impl ServerRemoteSession {
    pub async fn accept<R, W>(
        mut reader: R,
        mut writer: W,
        mut config: RouterConfig,
    ) -> Result<Self>
    where
        R: AsyncRead + Unpin + Send + 'static,
        W: AsyncWrite + Unpin + Send + 'static,
    {
        let maximum = std::time::Duration::from_secs(15);
        let deadline = config
            .idle_timeout
            .map_or(maximum, |timeout| timeout.min(maximum));
        let mut opened = tokio::time::timeout(
            deadline,
            server_handshake_with(&mut reader, &mut writer, config, || {}),
        )
        .await
        .map_err(|_| RemoteSessionError::HandshakeTimeout)??;
        // The client waits for SessionReady before opening namespace work.
        // This elapsed time is only a conservative transport tuning hint.
        let push_ready_at = (config.idle_timeout.is_none()
            && opened.operation == Operation::Push
            && matches!(opened.rooted, SessionRoot::Present(_))
            && opened.ready.resolved == crate::protocol::ResolvedOperand::Tree
            && crate::resource::ProcessProfile::current()
                == crate::resource::ProcessProfile::Normal)
            .then(std::time::Instant::now);
        if opened.operation != Operation::Pull {
            let mut destination = match opened.rooted {
                SessionRoot::Present(rooted) => {
                    crate::rooted_fs::operand::DestinationRoot::Present(rooted)
                }
                SessionRoot::Pending(pending) => {
                    crate::rooted_fs::operand::DestinationRoot::Pending(pending)
                }
            };
            destination.require_namespace_qualification();
            opened.rooted = match destination {
                crate::rooted_fs::operand::DestinationRoot::Present(rooted) => {
                    SessionRoot::Present(rooted)
                }
                crate::rooted_fs::operand::DestinationRoot::Pending(pending) => {
                    SessionRoot::Pending(pending)
                }
            };
        }
        if opened.wide_file_window && config.max_active_streams >= 256 {
            config.max_active_streams = 512;
        }
        let router = FrameRouter::start_with_signature_credit(
            reader,
            writer,
            RouterRole::Server,
            config,
            opened.ready.signature_upload_credit,
            opened.ready.signature_builder_window,
            push_ready_at,
        )?;
        match &mut opened.rooted {
            SessionRoot::Present(rooted) => {
                #[cfg(unix)]
                if opened.operation == Operation::Pull {
                    rooted.mark_source_session();
                }
                rooted.bind_session_mutations(
                    router.sender().publication_admission(),
                    opened.operation != Operation::Push,
                );
            }
            SessionRoot::Pending(pending) => pending.bind_mutations(
                router.sender().publication_admission(),
                opened.operation != Operation::Push,
            ),
        }
        Ok(Self {
            opened,
            router,
            copied_destination_phase: CopiedDestinationPhase::Initial,
            namespace: None,
        })
    }

    pub fn client(&self) -> &ClientHello {
        &self.opened.client
    }

    pub const fn operation(&self) -> Operation {
        self.opened.operation
    }

    pub fn root(&self) -> &Path {
        &self.opened.root
    }

    pub fn ready(&self) -> &SessionReady {
        &self.opened.ready
    }

    pub fn sender(&self) -> RouterSender {
        self.router.sender()
    }

    #[cfg(test)]
    pub(super) fn has_queued_request(&mut self) -> bool {
        self.router.incoming().has_queued_request()
    }

    pub fn scan_handler(&self) -> ServerScanHandler {
        ServerScanHandler {
            rooted: self.opened.rooted.clone(),
            source: self.operation() == Operation::Pull,
            pruned_entries: self
                .opened
                .ready
                .capabilities
                .contains(CapabilitySet::PRUNED_SOURCE_ENTRIES),
            scan_profiles: self.namespace.as_ref().is_some_and(|run| run.parent_batch)
                && self
                    .ready()
                    .capabilities
                    .contains(CapabilitySet::NAMESPACE_SCAN_PROFILES),
            scan_profile_batches: self
                .ready()
                .capabilities
                .contains(CapabilitySet::NAMESPACE_SCAN_PROFILE_BATCHES),
            sender: self.router.sender(),
            peer: self.opened.client.platform.os,
        }
    }

    pub(crate) fn has_root(&self) -> bool {
        matches!(self.opened.rooted, SessionRoot::Present(_))
    }

    /// The pinned filesystem authority; absence never borrows a parent root.
    pub fn scan_handler_rooted(&self) -> Result<RootedFs> {
        match &self.opened.rooted {
            SessionRoot::Present(rooted) => Ok(rooted.clone()),
            SessionRoot::Pending(_) => Err(RemoteSessionError::PendingRoot),
        }
    }

    pub fn source_ignore_handler(
        &self,
    ) -> Result<crate::remote::source_ignore::SourceIgnoreHandler> {
        Ok(crate::remote::source_ignore::SourceIgnoreHandler::new(
            self.scan_handler_rooted()?,
            self.router.sender(),
            self.opened.client.platform.os,
        ))
    }

    pub(super) fn namespace_handler(&self) -> Option<crate::remote::namespace::NamespaceHandler> {
        self.namespace
            .as_ref()
            .map(|run| crate::remote::namespace::NamespaceHandler {
                authority: std::sync::Arc::clone(&run.authority),
                sender: self.sender(),
                peer: self.client().platform.os,
                resolved: self.ready().resolved.clone(),
                tree_spelling: run.tree_spelling,
                parent_batch: run.parent_batch,
                new_parent_batch: run.new_parent_batch,
                seal_writes: self
                    .ready()
                    .capabilities
                    .contains(CapabilitySet::NAMESPACE_SEAL_WRITES)
                    && !self.sender().has_idle_timeout(),
            })
    }

    /// The serve owner has drained earlier requests before replacing a run's
    /// catalogue. Pending acquisition transfers it rather than reconstructing it.
    pub(super) async fn begin_namespace(
        &mut self,
        inbox: crate::remote::router::StreamInbox,
    ) -> Result<()> {
        let root = match &self.opened.rooted {
            SessionRoot::Present(rooted) => {
                crate::rooted_fs::operand::DestinationRoot::Present(rooted.clone())
            }
            SessionRoot::Pending(pending) => {
                crate::rooted_fs::operand::DestinationRoot::Pending(pending.clone())
            }
        };
        let (bound, authority) = match root.with_namespace_qualification().await {
            Ok(bound) => bound,
            Err(error) => {
                // Send the native refusal while the Begin stream is still live.
                // Without it the client only sees an unexpected stream end.
                self.sender()
                    .flush_stream_error(inbox.stream_id(), &error.to_string())
                    .await;
                return Err(crate::remote::namespace::NamespaceRpcError::from(error).into());
            }
        };
        self.opened.rooted = match bound {
            crate::rooted_fs::operand::DestinationRoot::Present(rooted) => {
                SessionRoot::Present(rooted)
            }
            crate::rooted_fs::operand::DestinationRoot::Pending(pending) => {
                SessionRoot::Pending(pending)
            }
        };
        use crate::engine::namespace::NamespaceQualification;
        use crate::protocol::WireNamespaceResult;
        let tree_spelling = self
            .ready()
            .capabilities
            .contains(CapabilitySet::TREE_SPELLING)
            && !self.ready().pending
            && matches!(
                self.ready().resolved,
                crate::protocol::ResolvedOperand::Tree
            )
            && authority.checks_tree_spelling();
        let capabilities = self.ready().capabilities;
        let can_batch = !tree_spelling
            && capabilities.contains(CapabilitySet::NAMESPACE_PARENT_BATCH)
            && matches!(self.operation(), Operation::Push | Operation::PreviewPush)
            && self.has_root()
            && self.ready().resolved == crate::protocol::ResolvedOperand::Tree
            && !self.sender().has_idle_timeout();
        let parent_batch = can_batch && authority.uniform_semantics().is_none();
        let new_parent_batch = can_batch
            && capabilities.contains(CapabilitySet::NAMESPACE_NEW_PARENT_BATCH)
            && (parent_batch
                || capabilities.contains(CapabilitySet::NAMESPACE_UNIFORM_NEW_PARENTS));
        // Small fixed-mode NTFS creates compete in the native worker, not
        // for stream credit. Rebuild this lane only with the run authority,
        // after the previous handlers have drained. No negotiated wire change.
        let commit_slots = (cfg!(target_os = "linux") && self.sender().short_push_turn())
            .then(|| std::sync::Arc::new(tokio::sync::Semaphore::new(4)));
        self.namespace = Some(RunNamespace {
            commit_slots,
            authority: std::sync::Arc::new(authority),
            tree_spelling,
            parent_batch,
            new_parent_batch,
        });
        let reply = if tree_spelling {
            WireNamespaceResult::BegunWithSpelling
        } else if parent_batch {
            WireNamespaceResult::BegunNonUniform
        } else if new_parent_batch {
            WireNamespaceResult::BegunUniformNewParents
        } else {
            WireNamespaceResult::Begun
        };
        crate::remote::namespace::reply_and_ack(&self.sender(), inbox, reply).await?;
        Ok(())
    }

    pub fn hash_handler(&self) -> Result<ServerHashHandler> {
        Ok(ServerHashHandler {
            rooted: self.scan_handler_rooted()?,
            sender: self.router.sender(),
            peer: self.opened.client.platform.os,
        })
    }

    pub fn signature_handler(&self) -> Result<ServerSignatureHandler> {
        Ok(ServerSignatureHandler {
            rooted: self.scan_handler_rooted()?,
            sender: self.router.sender(),
            peer: self.opened.client.platform.os,
        })
    }

    pub(super) fn fetch_file_window(&self) -> u32 {
        if self.opened.serial_file_window {
            1
        } else if self.opened.wide_file_window {
            super::WIDE_PULL_FILES
        } else {
            64
        }
    }

    pub(super) fn push_file_window(&self) -> usize {
        if self.opened.serial_file_window {
            1
        } else if self.opened.wide_file_window {
            256
        } else {
            128
        }
    }

    pub fn file_handler(&self) -> Result<ServerFileHandler> {
        Ok(ServerFileHandler {
            rooted: self.scan_handler_rooted()?,
            sender: self.router.sender(),
            peer: self.opened.client.platform.os,
            group_scope: self
                .opened
                .ready
                .capabilities
                .contains(CapabilitySet::HARDLINK)
                .then(|| self.opened.ready.resolved.clone()),
            acls_supported: self.opened.ready.capabilities.contains(CapabilitySet::ACL),
            commit_slots: self
                .namespace
                .as_ref()
                .and_then(|run| run.commit_slots.clone()),
        })
    }

    pub fn metadata_handler(&self) -> Result<ServerMetadataHandler> {
        Ok(ServerMetadataHandler {
            rooted: self.scan_handler_rooted()?,
            sender: self.router.sender(),
            peer: self.opened.client.platform.os,
        })
    }

    pub fn mutation_handler(&self) -> Result<ServerMutationHandler> {
        Ok(ServerMutationHandler {
            rooted: self.scan_handler_rooted()?,
            sender: self.router.sender(),
            peer: self.opened.client.platform.os,
            tree_spelling: self.operation() == Operation::Push
                && self.namespace.as_ref().is_some_and(|run| run.tree_spelling),
            directory_chains: if self.operation() == Operation::Push
                && self.opened.ready.resolved == crate::protocol::ResolvedOperand::Tree
                && !self.opened.ready.pending
                && !self.opened.ready.copied_root
                && !self.opened.serial_file_window
                && !self.sender().has_idle_timeout()
                && self.namespace.is_some()
            {
                self.opened.ready.capabilities
                    & (CapabilitySet::MKDIR_CHAINS
                        | CapabilitySet::FINALIZE_CHAINS
                        | CapabilitySet::PUSH_DIRECTORY_PAGE)
            } else {
                CapabilitySet::empty()
            },
        })
    }

    pub fn xattr_handler(&self) -> Result<ServerXattrHandler> {
        Ok(ServerXattrHandler {
            rooted: self.scan_handler_rooted()?,
            sender: self.router.sender(),
            peer: self.opened.client.platform.os,
        })
    }

    pub fn acl_handler(&self) -> Result<ServerAclHandler> {
        Ok(ServerAclHandler {
            rooted: self.scan_handler_rooted()?,
            sender: self.router.sender(),
            peer: self.opened.client.platform.os,
        })
    }

    pub fn bsd_flags_handler(&self) -> Result<ServerBsdFlagsHandler> {
        Ok(ServerBsdFlagsHandler {
            rooted: self.scan_handler_rooted()?,
            sender: self.router.sender(),
            peer: self.opened.client.platform.os,
        })
    }

    pub(crate) async fn finish(&mut self) -> Result<()> {
        self.router
            .finish()
            .await
            .map_err(RemoteSessionError::Router)
    }

    pub(crate) async fn shutdown(&mut self) -> Result<()> {
        self.router
            .shutdown()
            .await
            .map_err(RemoteSessionError::Router)
    }

    /// Called only at the drained acquisition barrier, before rebuilding all handlers.
    pub(crate) async fn acquire_root(&mut self, incoming: IncomingStream) -> Result<()> {
        let frame = incoming.first.frame();
        if frame.flags()
            != (crate::protocol::FrameFlags::FINAL | crate::protocol::FrameFlags::ACK_REQUIRED)
        {
            return Err(crate::remote::RemoteError::Protocol(
                crate::protocol::ProtocolError::InvalidMessage("invalid acquisition flags"),
            )
            .into());
        }
        let request = crate::protocol::AcquireRoot::decode(frame.payload())
            .map_err(crate::remote::RemoteError::from)?;
        let path =
            crate::remote::path::decode_relative_path(request.create, self.client().platform.os)
                .map_err(|error| crate::remote::RemoteError::Io(std::io::Error::other(error)))?;
        if let crate::protocol::ResolvedOperand::Entry { name } = &self.opened.ready.resolved {
            if crate::remote::operand::decode_name(name.clone())? != path {
                return Err(crate::remote::RemoteError::InvalidRoot(
                    "acquisition target differs from selected destination",
                )
                .into());
            }
        }
        let SessionRoot::Pending(pending) = &self.opened.rooted else {
            return Err(crate::remote::RemoteError::InvalidRoot("root is already acquired").into());
        };
        crate::remote::validate_session_intent(
            self.opened.operation,
            self.opened.intent,
            &EndpointCapabilities::from_negotiated_wire(self.opened.ready.capabilities, 0),
        )?;
        let rooted = crate::rooted_fs::operand::DestinationRoot::Pending(pending.clone())
            .acquire()
            .await
            .map_err(crate::remote::RemoteError::from)?;
        self.opened.rooted = SessionRoot::Present(rooted);
        self.opened.ready.pending = false;
        let ack = crate::protocol::Frame::new(
            FrameKind::Ack,
            crate::protocol::FrameFlags::empty(),
            frame.stream_id(),
            self.opened
                .ready
                .encode()
                .map_err(crate::remote::RemoteError::from)?,
        )
        .map_err(crate::remote::RemoteError::from)?;
        self.sender().send(ack).await?;
        Ok(())
    }

    /// At the same drained barrier as ordinary root acquisition. In particular
    /// no in-flight child mutation may outlive the final mode change.
    pub(crate) async fn copied_root(&mut self, command: CopiedRootCommand) -> Result<bool> {
        use crate::protocol::copied_root::{self, CopiedRootRequest};
        use crate::protocol::{Frame, FrameFlags};
        use crate::rooted_fs::operand::DestinationRoot;
        use CopiedDestinationPhase::{Finalized, Initial, Prepared};
        let CopiedRootCommand { request, inbox } = command;
        let (payload, rebuild) = match (self.operation(), &self.copied_destination_phase, request) {
            (Operation::Pull, _, CopiedRootRequest::Inspect) => {
                let metadata = self
                    .scan_handler_rooted()?
                    .copied_source_metadata()
                    .await
                    .map_err(crate::remote::RemoteError::from)?;
                (
                    copied_root::encode_metadata(metadata)
                        .map_err(crate::remote::RemoteError::from)?,
                    false,
                )
            }
            (Operation::Push, Initial, CopiedRootRequest::Prepare { access }) => {
                let requested = self.opened.intent.preservation;
                if requested.xattrs || requested.acls || requested.flags {
                    return Err(crate::remote::RemoteError::PreservationUnavailable {
                        feature: "copied directory root extended metadata",
                    }
                    .into());
                }
                let binding = match &self.opened.rooted {
                    SessionRoot::Present(rooted) => DestinationRoot::Present(rooted.clone()),
                    SessionRoot::Pending(pending) => DestinationRoot::Pending(pending.clone()),
                };
                let rooted = binding
                    .prepare_copied_root(false, access)
                    .await
                    .map_err(crate::remote::RemoteError::from)?;
                self.opened.rooted = SessionRoot::Present(rooted);
                self.opened.ready.pending = false;
                self.copied_destination_phase = Prepared {
                    mode: access
                        .filter(|access| access.allow_narrow)
                        .map(|access| access.source_mode),
                };
                (
                    self.ready()
                        .encode()
                        .map_err(crate::remote::RemoteError::from)?,
                    true,
                )
            }
            (
                Operation::Push,
                Prepared { mode: planned },
                CopiedRootRequest::Finalize { mode, modified },
            ) if *planned == mode => {
                let modified = modified
                    .map(copied_root::decode_timestamp)
                    .transpose()
                    .map_err(crate::remote::RemoteError::from)?;
                self.scan_handler_rooted()?
                    .finalize_copied_root(mode, modified)
                    .await
                    .map_err(crate::remote::RemoteError::from)?;
                self.copied_destination_phase = Finalized;
                (bytes::Bytes::new(), false)
            }
            _ => {
                return Err(crate::remote::RemoteError::InvalidRoot(
                    "copied root request is out of phase",
                )
                .into())
            }
        };
        let ack = Frame::new(
            FrameKind::Ack,
            FrameFlags::empty(),
            inbox.stream_id(),
            payload,
        )
        .map_err(crate::remote::RemoteError::from)?;
        self.sender().send(ack).await?;
        Ok(rebuild)
    }

    fn require_acl_capability(&self, frame: &crate::protocol::Frame) -> Result<()> {
        let payload = frame.payload();
        let requested = match frame.kind() {
            FrameKind::AclRequest => true,
            FrameKind::HashRequest => {
                crate::protocol::WireHashRequest::decode(payload)
                    .map_err(crate::remote::RemoteError::from)?
                    .preservation()
                    .acls
            }
            FrameKind::Metadata => match payload.first() {
                Some(&crate::protocol::LINK_CAPTURE) | Some(&crate::protocol::METADATA_CAPTURE) => {
                    false
                }
                Some(&crate::protocol::DIRECTORY_FINALIZE) => {
                    crate::protocol::WireDirectoryMetadata::decode(payload)
                        .map_err(crate::remote::RemoteError::from)?
                        .preservation
                        .acl
                        .is_some()
                }
                _ => crate::protocol::WireMetadata::decode(payload)
                    .map_err(crate::remote::RemoteError::from)?
                    .acl()
                    .is_some(),
            },
            _ => false,
        };
        if requested && !self.opened.ready.capabilities.contains(CapabilitySet::ACL) {
            return Err(RemoteTransferError::PreservationUnavailable { feature: "ACLs" }.into());
        }
        Ok(())
    }

    /// Dequeue and validate atomically with respect to async cancellation.
    /// A `ReplyRequired` error transfers ownership of the refusal to dispatch.
    pub async fn next_request(&mut self) -> Result<Option<IncomingRequest>> {
        let Some(incoming) = self.router.incoming().recv().await? else {
            return Ok(None);
        };

        let kind = incoming.first.frame().kind();
        if !self.has_root()
            && !matches!(
                kind,
                FrameKind::ScanRequest
                    | FrameKind::AcquireRoot
                    | FrameKind::NamespaceRequest
                    | FrameKind::CopiedRoot
            )
        {
            return Err(RemoteSessionError::OperationMismatch {
                operation: self.operation(),
                kind,
            });
        }
        if self.opened.ready.copied_root
            && self.operation() == Operation::Push
            && !matches!(
                self.copied_destination_phase,
                CopiedDestinationPhase::Prepared { .. }
            )
            && matches!(
                kind,
                FrameKind::FileBegin
                    | FrameKind::GroupOpen
                    | FrameKind::Metadata
                    | FrameKind::Mutation
            )
        {
            return Err(crate::remote::RemoteError::InvalidRoot(
                "copied root does not admit child mutations in this phase",
            )
            .into());
        }
        let request = match kind {
            FrameKind::AcquireRoot
                if self.operation() == Operation::Push
                    && !self.has_root()
                    && !self.opened.ready.copied_root =>
            {
                Ok(Some(IncomingRequest::AcquireRoot(incoming)))
            }
            FrameKind::CopiedRoot
                if self.opened.ready.copied_root && self.operation() != Operation::PreviewPush =>
            {
                use crate::protocol::{copied_root::CopiedRootRequest, FrameFlags};
                let IncomingStream { first, inbox } = incoming;
                if first.frame().flags() != (FrameFlags::FINAL | FrameFlags::ACK_REQUIRED) {
                    return Err(crate::remote::RemoteError::InvalidRoot(
                        "invalid copied root request flags",
                    )
                    .into());
                }
                let request = CopiedRootRequest::decode(first.frame().payload())
                    .map_err(crate::remote::RemoteError::from)?;
                // Drop the opening frame's budget before the barrier drains
                // previously admitted handlers that may need inbound frames.
                return Ok(Some(IncomingRequest::CopiedRoot(CopiedRootCommand {
                    request,
                    inbox,
                })));
            }
            FrameKind::NamespaceRequest if self.operation() != Operation::Pull => {
                let request =
                    crate::protocol::WireNamespaceRequest::decode(incoming.first.frame().payload())
                        .map_err(crate::remote::RemoteError::from)?;
                if request == crate::protocol::WireNamespaceRequest::Begin {
                    Ok(Some(IncomingRequest::NamespaceBegin(incoming)))
                } else {
                    Ok(Some(IncomingRequest::Namespace(incoming)))
                }
            }
            FrameKind::NamespaceRequest => Err(RemoteSessionError::OperationMismatch {
                operation: self.operation(),
                kind,
            }),
            FrameKind::ScanRequest => Ok(Some(IncomingRequest::Scan(incoming))),
            FrameKind::SourceIgnoreRequest if self.operation() == Operation::Pull => {
                Ok(Some(IncomingRequest::SourceIgnore(incoming)))
            }
            FrameKind::SourceIgnoreRequest => Err(RemoteSessionError::OperationMismatch {
                operation: self.operation(),
                kind,
            }),
            FrameKind::HashRequest => Ok(Some(IncomingRequest::Hash(incoming))),
            FrameKind::SignatureRequest => Ok(Some(IncomingRequest::Signatures(incoming))),
            FrameKind::FetchPage | FrameKind::FetchDirectoryPage
                if self.operation() == Operation::Pull =>
            {
                Ok(Some(IncomingRequest::FetchPage(incoming)))
            }
            FrameKind::FileFetchRequest | FrameKind::DeltaFetchRequest
                if self.opened.operation == Operation::Pull =>
            {
                let admitted: Result<()> = (|| {
                    let request = if kind == FrameKind::DeltaFetchRequest {
                        if !self
                            .opened
                            .ready
                            .capabilities
                            .contains(CapabilitySet::DELTA_PULL | CapabilitySet::BLAKE3)
                        {
                            return Err(RemoteTransferError::PreservationUnavailable {
                                feature: "delta PULL",
                            }
                            .into());
                        }
                        crate::protocol::WireDeltaFetchRequest::decode(
                            incoming.first.frame().payload(),
                        )
                        .map_err(crate::remote::RemoteError::from)?
                        .source
                    } else {
                        crate::protocol::WireFileFetchRequest::decode(
                            incoming.first.frame().payload(),
                        )
                        .map_err(crate::remote::RemoteError::from)?
                    };
                    if request.compression() != crate::protocol::WireFetchCompression::None
                        && !self.opened.ready.capabilities.contains(CapabilitySet::ZSTD)
                    {
                        return Err(RemoteSessionError::PeerLacksZstd);
                    }
                    for (requested, capability, name) in [
                        (request.preserve_xattrs(), CapabilitySet::XATTR, "xattrs"),
                        (request.preserve_acls(), CapabilitySet::ACL, "ACLs"),
                    ] {
                        if requested && !self.opened.ready.capabilities.contains(capability) {
                            return Err(RemoteTransferError::PreservationUnavailable {
                                feature: name,
                            }
                            .into());
                        }
                    }
                    Ok(())
                })();
                if let Err(error) = admitted {
                    return Err(RemoteSessionError::ReplyRequired {
                        stream: incoming.stream_id(),
                        kind,
                        cause: Box::new(error),
                    });
                }
                Ok(Some(IncomingRequest::FileFetch(incoming)))
            }
            FrameKind::GroupOpen => {
                let open = crate::protocol::WireGroupOpen::decode(incoming.first.frame().payload())
                    .map_err(crate::remote::RemoteError::from)?;
                if !matches!(
                    (self.operation(), open.role),
                    (
                        Operation::Pull,
                        crate::protocol::WireGroupRole::SourceCandidates
                    ) | (Operation::Push, crate::protocol::WireGroupRole::Destination)
                ) {
                    return Err(RemoteSessionError::OperationMismatch {
                        operation: self.operation(),
                        kind,
                    });
                }
                for (requested, capability, name) in [
                    (true, CapabilitySet::HARDLINK, "hardlinks"),
                    (open.xattrs, CapabilitySet::XATTR, "xattrs"),
                    (open.acls, CapabilitySet::ACL, "ACLs"),
                    (open.source_flags, CapabilitySet::BSD_FLAGS, "BSD flags"),
                ] {
                    if requested && !self.opened.ready.capabilities.contains(capability) {
                        return Err(
                            RemoteTransferError::PreservationUnavailable { feature: name }.into(),
                        );
                    }
                }
                Ok(Some(IncomingRequest::Group(incoming)))
            }
            #[cfg(unix)]
            FrameKind::PublishPage
                if self.operation() == Operation::Push
                    && !self.opened.ready.copied_root
                    && self
                        .opened
                        .ready
                        .capabilities
                        .contains(CapabilitySet::PUBLISH_PAGE | CapabilitySet::BLAKE3) =>
            {
                Ok(Some(IncomingRequest::PublishPage(incoming)))
            }
            FrameKind::FileBegin if self.opened.operation == Operation::Push => {
                Ok(Some(IncomingRequest::File(incoming)))
            }
            FrameKind::Metadata
                if incoming.first.frame().payload().first()
                    == Some(&crate::protocol::LINK_CAPTURE) =>
            {
                if self.operation() != Operation::Pull {
                    return Err(RemoteSessionError::OperationMismatch {
                        operation: self.operation(),
                        kind,
                    });
                }
                crate::protocol::WireLinkCapture::decode(incoming.first.frame().payload())
                    .map_err(crate::remote::RemoteError::from)?;
                Ok(Some(IncomingRequest::Metadata(incoming)))
            }
            FrameKind::Metadata
                if incoming.first.frame().payload().first()
                    == Some(&crate::protocol::METADATA_CAPTURE) =>
            {
                if self.operation() != Operation::Pull {
                    return Err(RemoteSessionError::OperationMismatch {
                        operation: self.operation(),
                        kind,
                    });
                }
                let request =
                    crate::protocol::WireMetadataCapture::decode(incoming.first.frame().payload())
                        .map_err(crate::remote::RemoteError::from)?;
                for (requested, capability, name) in [
                    (request.xattrs(), CapabilitySet::XATTR, "xattrs"),
                    (request.acl(), CapabilitySet::ACL, "ACLs"),
                    (request.flags(), CapabilitySet::BSD_FLAGS, "BSD flags"),
                ] {
                    if requested && !self.opened.ready.capabilities.contains(capability) {
                        return Err(
                            RemoteTransferError::PreservationUnavailable { feature: name }.into(),
                        );
                    }
                }
                Ok(Some(IncomingRequest::Metadata(incoming)))
            }
            FrameKind::Metadata if self.opened.operation == Operation::Push => {
                Ok(Some(IncomingRequest::Metadata(incoming)))
            }
            FrameKind::Mutation if self.opened.operation == Operation::Push => {
                Ok(Some(IncomingRequest::Mutation(incoming)))
            }
            // Xattr reads are valid in both directions; the handler refuses a
            // write in a Pull session because the remote root is then the
            // read-only source.
            FrameKind::XattrRequest => Ok(Some(IncomingRequest::Xattr(incoming))),
            // ACL reads are valid in both directions, with the same
            // Pull-session write refusal as xattrs.
            FrameKind::AclRequest => Ok(Some(IncomingRequest::Acl(incoming))),
            // BSD-flags reads are valid in both directions, with the same
            // Pull-session write refusal.
            FrameKind::BsdFlagsRequest => Ok(Some(IncomingRequest::BsdFlags(incoming))),
            FrameKind::FileBegin | FrameKind::Metadata | FrameKind::Mutation => {
                Err(RemoteSessionError::OperationMismatch {
                    operation: self.opened.operation,
                    kind: incoming.first.frame().kind(),
                })
            }
            FrameKind::FetchPage
            | FrameKind::FetchDirectoryPage
            | FrameKind::FileFetchRequest
            | FrameKind::DeltaFetchRequest => Err(RemoteSessionError::OperationMismatch {
                operation: self.opened.operation,
                kind: incoming.first.frame().kind(),
            }),
            actual => Err(RemoteSessionError::UnsupportedRequest(actual)),
        }?;
        if let Some(requested) = &request {
            let incoming = match requested {
                IncomingRequest::CopiedRoot(_) => return Ok(request),
                #[cfg(unix)]
                IncomingRequest::PublishPage(incoming) => incoming,
                IncomingRequest::AcquireRoot(incoming)
                | IncomingRequest::Scan(incoming)
                | IncomingRequest::SourceIgnore(incoming)
                | IncomingRequest::Hash(incoming)
                | IncomingRequest::Signatures(incoming)
                | IncomingRequest::File(incoming)
                | IncomingRequest::FileFetch(incoming)
                | IncomingRequest::FetchPage(incoming)
                | IncomingRequest::Group(incoming)
                | IncomingRequest::Metadata(incoming)
                | IncomingRequest::Mutation(incoming)
                | IncomingRequest::Xattr(incoming)
                | IncomingRequest::Acl(incoming)
                | IncomingRequest::BsdFlags(incoming)
                | IncomingRequest::NamespaceBegin(incoming)
                | IncomingRequest::Namespace(incoming) => incoming,
            };
            let admitted = scope::authorize(
                &self.opened.ready.resolved,
                incoming.first.frame(),
                self.opened.client.platform.os,
            )
            .map_err(RemoteSessionError::from)
            .and_then(|()| self.require_acl_capability(incoming.first.frame()));
            if let Err(error) = admitted {
                if matches!(
                    requested,
                    IncomingRequest::File(_)
                        | IncomingRequest::FileFetch(_)
                        | IncomingRequest::Mutation(_)
                ) {
                    let stream = incoming.stream_id();
                    if let Some(IncomingRequest::File(incoming)) = request {
                        incoming
                            .inbox
                            .discard_refused(crate::remote::router::RefusedStream::Push);
                    }
                    return Err(RemoteSessionError::ReplyRequired {
                        stream,
                        kind,
                        cause: Box::new(error),
                    });
                }
                return Err(error);
            }
            if matches!(requested, IncomingRequest::FetchPage(_)) {
                let mut required = CapabilitySet::FETCH_PAGE | CapabilitySet::BLAKE3;
                if kind == FrameKind::FetchDirectoryPage {
                    required.insert(CapabilitySet::DIRECTORY_PAGE);
                }
                if !self.opened.ready.capabilities.contains(required) {
                    return Err(RemoteSessionError::UnsupportedRequest(kind));
                }
            }
        }
        Ok(request)
    }
}

#[cfg(all(test, unix))]
#[tokio::test]
async fn preview_requests_have_only_the_observed_read_authority() {
    use crate::protocol::{Frame, FrameFlags};
    use crate::rooted_fs::RootedFsError;
    for present in [false, true] {
        let kinds: &[FrameKind] = if present {
            &[
                FrameKind::FileBegin,
                FrameKind::Metadata,
                FrameKind::Mutation,
                FrameKind::FileFetchRequest,
            ]
        } else {
            &[
                FrameKind::FileBegin,
                FrameKind::Metadata,
                FrameKind::Mutation,
                FrameKind::FileFetchRequest,
                FrameKind::HashRequest,
                FrameKind::SignatureRequest,
                FrameKind::XattrRequest,
                FrameKind::AclRequest,
                FrameKind::BsdFlagsRequest,
            ]
        };
        for &kind in kinds {
            let fixture = tempfile::tempdir().unwrap();
            let root = fixture.path().join("destination");
            if present {
                std::fs::create_dir(&root).unwrap();
            }
            let (client_io, server_io) = tokio::io::duplex(64 * 1024);
            let (reader, writer) = tokio::io::split(server_io);
            let server = tokio::spawn(async move {
                let mut session =
                    ServerRemoteSession::accept(reader, writer, RouterConfig::default())
                        .await
                        .unwrap();
                match session.scan_handler_rooted() {
                    Ok(rooted) => {
                        assert!(present);
                        assert!(matches!(
                            rooted.create_directory_blocking(
                                &RelativePath::new("forbidden").unwrap()
                            ),
                            Err(RootedFsError::ReadOnlyRoot)
                        ));
                    }
                    Err(RemoteSessionError::PendingRoot) => assert!(!present),
                    Err(error) => panic!("{error}"),
                }
                assert!(matches!(session.next_request().await,
                    Err(RemoteSessionError::OperationMismatch { operation: Operation::PreviewPush, kind: actual }) if actual == kind));
                session.shutdown().await.unwrap();
            });
            let (reader, writer) = tokio::io::split(client_io);
            let client = ClientRemoteSession::connect(
                reader,
                writer,
                crate::remote::operand::SessionQuery::Destination {
                    assume_exclusive_destination: false,
                    path: &root,
                    source: crate::rooted_fs::operand::SourceShape::Directory { basename: None },
                    preview: true,
                    intent: Default::default(),
                },
                RouterConfig::default(),
            )
            .await
            .unwrap();
            let sender = client.sender();
            let inbox = sender.open_stream().unwrap();
            sender
                .send(
                    Frame::new(
                        kind,
                        FrameFlags::empty(),
                        inbox.stream_id(),
                        bytes::Bytes::new(),
                    )
                    .unwrap(),
                )
                .await
                .unwrap();
            tokio::time::timeout(std::time::Duration::from_secs(5), server)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(root.exists(), present);
            if present {
                assert_eq!(std::fs::read_dir(&root).unwrap().count(), 0);
            }
        }
    }
}

#[cfg(test)]
impl ServerRemoteSession {
    /// Manual fault/counter fixtures use the real serial namespace phase, then
    /// construct their effect handlers from the newly bound session owner.
    pub(crate) async fn next_fixture_request(
        &mut self,
        tasks: &mut tokio::task::JoinSet<std::result::Result<(), String>>,
    ) -> Option<IncomingRequest> {
        loop {
            let Some(request) = self.next_request().await.unwrap() else {
                while let Some(joined) = tasks.join_next().await {
                    joined.unwrap().unwrap();
                }
                return None;
            };
            match request {
                IncomingRequest::NamespaceBegin(incoming) => {
                    let (request, inbox) =
                        crate::remote::namespace::decode_request(incoming).unwrap();
                    assert_eq!(request, crate::protocol::WireNamespaceRequest::Begin);
                    while let Some(joined) = tasks.join_next().await {
                        joined.unwrap().unwrap();
                    }
                    self.begin_namespace(inbox).await.unwrap();
                }
                IncomingRequest::Namespace(incoming) => {
                    self.namespace_handler()
                        .unwrap()
                        .serve(incoming)
                        .await
                        .unwrap();
                }
                request => return Some(request),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use crate::engine::domain::{EntryKind, Timestamp};
    use crate::engine::scan::EntryMetadataRequest;
    use crate::transfer::delta::BasisIndexLimits;
    use futures::TryStreamExt;
    use tokio::task::JoinSet;

    #[cfg(unix)]
    fn file_entry(root: &Path, relative: &str) -> Entry {
        let path = root.join(relative);
        let metadata = std::fs::metadata(&path).unwrap();
        let identity =
            crate::endpoint::local_identity::metadata_identity(&metadata, EntryKind::File).unwrap();
        let mut entry = Entry::file(
            RelativePath::new(PathBuf::from(relative)).unwrap(),
            metadata.len(),
            Timestamp::UNIX_EPOCH,
        );
        entry.identity = Some(identity);
        entry
    }

    async fn collect_paths(mut entries: EntryStream) -> Vec<PathBuf> {
        let mut paths = Vec::new();
        while let Some(entry) = entries.next().await {
            paths.push(entry.unwrap().path.as_path().to_path_buf());
        }
        paths
    }

    #[tokio::test]
    async fn session_runtime_multiplexes_two_ordered_scans() {
        let root = tempfile::TempDir::new().unwrap();
        std::fs::create_dir(root.path().join("dir")).unwrap();
        std::fs::write(root.path().join("a"), b"a").unwrap();
        std::fs::write(root.path().join("dir").join("b"), b"b").unwrap();

        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let (client_reader, client_writer) = tokio::io::split(client_io);
        let (server_reader, server_writer) = tokio::io::split(server_io);

        let server = tokio::spawn(async move {
            let mut session =
                ServerRemoteSession::accept(server_reader, server_writer, RouterConfig::default())
                    .await
                    .unwrap();
            let handler = session.scan_handler();
            let mut tasks = JoinSet::new();
            for _ in 0..2 {
                let request = session.next_request().await.unwrap().unwrap();
                let IncomingRequest::Scan(incoming) = request else {
                    panic!("expected scan request");
                };
                let handler = handler.clone();
                tasks.spawn(async move {
                    handler.serve(incoming).await.unwrap();
                });
            }
            while let Some(result) = tasks.join_next().await {
                result.unwrap();
            }
        });

        let session = ClientRemoteSession::connect(
            client_reader,
            client_writer,
            crate::remote::operand::SessionQuery::Destination {
                assume_exclusive_destination: false,
                path: root.path(),
                source: crate::rooted_fs::operand::SourceShape::Directory { basename: None },
                preview: false,
                intent: Default::default(),
            },
            RouterConfig::default(),
        )
        .await
        .unwrap();
        let request = ScanRequest {
            respect_gitignore: false,
            include_git_dir: false,
            follow_symlinks: false,
            max_depth: None,
            metadata: EntryMetadataRequest {
                unix_mode: cfg!(unix),
                symlink_target: true,
                identity: true,
                hardlink_group: false,
            },
        };
        let first_handle = session.request_handle();
        let second_handle = first_handle.clone();
        let first =
            tokio::spawn(
                async move { collect_paths(first_handle.scan(request).await.unwrap()).await },
            );
        let second =
            tokio::spawn(
                async move { collect_paths(second_handle.scan(request).await.unwrap()).await },
            );
        let (first, second) = tokio::join!(first, second);
        let first = first.unwrap();
        let second = second.unwrap();
        server.await.unwrap();

        let expected = vec![
            PathBuf::from("a"),
            PathBuf::from("dir"),
            PathBuf::from("dir/b"),
        ];
        assert_eq!(first, expected);
        assert_eq!(second, expected);
    }

    #[test]
    fn signature_budget_preflight_avoids_unbounded_index_growth() {
        let block_size = choose_signature_block_size(80 * 1024 * 1024 * 1024);
        assert_eq!(block_size, 1024 * 1024);
        let expected_blocks = (80_u64 * 1024 * 1024 * 1024).div_ceil(u64::from(block_size));
        assert!(expected_blocks > u64::try_from(BasisIndexLimits::default().max_blocks).unwrap());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn session_runtime_multiplexes_scan_and_signatures() {
        let root = tempfile::TempDir::new().unwrap();
        std::fs::create_dir(root.path().join("dir")).unwrap();
        std::fs::write(root.path().join("a"), b"a").unwrap();
        let data = (0..10_000)
            .map(|index| (index % 251) as u8)
            .collect::<Vec<_>>();
        std::fs::write(root.path().join("data.bin"), &data).unwrap();

        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let (client_reader, client_writer) = tokio::io::split(client_io);
        let (server_reader, server_writer) = tokio::io::split(server_io);

        let server = tokio::spawn(async move {
            let mut session =
                ServerRemoteSession::accept(server_reader, server_writer, RouterConfig::default())
                    .await
                    .unwrap();
            let scan_handler = session.scan_handler();
            let signature_handler = session.signature_handler().unwrap();
            let mut tasks = JoinSet::new();

            for _ in 0..2 {
                match session.next_request().await.unwrap().unwrap() {
                    #[cfg(unix)]
                    IncomingRequest::PublishPage(_) => panic!("unexpected publication page"),
                    IncomingRequest::Scan(incoming) => {
                        let handler = scan_handler.clone();
                        tasks.spawn(async move {
                            handler.serve(incoming).await.unwrap();
                        });
                    }
                    IncomingRequest::Signatures(incoming) => {
                        let handler = signature_handler.clone();
                        tasks.spawn(async move {
                            handler.serve(incoming).await.unwrap();
                        });
                    }
                    IncomingRequest::SourceIgnore(_)
                    | IncomingRequest::Hash(_)
                    | IncomingRequest::File(_)
                    | IncomingRequest::FileFetch(_)
                    | IncomingRequest::FetchPage(_)
                    | IncomingRequest::Group(_)
                    | IncomingRequest::Metadata(_)
                    | IncomingRequest::Mutation(_)
                    | IncomingRequest::Xattr(_)
                    | IncomingRequest::Acl(_)
                    | IncomingRequest::BsdFlags(_)
                    | IncomingRequest::AcquireRoot(_)
                    | IncomingRequest::CopiedRoot(_)
                    | IncomingRequest::NamespaceBegin(_)
                    | IncomingRequest::Namespace(_) => {
                        panic!("unexpected mutation request")
                    }
                }
            }

            while let Some(result) = tasks.join_next().await {
                result.unwrap();
            }
        });

        let session = ClientRemoteSession::connect(
            client_reader,
            client_writer,
            crate::remote::operand::SessionQuery::Destination {
                assume_exclusive_destination: false,
                path: root.path(),
                source: crate::rooted_fs::operand::SourceShape::Directory { basename: None },
                preview: false,
                intent: Default::default(),
            },
            RouterConfig::default(),
        )
        .await
        .unwrap();
        let scan_request = ScanRequest {
            respect_gitignore: false,
            include_git_dir: false,
            follow_symlinks: false,
            max_depth: None,
            metadata: EntryMetadataRequest {
                unix_mode: cfg!(unix),
                symlink_target: true,
                identity: true,
                hardlink_group: false,
            },
        };
        let signature_basis = file_entry(root.path(), "data.bin");

        let entries = session.scan(scan_request).await.unwrap();
        let (paths, delta_basis) = tokio::join!(
            collect_paths(entries),
            session.delta_basis(&signature_basis, BasisIndexLimits::default())
        );
        server.await.unwrap();

        let delta_basis = delta_basis.unwrap().unwrap();
        assert_eq!(delta_basis.block_size(), 4 * 1024);
        assert_eq!(delta_basis.block_count(), 3);
        assert_eq!(
            paths,
            vec![
                PathBuf::from("a"),
                PathBuf::from("data.bin"),
                PathBuf::from("dir")
            ]
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn session_runtime_dispatches_verified_file_transfer() {
        let source_root = tempfile::TempDir::new().unwrap();
        let destination_root = tempfile::TempDir::new().unwrap();
        let data = b"runtime-transfer";
        std::fs::write(source_root.path().join("file.bin"), data).unwrap();
        std::fs::write(destination_root.path().join("file.bin"), b"old").unwrap();
        let authority =
            crate::endpoint::source_root::SourceRoot::open(source_root.path().to_path_buf())
                .await
                .unwrap();
        let source = authority
            .entries(Default::default())
            .try_collect::<Vec<_>>()
            .await
            .unwrap()
            .remove(0);
        let destination = file_entry(destination_root.path(), "file.bin");
        let expectation = crate::protocol::WireFileBasis::new(
            destination.size,
            *destination.identity.unwrap().as_bytes(),
        );

        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let (client_reader, client_writer) = tokio::io::split(client_io);
        let (server_reader, server_writer) = tokio::io::split(server_io);
        let server = tokio::spawn(async move {
            let mut session =
                ServerRemoteSession::accept(server_reader, server_writer, RouterConfig::default())
                    .await
                    .unwrap();
            let mut tasks = tokio::task::JoinSet::new();
            let request = session.next_fixture_request(&mut tasks).await.unwrap();
            let IncomingRequest::File(incoming) = request else {
                panic!("expected file request");
            };
            session
                .file_handler()
                .unwrap()
                .serve(incoming)
                .await
                .unwrap()
        });

        let session = ClientRemoteSession::connect(
            client_reader,
            client_writer,
            crate::remote::operand::SessionQuery::Destination {
                assume_exclusive_destination: false,
                path: destination_root.path(),
                source: crate::rooted_fs::operand::SourceShape::Directory { basename: None },
                preview: false,
                intent: Default::default(),
            },
            RouterConfig::default(),
        )
        .await
        .unwrap();
        let namespace = session
            .request_handle()
            .begin_namespace_qualification()
            .await
            .unwrap();
        namespace
            .qualify(crate::engine::namespace::NamespaceParent::Root)
            .await
            .unwrap();
        namespace.seal().await.unwrap();
        drop(namespace);
        let sent = session
            .transfer_file(
                authority,
                source,
                crate::remote::transfer::TransferDestination::whole(
                    RelativePath::new("file.bin").unwrap(),
                    expectation,
                ),
            )
            .await
            .unwrap();
        let received = server.await.unwrap();

        assert_eq!(sent, received);
        assert_eq!(
            std::fs::read(destination_root.path().join("file.bin")).unwrap(),
            data
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn session_runtime_dispatches_metadata_update() {
        use std::os::unix::fs::MetadataExt;

        let destination_root = tempfile::TempDir::new().unwrap();
        std::fs::write(destination_root.path().join("file"), b"data").unwrap();

        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let (client_reader, client_writer) = tokio::io::split(client_io);
        let (server_reader, server_writer) = tokio::io::split(server_io);
        let server = tokio::spawn(async move {
            let mut session =
                ServerRemoteSession::accept(server_reader, server_writer, RouterConfig::default())
                    .await
                    .unwrap();
            let mut tasks = tokio::task::JoinSet::new();
            let request = session.next_fixture_request(&mut tasks).await.unwrap();
            let IncomingRequest::Metadata(incoming) = request else {
                panic!("expected metadata request");
            };
            session
                .metadata_handler()
                .unwrap()
                .serve(incoming)
                .await
                .unwrap();
        });

        let session = ClientRemoteSession::connect(
            client_reader,
            client_writer,
            crate::remote::operand::SessionQuery::Destination {
                assume_exclusive_destination: false,
                path: destination_root.path(),
                source: crate::rooted_fs::operand::SourceShape::Directory { basename: None },
                preview: false,
                intent: Default::default(),
            },
            RouterConfig::default(),
        )
        .await
        .unwrap();
        let namespace = session
            .request_handle()
            .begin_namespace_qualification()
            .await
            .unwrap();
        namespace
            .qualify(crate::engine::namespace::NamespaceParent::Root)
            .await
            .unwrap();
        namespace.seal().await.unwrap();
        drop(namespace);
        let modified = Timestamp::new(1_600_000_020, 0).unwrap();
        session
            .apply_metadata(
                metadata::observed_metadata(
                    &RelativePath::new("file").unwrap(),
                    EntryKind::File,
                    crate::endpoint::local_identity::metadata_identity(
                        &std::fs::symlink_metadata(destination_root.path().join("file")).unwrap(),
                        EntryKind::File,
                    )
                    .unwrap(),
                    Some(0o640),
                    Some(modified),
                    &crate::rooted_fs::MetadataPreservation::default(),
                )
                .unwrap(),
            )
            .await
            .unwrap();
        server.await.unwrap();

        let metadata = std::fs::metadata(destination_root.path().join("file")).unwrap();
        assert_eq!(metadata.mode() & 0o7777, 0o640);
        assert_eq!(metadata.mtime(), modified.seconds());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn session_runtime_dispatches_namespace_mutations() {
        let destination_root = tempfile::TempDir::new().unwrap();
        std::fs::write(destination_root.path().join("old"), b"old").unwrap();

        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let (client_reader, client_writer) = tokio::io::split(client_io);
        let (server_reader, server_writer) = tokio::io::split(server_io);
        let server = tokio::spawn(crate::remote::serve::serve_transport(
            server_reader,
            server_writer,
            RouterConfig::default(),
        ));

        let session = ClientRemoteSession::connect(
            client_reader,
            client_writer,
            crate::remote::operand::SessionQuery::Destination {
                assume_exclusive_destination: false,
                path: destination_root.path(),
                source: crate::rooted_fs::operand::SourceShape::Directory { basename: None },
                preview: false,
                intent: Default::default(),
            },
            RouterConfig::default(),
        )
        .await
        .unwrap();
        let namespace = session
            .request_handle()
            .begin_namespace_qualification()
            .await
            .unwrap();
        let dir = RelativePath::new("dir").unwrap();
        namespace
            .qualify(crate::engine::namespace::NamespaceParent::Root)
            .await
            .unwrap();
        namespace
            .qualify(crate::engine::namespace::NamespaceParent::Directory(
                dir.clone(),
            ))
            .await
            .unwrap();
        namespace.seal().await.unwrap();
        session.create_directory(&dir).await.unwrap();
        let link = RelativePath::new("link").unwrap();
        session
            .replace_symlink(&link, Path::new("../target"), None, None)
            .await
            .unwrap();
        session
            .remove(&RelativePath::new("old").unwrap(), false, None)
            .await
            .unwrap();
        session.remove(&dir, true, None).await.unwrap();
        drop(namespace);
        drop(session);
        let result = server.await.unwrap();
        if let Err(error) = result {
            assert!(matches!(error, crate::remote::serve::ServeError::Session(
                RemoteSessionError::Router(error)) if matches!(error.as_ref(), crate::remote::router::RouterError::TransportEof)));
        }

        assert!(!destination_root.path().join("old").exists());
        assert!(!destination_root.path().join("dir").exists());
        assert_eq!(
            std::fs::read_link(destination_root.path().join("link")).unwrap(),
            Path::new("../target")
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn session_file_handler_survives_root_path_swap() {
        use std::os::unix::fs::symlink;

        let source_root = tempfile::TempDir::new().unwrap();
        let parent = tempfile::TempDir::new().unwrap();
        let outside = tempfile::TempDir::new().unwrap();
        let root_path = parent.path().join("root");
        let moved_path = parent.path().join("moved");
        std::fs::create_dir(&root_path).unwrap();
        std::fs::write(root_path.join("file.bin"), b"pinned-old").unwrap();
        std::fs::write(outside.path().join("file.bin"), b"outside").unwrap();
        std::fs::write(source_root.path().join("file.bin"), b"new").unwrap();
        let authority =
            crate::endpoint::source_root::SourceRoot::open(source_root.path().to_path_buf())
                .await
                .unwrap();
        let source = authority
            .entries(Default::default())
            .try_collect::<Vec<_>>()
            .await
            .unwrap()
            .remove(0);
        let destination = file_entry(&root_path, "file.bin");
        let expectation = crate::protocol::WireFileBasis::new(
            destination.size,
            *destination.identity.unwrap().as_bytes(),
        );

        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let (client_reader, client_writer) = tokio::io::split(client_io);
        let (server_reader, server_writer) = tokio::io::split(server_io);
        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();

        let server = tokio::spawn(async move {
            let mut session =
                ServerRemoteSession::accept(server_reader, server_writer, RouterConfig::default())
                    .await
                    .unwrap();
            ready_tx.send(()).unwrap();
            let mut tasks = tokio::task::JoinSet::new();
            let request = session.next_fixture_request(&mut tasks).await.unwrap();
            let IncomingRequest::File(incoming) = request else {
                panic!("expected file request");
            };
            session
                .file_handler()
                .unwrap()
                .serve(incoming)
                .await
                .unwrap();
        });

        let session = ClientRemoteSession::connect(
            client_reader,
            client_writer,
            crate::remote::operand::SessionQuery::Destination {
                assume_exclusive_destination: false,
                path: &root_path,
                source: crate::rooted_fs::operand::SourceShape::Directory { basename: None },
                preview: false,
                intent: Default::default(),
            },
            RouterConfig::default(),
        )
        .await
        .unwrap();
        ready_rx.await.unwrap();
        let namespace = session
            .request_handle()
            .begin_namespace_qualification()
            .await
            .unwrap();
        namespace
            .qualify(crate::engine::namespace::NamespaceParent::Root)
            .await
            .unwrap();
        namespace.seal().await.unwrap();
        drop(namespace);
        std::fs::rename(&root_path, &moved_path).unwrap();
        symlink(outside.path(), &root_path).unwrap();

        session
            .transfer_file(
                authority,
                source,
                crate::remote::transfer::TransferDestination::whole(
                    RelativePath::new("file.bin").unwrap(),
                    expectation,
                ),
            )
            .await
            .unwrap();
        server.await.unwrap();

        assert_eq!(std::fs::read(moved_path.join("file.bin")).unwrap(), b"new");
        assert_eq!(
            std::fs::read(outside.path().join("file.bin")).unwrap(),
            b"outside"
        );
    }
}
