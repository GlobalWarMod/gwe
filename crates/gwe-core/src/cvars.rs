//! CVars: engine configuration variables (plan 40 §1).
//!
//! Instance-based registry ([`CVars::new`]): typed definitions ([`CVarDef`]),
//! values validated on [`CVars::set`], a monotonic [`CVars::revision`] bumped
//! on every real change (subsystems poll it once per frame instead of
//! callbacks) and LTX archive persistence (`[cvars]` / `name = value`).
//!
//! Sources and priority: CLI ([`CVars::set_from_cli`]) > archive file
//! ([`CVars::apply_archive`]) > default ([`CVarDef::default`]). `apply_archive`
//! never overrides a value locked by `set_from_cli`.
//!
//! Shared handle between the application and the Lua API: [`SharedCVars`]
//! (`Arc<Mutex<CVars>>`).

use std::collections::HashMap;
use std::fmt;
use std::path::Path;
use std::sync::{Arc, Mutex, Once};

/// Shared, thread-safe registry handle (`gwe-app` console, renderer, Lua API).
pub type SharedCVars = Arc<Mutex<CVars>>;

/// Value domain of a cvar.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum CVarKind {
    /// Boolean: `1`/`0`, `true`/`false`, `on`/`off`, `yes`/`no` (stored as `1`/`0`).
    Bool,
    /// Integer with an inclusive range.
    Int {
        /// Minimum accepted value.
        min: i32,
        /// Maximum accepted value.
        max: i32,
    },
    /// Finite float with an inclusive range.
    Float {
        /// Minimum accepted value.
        min: f32,
        /// Maximum accepted value.
        max: f32,
    },
    /// Free text: trimmed, at most `max_len` characters.
    Str {
        /// Maximum length in characters.
        max_len: usize,
    },
    /// Free text: trimmed, at most `max_len` UTF-8 bytes (the unit the save
    /// codec uses for length-prefixed string fields, so a value accepted
    /// here always fits a save field of the same byte limit).
    StrBytes {
        /// Maximum length in UTF-8 bytes.
        max_len: usize,
    },
    /// One of the fixed names (case-insensitive input, canonical output).
    Enum(&'static [&'static str]),
}

impl CVarKind {
    /// Short type name (`bool`, `int`, `float`, `string`, `enum`).
    pub fn type_name(&self) -> &'static str {
        match self {
            CVarKind::Bool => "bool",
            CVarKind::Int { .. } => "int",
            CVarKind::Float { .. } => "float",
            CVarKind::Str { .. } | CVarKind::StrBytes { .. } => "string",
            CVarKind::Enum(_) => "enum",
        }
    }

    /// Human-readable expectation used in error messages and `cvars` output,
    /// e.g. `float 0.05..8`, `int 0..23`, `enum (none|reinhard|aces|xray)`.
    pub fn describe(&self) -> String {
        match self {
            CVarKind::Bool => "bool".to_owned(),
            CVarKind::Int { min, max } => format!("int {min}..{max}"),
            CVarKind::Float { min, max } => format!("float {}..{}", fmt_f32(*min), fmt_f32(*max)),
            CVarKind::Str { max_len } => format!("string (max {max_len} chars)"),
            CVarKind::StrBytes { max_len } => format!("string (max {max_len} bytes)"),
            CVarKind::Enum(values) => format!("enum ({})", values.join("|")),
        }
    }

    /// Parses and canonicalizes `raw`, or returns `None` when it is invalid
    /// for this kind (range, NaN/inf, unknown enum name, too long string).
    pub fn parse(&self, raw: &str) -> Option<String> {
        let text = raw.trim();
        match self {
            CVarKind::Bool => match text.to_ascii_lowercase().as_str() {
                "1" | "true" | "on" | "yes" => Some("1".to_owned()),
                "0" | "false" | "off" | "no" => Some("0".to_owned()),
                _ => None,
            },
            CVarKind::Int { min, max } => {
                let value: i32 = text.parse().ok()?;
                (*min..=*max).contains(&value).then(|| value.to_string())
            }
            CVarKind::Float { min, max } => {
                let value: f32 = text.parse().ok()?;
                if !value.is_finite() || value < *min || value > *max {
                    return None;
                }
                Some(fmt_f32(value))
            }
            CVarKind::Str { max_len } => {
                (text.chars().count() <= *max_len).then(|| text.to_owned())
            }
            CVarKind::StrBytes { max_len } => (text.len() <= *max_len).then(|| text.to_owned()),
            CVarKind::Enum(values) => {
                let lower = text.to_ascii_lowercase();
                values
                    .iter()
                    .find(|name| name.eq_ignore_ascii_case(&lower))
                    .map(|name| (*name).to_owned())
            }
        }
    }

    /// Fallback value used when a registered default is itself invalid.
    fn fallback(&self) -> String {
        match self {
            CVarKind::Bool => "0".to_owned(),
            CVarKind::Int { min, .. } => (*min).to_string(),
            CVarKind::Float { min, .. } => fmt_f32(*min),
            CVarKind::Str { .. } | CVarKind::StrBytes { .. } => String::new(),
            CVarKind::Enum(values) => values.first().copied().unwrap_or("").to_owned(),
        }
    }
}

fn fmt_f32(value: f32) -> String {
    let value = if value == 0.0 { 0.0 } else { value };
    value.to_string()
}

/// Cvar behaviour flags.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CVarFlags {
    /// Written to `appdata/gwe_settings.ltx` (`[cvars]`).
    pub archive: bool,
    /// Server-side / cheating value (clients do not change it remotely).
    pub cheat: bool,
    /// Safe to change while the world is running.
    pub runtime: bool,
    /// Hidden from the default `cvars` listing.
    pub hidden: bool,
}

impl CVarFlags {
    /// All flags false except `runtime`.
    pub const fn new() -> Self {
        Self {
            archive: false,
            cheat: false,
            runtime: true,
            hidden: false,
        }
    }

    /// Marks the cvar as archived.
    pub const fn archive(mut self) -> Self {
        self.archive = true;
        self
    }

    /// Marks the cvar as cheat.
    pub const fn cheat(mut self) -> Self {
        self.cheat = true;
        self
    }

    /// Marks the cvar as not changeable at runtime.
    pub const fn no_runtime(mut self) -> Self {
        self.runtime = false;
        self
    }

    /// Marks the cvar as hidden.
    pub const fn hidden(mut self) -> Self {
        self.hidden = true;
        self
    }
}

/// Static definition of one cvar.
#[derive(Clone, Debug)]
pub struct CVarDef {
    /// Unique name (`r_*`, `g_*`, `in_*`, `snd_*`, `net_*`, `con_*`, ...).
    pub name: &'static str,
    /// Default value as text (parsed and canonicalized on registration).
    pub default: &'static str,
    /// Value domain.
    pub kind: CVarKind,
    /// One-line help.
    pub help: &'static str,
    /// Behaviour flags.
    pub flags: CVarFlags,
}

impl CVarDef {
    /// Definition with the default flags (`runtime`, not archived).
    pub fn new(
        name: &'static str,
        default: &'static str,
        kind: CVarKind,
        help: &'static str,
    ) -> Self {
        Self {
            name,
            default,
            kind,
            help,
            flags: CVarFlags::new(),
        }
    }

    /// Replaces the flags.
    pub fn flags(mut self, flags: CVarFlags) -> Self {
        self.flags = flags;
        self
    }
}

/// Outcome of a mutation: `changed == false` when the canonical value was
/// already equal to the requested one (no revision bump).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SetOutcome {
    /// The stored value changed.
    pub changed: bool,
}

/// Validation / lookup error of a cvar operation.
#[derive(Clone, Debug, PartialEq)]
pub enum CVarError {
    /// No cvar with this name is registered.
    Unknown(String),
    /// The value does not parse or is out of range.
    BadValue {
        /// Cvar name.
        name: String,
        /// Rejected value text.
        value: String,
        /// Expected domain (`kind.describe()`).
        expected: String,
    },
    /// `toggle` on a cvar that is not a bool.
    NotBool {
        /// Cvar name.
        name: String,
        /// Actual domain of the cvar.
        expected: String,
    },
}

impl fmt::Display for CVarError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CVarError::Unknown(name) => write!(f, "unknown cvar '{name}'"),
            CVarError::BadValue {
                name,
                value,
                expected,
            } => write!(
                f,
                "bad value for {name} (expected {expected}): '{value}'"
            ),
            CVarError::NotBool { name, expected } => {
                write!(f, "cvar '{name}' is not a bool (expected {expected})")
            }
        }
    }
}

impl std::error::Error for CVarError {}

/// One row of [`CVars::list`] / `gwe.cvars.list`.
#[derive(Clone, Debug, PartialEq)]
pub struct CVarRow {
    /// Cvar name.
    pub name: String,
    /// Current value text.
    pub value: String,
    /// Default value text.
    pub default: String,
    /// Kind and range (`kind.describe()`).
    pub kind: String,
    /// Help text.
    pub help: String,
    /// Behaviour flags.
    pub flags: CVarFlags,
}

/// Snapshot of every cvar value (for rollback / diagnostics).
#[derive(Clone, Debug, PartialEq)]
pub struct CVarsSnapshot {
    entries: Vec<(String, String)>,
}

#[derive(Clone, Debug)]
struct Entry {
    def: CVarDef,
    default: String,
    value: String,
    cli_locked: bool,
    /// Retired settings accept validated writes but always read as the default.
    retirement_notice: Option<&'static Once>,
}

/// Registry of configuration variables.
#[derive(Clone, Debug, Default)]
pub struct CVars {
    entries: Vec<Entry>,
    index: HashMap<String, usize>,
    revision: u64,
}

impl CVars {
    /// Empty registry (call [`register_engine_cvars`] for the built-in set).
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers `def`. Returns `false` when the name already exists (the
    /// existing definition is kept untouched).
    pub fn register(&mut self, def: CVarDef) -> bool {
        self.register_entry(def, None)
    }

    fn register_entry(&mut self, def: CVarDef, retirement_notice: Option<&'static Once>) -> bool {
        if self.index.contains_key(def.name) {
            return false;
        }
        let default = match def.kind.parse(def.default) {
            Some(value) => value,
            None => {
                debug_assert!(false, "invalid default for cvar '{}': '{}'", def.name, def.default);
                def.kind.fallback()
            }
        };
        let idx = self.entries.len();
        self.index.insert(def.name.to_owned(), idx);
        self.entries.push(Entry {
            def,
            default: default.clone(),
            value: default,
            cli_locked: false,
            retirement_notice,
        });
        true
    }

    /// Whether `name` is registered.
    pub fn contains(&self, name: &str) -> bool {
        self.index.contains_key(name.trim())
    }

    fn entry(&self, name: &str) -> Option<&Entry> {
        let key = name.trim();
        self.index.get(key).map(|&i| &self.entries[i])
    }

    /// Current value text of `name`.
    pub fn get(&self, name: &str) -> Option<&str> {
        self.entry(name).map(|e| e.value.as_str())
    }

    /// Boolean value (`"1"` = true, `"0"` = false); `None` when unknown or not a bool.
    pub fn get_bool(&self, name: &str) -> Option<bool> {
        let entry = self.entry(name)?;
        match entry.def.kind {
            CVarKind::Bool => Some(entry.value == "1"),
            _ => None,
        }
    }

    /// Integer value; `None` when unknown or not an int.
    pub fn get_i32(&self, name: &str) -> Option<i32> {
        let entry = self.entry(name)?;
        match entry.def.kind {
            CVarKind::Int { .. } => entry.value.parse().ok(),
            _ => None,
        }
    }

    /// Float value; `None` when unknown or not a float.
    pub fn get_f32(&self, name: &str) -> Option<f32> {
        let entry = self.entry(name)?;
        match entry.def.kind {
            CVarKind::Float { .. } => entry.value.parse().ok(),
            _ => None,
        }
    }

    /// Enum value (canonical name); `None` when unknown or not an enum.
    pub fn get_enum(&self, name: &str) -> Option<&str> {
        let entry = self.entry(name)?;
        match entry.def.kind {
            CVarKind::Enum(_) => Some(entry.value.as_str()),
            _ => None,
        }
    }

    /// Definition of `name`.
    pub fn def(&self, name: &str) -> Option<&CVarDef> {
        self.entry(name).map(|e| &e.def)
    }

    /// Whether the current value differs from the default.
    pub fn is_modified(&self, name: &str) -> bool {
        match self.entry(name) {
            Some(entry) => entry.value != entry.default,
            None => false,
        }
    }

    /// Whether `name` was locked by [`CVars::set_from_cli`] (an archive file
    /// does not override it, and the app knows the value came from the CLI).
    pub fn is_cli_locked(&self, name: &str) -> bool {
        self.entry(name).map_or(false, |entry| entry.cli_locked)
    }

    /// Sets `name` to `value` (validated and canonicalized).
    pub fn set(&mut self, name: &str, value: &str) -> Result<SetOutcome, CVarError> {
        let key = name.trim();
        let Some(&idx) = self.index.get(key) else {
            return Err(CVarError::Unknown(key.to_owned()));
        };
        let entry = &mut self.entries[idx];
        let Some(parsed) = entry.def.kind.parse(value) else {
            return Err(CVarError::BadValue {
                name: key.to_owned(),
                value: value.trim().to_owned(),
                expected: entry.def.kind.describe(),
            });
        };
        if let Some(notice) = entry.retirement_notice {
            notice.call_once(|| log::warn!("cvars: {key}: {}", entry.def.help));
            return Ok(SetOutcome { changed: false });
        }
        let changed = parsed != entry.value;
        entry.value = parsed;
        if changed {
            self.revision = self.revision.wrapping_add(1);
        }
        Ok(SetOutcome { changed })
    }

    /// Sets `name` from a CLI flag and locks it against `apply_archive`
    /// (priority CLI > file > default).
    pub fn set_from_cli(&mut self, name: &str, value: &str) -> Result<SetOutcome, CVarError> {
        let outcome = self.set(name, value)?;
        if let Some(&idx) = self.index.get(name.trim()) {
            self.entries[idx].cli_locked = true;
        }
        Ok(outcome)
    }

    /// Flips a bool cvar (`1` <-> `0`).
    pub fn toggle(&mut self, name: &str) -> Result<SetOutcome, CVarError> {
        let key = name.trim();
        let Some(&idx) = self.index.get(key) else {
            return Err(CVarError::Unknown(key.to_owned()));
        };
        let entry = &self.entries[idx];
        if entry.def.kind != CVarKind::Bool {
            return Err(CVarError::NotBool {
                name: key.to_owned(),
                expected: entry.def.kind.describe(),
            });
        }
        self.set(key, if entry.value == "1" { "0" } else { "1" })
    }

    /// Restores the default of one cvar (also clears the CLI lock).
    pub fn reset(&mut self, name: &str) -> Result<SetOutcome, CVarError> {
        let key = name.trim();
        let Some(&idx) = self.index.get(key) else {
            return Err(CVarError::Unknown(key.to_owned()));
        };
        let entry = &mut self.entries[idx];
        let changed = entry.value != entry.default;
        entry.value = entry.default.clone();
        entry.cli_locked = false;
        if changed {
            self.revision = self.revision.wrapping_add(1);
        }
        Ok(SetOutcome { changed })
    }

    /// Restores every cvar to its default; returns how many values changed.
    pub fn reset_all(&mut self) -> usize {
        let mut changed = 0;
        for entry in &mut self.entries {
            entry.cli_locked = false;
            if entry.value != entry.default {
                entry.value = entry.default.clone();
                changed += 1;
            }
        }
        if changed > 0 {
            self.revision = self.revision.wrapping_add(1);
        }
        changed
    }

    /// Values revision: bumped on every real value change.
    pub fn revision(&self) -> u64 {
        self.revision
    }

    /// Number of registered cvars.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// No cvars registered.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Registered names in registration order.
    pub fn names(&self) -> Vec<&str> {
        self.entries.iter().map(|e| e.def.name).collect()
    }

    /// Rows matching `filter` (case-insensitive substring of the name; `None`
    /// or empty = every non-hidden cvar). Hidden cvars are listed only when a
    /// filter matches them.
    pub fn list(&self, filter: Option<&str>) -> Vec<CVarRow> {
        let needle = filter.map(str::trim).filter(|f| !f.is_empty());
        let needle_lower = needle.map(str::to_ascii_lowercase);
        self.entries
            .iter()
            .filter(|entry| {
                let name = entry.def.name.to_ascii_lowercase();
                match &needle_lower {
                    Some(needle) => name.contains(needle.as_str()),
                    None => !entry.def.flags.hidden,
                }
            })
            .map(|entry| CVarRow {
                name: entry.def.name.to_owned(),
                value: entry.value.clone(),
                default: entry.default.clone(),
                kind: entry.def.kind.describe(),
                help: entry.def.help.to_owned(),
                flags: entry.def.flags,
            })
            .collect()
    }

    /// Snapshot of all values.
    pub fn snapshot(&self) -> CVarsSnapshot {
        CVarsSnapshot {
            entries: self
                .entries
                .iter()
                .map(|e| (e.def.name.to_owned(), e.value.clone()))
                .collect(),
        }
    }

    /// Restores values from a snapshot (unknown names ignored); returns
    /// whether any value changed.
    pub fn restore(&mut self, snapshot: &CVarsSnapshot) -> bool {
        let mut changed = false;
        for (name, value) in &snapshot.entries {
            if self.get(name) == Some(value.as_str()) {
                continue;
            }
            if let Ok(outcome) = self.set(name, value) {
                changed |= outcome.changed;
            }
        }
        changed
    }

    /// LTX archive text (`[cvars]`, `name = value`) of the archive-flagged
    /// cvars whose value differs from the default, sorted by name.
    pub fn archive_text(&self) -> String {
        let mut rows: Vec<(&str, &str)> = self
            .entries
            .iter()
            .filter(|e| e.def.flags.archive && e.value != e.default)
            .map(|e| (e.def.name, e.value.as_str()))
            .collect();
        rows.sort_by_key(|(name, _)| *name);
        let mut out = String::from("; GWE settings (written by the console `save` command)\n[cvars]\n");
        for (name, value) in rows {
            out.push_str(&format!("{name} = {value}\n"));
        }
        out
    }

    /// Applies an LTX archive text (`[cvars]` section, `name = value`,
    /// tolerance: `;` and `//` comments, other sections ignored, unknown
    /// names / bad values reported as warnings and skipped, CLI-locked cvars
    /// not overridden). Returns the warnings.
    pub fn apply_archive(&mut self, text: &str) -> Vec<String> {
        let mut warnings = Vec::new();
        let mut section = String::new();
        for (lineno, raw) in text.lines().enumerate() {
            let line = raw.trim();
            if line.is_empty() || line.starts_with(';') || line.starts_with("//") {
                continue;
            }
            if line.starts_with('[') && line.ends_with(']') {
                section = line[1..line.len() - 1].trim().to_ascii_lowercase();
                continue;
            }
            if !section.is_empty() && section != "cvars" {
                continue;
            }
            let Some((name, value)) = line.split_once('=') else {
                warnings.push(format!("archive line {}: expected `name = value`", lineno + 1));
                continue;
            };
            let name = name.trim();
            let value = value.trim();
            if !self.contains(name) {
                warnings.push(format!("unknown cvar '{name}' in archive (line {})", lineno + 1));
                continue;
            }
            let Some(&idx) = self.index.get(name) else {
                continue;
            };
            if self.entries[idx].cli_locked {
                continue;
            }
            if let Err(error) = self.set(name, value) {
                warnings.push(format!("archive line {}: {error}", lineno + 1));
            }
        }
        warnings
    }

    /// Writes [`CVars::archive_text`] to `path` (creates parent directories).
    pub fn save_archive(&self, path: &Path) -> std::io::Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(path, self.archive_text())
    }

    /// Loads an archive file into the registry (never overrides CLI-locked
    /// cvars). A missing file is not an error. Returns warnings.
    pub fn load_archive(&mut self, path: &Path) -> Vec<String> {
        match std::fs::read_to_string(path) {
            Ok(text) => self.apply_archive(&text),
            Err(_) => Vec::new(),
        }
    }
}

/// Registers the built-in engine cvars (render, sim/game, input, sound, net,
/// console). User-facing settings carry the `archive` flag.
pub fn register_engine_cvars(cvars: &mut CVars) {
    use CVarFlags as F;
    use CVarKind::*;
    let arch = F::new().archive();
    let defs: &[(&str, &str, CVarKind, &str, F)] = &[
        // ---- render ---------------------------------------------------
        ("r_deferred", "0", Bool, "Deferred-lite pipeline (GBuffer lighting)", arch),
        ("r_gtao", "0", Bool, "Horizon AO instead of r_contact_ao (primary deferred view)", arch),
        ("r_contact_ao", "0", Bool, "Short-range ambient occlusion (primary deferred view)", arch),
        ("r_contact_shadows", "0", Bool, "Short-range sun shadows (primary deferred view)", arch),
        ("g_body_cut_caps", "0", Bool, "Close supported first-person body cuts (requires restart)", arch.no_runtime()),
        ("g_hud_grip_lock", "0", Bool, "Stabilize the support hand on the HUD weapon during locomotion", arch),
        ("g_hud_laser_zero", "0", Bool, "Align the cosmetic HUD laser with the sight during ADS", arch),
        ("g_3d_scopes", "1", Bool, "Switch supported sights between camera textures and 2D masks", arch),
        ("r_local_bounce", "0", Bool, "Local diffuse bounce on skinned models (primary deferred view)", arch),
        ("r_shadows", "0", Bool, "Cascaded shadow maps", arch),
        ("r_shadow_res", "2048", Int { min: 256, max: 8192 }, "Shadow map resolution per cascade", arch),
        ("r_tonemap", "none", Enum(&["none", "reinhard", "aces", "xray"]), "Tone mapping curve", arch),
        ("r_exposure", "1.0", Float { min: 0.05, max: 8.0 }, "Exposure multiplier", arch),
        ("r_backend", "auto", Enum(&["auto", "vulkan", "dx12"]), "Graphics backend (requires restart)", arch.no_runtime()),
        ("r_vsync", "1", Bool, "Vertical sync", arch),
        ("r_fps_cap", "0", Int { min: 0, max: 1000 }, "Frame rate cap in FPS (0 = unlimited)", arch),
        ("r_window_mode", "windowed", Enum(&["windowed", "borderless", "fullscreen"]), "Window mode: windowed | borderless fullscreen | exclusive fullscreen", arch),
        ("r_resolution", "1280x720", Str { max_len: 16 }, "Window resolution WIDTHxHEIGHT (e.g. 1920x1080); startup sets render size, runtime resizes the window", arch),
        ("r_water", "1", Bool, "Water shader branch", arch),
        ("r_water_ssr", "0", Bool, "Screen-space reflections on high water (primary HDR deferred view)", arch),
        ("r_clouds", "1", Bool, "Cloud layer", arch),
        ("r_cloud_shadow", "1", Bool, "Cloud shadow on the ground", arch),
        ("r_cloud_density", "1.0", Float { min: 0.0, max: 4.0 }, "Cloud density multiplier", arch),
        ("r_cloud_opacity", "1.0", Float { min: 0.0, max: 1.0 }, "Cloud opacity multiplier", arch),
        ("r_rain", "1", Bool, "Rain streaks", arch),
        ("r_sky", "1", Bool, "Procedural sky pass", arch),
        ("r_pbr", "1", Bool, "PBR-lite materials (bump + specular)", arch),
        ("r_hdr", "1", Bool, "HDR pipeline with tone mapping", arch),
        ("r_view_far", "250.0", Float { min: 10.0, max: 5000.0 }, "Far plane of view cameras (m)", arch),
        ("r_cull", "1", Bool, "Frustum / far culling", arch),
        ("r_statics", "1", Bool, "Spawn static level objects", arch),
        ("r_fixed_time", "-1.0", Float { min: -1.0, max: 100000.0 }, "Frozen animation time in seconds (-1 = off)", arch),
        ("r_weather", "", Str { max_len: 64 }, "Weather file name (weathers/<name>.ltx)", arch),
        ("r_weather_hour", "12", Int { min: 0, max: 23 }, "Weather hour section (0..23)", arch),
        ("r_weather_fx", "low", Enum(&["low", "high"]), "Weather effects v2 (lightning + flares, --weather-fx)", arch),
        ("r_lightning", "1", Bool, "Lightning bolts + sky/fog flash (--weather-fx high)", arch),
        ("r_flares", "1", Bool, "Sun / moon lens flares (--weather-fx high)", arch),
        ("r_shader_cache", "1", Bool, "Shader cache enabled", arch),
        ("r_shader_dir", "", Str { max_len: 260 }, "Shader directory override", arch),
        ("r_sync_shaders", "0", Bool, "Sync shaders from the game root", arch),
        // ---- sim / game ------------------------------------------------
        ("g_sim_agents", "200", Int { min: 0, max: 100000 }, "Number of simulated agents", arch),
        ("g_fixed_time", "0", Bool, "Freeze the simulation clock", arch),
        // ---- input -----------------------------------------------------
        ("in_sensitivity", "1.0", Float { min: 0.05, max: 20.0 }, "Mouse sensitivity multiplier", arch),
        // ---- sound -----------------------------------------------------
        ("snd_enabled", "1", Bool, "Sound enabled", arch),
        ("snd_volume", "1.0", Float { min: 0.0, max: 2.0 }, "Master volume", arch),
        // ---- net -------------------------------------------------------
        ("net_port", "27015", Int { min: 1, max: 65535 }, "UDP port", arch),
        ("net_max_clients", "8", Int { min: 1, max: 64 }, "Maximum connected clients", arch),
        // ---- console ---------------------------------------------------
        ("con_open", "0", Bool, "Open the console on start", arch),
        ("con_height", "0.4", Float { min: 0.15, max: 0.9 }, "Console panel height (fraction of the screen)", arch),
        ("con_font_scale", "1.0", Float { min: 0.5, max: 3.0 }, "Console font scale", arch),
        // ---- render: shadows / water / clouds (wave 26 wiring) ----------
        ("r_shadow_cascades", "2", Int { min: 1, max: 4 }, "Shadow cascades", arch),
        ("r_shadow_distance", "120.0", Float { min: 1.0, max: 5000.0 }, "Furthest shadow distance (m)", arch),
        ("r_shadow_pcf", "1", Int { min: 0, max: 2 }, "Shadow PCF kernel radius (0 = 1x1, 1 = 3x3, 2 = 5x5)", arch),
        ("r_water_mode", "xray", Enum(&["xray", "high"]), "Water shader branch", arch),
        ("r_clouds_mode", "auto", Enum(&["auto", "off", "legacy", "cirrus", "altocumulus", "cumulus", "mixed", "stratus", "nimbus", "storm", "rts", "cinematic"]), "Cloud system mode", arch),
        ("r_cloud_speed", "1.0", Float { min: 0.0, max: 8.0 }, "Cloud drift / evolution speed multiplier", arch),
        ("r_cloud_scale", "1.0", Float { min: 0.05, max: 20.0 }, "Cloud form scale multiplier", arch),
        ("r_cloud_shadow_strength", "1.0", Float { min: 0.0, max: 1.0 }, "Ground cloud shadow strength", arch),
        ("r_clouds_quality", "high", Enum(&["low", "high"]), "Cloud sampling quality", arch),
        // ---- cutaway occlusion (plan 39) --------------------------------
        ("cutaway", "0", Bool, "Cutaway occlusion: hide / dither roofs above selected entities (plan 39)", arch),
        ("cutaway_mode", "dither", Enum(&["dither", "hide"]), "Cutaway display mode: dither (screen-door) | hide", arch),
        ("cutaway_alpha", "0.75", Float { min: 0.0, max: 1.0 }, "Cutaway dither share of discarded pixels inside a cut", arch),
        ("cutaway_radius", "1.5", Float { min: 0.05, max: 256.0 }, "Cutaway cut sphere radius (m)", arch),
        ("cutaway_rays", "both", Enum(&["up", "camera", "both"]), "Cutaway rays: up (roof above) | camera | both", arch),
        ("cutaway_recast_ms", "50", Int { min: 0, max: 10000 }, "Cutaway recast interval (ms; 0 = every frame)", arch),
        ("cutaway_extra_probes", "0", Bool, "Probe cutaway shoulders and protect nearby inclined support", arch),
        ("cutaway_cut_shadows", "0", Bool, "Apply hide-mode cuts to primary-view world shadow maps", arch),
        ("cutaway_max_height", "60.0", Float { min: 0.1, max: 1000.0 }, "Cutaway upward ray length (m)", arch),
        ("cutaway_max_targets", "8", Int { min: 0, max: 8 }, "Cutaway max selected targets (ray-cast targets)", arch),
        ("cutaway_max_points", "32", Int { min: 0, max: 32 }, "Cutaway max cut points per frame", arch),
        ("cutaway_all_npcs", "0", Bool, "Cutaway targets: also all live NPCs / sim agents nearest to the camera", arch),
        // ---- render: details --------------------------------------------
        ("r_details", "1", Bool, "Detail objects (X-Ray level.details grass / clutter)", arch),
        ("r_detail_trample", "1", Bool, "Bend detail grass under players and actors", arch),
        ("r_detail_radius", "30.0", Float { min: 5.0, max: 60.0 }, "Detail radius / fade distance (m)", arch),
        ("r_detail_density", "0.6", Float { min: 0.1, max: 0.99 }, "Detail decompression density (r__detail_density)", arch),
        ("r_detail_scale", "1.0", Float { min: 0.2, max: 4.0 }, "Detail instance scale multiplier", arch),
        ("r_detail_height", "1.0", Float { min: 0.01, max: 16.0 }, "Detail decompression height (r__detail_height)", arch),
        ("r_cull_budget", "2", Int { min: 0, max: 1000 }, "Draw-range budget factor of the culler (0 = exact)", arch),
        ("r_cull_stats", "0", Bool, "Per-view cull split statistics", CVarFlags::new()),
        ("r_draw_colliders", "0", Bool, "Append the level.cform collider trimesh (debug)", CVarFlags::new()),
        // ---- render: diagnostics / startup modes -----------------------
        ("r_showfps", "0", Int { min: 0, max: 3 }, "Statistics overlay: 0 off, 1 compact, 2 detailed, 3 full", arch),
        ("r_profile", "off", Enum(&["off", "metrics", "tracy", "all"]), "Profiler mode", CVarFlags::new().no_runtime()),
        ("r_preset", "", Str { max_len: 64 }, "X-Ray render preset name (rspec_<name>.ltx); startup only", CVarFlags::new().no_runtime()),
        ("r_rspec", "", Str { max_len: 260 }, "Explicit render spec / preset file; startup only", CVarFlags::new().no_runtime()),
        // ---- sim / game -------------------------------------------------
        ("g_play", "0", Bool, "First-person play mode (--play); startup only", CVarFlags::new().no_runtime()),
        ("g_sim", "0", Bool, "World simulation (--sim); startup only", arch.no_runtime()),
        ("g_sim_render", "64", Int { min: 0, max: 100000 }, "Max simulated agents rendered as skinned NPCs", arch.no_runtime()),
        ("g_sim_distance", "100.0", Float { min: 0.0, max: 5000.0 }, "Culling distance of simulated agents (m)", arch.no_runtime()),
        ("g_sim_combat", "0", Bool, "Real combat in the world simulation", arch.no_runtime()),
        ("g_npcs", "6", Int { min: 0, max: 100000 }, "Decorative skinned NPC ring size (0 = none)", arch.no_runtime()),
        ("g_test_scene", "0", Bool, "Render the procedural cube test scene (no assets); startup only", CVarFlags::new().no_runtime()),
        // ---- UI / dialog --------------------------------------------------
        ("ui_xray", "", Str { max_len: 64 }, "Legacy XML UI screen (--ui); startup only", CVarFlags::new().no_runtime()),
        ("ui_lua", "", Str { max_len: 64 }, "Lua UI module (--ui-lua); startup only", CVarFlags::new().no_runtime()),
        ("ui_lua_screen", "", Str { max_len: 64 }, "Lua UI screen to present (--ui-screen)", CVarFlags::new().no_runtime()),
        ("ui_lang", "rus", Enum(&["rus", "eng"]), "UI localization language", arch.no_runtime()),
        ("ui_hud", "0", Bool, "Attach the Rust HUD + inventory overlay (--ui-hud)", CVarFlags::new().no_runtime()),
        ("ui_hud_inventory", "0", Bool, "Start with the HUD inventory panel open", CVarFlags::new().no_runtime()),
    ];
    for (name, default, kind, help, flags) in defs {
        cvars.register(CVarDef::new(name, default, *kind, help).flags(*flags));
    }
    // A single notice per process, shared by profile, CLI, console and Lua.
    static PORTAL_NOTICE: Once = Once::new();
    cvars.register_entry(
        CVarDef::new(
            "r_portal_cull",
            "0",
            Bool,
            "Portal culling was removed. Legacy values are ignored and always read as 0.",
        ),
        Some(&PORTAL_NOTICE),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    fn registry() -> CVars {
        let mut c = CVars::new();
        register_engine_cvars(&mut c);
        c
    }

    #[test]
    fn builtins_are_registered_and_typed() {
        let c = registry();
        assert!(c.contains("r_exposure"));
        assert!(c.contains("r_deferred"));
        assert!(c.contains("net_port"));
        assert!(c.contains("con_height"));
        assert!(!c.contains("nope"));
        assert_eq!(c.get("r_exposure"), Some("1"));
        assert_eq!(c.get_f32("r_exposure"), Some(1.0));
        assert_eq!(c.get_bool("r_deferred"), Some(false));
        assert_eq!(c.get_i32("r_shadow_res"), Some(2048));
        assert_eq!(c.get_enum("r_tonemap"), Some("none"));
        assert_eq!(c.get_bool("r_exposure"), None, "wrong accessor kind");
        assert_eq!(c.get_f32("r_deferred"), None);
        // Re-registering the same name keeps the original definition.
        let mut c = registry();
        let before = c.len();
        assert!(!c.register(CVarDef::new("r_deferred", "1", CVarKind::Bool, "dup")));
        assert_eq!(c.len(), before);
        assert_eq!(c.get_bool("r_deferred"), Some(false));
    }

    #[test]
    fn retired_portal_setting_stays_off_without_invalidating_runtime_state() {
        let mut c = registry();
        let initial = c.revision();
        assert_eq!(c.get_bool("r_portal_cull"), Some(false));
        for value in ["1", "off", "on", "0"] {
            assert!(!c.set("r_portal_cull", value).unwrap().changed);
            assert_eq!(c.get("r_portal_cull"), Some("0"));
        }
        assert!(!c.toggle("r_portal_cull").unwrap().changed);
        assert!(c.set("r_portal_cull", "invalid").is_err());
        assert_eq!(c.revision(), initial);
        assert!(!c.archive_text().contains("r_portal_cull"));
    }

    #[test]
    fn render_backend_is_an_archived_startup_enum() {
        let mut c = registry();
        assert_eq!(c.get_enum("r_backend"), Some("auto"));
        let flags = c.list(Some("r_backend"))[0].flags;
        assert!(flags.archive && !flags.runtime);
        c.set("r_backend", "DX12").unwrap();
        assert!(c.archive_text().contains("r_backend = dx12"));
        assert!(c.set("r_backend", "dx11").is_err());
        assert_eq!(c.get_enum("r_backend"), Some("dx12"));
        c.set_from_cli("r_backend", "vulkan").unwrap();
        c.apply_archive("[cvars]\nr_backend = dx12\n");
        assert_eq!(c.get_enum("r_backend"), Some("vulkan"));
    }

    #[test]
    fn set_parses_kinds_and_reports_errors() {
        let mut c = registry();
        let rev0 = c.revision();
        assert!(c.set("r_deferred", "on").unwrap().changed);
        assert_eq!(c.get_bool("r_deferred"), Some(true));
        assert!(c.revision() > rev0);
        // Same value again -> changed == false, no revision bump.
        let rev1 = c.revision();
        assert!(!c.set("r_deferred", "true").unwrap().changed);
        assert_eq!(c.revision(), rev1);
        for (text, want) in [("1", true), ("yes", true), ("0", false), ("off", false)] {
            c.set("r_deferred", text).unwrap();
            assert_eq!(c.get_bool("r_deferred"), Some(want), "{text}");
        }
        assert_eq!(
            c.set("r_deferred", "maybe").unwrap_err().to_string(),
            "bad value for r_deferred (expected bool): 'maybe'"
        );
        assert_eq!(
            c.set("r_exposure", "99").unwrap_err().to_string(),
            "bad value for r_exposure (expected float 0.05..8): '99'"
        );
        assert!(c.set("r_exposure", "NaN").is_err());
        assert!(c.set("r_exposure", "inf").is_err());
        c.set("r_exposure", "2.5").unwrap();
        assert_eq!(c.get("r_exposure"), Some("2.5"));
        assert!(c.set("r_weather_hour", "24").is_err());
        assert!(c.set("r_weather_hour", "23").is_ok());
        assert!(c.set("r_weather_hour", "-1").is_err());
        c.set("r_tonemap", "ACES").unwrap();
        assert_eq!(c.get_enum("r_tonemap"), Some("aces"));
        let err = c.set("r_tonemap", "bloom").unwrap_err();
        assert!(
            err.to_string().contains("enum (none|reinhard|aces|xray)"),
            "{err}"
        );
        // String: trimmed, max length enforced.
        c.set("r_weather", "  default  ").unwrap();
        assert_eq!(c.get("r_weather"), Some("default"));
        let long = "x".repeat(65);
        assert!(c.set("r_weather", &long).is_err());
        assert_eq!(
            c.set("unknown_thing", "1").unwrap_err().to_string(),
            "unknown cvar 'unknown_thing'"
        );
    }

    #[test]
    fn string_limit_is_counted_in_utf8_bytes() {
        let mut c = registry();
        c.register(CVarDef::new(
            "test_str_bytes",
            "",
            CVarKind::StrBytes { max_len: 64 },
            "byte-limited string",
        ));
        c.register(CVarDef::new(
            "test_str_chars",
            "",
            CVarKind::Str { max_len: 64 },
            "char-limited string",
        ));
        // `Str` keeps counting characters: 64 x U+6674 = 192 bytes fit.
        let chars = "\u{6674}".repeat(64);
        assert_eq!(chars.len(), 192);
        c.set("test_str_chars", &chars).unwrap();
        // `StrBytes` allows 64 UTF-8 bytes.
        c.set("test_str_bytes", &"x".repeat(64)).unwrap();
        assert_eq!(c.get("test_str_bytes"), Some("x".repeat(64).as_str()));
        assert!(c.set("test_str_bytes", &"x".repeat(65)).is_err());
        // 3-byte U+6674: 21 chars = 63 bytes fit, 22 chars = 66 bytes do not.
        let fit = "\u{6674}".repeat(21);
        assert_eq!(fit.len(), 63);
        c.set("test_str_bytes", &fit).unwrap();
        let over = "\u{6674}".repeat(22);
        assert_eq!(over.len(), 66);
        let err = c.set("test_str_bytes", &over).unwrap_err().to_string();
        assert!(err.contains("max 64 bytes"), "{err}");
        // Exactly 64 bytes with a mix of widths is accepted.
        let mixed = format!("{}\u{6674}x", "y".repeat(60));
        assert_eq!(mixed.len(), 64);
        c.set("test_str_bytes", &mixed).unwrap();
        assert_eq!(c.get("test_str_bytes"), Some(mixed.as_str()));
    }

    #[test]
    fn toggle_reset_and_snapshot() {
        let mut c = registry();
        assert!(c.toggle("r_sky").unwrap().changed);
        assert_eq!(c.get_bool("r_sky"), Some(false));
        assert!(c.toggle("r_sky").unwrap().changed);
        assert_eq!(c.get_bool("r_sky"), Some(true));
        let err = c.toggle("r_exposure").unwrap_err();
        assert!(err.to_string().contains("not a bool"), "{err}");
        assert!(c.toggle("missing").is_err());
        c.set("r_exposure", "3").unwrap();
        let snap = c.snapshot();
        assert!(c.reset("r_exposure").unwrap().changed);
        assert_eq!(c.get("r_exposure"), Some("1"));
        assert!(!c.reset("r_exposure").unwrap().changed);
        assert!(c.restore(&snap));
        assert_eq!(c.get("r_exposure"), Some("3"));
        assert!(!c.restore(&snap));
        assert_eq!(c.reset("nope").unwrap_err(), CVarError::Unknown("nope".into()));
        c.set("r_deferred", "1").unwrap();
        c.set("r_rain", "0").unwrap();
        assert_eq!(c.reset_all(), 3);
        assert_eq!(c.get("r_deferred"), Some("0"));
        assert_eq!(c.reset_all(), 0);
    }

    #[test]
    fn archive_roundtrip_and_priority() {
        let mut c = registry();
        // Defaults only: archive has no values.
        let text = c.archive_text();
        assert!(text.contains("[cvars]"), "{text}");
        assert!(!text.contains("r_exposure"), "{text}");
        c.set("r_exposure", "1.5").unwrap();
        c.set("r_weather", "clear").unwrap();
        let text = c.archive_text();
        assert!(text.contains("r_exposure = 1.5"), "{text}");
        assert!(text.contains("r_weather = clear"), "{text}");
        assert!(!text.contains("r_sky"), "non-modified default omitted: {text}");

        let mut d = registry();
        let warnings = d.apply_archive(
            "; comment line\n// another\n[other]\nr_exposure = 9\n[cvars]\nmissing_cvar = 1\nr_exposure = 1.5\nr_tonemap = ACES\nr_shadow_res = abc\n",
        );
        assert_eq!(warnings.len(), 2, "{warnings:?}");
        assert!(warnings[0].contains("unknown cvar 'missing_cvar'"));
        assert!(warnings[1].contains("r_shadow_res"));
        assert_eq!(d.get("r_exposure"), Some("1.5"));
        assert_eq!(d.get_enum("r_tonemap"), Some("aces"));
        assert_eq!(d.get_i32("r_shadow_res"), Some(2048));

        // CLI > archive: a CLI-set value is not overridden by the file.
        let mut e = registry();
        e.set_from_cli("r_exposure", "2.0").unwrap();
        assert_eq!(e.get("r_exposure"), Some("2"));
        e.apply_archive("[cvars]\nr_exposure = 0.5\nr_sky = 0\n");
        assert_eq!(e.get("r_exposure"), Some("2"));
        assert_eq!(e.get_bool("r_sky"), Some(false));
        // An explicit reset clears the lock and the archive applies again.
        e.reset("r_exposure").unwrap();
        e.apply_archive("[cvars]\nr_exposure = 0.5\n");
        assert_eq!(e.get("r_exposure"), Some("0.5"));
    }

    #[test]
    fn archive_files_roundtrip() {
        let dir = std::env::temp_dir().join(format!("gwe-cvars-test-{}", std::process::id()));
        let path = dir.join("gwe_settings.ltx");
        let _ = std::fs::remove_file(&path);
        let mut c = registry();
        c.set("r_deferred", "1").unwrap();
        c.set("con_height", "0.5").unwrap();
        c.save_archive(&path).unwrap();
        let mut d = registry();
        let warnings = d.load_archive(&path);
        assert!(warnings.is_empty(), "{warnings:?}");
        assert_eq!(d.get_bool("r_deferred"), Some(true));
        assert_eq!(d.get("con_height"), Some("0.5"));
        // Missing file: no error, no warnings.
        assert!(d.load_archive(&dir.join("nope.ltx")).is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn list_filters_and_hides() {
        let mut c = registry();
        let all = c.list(None);
        assert!(all.len() >= 30, "builtin set: {}", all.len());
        let row = all.iter().find(|r| r.name == "r_exposure").unwrap();
        assert_eq!(row.value, "1");
        assert_eq!(row.default, "1");
        assert_eq!(row.kind, "float 0.05..8");
        assert!(row.flags.archive);
        let rain = c.list(Some("RAIN"));
        assert_eq!(rain.len(), 1);
        assert_eq!(rain[0].name, "r_rain");
        assert!(c.list(Some("zzz_nothing")).is_empty());
        c.register(
            CVarDef::new("r_secret", "1", CVarKind::Bool, "hidden").flags(CVarFlags::new().hidden()),
        );
        assert!(c.list(None).iter().all(|r| r.name != "r_secret"));
        assert_eq!(c.list(Some("secret")).len(), 1);
    }

    #[test]
    fn cutaway_cvars_are_registered_with_documented_defaults() {
        let mut c = registry();
        assert_eq!(c.get_bool("cutaway"), Some(false));
        assert_eq!(c.get_enum("cutaway_mode"), Some("dither"));
        assert_eq!(c.get_f32("cutaway_alpha"), Some(0.75));
        assert_eq!(c.get_f32("cutaway_radius"), Some(1.5));
        assert_eq!(c.get_enum("cutaway_rays"), Some("both"));
        assert_eq!(c.get_i32("cutaway_recast_ms"), Some(50));
        assert_eq!(c.get_f32("cutaway_max_height"), Some(60.0));
        assert_eq!(c.get_i32("cutaway_max_targets"), Some(8));
        assert_eq!(c.get_i32("cutaway_max_points"), Some(32));
        assert_eq!(c.get_bool("cutaway_all_npcs"), Some(false));
        assert!(c.set("cutaway_mode", "hide").is_ok());
        assert!(c.set("cutaway_mode", "blend").is_err());
        assert!(c.set("cutaway_rays", "camera").is_ok());
        assert!(c.set("cutaway_max_points", "33").is_err());
        assert!(c.set("cutaway_max_targets", "9").is_err());
        assert!(c.set("cutaway_alpha", "1.5").is_err());
        assert!(c.set("cutaway_recast_ms", "-1").is_err());
    }
}
