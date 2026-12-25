//! Payload of the `Lua` container section: named byte blocks written by
//! Lua `gwe.save` hooks.
//!
//! One [`LuaSection`] holds two lists of [`LuaBlock`]s: the **hook blocks**
//! (one per `on_save` hook that completed, in hook order) and the **raw
//! blocks** (`gwe.save.write(name, fn)`), each written as `name`, a version
//! (`u32`), and `data` (`u32` length + bytes).
//!
//! # Wire format (`Lua` section, version [`LUA_SECTION_VERSION`] = 1)
//!
//! All integers little-endian; `string` = `u32` length + UTF-8 bytes; `bytes`
//! = `u32` length + raw bytes.
//!
//! | field | size | notes |
//! |---|---|---|
//! | hook count | u32 | at most [`MAX_BLOCKS`] |
//! | hook blocks | repeated | `name: string`, `version: u32`, `data: bytes` |
//! | raw count | u32 | at most [`MAX_BLOCKS`] |
//! | raw blocks | repeated | `name: string`, `version: u32`, `data: bytes` |
//!
//! `version` is the block framing version ([`BLOCK_FORMAT_VERSION`] = 1,
//! reserved for future changes of the block record); the module's own data
//! version is the first field the module writes inside `data` (for example
//! `w:u32(2)` in the `on_save` hook, read back with `r:u32()` in `on_load`).
//!
//! Limits (see [`Limits`]): a block `name` is 1..=[`MAX_BLOCK_NAME_BYTES`]
//! bytes without control characters, block data is at most
//! `limits.max_block_bytes`, and all blocks together are at most
//! `limits.max_section_bytes`.

use crate::codec::{Limits, Reader, Writer};
use crate::container::Section;
use crate::error::SaveError;

/// Container section name of the Lua blocks.
pub const LUA_SECTION_NAME: &str = "Lua";
/// Version of the `Lua` section payload format written by this build.
pub const LUA_SECTION_VERSION: u32 = 1;
/// Framing version of one [`LuaBlock`] record.
pub const BLOCK_FORMAT_VERSION: u32 = 1;
/// Maximum number of blocks in each of the two lists ([`LuaSection::hooks`]
/// and [`LuaSection::raw`]).
pub const MAX_BLOCKS: usize = 1024;
/// Maximum byte length of a block name.
pub const MAX_BLOCK_NAME_BYTES: usize = 256;

/// One named byte block of the `Lua` section.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LuaBlock {
    /// Block name: the hook name (`"mod_a"`, `"mod_a#2"`, `"global"`) for a
    /// hook block, or the name passed to `gwe.save.write` for a raw block.
    pub name: String,
    /// Framing version of the block record ([`BLOCK_FORMAT_VERSION`]).
    pub version: u32,
    /// Raw bytes the module wrote.
    pub data: Vec<u8>,
}

impl LuaBlock {
    /// Block with the current framing version.
    pub fn new(name: impl Into<String>, data: impl Into<Vec<u8>>) -> Self {
        Self {
            name: name.into(),
            version: BLOCK_FORMAT_VERSION,
            data: data.into(),
        }
    }
}

/// Payload of the `Lua` container section: hook blocks and raw blocks.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LuaSection {
    /// Blocks written by `gwe.save.on_save` hooks, in hook order.
    pub hooks: Vec<LuaBlock>,
    /// Blocks written with `gwe.save.write(name, fn)`.
    pub raw: Vec<LuaBlock>,
}

impl LuaSection {
    /// Empty section.
    pub fn new() -> Self {
        Self::default()
    }

    /// `true` when neither list has a block.
    pub fn is_empty(&self) -> bool {
        self.hooks.is_empty() && self.raw.is_empty()
    }

    /// Total number of blocks in both lists.
    pub fn block_count(&self) -> usize {
        self.hooks.len() + self.raw.len()
    }

    /// Hook block called `name`.
    pub fn hook(&self, name: &str) -> Option<&LuaBlock> {
        self.hooks.iter().find(|block| block.name == name)
    }

    /// Raw block called `name`.
    pub fn raw_block(&self, name: &str) -> Option<&LuaBlock> {
        self.raw.iter().find(|block| block.name == name)
    }

    /// Looks `name` up in the hook blocks first, then in the raw blocks
    /// (what `gwe.save.read(name)` returns).
    pub fn find(&self, name: &str) -> Option<&LuaBlock> {
        self.hooks
            .iter()
            .chain(self.raw.iter())
            .find(|block| block.name == name)
    }

    /// Appends a hook block; fails on a duplicate name or an invalid name.
    pub fn add_hook(&mut self, block: LuaBlock) -> Result<(), SaveError> {
        add_block(&mut self.hooks, block)
    }

    /// Appends a raw block; fails on a duplicate name or an invalid name.
    pub fn add_raw(&mut self, block: LuaBlock) -> Result<(), SaveError> {
        add_block(&mut self.raw, block)
    }

    /// Encodes the section payload (see the module docs).
    pub fn encode(&self, limits: &Limits) -> Result<Vec<u8>, SaveError> {
        let mut w = Writer::new();
        write_blocks(&mut w, &self.hooks, "hook blocks", limits)?;
        write_blocks(&mut w, &self.raw, "raw blocks", limits)?;
        let bytes = w.into_vec();
        if bytes.len() > limits.max_section_bytes {
            return Err(SaveError::LimitExceeded {
                what: "Lua section bytes",
                value: bytes.len(),
                limit: limits.max_section_bytes,
            });
        }
        Ok(bytes)
    }

    /// Decodes and validates a section payload.
    pub fn decode(bytes: &[u8], limits: &Limits) -> Result<Self, SaveError> {
        if bytes.len() > limits.max_section_bytes {
            return Err(SaveError::LimitExceeded {
                what: "Lua section bytes",
                value: bytes.len(),
                limit: limits.max_section_bytes,
            });
        }
        let mut r = Reader::new(bytes);
        let hooks = read_blocks(&mut r, "hook blocks", limits)?;
        let raw = read_blocks(&mut r, "raw blocks", limits)?;
        if r.remaining() != 0 {
            return Err(SaveError::TrailingBytes(r.remaining()));
        }
        Ok(Self { hooks, raw })
    }

    /// Wraps the encoded payload into a `Lua` container [`Section`].
    pub fn to_section(&self, limits: &Limits) -> Result<Section, SaveError> {
        Ok(Section::new(LUA_SECTION_NAME, LUA_SECTION_VERSION, self.encode(limits)?))
    }

    /// Decodes a container [`Section`] that must be the `Lua` section
    /// (version [`LUA_SECTION_VERSION`]).
    pub fn from_section(section: &Section, limits: &Limits) -> Result<Self, SaveError> {
        if section.name != LUA_SECTION_NAME {
            return Err(SaveError::WrongSection {
                expected: LUA_SECTION_NAME,
                found: section.name.clone(),
            });
        }
        if section.version != LUA_SECTION_VERSION {
            return Err(SaveError::UnsupportedVersion {
                found: section.version,
                supported: LUA_SECTION_VERSION,
            });
        }
        Self::decode(&section.bytes, limits)
    }
}

/// Validates a block name: non-empty, at most [`MAX_BLOCK_NAME_BYTES`] bytes
/// and no control characters.
pub fn validate_block_name(name: &str) -> Result<(), SaveError> {
    if name.is_empty() || name.len() > MAX_BLOCK_NAME_BYTES || name.chars().any(char::is_control) {
        return Err(SaveError::InvalidBlockName(name.to_owned()));
    }
    Ok(())
}

fn add_block(list: &mut Vec<LuaBlock>, block: LuaBlock) -> Result<(), SaveError> {
    validate_block_name(&block.name)?;
    if list.iter().any(|existing| existing.name == block.name) {
        return Err(SaveError::DuplicateBlock(block.name));
    }
    if list.len() >= MAX_BLOCKS {
        return Err(SaveError::TooManyBlocks {
            blocks: list.len() + 1,
            max: MAX_BLOCKS,
        });
    }
    list.push(block);
    Ok(())
}

fn write_blocks(
    w: &mut Writer,
    blocks: &[LuaBlock],
    what: &'static str,
    limits: &Limits,
) -> Result<(), SaveError> {
    if blocks.len() > MAX_BLOCKS {
        return Err(SaveError::TooManyBlocks {
            blocks: blocks.len(),
            max: MAX_BLOCKS,
        });
    }
    let mut total = 0usize;
    let mut seen: Vec<&str> = Vec::with_capacity(blocks.len());
    w.u32(blocks.len() as u32);
    for block in blocks {
        validate_block_name(&block.name)?;
        if seen.contains(&block.name.as_str()) {
            return Err(SaveError::DuplicateBlock(block.name.clone()));
        }
        seen.push(&block.name);
        if block.data.len() > limits.max_block_bytes {
            return Err(SaveError::LimitExceeded {
                what,
                value: block.data.len(),
                limit: limits.max_block_bytes,
            });
        }
        total += block.data.len() + block.name.len() + 12;
        if total > limits.max_section_bytes {
            return Err(SaveError::LimitExceeded {
                what: "Lua section bytes",
                value: total,
                limit: limits.max_section_bytes,
            });
        }
        w.str(&block.name);
        w.u32(block.version);
        w.bytes(&block.data);
    }
    Ok(())
}

fn read_blocks(
    r: &mut Reader<'_>,
    what: &'static str,
    limits: &Limits,
) -> Result<Vec<LuaBlock>, SaveError> {
    let count = r.u32()? as usize;
    if count > MAX_BLOCKS {
        return Err(SaveError::TooManyBlocks {
            blocks: count,
            max: MAX_BLOCKS,
        });
    }
    // Each block needs at least: name length + version + data length.
    if count > r.remaining() / 12 {
        return Err(SaveError::Truncated {
            what,
            needed: count.saturating_mul(12),
            available: r.remaining(),
        });
    }
    let mut blocks: Vec<LuaBlock> = Vec::with_capacity(count);
    for _ in 0..count {
        let name = r.str_limited(MAX_BLOCK_NAME_BYTES, "Lua block name")?.to_owned();
        validate_block_name(&name)?;
        if blocks.iter().any(|block| block.name == name) {
            return Err(SaveError::DuplicateBlock(name));
        }
        let version = r.u32()?;
        let data = r.bytes_limited(limits.max_block_bytes, what)?.to_vec();
        blocks.push(LuaBlock {
            name,
            version,
            data,
        });
    }
    Ok(blocks)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn section_roundtrip_is_deterministic() {
        let mut section = LuaSection::new();
        section
            .add_hook(LuaBlock::new("mod_a", vec![2, 0, 0, 0, 1, 2, 3]))
            .unwrap();
        section
            .add_hook(LuaBlock::new("mod_a#2", Vec::new()))
            .unwrap();
        section
            .add_raw(LuaBlock::new("quests", b"raw-bytes\0\xFF".to_vec()))
            .unwrap();
        let limits = Limits::default();
        let bytes = section.encode(&limits).unwrap();
        assert_eq!(section.encode(&limits).unwrap(), bytes);
        let decoded = LuaSection::decode(&bytes, &limits).unwrap();
        assert_eq!(decoded, section);
        assert_eq!(decoded.hook("mod_a").unwrap().data, vec![2, 0, 0, 0, 1, 2, 3]);
        assert_eq!(decoded.hook("mod_a").unwrap().version, BLOCK_FORMAT_VERSION);
        assert!(decoded.hook("quests").is_none());
        assert_eq!(decoded.raw_block("quests").unwrap().data, b"raw-bytes\0\xFF");
        assert_eq!(decoded.find("mod_a").unwrap().name, "mod_a");
        assert_eq!(decoded.find("quests").unwrap().name, "quests");
        assert_eq!(decoded.block_count(), 3);
        // Container section wrapper.
        let wrapped = section.to_section(&limits).unwrap();
        assert_eq!(wrapped.name, LUA_SECTION_NAME);
        assert_eq!(wrapped.version, LUA_SECTION_VERSION);
        assert_eq!(wrapped.bytes, bytes);
        assert_eq!(LuaSection::from_section(&wrapped, &limits).unwrap(), section);
        // Wrong section name / version are clear errors.
        let other = Section::new("World/Sim", 1, bytes.clone());
        assert_eq!(
            LuaSection::from_section(&other, &limits),
            Err(SaveError::WrongSection {
                expected: "Lua",
                found: "World/Sim".to_owned()
            })
        );
        let wrong_version = Section::new(LUA_SECTION_NAME, 2, bytes.clone());
        assert_eq!(
            LuaSection::from_section(&wrong_version, &limits),
            Err(SaveError::UnsupportedVersion {
                found: 2,
                supported: LUA_SECTION_VERSION
            })
        );
        // Empty section round-trips (two zero counts).
        let empty = LuaSection::new();
        let bytes = empty.encode(&limits).unwrap();
        assert_eq!(bytes, vec![0, 0, 0, 0, 0, 0, 0, 0]);
        assert_eq!(LuaSection::decode(&bytes, &limits).unwrap(), empty);
        assert!(empty.is_empty());
    }

    #[test]
    fn invalid_names_duplicates_limits_and_truncation_are_errors() {
        let mut section = LuaSection::new();
        assert_eq!(
            section.add_hook(LuaBlock::new("", Vec::new())),
            Err(SaveError::InvalidBlockName(String::new()))
        );
        assert!(matches!(
            section.add_hook(LuaBlock::new("a\nb", Vec::new())),
            Err(SaveError::InvalidBlockName(_))
        ));
        assert!(matches!(
            section.add_hook(LuaBlock::new("x".repeat(MAX_BLOCK_NAME_BYTES + 1), Vec::new())),
            Err(SaveError::InvalidBlockName(_))
        ));
        section.add_hook(LuaBlock::new("mod", Vec::new())).unwrap();
        assert_eq!(
            section.add_hook(LuaBlock::new("mod", Vec::new())),
            Err(SaveError::DuplicateBlock("mod".to_owned()))
        );
        // The same name is fine in the other list (hooks and raw are separate).
        section.add_raw(LuaBlock::new("mod", Vec::new())).unwrap();
        // Block size limit on encode and decode.
        let mut limits = Limits::default();
        limits.max_block_bytes = 4;
        let mut big = LuaSection::new();
        big.add_hook(LuaBlock::new("mod", vec![0u8; 5])).unwrap();
        assert!(matches!(
            big.encode(&limits),
            Err(SaveError::LimitExceeded { what: "hook blocks", .. })
        ));
        let bytes = big.encode(&Limits::default()).unwrap();
        assert!(matches!(
            LuaSection::decode(&bytes, &limits),
            Err(SaveError::LimitExceeded { what: "hook blocks", .. })
        ));
        // Section size limit.
        let mut limits = Limits::default();
        limits.max_section_bytes = 16;
        let mut small = LuaSection::new();
        small.add_hook(LuaBlock::new("mod", vec![0u8; 12])).unwrap();
        assert!(matches!(
            small.encode(&limits),
            Err(SaveError::LimitExceeded { what: "Lua section bytes", .. })
        ));
        // Too many blocks.
        let mut many = LuaSection::new();
        for i in 0..MAX_BLOCKS {
            many.add_raw(LuaBlock::new(format!("raw{i}"), Vec::new()))
                .unwrap();
        }
        assert!(matches!(
            many.add_raw(LuaBlock::new("overflow", Vec::new())),
            Err(SaveError::TooManyBlocks { .. })
        ));
        // Every truncation of a valid payload is a clean error.
        let bytes = section.encode(&Limits::default()).unwrap();
        for cut in 0..bytes.len() {
            assert!(
                LuaSection::decode(&bytes[..cut], &Limits::default()).is_err(),
                "prefix {cut} must not decode"
            );
        }
        // Trailing bytes and forged huge counts.
        let mut extended = bytes.clone();
        extended.push(0);
        assert!(matches!(
            LuaSection::decode(&extended, &Limits::default()),
            Err(SaveError::TrailingBytes(1))
        ));
        let mut forged = Writer::new();
        forged.u32((MAX_BLOCKS + 1) as u32);
        assert!(matches!(
            LuaSection::decode(&forged.into_vec(), &Limits::default()),
            Err(SaveError::TooManyBlocks { .. })
        ));
        let mut forged = Writer::new();
        forged.u32(1000);
        assert!(matches!(
            LuaSection::decode(&forged.into_vec(), &Limits::default()),
            Err(SaveError::Truncated { .. })
        ));
        // Duplicate block name in a hand-built stream.
        let mut forged = Writer::new();
        forged.u32(2);
        forged.str("a");
        forged.u32(1);
        forged.bytes(&[]);
        forged.str("a");
        forged.u32(1);
        forged.bytes(&[]);
        forged.u32(0);
        assert_eq!(
            LuaSection::decode(&forged.into_vec(), &Limits::default()),
            Err(SaveError::DuplicateBlock("a".to_owned()))
        );
    }
}
