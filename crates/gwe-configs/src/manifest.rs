//! Versioned manifest of the effective game definitions (plan 95 N3).
//!
//! `level_identity` used to hash only `level.geom`, `level.cform`,
//! `level.ltx` and the raw bytes of `configs/system.ltx`: editing
//! `configs/weapons/alt.ltx` changed the class of a section
//! (`WP_SCOPE` -> `II_FOOD`) while both the network identity and the world
//! data profile stayed equal. [`GameManifest`] is the common, versioned
//! description of every effective definition the game resolves from the
//! config tree, shared by the network identity, the save fingerprint and the
//! difference reports:
//!
//! * **ordered normalized definitions** — every section of [`ConfigDb`]
//!   after inheritance resolution (`gwe_assets::inheritance_chain` policy:
//!   own keys win, later bases win, depth limited), section names and keys
//!   lower-cased and sorted, values with collapsed whitespace and one
//!   surrounding quote pair removed (comments are already stripped by the
//!   LTX parser);
//! * **rules and versions of the resolution** — [`MANIFEST_VERSION`],
//!   [`CLASS_RESOLUTION_VERSION`], [`OVERRIDE_PRIORITY_VERSION`] and the
//!   inheritance depth limit, all folded into the hash;
//! * **providers and override priorities** — [`ProviderEntry`] ordered from
//!   the lowest to the highest precedence (the base config tree itself and,
//!   through [`providers_from_vfs`], every mounted addon layer with its
//!   `rank` / `order` / mount sequence);
//! * **input diagnostics kept separately** — [`ManifestDiagnostics`] carries
//!   the load errors and warnings of [`ConfigDb`] (missing includes,
//!   unreadable files, parser diagnostics, unresolved bases) and is never
//!   part of the hash. Editing a comment or a localization file
//!   (`configs/text/**`, not LTX and therefore not an effective definition)
//!   does not change the manifest and never breaks a session.
//!
//! Two manifests are equal ([`PartialEq`]) when the versions, the provider
//! list, the section hashes, the key hashes and the applied migrations match;
//! diagnostics and section provenance files are ignored.
//!
//! For a content change before a protocol change, [`GameManifest::diff`]
//! turns two manifests into a readable [`ManifestDiff`]. For an unknown
//! required section [`GameManifest::require_sections`] refuses with the list
//! of differences; for a renamed section [`SectionMigration`] +
//! [`GameManifest::migrate_section`] perform an explicit migration with a
//! type (`class`) and owner (source file) check.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Arc, RwLock};

use gwe_assets::{resolve_gamedata_path, LtxDocument, MAX_INHERITANCE_DEPTH, Vfs};

use crate::raw::{resolve_items, SectionMap};
use crate::{locate_configs_dir, merge_section, ConfigDb};

/// Version of the manifest layout and hashing rules.
///
/// Bumped whenever the normalized representation or the hash composition
/// changes: an identity computed by another manifest version is rejected
/// explicitly instead of being compared as a raw hash.
pub const MANIFEST_VERSION: u32 = 1;
/// Version of the effective class resolution rules folded into the hash
/// (`class` token inherited through `base` sections, `class_lower =
/// lowercase(class)` matching of the classes crate).
pub const CLASS_RESOLUTION_VERSION: u32 = 1;
/// Version of the provider/override priority rules folded into the hash
/// (later file and later provider win; `#include` tree first, then group
/// directories, then `trader.ltx`).
pub const OVERRIDE_PRIORITY_VERSION: u32 = 1;
/// Override rule of the providers described by this manifest: a later
/// declaration wins (same rule as `#include` order and the layered [`Vfs`]).
pub const OVERRIDE_RULE_LAST_WINS: &str = "last-wins";

const HASH_DOMAIN: &[u8] = b"gwe game definitions manifest v1";
const DOCUMENT_HASH_DOMAIN: &[u8] = b"gwe ltx document v1";

/// Streaming FNV-1a 64-bit hasher (same algorithm as the network identity,
/// dependency-free).
#[derive(Clone, Copy, Debug)]
struct Fnv1a64 {
    state: u64,
}

impl Fnv1a64 {
    const OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
    const PRIME: u64 = 0x0000_0100_0000_01b3;

    const fn new() -> Self {
        Self {
            state: Self::OFFSET_BASIS,
        }
    }

    fn update(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            self.state ^= u64::from(byte);
            self.state = self.state.wrapping_mul(Self::PRIME);
        }
    }

    const fn finish(&self) -> u64 {
        self.state
    }
}

/// Normalized form of one LTX value: whitespace runs collapsed to one space,
/// surrounding whitespace trimmed and one surrounding pair of double quotes
/// removed. Comments never reach the manifest (the parser drops them).
pub fn normalize_value(raw: &str) -> String {
    let collapsed = collapse_whitespace(raw);
    let trimmed = collapsed.trim();
    let unquoted = if trimmed.len() >= 2 && trimmed.starts_with('"') && trimmed.ends_with('"') {
        &trimmed[1..trimmed.len() - 1]
    } else {
        trimmed
    };
    collapse_whitespace(unquoted).trim().to_owned()
}

fn collapse_whitespace(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut pending_space = false;
    for ch in raw.chars() {
        if ch.is_whitespace() {
            pending_space = true;
            continue;
        }
        if pending_space && !out.is_empty() {
            out.push(' ');
        }
        pending_space = false;
        out.push(ch);
    }
    out
}

fn hash_key(key: &str, normalized_value: &str) -> u64 {
    let mut hasher = Fnv1a64::new();
    hasher.update(b"key");
    hasher.update(key.as_bytes());
    hasher.update(&[0]);
    hasher.update(normalized_value.as_bytes());
    hasher.finish()
}

/// Hash and per-key hashes of one normalized, resolved section.
pub(super) fn campaign_digest(bytes: &[u8]) -> u64 {
    let mut hasher = Fnv1a64::new();
    hasher.update(b"campaign-csv");
    hasher.update(bytes);
    hasher.finish()
}

fn hash_section(items: &[(String, String)]) -> (u64, BTreeMap<String, u64>) {
    let mut hasher = Fnv1a64::new();
    hasher.update(b"section");
    hasher.update(&(items.len() as u64).to_le_bytes());
    let mut keys = BTreeMap::new();
    for (key, value) in items {
        let key_lower = key.to_ascii_lowercase();
        let value = normalize_value(value);
        let digest = hash_key(&key_lower, &value);
        hasher.update(key_lower.as_bytes());
        hasher.update(&[0]);
        hasher.update(&digest.to_le_bytes());
        keys.insert(key_lower, digest);
    }
    (hasher.finish(), keys)
}

/// Normalized hash of a standalone LTX document (`level.ltx`): sections and
/// keys sorted, values normalized, in-file inheritance resolved. Comments and
/// whitespace runs do not contribute.
pub fn document_hash(text: &str) -> u64 {
    let doc = LtxDocument::parse_raw(text);
    let mut map: SectionMap = BTreeMap::new();
    for section in doc.sections() {
        merge_section(&mut map, section);
    }
    let mut hasher = Fnv1a64::new();
    hasher.update(DOCUMENT_HASH_DOMAIN);
    hasher.update(&(map.len() as u64).to_le_bytes());
    for name in map.keys() {
        let items = resolve_items(&map, name);
        let (section_hash, _) = hash_section(&items);
        hasher.update(name.as_bytes());
        hasher.update(&[0]);
        hasher.update(&section_hash.to_le_bytes());
    }
    hasher.finish()
}

/// One provider of effective game definitions in the override order
/// (lowest precedence first).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProviderEntry {
    /// Provider id (`base`, `addon:<id>`, a custom layer name).
    pub id: String,
    /// Priority rank (`Vfs` layer rank; the base layer is `0`).
    pub rank: u32,
    /// Order inside one provider (`Vfs` layer `order_in_addon`).
    pub order: u32,
    /// Mount sequence (`Vfs` layer `mount_seq`).
    pub mount_seq: u64,
    /// Override rule applied inside and across providers.
    pub rule: String,
}

impl ProviderEntry {
    /// Provider with the given id/rank/order and the last-wins rule.
    pub fn new(id: impl Into<String>, rank: u32, order: u32) -> Self {
        Self {
            id: id.into(),
            rank,
            order,
            mount_seq: 0,
            rule: OVERRIDE_RULE_LAST_WINS.to_owned(),
        }
    }

    /// The base config tree provider (`gamedata/configs`).
    pub fn base() -> Self {
        Self::new("base", 0, 0)
    }
}

/// Ordered providers (lowest priority first) of a layered [`Vfs`] handle:
/// the base layer first, then every addon layer by `(rank, order, mount
/// sequence)`, as [`Vfs::layers`] reports them.
pub fn providers_from_vfs(vfs: &Vfs) -> Vec<ProviderEntry> {
    vfs.layers()
        .into_iter()
        .map(|layer| ProviderEntry {
            id: layer.id.label(),
            rank: layer.rank,
            order: layer.order_in_addon,
            mount_seq: layer.mount_seq,
            rule: OVERRIDE_RULE_LAST_WINS.to_owned(),
        })
        .collect()
}

/// Normalized digest of one effective section.
#[derive(Clone, Debug)]
pub struct SectionDigest {
    /// Hash of the normalized resolved key/value pairs of the section.
    pub hash: u64,
    /// Hash per normalized resolved key (for difference reports).
    pub keys: BTreeMap<String, u64>,
    /// Normalized resolved `class` token, when present.
    pub class: Option<String>,
    /// Input file (virtual path under the configs root) that last
    /// contributed to the section — the section's owner.
    pub source: String,
}

impl PartialEq for SectionDigest {
    fn eq(&self, other: &Self) -> bool {
        self.hash == other.hash && self.class == other.class && self.keys == other.keys
    }
}

impl Eq for SectionDigest {}

/// Diagnostics of the input files of a manifest, kept **outside** the hash:
/// missing includes, unreadable files, parser warnings and unresolved bases
/// are reported but never change the effective definitions.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ManifestDiagnostics {
    /// Files found and attempted (include tree + group directories).
    pub files_scanned: usize,
    /// Files read and parsed successfully.
    pub files_parsed: usize,
    /// Total number of load errors (`errors` may be truncated).
    pub error_count: usize,
    /// Total number of load warnings (`warnings` may be truncated).
    pub warning_count: usize,
    /// Load error messages (file-scoped).
    pub errors: Vec<String>,
    /// Load warning messages (file-scoped).
    pub warnings: Vec<String>,
}

impl ManifestDiagnostics {
    /// One-line summary for logs.
    pub fn summary_line(&self) -> String {
        format!(
            "{} files scanned, {} parsed | errors {} warnings {}",
            self.files_scanned, self.files_parsed, self.error_count, self.warning_count
        )
    }
}

/// Ordered difference between two manifests (`baseline` -> `current`), for
/// reports and refusals.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ManifestDiff {
    /// Schema, class-resolution or provider-priority version differs.
    pub version_changed: bool,
    /// Provider list or override priority rule differs.
    pub providers_changed: bool,
    /// Sections only in the current manifest.
    pub added: Vec<String>,
    /// Sections only in the baseline manifest.
    pub removed: Vec<String>,
    /// Sections present in both with different content.
    pub changed: Vec<SectionChange>,
}

/// Keys that changed inside one section.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SectionChange {
    /// Lower-case section name.
    pub section: String,
    /// Keys only in the current section.
    pub added_keys: Vec<String>,
    /// Keys only in the baseline section.
    pub removed_keys: Vec<String>,
    /// Keys whose normalized value differs.
    pub changed_keys: Vec<String>,
}

impl ManifestDiff {
    /// Whether the two manifests describe the same effective definitions.
    pub fn is_empty(&self) -> bool {
        !self.version_changed
            && !self.providers_changed
            && self.added.is_empty()
            && self.removed.is_empty()
            && self.changed.is_empty()
    }

    /// One-line summary for logs.
    pub fn summary_line(&self) -> String {
        let mut parts: Vec<String> = Vec::new();
        if self.version_changed {
            parts.push("manifest/class resolution version changed".to_owned());
        }
        if self.providers_changed {
            parts.push("providers/override priority changed".to_owned());
        }
        if !self.added.is_empty() {
            parts.push(format!("{} added sections", self.added.len()));
        }
        if !self.removed.is_empty() {
            parts.push(format!("{} removed sections", self.removed.len()));
        }
        if !self.changed.is_empty() {
            parts.push(format!("{} changed sections", self.changed.len()));
        }
        if parts.is_empty() {
            "no differences".to_owned()
        } else {
            parts.join(", ")
        }
    }

    /// Human-readable difference lines (bounded by `limit`, with a trailing
    /// `... N more` line when truncated).
    pub fn report_lines(&self, limit: usize) -> Vec<String> {
        let mut lines: Vec<String> = Vec::new();
        if self.version_changed {
            lines.push("manifest/class-resolution version changed".to_owned());
        }
        if self.providers_changed {
            lines.push("providers/override priority changed".to_owned());
        }
        for name in &self.removed {
            lines.push(format!("removed section '{name}'"));
        }
        for name in &self.added {
            lines.push(format!("added section '{name}'"));
        }
        for change in &self.changed {
            let mut keys: Vec<String> = Vec::new();
            for key in &change.added_keys {
                keys.push(format!("+{key}"));
            }
            for key in &change.removed_keys {
                keys.push(format!("-{key}"));
            }
            for key in &change.changed_keys {
                keys.push(format!("~{key}"));
            }
            lines.push(format!(
                "changed section '{}' (keys: {})",
                change.section,
                keys.join(" ")
            ));
        }
        if lines.len() > limit {
            let hidden = lines.len() - limit;
            lines.truncate(limit);
            lines.push(format!("... {hidden} more differences"));
        }
        lines
    }
}

/// Requirement on one section of a manifest checked by
/// [`GameManifest::require_sections`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RequiredSection {
    /// Section name (case-insensitive).
    pub section: String,
    /// Expected resolved `class` token (type check, case-insensitive).
    pub class: Option<String>,
    /// Expected owner: virtual path of the source file or a directory prefix
    /// of it under the configs root (e.g. `weapons` or `weapons/alt.ltx`).
    pub owner: Option<String>,
}

impl RequiredSection {
    /// Required section with a class check only.
    pub fn new(section: impl Into<String>, class: Option<&str>) -> Self {
        Self {
            section: section.into(),
            class: class.map(str::to_owned),
            owner: None,
        }
    }

    /// Adds an owner check (source file or directory prefix).
    pub fn with_owner(mut self, owner: impl Into<String>) -> Self {
        self.owner = Some(owner.into());
        self
    }
}

/// Explicit migration of a renamed section: `from` -> `to` with a type
/// (`class`) and owner (source file) check.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SectionMigration {
    /// Old section name.
    pub from: String,
    /// New section name.
    pub to: String,
    /// Class token the old section must have (type check).
    pub expected_class: String,
    /// Source file or directory prefix the old section must come from.
    pub owner: String,
}

impl SectionMigration {
    /// Migration `from` -> `to` requiring `expected_class` and `owner`.
    pub fn new(
        from: impl Into<String>,
        to: impl Into<String>,
        expected_class: impl Into<String>,
        owner: impl Into<String>,
    ) -> Self {
        Self {
            from: from.into(),
            to: to.into(),
            expected_class: expected_class.into(),
            owner: owner.into(),
        }
    }
}

/// Versioned manifest of the effective game definitions (see the module
/// documentation).
#[derive(Clone, Debug)]
pub struct GameManifest {
    /// Manifest layout/hash version ([`MANIFEST_VERSION`]).
    pub manifest_version: u32,
    /// Effective class resolution rules version ([`CLASS_RESOLUTION_VERSION`]).
    pub class_resolution_version: u32,
    /// Provider/override priority rules version ([`OVERRIDE_PRIORITY_VERSION`]).
    pub override_priority_version: u32,
    /// Providers in the override order (lowest precedence first).
    pub providers: Vec<ProviderEntry>,
    /// Combined hash of the versions, providers and every section.
    pub hash: u64,
    /// Effective normalized sections by lower-case name (sorted).
    pub sections: BTreeMap<String, SectionDigest>,
    /// Input-file diagnostics, excluded from the hash and from equality.
    pub diagnostics: ManifestDiagnostics,
    /// Migrations applied to this manifest (in order).
    pub migrations: Vec<SectionMigration>,
}

impl PartialEq for GameManifest {
    fn eq(&self, other: &Self) -> bool {
        self.manifest_version == other.manifest_version
            && self.class_resolution_version == other.class_resolution_version
            && self.override_priority_version == other.override_priority_version
            && self.providers == other.providers
            && self.hash == other.hash
            && self.sections == other.sections
            && self.migrations == other.migrations
    }
}

impl Eq for GameManifest {}

impl GameManifest {
    /// The single base provider used by [`GameManifest::build`].
    pub fn base_providers() -> Vec<ProviderEntry> {
        vec![ProviderEntry::base()]
    }

    /// Builds the manifest of an already loaded [`ConfigDb`] with the base
    /// provider only.
    pub fn build(db: &ConfigDb) -> Self {
        Self::build_with_providers(db, Self::base_providers())
    }

    /// Builds the manifest of an already loaded [`ConfigDb`] with an explicit
    /// provider list (for example [`providers_from_vfs`] of a layered
    /// [`Vfs`] with addon content).
    pub fn build_with_providers(db: &ConfigDb, providers: Vec<ProviderEntry>) -> Self {
        let mut sections = BTreeMap::new();
        for name in db.section_names() {
            let items = db.resolved_items(name);
            let (hash, keys) = hash_section(&items);
            let class = items
                .iter()
                .find(|(key, _)| key == "class")
                .map(|(_, value)| normalize_value(value))
                .filter(|value| !value.is_empty());
            sections.insert(
                name.to_owned(),
                SectionDigest {
                    hash,
                    keys,
                    class,
                    source: db.section_source(name).unwrap_or("").to_owned(),
                },
            );
        }
        for (file, &hash) in &db.campaign_files {
            sections.insert(format!("@campaign/{file}"), SectionDigest {
                hash, keys: BTreeMap::from([("content".into(), hash)]),
                class: None, source: file.clone(),
            });
        }
        let diagnostics = ManifestDiagnostics {
            files_scanned: db.stats().files_scanned,
            files_parsed: db.stats().files_parsed,
            error_count: db.stats().errors,
            warning_count: db.stats().warnings,
            errors: db.errors().to_vec(),
            warnings: db.warnings().to_vec(),
        };
        let mut manifest = Self {
            manifest_version: MANIFEST_VERSION,
            class_resolution_version: CLASS_RESOLUTION_VERSION,
            override_priority_version: OVERRIDE_PRIORITY_VERSION,
            providers,
            hash: 0,
            sections,
            diagnostics,
            migrations: Vec::new(),
        };
        manifest.recompute_hash();
        manifest
    }

    /// Loads the config tree under `root` (the installation directory, its
    /// `gamedata` directory or the configs directory; resolved with
    /// [`gwe_assets::resolve_gamedata_path`] so a second `gamedata` segment
    /// is never appended) and builds the base-provider manifest.
    ///
    /// Fails when no `configs/system.ltx` exists under the resolved root.
    pub fn load(root: &Path) -> Result<Self, String> {
        Self::load_with_providers(root, Self::base_providers())
    }

    /// Like [`GameManifest::load`] with an explicit provider list.
    pub fn load_with_providers(root: &Path, providers: Vec<ProviderEntry>) -> Result<Self, String> {
        let gamedata = resolve_gamedata_path(root);
        let Some(configs) = locate_configs_dir(&gamedata) else {
            return Err(format!(
                "configs directory with system.ltx not found under {}",
                gamedata.display()
            ));
        };
        let db = ConfigDb::load_configs_dir(&configs);
        Ok(Self::build_with_providers(&db, providers))
    }

    fn recompute_hash(&mut self) {
        let mut hasher = Fnv1a64::new();
        hasher.update(HASH_DOMAIN);
        hasher.update(&self.manifest_version.to_le_bytes());
        hasher.update(&self.class_resolution_version.to_le_bytes());
        hasher.update(&self.override_priority_version.to_le_bytes());
        hasher.update(&(MAX_INHERITANCE_DEPTH as u32).to_le_bytes());
        hasher.update(&(self.providers.len() as u64).to_le_bytes());
        for provider in &self.providers {
            hasher.update(provider.id.as_bytes());
            hasher.update(&[0]);
            hasher.update(&provider.rank.to_le_bytes());
            hasher.update(&provider.order.to_le_bytes());
            hasher.update(&provider.mount_seq.to_le_bytes());
            hasher.update(provider.rule.as_bytes());
            hasher.update(&[0]);
        }
        hasher.update(&(self.sections.len() as u64).to_le_bytes());
        for (name, digest) in &self.sections {
            hasher.update(name.as_bytes());
            hasher.update(&[0]);
            hasher.update(&digest.hash.to_le_bytes());
        }
        self.hash = hasher.finish();
    }

    /// Effective section digest by name (case-insensitive).
    pub fn section(&self, name: &str) -> Option<&SectionDigest> {
        self.sections.get(&name.trim().to_ascii_lowercase())
    }

    /// Number of effective sections.
    pub fn section_count(&self) -> usize {
        self.sections.len()
    }

    /// `true` when both manifests describe the same effective definitions
    /// (diagnostics and provenance files are ignored).
    pub fn same_definitions(&self, other: &Self) -> bool {
        self == other
    }

    /// `manifest vN <hash>` identity token.
    pub fn hash_line(&self) -> String {
        format!("v{} {:#018x}", self.manifest_version, self.hash)
    }

    /// One-line summary for reports and logs.
    pub fn summary_line(&self) -> String {
        let keys: usize = self.sections.values().map(|digest| digest.keys.len()).sum();
        format!(
            "manifest v{} (class rules v{}, provider priority v{}, {} provider(s)): {} sections, {} keys | hash {:#018x} | errors {} warnings {}",
            self.manifest_version,
            self.class_resolution_version,
            self.override_priority_version,
            self.providers.len(),
            self.sections.len(),
            keys,
            self.hash,
            self.diagnostics.error_count,
            self.diagnostics.warning_count
        )
    }

    /// Difference between `self` (baseline) and `other` (current content).
    pub fn diff(&self, other: &Self) -> ManifestDiff {
        let mut diff = ManifestDiff {
            version_changed: self.manifest_version != other.manifest_version
                || self.class_resolution_version != other.class_resolution_version,
            providers_changed: self.providers != other.providers
                || self.override_priority_version != other.override_priority_version,
            ..ManifestDiff::default()
        };
        for (name, digest) in &other.sections {
            match self.sections.get(name) {
                None => diff.added.push(name.clone()),
                Some(old) if old.hash != digest.hash => {
                    let mut added_keys = Vec::new();
                    let mut removed_keys = Vec::new();
                    let mut changed_keys = Vec::new();
                    for (key, value) in &digest.keys {
                        match old.keys.get(key) {
                            None => added_keys.push(key.clone()),
                            Some(old_value) if old_value != value => changed_keys.push(key.clone()),
                            _ => {}
                        }
                    }
                    for key in old.keys.keys() {
                        if !digest.keys.contains_key(key) {
                            removed_keys.push(key.clone());
                        }
                    }
                    diff.changed.push(SectionChange {
                        section: name.clone(),
                        added_keys,
                        removed_keys,
                        changed_keys,
                    });
                }
                Some(_) => {}
            }
        }
        for name in self.sections.keys() {
            if !other.sections.contains_key(name) {
                diff.removed.push(name.clone());
            }
        }
        diff
    }

    /// Checks `required` sections of this manifest against `baseline`:
    ///
    /// * an unknown required section is refused with the list of differences
    ///   from `baseline` and rename candidates (sections added relative to the
    ///   baseline with the same class — declare a [`SectionMigration`]);
    /// * a class or owner mismatch is refused with the actual and expected
    ///   values.
    ///
    /// The error is a readable refusal: `game definitions manifest refused:
    /// ... | ... | differences vs baseline: ...`.
    pub fn require_sections(
        &self,
        baseline: &Self,
        required: &[RequiredSection],
    ) -> Result<(), String> {
        let diff = baseline.diff(self);
        let mut problems: Vec<String> = Vec::new();
        for requirement in required {
            match self.section(&requirement.section) {
                None => {
                    let mut message = format!(
                        "unknown required section '{}'",
                        requirement.section.trim().to_ascii_lowercase()
                    );
                    let expected_class = requirement
                        .class
                        .clone()
                        .or_else(|| baseline.section(&requirement.section).and_then(|d| d.class.clone()));
                    if baseline.section(&requirement.section).is_some() {
                        let candidates: Vec<String> = diff
                            .added
                            .iter()
                            .filter(|name| match (expected_class.as_deref(), self.section(name)) {
                                (Some(expected), Some(digest)) => digest
                                    .class
                                    .as_deref()
                                    .is_some_and(|actual| actual.eq_ignore_ascii_case(expected)),
                                _ => false,
                            })
                            .map(|name| format!("'{name}'"))
                            .collect();
                        if !candidates.is_empty() {
                            message.push_str(&format!(
                                " (renamed? candidate(s) {}: declare an explicit SectionMigration)",
                                candidates.join(", ")
                            ));
                        }
                    }
                    problems.push(message);
                }
                Some(digest) => {
                    if let Some(expected) = &requirement.class {
                        match digest.class.as_deref() {
                            Some(actual) if actual.eq_ignore_ascii_case(expected.trim()) => {}
                            Some(actual) => problems.push(format!(
                                "section '{}' has class '{actual}', required '{}'",
                                requirement.section, expected
                            )),
                            None => problems.push(format!(
                                "section '{}' has no class, required '{}'",
                                requirement.section, expected
                            )),
                        }
                    }
                    if let Some(owner) = &requirement.owner {
                        if !owner_matches(&digest.source, owner) {
                            problems.push(format!(
                                "section '{}' is provided by '{}', required owner '{owner}'",
                                requirement.section, digest.source
                            ));
                        }
                    }
                }
            }
        }
        if problems.is_empty() {
            return Ok(());
        }
        let mut message = format!(
            "game definitions manifest refused: {} | manifest {} ({})",
            problems.join("; "),
            self.hash_line(),
            diff.summary_line()
        );
        let lines = diff.report_lines(8);
        if !lines.is_empty() {
            message.push_str(&format!(" | differences vs baseline: {}", lines.join("; ")));
        }
        Err(message)
    }

    /// Explicitly migrates a renamed section: moves the section digest from
    /// `migration.from` to `migration.to` after checking its class (type) and
    /// owner (source file or directory prefix). Applying the same migration
    /// twice is a no-op; a missing source, an existing target or a failed
    /// check leaves the manifest unchanged and returns the reason.
    pub fn migrate_section(&mut self, migration: &SectionMigration) -> Result<(), String> {
        let from = migration.from.trim().to_ascii_lowercase();
        let to = migration.to.trim().to_ascii_lowercase();
        if from.is_empty() || to.is_empty() || from == to {
            return Err(format!(
                "invalid section migration '{from}' -> '{to}': both names must be non-empty and different"
            ));
        }
        if self
            .migrations
            .iter()
            .any(|applied| applied.from.eq_ignore_ascii_case(&from) && applied.to.eq_ignore_ascii_case(&to))
        {
            return Ok(());
        }
        if self.sections.contains_key(&to) {
            return Err(format!(
                "cannot migrate section '{from}' -> '{to}': target section '{to}' already exists"
            ));
        }
        let Some(digest) = self.sections.get(&from).cloned() else {
            return Err(format!(
                "cannot migrate section '{from}' -> '{to}': old section '{from}' does not exist in the manifest"
            ));
        };
        match digest.class.as_deref() {
            Some(actual) if actual.eq_ignore_ascii_case(migration.expected_class.trim()) => {}
            Some(actual) => {
                return Err(format!(
                    "cannot migrate section '{from}' -> '{to}': section '{from}' has class '{actual}', expected '{}'",
                    migration.expected_class
                ))
            }
            None => {
                return Err(format!(
                    "cannot migrate section '{from}' -> '{to}': section '{from}' has no class, expected '{}'",
                    migration.expected_class
                ))
            }
        }
        if !owner_matches(&digest.source, &migration.owner) {
            return Err(format!(
                "cannot migrate section '{from}' -> '{to}': section '{from}' is provided by '{}', expected owner '{}'",
                digest.source, migration.owner
            ));
        }
        self.sections.remove(&from);
        self.sections.insert(to.clone(), digest);
        self.migrations.push(SectionMigration {
            from,
            to,
            expected_class: migration.expected_class.trim().to_owned(),
            owner: migration.owner.trim().to_owned(),
        });
        self.recompute_hash();
        Ok(())
    }

    /// Applies a list of migrations atomically: on the first failure the
    /// manifest is left unchanged.
    pub fn migrate_sections(&mut self, migrations: &[SectionMigration]) -> Result<(), String> {
        let mut next = self.clone();
        for migration in migrations {
            next.migrate_section(migration)?;
        }
        *self = next;
        Ok(())
    }

    /// Writes the manifest report (summary + diagnostics) into `out`.
    pub fn report_lines(&self) -> Vec<String> {
        let mut lines = vec![self.summary_line()];
        if !self.diagnostics.errors.is_empty() {
            lines.push(format!("errors: {}", self.diagnostics.errors.join(" | ")));
        }
        if !self.diagnostics.warnings.is_empty() {
            lines.push(format!("warnings: {}", self.diagnostics.warnings.join(" | ")));
        }
        lines
    }
}

/// `true` when the source file (virtual path under the configs root) belongs
/// to `owner` — the owner is either the exact file or a directory prefix of
/// it (separators unified, case-insensitive).
fn owner_matches(source: &str, owner: &str) -> bool {
    let source = source.replace('\\', "/").to_ascii_lowercase();
    let owner = owner
        .replace('\\', "/")
        .trim_matches('/')
        .to_ascii_lowercase();
    if owner.is_empty() || source.is_empty() {
        return false;
    }
    source == owner || source.starts_with(&format!("{owner}/"))
}

/// Shared cache of one computed manifest, so the network identity and the
/// save fingerprint of one application run can reuse the same result
/// instead of loading the config tree twice. Computed on first use and
/// cleared explicitly when the content changes (`invalidate`).
#[derive(Clone, Default)]
pub struct ManifestCache {
    inner: Arc<RwLock<Option<Arc<GameManifest>>>>,
}

impl ManifestCache {
    /// Empty cache.
    pub fn new() -> Self {
        Self::default()
    }

    /// Cached manifest, when already computed.
    pub fn get(&self) -> Option<Arc<GameManifest>> {
        self.inner
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// Returns the cached manifest or loads it from `root` (installation
    /// directory or its `gamedata` directory).
    pub fn get_or_load(&self, root: &Path) -> Result<Arc<GameManifest>, String> {
        if let Some(cached) = self.get() {
            return Ok(cached);
        }
        let manifest = Arc::new(GameManifest::load(root)?);
        let mut slot = self
            .inner
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(cached) = slot.as_ref() {
            return Ok(Arc::clone(cached));
        }
        *slot = Some(Arc::clone(&manifest));
        Ok(manifest)
    }

    /// Stores an already computed manifest and returns the shared handle.
    pub fn set(&self, manifest: GameManifest) -> Arc<GameManifest> {
        let manifest = Arc::new(manifest);
        *self
            .inner
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(Arc::clone(&manifest));
        manifest
    }

    /// Drops the cached manifest (content or root changed).
    pub fn invalidate(&self) {
        *self
            .inner
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
    }
}
