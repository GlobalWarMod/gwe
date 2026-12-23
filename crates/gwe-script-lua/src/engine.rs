//! `LuaEngine`: the `ScriptEngine` factory for the Lua adapter.

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, OnceLock};

use gwe_script::{ScriptCapabilities, ScriptEngine, ScriptHost, ScriptResult, VmConfig, VmId};
use mlua::Lua;

use crate::vm::LuaHost;

static NEXT_VM_ID: AtomicU32 = AtomicU32::new(1);

/// Factory of Lua VMs (LuaJIT 2.1 via `mlua`, vendored build).
///
/// Every VM spawned by the engine runs on its own dedicated thread; the
/// engine is cheap to clone (it is a unit struct) and `Send + Sync`.
#[derive(Clone, Copy, Debug, Default)]
pub struct LuaEngine;

impl LuaEngine {
    /// Creates the engine. VM threads are only started on [`ScriptEngine::spawn_vm`].
    pub fn new() -> Self {
        Self
    }
}

impl ScriptEngine for LuaEngine {
    fn capabilities(&self) -> ScriptCapabilities {
        detect_capabilities()
    }

    fn spawn_vm(&self, config: VmConfig) -> ScriptResult<Arc<dyn ScriptHost>> {
        let capabilities = detect_capabilities();
        let id = VmId(NEXT_VM_ID.fetch_add(1, Ordering::Relaxed));
        let host = LuaHost::spawn(config, id, capabilities)?;
        Ok(Arc::new(host))
    }
}

/// Capabilities of the backend, queried once from a throwaway Lua state.
fn detect_capabilities() -> ScriptCapabilities {
    static CACHE: OnceLock<ScriptCapabilities> = OnceLock::new();
    CACHE.get_or_init(compute_capabilities).clone()
}

fn compute_capabilities() -> ScriptCapabilities {
    let lua = Lua::new();
    let version = lua
        .load(
            "local j = rawget(_G, 'jit'); if j and j.version then return j.version end; return _VERSION",
        )
        .eval::<String>()
        .unwrap_or_else(|_| "unknown".to_owned());
    let jit = lua
        .load(
            "local j = rawget(_G, 'jit'); if not j then return false end \
             local ok, status = pcall(j.status); if not ok or not status then return false end \
             local _, value = j.status(); return (tonumber(value) or 1) > 0",
        )
        .eval::<bool>()
        .unwrap_or(false);
    ScriptCapabilities {
        backend: "lua".to_owned(),
        version,
        jit,
        userdata: true,
        hot_reload: true,
        event_batches: true,
        parallel_vms: true,
        sandbox: true,
        instruction_limit: true,
        time_limit: true,
    }
}