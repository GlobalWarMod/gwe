//! GWE save core (plan 44, stages 44B + the storage part of 44C).
//!
//! A dependency-free library shared by the application save loader (44B) and
//! the Lua `gwe.save.*` layer (44C). It owns the on-disk and in-memory formats
//! of GWE world saves; it knows nothing about gameplay state, the scripting VM
//! or the application.
//!
//! # Layers
//!
//! | module | contents |
//! |---|---|
//! | [`codec`] | little-endian [`Writer`] / bounds-checked [`Reader`], [`Limits`] |
//! | [`value`] | deterministic serialization of pure data tables ([`TableGraph`], [`Value`], [`Key`]) |
//! | [`container`] | the `GWESAVE\0` v1 file: [`SaveMetadata`], [`Section`], [`SaveFile`] |
//! | [`lua`] | the `Lua` section payload: named byte blocks written by hooks / `gwe.save.write` |
//! | [`slot`] | slot files on disk: [`SlotManager`], atomic write, [`SlotInfo`] listing |
//! | [`io`] | [`SlotIo`]: bounded background write queue + IO thread for encoded slots |
//! | [`crc32`] | CRC32 (IEEE 802.3) trailer of the container |
//!
//! | [`registry`] | [`SaveRegistries`]: owner-tagged save section and hook registries (plan 45 API-2b) |
//! # Container (`GWESAVE\0` v1)
//!
//! All integers are little-endian; strings are a `u32` byte length followed by
//! UTF-8 bytes ("string"); byte blobs use the same framing ("bytes").
//!
//! | field | size | notes |
//! |---|---|---|
//! | magic | 8 | `GWESAVE\0` ([`MAGIC`]) |
//! | version | u32 | [`FORMAT_VERSION`] (1) |
//! | flags | u32 | reserved, must be 0 ([`KNOWN_FLAGS`]) |
//! | metadata | variable | [`SaveMetadata`] fields, see below |
//! | section count | u32 | at most [`MAX_SECTIONS`] |
//! | section table | repeated | `name: string`, `version: u32`, `flags: u32`, `len: u32`, `offset: u64` |
//! | payload | variable | section bytes, concatenated in section-table order |
//! | crc32 | u32 | CRC32 (IEEE) over every preceding byte |
//!
//! Metadata fields in file order: `slot: string`, `display_name: string`,
//! `level: string`, `fingerprint: [u8; 16]`, `tick: u64`, `game_time_ms: u64`,
//! `hours: f64` (raw IEEE bits), `saved_at_ms: u64`, `engine_version: string`.
//! `offset` is relative to the start of the payload.
//!
//! # Determinism
//!
//! [`SaveFile::encode`] sorts sections by name (bytewise ascending) and lays
//! the payload out in that order, so the same [`SaveFile`] always produces the
//! exact same bytes. [`SaveFile::parse`] accepts any section-table order and
//! re-sorts the sections after parsing, so `encode(parse(x)) == x` for every
//! canonical file.
//!
//! # Robustness
//!
//! Parsing never trusts lengths from the file: every read is bounds checked,
//! counts and string lengths are capped ([`Limits`] and the `MAX_*`
//! constants), and any truncated, corrupted or hostile input yields a typed
//! [`SaveError`] instead of a panic. X-Ray saves (`.scoc`/`.scop`) are not
//! supported (decision D10).

#![forbid(unsafe_code)]
#![warn(missing_docs)]

pub mod codec;
pub mod container;
pub mod crc32;
pub mod error;
pub mod io;
pub mod lua;
pub mod slot;
pub mod registry;
pub mod value;

pub use codec::{Limits, Reader, Writer};
pub use registry::{
    default_order, is_valid_addon_section_name, is_valid_section_name, save_hook_value,
    section_value, SaveHookDef, SaveHookPoint, SaveRegistries, SaveRegistryCounts,
    SectionDef, SectionMigration, BUILTIN_PROVIDER, ORDER_ADDON, ORDER_ENGINE, ORDER_LUA,
};
pub use container::{
    encode_calls, encode_calls_total, reset_encode_calls, SaveFile, SaveMetadata, Section,
    FORMAT_VERSION, KNOWN_FLAGS, KNOWN_SECTION_FLAGS, MAGIC, MAX_FILE_BYTES,
    MAX_META_STRING_BYTES, MAX_SECTION_BYTES, MAX_SECTIONS, MAX_SECTION_NAME_BYTES,
    SECTION_FLAG_REQUIRED,
};
pub use crc32::crc32;
pub use error::SaveError;
pub use io::{
    IoHooks, IoStats, JobId, JobOutcome, JobStatus, SaveKind, ShutdownOutcome, SlotIo,
    SubmitError, WaitSlotError, CompletionSink, DEFAULT_MAX_JOB_BYTES, DEFAULT_MAX_PENDING,
    DEFAULT_MAX_PENDING_BYTES, DEFAULT_SHUTDOWN_TIMEOUT_MS, MAX_RETAINED_OUTCOMES,
};
pub use lua::{LuaBlock, LuaSection, BLOCK_FORMAT_VERSION, LUA_SECTION_NAME, LUA_SECTION_VERSION};
pub use slot::{
    validate_slot_name, write_file_atomic, EncodedSlot, ResolvedSlot, SlotError, SlotInfo,
    SlotManager, SlotSource, MAX_SLOT_NAME_BYTES, SAVES_DIR_NAME, SLOT_EXTENSION,
};
pub use value::{Key, NumKey, Table, TableGraph, Value};
