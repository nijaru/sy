//! Walk the source spelling and every symlink expansion once at setup.
use super::*;
use std::fs::Metadata;

/// `canonicalize` gives the final referent, but a write can also invalidate an
/// intermediate directory or link required to reach it. Observe those names
/// without adopting a new source descriptor or persisting a lookup history.
pub(super) fn inspect_operator_lookup(
    path: &Path,
    mut inspect: impl FnMut(&Path, &Metadata) -> Result<()>,
) -> Result<PathBuf> {
    let absolute = std::path::absolute(path)?;
    let mut remaining: Vec<_> = reverse_components(&absolute).collect();
    let mut resolved = PathBuf::new();
    // Bound expansion even if the names race or form a loop during setup.
    let mut links = 0;
    while let Some(component) = remaining.pop() {
        match component.as_bytes() {
            b"/" => resolved = PathBuf::from("/"),
            b"." => {}
            b".." => {
                resolved.pop();
            }
            _ => {
                resolved.push(component);
                let stat = std::fs::symlink_metadata(&resolved)?;
                inspect(&resolved, &stat)?;
                if stat.is_symlink() {
                    links += 1;
                    if links > 40 {
                        return Err(std::io::Error::from_raw_os_error(libc::ELOOP).into());
                    }
                    let link = std::fs::read_link(&resolved)?;
                    resolved.pop();
                    remaining.extend(reverse_components(&link));
                } else if !stat.is_dir() && !remaining.is_empty() {
                    return Err(std::io::Error::from_raw_os_error(libc::ENOTDIR).into());
                }
            }
        }
    }
    Ok(resolved)
}

fn reverse_components(path: &Path) -> impl Iterator<Item = OsString> + '_ {
    path.components()
        .rev()
        .map(|component| component.as_os_str().to_owned())
}
