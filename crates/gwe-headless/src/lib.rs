//! Library part of the `gwe-headless` benchmark binary.
//!
//! The world-sim loop lives here so that tests can build and drive it directly; the
//! binary only parses the CLI and prints the reports.

pub mod sim;