use std::time::{Duration, Instant};

/// Roughly 30 years from now. Used in place of deadlines that would overflow
/// `Instant`, matching what tokio does for `sleep(Duration::MAX)`.
pub fn far_future() -> Instant {
    Instant::now() + Duration::from_secs(86400 * 365 * 30)
}

/// `t + d`, or [`far_future`] if that overflows `Instant`.
pub fn add_or_far_future(t: Instant, d: Duration) -> Instant {
    t.checked_add(d).unwrap_or_else(far_future)
}

/// Converts nanoseconds to a `Duration`, saturating at `Duration::MAX`.
pub fn nanos_to_duration(nanos: u128) -> Duration {
    const NANOS_PER_SEC: u128 = 1_000_000_000;
    match u64::try_from(nanos / NANOS_PER_SEC) {
        Ok(secs) => Duration::new(secs, (nanos % NANOS_PER_SEC) as u32),
        Err(_) => Duration::MAX,
    }
}

/// For a periodic schedule `start, start + period, start + 2 * period, ...`,
/// returns how many ticks are due at `now` and the first tick after `now`.
///
/// `period` must be non-zero.
pub fn schedule(start: Instant, period: Duration, now: Instant) -> (u64, Instant) {
    if now < start {
        return (0, start);
    }
    let due = (now - start).as_nanos() / period.as_nanos() + 1;
    let next = add_or_far_future(start, nanos_to_duration(due * period.as_nanos()));
    (u64::try_from(due).unwrap_or(u64::MAX), next)
}

#[cfg(unix)]
mod unix {
    use std::io;

    pub trait IsMinusOne {
        fn is_minus_one(&self) -> bool;
    }

    macro_rules! impl_is_minus_one {
        ($($t:ident)*) => ($(impl IsMinusOne for $t {
            fn is_minus_one(&self) -> bool {
                *self == -1
            }
        })*)
    }

    impl_is_minus_one! { i8 i16 i32 i64 isize }

    pub fn cvt<T: IsMinusOne>(t: T) -> io::Result<T> {
        if t.is_minus_one() {
            Err(io::Error::last_os_error())
        } else {
            Ok(t)
        }
    }
}

#[cfg(unix)]
pub use unix::cvt;
