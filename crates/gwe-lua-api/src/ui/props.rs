//! Parsing of Lua prop tables into `gwe-ui` authoring types.
//!
//! Every value crossing the scripting boundary is a [`ScriptValue`] (nil,
//! bool, number, string, table, object) — Lua functions never cross, so
//! callbacks are stored Lua-side by the prelude (`gwe.ui._callbacks`). Node
//! props (`v:view{...}`, `v:button{...}`, ...) and theme token patches
//! (`gwe.ui.theme{...}`) are flat tables of primitive values parsed here.
//!
//! Conventions:
//! * colours: `"#RRGGBB"` / `"#RRGGBBAA"` / `"#RGB"` or `{ r, g, b, a? }`
//!   with components in `0..=1`;
//! * dimensions: number = `dp`, or `"50%"`, `"100vw"`, `"50vh"`, `"12dp"`,
//!   `"auto"`.

use gwe_script::ScriptValue;
use gwe_ui::{
    AlignItems, Anchor, AnchorH, AnchorV, Border, CheckboxData, Color, Dimension, EdgeInsets,
    FlexDirection, JustifyContent, ModalData, NodeProps, ScrollData, SliderData, State,
    StyleOverride, TabsData, TextAlign, TextRun, TextWrap, Theme, Tokens, TooltipData,
    VirtualListData, When,
};

/// String-key lookup in a table snapshot (`None` for non-tables / missing).
pub(crate) fn table_get<'a>(value: &'a ScriptValue, key: &str) -> Option<&'a ScriptValue> {
    let entries = value.as_table()?;
    entries
        .iter()
        .find(|(k, _)| matches!(k, ScriptValue::Str(s) if s == key))
        .map(|(_, v)| v)
}

/// Whether `value` is an explicit `nil` (absent optional prop).
fn is_nil(value: Option<&ScriptValue>) -> bool {
    matches!(value, None | Some(ScriptValue::Nil))
}

/// Reads an optional string field.
pub(crate) fn get_str<'a>(
    table: &'a ScriptValue,
    key: &str,
) -> Result<Option<&'a str>, String> {
    match table_get(table, key) {
        None | Some(ScriptValue::Nil) => Ok(None),
        Some(ScriptValue::Str(s)) => Ok(Some(s.as_str())),
        Some(other) => Err(format!("`{key}` must be a string, got {}", other.type_name())),
    }
}

/// Reads an optional finite number field.
pub(crate) fn get_f32(table: &ScriptValue, key: &str) -> Result<Option<f32>, String> {
    match table_get(table, key) {
        None | Some(ScriptValue::Nil) => Ok(None),
        Some(value) => {
            let n = value
                .as_f64()
                .ok_or_else(|| format!("`{key}` must be a number, got {}", value.type_name()))?;
            if !n.is_finite() {
                return Err(format!("`{key}` must be a finite number"));
            }
            Ok(Some(n as f32))
        }
    }
}

/// Reads an optional boolean field.
pub(crate) fn get_bool(table: &ScriptValue, key: &str) -> Result<Option<bool>, String> {
    match table_get(table, key) {
        None | Some(ScriptValue::Nil) => Ok(None),
        Some(ScriptValue::Bool(b)) => Ok(Some(*b)),
        Some(other) => Err(format!("`{key}` must be a boolean, got {}", other.type_name())),
    }
}

/// Reads an optional non-negative integer field.
pub(crate) fn get_u32(table: &ScriptValue, key: &str) -> Result<Option<u32>, String> {
    match table_get(table, key) {
        None | Some(ScriptValue::Nil) => Ok(None),
        Some(value) => {
            let n = value
                .as_i64()
                .ok_or_else(|| format!("`{key}` must be an integer, got {}", value.type_name()))?;
            u32::try_from(n)
                .map(Some)
                .map_err(|_| format!("`{key}` must be in 0..=4294967295"))
        }
    }
}


/// Value-level finite number check (used outside string-keyed tables).
fn value_f32(value: &ScriptValue, what: &str) -> Result<f32, String> {
    let n = value
        .as_f64()
        .ok_or_else(|| format!("`{what}` must be a number, got {}", value.type_name()))?;
    if !n.is_finite() {
        return Err(format!("`{what}` must be a finite number"));
    }
    Ok(n as f32)
}

/// Parses a colour: hex string or `{ r, g, b, a? }` table (`0..=1`), or a
/// positional array `{ r, g, b [, a] }` (Lua 1-based indices).
pub(crate) fn parse_color(value: &ScriptValue) -> Result<Color, String> {
    match value {
        ScriptValue::Str(s) => parse_hex_color(s),
        ScriptValue::Table(_) => {
            let r = get_f32(value, "r")?;
            if let Some(r) = r {
                let g = get_f32(value, "g")?
                    .ok_or_else(|| "color `{r,g,b}` requires `g`".to_owned())?;
                let b = get_f32(value, "b")?
                    .ok_or_else(|| "color `{r,g,b}` requires `b`".to_owned())?;
                let a = get_f32(value, "a")?.unwrap_or(1.0);
                return Ok(Color::rgba(r, g, b, a));
            }
            // Positional array `{r, g, b [, a]}`.
            let mut comps: Vec<(f64, f32)> = Vec::new();
            if let Some(entries) = value.as_table() {
                for (key, item) in entries {
                    let idx = match key {
                        ScriptValue::Int(i) => *i as f64,
                        ScriptValue::Number(n) => *n,
                        _ => continue,
                    };
                    let n = item
                        .as_f64()
                        .ok_or_else(|| "color components must be numbers".to_owned())?;
                    if !n.is_finite() {
                        return Err("color components must be finite".to_owned());
                    }
                    comps.push((idx, n as f32));
                }
            }
            comps.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
            if comps.len() >= 3 {
                let a = comps.get(3).map(|c| c.1).unwrap_or(1.0);
                return Ok(Color::rgba(comps[0].1, comps[1].1, comps[2].1, a));
            }
            Err("color `{r,g,b}` requires `r`".to_owned())
        }
        other => Err(format!(
            "expected a color (`#rrggbb` or {{r,g,b,a}}), got {}",
            other.type_name()
        )),
    }
}

fn parse_hex_color(text: &str) -> Result<Color, String> {
    let hex = text.trim().trim_start_matches('#');
    let valid = !hex.is_empty() && hex.bytes().all(|b| b.is_ascii_hexdigit());
    if !valid {
        return Err(format!("invalid hex color `{text}`"));
    }
    let byte = |i: usize| -> Result<u8, String> {
        u8::from_str_radix(&hex[i..i + 2], 16).map_err(|_| format!("invalid hex color `{text}`"))
    };
    match hex.len() {
        3 => {
            let nibble = |i: usize| -> Result<u8, String> {
                u8::from_str_radix(&hex[i..i + 1], 16)
                    .map(|v| v * 17)
                    .map_err(|_| format!("invalid hex color `{text}`"))
            };
            Ok(Color::from_rgb8(nibble(0)?, nibble(1)?, nibble(2)?))
        }
        6 => Ok(Color::from_rgb8(byte(0)?, byte(2)?, byte(4)?)),
        8 => Ok(Color::from_rgba8(byte(0)?, byte(2)?, byte(4)?, byte(6)?)),
        _ => Err(format!(
            "invalid hex color `{text}` (expected #rgb, #rrggbb or #rrggbbaa)"
        )),
    }
}

/// Parses a dimension: number = `dp`; `"50%"`, `"100vw"`, `"50vh"`, `"12dp"`,
/// `"auto"`.
pub(crate) fn parse_dimension(value: &ScriptValue) -> Result<Dimension, String> {
    match value {
        ScriptValue::Int(i) => Ok(Dimension::Dp(*i as f32)),
        ScriptValue::Number(n) if n.is_finite() => Ok(Dimension::Dp(*n as f32)),
        ScriptValue::Number(_) => Err("dimension must be finite".to_owned()),
        ScriptValue::Str(s) => {
            let text = s.trim();
            let lower = text.to_ascii_lowercase();
            if lower == "auto" {
                return Ok(Dimension::Auto);
            }
            let parsed = |raw: &str| -> Result<f32, String> {
                raw.trim()
                    .parse::<f32>()
                    .ok()
                    .filter(|v| v.is_finite())
                    .ok_or_else(|| format!("invalid dimension `{text}`"))
            };
            if let Some(raw) = lower.strip_suffix('%') {
                return Ok(Dimension::Percent(parsed(raw)?));
            }
            if let Some(raw) = lower.strip_suffix("vw") {
                return Ok(Dimension::Vw(parsed(raw)?));
            }
            if let Some(raw) = lower.strip_suffix("vh") {
                return Ok(Dimension::Vh(parsed(raw)?));
            }
            let raw = lower.strip_suffix("dp").unwrap_or(&lower);
            Ok(Dimension::Dp(parsed(raw)?))
        }
        other => Err(format!(
            "expected a dimension (number or \"50%\" / \"10vw\" / \"10vh\" / \"auto\"), got {}",
            other.type_name()
        )),
    }
}

fn get_dimension(table: &ScriptValue, key: &str) -> Result<Option<Dimension>, String> {
    match table_get(table, key) {
        None | Some(ScriptValue::Nil) => Ok(None),
        Some(value) => parse_dimension(value).map(Some),
    }
}

fn parse_padding(value: &ScriptValue) -> Result<EdgeInsets, String> {
    match value {
        ScriptValue::Int(_) | ScriptValue::Number(_) => {
            Ok(EdgeInsets::all(value_f32(value, "padding")?))
        }
        ScriptValue::Table(_) => {
            if let Some(all) = get_f32(value, "all")? {
                return Ok(EdgeInsets::all(all));
            }
            let mut edges = EdgeInsets::zero();
            if let Some(x) = get_f32(value, "x")? {
                edges.left = x;
                edges.right = x;
            }
            if let Some(y) = get_f32(value, "y")? {
                edges.top = y;
                edges.bottom = y;
            }
            if let Some(v) = get_f32(value, "left")? {
                edges.left = v;
            }
            if let Some(v) = get_f32(value, "top")? {
                edges.top = v;
            }
            if let Some(v) = get_f32(value, "right")? {
                edges.right = v;
            }
            if let Some(v) = get_f32(value, "bottom")? {
                edges.bottom = v;
            }
            Ok(edges)
        }
        other => Err(format!(
            "expected padding (number or {{all|x,y|left,top,right,bottom}}), got {}",
            other.type_name()
        )),
    }
}

fn parse_border(props: &ScriptValue) -> Result<Option<Border>, String> {
    let mut color: Option<Color> = None;
    let mut width: Option<f32> = None;
    match table_get(props, "border") {
        None | Some(ScriptValue::Nil) => {}
        Some(ScriptValue::Str(_)) => {
            if let Some(v) = table_get(props, "border") {
                color = Some(parse_color(v)?);
            }
        }
        Some(ScriptValue::Int(_) | ScriptValue::Number(_)) => {
            if let Some(v) = table_get(props, "border") {
                width = Some(value_f32(v, "border")?);
            }
        }
        Some(table @ ScriptValue::Table(_)) => {
            if let Some(v) = table_get(table, "color") {
                if !matches!(v, ScriptValue::Nil) {
                    color = Some(parse_color(v)?);
                }
            }
            if let Some(v) = table_get(table, "width") {
                if !matches!(v, ScriptValue::Nil) {
                    width = Some(value_f32(v, "border.width")?);
                }
            }
        }
        Some(other) => {
            return Err(format!(
                "`border` must be a width, a color or {{width, color}}, got {}",
                other.type_name()
            ))
        }
    }
    if let Some(v) = table_get(props, "border_color") {
        if !matches!(v, ScriptValue::Nil) {
            color = Some(parse_color(v)?);
        }
    }
    match (color, width) {
        (None, None) => Ok(None),
        (Some(color), Some(width)) => {
            if width <= 0.0 {
                Ok(None)
            } else {
                Ok(Some(Border::new(color, width)))
            }
        }
        (Some(color), None) => Ok(Some(Border::new(color, 1.0))),
        (None, Some(_)) => Err("`border` width requires a color (`border_color`)".to_owned()),
    }
}

fn parse_text_align(text: &str) -> Result<TextAlign, String> {
    match text.trim().to_ascii_lowercase().as_str() {
        "left" | "start" => Ok(TextAlign::Left),
        "center" | "centre" => Ok(TextAlign::Center),
        "right" | "end" => Ok(TextAlign::Right),
        other => Err(format!(
            "unknown text_align `{other}` (expected left/center/right)"
        )),
    }
}

fn parse_text_wrap(text: &str) -> Result<TextWrap, String> {
    match text.trim().to_ascii_lowercase().as_str() {
        "nowrap" | "no_wrap" | "none" => Ok(TextWrap::NoWrap),
        "wrap" => Ok(TextWrap::Wrap),
        other => Err(format!(
            "unknown text_wrap `{other}` (expected wrap/nowrap)"
        )),
    }
}

/// Applies the style keys of a prop table (or a `states` patch) onto a
/// [`StyleOverride`].
pub(crate) fn apply_style_keys(
    props: &ScriptValue,
    patch: &mut StyleOverride,
) -> Result<(), String> {
    if let Some(v) = table_get(props, "background") {
        if !matches!(v, ScriptValue::Nil) {
            patch.background = Some(parse_color(v)?);
        }
    }
    if let Some(border) = parse_border(props)? {
        patch.border = Some(border);
    }
    if let Some(v) = get_f32(props, "radius")? {
        patch.radius = Some(v);
    } else if let Some(v) = get_f32(props, "border_radius")? {
        patch.radius = Some(v);
    }
    if let Some(v) = table_get(props, "padding") {
        if !matches!(v, ScriptValue::Nil) {
            patch.padding = Some(parse_padding(v)?);
        }
    }
    if let Some(family) = get_str(props, "font")?.or(get_str(props, "font_family")?) {
        patch.family = Some(family.to_owned());
    }
    if let Some(size) = get_f32(props, "font_size")? {
        patch.font_size = Some(size);
    }
    if let Some(weight) = get_u32(props, "font_weight")?.or(get_u32(props, "weight")?) {
        patch.font_weight = Some(weight);
    }
    let text_color = table_get(props, "color").or_else(|| table_get(props, "text_color"));
    if !is_nil(text_color) {
        if let Some(v) = text_color {
            patch.text_color = Some(parse_color(v)?);
        }
    }
    if let Some(align) = get_str(props, "text_align")? {
        patch.text_align = Some(parse_text_align(align)?);
    }
    if let Some(wrap) = get_str(props, "text_wrap")? {
        patch.line_wrap = Some(parse_text_wrap(wrap)?);
    }
    if let Some(on) = get_bool(props, "ellipsis")? {
        patch.ellipsis = Some(on);
    }
    if let Some(lines) = get_u32(props, "max_lines")? {
        patch.max_lines = Some(lines);
    }
    Ok(())
}

/// Parses a table into a standalone [`StyleOverride`] (`states.*`,
/// `when_style`).
pub(crate) fn parse_style_override(table: &ScriptValue) -> Result<StyleOverride, String> {
    let mut patch = StyleOverride::default();
    apply_style_keys(table, &mut patch)?;
    Ok(patch)
}

fn parse_anchor_h(text: &str) -> Result<AnchorH, String> {
    match text.trim().to_ascii_lowercase().as_str() {
        "left" => Ok(AnchorH::Left),
        "right" => Ok(AnchorH::Right),
        "center" => Ok(AnchorH::Center),
        "stretch" => Ok(AnchorH::Stretch),
        other => Err(format!("unknown anchor h `{other}`")),
    }
}

fn parse_anchor_v(text: &str) -> Result<AnchorV, String> {
    match text.trim().to_ascii_lowercase().as_str() {
        "top" => Ok(AnchorV::Top),
        "bottom" => Ok(AnchorV::Bottom),
        "center" => Ok(AnchorV::Center),
        "stretch" => Ok(AnchorV::Stretch),
        other => Err(format!("unknown anchor v `{other}`")),
    }
}

fn parse_anchor(props: &ScriptValue) -> Result<Option<Anchor>, String> {
    let Some(value) = table_get(props, "anchor") else {
        return Ok(None);
    };
    let mut anchor = match value {
        ScriptValue::Nil => return Ok(None),
        ScriptValue::Str(name) => match name.trim().to_ascii_lowercase().as_str() {
            "top_left" => Anchor::top_left(),
            "top_right" => Anchor::top_right(),
            "bottom_left" => Anchor::bottom_left(),
            "bottom_right" => Anchor::bottom_right(),
            "center" => Anchor::center(),
            "top" => Anchor::new(AnchorH::Center, AnchorV::Top),
            "bottom" => Anchor::new(AnchorH::Center, AnchorV::Bottom),
            "left" => Anchor::new(AnchorH::Left, AnchorV::Center),
            "right" => Anchor::new(AnchorH::Right, AnchorV::Center),
            other => {
                return Err(format!(
                    "unknown anchor `{other}` (expected top_left/top_right/bottom_left/bottom_right/center)"
                ))
            }
        },
        table @ ScriptValue::Table(_) => {
            let h = match get_str(table, "h")? {
                Some(text) => parse_anchor_h(text)?,
                None => AnchorH::Left,
            };
            let v = match get_str(table, "v")? {
                Some(text) => parse_anchor_v(text)?,
                None => AnchorV::Top,
            };
            let mut anchor = Anchor::new(h, v);
            let x = get_f32(table, "x")?.unwrap_or(0.0);
            let y = get_f32(table, "y")?.unwrap_or(0.0);
            anchor = anchor.with_offset(x, y);
            anchor
        }
        other => {
            return Err(format!(
                "`anchor` must be a name or {{h, v, x?, y?}}, got {}",
                other.type_name()
            ))
        }
    };
    if let Some(offset) = table_get(props, "anchor_offset") {
        if !matches!(offset, ScriptValue::Nil) {
            let x = get_f32(offset, "x")?.unwrap_or(0.0);
            let y = get_f32(offset, "y")?.unwrap_or(0.0);
            anchor = anchor.with_offset(x, y);
        }
    }
    if let Some(x) = get_f32(props, "offset_x")? {
        anchor = anchor.with_offset(x, anchor.offset[1]);
    }
    if let Some(y) = get_f32(props, "offset_y")? {
        anchor = anchor.with_offset(anchor.offset[0], y);
    }
    Ok(Some(anchor))
}

fn parse_when(props: &ScriptValue) -> Result<Option<When>, String> {
    let Some(value) = table_get(props, "when") else {
        return Ok(None);
    };
    let table = match value {
        ScriptValue::Nil => return Ok(None),
        ScriptValue::Table(_) => value,
        other => {
            return Err(format!(
                "`when` must be a table {{min_width|max_width|min_height|max_height}}, got {}",
                other.type_name()
            ))
        }
    };
    if let Some(v) = get_f32(table, "min_width")? {
        return Ok(Some(When::MinWidth(v)));
    }
    if let Some(v) = get_f32(table, "max_width")? {
        return Ok(Some(When::MaxWidth(v)));
    }
    if let Some(v) = get_f32(table, "min_height")? {
        return Ok(Some(When::MinHeight(v)));
    }
    if let Some(v) = get_f32(table, "max_height")? {
        return Ok(Some(When::MaxHeight(v)));
    }
    Err("`when` requires one of min_width/max_width/min_height/max_height".to_owned())
}

fn parse_states(props: &ScriptValue) -> Result<Vec<(State, StyleOverride)>, String> {
    let Some(value) = table_get(props, "states") else {
        return Ok(Vec::new());
    };
    let Some(entries) = value.as_table() else {
        if matches!(value, ScriptValue::Nil) {
            return Ok(Vec::new());
        }
        return Err("`states` must be a table of state name -> style table".to_owned());
    };
    let mut out = Vec::new();
    for (key, patch_value) in entries {
        let Some(name) = key.as_str() else {
            return Err("`states` keys must be state names".to_owned());
        };
        let state = match name {
            "normal" => State::Normal,
            "hover" => State::Hover,
            "pressed" => State::Pressed,
            "focus" => State::Focus,
            "disabled" => State::Disabled,
            other => return Err(format!("unknown state `{other}` in `states`")),
        };
        out.push((state, parse_style_override(patch_value)?));
    }
    Ok(out)
}

fn parse_direction(props: &ScriptValue) -> Result<Option<FlexDirection>, String> {
    if let Some(row) = get_bool(props, "row")? {
        if row {
            return Ok(Some(FlexDirection::Row));
        }
    }
    match get_str(props, "direction")? {
        None => Ok(None),
        Some(text) => match text.trim().to_ascii_lowercase().as_str() {
            "row" => Ok(Some(FlexDirection::Row)),
            "column" | "col" => Ok(Some(FlexDirection::Column)),
            other => Err(format!("unknown direction `{other}` (expected row/column)")),
        },
    }
}

fn parse_align(props: &ScriptValue) -> Result<Option<AlignItems>, String> {
    let text = get_str(props, "align")?.or(get_str(props, "align_items")?);
    let Some(text) = text else { return Ok(None) };
    match text.trim().to_ascii_lowercase().as_str() {
        "start" => Ok(Some(AlignItems::Start)),
        "center" | "centre" => Ok(Some(AlignItems::Center)),
        "end" => Ok(Some(AlignItems::End)),
        "stretch" => Ok(Some(AlignItems::Stretch)),
        other => Err(format!(
            "unknown align `{other}` (expected start/center/end/stretch)"
        )),
    }
}

fn parse_justify(props: &ScriptValue) -> Result<Option<JustifyContent>, String> {
    let text = get_str(props, "justify")?.or(get_str(props, "justify_content")?);
    let Some(text) = text else { return Ok(None) };
    match text.trim().to_ascii_lowercase().as_str() {
        "start" => Ok(Some(JustifyContent::Start)),
        "center" | "centre" => Ok(Some(JustifyContent::Center)),
        "end" => Ok(Some(JustifyContent::End)),
        "space_between" | "between" => Ok(Some(JustifyContent::SpaceBetween)),
        other => Err(format!(
            "unknown justify `{other}` (expected start/center/end/space_between)"
        )),
    }
}

fn parse_dimension_array(value: &ScriptValue, what: &str) -> Result<Vec<Dimension>, String> {
    let Some(entries) = value.as_table() else {
        return Err(format!("`{what}` must be an array of dimensions"));
    };
    let mut keyed: Vec<(f64, Dimension)> = Vec::new();
    for (key, item) in entries {
        let index = match key {
            ScriptValue::Int(i) => *i as f64,
            ScriptValue::Number(n) => *n,
            _ => return Err(format!("`{what}` keys must be numeric indices")),
        };
        keyed.push((index, parse_dimension(item).map_err(|e| format!("{what}: {e}"))?));
    }
    keyed.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
    Ok(keyed.into_iter().map(|(_, d)| d).collect())
}

/// Extracts a string array from a Lua table (numeric keys sorted ascending).
pub(crate) fn parse_string_array(
    value: &ScriptValue,
    what: &str,
) -> Result<Vec<String>, String> {
    let Some(entries) = value.as_table() else {
        return Err(format!("`{what}` must be an array of strings"));
    };
    let mut keyed: Vec<(f64, String)> = Vec::new();
    for (key, item) in entries {
        let index = match key {
            ScriptValue::Int(i) => *i as f64,
            ScriptValue::Number(n) => *n,
            _ => return Err(format!("`{what}` keys must be numeric indices")),
        };
        let text = match item {
            ScriptValue::Str(s) => s.clone(),
            other => {
                return Err(format!(
                    "`{what}` entries must be strings, got {}",
                    other.type_name()
                ))
            }
        };
        keyed.push((index, text));
    }
    keyed.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
    Ok(keyed.into_iter().map(|(_, s)| s).collect())
}

fn parse_texture_size(props: &ScriptValue) -> Result<Option<[f32; 2]>, String> {
    let Some(value) = table_get(props, "texture_size") else {
        return Ok(None);
    };
    if matches!(value, ScriptValue::Nil) {
        return Ok(None);
    }
    if !matches!(value, ScriptValue::Table(_)) {
        return Err("`texture_size` must be a table {width, height}".to_owned());
    }
    let w = get_f32(value, "w")?
        .or(get_f32(value, "width")?)
        .ok_or_else(|| "`texture_size` requires width (`w` or `width`)".to_owned())?;
    let h = get_f32(value, "h")?
        .or(get_f32(value, "height")?)
        .ok_or_else(|| "`texture_size` requires height (`h` or `height`)".to_owned())?;
    Ok(Some([w, h]))
}

fn parse_nine_slice(props: &ScriptValue) -> Result<Option<[f32; 4]>, String> {
    let Some(value) = table_get(props, "nine_slice") else {
        return Ok(None);
    };
    match value {
        ScriptValue::Nil => Ok(None),
        ScriptValue::Int(_) | ScriptValue::Number(_) => {
            let m = value_f32(value, "nine_slice")?;
            Ok(Some([m, m, m, m]))
        }
        ScriptValue::Table(_) => {
            let get = |long: &str, short: &str| -> Result<Option<f32>, String> {
                Ok(get_f32(value, long)?.or(get_f32(value, short)?))
            };
            let l = get("left", "l")?.unwrap_or(0.0);
            let t = get("top", "t")?.unwrap_or(0.0);
            let r = get("right", "r")?.unwrap_or(0.0);
            let b = get("bottom", "b")?.unwrap_or(0.0);
            Ok(Some([l, t, r, b]))
        }
        other => Err(format!(
            "`nine_slice` must be a number or {{left, top, right, bottom}}, got {}",
            other.type_name()
        )),
    }
}

/// Result of parsing the generic node props of one node.
pub(crate) struct PreparedProps {
    pub props: NodeProps,
    pub name: Option<String>,
    pub states: Vec<(State, StyleOverride)>,
}

/// Parses the shared node props (layout/style/anchor/when/states/name) from a
/// Lua props table.
pub(crate) fn prepare_node_props(raw: &ScriptValue) -> Result<PreparedProps, String> {
    let mut props = NodeProps::default();
    let mut style = StyleOverride::default();
    apply_style_keys(raw, &mut style)?;
    props.style = style;

    if let Some(v) = get_dimension(raw, "width")? {
        props.flex.width = v;
    }
    if let Some(v) = get_dimension(raw, "height")? {
        props.flex.height = v;
    }
    if let Some(v) = get_dimension(raw, "min_width")? {
        props.flex.min_width = v;
    }
    if let Some(v) = get_dimension(raw, "max_width")? {
        props.flex.max_width = v;
    }
    if let Some(v) = get_dimension(raw, "min_height")? {
        props.flex.min_height = v;
    }
    if let Some(v) = get_dimension(raw, "max_height")? {
        props.flex.max_height = v;
    }
    if let Some(dir) = parse_direction(raw)? {
        props.flex.direction = dir;
    }
    if let Some(wrap) = get_bool(raw, "wrap")? {
        props.flex.wrap = wrap;
    }
    if let Some(gap) = get_f32(raw, "gap")? {
        props.flex.gap = gap;
    }
    if let Some(align) = parse_align(raw)? {
        props.flex.align_items = align;
    }
    if let Some(justify) = parse_justify(raw)? {
        props.flex.justify_content = justify;
    }
    if let Some(grow) = get_f32(raw, "grow")? {
        props.flex.grow = grow;
    }
    if let Some(shrink) = get_f32(raw, "shrink")? {
        props.flex.shrink = shrink;
    }
    if let Some(ratio) = get_f32(raw, "aspect_ratio")? {
        props.flex.aspect_ratio = Some(ratio);
    }
    if let Some(display) = get_str(raw, "display")? {
        match display.trim().to_ascii_lowercase().as_str() {
            "flex" => props.flex.display = gwe_ui::Display::Flex,
            "grid" => props.flex.display = gwe_ui::Display::Grid,
            other => {
                return Err(format!(
                    "unknown display `{other}` (expected flex/grid)"
                ))
            }
        }
    }
    let columns = table_get(raw, "grid_columns").or_else(|| table_get(raw, "columns"));
    if let Some(v) = columns {
        if !matches!(v, ScriptValue::Nil) {
            props.flex.grid_columns = parse_dimension_array(v, "grid_columns")?;
        }
    }
    let rows = table_get(raw, "grid_rows").or_else(|| table_get(raw, "rows"));
    if let Some(v) = rows {
        if !matches!(v, ScriptValue::Nil) {
            props.flex.grid_rows = parse_dimension_array(v, "grid_rows")?;
        }
    }

    props.anchor = parse_anchor(raw)?;
    props.when = parse_when(raw)?;
    if let Some(v) = table_get(raw, "when_style") {
        if !matches!(v, ScriptValue::Nil) {
            props.when_style = Some(parse_style_override(v)?);
        }
    }
    if let Some(on) = get_bool(raw, "clip_children")? {
        props.clip_children = on;
    }
    if let Some(on) = get_bool(raw, "visible")? {
        props.visible = on;
    }
    if let Some(on) = get_bool(raw, "pointer_events")? {
        props.pointer_events = on;
    }
    if let Some(on) = get_bool(raw, "focusable")? {
        props.focusable = on;
    }
    if let Some(size) = parse_texture_size(raw)? {
        props.texture_size = size;
    }
    if let Some(margins) = parse_nine_slice(raw)? {
        props.nine_slice = margins;
    }
    if let Some(v) = table_get(raw, "tint") {
        if !matches!(v, ScriptValue::Nil) {
            props.tint = Some(parse_color(v)?);
        }
    }

    let name = get_str(raw, "name")?.or(get_str(raw, "id")?).map(str::to_owned);
    let states = parse_states(raw)?;
    Ok(PreparedProps {
        props,
        name,
        states,
    })
}

// ---- widget data ------------------------------------------------------------

pub(crate) fn parse_scroll(raw: &ScriptValue) -> Result<ScrollData, String> {
    Ok(ScrollData::new()
        .offset(get_f32(raw, "offset")?.unwrap_or(0.0))
        .offset_x(get_f32(raw, "offset_x")?.unwrap_or(0.0))
        .scrollbar(get_bool(raw, "scrollbar")?.unwrap_or(true))
        .horizontal(get_bool(raw, "horizontal")?.unwrap_or(false)))
}

/// Parses a `runs` array of rich-text spans:
/// `{ { text = "A ", color = "#ffcc00" }, "plain", { text = "B", color = {1,0,0}, size_scale = 1.5, weight = 700 } }`.
pub(crate) fn parse_text_runs_value(value: &ScriptValue, what: &str) -> Result<Vec<TextRun>, String> {
    if matches!(value, ScriptValue::Nil) {
        return Ok(Vec::new());
    }
    let Some(entries) = value.as_table() else {
        return Err(format!(
            "`{what}` must be an array of run tables or strings"
        ));
    };
    let mut keyed: Vec<(f64, TextRun)> = Vec::with_capacity(entries.len());
    for (key, item) in entries {
        let index = match key {
            ScriptValue::Int(i) => *i as f64,
            ScriptValue::Number(n) => *n,
            _ => return Err(format!("`{what}` keys must be numeric indices")),
        };
        keyed.push((index, parse_text_run(item, what)?));
    }
    keyed.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
    Ok(keyed.into_iter().map(|(_, run)| run).collect())
}

fn parse_text_run(item: &ScriptValue, what: &str) -> Result<TextRun, String> {
    match item {
        ScriptValue::Str(s) => Ok(TextRun::new(s.clone())),
        ScriptValue::Table(_) => {
            let text = get_str(item, "text")?
                .or(get_str(item, "label")?)
                .unwrap_or("")
                .to_owned();
            let mut run = TextRun::new(text);
            let color = table_get(item, "color").or_else(|| table_get(item, "text_color"));
            if let Some(v) = color {
                if !matches!(v, ScriptValue::Nil) {
                    run = run.color(parse_color(v)?);
                }
            }
            if let Some(scale) = get_f32(item, "size_scale")?.or(get_f32(item, "scale")?) {
                if !(scale.is_finite() && scale > 0.0) {
                    return Err(format!("`{what}`: `size_scale` must be > 0"));
                }
                run = run.size_scale(scale.clamp(0.05, 16.0));
            }
            if let Some(weight) = get_u32(item, "weight")?.or(get_u32(item, "font_weight")?) {
                run = run.weight(weight);
            }
            Ok(run)
        }
        other => Err(format!(
            "`{what}` entries must be strings or {{text, color?, size_scale?, weight?}}, got {}",
            other.type_name()
        )),
    }
}

/// Parses the optional `runs` prop of a text node (`None` when absent/empty).
pub(crate) fn parse_text_runs(raw: &ScriptValue) -> Result<Option<Vec<TextRun>>, String> {
    match table_get(raw, "runs") {
        None | Some(ScriptValue::Nil) => Ok(None),
        Some(value) => {
            let runs = parse_text_runs_value(value, "runs")?;
            if runs.is_empty() {
                Ok(None)
            } else {
                Ok(Some(runs))
            }
        }
    }
}

pub(crate) fn parse_virtual_list(raw: &ScriptValue) -> Result<VirtualListData, String> {
    let items = match table_get(raw, "items") {
        None | Some(ScriptValue::Nil) => Vec::new(),
        Some(v) => parse_string_array(v, "items")?,
    };
    let row_height = get_f32(raw, "row_height")?.unwrap_or(20.0);
    let mut data = VirtualListData::new(items, row_height);
    if let Some(offset) = get_f32(raw, "offset")? {
        data = data.offset(offset);
    }
    if let Some(selected) = table_get(raw, "selected") {
        if !matches!(selected, ScriptValue::Nil) {
            let row = selected
                .as_i64()
                .ok_or_else(|| "`selected` must be an integer row index".to_owned())?;
            if row < 0 {
                return Err("`selected` must be non-negative".to_owned());
            }
            data = data.selected(Some(row as u32));
        }
    }
    if let Some(overscan) = get_u32(raw, "overscan")? {
        data = data.overscan(overscan);
    }
    if let Some(font_size) = get_f32(raw, "font_size")? {
        data = data.font_size(font_size);
    }
    Ok(data)
}

pub(crate) fn parse_slider(raw: &ScriptValue) -> Result<SliderData, String> {
    let min = get_f32(raw, "min")?.unwrap_or(0.0);
    let max = get_f32(raw, "max")?.unwrap_or(1.0);
    let value = get_f32(raw, "value")?.unwrap_or(min);
    let step = get_f32(raw, "step")?.unwrap_or(0.0);
    Ok(SliderData::new(min, max, value).step(step))
}

pub(crate) fn parse_checkbox(raw: &ScriptValue) -> Result<CheckboxData, String> {
    let label = get_str(raw, "label")?
        .or(get_str(raw, "text")?)
        .unwrap_or("")
        .to_owned();
    let checked = get_bool(raw, "checked")?.unwrap_or(false);
    Ok(CheckboxData::new(label, checked))
}

pub(crate) fn parse_tabs(raw: &ScriptValue) -> Result<TabsData, String> {
    let tabs = match table_get(raw, "tabs") {
        None | Some(ScriptValue::Nil) => Vec::new(),
        Some(v) => parse_string_array(v, "tabs")?,
    };
    let active = get_u32(raw, "active")?.unwrap_or(0);
    let mut data = TabsData::new(tabs, active);
    if let Some(height) = get_f32(raw, "tab_height")? {
        data = data.tab_height(height);
    }
    Ok(data)
}

pub(crate) fn parse_modal(raw: &ScriptValue) -> Result<ModalData, String> {
    let open = get_bool(raw, "open")?.unwrap_or(false);
    let mut data = ModalData::new(open);
    if let Some(v) = table_get(raw, "backdrop") {
        if !matches!(v, ScriptValue::Nil) {
            data = data.backdrop(parse_color(v)?);
        }
    }
    if let Some(on) = get_bool(raw, "animated")? {
        data = data.animated(on);
    }
    if let Some(on) = get_bool(raw, "close_on_backdrop")? {
        data = data.close_on_backdrop(on);
    }
    Ok(data)
}

pub(crate) fn parse_tooltip(raw: &ScriptValue) -> Result<TooltipData, String> {
    // Multi-line tooltips: `text` may contain `\n`, or `lines = { "a", "b" }`
    // supplies one entry per line.
    let text = match table_get(raw, "lines") {
        Some(v) if !matches!(v, ScriptValue::Nil) => parse_string_array(v, "lines")?.join("\n"),
        _ => get_str(raw, "text")?.unwrap_or("").to_owned(),
    };
    let mut data = TooltipData::new(text);
    if let Some(on) = get_bool(raw, "visible")? {
        data = data.visible(on);
    }
    if let Some(delay) = get_f32(raw, "delay")? {
        data = data.delay(delay);
    }
    Ok(data)
}

// ---- theme tokens -----------------------------------------------------------

/// Merges Lua token fields into `tokens`. Recognises every field of
/// [`Tokens`]; wraps `{ tokens = {...} }` tables transparently.
pub(crate) fn apply_tokens(tokens: &mut Tokens, table: &ScriptValue) -> Result<(), String> {
    macro_rules! color_token {
        ($field:ident) => {
            if let Some(v) = table_get(table, stringify!($field)) {
                if !matches!(v, ScriptValue::Nil) {
                    tokens.$field = parse_color(v)?;
                }
            }
        };
    }
    macro_rules! num_token {
        ($field:ident) => {
            if let Some(v) = table_get(table, stringify!($field)) {
                if !matches!(v, ScriptValue::Nil) {
                    tokens.$field = value_f32(v, stringify!($field))?;
                }
            }
        };
    }
    color_token!(background);
    color_token!(surface);
    color_token!(surface_alt);
    color_token!(primary);
    color_token!(primary_hover);
    color_token!(primary_pressed);
    color_token!(text);
    color_token!(text_muted);
    color_token!(border);
    color_token!(accent);
    color_token!(focus_ring);
    color_token!(disabled_bg);
    color_token!(disabled_text);
    if let Some(family) = get_str(table, "font_family")? {
        tokens.font_family = family.to_owned();
    }
    num_token!(font_size_small);
    num_token!(font_size_body);
    num_token!(font_size_title);
    num_token!(spacing_xs);
    num_token!(spacing_sm);
    num_token!(spacing_md);
    num_token!(spacing_lg);
    num_token!(radius_small);
    num_token!(radius_medium);
    num_token!(radius_large);
    // A nested `tokens = { ... }` table is merged on top of the outer fields.
    if let Some(inner) = table_get(table, "tokens") {
        if inner.as_table().is_some() {
            apply_tokens(tokens, inner)?;
        }
    }
    Ok(())
}

/// Parses a theme patch table into a full [`Theme`] applied on top of `base`.
pub(crate) fn apply_theme(base: &Theme, table: &ScriptValue) -> Result<Theme, String> {
    let mut theme = base.clone();
    apply_tokens(&mut theme.tokens, table)?;
    Ok(theme)
}
