//! Named gameplay events (`gwe.events.*`).
//!
//! Lua surface (prelude [`EVENTS_PRELUDE`]):
//!
//! | Lua | Meaning |
//! |---|---|
//! | `gwe.events.on(name, fn)` | subscribe; `fn(payload_table)` runs for every dispatch; returns subscription index (`1..`) |
//! | `gwe.events.off(name[, fn])` | drop one handler (`fn`) or all handlers of `name`; returns `bool` |
//! | `gwe.events.emit(name, payload)` | dispatch from Lua (`gwe.events._dispatch`); returns handler count |
//! | `gwe.events.handlers(name)` | number of handlers subscribed to `name` |
//!
//! Rust → Lua: [`crate::LuaApi::emit_named`] calls the prelude helper
//! `gwe.events._dispatch(name, table)` with fields built from
//! [`EventValue`]s. Handler failures are isolated with `pcall` and logged
//! through `gwe.log` — they never abort the dispatch.

use gwe_script::ScriptValue;

/// Value of one named-event payload field.
#[derive(Clone, Debug, PartialEq)]
pub enum EventValue {
    /// Floating-point / integer number (`number` in Lua; whole values arrive
    /// as integers through the adapter).
    Num(f64),
    /// String.
    Str(String),
    /// Boolean.
    Bool(bool),
}

impl EventValue {
    /// Converts the value into a contract [`ScriptValue`].
    pub fn to_script(&self) -> ScriptValue {
        match self {
            Self::Num(n) => ScriptValue::Number(*n),
            Self::Str(s) => ScriptValue::Str(s.clone()),
            Self::Bool(b) => ScriptValue::Bool(*b),
        }
    }
}

/// Builds the Lua payload table of a named event (`fields` in order).
pub(crate) fn payload_table(fields: &[(&str, EventValue)]) -> ScriptValue {
    ScriptValue::Table(
        fields
            .iter()
            .map(|(key, value)| (ScriptValue::Str((*key).to_owned()), value.to_script()))
            .collect(),
    )
}

/// Lua prelude of `gwe.events.*` (evaluated once when the VM opens).
pub(crate) const EVENTS_PRELUDE: &str = r#"
gwe = gwe or {}
gwe.events = gwe.events or {}
gwe.events._subs = gwe.events._subs or {}

-- Subscriptions are attributed to the module that registers them: the host
-- (`gwe-script-lua`) points `__gwe_module` at the active module while its
-- chunk / `on_load` / `on_unload` hooks run. `gwe.events.off(name)` and the
-- host hook `gwe.events._drop_module(name)` only drop that module's handlers,
-- so unloading or reloading one mod never removes another mod's subscriptions.
local function owner_module()
    local owner = rawget(_G, "__gwe_module")
    if type(owner) == "string" then
        return owner
    end
    return nil
end

function gwe.events.on(name, fn)
    if type(name) ~= "string" or name == "" then
        error("gwe.events.on: name must be a non-empty string", 2)
    end
    if type(fn) ~= "function" then
        error("gwe.events.on: handler must be a function", 2)
    end
    local list = gwe.events._subs[name]
    if not list then
        list = {}
        gwe.events._subs[name] = list
    end
    list[#list + 1] = { fn = fn, module = owner_module() }
    return #list
end

function gwe.events.off(name, fn)
    local list = gwe.events._subs[name]
    if not list then
        return false
    end
    if fn == nil then
        -- Drop only the calling module's handlers (all unowned ones when
        -- called from a chunk outside any module).
        local owner = owner_module()
        local kept = {}
        local removed = false
        for _, entry in ipairs(list) do
            if entry.module == owner then
                removed = true
            else
                kept[#kept + 1] = entry
            end
        end
        if #kept == 0 then
            gwe.events._subs[name] = nil
        elseif removed then
            gwe.events._subs[name] = kept
        end
        return removed
    end
    for i = #list, 1, -1 do
        if list[i].fn == fn then
            table.remove(list, i)
            if #list == 0 then
                gwe.events._subs[name] = nil
            end
            return true
        end
    end
    return false
end

function gwe.events.handlers(name)
    local list = gwe.events._subs[name]
    if not list then
        return 0
    end
    return #list
end

-- Host hook: drops every handler registered by `module` (called when the
-- module is unloaded or hot-reloaded).
function gwe.events._drop_module(module)
    if type(module) ~= "string" or module == "" then
        return 0
    end
    local dropped = 0
    for name, list in pairs(gwe.events._subs) do
        local kept = {}
        for _, entry in ipairs(list) do
            if entry.module == module then
                dropped = dropped + 1
            else
                kept[#kept + 1] = entry
            end
        end
        if #kept == 0 then
            gwe.events._subs[name] = nil
        else
            gwe.events._subs[name] = kept
        end
    end
    -- Wave 22C: RPC handlers registered through `gwe.net.on_rpc` follow the same
    -- module ownership; forward the unload / hot-reload cleanup to `gwe.net`.
    if gwe.net and gwe.net._drop_module then
        gwe.net._drop_module(module)
    end
    return dropped
end

function gwe.events._dispatch(name, payload)
    local list = gwe.events._subs[name]
    if not list then
        return 0
    end
    -- Iterate over a snapshot: handlers may subscribe/unsubscribe.
    local snapshot = {}
    for i = 1, #list do
        snapshot[i] = list[i].fn
    end
    local called = 0
    local payload = payload or {}
    for _, fn in ipairs(snapshot) do
        local ok, err = pcall(fn, payload)
        if not ok and gwe.log then
            gwe.log("gwe.events: handler for '" .. tostring(name) .. "' failed: " .. tostring(err))
        end
        called = called + 1
    end
    return called
end

function gwe.events.emit(name, payload)
    if type(name) ~= "string" or name == "" then
        error("gwe.events.emit: name must be a non-empty string", 2)
    end
    if payload ~= nil and type(payload) ~= "table" then
        error("gwe.events.emit: payload must be a table or nil", 2)
    end
    return gwe.events._dispatch(name, payload or {})
end
"#;

/// Checks that a payload table is a table (used by tests/prelude helpers).
#[allow(dead_code)]
pub(crate) fn is_table(value: &ScriptValue) -> bool {
    matches!(value, ScriptValue::Table(_))
}
