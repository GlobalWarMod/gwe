//! Shared host/client network session of GWE (waves 21C-22C): the application (`gwe`) and
//! the dedicated server (`gwe-headless --dedicated`, wave 23A) both drive the same
//! [`net_app::NetSession`] plus its player, replication and intent modules.
//!
//! Extracted from `gwe-app` in wave 23A without protocol changes: `gwe-app` re-exports these
//! modules (`net_app`, `player`, `player_clock`, `player_step`, `water_field`) so its code
//! and tests stay unchanged. The player controller (`player`) and the water field live here
//! because the authoritative per-peer server simulation (`net_app::players::ServerPlayers`)
//! uses the very same `PlayerSystem` as the local player; `gwe-render` is referenced only
//! for plain data types (`ViewFocus`, world-mesh constants), no GPU device is created.

pub mod net_app;
pub mod jump_input;
pub mod player;
pub mod player_clock;
pub mod player_step;
pub mod water_field;
