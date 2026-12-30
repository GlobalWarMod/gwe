//! Rust-side HUD + inventory screen of the app (wave 19, UI/HUD).
//!
//! [`HudApp`] builds a retained `gwe-ui` screen ([`gwe_ui::hud::build_hud`] +
//! [`gwe_ui::hud::build_inventory`]) from the live shared gameplay state â€” the
//! same `SharedActor` / `SharedInventory` / `SharedItems` handles that back the
//! Lua `gwe.actor.*` / `gwe.inventory.*` / `gwe.items.*` API â€” and feeds the
//! draw list into the `--ui-lua` UI pass (`ui_lua_app` appends it after the
//! Lua screen: same `UiFrame`, SDF rounded quads and glyph atlas).
//!
//! Interaction (`--play`):
//! * `Tab` / `I` â€” toggle the inventory panel;
//! * `Up` / `Down` â€” move the selection;
//! * `Enter` / `Space` — use/select the highlighted item (recognized healing
//!   consumables use effects defined in their item section; other
//!   items and kinds are reported as selected and stay in the inventory);
//! * `Escape` â€” close the panel;
//! * pointer move / click / wheel â€” hover, row select, `Use` / `Close`
//!   buttons and list scrolling (the HUD itself never intercepts input).
//!
//! Transient HUD effects are derived from state deltas: an HP drop flashes
//! the screen and pushes a `-N HP` popup, inventory stack / wallet changes
//! push `+ item xN` / `+N RUB` popups.

use std::sync::Arc;
use std::time::Instant;

use gwe_lua_api::{SharedActor, SharedEquipment, SharedInventory, SharedItems};
use gwe_ui::hud::{
    build_hud, build_inventory, format_money, HintItem, HudModel, HudNodes, InventoryModel,
    InventoryNav, InventoryNodes, InventoryRow, MAX_POPUPS,
};
use gwe_ui::style::{Color, TextWrap};
use gwe_ui::tree::{AlignItems, Anchor, AnchorH, AnchorV, NodeProps};
use gwe_ui::{
    LayoutEngine, TextShaper, Theme, UiAction, UiDrawList, UiEvent, UiKey, UiLayout, UiTree,
};
use gwe_ui_xray::StringTable;

/// Lifetime of a transient popup in seconds.
pub const POPUP_TTL: f32 = 2.5;
/// Base carry limit in kg — the single source [`gwe_items::BASE_MAX_WEIGHT`]
/// (`50 kg`, the same base the equipment layer and `TradeMarket` use; an
/// equipped outfit adds its bonus on top). The inventory header shows the live
/// limit from the equipment stats (`50 kg + outfit bonus`), not this constant.
pub const MAX_WEIGHT: f32 = gwe_items::BASE_MAX_WEIGHT;
/// Formats the network HUD badge of an active session: role, link state, peers `N/M`, smoothed
/// RTT (`ping`) and the transport drop counter. Finite numbers only (NaN/negative → `0`).
pub fn format_net_indicator(indicator: &crate::net_app::intents::NetIndicator) -> String {
    let role = if indicator.is_host { "host" } else { "client" };
    let state = if indicator.connected {
        "connected"
    } else {
        "connecting"
    };
    let rtt = if indicator.rtt_ms.is_finite() {
        indicator.rtt_ms.max(0.0)
    } else {
        0.0
    };
    format!(
        "NET {role} {state} | peers {}/{} | ping {rtt:.1} ms | drops {}",
        indicator.peers, indicator.max_clients, indicator.drops
    )
}

// HUD chrome texts (Russian, the project UI language). `gwe-app` has no own
// localization keys/table for the HUD chrome yet; item names and popups are
// resolved through the game string table, these labels are plain constants
// until the HUD gets its own l10n ids.
const TEXT_INVENTORY: &str = "ИНВЕНТАРЬ";
const TEXT_SELECT_ITEM: &str = "Выберите предмет";
const TEXT_INVENTORY_EMPTY: &str = "Инвентарь пуст";
const TEXT_HINT_INVENTORY: &str = "Инвентарь";
const TEXT_HINT_SELECT: &str = "Выбор";
const TEXT_HINT_USE: &str = "Использовать";
const TEXT_HINT_CLOSE: &str = "Закрыть";
/// Snapshot of the gameplay values the HUD was last built from.
///
/// Only the scalar vitals are read every frame (no heap allocation); the
/// inventory stacks are refreshed only when [`SharedInventory::revision`]
/// changes, and equipment changes are detected through
/// [`SharedEquipment::revision`].
#[derive(Clone, Debug, Default)]
struct Observed {
    hp: f32,
    max_hp: f32,
    stamina: f32,
    max_stamina: f32,
    ammo: u32,
    max_ammo: u32,
    money: i64,
    /// Inventory revision the `stacks` snapshot was taken at.
    stacks_rev: u64,
    /// Equipment revision of the last observation.
    equipment_rev: u64,
    stacks: Vec<(String, u32)>,
}

impl Observed {
    /// Reads the scalar actor vitals + the change counters (no allocation).
    fn vitals(
        actor: &SharedActor,
        inventory: &SharedInventory,
        equipment: &SharedEquipment,
    ) -> Self {
        let snap = actor.snapshot();
        Self {
            hp: snap.hp,
            max_hp: snap.max_hp,
            stamina: snap.stamina,
            max_stamina: snap.max_stamina,
            ammo: snap.ammo,
            max_ammo: snap.max_ammo,
            money: snap.money,
            stacks_rev: inventory.revision(),
            equipment_rev: equipment.revision(),
            stacks: Vec::new(),
        }
    }

    fn values_equal(&self, other: &Self) -> bool {
        (self.hp - other.hp).abs() < 1e-4
            && (self.max_hp - other.max_hp).abs() < 1e-4
            && (self.stamina - other.stamina).abs() < 1e-4
            && (self.max_stamina - other.max_stamina).abs() < 1e-4
            && self.ammo == other.ammo
            && self.max_ammo == other.max_ammo
            && self.money == other.money
    }
}

/// HUD feedback derived from one state delta.
struct Transients {
    flash_add: f32,
    popups: Vec<String>,
}

/// Localized display name of an item section: the game string table entry of
/// its `inv_name` localization id, falling back to the id itself and then to
/// the section name when the registry does not know the item.
fn display_name(items: &SharedItems, strings: Option<&StringTable>, section: &str) -> String {
    let name_id = items
        .registry()
        .get(section)
        .map(|d| d.name_id.as_str())
        .filter(|s| !s.is_empty());
    match name_id {
        Some(id) => match strings.and_then(|table| table.resolve(id)) {
            Some(localized) => localized.to_owned(),
            None => id.to_owned(),
        },
        None => section.to_owned(),
    }
}

/// Turns state deltas into HUD feedback (damage flash, popups).
///
/// Free function over borrowed observations: the caller moves the previous
/// observation out with `std::mem::replace` instead of cloning it.
fn derive_transients(
    prev: &Observed,
    cur: &Observed,
    items: &SharedItems,
    strings: Option<&StringTable>,
) -> Transients {
    let mut out = Transients {
        flash_add: 0.0,
        popups: Vec::new(),
    };
    if cur.hp + 0.01 < prev.hp {
        let dmg = prev.hp - cur.hp;
        out.flash_add = 0.55 + dmg / 100.0;
        out.popups.push(format!("-{:.0} HP", dmg.max(1.0)));
    } else if cur.hp > prev.hp + 0.01 {
        out.popups.push(format!("+{:.0} HP", cur.hp - prev.hp));
    }
    let money_delta = cur.money - prev.money;
    if money_delta != 0 {
        let sign = if money_delta > 0 { "+" } else { "-" };
        out.popups
            .push(format!("{sign}{} RUB", format_money(money_delta.abs())));
    }
    // Inventory stack deltas (`inventory.list()` keeps insertion order).
    if cur.stacks_rev != prev.stacks_rev {
        for (section, count) in &cur.stacks {
            let before = prev
                .stacks
                .iter()
                .find(|(s, _)| s == section)
                .map(|(_, c)| *c)
                .unwrap_or(0);
            if *count > before {
                out.popups.push(format!(
                    "+ {} x{}",
                    display_name(items, strings, section),
                    count - before
                ));
            }
        }
        for (section, before) in &prev.stacks {
            let now = cur
                .stacks
                .iter()
                .find(|(s, _)| s == section)
                .map(|(_, c)| *c)
                .unwrap_or(0);
            if now < *before {
                out.popups.push(format!(
                    "- {} x{}",
                    display_name(items, strings, section),
                    before - now
                ));
            }
        }
    }
    out
}

/// Quantized damage-flash strength (`0..=16`): the flash decays in real time
/// but the HUD only rebuilds when the level changes (cheap decay).
fn flash_level(flash: f32) -> u8 {
    if !flash.is_finite() {
        return 0;
    }
    (flash.clamp(0.0, 1.0) * 16.0).round() as u8
}

/// Damage flash value handed to the HUD model (quantized to the same levels
/// as [`flash_level`], so the drawn overlay never lingers half-decayed).
fn flash_to_model(flash: f32) -> f32 {
    f32::from(flash_level(flash)) / 16.0
}

/// Counters of the HUD / inventory screen layer.
#[derive(Clone, Debug, Default)]
pub struct HudStats {
    pub rebuilds: u64,
    pub redraws: u64,
    pub last_build_ms: f64,
    pub last_draw_ms: f64,
    pub vertices: usize,
    pub indices: usize,
    pub text_batches: usize,
    pub glyph_quads: usize,
    pub inventory_open: bool,
    pub rows: usize,
    pub selected: usize,
    pub popups: usize,
    pub uses: u64,
    pub toggles: u64,
}

/// HUD + inventory screen state and retained UI of the application.
pub struct HudApp {
    items: SharedItems,
    inventory: SharedInventory,
    actor: SharedActor,
    equipment: SharedEquipment,
    /// Game string table: resolves item `inv_name` ids to localized names
    /// (`None` = raw ids, e.g. synthetic test setups).
    strings: Option<Arc<StringTable>>,
    theme: Theme,
    tree: UiTree,
    engine: LayoutEngine,
    layout: Option<UiLayout>,
    user_scale: f32,
    viewport: [f32; 2],
    draw: UiDrawList,
    hud_nodes: Option<HudNodes>,
    inv_nodes: Option<InventoryNodes>,
    revision: u64,
    last_visual_rev: u64,
    // ---- UI state --------------------------------------------------------
    inventory_open: bool,
    optic_visible: bool,
    crosshair_offset: [f32; 2],
    selected: usize,
    rendered_bag: Vec<(String, Option<u64>)>,
    scroll: f32,
    status: String,
    pointer: Option<[f32; 2]>,
    // ---- transient effects ----------------------------------------------
    flash: f32,
    popups: Vec<(String, f32)>,
    detector_readout: Option<(u32, bool)>,
    // ---- gameplay observation -------------------------------------------
    last: Observed,
    first_sync: bool,
    rebuild_pending: bool,
    redraw_pending: bool,
    stats: HudStats,
    /// Wave 22C: active network session indicator (`None` offline => badge not drawn).
    net_indicator: Option<crate::net_app::intents::NetIndicator>,
    /// Formatted network badge text (empty when offline).
    net_text: String,
    grenade_stock: Option<[u32; 2]>,
}

impl HudApp {
    /// Wraps the shared gameplay handles. The HUD shares the text shaper of
    /// the host UI pass (`--ui-lua`), so it creates no extra glyph atlas
    /// pages and adds no texture uploads.
    pub fn load(items: SharedItems, inventory: SharedInventory, actor: SharedActor) -> Self {
        Self::from_parts(Theme::default(), items, inventory, actor)
    }

    /// Builds the HUD screen over an explicit theme (tests / custom font
    /// setups).
    pub fn from_parts(
        theme: Theme,
        items: SharedItems,
        inventory: SharedInventory,
        actor: SharedActor,
    ) -> Self {
        Self {
            items,
            inventory,
            actor,
            equipment: SharedEquipment::empty(),
            strings: None,
            theme,
            tree: UiTree::new(Theme::default()),
            engine: LayoutEngine::new(),
            layout: None,
            user_scale: 1.0,
            viewport: [1280.0, 720.0],
            draw: UiDrawList::new(),
            hud_nodes: None,
            inv_nodes: None,
            revision: 0,
            last_visual_rev: 0,
            inventory_open: false,
            optic_visible: false,
            crosshair_offset: [0.0; 2],
            selected: 0,
            rendered_bag: Vec::new(),
            scroll: 0.0,
            status: String::new(),
            pointer: None,
            flash: 0.0,
            popups: Vec::new(),
            detector_readout: None,
            last: Observed::default(),
            first_sync: true,
            rebuild_pending: true,
            redraw_pending: false,
            stats: HudStats::default(),
            net_indicator: None,
            net_text: String::new(),
            grenade_stock: None,
        }
    }

    /// Attaches the shared equipment state: the inventory rows mark the
    /// equipped items and the header shows `50 kg + outfit bonus` from its
    /// [`gwe_items::EquipmentStats`].
    pub fn with_equipment(mut self, equipment: SharedEquipment) -> Self {
        self.equipment = equipment;
        self
    }

    /// Attaches the game string table used to localize item names (`inv_name`
    /// ids); without it the raw localization ids are shown.
    pub fn with_strings(mut self, strings: Arc<StringTable>) -> Self {
        self.strings = Some(strings);
        self
    }

    /// Draw list of the current frame (valid after [`HudApp::sync`]).
    pub fn draw(&self) -> &UiDrawList {
        &self.draw
    }

    /// Current HUD revision: changes whenever the drawn output changed.
    pub fn revision(&self) -> u64 {
        self.revision
    }

    /// Wave 22C: sets (or clears) the network session badge shown in the top-right corner of
    /// the HUD. `None` removes the badge entirely (offline frames draw no extra nodes); a
    /// changed value schedules one rebuild.
    pub fn set_net_indicator(&mut self, indicator: Option<crate::net_app::intents::NetIndicator>) {
        // The badge prints a single decimal. Compare that same quantized
        // value before allocating text or invalidating the entire HUD.
        // f64 preserves the f32 sample exactly while multiplying by ten.
        let indicator = indicator.map(|mut value| {
            value.rtt_ms = if value.rtt_ms.is_finite() && value.rtt_ms > 0.0 {
                ((f64::from(value.rtt_ms) * 10.0).round_ties_even() / 10.0) as f32
            } else {
                0.0
            };
            value
        });
        if self.net_indicator == indicator {
            return;
        }
        self.net_text = match &indicator {
            Some(value) => format_net_indicator(value),
            None => String::new(),
        };
        self.net_indicator = indicator;
        self.mark_dirty();
    }

    /// Formatted network badge text currently drawn (`""` when offline).
    pub fn net_badge_text(&self) -> &str {
        &self.net_text
    }

    pub fn set_grenade_stock(&mut self, stock: Option<[u32; 2]>) {
        if self.grenade_stock != stock {
            self.grenade_stock = stock;
            self.mark_dirty();
        }
    }

    /// Adds the compact top-right network badge to `tree` (no nodes when offline).
    fn build_net_badge(&self, tree: &mut UiTree, root: gwe_ui::tree::NodeId) {
        if self.net_text.is_empty() {
            return;
        }
        let panel = tree.view(
            root,
            NodeProps::new()
                .anchor(Anchor::new(AnchorH::Right, AnchorV::Top).with_offset(24.0, 22.0))
                .row()
                .align_items(AlignItems::Center)
                .padding_xy(10.0, 4.0)
                .background(Color::from_rgba8(12, 14, 19, 204))
                .border(Color::from_rgba8(57, 64, 77, 255), 1.0)
                .radius(4.0)
                .pointer_events(false),
        );
        let text = if let Some([rgd5, f1]) = self.grenade_stock {
            let rgd5_name = display_name(&self.items, self.strings.as_deref(), "grenade_rgd5");
            let f1_name = display_name(&self.items, self.strings.as_deref(), "grenade_f1");
            format!("{} | {rgd5_name} ×{rgd5} | {f1_name} ×{f1}", self.net_text)
        } else {
            self.net_text.clone()
        };
        tree.text(
            panel,
            text,
            NodeProps::new()
                .font_size(14.0)
                .font_weight(700)
                .text_color(Color::from_rgba8(190, 220, 255, 255))
                .text_wrap(TextWrap::NoWrap)
                .pointer_events(false),
        );
    }

    /// Counters of the last update.
    #[allow(dead_code)]
    pub fn stats(&self) -> &HudStats {
        &self.stats
    }

    /// Inventory panel is open.
    #[allow(dead_code)]
    pub fn is_inventory_open(&self) -> bool {
        self.inventory_open
    }

    /// Opens / closes the inventory panel (does not rebuild until the next
    /// [`HudApp::sync`]).
    pub fn set_inventory_open(&mut self, open: bool) {
        if self.inventory_open != open {
            self.inventory_open = open;
            if open {
                self.status = TEXT_SELECT_ITEM.to_owned();
            }
            self.mark_dirty();
        }
    }

    /// Selected inventory row.
    #[allow(dead_code)]
    pub fn selected(&self) -> usize {
        self.selected
    }

    /// Mutable UI state saved in a world save (plan 44A): inventory panel
    /// open flag, selected row and scroll offset.
    pub fn save_ui_state(&self) -> (bool, usize, f32) {
        (self.inventory_open, self.selected, self.scroll)
    }

    /// Restores the UI state written by [`Self::save_ui_state`] (the derived
    /// HUD values come from the shared actor / inventory / equipment handles
    /// restored by their own sections; the next sync rebuilds the panel).
    pub fn restore_ui_state(&mut self, open: bool, selected: usize, scroll: f32) {
        self.inventory_open = open;
        self.selected = selected;
        self.scroll = if scroll.is_finite() { scroll.max(0.0) } else { 0.0 };
        if open {
            self.status = TEXT_SELECT_ITEM.to_owned();
        }
        self.mark_dirty();
    }

    /// One-line report for the app summary.
    pub fn report_line(&self) -> String {
        let s = &self.stats;
        format!(
            "hud: {} rebuilds {} redraws | last build {:.2} ms draw {:.2} ms | {} vertices, {} indices, {} text batches, {} glyph quads | inventory {} ({} rows, selected {}, {} use(s), {} toggle(s)) | {} popup(s) | revision {}",
            s.rebuilds,
            s.redraws,
            s.last_build_ms,
            s.last_draw_ms,
            s.vertices,
            s.indices,
            s.text_batches,
            s.glyph_quads,
            if s.inventory_open { "open" } else { "closed" },
            s.rows,
            s.selected,
            s.uses,
            s.toggles,
            s.popups,
            self.revision
        )
    }

    // ---- update ---------------------------------------------------------

    /// Per-frame update: decays transient effects, reads the live shared
    /// state (updated by the Lua `inventory_demo` module and gameplay),
    /// derives popups/flash from deltas and rebuilds the retained UI when
    /// anything visible changed. `shaper` is the host's text shaper (shared
    /// with the Lua screen glyph atlas). Returns `true` when the draw list
    /// changed.
    pub fn sync(&mut self, viewport: [f32; 2], dt: f32, shaper: &mut TextShaper) -> bool {
        let dirty = self.sync_state(viewport, dt);
        if dirty {
            self.rebuild(shaper);
            true
        } else if self.redraw_pending {
            self.redraw(shaper);
            true
        } else {
            false
        }
    }

    /// State-only half of [`HudApp::sync`]: updates the transient effects and
    /// observes the live gameplay state; returns `true` when the retained UI
    /// must be rebuilt.
    fn sync_state(&mut self, viewport: [f32; 2], dt: f32) -> bool {
        let dt = if dt.is_finite() { dt.clamp(0.0, 0.25) } else { 0.0 };
        let vw = viewport[0].max(1.0);
        let vh = viewport[1].max(1.0);
        let vp = [vw, vh];
        let mut dirty = self.rebuild_pending;
        if (vp[0] - self.viewport[0]).abs() > 0.01 || (vp[1] - self.viewport[1]).abs() > 0.01 {
            self.viewport = vp;
            dirty = true;
        }

        // ---- transient effects ------------------------------------------
        if self.flash > 0.0 {
            let before = flash_level(self.flash);
            self.flash = (self.flash - dt * 3.0).max(0.0);
            if flash_level(self.flash) != before {
                dirty = true;
            }
        }
        if !self.popups.is_empty() && dt > 0.0 {
            let before = self.popups.len();
            for p in &mut self.popups {
                p.1 -= dt;
            }
            self.popups.retain(|p| p.1 > 0.0);
            if self.popups.len() != before {
                dirty = true;
            }
        }

        // ---- live gameplay state (allocation-free when nothing changed) --
        let cur = Observed::vitals(&self.actor, &self.inventory, &self.equipment);
        if self.first_sync {
            self.first_sync = false;
            let mut cur = cur;
            cur.stacks = self.inventory.list();
            self.last = cur;
            dirty = true;
        } else {
            let stacks_changed = cur.stacks_rev != self.last.stacks_rev;
            let equipment_changed = cur.equipment_rev != self.last.equipment_rev;
            if stacks_changed || equipment_changed || !self.last.values_equal(&cur) {
                let mut cur = cur;
                if stacks_changed {
                    cur.stacks = self.inventory.list();
                }
                // Move the old observation out (no clone) and hand its stack
                // list over when the inventory revision did not change.
                let mut prev = std::mem::replace(&mut self.last, cur);
                let derived =
                    derive_transients(&prev, &self.last, &self.items, self.strings.as_deref());
                if !stacks_changed {
                    self.last.stacks = std::mem::take(&mut prev.stacks);
                }
                if derived.flash_add > 0.0 {
                    self.flash = (self.flash + derived.flash_add).min(1.0);
                }
                for text in derived.popups {
                    self.popup(text);
                }
                dirty = true;
            }
        }
        dirty
    }

    pub(crate) fn set_detector_signal(&mut self, signal: Option<crate::items_app::DetectorSignal>) {
        let readout = signal.map(|signal| ((signal.distance * 10.0).round() as u32, signal.revealed));
        if self.detector_readout != readout {
            self.detector_readout = readout;
            self.mark_dirty();
        }
    }

    fn build_detector_readout(&self, tree: &mut UiTree, root: gwe_ui::tree::NodeId) {
        let Some((distance, revealed)) = self.detector_readout.filter(|_| !self.inventory_open) else {
            return;
        };
        let panel = tree.view(
            root,
            NodeProps::new()
                .anchor(Anchor::new(AnchorH::Right, AnchorV::Top).with_offset(24.0, 22.0))
                .padding_xy(10.0, 4.0)
                .background(Color::from_rgba8(12, 14, 19, 204))
                .radius(4.0)
                .pointer_events(false),
        );
        let color = if revealed {
            Color::from_rgba8(170, 239, 177, 255)
        } else {
            Color::from_rgba8(242, 213, 139, 255)
        };
        tree.text(
            panel,
            format!("{}.{:01} m", distance / 10, distance % 10),
            NodeProps::new()
                .font_size(14.0)
                .font_weight(700)
                .text_color(color)
                .text_wrap(TextWrap::NoWrap)
                .pointer_events(false),
        );
    }

    fn popup(&mut self, text: String) {
        self.popups.push((text, POPUP_TTL));
        // Keep a short history; only the last MAX_POPUPS are drawn.
        while self.popups.len() > MAX_POPUPS * 2 {
            self.popups.remove(0);
        }
    }


    pub fn set_user_scale(&mut self, scale: f32) {
        if self.user_scale != scale {
            self.user_scale = scale;
            // Do not route a click through the previous frame's geometry.
            self.layout = None;
            self.mark_dirty();
        }
    }

    fn mark_dirty(&mut self) {
        self.rebuild_pending = true;
    }

    // ---- models ---------------------------------------------------------

    pub(crate) fn set_optic_visible(&mut self, visible: bool) {
        if self.optic_visible != visible {
            self.optic_visible = visible;
            self.mark_dirty();
        }
    }

    pub(crate) fn set_crosshair_offset(&mut self, offset: [f32; 2]) {
        if self.crosshair_offset != offset {
            self.crosshair_offset = offset;
            self.mark_dirty();
        }
    }

    fn hud_model(&self) -> HudModel {
        let snap = self.actor.snapshot();
        let hints = if self.inventory_open {
            vec![]
        } else {
            vec![
                HintItem::new("TAB", TEXT_HINT_INVENTORY),
                HintItem::new("I", TEXT_HINT_INVENTORY),
            ]
        };
        HudModel {
            hp: snap.hp,
            max_hp: snap.max_hp,
            stamina: snap.stamina,
            max_stamina: snap.max_stamina,
            ammo: snap.ammo,
            max_ammo: snap.max_ammo,
            money: snap.money,
            damage_flash: flash_to_model(self.flash),
            popups: self.popups.iter().map(|(t, _)| t.clone()).collect(),
            hints,
            crosshair: !self.inventory_open && !self.optic_visible,
        }
    }

    /// Live carry limit of the inventory header (`50 kg + outfit bonus` from
    /// the equipment stats, the same number `gwe.actor.state().max_weight`
    /// reports and `gwe.trade.buy` enforces).
    fn max_weight(&self) -> f32 {
        let stats = self.equipment.stats(&self.items);
        if stats.max_weight.is_finite() {
            stats.max_weight.max(0.0)
        } else {
            MAX_WEIGHT
        }
    }

    #[cfg(test)]
    fn inventory_rows(&self) -> Vec<InventoryRow> {
        self.build_rows(&mut Vec::new())
    }

    fn build_rows(&self, keys: &mut Vec<(String, Option<u64>)>) -> Vec<InventoryRow> {
        let registry = self.items.registry();
        let strings = self.strings.as_deref();
        // Sections currently equipped: the row gets the `(E)` / `- equipped`
        // marker of `gwe_ui::hud::InventoryRow`.
        let equipped = self.equipment.equipped();
        let is_equipped = |section: &str| equipped.iter().any(|item| item.section == section);
        let rows = if self.inventory_open {
            self.inventory.bag_rows()
        } else {
            self.inventory.list().into_iter().map(|(s, n)| (s, n, None)).collect()
        };
        rows.into_iter()
            .map(|(section, count, copy)| {
                let def = registry.get(&section);
                let name = display_name(&self.items, strings, &section);
                let per_item = def.map(|d| d.weight).unwrap_or(0.0);
                let kind = def
                    .map(|d| d.kind.as_str().to_owned())
                    .unwrap_or_else(|| "item".to_owned());
                if self.inventory_open {
                    keys.push((section.clone(), copy.map(|(id, _)| id)));
                }
                let name = match copy {
                    Some((id, condition)) => format!("#{id} {:.1}% {name}", condition as f32 / 100.),
                    None => name,
                };
                InventoryRow::new(&section, name, count)
                    .weight(per_item * count as f32)
                    .kind(kind)
                    .equipped(copy.is_none() && is_equipped(&section))
            })
            .collect()
    }

    #[cfg(test)]
    fn inventory_model(&self) -> InventoryModel {
        self.build_inventory(&mut Vec::new())
    }

    fn build_inventory(&self, keys: &mut Vec<(String, Option<u64>)>) -> InventoryModel {
        let rows = self.build_rows(keys);
        let total_weight = self.inventory.weight(self.items.registry());
        InventoryModel {
            title: TEXT_INVENTORY.to_owned(),
            rows,
            selected: self.selected,
            offset: self.scroll,
            money: self.inventory.money(),
            total_weight,
            max_weight: self.max_weight(),
            status: self.status.clone(),
            hints: vec![
                HintItem::new("UP/DOWN", TEXT_HINT_SELECT),
                HintItem::new("ENTER", TEXT_HINT_USE),
                HintItem::new("TAB", TEXT_HINT_CLOSE),
            ],
        }
    }

    // ---- retained UI rebuild --------------------------------------------

    /// Rebuilds the tree, layout and draw list from the current state.
    fn rebuild(&mut self, shaper: &mut TextShaper) {
        let t = Instant::now();
        self.rebuild_pending = false;
        self.redraw_pending = false;
        let hud_model = self.hud_model();
        let mut keys = std::mem::take(&mut self.rendered_bag);
        keys.clear();
        let mut inv_model = self.build_inventory(&mut keys);
        self.rendered_bag = keys;
        // Clamp the selection to the live row count.
        if !inv_model.rows.is_empty() {
            self.selected = self.selected.min(inv_model.rows.len() - 1);
            inv_model.selected = self.selected;
        } else {
            self.selected = 0;
        }
        let rows = inv_model.rows.len();

        let mut tree = UiTree::new(self.theme.clone());
        let root = tree.root();
        let hud_nodes = build_hud(&mut tree, root, &hud_model);
        if self.crosshair_offset != [0.0; 2] {
            let dp = gwe_ui::units::UiScale::from_viewport(self.viewport, self.user_scale).dp(1.0);
            let [x, y] = self.crosshair_offset;
            let anchor = Anchor::center().with_offset(x * self.viewport[0] / dp, y * self.viewport[1] / dp);
            for &node in &hud_nodes.crosshair {
                tree.node_mut(node).anchor = Some(anchor);
            }
        }
        self.build_net_badge(&mut tree, root);
        self.build_detector_readout(&mut tree, root);
        let inv_nodes = if self.inventory_open {
            Some(build_inventory(&mut tree, root, &inv_model))
        } else {
            None
        };
        self.tree = tree;
        // A fresh tree shares revision 0 with the previous one: drop the
        // layout cache so the new tree is laid out for real.
        self.engine.invalidate();
        let layout = self
            .engine
            .layout(&self.tree, shaper, self.viewport, self.user_scale)
            .clone();
        self.draw.build_into(&self.tree, &layout, shaper);
        self.last_visual_rev = self.tree.visual_revision();
        self.hud_nodes = Some(hud_nodes);
        self.inv_nodes = inv_nodes;
        self.layout = Some(layout);
        self.revision += 1;

        self.stats.rebuilds += 1;
        self.stats.last_build_ms = t.elapsed().as_secs_f64() * 1000.0;
        self.stats.vertices = self.draw.vertices.len();
        self.stats.indices = self.draw.indices.len();
        self.stats.text_batches = self.draw.text_batches.len();
        self.stats.glyph_quads = self.draw.glyph_quads;
        self.stats.inventory_open = self.inventory_open;
        self.stats.rows = rows;
        self.stats.selected = self.selected;
        self.stats.popups = self.popups.len();
    }

    /// Rebuilds only the draw list of the current tree (pointer hover).
    fn redraw(&mut self, shaper: &mut TextShaper) {
        self.redraw_pending = false;
        let Some(layout) = self.layout.clone() else {
            self.rebuild(shaper);
            return;
        };
        let t = Instant::now();
        self.draw.build_into(&self.tree, &layout, shaper);
        self.last_visual_rev = self.tree.visual_revision();
        self.revision += 1;
        self.stats.redraws += 1;
        self.stats.last_draw_ms = t.elapsed().as_secs_f64() * 1000.0;
        self.stats.vertices = self.draw.vertices.len();
        self.stats.indices = self.draw.indices.len();
        self.stats.text_batches = self.draw.text_batches.len();
        self.stats.glyph_quads = self.draw.glyph_quads;
    }

    // ---- input ----------------------------------------------------------

    /// Handles one key edge. Returns `true` when the HUD consumed the key
    /// (the host must not forward it to the Lua screen / gameplay).
    ///
    /// `repeat` marks an OS auto-repeat (`InputEvent::Key { repeat: true }`):
    /// holding `Tab` / `I` / `Escape` / `Enter` / `Space` must not toggle the
    /// panel or consume item stacks on every repeat, so those keys are
    /// consumed but ignored; `Up` / `Down` keep navigating on repeat.
    pub fn handle_key(&mut self, key: UiKey, pressed: bool, repeat: bool) -> bool {
        if !pressed {
            return false;
        }
        if repeat && !matches!(key, UiKey::Up | UiKey::Down) {
            // Auto-repeat: swallow the key without acting.
            return match key {
                UiKey::Tab => true,
                UiKey::Escape | UiKey::Enter | UiKey::Space => self.inventory_open,
                _ => false,
            };
        }
        match key {
            UiKey::Tab => {
                self.set_inventory_open(!self.inventory_open);
                self.stats.toggles += 1;
                log::info!(
                    "hud: inventory {} ({} rows)",
                    if self.inventory_open { "opened" } else { "closed" },
                    self.inventory.list().len()
                );
                true
            }
            UiKey::Escape => {
                if self.inventory_open {
                    self.set_inventory_open(false);
                    true
                } else {
                    false
                }
            }
            UiKey::Up | UiKey::Down => {
                if !self.inventory_open {
                    return false;
                }
                let len = self.inventory.bag_rows().len();
                let delta = if matches!(key, UiKey::Up) { -1 } else { 1 };
                if let Some(next) = InventoryNav::step(Some(self.selected), len, delta) {
                    if next != self.selected {
                        self.selected = next;
                        self.status = format!("Строка {}/{}", self.selected + 1, len.max(1));
                        self.mark_dirty();
                    }
                }
                true
            }
            UiKey::Enter | UiKey::Space => {
                if !self.inventory_open {
                    return false;
                }
                self.use_selected();
                true
            }
            _ => false,
        }
    }

    /// Equips an identified bag copy or consumes one serving of a suitable stack.
    fn use_selected(&mut self) {
        let stacks = self.inventory.bag_rows();
        // Allow repeat use of the same stack, never a new occupant of its row.
        if !self.rendered_bag.is_empty() && !matches!(
            (self.rendered_bag.get(self.selected), stacks.get(self.selected)),
            (Some((name, id)), Some((section, _, copy)))
                if name == section && *id == copy.map(|(id, _)| id)
        ) {
            self.mark_dirty();
            return;
        }
        if stacks.is_empty() {
            self.status = TEXT_INVENTORY_EMPTY.to_owned();
            self.mark_dirty();
            return;
        }
        let idx = self.selected.min(stacks.len() - 1);
        let (section, count, copy) = stacks[idx].clone();
        let def = self.items.registry().get(&section).cloned();
        let name = display_name(&self.items, self.strings.as_deref(), &section);
        let effects = self.items.registry().consumable(&section);
        let kind_text = def
            .as_ref()
            .map(|d| d.kind.as_str().to_owned())
            .unwrap_or_else(|| "other".to_owned());
        self.stats.uses += 1;
        // Avoid opening an inventory write transaction when no belt slot is available.
        if def.as_ref().is_some_and(|item| gwe_items::is_artefact_class(&item.class)) {
            let capacity = self.equipment.stats(&self.items).artefact_count as usize;
            if self.equipment.equipped().iter().filter(|item| gwe_items::is_belt_slot(item.slot)).count() >= capacity {
                self.status = format!("Выбрано {name} x{count} ({kind_text})");
                self.mark_dirty();
                return;
            }
        }
        if let Some((id, _)) = copy {
            self.status = match self.equipment.equip_instance(&self.inventory, id) {
                Ok(_) => format!("(E) #{id} {name}"),
                Err(_) => format!("#{id} {name}"),
            };
            self.mark_dirty();
            return;
        }
        let equipment_kind = def.as_ref().is_some_and(|def| {
            gwe_items::is_artefact_class(&def.class)
                || matches!(def.class.as_str(), "DET_SIMP" | "DET_ADVA" | "DET_ELIT" | "DET_SCIE")
        });
        if equipment_kind {
            self.status = match self.equipment.equip(&self.inventory, &section) {
                Ok(_) => format!("(E) {name}"),
                Err(_) => name,
            };
        } else if effects.is_some_and(|effects| self.actor.consume(&section, effects)) {
            self.status = format!("Использован {name}");
            self.popup(format!("+ {name}"));
            log::info!("hud: use {section} x1");
        } else {
            self.status = format!("Выбрано {name} x{count} ({kind_text})");
            log::info!("hud: select {section} x{count} ({kind_text})");
        }
        self.mark_dirty();
    }

    /// Sends a pointer / wheel event to the open inventory panel. Returns
    /// `true` when the HUD consumed the event (the inventory was open). The
    /// retained UI is refreshed by the next [`HudApp::sync`].
    ///
    /// While the panel is closed the event is rejected immediately: no state
    /// sync and no allocation on pointer moves (they go to the gameplay
    /// input).
    pub fn send_event(&mut self, viewport: [f32; 2], event: UiEvent) -> bool {
        if !self.inventory_open {
            return false;
        }
        // Keep the tree in sync with the live state before hit-testing.
        if self.sync_state(viewport, 0.0) {
            self.rebuild_pending = true;
        }
        if let UiEvent::PointerMove { x, y } = event {
            self.pointer = Some([x, y]);
        } else if matches!(event, UiEvent::FocusLost) {
            self.pointer = None;
        }
        let Some(layout) = self.layout.clone() else {
            return true;
        };
        self.tree.handle_event(event, &layout);
        let actions = self.tree.take_actions();
        let nodes = self.inv_nodes.clone();
        let mut structural = false;
        for action in actions {
            match action {
                UiAction::RowClicked(id, row)
                    if Some(id) == nodes.as_ref().map(|n| n.list) =>
                {
                    if self.selected != row as usize {
                        self.selected = row as usize;
                        self.status = format!("Строка {}", row + 1);
                    }
                    structural = true;
                }
                UiAction::Click(id) if Some(id) == nodes.as_ref().map(|n| n.use_button) => {
                    self.use_selected();
                    structural = true;
                }
                UiAction::Click(id) if Some(id) == nodes.as_ref().map(|n| n.close_button) => {
                    self.set_inventory_open(false);
                    structural = true;
                }
                _ => {}
            }
        }
        if let Some(nodes) = nodes.as_ref() {
            if let Some(off) = self.tree.scroll_offset(nodes.list) {
                if (off - self.scroll).abs() > 0.01 {
                    self.scroll = off;
                    structural = true;
                }
            }
        }
        // A click outside the panel closes the inventory.
        if matches!(event, UiEvent::PointerDown { .. }) {
            if let Some(p) = self.pointer {
                if self.tree.hit_test(&layout, p).is_none() {
                    self.set_inventory_open(false);
                    structural = true;
                }
            }
        }
        if structural {
            self.rebuild_pending = true;
        } else if self.tree.visual_revision() != self.last_visual_rev {
            self.redraw_pending = true;
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gwe_lua_api::{ActorState, SharedActor, SharedInventory, SharedItems};
    use gwe_ui::{FontBook, PointerButton, Theme, UiDrawList, UiTree};
    use std::path::Path;

    const ROOT: &str = r"D:\Games\GlobalWarRust";
    const FONT_BYTES: &[u8] = include_bytes!("../../gwe-ui/tests/fixtures/DroidSans.ttf");

    fn test_shaper() -> TextShaper {
        let mut book = FontBook::new();
        book.add("DroidSans", FONT_BYTES.to_vec());
        TextShaper::new(book)
    }

    fn test_theme() -> Theme {
        let mut t = Theme::default();
        t.tokens.font_family = "DroidSans".to_string();
        t
    }

    fn synthetic_hud() -> HudApp {
        let inventory = SharedInventory::empty();
        let actor = SharedActor::new(
            ActorState {
                hp: 100.0,
                max_hp: 100.0,
                stamina: 80.0,
                max_stamina: 100.0,
                ammo: 8,
                max_ammo: 30,
            },
            inventory.clone(),
        );
        let items = SharedItems::empty();
        HudApp::from_parts(test_theme(), items, inventory, actor)
    }

    fn real_hud() -> Option<HudApp> {
        if !Path::new(ROOT).join("gamedata/configs").is_dir() {
            return None;
        }
        let inventory = SharedInventory::empty();
        let actor = SharedActor::new(
            ActorState {
                hp: 100.0,
                max_hp: 100.0,
                stamina: 100.0,
                max_stamina: 100.0,
                ammo: 8,
                max_ammo: 30,
            },
            inventory.clone(),
        );
        let registry = gwe_items::ItemRegistry::load(Path::new(ROOT));
        let items = SharedItems::new(registry);
        Some(HudApp::from_parts(
            test_theme(),
            items,
            inventory,
            actor,
        ))
    }

    #[test]
    fn exact_bag_selection_keeps_identity_and_anonymous_remainder() {
        let Some(mut hud) = real_hud() else { return };
        hud = hud.with_equipment(SharedEquipment::new(gwe_items::EquipmentDb::load(Path::new(ROOT))));
        hud.inventory.add("stalker_outfit", 3);
        let id = hud.inventory.with_lock(|inv| {
            inv.identify("stalker_outfit").unwrap();
            inv.identify("stalker_outfit").unwrap()
        });
        let revision = hud.inventory.revision();
        hud.set_inventory_open(true);
        let rows = hud.inventory_rows();
        assert_eq!(hud.inventory.revision(), revision);
        assert_eq!(rows.len(), 3);
        hud.selected = rows.iter().position(|row| row.label().contains(&format!("#{id} "))).unwrap();
        hud.use_selected();
        assert!(hud.inventory.with_lock(|inv| inv.instances().any(|v| v.id == id && v.slot.is_some())));
        assert_eq!(hud.inventory.count("stalker_outfit"), 2);
    }

    #[test]
    fn optic_hides_only_the_regular_crosshair_and_invalidates_the_cached_hud_once() {
        let mut hud = synthetic_hud();
        let mut shaper = test_shaper();
        let vp = [800., 600.];
        assert!(hud.sync(vp, 0., &mut shaper));
        assert!(hud.hud_model().crosshair);
        hud.set_optic_visible(true);
        assert!(hud.sync(vp, 0., &mut shaper));
        assert!(!hud.hud_model().crosshair);
        hud.set_optic_visible(true);
        assert!(!hud.sync(vp, 0., &mut shaper));
        hud.set_optic_visible(false);
        assert!(hud.sync(vp, 0., &mut shaper));
        assert!(hud.hud_model().crosshair);
    }

    #[test]
    fn hud_sync_builds_draw_and_tracks_state() {
        let mut hud = synthetic_hud();
        let mut shaper = test_shaper();
        assert!(hud.sync([1920.0, 1080.0], 1.0 / 60.0, &mut shaper), "first sync builds");
        assert!(!hud.draw().vertices.is_empty(), "HUD vertices");
        assert!(hud.draw().glyph_quads > 0, "HUD text shaped");
        let rev = hud.revision();
        // Steady state: nothing changed -> cached (no new revision).
        assert!(!hud.sync([1920.0, 1080.0], 1.0 / 60.0, &mut shaper));
        assert_eq!(hud.revision(), rev);
        // Gameplay mutation (Lua `gwe.actor.apply_damage`): flash + popup +
        // rebuild.
        hud.actor.apply_damage(20.0);
        assert!(hud.sync([1920.0, 1080.0], 1.0 / 60.0, &mut shaper));
        assert!(hud.revision() > rev);
        assert!(hud.stats().popups > 0, "damage popup");
        assert!(!hud.draw().vertices.is_empty());
        // Money change adds a popup too.
        hud.inventory.add_money(1234);
        hud.sync([1920.0, 1080.0], 1.0 / 60.0, &mut shaper);
        assert!(hud.stats().popups >= 2, "money popup");
        hud.inventory.add("bread", 2);
        hud.sync([1920.0, 1080.0], 1.0 / 60.0, &mut shaper);
        assert_eq!(hud.stats().rows, 1);
    }

    #[test]
    fn inventory_toggle_navigation_and_use() {
        let mut hud = synthetic_hud();
        let mut shaper = test_shaper();
        let vp = [1920.0, 1080.0];
        hud.sync(vp, 1.0 / 60.0, &mut shaper);
        assert!(!hud.is_inventory_open());
        // Tab opens; Tab again closes.
        assert!(hud.handle_key(UiKey::Tab, true, false));
        assert!(hud.is_inventory_open());
        assert!(hud.sync(vp, 1.0 / 60.0, &mut shaper));
        // Keys not used by the closed inventory fall through.
        hud.handle_key(UiKey::Tab, true, false);
        assert!(!hud.is_inventory_open());
        assert!(!hud.handle_key(UiKey::Up, true, false));
        assert!(!hud.handle_key(UiKey::Escape, true, false));
        // Re-open with history: three items, navigate down, use item #2.
        hud.handle_key(UiKey::Tab, true, false);
        hud.inventory.add("bread", 2);
        hud.inventory.add("medkit", 1);
        hud.inventory.add("ammo_9x18_fmj", 30);
        hud.sync(vp, 1.0 / 60.0, &mut shaper);
        assert_eq!(hud.stats().rows, 3);
        assert_eq!(hud.selected(), 0);
        assert!(hud.handle_key(UiKey::Down, true, false));
        assert_eq!(hud.selected(), 1);
        assert!(hud.handle_key(UiKey::Down, true, false));
        assert_eq!(hud.selected(), 2);
        assert!(hud.handle_key(UiKey::Down, true, false));
        assert_eq!(hud.selected(), 2, "clamped at the last row");
        assert!(hud.handle_key(UiKey::Up, true, false));
        assert_eq!(hud.selected(), 1);
        // Use on an unknown section (kind Other) keeps the inventory but
        // reports the selection.
        hud.actor.apply_damage(10.0);
        hud.sync(vp, 1.0 / 60.0, &mut shaper);
        let uses_before = hud.stats().uses;
        assert!(hud.handle_key(UiKey::Enter, true, false));
        assert_eq!(hud.stats().uses, uses_before + 1);
        // Escape closes the open inventory (and is consumed).
        assert!(hud.handle_key(UiKey::Escape, true, false));
        assert!(!hud.is_inventory_open());
        // Pointer events are ignored while closed.
        assert!(!hud.send_event(
            vp,
            UiEvent::PointerDown {
                button: PointerButton::Left
            }
        ));
    }

    #[test]
    fn hud_scale_relayouts_inventory_without_closing_it() {
        let mut hud = synthetic_hud();
        let mut shaper = test_shaper();
        let vp = [1920.0, 1080.0];
        hud.set_inventory_open(true);
        hud.sync(vp, 0.0, &mut shaper);
        hud.set_user_scale(1.5);
        assert!(hud.layout.is_none());
        assert!(hud.sync(vp, 0.0, &mut shaper));
        assert_eq!(hud.layout.as_ref().unwrap().scale.scale, 1.5);
        assert!(hud.inventory_open);
        hud.set_user_scale(1.5);
        assert!(hud.layout.is_some());
    }

    #[test]
    fn inventory_click_wheel_and_outside_close() {
        let mut hud = synthetic_hud();
        let mut shaper = test_shaper();
        let vp = [1920.0, 1080.0];
        hud.inventory.add("bread", 1);
        hud.inventory.add("medkit", 1);
        hud.inventory.add("ammo_9x18_fmj", 30);
        hud.set_inventory_open(true);
        hud.sync(vp, 1.0 / 60.0, &mut shaper);

        // Panel is centred at 640x440 on a 1920x1080 viewport.
        let (panel_x, panel_y) = ((1920.0 - 640.0) * 0.5, (1080.0 - 440.0) * 0.5);
        // Hover inside the list area (below the 16 dp padding + 32 dp header).
        let list_x = panel_x + 40.0;
        let list_y = panel_y + 16.0 + 32.0 + 10.0 + 2.5 * 28.0;
        assert!(hud.send_event(
            vp,
            UiEvent::PointerMove {
                x: list_x,
                y: list_y
            }
        ));
        // Click the third row -> selected becomes 2.
        hud.send_event(
            vp,
            UiEvent::PointerDown {
                button: PointerButton::Left,
            },
        );
        assert_eq!(hud.selected(), 2);
        hud.send_event(
            vp,
            UiEvent::PointerUp {
                button: PointerButton::Left,
            },
        );
        // A click outside the panel closes the inventory.
        hud.send_event(vp, UiEvent::PointerMove { x: 5.0, y: 5.0 });
        hud.send_event(
            vp,
            UiEvent::PointerDown {
                button: PointerButton::Left,
            },
        );
        assert!(!hud.is_inventory_open());
    }

    #[test]
    fn real_registry_use_consumes_item_and_heals() {
        let mut shaper = test_shaper();
        let Some(mut hud) = real_hud() else {
            eprintln!("skip: no test root {ROOT}");
            return;
        };
        let vp = [1920.0, 1080.0];
        // `bread` is an `item` kind entry (S_FOOD) in the items directory.
        hud.inventory.add("bread", 1);
        hud.actor.apply_damage(30.0);
        hud.set_inventory_open(true);
        hud.sync(vp, 1.0 / 60.0, &mut shaper);
        assert_eq!(hud.stats().rows, 1);
        let hp_before = hud.actor.snapshot().hp;
        assert!(hud.handle_key(UiKey::Enter, true, false));
        let snap = hud.actor.snapshot();
        assert!((snap.hp - (hp_before + 1.0)).abs() < 0.01, "hp {}", snap.hp);
        assert_eq!(hud.inventory.count("bread"), 0, "item consumed");
        hud.sync(vp, 1.0 / 60.0, &mut shaper);
        assert_eq!(hud.stats().rows, 0);
        let draw = hud.draw();
        assert!(!draw.vertices.is_empty());
    }

    #[test]
    fn real_registry_healing_consumable_requires_missing_hp() {
        let Some(mut hud) = real_hud() else {
            eprintln!("skip: no test root {ROOT}");
            return;
        };
        let vp = [1920.0, 1080.0];
        assert!(
            hud.items
                .registry()
                .get("medkit")
                .expect("medkit")
                .is_healing_consumable(),
            "medkit is a recognized healing consumable"
        );
        hud.actor.apply_damage(30.0);
        hud.inventory.add("medkit", 2);
        hud.set_inventory_open(true);
        let mut shaper = test_shaper();
        hud.sync(vp, 1.0 / 60.0, &mut shaper);
        let rev = hud.inventory.revision();
        let hp_before = hud.actor.snapshot().hp;
        hud.popups.clear();
        assert!(hud.handle_key(UiKey::Enter, true, false));
        assert_eq!(hud.actor.snapshot().hp, hp_before);
        for _ in 0..600 {
            hud.actor.step_condition([0.0; 5]);
        }
        let snap = hud.actor.snapshot();
        assert!((snap.hp - (hp_before + 10.0)).abs() < 0.01, "hp {}", snap.hp);
        assert_eq!(hud.inventory.count("medkit"), 1, "one medkit consumed");
        assert!(hud.inventory.revision() > rev, "inventory mutated");
        assert!(hud.status.contains("Использован"), "status: {}", hud.status);
        assert!(
            hud.popups.iter().any(|(t, _)| t.starts_with("+ ")),
            "use popup: {:?}",
            hud.popups
        );

        // A course clamps health at the actor maximum.
        hud.actor.set_hp(95.0);
        hud.popups.clear();
        assert!(hud.handle_key(UiKey::Enter, true, false));
        for _ in 0..600 {
            hud.actor.step_condition([0.0; 5]);
        }
        let snap = hud.actor.snapshot();
        assert!((snap.hp - 100.0).abs() < 1e-4, "hp {}", snap.hp);
        assert_eq!(hud.inventory.count("medkit"), 0);

        // Full health: refused before spending the medkit.
        hud.inventory.add("medkit", 1);
        hud.popups.clear();
        let rev_full = hud.inventory.revision();
        let uses_before = hud.stats().uses;
        assert!(hud.handle_key(UiKey::Enter, true, false));
        assert_eq!(hud.stats().uses, uses_before + 1);
        assert_eq!(hud.inventory.count("medkit"), 1, "medkit kept at full hp");
        assert_eq!(hud.inventory.revision(), rev_full, "no inventory mutation");
        assert!((hud.actor.snapshot().hp - 100.0).abs() < 1e-4);
        assert!(hud.popups.is_empty(), "no popups on refusal: {:?}", hud.popups);
    }

    #[test]
    fn real_registry_documents_pdas_and_torches_are_not_consumed() {
        if real_hud().is_none() {
            eprintln!("skip: no test root {ROOT}");
            return;
        }
        // `Item` kind entries without a healing effect: PDA, quest document,
        // torch and an artefact. None of them may be spent by the use command.
        for section in ["device_pda", "document", "device_torch", "cev_plastin_1"] {
            let mut hud = real_hud().expect("real root");
            let def = hud
                .items
                .registry()
                .get(section)
                .unwrap_or_else(|| panic!("{section} is a real GW section"));
            assert!(
                !def.is_healing_consumable(),
                "{section} must not be a healing consumable"
            );
            hud.actor.apply_damage(30.0);
            hud.inventory.add(section, 1);
            hud.set_inventory_open(true);
            hud.popups.clear();
            let rev = hud.inventory.revision();
            let hp_before = hud.actor.snapshot().hp;
            assert!(hud.handle_key(UiKey::Enter, true, false));
            assert_eq!(
                hud.inventory.count(section),
                1,
                "{section} stays in the inventory"
            );
            assert_eq!(
                hud.inventory.revision(),
                rev,
                "{section}: no inventory mutation"
            );
            assert!(
                (hud.actor.snapshot().hp - hp_before).abs() < 1e-4,
                "{section}: hp unchanged"
            );
            assert!(
                hud.status.starts_with("Выбрано"),
                "{section}: status {}",
                hud.status
            );
            assert!(
                hud.popups.is_empty(),
                "{section}: no popups on select: {:?}",
                hud.popups
            );
        }
    }

    #[test]
    fn hud_draw_list_is_valid_and_stable_when_open() {
        let mut hud = synthetic_hud();
        let mut shaper = test_shaper();
        let vp = [1920.0, 1080.0];
        hud.inventory.add("bread", 1);
        hud.inventory.add("medkit", 1);
        hud.set_inventory_open(true);
        hud.sync(vp, 1.0 / 60.0, &mut shaper);
        let draw = hud.draw();
        assert!(!draw.vertices.is_empty());
        assert_eq!(draw.indices.len() % 3, 0);
        let vcount = draw.vertices.len() as u32;
        assert!(draw.indices.iter().all(|&i| i < vcount));
        assert!(!draw.clips.is_empty(), "inventory list clips rows");
        let mut prev_end = 0u32;
        for c in &draw.clips {
            assert!(c.index_range.start >= prev_end);
            assert!(c.index_range.end <= draw.indices.len() as u32);
            prev_end = c.index_range.end;
        }
        // The host shaper owns the glyph atlas pages (no HUD-only pages).
        // The report line is printable.
        let line = hud.report_line();
        assert!(line.starts_with("hud: "));
        // `UiTree` + `UiDrawList` types stay usable for host tests.
        let _ = UiTree::new(test_theme());
        let _ = UiDrawList::new();
    }

    #[test]
    fn key_repeats_do_not_toggle_or_consume_items() {
        let mut hud = synthetic_hud();
        let mut shaper = test_shaper();
        let vp = [1920.0, 1080.0];
        hud.inventory.add("bread", 3);
        hud.actor.apply_damage(10.0);
        hud.sync(vp, 1.0 / 60.0, &mut shaper);
        // Open with a real press; auto-repeat presses of Tab / I are consumed
        // but must not toggle the panel again.
        assert!(hud.handle_key(UiKey::Tab, true, false));
        assert!(hud.is_inventory_open());
        assert!(hud.handle_key(UiKey::Tab, true, true), "repeat consumed");
        assert!(hud.is_inventory_open(), "repeat did not close the panel");
        assert_eq!(hud.stats().toggles, 1, "only the initial press toggled");
        hud.sync(vp, 1.0 / 60.0, &mut shaper);
        // Holding Enter / Space must not eat the stack: repeats are ignored.
        let uses = hud.stats().uses;
        assert!(hud.handle_key(UiKey::Enter, true, true));
        assert!(hud.handle_key(UiKey::Space, true, true));
        assert_eq!(hud.stats().uses, uses, "no use on auto-repeat");
        assert_eq!(hud.inventory.count("bread"), 3, "stack untouched");
        // Selection keys still navigate on repeat.
        hud.inventory.add("medkit", 1);
        hud.sync(vp, 1.0 / 60.0, &mut shaper);
        assert!(hud.handle_key(UiKey::Down, true, true));
        assert_eq!(hud.selected(), 1, "Down repeat moves the selection");
        assert!(hud.handle_key(UiKey::Up, true, true));
        assert_eq!(hud.selected(), 0);
        // Escape repeat is consumed without acting; the real press closes.
        assert!(hud.handle_key(UiKey::Escape, true, true));
        assert!(hud.is_inventory_open());
        assert!(hud.handle_key(UiKey::Escape, true, false));
        assert!(!hud.is_inventory_open());
        // Closed panel: repeats fall through like normal keys.
        assert!(!hud.handle_key(UiKey::Enter, true, true));
        assert!(!hud.handle_key(UiKey::Down, true, true));
        // A single real press still runs the use path (the synthetic HUD has
        // an empty item registry, so `bread` is reported as selected rather
        // than consumed — `uses` counts the attempt).
        assert!(hud.handle_key(UiKey::Tab, true, false));
        let uses = hud.stats().uses;
        assert!(hud.handle_key(UiKey::Enter, true, false));
        assert_eq!(hud.stats().uses, uses + 1, "a real press uses the row");
    }

    #[test]
    fn inventory_marks_equipped_rows_and_shows_the_live_carry_limit() {
        let root = Path::new(ROOT);
        if !root.join("gamedata/configs").is_dir() {
            eprintln!("skip: no test root {ROOT}");
            return;
        }
        let inventory = SharedInventory::empty();
        let actor = SharedActor::new(
            ActorState {
                hp: 100.0,
                max_hp: 100.0,
                stamina: 100.0,
                max_stamina: 100.0,
                ammo: 8,
                max_ammo: 30,
            },
            inventory.clone(),
        );
        let registry = gwe_items::ItemRegistry::load(root);
        let items = SharedItems::new(registry);
        let equipment = SharedEquipment::new(gwe_items::EquipmentDb::load(root));
        let mut hud = HudApp::from_parts(test_theme(), items.clone(), inventory.clone(), actor)
            .with_equipment(equipment.clone());
        // Two outfits: one equipped (leaves the inventory), one kept as a row.
        inventory.add("stalker_outfit", 2);
        inventory.add("bread", 1);
        let before_limit = hud.inventory_model().max_weight;
        assert!(
            (before_limit - 50.0).abs() < 1e-3,
            "base limit {before_limit}"
        );
        equipment
            .equip(&inventory, "stalker_outfit")
            .expect("equip outfit");
        let stats = equipment.stats(&items);
        let model = hud.inventory_model();
        assert!(
            (model.max_weight - stats.max_weight).abs() < 1e-3,
            "HUD limit {} vs equipment {}",
            model.max_weight,
            stats.max_weight
        );
        assert_eq!(model.rows.len(), 2, "bread + outfit");
        let outfit_row = model
            .rows
            .iter()
            .find(|r| r.section == "stalker_outfit")
            .expect("outfit row");
        assert!(outfit_row.equipped, "outfit row marked as equipped");
        assert!(
            outfit_row.label().contains("(E)") || outfit_row.label().contains("equipped"),
            "label: {}",
            outfit_row.label()
        );
        assert!(
            model.detail_text().contains("equipped"),
            "detail: {}",
            model.detail_text()
        );
        let bread_row = model.rows.iter().find(|r| r.section == "bread").unwrap();
        assert!(!bread_row.equipped);
        // Equipping bumps the equipment revision, so the next sync rebuilds.
        let mut shaper = test_shaper();
        let vp = [1920.0, 1080.0];
        hud.set_inventory_open(true);
        assert!(hud.sync(vp, 1.0 / 60.0, &mut shaper));
        assert!(!hud.sync(vp, 1.0 / 60.0, &mut shaper), "steady state cached");
        inventory.add("medkit", 1);
        assert!(hud.sync(vp, 1.0 / 60.0, &mut shaper), "inventory bumped");
        equipment
            .unequip_section(&inventory, "stalker_outfit")
            .expect("unequip");
        assert!(hud.sync(vp, 1.0 / 60.0, &mut shaper), "equipment bumped");
        let row = hud
            .inventory_model()
            .rows
            .into_iter()
            .find(|r| r.section == "stalker_outfit")
            .unwrap();
        assert!(!row.equipped, "unequipped row has no marker");
    }

    #[test]
    fn item_names_are_localized_through_the_string_table() {
        let root = Path::new(ROOT);
        if !root.join("gamedata/configs").is_dir() {
            eprintln!("skip: no test root {ROOT}");
            return;
        }
        let inventory = SharedInventory::empty();
        let actor = SharedActor::new(
            ActorState {
                hp: 100.0,
                max_hp: 100.0,
                stamina: 100.0,
                max_stamina: 100.0,
                ammo: 8,
                max_ammo: 30,
            },
            inventory.clone(),
        );
        let registry = gwe_items::ItemRegistry::load(root);
        let name_id = registry
            .get("bread")
            .map(|d| d.name_id.clone())
            .expect("bread");
        let items = SharedItems::new(registry);
        let mut table = gwe_ui_xray::StringTable::empty("rus");
        table.insert(&name_id, "Хлеб");
        let strings = Arc::new(table);
        let hud = HudApp::from_parts(test_theme(), items.clone(), inventory.clone(), actor.clone())
            .with_strings(strings.clone());
        inventory.add("bread", 1);
        let row = hud.inventory_model().rows.into_iter().next().unwrap();
        assert_eq!(row.name, "Хлеб", "name resolved from the string table");
        assert_ne!(row.name, name_id);
        // Without a string table the raw localization id is shown.
        let bare = HudApp::from_parts(test_theme(), items, inventory, actor);
        let row = bare.inventory_model().rows.into_iter().next().unwrap();
        assert_eq!(row.name, name_id);
    }

    #[test]
    fn net_indicator_formats_role_peers_ping_and_drops() {
        use crate::net_app::intents::NetIndicator;
        let host = NetIndicator {
            is_host: true,
            connected: true,
            peers: 2,
            max_clients: 8,
            rtt_ms: 1.234,
            drops: 3,
        };
        assert_eq!(
            format_net_indicator(&host),
            "NET host connected | peers 2/8 | ping 1.2 ms | drops 3"
        );
        let client = NetIndicator {
            is_host: false,
            connected: true,
            peers: 1,
            max_clients: 1,
            rtt_ms: 20.0,
            drops: 0,
        };
        assert_eq!(
            format_net_indicator(&client),
            "NET client connected | peers 1/1 | ping 20.0 ms | drops 0"
        );
        let connecting = NetIndicator {
            connected: false,
            ..client.clone()
        };
        assert_eq!(
            format_net_indicator(&connecting),
            "NET client connecting | peers 1/1 | ping 20.0 ms | drops 0"
        );
        // Non-finite / negative RTT is sanitized to 0.0.
        let bad = NetIndicator {
            rtt_ms: f32::NAN,
            ..host.clone()
        };
        assert!(format_net_indicator(&bad).contains("ping 0.0 ms"));
        let negative = NetIndicator {
            rtt_ms: -5.0,
            ..host
        };
        assert!(format_net_indicator(&negative).contains("ping 0.0 ms"));
    }

    #[test]
    fn net_badge_adds_no_nodes_offline_and_appears_only_when_active() {
        use crate::net_app::intents::NetIndicator;
        let mut hud = synthetic_hud();
        let mut shaper = test_shaper();
        assert!(hud.sync([1920.0, 1080.0], 1.0 / 60.0, &mut shaper));
        let base_vertices = hud.draw().vertices.len();
        let base_glyphs = hud.draw().glyph_quads;
        let base_rev = hud.revision();
        assert_eq!(hud.net_badge_text(), "");
        // Offline steady state: no rebuild, byte-identical draw list.
        assert!(!hud.sync([1920.0, 1080.0], 1.0 / 60.0, &mut shaper));
        assert_eq!(hud.revision(), base_rev);
        assert_eq!(hud.draw().vertices.len(), base_vertices);

        let indicator = NetIndicator {
            is_host: true,
            connected: true,
            peers: 2,
            max_clients: 8,
            rtt_ms: 1.5,
            drops: 0,
        };
        hud.set_net_indicator(Some(indicator.clone()));
        assert_eq!(
            hud.net_badge_text(),
            "NET host connected | peers 2/8 | ping 1.5 ms | drops 0"
        );
        assert!(hud.sync([1920.0, 1080.0], 1.0 / 60.0, &mut shaper));
        assert!(hud.draw().vertices.len() > base_vertices, "badge adds geometry");
        assert!(hud.draw().glyph_quads > base_glyphs, "badge text shaped");
        let active_rev = hud.revision();
        // Same indicator: no rebuild, no extra nodes.
        hud.set_net_indicator(Some(indicator.clone()));
        assert!(!hud.sync([1920.0, 1080.0], 1.0 / 60.0, &mut shaper));
        assert_eq!(hud.revision(), active_rev);
        for rtt_ms in [1.451, 1.49, 1.501, 1.549] {
            hud.set_net_indicator(Some(NetIndicator { rtt_ms, ..indicator }));
            assert!(!hud.sync([1920.0, 1080.0], 0.0, &mut shaper));
            assert_eq!(hud.revision(), active_rev);
        }
        for rtt_ms in [1.551, 1.25, f32::NAN] {
            let changed = NetIndicator { rtt_ms, ..indicator };
            hud.set_net_indicator(Some(changed.clone()));
            assert!(hud.sync([1920.0, 1080.0], 0.0, &mut shaper));
            assert_eq!(hud.net_badge_text(), format_net_indicator(&changed));
        }
        hud.set_net_indicator(Some(NetIndicator { rtt_ms: -1., ..indicator }));
        assert!(!hud.sync([1920.0, 1080.0], 0.0, &mut shaper));
        // Offline again: badge removed, geometry returns to the baseline.
        hud.set_net_indicator(None);
        assert_eq!(hud.net_badge_text(), "");
        assert!(hud.sync([1920.0, 1080.0], 1.0 / 60.0, &mut shaper));
        assert_eq!(hud.draw().vertices.len(), base_vertices);
        assert!(hud.revision() > active_rev);
    }
}
