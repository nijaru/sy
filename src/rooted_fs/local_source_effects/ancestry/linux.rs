//! Domain-scoped physical parents, not a lexical prefix or global alias proof.
use super::*;

pub(in crate::rooted_fs::local_source_effects) fn unique_directory_parents(
    fd: RawFd,
) -> Result<bool> {
    // These explicitly qualified native backends, including DEST-only tmpfs,
    // do not permit directory hardlinks. This grants no ancestry evidence.
    Ok(native_object::effect_key(fd, None)?.is_some())
}

mod mounts;
#[cfg(test)]
pub(in crate::rooted_fs) use mounts::single_view;
use mounts::SourceView;
mod proc_address;
use proc_address::ProcAddress;

pub(in crate::rooted_fs) fn excludes_matching(
    root: RawFd,
    expected: NativeObjectKey,
    mut protected: impl FnMut(NativeObjectKey) -> Result<bool>,
) -> Result<bool> {
    if object_key(root, None)? != Some(expected) {
        return Ok(false);
    }
    let Some(address) = ProcAddress::new(root)? else {
        return Ok(false);
    };
    let Some(original_address) = address.read()? else {
        return Ok(false);
    };
    let mut cursor = source_observations::operator::directory_at(root, OsStr::new("."))?;
    let mut object = expected;
    let mut found = false;
    let mut complete = false;
    for _ in 0..crate::protocol::MAX_WIRE_COMPONENTS {
        found |= protected(object)?;
        // Deliberate native ancestry metadata query, not SOURCE following.
        let next =
            source_observations::operator::directory_at(cursor.as_raw_fd(), OsStr::new(".."))?;
        let Some(next_object) = object_key(next.as_raw_fd(), None)? else {
            return Ok(false);
        };
        if next_object == object {
            // '..' also stops at chroot, which may conceal same-domain native
            // ancestors. Only an independently known filesystem root qualifies.
            complete = native_object::linux::directory_domain_root(object);
            break;
        }
        if next_object.0[..24] != expected.0[..24] {
            // A bind mount or subvolume boundary may hide real ancestors.
            // The held last object, not the boundary, must qualify as ROOT.
            complete = native_object::linux::directory_domain_root(object);
            break;
        }
        cursor = next;
        object = next_object;
    }
    // A scan is not a snapshot. Rechecking the genuine root's full FD address
    // catches persistent relocation of an intermediate ancestor, not just '..'.
    Ok(complete
        && !found
        && address.read()?.as_ref() == Some(&original_address)
        && object_key(root, None)? == Some(expected))
}

/// Is `subject` outside the tree rooted at `protected`, within one mounted
/// view? Corroborate the common ancestor with both held directory chains.
/// No proof of the physical root above that ancestor is needed: both chains
/// are in the same mount and backend domain, not aliases in separate views.
pub(in crate::rooted_fs) fn outside_shared_tree(
    subject: RawFd,
    subject_key: NativeObjectKey,
    protected: RawFd,
    protected_key: NativeObjectKey,
) -> Result<bool> {
    if subject_key.0[..24] != protected_key.0[..24] || subject_key == protected_key {
        return Ok(false);
    }
    let (Some(subject_address), Some(protected_address)) =
        (ProcAddress::new(subject)?, ProcAddress::new(protected)?)
    else {
        return Ok(false);
    };
    let (Some(subject_path), Some(protected_path)) =
        (subject_address.read()?, protected_address.read()?)
    else {
        return Ok(false);
    };
    Ok(outside_at_paths(
        (subject, subject_key, &subject_path),
        (protected, protected_key, &protected_path),
    )? && subject_address.read()?.as_ref() == Some(&subject_path)
        && protected_address.read()?.as_ref() == Some(&protected_path))
}

pub(in crate::rooted_fs) fn excludes_tree_effect(
    source: RawFd,
    source_key: NativeObjectKey,
    shared_parent: Option<(RawFd, NativeObjectKey)>,
) -> Result<bool> {
    let Some(view) = SourceView::open(source, source_key)? else {
        return Ok(false);
    };
    let Some((parent, parent_key)) = shared_parent else {
        return Ok(true);
    };
    if parent_key.0[..24] != source_key.0[..24] || parent_key == source_key {
        return Ok(false);
    }
    let Some(address) = ProcAddress::new(parent)? else {
        return Ok(false);
    };
    let Some(path) = address.read()? else {
        return Ok(false);
    };
    Ok(outside_at_paths(
        (parent, parent_key, &path),
        (source, source_key, view.path()),
    )? && address.read()?.as_ref() == Some(&path)
        && view.path_still_bound()?)
}

fn outside_at_paths(
    (subject, subject_key, subject_path): (RawFd, NativeObjectKey, &OsStr),
    (protected, protected_key, protected_path): (RawFd, NativeObjectKey, &OsStr),
) -> Result<bool> {
    let subject_parts = Path::new(subject_path).components();
    let protected_parts = Path::new(protected_path).components();
    let common = subject_parts
        .clone()
        .zip(protected_parts.clone())
        .take_while(|(left, right)| left == right)
        .count();
    let subject_steps = subject_parts.count() - common;
    let protected_steps = protected_parts.count() - common;
    if common == 0 || protected_steps == 0 {
        return Ok(false);
    }
    let (Some((left, left_branch)), Some((right, right_branch))) = (
        ascend(subject, subject_key, subject_steps)?,
        ascend(protected, protected_key, protected_steps)?,
    ) else {
        return Ok(false);
    };
    Ok(left == right && left_branch != right_branch)
}

/// Return the common directory key and the last child reached from the
/// original binding. A step crossing a mount or subvolume cannot qualify.
fn ascend(
    from: RawFd,
    expected: NativeObjectKey,
    steps: usize,
) -> Result<Option<(NativeObjectKey, Option<NativeObjectKey>)>> {
    if steps > crate::protocol::MAX_WIRE_COMPONENTS || object_key(from, None)? != Some(expected) {
        return Ok(None);
    }
    let mut current = None::<OwnedFd>;
    let mut key = expected;
    let mut branch = None;
    for _ in 0..steps {
        let parent = source_observations::operator::directory_at(
            current.as_ref().map_or(from, AsRawFd::as_raw_fd),
            OsStr::new(".."),
        )?;
        let Some(next) = object_key(parent.as_raw_fd(), None)? else {
            return Ok(None);
        };
        if next == key || next.0[..24] != expected.0[..24] {
            return Ok(None);
        }
        current = Some(parent);
        branch = Some(key);
        key = next;
    }
    Ok(Some((key, branch)))
}

#[cfg(test)]
mod tests;
