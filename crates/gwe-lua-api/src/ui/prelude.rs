//! Lua prelude of the `gwe.ui.*` binding layer (evaluated once when the VM
//! opens, after the native properties are registered).
//!
//! Responsibilities:
//! * declarative builders (`v:view/text/image/button/spacer/scroll/
//!   virtual_list/slider/checkbox/tabs/modal/tooltip/edit_box/combo_box/
//!   progress_bar`), which strip Lua
//!   function props into `gwe.ui._callbacks[screen][node]` and forward the
//!   remaining data table to the native `gwe.ui._node_add`;
//! * screen build transactions (`gwe.ui.screen`, `screen:build`,
//!   `screen:view`) with abort on error and commit on success;
//! * callback storage/dispatch (`gwe.ui._dispatch`), rollback on failed hot
//!   reloads (`gwe.ui._rollback_callbacks`), `gwe.ui.on` manual registration;
//! * screen handle runtime helpers (`screen:set_text`, `screen:get_text`, ...);
//! * themes (`gwe.ui.theme(tokens)`, `gwe.ui.theme(name, tokens)`,
//!   `gwe.ui.set_theme(name_or_tokens)`);
//! * source evaluation helper for hot reload (`gwe.ui._run_source`).
//!
//! Primary callback syntax is declarative props:
//!
//! ```lua
//! v:button("Start", { id = "start_button", on_click = function(screen, id) ... end })
//! v:slider({ id = "vol", min = 0, max = 100, value = 50,
//!            on_change = function(screen, id, value) ... end })
//! ```
//!
//! Callback signatures: `on_click(screen, id)`, `on_change(screen, id, value)`,
//! `on_checked(screen, id, checked)` (falls back to `on_change`),
//! `on_tab(screen, id, index)`, `on_select(screen, id, row)`,
//! `on_dismiss(screen, id)`, `on_submit(screen, id, text)`,
//! `on_cancel(screen, id)`, `on_open(screen, id, open)`.

pub(crate) const UI_PRELUDE: &str = r#"
gwe = gwe or {}
gwe.ui = gwe.ui or {}

local ui = gwe.ui
local bind = gwe._bind
ui._callbacks = ui._callbacks or {}
ui._callbacks_old = ui._callbacks_old or {}
ui._themes = ui._themes or {}

local CALLBACK_PROPS = {
    on_click = true,
    on_change = true,
    on_checked = true,
    on_tab = true,
    on_select = true,
    on_dismiss = true,
    on_submit = true,
    on_cancel = true,
    on_open = true,
}

-- ---- builders ---------------------------------------------------------------

local Builder = {}
Builder.__index = Builder
ui._Builder = Builder

local function make_builder(parent, cbs)
    return setmetatable({ _parent = parent, _cbs = cbs }, Builder)
end

local function split_props(self, props)
    if props == nil then
        return {}
    end
    if type(props) ~= "table" then
        error("gwe.ui: props must be a table, got " .. type(props), 3)
    end
    local name = props.name
    if name == nil then
        name = props.id
    end
    local native = {}
    for key, value in pairs(props) do
        if type(value) == "function" then
            if not CALLBACK_PROPS[key] then
                error("gwe.ui: unknown callback prop `" .. tostring(key) .. "`", 3)
            end
            if type(name) ~= "string" or name == "" then
                error("gwe.ui: callback `" .. key .. "` requires a node `id` or `name`", 3)
            end
            local entry = self._cbs[name]
            if not entry then
                entry = {}
                self._cbs[name] = entry
            end
            entry[key] = bind(value)
        else
            native[key] = value
        end
    end
    return native
end

local function add_node(self, kind, props)
    local native = split_props(self, props)
    return ui._node_add(self._parent, kind, native)
end

local function labeled_props(a, b, key)
    if type(a) == "string" then
        local props = {}
        if type(b) == "table" then
            for k, v in pairs(b) do
                props[k] = v
            end
        end
        props[key] = a
        return props
    end
    return a
end

function Builder:view(a, b)
    local props, fn = a, b
    if type(a) == "function" then
        props, fn = nil, a
    end
    local node = add_node(self, "view", props)
    if fn then
        fn(make_builder(node, self._cbs))
    end
    return node
end

function Builder:text(a, b)
    return add_node(self, "text", labeled_props(a, b, "text"))
end

function Builder:button(a, b)
    return add_node(self, "button", labeled_props(a, b, "text"))
end

function Builder:image(a, b)
    return add_node(self, "image", labeled_props(a, b, "texture"))
end

function Builder:spacer(props)
    return add_node(self, "spacer", props)
end

function Builder:scroll(a, b)
    local props, fn = a, b
    if type(a) == "function" then
        props, fn = nil, a
    end
    local node = add_node(self, "scroll", props)
    if fn then
        fn(make_builder(node, self._cbs))
    end
    return node
end

function Builder:modal(a, b)
    local props, fn = a, b
    if type(a) == "function" then
        props, fn = nil, a
    end
    local node = add_node(self, "modal", props)
    if fn then
        fn(make_builder(node, self._cbs))
    end
    return node
end

function Builder:virtual_list(props)
    return add_node(self, "virtual_list", props)
end

function Builder:slider(props)
    return add_node(self, "slider", props)
end

function Builder:checkbox(props)
    return add_node(self, "checkbox", props)
end

function Builder:tabs(props)
    return add_node(self, "tabs", props)
end

function Builder:tooltip(props)
    return add_node(self, "tooltip", props)
end

function Builder:edit_box(a, b)
    return add_node(self, "edit_box", labeled_props(a, b, "text"))
end

function Builder:combo_box(props)
    return add_node(self, "combo_box", props)
end

function Builder:progress_bar(props)
    return add_node(self, "progress_bar", props)
end

-- ---- screen handles / build transactions ------------------------------------

local Screen = {}
Screen.__index = Screen
ui._Screen = Screen

local function make_handle(name)
    return setmetatable({ name = name }, Screen)
end

local function start_build(name)
    ui._screen_begin(name)
    local cbs = {}
    ui._callbacks[name] = cbs
    return cbs
end

local function abort_build(name, old_cb)
    ui._screen_abort()
    ui._callbacks[name] = old_cb
end

local function commit_build(name, old_cb)
    local error_text = ui._screen_commit(name)
    if error_text ~= "" then
        ui._callbacks[name] = old_cb
        error("gwe.ui.screen: " .. tostring(error_text), 0)
    end
    ui._callbacks_old[name] = old_cb
end

function Screen:_run(fn)
    local name = self.name
    local old_cb = ui._callbacks[name]
    local cbs = start_build(name)
    local root = make_builder(0, cbs)
    local ok, err = pcall(fn, root)
    if not ok then
        abort_build(name, old_cb)
        error(err, 0)
    end
    commit_build(name, old_cb)
    return self
end

function Screen:build(fn)
    if type(fn) ~= "function" then
        error("gwe.ui: screen:build expects a function", 2)
    end
    return self:_run(fn)
end

function Screen:view(a, b)
    local props, fn = a, b
    if type(a) == "function" then
        props, fn = nil, a
    end
    return self:_run(function(v)
        v:view(props, fn)
    end)
end

function ui.screen(name, arg)
    if type(name) ~= "string" or name == "" then
        error("gwe.ui.screen: name must be a non-empty string", 2)
    end
    local handle = make_handle(name)
    if type(arg) == "function" then
        handle:build(arg)
    elseif type(arg) == "table" then
        handle.layer = arg.layer
    elseif arg ~= nil then
        error("gwe.ui.screen: expected a build function or options table", 2)
    end
    return handle
end

-- Manual callback registration: gwe.ui.on(screen, node_id, "click", fn).
function ui.on(screen, id, kind, fn)
    if type(screen) ~= "string" or type(id) ~= "string" or type(kind) ~= "string" or type(fn) ~= "function" then
        error("gwe.ui.on: expected (screen, node_id, kind, fn)", 2)
    end
    local key = kind
    if string.sub(key, 1, 3) ~= "on_" then
        key = "on_" .. key
    end
    if not CALLBACK_PROPS[key] then
        error("gwe.ui.on: unknown callback kind `" .. tostring(kind) .. "`", 2)
    end
    local scr = ui._callbacks[screen]
    if not scr then
        scr = {}
        ui._callbacks[screen] = scr
    end
    local entry = scr[id]
    if not entry then
        entry = {}
        scr[id] = entry
    end
    entry[key] = bind(fn)
    return true
end

function Screen:on(kind, id, fn)
    return ui.on(self.name, id, kind, fn)
end

for _, kind in ipairs({ "click", "change", "checked", "tab", "select", "dismiss", "submit", "cancel", "open" }) do
    Screen["on_" .. kind] = function(self, id, fn)
        return ui.on(self.name, id, kind, fn)
    end
end

function ui._dispatch(screen, name, key, value)
    local scr = ui._callbacks[screen]
    if not scr then
        return false
    end
    local entry = scr[name]
    if not entry then
        return false
    end
    local fn = entry[key]
    if not fn and key == "on_checked" then
        fn = entry.on_change
    end
    if not fn then
        return false
    end
    fn(screen, name, value)
    return true
end

function ui._rollback_callbacks(name)
    ui._callbacks[name] = ui._callbacks_old[name]
    ui._callbacks_old[name] = nil
end

function ui._forget_callbacks(name)
    ui._callbacks[name] = nil
    ui._callbacks_old[name] = nil
end

function ui.unload(name)
    if type(name) ~= "string" then
        error("gwe.ui.unload: name must be a string", 2)
    end
    local removed = ui._remove_screen(name)
    ui._callbacks[name] = nil
    ui._callbacks_old[name] = nil
    return removed
end

-- Themes: gwe.ui.theme(tokens), gwe.ui.theme(name, tokens),
-- gwe.ui.set_theme(name_or_tokens).
function ui.theme(first, second)
    local name, tokens
    if type(first) == "string" then
        name = first
        tokens = second
    else
        tokens = first
    end
    if type(tokens) ~= "table" then
        error("gwe.ui.theme: expected a tokens table", 2)
    end
    if name ~= nil then
        ui._themes[name] = tokens
    end
    return ui._apply_theme(tokens)
end

function ui.set_theme(first)
    if type(first) == "string" then
        local tokens = ui._themes[first]
        if type(tokens) ~= "table" then
            error("gwe.ui.set_theme: unknown theme `" .. first .. "`", 2)
        end
        return ui._apply_theme(tokens)
    end
    if type(first) ~= "table" then
        error("gwe.ui.set_theme: expected a theme name or tokens table", 2)
    end
    return ui._apply_theme(first)
end

-- Source evaluation for hot reload: returns "" on success or the error text.
function ui._run_source(source, chunkname)
    local loader = loadstring or load
    local chunk, err = loader(source, chunkname or "=ui")
    if not chunk then
        return tostring(err)
    end
    local ok, failure = pcall(chunk)
    if not ok then
        return tostring(failure)
    end
    return ""
end

-- Screen handle runtime helpers.
function Screen:set_text(id, text) return ui.set_text(self.name, id, text) end
function Screen:set_runs(id, runs) return ui.set_runs(self.name, id, runs) end
function Screen:set_value(id, value) return ui.set_value(self.name, id, value) end
function Screen:set_checked(id, checked) return ui.set_checked(self.name, id, checked) end
function Screen:set_enabled(id, enabled) return ui.set_enabled(self.name, id, enabled) end
function Screen:set_visible(id, visible) return ui.set_visible(self.name, id, visible) end
function Screen:set_list_items(id, items) return ui.set_list_items(self.name, id, items) end
function Screen:set_list_len(id, len) return ui.set_list_len(self.name, id, len) end
function Screen:set_offset(id, offset) return ui.set_offset(self.name, id, offset) end
function Screen:set_offset_x(id, offset) return ui.set_offset_x(self.name, id, offset) end
function Screen:set_tabs_active(id, active) return ui.set_tabs_active(self.name, id, active) end
function Screen:set_modal_open(id, open) return ui.set_modal_open(self.name, id, open) end
function Screen:set_tooltip_visible(id, visible) return ui.set_tooltip_visible(self.name, id, visible) end
function Screen:get_text(id) return ui.get_text(self.name, id) end
function Screen:get_value(id) return ui.get_value(self.name, id) end
function Screen:get_checked(id) return ui.get_checked(self.name, id) end
function Screen:get_enabled(id) return ui.get_enabled(self.name, id) end
function Screen:get_visible(id) return ui.get_visible(self.name, id) end
function Screen:get_offset(id) return ui.get_offset(self.name, id) end
function Screen:get_offset_x(id) return ui.get_offset_x(self.name, id) end
function Screen:get_tabs_active(id) return ui.get_tabs_active(self.name, id) end
function Screen:get_modal_open(id) return ui.get_modal_open(self.name, id) end
function Screen:get_tooltip_visible(id) return ui.get_tooltip_visible(self.name, id) end
function Screen:unload() return ui.unload(self.name) end
function Screen:set_edit_text(id, text) return ui.set_edit_text(self.name, id, text) end
function Screen:edit_insert(id, text) return ui.edit_insert(self.name, id, text) end
function Screen:set_edit_cursor(id, cursor) return ui.set_edit_cursor(self.name, id, cursor) end
function Screen:set_combo_items(id, items) return ui.set_combo_items(self.name, id, items) end
function Screen:set_combo_selected(id, index) return ui.set_combo_selected(self.name, id, index) end
function Screen:set_combo_open(id, open) return ui.set_combo_open(self.name, id, open) end
function Screen:set_progress(id, value) return ui.set_progress(self.name, id, value) end
function Screen:get_edit_text(id) return ui.get_edit_text(self.name, id) end
function Screen:get_edit_cursor(id) return ui.get_edit_cursor(self.name, id) end
function Screen:get_combo_selected(id) return ui.get_combo_selected(self.name, id) end
function Screen:get_combo_selected_text(id) return ui.get_combo_selected_text(self.name, id) end
function Screen:get_combo_open(id) return ui.get_combo_open(self.name, id) end
function Screen:get_progress(id) return ui.get_progress(self.name, id) end
"#;
