//! GWE native plugin SDK (plan 45 "Addon & Plugin API foundations", stage
//! API-0).
//!
//! * [`abi`] — C ABI v1 types and constants (`GweResult`, `GweValue`,
//!   `GweEvent`, `GwePluginDesc`, `GweSubscribeOpts`, the `GweEngineApi`
//!   function table, capability bits, hook kinds, patch op codes).
//! * [`generate_header`] — generates the canonical C header
//!   `include/gwe_plugin_api.h` from the Rust ABI definitions (single source
//!   of truth: `src/abi.rs`), including `GWE_STATIC_ASSERT` checks for every
//!   struct size, alignment and field offset computed from the Rust layout.
//! * [`sdk`] — Rust SDK skeleton: the [`Plugin`] trait, [`InitCtx`],
//!   [`SimCtx`], [`UnloadCtx`], [`SaveWriter`]/[`SaveReader`], [`EventView`]
//!   and [`EventReply`].
//!
//! Loading (`libloading`), the `GweEngineApi` dispatcher, shadow copies and
//! the `#[gwe_plugin]` macro are stage API-4 (`gwe-plugin`); API-0 freezes the
//! header and the SDK surface. Wasm plugins are excluded by owner decision Q4
//! (plan 45 §7.7): there is no Wasm ABI or crate.
//!
//! # Layout checks
//!
//! * Rust side: `tests/layout.rs` asserts `size_of`/`align_of`/`offset_of!`.
//! * C side: `tests/c_abi.rs` compiles `tests/c/gwe_plugin_api_smoke.c`
//!   (which includes `include/gwe_plugin_api.h` and runs `_Static_assert` on
//!   every struct size/offset and `GweEngineApi` field offset) with the local
//!   C compiler and runs the binary; the test skips with a message when no
//!   compiler is found.
//! * Regenerate the header after changing `abi.rs`:
//!   `cargo run -p gwe-plugin-sdk --bin gwe-plugin-sdk-gen`.

#![forbid(unsafe_code)]
#![warn(missing_docs)]

pub mod abi;
mod header;
pub mod sdk;

pub use abi::*;
pub use header::generate_header;
pub use sdk::{
    Error, EventReply, EventView, InitCtx, LogRecord, Plugin, PluginResult, SaveReader, SaveWriter,
    SimCtx, UnloadCtx,
};
