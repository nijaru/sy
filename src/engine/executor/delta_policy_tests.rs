use super::*;
use crate::endpoint::connected::delta_candidate;
use crate::endpoint::Capabilities;
use crate::engine::domain::Timestamp;
use crate::engine::domain::{EntryIdentity, RelativePath};
use std::path::PathBuf;

fn path(value: &str) -> RelativePath {
    RelativePath::new(PathBuf::from(value)).unwrap()
}

fn file(value: &str, size: u64, mode: u32) -> Entry {
    let mut entry = Entry::file(path(value), size, Timestamp::UNIX_EPOCH);
    entry.unix_mode = Some(mode);
    entry.identity = Some(EntryIdentity::from_bytes([7; 32]));
    entry
}

#[test]
fn delta_candidate_requires_size_identity_and_negotiated_support() {
    let mut destination = file("file", crate::engine::file::DEFAULT_DELTA_MIN_SIZE, 0o644);
    let supported = Capabilities {
        rolling_signatures: true,
        ..Capabilities::default()
    };
    let unsupported = Capabilities::default();
    assert!(delta_candidate(
        &destination,
        crate::engine::file::DEFAULT_DELTA_MIN_SIZE,
        &supported,
    ));
    assert!(!delta_candidate(
        &destination,
        crate::engine::file::DEFAULT_DELTA_MIN_SIZE + 1,
        &supported,
    ));
    assert!(!delta_candidate(
        &destination,
        crate::engine::file::DEFAULT_DELTA_MIN_SIZE,
        &unsupported,
    ));
    destination.unix_mode = Some(0);
    assert!(!delta_candidate(
        &destination,
        crate::engine::file::DEFAULT_DELTA_MIN_SIZE,
        &supported
    ));
    // Unknown permissions are not evidence of denied reads.
    destination.unix_mode = None;
    assert!(delta_candidate(
        &destination,
        crate::engine::file::DEFAULT_DELTA_MIN_SIZE,
        &supported
    ));
}
