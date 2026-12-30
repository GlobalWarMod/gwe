//! Background slot writer (plan 53 S1; ordered per-slot operations and byte /
//! completion contracts plan 62 Q1/Q2): one IO thread that writes already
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
//! * **Per-slot order and revision (plan 62 Q1).** Every accepted operation of
//!   a slot — write or [`SlotIo::delete_slot`] — gets the next revision of
//!   that slot (`1, 2, 3, ...`) and is executed in acceptance order. A queued
//!   autosave is replaced in place **only when it is the last operation of
//!   that slot** (no later barrier of the slot: no queued manual save, no
//!   delete); otherwise the newer autosave is appended, so a manual save
//!   issued between two autosaves is never overwritten by the older autosave.
//!   A delete is queued like a write, so a pending write of the slot always
//!   lands *before* the delete and cannot resurrect a deleted slot.
//! * [`SlotIo::slot_revision`] / [`SlotIo::wait_slot_revision`] report the
//!   accepted, settled and committed revision of a slot and wait for one
//!   specific revision to settle ([`SlotSettle`]). The per-slot history is
//!   independent of the global [`MAX_RETAINED_OUTCOMES`] outcome ring, so a
//!   reader never depends on other slots' traffic.
//! * **Byte budget (plan 62 Q2, plan 94 S2).** The queue is bounded by a job
//!   count ([`DEFAULT_MAX_PENDING`], 4), by the pending bytes
//!   ([`DEFAULT_MAX_PENDING_BYTES`], 64 MiB) and by the number of callers
//!   blocked in `submit` ([`DEFAULT_MAX_WAITERS`], 4). The byte check counts
//!   `running + queued − replaced + staged + new` with saturating arithmetic:
//!   the job being written, every queued job (including the autosave that a
//!   coalescing submit replaces), the snapshots other callers staged with
//!   [`SlotIo::stage_snapshot`] but have not submitted yet, and the new job.
//!   A single job may exceed the pending byte budget only when it is the
//!   writer's only work and its bytes stay within the absolute per-job cap
//!   [`DEFAULT_MAX_JOB_BYTES`] (configurable with
//!   [`SlotIo::set_max_job_bytes`]); anything above the cap is always refused.
//!   [`SaveKind::Mandatory`] jobs wait for space (bounded by the caller),
//!   [`SaveKind::Autosave`] jobs never block: they coalesce into an unstarted
//!   tail autosave of the same slot, and are rejected with
//!   [`SubmitError::QueueFull`] when the queue is full and cannot coalesce.
//!   A coalesced autosave gets its **own** [`JobId`]; the replaced job keeps
//!   its own receipt and settles as [`JobStatus::Superseded`] (it never takes
//!   over the result of the autosave that replaced it).
//! * **Deletes (plan 94 S2).** [`SlotIo::delete_slot`]'s timeout is the
//!   deadline of the delete itself, not only of the wait: a delete whose
//!   deadline already passed is refused before it enters the queue, and a
//!   queued delete that the worker reaches after its deadline is settled as
//!   failed without touching the slot file.
//! * **Completion contract (plan 62 Q2, plan 94 S1).** The outcome of an
//!   operation is published (state, stats, per-slot history, [`SlotIo::wait`]
//!   visibility) and the external completion sink is called *before* the
//!   waiting callers are woken, so a caller that observes the finished job
//!   also observes the delivered result. The sink runs outside the queue lock
//!   with the job no longer marked as running. A sink may therefore call
//!   [`SlotIo::wait`] for its own job, but it must not block on the queue
//!   tail: every blocking entry point (`submit`, `wait`, `flush`, `wait_slot`,
//!   `wait_slot_revision`, `delete_slot`) detects the IO thread and refuses
//!   to block instead of deadlocking. A panic in the sink is caught and
//!   counted (`IoStats::sink_panics`); a panic anywhere else in the worker
//!   fails every pending operation with a readable error and wakes all
//!   waiters instead of leaving them blocked forever.
//! * [`SlotIo::flush`] waits until every queued job is written; dropping or
//!   shutting down the writer drains the queue and joins the thread within
//!   the bounded shutdown timeout ([`DEFAULT_SHUTDOWN_TIMEOUT_MS`], see
//!   [`SlotIo::set_shutdown_timeout`]). When the worker does not finish in
//!   time (a stuck disk or a blocking sink) it is detached with a diagnostic
//!   and operations still cancellable are failed. An irreversible operation
//!   remains pending under its own id until the worker reports its real result;
//!   [`SlotIo::shutdown`] returns [`ShutdownOutcome`] with the result.
//! * [`SlotIo::wait_slot`] lets a reader (slot load) wait for a pending write
//!   of one slot with a bounded timeout instead of reading stale bytes.
//! * [`SlotIo::stats`] exposes counters (submitted / written / failed /
//!   coalesced / rejected / deleted / pending / max pending / bytes / staged /
//!   waiters / re-entrant calls / sink panics) and timings (queue wait and
//!   write, total and max).
//! * [`SlotIo::set_hooks`] is test instrumentation: an artificial write delay
//!   (slow disk) and a failure injected after the temporary file is synced and
//!   before the rename (the previous file must stay intact).

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::panic::AssertUnwindSafe;
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{JoinHandle, ThreadId};
use std::time::{Duration, Instant};

use crate::slot::{validate_slot_name, EncodedSlot, ResolvedSlot, SlotError, SlotInfo, SlotManager};

/// Default maximum number of pending write jobs (queued + in progress).
pub const DEFAULT_MAX_PENDING: usize = 4;
/// Default maximum number of pending bytes across queued + in progress jobs.
pub const DEFAULT_MAX_PENDING_BYTES: u64 = 64 * 1024 * 1024;
/// Absolute cap on one encoded job that may exceed the pending byte budget as
/// the writer's only work (plan 94 S2). A larger job is always refused.
pub const DEFAULT_MAX_JOB_BYTES: u64 = 128 * 1024 * 1024;
/// How long dropping the writer ([`SlotIo::shutdown`]) waits for the IO worker
/// to drain the queue and exit before detaching it and failing the operations
/// still pending (ms, plan 94 S1).
pub const DEFAULT_SHUTDOWN_TIMEOUT_MS: u64 = 5_000;
/// Number of finished job outcomes kept for [`SlotIo::wait`].
pub const MAX_RETAINED_OUTCOMES: usize = 64;
/// Default maximum number of callers blocked in `submit` at the same time.
pub const DEFAULT_MAX_WAITERS: usize = 4;
/// Number of settled operations remembered per slot (independent of
/// [`MAX_RETAINED_OUTCOMES`]).
pub const MAX_SLOT_HISTORY: usize = 16;
/// Maximum number of slots whose ordered state is remembered.
pub const MAX_TRACKED_SLOTS: usize = 256;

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
    /// A queued autosave was replaced by a newer autosave of the same slot
    /// before it was written (plan 94 S2): the job never ran and its own
    /// caller gets this result instead of the result of its replacement.
    Superseded,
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
    /// Per-slot revision of the job (see [`SlotIo::slot_revision`]).
    pub rev: u64,
    /// Written or failed.
    pub status: JobStatus,
    /// Encoded size in bytes.
    pub bytes: u64,
    /// Time from submit to the start of the write (ms).
    pub queue_wait_ms: f64,
    /// Time of the disk write itself (temp file + fsync + rename, ms).
    pub write_ms: f64,
    /// Worker container encode time included in write_ms. Zero for pre-encoded jobs.
    pub encode_ms: f64,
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
            JobStatus::Failed(_) | JobStatus::Superseded => None,
        }
    }

    /// The write error, when the job failed.
    pub fn error(&self) -> Option<&SlotError> {
        match &self.status {
            JobStatus::Failed(error) => Some(error),
            JobStatus::Written(_) | JobStatus::Superseded => None,
        }
    }
}

/// Why a job could not be queued.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SubmitError {
    /// A create-only submission conflicts with a pending operation of the slot.
    Occupied,
    /// The queue is full (job count, byte limit or waiter limit) and the job
    /// cannot coalesce; only returned by [`SlotIo::try_submit`] and by the
    /// bounded waits.
    QueueFull,
    /// The writer is shutting down (or its thread is gone).
    Closed,
}

impl std::fmt::Display for SubmitError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SubmitError::Occupied => write!(f, "slot name already reserved by another operation"),
            SubmitError::QueueFull => write!(f, "save write queue is full"),
            SubmitError::Closed => write!(f, "save writer is shut down"),
        }
    }
}

impl std::error::Error for SubmitError {}

/// Why [`SlotIo::wait_slot`] / [`SlotIo::wait_slot_revision`] gave up.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum WaitSlotError {
    /// A pending write of the slot did not finish within the timeout.
    Timeout {
        /// Milliseconds waited.
        waited_ms: f64,
    },
    /// The caller is the IO thread itself: blocking would deadlock the writer.
    Reentrant,
}

impl std::fmt::Display for WaitSlotError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            WaitSlotError::Timeout { waited_ms } => write!(
                f,
                "a pending write of this slot did not finish within {waited_ms:.0} ms"
            ),
            WaitSlotError::Reentrant => write!(
                f,
                "the save IO thread cannot wait for its own queue (it would deadlock)"
            ),
        }
    }
}

impl std::error::Error for WaitSlotError {}

/// One accepted deletion. The terminal result remains available as long as
/// the caller keeps the receipt, independent of bounded diagnostic history.
#[derive(Clone, Debug, PartialEq)]
pub struct DeleteReceipt {
    /// Identifier in this writer.
    pub id: JobId,
    /// Accepted revision of the slot.
    pub rev: u64,
    result: Arc<std::sync::OnceLock<Result<(), SlotError>>>,
}

impl DeleteReceipt {
    /// None while pending, otherwise the final outcome.
    pub fn result(&self) -> Option<Result<(), SlotError>> {
        self.result.get().cloned()
    }
}

/// Why [`SlotIo::delete_slot`] failed.
#[derive(Clone, Debug, PartialEq)]
pub enum DeleteSlotError {
    /// The slot file could not be removed.
    Slot(SlotError),
    /// Refused before admission because of queue or memory limits.
    QueueFull,
    /// Accepted but the caller's wait expired. Poll the same receipt.
    Pending(DeleteReceipt),
    /// The deadline elapsed before this delete could be accepted.
    Timeout {
        /// Milliseconds waited.
        waited_ms: f64,
    },
    /// The writer is shutting down.
    Closed,
    /// Called from the IO thread itself (would deadlock).
    Reentrant,
    /// The writer lost the operation (the worker thread died).
    Lost,
}

impl std::fmt::Display for DeleteSlotError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DeleteSlotError::QueueFull => write!(f, "save operation queue is full"),
            DeleteSlotError::Pending(receipt) => write!(
                f, "delete job {} (revision {}) is still pending", receipt.id, receipt.rev
            ),
            DeleteSlotError::Slot(error) => write!(f, "{error}"),
            DeleteSlotError::Timeout { waited_ms } => write!(
                f,
                "the delete did not finish within {waited_ms:.0} ms (a pending write of the slot is still running)"
            ),
            DeleteSlotError::Closed => write!(f, "save writer is shut down"),
            DeleteSlotError::Reentrant => write!(
                f,
                "the save IO thread cannot wait for its own queue (it would deadlock)"
            ),
            DeleteSlotError::Lost => write!(f, "the delete was lost (the save writer stopped)"),
        }
    }
}

impl std::error::Error for DeleteSlotError {}

/// How the background writer was finished by [`SlotIo::shutdown`] (and by
/// `Drop`, plan 94 S1).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShutdownOutcome {
    /// The IO worker drained the queue and was joined within the shutdown
    /// timeout.
    Joined,
    /// The IO worker did not finish within the shutdown timeout: the thread
    /// was detached (it exits on its own when the stuck call returns) and
    /// operations that had not started their irreversible step were cancelled.
    Detached {
        /// Milliseconds waited for the worker before detaching it.
        waited_ms: u64,
        /// Pending operations that were settled as failed after the timeout.
        failed_ops: usize,
        /// Operation already past cancellation. Its result is unknown at
        /// shutdown and will reach the sink or delete receipt on completion.
        pending_commit: Option<JobId>,
    },
}

/// Terminal state of one accepted operation of a slot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SlotOutcomeKind {
    /// No operation of the slot settled yet (or the slot is unknown).
    None,
    /// The slot file was written and renamed.
    Written,
    /// The write failed; the previous slot file is intact.
    Failed,
    /// A delete failed. This never authorizes loading a previous save.
    DeleteFailed,
    /// The slot file was deleted.
    Deleted,
    /// The revision was replaced by a newer one before it was written
    /// (coalesced autosave) or its outcome is no longer remembered.
    Superseded,
}

/// Identity of the exact bytes committed for one revision: size plus the
/// container CRC32 trailer (`GWESAVE` files end with it, so no extra pass over
/// the bytes is needed).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SlotBytesId {
    /// Revision the bytes belong to.
    pub rev: u64,
    /// File size in bytes.
    pub bytes: u64,
    /// Container CRC32 trailer.
    pub digest: u32,
}

/// Outcome of waiting for one revision of a slot
/// ([`SlotIo::wait_slot_revision`]).
#[derive(Clone, Debug, PartialEq)]
pub struct SlotSettle {
    /// Slot name.
    pub slot: String,
    /// Revision that was waited for.
    pub rev: u64,
    /// Terminal state of that revision.
    pub kind: SlotOutcomeKind,
    /// Error of the revision when `kind == Failed`.
    pub error: Option<SlotError>,
    /// Exact bytes committed for that revision when `kind == Written`.
    pub bytes: Option<SlotBytesId>,
}

impl SlotSettle {
    fn none(slot: &str, rev: u64) -> Self {
        Self {
            slot: slot.to_owned(),
            rev,
            kind: SlotOutcomeKind::None,
            error: None,
            bytes: None,
        }
    }

    fn superseded(slot: &str, rev: u64) -> Self {
        Self {
            slot: slot.to_owned(),
            rev,
            kind: SlotOutcomeKind::Superseded,
            error: None,
            bytes: None,
        }
    }
}

/// Ordered operation state of one slot ([`SlotIo::slot_revision`]).
#[derive(Clone, Debug, PartialEq)]
pub struct SlotRevision {
    /// Slot name.
    pub slot: String,
    /// Revision of the last accepted operation (`0` when the slot never went
    /// through this writer).
    pub accepted: u64,
    /// Highest revision that reached a terminal state.
    pub settled: u64,
    /// Terminal state of `settled`.
    pub last: SlotOutcomeKind,
    /// Error of `settled` when `last == Failed`.
    pub last_error: Option<SlotError>,
    /// Revision of the last operation that committed bytes to disk.
    pub committed: u64,
    /// Size of the committed bytes (`0` when unknown or deleted).
    pub committed_bytes: u64,
    /// Container CRC32 trailer of the committed bytes.
    pub committed_digest: u32,
    /// Pending operations of this slot (queued + running).
    pub pending: usize,
}

impl SlotRevision {
    /// Whether an operation of the slot is still queued or running.
    pub fn has_pending(&self) -> bool {
        self.pending > 0
    }

    /// `true` when the newest accepted operation settled as a failed write.
    pub fn newest_failed(&self) -> bool {
        self.accepted > 0 && self.settled == self.accepted && self.last == SlotOutcomeKind::Failed
    }

    /// `true` when the newest accepted operation committed bytes to disk.
    pub fn newest_committed(&self) -> bool {
        self.accepted > 0 && self.settled == self.accepted && self.last == SlotOutcomeKind::Written
    }
}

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
    /// Autosaves that were appended instead of replacing an earlier autosave
    /// (a manual save or delete of the same slot was queued in between).
    pub superseded: u64,
    /// Autosaves rejected because the queue was full.
    pub rejected_full: u64,
    /// Autosaves rejected because too many callers were already waiting for
    /// queue space.
    pub rejected_waiters: u64,
    /// Deletes accepted by `delete_slot`.
    pub delete_submitted: u64,
    /// Deletes that removed the slot file.
    pub deleted: u64,
    /// Deletes that failed (missing file, i/o error).
    pub delete_failed: u64,
    /// Pending jobs right now (queued + in progress).
    pub pending: usize,
    /// Pending bytes right now (queued + in progress).
    pub pending_bytes: u64,
    /// Bytes reserved by prepared-but-not-submitted snapshots
    /// ([`SlotIo::stage_snapshot`]).
    pub staged_bytes: u64,
    /// Callers blocked in `submit` right now.
    pub waiters: usize,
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
    /// Blocking entry points called from the IO thread (refused, not blocked).
    pub reentrant_calls: u64,
    /// Completion sinks that panicked (caught; the writer kept running).
    pub sink_panics: u64,
}

/// Completion sink called by the IO thread for every finished job (outside
/// the queue lock, after the outcome was published). The application uses it
/// to log results.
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

/// Kind of an operation queued for the worker.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OpKind {
    Write(SaveKind),
    Delete,
}

enum SavePayload {
    Encoded(EncodedSlot),
    Captured(Box<crate::SaveFile>),
}

impl SavePayload {
    fn slot(&self) -> &str {
        match self {
            Self::Encoded(encoded) => &encoded.slot,
            Self::Captured(file) => &file.metadata.slot,
        }
    }

    fn bytes(&self) -> u64 {
        match self {
            Self::Encoded(encoded) => encoded.bytes.len() as u64,
            Self::Captured(file) => file.encoded_size(),
        }
    }
}

struct PendingJob {
    id: JobId,
    kind: SaveKind,
    rev: u64,
    payload: SavePayload,
    create_only: bool,
    submitted_at: Instant,
}

struct PendingDelete {
    id: JobId,
    rev: u64,
    slot: String,
    submitted_at: Instant,
    /// Absolute deadline of the delete (the caller's timeout): once passed the
    /// worker settles it as failed without removing the slot file.
    deadline: Instant,
}

/// One queued operation of the worker (write or delete, in acceptance order).
enum QueuedOp {
    Write(PendingJob),
    Delete(PendingDelete),
}

impl QueuedOp {
    fn id(&self) -> JobId {
        match self {
            QueuedOp::Write(job) => job.id,
            QueuedOp::Delete(op) => op.id,
        }
    }

    fn slot(&self) -> &str {
        match self {
            QueuedOp::Write(job) => job.payload.slot(),
            QueuedOp::Delete(op) => &op.slot,
        }
    }

    fn kind(&self) -> OpKind {
        match self {
            QueuedOp::Write(job) => OpKind::Write(job.kind),
            QueuedOp::Delete(_) => OpKind::Delete,
        }
    }

    fn rev(&self) -> u64 {
        match self {
            QueuedOp::Write(job) => job.rev,
            QueuedOp::Delete(op) => op.rev,
        }
    }

    /// Payload bytes of a write or the owned name of a delete.
    fn bytes(&self) -> u64 {
        match self {
            QueuedOp::Write(job) => job.payload.bytes(),
            QueuedOp::Delete(op) => op.slot.len() as u64,
        }
    }

    fn submitted_at(&self) -> Instant {
        match self {
            QueuedOp::Write(job) => job.submitted_at,
            QueuedOp::Delete(op) => op.submitted_at,
        }
    }

    fn running(&self) -> RunningOp {
        RunningOp {
            id: self.id(),
            slot: self.slot().to_owned(),
            kind: self.kind(),
            rev: self.rev(),
            bytes: self.bytes(),
            committing: false,
        }
    }
}

/// The operation the worker is executing right now.
#[derive(Clone, Debug)]
struct RunningOp {
    /// Set under the queue lock immediately before link, rename or removal.
    committing: bool,
    id: JobId,
    slot: String,
    kind: OpKind,
    rev: u64,
    bytes: u64,
}

/// Settled state of one accepted operation of a slot.
#[derive(Clone, Debug, PartialEq)]
struct SettledOp {
    rev: u64,
    kind: SlotOutcomeKind,
    error: Option<SlotError>,
    bytes: Option<SlotBytesId>,
}

/// Ordered operation state of one slot.
#[derive(Clone, Debug, Default)]
struct SlotTrack {
    name: String,
    accepted: u64,
    history: VecDeque<SettledOp>,
    // A failed delete must not hide an earlier failed write or prevent
    // reading an unchanged, known-good file.
    last_file_operation: Option<SettledOp>,
    committed: u64,
    committed_bytes: u64,
    committed_digest: u32,
    last_touch: u64,
}

impl SlotTrack {
    fn settled(&self) -> u64 {
        self.history.iter().map(|op| op.rev).max().unwrap_or(0)
    }

    fn newest_settled(&self) -> Option<&SettledOp> {
        self.history.iter().max_by_key(|op| op.rev)
    }

    fn find(&self, rev: u64) -> Option<&SettledOp> {
        self.history.iter().find(|op| op.rev == rev)
    }

    fn record(&mut self, settled: SettledOp) {
        // Keep the history ordered by revision and bounded; the oldest entry
        // is dropped, never a newer one.
        if matches!(settled.kind, SlotOutcomeKind::Written | SlotOutcomeKind::Failed | SlotOutcomeKind::Deleted) {
            self.last_file_operation = Some(settled.clone());
        }
        self.history.push_back(settled);
        while self.history.len() > MAX_SLOT_HISTORY {
            self.history.pop_front();
        }
    }
}

struct State {
    queue: VecDeque<QueuedOp>,
    running: Option<RunningOp>,
    /// Normal waiters observe a write only after its sink returned. A sink
    /// itself can already read its own outcome without blocking.
    delivering: Option<JobId>,
    /// Encoded bytes of the job currently being written.
    running_bytes: u64,
    /// Diagnostic window in completion order. Waiters pin their result
    /// independently of unrelated completions, including coalescing.
    outcomes: VecDeque<JobOutcome>,
    outcome_waiters: HashMap<JobId, usize>,
    deletes: BTreeMap<JobId, DeleteReceipt>,
    slots: BTreeMap<String, SlotTrack>,
    touch: u64,
    next_id: JobId,
    closing: bool,
    /// Set on worker panic or shutdown timeout. No operation may cross the
    /// irreversible boundary after this flag is set.
    aborted: bool,
    /// `true` after the IO thread finished (waited for by `stop` with a
    /// deadline instead of an unbounded `join`).
    worker_exited: bool,
    /// Thread id of the IO worker (for re-entrancy checks).
    worker: Option<ThreadId>,
    hooks: IoHooks,
    sink: Option<CompletionSink>,
    /// Bytes of prepared-but-not-submitted snapshots, per caller thread.
    staged: HashMap<ThreadId, u64>,
    /// Callers blocked in `submit` right now.
    waiters: usize,
    stats: IoStats,
}

impl State {
    fn pending(&self) -> usize {
        self.queue.len() + usize::from(self.running.is_some())
    }

    fn pending_bytes(&self) -> u64 {
        let queued = self
            .queue
            .iter()
            .fold(0u64, |acc, op| acc.saturating_add(op.bytes()));
        queued.saturating_add(self.running_bytes)
    }

    fn staged_total(&self) -> u64 {
        self.staged
            .values()
            .fold(0u64, |acc, bytes| acc.saturating_add(*bytes))
    }

    fn staged_by(&self, thread: ThreadId) -> u64 {
        self.staged.get(&thread).copied().unwrap_or(0)
    }

    fn pending_for_slot(&self, slot: &str) -> usize {
        let queued = self.queue.iter().filter(|op| op.slot().eq_ignore_ascii_case(&slot)).count();
        let running = self
            .running
            .as_ref()
            .is_some_and(|op| op.slot.eq_ignore_ascii_case(slot));
        queued + usize::from(running)
    }

    fn pending_slots(&self) -> Vec<String> {
        let mut names: Vec<String> = Vec::new();
        for op in &self.queue {
            if !names.iter().any(|name| name.eq_ignore_ascii_case(op.slot())) {
                names.push(op.slot().to_owned());
            }
        }
        if let Some(running) = &self.running {
            if !names.iter().any(|name| name.eq_ignore_ascii_case(&running.slot)) {
                names.push(running.slot.clone());
            }
        }
        names.sort();
        names
    }

    /// `true` when the current thread is the IO worker itself.
    fn on_worker(&self) -> bool {
        self.worker == Some(std::thread::current().id())
    }

    fn track(&self, slot: &str) -> Option<&SlotTrack> {
        self.slots.get(&ResolvedSlot::key_of(slot))
    }

    /// Keep a failed quick/autosave visible for this writer's lifetime.
    /// Their names are fixed, so at most two records are pinned.
    fn evictable(&self, key: &str, track: &SlotTrack) -> bool {
        !matches!(key, "quick" | "autosave") || !track.newest_settled().is_some_and(|op| {
            matches!(op.kind, SlotOutcomeKind::Failed | SlotOutcomeKind::DeleteFailed)
        })
    }

    /// Shared admission gate. Called under the same lock as accept_rev.
    fn has_room(&self, slot: &str, capacity: usize) -> bool {
        self.queue.len() < capacity
            && (self.slots.len() < MAX_TRACKED_SLOTS
                || self.track(slot).is_some()
                || self.slots.iter().any(|(key, track)| {
                    self.evictable(key, track) && self.pending_for_slot(key) == 0
                }))
    }

    /// Next revision of `slot` (creates the track on first use).
    fn accept_rev(&mut self, slot: &str) -> u64 {
        self.touch += 1;
        let touch = self.touch;
        let key = ResolvedSlot::key_of(slot);
        if !self.slots.contains_key(&key) {
            self.prune_slots(&key);
            self.slots.insert(key.clone(), SlotTrack::default());
        }
        let track = self.slots.get_mut(&key).expect("track inserted above");
        track.name = slot.to_owned();
        track.last_touch = touch;
        track.accepted += 1;
        track.accepted
    }

    /// Keeps the number of tracked slots bounded: drops the least recently
    /// used slot that has no pending operation.
    fn prune_slots(&mut self, keep: &str) {
        while self.slots.len() >= MAX_TRACKED_SLOTS {
            let victim = self
                .slots
                .iter()
                .filter(|(name, track)| {
                    name.as_str() != keep && self.evictable(name, track)
                        && self.pending_for_slot(name) == 0
                })
                .min_by_key(|(_, track)| track.last_touch)
                .map(|(name, _)| name.clone());
            match victim {
                Some(name) => {
                    self.slots.remove(&name);
                }
                None => break,
            }
        }
    }

    fn record_settled(&mut self, slot: &str, settled: SettledOp) {
        self.touch += 1;
        let touch = self.touch;
        let track = self.slots.get_mut(&ResolvedSlot::key_of(slot))
            .expect("an accepted, pending slot cannot be evicted");
        track.last_touch = touch;
        if let Some(bytes) = settled.bytes {
            track.committed = bytes.rev;
            track.committed_bytes = bytes.bytes;
            track.committed_digest = bytes.digest;
        }
        track.record(settled);
    }

    /// Forgets the committed bytes of a slot (after a delete).
    fn clear_committed(&mut self, slot: &str) {
        if let Some(track) = self.slots.get_mut(&ResolvedSlot::key_of(slot)) {
            track.committed = 0;
            track.committed_bytes = 0;
            track.committed_digest = 0;
        }
    }

    fn slot_revision(&self, slot: &str) -> SlotRevision {
        let track = self.track(slot);
        let accepted = track.map_or(0, |t| t.accepted);
        let (settled, last, last_error) = match track.and_then(|t| t.newest_settled()) {
            Some(op) => (op.rev, op.kind, op.error.clone()),
            None => (0, SlotOutcomeKind::None, None),
        };
        SlotRevision {
            slot: slot.to_owned(),
            accepted,
            settled,
            last,
            last_error,
            committed: track.map_or(0, |t| t.committed),
            committed_bytes: track.map_or(0, |t| t.committed_bytes),
            committed_digest: track.map_or(0, |t| t.committed_digest),
            pending: self.pending_for_slot(slot),
        }
    }

    fn store_outcome(&mut self, outcome: JobOutcome) {
        self.outcomes.push_back(outcome);
        self.trim_outcomes();
    }

    fn trim_outcomes(&mut self) {
        let aged = self.outcomes.len().saturating_sub(MAX_RETAINED_OUTCOMES);
        if aged == 0 {
            return;
        }
        let mut index = 0;
        self.outcomes.retain(|outcome| {
            index += 1;
            index > aged || self.delivering == Some(outcome.id)
                || self.outcome_waiters.contains_key(&outcome.id)
        });
    }

    fn store_delete_outcome(&mut self, id: JobId, result: Result<(), SlotError>) {
        let receipt = self.deletes.remove(&id).expect("accepted delete");
        let _ = receipt.result.set(result);
    }

    fn refresh_pending_stats(&mut self) {
        self.stats.pending = self.pending();
        self.stats.pending_bytes = self.pending_bytes();
        self.stats.staged_bytes = self.staged_total();
        self.stats.waiters = self.waiters;
    }

    fn snapshot_stats(&mut self) -> IoStats {
        self.refresh_pending_stats();
        self.stats
    }
}

struct Inner {
    #[cfg(any(test, feature = "commit-probe"))]
    commit_probe: Mutex<Option<Arc<dyn Fn(bool) + Send + Sync>>>,
    manager: SlotManager,
    capacity: usize,
    max_pending_bytes: u64,
    max_waiters: usize,
    state: Mutex<State>,
    /// Signalled when work is available or the writer closes (worker waits).
    work: Condvar,
    /// Signalled on completion, queue space and shutdown (callers wait).
    done: Condvar,
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poison| poison.into_inner())
}

///
/// Dropping the writer drains every pending job and joins the thread within
/// the shutdown timeout ([`SlotIo::set_shutdown_timeout`]).
pub struct SlotIo {
    inner: Arc<Inner>,
    worker: Option<JoinHandle<()>>,
    /// Absolute cap on one job that may exceed the pending byte budget as the
    /// writer's only work (plan 94 S2).
    max_job_bytes: u64,
    /// Bound of `stop`: how long `Drop` / [`SlotIo::shutdown`] waits for the
    /// IO worker before detaching it (plan 94 S1).
    stop_timeout: Duration,
}

impl std::fmt::Debug for SlotIo {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SlotIo")
            .field("capacity", &self.inner.capacity)
            .field("max_pending_bytes", &self.inner.max_pending_bytes)
            .field("max_waiters", &self.inner.max_waiters)
            .field("pending", &self.pending())
            .finish()
    }
}

/// Reservation of the pending byte budget for a snapshot that was prepared
/// but is not submitted yet ([`SlotIo::stage_snapshot`]). Dropping it releases
/// the reservation.
pub struct StagedSnapshot {
    inner: Arc<Inner>,
    thread: ThreadId,
    bytes: u64,
}

impl Drop for StagedSnapshot {
    fn drop(&mut self) {
        let mut state = lock(&self.inner.state);
        if let Some(staged) = state.staged.get_mut(&self.thread) {
            *staged = staged.saturating_sub(self.bytes);
            if *staged == 0 {
                state.staged.remove(&self.thread);
            }
        }
        state.refresh_pending_stats();
        drop(state);
        self.inner.done.notify_all();
    }
}

impl SlotIo {
    /// Writer for `manager` with [`DEFAULT_MAX_PENDING`] jobs,
    /// [`DEFAULT_MAX_PENDING_BYTES`] pending bytes and [`DEFAULT_MAX_WAITERS`]
    /// waiting submitters.
    pub fn new(manager: SlotManager) -> Self {
        Self::with_limits(manager, DEFAULT_MAX_PENDING, DEFAULT_MAX_PENDING_BYTES)
    }

    /// Writer with an explicit job-count limit (at least 1) and byte limit.
    pub fn with_limits(manager: SlotManager, capacity: usize, max_pending_bytes: u64) -> Self {
        Self::with_options(
            manager,
            capacity,
            max_pending_bytes,
            DEFAULT_MAX_WAITERS,
        )
    }

    /// Writer with explicit job-count, byte and waiter limits.
    pub fn with_options(
        manager: SlotManager,
        capacity: usize,
        max_pending_bytes: u64,
        max_waiters: usize,
    ) -> Self {
        let inner = Arc::new(Inner {
            #[cfg(any(test, feature = "commit-probe"))]
            commit_probe: Mutex::new(None),
            manager,
            capacity: capacity.max(1),
            max_pending_bytes: max_pending_bytes.max(1),
            max_waiters: max_waiters.max(1),
            state: Mutex::new(State {
                queue: VecDeque::new(),
                running: None,
                delivering: None,
                running_bytes: 0,
                outcomes: VecDeque::new(),
                outcome_waiters: HashMap::new(),
                deletes: BTreeMap::new(),
                slots: BTreeMap::new(),
                touch: 0,
                next_id: 1,
                closing: false,
                aborted: false,
                worker_exited: false,
                worker: None,
                hooks: IoHooks::default(),
                sink: None,
                staged: HashMap::new(),
                waiters: 0,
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
        Self {
            inner,
            worker,
            max_job_bytes: DEFAULT_MAX_JOB_BYTES,
            stop_timeout: Duration::from_millis(DEFAULT_SHUTDOWN_TIMEOUT_MS),
        }
    }

    /// Sets the absolute cap on one job that may exceed the pending byte
    /// budget as the writer's only work (plan 94 S2). Returns the previous cap.
    pub fn set_max_job_bytes(&mut self, bytes: u64) -> u64 {
        std::mem::replace(&mut self.max_job_bytes, bytes.max(1))
    }

    /// Current absolute per-job cap ([`DEFAULT_MAX_JOB_BYTES`] by default).
    pub fn max_job_bytes(&self) -> u64 {
        self.max_job_bytes
    }

    /// Sets how long `Drop` / [`SlotIo::shutdown`] waits for the IO worker to
    /// finish before detaching it and failing pending operations (plan 94
    /// S1). Returns the previous timeout.
    pub fn set_shutdown_timeout(&mut self, timeout: Duration) -> Duration {
        std::mem::replace(&mut self.stop_timeout, timeout)
    }

    /// Current shutdown timeout ([`DEFAULT_SHUTDOWN_TIMEOUT_MS`] by default).
    pub fn shutdown_timeout(&self) -> Duration {
        self.stop_timeout
    }

    /// The slot manager the writer writes through.
    pub fn manager(&self) -> &SlotManager {
        &self.inner.manager
    }

    /// Installs a completion sink called for every finished job (outside the
    /// queue lock, after the outcome of the job was published).
    pub fn set_completion_sink(&self, sink: Option<CompletionSink>) {
        lock(&self.inner.state).sink = sink;
    }

    /// Installs a test barrier before publication. Excluded from normal builds.
    #[cfg(feature = "commit-probe")]
    pub fn set_precommit_probe(&self, callback: fn()) {
        *lock(&self.inner.commit_probe) = Some(Arc::new(move |committing| {
            if !committing { callback(); }
        }));
    }

    /// Replaces the test / measurement hooks.
    pub fn set_hooks(&self, hooks: IoHooks) {
        lock(&self.inner.state).hooks = hooks;
    }

    /// Current test / measurement hooks.
    pub fn hooks(&self) -> IoHooks {
        lock(&self.inner.state).hooks.clone()
    }

    /// `true` when the caller runs on the IO thread itself (e.g. inside a
    /// completion sink): blocking entry points refuse to wait there.
    pub fn on_worker_thread(&self) -> bool {
        lock(&self.inner.state).on_worker()
    }

    /// Reserves `bytes` of the pending byte budget for a snapshot that was
    /// prepared but is not submitted yet. The reservation counts in the byte
    /// check of other callers and is released when the guard is dropped (a
    /// submit of the same thread does not count its own staged bytes twice).
    pub fn stage_snapshot(&self, bytes: u64) -> StagedSnapshot {
        let thread = std::thread::current().id();
        let mut state = lock(&self.inner.state);
        let staged = state.staged.entry(thread).or_insert(0);
        *staged = staged.saturating_add(bytes);
        state.refresh_pending_stats();
        drop(state);
        StagedSnapshot {
            inner: Arc::clone(&self.inner),
            thread,
            bytes,
        }
    }

    /// Bytes reserved by staged snapshots right now.
    pub fn staged_bytes(&self) -> u64 {
        lock(&self.inner.state).staged_total()
    }

    /// `true` when the writer is out of byte budget for another snapshot
    /// (pending + staged bytes reached the limit) while work is pending.
    pub fn is_saturated(&self) -> bool {
        let state = lock(&self.inner.state);
        state.pending() > 0
            && state
                .pending_bytes()
                .saturating_add(state.staged_total())
                >= self.inner.max_pending_bytes
    }

    /// Submits `encoded` and waits (without a deadline) for queue space when
    /// the queue is full — for mandatory saves at exit / on the CLI, where
    /// blocking is acceptable.
    ///
    /// Autosave jobs coalesce with an unstarted queued autosave of the same
    /// slot instead of waiting; mandatory jobs never coalesce. Called from the
    /// IO thread the wait is refused ([`SubmitError::QueueFull`]) instead of
    /// deadlocking the writer.
    pub fn submit(&self, kind: SaveKind, encoded: EncodedSlot) -> Result<JobId, SubmitError> {
        self.submit_inner(kind, encoded, WaitMode::Forever, false)
    }

    /// Non-blocking [`SlotIo::submit`]: returns [`SubmitError::QueueFull`]
    /// when the queue is full (after trying to coalesce an autosave).
    pub fn try_submit(&self, kind: SaveKind, encoded: EncodedSlot) -> Result<JobId, SubmitError> {
        self.submit_inner(kind, encoded, WaitMode::Never, false)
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
        self.submit_inner(kind, encoded, WaitMode::Until(Instant::now() + timeout), false)
    }

    /// Reserve a new name in this writer and publish without replacing an
    /// existing file, even if another writer creates it after admission.
    pub fn try_create(&self, encoded: EncodedSlot) -> Result<JobId, SubmitError> {
        self.submit_inner(SaveKind::Mandatory, encoded, WaitMode::Never, true)
    }

    fn submit_inner(
        &self,
        kind: SaveKind,
        encoded: EncodedSlot,
        wait: WaitMode,
        create_only: bool,
    ) -> Result<JobId, SubmitError> {
        self.enqueue(kind, SavePayload::Encoded(encoded), wait, create_only)
    }

    /// Moves an immutable capture to this writer. No directory lookup, CRC or
    /// container encoding on the owner thread. Reuses all ordering, cancellation,
    /// byte budget, backpressure and shutdown rules of pre-encoded jobs.
    pub fn submit_captured(
        &self,
        kind: SaveKind,
        file: crate::SaveFile,
        timeout: Duration,
    ) -> Result<JobId, String> {
        validate_slot_name(&file.metadata.slot).map_err(|e| e.to_string())?;
        let wait = if kind.coalesces() || timeout.is_zero() {
            WaitMode::Never
        } else {
            WaitMode::Until(Instant::now() + timeout)
        };
        self.enqueue(kind, SavePayload::Captured(Box::new(file)), wait, false)
            .map_err(|e| e.to_string())
    }

    fn enqueue(
        &self,
        kind: SaveKind,
        payload: SavePayload,
        wait: WaitMode,
        create_only: bool,
    ) -> Result<JobId, SubmitError> {
        let _z = gwe_profiler::zone!("save/enqueue");
        let bytes = payload.bytes();
        let slot = payload.slot().to_owned();
        let thread = std::thread::current().id();
        let mut state = lock(&self.inner.state);
        loop {
            if state.closing {
                return Err(SubmitError::Closed);
            }
            if create_only && state.pending_for_slot(&slot) != 0 {
                return Err(SubmitError::Occupied);
            }
            // Coalesce: a newer autosave replaces an unstarted queued autosave
            // of the same slot **only when that autosave is the last operation
            // of the slot** (no later manual save / delete queued for it).
            // Otherwise the newer autosave is appended, so the order of the
            // slot stays: autosave A, manual B, autosave C.
            let mut coalesce_index: Option<usize> = None;
            if kind.coalesces() {
                let last_of_slot = state.queue.iter().rposition(|op| op.slot().eq_ignore_ascii_case(&slot));
                if let Some(index) = last_of_slot {
                    if let QueuedOp::Write(job) = &state.queue[index] {
                        if job.kind.coalesces() {
                            coalesce_index = Some(index);
                        }
                    }
                }
            }
            let replaced = coalesce_index.map_or(0, |index| state.queue[index].bytes());
            let fits_count = coalesce_index.is_some() || state.has_room(&slot, self.inner.capacity);
            // Byte budget: running + queued − replaced + staged (other callers)
            // + the new job, with saturating arithmetic.
            let own_staged = state.staged_by(thread).min(bytes);
            let other_staged = state.staged_total().saturating_sub(own_staged);
            let others = state.pending_bytes().saturating_sub(replaced);
            let total = others
                .saturating_add(other_staged)
                .saturating_add(bytes);
            // A single job larger than the pending byte budget is accepted
            // only when there is no other work at all (nothing running, no
            // other queued operation, no staged snapshot of another caller)
            // and its bytes stay within the absolute per-job cap (plan 94
            // S2): the cap bounds the only bypass of the byte budget.
            let other_work = state.running.is_some()
                || state.queue.len() > usize::from(coalesce_index.is_some())
                || other_staged > 0;
            let oversized_alone = !other_work && bytes <= self.max_job_bytes;
            let fits_bytes = total <= self.inner.max_pending_bytes || oversized_alone;
            if bytes > self.max_job_bytes && bytes > self.inner.max_pending_bytes {
                state.stats.rejected_full += 1;
                return Err(SubmitError::QueueFull);
            }
            if fits_count && fits_bytes {
                if let Some(index) = coalesce_index {
                    let (old_id, replaced_rev, old_bytes) = match &state.queue[index] {
                        QueuedOp::Write(job) => {
                            (job.id, job.rev, job.payload.bytes())
                        }
                        QueuedOp::Delete(_) => unreachable!("coalesce index is a write"),
                    };
                    let rev = state.accept_rev(&slot);
                    // The replaced revision will never be written: settle it as
                    // superseded so a waiter of it does not hang.
                    state.record_settled(
                        &slot,
                        SettledOp {
                            rev: replaced_rev,
                            kind: SlotOutcomeKind::Superseded,
                            error: None,
                            bytes: None,
                        },
                    );
                    // Every caller keeps its own receipt (plan 94 S2): the
                    // replaced job settles as `Superseded` under its own id and
                    // the new autosave gets a fresh id, so a waiter of the old
                    // job can never pick up the bytes/metadata of the new one.
                    state.store_outcome(JobOutcome {
                        id: old_id,
                        slot: slot.clone(),
                        kind: SaveKind::Autosave,
                        rev: replaced_rev,
                        status: JobStatus::Superseded,
                        bytes: old_bytes,
                        queue_wait_ms: 0.0,
                        write_ms: 0.0,
                        encode_ms: 0.0,
                    });
                    let id = state.next_id;
                    state.next_id += 1;
                    let job = match &mut state.queue[index] {
                        QueuedOp::Write(job) => job,
                        QueuedOp::Delete(_) => unreachable!("coalesce index is a write"),
                    };
                    job.id = id;
                    job.payload = payload;
                    job.submitted_at = Instant::now();
                    job.rev = rev;
                    state.stats.submitted += 1;
                    state.stats.coalesced += 1;
                    state.refresh_pending_stats();
                    drop(state);
                    // A waiter of the replaced job (or of the queue) may be
                    // blocked; the worker is woken for the replaced bytes.
                    self.inner.done.notify_all();
                    self.inner.work.notify_one();
                    return Ok(id);
                }
                let id = state.next_id;
                state.next_id += 1;
                let rev = state.accept_rev(&slot);
                state.queue.push_back(QueuedOp::Write(PendingJob {
                    id,
                    kind,
                    rev,
                    payload,
                    create_only,
                    submitted_at: Instant::now(),
                }));
                state.stats.submitted += 1;
                state.refresh_pending_stats();
                state.stats.max_pending = state.stats.max_pending.max(state.stats.pending);
                drop(state);
                self.inner.work.notify_one();
                return Ok(id);
            }
            // The job does not fit: never block the IO thread itself, and do
            // not pile up more waiting callers than the limit.
            let reentrant = state.on_worker();
            if reentrant {
                state.stats.reentrant_calls += 1;
            }
            let waiters_full = state.waiters >= self.inner.max_waiters;
            match wait {
                _ if reentrant => {
                    state.stats.rejected_full += 1;
                    return Err(SubmitError::QueueFull);
                }
                WaitMode::Never => {
                    state.stats.rejected_full += 1;
                    return Err(SubmitError::QueueFull);
                }
                _ if waiters_full => {
                    state.stats.rejected_waiters += 1;
                    state.stats.rejected_full += 1;
                    return Err(SubmitError::QueueFull);
                }
                WaitMode::Forever => {
                    state.waiters += 1;
                    state.stats.waiters = state.waiters;
                    state = self
                        .inner
                        .done
                        .wait(state)
                        .unwrap_or_else(|poison| poison.into_inner());
                    state.waiters = state.waiters.saturating_sub(1);
                    state.stats.waiters = state.waiters;
                }
                WaitMode::Until(deadline) => {
                    let now = Instant::now();
                    if now >= deadline {
                        state.stats.rejected_full += 1;
                        return Err(SubmitError::QueueFull);
                    }
                    state.waiters += 1;
                    state.stats.waiters = state.waiters;
                    let (guard, _) = self
                        .inner
                        .done
                        .wait_timeout(state, deadline - now)
                        .unwrap_or_else(|poison| poison.into_inner());
                    state = guard;
                    state.waiters = state.waiters.saturating_sub(1);
                    state.stats.waiters = state.waiters;
                }
            }
        }
    }

    /// Waits for the outcome of job `id` (blocks until it finishes).
    ///
    /// Returns `None` when the job is unknown, its outcome was already pruned
    /// ([`MAX_RETAINED_OUTCOMES`]) or the call comes from the IO thread itself
    /// (a completion sink must not block on the queue; the outcome of the job
    /// it is notified about is already published, so the call returns it).
    pub fn wait(&self, id: JobId) -> Option<JobOutcome> {
        self.wait_inner(id, None).ok().flatten()
    }

    /// Waits at most `timeout` for the job and delivery of its completion.
    /// A timeout does not cancel the accepted write. Its id remains valid.
    pub fn wait_timeout(
        &self,
        id: JobId,
        timeout: Duration,
    ) -> Result<Option<JobOutcome>, WaitSlotError> {
        self.wait_inner(id, Some(timeout))
    }

    fn wait_inner(
        &self,
        id: JobId,
        timeout: Option<Duration>,
    ) -> Result<Option<JobOutcome>, WaitSlotError> {
        let started = Instant::now();
        let _z = gwe_profiler::zone!("save/wait_job");
        let mut state = lock(&self.inner.state);
        let mut pinned = false;
        let result = loop {
            let delivering = state.delivering == Some(id);
            if !delivering || state.on_worker() {
                if let Some(outcome) = state.outcomes.iter().rev().find(|job| job.id == id) {
                    break Ok(Some(outcome.clone()));
                }
            }
            let known = delivering || state.running.as_ref().is_some_and(|op| {
                op.id == id && matches!(op.kind, OpKind::Write(_))
            }) || state.queue.iter()
                .any(|op| op.id() == id && matches!(op, QueuedOp::Write(_)));
            if !known || state.on_worker() {
                break Ok(None);
            }
            let elapsed = started.elapsed();
            if timeout.is_some_and(|limit| elapsed >= limit) {
                break Err(WaitSlotError::Timeout {
                    waited_ms: elapsed.as_secs_f64() * 1000.0,
                });
            }
            if !pinned {
                *state.outcome_waiters.entry(id).or_default() += 1;
                pinned = true;
            }
            if let Some(timeout) = timeout {
                (state, _) = self.inner.done.wait_timeout(state, timeout - elapsed)
                    .unwrap_or_else(|poison| poison.into_inner());
            } else {
                state = self.inner.done.wait(state)
                    .unwrap_or_else(|poison| poison.into_inner());
            }
        };
        if pinned {
            let count = state.outcome_waiters.get_mut(&id).expect("registered waiter");
            *count -= 1;
            if *count == 0 {
                state.outcome_waiters.remove(&id);
                state.trim_outcomes();
            }
        }
        result
    }

    /// Waits until every queued job is written and returns the final stats.
    ///
    /// Called from the IO thread the wait is refused and the current stats are
    /// returned (a completion sink must not wait for the queue tail).
    pub fn flush(&self) -> IoStats {
        let _z = gwe_profiler::zone!("save/flush");
        let mut state = lock(&self.inner.state);
        if state.on_worker() {
            state.stats.reentrant_calls += 1;
            return state.snapshot_stats();
        }
        while state.pending() > 0 || state.delivering.is_some() {
            state = self
                .inner
                .done
                .wait(state)
                .unwrap_or_else(|poison| poison.into_inner());
        }
        state.snapshot_stats()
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
            if state.on_worker() {
                state.stats.reentrant_calls += 1;
                return Err(WaitSlotError::Reentrant);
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

    /// Ordered operation state of one slot.
    pub fn slot_revision(&self, slot: &str) -> SlotRevision {
        lock(&self.inner.state).slot_revision(slot)
    }

    /// Ordered operation state of every slot this writer has seen.
    pub fn slot_revisions(&self) -> Vec<SlotRevision> {
        let state = lock(&self.inner.state);
        state
            .slots
            .values()
            .map(|track| state.slot_revision(&track.name))
            .collect()
    }

    /// Slots with a queued or running operation (their names are reserved).
    pub fn pending_slots(&self) -> Vec<String> {
        lock(&self.inner.state).pending_slots()
    }

    /// Only writes introduce a spelling. A queued delete may use another
    /// case and must neither mask a pending writer nor reserve its own case.
    pub fn conflicting_write_name(&self, slot: &str) -> Option<String> {
        let state = lock(&self.inner.state);
        let running = state.running.iter()
            .filter(|op| matches!(op.kind, OpKind::Write(_)))
            .map(|op| op.slot.as_str());
        let queued = state.queue.iter()
            .filter(|op| matches!(op, QueuedOp::Write(_)))
            .map(QueuedOp::slot);
        running.chain(queued)
            .find(|&name| name != slot && name.eq_ignore_ascii_case(slot))
            .map(str::to_owned)
    }

    /// Last write or successful delete, ignoring failed deletes. Used by
    /// readers only after the latest delete settled unsuccessfully.
    pub fn last_file_operation(&self, slot: &str) -> Option<SlotSettle> {
        let state = lock(&self.inner.state);
        let op = state.track(slot)?.last_file_operation.as_ref()?;
        Some(SlotSettle {
            slot: slot.to_owned(),
            rev: op.rev,
            kind: op.kind,
            error: op.error.clone(),
            bytes: op.bytes,
        })
    }

    /// Exact bytes committed for revision `rev` of `slot`, when still
    /// remembered.
    pub fn slot_bytes_id(&self, slot: &str, rev: u64) -> Option<SlotBytesId> {
        let state = lock(&self.inner.state);
        state
            .track(slot)
            .and_then(|track| track.find(rev))
            .and_then(|op| op.bytes)
    }

    /// Waits (bounded by `timeout`) for revision `rev` of `slot` to reach a
    /// terminal state and returns that state.
    ///
    /// `rev == 0` (a slot that never went through this writer) returns
    /// [`SlotOutcomeKind::None`] immediately. A revision that was replaced
    /// before it was written (coalesced autosave) or whose outcome is no
    /// longer remembered yields [`SlotOutcomeKind::Superseded`]; the per-slot
    /// history is independent of [`MAX_RETAINED_OUTCOMES`], so other slots
    /// cannot evict it.
    pub fn wait_slot_revision(
        &self,
        slot: &str,
        rev: u64,
        timeout: Duration,
    ) -> Result<SlotSettle, WaitSlotError> {
        let _z = gwe_profiler::zone!("save/wait_revision");
        if rev == 0 {
            return Ok(SlotSettle::none(slot, 0));
        }
        let started = Instant::now();
        let deadline = started + timeout;
        let mut state = lock(&self.inner.state);
        loop {
            let (found, accepted, settled_max) = match state.track(slot) {
                Some(track) => (
                    track.find(rev).cloned(),
                    track.accepted,
                    track.settled(),
                ),
                None => (None, 0, 0),
            };
            if let Some(settled) = found {
                return Ok(SlotSettle {
                    slot: slot.to_owned(),
                    rev,
                    kind: settled.kind,
                    error: settled.error,
                    bytes: settled.bytes,
                });
            }
            if rev > accepted || settled_max > rev {
                // Unknown / already replaced or evicted.
                return Ok(SlotSettle::superseded(slot, rev));
            }
            if state.on_worker() {
                state.stats.reentrant_calls += 1;
                return Err(WaitSlotError::Reentrant);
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

    /// Enqueues a deletion in the same bounded queue as writes. A repeated
    /// request for the same pending revision returns the original receipt.
    /// No slot revision is allocated on rejection.
    pub fn try_delete(
        &self,
        slot: &str,
        timeout: Duration,
    ) -> Result<DeleteReceipt, DeleteSlotError> {
        validate_slot_name(slot).map_err(DeleteSlotError::Slot)?;
        let started = Instant::now();
        let deadline = started + timeout;
        let mut state = lock(&self.inner.state);
        if state.closing {
            return Err(DeleteSlotError::Closed);
        }
        if state.on_worker() {
            state.stats.reentrant_calls += 1;
            return Err(DeleteSlotError::Reentrant);
        }
        let now = Instant::now();
        if now >= deadline {
            return Err(DeleteSlotError::Timeout {
                waited_ms: started.elapsed().as_secs_f64() * 1000.0,
            });
        }
        let last = state.queue.iter().rev()
            .find(|op| op.slot().eq_ignore_ascii_case(slot))
            .map(QueuedOp::id)
            .or_else(|| state.running.as_ref()
                .filter(|op| op.slot.eq_ignore_ascii_case(slot)).map(|op| op.id));
        if let Some(receipt) = last.and_then(|id| state.deletes.get(&id)) {
            return Ok(receipt.clone());
        }
        let bytes = state.pending_bytes()
            .saturating_add(state.staged_total())
            .saturating_add(slot.len() as u64);
        if !state.has_room(slot, self.inner.capacity) || bytes > self.inner.max_pending_bytes {
            state.stats.rejected_full += 1;
            return Err(DeleteSlotError::QueueFull);
        }
        let id = state.next_id;
        state.next_id += 1;
        let rev = state.accept_rev(slot);
        let receipt = DeleteReceipt { id, rev, result: Arc::default() };
        state.deletes.insert(id, receipt.clone());
        state.queue.push_back(QueuedOp::Delete(PendingDelete {
            id, rev, slot: slot.to_owned(), submitted_at: now, deadline,
        }));
        state.stats.delete_submitted += 1;
        state.refresh_pending_stats();
        state.stats.max_pending = state.stats.max_pending.max(state.stats.pending);
        drop(state);
        self.inner.work.notify_one();
        Ok(receipt)
    }

    /// Queues and waits for a delete. An expired request before admission
    /// returns Timeout. After admission the caller can keep polling the
    /// receipt in Pending. A delete that expires in the queue is never applied.
    pub fn delete_slot(&self, slot: &str, timeout: Duration) -> Result<(), DeleteSlotError> {
        let deadline = Instant::now() + timeout;
        let receipt = self.try_delete(slot, deadline.saturating_duration_since(Instant::now()))?;
        let mut state = lock(&self.inner.state);
        loop {
            if let Some(result) = receipt.result() {
                return result.map_err(DeleteSlotError::Slot);
            }
            let now = Instant::now();
            if now >= deadline {
                return Err(DeleteSlotError::Pending(receipt));
            }
            let (guard, _) = self.inner.done.wait_timeout(state, deadline - now)
                .unwrap_or_else(|poison| poison.into_inner());
            state = guard;
        }
    }

    /// Number of queued and running operations.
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
        state.snapshot_stats()
    }

    /// Flushes every pending job and stops the IO thread within the shutdown
    /// timeout (idempotent, plan 94 S1). Returns how the worker was finished.
    pub fn shutdown(mut self) -> ShutdownOutcome {
        self.stop()
    }

    fn stop(&mut self) -> ShutdownOutcome {
        {
            let mut state = lock(&self.inner.state);
            state.closing = true;
        }
        self.inner.work.notify_all();
        self.inner.done.notify_all();
        let Some(worker) = self.worker.take() else {
            return ShutdownOutcome::Joined;
        };
        let started = Instant::now();
        let deadline = started + self.stop_timeout;
        let mut state = lock(&self.inner.state);
        loop {
            if state.worker_exited {
                drop(state);
                let _ = worker.join();
                return ShutdownOutcome::Joined;
            }
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            let (guard, _) = self
                .inner
                .done
                .wait_timeout(state, deadline - now)
                .unwrap_or_else(|poison| poison.into_inner());
            state = guard;
        }
        drop(state);
        let waited_ms = started.elapsed().as_millis() as u64;
        // The worker is stuck (a hung disk or a blocking completion sink):
        // Stop waiting and cancel only work that can still be stopped.
        // The worker retains ownership of a commit already in progress.
        drop(worker);
        let (failed_ops, pending_commit, outcomes) = settle_aborted(
            &self.inner,
            "the save IO worker did not finish within the shutdown timeout",
            true,
        );
        self.inner.done.notify_all();
        // The original sink may itself be wedged. Never call it inline on
        // the shutdown thread after the deadline has already expired.
        if !outcomes.is_empty() && lock(&self.inner.state).sink.is_some() {
            let inner = Arc::clone(&self.inner);
            if let Err(error) = std::thread::Builder::new()
                .name("gwe-slot-abort".into())
                .spawn(move || {
                    for outcome in outcomes {
                        deliver_sink(&inner, &outcome);
                    }
                })
            {
                eprintln!("gwe-save: cannot dispatch aborted notifications: {error}");
            }
        }
        eprintln!(
            "gwe-save: the save IO worker did not finish within {waited_ms} ms; detached it and failed {failed_ops} pending operation(s), pending commit {pending_commit:?}"
        );
        ShutdownOutcome::Detached {
            waited_ms,
            failed_ops,
            pending_commit,
        }
    }
}

impl Drop for SlotIo {
    fn drop(&mut self) {
        // Pending mandatory / autosave jobs are finished before the writer
        // goes away (bounded by the shutdown timeout: a stuck worker is
        // detached and only operations before the commit gate are failed).
        let _ = self.stop();
    }
}

/// The container CRC32 trailer of `bytes` (the `GWESAVE` format ends with a
/// little-endian CRC32, so the identity of the committed bytes costs nothing).
pub fn container_digest(bytes: &[u8]) -> u32 {
    if bytes.len() >= 4 {
        let mut tail = [0u8; 4];
        tail.copy_from_slice(&bytes[bytes.len() - 4..]);
        u32::from_le_bytes(tail)
    } else {
        0
    }
}

/// Result of executing one operation on the worker.
enum OpResult {
    Written { info: SlotInfo, digest: u32, encode_ms: f64 },
    Failed(SlotError),
    Deleted,
}

fn worker_loop(inner: Arc<Inner>) {
    let body = Arc::clone(&inner);
    let panicked = std::panic::catch_unwind(AssertUnwindSafe(move || worker_main(&body))).is_err();
    if panicked {
        // The worker died outside a guarded section: fail every pending
        // operation (with delivery to the completion sink) so no waiter
        // blocks forever.
        abort_pending(&inner, "the save IO worker panicked");
    }
    {
        let mut state = lock(&inner.state);
        state.worker_exited = true;
    }
    // `stop` waits for the exit on `done` (with a deadline) before joining.
    inner.done.notify_all();
}

fn worker_main(inner: &Arc<Inner>) {
    let me = std::thread::current().id();
    {
        let mut state = lock(&inner.state);
        state.worker = Some(me);
    }
    loop {
        let op = {
            let mut state = lock(&inner.state);
            loop {
                if let Some(op) = state.queue.pop_front() {
                    state.running = Some(op.running());
                    state.running_bytes = op.bytes();
                    state.refresh_pending_stats();
                    break Some(op);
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
        let Some(op) = op else {
            // Closing and the queue is drained: wake every waiter.
            {
                let mut state = lock(&inner.state);
                state.running = None;
                state.running_bytes = 0;
                state.refresh_pending_stats();
            }
            inner.done.notify_all();
            return;
        };
        process_op(inner, op);
    }
}

fn process_op(inner: &Arc<Inner>, op: QueuedOp) {
    let _z = gwe_profiler::zone!("worker/save/operation");
    let meta = op.running();
    let started = Instant::now();
    let queue_wait_ms = started
        .saturating_duration_since(op.submitted_at())
        .as_secs_f64()
        * 1000.0;
    let hooks = lock(&inner.state).hooks.clone();
    // The injected slow-disk delay counts as write time (it simulates the
    // disk, not queue wait).
    let write_started = Instant::now();
    let result = std::panic::catch_unwind(AssertUnwindSafe(|| run_op(inner, &op, &hooks)));
    let write_ms = write_started.elapsed().as_secs_f64() * 1000.0;
    let result = match result {
        Ok(result) => result,
        Err(_) => OpResult::Failed(SlotError::Io {
            path: slot_path(inner, &meta.slot),
            kind: std::io::ErrorKind::Other,
            message: "the save operation panicked".to_owned(),
        }),
    };
    // 1. Publish the outcome (state, stats, per-slot history, `wait`): every
    //    waiter and the completion sink see the finished job. A cancelled
    //    operation was removed from running by shutdown. A detached commit
    //    still owns its id and publishes its real result exactly once.
    let outcome = {
        let mut state = lock(&inner.state);
        if state.running.as_ref().is_none_or(|running| running.id != meta.id) {
            None
        } else {
            let outcome = state.settle(&meta, result, queue_wait_ms, write_ms);
            state.delivering = outcome.as_ref().map(|o| o.id);
            outcome
        }
    };
    // 2. Deliver the external completion handler outside the lock and after
    //    the job stopped being `running`; a panicking handler is caught. The
    //    waiters are woken only afterwards (plan 94 S1), so a caller that
    //    observes the finished job also observes the delivered result.
    if let Some(outcome) = outcome {
        deliver_sink(inner, &outcome);
        let mut state = lock(&inner.state);
        state.delivering = None;
        state.trim_outcomes();
    }
    inner.done.notify_all();
}

fn slot_path(inner: &Inner, slot: &str) -> String {
    inner
        .manager
        .path_for(slot)
        .map(|path| path.display().to_string())
        .unwrap_or_else(|_| slot.to_owned())
}

/// Serialize the final cancellation decision with shutdown. Do not hold
/// the mutex during the filesystem call, which may block indefinitely.
fn begin_commit(inner: &Inner, op: &QueuedOp) -> Result<(), SlotError> {
    #[cfg(any(test, feature = "commit-probe"))]
    let probe = lock(&inner.commit_probe).clone();
    #[cfg(any(test, feature = "commit-probe"))]
    if let Some(probe) = &probe {
        probe(false);
    }
    {
        let mut state = lock(&inner.state);
        if state.aborted || state.running.as_ref().is_none_or(|running| running.id != op.id()) {
            return Err(SlotError::Io {
                path: slot_path(inner, op.slot()),
                kind: std::io::ErrorKind::Interrupted,
                message: "writer stopped before commit".into(),
            });
        }
        if matches!(op, QueuedOp::Delete(delete) if Instant::now() >= delete.deadline) {
            return Err(SlotError::Io {
                path: slot_path(inner, op.slot()),
                kind: std::io::ErrorKind::TimedOut,
                message: "the delete expired before removal".into(),
            });
        }
        state.running.as_mut().expect("checked running id").committing = true;
    }
    #[cfg(any(test, feature = "commit-probe"))]
    if let Some(probe) = &probe {
        probe(true);
    }
    Ok(())
}

fn run_op(inner: &Inner, op: &QueuedOp, hooks: &IoHooks) -> OpResult {
    let _z = gwe_profiler::zone!("worker/save/io");
    let _kind = match op {
        QueuedOp::Write(_) => gwe_profiler::tracy_zone!("save/write"),
        QueuedOp::Delete(_) => gwe_profiler::tracy_zone!("save/delete"),
    };
    if !hooks.write_delay.is_zero() {
        std::thread::sleep(hooks.write_delay);
    }
    if lock(&inner.state).aborted {
        return OpResult::Failed(SlotError::Io {
            path: slot_path(inner, op.slot()),
            kind: std::io::ErrorKind::Interrupted,
            message: "writer stopped before starting disk operation".into(),
        });
    }
    match op {
        QueuedOp::Write(job) => {
            let staged;
            let (encoded, encode_ms) = match &job.payload {
                SavePayload::Encoded(bytes) => (bytes, 0.0),
                SavePayload::Captured(file) => {
                    let _z = gwe_profiler::zone!("worker/save/encode");
                    let started = Instant::now();
                    staged = match inner.manager.encode_for_slot(&file.metadata.slot, file) {
                        Ok(slot) => slot,
                        Err(error) => return OpResult::Failed(error),
                    };
                    debug_assert_eq!(file.encoded_size(), staged.bytes.len() as u64);
                    (&staged, started.elapsed().as_secs_f64() * 1e3)
                }
            };
            let result = inner.manager.publish_encoded(
                encoded,
                job.create_only,
                &mut || {
                    if hooks.fail_before_rename {
                        return Err(std::io::Error::other("injected write failure before rename"));
                    }
                    Ok(())
                },
                &mut || begin_commit(inner, op),
            );
            match result {
                Ok(info) => OpResult::Written {
                    info,
                    digest: container_digest(&encoded.bytes),
                    encode_ms,
                },
                Err(error) => OpResult::Failed(error),
            }
        }
        QueuedOp::Delete(delete) => {
            // The caller's timeout is the deadline of the delete itself
            // (plan 94 S2): a delete the worker reaches too late must not
            // remove the slot file after the caller already gave up on it.
            if Instant::now() >= delete.deadline {
                return OpResult::Failed(SlotError::Io {
                    path: slot_path(inner, &delete.slot),
                    kind: std::io::ErrorKind::TimedOut,
                    message: "the delete expired before the writer reached it".to_owned(),
                });
            }
            match inner.manager.delete_with_gate(&delete.slot, || begin_commit(inner, op)) {
                Ok(()) => OpResult::Deleted,
                Err(error) => OpResult::Failed(error),
            }
        }
    }
}

fn deliver_sink(inner: &Arc<Inner>, outcome: &JobOutcome) {
    let sink = lock(&inner.state).sink.clone();
    let Some(sink) = sink else {
        return;
    };
    let result = std::panic::catch_unwind(AssertUnwindSafe(|| sink(outcome)));
    if result.is_err() {
        let mut state = lock(&inner.state);
        state.stats.sink_panics += 1;
        log_sink_panic(outcome);
    }
}

fn log_sink_panic(outcome: &JobOutcome) {
    // gwe-save has no logging dependency: keep the notice on stderr, which the
    // host already captures for the save pipeline.
    eprintln!(
        "gwe-save: the completion sink panicked for slot '{}' (job {})",
        outcome.slot, outcome.id
    );
}

impl State {
    /// Publishes the result of `meta`: clears `running`, updates the counters
    /// and the per-slot history, stores the outcome. Returns the [`JobOutcome`]
    /// of a write (for the completion sink), `None` for a delete.
    fn settle(
        &mut self,
        meta: &RunningOp,
        result: OpResult,
        queue_wait_ms: f64,
        write_ms: f64,
    ) -> Option<JobOutcome> {
        // Cancelling the queued tail must not clear an irreversible head.
        if self.running.as_ref().is_some_and(|running| running.id == meta.id) {
            self.running = None;
            self.running_bytes = 0;
        }
        self.stats.total_queue_wait_ms += queue_wait_ms;
        self.stats.max_queue_wait_ms = self.stats.max_queue_wait_ms.max(queue_wait_ms);
        self.stats.last_queue_wait_ms = queue_wait_ms;
        self.stats.total_write_ms += write_ms;
        self.stats.max_write_ms = self.stats.max_write_ms.max(write_ms);
        self.stats.last_write_ms = write_ms;
        let slot = meta.slot.clone();
        let outcome = match meta.kind {
            OpKind::Write(save_kind) => {
                let mut encode_ms = 0.0;
                let (status, settled) = match result {
                    OpResult::Written { info, digest, encode_ms: measured } => {
                        encode_ms = measured;
                        let bytes = SlotBytesId {
                            rev: meta.rev,
                            bytes: meta.bytes,
                            digest,
                        };
                        (
                            JobStatus::Written(info),
                            SettledOp {
                                rev: meta.rev,
                                kind: SlotOutcomeKind::Written,
                                error: None,
                                bytes: Some(bytes),
                            },
                        )
                    }
                    OpResult::Failed(error) => (
                        JobStatus::Failed(error.clone()),
                        SettledOp {
                            rev: meta.rev,
                            kind: SlotOutcomeKind::Failed,
                            error: Some(error),
                            bytes: None,
                        },
                    ),
                    OpResult::Deleted => (
                        JobStatus::Failed(SlotError::Io {
                            path: slot.clone(),
                            kind: std::io::ErrorKind::Other,
                            message: "a write job finished as a delete".to_owned(),
                        }),
                        SettledOp {
                            rev: meta.rev,
                            kind: SlotOutcomeKind::Failed,
                            error: None,
                            bytes: None,
                        },
                    ),
                };
                let outcome = JobOutcome {
                    id: meta.id,
                    slot: slot.clone(),
                    kind: save_kind,
                    rev: meta.rev,
                    status,
                    bytes: meta.bytes,
                    queue_wait_ms,
                    write_ms,
                    encode_ms,
                };
                match &outcome.status {
                    JobStatus::Written(_) => {
                        self.stats.written += 1;
                        self.stats.bytes_written += outcome.bytes;
                    }
                    JobStatus::Failed(_) => self.stats.failed += 1,
                    // `settle` never produces a superseded outcome (only a
                    // coalescing `submit` does, under the replaced job's id).
                    JobStatus::Superseded => {}
                }
                self.record_settled(&slot, settled);
                self.store_outcome(outcome.clone());
                Some(outcome)
            }
            OpKind::Delete => {
                match result {
                    OpResult::Deleted => {
                        self.stats.deleted += 1;
                        self.record_settled(
                            &slot,
                            SettledOp {
                                rev: meta.rev,
                                kind: SlotOutcomeKind::Deleted,
                                error: None,
                                bytes: None,
                            },
                        );
                        self.clear_committed(&slot);
                        self.store_delete_outcome(meta.id, Ok(()));
                    }
                    OpResult::Failed(error) => {
                        self.stats.delete_failed += 1;
                        self.record_settled(
                            &slot,
                            SettledOp {
                                rev: meta.rev,
                                kind: SlotOutcomeKind::DeleteFailed,
                                error: Some(error.clone()),
                                bytes: None,
                            },
                        );
                        self.store_delete_outcome(meta.id, Err(error));
                    }
                    OpResult::Written { .. } => {
                        self.stats.delete_failed += 1;
                        let error = SlotError::Io {
                            path: slot.clone(),
                            kind: std::io::ErrorKind::Other,
                            message: "a delete job finished as a write".to_owned(),
                        };
                        self.record_settled(
                            &slot,
                            SettledOp {
                                rev: meta.rev,
                                kind: SlotOutcomeKind::DeleteFailed,
                                error: Some(error.clone()),
                                bytes: None,
                            },
                        );
                        self.store_delete_outcome(meta.id, Err(error));
                    }
                }
                None
            }
        };
        self.refresh_pending_stats();
        outcome
    }
}

/// Fails every pending operation of a worker that died (a panic) or did not
/// finish within the shutdown timeout, so no waiter (or reader) blocks
/// forever; the writer refuses new work afterwards.
///
/// Uses the same completion path as a finished job: every failed write is
/// delivered to the completion sink outside the lock and the waiters are only
/// woken afterwards (plan 94 S1/S2). Returns the number of failed operations.
fn abort_pending(inner: &Arc<Inner>, reason: &str) -> usize {
    let (failed_ops, _, outcomes) = settle_aborted(inner, reason, false);
    for outcome in outcomes {
        deliver_sink(inner, &outcome);
    }
    inner.done.notify_all();
    failed_ops
}

fn settle_aborted(
    inner: &Arc<Inner>,
    reason: &str,
    detached: bool,
) -> (usize, Option<JobId>, Vec<JobOutcome>) {
    let mut outcomes: Vec<JobOutcome> = Vec::new();
    let pending_commit;
    let failed_ops = {
        let mut state = lock(&inner.state);
        state.closing = true;
        // A detached / panicked worker must never publish a second outcome
        // for an operation settled here.
        state.aborted = true;
        pending_commit = state.running.as_ref()
            .filter(|op| detached && op.committing)
            .map(|op| op.id);
        let mut ops: Vec<RunningOp> = Vec::new();
        if pending_commit.is_none() {
            if let Some(running) = state.running.take() {
                ops.push(running);
            }
            state.running_bytes = 0;
        }
        while let Some(op) = state.queue.pop_front() {
            ops.push(op.running());
        }
        for op in &ops {
            let error = SlotError::Io {
                path: slot_path(inner, &op.slot),
                kind: std::io::ErrorKind::Other,
                message: reason.to_owned(),
            };
            if let Some(outcome) = state.settle(op, OpResult::Failed(error), 0.0, 0.0) {
                outcomes.push(outcome);
            }
        }
        state.refresh_pending_stats();
        ops.len()
    };
    (failed_ops, pending_commit, outcomes)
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
    fn captured_generation_obeys_budget_and_cancels_before_commit_on_timeout() {
        let temp = TempDir::new("captured");
        let manager = SlotManager::for_appdata_kind(&temp.0, crate::slot::SlotKind::Client);
        let mut io = SlotIo::with_limits(manager.clone(), 1, 2048);
        io.set_max_job_bytes(2048);
        let first = file_for("world", 1, &[1; 16]);
        let bytes = first.encode().unwrap();
        assert_eq!(first.encoded_size(), bytes.len() as u64);
        let id = io.submit_captured(SaveKind::Mandatory, first, Duration::ZERO).unwrap();
        let outcome = io.wait(id).unwrap();
        assert!(outcome.is_written());
        assert_eq!(outcome.bytes, bytes.len() as u64);
        assert!(io.submit_captured(SaveKind::Autosave,
            file_for("world", 2, &[2; 2048]), Duration::ZERO).is_err());
        io.set_hooks(slow(200));
        let id = io.submit_captured(SaveKind::Mandatory,
            file_for("world", 3, &[3; 16]), Duration::ZERO).unwrap();
        assert!(io.wait_timeout(id, Duration::from_millis(5)).is_err());
        io.set_shutdown_timeout(Duration::from_millis(5));
        assert!(matches!(io.shutdown(), ShutdownOutcome::Detached {
            pending_commit: None, failed_ops: 1, ..
        }));
        std::thread::sleep(Duration::from_millis(230));
        assert_eq!(manager.load_bytes("world").unwrap(), bytes);
        assert!(manager.previous_generation("world").is_err());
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
        assert_eq!(outcome.rev, 1);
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
        assert_eq!((o1.rev, o2.rev), (1, 2), "per-slot revisions are monotonic");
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
        assert_ne!(a1, a2, "each coalesced autosave keeps its own receipt");
        let o1 = io.wait(a1).expect("replaced autosave outcome");
        assert_eq!(o1.status, JobStatus::Superseded, "the replaced job never ran");
        assert!(o1.error().is_none(), "superseded is not a failure: {o1:?}");
        assert!(o1.slot_info().is_none());
        let stats = io.stats();
        assert_eq!(stats.coalesced, 1);
        assert_eq!(stats.submitted, 3);
        assert_eq!(stats.pending, 2, "running job + one queued autosave");
        io.wait(busy).unwrap();
        let o2 = io.wait(a2).expect("newer autosave outcome");
        assert!(o2.is_written(), "{o2:?}");
        assert_eq!(o2.slot_info().unwrap().metadata.as_ref().unwrap().tick, 11);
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
    fn autosave_after_a_manual_save_is_appended_not_coalesced(/* plan 62 Q1 */) {
        // Autosave A -> manual B -> autosave C of one slot while the writer is
        // busy with another slot. Before the fix C replaced A in place, so the
        // older B was written last and the slot ended up with the stale B.
        let temp = TempDir::new("abc");
        let manager = temp.manager();
        let io = SlotIo::new(manager.clone());
        io.set_hooks(slow(60));
        let busy = io
            .submit(SaveKind::Mandatory, encoded(&manager, "other", 1, &[0u8; 16]))
            .unwrap();
        let a = io
            .try_submit(SaveKind::Autosave, encoded(&manager, "auto", 1, &[1u8; 32]))
            .unwrap();
        let b = io
            .submit(SaveKind::Mandatory, encoded(&manager, "auto", 2, &[2u8; 32]))
            .unwrap();
        let c = io
            .try_submit(SaveKind::Autosave, encoded(&manager, "auto", 3, &[3u8; 32]))
            .unwrap();
        assert_ne!(a, c, "C must not replace A before the manual barrier B");
        assert_ne!(b, c);
        assert_eq!(io.stats().coalesced, 0);
        assert_eq!(io.stats().superseded, 0);
        // A keeps its own id and its own result: a waiter of A gets A.
        let oa = io.wait(a).expect("A outcome");
        assert!(oa.is_written(), "{oa:?}");
        let info = oa.slot_info().expect("A info");
        assert_eq!(
            info.metadata.as_ref().unwrap().tick,
            1,
            "the queued A is written with its own bytes"
        );
        let ob = io.wait(b).expect("B outcome");
        assert_eq!(ob.slot_info().unwrap().metadata.as_ref().unwrap().tick, 2);
        assert!(io.wait(c).unwrap().is_written());
        assert!(io.wait(busy).unwrap().is_written());
        let stats = io.flush();
        assert_eq!(stats.written, 4);
        // After the flush the file is the newest autosave C, not the older B.
        let loaded = manager.load("auto").expect("auto");
        assert_eq!(loaded.metadata.tick, 3, "C (autosave) is the final file");
        assert_eq!(loaded.section_bytes("World/Sim"), Some(&[3u8; 32][..]));
        // The per-slot revisions are 1 (A), 2 (B), 3 (C).
        let revision = io.slot_revision("auto");
        assert_eq!(revision.accepted, 3);
        assert_eq!(revision.settled, 3);
        assert_eq!(revision.last, SlotOutcomeKind::Written);
        assert_eq!(revision.committed, 3);
        assert!(!revision.has_pending());
        assert!(revision.newest_committed());
        assert!(part_files(&manager).is_empty());
    }

    #[test]
    fn coalesced_autosave_settles_its_replaced_revision_as_superseded() {
        let temp = TempDir::new("superseded");
        let manager = temp.manager();
        let io = SlotIo::new(manager.clone());
        io.set_hooks(slow(60));
        let busy = io
            .submit(SaveKind::Mandatory, encoded(&manager, "other", 1, &[0u8; 16]))
            .unwrap();
        let _a = io
            .try_submit(SaveKind::Autosave, encoded(&manager, "auto", 1, &[1u8; 32]))
            .unwrap();
        let _c = io
            .try_submit(SaveKind::Autosave, encoded(&manager, "auto", 2, &[2u8; 32]))
            .unwrap();
        // Revision 1 of the slot was replaced before it was written.
        let settled = io
            .wait_slot_revision("auto", 1, Duration::from_secs(5))
            .expect("settle rev 1");
        assert_eq!(settled.kind, SlotOutcomeKind::Superseded);
        io.wait(busy).unwrap();
        io.flush();
        let settled = io
            .wait_slot_revision("auto", 2, Duration::from_secs(5))
            .expect("settle rev 2");
        assert_eq!(settled.kind, SlotOutcomeKind::Written);
        let bytes = settled.bytes.expect("committed bytes");
        assert_eq!(bytes.rev, 2);
        let on_disk = manager.load_bytes("auto").unwrap();
        assert_eq!(bytes.bytes, on_disk.len() as u64);
        assert_eq!(bytes.digest, container_digest(&on_disk));
        assert_eq!(io.stats().superseded, 0, "no appended autosave here");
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
    fn byte_budget_counts_the_running_job_and_coalesced_replacements() {
        // Plan 62 Q2: a running 40 MiB write plus a queued 40 MiB buffer used
        // to pass the 64 MiB check (`queue.is_empty()` ignored the running
        // job), and a coalescing autosave skipped the check altogether.
        let temp = TempDir::new("bytes");
        let manager = temp.manager();
        let limit = 64 * 1024 * 1024;
        let io = SlotIo::with_limits(manager.clone(), 4, limit);
        io.set_hooks(slow(500));
        let big = vec![1u8; 40 * 1024 * 1024];
        let big_enc = encoded(&manager, "a", 1, &big);
        let big_bytes = big_enc.bytes.len() as u64;
        let running = io
            .submit(SaveKind::Mandatory, big_enc.clone())
            .unwrap();
        std::thread::sleep(Duration::from_millis(30));
        assert_eq!(io.pending_bytes(), big_bytes, "the running job counts");
        // 40 MiB running + 40 MiB queued = 80 MiB > 64 MiB: rejected.
        assert_eq!(
            io.try_submit(SaveKind::Mandatory, encoded(&manager, "b", 1, &big)),
            Err(SubmitError::QueueFull)
        );
        // A coalescing autosave for the running slot cannot fit either (its
        // replacement does not free anything: the running job is not queued).
        assert_eq!(
            io.try_submit(SaveKind::Autosave, big_enc),
            Err(SubmitError::QueueFull)
        );
        // A small queued autosave fits, and replacing it with a large one is
        // checked as `running + queued − replaced + new`.
        let small = io
            .try_submit(SaveKind::Autosave, encoded(&manager, "c", 1, &[0u8; 1024]))
            .unwrap();
        assert_eq!(
            io.pending_for_slot("a"),
            1,
            "the running job must still be writing when the budget is checked"
        );
        assert_eq!(
            io.try_submit(SaveKind::Autosave, encoded(&manager, "c", 2, &big)),
            Err(SubmitError::QueueFull),
            "40 MiB running + 40 MiB replacing the 1 KiB autosave must not fit"
        );
        // The small autosave is still queued and untouched.
        assert_eq!(io.pending_for_slot("c"), 1);
        assert!(io.wait(running).unwrap().is_written());
        let outcome = io.wait(small).expect("small autosave");
        assert!(outcome.is_written());
        assert_eq!(
            outcome.bytes,
            encoded(&manager, "c", 1, &[0u8; 1024]).bytes.len() as u64,
            "the queued small autosave was written with its own bytes"
        );
        io.flush();
        assert_eq!(io.stats().written, 2);
        assert_eq!(io.stats().rejected_full, 3);
        assert!(!manager.exists("b").unwrap());

        // An oversized single write is accepted only when there is no other
        // work at all: here the worker is idle, so a 70 MiB write goes through.
        let io2 = SlotIo::with_limits(manager.clone(), 4, limit);
        // Two 40 MiB sections: the container is larger than the 64 MiB budget
        // (a single section may not exceed 64 MiB, see MAX_SECTION_BYTES).
        let huge_part = vec![2u8; 40 * 1024 * 1024];
        let huge_enc = {
            let mut file = SaveFile::new(metadata("huge", 1));
            file.set_section(Section::new("World/Sim", 1, huge_part.clone()))
                .unwrap();
            file.set_section(Section::new("Items", 1, huge_part))
                .unwrap();
            manager.encode_for_slot("huge", &file).unwrap()
        };
        assert!(
            huge_enc.bytes.len() as u64 > limit,
            "the test payload must exceed the budget: {} bytes",
            huge_enc.bytes.len()
        );
        let single = io2
            .try_submit(SaveKind::Mandatory, huge_enc.clone())
            .expect("a single oversized write with no other work is accepted");
        assert!(io2.wait(single).unwrap().is_written());
        io2.flush();
        // With another job running the oversized write is rejected.
        io2.set_hooks(slow(500));
        let other = io2
            .submit(SaveKind::Mandatory, encoded(&manager, "other", 1, &[0u8; 64]))
            .unwrap();
        std::thread::sleep(Duration::from_millis(30));
        assert_eq!(io2.pending_for_slot("other"), 1, "the other job is running");
        assert_eq!(
            io2.try_submit(SaveKind::Mandatory, huge_enc),
            Err(SubmitError::QueueFull),
            "an oversized write is not allowed next to other work"
        );
        io2.wait(other).unwrap();
        io2.flush();
    }

    #[test]
    fn staged_snapshots_count_in_the_budget_and_are_released_on_drop() {
        let temp = TempDir::new("staged");
        let manager = temp.manager();
        let limit = 64 * 1024 * 1024;
        let io = Arc::new(SlotIo::with_limits(manager.clone(), 4, limit));
        let payload = vec![3u8; 40 * 1024 * 1024];
        let enc = encoded(&manager, "big", 1, &payload);
        let bytes = enc.bytes.len() as u64;
        // Another thread stages a prepared (not yet submitted) snapshot and
        // holds the reservation while this thread submits.
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let (ready_tx, ready_rx) = std::sync::mpsc::channel::<()>();
        let stager = Arc::clone(&io);
        let staging = std::thread::spawn(move || {
            let guard = stager.stage_snapshot(bytes);
            ready_tx.send(()).unwrap();
            let _ = release_rx.recv();
            drop(guard);
        });
        ready_rx.recv().unwrap();
        assert_eq!(io.staged_bytes(), bytes);
        // The staged snapshot counts: 40 MiB staged + 40 MiB new > 64 MiB.
        assert_eq!(
            io.try_submit(SaveKind::Mandatory, enc.clone()),
            Err(SubmitError::QueueFull)
        );
        release_tx.send(()).unwrap();
        staging.join().unwrap();
        assert_eq!(io.staged_bytes(), 0);
        let id = io
            .try_submit(SaveKind::Mandatory, enc)
            .expect("after the reservation is released the write fits");
        assert!(io.wait(id).unwrap().is_written());
        io.flush();
        // The same thread's own staged bytes are not counted twice.
        let enc = encoded(&manager, "big2", 1, &payload);
        let own = io.stage_snapshot(bytes);
        let id = io
            .try_submit(SaveKind::Mandatory, enc)
            .expect("own staged bytes are the same buffer, not extra memory");
        drop(own);
        assert!(io.wait(id).unwrap().is_written());
        io.flush();
    }

    #[test]
    fn waiting_submitters_are_bounded() {
        let temp = TempDir::new("waiters");
        let manager = temp.manager();
        let io = Arc::new(SlotIo::with_options(manager.clone(), 1, DEFAULT_MAX_PENDING_BYTES, 1));
        let release = hold_writer(&io);
        let queued = io
            .try_submit(SaveKind::Mandatory, encoded(&manager, "b", 1, &[0u8; 8]))
            .unwrap();
        // One waiter is allowed to block; a second one is rejected at once.
        let waiter_io = Arc::clone(&io);
        let waiter = std::thread::spawn(move || {
            waiter_io.submit_with_timeout(
                SaveKind::Mandatory,
                encoded(waiter_io.manager(), "c", 1, &[0]),
                Duration::from_secs(5),
            )
        });
        let deadline = Instant::now() + Duration::from_secs(5);
        while io.stats().waiters == 0 && Instant::now() < deadline {
            std::thread::yield_now();
        }
        assert_eq!(io.stats().waiters, 1, "one submitter is blocked");
        let rejected = io.submit_with_timeout(
            SaveKind::Mandatory,
            encoded(&manager, "d", 1, &[0]),
            Duration::from_secs(1),
        );
        assert_eq!(rejected, Err(SubmitError::QueueFull), "second waiter rejected");
        // The worker is still blocked. A wait on the disk cannot satisfy this call.
        assert_eq!(io.stats().rejected_waiters, 1);
        assert_eq!(io.stats().waiters, 1);
        release.send(()).unwrap();
        let late = waiter.join().unwrap().expect("first waiter got the freed slot");
        for id in [queued, late] {
            assert!(io.wait(id).unwrap().is_written());
        }
        io.flush();
        assert_eq!(io.stats().waiters, 0);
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
        assert_eq!(outcome.rev, 2, "the failed revision is still numbered");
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
        // The revision state tells a reader that the newest write failed while
        // the previous bytes are still the committed ones.
        let revision = io.slot_revision("quick");
        assert_eq!(revision.accepted, 2);
        assert_eq!(revision.settled, 2);
        assert_eq!(revision.last, SlotOutcomeKind::Failed);
        assert!(revision.newest_failed());
        assert_eq!(revision.committed, 1);
        let settled = io
            .wait_slot_revision("quick", 2, Duration::from_secs(1))
            .unwrap();
        assert_eq!(settled.kind, SlotOutcomeKind::Failed);
        assert!(settled.error.is_some());
        assert!(settled.bytes.is_none());
        // The writer keeps working after a failure.
        io.set_hooks(IoHooks::default());
        let repaired = io
            .submit(SaveKind::Mandatory, encoded(&manager, "quick", 3, &[3u8; 64]))
            .unwrap();
        assert!(io.wait(repaired).unwrap().is_written());
        assert_eq!(manager.load("quick").unwrap().metadata.tick, 3);
    }

    #[test]
    fn delete_alias_does_not_hide_or_impersonate_a_writer() {
        let temp = TempDir::new("alias-delete");
        let manager = temp.manager();
        let io = SlotIo::new(manager.clone());
        let timeout = Duration::from_secs(10);
        let (entered, ready) = std::sync::mpsc::channel();
        let (resume, wait) = std::sync::mpsc::channel();
        let wait = Mutex::new(wait);
        *lock(&io.inner.commit_probe) = Some(Arc::new(move |committing| {
            if !committing {
                entered.send(()).unwrap();
                wait.lock().unwrap().recv_timeout(timeout).unwrap();
            }
        }));
        let id = io.try_submit(SaveKind::Mandatory, encoded(&manager, "quick", 1, &[1])).unwrap();
        ready.recv_timeout(timeout).unwrap();
        let deletion = io.try_delete("Quick", timeout).unwrap();
        let same = io.conflicting_write_name("quick");
        let other = io.conflicting_write_name("Quick");
        resume.send(()).unwrap();
        ready.recv_timeout(timeout).unwrap();
        let during_delete = io.conflicting_write_name("quick");
        resume.send(()).unwrap();
        io.flush();
        assert!(io.wait(id).unwrap().is_written());
        assert_eq!(deletion.result(), Some(Ok(())));
        assert_eq!(same, None);
        assert_eq!(other.as_deref(), Some("quick"));
        assert_eq!(during_delete, None);
    }

    #[test]
    fn delete_is_ordered_with_writes_of_the_same_slot() {
        // Plan 62 Q1: a confirmed delete must not be undone by a write that
        // was already accepted for the slot.
        let temp = TempDir::new("delete");
        let manager = temp.manager();
        let io = SlotIo::new(manager.clone());
        io.set_hooks(slow(80));
        // Delete first, write second: the write lands after the delete.
        let id = io
            .submit(SaveKind::Mandatory, encoded(&manager, "slot1", 1, &[1u8; 32]))
            .unwrap();
        let deleted = io.delete_slot("slot1", Duration::from_secs(5));
        assert!(deleted.is_ok(), "{deleted:?}");
        assert!(io.wait(id).unwrap().is_written(), "the pending write landed first");
        assert!(
            !manager.exists("slot1").unwrap(),
            "the delete runs after the pending write of the slot"
        );
        let revision = io.slot_revision("slot1");
        assert_eq!(revision.accepted, 2, "write rev 1, delete rev 2");
        assert_eq!(revision.last, SlotOutcomeKind::Deleted);
        assert_eq!(revision.committed, 0, "no committed bytes after a delete");
        // Delete of a missing slot is reported, not silently ignored.
        assert!(matches!(
            io.delete_slot("slot1", Duration::from_secs(1)),
            Err(DeleteSlotError::Slot(SlotError::NotFound { .. }))
        ));
        // A write accepted after the delete publishes the slot again.
        let id = io
            .submit(SaveKind::Mandatory, encoded(&manager, "slot1", 5, &[5u8; 32]))
            .unwrap();
        assert!(io.wait(id).unwrap().is_written());
        assert!(manager.exists("slot1").unwrap());
        assert_eq!(manager.load("slot1").unwrap().metadata.tick, 5);
        // Invalid slot names never reach the queue.
        assert!(matches!(
            io.delete_slot("../evil", Duration::from_secs(1)),
            Err(DeleteSlotError::Slot(SlotError::InvalidSlotName { .. }))
        ));
        let stats = io.flush();
        assert_eq!(stats.deleted, 1);
        assert_eq!(stats.delete_failed, 1, "the delete of a missing slot failed");
        assert_eq!(stats.delete_submitted, 2, "an invalid slot name never reaches the queue");
        assert_eq!(stats.written, 2);
    }

    #[test]
    fn a_sink_may_wait_for_its_own_job_and_cannot_deadlock_the_writer() {
        // Plan 62 Q2: the outcome is published before the sink runs and the
        // job is no longer `running`, so waiting from the sink must not block
        // the thread that has to finish the operation.
        let temp = TempDir::new("sink-reentrant");
        let manager = temp.manager();
        let io = Arc::new(SlotIo::new(manager.clone()));
        // (job id, on the IO thread, own outcome visible, flush returned at once)
        let seen: Arc<Mutex<Vec<(JobId, bool, bool, bool)>>> = Arc::new(Mutex::new(Vec::new()));
        let sink_io = Arc::clone(&io);
        let sink_seen = Arc::clone(&seen);
        io.set_completion_sink(Some(Arc::new(move |outcome: &JobOutcome| {
            let on_worker = sink_io.on_worker_thread();
            // Waiting for the job the sink was notified about returns at once.
            let own = sink_io
                .wait(outcome.id)
                .is_some_and(|waited| waited.id == outcome.id);
            // Waiting for the queue tail is refused instead of deadlocking.
            let started = Instant::now();
            let _ = sink_io.flush();
            let fast = started.elapsed() < Duration::from_millis(50);
            sink_seen
                .lock()
                .unwrap()
                .push((outcome.id, on_worker, own, fast));
        })));
        let first = io
            .submit(SaveKind::Mandatory, encoded(&manager, "quick", 1, &[1u8; 32]))
            .unwrap();
        let second = io
            .submit(SaveKind::Mandatory, encoded(&manager, "quick", 2, &[2u8; 32]))
            .unwrap();
        let started = Instant::now();
        assert!(io.wait(first).unwrap().is_written());
        assert!(io.wait(second).unwrap().is_written());
        io.flush();
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "the sink must not deadlock the writer"
        );
        let seen = seen.lock().unwrap().clone();
        assert_eq!(seen.len(), 2, "{seen:?}");
        for (id, on_worker, own, fast) in seen {
            assert!(on_worker, "the sink runs on the IO thread (job {id})");
            assert!(own, "the outcome of its own job is already published");
            assert!(fast, "flush from the IO thread must not wait");
        }
        assert!(
            io.stats().reentrant_calls >= 2,
            "flush from the IO thread is counted"
        );

        // A sink that tries to submit from the IO thread is refused instead of
        // blocking the writer, and the writer keeps working.
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let release_rx = Mutex::new(release_rx);
        let (result_tx, result_rx) = std::sync::mpsc::channel();
        let sink_io = Arc::downgrade(&io);
        let timeout = Duration::from_secs(5);
        io.set_hooks(IoHooks::default());
        io.set_completion_sink(Some(Arc::new(move |outcome| {
            if outcome.slot != "filler0" {
                return;
            }
            entered_tx.send(outcome.id).unwrap();
            release_rx.lock().unwrap().recv_timeout(timeout).expect("release full queue");
            let io = sink_io.upgrade().expect("writer still alive");
            let enc = encoded(io.manager(), "nested", 1, &[9u8; 16]);
            result_tx.send(io.submit(SaveKind::Mandatory, enc)).unwrap();
        })));
        for round in 0..100 {
            let first = io.submit(SaveKind::Mandatory,
                encoded(&manager, "filler0", round, &[0])).unwrap();
            assert_eq!(entered_rx.recv_timeout(timeout).expect("sink started"), first);
            // Even a new waiter arriving after settlement sees the barrier.
            assert!(matches!(io.wait_timeout(first, Duration::ZERO),
                Err(WaitSlotError::Timeout { .. })));
            let mut ids = vec![first];
            for index in 1..=4 {
                ids.push(io.try_submit(SaveKind::Mandatory,
                    encoded(&manager, &format!("filler{index}"), round, &[1])).unwrap());
            }
            assert_eq!(io.pending(), 4);
            release_tx.send(()).unwrap();
            assert_eq!(result_rx.recv_timeout(timeout).expect("nested submission"),
                Err(SubmitError::QueueFull));
            for id in ids {
                assert!(io.wait_timeout(id, timeout).expect("delivery").unwrap().is_written());
            }
        }
        let stats = io.flush();
        assert_eq!(stats.sink_panics, 0);
        assert_eq!(stats.written, 502, "2 + 100 x 5 writes, no nested job");
        assert!(!manager.exists("nested").unwrap());
    }

    /// Hold the writer at a known point with no sleeps or reliance on
    /// scheduler timing. Dropping the sender also unblocks a failed test.
    fn hold_writer(io: &SlotIo) -> std::sync::mpsc::Sender<()> {
        let (ready, entered) = std::sync::mpsc::channel();
        let (resume, wait) = std::sync::mpsc::channel();
        let wait = Mutex::new(wait);
        io.set_completion_sink(Some(Arc::new(move |outcome| {
            if outcome.slot == "gate" {
                ready.send(()).unwrap();
                let _ = wait.lock().unwrap().recv_timeout(Duration::from_secs(10));
            }
        })));
        io.submit(SaveKind::Mandatory, encoded(io.manager(), "gate", 1, &[1])).unwrap();
        entered.recv_timeout(Duration::from_secs(5)).expect("writer reached gate");
        resume
    }

    #[test]
    fn mandatory_result_survives_newer_autosave_completions_for_every_waiter() {
        let temp = TempDir::new("pinned-result");
        let manager = temp.manager();
        let io = Arc::new(SlotIo::new(manager.clone()));
        let release = hold_writer(&io);
        let id = io.try_submit(SaveKind::Mandatory, encoded(&manager, "quick", 1, &[1])).unwrap();
        let waiters: Vec<_> = (0..2).map(|_| {
            let io = io.clone();
            std::thread::spawn(move || io.wait_timeout(id, Duration::from_secs(10)))
        }).collect();
        let deadline = Instant::now() + Duration::from_secs(5);
        while lock(&io.inner.state).outcome_waiters.get(&id) != Some(&2) {
            assert!(Instant::now() < deadline, "both readers must pin the result");
            std::thread::yield_now();
        }
        let flood = || {
            for n in 0..=MAX_RETAINED_OUTCOMES {
                io.try_submit(SaveKind::Autosave,
                    encoded(&manager, "auto", n as u64, &[1])).unwrap();
            }
        };
        flood();
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let release_rx = Mutex::new(release_rx);
        io.set_completion_sink(Some(Arc::new(move |outcome| {
            if outcome.id == id {
                entered_tx.send(()).unwrap();
                release_rx.lock().unwrap().recv_timeout(Duration::from_secs(10)).unwrap();
            }
        })));
        release.send(()).unwrap();
        entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        // Completion order alone retains this older id at settlement.
        assert_eq!(lock(&io.inner.state).outcomes.back().unwrap().id, id);
        // Force another full window to pass while both readers await delivery.
        flood();
        release_tx.send(()).unwrap();
        for waiter in waiters {
            let result = waiter.join().unwrap().unwrap().expect("pinned result");
            assert_eq!(result.id, id);
            assert!(result.is_written());
        }
        io.flush();
        let state = lock(&io.inner.state);
        assert!(state.outcome_waiters.is_empty());
        assert_eq!(state.outcomes.len(), MAX_RETAINED_OUTCOMES);
    }

    #[test]
    fn shutdown_cancels_only_before_the_irreversible_filesystem_call() {
        let timeout = Duration::from_secs(5);
        for operation in ["create", "replace", "delete"] {
            for past_gate in [false, true] {
                let temp = TempDir::new("shutdown-commit");
                let manager = temp.manager();
                if operation != "create" {
                    manager.save("slot", &file_for("slot", 1, &[1])).unwrap();
                }
                let mut io = SlotIo::new(manager.clone());
                io.set_shutdown_timeout(Duration::ZERO);
                let inner = io.inner.clone();
                let (entered_tx, entered_rx) = std::sync::mpsc::channel();
                let (release_tx, release_rx) = std::sync::mpsc::channel();
                let release_rx = Mutex::new(release_rx);
                *lock(&inner.commit_probe) = Some(Arc::new(move |committing| {
                    if committing == past_gate {
                        entered_tx.send(()).unwrap();
                        release_rx.lock().unwrap().recv_timeout(timeout).unwrap();
                    }
                }));
                let (out_tx, out_rx) = std::sync::mpsc::channel();
                io.set_completion_sink(Some(Arc::new(move |job| {
                    out_tx.send(job.clone()).unwrap();
                })));
                let mut receipt = None;
                let id = match operation {
                    "create" => io.try_create(encoded(&manager, "slot", 2, &[2])).unwrap(),
                    "replace" => io.try_submit(SaveKind::Mandatory,
                        encoded(&manager, "slot", 2, &[2])).unwrap(),
                    _ => {
                        let delete = io.try_delete("slot", timeout).unwrap();
                        let id = delete.id;
                        receipt = Some(delete);
                        id
                    }
                };
                entered_rx.recv_timeout(timeout).expect("worker reached commit gate");
                let tail = io.try_delete("tail", timeout).unwrap();
                let ShutdownOutcome::Detached { failed_ops, pending_commit, .. } = io.shutdown()
                    else { panic!("worker paused at commit gate") };
                assert_eq!(pending_commit, past_gate.then_some(id));
                assert_eq!(failed_ops, if past_gate { 1 } else { 2 });
                assert!(tail.result().unwrap().is_err());
                if past_gate {
                    assert!(out_rx.try_recv().is_err());
                    if let Some(delete) = &receipt {
                        assert!(delete.result().is_none());
                    }
                }
                release_tx.send(()).unwrap();
                let state = lock(&inner.state);
                let (state, _) = inner.done.wait_timeout_while(state, timeout,
                    |state| !state.worker_exited).unwrap();
                assert!(state.worker_exited);
                assert_eq!(state.pending(), 0);
                drop(state);
                if let Some(delete) = receipt {
                    assert_eq!(delete.result().unwrap().is_ok(), past_gate);
                } else {
                    let result = out_rx.recv_timeout(timeout).unwrap();
                    assert_eq!(result.id, id);
                    assert_eq!(result.is_written(), past_gate);
                    assert!(out_rx.try_recv().is_err());
                }
                let expected = match (operation, past_gate) {
                    ("create", false) | ("delete", true) => None,
                    (_, true) => Some(2),
                    _ => Some(1),
                };
                assert_eq!(manager.load("slot").ok().map(|save| save.metadata.tick), expected);
                assert!(part_files(&manager).is_empty());
            }
        }
    }

    #[test]
    fn new_name_is_reserved_once_and_published_without_replace() {
        let temp = TempDir::new("create-reserve");
        let manager = temp.manager();
        let io = SlotIo::new(manager.clone());
        let release = hold_writer(&io);
        let first = io.try_create(encoded(&manager, "save1", 1, &[1])).unwrap();
        for name in ["save1", "Save1"] {
            assert_eq!(io.try_create(encoded(&manager, name, 2, &[2])), Err(SubmitError::Occupied));
            assert_eq!(io.slot_revision(name).accepted, 1);
            assert_eq!(io.pending_for_slot(name), 1);
        }
        // Another process takes the name after the menu chose it.
        manager.save("Save1", &file_for("Save1", 3, &[3])).unwrap();
        let good = manager.load_bytes("save1").unwrap();
        release.send(()).unwrap();
        assert!(io.wait(first).unwrap().error().is_some());
        assert_eq!(manager.load_bytes("save1").unwrap(), good);
        let ok = io.try_create(encoded(&manager, "save2", 4, &[4])).unwrap();
        assert!(io.wait(ok).unwrap().is_written());
        assert_eq!(manager.load("save2").unwrap().metadata.tick, 4);
        assert!(part_files(&manager).is_empty());
    }

    #[test]
    fn deletes_share_count_bytes_and_name_limits_and_keep_their_receipts() {
        let temp = TempDir::new("bounded-deletes");
        let manager = temp.manager();
        let io = SlotIo::with_limits(manager.clone(), 512, 16_384);
        let release = hold_writer(&io);
        let ttl = Duration::from_secs(30);
        let mut receipts = Vec::new();
        for n in 0..257 {
            let name = format!("victim{n}");
            let request = io.try_delete(&name, ttl);
            if n < MAX_TRACKED_SLOTS {
                let receipt = request.unwrap();
                assert_eq!(receipt.rev, 1);
                assert_eq!(io.try_delete(&name.to_uppercase(), ttl).unwrap().id, receipt.id);
                receipts.push(receipt);
            } else {
                assert_eq!(request, Err(DeleteSlotError::QueueFull));
                assert_eq!(io.slot_revision(&name).accepted, 0);
                assert_eq!(io.try_submit(SaveKind::Mandatory, encoded(&manager, &name, 1, &[1])),
                    Err(SubmitError::QueueFull));
            }
            if n >= 254 {
                assert!(io.slot_revisions().len() <= MAX_TRACKED_SLOTS);
            }
        }
        assert_eq!(io.pending(), MAX_TRACKED_SLOTS);
        release.send(()).unwrap();
        io.flush();
        assert_eq!(io.stats().delete_failed, receipts.len() as u64);
        for receipt in receipts {
            assert!(matches!(receipt.result(), Some(Err(SlotError::NotFound { .. }))));
        }
        assert_eq!(manager.list().unwrap().len(), 1);
        let small = SlotIo::with_limits(manager.clone(), 2, 5);
        let release = hold_writer(&small);
        let a = small.try_delete("three", ttl).unwrap();
        assert_eq!(small.pending_bytes(), 5);
        assert_eq!(small.try_delete("X", ttl), Err(DeleteSlotError::QueueFull));
        assert_eq!(small.slot_revision("X").accepted, 0);
        release.send(()).unwrap();
        small.flush();
        assert!(a.result().unwrap().is_err());
    }

    #[test]
    fn quick_failure_survives_diagnostic_eviction_until_recovery_or_restart() {
        let temp = TempDir::new("failed-quick-history");
        let manager = temp.manager();
        let io = SlotIo::new(manager.clone());
        manager.save("quick", &file_for("quick", 1, &[1])).unwrap();
        io.set_hooks(IoHooks { fail_before_rename: true, ..Default::default() });
        let failed = io.submit(SaveKind::Mandatory, encoded(&manager, "quick", 2, &[2])).unwrap();
        assert!(io.wait(failed).unwrap().error().is_some());
        for n in 1..=257 {
            let _ = io.delete_slot(&format!("other{n}"), Duration::from_secs(5));
            if n >= 255 {
                assert!(io.slot_revision("Quick").newest_failed());
                assert!(io.slot_revisions().len() <= MAX_TRACKED_SLOTS);
            }
        }
        assert_eq!(manager.load("quick").unwrap().metadata.tick, 1);
        drop(io);
        assert_eq!(SlotIo::new(manager).slot_revision("Quick").accepted, 0);
    }

    #[test]
    fn a_panicking_sink_is_caught_and_waiters_still_finish() {
        let temp = TempDir::new("sink-panic");
        let manager = temp.manager();
        let io = SlotIo::new(manager.clone());
        io.set_hooks(slow(10));
        let calls = Arc::new(Mutex::new(0usize));
        let sink_calls = Arc::clone(&calls);
        io.set_completion_sink(Some(Arc::new(move |_outcome: &JobOutcome| {
            // The guard is released before panicking so the test's own mutex
            // is not poisoned by the deliberate panic.
            let first_call = {
                let mut calls = sink_calls.lock().unwrap();
                *calls += 1;
                *calls == 1
            };
            if first_call {
                panic!("completion sink panic (test)");
            }
        })));
        let first = io
            .submit(SaveKind::Mandatory, encoded(&manager, "quick", 1, &[1u8; 32]))
            .unwrap();
        let second = io
            .submit(SaveKind::Mandatory, encoded(&manager, "quick", 2, &[2u8; 32]))
            .unwrap();
        assert!(io.wait(first).expect("first outcome").is_written());
        assert!(
            io.wait(second).expect("second outcome").is_written(),
            "the writer survived the panicking sink"
        );
        let stats = io.flush();
        assert_eq!(stats.sink_panics, 1);
        assert_eq!(stats.written, 2);
        assert_eq!(*calls.lock().unwrap(), 2, "the sink kept being called");
        assert_eq!(manager.load("quick").unwrap().metadata.tick, 2);
    }

    #[test]
    fn a_failed_slot_write_is_visible_to_a_reader_of_that_revision() {
        // F5 (revision 2) fails before the rename; the reader of revision 2
        // must see the failure, not the valid revision 1 on disk.
        let temp = TempDir::new("revision-fail");
        let manager = temp.manager();
        let io = SlotIo::new(manager.clone());
        let first = io
            .submit(SaveKind::Mandatory, encoded(&manager, "quick", 1, &[1u8; 32]))
            .unwrap();
        assert!(io.wait(first).unwrap().is_written());
        io.set_hooks(IoHooks {
            write_delay: Duration::from_millis(60),
            fail_before_rename: true,
        });
        let second = io
            .submit(SaveKind::Mandatory, encoded(&manager, "quick", 2, &[2u8; 32]))
            .unwrap();
        // The reader asks for the accepted revision (2) and waits for it.
        let target = io.slot_revision("quick");
        assert_eq!(target.accepted, 2);
        assert!(target.has_pending());
        let settled = io
            .wait_slot_revision("quick", target.accepted, Duration::from_secs(5))
            .expect("settle");
        assert_eq!(settled.kind, SlotOutcomeKind::Failed);
        assert!(settled.error.is_some(), "{settled:?}");
        // The previous revision's bytes are still on disk and still match the
        // recorded identity of revision 1.
        let bytes = manager.load_bytes("quick").unwrap();
        let id = io.slot_bytes_id("quick", 1).expect("revision 1 bytes id");
        assert_eq!(id.bytes, bytes.len() as u64);
        assert_eq!(id.digest, container_digest(&bytes));
        assert!(io.slot_bytes_id("quick", 2).is_none(), "revision 2 wrote nothing");
        assert!(io.wait(second).unwrap().error().is_some());
        io.flush();
    }

    #[test]
    fn per_slot_history_survives_other_slots_traffic() {
        // 64+ outcomes of other slots must not evict the per-slot revision a
        // reader is waiting for.
        let temp = TempDir::new("history");
        let manager = temp.manager();
        let io = SlotIo::new(manager.clone());
        let id = io
            .submit(SaveKind::Mandatory, encoded(&manager, "quick", 1, &[1u8; 16]))
            .unwrap();
        assert!(io.wait(id).unwrap().is_written());
        for n in 0..(MAX_RETAINED_OUTCOMES as u64 + 8) {
            let other = format!("other{n}");
            let id = io
                .submit(SaveKind::Mandatory, encoded(&manager, &other, n, &[1u8; 16]))
                .unwrap();
            assert!(io.wait(id).unwrap().is_written());
        }
        assert!(io.wait(id).is_none(), "the global outcome ring is bounded");
        let settled = io
            .wait_slot_revision("quick", 1, Duration::from_secs(1))
            .expect("per-slot history is independent of the outcome ring");
        assert_eq!(settled.kind, SlotOutcomeKind::Written);
        assert!(settled.bytes.is_some());
        let revision = io.slot_revision("quick");
        assert_eq!((revision.accepted, revision.committed), (1, 1));
        io.flush();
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
        // A slow write can finish before the second timeout starts under
        // load. Hold the worker until that attempt has its own time origin.
        let resume = hold_writer(&io);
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
        let release = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(50));
            resume.send(()).unwrap();
        });
        let late = io
            .submit_with_timeout(
                SaveKind::Mandatory,
                encoded(&manager, "d", 1, &[0u8; 8]),
                Duration::from_secs(5),
            )
            .expect("queue space freed in time");
        assert!(started.elapsed() >= Duration::from_millis(40), "did not wait");
        release.join().unwrap();
        for id in [queued, late] {
            assert!(io.wait(id).unwrap().is_written());
        }
        io.flush();
        assert_eq!(io.stats().written, 3);
        assert_eq!(io.stats().rejected_full, 1);
    }

    // ---- plan 94 S1: bounded shutdown, sink before waiters ----------------

    #[test]
    fn shutdown_joins_a_normal_writer_and_reports_it() {
        let temp = TempDir::new("shutdown-joined");
        let manager = temp.manager();
        let io = SlotIo::new(manager.clone());
        io.set_hooks(slow(30));
        let _id = io
            .submit(SaveKind::Mandatory, encoded(&manager, "quick", 1, &[1u8; 64]))
            .unwrap();
        assert_eq!(io.pending(), 1);
        let started = Instant::now();
        let outcome = io.shutdown();
        assert_eq!(outcome, ShutdownOutcome::Joined);
        assert!(started.elapsed() < Duration::from_secs(5));
        let loaded = manager
            .load("quick")
            .expect("the queued write finished before the writer stopped");
        assert_eq!(loaded.metadata.tick, 1);
    }

    #[test]
    fn a_hung_sink_does_not_block_shutdown_past_the_timeout() {
        let temp = TempDir::new("hung-sink");
        let manager = temp.manager();
        let mut io = SlotIo::new(manager.clone());
        io.set_shutdown_timeout(Duration::from_millis(120));
        let (entered_tx, entered_rx) = std::sync::mpsc::channel::<()>();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let release_rx = Arc::new(Mutex::new(release_rx));
        io.set_completion_sink(Some(Arc::new(move |_outcome: &JobOutcome| {
            let _ = entered_tx.send(());
            if let Ok(rx) = release_rx.lock() {
                let _ = rx.recv();
            }
        })));
        let _id = io
            .submit(SaveKind::Mandatory, encoded(&manager, "quick", 1, &[1u8; 32]))
            .unwrap();
        entered_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("the sink was entered");
        let _queued = io.try_submit(SaveKind::Mandatory,
            encoded(&manager, "other", 2, &[1])).unwrap();
        let started = Instant::now();
        let outcome = io.shutdown();
        let elapsed = started.elapsed();
        match outcome {
            ShutdownOutcome::Detached { failed_ops, .. } => {
                assert_eq!(failed_ops, 1, "only the queued job failed")
            }
            other => panic!("a hung sink must detach the worker: {other:?}"),
        }
        assert!(
            elapsed >= Duration::from_millis(100),
            "waited for the timeout: {elapsed:?}"
        );
        assert!(
            elapsed < Duration::from_secs(2),
            "bounded by the timeout: {elapsed:?}"
        );
        // The write itself finished before the sink was called.
        assert_eq!(manager.load("quick").expect("load").metadata.tick, 1);
        // Let the detached worker return from the sink so it exits cleanly.
        let _ = release_tx.send(());
        let _ = release_tx.send(());
        assert!(!manager.exists("other").unwrap());
    }

    #[test]
    fn a_stuck_writer_does_not_block_drop_and_fails_pending_operations() {
        let temp = TempDir::new("stuck-writer");
        let manager = temp.manager();
        let (send, receive) = std::sync::mpsc::channel();
        let started;
        {
            let mut io = SlotIo::new(manager.clone());
            io.set_shutdown_timeout(Duration::from_millis(100));
            // A "stuck disk": the write sleeps far longer than the timeout.
            io.set_hooks(slow(500));
            io.set_completion_sink(Some(Arc::new(move |outcome: &JobOutcome| {
                send.send(outcome.clone()).unwrap();
            })));
            let _a = io
                .submit(SaveKind::Mandatory, encoded(&manager, "a", 1, &[1u8; 32]))
                .unwrap();
            std::thread::sleep(Duration::from_millis(30));
            let _b = io
                .submit(SaveKind::Mandatory, encoded(&manager, "b", 1, &[1u8; 32]))
                .unwrap();
            started = Instant::now();
            // Drop must return after the timeout instead of joining forever.
        }
        let elapsed = started.elapsed();
        assert!(
            elapsed >= Duration::from_millis(80),
            "waited for the timeout: {elapsed:?}"
        );
        assert!(
            elapsed < Duration::from_secs(2),
            "bounded by the timeout: {elapsed:?}"
        );
        for _ in 0..2 {
            let outcome = receive.recv_timeout(Duration::from_secs(2)).expect("abort notification");
            let error = outcome.error().expect("an aborted op reports an error");
            assert!(
                error.to_string().contains("shutdown timeout"),
                "the error names the abort reason: {error}"
            );
        }
        // Let the detached worker wake up and exit cleanly.
        std::thread::sleep(Duration::from_millis(600));
        assert!(receive.try_recv().is_err(), "no duplicate after waking up");
        assert!(!manager.exists("a").unwrap(), "detached writer must not publish");
    }

    #[test]
    fn the_completion_sink_is_delivered_before_a_blocked_waiter_is_woken() {
        let temp = TempDir::new("sink-before-wake");
        let manager = temp.manager();
        let io = Arc::new(SlotIo::new(manager.clone()));
        io.set_hooks(slow(80));
        let delivered = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let sink_delivered = Arc::clone(&delivered);
        io.set_completion_sink(Some(Arc::new(move |_outcome: &JobOutcome| {
            // Slow sink: a waiter woken early would observe `delivered == false`.
            std::thread::sleep(Duration::from_millis(30));
            sink_delivered.store(true, std::sync::atomic::Ordering::SeqCst);
        })));
        let id = io
            .submit(SaveKind::Mandatory, encoded(&manager, "quick", 1, &[1u8; 32]))
            .unwrap();
        let waiter_io = Arc::clone(&io);
        let waiter_delivered = Arc::clone(&delivered);
        let waiter = std::thread::spawn(move || {
            let outcome = waiter_io.wait(id).expect("outcome");
            let seen = waiter_delivered.load(std::sync::atomic::Ordering::SeqCst);
            (outcome.is_written(), seen)
        });
        // The waiter blocks on the 80 ms write while the sink is still ahead.
        std::thread::sleep(Duration::from_millis(20));
        let (written, seen_after_wake) = waiter.join().unwrap();
        assert!(written);
        assert!(
            seen_after_wake,
            "a waiter woken for the finished job must already see the delivered sink result"
        );
    }

    // ---- plan 94 S2: byte cap, delete deadline, coalesce receipts, abort ---

    #[test]
    fn an_oversized_job_is_capped_by_max_job_bytes() {
        let temp = TempDir::new("job-cap");
        let manager = temp.manager();
        let budget = 4096u64;
        let mut io = SlotIo::with_limits(manager.clone(), 4, budget);
        io.set_hooks(slow(100));
        assert_eq!(io.max_job_bytes(), DEFAULT_MAX_JOB_BYTES);
        let enc_a = encoded(&manager, "a", 1, &[1u8; 8192]);
        let bytes_a = enc_a.bytes.len() as u64;
        assert!(
            bytes_a > budget,
            "the job must exceed the byte budget: {bytes_a}"
        );
        // Alone it is accepted: one job may exceed the budget up to the cap.
        let a = io
            .try_submit(SaveKind::Mandatory, enc_a.clone())
            .expect("accepted alone");
        std::thread::sleep(Duration::from_millis(30));
        assert_eq!(io.pending_for_slot("a"), 1, "the oversized job is running");
        // Next to any other work it is refused: the budget is not bypassed.
        assert_eq!(
            io.try_submit(SaveKind::Mandatory, encoded(&manager, "b", 1, &[2u8; 8])),
            Err(SubmitError::QueueFull)
        );
        assert_eq!(
            io.try_submit(SaveKind::Autosave, encoded(&manager, "c", 1, &[2u8; 8])),
            Err(SubmitError::QueueFull)
        );
        assert!(io.wait(a).unwrap().is_written());
        io.flush();
        // The absolute per-job cap is enforced even when the writer is idle.
        assert_eq!(io.set_max_job_bytes(bytes_a - 1), DEFAULT_MAX_JOB_BYTES);
        assert_eq!(io.max_job_bytes(), bytes_a - 1);
        assert_eq!(
            io.try_submit(SaveKind::Mandatory, enc_a.clone()),
            Err(SubmitError::QueueFull),
            "a job above the absolute cap is refused even alone"
        );
        assert_eq!(io.stats().pending, 0);
        assert_eq!(io.stats().rejected_full, 3);
        io.set_max_job_bytes(bytes_a);
        let accepted = io
            .try_submit(SaveKind::Mandatory, enc_a)
            .expect("accepted at the cap");
        assert!(io.wait(accepted).unwrap().is_written());
        io.flush();
        assert_eq!(io.stats().written, 2);
        assert_eq!(manager.load("a").unwrap().metadata.tick, 1);
    }

    #[test]
    fn an_expired_delete_is_refused_before_queueing_and_never_applies() {
        let temp = TempDir::new("delete-deadline");
        let manager = temp.manager();
        let io = SlotIo::new(manager.clone());
        let keep = io
            .submit(SaveKind::Mandatory, encoded(&manager, "keep", 1, &[1u8; 32]))
            .unwrap();
        assert!(io.wait(keep).unwrap().is_written());
        // Zero timeout: the deadline has passed before the delete is queued.
        let started = Instant::now();
        let err = io.delete_slot("keep", Duration::ZERO).unwrap_err();
        assert!(matches!(err, DeleteSlotError::Timeout { .. }), "{err:?}");
        assert!(
            started.elapsed() < Duration::from_millis(50),
            "an expired delete is rejected without waiting"
        );
        let stats = io.stats();
        assert_eq!(stats.delete_submitted, 0, "an expired delete never enters the queue");
        assert_eq!(stats.pending, 0);
        assert!(manager.exists("keep").unwrap());
        assert_eq!(
            io.slot_revision("keep").accepted,
            1,
            "no revision was accepted for the refused delete"
        );
        // A delete queued behind a slow write expires before the worker runs it.
        io.set_hooks(slow(400));
        let other = io
            .submit(SaveKind::Mandatory, encoded(&manager, "other", 1, &[2u8; 16]))
            .unwrap();
        std::thread::sleep(Duration::from_millis(30));
        let started = Instant::now();
        let err = io.delete_slot("keep", Duration::from_millis(60)).unwrap_err();
        let waited = started.elapsed();
        let DeleteSlotError::Pending(receipt) = err else { panic!("{err:?}") };
        assert_eq!(receipt.rev, 2);
        assert!(
            waited >= Duration::from_millis(50),
            "waited for its deadline: {waited:?}"
        );
        assert!(
            waited < Duration::from_millis(250),
            "bounded by its deadline: {waited:?}"
        );
        assert_eq!(io.stats().delete_submitted, 1, "the queued delete was accepted");
        assert!(io.wait(other).unwrap().is_written());
        io.flush();
        // The queued delete was reached after its deadline: it must not apply.
        assert!(
            manager.exists("keep").unwrap(),
            "an expired delete must never remove the slot file"
        );
        let stats = io.stats();
        assert_eq!(stats.deleted, 0);
        assert_eq!(
            stats.delete_failed, 1,
            "the expired delete failed instead of deleting"
        );
        let settled = io
            .wait_slot_revision("keep", 2, Duration::from_secs(1))
            .expect("settle rev 2");
        assert_eq!(settled.kind, SlotOutcomeKind::DeleteFailed);
        assert_eq!(receipt.result().unwrap().unwrap_err(), settled.error.clone().unwrap());
        let message = settled.error.expect("error").to_string();
        assert!(message.contains("expired"), "{message}");
    }

    #[test]
    fn coalesced_autosaves_keep_separate_receipts_for_each_caller() {
        let temp = TempDir::new("coalesce-receipts");
        let manager = temp.manager();
        let io = Arc::new(SlotIo::new(manager.clone()));
        io.set_hooks(slow(150));
        let busy = io
            .submit(SaveKind::Mandatory, encoded(&manager, "other", 1, &[0u8; 16]))
            .unwrap();
        std::thread::sleep(Duration::from_millis(30));
        let enc_a = encoded(&manager, "auto", 10, &[1u8; 32]);
        let bytes_a = enc_a.bytes.len() as u64;
        let a = io.try_submit(SaveKind::Autosave, enc_a).expect("autosave A");
        let enc_b = encoded(&manager, "auto", 11, &[2u8; 128]);
        let bytes_b = enc_b.bytes.len() as u64;
        let b = io.try_submit(SaveKind::Autosave, enc_b).expect("autosave B");
        assert_ne!(a, b, "the coalescing autosave gets its own job id");
        assert_ne!(bytes_a, bytes_b);
        // Two callers wait for their own jobs: A gets `Superseded` with its own
        // revision and size, B the actual write of the newer snapshot.
        let waiter_a = {
            let io = Arc::clone(&io);
            std::thread::spawn(move || io.wait(a))
        };
        let waiter_b = {
            let io = Arc::clone(&io);
            std::thread::spawn(move || io.wait(b))
        };
        let oa = waiter_a.join().unwrap().expect("A outcome");
        let ob = waiter_b.join().unwrap().expect("B outcome");
        assert_eq!(oa.id, a);
        assert_eq!(oa.status, JobStatus::Superseded, "{oa:?}");
        assert_eq!(oa.rev, 1, "A keeps its own revision");
        assert_eq!(oa.bytes, bytes_a, "A keeps its own size");
        assert_eq!(oa.kind, SaveKind::Autosave);
        assert_eq!(ob.id, b);
        assert!(ob.is_written(), "{ob:?}");
        assert_eq!(ob.rev, 2, "B is the accepted revision");
        assert_eq!(ob.bytes, bytes_b, "B reports its own bytes");
        assert_eq!(
            ob.slot_info().unwrap().metadata.as_ref().unwrap().tick,
            11
        );
        assert!(io.wait(busy).unwrap().is_written());
        io.flush();
        let stats = io.stats();
        assert_eq!(stats.coalesced, 1);
        assert_eq!(stats.written, 2, "busy + one autosave (A was never written)");
        let loaded = manager.load("auto").expect("auto");
        assert_eq!(loaded.metadata.tick, 11);
        assert_eq!(loaded.section_bytes("World/Sim"), Some(&[2u8; 128][..]));
        let s1 = io
            .wait_slot_revision("auto", 1, Duration::from_secs(1))
            .unwrap();
        assert_eq!(s1.kind, SlotOutcomeKind::Superseded);
        let s2 = io
            .wait_slot_revision("auto", 2, Duration::from_secs(1))
            .unwrap();
        assert_eq!(s2.kind, SlotOutcomeKind::Written);
    }

    #[test]
    fn abort_pending_delivers_every_outcome_to_the_sink_before_waking_waiters() {
        let temp = TempDir::new("abort-sink");
        let manager = temp.manager();
        let io = Arc::new(SlotIo::new(manager.clone()));
        io.set_hooks(slow(200));
        let delivered: Arc<Mutex<Vec<JobOutcome>>> = Arc::new(Mutex::new(Vec::new()));
        let sink_delivered = Arc::clone(&delivered);
        io.set_completion_sink(Some(Arc::new(move |outcome: &JobOutcome| {
            std::thread::sleep(Duration::from_millis(20));
            sink_delivered.lock().unwrap().push(outcome.clone());
        })));
        let a = io
            .submit(SaveKind::Mandatory, encoded(&manager, "a", 1, &[1u8; 32]))
            .unwrap();
        std::thread::sleep(Duration::from_millis(30));
        let b = io
            .submit(SaveKind::Mandatory, encoded(&manager, "b", 1, &[1u8; 32]))
            .unwrap();
        // A waiter blocks on the queued job B.
        let waiter_io = Arc::clone(&io);
        let waiter_delivered = Arc::clone(&delivered);
        let waiter = std::thread::spawn(move || {
            let outcome = waiter_io.wait(b).expect("aborted outcome");
            let seen = waiter_delivered.lock().unwrap().len();
            (outcome, seen)
        });
        std::thread::sleep(Duration::from_millis(20));
        // The worker is aborted the way a panicking worker aborts it.
        let started = Instant::now();
        let failed = abort_pending(&io.inner, "the save IO worker panicked");
        assert_eq!(failed, 2, "the running and the queued job are failed");
        assert!(started.elapsed() < Duration::from_secs(2));
        let (outcome_b, seen_after_wake) = waiter.join().unwrap();
        assert_eq!(outcome_b.id, b);
        let error_b = outcome_b.error().expect("queued job aborted with an error");
        assert!(error_b.to_string().contains("panicked"), "{error_b}");
        assert_eq!(
            seen_after_wake, 2,
            "both outcomes were delivered to the sink before the wake"
        );
        let outcome_a = io.wait(a).expect("running job outcome");
        assert_eq!(outcome_a.id, a);
        assert!(outcome_a.error().is_some(), "{outcome_a:?}");
        assert_eq!(delivered.lock().unwrap().len(), 2);
        assert!(!manager.exists("a").unwrap());
        assert!(!manager.exists("b").unwrap());
        // The writer refuses new work after the abort.
        assert_eq!(
            io.try_submit(SaveKind::Mandatory, encoded(&manager, "c", 1, &[1u8; 8])),
            Err(SubmitError::Closed)
        );
        // Let the detached worker return from its stuck write and exit cleanly.
        std::thread::sleep(Duration::from_millis(250));
    }
}
