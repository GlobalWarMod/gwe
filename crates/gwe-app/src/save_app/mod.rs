//! Application save/load pipeline (plan 44, stage 44A): the unified
//! [`SaveState`](save_to_slot) assembling every current windowed/headless
//! subsystem into `GWESAVE\0` v1 sections, plus the atomic slot loader.
//!
//! # Sections
//!
//! | section | version | payload |
//! |---|---|---|
//! | `World/Sim` | 1 | `SimRuntime`: level, agents, hz, dt, tick counter, accumulator + the deterministic `WorldSim` snapshot (`GWESNAP\0` v2 container: agents/ECS/physics, nav, ALife, Lua metadata, combat, logic, counters) |
//! | `Player` | 2 | `--play` player: config tuning (19 floats), feet/velocity/horizontal velocity/spawn/previous position, yaw, pitch, grounded, jump buffer, post-edge jump grace (`edge_grace`, plan 93/S2), pending jump, interpolation alpha, fixed clock. Version 1 (no `edge_grace`) is rejected by the section version check instead of loading a controller with a reset timer |
//! | `Actor` | 4 | actor vitals, conditions, treatment courses and movement exhaustion |
//! | `Inventory` | 1 | item stacks (insertion order) + money wallet |
//! | `Equipment` | 1 | equipped slots + installed upgrade nodes (rebuilt against the level's equipment database) |
//! | `Trade` | 1 | carry-limit override, market carry limit, every trader definition + current stock |
//! | `Dialogs` | 2 | graph identity, active dialog session (id, phrase, steps, replies, finished/finish reason, script text), actor infos, facts, relation, faction, event log |
//! | `Items` | 2 | world item list (spawn id, section, count, position, visual index, taken flag), stable hidden-item `spawn_id` keys, taken counter |
//! | `HUD` | 1 | HUD inventory panel state (open, selected row, scroll) |
//! | `Weather/Time` | 1 | the weather / sky / clouds / water / rain / frozen-time cvars |
//! | `Lua` | 1 | `gwe_save::LuaSection` payload written by the Lua `on_save` hooks / `gwe.save.write` |
//! | `LuaMeta` | 1 | loaded Lua module names (diagnostic) |
//!
//! Unknown optional sections of a loaded save are kept in [`SaveStore`] and
//! written back on the next save (forward compatibility); unknown required
//! sections (`SECTION_FLAG_REQUIRED`) are rejected.
//!
//! # Atomicity
//!
//! Loading validates first and mutates afterwards: container parse (magic,
//! format version, flags, CRC32, bounds, section table), metadata (level name
//! and fingerprint), known section names/versions, required sections, the Lua
//! section payload and simple applicability checks (`World/Sim` needs `--sim`,
//! a saved player needs `--play`, Lua hook data needs a Lua VM) all run before
//! any live state changes. The `World/Sim` section is restored with
//! `WorldSim::load_snapshot`, which validates the whole simulation snapshot
//! before mutating the world. Errors in a later subsystem payload can still
//! leave the already-applied earlier sections applied (no cross-subsystem
//! rollback); the reader rejects corrupt files at the container layer, so this
//! only applies to hand-crafted payloads with a valid CRC.
//!
//! # Background writes (plan 53 S1)
//!
//! Every save encodes the container exactly once (`SlotManager::encode_for_slot`);
//! size, metadata and section list come from those bytes. [`submit_save`]
//! hands the immutable bytes to the background IO worker of the [`SaveStore`]
//! (`gwe_save::SlotIo`, bounded queue, one thread, `.part` + fsync + rename)
//! and returns without waiting for the disk; [`SaveJob::wait`] reports the
//! result. [`save_to_slot`] stays synchronous (manual / quick / exit saves)
//! and uses the same single encode; [`load_slot`] waits (bounded) for a
//! pending write of the slot it reads. Dropping the store flushes pending
//! writes ([`SaveStore::flush_saves`] does it explicitly). Timings of every
//! phase (capture / encode / queue wait / write) and the queue counters are
//! exposed through [`SaveReport`], [`SaveJob`] and [`SaveStore::save_io_stats`].
//!
//! # Module layout
//!
//! - `sections`: `World/Sim` payload codec and the known/required section
//!   tables;
//! - `gameplay`: `Player` and `HUD` payload codecs;
//! - `meta`: [`SaveStore`], level identity/fingerprint, `Weather/Time`,
//!   `LuaMeta` and the slot listing;
//! - `io`: [`submit_save`] / [`SaveJob`], the frame-side capture + encode;
//! - `autosave`: [`AutosaveTimer`] (simulation ticks with a world, monotonic
//!   time without) and [`autosave_if_due`];
//! - `load`: [`load_slot`];
//! - `tests`: unit/integration and real-level tests.

use std::path::PathBuf;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use gwe_core::SharedCVars;
use gwe_lua_api::LuaSave;
use gwe_save::{
    validate_slot_name, Limits, LuaSection, SaveFile, SaveMetadata, Section, Writer,
    SECTION_FLAG_REQUIRED,
};

use crate::items_app::ItemsApp;
use crate::player::PlayerSystem;
use crate::sim_app::SimRuntime;
use crate::ui_lua_app::LuaUiApp;

mod autosave;
mod gameplay;
pub(crate) mod identity;
mod io;
mod load;
mod atlas;
pub(crate) use atlas::startup_level;
mod meta;
pub(crate) use meta::MenuScan;
mod preview;
mod sections;
mod runoff;
#[cfg(test)]
pub(crate) mod tests;

use gameplay::{encode_hud, encode_player};
use meta::{encode_lua_meta, encode_weather};

use sections::encode_world;

/// Save container section holding the world simulation (`SimRuntime` +
/// deterministic `WorldSim` snapshot).
#[allow(unused_imports)]
pub use autosave::{
    autosave_if_due, autosave_with_sync, autosave_interval_secs, interval_ms, interval_ticks, AutosaveClock,
    AutosaveOutcome, AutosaveTimer, AUTOSAVE_SLOT, MAX_AUTOSAVE_SECS,
};
#[allow(unused_imports)]
pub use io::{
    save_io_stats, save_mandatory_and_wait, submit_interactive_save, submit_save, SaveEvent, SaveJob, SubmitSaveError,
    DEFAULT_MAX_PENDING_SAVES, DEFAULT_MAX_PENDING_SAVE_BYTES, LOAD_WAIT_PENDING_MS,
    MANDATORY_QUEUE_WAIT_MS, MAX_SAVE_EVENTS,
};
pub use load::load_slot;
// Keep the synchronous explicit-source API for non-window callers.
#[cfg_attr(not(test), allow(unused_imports))]
pub use load::load_slot_source;
pub(crate) use load::{load_startup, QuickRead};
#[allow(unused_imports)]
pub use meta::{
    console_saves, format_saved_at, format_save_list, list_save_views, list_saves, preview_summary,
    slot_detail_text, slot_row_label, SlotView, SaveIdentity, SaveStore,
};
#[allow(unused_imports)]
pub use preview::{
    collect_preview, decode_preview, encode_preview, preview_from_file, SavePreview,
};
pub const SECTION_WORLD: &str = "World/Sim";
/// Section payload version of [`SECTION_WORLD`].
pub const VERSION_WORLD: u32 = 1;
/// Player controller / physics state section.
pub const SECTION_PLAYER: &str = "Player";
const SECTION_MOTION: &str = "PlayerMotion";
const SECTION_PHYSICS: &str = "InteractivePhysics";
const SECTION_RAGDOLLS: &str = "NPC/Ragdolls";
/// Section payload version of [`SECTION_PLAYER`].
pub const VERSION_PLAYER: u32 = 2;
/// Actor vitals section.
pub const SECTION_ACTOR: &str = "Actor";
/// Section payload version of [`SECTION_ACTOR`].
pub const VERSION_ACTOR: u32 = 4;
/// Inventory + wallet section.
pub const SECTION_INVENTORY: &str = "Inventory";
/// Section payload version of [`SECTION_INVENTORY`].
pub const VERSION_INVENTORY: u32 = 1;
/// Equipment slots / upgrades section.
pub const SECTION_EQUIPMENT: &str = "Equipment";
/// Section payload version of [`SECTION_EQUIPMENT`].
pub const VERSION_EQUIPMENT: u32 = 1;
/// Trade market section.
pub const SECTION_TRADE: &str = "Trade";
/// Section payload version of [`SECTION_TRADE`].
pub const VERSION_TRADE: u32 = 1;
/// Dialogue state section.
pub const SECTION_DIALOGS: &str = "Dialogs";
/// Section payload version of [`SECTION_DIALOGS`].
pub const VERSION_DIALOGS: u32 = 2;
/// World items / pickups section.
pub const SECTION_ITEMS: &str = "Items";
/// Section payload version of [`SECTION_ITEMS`]: version 2 (plan 101A/S2)
/// stores the stable `spawn_id` keys of the hidden items instead of numeric
/// visual ids of a particular layout; version 1 is rejected.
pub const VERSION_ITEMS: u32 = 2;
/// HUD panel UI state section.
pub const SECTION_HUD: &str = "HUD";
/// Section payload version of [`SECTION_HUD`].
pub const VERSION_HUD: u32 = 1;
/// Weather / time cvars section.
pub const SECTION_WEATHER: &str = "Weather/Time";
/// Section payload version of [`SECTION_WEATHER`].
pub const VERSION_WEATHER: u32 = 1;
/// Loaded Lua module names (diagnostic) section.
pub const SECTION_LUA_META: &str = "LuaMeta";
/// Section payload version of [`SECTION_LUA_META`].
pub const VERSION_LUA_META: u32 = 1;
/// Optional slot preview / metadata section (44D; absent in 44A saves).
pub const SECTION_PREVIEW: &str = "Preview";
/// Section payload version of [`SECTION_PREVIEW`].
pub const VERSION_PREVIEW: u32 = 1;

/// Cvar names captured in the `Weather/Time` section (weather, sky, clouds,
/// water, rain, weather fx and the frozen animation clock).
pub const WEATHER_CVARS: &[&str] = &[
    "r_weather",
    "r_weather_hour",
    "r_weather_fx",
    "r_lightning",
    "r_flares",
    "r_sky",
    "r_rain",
    "r_clouds",
    "r_clouds_mode",
    "r_cloud_density",
    "r_cloud_opacity",
    "r_cloud_shadow",
    "r_cloud_shadow_strength",
    "r_cloud_speed",
    "r_cloud_scale",
    "r_clouds_quality",
    "r_water",
    "r_water_mode",
    "r_fixed_time",
    // Weather integration (plan 38 §2 remaining phase): additive entries —
    // old saves simply lack them and load with the defaults.
    "r_weather_visual",
    "r_weather_fog",
    "r_weather_fog_density",
    "r_weather_fog_falloff",
    "r_weather_fog_base",
    "r_weather_fog_top",
    "r_weather_wet",
    "r_weather_rain_layers",
    "r_weather_gust",
    "r_weather_gust_period",
    "r_weather_dynamic",
    "r_weather_dynamic_seed",
    "r_weather_dynamic_hold",
    "r_weather_dynamic_blend",
    crate::weather_app::DYNAMIC_STATE_CVAR,
    "r_puddle_state",
    crate::climate::LEAF_LITTER_STATE,
    "g_seasons", "g_calendar_start_day", "g_calendar_day_seconds",
    "g_temperature_offset", "g_temperature_override", "g_ground_tau", "g_rain_temperature",
    "g_snow_history", "g_snow_npc_radius", "g_snow_npc_budget",
    "g_snow_rate", "g_snow_melt", "g_snow_initial", "g_snow_compaction", "g_snow_slowdown",
    "g_water_freeze", "g_ice_heat_exchange", "g_water_initial_c",
    "g_swim",
    "g_swim_depth",
    "g_swim_speed",
    "g_swim_vertical",
    "g_swim_npc",
    "g_swim_npc_depth",
    "g_swim_npc_speed",
    "g_swim_npc_vertical",
    "g_ice_npc_exit",
    "g_ice_npc_exit_time",
    "g_ice_npc_exit_reach",
    "g_water_current_x",
    "g_water_current_z",
    "g_ice_exit",
    "g_ice_exit_time",
    "g_ice_exit_reach",
    "g_buoyancy",
    "g_buoyancy_density",
    "g_buoyancy_drag",
    "g_buoyancy_angular_drag",
    "g_ice_npc",
    "g_ice_npc_kg",
    "g_ice_npc_budget",
    "g_ice_props",
    "g_ice_prop_scale",
    "g_ice_support", "g_ice_snow_load", "g_ice_min_cm", "g_ice_load_kg", "g_ice_break_radius",
    crate::climate::SNOW_STATE,
];

/// Default slot used by quick save / load (`--save` without a name in the
/// UI stage).
pub const QUICK_SLOT: &str = "quick";

/// Upper bound (ms) of the exit wait for already accepted background writes
/// (plan 90 L1): the process never hangs on a stuck disk; slots still pending
/// after the bound are reported by name.
pub const EXIT_FLUSH_TIMEOUT_MS: u64 = 5_000;

/// Unified world save state (plan 44A): the `GWESAVE\0` [`SaveFile`] holding
/// every subsystem [`Section`] built by [`build_save_file`] (`World/Sim`,
/// `Player`, `Actor`, `Inventory`, `Equipment`, `Trade`, `Dialogs`, `Items`,
/// `HUD`, `Weather/Time`, `Lua`, `LuaMeta` + preserved unknown sections).
#[allow(dead_code)]
pub type SaveState = SaveFile;

/// Live state sources for building a save.
pub struct SaveInputs<'a> {
    pub(crate) props: Option<&'a crate::moving_prop::Props>,
    pub(crate) renderer: Option<&'a gwe_render::Renderer>,
    /// World simulation (`--sim`).
    pub sim: Option<&'a SimRuntime>,
    /// First-person player (`--play`).
    pub player: Option<&'a PlayerSystem>,
    /// Items app (world items, inventory, actor handles).
    pub items: Option<&'a ItemsApp>,
    /// UI / Lua pass (Lua VM, gameplay handles, HUD).
    pub ui_lua: Option<&'a LuaUiApp>,
    /// Shared cvar registry (weather / time settings).
    pub cvars: &'a SharedCVars,
}

/// Live state targets for applying a load.
pub struct LoadTargets<'a> {
    pub(crate) props: Option<&'a mut crate::moving_prop::Props>,
    /// World simulation (`--sim`).
    pub sim: Option<&'a mut SimRuntime>,
    /// First-person player (`--play`).
    pub player: Option<&'a mut PlayerSystem>,
    /// Items app.
    pub items: Option<&'a mut ItemsApp>,
    /// UI / Lua pass.
    pub ui_lua: Option<&'a mut LuaUiApp>,
    /// Per-view culler (hidden visuals of picked-up items are refreshed).
    pub cull: Option<&'a mut crate::cull::CullContext>,
    /// Shared cvar registry.
    pub cvars: &'a SharedCVars,
}

/// Result of one save.
#[derive(Clone, Debug)]
pub struct SaveReport {
    /// Slot written.
    pub slot: String,
    /// File path (`<root>/appdata/saves/<slot>.gwesave`).
    pub path: PathBuf,
    /// File size in bytes.
    pub bytes: u64,
    /// Capture time (`build_save_file`: sections + Lua `on_save` hooks, ms).
    pub build_ms: f64,
    /// Container encode time (one encode per save, ms).
    pub encode_ms: f64,
    /// Time the job waited in the background write queue (ms; `0` for the
    /// synchronous `save_to_slot` path).
    #[allow(dead_code)]
    pub queue_wait_ms: f64,
    /// Disk write time (ms: temporary file + fsync + rename).
    pub save_ms: f64,
    /// Slot metadata written.
    pub metadata: SaveMetadata,
    /// Section names written (sorted).
    pub sections: Vec<String>,
    /// Lua `on_save` failures (logged as WARN, save continued).
    pub lua_failures: usize,
}

/// Result of one load.
#[derive(Clone, Debug, Default)]
pub struct LoadSummary {
    /// Slot loaded.
    pub slot: String,
    /// File size in bytes.
    pub bytes: u64,
    /// Total load time (ms).
    pub load_ms: f64,
    /// Section names applied / known.
    pub sections: Vec<String>,
    /// Unknown optional sections preserved for the next save.
    pub unknown_sections: Vec<String>,
    /// Whether the world simulation was restored.
    pub sim_restored: bool,
    /// Whether the player controller state was restored.
    pub player_restored: bool,
    /// Whether the items state was restored.
    pub items_restored: bool,
    /// Lua `on_load` hook failures (logged as WARN).
    pub lua_failures: usize,
    /// Lua `on_load` hooks that ran.
    pub lua_hooks: usize,
    /// Saved modules not loaded in the current VM.
    pub lua_missing_modules: Vec<String>,
    /// Loaded modules that had no state in the save.
    pub lua_extra_modules: Vec<String>,
}

pub(super) fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis().min(u128::from(u64::MAX)) as u64)
        .unwrap_or(0)
}

fn runoff_enabled(cvars: &SharedCVars) -> bool {
    let reg = crate::cvars_app::lock(cvars);
    reg.get_bool("r_puddle_save").unwrap_or(false)
        && reg.get_f32("r_puddle_dynamic").unwrap_or(1.0) >= 0.5
}

// ---------------------------------------------------------------------------
// Save
// ---------------------------------------------------------------------------

/// Builds the `SaveFile` for the current live state.
pub fn build_save_file(
    store: &mut SaveStore,
    slot: &str,
    inputs: &SaveInputs<'_>,
) -> Result<(SaveFile, usize), String> {
    let _z = gwe_profiler::zone!("save/build");
    store.check_components(inputs.sim.is_some(), inputs.player.is_some())?;
    validate_slot_name(slot).map_err(|e| format!("bad slot name '{slot}': {e}"))?;
    let identity = {
        let _zone = gwe_profiler::zone!("save/identity");
        store.identity()?
    };
    let (tick, hz) = match inputs.sim {
        Some(rt) => (rt.sim.tick, rt.hz.max(1) as u64),
        None => (0, 60),
    };
    let game_time_ms = tick.saturating_mul(1000) / hz;
    let metadata = SaveMetadata {
        slot: slot.to_owned(),
        display_name: slot.to_owned(),
        level: identity.level.clone(),
        fingerprint: identity.fingerprint,
        tick,
        game_time_ms,
        hours: game_time_ms as f64 / 3_600_000.0,
        saved_at_ms: now_ms(),
        engine_version: env!("CARGO_PKG_VERSION").to_owned(),
    };
    let mut file = SaveFile::new(metadata);

    if runoff_enabled(inputs.cvars) {
        // A console load followed immediately by a save may precede the
        // first rendered frame, including startup execution without a renderer.
        let live;
        let snapshot = match &store.runoff_restore {
            Some(pending) => pending.as_ref(),
            None => {
                live = inputs.renderer.and_then(gwe_render::Renderer::puddle_runoff_snapshot);
                live.as_ref()
            }
        };
        if let Some(snapshot) = snapshot {
            put_section(&mut file, Section::new(runoff::SECTION, runoff::VERSION, runoff::encode(snapshot)?))?;
        }
    }

    // ---- World/Sim --------------------------------------------------------
    if let Some(rt) = inputs.sim {
        let bytes = encode_world(rt)?;
        let mut section = Section::new(SECTION_WORLD, VERSION_WORLD, bytes);
        section.flags |= SECTION_FLAG_REQUIRED;
        put_section(&mut file, section)?;
    }
    // ---- Player -----------------------------------------------------------
    let player_present = inputs.player.is_some();
    let player_bytes = encode_player(inputs.player);
    let mut player_section = Section::new(SECTION_PLAYER, VERSION_PLAYER, player_bytes);
    if player_present {
        player_section.flags |= SECTION_FLAG_REQUIRED;
    }
    put_section(&mut file, player_section)?;
    if let Some(player) = inputs.player {
        let motion = gameplay::encode_motion(player.controller.motion_resume())?;
        put_section(&mut file, Section::new(SECTION_MOTION, 1, motion))?;
    }

    if let Some(props) = inputs.props.filter(|props| props.persistent()) {
        let physics = inputs.sim.map(|rt| &rt.sim.physics)
            .or_else(|| inputs.player.and_then(|pl| pl.physics_world(None)))
            .ok_or("InteractivePhysics requires a physics world")?;
        put_section(&mut file, Section::new(SECTION_PHYSICS, 1, props.encode_state(physics)?))?;
        if let Some(rt) = inputs.sim {
            if let Some(bytes) = props.ragdolls.encode_state(&rt.sim)? {
                put_section(&mut file, Section::new(SECTION_RAGDOLLS, 1, bytes))?;
            }
        }
    }

    // ---- Shared gameplay handles -----------------------------------------
    let lua = inputs.ui_lua.map(|ui| ui.api());
    let items_handles = inputs.items;
    let actor_handle = match lua {
        Some(api) => Some(api.actor().clone()),
        None => items_handles.map(|app| app.shared_actor()),
    };
    let inventory_handle = match lua {
        Some(api) => Some(api.inventory().clone()),
        None => items_handles.map(|app| app.shared_inventory()),
    };
    {
        let mut w = Writer::new();
        match &actor_handle {
            Some(actor) => actor.encode_state(&mut w),
            None => {
                let empty = gwe_lua_api::SharedActor::new(
                    gwe_lua_api::ActorState::default(),
                    gwe_lua_api::SharedInventory::empty(),
                );
                empty.encode_state(&mut w);
            }
        }
        let mut section = Section::new(SECTION_ACTOR, VERSION_ACTOR, w.into_vec());
        section.flags |= SECTION_FLAG_REQUIRED;
        put_section(&mut file, section)?;
    }
    {
        let mut w = Writer::new();
        // Plan 67 F1: the inventory writer applies the same 256-byte stack
        // section limit as its reader and refuses (before `put_section` and
        // before any slot write) instead of emitting an unreadable payload.
        match &inventory_handle {
            Some(inv) => inv.encode_state(&mut w),
            None => gwe_lua_api::SharedInventory::empty().encode_state(&mut w),
        }
        .map_err(|e| format!("Inventory: {e}"))?;
        let mut section = Section::new(SECTION_INVENTORY, VERSION_INVENTORY, w.into_vec());
        section.flags |= SECTION_FLAG_REQUIRED;
        put_section(&mut file, section)?;
    }
    if let Some(api) = lua {
        let mut w = Writer::new();
        api.equipment().encode_state(&mut w);
        let mut section = Section::new(SECTION_EQUIPMENT, VERSION_EQUIPMENT, w.into_vec());
        section.flags |= SECTION_FLAG_REQUIRED;
        put_section(&mut file, section)?;

        let mut w = Writer::new();
        // Plan 74 S1: the trade writer validates the whole table (key lengths,
        // duplicates, counts, numbers) before writing and refuses instead of
        // emitting an unreadable payload (before `put_section` / the slot).
        api.trade().encode_state(&mut w)?;
        let mut section = Section::new(SECTION_TRADE, VERSION_TRADE, w.into_vec());
        section.flags |= SECTION_FLAG_REQUIRED;
        put_section(&mut file, section)?;

        let mut w = Writer::new();
        api.dialogs().encode_state(&mut w);
        let mut section = Section::new(SECTION_DIALOGS, VERSION_DIALOGS, w.into_vec());
        section.flags |= SECTION_FLAG_REQUIRED;
        put_section(&mut file, section)?;
    }

    // ---- Items ------------------------------------------------------------
    {
        let mut w = Writer::new();
        match items_handles {
            Some(app) => {
                w.bool(true);
                app.encode_state(&mut w);
            }
            None => w.bool(false),
        }
        let mut section = Section::new(SECTION_ITEMS, VERSION_ITEMS, w.into_vec());
        section.flags |= SECTION_FLAG_REQUIRED;
        put_section(&mut file, section)?;
    }

    // ---- HUD --------------------------------------------------------------
    {
        let bytes = encode_hud(inputs.ui_lua);
        put_section(&mut file, Section::new(SECTION_HUD, VERSION_HUD, bytes))?;
    }

    // ---- Weather/Time -----------------------------------------------------
    {
        let mut section = Section::new(
            SECTION_WEATHER,
            VERSION_WEATHER,
            encode_weather(inputs.cvars)?,
        );
        section.flags |= SECTION_FLAG_REQUIRED;
        put_section(&mut file, section)?;
    }

    // ---- Preview (optional, 44D) ------------------------------------------
    {
        let preview = collect_preview(inputs);
        put_section(
            &mut file,
            Section::new(SECTION_PREVIEW, VERSION_PREVIEW, encode_preview(&preview)),
        )?;
    }

    // ---- Lua --------------------------------------------------------------
    let lua_failures = 0usize;
    let lua_section = match lua {
        Some(api) => {
            let save = api.save();
            let previous = save.slot();
            save.set_slot(Some(slot));
            let result = save.collect_save_sections_strict();
            save.set_slot(previous.as_deref());
            result
                .map_err(|e| format!("save '{slot}': Lua hooks: {e}"))?
                .to_section(&save.limits())
                .map_err(|e| format!("Lua section: {e}"))?
        }
        None => LuaSection::new()
            .to_section(&Limits::default())
            .map_err(|e| format!("Lua section: {e}"))?,
    };
    let mut lua_section = lua_section;
    lua_section.flags |= SECTION_FLAG_REQUIRED;
    put_section(&mut file, lua_section)?;

    // ---- LuaMeta ----------------------------------------------------------
    if let Some(api) = lua {
        put_section(
            &mut file,
            Section::new(SECTION_LUA_META, VERSION_LUA_META, encode_lua_meta(api)),
        )?;
    }

    // ---- Unknown sections preserved from a previous load ------------------
    atlas::write(&mut file, store.atlas())?;
    for section in store.unknown_sections() {
        if file.section(&section.name).is_some() {
            log::warn!(
                target: "gwe_save",
                "save '{slot}': preserved unknown section '{}' collides with a current section; dropped",
                section.name
            );
            continue;
        }
        put_section(&mut file, section.clone())?;
    }
    Ok((file, lua_failures))
}

fn put_section(file: &mut SaveFile, section: Section) -> Result<(), String> {
    let name = section.name.clone();
    file.set_section(section)
        .map_err(|e| format!("save section '{name}': {e}"))
}

/// Saves the current live state into `slot` (`<root>/appdata/saves/<slot>.gwesave`)
/// synchronously (manual / quick / exit saves).
///
/// The container is encoded exactly once (`encode_for_slot`); the size,
/// metadata and sections come from those bytes and are written as-is with the
/// atomic `.part` + fsync + rename path. A pending background write of the
/// same slot is waited for first (bounded by [`LOAD_WAIT_PENDING_MS`]) so the
/// two writes cannot interleave. For a non-blocking save use [`submit_save`].
pub fn save_to_slot(
    store: &mut SaveStore,
    slot: &str,
    inputs: &SaveInputs<'_>,
) -> Result<SaveReport, String> {
    validate_slot_name(slot).map_err(|e| format!("bad slot name '{slot}': {e}"))?;
    store.wait_pending_slot(slot, std::time::Duration::from_millis(LOAD_WAIT_PENDING_MS))?;
    let prepared = io::prepare_save(store, slot, inputs)?;
    let metadata = prepared.encoded.metadata.clone();
    let t_save = Instant::now();
    let info = store
        .slot_manager()
        .write_encoded(&prepared.encoded)
        .map_err(|e| format!("write slot '{slot}': {e}"))?;
    let save_ms = t_save.elapsed().as_secs_f64() * 1000.0;
    // A newer save was accepted: a pending "load the last successful version"
    // offer no longer applies and the cached view of the slot is stale. The
    // source may also have changed (`Legacy` -> `Own`), which invalidates the
    // offer as well (plan 70 S2).
    store.clear_previous_version_offer(slot);
    store.invalidate_view(slot);
    let bytes = info.size;
    let line = format!(
        "save: slot '{slot}' -> {} ({} bytes, {:.2} ms build, {:.2} ms encode, {:.2} ms write, tick {}, level '{}', {} section(s))",
        info.path.display(),
        bytes,
        prepared.build_ms,
        prepared.encode_ms,
        save_ms,
        metadata.tick,
        metadata.level,
        prepared.sections.len()
    );
    println!("{line}");
    log::info!(target: "gwe_save", "{line}");
    Ok(SaveReport {
        slot: slot.to_owned(),
        path: info.path,
        bytes,
        build_ms: prepared.build_ms,
        encode_ms: prepared.encode_ms,
        queue_wait_ms: 0.0,
        save_ms,
        metadata,
        sections: prepared.sections,
        lua_failures: prepared.lua_failures,
    })
}

// ---------------------------------------------------------------------------
// Console host helpers
// ---------------------------------------------------------------------------

/// Console `save <slot>` implementation over the host state: saves into
/// `slot` when given (otherwise the [`QUICK_SLOT`]).
///
/// Plan 67 Q3: the console save goes through the same ordered background
/// writer as F5 and the autosave ([`submit_save`] with a manual barrier,
/// then [`SaveJob::wait`] for its own outcome): the bytes are queued behind
/// any accepted operation of the slot, the revision journal records the
/// committed size/digest and the view cache is dropped with the finished
/// event. Only the low-level [`save_to_slot`] writes directly (for tests and
/// tools without an active writer). The wait happens after the snapshot is
/// built, so no UI / Lua VM state is needed while waiting for the disk; no
/// global queue flush is issued per command.
pub fn console_save(
    store: &mut SaveStore,
    slot: Option<&str>,
    props: Option<&crate::moving_prop::Props>,
    sim: Option<&SimRuntime>,
    player: Option<&PlayerSystem>,
    items: Option<&ItemsApp>,
    ui_lua: Option<&LuaUiApp>,
    renderer: Option<&gwe_render::Renderer>,
    cvars: &SharedCVars,
) -> Result<String, String> {
    let slot = slot.unwrap_or(QUICK_SLOT);
    let inputs = SaveInputs {
        renderer,
        props,
        sim,
        player,
        items,
        ui_lua,
        cvars,
    };
    let job = submit_save(store, slot, &inputs, gwe_save::SaveKind::Mandatory)
        .map_err(|e| e.to_string())?;
    let report = job.wait(store);
    // The completion sink of the IO thread already published the finished
    // write as the same [`SaveEvent`] F5 / the autosave produce (slot view
    // invalidation and the save-menu "Saved" / "Save failed: ..." status stay
    // on that single publication; the failed revision is in the journal too).
    // The cache entry of the slot is also dropped right away so a list open
    // in front of the finished write reads the new file immediately.
    store.invalidate_view(slot);
    let report = report?;
    Ok(format!(
        "save: slot '{}' -> {} ({} bytes, {:.2} ms build, {:.2} ms encode, {:.2} ms write, tick {}, level '{}', {} section(s), {} lua failure(s))",
        report.slot,
        report.path.display(),
        report.bytes,
        report.build_ms,
        report.encode_ms,
        report.save_ms,
        report.metadata.tick,
        report.metadata.level,
        report.sections.len(),
        report.lua_failures
    ))
}

/// Console `load <slot>` implementation over the host state.
#[allow(clippy::too_many_arguments)]
pub fn console_load(
    store: &mut SaveStore,
    slot: &str,
    props: Option<&mut crate::moving_prop::Props>,
    sim: Option<&mut SimRuntime>,
    player: Option<&mut PlayerSystem>,
    items: Option<&mut ItemsApp>,
    ui_lua: Option<&mut LuaUiApp>,
    cull: Option<&mut crate::cull::CullContext>,
    cvars: &SharedCVars,
) -> Result<String, String> {
    console_load_summary(store, slot, props, sim, player, items, ui_lua, cull, cvars)
        .map(|(line, _)| line)
}

/// Same as [`console_load`], plus the typed [`LoadSummary`] so callers can
/// react to loader data (e.g. `lua_failures > 0`, failed Lua `on_load`
/// hooks) without parsing the output line (plan 85 C1).
#[allow(clippy::too_many_arguments)]
pub fn console_load_summary(
    store: &mut SaveStore,
    slot: &str,
    props: Option<&mut crate::moving_prop::Props>,
    sim: Option<&mut SimRuntime>,
    player: Option<&mut PlayerSystem>,
    items: Option<&mut ItemsApp>,
    ui_lua: Option<&mut LuaUiApp>,
    cull: Option<&mut crate::cull::CullContext>,
    cvars: &SharedCVars,
) -> Result<(String, LoadSummary), String> {
    let mut targets = LoadTargets {
        props,
        sim,
        player,
        items,
        ui_lua,
        cull,
        cvars,
    };
    let summary = load_slot(store, slot, &mut targets)?;
    let line = format!(
        "load: slot '{}' restored in {:.2} ms ({} bytes, {} unknown section(s), sim {}, player {}, items {}, {} lua hook(s), {} lua failure(s))",
        summary.slot,
        summary.load_ms,
        summary.bytes,
        summary.unknown_sections.len(),
        summary.sim_restored,
        summary.player_restored,
        summary.items_restored,
        summary.lua_hooks,
        summary.lua_failures
    );
    Ok((line, summary))
}

/// Accessor for tests / callers: the `gwe.save` layer of a Lua UI pass.
#[allow(dead_code)]
pub fn lua_save(ui: &LuaUiApp) -> &LuaSave {
    ui.api().save()
}
