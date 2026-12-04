//! Session-local accounting for simultaneously live remote transcripts.

use std::io;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

const SESSION_SCRATCH_BYTES: u64 = 8 * 1024 * 1024 * 1024;

pub(super) struct ScratchQuota {
    used: AtomicU64,
    limit: u64,
}

impl Default for ScratchQuota {
    fn default() -> Self {
        Self {
            used: AtomicU64::new(0),
            limit: SESSION_SCRATCH_BYTES,
        }
    }
}

pub(super) struct ScratchReservation {
    quota: Arc<ScratchQuota>,
    held: u64,
}

impl ScratchQuota {
    pub(super) fn reserve(self: &Arc<Self>) -> ScratchReservation {
        ScratchReservation {
            quota: Arc::clone(self),
            held: 0,
        }
    }
}

impl ScratchReservation {
    pub(super) fn grow(&mut self, bytes: u64) -> io::Result<()> {
        self.quota
            .used
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |used| {
                used.checked_add(bytes)
                    .filter(|total| *total <= self.quota.limit)
            })
            .map_err(|_| io::Error::other("remote session scratch quota exceeded"))?;
        self.held += bytes;
        Ok(())
    }
}

impl Drop for ScratchReservation {
    fn drop(&mut self) {
        self.quota.used.fetch_sub(self.held, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn concurrent_spools_share_quota_until_their_owners_drop() {
        let quota = Arc::new(ScratchQuota {
            limit: 10,
            ..ScratchQuota::default()
        });
        let mut first = quota.reserve();
        let mut second = quota.reserve();
        first.grow(7).unwrap();
        assert!(second.grow(4).is_err());
        second.grow(3).unwrap();
        drop(first);
        second.grow(7).unwrap();
    }
}
