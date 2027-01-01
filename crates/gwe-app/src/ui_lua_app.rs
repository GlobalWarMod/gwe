//! Lua UI (`--ui-lua <module>`): retained `gwe.ui` screens (`gwe-lua-api` /
//! `gwe-ui`) presented through the `gwe-render` UI pass.
//!
//! # Pipeline
//!
//! 1. [`LuaUiApp::load`] opens a [`LuaApi`] on the asset root (`LuaApiConfig`
//!    with the UI language for `gwe.loc`), builds a [`TextShaper`] from
//!    `gamedata/fonts`, loads `scripts/<module>/main.lua` from the VFS (the
//!    module registers its screens with `gwe.ui.screen(...)` at load time) and
//!    picks the screen to present (`--ui-screen`, default = module name).
//! 2. [`LuaUiApp::frame`] advances time-driven UI state
//!    (`LuaUi::advance(dt)`), lays out and builds the cached `UiDrawList`
//!    (`LuaUi::access().draw` — zero allocation on a cache hit) and, only when
//!    the screen build stamp, draw build counter or viewport changed, converts
//!    the draw list into a [`UiFrame`] and uploads the changed UI textures
//!    (`Renderer::set_ui_textures`) + the frame (`Renderer::set_ui_frame`).
//! 3. Platform input is mapped to [`UiEvent`] by the host (`main.rs`) and goes
//!    through [`LuaUiApp::send_event`] → `LuaUi::send_event` → Lua callbacks.
//!
//! # Conversion
//!
//! * Vertices/indices are copied 1:1 (`mode`/`radius` are dropped by the plain
//!   quad UI pass; solid quads sample the 1x1 `__white` texture and rely on
//!   the vertex colour alpha).
//! * `texture_batches` (screen textures: `__white` + decoded `Image` node
//!   textures `gamedata/textures/<name>.dds|.png`, cached by name) come first
//!   in the upload list, followed by the glyph atlas pages of the
//!   [`TextShaper`] (RGBA8 1024² pages). `text_batches` map to
//!   `screen_texture_count + atlas_page`.
//! * Batches are merged back into emission order (ascending index range
//!   start) because the UI core emits overlay layers (modal/tooltip) after the
//!   normal texture + text layers.
//! * `clips` become `gwe_render::UiClip` scissor ranges (pixel rect + index
//!   range).
//! * On a cache hit nothing is converted, allocated or uploaded: the renderer
//!   keeps replaying the UI frame it already holds (zero per-frame UI alloc).

use std::collections::HashMap;
use std::fs;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::time::Instant;

use gwe_lua_api::{
    ActorSnapshot, EventValue, LuaApi, LuaApiConfig, SharedActor, SharedInventory, SharedItems,
    UiActionResult,
};
use gwe_render::{Renderer, UiBatch, UiClip, UiFrame, UiVertex, WorldTexture};
use gwe_ui::{FontBook, TextShaper, UiDrawList, UiEvent, UiKey};
use gwe_core::SharedCVars;
use gwe_ui::FrameSample;

/// Key of the last converted+uploaded frame: screen build stamp, draw list
/// build counter and primary target size. Equal key = nothing changed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct FrameKey {
    stamp: u64,
    builds: u64,
    width: u32,
    height: u32,
    /// HUD overlay revision (0 when no HUD overlay is attached).
    hud_rev: u64,
    /// Dialogue panel revision (0 when no dialog panel is attached).
    dialog_rev: u64,
    pda_rev: u64,
    /// Console / statistics overlay panels revision (0 = no overlay drawn).
    overlay_rev: u64,
    /// Save menu revision (0 when no save menu is attached).
    save_menu_rev: u64,
}

/// CPU-side counters of the Lua UI host layer.
#[derive(Clone, Debug, Default)]
pub struct LuaUiStats {
    pub module: String,
    pub screen: String,
    pub lang: String,
    pub width: u32,
    pub height: u32,
    /// Fonts registered in the [`TextShaper`] from `gamedata/fonts`.
    pub fonts: usize,
    /// String table entries loaded for `gwe.loc`.
    pub loc_strings: usize,
    /// VFS module load time (script compile + screen build).
    pub module_load_ms: f64,
    /// First full frame build (layout + draw list + conversion + upload).
    pub first_build_ms: f64,
    /// Last rebuild duration (layout + draw list + conversion + upload).
    pub last_build_ms: f64,
    /// Last cached-frame check duration (layout/draw cache hits only).
    pub last_cached_us: f64,
    pub rebuilds: u64,
    pub cached_frames: u64,
    pub texture_uploads: u64,
    pub vertices: usize,
    pub indices: usize,
    pub triangles: usize,
    pub texture_batches: usize,
    pub text_batches: usize,
    pub glyph_quads: usize,
    pub clips: usize,
    pub screen_textures: usize,
    pub atlas_pages: usize,
    pub missing_textures: usize,
    pub rgba_bytes: u64,
    pub events_sent: u64,
    pub actions: u64,
    pub callbacks: u64,
    pub callback_errors: u64,
}

/// Result of one frame update.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FrameOutcome {
    /// The cached frame was still valid; nothing was converted or uploaded.
    Cached,
    /// The draw list / viewport changed; frame (and maybe textures) re-uploaded.
    Rebuilt,
}

/// Converted draw list pieces before atlas page count / indices are known.
struct CollectedDraw {
    vertices: Vec<UiVertex>,
    indices: Vec<u32>,
    texture_batches: Vec<(u32, Range<u32>)>,
    text_batches: Vec<(u32, Range<u32>)>,
    clips: Vec<UiClip>,
    glyph_quads: usize,
    texture_batch_count: usize,
    missing: usize,
    screen_textures: usize,
}

/// A Lua-UI screen (`--ui-lua`) ready to be presented by the renderer UI pass.
pub struct LuaUiApp {
    pub campaign_fx: crate::campaign_fx::CampaignFx,
    api: LuaApi,
    shaper: TextShaper,
    screen: String,
    gamedata: PathBuf,
    /// Screen textures in upload order (`__white` + image node textures).
    textures: Vec<WorldTexture>,
    /// Texture name → index in [`LuaUiApp::textures`] (decoded once per name).
    texture_index: HashMap<String, u32>,
    /// CPU copies of the glyph atlas pages last uploaded.
    atlas_textures: Vec<WorldTexture>,
    uploaded_atlas_rev: Option<u64>,
    uploaded_screen_count: usize,
    uploaded_once: bool,
    texture_revision: u64,
    user_scale: f32,
    key: Option<FrameKey>,
    /// Named-node rects already logged (`GWE_UI_RECTS` debug aid).
    rects_logged: bool,
    stats: LuaUiStats,
    report: Vec<String>,
    /// Rust-side HUD + inventory overlay (`--ui-hud`): built from the live
    /// shared gameplay state and appended after the Lua screen in the same
    /// UI frame.
    hud: Option<crate::hud_app::HudApp>,
    /// Rust-side dialogue screen (`--dialog`): the X-Ray dialogue panel built
    /// Console + statistics overlay panels (`overlays_ui.rs`), appended after
    /// the HUD / dialogue panel in the same UI frame.
    overlays: crate::overlays_ui::OverlayPanels,
    /// from the shared `gwe.dialogs` state and appended after the HUD.
    dialog: Option<crate::dialog_app::DialogApp>,
    pda: Option<crate::pda_app::PdaApp>,
    /// Save / load menu panel (plan 44D; draws nothing while closed).
    save_menu: Option<crate::save_menu_app::SaveMenuApp>,
}

impl LuaUiApp {
    // The layout engine already adapts to physical pixels. Preserve the same
    // retained tree (including edit focus) for text, pointer and drawing.
    pub fn set_user_scale(&mut self, scale: f32) {
        if self.user_scale != scale {
            self.user_scale = scale;
            if let Some(dialog) = &mut self.dialog {
                dialog.set_user_scale(scale);
            }
            if let Some(menu) = &mut self.save_menu {
                menu.set_user_scale(scale);
            }
            if let Some(hud) = &mut self.hud {
                hud.set_user_scale(scale);
            }
            self.key = None;
        }
    }

    /// Opens the Lua API on `root`, loads `scripts/<module>/main.lua` and
    /// selects `screen` (default: the module name). Layout/draw/textures are
    /// built lazily by the first [`LuaUiApp::frame`] call.
    #[allow(dead_code)]
    pub fn load(
        root: &str,
        module: &str,
        screen: Option<&str>,
        lang: &str,
    ) -> Result<Self, String> {
        Self::load_with_gameplay(
            root,
            module,
            screen,
            lang,
            &mut gwe_lua_api::SharedInput::default_map(),
            None,
            &mut crate::cvars_app::new_registry(),
        )
    }

    /// Startup is the only publisher. Until the screen is valid even a
    /// successful on_load hook can only mutate the candidate's private state.
    pub fn load_with_gameplay(
        root: &str,
        module: &str,
        screen: Option<&str>,
        lang: &str,
        input: &mut gwe_lua_api::SharedInput,
        items: Option<&mut crate::items_app::ItemsApp>,
        cvars: &mut SharedCVars,
    ) -> Result<Self, String> {
        let _z = gwe_profiler::zone!("ui_lua/load");
        let root_path = Path::new(root);
        let gamedata = gwe_ui_xray::normalize_gamedata_root(root_path);

        // ---- fonts (gamedata/fonts) -------------------------------------
        let mut book = FontBook::new();
        let fonts_dir = gamedata.join("fonts");
        let _loaded = book.load_dir(&fonts_dir).unwrap_or_else(|e| {
            log::warn!("ui_lua: fonts dir {}: {e}", fonts_dir.display());
            0
        });
        let fonts = book.len();
        if fonts == 0 {
            log::warn!(
                "ui_lua: no TTF/OTF fonts loaded from {} — text will not render",
                fonts_dir.display()
            );
        }
        let shaper = TextShaper::new(book);

        // ---- Lua API + module ------------------------------------------
        let t_open = Instant::now();
        let screen_name = screen.unwrap_or(module).to_owned();
        let (registry, actor) = match items.as_ref() {
            Some(app) => (app.shared_items(), app.shared_actor()),
            None => (SharedItems::empty(), SharedActor::default()),
        };
        let (api, module_time) = LuaApi::open_ui_screen(
            root_path, module, &screen_name, lang, input, registry, &actor, cvars,
        )
        .map_err(|e| format!("load UI module '{module}': {e}"))?;
        let open_ms = t_open.elapsed().saturating_sub(module_time).as_secs_f64() * 1000.0;
        let module_load_ms = module_time.as_secs_f64() * 1000.0;
        let vfs_path = format!("scripts/{module}/main.lua");

        // No fallible work remains. The first frame, saves and callbacks now
        // share a single generation, including writes made by the module.
        if let Some(app) = items {
            app.install_ui_actor(api.actor().clone());
        }
        *input = api.input().shared().clone();
        *cvars = api.cvars().clone();

        let mut report = Vec::new();
        report.push(format!(
            "ui_lua: module '{module}' ({vfs_path}) loaded in {:.2} ms (API open {:.1} ms); screens: {}",
            module_load_ms,
            open_ms,
            api.ui().screen_names().join(", ")
        ));
        report.push(format!(
            "ui_lua: fonts {} loaded from {}; loc '{}' ({} strings)",
            fonts,
            fonts_dir.display(),
            api.loc_lang(),
            api.loc_len()
        ));

        let stats = LuaUiStats {
            module: module.to_owned(),
            screen: screen_name.clone(),
            lang: api.loc_lang().to_owned(),
            fonts,
            loc_strings: api.loc_len(),
            module_load_ms,
            ..LuaUiStats::default()
        };

        Ok(Self {
            campaign_fx: crate::campaign_fx::CampaignFx::new(),
            api,
            shaper,
            screen: screen_name,
            gamedata,
            textures: Vec::new(),
            texture_index: HashMap::new(),
            atlas_textures: Vec::new(),
            uploaded_atlas_rev: None,
            uploaded_screen_count: 0,
            uploaded_once: false,
            texture_revision: 0,
            user_scale: 1.0,
            key: None,
            rects_logged: false,
            stats,
            report,
            hud: None,
            dialog: None,
            pda: None,
            overlays: crate::overlays_ui::OverlayPanels::new(),
            save_menu: None,
        })
    }

    /// Opens the UI pass without a Lua screen (overlay-only mode): the frame
    /// consists of the attached overlays alone (`--dialog` without
    /// `--ui-lua`). Fonts, the string table and the shared gameplay handles
    /// come from the same places as [`LuaUiApp::load_with_gameplay`].
    pub fn load_overlay_only(
        root: &str,
        lang: &str,
        input: gwe_lua_api::SharedInput,
        items: SharedItems,
        inventory: SharedInventory,
        actor: SharedActor,
        cvars: SharedCVars,
    ) -> Result<Self, String> {
        let _z = gwe_profiler::zone!("ui_lua/load");
        let root_path = Path::new(root);
        let gamedata = gwe_ui_xray::normalize_gamedata_root(root_path);
        let mut book = FontBook::new();
        let fonts_dir = gamedata.join("fonts");
        let _loaded = book.load_dir(&fonts_dir).unwrap_or_else(|e| {
            log::warn!("ui_lua: fonts dir {}: {e}", fonts_dir.display());
            0
        });
        let fonts = book.len();
        if fonts == 0 {
            log::warn!(
                "ui_lua: no TTF/OTF fonts loaded from {} — text will not render",
                fonts_dir.display()
            );
        }
        let shaper = TextShaper::new(book);
        let t_open = Instant::now();
        let api = LuaApi::open(
            root_path,
            LuaApiConfig::new()
                .with_lang(lang)
                .with_input(input)
                .with_items(items)
                .with_inventory(inventory.clone())
                .with_actor(actor)
                .with_cvars(cvars),
        )
        .map_err(|e| format!("open Lua API on '{}': {e}", root_path.display()))?;
        let open_ms = t_open.elapsed().as_secs_f64() * 1000.0;
        let mut report = Vec::new();
        report.push(format!(
            "ui_lua: overlay-only pass (no Lua screen) opened in {open_ms:.1} ms"
        ));
        report.push(format!(
            "ui_lua: fonts {} loaded from {}; loc '{}' ({} strings)",
            fonts,
            fonts_dir.display(),
            api.loc_lang(),
            api.loc_len()
        ));
        let stats = LuaUiStats {
            module: String::new(),
            screen: String::new(),
            lang: api.loc_lang().to_owned(),
            fonts,
            loc_strings: api.loc_len(),
            ..LuaUiStats::default()
        };
        Ok(Self {
            campaign_fx: crate::campaign_fx::CampaignFx::new(),
            api,
            shaper,
            screen: String::new(),
            gamedata,
            textures: Vec::new(),
            texture_index: HashMap::new(),
            atlas_textures: Vec::new(),
            uploaded_atlas_rev: None,
            uploaded_screen_count: 0,
            uploaded_once: false,
            texture_revision: 0,
            user_scale: 1.0,
            key: None,
            rects_logged: false,
            stats,
            report,
            hud: None,
            overlays: crate::overlays_ui::OverlayPanels::new(),
            save_menu: None,
            dialog: None,
            pda: None,
        })
    }

    /// Attaches the Rust-side HUD + inventory overlay (`--ui-hud`). The HUD
    /// reads the live shared gameplay state (`gwe.actor.*` /
    /// `gwe.inventory.*` / `gwe.items.*`) and is drawn after the Lua screen
    /// in the same UI frame. Returns `false` when the Lua API exposes no
    /// gameplay handles (never fails hard).
    pub fn enable_hud(&mut self) -> bool {
        if self.hud.is_some() {
            return true;
        }
        let mut hud = crate::hud_app::HudApp::load(
            self.api.items().clone(),
            self.api.inventory().clone(),
            self.api.actor().clone(),
        )
        // Equipped labels + `50 kg + outfit bonus` carry limit and localized
        // item names come from the same shared state the Lua API uses.
        .with_equipment(self.api.equipment().clone())
        .with_strings(self.api.strings());
        hud.set_user_scale(self.user_scale);
        self.hud = Some(hud);
        self.report
            .push("ui_lua: HUD overlay attached (--ui-hud)".to_owned());
        true
    }

    /// HUD overlay is attached.
    pub fn has_hud(&self) -> bool {
        self.hud.is_some()
    }

    /// A passive HUD or a closed overlay should not pause first-person play.
    /// A Lua screen without a HUD retains the usual menu semantics.
    pub fn startup_pause_reason(&self) -> Option<&'static str> {
        if self.save_menu_open() {
            Some("save menu")
        } else if self.dialog().is_some_and(|d| d.is_open()) {
            Some("dialog")
        } else if self.hud().is_some_and(|h| h.is_inventory_open()) {
            Some("inventory")
        } else if self.has_open_modal() || self.focus_holds_capture() || self.is_capturing_input() {
            Some("modal or keyboard focus")
        } else if !self.screen.is_empty() && (!self.has_hud() || self.has_menu_controls()) {
            Some("Lua menu")
        } else {
            None
        }
    }

    /// Before the first layout pass, distinguish a passive overlay from a
    /// menu with an attached HUD. Ignore controls inside closed/hidden panels.
    fn has_menu_controls(&self) -> bool {
        let Ok(screen) = self.api.ui().access(&self.screen) else {
            return false;
        };
        let tree = screen.tree();
        tree.nodes().iter().any(|node| {
            node.focusable
                && node.state != gwe_ui::State::Disabled
                && std::iter::successors(Some(node), |n| n.parent.map(|id| tree.node(id)))
                    .all(|n| n.visible && !matches!(&n.kind, gwe_ui::NodeKind::Modal(m) if !m.open))
        })
    }

    /// HUD overlay accessor.
    #[allow(dead_code)]
    pub fn hud(&self) -> Option<&crate::hud_app::HudApp> {
        self.hud.as_ref()
    }

    /// Mutable HUD overlay accessor.
    pub fn hud_mut(&mut self) -> Option<&mut crate::hud_app::HudApp> {
        self.hud.as_mut()
    }

    /// Forwards one key edge to the HUD overlay; `true` when consumed.
    /// `repeat` is the OS auto-repeat flag (`InputEvent::Key`).
    pub fn send_hud_key(
        &mut self,
        _viewport: [f32; 2],
        key: UiKey,
        pressed: bool,
        repeat: bool,
    ) -> bool {
        match self.hud.as_mut() {
            Some(hud) => hud.handle_key(key, pressed, repeat),
            None => false,
        }
    }

    /// Forwards one pointer/wheel event to the HUD overlay; `true` when the
    /// HUD consumed it (inventory open).
    pub fn send_hud_event(&mut self, viewport: [f32; 2], event: UiEvent) -> bool {
        match self.hud.as_mut() {
            Some(hud) => hud.send_event(viewport, event),
            None => false,
        }
    }

    pub fn pda_open(&self) -> bool {
        self.pda.as_ref().is_some_and(|pda| pda.is_open())
    }

    pub fn toggle_pda(&mut self) {
        if self.pda.is_none() {
            self.pda = Some(crate::pda_app::PdaApp::new(
                &self.gamedata,
                self.lua_dialogs(),
                self.api.strings(),
            ));
        }
        if let Some(pda) = &mut self.pda {
            pda.toggle();
        }
    }

    /// Attaches the Rust-side dialogue screen (`--dialog`). It reads the same
    /// shared `gwe.dialogs` state the Lua API sees and is drawn after the HUD
    /// in the same UI frame.
    pub fn enable_dialog(&mut self, dialogs: gwe_lua_api::SharedDialogs) -> bool {
        if self.dialog.is_some() {
            return true;
        }
        let mut dialog = crate::dialog_app::DialogApp::new(dialogs, self.api.strings());
        dialog.set_user_scale(self.user_scale);
        self.dialog = Some(dialog);
        self.report
            .push("ui_lua: dialogue panel attached (--dialog)".to_owned());
        true
    }

    /// Dialogue panel accessor.
    pub fn dialog(&self) -> Option<&crate::dialog_app::DialogApp> {
        self.dialog.as_ref()
    }

    /// Mutable dialogue panel accessor.
    #[allow(dead_code)]
    pub fn dialog_mut(&mut self) -> Option<&mut crate::dialog_app::DialogApp> {
        self.dialog.as_mut()
    }

    /// Shared dialogue state of the Lua API (`gwe.dialogs.*`, `SharedDialogs`):
    /// the host attaches it to the dialogue panel and checks dialog
    /// availability for an NPC profile.
    pub fn lua_dialogs(&self) -> gwe_lua_api::SharedDialogs {
        self.api.dialogs().clone()
    }

    /// Save / load menu panel (plan 44D): `None` until enabled by
    /// `--save-menu`, the console `savemenu` command or `open_save_menu`.
    pub fn save_menu(&self) -> Option<&crate::save_menu_app::SaveMenuApp> {
        self.save_menu.as_ref()
    }

    /// Mutable save menu panel (created by [`LuaUiApp::enable_save_menu`]).
    pub fn save_menu_mut(&mut self) -> Option<&mut crate::save_menu_app::SaveMenuApp> {
        self.save_menu.as_mut()
    }

    /// Whether the save / load menu is open (input modal guard: F5 / F9 do
    /// not fire while it is open).
    pub fn save_menu_open(&self) -> bool {
        self.save_menu.as_ref().map_or(false, |menu| menu.is_open())
    }

    /// Creates the save menu panel (closed) if it does not exist yet.
    pub fn enable_save_menu(&mut self) -> &mut crate::save_menu_app::SaveMenuApp {
        if self.save_menu.is_none() {
            let mut menu = crate::save_menu_app::SaveMenuApp::new();
            menu.strings = Some(self.api.strings());
            menu.set_user_scale(self.user_scale);
            self.save_menu = Some(menu);
        }
        self.save_menu.as_mut().expect("save menu created above")
    }

    /// Opens the save menu with the given slot list (creates the panel when
    /// needed) and returns the panel.
    pub fn open_save_menu(
        &mut self,
        views: &[crate::save_app::SlotView],
        status: impl Into<String>,
    ) -> &mut crate::save_menu_app::SaveMenuApp {
        let menu = self.enable_save_menu();
        menu.open_with(views, status);
        menu
    }

    /// Closes the save menu (the panel stays attached for the next open).
    pub fn close_save_menu(&mut self) {
        if let Some(menu) = self.save_menu.as_mut() {
            menu.close();
        }
    }

    /// Routes one key edge to the open save menu; returns the requested
    /// action (the host performs it and refreshes the slot list).
    pub fn send_save_menu_key(
        &mut self,
        key: UiKey,
        pressed: bool,
        repeat: bool,
    ) -> Option<crate::save_menu_app::SaveMenuAction> {
        self.save_menu
            .as_mut()
            .and_then(|menu| menu.handle_key(key, pressed, repeat))
    }

    /// Routes one pointer / wheel event to the open save menu.
    pub fn send_save_menu_event(
        &mut self,
        viewport: [f32; 2],
        event: UiEvent,
    ) -> Option<crate::save_menu_app::SaveMenuAction> {
        self.save_menu
            .as_mut()
            .and_then(|menu| menu.send_event(viewport, event))
    }

    /// Replaces the save menu slot list (after save / load / delete).
    pub fn refresh_save_menu(&mut self, views: &[crate::save_app::SlotView]) {
        if let Some(menu) = self.save_menu.as_mut() {
            menu.refresh(views);
        }
    }

    /// Opens the dialogue panel on dialog `id` (`--dialog <id>`).
    pub fn open_dialog(&mut self, id: &str) -> Result<(), String> {
        match self.dialog.as_mut() {
            Some(dialog) => dialog.open_dialog(id),
            None => Err("no dialogue panel attached".to_owned()),
        }
    }
    /// Forwards one key edge to the dialogue panel; `true` when consumed.
    /// `repeat` is the OS auto-repeat flag (`InputEvent::Key`).
    pub fn send_dialog_key(
        &mut self,
        _viewport: [f32; 2],
        key: UiKey,
        pressed: bool,
        repeat: bool,
    ) -> bool {
        if self.pda.as_mut().is_some_and(|pda| pda.key(key, pressed, repeat)) {
            return true;
        }
        match self.dialog.as_mut() {
            Some(dialog) => dialog.handle_key(key, pressed, repeat),
            None => false,
        }
    }
    /// Forwards one pointer/wheel event to the dialogue panel; `true` when the
    /// panel consumed it (it is open).
    pub fn send_dialog_event(&mut self, viewport: [f32; 2], event: UiEvent) -> bool {
        if self.pda.as_mut().is_some_and(|pda| pda.event(event)) {
            return true;
        }
        match self.dialog.as_mut() {
            Some(dialog) => dialog.send_event(viewport, event),
            None => false,
        }
    }
    /// Screen presented by this host (`--ui-screen` / module name).
    pub fn screen_name(&self) -> &str {
        &self.screen
    }

    /// Loaded module name (`--ui-lua`).
    #[allow(dead_code)]
    pub fn module_name(&self) -> &str {
        &self.stats.module
    }

    /// Lua API handle of the UI pass (plan 44A: `gwe.save` hooks, shared
    /// gameplay handles, module list).
    pub fn api(&self) -> &LuaApi {
        &self.api
    }

    /// Counters of the host layer.
    #[allow(dead_code)]
    pub fn stats(&self) -> &LuaUiStats {
        &self.stats
    }

    /// Load-time report lines (module load, fonts, localization), before the
    /// first frame is built.
    pub fn load_report_lines(&self) -> Vec<String> {
        self.report.clone()
    }

    /// Forces the next [`LuaUiApp::frame`] to re-upload textures and frame
    /// (e.g. after a new renderer was created on window resume).
    pub fn reattach(&mut self) {
        self.uploaded_once = false;
        self.uploaded_atlas_rev = None;
        self.uploaded_screen_count = 0;
        self.key = None;
    }

    /// Per-frame entry point: `advance(dt)` + cached build/upload. Call once
    /// per frame before `Renderer::frame`.
    pub fn frame(
        &mut self,
        dt: f32,
        renderer: &mut Renderer,
        marker_world: Option<crate::pda_app::MarkerWorld<'_>>,
        remote_reports: Option<(u64, &[gwe_headless::sim::SquadReport])>,
    ) -> Result<FrameOutcome, String> {
        let _z = gwe_profiler::zone!("ui_lua/frame");
        let dt = if dt.is_finite() {
            dt.clamp(0.0, 0.25)
        } else {
            0.0
        };
        // Time-driven UI state (tooltip hover delay, modal fade); the draw
        // cache key picks up any visual change it causes.
        if !self.screen.is_empty() {
            match self.api.ui().advance(&self.screen, dt) {
                Ok(_) => {}
                Err(e) => log::warn!(target: "ui_lua", "advance failed: {e}"),
            }
        }
        let out = self.update(dt, renderer, marker_world, remote_reports);
        self.drain_lua_commands();
        out
    }

    fn update(
        &mut self,
        dt: f32,
        renderer: &mut Renderer,
        marker_world: Option<crate::pda_app::MarkerWorld<'_>>,
        remote_reports: Option<(u64, &[gwe_headless::sim::SquadReport])>,
    ) -> Result<FrameOutcome, String> {
        let _z = gwe_profiler::zone!("ui_lua/update");
        let t0 = Instant::now();
        let (w, h) = renderer.primary_size();
        let (width, height) = (w.max(1), h.max(1));
        let viewport = [width as f32, height as f32];

        // ---- 0) overlays: live state -> retained UI ----------------------
        let hud_rev = match self.hud.as_mut() {
            Some(hud) => {
                hud.sync(viewport, dt, &mut self.shaper);
                hud.revision()
            }
            None => 0,
        };
        let dialog_rev = match self.dialog.as_mut() {
            Some(dialog) => {
                dialog.sync(viewport, dt, &mut self.shaper);
                dialog.revision()
            }
            None => 0,
        };

        let pda_rev = self.pda.as_mut().map_or(0, |pda| {
            pda.sync(viewport, self.user_scale, &mut self.shaper, marker_world, remote_reports);
            pda.revision()
        });
        let save_menu_rev = match self.save_menu.as_mut() {
            Some(menu) => {
                menu.sync(viewport, dt, &mut self.shaper);
                menu.revision()
            }
            None => 0,
        };
        // Another overlay or a replacement renderer may own the same slots.
        if self.texture_revision != renderer.ui_texture_revision() {
            self.uploaded_once = false;
        }
        // ---- 1) cached layout + draw list (zero alloc on cache hit) ------
        enum Step {
            Cached,
            Built(FrameKey, CollectedDraw),
        }
        let has_screen = !self.screen.is_empty();
        let log_rects =
            std::env::var_os("GWE_UI_RECTS").is_some() && !self.rects_logged && has_screen;
        let step = if has_screen {
            let api = &self.api;
            let shaper = &mut self.shaper;
            let mut screen = api
                .ui()
                .access(&self.screen)
                .map_err(|e| format!("ui screen '{}': {e}", self.screen))?;
            let builds_before = screen.draw_counters().0;
            let stamp = screen.stamp();
            if log_rects {
                // Debug aid for automated UI tests (`GWE_UI_RECTS=1`): log
                // the pixel rect of every named node once.
                let _ = screen.layout(viewport, self.user_scale, shaper);
                for (name, rect) in screen.named_rects() {
                    log::info!(
                        target: "ui_lua",
                        "rect {name} {:.1} {:.1} {:.1} {:.1}",
                        rect[0],
                        rect[1],
                        rect[2],
                        rect[3]
                    );
                }
            }
            let draw = screen.draw(viewport, self.user_scale, shaper);
            let rebuilt = draw.build_count != builds_before;
            let key = FrameKey {
                stamp,
                builds: draw.build_count,
                width,
                height,
                hud_rev,
                dialog_rev,
                pda_rev,
                overlay_rev: self.overlays.revision(),
                save_menu_rev,
            };
            if !rebuilt && self.key == Some(key) && self.uploaded_once {
                Step::Cached
            } else {
                let mut collected = collect_draw(
                    draw,
                    &mut self.textures,
                    &mut self.texture_index,
                    &self.gamedata,
                )?;
                // HUD (`--ui-hud`) and the dialogue panel (`--dialog`) are
                // appended after the Lua screen: they share the frame, the
                // screen textures and the glyph atlas (both shape text through
                // the same `TextShaper`).
                append_overlays(
                    &self.hud,
                    &self.dialog,
                    self.pda.as_ref().map(|pda| pda.draw()),
                    &self.save_menu,
                    &self.overlays,
                    &mut collected,
                    &mut self.textures,
                    &mut self.texture_index,
                    &self.gamedata,
                );
                Step::Built(key, collected)
            }
        } else {
            // Overlay-only pass (`--dialog` without `--ui-lua`): the frame is
            // the attached overlays alone.
            let key = FrameKey {
                stamp: 0,
                builds: 0,
                width,
                height,
                hud_rev,
                dialog_rev,
                pda_rev,
                overlay_rev: self.overlays.revision(),
                save_menu_rev,
            };
            if self.key == Some(key) && self.uploaded_once {
                Step::Cached
            } else {
                let mut collected = empty_collected();
                append_overlays(
                    &self.hud,
                    &self.dialog,
                    self.pda.as_ref().map(|pda| pda.draw()),
                    &self.save_menu,
                    &self.overlays,
                    &mut collected,
                    &mut self.textures,
                    &mut self.texture_index,
                    &self.gamedata,
                );
                Step::Built(key, collected)
            }
        };
        if log_rects {
            self.rects_logged = true;
        }

        let (key, collected) = match step {
            Step::Cached => {
                self.stats.cached_frames += 1;
                self.stats.last_cached_us = t0.elapsed().as_secs_f64() * 1_000_000.0;
                return Ok(FrameOutcome::Cached);
            }
            Step::Built(key, collected) => (key, collected),
        };

        // ---- 2) atlas pages + texture upload ----------------------------
        let atlas_rev = self.shaper.atlas_revision();
        let pages_len = self.shaper.pages().len();
        let need_atlas =
            self.uploaded_atlas_rev != Some(atlas_rev) || self.atlas_textures.len() != pages_len;
        let need_screen = self.uploaded_screen_count != self.textures.len();
        let total_textures = self.textures.len() + pages_len;
        if !self.uploaded_once || need_atlas || need_screen {
            let mut patched = false;
            if self.uploaded_once && !need_screen && self.atlas_textures.len() == pages_len {
                if let Some(previous) = self.uploaded_atlas_rev.filter(|&rev| rev < atlas_rev) {
                    let offset = self.textures.len();
                    let updates: Vec<_> = self.shaper.dirty_pages_since(previous)
                        .into_iter()
                        .map(|id| {
                            let page = &self.shaper.pages()[id as usize];
                            (offset + id as usize, WorldTexture::rgba8(
                                page.width, page.height, page.pixels.clone(),
                            ))
                        })
                        .collect();
                    patched = renderer.patch_ui_textures(self.texture_revision, &updates)
                        .map_err(|e| format!("patch_ui_textures: {e}"))?;
                    if patched {
                        for (slot, texture) in updates {
                            self.atlas_textures[slot - offset] = texture;
                        }
                    }
                }
            }
            if !patched {
                if need_atlas {
                    self.atlas_textures.clear();
                    self.atlas_textures.extend(self.shaper.pages().iter().map(|page| {
                        WorldTexture::rgba8(page.width, page.height, page.pixels.clone())
                    }));
                }
                let mut upload = Vec::with_capacity(total_textures);
                upload.extend(self.textures.iter().cloned());
                upload.extend(self.atlas_textures.iter().cloned());
                renderer
                    .set_ui_textures(upload)
                    .map_err(|e| format!("set_ui_textures: {e}"))?;
            }
            self.texture_revision = renderer.ui_texture_revision();
            self.uploaded_once = true;
            self.uploaded_atlas_rev = Some(atlas_rev);
            self.uploaded_screen_count = self.textures.len();
            self.stats.texture_uploads += 1;
        }

        // ---- 3) frame assembly + upload ---------------------------------
        let CollectedDraw {
            vertices,
            indices,
            texture_batches,
            text_batches,
            clips,
            glyph_quads,
            texture_batch_count,
            missing,
            screen_textures,
        } = collected;
        let clip_count = clips.len();
        let screen_texture_count = self.textures.len() as u32;
        let (frame, text_batches_kept) = assemble_frame(
            vertices,
            indices,
            texture_batches,
            text_batches,
            clips,
            screen_texture_count,
            pages_len,
        );
        let vertices_len = frame.vertices.len();
        let indices_len = frame.indices.len();
        frame
            .validate(total_textures)
            .map_err(|e| format!("invalid ui frame: {e}"))?;
        renderer
            .set_ui_frame(Some(frame))
            .map_err(|e| format!("set_ui_frame: {e}"))?;

        // ---- 4) stats ---------------------------------------------------
        let ms = t0.elapsed().as_secs_f64() * 1000.0;
        self.key = Some(key);
        let s = &mut self.stats;
        s.rebuilds += 1;
        if s.rebuilds == 1 {
            s.first_build_ms = ms;
        }
        s.last_build_ms = ms;
        s.width = width;
        s.height = height;
        s.vertices = vertices_len;
        s.indices = indices_len;
        s.triangles = indices_len / 3;
        s.texture_batches = texture_batch_count;
        s.text_batches = text_batches_kept;
        s.glyph_quads = glyph_quads;
        s.clips = clip_count;
        s.screen_textures = screen_textures;
        s.atlas_pages = pages_len;
        s.missing_textures = missing;
        s.rgba_bytes = self.textures.iter().map(|t| t.data.len() as u64).sum::<u64>()
            + self.atlas_textures.iter().map(|t| t.data.len() as u64).sum::<u64>();
        Ok(FrameOutcome::Rebuilt)
    }

    /// Feeds one input event into the presented screen (ensures the layout
    /// matches `viewport` first). Returns the actions/callback summary.
    pub fn send_event(&mut self, viewport: [f32; 2], event: UiEvent) -> Option<UiActionResult> {
        if self.screen.is_empty() {
            return None;
        }
        {
            let api = &self.api;
            let shaper = &mut self.shaper;
            if let Ok(mut screen) = api.ui().access(&self.screen) {
                let _ = screen.layout(viewport, self.user_scale, shaper);
            }
        }
        match self.api.ui().send_event(&self.screen, event) {
            Ok(result) => {
                self.stats.events_sent += 1;
                self.stats.actions += result.actions.len() as u64;
                self.stats.callbacks += result.callbacks as u64;
                self.stats.callback_errors += result.callback_errors as u64;
                if !result.actions.is_empty() || result.callbacks > 0 || result.callback_errors > 0
                {
                    let actions: Vec<String> = result
                        .actions
                        .iter()
                        .map(|event| {
                            format!(
                                "{}: {:?}",
                                event.name.as_deref().unwrap_or("<unnamed>"),
                                event.action
                            )
                        })
                        .collect();
                    log::debug!(
                        target: "ui_lua",
                        "event {:?} -> actions [{}] | consumed {} | callbacks {} (errors {})",
                        event,
                        actions.join(", "),
                        result.consumed,
                        result.callbacks,
                        result.callback_errors
                    );
                }
                Some(result)
            }
            Err(e) => {
                log::warn!(target: "ui_lua", "send_event failed: {e}");
                None
            }
        }
    }

    pub fn editing_text(&self) -> bool {
        !self.screen.is_empty() && self.api.ui().access(&self.screen).is_ok_and(|screen| {
            let tree = screen.tree();
            tree.focused().is_some_and(|id| tree.node(id).edit_box().is_some())
        })
    }

    pub fn send_text(&mut self, viewport: [f32; 2], text: &str) {
        if !self.editing_text() {
            return;
        }
        if let Ok(mut screen) = self.api.ui().access(&self.screen) {
            let _ = screen.layout(viewport, self.user_scale, &mut self.shaper);
        }
        match self.api.ui().send_text(&self.screen, text) {
            Ok(result) => {
                self.stats.events_sent += 1;
                self.stats.actions += result.actions.len() as u64;
                self.stats.callbacks += result.callbacks as u64;
                self.stats.callback_errors += result.callback_errors as u64;
            }
            Err(e) => log::warn!(target: "ui_lua", "send_text failed: {e}"),
        }
    }

    /// Whether the presented screen has an open `Modal` node (host menu/play
    /// switching: a click outside modals may capture the cursor).
    pub fn has_open_modal(&self) -> bool {
        !self.screen.is_empty() && self.api
            .ui()
            .has_open_modal(&self.screen)
            .unwrap_or(false)
    }

    /// Whether an `EditBox` / `ComboBox` of the presented screen owns the
    /// keyboard focus (or a `ComboBox` popup is open): the window keeps the
    /// cursor with the UI instead of restoring gameplay capture (plan 54 UI1
    /// temporary measure until text/focus routing lands in UI2).
    pub fn focus_holds_capture(&self) -> bool {
        !self.screen.is_empty() && self.api
            .ui()
            .focus_holds_capture(&self.screen)
            .unwrap_or(false)
    }

    /// Whether a key capture armed by `gwe.input.capture_key` is waiting for
    /// the next key / mouse press (the host swallows input while armed).
    pub fn is_capturing_input(&self) -> bool {
        self.api.input().shared().is_capturing()
    }

    /// Takes a completed key capture (if any) and delivers its binding name
    /// (`"KeyJ"`, `"Mouse0"`, ...) to the Lua callback registered by
    /// `gwe.input.capture_key`; returns the captured name.
    pub fn poll_input_capture(&self) -> Option<String> {
        self.api.input().poll_capture()
    }


    /// Dispatches one named gameplay event to the mod's `gwe.events.on(name,
    /// fn)` handlers (`item_picked`, `player_damaged`, `money_changed`, ...).
    /// Returns the number of handlers invoked (`0` when none subscribed).
    pub fn emit_event(&mut self, name: &str, fields: &[(&str, EventValue)]) -> usize {
        match self.api.emit_named(name, fields) {
            Ok(count) => count,
            Err(e) => {
                log::warn!(target: "ui_lua", "emit event '{name}' failed: {e}");
                0
            }
        }
    }

    /// Network bridge handle (`gwe.net.*`, wave 22C): clone it into the active session so
    /// Lua sees peers / role and RPC + events flow both ways.
    pub fn net_shared(&self) -> gwe_lua_api::SharedNet {
        self.api.net().clone()
    }

    /// Drains incoming network RPC calls and named gameplay events into the Lua VM
    /// (`gwe.net` / `gwe.events`) and returns how many were delivered.
    pub fn pump_net(&mut self) -> gwe_lua_api::NetPumpReport {
        self.api.pump_net()
    }

    /// Evaluates a Lua chunk in the VM (host-driven scripts / self tests).
    pub fn eval_lua(&mut self, source: &str) -> Result<(), String> {
        self.api
            .eval(source)
            .map(|_| ())
            .map_err(|e| format!("eval failed: {e}"))
    }

    /// Evaluates `source` and returns the value it evaluates to as text (the
    /// console `lua <code>` command). `nil` → `"nil"`; numeric results use the
    /// integer form when integral (`1+1` -> `2`). `print(...)` output is not
    /// captured (the VM has no print sink) — use `gwe.log(...)` for the log.
    pub fn eval_lua_output(&mut self, source: &str) -> Result<String, String> {
        let value = self.api.eval(source).map_err(|e| format!("{e}"))?;
        Ok(match value {
            gwe_lua_api::ScriptValue::Nil => "nil".to_owned(),
            gwe_lua_api::ScriptValue::Bool(b) => b.to_string(),
            gwe_lua_api::ScriptValue::Int(i) => i.to_string(),
            gwe_lua_api::ScriptValue::Number(n) => {
                if n.fract() == 0.0 && n.abs() < 1e15 {
                    format!("{}", n as i64)
                } else {
                    format!("{n}")
                }
            }
            gwe_lua_api::ScriptValue::Str(s) => s,
            gwe_lua_api::ScriptValue::Object(_) => "<object>".to_owned(),
            gwe_lua_api::ScriptValue::Table(_) => "<table>".to_owned(),
        })
    }

    /// Console / statistics overlay panels.
    #[allow(dead_code)]
    pub fn overlays(&self) -> &crate::overlays_ui::OverlayPanels {
        &self.overlays
    }

    /// Feeds one frame sample into the statistics overlay.
    pub fn feed_stats(&mut self, sample: &FrameSample, now_secs: f64) {
        self.overlays.feed_stats(sample, now_secs);
    }

    /// Application-layer memory snapshot for the unified memory report
    /// (plan 63 M2): text shaper caches + cached screen / atlas textures.
    pub fn memory_snapshot(&self) -> crate::stats_app::AppMemorySnapshot {
        let c = self.shaper.cache_stats();
        let screen_bytes: u64 = self.textures.iter().map(|t| t.data.len() as u64).sum();
        let atlas_bytes: u64 = self
            .atlas_textures
            .iter()
            .map(|t| t.data.len() as u64)
            .sum();
        crate::stats_app::AppMemorySnapshot {
            ui_present: true,
            ui_text_interned: Some(c.text_interned.min(u32::MAX as usize) as u32),
            ui_text_bytes: Some(c.text_bytes as u64),
            ui_shaped_entries: Some(c.shaped_entries.min(u32::MAX as usize) as u32),
            ui_shaped_glyphs: Some(c.shaped_glyphs as u64),
            ui_shape_cache: Some(c.shape_cache.min(u32::MAX as usize) as u32),
            ui_glyph_cache: Some(c.glyph_cache.min(u32::MAX as usize) as u32),
            ui_cache_evictions: Some(c.evictions),
            ui_atlas_pages: Some(c.atlas_pages.min(u32::MAX as usize) as u32),
            ui_atlas_bytes: Some(c.atlas_bytes as u64),
            ui_textures: Some(
                (self.textures.len() + self.atlas_textures.len()).min(u32::MAX as usize) as u32,
            ),
            ui_texture_bytes: Some(screen_bytes.saturating_add(atlas_bytes)),
            ..crate::stats_app::AppMemorySnapshot::default()
        }
    }

    /// Applies the `r_showfps` cvar to the overlay and syncs the console and
    /// statistics panels of the host UI pass with `console` (the console is
    /// optional: headless / overlay-only setups pass `None`). Call once per
    /// frame before [`LuaUiApp::frame`].
    pub fn sync_panels(
        &mut self,
        console: Option<&crate::console_app::ConsoleApp>,
        viewport: [f32; 2],
    ) -> bool {
        let mode = {
            let cvars = self.api.cvars();
            let reg = crate::cvars_app::lock(cvars);
            crate::cvars_app::overlay_mode_from_cvars(&reg)
        };
        if self.overlays.stats().mode() != mode {
            self.overlays.set_stats_mode(mode);
        }
        let mut changed = self.overlays.sync_stats(viewport, &mut self.shaper);
        if let Some(console) = console {
            changed |= self.overlays.sync_console(console, viewport, &mut self.shaper);
        } else {
            changed |= self.overlays.sync_console_closed(&mut self.shaper);
        }
        changed
    }

    /// F3: cycles the statistics overlay Off → Compact → Detailed → Full →
    /// Off (`r_showfps`), returns the new mode.
    pub fn toggle_stats_mode(&mut self) -> gwe_ui::OverlayMode {
        let next = self.overlays.stats().mode().next();
        let value = crate::cvars_app::overlay_mode_value(next);
        {
            let cvars = self.api.cvars();
            let mut reg = crate::cvars_app::lock(cvars);
            if let Err(error) = reg.set("r_showfps", &value.to_string()) {
                log::warn!("r_showfps: {error}");
            }
        }
        self.overlays.set_stats_mode(next);
        log::info!("stats overlay: {}", next.as_str());
        next
    }

    /// Current actor vitals + wallet snapshot (`gwe.actor.state()` from Rust).
    pub fn actor_snapshot(&self) -> ActorSnapshot {
        self.api.actor().snapshot()
    }
    /// Pushes a `sim_tick` event to Lua and drains the VM (`--sim`).
    pub fn push_sim_tick(&self, tick: u64) {
        let _z = gwe_profiler::zone!("ui_lua/sim_tick");
        if let Err(e) = self
            .api
            .emit_event(gwe_lua_api::GweEvent::SimTick { tick })
        {
            log::warn!(target: "ui_lua", "emit sim_tick failed: {e}");
            return;
        }
        match self.api.dispatch(gwe_lua_api::DrainBudget::UNLIMITED) {
            Ok(stats) => {
                if stats.failed > 0 {
                    log::warn!(
                        target: "ui_lua",
                        "sim_tick: {} handler failure(s) of {} deliveries",
                        stats.failed,
                        stats.deliveries
                    );
                }
            }
            Err(e) => log::warn!(target: "ui_lua", "sim_tick dispatch failed: {e}"),
        }
        self.drain_lua_commands();
    }

    /// Drains `gwe.command(...)` commands queued by the mod: `Log` messages go
    /// to the host log (target `lua`), other commands belong to a gameplay
    /// sim host (the UI host has no world to apply them to) and are dropped
    /// with a warning so a mod author sees that `gwe.command` is a no-op here
    /// instead of silently losing them.
    fn drain_lua_commands(&self) {
        for cmd in self.api.take_commands() {
            match cmd {
                gwe_lua_api::GweCommand::Log { msg } => {
                    log::info!(target: "lua", "{msg}");
                }
                other => {
                    log::warn!(
                        target: "ui_lua",
                        "gwe.command ignored by the UI host (no gameplay sim attached): {other:?}"
                    );
                }
            }
        }
    }

    /// Report lines printed by the app summary.
    pub fn report_lines(&self) -> Vec<String> {
        let s = &self.stats;
        let mut out = self.report.clone();
        out.push(format!(
            "ui_lua: screen '{}' (module '{}', lang {}) | {}x{} | {} vertices, {} indices ({} triangles) | {} texture batches + {} text batches + {} clips | {} screen textures + {} atlas pages + {} missing (white 1x1), {:.2} MB rgba8 | glyph quads {} | fonts {} | loc '{}' ({} strings) | module load {:.2} ms | first build {:.2} ms | last rebuild {:.2} ms | rebuilds {} cached frames {} (last cache check {:.1} us) | texture uploads {}",
            s.screen,
            s.module,
            s.lang,
            s.width,
            s.height,
            s.vertices,
            s.indices,
            s.triangles,
            s.texture_batches,
            s.text_batches,
            s.clips,
            s.screen_textures,
            s.atlas_pages,
            s.missing_textures,
            s.rgba_bytes as f64 / (1024.0 * 1024.0),
            s.glyph_quads,
            s.fonts,
            s.lang,
            s.loc_strings,
            s.module_load_ms,
            s.first_build_ms,
            s.last_build_ms,
            s.rebuilds,
            s.cached_frames,
            s.last_cached_us,
            s.texture_uploads
        ));
        let lua = self.api.ui().stats();
        out.push(format!(
            "ui_lua lua: {} events, {} actions, {} callbacks ({} errors) | screens built {} ({} build errors), reloads {} | host ui builds {}",
            s.events_sent,
            s.actions,
            s.callbacks,
            s.callback_errors,
            lua.builds,
            lua.build_errors,
            lua.reloads,
            s.rebuilds
        ));
        if let Some(hud) = self.hud.as_ref() {
            out.push(hud.report_line());
        }
        if let Some(dialog) = self.dialog.as_ref() {
            out.push(dialog.report_line());
        }
        out
    }
}


/// Empty collected draw (overlay-only frames with no overlay open yet).
fn empty_collected() -> CollectedDraw {
    CollectedDraw {
        vertices: Vec::new(),
        indices: Vec::new(),
        texture_batches: Vec::new(),
        text_batches: Vec::new(),
        clips: Vec::new(),
        glyph_quads: 0,
        texture_batch_count: 0,
        missing: 0,
        screen_textures: 0,
    }
}

/// Appends the Rust overlay draw lists (HUD, then the dialogue panel) after
/// the collected Lua screen draw. An overlay with an empty draw list is
/// skipped, so a closed dialogue panel costs nothing.
fn append_overlays(
    hud: &Option<crate::hud_app::HudApp>,
    dialog: &Option<crate::dialog_app::DialogApp>,
    pda: Option<&UiDrawList>,
    save_menu: &Option<crate::save_menu_app::SaveMenuApp>,
    overlays: &crate::overlays_ui::OverlayPanels,
    collected: &mut CollectedDraw,
    textures: &mut Vec<WorldTexture>,
    texture_index: &mut HashMap<String, u32>,
    gamedata: &Path,
) {
    if let Some(hud) = hud.as_ref() {
        let hud_draw = hud.draw();
        if !hud_draw.vertices.is_empty() && !hud_draw.indices.is_empty() {
            append_draw(
                collected,
                hud_draw,
                textures,
                texture_index,
                gamedata,
                0,
            );
        }
    }
    if let Some(dialog) = dialog.as_ref() {
        let dialog_draw = dialog.draw();
        if !dialog_draw.vertices.is_empty() && !dialog_draw.indices.is_empty() {
            append_draw(
                collected,
                dialog_draw,
                textures,
                texture_index,
                gamedata,
                0,
            );
        }
    }
    if let Some(draw) = pda.filter(|draw| !draw.indices.is_empty()) {
        append_draw(collected, draw, textures, texture_index, gamedata, 0);
    }
    // Save / load menu panel (plan 44D): empty draw list while closed.
    if let Some(menu) = save_menu.as_ref() {
        let menu_draw = menu.draw();
        if !menu_draw.vertices.is_empty() && !menu_draw.indices.is_empty() {
            append_draw(
                collected,
                menu_draw,
                textures,
                texture_index,
                gamedata,
                0,
            );
        }
    }
    // Console panel and statistics overlay (plan 40): both are empty draw
    // lists while the console is closed / the overlay is off.
    for panel_draw in [overlays.console_draw(), overlays.stats_draw()] {
        if !panel_draw.vertices.is_empty() && !panel_draw.indices.is_empty() {
            append_draw(
                collected,
                panel_draw,
                textures,
                texture_index,
                gamedata,
                0,
            );
        }
    }
}
/// Appends one more draw list (the Rust HUD overlay) after the collected Lua
/// draw: vertex indices and index ranges are shifted by the current buffer
/// sizes, screen textures share the `texture_index` map (the overlay's solid
/// quads reuse `__white`), and text batches reference the shared glyph atlas
/// pages (shifted by `atlas_page_base`, `0` when the shaper is shared).
fn append_draw(
    collected: &mut CollectedDraw,
    draw: &UiDrawList,
    textures: &mut Vec<WorldTexture>,
    texture_index: &mut HashMap<String, u32>,
    gamedata: &Path,
    atlas_page_base: u32,
) {
    let base_v = collected.vertices.len() as u32;
    let base_i = collected.indices.len() as u32;
    collected
        .vertices
        .extend(draw.vertices.iter().map(|v| UiVertex {
            pos: v.pos,
            uv: v.uv,
            color: v.color,
            radius: v.radius,
            mode: v.mode,
        }));
    collected.indices.extend(draw.indices.iter().map(|i| i + base_v));
    let mut missing = 0usize;
    for batch in &draw.texture_batches {
        let idx = match texture_index.get(&batch.texture) {
            Some(&idx) => idx,
            None => {
                let index = textures.len() as u32;
                match decode_lua_texture(gamedata, &batch.texture) {
                    Ok(texture) => textures.push(texture),
                    Err(err) => {
                        missing += 1;
                        log::warn!(
                            target: "ui_lua",
                            "HUD texture '{}' could not be decoded ({err}); using the white fallback",
                            batch.texture
                        );
                        textures.push(crate::ui_app::white_texture());
                    }
                }
                texture_index.insert(batch.texture.clone(), index);
                index
            }
        };
        collected.texture_batches.push((
            idx,
            (batch.index_range.start + base_i)..(batch.index_range.end + base_i),
        ));
    }
    collected.missing += missing;
    let _ = &mut missing;
    for batch in &draw.text_batches {
        collected.text_batches.push((
            batch.atlas_page + atlas_page_base,
            (batch.index_range.start + base_i)..(batch.index_range.end + base_i),
        ));
    }
    for c in &draw.clips {
        collected.clips.push(UiClip {
            rect: [c.rect.x, c.rect.y, c.rect.w, c.rect.h],
            index_range: (c.index_range.start + base_i)..(c.index_range.end + base_i),
        });
    }
    collected.glyph_quads += draw.glyph_quads;
    collected.texture_batch_count += draw.texture_batches.len();
    collected.screen_textures = textures.len();
}

/// Copies one draw list into renderer-ready vertex/index/clip data, resolves
/// (and caches) screen textures and records batch ranges in draw order.
fn collect_draw(
    draw: &UiDrawList,
    textures: &mut Vec<WorldTexture>,
    texture_index: &mut HashMap<String, u32>,
    gamedata: &Path,
) -> Result<CollectedDraw, String> {
    // ---- screen texture batches --------------------------------------
    let mut missing = 0usize;
    let mut missing_names: Vec<String> = Vec::new();
    let mut texture_batches: Vec<(u32, Range<u32>)> =
        Vec::with_capacity(draw.texture_batches.len());
    for batch in &draw.texture_batches {
        let idx = match texture_index.get(&batch.texture) {
            Some(&idx) => idx,
            None => {
                let index = textures.len() as u32;
                match decode_lua_texture(gamedata, &batch.texture) {
                    Ok(texture) => {
                        log::debug!(
                            target: "ui_lua",
                            "texture '{}' decoded -> ui texture {} ({}x{})",
                            batch.texture,
                            index,
                            texture.width,
                            texture.height
                        );
                        textures.push(texture);
                    }
                    Err(err) => {
                        missing += 1;
                        if missing_names.len() < 8 {
                            missing_names.push(format!("{}: {err}", batch.texture));
                        }
                        textures.push(crate::ui_app::white_texture());
                    }
                }
                texture_index.insert(batch.texture.clone(), index);
                index
            }
        };
        texture_batches.push((idx, batch.index_range.clone()));
    }
    if missing > 0 {
        log::warn!(
            target: "ui_lua",
            "{} UI texture(s) could not be decoded, using the white 1x1 fallback: {}",
            missing,
            missing_names.join("; ")
        );
    }

    // ---- text batches (atlas pages appended after screen textures) ---
    let text_batches: Vec<(u32, Range<u32>)> = draw
        .text_batches
        .iter()
        .map(|batch| (batch.atlas_page, batch.index_range.clone()))
        .collect();

    // ---- vertices / indices / clips -----------------------------------
    let vertices: Vec<UiVertex> = draw
        .vertices
        .iter()
        .map(|v| UiVertex {
            pos: v.pos,
            uv: v.uv,
            color: v.color,
            // SDF rounded rects (`MODE_SDF` = 3) carry their radius in
            // physical pixels; all other modes keep the plain quad path.
            radius: v.radius,
            mode: v.mode,
        })
        .collect();
    let indices = draw.indices.clone();
    let clips: Vec<UiClip> = draw
        .clips
        .iter()
        .map(|c| UiClip {
            rect: [c.rect.x, c.rect.y, c.rect.w, c.rect.h],
            index_range: c.index_range.clone(),
        })
        .collect();

    Ok(CollectedDraw {
        vertices,
        indices,
        texture_batches,
        text_batches,
        clips,
        glyph_quads: draw.glyph_quads,
        texture_batch_count: draw.texture_batches.len(),
        missing,
        screen_textures: textures.len(),
    })
}

/// Merges texture batches (screen textures) and text batches (atlas pages,
/// mapped to `screen_texture_count + page`) back into emission order.
///
/// Returns the frame plus the number of text batches kept (batches that
/// reference a missing atlas page are dropped).
fn assemble_frame(
    vertices: Vec<UiVertex>,
    indices: Vec<u32>,
    texture_batches: Vec<(u32, Range<u32>)>,
    text_batches: Vec<(u32, Range<u32>)>,
    clips: Vec<UiClip>,
    screen_textures: u32,
    atlas_pages: usize,
) -> (UiFrame, usize) {
    let mut batches: Vec<UiBatch> =
        Vec::with_capacity(texture_batches.len() + text_batches.len());
    let mut kept = 0usize;
    let mut ti = 0usize;
    let mut xi = 0usize;
    while ti < texture_batches.len() || xi < text_batches.len() {
        let take_texture = match (texture_batches.get(ti), text_batches.get(xi)) {
            (Some((_, tr)), Some((_, xr))) => tr.start <= xr.start,
            (Some(_), None) => true,
            (None, _) => false,
        };
        if take_texture {
            let (texture, range) = &texture_batches[ti];
            batches.push(UiBatch {
                index_range: range.clone(),
                texture: *texture,
            });
            ti += 1;
        } else {
            let (page, range) = &text_batches[xi];
            if (*page as usize) < atlas_pages {
                batches.push(UiBatch {
                    index_range: range.clone(),
                    texture: screen_textures + *page,
                });
                kept += 1;
            } else {
                log::warn!(
                    target: "ui_lua",
                    "text batch references atlas page {} but only {} pages exist",
                    page,
                    atlas_pages
                );
            }
            xi += 1;
        }
    }
    (
        UiFrame {
            vertices,
            indices,
            batches,
            clips,
        },
        kept,
    )
}

/// Decodes one screen texture referenced by a draw list: `__white` → 1x1
/// white, anything else `gamedata/textures/<name>.dds` (BC1–BC5/raw) or
/// `<name>.png`.
fn decode_lua_texture(gamedata: &Path, name: &str) -> Result<WorldTexture, String> {
    if name == gwe_ui::SOLID_TEXTURE {
        return Ok(crate::ui_app::white_texture());
    }
    match crate::ui_app::decode_ui_texture(gamedata, name) {
        Ok((texture, _format)) => Ok(texture),
        Err(dds_err) => decode_png_texture(gamedata, name)
            .map_err(|png_err| format!("dds: {dds_err}; png: {png_err}")),
    }
}

/// Upper bound of one decoded/expanded RGBA8 UI texture (4096x4096x4).
const MAX_PNG_RGBA_BYTES: usize =
    crate::ui_app::MAX_TEXTURE_DIM as usize * crate::ui_app::MAX_TEXTURE_DIM as usize * 4;
/// Maximum logical sum of temporary PNG buffers (decoded frame + expanded
/// RGBA8). Expansion is done in place, so a 4096x4096 image peaks at 64 MiB.
pub(crate) const MAX_PNG_TEMP_BYTES: usize = MAX_PNG_RGBA_BYTES;

/// Validates PNG dimensions against the renderer limit before any pixel
/// buffer is sized or allocated (plan 63 L4).
pub(crate) fn check_png_dims(w: u32, h: u32) -> Result<(), String> {
    if w == 0
        || h == 0
        || w > crate::ui_app::MAX_TEXTURE_DIM
        || h > crate::ui_app::MAX_TEXTURE_DIM
    {
        return Err(format!(
            "unusable png image {w}x{h} (limit {})",
            crate::ui_app::MAX_TEXTURE_DIM
        ));
    }
    Ok(())
}

/// Channels per pixel of the post-transform PNG output colour type.
fn png_channels(color: png::ColorType) -> Option<usize> {
    match color {
        png::ColorType::Rgba => Some(4),
        png::ColorType::Rgb => Some(3),
        png::ColorType::Grayscale => Some(1),
        png::ColorType::GrayscaleAlpha => Some(2),
        _ => None,
    }
}

/// Decodes `<gamedata>/textures/<name>.png` into RGBA8.
fn decode_png_texture(gamedata: &Path, name: &str) -> Result<WorldTexture, String> {
    let rel = name.replace('\\', "/");
    let rel = rel.trim_start_matches('/');
    let path = gamedata.join("textures").join(format!("{rel}.png"));
    let file = fs::File::open(&path).map_err(|e| format!("read {}: {e}", path.display()))?;
    let mut decoder = png::Decoder::new(std::io::BufReader::new(file));
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = decoder
        .read_info()
        .map_err(|e| format!("png header: {e}"))?;
    // Early dimension check BEFORE the decoded buffer is sized/allocated: an
    // 8192x8192 RGBA8 image would otherwise ask for 256 MiB (plan 63 L4).
    let (w, h) = {
        let info = reader.info();
        (info.width, info.height)
    };
    check_png_dims(w, h)?;
    let size = reader
        .output_buffer_size()
        .ok_or_else(|| "png: image too large".to_owned())?;
    let expected_rgba = (w as usize)
        .checked_mul(h as usize)
        .and_then(|p| p.checked_mul(4))
        .ok_or_else(|| format!("png size overflow {w}x{h}"))?;
    if expected_rgba > MAX_PNG_RGBA_BYTES || size > MAX_PNG_TEMP_BYTES {
        return Err(format!(
            "png {w}x{h} needs decoded buffer {size} B / RGBA8 {expected_rgba} B (limit {MAX_PNG_TEMP_BYTES} B)"
        ));
    }
    // Fallible reservation of the decoded frame buffer.
    let mut buf: Vec<u8> = Vec::new();
    buf.try_reserve_exact(size)
        .map_err(|_| format!("png buffer allocation failed ({size} bytes)"))?;
    buf.resize(size, 0);
    let info = reader
        .next_frame(&mut buf)
        .map_err(|e| format!("png data: {e}"))?;
    check_png_dims(info.width, info.height)?;
    let channels = png_channels(info.color_type)
        .ok_or_else(|| format!("unsupported png color type {:?}", info.color_type))?;
    let buffer_size = info.buffer_size();
    let expected_input = expected_rgba / 4 * channels;
    if buffer_size != expected_input || buffer_size > buf.len() {
        return Err(format!(
            "png decoded {} bytes for {w}x{h} (expected {expected_input})",
            buffer_size
        ));
    }
    buf.truncate(buffer_size);
    // Sum of temporary buffers: decoded frame + in-place expansion slack.
    let temp_sum = buffer_size
        .checked_add(expected_rgba.saturating_sub(buffer_size))
        .ok_or_else(|| format!("png temp size overflow {w}x{h}"))?;
    if temp_sum > MAX_PNG_TEMP_BYTES {
        return Err(format!(
            "png {w}x{h} needs {temp_sum} B of temporary buffers (limit {MAX_PNG_TEMP_BYTES} B)"
        ));
    }
    expand_png_to_rgba(&mut buf, w, h, info.color_type)?;
    if buf.len() != expected_rgba {
        return Err(format!(
            "png decoded {} bytes for {w}x{h} (expected {expected_rgba})",
            buf.len()
        ));
    }
    Ok(WorldTexture::rgba8(w, h, buf))
}

/// Expands a tightly packed decoded PNG frame to RGBA8 in place (plan 63 L4:
/// no second full-size buffer; the RGBA case moves the buffer as is).
fn expand_png_to_rgba(
    buf: &mut Vec<u8>,
    w: u32,
    h: u32,
    color: png::ColorType,
) -> Result<(), String> {
    let pixels = (w as usize) * (h as usize);
    let expected_rgba = pixels * 4;
    match color {
        png::ColorType::Rgba => {
            if buf.len() != expected_rgba {
                return Err(format!(
                    "png decoded {} bytes for {w}x{h} (expected {expected_rgba})",
                    buf.len()
                ));
            }
            Ok(())
        }
        png::ColorType::Rgb => {
            if buf.len() != pixels * 3 {
                return Err(format!(
                    "png decoded {} bytes for {w}x{h} (expected {})",
                    buf.len(),
                    pixels * 3
                ));
            }
            let extra = expected_rgba - buf.len();
            buf.try_reserve(extra)
                .map_err(|_| format!("png expand allocation failed ({expected_rgba} bytes)"))?;
            buf.resize(expected_rgba, 0);
            for i in (0..pixels).rev() {
                let src = i * 3;
                let dst = i * 4;
                let px = [buf[src], buf[src + 1], buf[src + 2], 255];
                buf[dst..dst + 4].copy_from_slice(&px);
            }
            Ok(())
        }
        png::ColorType::Grayscale => {
            if buf.len() != pixels {
                return Err(format!(
                    "png decoded {} bytes for {w}x{h} (expected {pixels})",
                    buf.len()
                ));
            }
            let extra = expected_rgba - buf.len();
            buf.try_reserve(extra)
                .map_err(|_| format!("png expand allocation failed ({expected_rgba} bytes)"))?;
            buf.resize(expected_rgba, 0);
            for i in (0..pixels).rev() {
                let g = buf[i];
                let dst = i * 4;
                let px = [g, g, g, 255];
                buf[dst..dst + 4].copy_from_slice(&px);
            }
            Ok(())
        }
        png::ColorType::GrayscaleAlpha => {
            if buf.len() != pixels * 2 {
                return Err(format!(
                    "png decoded {} bytes for {w}x{h} (expected {})",
                    buf.len(),
                    pixels * 2
                ));
            }
            let extra = expected_rgba - buf.len();
            buf.try_reserve(extra)
                .map_err(|_| format!("png expand allocation failed ({expected_rgba} bytes)"))?;
            buf.resize(expected_rgba, 0);
            for i in (0..pixels).rev() {
                let src = i * 2;
                let g = buf[src];
                let a = buf[src + 1];
                let dst = i * 4;
                let px = [g, g, g, a];
                buf[dst..dst + 4].copy_from_slice(&px);
            }
            Ok(())
        }
        other => Err(format!("unsupported png color type {other:?}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gwe_ui::{Color, FontBook, LayoutEngine, NodeProps, Theme, UiDrawList, UiTree};

    const ROOT: &str = r"D:\Games\GlobalWarRust";
    const FONT_BYTES: &[u8] = include_bytes!("../../gwe-ui/tests/fixtures/DroidSans.ttf");

    fn test_shaper() -> TextShaper {
        let mut book = FontBook::new();
        book.add("DroidSans", FONT_BYTES.to_vec());
        TextShaper::new(book)
    }

    #[test]
    fn converts_draw_list_to_valid_frame_with_sorted_batches() {
        let mut shaper = test_shaper();
        let mut tree = UiTree::new(Theme::default());
        let root = tree.root();
        let panel = tree.view(
            root,
            NodeProps::default()
                .width(gwe_ui::Dimension::dp(240.0))
                .height(gwe_ui::Dimension::dp(120.0))
                .background(Color::rgba(0.2, 0.3, 0.4, 0.8)),
        );
        let _text = tree.text(
            panel,
            "Hello frame",
            NodeProps::default()
                .font_size(18.0)
                .width(gwe_ui::Dimension::dp(200.0)),
        );
        let mut engine = LayoutEngine::new();
        let layout = engine.layout(&tree, &mut shaper, [640.0, 480.0], 1.0);
        let draw = UiDrawList::build(&tree, &layout, &mut shaper);
        assert!(!draw.texture_batches.is_empty(), "solid batch expected");
        assert!(!draw.text_batches.is_empty(), "text batch expected");

        let mut textures: Vec<WorldTexture> = Vec::new();
        let mut index: HashMap<String, u32> = HashMap::new();
        let gamedata = Path::new(ROOT).join("gamedata");
        let collected = collect_draw(&draw, &mut textures, &mut index, &gamedata).expect("collect");
        assert_eq!(collected.missing, 0);
        assert_eq!(collected.screen_textures, 1, "solid quads share __white");
        assert_eq!(textures.len(), 1);
        assert_eq!(textures[0].width, 1);
        assert_eq!(collected.vertices.len(), draw.vertices.len());
        assert_eq!(collected.indices, draw.indices);
        let atlas_pages = shaper.pages().len();
        assert!(atlas_pages >= 1, "text must have rasterized glyphs");
        let (frame, kept) = assemble_frame(
            collected.vertices,
            collected.indices,
            collected.texture_batches,
            collected.text_batches,
            collected.clips,
            textures.len() as u32,
            atlas_pages,
        );
        assert_eq!(kept, draw.text_batches.len());
        assert_eq!(
            frame.batches.len(),
            draw.texture_batches.len() + draw.text_batches.len()
        );
        let total = textures.len() + atlas_pages;
        assert!(
            frame.validate(total).is_ok(),
            "{:?}",
            frame.validate(total)
        );
        // Batches cover the whole index buffer in ascending, disjoint order.
        let mut prev_end = 0u32;
        for batch in &frame.batches {
            assert_eq!(batch.index_range.start, prev_end);
            prev_end = batch.index_range.end;
            if batch.texture > 0 {
                // Text batch: maps to screen_textures + atlas page.
                assert!(batch.texture as usize >= textures.len());
                assert!(batch.texture as usize - textures.len() < atlas_pages);
            }
        }
        assert_eq!(prev_end as usize, draw.indices.len());
        // The draw replays into one command per batch (no clips in this tree).
        assert_eq!(frame.plan_draws(640, 480).len(), frame.batches.len());
    }

    #[test]
    fn clips_and_missing_atlas_pages_are_handled() {
        let mut shaper = test_shaper();
        let mut tree = UiTree::new(Theme::default());
        let root = tree.root();
        let scroll = tree.scroll(
            root,
            gwe_ui::ScrollData::new().offset(0.0),
            NodeProps::default().width(gwe_ui::Dimension::dp(200.0)).height(gwe_ui::Dimension::dp(60.0)),
        );
        for i in 0..10 {
            tree.text(
                scroll,
                format!("row {i}"),
                NodeProps::default().font_size(16.0),
            );
        }
        let mut engine = LayoutEngine::new();
        let layout = engine.layout(&tree, &mut shaper, [320.0, 240.0], 1.0);
        let draw = UiDrawList::build(&tree, &layout, &mut shaper);
        assert!(!draw.clips.is_empty(), "scroll must clip its children");
        let mut textures: Vec<WorldTexture> = Vec::new();
        let mut index: HashMap<String, u32> = HashMap::new();
        let gamedata = Path::new(ROOT).join("gamedata");
        let collected = collect_draw(&draw, &mut textures, &mut index, &gamedata).expect("collect");
        assert_eq!(collected.clips.len(), draw.clips.len());
        // Drop the atlas pages: all text batches must be skipped, frame stays valid.
        let (frame, kept) = assemble_frame(
            collected.vertices,
            collected.indices,
            collected.texture_batches,
            collected.text_batches,
            collected.clips,
            textures.len() as u32,
            0,
        );
        assert_eq!(kept, 0);
        assert_eq!(frame.batches.len(), draw.texture_batches.len());
        assert!(frame.validate(textures.len()).is_ok());
        let cl = &frame.clips[0];
        assert!(cl.rect[2] > 0.0 && cl.rect[3] > 0.0);
        assert!(frame.plan_draws(320, 240).len() >= frame.batches.len());
    }

    #[test]
    fn png_texture_decodes_to_rgba8() {
        // Encode a 2x2 RGB PNG into a temp gamedata tree and decode it through
        // decode_lua_texture's PNG path.
        let dir = std::env::temp_dir().join(format!("gwe-ui-lua-png-{}", std::process::id()));
        let tex_dir = dir.join("gamedata").join("textures").join("ui");
        fs::create_dir_all(&tex_dir).expect("mkdir");
        let path = tex_dir.join("probe.png");
        {
            let file = fs::File::create(&path).expect("create png");
            let mut enc = png::Encoder::new(std::io::BufWriter::new(file), 2, 2);
            enc.set_color(png::ColorType::Rgb);
            enc.set_depth(png::BitDepth::Eight);
            let mut writer = enc.write_header().expect("png header");
            writer
                .write_image_data(&[255, 0, 0, 0, 255, 0, 0, 0, 255, 255, 255, 255])
                .expect("png data");
        }
        let gamedata = dir.join("gamedata");
        let tex = decode_lua_texture(&gamedata, r"ui\probe").expect("decode png");
        assert_eq!((tex.width, tex.height), (2, 2));
        assert_eq!(tex.data.len(), 2 * 2 * 4);
        assert_eq!(&tex.data[0..4], &[255, 0, 0, 255]);
        assert_eq!(&tex.data[4..8], &[0, 255, 0, 255]);
        assert_eq!(&tex.data[8..12], &[0, 0, 255, 255]);
        // Missing textures are a clean error, not a panic.
        assert!(decode_lua_texture(&gamedata, r"ui\__nope__").is_err());
        let _ = fs::remove_dir_all(&dir);
        // `__white` always resolves to the 1x1 solid fallback.
        let white = decode_lua_texture(&gamedata, "__white").expect("white");
        assert_eq!((white.width, white.height), (1, 1));
    }

    #[test]
    fn network_campaign_snapshot_reaches_pda_and_lua_actor_across_level_swap() {
        use crate::{cvars_app, items_app::ItemsApp, save_app};

        let root = save_app::tests::fake_level_root("network_campaign_ui");
        let make_items = || ItemsApp::from_parts(gwe_items::ItemRegistry::empty(), vec![], &[]);
        let mut items = make_items();
        let mut destination = make_items();
        let mut ui = LuaUiApp::load_overlay_only(
            root.to_str().unwrap(),
            "eng",
            gwe_lua_api::SharedInput::default_map(),
            items.shared_items(),
            items.shared_inventory(),
            items.shared_actor(),
            cvars_app::new_registry(),
        )
        .unwrap();
        ui.enable_dialog(ui.lua_dialogs());
        ui.enable_hud();
        ui.toggle_pda();
        let pda = ui.pda.as_mut().unwrap();
        pda.sync([1024.0, 768.0], 1.0, &mut ui.shaper, None, None);
        let empty_quads = pda.draw().quad_count;

        let server = LuaApi::open(&root, LuaApiConfig::new()).unwrap();
        let snapshot = || server.dialogs().encode_order_view().unwrap();
        server
            .eval("assert(gwe.quests.accept('job','factory','giver','item','bread',10))")
            .unwrap();
        server.inventory().try_add("bread", 2).unwrap();
        server.inventory().set_money(40);
        let dialogs = ui.lua_dialogs();
        dialogs.apply_order_view(&snapshot()).unwrap();
        ui.toggle_pda();
        ui.toggle_pda();
        let pda = ui.pda.as_mut().unwrap();
        pda.sync([1024.0, 768.0], 1.0, &mut ui.shaper, None, None);
        assert!(pda.draw().quad_count > empty_quads);
        let check = |stage: &str, ready: bool, count: u32, money: u32| {
            ui.api()
                .eval(&format!(
                    "local quest = gwe.quests.journal()[1]\n\
                     assert(quest.stage == '{stage}' and quest.ready == {ready})\n\
                     assert(gwe.inventory.count('bread') == {count})\n\
                     assert(gwe.actor.state().money == {money})"
                ))
                .unwrap();
        };
        check("active", true, 2, 40);

        server.eval("assert(gwe.quests.cancel('job'))").unwrap();
        server.inventory().set_money(50);
        let next = snapshot();
        assert!(dialogs.apply_order_view(&next[..next.len() - 1]).is_err());
        check("active", true, 2, 40);

        items.swap_level(&mut destination);
        check("active", true, 2, 40);
        dialogs.apply_order_view(&next).unwrap();
        check("cancelled", false, 2, 50);
        assert_eq!(items.actor().inventory().money(), 50);
        assert_eq!(items.inventory().count("bread"), 2);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn startup_screen_publishes_all_handles_or_none() {
        use crate::{cvars_app, items_app::ItemsApp, save_app, Config};

        let root = save_app::tests::fake_level_root("ui_startup");
        let dir = root.join("gamedata/scripts/txn");
        fs::create_dir_all(&dir).unwrap();
        fs::create_dir_all(root.join("appdata")).unwrap();
        let script = dir.join("main.lua");
        let mut items = ItemsApp::from_parts(gwe_items::ItemRegistry::empty(), vec![], &[]);
        let original = items.shared_actor();
        original.inventory().set_money(7);
        let before_rev = original.inventory().revision();
        let mut input = gwe_lua_api::SharedInput::default_map();
        let mut cvars = cvars_app::new_registry();
        let startup = cvars_app::lock(&cvars).clone();
        let change = r#"
            assert(gwe.inventory.add_money(10) == 17)
            assert(gwe.actor.state().money == 17)
            gwe.actor.set_hp(43)
            assert(gwe.cvars.set("r_exposure", 1.75))
            assert(gwe.cvars.set("g_play", true))
            assert(not gwe.input.save())
            assert(not gwe.input.reset())
            gwe.events.on("accepted", function() gwe.inventory.add_money(1) end)
        "#;
        let screen = r#"
            gwe.ui.screen("panel", function(v)
                v:view({ width = "100%", height = "100%" })
            end)
        "#;
        for (tail, expected) in [
            ("gwe.input.capture_key(function() end)", "does not define screen"),
            ("error('registration failed')", "registration failed"),
            ("local a = 0 for i = 1, 100000000 do a = a + i end", "budget exceeded"),
        ] {
            fs::write(&script, format!("{change}{tail}")).unwrap();
            let error = LuaUiApp::load_with_gameplay(
                root.to_str().unwrap(), "txn", Some("panel"), "rus",
                &mut input, Some(&mut items), &mut cvars,
            ).err().expect("bad registration");
            assert!(error.contains(expected), "{error}");
            assert_eq!(items.inventory().money(), 7);
            assert_eq!(items.inventory().revision(), before_rev);
            assert_eq!(items.actor().snapshot().hp, 100.);
            assert!(!input.is_capturing());
            assert_eq!(cvars_app::lock(&cvars).revision(), startup.revision());
            assert!(!root.join("appdata/controls.ltx").exists());
        }

        // Include a large, valid source. No candidate survives a failed load.
        let padding = "x".repeat(1024 * 1024);
        fs::write(&script, format!("{change}{screen}--{padding}")).unwrap();
        let mut ui = LuaUiApp::load_with_gameplay(
            root.to_str().unwrap(), "txn", Some("panel"), "rus",
            &mut input, Some(&mut items), &mut cvars,
        ).unwrap();
        assert_eq!(ui.emit_event("accepted", &[]), 1);
        assert_eq!(items.inventory().money(), 18);
        assert_eq!(items.actor().snapshot().money, 18);
        assert_eq!(items.actor().snapshot().hp, 43.);
        assert_eq!(original.inventory().money(), 7);
        assert_eq!(ui.startup_pause_reason(), Some("Lua menu"));
        ui.enable_hud();
        assert!(ui.startup_pause_reason().is_none());
        ui.hud_mut().unwrap().set_inventory_open(true);
        assert_eq!(ui.startup_pause_reason(), Some("inventory"));
        ui.hud_mut().unwrap().set_inventory_open(false);
        assert!(ui.startup_pause_reason().is_none());
        ui.api().eval(r#"
            gwe.ui.screen("panel", function(v)
                v:button("OK", { id = "accept" })
            end)
        "#).unwrap();
        assert_eq!(ui.startup_pause_reason(), Some("Lua menu"));
        ui.api().eval(r#"gwe.ui.set_visible("panel", "accept", false)"#).unwrap();
        assert!(ui.startup_pause_reason().is_none());
        assert_eq!(ui.api().eval("return gwe.input.save()").unwrap().as_bool(), Some(true));
        assert!(root.join("appdata/controls.ltx").is_file());

        let mut cfg = Config::default();
        cvars_app::sync_first_frame(&mut cfg, startup.clone(), &cvars_app::lock(&cvars));
        assert_eq!(cfg.exposure, 1.75);
        assert!(!cfg.play, "the world has already been created");
        cvars_app::lock(&cvars).set("r_exposure", "2").unwrap();
        cvars_app::sync_first_frame(&mut cfg, startup, &cvars_app::lock(&cvars));
        assert_eq!(cfg.exposure, 2.);
        drop(ui);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn lua_ui_app_loads_ui_demo_on_real_root() {
        let script = Path::new(ROOT).join("gamedata/scripts/ui_demo/main.lua");
        if !script.is_file() {
            eprintln!("skip: {} not present", script.display());
            return;
        }
        let app = LuaUiApp::load(ROOT, "ui_demo", None, "rus").expect("load ui_demo");
        assert_eq!(app.screen_name(), "ui_demo");
        assert_eq!(app.module_name(), "ui_demo");
        assert!(app.stats().fonts > 0, "no fonts loaded");
        assert!(!app.has_open_modal(), "demo modal starts closed");
        // A missing screen is a clean error listing the registered screens.
        let err = LuaUiApp::load(ROOT, "ui_demo", Some("__no_such_screen__"), "rus")
            .err()
            .expect("missing screen must error");
        assert!(err.contains("__no_such_screen__"), "{err}");
        assert!(err.contains("ui_demo"), "{err}");
    }

    #[test]
    fn f3_overlay_cycle_and_panels_are_wired_to_the_lua_pass() {
        use gwe_ui::OverlayMode;
        let mut app = LuaUiApp::load(ROOT, "ui_demo", None, "rus").expect("load ui_demo");
        let cvars = app.api.cvars().clone();
        // F3 cycle: Off → Compact → Detailed → Full → Off.
        assert_eq!(app.overlays().stats().mode(), OverlayMode::Off);
        for (expect, value) in [
            (OverlayMode::Compact, "1"),
            (OverlayMode::Detailed, "2"),
            (OverlayMode::Full, "3"),
            (OverlayMode::Off, "0"),
        ] {
            let mode = app.toggle_stats_mode();
            assert_eq!(mode, expect);
            assert_eq!(
                app.api.cvars().lock().unwrap().get("r_showfps"),
                Some(value),
                "toggle writes r_showfps"
            );
            assert_eq!(app.overlays().stats().mode(), mode);
        }
        // Off: syncing the panels does nothing (zero nodes).
        assert!(!app.sync_panels(None, [1280.0, 720.0]));
        assert!(app.overlays().stats_draw().vertices.is_empty());
        // A sample + `r_showfps=1`: the compact panel is built and drawn.
        app.api
            .cvars()
            .lock()
            .unwrap()
            .set("r_showfps", "1")
            .unwrap();
        let sample = gwe_ui::FrameSample {
            frame_index: 1,
            frame_ms: 16.0,
            cpu_ms: 1.0,
            ..gwe_ui::FrameSample::default()
        };
        app.feed_stats(&sample, 1.0);
        assert!(app.sync_panels(None, [1280.0, 720.0]));
        assert_eq!(app.overlays().stats().mode(), OverlayMode::Compact);
        assert!(!app.overlays().stats_draw().vertices.is_empty());
        // Back to off: cleared again.
        app.api
            .cvars()
            .lock()
            .unwrap()
            .set("r_showfps", "0")
            .unwrap();
        app.feed_stats(&sample, 1.5);
        assert!(app.sync_panels(None, [1280.0, 720.0]));
        assert!(app.overlays().stats_draw().vertices.is_empty());
        let _ = cvars;
    }

    #[test]
    fn png_dimension_check_boundaries() {
        assert!(check_png_dims(0, 1).is_err());
        assert!(check_png_dims(1, 0).is_err());
        assert!(check_png_dims(4096, 4096).is_ok());
        let err = check_png_dims(4097, 1).unwrap_err();
        assert!(err.contains("4097x1") && err.contains("limit 4096"), "{err}");
        assert!(check_png_dims(8192, 8192).is_err());
        // One RGBA8 4096x4096 image: the in-place expansion never needs more.
        assert_eq!(MAX_PNG_TEMP_BYTES, 4096 * 4096 * 4);
    }

    #[test]
    fn png_expansion_is_in_place_and_checks_sizes() {
        // 2x2 RGB -> RGBA in place.
        let mut rgb = vec![255, 0, 0, 0, 255, 0, 0, 0, 255, 255, 255, 255];
        expand_png_to_rgba(&mut rgb, 2, 2, png::ColorType::Rgb).expect("rgb");
        assert_eq!(
            rgb,
            vec![
                255, 0, 0, 255, 0, 255, 0, 255, 0, 0, 255, 255, 255, 255, 255, 255
            ]
        );
        // Wrong decoded size is a clean error, not a panic.
        let mut bad = vec![0u8; 5];
        assert!(expand_png_to_rgba(&mut bad, 2, 2, png::ColorType::Rgb).is_err());
        // 2x2 grayscale -> RGBA.
        let mut gray = vec![10, 20, 30, 40];
        expand_png_to_rgba(&mut gray, 2, 2, png::ColorType::Grayscale).expect("gray");
        assert_eq!(
            gray,
            vec![
                10, 10, 10, 255, 20, 20, 20, 255, 30, 30, 30, 255, 40, 40, 40, 255
            ]
        );
        // 2x2 grayscale+alpha -> RGBA.
        let mut ga = vec![10, 1, 20, 2, 30, 3, 40, 4];
        expand_png_to_rgba(&mut ga, 2, 2, png::ColorType::GrayscaleAlpha).expect("ga");
        assert_eq!(
            ga,
            vec![10, 10, 10, 1, 20, 20, 20, 2, 30, 30, 30, 3, 40, 40, 40, 4]
        );
        // RGBA stays untouched.
        let mut rgba = vec![1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16];
        expand_png_to_rgba(&mut rgba, 2, 2, png::ColorType::Rgba).expect("rgba");
        assert_eq!(
            rgba,
            vec![1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16]
        );
    }

    fn crc32(bytes: &[u8]) -> u32 {
        let mut crc = 0xFFFF_FFFFu32;
        for &b in bytes {
            crc ^= b as u32;
            for _ in 0..8 {
                let mask = (crc & 1).wrapping_neg();
                crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
            }
        }
        !crc
    }

    /// Valid 1x1 RGBA PNG with a patched IHDR size and recomputed CRC.
    fn png_with_ihdr(w: u32, h: u32) -> Vec<u8> {
        let mut bytes = Vec::new();
        {
            let mut enc = png::Encoder::new(&mut bytes, 1, 1);
            enc.set_color(png::ColorType::Rgba);
            enc.set_depth(png::BitDepth::Eight);
            let mut writer = enc.write_header().expect("png header");
            writer
                .write_image_data(&[10, 20, 30, 255])
                .expect("png data");
        }
        bytes[16..20].copy_from_slice(&w.to_be_bytes());
        bytes[20..24].copy_from_slice(&h.to_be_bytes());
        let crc = crc32(&bytes[12..29]);
        bytes[29..33].copy_from_slice(&crc.to_be_bytes());
        bytes
    }

    #[test]
    fn oversized_png_is_rejected_before_decode_and_buffer_allocation() {
        let dir = std::env::temp_dir().join(format!(
            "gwe-ui-lua-png-l4-{}",
            std::process::id()
        ));
        let tex_dir = dir.join("gamedata").join("textures");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&tex_dir).expect("create temp textures");
        let gamedata = dir.join("gamedata");
        // 8192x8192 RGBA8 would need 256 MiB if decoded before the check.
        fs::write(tex_dir.join("huge.png"), png_with_ihdr(8192, 8192))
            .expect("write huge png");
        let err = decode_png_texture(&gamedata, "huge").unwrap_err();
        assert!(err.contains("8192x8192") && err.contains("limit 4096"), "{err}");
        // One pixel over the limit is rejected as well.
        fs::write(tex_dir.join("over.png"), png_with_ihdr(4097, 1)).expect("write over png");
        let err = decode_png_texture(&gamedata, "over").unwrap_err();
        assert!(err.contains("4097x1"), "{err}");
        // A valid small RGBA PNG still decodes (buffer moved, no extra copy).
        fs::write(tex_dir.join("ok.png"), png_with_ihdr(1, 1)).expect("write ok png");
        let tex = decode_png_texture(&gamedata, "ok").expect("decode ok png");
        assert_eq!((tex.width, tex.height), (1, 1));
        assert_eq!(*tex.data, vec![10, 20, 30, 255]);
        let _ = fs::remove_dir_all(&dir);
    }
}

pub fn parse_scale(value: &str) -> Result<f32, String> {
    value.parse::<f32>().ok().filter(|v| (0.75..=2.0).contains(v))
        .ok_or_else(|| "--lua-ui-scale requires a number in 0.75..2".to_owned())
}

#[test]
fn lua_scale_rejects_nonfinite_and_out_of_bounds() {
    for s in ["NaN", "inf", "0", "0.74", "2.01", ""] {
        assert!(parse_scale(s).is_err());
    }
    for n in [0.75, 1.0, 1.5, 2.0] { assert_eq!(parse_scale(&n.to_string()), Ok(n)); }
}

// Fixed-size modal panels must retain reachable action buttons at 200%.
pub(crate) fn panel_scale(viewport: [f32; 2], user: f32, size: [f32; 2]) -> f32 {
    let adaptive = gwe_ui::UiScale::from_viewport(viewport, 1.0).scale;
    let fit = (viewport[0] / size[0]).min(viewport[1] / size[1]);
    user.min(fit / adaptive)
}

#[test]
fn native_panel_scale_fits_at_max_zoom() {
    let size = [gwe_ui::SAVE_PANEL_WIDTH, gwe_ui::SAVE_PANEL_HEIGHT];
    for vp in [[1920., 1080.], [1024., 768.], [3440., 1440.]] {
        assert_eq!(panel_scale(vp, 1.25, size), 1.25);
        let scale = gwe_ui::UiScale::from_viewport(vp, panel_scale(vp, 2., size)).scale;
        assert!(scale * size[0] <= vp[0] + 0.01);
        assert!(scale * size[1] <= vp[1] + 0.01);
    }
}

// Input coordinates already use physical pixels. Correct only the multiplier
// missing from adaptive layout, never multiply DPI into cursor coordinates.
pub(crate) fn monitor_scale(viewport: [f32; 2], user: f32, dpi: f64) -> f32 {
    let adaptive = gwe_ui::UiScale::from_viewport(viewport, 1.0).scale;
    let boost = (dpi as f32 / adaptive).max(1.0);
    (user * boost).clamp(gwe_ui::UiScale::MIN_USER_SCALE, gwe_ui::UiScale::MAX_USER_SCALE)
}

#[test]
fn monitor_scale_does_not_double_count_a_physical_resize() {
    let hd = [1920., 1080.];
    assert_eq!(monitor_scale(hd, 1., 1.), 1.);
    assert_eq!(monitor_scale(hd, 1., 1.5), 1.5);
    assert_eq!(monitor_scale(hd, 1.5, 2.), 2.);
    assert_eq!(monitor_scale([2880., 1620.], 1., 1.5), 1.);
    assert_eq!(monitor_scale([3840., 2160.], 1.25, 2.), 1.25);
    assert_eq!(monitor_scale([1280., 720.], 1., 1.), 1.5);
}
