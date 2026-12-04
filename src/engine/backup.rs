//! Backup addressing and execution ordering shared by file replacement and deletion.
use super::domain::{InvalidRelativePath, RelativePath};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum BackupMode {
    #[default]
    Simple,
    Numbered,
}

impl BackupMode {
    /// Use the same numbered version for all backups produced by a run.
    pub(crate) fn suffix(self, simple_suffix: &str) -> std::io::Result<String> {
        match self {
            Self::Simple => Ok(simple_suffix.to_owned()),
            Self::Numbered => {
                let time = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_err(std::io::Error::other)?;
                let nonce =
                    getrandom::u64().map_err(|error| std::io::Error::other(error.to_string()))?;
                Ok(format!(".~{}{:020}~", time.as_nanos(), nonce))
            }
        }
    }

    pub fn is_numbered_name(name: &std::ffi::OsStr) -> bool {
        let bytes = name.as_encoded_bytes();
        let Some(stem) = bytes.strip_suffix(b"~") else {
            return false;
        };
        stem.windows(2)
            .rposition(|pair| pair == b".~")
            .is_some_and(|start| {
                let version = &stem[start + 2..];
                !version.is_empty() && version.iter().all(u8::is_ascii_digit)
            })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BackupAddress {
    Main(RelativePath),
    FixedRoot(RelativePath),
}

#[derive(Debug, Clone)]
pub struct BackupPolicy {
    directory: Option<RelativePath>,
    external: bool,
    suffix: String,
}

impl BackupPolicy {
    pub fn in_root(directory: Option<RelativePath>, suffix: String) -> Self {
        Self {
            directory,
            external: false,
            suffix,
        }
    }

    pub fn local(
        main: &Path,
        directory: Option<&Path>,
        suffix: String,
    ) -> Result<Self, InvalidRelativePath> {
        let (directory, external) = match directory {
            None => (None, false),
            Some(directory) => match directory.strip_prefix(main) {
                Ok(relative) if relative.as_os_str().is_empty() => (None, false),
                Ok(relative) => (Some(RelativePath::new(relative)?), false),
                Err(_) => (None, true),
            },
        };
        Ok(Self {
            directory,
            external,
            suffix,
        })
    }

    pub async fn capture_local(
        main: &Path,
        directory: Option<&Path>,
        suffix: String,
    ) -> Result<(Self, Option<crate::rooted_fs::backup::BackupRoot>), InvalidRelativePath> {
        let policy = Self::local(main, directory, suffix)?;
        let root = if policy.external {
            Some(
                crate::rooted_fs::backup::BackupRoot::capture(
                    directory.ok_or(InvalidRelativePath::Empty)?.to_path_buf(),
                )
                .await,
            )
        } else {
            None
        };
        Ok((policy, root))
    }

    pub fn destination(&self, path: &RelativePath) -> Result<BackupAddress, InvalidRelativePath> {
        let mut result = match &self.directory {
            Some(directory) => directory.as_path().join(path.as_path()),
            None => PathBuf::from(path.as_path()),
        };
        let mut name = path
            .as_path()
            .file_name()
            .ok_or(InvalidRelativePath::Empty)?
            .to_os_string();
        name.push(&self.suffix);
        result.set_file_name(name);
        // Operator directory spellings may contain redundant separators or
        // internal `.`. Declare the same native components discovery emits;
        // otherwise collision and deletion planning disagree about one slot.
        let result = RelativePath::new(result.components().collect::<PathBuf>())?;
        Ok(if self.external {
            BackupAddress::FixedRoot(result)
        } else {
            BackupAddress::Main(result)
        })
    }
}

#[derive(Clone)]
pub struct FileBackup {
    policy: BackupPolicy,
    fixed_directory: Option<PathBuf>,
    root: Option<crate::rooted_fs::backup::BackupRoot>,
}

impl FileBackup {
    pub fn policy(&self) -> &BackupPolicy {
        &self.policy
    }

    pub fn local(
        main: &Path,
        directory: Option<&Path>,
        suffix: String,
        root: Option<crate::rooted_fs::backup::BackupRoot>,
    ) -> std::result::Result<Self, crate::engine::domain::InvalidRelativePath> {
        Ok(Self {
            policy: BackupPolicy::local(main, directory, suffix)?,
            fixed_directory: directory.map(Path::to_path_buf),
            root,
        })
    }

    pub fn connected(policy: BackupPolicy) -> Self {
        Self {
            policy,
            fixed_directory: None,
            root: None,
        }
    }

    pub(crate) async fn prepare(
        &self,
        destination: &crate::endpoint::destination::Destination<'_>,
        source: &RelativePath,
        expected: super::domain::EntryIdentity,
    ) -> Result<(), crate::endpoint::destination::DestinationError> {
        let address = self.policy.destination(source).map_err(|_| {
            crate::endpoint::destination::DestinationError::BackupPath(source.clone())
        })?;
        destination
            .backup_file(
                source,
                expected,
                address,
                self.fixed_directory.as_deref(),
                self.root.as_ref(),
            )
            .await
    }
}
