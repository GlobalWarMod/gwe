//! Gameplay object identifiers (`ObjectId = u32`, decision D26).
//!
//! [`EntityId`](crate::EntityId) is the dense, process-local ECS key (generational slots);
//! `ObjectId` is the *gameplay* identifier that survives the network and the save file and is
//! visible to Lua (`obj:id()`). All valid ids fit into `u32`, so they are exact Lua numbers and
//! remain usable as Lua table keys and with LuaJIT 32-bit `bit` operations.
//!
//! # Ranges
//!
//! | values | meaning |
//! |---|---|
//! | `0` | [`ObjectId::INVALID`] — never assigned to an object |
//! | `1..=0xFFFE` | legacy X-Ray id: the `_OBJECT_ID` `u16` field of `all.spawn` / `level.spawn` |
//! | `0xFFFF` | [`ObjectId::NONE`] — X-Ray "no object" sentinel (`_OBJECT_ID` of non-ALife objects) |
//! | `0x1_0000..=0xFFFF_FFFE` | dynamic ids allocated by a session counter (monotonic, never reused) |
//! | `0xFFFF_FFFF` | reserved (keeps every valid id below `u32::MAX` for Lua bit ops) |
//!
//! Legacy ids are kept as-is so Lua scripts, `story_objects` tables and `parent` links keep
//! working. When an `all.spawn` and a `level.spawn` object share an `_OBJECT_ID`, the collision is
//! resolved by the object table in `gwe-world` (`gwe_world::ObjectTable`): the colliding object
//! gets a dynamic id and the `legacy id -> actual ObjectId` mapping is kept for Lua compatibility.
//!
//! # Wire format
//!
//! Ids are sent as LEB128 varints (`gwe_net::NetWriter`): ids `< 128` take one byte, legacy ids
//! up to `0xFFFE` take at most three bytes, dynamic ids typically three or four.

use std::fmt;
use std::str::FromStr;

/// Gameplay object identifier (newtype over `u32`, see the [module docs](self) for the ranges).
///
/// `ObjectId::default()` is [`ObjectId::INVALID`] (`0`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ObjectId(u32);

impl ObjectId {
    /// `0` — never a valid id for an object.
    pub const INVALID: ObjectId = ObjectId(0);
    /// `0xFFFF` — X-Ray "no object" sentinel (kept out of the legacy range).
    pub const NONE: ObjectId = ObjectId(0xFFFF);
    /// First legacy X-Ray id (`all.spawn` / `level.spawn` `_OBJECT_ID`).
    pub const LEGACY_MIN: ObjectId = ObjectId(1);
    /// Last legacy X-Ray id.
    pub const LEGACY_MAX: ObjectId = ObjectId(0xFFFE);
    /// First dynamic id (`0x1_0000`).
    pub const FIRST_DYNAMIC: ObjectId = ObjectId(0x1_0000);
    /// Last dynamic id (`0xFFFF_FFFE`).
    pub const LAST_DYNAMIC: ObjectId = ObjectId(0xFFFF_FFFE);
    /// `0xFFFF_FFFF` — reserved, never a valid id.
    pub const RESERVED: ObjectId = ObjectId(0xFFFF_FFFF);

    /// Wraps a raw value without validation (use [`ObjectId::try_from`] or the range constants to
    /// validate).
    pub const fn new(raw: u32) -> Self {
        Self(raw)
    }

    /// Returns the raw `u32` value (wire/save representation).
    pub const fn raw(self) -> u32 {
        self.0
    }

    /// `true` when the id is neither `INVALID`, `NONE` nor `RESERVED`.
    pub const fn is_valid(self) -> bool {
        self.is_legacy() || self.is_dynamic()
    }

    /// `true` for the legacy X-Ray range `1..=0xFFFE`.
    pub const fn is_legacy(self) -> bool {
        self.0 >= 1 && self.0 <= 0xFFFE
    }

    /// `true` for the dynamic range `0x1_0000..=0xFFFF_FFFE`.
    pub const fn is_dynamic(self) -> bool {
        self.0 >= 0x1_0000 && self.0 <= 0xFFFF_FFFE
    }

    /// Converts an X-Ray `_OBJECT_ID` `u16` into a legacy id.
    ///
    /// Returns `None` for `0` and for `0xFFFF` ("no object"), i.e. for every spawn packet that
    /// does not carry a real legacy id.
    pub const fn from_legacy(spawn_id: u16) -> Option<ObjectId> {
        if spawn_id >= 1 && spawn_id <= 0xFFFE {
            Some(ObjectId(spawn_id as u32))
        } else {
            None
        }
    }

    /// Allocates the next id from the dynamic range using `next` as the counter.
    ///
    /// `next` holds the next candidate raw value; a value below [`ObjectId::FIRST_DYNAMIC`] is
    /// clamped up to it. On success the id is returned and `*next` is advanced by one (monotonic,
    /// ids are never reused within a session). When the counter has passed
    /// [`ObjectId::LAST_DYNAMIC`] the call fails with [`ObjectIdError::DynamicExhausted`]: the
    /// caller has to start a new session/epoch (a fresh counter) rather than wrap around.
    pub fn new_dynamic(next: &mut u32) -> Result<ObjectId, ObjectIdError> {
        let candidate = (*next).max(Self::FIRST_DYNAMIC.0);
        if candidate > Self::LAST_DYNAMIC.0 {
            return Err(ObjectIdError::DynamicExhausted { next: candidate });
        }
        *next = candidate + 1;
        Ok(ObjectId(candidate))
    }
}

impl From<ObjectId> for u32 {
    fn from(id: ObjectId) -> Self {
        id.0
    }
}

impl TryFrom<u32> for ObjectId {
    type Error = ObjectIdError;

    /// Accepts any valid id; rejects `0`, `0xFFFF` and `0xFFFF_FFFF`.
    fn try_from(raw: u32) -> Result<Self, Self::Error> {
        let id = ObjectId(raw);
        if id.is_valid() {
            Ok(id)
        } else {
            Err(ObjectIdError::Invalid(raw))
        }
    }
}

/// Error of [`ObjectId::new_dynamic`] and of the `FromStr` / `TryFrom<u32>` conversions.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ObjectIdError {
    /// The dynamic range `0x1_0000..=0xFFFF_FFFE` is exhausted; start a new session/epoch.
    DynamicExhausted {
        /// The counter value that overflowed.
        next: u32,
    },
    /// The raw value is not a valid object id (`0`, `0xFFFF` or `0xFFFF_FFFF`).
    Invalid(u32),
    /// The text could not be parsed as an object id.
    Parse(String),
}

impl fmt::Display for ObjectIdError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ObjectIdError::DynamicExhausted { next } => write!(
                f,
                "object id dynamic range exhausted at {next} (max {})",
                ObjectId::LAST_DYNAMIC.raw()
            ),
            ObjectIdError::Invalid(raw) => write!(f, "{raw} is not a valid object id"),
            ObjectIdError::Parse(text) => write!(f, "invalid object id '{text}'"),
        }
    }
}

impl std::error::Error for ObjectIdError {}

impl fmt::Display for ObjectId {
    /// Plain decimal number (the value Lua scripts see from `obj:id()`).
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl FromStr for ObjectId {
    type Err = ObjectIdError;

    /// Parses a decimal object id and validates it like [`ObjectId::try_from`].
    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let text = text.trim();
        let raw: u32 = text
            .parse()
            .map_err(|_| ObjectIdError::Parse(text.to_owned()))?;
        ObjectId::try_from(raw)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn range_boundaries() {
        // 0: invalid.
        assert_eq!(ObjectId::INVALID.raw(), 0);
        assert!(!ObjectId::INVALID.is_valid());
        assert!(!ObjectId::INVALID.is_legacy());
        assert!(!ObjectId::INVALID.is_dynamic());

        // 1 and 0xFFFE: legacy.
        for raw in [1u32, 2, 0x7FFF, 0xFFFE] {
            let id = ObjectId::new(raw);
            assert!(id.is_valid(), "{raw} must be valid");
            assert!(id.is_legacy(), "{raw} must be legacy");
            assert!(!id.is_dynamic(), "{raw} must not be dynamic");
        }

        // 0xFFFF: the X-Ray "no object" sentinel.
        assert_eq!(ObjectId::NONE.raw(), 0xFFFF);
        assert!(!ObjectId::NONE.is_valid());
        assert!(!ObjectId::NONE.is_legacy());
        assert!(!ObjectId::NONE.is_dynamic());

        // 0x1_0000 ..= 0xFFFF_FFFE: dynamic.
        for raw in [0x1_0000u32, 0x1_0001, 0x1234_5678, 0xFFFF_FFFE] {
            let id = ObjectId::new(raw);
            assert!(id.is_valid(), "{raw:#X} must be valid");
            assert!(id.is_dynamic(), "{raw:#X} must be dynamic");
            assert!(!id.is_legacy(), "{raw:#X} must not be legacy");
        }

        // 0xFFFF_FFFF: reserved.
        assert_eq!(ObjectId::RESERVED.raw(), u32::MAX);
        assert!(!ObjectId::RESERVED.is_valid());
        assert!(!ObjectId::RESERVED.is_dynamic());
    }

    #[test]
    fn try_from_rejects_reserved_values() {
        assert_eq!(ObjectId::try_from(0), Err(ObjectIdError::Invalid(0)));
        assert_eq!(
            ObjectId::try_from(0xFFFF),
            Err(ObjectIdError::Invalid(0xFFFF))
        );
        assert_eq!(
            ObjectId::try_from(0xFFFF_FFFF),
            Err(ObjectIdError::Invalid(0xFFFF_FFFF))
        );
        assert_eq!(ObjectId::try_from(1), Ok(ObjectId::LEGACY_MIN));
        assert_eq!(ObjectId::try_from(0xFFFE), Ok(ObjectId::LEGACY_MAX));
        assert_eq!(ObjectId::try_from(0x1_0000), Ok(ObjectId::FIRST_DYNAMIC));
        assert_eq!(
            ObjectId::try_from(0xFFFF_FFFE),
            Ok(ObjectId::LAST_DYNAMIC)
        );
    }

    #[test]
    fn from_legacy_matches_xray_sentinels() {
        assert_eq!(ObjectId::from_legacy(0), None);
        assert_eq!(ObjectId::from_legacy(0xFFFF), None);
        assert_eq!(ObjectId::from_legacy(1), Some(ObjectId::new(1)));
        assert_eq!(ObjectId::from_legacy(0xFFFE), Some(ObjectId::new(0xFFFE)));
        assert!(ObjectId::from_legacy(42).unwrap().is_legacy());
    }

    #[test]
    fn new_dynamic_is_monotonic_and_starts_at_first_dynamic() {
        let mut next = 0; // a fresh counter starts at 0 and is clamped up
        assert_eq!(ObjectId::new_dynamic(&mut next), Ok(ObjectId::FIRST_DYNAMIC));
        assert_eq!(next, 0x1_0001);
        assert_eq!(ObjectId::new_dynamic(&mut next), Ok(ObjectId::new(0x1_0001)));
        assert_eq!(ObjectId::new_dynamic(&mut next), Ok(ObjectId::new(0x1_0002)));
        assert_eq!(next, 0x1_0003);
        // A legacy-looking counter value is clamped into the dynamic range.
        let mut next = 7;
        assert_eq!(ObjectId::new_dynamic(&mut next), Ok(ObjectId::FIRST_DYNAMIC));
        assert_eq!(next, 0x1_0001);
    }

    #[test]
    fn new_dynamic_errors_when_the_range_is_exhausted() {
        let mut next = ObjectId::LAST_DYNAMIC.raw();
        assert_eq!(
            ObjectId::new_dynamic(&mut next),
            Ok(ObjectId::LAST_DYNAMIC)
        );
        assert_eq!(next, 0xFFFF_FFFF);
        assert_eq!(
            ObjectId::new_dynamic(&mut next),
            Err(ObjectIdError::DynamicExhausted { next: 0xFFFF_FFFF })
        );
        // The exhausted counter stays exhausted (no wrap-around / reuse).
        assert_eq!(
            ObjectId::new_dynamic(&mut next),
            Err(ObjectIdError::DynamicExhausted { next: 0xFFFF_FFFF })
        );
    }

    #[test]
    fn display_and_from_str_roundtrip() {
        let id = ObjectId::new(123_456);
        assert_eq!(id.to_string(), "123456");
        assert_eq!("123456".parse::<ObjectId>(), Ok(id));
        assert_eq!("  7 ".parse::<ObjectId>(), Ok(ObjectId::new(7)));
        assert_eq!(
            "4294967295".parse::<ObjectId>(),
            Err(ObjectIdError::Invalid(0xFFFF_FFFF))
        );
        assert_eq!("65535".parse::<ObjectId>(), Err(ObjectIdError::Invalid(0xFFFF)));
        assert_eq!("0".parse::<ObjectId>(), Err(ObjectIdError::Invalid(0)));
        assert!(matches!(
            "abc".parse::<ObjectId>(),
            Err(ObjectIdError::Parse(_))
        ));
        assert!(matches!(
            "-1".parse::<ObjectId>(),
            Err(ObjectIdError::Parse(_))
        ));
    }

    #[test]
    fn ids_fit_exactly_into_lua_numbers() {
        // Lua numbers are f64: every u32 is exact, and LuaJIT `bit` ops are 32-bit.
        for raw in [1u32, 0xFFFE, 0x1_0000, 0x7FFF_FFFF, 0xFFFF_FFFE] {
            let id = ObjectId::new(raw);
            let as_lua = id.raw() as f64;
            assert_eq!(as_lua as u32, raw);
            assert!(id.raw() <= u32::MAX);
            assert_eq!(u32::from(id), raw);
        }
    }
}
