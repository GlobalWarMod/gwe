//! Save metadata helpers for the app save/load pipeline: level identity /
//! fingerprint, the [`SaveStore`] (slot directory + preserved unknown
//! sections), `Weather/Time` and `LuaMeta` payload codecs and the slot
//! listing used by the console `saves` command.

use gwe_core::SharedCVars;
use gwe_lua_api::LuaApi;
use gwe_net_session::net_app::{self, Fnv1a64};
use gwe_save::{Reader, Section, SlotInfo, SlotManager, Writer};

use crate::cvars_app;

use super::sections::{read_string, MAX_STRING_BYTES};
use super::WEATHER_CVARS;

/// Maximum Lua module names in `LuaMeta`.
const MAX_LUA_MODULES: usize = 4_096;
/// Maximum weather cvar entries.
const MAX_WEATHER_ENTRIES: usize = 64;

/// Level identity checked by a save: level name + 16-byte fingerprint of the
/// level/asset files (`level.geom`, `level.cform`, `level.ltx`,
/// `system.ltx`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SaveIdentity {
    /// Effective level name.
    pub level: String,
    /// Fingerprint stored in [`gwe_save::SaveMetadata::fingerprint`].
    pub fingerprint: [u8; 16],
}

impl SaveIdentity {
    /// Derives the save identity from the networking [`net_app::LevelIdentity`]
    /// (the same file hashes the handshake validates): two independent 64-bit
    /// FNV-1a hashes over the level name and the three file hashes.
    pub fn from_identity(identity: &net_app::LevelIdentity) -> Self {
        let mut hasher = Fnv1a64::new();
        hasher.update(b"GWESAVE level fingerprint v1");
        hasher.update(identity.name.as_bytes());
        hasher.update(&identity.configs_hash.to_le_bytes());
        hasher.update(&identity.geom_hash.to_le_bytes());
        hasher.update(&identity.cform_hash.to_le_bytes());
        let mut fingerprint = [0u8; 16];
        fingerprint[..8].copy_from_slice(&identity.combined_hash().to_le_bytes());
        fingerprint[8..].copy_from_slice(&hasher.finish().to_le_bytes());
        Self {
            level: identity.name.clone(),
            fingerprint,
        }
    }
}

/// Save directory + level identity + unknown sections preserved across a
/// load/save cycle. One per application run.
pub struct SaveStore {
    root: String,
    level: Option<String>,
    identity: Option<SaveIdentity>,
    unknown: Vec<Section>,
}

impl SaveStore {
    /// Creates a store for `root` with the loaded `level` (`None` when the
    /// run has no real level — saves then fail with a clear error).
    pub fn new(root: &str, level: Option<&str>) -> Self {
        Self {
            root: root.to_owned(),
            level: level.map(str::to_owned),
            identity: None,
            unknown: Vec::new(),
        }
    }

    /// Game root directory.
    #[allow(dead_code)]
    pub fn root(&self) -> &str {
        &self.root
    }

    /// Loaded level name (if any).
    #[allow(dead_code)]
    pub fn level(&self) -> Option<&str> {
        self.level.as_deref()
    }

    /// Slot manager for `<root>/appdata/saves` (`<slot>.gwesave`).
    pub fn slot_manager(&self) -> SlotManager {
        SlotManager::for_appdata(&self.root)
    }

    /// Level identity of the current run (cached; computed from the level
    /// files on first use).
    pub fn identity(&mut self) -> Result<SaveIdentity, String> {
        if let Some(identity) = &self.identity {
            return Ok(identity.clone());
        }
        let level = self
            .level
            .clone()
            .ok_or_else(|| "no loaded level (saves require a real level, not --test-scene)".to_owned())?;
        let identity =
            net_app::level_identity(&self.root, &level).map_err(|e| format!("level identity: {e}"))?;
        let save_identity = SaveIdentity::from_identity(&identity);
        self.identity = Some(save_identity.clone());
        Ok(save_identity)
    }

    /// Unknown sections preserved from the last loaded save.
    pub fn unknown_sections(&self) -> &[Section] {
        &self.unknown
    }

    /// Replaces the preserved unknown sections (after a load).
    pub fn set_unknown_sections(&mut self, sections: Vec<Section>) {
        self.unknown = sections;
    }
}

// ---- Weather/Time payload -------------------------------------------------

pub(super) fn encode_weather(cvars: &SharedCVars) -> Vec<u8> {
    let reg = cvars_app::lock(cvars);
    let mut w = Writer::new();
    let mut count = 0u32;
    let mut w2 = Writer::new();
    for name in WEATHER_CVARS {
        let Some(value) = reg.get(name) else {
            continue;
        };
        w2.str(name);
        w2.str(value);
        count += 1;
    }
    w.u32(count);
    w.raw(w2.as_slice());
    w.into_vec()
}

pub(super) fn decode_weather(payload: &[u8]) -> Result<Vec<(String, String)>, String> {
    let mut r = Reader::new(payload);
    let count = r.u32().map_err(|e| format!("Weather/Time: {e}"))? as usize;
    if count > MAX_WEATHER_ENTRIES {
        return Err(format!(
            "Weather/Time: {count} entries exceed the limit of {MAX_WEATHER_ENTRIES}"
        ));
    }
    let mut pairs: Vec<(String, String)> = Vec::with_capacity(count.min(32));
    for index in 0..count {
        let name = read_string(&mut r, &format!("Weather/Time name {index}"), MAX_STRING_BYTES)?;
        if !WEATHER_CVARS.contains(&name.as_str()) {
            return Err(format!("Weather/Time: unknown cvar '{name}'"));
        }
        if pairs.iter().any(|(existing, _)| *existing == name) {
            return Err(format!("Weather/Time: duplicate cvar '{name}'"));
        }
        let value = read_string(&mut r, &format!("Weather/Time '{name}' value"), 512)?;
        pairs.push((name, value));
    }
    if !r.is_empty() {
        return Err(format!(
            "Weather/Time: {} trailing byte(s) in the section payload",
            r.remaining()
        ));
    }
    Ok(pairs)
}

// ---- LuaMeta payload ------------------------------------------------------

pub(super) fn encode_lua_meta(api: &LuaApi) -> Vec<u8> {
    let mut w = Writer::new();
    match api.module_names() {
        Ok(names) => {
            w.bool(true);
            w.u32(names.len().min(u32::MAX as usize) as u32);
            for name in names {
                w.str(&name);
            }
        }
        Err(_) => w.bool(false),
    }
    w.into_vec()
}

pub(super) fn decode_lua_meta(payload: &[u8]) -> Result<Option<Vec<String>>, String> {
    let mut r = Reader::new(payload);
    let present = r.bool().map_err(|e| format!("LuaMeta: {e}"))?;
    if !present {
        if !r.is_empty() {
            return Err(format!("LuaMeta: {} trailing byte(s)", r.remaining()));
        }
        return Ok(None);
    }
    let count = r.u32().map_err(|e| format!("LuaMeta: {e}"))? as usize;
    if count > MAX_LUA_MODULES {
        return Err(format!(
            "LuaMeta: {count} module names exceed the limit of {MAX_LUA_MODULES}"
        ));
    }
    let mut names = Vec::with_capacity(count.min(32));
    for index in 0..count {
        names.push(read_string(
            &mut r,
            &format!("LuaMeta module {index}"),
            MAX_STRING_BYTES,
        )?);
    }
    if !r.is_empty() {
        return Err(format!("LuaMeta: {} trailing byte(s)", r.remaining()));
    }
    Ok(Some(names))
}

// ---------------------------------------------------------------------------
// Slot listing (console `saves`)
// ---------------------------------------------------------------------------

/// Lists the saves in `<root>/appdata/saves` (`SlotManager::list`), with a
/// clear error for an unreadable directory.
pub fn list_saves(store: &SaveStore) -> Result<Vec<SlotInfo>, String> {
    store
        .slot_manager()
        .list()
        .map_err(|e| format!("saves: {e}"))
}

/// Formats the `saves` console output: one line per slot with size, level,
/// tick, game time, hours, timestamp, engine version or the parse error.
pub fn format_save_list(store: &SaveStore) -> Result<String, String> {
    let manager = store.slot_manager();
    let infos = list_saves(store)?;
    let mut out = format!(
        "saves: {} slot(s) in {}",
        infos.len(),
        manager.dir().display()
    );
    for info in &infos {
        match &info.metadata {
            Some(meta) => {
                out.push_str(&format!(
                    "\n  {} — {} B | level '{}' | tick {} | game {:.1} s | {:.3} h | saved {} ms | engine {}",
                    info.slot,
                    info.size,
                    meta.level,
                    meta.tick,
                    meta.game_time_ms as f64 / 1000.0,
                    meta.hours,
                    meta.saved_at_ms,
                    meta.engine_version
                ));
            }
            None => {
                out.push_str(&format!(
                    "\n  {} — {} B | invalid: {}",
                    info.slot,
                    info.size,
                    info.error
                        .as_deref()
                        .unwrap_or("unknown parse error")
                ));
            }
        }
    }
    Ok(out)
}
