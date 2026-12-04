//! Separate clocks for read/admission and actual transport writes. A receiver
//! waiting for the next frame can depend on local work in either direction, but
//! an incomplete frame must make progress on the read itself.

use std::collections::BTreeMap;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::sync::watch;
use tokio::time::Instant;

#[derive(Clone, Copy)]
pub(super) enum Phase {
    Boundary,
    Reading,
    Admission,
    Control,
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Direction {
    Inbound,
    Outbound,
}

impl Phase {
    fn depends_on(self, direction: Direction) -> bool {
        match self {
            Self::Boundary => true,
            Self::Reading => false,
            Self::Admission => direction == Direction::Inbound,
            Self::Control => direction == Direction::Outbound,
        }
    }
}

fn deadline(start: Instant, duration: Duration) -> Instant {
    start
        .checked_add(duration)
        .unwrap_or_else(|| start + Duration::from_secs(u64::from(u32::MAX)))
}

struct Pause {
    until: Instant,
    remaining: Duration,
}

struct ReadClock {
    phase: Phase,
    boundary_expected: bool,
    expires: Instant,
    // At most one sleeper per retained input frame and one head-of-line writer.
    pacing: BTreeMap<(Instant, Direction), usize>,
    paused: Option<Pause>,
    used_pause: bool,
}

impl ReadClock {
    fn reset(&mut self, now: Instant, timeout: Duration) {
        self.expires = deadline(now, timeout);
        self.used_pause = false;
        self.paused = None;
        self.update(now);
    }

    fn expires(&self) -> Instant {
        self.paused
            .as_ref()
            .map_or(self.expires, |pause| deadline(pause.until, pause.remaining))
    }

    fn deadline(&self) -> Option<Instant> {
        (!matches!(self.phase, Phase::Boundary) || self.boundary_expected).then(|| self.expires())
    }

    fn update(&mut self, now: Instant) {
        let earliest = self
            .pacing
            .keys()
            .find(|(until, direction)| *until > now && self.phase.depends_on(*direction))
            .map(|(until, _)| *until);
        if let Some(pause) = self.paused.take() {
            // Once the first sleeper is due, we expect actual progress. Do
            // not keep postponing expiry on behalf of later reservations.
            if now >= pause.until {
                self.expires = deadline(pause.until, pause.remaining);
                self.used_pause = true;
            } else if let Some(until) = earliest {
                self.paused = Some(Pause { until, ..pause });
            } else {
                self.expires = deadline(now, pause.remaining);
            }
        } else if !self.used_pause && self.expires > now {
            if let Some(until) = earliest {
                self.paused = Some(Pause {
                    until,
                    remaining: self.expires - now,
                });
            }
        }
    }
}

pub(super) struct Idle {
    timeout: Duration,
    read: watch::Sender<ReadClock>,
    write: watch::Sender<Instant>,
}

impl Idle {
    pub(super) fn new(timeout: Duration) -> Arc<Self> {
        let expires = deadline(Instant::now(), timeout);
        Arc::new(Self {
            timeout,
            read: watch::Sender::new(ReadClock {
                phase: Phase::Boundary,
                boundary_expected: false,
                expires,
                pacing: BTreeMap::new(),
                paused: None,
                used_pause: false,
            }),
            write: watch::Sender::new(expires),
        })
    }

    pub(super) fn expect_boundary_read(&self, expected: bool) {
        self.read.send_if_modified(|clock| {
            if clock.boundary_expected == expected {
                return false;
            }
            clock.boundary_expected = expected;
            if matches!(clock.phase, Phase::Boundary) {
                clock.reset(Instant::now(), self.timeout);
                return true;
            }
            false
        });
    }

    pub(super) fn phase(&self, phase: Phase) {
        self.read.send_modify(|clock| {
            clock.phase = phase;
            clock.reset(Instant::now(), self.timeout);
        });
    }

    pub(super) fn finish_admission(&self) {
        self.read.send_if_modified(|clock| {
            // The next header can already be partially read while the older
            // frame waits for admission. Keep its in-frame deadline in that case.
            if !matches!(clock.phase, Phase::Admission) {
                return false;
            }
            clock.phase = Phase::Boundary;
            clock.reset(Instant::now(), self.timeout);
            true
        });
    }

    pub(super) fn progress(&self, direction: Direction) {
        self.read.send_if_modified(|clock| {
            if !clock.phase.depends_on(direction) {
                return false;
            }
            clock.reset(Instant::now(), self.timeout);
            true
        });
    }

    pub(super) fn arm_write(&self) {
        self.write
            .send_replace(deadline(Instant::now(), self.timeout));
    }

    pub(super) fn pace(self: &Arc<Self>, direction: Direction, until: Instant) -> Pacing {
        let key = (until, direction);
        self.read.send_if_modified(|clock| {
            let old = clock.expires();
            *clock.pacing.entry(key).or_default() += 1;
            clock.update(Instant::now());
            clock.expires() != old
        });
        Pacing {
            idle: Arc::clone(self),
            key,
        }
    }

    pub(super) async fn read_expired(idle: Option<&Self>) {
        match idle {
            Some(idle) => expired(idle.read.subscribe(), ReadClock::deadline, wait_until).await,
            None => std::future::pending().await,
        }
    }

    pub(super) async fn write_expired(idle: Option<&Self>) {
        match idle {
            Some(idle) => expired(idle.write.subscribe(), |at| Some(*at), wait_until).await,
            None => std::future::pending().await,
        }
    }
}

async fn wait_until(at: Option<Instant>) {
    match at {
        Some(at) => tokio::time::sleep_until(at).await,
        None => std::future::pending().await,
    }
}

async fn expired<T, F: std::future::Future<Output = ()>>(
    mut state: watch::Receiver<T>,
    at: impl Fn(&T) -> Option<Instant>,
    mut sleep_until: impl FnMut(Option<Instant>) -> F,
) {
    loop {
        let expires = at(&state.borrow_and_update());
        tokio::select! {
            biased;
            result = state.changed() => if result.is_err() { return },
            () = sleep_until(expires) => {
                // Progress on another worker can land after changed() was
                // polled but before this timer wins.
                if at(&state.borrow()).is_some_and(|at| at <= Instant::now()) {
                    return;
                }
            }
        }
    }
}

pub(in crate::remote) struct Pacing {
    idle: Arc<Idle>,
    key: (Instant, Direction),
}

impl Drop for Pacing {
    fn drop(&mut self) {
        self.idle.read.send_if_modified(|clock| {
            let old = clock.expires();
            let count = clock
                .pacing
                .get_mut(&self.key)
                .expect("registered pacing guard");
            *count -= 1;
            if *count == 0 {
                clock.pacing.remove(&self.key);
            }
            clock.update(Instant::now());
            clock.expires() != old
        });
    }
}

pub(super) struct Transport<T> {
    pub(super) io: T,
    pub(super) idle: Option<Arc<Idle>>,
}

impl<T: AsyncRead + Unpin> AsyncRead for Transport<T> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        let before = buf.filled().len();
        let result = Pin::new(&mut self.io).poll_read(cx, buf);
        if buf.filled().len() > before {
            if let Some(idle) = &self.idle {
                idle.phase(Phase::Reading);
            }
        }
        result
    }
}

impl<T: AsyncWrite + Unpin> AsyncWrite for Transport<T> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        let result = Pin::new(&mut self.io).poll_write(cx, buf);
        if matches!(result, Poll::Ready(Ok(n)) if n > 0) {
            if let Some(idle) = &self.idle {
                idle.arm_write();
                idle.progress(Direction::Outbound);
            }
        }
        result
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        let result = Pin::new(&mut self.io).poll_flush(cx);
        if matches!(result, Poll::Ready(Ok(()))) {
            if let Some(idle) = &self.idle {
                idle.progress(Direction::Outbound);
            }
        }
        result
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.io).poll_shutdown(cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn progress_after_polling_the_watch_supersedes_the_old_timer() {
        let old = Instant::now();
        let extended = old + Duration::from_secs(60);
        let (tx, rx) = watch::channel(old);
        let expiry = expired(
            rx,
            |at| Some(*at),
            |deadline| {
                let tx = &tx;
                std::future::poll_fn(move |_| {
                    if deadline == Some(old) {
                        // Invoke this only when the timer is polled, not when it
                        // is constructed, to put progress between select arms.
                        tx.send_replace(extended);
                        Poll::Ready(())
                    } else if deadline == Some(extended) {
                        Poll::Pending
                    } else {
                        assert!(deadline.unwrap() < old);
                        Poll::Ready(())
                    }
                })
            },
        );
        let mut expiry = std::pin::pin!(expiry);
        assert!(futures::poll!(&mut expiry).is_pending());
        tx.send_replace(old - Duration::from_secs(1));
        expiry.await;
    }

    #[test]
    fn a_matured_reservation_does_not_grant_a_second_pause_without_progress() {
        let start = Instant::now();
        let at = |secs| start + Duration::from_secs(secs);
        let mut clock = ReadClock {
            phase: Phase::Admission,
            boundary_expected: false,
            expires: at(2),
            pacing: BTreeMap::from([
                ((at(3), Direction::Outbound), 1),
                ((at(5), Direction::Inbound), 1),
                ((at(12), Direction::Inbound), 1),
            ]),
            paused: None,
            used_pause: false,
        };
        clock.update(at(0));
        assert_eq!(clock.expires(), at(7));
        clock.pacing.remove(&(at(5), Direction::Inbound));
        clock.update(at(5));
        clock.update(at(6));
        assert_eq!(clock.expires(), at(7));
        clock.reset(at(6), Duration::from_secs(2));
        assert_eq!(clock.expires(), at(14));
    }

    #[test]
    fn cancellation_restores_the_remaining_budget_and_partial_reads_are_not_paused() {
        let start = Instant::now();
        let at = |secs| start + Duration::from_secs(secs);
        let mut clock = ReadClock {
            phase: Phase::Boundary,
            boundary_expected: true,
            expires: at(2),
            pacing: BTreeMap::from([((at(9), Direction::Outbound), 1)]),
            paused: None,
            used_pause: false,
        };
        clock.update(at(1));
        assert_eq!(clock.expires(), at(10));
        clock.pacing.clear();
        clock.update(at(3));
        assert_eq!(clock.expires(), at(4));
        clock.pacing.insert((at(9), Direction::Inbound), 1);
        clock.phase = Phase::Reading;
        clock.reset(at(3), Duration::from_secs(2));
        assert_eq!(clock.expires(), at(5));
    }
}
