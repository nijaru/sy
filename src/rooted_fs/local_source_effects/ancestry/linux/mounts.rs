//! A native mount frontier closes pruned TREE scope without walking its names.
//! Mixed/nested views are unqualified, not evidence of object disjointness.
use super::*;
use std::io::{BufRead, BufReader};

fn decode_path<'a>(encoded: &[u8], decoded: &'a mut Vec<u8>) -> Option<&'a Path> {
    if !encoded.starts_with(b"/") || encoded.len() > libc::PATH_MAX as usize * 4 {
        return None;
    }
    decoded.clear();
    let mut cursor = 0;
    while cursor < encoded.len() {
        if encoded[cursor] == b'\\' {
            let escape = encoded.get(cursor + 1..cursor + 4)?;
            let byte = match escape {
                b"040" => b' ',
                b"011" => b'\t',
                b"012" => b'\n',
                b"134" => b'\\',
                _ => return None,
            };
            decoded.push(byte);
            cursor += 4;
        } else {
            decoded.push(encoded[cursor]);
            cursor += 1;
        }
    }
    if decoded.contains(&0) || decoded.len() >= libc::PATH_MAX as usize {
        return None;
    }
    let path = Path::new(OsStr::from_bytes(decoded));
    if path.components().any(|part| {
        matches!(
            part,
            std::path::Component::ParentDir | std::path::Component::CurDir
        )
    }) {
        return None;
    }
    Some(path)
}

fn excludes_nested_mounts(mut input: impl BufRead, root: &Path) -> std::io::Result<bool> {
    // Only the fixed prefix containing mountpoint is needed. Read through one
    // capped line at a time; kernel-controlled options never grow our storage.
    const MAX_RECORD: usize = 128 * 1024;
    let mut line = Vec::new();
    let mut decoded = Vec::new();
    let mut records = 0u64;
    loop {
        line.clear();
        while !line.ends_with(b"\n") {
            let available = input.fill_buf()?;
            if available.is_empty() {
                break;
            }
            let count = available
                .iter()
                .position(|byte| *byte == b'\n')
                .map_or(available.len(), |end| end + 1);
            if line.len() + count > MAX_RECORD {
                return Ok(false);
            }
            line.extend_from_slice(&available[..count]);
            input.consume(count);
        }
        if line.is_empty() {
            return Ok(records != 0);
        }
        if !line.ends_with(b"\n") {
            return Ok(false);
        }
        let mut fields = line.split(|byte| *byte == b' ');
        let [Some(id), Some(parent), Some(_), Some(_), Some(mountpoint), Some(_)] =
            std::array::from_fn(|_| fields.next())
        else {
            return Ok(false);
        };
        if ![id, parent]
            .iter()
            .all(|field| !field.is_empty() && field.iter().all(u8::is_ascii_digit))
        {
            return Ok(false);
        }
        let Some(mountpoint) = decode_path(mountpoint, &mut decoded) else {
            return Ok(false);
        };
        if mountpoint != root && mountpoint.starts_with(root) {
            return Ok(false);
        }
        records = match records.checked_add(1) {
            Some(count) => count,
            None => return Ok(false),
        };
    }
}

#[cfg(test)]
pub(in crate::rooted_fs) fn single_view(root: RawFd, expected: NativeObjectKey) -> Result<bool> {
    Ok(SourceView::open(root, expected)?.is_some())
}

/// Fresh witness for one effect check, never cached across effects.
pub(in crate::rooted_fs::local_source_effects) struct SourceView {
    address: ProcAddress,
    path: OsString,
}

impl SourceView {
    pub(super) fn open(root: RawFd, expected: NativeObjectKey) -> Result<Option<Self>> {
        if object_key(root, None)? != Some(expected) {
            return Ok(None);
        }
        let Some(address) = ProcAddress::new(root)? else {
            return Ok(None);
        };
        let Some(path) = address.read()? else {
            return Ok(None);
        };
        // The FD address selects a candidate only. Reopening must corroborate the
        // current namespace view of this exact held directory before projection.
        let projected = source_observations::operator::directory_at(libc::AT_FDCWD, &path)?;
        if object_key(projected.as_raw_fd(), None)? != Some(expected) {
            return Ok(None);
        }
        drop(projected);
        let Some(mountinfo) = address.mountinfo()? else {
            return Ok(None);
        };
        if !excludes_nested_mounts(BufReader::new(mountinfo), Path::new(&path))?
            || address.read()?.as_ref() != Some(&path)
            || object_key(root, None)? != Some(expected)
        {
            return Ok(None);
        }
        Ok(Some(Self { address, path }))
    }

    pub(super) fn path(&self) -> &OsStr {
        &self.path
    }

    pub(super) fn path_still_bound(&self) -> Result<bool> {
        Ok(self.address.read()?.as_ref() == Some(&self.path))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn record(mountpoint: &[u8]) -> Vec<u8> {
        [
            b"35 23 0:32 / ".as_slice(),
            mountpoint,
            b" rw - btrfs /dev/vda rw\n",
        ]
        .concat()
    }
    #[test]
    #[ignore = "requires Linux 6.12+ and TMPDIR on native ext2/3/4 or Btrfs"]
    fn native_mount_frontier_qualifies_an_ordinary_held_directory() {
        let fixture = tempfile::tempdir().unwrap();
        let root = File::open(fixture.path()).unwrap();
        let object = object_key(root.as_raw_fd(), None).unwrap().unwrap();
        assert!(single_view(root.as_raw_fd(), object).unwrap());
        let mut wrong = object;
        wrong.0[16] ^= 1;
        assert!(!single_view(root.as_raw_fd(), wrong).unwrap());
    }

    #[test]
    fn mount_frontier_is_component_exact_and_byte_preserving() {
        let input = [record(b"/"), record(b"/source-other"), record(b"/source")].concat();
        assert!(excludes_nested_mounts(input.as_slice(), Path::new("/source")).unwrap());
        for mount in [b"/source/pruned/hidden".as_slice(), b"/source/file-mount"] {
            assert!(
                !excludes_nested_mounts(record(mount).as_slice(), Path::new("/source")).unwrap()
            );
        }
        assert!(!excludes_nested_mounts(
            record(b"/source\\040space/hidden").as_slice(),
            Path::new("/source space")
        )
        .unwrap());
        assert!(!excludes_nested_mounts(
            record(b"/source\xff/hidden").as_slice(),
            Path::new(OsStr::from_bytes(b"/source\xff"))
        )
        .unwrap());
    }
    #[test]
    fn malformed_or_truncated_mount_evidence_never_qualifies() {
        assert!(excludes_nested_mounts(
            b"1 2 0:1 / /elsewhere rw\n".as_slice(),
            Path::new("/source")
        )
        .unwrap());
        for input in [
            b"".as_slice(),
            b"1\n",
            b"1 2\n",
            b"1 2 0:1\n",
            b"1 2 0:1 /\n",
            b"1 2 0:1 / /elsewhere\n",
            b" 2 0:1 / / rw\n",
            b"1  0:1 / / rw\n",
            b"1 +2 0:1 / / rw\n",
            b"1 2 0:1 / / rw",
            b"1 2 0:1 / /bad\\999 rw\n",
            b"x 2 0:1 / / rw\n",
        ] {
            assert!(!excludes_nested_mounts(input, Path::new("/source")).unwrap());
        }
        assert!(!excludes_nested_mounts(
            vec![b'a'; 128 * 1024 + 1].as_slice(),
            Path::new("/source")
        )
        .unwrap());
    }
}
