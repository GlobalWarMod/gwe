//! Typed X-Ray / GlobalWar config database over [`gwe_assets::ltx`].
//!
//! `gwe-configs` loads the game's `.ltx` configuration tree once and exposes
//! it as a typed, read-only database:
//!
//! * raw access to every parsed section ([`ConfigDb::section`],
//!   [`ConfigDb::value`], [`ConfigDb::resolved_items`], [`ConfigDb::class_of`]);
//! * typed views: [`CreatureDef`] (creatures/), [`ZoneDef`] (zones/),
//!   [`TradeDef`] + [`TradeProfileDef`] + [`DiscountDef`] (misc/trade/),
//!   [`UpgradeDef`] + [`UpgradeGroupDef`] + [`UpgradeEffectDef`] +
//!   [`UpgradeInfoDef`] (misc/outfit_upgrades/, weapons/upgrades/,
//!   misc/upgrade_infos/), [`SpawnSectionDef`] (all sections with
//!   `class`/`visual`);
//! * load diagnostics ([`ConfigDb::errors`], [`ConfigDb::warnings`],
//!   [`ConfigDb::stats`], [`ConfigDb::report_line`]).
//!
//! # What is loaded
//!
//! [`ConfigDb::load_configs_dir`] / [`ConfigDb::load`] start from
//! `system.ltx` and follow its `#include` directives (including wildcards,
//! e.g. `*.ltx`, relative to the including file, with cycle protection), then
//! additionally scan these directories (recursively, `*.ltx` only):
//!
//! `creatures/`, `zones/`, `misc/trade/`, `misc/upgrade_infos/`,
//! `misc/outfit/`, `misc/outfit_upgrades/`, `misc/squad_descr/`,
//! `misc/simulations/`, `misc/items/`, `weapons/` — plus `trader.ltx` in the configs root when present.
//!
//! Every file is parsed at most once (deduplicated by lower-case path).
//! Failures never panic: unreadable/missing files and missing includes go to
//! `errors`, parser diagnostics (bad headers, duplicate sections inside one
//! file, ...) and unresolved `base` references go to `warnings`; loading
//! continues with whatever could be read.
//!
//! # Inheritance and duplicates
//!
//! Sections are stored as parsed from each file and merged by name across
//! files (a repeated section extends the earlier one; later keys override).
//! `[section]:base1,base2` inheritance is resolved lazily, across files:
//! Own keys win, later bases override earlier bases. Files are parsed raw
//! so even in-file inheritance is applied after all overrides are known.
//!
//! Trade files are special: every `misc/trade/trade_*.ltx` re-declares
//! `[trader]` and `[supplies_generic]`, so [`TradeDef`] is built from the own
//! sections of each file (kept per file) with bases resolved against the
//! global map; the merged global map holds the last parsed variant of those
//! repeated names.

mod creatures;
pub mod manifest;
pub mod cover_profiles;
pub mod zone_tactics;
mod raw;
mod trade;
mod upgrades;
pub mod registry;
mod relations;
mod zones;

pub use manifest::{GameManifest, ManifestCache, ManifestDiff};
pub use registry::ConfigRegistries;
pub use relations::{
    attitude, attitude_value, Attitude, CatalogDiagnostic, CatalogDocumentInfo, Community,
    CommunityCatalog, CommunityId, Goodwill, PersonalAdjustments, RelationCatalogError,
    RelationEntry, RelationLookupError, RelationRuleSnapshot, RelationRules, COMMUNITY_SAVE_NAMESPACE,
    CUSTOM_RELATIONS_PATH, GAME_RELATIONS_PATH, RELATIONS_DIR, RELATION_VALUE_MAX,
    RELATION_VALUE_MIN,
};

pub use creatures::CreatureDef;
pub use raw::SpawnSectionDef;
pub use trade::{DiscountDef, TradeDef, TradeEntry, TradeProfileDef, TradeProfileEntry};
pub use upgrades::{
    UpgradeAvailability, UpgradeDef, UpgradeEffectDef, UpgradeGroupDef, UpgradeInfoDef,
};
pub use zones::ZoneDef;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};
use std::time::Instant;

use gwe_assets::{AssetError, AssetRoot, LtxDocument, LtxSection};

use creatures::build_creatures;
use raw::{build_spawn_sections, clean_value, lookup_slot, resolve_items, SectionMap};
use trade::{build_profiles, build_trades, TradeFileSnapshot};
use upgrades::{build_upgrade_infos, build_upgrades};
use zones::build_zones;

/// Directories scanned in addition to the `system.ltx` include tree.
///
/// (`misc/outfit_upgrades/` and `weapons/upgrades/` are normally already inside
/// the `system.ltx` include tree; listing them keeps standalone/synthetic
/// configs working.)
const GROUP_DIRS: &[&str] = &[
    "creatures",
    "zones",
    "misc/trade",
    "misc/upgrade_infos",
    "misc/outfit",
    "misc/outfit_upgrades",
    "misc/squad_descr",
    "misc/simulations",
    "misc/items",
    "weapons",
];

/// Maximum number of diagnostic strings kept (`stats.errors` /
/// `stats.warnings` count all of them).
const MAX_DIAGNOSTICS: usize = 128;

/// Maximum `#include` nesting depth.
const MAX_INCLUDE_DEPTH: usize = 64;

/// Load counters of a [`ConfigDb`].
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ConfigDbStats {
    /// Number of files found and attempted (system include tree + group dirs).
    pub files_scanned: usize,
    /// Number of files read and parsed successfully.
    pub files_parsed: usize,
    /// Number of sections in the merged index.
    pub sections: usize,
    /// Number of [`CreatureDef`]s.
    pub creatures: usize,
    /// Number of [`ZoneDef`]s.
    pub zones: usize,
    /// Number of [`TradeDef`]s.
    pub trades: usize,
    /// Number of [`UpgradeDef`] nodes.
    pub upgrades: usize,
    /// Total number of load errors (unreadable files, missing includes, ...).
    pub errors: usize,
    /// Total number of warnings (parser diagnostics, unresolved bases, ...).
    pub warnings: usize,
    /// Wall-clock load duration in milliseconds.
    pub load_ms: f64,
    /// Number of [`SpawnSectionDef`]s.
    pub spawn_sections: usize,
    /// Number of [`UpgradeGroupDef`]s.
    pub upgrade_groups: usize,
    /// Number of [`UpgradeEffectDef`]s.
    pub upgrade_effects: usize,
    /// Number of [`UpgradeInfoDef`]s.
    pub upgrade_infos: usize,
    /// Number of [`TradeProfileDef`]s.
    pub trade_profiles: usize,
    /// Number of [`DiscountDef`]s.
    pub discounts: usize,
}

/// Typed configuration database (see the module documentation).
#[derive(Debug, Clone, Default)]
pub struct ConfigDb {
    source_root: Option<PathBuf>,
    sections: SectionMap,
    /// Virtual path (under the configs root) of the input file that last
    /// merged each section (provenance for the definitions manifest, N3).
    sources: BTreeMap<String, String>,
    campaign_files: BTreeMap<String, u64>,
    creatures: BTreeMap<String, CreatureDef>,
    zones: BTreeMap<String, ZoneDef>,
    trades: BTreeMap<String, TradeDef>,
    trade_profiles: BTreeMap<String, TradeProfileDef>,
    discounts: BTreeMap<String, DiscountDef>,
    upgrades: BTreeMap<String, UpgradeDef>,
    upgrade_groups: BTreeMap<String, UpgradeGroupDef>,
    upgrade_effects: BTreeMap<String, UpgradeEffectDef>,
    upgrade_infos: BTreeMap<String, UpgradeInfoDef>,
    spawn_sections: Vec<SpawnSectionDef>,
    /// Cache of resolved `(section, key)` lookups: found values keep their
    /// winning `(section, item index)` slot and missing keys are cached too.
    /// Shared by clones of the immutable database (review 95 C2).
    lookup_cache: Arc<RwLock<HashMap<String, HashMap<String, Option<raw::LookupSlot>>>>>,
    errors: Vec<String>,
    warnings: Vec<String>,
    stats: ConfigDbStats,
}

impl ConfigDb {
    /// Loads the database from `root`.
    ///
    /// `root` may be:
    /// * the `gamedata` directory (contains `configs/` with `system.ltx`),
    /// * the `configs` directory itself (contains `system.ltx`),
    /// * a game install directory containing `gamedata/configs/system.ltx`.
    ///
    /// The directory is recognised by the presence of `system.ltx`. When no
    /// directory matches, an empty database with one entry in
    /// [`ConfigDb::errors`] is returned (no panic).
    pub fn load(root: &Path) -> ConfigDb {
        match locate_configs_dir(root) {
            Some(dir) => load_dir(&dir, None),
            None => {
                let t0 = Instant::now();
                let mut ctx = LoadCtx::default();
                ctx.error("system.ltx", format!(
                    "{}: configs directory with system.ltx not found",
                    root.display()
                ));
                finish(ctx, t0)
            }
        }
    }

    /// Loads the database from a directory that is the `configs` directory
    /// itself (must contain `system.ltx`).
    pub fn load_configs_dir(dir: &Path) -> ConfigDb {
        load_dir(dir, None)
    }

    /// The same loader with a synchronous diagnostic sink. The inspector
    /// sees all file events before truncation to the runtime message budget.
    pub fn inspect_configs_dir(dir: &Path, inspect: &mut dyn FnMut(&str, ConfigEvent<'_>)) -> Self {
        load_dir(dir, Some(inspect))
    }

    /// Whether this generation belongs to the opened root. Never share
    /// definitions with a VM on another install, even for injected items.
    pub fn belongs_to(&self, root: &Path) -> bool {
        self.source_root.as_ref().is_some_and(|source| {
            locate_configs_dir(root).and_then(|path| path.canonicalize().ok()).as_ref() == Some(source)
        })
    }

    /// Winning section of an effective key, including inherited defaults.
    pub fn value_owner(&self, section: &str, key: &str) -> Option<String> {
        self.cached_slot(section, key).map(|(owner, _)| owner)
    }

    /// Raw section by name (case-insensitive), as parsed/merged from the files.
    pub fn section(&self, name: &str) -> Option<&LtxSection> {
        raw::section(&self.sections, name)
    }

    /// All raw sections, sorted by section name.
    pub fn sections(&self) -> Vec<&LtxSection> {
        self.sections.values().collect()
    }

    /// All section names (lower-case), sorted.
    pub fn section_names(&self) -> Vec<&str> {
        self.sections.keys().map(|s| s.as_str()).collect()
    }

    /// One pass for building typed indexes. Unlike interactive queries, the
    /// filter must not populate a cache entry for every unrelated section.
    pub fn sections_with_value<'a>(&'a self, key: &'a str) -> impl Iterator<Item = &'a str> {
        self.sections.keys().filter_map(move |name| {
            let (owner, index) = lookup_slot(&self.sections, name, key)?;
            let value = &self.sections.get(&owner)?.items.get(index)?.1;
            (!clean_value(value).is_empty()).then_some(name.as_str())
        })
    }

    /// Input file (virtual path under the configs root, forward slashes) that
    /// last contributed to `section`, when known — the provenance used by the
    /// definitions manifest owner checks (`gwe_configs::manifest`).
    pub fn section_source(&self, name: &str) -> Option<&str> {
        self.sources
            .get(&name.trim().to_ascii_lowercase())
            .map(String::as_str)
    }

    /// Number of indexed sections.
    pub fn len(&self) -> usize {
        self.sections.len()
    }

    /// Whether the database has no sections.
    pub fn is_empty(&self) -> bool {
        self.sections.is_empty()
    }

    /// Resolved value of `key` in `section` (inheritance honoured, whitespace
    /// and surrounding quotes trimmed). Empty values are returned as `Some("")`
    /// only when the key exists with an empty value; use [`ConfigDb::value`]
    /// filters in callers when needed.
    pub fn value(&self, section: &str, key: &str) -> Option<&str> {
        let slot = self.cached_slot(section, key)?;
        let value = self.sections.get(&slot.0)?.items.get(slot.1)?.1.as_str();
        Some(clean_value(value))
    }

    /// Resolves `(section, key)` through the shared cache: a found value is
    /// stored as its winning slot, a missing key as `None`, so repeated
    /// lookups of absent keys over deep base graphs do not re-walk the graph.
    fn cached_slot(&self, section: &str, key: &str) -> Option<raw::LookupSlot> {
        let name = section.trim().to_ascii_lowercase();
        if let Some(cached) = self
            .lookup_cache
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(&name)
            .and_then(|keys| keys.get(key))
        {
            return cached.clone();
        }
        let slot = lookup_slot(&self.sections, &name, key);
        self.lookup_cache
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .entry(name)
            .or_default()
            .insert(key.to_owned(), slot.clone());
        slot
    }

    /// Resolved `key = value` pairs of `section` (inheritance applied, own keys
    /// override bases); keys are lower-case and the result is sorted by key.
    pub fn resolved_items(&self, section: &str) -> Vec<(String, String)> {
        resolve_items(&self.sections, section)
    }

    /// Resolved object `class` token of a section, when present.
    pub fn class_of(&self, section: &str) -> Option<&str> {
        self.value(section, "class").filter(|v| !v.is_empty())
    }

    /// Creature definitions (`creatures/` template files), by section name.
    pub fn creatures(&self) -> &BTreeMap<String, CreatureDef> {
        &self.creatures
    }

    /// Zone definitions (`zones/`), by section name.
    pub fn zones(&self) -> &BTreeMap<String, ZoneDef> {
        &self.zones
    }

    /// Trader definitions (`misc/trade/`, `trader.ltx`), by trade id (file
    /// stem, e.g. `trade_barman`).
    pub fn trades(&self) -> &BTreeMap<String, TradeDef> {
        &self.trades
    }

    /// Shared buy/sell price and condition profiles (`misc/trade/profiles/`),
    /// by section name.
    pub fn trade_profiles(&self) -> &BTreeMap<String, TradeProfileDef> {
        &self.trade_profiles
    }

    /// Discount tables (`misc/trade/profiles/discounts.ltx`), by section name.
    pub fn discounts(&self) -> &BTreeMap<String, DiscountDef> {
        &self.discounts
    }

    /// Upgrade nodes (`[up_*]`), by section name.
    pub fn upgrades(&self) -> &BTreeMap<String, UpgradeDef> {
        &self.upgrades
    }

    /// Upgrade groups (`[up_gr_*]`), by section name.
    pub fn upgrade_groups(&self) -> &BTreeMap<String, UpgradeGroupDef> {
        &self.upgrade_groups
    }

    /// Upgrade effect sections (`[up_sect_*]`), by section name.
    pub fn upgrade_effects(&self) -> &BTreeMap<String, UpgradeEffectDef> {
        &self.upgrade_effects
    }

    /// Technician availability tables (`misc/upgrade_infos/`), by section name.
    pub fn upgrade_infos(&self) -> &BTreeMap<String, UpgradeInfoDef> {
        &self.upgrade_infos
    }

    /// Every section resolving to a `class` and/or `visual`, sorted by section
    /// name.
    pub fn spawn_sections(&self) -> &[SpawnSectionDef] {
        &self.spawn_sections
    }

    /// Load errors (unreadable files, missing includes, missing root, ...).
    ///
    /// At most 128 messages are kept; [`ConfigDbStats::errors`] holds the total.
    pub fn errors(&self) -> &[String] {
        &self.errors
    }

    /// Load warnings (parser diagnostics, unresolved base sections, ...).
    ///
    /// At most 128 messages are kept; [`ConfigDbStats::warnings`] holds the
    /// total.
    pub fn warnings(&self) -> &[String] {
        &self.warnings
    }

    /// Load counters.
    pub fn stats(&self) -> &ConfigDbStats {
        &self.stats
    }

    /// One-line coverage summary:
    /// `configs: N files, M sections, creatures X, zones Y, trades Z,
    /// upgrades W | errors E warnings Wn | T ms`.
    pub fn report_line(&self) -> String {
        format!(
            "configs: {} files, {} sections, creatures {}, zones {}, trades {}, upgrades {} | errors {} warnings {} | {:.1} ms",
            self.stats.files_parsed,
            self.stats.sections,
            self.stats.creatures,
            self.stats.zones,
            self.stats.trades,
            self.stats.upgrades,
            self.stats.errors,
            self.stats.warnings,
            self.stats.load_ms
        )
    }
}

/// Recognises the `configs` directory from `root`.
pub(crate) fn locate_configs_dir(root: &Path) -> Option<PathBuf> {
    if root.join("system.ltx").is_file() {
        return Some(root.to_path_buf());
    }
    let dir = gwe_assets::resolve_gamedata_path(root).join("configs");
    dir.join("system.ltx").is_file().then_some(dir)
}

/// Config loader events for an offline audit. Paths are relative to configs.
pub enum ConfigEvent<'a> {
    /// File read and parsed. References are merged after its includes.
    Parsed,
    /// Failed file read or include.
    Error(&'a str),
    /// Malformed declaration or unresolved dependency.
    Warning(&'a str),
}

fn load_dir(dir: &Path, inspect: Option<&mut dyn FnMut(&str, ConfigEvent<'_>)>) -> ConfigDb {
    let t0 = Instant::now();
    let mut ctx = LoadCtx { inspect, ..LoadCtx::default() };
    match AssetRoot::open(dir) {
        Ok(assets) => {
            if !assets.exists("system.ltx") {
                ctx.error("system.ltx", format!(
                    "{}: system.ltx not found (not a configs directory)",
                    dir.display()
                ));
            } else {
                load_file(&assets, &mut ctx, "system.ltx", 0);
                // Story bindings and resident roles change authoritative behavior.
                // Keep CSV outside the LTX section namespace and parse statistics.
                let mut files = vec!["pda_story_npcs.csv".to_owned()];
                match assets.list_dir("gwe/residents") {
                    Ok(entries) => files.extend(entries.into_iter()
                        .filter(|e| e.to_ascii_lowercase().ends_with(".csv"))
                        .map(|e| format!("gwe/residents/{e}"))),
                    Err(AssetError::NotFound(_)) => {}
                    Err(e) => ctx.error("gwe/residents", e.to_string()),
                }
                for file in files {
                    match assets.read(&file) {
                        Ok(data) => {
                            ctx.campaign_files.insert(file.to_ascii_lowercase(), manifest::campaign_digest(&data));
                        }
                        Err(AssetError::NotFound(_)) => {}
                        Err(e) => ctx.error(&file, e.to_string()),
                    }
                }
                // The optional gameplay profile is not included by legacy system.ltx.
                if assets.exists("gwe/campfires.ltx") {
                    load_file(&assets, &mut ctx, "gwe/campfires.ltx", 0);
                }
                if assets.exists("gwe/zone_tactics.ltx") {
                    load_file(&assets, &mut ctx, "gwe/zone_tactics.ltx", 0);
                }
                for group in GROUP_DIRS {
                    walk_dir(&assets, group, &mut ctx);
                }
                for file in ["misc/artefacts.ltx", "trader.ltx"] {
                    if assets.exists(file) {
                        load_file(&assets, &mut ctx, file, 0);
                    }
                }
            }
        }
        Err(e) => ctx.error("system.ltx", format!("{}: {e}", dir.display())),
    }
    let mut db = finish(ctx, t0);
    db.source_root = dir.canonicalize().ok();
    db
}

#[derive(Default)]
struct LoadCtx<'a> {
    inspect: Option<&'a mut dyn FnMut(&str, ConfigEvent<'_>)>,
    sections: SectionMap,
    sources: BTreeMap<String, String>,
    campaign_files: BTreeMap<String, u64>,
    visited: HashSet<String>,
    files_scanned: usize,
    files_parsed: usize,
    errors: Vec<String>,
    errors_total: usize,
    warnings: Vec<String>,
    warnings_total: usize,
    creature_sections: Vec<String>,
    zone_sections: Vec<String>,
    trade_files: Vec<TradeFileSnapshot>,
    profile_sections: Vec<(String, String)>,
    upgrade_info_names: Vec<(String, String)>,
}

impl LoadCtx<'_> {
    fn emit(&mut self, path: &str, event: ConfigEvent<'_>) {
        if let Some(inspect) = self.inspect.as_mut() {
            inspect(path, event);
        }
    }

    fn error(&mut self, path: &str, message: String) {
        self.emit(path, ConfigEvent::Error(&message));
        self.errors_total += 1;
        if self.errors.len() < MAX_DIAGNOSTICS {
            self.errors.push(message);
        }
    }

    fn warn(&mut self, path: &str, message: String) {
        self.emit(path, ConfigEvent::Warning(&message));
        self.warnings_total += 1;
        if self.warnings.len() < MAX_DIAGNOSTICS {
            self.warnings.push(message);
        }
    }
}

/// Recursively loads every `*.ltx` file under `dir` (virtual path).
fn walk_dir(assets: &AssetRoot, dir: &str, ctx: &mut LoadCtx) {
    let entries = match assets.list_dir(dir) {
        Ok(entries) => entries,
        Err(AssetError::NotFound(_)) => return,
        Err(e) => {
            ctx.error(dir, format!("{dir}: {e}"));
            return;
        }
    };
    for entry in entries {
        let child = if dir.is_empty() {
            entry.clone()
        } else {
            format!("{dir}/{entry}")
        };
        if entry.ends_with('/') {
            let sub = child.trim_end_matches('/').to_owned();
            walk_dir(assets, &sub, ctx);
        } else if entry.to_ascii_lowercase().ends_with(".ltx") {
            load_file(assets, ctx, &child, 0);
        }
    }
}

/// Loads one file (at most once), its own sections, and recursively its
/// `#include` targets.
fn load_file(assets: &AssetRoot, ctx: &mut LoadCtx, path: &str, depth: usize) {
    let normalized = path.replace('\\', "/");
    let key = normalized.to_ascii_lowercase();
    if !ctx.visited.insert(key.clone()) {
        return;
    }
    ctx.files_scanned += 1;
    let text = match assets.read_text(&normalized) {
        Ok(text) => text,
        Err(e) => {
            ctx.error(&normalized, format!("{normalized}: {e}"));
            return;
        }
    };
    ctx.files_parsed += 1;

    let doc = LtxDocument::parse_raw(&text);
    ctx.emit(&normalized, ConfigEvent::Parsed);
    for warning in doc.warnings() {
        // Cross-file `base` sections are resolved by the database; only real
        // syntax/duplicate diagnostics are kept.
        if !warning.contains("unknown base section") {
            ctx.warn(&normalized, format!("{normalized}: {warning}"));
        }
    }
    classify_file(ctx, &key, &doc);

    if depth >= MAX_INCLUDE_DEPTH {
        ctx.warn(&normalized, format!("{normalized}: #include depth limit reached"));
    } else {
        let base_dir = dir_of(&normalized);
        let includes: Vec<String> = doc.includes().to_vec();
        for include in includes {
            load_include(assets, ctx, &normalized, &base_dir, &include, depth + 1);
        }
    }

    // Own sections are merged after the included ones so a file's own keys
    // override values coming from its includes.
    for section in doc.sections() {
        merge_section(&mut ctx.sections, section);
        ctx.sources
            .insert(section.name.to_ascii_lowercase(), normalized.clone());
    }
}

fn load_include(
    assets: &AssetRoot,
    ctx: &mut LoadCtx,
    source: &str,
    base_dir: &str,
    include: &str,
    depth: usize,
) {
    let Some(target) = join_virtual(base_dir, include) else {
        ctx.warn(source, format!("#include \"{include}\": leaves the configs root"));
        return;
    };
    if include.contains('*') || include.contains('?') {
        let (dir, pattern) = match target.rfind('/') {
            Some(pos) => (&target[..pos], &target[pos + 1..]),
            None => ("", target.as_str()),
        };
        let entries = match assets.list_dir(dir) {
            Ok(entries) => entries,
            Err(e) => {
                ctx.error(source, format!("#include \"{include}\": {e}"));
                return;
            }
        };
        let mut matched = false;
        for entry in entries {
            if entry.ends_with('/') || !wildcard_match(pattern, &entry) {
                continue;
            }
            matched = true;
            let child = if dir.is_empty() {
                entry
            } else {
                format!("{dir}/{entry}")
            };
            load_file(assets, ctx, &child, depth);
        }
        if !matched {
            ctx.warn(source, format!("#include \"{include}\": no files match"));
        }
    } else {
        load_file(assets, ctx, &target, depth);
    }
}

fn classify_file(ctx: &mut LoadCtx, path_lower: &str, doc: &LtxDocument) {
    let names: Vec<String> = doc.sections().iter().map(|s| s.name.clone()).collect();
    if path_lower.starts_with("creatures/") {
        let file_name = path_lower.rsplit('/').next().unwrap_or(path_lower);
        if !path_lower.starts_with("creatures/relations/")
            && !file_name.starts_with("spawn_sections")
        {
            ctx.creature_sections.extend(names);
        }
    } else if path_lower.starts_with("zones/") {
        ctx.zone_sections.extend(names);
    } else if path_lower.starts_with("misc/trade/") {
        if path_lower.starts_with("misc/trade/profiles/") {
            for name in names {
                ctx.profile_sections.push((name, path_lower.to_owned()));
            }
        } else if names.iter().any(|n| n == "trader") {
            ctx.trade_files.push(TradeFileSnapshot {
                file: path_lower.to_owned(),
                sections: doc.sections().to_vec(),
            });
        }
    } else if path_lower == "trader.ltx" {
        // `configs/trader.ltx` in the configs root is a trader file too (the
        // loader reads it when present; TradeDef is built when it declares
        // the `[trader]` section).
        if names.iter().any(|n| n == "trader") {
            ctx.trade_files.push(TradeFileSnapshot {
                file: path_lower.to_owned(),
                sections: doc.sections().to_vec(),
            });
        }
    } else if path_lower.starts_with("misc/upgrade_infos/") {
        for name in names {
            ctx.upgrade_info_names.push((name, path_lower.to_owned()));
        }
    }
}

/// Merges a section into the global map: repeated sections extend the earlier
/// one (new keys appended, existing keys overridden by the later file).
pub(crate) fn merge_section(map: &mut SectionMap, src: &LtxSection) {
    match map.get_mut(&src.name) {
        Some(existing) => {
            for (key, value) in &src.items {
                if let Some(slot) = existing
                    .items
                    .iter_mut()
                    .find(|(k, _)| k.eq_ignore_ascii_case(key))
                {
                    slot.1 = value.clone();
                } else {
                    existing.items.push((key.clone(), value.clone()));
                }
            }
            for base in &src.base {
                if !existing.base.iter().any(|b| b == base) {
                    existing.base.push(base.clone());
                }
            }
        }
        None => {
            map.insert(src.name.clone(), src.clone());
        }
    }
}

fn finish(mut ctx: LoadCtx, t0: Instant) -> ConfigDb {
    // Unresolved base sections are reported as warnings.
    let mut missing: Vec<(String, String)> = Vec::new();
    for (name, section) in &ctx.sections {
        for base in &section.base {
            if base != name && !ctx.sections.contains_key(base) {
                missing.push((name.clone(), base.clone()));
            }
        }
    }
    for (name, base) in missing {
        let source = ctx.sources.get(&name).cloned().unwrap_or_default();
        ctx.warn(&source, format!("{source}: [{name}]: unknown base section [{base}]"));
    }

    let creatures = build_creatures(&ctx.sections, &ctx.creature_sections);
    let zones = build_zones(&ctx.sections, &ctx.zone_sections);
    let trades = build_trades(&ctx.sections, &ctx.trade_files);
    let (trade_profiles, discounts) = build_profiles(&ctx.sections, &ctx.profile_sections);
    let (upgrades, upgrade_groups, upgrade_effects) = build_upgrades(&ctx.sections);
    let upgrade_infos = build_upgrade_infos(&ctx.sections, &ctx.upgrade_info_names);
    let spawn_sections = build_spawn_sections(&ctx.sections);

    let stats = ConfigDbStats {
        files_scanned: ctx.files_scanned,
        files_parsed: ctx.files_parsed,
        sections: ctx.sections.len(),
        creatures: creatures.len(),
        zones: zones.len(),
        trades: trades.len(),
        upgrades: upgrades.len(),
        errors: ctx.errors_total,
        warnings: ctx.warnings_total,
        load_ms: t0.elapsed().as_secs_f64() * 1000.0,
        spawn_sections: spawn_sections.len(),
        upgrade_groups: upgrade_groups.len(),
        upgrade_effects: upgrade_effects.len(),
        upgrade_infos: upgrade_infos.len(),
        trade_profiles: trade_profiles.len(),
        discounts: discounts.len(),
    };

    ConfigDb {
        source_root: None,
        sections: ctx.sections,
        sources: ctx.sources,
        campaign_files: ctx.campaign_files,
        creatures,
        zones,
        trades,
        trade_profiles,
        discounts,
        upgrades,
        upgrade_groups,
        upgrade_effects,
        upgrade_infos,
        spawn_sections,
        lookup_cache: Arc::new(RwLock::new(HashMap::new())),
        errors: ctx.errors,
        warnings: ctx.warnings,
        stats,
    }
}
fn dir_of(path: &str) -> String {
    let unified = path.replace('\\', "/");
    match unified.rfind('/') {
        Some(pos) => unified[..pos].to_owned(),
        None => String::new(),
    }
}

/// Joins an include name onto `base_dir`, resolving `.` and `..`; `None` when
/// the result leaves the configs root.
fn join_virtual(base_dir: &str, name: &str) -> Option<String> {
    let name = name.replace('\\', "/");
    let mut comps: Vec<String> = if name.starts_with('/') {
        Vec::new()
    } else {
        base_dir
            .split('/')
            .filter(|s| !s.is_empty())
            .map(|s| s.to_owned())
            .collect()
    };
    for comp in name.split('/') {
        match comp {
            "" | "." => {}
            ".." => {
                comps.pop()?;
            }
            other => comps.push(other.to_owned()),
        }
    }
    if comps.is_empty() {
        None
    } else {
        Some(comps.join("/"))
    }
}

/// Wildcard match supporting `*` and `?` (case-insensitive).
fn wildcard_match(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.to_ascii_lowercase().chars().collect();
    let t: Vec<char> = text.to_ascii_lowercase().chars().collect();
    let mut dp = vec![vec![false; t.len() + 1]; p.len() + 1];
    dp[0][0] = true;
    for i in 0..p.len() {
        if p[i] == '*' && dp[i][0] {
            dp[i + 1][0] = true;
        }
    }
    for i in 1..=p.len() {
        for j in 1..=t.len() {
            dp[i][j] = match p[i - 1] {
                '*' => dp[i - 1][j] || dp[i][j - 1],
                '?' => dp[i - 1][j - 1],
                c => dp[i - 1][j - 1] && c == t[j - 1],
            };
        }
    }
    dp[p.len()][t.len()]
}
