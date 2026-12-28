//! Strict asset check of `gwe-asset-dump` (plan 81, V1 + the V2 report
//! skeleton).
//!
//! * [`model`] — the diagnostic model: `(resource, stage, nested id, code)`
//!   units, per-stage statuses, baseline/exception matching.
//! * [`scan`] — the strict scan over the `gwe-assets` / `gwe-assets-xray`
//!   readers (no reader rules of its own).
//! * [`report`] — CLI flags, text and JSON reports, exit codes 0/1/2.
//!
//! The informational dump in `main.rs` stays untouched; strict mode is an
//! independent path selected by `--strict`.

mod inventory;
pub mod model;
pub mod report;
pub mod scan;

pub use report::run;
