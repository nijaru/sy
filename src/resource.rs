//! Resource and formatting utilities.

#[cfg(target_os = "linux")]
mod linux;

#[derive(Default)]
struct Limits {
    memory: Option<u64>,
    memory_high: Option<u64>,
    tasks: Option<u64>,
    descriptor_limited: bool,
}

/// Select an admission profile once, before starting the CLI or SSH agent.
/// It is not a memory quota: allocator overhead, cache and other processes in
/// a shared hierarchy are outside the application's control.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProcessProfile {
    Normal,
    Constrained,
}

impl ProcessProfile {
    pub fn current() -> Self {
        static PROFILE: std::sync::OnceLock<ProcessProfile> = std::sync::OnceLock::new();
        *PROFILE.get_or_init(|| {
            #[cfg(target_os = "linux")]
            let limits = linux::limits();
            #[cfg(not(target_os = "linux"))]
            let limits = Limits::default();
            Self::from_limits(Limits {
                descriptor_limited: descriptors_are_limited(),
                ..limits
            })
        })
    }

    fn from_limits(limits: Limits) -> Self {
        if [limits.memory, limits.memory_high]
            .into_iter()
            .flatten()
            .any(|limit| limit <= 64 * MB)
            || limits.tasks.is_some_and(|limit| limit <= 32)
            || limits.descriptor_limited
        {
            Self::Constrained
        } else {
            Self::Normal
        }
    }

    pub fn worker_threads(self, available: usize) -> usize {
        match self {
            Self::Normal => available.clamp(1, 8),
            Self::Constrained => 1,
        }
    }

    pub fn file_window(self, requested: usize) -> usize {
        match self {
            Self::Normal => requested,
            Self::Constrained => requested.min(1),
        }
    }
}

fn descriptors_are_limited() -> bool {
    #[cfg(unix)]
    {
        // Four native copy workers can hold 32 ancestor pins each, before
        // counting roots, scratch journals and open source/destination files.
        // Use constant-descriptor traversal under small soft limits.
        let mut limit = std::mem::MaybeUninit::<libc::rlimit>::uninit();
        // SAFETY: getrlimit writes a complete rlimit into this live output
        // buffer on success; failure leaves it unread.
        unsafe {
            libc::getrlimit(libc::RLIMIT_NOFILE, limit.as_mut_ptr()) == 0
                && limit.assume_init().rlim_cur < 256
        }
    }
    #[cfg(not(unix))]
    false
}

const KB: u64 = 1024;
const MB: u64 = 1024 * KB;
const GB: u64 = 1024 * MB;
const TB: u64 = 1024 * GB;

/// Format bytes as human-readable string (e.g., "1.50 MB")
pub fn format_bytes(bytes: u64) -> String {
    if bytes >= TB {
        format!("{:.2} TB", bytes as f64 / TB as f64)
    } else if bytes >= GB {
        format!("{:.2} GB", bytes as f64 / GB as f64)
    } else if bytes >= MB {
        format!("{:.2} MB", bytes as f64 / MB as f64)
    } else if bytes >= KB {
        format!("{:.2} KB", bytes as f64 / KB as f64)
    } else {
        format!("{} B", bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selects_a_compact_profile_from_each_kind_of_limit() {
        for limits in [
            Limits {
                memory: Some(64 * MB),
                ..Limits::default()
            },
            Limits {
                memory_high: Some(48 * MB),
                ..Limits::default()
            },
            Limits {
                tasks: Some(24),
                ..Limits::default()
            },
            Limits {
                descriptor_limited: true,
                ..Limits::default()
            },
        ] {
            let profile = ProcessProfile::from_limits(limits);
            assert_eq!(profile, ProcessProfile::Constrained);
            assert_eq!(profile.worker_threads(128), 1);
            assert_eq!(profile.file_window(64), 1);
            assert_eq!(profile.file_window(0), 0);
        }
        let profile = ProcessProfile::from_limits(Limits::default());
        assert_eq!(profile, ProcessProfile::Normal);
        assert_eq!(profile.worker_threads(128), 8);
        assert_eq!(profile.worker_threads(2), 2);
        assert_eq!(profile.file_window(64), 64);
    }

    #[test]
    fn test_format_bytes() {
        assert_eq!(format_bytes(512), "512 B");
        assert_eq!(format_bytes(1024), "1.00 KB");
        assert_eq!(format_bytes(1536), "1.50 KB");
        assert_eq!(format_bytes(1024 * 1024), "1.00 MB");
        assert_eq!(format_bytes(1024 * 1024 * 1024), "1.00 GB");
        assert_eq!(format_bytes(1024 * 1024 * 1024 * 1024), "1.00 TB");
    }
}
