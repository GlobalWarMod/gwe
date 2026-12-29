//! Rust-side save/load menu of the application (wave 44D).
//!
//! [`SaveMenuApp`] builds the retained `gwe-ui` panel
//! ([`gwe_ui::save_menu::build_save_menu`]) from the live slot list
//! ([`crate::save_app::SlotView`]: container metadata + optional `Preview`
//! section) and feeds its draw list into the same UI pass as the HUD /
//! dialogue panel (`ui_lua_app` appends it after the Lua screen and the HUD:
//! same `TextShaper`, glyph atlas and frame).
//!
//! Interaction:
//! * `Up` / `Down` — move the slot selection (the preview box follows);
//! * `Enter` / `Space` — activate the selected row: `Load` for an existing
//!   valid slot, `Save` for the synthetic `New save: saveN` row;
//! * `Tab` / `Shift+Tab` — focus the Save / Load / Delete / Close buttons
//!   (`Enter` / `Space` then clicks the focused button);
//! * `Delete` button first asks for confirmation (`Confirm` / `Cancel`),
//!   only the second activation returns [`SaveMenuAction::Delete`];
//! * `Escape` — cancel a pending delete confirmation or close the menu;
//! * pointer move / click — hover, row select, buttons; a click outside the
//!   panel closes the menu (unless a delete confirmation is pending).
//!
//! The menu only produces [`SaveMenuAction`] values; the host (`save_ui.rs`)
//! performs the actual save / load / delete with the live application state
//! and refreshes the slot list.

use std::time::Instant;

use gwe_save::SlotSource;
use gwe_ui::save_menu::{
    build_save_menu, SaveMenuModel, SaveMenuNodes, SaveSlotRow, INVALID_MARK,
};
use gwe_ui::{
    LayoutEngine, PointerButton, TextShaper, Theme, UiAction, UiDrawList, UiEvent, UiKey,
    UiLayout, UiTree,
};

mod locale;
use crate::save_app::{slot_detail_text, slot_row_label, SlotView, AUTOSAVE_SLOT, QUICK_SLOT};

/// Panel title of the save menu.
pub const SAVE_MENU_TITLE: &str = "SAVES";
/// Prefix of the synthetic "new save" slot names (`save1`, `save2`, ...).
pub const NEW_SLOT_PREFIX: &str = "save";

/// One action requested by the save menu; the host performs it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SaveMenuAction {
    /// Publish the synthetic new row without replacing an occupied name.
    Create(String),
    /// Replace the selected existing slot.
    Save(String),
    /// Load an existing valid slot (own namespace / default resolution).
    Load(String),
    /// Load an inherited legacy slot from its explicit import source
    /// (plan 70 S2).
    LoadSource {
        /// Slot name (display name of the legacy file).
        slot: String,
        /// Explicit source choice ([`SlotSource::Legacy`]).
        source: SlotSource,
    },
    /// Delete an existing slot from the own namespace (after the in-menu
    /// confirmation).
    Delete(String),
    /// Delete from the explicitly chosen source (plan 70 S2): a legacy row
    /// selected by the user is removed only through this explicit choice.
    DeleteSource {
        /// Slot name.
        slot: String,
        /// Explicit source choice.
        source: SlotSource,
    },
    /// Apply one entry to the slot list immediately.
    Refresh,
}

/// Counters of the save menu layer.
#[derive(Clone, Debug, Default)]
pub struct SaveMenuStats {
    pub opens: u64,
    pub closes: u64,
    pub rebuilds: u64,
    pub redraws: u64,
    pub last_build_ms: f64,
    pub last_draw_ms: f64,
    pub vertices: usize,
    pub indices: usize,
    pub glyph_quads: usize,
    pub selections: u64,
    pub confirmations: u64,
    pub cancelled: u64,
    pub refreshes: u64,
    pub rows: usize,
    pub selected: usize,
}

/// Save menu panel state and retained UI of the application.
pub struct SaveMenuApp {
    open: bool,
    theme: Theme,
    model: SaveMenuModel,
    /// Generated slot name of the synthetic "new save" row.
    new_slot: String,
    /// Source of each row in `model.rows` (row 0, the synthetic new-save row,
    /// is always `SlotSource::Own`; plan 70 S2).
    row_sources: Vec<SlotSource>,
    scan: crate::save_app::MenuScan,
    scanning: bool,
    first_scan: bool,
    /// Source of the row awaiting delete confirmation (`confirm_delete`
    /// carries only the slot name, so an own and a legacy row with the same
    /// name stay distinguishable; plan 70 S2).
    pending_delete: Option<(String, SlotSource)>,
    pub(crate) strings: Option<std::sync::Arc<gwe_ui_xray::StringTable>>,
    tree: UiTree,
    engine: LayoutEngine,
    layout: Option<UiLayout>,
    user_scale: f32,
    viewport: [f32; 2],
    draw: UiDrawList,
    nodes: Option<SaveMenuNodes>,
    revision: u64,
    last_visual_rev: u64,
    pointer: Option<[f32; 2]>,
    rebuild_pending: bool,
    redraw_pending: bool,
    stats: SaveMenuStats,
}

impl Default for SaveMenuApp {
    fn default() -> Self {
        Self::new()
    }
}

impl SaveMenuApp {
    /// Closed menu (builds nothing, draws nothing).
    pub fn new() -> Self {
        Self::from_theme(Theme::default())
    }

    /// Closed menu over an explicit theme (tests / custom fonts).
    pub fn from_theme(theme: Theme) -> Self {
        Self {
            open: false,
            theme: theme.clone(),
            model: SaveMenuModel {
                title: SAVE_MENU_TITLE.to_owned(),
                hints: SaveMenuModel::default_hints(),
                ..SaveMenuModel::default()
            },
            new_slot: format!("{NEW_SLOT_PREFIX}1"),
            row_sources: Vec::new(),
            scan: Default::default(),
            scanning: false,
            first_scan: false,
            pending_delete: None,
            strings: None,
            tree: UiTree::new(theme),
            engine: LayoutEngine::new(),
            layout: None,
            user_scale: 1.0,
            viewport: [1280.0, 720.0],
            draw: UiDrawList::new(),
            nodes: None,
            revision: 0,
            last_visual_rev: 0,
            pointer: None,
            rebuild_pending: false,
            redraw_pending: false,
            stats: SaveMenuStats::default(),
        }
    }

    // ---- state -----------------------------------------------------------

    /// Draw list of the current frame (valid after [`SaveMenuApp::sync`]).
    pub fn draw(&self) -> &UiDrawList {
        &self.draw
    }

    /// Revision: changes whenever the drawn output changed.
    pub fn revision(&self) -> u64 {
        self.revision
    }

    /// Counters of the layer.
    pub fn stats(&self) -> &SaveMenuStats {
        &self.stats
    }

    /// The menu is open.
    pub fn is_open(&self) -> bool {
        self.open
    }

    /// Current model (rows, selection, status, confirmation).
    pub fn model(&self) -> &SaveMenuModel {
        &self.model
    }

    /// Slot name of the selected row (including the synthetic new-slot row).
    pub fn selected_slot(&self) -> Option<String> {
        self.model.selected_row().map(|row| row.slot.clone())
    }

    /// One-line report for the app summary.
    pub fn report_line(&self) -> String {
        let s = &self.stats;
        format!(
            "save-menu: {} | {} rebuilds {} redraws | last build {:.2} ms draw {:.2} ms | {} vertices, {} indices, {} glyph quads | {} open(s), {} close(s), {} selection(s), {} confirm(s), {} cancel(s), {} refresh(es) | {} row(s), selected {} | revision {}",
            if self.open { "open" } else { "closed" },
            s.rebuilds,
            s.redraws,
            s.last_build_ms,
            s.last_draw_ms,
            s.vertices,
            s.indices,
            s.glyph_quads,
            s.opens,
            s.closes,
            s.selections,
            s.confirmations,
            s.cancelled,
            s.refreshes,
            s.rows,
            s.selected,
            self.revision
        )
    }

    // ---- open / close / refresh -----------------------------------------

    /// Opens the menu with the given slot list and a fresh slot list model.
    /// The selection starts on the first existing slot (or the new-slot row).
    pub fn open_with(&mut self, views: &[SlotView], status: impl Into<String>) {
        self.scan.cancel();
        self.scanning = false;
        self.first_scan = false;
        self.open = true;
        self.model.confirm_delete = None;
        self.pending_delete = None;
        self.model.status = locale::status(self.strings.as_deref(), status.into());
        self.model.selected = 0;
        self.apply_views(views, true);
        self.pointer = None;
        self.stats.opens += 1;
        self.mark_dirty();
    }

    /// Closes the menu and clears the pending confirmation.
    pub fn close(&mut self) {
        if self.open {
            self.stats.closes += 1;
        }
        self.scan.cancel();
        self.open = false;
        self.model.confirm_delete = None;
        self.pending_delete = None;
        self.pointer = None;
        self.mark_dirty();
    }

    /// Replaces the slot list keeping the current selection (by slot name)
    /// and confirmation state; used after save / load / delete.
    pub fn refresh(&mut self, views: &[SlotView]) {
        self.apply_views(views, false);
        self.stats.refreshes += 1;
        self.mark_dirty();
    }

    pub fn request_scan(&mut self, first: bool) {
        self.first_scan |= first;
        self.scanning = true;
        self.scan.request();
    }

    pub fn poll_scan(&mut self, store: &crate::save_app::SaveStore) {
        let Some(result) = self.scan.poll(store) else { return };
        self.scanning = false;
        match result {
            Ok(views) => {
                if self.first_scan {
                    self.apply_views(&views, true);
                    self.mark_dirty();
                    self.set_status(format!("{} ({}) — {}", locale::text(self.strings.as_deref(), "Slots"), views.len(), store.slot_manager().dir().display()));
                    self.first_scan = false;
                } else {
                    self.refresh(&views);
                }
            }
            Err(error) => self.set_status(format!("{} — {error}", locale::text(self.strings.as_deref(), "Error"))),
        }
    }

    /// Sets the status line under the list.
    pub fn set_status(&mut self, status: impl Into<String>) {
        let status = locale::status(self.strings.as_deref(), status.into());
        if self.model.status != status {
            self.model.status = status;
            self.redraw_pending = true;
        }
    }

    /// Cancels a pending delete confirmation (e.g. after an error).
    pub fn cancel_confirm(&mut self) {
        if self.model.confirm_delete.take().is_some() {
            self.pending_delete = None;
            self.stats.cancelled += 1;
            self.mark_dirty();
        }
    }

    /// Builds the rows: synthetic "new save" row first, then the slot list in
    /// directory order (`SlotManager::list` is sorted by slot name).
    fn apply_views(&mut self, views: &[SlotView], keep_first: bool) {
        let previous_selected = if keep_first {
            None
        } else {
            self.selected_slot()
        };
        self.new_slot = next_slot_name(views);
        let mut rows = Vec::with_capacity(views.len() + 1);
        let mut row_sources = Vec::with_capacity(views.len() + 1);
        row_sources.push(SlotSource::Own);
        rows.push(SaveSlotRow {
            slot: self.new_slot.clone(),
            label: format!("New save: {}", self.new_slot),
            detail: format!(
                "New save slot '{}' — press Save (or Enter) to write the current game to appdata/saves/{}.gwesave.",
                self.new_slot, self.new_slot
            ),
            valid: true,
            existing: false,
            is_quick: false,
            is_autosave: false,
        });
        for view in views {
            let slot = view.info.slot.clone();
            row_sources.push(view.info.source);
            let (label, detail) = locale::row(self.strings.as_deref(), view);
            rows.push(SaveSlotRow {
                label,
                detail,
                // A slot with an accepted, not yet finished write cannot be
                // loaded from the menu (its file is not the accepted version).
                valid: view.can_load(),
                existing: true,
                is_quick: slot == QUICK_SLOT,
                is_autosave: slot == AUTOSAVE_SLOT,
                slot,
            });
        }
        if let Some(strings) = &self.strings {
            if let Some(save) = strings.resolve("ui_mm_save_game").filter(|s| !s.trim().is_empty()) {
                rows[0].label = format!("{save} (+) {}", self.new_slot);
                rows[0].detail = format!("{save} [Enter]\nappdata/saves/{}.gwesave", self.new_slot);
            }
        }
        self.model.rows = rows;
        self.row_sources = row_sources;
        self.model.selected = if keep_first {
            // Prefer the first existing slot (or quick / autosave) over the
            // new-slot row when there is anything to load.
            self.model
                .rows
                .iter()
                .position(|row| row.existing)
                .unwrap_or(0)
        } else {
            previous_selected
                .filter(|_| self.model.selected != 0)
                .and_then(|slot| self.model.rows.iter().position(|row| row.slot == slot))
                .unwrap_or_else(|| {
                    self.model
                        .selected
                        .min(self.model.rows.len().saturating_sub(1))
                })
        };
        let selected = &self.model.rows[self.model.selected];
        if !self.model.rows.iter().any(|row| row.slot == selected.slot && row.existing) {
            // The confirmation target disappeared (deleted elsewhere).
            self.model.confirm_delete = None;
            self.pending_delete = None;
        }
        if let Some((slot, source)) = &self.pending_delete {
            // Plan 70 S2: the confirmed row must still exist with the same
            // source — an own and a legacy row may share the slot name.
            if !self
                .model
                .rows
                .iter()
                .zip(&self.row_sources)
                .any(|(row, row_source)| row.slot == *slot && row_source == source && row.existing)
            {
                self.model.confirm_delete = None;
                self.pending_delete = None;
            }
        }
    }

    fn mark_dirty(&mut self) {
        self.rebuild_pending = true;
    }

    // ---- actions ---------------------------------------------------------

    /// Default activation of the selected row (`Enter` / `Space` without a
    /// focused button): `Loaded` for an existing valid slot, `Save` for the
    /// new-slot row.
    fn activate_selected(&mut self) -> Option<SaveMenuAction> {
        let row = self.model.selected_row()?.clone();
        if !row.existing {
            return self.request_save();
        }
        if row.valid {
            self.request_load()
        } else {
            if self.strings.is_some() {
                self.set_status(row.detail);
                return None;
            }
            self.set_status(format!(
                "Slot '{}' is invalid (see preview); Delete removes the file",
                row.slot
            ));
            None
        }
    }

    // (invalid slot reasons live in the row detail built by `save_app`)

    /// Save action for the selected row (creates the new slot or overwrites).
    fn request_save(&mut self) -> Option<SaveMenuAction> {
        if self.scanning || self.first_scan { return None; }
        let row = self.model.selected_row()?.clone();
        if self.model.confirm_delete.is_some() {
            return None;
        }
        if !row.existing {
            return Some(SaveMenuAction::Create(row.slot));
        }
        // A legacy row is an explicit import, never permission to replace
        // an own file of the same name.
        if self.row_sources[self.model.selected] == SlotSource::Legacy || !row.valid {
            return None;
        }
        Some(SaveMenuAction::Save(row.slot))
    }

    /// Load action for the selected row (only an existing valid slot). A
    /// legacy row carries its explicit source (plan 70 S2).
    fn request_load(&mut self) -> Option<SaveMenuAction> {
        if self.scanning || self.first_scan { return None; }
        if self.model.confirm_delete.is_some() {
            return None;
        }
        let row = self.model.selected_row()?.clone();
        if !row.can_load() {
            if self.strings.is_some() {
                let key = if row.existing { "Invalid save" } else { "Create a save first" };
                self.set_status(format!("{} — {}", row.slot, locale::text(self.strings.as_deref(), key)));
                return None;
            }
            self.set_status(if row.existing {
                format!("Slot '{}' is invalid and cannot be loaded", row.slot)
            } else {
                format!("Slot '{}' is a new save; press Save to create it", row.slot)
            });
            return None;
        }
        let index = self.model.selected.min(self.model.rows.len() - 1);
        let source = self
            .row_sources
            .get(index)
            .copied()
            .unwrap_or(SlotSource::Own);
        if source == SlotSource::Own {
            Some(SaveMenuAction::Load(row.slot))
        } else {
            Some(SaveMenuAction::LoadSource {
                slot: row.slot,
                source,
            })
        }
    }

    /// Delete action: the first activation enters the confirmation state, the
    /// second (or the `Confirm` button) returns [`SaveMenuAction::Delete`] for
    /// an own row or [`SaveMenuAction::DeleteSource`] for a legacy row (plan
    /// 70 S2 — an inherited legacy save is removed only through the explicit
    /// source of the selected row).
    fn request_delete(&mut self) -> Option<SaveMenuAction> {
        if self.scanning || self.first_scan { return None; }
        if let Some(slot) = self.model.confirm_delete.clone() {
            self.model.confirm_delete = None;
            let source = self
                .pending_delete
                .take()
                .filter(|(pending, _)| *pending == slot)
                .map(|(_, source)| source)
                .unwrap_or(SlotSource::Own);
            return Some(if source == SlotSource::Own {
                SaveMenuAction::Delete(slot)
            } else {
                SaveMenuAction::DeleteSource { slot, source }
            });
        }
        let row = self.model.selected_row()?.clone();
        if !row.can_delete() {
            if self.strings.is_some() {
                self.set_status(locale::text(self.strings.as_deref(), "Create a save first"));
                return None;
            }
            self.set_status(format!(
                "Slot '{}' has no file to delete (press Save to create it)",
                row.slot
            ));
            return None;
        }
        let index = self.model.selected.min(self.model.rows.len() - 1);
        let source = self
            .row_sources
            .get(index)
            .copied()
            .unwrap_or(SlotSource::Own);
        self.model.confirm_delete = Some(row.slot.clone());
        self.pending_delete = Some((row.slot, source));
        self.stats.confirmations += 1;
        self.mark_dirty();
        None
    }

    fn delete_cancelled_status(&mut self) {
        let status = self.strings.as_ref().and_then(|strings| {
            let delete = strings.resolve("ui_mm_delete")?;
            let cancel = strings.resolve("ui_mm_cancel")?;
            Some(format!("{delete} — {cancel}"))
        });
        self.set_status(status.unwrap_or_else(|| "Delete cancelled".to_owned()));
    }

    fn request_close(&mut self) -> Option<SaveMenuAction> {
        if self.model.confirm_delete.take().is_some() {
            self.pending_delete = None;
            self.stats.cancelled += 1;
            self.delete_cancelled_status();
        } else {
            self.close();
        }
        self.mark_dirty();
        None
    }

    fn apply_button_action(&mut self, button: &str) -> Option<SaveMenuAction> {
        match button {
            "save" => {
                if self.model.confirm_delete.is_some() {
                    None
                } else {
                    self.request_save()
                }
            }
            "load" => self.request_load(),
            "delete" => self.request_delete(),
            "close" => self.request_close(),
            _ => None,
        }
    }

    // ---- input -----------------------------------------------------------

    /// Handles one key edge while the menu is open. Returns an action when
    /// the key activates a row / button. The host routes every key here while
    /// [`SaveMenuApp::is_open`] is true (F5 / F9 never fire while the menu is
    /// open).
    pub fn handle_key(&mut self, key: UiKey, pressed: bool, repeat: bool) -> Option<SaveMenuAction> {
        if !self.open || !pressed {
            return None;
        }
        if repeat && !matches!(key, UiKey::Up | UiKey::Down) {
            return None;
        }
        if self.model.confirm_delete.is_some() {
            return match key {
                UiKey::Enter | UiKey::Space => {
                    // A focused button (Confirm / Cancel) handles the key
                    // itself; without button focus the key confirms.
                    if self.button_focused() {
                        self.feed_tree_key(key)
                    } else {
                        self.request_delete()
                    }
                }
                UiKey::Tab | UiKey::BackTab | UiKey::Left | UiKey::Right => {
                    // Trap traversal inside the two modal choices. Start on Cancel.
                    if let Some(nodes) = &self.nodes {
                        let target = if self.tree.focused() == Some(nodes.close_button) {
                            nodes.delete_button
                        } else {
                            nodes.close_button
                        };
                        self.tree.set_focus(Some(target));
                        self.redraw_pending = true;
                    }
                    None
                }
                UiKey::Escape => self.request_close(),
                _ => None,
            };
        }
        match key {
            UiKey::Up | UiKey::Down => {
                let delta = if matches!(key, UiKey::Up) { -1 } else { 1 };
                if self.model.move_selection(delta) {
                    self.stats.selections += 1;
                    self.mark_dirty();
                }
                None
            }
            UiKey::Escape => self.request_close(),
            UiKey::Enter | UiKey::Space => {
                // A focused button consumes the activation first. Whether the
                // button returns a command or handles the key internally
                // (Close, a refused Load, the first Delete press), one key
                // press is one action: never fall through to the slot row.
                if self.button_focused() {
                    return self.feed_tree_key(key);
                }
                if let Some(action) = self.feed_tree_key(key) {
                    return Some(action);
                }
                self.activate_selected()
            }
            UiKey::Tab | UiKey::BackTab | UiKey::Left | UiKey::Right => {
                self.feed_tree_key(key);
                None
            }
        }
    }

    /// `true` when the keyboard focus is on one of the four action buttons.
    /// A focused button handles `Enter` / `Space` itself (the tree emits
    /// `Click(button)`), so the same key press must not also activate the
    /// selected slot row (plan 75 M1).
    fn button_focused(&self) -> bool {
        let Some(nodes) = self.nodes.as_ref() else {
            return false;
        };
        matches!(
            self.tree.focused(),
            Some(id)
                if id == nodes.save_button
                    || id == nodes.load_button
                    || id == nodes.delete_button
                    || id == nodes.close_button
        )
    }

    /// Sends one key to the retained tree (focus traversal / focused button
    /// activation) and maps a button click to an action.
    fn feed_tree_key(&mut self, key: UiKey) -> Option<SaveMenuAction> {
        let layout = self.layout.clone()?;
        self.tree
            .handle_event(UiEvent::Key { key, pressed: true }, &layout);
        let actions = self.tree.take_actions();
        self.handle_ui_actions(&actions)
    }

    /// Sends one pointer / wheel event to the open panel. Returns `true` when
    /// the panel consumed the event (it is open).
    pub fn send_event(&mut self, viewport: [f32; 2], event: UiEvent) -> Option<SaveMenuAction> {
        if !self.open {
            return None;
        }
        if let UiEvent::PointerMove { x, y } = event {
            self.pointer = Some([x, y]);
        } else if matches!(event, UiEvent::FocusLost) {
            self.pointer = None;
        }
        // Never consume a resize or activate a button from a stale layout.
        if self.viewport != viewport && !matches!(event, UiEvent::FocusLost) {
            return None;
        }
        let Some(layout) = self.layout.clone() else {
            self.rebuild_pending = true;
            return None;
        };
        self.tree.handle_event(event, &layout);
        let actions = self.tree.take_actions();
        let mut out = self.handle_ui_actions(&actions);
        if out.is_none() {
            if let Some(nodes) = self.nodes.as_ref() {
                if let Some(off) = self.tree.scroll_offset(nodes.list) {
                    if (off - self.model.offset).abs() > 0.01 {
                        self.model.offset = off;
                        self.redraw_pending = true;
                    }
                }
            }
        }
        // A click outside the panel closes the menu (unless a delete
        // confirmation is pending: outside clicks then cancel it).
        if matches!(event, UiEvent::PointerDown { .. }) {
            if let Some(p) = self.pointer {
                if self.tree.hit_test(&layout, p).is_none() {
                    if self.model.confirm_delete.is_some() {
                        self.cancel_confirm();
                        self.delete_cancelled_status();
                    } else {
                        self.close();
                    }
                    out = None;
                }
            }
        }
        if self.rebuild_pending {
            // structural change: rebuild on the next sync
        } else if self.tree.visual_revision() != self.last_visual_rev {
            self.redraw_pending = true;
        }
        out
    }

    fn handle_ui_actions(&mut self, actions: &[UiAction]) -> Option<SaveMenuAction> {
        let Some(nodes) = self.nodes.clone() else {
            return None;
        };
        for action in actions {
            match action {
                UiAction::RowClicked(id, row) if *id == nodes.list => {
                    if self.model.confirm_delete.is_none() && self.model.select(*row as usize) {
                        self.stats.selections += 1;
                        self.mark_dirty();
                    }
                }
                UiAction::Click(id)
                    if *id == nodes.save_button
                        || *id == nodes.load_button
                        || *id == nodes.delete_button
                        || *id == nodes.close_button =>
                {
                    let name = if *id == nodes.save_button {
                        "save"
                    } else if *id == nodes.load_button {
                        "load"
                    } else if *id == nodes.delete_button {
                        "delete"
                    } else {
                        "close"
                    };
                    return self.apply_button_action(name);
                }
                _ => {}
            }
        }
        None
    }

    // ---- update / draw ---------------------------------------------------

    pub fn set_user_scale(&mut self, scale: f32) {
        if self.user_scale != scale {
            self.user_scale = scale;
            self.redraw_pending = true;
        }
    }

    fn panel_scale(&self) -> f32 {
        crate::ui_lua_app::panel_scale(
            self.viewport,
            self.user_scale,
            [gwe_ui::SAVE_PANEL_WIDTH, gwe_ui::SAVE_PANEL_HEIGHT],
        )
    }

    /// Per-frame update: rebuilds the retained UI when the state or viewport
    /// changed and clears the draw list while closed. `shaper` is the host's
    /// shared text shaper. Returns `true` when the draw list changed.
    pub fn sync(&mut self, viewport: [f32; 2], _dt: f32, shaper: &mut TextShaper) -> bool {
        let vw = viewport[0].max(1.0);
        let vh = viewport[1].max(1.0);
        if (vw - self.viewport[0]).abs() > 0.01 || (vh - self.viewport[1]).abs() > 0.01 {
            self.viewport = [vw, vh];
            self.redraw_pending = true;
        }
        if !self.open {
            if self.draw.vertices.is_empty() && self.nodes.is_none() {
                self.rebuild_pending = false;
                self.redraw_pending = false;
                return false;
            }
            self.rebuild_pending = false;
            self.redraw_pending = false;
            self.tree = UiTree::new(self.theme.clone());
            self.engine.invalidate();
            self.layout = None;
            self.nodes = None;
            self.draw = UiDrawList::new();
            self.revision += 1;
            self.stats.vertices = 0;
            self.stats.indices = 0;
            self.stats.glyph_quads = 0;
            return true;
        }
        if self.rebuild_pending || self.layout.is_none() {
            self.rebuild(shaper);
            return true;
        }
        if self.redraw_pending {
            self.redraw(shaper);
            return true;
        }
        false
    }

    fn rebuild(&mut self, shaper: &mut TextShaper) {
        let t = Instant::now();
        self.rebuild_pending = false;
        self.redraw_pending = false;
        let mut tree = UiTree::new(self.theme.clone());
        let root = tree.root();
        let nodes = build_save_menu(&mut tree, root, &self.model);
        if let Some(strings) = &self.strings {
            let confirming = self.model.confirm_delete.is_some();
            let text = |key: &str| strings.resolve(key).filter(|s| !s.trim().is_empty());
            if let (Some(save), Some(load)) = (text("ui_mm_save_game"), text("ui_mm_load_game")) {
                let count = self.model.rows.iter().filter(|row| row.existing).count();
                tree.set_text(nodes.title, format!("{save} / {load} ({count})"));
            }
            if let Some(slot) = &self.model.confirm_delete {
                if let (Some(question), Some(confirm), Some(cancel)) = (
                    text("ui_mm_delete_existing_file_q"), text("gw_evo_ui_confirm"), text("ui_mm_cancel"),
                ) {
                    tree.set_text(nodes.detail, format!("{question}\n{slot}\n[Tab] {confirm} / {cancel}    [Esc] {cancel}"));
                    tree.set_text(nodes.status, format!("{confirm} — {slot}"));
                    for (id, hint) in nodes.hint_nodes.iter().zip(["[← / →]", "[Enter]", "[Tab]", "[Esc]"]) {
                        tree.set_text(*id, hint);
                    }
                }
            }
            for (id, key) in [
                (nodes.save_button, "ui_mm_save"),
                (nodes.load_button, if text("ui_mm_load_game").is_some() { "ui_mm_load_game" } else { "ui_mm_load" }),
                (nodes.delete_button, if confirming { "gw_evo_ui_confirm" } else { "ui_mm_delete" }),
                (nodes.close_button, if confirming { "ui_mm_cancel" } else { "gw_evo_ui_close" }),
            ] {
                if let Some(label) = strings.resolve(key).filter(|s| !s.trim().is_empty()) {
                    tree.set_text(id, label);
                }
            }
        }
        // Keep Cancel selected even when Tab came before the next layout.
        if self.model.confirm_delete.is_some() && self.nodes.as_ref().is_some_and(|old|
            self.tree.focused() == Some(old.close_button)) {
            tree.set_focus(Some(nodes.close_button));
        }
        self.tree = tree;
        // A fresh tree shares revision 0 with the previous one: drop the
        // layout cache so the new tree is laid out for real.
        self.engine.invalidate();
        let scale = self.panel_scale();
        let layout = self
            .engine
            .layout(&self.tree, shaper, self.viewport, scale)
            .clone();
        self.draw.build_into(&self.tree, &layout, shaper);
        self.last_visual_rev = self.tree.visual_revision();
        self.nodes = Some(nodes);
        self.layout = Some(layout);
        self.revision += 1;
        self.stats.rebuilds += 1;
        self.stats.last_build_ms = t.elapsed().as_secs_f64() * 1000.0;
        self.stats.vertices = self.draw.vertices.len();
        self.stats.indices = self.draw.indices.len();
        self.stats.glyph_quads = self.draw.glyph_quads;
        self.stats.rows = self.model.rows.len();
        self.stats.selected = self.model.selected;
    }

    fn redraw(&mut self, shaper: &mut TextShaper) {
        self.redraw_pending = false;
        let t = Instant::now();
        // Keep focus and selection across physical viewport changes.
        let scale = self.panel_scale();
        let layout = self.engine.layout(&self.tree, shaper, self.viewport, scale);
        self.draw.build_into(&self.tree, layout, shaper);
        self.layout = Some(layout.clone());
        self.last_visual_rev = self.tree.visual_revision();
        self.revision += 1;
        self.stats.redraws += 1;
        self.stats.last_draw_ms = t.elapsed().as_secs_f64() * 1000.0;
        self.stats.vertices = self.draw.vertices.len();
        self.stats.indices = self.draw.indices.len();
        self.stats.glyph_quads = self.draw.glyph_quads;
    }

    /// Row height of the slot list in `dp` (`SaveMenuModel` layout), for
    /// pointer tests.
    pub const fn row_height() -> f32 {
        gwe_ui::save_menu::SAVE_ROW_HEIGHT
    }

    /// Whether the selected row label carries the `[invalid]` marker.
    pub fn selected_is_invalid(&self) -> bool {
        self.model
            .selected_row()
            .map_or(false, |row| row.existing && !row.valid)
    }

    /// Label marker constant re-exported for tests.
    pub const fn invalid_mark() -> &'static str {
        INVALID_MARK
    }

    /// Button handler test hook: clicks the button by pointer coordinates.
    #[cfg(test)]
    fn click_point(&mut self, x: f32, y: f32) -> Option<SaveMenuAction> {
        self.send_event(self.viewport, UiEvent::PointerMove { x, y });
        self.send_event(
            self.viewport,
            UiEvent::PointerDown {
                button: PointerButton::Left,
            },
        );
        self.send_event(
            self.viewport,
            UiEvent::PointerUp {
                button: PointerButton::Left,
            },
        )
    }
}

/// First free `saveN` slot name (starting at `save1`) for the new-save row.
///
/// Every listed slot counts as taken, including a [`SlotView::pending`] slot
/// whose write was accepted but has not landed on disk yet (plan 62 Q1): the
/// name is reserved until the write finishes, so two new saves cannot get the
/// same name. Names are compared ASCII case-insensitively (plan 75 M2):
/// Windows file names ignore case, so an existing or pending `Save1` occupies
/// `save1` too, and offering it would overwrite the same file.
pub fn next_slot_name(views: &[SlotView]) -> String {
    let occupied: std::collections::HashSet<_> = views.iter()
        .map(|view| view.info.slot.to_ascii_lowercase()).collect();
    for n in 1..=views.len() + 1 {
        let candidate = format!("{NEW_SLOT_PREFIX}{n}");
        if !occupied.contains(&candidate) {
            return candidate;
        }
    }
    unreachable!("more candidates than occupied names")
}


#[cfg(test)]
mod tests;
