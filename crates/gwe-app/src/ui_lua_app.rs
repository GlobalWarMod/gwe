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
use gwe_ui::{FontBook, TextShaper, UiDrawList, UiEvent};

/// Key of the last converted+uploaded frame: screen build stamp, draw list
/// build counter and primary target size. Equal key = nothing changed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct FrameKey {
    stamp: u64,
    builds: u64,
    width: u32,
    height: u32,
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
    key: Option<FrameKey>,
    /// Named-node rects already logged (`GWE_UI_RECTS` debug aid).
    rects_logged: bool,
    stats: LuaUiStats,
    report: Vec<String>,
}

impl LuaUiApp {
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
        Self::load_with_input(
            root,
            module,
            screen,
            lang,
            gwe_lua_api::SharedInput::default_map(),
        )
    }

    /// Same as [`LuaUiApp::load`] but with the live binding layout shared
    /// with the application: `gwe.input.rebind/unbind/reset` from Lua take
    /// effect on the live input and key capture is polled by the host.
    pub fn load_with_input(
        root: &str,
        module: &str,
        screen: Option<&str>,
        lang: &str,
        input: gwe_lua_api::SharedInput,
    ) -> Result<Self, String> {
        let items = SharedItems::empty();
        let inventory = SharedInventory::empty();
        let actor = SharedActor::new(Default::default(), inventory.clone());
        Self::load_with_gameplay(root, module, screen, lang, input, items, inventory, actor)
    }

    /// Same as [`LuaUiApp::load_with_input`] plus the live gameplay handles
    /// shared with `gwe.items.*` / `gwe.inventory.*` / `gwe.actor.*`.
    #[allow(clippy::too_many_arguments)]
    pub fn load_with_gameplay(
        root: &str,
        module: &str,
        screen: Option<&str>,
        lang: &str,
        input: gwe_lua_api::SharedInput,
        items: SharedItems,
        inventory: SharedInventory,
        actor: SharedActor,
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
        let api = LuaApi::open(
            root_path,
            LuaApiConfig::new()
                .with_lang(lang)
                .with_input(input)
                .with_items(items)
                .with_inventory(inventory.clone())
                .with_actor(actor),
        )
            .map_err(|e| format!("open Lua API on '{}': {e}", root_path.display()))?;
        let open_ms = t_open.elapsed().as_secs_f64() * 1000.0;
        let vfs_path = format!("scripts/{module}/main.lua");
        let t_load = Instant::now();
        api.load_module_vfs(module, &vfs_path)
            .map_err(|e| format!("load module '{module}' from '{vfs_path}': {e}"))?;
        let module_load_ms = t_load.elapsed().as_secs_f64() * 1000.0;

        let screen_name = screen.unwrap_or(module).to_owned();
        if !api.ui().has_screen(&screen_name) {
            let names = api.ui().screen_names();
            return Err(format!(
                "module '{module}' does not define screen '{screen_name}' (registered screens: {})",
                if names.is_empty() {
                    "none".to_owned()
                } else {
                    names.join(", ")
                }
            ));
        }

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
            key: None,
            rects_logged: false,
            stats,
            report,
        })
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
    pub fn frame(&mut self, dt: f32, renderer: &mut Renderer) -> Result<FrameOutcome, String> {
        let _z = gwe_profiler::zone!("ui_lua/frame");
        let dt = if dt.is_finite() {
            dt.clamp(0.0, 0.25)
        } else {
            0.0
        };
        // Time-driven UI state (tooltip hover delay, modal fade); the draw
        // cache key picks up any visual change it causes.
        match self.api.ui().advance(&self.screen, dt) {
            Ok(_) => {}
            Err(e) => log::warn!(target: "ui_lua", "advance failed: {e}"),
        }
        self.update(renderer)
    }

    fn update(&mut self, renderer: &mut Renderer) -> Result<FrameOutcome, String> {
        let _z = gwe_profiler::zone!("ui_lua/update");
        let t0 = Instant::now();
        let (w, h) = renderer.primary_size();
        let (width, height) = (w.max(1), h.max(1));
        let viewport = [width as f32, height as f32];

        // ---- 1) cached layout + draw list (zero alloc on cache hit) -----
        enum Step {
            Cached,
            Built(FrameKey, CollectedDraw),
        }
        let log_rects = std::env::var_os("GWE_UI_RECTS").is_some() && !self.rects_logged;
        let step = {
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
                let _ = screen.layout(viewport, 1.0, shaper);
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
            let draw = screen.draw(viewport, 1.0, shaper);
            let rebuilt = draw.build_count != builds_before;
            let key = FrameKey {
                stamp,
                builds: draw.build_count,
                width,
                height,
            };
            if !rebuilt && self.key == Some(key) && self.uploaded_once {
                Step::Cached
            } else {
                let collected = collect_draw(
                    draw,
                    &mut self.textures,
                    &mut self.texture_index,
                    &self.gamedata,
                )?;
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
        if need_atlas {
            self.atlas_textures.clear();
            self.atlas_textures.reserve(pages_len);
            for page in self.shaper.pages() {
                self.atlas_textures.push(WorldTexture::rgba8(
                    page.width,
                    page.height,
                    page.pixels.clone(),
                ));
            }
        }
        let need_screen = self.uploaded_screen_count != self.textures.len();
        let total_textures = self.textures.len() + self.atlas_textures.len();
        if !self.uploaded_once || need_atlas || need_screen {
            let mut upload: Vec<WorldTexture> =
                Vec::with_capacity(self.textures.len() + self.atlas_textures.len());
            upload.extend(self.textures.iter().cloned());
            upload.extend(self.atlas_textures.iter().cloned());
            renderer
                .set_ui_textures(upload)
                .map_err(|e| format!("set_ui_textures: {e}"))?;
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
        {
            let api = &self.api;
            let shaper = &mut self.shaper;
            if let Ok(mut screen) = api.ui().access(&self.screen) {
                let _ = screen.layout(viewport, 1.0, shaper);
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
                        "event {:?} -> actions [{}] | callbacks {} (errors {})",
                        event,
                        actions.join(", "),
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

    /// Whether the presented screen has an open `Modal` node (host menu/play
    /// switching: a click outside modals may capture the cursor).
    pub fn has_open_modal(&self) -> bool {
        self.api
            .ui()
            .has_open_modal(&self.screen)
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

    /// Evaluates a Lua chunk in the VM (host-driven scripts / self tests).
    pub fn eval_lua(&mut self, source: &str) -> Result<(), String> {
        self.api
            .eval(source)
            .map(|_| ())
            .map_err(|e| format!("eval failed: {e}"))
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
        out
    }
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
    let size = reader
        .output_buffer_size()
        .ok_or_else(|| "png: image too large".to_owned())?;
    let mut buf = vec![0u8; size];
    let info = reader
        .next_frame(&mut buf)
        .map_err(|e| format!("png data: {e}"))?;
    let (w, h) = (info.width, info.height);
    if w == 0
        || h == 0
        || w > crate::ui_app::MAX_TEXTURE_DIM
        || h > crate::ui_app::MAX_TEXTURE_DIM
    {
        return Err(format!("unusable png image {w}x{h}"));
    }
    let bytes = &buf[..info.buffer_size()];
    let rgba: Vec<u8> = match info.color_type {
        png::ColorType::Rgba => bytes.to_vec(),
        png::ColorType::Rgb => {
            let mut out = Vec::with_capacity((w * h * 4) as usize);
            for px in bytes.chunks_exact(3) {
                out.extend_from_slice(&[px[0], px[1], px[2], 255]);
            }
            out
        }
        png::ColorType::Grayscale => {
            let mut out = Vec::with_capacity((w * h * 4) as usize);
            for &g in bytes {
                out.extend_from_slice(&[g, g, g, 255]);
            }
            out
        }
        png::ColorType::GrayscaleAlpha => {
            let mut out = Vec::with_capacity((w * h * 4) as usize);
            for px in bytes.chunks_exact(2) {
                out.extend_from_slice(&[px[0], px[0], px[0], px[1]]);
            }
            out
        }
        other => return Err(format!("unsupported png color type {other:?}")),
    };
    if rgba.len() != (w as usize) * (h as usize) * 4 {
        return Err(format!("png decoded {} bytes for {w}x{h}", rgba.len()));
    }
    Ok(WorldTexture::rgba8(w, h, rgba))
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
}
