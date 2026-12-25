//! Identity and ordering primitives shared by every extension point.
//!
//! * [`AddonId`] — validated addon identifier (`[a-z0-9_]{1,64}`, plan 45 §3.2).
//! * [`BuiltinId`] — identifier of a built-in provider (engine subsystem/game).
//! * [`Owner`] — who owns a registration: `Base`, `Builtin(..)`, `Addon(..)` or
//!   `Unknown` (registered outside any addon scope).
//! * [`Order`] — deterministic order `(order, rank, seq)`: ascending sort means
//!   "lower first"; higher values are applied later and win conflicts /
//!   overrides (plan 45 §3.3, Q3).
//! * [`Ctx`] — per-operation registration context carrying the active owner,
//!   the addon load rank and a monotonic sequence counter.
//! * [`RegistryKey`] — key trait of typed registries (newtype over a string).

use std::fmt;
use std::hash::Hash;
use std::str::FromStr;
use std::sync::Arc;

/// Maximum length of an addon id in bytes (plan 45 §3.1).
pub const ADDON_ID_MAX_LEN: usize = 64;

/// Error returned by [`AddonId::parse`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AddonIdError {
    /// The id is empty.
    Empty,
    /// The id is longer than [`ADDON_ID_MAX_LEN`].
    TooLong {
        /// Actual byte length.
        len: usize,
    },
    /// The id contains a character outside `[a-z0-9_]`.
    InvalidChar {
        /// Offending character.
        ch: char,
        /// Byte offset of the character.
        index: usize,
    },
}

impl fmt::Display for AddonIdError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            AddonIdError::Empty => write!(f, "addon id must not be empty"),
            AddonIdError::TooLong { len } => write!(
                f,
                "addon id is {len} bytes long; the limit is {ADDON_ID_MAX_LEN}"
            ),
            AddonIdError::InvalidChar { ch, index } => write!(
                f,
                "addon id contains '{ch}' at byte {index}; only [a-z0-9_] is allowed"
            ),
        }
    }
}

impl std::error::Error for AddonIdError {}

/// Validated addon identifier (`[a-z0-9_]{1,64}`).
///
/// Comparison and hashing are over the exact lowercase ASCII string; ids are
/// unique across the addon set (see plan 45 §3.2).
#[derive(Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct AddonId(Arc<str>);

impl AddonId {
    /// Validate and build an addon id.
    pub fn parse(s: &str) -> Result<Self, AddonIdError> {
        validate_addon_id(s)?;
        Ok(Self(Arc::from(s)))
    }

    /// True when `s` is a valid addon id.
    pub fn is_valid(s: &str) -> bool {
        validate_addon_id(s).is_ok()
    }

    /// Borrow the id as a string slice.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Validate the characters and length of an addon id (plan 45 §3.2).
pub fn validate_addon_id(s: &str) -> Result<(), AddonIdError> {
    if s.is_empty() {
        return Err(AddonIdError::Empty);
    }
    if s.len() > ADDON_ID_MAX_LEN {
        return Err(AddonIdError::TooLong { len: s.len() });
    }
    for (index, ch) in s.char_indices() {
        if !(ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '_') {
            return Err(AddonIdError::InvalidChar { ch, index });
        }
    }
    Ok(())
}

impl fmt::Display for AddonId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl fmt::Debug for AddonId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "AddonId({})", self.0)
    }
}

impl FromStr for AddonId {
    type Err = AddonIdError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

impl AsRef<str> for AddonId {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

/// Identifier of a built-in provider (engine subsystem or built-in game code),
/// e.g. `gw_items`, `gw_weather` (plan 45 §7.5).
#[derive(Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Debug)]
pub struct BuiltinId(Arc<str>);

impl BuiltinId {
    /// Build a built-in id. Empty names are rejected at [`Owner::builtin`]
    /// construction time by substituting `unknown`.
    pub fn new(name: &str) -> Self {
        if name.is_empty() {
            return Self(Arc::from("unknown"));
        }
        Self(Arc::from(name))
    }

    /// Borrow the id as a string slice.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for BuiltinId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Owner of a registration (plan 45 §4.1).
///
/// The owner is assigned from the active addon scope at registration time; a
/// caller cannot claim a foreign owner: the host builds [`Ctx`] from the scope
/// that is currently executing.
#[derive(Clone, PartialEq, Eq, Hash, Debug)]
pub enum Owner {
    /// The base game data layer (files/data shipped with GWE).
    Base,
    /// A built-in engine subsystem or built-in game registered via the same
    /// API (dogfooding, plan 45 §7.5).
    Builtin(BuiltinId),
    /// An addon.
    Addon(AddonId),
    /// A registration made outside any known scope; never removed
    /// automatically (plan 45 §5.5).
    Unknown,
}

impl Owner {
    /// Constructor for a built-in owner.
    pub fn builtin(name: &str) -> Self {
        Owner::Builtin(BuiltinId::new(name))
    }

    /// Constructor for an addon owner.
    pub fn addon(id: AddonId) -> Self {
        Owner::Addon(id)
    }

    /// True for [`Owner::Base`].
    pub fn is_base(&self) -> bool {
        matches!(self, Owner::Base)
    }

    /// True for any addon owner.
    pub fn is_addon(&self) -> bool {
        matches!(self, Owner::Addon(_))
    }

    /// True when the owner is `Base` or `Builtin(..)`: such owners are allowed
    /// to remove/patch foreign entries and are never returned by addon scope
    /// cleanup.
    pub fn is_privileged(&self) -> bool {
        matches!(self, Owner::Base | Owner::Builtin(_))
    }

    /// True when the owner is `Unknown`.
    pub fn is_unknown(&self) -> bool {
        matches!(self, Owner::Unknown)
    }

    /// Short human-readable label: `base`, `builtin:<name>`, `addon:<id>`,
    /// `unknown`.
    pub fn label(&self) -> String {
        match self {
            Owner::Base => "base".to_string(),
            Owner::Builtin(id) => format!("builtin:{id}"),
            Owner::Addon(id) => format!("addon:{id}"),
            Owner::Unknown => "unknown".to_string(),
        }
    }
}

impl fmt::Display for Owner {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.label())
    }
}

/// Deterministic ordering key of an entry / subscription / hook (plan 45 §4.1).
///
/// Fields, compared in order (all ascending): `order`, `rank`, `seq`. Higher
/// values sort later and win overrides/conflicts. For hooks and events the
/// priority is a separate descending key carried by their own APIs (see
/// [`crate::HookRegistry`] and [`crate::EventBus`]).
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct Order {
    /// Explicit order (`order: i32` in registries, priority in menus, etc.).
    pub order: i32,
    /// Addon load rank (`0..N-1`; higher = loaded later = higher).
    pub rank: u16,
    /// Monotonic registration sequence number (assigned by [`Ctx`]).
    pub seq: u64,
}

impl Order {
    /// The neutral order `(0, 0, 0)`.
    pub const ZERO: Order = Order {
        order: 0,
        rank: 0,
        seq: 0,
    };

    /// Build an order from its parts.
    pub const fn new(order: i32, rank: u16, seq: u64) -> Self {
        Self { order, rank, seq }
    }
}

impl Ord for Order {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.order
            .cmp(&other.order)
            .then(self.rank.cmp(&other.rank))
            .then(self.seq.cmp(&other.seq))
    }
}

impl PartialOrd for Order {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

/// Registration context: the active owner, the addon load rank and a monotonic
/// sequence source. One `Ctx` is normally borrowed from the running addon
/// scope; each registration consumes one sequence number via
/// [`Ctx::next_seq`].
#[derive(Clone, Debug)]
pub struct Ctx {
    owner: Owner,
    rank: u16,
    seq: u64,
}

impl Ctx {
    /// Context for `owner` with rank 0 and a fresh sequence counter.
    pub fn new(owner: Owner) -> Self {
        Self {
            owner,
            rank: 0,
            seq: 0,
        }
    }

    /// Context of an addon.
    pub fn addon(id: AddonId) -> Self {
        Self::new(Owner::Addon(id))
    }

    /// Context of a built-in provider.
    pub fn builtin(name: &str) -> Self {
        Self::new(Owner::builtin(name))
    }

    /// Context of the base data layer.
    pub fn base() -> Self {
        Self::new(Owner::Base)
    }

    /// Context of an out-of-scope registration.
    pub fn unknown() -> Self {
        Self::new(Owner::Unknown)
    }

    /// Set the addon load rank (higher = loaded later = wins).
    pub fn with_rank(mut self, rank: u16) -> Self {
        self.rank = rank;
        self
    }

    /// Active owner.
    pub fn owner(&self) -> &Owner {
        &self.owner
    }

    /// Active addon load rank.
    pub fn rank(&self) -> u16 {
        self.rank
    }

    /// Next sequence number (1-based).
    pub fn next_seq(&mut self) -> u64 {
        self.seq += 1;
        self.seq
    }

    /// Current sequence number without consuming it.
    pub fn current_seq(&self) -> u64 {
        self.seq
    }

    /// Build an [`Order`] from an explicit `order` value and the context rank
    /// and next sequence number.
    pub fn order(&mut self, order: i32) -> Order {
        Order {
            order,
            rank: self.rank,
            seq: self.next_seq(),
        }
    }
}

/// Key trait of typed registries: a cheap, hashable key that can be printed as
/// a string (for diagnostics, traces and conflict reports).
pub trait RegistryKey: Clone + Eq + Hash + fmt::Debug {
    /// Borrow the key as a string slice.
    fn key_str(&self) -> &str;
}

impl RegistryKey for String {
    fn key_str(&self) -> &str {
        self.as_str()
    }
}

impl RegistryKey for Arc<str> {
    fn key_str(&self) -> &str {
        self
    }
}

impl RegistryKey for &'static str {
    fn key_str(&self) -> &str {
        self
    }
}
