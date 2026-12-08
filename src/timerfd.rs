use std::fs::File;
use std::io::{self, Read};
use std::os::fd::{AsRawFd, FromRawFd};
use std::ptr;
use std::task::{ready, Context, Poll};
use std::time::{Duration, Instant};

use tokio::io::unix::AsyncFd;
use tokio::io::Interest;

use crate::utils::cvt;

fn set_timerfd(fd: libc::c_int, timerspec: &libc::itimerspec) {
    cvt(unsafe {
        libc::timerfd_settime(
            fd,
            libc::TFD_TIMER_ABSTIME,
            ptr::from_ref(timerspec),
            ptr::null_mut(),
        )
    })
    .expect("failed to set up timerfd");
}

fn make_timerfd(timerspec: &libc::itimerspec) -> AsyncFd<File> {
    let fd = cvt(unsafe {
        libc::timerfd_create(
            libc::CLOCK_MONOTONIC,
            libc::TFD_CLOEXEC | libc::TFD_NONBLOCK,
        )
    })
    .expect("failed to create timerfd");

    // Take ownership immediately so the fd is closed if anything below panics.
    // SAFETY: `fd` is a freshly created timerfd that nothing else owns.
    let file = unsafe { File::from_raw_fd(fd) };

    set_timerfd(file.as_raw_fd(), timerspec);

    // `with_interest` is deprecated because `T: AsRawFd` does not promise a stable,
    // owned fd. That is guaranteed for `File`, so it is sound here. The replacement,
    // `register_with_interest`, is newer than our minimum tokio, so keep this.
    #[allow(deprecated)]
    AsyncFd::with_interest(file, Interest::READABLE).unwrap()
}

const NANOS_PER_SEC: libc::c_long = 1_000_000_000;

fn duration_to_timespec(t: Duration) -> libc::timespec {
    libc::timespec {
        tv_sec: t.as_secs().try_into().unwrap_or(libc::time_t::MAX),
        #[expect(clippy::cast_lossless)]
        tv_nsec: t.subsec_nanos() as _,
    }
}

/// Converts `deadline` to an absolute `CLOCK_MONOTONIC` timespec.
///
/// The clock is read after `Instant::now()`, so the result is never earlier than
/// `deadline`. Deadlines in the past are clamped to now, which fires immediately.
fn instant_to_timespec(deadline: Instant) -> libc::timespec {
    let offset = deadline.saturating_duration_since(Instant::now());
    let mut now = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    cvt(unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &raw mut now) })
        .expect("failed to read CLOCK_MONOTONIC");
    let offset = duration_to_timespec(offset);
    let mut sec = now.tv_sec.saturating_add(offset.tv_sec);
    let mut nsec = now.tv_nsec + offset.tv_nsec;
    if nsec >= NANOS_PER_SEC {
        nsec -= NANOS_PER_SEC;
        sec = sec.saturating_add(1);
    }
    libc::timespec {
        tv_sec: sec,
        tv_nsec: nsec,
    }
}

fn make_timerspec(deadline: Instant, interval: Option<Duration>) -> libc::itimerspec {
    libc::itimerspec {
        it_value: instant_to_timespec(deadline),
        it_interval: duration_to_timespec(interval.unwrap_or_default()),
    }
}

pub struct Timer(AsyncFd<File>);

impl Timer {
    pub fn new(deadline: Instant, interval: Option<Duration>) -> Timer {
        Timer(make_timerfd(&make_timerspec(deadline, interval)))
    }

    pub fn reset(&mut self, deadline: Instant, interval: Option<Duration>) {
        set_timerfd(self.0.as_raw_fd(), &make_timerspec(deadline, interval));
    }

    pub fn poll_expired(&mut self, cx: &mut Context<'_>) -> Poll<u64> {
        loop {
            let mut guard = ready!(self.0.poll_read_ready(cx)).expect("failed to poll timerfd");
            let mut buf = [0u8; 8];
            match guard.get_inner().read(&mut buf) {
                Ok(size) => {
                    assert_eq!(size, 8);
                    // The read drained the counter. Clearing is safe against a
                    // concurrent expiration: tokio only clears readiness that has
                    // not been updated since this guard was obtained.
                    guard.clear_ready();
                    return Poll::Ready(u64::from_ne_bytes(buf));
                }
                // The readiness was stale (e.g. the timer was reset after it fired).
                // Clear it and poll again so that the waker gets registered.
                Err(ref e) if e.kind() == io::ErrorKind::WouldBlock => guard.clear_ready(),
                Err(e) => panic!("failed to read from timerfd: {e:?}"),
            }
        }
    }
}
