use super::metadata::request_metadata;
use super::mutation::{
    request_copy_file, request_create_directory_with_access, request_prepare_existing_directory,
    request_remove, request_replace_symlink,
};
use super::{ClientRemoteSession, RemoteSessionError, Result};
use crate::endpoint::source_root::SourceRoot;
use crate::endpoint::Capabilities as EndpointCapabilities;
use crate::engine::compression::CompressionPolicy;
use crate::engine::domain::{Entry, EntryIdentity, EntryKind, RelativePath, Timestamp};
use crate::engine::reconcile::EntryStream;
use crate::engine::scan::ScanRequest;
use crate::engine::work::TransferSummary;
use crate::protocol::{CapabilitySet, FrameKind, Operation, PlatformOs, ProtocolVersion};
use crate::remote::hash::{request_content_hash, require_blake3};
use crate::remote::router::RouterSender;
use crate::remote::signature::{
    choose_signature_block_size, request_signatures, RemoteSignatureError, SignatureEvent,
    SignatureStream,
};
use crate::remote::transfer::{
    request_file_transfer, request_file_transfer_with_stream_policy, TransferDestination,
    TransferMetadata, TransferPreservationRequest, TransferStreamPolicy,
};
use crate::remote::xattr::request_read_xattrs;
use crate::transfer::delta::{
    BasisBlock, BasisIndex, BasisIndexBuilder, BasisIndexError, BasisIndexLimits,
};
use futures::StreamExt;
use std::path::Path;

/// Cloneable request authority for one already-negotiated remote session.
///
/// This deliberately does not own the frame router, incoming-stream receiver,
/// transport, or SSH child. `ClientRemoteSession` remains the sole lifecycle
/// owner while scheduler tasks clone this lightweight handle to open independent
/// multiplexed request streams through the shared bounded `RouterSender`.
#[derive(Clone)]
pub struct ClientRemoteHandle {
    operation: Operation,
    peer: PlatformOs,
    protocol_version: ProtocolVersion,
    serial_file_window: bool,
    wide_push_window: bool,
    wide_file_window: bool,
    #[cfg(feature = "ssh")]
    bounded_preflight_reads: bool,
    capabilities: EndpointCapabilities,
    sender: RouterSender,
    binding: std::sync::Arc<ClientRootBinding>,
}

/// One acknowledged root epoch, shared by the session and every request handle.
/// The cell serializes acquisition; an interrupted attempt closes the session
/// rather than retrying against a possibly acquired but unacknowledged root.
pub(super) struct ClientRootBinding {
    intent: crate::protocol::SessionIntent,
    #[cfg(unix)]
    assume_exclusive_destination: bool,
    initial: crate::protocol::SessionReady,
    acquired: tokio::sync::OnceCell<crate::protocol::SessionReady>,
}

impl ClientRootBinding {
    pub(super) fn new(
        initial: crate::protocol::SessionReady,
        intent: crate::protocol::SessionIntent,
        #[cfg(unix)] assume_exclusive_destination: bool,
    ) -> Self {
        Self {
            intent,
            #[cfg(unix)]
            assume_exclusive_destination,
            initial,
            acquired: tokio::sync::OnceCell::new(),
        }
    }

    pub(super) fn ready(&self) -> &crate::protocol::SessionReady {
        self.acquired.get().unwrap_or(&self.initial)
    }
}

struct AcquisitionAttempt(Option<RouterSender>);

impl Drop for AcquisitionAttempt {
    fn drop(&mut self) {
        if let Some(sender) = self.0.take() {
            sender.fail(std::sync::Arc::new(
                crate::remote::router::RouterError::SessionFailed(
                    "root acquisition ended without a trusted acknowledgement".to_owned(),
                ),
            ));
        }
    }
}

#[cfg(all(test, unix))]
#[path = "client_binding_tests.rs"]
mod binding_tests;

impl ClientRemoteSession {
    pub fn request_handle(&self) -> ClientRemoteHandle {
        ClientRemoteHandle {
            operation: self.operation,
            peer: self.server.platform.os,
            protocol_version: self.server.version,
            serial_file_window: self
                .server
                .capabilities
                .contains(CapabilitySet::SERIAL_FILE_WINDOW),
            wide_push_window: self
                .server
                .capabilities
                .contains(CapabilitySet::WIDE_PUSH_WINDOW),
            wide_file_window: self
                .server
                .capabilities
                .contains(CapabilitySet::WIDE_FILE_WINDOW),
            #[cfg(feature = "ssh")]
            bounded_preflight_reads: self
                .server
                .capabilities
                .contains(CapabilitySet::BOUNDED_PREFLIGHT_READS),
            capabilities: self.capabilities,
            sender: self.router.sender(),
            binding: std::sync::Arc::clone(&self.binding),
        }
    }
}

impl ClientRemoteHandle {
    /// Combine local work admission with the peer's advertised limit before
    /// opening transfer streams. Waiting on the server after Data arrives
    /// could instead exhaust router receive permits.
    pub const fn limit_file_window(&self, requested: usize) -> usize {
        if self.serial_file_window && requested > 1 {
            1
        } else {
            requested
        }
    }

    #[cfg(feature = "ssh")]
    pub(crate) fn preflight_window(&self, files: std::num::NonZeroUsize) -> std::num::NonZeroUsize {
        // Only read-only PULL comparisons get extra flight. Namespace
        // batches and peers without native admission keep the old limit.
        if self.bounded_preflight_reads
            && self.supports_wide_transfers()
            && crate::resource::ProcessProfile::supports_wide_transfers()
        {
            files.min(std::num::NonZeroUsize::new(64).unwrap())
        } else {
            files.min(self.sender.preflight_window())
        }
    }

    pub(crate) const fn supports_wide_push(&self) -> bool {
        self.wide_push_window && !self.serial_file_window
    }

    pub(crate) const fn supports_wide_file_window(&self) -> bool {
        self.wide_file_window && self.supports_wide_push()
    }

    #[cfg(feature = "ssh")]
    pub(crate) fn supports_wide_transfers(&self) -> bool {
        // Older agents advertising the same router capacity may still
        // schedule only 64 fetches. They queue the rest before capture.
        self.supports_wide_file_window()
            && self.sender.has_wide_stream_budget()
            && !self.sender.has_idle_timeout()
    }

    pub(crate) fn supports_directory_chains(&self) -> bool {
        let binding = self.binding();
        binding.capabilities.contains(CapabilitySet::MKDIR_CHAINS)
            && self.supports_wide_push()
            && self.operation == Operation::Push
            && !binding.pending
            && !binding.copied_root
            && binding.resolved == crate::protocol::ResolvedOperand::Tree
            && !self.sender.has_idle_timeout()
    }

    pub(crate) fn supports_directory_pages(&self) -> bool {
        self.supports_finalize_chains()
            && self
                .binding()
                .capabilities
                .contains(CapabilitySet::PUSH_DIRECTORY_PAGE)
    }

    pub(crate) fn supports_finalize_chains(&self) -> bool {
        self.supports_directory_chains()
            && self
                .binding()
                .capabilities
                .contains(CapabilitySet::FINALIZE_CHAINS)
    }

    /// Close remote admission and unblock outstanding requests. The session
    /// owner must still drain local work and join the transport.
    pub fn cancel_requests(&self) {
        self.sender.fail(std::sync::Arc::new(
            crate::remote::router::RouterError::ShuttingDown,
        ));
    }

    /// Begin before scans: sealing and all native effects use the same
    /// server-owned per-run original parent catalogue.
    pub async fn begin_namespace_qualification(
        &self,
    ) -> Result<std::sync::Arc<dyn crate::engine::namespace::NamespaceQualification>> {
        if self.operation == Operation::Pull {
            return Err(RemoteSessionError::OperationMismatch {
                operation: self.operation,
                kind: FrameKind::NamespaceRequest,
            });
        }
        let qualification = crate::remote::namespace::begin(
            self.sender.clone(),
            self.peer,
            matches!(
                self.binding.ready().resolved,
                crate::protocol::ResolvedOperand::Entry { .. }
            ),
            self.binding.ready().pending,
            self.binding.ready().capabilities,
        )
        .await?
        .with_pending_copied_root(self.binding.ready().copied_root && self.binding.ready().pending);
        #[cfg(unix)]
        let qualification =
            qualification.with_mount_policy(crate::remote::destination_mount_policy(
                self.binding.intent,
                self.binding.assume_exclusive_destination,
            ));
        Ok(std::sync::Arc::new(qualification))
    }

    /// Observes explicit backup DEST parents in this run's existing owner.
    /// Begin remains mandatory; this proxy cannot establish native authority.
    pub fn backup_namespace_qualification(
        &self,
    ) -> Result<std::sync::Arc<dyn crate::engine::namespace::NamespaceQualification>> {
        if self.operation == Operation::Pull {
            return Err(RemoteSessionError::OperationMismatch {
                operation: self.operation,
                kind: FrameKind::NamespaceRequest,
            });
        }
        let qualification = crate::remote::namespace::backup(self.sender.clone(), self.peer);
        #[cfg(unix)]
        let qualification =
            qualification.with_mount_policy(crate::remote::destination_mount_policy(
                self.binding.intent,
                self.binding.assume_exclusive_destination,
            ));
        Ok(std::sync::Arc::new(qualification))
    }

    pub async fn source_ignored(
        &self,
        path: &RelativePath,
        is_directory: bool,
        respect_gitignore: bool,
    ) -> Result<bool> {
        if self.operation != Operation::Pull {
            return Err(RemoteSessionError::OperationMismatch {
                operation: self.operation,
                kind: FrameKind::SourceIgnoreRequest,
            });
        }
        Ok(crate::remote::source_ignore::request_source_ignore(
            &self.sender,
            path,
            is_directory,
            respect_gitignore,
            self.peer,
        )
        .await?)
    }

    pub fn binding(&self) -> &crate::protocol::SessionReady {
        self.binding.ready()
    }

    /// Full preflight has drained scans and selected a Create at this address.
    pub async fn acquire_root_for_create(&self, create: &RelativePath) -> Result<()> {
        self.require_push(FrameKind::AcquireRoot)?;
        if !self.binding().pending {
            return Ok(());
        }
        self.binding
            .acquired
            .get_or_try_init(|| async {
                let mut attempt = AcquisitionAttempt(Some(self.sender.clone()));
                let ready = self.request_root_acquisition(create).await?;
                attempt.0 = None;
                Ok::<_, super::RemoteSessionError>(ready)
            })
            .await?;
        Ok(())
    }

    async fn request_root_acquisition(
        &self,
        create: &RelativePath,
    ) -> Result<crate::protocol::SessionReady> {
        let request = crate::protocol::AcquireRoot {
            create: crate::remote::path::encode_relative_path(create.as_path())
                .map_err(|error| crate::remote::RemoteError::Io(std::io::Error::other(error)))?,
        };
        let payload = self
            .root_control(FrameKind::AcquireRoot, request.encode())
            .await?;
        self.decode_root_acquisition(&payload)
    }

    pub(crate) async fn inspect_copied_source(
        &self,
    ) -> Result<crate::rooted_fs::operand::CopiedRootMetadata> {
        use crate::protocol::copied_root::{self, CopiedRootRequest};
        let payload = self.copied_root_control(CopiedRootRequest::Inspect).await?;
        Ok(copied_root::decode_metadata(&payload).map_err(crate::remote::RemoteError::from)?)
    }

    pub(crate) async fn prepare_copied_destination(
        &self,
        access: Option<crate::rooted_fs::DirectoryAccess>,
    ) -> Result<()> {
        use crate::protocol::copied_root::CopiedRootRequest;
        self.binding
            .acquired
            .get_or_try_init(|| async {
                let mut attempt = AcquisitionAttempt(Some(self.sender.clone()));
                let payload = self
                    .copied_root_control(CopiedRootRequest::Prepare { access })
                    .await?;
                let ready = self.decode_root_acquisition(&payload)?;
                attempt.0 = None;
                Ok::<_, RemoteSessionError>(ready)
            })
            .await?;
        Ok(())
    }

    pub(crate) async fn finalize_copied_destination(
        &self,
        mode: Option<u32>,
        modified: Option<Timestamp>,
    ) -> Result<()> {
        use crate::protocol::copied_root::CopiedRootRequest;
        if !self
            .copied_root_control(CopiedRootRequest::finalize(mode, modified))
            .await?
            .is_empty()
        {
            return Err(crate::remote::RemoteError::InvalidRoot(
                "invalid copied root finalization acknowledgement",
            )
            .into());
        }
        Ok(())
    }

    async fn copied_root_control(
        &self,
        request: crate::protocol::copied_root::CopiedRootRequest,
    ) -> Result<bytes::Bytes> {
        self.root_control(
            FrameKind::CopiedRoot,
            request.encode().map_err(crate::remote::RemoteError::from)?,
        )
        .await
    }

    async fn root_control(&self, kind: FrameKind, payload: bytes::Bytes) -> Result<bytes::Bytes> {
        let mut inbox = self.sender.open_stream()?;
        let id = inbox.stream_id();
        let frame = crate::protocol::Frame::new(
            kind,
            crate::protocol::FrameFlags::FINAL | crate::protocol::FrameFlags::ACK_REQUIRED,
            id,
            payload,
        )
        .map_err(crate::remote::RemoteError::from)?;
        self.sender.send(frame).await?;
        let routed = inbox.recv().await?.ok_or_else(|| {
            crate::remote::RemoteError::Protocol(crate::protocol::ProtocolError::InvalidMessage(
                "acquisition ended before acknowledgement",
            ))
        })?;
        let frame = routed.frame();
        if let Some(error) = crate::remote::router::stream_error(frame) {
            return Err(RemoteSessionError::Peer(error));
        }
        if frame.kind() != FrameKind::Ack || !frame.flags().is_empty() {
            return Err(crate::remote::RemoteError::Protocol(
                crate::protocol::ProtocolError::InvalidMessage(
                    "invalid acquisition acknowledgement",
                ),
            )
            .into());
        }
        Ok(frame.payload().clone())
    }

    fn decode_root_acquisition(&self, payload: &[u8]) -> Result<crate::protocol::SessionReady> {
        let ready = crate::protocol::SessionReady::decode(payload)
            .map_err(crate::remote::RemoteError::from)?;
        crate::remote::validate_session_intent(
            self.operation,
            self.binding.intent,
            &EndpointCapabilities::from_negotiated_wire(
                ready.capabilities,
                ready.modtime_precision_ns,
            ),
        )?;
        if ready.capabilities != self.binding.initial.capabilities {
            return Err(crate::remote::RemoteError::Protocol(
                crate::protocol::ProtocolError::InvalidMessage(
                    "acquisition changed session capabilities",
                ),
            )
            .into());
        }
        if ready.pending
            || ready.resolved != self.binding.initial.resolved
            || ready.source_shape != self.binding.initial.source_shape
            || ready.copied_root != self.binding.initial.copied_root
        {
            return Err(crate::remote::RemoteError::Protocol(
                crate::protocol::ProtocolError::InvalidMessage(
                    "acquisition changed operand binding",
                ),
            )
            .into());
        }
        Ok(ready)
    }

    pub const fn operation(&self) -> Operation {
        self.operation
    }

    pub fn intent(&self) -> crate::protocol::SessionIntent {
        self.binding.intent
    }

    pub(crate) fn require_pull(&self, kind: FrameKind) -> Result<()> {
        if self.operation != Operation::Pull {
            return Err(RemoteSessionError::OperationMismatch {
                operation: self.operation,
                kind,
            });
        }
        Ok(())
    }

    pub const fn peer_platform(&self) -> PlatformOs {
        self.peer
    }

    pub const fn protocol_version(&self) -> ProtocolVersion {
        self.protocol_version
    }

    pub const fn capabilities(&self) -> &EndpointCapabilities {
        &self.capabilities
    }

    pub fn supports_pruned_source_entries(&self) -> bool {
        self.binding
            .ready()
            .capabilities
            .contains(CapabilitySet::PRUNED_SOURCE_ENTRIES)
    }

    pub fn supports_tree_spelling(&self) -> bool {
        self.binding
            .ready()
            .capabilities
            .contains(CapabilitySet::TREE_SPELLING)
    }

    /// The session's frame router sender. Executors open fetch streams
    /// directly; request helpers wrap it for standard RPCs.
    pub fn sender(&self) -> crate::remote::router::RouterSender {
        self.sender.clone()
    }

    pub async fn scan(&self, request: ScanRequest) -> crate::remote::scan::Result<EntryStream> {
        self.scan_observed(request, None, |_| {}).await
    }

    /// Observe entries as the remote discovery spool accepts them, not on replay.
    pub async fn scan_observed(
        &self,
        request: ScanRequest,
        selected: Option<RelativePath>,
        observe: impl FnMut(&Entry),
    ) -> crate::remote::scan::Result<EntryStream> {
        crate::remote::scan::request_observed_scan(
            &self.sender,
            request,
            selected,
            self.peer,
            self.operation == Operation::Pull,
            self.supports_pruned_source_entries(),
            observe,
        )
        .await
    }

    /// Capture OLD for planning, seeding original directory profiles when the
    /// run and the peer support the scan trailer.
    pub async fn scan_for_planning(
        &self,
        request: ScanRequest,
        selected: Option<RelativePath>,
        namespace: &dyn crate::engine::namespace::NamespaceQualification,
        observe: impl FnMut(&Entry),
    ) -> crate::remote::scan::Result<EntryStream> {
        if selected.is_none()
            && self.operation != Operation::Pull
            && namespace.wants_scan_profiles()
        {
            crate::remote::scan::request_profiled_scan(
                &self.sender,
                request,
                self.peer,
                namespace,
                observe,
            )
            .await
        } else {
            self.scan_observed(request, selected, observe).await
        }
    }

    /// Metadata for one physical name; directories are returned without children.
    pub async fn scan_entry(
        &self,
        request: ScanRequest,
        path: RelativePath,
    ) -> crate::remote::scan::Result<EntryStream> {
        self.scan_observed(request, Some(path), |_| {}).await
    }

    pub(crate) async fn existing_fingerprint(
        &self,
        basis: &Entry,
        options: crate::endpoint::existing::FingerprintOptions,
    ) -> crate::remote::hash::Result<crate::endpoint::existing::ExistingFingerprint> {
        require_blake3(&self.capabilities)?;
        crate::remote::hash::request_existing_fingerprint(&self.sender, basis, self.peer, options)
            .await
    }

    pub async fn content_hash(
        &self,
        basis: &Entry,
    ) -> crate::remote::hash::Result<[u8; crate::protocol::HASH_DIGEST_LEN]> {
        require_blake3(&self.capabilities)?;
        request_content_hash(&self.sender, basis, self.peer).await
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
        request_signatures(&self.sender, &basis.path, basis.size, identity, self.peer).await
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
        source_root: SourceRoot,
        source: Entry,
        destination: TransferDestination,
    ) -> Result<TransferSummary> {
        self.require_push(FrameKind::FileBegin)?;
        request_file_transfer(&self.sender, source_root, source, destination, self.peer)
            .await
            .map_err(Into::into)
    }

    pub async fn transfer_file_with_metadata(
        &self,
        source_root: SourceRoot,
        source: Entry,
        destination: TransferDestination,
        metadata: TransferMetadata,
    ) -> Result<TransferSummary> {
        self.require_push(FrameKind::FileBegin)?;
        self.transfer_file_with_policy(source_root, source, destination, metadata, None)
            .await
    }

    /// `compression` selects per-file chunk compression for the transfer
    /// (`-z`/`--compress`); `None` disables it. The peer must have negotiated
    /// the ZSTD capability.
    pub async fn transfer_file_with_policy(
        &self,
        source_root: SourceRoot,
        source: Entry,
        destination: TransferDestination,
        metadata: TransferMetadata,
        compression: Option<CompressionPolicy>,
    ) -> Result<TransferSummary> {
        self.transfer_file_with_stream_policy(
            source_root,
            source,
            destination,
            metadata,
            TransferStreamPolicy {
                preservation: TransferPreservationRequest::default(),
                compression,
                preserve_flags: false,
            },
        )
        .await
        .map(|(summary, _)| summary)
    }

    pub async fn transfer_file_with_stream_policy(
        &self,
        source_root: SourceRoot,
        source: Entry,
        destination: TransferDestination,
        metadata: TransferMetadata,
        stream_policy: TransferStreamPolicy,
    ) -> Result<(TransferSummary, crate::rooted_fs::PublishedFileProof)> {
        self.require_push(FrameKind::FileBegin)?;
        crate::protocol::PreservationRequest {
            xattrs: stream_policy.preservation.xattrs,
            acls: stream_policy.preservation.acls,
            flags: stream_policy.preserve_flags,
            ..Default::default()
        }
        .validate(&self.capabilities)?;
        if stream_policy.compression.is_some() && !self.capabilities.zstd {
            return Err(RemoteSessionError::PeerLacksZstd);
        }
        request_file_transfer_with_stream_policy(
            &self.sender,
            source_root,
            source,
            destination,
            metadata,
            self.peer,
            stream_policy,
        )
        .await
        .map_err(Into::into)
    }

    pub(crate) async fn revalidate_publication(
        &self,
        proof: &crate::rooted_fs::PublishedEntryProof,
    ) -> Result<()> {
        self.require_push(FrameKind::Mutation)?;
        super::mutation::request_verify_publication(&self.sender, proof, self.peer)
            .await
            .map_err(Into::into)
    }

    pub(crate) async fn revalidate_existing_destination(
        &self,
        path: &RelativePath,
        identity: EntryIdentity,
    ) -> Result<[u8; 32]> {
        self.require_push(FrameKind::Mutation)?;
        super::mutation::request_verify_destination(
            &self.sender,
            path,
            EntryKind::File,
            identity,
            self.peer,
        )
        .await
        .map_err(Into::into)
    }

    pub async fn apply_metadata(
        &self,
        metadata: crate::protocol::WireMetadata,
    ) -> Result<EntryIdentity> {
        self.require_push(FrameKind::Metadata)?;
        request_metadata(&self.sender, metadata, self.peer)
            .await
            .map_err(Into::into)
    }

    pub async fn finalize_directory_metadata(
        &self,
        path: &RelativePath,
        expected: EntryIdentity,
        unix_mode: Option<u32>,
        modified: Option<Timestamp>,
        preservation: &crate::rooted_fs::DirectoryPreservation,
    ) -> Result<()> {
        self.require_push(FrameKind::Metadata)?;
        super::directory::finalize(
            &self.sender,
            path,
            expected,
            unix_mode,
            modified,
            preservation,
            self.peer,
        )
        .await
        .map_err(Into::into)
    }

    pub async fn create_directory(&self, path: &RelativePath) -> Result<EntryIdentity> {
        self.create_directory_with_access(path, false).await
    }

    pub(crate) async fn create_directory_with_access(
        &self,
        path: &RelativePath,
        private: bool,
    ) -> Result<EntryIdentity> {
        self.require_push(FrameKind::Mutation)?;
        Ok(request_create_directory_with_access(&self.sender, path, self.peer, private).await?)
    }

    pub(crate) async fn respell_file(
        &self,
        old: &RelativePath,
        desired: &RelativePath,
        expected: EntryIdentity,
    ) -> Result<()> {
        self.require_push(FrameKind::Mutation)?;
        super::mutation::request_respell_file(&self.sender, old, desired, expected, self.peer)
            .await?;
        Ok(())
    }

    pub(crate) async fn create_directory_chain(
        &self,
        paths: &[RelativePath],
        siblings: bool,
    ) -> Result<crate::protocol::directory_chain::DirectoryChainReceipt> {
        use crate::protocol::ProtocolError;
        if !self.supports_directory_chains() || (siblings && !self.supports_directory_pages()) {
            return Err(
                crate::remote::RemoteError::from(ProtocolError::InvalidMessage(
                    "directory chains not enabled in this run",
                ))
                .into(),
            );
        }
        Ok(
            super::mutation::directory_chain::request(&self.sender, paths, siblings, self.peer)
                .await?,
        )
    }

    pub(crate) async fn finalize_directory_chain(
        &self,
        paths: &[RelativePath],
        siblings: bool,
        items: Vec<crate::protocol::directory_chain::FinalizeChainMember>,
    ) -> Result<crate::protocol::directory_chain::FinalizeChainReceipt> {
        if !self.supports_finalize_chains() || (siblings && !self.supports_directory_pages()) {
            return Err(crate::remote::RemoteError::from(
                crate::protocol::ProtocolError::InvalidMessage(
                    "finalizer chains not enabled in this run",
                ),
            )
            .into());
        }
        Ok(super::mutation::directory_chain::request_finalize(
            &self.sender,
            paths,
            siblings,
            items,
            self.peer,
        )
        .await?)
    }

    pub(crate) async fn prepare_existing_directory(
        &self,
        path: &RelativePath,
        expected: EntryIdentity,
        access: crate::rooted_fs::DirectoryAccess,
    ) -> Result<EntryIdentity> {
        self.require_push(FrameKind::Mutation)?;
        Ok(
            request_prepare_existing_directory(&self.sender, path, self.peer, expected, access)
                .await?,
        )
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
            &self.sender,
            path,
            target,
            expected_identity,
            modified,
            self.peer,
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
            &self.sender,
            path,
            is_directory,
            expected_identity,
            self.peer,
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
            &self.sender,
            source,
            destination,
            expected_source_identity,
            self.peer,
        )
        .await
        .map_err(Into::into)
    }

    /// Read the remote peer's extended attributes for one entry (`-X`). Used
    /// when the remote root is the source (a pull).
    pub async fn read_xattrs(
        &self,
        path: &RelativePath,
        kind: EntryKind,
        expected: EntryIdentity,
    ) -> Result<Vec<(std::ffi::OsString, Vec<u8>)>> {
        request_read_xattrs(&self.sender, path, kind, expected, self.peer)
            .await
            .map_err(Into::into)
    }

    pub(crate) fn require_push(&self, kind: FrameKind) -> Result<()> {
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
