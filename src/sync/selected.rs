//! Local operand binding and selected-source effect protection.
use crate::cli::SymlinkMode;
use crate::error::{Result, SyncError};
use crate::path::requires_directory;
use std::path::{Path, PathBuf};
use sy::endpoint::source_root::SourceRoot;
use sy::engine::domain::{RelativePath, SyncScope};
use sy::rooted_fs::operand::{BoundSource, SourceShape};

/// Retain the operator's container separately from the derived child.
#[derive(Clone)]
pub(super) struct CopiedDirectory {
    pub container: PathBuf,
    pub basename: RelativePath,
}

/// Bind either the explicit operator root or a basename under its container.
pub(super) async fn bind_destination(
    path: &Path,
    copied: Option<&CopiedDirectory>,
) -> sy::rooted_fs::Result<sy::rooted_fs::operand::DestinationRoot> {
    use sy::rooted_fs::operand::BoundDestination;

    let (container, basename) = match copied {
        Some(copied) => (copied.container.clone(), Some(copied.basename.clone())),
        None => (path.to_path_buf(), None),
    };
    BoundDestination::open(container, SourceShape::Directory { basename })
        .await
        .map(|binding| binding.root)
}

pub(super) async fn resolve(
    source: PathBuf,
    destination: PathBuf,
    contents: bool,
    links: SymlinkMode,
) -> Result<(SourceRoot, PathBuf, SyncScope, Option<CopiedDirectory>)> {
    let bound = if links == SymlinkMode::Follow {
        BoundSource::open_local_following(source, contents).await
    } else {
        BoundSource::open_local(source, contents).await
    }
    .map_err(sy::endpoint::local::map_source_rooted_fs_error)?;
    let authority = SourceRoot::from_rooted(bound.rooted)
        .map_err(sy::endpoint::local::map_source_rooted_fs_error)?;
    tokio::task::spawn_blocking(move || {
        match bound.shape {
            SourceShape::Directory { basename } => {
                let (path, copied) = match basename {
                    Some(basename) => (
                        destination.join(basename.as_path()),
                        Some(CopiedDirectory {
                            container: destination,
                            basename,
                        }),
                    ),
                    None => (destination, None),
                };
                Ok((authority, path, SyncScope::Tree, copied))
            }
            SourceShape::Leaf { name: source_name } => {
                let directory_syntax = requires_directory(&destination);
                let destination = match std::fs::metadata(&destination) {
                    Ok(metadata) if metadata.is_dir() => destination.join(source_name.as_path()),
                    Ok(_) => destination,
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                        if directory_syntax {
                            destination.join(source_name.as_path())
                        } else {
                            destination
                        }
                    }
                    // Only a leaf spelling can replace a cyclic link.
                    Err(error)
                        if !directory_syntax && error.raw_os_error() == Some(libc::ELOOP) =>
                    {
                        destination
                    }
                    Err(error) => return Err(error.into()),
                };
                let destination_name = leaf_name(&destination)?;
                Ok((
                    authority,
                    parent(&destination).to_path_buf(),
                    SyncScope::SelectedLeaf {
                        source: source_name,
                        destination: destination_name,
                    },
                    None,
                ))
            }
        }
    })
    .await
    .map_err(|error| SyncError::Io(std::io::Error::other(error)))?
}

fn parent(path: &Path) -> &Path {
    path.parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
}

fn leaf_name(path: &Path) -> Result<RelativePath> {
    let name = path.file_name().ok_or_else(|| SyncError::InvalidPath {
        path: path.to_path_buf(),
    })?;
    RelativePath::new(PathBuf::from(name)).map_err(|_| SyncError::InvalidPath {
        path: path.to_path_buf(),
    })
}
