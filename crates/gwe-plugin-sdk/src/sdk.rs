//! Rust SDK skeleton of GWE native plugins (plan 45 §7.4, API-0 part).
//!
//! API-0 defines the plugin trait, the context/value types and the save
//! reader/writer used by the host (`gwe-plugin`, API-4) and by the
//! `#[gwe_plugin]` macro (API-4). Loading, dispatch, the `GweEngineApi`
//! dispatcher and the bindings to `gwe-registry` live in `gwe-plugin` (API-4);
//! this crate has no engine dependencies.

use std::fmt;

use crate::abi::{GweValue, GWE_ERROR_INVALID_ARGUMENT, PLUGIN_API_VERSION};

/// Error returned by plugin callbacks.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Error {
    code: i32,
    message: String,
}

impl Error {
    /// Build an error with a `GweResult` code (`GWE_ERROR_*`).
    pub fn new(code: i32, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    /// `GweResult` code of the error.
    pub fn code(&self) -> i32 {
        self.code
    }

    /// Human-readable message.
    pub fn message(&self) -> &str {
        &self.message
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "[{}] {}", self.code, self.message)
    }
}

impl std::error::Error for Error {}

impl From<&str> for Error {
    fn from(message: &str) -> Self {
        Self::new(crate::abi::GWE_ERROR, message)
    }
}

impl From<String> for Error {
    fn from(message: String) -> Self {
        Self::new(crate::abi::GWE_ERROR, message)
    }
}

/// Convenience alias for results returned by plugin callbacks.
pub type PluginResult<T> = Result<T, Error>;

/// Reply of [`Plugin::on_event`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EventReply {
    /// Continue delivering the event.
    Continue,
    /// Cancel the event.
    Cancel,
}

/// Plugin trait implemented by native plugins (plan 45 §7.4).
///
/// Every method has a safe default, so a plugin overrides only the phases it
/// needs. The host invokes these methods on the main thread; the
/// `#[gwe_plugin]` macro (API-4) generates `gwe_plugin_init`,
/// `gwe_plugin_api_built` and the `GwePluginDesc` callbacks that dispatch here.
pub trait Plugin: Send + Sync + 'static {
    /// Called once during `gwe_plugin_init` after the ABI handshake.
    fn on_init(&mut self, _ctx: &mut InitCtx) -> Result<(), Error> {
        Ok(())
    }

    /// Called before the library is unloaded; last chance to save state.
    fn on_unload(&mut self, _ctx: &mut UnloadCtx) {}

    /// Called when the simulation starts (level load / session start).
    fn on_sim_start(&mut self, _ctx: &mut SimCtx) {}

    /// Called on save; write versioned blocks through [`SaveWriter`].
    fn on_save(&mut self, _writer: &mut SaveWriter) -> Result<(), Error> {
        Ok(())
    }

    /// Called on load; read blocks through [`SaveReader`].
    fn on_load(&mut self, _reader: &mut SaveReader) -> Result<(), Error> {
        Ok(())
    }

    /// Called for subscribed events.
    fn on_event(&mut self, _event: &EventView<'_>) -> Result<EventReply, Error> {
        Ok(EventReply::Continue)
    }
}

/// One log line recorded through [`InitCtx::log`] (the real host forwards it
/// to the engine log; the API-0 skeleton stores it for tests).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LogRecord {
    /// Log level (`0` = error, `1` = warn, `2` = info, `3` = debug).
    pub level: u32,
    /// Message text.
    pub message: String,
}

/// Context of [`Plugin::on_init`].
#[derive(Clone, Debug)]
pub struct InitCtx {
    addon_id: String,
    api_version: u32,
    logs: Vec<LogRecord>,
}

impl InitCtx {
    /// Create a context for `addon_id` with the SDK header API version.
    pub fn new(addon_id: impl Into<String>) -> Self {
        Self {
            addon_id: addon_id.into(),
            api_version: PLUGIN_API_VERSION,
            logs: Vec::new(),
        }
    }

    /// Id of the addon that owns this plugin.
    pub fn addon_id(&self) -> &str {
        &self.addon_id
    }

    /// Plugin API version of the SDK headers.
    pub fn api_version(&self) -> u32 {
        self.api_version
    }

    /// Log a message (host forwards it with the plugin tag).
    pub fn log(&mut self, level: u32, message: impl Into<String>) {
        self.logs.push(LogRecord {
            level,
            message: message.into(),
        });
    }

    /// Recorded log lines (skeleton diagnostic).
    pub fn logs(&self) -> &[LogRecord] {
        &self.logs
    }
}

/// Context of [`Plugin::on_unload`].
#[derive(Clone, Debug)]
pub struct UnloadCtx {
    addon_id: String,
}

impl UnloadCtx {
    /// Create an unload context for `addon_id`.
    pub fn new(addon_id: impl Into<String>) -> Self {
        Self {
            addon_id: addon_id.into(),
        }
    }

    /// Id of the addon that owns this plugin.
    pub fn addon_id(&self) -> &str {
        &self.addon_id
    }
}

/// Context of simulation phases ([`Plugin::on_sim_start`]).
#[derive(Clone, Debug)]
pub struct SimCtx {
    addon_id: String,
    tick: u64,
}

impl SimCtx {
    /// Create a simulation context for `addon_id` at `tick`.
    pub fn new(addon_id: impl Into<String>, tick: u64) -> Self {
        Self {
            addon_id: addon_id.into(),
            tick,
        }
    }

    /// Id of the addon that owns this plugin.
    pub fn addon_id(&self) -> &str {
        &self.addon_id
    }

    /// Simulation tick number.
    pub fn tick(&self) -> u64 {
        self.tick
    }
}

/// Versioned save blocks written by [`Plugin::on_save`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SaveWriter {
    blocks: Vec<(String, Vec<u8>)>,
}

impl SaveWriter {
    /// Create an empty writer.
    pub fn new() -> Self {
        Self::default()
    }

    /// Write a named block. The name must be non-empty and unique.
    pub fn write(&mut self, name: &str, bytes: &[u8]) -> Result<(), Error> {
        if name.is_empty() {
            return Err(Error::new(
                GWE_ERROR_INVALID_ARGUMENT,
                "save block name must not be empty",
            ));
        }
        if self.blocks.iter().any(|(existing, _)| existing == name) {
            return Err(Error::new(
                GWE_ERROR_INVALID_ARGUMENT,
                format!("duplicate save block '{name}'"),
            ));
        }
        self.blocks.push((name.to_string(), bytes.to_vec()));
        Ok(())
    }

    /// Written blocks in write order.
    pub fn blocks(&self) -> &[(String, Vec<u8>)] {
        &self.blocks
    }

    /// Consume the writer and return the blocks.
    pub fn into_blocks(self) -> Vec<(String, Vec<u8>)> {
        self.blocks
    }
}

/// Versioned save blocks read by [`Plugin::on_load`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SaveReader {
    blocks: Vec<(String, Vec<u8>)>,
}

impl SaveReader {
    /// Create a reader over the given blocks.
    pub fn new(blocks: Vec<(String, Vec<u8>)>) -> Self {
        Self { blocks }
    }

    /// Bytes of a block by name.
    pub fn read(&self, name: &str) -> Option<&[u8]> {
        self.blocks
            .iter()
            .find(|(existing, _)| existing == name)
            .map(|(_, bytes)| bytes.as_slice())
    }

    /// Names of all available blocks.
    pub fn names(&self) -> Vec<&str> {
        self.blocks.iter().map(|(name, _)| name.as_str()).collect()
    }

    /// Number of blocks.
    pub fn len(&self) -> usize {
        self.blocks.len()
    }

    /// True when there are no blocks.
    pub fn is_empty(&self) -> bool {
        self.blocks.is_empty()
    }
}

/// View of an engine event passed to [`Plugin::on_event`].
#[derive(Clone, Copy)]
pub struct EventView<'a> {
    name: &'a str,
    args: &'a [GweValue],
}

impl<'a> EventView<'a> {
    /// Create a view over the event name and raw arguments.
    pub fn new(name: &'a str, args: &'a [GweValue]) -> Self {
        Self { name, args }
    }

    /// Event name (`<namespace>.<name>`).
    pub fn name(&self) -> &'a str {
        self.name
    }

    /// Raw arguments of the event.
    pub fn args(&self) -> &'a [GweValue] {
        self.args
    }

    /// Number of arguments.
    pub fn argc(&self) -> usize {
        self.args.len()
    }
}
