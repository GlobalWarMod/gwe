//! Wait for a local simulation deadline or a stop request. Keep the
//! clock on the owner and never change the process timer resolution.
use std::time::Instant;

#[derive(Default)]
pub(super) struct Deadline {
    #[cfg(windows)]
    handles: Option<win::Handles>,
}

impl Deadline {
    pub fn new() -> Self {
        Self {
            #[cfg(windows)]
            handles: win::Handles::new(),
        }
    }

    pub fn wait(&self, due: Instant) {
        let delay = due.saturating_duration_since(Instant::now());
        if delay.is_zero() {
            return;
        }
        #[cfg(windows)]
        if self.handles.as_ref().is_some_and(|h| h.wait(delay)) {
            return;
        }
        // Also covers Windows versions without high-resolution timers.
        std::thread::park_timeout(due.saturating_duration_since(Instant::now()));
    }

    pub fn stop(&self, thread: &std::thread::Thread) {
        #[cfg(windows)]
        if let Some(h) = &self.handles {
            h.stop();
        }
        // Also wake an owner that took the fallback path.
        thread.unpark();
    }
}

#[cfg(windows)]
mod win {
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use std::ptr::null;
    use std::time::Duration;
    use windows_sys::Win32::Foundation::{HANDLE, WAIT_OBJECT_0};
    use windows_sys::Win32::System::Threading::{
        CreateEventW, CreateWaitableTimerExW, SetEvent, SetWaitableTimer, WaitForMultipleObjects,
        CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, TIMER_ALL_ACCESS,
    };

    pub(super) struct Handles {
        timer: OwnedHandle,
        stop: OwnedHandle,
    }

    impl Handles {
        pub fn new() -> Option<Self> {
            // SAFETY: unnamed objects with default security. Each successful
            // call transfers one handle, closed by OwnedHandle on every exit.
            unsafe {
                let timer = CreateWaitableTimerExW(
                    null(),
                    null(),
                    CREATE_WAITABLE_TIMER_HIGH_RESOLUTION,
                    TIMER_ALL_ACCESS,
                );
                if timer.is_null() {
                    return None;
                }
                let timer = OwnedHandle::from_raw_handle(timer);
                // Keep stop signaled even if it races the first wait.
                let event = CreateEventW(null(), 1, 0, null());
                if event.is_null() {
                    return None;
                }
                Some(Self {
                    timer,
                    stop: OwnedHandle::from_raw_handle(event),
                })
            }
        }

        pub fn wait(&self, delay: Duration) -> bool {
            let handles: [HANDLE; 2] = [self.stop.as_raw_handle(), self.timer.as_raw_handle()];
            // Negative relative deadline in 100 ns units. No periodic wakeups.
            let ticks = -(delay.as_nanos().div_ceil(100).clamp(1, i64::MAX as u128) as i64);
            // Bound even a failed stop notification. The caller rechecks
            // the monotonic deadline and command queue after every wakeup.
            let timeout = delay.as_millis().saturating_add(2).min(1000) as u32;
            // SAFETY: the owner is the only waiter and holds both handles
            // throughout. The timer takes no callbacks or borrowed state.
            unsafe {
                if SetWaitableTimer(handles[1], &ticks, 0, None, null(), 0) == 0 {
                    return false;
                }
                let status = WaitForMultipleObjects(2, handles.as_ptr(), 0, timeout);
                status == WAIT_OBJECT_0 || status == WAIT_OBJECT_0 + 1
            }
        }

        pub fn stop(&self) {
            // SAFETY: this event lives until both threads release the owner.
            unsafe { SetEvent(self.stop.as_raw_handle()) };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn stop_before_wait_does_not_get_lost() {
        for deadline in [Deadline::default(), Deadline::new()] {
            let worker = std::thread::spawn(move || {
                deadline.stop(&std::thread::current());
                let start = Instant::now();
                deadline.wait(start + Duration::from_secs(3));
                start.elapsed()
            });
            assert!(worker.join().unwrap() < Duration::from_secs(2));
        }
    }

    #[test]
    #[ignore = "wall clock comparison of MT6 deadline waits"]
    fn measure_owner_wakes() {
        let waits = [Deadline::default(), Deadline::new()];
        let mut samples = [Vec::new(), Vec::new()];
        for i in 0..400 {
            for j in [i % 2, 1 - i % 2] {
                let due = Instant::now() + Duration::from_micros(1000 + (i * 991 % 11500) as u64);
                while Instant::now() < due {
                    waits[j].wait(due);
                }
                samples[j].push(due.elapsed().as_micros());
            }
        }
        for mut times in samples {
            times.sort_unstable();
            println!(
                "late_us p50={} p95={} p99={}",
                times[199], times[379], times[395]
            );
        }
    }
}
