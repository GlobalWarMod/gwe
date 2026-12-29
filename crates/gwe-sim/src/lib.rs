//! Simulation core shared by the `gwe-headless` bench, the `gwe` application and the
//! dedicated server (wave 23A).
//!
//! The world-simulation loop lives in [`sim`] ([`sim::WorldSim`]) together with the offline
//! ALife bridge ([`alife_bridge`]) and the headless Lua mod bridge ([`lua_bridge`]); the
//! `gwe-headless` library re-exports these modules (`gwe_headless::sim`, ...) so existing
//! users keep compiling unchanged. The crate was split out of `gwe-headless` as part of
//! wave 23A so that the shared network session (`gwe-net-session`, used by both `gwe` and
//! the dedicated `gwe-headless --dedicated` path) can drive [`sim::WorldSim`] without the
//! `gwe-headless` binary/package dependency cycle.

pub mod sim;
/// Wave 6: offline ALife squads integrated into the unified tick.
pub mod alife_bridge;
/// Wave 6: Lua mod scripting layer integrated into the unified tick.
pub mod lua_bridge;
/// Plan 50 §3.5: deterministic `db.storage[id]` index + mirror fields (hybrid C+D).
pub mod script_store;
/// Plan 55 N1: non-overlapping spawn placement and overlap diagnostics.
pub mod spawn_layout;
/// Plan 55 N3: inter-character capsule contact resolution for Fast moves.
pub mod agent_contacts;
/// Plan 72/S1 + 70/B2: NPC attitude towards the player, the friendly-fire
/// penalty and the single hostility predicate of the AI target search.
pub mod attitude;

pub mod spawn_collision;

/// Exact campaign time at the current fixed simulation rate.
pub mod campaign_clock;
