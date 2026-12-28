//! Lua prelude of the `gwe.input.*` binding layer (evaluated once when the VM
//! opens, after the native `gwe.input._*` functions are registered).
//!
//! Public API (`prelude` wraps the natives into the documented shapes):
//!
//! * `gwe.input.actions()` → `{ { name, context, ui }, ... }`
//! * `gwe.input.bindings(action[, context])` → `{ "KeyW", "ArrowUp", ... }`
//! * `gwe.input.entries([context])` → `{ { action, slot, priority, binding, context }, ... }`
//! * `gwe.input.rebind(action, slot, binding[, context])` → `true, { conflicts = {...} }`
//!   or `nil, err` (invalid binding / save failure; the live layout is kept)
//! * `gwe.input.unbind(action, slot[, context])`, `gwe.input.unbind_all(action[, context])`,
//!   `gwe.input.reset([context])` → `true` or `nil, err`
//! * `gwe.input.conflicts(binding[, context])` → `{ "interact", ... }`
//! * `gwe.input.save()` → `bool`
//! * `gwe.input.context()` → `"gameplay"` | `"menu"`
//! * `gwe.input.capture_key(callback)` / `cancel_capture()` / `is_capturing()` —
//!   the next non-repeat key / mouse press is swallowed by the app and
//!   delivered as `callback(binding_name)` (`"KeyJ"`, `"Mouse0"`, ...);
//!   `gwe.input._deliver(binding)` is called by the Rust host.

pub(crate) const INPUT_PRELUDE: &str = r#"
gwe = gwe or {}
gwe.input = gwe.input or {}

local input = gwe.input
input._capture_cb = nil

function input.actions()
    return input._actions()
end

function input.bindings(action, context)
    return input._bindings(action, context)
end

function input.entries(context)
    return input._entries(context)
end

function input.conflicts(binding, context)
    return input._conflicts(binding, context)
end

function input.rebind(action, slot, binding, context)
    local res = input._rebind(action, slot, binding, context)
    if type(res) ~= "table" then
        return nil, "gwe.input.rebind: unexpected native response"
    end
    if res.ok then
        return true, { conflicts = res.conflicts or {} }
    end
    return nil, res.err or "gwe.input.rebind failed"
end

function input.unbind(action, slot, context)
    local res = input._unbind(action, slot, context)
    if type(res) == "table" and res.ok then
        return true
    end
    return nil, (type(res) == "table" and res.err) or "gwe.input.unbind failed"
end

function input.unbind_all(action, context)
    local res = input._unbind_all(action, context)
    if type(res) == "table" and res.ok then
        return true
    end
    return nil, (type(res) == "table" and res.err) or "gwe.input.unbind_all failed"
end

function input.reset(context)
    local res = input._reset(context)
    if type(res) == "table" and res.ok then
        return true
    end
    return nil, (type(res) == "table" and res.err) or "gwe.input.reset failed"
end

function input.save()
    return input._save() and true or false
end

function input.context()
    return input._context()
end

function input.capture_key(callback)
    if callback ~= nil and type(callback) ~= "function" then
        error("gwe.input.capture_key: callback must be a function or nil", 2)
    end
    input._capture_cb = gwe._bind(callback)
    return input._start_capture()
end

function input.cancel_capture()
    input._capture_cb = nil
    return input._cancel_capture()
end

function input.is_capturing()
    return input._is_capturing()
end

function input._deliver(binding)
    local callback = input._capture_cb
    input._capture_cb = nil
    if callback then
        callback(binding)
    end
    return true
end
"#;
