use std::ffi;
use std::io;
use std::marker::PhantomPinned;
use std::mem::{self, ManuallyDrop};
use std::panic::{self, AssertUnwindSafe};
use std::pin::Pin;
use std::ptr;
use std::sync::{Mutex, MutexGuard};
use std::task::{Context, Poll, Waker};
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE};
use windows_sys::Win32::System::Threading::{
    CreateWaitableTimerExW, RegisterWaitForSingleObject, SetWaitableTimer, UnregisterWaitEx,
    CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, INFINITE, TIMER_ALL_ACCESS, WT_EXECUTEINWAITTHREAD,
};

use crate::utils::schedule;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct SendableHANDLE(HANDLE);

// SAFETY: a `HANDLE` is an opaque kernel object identifier that may be used from any
// thread; all mutation of the timer goes through `&mut Timer` or the capsule mutex.
unsafe impl Send for SendableHANDLE {}
unsafe impl Sync for SendableHANDLE {}

fn set_waitable_timer(wt: HANDLE, deadline: Instant) -> io::Result<()> {
    let ts = make_duetime(deadline);
    let ret = unsafe { SetWaitableTimer(wt, &raw const ts, 0, None, ptr::null(), 0) };
    if ret == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

/// A relative due time (negative, in 100ns units), rounded up so the timer never
/// fires before `deadline`. At least 100ns: a due time of 0 would mean absolute.
fn make_duetime(deadline: Instant) -> i64 {
    let ticks = deadline
        .saturating_duration_since(Instant::now())
        .as_nanos()
        .div_ceil(100)
        .max(1);
    -i64::try_from(ticks).unwrap_or(i64::MAX)
}

struct Capsule {
    wt: SendableHANDLE,
    waker: Option<Waker>,
    expirations: u64,
    /// The deadline currently armed.
    deadline: Instant,
    interval: Option<Duration>,
    /// `false` once a one-shot timer has fired; later signals are ignored.
    armed: bool,
    /// An error from the callback, reported (as a panic) by the next poll.
    error: Option<io::Error>,
    _pin: PhantomPinned,
}

fn lock(capsule: &Mutex<Capsule>) -> MutexGuard<'_, Capsule> {
    capsule
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn on_signal(capsule: &Mutex<Capsule>) {
    let waker = {
        let mut capsule = lock(capsule);
        if !capsule.armed {
            return;
        }
        let now = Instant::now();
        if now < capsule.deadline {
            // Signalled early (clock skew) or by a stale arm: re-arm and wait.
            match set_waitable_timer(capsule.wt.0, capsule.deadline) {
                Ok(()) => return,
                Err(e) => capsule.error = Some(e),
            }
        } else if let Some(interval) = capsule.interval {
            let (expirations, next) = schedule(capsule.deadline, interval, now);
            capsule.expirations = capsule.expirations.saturating_add(expirations);
            capsule.deadline = next;
            if let Err(e) = set_waitable_timer(capsule.wt.0, next) {
                capsule.error = Some(e);
            }
        } else {
            capsule.armed = false;
            capsule.expirations = capsule.expirations.saturating_add(1);
        }
        capsule.waker.take()
    };
    // Wake outside the lock: a waker may poll the timer synchronously.
    if let Some(waker) = waker {
        waker.wake();
    }
}

unsafe extern "system" fn timer_callback(capsule: *mut ffi::c_void, _: bool) {
    // SAFETY: `capsule` points to the pinned capsule, which outlives the wait
    // registration (it is only freed after `UnregisterWaitEx` has completed).
    let capsule = unsafe { &*capsule.cast::<Mutex<Capsule>>() };
    // A panic must not unwind into the OS thread pool, which would abort.
    let _ = panic::catch_unwind(AssertUnwindSafe(|| on_signal(capsule)));
}

fn create_waitable_timer() -> HANDLE {
    let wt = unsafe {
        CreateWaitableTimerExW(
            ptr::null(),
            ptr::null(),
            CREATE_WAITABLE_TIMER_HIGH_RESOLUTION,
            TIMER_ALL_ACCESS,
        )
    };
    assert!(
        !wt.is_null(),
        "failed to create waitable timer: {}",
        io::Error::last_os_error()
    );
    wt
}

/// Registers a persistent wait on the (auto-reset) timer. The timer is re-armed
/// by the callback or by `Timer::reset`, so a single registration is reused.
///
/// # Safety
/// The wait must be unregistered (with `UnregisterWaitEx` blocking for callbacks)
/// before `capsule` is freed.
unsafe fn register_wait(wt: HANDLE, capsule: Pin<&Mutex<Capsule>>) -> io::Result<HANDLE> {
    let mut wh: HANDLE = ptr::null_mut();
    let ret = unsafe {
        RegisterWaitForSingleObject(
            &raw mut wh,
            wt,
            Some(timer_callback),
            ptr::from_ref(capsule.get_ref()).cast_mut().cast(),
            INFINITE,
            WT_EXECUTEINWAITTHREAD,
        )
    };
    if ret == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(wh)
    }
}

pub struct Timer {
    wt: SendableHANDLE,
    wh: SendableHANDLE,
    capsule: ManuallyDrop<Pin<Box<Mutex<Capsule>>>>,
}

impl Timer {
    pub fn new(deadline: Instant, interval: Option<Duration>) -> Timer {
        let wt = create_waitable_timer();
        let capsule = Box::pin(Mutex::new(Capsule {
            wt: SendableHANDLE(wt),
            waker: None,
            expirations: 0,
            deadline,
            interval,
            armed: true,
            error: None,
            _pin: PhantomPinned,
        }));
        let wh = set_waitable_timer(wt, deadline)
            .and_then(|()| unsafe { register_wait(wt, capsule.as_ref()) });
        let wh = match wh {
            Ok(wh) => wh,
            Err(e) => {
                unsafe { CloseHandle(wt) };
                panic!("failed to set up waitable timer: {e}");
            }
        };
        Timer {
            wt: SendableHANDLE(wt),
            wh: SendableHANDLE(wh),
            capsule: ManuallyDrop::new(capsule),
        }
    }

    pub fn reset(&mut self, deadline: Instant, interval: Option<Duration>) {
        // Reuse the handle and the wait registration; the registered waker is kept.
        let mut capsule = lock(&self.capsule);
        capsule.deadline = deadline;
        capsule.interval = interval;
        capsule.expirations = 0;
        capsule.armed = true;
        capsule.error = None;
        if let Err(e) = set_waitable_timer(self.wt.0, deadline) {
            panic!("failed to set waitable timer: {e}");
        }
    }

    pub fn poll_expired(&mut self, cx: &mut Context<'_>) -> Poll<u64> {
        let mut capsule = lock(&self.capsule);

        if let Some(e) = capsule.error.take() {
            panic!("failed to set waitable timer: {e}");
        }

        let expirations = mem::replace(&mut capsule.expirations, 0);
        if expirations != 0 {
            return Poll::Ready(expirations);
        }

        match &mut capsule.waker {
            Some(waker) => waker.clone_from(cx.waker()),
            waker @ None => *waker = Some(cx.waker().clone()),
        }
        Poll::Pending
    }
}

impl Drop for Timer {
    fn drop(&mut self) {
        // Blocks until any running callback has completed. Never panic here.
        if unsafe { UnregisterWaitEx(self.wh.0, INVALID_HANDLE_VALUE) } == 0 {
            // The callback might still run, so the capsule and the timer handle it
            // uses must stay alive: leak them rather than risk a use-after-free.
            return;
        }
        unsafe {
            CloseHandle(self.wt.0);
            ManuallyDrop::drop(&mut self.capsule);
        }
    }
}
