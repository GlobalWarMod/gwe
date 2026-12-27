//! Wave 23A: dedicated (rendering-free) server for `gwe-headless --dedicated`.
//!
//! The dedicated server runs the same authoritative host session as `gwe --host`
//! ([`gwe_net_session::net_app::NetSession`], extracted from `gwe-app` in this wave) around a
//! [`WorldSim`] stepped at a fixed 60 Hz, without any renderer or GPU initialisation:
//!
//! * CLI settings (`--level`, `--root`, `--port`, `--max-clients`, `--name`, `--config`) with
//!   the optional LTX file `<root>/appdata/mp_server.ltx` (`[server]` section) as defaults
//!   and CLI overrides winning ([`load_settings`]);
//! * `WorldSim` (+ offline ALife and the headless Lua mod bridge when configured by the
//!   usual `--alife*`/`--lua*` flags), the authoritative per-client player simulation
//!   (`ServerPlayers`, 22B), world/player replication (22A/22B) and client intents/events
//!   (22C) — exactly the host code path of the application;
//! * optional server save/load (`--load <slot>` / `--save <slot>`): a `GWESAVE\0` v1 save
//!   slot (`<root>/appdata/saves/<slot>.gwesave`) with the sections `Meta`/`World`/
//!   `Players`/`Items`/`Intents` (wave 44E: `WorldSim` snapshot + authoritative players,
//!   items and intent authority, see `dedicated/save.rs`, `docs/saves.md` and `docs/net.md`);
//!   legacy `GWESNAP\0` files are still readable world-only by path;
//! * session logging: `net: listening ...`, join/leave/reject/error lines from
//!   `NetSession` plus the periodic `net: status host ...`, a final `dedicated: summary`
//!   line and `net: listening stopped` on a clean shutdown (Ctrl+C, `--frames` end).
//!
//! `--frames N` runs `N` server ticks (60 Hz wall-clock paced) and exits cleanly; `0` (the
//! default) runs until Ctrl+C / SIGINT. Tests drive [`DedicatedServer::tick_once`] directly
//! and read the same [`DedicatedSummary`] as the CLI.

mod checkpoint;
mod config;
mod items;
mod lan;
mod lifecycle;
mod save;
mod server;
mod signals;
mod summary;
#[cfg(test)]
mod tests;
pub use checkpoint::CheckpointStats;
pub use config::{
    load_settings, resolve_config_path, CliOverrides, DedicatedOptions, LoadedSettings,
    ServerSettings, SimSettings, DEFAULT_AGENTS, DEFAULT_ALIFE_RATE, DEFAULT_ALIFE_SQUADS,
    DEFAULT_CONFIG_PATH, DEFAULT_FAR_RATE_DIVISOR, DEFAULT_HEAL_THRESHOLD,
    DEFAULT_IDLE_RATE_DIVISOR, DEFAULT_INTEREST_HYSTERESIS, DEFAULT_INTEREST_RADIUS,
    DEFAULT_LAN_BEACON, DEFAULT_LAN_PORT, DEFAULT_LUA_EVENTS, DEFAULT_LUA_TICK_INTERVAL,
    DEFAULT_NAV_ANGLE_STEEP, DEFAULT_NAV_BUDGET, DEFAULT_NAV_BUDGET_US, DEFAULT_NAV_FLOOR,
    DEFAULT_NEAR_FRACTION, DEFAULT_PLAN_BUDGET, DEFAULT_PLAN_BUDGET_US, DEFAULT_RECONNECT_GRACE_S,
    DEFAULT_SAVE_INTERVAL_S, DEFAULT_SEND_BUDGET_KBPS, DEFAULT_SERVER_NAME, DEFAULT_SNAPSHOT_HZ,
    MAX_CLIENTS_LIMIT, MAX_RECONNECT_GRACE_S, MAX_SAVE_INTERVAL_S, TICK_HZ,
};
pub use items::{level_focus, load_level_items, spawn_feet, DedicatedItems};
pub use lan::run_lan_discover;
pub use lifecycle::{ServerState, ShutdownRequest};
pub use save::{
    decode_meta, encode_meta, load_save, save_fingerprint, save_save, validate_meta,
    validate_save_slot, validate_sections, DedicatedMeta, LoadedSave, LoadedSaveInfo,
    SaveExpect, SaveWriteInfo, KNOWN_SECTIONS, META_VERSION, SAVE_KIND, SECTION_INTENTS,
    SECTION_ITEMS, SECTION_META, SECTION_PLAYERS, SECTION_VERSION, SECTION_WORLD,
};
pub use server::DedicatedServer;
pub use signals::{
    install_signal_handler, request_stop, reset_stop_flag, run_cli, signal_handler_installed,
    stop_flag,
};
pub use summary::{format_summary, DedicatedSummary, SaveFailure};
