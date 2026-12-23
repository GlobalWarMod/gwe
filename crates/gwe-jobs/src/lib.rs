//! GWE job system: a dedicated thread pool, parallel helpers and a small task DAG.
//!
//! `gwe-jobs` owns a private [`rayon`] thread pool (`Jobs`) so engine work never competes with the
//! global rayon pool. On top of the pool it offers [`Jobs::parallel_for`], chunked data-parallel
//! helpers and [`TaskGraph`] — a named task DAG whose independent branches run in parallel.

mod dag;
mod jobs;

pub use dag::{Dag, DagError, RunReport, TaskError, TaskGraph};
pub use jobs::Jobs;
