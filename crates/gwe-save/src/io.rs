//! Background slot writer (plan 53 S1): one IO thread that writes already
//! encoded containers to disk off the frame.
//!
//! # Model
//!
//! * Encoding stays on the caller ([`SlotManager::encode_for_slot`], one
//!   encode per save); the immutable [`EncodedSlot`] bytes are handed to
//!   [`SlotIo`] and written by a single worker thread.
//! * The worker writes a temporary `.part` file in the slot directory,
//!   `fsync`s it, then renames it over the target ([`SlotManager::write_encoded`]).
//!   Success is only reported after the rename; a failure leaves the previous
//!   slot file intact and removes the temporary file.
//! * A single worker thread means jobs are written in FIFO submission order
//!   and never interleave, so two saves of the same slot always land in
//!   submission order (the later one wins) and a slot file is never seen half
//!   written (the rename is atomic).
//! * The queue is bounded by a job count ([`DEFAULT_MAX_PENDING`], 4) and by
//!   total pending bytes ([`DEFAULT_MAX_PENDING_BYTES`], 64 MiB).
//!   [`SaveKind::Mandatory`] jobs wait for space, [`SaveKind::Autosave`] jobs
//!   never block the frame: they coalesce into an unstarted pending autosave
//!   of the same slot, and are rejected with [`SubmitError::QueueFull`] when
//!   the queue is full and cannot coalesce.
//! * Only autosaves coalesce and only before they start; a mandatory save is
//!   never replaced. A queued autosave is replaced in place by a newer
//!   autosave of the same slot (the older bytes are dropped, the job keeps its
//!   queue position and id).
//! * [`SlotIo::flush`] waits until every queued job is written; dropping the
//!   writer flushes and joins the thread, so pending saves finish at exit.
//! * [`SlotIo::wait_slot`] lets a reader (slot load) wait for a pending write
//!   of one slot with a bounded timeout instead of reading stale bytes.
//! * [`SlotIo::stats`] exposes counters (submitted / written / failed /
//!   coalesced / rejected / pending / max pending / bytes) and timings (queue
//!   wait and write, total and max).
//! * [`SlotIo::set_hooks`] is test instrumentation: an artificial write delay
//!   (slow disk) and a failure injected after the temporary file is synced and
//!   before the rename (the previous file must stay intact).

use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::slot::{EncodedSlot, SlotError, SlotInfo, SlotManager};

/// Default maximum number of pending write jobs (queued + in progress).
pub const DEFAULT_MAX_PENDING: usize = 4;
/// Default maximum number of pending bytes across queued + in progress jobs.
pub const DEFAULT_MAX_PENDING_BYTES: u64 = 64 * 1024 * 1024;
/// Number of finished job outcomes kept for [`SlotIo::wait`].
pub const MAX_RETAINED_OUTCOMES: usize = 64;

/// Identifier of a submitted write job (unique per [`SlotIo`]).
pub type JobId = u64;

/// Priority class of a write job.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SaveKind {
    /// Manual / quick / exit save: waits for queue space, is never coalesced.
    Mandatory,
    /// Periodic autosave: never blocks, coalesces with an unstarted autosave of
    /// the same slot, may be rejected when the queue is full.
    Autosave,
}

impl SaveKind {
    /// Whether a newer job of this kind replaces an unstarted queued job of
    /// the same slot.
    pub fn coalesces(self) -> bool {
        matches!(self, SaveKind::Autosave)
    }
}

/// Test / measurement instrumentation of the IO worker.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct IoHooks {
    /// Artificial delay before each write (simulates a slow disk).
    pub write_delay: Duration,
    /// When `true`, every write fails after the temporary file is synced and
    /// before the rename (simulates a failing disk; the previous slot file
    /// stays intact).
    pub fail_before_rename: bool,
}

/// Result of a finished write job.
#[derive(Clone, Debug, PartialEq)]
pub enum JobStatus {
    /// Written and renamed over the slot file.
    Written(SlotInfo),
    /// The write failed; the previous slot file (if any) is intact.
    Failed(SlotError),
}

/// Outcome of one finished job ([`SlotIo::wait`] / completion sink).
#[derive(Clone, Debug, PartialEq)]
pub struct JobOutcome {
    /// Job identifier returned by `submit`.
    pub id: JobId,
    /// Slot name.
    pub slot: String,
    /// Priority class the job was submitted with.
    pub kind: SaveKind,
    /// Written or failed.
    pub status: JobStatus,
    /// Encoded size in bytes.
    pub bytes: u64,
    /// Time from submit to the start of the write (ms).
    pub queue_wait_ms: f64,
    /// Time of the disk write itself (temp file + fsync + rename, ms).
    pub write_ms: f64,
}

impl JobOutcome {
    /// `true` when the slot file was written.
    pub fn is_written(&self) -> bool {
        matches!(self.status, JobStatus::Written(_))
    }

    /// The written [`SlotInfo`], when the job succeeded.
    pub fn slot_info(&self) -> Option<&SlotInfo> {
        match &self.status {
            JobStatus::Written(info) => Some(info),
            JobStatus::Failed(_) => None,
        }
    }

    /// The write error, when the job failed.
    pub fn error(&self) -> Option<&SlotError> {
        match &self.status {
            JobStatus::Failed(error) => Some(error),
            JobStatus::Written(_) => None,
        }
    }
}

/// Why a job could not be queued.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SubmitError {
    /// The queue is full (job count or byte limit) and the job cannot
    /// coalesce; only returned by [`SlotIo::try_submit`].
    QueueFull,
    /// The writer is shutting down.
    Closed,
}

impl std::fmt::Display for SubmitError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SubmitError::QueueFull => write!(f, "save write queue is full"),
            SubmitError::Closed => write!(f, "save writer is shut down"),
        }
    }
}

impl std::error::Error for SubmitError {}

/// Why [`SlotIo::wait_slot`] gave up.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum WaitSlotError {
    /// A pending write of the slot did not finish within the timeout.
    Timeout {
        /// Milliseconds waited.
        waited_ms: f64,
    },
}

impl std::fmt::Display for WaitSlotError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            WaitSlotError::Timeout { waited_ms } => write!(
                f,
                "a pending write of this slot did not finish within {waited_ms:.0} ms"
            ),
        }
    }
}

impl std::error::Error for WaitSlotError {}

/// Counters and timings of a [`SlotIo`] (snapshot, cheap to read per frame).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct IoStats {
    /// Jobs accepted by `submit` / `try_submit` (including coalesced ones).
    pub submitted: u64,
    /// Jobs written and renamed successfully.
    pub written: u64,
    /// Jobs whose write failed.
    pub failed: u64,
    /// Autosaves that replaced an unstarted queued autosave of the same slot.
    pub coalesced: u64,
    /// Autosaves rejected because the queue was full.
    pub rejected_full: u64,
    /// Pending jobs right now (queued + in progress).
    pub pending: usize,
    /// Pending bytes right now (queued + in progress).
    pub pending_bytes: u64,
    /// Highest `pending` observed.
    pub max_pending: usize,
    /// Total bytes written.
    pub bytes_written: u64,
    /// Sum of queue waits (ms).
    pub total_queue_wait_ms: f64,
    /// Longest queue wait (ms).
    pub max_queue_wait_ms: f64,
    /// Sum of write times (ms).
    pub total_write_ms: f64,
    /// Longest write (ms).
    pub max_write_ms: f64,
    /// Queue wait of the last finished job (ms).
    pub last_queue_wait_ms: f64,
    /// Write time of the last finished job (ms).
    pub last_write_ms: f64,
}

/// Completion sink called by the IO thread for every finished job (outside
/// the queue lock). The application uses it to log results.
pub type CompletionSink = Arc<dyn Fn(&JobOutcome) + Send + Sync>;

/// How long [`SlotIo::submit_inner`] waits for a free queue slot.
#[derive(Clone, Copy, Debug)]
enum WaitMode {
    /// Never wait: a full queue rejects the job immediately.
    Never,
    /// Wait until a queue slot frees up (mandatory saves at exit / on the CLI).
    Forever,
    /// Wait until `deadline`, then reject (bounded frame-side wait).
    Until(Instant),
}

struct PendingJob {
    id: JobId,
    kind: SaveKind,
    encoded: EncodedSlot,
    submitted_at: Instant,
}

struct State {
    queue: VecDeque<PendingJob>,
    running: Option<(JobId, String)>,
    /// Encoded bytes of the job currently being written.
    running_bytes: u64,
    outcomes: BTreeMap<JobId, JobOutcome>,
    next_id: JobId,
    closing: bool,
    hooks: IoHooks,
    sink: Option<CompletionSink>,
    stats: IoStats,
}

impl State {
    fn pending(&self) -> usize {
        self.queue.len() + usize::from(self.running.is_some())
    }

    fn pending_bytes(&self) -> u64 {
        let queued: u64 = self
            .queue
            .iter()
            .map(|job| job.encoded.bytes.len() as u64)
            .sum();
        queued + self.running_bytes
    }

    fn pending_for_slot(&self, slot: &str) -> usize {
        let queued = self
            .queue
            .iter()
            .filter(|job| job.encoded.slot == slot)
            .count();
        let running = self
            .running
            .as_ref()
            .is_some_and(|(_, running_slot)| running_slot == slot);
        queued + usize::from(running)
    }

    fn store_outcome(&mut self, outcome: JobOutcome) {
        self.outcomes.insert(outcome.id, outcome);
        while self.outcomes.len() > MAX_RETAINED_OUTCOMES {
            let Some(oldest) = self.outcomes.keys().next().copied() else {
                break;
            };
            self.outcomes.remove(&oldest);
        }
    }
}

struct Inner {
    manager: SlotManager,
    capacity: usize,
    max_pending_bytes: u64,
    state: Mutex<State>,
    /// Signalled when work is available or the writer closes (worker waits).
    work: Condvar,
    /// Signalled on completion, queue space and shutdown (callers wait).
    done: Condvar,
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poison| poison.into_inner())
}

/// Background slot writer: a bounded queue plus one IO thread.
///
/// Dropping the writer flushes every pending job and joins the thread.
pub struct SlotIo {
    inner: Arc<Inner>,
    worker: Option<JoinHandle<()>>,
}

impl std::fmt::Debug for SlotIo {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SlotIo")
            .field("capacity", &self.inner.capacity)
            .field("max_pending_bytes", &self.inner.max_pending_bytes)
            .field("pending", &self.pending())
            .finish()
    }
}

impl SlotIo {
    /// Writer for `manager` with [`DEFAULT_MAX_PENDING`] jobs and
    /// [`DEFAULT_MAX_PENDING_BYTES`] pending bytes.
    pub fn new(manager: SlotManager) -> Self {
        Self::with_limits(manager, DEFAULT_MAX_PENDING, DEFAULT_MAX_PENDING_BYTES)
    }

    /// Writer with an explicit job-count limit (at least 1) and byte limit.
    pub fn with_limits(manager: SlotManager, capacity: usize, max_pending_bytes: u64) -> Self {
        let inner = Arc::new(Inner {
            manager,
            capacity: capacity.max(1),
            max_pending_bytes: max_pending_bytes.max(1),
            state: Mutex::new(State {
                queue: VecDeque::new(),
                running: None,
                running_bytes: 0,
                outcomes: BTreeMap::new(),
                next_id: 1,
                closing: false,
                hooks: IoHooks::default(),
                sink: None,
                stats: IoStats::default(),
            }),
            work: Condvar::new(),
            done: Condvar::new(),
        });
        let worker_inner = Arc::clone(&inner);
        let worker = std::thread::Builder::new()
            .name("gwe-slot-io".to_owned())
            .spawn(move || worker_loop(worker_inner))
            .ok();
        if worker.is_none() {
            // The thread could not be started: refuse work instead of letting
            // a blocking `submit` wait for a worker that does not exist.
            lock(&inner.state).closing = true;
        }
        Self { inner, worker }
    }

    /// The slot manager the writer writes through.
    pub fn manager(&self) -> &SlotManager {
        &self.inner.manager
    }

    /// Installs a completion sink called for every finished job (outside the
    /// queue lock).
    pub fn set_completion_sink(&self, sink: Option<CompletionSink>) {
        lock(&self.inner.state).sink = sink;
    }

    /// Replaces the test / measurement hooks.
    pub fn set_hooks(&self, hooks: IoHooks) {
        lock(&self.inner.state).hooks = hooks;
    }

    /// Current test / measurement hooks.
    pub fn hooks(&self) -> IoHooks {
        lock(&self.inner.state).hooks.clone()
    }

    /// Submits `encoded` and waits (without a deadline) for queue space when
    /// the queue is full — for mandatory saves at exit / on the CLI, where
    /// blocking is acceptable.
    ///
    /// Autosave jobs coalesce with an unstarted queued autosave of the same
    /// slot instead of waiting; mandatory jobs never coalesce.
    pub fn submit(&self, kind: SaveKind, encoded: EncodedSlot) -> Result<JobId, SubmitError> {
        self.submit_inner(kind, encoded, WaitMode::Forever)
    }

    /// Non-blocking [`SlotIo::submit`]: returns [`SubmitError::QueueFull`]
    /// when the queue is full (after trying to coalesce an autosave).
    pub fn try_submit(&self, kind: SaveKind, encoded: EncodedSlot) -> Result<JobId, SubmitError> {
        self.submit_inner(kind, encoded, WaitMode::Never)
    }

    /// [`SlotIo::submit`] with a bounded wait for queue space: waits at most
    /// `timeout` for a free queue slot and then returns
    /// [`SubmitError::QueueFull`] (a frame-side mandatory save must not stall
    /// the frame for an unbounded time on a stuck disk).
    pub fn submit_with_timeout(
        &self,
        kind: SaveKind,
        encoded: EncodedSlot,
        timeout: Duration,
    ) -> Result<JobId, SubmitError> {
        self.submit_inner(kind, encoded, WaitMode::Until(Instant::now() + timeout))
    }

    fn submit_inner(
        &self,
        kind: SaveKind,
        encoded: EncodedSlot,
        wait: WaitMode,
    ) -> Result<JobId, SubmitError> {
        let bytes = encoded.bytes.len() as u64;
        let mut state = lock(&self.inner.state);
        loop {
            if state.closing {
                return Err(SubmitError::Closed);
            }
            // Coalesce: a newer autosave replaces an unstarted queued autosave
            // of the same slot (keeps its queue position and id).
            if kind.coalesces() {
                let existing = state
                    .queue
                    .iter()
                    .position(|job| job.kind.coalesces() && job.encoded.slot == encoded.slot);
                if let Some(index) = existing {
                    let job = &mut state.queue[index];
                    job.encoded = encoded;
                    job.submitted_at = Instant::now();
                    let id = job.id;
                    state.stats.submitted += 1;
                    state.stats.coalesced += 1;
                    state.stats.pending = state.pending();
                    state.stats.pending_bytes = state.pending_bytes();
                    return Ok(id);
                }
            }
            let fits_count = state.queue.len() < self.inner.capacity;
            // An oversized single job is still accepted when the queue is
            // empty, otherwise it would never fit and a mandatory save would
            // wait forever.
            let fits_bytes = state.pending_bytes() + bytes <= self.inner.max_pending_bytes
                || state.queue.is_empty();
            if fits_count && fits_bytes {
                let id = state.next_id;
                state.next_id += 1;
                state.queue.push_back(PendingJob {
                    id,
                    kind,
                    encoded,
                    submitted_at: Instant::now(),
                });
                state.stats.submitted += 1;
                state.stats.pending = state.pending();
                state.stats.pending_bytes = state.pending_bytes();
                state.stats.max_pending = state.stats.max_pending.max(state.stats.pending);
                drop(state);
                self.inner.work.notify_one();
                return Ok(id);
            }
            match wait {
                WaitMode::Never => {
                    state.stats.rejected_full += 1;
                    return Err(SubmitError::QueueFull);
                }
                WaitMode::Forever => {
                    state = self
                        .inner
                        .done
                        .wait(state)
                        .unwrap_or_else(|poison| poison.into_inner());
                }
                WaitMode::Until(deadline) => {
                    let now = Instant::now();
                    if now >= deadline {
                        state.stats.rejected_full += 1;
                        return Err(SubmitError::QueueFull);
                    }
                    let (guard, _) = self
                        .inner
                        .done
                        .wait_timeout(state, deadline - now)
                        .unwrap_or_else(|poison| poison.into_inner());
                    state = guard;
                }
            }
        }
    }

    /// Waits for the outcome of job `id` (blocks until it finishes).
    ///
    /// Returns `None` when the job is unknown or its outcome was already
    /// pruned ([`MAX_RETAINED_OUTCOMES`]).
    pub fn wait(&self, id: JobId) -> Option<JobOutcome> {
        let mut state = lock(&self.inner.state);
        loop {
            if let Some(outcome) = state.outcomes.get(&id) {
                return Some(outcome.clone());
            }
            let known = state.running.as_ref().is_some_and(|(run, _)| *run == id)
                || state.queue.iter().any(|job| job.id == id);
            if !known {
                return None;
            }
            state = self
                .inner
                .done
                .wait(state)
                .unwrap_or_else(|poison| poison.into_inner());
        }
    }

    /// Waits until every queued job is written and returns the final stats.
    pub fn flush(&self) -> IoStats {
        let mut state = lock(&self.inner.state);
        while state.pending() > 0 {
            state = self
                .inner
                .done
                .wait(state)
                .unwrap_or_else(|poison| poison.into_inner());
        }
        state.stats
    }

    /// Waits (bounded by `timeout`) until no job of `slot` is queued or being
    /// written, so a reader does not observe a stale slot file.
    pub fn wait_slot(&self, slot: &str, timeout: Duration) -> Result<(), WaitSlotError> {
        let started = Instant::now();
        let deadline = started + timeout;
        let mut state = lock(&self.inner.state);
        loop {
            if state.pending_for_slot(slot) == 0 {
                return Ok(());
            }
            let now = Instant::now();
            if now >= deadline {
                return Err(WaitSlotError::Timeout {
                    waited_ms: started.elapsed().as_secs_f64() * 1000.0,
                });
            }
            let (guard, _) = self
                .inner
                .done
                .wait_timeout(state, deadline - now)
                .unwrap_or_else(|poison| poison.into_inner());
            state = guard;
        }
    }

    /// Number of pending jobs (queued + in progress).
    pub fn pending(&self) -> usize {
        lock(&self.inner.state).pending()
    }

    /// Number of pending jobs (queued + in progress) for `slot`.
    pub fn pending_for_slot(&self, slot: &str) -> usize {
        lock(&self.inner.state).pending_for_slot(slot)
    }

    /// Pending bytes (queued + in progress).
    pub fn pending_bytes(&self) -> u64 {
        lock(&self.inner.state).pending_bytes()
    }

    /// Snapshot of the counters and timings.
    pub fn stats(&self) -> IoStats {
        let mut state = lock(&self.inner.state);
        state.stats.pending = state.pending();
        state.stats.pending_bytes = state.pending_bytes();
        state.stats
    }

    /// Flushes every pending job and stops the IO thread (idempotent).
    pub fn shutdown(mut self) {
        self.stop();
    }

    fn stop(&mut self) {
        {
            let mut state = lock(&self.inner.state);
            state.closing = true;
        }
        self.inner.work.notify_all();
        self.inner.done.notify_all();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

impl Drop for SlotIo {
    fn drop(&mut self) {
        // Pending mandatory / autosave jobs are finished before the writer
        // goes away: an exiting application never loses a queued save.
        self.stop();
    }
}

fn worker_loop(inner: Arc<Inner>) {
    loop {
        let job = {
            let mut state = lock(&inner.state);
            loop {
                if let Some(job) = state.queue.pop_front() {
                    state.running = Some((job.id, job.encoded.slot.clone()));
                    state.running_bytes = job.encoded.bytes.len() as u64;
                    state.stats.pending = state.pending();
                    state.stats.pending_bytes = state.pending_bytes();
                    break Some(job);
                }
                if state.closing {
                    break None;
                }
                state = inner
                    .work
                    .wait(state)
                    .unwrap_or_else(|poison| poison.into_inner());
            }
        };
        let Some(job) = job else {
            // Closing and the queue is drained: wake every waiter.
            {
                let mut state = lock(&inner.state);
                state.running = None;
                state.running_bytes = 0;
            }
            inner.done.notify_all();
            return;
        };
        let started = Instant::now();
        let queue_wait_ms = started
            .saturating_duration_since(job.submitted_at)
            .as_secs_f64()
            * 1000.0;
        // The injected slow-disk delay counts as write time (it simulates the
        // disk, not queue wait).
        let write_started = Instant::now();
        let hooks = lock(&inner.state).hooks.clone();
        if !hooks.write_delay.is_zero() {
            std::thread::sleep(hooks.write_delay);
        }
        let result = if hooks.fail_before_rename {
            inner.manager.write_encoded_with_hook(&job.encoded, &mut || {
                Err(std::io::Error::new(
                    std::io::ErrorKind::Other,
                    "injected write failure before rename",
                ))
            })
        } else {
            inner.manager.write_encoded(&job.encoded)
        };
        let write_ms = write_started.elapsed().as_secs_f64() * 1000.0;
        let status = match result {
            Ok(info) => JobStatus::Written(info),
            Err(error) => JobStatus::Failed(error),
        };
        let outcome = JobOutcome {
            id: job.id,
            slot: job.encoded.slot.clone(),
            kind: job.kind,
            status,
            bytes: job.encoded.bytes.len() as u64,
            queue_wait_ms,
            write_ms,
        };
        // The completion sink runs before the job is marked finished: a waiter
        // (`wait` / `flush`) that returns has already seen the sink, so the
        // host mailbox / log line of the job is populated by then.
        let sink = lock(&inner.state).sink.clone();
        if let Some(sink) = sink {
            sink(&outcome);
        }
        {
            let mut state = lock(&inner.state);
            state.running = None;
            state.running_bytes = 0;
            match &outcome.status {
                JobStatus::Written(_) => {
                    state.stats.written += 1;
                    state.stats.bytes_written += outcome.bytes;
                }
                JobStatus::Failed(_) => state.stats.failed += 1,
            }
            state.stats.total_queue_wait_ms += queue_wait_ms;
            state.stats.max_queue_wait_ms = state.stats.max_queue_wait_ms.max(queue_wait_ms);
            state.stats.last_queue_wait_ms = queue_wait_ms;
            state.stats.total_write_ms += write_ms;
            state.stats.max_write_ms = state.stats.max_write_ms.max(write_ms);
            state.stats.last_write_ms = write_ms;
            state.stats.pending = state.pending();
            state.stats.pending_bytes = state.pending_bytes();
            state.store_outcome(outcome.clone());
        }
        inner.done.notify_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::container::{SaveFile, SaveMetadata, Section};
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::Mutex;

    static NEXT_DIR: AtomicU64 = AtomicU64::new(0);

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "gwe-save-io-{}-{}-{}",
                std::process::id(),
                tag,
                NEXT_DIR.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = std::fs::remove_dir_all(&dir);
            Self(dir)
        }

        fn manager(&self) -> SlotManager {
            SlotManager::new(self.0.join("saves"))
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn metadata(slot: &str, tick: u64) -> SaveMetadata {
        SaveMetadata {
            slot: slot.to_owned(),
            display_name: slot.to_owned(),
            level: "factory".to_owned(),
            fingerprint: [3u8; 16],
            tick,
            game_time_ms: tick * 16,
            hours: 0.1,
            saved_at_ms: 1_766_000_000_000 + tick,
            engine_version: "gwe test".to_owned(),
        }
    }

    fn file_for(slot: &str, tick: u64, payload: &[u8]) -> SaveFile {
        let mut file = SaveFile::new(metadata(slot, tick));
        file.set_section(Section::new("World/Sim", 1, payload.to_vec()))
            .unwrap();
        file
    }

    fn encoded(manager: &SlotManager, slot: &str, tick: u64, payload: &[u8]) -> EncodedSlot {
        manager
            .encode_for_slot(slot, &file_for(slot, tick, payload))
            .unwrap()
    }

    fn slow(delay_ms: u64) -> IoHooks {
        IoHooks {
            write_delay: Duration::from_millis(delay_ms),
            fail_before_rename: false,
        }
    }

    fn part_files(manager: &SlotManager) -> Vec<String> {
        match std::fs::read_dir(manager.dir()) {
            Ok(entries) => entries
                .filter_map(|entry| entry.ok())
                .filter(|entry| entry.path().extension().and_then(|e| e.to_str()) == Some("part"))
                .map(|entry| entry.file_name().to_string_lossy().into_owned())
                .collect(),
            Err(_) => Vec::new(),
        }
    }

    #[test]
    fn background_write_returns_before_the_disk_does() {
        let temp = TempDir::new("bg");
        let manager = temp.manager();
        let io = SlotIo::new(manager.clone());
        io.set_hooks(slow(150));
        let payload = vec![7u8; 256 * 1024];
        let enc = encoded(&manager, "quick", 7, &payload);
        let encoded_bytes = enc.bytes.len() as u64;
        let started = Instant::now();
        let id = io.submit(SaveKind::Mandatory, enc).unwrap();
        let submit_ms = started.elapsed().as_secs_f64() * 1000.0;
        assert!(
            submit_ms < 100.0,
            "submit must not wait for the 150 ms write (took {submit_ms:.2} ms)"
        );
        let outcome = io.wait(id).expect("outcome");
        assert!(outcome.is_written(), "{outcome:?}");
        assert_eq!(outcome.bytes, encoded_bytes);
        assert!(
            outcome.write_ms >= 150.0,
            "write waited for the injected delay: {}",
            outcome.write_ms
        );
        // Success is only reported after the rename: the file is there.
        let loaded = manager.load("quick").expect("load");
        assert_eq!(loaded.metadata.tick, 7);
        let stats = io.stats();
        assert_eq!(stats.submitted, 1);
        assert_eq!(stats.written, 1);
        assert_eq!(stats.failed, 0);
        assert_eq!(stats.bytes_written, encoded_bytes);
        assert_eq!(stats.pending, 0);
        assert!(stats.max_write_ms >= 150.0);
        assert_eq!(stats.last_write_ms, outcome.write_ms);
        assert!(part_files(&manager).is_empty());
        println!(
            "slot io: submit {submit_ms:.3} ms, queue wait {:.3} ms, write {:.3} ms (injected 150 ms), {} bytes",
            outcome.queue_wait_ms, outcome.write_ms, outcome.bytes
        );
    }

    #[test]
    fn two_saves_of_one_slot_keep_order_and_never_interleave() {
        let temp = TempDir::new("order");
        let manager = temp.manager();
        let io = SlotIo::new(manager.clone());
        io.set_hooks(slow(20));
        let order: Arc<Mutex<Vec<JobId>>> = Arc::new(Mutex::new(Vec::new()));
        let sink_order = Arc::clone(&order);
        io.set_completion_sink(Some(Arc::new(move |outcome: &JobOutcome| {
            sink_order.lock().unwrap().push(outcome.id);
        })));
        let first = io
            .submit(SaveKind::Mandatory, encoded(&manager, "quick", 1, &[1u8; 4096]))
            .unwrap();
        let second = io
            .submit(SaveKind::Mandatory, encoded(&manager, "quick", 2, &[2u8; 4096]))
            .unwrap();
        let o1 = io.wait(first).unwrap();
        let o2 = io.wait(second).unwrap();
        assert!(o1.is_written() && o2.is_written());
        assert_eq!(*order.lock().unwrap(), vec![first, second]);
        // The later save wins and the file is always a complete container.
        let loaded = manager.load("quick").expect("load");
        assert_eq!(loaded.metadata.tick, 2);
        assert_eq!(loaded.section_bytes("World/Sim"), Some(&[2u8; 4096][..]));
        assert_eq!(io.stats().written, 2);
        assert!(part_files(&manager).is_empty());
    }

    #[test]
    fn autosaves_coalesce_but_mandatory_saves_do_not() {
        let temp = TempDir::new("coalesce");
        let manager = temp.manager();
        let io = SlotIo::new(manager.clone());
        io.set_hooks(slow(80));
        // Occupy the worker so both autosaves stay queued.
        let busy = io
            .submit(SaveKind::Mandatory, encoded(&manager, "other", 1, &[0u8; 16]))
            .unwrap();
        let a1 = io
            .try_submit(SaveKind::Autosave, encoded(&manager, "autosave", 10, &[1u8; 32]))
            .unwrap();
        let a2 = io
            .try_submit(SaveKind::Autosave, encoded(&manager, "autosave", 11, &[2u8; 32]))
            .unwrap();
        assert_eq!(a1, a2, "a queued autosave is replaced in place");
        let stats = io.stats();
        assert_eq!(stats.coalesced, 1);
        assert_eq!(stats.submitted, 3);
        assert_eq!(stats.pending, 2, "running job + one queued autosave");
        io.wait(busy).unwrap();
        io.flush();
        let loaded = manager.load("autosave").expect("autosave");
        assert_eq!(loaded.metadata.tick, 11, "the newer autosave wins");
        assert_eq!(loaded.section_bytes("World/Sim"), Some(&[2u8; 32][..]));
        assert_eq!(io.stats().written, 2, "the superseded bytes were never written");
        assert_eq!(io.stats().coalesced, 1);

        // Mandatory saves are never coalesced, even for the same slot.
        let temp2 = TempDir::new("coalesce-mandatory");
        let manager2 = temp2.manager();
        let io2 = SlotIo::new(manager2.clone());
        io2.set_hooks(slow(60));
        let m1 = io2
            .submit(SaveKind::Mandatory, encoded(&manager2, "quick", 1, &[1u8; 16]))
            .unwrap();
        let m2 = io2
            .submit(SaveKind::Mandatory, encoded(&manager2, "quick", 2, &[2u8; 16]))
            .unwrap();
        assert_ne!(m1, m2);
        assert!(io2.wait(m1).unwrap().is_written());
        assert!(io2.wait(m2).unwrap().is_written());
        assert_eq!(io2.stats().coalesced, 0);
        assert_eq!(io2.stats().written, 2);
        assert_eq!(manager2.load("quick").unwrap().metadata.tick, 2);
    }

    #[test]
    fn bounded_queue_rejects_autosaves_and_blocks_mandatory_submits() {
        let temp = TempDir::new("bounded");
        let manager = temp.manager();
        let io = SlotIo::with_limits(manager.clone(), 1, DEFAULT_MAX_PENDING_BYTES);
        io.set_hooks(slow(120));
        let running = io
            .submit(SaveKind::Mandatory, encoded(&manager, "a", 1, &[0u8; 8]))
            .unwrap();
        // Let the worker pick the first job up so the single queue slot is free.
        std::thread::sleep(Duration::from_millis(30));
        let queued = io
            .try_submit(SaveKind::Mandatory, encoded(&manager, "b", 1, &[0u8; 8]))
            .unwrap();
        assert_eq!(
            io.try_submit(SaveKind::Autosave, encoded(&manager, "c", 1, &[0u8; 8])),
            Err(SubmitError::QueueFull)
        );
        assert_eq!(io.stats().rejected_full, 1);
        assert_eq!(io.stats().pending, 2);
        // A mandatory submit waits for space instead of failing.
        let started = Instant::now();
        let late = io
            .submit(SaveKind::Mandatory, encoded(&manager, "d", 1, &[0u8; 8]))
            .unwrap();
        let waited = started.elapsed();
        assert!(
            waited >= Duration::from_millis(50),
            "mandatory submit should wait for queue space, waited {waited:?}"
        );
        for id in [running, queued, late] {
            assert!(io.wait(id).unwrap().is_written());
        }
        io.flush();
        let stats = io.stats();
        assert_eq!(stats.written, 3);
        assert_eq!(stats.pending, 0);
        assert_eq!(stats.max_pending, 2);
        assert!(!manager.exists("c").unwrap());
    }

    #[test]
    fn failed_write_keeps_the_previous_slot_and_leaves_no_temp_files() {
        let temp = TempDir::new("fail");
        let manager = temp.manager();
        let io = SlotIo::new(manager.clone());
        let good = io
            .submit(SaveKind::Mandatory, encoded(&manager, "quick", 1, &[1u8; 64]))
            .unwrap();
        assert!(io.wait(good).unwrap().is_written());
        let path = manager.path_for("quick").unwrap();
        let before = std::fs::read(&path).unwrap();
        io.set_hooks(IoHooks {
            write_delay: Duration::ZERO,
            fail_before_rename: true,
        });
        let failed = io
            .submit(SaveKind::Mandatory, encoded(&manager, "quick", 2, &[2u8; 64]))
            .unwrap();
        let outcome = io.wait(failed).unwrap();
        assert!(!outcome.is_written());
        assert!(outcome.error().is_some(), "{outcome:?}");
        assert_eq!(
            std::fs::read(&path).unwrap(),
            before,
            "the previous slot file stays intact"
        );
        assert!(part_files(&manager).is_empty(), "temporary file removed");
        let stats = io.stats();
        assert_eq!(stats.written, 1);
        assert_eq!(stats.failed, 1);
        assert_eq!(manager.load("quick").unwrap().metadata.tick, 1);
        // The writer keeps working after a failure.
        io.set_hooks(IoHooks::default());
        let repaired = io
            .submit(SaveKind::Mandatory, encoded(&manager, "quick", 3, &[3u8; 64]))
            .unwrap();
        assert!(io.wait(repaired).unwrap().is_written());
        assert_eq!(manager.load("quick").unwrap().metadata.tick, 3);
    }

    #[test]
    fn drop_flushes_pending_writes() {
        let temp = TempDir::new("flush");
        let manager = temp.manager();
        {
            let io = SlotIo::new(manager.clone());
            io.set_hooks(slow(40));
            io.submit(SaveKind::Mandatory, encoded(&manager, "a", 1, &[0u8; 16]))
                .unwrap();
            io.submit(SaveKind::Autosave, encoded(&manager, "autosave", 2, &[0u8; 16]))
                .unwrap();
            assert_eq!(io.pending(), 2);
            // Dropped without an explicit flush: the writer drains the queue.
        }
        assert!(manager.exists("a").unwrap());
        assert!(manager.exists("autosave").unwrap());
        assert_eq!(manager.load("autosave").unwrap().metadata.tick, 2);
        assert!(part_files(&manager).is_empty());
    }

    #[test]
    fn wait_slot_waits_for_a_pending_write_and_times_out() {
        let temp = TempDir::new("wait-slot");
        let manager = temp.manager();
        let io = SlotIo::new(manager.clone());
        io.set_hooks(slow(120));
        io.submit(SaveKind::Mandatory, encoded(&manager, "quick", 5, &[5u8; 32]))
            .unwrap();
        let started = Instant::now();
        io.wait_slot("quick", Duration::from_secs(5)).unwrap();
        assert!(started.elapsed() >= Duration::from_millis(60));
        assert_eq!(manager.load("quick").unwrap().metadata.tick, 5);
        // A slot without pending writes returns immediately.
        io.wait_slot("other", Duration::from_millis(1)).unwrap();
        // A pending write slower than the timeout is reported, not ignored.
        io.set_hooks(slow(300));
        io.submit(SaveKind::Mandatory, encoded(&manager, "quick", 6, &[6u8; 32]))
            .unwrap();
        match io.wait_slot("quick", Duration::from_millis(20)) {
            Err(WaitSlotError::Timeout { waited_ms }) => assert!(waited_ms >= 20.0, "{waited_ms}"),
            other => panic!("expected a timeout, got {other:?}"),
        }
        io.flush();
        assert_eq!(manager.load("quick").unwrap().metadata.tick, 6);
    }

    #[test]
    fn submit_with_timeout_bounds_the_wait_for_queue_space() {
        let temp = TempDir::new("bounded-wait");
        let manager = temp.manager();
        let io = SlotIo::with_limits(manager.clone(), 1, DEFAULT_MAX_PENDING_BYTES);
        io.set_hooks(slow(120));
        let running = io
            .submit(SaveKind::Mandatory, encoded(&manager, "a", 1, &[0u8; 8]))
            .unwrap();
        // Let the worker pick the first job up so the single queue slot is free.
        std::thread::sleep(Duration::from_millis(30));
        let queued = io
            .try_submit(SaveKind::Mandatory, encoded(&manager, "b", 1, &[0u8; 8]))
            .unwrap();
        // Queue full: the bounded submit gives up after the timeout.
        let started = Instant::now();
        let rejected = io.submit_with_timeout(
            SaveKind::Mandatory,
            encoded(&manager, "c", 1, &[0u8; 8]),
            Duration::from_millis(40),
        );
        let waited = started.elapsed();
        assert_eq!(rejected, Err(SubmitError::QueueFull));
        assert!(waited >= Duration::from_millis(35), "waited {waited:?}");
        assert!(waited < Duration::from_millis(120), "waited {waited:?}");
        // A timeout long enough for the running write to finish succeeds.
        let started = Instant::now();
        let late = io
            .submit_with_timeout(
                SaveKind::Mandatory,
                encoded(&manager, "d", 1, &[0u8; 8]),
                Duration::from_secs(5),
            )
            .expect("queue space freed in time");
        assert!(started.elapsed() >= Duration::from_millis(40), "did not wait");
        for id in [running, queued, late] {
            assert!(io.wait(id).unwrap().is_written());
        }
        io.flush();
        assert_eq!(io.stats().written, 3);
        assert_eq!(io.stats().rejected_full, 1);
    }
}
