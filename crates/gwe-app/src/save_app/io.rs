//! Background save writing for the app pipeline (plan 53 S1).
//!
//! A save is prepared in two steps that stay on the caller (the frame):
//! capture (`build_save_file`, which runs the Lua `on_save` hooks and reads
//! the live state) and one container encode (`SlotManager::encode_for_slot`).
//! The immutable encoded bytes are then handed to the [`gwe_save::SlotIo`]
//! worker of the [`SaveStore`], which writes the temporary `.part` file,
//! `fsync`s it and renames it over the slot outside the frame.
//!
//! * [`submit_save`] returns a [`SaveJob`] immediately (no disk wait):
//!   `SaveKind::Autosave` never blocks (a queued unstarted autosave of the
//!   same slot is replaced in place, a full queue returns
//!   [`SubmitSaveError::QueueFull`]); `SaveKind::Mandatory` (F5 / save menu)
//!   waits at most [`MANDATORY_QUEUE_WAIT_MS`] for queue space and then fails
//!   with [`SubmitSaveError::QueueFull`] instead of stalling the frame.
//! * [`SaveJob::wait`] blocks until the worker finished and turns the outcome
//!   into a [`SaveReport`] (or a readable error; the previous slot file stays
//!   intact on a failed write). Used at exit / on the CLI
//!   ([`save_mandatory_and_wait`]).
//! * Every finished background write is logged and pushed into the store's
//!   event mailbox ([`SaveEvent`], drained with `SaveStore::take_save_events`)
//!   so the UI can show "saving..." → "saved" / error without blocking.
//! * [`super::save_to_slot`] keeps the synchronous path (console `save`,
//!   tests): same single encode and atomic write, waits for a pending
//!   background write of the same slot first.
//! * [`super::load_slot`] waits for a pending write of the slot it reads
//!   (bounded by [`LOAD_WAIT_PENDING_MS`]) so it never reads a stale file.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use gwe_save::{
    EncodedSlot, IoStats, JobId, JobOutcome, JobStatus, SaveKind, SaveMetadata, SubmitError,
};

use super::{build_save_file, SaveInputs, SaveReport, SaveStore};

/// Default maximum number of pending background saves (bounded queue).
pub const DEFAULT_MAX_PENDING_SAVES: usize = gwe_save::DEFAULT_MAX_PENDING;
/// Default maximum pending bytes of the background save queue.
#[allow(dead_code)]
pub const DEFAULT_MAX_PENDING_SAVE_BYTES: u64 = gwe_save::DEFAULT_MAX_PENDING_BYTES;
/// How long a slot load / synchronous save waits for a pending background
/// write of the same slot before reporting an error (ms).
pub const LOAD_WAIT_PENDING_MS: u64 = 5_000;
/// Bounded wait of a frame-side mandatory save (F5 / save menu) for a free
/// queue slot (ms). The queue is practically never full (autosaves coalesce
/// into one queued job), so the normal wait is zero; the bound keeps a stuck
/// disk from freezing the frame forever — after it the save fails with a
/// clear "save write queue is full" error and the user can retry.
pub const MANDATORY_QUEUE_WAIT_MS: u64 = 250;
/// Maximum number of unread [`SaveEvent`]s kept in the store mailbox (the
/// oldest are dropped when a host never drains them).
pub const MAX_SAVE_EVENTS: usize = 64;

/// Capture + encode result of one save (everything the disk write needs).
pub(super) struct PreparedSave {
    pub(super) encoded: EncodedSlot,
    pub(super) build_ms: f64,
    pub(super) encode_ms: f64,
    pub(super) sections: Vec<String>,
    pub(super) lua_failures: usize,
}

/// Refuses a save whose slot name differs only in letter case from another
/// existing slot file or from another pending write (plan 75 M2).
///
/// Windows file names ignore case, so `save1.gwesave` and `SAVE1.gwesave` are
/// the same file: a save under the other spelling could overwrite or shadow
/// an existing slot (or a write that was accepted a moment ago) and on a
/// case-sensitive file system would create a second file for the same slot.
/// The exact spelling of the slot itself is allowed (an explicit re-save).
fn refuse_case_colliding_slot_name(store: &SaveStore, slot: &str) -> Result<(), String> {
    if let Ok(files) = store.slot_manager().slot_files() {
        if let Some((existing, _)) = files
            .iter()
            .find(|(name, _)| name != slot && name.eq_ignore_ascii_case(slot))
        {
            return Err(format!(
                "slot '{slot}' collides with existing slot '{existing}': the names differ only in letter case and are the same file on Windows; use the existing spelling or another slot name"
            ));
        }
    }
    if let Some(io) = store.slot_io_opt() {
        if let Some(pending) = io
            .pending_slots()
            .into_iter()
            .find(|name| name != slot && name.eq_ignore_ascii_case(slot))
        {
            return Err(format!(
                "slot '{slot}' collides with the pending write of slot '{pending}': the names differ only in letter case and are the same file on Windows; wait for that write or use its spelling"
            ));
        }
    }
    Ok(())
}

/// Captures the live state and encodes the container exactly once.
pub(super) fn prepare_save(
    store: &mut SaveStore,
    slot: &str,
    inputs: &SaveInputs<'_>,
) -> Result<PreparedSave, String> {
    // Plan 75 M2: a name that differs only in letter case from an existing
    // slot file or from a pending write of another spelling is refused
    // BEFORE any snapshot work or queue submission.
    refuse_case_colliding_slot_name(store, slot)?;
    let t_build = Instant::now();
    let (file, lua_failures) = build_save_file(store, slot, inputs)?;
    let build_ms = t_build.elapsed().as_secs_f64() * 1000.0;
    let sections: Vec<String> = file.sections().iter().map(|s| s.name.clone()).collect();
    let manager = store.slot_manager();
    let t_encode = Instant::now();
    let _z = gwe_profiler::zone!("save/encode");
    let encoded = manager
        .encode_for_slot(slot, &file)
        .map_err(|e| format!("encode save: {e}"))?;
    let encode_ms = t_encode.elapsed().as_secs_f64() * 1000.0;
    Ok(PreparedSave {
        encoded,
        build_ms,
        encode_ms,
        sections,
        lua_failures,
    })
}

/// Why a save could not be queued for the background writer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SubmitSaveError {
    /// Capture or encode failed before the queue (see the message).
    Build(String),
    /// The bounded write queue stayed full (autosaves: immediately; mandatory
    /// saves: after [`MANDATORY_QUEUE_WAIT_MS`]).
    QueueFull,
    /// The background writer is shut down.
    Closed,
}

impl std::fmt::Display for SubmitSaveError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SubmitSaveError::Build(message) => write!(f, "{message}"),
            SubmitSaveError::QueueFull => write!(f, "save write queue is full"),
            SubmitSaveError::Closed => write!(f, "save writer is shut down"),
        }
    }
}

impl std::error::Error for SubmitSaveError {}

/// A save handed to the background IO worker: bytes, sizes and timings of the
/// frame-side part (capture, encode, submit) are already known; the disk write
/// is still pending.
#[derive(Clone, Debug)]
pub struct SaveJob {
    /// Job identifier inside the [`gwe_save::SlotIo`] worker.
    pub id: JobId,
    /// Slot name.
    pub slot: String,
    /// Target slot file path.
    #[allow(dead_code)]
    pub path: PathBuf,
    /// Encoded size in bytes.
    pub bytes: u64,
    /// Priority class the job was submitted with.
    #[allow(dead_code)]
    pub kind: SaveKind,
    /// Capture time (`build_save_file`: sections + Lua `on_save` hooks, ms).
    pub build_ms: f64,
    /// Container encode time (one encode, ms).
    pub encode_ms: f64,
    /// Time of the queue submit call (ms).
    pub submit_ms: f64,
    /// Metadata written into the container.
    pub metadata: SaveMetadata,
    /// Section names written (sorted).
    pub sections: Vec<String>,
    /// Lua `on_save` hook failures (logged as WARN, save continued).
    pub lua_failures: usize,
}

impl SaveJob {
    /// Waits until the IO worker finished this job and reports the result.
    ///
    /// `Ok` is only returned after the temporary file was synced and renamed
    /// over the slot; a failed write returns the error and leaves the previous
    /// slot file intact.
    pub fn wait(&self, store: &SaveStore) -> Result<SaveReport, String> {
        self.wait_for(store, Duration::from_millis(LOAD_WAIT_PENDING_MS))
    }

    fn wait_for(&self, store: &SaveStore, timeout: Duration) -> Result<SaveReport, String> {
        let Some(io) = store.slot_io_opt() else {
            return Err(format!(
                "save slot '{}': no background writer (the save was never submitted)",
                self.slot
            ));
        };
        let outcome = io
            .wait_timeout(self.id, timeout)
            .map_err(|e| format!("save slot '{}': job {} is still pending ({e})", self.slot, self.id))?
            .ok_or_else(|| format!("save slot '{}': write job {} was lost", self.slot, self.id))?;
        report_from_outcome(self, &outcome)
    }
}

fn report_from_outcome(job: &SaveJob, outcome: &JobOutcome) -> Result<SaveReport, String> {
    match &outcome.status {
        JobStatus::Written(info) => Ok(SaveReport {
            slot: job.slot.clone(),
            path: info.path.clone(),
            bytes: info.size,
            build_ms: job.build_ms,
            encode_ms: job.encode_ms,
            queue_wait_ms: outcome.queue_wait_ms,
            save_ms: outcome.write_ms,
            metadata: job.metadata.clone(),
            sections: job.sections.clone(),
            lua_failures: job.lua_failures,
        }),
        JobStatus::Failed(error) => Err(format!("write slot '{}': {error}", job.slot)),
        JobStatus::Superseded => Err(format!(
            "write slot '{}': the queued autosave was superseded by a newer one before it was written",
            job.slot
        )),
    }
}

/// Builds and encodes `slot` on the caller and hands the bytes to the
/// background IO worker; returns as soon as the job is queued (no disk wait).
///
/// `SaveKind::Autosave` never blocks: a queued unstarted autosave of the same
/// slot is replaced in place and a full queue returns
/// [`SubmitSaveError::QueueFull`]. `SaveKind::Mandatory` is never coalesced
/// and waits at most [`MANDATORY_QUEUE_WAIT_MS`] for queue space.
pub fn submit_save(
    store: &mut SaveStore,
    slot: &str,
    inputs: &SaveInputs<'_>,
    kind: SaveKind,
) -> Result<SaveJob, SubmitSaveError> {
    submit_with_policy(store, slot, inputs, kind, false, Duration::from_millis(MANDATORY_QUEUE_WAIT_MS))
}

/// A menu or F5 press must neither wait for queue space nor downgrade a
/// failed create to an overwrite.
pub fn submit_interactive_save(
    store: &mut SaveStore,
    slot: &str,
    inputs: &SaveInputs<'_>,
    create_only: bool,
) -> Result<SaveJob, SubmitSaveError> {
    if create_only && store.slot_manager().occupied_names()
        .map_err(|e| SubmitSaveError::Build(e.to_string()))?
        .iter().any(|name| name.eq_ignore_ascii_case(slot)) {
        return Err(SubmitSaveError::Build(format!("slot '{slot}' already exists")));
    }
    submit_with_policy(store, slot, inputs, SaveKind::Mandatory, create_only, Duration::ZERO)
}

fn submit_with_policy(
    store: &mut SaveStore,
    slot: &str,
    inputs: &SaveInputs<'_>,
    kind: SaveKind,
    create_only: bool,
    queue_wait: Duration,
) -> Result<SaveJob, SubmitSaveError> {
    let _z = gwe_profiler::zone!("save/submit");
    // Plan 62 Q2: an autosave never waits for queue space, so when the writer
    // is already out of byte budget there is no point in building (and
    // holding) a full snapshot only to reject it.
    if matches!(kind, SaveKind::Autosave)
        && store.slot_io_opt().is_some_and(|io| io.is_saturated())
    {
        return Err(SubmitSaveError::QueueFull);
    }
    let prepared = prepare_save(store, slot, inputs).map_err(SubmitSaveError::Build)?;
    let bytes = prepared.encoded.bytes.len() as u64;
    let path = prepared.encoded.path.clone();
    let metadata = prepared.encoded.metadata.clone();
    let t_submit = Instant::now();
    let submitted = {
        let io = store.slot_io();
        // The prepared snapshot counts in the byte budget of the writer while
        // the job waits for queue space (its own staged bytes are not counted
        // twice by the submit).
        let _staged = io.stage_snapshot(bytes);
        match kind {
            SaveKind::Mandatory if create_only => io.try_create(prepared.encoded),
            SaveKind::Mandatory => io.submit_with_timeout(kind, prepared.encoded, queue_wait),
            SaveKind::Autosave => io.try_submit(kind, prepared.encoded),
        }
    };
    let submit_ms = t_submit.elapsed().as_secs_f64() * 1000.0;
    let id = submitted.map_err(|error| match error {
        SubmitError::Occupied => SubmitSaveError::Build(format!("slot '{slot}' already reserved")),
        SubmitError::QueueFull => SubmitSaveError::QueueFull,
        SubmitError::Closed => SubmitSaveError::Closed,
    })?;
    // A newer save was accepted: the "load the last successful version" offer
    // of a previous failure no longer applies.
    store.clear_previous_version_offer(slot);
    Ok(SaveJob {
        id,
        slot: slot.to_owned(),
        path,
        bytes,
        kind,
        build_ms: prepared.build_ms,
        encode_ms: prepared.encode_ms,
        submit_ms,
        metadata,
        sections: prepared.sections,
        lua_failures: prepared.lua_failures,
    })
}

/// Submits a mandatory save, waits for its write to finish and then flushes
/// every other pending background write.
///
/// This is the exit / CLI path (`--save <slot>`, `--exec ... quit`): when it
/// returns `Ok`, the slot file is complete on disk (renamed) and no queued
/// background write is left; `Err` carries the readable write error and the
/// previous slot file is intact. Blocking here is intended — the process is
/// about to exit.
pub fn save_mandatory_and_wait(
    store: &mut SaveStore,
    slot: &str,
    inputs: &SaveInputs<'_>,
) -> Result<SaveReport, String> {
    let deadline = Instant::now() + Duration::from_millis(super::EXIT_FLUSH_TIMEOUT_MS);
    let remaining = || deadline.saturating_duration_since(Instant::now());
    let job = submit_with_policy(store, slot, inputs, SaveKind::Mandatory, false, remaining())
        .map_err(|e| format!("write slot '{slot}': {e}"))?;
    let report = job.wait_for(store, remaining())?;
    // The report carries this job's result; drop its mailbox event so the
    // host does not print it twice (other events stay queued for the host).
    let _ = store.take_save_event(job.id);
    // Finish anything else that was queued (e.g. a pending autosave) with a
    // bounded wait so the process exits complete but never hangs on a stuck
    // disk (plan 90 L1).
    let (_, pending) = store
        .flush_saves_bounded(remaining());
    if !pending.is_empty() {
        log::warn!(
            "exit save: pending background write(s) still open after the bounded wait: {}",
            pending.join(", ")
        );
    }
    Ok(report)
}

/// Outcome of one finished background write, reported back to the host.
///
/// The IO thread logs every outcome and pushes it into the mailbox of the
/// [`SaveStore`]; the frame loop drains it (`SaveStore::take_save_events`) to
/// print the line and to update the save-menu status ("Saving..." → "Saved" /
/// "Save failed: ...").
#[derive(Clone, Debug, PartialEq)]
pub struct SaveEvent {
    /// Job identifier (matches [`SaveJob::id`]).
    pub id: JobId,
    /// Slot name.
    pub slot: String,
    /// Priority class of the job.
    pub kind: SaveKind,
    /// Encoded size in bytes.
    pub bytes: u64,
    /// Time spent waiting in the queue (ms).
    pub queue_wait_ms: f64,
    /// Disk write time (ms: temp file + fsync + rename).
    pub write_ms: f64,
    /// Slot file path (present on success).
    pub path: Option<PathBuf>,
    /// Write error (present on failure; the previous slot file is intact).
    pub error: Option<String>,
}

impl SaveEvent {
    /// Builds the event of a finished job.
    pub fn from_outcome(outcome: &JobOutcome) -> Self {
        match &outcome.status {
            JobStatus::Written(info) => Self {
                id: outcome.id,
                slot: outcome.slot.clone(),
                kind: outcome.kind,
                bytes: outcome.bytes,
                queue_wait_ms: outcome.queue_wait_ms,
                write_ms: outcome.write_ms,
                path: Some(info.path.clone()),
                error: None,
            },
            JobStatus::Failed(error) => Self {
                id: outcome.id,
                slot: outcome.slot.clone(),
                kind: outcome.kind,
                bytes: outcome.bytes,
                queue_wait_ms: outcome.queue_wait_ms,
                write_ms: outcome.write_ms,
                path: None,
                error: Some(error.to_string()),
            },
            JobStatus::Superseded => Self {
                id: outcome.id,
                slot: outcome.slot.clone(),
                kind: outcome.kind,
                bytes: outcome.bytes,
                queue_wait_ms: outcome.queue_wait_ms,
                write_ms: outcome.write_ms,
                path: None,
                error: Some("superseded by a newer autosave before it was written".to_owned()),
            },
        }
    }

    /// `true` when the slot file was written.
    pub fn is_written(&self) -> bool {
        self.error.is_none()
    }

    /// One-line host message: `save: slot 'quick' written in background (...)`
    /// or `save: slot 'quick' failed: <error>`.
    pub fn line(&self) -> String {
        match &self.error {
            None => format!(
                "save: slot '{}' written in background ({} bytes, {:.2} ms write, {:.2} ms queue wait) -> {}",
                self.slot,
                self.bytes,
                self.write_ms,
                self.queue_wait_ms,
                self.path
                    .as_ref()
                    .map(|p| p.display().to_string())
                    .unwrap_or_default()
            ),
            Some(error) => format!(
                "save: slot '{}' failed: {error} (the previous slot file is unchanged)",
                self.slot
            ),
        }
    }

    /// Short save-menu status line (`Saved slot 'quick' (1234 B)` /
    /// `Save failed: <error>`).
    pub fn menu_status(&self) -> String {
        match &self.error {
            None => format!("Saved slot '{}' ({} B)", self.slot, self.bytes),
            Some(error) => format!("Save failed: {error}"),
        }
    }
}

/// Completion sink of the IO thread: logs every finished background write and
/// pushes a [`SaveEvent`] into `events` (the mailbox of the [`SaveStore`]).
pub(super) fn completion_sink(events: Arc<Mutex<Vec<SaveEvent>>>) -> gwe_save::CompletionSink {
    Arc::new(move |outcome: &JobOutcome| {
        let event = SaveEvent::from_outcome(outcome);
        if event.is_written() {
            log::info!(target: "gwe_save", "{}", event.line());
        } else {
            log::warn!(target: "gwe_save", "{}", event.line());
        }
        if let Ok(mut mailbox) = events.lock() {
            while mailbox.len() >= MAX_SAVE_EVENTS {
                mailbox.remove(0);
            }
            mailbox.push(event);
        }
    })
}

/// Snapshot of the background writer counters (`None` before the first
/// background save).
#[allow(dead_code)]
pub fn save_io_stats(store: &SaveStore) -> Option<IoStats> {
    store.slot_io_opt().map(|io| io.stats())
}
