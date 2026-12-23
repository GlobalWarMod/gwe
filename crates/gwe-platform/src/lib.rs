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
    /// Client area size in physical pixels.
    fn inner_size(&self) -> (u32, u32);
    /// Schedules a redraw/frame event.
    fn request_redraw(&self);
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

    pub fn request_close(&self) {
        self.0.request_close();
    }

    pub fn set_cursor_capture(&self, captured: bool) {
        self.0.set_cursor_capture(captured);
    }

    pub fn is_cursor_captured(&self) -> bool {
        self.0.is_cursor_captured()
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
