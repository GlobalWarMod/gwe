//! Community catalog and directed relations (plan 78, D1–D2).
//!
//! # What is loaded
//!
//! The GlobalWar content keeps faction relations in `configs/creatures/`:
//!
//! * `game_relations.ltx` — `[game_relations]`: the ordered `communities`
//!   list (`name, team` pairs; 86 communities including the 41 `actor_*`
//!   variants), `attitude_neutal_threshold` (the typo is in the data) and
//!   `attitude_friend_threshold`;
//! * `relations/<faction>.ltx` — one document per faction (44 files), each a
//!   single `[<faction>]` section with `<other> = <value>` keys (787 directed
//!   pairs in the base data). Missing pairs mean `0` and relations are
//!   **asymmetric**: `arena_enemy -> dead = -4000` while `dead -> arena_enemy`
//!   is absent (`0`), so the matrix must never be mirrored;
//! * `game_relations_custom.ltx` — local overrides managed by the faction
//!   editor, loaded separately from the base and applied explicitly after it
//!   ([`CommunityCatalog::apply_custom_relations`]).
//!
//! # Why a separate loader
//!
//! [`crate::ConfigDb`] merges every section with the same name across all
//! documents (`merge_section`), so `[actor]` from `creatures/actor.ltx` and
//! `creatures/relations/actor.ltx` end up in one section. The catalog loads
//! every document by path and keeps its own sections: each community and each
//! relation pair records the source document ([`Community::source`],
//! [`RelationEntry::source`]) and the local section key
//! ([`Community::section`], [`RelationEntry::section`]).
//!
//! # Stable keys and version
//!
//! * [`Community::id`] is the compact local index built at load time; it is
//!   never a save key.
//! * [`Community::save_key`] is the namespaced stable name
//!   (`gw.relations.community:<name>`); a save referencing a community that
//!   is absent after a mod was removed resolves to an explicit
//!   [`RelationLookupError::UnknownSaveKey`] instead of silently aliasing
//!   another faction ([`CommunityCatalog::community_by_save_key`]).
//! * [`CommunityCatalog::version`] is a deterministic FNV-1a hash of the
//!   final catalog content (rules, communities, directed pairs) so all
//!   clients can compare the version of the catalog they loaded.
//!
//! # Diagnostics
//!
//! Duplicate community names/teams, malformed list entries, duplicate pair
//! definitions, unknown pair endpoints, non-numeric and out-of-range relation
//! values are reported in [`CommunityCatalog::diagnostics`]; invalid data is
//! skipped, never guessed.
//!
//! # Goodwill and attitude (D2)
//!
//! [`Goodwill`] is a 64-bit signed value limited per adjustment to
//! `-8000..=1000`; the base community relation (`-4000..=4000`) is **not**
//! clamped by the goodwill limits. [`RelationRules::classify`] turns an
//! attitude value into [`Attitude`]: strictly below `neutral_threshold` is
//! enemy, at or above `friend_threshold` is friend, the rest is neutral
//! (with the real thresholds: `-1001` enemy, `-1000`/`-999` neutral, `999`
//! neutral, `1000`/`1001` friend). [`RelationRules::is_hostile`] is the
//! separate strategic check: at or below the enmity boundary (`-1000`) a
//! state of war is possible. [`RelationRuleSnapshot`] publishes an immutable
//! rules version for one tick.
//!
//! Out of scope here: `[monster_communities]` / `[monster_relations]` (parsed
//! separately by the monster ALife rules), reputation/rank components and
//! combat integration.

use std::collections::BTreeMap;
use std::fmt;
use std::path::Path;
use std::sync::Arc;

use gwe_assets::{AssetError, AssetRoot, LtxDocument};

/// Virtual path (relative to the configs directory) of the community list and
/// attitude thresholds document.
pub const GAME_RELATIONS_PATH: &str = "creatures/game_relations.ltx";
/// Virtual directory of the per-faction directed relation documents.
pub const RELATIONS_DIR: &str = "creatures/relations";
/// Virtual path of the optional local override document.
pub const CUSTOM_RELATIONS_PATH: &str = "creatures/game_relations_custom.ltx";

/// Inclusive bounds of a base community-to-community relation value.
pub const RELATION_VALUE_MIN: i32 = -4000;
/// Inclusive bounds of a base community-to-community relation value.
pub const RELATION_VALUE_MAX: i32 = 4000;

/// Namespace prefix of the stable community save key.
pub const COMMUNITY_SAVE_NAMESPACE: &str = "gw.relations.community";

/// Errors of loading a relation catalog document.
#[derive(Debug)]
pub enum RelationCatalogError {
    /// No configs directory (`system.ltx`) was found under the root.
    ConfigsDirNotFound(String),
    /// A required document could not be read or parsed.
    Document {
        /// Virtual path of the document.
        path: String,
        /// Underlying error message.
        message: String,
    },
    /// `[game_relations] communities` is missing or empty.
    NoCommunities {
        /// Virtual path of the document.
        source: String,
    },
}

impl fmt::Display for RelationCatalogError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            RelationCatalogError::ConfigsDirNotFound(root) => {
                write!(f, "configs directory with system.ltx not found under '{root}'")
            }
            RelationCatalogError::Document { path, message } => {
                write!(f, "{path}: {message}")
            }
            RelationCatalogError::NoCommunities { source } => {
                write!(f, "{source}: [game_relations] communities list is missing")
            }
        }
    }
}

impl std::error::Error for RelationCatalogError {}

impl From<AssetError> for RelationCatalogError {
    fn from(err: AssetError) -> Self {
        RelationCatalogError::Document {
            path: String::new(),
            message: err.to_string(),
        }
    }
}

/// Errors of a name / save key lookup in the catalog.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RelationLookupError {
    /// The community name is not in the catalog.
    UnknownCommunity {
        /// Lower-case name that was requested.
        name: String,
    },
    /// The save key is not in the catalog (e.g. the mod that defined it is
    /// no longer loaded).
    UnknownSaveKey {
        /// The key that was requested.
        key: String,
    },
}

impl fmt::Display for RelationLookupError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            RelationLookupError::UnknownCommunity { name } => {
                write!(f, "unknown community '{name}'")
            }
            RelationLookupError::UnknownSaveKey { key } => {
                write!(f, "unknown community save key '{key}'")
            }
        }
    }
}

impl std::error::Error for RelationLookupError {}

/// Compact local community index (the position in the loaded community list).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct CommunityId(pub u16);

impl CommunityId {
    /// Raw dense index.
    pub fn index(self) -> usize {
        self.0 as usize
    }
}

/// One community of the catalog.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Community {
    /// Compact local index (built at load time; not a save key).
    pub id: CommunityId,
    /// Lower-case community name (`stalker`, `actor_stalker`, `faction_1`, ...).
    pub name: String,
    /// Team number from the `communities` list (`name, team`).
    pub team: u16,
    /// Stable namespaced save key (`gw.relations.community:<name>`).
    pub save_key: String,
    /// Virtual path of the document that declared the community.
    pub source: String,
    /// Local section key of that document (e.g. `game_relations`).
    pub section: String,
}

/// One directed relation pair of the catalog.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RelationEntry {
    /// Source community local index.
    pub from: CommunityId,
    /// Target community local index.
    pub to: CommunityId,
    /// Source community name.
    pub from_name: String,
    /// Target community name.
    pub to_name: String,
    /// Relation value (`-4000..=4000`).
    pub value: i32,
    /// Virtual path of the document that declared the pair.
    pub source: String,
    /// Local section key of that document (e.g. `arena_enemy`).
    pub section: String,
}

/// Bookkeeping of one loaded catalog document (the local sections it held).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CatalogDocumentInfo {
    /// Virtual path of the document.
    pub source: String,
    /// Local section keys in document order (never merged with other files).
    pub sections: Vec<String>,
    /// Number of relation pairs accepted from this document.
    pub relations: usize,
}

/// Diagnostic emitted while building the catalog.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CatalogDiagnostic {
    /// The same community name appears more than once.
    DuplicateCommunity {
        /// Community name.
        name: String,
        /// Document of the duplicate.
        source: String,
        /// Section of the duplicate.
        section: String,
    },
    /// Two communities claim the same team number.
    DuplicateTeam {
        /// Duplicated team number.
        team: u16,
        /// Community that claimed it again.
        name: String,
        /// Community that already owned it.
        first: String,
        /// Document of the duplicate.
        source: String,
        /// Section of the duplicate.
        section: String,
    },
    /// A `name, team` entry of the `communities` list is malformed.
    MalformedCommunityEntry {
        /// Raw entry text.
        entry: String,
        /// Document of the list.
        source: String,
        /// Section of the list.
        section: String,
    },
    /// A pair `from -> to` is defined more than once; the later value wins.
    DuplicateRelation {
        /// Source community.
        from: String,
        /// Target community.
        to: String,
        /// Document of the later definition.
        source: String,
        /// Section of the later definition.
        section: String,
    },
    /// A relation pair names a community that is not in the catalog.
    UnknownRelationEnd {
        /// Source name as written.
        from: String,
        /// Target name as written.
        to: String,
        /// The unknown name.
        unknown: String,
        /// Document of the pair.
        source: String,
        /// Section of the pair.
        section: String,
    },
    /// A relation value is not an integer.
    MalformedRelationValue {
        /// Source community.
        from: String,
        /// Target community.
        to: String,
        /// Raw value text.
        value: String,
        /// Document of the pair.
        source: String,
        /// Section of the pair.
        section: String,
    },
    /// A relation value is outside [`RELATION_VALUE_MIN`]..=[`RELATION_VALUE_MAX`].
    RelationOutOfRange {
        /// Source community.
        from: String,
        /// Target community.
        to: String,
        /// Rejected value.
        value: i32,
        /// Document of the pair.
        source: String,
        /// Section of the pair.
        section: String,
    },
    /// A threshold key is not an integer.
    InvalidRuleValue {
        /// Config key (`attitude_neutal_threshold`, ...).
        key: String,
        /// Raw value text.
        value: String,
        /// Document of the rule.
        source: String,
        /// Section of the rule.
        section: String,
    },
    /// The thresholds contradict each other (neutral must be below friend).
    InvalidRuleOrder {
        /// Neutral threshold value.
        neutral_threshold: i32,
        /// Friend threshold value.
        friend_threshold: i32,
    },
}

impl CatalogDiagnostic {
    /// Human-readable one-line description.
    pub fn message(&self) -> String {
        match self {
            CatalogDiagnostic::DuplicateCommunity {
                name,
                source,
                section,
            } => format!("{source} [{section}]: duplicate community '{name}'"),
            CatalogDiagnostic::DuplicateTeam {
                team,
                name,
                first,
                source,
                section,
            } => format!(
                "{source} [{section}]: community '{name}' reuses team {team} of '{first}'"
            ),
            CatalogDiagnostic::MalformedCommunityEntry {
                entry,
                source,
                section,
            } => format!("{source} [{section}]: malformed community entry '{entry}'"),
            CatalogDiagnostic::DuplicateRelation {
                from,
                to,
                source,
                section,
            } => format!("{source} [{section}]: duplicate relation {from} -> {to}"),
            CatalogDiagnostic::UnknownRelationEnd {
                from,
                to,
                unknown,
                source,
                section,
            } => format!(
                "{source} [{section}]: relation {from} -> {to} names unknown community '{unknown}'"
            ),
            CatalogDiagnostic::MalformedRelationValue {
                from,
                to,
                value,
                source,
                section,
            } => format!(
                "{source} [{section}]: relation {from} -> {to} has non-integer value '{value}'"
            ),
            CatalogDiagnostic::RelationOutOfRange {
                from,
                to,
                value,
                source,
                section,
            } => format!(
                "{source} [{section}]: relation {from} -> {to} value {value} is outside {RELATION_VALUE_MIN}..={RELATION_VALUE_MAX}"
            ),
            CatalogDiagnostic::InvalidRuleValue {
                key,
                value,
                source,
                section,
            } => format!("{source} [{section}]: rule {key} has non-integer value '{value}'"),
            CatalogDiagnostic::InvalidRuleOrder {
                neutral_threshold,
                friend_threshold,
            } => format!(
                "attitude thresholds are inconsistent: neutral {neutral_threshold} must be below friend {friend_threshold}"
            ),
        }
    }
}

impl fmt::Display for CatalogDiagnostic {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message())
    }
}

/// Personal goodwill adjustment (`personal_goodwill` / `community_goodwill`),
/// a 64-bit value limited to `-8000..=1000` (plan 78/D2). The limit applies
/// to the adjustment, never to the base community relation (±4000).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct Goodwill(i64);

impl Goodwill {
    /// Lower bound of a goodwill adjustment.
    pub const MIN: i64 = -8000;
    /// Upper bound of a goodwill adjustment.
    pub const MAX: i64 = 1000;
    /// Neutral adjustment.
    pub const ZERO: Goodwill = Goodwill(0);

    /// Builds an adjustment inside `MIN..=MAX` (`None` outside the contract).
    pub fn try_new(value: i64) -> Option<Self> {
        (Self::MIN..=Self::MAX).contains(&value).then_some(Self(value))
    }

    /// Builds an adjustment, clamping it into `MIN..=MAX`.
    pub fn clamped(value: i64) -> Self {
        Self(value.clamp(Self::MIN, Self::MAX))
    }

    /// Raw 64-bit value.
    pub fn raw(self) -> i64 {
        self.0
    }

    /// Adds a delta, keeping the result inside the goodwill limits and
    /// rejecting 64-bit overflow (`None` when the delta does not fit).
    pub fn checked_add(self, delta: i64) -> Option<Self> {
        let sum = self.0.checked_add(delta)?;
        Self::try_new(sum)
    }

    /// Adds a delta, saturating at the goodwill limits.
    pub fn saturating_add(self, delta: i64) -> Self {
        Self(self.0.saturating_add(delta).clamp(Self::MIN, Self::MAX))
    }
}

/// The personal adjustments passed to [`attitude`] on top of the base
/// community relation. Each component is bounded by [`Goodwill`]'s contract.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct PersonalAdjustments {
    /// `personal_goodwill`: how the observer personally treats the target.
    pub personal: Goodwill,
    /// `community_goodwill`: how the observer's community treats that member.
    pub community: Goodwill,
}

impl PersonalAdjustments {
    /// No personal adjustments (base community relation only).
    pub const NONE: PersonalAdjustments = PersonalAdjustments {
        personal: Goodwill::ZERO,
        community: Goodwill::ZERO,
    };

    /// Adjustments from the two goodwill components.
    pub fn new(personal: Goodwill, community: Goodwill) -> Self {
        Self {
            personal,
            community,
        }
    }

    /// Sum of the adjustments as a 64-bit value (no clamping of the base).
    pub fn total(self) -> i64 {
        self.personal.raw() + self.community.raw()
    }
}

/// Attitude of one side towards the other.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Attitude {
    /// Strictly below the neutral threshold (`attitude < attitude_neutal_threshold`).
    Enemy,
    /// Between the thresholds (`neutral_threshold <= attitude < friend_threshold`).
    Neutral,
    /// At or above the friend threshold (`attitude >= attitude_friend_threshold`).
    Friend,
}

/// Thresholds and goodwill limits of the relation rules.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RelationRules {
    /// `attitude_neutal_threshold` (spelled with the typo of the data file).
    pub neutral_threshold: i32,
    /// `attitude_friend_threshold`.
    pub friend_threshold: i32,
    /// Lower bound of every goodwill adjustment.
    pub goodwill_min: i64,
    /// Upper bound of every goodwill adjustment.
    pub goodwill_max: i64,
}

impl Default for RelationRules {
    fn default() -> Self {
        Self {
            neutral_threshold: Self::DEFAULT_NEUTRAL_THRESHOLD,
            friend_threshold: Self::DEFAULT_FRIEND_THRESHOLD,
            goodwill_min: Goodwill::MIN,
            goodwill_max: Goodwill::MAX,
        }
    }
}

impl RelationRules {
    /// Default `attitude_neutal_threshold` (`-1000`).
    pub const DEFAULT_NEUTRAL_THRESHOLD: i32 = -1000;
    /// Default `attitude_friend_threshold` (`1000`).
    pub const DEFAULT_FRIEND_THRESHOLD: i32 = 1000;
    /// Enmity boundary: at or below `-1000` GW treats it as war (see
    /// `scripts/game_relations.script` `ENEMIES = -1000`).
    pub const ENMITY_BOUNDARY: i32 = -1000;

    /// Classifies an attitude value (base relation plus personal
    /// adjustments): enemy below the neutral threshold, friend at or above
    /// the friend threshold, neutral otherwise.
    pub fn classify(&self, attitude: i64) -> Attitude {
        if attitude < i64::from(self.neutral_threshold) {
            Attitude::Enemy
        } else if attitude >= i64::from(self.friend_threshold) {
            Attitude::Friend
        } else {
            Attitude::Neutral
        }
    }

    /// Strategic conflict check, separate from the personal perception
    /// classification: hostile at or below the neutral/enmity boundary
    /// (`-1000` included — the GW scripts may already be at war there).
    pub fn is_hostile(&self, attitude: i64) -> bool {
        attitude <= i64::from(self.neutral_threshold)
    }
}

/// Fully loaded community catalog (see the module documentation).
#[derive(Debug, Clone, PartialEq)]
pub struct CommunityCatalog {
    communities: Vec<Community>,
    by_name: BTreeMap<String, CommunityId>,
    relations: BTreeMap<(u16, u16), RelationEntry>,
    documents: Vec<CatalogDocumentInfo>,
    diagnostics: Vec<CatalogDiagnostic>,
    rules: RelationRules,
    version: u64,
}

impl CommunityCatalog {
    /// Loads the catalog from an asset root opened at the configs directory
    /// (`creatures/game_relations.ltx` + every `creatures/relations/*.ltx`).
    /// The local override file is **not** applied here.
    pub fn load(assets: &AssetRoot) -> Result<Self, RelationCatalogError> {
        let mut builder = CatalogBuilder::new();
        builder.load_base(assets)?;
        Ok(builder.finish())
    }

    /// Loads the catalog from a game / gamedata / configs directory (the
    /// same roots [`crate::ConfigDb::load`] accepts).
    pub fn load_from_root(root: &Path) -> Result<Self, RelationCatalogError> {
        let dir = crate::locate_configs_dir(root).ok_or_else(|| {
            RelationCatalogError::ConfigsDirNotFound(root.display().to_string())
        })?;
        let assets = AssetRoot::open(&dir).map_err(|e| RelationCatalogError::Document {
            path: dir.display().to_string(),
            message: e.to_string(),
        })?;
        Self::load(&assets)
    }

    /// Loads the optional local override document
    /// (`creatures/game_relations_custom.ltx`) if it exists and applies it
    /// after the base catalog. Returns the diagnostics of the applied file
    /// (`NotFound` is not an error: an empty list is returned).
    pub fn apply_custom_relations(
        &mut self,
        assets: &AssetRoot,
    ) -> Result<Vec<CatalogDiagnostic>, RelationCatalogError> {
        let text = match assets.read_text(CUSTOM_RELATIONS_PATH) {
            Ok(text) => text,
            Err(AssetError::NotFound(_)) => return Ok(Vec::new()),
            Err(err) => {
                return Err(RelationCatalogError::Document {
                    path: CUSTOM_RELATIONS_PATH.to_owned(),
                    message: err.to_string(),
                })
            }
        };
        let doc = LtxDocument::parse(&text);
        Ok(self.apply_relations_document(CUSTOM_RELATIONS_PATH, &doc))
    }

    /// Applies one explicit relations document (e.g. the local override file
    /// or a build override) on top of the catalog. Later documents override
    /// earlier values for the same directed pair; duplicate definitions are
    /// diagnosed. Returns the diagnostics produced by this document.
    pub fn apply_relations_document(
        &mut self,
        source: &str,
        doc: &LtxDocument,
    ) -> Vec<CatalogDiagnostic> {
        let mut produced = Vec::new();
        let mut applied = 0usize;
        let mut section_keys = Vec::new();
        for section in doc.sections() {
            section_keys.push(section.name.clone());
            let from = section.name.to_ascii_lowercase();
            for (key, value) in section.items() {
                let to = key.trim().to_ascii_lowercase();
                let raw_value = value.trim();
                let parsed = raw_value.parse::<i32>();
                let value = match parsed {
                    Ok(value) => value,
                    Err(_) => {
                        produced.push(CatalogDiagnostic::MalformedRelationValue {
                            from: from.clone(),
                            to: to.clone(),
                            value: raw_value.to_owned(),
                            source: source.to_owned(),
                            section: section.name.clone(),
                        });
                        continue;
                    }
                };
                let from_id = self.by_name.get(&from).copied();
                let to_id = self.by_name.get(&to).copied();
                if from_id.is_none() || to_id.is_none() {
                    let unknown = if from_id.is_none() {
                        from.clone()
                    } else {
                        to.clone()
                    };
                    produced.push(CatalogDiagnostic::UnknownRelationEnd {
                        from: from.clone(),
                        to: to.clone(),
                        unknown,
                        source: source.to_owned(),
                        section: section.name.clone(),
                    });
                    continue;
                }
                let (from_id, to_id) = (from_id.unwrap(), to_id.unwrap());
                if !(RELATION_VALUE_MIN..=RELATION_VALUE_MAX).contains(&value) {
                    produced.push(CatalogDiagnostic::RelationOutOfRange {
                        from: from.clone(),
                        to: to.clone(),
                        value,
                        source: source.to_owned(),
                        section: section.name.clone(),
                    });
                    continue;
                }
                if self.relations.contains_key(&(from_id.0, to_id.0)) {
                    produced.push(CatalogDiagnostic::DuplicateRelation {
                        from: from.clone(),
                        to: to.clone(),
                        source: source.to_owned(),
                        section: section.name.clone(),
                    });
                }
                self.relations.insert(
                    (from_id.0, to_id.0),
                    RelationEntry {
                        from: from_id,
                        to: to_id,
                        from_name: from.clone(),
                        to_name: to.clone(),
                        value,
                        source: source.to_owned(),
                        section: section.name.clone(),
                    },
                );
                applied += 1;
            }
        }
        self.documents.push(CatalogDocumentInfo {
            source: source.to_owned(),
            sections: section_keys,
            relations: applied,
        });
        self.version = self.compute_version();
        self.diagnostics.extend(produced.clone());
        produced
    }

    /// Catalog content version (deterministic FNV-1a of rules, communities
    /// and directed pairs — independent of the installation paths).
    pub fn version(&self) -> u64 {
        self.version
    }

    /// Version as a 16-digit lower-case hex string.
    pub fn version_hex(&self) -> String {
        format!("{:016x}", self.version)
    }

    /// Thresholds and goodwill limits loaded from the config.
    pub fn rules(&self) -> &RelationRules {
        &self.rules
    }

    /// Communities in load (list) order.
    pub fn communities(&self) -> &[Community] {
        &self.communities
    }

    /// Community by name (ASCII case-insensitive).
    pub fn community(&self, name: &str) -> Option<&Community> {
        let key = name.trim().to_ascii_lowercase();
        self.by_name.get(&key).map(|id| &self.communities[id.index()])
    }

    /// Community by local dense id.
    pub fn community_by_id(&self, id: CommunityId) -> Option<&Community> {
        self.communities.get(id.index())
    }

    /// Community by its stable namespaced save key.
    pub fn community_by_save_key(&self, key: &str) -> Result<&Community, RelationLookupError> {
        self.communities
            .iter()
            .find(|c| c.save_key == key)
            .ok_or_else(|| RelationLookupError::UnknownSaveKey {
                key: key.to_owned(),
            })
    }

    /// All directed relation pairs ordered by `(from, to)` local ids.
    pub fn relation_entries(&self) -> impl Iterator<Item = &RelationEntry> {
        self.relations.values()
    }

    /// Number of explicitly defined directed pairs.
    pub fn relation_count(&self) -> usize {
        self.relations.len()
    }

    /// Documents loaded into the catalog, in application order.
    pub fn documents(&self) -> &[CatalogDocumentInfo] {
        &self.documents
    }

    /// Diagnostics gathered while loading / applying documents.
    pub fn diagnostics(&self) -> &[CatalogDiagnostic] {
        &self.diagnostics
    }

    /// Directed base relation pair `from -> to` (`None` when neither the
    /// exact pair nor its `actor_`-stripped fallback is explicitly defined).
    /// The lookup is asymmetric: no mirroring is performed.
    pub fn relation_entry(&self, from: &str, to: &str) -> Option<&RelationEntry> {
        let (from_id, to_id) = self.resolve_pair_ids(from, to)?;
        self.relations.get(&(from_id.0, to_id.0))
    }

    /// Directed base relation value `from -> to`; `Some(0)` when both
    /// communities exist but the pair is not defined (missing = neutral),
    /// `None` when a name is unknown.
    pub fn relation_value(&self, from: &str, to: &str) -> Option<i32> {
        let (from_id, to_id) = self.resolve_pair_ids(from, to)?;
        Some(
            self.relations
                .get(&(from_id.0, to_id.0))
                .map_or(0, |e| e.value),
        )
    }

    /// Resolves a directed pair: exact names first, then the `actor_*`
    /// fallback (actor variants use the base community relations, as the
    /// relation documents state). Returns `None` when a name is unknown.
    fn resolve_pair_ids(&self, from: &str, to: &str) -> Option<(CommunityId, CommunityId)> {
        let from_key = from.trim().to_ascii_lowercase();
        let to_key = to.trim().to_ascii_lowercase();
        let from_id = *self.by_name.get(&from_key)?;
        let to_id = *self.by_name.get(&to_key)?;
        let key = (from_id.0, to_id.0);
        if self.relations.contains_key(&key) {
            return Some((from_id, to_id));
        }
        let base_from = from_key.strip_prefix("actor_").unwrap_or(&from_key);
        let base_to = to_key.strip_prefix("actor_").unwrap_or(&to_key);
        if let (Some(&f), Some(&t)) = (self.by_name.get(base_from), self.by_name.get(base_to)) {
            if self.relations.contains_key(&(f.0, t.0)) {
                return Some((f, t));
            }
        }
        Some((from_id, to_id))
    }

    fn compute_version(&self) -> u64 {
        const FNV_OFFSET: u64 = 0xcbf29ce484222325;
        const FNV_PRIME: u64 = 0x00000100000001b3;
        fn feed(hash: &mut u64, bytes: &[u8]) {
            for &b in bytes {
                *hash ^= u64::from(b);
                *hash = hash.wrapping_mul(FNV_PRIME);
            }
        }
        let mut hash = FNV_OFFSET;
        feed(&mut hash, b"gwe.relations.catalog.v1");
        feed(&mut hash, &self.rules.neutral_threshold.to_le_bytes());
        feed(&mut hash, &self.rules.friend_threshold.to_le_bytes());
        feed(&mut hash, &self.rules.goodwill_min.to_le_bytes());
        feed(&mut hash, &self.rules.goodwill_max.to_le_bytes());
        for c in &self.communities {
            feed(&mut hash, &[0xff]);
            feed(&mut hash, c.name.as_bytes());
            feed(&mut hash, &c.team.to_le_bytes());
        }
        for e in self.relations.values() {
            feed(&mut hash, &[0xfe]);
            feed(&mut hash, e.from_name.as_bytes());
            feed(&mut hash, &[0xfd]);
            feed(&mut hash, e.to_name.as_bytes());
            feed(&mut hash, &e.value.to_le_bytes());
        }
        hash
    }
}

/// Builder for [`CommunityCatalog`]: loads documents in explicit order.
struct CatalogBuilder {
    catalog: CommunityCatalog,
    teams: BTreeMap<u16, String>,
}

impl CatalogBuilder {
    fn new() -> Self {
        Self {
            catalog: CommunityCatalog {
                communities: Vec::new(),
                by_name: BTreeMap::new(),
                relations: BTreeMap::new(),
                documents: Vec::new(),
                diagnostics: Vec::new(),
                rules: RelationRules::default(),
                version: 0,
            },
            teams: BTreeMap::new(),
        }
    }

    /// Loads the base documents: `game_relations.ltx` (communities and rules)
    /// then every `relations/*.ltx` in sorted path order, each document on
    /// its own.
    fn load_base(&mut self, assets: &AssetRoot) -> Result<(), RelationCatalogError> {
        let doc = LtxDocument::load(assets, GAME_RELATIONS_PATH).map_err(|e| {
            RelationCatalogError::Document {
                path: GAME_RELATIONS_PATH.to_owned(),
                message: e.to_string(),
            }
        })?;
        self.apply_game_relations(&doc)?;

        let mut files: Vec<String> = assets
            .list_dir(RELATIONS_DIR)
            .map_err(|e| RelationCatalogError::Document {
                path: RELATIONS_DIR.to_owned(),
                message: e.to_string(),
            })?
            .into_iter()
            .filter(|name| !name.ends_with('/') && name.to_ascii_lowercase().ends_with(".ltx"))
            .collect();
        files.sort();
        for name in files {
            let path = format!("{RELATIONS_DIR}/{name}");
            let doc = LtxDocument::load(assets, &path).map_err(|e| {
                RelationCatalogError::Document {
                    path: path.clone(),
                    message: e.to_string(),
                }
            })?;
            self.catalog.apply_relations_document(&path, &doc);
        }
        Ok(())
    }

    fn apply_game_relations(&mut self, doc: &LtxDocument) -> Result<(), RelationCatalogError> {
        let sections: Vec<String> = doc.sections().iter().map(|s| s.name.clone()).collect();
        let section = doc
            .section("game_relations")
            .ok_or_else(|| RelationCatalogError::NoCommunities {
                source: GAME_RELATIONS_PATH.to_owned(),
            })?;

        // Thresholds (`attitude_neutal_threshold` keeps the data typo).
        let mut rules = RelationRules::default();
        for (key, slot) in [
            ("attitude_neutal_threshold", 0usize),
            ("attitude_friend_threshold", 1usize),
        ] {
            let Some(raw) = section.get(key) else {
                continue;
            };
            match raw.trim().parse::<i32>() {
                Ok(value) if slot == 0 => rules.neutral_threshold = value,
                Ok(value) => rules.friend_threshold = value,
                Err(_) => self.catalog.diagnostics.push(
                    CatalogDiagnostic::InvalidRuleValue {
                        key: key.to_owned(),
                        value: raw.trim().to_owned(),
                        source: GAME_RELATIONS_PATH.to_owned(),
                        section: "game_relations".to_owned(),
                    },
                ),
            }
        }
        if rules.neutral_threshold >= rules.friend_threshold {
            self.catalog
                .diagnostics
                .push(CatalogDiagnostic::InvalidRuleOrder {
                    neutral_threshold: rules.neutral_threshold,
                    friend_threshold: rules.friend_threshold,
                });
            rules.neutral_threshold = RelationRules::DEFAULT_NEUTRAL_THRESHOLD;
            rules.friend_threshold = RelationRules::DEFAULT_FRIEND_THRESHOLD;
        }
        self.catalog.rules = rules;

        let raw = section.get("communities").ok_or_else(|| {
            RelationCatalogError::NoCommunities {
                source: GAME_RELATIONS_PATH.to_owned(),
            }
        })?;
        let tokens: Vec<&str> = raw.split(',').map(str::trim).collect();
        if tokens.len() % 2 != 0 {
            self.catalog
                .diagnostics
                .push(CatalogDiagnostic::MalformedCommunityEntry {
                    entry: tokens.last().copied().unwrap_or("").to_owned(),
                    source: GAME_RELATIONS_PATH.to_owned(),
                    section: "game_relations".to_owned(),
                });
        }
        for pair in tokens.chunks(2) {
            if pair.len() != 2 {
                break;
            }
            let name = pair[0].to_ascii_lowercase();
            let team_raw = pair[1].trim();
            if name.is_empty() {
                self.catalog
                    .diagnostics
                    .push(CatalogDiagnostic::MalformedCommunityEntry {
                        entry: format!("{},{}", pair[0], pair[1]),
                        source: GAME_RELATIONS_PATH.to_owned(),
                        section: "game_relations".to_owned(),
                    });
                continue;
            }
            let team = match team_raw.parse::<u16>() {
                Ok(team) => team,
                Err(_) => {
                    self.catalog
                        .diagnostics
                        .push(CatalogDiagnostic::MalformedCommunityEntry {
                            entry: format!("{},{}", pair[0], pair[1]),
                            source: GAME_RELATIONS_PATH.to_owned(),
                            section: "game_relations".to_owned(),
                        });
                    continue;
                }
            };
            if self.catalog.by_name.contains_key(&name) {
                self.catalog
                    .diagnostics
                    .push(CatalogDiagnostic::DuplicateCommunity {
                        name,
                        source: GAME_RELATIONS_PATH.to_owned(),
                        section: "game_relations".to_owned(),
                    });
                continue;
            }
            if let Some(first) = self.teams.get(&team) {
                self.catalog
                    .diagnostics
                    .push(CatalogDiagnostic::DuplicateTeam {
                        team,
                        name,
                        first: first.clone(),
                        source: GAME_RELATIONS_PATH.to_owned(),
                        section: "game_relations".to_owned(),
                    });
                continue;
            }
            let id = CommunityId(self.catalog.communities.len() as u16);
            let save_key = format!("{COMMUNITY_SAVE_NAMESPACE}:{name}");
            self.teams.insert(team, name.clone());
            self.catalog.by_name.insert(name.clone(), id);
            self.catalog.communities.push(Community {
                id,
                name,
                team,
                save_key,
                source: GAME_RELATIONS_PATH.to_owned(),
                section: "game_relations".to_owned(),
            });
        }
        if self.catalog.communities.is_empty() {
            return Err(RelationCatalogError::NoCommunities {
                source: GAME_RELATIONS_PATH.to_owned(),
            });
        }
        self.catalog.documents.insert(
            0,
            CatalogDocumentInfo {
                source: GAME_RELATIONS_PATH.to_owned(),
                sections,
                relations: 0,
            },
        );
        // The base relation documents are applied after this call, so the
        // document list starts with `game_relations.ltx`.
        Ok(())
    }

    fn finish(mut self) -> CommunityCatalog {
        self.catalog.version = self.catalog.compute_version();
        self.catalog
    }
}

/// Computes the directed attitude value (`base + personal + community`) of
/// `from` towards `to`. Unknown community names are an explicit error.
pub fn attitude_value(
    catalog: &CommunityCatalog,
    from: &str,
    to: &str,
    adjustments: PersonalAdjustments,
) -> Result<i64, RelationLookupError> {
    let from_key = from.trim().to_ascii_lowercase();
    let to_key = to.trim().to_ascii_lowercase();
    if !catalog.by_name.contains_key(&from_key) {
        return Err(RelationLookupError::UnknownCommunity { name: from_key });
    }
    if !catalog.by_name.contains_key(&to_key) {
        return Err(RelationLookupError::UnknownCommunity { name: to_key });
    }
    let base = catalog.relation_value(&from_key, &to_key).unwrap_or(0);
    Ok(i64::from(base) + adjustments.total())
}

/// Attitude of `from` towards `to`: the directed base community relation
/// (`[from] to = value`, missing = 0, `actor_*` falls back to the base name)
/// plus the two personal goodwill adjustments, classified by `catalog.rules()`.
///
/// The base value is not limited by the goodwill bounds; only each personal
/// adjustment is (see [`Goodwill`]).
pub fn attitude(
    catalog: &CommunityCatalog,
    from: &str,
    to: &str,
    adjustments: PersonalAdjustments,
) -> Result<Attitude, RelationLookupError> {
    let value = attitude_value(catalog, from, to, adjustments)?;
    Ok(catalog.rules().classify(value))
}

/// Immutable snapshot of the relation rules for one tick (plan 78/D2): the
/// catalog `Arc` cannot change after publication, so every decision of the
/// tick is taken against one rule version.
#[derive(Debug, Clone)]
pub struct RelationRuleSnapshot {
    tick: u64,
    version: u64,
    catalog: Arc<CommunityCatalog>,
}

impl RelationRuleSnapshot {
    /// Publishes the current catalog as the rule version of `tick`.
    pub fn publish(catalog: Arc<CommunityCatalog>, tick: u64) -> Self {
        Self {
            tick,
            version: catalog.version(),
            catalog,
        }
    }

    /// Tick the snapshot was published for.
    pub fn tick(&self) -> u64 {
        self.tick
    }

    /// Catalog version of the snapshot.
    pub fn version(&self) -> u64 {
        self.version
    }

    /// Rules snapshot used for classification.
    pub fn rules(&self) -> &RelationRules {
        self.catalog.rules()
    }

    /// The immutable catalog of this snapshot.
    pub fn catalog(&self) -> &CommunityCatalog {
        &self.catalog
    }

    /// Directed attitude value of `from` towards `to`.
    pub fn attitude_value(
        &self,
        from: &str,
        to: &str,
        adjustments: PersonalAdjustments,
    ) -> Result<i64, RelationLookupError> {
        attitude_value(&self.catalog, from, to, adjustments)
    }

    /// Attitude of `from` towards `to` under this rule version.
    pub fn attitude(
        &self,
        from: &str,
        to: &str,
        adjustments: PersonalAdjustments,
    ) -> Result<Attitude, RelationLookupError> {
        attitude(&self.catalog, from, to, adjustments)
    }

    /// Classification of an arbitrary attitude value.
    pub fn classify(&self, value: i64) -> Attitude {
        self.catalog.rules().classify(value)
    }
}

impl CommunityCatalog {
    /// Publishes this catalog (behind `Arc`) as the rule version of `tick`.
    pub fn publish_rules(self: &Arc<Self>, tick: u64) -> RelationRuleSnapshot {
        RelationRuleSnapshot::publish(Arc::clone(self), tick)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn goodwill_contract_bounds() {
        assert_eq!(Goodwill::try_new(-8000), Some(Goodwill(-8000)));
        assert_eq!(Goodwill::try_new(1000), Some(Goodwill(1000)));
        assert_eq!(Goodwill::try_new(-8001), None);
        assert_eq!(Goodwill::try_new(1001), None);
        assert_eq!(Goodwill::clamped(-9000), Goodwill(-8000));
        assert_eq!(Goodwill::clamped(5000), Goodwill(1000));
        assert_eq!(Goodwill(-4000).checked_add(5000), Some(Goodwill(1000)));
        assert_eq!(Goodwill(-4000).checked_add(5001), None);
        assert_eq!(Goodwill::ZERO.checked_add(i64::MAX), None);
        assert_eq!(Goodwill(500).saturating_add(10_000), Goodwill(1000));
    }

    #[test]
    fn default_thresholds_classify_the_boundaries() {
        let rules = RelationRules::default();
        assert_eq!(rules.classify(-1001), Attitude::Enemy);
        assert_eq!(rules.classify(-1000), Attitude::Neutral);
        assert_eq!(rules.classify(-999), Attitude::Neutral);
        assert_eq!(rules.classify(999), Attitude::Neutral);
        assert_eq!(rules.classify(1000), Attitude::Friend);
        assert_eq!(rules.classify(1001), Attitude::Friend);
        // Strategic conflict boundary is separate: -1000 is already hostile.
        assert!(rules.is_hostile(-1000));
        assert!(!rules.is_hostile(-999));
        assert!(rules.is_hostile(-1001));
    }
}
