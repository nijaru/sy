use super::*;

type Index = ScratchIndex<80>;

#[test]
fn resident_index_spill_retains_updates_and_original_addresses() {
    let mut index = Index::new().unwrap();
    index.insert_bytes([1; 32], [1; 80]).unwrap();
    index.buffer_small_index().unwrap();
    index.resident_limit = 1024;
    index.set_bytes([1; 32], [2; 80]).unwrap();
    index.insert_bytes([3; 32], [3; 80]).unwrap();
    assert!(index.resident.is_some());
    for n in 4..16 {
        index.insert_bytes([n; 32], [n; 80]).unwrap();
    }
    assert!(index.resident.is_none());
    assert_eq!(index.file.metadata().unwrap().len(), index.end);
    assert_eq!(index.get_bytes([1; 32]).unwrap(), Some([2; 80]));
    for n in 3..16 {
        assert_eq!(index.get_bytes([n; 32]).unwrap(), Some([n; 80]));
    }
}
const RECORD_BYTES: usize = Index::RECORD_BYTES;
fn state(n: u64) -> [u8; 80] {
    let mut value = [0; 80];
    value[..8].copy_from_slice(&n.to_le_bytes());
    value
}
fn assert_terminal(index: &mut Index) {
    for key in [[0; 32], [1; 32], [255; 32]] {
        let error = index.get_bytes(key).unwrap_err();
        assert!(matches!(
            error.get_ref().and_then(|e| e.downcast_ref::<StateError>()),
            Some(StateError::Terminal)
        ));
        assert!(index.set_bytes(key, state(9)).is_err());
        assert!(index.insert_bytes(key, state(9)).is_err());
    }
}

#[test]
fn insert_only_rejects_duplicates_without_changing_bytes_and_remains_terminal() {
    for branch in [false, true] {
        for value in [state(1), state(9)] {
            let mut index = Index::new().unwrap();
            index.insert_bytes([0; 32], state(1)).unwrap();
            if branch {
                index.insert_bytes([255; 32], state(2)).unwrap();
            }
            let before = image(&mut index);
            let root = index.root;
            let end = index.end;
            let error = index.insert_bytes([0; 32], value).unwrap_err();
            assert!(matches!(
                error.get_ref().and_then(|e| e.downcast_ref::<StateError>()),
                Some(StateError::Duplicate)
            ));
            assert_eq!(image(&mut index), before);
            assert_eq!(index.root, root);
            assert_eq!(index.end, end);
            assert_terminal(&mut index);
        }
    }
}

#[test]
fn fixed_frames_have_independently_encoded_positional_checksums() {
    let mut index = Index::new().unwrap();
    index.set_bytes([0; 32], state(1)).unwrap();
    index.set_bytes([255; 32], state(2)).unwrap();

    // XXH3-128 little-endian vectors from upstream libxxhash 0.8.4, over
    // domain + offset(u64 LE) + payload length(u64 LE) + complete payload.
    let mut expected = vec![1];
    expected.extend_from_slice(&[0; 32]);
    expected.extend_from_slice(&state(1));
    expected.extend_from_slice(&[
        0xde, 0x8a, 0xc3, 0x3c, 0x74, 0x94, 0x0a, 0x47, 0x65, 0xc6, 0xb5, 0x37, 0xa2, 0x37, 0x93,
        0xea,
    ]);
    expected.push(1);
    expected.extend_from_slice(&[255; 32]);
    expected.extend_from_slice(&state(2));
    expected.extend_from_slice(&[
        0x42, 0xcd, 0xc3, 0x87, 0x31, 0xbd, 0xdb, 0x86, 0x39, 0xca, 0xe7, 0x38, 0xc0, 0x35, 0x75,
        0xfd,
    ]);
    // A depth-zero branch at offset 258, with children at 0 and 129.
    expected.extend_from_slice(&[0; 34]);
    expected.extend_from_slice(&0_u64.to_le_bytes());
    for _ in 1..63 {
        expected.extend_from_slice(&u64::MAX.to_le_bytes());
    }
    expected.extend_from_slice(&129_u64.to_le_bytes());
    expected.extend_from_slice(&[
        0xe2, 0xc5, 0xa3, 0x53, 0x05, 0xa5, 0xbf, 0x58, 0xd2, 0x02, 0x6f, 0x3a, 0x3e, 0xa7, 0x94,
        0x5a,
    ]);
    assert_eq!(image(&mut index), expected);
}

// Construct digits bit by bit, independently of the reader's two-byte window.
fn digit_key(depth: usize, position: usize) -> [u8; 32] {
    let mut key = [0; 32];
    for offset in 0..DIGIT_BITS {
        if position & (1 << (DIGIT_BITS - 1 - offset)) != 0 {
            let bit = depth * DIGIT_BITS + offset;
            assert!(bit < 256, "nonzero padding bit");
            key[bit / 8] |= 1 << (7 - bit % 8);
        }
    }
    key
}

#[test]
fn every_key_bit_routes_through_cross_byte_digits_and_compressed_prefixes() {
    let keys: [[u8; 32]; 256] = std::array::from_fn(|bit| {
        let mut key = [0; 32];
        key[bit / 8] = 1 << (7 - bit % 8);
        key
    });
    for (bit, key) in keys.iter().enumerate() {
        for depth in 0..LEVELS {
            let expected_digit = if bit / 6 == depth {
                1 << (5 - bit % 6)
            } else {
                0
            };
            assert_eq!(
                digit(key, depth),
                expected_digit,
                "bit {bit}, depth {depth}"
            );
        }
        for depth in 0..=LEVELS {
            let expected_prefix = if bit < depth * 6 { *key } else { [0; 32] };
            assert_eq!(
                prefix(*key, depth),
                expected_prefix,
                "bit {bit}, depth {depth}"
            );
        }
    }
    let mut index = Index::new().unwrap();
    for (bit, key) in keys.iter().enumerate() {
        index.insert_bytes(*key, state(bit as u64)).unwrap();
    }
    for (bit, key) in keys.iter().enumerate().rev() {
        assert_eq!(index.get_bytes(*key).unwrap(), Some(state(bit as u64)));
        index.set_bytes(*key, state(bit as u64 + 256)).unwrap();
    }
    for (bit, key) in keys.iter().enumerate() {
        assert_eq!(
            index.get_bytes(*key).unwrap(),
            Some(state(bit as u64 + 256))
        );
        let mut absent = *key;
        absent[(bit + 1) % 256 / 8] |= 1 << (7 - (bit + 1) % 8);
        assert_eq!(index.get_bytes(absent).unwrap(), None);
    }
}

#[test]
fn full_depth_lookup_update_and_absence_are_bounded_without_history_growth() {
    let mut index = Index::new().unwrap();
    index.set_bytes([0; 32], state(0)).unwrap();
    for depth in (0..LEVELS).rev() {
        index
            .set_bytes(digit_key(depth, 32), state(depth as u64 + 1))
            .unwrap();
    }
    let mut steps = 0;
    index.walk([0; 32], |_, _| steps += 1).unwrap();
    assert_eq!(steps, LEVELS);
    let extent = index.end;
    assert_eq!(
        extent,
        ((LEVELS + 1) * RECORD_BYTES + LEVELS * BRANCH_BYTES) as u64
    );
    for update in 0..100 {
        index.set_bytes([0; 32], state(update)).unwrap();
        assert_eq!(index.get_bytes([0; 32]).unwrap(), Some(state(update)));
        assert_eq!(index.end, extent);
        assert_eq!(index.file.metadata().unwrap().len(), extent);
    }
    for depth in 0..LEVELS {
        assert_eq!(
            index.get_bytes(digit_key(depth, 32)).unwrap(),
            Some(state(depth as u64 + 1))
        );
        assert_eq!(index.get_bytes(digit_key(depth, 16)).unwrap(), None);
    }
    assert_eq!(index.get_bytes([255; 32]).unwrap(), None);
}

#[test]
fn exact_map_keeps_all_siblings_during_mixed_insert_and_update() {
    let keys: [[u8; 32]; 256] =
        std::array::from_fn(|n| *blake3::hash(&(n as u64).to_le_bytes()).as_bytes());
    let mut index = Index::new().unwrap();
    for (n, key) in keys.iter().enumerate() {
        index.insert_bytes(*key, state(n as u64)).unwrap();
    }
    let end = index.end;
    for (n, key) in keys.iter().enumerate().rev() {
        assert_eq!(index.get_bytes(*key).unwrap(), Some(state(n as u64)));
        index.set_bytes(*key, state(n as u64 + 256)).unwrap();
    }
    for (n, key) in keys.iter().enumerate() {
        assert_eq!(index.get_bytes(*key).unwrap(), Some(state(n as u64 + 256)));
        let absent = *blake3::hash(&(n as u64 + 256).to_le_bytes()).as_bytes();
        assert_eq!(index.get_bytes(absent).unwrap(), None);
    }
    assert_eq!(index.end, end);
    assert!(end <= (keys.len() * RECORD_BYTES + (keys.len() - 1) * BRANCH_BYTES) as u64);
}

#[test]
fn inconsistent_child_edges_cannot_become_absence_or_update_paths() {
    for fault in 0..3 {
        for operation in 0..3 {
            let mut index = Index::new().unwrap();
            index.set_bytes([0; 32], state(1)).unwrap();
            index.set_bytes(digit_key(1, FANOUT - 1), state(2)).unwrap();
            let root = index.root.unwrap();
            let mut frame = [0; BRANCH_BYTES];
            let ReadNode::Branch(branch) = index.read(root, &mut frame).unwrap() else {
                panic!("two distinct keys require a branch");
            };
            let mut branch = branch.into_owned();
            assert_eq!(branch.depth, 1);
            let malformed = if fault == 2 {
                // A locally valid child branch must still advance its parent's
                // depth, even if it has matching routing bits and valid leaves.
                Node::Branch(branch)
            } else {
                let key = digit_key(if fault == 0 { 0 } else { 1 }, 1);
                // Independently violate the shared prefix or selected digit.
                Node::Leaf {
                    key,
                    state: state(3),
                }
            };
            // Construct checksummed malformed records to isolate path validation
            // from the checksum check.
            let mut end = index.end;
            branch.set_child(0, Some(index.write(end, malformed, &mut end).unwrap()));
            index.root = Some(index.write(root, Node::Branch(branch), &mut end).unwrap());
            index.end = end;
            let error = match operation {
                0 => index.get_bytes([0; 32]).unwrap_err(),
                1 => index.set_bytes([0; 32], state(4)).unwrap_err(),
                _ => index.insert_bytes([0; 32], state(4)).unwrap_err(),
            };
            assert!(matches!(
                error
                    .get_ref()
                    .and_then(|error| error.downcast_ref::<StateError>()),
                Some(StateError::Path)
            ));
            assert_terminal(&mut index);
        }
    }
}

#[test]
fn invalid_siblings_and_cardinality_block_lookup_absence_and_updates() {
    for fault in 0..5 {
        for operation in 0..9 {
            let mut index = Index::new().unwrap();
            index.set_bytes([0; 32], state(1)).unwrap();
            index.set_bytes(digit_key(1, FANOUT - 1), state(2)).unwrap();
            let root = index.root.unwrap();
            let mut frame = [0; BRANCH_BYTES];
            let ReadNode::Branch(branch) = index.read(root, &mut frame).unwrap() else {
                panic!("two distinct keys require a branch");
            };
            let mut branch = branch.into_owned();
            assert_eq!(branch.depth, 1);
            // All operations below select child 0 or 1, or mismatch the prefix.
            // Construct valid checksums to isolate structural validation.
            match fault {
                0..=2 => {
                    branch.set_child(
                        FANOUT - 1,
                        Some(match fault {
                            0 => u64::MAX - 1,
                            1 => index.end - RECORD_BYTES as u64 + 1,
                            _ => root,
                        }),
                    );
                }
                3 => branch.set_child(FANOUT - 1, None),
                _ => branch.slots.fill(EMPTY_OFFSET.to_le_bytes()),
            }
            let mut end = index.end;
            index.root = Some(index.write(root, Node::Branch(branch), &mut end).unwrap());
            let root = index.root;
            let error = match operation {
                0 => index.get_bytes([0; 32]).unwrap_err(),
                1 => index.get_bytes(digit_key(1, 1)).unwrap_err(),
                2 => index.get_bytes(digit_key(0, 1)).unwrap_err(),
                3 => index.set_bytes([0; 32], state(3)).unwrap_err(),
                4 => index.set_bytes(digit_key(1, 1), state(3)).unwrap_err(),
                5 => index.set_bytes(digit_key(0, 1), state(3)).unwrap_err(),
                6 => index.insert_bytes([0; 32], state(3)).unwrap_err(),
                7 => index.insert_bytes(digit_key(1, 1), state(3)).unwrap_err(),
                _ => index.insert_bytes(digit_key(0, 1), state(3)).unwrap_err(),
            };
            let error = error
                .get_ref()
                .unwrap()
                .downcast_ref::<StateError>()
                .unwrap();
            if fault >= 2 {
                assert!(matches!(error, StateError::Child));
            } else {
                assert!(matches!(error, StateError::Offset));
            }
            assert_eq!(index.root, root);
            assert_eq!(index.end, end);
            assert_terminal(&mut index);
        }
    }
}

#[test]
fn final_digit_padding_cannot_authorize_lookup_absence_or_updates() {
    let mut index = Index::new().unwrap();
    for position in (0..64).step_by(4) {
        index
            .set_bytes(digit_key(42, position), state(position as u64))
            .unwrap();
    }
    for position in (0..64).step_by(4) {
        let key = digit_key(42, position);
        assert_eq!(index.get_bytes(key).unwrap(), Some(state(position as u64)));
        index.set_bytes(key, state(position as u64 + 64)).unwrap();
    }
    for position in (0..64).step_by(4) {
        assert_eq!(
            index.get_bytes(digit_key(42, position)).unwrap(),
            Some(state(position as u64 + 64))
        );
    }

    for at_root in [true, false] {
        for position in (0..64).filter(|position| position % 4 != 0) {
            for operation in 0..9 {
                let mut index = Index::new().unwrap();
                index.set_bytes([0; 32], state(1)).unwrap();
                index.set_bytes(digit_key(42, 60), state(2)).unwrap();
                let target = index.root.unwrap();
                if !at_root {
                    index.set_bytes(digit_key(0, 1), state(3)).unwrap();
                }
                let root = index.root.unwrap();
                let mut frame = [0; BRANCH_BYTES];
                let parent = if at_root {
                    None
                } else {
                    let ReadNode::Branch(branch) = index.read(root, &mut frame).unwrap() else {
                        panic!("outer routing branch");
                    };
                    Some(branch.into_owned())
                };
                let ReadNode::Branch(branch) = index.read(target, &mut frame).unwrap() else {
                    panic!("final-digit branch");
                };
                let mut branch = branch.into_owned();
                assert_eq!(branch.depth, 42);
                // A valid locator in an impossible, unselected final slot.
                // A valid checksum must not waive canonical routing.
                branch.slots[position] = branch.slots[60];
                let mut end = index.end;
                let malformed = index.write(target, Node::Branch(branch), &mut end).unwrap();
                index.root = Some(if let Some(mut parent) = parent {
                    parent.set_child(0, Some(malformed));
                    index.write(root, Node::Branch(parent), &mut end).unwrap()
                } else {
                    malformed
                });
                let root = index.root;
                let missing = digit_key(42, 4);
                let mismatch = digit_key(1, 1);
                let error = match operation {
                    0 => index.get_bytes([0; 32]).unwrap_err(),
                    1 => index.get_bytes(missing).unwrap_err(),
                    2 => index.get_bytes(mismatch).unwrap_err(),
                    3 => index.set_bytes([0; 32], state(4)).unwrap_err(),
                    4 => index.set_bytes(missing, state(4)).unwrap_err(),
                    5 => index.set_bytes(mismatch, state(4)).unwrap_err(),
                    6 => index.insert_bytes([0; 32], state(4)).unwrap_err(),
                    7 => index.insert_bytes(missing, state(4)).unwrap_err(),
                    _ => index.insert_bytes(mismatch, state(4)).unwrap_err(),
                };
                assert!(matches!(
                    error.get_ref().and_then(|e| e.downcast_ref::<StateError>()),
                    Some(StateError::Child)
                ));
                assert_eq!(index.root, root);
                assert_eq!(index.end, end);
                assert_terminal(&mut index);
            }
        }
    }
}

#[test]
fn failed_state_write_retains_old_root_and_poisons_all_operations() {
    let mut index = Index::new().unwrap();
    index.set_bytes([0; 32], state(1)).unwrap();
    index.set_bytes([255; 32], state(2)).unwrap();
    let root = index.root;
    let end = index.end;
    let mut scratch = tempfile::NamedTempFile::new().unwrap();
    index.file.seek(SeekFrom::Start(0)).unwrap();
    std::io::copy(&mut index.file, scratch.as_file_mut()).unwrap();
    index.file = File::open(scratch.path()).unwrap();
    assert_eq!(index.get_bytes([0; 32]).unwrap(), Some(state(1)));
    assert!(index.set_bytes([0; 32], state(3)).is_err());
    assert_eq!(index.root, root);
    assert_eq!(index.end, end);
    assert_terminal(&mut index);
}

#[test]
fn packed_leaf_reads_check_only_the_selected_record() {
    let mut index = Index::new().unwrap();
    index.set_bytes([0; 32], state(1)).unwrap();
    index.set_bytes([255; 32], state(2)).unwrap();
    index
        .file
        .seek(SeekFrom::Start(RECORD_BYTES as u64 + 33))
        .unwrap();
    index.file.write_all(&state(3)).unwrap();
    assert_eq!(index.get_bytes([0; 32]).unwrap(), Some(state(1)));
    let error = index.get_bytes([255; 32]).unwrap_err();
    assert!(matches!(
        error.get_ref().and_then(|e| e.downcast_ref::<StateError>()),
        Some(StateError::Checksum)
    ));
    assert_terminal(&mut index);
}

#[test]
fn damaged_records_and_extents_fail_before_lookup_or_update() {
    for fault in 0..9 {
        for operation in 0..3 {
            let mut index = Index::new().unwrap();
            index.set_bytes([0; 32], state(1)).unwrap();
            index.set_bytes([255; 32], state(2)).unwrap();
            let root = index.root.unwrap();
            let end = index.end;
            match fault {
                0 => {
                    index.file.seek(SeekFrom::Start(33)).unwrap();
                    index.file.write_all(&state(7)).unwrap();
                }
                1 => {
                    index.file.seek(SeekFrom::Start(1)).unwrap();
                    index.file.write_all(&[1]).unwrap();
                }
                2 => {
                    index
                        .file
                        .seek(SeekFrom::Start(root + BRANCH_HEADER_BYTES as u64))
                        .unwrap();
                    index
                        .file
                        .write_all(&(RECORD_BYTES as u64).to_le_bytes())
                        .unwrap();
                }
                3 => {
                    index.file.seek(SeekFrom::Start(root)).unwrap();
                    index.file.write_all(&[255]).unwrap();
                }
                4 => index.file.set_len(end - 1).unwrap(),
                5 => index.file.set_len(end + 1).unwrap(),
                6 => {
                    let mut leaf = [0; RECORD_BYTES];
                    index
                        .file
                        .seek(SeekFrom::Start(RECORD_BYTES as u64))
                        .unwrap();
                    index.file.read_exact(&mut leaf).unwrap();
                    index.file.seek(SeekFrom::Start(0)).unwrap();
                    index.file.write_all(&leaf).unwrap();
                }
                7 => {
                    index.file.seek(SeekFrom::Start(root + 2)).unwrap();
                    index.file.write_all(&[1]).unwrap();
                }
                8 => {
                    index
                        .file
                        .seek(SeekFrom::Start(root + BRANCH_HEADER_BYTES as u64))
                        .unwrap();
                    index.file.write_all(&EMPTY_OFFSET.to_le_bytes()).unwrap();
                }
                _ => unreachable!(),
            }
            let error = match operation {
                0 => index.get_bytes([0; 32]).unwrap_err(),
                1 => index.set_bytes([0; 32], state(3)).unwrap_err(),
                _ => index.insert_bytes([0; 32], state(3)).unwrap_err(),
            };
            if fault == 6 {
                assert!(matches!(
                    error.get_ref().and_then(|e| e.downcast_ref::<StateError>()),
                    Some(StateError::Checksum)
                ));
            }
            assert_eq!(index.root, Some(root));
            assert_eq!(index.end, end);
            assert_terminal(&mut index);
        }
    }
}

#[test]
fn root_records_are_read_fresh_and_tags_do_not_change_payload_interpretation() {
    for branch in [false, true] {
        for fault in 0..3 {
            for update in [false, true] {
                let mut index = Index::new().unwrap();
                index.set_bytes([0; 32], state(1)).unwrap();
                if branch {
                    index.set_bytes([255; 32], state(2)).unwrap();
                }
                assert_eq!(index.get_bytes([0; 32]).unwrap(), Some(state(1)));
                let root = index.root.unwrap();
                let (offset, byte) = match fault {
                    0 => (0, u8::from(branch)),
                    1 => (1, 1),
                    _ => (33, 7),
                };
                index.file.seek(SeekFrom::Start(root + offset)).unwrap();
                index.file.write_all(&[byte]).unwrap();
                if update {
                    assert!(index.set_bytes([0; 32], state(3)).is_err());
                } else {
                    assert!(index.get_bytes([0; 32]).is_err());
                }
                assert_terminal(&mut index);
            }
        }
    }
}

#[test]
fn malformed_bounds_and_prefixes_remain_terminal_with_valid_checksums() {
    let mut index = Index::new().unwrap();
    index.set_bytes([0; 32], state(1)).unwrap();
    index.root = Some(u64::MAX - 1);
    assert!(index.get_bytes([0; 32]).is_err());
    assert_terminal(&mut index);
    for fault in 0..2 {
        let mut index = Index::new().unwrap();
        index.set_bytes([0; 32], state(1)).unwrap();
        index.set_bytes([255; 32], state(2)).unwrap();
        let root = index.root.unwrap();
        let mut frame = [0; BRANCH_BYTES];
        let ReadNode::Branch(branch) = index.read(root, &mut frame).unwrap() else {
            panic!("branch");
        };
        let mut branch = branch.into_owned();
        if fault == 0 {
            branch.depth = LEVELS as u8;
        } else {
            branch.prefix[0] = 1;
        }
        let mut end = index.end;
        index.write(root, Node::Branch(branch), &mut end).unwrap();
        assert!(index.get_bytes([0; 32]).is_err());
        assert_terminal(&mut index);
    }
}

fn image(index: &mut Index) -> Vec<u8> {
    let mut bytes = Vec::new();
    index.file.seek(SeekFrom::Start(0)).unwrap();
    index.file.read_to_end(&mut bytes).unwrap();
    bytes
}

#[test]
fn updates_and_insertions_leave_unrelated_routing_records_unchanged() {
    for split_prefix in [false, true] {
        let mut index = Index::new().unwrap();
        let keys = [[0; 32], digit_key(2, 32), digit_key(0, 32)];
        for (n, key) in keys.into_iter().enumerate() {
            index.set_bytes(key, state(n as u64)).unwrap();
        }
        let root = index.root.unwrap();
        let mut frame = [0; BRANCH_BYTES];
        let ReadNode::Branch(branch) = index.read(root, &mut frame).unwrap() else {
            panic!("outer branch");
        };
        let inner = branch.child(0).unwrap();
        let before = image(&mut index);
        index.set_bytes([0; 32], state(99)).unwrap();
        let after = image(&mut index);
        assert_eq!(before.len(), after.len());
        assert_eq!(&before[RECORD_BYTES..], &after[RECORD_BYTES..]);
        let before = after;
        let inserted = digit_key(if split_prefix { 1 } else { 2 }, 16);
        index.set_bytes(inserted, state(100)).unwrap();
        let after = image(&mut index);
        let changed = if split_prefix { root } else { inner } as usize;
        assert_eq!(&before[..changed], &after[..changed]);
        assert_eq!(
            &before[changed + BRANCH_BYTES..],
            &after[changed + BRANCH_BYTES..before.len()]
        );
        assert_eq!(
            after.len() - before.len(),
            RECORD_BYTES + if split_prefix { BRANCH_BYTES } else { 0 }
        );
        assert_eq!(index.get_bytes([0; 32]).unwrap(), Some(state(99)));
        for (n, key) in keys.into_iter().enumerate().skip(1) {
            assert_eq!(index.get_bytes(key).unwrap(), Some(state(n as u64)));
        }
        assert_eq!(index.get_bytes(inserted).unwrap(), Some(state(100)));
    }
}

#[cfg(unix)]
#[test]
fn partial_native_writes_poison_without_adopting_a_new_root_or_extent() {
    const CHILD: &str = "SY_TEST_PARTIAL_SCRATCH_WRITE";
    let Some(fault) = std::env::var_os(CHILD) else {
        for fault in 0..4 {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "scratch_index::tests::partial_native_writes_poison_without_adopting_a_new_root_or_extent", "--nocapture"])
                .env(CHILD, fault.to_string()).output().unwrap();
            assert!(output.status.success(), "{output:?}");
        }
        return;
    };
    let fault: u8 = fault.to_str().unwrap().parse().unwrap();
    let mut index = Index::new().unwrap();
    index.set_bytes([0; 32], state(1)).unwrap();
    let mut parent = None;
    let boundary = match fault {
        0 => 37,
        1 => index.end + 37,
        2 => index.end + RECORD_BYTES as u64 + 10,
        3 => {
            index.set_bytes([255; 32], state(2)).unwrap();
            let root = index.root.unwrap();
            let mut frame = [0; BRANCH_BYTES];
            let ReadNode::Branch(branch) = index.read(root, &mut frame).unwrap() else {
                panic!("branch");
            };
            let mut branch = branch.into_owned();
            branch.slots[0] = branch.slots[63];
            parent = Some((root, branch));
            root + BRANCH_HEADER_BYTES as u64 + 8
        }
        _ => unreachable!(),
    };
    let root = index.root;
    let end = index.end;
    let limit = libc::rlimit {
        rlim_cur: boundary,
        rlim_max: boundary,
    };
    // SAFETY: only this isolated exact-test child changes signal disposition
    // and its own initialized file-size limit; no Rust signal callback is used.
    unsafe {
        assert_ne!(libc::signal(libc::SIGXFSZ, libc::SIG_IGN), libc::SIG_ERR);
        assert_eq!(libc::setrlimit(libc::RLIMIT_FSIZE, &limit), 0);
    }
    let error = if let Some((offset, branch)) = parent {
        // Exercise the same final-parent writer after native admission, without
        // a production fault hook or a timing-dependent limit-changing thread.
        index.begin().unwrap();
        let mut pending_end = end;
        index
            .write(offset, Node::Branch(branch), &mut pending_end)
            .unwrap_err()
    } else if fault == 0 {
        index.set_bytes([0; 32], state(3)).unwrap_err()
    } else {
        index.insert_bytes([255; 32], state(3)).unwrap_err()
    };
    assert_eq!(error.raw_os_error(), Some(libc::EFBIG));
    assert_eq!(index.root, root);
    assert_eq!(index.end, end);
    if fault == 0 {
        let mut actual = [0; 80];
        index.file.read_exact_at(&mut actual, 33).unwrap();
        assert_eq!(actual, state(3));
    } else if fault < 3 {
        assert_eq!(index.file.metadata().unwrap().len(), boundary);
    } else {
        let mut slot = [0; 8];
        index
            .file
            .read_exact_at(&mut slot, root.unwrap() + BRANCH_HEADER_BYTES as u64)
            .unwrap();
        assert_eq!(u64::from_le_bytes(slot), RECORD_BYTES as u64);
    }
    assert_terminal(&mut index);
}
