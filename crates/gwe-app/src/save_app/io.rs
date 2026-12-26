//! Background save writing for the app pipeline (plan 53 S1).
//!
//! A save is prepared in two steps that stay on the caller (the frame):
//! capture (`build_save_file`, which runs the Lua `on_save` hooks and reads
//! the live state) and one container encode (`SlotManager::encode_for_slot`).
//! The immutable encoded bytes are then handed to the [`gwe_save::SlotIo`]
//! worker of the [`SaveStore`], which writes the temporary `.part` file,
//! `fsync`s it and renames it over the slot outside the frame.
//!
//! * [`submit_save`] returns a [`SaveJob`] immediately (no disk wait) for
//!   autosaves; mandatory saves (`SaveKind::Mandatory`) wait for queue space
//!   when the bounded queue is full.
//! * [`SaveJob::wait`] blocks until the worker finished and turns the outcome
//!   into a [`SaveReport`] (or a readable error; the previous slot file stays
//!   intact on a failed write).
//! * [`super::save_to_slot`] keeps the synchronous path for manual / quick /
//!   exit saves: it uses the same single encode and atomic write, and waits
//!   for a pending background write of the same slot first.
//! * [`super::load_slot`] waits for a pending write of the slot it reads
//!   (bounded by [`LOAD_WAIT_PENDING_MS`]) so it never reads a stale file.

// The host wiring of the background save path (F5 / exit / frame loop in
// main.rs and save_ui.rs) is the next integration step of plan 53 S1; until
// then some of the additive API below is only exercised by tests.
#![allow(dead_code)]

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use gwe_save::{
    EncodedSlot, IoStats, JobId, JobOutcome, JobStatus, SaveKind, SaveMetadata, SubmitError,
};

use super::{build_save_file, SaveInputs, SaveReport, SaveStore};

/// Default maximum number of pending background saves (bounded queue).
pub const DEFAULT_MAX_PENDING_SAVES: usize = gwe_save::DEFAULT_MAX_PENDING;
/// Default maximum pending bytes of the background save queue.
pub const DEFAULT_MAX_PENDING_SAVE_BYTES: u64 = gwe_save::DEFAULT_MAX_PENDING_BYTES;
/// How long a slot load / synchronous save waits for a pending background
/// write of the same slot before reporting an error (ms).
pub const LOAD_WAIT_PENDING_MS: u64 = 5_000;

/// Capture + encode result of one save (everything the disk write needs).
pub(super) struct PreparedSave {
    pub(super) encoded: EncodedSlot,
    pub(super) build_ms: f64,
    pub(super) encode_ms: f64,
    pub(super) sections: Vec<String>,
    pub(super) lua_failures: usize,
}

/// Captures the live state and encodes the container exactly once.
pub(super) fn prepare_save(
    store: &mut SaveStore,
    slot: &str,
    inputs: &SaveInputs<'_>,
) -> Result<PreparedSave, String> {
    let t_build = Instant::now();
    let (file, lua_failures) = build_save_file(store, slot, inputs)?;
    let build_ms = t_build.elapsed().as_secs_f64() * 1000.0;
    let sections: Vec<String> = file.sections().iter().map(|s| s.name.clone()).collect();
    let manager = store.slot_manager();
    let t_encode = Instant::now();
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
    /// The bounded write queue was full (only autosaves; mandatory saves wait).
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
    pub path: PathBuf,
    /// Encoded size in bytes.
    pub bytes: u64,
    /// Priority class the job was submitted with.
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
        let Some(io) = store.slot_io_opt() else {
            return Err(format!(
                "save slot '{}': no background writer (the save was never submitted)",
                self.slot
            ));
        };
        let outcome = io
            .wait(self.id)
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
    }
}

/// Builds and encodes `slot` on the caller and hands the bytes to the
/// background IO worker; returns as soon as the job is queued (no disk wait).
///
/// `SaveKind::Autosave` never blocks: a queued unstarted autosave of the same
/// slot is replaced in place and a full queue returns
/// [`SubmitSaveError::QueueFull`]. `SaveKind::Mandatory` waits for queue space
/// and is never coalesced.
pub fn submit_save(
    store: &mut SaveStore,
    slot: &str,
    inputs: &SaveInputs<'_>,
    kind: SaveKind,
) -> Result<SaveJob, SubmitSaveError> {
    let prepared = prepare_save(store, slot, inputs).map_err(SubmitSaveError::Build)?;
    let bytes = prepared.encoded.bytes.len() as u64;
    let path = prepared.encoded.path.clone();
    let metadata = prepared.encoded.metadata.clone();
    let t_submit = Instant::now();
    let submitted = {
        let io = store.slot_io();
        match kind {
            SaveKind::Mandatory => io.submit(kind, prepared.encoded),
            SaveKind::Autosave => io.try_submit(kind, prepared.encoded),
        }
    };
    let submit_ms = t_submit.elapsed().as_secs_f64() * 1000.0;
    let id = submitted.map_err(|error| match error {
        SubmitError::QueueFull => SubmitSaveError::QueueFull,
        SubmitError::Closed => SubmitSaveError::Closed,
    })?;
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

/// Completion sink of the IO thread: logs every finished background write.
pub(super) fn completion_log_sink() -> gwe_save::CompletionSink {
    Arc::new(|outcome: &JobOutcome| match &outcome.status {
        JobStatus::Written(info) => log::info!(
            target: "gwe_save",
            "save: slot '{}' written in background ({} bytes, {:.2} ms write, {:.2} ms queue wait) -> {}",
            outcome.slot,
            outcome.bytes,
            outcome.write_ms,
            outcome.queue_wait_ms,
            info.path.display()
        ),
        JobStatus::Failed(error) => log::warn!(
            target: "gwe_save",
            "save: slot '{}' background write failed: {error}",
            outcome.slot
        ),
    })
}

/// Snapshot of the background writer counters (`None` before the first
/// background save).
pub fn save_io_stats(store: &SaveStore) -> Option<IoStats> {
    store.slot_io_opt().map(|io| io.stats())
}
