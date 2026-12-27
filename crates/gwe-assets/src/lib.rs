//! Core asset contracts for GWE.
//!
//! * [`AssetRoot`] — virtual file system root over a `gamedata` directory tree.
//! * [`ltx`] — X-Ray / GlobalWar `.ltx` parser (sections, inheritance, `#include`).
//! * [`ltx_edit`] — line-preserving LTX editor (in-place value edits, line and
//!   section removal, append of new keys/sections).
//! * [`ltx_write`] — LTX writer: encodings, line endings, full serialisation,
//!   [`LtxFile`] and the write-target types re-exported from [`ltx_targets`]
//!   (`MemorySink`, `AppDataTarget`, `GamedataConfigsTarget`,
//!   `LtxSaveTarget`/`LtxSaveMode`).
//! * [`ltx_targets`] — the write targets themselves (in-memory sink, `appdata`
//!   overlay, `gamedata/configs`, the explicit save-mode selector).
//!
//! Format-specific readers (DDS, OGF, OMF, THM, level containers, ...) live in
//! `gwe-assets-xray` and are built on top of the contract defined here.

pub mod layers;
pub mod ltx;
pub mod ltx_edit;
pub mod ltx_targets;
pub mod ltx_write;
pub mod vfs_layered;
pub mod vfs;

pub use layers::{
    glob_match, parse_scoped_path, Layer, LayerId, ScopedPath, VfsEntry, VfsError, VfsFile,
    VfsMeta,
};
pub use ltx::{inheritance_chain, LtxDocument, LtxSection, MAX_INHERITANCE_DEPTH};
pub use ltx_edit::{LtxEditError, LtxEditor};
pub use ltx_write::{
    decode_ltx_bytes, detect_line_ending, encode_ltx_text, AppDataTarget, GamedataConfigsTarget,
    LtxEncoding, LtxFile, LtxLineEnding, LtxSaveMode, LtxSaveTarget, LtxTextStyle, LtxWriteError,
    LtxWriteTarget, MemorySink, MAX_LTX_WRITE_BYTES,
};
pub use vfs::{
    decode_text, resolve_gamedata_dir, resolve_gamedata_path, AssetError, AssetRoot,
};
pub use vfs_layered::{Vfs, VfsCacheStats};
