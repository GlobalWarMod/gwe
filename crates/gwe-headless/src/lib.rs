//! Library part of the `gwe-headless` benchmark binary.
//!
//! The world-simulation loop lives in the `gwe-sim` crate and is re-exported here so that
//! `gwe_headless::sim` / `gwe_headless::alife_bridge` / `gwe_headless::lua_bridge` keep
//! working for the application, integration tests and the dedicated server. The binary only
//! parses the CLI and prints the reports; wave 23A adds the dedicated server
//! ([`dedicated`]) driven by `gwe-headless --dedicated`.

/// Wave 23A: dedicated (rendering-free) network server reusing the shared host session.
pub mod dedicated;
pub mod travel_policy;
/// Plan 45 (API-2b): domain registry sets of the headless crates collected in
/// one `RegistryHub` with the diagnostic view used by `registry_list` /
/// `registry_owner`.
pub mod registry_hub;
pub use gwe_sim::alife_bridge;
pub use gwe_sim::lua_bridge;
pub use gwe_sim::sim;
/// Plan 72/S1 + 70/B2: NPC attitude towards the player and the hostility
/// predicate, re-exported for the application (plan 72B weapon hookup).
pub use gwe_sim::attitude;

pub mod travel_volume;
