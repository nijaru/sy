use crate::fs_util::namespace::{MountCapabilities, MountClass};
use crate::protocol::{WireMountCapabilities, WireMountClass};

impl From<MountCapabilities> for WireMountCapabilities {
    fn from(mount: MountCapabilities) -> Self {
        Self {
            class: match mount.class {
                MountClass::Native => WireMountClass::Native,
                MountClass::Fat32 => WireMountClass::Fat32,
                MountClass::Exfat => WireMountClass::Exfat,
                MountClass::Ntfs3g => WireMountClass::Ntfs3g,
                MountClass::Ntfs3 => WireMountClass::Ntfs3,
                MountClass::Fuse => WireMountClass::Fuse,
                MountClass::Nfs => WireMountClass::Nfs,
                MountClass::Smb => WireMountClass::Smb,
                MountClass::MacFat32 => WireMountClass::MacFat32,
                MountClass::MacExfat => WireMountClass::MacExfat,
                MountClass::MacNtfs => WireMountClass::MacNtfs,
            },
            enforces_private_permissions: mount.enforces_private_permissions,
            provisional_inode_on_write: mount.provisional_inode_on_write,
            supports_old_preserving_exchange: mount.supports_old_preserving_exchange,
            supports_no_replace_or_link: mount.supports_no_replace_or_link,
            deferred_unlink_semantics: mount.deferred_unlink_semantics,
            requires_writeback_before_publish: mount.requires_writeback_before_publish,
            windows_name_rules: mount.windows_name_rules,
            max_file_size: mount.max_file_size,
            mtime_granularity_secs: mount.mtime_granularity_secs,
            mount_id: mount.mount_id,
        }
    }
}

impl From<WireMountCapabilities> for MountCapabilities {
    fn from(mount: WireMountCapabilities) -> Self {
        Self {
            class: match mount.class {
                WireMountClass::Native => MountClass::Native,
                WireMountClass::Fat32 => MountClass::Fat32,
                WireMountClass::Exfat => MountClass::Exfat,
                WireMountClass::Ntfs3g => MountClass::Ntfs3g,
                WireMountClass::Ntfs3 => MountClass::Ntfs3,
                WireMountClass::Fuse => MountClass::Fuse,
                WireMountClass::Nfs => MountClass::Nfs,
                WireMountClass::Smb => MountClass::Smb,
                WireMountClass::MacFat32 => MountClass::MacFat32,
                WireMountClass::MacExfat => MountClass::MacExfat,
                WireMountClass::MacNtfs => MountClass::MacNtfs,
            },
            enforces_private_permissions: mount.enforces_private_permissions,
            provisional_inode_on_write: mount.provisional_inode_on_write,
            supports_old_preserving_exchange: mount.supports_old_preserving_exchange,
            supports_no_replace_or_link: mount.supports_no_replace_or_link,
            deferred_unlink_semantics: mount.deferred_unlink_semantics,
            requires_writeback_before_publish: mount.requires_writeback_before_publish,
            windows_name_rules: mount.windows_name_rules,
            max_file_size: mount.max_file_size,
            mtime_granularity_secs: mount.mtime_granularity_secs,
            mount_id: mount.mount_id,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wire_mount_preserves_every_native_class_and_capability() {
        for code in 0..=10 {
            let class = MountClass::from_code(code).unwrap();
            for permissions in [false, true] {
                let mount = MountCapabilities::new(class, permissions, Some(u64::MAX));
                let wire = WireMountCapabilities::from(mount);
                let record = crate::protocol::WireNamespaceResult::Qualified(
                    crate::protocol::WireNamespaceSemantics {
                        case: crate::protocol::NameFolding::Folded,
                        normalization: crate::protocol::NameFolding::Unspecified,
                    },
                    wire,
                );
                let encoded = record.encode().unwrap();
                let crate::protocol::WireNamespaceResult::Qualified(_, decoded) =
                    crate::protocol::WireNamespaceResult::decode(&encoded).unwrap()
                else {
                    panic!("wrong namespace reply variant");
                };
                let decoded = MountCapabilities::from(decoded);
                assert_eq!(decoded, mount);
                assert_eq!(
                    decoded.mtime_granularity_nanos(),
                    mount.mtime_granularity_nanos()
                );
            }
        }
    }
}
