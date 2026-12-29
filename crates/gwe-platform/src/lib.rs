//! `gwe-platform` — platform **contract**: window, input events, event loop.
//!
//! Adapters (e.g. `gwe-platform-winit`) implement [`Platform`] and provide a
//! [`Window`] that exposes raw window/display handles (`raw-window-handle`) so
//! RHI adapters can create presentation surfaces without knowing about winit.

pub mod input;

use std::fmt;
use std::sync::Arc;

use raw_window_handle::{
    DisplayHandle, HandleError, HasDisplayHandle, HasWindowHandle, WindowHandle,
};

pub use input::{InputEvent, Key, MouseButton, WHEEL_PIXELS_PER_LINE};

/// Window presentation mode (video option `r_window_mode`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum WindowMode {
    /// Normal decorated window (`windowed`).
    #[default]
    Windowed,
    /// Fullscreen window without a title bar / border (`borderless`).
    Borderless,
    /// Exclusive fullscreen at a video mode (`fullscreen`).
    Fullscreen,
}

impl WindowMode {
    /// Parses the cvar / CLI spelling (`windowed|window|bordered`,
    /// `borderless`, `fullscreen|exclusive`); case-insensitive.
    pub fn parse(text: &str) -> Option<Self> {
        match text.trim().to_ascii_lowercase().as_str() {
            "windowed" | "window" | "bordered" => Some(Self::Windowed),
            "borderless" | "fullscreen-windowed" | "windowed-fullscreen" => {
                Some(Self::Borderless)
            }
            "fullscreen" | "exclusive" => Some(Self::Fullscreen),
            _ => None,
        }
    }

    /// Canonical cvar spelling (`windowed|borderless|fullscreen`).
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Windowed => "windowed",
            Self::Borderless => "borderless",
            Self::Fullscreen => "fullscreen",
        }
    }
}

/// Parameters for creating the application window. Sizes are in physical
/// pixels so screenshots are reproducible regardless of DPI scaling.
#[derive(Clone, Debug)]
pub struct WindowDesc {
    pub title: String,
    pub width: u32,
    pub height: u32,
    pub visible: bool,
    pub resizable: bool,
    /// Vertical sync / FIFO present mode.
    pub vsync: bool,
    /// Window presentation mode at creation (`r_window_mode`).
    pub window_mode: WindowMode,
}

impl Default for WindowDesc {
    fn default() -> Self {
        Self {
            title: "GWE".to_string(),
            width: 1280,
            height: 720,
            visible: true,
            resizable: true,
            vsync: true,
            window_mode: WindowMode::Windowed,
        }
    }
}

#[derive(Clone, Debug)]
pub struct PlatformError(pub String);

impl fmt::Display for PlatformError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "platform error: {}", self.0)
    }
}

impl std::error::Error for PlatformError {}

/// Application window handle shared between platform, RHI and app.
///
/// Super-traits guarantee the window can back a GPU presentation surface and
/// be sent/shared across threads (surface acquisition on the render thread).
pub trait Window: HasWindowHandle + HasDisplayHandle + Send + Sync {
    /// Client area size in physical pixels (actual value, may be `(0, 0)`
    /// while the window is minimized or hidden).
    fn inner_size(&self) -> (u32, u32);
    /// Whether the window is currently hidden from the user: occluded by
    /// other windows, minimized, or zero-sized (`plan 88/S1`).
    ///
    /// While `true` the application may skip heavy per-frame preparation;
    /// [`InputEvent::Occluded`] and [`InputEvent::PresentReset`] notify the
    /// transitions. Defaults to `false` for adapters without visibility
    /// reporting.
    fn is_occluded(&self) -> bool {
        false
    }
    fn request_redraw(&self);
    /// Schedule a retry from the event thread without sleeping in the callback.
    fn request_redraw_after(&self, _delay: std::time::Duration) {
        self.request_redraw();
    }
    /// Requests window closure (delivered as `InputEvent::CloseRequested` or
    /// reported by [`Window::is_close_requested`] on the next event-loop poll).
    fn request_close(&self);
    fn is_close_requested(&self) -> bool;
    fn set_title(&self, title: &str);

    /// Requests cursor capture for first-person / free-look input.
    ///
    /// `captured = true` hides the cursor and grabs/locks it to the window
    /// (adapters fall back to a confined grab when locking is unsupported and
    /// log a warning when no grab works); `captured = false` releases the grab
    /// and shows the cursor again.
    ///
    /// An inactive window cannot acquire capture.
    /// Adapters that support capture auto-release it when the window loses
    /// keyboard focus (Alt+Tab, etc.) and report the state change through
    /// [`InputEvent::CursorCaptureChanged`]; the capture is not restored
    /// automatically when focus returns.
    ///
    /// Default implementation is a no-op for adapters without capture support.
    fn set_cursor_capture(&self, _captured: bool) {}

    /// Returns whether the cursor is currently captured (hidden and grabbed).
    ///
    /// Defaults to `false` for adapters without capture support.
    fn is_cursor_captured(&self) -> bool {
        false
    }

    /// Switches the window presentation mode (`r_window_mode`: windowed,
    /// borderless fullscreen, exclusive fullscreen). The adapter picks the
    /// video mode closest to the current client size for exclusive fullscreen
    /// and falls back to borderless when no matching mode exists.
    ///
    /// Default implementation is a no-op for adapters without window-mode
    /// support.
    fn set_window_mode(&self, _mode: WindowMode) {}

    /// Requests a client-area resize in physical pixels (`r_resolution`).
    /// While fullscreen this is a hint only — leave fullscreen first.
    ///
    /// Default implementation is a no-op for adapters that cannot resize.
    fn set_inner_size(&self, _width: u32, _height: u32) {}
}

/// Reference-counted window owned by the adapter and lent to the application.
pub type WindowRef = Arc<dyn Window>;

/// Cloneable owning wrapper that can be handed to an RHI adapter to create a
/// `Surface<'static>`; keeps the underlying window alive.
#[derive(Clone)]
pub struct SharedWindow(WindowRef);

impl SharedWindow {
    pub fn new(window: WindowRef) -> Self {
        Self(window)
    }

    pub fn window(&self) -> &WindowRef {
        &self.0
    }

    pub fn inner_size(&self) -> (u32, u32) {
        self.0.inner_size()
    }

    pub fn request_redraw(&self) {
        self.0.request_redraw();
    }

    pub fn request_redraw_after(&self, delay: std::time::Duration) {
        self.0.request_redraw_after(delay);
    }

    pub fn is_occluded(&self) -> bool {
        self.0.is_occluded()
    }

    pub fn request_close(&self) {
        self.0.request_close();
    }

    pub fn set_cursor_capture(&self, captured: bool) {
        self.0.set_cursor_capture(captured);
    }

    pub fn is_cursor_captured(&self) -> bool {
        self.0.is_cursor_captured()
    }

    pub fn set_window_mode(&self, mode: WindowMode) {
        self.0.set_window_mode(mode);
    }

    pub fn set_inner_size(&self, width: u32, height: u32) {
        self.0.set_inner_size(width, height);
    }
}

impl HasWindowHandle for SharedWindow {
    fn window_handle(&self) -> Result<WindowHandle<'_>, HandleError> {
        self.0.window_handle()
    }
}

impl HasDisplayHandle for SharedWindow {
    fn display_handle(&self) -> Result<DisplayHandle<'_>, HandleError> {
        self.0.display_handle()
    }
}

impl fmt::Debug for SharedWindow {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "SharedWindow({:?})", self.0.inner_size())
    }
}

/// Lifecycle / frame notification delivered by [`Platform::run`].
pub enum PlatformEvent {
    /// Window is ready: RHI surface/device/renderer should be created.
    Resumed(WindowRef),
    /// Window/input event translated to a platform `InputEvent`.
    Input(InputEvent),
    /// Time to render a frame into the window.
    RedrawRequested,
    /// Window temporarily suspended (mobile/minimized); release resources.
    Suspended,
}

/// What the handler asks the event loop to do next.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Flow {
    Continue,
    Exit,
}

/// Application callback invoked by the platform event loop.
pub type EventHandler = Box<dyn FnMut(&WindowRef, PlatformEvent) -> Flow + 'static>;

/// Event-loop contract.
pub trait Platform {
    /// Runs the platform event loop on the calling (main) thread until the
    /// handler returns [`Flow::Exit`].
    fn run(self: Box<Self>, desc: WindowDesc, handler: EventHandler) -> Result<(), PlatformError>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn window_mode_parses_aliases_and_roundtrips() {
        assert_eq!(WindowMode::parse(" windowed "), Some(WindowMode::Windowed));
        assert_eq!(WindowMode::parse("WINDOW"), Some(WindowMode::Windowed));
        assert_eq!(WindowMode::parse("bordered"), Some(WindowMode::Windowed));
        assert_eq!(WindowMode::parse("borderless"), Some(WindowMode::Borderless));
        assert_eq!(
            WindowMode::parse("windowed-fullscreen"),
            Some(WindowMode::Borderless)
        );
        assert_eq!(WindowMode::parse("Fullscreen"), Some(WindowMode::Fullscreen));
        assert_eq!(WindowMode::parse("exclusive"), Some(WindowMode::Fullscreen));
        assert_eq!(WindowMode::parse("maximized"), None);
        assert_eq!(WindowMode::parse(""), None);
        for mode in [
            WindowMode::Windowed,
            WindowMode::Borderless,
            WindowMode::Fullscreen,
        ] {
            assert_eq!(WindowMode::parse(mode.as_str()), Some(mode));
        }
        assert_eq!(WindowMode::default(), WindowMode::Windowed);
        assert_eq!(WindowDesc::default().window_mode, WindowMode::Windowed);
    }
}
