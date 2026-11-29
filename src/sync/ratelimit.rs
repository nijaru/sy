use std::io;
use std::num::NonZeroU64;
use std::sync::{Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

const BURST: Duration = Duration::from_secs(1);

/// One byte budget for all streams in a transfer direction. Reservations are
/// charged before waiting, and a cancelled reservation is never reused.
#[derive(Debug)]
pub struct RateLimiter {
    rate: NonZeroU64,
    started: Instant,
    schedule: Mutex<Schedule>,
    cancelled: tokio::sync::Notify,
    blocking_cancelled: Condvar,
}

#[derive(Debug, Default)]
struct Schedule {
    // Virtual time at which all reserved bytes (including the burst) are paid
    // for. A chunk may proceed up to one second before that point.
    paid_through: Duration,
    closed: bool,
}

impl Schedule {
    fn reserve(&mut self, now: Duration, cost: Duration) -> io::Result<Duration> {
        if self.closed {
            return Err(cancelled());
        }
        if cost.is_zero() {
            return Ok(Duration::ZERO);
        }
        self.paid_through = self
            .paid_through
            .max(now)
            .checked_add(cost)
            .ok_or_else(|| io::Error::other("bandwidth reservation exceeds timer range"))?;
        Ok(self.paid_through.saturating_sub(BURST).saturating_sub(now))
    }
}

fn cancelled() -> io::Error {
    io::Error::new(io::ErrorKind::Interrupted, "bandwidth pacing cancelled")
}

fn poisoned() -> io::Error {
    io::Error::other("rate limiter poisoned")
}

impl RateLimiter {
    pub fn new(rate: NonZeroU64) -> Self {
        Self {
            rate,
            started: Instant::now(),
            schedule: Mutex::new(Schedule::default()),
            cancelled: tokio::sync::Notify::new(),
            blocking_cancelled: Condvar::new(),
        }
    }

    fn lock(&self) -> io::Result<MutexGuard<'_, Schedule>> {
        self.schedule.lock().map_err(|_| poisoned())
    }

    fn cost(&self, bytes: u64) -> Duration {
        let rate = self.rate.get();
        let whole_seconds = bytes / rate;
        let fractional_nanos =
            (u128::from(bytes % rate) * 1_000_000_000).div_ceil(u128::from(rate));
        // The fractional ceiling is at most one second. It is zero when the
        // integer part could already be u64::MAX (rate == 1).
        Duration::new(whole_seconds, fractional_nanos as u32)
    }

    pub(crate) async fn pace(&self, bytes: u64) -> io::Result<()> {
        self.pace_with_wait(bytes, |_| ()).await
    }

    pub(crate) async fn pace_with_wait<G>(
        &self,
        bytes: u64,
        on_wait: impl FnOnce(tokio::time::Instant) -> G,
    ) -> io::Result<()> {
        // Register before reserving so close cannot slip between the closed
        // check and the wait. notify_waiters observes unpolled Notified futures.
        let cancelled_wait = self.cancelled.notified();
        let delay = self
            .lock()?
            .reserve(self.started.elapsed(), self.cost(bytes))?;
        if delay.is_zero() {
            return Ok(());
        }
        let until = tokio::time::Instant::now()
            .checked_add(delay)
            .ok_or_else(|| io::Error::other("bandwidth reservation exceeds timer range"))?;
        let _waiting = on_wait(until);
        tokio::select! {
            biased;
            () = cancelled_wait => Err(cancelled()),
            () = tokio::time::sleep_until(until) => Ok(()),
        }
    }

    #[cfg(unix)]
    pub(crate) fn pace_blocking(&self, bytes: u64) -> io::Result<()> {
        let mut schedule = self.lock()?;
        let delay = schedule.reserve(self.started.elapsed(), self.cost(bytes))?;
        if delay.is_zero() {
            return Ok(());
        }
        let (schedule, _) = self
            .blocking_cancelled
            .wait_timeout_while(schedule, delay, |schedule| !schedule.closed)
            .map_err(|_| poisoned())?;
        if schedule.closed {
            return Err(cancelled());
        }
        Ok(())
    }

    pub(crate) fn close(&self) {
        if let Ok(mut schedule) = self.lock() {
            schedule.closed = true;
        }
        self.cancelled.notify_waiters();
        self.blocking_cancelled.notify_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reservations_share_one_burst_and_charge_outstanding_debt() {
        let mut schedule = Schedule::default();
        let reserve = |s: &mut Schedule, now, cost| {
            s.reserve(Duration::from_millis(now), Duration::from_millis(cost))
                .unwrap()
        };
        assert_eq!(reserve(&mut schedule, 0, 1000), Duration::ZERO);
        assert_eq!(reserve(&mut schedule, 0, 1000), Duration::from_secs(1));
        assert_eq!(reserve(&mut schedule, 0, 1000), Duration::from_secs(2));
        // Waking the first waiter has not regenerated the second's tokens.
        assert_eq!(
            reserve(&mut schedule, 1000, 500),
            Duration::from_millis(1500)
        );
        assert_eq!(reserve(&mut schedule, 1000, 0), Duration::ZERO);
        // Long idle periods restore one burst, not unlimited credit.
        assert_eq!(
            reserve(&mut schedule, 10000, 1500),
            Duration::from_millis(500)
        );
        assert_eq!(
            reserve(&mut schedule, 10500, 500),
            Duration::from_millis(500)
        );
    }

    #[test]
    fn rounds_fractional_cost_up_without_overflow() {
        let limiter = RateLimiter::new(NonZeroU64::new(3).unwrap());
        assert_eq!(limiter.cost(5), Duration::from_nanos(1_666_666_667));
        let limiter = RateLimiter::new(NonZeroU64::MIN);
        assert_eq!(limiter.cost(u64::MAX), Duration::from_secs(u64::MAX));
        let limiter = RateLimiter::new(NonZeroU64::MAX);
        assert_eq!(limiter.cost(u64::MAX - 1), BURST);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn close_wakes_admitted_async_and_blocking_waiters() {
        use std::sync::Arc;
        let limiter = Arc::new(RateLimiter::new(NonZeroU64::MIN));
        let task = |limiter: Arc<RateLimiter>| async move { limiter.pace(60).await };
        let async_waiter = tokio::spawn(task(Arc::clone(&limiter)));
        let blocking_waiter = {
            let limiter = Arc::clone(&limiter);
            tokio::task::spawn_blocking(move || limiter.pace_blocking(60))
        };
        let both_waiting = async {
            while limiter.lock().unwrap().paid_through < Duration::from_secs(120) {
                tokio::task::yield_now().await;
            }
        };
        let waiting = tokio::time::timeout(Duration::from_secs(3), both_waiting).await;
        limiter.close();
        waiting.unwrap();
        let (a, b) = tokio::time::timeout(Duration::from_secs(3), async {
            tokio::join!(async_waiter, blocking_waiter)
        })
        .await
        .expect("closing must interrupt both waits");
        for result in [a.unwrap(), b.unwrap(), limiter.pace(1).await] {
            assert_eq!(result.unwrap_err().kind(), io::ErrorKind::Interrupted);
        }
    }
}
