//! HUD and inventory panel widgets (wave 19, UI/HUD).
//!
//! Two retained-layout screens built on [`UiTree`] + the existing widget
//! primitives (`view` / `text` / `button` / `virtual_list`):
//!
//! * [`build_hud`] — vitals panel (HP / stamina bars with colour by ratio and
//!   text), ammo / money readouts, crosshair, damage flash overlay, transient
//!   event popups and a key-hint bar;
//! * [`build_inventory`] — inventory panel: title bar with wallet, virtualised
//!   item list (name, count, weight, equipped mark; selected / hover row
//!   highlight; wheel scrolling), detail line of the selected item, total
//!   weight readout, `Use` / `Close` buttons and key hints.
//!
//! Everything here is plain `gwe-ui` (no platform/game dependency): the
//! application (`gwe-app`) feeds the POD models ([`HudModel`],
//! [`InventoryModel`]) from live gameplay state and maps key / pointer input
//! onto [`InventoryNav`] and [`UiTree::handle_event`].
//!
//! Anchors are resolved against `parent`'s rect, so pass `tree.root()`
//! (the viewport-sized root) as `parent` to place HUD elements on screen.
//!
//! All HUD / inventory text uses one font size (14 dp): [`TextShaper`] keeps
//! one 1024² glyph atlas page per distinct pixel size, so a single size adds
//! no extra atlas pages (and therefore no extra GPU texture uploads) to the
//! host UI pass. Hierarchy comes from weight, colour and layout instead.

use crate::style::{Color, TextAlign, TextWrap};
use crate::tree::{
    AlignItems, Anchor, AnchorH, AnchorV, JustifyContent, NodeId, NodeProps, UiTree,
};
use crate::units::Dimension;
use crate::widgets::VirtualListData;

/// Default outer margin of HUD elements in `dp`.
pub const HUD_MARGIN: f32 = 24.0;

/// Maximum number of transient popups drawn by [`build_hud`].
pub const MAX_POPUPS: usize = 4;

/// Height of one inventory list row in `dp`.
pub const INVENTORY_ROW_HEIGHT: f32 = 28.0;

// Palette (`#rrggbb` equivalents of the HUD demo colours).
const PANEL_BG: Color = Color::from_rgba8(12, 14, 19, 204);
const PANEL_BG_OPAQUE: Color = Color::from_rgba8(12, 14, 19, 242);
const PANEL_BORDER: Color = Color::from_rgba8(57, 64, 77, 255);
const LIST_BG: Color = Color::from_rgba8(16, 19, 26, 255);
const TEXT_COLOR: Color = Color::from_rgba8(230, 234, 240, 255);
const TEXT_MUTED: Color = Color::from_rgba8(148, 156, 170, 255);
const MONEY_COLOR: Color = Color::from_rgba8(224, 192, 96, 255);
const STAMINA_COLOR: Color = Color::from_rgba8(74, 163, 224, 255);
const HP_HIGH: Color = Color::from_rgba8(91, 215, 91, 255);
const HP_MID: Color = Color::from_rgba8(224, 176, 64, 255);
const HP_LOW: Color = Color::from_rgba8(224, 80, 80, 255);
const POPUP_COLOR: Color = Color::from_rgba8(216, 232, 255, 255);
const FLASH_COLOR: Color = Color::from_rgba8(255, 32, 32, 255);

fn clamp01(v: f32) -> f32 {
    if !v.is_finite() {
        return 0.0;
    }
    v.clamp(0.0, 1.0)
}

/// HP bar colour by health ratio (green > 50 %, yellow > 25 %, red below).
pub fn hp_color(ratio: f32) -> Color {
    let r = clamp01(ratio);
    if r > 0.5 {
        HP_HIGH
    } else if r > 0.25 {
        HP_MID
    } else {
        HP_LOW
    }
}

/// Formats a wallet amount with thin spaces every 3 digits (`12345` ->
/// `"12 345"`).
pub fn format_money(value: i64) -> String {
    let negative = value < 0;
    let digits = value.unsigned_abs().to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3 + 1);
    for (i, ch) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i) % 3 == 0 {
            out.push(' ');
        }
        out.push(ch);
    }
    if negative {
        format!("-{out}")
    } else {
        out
    }
}

/// Formats kilograms with one decimal (`"3.5 kg"`).
pub fn format_weight(kg: f32) -> String {
    let kg = if kg.is_finite() { kg.max(0.0) } else { 0.0 };
    format!("{kg:.1} kg")
}

/// Item kind tag shown in front of a row name (icon placeholder, since the
/// UI core has no inventory icon atlas yet).
pub fn kind_tag(kind: &str) -> &'static str {
    match kind.to_ascii_lowercase().as_str() {
        "weapon" => "W",
        "ammo" => "A",
        "outfit" => "O",
        "item" => "I",
        _ => "?",
    }
}

/// One key hint (`key` + `label`, e.g. `TAB` / `Inventory`).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct HintItem {
    pub key: String,
    pub label: String,
}

impl HintItem {
    pub fn new(key: impl Into<String>, label: impl Into<String>) -> Self {
        Self {
            key: key.into(),
            label: label.into(),
        }
    }

    /// Single-line caption: `"TAB Inventory"`.
    pub fn caption(&self) -> String {
        if self.label.is_empty() {
            self.key.clone()
        } else if self.key.is_empty() {
            self.label.clone()
        } else {
            format!("{} {}", self.key, self.label)
        }
    }
}

/// HUD state model (vitals, readouts, transient effects).
#[derive(Clone, Debug, PartialEq)]
pub struct HudModel {
    pub hp: f32,
    pub max_hp: f32,
    pub stamina: f32,
    pub max_stamina: f32,
    pub ammo: u32,
    pub max_ammo: u32,
    pub money: i64,
    /// Full-screen damage flash strength in `0..=1` (`<= 0.01` = hidden).
    pub damage_flash: f32,
    /// Transient popups, newest last (only the last [`MAX_POPUPS`] are drawn).
    pub popups: Vec<String>,
    /// Key hints shown in the bottom hint bar.
    pub hints: Vec<HintItem>,
    /// Draw the centre crosshair (hidden while a panel is open).
    pub crosshair: bool,
}

impl Default for HudModel {
    fn default() -> Self {
        Self {
            hp: 100.0,
            max_hp: 100.0,
            stamina: 100.0,
            max_stamina: 100.0,
            ammo: 0,
            max_ammo: 30,
            money: 0,
            damage_flash: 0.0,
            popups: Vec::new(),
            hints: Vec::new(),
            crosshair: true,
        }
    }
}

impl HudModel {
    /// HP fraction in `0..=1`.
    pub fn hp_ratio(&self) -> f32 {
        let max = self.max_hp.max(1.0);
        clamp01(self.hp / max)
    }

    /// Stamina fraction in `0..=1`.
    pub fn stamina_ratio(&self) -> f32 {
        let max = self.max_stamina.max(1.0);
        clamp01(self.stamina / max)
    }

    /// `"HP 80 / 100"`.
    pub fn hp_text(&self) -> String {
        format!("HP {:.0} / {:.0}", self.hp.max(0.0), self.max_hp.max(0.0))
    }

    /// `"AMMO 8 / 30"`.
    pub fn ammo_text(&self) -> String {
        format!("AMMO {} / {}", self.ammo, self.max_ammo)
    }

    /// `"12 345 RUB"`.
    pub fn money_text(&self) -> String {
        format!("{} RUB", format_money(self.money))
    }
}

/// Node ids created by [`build_hud`] (for hit-testing / runtime updates).
#[derive(Clone, Debug, PartialEq)]
pub struct HudNodes {
    pub damage_flash: Option<NodeId>,
    pub hp_bar: NodeId,
    pub hp_fill: NodeId,
    pub hp_text: NodeId,
    pub stamina_bar: NodeId,
    pub stamina_fill: NodeId,
    pub ammo_panel: NodeId,
    pub ammo_text: NodeId,
    pub money_text: NodeId,
    /// Crosshair quads (dot + horizontal + vertical bar); empty when hidden.
    pub crosshair: Vec<NodeId>,
    /// Popup text nodes, newest last.
    pub popup_nodes: Vec<NodeId>,
    /// Hint bar container and its per-hint text nodes.
    pub hint_bar: Option<NodeId>,
    pub hint_nodes: Vec<NodeId>,
}

/// Builds the HUD into `parent` (normally `tree.root()`).
pub fn build_hud(tree: &mut UiTree, parent: NodeId, model: &HudModel) -> HudNodes {
    // ---- damage flash (full-screen red overlay) ------------------------
    let damage_flash = if model.damage_flash > 0.01 {
        let alpha = (clamp01(model.damage_flash) * 130.0).round() as u8;
        Some(tree.view(
            parent,
            NodeProps::new()
                .anchor(Anchor::new(AnchorH::Stretch, AnchorV::Stretch))
                .background(FLASH_COLOR.with_alpha(f32::from(alpha) / 255.0))
                .pointer_events(false),
        ))
    } else {
        None
    };

    // ---- HP bar --------------------------------------------------------
    let hp_ratio = model.hp_ratio();
    let hp_bar = tree.view(
        parent,
        NodeProps::new()
            .anchor(Anchor::top_left().with_offset(HUD_MARGIN, 22.0))
            .size(Dimension::dp(280.0), Dimension::dp(24.0))
            .background(PANEL_BG)
            .border(PANEL_BORDER, 1.0)
            .radius(4.0)
            .pointer_events(false),
    );
    let hp_fill = tree.view(
        parent,
        NodeProps::new()
            .anchor(Anchor::top_left().with_offset(HUD_MARGIN + 3.0, 25.0))
            .size(
                Dimension::dp((274.0 * hp_ratio).max(2.0)),
                Dimension::dp(18.0),
            )
            .background(hp_color(hp_ratio))
            .radius(3.0)
            .pointer_events(false),
    );
    let hp_text = tree.text(
        parent,
        model.hp_text(),
        NodeProps::new()
            .anchor(Anchor::top_left().with_offset(HUD_MARGIN + 10.0, 25.0))
            .font_size(14.0)
            .font_weight(700)
            .text_color(TEXT_COLOR)
            .pointer_events(false),
    );

    // ---- stamina bar ---------------------------------------------------
    let stamina_ratio = model.stamina_ratio();
    let stamina_bar = tree.view(
        parent,
        NodeProps::new()
            .anchor(Anchor::top_left().with_offset(HUD_MARGIN, 52.0))
            .size(Dimension::dp(220.0), Dimension::dp(10.0))
            .background(PANEL_BG)
            .border(PANEL_BORDER, 1.0)
            .radius(3.0)
            .pointer_events(false),
    );
    let stamina_fill = tree.view(
        parent,
        NodeProps::new()
            .anchor(Anchor::top_left().with_offset(HUD_MARGIN + 2.0, 54.0))
            .size(
                Dimension::dp((216.0 * stamina_ratio).max(2.0)),
                Dimension::dp(6.0),
            )
            .background(STAMINA_COLOR)
            .radius(2.0)
            .pointer_events(false),
    );

    // ---- ammo / money panel (bottom right) -----------------------------
    let ammo_panel = tree.view(
        parent,
        NodeProps::new()
            .anchor(Anchor::bottom_right().with_offset(HUD_MARGIN, HUD_MARGIN))
            .size(Dimension::dp(270.0), Dimension::dp(56.0))
            .row()
            .gap(14.0)
            .align_items(AlignItems::Center)
            .padding(10.0)
            .background(PANEL_BG)
            .border(PANEL_BORDER, 1.0)
            .radius(6.0)
            .pointer_events(false),
    );
    let ammo_text = tree.text(
        ammo_panel,
        model.ammo_text(),
        NodeProps::new()
            .font_size(14.0)
            .font_weight(700)
            .text_color(TEXT_COLOR),
    );
    let money_text = tree.text(
        ammo_panel,
        model.money_text(),
        NodeProps::new()
            .grow(1.0)
            .font_size(14.0)
            .text_color(MONEY_COLOR)
            .text_align(TextAlign::Right)
            .text_wrap(TextWrap::NoWrap),
    );

    // ---- crosshair -----------------------------------------------------
    let mut crosshair = Vec::new();
    if model.crosshair && model.damage_flash <= 0.99 {
        crosshair.push(tree.view(
            parent,
            NodeProps::new()
                .anchor(Anchor::center())
                .size(Dimension::dp(4.0), Dimension::dp(4.0))
                .background(Color::from_rgba8(242, 242, 242, 204))
                .radius(2.0)
                .pointer_events(false),
        ));
        crosshair.push(tree.view(
            parent,
            NodeProps::new()
                .anchor(Anchor::center())
                .size(Dimension::dp(18.0), Dimension::dp(2.0))
                .background(Color::from_rgba8(242, 242, 242, 153))
                .pointer_events(false),
        ));
        crosshair.push(tree.view(
            parent,
            NodeProps::new()
                .anchor(Anchor::center())
                .size(Dimension::dp(2.0), Dimension::dp(18.0))
                .background(Color::from_rgba8(242, 242, 242, 153))
                .pointer_events(false),
        ));
    }

    // ---- transient popups (bottom centre, newest at the bottom) --------
    let mut popup_nodes = Vec::new();
    let start = model.popups.len().saturating_sub(MAX_POPUPS);
    for (slot, text) in model.popups[start..].iter().rev().enumerate() {
        popup_nodes.push(tree.text(
            parent,
            text.clone(),
            NodeProps::new()
                .anchor(
                    Anchor::new(AnchorH::Center, AnchorV::Bottom)
                        .with_offset(0.0, 120.0 + slot as f32 * 26.0),
                )
                .font_size(14.0)
                .font_weight(700)
                .text_color(POPUP_COLOR)
                .pointer_events(false),
        ));
    }

    // ---- key hints (bottom centre) -------------------------------------
    let (hint_bar, hint_nodes) = if model.hints.is_empty() {
        (None, Vec::new())
    } else {
        let bar = tree.view(
            parent,
            NodeProps::new()
                .anchor(Anchor::new(AnchorH::Center, AnchorV::Bottom).with_offset(0.0, 18.0))
                .row()
                .gap(16.0)
                .align_items(AlignItems::Center)
                .padding_xy(12.0, 6.0)
                .background(PANEL_BG)
                .border(PANEL_BORDER, 1.0)
                .radius(4.0)
                .pointer_events(false),
        );
        let mut items = Vec::with_capacity(model.hints.len());
        for hint in &model.hints {
            items.push(tree.text(
                bar,
                hint.caption(),
                NodeProps::new()
                    .font_size(14.0)
                    .text_color(TEXT_MUTED)
                    .text_wrap(TextWrap::NoWrap),
            ));
        }
        (Some(bar), items)
    };

    HudNodes {
        damage_flash,
        hp_bar,
        hp_fill,
        hp_text,
        stamina_bar,
        stamina_fill,
        ammo_panel,
        ammo_text,
        money_text,
        crosshair,
        popup_nodes,
        hint_bar,
        hint_nodes,
    }
}

/// One inventory row.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct InventoryRow {
    /// Item config section (`bread`, `wpn_ak74`, ...).
    pub section: String,
    /// Display name (`inv_name` / fallback to the section).
    pub name: String,
    /// Stack size.
    pub count: u32,
    /// Total stack weight in kg (`weight * count`).
    pub weight: f32,
    /// Item kind (`weapon` / `ammo` / `outfit` / `item`); selects the icon tag.
    pub kind: String,
    /// Item is currently equipped (slot item / outfit).
    pub equipped: bool,
}

impl InventoryRow {
    pub fn new(section: impl Into<String>, name: impl Into<String>, count: u32) -> Self {
        Self {
            section: section.into(),
            name: name.into(),
            count,
            weight: 0.0,
            kind: String::new(),
            equipped: false,
        }
    }

    pub fn weight(mut self, kg: f32) -> Self {
        self.weight = kg;
        self
    }

    pub fn kind(mut self, kind: impl Into<String>) -> Self {
        self.kind = kind.into();
        self
    }

    pub fn equipped(mut self, on: bool) -> Self {
        self.equipped = on;
        self
    }

    /// Single-line row label: `"[W] AK-74  x1  3.5 kg (E)"`.
    pub fn label(&self) -> String {
        let mut s = format!(
            "[{}] {}  x{}  {}",
            kind_tag(&self.kind),
            if self.name.is_empty() {
                &self.section
            } else {
                &self.name
            },
            self.count,
            format_weight(self.weight)
        );
        if self.equipped {
            s.push_str("  (E)");
        }
        s
    }
}

/// Inventory panel state model.
#[derive(Clone, Debug, PartialEq)]
pub struct InventoryModel {
    pub title: String,
    pub rows: Vec<InventoryRow>,
    /// Selected row index (clamped to the row count; `0` when empty).
    pub selected: usize,
    /// Vertical scroll offset of the list in `dp`.
    pub offset: f32,
    pub money: i64,
    pub total_weight: f32,
    /// Weight capacity shown next to the total (`0` = hidden).
    pub max_weight: f32,
    /// Status / hint line under the list.
    pub status: String,
    pub hints: Vec<HintItem>,
}

impl Default for InventoryModel {
    fn default() -> Self {
        Self {
            title: "INVENTORY".to_owned(),
            rows: Vec::new(),
            selected: 0,
            offset: 0.0,
            money: 0,
            total_weight: 0.0,
            max_weight: 0.0,
            status: String::new(),
            hints: Vec::new(),
        }
    }
}

impl InventoryModel {
    /// Row labels for the virtual list.
    pub fn labels(&self) -> Vec<String> {
        self.rows.iter().map(InventoryRow::label).collect()
    }

    /// Selected row (clamped).
    pub fn selected_row(&self) -> Option<&InventoryRow> {
        if self.rows.is_empty() {
            None
        } else {
            self.rows.get(self.selected.min(self.rows.len() - 1))
        }
    }

    /// `"1.5 / 50.0 kg"` (or `"1.5 kg"` when no capacity is set).
    pub fn weight_text(&self) -> String {
        if self.max_weight > 0.0 {
            format!(
                "{} / {}",
                format_weight(self.total_weight),
                format_weight(self.max_weight)
            )
        } else {
            format_weight(self.total_weight)
        }
    }

    /// Detail line of the selected row (`"bread x2 - 0.6 kg - item"`).
    pub fn detail_text(&self) -> String {
        match self.selected_row() {
            Some(row) => format!(
                "{} x{} - {} - {}{}",
                if row.name.is_empty() {
                    &row.section
                } else {
                    &row.name
                },
                row.count,
                format_weight(row.weight),
                if row.kind.is_empty() { "item" } else { &row.kind },
                if row.equipped { " - equipped" } else { "" }
            ),
            None => "Inventory is empty".to_owned(),
        }
    }
}

/// Node ids created by [`build_inventory`].
#[derive(Clone, Debug, PartialEq)]
pub struct InventoryNodes {
    pub panel: NodeId,
    pub title: NodeId,
    pub money_text: NodeId,
    pub list: NodeId,
    pub detail: NodeId,
    pub weight_text: NodeId,
    pub status: NodeId,
    pub use_button: NodeId,
    pub close_button: NodeId,
    pub hint_nodes: Vec<NodeId>,
}

/// Builds the inventory panel into `parent` (normally `tree.root()`); the
/// panel is centred on the viewport and drawn above the HUD.
pub fn build_inventory(tree: &mut UiTree, parent: NodeId, model: &InventoryModel) -> InventoryNodes {
    let panel = tree.view(
        parent,
        NodeProps::new()
            .anchor(Anchor::center())
            .size(Dimension::dp(640.0), Dimension::dp(440.0))
            .column()
            .gap(10.0)
            .padding(16.0)
            .background(PANEL_BG_OPAQUE)
            .border(PANEL_BORDER, 1.0)
            .radius(8.0),
    );

    // ---- header: title + wallet ----------------------------------------
    let header = tree.view(
        panel,
        NodeProps::new()
            .row()
            .gap(12.0)
            .align_items(AlignItems::Center)
            .height(Dimension::dp(32.0))
            .shrink(0.0),
    );
    let title = tree.text(
        header,
        model.title.clone(),
        NodeProps::new()
            .grow(1.0)
            .font_size(14.0)
            .font_weight(700)
            .text_color(TEXT_COLOR),
    );
    let money_text = tree.text(
        header,
        format!("{} RUB", format_money(model.money)),
        NodeProps::new()
            .font_size(14.0)
            .font_weight(700)
            .text_color(MONEY_COLOR)
            .text_align(TextAlign::Right)
            .text_wrap(TextWrap::NoWrap),
    );

    // ---- virtualised item list -----------------------------------------
    let labels = model.labels();
    let selected = if labels.is_empty() {
        None
    } else {
        Some(model.selected.min(labels.len() - 1) as u32)
    };
    let list_data = VirtualListData::new(labels.clone(), INVENTORY_ROW_HEIGHT)
        .selected(selected)
        .offset(model.offset)
        .overscan(2)
        .font_size(14.0);
    let list = tree.virtual_list(
        panel,
        list_data,
        NodeProps::new()
            .grow(1.0)
            .width(Dimension::pct(100.0))
            .min_height(Dimension::dp(160.0))
            .background(LIST_BG)
            .border(PANEL_BORDER, 1.0)
            .radius(4.0),
    );

    // ---- selected item detail + weight ---------------------------------
    let detail_row = tree.view(
        panel,
        NodeProps::new()
            .row()
            .gap(10.0)
            .align_items(AlignItems::Center)
            .height(Dimension::dp(24.0))
            .shrink(0.0),
    );
    let detail = tree.text(
        detail_row,
        model.detail_text(),
        NodeProps::new()
            .grow(1.0)
            .font_size(14.0)
            .font_weight(700)
            .text_color(TEXT_COLOR)
            .ellipsis(true)
            .max_lines(1)
            .text_wrap(TextWrap::NoWrap),
    );
    let weight_text = tree.text(
        detail_row,
        model.weight_text(),
        NodeProps::new()
            .font_size(14.0)
            .text_color(TEXT_MUTED)
            .text_align(TextAlign::Right)
            .text_wrap(TextWrap::NoWrap),
    );

    let status = tree.text(
        panel,
        if model.status.is_empty() {
            " ".to_owned()
        } else {
            model.status.clone()
        },
        NodeProps::new()
            .font_size(14.0)
            .text_color(TEXT_MUTED)
            .height(Dimension::dp(18.0))
            .shrink(0.0)
            .ellipsis(true)
            .max_lines(1)
            .text_wrap(TextWrap::NoWrap),
    );

    // ---- action buttons ------------------------------------------------
    let buttons = tree.view(
        panel,
        NodeProps::new()
            .row()
            .gap(10.0)
            .align_items(AlignItems::Center)
            .justify_content(JustifyContent::End)
            .height(Dimension::dp(34.0))
            .shrink(0.0),
    );
    let use_button = tree.button(
        buttons,
        "Use",
        NodeProps::new()
            .size(Dimension::dp(140.0), Dimension::dp(32.0))
            .font_size(14.0),
    );
    let close_button = tree.button(
        buttons,
        "Close",
        NodeProps::new()
            .size(Dimension::dp(120.0), Dimension::dp(32.0))
            .font_size(14.0),
    );

    // ---- key hints -----------------------------------------------------
    let mut hint_nodes = Vec::new();
    if !model.hints.is_empty() {
        let hints = tree.view(
            panel,
            NodeProps::new()
                .row()
                .gap(14.0)
                .align_items(AlignItems::Center)
                .height(Dimension::dp(18.0))
                .shrink(0.0),
        );
        for hint in &model.hints {
            hint_nodes.push(tree.text(
                hints,
                hint.caption(),
                NodeProps::new()
                    .font_size(14.0)
                    .text_color(TEXT_MUTED)
                    .text_wrap(TextWrap::NoWrap),
            ));
        }
    }

    InventoryNodes {
        panel,
        title,
        money_text,
        list,
        detail,
        weight_text,
        status,
        use_button,
        close_button,
        hint_nodes,
    }
}

/// Keyboard navigation helper of the inventory list.
#[derive(Clone, Copy, Debug, Default)]
pub struct InventoryNav;

impl InventoryNav {
    /// Moves `current` by `delta` rows inside `0..len` (wrapping is not
    /// applied; an empty list yields `None`).
    pub fn step(current: Option<usize>, len: usize, delta: i32) -> Option<usize> {
        if len == 0 {
            return None;
        }
        let cur = current.unwrap_or(0) as i32;
        let next = (cur + delta).clamp(0, len as i32 - 1);
        Some(next as usize)
    }

    /// First (`Home`) / last (`End`) row.
    pub fn edge(len: usize, end: bool) -> Option<usize> {
        if len == 0 {
            None
        } else if end {
            Some(len - 1)
        } else {
            Some(0)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn money_and_weight_formatting() {
        assert_eq!(format_money(0), "0");
        assert_eq!(format_money(999), "999");
        assert_eq!(format_money(1000), "1 000");
        assert_eq!(format_money(12345), "12 345");
        assert_eq!(format_money(1234567), "1 234 567");
        assert_eq!(format_money(-2500), "-2 500");
        assert_eq!(format_weight(3.456), "3.5 kg");
        assert_eq!(format_weight(f32::NAN), "0.0 kg");
    }

    #[test]
    fn hud_model_ratios_and_texts() {
        let m = HudModel {
            hp: 20.0,
            max_hp: 80.0,
            stamina: 30.0,
            max_stamina: 60.0,
            ammo: 8,
            max_ammo: 30,
            money: 12345,
            ..HudModel::default()
        };
        assert!((m.hp_ratio() - 0.25).abs() < 1e-6);
        assert!((m.stamina_ratio() - 0.5).abs() < 1e-6);
        assert_eq!(m.hp_text(), "HP 20 / 80");
        assert_eq!(m.ammo_text(), "AMMO 8 / 30");
        assert_eq!(m.money_text(), "12 345 RUB");
        // Clamped ratios and zero max values never divide by zero.
        let z = HudModel {
            hp: 50.0,
            max_hp: 0.0,
            ..HudModel::default()
        };
        assert!((z.hp_ratio() - 1.0).abs() < 1e-6);
        assert_eq!(hp_color(0.9), HP_HIGH);
        assert_eq!(hp_color(0.5), HP_MID);
        assert_eq!(hp_color(0.1), HP_LOW);
    }

    #[test]
    fn row_label_and_detail() {
        let row = InventoryRow::new("wpn_pm", "PMm", 1)
            .weight(0.7)
            .kind("weapon")
            .equipped(true);
        assert_eq!(row.label(), "[W] PMm  x1  0.7 kg  (E)");
        let mut model = InventoryModel::default();
        assert_eq!(model.detail_text(), "Inventory is empty");
        assert_eq!(model.weight_text(), "0.0 kg");
        model.rows.push(InventoryRow::new("bread", "bread", 2).weight(0.6).kind("item"));
        model.total_weight = 0.6;
        model.max_weight = 50.0;
        assert_eq!(model.detail_text(), "bread x2 - 0.6 kg - item");
        assert_eq!(model.weight_text(), "0.6 kg / 50.0 kg");
        assert_eq!(model.labels().len(), 1);
    }

    #[test]
    fn inventory_nav_steps_and_clamps() {
        assert_eq!(InventoryNav::step(None, 0, 1), None);
        assert_eq!(InventoryNav::step(Some(0), 3, 1), Some(1));
        assert_eq!(InventoryNav::step(Some(2), 3, 1), Some(2));
        assert_eq!(InventoryNav::step(Some(0), 3, -1), Some(0));
        assert_eq!(InventoryNav::step(Some(1), 3, -1), Some(0));
        assert_eq!(InventoryNav::edge(0, true), None);
        assert_eq!(InventoryNav::edge(4, false), Some(0));
        assert_eq!(InventoryNav::edge(4, true), Some(3));
    }
}
