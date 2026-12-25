//! Core asset contracts for GWE.
//!
//! * [`AssetRoot`] — virtual file system root over a `gamedata` directory tree.
//! * [`ltx`] — X-Ray / GlobalWar `.ltx` parser (sections, inheritance, `#include`).
//!
//! Format-specific readers (DDS, OGF, OMF, THM, level containers, ...) live in
//! `gwe-assets-xray` and are built on top of the contract defined here.

pub mod layers;
pub mod ltx;
pub mod vfs_layered;
pub mod vfs;

pub use layers::{
    glob_match, parse_scoped_path, Layer, LayerId, ScopedPath, VfsEntry, VfsError, VfsFile,
    VfsMeta,
};
pub use ltx::{LtxDocument, LtxSection};
pub use vfs::{decode_text, AssetError, AssetRoot};
pub use vfs_layered::Vfs;
