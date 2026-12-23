//! Capabilities and per-VM configuration.

use std::time::Duration;

/// How much of the scripting standard library / host access a VM gets.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum SandboxLevel {
    /// Full safe standard library including `io`, `os` and `package`.
    /// `debug` and (LuaJIT) `ffi` are never loaded by adapters. Only for first-party scripts.
    Trusted,
    /// Safe standard library without file-system and process access
    /// (`io`, `package`, `os.execute`, `dofile`, `loadfile`, `ffi` removed).
    #[default]
    Standard,
    /// Minimal set: base, `string`, `table`, `math`, `bit`; no `os`, `io`, `debug`, `package`.
    Strict,
}

/// Per-call budgets enforced by the VM.
///
/// Both limits apply to a single host â†’ script entry (one `eval`, `call`,
/// `load_module`, `drain_events`, ...). Enforcement uses a VM debug hook, which
/// on LuaJIT means the guarded execution runs in the interpreter (JIT is off
/// while a hook is active); VMs without limits configured pay no hook cost.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct VmLimits {
    /// Maximum Lua instructions (approximate: checked every hook page) per call.
    pub max_instructions_per_call: Option<u64>,
    /// Maximum wall-clock time per call.
    pub max_time_per_call: Option<Duration>,
}

impl VmLimits {
    /// Limits that never trigger.
    pub const UNLIMITED: Self = Self {
        max_instructions_per_call: None,
        max_time_per_call: None,
    };

    /// `true` when neither limit is set (adapters then install no debug hook).
    pub fn is_unlimited(&self) -> bool {
        self.max_instructions_per_call.is_none() && self.max_time_per_call.is_none()
    }

    /// Sets the instruction budget.
    pub fn with_max_instructions(mut self, instructions: u64) -> Self {
        self.max_instructions_per_call = Some(instructions);
        self
    }

    /// Sets the wall-clock budget.
    pub fn with_max_time(mut self, time: Duration) -> Self {
        self.max_time_per_call = Some(time);
        self
    }
}

/// Configuration of one VM instance.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VmConfig {
    /// Human-readable name, used in thread names and diagnostics.
    pub name: String,
    /// Library/host access level.
    pub sandbox: SandboxLevel,
    /// Per-call budgets.
    pub limits: VmLimits,
}

impl Default for VmConfig {
    fn default() -> Self {
        Self {
            name: "vm".to_owned(),
            sandbox: SandboxLevel::Standard,
            limits: VmLimits::UNLIMITED,
        }
    }
}

impl VmConfig {
    /// Config with the given name and defaults (`Standard` sandbox, no limits).
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            ..Self::default()
        }
    }

    /// Sets the sandbox level.
    pub fn with_sandbox(mut self, sandbox: SandboxLevel) -> Self {
        self.sandbox = sandbox;
        self
    }

    /// Sets per-call budgets.
    pub fn with_limits(mut self, limits: VmLimits) -> Self {
        self.limits = limits;
        self
    }
}

/// What a scripting backend (`ScriptEngine`) can do.
///
/// Consumers branch on these flags instead of assuming a concrete backend.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScriptCapabilities {
    /// Backend family, e.g. `"lua"`.
    pub backend: String,
    /// Runtime version string reported by the VM, e.g. `"LuaJIT 2.1.0-beta3"`.
    pub version: String,
    /// A JIT/AOT compiler is present and active.
    pub jit: bool,
    /// Host objects are exposed as userdata (`ScriptObject` / `ScriptValue::Object`).
    pub userdata: bool,
    /// Modules can be loaded and hot-reloaded with rollback.
    pub hot_reload: bool,
    /// Events are delivered as batches with an interning symbol table.
    pub event_batches: bool,
    /// Multiple independent VMs can run in parallel on their own threads.
    pub parallel_vms: bool,
    /// [`SandboxLevel`] restrictions are enforced by the backend.
    pub sandbox: bool,
    /// [`VmLimits::max_instructions_per_call`] is enforced.
    pub instruction_limit: bool,
    /// [`VmLimits::max_time_per_call`] is enforced.
    pub time_limit: bool,
}
