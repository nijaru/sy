use super::Limits;
use std::ffi::OsString;
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::os::unix::ffi::OsStringExt;
use std::path::{Component, Path, PathBuf};

pub(super) fn limits() -> Limits {
    let Some(path) = membership() else {
        return Limits::default();
    };
    let Ok(mounts) = File::open("/proc/self/mountinfo") else {
        return Limits::default();
    };
    let mut limits = Limits::default();
    for line in BufReader::new(mounts).split(b'\n').map_while(Result::ok) {
        let Some((root, mount)) = mount_paths(&line) else {
            continue;
        };
        if let Ok(relative) = path.strip_prefix(root) {
            inspect(&mount, relative, &mut limits);
        }
    }
    limits
}

fn membership() -> Option<PathBuf> {
    let entries = File::open("/proc/self/cgroup").ok()?;
    for line in BufReader::new(entries).split(b'\n').map_while(Result::ok) {
        if let Some(path) = line.strip_prefix(b"0::") {
            let path = PathBuf::from(OsString::from_vec(path.to_vec()));
            // Never traverse outside a mounted cgroup hierarchy.
            return (path.is_absolute()
                && !path.components().any(|part| part == Component::ParentDir))
            .then_some(path);
        }
    }
    None
}

fn mount_paths(line: &[u8]) -> Option<(PathBuf, PathBuf)> {
    let mut fields = line.split(|byte| *byte == b' ');
    let root = fields.nth(3)?;
    let mount = fields.next()?;
    fields.find(|field| *field == b"-")?;
    (fields.next()? == b"cgroup2").then_some(())?;
    Some((mount_path(root)?, mount_path(mount)?))
}

fn mount_path(mut field: &[u8]) -> Option<PathBuf> {
    let mut decoded = Vec::with_capacity(field.len());
    while let Some((first, tail)) = field.split_first() {
        if *first == b'\\' {
            let digits = tail.get(..3)?;
            let digit = |byte| {
                (b'0'..=b'7')
                    .contains(&byte)
                    .then_some(u16::from(byte - b'0'))
            };
            let value = digit(digits[0])? * 64 + digit(digits[1])? * 8 + digit(digits[2])?;
            decoded.push(u8::try_from(value).ok()?);
            field = &tail[3..];
        } else {
            decoded.push(*first);
            field = tail;
        }
    }
    let path = PathBuf::from(OsString::from_vec(decoded));
    (path.is_absolute() && !path.components().any(|part| part == Component::ParentDir))
        .then_some(path)
}

fn numeric(path: &Path) -> Option<u64> {
    // The kernel emits a decimal number or `max` for unbounded.
    std::fs::read_to_string(path).ok()?.trim().parse().ok()
}

fn inspect(mount: &Path, relative: &Path, limits: &mut Limits) {
    for relative in relative.ancestors() {
        let path = mount.join(relative);
        for (name, limit) in [
            ("memory.max", &mut limits.memory),
            ("memory.high", &mut limits.memory_high),
            ("pids.max", &mut limits.tasks),
        ] {
            if let Some(value) = numeric(&path.join(name)) {
                *limit = Some(limit.map_or(value, |earlier| earlier.min(value)));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mountinfo_parses_only_v2_and_decodes_kernel_escapes() {
        assert_eq!(
            mount_paths(
                b"42 24 0:19 /slice\\040one /mnt\\134a rw,nosuid shared:7 - cgroup2 cgroup rw"
            ),
            Some((PathBuf::from("/slice one"), PathBuf::from("/mnt\\a")))
        );
        assert!(mount_paths(b"42 24 0:19 / /mnt rw - cgroup cgroup rw").is_none());
        assert!(mount_path(b"/unsafe/../mount").is_none());
        assert!(mount_path(b"/invalid/\\777").is_none());
    }

    #[test]
    fn considers_the_tightest_visible_ancestors_and_ignores_max_and_missing_values() {
        let mount = tempfile::tempdir().unwrap();
        let outer = mount.path().join("outer");
        let leaf = outer.join("inner");
        std::fs::create_dir_all(&leaf).unwrap();
        std::fs::write(mount.path().join("memory.max"), "80000000\n").unwrap();
        std::fs::write(outer.join("memory.max"), "33554432\n").unwrap();
        std::fs::write(leaf.join("memory.max"), "max\n").unwrap();
        std::fs::write(outer.join("memory.high"), "25000000\n").unwrap();
        std::fs::write(leaf.join("pids.max"), "24\n").unwrap();
        let mut limits = Limits::default();
        inspect(mount.path(), Path::new("outer/inner"), &mut limits);
        assert_eq!(limits.memory, Some(33554432));
        assert_eq!(limits.memory_high, Some(25000000));
        assert_eq!(limits.tasks, Some(24));
    }
}
