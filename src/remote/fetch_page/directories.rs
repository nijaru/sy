//! Directory pages use the bounded path/identity list, with zero size and
//! no preservation extensions. The opcode distinguishes them from empty files.
use super::*;
use crate::endpoint::source_metadata::CapturedMetadata;

fn binding(request: &[u8]) -> blake3::Hash {
    let mut hash = blake3::Hasher::new();
    hash.update(b"sy/directory-page/v1\0");
    hash.update(request).finalize()
}

pub(super) fn capture(root: RootedFs, peer: PlatformOs, request: Bytes) -> Result<Bytes> {
    let entries = wire::decode(&request)?;
    let mut out = BytesMut::with_capacity(32 + entries.len() * 36);
    out.extend_from_slice(binding(&request).as_bytes());
    for (index, entry) in entries.into_iter().enumerate() {
        if entry.file_size() != 0 {
            return Err(ProtocolError::InvalidMessage("nonzero directory page size").into());
        }
        let identity = EntryIdentity::from_bytes(entry.identity());
        let path = decode_relative_path(entry.path, peer)?;
        let mut candidate = Entry::directory(path, Timestamp::UNIX_EPOCH);
        candidate.identity = Some(identity);
        let observed = CapturedMetadata::capture_blocking(
            root.clone(),
            candidate,
            crate::endpoint::source_capture::CaptureRequest::default().into(),
        )?
        .metadata;
        let modified = Timestamp::from_system_time(observed.modified).ok_or(
            ProtocolError::InvalidMessage("SOURCE directory timestamp out of range"),
        )?;
        #[cfg(unix)]
        let mode = Some(observed.mode & 0o7777);
        #[cfg(not(unix))]
        let mode = None;
        let metadata = WireFileMetadata::new(0, mode, modified, None)?.encode()?;
        out.put_u8(index as u8);
        out.put_u8(metadata.len() as u8);
        out.extend_from_slice(&metadata);
    }
    Ok(out.freeze())
}

#[cfg(unix)]
pub(crate) async fn observe(
    sender: &RouterSender,
    peer: PlatformOs,
    entries: &[(&crate::engine::domain::RelativePath, EntryIdentity)],
) -> Result<Vec<CapturedMetadata>> {
    let requests = entries
        .iter()
        .map(|(path, identity)| {
            Ok(WireFileFetchRequest::new(
                encode_relative_path(path.as_path())?,
                0,
                *identity.as_bytes(),
                WireFetchCompression::None,
            ))
        })
        .collect::<Result<Vec<_>>>()?;
    exchange(
        sender,
        peer,
        FrameKind::FetchDirectoryPage,
        wire::encode(&requests)?,
        |payload, request| verify(payload, binding(request), entries.len()),
    )
    .await
}

#[cfg(unix)]
fn verify(mut rest: &[u8], expected: blake3::Hash, count: usize) -> Result<Vec<CapturedMetadata>> {
    if wire::take(&mut rest, 32)? != expected.as_bytes() {
        return Err(ProtocolError::InvalidMessage("directory page binding mismatch").into());
    }
    let mut captures = Vec::with_capacity(count);
    for index in 0..count {
        let header = wire::take(&mut rest, 2)?;
        if header[0] as usize != index {
            return Err(ProtocolError::InvalidMessage("out-of-order directory capture").into());
        }
        let (mut metadata, _) = super::super::fetch::decode_metadata(
            wire::take(&mut rest, header[1] as usize)?,
            0,
            false,
        )?;
        metadata.is_dir = true;
        captures.push(CapturedMetadata {
            metadata,
            preservation: Default::default(),
            flags: None,
            directory_acl: None,
        });
    }
    if !rest.is_empty() {
        return Err(ProtocolError::InvalidMessage("trailing directory captures").into());
    }
    Ok(captures)
}

#[cfg(all(test, unix))]
#[tokio::test]
async fn directory_pages_bind_order_and_refuse_replaced_sources() {
    use crate::engine::domain::EntryKind;
    let fixture = tempfile::tempdir().unwrap();
    let root = RootedFs::open(fixture.path().to_owned()).await.unwrap();
    let mut requests = Vec::new();
    for name in ["alpha", "beta"] {
        let path = fixture.path().join(name);
        std::fs::create_dir(&path).unwrap();
        let identity = crate::endpoint::source_identity::metadata_identity(
            &std::fs::metadata(path).unwrap(),
            EntryKind::Directory,
        )
        .unwrap();
        requests.push(WireFileFetchRequest::new(
            encode_relative_path(name.as_ref()).unwrap(),
            0,
            *identity.as_bytes(),
            WireFetchCompression::None,
        ));
    }
    let peer = crate::protocol::Platform::current().os;
    let request = wire::encode(&requests).unwrap();
    let digest = binding(&request);
    let response = capture(root.clone(), peer, request.clone()).unwrap();
    assert_eq!(verify(&response, digest, 2).unwrap().len(), 2);
    assert!(verify(&response, blake3::hash(&request), 2).is_err());
    assert!(verify(&response[..response.len() - 1], digest, 2).is_err());
    assert!(verify(&response, digest, 1).is_err());
    let mut duplicate = response.to_vec();
    duplicate[34 + response[33] as usize] = 0;
    assert!(verify(&duplicate, digest, 2).is_err());
    let beta = fixture.path().join("beta");
    std::fs::rename(&beta, fixture.path().join("old")).unwrap();
    std::fs::create_dir(beta).unwrap();
    assert!(capture(root, peer, request).is_err());
}
