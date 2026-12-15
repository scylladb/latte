//! The timer of the rate limiter.
//!
//! `tokio::time::sleep` wakes up only on 1 ms ticks, so with `--rate` each worker sent the requests
//! of a whole millisecond in one burst, and up to 1 ms late. The latency of a request is measured
//! from its scheduled time, so that delay of latte itself was added to every reported latency.
//!
//! On Linux the timer is a `timerfd`, which wakes up within microseconds, through the tokio I/O
//! driver. Other systems, and Linux when a `timerfd` can't be created, use `tokio::time::sleep`.

use std::future::Future;
use std::pin::Pin;
use std::sync::Once;
use std::task::{Context, Poll};
use std::time::Instant;

pub(crate) struct PacingTimer {
    inner: Inner,
    /// The deadline the timer is armed for, so polling again for it doesn't re-arm the timer.
    armed: Option<Instant>,
}

enum Inner {
    #[cfg(target_os = "linux")]
    TimerFd(linux::TimerFd),
    Tokio(Pin<Box<tokio::time::Sleep>>),
}

impl PacingTimer {
    /// Must be called within a tokio runtime with the I/O and time drivers enabled.
    pub(crate) fn new() -> Self {
        #[cfg(target_os = "linux")]
        match linux::TimerFd::new() {
            Ok(timer) => {
                return Self {
                    inner: Inner::TimerFd(timer),
                    armed: None,
                }
            }
            Err(e) => warn_fallback(&e),
        }
        Self::tokio()
    }

    fn tokio() -> Self {
        Self {
            inner: Inner::Tokio(Box::pin(tokio::time::sleep_until(
                tokio::time::Instant::now(),
            ))),
            armed: None,
        }
    }

    #[cfg(test)]
    pub(crate) fn is_precise(&self) -> bool {
        !matches!(self.inner, Inner::Tokio(_))
    }

    /// Arms the timer for `deadline` and polls it.
    /// Returns `Ready` once the deadline has passed; spurious early wake-ups are possible,
    /// so the caller must check the time itself.
    pub(crate) fn poll_until(&mut self, deadline: Instant, cx: &mut Context<'_>) -> Poll<()> {
        if self.armed != Some(deadline) {
            self.arm(deadline);
        }
        let result = match &mut self.inner {
            #[cfg(target_os = "linux")]
            Inner::TimerFd(timer) => timer.poll_expired(cx),
            Inner::Tokio(sleep) => {
                return sleep.as_mut().poll(cx).map(|()| self.armed = None);
            }
        };
        match result {
            Poll::Pending => Poll::Pending,
            Poll::Ready(Ok(())) => {
                self.armed = None;
                Poll::Ready(())
            }
            Poll::Ready(Err(e)) => {
                warn_fallback(&e);
                *self = Self::tokio();
                self.poll_until(deadline, cx)
            }
        }
    }

    fn arm(&mut self, deadline: Instant) {
        self.armed = Some(deadline);
        match &mut self.inner {
            #[cfg(target_os = "linux")]
            Inner::TimerFd(timer) => {
                if let Err(e) = timer.arm(deadline) {
                    warn_fallback(&e);
                    *self = Self::tokio();
                    self.arm(deadline);
                }
            }
            Inner::Tokio(sleep) => sleep
                .as_mut()
                .reset(tokio::time::Instant::from_std(deadline)),
        }
    }
}

fn warn_fallback(e: &std::io::Error) {
    static WARNED: Once = Once::new();
    WARNED.call_once(|| {
        tracing::warn!(
            "precise rate limiter timer is not available ({e}), using tokio's 1 ms timer: \
             with --rate, the reported latencies include up to 1 ms of latte's own delay"
        )
    });
}

#[cfg(target_os = "linux")]
mod linux {
    use std::io;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::task::{ready, Context, Poll};
    use std::time::{Duration, Instant};
    use tokio::io::unix::AsyncFd;
    use tokio::io::Interest;

    pub(super) struct TimerFd(AsyncFd<OwnedFd>);

    impl TimerFd {
        pub(super) fn new() -> io::Result<Self> {
            // SAFETY: plain syscall, the result is checked
            let fd = unsafe {
                libc::timerfd_create(
                    libc::CLOCK_MONOTONIC,
                    libc::TFD_NONBLOCK | libc::TFD_CLOEXEC,
                )
            };
            if fd < 0 {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: `fd` is a new file descriptor that nothing else owns
            let fd = unsafe { OwnedFd::from_raw_fd(fd) };
            // SAFETY: the OwnedFd keeps the fd open, and the same, until the AsyncFd drops it
            Ok(Self(unsafe {
                AsyncFd::register_with_interest(fd, Interest::READABLE)
            }?))
        }

        /// Arms the timer to expire once at `deadline`, or as soon as possible if it has passed.
        /// Setting the timer resets its expiration count, so an old expiration isn't read later.
        pub(super) fn arm(&mut self, deadline: Instant) -> io::Result<()> {
            // NOTE: a zero 'it_value' disarms the timer, so a passed deadline is 1 ns away
            let delay = deadline
                .saturating_duration_since(Instant::now())
                .max(Duration::from_nanos(1));
            let spec = libc::itimerspec {
                it_interval: libc::timespec {
                    tv_sec: 0,
                    tv_nsec: 0,
                },
                it_value: libc::timespec {
                    tv_sec: delay.as_secs().try_into().unwrap_or(libc::time_t::MAX),
                    tv_nsec: delay.subsec_nanos().into(),
                },
            };
            // SAFETY: the fd is a valid timerfd and 'spec' outlives the call
            let rc = unsafe {
                libc::timerfd_settime(self.0.as_raw_fd(), 0, &spec, std::ptr::null_mut())
            };
            if rc < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        }

        /// `Ready(Ok)` once the armed timer has expired.
        pub(super) fn poll_expired(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            loop {
                let mut guard = ready!(self.0.poll_read_ready(cx))?;
                let mut expirations = 0u64;
                // SAFETY: reads 8 bytes into a u64 that outlives the call
                let rc = unsafe {
                    libc::read(
                        guard.get_inner().as_raw_fd(),
                        (&mut expirations as *mut u64).cast(),
                        size_of::<u64>(),
                    )
                };
                if rc >= 0 {
                    // The read drained the expiration count, so the fd isn't readable anymore
                    guard.clear_ready();
                    return Poll::Ready(Ok(()));
                }
                let e = io::Error::last_os_error();
                if e.kind() != io::ErrorKind::WouldBlock {
                    return Poll::Ready(Err(e));
                }
                // The readiness was stale: the timer was re-armed after it expired.
                // Clearing it makes the next poll register the waker.
                guard.clear_ready();
            }
        }
    }
}

#[cfg(test)]
mod test {
    use super::PacingTimer;
    use std::future::poll_fn;
    use std::task::Poll;
    use std::time::{Duration, Instant};

    async fn wait(timer: &mut PacingTimer, deadline: Instant) {
        poll_fn(|cx| timer.poll_until(deadline, cx)).await
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn uses_timerfd_on_linux() {
        assert!(PacingTimer::new().is_precise());
    }

    #[tokio::test]
    async fn passed_deadline_is_ready_at_once() {
        let mut timer = PacingTimer::new();
        let start = Instant::now();
        tokio::time::timeout(Duration::from_millis(100), wait(&mut timer, start))
            .await
            .expect("a passed deadline must not wait");
    }

    #[tokio::test]
    async fn waits_until_deadline() {
        let mut timer = PacingTimer::new();
        for delay_us in [50, 300, 1500] {
            let deadline = Instant::now() + Duration::from_micros(delay_us);
            wait(&mut timer, deadline).await;
            assert!(
                Instant::now() >= deadline,
                "woke up before the {delay_us} µs deadline"
            );
        }
    }

    /// Re-arming for a new deadline before the old one expires must wait for the new one,
    /// and an expiration of the old deadline must not wake the new wait early.
    #[tokio::test]
    async fn rearming_replaces_the_deadline() {
        let mut timer = PacingTimer::new();
        let first = Instant::now() + Duration::from_millis(1);
        let pending = poll_fn(|cx| Poll::Ready(timer.poll_until(first, cx))).await;
        assert!(pending.is_pending());
        // Let the first deadline expire unread, then wait for a later one
        std::thread::sleep(Duration::from_millis(2));
        let second = Instant::now() + Duration::from_millis(3);
        wait(&mut timer, second).await;
        assert!(
            Instant::now() >= second,
            "a stale expiration woke up the new wait"
        );
    }

    /// Not a check: prints how late each timer wakes up, and its CPU cost per wake-up,
    /// for the numbers in the change. Run with:
    /// cargo test --release --bin latte timer::test::compare_timers -- --ignored --nocapture
    #[cfg(target_os = "linux")]
    #[ignore]
    #[tokio::test]
    async fn compare_timers() {
        fn thread_cpu_time() -> Duration {
            let mut ts = libc::timespec {
                tv_sec: 0,
                tv_nsec: 0,
            };
            // SAFETY: writes into 'ts', which outlives the call
            assert_eq!(
                unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut ts) },
                0
            );
            Duration::new(ts.tv_sec as u64, ts.tv_nsec as u32)
        }

        let period = Duration::from_micros(200);
        let waits = 5000;
        for (name, mut timer) in [
            ("timerfd", PacingTimer::new()),
            ("tokio", PacingTimer::tokio()),
        ] {
            let mut late = Vec::with_capacity(waits);
            let cpu_start = thread_cpu_time();
            let mut deadline = Instant::now();
            for _ in 0..waits {
                deadline += period;
                wait(&mut timer, deadline).await;
                late.push(Instant::now() - deadline);
            }
            let cpu = thread_cpu_time() - cpu_start;
            late.sort();
            let pct = |p: usize| late[late.len() * p / 100];
            println!(
                "{name:8} late by: p50 {:?}, p90 {:?}, p99 {:?}; CPU per wake-up {:?}",
                pct(50),
                pct(90),
                pct(99),
                cpu / waits as u32
            );
        }
    }
}
