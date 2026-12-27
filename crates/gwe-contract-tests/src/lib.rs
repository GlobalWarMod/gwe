//! Deterministic state comparison library (plan 93, D1 + D2).
//!
//! Test-layer crate: it depends on the working crates (`gwe-sim`, `gwe-physics`)
//! through a narrow adapter and no working crate depends on it.
//!
//! * [`state`] — canonical state model ([`TickSnapshot`], [`AgentState`],
//!   [`Field`], [`Scalar`]) and its canonical order (field names sorted,
//!   agents sorted by `(id, generation)`).
//! * [`hash`] — deterministic 128-bit FNV-1a digest of a canonical state
//!   (`HASH_SCHEMA_VERSION` pins the encoding).
//! * [`diff`] — [`first_divergence`] (one tick, field level: tick, agent,
//!   field, value A/B) and [`first_run_divergence`] (two runs: first
//!   divergent tick by digest, then the detailed diff of that tick).
//! * [`journal`] — [`TickJournal`], a ring of the last N `(tick, hash)`
//!   entries, and [`first_hash_mismatch`] for hash-level run comparison.
//! * [`sim_adapter`] — [`capture_sim`]: canonical state of a live `WorldSim`
//!   from its public API. Fields that the public API does not expose are
//!   listed in the module documentation (limitations).

pub mod diff;
pub mod hash;
pub mod journal;
pub mod sim_adapter;
pub mod state;

pub use diff::{first_divergence, first_run_divergence, Diff, RunDivergence, Side};
pub use hash::{Hasher, StateHash, HASH_SCHEMA_TAG, HASH_SCHEMA_VERSION};
pub use journal::{
    first_hash_mismatch, HashMismatch, HashMismatchKind, JournalEntry, TickJournal,
};
pub use sim_adapter::{capture as capture_sim, CAPTURE_SCHEMA};
pub use state::{AgentKey, AgentState, CanonicalError, Field, Scalar, TickSnapshot};
