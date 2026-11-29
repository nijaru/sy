//! An operand copied under its SOURCE basename has a real directory slot, but
//! no entry path relative to the transfer root. Keep its authority separate.
use super::*;

#[cfg(unix)]
#[allow(clippy::unnecessary_cast)] // `mode_t` widths differ across Unix.
fn mode_bits(stat: &libc::stat) -> u32 {
    (stat.st_mode as u32) & 0o7777
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct CopiedRootMetadata {
    pub(crate) mode: u32,
    pub(crate) modified: Timestamp,
}

#[cfg(unix)]
pub(in crate::rooted_fs) struct CopiedRootSlot {
    parent: Arc<OwnedFd>,
    name: OsString,
}

#[cfg(unix)]
impl CopiedRootSlot {
    pub(super) fn new(parent: Arc<OwnedFd>, name: OsString) -> Self {
        Self { parent, name }
    }
}

impl DestinationRoot {
    pub fn is_copied_root(&self) -> bool {
        match self {
            Self::Present(rooted) => rooted.is_copied_root(),
            Self::Pending(pending) => pending.copied,
        }
    }

    pub(crate) async fn prepare_copied_root(
        self,
        local: bool,
        mode: Option<u32>,
    ) -> Result<RootedFs> {
        #[cfg(unix)]
        {
            if !self.is_copied_root() {
                return Err(RootedFsError::InvalidRelativePath);
            }
            tokio::task::spawn_blocking(move || match self {
                Self::Pending(pending) => {
                    let rooted = pending.acquire_checked(local, None, mode.is_some())?;
                    rooted.verify_copied_root_slot()?;
                    Ok(rooted)
                }
                Self::Present(rooted) => {
                    rooted.narrow_copied_root_blocking(mode)?;
                    Ok(rooted)
                }
            })
            .await
            .map_err(|error| RootedFsError::Worker(error.to_string()))?
        }
        #[cfg(not(unix))]
        {
            let _ = (self, local, mode);
            Err(RootedFsError::UnsupportedPlatform)
        }
    }
}

impl RootedFs {
    fn is_copied_root(&self) -> bool {
        #[cfg(unix)]
        return self.copied_root_slot.is_some();
        #[cfg(not(unix))]
        false
    }

    #[cfg(unix)]
    pub(in crate::rooted_fs) fn verify_copied_root_slot(&self) -> Result<()> {
        let slot = self
            .copied_root_slot
            .as_ref()
            .ok_or(RootedFsError::InvalidRelativePath)?;
        let held = stat_fd(self.root_fd.as_raw_fd())?;
        let named = stat_at_optional(slot.parent.as_raw_fd(), &slot.name)?;
        if !named.is_some_and(|stat| {
            stat.st_mode & libc::S_IFMT == libc::S_IFDIR
                && stat.st_dev == held.st_dev
                && stat.st_ino == held.st_ino
        }) {
            return Err(RootedFsError::DestinationChanged(
                self.root_path.as_ref().clone(),
            ));
        }
        Ok(())
    }

    #[cfg(unix)]
    fn verify_copied_destination_blocking(&self) -> Result<()> {
        self.require_namespace_sealed()?;
        if self.verify_destination_address {
            self.verify_root_path_blocking()?;
        } else {
            self.verify_copied_root_slot()?;
        }
        self.verify_namespace_directory(Path::new(""), self.root_fd.as_raw_fd())
    }

    #[cfg(unix)]
    fn narrow_copied_root_blocking(&self, mode: Option<u32>) -> Result<()> {
        self.verify_copied_destination_blocking()?;
        if let Some(mode) = mode {
            let fd = self.root_fd.as_raw_fd();
            let current = mode_bits(&stat_fd(fd)?);
            #[cfg(target_os = "macos")]
            if mode & 0o077 != 0o077 && staging_directory::macos_acl_present(fd)? {
                // Mode cannot mask Darwin allow ACEs. Do not silently clear a
                // pre-existing ACL or write into a directory it may expose.
                return Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "cannot verify copied directory access under its existing ACL",
                )
                .into());
            }
            let permitted = mode | !0o077;
            if current & !permitted != 0 {
                let _permit = self.admit_mutation_blocking()?;
                self.verify_copied_destination_blocking()?;
                let restricted = mode_bits(&stat_fd(fd)?) & permitted;
                apply_fd_metadata(fd, Some(restricted), None)?;
                self.verify_copied_destination_blocking()?;
                if mode_bits(&stat_fd(fd)?) & 0o077 & !mode != 0 {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::PermissionDenied,
                        "copied directory did not retain its restricted mode",
                    )
                    .into());
                }
            }
        }
        Ok(())
    }

    pub(crate) async fn copied_source_metadata(self) -> Result<CopiedRootMetadata> {
        #[cfg(unix)]
        {
            tokio::task::spawn_blocking(move || self.copied_source_metadata_blocking())
                .await
                .map_err(|error| RootedFsError::Worker(error.to_string()))?
        }
        #[cfg(not(unix))]
        Err(RootedFsError::UnsupportedPlatform)
    }

    #[cfg(unix)]
    #[allow(clippy::unnecessary_cast)] // Native libc widths differ.
    fn copied_source_metadata_blocking(&self) -> Result<CopiedRootMetadata> {
        self.check_source_run()?;
        self.verify_source_root_path_blocking()?;
        let stat = stat_fd(self.root_fd.as_raw_fd())?;
        let modified = Timestamp::new(stat.st_mtime as i64, stat.st_mtime_nsec as u32)
            .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?;
        self.verify_source_root_path_blocking()?;
        self.check_source_run()?;
        Ok(CopiedRootMetadata {
            mode: mode_bits(&stat),
            modified,
        })
    }

    pub(crate) async fn finalize_copied_root(
        self,
        mode: Option<u32>,
        modified: Option<Timestamp>,
    ) -> Result<()> {
        #[cfg(unix)]
        {
            tokio::task::spawn_blocking(move || {
                self.verify_copied_destination_blocking()?;
                if mode.is_none() && modified.is_none() {
                    return Ok(());
                }
                self.require_writable()?;
                let _permit = self.admit_mutation_blocking()?;
                self.verify_copied_destination_blocking()?;
                let fd = self.root_fd.as_raw_fd();
                // Complete the potentially failing timestamp step before
                // granting broader access to the copied directory.
                apply_fd_metadata(fd, None, modified)?;
                apply_fd_metadata(fd, mode, None)?;
                if let Some(mode) = mode {
                    if mode_bits(&stat_fd(fd)?) != mode {
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::PermissionDenied,
                            "copied directory did not retain its requested mode",
                        )
                        .into());
                    }
                }
                self.verify_copied_destination_blocking()
            })
            .await
            .map_err(|error| RootedFsError::Worker(error.to_string()))?
        }
        #[cfg(not(unix))]
        {
            let _ = (self, mode, modified);
            Err(RootedFsError::UnsupportedPlatform)
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    async fn copied_binding(path: PathBuf) -> DestinationRoot {
        BoundDestination::open(
            path,
            SourceShape::Directory {
                basename: Some(RelativePath::new("copied").unwrap()),
            },
        )
        .await
        .unwrap()
        .root
    }

    #[tokio::test]
    async fn copied_root_stays_private_when_finalization_is_cancelled() {
        let fixture = tempfile::tempdir().unwrap();
        let mut binding = copied_binding(fixture.path().to_owned()).await;
        let cutoff = Arc::new(PublicationAdmission::default());
        binding.bind_run_mutations(cutoff.clone());
        let rooted = binding
            .prepare_copied_root(false, Some(0o755))
            .await
            .unwrap();
        let mode = || {
            std::fs::metadata(fixture.path().join("copied"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777
        };
        assert_eq!(mode(), 0o700);
        cutoff.close();
        let result = rooted
            .finalize_copied_root(Some(0o755), Some(Timestamp::UNIX_EPOCH))
            .await;
        assert!(matches!(result, Err(RootedFsError::CommitCancelled)));
        assert_eq!(mode(), 0o700);
    }

    #[tokio::test]
    async fn copied_root_preparation_restricts_existing_mode_without_widening_it() {
        let fixture = tempfile::tempdir().unwrap();
        let path = fixture.path().join("copied");
        std::fs::create_dir(&path).unwrap();
        let mode = || std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o705)).unwrap();
        let rooted = copied_binding(fixture.path().to_owned())
            .await
            .prepare_copied_root(false, Some(0o750))
            .await
            .unwrap();
        assert_eq!(mode(), 0o700);
        rooted
            .finalize_copied_root(Some(0o750), None)
            .await
            .unwrap();
        assert_eq!(mode(), 0o750);
    }

    #[tokio::test]
    async fn copied_root_finalization_refuses_alias_to_held_inode() {
        let fixture = tempfile::tempdir().unwrap();
        let copied = fixture.path().join("copied");
        let moved = fixture.path().join("moved");
        let rooted = copied_binding(fixture.path().to_owned())
            .await
            .prepare_copied_root(false, Some(0o755))
            .await
            .unwrap();
        std::fs::rename(&copied, &moved).unwrap();
        std::os::unix::fs::symlink(&moved, &copied).unwrap();
        let result = rooted.finalize_copied_root(Some(0o755), None).await;
        assert!(matches!(result, Err(RootedFsError::DestinationChanged(_))));
        assert_eq!(
            std::fs::metadata(&moved).unwrap().permissions().mode() & 0o777,
            0o700
        );
    }
}
