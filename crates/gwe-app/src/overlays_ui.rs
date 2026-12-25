//! Retained `gwe-ui` panels of the in-game console and the statistics overlay
//! (plan 40 §2): both are built into their own `UiTree`, laid out and
//! rasterised into a [`UiDrawList`] that the host UI pass (`ui_lua_app`)
//! appends after the HUD / dialogue panel, sharing the host's `TextShaper`
//! glyph atlas (no extra atlas pages, no extra texture uploads).
//!
//! * Console closed → the console draw list is empty and its revision does
//!   not change: zero nodes, zero rebuilding, the UI frame stays cached.
//! * Overlay mode `Off` / `Full`/`Detailed`/`Compact` change → the stats
//!   panel is rebuilt only when the formatted text, the mode or the viewport
//!   changed (the text is re-formatted by `StatsOverlay` at most 4 Hz).
//!
//! The panels own [`StatsOverlay`] (ring buffers / EMA / text cache) and are
//! fed once per frame with [`OverlayPanels::feed_stats`].

use gwe_ui::stats_overlay::build_stats_overlay;
use gwe_ui::{
    FrameSample, LayoutEngine, OverlayMode, StatsOverlay, TextShaper, Theme, UiDrawList, UiTree,
};

use crate::console_app::ConsoleApp;

/// Console + statistics overlay panels of the host UI pass.
pub struct OverlayPanels {
    theme: Theme,
    console_tree: UiTree,
    console_engine: LayoutEngine,
    console_draw: UiDrawList,
    console_key: Option<(u64, [f32; 2], u32, u32)>,
    stats_tree: UiTree,
    stats_engine: LayoutEngine,
    stats_draw: UiDrawList,
    stats_key: Option<(u64, OverlayMode, [f32; 2])>,
    stats: StatsOverlay,
    revision: u64,
}

impl Default for OverlayPanels {
    fn default() -> Self {
        Self::new()
    }
}

impl OverlayPanels {
    /// Empty panels (console closed, overlay off): zero nodes, zero draw.
    pub fn new() -> Self {
        let theme = Theme::default();
        Self {
            console_tree: UiTree::new(theme.clone()),
            console_engine: LayoutEngine::new(),
            console_draw: UiDrawList::new(),
            console_key: None,
            stats_tree: UiTree::new(theme.clone()),
            stats_engine: LayoutEngine::new(),
            stats_draw: UiDrawList::new(),
            stats_key: None,
            stats: StatsOverlay::new(),
            theme,
            revision: 0,
        }
    }

    /// Revision of the appended draw lists: changes whenever the console or
    /// the overlay draw output changed (the UI frame cache key includes it).
    pub fn revision(&self) -> u64 {
        self.revision
    }

    /// Console panel draw list (empty while closed).
    pub fn console_draw(&self) -> &UiDrawList {
        &self.console_draw
    }

    /// Statistics overlay draw list (empty while the mode is `Off`).
    pub fn stats_draw(&self) -> &UiDrawList {
        &self.stats_draw
    }

    /// Live statistics overlay state (mode, smoothed FPS, formatted lines).
    pub fn stats(&self) -> &StatsOverlay {
        &self.stats
    }

    /// Feeds one frame into the statistics overlay (ring buffers, EMA, text
    /// re-format at most 4 Hz while the overlay is on; nothing while off).
    pub fn feed_stats(&mut self, sample: &FrameSample, now_secs: f64) {
        self.stats.sample(sample, now_secs);
    }

    /// Sets the overlay mode (cvar `r_showfps` / F3 / `stats <mode>`).
    pub fn set_stats_mode(&mut self, mode: OverlayMode) {
        self.stats.set_mode(mode);
    }

    /// Syncs the console panel (command console or the read-only log window,
    /// whichever is open) with `console`: rebuilds the tree, layout and
    /// draw list only when the console state revision, the viewport, the
    /// panel height (`con_height`) or the font scale (`con_font_scale`)
    /// changed (or the console just closed). New engine log lines for the
    /// log window are pulled from the capture ring first (`sync_log` bumps
    /// the revision). Returns `true` when the draw output changed.
    pub fn sync_console(
        &mut self,
        console: &ConsoleApp,
        viewport: [f32; 2],
        shaper: &mut TextShaper,
    ) -> bool {
        if !console.visible() {
            if self.console_key.is_none() && self.console_draw.vertices.is_empty() {
                return false;
            }
            self.console_tree = UiTree::new(self.theme.clone());
            self.console_draw = UiDrawList::new();
            self.console_key = None;
            self.revision += 1;
            return true;
        }
        console.sync_log();
        let key = (
            console.revision(),
            viewport,
            console.font_scale().to_bits(),
            console.height_fraction().to_bits(),
        );
        if self.console_key == Some(key) {
            return false;
        }
        let mut tree = UiTree::new(self.theme.clone());
        let root = tree.root();
        let built = if console.log_visible() {
            console.build_log_ui(&mut tree, root, viewport).is_some()
        } else {
            console.build_ui(&mut tree, root, viewport).is_some()
        };
        self.console_tree = tree;
        self.console_engine.invalidate();
        self.console_draw = UiDrawList::new();
        if built {
            let layout = self
                .console_engine
                .layout(&self.console_tree, shaper, viewport, 1.0)
                .clone();
            self.console_draw
                .build_into(&self.console_tree, &layout, shaper);
            self.console_key = Some(key);
        } else {
            self.console_key = None;
        }
        self.revision += 1;
        true
    }

    /// Clears the console panel when no console is attached (or it closed):
    /// returns `true` when the draw output changed.
    pub fn sync_console_closed(&mut self, _shaper: &mut TextShaper) -> bool {
        if self.console_key.is_none() && self.console_draw.vertices.is_empty() {
            return false;
        }
        self.console_tree = UiTree::new(self.theme.clone());
        self.console_draw = UiDrawList::new();
        self.console_key = None;
        self.revision += 1;
        true
    }

    /// Syncs the statistics overlay panel: rebuilds it only when the mode,
    /// the formatted text or the viewport changed. Returns `true` when the
    /// draw output changed.
    pub fn sync_stats(&mut self, viewport: [f32; 2], shaper: &mut TextShaper) -> bool {
        let mode = self.stats.mode();
        if !self.stats.is_on() || self.stats.lines().is_empty() {
            if self.stats_key.is_none() && self.stats_draw.vertices.is_empty() {
                return false;
            }
            self.stats_tree = UiTree::new(self.theme.clone());
            self.stats_draw = UiDrawList::new();
            self.stats_key = None;
            self.revision += 1;
            return true;
        }
        let key = (stats_text_hash(&self.stats), mode, viewport);
        if self.stats_key == Some(key) {
            return false;
        }
        let mut tree = UiTree::new(self.theme.clone());
        let root = tree.root();
        let pixels = (
            viewport[0].max(1.0) as u32,
            viewport[1].max(1.0) as u32,
        );
        let built = build_stats_overlay(&mut tree, root, pixels, &self.stats).is_some();
        self.stats_tree = tree;
        self.stats_engine.invalidate();
        self.stats_draw = UiDrawList::new();
        if built {
            let layout = self
                .stats_engine
                .layout(&self.stats_tree, shaper, viewport, 1.0)
                .clone();
            self.stats_draw
                .build_into(&self.stats_tree, &layout, shaper);
            self.stats_key = Some(key);
        } else {
            self.stats_key = None;
        }
        self.revision += 1;
        true
    }
}

/// Cheap FNV-1a hash of the formatted overlay lines (change detection for
/// the stats panel rebuild).
fn stats_text_hash(stats: &StatsOverlay) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for line in stats.lines() {
        for byte in line.bytes() {
            hash ^= byte as u64;
            hash = hash.wrapping_mul(0x0000_0100_0000_01B3);
        }
        hash ^= 0x0a;
        hash = hash.wrapping_mul(0x0000_0100_0000_01B3);
    }
    hash
}

#[cfg(test)]
mod tests {
    use super::*;

    const FONT_BYTES: &[u8] = include_bytes!("../../gwe-ui/tests/fixtures/DroidSans.ttf");

    fn shaper() -> TextShaper {
        let mut book = gwe_ui::FontBook::new();
        book.add("DroidSans", FONT_BYTES.to_vec());
        TextShaper::new(book)
    }

    fn sample() -> FrameSample {
        FrameSample {
            frame_index: 7,
            frame_ms: 16.0,
            cpu_ms: 2.5,
            encode_ms: 1.0,
            submit_ms: 0.5,
            gpu_ms: 8.0,
            draw_calls: 120,
            ui_draw_calls: 4,
            views: 1,
            process_rss_mb: 512.0,
            process_cpu_pct: 42.0,
            threads: 12,
            ..FrameSample::default()
        }
    }

    #[test]
    fn console_panel_draws_only_while_open() {
        let cvars = crate::cvars_app::new_registry();
        let mut console = ConsoleApp::new(cvars);
        let mut panels = OverlayPanels::new();
        let mut shaper = shaper();
        let viewport = [1280.0, 720.0];
        // Closed: nothing built, no revision bump.
        assert!(!panels.sync_console(&console, viewport, &mut shaper));
        assert!(panels.console_draw().vertices.is_empty());
        // Open: the panel draws quads.
        console.open();
        assert!(panels.sync_console(&console, viewport, &mut shaper));
        assert!(
            !panels.console_draw().vertices.is_empty(),
            "open console panel draws"
        );
        let rev = panels.revision();
        assert!(
            !panels.sync_console(&console, viewport, &mut shaper),
            "unchanged console is cached"
        );
        assert_eq!(panels.revision(), rev);
        // A new log line rebuilds the panel.
        console.push_log("hello console", gwe_ui::ConsoleLineKind::Ok);
        assert!(panels.sync_console(&console, viewport, &mut shaper));
        // Closed again: the draw list is cleared.
        console.close();
        assert!(panels.sync_console(&console, viewport, &mut shaper));
        assert!(panels.console_draw().vertices.is_empty());
        let rev = panels.revision();
        assert!(!panels.sync_console(&console, viewport, &mut shaper));
        assert_eq!(panels.revision(), rev);
        // `sync_console_closed` clears a stale panel as well.
        console.open();
        assert!(panels.sync_console(&console, viewport, &mut shaper));
        assert!(panels.sync_console_closed(&mut shaper));
        assert!(panels.console_draw().vertices.is_empty());
    }

    #[test]
    fn stats_panel_draws_only_while_on_and_clears_when_off() {
        let mut panels = OverlayPanels::new();
        let mut shaper = shaper();
        let viewport = [1280.0, 720.0];
        // Off: zero work, no nodes.
        assert!(!panels.sync_stats(viewport, &mut shaper));
        panels.set_stats_mode(OverlayMode::Detailed);
        let sample = sample();
        panels.feed_stats(&sample, 1.0);
        assert!(panels.stats().is_on());
        assert!(!panels.stats().lines().is_empty());
        assert!(panels.sync_stats(viewport, &mut shaper));
        assert!(!panels.stats_draw().vertices.is_empty());
        let rev = panels.revision();
        assert!(!panels.sync_stats(viewport, &mut shaper), "unchanged text cached");
        assert_eq!(panels.revision(), rev);
        // Off again: cleared.
        panels.set_stats_mode(OverlayMode::Off);
        panels.feed_stats(&sample, 1.5);
        assert!(panels.sync_stats(viewport, &mut shaper));
        assert!(panels.stats_draw().vertices.is_empty());
        // Compact and full modes produce their own lines and draw.
        for mode in [OverlayMode::Compact, OverlayMode::Full] {
            panels.set_stats_mode(mode);
            panels.feed_stats(&sample, 2.0);
            assert!(panels.sync_stats(viewport, &mut shaper));
            assert!(!panels.stats().lines().is_empty(), "{mode:?}");
            let text = panels.stats().lines().join(" | ");
            assert!(text.contains("FPS"), "{mode:?}: {text}");
            assert!(!panels.stats_draw().vertices.is_empty(), "{mode:?}");
        }
    }

    #[test]
    fn console_panel_rebuilds_on_font_and_height_cvars_and_draws_log_window() {
        let cvars = crate::cvars_app::new_registry();
        let mut console = ConsoleApp::new(cvars.clone());
        let mut panels = OverlayPanels::new();
        let mut shaper = shaper();
        let viewport = [1280.0, 720.0];
        console.open();
        assert!(panels.sync_console(&console, viewport, &mut shaper));
        assert!(!panels.console_draw().vertices.is_empty());
        assert!(!panels.sync_console(&console, viewport, &mut shaper), "cached");
        // con_font_scale change (no console input event) -> rebuild.
        cvars.lock().unwrap().set("con_font_scale", "2.0").unwrap();
        assert!(panels.sync_console(&console, viewport, &mut shaper));
        assert!(!panels.sync_console(&console, viewport, &mut shaper), "cached");
        // con_height change -> rebuild.
        crate::cvars_app::lock(&cvars).set("con_height", "0.8").unwrap();
        assert!(panels.sync_console(&console, viewport, &mut shaper));
        assert!(!panels.sync_console(&console, viewport, &mut shaper), "cached");
        // Log window (Shift+Backquote): same panel machinery, streamed engine
        // log lines rebuild the draw list.
        crate::console_app::log_capture::clear();
        crate::console_app::log_capture::record(log::Level::Error, "overlay_test", "boom");
        console.open_log();
        assert!(panels.sync_console(&console, viewport, &mut shaper));
        assert!(!panels.console_draw().vertices.is_empty(), "log window draws");
        assert!(!panels.sync_console(&console, viewport, &mut shaper), "cached");
        crate::console_app::log_capture::record(log::Level::Info, "overlay_test", "next");
        assert!(
            panels.sync_console(&console, viewport, &mut shaper),
            "new log line rebuilds the log window"
        );
        // Closed: zero draw, zero work.
        console.close();
        assert!(panels.sync_console(&console, viewport, &mut shaper));
        assert!(panels.console_draw().vertices.is_empty());
        let rev = panels.revision();
        assert!(!panels.sync_console(&console, viewport, &mut shaper));
        assert_eq!(panels.revision(), rev);
        crate::console_app::log_capture::clear();
    }
}
