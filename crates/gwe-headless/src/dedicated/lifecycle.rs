//! Plan 100A/S2b+S3: dedicated server lifecycle states and orderly shutdown request.
//!
//! `Running` is the only state that may mutate the world or the network session. A signal
//! (Ctrl+C / SIGINT / SIGTERM) or an independent service/console command moves the server
//! to `Stopping`; `finish` (stop clients, write the `--save` slot, log the summary) is the
//! terminal `Finished` state. Any further `tick_once` call is blocked before the first
//! mutation and counted as a blocked attempt.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

/// Lifecycle state of the dedicated server.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ServerState {
    /// Normal operation: ticks, admission and checkpoints are allowed.
    Running,
    /// Orderly shutdown requested: no further tick may mutate the world; `finish` is next.
    Stopping,
    /// Terminal state: cleanup, save and summary completed; the world never changes again.
    Finished,
}

impl ServerState {
    /// Short stable label for logs and tests.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Stopping => "stopping",
            Self::Finished => "finished",
        }
    }
}

/// Independent orderly-shutdown command of the dedicated server.
///
/// The handle only performs atomic operations, so it can be triggered from another thread,
/// a service control loop or a signal-flag bridge. The paced loop notices the request,
/// moves the server to [`ServerState::Stopping`] and finishes through the normal shutdown
/// path (disconnect clients, write the save slot, log the summary).
#[derive(Clone, Debug, Default)]
pub struct ShutdownRequest {
    requested: Arc<AtomicBool>,
}

impl ShutdownRequest {
    /// Creates a fresh, not-yet-requested handle.
    pub fn new() -> Self {
        Self::default()
    }

    /// Requests an orderly shutdown (idempotent).
    pub fn request(&self) {
        self.requested.store(true, Ordering::SeqCst);
    }

    /// `true` once a shutdown was requested.
    pub fn is_requested(&self) -> bool {
        self.requested.load(Ordering::SeqCst)
    }

    /// Clears the request (only used when reusing a handle in tests).
    pub fn clear(&self) {
        self.requested.store(false, Ordering::SeqCst);
    }
}
