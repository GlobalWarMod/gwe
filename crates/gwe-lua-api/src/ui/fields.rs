//! Form-field widgets of `gwe.ui`: `EditBox`, `ComboBox` and `ProgressBar`
//! (`gwe_ui::fields`).
//!
//! * prop-table parsing into [`EditBoxData`], [`ComboBoxData`] and
//!   [`ProgressBarData`] (called by `node_add` in `natives.rs`);
//! * runtime setters/getters (`gwe.ui.set_edit_text`, `gwe.ui.set_progress`,
//!   ...) driving the retained tree from Lua. Like every other `gwe.ui`
//!   setter they never invoke callbacks;
//! * [`UiWidgetEvent`] → Lua callback prop/payload mapping used by
//!   `LuaUi::send_event` (note: callbacks still live Lua-side and are invoked
//!   through `gwe.ui._dispatch` by the host).
//!
//! Conventions (same as the other widgets): `selected` and the index payload
//! of `on_select` are 0-based tree indices, even though Lua arrays are
//! 1-based — item `selected + 1` in Lua. `nil` (or a negative number) selects
//! nothing.

use std::sync::Arc;

use gwe_script::{ScriptError, ScriptResult, ScriptValue};
use gwe_ui::{ComboBoxData, EditBoxData, ProgressBarData, UiWidgetEvent};

use crate::ui::natives::{bool_arg, int_arg, number_arg, read_node, str_arg, with_node};
use crate::ui::props;
use crate::ui::UiInner;

// ---- props ------------------------------------------------------------------

/// `edit_box` props: `text`, `placeholder`, `max_chars`, `allowed`,
/// `blink_period`.
pub(crate) fn parse_edit_box(raw: &ScriptValue) -> Result<EditBoxData, String> {
    let text = props::get_str(raw, "text")?.unwrap_or("").to_owned();
    let mut data = EditBoxData::new(text);
    if let Some(placeholder) = props::get_str(raw, "placeholder")? {
        data = data.placeholder(placeholder);
    }
    if let Some(max_chars) = props::get_u32(raw, "max_chars")? {
        data = data.max_chars(max_chars as usize);
    }
    if let Some(allowed) = props::get_str(raw, "allowed")? {
        data = data.allowed(allowed);
    }
    if let Some(period) = props::get_f32(raw, "blink_period")? {
        data = data.blink_period(period);
    }
    Ok(data)
}

/// `combo_box` props: `items` (string array), `selected` (0-based index,
/// `nil` = none), `row_height`, `max_visible_rows`, `font_size`.
pub(crate) fn parse_combo_box(raw: &ScriptValue) -> Result<ComboBoxData, String> {
    let items = match props::table_get(raw, "items") {
        None | Some(ScriptValue::Nil) => Vec::new(),
        Some(value) => props::parse_string_array(value, "items")?,
    };
    let selected = match props::table_get(raw, "selected") {
        None | Some(ScriptValue::Nil) => None,
        Some(value) => {
            let index = value.as_i64().ok_or_else(|| {
                format!(
                    "`selected` must be an integer option index, got {}",
                    value.type_name()
                )
            })?;
            if index < 0 {
                return Err("`selected` must be non-negative (0 = first item)".to_owned());
            }
            Some(
                u32::try_from(index)
                    .map_err(|_| "`selected` is out of range".to_owned())?,
            )
        }
    };
    // Out-of-range `selected` is dropped by `ComboBoxData::new`.
    let mut data = ComboBoxData::new(items, selected);
    if let Some(height) = props::get_f32(raw, "row_height")? {
        data = data.row_height(height);
    }
    if let Some(rows) = props::get_u32(raw, "max_visible_rows")? {
        data = data.max_visible_rows(rows);
    }
    if let Some(size) = props::get_f32(raw, "font_size")? {
        data = data.font_size(size);
    }
    Ok(data)
}

/// `progress_bar` props: `min` (0), `max` (1), `value` (`min`), `thickness`,
/// `label`, `fill` (colour).
pub(crate) fn parse_progress_bar(raw: &ScriptValue) -> Result<ProgressBarData, String> {
    let min = props::get_f32(raw, "min")?.unwrap_or(0.0);
    let max = props::get_f32(raw, "max")?.unwrap_or(1.0);
    let value = props::get_f32(raw, "value")?.unwrap_or(min);
    // `ProgressBarData::new` orders `min`/`max` and clamps `value` into them.
    let mut data = ProgressBarData::new(min, max, value);
    if let Some(thickness) = props::get_f32(raw, "thickness")? {
        data = data.thickness(thickness);
    }
    if let Some(label) = props::get_str(raw, "label")? {
        data = data.label(label);
    }
    if let Some(value) = props::table_get(raw, "fill") {
        if !matches!(value, ScriptValue::Nil) {
            data = data.fill(props::parse_color(value)?);
        }
    }
    Ok(data)
}

// ---- widget events → Lua callbacks ------------------------------------------

/// Callback prop name and payload for one [`UiWidgetEvent`].
///
/// Signatures follow the existing callbacks: the payload is the third
/// argument of `fn(screen, id, value)`; `on_cancel` passes `nil` like
/// `on_click`.
pub(crate) fn widget_callback(event: &UiWidgetEvent) -> Option<(&'static str, ScriptValue)> {
    match event {
        UiWidgetEvent::EditText { text, .. } => {
            Some(("on_change", ScriptValue::Str(text.clone())))
        }
        UiWidgetEvent::EditSubmit { text, .. } => {
            Some(("on_submit", ScriptValue::Str(text.clone())))
        }
        UiWidgetEvent::EditCancel { .. } => Some(("on_cancel", ScriptValue::Nil)),
        UiWidgetEvent::ComboChanged { index, .. } => {
            Some(("on_select", ScriptValue::Int(i64::from(*index))))
        }
        UiWidgetEvent::ComboOpen { open, .. } => Some(("on_open", ScriptValue::Bool(*open))),
    }
}

// ---- runtime setters / getters ----------------------------------------------

/// Optional option index argument: `nil` (or absent) clears the selection,
/// a non-negative integer selects that 0-based item.
fn optional_index_arg(
    args: &[ScriptValue],
    index: usize,
    what: &str,
) -> ScriptResult<Option<u32>> {
    match args.get(index) {
        None | Some(ScriptValue::Nil) => Ok(None),
        Some(value) => {
            let parsed = value.as_i64().ok_or_else(|| {
                ScriptError::native(format!(
                    "gwe.ui: expected an integer or nil for `{what}`"
                ))
            })?;
            if parsed < 0 {
                return Err(ScriptError::native(format!(
                    "gwe.ui: `{what}` must be non-negative (0 = first item)"
                )));
            }
            u32::try_from(parsed)
                .map(Some)
                .map_err(|_| ScriptError::native(format!("gwe.ui: `{what}` is out of range")))
        }
    }
}

/// `gwe.ui.set_edit_text(screen, id, text) -> bool`.
pub(crate) fn set_edit_text(
    inner: &Arc<UiInner>,
    args: &[ScriptValue],
) -> ScriptResult<ScriptValue> {
    let text = str_arg(args, 2, "text")?.to_owned();
    let changed = with_node(inner, args, |screen, node| {
        screen.tree.set_edit_text(node, &text)
    })?;
    Ok(ScriptValue::Bool(changed.unwrap_or(false)))
}

/// `gwe.ui.get_edit_text(screen, id) -> string|nil`.
pub(crate) fn get_edit_text(
    inner: &Arc<UiInner>,
    args: &[ScriptValue],
) -> ScriptResult<ScriptValue> {
    let text = read_node(inner, args, |screen, node| {
        screen.tree.edit_text(node).map(str::to_owned)
    })?;
    Ok(text
        .flatten()
        .map(ScriptValue::Str)
        .unwrap_or(ScriptValue::Nil))
}

/// `gwe.ui.edit_insert(screen, id, text) -> bool`: inserts `text` at the caret
/// (`EditBox` paste path, filtered by `allowed`/`max_chars`).
pub(crate) fn edit_insert(
    inner: &Arc<UiInner>,
    args: &[ScriptValue],
) -> ScriptResult<ScriptValue> {
    let text = str_arg(args, 2, "text")?.to_owned();
    let changed = with_node(inner, args, |screen, node| {
        let changed = screen.tree.edit_insert(node, &text);
        if changed {
            // `UiTree::edit_insert` queues `UiWidgetEvent::EditText` for the
            // host. Lua setters never invoke callbacks, so the queued event is
            // dropped here instead of firing `on_change` on the next host
            // event (the queue is only filled by `handle_event`, drained by
            // `LuaUi::send_event`, and by this call).
            let _ = screen.tree.take_widget_events();
        }
        changed
    })?;
    Ok(ScriptValue::Bool(changed.unwrap_or(false)))
}

/// `gwe.ui.set_edit_cursor(screen, id, cursor) -> bool` (byte offset, snapped
/// to a char boundary and clamped into the text).
pub(crate) fn set_edit_cursor(
    inner: &Arc<UiInner>,
    args: &[ScriptValue],
) -> ScriptResult<ScriptValue> {
    let cursor = int_arg(args, 2, "cursor")?;
    let cursor = usize::try_from(cursor).map_err(|_| {
        ScriptError::native("gwe.ui.set_edit_cursor: `cursor` must be non-negative")
    })?;
    let changed = with_node(inner, args, |screen, node| {
        screen.tree.set_edit_cursor(node, cursor)
    })?;
    Ok(ScriptValue::Bool(changed.unwrap_or(false)))
}

/// `gwe.ui.get_edit_cursor(screen, id) -> integer|nil` (byte offset).
pub(crate) fn get_edit_cursor(
    inner: &Arc<UiInner>,
    args: &[ScriptValue],
) -> ScriptResult<ScriptValue> {
    let cursor = read_node(inner, args, |screen, node| screen.tree.edit_cursor(node))?;
    Ok(cursor
        .flatten()
        .map(|c| ScriptValue::Int(c as i64))
        .unwrap_or(ScriptValue::Nil))
}

/// `gwe.ui.set_combo_items(screen, id, items) -> bool`.
pub(crate) fn set_combo_items(
    inner: &Arc<UiInner>,
    args: &[ScriptValue],
) -> ScriptResult<ScriptValue> {
    let value = args
        .get(2)
        .ok_or_else(|| ScriptError::native("gwe.ui.set_combo_items: expected an items array"))?;
    let items = props::parse_string_array(value, "items").map_err(ScriptError::native)?;
    let changed = with_node(inner, args, |screen, node| {
        screen.tree.set_combo_items(node, items)
    })?;
    Ok(ScriptValue::Bool(changed.unwrap_or(false)))
}

/// `gwe.ui.set_combo_selected(screen, id, index) -> bool` (`nil` = no
/// selection, out of range = no selection).
pub(crate) fn set_combo_selected(
    inner: &Arc<UiInner>,
    args: &[ScriptValue],
) -> ScriptResult<ScriptValue> {
    let index = optional_index_arg(args, 2, "selected")?;
    let changed = with_node(inner, args, |screen, node| {
        screen.tree.set_combo_selected(node, index)
    })?;
    Ok(ScriptValue::Bool(changed.unwrap_or(false)))
}

/// `gwe.ui.get_combo_selected(screen, id) -> integer|nil` (0-based).
pub(crate) fn get_combo_selected(
    inner: &Arc<UiInner>,
    args: &[ScriptValue],
) -> ScriptResult<ScriptValue> {
    let selected = read_node(inner, args, |screen, node| {
        screen.tree.combo_selected(node)
    })?;
    Ok(selected
        .flatten()
        .map(|i| ScriptValue::Int(i64::from(i)))
        .unwrap_or(ScriptValue::Nil))
}

/// `gwe.ui.get_combo_selected_text(screen, id) -> string|nil`.
pub(crate) fn get_combo_selected_text(
    inner: &Arc<UiInner>,
    args: &[ScriptValue],
) -> ScriptResult<ScriptValue> {
    let text = read_node(inner, args, |screen, node| {
        screen.tree.combo_selected_text(node).map(str::to_owned)
    })?;
    Ok(text
        .flatten()
        .map(ScriptValue::Str)
        .unwrap_or(ScriptValue::Nil))
}

/// `gwe.ui.set_combo_open(screen, id, open) -> bool`.
pub(crate) fn set_combo_open(
    inner: &Arc<UiInner>,
    args: &[ScriptValue],
) -> ScriptResult<ScriptValue> {
    let open = bool_arg(args, 2, "open")?;
    let changed = with_node(inner, args, |screen, node| {
        screen.tree.set_combo_open(node, open)
    })?;
    Ok(ScriptValue::Bool(changed.unwrap_or(false)))
}

/// `gwe.ui.get_combo_open(screen, id) -> bool|nil`.
pub(crate) fn get_combo_open(
    inner: &Arc<UiInner>,
    args: &[ScriptValue],
) -> ScriptResult<ScriptValue> {
    let open = read_node(inner, args, |screen, node| screen.tree.combo_open(node))?;
    Ok(open
        .flatten()
        .map(ScriptValue::Bool)
        .unwrap_or(ScriptValue::Nil))
}

/// `gwe.ui.set_progress(screen, id, value) -> bool` (clamped into
/// `min..=max`).
pub(crate) fn set_progress(
    inner: &Arc<UiInner>,
    args: &[ScriptValue],
) -> ScriptResult<ScriptValue> {
    let value = number_arg(args, 2, "value")? as f32;
    let changed = with_node(inner, args, |screen, node| {
        screen.tree.set_progress(node, value)
    })?;
    Ok(ScriptValue::Bool(changed.unwrap_or(false)))
}

/// `gwe.ui.get_progress(screen, id) -> number|nil`.
pub(crate) fn get_progress(
    inner: &Arc<UiInner>,
    args: &[ScriptValue],
) -> ScriptResult<ScriptValue> {
    let value = read_node(inner, args, |screen, node| screen.tree.progress(node))?;
    Ok(value
        .flatten()
        .map(|v| ScriptValue::Number(f64::from(v)))
        .unwrap_or(ScriptValue::Nil))
}
