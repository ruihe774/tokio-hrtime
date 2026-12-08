use std::fs::File;
use std::os::fd::{AsRawFd, FromRawFd};
use std::ptr;
use std::task::{ready, Context, Poll};
use std::time::{Duration, Instant};

use tokio::io::unix::AsyncFd;
use tokio::io::Interest;

use crate::utils::{cvt, schedule};

const TIMER_ID: usize = 1;

/// Converts to the platform's `kevent::data` type (which differs between BSDs),
/// saturating at its maximum.
trait SaturateFrom: Sized {
    fn saturate_from(v: u128) -> Self;
}

macro_rules! impl_saturate_from {
    ($($t:ident)*) => ($(impl SaturateFrom for $t {
        fn saturate_from(v: u128) -> Self {
            $t::try_from(v).unwrap_or($t::MAX)
        }
    })*)
}

impl_saturate_from! { i64 isize }

/// Builds a `kevent` for our timer. A macro rather than a function so that the
/// field types, which differ between BSDs, are inferred.
macro_rules! timer_event {
    ($flags:expr, $fflags:expr, $data:expr $(,)?) => {{
        // SAFETY: `kevent` is a plain C struct for which all-zero is valid.
        let mut ev: libc::kevent = unsafe { std::mem::zeroed() };
        ev.ident = TIMER_ID as _;
        ev.filter = libc::EVFILT_TIMER;
        ev.flags = $flags;
        ev.fflags = $fflags;
        ev.data = SaturateFrom::saturate_from($data);
        ev
    }};
}

/// Removes the timer and any of its pending events. Errors (e.g. `ENOENT`
/// when there is no timer yet or a one-shot timer has already fired) are ignored.
fn delete_timer(kq: libc::c_int) {
    let changelist = [timer_event!(libc::EV_DELETE, 0, 0)];
    let _ = unsafe { libc::kevent(kq, changelist.as_ptr(), 1, ptr::null_mut(), 0, ptr::null()) };
}

fn add_timer(kq: libc::c_int, ev: &libc::kevent) {
    cvt(unsafe { libc::kevent(kq, ptr::from_ref(ev), 1, ptr::null_mut(), 0, ptr::null()) })
        .expect("failed to add timer to kqueue");
}

cfg_if::cfg_if! {
    if #[cfg(target_vendor = "apple")] {
        #[expect(deprecated)]
        fn timebase() -> (u128, u128) {
            static TIMEBASE: std::sync::OnceLock<(u128, u128)> = std::sync::OnceLock::new();
            *TIMEBASE.get_or_init(|| {
                let mut ti = std::mem::MaybeUninit::<libc::mach_timebase_info>::uninit();
                assert_eq!(unsafe { libc::mach_timebase_info(ti.as_mut_ptr()) }, 0);
                let ti = unsafe { ti.assume_init() };
                (u128::from(ti.numer), u128::from(ti.denom))
            })
        }

        /// Arms a one-shot timer firing at `deadline`, as an absolute
        /// `mach_absolute_time` value. The tick count is rounded up so the timer
        /// never fires before `deadline`.
        #[expect(deprecated)]
        fn arm_timer(kq: libc::c_int, deadline: Instant) {
            let offset = deadline.saturating_duration_since(Instant::now());
            // Read after `Instant::now()` so the result is never early.
            let now = u128::from(unsafe { libc::mach_absolute_time() });
            let (numer, denom) = timebase();
            let ticks = now + (offset.as_nanos() * denom).div_ceil(numer);

            delete_timer(kq);
            add_timer(
                kq,
                &timer_event!(
                    libc::EV_ADD | libc::EV_ONESHOT,
                    libc::NOTE_MACHTIME | libc::NOTE_CRITICAL | libc::NOTE_ABSOLUTE,
                    ticks,
                ),
            );
        }
    } else {
        /// Arms a one-shot timer firing at `deadline`. Deadlines in the past fire
        /// (almost) immediately; a non-positive `data` is rejected with `EINVAL`.
        fn arm_timer(kq: libc::c_int, deadline: Instant) {
            let nanos = deadline.saturating_duration_since(Instant::now()).as_nanos().max(1);

            delete_timer(kq);
            add_timer(
                kq,
                &timer_event!(libc::EV_ADD | libc::EV_ONESHOT, libc::NOTE_NSECONDS, nanos),
            );
        }
    }
}

/// Drains the kqueue without blocking. Returns whether any event was pending.
fn drain_kqueue(kq: libc::c_int) -> bool {
    let mut eventlist = [timer_event!(0, 0, 0)];
    let immediate = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    cvt(unsafe {
        libc::kevent(
            kq,
            ptr::null(),
            0,
            eventlist.as_mut_ptr(),
            1,
            &raw const immediate,
        )
    })
    .expect("failed to wait on kqueue")
        != 0
}

fn create_kqueue() -> AsyncFd<File> {
    let kq = cvt(unsafe { libc::kqueue() }).expect("failed to create kqueue");

    // Take ownership immediately so the fd is closed if anything below panics.
    // SAFETY: `kq` is a freshly created kqueue that nothing else owns.
    let file = unsafe { File::from_raw_fd(kq) };
    cvt(unsafe { libc::fcntl(file.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) }).unwrap();

    // Sound because `File` owns a stable fd; `register_with_interest` is newer than
    // our minimum tokio, so the deprecated constructor is kept.
    #[allow(deprecated)]
    AsyncFd::with_interest(file, Interest::READABLE).unwrap()
}

/// Periodic timers are implemented in software on top of absolute one-shot timers:
/// each time the timer fires, the number of elapsed periods is computed from the
/// clock and the next tick (aligned to the original schedule) is armed. This keeps
/// the schedule drift-free and counts missed ticks even if the task polls late.
pub struct Timer {
    kq: AsyncFd<File>,
    /// The deadline currently armed, or `None` once a one-shot timer has fired.
    deadline: Option<Instant>,
    interval: Option<Duration>,
}

impl Timer {
    pub fn new(deadline: Instant, interval: Option<Duration>) -> Timer {
        let kq = create_kqueue();
        arm_timer(kq.as_raw_fd(), deadline);
        Timer {
            kq,
            deadline: Some(deadline),
            interval,
        }
    }

    pub fn reset(&mut self, deadline: Instant, interval: Option<Duration>) {
        arm_timer(self.kq.as_raw_fd(), deadline);
        self.deadline = Some(deadline);
        self.interval = interval;
    }

    pub fn poll_expired(&mut self, cx: &mut Context<'_>) -> Poll<u64> {
        loop {
            let mut guard = ready!(self.kq.poll_read_ready(cx)).expect("failed to poll kqueue");
            guard.clear_ready();
            if !drain_kqueue(guard.get_inner().as_raw_fd()) {
                // Stale readiness (e.g. the timer was reset after it fired): poll
                // again so that the waker gets registered.
                continue;
            }
            let Some(deadline) = self.deadline else {
                continue;
            };
            let now = Instant::now();
            if now < deadline {
                // Should not happen, but never report an expiration early.
                arm_timer(self.kq.as_raw_fd(), deadline);
                continue;
            }
            return Poll::Ready(match self.interval {
                None => {
                    self.deadline = None;
                    1
                }
                Some(period) => {
                    let (expirations, next) = schedule(deadline, period, now);
                    arm_timer(self.kq.as_raw_fd(), next);
                    self.deadline = Some(next);
                    expirations
                }
            });
        }
    }
}
