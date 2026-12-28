//! Desktop startup. One owner, one result slot per operation. Cancelled jobs
//! cannot publish to another load, even if a native read returns very late.
use std::{
    io::Read,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc, Arc, OnceLock,
    },
    time::{Duration, Instant},
};

use gwe_platform::{Platform, WindowDesc};
use gwe_platform_winit::{LoadingWindow, WinitPlatform};

static START: OnceLock<Instant> = OnceLock::new();
pub fn mark(event: &str) {
    println!(
        "startup: {event} elapsed_ms={:.3}",
        START.get_or_init(Instant::now).elapsed().as_secs_f64() * 1000.
    );
    #[cfg(feature = "alloc-report")]
    crate::alloc_report::print(event);
}

#[derive(Clone, Default)]
pub struct Cancel {
    stopped: Arc<AtomicBool>,
    frame: Option<Arc<AtomicU64>>,
}

impl Cancel {
    pub fn cancel(&self) {
        self.stopped.store(true, Ordering::Release);
    }

    pub fn cancelled(&self) -> bool {
        self.stopped.load(Ordering::Acquire)
    }

    pub fn check(&self) -> Result<(), String> {
        if self.cancelled() {
            Err("load cancelled".into())
        } else {
            Ok(())
        }
    }

    pub fn read(&self, root: &gwe_assets::AssetRoot, path: &str) -> Result<Vec<u8>, String> {
        self.check()?;
        let file = std::fs::File::open(root.find(path).map_err(|e| e.to_string())?)
            .map_err(|e| e.to_string())?;
        let len = file.metadata().map_err(|e| e.to_string())?.len();
        let size = usize::try_from(len).map_err(|_| format!("{path}: too large"))?;
        self.read_exact(file, size)
    }

    pub fn read_exact(&self, mut source: impl Read, size: usize) -> Result<Vec<u8>, String> {
        let mut bytes = Vec::new();
        bytes.try_reserve_exact(size).map_err(|e| e.to_string())?;
        while bytes.len() < size {
            self.check()?;
            let n = (size - bytes.len()).min(1024 * 1024);
            let got = source
                .by_ref()
                .take(n as u64)
                .read_to_end(&mut bytes)
                .map_err(|e| e.to_string())?;
            if got != n {
                return Err("file shortened while loading".into());
            }
        }
        self.check()?;
        Ok(bytes)
    }
}

pub fn mib(name: &str, fallback_mib: usize) -> Result<usize, String> {
    let count = match std::env::var(name) {
        Ok(s) => s.parse().map_err(|_| format!("{name}: expected MiB"))?,
        Err(_) => fallback_mib,
    };
    count
        .checked_mul(1 << 20)
        .filter(|n| *n > 0)
        .ok_or_else(|| format!("{name}: invalid budget {count} MiB"))
}

/// Flush before crossing the quota. An indivisible row (or a whole
/// chain on backends without pacing) can occupy a dedicated round.
pub struct Upload {
    cancel: Cancel,
    // Optional assets can fail without aborting startup. An error flushing
    // the shared queue, however, must abort the entire load.
    failure: Option<String>,
    pub bytes: usize,
    pub quota: usize,
    frame: u64,
    pub rounds: usize,
    used: usize,
    pub largest: usize,
    pub oversized: usize,
}

impl Upload {
    pub fn new(cancel: &Cancel, quota: usize) -> Self {
        Self {
            cancel: cancel.clone(),
            failure: None,
            bytes: 0,
            quota,
            frame: 0,
            rounds: 0,
            used: 0,
            largest: 0,
            oversized: 0,
        }
    }

    pub fn check(&self) -> Result<(), String> {
        self.cancel.check()?;
        match &self.failure {
            Some(e) => Err(e.clone()),
            None => Ok(()),
        }
    }

    pub fn charge(
        &mut self,
        n: usize,
        flush: impl FnOnce() -> Result<(), gwe_rhi::RhiError>,
    ) -> Result<(), gwe_rhi::RhiError> {
        use gwe_rhi::RhiError::Backend;
        self.check().map_err(Backend)?;
        if n == 0 {
            return Ok(());
        }
        if self.used > 0 && n > self.quota.saturating_sub(self.used) {
            if let Err(e) = flush() {
                self.failure = Some(e.to_string());
                return Err(e);
            }
            if let Some(frame) = &self.cancel.frame {
                while frame.load(Ordering::Acquire) <= self.frame {
                    self.cancel.check().map_err(Backend)?;
                    std::thread::sleep(Duration::from_millis(1));
                }
            }
            self.cancel.check().map_err(Backend)?;
            self.used = 0;
        }
        if self.used == 0 {
            self.rounds += 1;
            self.oversized += usize::from(n > self.quota);
            self.frame = self
                .cancel
                .frame
                .as_ref()
                .map_or(0, |f| f.load(Ordering::Acquire));
        }
        self.used += n;
        self.bytes = self.bytes.saturating_add(n);
        self.largest = self.largest.max(self.used);
        Ok(())
    }
}

pub fn descriptor(cfg: &crate::Config) -> WindowDesc {
    WindowDesc {
        title: "GWE".to_string(),
        width: cfg.width,
        height: cfg.height,
        visible: true,
        resizable: true,
        vsync: cfg.vsync,
        window_mode: cfg.window_mode,
    }
}

/// Compositors may not send another redraw before the first present,
/// especially while minimised. UI ticks keep upload progress bounded then.
struct UploadClock {
    last_draw: u64,
    last: Instant,
}
impl UploadClock {
    fn advance(&mut self, now: Instant, draws: u64) -> bool {
        if draws == self.last_draw && now.duration_since(self.last) < Duration::from_millis(32) {
            return false;
        }
        self.last_draw = draws;
        self.last = now;
        true
    }
}

pub struct Startup {
    pub window: Option<LoadingWindow>,
}

impl Startup {
    pub fn open(cfg: &crate::Config) -> Result<Self, String> {
        // Inspection / scripted command runs may exit before any window.
        let window = if cfg.headless || !cfg.exec.is_empty() || cfg.test_scene {
            None
        } else {
            Some(LoadingWindow::open(descriptor(cfg)).map_err(|e| e.to_string())?)
        };
        Ok(Self { window })
    }

    pub fn platform(self) -> Box<dyn Platform> {
        match self.window {
            Some(window) => Box::new(window),
            None => Box::new(WinitPlatform),
        }
    }

    /// The caller handles cancellation before interpreting a job result.
    /// No world, input state or live UI may be installed by a worker.
    pub fn run<T: Send + 'static>(
        &mut self,
        phase: &'static str,
        work: impl FnOnce(Cancel) -> T + Send + 'static,
    ) -> Result<Option<T>, String> {
        let Some(window) = self.window.as_mut() else {
            return Ok(Some(work(Cancel::default())));
        };
        let frame = Arc::new(AtomicU64::new(window.redraws()));
        let cancel = Cancel {
            stopped: Arc::default(),
            frame: Some(frame.clone()),
        };
        let mut clock = UploadClock {
            last_draw: window.redraws(),
            last: Instant::now(),
        };
        let worker_cancel = cancel.clone();
        let (tx, rx) = mpsc::sync_channel(1);
        std::thread::Builder::new()
            .name(format!("gwe-load-{phase}"))
            .stack_size(8 << 20)
            .spawn(move || {
                let value = work(worker_cancel.clone());
                if worker_cancel.check().is_ok() {
                    let _ = tx.send(value);
                }
            })
            .map_err(|e| e.to_string())?;
        let mut ready = None;
        let mut shown = false;
        loop {
            let poll = window.pump(Duration::ZERO);
            if !matches!(poll, Ok(true)) {
                cancel.cancel();
                return poll.map(|_| None).map_err(|e| e.to_string());
            }
            if let Some(win) = window.window() {
                if phase == "gpu" {
                    // Hidden windows receive no redraws. Continue CPU/GPU
                    // preparation, but skip presentation and world ticks.
                    if clock.advance(Instant::now(), window.redraws()) {
                        frame.fetch_add(1, Ordering::Release);
                    }
                    if !win.is_occluded() {
                        win.request_redraw();
                    }
                }
                if !shown {
                    win.set_title(&format!("GWE — {phase}"));
                    if phase == "level" {
                        mark("window");
                    }
                    shown = true;
                }
                if ready.is_some() {
                    mark(phase);
                    return Ok(ready);
                }
            }
            if ready.is_some() {
                std::thread::sleep(Duration::from_millis(4));
            } else {
                match rx.recv_timeout(Duration::from_millis(4)) {
                    Ok(value) => ready = Some(value),
                    Err(mpsc::RecvTimeoutError::Disconnected) => {
                        return Err(format!("{phase} worker stopped"))
                    }
                    Err(mpsc::RecvTimeoutError::Timeout) => (),
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn minimised_upload_advances_and_restored_redraw_resumes_directly() {
        let start = Instant::now();
        let mut clock = UploadClock {
            last_draw: 4,
            last: start,
        };
        assert!(!clock.advance(start, 4));
        assert!(clock.advance(start + Duration::from_millis(32), 4));
        assert!(!clock.advance(start + Duration::from_millis(33), 4));
        assert!(clock.advance(start + Duration::from_millis(34), 5));
    }

    #[test]
    fn upload_rounds_and_rejected_flush() {
        let c = Cancel::default();
        let mut u = Upload::new(&c, 10);
        let mut flushes = 0;
        for n in [2, 8, 11, 6, 3] {
            u.charge(n, || {
                flushes += 1;
                Ok(())
            })
            .unwrap();
        }
        assert_eq!((u.rounds, u.largest, u.oversized, flushes), (3, 11, 1, 2));
        assert!(u
            .charge(5, || Err(gwe_rhi::RhiError::Backend("failed".into())))
            .is_err());
        assert_eq!(u.rounds, 3);
        assert!(u.check().is_err());
        assert!(u.charge(1, || panic!("failed queue should not be retried")).is_err());
        assert_eq!(u.bytes, 30);
    }

    #[test]
    fn cancelled_upload_stops_before_another_resource_is_admitted() {
        let c = Cancel::default();
        let mut u = Upload::new(&c, 16);
        u.charge(16, || unreachable!()).unwrap();
        assert!(u.charge(4, || {
            c.cancel();
            Ok(())
        }).is_err());
        assert_eq!((u.bytes, u.rounds), (16, 1));
        assert!(u.check().is_err());
    }

    #[test]
    fn cancelled_upload_does_not_need_a_redraw_after_close() {
        let c = Cancel {
            frame: Some(Arc::new(AtomicU64::new(7))),
            ..Cancel::default()
        };
        let mut u = Upload::new(&c, 16);
        // The last world round has room for a small attachment. A whole
        // texture over the limit must wait for a new round, even if it is
        // the first texture of a new asset class.
        u.charge(12, || unreachable!()).unwrap();
        u.charge(4, || unreachable!()).unwrap();
        let (flushed, waiting) = mpsc::sync_channel(0);
        let (done, result) = mpsc::sync_channel(1);
        let job = std::thread::spawn(move || {
            let admission = u.charge(64, || {
                flushed.send(()).unwrap();
                Ok(())
            });
            done.send((admission, u.bytes, u.rounds)).unwrap();
        });
        waiting.recv_timeout(Duration::from_secs(5)).unwrap();
        c.cancel();
        let (admission, bytes, rounds) = result.recv_timeout(Duration::from_secs(5)).unwrap();
        job.join().unwrap();
        assert!(admission.is_err());
        assert_eq!((bytes, rounds), (16, 1));
    }

    #[test]
    fn cancellation_during_read_rejects_late_bytes_and_retry_is_independent() {
        let token = Cancel::default();
        struct Late(Cancel);
        impl Read for Late {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                self.0.stopped.store(true, Ordering::Release);
                buf.fill(0);
                Ok(buf.len())
            }
        }
        let source = Late(token.clone());
        assert!(token.read_exact(source, 1).is_err());
        assert_eq!(Cancel::default().read_exact(&b"a"[..], 1).unwrap(), b"a");
        assert!(Cancel::default().read_exact(&b"a"[..], 2).is_err());
    }
}
