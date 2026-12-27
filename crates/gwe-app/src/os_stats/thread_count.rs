//! Windows Toolhelp is system-wide. Never run it in the frame or Rayon pool.

use std::sync::mpsc::{self, Receiver, SyncSender, TryRecvError};
use std::thread::{self, JoinHandle};
use std::time::Instant;

use super::SAMPLE_INTERVAL_SECS;

#[derive(Debug)]
struct Request {
    frame_secs: f64,
    queued: Instant,
}

#[derive(Debug)]
struct Worker {
    request: Option<SyncSender<Request>>,
    results: Receiver<Option<(u32, f64)>>,
    handle: Option<JoinHandle<()>>,
}

impl Worker {
    fn start(mut read: impl FnMut() -> Option<u32> + Send + 'static) -> std::io::Result<Self> {
        let (request, work) = mpsc::sync_channel::<Request>(1);
        let (publish, results) = mpsc::sync_channel(1);
        let handle = thread::Builder::new()
            .name("gwe-os-stats".into())
            .spawn(move || {
                #[cfg(feature = "tracy")]
                if let Some(client) = gwe_profiler::tracy_client::Client::running() {
                    client.set_thread_name("gwe-os-stats");
                }
                while let Ok(req) = work.recv() {
                    // Timestamp the start of the OS query, including the time
                    // spent in it in the age reported by later frames.
                    let sampled = req.frame_secs + req.queued.elapsed().as_secs_f64();
                    let value = read().map(|count| (count, sampled));
                    if publish.try_send(value).is_err() {
                        break;
                    }
                }
            })?;
        Ok(Self {
            request: Some(request),
            results,
            handle: Some(handle),
        })
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        // Only at application shutdown. No frame waits for the worker and
        // the worker never waits for a result slot, even during shutdown.
        self.request.take();
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

#[derive(Debug, Default)]
pub(super) struct ThreadCount {
    worker: Option<Worker>,
    pending: bool,
    last_request: Option<f64>,
    latest: Option<(u32, f64)>,
}

impl ThreadCount {
    pub(super) fn sample(
        &mut self,
        now: f64,
        wanted: bool,
        read: fn() -> Option<u32>,
    ) -> Option<(u32, f64)> {
        if self.pending {
            let worker = self.worker.as_ref().expect("pending request has a worker");
            match worker.results.try_recv() {
                Ok(value) => {
                    self.pending = false;
                    self.latest = value;
                }
                Err(TryRecvError::Disconnected) => {
                    self.pending = false;
                    self.latest = None;
                }
                Err(TryRecvError::Empty) => {}
            }
        }
        let due = self
            .last_request
            .is_none_or(|last| now < last || now - last >= SAMPLE_INTERVAL_SECS);
        if wanted && !self.pending && now.is_finite() && due {
            let _zone = gwe_profiler::zone!("stats/thread_request");
            self.last_request = Some(now);
            if self.worker.is_none() {
                self.worker = Worker::start(read).ok();
            }
            let request = Request {
                frame_secs: now,
                queued: Instant::now(),
            };
            self.pending = self
                .worker
                .as_ref()
                .and_then(|w| w.request.as_ref())
                .is_some_and(|tx| tx.try_send(request).is_ok());
            if !self.pending {
                self.latest = None;
            }
        }
        self.latest
    }
}

#[cfg(windows)]
pub(super) fn read_threads() -> Option<u32> {
    use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W,
        TH32CS_SNAPPROCESS,
    };
    use windows_sys::Win32::System::Threading::GetCurrentProcessId;

    // SAFETY: the snapshot is owned by this scope and closed once, including
    // on failed enumeration. Toolhelp requires the entry size on input.
    unsafe {
        let snapshot = {
            let _zone = gwe_profiler::tracy_zone!("worker/stats/process_snapshot");
            CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0)
        };
        if snapshot.is_null() || snapshot == INVALID_HANDLE_VALUE {
            return None;
        }
        let _zone = gwe_profiler::tracy_zone!("worker/stats/process_scan");
        let pid = GetCurrentProcessId();
        let mut entry: PROCESSENTRY32W = std::mem::zeroed();
        entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
        let mut ok = Process32FirstW(snapshot, &mut entry);
        let mut count = None;
        while ok != 0 {
            if entry.th32ProcessID == pid {
                count = Some(entry.cntThreads);
                break;
            }
            ok = Process32NextW(snapshot, &mut entry);
        }
        CloseHandle(snapshot);
        count
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn unexpected() -> Option<u32> {
        panic!("unexpected worker");
    }

    #[test]
    fn hidden_or_invalid_clock_does_not_start_a_worker() {
        let mut count = ThreadCount::default();
        for frame in 0..600 {
            assert_eq!(count.sample(frame as f64 / 60.0, false, unexpected), None);
        }
        assert_eq!(count.sample(f64::NAN, true, unexpected), None);
        assert!(count.worker.is_none());
    }

    #[test]
    fn blocked_read_coalesces_frames_and_shutdown_never_waits_for_a_reader() {
        let (entered, started) = mpsc::channel();
        let (release, wait) = mpsc::channel();
        let mut count = ThreadCount {
            worker: Some(
                Worker::start(move || {
                    entered.send(()).unwrap();
                    wait.recv_timeout(Duration::from_secs(3)).unwrap()
                })
                .unwrap(),
            ),
            ..ThreadCount::default()
        };
        assert_eq!(count.sample(1.0, true, unexpected), None);
        started.recv_timeout(Duration::from_secs(2)).unwrap();
        for frame in 1..=600 {
            assert_eq!(
                count.sample(1.0 + frame as f64 / 60.0, true, unexpected),
                None
            );
            assert!(count.pending);
        }
        thread::sleep(Duration::from_millis(100));
        release.send(Some(42)).unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        while count.pending {
            count.sample(11.0, false, unexpected);
            assert!(Instant::now() < deadline);
            thread::yield_now();
        }
        let (value, stamp) = count.latest.unwrap();
        assert_eq!(value, 42);
        assert!((1.0..11.0).contains(&stamp));
        assert!(started.try_recv().is_err());
        assert_eq!(count.sample(11.1, true, unexpected), Some((42, stamp)));
        started.recv_timeout(Duration::from_secs(2)).unwrap();
        release.send(None).unwrap();
        // Drop with an unconsumed result.
        drop(count);
        assert!(matches!(
            started.try_recv(),
            Err(TryRecvError::Disconnected)
        ));
    }

    #[test]
    fn zero_failure_and_recovery_are_distinct() {
        let mut responses = [Some(0), None, Some(15)].into_iter();
        let mut count = ThreadCount {
            worker: Some(Worker::start(move || responses.next().unwrap()).unwrap()),
            ..ThreadCount::default()
        };
        for (now, expected) in [(0.0, Some(0)), (0.25, None), (0.5, Some(15))] {
            count.sample(now, true, unexpected);
            let deadline = Instant::now() + Duration::from_secs(2);
            while count.pending {
                count.sample(now + 0.1, true, unexpected);
                assert!(Instant::now() < deadline);
                thread::yield_now();
            }
            assert_eq!(count.latest.map(|v| v.0), expected);
        }
    }
}
