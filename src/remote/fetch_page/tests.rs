use super::*;
use crate::engine::domain::EntryKind;
use std::path::Path;

fn entry(root: &Path, name: &str) -> WireFileFetchRequest {
    let metadata = std::fs::metadata(root.join(name)).unwrap();
    let identity =
        crate::endpoint::source_identity::metadata_identity(&metadata, EntryKind::File).unwrap();
    WireFileFetchRequest::new(
        encode_relative_path(Path::new(name)).unwrap(),
        metadata.len(),
        *identity.as_bytes(),
        WireFetchCompression::None,
    )
}

#[tokio::test]
async fn page_binds_every_record_and_rejects_a_changed_source() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path();
    std::fs::write(path.join("empty"), []).unwrap();
    std::fs::write(path.join("full"), vec![7; wire::FILE_BYTES as usize]).unwrap();
    let root = RootedFs::open(path.to_owned()).await.unwrap();
    let peer = crate::protocol::Platform::current().os;
    let entries = [entry(path, "empty"), entry(path, "full")];
    let request = wire::encode(&entries).unwrap();
    let hash = blake3::hash(&request);
    let response = capture(root.clone(), peer, request.clone()).unwrap();
    let verified = verify(&response, hash, &entries).unwrap();
    assert_eq!(verified.len(), 2);
    assert!(verified[0].bytes.is_empty());
    assert_eq!(
        verified[1].bytes.as_ref(),
        vec![7; wire::FILE_BYTES as usize]
    );
    let second = 32 + 2 + response[33] as usize + 32;
    for index in [0, 32, 33, second, response.len() - 1] {
        let mut bad = response.to_vec();
        bad[index] ^= 1;
        assert!(verify(&bad.into(), hash, &entries).is_err());
    }
    for n in [0, 31, second, response.len() - 1] {
        assert!(verify(&response.slice(..n), hash, &entries).is_err());
    }
    assert!(verify(&response, hash, &entries[..1]).is_err());
    std::fs::rename(path.join("full"), path.join("old")).unwrap();
    std::fs::write(path.join("full"), vec![8; wire::FILE_BYTES as usize]).unwrap();
    assert!(capture(root, peer, request).is_err());
}
