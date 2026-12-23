//! Error type of the Lua API layer.

use gwe_assets::AssetError;
use gwe_script::ScriptError;

/// Everything that can go wrong at the Lua API boundary.
///
/// Script failures are reported as [`ScriptError`] (compile errors keep the
/// source chunk name and message, runtime errors keep the VM traceback); no
/// script error ever panics the host.
#[derive(Debug, thiserror::Error)]
pub enum LuaApiError {
    /// A VFS / asset root operation failed (module source missing, bad path, i/o).
    #[error(transparent)]
    Asset(#[from] AssetError),

    /// The scripting VM rejected the operation (compile, runtime, native, closed).
    #[error(transparent)]
    Script(#[from] ScriptError),
}

impl LuaApiError {
    /// `true` when the failure is a Lua compile/syntax error.
    pub fn is_compile_error(&self) -> bool {
        matches!(self, Self::Script(ScriptError::Compile { .. }))
    }

    /// `true` when the failure is a Lua runtime error.
    pub fn is_runtime_error(&self) -> bool {
        matches!(self, Self::Script(ScriptError::Runtime { .. }))
    }
}
