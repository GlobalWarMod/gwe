//! Native Lua functions backing `gwe.ui.*` (`register_fn` targets).
//!
//! Every function takes/returns plain [`ScriptValue`]s (strings, numbers,
//! booleans, flat tables). Lua functions never cross the boundary: callbacks
//! stay in the Lua-side table managed by the prelude.

use std::collections::HashMap;
use std::sync::Arc;

use gwe_script::{NativeFn, ScriptError, ScriptHost, ScriptResult, ScriptValue};
use gwe_ui::{NodeId, State, Theme, UiTree};

use crate::error::LuaApiError;
use crate::ui::fields;
use crate::ui::props;
use crate::ui::{LuaScreen, UiBuild, UiInner};

/// Wraps a closure as a contract-level [`NativeFn`].
fn native<F>(function: F) -> NativeFn
where
    F: Fn(&[ScriptValue]) -> ScriptResult<ScriptValue> + Send + Sync + 'static,
{
    Arc::new(function)
}

pub(super) fn str_arg<'a>(args: &'a [ScriptValue], index: usize, what: &str) -> ScriptResult<&'a str> {
    args.get(index)
        .and_then(ScriptValue::as_str)
        .ok_or_else(|| ScriptError::native(format!("gwe.ui: expected a string for `{what}`")))
}

pub(super) fn int_arg(args: &[ScriptValue], index: usize, what: &str) -> ScriptResult<i64> {
    args.get(index)
        .and_then(ScriptValue::as_i64)
        .ok_or_else(|| ScriptError::native(format!("gwe.ui: expected an integer for `{what}`")))
}

pub(super) fn number_arg(args: &[ScriptValue], index: usize, what: &str) -> ScriptResult<f64> {
    let value = args
        .get(index)
        .and_then(ScriptValue::as_f64)
        .ok_or_else(|| ScriptError::native(format!("gwe.ui: expected a number for `{what}`")))?;
    if !value.is_finite() {
        return Err(ScriptError::native(format!(
            "gwe.ui: `{what}` must be a finite number"
        )));
    }
    Ok(value)
}

pub(super) fn bool_arg(args: &[ScriptValue], index: usize, what: &str) -> ScriptResult<bool> {
    args.get(index)
        .and_then(ScriptValue::as_bool)
        .ok_or_else(|| ScriptError::native(format!("gwe.ui: expected a boolean for `{what}`")))
}

/// Registers every `gwe.ui.*` native function on the VM.
pub(crate) fn register(host: &Arc<dyn ScriptHost>, inner: &Arc<UiInner>) -> Result<(), LuaApiError> {
    macro_rules! reg {
        ($name:literal, $func:path) => {{
            let inner = inner.clone();
            host.register_fn($name, native(move |args| $func(&inner, args)))?;
        }};
    }
    reg!("gwe.ui._screen_begin", screen_begin);
    reg!("gwe.ui._node_add", node_add);
    reg!("gwe.ui._screen_abort", screen_abort);
    reg!("gwe.ui._screen_commit", screen_commit);
    reg!("gwe.ui._apply_theme", apply_theme);
    reg!("gwe.ui._remove_screen", remove_screen);
    reg!("gwe.ui.advance", advance);

    reg!("gwe.ui.set_text", set_text);
    reg!("gwe.ui.set_runs", set_runs);
    reg!("gwe.ui.set_value", set_value);
    reg!("gwe.ui.set_checked", set_checked);
    reg!("gwe.ui.set_enabled", set_enabled);
    reg!("gwe.ui.set_visible", set_visible);
    reg!("gwe.ui.set_list_items", set_list_items);
    reg!("gwe.ui.set_list_len", set_list_len);
    reg!("gwe.ui.set_offset", set_offset);
    reg!("gwe.ui.set_offset_x", set_offset_x);
    reg!("gwe.ui.set_tabs_active", set_tabs_active);
    reg!("gwe.ui.set_modal_open", set_modal_open);
    reg!("gwe.ui.set_tooltip_visible", set_tooltip_visible);
    reg!("gwe.ui.set_edit_text", fields::set_edit_text);
    reg!("gwe.ui.edit_insert", fields::edit_insert);
    reg!("gwe.ui.set_edit_cursor", fields::set_edit_cursor);
    reg!("gwe.ui.set_combo_items", fields::set_combo_items);
    reg!("gwe.ui.set_combo_selected", fields::set_combo_selected);
    reg!("gwe.ui.set_combo_open", fields::set_combo_open);
    reg!("gwe.ui.set_progress", fields::set_progress);

    reg!("gwe.ui.get_text", get_text);
    reg!("gwe.ui.get_value", get_value);
    reg!("gwe.ui.get_checked", get_checked);
    reg!("gwe.ui.get_enabled", get_enabled);
    reg!("gwe.ui.get_visible", get_visible);
    reg!("gwe.ui.get_offset", get_offset);
    reg!("gwe.ui.get_offset_x", get_offset_x);
    reg!("gwe.ui.get_tabs_active", get_tabs_active);
    reg!("gwe.ui.get_modal_open", get_modal_open);
    reg!("gwe.ui.get_tooltip_visible", get_tooltip_visible);
    reg!("gwe.ui.get_edit_text", fields::get_edit_text);
    reg!("gwe.ui.get_edit_cursor", fields::get_edit_cursor);
    reg!("gwe.ui.get_combo_selected", fields::get_combo_selected);
    reg!("gwe.ui.get_combo_selected_text", fields::get_combo_selected_text);
    reg!("gwe.ui.get_combo_open", fields::get_combo_open);
    reg!("gwe.ui.get_progress", fields::get_progress);
    Ok(())
}

// ---- build staging ----------------------------------------------------------

fn screen_begin(inner: &Arc<UiInner>, args: &[ScriptValue]) -> ScriptResult<ScriptValue> {
    let name = str_arg(args, 0, "screen name")?.to_owned();
    if name.is_empty() {
        return Err(ScriptError::native("gwe.ui.screen: name must not be empty"));
    }
    let mut reg = inner.lock();
    if reg.build.is_some() {
        return Err(ScriptError::native(
            "gwe.ui.screen: a screen build is already in progress",
        ));
    }
    let tree = UiTree::new(reg.theme.clone());
    reg.build = Some(UiBuild {
        screen: name,
        tree,
        names: HashMap::new(),
        node_names: HashMap::new(),
    });
    Ok(ScriptValue::Bool(true))
}

fn screen_abort(inner: &Arc<UiInner>, _args: &[ScriptValue]) -> ScriptResult<ScriptValue> {
    let mut reg = inner.lock();
    let had_build = reg.build.take().is_some();
    if had_build {
        reg.stats.build_errors += 1;
    }
    Ok(ScriptValue::Bool(had_build))
}

fn screen_commit(inner: &Arc<UiInner>, args: &[ScriptValue]) -> ScriptResult<ScriptValue> {
    let name = str_arg(args, 0, "screen name")?.to_owned();
    let mut reg = inner.lock();
    let Some(build) = reg.build.take() else {
        return Ok(ScriptValue::Str("no screen build in progress".to_owned()));
    };
    if build.screen != name {
        return Ok(ScriptValue::Str(format!(
            "commit for `{name}` does not match the build of `{}`",
            build.screen
        )));
    }
    reg.stats.builds += 1;
    reg.next_stamp = reg.next_stamp.wrapping_add(1);
    let stamp = reg.next_stamp;
    let script = reg.loading_script.clone();
    reg.screens.insert(
        name,
        LuaScreen::new(
            build.tree,
            build.names,
            build.node_names,
            script,
            stamp,
        ),
    );
    Ok(ScriptValue::Str(String::new()))
}

fn node_add(inner: &Arc<UiInner>, args: &[ScriptValue]) -> ScriptResult<ScriptValue> {
    let parent_index = int_arg(args, 0, "parent node id")?;
    if parent_index < 0 {
        return Err(ScriptError::native("gwe.ui: negative parent node id"));
    }
    let parent = NodeId(parent_index as u32);
    let kind = str_arg(args, 1, "node kind")?.to_owned();
    let raw = args.get(2).cloned().unwrap_or(ScriptValue::Nil);
    if !matches!(raw, ScriptValue::Table(_)) {
        return Err(ScriptError::native(
            "gwe.ui: node props must be a table",
        ));
    }
    let mut prepared = props::prepare_node_props(&raw).map_err(ScriptError::native)?;

    let mut reg = inner.lock();
    let Some(build) = reg.build.as_mut() else {
        return Err(ScriptError::native(
            "gwe.ui: no screen build in progress (call gwe.ui.screen)",
        ));
    };
    if parent.index() >= build.tree.len() {
        return Err(ScriptError::native(format!(
            "gwe.ui: parent node {} does not exist",
            parent.0
        )));
    }
    let node = match kind.as_str() {
        "view" => build.tree.view(parent, prepared.props),
        "text" => {
            let runs = props::parse_text_runs(&raw).map_err(ScriptError::native)?;
            let text = match &runs {
                Some(runs) => gwe_ui::TextRun::concat_text(runs),
                None => props::get_str(&raw, "text")
                    .map_err(ScriptError::native)?
                    .unwrap_or("")
                    .to_owned(),
            };
            let node = build.tree.text(parent, text, prepared.props);
            if let Some(runs) = runs {
                build.tree.set_runs(node, runs);
            }
            node
        }
        "image" => {
            let texture = props::get_str(&raw, "texture")
                .map_err(ScriptError::native)?
                .ok_or_else(|| {
                    ScriptError::native("gwe.ui.image: `texture` string prop is required")
                })?
                .to_owned();
            build.tree.image(parent, &texture, prepared.props)
        }
        "button" => {
            let label = props::get_str(&raw, "text")
                .map_err(ScriptError::native)?
                .or(props::get_str(&raw, "label").map_err(ScriptError::native)?)
                .unwrap_or("")
                .to_owned();
            build.tree.button(parent, label, prepared.props)
        }
        "spacer" => build.tree.spacer(parent, prepared.props),
        "scroll" => {
            let data = props::parse_scroll(&raw).map_err(ScriptError::native)?;
            build.tree.scroll(parent, data, prepared.props)
        }
        "virtual_list" => {
            let data = props::parse_virtual_list(&raw).map_err(ScriptError::native)?;
            build.tree.virtual_list(parent, data, prepared.props)
        }
        "slider" => {
            let data = props::parse_slider(&raw).map_err(ScriptError::native)?;
            build.tree.slider(parent, data, prepared.props)
        }
        "checkbox" => {
            let data = props::parse_checkbox(&raw).map_err(ScriptError::native)?;
            build.tree.checkbox(parent, data, prepared.props)
        }
        "tabs" => {
            let data = props::parse_tabs(&raw).map_err(ScriptError::native)?;
            build.tree.tabs(parent, data, prepared.props)
        }
        "modal" => {
            let data = props::parse_modal(&raw).map_err(ScriptError::native)?;
            build.tree.modal(parent, data, prepared.props)
        }
        "tooltip" => {
            let data = props::parse_tooltip(&raw).map_err(ScriptError::native)?;
            // `visible` on a tooltip drives `TooltipData::visible`; the node
            // itself stays layout-visible so the tooltip can appear.
            prepared.props.visible = true;
            build.tree.tooltip(parent, data, prepared.props)
        }
        "edit_box" => {
            let data = fields::parse_edit_box(&raw).map_err(ScriptError::native)?;
            build.tree.edit_box(parent, data, prepared.props)
        }
        "combo_box" => {
            let data = fields::parse_combo_box(&raw).map_err(ScriptError::native)?;
            build.tree.combo_box(parent, data, prepared.props)
        }
        "progress_bar" => {
            let data = fields::parse_progress_bar(&raw).map_err(ScriptError::native)?;
            build.tree.progress_bar(parent, data, prepared.props)
        }
        other => {
            return Err(ScriptError::native(format!(
                "gwe.ui: unknown node kind `{other}` (expected view/text/image/button/spacer/scroll/virtual_list/slider/checkbox/tabs/modal/tooltip/edit_box/combo_box/progress_bar)"
            )))
        }
    };
    for (state, patch) in prepared.states {
        build.tree.set_state_style(node, state, patch);
    }
    if let Some(name) = prepared.name {
        if name.is_empty() {
            return Err(ScriptError::native(
                "gwe.ui: node `id`/`name` must not be empty",
            ));
        }
        if build.names.contains_key(&name) {
            return Err(ScriptError::native(format!(
                "gwe.ui: duplicate node id `{name}` in screen `{}`",
                build.screen
            )));
        }
        build.names.insert(name.clone(), node);
        build.node_names.insert(node, name);
    }
    Ok(ScriptValue::Int(i64::from(node.0)))
}

fn apply_theme(inner: &Arc<UiInner>, args: &[ScriptValue]) -> ScriptResult<ScriptValue> {
    let table = args
        .first()
        .ok_or_else(|| ScriptError::native("gwe.ui.theme: expected a tokens table"))?;
    if table.as_table().is_none() {
        return Err(ScriptError::native(
            "gwe.ui.theme: expected a tokens table",
        ));
    }
    let mut reg = inner.lock();
    let theme: Theme = props::apply_theme(&reg.theme, table).map_err(ScriptError::native)?;
    reg.theme = theme.clone();
    for screen in reg.screens.values_mut() {
        screen.tree.set_theme(theme.clone());
    }
    if let Some(build) = reg.build.as_mut() {
        build.tree.set_theme(theme);
    }
    Ok(ScriptValue::Bool(true))
}

fn remove_screen(inner: &Arc<UiInner>, args: &[ScriptValue]) -> ScriptResult<ScriptValue> {
    let name = str_arg(args, 0, "screen name")?;
    let removed = inner.lock().screens.remove(name).is_some();
    Ok(ScriptValue::Bool(removed))
}

fn advance(inner: &Arc<UiInner>, args: &[ScriptValue]) -> ScriptResult<ScriptValue> {
    let dt = number_arg(args, 0, "dt")? as f32;
    let mut reg = inner.lock();
    let mut changed = false;
    for screen in reg.screens.values_mut() {
        changed |= screen.tree.advance(dt);
    }
    Ok(ScriptValue::Bool(changed))
}

// ---- runtime setters / getters ---------------------------------------------

/// Resolves `(screen, node name)` from args 0/1 and runs `f` on the screen.
pub(super) fn with_node<R>(
    inner: &Arc<UiInner>,
    args: &[ScriptValue],
    f: impl FnOnce(&mut LuaScreen, NodeId) -> R,
) -> ScriptResult<Option<R>> {
    let screen_name = str_arg(args, 0, "screen name")?;
    let node_name = str_arg(args, 1, "node id")?;
    let mut reg = inner.lock();
    let Some(screen) = reg.screens.get_mut(screen_name) else {
        return Ok(None);
    };
    let Some(&node) = screen.names.get(node_name) else {
        return Ok(None);
    };
    Ok(Some(f(screen, node)))
}

/// Resolves `(screen, node name)` from args 0/1 for read-only accessors.
pub(super) fn read_node<R>(
    inner: &Arc<UiInner>,
    args: &[ScriptValue],
    f: impl FnOnce(&LuaScreen, NodeId) -> R,
) -> ScriptResult<Option<R>> {
    let screen_name = str_arg(args, 0, "screen name")?;
    let node_name = str_arg(args, 1, "node id")?;
    let reg = inner.lock();
    let Some(screen) = reg.screens.get(screen_name) else {
        return Ok(None);
    };
    let Some(&node) = screen.names.get(node_name) else {
        return Ok(None);
    };
    Ok(Some(f(screen, node)))
}

fn set_text(inner: &Arc<UiInner>, args: &[ScriptValue]) -> ScriptResult<ScriptValue> {
    let text = str_arg(args, 2, "text")?.to_owned();
    let changed = with_node(inner, args, |screen, node| {
        screen.tree.set_text(node, text)
    })?;
    Ok(ScriptValue::Bool(changed.unwrap_or(false)))
}

fn set_runs(inner: &Arc<UiInner>, args: &[ScriptValue]) -> ScriptResult<ScriptValue> {
    let value = args
        .get(2)
        .ok_or_else(|| ScriptError::native("gwe.ui.set_runs: expected a runs array"))?;
    let runs = props::parse_text_runs_value(value, "runs").map_err(ScriptError::native)?;
    let changed = with_node(inner, args, |screen, node| {
        screen.tree.set_runs(node, runs)
    })?;
    Ok(ScriptValue::Bool(changed.unwrap_or(false)))
}

fn set_offset_x(inner: &Arc<UiInner>, args: &[ScriptValue]) -> ScriptResult<ScriptValue> {
    let offset = number_arg(args, 2, "offset")? as f32;
    let changed = with_node(inner, args, |screen, node| {
        screen.tree.set_offset_x(node, offset)
    })?;
    Ok(ScriptValue::Bool(changed.unwrap_or(false)))
}

fn get_offset_x(inner: &Arc<UiInner>, args: &[ScriptValue]) -> ScriptResult<ScriptValue> {
    let value = read_node(inner, args, |screen, node| {
        screen.tree.scroll_offset_x(node)
    })?;
    Ok(value
        .flatten()
        .map(|v| ScriptValue::Number(f64::from(v)))
        .unwrap_or(ScriptValue::Nil))
}

fn set_value(inner: &Arc<UiInner>, args: &[ScriptValue]) -> ScriptResult<ScriptValue> {
    let value = number_arg(args, 2, "value")? as f32;
    let changed = with_node(inner, args, |screen, node| {
        screen.tree.set_value(node, value)
    })?;
    Ok(ScriptValue::Bool(changed.unwrap_or(false)))
}

fn set_checked(inner: &Arc<UiInner>, args: &[ScriptValue]) -> ScriptResult<ScriptValue> {
    let checked = bool_arg(args, 2, "checked")?;
    let changed = with_node(inner, args, |screen, node| {
        screen.tree.set_checked(node, checked)
    })?;
    Ok(ScriptValue::Bool(changed.unwrap_or(false)))
}

fn set_enabled(inner: &Arc<UiInner>, args: &[ScriptValue]) -> ScriptResult<ScriptValue> {
    let enabled = bool_arg(args, 2, "enabled")?;
    let changed = with_node(inner, args, |screen, node| {
        screen.tree.set_enabled(node, enabled)
    })?;
    Ok(ScriptValue::Bool(changed.unwrap_or(false)))
}

fn set_visible(inner: &Arc<UiInner>, args: &[ScriptValue]) -> ScriptResult<ScriptValue> {
    let visible = bool_arg(args, 2, "visible")?;
    let changed = with_node(inner, args, |screen, node| {
        screen.tree.set_visible(node, visible)
    })?;
    Ok(ScriptValue::Bool(changed.unwrap_or(false)))
}

fn set_list_items(inner: &Arc<UiInner>, args: &[ScriptValue]) -> ScriptResult<ScriptValue> {
    let value = args
        .get(2)
        .ok_or_else(|| ScriptError::native("gwe.ui.set_list_items: expected an items array"))?;
    let items = props::parse_string_array(value, "items").map_err(ScriptError::native)?;
    let changed = with_node(inner, args, |screen, node| {
        screen.tree.set_list_items(node, items)
    })?;
    Ok(ScriptValue::Bool(changed.unwrap_or(false)))
}

fn set_list_len(inner: &Arc<UiInner>, args: &[ScriptValue]) -> ScriptResult<ScriptValue> {
    let len = int_arg(args, 2, "len")?;
    let len = usize::try_from(len)
        .map_err(|_| ScriptError::native("gwe.ui.set_list_len: `len` must be non-negative"))?;
    let changed = with_node(inner, args, |screen, node| {
        screen.tree.set_list_len(node, len)
    })?;
    Ok(ScriptValue::Bool(changed.unwrap_or(false)))
}

fn set_offset(inner: &Arc<UiInner>, args: &[ScriptValue]) -> ScriptResult<ScriptValue> {
    let offset = number_arg(args, 2, "offset")? as f32;
    let changed = with_node(inner, args, |screen, node| {
        screen.tree.set_offset(node, offset)
    })?;
    Ok(ScriptValue::Bool(changed.unwrap_or(false)))
}

fn set_tabs_active(inner: &Arc<UiInner>, args: &[ScriptValue]) -> ScriptResult<ScriptValue> {
    let active = int_arg(args, 2, "active")?;
    let active = u32::try_from(active)
        .map_err(|_| ScriptError::native("gwe.ui.set_tabs_active: `active` must be non-negative"))?;
    let changed = with_node(inner, args, |screen, node| {
        screen.tree.set_tabs_active(node, active)
    })?;
    Ok(ScriptValue::Bool(changed.unwrap_or(false)))
}

fn set_modal_open(inner: &Arc<UiInner>, args: &[ScriptValue]) -> ScriptResult<ScriptValue> {
    let open = bool_arg(args, 2, "open")?;
    let changed = with_node(inner, args, |screen, node| {
        screen.tree.set_modal_open(node, open)
    })?;
    Ok(ScriptValue::Bool(changed.unwrap_or(false)))
}

fn set_tooltip_visible(inner: &Arc<UiInner>, args: &[ScriptValue]) -> ScriptResult<ScriptValue> {
    let visible = bool_arg(args, 2, "visible")?;
    let changed = with_node(inner, args, |screen, node| {
        screen.tree.set_tooltip_visible(node, visible)
    })?;
    Ok(ScriptValue::Bool(changed.unwrap_or(false)))
}

fn get_text(inner: &Arc<UiInner>, args: &[ScriptValue]) -> ScriptResult<ScriptValue> {
    let text = read_node(inner, args, |screen, node| {
        screen.tree.node(node).text().map(str::to_owned)
    })?;
    Ok(text
        .flatten()
        .map(ScriptValue::Str)
        .unwrap_or(ScriptValue::Nil))
}

fn get_value(inner: &Arc<UiInner>, args: &[ScriptValue]) -> ScriptResult<ScriptValue> {
    let value = read_node(inner, args, |screen, node| screen.tree.slider_value(node))?;
    Ok(value
        .flatten()
        .map(|v| ScriptValue::Number(f64::from(v)))
        .unwrap_or(ScriptValue::Nil))
}

fn get_checked(inner: &Arc<UiInner>, args: &[ScriptValue]) -> ScriptResult<ScriptValue> {
    let value = read_node(inner, args, |screen, node| screen.tree.is_checked(node))?;
    Ok(value
        .flatten()
        .map(ScriptValue::Bool)
        .unwrap_or(ScriptValue::Nil))
}

fn get_enabled(inner: &Arc<UiInner>, args: &[ScriptValue]) -> ScriptResult<ScriptValue> {
    let value = read_node(inner, args, |screen, node| {
        screen.tree.node(node).state != State::Disabled
    })?;
    Ok(value
        .map(ScriptValue::Bool)
        .unwrap_or(ScriptValue::Nil))
}

fn get_visible(inner: &Arc<UiInner>, args: &[ScriptValue]) -> ScriptResult<ScriptValue> {
    let value = read_node(inner, args, |screen, node| screen.tree.node(node).visible)?;
    Ok(value
        .map(ScriptValue::Bool)
        .unwrap_or(ScriptValue::Nil))
}

fn get_offset(inner: &Arc<UiInner>, args: &[ScriptValue]) -> ScriptResult<ScriptValue> {
    let value = read_node(inner, args, |screen, node| screen.tree.scroll_offset(node))?;
    Ok(value
        .flatten()
        .map(|v| ScriptValue::Number(f64::from(v)))
        .unwrap_or(ScriptValue::Nil))
}

fn get_tabs_active(inner: &Arc<UiInner>, args: &[ScriptValue]) -> ScriptResult<ScriptValue> {
    let value = read_node(inner, args, |screen, node| screen.tree.tabs_active(node))?;
    Ok(value
        .flatten()
        .map(|v| ScriptValue::Int(i64::from(v)))
        .unwrap_or(ScriptValue::Nil))
}

fn get_modal_open(inner: &Arc<UiInner>, args: &[ScriptValue]) -> ScriptResult<ScriptValue> {
    let value = read_node(inner, args, |screen, node| screen.tree.modal_open(node))?;
    Ok(value
        .flatten()
        .map(ScriptValue::Bool)
        .unwrap_or(ScriptValue::Nil))
}

fn get_tooltip_visible(inner: &Arc<UiInner>, args: &[ScriptValue]) -> ScriptResult<ScriptValue> {
    let value = read_node(inner, args, |screen, node| screen.tree.tooltip_visible(node))?;
    Ok(value
        .flatten()
        .map(ScriptValue::Bool)
        .unwrap_or(ScriptValue::Nil))
}
