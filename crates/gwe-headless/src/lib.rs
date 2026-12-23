//! Library part of the `gwe-headless` benchmark binary.
//!
//! The world-sim loop lives here so that tests can build and drive it directly; the
//! binary only parses the CLI and prints the reports.

pub mod sim;
/// Wave 6: offline ALife squads integrated into the unified tick.
pub mod alife_bridge;
/// Wave 6: Lua mod scripting layer integrated into the unified tick.
pub mod lua_bridge;