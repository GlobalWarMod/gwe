//! Rust-side dialogue screen of the app (wave 19D).
//!
//! [`DialogApp`] builds a retained `gwe-ui` panel ([`gwe_ui::dialog::build_dialog`])
//! from the live dialogue state of the Lua API crate ([`SharedDialogs`]) and
//! feeds its draw list into the same UI pass as the HUD (`ui_lua_app` appends
//! it after the Lua screen and the HUD: same `TextShaper`, glyph atlas and
//! frame).
//!
//! Texts are the real GW dialogue strings: `<text>` values are localization
//! keys resolved through the game string table (`gamedata/configs/text/<lang>`)
//! with the raw value as fallback (literal texts). Whitespace inside a phrase
//! is collapsed to one line so the panel wraps it itself.
//!
//! Interaction:
//! * `Up` / `Down` — move the selection over the reply rows (locked rows are
//!   listed too: the detail line explains why they are locked);
//! * `Enter` / `Space` — say the selected reply (or report the lock reason);
//! * `Escape` — close the panel;
//! * pointer move / click — hover, row select, `Choose` / `Close` buttons.
//!
//! The panel is opened by [`DialogApp::open_dialog`] (`--dialog <id>`); every
//! step drives the real `gwe-dialogs` engine through [`SharedDialogs`], so
//! info flags, built-in actions and the session event log are the same the
//! Lua `gwe.dialogs.*` API sees.

use std::sync::{Arc, OnceLock};
use std::time::Instant;

use gwe_lua_api::{DialogSnapshot, SharedDialogs};
use gwe_ui::dialog::{
    build_dialog, DialogModel, DialogNav, DialogNodes, DialogReplyRow, DIALOG_ROW_HEIGHT,
};
use gwe_ui::{
    LayoutEngine, TextShaper, Theme, UiAction, UiDrawList, UiEvent, UiKey, UiLayout, UiTree,
};

/// Collapses whitespace of a dialogue text into single spaces (the GW string
/// table stores the lines with the XML indentation).
pub fn collapse_ws(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Counters of the dialogue screen layer.
#[derive(Clone, Debug, Default)]
pub struct DialogAppStats {
    pub rebuilds: u64,
    pub redraws: u64,
    pub last_build_ms: f64,
    pub last_draw_ms: f64,
    pub vertices: usize,
    pub indices: usize,
    pub glyph_quads: usize,
    pub dialogs_opened: u64,
    pub selections: u64,
    pub locked_selections: u64,
    pub closed: u64,
    pub rows: usize,
    pub selected: usize,
    pub errors: u64,
}

/// Dialogue panel state and retained UI of the application.
pub struct DialogApp {
    pub remote: bool,
    pub orders_synced: bool,
    pub remote_reply: Option<u8>,
    companion_offer: u8,
    companion_reply: Option<u8>,
    companion_pending: Option<u8>,
    companion_status: Option<&'static str>,
    task_labels: Option<[String; 4]>,
    dialogs: SharedDialogs,
    strings: Arc<gwe_ui_xray::StringTable>,
    theme: Theme,
    tree: UiTree,
    engine: LayoutEngine,
    layout: Option<UiLayout>,
    user_scale: f32,
    viewport: [f32; 2],
    draw: UiDrawList,
    nodes: Option<DialogNodes>,
    revision: u64,
    last_visual_rev: u64,
    snapshot: Option<DialogSnapshot>,
    selected: usize,
    scroll: f32,
    status: String,
    pointer: Option<[f32; 2]>,
    rebuild_pending: bool,
    redraw_pending: bool,
    stats: DialogAppStats,
}

impl DialogApp {
    /// Wraps the shared dialogue state and the localization string table.
    /// Builds nothing until [`DialogApp::open_dialog`] is called.
    pub fn new(dialogs: SharedDialogs, strings: Arc<gwe_ui_xray::StringTable>) -> Self {
        Self::from_theme(Theme::default(), dialogs, strings)
    }

    /// [`DialogApp::new`] over an explicit theme (tests / custom fonts).
    pub fn from_theme(
        theme: Theme,
        dialogs: SharedDialogs,
        strings: Arc<gwe_ui_xray::StringTable>,
    ) -> Self {
        Self {
            remote: false,
            orders_synced: false,
            remote_reply: None,
            companion_offer: 0,
            companion_reply: None,
            companion_pending: None,
            companion_status: None,
            task_labels: None,
            dialogs,
            strings,
            theme,
            tree: UiTree::new(Theme::default()),
            engine: LayoutEngine::new(),
            layout: None,
            user_scale: 1.0,
            viewport: [1280.0, 720.0],
            draw: UiDrawList::new(),
            nodes: None,
            revision: 0,
            last_visual_rev: 0,
            snapshot: None,
            selected: 0,
            scroll: 0.0,
            status: String::new(),
            pointer: None,
            rebuild_pending: true,
            redraw_pending: false,
            stats: DialogAppStats::default(),
        }
    }

    // ---- state -----------------------------------------------------------

    /// Draw list of the current frame (valid after [`DialogApp::sync`]).
    pub fn draw(&self) -> &UiDrawList {
        &self.draw
    }

    /// Current revision: changes whenever the drawn output changed.
    pub fn revision(&self) -> u64 {
        self.revision
    }

    /// Counters of the last update.
    pub fn stats(&self) -> &DialogAppStats {
        &self.stats
    }

    /// The panel is open (a dialog session is active).
    pub fn is_open(&self) -> bool {
        self.snapshot.is_some()
    }

    /// Id of the open dialog, if any.
    pub fn dialog_id(&self) -> Option<&str> {
        self.snapshot.as_ref().map(|s| s.id.as_str())
    }

    /// Current phrase id of the open dialog.
    pub fn phrase_id(&self) -> Option<&str> {
        self.snapshot.as_ref().map(|s| s.phrase.as_str())
    }

    /// Snapshot of the open session.
    pub fn snapshot(&self) -> Option<&DialogSnapshot> {
        self.snapshot.as_ref()
    }

    /// Selected reply row.
    pub fn selected(&self) -> usize {
        self.selected
    }

    /// Status line of the panel.
    pub fn status(&self) -> &str {
        &self.status
    }

    /// One-line report for the app summary.
    pub fn report_line(&self) -> String {
        let s = &self.stats;
        format!(
            "dialog: {} | {} rebuilds {} redraws | last build {:.2} ms draw {:.2} ms | {} vertices, {} indices, {} glyph quads | {} opened, {} selection(s) ({} locked), {} closed, {} error(s) | {} row(s), selected {} | revision {}",
            match (&self.snapshot, self.is_open()) {
                (Some(snap), _) => format!(
                    "{} phrase {} ({})",
                    snap.id,
                    snap.phrase,
                    if snap.finished {
                        format!("finished: {}", snap.finish_reason.clone().unwrap_or_default())
                    } else {
                        format!("{} replies", snap.replies.len())
                    }
                ),
                (None, _) => "closed".to_owned(),
            },
            s.rebuilds,
            s.redraws,
            s.last_build_ms,
            s.last_draw_ms,
            s.vertices,
            s.indices,
            s.glyph_quads,
            s.dialogs_opened,
            s.selections,
            s.locked_selections,
            s.closed,
            s.errors,
            s.rows,
            s.selected,
            self.revision
        )
    }

    // ---- localization ----------------------------------------------------

    /// Imported phrase IDs from the campaign Lua VM.
    pub(crate) fn set_task_labels(&mut self, keys: &str) {
        self.task_labels = keys
            .split('|')
            .map(str::to_owned)
            .collect::<Vec<_>>()
            .try_into()
            .ok();
    }

    /// Localized text of a dialogue `<text>` value: the string table entry
    /// when present, otherwise the raw value (literal texts), whitespace
    /// collapsed to one line.
    pub fn localize(&self, text: &str) -> String {
        if let Some(labels) = &self.task_labels {
            let keys = [
                "gwe_dynamic_accept",
                "gwe_dynamic_more",
                "gwe_dynamic_deliver",
                "gwe_dynamic_cancel",
            ];
            if let Some(value) = keys
                .iter()
                .position(|k| *k == text)
                .and_then(|i| self.strings.resolve(&labels[i]))
            {
                return collapse_ws(value);
            }
        }
        if text.is_empty() {
            return String::new();
        }
        if text == "gwe_dynamic_intro" {
            if let Some((task, item, count, reward, _)) = self.dialogs.live_delivery() {
                let item = self
                    .dialogs
                    .supply_label(&item)
                    .and_then(|id| self.strings.resolve(&id).map(str::to_owned))
                    .unwrap_or(item);
                let bounty = item.starts_with("npc:");
                let item = item.trim_end_matches(":done");
                let key = if bounty {
                    format!("{task}_about")
                } else {
                    format!("{task}_fetch_about")
                };
                let intro = self
                    .strings
                    .resolve(&key)
                    .or_else(|| self.strings.resolve(text))
                    .unwrap_or(text);
                let terms = self
                    .strings
                    .resolve(if bounty {
                        "gwe_dynamic_bounty"
                    } else {
                        "gwe_dynamic_terms"
                    })
                    .unwrap_or("{item} × {count} / {reward}")
                    .replace("{item}", &item)
                    .replace("{count}", &count.to_string())
                    .replace("{reward}", &reward.to_string());
                let prizes = self
                    .dialogs
                    .live_prizes()
                    .into_iter()
                    .map(|section| {
                        self.dialogs
                            .supply_label(&section)
                            .and_then(|id| self.strings.resolve(&id).map(str::to_owned))
                            .unwrap_or(section)
                    })
                    .collect::<Vec<_>>()
                    .join(", ");
                return collapse_ws(&format!(
                    "{} {} {}",
                    intro.replace("%s", item),
                    terms,
                    prizes
                ));
            }
        }
        match self.strings.resolve(text) {
            Some(value) => collapse_ws(value),
            None if text.starts_with("gwe_companion_") => {
                static RUS: OnceLock<gwe_ui_xray::UiDocument> = OnceLock::new();
                static ENG: OnceLock<gwe_ui_xray::UiDocument> = OnceLock::new();
                let doc = if self.strings.language == "rus" {
                    RUS.get_or_init(|| gwe_ui_xray::UiDocument::parse_str(include_str!(
                        "../../../samples/campaign/gamedata/configs/text/rus/st_gwe_dynamic.xml"
                    )))
                } else {
                    ENG.get_or_init(|| gwe_ui_xray::UiDocument::parse_str(include_str!(
                        "../../../samples/campaign/gamedata/configs/text/eng/st_gwe_dynamic.xml"
                    )))
                };
                let value = doc.roots.iter().flat_map(|root| root.children_named("string"))
                    .find(|node| node.attr("id") == Some(text))
                    .and_then(|node| node.child("text"))
                    .map_or(text, |node| node.text.as_str());
                collapse_ws(value)
            }
            None => collapse_ws(text),
        }
    }

    // ---- dialog control --------------------------------------------------

    /// Opens `id` and shows the panel. Errors (unknown dialog, dynamic
    /// `init_func` dialog without a static start phrase) leave the panel
    /// closed and are reported in the status line.
    pub fn open_dialog(&mut self, id: &str) -> Result<(), String> {
        match self.dialogs.open(id) {
            Ok(snapshot) => {
                self.stats.dialogs_opened += 1;
                log::info!(
                    "dialog: opened '{}' phrase {} ({} replies, {} available)",
                    snapshot.id,
                    snapshot.phrase,
                    snapshot.replies.len(),
                    snapshot.replies.iter().filter(|r| r.available).count()
                );
                self.status = format!("Opened {} - phrase {}", id, snapshot.phrase);
                self.apply_snapshot(snapshot);
                Ok(())
            }
            Err(err) => {
                self.stats.errors += 1;
                log::warn!("dialog: cannot open '{}': {err}", id);
                self.snapshot = None;
                self.nodes = None;
                self.status = format!("Open failed: {err}");
                self.mark_dirty();
                Err(err)
            }
        }
    }

    /// Closes the panel and the dialog session.
    pub fn close_dialog(&mut self) {
        self.remote = false;
        self.remote_reply = None;
        self.companion_offer = 0;
        self.companion_reply = None;
        self.companion_pending = None;
        self.companion_status = None;
        if self.snapshot.take().is_some() {
            self.dialogs.close();
            self.stats.closed += 1;
            log::info!("dialog: closed panel");
        }
        self.selected = 0;
        self.scroll = 0.0;
        self.status.clear();
        self.mark_dirty();
    }

    fn apply_snapshot(&mut self, snapshot: DialogSnapshot) {
        self.snapshot = Some(snapshot);
        let rows = self.reply_rows();
        self.selected = DialogNav::first_available(&rows).unwrap_or(0);
        self.scroll = 0.0;
        self.mark_dirty();
    }

    pub(crate) fn set_companion_offer(&mut self, offer: u8) {
        self.companion_offer = offer;
        self.selected = self.selected.min(self.reply_count().saturating_sub(1));
        self.mark_dirty();
    }

    pub(crate) fn take_companion_reply(&mut self) -> Option<u8> {
        self.companion_reply.take()
    }

    pub(crate) fn finish_companion_reply(&mut self, offer: u8, success: bool) {
        if let Some(action) = self.companion_pending.take() {
            self.companion_status = Some(match (action, success) {
                (14, true) => "gwe_companion_hired",
                (_, true) => "gwe_companion_dismissed",
                (_, false) => "gwe_companion_unavailable",
            });
        }
        self.set_companion_offer(offer);
    }

    fn companion_key(&self, snapshot: &DialogSnapshot) -> Option<&'static str> {
        if snapshot.id != crate::live_dialog::ID || snapshot.finished
            || !matches!(snapshot.phrase.as_str(), "0" | "6")
        {
            return None;
        }
        match self.companion_offer {
            14 => Some("gwe_companion_hire"),
            15 => Some("gwe_companion_dismiss"),
            _ => None,
        }
    }

    fn reply_count(&self) -> usize {
        self.snapshot.as_ref().map_or(0, |snapshot| {
            snapshot.replies.len() + usize::from(self.companion_key(snapshot).is_some())
        })
    }

    /// Says the selected reply (or reports why it is locked).
    pub fn choose_selected(&mut self) {
        if self.companion_pending.is_some() || self.remote_reply.is_some() {
            return;
        }
        let Some(snapshot) = self.snapshot.clone() else {
            return;
        };
        if snapshot.finished {
            self.status = format!(
                "Dialog finished ({})",
                snapshot.finish_reason.clone().unwrap_or_default()
            );
            self.mark_dirty();
            return;
        }
        if self.selected == snapshot.replies.len() && self.companion_key(&snapshot).is_some() {
            self.companion_reply = Some(self.companion_offer);
            self.companion_pending = Some(self.companion_offer);
            self.companion_status = None;
            self.stats.selections += 1;
            self.mark_dirty();
            return;
        }
        self.companion_status = None;
        if snapshot.replies.is_empty() {
            self.status = "No replies".to_owned();
            self.mark_dirty();
            return;
        }
        let index = self.selected.min(snapshot.replies.len() - 1);
        let row = &snapshot.replies[index];
        if !row.available {
            self.stats.locked_selections += 1;
            let reason = row.reason().unwrap_or("condition not met").to_owned();
            self.status = format!("Reply {} is locked ({})", index + 1, reason);
            log::info!(
                "dialog: reply {} ('{}') is locked: {}",
                index,
                row.phrase,
                reason
            );
            self.mark_dirty();
            return;
        }
        let engine_index = row.index;
        if self.remote {
            // The server alone can settle the exchange.
            if self.remote_reply.is_none() {
                self.remote_reply = u8::try_from(engine_index).ok();
                self.stats.selections += 1;
            }
            return;
        }
        match self.dialogs.select_presented(engine_index, snapshot.revision) {
            Ok(step) => {
                self.stats.selections += 1;
                log::info!(
                    "dialog: said phrase {} '{}' ({} reply/replies, finished {})",
                    step.phrase,
                    self.localize(&step.text),
                    step.snapshot.as_ref().map_or(0, |s| s.replies.len()),
                    step.finished
                );
                self.status = if step.finished {
                    format!(
                        "Said phrase {} - finished ({})",
                        step.phrase,
                        step.finish_reason.clone().unwrap_or_default()
                    )
                } else {
                    format!(
                        "Said phrase {} - {} replies",
                        step.phrase,
                        step.snapshot.as_ref().map_or(0, |s| s.replies.len())
                    )
                };
                match step.snapshot {
                    // A `to` jump ends the session without a next phrase.
                    Some(snapshot) => self.apply_snapshot(snapshot),
                    None => {
                        let current = self.dialogs.current();
                        match current {
                            Some(snapshot) => self.apply_snapshot(snapshot),
                            None => self.close_dialog(),
                        }
                    }
                }
            }
            Err(err) => {
                self.stats.errors += 1;
                log::warn!("dialog: select({engine_index}) failed: {err}");
                self.status = format!("Select failed: {err}");
                self.mark_dirty();
            }
        }
    }

    fn mark_dirty(&mut self) {
        self.rebuild_pending = true;
    }

    // ---- model -----------------------------------------------------------

    /// Localized reply rows of the current phrase.
    pub fn reply_rows(&self) -> Vec<DialogReplyRow> {
        let Some(snapshot) = &self.snapshot else {
            return Vec::new();
        };
        let mut rows: Vec<_> = snapshot
            .replies
            .iter()
            .map(|reply| {
                let row = DialogReplyRow::new(reply.index, reply.phrase.clone(), self.localize(&reply.text))
                    .key(reply.text.clone())
                    .available(reply.available, if snapshot.id == "gwe_dynamic" { String::new() } else { reply.reason().unwrap_or("").to_owned() })
                    .final_phrase(reply.is_final)
                    .dummy(reply.is_dummy);
                row
            })
            .collect();
        if let Some(key) = self.companion_key(snapshot) {
            rows.push(
                DialogReplyRow::new(rows.len(), key, self.localize(key))
                    .key(key)
                    .available(self.companion_pending.is_none(), String::new()),
            );
        }
        rows
    }

    /// Panel model of the current state.
    pub fn model(&self) -> DialogModel {
        let Some(snapshot) = &self.snapshot else {
            return DialogModel::default();
        };
        let replies = self.reply_rows();
        DialogModel {
            dialog_id: snapshot.id.clone(),
            caption: snapshot
                .caption
                .as_deref()
                .map(|c| self.localize(c))
                .unwrap_or_default(),
            phrase_id: snapshot.phrase.clone(),
            phrase: self.localize(if snapshot.id == "gwe_dynamic" && snapshot.phrase == "6" {
                "gwe_dynamic_intro"
            } else {
                &snapshot.text
            }),
            selected: if replies.is_empty() {
                0
            } else {
                self.selected.min(replies.len() - 1)
            },
            replies,
            offset: self.scroll,
            status: if snapshot.id == crate::live_dialog::ID {
                self.companion_status.map_or_else(String::new, |key| self.localize(key))
            } else {
                self.status.clone()
            },
            finished: snapshot.finished,
            finish_reason: snapshot.finish_reason.clone().unwrap_or_default(),
            hints: DialogModel::default_hints(),
        }
    }

    // ---- update ----------------------------------------------------------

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
            [gwe_ui::DIALOG_PANEL_WIDTH, gwe_ui::DIALOG_PANEL_HEIGHT],
        )
    }

    /// Per-frame update: rebuilds the retained UI when the state changed.
    /// `shaper` is the host's text shaper (shared with the Lua screen and the
    /// HUD glyph atlas). Returns `true` when the draw list changed.
    pub fn sync(&mut self, viewport: [f32; 2], _dt: f32, shaper: &mut TextShaper) -> bool {
        let vw = viewport[0].max(1.0);
        let vh = viewport[1].max(1.0);
        let mut dirty = self.rebuild_pending;
        if (vw - self.viewport[0]).abs() > 0.01 || (vh - self.viewport[1]).abs() > 0.01 {
            self.viewport = [vw, vh];
            self.redraw_pending = true;
        }
        // Follow the shared state if the dialogue moved outside the panel
        // (a Lua module drove the same `SharedDialogs`).
        if let Some(snapshot) = self.dialogs.current() {
            let same = self
                .snapshot
                .as_ref()
                .map_or(false, |current| *current == snapshot);
            if !same {
                self.snapshot = Some(snapshot);
                self.rebuild_pending = true;
                dirty = true;
            }
        } else if self.snapshot.is_some() {
            self.snapshot = None;
            self.rebuild_pending = true;
            dirty = true;
        }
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

    /// Rebuilds the tree, layout and draw list from the current state.
    fn rebuild(&mut self, shaper: &mut TextShaper) {
        let t = Instant::now();
        self.rebuild_pending = false;
        self.redraw_pending = false;
        let mut model = self.model();
        let mut tree = UiTree::new(self.theme.clone());
        let root = tree.root();
        let nodes = if self.snapshot.is_some() {
            let labels = (model.dialog_id == "gwe_dynamic").then(|| {
                Some(gwe_ui::dialog::DialogLabels {
                    title: self.strings.resolve("gwe_order_title")?,
                    locked: self.strings.resolve("gwe_order_locked")?,
                    choose: self.strings.resolve("gwe_order_choose")?,
                    close: self.strings.resolve("gwe_order_close")?,
                })
            }).flatten();
            if let Some(labels) = labels {
                let select = self.strings.resolve("gwe_order_select").unwrap_or(labels.choose);
                for (hint, label) in model.hints.iter_mut().zip([select, labels.choose, labels.close]) {
                    hint.label = label.to_owned();
                }
                Some(gwe_ui::dialog::build_dialog_with_labels(&mut tree, root, &model, Some(labels)))
            } else {
                Some(build_dialog(&mut tree, root, &model))
            }
        } else {
            None
        };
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
        self.nodes = nodes;
        self.layout = Some(layout);
        self.revision += 1;

        self.stats.rebuilds += 1;
        self.stats.last_build_ms = t.elapsed().as_secs_f64() * 1000.0;
        self.stats.vertices = self.draw.vertices.len();
        self.stats.indices = self.draw.indices.len();
        self.stats.glyph_quads = self.draw.glyph_quads;
        self.stats.rows = model.replies.len();
        self.stats.selected = model.selected;
    }

    /// Rebuilds only the draw list of the current tree (pointer hover).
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

    // ---- input -----------------------------------------------------------

    /// Handles one key edge. Returns `true` when the panel consumed the key
    /// (the host must not forward it to the Lua screen / gameplay).
    ///
    /// `repeat` marks an OS auto-repeat (`InputEvent::Key { repeat: true }`):
    /// holding `Enter` / `Space` must not say replies repeatedly and holding
    /// `Escape` must not re-close the panel, so those repeats are consumed
    /// without acting; `Up` / `Down` keep navigating on repeat.
    pub fn handle_key(&mut self, key: UiKey, pressed: bool, repeat: bool) -> bool {
        if !pressed || !self.is_open() {
            return false;
        }
        if repeat && !matches!(key, UiKey::Up | UiKey::Down) {
            return matches!(key, UiKey::Escape | UiKey::Enter | UiKey::Space);
        }
        match key {
            UiKey::Up | UiKey::Down => {
                let len = self.reply_count();
                let delta = if matches!(key, UiKey::Up) { -1 } else { 1 };
                if let Some(next) = DialogNav::step(Some(self.selected), len, delta) {
                    if next != self.selected {
                        self.selected = next;
                        self.status = format!("Selected reply {}/{}", next + 1, len.max(1));
                        self.mark_dirty();
                    }
                }
                true
            }
            UiKey::Enter | UiKey::Space => {
                self.choose_selected();
                true
            }
            UiKey::Escape => {
                self.close_dialog();
                true
            }
            _ => false,
        }
    }

    /// Sends a pointer / wheel event to the open panel. Returns `true` when
    /// the panel consumed the event (it is open).
    pub fn send_event(&mut self, viewport: [f32; 2], event: UiEvent) -> bool {
        if !self.is_open() {
            return false;
        }
        if let UiEvent::PointerMove { x, y } = event {
            self.pointer = Some([x, y]);
        } else if matches!(event, UiEvent::FocusLost) {
            self.pointer = None;
        }
        // Never consume a resize or activate a button from a stale layout.
        if self.viewport != viewport && !matches!(event, UiEvent::FocusLost) {
            return true;
        }
        let Some(layout) = self.layout.clone() else {
            self.rebuild_pending = true;
            return true;
        };
        self.tree.handle_event(event, &layout);
        let actions = self.tree.take_actions();
        let nodes = self.nodes.clone();
        let mut structural = false;
        for action in actions {
            match action {
                UiAction::RowClicked(id, row) if Some(id) == nodes.as_ref().map(|n| n.list) => {
                    let len = self.reply_count();
                    let row = (row as usize).min(len.saturating_sub(1));
                    if self.selected != row {
                        self.selected = row;
                        self.status = format!("Selected reply {}/{}", row + 1, len.max(1));
                    }
                    structural = true;
                }
                UiAction::Click(id) if Some(id) == nodes.as_ref().map(|n| n.choose_button) => {
                    self.choose_selected();
                    structural = true;
                }
                UiAction::Click(id) if Some(id) == nodes.as_ref().map(|n| n.close_button) => {
                    self.close_dialog();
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
        // A click outside the panel closes it.
        if matches!(event, UiEvent::PointerDown { .. }) {
            if let Some(p) = self.pointer {
                if self.tree.hit_test(&layout, p).is_none() {
                    self.close_dialog();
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

    /// Row height of the reply list (`dp`), re-exported for tests that map a
    /// pointer position onto a row.
    pub const fn row_height() -> f32 {
        DIALOG_ROW_HEIGHT
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gwe_lua_api::SharedInventory;
    use gwe_ui::{FontBook, PointerButton, Theme};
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

    const DIALOG_XML: &str = r#"<game_dialogs>
        <dialog id="arena">
            <phrase_list>
                <phrase id="0">
                    <text>arena_0</text>
                    <next>1</next>
                    <next>2</next>
                    <next>3</next>
                </phrase>
                <phrase id="1">
                    <text>arena_1</text>
                    <give_info>fight_given</give_info>
                    <next>11</next>
                    <next>12</next>
                </phrase>
                <phrase id="2">
                    <has_info>never_given</has_info>
                    <text>arena_2</text>
                </phrase>
                <phrase id="3">
                    <text>arena_3</text>
                </phrase>
                <phrase id="11">
                    <text>arena_11</text>
                </phrase>
                <phrase id="12">
                    <text>arena_12</text>
                </phrase>
            </phrase_list>
        </dialog>
    </game_dialogs>"#;

    fn synthetic_app() -> (DialogApp, std::path::PathBuf) {
        let id = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let root = std::env::temp_dir().join(format!(
            "gwe-dialog-app-{}-{id}",
            std::process::id()
        ));
        let dir = root.join("gamedata").join("configs").join("gameplay");
        std::fs::create_dir_all(&dir).expect("mkdir");
        std::fs::write(dir.join("dialogs_test.xml"), DIALOG_XML).expect("write dialogs");
        let mut strings = gwe_ui_xray::StringTable::empty("rus");
        strings.insert("arena_0", "Я хочу сразиться. Кто там в этот раз?");
        strings.insert("arena_1", "Первый бой.");
        strings.insert("arena_2", "Второй бой.");
        strings.insert("arena_3", "Я не готов.");
        strings.insert("arena_11", "Я готов.");
        strings.insert("arena_12", "Я не готов.");
        let dialogs = SharedDialogs::from_root(&root, SharedInventory::empty());
        let app = DialogApp::from_theme(test_theme(), dialogs, Arc::new(strings));
        (app, root)
    }

    #[test]
    fn collapse_ws_flattens_dialogue_text() {
        assert_eq!(collapse_ws("  два\n  слова  "), "два слова");
        assert_eq!(collapse_ws(""), "");
    }

    #[test]
    fn open_shows_localized_phrase_and_locked_reasons() {
        let (mut app, root) = synthetic_app();
        let mut shaper = test_shaper();
        let vp = [1920.0, 1080.0];
        // Closed: the first sync builds the empty tree and draws nothing.
        assert!(app.sync(vp, 1.0 / 60.0, &mut shaper), "first sync builds");
        assert!(app.draw().vertices.is_empty(), "closed panel draws nothing");
        assert!(!app.sync(vp, 1.0 / 60.0, &mut shaper), "steady state is cached");
        assert!(!app.handle_key(UiKey::Enter, true, false), "closed panel ignores keys");

        app.open_dialog("arena").expect("open");
        assert!(app.is_open());
        assert_eq!(app.dialog_id(), Some("arena"));
        assert_eq!(app.phrase_id(), Some("0"));
        let model = app.model();
        assert_eq!(model.phrase, "Я хочу сразиться. Кто там в этот раз?");
        let labels = model.labels();
        assert_eq!(labels.len(), 3);
        assert_eq!(labels[0], "  Первый бой.");
        assert_eq!(labels[1], "  [locked] Второй бой.  - has_info:never_given");
        assert_eq!(labels[2], "  Я не готов.");
        assert_eq!(model.selected, 0, "first available reply selected");
        assert_eq!(model.detail_text(), "Первый бой. -> phrase 1");

        assert!(app.sync(vp, 1.0 / 60.0, &mut shaper), "first sync builds");
        assert!(!app.draw().vertices.is_empty(), "panel vertices");
        assert!(app.draw().glyph_quads > 0, "panel text shaped");
        assert_eq!(app.draw().indices.len() % 3, 0);
        let vcount = app.draw().vertices.len() as u32;
        assert!(app.draw().indices.iter().all(|&i| i < vcount));
        // Steady state: cached.
        let rev = app.revision();
        assert!(!app.sync(vp, 1.0 / 60.0, &mut shaper));
        assert_eq!(app.revision(), rev);
        assert!(app.report_line().starts_with("dialog: "));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn navigation_choose_and_locked_rows() {
        let (mut app, root) = synthetic_app();
        let mut shaper = test_shaper();
        let vp = [1920.0, 1080.0];
        app.open_dialog("arena").expect("open");
        app.sync(vp, 1.0 / 60.0, &mut shaper);
        // Down moves onto the locked row, Up back.
        assert!(app.handle_key(UiKey::Down, true, false));
        assert_eq!(app.selected(), 1);
        assert!(app.sync(vp, 1.0 / 60.0, &mut shaper));
        assert_eq!(app.model().detail_text(), "Второй бой. - locked: has_info:never_given");
        // Enter on a locked row reports the reason and keeps the session.
        assert!(app.handle_key(UiKey::Enter, true, false));
        assert_eq!(app.stats().locked_selections, 1);
        assert!(app.status().contains("locked"));
        assert_eq!(app.phrase_id(), Some("0"));
        // Up, then Enter says the fight phrase (phrase 1) with two replies.
        assert!(app.handle_key(UiKey::Up, true, false));
        assert_eq!(app.selected(), 0);
        assert!(app.handle_key(UiKey::Enter, true, false));
        assert_eq!(app.phrase_id(), Some("1"));
        assert_eq!(app.stats().selections, 1);
        assert!(app.dialogs.has_info("fight_given"), "give_info ran");
        assert!(app.sync(vp, 1.0 / 60.0, &mut shaper));
        let model = app.model();
        assert_eq!(model.phrase, "Первый бой.");
        assert_eq!(model.labels(), vec!["  Я готов.", "  Я не готов."]);
        // Space says the final phrase: the dialog finishes but stays visible.
        assert!(app.handle_key(UiKey::Space, true, false));
        assert_eq!(app.phrase_id(), Some("11"));
        assert!(app.snapshot().map_or(false, |s| s.finished));
        assert!(app.status().contains("finished"));
        assert!(app.sync(vp, 1.0 / 60.0, &mut shaper));
        assert!(!app.draw().vertices.is_empty());
        // Enter after the end only reports the finish state.
        assert!(app.handle_key(UiKey::Enter, true, false));
        assert_eq!(app.stats().selections, 2);
        assert!(app.status().contains("finished"));
        // Escape closes the panel and the session.
        assert!(app.handle_key(UiKey::Escape, true, false));
        assert!(!app.is_open());
        assert!(app.dialogs.current().is_none());
        assert_eq!(app.stats().closed, 1);
        assert!(app.sync(vp, 1.0 / 60.0, &mut shaper));
        assert!(app.draw().vertices.is_empty(), "closed panel clears the draw list");
        assert!(!app.handle_key(UiKey::Escape, true, false), "nothing left to close");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn unknown_dialog_keeps_the_panel_closed() {
        let (mut app, root) = synthetic_app();
        let mut shaper = test_shaper();
        let err = app.open_dialog("no_such_dialog").unwrap_err();
        assert!(err.contains("unknown dialog"), "err: {err}");
        assert!(!app.is_open());
        assert_eq!(app.stats().errors, 1);
        assert!(app.status().starts_with("Open failed"));
        app.sync([1280.0, 720.0], 1.0 / 60.0, &mut shaper);
        assert!(app.draw().vertices.is_empty());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn pointer_click_selects_a_row_and_outside_click_closes() {
        let (mut app, root) = synthetic_app();
        let mut shaper = test_shaper();
        let vp = [1920.0, 1080.0];
        app.open_dialog("arena").expect("open");
        app.sync(vp, 1.0 / 60.0, &mut shaper);
        // Panel is centred: 820x560 on a 1920x1080 viewport.
        let panel_x = (1920.0 - gwe_ui::DIALOG_PANEL_WIDTH) * 0.5;
        let panel_y = (1080.0 - gwe_ui::DIALOG_PANEL_HEIGHT) * 0.5;
        // 16 dp padding + 28 dp header + 10 dp gap + 120 dp phrase + 10 dp gap.
        let list_y = panel_y + 16.0 + 28.0 + 10.0 + 120.0 + 10.0;
        let x = panel_x + 60.0;
        // Click the third row (index 2, available).
        let y = list_y + app_row_y(2);
        assert!(app.send_event(vp, UiEvent::PointerMove { x, y }));
        app.send_event(
            vp,
            UiEvent::PointerDown {
                button: PointerButton::Left,
            },
        );
        app.send_event(
            vp,
            UiEvent::PointerUp {
                button: PointerButton::Left,
            },
        );
        assert_eq!(app.selected(), 2);
        assert!(app.status().contains("Selected reply 3/3"));
        app.sync(vp, 1.0 / 60.0, &mut shaper);
        // A click outside the panel closes it.
        app.send_event(vp, UiEvent::PointerMove { x: 4.0, y: 4.0 });
        app.send_event(
            vp,
            UiEvent::PointerDown {
                button: PointerButton::Left,
            },
        );
        assert!(!app.is_open());
        assert!(!app.send_event(vp, UiEvent::PointerMove { x, y }), "closed panel");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Vertical centre of row `row` inside the reply list (dp == px at scale 1).
    fn app_row_y(row: usize) -> f32 {
        (row as f32 + 0.5) * DialogApp::row_height()
    }

    #[test]
    fn supply_dialog_panel_delivers_once() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../samples/campaign");
        let strings = Arc::new(gwe_ui_xray::StringTable::load(&root, "rus"));
        let inv = SharedInventory::empty();
        let dialogs = SharedDialogs::from_root(&root, inv.clone());
        let mut app = DialogApp::from_theme(test_theme(), dialogs.clone(), strings);
        app.open_dialog("gwe_supply").unwrap();
        assert_ne!(app.model().phrase, "gwe_supply_intro");
        app.selected = 0;
        app.choose_selected();
        app.close_dialog();
        app.open_dialog("gwe_supply").unwrap();
        app.selected = 3;
        app.choose_selected();
        app.close_dialog();
        assert_eq!(inv.count("bandage"), 1);
        app.open_dialog("gwe_supply").unwrap();
        app.selected = 1;
        app.choose_selected();
        app.close_dialog();
        assert_eq!(inv.money(), 500);
        assert_eq!(inv.count("bandage"), 0);
        assert_eq!(dialogs.quest_journal(None)[0].stage, "completed");
    }

    #[test]
    #[ignore = "requires campaign catalog and live dialogue"]
    fn companion_reply_waits_for_the_authoritative_offer() {
        let root = std::env::var("GWE_ROOT").unwrap();
        let strings = Arc::new(gwe_ui_xray::StringTable::empty("rus"));
        let dialogs = SharedDialogs::from_root(&root, SharedInventory::empty());
        dialogs.set_live_speaker(Some(("factory", 1, 1)));
        let mut app = DialogApp::from_theme(test_theme(), dialogs, strings);
        app.open_dialog(crate::live_dialog::ID).unwrap();
        let regular_replies = app.reply_count();

        app.set_companion_offer(14);
        app.selected = regular_replies;
        assert_eq!(app.reply_rows()[regular_replies].text, "Пойдём со мной.");
        assert!(app.handle_key(UiKey::Enter, true, false));
        assert_eq!(app.take_companion_reply(), Some(14));
        assert!(!app.reply_rows()[regular_replies].available);
        app.choose_selected();
        assert_eq!(app.take_companion_reply(), None);
        assert_eq!(app.phrase_id(), Some("0"));

        app.finish_companion_reply(15, true);
        assert_eq!(app.reply_rows()[regular_replies].text, "Дальше пойдём порознь.");
        assert_eq!(app.model().status, "Спутник пойдёт за вами.");
        app.choose_selected();
        assert_eq!(app.take_companion_reply(), Some(15));
        app.finish_companion_reply(0, false);
        assert_eq!(app.reply_count(), regular_replies);
        assert_eq!(app.model().status, "Не удалось договориться со спутником.");
    }

    #[test]
    fn real_gw_dialog_shows_russian_texts() {
        let root = Path::new(ROOT);
        if !root.join("gamedata/configs/gameplay").is_dir() {
            eprintln!("skip: no test root {ROOT}");
            return;
        }
        let strings = Arc::new(gwe_ui_xray::StringTable::load(root, "rus"));
        let dialogs = SharedDialogs::from_root(root, SharedInventory::empty());
        let mut app = DialogApp::from_theme(test_theme(), dialogs, strings);
        let mut shaper = test_shaper();
        let vp = [1920.0, 1080.0];
        app.open_dialog("bar_arena_man_job").expect("open real dialog");
        app.sync(vp, 1.0 / 60.0, &mut shaper);
        let model = app.model();
        assert_eq!(model.phrase, "Я хочу сразиться. Кто там в этот раз?");
        assert_eq!(model.replies.len(), 8, "eight fight offers");
        assert!(model.replies[0].available);
        assert!(model.replies[0].text.starts_with("Ну что ж, первый бой."), "{}", model.replies[0].text);
        for row in &model.replies[1..] {
            assert!(!row.available, "row {} locked", row.index);
            assert!(row.reason.starts_with("has_info:"), "reason: {}", row.reason);
            assert!(row.label().contains("[locked]"), "label: {}", row.label());
        }
        // The list shows the Russian reply text, not the localization key.
        assert!(!model.replies[0].text.contains("bar_arena_man_job_11"));
        assert!(!app.draw().vertices.is_empty());
        assert!(app.draw().glyph_quads > 0);
        // Saying the first offer leads to the "Я готов." / "Я не готов." pair.
        assert!(app.handle_key(UiKey::Enter, true, false));
        assert_eq!(app.phrase_id(), Some("11"));
        app.sync(vp, 1.0 / 60.0, &mut shaper);
        let next = app.model();
        assert_eq!(next.replies.len(), 2);
        assert_eq!(next.replies[0].text, "Я готов.");
        assert_eq!(next.replies[1].text, "Я не готов.");
        // Taking the fight gives the arena info portions and finishes.
        assert!(app.handle_key(UiKey::Enter, true, false));
        assert!(app.dialogs.has_info("bar_arena_fight_1"));
        assert!(app.dialogs.has_info("bar_arena_fight"));
        assert!(app.snapshot().map_or(false, |s| s.finished));
        app.sync(vp, 1.0 / 60.0, &mut shaper);
        assert!(!app.draw().vertices.is_empty());
    }

    #[test]
    fn key_repeats_do_not_say_replies_or_close_the_panel() {
        let (mut app, root) = synthetic_app();
        let mut shaper = test_shaper();
        let vp = [1920.0, 1080.0];
        app.open_dialog("arena").expect("open");
        app.sync(vp, 1.0 / 60.0, &mut shaper);
        // Holding Enter / Space: repeats are consumed but say nothing.
        assert!(app.handle_key(UiKey::Enter, true, true));
        assert!(app.handle_key(UiKey::Space, true, true));
        assert_eq!(app.phrase_id(), Some("0"), "repeat said no reply");
        assert_eq!(app.stats().selections, 0);
        // Up / Down still navigate on repeat.
        assert!(app.handle_key(UiKey::Down, true, true));
        assert_eq!(app.selected(), 1);
        assert!(app.handle_key(UiKey::Up, true, true));
        assert_eq!(app.selected(), 0);
        // Escape repeat is consumed without closing; the real press closes.
        assert!(app.handle_key(UiKey::Escape, true, true));
        assert!(app.is_open());
        assert!(app.handle_key(UiKey::Escape, true, false));
        assert!(!app.is_open());
        // The real Enter press still says the phrase.
        app.open_dialog("arena").expect("reopen");
        app.sync(vp, 1.0 / 60.0, &mut shaper);
        assert!(app.handle_key(UiKey::Enter, true, false));
        assert_eq!(app.phrase_id(), Some("1"));
        assert_eq!(app.stats().selections, 1);
        let _ = std::fs::remove_dir_all(&root);
    }
}
