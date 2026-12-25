//! Error type of the save core (codec, value format, container, `Lua` section).

use std::fmt;

/// Errors returned by the save core.
///
/// Every variant is produced by a bounds check or a format validation; the
/// core never panics on malformed input.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SaveError {
    /// A read ran past the end of the buffer.
    Truncated {
        /// What was being read.
        what: &'static str,
        /// Bytes required for the read.
        needed: usize,
        /// Bytes actually available.
        available: usize,
    },
    /// A boolean byte was neither `0` nor `1`.
    InvalidBool(u8),
    /// A string field is not valid UTF-8.
    InvalidUtf8(&'static str),
    /// A length, count or depth exceeds a configured limit.
    LimitExceeded {
        /// What hit the limit.
        what: &'static str,
        /// Value found.
        value: usize,
        /// Configured limit.
        limit: usize,
    },
    /// A pure-value tag byte is not defined by the format.
    UnknownTag(u8),
    /// A `REF` tag points at a table id that was never opened.
    DanglingRef(u32),
    /// A `Value::Table(id)` refers to a table that is not in the graph.
    MissingTable(u32),
    /// The same key appears twice in one table.
    DuplicateKey(String),
    /// Table keys are not in canonical ascending order.
    KeysNotAscending {
        /// Entry index (0-based) of the offending key.
        index: usize,
    },
    /// A key has a type that cannot be a pure-value key, or is NaN.
    InvalidKey(String),
    /// Bytes remain after a complete value or container.
    TrailingBytes(usize),
    /// The file does not start with `GWESAVE\0`.
    BadMagic,
    /// The container format version is not supported by this build.
    UnsupportedVersion {
        /// Version found in the file.
        found: u32,
        /// Version supported by this build.
        supported: u32,
    },
    /// Undefined bits set in the container header flags.
    UnknownFlags(u32),
    /// Undefined bits set in a section's flags.
    UnknownSectionFlags {
        /// Section name.
        section: String,
        /// Flags found in the file.
        flags: u32,
    },
    /// The container declares more sections than allowed.
    TooManySections(usize),
    /// The same section name appears twice.
    DuplicateSection(String),
    /// A section name is empty, too long or contains control characters.
    InvalidSectionName(String),
    /// The stored CRC32 does not match the computed one.
    ChecksumMismatch {
        /// Checksum stored in the file.
        expected: u32,
        /// Checksum computed over the payload.
        actual: u32,
    },
    /// A section payload is larger than allowed.
    SectionTooLarge {
        /// Section name.
        section: String,
        /// Declared byte length.
        len: usize,
        /// Allowed byte length.
        max: usize,
    },
    /// A section's declared byte range lies outside the payload.
    SectionOutOfBounds {
        /// Section name.
        section: String,
        /// Declared offset inside the payload.
        offset: u64,
        /// Declared length.
        len: usize,
        /// Payload byte length.
        payload: usize,
    },
    /// The whole file is larger than allowed.
    FileTooLarge {
        /// File byte length.
        len: usize,
        /// Allowed byte length.
        max: usize,
    },
    /// The `Lua` section carries more blocks than allowed.
    TooManyBlocks {
        /// Block count found.
        blocks: usize,
        /// Allowed block count.
        max: usize,
    },
    /// A Lua block name is empty, too long or contains control characters.
    InvalidBlockName(String),
    /// Two Lua blocks of one list share a name.
    DuplicateBlock(String),
    /// A `Lua` container section was expected but another one was given.
    WrongSection {
        /// Section name that was expected.
        expected: &'static str,
        /// Section name found.
        found: String,
    },
}

impl fmt::Display for SaveError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SaveError::Truncated {
                what,
                needed,
                available,
            } => write!(
                f,
                "truncated save data while reading {what}: need {needed} bytes, {available} available"
            ),
            SaveError::InvalidBool(byte) => {
                write!(f, "invalid boolean byte {byte} (expected 0 or 1)")
            }
            SaveError::InvalidUtf8(what) => write!(f, "save field {what} is not valid UTF-8"),
            SaveError::LimitExceeded {
                what,
                value,
                limit,
            } => write!(f, "save {what} is {value} (limit {limit})"),
            SaveError::UnknownTag(tag) => {
                write!(f, "unknown pure-value tag {tag:#04x}")
            }
            SaveError::DanglingRef(id) => {
                write!(f, "table reference {id} points at no table")
            }
            SaveError::MissingTable(id) => write!(f, "table id {id} is missing from the graph"),
            SaveError::DuplicateKey(key) => write!(f, "duplicate table key {key}"),
            SaveError::KeysNotAscending { index } => {
                write!(f, "table keys are not in ascending order at entry {index}")
            }
            SaveError::InvalidKey(message) => write!(f, "invalid table key: {message}"),
            SaveError::TrailingBytes(count) => {
                write!(f, "{count} unexpected trailing bytes")
            }
            SaveError::BadMagic => write!(f, "not a GWE save (bad magic, expected GWESAVE\\0)"),
            SaveError::UnsupportedVersion { found, supported } => write!(
                f,
                "unsupported save format version {found} (this build supports {supported})"
            ),
            SaveError::UnknownFlags(bits) => {
                write!(f, "unknown save header flags {bits:#010x}")
            }
            SaveError::UnknownSectionFlags { section, flags } => {
                write!(f, "section `{section}` has unknown flags {flags:#010x}")
            }
            SaveError::TooManySections(count) => {
                write!(f, "save declares {count} sections (maximum {})", crate::container::MAX_SECTIONS)
            }
            SaveError::DuplicateSection(name) => write!(f, "duplicate save section `{name}`"),
            SaveError::InvalidSectionName(name) => write!(f, "invalid save section name {name:?}"),
            SaveError::ChecksumMismatch { expected, actual } => write!(
                f,
                "save checksum mismatch: file has {expected:#010x}, computed {actual:#010x}"
            ),
            SaveError::SectionTooLarge {
                section,
                len,
                max,
            } => write!(f, "section `{section}` is {len} bytes (maximum {max})"),
            SaveError::SectionOutOfBounds {
                section,
                offset,
                len,
                payload,
            } => write!(
                f,
                "section `{section}` range {offset}+{len} lies outside the {payload}-byte payload"
            ),
            SaveError::FileTooLarge { len, max } => {
                write!(f, "save file is {len} bytes (maximum {max})")
            }
            SaveError::TooManyBlocks { blocks, max } => {
                write!(f, "Lua section has {blocks} blocks (maximum {max})")
            }
            SaveError::InvalidBlockName(name) => write!(f, "invalid Lua block name {name:?}"),
            SaveError::DuplicateBlock(name) => write!(f, "duplicate Lua block `{name}`"),
            SaveError::WrongSection { expected, found } => {
                write!(f, "expected a `{expected}` section, got `{found}`")
            }
        }
    }
}

impl std::error::Error for SaveError {}
