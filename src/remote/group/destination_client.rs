//! The destination inbox stays registered through all publications and the
//! final original-creator proof acknowledgement, never just through FileEnd.
use super::declarations::add_to_seal;
use super::{GroupError, Result};
use crate::endpoint::io::Preservation;
use crate::engine::domain::EntryIdentity;
use crate::engine::work::TransferSummary;
use crate::protocol::{
    Frame, FrameFlags, FrameKind, WireAcl, WireGroupMember, WireGroupOpen, WireGroupResult,
    WireGroupRole, WireGroupSeal, WireGroupStep, WireXattr, WireXattrResult,
};
use crate::remote::router::{RouterSender, StreamInbox};

#[derive(Clone, Copy)]
pub(crate) struct DestinationReady {
    pub(crate) publish: bool,
    pub(crate) size: u64,
    pub(crate) digest: Option<[u8; 32]>,
    pub(crate) literal_bytes: u64,
    pub(crate) reused_bytes: u64,
}

pub(crate) struct DestinationGroup {
    sender: RouterSender,
    inbox: StreamInbox,
    input: Population,
    count: u64,
    digest: blake3::Hasher,
    seal: Option<WireGroupSeal>,
    prepared: bool,
    ready: Option<DestinationReady>,
    published: u64,
    healthy: bool,
}

enum Population {
    Stream(WireGroupOpen),
    Captured(TransferSummary),
}

impl DestinationGroup {
    pub(crate) fn adopted(
        sender: RouterSender,
        inbox: StreamInbox,
        summary: TransferSummary,
    ) -> Self {
        Self {
            sender,
            inbox,
            input: Population::Captured(summary),
            count: 0,
            digest: blake3::Hasher::new(),
            seal: None,
            prepared: false,
            ready: None,
            published: 0,
            healthy: true,
        }
    }

    pub(crate) fn declaration_count(&self) -> u64 {
        self.count
    }

    pub(crate) async fn publish_next(&mut self) -> Result<()> {
        self.publish(self.published).await
    }

    pub(crate) async fn prepare_adopted(&mut self) -> Result<()> {
        let Population::Captured(summary) = self.input else {
            return Err(GroupError::Phase("group is not an adopted file"));
        };
        self.seal_declarations().await?;
        self.prepared = true;
        let ready = self.receive_ready().await?;
        if !ready.publish
            || ready.size != summary.file_size
            || ready.digest != Some(summary.digest)
            || ready.literal_bytes != summary.literal_bytes
            || ready.reused_bytes != summary.reused_bytes
        {
            self.healthy = false;
            return Err(GroupError::Phase("adopted group changed verified capture"));
        }
        Ok(())
    }

    async fn seal_declarations(&mut self) -> Result<()> {
        if !self.healthy || self.count == 0 || self.prepared || self.seal.is_some() {
            self.healthy = false;
            return Err(GroupError::Phase("destination declaration sealing phase"));
        }
        self.healthy = false;
        let seal = WireGroupSeal {
            count: self.count,
            digest: *self.digest.finalize().as_bytes(),
        };
        self.send(FrameKind::GroupMembersEnd, seal.encode()?)
            .await?;
        if self.reply().await? != WireGroupResult::Declarations(seal) {
            return Err(GroupError::Phase("destination declaration acknowledgement"));
        }
        self.seal = Some(seal);
        self.healthy = true;
        Ok(())
    }
    pub(crate) async fn open(sender: RouterSender, open: WireGroupOpen) -> Result<Self> {
        if open.role != WireGroupRole::Destination {
            return Err(GroupError::Phase("destination group role"));
        }
        let payload = open.encode()?;
        let inbox = sender.open_stream()?;
        sender
            .send(Frame::new(
                FrameKind::GroupOpen,
                FrameFlags::empty(),
                inbox.stream_id(),
                payload,
            )?)
            .await?;
        Ok(Self {
            sender,
            inbox,
            input: Population::Stream(open),
            count: 0,
            digest: blake3::Hasher::new(),
            seal: None,
            prepared: false,
            ready: None,
            published: 0,
            healthy: true,
        })
    }

    pub(crate) async fn declare_destination(
        &mut self,
        path: &crate::engine::domain::RelativePath,
        old: Option<&crate::engine::domain::Entry>,
    ) -> Result<()> {
        use crate::engine::domain::EntryKind;
        let observation = old
            .map(|old| {
                let kind = match old.kind {
                    EntryKind::File => crate::protocol::WireEntryKind::File,
                    EntryKind::Directory => crate::protocol::WireEntryKind::Directory,
                    EntryKind::Symlink => crate::protocol::WireEntryKind::Symlink,
                };
                Ok::<_, GroupError>((
                    kind,
                    *old.identity
                        .ok_or(GroupError::Phase("missing OLD identity"))?
                        .as_bytes(),
                ))
            })
            .transpose()?;
        self.declare(WireGroupMember {
            ordinal: self.count,
            path: crate::remote::path::encode_relative_path(path.as_path())?,
            observation,
        })
        .await
    }

    pub(crate) async fn declare(&mut self, member: WireGroupMember) -> Result<()> {
        if !self.healthy || self.seal.is_some() || member.ordinal != self.count {
            self.healthy = false;
            return Err(GroupError::Phase(
                "destination declaration ordinal or phase",
            ));
        }
        self.healthy = false;
        let payload = add_to_seal(&mut self.digest, &member)?;
        self.send(FrameKind::GroupMember, payload).await?;
        self.count = self
            .count
            .checked_add(1)
            .ok_or(GroupError::Phase("destination declaration count overflow"))?;
        self.healthy = true;
        Ok(())
    }

    pub(crate) async fn prepare(
        &mut self,
        preservation: Preservation,
    ) -> Result<Option<DestinationReady>> {
        self.prepare_metadata(preservation, false).await
    }

    pub(crate) async fn compare(&mut self, preservation: Preservation) -> Result<DestinationReady> {
        self.prepare_metadata(preservation, true)
            .await?
            .ok_or(GroupError::Phase("missing comparison result"))
    }

    async fn prepare_metadata(
        &mut self,
        preservation: Preservation,
        compare: bool,
    ) -> Result<Option<DestinationReady>> {
        let Population::Stream(open) = &self.input else {
            return Err(GroupError::Phase("adopted group cannot receive metadata"));
        };
        if !self.healthy
            || self.count == 0
            || self.prepared
            || preservation.xattrs.is_some() != open.xattrs
            || preservation.acl.is_some() != open.acls
        {
            self.healthy = false;
            return Err(GroupError::Phase(
                "destination preparation phase or metadata",
            ));
        }
        self.seal_declarations().await?;
        self.healthy = false;
        if let Some(xattrs) = preservation.xattrs {
            let entries = xattrs
                .into_iter()
                .map(|(name, value)| WireXattr::new(crate::remote::xattr::name_bytes(&name), value))
                .collect::<std::result::Result<Vec<_>, _>>()?;
            self.send(
                FrameKind::FileXattrs,
                WireXattrResult::new(entries)?.encode()?,
            )
            .await?;
        }
        if let Some(acl) = preservation.acl {
            self.send(FrameKind::FileAcls, WireAcl::new(acl)?.encode()?)
                .await?;
        }
        self.send(
            FrameKind::GroupStep,
            if compare {
                WireGroupStep::Compare
            } else {
                WireGroupStep::Prepare
            }
            .encode()?,
        )
        .await?;
        self.prepared = true;
        self.receive_ready().await?;
        self.healthy = true;
        Ok(self.ready)
    }

    pub(crate) async fn publish(&mut self, ordinal: u64) -> Result<()> {
        if !self.healthy
            || self.ready.is_none()
            || ordinal != self.published
            || ordinal >= self.count
        {
            self.healthy = false;
            return Err(GroupError::Phase(
                "destination publication ordinal or phase",
            ));
        }
        self.healthy = false;
        self.send(
            FrameKind::GroupStep,
            WireGroupStep::Publish(ordinal).encode()?,
        )
        .await?;
        if self.reply().await? != WireGroupResult::Published(ordinal) {
            return Err(GroupError::Phase("destination publication acknowledgement"));
        }
        self.published += 1;
        self.healthy = true;
        Ok(())
    }

    /// This reply certifies the declared native bindings through the original
    /// creator FD. It is not a whole-group rollback or source-removal receipt.
    pub(crate) async fn finish(mut self) -> Result<EntryIdentity> {
        if !self.healthy || self.ready.is_none() || self.published != self.count {
            return Err(GroupError::Phase("destination completion incomplete"));
        }
        let seal = self
            .seal
            .ok_or(GroupError::Phase("destination declarations unsealed"))?;
        self.send(FrameKind::GroupStep, WireGroupStep::Finish(seal).encode()?)
            .await?;
        match self.reply().await? {
            WireGroupResult::DestinationComplete {
                seal: accepted,
                identity,
            } if accepted == seal => Ok(EntryIdentity::from_bytes(identity)),
            _ => Err(GroupError::Phase("destination completion acknowledgement")),
        }
    }

    /// Quiescent control phases acknowledge private cleanup, even after some
    /// publications. Published names are never rolled back. Population or a
    /// lost reply still requires the session owner to fail and drain transport.
    pub(crate) async fn abort(mut self) -> Result<()> {
        let unsealed_adoption = matches!(self.input, Population::Captured(_)) && !self.prepared;
        if !self.healthy
            || (self.seal.is_none() && !unsealed_adoption)
            || (self.prepared && self.ready.is_none())
        {
            return Err(GroupError::Phase(
                "destination abort requires session drain",
            ));
        }
        self.send(FrameKind::GroupStep, WireGroupStep::Abort.encode()?)
            .await?;
        if self.reply().await? != WireGroupResult::Aborted {
            return Err(GroupError::Phase("destination abort acknowledgement"));
        }
        Ok(())
    }

    async fn receive_ready(&mut self) -> Result<DestinationReady> {
        let WireGroupResult::DestinationReady {
            publish,
            size,
            digest,
            literal_bytes,
            reused_bytes,
        } = self.reply().await?
        else {
            return Err(GroupError::Phase("destination readiness"));
        };
        let verify = match &self.input {
            Population::Stream(_) => false,
            Population::Captured(_) => true,
        };
        if verify && digest.is_none() {
            return Err(GroupError::Phase(
                "destination readiness missing verification digest",
            ));
        }
        let ready = DestinationReady {
            publish,
            size,
            digest,
            literal_bytes,
            reused_bytes,
        };
        self.ready = Some(ready);
        Ok(ready)
    }

    async fn send(&self, kind: FrameKind, payload: bytes::Bytes) -> Result<()> {
        self.sender
            .send(Frame::new(
                kind,
                FrameFlags::empty(),
                self.inbox.stream_id(),
                payload,
            )?)
            .await?;
        Ok(())
    }

    async fn reply(&mut self) -> Result<WireGroupResult> {
        let routed = self
            .inbox
            .recv()
            .await?
            .ok_or(GroupError::Phase("destination reply missing"))?;
        let frame = routed.frame();
        if frame.kind() == FrameKind::Error
            && frame.flags() == FrameFlags::FINAL
            && frame.payload().len() <= super::MAX_GROUP_ERROR_BYTES
        {
            let detail = String::from_utf8_lossy(frame.payload());
            return Err(GroupError::PeerDestination(super::error_text(&detail)));
        }
        if frame.kind() != FrameKind::GroupResult || !frame.flags().is_empty() {
            return Err(GroupError::Phase("destination reply kind or flags"));
        }
        Ok(WireGroupResult::decode(frame.payload())?)
    }
}
