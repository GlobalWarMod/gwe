//! Deterministic binary encoding of pure Lua-style data tables.
//!
//! # Model
//!
//! A *pure value* is a boolean, a number, a string or a table whose keys are
//! numbers, strings or booleans and whose values are pure values. `nil`
//! cannot be stored in a Lua table (a `nil` value is an absent key), so the
//! format has no `nil` tag (`0x00` is reserved and rejected). Functions,
//! userdata, threads and metatables are not representable.
//!
//! Tables live in a [`TableGraph`] arena and are referenced by [`Value::Table`]
//! ids, so **shared references and cycles** are represented naturally: the
//! encoder numbers tables in the order they are first visited (0, 1, 2, ...)
//! and writes a [`TAG_REF`] back-reference (with that index) every time a
//! table that was already written is met again — including a table that
//! contains itself.
//!
//! # Wire format (tag byte + payload, little-endian)
//!
//! | tag | name | payload |
//! |---|---|---|
//! | `0x01` | `FALSE` | — |
//! | `0x02` | `TRUE` | — |
//! | `0x03` | `INT` | `i64` (8 bytes) — the integer subtype of a number |
//! | `0x04` | `FLOAT` | `f64` raw IEEE-754 bits (8 bytes; NaN payload / `-0.0` preserved) |
//! | `0x05` | `STRING` | `u32` byte length + UTF-8 bytes |
//! | `0x06` | `TABLE` | `u32` entry count, then per entry: key value, entry value |
//! | `0x07` | `REF` | `u32` table index (pre-order of `TABLE` tags, 0-based) |
//!
//! Keys use the same value tags (`FALSE`, `TRUE`, `INT`, `FLOAT`, `STRING`
//! only) and are written in canonical ascending order: numbers first
//! (ascending numeric value), then strings (bytewise lexicographic), then
//! booleans (`false` before `true`). The same order is implemented by the Lua
//! `w:table` / `r:table` helpers in `gwe-lua-api`.
//!
//! # Number discriminant
//!
//! `Value::Int` always encodes as `INT` and `Value::Float` always encodes as
//! `FLOAT`: the Rust value model is discriminant-exact and round-trips
//! bit-for-bit. The Lua layer normalises Lua numbers first (LuaJIT stores all
//! numbers as doubles): an integral number in the `i64` range is written as
//! `INT`, every other number (fractions, `±inf`, values outside `i64`, and
//! the value `-0.0`) as `FLOAT` bits. Numeric keys are normalised by
//! [`NumKey`] the same way (`NumKey::float` turns an integral value in the
//! `i64` range, including `-0.0`, into `Int`), so a key appears as `INT` or
//! `FLOAT` deterministically.
//!
//! # Canonical decoding
//!
//! [`TableGraph::decode`] checks that the input is exactly one complete
//! value, that keys are in strictly ascending canonical order (duplicates and
//! out-of-order keys are errors) and that a `REF` only points at a table that
//! was already opened. The decoder never trusts a count: every entry is
//! bounded by the limits and by the remaining input.

use std::cmp::Ordering;
use std::collections::HashMap;
use std::fmt;
use std::hash::{Hash, Hasher};

use crate::codec::{Limits, Reader, Writer};
use crate::error::SaveError;

/// Tag of the boolean `false` (a key or a value).
pub const TAG_FALSE: u8 = 0x01;
/// Tag of the boolean `true` (a key or a value).
pub const TAG_TRUE: u8 = 0x02;
/// Tag of an integer (`i64` little-endian).
pub const TAG_INT: u8 = 0x03;
/// Tag of a floating-point number (`f64` raw IEEE-754 bits, little-endian).
pub const TAG_FLOAT: u8 = 0x04;
/// Tag of a UTF-8 string (`u32` length + bytes).
pub const TAG_STRING: u8 = 0x05;
/// Tag of a table (`u32` entry count + entries).
pub const TAG_TABLE: u8 = 0x06;
/// Tag of a back-reference to an already written table (`u32` index).
pub const TAG_REF: u8 = 0x07;

/// Canonical numeric table key: an `i64` or a non-integral / out-of-range
/// `f64` (normalised by [`NumKey::float`]).
///
/// Ordering is exact numeric ordering (`INT(1) < FLOAT(1.5) < INT(2)`), so
/// [`NumKey`] is a consistent total order usable as a `BTreeMap` key.
#[derive(Clone, Copy, Debug)]
pub struct NumKey(NumKeyRepr);

#[derive(Clone, Copy, Debug)]
enum NumKeyRepr {
    Int(i64),
    Float(f64),
}

impl NumKey {
    /// A key that is an `i64` (encoded as [`TAG_INT`]).
    pub fn int(value: i64) -> Self {
        Self(NumKeyRepr::Int(value))
    }

    /// A key from an `f64`.
    ///
    /// Integral values in the `i64` range (including `-0.0`) are normalised
    /// to [`NumKeyRepr::Int`]; every other finite value, `±inf` and values
    /// outside the `i64` range stay floating-point (encoded as [`TAG_FLOAT`]
    /// bits). `NaN` is rejected: Lua does not allow `NaN` table keys either.
    pub fn float(value: f64) -> Result<Self, SaveError> {
        if value.is_nan() {
            return Err(SaveError::InvalidKey(
                "NaN is not a valid table key".to_owned(),
            ));
        }
        if value.fract() == 0.0 && value >= -9_223_372_036_854_775_808.0 && value < 9_223_372_036_854_775_808.0
        {
            Ok(Self(NumKeyRepr::Int(value as i64)))
        } else {
            Ok(Self(NumKeyRepr::Float(value)))
        }
    }

    /// The key as an `f64` (integers are widened; values beyond 2^53 lose
    /// precision, as everywhere in Lua).
    pub fn as_f64(&self) -> f64 {
        match self.0 {
            NumKeyRepr::Int(i) => i as f64,
            NumKeyRepr::Float(f) => f,
        }
    }

    /// The key as an `i64` when it is integral.
    pub fn as_i64(&self) -> Option<i64> {
        match self.0 {
            NumKeyRepr::Int(i) => Some(i),
            NumKeyRepr::Float(_) => None,
        }
    }

    /// `true` for floating-point keys.
    pub fn is_float(&self) -> bool {
        matches!(self.0, NumKeyRepr::Float(_))
    }
}

impl PartialEq for NumKey {
    fn eq(&self, other: &Self) -> bool {
        match (self.0, other.0) {
            (NumKeyRepr::Int(a), NumKeyRepr::Int(b)) => a == b,
            (NumKeyRepr::Float(a), NumKeyRepr::Float(b)) => a.to_bits() == b.to_bits(),
            _ => false,
        }
    }
}

impl Eq for NumKey {}

impl Hash for NumKey {
    fn hash<H: Hasher>(&self, state: &mut H) {
        match self.0 {
            NumKeyRepr::Int(i) => {
                0u8.hash(state);
                i.hash(state);
            }
            NumKeyRepr::Float(f) => {
                1u8.hash(state);
                f.to_bits().hash(state);
            }
        }
    }
}

/// Exact comparison of an `i64` with an `f64` (no precision loss).
fn cmp_i64_f64(int: i64, float: f64) -> Ordering {
    if float.is_nan() {
        // Normalised keys are never NaN; be total anyway.
        return Ordering::Greater;
    }
    if float == f64::INFINITY {
        return Ordering::Less;
    }
    if float == f64::NEG_INFINITY {
        return Ordering::Greater;
    }
    let floor = float.floor();
    if floor >= 9_223_372_036_854_775_808.0 {
        // float >= 2^63 > every i64.
        return Ordering::Less;
    }
    if floor < -9_223_372_036_854_775_808.0 {
        // float < -2^63 <= every i64.
        return Ordering::Greater;
    }
    let floored = floor as i64;
    match int.cmp(&floored) {
        Ordering::Equal => {
            if float > floor {
                Ordering::Less
            } else {
                Ordering::Equal
            }
        }
        other => other,
    }
}

impl Ord for NumKey {
    fn cmp(&self, other: &Self) -> Ordering {
        match (self.0, other.0) {
            (NumKeyRepr::Int(a), NumKeyRepr::Int(b)) => a.cmp(&b),
            (NumKeyRepr::Float(a), NumKeyRepr::Float(b)) => a.total_cmp(&b),
            (NumKeyRepr::Int(a), NumKeyRepr::Float(b)) => cmp_i64_f64(a, b),
            (NumKeyRepr::Float(a), NumKeyRepr::Int(b)) => cmp_i64_f64(b, a).reverse(),
        }
    }
}

impl PartialOrd for NumKey {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// A table key: a number, a string or a boolean.
///
/// The canonical order is numbers first ([`NumKey`] numeric ascending), then
/// strings (bytewise lexicographic), then booleans (`false`, `true`).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Key {
    /// Numeric key (normalised through [`NumKey`]).
    Num(NumKey),
    /// String key (UTF-8).
    Str(String),
    /// Boolean key.
    Bool(bool),
}

impl Key {
    /// Numeric key from an `i64`.
    pub fn int(value: i64) -> Self {
        Key::Num(NumKey::int(value))
    }

    /// Numeric key from an `f64` (see [`NumKey::float`]).
    pub fn float(value: f64) -> Result<Self, SaveError> {
        Ok(Key::Num(NumKey::float(value)?))
    }

    /// Short human-readable form for error messages (`"name"`, `42`, `1.5`,
    /// `true`).
    pub fn describe(&self) -> String {
        match self {
            Key::Num(NumKey(NumKeyRepr::Int(i))) => i.to_string(),
            Key::Num(NumKey(NumKeyRepr::Float(f))) => format!("{f}"),
            Key::Str(s) => {
                if s.chars().count() > 32 {
                    let head: String = s.chars().take(32).collect();
                    format!("{head:?}...")
                } else {
                    format!("{s:?}")
                }
            }
            Key::Bool(b) => b.to_string(),
        }
    }
}

impl Ord for Key {
    fn cmp(&self, other: &Self) -> Ordering {
        let rank = |key: &Key| match key {
            Key::Num(_) => 0u8,
            Key::Str(_) => 1,
            Key::Bool(_) => 2,
        };
        match (self, other) {
            (Key::Num(a), Key::Num(b)) => a.cmp(b),
            (Key::Str(a), Key::Str(b)) => a.as_bytes().cmp(b.as_bytes()),
            (Key::Bool(a), Key::Bool(b)) => a.cmp(b),
            _ => rank(self).cmp(&rank(other)),
        }
    }
}

impl PartialOrd for Key {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// A pure value: a boolean, number, string or a reference into the
/// [`TableGraph`] arena.
#[derive(Clone, Debug)]
pub enum Value {
    /// Boolean.
    Bool(bool),
    /// Integer (`TAG_INT`).
    Int(i64),
    /// Floating-point number (`TAG_FLOAT`, raw bits, bit-exact equality).
    Float(f64),
    /// UTF-8 string.
    Str(String),
    /// Table id inside the [`TableGraph`].
    Table(u32),
}

impl PartialEq for Value {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Value::Bool(a), Value::Bool(b)) => a == b,
            (Value::Int(a), Value::Int(b)) => a == b,
            (Value::Float(a), Value::Float(b)) => a.to_bits() == b.to_bits(),
            (Value::Str(a), Value::Str(b)) => a == b,
            (Value::Table(a), Value::Table(b)) => a == b,
            _ => false,
        }
    }
}

impl Eq for Value {}

impl fmt::Display for Value {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Value::Bool(b) => write!(f, "{b}"),
            Value::Int(i) => write!(f, "{i}"),
            Value::Float(n) => write!(f, "{n}"),
            Value::Str(s) => write!(f, "{s:?}"),
            Value::Table(id) => write!(f, "table#{id}"),
        }
    }
}

/// One table of a [`TableGraph`]: its entries in whatever order they were
/// built; the encoder sorts a copy into canonical key order.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Table {
    /// Key/value entries.
    pub entries: Vec<(Key, Value)>,
}

impl Table {
    /// Empty table.
    pub fn new() -> Self {
        Self::default()
    }

    /// Table from entries.
    pub fn with_entries(entries: Vec<(Key, Value)>) -> Self {
        Self { entries }
    }

    /// Looks up the value of `key`.
    pub fn get(&self, key: &Key) -> Option<&Value> {
        self.entries
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, value)| value)
    }
}

/// Arena of pure tables plus the encoder/decoder of the format described in
/// the [module docs](self).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TableGraph {
    tables: Vec<Table>,
}

impl TableGraph {
    /// Empty graph.
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds a table and returns its id (the next `u32`, starting at 0).
    pub fn add_table(&mut self, entries: Vec<(Key, Value)>) -> u32 {
        let id = self.tables.len() as u32;
        self.tables.push(Table { entries });
        id
    }

    /// Borrows table `id`.
    pub fn table(&self, id: u32) -> Option<&Table> {
        self.tables.get(id as usize)
    }

    /// Mutably borrows table `id`.
    pub fn table_mut(&mut self, id: u32) -> Option<&mut Table> {
        self.tables.get_mut(id as usize)
    }

    /// Number of tables in the graph.
    pub fn len(&self) -> usize {
        self.tables.len()
    }

    /// `true` when the graph has no tables.
    pub fn is_empty(&self) -> bool {
        self.tables.is_empty()
    }

    /// Encodes table `id` as one self-contained value.
    pub fn encode_table(&self, id: u32, limits: &Limits) -> Result<Vec<u8>, SaveError> {
        self.encode(&Value::Table(id), limits)
    }

    /// Encodes `root` as one canonical byte block.
    ///
    /// Tables are numbered in first-visit order; repeated references (shared
    /// or cyclic) become [`TAG_REF`]. The result is deterministic for the
    /// same graph: entries are sorted by [`Key`], and `allow_cycles` has no
    /// effect here (a [`TableGraph`] is already explicit; cycles are always
    /// written as references).
    pub fn encode(&self, root: &Value, limits: &Limits) -> Result<Vec<u8>, SaveError> {
        let mut buf = Writer::new();
        let mut state = EncodeState {
            emitted: HashMap::new(),
            next_wire: 0,
            tables: 0,
            entries: 0,
        };
        self.encode_value(root, 0, limits, &mut state, &mut buf)?;
        if buf.len() > limits.max_block_bytes {
            return Err(SaveError::LimitExceeded {
                what: "encoded value",
                value: buf.len(),
                limit: limits.max_block_bytes,
            });
        }
        Ok(buf.into_vec())
    }

    fn encode_value(
        &self,
        value: &Value,
        depth: usize,
        limits: &Limits,
        state: &mut EncodeState,
        buf: &mut Writer,
    ) -> Result<(), SaveError> {
        match value {
            Value::Bool(b) => buf.u8(if *b { TAG_TRUE } else { TAG_FALSE }),
            Value::Int(i) => {
                buf.u8(TAG_INT);
                buf.i64(*i);
            }
            Value::Float(f) => {
                buf.u8(TAG_FLOAT);
                buf.f64(*f);
            }
            Value::Str(s) => {
                if s.len() > limits.max_string_bytes {
                    return Err(SaveError::LimitExceeded {
                        what: "string",
                        value: s.len(),
                        limit: limits.max_string_bytes,
                    });
                }
                buf.u8(TAG_STRING);
                buf.str(s);
            }
            Value::Table(id) => {
                if let Some(&wire) = state.emitted.get(id) {
                    buf.u8(TAG_REF);
                    buf.u32(wire);
                    return Ok(());
                }
                if depth > limits.max_table_depth {
                    return Err(SaveError::LimitExceeded {
                        what: "table depth",
                        value: depth,
                        limit: limits.max_table_depth,
                    });
                }
                if state.tables >= limits.max_tables {
                    return Err(SaveError::LimitExceeded {
                        what: "tables",
                        value: state.tables + 1,
                        limit: limits.max_tables,
                    });
                }
                let table = self.table(*id).ok_or(SaveError::MissingTable(*id))?;
                let mut entries: Vec<&(Key, Value)> = table.entries.iter().collect();
                entries.sort_by(|a, b| a.0.cmp(&b.0));
                for pair in entries.windows(2) {
                    if pair[0].0 == pair[1].0 {
                        return Err(SaveError::DuplicateKey(pair[0].0.describe()));
                    }
                }
                state.entries += entries.len();
                if state.entries > limits.max_table_entries {
                    return Err(SaveError::LimitExceeded {
                        what: "table entries",
                        value: state.entries,
                        limit: limits.max_table_entries,
                    });
                }
                state.tables += 1;
                let wire = state.next_wire;
                state.next_wire += 1;
                state.emitted.insert(*id, wire);
                buf.u8(TAG_TABLE);
                buf.u32(entries.len() as u32);
                if buf.len() > limits.max_block_bytes {
                    return Err(SaveError::LimitExceeded {
                        what: "encoded value",
                        value: buf.len(),
                        limit: limits.max_block_bytes,
                    });
                }
                for (key, entry) in entries {
                    encode_key(key, limits, buf)?;
                    self.encode_value(entry, depth + 1, limits, state, buf)?;
                }
            }
        }
        if buf.len() > limits.max_block_bytes {
            return Err(SaveError::LimitExceeded {
                what: "encoded value",
                value: buf.len(),
                limit: limits.max_block_bytes,
            });
        }
        Ok(())
    }

    /// Decodes one complete canonical value from `bytes`.
    ///
    /// Fails when the input is truncated, has trailing bytes, uses an
    /// unknown tag, references an unopened table, has keys that are not in
    /// strictly ascending canonical order, or exceeds `limits`.
    pub fn decode(bytes: &[u8], limits: &Limits) -> Result<(TableGraph, Value), SaveError> {
        if bytes.len() > limits.max_block_bytes {
            return Err(SaveError::LimitExceeded {
                what: "encoded value",
                value: bytes.len(),
                limit: limits.max_block_bytes,
            });
        }
        let mut reader = Reader::new(bytes);
        let mut tables: Vec<Table> = Vec::new();
        let mut entries = 0usize;
        let value = decode_value(&mut reader, limits, 0, &mut tables, &mut entries)?;
        if reader.remaining() != 0 {
            return Err(SaveError::TrailingBytes(reader.remaining()));
        }
        Ok((TableGraph { tables }, value))
    }
}

struct EncodeState {
    emitted: HashMap<u32, u32>,
    next_wire: u32,
    tables: usize,
    entries: usize,
}

fn encode_key(key: &Key, limits: &Limits, buf: &mut Writer) -> Result<(), SaveError> {
    match key {
        Key::Num(NumKey(NumKeyRepr::Int(i))) => {
            buf.u8(TAG_INT);
            buf.i64(*i);
        }
        Key::Num(NumKey(NumKeyRepr::Float(f))) => {
            buf.u8(TAG_FLOAT);
            buf.f64(*f);
        }
        Key::Str(s) => {
            if s.len() > limits.max_string_bytes {
                return Err(SaveError::LimitExceeded {
                    what: "string key",
                    value: s.len(),
                    limit: limits.max_string_bytes,
                });
            }
            buf.u8(TAG_STRING);
            buf.str(s);
        }
        Key::Bool(b) => buf.u8(if *b { TAG_TRUE } else { TAG_FALSE }),
    }
    Ok(())
}

fn decode_key(reader: &mut Reader<'_>, limits: &Limits) -> Result<Key, SaveError> {
    let tag = reader.u8()?;
    match tag {
        TAG_FALSE => Ok(Key::Bool(false)),
        TAG_TRUE => Ok(Key::Bool(true)),
        TAG_INT => Ok(Key::Num(NumKey::int(reader.i64()?))),
        TAG_FLOAT => Ok(Key::Num(NumKey::float(reader.f64()?)?)),
        TAG_STRING => Ok(Key::Str(
            reader
                .str_limited(limits.max_string_bytes, "table key")?
                .to_owned(),
        )),
        other => Err(SaveError::InvalidKey(format!(
            "tag {other:#04x} cannot be a table key"
        ))),
    }
}

fn decode_value(
    reader: &mut Reader<'_>,
    limits: &Limits,
    depth: usize,
    tables: &mut Vec<Table>,
    entries_total: &mut usize,
) -> Result<Value, SaveError> {
    let tag = reader.u8()?;
    match tag {
        TAG_FALSE => Ok(Value::Bool(false)),
        TAG_TRUE => Ok(Value::Bool(true)),
        TAG_INT => Ok(Value::Int(reader.i64()?)),
        TAG_FLOAT => Ok(Value::Float(reader.f64()?)),
        TAG_STRING => Ok(Value::Str(
            reader
                .str_limited(limits.max_string_bytes, "string value")?
                .to_owned(),
        )),
        TAG_TABLE => {
            if depth > limits.max_table_depth {
                return Err(SaveError::LimitExceeded {
                    what: "table depth",
                    value: depth,
                    limit: limits.max_table_depth,
                });
            }
            if tables.len() >= limits.max_tables {
                return Err(SaveError::LimitExceeded {
                    what: "tables",
                    value: tables.len() + 1,
                    limit: limits.max_tables,
                });
            }
            let count = reader.u32()? as usize;
            // Every entry needs at least a key tag and a value tag: check
            // against the remaining input before anything else so a forged
            // count is a truncation error, never an allocation.
            if count > reader.remaining() / 2 {
                return Err(SaveError::Truncated {
                    what: "table entries",
                    needed: count.saturating_mul(2),
                    available: reader.remaining(),
                });
            }
            *entries_total = entries_total
                .checked_add(count)
                .ok_or(SaveError::LimitExceeded {
                    what: "table entries",
                    value: usize::MAX,
                    limit: limits.max_table_entries,
                })?;
            if *entries_total > limits.max_table_entries {
                return Err(SaveError::LimitExceeded {
                    what: "table entries",
                    value: *entries_total,
                    limit: limits.max_table_entries,
                });
            }
            let id = tables.len() as u32;
            tables.push(Table::default());
            let mut entries: Vec<(Key, Value)> = Vec::new();
            let mut previous: Option<Key> = None;
            for index in 0..count {
                let key = decode_key(reader, limits)?;
                if let Some(prev) = &previous {
                    if key == *prev {
                        return Err(SaveError::DuplicateKey(key.describe()));
                    }
                    if key < *prev {
                        return Err(SaveError::KeysNotAscending { index });
                    }
                }
                previous = Some(key.clone());
                let value = decode_value(reader, limits, depth + 1, tables, entries_total)?;
                entries.push((key, value));
            }
            tables[id as usize] = Table { entries };
            Ok(Value::Table(id))
        }
        TAG_REF => {
            let wire = reader.u32()?;
            if wire as usize >= tables.len() {
                return Err(SaveError::DanglingRef(wire));
            }
            Ok(Value::Table(wire))
        }
        other => Err(SaveError::UnknownTag(other)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn k_int(i: i64) -> Key {
        Key::int(i)
    }

    fn k_str(s: &str) -> Key {
        Key::Str(s.to_owned())
    }

    fn sample_graph() -> (TableGraph, u32) {
        let mut graph = TableGraph::new();
        let inner = graph.add_table(vec![
            (k_int(1), Value::Int(10)),
            (k_str("hp"), Value::Int(95)),
            (k_str("pos"), Value::Int(7)),
            (Key::Bool(true), Value::Str("да".to_owned())),
        ]);
        let empty = graph.add_table(Vec::new());
        let root = graph.add_table(vec![
            (k_str("agent"), Value::Table(inner)),
            (k_str("empty"), Value::Table(empty)),
            (k_str("flag"), Value::Bool(false)),
            (k_str("ratio"), Value::Float(0.5)),
            (k_str("name"), Value::Str("Сталкер".to_owned())),
            (k_int(1), Value::Int(-1)),
            (k_int(2), Value::Float(f64::from_bits(0x7FF8_0000_0000_1234))),
            (k_int(3), Value::Float(-0.0)),
        ]);
        (graph, root)
    }

    #[test]
    fn roundtrip_is_exact_and_deterministic() {
        let (graph, root) = sample_graph();
        let limits = Limits::default();
        let bytes = graph.encode_table(root, &limits).unwrap();
        let (decoded, value) = TableGraph::decode(&bytes, &limits).unwrap();
        // Decoded tables are numbered in wire order (the root is table 0);
        // content and re-encoding match the original graph.
        assert_eq!(value, Value::Table(0));
        assert_eq!(decoded.len(), graph.len());
        // The decoded root is content-equal to the original root (children are
        // renumbered to their wire order: inner = 1, empty = 2).
        assert_eq!(
            decoded.table(0).unwrap().get(&k_str("agent")),
            Some(&Value::Table(1))
        );
        assert_eq!(
            decoded.table(0).unwrap().get(&k_str("empty")),
            Some(&Value::Table(2))
        );
        assert_eq!(decoded.table(1), graph.table(0));
        assert_eq!(decoded.table(2), graph.table(1));
        // Encoding is deterministic and stable through decode→encode.
        assert_eq!(graph.encode_table(root, &limits).unwrap(), bytes);
        assert_eq!(decoded.encode_table(0, &limits).unwrap(), bytes);
        // Keys are written in canonical ascending order: numbers first, so the
        // root table's first key tag is INT. Layout: TABLE tag + u32 count,
        // then the first key tag.
        assert_eq!(bytes[0], TAG_TABLE);
        assert_eq!(bytes[5], TAG_INT);
    }

    #[test]
    fn shared_references_and_cycles_roundtrip() {
        let mut graph = TableGraph::new();
        let shared = graph.add_table(vec![(k_str("x"), Value::Int(1))]);
        let root = graph.add_table(vec![
            (k_str("a"), Value::Table(shared)),
            (k_str("b"), Value::Table(shared)),
        ]);
        // Self-cycle: table 2 contains itself and an indirect cycle (2 -> 3 -> 2).
        let cyclic = graph.add_table(vec![
            (k_str("self"), Value::Table(2)),
            (k_str("child"), Value::Table(3)),
        ]);
        assert_eq!(cyclic, 2);
        graph.add_table(vec![(k_str("back"), Value::Table(2))]);
        let limits = Limits::default();
        let bytes = graph.encode_table(root, &limits).unwrap();
        let (decoded, value) = TableGraph::decode(&bytes, &limits).unwrap();
        // Root is wire table 0, `shared` is wire table 1 (referenced twice).
        assert_eq!(value, Value::Table(0));
        assert_eq!(
            decoded.table(0).unwrap().get(&k_str("a")),
            Some(&Value::Table(1))
        );
        assert_eq!(
            decoded.table(0).unwrap().get(&k_str("b")),
            Some(&Value::Table(1))
        );
        assert_eq!(
            decoded.table(1).unwrap().get(&k_str("x")),
            Some(&Value::Int(1))
        );
        assert_eq!(decoded.encode_table(0, &limits).unwrap(), bytes);
        // The root references `shared` twice: the second occurrence is a REF
        // to wire table 1 (root itself is wire 0, `shared` is wire 1).
        assert!(bytes
            .windows(5)
            .any(|w| w[0] == TAG_REF && w[1..5] == 1u32.to_le_bytes()));
        // Cyclic part.
        let bytes = graph.encode_table(2, &limits).unwrap();
        assert_eq!(bytes.windows(5).filter(|w| w[0] == TAG_REF).count(), 2);
        let (decoded, value) = TableGraph::decode(&bytes, &limits).unwrap();
        assert_eq!(value, Value::Table(0));
        assert_eq!(decoded.len(), 2);
        assert_eq!(
            decoded.table(0).unwrap().get(&k_str("self")),
            Some(&Value::Table(0))
        );
        assert_eq!(
            decoded.table(0).unwrap().get(&k_str("child")),
            Some(&Value::Table(1))
        );
        assert_eq!(
            decoded.table(1).unwrap().get(&k_str("back")),
            Some(&Value::Table(0))
        );
        assert_eq!(decoded.encode_table(0, &limits).unwrap(), bytes);
        // A dangling reference is rejected by the decoder.
        let mut forged = Writer::new();
        forged.u8(TAG_REF);
        forged.u32(5);
        assert_eq!(
            TableGraph::decode(&forged.into_vec(), &limits),
            Err(SaveError::DanglingRef(5))
        );
    }

    #[test]
    fn missing_table_duplicate_and_unsorted_keys_are_errors() {
        let limits = Limits::default();
        let graph = TableGraph::new();
        assert_eq!(
            graph.encode(&Value::Table(0), &limits),
            Err(SaveError::MissingTable(0))
        );
        // Duplicate keys on encode.
        let mut dup = TableGraph::new();
        let id = dup.add_table(vec![(k_str("a"), Value::Int(1)), (k_str("a"), Value::Int(2))]);
        assert_eq!(
            dup.encode_table(id, &limits),
            Err(SaveError::DuplicateKey("\"a\"".to_owned()))
        );
        // Int(1) and the normalised form of 1.0 collide.
        let mut dup2 = TableGraph::new();
        let id = dup2.add_table(vec![
            (k_int(1), Value::Int(1)),
            (Key::float(1.0).unwrap(), Value::Int(2)),
        ]);
        assert_eq!(
            dup2.encode_table(id, &limits),
            Err(SaveError::DuplicateKey("1".to_owned()))
        );
        // Unsorted keys in a forged stream.
        let mut w = Writer::new();
        w.u8(TAG_TABLE);
        w.u32(2);
        w.u8(TAG_STRING);
        w.str("b");
        w.u8(TAG_FALSE);
        w.u8(TAG_STRING);
        w.str("a");
        w.u8(TAG_FALSE);
        assert_eq!(
            TableGraph::decode(&w.into_vec(), &limits),
            Err(SaveError::KeysNotAscending { index: 1 })
        );
        // Duplicate keys in a forged stream.
        let mut w = Writer::new();
        w.u8(TAG_TABLE);
        w.u32(2);
        w.u8(TAG_STRING);
        w.str("a");
        w.u8(TAG_FALSE);
        w.u8(TAG_STRING);
        w.str("a");
        w.u8(TAG_TRUE);
        assert_eq!(
            TableGraph::decode(&w.into_vec(), &limits),
            Err(SaveError::DuplicateKey("\"a\"".to_owned()))
        );
        // Reserved nil tag / unknown tags.
        assert_eq!(
            TableGraph::decode(&[0x00], &limits),
            Err(SaveError::UnknownTag(0))
        );
        assert_eq!(
            TableGraph::decode(&[0x7F], &limits),
            Err(SaveError::UnknownTag(0x7F))
        );
        // Trailing bytes.
        let mut w = Writer::new();
        w.u8(TAG_FALSE);
        w.u8(0);
        assert_eq!(
            TableGraph::decode(&w.into_vec(), &limits),
            Err(SaveError::TrailingBytes(1))
        );
        // NaN and table keys are invalid.
        assert!(matches!(
            NumKey::float(f64::NAN),
            Err(SaveError::InvalidKey(_))
        ));
        let mut w = Writer::new();
        w.u8(TAG_TABLE);
        w.u32(1);
        w.u8(TAG_TABLE);
        w.u32(0);
        w.u8(TAG_FALSE);
        assert!(matches!(
            TableGraph::decode(&w.into_vec(), &limits),
            Err(SaveError::InvalidKey(_))
        ));
    }

    #[test]
    fn canonical_key_order_is_numeric_string_boolean() {
        let mut keys = vec![
            Key::Bool(true),
            Key::Bool(false),
            k_str("b"),
            k_str("a"),
            k_int(2),
            k_int(-1),
            Key::float(1.5).unwrap(),
            Key::float(-0.5).unwrap(),
            Key::float(0.25).unwrap(),
            Key::float(f64::INFINITY).unwrap(),
        ];
        keys.sort();
        let described: Vec<String> = keys.iter().map(Key::describe).collect();
        assert_eq!(
            described,
            vec![
                "-1",
                "-0.5",
                "0.25",
                "1.5",
                "2",
                "inf",
                "\"a\"",
                "\"b\"",
                "false",
                "true"
            ]
        );
        // -0.0 and 0 normalise to Int(0); integral doubles beyond the i64
        // range stay floating-point.
        assert_eq!(NumKey::float(-0.0).unwrap(), NumKey::int(0));
        assert_eq!(NumKey::float(4.0).unwrap(), NumKey::int(4));
        assert_eq!(NumKey::float(1e300).unwrap().as_i64(), None);
        assert!(NumKey::float(1e300).unwrap().is_float());
        // Exact int/float comparison near the i64 limits.
        assert_eq!(
            NumKey::int(i64::MAX).cmp(&NumKey::float(9_223_372_036_854_775_808.0).unwrap()),
            Ordering::Less
        );
        assert_eq!(
            NumKey::int(i64::MIN).cmp(&NumKey::float(-9_223_372_036_854_775_808.0).unwrap()),
            Ordering::Equal
        );
        assert_eq!(
            NumKey::int(0).cmp(&NumKey::float(0.5).unwrap()),
            Ordering::Less
        );
    }

    #[test]
    fn limits_are_enforced_on_encode_and_decode() {
        let mut limits = Limits::default();
        limits.max_table_depth = 2;
        let mut graph = TableGraph::new();
        let leaf = graph.add_table(Vec::new());
        let mid = graph.add_table(vec![(k_str("leaf"), Value::Table(leaf))]);
        let root = graph.add_table(vec![(k_str("mid"), Value::Table(mid))]);
        // root(0) -> mid(1) -> leaf(2): depth 2 is allowed.
        assert!(graph.encode_table(root, &limits).is_ok());
        let deeper = graph.add_table(vec![(k_str("mid"), Value::Table(mid))]);
        let root2 = graph.add_table(vec![(k_str("x"), Value::Table(deeper))]);
        // root2(0) -> deeper(1) -> mid(2) -> leaf(3): depth 3 exceeds 2.
        assert!(matches!(
            graph.encode_table(root2, &limits),
            Err(SaveError::LimitExceeded { what: "table depth", .. })
        ));
        // The decoder enforces the same depth.
        let bytes = graph.encode_table(root2, &Limits::default()).unwrap();
        assert!(matches!(
            TableGraph::decode(&bytes, &limits),
            Err(SaveError::LimitExceeded { what: "table depth", .. })
        ));
        // Entries limit.
        let mut limits = Limits::default();
        limits.max_table_entries = 1;
        assert!(matches!(
            graph.encode_table(root, &limits),
            Err(SaveError::LimitExceeded { what: "table entries", .. })
        ));
        // Tables limit.
        let mut limits = Limits::default();
        limits.max_tables = 2;
        assert!(matches!(
            graph.encode_table(root, &limits),
            Err(SaveError::LimitExceeded { what: "tables", .. })
        ));
        // String limit.
        let mut limits = Limits::default();
        limits.max_string_bytes = 4;
        let mut graph = TableGraph::new();
        let id = graph.add_table(vec![(k_str("k"), Value::Str("longer".to_owned()))]);
        assert!(matches!(
            graph.encode_table(id, &limits),
            Err(SaveError::LimitExceeded { what: "string", .. })
        ));
        // Block size limit on decode.
        let bytes = graph.encode_table(id, &Limits::default()).unwrap();
        let mut limits = Limits::default();
        limits.max_block_bytes = 4;
        assert!(matches!(
            TableGraph::decode(&bytes, &limits),
            Err(SaveError::LimitExceeded { what: "encoded value", .. })
        ));
        // Forged huge entry count is a truncation error, not an allocation.
        let mut w = Writer::new();
        w.u8(TAG_TABLE);
        w.u32(1_000_000_000);
        assert!(matches!(
            TableGraph::decode(&w.into_vec(), &Limits::default()),
            Err(SaveError::Truncated { .. })
        ));
        // A count that fits the remaining bytes but exceeds max_table_entries.
        let mut w = Writer::new();
        w.u8(TAG_TABLE);
        w.u32(2);
        w.u8(TAG_FALSE);
        w.u8(TAG_FALSE);
        w.u8(TAG_TRUE);
        w.u8(TAG_FALSE);
        let bytes = w.into_vec();
        let mut limits = Limits::default();
        limits.max_table_entries = 1;
        assert!(matches!(
            TableGraph::decode(&bytes, &limits),
            Err(SaveError::LimitExceeded { what: "table entries", .. })
        ));
        // ... and it decodes fine with the default limit.
        assert!(TableGraph::decode(&bytes, &Limits::default()).is_ok());
    }

    #[test]
    fn float_bits_and_int_discriminant_roundtrip() {
        let mut graph = TableGraph::new();
        let nan = f64::from_bits(0x7FF8_0000_0000_1234);
        let id = graph.add_table(vec![
            (k_str("int"), Value::Int(2)),
            (k_str("float"), Value::Float(2.0)),
            (k_str("neg_zero"), Value::Float(-0.0)),
            (k_str("nan"), Value::Float(nan)),
            (k_str("inf"), Value::Float(f64::INFINITY)),
        ]);
        let limits = Limits::default();
        let bytes = graph.encode_table(id, &limits).unwrap();
        let (decoded, _) = TableGraph::decode(&bytes, &limits).unwrap();
        let table = decoded.table(0).unwrap();
        assert_eq!(table.get(&k_str("int")), Some(&Value::Int(2)));
        assert_eq!(table.get(&k_str("float")), Some(&Value::Float(2.0)));
        match table.get(&k_str("nan")) {
            Some(Value::Float(f)) => assert_eq!(f.to_bits(), 0x7FF8_0000_0000_1234),
            other => panic!("expected NaN, got {other:?}"),
        }
        match table.get(&k_str("neg_zero")) {
            Some(Value::Float(f)) => assert_eq!(f.to_bits(), (-0.0f64).to_bits()),
            other => panic!("expected -0.0, got {other:?}"),
        }
        assert_eq!(table.get(&k_str("inf")), Some(&Value::Float(f64::INFINITY)));
        // Wire check: the `int` entry is TAG_INT, the `float` entry TAG_FLOAT.
        // `"int"` also appears inside `"float"`? No, as a substring of no other
        // key; find the key length prefix + bytes and read the tag after it.
        let pos = bytes.windows(3).position(|w| w == b"int").expect("int key");
        assert_eq!(bytes[pos + 3], TAG_INT);
        let pos = bytes
            .windows(5)
            .position(|w| w == b"float")
            .expect("float key");
        assert_eq!(bytes[pos + 5], TAG_FLOAT);
    }
}
