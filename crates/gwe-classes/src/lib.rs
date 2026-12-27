//! `gwe-classes` — the X-Ray object class tree as data (wave 17A, D23).
//!
//! The crate is a pure data registry of the X-Ray server object classes
//! (`CSE_*`, exported to Lua as lowercase `cse_*`). It is the single source of
//! truth for `class = ...` / `cse_*` / `se_*` resolution used by `gwe-configs`,
//! `gwe-alife` and the Lua compatibility layer (`gwe-lua-api::classes`).
//!
//! # What is inside
//!
//! * [`ClassDef`] — one class: Lua name (`"cse_alife_item_weapon"`), primary
//!   parent, CLSID, default Lua script class (`"se_weapon"`) and [`ClassCategory`].
//! * [`ClassRegistry`] — the tree plus lookups: [`ClassRegistry::get`] (case
//!   insensitive), [`ClassRegistry::by_clsid`], [`ClassRegistry::is_a`],
//!   [`ClassRegistry::descendants`], [`ClassRegistry::children`],
//!   [`ClassRegistry::register`] for runtime extension.
//! * [`ClassRegistry::builtin`] — all **69** `CSE_*` classes defined in xray-16
//!   (`xrServerEntities/xrServer_Object_Base.h`, `xrServer_Objects*.h`,
//!   `xrServer_Objects_Alife_Smartcovers.cpp`, `xrGame/actor_mp_server.h`).
//!
//! # Hierarchy
//!
//! C++ uses single and multiple inheritance; the registry keeps both:
//! [`ClassDef::parent`] is the primary base (first `CSE_*` base that reaches
//! `cse_abstract`, otherwise the first `CSE_*` base), and secondary bases live
//! in the built-in table ([`ClassRegistry::secondary_bases`]). [`is_a`] and
//! [`descendants`] follow the full C++ graph (both primary and secondary
//! bases), while [`children`] walks only [`ClassDef::parent`]. `is_a(x, x)` is
//! `true`; `descendants(base)` does **not** include `base` itself.
//!
//! # CLSID note (important)
//!
//! On xray-16 `CLASS_ID` is a **64-bit** value packed from an 8-character ASCII
//! text ([`pack_clsid`]) defined in `clsid_game.h`; spawn packets (`all.spawn`)
//! do not store it at all — the engine derives it from the section's LTX
//! `class = <8-char text>` key in `CSE_Abstract::CSE_Abstract` (`TEXT2CLSID`,
//! `xrServer_Object_Base.cpp`). The numeric-to-script-class mapping is assigned
//! at runtime by `CObjectFactory::register_classes` (`object_factory_register.cpp`
//! and Lua `class_registrator.script`), and the Lua method `se:clsid()` returns
//! that runtime `m_script_clsid` index, not a class constant.
//!
//! [`ClassDef::clsid`] is `Option<u32>` by contract, so it stores a stable
//! 32-bit FNV-1a hash of the class's **primary** 8-char CLSID text
//! ([`clsid_from_text`]); it is unique per class for the built-in table. For
//! the exact X-Ray values use [`ClassRegistry::clsid_text`],
//! [`ClassRegistry::clsid_texts`] (every CLSID text registered for the class:
//! the `object_factory_register.cpp` texts plus the GlobalWar `class = ...`
//! aliases from `class_registrator.script` — `AI_STL_S`, `S_ACTOR`,
//! `AI_TRD_S`, `SM_*`, `SMRTTRRN`, ...), [`ClassRegistry::by_clsid_text`], and
//! [`pack_clsid`]. Both `by_clsid` and `by_clsid_text` are indexed in registry
//! order (`CLASSES`, parents before children), so a text shared by a base and
//! its subclass (`O_ACTOR`) resolves to the base
//! (`cse_alife_creature_actor`). Classes with no factory CLSID in xray-16
//! (abstract bases, mixins, and classes the factory always creates as a base
//! type, e.g. `cse_alife_item_helmet` — `CHelmet` is registered as
//! `CSE_ALifeItem`) have `clsid: None` and keep their aliases in
//! `clsid_texts`.
//!
//! # Example
//!
//! ```
//! use gwe_classes::{ClassRegistry, clsid_from_text};
//!
//! let reg = ClassRegistry::builtin();
//! let weapon = reg.get("cse_alife_item_weapon").unwrap();
//! assert_eq!(weapon.parent, Some("cse_alife_item"));
//! assert!(reg.is_a("cse_alife_item_weapon", "cse_alife_dynamic_object"));
//! assert_eq!(weapon.script_class, Some("se_weapon"));
//! assert_eq!(reg.by_clsid_text("W_KNIFE ").map(|d| d.name), Some("cse_alife_item_weapon"));
//! assert_eq!(reg.by_clsid(clsid_from_text("W_KNIFE")).map(|d| d.name), Some("cse_alife_item_weapon"));
//! ```

#![forbid(unsafe_code)]

mod builtin;
pub mod registry;

pub use registry::{class_value, BuiltinDiagnostic, ClassRegistries};

use std::collections::HashMap;
use std::fmt;
use std::sync::OnceLock;

/// Category of an X-Ray server class, derived from the class purpose and its
/// place in the `CSE_*` tree.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ClassCategory {
    /// Non-ALife server entities and abstract bases (`cse_abstract`, `cse_spectator`).
    Abstract,
    /// Node of the ALife object hierarchy (`cse_alife_object`).
    AlifeObject,
    /// Dynamic ALife object (`cse_alife_dynamic_object` and visual/physics descendants).
    DynamicObject,
    /// Inventory / world item base and generic items (artefacts, documents, bolts...).
    Item,
    /// Weapons and mounted guns.
    Weapon,
    /// Ammunition.
    Ammo,
    /// Outfits and helmets.
    Outfit,
    /// Non-player creatures (stalkers, crows, phantoms).
    Creature,
    /// The player actor (`cse_alife_creature_actor`, `cse_actor_mp`).
    Actor,
    /// Monsters (`cse_alife_monster_*`).
    Monster,
    /// Zones and smart terrains (`cse_alife_smart_zone`, `cse_custom_zone`...).
    Zone,
    /// Anomalous zones (`cse_anomalous_zone`, `cse_torrid_zone`, `cse_zone_visual`).
    Anomaly,
    /// Smart cover (`cse_smart_cover`).
    SmartCover,
    /// Vehicles (`cse_alife_car`).
    Vehicle,
    /// Helicopters (`cse_alife_helicopter`).
    Helicopter,
    /// Squads and groups (`cse_alife_online_offline_group`, group templates).
    Squad,
    /// Traders (`cse_alife_trader`, `cse_alife_trader_abstract`).
    Trader,
    /// Space restrictors and level changers.
    Restrictor,
    /// Technical helpers, mixins and other objects (`cse_shape`, `cse_visual`...).
    Other,
}

impl ClassCategory {
    /// Every category, in declaration order.
    pub const ALL: [ClassCategory; 19] = [
        ClassCategory::Abstract,
        ClassCategory::AlifeObject,
        ClassCategory::DynamicObject,
        ClassCategory::Item,
        ClassCategory::Weapon,
        ClassCategory::Ammo,
        ClassCategory::Outfit,
        ClassCategory::Creature,
        ClassCategory::Actor,
        ClassCategory::Monster,
        ClassCategory::Zone,
        ClassCategory::Anomaly,
        ClassCategory::SmartCover,
        ClassCategory::Vehicle,
        ClassCategory::Helicopter,
        ClassCategory::Squad,
        ClassCategory::Trader,
        ClassCategory::Restrictor,
        ClassCategory::Other,
    ];

    /// Lowercase snake_case name (`"item"`, `"smart_cover"`, ...) as exposed
    /// to Lua (`gwe.classes._registry()` `category` field).
    pub const fn as_str(self) -> &'static str {
        match self {
            ClassCategory::Abstract => "abstract",
            ClassCategory::AlifeObject => "alife_object",
            ClassCategory::DynamicObject => "dynamic_object",
            ClassCategory::Item => "item",
            ClassCategory::Weapon => "weapon",
            ClassCategory::Ammo => "ammo",
            ClassCategory::Outfit => "outfit",
            ClassCategory::Creature => "creature",
            ClassCategory::Actor => "actor",
            ClassCategory::Monster => "monster",
            ClassCategory::Zone => "zone",
            ClassCategory::Anomaly => "anomaly",
            ClassCategory::SmartCover => "smart_cover",
            ClassCategory::Vehicle => "vehicle",
            ClassCategory::Helicopter => "helicopter",
            ClassCategory::Squad => "squad",
            ClassCategory::Trader => "trader",
            ClassCategory::Restrictor => "restrictor",
            ClassCategory::Other => "other",
        }
    }

    /// Parse a category name (case-insensitive, accepts [`Self::as_str`] names
    /// and the variant names in PascalCase).
    pub fn from_name(name: &str) -> Option<Self> {
        let key = name.to_ascii_lowercase().replace(['-', ' '], "_");
        Self::ALL
            .iter()
            .copied()
            .find(|category| category.as_str() == key)
    }
}

impl fmt::Display for ClassCategory {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Definition of one X-Ray server class (`CSE_*` / Lua `cse_*`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ClassDef {
    /// Lua class name in lowercase as exported by X-Ray (`"cse_alife_item_weapon"`).
    pub name: &'static str,
    /// Primary parent class name (`None` for `cse_abstract` and mixin roots).
    pub parent: Option<&'static str>,
    /// 32-bit CLSID identifier: FNV-1a hash of the primary 8-char X-Ray CLSID
    /// text ([`clsid_from_text`]); `None` when the class has no factory
    /// registration in xray-16. See the crate docs for the exact 64-bit value.
    pub clsid: Option<u32>,
    /// Default Lua script class derived from this class in GlobalWar scripts
    /// (`"se_weapon"`), `None` when no script class is registered over it.
    pub script_class: Option<&'static str>,
    /// Category of the class.
    pub category: ClassCategory,
}

/// Errors returned by [`ClassRegistry::register`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClassError {
    /// The class name is empty (or whitespace only).
    EmptyName,
    /// A class with the same name (case-insensitive) is already registered.
    DuplicateName(String),
    /// The declared parent is not registered.
    UnknownParent(String),
    /// The class would inherit from itself (directly or through its parents).
    Cycle(String),
}

impl fmt::Display for ClassError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ClassError::EmptyName => f.write_str("class name must not be empty"),
            ClassError::DuplicateName(name) => write!(f, "class `{name}` is already registered"),
            ClassError::UnknownParent(parent) => {
                write!(f, "parent class `{parent}` is not registered")
            }
            ClassError::Cycle(name) => {
                write!(f, "class `{name}` would create an inheritance cycle")
            }
        }
    }
}

impl std::error::Error for ClassError {}

/// Normalize an X-Ray CLSID text to its 8-byte uppercase form (truncate to 8
/// characters, pad with spaces, ASCII uppercase), as X-Ray stores it in an
/// 8-character `CLASS_ID` string.
pub(crate) const fn normalize_clsid_bytes(text: &str) -> [u8; 8] {
    let bytes = text.as_bytes();
    let mut out = [b' '; 8];
    let mut i = 0;
    while i < bytes.len() && i < 8 {
        out[i] = bytes[i].to_ascii_uppercase();
        i += 1;
    }
    out
}

/// Stable 32-bit CLSID hash used by [`ClassDef::clsid`]: FNV-1a 32 over the
/// normalized 8-character X-Ray CLSID text (`"W_KNIFE "`, `"AI_STL  "`, ...).
///
/// The input is truncated to 8 characters, padded with spaces and uppercased,
/// so `clsid_from_text("ai_stl") == clsid_from_text("AI_STL  ")`.
/// The built-in table uses the same function, so
/// `def.clsid == Some(clsid_from_text(text))` for the primary CLSID text.
pub const fn clsid_from_text(text: &str) -> u32 {
    let bytes = normalize_clsid_bytes(text);
    let mut hash: u32 = 0x811c_9dc5;
    let mut i = 0;
    while i < 8 {
        hash ^= bytes[i] as u32;
        hash = hash.wrapping_mul(0x0100_0193);
        i += 1;
    }
    hash
}

/// Pack an X-Ray CLSID text into the exact 64-bit `CLASS_ID` value used by
/// xray-16 (`xray::make_clsid` / `TEXT2CLSID`: 8 characters big-endian, padded
/// with spaces, not uppercased).
///
/// ```
/// assert_eq!(gwe_classes::pack_clsid("AI_STL"), 0x4149_5f53_544c_2020);
/// ```
pub const fn pack_clsid(text: &str) -> u64 {
    let bytes = text.as_bytes();
    let mut out: u64 = 0;
    let mut i = 0;
    while i < 8 {
        let byte = if i < bytes.len() { bytes[i] } else { b' ' };
        out = (out << 8) | byte as u64;
        i += 1;
    }
    out
}

/// Registry of X-Ray object classes: the built-in xray-16 tree plus any
/// classes added at runtime with [`ClassRegistry::register`].
#[derive(Clone, Debug, Default)]
pub struct ClassRegistry {
    /// Definitions in insertion order (built-in table is parents-first).
    defs: Vec<ClassDef>,
    /// Lowercase name (and aliases) -> index in `defs`.
    by_name: HashMap<String, usize>,
    /// CLSID hash -> index in `defs` (primary and alias CLSIDs).
    by_clsid: HashMap<u32, usize>,
    /// Normalized 8-byte CLSID text -> index in `defs`.
    by_clsid_text: HashMap<[u8; 8], usize>,
    /// Resolved primary parent index per class.
    parents: Vec<Option<usize>>,
    /// Resolved secondary C++ base indices per class.
    extra_bases: Vec<Vec<usize>>,
    /// 8-char CLSID texts per class (primary first, built-in classes only).
    clsid_texts: Vec<Vec<&'static str>>,
    /// Lua script classes per class (primary first).
    script_classes: Vec<Vec<&'static str>>,
    /// Transitive ancestor bitset per class (bit `i` set when class `i` is a
    /// strict ancestor through primary or secondary bases). Keeps [`Self::is_a`]
    /// and [`Self::descendants`] allocation-free (review 95 C4).
    ancestors: Vec<Vec<u64>>,
}

impl ClassRegistry {
    /// An empty registry (use [`ClassRegistry::register`] to fill it).
    pub fn new() -> Self {
        Self::default()
    }

    /// The built-in registry with all 69 `CSE_*` classes defined in xray-16.
    pub fn builtin() -> &'static ClassRegistry {
        static BUILTIN: OnceLock<ClassRegistry> = OnceLock::new();
        BUILTIN.get_or_init(build_builtin)
    }

    /// Index of a class by name or alias (ASCII case-insensitive).
    fn index_of(&self, name: &str) -> Option<usize> {
        self.by_name.get(&name.to_ascii_lowercase()).copied()
    }

    /// Look up a class by name (ASCII case-insensitive).
    pub fn get(&self, name: &str) -> Option<&ClassDef> {
        self.index_of(name).map(|index| &self.defs[index])
    }

    /// Look up a class by its 32-bit CLSID ([`ClassDef::clsid`] /
    /// [`clsid_from_text`]); accepts any CLSID text registered for the class,
    /// not only the primary one.
    pub fn by_clsid(&self, clsid: u32) -> Option<&ClassDef> {
        self.by_clsid.get(&clsid).map(|index| &self.defs[*index])
    }

    /// Look up a class by an 8-character X-Ray CLSID text from `clsid_game.h`
    /// / `object_factory_register.cpp` or by a GlobalWar `class = ...` text
    /// registered in `class_registrator.script` (`"W_KNIFE "`, `"AI_STL_S"`,
    /// `"S_ACTOR"`, `"SM_BOARW"`, ...). Case-insensitive, truncated/padded to
    /// 8 characters like X-Ray `TEXT2CLSID`; shared texts resolve in registry
    /// order (same winner as [`Self::by_clsid`]).
    pub fn by_clsid_text(&self, text: &str) -> Option<&ClassDef> {
        self.by_clsid_text
            .get(&normalize_clsid_bytes(text))
            .map(|index| &self.defs[*index])
    }

    /// All 8-character CLSID texts registered for the class: the
    /// `object_factory_register.cpp` texts of xray-16 (primary first) plus
    /// the GlobalWar `class = ...` alias texts (`AI_STL_S`, `S_ACTOR`,
    /// `SM_*`, ...). Empty for unknown classes and for classes without a
    /// factory CLSID or alias.
    pub fn clsid_texts(&self, name: &str) -> &[&'static str] {
        self.index_of(name)
            .map(|index| self.clsid_texts[index].as_slice())
            .unwrap_or(&[])
    }

    /// Primary 8-character X-Ray CLSID text of the class
    /// (`clsid_texts(name).first()`).
    pub fn clsid_text(&self, name: &str) -> Option<&'static str> {
        self.clsid_texts(name).first().copied()
    }

    /// Lua script classes of GlobalWar scripts registered over the class
    /// (`class "se_*"(cse_*)`), primary script class first. For a runtime
    /// class this is its [`ClassDef::script_class`] when set.
    pub fn script_classes(&self, name: &str) -> &[&'static str] {
        self.index_of(name)
            .map(|index| self.script_classes[index].as_slice())
            .unwrap_or(&[])
    }

    /// Secondary C++ bases of the class (multiple inheritance), i.e. every
    /// `CSE_*` base except the primary [`ClassDef::parent`].
    pub fn secondary_bases(&self, name: &str) -> Vec<&'static str> {
        match self.index_of(name) {
            Some(index) => self.extra_bases[index]
                .iter()
                .map(|base| self.defs[*base].name)
                .collect(),
            None => Vec::new(),
        }
    }

    /// `true` when `name` is `base` or inherits from it (transitively, through
    /// primary and secondary C++ bases). Unknown names return `false`.
    ///
    /// Allocation-free: the transitive ancestors are stored as a bitset per
    /// class (review 95 C4).
    pub fn is_a(&self, name: &str, base: &str) -> bool {
        let Some(target) = self.index_of(base) else {
            return false;
        };
        let Some(start) = self.index_of(name) else {
            return false;
        };
        self.inherits(start, target)
    }

    /// Whether the class at `start` is the class at `target` or inherits from
    /// it (full C++ base graph), read from the ancestor bitset.
    fn inherits(&self, start: usize, target: usize) -> bool {
        if start == target {
            return true;
        }
        let word = target / 64;
        let bit = 1u64 << (target % 64);
        self.ancestors
            .get(start)
            .and_then(|words| words.get(word))
            .is_some_and(|word| word & bit != 0)
    }

    /// Rebuilds the transitive ancestor bitset of every class from the primary
    /// and secondary base links (called once the base tables are complete).
    fn rebuild_ancestors(&mut self) {
        let count = self.defs.len();
        let words = count.div_ceil(64).max(1);
        let mut all = vec![vec![0u64; words]; count];
        for index in 0..count {
            let mut stack: Vec<usize> = Vec::with_capacity(8);
            let mut seen = vec![false; count];
            if let Some(parent) = self.parents[index] {
                stack.push(parent);
            }
            stack.extend(self.extra_bases[index].iter().copied());
            while let Some(base) = stack.pop() {
                if base >= count || seen[base] {
                    continue;
                }
                seen[base] = true;
                all[index][base / 64] |= 1u64 << (base % 64);
                if let Some(parent) = self.parents[base] {
                    stack.push(parent);
                }
                stack.extend(self.extra_bases[base].iter().copied());
            }
        }
        self.ancestors = all;
    }

    /// Direct children of `base` by [`ClassDef::parent`] (primary tree only),
    /// in registry order.
    pub fn children(&self, base: &str) -> Vec<&ClassDef> {
        let Some(target) = self.index_of(base) else {
            return Vec::new();
        };
        self.defs
            .iter()
            .enumerate()
            .filter(|(index, _)| self.parents[*index] == Some(target))
            .map(|(_, def)| def)
            .collect()
    }

    /// All strict descendants of `base` along the full C++ inheritance graph
    /// (primary and secondary bases, so e.g. `cse_alife_human_abstract` is a
    /// descendant of both `cse_alife_monster_abstract` and
    /// `cse_alife_trader_abstract`). `base` itself is not included; unknown
    /// names return an empty list. Order is registry order (parents first).
    pub fn descendants(&self, base: &str) -> Vec<&ClassDef> {
        let Some(target) = self.index_of(base) else {
            return Vec::new();
        };
        self.defs
            .iter()
            .enumerate()
            .filter(|(index, _)| *index != target && self.inherits(*index, target))
            .map(|(_, def)| def)
            .collect()
    }

    /// All classes in registry order (the built-in table is parents-first).
    pub fn all(&self) -> &[ClassDef] {
        &self.defs
    }

    /// Iterator over all classes, same order as [`Self::all`].
    pub fn iter(&self) -> std::slice::Iter<'_, ClassDef> {
        self.defs.iter()
    }

    /// Number of classes in the registry.
    pub fn len(&self) -> usize {
        self.defs.len()
    }

    /// Whether the registry has no classes.
    pub fn is_empty(&self) -> bool {
        self.defs.is_empty()
    }

    /// Add a class at runtime (mods, addons, tests).
    ///
    /// Checks: the name must not be empty, must be unique (ASCII
    /// case-insensitive), the parent must already be registered (or `None`),
    /// and the new class must not create an inheritance cycle.
    ///
    /// `def.clsid`, when set, is added to the CLSID index unless already taken
    /// by another class. `def.script_class`, when set, becomes the class's
    /// script class list entry.
    pub fn register(&mut self, def: ClassDef) -> Result<(), ClassError> {
        if def.name.trim().is_empty() {
            return Err(ClassError::EmptyName);
        }
        let key = def.name.to_ascii_lowercase();
        if self.by_name.contains_key(&key) {
            return Err(ClassError::DuplicateName(def.name.to_owned()));
        }
        let parent_index = match def.parent {
            None => None,
            Some(parent) => {
                if parent.trim().is_empty() {
                    return Err(ClassError::UnknownParent(parent.to_owned()));
                }
                let parent_key = parent.to_ascii_lowercase();
                if parent_key == key {
                    return Err(ClassError::Cycle(def.name.to_owned()));
                }
                let index = *self
                    .by_name
                    .get(&parent_key)
                    .ok_or_else(|| ClassError::UnknownParent(parent.to_owned()))?;
                if self.would_cycle(index, &key) {
                    return Err(ClassError::Cycle(def.name.to_owned()));
                }
                Some(index)
            }
        };

        let clsid = def.clsid;
        let script_class = def.script_class;
        let index = self.defs.len();
        // Ancestors of the new class: its parent and the parent's ancestors
        // (runtime classes have no secondary bases).
        let words = (index + 1).div_ceil(64).max(1);
        let mut bits = vec![0u64; words];
        if let Some(parent) = parent_index {
            bits[parent / 64] |= 1u64 << (parent % 64);
            if let Some(parent_bits) = self.ancestors.get(parent) {
                for (slot, word) in parent_bits.iter().enumerate() {
                    if slot < bits.len() {
                        bits[slot] |= *word;
                    }
                }
            }
        }
        self.defs.push(def);
        self.parents.push(parent_index);
        self.extra_bases.push(Vec::new());
        self.clsid_texts.push(Vec::new());
        self.script_classes.push(script_class.into_iter().collect());
        self.ancestors.push(bits);
        self.by_name.insert(key, index);
        if let Some(clsid) = clsid {
            self.by_clsid.entry(clsid).or_insert(index);
        }
        Ok(())
    }

    /// Whether inserting a class named `key` (already lowercased) under the
    /// class at `start` would close a loop, i.e. `key` is already an ancestor
    /// of `start`.
    fn would_cycle(&self, start: usize, key: &str) -> bool {
        let mut stack = vec![start];
        let mut seen = vec![false; self.defs.len()];
        while let Some(index) = stack.pop() {
            if self.defs[index].name.to_ascii_lowercase() == key {
                return true;
            }
            if seen[index] {
                continue;
            }
            seen[index] = true;
            if let Some(parent) = self.parents[index] {
                stack.push(parent);
            }
            for base in &self.extra_bases[index] {
                stack.push(*base);
            }
        }
        false
    }
}

impl<'a> IntoIterator for &'a ClassRegistry {
    type Item = &'a ClassDef;
    type IntoIter = std::slice::Iter<'a, ClassDef>;

    fn into_iter(self) -> Self::IntoIter {
        self.defs.iter()
    }
}

/// Build the built-in registry from the generated xray-16 tables.
fn build_builtin() -> ClassRegistry {
    let mut registry = ClassRegistry::new();
    for def in builtin::CLASSES {
        registry
            .register(*def)
            .expect("builtin class table must be valid");
    }
    for (name, bases) in builtin::EXTRA_BASES {
        if let Some(index) = registry.index_of(name) {
            let resolved: Vec<usize> = bases
                .iter()
                .filter_map(|base| registry.index_of(base))
                .collect();
            registry.extra_bases[index] = resolved;
        }
    }
    for (name, texts) in builtin::CLSIDS {
        if let Some(index) = registry.index_of(name) {
            registry.clsid_texts[index] = texts.to_vec();
        }
    }
    for (text, target) in builtin::CLSID_ALIASES {
        if let Some(index) = registry.index_of(target) {
            let texts = &mut registry.clsid_texts[index];
            if !texts.contains(text) {
                texts.push(text);
            }
        }
    }
    // Secondary C++ bases (`EXTRA_BASES`) are attached after `register`; the
    // transitive ancestor bitset is rebuilt once the full graph is known.
    registry.rebuild_ancestors();
    // Index CLSID texts in the registry order (`CLASSES`, parents first) so a
    // text shared by a base and a subclass (e.g. `O_ACTOR` of
    // `cse_alife_creature_actor` and `cse_actor_mp`) always resolves to the
    // same class as `by_clsid(clsid_from_text(text))`.
    for index in 0..registry.defs.len() {
        for text in &registry.clsid_texts[index] {
            registry
                .by_clsid_text
                .entry(normalize_clsid_bytes(text))
                .or_insert(index);
            registry
                .by_clsid
                .entry(clsid_from_text(text))
                .or_insert(index);
        }
    }
    for (name, classes) in builtin::SCRIPT_CLASSES {
        if let Some(index) = registry.index_of(name) {
            registry.script_classes[index] = classes.to_vec();
        }
    }
    for (alias, target) in builtin::ALIASES {
        if let Some(index) = registry.index_of(target) {
            registry.by_name.entry(alias.to_string()).or_insert(index);
        }
    }
    registry
}
