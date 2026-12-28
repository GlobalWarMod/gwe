//! Scheme/selector Lua layer (wave 18A): `gwe.logic.*` and `gwe.ai.*` natives.
//!
//! # Lua surface
//!
//! | Lua | Meaning |
//! |---|---|
//! | `gwe.logic.get_logic(id)` | table `{id, scheme, section, switches}` of the agent's active scheme/section (`nil` when unknown) |
//! | `gwe.logic.list()` | 1-based array of the same tables for every agent in the last published snapshot |
//! | `gwe.logic.stats()` | table `{tick, switches, arrivals, evaluated, agents, sections, selectors, rules}` of the simulation logic phase |
//! | `gwe.logic.set_scheme(id, scheme[, section])` | queue a host command: switch the agent to `scheme` (`walker`, `camper`, ...) / section (`walk[er]@x`) |
//! | `gwe.logic.switch_section(id, section)` | queue a host command: switch the agent to section `section` |
//! | `gwe.ai.register_selector(name, fn)` | register a Lua selector predicate `fn(input_table) -> bool` |
//! | `gwe.ai.bind_selector(from_section, selector, to_section)` | add a switch rule: while on `from_section`, when `selector` holds, switch to `to_section` |
//! | `gwe.ai._invoke_selector(name, input)` | host hook: evaluates the registered Lua predicate (used by the simulation logic phase) |
//!
//! # Threading
//!
//! Lua runs on its VM thread and the simulation runs on the host thread, so
//! everything crosses through [`LogicShared`] (`Arc<Mutex<..>>`):
//!
//! * the host publishes a read-only [`LogicSnapshot`] (scheme/section/switch
//!   counters of the last logic phase) with [`LogicShared::publish`];
//! * `set_scheme` / `switch_section` only queue [`LogicCommand`]s
//!   ([`LogicShared::push_command`]) that the host drains and applies in its
//!   commit phase ([`LogicShared::take_commands`]) — Lua never writes the
//!   simulation directly;
//! * selector registrations and switch rules live in [`LogicShared`] and are
//!   read by the host once per rule-set version ([`LogicShared::version`]).
//!   They are attributed to the module that registered them (`__gwe_module`
//!   while its chunk / hooks run): [`crate::LuaApi::unload_module`] drops the
//!   module's selectors and rules ([`LogicShared::drop_module`]), and
//!   [`crate::LuaApi::reload_module_vfs`] runs a reload cycle
//!   ([`LogicShared::begin_module_reload`] / [`LogicShared::finish_module_reload`])
//!   that keeps what the new version re-registers and drops the rest (or rolls
//!   the failed attempt back). The `gwe.ai._drop_module(module)` Lua hook
//!   exposes the same cleanup for explicit calls.
//!
//! # Budget / determinism
//!
//! The host evaluates Lua selectors only inside its budgeted logic phase
//! (bounded evaluations per tick, deterministic agent order, results cached for
//! a fixed number of ticks); with no registered selector the phase never calls
//! into Lua.

use std::sync::{Arc, Mutex};

use gwe_script::{NativeFn, ScriptError, ScriptHost, ScriptResult, ScriptValue};

use crate::error::LuaApiError;

/// Maximum number of queued logic commands kept between `push` and `take`.
pub const MAX_PENDING_LOGIC_COMMANDS: usize = 4096;
/// Maximum number of registered Lua selector names kept.
pub const MAX_LOGIC_SELECTORS: usize = 64;
/// Maximum number of Lua switch rules kept.
pub const MAX_LOGIC_RULES: usize = 256;

/// Read-only view of one agent's logic state in [`LogicSnapshot`].
#[derive(Clone, Debug, PartialEq)]
pub struct AgentLogicView {
    /// Agent / entity index.
    pub id: u32,
    /// Canonical scheme name (`walker`, `camper`, ...); static because the
    /// scheme families have fixed names.
    pub scheme: &'static str,
    /// Active section index in the host logic table.
    pub section: u32,
    /// Number of section switches performed for the agent.
    pub switches: u32,
}

/// Published state of the host logic phase (one `WorldSim::tick`).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct LogicSnapshot {
    /// Simulation tick of the snapshot.
    pub tick: u64,
    /// Total scheme switches.
    pub switches: u64,
    /// Total destination arrivals (goal `arrivals` of the sim).
    pub arrivals: u64,
    /// Agents evaluated by the selector phase (sum over ticks).
    pub evaluated: u64,
    /// Per-agent views (agent index order).
    pub agents: Vec<AgentLogicView>,
    /// Section names of the host logic table (index == section id).
    pub sections: Vec<String>,
}

/// Command queued by Lua for the host to apply (`gwe.logic.set_scheme` /
/// `gwe.logic.switch_section`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LogicCommand {
    /// Switch `entity` to `scheme` (and optionally a concrete `section` name).
    SetScheme {
        /// Target agent index.
        entity: u64,
        /// Scheme name (`walker`, `camper`, ...).
        scheme: String,
        /// Optional section name (`walker@default`); empty = the scheme default.
        section: String,
    },
    /// Switch `entity` to the section `section` (scheme family from its name).
    SwitchSection {
        /// Target agent index.
        entity: u64,
        /// Section name (`camper@guard`, ...).
        section: String,
    },
}

/// Lua switch rule (`gwe.ai.bind_selector`): while on `from_section`, when the
/// registered Lua selector `selector` holds, switch to `to_section`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LogicRule {
    /// Section the rule applies to.
    pub from_section: String,
    /// Registered Lua selector name.
    pub selector: String,
    /// Target section.
    pub to_section: String,
}

/// In-flight module reload bookkeeping (`LogicShared::begin_module_reload` /
/// `finish_module_reload`): the new module version registers its selectors and
/// rules while the old version's entries are still present.
struct ReloadState {
    /// Module being reloaded.
    module: String,
    /// Module-owned selector names present before the reload.
    old_selectors: Vec<String>,
    /// Module-owned rule indices present before the reload.
    old_rules: Vec<usize>,
    /// Old selectors re-registered by the new version.
    kept_selectors: Vec<String>,
    /// Old rules re-bound by the new version.
    kept_rules: Vec<usize>,
}

#[derive(Default)]
struct LogicInner {
    snapshot: LogicSnapshot,
    commands: Vec<(LogicCommand, Option<i64>)>,
    /// A staged queue reserves capacity in the live queue on acceptance.
    command_target: Option<LogicShared>,
    reserved_commands: usize,
    selectors: Vec<String>,
    /// Owning module of each selector entry (`None` = host / unowned).
    selector_owners: Vec<Option<String>>,
    rules: Vec<LogicRule>,
    /// Owning module of each rule entry (`None` = host / unowned).
    rule_owners: Vec<Option<String>>,
    /// Active reload cycle, if any.
    reload: Option<ReloadState>,
    version: u64,
}

/// Shared state of the scheme/selector Lua layer (created per [`crate::LuaApi`]).
#[derive(Clone, Default)]
pub struct LogicShared {
    inner: Arc<Mutex<LogicInner>>,
}

impl std::fmt::Debug for LogicShared {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let inner = self.lock();
        f.debug_struct("LogicShared")
            .field("agents", &inner.snapshot.agents.len())
            .field("selectors", &inner.selectors.len())
            .field("rules", &inner.rules.len())
            .field("pending_commands", &inner.commands.len())
            .finish()
    }
}

impl LogicShared {
    /// Creates an empty shared state.
    pub fn new() -> Self {
        Self::default()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, LogicInner> {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub(crate) fn staged(&self, module: &str) -> Self {
        let copy = Self::new();
        copy.replace_registrations(self);
        copy.lock().command_target = Some(self.clone());
        copy.begin_module_reload(module);
        copy
    }

    pub(crate) fn retiring() -> Self {
        let copy = Self::new();
        copy.lock().reserved_commands = MAX_PENDING_LOGIC_COMMANDS;
        copy
    }

    pub(crate) fn replace_registrations(&self, other: &Self) {
        let staged = other.lock();
        let mut active = self.lock();
        active.selectors.clone_from(&staged.selectors);
        active.selector_owners.clone_from(&staged.selector_owners);
        active.rules.clone_from(&staged.rules);
        active.rule_owners.clone_from(&staged.rule_owners);
        active.version = staged.version;
    }

    /// Publishes the snapshot of the last host logic phase.
    pub fn publish(&self, snapshot: LogicSnapshot) {
        let mut inner = self.lock();
        inner.snapshot = snapshot;
    }

    /// Updates the published snapshot in place (the host reuses the agent /
    /// section buffers instead of allocating a new snapshot every publish).
    pub fn publish_update(&self, update: impl FnOnce(&mut LogicSnapshot)) {
        let mut inner = self.lock();
        update(&mut inner.snapshot);
    }

    /// Clones the last published snapshot.
    pub fn snapshot(&self) -> LogicSnapshot {
        self.lock().snapshot.clone()
    }

    /// Queues a command for the host (returns `false` when the queue is full).
    pub fn push_command(&self, command: LogicCommand) -> bool {
        self.push_scoped(command, None)
    }

    fn push_scoped(&self, command: LogicCommand, owner: Option<i64>) -> bool {
        let mut inner = self.lock();
        if let Some(target) = &inner.command_target {
            let mut active = target.lock();
            if active.commands.len() + active.reserved_commands >= MAX_PENDING_LOGIC_COMMANDS {
                return false;
            }
            active.reserved_commands += 1;
        } else if inner.commands.len() + inner.reserved_commands >= MAX_PENDING_LOGIC_COMMANDS {
            return false;
        }
        inner.commands.push((command, owner));
        true
    }

    pub(crate) fn retire_entity(&self, id: u64) -> usize {
        let mut inner = self.lock();
        inner.snapshot.agents.retain(|a| u64::from(a.id) != id);
        let before = inner.commands.len();
        inner.commands.retain(|(command, _)| match command {
            LogicCommand::SetScheme { entity, .. }
            | LogicCommand::SwitchSection { entity, .. } => *entity != id,
        });
        before - inner.commands.len()
    }

    /// Takes every queued command since the last drain (FIFO order).
    pub fn take_commands(&self) -> Vec<LogicCommand> {
        let mut inner = self.lock();
        inner.commands.drain(..).map(|(command, _)| command).collect()
    }

    pub(crate) fn finish_commands(&self, staged: &Self, old: Option<i64>, commit: bool) {
        let mut pending = staged.lock();
        let mut active = self.lock();
        active.reserved_commands -= pending.commands.len();
        if commit {
            if old.is_some() {
                active.commands.retain(|(_, owner)| *owner != old);
            }
            active.commands.append(&mut pending.commands);
        }
    }

    /// Names of the registered Lua selectors (registration order).
    pub fn selectors(&self) -> Vec<String> {
        self.lock().selectors.clone()
    }

    /// Registered Lua switch rules (registration order).
    pub fn rules(&self) -> Vec<LogicRule> {
        self.lock().rules.clone()
    }

    /// Version counter of the selector/rule set: changes whenever a selector or
    /// rule is registered or dropped, so the host can re-sync only on change.
    pub fn version(&self) -> u64 {
        self.lock().version
    }

    /// Number of registered selectors.
    pub fn selector_count(&self) -> usize {
        self.lock().selectors.len()
    }

    /// Registers a host-owned (unowned) Lua selector name; see
    /// [`Self::register_selector_owned`].
    pub fn register_selector(&self, name: &str) -> bool {
        self.register_selector_owned(name, None)
    }

    /// Registers (or re-registers) a Lua selector name owned by `owner` (the
    /// module that registered it; `None` = host). Returns `false` when the
    /// name is empty or the registry is full. Re-registering an existing name
    /// keeps its first owner but bumps the version counter: the Lua prelude
    /// replaces `gwe.ai._selectors[name]` with the new predicate right after
    /// the call, and hosts key their cached selector results by the version
    /// (plan 54 SIM1). During a reload cycle
    /// ([`Self::begin_module_reload`]) it also marks the selector as kept by
    /// the new module version.
    pub fn register_selector_owned(&self, name: &str, owner: Option<&str>) -> bool {
        let name = name.trim();
        if name.is_empty() {
            return false;
        }
        let mut inner = self.lock();
        if let Some(index) = inner.selectors.iter().position(|s| s == name) {
            if owner.is_some() && inner.selector_owners[index].as_deref() != owner {
                return false;
            }
            if let Some(reload) = inner.reload.as_mut() {
                if owner == Some(reload.module.as_str())
                    && reload.old_selectors.iter().any(|s| s == name)
                    && !reload.kept_selectors.iter().any(|s| s == name)
                {
                    reload.kept_selectors.push(name.to_owned());
                }
            }
            // The predicate under this name may have been replaced: bump the
            // version so the host drops cached selector results.
            inner.version = inner.version.wrapping_add(1);
            return true;
        }
        if inner.selectors.len() >= MAX_LOGIC_SELECTORS {
            return false;
        }
        inner.selectors.push(name.to_owned());
        inner
            .selector_owners
            .push(owner.filter(|o| !o.is_empty()).map(str::to_owned));
        inner.version = inner.version.wrapping_add(1);
        true
    }

    /// Binds a host-owned (unowned) switch rule; see [`Self::bind_selector_owned`].
    pub fn bind_selector(&self, from_section: &str, selector: &str, to_section: &str) -> bool {
        self.bind_selector_owned(from_section, selector, to_section, None)
    }

    /// Binds the registered selector `selector` as a switch rule
    /// `from_section -> to_section`, owned by `owner`. Returns `false` on empty
    /// names, an unknown selector, a full rule table or names without a `@`
    /// section part. Re-binding an identical rule returns `true` (marking it as
    /// kept during a reload cycle).
    pub fn bind_selector_owned(
        &self,
        from_section: &str,
        selector: &str,
        to_section: &str,
        owner: Option<&str>,
    ) -> bool {
        let from_section = from_section.trim().to_ascii_lowercase();
        let selector = selector.trim();
        let to_section = to_section.trim().to_ascii_lowercase();
        if from_section.is_empty() || selector.is_empty() || to_section.is_empty() {
            return false;
        }
        if !from_section.contains('@') || !to_section.contains('@') {
            return false;
        }
        let mut inner = self.lock();
        if !inner.selectors.iter().any(|s| s == selector) {
            return false;
        }
        if inner.rules.len() >= MAX_LOGIC_RULES {
            return false;
        }
        if let Some(idx) = inner.rules.iter().position(|r| {
            r.from_section == from_section && r.selector == selector && r.to_section == to_section
        }) {
            if let Some(reload) = inner.reload.as_mut() {
                if owner == Some(reload.module.as_str())
                    && reload.old_rules.iter().any(|&i| i == idx)
                    && !reload.kept_rules.iter().any(|&i| i == idx)
                {
                    reload.kept_rules.push(idx);
                }
            }
            return true;
        }
        inner.rules.push(LogicRule {
            from_section,
            selector: selector.to_owned(),
            to_section,
        });
        inner
            .rule_owners
            .push(owner.filter(|o| !o.is_empty()).map(str::to_owned));
        inner.version = inner.version.wrapping_add(1);
        true
    }

    /// Drops every selector and switch rule registered by `module` (called on
    /// module unload so the module leaves no live hooks behind). Rules that
    /// reference a dropped selector are removed as well. Returns the dropped
    /// selector names in registration order; the version counter bumps once
    /// when anything was dropped.
    pub fn drop_module(&self, module: &str) -> Vec<String> {
        let mut inner = self.lock();
        let mut dropped: Vec<String> = Vec::new();
        let mut i = 0;
        while i < inner.selectors.len() {
            let owned = inner.selector_owners.get(i).and_then(|o| o.as_deref()) == Some(module);
            if owned {
                dropped.push(inner.selectors.remove(i));
                inner.selector_owners.remove(i);
            } else {
                i += 1;
            }
        }
        let mut j = 0;
        let mut dropped_rule = false;
        while j < inner.rules.len() {
            let owned = inner.rule_owners.get(j).and_then(|o| o.as_deref()) == Some(module);
            let selector_gone = dropped.iter().any(|name| *name == inner.rules[j].selector);
            if owned || selector_gone {
                inner.rules.remove(j);
                inner.rule_owners.remove(j);
                dropped_rule = true;
            } else {
                j += 1;
            }
        }
        if !dropped.is_empty() || dropped_rule {
            inner.version = inner.version.wrapping_add(1);
        }
        dropped
    }

    /// Starts a hot-reload cycle of `module`: records its current selectors and
    /// rules so [`Self::finish_module_reload`] can drop what the new version did
    /// not re-register (or roll back a failed attempt).
    pub fn begin_module_reload(&self, module: &str) {
        let mut inner = self.lock();
        let old_selectors: Vec<String> = inner
            .selectors
            .iter()
            .enumerate()
            .filter(|(i, _)| {
                inner.selector_owners.get(*i).and_then(|o| o.as_deref()) == Some(module)
            })
            .map(|(_, name)| name.clone())
            .collect();
        let old_rules: Vec<usize> = (0..inner.rules.len())
            .filter(|&i| inner.rule_owners.get(i).and_then(|o| o.as_deref()) == Some(module))
            .collect();
        inner.reload = Some(ReloadState {
            module: module.to_owned(),
            old_selectors,
            old_rules,
            kept_selectors: Vec::new(),
            kept_rules: Vec::new(),
        });
    }

    /// Finishes the reload cycle started by [`Self::begin_module_reload`].
    ///
    /// * `commit = true` (reload succeeded): drops the module's pre-reload
    ///   selectors/rules that the new version did not re-register and returns
    ///   the dropped selector names (for clearing the Lua-side table);
    /// * `commit = false` (reload failed and was rolled back): drops what the
    ///   failed attempt registered for the module and keeps the pre-reload
    ///   registry; returns the names dropped from the failed attempt.
    pub fn finish_module_reload(&self, module: &str, commit: bool) -> Vec<String> {
        let mut inner = self.lock();
        let Some(reload) = inner.reload.take() else {
            return Vec::new();
        };
        if reload.module != module {
            inner.reload = Some(reload);
            return Vec::new();
        }
        let mut dropped: Vec<String> = Vec::new();
        let mut changed = false;
        if commit {
            dropped = reload
                .old_selectors
                .iter()
                .filter(|name| !reload.kept_selectors.iter().any(|k| &k == name))
                .cloned()
                .collect();
            let mut i = 0;
            while i < inner.selectors.len() {
                if dropped.iter().any(|n| n == &inner.selectors[i]) {
                    inner.selectors.remove(i);
                    inner.selector_owners.remove(i);
                    changed = true;
                } else {
                    i += 1;
                }
            }
            // Old rules the new version did not re-bind (highest index first so
            // the recorded pre-reload indices stay valid while removing).
            let mut old_rules = reload.old_rules.clone();
            old_rules.sort_unstable();
            old_rules.dedup();
            for idx in old_rules.into_iter().rev() {
                if idx >= inner.rules.len() {
                    continue;
                }
                let kept = reload.kept_rules.iter().any(|&k| k == idx);
                let selector_gone = dropped
                    .iter()
                    .any(|name| *name == inner.rules[idx].selector);
                if !kept || selector_gone {
                    inner.rules.remove(idx);
                    inner.rule_owners.remove(idx);
                    changed = true;
                }
            }
            let mut j = 0;
            while j < inner.rules.len() {
                if dropped.iter().any(|name| *name == inner.rules[j].selector) {
                    inner.rules.remove(j);
                    inner.rule_owners.remove(j);
                    changed = true;
                } else {
                    j += 1;
                }
            }
        } else {
            // Rollback: keep the pre-reload entries, drop what the failed
            // attempt added.
            let mut i = 0;
            while i < inner.selectors.len() {
                let owned =
                    inner.selector_owners.get(i).and_then(|o| o.as_deref()) == Some(module);
                let was_old = reload.old_selectors.iter().any(|n| n == &inner.selectors[i]);
                if owned && !was_old {
                    dropped.push(inner.selectors.remove(i));
                    inner.selector_owners.remove(i);
                    changed = true;
                } else {
                    i += 1;
                }
            }
            let mut j = inner.rules.len();
            while j > 0 {
                j -= 1;
                let owned = inner.rule_owners.get(j).and_then(|o| o.as_deref()) == Some(module);
                let was_old = reload.old_rules.iter().any(|&k| k == j);
                let selector_gone = dropped.iter().any(|name| *name == inner.rules[j].selector);
                if (owned && !was_old) || selector_gone {
                    inner.rules.remove(j);
                    inner.rule_owners.remove(j);
                    changed = true;
                }
            }
        }
        if changed {
            inner.version = inner.version.wrapping_add(1);
        }
        dropped
    }
}

/// Lua prelude of `gwe.logic.*` and `gwe.ai.*` (evaluated once when the VM opens).
pub(crate) const LOGIC_PRELUDE: &str = r#"
gwe = gwe or {}
gwe.logic = gwe.logic or {}
gwe.ai = gwe.ai or {}
gwe.ai._selectors = gwe.ai._selectors or {}
local owner, bind = __gwe_owner, gwe._bind

local function logic_id_arg(id, fname)
    if type(id) == "number" and id == math.floor(id) and id >= 0 then
        return id
    end
    local et = type(id)
    if et == "userdata" then
        local ok, raw = pcall(function() return id.id end)
        if ok and type(raw) == "number" and raw == math.floor(raw) and raw >= 0 then
            return raw
        end
    end
    error(fname .. ": expected a non-negative integer entity id", 3)
end

function gwe.logic.get_logic(id)
    if type(id) ~= "number" or id ~= math.floor(id) or id < 0 then return nil end
    return gwe.logic._get_logic(id)
end

function gwe.logic.list()
    return gwe.logic._list()
end

function gwe.logic.stats()
    return gwe.logic._stats()
end

function gwe.logic.set_scheme(id, scheme, section)
    local entity = logic_id_arg(id, "gwe.logic.set_scheme")
    if type(scheme) ~= "string" or scheme == "" then
        error("gwe.logic.set_scheme: scheme must be a non-empty string", 2)
    end
    if section ~= nil and type(section) ~= "string" then
        error("gwe.logic.set_scheme: section must be a string or nil", 2)
    end
    return gwe.logic._push("set_scheme", entity, scheme, section or "", select(2, owner()))
end

function gwe.logic.switch_section(id, section)
    local entity = logic_id_arg(id, "gwe.logic.switch_section")
    if type(section) ~= "string" or section == "" then
        error("gwe.logic.switch_section: section must be a non-empty string", 2)
    end
    return gwe.logic._push("switch_section", entity, section, "", select(2, owner()))
end

function gwe.ai.register_selector(name, fn)
    if type(name) ~= "string" or name == "" then
        error("gwe.ai.register_selector: name must be a non-empty string", 2)
    end
    if type(fn) ~= "function" then
        error("gwe.ai.register_selector: selector must be a function", 2)
    end
    local ok = gwe.ai._register_selector(name, (owner()))
    if ok then
        gwe.ai._selectors[name] = bind(fn, gwe.ai._selectors[name])
    end
    return ok
end

function gwe.ai.bind_selector(from_section, selector, to_section)
    if type(from_section) ~= "string" or from_section == "" then
        error("gwe.ai.bind_selector: from_section must be a non-empty string", 2)
    end
    if type(selector) ~= "string" or selector == "" then
        error("gwe.ai.bind_selector: selector must be a non-empty string", 2)
    end
    if type(to_section) ~= "string" or to_section == "" then
        error("gwe.ai.bind_selector: to_section must be a non-empty string", 2)
    end
    return gwe.ai._bind_selector(from_section, selector, to_section, (owner()))
end

-- Host hook (called by `gwe.events._drop_module` on module unload /
-- hot-reload): drops the selectors and switch rules owned by `module`.
function gwe.ai._drop_module(module)
    if type(module) ~= "string" or module == "" then
        return 0
    end
    local dropped = gwe.ai._release_module(module)
    if type(dropped) ~= "table" then
        return 0
    end
    for _, name in ipairs(dropped) do
        gwe.ai._selectors[name] = nil
    end
    return #dropped
end

-- Host hook: evaluates a registered Lua selector on an input table.
function gwe.ai._invoke_selector(name, input)
    local fn = gwe.ai._selectors[name]
    if type(fn) ~= "function" then
        return false
    end
    local ok, result = pcall(fn, input or {})
    if not ok then
        return false
    end
    return result == true or (result ~= nil and result ~= false)
end
"#;

fn native<F>(function: F) -> NativeFn
where
    F: Fn(&[ScriptValue]) -> ScriptResult<ScriptValue> + Send + Sync + 'static,
{
    Arc::new(function)
}

fn table(entries: Vec<(&str, ScriptValue)>) -> ScriptValue {
    ScriptValue::Table(
        entries
            .into_iter()
            .map(|(key, value)| (ScriptValue::Str(key.to_owned()), value))
            .collect(),
    )
}

fn str_arg<'a>(args: &'a [ScriptValue], index: usize, what: &str) -> ScriptResult<&'a str> {
    args.get(index)
        .and_then(ScriptValue::as_str)
        .ok_or_else(|| ScriptError::native(format!("gwe.logic: expected a string for `{what}`")))
}

fn u64_arg(args: &[ScriptValue], index: usize, what: &str) -> ScriptResult<u64> {
    match args.get(index) {
        Some(ScriptValue::Int(v)) if *v >= 0 => Ok(*v as u64),
        Some(ScriptValue::Number(n))
            if n.is_finite() && *n >= 0.0 && n.fract() == 0.0 && *n <= u64::MAX as f64 =>
        {
            Ok(*n as u64)
        }
        _ => Err(ScriptError::native(format!(
            "gwe.logic: expected a non-negative integer for `{what}`"
        ))),
    }
}

fn agent_table(view: &AgentLogicView) -> ScriptValue {
    table(vec![
        ("id", ScriptValue::Int(i64::from(view.id))),
        ("scheme", ScriptValue::Str(view.scheme.to_owned())),
        ("section", ScriptValue::Int(i64::from(view.section))),
        ("switches", ScriptValue::Int(i64::from(view.switches))),
    ])
}

fn get_logic(shared: &LogicShared, args: &[ScriptValue]) -> ScriptResult<ScriptValue> {
    let id = u64_arg(args, 0, "id")?;
    let inner = shared.lock();
    match inner
        .snapshot
        .agents
        .iter()
        .find(|view| u64::from(view.id) == id)
    {
        Some(view) => Ok(agent_table(view)),
        None => Ok(ScriptValue::Nil),
    }
}

fn list(shared: &LogicShared, _args: &[ScriptValue]) -> ScriptResult<ScriptValue> {
    let inner = shared.lock();
    Ok(ScriptValue::Table(
        inner
            .snapshot
            .agents
            .iter()
            .enumerate()
            .map(|(index, view)| {
                (
                    ScriptValue::Int(index as i64 + 1),
                    agent_table(view),
                )
            })
            .collect(),
    ))
}

fn stats(shared: &LogicShared, _args: &[ScriptValue]) -> ScriptResult<ScriptValue> {
    let inner = shared.lock();
    let snapshot = &inner.snapshot;
    let sections = ScriptValue::Table(
        snapshot
            .sections
            .iter()
            .enumerate()
            .map(|(index, name)| {
                (
                    ScriptValue::Int(index as i64 + 1),
                    ScriptValue::Str(name.clone()),
                )
            })
            .collect(),
    );
    Ok(table(vec![
        ("tick", ScriptValue::Int(snapshot.tick as i64)),
        ("switches", ScriptValue::Int(snapshot.switches as i64)),
        ("arrivals", ScriptValue::Int(snapshot.arrivals as i64)),
        ("evaluated", ScriptValue::Int(snapshot.evaluated as i64)),
        ("agents", ScriptValue::Int(snapshot.agents.len() as i64)),
        ("sections", sections),
        ("selectors", ScriptValue::Int(inner.selectors.len() as i64)),
        ("rules", ScriptValue::Int(inner.rules.len() as i64)),
    ]))
}

fn push(shared: &LogicShared, args: &[ScriptValue]) -> ScriptResult<ScriptValue> {
    let kind = str_arg(args, 0, "kind")?;
    let entity = u64_arg(args, 1, "entity")?;
    let first = str_arg(args, 2, "scheme/section")?;
    let second = match args.get(3) {
        None | Some(ScriptValue::Nil) => "",
        Some(ScriptValue::Str(text)) => text.as_str(),
        Some(other) => {
            return Err(ScriptError::native(format!(
                "gwe.logic: expected a string for `section`, got {}",
                other.type_name()
            )))
        }
    };
    let command = match kind {
        "set_scheme" => LogicCommand::SetScheme {
            entity,
            scheme: first.to_owned(),
            section: second.to_owned(),
        },
        "switch_section" => LogicCommand::SwitchSection {
            entity,
            section: first.to_owned(),
        },
        other => {
            return Err(ScriptError::native(format!(
                "gwe.logic: unknown command `{other}`"
            )))
        }
    };
    Ok(ScriptValue::Bool(shared.push_scoped(command, args.get(4).and_then(ScriptValue::as_i64))))
}

fn register_selector(shared: &LogicShared, args: &[ScriptValue]) -> ScriptResult<ScriptValue> {
    let name = str_arg(args, 0, "selector name")?;
    let owner = args.get(1).and_then(ScriptValue::as_str);
    Ok(ScriptValue::Bool(shared.register_selector_owned(name, owner)))
}

fn bind_selector(shared: &LogicShared, args: &[ScriptValue]) -> ScriptResult<ScriptValue> {
    let from = str_arg(args, 0, "from_section")?;
    let selector = str_arg(args, 1, "selector")?;
    let to = str_arg(args, 2, "to_section")?;
    let owner = args.get(3).and_then(ScriptValue::as_str);
    Ok(ScriptValue::Bool(shared.bind_selector_owned(from, selector, to, owner)))
}

/// Host hook `gwe.ai._release_module(module)`: drops the selectors/rules owned
/// by `module` and returns the dropped selector names (1-based Lua array).
fn release_module(shared: &LogicShared, args: &[ScriptValue]) -> ScriptResult<ScriptValue> {
    let module = str_arg(args, 0, "module")?;
    let dropped = shared.drop_module(module);
    Ok(ScriptValue::Table(
        dropped
            .into_iter()
            .enumerate()
            .map(|(index, name)| (ScriptValue::Int(index as i64 + 1), ScriptValue::Str(name)))
            .collect(),
    ))
}

/// Registers every `gwe.logic.*` / `gwe.ai.*` native function on the VM.
pub(crate) fn register_natives(
    host: &Arc<dyn ScriptHost>,
    shared: &LogicShared,
    registrations: &crate::lifecycle::Registrations,
) -> Result<(), LuaApiError> {
    macro_rules! staged {
        ($name:literal, $func:ident) => {{
            let shared = shared.clone();
            let registrations = registrations.clone();
            host.register_fn($name, native(move |args| {
                $func(&registrations.logic(&shared), args)
            }))?;
        }};
    }
    macro_rules! reg {
        ($name:literal, $func:ident) => {{
            let shared = shared.clone();
            host.register_fn($name, native(move |args| $func(&shared, args)))?;
        }};
    }
    reg!("gwe.logic._get_logic", get_logic);
    reg!("gwe.logic._list", list);
    reg!("gwe.logic._stats", stats);
    staged!("gwe.logic._push", push);
    staged!("gwe.ai._register_selector", register_selector);
    staged!("gwe.ai._bind_selector", bind_selector);
    staged!("gwe.ai._release_module", release_module);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shared_snapshot_command_queue_and_registries() {
        let shared = LogicShared::new();
        assert_eq!(shared.version(), 0);
        assert_eq!(shared.selector_count(), 0);

        shared.publish(LogicSnapshot {
            tick: 7,
            switches: 3,
            arrivals: 2,
            evaluated: 9,
            agents: vec![AgentLogicView {
                id: 0,
                scheme: "walker",
                section: 0,
                switches: 3,
            }],
            sections: vec!["walker@default".to_owned()],
        });
        let snapshot = shared.snapshot();
        assert_eq!(snapshot.tick, 7);
        assert_eq!(snapshot.agents.len(), 1);

        // Command queue: FIFO, drain once, bounded.
        assert!(shared.push_command(LogicCommand::SwitchSection {
            entity: 1,
            section: "camper@guard".to_owned(),
        }));
        assert!(shared.push_command(LogicCommand::SetScheme {
            entity: 2,
            scheme: "sleeper".to_owned(),
            section: String::new(),
        }));
        let drained = shared.take_commands();
        assert_eq!(drained.len(), 2);
        assert!(shared.take_commands().is_empty());
        for _ in 0..MAX_PENDING_LOGIC_COMMANDS {
            assert!(shared.push_command(LogicCommand::SwitchSection {
                entity: 0,
                section: "walker@default".to_owned(),
            }));
        }
        assert!(!shared.push_command(LogicCommand::SwitchSection {
            entity: 0,
            section: "walker@default".to_owned(),
        }));
        let _ = shared.take_commands();

        // Selector registry: re-registration bumps the version (the predicate
        // under the name may have been replaced), capacity is capped.
        assert!(shared.register_selector("low_health"));
        let v = shared.version();
        assert!(shared.register_selector("low_health"));
        assert!(
            shared.version() > v,
            "re-registration bumps the version (plan 54 SIM1)"
        );
        assert_eq!(shared.selectors(), vec!["low_health".to_owned()]);
        assert!(!shared.register_selector("  "));
        for i in 0..(MAX_LOGIC_SELECTORS - 1) {
            assert!(shared.register_selector(&format!("sel_{i}")));
        }
        assert!(!shared.register_selector("too_many"));
        assert_eq!(shared.selector_count(), MAX_LOGIC_SELECTORS);

        // Rules: require a registered selector and `@` section names.
        assert!(shared.bind_selector("walker@default", "low_health", "sleeper@wounded"));
        assert!(!shared.bind_selector("walker@default", "unknown", "sleeper@wounded"));
        assert!(!shared.bind_selector("walker@default", "low_health", "sleep"));
        assert!(!shared.bind_selector("walk", "low_health", "sleep"));
        // Duplicate rules are deduplicated.
        assert!(shared.bind_selector("walker@default", "low_health", "sleeper@wounded"));
        assert_eq!(shared.rules().len(), 1);
        // Module-owned registrations are dropped on unload / hot-reload (the
        // shared table above is full, so use a fresh registry).
        let owned = LogicShared::new();
        assert!(owned.register_selector("low_health"));
        assert!(owned.register_selector_owned("mod_sel", Some("mod_a")));
        assert!(owned.bind_selector("walker@default", "low_health", "sleeper@wounded"));
        assert!(owned.bind_selector_owned(
            "walker@default",
            "mod_sel",
            "sleeper@wounded",
            Some("mod_a")
        ));
        let v = owned.version();
        assert_eq!(owned.drop_module("mod_b"), Vec::<String>::new());
        assert_eq!(owned.version(), v, "dropping nothing keeps the version");
        assert_eq!(owned.drop_module("mod_a"), vec!["mod_sel".to_owned()]);
        assert!(owned.version() > v);
        assert!(!owned.selectors().iter().any(|s| s == "mod_sel"));
        assert!(!owned.rules().iter().any(|r| r.selector == "mod_sel"));
        // A selector registered without an owner survives every module drop.
        assert!(owned.selectors().iter().any(|s| s == "low_health"));
        assert!(owned.rules().iter().any(|r| r.selector == "low_health"));
    }
}
