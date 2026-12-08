Hires timers for tokio.

This is a drop-in replacement of [`tokio::time`](https://docs.rs/tokio/1.40.0/tokio/time/index.html).
The API is a 1:1 replication. Please refer to the doc there.
Timers with the highest possible resolution from the operating system
are used. The feature `time` of tokio is not used and is not required.
Sub-millisecond granularity is achieved with:
- `timerfd` in Linux (and Android).
- `kqueue` with `EVFILT_TIMER` in *BSD and Apple's Darwin;
  specifically, `NOTE_MACHTIME` is used in Darwin to obtain the similar resolution to GCD.
- `CreateWaitableTimerEx` with `CREATE_WAITABLE_TIMER_HIGH_RESOLUTION` in Windows.

Differences from `tokio::time`:
- `MissedTickBehavior::Delay` is not implemented;
  `Interval::set_missed_tick_behavior` panics if it is requested.
- Each `Sleep`, `Timeout` and `Interval` owns an OS timer object
  (a file descriptor on Unix), created when it is constructed.
- On Windows, wakers are invoked on a thread-pool wait thread, and dropping
  a timer waits for its callback to finish. A waker must not drop the timer
  it was registered with from inside `wake`, or it will deadlock.
