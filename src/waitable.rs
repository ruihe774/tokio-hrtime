use std::ffi;
use std::marker::PhantomPinned;
use std::mem;
use std::pin::Pin;
use std::ptr;
use std::sync::Mutex;
use std::task::{Context, Poll, Waker};
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE};
use windows_sys::Win32::System::Threading::{
    CreateWaitableTimerExW, RegisterWaitForSingleObject, SetWaitableTimer, UnregisterWaitEx,
    CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, INFINITE, TIMER_ALL_ACCESS, WT_EXECUTEINWAITTHREAD,
    WT_EXECUTEONLYONCE,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct SendableHANDLE(HANDLE);

unsafe impl Send for SendableHANDLE {}

/// Panics with the last OS error if a Win32 `BOOL`-returning call failed.
#[track_caller]
fn check(ret: i32, what: &str) {
    if ret == 0 {
        panic!("failed to {what}: {}", std::io::Error::last_os_error());
    }
}

fn set_waitable_timer(wt: HANDLE, ts: i64) {
    let ret = unsafe { SetWaitableTimer(wt, &raw const ts, 0, None, ptr::null(), 0) };
    check(ret, "set waitable timer");
}

struct Capsule {
    wt: SendableHANDLE,
    waker: Option<Waker>,
    expirations: u64,
    deadline: Instant,
    interval: Option<Duration>,
    _pin: PhantomPinned,
}

fn reset_timer(capsule: &Mutex<Capsule>) {
    let mut capsule = capsule.lock().unwrap();

    capsule.expirations += 1;

    if let Some(waker) = capsule.waker.take() {
        waker.wake();
    }

    if let Some(interval) = capsule.interval {
        capsule.deadline += interval;
        let ts = make_duetime(capsule.deadline);
        set_waitable_timer(capsule.wt.0, ts);
    }
}

unsafe extern "system" fn timer_callback(capsule: *mut ffi::c_void, _: bool) {
    let capsule: &Mutex<Capsule> = mem::transmute(capsule);
    reset_timer(capsule);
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
    if wt.is_null() {
        panic!(
            "failed to create waitable timer: {}",
            std::io::Error::last_os_error()
        );
    }
    wt
}

unsafe fn start_waitable_timer(wt: HANDLE, capsule: Pin<&Mutex<Capsule>>, oneshot: bool) -> HANDLE {
    let mut wh: HANDLE = ptr::null_mut();
    let ret = unsafe {
        RegisterWaitForSingleObject(
            &raw mut wh,
            wt,
            Some(timer_callback),
            ptr::from_ref(capsule.get_ref()).cast(),
            INFINITE,
            if oneshot {
                WT_EXECUTEONLYONCE | WT_EXECUTEINWAITTHREAD
            } else {
                WT_EXECUTEINWAITTHREAD
            },
        )
    };
    check(ret, "watch waitable timer");
    wh
}

fn destroy_waitable_timer(wt: HANDLE, wh: HANDLE) {
    check(
        unsafe { UnregisterWaitEx(wh, INVALID_HANDLE_VALUE) },
        "unregister wait",
    );
    check(unsafe { CloseHandle(wt) }, "close waitable timer");
}

fn make_duetime(deadline: Instant) -> i64 {
    -i64::try_from(
        deadline
            .saturating_duration_since(Instant::now())
            .as_nanos()
            .div_ceil(100),
    )
    .unwrap()
}

pub struct Timer {
    wt: SendableHANDLE,
    wh: SendableHANDLE,
    capsule: Pin<Box<Mutex<Capsule>>>,
}

impl Timer {
    pub fn new(deadline: Option<Instant>, interval: Option<Duration>) -> Timer {
        let deadline = deadline.unwrap_or_else(|| Instant::now() + interval.unwrap_or_default());
        let ts = make_duetime(deadline);
        let wt = create_waitable_timer();
        set_waitable_timer(wt, ts);
        let capsule = Box::pin(Mutex::new(Capsule {
            wt: SendableHANDLE(wt),
            waker: None,
            expirations: 0,
            deadline,
            interval,
            _pin: PhantomPinned,
        }));
        let wh = unsafe { start_waitable_timer(wt, capsule.as_ref(), interval.is_none()) };
        Timer {
            wt: SendableHANDLE(wt),
            wh: SendableHANDLE(wh),
            capsule,
        }
    }

    pub fn reset(&mut self, deadline: Option<Instant>, interval: Option<Duration>) {
        *self = Timer::new(deadline, interval);
    }

    pub fn poll_expired(&mut self, cx: &mut Context<'_>) -> Poll<u64> {
        let mut capsule = self.capsule.lock().unwrap();

        let expirations = mem::replace(&mut capsule.expirations, 0);

        if let Some(waker) = capsule.waker.as_mut() {
            waker.clone_from(cx.waker());
        } else {
            capsule.waker = Some(cx.waker().clone());
        }

        if expirations != 0 {
            Poll::Ready(expirations)
        } else {
            Poll::Pending
        }
    }
}

impl Drop for Timer {
    fn drop(&mut self) {
        destroy_waitable_timer(self.wt.0, self.wh.0);
    }
}
