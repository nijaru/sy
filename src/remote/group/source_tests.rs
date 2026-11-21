use super::*;
use crate::protocol::{
    Frame, FrameFlags, Platform, RelativeWirePath, WireFileBasis, WireFileBegin,
};
use crate::remote::group::declarations::{add_to_seal, DeclarationError};
use crate::remote::router::{FrameRouter, RouterConfig, RouterRole, StreamInbox};
use bytes::Bytes;
use std::path::Path;

fn path(name: &str) -> RelativeWirePath {
    crate::remote::path::encode_relative_path(Path::new(name)).unwrap()
}
async fn send(sender: &RouterSender, inbox: &StreamInbox, kind: FrameKind, payload: Bytes) {
    sender
        .send(Frame::new(kind, FrameFlags::empty(), inbox.stream_id(), payload).unwrap())
        .await
        .unwrap();
}

#[tokio::test]
async fn candidate_probe_closes_before_ack_and_refuses_rebound_members_and_parent_aliases() {
    for outcome in [
        "complete",
        "changed-parent",
        "original-parent-alias",
        "bad-seal",
    ] {
        let root = tempfile::tempdir().unwrap();
        for name in ["owner", "dir", "alternate"] {
            std::fs::create_dir(root.path().join(name)).unwrap();
        }
        std::fs::write(root.path().join("owner/first"), b"original").unwrap();
        for name in ["dir/second", "alternate/first"] {
            std::fs::hard_link(root.path().join("owner/first"), root.path().join(name)).unwrap();
        }
        let rooted = RootedFs::open(root.path().to_path_buf()).await.unwrap();
        crate::rooted_fs::test_source::scan(&rooted).await;
        let identity = rooted
            .path_identity_blocking(
                &decode_relative_path(path("owner/first"), Platform::current().os).unwrap(),
            )
            .unwrap()
            .unwrap()
            .1;
        let members = ["owner/first", "dir/second"]
            .into_iter()
            .enumerate()
            .map(|(ordinal, name)| WireGroupMember {
                ordinal: ordinal as u64,
                path: path(name),
                observation: Some((WireEntryKind::File, *identity.as_bytes())),
            })
            .collect::<Vec<_>>();
        let mut digest = blake3::Hasher::new();
        for member in &members {
            add_to_seal(&mut digest, member).unwrap();
        }
        let mut seal = WireGroupSeal {
            count: 2,
            digest: *digest.finalize().as_bytes(),
        };
        if outcome == "bad-seal" {
            seal.digest[0] ^= 1;
        }
        let (client_io, server_io) = tokio::io::duplex(4096);
        let (cr, cw) = tokio::io::split(client_io);
        let (sr, sw) = tokio::io::split(server_io);
        let client =
            FrameRouter::start(cr, cw, RouterRole::Client, RouterConfig::default()).unwrap();
        let mut peer =
            FrameRouter::start(sr, sw, RouterRole::Server, RouterConfig::default()).unwrap();
        let sender = client.sender();
        let mut inbox = sender.open_stream().unwrap();
        let open = WireGroupOpen {
            role: WireGroupRole::SourceCandidates,
            xattrs: false,
            acls: false,
            source_flags: false,
            file: WireFileBegin::delta(
                path("owner/first"),
                8,
                WireFileBasis::new(8, *identity.as_bytes()),
            ),
        };
        send(
            &sender,
            &inbox,
            FrameKind::GroupOpen,
            open.encode().unwrap(),
        )
        .await;
        let incoming = peer.incoming().recv().await.unwrap().unwrap();
        let peer_sender = peer.sender();
        let server = tokio::spawn(async move {
            serve(
                rooted,
                incoming,
                &peer_sender,
                Platform::current().os,
                ResolvedOperand::Tree,
            )
            .await
        });
        for member in &members {
            send(
                &sender,
                &inbox,
                FrameKind::GroupMember,
                member.encode().unwrap(),
            )
            .await;
        }
        if outcome == "changed-parent" {
            std::fs::rename(root.path().join("dir"), root.path().join("held-dir")).unwrap();
            std::fs::create_dir(root.path().join("dir")).unwrap();
            std::fs::write(root.path().join("dir/second"), b"original").unwrap();
        } else if outcome == "original-parent-alias" {
            std::fs::rename(root.path().join("owner"), root.path().join("held-owner")).unwrap();
            std::fs::rename(root.path().join("alternate"), root.path().join("owner")).unwrap();
            assert_eq!(
                crate::endpoint::source_identity::metadata_identity(
                    &std::fs::metadata(root.path().join("owner/first")).unwrap(),
                    crate::engine::domain::EntryKind::File,
                ),
                Some(identity),
                "matching leaf observation does not qualify a rebound parent"
            );
        }
        send(
            &sender,
            &inbox,
            FrameKind::GroupMembersEnd,
            seal.encode().unwrap(),
        )
        .await;
        if outcome == "complete" {
            let routed = tokio::time::timeout(std::time::Duration::from_secs(5), inbox.recv())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            assert_eq!(routed.frame().kind(), FrameKind::GroupResult);
            assert_eq!(
                WireGroupResult::decode(routed.frame().payload()).unwrap(),
                WireGroupResult::Declarations(seal)
            );
        }
        let result = tokio::time::timeout(std::time::Duration::from_secs(5), server)
            .await
            .unwrap()
            .unwrap();
        match outcome {
            "complete" => result.unwrap(),
            "bad-seal" => assert!(matches!(
                result,
                Err(GroupError::Declarations(DeclarationError::Invalid(
                    "declaration seal mismatch"
                )))
            )),
            _ => assert!(matches!(result, Err(GroupError::Source(_))), "{result:?}"),
        }
        assert_eq!(
            std::fs::read(root.path().join("owner/first")).unwrap(),
            b"original"
        );
        // No Prepare/Validate/Finish request is needed to join the SOURCE owner.
    }
}
