use super::*;
use futures::TryStreamExt;

#[test]
fn original_object_coordinates_leave_the_following_resolution_record_untouched() {
    use super::object_versions::ObjectIds;

    for named in [None, Some([0x31; 32])] {
        for effective in [None, Some([0x72; 32])] {
            let original = ObjectIds { named, effective };
            let mut expected = Vec::new();
            expected.extend_from_slice(&named.unwrap_or([0; 32]));
            expected.extend_from_slice(&effective.unwrap_or([0; 32]));
            let mut encoded = Vec::new();
            original.encode(&mut encoded);
            assert_eq!(encoded, expected);

            for end in 0..expected.len() {
                assert!(ObjectIds::decode(&mut &expected[..end]).is_err());
            }
            let following = [0xa5, 0x5a, 0xff, 0x01];
            expected.extend_from_slice(&following);
            let mut cursor = expected.as_slice();
            let decoded = ObjectIds::decode(&mut cursor).unwrap();
            assert_eq!(decoded.named, named);
            assert_eq!(decoded.effective, effective);
            assert_eq!(cursor, following);
        }
    }
}

#[tokio::test]
async fn hardlink_versions_outlive_readers_without_losing_member_bindings() {
    use std::os::unix::fs::PermissionsExt;
    let root = tempfile::tempdir().unwrap();
    std::fs::write(root.path().join("first"), b"original").unwrap();
    std::fs::hard_link(root.path().join("first"), root.path().join("second")).unwrap();
    std::fs::set_permissions(
        root.path().join("first"),
        std::fs::Permissions::from_mode(0o0),
    )
    .unwrap();
    let rooted = RootedFs::open(root.path().to_path_buf()).await.unwrap();
    let entries: Vec<_> = rooted
        .source_entry_stream(Default::default())
        .try_collect()
        .await
        .unwrap();
    assert_eq!(entries.len(), 2, "capture never needs a SOURCE payload FD");
    let first = rooted
        .source_reference_blocking(&RelativePath::new("first").unwrap())
        .unwrap();
    let second = rooted
        .source_reference_blocking(&RelativePath::new("second").unwrap())
        .unwrap();
    assert_ne!(
        first, second,
        "each member retains its original entry binding"
    );
    let mut owner = rooted.source_observations.lock().unwrap();
    let catalogue = owner.active().unwrap();
    catalogue.begin().unwrap();
    let (_, a, _) = catalogue.original_at(first.ordinal()).unwrap();
    let (_, b, _) = catalogue.original_at(second.ordinal()).unwrap();
    if a.objects.effective.is_some() {
        assert_eq!(a.objects.effective, b.objects.effective);
    }
    assert_eq!(
        catalogue
            .original_data_version(&a, first.ordinal())
            .unwrap(),
        a.effective.version
    );
    assert_eq!(
        catalogue
            .original_data_version(&b, second.ordinal())
            .unwrap(),
        a.effective.version
    );
    catalogue.healthy = true;
}

#[tokio::test]
async fn corrupt_object_version_cannot_be_replaced_by_a_fresh_stat_or_restored_scratch() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("file");
    std::fs::write(&path, b"original").unwrap();
    let rooted = RootedFs::open(root.path().to_path_buf()).await.unwrap();
    let _: Vec<_> = rooted
        .source_entry_stream(Default::default())
        .try_collect()
        .await
        .unwrap();
    let file = File::open(&path).unwrap();
    let relative = RelativePath::new("file").unwrap();
    let reference = rooted.source_reference_blocking(&relative).unwrap();
    rooted
        .validate_source_reader_reference_blocking(reference, &file)
        .unwrap();
    let (disk, offset, original_byte) = {
        let mut owner = rooted.source_observations.lock().unwrap();
        let catalogue = owner.active().unwrap();
        catalogue.begin().unwrap();
        let (_, original, _) = catalogue.original_at(reference.ordinal()).unwrap();
        let record = IndexRecord::ObjectVersion(original.effective.version).encode();
        let mut bytes = Vec::new();
        let mut disk = catalogue.index.file.try_clone().unwrap();
        disk.seek(SeekFrom::Start(0)).unwrap();
        disk.read_to_end(&mut bytes).unwrap();
        let mut locations = bytes
            .windows(record.len())
            .enumerate()
            .filter(|(_, candidate)| *candidate == record);
        let offset = locations
            .next()
            .expect("SOURCE-owned file version record")
            .0
            + 1;
        assert!(locations.next().is_none());
        catalogue.healthy = true;
        (disk, offset as u64, bytes[offset])
    };
    disk.write_all_at(&[original_byte ^ 1], offset).unwrap();
    assert!(rooted
        .validate_source_reader_reference_blocking(reference, &file)
        .is_err());
    disk.write_all_at(&[original_byte], offset).unwrap();
    assert!(matches!(
        rooted.validate_source_reader_reference_blocking(reference, &file),
        Err(RootedFsError::SourceCatalogueTerminal)
    ));
    assert_eq!(std::fs::read(path).unwrap(), b"original");
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn qualified_successor_replacement_uses_the_new_object_owner() {
    use crate::endpoint::source_root::SourceRoot;
    use crate::rooted_fs::operand::{BoundSource, SourceShape};
    let root = tempfile::tempdir().unwrap();
    std::fs::create_dir(root.path().join("data")).unwrap();
    let file = root.path().join("data/file");
    let link = root.path().join("selected");
    std::fs::write(&file, b"old").unwrap();
    std::os::unix::fs::symlink("data/file", &link).unwrap();
    let bound = BoundSource::open_local_following(link, false)
        .await
        .unwrap();
    let SourceShape::Leaf { name } = bound.shape else {
        panic!("selected file")
    };
    let source = SourceRoot::from_rooted(bound.rooted).unwrap();
    let request = crate::engine::scan::ScanRequest {
        follow_symlinks: true,
        ..Default::default()
    };
    let _: Vec<_> = source
        .selected_entries(name.clone(), request, false)
        .try_collect()
        .await
        .unwrap();
    fn object_id(rooted: &RootedFs, path: &RelativePath) -> [u8; 32] {
        let mut owner = rooted.source_observations.lock().unwrap();
        let catalogue = owner.active().unwrap();
        catalogue.begin().unwrap();
        let original = catalogue.require(path.as_path()).unwrap();
        let id = original
            .objects
            .effective
            .expect("genuine qualified APFS object");
        catalogue.healthy = true;
        id
    }
    let before = object_id(&source.rooted(), &name);
    std::fs::write(root.path().join("data/replacement"), b"new").unwrap();
    std::fs::rename(root.path().join("data/replacement"), &file).unwrap();
    let next = source.begin_run().await.unwrap();
    let after = object_id(&next.rooted(), &name);
    assert_ne!(
        before, after,
        "a new referent cannot inherit the prior physical object's ID"
    );
    let independent = SourceRoot::open(root.path().join("data")).await.unwrap();
    let _: Vec<_> = independent
        .entries(Default::default())
        .try_collect()
        .await
        .unwrap();
    assert_eq!(
        after,
        object_id(&independent.rooted(), &RelativePath::new("file").unwrap())
    );
}

#[test]
fn original_hardlink_observations_cannot_choose_different_initial_versions() {
    let root = tempfile::tempdir().unwrap();
    let first = root.path().join("first");
    let second = root.path().join("second");
    std::fs::write(&first, b"original").unwrap();
    std::fs::hard_link(&first, &second).unwrap();
    let rooted = RootedFs::open_blocking_for_worker(root.path().to_path_buf()).unwrap();
    let _attempt = rooted.start_source_scan_blocking().unwrap();
    rooted
        .record_source_name_blocking(rooted.root_fd.as_raw_fd(), Path::new("first"), false)
        .unwrap();
    let before = std::fs::metadata(&first).unwrap();
    let mtime = filetime::FileTime::from_last_modification_time(&before);
    std::fs::write(&second, b"modified").unwrap();
    filetime::set_file_mtime(&second, mtime).unwrap();
    assert!(matches!(
        rooted.record_source_name_blocking(
            rooted.root_fd.as_raw_fd(),
            Path::new("second"),
            false
        ),
        Err(RootedFsError::SourceBindingChanged(path)) if path == Path::new("second")
    ));
    assert!(matches!(
        rooted.source_reference_blocking(&RelativePath::new("first").unwrap()),
        Err(RootedFsError::SourceRaceCutoff)
    ));
}
