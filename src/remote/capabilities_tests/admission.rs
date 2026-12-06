use super::*;
use crate::protocol::{FrameFlags, RelativeWirePath, WireAcl, WireMetadata, WireMetadataTarget};
use crate::remote::router::{FrameRouter, RouterConfig, RouterRole};
use crate::remote::runtime::{RemoteSessionError, ServerRemoteSession};

async fn without_acls(
    operation: Operation,
    root: &Path,
    hardlinks: bool,
) -> (FrameRouter, ServerRemoteSession) {
    let (mut client, server_io) = tokio::io::duplex(4096);
    let (reader, writer) = tokio::io::split(server_io);
    let server = tokio::spawn(ServerRemoteSession::accept(
        reader,
        writer,
        RouterConfig::default(),
    ));
    // This peer also predates both spelling extensions.
    let mut capabilities = process_capabilities()
        - (CapabilitySet::ACL
            | CapabilitySet::TREE_SPELLING
            | CapabilitySet::PRUNED_SOURCE_ENTRIES
            | CapabilitySet::NAMESPACE_PARENT_BATCH
            | CapabilitySet::NAMESPACE_NEW_PARENT_BATCH
            | CapabilitySet::NAMESPACE_SCAN_PROFILES
            | CapabilitySet::NAMESPACE_SEAL_WRITES
            | CapabilitySet::NAMESPACE_SCAN_PROFILE_BATCHES
            | CapabilitySet::NAMESPACE_UNIFORM_NEW_PARENTS);
    if !hardlinks {
        capabilities.remove(CapabilitySet::HARDLINK);
    }
    let hello = ClientHello::new(
        SUPPORTED_VERSIONS,
        capabilities,
        Platform::current(),
        "no-acl-peer",
    )
    .unwrap();
    send_control(&mut client, FrameKind::ClientHello, hello.encode().unwrap()).await;
    let open = SessionOpen {
        assume_exclusive_destination: false,
        operation,
        path: encode_target_root(root, Platform::current().os).unwrap(),
        operand: match operation {
            crate::protocol::Operation::Pull => {
                crate::protocol::OperandRequest::Source { contents: true }
            }
            _ => crate::protocol::OperandRequest::Destination {
                source: crate::protocol::SourceShape::Directory { basename: None },
            },
        },
        intent: Default::default(),
    };
    send_control(&mut client, FrameKind::SessionOpen, open.encode().unwrap()).await;
    let response = read_handshake_frame(&mut client, FrameKind::ServerHello)
        .await
        .unwrap();
    assert_eq!(
        ServerHello::decode(response.payload()).unwrap().version,
        SUPPORTED_VERSIONS.max
    );
    let ready = read_handshake_frame(&mut client, FrameKind::SessionReady)
        .await
        .unwrap();
    let ready = SessionReady::decode(ready.payload()).unwrap();
    ready.validate_for(&open).unwrap();
    assert!(!ready.capabilities.contains(CapabilitySet::ACL));
    let server = server.await.unwrap().unwrap();
    let (reader, writer) = tokio::io::split(client);
    let client =
        FrameRouter::start(reader, writer, RouterRole::Client, RouterConfig::default()).unwrap();
    (client, server)
}

#[tokio::test]
async fn server_refuses_unnegotiated_acl_operations_before_dispatch() {
    use crate::endpoint::existing::FingerprintOptions;
    use crate::protocol::{
        WireDirectoryMetadata, WireDirectoryPreservation, WireEntryKind, WireHashRequest,
        WireSourceMetadataRead,
    };
    let mut failures = Vec::new();
    for operation in [Operation::Push, Operation::Pull, Operation::PreviewPush] {
        let path = RelativeWirePath::from_components([b"file".as_slice()]).unwrap();
        let mut requests = vec![
            (
                FrameKind::AclRequest,
                WireSourceMetadataRead::new(path.clone(), WireEntryKind::File, [7; 32])
                    .unwrap()
                    .encode()
                    .unwrap(),
            ),
            (
                FrameKind::HashRequest,
                WireHashRequest::new(
                    path.clone(),
                    3,
                    [7; 32],
                    FingerprintOptions {
                        acls: true,
                        ..Default::default()
                    },
                )
                .encode()
                .unwrap(),
            ),
        ];
        if operation == Operation::Push {
            requests.extend([
                (
                    FrameKind::Metadata,
                    WireMetadata::new(
                        path.clone(),
                        WireMetadataTarget::Observed {
                            kind: WireEntryKind::File,
                            identity: [7; 32],
                        },
                        None,
                        None,
                        None,
                        Some(WireAcl::new(String::new()).unwrap()),
                        None,
                    )
                    .unwrap()
                    .encode()
                    .unwrap(),
                ),
                (
                    FrameKind::Metadata,
                    WireDirectoryMetadata {
                        path,
                        identity: [7; 32],
                        mode: None,
                        modified: None,
                        preservation: WireDirectoryPreservation {
                            acl: Some(WireAcl::new(String::new()).unwrap()),
                            ..Default::default()
                        },
                    }
                    .encode()
                    .unwrap(),
                ),
            ]);
        }
        for (kind, payload) in requests {
            let root = tempfile::tempdir().unwrap();
            std::fs::write(root.path().join("file"), b"OLD").unwrap();
            let (mut client, mut server) = without_acls(operation, root.path(), false).await;
            let sender = client.sender();
            let inbox = sender.open_stream().unwrap();
            let flags = if kind == FrameKind::Metadata {
                FrameFlags::FINAL | FrameFlags::ACK_REQUIRED
            } else {
                FrameFlags::FINAL
            };
            let payload_tag = payload.first().copied();
            sender
                .send(Frame::new(kind, flags, inbox.stream_id(), payload).unwrap())
                .await
                .unwrap();
            let result = server.next_request().await.map_err(|error| match error {
                RemoteSessionError::ReplyRequired { cause, .. } => *cause,
                error => error,
            });
            let refused = matches!(
                result,
                Err(RemoteSessionError::Transfer(
                    transfer::RemoteTransferError::PreservationUnavailable { feature: "ACLs" }
                ))
            );
            if !refused {
                let actual = match &result {
                    Ok(_) => "dispatched".to_owned(),
                    Err(error) => error.to_string(),
                };
                failures.push(format!("{operation:?} {kind:?} {payload_tag:?}: {actual}"));
            }
            drop(result);
            server.shutdown().await.unwrap();
            client.shutdown().await.unwrap();
            assert_eq!(std::fs::read(root.path().join("file")).unwrap(), b"OLD");
            assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 1);
        }
    }
    assert!(
        failures.is_empty(),
        "unnegotiated ACL requests: {failures:?}"
    );
}

#[tokio::test]
async fn legacy_pull_peer_does_not_receive_pruned_entries() {
    use crate::engine::scan::ScanRequest;
    use crate::remote::runtime::IncomingRequest;
    use futures::TryStreamExt;

    let root = tempfile::tempdir().unwrap();
    std::fs::create_dir(root.path().join("hidden")).unwrap();
    std::fs::write(root.path().join(".ignore"), b"/hidden/\n").unwrap();
    std::fs::write(root.path().join("public"), b"visible").unwrap();
    let (mut client, mut server) = without_acls(Operation::Pull, root.path(), false).await;
    let sender = client.sender();
    let (scan, served) = tokio::join!(
        crate::remote::scan::request_observed_scan(
            &sender,
            ScanRequest::default(),
            None,
            Platform::current().os,
            true,
            false,
            |_| {},
        ),
        async {
            let Some(IncomingRequest::Scan(incoming)) = server.next_request().await.unwrap() else {
                panic!("missing source scan");
            };
            server.scan_handler().serve(incoming).await
        }
    );
    served.unwrap();
    let entries = scan.unwrap().try_collect::<Vec<_>>().await.unwrap();
    assert_eq!(
        entries
            .iter()
            .map(|entry| entry.path.as_path())
            .collect::<Vec<_>>(),
        [Path::new(".ignore"), Path::new("public")]
    );
    server.shutdown().await.unwrap();
    client.shutdown().await.unwrap();
}

#[tokio::test]
async fn legacy_push_namespace_refuses_spelling_without_disabling_ordinary_qualification() {
    use crate::engine::namespace::{NamespaceParent, NamespaceQualification};
    use crate::protocol::{WireMutation, WireNamespaceRequest};
    use crate::remote::runtime::IncomingRequest;

    let root = tempfile::tempdir().unwrap();
    let (mut client, mut server) = without_acls(Operation::Push, root.path(), false).await;
    let sender = client.sender();
    let (qualification, begun) = tokio::join!(
        crate::remote::namespace::begin(
            sender.clone(),
            Platform::current().os,
            false,
            false,
            CapabilitySet::empty()
        ),
        async {
            let Some(IncomingRequest::NamespaceBegin(incoming)) =
                server.next_request().await.unwrap()
            else {
                panic!("missing namespace begin");
            };
            let (_, inbox) = crate::remote::namespace::decode_request(incoming).unwrap();
            server.begin_namespace(inbox).await
        }
    );
    begun.unwrap();
    let qualification = qualification.unwrap();
    assert!(!qualification.checks_tree_spelling());
    let (qualified, served) = tokio::join!(qualification.qualify(NamespaceParent::Root), async {
        let Some(IncomingRequest::Namespace(incoming)) = server.next_request().await.unwrap()
        else {
            panic!("missing namespace qualification");
        };
        server.namespace_handler().unwrap().serve(incoming).await
    });
    qualified.unwrap();
    served.unwrap();

    let old = RelativeWirePath::from_components([b"OLD".as_slice()]).unwrap();
    let desired = RelativeWirePath::from_components([b"old".as_slice()]).unwrap();
    for request in [
        WireNamespaceRequest::LookupSpelling(desired.clone()),
        WireNamespaceRequest::ProveSpelling {
            old: old.clone(),
            desired: desired.clone(),
            identity: [1; 32],
        },
    ] {
        let inbox = sender.open_stream().unwrap();
        sender
            .send(
                Frame::new(
                    FrameKind::NamespaceRequest,
                    FrameFlags::FINAL,
                    inbox.stream_id(),
                    request.encode().unwrap(),
                )
                .unwrap(),
            )
            .await
            .unwrap();
        let Some(IncomingRequest::Namespace(incoming)) = server.next_request().await.unwrap()
        else {
            panic!("missing spelling request");
        };
        let error = server
            .namespace_handler()
            .unwrap()
            .serve(incoming)
            .await
            .unwrap_err();
        assert!(
            error.to_string().contains("tree spelling was not enabled"),
            "{error}"
        );
    }

    let mut inbox = sender.open_stream().unwrap();
    sender
        .send(
            Frame::new(
                FrameKind::Mutation,
                FrameFlags::FINAL | FrameFlags::ACK_REQUIRED,
                inbox.stream_id(),
                WireMutation::respell_file(old, desired, [1; 32])
                    .encode()
                    .unwrap(),
            )
            .unwrap(),
        )
        .await
        .unwrap();
    let Some(IncomingRequest::Mutation(incoming)) = server.next_request().await.unwrap() else {
        panic!("missing spelling mutation");
    };
    let error = server
        .mutation_handler()
        .unwrap()
        .serve(incoming)
        .await
        .unwrap_err();
    let frame = inbox.recv().await.unwrap().unwrap();
    assert!(
        error.to_string().contains("tree spelling was not enabled"),
        "{error}"
    );
    assert_eq!(
        crate::remote::router::stream_error(frame.frame()),
        Some(error.to_string())
    );
    drop(frame);
    drop(inbox);
    server.shutdown().await.unwrap();
    client.shutdown().await.unwrap();
}

#[tokio::test]
async fn file_acl_refusal_joins_private_cleanup_before_readiness_or_group_adoption() {
    use crate::engine::namespace::{NamespaceParent, NamespaceQualification};
    use crate::protocol::{WireFileBegin, WireFileEnd};
    use crate::remote::runtime::IncomingRequest;
    for hardlinks in [false, true] {
        let root = tempfile::tempdir().unwrap();
        let sentinel = root.path().join("old");
        std::fs::write(&sentinel, b"OLD").unwrap();
        let (mut client, mut server) = without_acls(Operation::Push, root.path(), hardlinks).await;
        let sender = client.sender();
        // Use the real destination-namespace handshake before admitting a file.
        let (qualification, begun) = tokio::join!(
            crate::remote::namespace::begin(
                sender.clone(),
                Platform::current().os,
                false,
                false,
                CapabilitySet::empty()
            ),
            async {
                let Some(IncomingRequest::NamespaceBegin(incoming)) =
                    server.next_request().await.unwrap()
                else {
                    panic!("missing namespace begin")
                };
                let (_, inbox) = crate::remote::namespace::decode_request(incoming).unwrap();
                server.begin_namespace(inbox).await
            }
        );
        begun.unwrap();
        let qualification = qualification.unwrap();
        assert!(!qualification.checks_tree_spelling());
        let (qualified, served) =
            tokio::join!(qualification.qualify(NamespaceParent::Root), async {
                let Some(IncomingRequest::Namespace(incoming)) =
                    server.next_request().await.unwrap()
                else {
                    panic!("missing namespace qualification")
                };
                server.namespace_handler().unwrap().serve(incoming).await
            });
        qualified.unwrap();
        served.unwrap();
        let (sealed, served) = tokio::join!(qualification.seal(), async {
            let Some(IncomingRequest::Namespace(incoming)) = server.next_request().await.unwrap()
            else {
                panic!("missing namespace seal")
            };
            server.namespace_handler().unwrap().serve(incoming).await
        });
        sealed.unwrap();
        served.unwrap();
        let mut inbox = sender.open_stream().unwrap();
        let id = inbox.stream_id();
        for (kind, flags, payload) in [
            (
                FrameKind::FileBegin,
                FrameFlags::empty(),
                WireFileBegin::whole(
                    RelativeWirePath::from_components([b"new".as_slice()]).unwrap(),
                    0,
                )
                .encode()
                .unwrap(),
            ),
            (
                FrameKind::FileAcls,
                FrameFlags::empty(),
                WireAcl::new(String::new()).unwrap().encode().unwrap(),
            ),
            (
                FrameKind::FileEnd,
                FrameFlags::FINAL | FrameFlags::ACK_REQUIRED,
                WireFileEnd::new(0, *blake3::hash(b"").as_bytes())
                    .encode()
                    .unwrap(),
            ),
        ] {
            sender
                .send(Frame::new(kind, flags, id, payload).unwrap())
                .await
                .unwrap();
        }
        let Some(IncomingRequest::File(incoming)) = server.next_request().await.unwrap() else {
            panic!("missing file request")
        };
        let handler = server.file_handler().unwrap();
        let handling = tokio::spawn(async move {
            let result = handler.serve(incoming).await;
            server.shutdown().await.unwrap();
            result
        });
        let first = inbox.recv().await;
        let premature_readiness =
            matches!(&first, Ok(Some(frame)) if frame.frame().kind() == FrameKind::FileReady);
        if premature_readiness {
            // Counterfactual implementations still resolve their admitted owner.
            // Never strand a private stage merely to demonstrate the failure.
            drop(first);
            sender
                .send(
                    Frame::new(
                        FrameKind::FileAbort,
                        FrameFlags::empty(),
                        id,
                        bytes::Bytes::new(),
                    )
                    .unwrap(),
                )
                .await
                .unwrap();
        }
        let result = handling.await.unwrap();
        client.shutdown().await.unwrap();
        assert!(
            !premature_readiness,
            "unnegotiated ACL reached readiness (group-capable: {hardlinks})"
        );
        assert!(
            matches!(
                result,
                Err(transfer::RemoteTransferError::PreservationUnavailable { feature: "ACLs" })
            ),
            "{result:?}"
        );
        assert_eq!(std::fs::read(sentinel).unwrap(), b"OLD");
        assert!(!root.path().join("new").exists());
        assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 1);
    }
}
