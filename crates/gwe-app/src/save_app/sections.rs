//! `World/Sim` payload codec and the known/required section tables shared by
//! the app save/load pipeline.

use gwe_save::{Reader, Writer};

use super::{
    SimRuntime, SECTION_ACTOR, SECTION_DIALOGS, SECTION_EQUIPMENT, SECTION_HUD, SECTION_INVENTORY,
    SECTION_ITEMS, SECTION_LUA_META, SECTION_PLAYER, SECTION_PREVIEW, SECTION_TRADE,
    SECTION_WEATHER, SECTION_WORLD, VERSION_ACTOR, VERSION_DIALOGS, VERSION_EQUIPMENT,
    VERSION_HUD, VERSION_INVENTORY, VERSION_ITEMS, VERSION_LUA_META, VERSION_PLAYER,
    VERSION_PREVIEW, VERSION_TRADE, VERSION_WEATHER, VERSION_WORLD,
};
// Note: `SECTION_PREVIEW` is optional (not in `REQUIRED_SECTIONS`).

/// Maximum byte length of a section string field in the app payloads.
pub(super) const MAX_STRING_BYTES: usize = 256;
/// Maximum size of the embedded `WorldSim` snapshot (matches the container
/// section limit).
pub(super) const MAX_WORLD_SNAPSHOT_BYTES: usize = 64 * 1024 * 1024;

/// Known application sections and their payload versions.
pub(super) const KNOWN_SECTIONS: &[(&str, u32)] = &[
    (SECTION_WORLD, VERSION_WORLD),
    (SECTION_PLAYER, VERSION_PLAYER),
    (SECTION_ACTOR, VERSION_ACTOR),
    (SECTION_INVENTORY, VERSION_INVENTORY),
    (SECTION_EQUIPMENT, VERSION_EQUIPMENT),
    (SECTION_TRADE, VERSION_TRADE),
    (SECTION_DIALOGS, VERSION_DIALOGS),
    (SECTION_ITEMS, VERSION_ITEMS),
    (SECTION_HUD, VERSION_HUD),
    (SECTION_WEATHER, VERSION_WEATHER),
    (gwe_save::LUA_SECTION_NAME, gwe_save::LUA_SECTION_VERSION),
    (SECTION_LUA_META, VERSION_LUA_META),
    (SECTION_PREVIEW, VERSION_PREVIEW),
];

/// Sections every 44A save carries (written even when the subsystem is not
/// active in the saving run).
pub(super) const REQUIRED_SECTIONS: &[&str] = &[
    SECTION_PLAYER,
    SECTION_ACTOR,
    SECTION_INVENTORY,
    SECTION_ITEMS,
    SECTION_WEATHER,
    gwe_save::LUA_SECTION_NAME,
];

pub(super) fn find_section<'a>(known: &[&'a gwe_save::Section], name: &str) -> Option<&'a gwe_save::Section> {
    known.iter().copied().find(|section| section.name == name)
}

pub(super) fn read_string(r: &mut Reader<'_>, what: &str, max: usize) -> Result<String, String> {
    Ok(r.str_limited(max, "save string")
        .map_err(|e| format!("{what}: {e}"))?
        .to_owned())
}

// ---- World/Sim payload ----------------------------------------------------

pub(super) fn encode_world(rt: &SimRuntime) -> Result<Vec<u8>, String> {
    let snapshot = rt
        .sim
        .save_snapshot()
        .map_err(|e| format!("World/Sim: cannot encode the simulation snapshot: {e}"))?;
    let mut w = Writer::new();
    w.str(&rt.level);
    w.u32(rt.agents.min(u32::MAX as usize) as u32);
    w.u32(rt.hz);
    w.f32(rt.dt);
    w.u64(rt.ticks());
    w.f64(rt.accumulator());
    w.bytes(&snapshot);
    Ok(w.into_vec())
}

#[derive(Clone, Debug)]
pub(super) struct WorldData {
    pub(super) level: String,
    pub(super) agents: u32,
    pub(super) hz: u32,
    pub(super) dt: f32,
    pub(super) ticks: u64,
    pub(super) accumulator: f64,
    pub(super) snapshot: Vec<u8>,
}

pub(super) fn decode_world(payload: &[u8]) -> Result<WorldData, String> {
    let mut r = Reader::new(payload);
    let level = read_string(&mut r, "World/Sim level", MAX_STRING_BYTES)?;
    if level.is_empty() {
        return Err("World/Sim: empty level name".to_owned());
    }
    let agents = r.u32().map_err(|e| format!("World/Sim agents: {e}"))?;
    let hz = r.u32().map_err(|e| format!("World/Sim hz: {e}"))?;
    let dt = r.f32().map_err(|e| format!("World/Sim dt: {e}"))?;
    let ticks = r.u64().map_err(|e| format!("World/Sim ticks: {e}"))?;
    let accumulator = r.f64().map_err(|e| format!("World/Sim accumulator: {e}"))?;
    let snapshot = r
        .bytes_limited(MAX_WORLD_SNAPSHOT_BYTES, "World/Sim snapshot")
        .map_err(|e| format!("World/Sim snapshot: {e}"))?
        .to_vec();
    if !r.is_empty() {
        return Err(format!(
            "World/Sim: {} trailing byte(s) in the section payload",
            r.remaining()
        ));
    }
    if agents == 0 || hz == 0 || !dt.is_finite() || dt <= 0.0 || !accumulator.is_finite() {
        return Err(format!(
            "World/Sim: invalid configuration agents {agents}, hz {hz}, dt {dt}, accumulator {accumulator}"
        ));
    }
    Ok(WorldData {
        level,
        agents,
        hz,
        dt,
        ticks,
        accumulator,
        snapshot,
    })
}
