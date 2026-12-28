//! Lua UI bindings (`gwe.ui.*`) — declarative retained screens (UI-4).
//!
//! # Model
//!
//! * A *screen* is a named [`UiTree`] built from Lua by a screen script:
//!
//!   ```lua
//!   gwe.ui.screen("menu", function(v)
//!       v:view({ direction = "row", gap = 8 }, function(row)
//!           row:text({ text = "Hello", font_size = 24 })
//!           row:button("Start", { id = "start_button", on_click = function(screen, id)
//!               gwe.ui.set_text(screen, "status", "clicked")
//!           end })
//!       end)
//!   end)
//!   ```
//!
//!   The tree is rebuilt only when the screen script runs (module load, hot
//!   reload, or an explicit `gwe.ui.screen` call) — never per frame. Lua
//!   scripts are never on the frame hot path: the host lays out and builds the
//!   draw list from the retained [`UiTree`] in Rust.
//! * Nodes keep a stable `id`/`name` string prop (`id = "start_button"`). The
//!   registry stores `name -> NodeId` per screen, runtime setters
//!   (`gwe.ui.set_text(screen, id, ...)`, ...) resolve by name, and
//!   [`LuaUi::send_event`] maps the `NodeId`s in [`UiAction`]s back to names.
//! * Callbacks (`on_click`, `on_change`, `on_checked`, `on_tab`, `on_select`,
//!   `on_dismiss`, `on_submit`, `on_cancel`, `on_open`) never cross the
//!   scripting boundary as values (the contract
//!   [`ScriptValue`] cannot carry functions); they live in a Lua-side table
//!   (`gwe.ui._callbacks[screen][node][prop]`) managed by the prelude
//!   (`crate::ui::prelude`). Rust invokes them through the global helper
//!   `gwe.ui._dispatch(screen, node, prop, value)`. Callback errors are caught
//!   and counted ([`UiStats::callback_errors`]); they never panic the host.
//! * Themes: `gwe.ui.theme(tokens)` / `gwe.ui.set_theme(name_or_tokens)`
//!   merges design tokens ([`gwe_ui::Tokens`]) and re-applies the [`Theme`] to
//!   every live screen.
//! * Hot reload: [`LuaUi::reload_screen`] re-reads the screen source from the
//!   VFS, runs it in Lua and rolls the screen (tree, names, callbacks) back on
//!   any compile or runtime error. [`crate::LuaApi::reload_module_vfs`] also
//!   snapshots screens so a failed module reload keeps the previous UI.
//! * Localization for screen text goes through `gwe.loc(id)` (backed by the
//!   X-Ray string table of `gamedata/configs/text/<lang>/*.xml`, language in
//!   [`LuaApiConfig::lang`] / [`LuaApi::loc`]); mods may still pass literal
//!   strings to `text` props.
//!
//! # Frame path (host side)
//!
//! [`LuaUi::access`] returns a [`UiScreenRef`] guard that borrows the screen
//! for the duration of one frame: [`UiScreenRef::layout`] and
//! [`UiScreenRef::draw`] hit the cached [`gwe_ui::LayoutEngine`] and
//! [`UiDrawList`] (zero re-layout / zero vertex rebuild when nothing
//! changed). Convenience `clone`-returning helpers ([`LuaUi::layout`],
//! [`LuaUi::draw_list`], [`LuaUi::tree`]) exist for tooling and tests.

mod fields;
pub(crate) mod natives;
pub(crate) mod prelude;
mod props;

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard};

use gwe_assets::{decode_text, AssetError, AssetRoot};
use gwe_script::{ScriptError, ScriptHost, ScriptValue};
use gwe_ui::{
    LayoutEngine, NodeId, TextShaper, Theme, UiAction, UiDrawList, UiEvent, UiLayout, UiTree,
};

/// Errors of the `gwe.ui` Lua binding layer.
#[derive(Debug, thiserror::Error)]
pub enum LuaUiError {
    /// A VFS / asset root operation failed (screen script missing, bad path).
    #[error(transparent)]
    Asset(#[from] AssetError),

    /// The VM rejected the request (closed, budget, native error).
    #[error(transparent)]
    Script(#[from] ScriptError),

    /// No screen with that name exists.
    #[error("UI screen `{0}` does not exist")]
    ScreenNotFound(String),

    /// A screen script failed to build its screen; the previous state was
    /// restored (rollback).
    #[error("UI screen reload failed: {0}")]
    ReloadFailed(String),
}

/// Counters of the UI binding layer (never reset; monotonic).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct UiStats {
    /// Screens committed from Lua (`gwe.ui.screen` / `screen:build`).
    pub builds: u64,
    /// Aborted builds (builder error, duplicate node id, bad props).
    pub build_errors: u64,
    /// Successful [`LuaUi::load_screen`] / [`LuaUi::reload_screen`] calls.
    pub reloads: u64,
    /// Failed load/reload calls (rolled back to the previous screen).
    pub reload_errors: u64,
    /// Input events fed through [`LuaUi::send_event`].
    pub events: u64,
    /// Actions emitted by screen trees.
    pub actions: u64,
    /// Lua callbacks invoked successfully.
    pub callbacks: u64,
    /// Lua callbacks that raised an error (caught, logged, counted).
    pub callback_errors: u64,
}

/// One emitted [`UiAction`] paired with the stable node name (if any).
#[derive(Clone, Debug, PartialEq)]
pub struct UiActionEvent {
    /// Stable node name (`id`/`name` Lua prop) of the node the action refers
    /// to; `None` for unnamed nodes and cleared focus.
    pub name: Option<String>,
    /// Action emitted by [`UiTree::handle_event`] (with the `NodeId` valid for
    /// the current tree revision).
    pub action: UiAction,
}

/// Result of one [`LuaUi::send_event`] call.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct UiActionResult {
    /// Actions emitted in order, each paired with the node's stable name.
    pub actions: Vec<UiActionEvent>,
    /// Lua callbacks invoked for these actions.
    pub callbacks: usize,
    /// Lua callbacks that failed during this call (counted, never panic).
    pub callback_errors: usize,
    /// The UI tree consumed the event (a widget received the press/release,
    /// focus moved, a popup closed, an `EditBox` was submitted/cancelled, a
    /// modal was dismissed). Decided by [`gwe_ui::UiEventResult`] from the
    /// tree's own input state: it does not depend on whether a Lua listener
    /// is registered or whether its callback succeeded. While `true` the
    /// host must not fall through to gameplay, cursor-capture changes or the
    /// explicit exit path (plan 54 UI1).
    pub consumed: bool,
}

/// Snapshot of one screen for diagnostics.
#[derive(Clone, Debug, PartialEq)]
pub struct UiScreenInfo {
    /// Screen name.
    pub name: String,
    /// Number of nodes in the retained tree.
    pub nodes: usize,
    /// Number of named nodes (`name -> NodeId` entries).
    pub named_nodes: usize,
    /// VFS script path the screen was built from (for [`LuaUi::reload_screen`]).
    pub script: Option<String>,
    /// Full layout recomputations.
    pub layout_count: u64,
    /// Layout calls served from the cache.
    pub layout_cache_hits: u64,
    /// Draw list rebuilds.
    pub draw_builds: u64,
    /// Draw list cache hits.
    pub draw_cache_hits: u64,
    /// Build stamp (monotonic; changes on every rebuild of the screen).
    pub stamp: u64,
}

/// Cache key of one committed layout pass (tree revision + viewport bits +
/// user scale bits).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct LayoutKey {
    revision: u64,
    viewport: [u32; 2],
    user_scale: u32,
}

/// Retained state of one screen.
///
/// The layout pass uses a short-lived [`LayoutEngine`] whenever the tree
/// revision / viewport / scale changes and caches only the resulting
/// [`UiLayout`] (plain `Vec`s, `Send`): `taffy`'s tree is not `Send`, so the
/// shared registry that the VM thread locks must stay free of it. Cache hits
/// (the frame path) return the stored layout without touching `taffy`.
pub(crate) struct LuaScreen {
    pub(crate) tree: UiTree,
    /// Stable node name -> `NodeId` in `tree`.
    pub(crate) names: HashMap<String, NodeId>,
    /// `NodeId` -> stable node name (action resolution).
    pub(crate) node_names: HashMap<NodeId, String>,
    /// Cached layout of `tree` for `layout_key`.
    pub(crate) cached_layout: UiLayout,
    layout_key: Option<LayoutKey>,
    /// Full layout recomputations.
    pub(crate) layout_count: u64,
    /// Layout requests served from `cached_layout`.
    pub(crate) layout_cache_hits: u64,
    pub(crate) draw: UiDrawList,
    /// VFS script path the screen was last built from.
    pub(crate) script: Option<String>,
    /// Build stamp (changes every successful commit).
    pub(crate) stamp: u64,
}

impl LuaScreen {
    /// Fresh screen around a committed tree.
    pub(crate) fn new(
        tree: UiTree,
        names: HashMap<String, NodeId>,
        node_names: HashMap<NodeId, String>,
        script: Option<String>,
        stamp: u64,
    ) -> Self {
        Self {
            tree,
            names,
            node_names,
            cached_layout: UiLayout::default(),
            layout_key: None,
            layout_count: 0,
            layout_cache_hits: 0,
            draw: UiDrawList::new(),
            script,
            stamp,
        }
    }

    /// Returns the cached layout, recomputing it with a short-lived
    /// [`LayoutEngine`] when the tree revision, viewport or user scale
    /// changed.
    pub(crate) fn ensure_layout(
        &mut self,
        shaper: &mut TextShaper,
        viewport: [f32; 2],
        user_scale: f32,
    ) {
        let vw = if viewport[0].is_finite() {
            viewport[0].max(1.0)
        } else {
            1.0
        };
        let vh = if viewport[1].is_finite() {
            viewport[1].max(1.0)
        } else {
            1.0
        };
        let scale = gwe_ui::UiScale::from_viewport([vw, vh], user_scale);
        let key = LayoutKey {
            revision: self.tree.revision(),
            viewport: [vw.to_bits(), vh.to_bits()],
            user_scale: scale.user_scale.to_bits(),
        };
        if self.layout_key == Some(key) {
            self.layout_cache_hits += 1;
            return;
        }
        let mut engine = LayoutEngine::new();
        let computed = engine.layout(&self.tree, shaper, [vw, vh], user_scale).clone();
        self.cached_layout = computed;
        self.layout_key = Some(key);
        self.layout_count += 1;
    }
}

/// In-progress build created by `gwe.ui._screen_begin` and filled by
/// `gwe.ui._node_add` until `gwe.ui._screen_commit` / `_screen_abort`.
pub(crate) struct UiBuild {
    pub(crate) screen: String,
    pub(crate) tree: UiTree,
    pub(crate) names: HashMap<String, NodeId>,
    pub(crate) node_names: HashMap<NodeId, String>,
}

/// Snapshot of one screen used for rollback of failed reloads.
#[derive(Clone)]
struct UiScreenSnapshot {
    tree: UiTree,
    names: HashMap<String, NodeId>,
    node_names: HashMap<NodeId, String>,
    script: Option<String>,
    stamp: u64,
}

/// Snapshot of all screens taken before a reload attempt.
#[derive(Clone)]
pub(crate) struct UiSnapshot {
    theme: Theme,
    screens: HashMap<String, UiScreenSnapshot>,
}

/// Shared registry of screens, theme and counters (mutex-protected: native
/// functions run on the VM thread while the host quiesces inside `call`).
pub(crate) struct UiRegistry {
    pub(crate) theme: Theme,
    pub(crate) screens: HashMap<String, LuaScreen>,
    pub(crate) build: Option<UiBuild>,
    pub(crate) loading_script: Option<String>,
    pub(crate) stats: UiStats,
    pub(crate) next_stamp: u64,
}

impl UiRegistry {
    fn new() -> Self {
        Self {
            theme: Theme::default(),
            screens: HashMap::new(),
            build: None,
            loading_script: None,
            stats: UiStats::default(),
            next_stamp: 0,
        }
    }
}

/// Shared native state: assets and registry only. Cloned into the native
/// function closures registered on the VM.
pub(crate) struct UiInner {
    pub(crate) assets: AssetRoot,
    pub(crate) registry: Mutex<UiRegistry>,
}

impl UiInner {
    pub(crate) fn lock(&self) -> MutexGuard<'_, UiRegistry> {
        self.registry
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

/// GWE UI binding layer owned by [`crate::LuaApi`] (cheap `Arc` handle).
///
/// Obtained with [`crate::LuaApi::ui`]. All methods are `Send + Sync`;
/// mutations coming from Lua happen on the VM thread while the host is inside
/// a blocking `call` / `load_module`, so the host frame path never races Lua.
#[derive(Clone)]
pub struct LuaUi {
    host: Arc<dyn ScriptHost>,
    inner: Arc<UiInner>,
}

impl LuaUi {
    pub(crate) fn new(host: Arc<dyn ScriptHost>, assets: AssetRoot) -> Self {
        Self {
            host,
            inner: Arc::new(UiInner {
                assets,
                registry: Mutex::new(UiRegistry::new()),
            }),
        }
    }

    pub(crate) fn shared(&self) -> &Arc<UiInner> {
        &self.inner
    }

    pub(crate) fn set_loading_script(&self, path: Option<String>) {
        self.inner.lock().loading_script = path;
    }

    // ---- introspection --------------------------------------------------

    /// Sorted names of all live screens.
    pub fn screen_names(&self) -> Vec<String> {
        let reg = self.inner.lock();
        let mut names: Vec<String> = reg.screens.keys().cloned().collect();
        names.sort();
        names
    }

    /// Whether a screen with this name exists.
    pub fn has_screen(&self, name: &str) -> bool {
        self.inner.lock().screens.contains_key(name)
    }

    /// Diagnostics snapshot of one screen.
    pub fn screen_info(&self, name: &str) -> Option<UiScreenInfo> {
        let reg = self.inner.lock();
        let screen = reg.screens.get(name)?;
        Some(UiScreenInfo {
            name: name.to_owned(),
            nodes: screen.tree.len(),
            named_nodes: screen.names.len(),
            script: screen.script.clone(),
            layout_count: screen.layout_count,
            layout_cache_hits: screen.layout_cache_hits,
            draw_builds: screen.draw.build_count,
            draw_cache_hits: screen.draw.build_cache_hits,
            stamp: screen.stamp,
        })
    }

    /// Counters of the binding layer.
    pub fn stats(&self) -> UiStats {
        self.inner.lock().stats
    }

    /// Current theme (default tokens merged with Lua `gwe.ui.theme` patches).
    pub fn theme(&self) -> Theme {
        self.inner.lock().theme.clone()
    }

    /// Replaces the theme and re-applies it to every live screen (invalidates
    /// layout/draw caches through the tree revision).
    pub fn set_theme(&self, theme: Theme) {
        let mut reg = self.inner.lock();
        reg.theme = theme.clone();
        for screen in reg.screens.values_mut() {
            screen.tree.set_theme(theme.clone());
        }
        if let Some(build) = reg.build.as_mut() {
            build.tree.set_theme(theme);
        }
    }

    /// Cloned retained tree of `screen` (tooling / tests; the frame path uses
    /// [`LuaUi::access`]).
    pub fn tree(&self, name: &str) -> Result<UiTree, LuaUiError> {
        let reg = self.inner.lock();
        reg.screens
            .get(name)
            .map(|screen| screen.tree.clone())
            .ok_or_else(|| LuaUiError::ScreenNotFound(name.to_owned()))
    }

    /// Cloned `stable name -> NodeId` map of `screen`.
    pub fn names(&self, name: &str) -> Result<HashMap<String, NodeId>, LuaUiError> {
        let reg = self.inner.lock();
        reg.screens
            .get(name)
            .map(|screen| screen.names.clone())
            .ok_or_else(|| LuaUiError::ScreenNotFound(name.to_owned()))
    }

    /// `NodeId` of a named node in `screen`.
    pub fn node_id(&self, screen: &str, node: &str) -> Option<NodeId> {
        let reg = self.inner.lock();
        reg.screens
            .get(screen)
            .and_then(|scr| scr.names.get(node).copied())
    }

    // ---- frame path -----------------------------------------------------

    /// Locks the screen for one frame. The returned [`UiScreenRef`] exposes the
    /// retained tree plus cached [`layout`](UiScreenRef::layout) and
    /// [`draw`](UiScreenRef::draw) passes (zero allocation when nothing
    /// changed).
    pub fn access(&self, name: &str) -> Result<UiScreenRef<'_>, LuaUiError> {
        let guard = self.inner.lock();
        if !guard.screens.contains_key(name) {
            return Err(LuaUiError::ScreenNotFound(name.to_owned()));
        }
        Ok(UiScreenRef {
            guard,
            name: name.to_owned(),
        })
    }

    /// Lays out `screen` for a physical viewport and user scale, returning a
    /// copy of the cached [`UiLayout`] (convenience; the frame path uses
    /// [`LuaUi::access`]).
    pub fn layout(
        &self,
        name: &str,
        viewport: [f32; 2],
        user_scale: f32,
        shaper: &mut TextShaper,
    ) -> Result<UiLayout, LuaUiError> {
        let mut reg = self.inner.lock();
        let screen = reg
            .screens
            .get_mut(name)
            .ok_or_else(|| LuaUiError::ScreenNotFound(name.to_owned()))?;
        screen.ensure_layout(shaper, viewport, user_scale);
        Ok(screen.cached_layout.clone())
    }

    /// Builds (or returns the cached) draw list of `screen` for a viewport,
    /// returning a copy (convenience; the frame path uses [`LuaUi::access`]).
    pub fn draw_list(
        &self,
        name: &str,
        viewport: [f32; 2],
        user_scale: f32,
        shaper: &mut TextShaper,
    ) -> Result<UiDrawList, LuaUiError> {
        let mut reg = self.inner.lock();
        let screen = reg
            .screens
            .get_mut(name)
            .ok_or_else(|| LuaUiError::ScreenNotFound(name.to_owned()))?;
        screen.ensure_layout(shaper, viewport, user_scale);
        let LuaScreen {
            tree,
            cached_layout,
            draw,
            ..
        } = screen;
        draw.build_cached(tree, cached_layout, shaper);
        Ok(draw.clone())
    }

    /// Advances time-driven UI state of `screen` (`advance(dt)`), returning
    /// `true` when anything visual changed.
    pub fn advance(&self, name: &str, dt: f32) -> Result<bool, LuaUiError> {
        let mut reg = self.inner.lock();
        let screen = reg
            .screens
            .get_mut(name)
            .ok_or_else(|| LuaUiError::ScreenNotFound(name.to_owned()))?;
        Ok(screen.tree.advance(dt))
    }

    /// Whether `screen` has an open `Modal` node (see
    /// [`UiScreenRef::has_open_modal`]).
    pub fn has_open_modal(&self, name: &str) -> Result<bool, LuaUiError> {
        let reg = self.inner.lock();
        let screen = reg
            .screens
            .get(name)
            .ok_or_else(|| LuaUiError::ScreenNotFound(name.to_owned()))?;
        Ok(screen.tree.has_open_modal())
    }

    /// Whether an `EditBox` / `ComboBox` of `screen` owns the keyboard focus
    /// (or a `ComboBox` popup is open): the host keeps the cursor with the UI
    /// and does not restore gameplay capture while this is `true` (temporary
    /// measure of plan 54 UI1, see [`gwe_ui::UiTree::focus_holds_capture`]).
    pub fn focus_holds_capture(&self, name: &str) -> Result<bool, LuaUiError> {
        let reg = self.inner.lock();
        let screen = reg
            .screens
            .get(name)
            .ok_or_else(|| LuaUiError::ScreenNotFound(name.to_owned()))?;
        Ok(screen.tree.focus_holds_capture())
    }

    /// Snapshot of the glyph atlas compared against `since_rev`
    /// ([`gwe_ui::AtlasInfo`]): `dirty_pages` lists only the pages whose
    /// pixels changed after `since_rev` (new / re-rasterized glyphs), so the
    /// host can re-upload those pages instead of the whole atlas. The shaper
    /// is host-owned; pass the one used for layout/draw.
    pub fn atlas_info(&self, shaper: &TextShaper, since_rev: u64) -> gwe_ui::AtlasInfo {
        shaper.atlas_info(since_rev)
    }

    /// Atlas pages dirtied after `since_rev` (ascending page index),
    /// shorthand for [`gwe_ui::AtlasInfo::dirty_pages`].
    pub fn atlas_dirty_pages(&self, shaper: &TextShaper, since_rev: u64) -> Vec<u32> {
        shaper.dirty_pages_since(since_rev)
    }

    // ---- input → actions → Lua callbacks --------------------------------

    /// Feeds one input event into `screen` using its cached layout (call
    /// [`LuaUi::layout`] / [`UiScreenRef::layout`] first — the host does this
    /// every frame), resolves emitted actions to node names and invokes the
    /// matching Lua callbacks (`on_click`, `on_change`, `on_checked`, `on_tab`,
    /// `on_select`, `on_dismiss`, plus the widget-event callbacks `on_change`
    /// (edit text), `on_submit`, `on_cancel`, `on_select` (combo index) and
    /// `on_open` drained from [`UiTree::take_widget_events`]).
    ///
    /// [`UiActionResult::consumed`] carries the tree's explicit "handled by
    /// the UI layer" flag of this event (plan 54 UI1); it is independent of
    /// the callbacks below.
    ///
    /// A failing callback is logged, counted in [`UiStats::callback_errors`]
    /// and reported in [`UiActionResult::callback_errors`]; it never aborts
    /// the remaining actions and never panics.
    pub fn send_event(&self, name: &str, event: UiEvent) -> Result<UiActionResult, LuaUiError> {
        self.dispatch_input(name, |tree, layout| tree.handle_event(event, layout).consumed)
    }

    /// Commit a complete text event before running any on_change callback.
    pub fn send_text(&self, name: &str, text: &str) -> Result<UiActionResult, LuaUiError> {
        self.dispatch_input(name, |tree, layout| tree.insert_focused(layout, text))
    }

    fn dispatch_input(
        &self,
        name: &str,
        apply: impl FnOnce(&mut UiTree, &gwe_ui::UiLayout) -> bool,
    ) -> Result<UiActionResult, LuaUiError> {
        let (named_actions, dispatches, consumed) = {
            let mut reg = self.inner.lock();
            if !reg.screens.contains_key(name) {
                return Err(LuaUiError::ScreenNotFound(name.to_owned()));
            }
            let mut result = None;
            if let Some(screen) = reg.screens.get_mut(name) {
                let LuaScreen {
                    tree,
                    node_names,
                    cached_layout,
                    ..
                } = screen;
                // The tree decides `consumed` from its own input state, before
                // and independent of any Lua callback (plan 54 UI1).
                let consumed = apply(tree, cached_layout);
                let actions = tree.take_actions();
                let mut named = Vec::with_capacity(actions.len());
                let mut dispatches: Vec<(String, String, &'static str, ScriptValue)> = Vec::new();
                for action in actions {
                    let node = action_node(&action);
                    let node_name = node.and_then(|id| node_names.get(&id).cloned());
                    if let (Some(node_name), Some((prop, value))) = (&node_name, callback_for(&action)) {
                        dispatches.push((name.to_owned(), node_name.clone(), prop, value));
                    }
                    named.push(UiActionEvent {
                        name: node_name,
                        action,
                    });
                }
                // Widget events (`EditBox` text edits/submit/cancel,
                // `ComboBox` selection/popup) carry payloads that do not fit
                // `UiAction`; they are drained in the same call so their Lua
                // callbacks run with the action callbacks of this input.
                for widget_event in tree.take_widget_events() {
                    let node = widget_event.node();
                    let node_name = node_names.get(&node).cloned();
                    if let (Some(node_name), Some((prop, value))) = (
                        &node_name,
                        fields::widget_callback(&widget_event),
                    ) {
                        dispatches.push((name.to_owned(), node_name.clone(), prop, value));
                    }
                }
                result = Some((named, dispatches, consumed));
            }
            let (named, dispatches, consumed) = result.expect("screen checked above");
            reg.stats.events += 1;
            reg.stats.actions += named.len() as u64;
            (named, dispatches, consumed)
        };

        let mut callbacks = 0usize;
        let mut callback_errors = 0usize;
        for (screen, node, prop, value) in dispatches {
            let args = [
                ScriptValue::Str(screen),
                ScriptValue::Str(node),
                ScriptValue::Str(prop.to_owned()),
                value,
            ];
            match self.host.call("gwe.ui._dispatch", &args) {
                Ok(ScriptValue::Bool(true)) => callbacks += 1,
                Ok(_) => {}
                Err(error) => {
                    callback_errors += 1;
                    log::warn!(target: "gwe_lua", "gwe.ui callback `{prop}` failed: {error}");
                }
            }
        }
        if callbacks > 0 || callback_errors > 0 {
            let mut reg = self.inner.lock();
            reg.stats.callbacks += callbacks as u64;
            reg.stats.callback_errors += callback_errors as u64;
        }
        Ok(UiActionResult {
            actions: named_actions,
            callbacks,
            callback_errors,
            consumed,
        })
    }

    // ---- screen scripts / hot reload ------------------------------------

    /// Builds screen `name` from the VFS script `virtual_path` (relative to
    /// `gamedata/`, e.g. `"scripts/ui_demo/main.lua"`). The script calls
    /// `gwe.ui.screen(name, build)`. On any error the previous state of the
    /// screen is restored and the error is returned (rollback).
    pub fn load_screen(&self, name: &str, virtual_path: &str) -> Result<(), LuaUiError> {
        self.set_loading_script(Some(virtual_path.to_owned()));
        let result = self.load_script_internal(name, virtual_path);
        self.set_loading_script(None);
        result
    }

    /// Hot-reloads screen `name` by re-reading and re-running the script it
    /// was built from ([`UiScreenInfo::script`]). On a syntax or runtime error
    /// the previous tree, names and Lua callbacks stay active (rollback) and
    /// [`UiStats::reload_errors`] is bumped.
    pub fn reload_screen(&self, name: &str) -> Result<(), LuaUiError> {
        let script = {
            let reg = self.inner.lock();
            let screen = reg
                .screens
                .get(name)
                .ok_or_else(|| LuaUiError::ScreenNotFound(name.to_owned()))?;
            screen.script.clone().ok_or_else(|| {
                LuaUiError::ReloadFailed(format!(
                    "screen `{name}` has no source script recorded (not built from a VFS script)"
                ))
            })?
        };
        self.set_loading_script(Some(script.clone()));
        let result = self.load_script_internal(name, &script);
        self.set_loading_script(None);
        result
    }

    /// Removes a screen and its Lua callbacks.
    pub fn unload_screen(&self, name: &str) -> bool {
        let removed = self.inner.lock().screens.remove(name).is_some();
        if removed {
            let _ = self.host.call(
                "gwe.ui._forget_callbacks",
                &[ScriptValue::Str(name.to_owned())],
            );
        }
        removed
    }

    fn load_script_internal(&self, name: &str, virtual_path: &str) -> Result<(), LuaUiError> {
        let bytes = self.inner.assets.read(virtual_path)?;
        let source = decode_text(&bytes);
        let snapshot = self.snapshot();
        let chunk = format!("ui:{name}");
        let outcome = self.host.call(
            "gwe.ui._run_source",
            &[ScriptValue::Str(source), ScriptValue::Str(chunk)],
        );
        let error_text = match outcome {
            Ok(ScriptValue::Str(text)) if text.is_empty() => None,
            Ok(ScriptValue::Str(text)) => Some(text),
            Ok(other) => Some(format!(
                "gwe.ui._run_source returned unexpected {}",
                other.type_name()
            )),
            Err(error) => Some(error.to_string()),
        };
        if let Some(message) = error_text {
            self.restore(snapshot);
            self.inner.lock().stats.reload_errors += 1;
            return Err(LuaUiError::ReloadFailed(message));
        }
        if !self.inner.lock().screens.contains_key(name) {
            self.restore(snapshot);
            self.inner.lock().stats.reload_errors += 1;
            return Err(LuaUiError::ReloadFailed(format!(
                "script `{virtual_path}` did not build screen `{name}` (expected gwe.ui.screen(\"{name}\", build))"
            )));
        }
        self.inner.lock().stats.reloads += 1;
        Ok(())
    }

    // ---- rollback helpers (also used by LuaApi::reload_module_vfs) ------

    pub(crate) fn snapshot(&self) -> UiSnapshot {
        self.inner.snapshot()
    }

    pub(crate) fn restore(&self, snapshot: UiSnapshot) {
        let changed = self.inner.restore(snapshot);
        for name in changed {
            let _ = self
                .host
                .call("gwe.ui._rollback_callbacks", &[ScriptValue::Str(name)]);
        }
    }
}

impl UiInner {
    pub(crate) fn snapshot(&self) -> UiSnapshot {
        let reg = self.lock();
        let screens = reg
            .screens
            .iter()
            .map(|(name, screen)| {
                (
                    name.clone(),
                    UiScreenSnapshot {
                        tree: screen.tree.clone(),
                        names: screen.names.clone(),
                        node_names: screen.node_names.clone(),
                        script: screen.script.clone(),
                        stamp: screen.stamp,
                    },
                )
            })
            .collect();
        UiSnapshot { screens, theme: reg.theme.clone() }
    }

    /// Restores `snapshot`: screens created since it was taken are removed,
    /// screens whose build stamp changed get their previous tree/names/script
    /// back (layout/draw caches reset). Returns names whose callbacks need rollback.
    pub(crate) fn restore(&self, snapshot: UiSnapshot) -> Vec<String> {
        let mut changed: Vec<String> = Vec::new();
        let UiSnapshot { screens, theme } = snapshot;
        {
            let mut reg = self.lock();
            reg.build = None;
            reg.theme = theme;
            let extra: Vec<String> = reg
                .screens
                .keys()
                .filter(|name| !screens.contains_key(*name))
                .cloned()
                .collect();
            for name in extra {
                reg.screens.remove(&name);
                changed.push(name);
            }
            for (name, snap) in screens {
                let needs = reg
                    .screens
                    .get(&name)
                    .map_or(true, |screen| screen.stamp != snap.stamp);
                if !needs {
                    continue;
                }
                let restored = LuaScreen::new(
                    snap.tree,
                    snap.names,
                    snap.node_names,
                    snap.script,
                    snap.stamp,
                );
                reg.screens.insert(name.clone(), restored);
                changed.push(name);
            }
        }
        changed
    }
}

/// `NodeId` an action refers to (`None` for cleared focus).
fn action_node(action: &UiAction) -> Option<NodeId> {
    match *action {
        UiAction::Click(id)
        | UiAction::Scrolled(id)
        | UiAction::Dismiss(id)
        | UiAction::ValueChanged(id, _)
        | UiAction::Checked(id, _)
        | UiAction::TabChanged(id, _)
        | UiAction::RowClicked(id, _) => Some(id),
        UiAction::FocusChanged(id) => id,
    }
}

/// Lua callback prop name and payload for an emitted action.
fn callback_for(action: &UiAction) -> Option<(&'static str, ScriptValue)> {
    match action {
        UiAction::Click(_) => Some(("on_click", ScriptValue::Nil)),
        UiAction::ValueChanged(_, value) => {
            Some(("on_change", ScriptValue::Number(f64::from(*value))))
        }
        UiAction::Checked(_, checked) => Some(("on_checked", ScriptValue::Bool(*checked))),
        UiAction::TabChanged(_, index) => Some(("on_tab", ScriptValue::Int(i64::from(*index)))),
        UiAction::RowClicked(_, row) => Some(("on_select", ScriptValue::Int(i64::from(*row)))),
        UiAction::Dismiss(_) => Some(("on_dismiss", ScriptValue::Nil)),
        UiAction::Scrolled(_) | UiAction::FocusChanged(_) => None,
    }
}

/// Frame-scoped borrow of one screen (see [`LuaUi::access`]).
///
/// Holds the registry lock until dropped: do not call [`LuaUi::send_event`]
/// (or other locking methods) while a `UiScreenRef` is alive — drop it first.
pub struct UiScreenRef<'a> {
    guard: MutexGuard<'a, UiRegistry>,
    name: String,
}

impl<'a> UiScreenRef<'a> {
    fn screen(&self) -> &LuaScreen {
        self.guard
            .screens
            .get(&self.name)
            .expect("screen checked in LuaUi::access")
    }

    fn screen_mut(&mut self) -> &mut LuaScreen {
        self.guard
            .screens
            .get_mut(&self.name)
            .expect("screen checked in LuaUi::access")
    }

    /// Screen name.
    pub fn screen_name(&self) -> &str {
        &self.name
    }

    /// Retained tree (read-only).
    pub fn tree(&self) -> &UiTree {
        &self.screen().tree
    }

    /// Retained tree (mutable; mutations bump the tree revision through the
    /// tree's own setters, invalidating layout/draw caches).
    pub fn tree_mut(&mut self) -> &mut UiTree {
        &mut self.screen_mut().tree
    }

    /// `stable name -> NodeId` map.
    pub fn names(&self) -> &HashMap<String, NodeId> {
        &self.screen().names
    }

    /// `NodeId` of a named node.
    pub fn node_id(&self, node: &str) -> Option<NodeId> {
        self.screen().names.get(node).copied()
    }

    /// Screen-space pixel rects `(name, [x, y, w, h])` of every named node in
    /// the cached layout, sorted by name (diagnostics / automated UI tests;
    /// call [`UiScreenRef::layout`] first after a tree change).
    pub fn named_rects(&self) -> Vec<(String, [f32; 4])> {
        let screen = self.screen();
        let mut out: Vec<(String, [f32; 4])> = screen
            .names
            .iter()
            .map(|(name, node)| {
                let rect = screen.cached_layout.rect(*node);
                (name.clone(), [rect.x, rect.y, rect.w, rect.h])
            })
            .collect();
        out.sort_by(|a, b| a.0.cmp(&b.0));
        out
    }

    /// Lay out (or reuse the cached layout), returning a reference into the
    /// cached [`UiLayout`]. Zero allocation on cache hit.
    pub fn layout(
        &mut self,
        viewport: [f32; 2],
        user_scale: f32,
        shaper: &mut TextShaper,
    ) -> &UiLayout {
        let screen = self.screen_mut();
        screen.ensure_layout(shaper, viewport, user_scale);
        &screen.cached_layout
    }

    /// Lay out if needed and rebuild (or reuse) the cached [`UiDrawList`],
    /// returning a reference into the cache. Zero allocation on cache hit.
    pub fn draw(
        &mut self,
        viewport: [f32; 2],
        user_scale: f32,
        shaper: &mut TextShaper,
    ) -> &UiDrawList {
        let screen = self.screen_mut();
        screen.ensure_layout(shaper, viewport, user_scale);
        let LuaScreen {
            tree,
            cached_layout,
            draw,
            ..
        } = screen;
        draw.build_cached(tree, cached_layout, shaper);
        draw
    }

    /// `(layout_count, layout_cache_hits)` of the screen's layout cache.
    pub fn layout_counters(&self) -> (u64, u64) {
        let screen = self.screen();
        (screen.layout_count, screen.layout_cache_hits)
    }

    /// `(build_count, build_cache_hits)` of the screen's draw list cache.
    pub fn draw_counters(&self) -> (u64, u64) {
        let draw = &self.screen().draw;
        (draw.build_count, draw.build_cache_hits)
    }

    /// Build stamp of the screen (changes on every successful rebuild).
    pub fn stamp(&self) -> u64 {
        self.screen().stamp
    }

    /// True when any `Modal` node of the screen is currently open. Hosts use
    /// it to decide whether a click leaves the menu (e.g. captures the cursor
    /// for first-person play) or stays inside the modal.
    pub fn has_open_modal(&self) -> bool {
        self.screen().tree.has_open_modal()
    }

    /// Snapshot of the glyph atlas compared against `since_rev` (see
    /// [`LuaUi::atlas_info`]).
    pub fn atlas_info(&self, shaper: &TextShaper, since_rev: u64) -> gwe_ui::AtlasInfo {
        shaper.atlas_info(since_rev)
    }

    /// Atlas pages dirtied after `since_rev` (ascending page index).
    pub fn atlas_dirty_pages(&self, shaper: &TextShaper, since_rev: u64) -> Vec<u32> {
        shaper.dirty_pages_since(since_rev)
    }
}
