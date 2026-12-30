//! Wave 44E: dedicated server saves on the `GWESAVE\0` v1 container.
//!
//! The dedicated server (`gwe-headless --dedicated --save <slot>` / `--load <slot>`) stores its
//! complete session in a regular save slot (`<root>/appdata/saves/<slot>.gwesave`, see
//! `docs/saves.md` §6/§9/§10) instead of the WorldSim-only `GWESNAP\0` file of wave 23A.
//!
//! # Sections
//!
//! | section | version | required | payload |
//! |---|---|---|---|
//! | `Meta` | 1 | yes | save kind, level name + 16-byte fingerprint, protocol version, sim tick/hz/agents, server ticks, player/item counts, `[server]` settings summary, ALife/Lua/combat flags, save timestamp, engine version |
//! | `World` | 2 | yes | the deterministic `WorldSim` snapshot bytes (`GWESNAP\0` v2 with the `Profile`/`Schedule` sections, `gwe-sim/src/sim_snapshot.rs`); version 2 is bound to the level data profile (plan 58 R3) and version 1 world payloads are refused |
//! | `Players` | 1 | yes | `gwe_net_session::net_app::server_save`: every simulated peer (authoritative state, input watermarks, pending command queue), optional host player, player tick, held reconnect sessions (token/name/peer/remaining grace) |
//! | `Items` | 1 | yes | authoritative item store: every item (key, spawn id, section, count, position, visual ids, `taken_by`) and per-peer inventories |
//! | `Intents` | 1 | yes | per-peer intent authority state (alive/armed, ammo, reload deadline, fire cooldown, last intent `seq`, rate-limit tokens) + session clock base |
//!
//! Unknown **optional** sections of a loaded save are kept and written back on the next save;
//! an unknown **required** section (`SECTION_FLAG_REQUIRED`) or a known section with another
//! payload version is refused. Every payload is decoded and validated before the live
//! world/session is touched: a failed load aborts startup (exit code 2) without changes.
//!
//! # Backward compatibility
//!
//! `--load` also accepts a legacy `GWESNAP\0` snapshot file by path (wave 23A format): the
//! world is restored world-only (players/items/intents are not part of a legacy snapshot).
//! A slot holding a legacy `GWESNAP` file is refused with a hint to pass the path. `--save`
//! always writes a `GWESAVE` slot (`--save` takes a slot name, not a path).

use std::time::{Instant, SystemTime, UNIX_EPOCH};

use gwe_net_session::net_app::server_save::DecodedServerSections;
use gwe_net_session::net_app::{self, Fnv1a64, NetSession};
use gwe_save::{
    validate_slot_name, SaveFile, SaveMetadata, Section, SlotManager, SECTION_FLAG_REQUIRED,
};
use gwe_sim::sim::WorldSim;

use super::config::ServerSettings;

/// Section holding the dedicated save metadata (`DedicatedMeta`).
pub const SECTION_META: &str = "Meta";
/// Section holding the `WorldSim` snapshot bytes (`GWESNAP\0` v2).
pub const SECTION_WORLD: &str = "World";
/// Section holding the authoritative player simulation + held reconnect sessions.
pub const SECTION_PLAYERS: &str = "Players";
/// Section holding the authoritative item store.
pub const SECTION_ITEMS: &str = "Items";
/// Section holding the intent authority state.
pub const SECTION_INTENTS: &str = "Intents";
/// Payload version of the non-`World` dedicated sections written by this build.
pub const SECTION_VERSION: u32 = 1;
/// Payload version of the `World` section written by this build: `2` marks the
/// data-profile and planner-schedule bound world snapshot (plan 58 R3). Older
/// version 1 world payloads are refused instead of being loaded.
pub const WORLD_SECTION_VERSION: u32 = 2;

/// Known sections of a dedicated save (in table order).
pub const KNOWN_SECTIONS: [&str; 5] = [
    SECTION_META,
    SECTION_WORLD,
    SECTION_PLAYERS,
    SECTION_ITEMS,
    SECTION_INTENTS,
];
/// Magic of the legacy WorldSim snapshot (`GWESNAP\0`), accepted by `--load <path>`.
const LEGACY_SNAPSHOT_MAGIC: &[u8; 8] = b"GWESNAP\0";

/// Save metadata payload (`Meta` section).
#[derive(Clone, Debug, PartialEq)]
pub struct DedicatedMeta {
    /// Save kind marker ([`SAVE_KIND`]).
    pub kind: String,
    /// Payload version ([`META_VERSION`]).
    pub meta_version: u32,
    /// Level name.
    pub level: String,
    /// 16-byte level fingerprint (same derivation as the 44A app saves).
    pub fingerprint: [u8; 16],
    /// Network protocol version the server spoke.
    pub protocol_version: u32,
    /// `WorldSim` tick at save time.
    pub sim_tick: u64,
    /// Simulation tick rate (Hz).
    pub sim_hz: u32,
    /// Simulated agents.
    pub agents: u32,
    /// Server ticks executed in the saved run.
    pub server_ticks: u64,
    /// Simulated client peers saved in `Players`.
    pub players: u32,
    /// Items saved in `Items` (taken or not).
    pub items: u32,
    /// `[server] tick_rate`.
    pub tick_rate: u32,
    /// `[server] name`.
    pub server_name: String,
    /// `[server] max_clients`.
    pub max_clients: u32,
    /// `[server] reconnect_grace_s`.
    pub reconnect_grace_s: u32,
    /// `[server] snapshot_hz`.
    pub snapshot_hz: u32,
    /// `[server] interest_radius`.
    pub interest_radius: f32,
    /// `[server] interest_hysteresis`.
    pub interest_hysteresis: f32,
    /// `[server] send_budget_kbps`.
    pub send_budget_kbps: f32,
    /// `[server] near_fraction`.
    pub near_fraction: f32,
    /// `[server] far_rate_divisor`.
    pub far_rate_divisor: u32,
    /// `[server] idle_rate_divisor`.
    pub idle_rate_divisor: u32,
    /// `[server] lan_beacon`.
    pub lan_beacon: bool,
    /// `[server] lan_port`.
    pub lan_port: u16,
    /// Offline ALife enabled in the saved world.
    pub alife: bool,
    /// Lua module of the saved world (`None` = no Lua bridge).
    pub lua_module: Option<String>,
    /// Combat enabled in the saved world.
    pub combat: bool,
    /// Unix timestamp of the save (milliseconds).
    pub saved_at_ms: u64,
    /// Engine version that wrote the save.
    pub engine_version: String,
}

/// What the running server expects a save to match (validated before any mutation).
#[derive(Clone, Debug)]
pub struct SaveExpect<'a> {
    pub level: &'a str,
    pub fingerprint: [u8; 16],
    pub agents: usize,
    pub hz: u32,
    pub alife: bool,
    pub lua_module: Option<String>,
    pub combat: bool,
    pub tick_rate: u32,
}

/// Result of writing a dedicated save slot.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SaveWriteInfo {
    /// Slot name (`<slot>.gwesave` under `<root>/appdata/saves`).
    pub slot: String,
    /// Full path of the slot file.
    pub path: String,
    /// File size in bytes.
    pub bytes: usize,
    /// Section names written (sorted by the container).
    pub sections: Vec<String>,
    /// Preserved unknown optional sections written back.
    pub unknown_sections: Vec<String>,
    /// `WorldSim` tick at save time.
    pub tick: u64,
    /// Simulated client peers saved.
    pub players: usize,
    /// Items saved (taken or not).
    pub items: usize,
    /// Consistent section capture on the owner thread, milliseconds.
    pub capture_ms: f64,
    /// Queue wait before encoder dispatch, milliseconds.
    pub queue_ms: f64,
    /// Time spent encoding the container (`SaveFile::encode`), milliseconds.
    pub encode_ms: f64,
    /// Time spent verifying, rotating and publishing the file, milliseconds.
    pub write_ms: f64,
}

/// Result of loading a dedicated save (container slot or legacy snapshot path).
#[derive(Clone, Debug)]
pub struct LoadedSave {
    /// Slot name (container slot) or raw path (legacy / explicit path).
    pub slot: String,
    /// Full path of the loaded file.
    pub path: String,
    /// File size in bytes.
    pub bytes: usize,
    /// Section names of the container (empty for a legacy snapshot).
    pub sections: Vec<String>,
    /// Preserved unknown optional sections (written back on the next save).
    pub unknown: Vec<Section>,
    /// Names of the preserved unknown optional sections.
    pub unknown_sections: Vec<String>,
    /// `true` for a legacy `GWESNAP\0` world-only load.
    pub legacy: bool,
    /// Error in the damaged primary when a previous generation was restored.
    pub recovered_from: Option<String>,
    /// Decoded `Meta` payload (`None` for a legacy snapshot).
    pub meta: Option<DedicatedMeta>,
    /// `WorldSim` tick after the world was restored.
    pub tick: u64,
    /// Simulated agents after the world was restored.
    pub agents: usize,
    /// Simulated peers in the `Players` section.
    pub players: usize,
    /// Items in the `Items` section.
    pub items: usize,
    /// Read + container parse time, milliseconds.
    pub read_ms: f64,
    /// Section decode + validation time, milliseconds.
    pub decode_ms: f64,
    /// World restore (`WorldSim::load_snapshot`) time, milliseconds.
    pub apply_world_ms: f64,
    /// Decoded server sections waiting to be applied to the session.
    pub server_sections: Option<DecodedServerSections>,
}

/// Derives the 16-byte save fingerprint of a level identity (`[0..8]` =
/// combined hash, `[8..16]` = FNV-1a over the profile version, the game
/// definitions manifest version/hash, the level name and file hashes).
/// Version 3 includes the manifest (plan 95 N3): saves written with other
/// effective definitions or an older identity version are rejected by the
/// fingerprint check.
pub fn save_fingerprint(identity: &net_app::LevelIdentity) -> [u8; 16] {
    let mut hasher = Fnv1a64::new();
    hasher.update(b"GWESAVE level fingerprint v3");
    hasher.update(&net_app::LEVEL_PROFILE_VERSION.to_le_bytes());
    hasher.update(&identity.manifest_version.to_le_bytes());
    hasher.update(&identity.manifest_hash.to_le_bytes());
    hasher.update(identity.name.as_bytes());
    hasher.update(&identity.configs_hash.to_le_bytes());
    hasher.update(&identity.geom_hash.to_le_bytes());
    hasher.update(&identity.cform_hash.to_le_bytes());
    let mut fingerprint = [0u8; 16];
    fingerprint[..8].copy_from_slice(&identity.combined_hash().to_le_bytes());
    fingerprint[8..].copy_from_slice(&hasher.finish().to_le_bytes());
    fingerprint
}

/// Validates a `--save` slot name (same rules as the app slots).
pub fn validate_save_slot(raw: &str) -> Result<String, String> {
    validate_slot_name(raw).map_err(|error| {
        format!(
            "invalid save slot name '{raw}': {error} (dedicated saves are written to \
             <root>/appdata/saves/<slot>.gwesave; allowed: 1..64 of A-Z a-z 0-9 _ -)"
        )
    })?;
    Ok(raw.to_owned())
}

fn unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

mod meta;
pub use meta::*;

// ---------------------------------------------------------------------------------------------
// Load
// ---------------------------------------------------------------------------------------------

fn has_magic(bytes: &[u8], magic: &[u8; 8]) -> bool {
    bytes.len() >= 8 && &bytes[..8] == magic
}

/// Section policy of a dedicated save: known sections must have the supported payload version,
/// every known section is required, unknown **optional** sections are returned for
/// preservation and an unknown **required** section is refused.
pub fn validate_sections(file: &SaveFile) -> Result<Vec<Section>, String> {
    let mut unknown = Vec::new();
    for section in file.sections() {
        if KNOWN_SECTIONS.contains(&section.name.as_str()) {
            let supported = if section.name == SECTION_WORLD {
                WORLD_SECTION_VERSION
            } else {
                SECTION_VERSION
            };
            if section.version != supported {
                return Err(format!(
                    "section '{}' has payload version {} (supported {supported})",
                    section.name, section.version
                ));
            }
        } else if section.flags & SECTION_FLAG_REQUIRED != 0 {
            return Err(format!(
                "unknown required section '{}' (written by a newer engine?)",
                section.name
            ));
        } else {
            unknown.push(section.clone());
        }
    }
    for name in KNOWN_SECTIONS {
        if file.section(name).is_none() {
            return Err(format!("missing required section '{name}'"));
        }
    }
    Ok(unknown)
}
/// Loads a dedicated save into `sim` and decodes the server sections (not yet applied).
///
/// `raw` is either a slot name (valid `validate_slot_name`, resolved under
/// `<root>/appdata/saves/<slot>.gwesave`) or an explicit path to a `GWESAVE` file or a legacy
/// `GWESNAP\0` snapshot (relative paths resolve under `root`). All validations and decodes run
/// before `sim` is mutated.
pub fn load_save(
    root: &str,
    raw: &str,
    expect: &SaveExpect<'_>,
    sim: &mut WorldSim,
) -> Result<LoadedSave, String> {
    load_generation(root, raw, expect, sim, Instant::now(), None)
}

fn load_generation(
    root: &str,
    raw: &str,
    expect: &SaveExpect<'_>,
    sim: &mut WorldSim,
    read_started: Instant,
    recovery: Option<(gwe_save::slot::PreviousGeneration, String)>,
) -> Result<LoadedSave, String> {
    let mut recovered_from = None;
    let slot_name = if validate_slot_name(raw).is_ok() {
        Some(raw.to_owned())
    } else {
        None
    };
    let (slot, path, bytes) = match &slot_name {
        Some(slot) if recovery.is_some() => {
            let (previous, reason) = recovery.expect("guard checked");
            recovered_from = Some(reason);
            (slot.clone(), previous.path, previous.bytes)
        }
        Some(slot) => {
            let manager = SlotManager::for_appdata_kind(root, gwe_save::slot::SlotKind::Server);
            let path = manager
                .path_for(slot)
                .map_err(|e| format!("save slot '{slot}': {e}"))?;
            let bytes = manager.load_bytes(slot).map_err(|e| match e {
                gwe_save::SlotError::NotFound { .. } => format!(
                    "save slot '{slot}' not found ('{}')",
                    path.display()
                ),
                other => format!("save slot '{slot}': {other}"),
            })?;
            (slot.clone(), path, bytes)
        }
        None => {
            let path = std::path::Path::new(raw);
            let path = if path.is_absolute() {
                path.to_path_buf()
            } else {
                std::path::Path::new(root).join(path)
            };
            let bytes = gwe_save::slot::read_snapshot_file(&path)
                .map_err(|e| format!("cannot read save '{raw}' ('{}'): {e}", path.display()))?;
            (raw.to_owned(), path, bytes)
        }
    };
    let path_text = path.display().to_string();
    let read_ms = read_started.elapsed().as_secs_f64() * 1e3;
    // ---- legacy GWESNAP snapshot: world only ----
    if has_magic(&bytes, LEGACY_SNAPSHOT_MAGIC) {
        if slot_name.is_some() {
            return Err(format!(
                "save slot '{slot}' holds a legacy GWESNAP snapshot, not a GWESAVE container \
                 (pass the file path directly to --load to restore it world-only)"
            ));
        }
        let apply_started = Instant::now();
        sim.load_snapshot(&bytes)
            .map_err(|e| format!("legacy snapshot '{raw}': {e}"))?;
        let apply_world_ms = apply_started.elapsed().as_secs_f64() * 1e3;
        return Ok(LoadedSave {
            slot,
            path: path_text,
            bytes: bytes.len(),
            sections: Vec::new(),
            unknown: Vec::new(),
            unknown_sections: Vec::new(),
            legacy: true,
            recovered_from: None,
            meta: None,
            tick: sim.tick,
            agents: sim.agent_count(),
            players: 0,
            items: 0,
            read_ms,
            decode_ms: 0.0,
            apply_world_ms,
            server_sections: None,
        });
    }
    // ---- GWESAVE container ----
    let decode_started = Instant::now();
    let file = match SaveFile::parse(&bytes) {
        Ok(file) => file,
        Err(error) if slot_name.is_some() && recovered_from.is_none()
            && !matches!(error, gwe_save::SaveError::UnsupportedVersion { .. }) => {
            // Only physical container damage triggers automatic rollback. A
            // profile mismatch or future required section must fail closed.
            drop(bytes);
            let manager = SlotManager::for_appdata_kind(root, gwe_save::slot::SlotKind::Server);
            let previous = manager.previous_generation(&slot).map_err(|why| {
                format!("save '{raw}': {error}, no usable previous generation: {why}")
            })?;
            let age_ms = unix_ms().saturating_sub(previous.metadata.saved_at_ms);
            let reason = format!("{error}, previous tick {}, snapshot age {} ms",
                previous.metadata.tick, age_ms);
            return load_generation(root, raw, expect, sim, read_started, Some((previous, reason.clone())))
                .map_err(|why| format!("save '{raw}': {reason}, recovery refused: {why}"));
        }
        Err(error) => return Err(format!("save '{raw}': {error}")),
    };
    // Plan 67 Q1: refuse a save of the other kind before the level / fingerprint checks, so
    // a client save is reported as such instead of a misleading fingerprint mismatch.
    match gwe_save::slot::classify_save(&file) {
        Some(gwe_save::slot::SlotKind::Server) => {}
        Some(other) => {
            return Err(format!(
                "save '{slot}' ('{}') holds a {} save, not a dedicated server save \
                 (application and server saves use separate slot namespaces)",
                path.display(),
                other.label()
            ));
        }
        None => {
            return Err(format!(
                "save '{slot}' ('{}') is not a dedicated server save (missing the server \
                 Meta/Players/Intents sections)",
                path.display()
            ));
        }
    }
    if file.metadata.level != expect.level {
        return Err(format!(
            "save '{slot}' is for level '{}' (the server runs '{}')",
            file.metadata.level, expect.level
        ));
    }
    if file.metadata.fingerprint != expect.fingerprint {
        return Err(format!(
            "save '{slot}' fingerprint mismatch for level '{}' (level files or the game definitions manifest changed since the save, or the save was written by another identity version)",
            expect.level
        ));
    }
    let unknown = validate_sections(&file)?;
    let unknown_sections: Vec<String> = unknown.iter().map(|s| s.name.clone()).collect();
    let meta = decode_meta(
        file.section_bytes(SECTION_META)
            .ok_or_else(|| "missing required section 'Meta'".to_owned())?,
    )?;
    validate_meta(&meta, expect)?;
    let world = file
        .section_bytes(SECTION_WORLD)
        .ok_or_else(|| "missing required section 'World'".to_owned())?;
    let players = file
        .section_bytes(SECTION_PLAYERS)
        .ok_or_else(|| "missing required section 'Players'".to_owned())?;
    let items = file
        .section_bytes(SECTION_ITEMS)
        .ok_or_else(|| "missing required section 'Items'".to_owned())?;
    let intents = file
        .section_bytes(SECTION_INTENTS)
        .ok_or_else(|| "missing required section 'Intents'".to_owned())?;
    let server_sections = NetSession::decode_server_sections(players, items, intents)
        .map_err(|e| format!("save '{slot}': {e}"))?;
    if meta.players as usize != server_sections.session.players.peers.len() {
        return Err(format!(
            "save '{slot}': meta players {} does not match the Players section ({})",
            meta.players,
            server_sections.session.players.peers.len()
        ));
    }
    if meta.items as usize != server_sections.items.items.len() {
        return Err(format!(
            "save '{slot}': meta items {} does not match the Items section ({})",
            meta.items,
            server_sections.items.items.len()
        ));
    }
    // Plan 67 T3: the container clock, the `Meta` clock and the `World`
    // snapshot clock are one simulation timeline and are compared before the
    // world is applied — tick 0 included. `meta.server_ticks` is the server
    // loop counter (a separate timeline) and is deliberately not compared
    // with `sim_tick`.
    if file.metadata.tick != meta.sim_tick {
        return Err(format!(
            "save '{slot}': container tick {} does not match meta tick {}",
            file.metadata.tick, meta.sim_tick
        ));
    }
    let expected_game_time_ms = meta
        .sim_tick
        .saturating_mul(1000)
        .checked_div(u64::from(meta.tick_rate.max(1)))
        .unwrap_or(0);
    if file.metadata.game_time_ms != expected_game_time_ms {
        return Err(format!(
            "save '{slot}': container game time {} ms does not match meta tick {} at {} Hz ({} ms)",
            file.metadata.game_time_ms, meta.sim_tick, meta.tick_rate, expected_game_time_ms
        ));
    }
    let world_header = gwe_world::snapshot::parse_container(world)
        .map_err(|e| format!("save '{slot}' world section: {e}"))?
        .header;
    if world_header.tick != meta.sim_tick {
        return Err(format!(
            "save '{slot}': world snapshot tick {} does not match meta tick {}",
            world_header.tick, meta.sim_tick
        ));
    }
    if world_header.hz != meta.sim_hz {
        return Err(format!(
            "save '{slot}': world snapshot tick rate {} Hz does not match meta tick rate {} Hz",
            world_header.hz, meta.sim_hz
        ));
    }
    if world_header.agents != meta.agents {
        return Err(format!(
            "save '{slot}': world snapshot agent count {} does not match meta agent count {}",
            world_header.agents, meta.agents
        ));
    }
    if world_header.level != meta.level {
        return Err(format!(
            "save '{slot}': world snapshot level '{}' does not match meta level '{}'",
            world_header.level, meta.level
        ));
    }
    let decode_ms = decode_started.elapsed().as_secs_f64() * 1e3;
    // ---- apply the world last (all checks passed) ----
    let apply_started = Instant::now();
    sim.load_snapshot(world)
        .map_err(|e| format!("save '{slot}' world section: {e}"))?;
    // The snapshot tick was validated against the header before the apply;
    // the loader restores exactly that tick (no error path after mutation).
    debug_assert_eq!(sim.tick, meta.sim_tick, "validated world tick changed on apply");
    let apply_world_ms = apply_started.elapsed().as_secs_f64() * 1e3;
    let sections: Vec<String> = file.sections().iter().map(|s| s.name.clone()).collect();
    Ok(LoadedSave {
        slot,
        path: path_text,
        bytes: bytes.len(),
        sections,
        unknown,
        unknown_sections,
        legacy: false,
        recovered_from,
        meta: Some(meta),
        tick: sim.tick,
        agents: sim.agent_count(),
        players: server_sections.session.players.peers.len(),
        items: server_sections.items.items.len(),
        read_ms,
        decode_ms,
        apply_world_ms,
        server_sections: Some(server_sections),
    })
}

// ---------------------------------------------------------------------------------------------
// Save
// ---------------------------------------------------------------------------------------------

/// Writes the complete dedicated session into the slot `<root>/appdata/saves/<slot>.gwesave`
/// (atomic write through `SlotManager::save`). Unknown optional sections of a previous load
/// are preserved. Returns the write summary (slot, path, bytes, sections, timings).
#[allow(clippy::too_many_arguments)]
pub fn save_save(
    root: &str,
    settings: &ServerSettings,
    level: &str,
    identity: &net_app::LevelIdentity,
    sim: &WorldSim,
    session: &NetSession,
    server_ticks: u64,
    slot_raw: &str,
    unknown: &[Section],
) -> Result<SaveWriteInfo, String> {
    let (file, mut info) = capture_save(settings, level, identity, sim, session, server_ticks, slot_raw, unknown)?;
    let manager = SlotManager::for_appdata_kind(root, gwe_save::slot::SlotKind::Server);
    let started = Instant::now();
    let encoded = manager.encode_for_slot(&info.slot, &file)
        .map_err(|e| format!("encode save '{}': {e}", info.slot))?;
    info.encode_ms = started.elapsed().as_secs_f64() * 1e3;
    let started = Instant::now();
    let written = manager.write_encoded(&encoded)
        .map_err(|e| format!("cannot write save slot '{}': {e}", info.slot))?;
    info.write_ms = started.elapsed().as_secs_f64() * 1e3;
    info.path = written.path.display().to_string();
    info.bytes = written.size as usize;
    Ok(info)
}

/// Capture only sections while the owner has a coherent, completed tick.
/// Encoding the envelope, calculating the CRC and all I/O belong to SlotIo.
pub(super) fn capture_save(
    settings: &ServerSettings,
    level: &str,
    identity: &net_app::LevelIdentity,
    sim: &WorldSim,
    session: &NetSession,
    server_ticks: u64,
    slot_raw: &str,
    unknown: &[Section],
) -> Result<(SaveFile, SaveWriteInfo), String> {
    let _z = gwe_profiler::zone!("server/save/capture");
    let started = Instant::now();
    let slot = validate_save_slot(slot_raw)?;
    let fingerprint = save_fingerprint(identity);
    let world = sim.save_snapshot().map_err(|e| format!("world snapshot: {e}"))?;
    let players = session.encode_players_section()?;
    let items = session.encode_items_section()?;
    let intents = session.encode_intents_section()?;
    // Self-check: the encoded server payloads must decode cleanly (counts + validation).
    let decoded = NetSession::decode_server_sections(&players, &items, &intents)
        .map_err(|e| format!("server sections: {e}"))?;
    let player_count = decoded.session.players.peers.len();
    let item_count = decoded.items.items.len();
    let saved_at_ms = unix_ms();
    let meta = DedicatedMeta {
        kind: SAVE_KIND.to_owned(),
        meta_version: META_VERSION,
        level: level.to_owned(),
        fingerprint,
        protocol_version: gwe_net::PROTOCOL_VERSION,
        sim_tick: sim.tick,
        sim_hz: settings.tick_rate,
        agents: sim.agent_count() as u32,
        server_ticks,
        players: player_count as u32,
        items: item_count as u32,
        tick_rate: settings.tick_rate,
        server_name: settings.name.clone(),
        max_clients: settings.max_clients as u32,
        reconnect_grace_s: settings.reconnect_grace_s,
        snapshot_hz: settings.snapshot_hz,
        interest_radius: settings.interest_radius,
        interest_hysteresis: settings.interest_hysteresis,
        send_budget_kbps: settings.send_budget_kbps,
        near_fraction: settings.near_fraction,
        far_rate_divisor: settings.far_rate_divisor,
        idle_rate_divisor: settings.idle_rate_divisor,
        lan_beacon: settings.lan_beacon,
        lan_port: settings.lan_port,
        alife: sim.alife().is_some(),
        lua_module: sim.lua().map(|lua| lua.module.clone()),
        combat: sim.combat_enabled(),
        saved_at_ms,
        engine_version: env!("CARGO_PKG_VERSION").to_owned(),
    };
    let game_time_ms = sim
        .tick
        .saturating_mul(1000)
        .checked_div(u64::from(settings.tick_rate.max(1)))
        .unwrap_or(0);
    let mut file = SaveFile::new(SaveMetadata {
        slot: slot.clone(),
        display_name: slot.clone(),
        level: level.to_owned(),
        fingerprint,
        tick: sim.tick,
        game_time_ms,
        hours: game_time_ms as f64 / 3_600_000.0,
        saved_at_ms,
        engine_version: env!("CARGO_PKG_VERSION").to_owned(),
    });
    for (name, bytes) in [
        (SECTION_META, encode_meta(&meta).map_err(|e| format!("save '{slot}': {e}"))?),
        (SECTION_WORLD, world),
        (SECTION_PLAYERS, players),
        (SECTION_ITEMS, items),
        (SECTION_INTENTS, intents),
    ] {
        let version = if name == SECTION_WORLD {
            WORLD_SECTION_VERSION
        } else {
            SECTION_VERSION
        };
        file.set_section(Section::new(name, version, bytes).required())
            .map_err(|e| format!("section '{name}': {e}"))?;
    }
    if let Some(cursor)=session.inventory_cursor()? {
        file.set_section(Section::new("TravelInventory",1,cursor)).map_err(|e|e.to_string())?;
    }
    if let Some(data) = session.save_orders()? {
        file.set_section(Section::new("PlayerOrders", 1, data)).map_err(|e|e.to_string())?;
    }
    let mut written_unknown = Vec::new();
    for section in unknown {
        if file.section(&section.name).is_some() {
            continue;
        }
        file.set_section(section.clone())
            .map_err(|e| format!("unknown section '{}': {e}", section.name))?;
        written_unknown.push(section.name.clone());
    }
    let sections = file.sections().iter().map(|s| s.name.clone()).collect();
    Ok((file, SaveWriteInfo {
        slot, sections, unknown_sections: written_unknown, tick: sim.tick,
        players: player_count, items: item_count,
        capture_ms: started.elapsed().as_secs_f64() * 1e3,
        ..Default::default()
    }))
}

/// Compact summary of a loaded save (logged at startup and kept in the summary).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct LoadedSaveInfo {
    /// Slot name (container slot) or raw path (legacy / explicit path).
    pub slot: String,
    /// Full path of the loaded file.
    pub path: String,
    /// File size in bytes.
    pub bytes: usize,
    /// Section names of the container (empty for a legacy snapshot).
    pub sections: Vec<String>,
    /// Preserved unknown optional sections.
    pub unknown_sections: Vec<String>,
    /// `true` for a legacy `GWESNAP\0` world-only load.
    pub legacy: bool,
    /// Error in the damaged primary when a previous generation was restored.
    pub recovered_from: Option<String>,
    /// `WorldSim` tick after the world restore.
    pub tick: u64,
    /// Simulated agents after the world restore.
    pub agents: usize,
    /// Simulated peers restored from the `Players` section.
    pub players: usize,
    /// Peers held for a reconnect after the load.
    pub held_players: usize,
    /// Restored peers dropped as non-resumable.
    pub dropped_players: usize,
    /// Items restored from the `Items` section.
    pub items: usize,
    /// Read + container parse time, milliseconds.
    pub read_ms: f64,
    /// Section decode + validation time, milliseconds.
    pub decode_ms: f64,
    /// World restore time, milliseconds.
    pub apply_world_ms: f64,
    /// Session sections apply time, milliseconds.
    pub apply_session_ms: f64,
}

impl LoadedSave {
    /// Builds the log/summary view of this load.
    pub fn info(&self) -> LoadedSaveInfo {
        LoadedSaveInfo {
            slot: self.slot.clone(),
            path: self.path.clone(),
            bytes: self.bytes,
            sections: self.sections.clone(),
            unknown_sections: self.unknown_sections.clone(),
            legacy: self.legacy,
            recovered_from: self.recovered_from.clone(),
            tick: self.tick,
            agents: self.agents,
            players: self.players,
            held_players: 0,
            dropped_players: 0,
            items: self.items,
            read_ms: self.read_ms,
            decode_ms: self.decode_ms,
            apply_world_ms: self.apply_world_ms,
            apply_session_ms: 0.0,
        }
    }
}

#[cfg(test)]
mod namespace_tests {
    use super::*;
    use gwe_save::{SaveFile, SaveMetadata, Section};

    const REAL_ROOT: &str = r"D:\Games\GlobalWarRust";

    /// Plan 67 Q1: an application save is refused as such (never as a
    /// fingerprint mismatch) from a slot name and from an explicit path.
    #[test]
    fn dedicated_load_refuses_an_application_save_before_fingerprint() {
        let level_cform = std::path::Path::new(REAL_ROOT)
            .join("gamedata")
            .join("levels")
            .join("factory")
            .join("level.cform");
        if !level_cform.is_file() {
            eprintln!("skipping dedicated namespace test: real assets are absent");
            return;
        }
        let root = std::env::temp_dir().join(format!("gwe-ded-namespace-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let saves = root.join("appdata").join("saves");
        std::fs::create_dir_all(&saves).unwrap();
        // A legacy shared-namespace application save named `quick`.
        let mut app = SaveFile::new(SaveMetadata {
            slot: "quick".to_owned(),
            display_name: "quick".to_owned(),
            level: "factory".to_owned(),
            fingerprint: [1u8; 16],
            ..SaveMetadata::default()
        });
        for name in ["Inventory", "Actor", "Player", "Weather/Time"] {
            app.set_section(Section::new(name, 1, Vec::new())).unwrap();
        }
        let app_bytes = app.encode().unwrap();
        let app_path = saves.join("quick.gwesave");
        std::fs::write(&app_path, &app_bytes).unwrap();

        let identity = net_app::level_identity(REAL_ROOT, "factory").expect("level identity");
        let expect = SaveExpect {
            level: "factory",
            fingerprint: save_fingerprint(&identity),
            agents: 2,
            hz: 60,
            alife: false,
            lua_module: None,
            combat: false,
            tick_rate: 60,
        };
        let sim_config = gwe_sim::sim::SimConfig {
            root: REAL_ROOT.to_owned(),
            level: "factory".to_owned(),
            agents: 2,
            no_nav: true,
            ..Default::default()
        };
        let mut sim = WorldSim::new(&sim_config).expect("sim");
        let root_text = root.to_string_lossy().to_string();

        // By slot name: refused by the server slot namespace.
        let err = load_save(&root_text, "quick", &expect, &mut sim)
            .expect_err("an application save in the server namespace must be refused");
        assert!(err.contains("application save"), "{err}");
        assert!(err.contains("not a dedicated server save"), "{err}");
        assert!(!err.contains("fingerprint mismatch"), "{err}");

        // By explicit path: the container kind is checked before the
        // level/fingerprint metadata.
        let path_text = app_path.to_string_lossy().to_string();
        let err = load_save(&root_text, &path_text, &expect, &mut sim)
            .expect_err("an application save by path must be refused");
        assert!(err.contains("application save"), "{err}");
        assert!(!err.contains("fingerprint mismatch"), "{err}");

        // The foreign save is untouched and the world was not mutated.
        assert_eq!(std::fs::read(&app_path).unwrap(), app_bytes);
        assert_eq!(sim.tick, 0);
        let _ = std::fs::remove_dir_all(&root);
    }
}