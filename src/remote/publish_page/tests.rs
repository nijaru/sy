use super::*;
use crate::protocol::Platform;
use crate::remote::runtime::ClientRemoteSession;

fn orders(names: &[&str]) -> Orders {
    let mut files = Vec::new();
    let mut out = BytesMut::new();
    for (id, name) in names.iter().enumerate() {
        let path = RelativePath::new(name).unwrap();
        let bytes = vec![
            id as u8;
            if id == 0 {
                wire::FILE_BYTES as usize
            } else {
                0
            }
        ];
        let size = bytes.len() as u64;
        let begin = WireFileBegin::whole(encode_relative_path(path.as_path()).unwrap(), size)
            .encode()
            .unwrap();
        let digest = *blake3::hash(&bytes).as_bytes();
        out.put_u8(id as u8);
        out.put_u16(begin.len() as u16);
        out.extend_from_slice(&begin);
        out.extend_from_slice(&digest);
        out.extend_from_slice(&bytes);
        files.push((
            path,
            TransferSummary {
                file_size: size,
                literal_bytes: size,
                reused_bytes: 0,
                digest,
            },
        ));
    }
    Orders {
        files,
        payload: seal(out),
    }
}

#[test]
fn publication_requires_complete_ordered_records_and_bound_receipts() {
    let page = orders(&["a", "b", "c"]);
    let peer = Platform::current().os;
    assert_eq!(decode(&page.payload, peer).unwrap().len(), 3);
    assert!(decode(&orders(&["a", "a"]).payload, peer).is_err());
    assert!(decode(&page.payload[..page.payload.len() - 1], peer).is_err());
    let mut body = BytesMut::from(checked(&page.payload).unwrap());
    body[0] = 1;
    assert!(decode(&seal(body.clone()), peer).is_err());
    body[0] = 0;
    *body.last_mut().unwrap() ^= 1;
    assert!(decode(&seal(body), peer).is_err());
    let request = blake3::hash(&page.payload);
    let success = receipt(request, 3, 3, None);
    assert_eq!(verify(&success, request, &page.files).unwrap().confirmed, 3);
    assert!(verify(&success, blake3::hash(b"other"), &page.files).is_err());
    assert!(verify(&success[1..], request, &page.files).is_err());
    for (offset, value) in [(34, 0), (35, 99), (33, NOT_STARTED), (33, REFUSED)] {
        let mut body = BytesMut::from(checked(&success).unwrap());
        body[offset] = value;
        assert!(verify(&seal(body), request, &page.files).is_err());
    }
    for (status, expected) in [
        (REFUSED, "refused"),
        (UNCERTAIN, "may have committed"),
        (FINALIZATION_FAILED, "committed but finalization failed"),
    ] {
        let result = verify(
            &receipt(request, 3, 1, Some((status, "test".into()))),
            request,
            &page.files,
        )
        .unwrap();
        assert_eq!(result.confirmed, 1);
        assert!(result.failure.unwrap().contains(expected));
    }
    let result = verify(
        &receipt(request, 3, 3, Some((COMMITTED, "cleanup".into()))),
        request,
        &page.files,
    )
    .unwrap();
    assert_eq!(result.confirmed, 3);
    assert!(result.failure.unwrap().contains("cleanup"));
}

#[tokio::test]
async fn publication_page_stops_at_a_late_arrival_and_drains_private_stages() {
    if !crate::resource::ProcessProfile::supports_wide_transfers() {
        return;
    }
    let root = tempfile::tempdir().unwrap();
    let (client, server) = tokio::io::duplex(4096);
    let (sr, sw) = tokio::io::split(server);
    let server = tokio::spawn(crate::remote::serve::serve_transport(
        sr,
        sw,
        Default::default(),
    ));
    let (cr, cw) = tokio::io::split(client);
    let mut client = ClientRemoteSession::connect(
        cr,
        cw,
        crate::remote::operand::SessionQuery::Destination {
            assume_exclusive_destination: false,
            path: root.path(),
            preview: false,
            source: crate::rooted_fs::operand::SourceShape::Directory { basename: None },
            intent: Default::default(),
        },
        Default::default(),
    )
    .await
    .unwrap();
    let namespace = client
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
    std::fs::write(root.path().join("b"), b"arrival").unwrap();
    let page = orders(&["a", "b", "c"]);
    let cancelled = PublicationAdmission::default();
    cancelled.close();
    assert!(publish(&client.sender(), &page, &cancelled).await.is_err());
    let result = publish(&client.sender(), &page, &PublicationAdmission::default())
        .await
        .unwrap();
    assert_eq!(result.confirmed, 1);
    let failure = result.failure.unwrap();
    assert!(
        failure.contains("b refused") && failure.contains("1 not started"),
        "{failure}"
    );
    assert!(server.await.unwrap().is_err());
    let _ = client.shutdown().await;
    assert_eq!(
        std::fs::read(root.path().join("a")).unwrap(),
        vec![0; wire::FILE_BYTES as usize]
    );
    assert_eq!(std::fs::read(root.path().join("b")).unwrap(), b"arrival");
    assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 2);
}
