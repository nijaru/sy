//! One bounded declaration stream, consumed before actual SOURCE capture.
use super::declarations::add_to_seal;
use super::{GroupError, Result};
use crate::protocol::{
    Frame, FrameFlags, FrameKind, WireGroupMember, WireGroupOpen, WireGroupResult, WireGroupRole,
    WireGroupSeal,
};
use crate::remote::router::{RouterSender, StreamInbox};

pub(crate) struct CandidateDeclarations {
    sender: RouterSender,
    inbox: StreamInbox,
    count: u64,
    digest: blake3::Hasher,
    healthy: bool,
}

impl CandidateDeclarations {
    pub(crate) async fn open(sender: RouterSender, open: WireGroupOpen) -> Result<Self> {
        if open.role != WireGroupRole::SourceCandidates {
            return Err(GroupError::Phase("source candidate role"));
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
            count: 0,
            digest: blake3::Hasher::new(),
            healthy: true,
        })
    }

    pub(crate) async fn declare(&mut self, member: WireGroupMember) -> Result<()> {
        if !self.healthy || member.ordinal != self.count {
            self.healthy = false;
            return Err(GroupError::Phase("source declaration ordinal or phase"));
        }
        self.healthy = false;
        let payload = add_to_seal(&mut self.digest, &member)?;
        self.send(FrameKind::GroupMember, payload).await?;
        self.count = self
            .count
            .checked_add(1)
            .ok_or(GroupError::Phase("source declaration count overflow"))?;
        self.healthy = true;
        Ok(())
    }

    /// The reply closes the readless probe; no SOURCE authority survives it.
    pub(crate) async fn probe(mut self) -> Result<()> {
        if !self.healthy || self.count == 0 {
            return Err(GroupError::Phase("source candidate probe phase"));
        }
        let seal = WireGroupSeal {
            count: self.count,
            digest: *self.digest.finalize().as_bytes(),
        };
        self.send(FrameKind::GroupMembersEnd, seal.encode()?)
            .await?;
        if self.reply().await? != WireGroupResult::Declarations(seal) {
            return Err(GroupError::Phase("source candidate acknowledgement"));
        }
        Ok(())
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
            .ok_or(GroupError::Phase("source reply missing"))?;
        let frame = routed.frame();
        if let Some(error) = crate::remote::router::stream_error(frame) {
            return Err(GroupError::PeerSource(error));
        }
        if frame.kind() != FrameKind::GroupResult || !frame.flags().is_empty() {
            return Err(GroupError::Phase("source reply frame"));
        }
        Ok(WireGroupResult::decode(frame.payload())?)
    }
}
