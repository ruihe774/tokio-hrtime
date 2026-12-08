//! Hires timers for tokio.
//!
//! This is a drop-in replacement of [`tokio::time`](https://docs.rs/tokio/1.40.0/tokio/time/index.html).
//! The API is a 1:1 replication. Please refer to the doc there.
//!
//! Timers with the highest possible resolution from the operating system
//! are used. The feature `time` of tokio is not used and is not required.
//! Sub-millisecond granularity is achieved with:
//! - `timerfd` in Linux (and Android).
//! - `kqueue` with `EVFILT_TIMER` in *BSD and Apple's Darwin;
//!   specifically, `NOTE_MACHTIME` is used in Darwin to obtain the similar resolution to GCD.
//! - `CreateWaitableTimerEx` with `CREATE_WAITABLE_TIMER_HIGH_RESOLUTION` in Windows.
//!
//! Differences from `tokio::time`:
//! - [`MissedTickBehavior::Delay`] is not implemented;
//!   [`Interval::set_missed_tick_behavior`] panics if it is requested.
//! - Each [`Sleep`], [`Timeout`] and [`Interval`] owns an OS timer object
//!   (a file descriptor on Unix), created when it is constructed.
//! - On Windows, wakers are invoked on a thread-pool wait thread, and dropping
//!   a timer waits for its callback to finish. A waker must therefore not drop
//!   the [`Sleep`], [`Timeout`] or [`Interval`] it was registered with from
//!   inside `wake`, or it will deadlock. Wake the task and let it drop the timer.

#![warn(clippy::pedantic)]
#![warn(clippy::float_arithmetic)]
#![allow(clippy::must_use_candidate)]
#![allow(clippy::missing_panics_doc)]

#[doc(no_inline)]
pub use std::time::{Duration, Instant};

use std::future::{Future, IntoFuture};
use std::pin::Pin;
use std::task::{Context, Poll};

use pin_project_lite::pin_project;

mod utils;
use utils::{add_or_far_future, schedule};

cfg_if::cfg_if! {
    if #[cfg(any(target_os = "linux", target_os = "android"))] {
        mod timerfd;
        use timerfd::Timer;
    } else if #[cfg(any(target_os = "freebsd", target_os = "netbsd", target_os = "openbsd", target_os = "dragonfly", target_vendor = "apple"))] {
        mod kqueue;
        use kqueue::Timer;
    } else if #[cfg(windows)] {
        mod waitable;
        use waitable::Timer;
    } else {
        compile_error!("unsupported platform");
    }
}

#[cfg(not(feature = "rt"))]
fn poll_timer(timer: &mut Timer, cx: &mut Context) -> Poll<u64> {
    timer.poll_expired(cx)
}

#[cfg(feature = "rt")]
fn poll_timer(timer: &mut Timer, cx: &mut Context) -> Poll<u64> {
    std::pin::pin!(tokio::task::unconstrained(std::future::poll_fn(|cx| {
        timer.poll_expired(cx)
    })))
    .poll(cx)
}

#[must_use]
pub struct Sleep {
    timer: Timer,
    deadline: Instant,
    elapsed: bool,
}

pub fn sleep_until(deadline: Instant) -> Sleep {
    Sleep {
        timer: Timer::new(deadline, None),
        deadline,
        elapsed: false,
    }
}

/// Like `tokio::time::sleep`, a `duration` too large to be represented
/// (e.g. `Duration::MAX`) sleeps until roughly 30 years from now.
pub fn sleep(duration: Duration) -> Sleep {
    sleep_until(add_or_far_future(Instant::now(), duration))
}

impl Future for Sleep {
    type Output = ();

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        if self.elapsed {
            return Poll::Ready(());
        }

        self.elapsed = matches!(poll_timer(&mut self.timer, cx), Poll::Ready(_));

        if self.elapsed {
            Poll::Ready(())
        } else {
            Poll::Pending
        }
    }
}

impl Sleep {
    pub fn deadline(&self) -> Instant {
        self.deadline
    }

    pub fn is_elapsed(&self) -> bool {
        self.elapsed
    }

    pub fn reset(&mut self, deadline: Instant) {
        self.timer.reset(deadline, None);
        self.deadline = deadline;
        self.elapsed = false;
    }
}

pub mod error {
    use std::error::Error;
    use std::fmt::{Display, Formatter};

    #[derive(Debug, PartialEq, Eq)]
    pub struct Elapsed(pub(crate) ());

    impl Display for Elapsed {
        fn fmt(&self, fmt: &mut Formatter<'_>) -> std::fmt::Result {
            "deadline has elapsed".fmt(fmt)
        }
    }
    impl Error for Elapsed {}
}

pin_project! {
    #[must_use]
    pub struct Timeout<F> {
        #[pin]
        future: F,
        sleep: Sleep,
    }
}

pub fn timeout_at<F: IntoFuture>(deadline: Instant, future: F) -> Timeout<F::IntoFuture> {
    Timeout {
        future: future.into_future(),
        sleep: sleep_until(deadline),
    }
}

/// Like `tokio::time::timeout`, a `duration` too large to be represented
/// (e.g. `Duration::MAX`) times out roughly 30 years from now.
pub fn timeout<F: IntoFuture>(duration: Duration, future: F) -> Timeout<F::IntoFuture> {
    timeout_at(add_or_far_future(Instant::now(), duration), future)
}

impl<F: Future> Future for Timeout<F> {
    type Output = Result<F::Output, error::Elapsed>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.project();
        // Like tokio, a ready future wins over an elapsed deadline.
        if let Poll::Ready(output) = this.future.poll(cx) {
            return Poll::Ready(Ok(output));
        }
        match Pin::new(this.sleep).poll(cx) {
            Poll::Ready(()) => Poll::Ready(Err(error::Elapsed(()))),
            Poll::Pending => Poll::Pending,
        }
    }
}

impl<F> Timeout<F> {
    pub fn get_ref(&self) -> &F {
        &self.future
    }

    pub fn get_mut(&mut self) -> &mut F {
        &mut self.future
    }

    pub fn get_pin_mut(self: Pin<&mut Self>) -> Pin<&mut F> {
        self.project().future
    }

    pub fn into_inner(self) -> F {
        self.future
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MissedTickBehavior {
    Burst,
    /// Not implemented: [`Interval::set_missed_tick_behavior`] panics if this
    /// is requested.
    Delay,
    Skip,
}

#[must_use]
pub struct Interval {
    timer: Timer,
    period: Duration,
    /// The scheduled time of the next tick to be yielded.
    next: Instant,
    /// Ticks that are due but have not been yielded yet.
    expirations: u64,
    behavior: MissedTickBehavior,
}

/// # Panics
///
/// Panics if `period` is zero.
pub fn interval_at(start: Instant, period: Duration) -> Interval {
    assert!(period > Duration::ZERO, "`period` must be non-zero.");
    let (expirations, timer_deadline) = schedule(start, period, Instant::now());
    Interval {
        timer: Timer::new(timer_deadline, Some(period)),
        period,
        next: start,
        expirations,
        behavior: MissedTickBehavior::Burst,
    }
}

/// # Panics
///
/// Panics if `period` is zero.
pub fn interval(period: Duration) -> Interval {
    interval_at(Instant::now(), period)
}

struct Tick<'a>(&'a mut Interval);

impl Future for Tick<'_> {
    type Output = Instant;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        self.0.poll_tick(cx)
    }
}

impl Interval {
    pub fn tick(&mut self) -> impl Future<Output = Instant> + '_ {
        Tick(self)
    }

    /// Returns the scheduled time of the tick, like `tokio::time::Interval`.
    pub fn poll_tick(&mut self, cx: &mut Context<'_>) -> Poll<Instant> {
        if let Poll::Ready(exp) = poll_timer(&mut self.timer, cx) {
            self.expirations = self.expirations.saturating_add(exp);
        }
        if self.expirations == 0 {
            return Poll::Pending;
        }
        let tick = self.next;
        match self.behavior {
            MissedTickBehavior::Burst => {
                self.expirations -= 1;
                self.next = add_or_far_future(tick, self.period);
            }
            MissedTickBehavior::Skip => {
                self.expirations = 0;
                // The next tick on the original schedule that is after now.
                self.next = schedule(tick, self.period, Instant::now()).1;
            }
            MissedTickBehavior::Delay => unreachable!(),
        }
        Poll::Ready(tick)
    }

    pub fn reset(&mut self) {
        self.reset_at(add_or_far_future(Instant::now(), self.period));
    }

    pub fn reset_immediately(&mut self) {
        self.reset_at(Instant::now());
    }

    pub fn reset_after(&mut self, after: Duration) {
        self.reset_at(add_or_far_future(Instant::now(), after));
    }

    pub fn reset_at(&mut self, deadline: Instant) {
        let (expirations, timer_deadline) = schedule(deadline, self.period, Instant::now());
        self.next = deadline;
        self.expirations = expirations;
        self.timer.reset(timer_deadline, Some(self.period));
    }

    pub fn missed_tick_behavior(&self) -> MissedTickBehavior {
        self.behavior
    }

    /// # Panics
    ///
    /// Panics if `behavior` is [`MissedTickBehavior::Delay`], which is not
    /// implemented yet.
    pub fn set_missed_tick_behavior(&mut self, behavior: MissedTickBehavior) {
        assert!(
            behavior != MissedTickBehavior::Delay,
            "MissedTickBehavior::Delay is not implemented yet"
        );
        self.behavior = behavior;
    }

    pub fn period(&self) -> Duration {
        self.period
    }
}

#[cfg(test)]
mod tests {
    use crate::*;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, LazyLock};
    use std::task::{Wake, Waker};

    cfg_if::cfg_if! {
        if #[cfg(feature = "test-hires")] {
            const TOLERANCE: Duration = Duration::from_millis(3);
        } else {
            const TOLERANCE: Duration = Duration::from_millis(15);
        }
    }

    fn new_current_thread_runtime() -> tokio::runtime::Runtime {
        let mut builder = tokio::runtime::Builder::new_current_thread();
        #[cfg(unix)]
        builder.enable_io();
        builder.build().unwrap()
    }

    fn new_multi_thread_runtime() -> tokio::runtime::Runtime {
        let mut builder = tokio::runtime::Builder::new_multi_thread();
        builder.worker_threads(4);
        #[cfg(unix)]
        builder.enable_io();
        builder.build().unwrap()
    }

    static CURRENT_THREAD_RUNTIME: LazyLock<tokio::runtime::Runtime> =
        LazyLock::new(new_current_thread_runtime);

    static MULTI_THREAD_RUNTIME: LazyLock<tokio::runtime::Runtime> =
        LazyLock::new(new_multi_thread_runtime);

    /// Polls `f` once, registering the current task's waker, and ignores the result.
    async fn poll_once<F: Future + Unpin>(f: &mut F) {
        std::future::poll_fn(|cx| {
            let _ = Pin::new(&mut *f).poll(cx);
            Poll::Ready(())
        })
        .await;
    }

    #[derive(Default)]
    struct FlagWaker(AtomicBool);

    impl Wake for FlagWaker {
        fn wake(self: Arc<Self>) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    macro_rules! mytest {
        ($(async fn $name:ident() $body:block)*) => {
            $(
                #[test]
                fn $name() {
                    let current_thread_runtime = &*CURRENT_THREAD_RUNTIME;
                    let multi_thread_runtime = &*MULTI_THREAD_RUNTIME;
                    let local_runtime = new_current_thread_runtime();
                    let f1 = current_thread_runtime.spawn(async $body);
                    let f2 = multi_thread_runtime.spawn(async $body);
                    let f3 = local_runtime.spawn(async $body);
                    current_thread_runtime.block_on(f1).unwrap();
                    multi_thread_runtime.block_on(f2).unwrap();
                    local_runtime.block_on(f3).unwrap();
                }
            )*
        }
    }

    mytest! {
        async fn test_sleep() {
            let start = Instant::now();
            let duration = Duration::from_millis(100);
            sleep(duration).await;
            let elapsed = start.elapsed();
            assert!(elapsed.abs_diff(duration) < TOLERANCE);
        }

        async fn test_sleep_until() {
            let start = Instant::now();
            let duration = Duration::from_millis(100);
            sleep_until(start + duration).await;
            let elapsed = start.elapsed();
            assert!(elapsed.abs_diff(duration) < TOLERANCE);
        }

        async fn test_sleep_reset_after_elapsed() {
            let duration = Duration::from_millis(100);
            let mut timer = sleep(Duration::from_millis(10));
            (&mut timer).await;
            assert!(timer.is_elapsed());

            let deadline = Instant::now() + duration;
            let start = Instant::now();
            timer.reset(deadline);
            assert!(!timer.is_elapsed());
            assert_eq!(timer.deadline(), deadline);
            (&mut timer).await;
            assert!(timer.is_elapsed());
            let elapsed = start.elapsed();
            assert!(elapsed.abs_diff(duration) < TOLERANCE);
        }

        async fn test_timeout() {
            let start = Instant::now();
            let duration = Duration::from_millis(100);
            let large_duration = Duration::from_secs(1);
            let small_duration = Duration::from_millis(10);
            assert!(timeout(duration, sleep(small_duration)).await.is_ok());
            let elapsed = start.elapsed();
            assert!(elapsed.abs_diff(small_duration) < TOLERANCE);

            let start = Instant::now();
            assert!(timeout(duration, sleep(large_duration)).await.is_err());
            let elapsed = start.elapsed();
            assert!(elapsed.abs_diff(duration) < TOLERANCE);
        }

        async fn test_timeout_at() {
            let start = Instant::now();
            let duration = Duration::from_millis(100);
            let large_duration = Duration::from_secs(1);
            let small_duration = Duration::from_millis(10);
            assert!(timeout_at(start + duration, sleep(small_duration))
                .await
                .is_ok());
            let elapsed = start.elapsed();
            assert!(elapsed.abs_diff(small_duration) < TOLERANCE);

            let start = Instant::now();
            assert!(timeout_at(start + duration, sleep(large_duration))
                .await
                .is_err());
            let elapsed = start.elapsed();
            assert!(elapsed.abs_diff(duration) < TOLERANCE);
        }

        async fn test_interval() {
            let start = Instant::now();
            let duration = Duration::from_millis(100);
            let mut iv = interval(duration);

            for i in 0..10 {
                let _ = iv.tick().await;
                let elapsed = start.elapsed();
                assert!(elapsed.abs_diff(duration * i) < TOLERANCE);
            }
        }

        async fn test_interval_at() {
            let start = Instant::now();
            let duration = Duration::from_millis(100);
            let mut iv = interval_at(start + duration, duration);

            for i in 1..=10 {
                let _ = iv.tick().await;
                let elapsed = start.elapsed();
                assert!(elapsed.abs_diff(duration * i) < TOLERANCE);
            }
        }

        async fn test_interval_burst() {
            let start = Instant::now();
            let duration = Duration::from_millis(100);
            let mut iv = interval(duration);

            sleep(duration * 3).await;
            let _ = iv.tick().await;
            let _ = iv.tick().await;
            let _ = iv.tick().await;
            let _ = iv.tick().await;
            let _ = iv.tick().await;
            let elapsed = start.elapsed();
            assert!(elapsed.abs_diff(duration * 4) < TOLERANCE);
        }

        async fn test_interval_skip() {
            let start = Instant::now();
            let duration = Duration::from_millis(100);
            let mut iv = interval(duration);
            iv.set_missed_tick_behavior(MissedTickBehavior::Skip);

            sleep(Duration::from_millis(350)).await;
            let _ = iv.tick().await;
            let _ = iv.tick().await;
            let elapsed = start.elapsed();
            assert!(
                elapsed.abs_diff(duration * 4) < TOLERANCE
                    || elapsed.abs_diff(duration * 5) < TOLERANCE
            );
        }

        async fn test_interval_reset() {
            let start = Instant::now();
            let duration = Duration::from_millis(100);
            let mut iv = interval(duration);

            let _ = iv.tick().await;
            let _ = iv.tick().await;
            let _ = iv.tick().await;
            let elapsed = start.elapsed();
            assert!(elapsed.abs_diff(duration * 2) < TOLERANCE);

            iv.reset_immediately();
            let _ = iv.tick().await;
            let _ = iv.tick().await;
            let _ = iv.tick().await;
            let elapsed = start.elapsed();
            assert!(elapsed.abs_diff(duration * 4) < TOLERANCE);

            iv.reset_at(start + Duration::from_millis(250));
            let _ = iv.tick().await;
            let _ = iv.tick().await;
            let _ = iv.tick().await;
            let elapsed = start.elapsed();
            assert!(elapsed.abs_diff(Duration::from_millis(450)) < TOLERANCE);
        }
        async fn test_sleep_zero_and_past_deadline() {
            let start = Instant::now();
            sleep(Duration::ZERO).await;
            sleep_until(start.checked_sub(Duration::from_millis(10)).unwrap()).await;
            let mut s = sleep(Duration::from_millis(10));
            (&mut s).await;
            s.reset(start);
            (&mut s).await;
            assert!(start.elapsed() < Duration::from_millis(100));
        }

        async fn test_sleep_never_early() {
            for i in 0..20u64 {
                let deadline = Instant::now() + Duration::from_nanos(1_234_567 + 7_919 * i);
                sleep_until(deadline).await;
                assert!(Instant::now() >= deadline);
            }
        }

        async fn test_sleep_reset_after_fire_before_poll() {
            // Regression: the readiness recorded when `s` fired is stale after the
            // reset; polling it must still register the waker.
            let mut s = sleep(Duration::from_millis(10));
            poll_once(&mut s).await;
            sleep(Duration::from_millis(40)).await;

            let start = Instant::now();
            let duration = Duration::from_millis(50);
            s.reset(start + duration);
            assert!(timeout(Duration::from_millis(500), &mut s).await.is_ok());
            assert!(start.elapsed().abs_diff(duration) < TOLERANCE);
        }

        async fn test_sleep_reset_keeps_waker() {
            let flag = Arc::new(FlagWaker::default());
            let waker = Waker::from(flag.clone());
            let mut s = sleep(Duration::from_secs(10));
            assert!(Pin::new(&mut s)
                .poll(&mut Context::from_waker(&waker))
                .is_pending());
            s.reset(Instant::now() + Duration::from_millis(20));
            sleep(Duration::from_millis(80)).await;
            assert!(flag.0.load(Ordering::SeqCst));
        }

        async fn test_far_future() {
            assert!(timeout(Duration::MAX, async {}).await.is_ok());
            let short = Duration::from_millis(10);
            assert!(timeout(short, sleep(Duration::MAX)).await.is_err());
            let years_200 = Duration::from_secs(200 * 365 * 86400);
            assert!(timeout(short, sleep(years_200)).await.is_err());
            assert!(timeout(short, sleep_until(Instant::now() + years_200)).await.is_err());

            let mut iv = interval(Duration::MAX);
            let _ = iv.tick().await;
            assert!(timeout(short, iv.tick()).await.is_err());
        }

        async fn test_timeout_prefers_ready_future() {
            let t = timeout_at(Instant::now(), async { 42 });
            // Let the deadline elapse and be observed before the first poll.
            sleep(Duration::from_millis(20)).await;
            assert_eq!(t.await, Ok(42));
        }

        async fn test_interval_reset_clears_pending_ticks() {
            let period = Duration::from_millis(100);

            // The immediate first tick is discarded by `reset`.
            let mut iv = interval(period);
            let start = Instant::now();
            iv.reset();
            let _ = iv.tick().await;
            assert!(start.elapsed().abs_diff(period) < TOLERANCE);

            // So are buffered burst ticks.
            sleep(Duration::from_millis(250)).await;
            let _ = iv.tick().await;
            let start = Instant::now();
            iv.reset();
            let _ = iv.tick().await;
            assert!(start.elapsed().abs_diff(period) < TOLERANCE);
        }

        async fn test_interval_reset_after_fire_before_poll() {
            let period = Duration::from_millis(50);
            let mut iv = interval(period);
            let _ = iv.tick().await;
            std::future::poll_fn(|cx| {
                let _ = iv.poll_tick(cx);
                Poll::Ready(())
            })
            .await;
            sleep(Duration::from_millis(80)).await;

            let start = Instant::now();
            iv.reset();
            assert!(timeout(Duration::from_millis(500), iv.tick()).await.is_ok());
            assert!(start.elapsed().abs_diff(period) < TOLERANCE);
        }

        async fn test_interval_at_late_poll() {
            // Ticks missed while the task is not polled are counted, and the
            // schedule does not drift.
            let start = Instant::now();
            let period = Duration::from_millis(50);
            let mut iv = interval_at(start + period, period);
            // `iv` is not polled while sleeping.
            sleep(Duration::from_millis(130)).await;

            assert_eq!(iv.tick().await, start + period);
            assert_eq!(iv.tick().await, start + period * 2);
            for i in 3..6 {
                let tick = iv.tick().await;
                assert_eq!(tick, start + period * i);
                assert!(Instant::now() >= tick);
                assert!(start.elapsed().abs_diff(period * i) < TOLERANCE);
            }
        }

        async fn test_interval_at_past_start() {
            let now = Instant::now();
            let period = Duration::from_millis(100);
            let start = now.checked_sub(Duration::from_millis(250)).unwrap();
            let mut iv = interval_at(start, period);
            for i in 0..3 {
                assert_eq!(iv.tick().await, start + period * i);
            }
            assert_eq!(iv.tick().await, start + period * 3);
            assert!(now.elapsed().abs_diff(Duration::from_millis(50)) < TOLERANCE);
        }

        async fn test_interval_tick_returns_scheduled_time() {
            let period = Duration::from_millis(50);
            let mut iv = interval(period);
            let first = iv.tick().await;
            for i in 1..5 {
                assert_eq!(iv.tick().await, first + period * i);
            }

            iv.set_missed_tick_behavior(MissedTickBehavior::Skip);
            sleep(Duration::from_millis(120)).await;
            let missed = iv.tick().await;
            assert_eq!(missed, first + period * 5);
            // Ticks at 5 and 6 periods are skipped.
            assert_eq!(iv.tick().await, first + period * 7);
        }
    }

    #[test]
    #[should_panic(expected = "`period` must be non-zero")]
    fn test_interval_zero_period() {
        let _ = interval(Duration::ZERO);
    }

    #[test]
    #[should_panic(expected = "`period` must be non-zero")]
    fn test_interval_at_zero_period() {
        let _ = interval_at(Instant::now(), Duration::ZERO);
    }

    #[test]
    #[should_panic(expected = "MissedTickBehavior::Delay is not implemented")]
    fn test_interval_delay_panics() {
        new_current_thread_runtime().block_on(async {
            interval(Duration::from_millis(10)).set_missed_tick_behavior(MissedTickBehavior::Delay);
        });
    }

    #[test]
    fn test_send_sync() {
        fn check<T: Send + Sync>() {}
        check::<Sleep>();
        check::<Interval>();
        check::<Timeout<std::future::Ready<()>>>();
    }

    #[cfg(windows)]
    #[test]
    fn test_panicking_waker_does_not_abort() {
        struct PanickingWaker;
        impl Wake for PanickingWaker {
            fn wake(self: Arc<Self>) {
                panic!("waker panicked");
            }
        }

        new_current_thread_runtime().block_on(async {
            let waker = Waker::from(Arc::new(PanickingWaker));
            let mut s = sleep(Duration::from_millis(10));
            assert!(Pin::new(&mut s)
                .poll(&mut Context::from_waker(&waker))
                .is_pending());
            std::thread::sleep(Duration::from_millis(50));
            assert!(Pin::new(&mut s)
                .poll(&mut Context::from_waker(Waker::noop()))
                .is_ready());
        });
    }

    #[cfg(windows)]
    #[test]
    fn test_waker_may_poll_inline() {
        struct InlinePoller {
            sleep: std::sync::Mutex<Option<Sleep>>,
            done: AtomicBool,
        }
        impl Wake for InlinePoller {
            fn wake(self: Arc<Self>) {
                self.wake_by_ref();
            }
            fn wake_by_ref(self: &Arc<Self>) {
                if let Ok(mut s) = self.sleep.try_lock() {
                    let s = s.as_mut().unwrap();
                    if Pin::new(s)
                        .poll(&mut Context::from_waker(Waker::noop()))
                        .is_ready()
                    {
                        self.done.store(true, Ordering::SeqCst);
                    }
                }
            }
        }

        new_current_thread_runtime().block_on(async {
            let poller = Arc::new(InlinePoller {
                sleep: std::sync::Mutex::new(Some(sleep(Duration::from_millis(10)))),
                done: AtomicBool::new(false),
            });
            let waker = Waker::from(poller.clone());
            {
                let mut s = poller.sleep.lock().unwrap();
                assert!(Pin::new(s.as_mut().unwrap())
                    .poll(&mut Context::from_waker(&waker))
                    .is_pending());
            }
            std::thread::sleep(Duration::from_millis(100));
            assert!(poller.done.load(Ordering::SeqCst));
            // Break the waker -> poller -> sleep cycle.
            poller.sleep.lock().unwrap().take();
        });
    }
}
