use super::*;

fn record() -> Record {
    let mut source = Entry::file(
        RelativePath::new("input").unwrap(),
        4,
        Timestamp::new(-1, 17).unwrap(),
    );
    source.identity = Some(EntryIdentity::from_bytes([1; 32]));
    source.unix_mode = Some(0o640);
    Record {
        source,
        destination: RelativePath::new("output").unwrap(),
        destination_identity: EntryIdentity::from_bytes([2; 32]),
        eligibility: Eligibility::Copied(CopiedInput {
            input: crate::endpoint::source_input::ClosedInput {
                version: Some([3; 32]),
                preservation: Some([4; 32]),
            },
            digest: [5; 32],
        }),
    }
}

#[test]
fn completion_replay_preserves_native_candidates_and_separate_input_authority() {
    let mut original = record();
    original.source.hardlink_group = Some(EntryIdentity::from_bytes([6; 32]));
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStringExt;
        original.source.path =
            RelativePath::new(std::ffi::OsString::from_vec(b"input-\xff".to_vec())).unwrap();
        original.destination =
            RelativePath::new(std::ffi::OsString::from_vec(b"output-\xfe".to_vec())).unwrap();
    }
    let mut spool = CompletionSpool::new().unwrap();
    spool.append(&original).unwrap();
    let mut spool = spool.seal().unwrap();
    for _ in 0..2 {
        let replayed = spool.next().unwrap().unwrap();
        assert_eq!(replayed.source, original.source);
        assert_eq!(replayed.destination, original.destination);
        assert_eq!(replayed.destination_identity, original.destination_identity);
        assert_eq!(replayed.eligibility, original.eligibility);
        assert_ne!(replayed.version(), replayed.source.identity);
        assert!(spool.next().unwrap().is_none());
        spool.rewind().unwrap();
    }
}

#[test]
fn damaged_completion_framing_is_terminal_before_native_admission() {
    for damage in ["payload", "ordinal", "length", "truncated", "extra"] {
        let mut spool = CompletionSpool::new().unwrap();
        spool.append(&record()).unwrap();
        let mut spool = spool.seal().unwrap();
        match damage {
            "payload" => {
                spool.file.seek(SeekFrom::Start(HEADER_BYTES)).unwrap();
                spool.file.write_all(&[0xff]).unwrap();
            }
            "ordinal" => {
                spool.file.seek(SeekFrom::Start(4)).unwrap();
                spool.file.write_all(&7_u64.to_le_bytes()).unwrap();
            }
            "length" => {
                spool.file.seek(SeekFrom::Start(0)).unwrap();
                spool.file.write_all(&u32::MAX.to_le_bytes()).unwrap();
            }
            "truncated" => spool.file.set_len(spool.end - 1).unwrap(),
            "extra" => {
                spool.file.seek(SeekFrom::End(0)).unwrap();
                spool.file.write_all(b"extra").unwrap();
            }
            _ => unreachable!(),
        }
        assert!(spool.next().is_err(), "{damage}");
        assert!(spool.next().is_err(), "{damage}: no recovery by replay");
    }
}

#[test]
fn incomplete_input_and_oversized_records_leave_the_spill_unsealable() {
    for missing in ["version", "preservation", "oversized"] {
        let mut record = record();
        match missing {
            "oversized" => record.source.symlink_target = Some("x".repeat(MAX_RECORD_BYTES).into()),
            _ => {
                let Eligibility::Copied(input) = &mut record.eligibility else {
                    unreachable!()
                };
                if missing == "version" {
                    input.input.version = None;
                } else {
                    input.input.preservation = None;
                }
            }
        }
        let mut spool = CompletionSpool::new().unwrap();
        assert!(spool.append(&record).is_err(), "{missing}");
        assert!(spool.seal().is_err(), "{missing}");
    }
}
