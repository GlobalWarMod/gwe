//! `gwe-platform-winit` — platform adapter built on `winit` 0.30.
//!
//! Implements the `gwe-platform` contract: creates the window on the main
//! thread, translates winit events into `gwe_platform::InputEvent`, and drives
//! `PlatformEvent::RedrawRequested` for continuous rendering.
//!
//! # Input behavior
//!
//! - Keys are mapped from winit's physical `KeyCode` (layout independent), see
//!   [`translate_key_code`] / [`winit_key_code`].
//! - [`InputEvent::MouseDelta`] is produced from `DeviceEvent::MouseMotion`
//!   (raw relative deltas) and only while the window has keyboard focus.
//! - Cursor capture (`Window::set_cursor_capture`) hides the cursor and grabs
//!   it with `CursorGrabMode::Locked`, falling back to `Confined`, and is
//!   limited to the foreground window and released on focus loss.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use gwe_platform::{
    EventHandler, Flow, InputEvent, Key, MouseButton, Platform, PlatformError, PlatformEvent,
    Window, WindowDesc, WindowMode, WindowRef, WHEEL_PIXELS_PER_LINE,
};
use raw_window_handle::{
    DisplayHandle, HandleError, HasDisplayHandle, HasWindowHandle, WindowHandle,
};
use winit::application::ApplicationHandler;
use winit::dpi::PhysicalSize;
use winit::event::{DeviceEvent, DeviceId, ElementState, MouseScrollDelta, WindowEvent};
use winit::event_loop::{ActiveEventLoop, EventLoop};
use winit::keyboard::{KeyCode, ModifiersState, PhysicalKey};
use winit::window::{CursorGrabMode, Fullscreen, WindowAttributes, WindowId};

#[cfg(windows)]
mod windows_cursor;
mod window_state;

use window_state::{WindowAction, WindowState};
/// Stage of the platform run at which creating or keeping the window failed.
///
/// Returned inside [`PlatformError`] and kept on the platform app so a
/// caller can tell a missing window apart from a successful run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WindowStage {
    /// `EventLoop::new` failed.
    EventLoop,
    /// `ActiveEventLoop::create_window` failed in the `Resumed` handler.
    WindowCreate,
    /// `EventLoop::run_app` returned an error.
    RunLoop,
    /// `run_app` returned success without ever creating a window.
    NoWindow,
}

impl WindowStage {
    /// Stable short name used in the error text.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::EventLoop => "event-loop",
            Self::WindowCreate => "window-create",
            Self::RunLoop => "run-loop",
            Self::NoWindow => "no-window",
        }
    }
}

impl std::fmt::Display for WindowStage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// First window initialisation failure recorded inside [`WinitApp`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WindowFailure {
    /// Stage where the creation or run of the window failed.
    pub stage: WindowStage,
    /// Human-readable cause reported by winit / the OS.
    pub message: String,
}

impl std::fmt::Display for WindowFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.stage, self.message)
    }
}

/// Winit-backed platform. Construct and run on the main thread.
pub struct WinitPlatform;

/// Desktop startup keeps one native window and one event loop. While work
/// runs elsewhere, only the close action crosses the loading boundary.
/// Hand-off replays the *current* focus and size, never accumulated keys.
pub struct LoadingWindow {
    events: EventLoop<()>,
    app: WinitApp,
}

fn desktop_loop() -> Result<EventLoop<()>, winit::error::EventLoopError> {
    #[cfg(all(windows, feature = "lifecycle-probe"))]
    {
        use winit::platform::windows::EventLoopBuilderExtWindows;
        return EventLoop::builder().with_any_thread(true).build();
    }
    #[cfg(not(all(windows, feature = "lifecycle-probe")))]
    EventLoop::new()
}

impl LoadingWindow {
    pub fn open(desc: WindowDesc) -> Result<Self, PlatformError> {
        let events = desktop_loop()
            .map_err(|e| PlatformError(format!("{}: {e}", WindowStage::EventLoop)))?;
        let handler: EventHandler = Box::new(|_, event| match event {
            PlatformEvent::Input(InputEvent::CloseRequested) => Flow::Exit,
            _ => Flow::Continue,
        });
        let mut app = WinitApp::new(desc, handler);
        app.loading = true;
        Ok(Self { events, app })
    }

    /// Returns false on an explicit exit, independently of visibility.
    pub fn pump(&mut self, timeout: std::time::Duration) -> Result<bool, PlatformError> {
        use winit::platform::pump_events::{EventLoopExtPumpEvents, PumpStatus};
        let status = self.events.pump_app_events(Some(timeout), &mut self.app);
        if let Some(err) = &self.app.failure {
            return Err(PlatformError(err.to_string()));
        }
        Ok(matches!(status, PumpStatus::Continue))
    }

    pub fn redraws(&self) -> u64 {
        self.app.loading_redraws
    }

    pub fn window(&self) -> Option<WindowRef> {
        self.app.window.as_ref().map(|(_, win)| win.clone())
    }
}

impl Platform for LoadingWindow {
    fn run(mut self: Box<Self>, desc: WindowDesc, mut handler: EventHandler) -> Result<(), PlatformError> {
        let Some(win) = self.window() else {
            return Err(PlatformError("no-window: lost startup window".to_owned()));
        };
        self.app.desc = desc;
        self.app.loading = false;
        win.set_title(&self.app.desc.title);
        let (width, height) = win.inner_size();
        // The loading handler may already have consumed a monitor change.
        let scale_factor = self.app.window.as_ref().unwrap().0.window.scale_factor();
        for event in [
            PlatformEvent::Resumed(win.clone()),
            PlatformEvent::Input(InputEvent::ScaleFactorChanged { scale_factor }),
            PlatformEvent::Input(InputEvent::Focused(self.app.focused)),
            PlatformEvent::Input(InputEvent::Resized { width, height }),
        ] {
            if handler(&win, event) == Flow::Exit {
                return Ok(());
            }
        }
        self.app.handler = handler;
        win.request_redraw();
        // Keep pumping the same loop. Calling run_app after pump_app_events
        // would restart native lifecycle handling on some platforms.
        loop {
            use winit::platform::pump_events::{EventLoopExtPumpEvents, PumpStatus};
            if let PumpStatus::Exit(code) = self.events.pump_app_events(None, &mut self.app) {
                let result = if code == 0 { Ok(()) } else { Err(format!("exit code {code}")) };
                return self.app.finish(result).map_err(PlatformError);
            }
        }
    }
}

impl Platform for WinitPlatform {
    fn run(self: Box<Self>, desc: WindowDesc, handler: EventHandler) -> Result<(), PlatformError> {
        let event_loop = desktop_loop()
            .map_err(|e| PlatformError(format!("{}: {e}", WindowStage::EventLoop)))?;
        let mut app = WinitApp::new(desc, handler);
        let run_result = event_loop.run_app(&mut app).map_err(|e| e.to_string());
        app.finish(run_result).map_err(PlatformError)
    }
}

/// Translates a winit physical key code into the platform [`Key`].
///
/// Layout independent: winit identifies physical keys (position on the
/// keyboard), not the produced character. Keys outside the contract map to
/// [`Key::Unknown`] (F13-F35, media/browser/launch keys, `Fn`/`FnLock`,
/// `Help`, `Convert`/`KanaMode`, keypad extension keys, `Meta`/`Hyper`,
/// editing keys and other legacy/IME keys).
pub fn translate_key_code(code: KeyCode) -> Key {
    use KeyCode as W;
    match code {
        W::Escape => Key::Escape,
        W::Enter => Key::Enter,
        W::Tab => Key::Tab,
        W::Backspace => Key::Backspace,
        W::Space => Key::Space,
        W::ArrowLeft => Key::ArrowLeft,
        W::ArrowRight => Key::ArrowRight,
        W::ArrowUp => Key::ArrowUp,
        W::ArrowDown => Key::ArrowDown,
        W::Insert => Key::Insert,
        W::Delete => Key::Delete,
        W::Home => Key::Home,
        W::End => Key::End,
        W::PageUp => Key::PageUp,
        W::PageDown => Key::PageDown,
        W::CapsLock => Key::CapsLock,
        W::NumLock => Key::NumLock,
        W::ScrollLock => Key::ScrollLock,
        W::PrintScreen => Key::PrintScreen,
        W::Pause => Key::Pause,
        W::ContextMenu => Key::ContextMenu,
        W::ShiftLeft => Key::ShiftLeft,
        W::ShiftRight => Key::ShiftRight,
        W::ControlLeft => Key::ControlLeft,
        W::ControlRight => Key::ControlRight,
        W::AltLeft => Key::AltLeft,
        W::AltRight => Key::AltRight,
        W::SuperLeft => Key::SuperLeft,
        W::SuperRight => Key::SuperRight,
        W::F1 => Key::F1,
        W::F2 => Key::F2,
        W::F3 => Key::F3,
        W::F4 => Key::F4,
        W::F5 => Key::F5,
        W::F6 => Key::F6,
        W::F7 => Key::F7,
        W::F8 => Key::F8,
        W::F9 => Key::F9,
        W::F10 => Key::F10,
        W::F11 => Key::F11,
        W::F12 => Key::F12,
        W::KeyA => Key::KeyA,
        W::KeyB => Key::KeyB,
        W::KeyC => Key::KeyC,
        W::KeyD => Key::KeyD,
        W::KeyE => Key::KeyE,
        W::KeyF => Key::KeyF,
        W::KeyG => Key::KeyG,
        W::KeyH => Key::KeyH,
        W::KeyI => Key::KeyI,
        W::KeyJ => Key::KeyJ,
        W::KeyK => Key::KeyK,
        W::KeyL => Key::KeyL,
        W::KeyM => Key::KeyM,
        W::KeyN => Key::KeyN,
        W::KeyO => Key::KeyO,
        W::KeyP => Key::KeyP,
        W::KeyQ => Key::KeyQ,
        W::KeyR => Key::KeyR,
        W::KeyS => Key::KeyS,
        W::KeyT => Key::KeyT,
        W::KeyU => Key::KeyU,
        W::KeyV => Key::KeyV,
        W::KeyW => Key::KeyW,
        W::KeyX => Key::KeyX,
        W::KeyY => Key::KeyY,
        W::KeyZ => Key::KeyZ,
        W::Digit0 => Key::Digit(0),
        W::Digit1 => Key::Digit(1),
        W::Digit2 => Key::Digit(2),
        W::Digit3 => Key::Digit(3),
        W::Digit4 => Key::Digit(4),
        W::Digit5 => Key::Digit(5),
        W::Digit6 => Key::Digit(6),
        W::Digit7 => Key::Digit(7),
        W::Digit8 => Key::Digit(8),
        W::Digit9 => Key::Digit(9),
        W::Minus => Key::Minus,
        W::Equal => Key::Equal,
        W::BracketLeft => Key::BracketLeft,
        W::BracketRight => Key::BracketRight,
        W::Backslash => Key::Backslash,
        W::Semicolon => Key::Semicolon,
        W::Quote => Key::Apostrophe,
        W::Comma => Key::Comma,
        W::Period => Key::Period,
        W::Slash => Key::Slash,
        W::Backquote => Key::Backquote,
        W::IntlBackslash => Key::IntlBackslash,
        W::Numpad0 => Key::Numpad0,
        W::Numpad1 => Key::Numpad1,
        W::Numpad2 => Key::Numpad2,
        W::Numpad3 => Key::Numpad3,
        W::Numpad4 => Key::Numpad4,
        W::Numpad5 => Key::Numpad5,
        W::Numpad6 => Key::Numpad6,
        W::Numpad7 => Key::Numpad7,
        W::Numpad8 => Key::Numpad8,
        W::Numpad9 => Key::Numpad9,
        W::NumpadAdd => Key::NumpadAdd,
        W::NumpadSubtract => Key::NumpadSubtract,
        W::NumpadMultiply => Key::NumpadMultiply,
        W::NumpadDivide => Key::NumpadDivide,
        W::NumpadDecimal => Key::NumpadDecimal,
        W::NumpadEnter => Key::NumpadEnter,
        W::NumpadEqual => Key::NumpadEqual,
        W::NumpadComma => Key::NumpadComma,
        // Everything else (F13-F35, media/browser/launch keys, Fn/FnLock,
        // Help, IME/legacy keys, Unidentified, ...) is outside the contract.
        _ => Key::Unknown,
    }
}

/// Translates a winit [`PhysicalKey`] into the platform [`Key`].
pub fn translate_key(physical: PhysicalKey) -> Key {
    match physical {
        PhysicalKey::Code(code) => translate_key_code(code),
        PhysicalKey::Unidentified(_) => Key::Unknown,
    }
}

/// Reverse mapping: the winit physical key code that produces `key`.
///
/// Returns `None` for [`Key::Unknown`] (no single physical key) and for
/// `Key::Digit(n)` with `n > 9`.
pub fn winit_key_code(key: Key) -> Option<KeyCode> {
    use KeyCode as W;
    Some(match key {
        Key::Unknown => return None,
        Key::Escape => W::Escape,
        Key::Enter => W::Enter,
        Key::Tab => W::Tab,
        Key::Backspace => W::Backspace,
        Key::Space => W::Space,
        Key::ArrowLeft => W::ArrowLeft,
        Key::ArrowRight => W::ArrowRight,
        Key::ArrowUp => W::ArrowUp,
        Key::ArrowDown => W::ArrowDown,
        Key::Insert => W::Insert,
        Key::Delete => W::Delete,
        Key::Home => W::Home,
        Key::End => W::End,
        Key::PageUp => W::PageUp,
        Key::PageDown => W::PageDown,
        Key::CapsLock => W::CapsLock,
        Key::NumLock => W::NumLock,
        Key::ScrollLock => W::ScrollLock,
        Key::PrintScreen => W::PrintScreen,
        Key::Pause => W::Pause,
        Key::ContextMenu => W::ContextMenu,
        Key::ShiftLeft => W::ShiftLeft,
        Key::ShiftRight => W::ShiftRight,
        Key::ControlLeft => W::ControlLeft,
        Key::ControlRight => W::ControlRight,
        Key::AltLeft => W::AltLeft,
        Key::AltRight => W::AltRight,
        Key::SuperLeft => W::SuperLeft,
        Key::SuperRight => W::SuperRight,
        Key::F1 => W::F1,
        Key::F2 => W::F2,
        Key::F3 => W::F3,
        Key::F4 => W::F4,
        Key::F5 => W::F5,
        Key::F6 => W::F6,
        Key::F7 => W::F7,
        Key::F8 => W::F8,
        Key::F9 => W::F9,
        Key::F10 => W::F10,
        Key::F11 => W::F11,
        Key::F12 => W::F12,
        Key::KeyA => W::KeyA,
        Key::KeyB => W::KeyB,
        Key::KeyC => W::KeyC,
        Key::KeyD => W::KeyD,
        Key::KeyE => W::KeyE,
        Key::KeyF => W::KeyF,
        Key::KeyG => W::KeyG,
        Key::KeyH => W::KeyH,
        Key::KeyI => W::KeyI,
        Key::KeyJ => W::KeyJ,
        Key::KeyK => W::KeyK,
        Key::KeyL => W::KeyL,
        Key::KeyM => W::KeyM,
        Key::KeyN => W::KeyN,
        Key::KeyO => W::KeyO,
        Key::KeyP => W::KeyP,
        Key::KeyQ => W::KeyQ,
        Key::KeyR => W::KeyR,
        Key::KeyS => W::KeyS,
        Key::KeyT => W::KeyT,
        Key::KeyU => W::KeyU,
        Key::KeyV => W::KeyV,
        Key::KeyW => W::KeyW,
        Key::KeyX => W::KeyX,
        Key::KeyY => W::KeyY,
        Key::KeyZ => W::KeyZ,
        Key::Digit(0) => W::Digit0,
        Key::Digit(1) => W::Digit1,
        Key::Digit(2) => W::Digit2,
        Key::Digit(3) => W::Digit3,
        Key::Digit(4) => W::Digit4,
        Key::Digit(5) => W::Digit5,
        Key::Digit(6) => W::Digit6,
        Key::Digit(7) => W::Digit7,
        Key::Digit(8) => W::Digit8,
        Key::Digit(9) => W::Digit9,
        Key::Digit(_) => return None,
        Key::Minus => W::Minus,
        Key::Equal => W::Equal,
        Key::BracketLeft => W::BracketLeft,
        Key::BracketRight => W::BracketRight,
        Key::Backslash => W::Backslash,
        Key::Semicolon => W::Semicolon,
        Key::Apostrophe => W::Quote,
        Key::Comma => W::Comma,
        Key::Period => W::Period,
        Key::Slash => W::Slash,
        Key::Backquote => W::Backquote,
        Key::IntlBackslash => W::IntlBackslash,
        Key::Numpad0 => W::Numpad0,
        Key::Numpad1 => W::Numpad1,
        Key::Numpad2 => W::Numpad2,
        Key::Numpad3 => W::Numpad3,
        Key::Numpad4 => W::Numpad4,
        Key::Numpad5 => W::Numpad5,
        Key::Numpad6 => W::Numpad6,
        Key::Numpad7 => W::Numpad7,
        Key::Numpad8 => W::Numpad8,
        Key::Numpad9 => W::Numpad9,
        Key::NumpadAdd => W::NumpadAdd,
        Key::NumpadSubtract => W::NumpadSubtract,
        Key::NumpadMultiply => W::NumpadMultiply,
        Key::NumpadDivide => W::NumpadDivide,
        Key::NumpadDecimal => W::NumpadDecimal,
        Key::NumpadEnter => W::NumpadEnter,
        Key::NumpadEqual => W::NumpadEqual,
        Key::NumpadComma => W::NumpadComma,
    })
}

/// Translates a winit mouse button into the platform [`MouseButton`].
pub fn translate_mouse_button(button: winit::event::MouseButton) -> MouseButton {
    match button {
        winit::event::MouseButton::Left => MouseButton::Left,
        winit::event::MouseButton::Right => MouseButton::Right,
        winit::event::MouseButton::Middle => MouseButton::Middle,
        winit::event::MouseButton::Back => MouseButton::Back,
        winit::event::MouseButton::Forward => MouseButton::Forward,
        winit::event::MouseButton::Other(n) => MouseButton::Other(n),
    }
}

/// Translates a winit modifier state into the booleans of
/// `InputEvent::ModifiersChanged` (`shift`, `ctrl`, `alt`, `super_key`).
pub fn translate_modifiers(state: ModifiersState) -> (bool, bool, bool, bool) {
    (
        state.shift_key(),
        state.control_key(),
        state.alt_key(),
        state.super_key(),
    )
}

/// Normalizes a winit scroll delta to wheel "lines" (`InputEvent::MouseWheel`
/// units): line deltas pass through, pixel deltas are divided by
/// [`WHEEL_PIXELS_PER_LINE`].
pub fn translate_wheel_delta(delta: MouseScrollDelta) -> f64 {
    match delta {
        MouseScrollDelta::LineDelta(_, y) => y as f64,
        MouseScrollDelta::PixelDelta(pos) => pos.y / WHEEL_PIXELS_PER_LINE,
    }
}

struct WinitWindow {
    window: Arc<winit::window::Window>,
    close_requested: AtomicBool,
    cursor_captured: AtomicBool,
    #[cfg(windows)]
    cursor_clip: windows_cursor::CursorClip,
    /// Latest hidden state from [`WindowState`] (occluded, minimized or
    /// zero-sized client area); exposed through `Window::is_occluded`.
    hidden: AtomicBool,
    retry_at: Mutex<Option<std::time::Instant>>,
    /// Events emitted from `&self` methods (`set_cursor_capture`) that must be
    /// delivered to the app handler on the next event-loop iteration.
    pending_events: Mutex<Vec<InputEvent>>,
}

impl WinitWindow {
    fn queue_event(&self, event: InputEvent) {
        self.pending_events
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(event);
    }

    fn take_pending_events(&self) -> Vec<InputEvent> {
        std::mem::take(&mut *self.pending_events.lock().unwrap_or_else(|e| e.into_inner()))
    }

    fn can_capture_cursor(&self) -> bool {
        if self.is_close_requested() {
            return false;
        }
        #[cfg(windows)]
        return windows_cursor::can_capture(self.window.as_ref());
        #[cfg(not(windows))]
        {
            self.window.is_visible() != Some(false) && self.window.has_focus()
        }
    }

    fn grab_cursor(&self) -> bool {
        // On startup the native window may still belong to the background
        // even while the app is handling Resumed or a queued focus event.
        if !self.can_capture_cursor() {
            log::debug!("winit: ignored cursor capture without foreground focus");
            return false;
        }
        #[cfg(windows)]
        let previous_clip = windows_cursor::current_clip();
        self.window.set_cursor_visible(false);
        let grabbed = match self.window.set_cursor_grab(CursorGrabMode::Locked) {
            Ok(()) => true,
            Err(locked_err) => match self.window.set_cursor_grab(CursorGrabMode::Confined) {
                Ok(()) => {
                    log::debug!("winit: cursor Locked grab failed ({locked_err}); using Confined");
                    true
                }
                Err(confined_err) => {
                    log::warn!(
                        "winit: cursor grab failed (Locked: {locked_err}, Confined: {confined_err}); capture disabled"
                    );
                    false
                }
            },
        };
        #[cfg(windows)]
        if grabbed {
            self.cursor_clip.remember(previous_clip);
        }

        if grabbed && self.can_capture_cursor() {
            true
        } else {
            // Foreground ownership can change between the check and the OS grab.
            self.ungrab_cursor();
            false
        }
    }

    fn ungrab_cursor(&self) {
        if let Err(e) = self.window.set_cursor_grab(CursorGrabMode::None) {
            log::debug!("winit: releasing cursor grab failed: {e}");
        }
        #[cfg(windows)]
        self.cursor_clip.release();
        self.window.set_cursor_visible(true);
    }

    /// Releases capture if active; returns whether it was active.
    fn release_capture(&self) -> bool {
        if !self.cursor_captured.swap(false, Ordering::SeqCst) {
            return false;
        }
        self.ungrab_cursor();
        true
    }
}

impl Window for WinitWindow {
    fn inner_size(&self) -> (u32, u32) {
        // Actual client size: zero is a real value (minimized / hidden).
        let size = self.window.inner_size();
        (size.width, size.height)
    }

    fn is_occluded(&self) -> bool {
        self.hidden.load(Ordering::SeqCst)
    }

    fn request_redraw(&self) {
        self.window.request_redraw();
    }

    fn request_redraw_after(&self, delay: std::time::Duration) {
        let now = std::time::Instant::now();
        let at = now.checked_add(delay).unwrap_or(now);
        let mut next = self.retry_at.lock().unwrap();
        *next = Some(next.map_or(at, |old| old.min(at)));
    }

    fn request_close(&self) {
        self.close_requested.store(true, Ordering::SeqCst);
    }

    fn is_close_requested(&self) -> bool {
        self.close_requested.load(Ordering::SeqCst)
    }

    fn set_title(&self, title: &str) {
        self.window.set_title(title);
    }

    fn set_cursor_capture(&self, captured: bool) {
        let was = self.cursor_captured.load(Ordering::SeqCst);
        if was == captured {
            return;
        }
        let actual = if captured {
            self.grab_cursor()
        } else {
            self.ungrab_cursor();
            false
        };
        if actual != was {
            self.cursor_captured.store(actual, Ordering::SeqCst);
            log::debug!(
                "winit: cursor capture {} -> {}",
                was,
                actual
            );
            self.queue_event(InputEvent::CursorCaptureChanged { captured: actual });
        }
    }

    fn is_cursor_captured(&self) -> bool {
        self.cursor_captured.load(Ordering::SeqCst)
    }

    fn set_window_mode(&self, mode: WindowMode) {
        match mode {
            WindowMode::Windowed => {
                self.window.set_fullscreen(None);
            }
            WindowMode::Borderless => {
                self.window
                    .set_fullscreen(Some(Fullscreen::Borderless(None)));
            }
            WindowMode::Fullscreen => {
                // Exclusive fullscreen: the monitor video mode matching the
                // current client size (highest refresh), else the mode of the
                // monitor's current resolution, else the largest mode; when
                // the monitor exposes no modes at all -> borderless.
                let current = self
                    .window
                    .current_monitor()
                    .or_else(|| self.window.primary_monitor());
                let mut applied = false;
                if let Some(monitor) = current {
                    let target = self.window.inner_size();
                    let monitor_size = monitor.size();
                    let modes: Vec<winit::monitor::VideoModeHandle> =
                        monitor.video_modes().collect();
                    let pick = modes
                        .iter()
                        .filter(|m| {
                            m.size().width == target.width && m.size().height == target.height
                        })
                        .max_by_key(|m| m.refresh_rate_millihertz())
                        .or_else(|| {
                            modes.iter().find(|m| {
                                m.size().width == monitor_size.width
                                    && m.size().height == monitor_size.height
                            })
                        })
                        .or_else(|| {
                            modes.iter().max_by_key(|m| {
                                (
                                    u64::from(m.size().width) * u64::from(m.size().height),
                                    m.refresh_rate_millihertz(),
                                )
                            })
                        })
                        .cloned();
                    if let Some(video_mode) = pick {
                        self.window
                            .set_fullscreen(Some(Fullscreen::Exclusive(video_mode)));
                        applied = true;
                    }
                }
                if !applied {
                    log::warn!(
                        "winit: no exclusive video mode for {}x{}; using borderless fullscreen",
                        self.window.inner_size().width,
                        self.window.inner_size().height
                    );
                    self.window
                        .set_fullscreen(Some(Fullscreen::Borderless(None)));
                }
            }
        }
        log::info!("winit: window mode -> {}", mode.as_str());
    }

    fn set_inner_size(&self, width: u32, height: u32) {
        let requested = PhysicalSize::new(width.max(1), height.max(1));
        if let Some(actual) = self.window.request_inner_size(requested) {
            log::info!(
                "winit: inner size requested {}x{} -> actual {}x{}",
                requested.width,
                requested.height,
                actual.width,
                actual.height
            );
        } else {
            log::debug!(
                "winit: inner size request {}x{} applied asynchronously",
                requested.width,
                requested.height
            );
        }
    }
}

impl HasWindowHandle for WinitWindow {
    fn window_handle(&self) -> Result<WindowHandle<'_>, HandleError> {
        self.window.window_handle()
    }
}

impl HasDisplayHandle for WinitWindow {
    fn display_handle(&self) -> Result<DisplayHandle<'_>, HandleError> {
        self.window.display_handle()
    }
}

struct WinitApp {
    loading: bool,
    loading_redraws: u64,
    #[cfg(feature = "lifecycle-probe")]
    probe_frame: Option<u32>,
    desc: WindowDesc,
    handler: EventHandler,
    window: Option<(Arc<WinitWindow>, WindowRef)>,
    /// Coalesces resize / occlusion notifications for the live window
    /// (`plan 88/S1`); `None` while no window exists.
    window_state: Option<WindowState>,
    /// Last reported keyboard focus state; gates `MouseDelta` delivery.
    focused: bool,
    /// Last reported modifier state; suppresses `InputEvent::Text` while
    /// Ctrl (or Alt/Super) is held so shortcuts never type characters.
    modifiers: ModifiersState,
    /// True once `create_window` produced a window and the handler got
    /// `Resumed`; `false` with a clean `run_app` return is not a success.
    window_created: bool,
    /// First recorded window creation failure (stage + cause); never
    /// overwritten so the root cause reaches the caller.
    failure: Option<WindowFailure>,
}

impl WinitApp {
    fn new(desc: WindowDesc, handler: EventHandler) -> Self {
        Self {
            loading: false,
            loading_redraws: 0,
            #[cfg(feature = "lifecycle-probe")]
            probe_frame: std::env::var("GWE_RECREATE_AT").ok().and_then(|v| v.parse().ok()),
            desc,
            handler,
            window: None,
            window_state: None,
            focused: false,
            modifiers: ModifiersState::empty(),
            window_created: false,
            failure: None,
        }
    }

    /// Records the first window failure with its stage; returns `false` when
    /// an earlier failure is already kept.
    fn record_failure(&mut self, stage: WindowStage, message: impl Into<String>) -> bool {
        if self.failure.is_some() {
            return false;
        }
        let failure = WindowFailure {
            stage,
            message: message.into(),
        };
        log::error!("winit: {failure}");
        self.failure = Some(failure);
        true
    }

    /// Turns the event-loop run result into the platform result: a recorded
    /// failure wins over a successful `run_app`, and a run that finished
    /// without ever creating a window is [`WindowStage::NoWindow`], never a
    /// silent success.
    fn finish(&self, run_result: Result<(), String>) -> Result<(), String> {
        if let Some(failure) = &self.failure {
            return Err(failure.to_string());
        }
        if let Err(error) = run_result {
            return Err(format!("{}: {error}", WindowStage::RunLoop));
        }
        if !self.window_created {
            return Err(format!(
                "{}: event loop finished without creating a window",
                WindowStage::NoWindow
            ));
        }
        Ok(())
    }

    fn exit(&self, event_loop: &ActiveEventLoop) {
        event_loop.exit();
    }

    /// Dispatches to the app handler and maps `Flow::Exit` / close requests
    /// onto event-loop exit.
    fn dispatch(
        &mut self,
        event_loop: &ActiveEventLoop,
        event: PlatformEvent,
    ) {
        let Some((win, wref)) = self.window.as_ref() else {
            return;
        };
        let flow = (self.handler)(wref, event);
        if flow == Flow::Exit || win.is_close_requested() {
            win.release_capture();
            self.exit(event_loop);
        }
    }

    /// Delivers events queued by `&self` window methods.
    fn drain_pending(&mut self, event_loop: &ActiveEventLoop) {
        let events = match &self.window {
            Some((win, _)) => win.take_pending_events(),
            None => return,
        };
        for event in events {
            if let InputEvent::CursorCaptureChanged { captured } = &event {
                if !self.window.as_ref().is_some_and(|(win, _)| win.is_cursor_captured() == *captured) {
                    continue;
                }
            }
            self.dispatch(event_loop, PlatformEvent::Input(event));
        }
    }

    /// Mirrors the current hidden state into the window handle flag.
    fn sync_hidden(&self) {
        if let (Some(state), Some((win, _))) = (&self.window_state, &self.window) {
            win.hidden
                .store(state.is_hidden(), Ordering::SeqCst);
        }
    }

    /// Delivers coalesced resize / occlusion actions of [`WindowState`].
    fn flush_window_state(&mut self, event_loop: &ActiveEventLoop) {
        let Some(state) = self.window_state.as_mut() else {
            return;
        };
        let actions = state.flush();
        let hidden = state.is_hidden();
        if let Some((win, _)) = &self.window {
            win.hidden.store(hidden, Ordering::SeqCst);
        }
        for action in actions {
            match action {
                WindowAction::Resized { width, height } => {
                    self.dispatch(
                        event_loop,
                        PlatformEvent::Input(InputEvent::Resized { width, height }),
                    );
                }
                WindowAction::Occluded(occluded) => {
                    self.dispatch(
                        event_loop,
                        PlatformEvent::Input(InputEvent::Occluded(occluded)),
                    );
                }
                WindowAction::PresentReset => {
                    self.dispatch(event_loop, PlatformEvent::Input(InputEvent::PresentReset));
                }
                WindowAction::RequestRedraw => {
                    if let Some((_, wref)) = &self.window {
                        wref.request_redraw();
                    }
                }
            }
        }
    }
}

impl ApplicationHandler for WinitApp {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.window.is_none() {
            let attrs = WindowAttributes::default()
                .with_title(self.desc.title.clone())
                .with_inner_size(PhysicalSize::new(self.desc.width, self.desc.height))
                .with_visible(self.desc.visible)
                .with_resizable(self.desc.resizable);
            match event_loop.create_window(attrs) {
                Ok(window) => {
                    let win = Arc::new(WinitWindow {
                        window: Arc::new(window),
                        close_requested: AtomicBool::new(false),
                        cursor_captured: AtomicBool::new(false),
                        #[cfg(windows)]
                        cursor_clip: windows_cursor::CursorClip::default(),
                        hidden: AtomicBool::new(!self.desc.visible),
                        retry_at: Mutex::new(None),
                        pending_events: Mutex::new(Vec::new()),
                    });
                    let wref: WindowRef = win.clone();
                    self.window = Some((win.clone(), wref.clone()));
                    // Track visibility/occlusion and coalesce resize events
                    // (`plan 88/S1`).
                    let mut ws = WindowState::new(self.desc.width, self.desc.height);
                    if !self.desc.visible {
                        ws.on_occluded(true);
                    }
                    win.hidden.store(ws.is_hidden(), Ordering::SeqCst);
                    self.window_state = Some(ws);
                    log::info!(
                        "winit: window created {}x{} mode {}",
                        self.desc.width,
                        self.desc.height,
                        self.desc.window_mode.as_str()
                    );
                    // Apply the requested presentation mode before the app
                    // configures the surface, so fullscreen already has its
                    // final client size on the first frame.
                    if self.desc.window_mode != WindowMode::Windowed {
                        win.set_window_mode(self.desc.window_mode);
                    }
                    self.window_created = true;
                    self.dispatch(event_loop, PlatformEvent::Resumed(wref));
                    if !event_loop.exiting() {
                        let scale_factor = win.window.scale_factor();
                        self.dispatch(event_loop, PlatformEvent::Input(
                            InputEvent::ScaleFactorChanged { scale_factor },
                        ));
                    }
                }
                Err(err) => {
                    self.record_failure(
                        WindowStage::WindowCreate,
                        format!("create_window failed: {err}"),
                    );
                    self.exit(event_loop);
                }
            }
        }
    }

    fn window_event(
        &mut self,
        event_loop: &ActiveEventLoop,
        window_id: WindowId,
        event: WindowEvent,
    ) {
        // A queued close/focus event from a retired native window does not
        // belong to the replacement, even if both share one game session.
        if self.window.as_ref().is_none_or(|(win, _)| win.window.id() != window_id) {
            return;
        }
        match event {
            WindowEvent::CloseRequested => {
                self.dispatch(event_loop, PlatformEvent::Input(InputEvent::CloseRequested));
            }
            WindowEvent::Resized(size) => {
                // Coalesced: the actual value (zero included) is delivered
                // from `flush_window_state`, once per burst.
                if let Some(state) = self.window_state.as_mut() {
                    state.on_resized(size.width, size.height);
                }
                self.sync_hidden();
            }
            WindowEvent::Occluded(occluded) => {
                if let Some(state) = self.window_state.as_mut() {
                    state.on_occluded(occluded);
                }
                self.sync_hidden();
            }
            WindowEvent::ScaleFactorChanged { scale_factor, .. } => {
                self.dispatch(
                    event_loop,
                    PlatformEvent::Input(InputEvent::ScaleFactorChanged { scale_factor }),
                );
            }
            WindowEvent::Focused(focused) => {
                self.focused = focused;
                let released = !focused
                    && self.window.as_ref().is_some_and(|(win, _)| win.release_capture());
                self.dispatch(event_loop, PlatformEvent::Input(InputEvent::Focused(focused)));
                if released {
                    log::debug!("winit: cursor capture released on focus loss");
                    self.dispatch(
                        event_loop,
                        PlatformEvent::Input(InputEvent::CursorCaptureChanged { captured: false }),
                    );
                }
            }
            WindowEvent::ModifiersChanged(modifiers) => {
                let next = modifiers.state();
                if next != self.modifiers {
                    self.modifiers = next;
                    let (shift, ctrl, alt, super_key) = translate_modifiers(next);
                    self.dispatch(
                        event_loop,
                        PlatformEvent::Input(InputEvent::ModifiersChanged {
                            shift,
                            ctrl,
                            alt,
                            super_key,
                        }),
                    );
                }
            }
            WindowEvent::KeyboardInput { event, .. } => {
                let key = translate_key(event.physical_key);
                let pressed = event.state == ElementState::Pressed;
                self.dispatch(
                    event_loop,
                    PlatformEvent::Input(InputEvent::Key {
                        key,
                        pressed,
                        repeat: event.repeat,
                    }),
                );
                // Layout-dependent text: control characters are dropped and
                // shortcuts (Ctrl / Alt / Super held) never type characters.
                let shortcut = self.modifiers.control_key()
                    || self.modifiers.alt_key()
                    || self.modifiers.super_key();
                // The physical console toggle also emits text on some layouts
                // (e.g. Russian Ё). Suppress only this exact key, including repeats.
                if let Some(text) = translate_text(event.text.as_deref(), pressed && key != Key::Backquote, shortcut) {
                    self.dispatch(event_loop, PlatformEvent::Input(InputEvent::Text(text)));
                }
            }
            WindowEvent::MouseInput { state, button, .. } => {
                let button = translate_mouse_button(button);
                self.dispatch(
                    event_loop,
                    PlatformEvent::Input(InputEvent::MouseButton {
                        button,
                        pressed: state == ElementState::Pressed,
                    }),
                );
            }
            WindowEvent::CursorMoved { position, .. } => {
                self.dispatch(
                    event_loop,
                    PlatformEvent::Input(InputEvent::MouseMoved {
                        x: position.x,
                        y: position.y,
                    }),
                );
            }
            WindowEvent::MouseWheel { delta, .. } => {
                let delta_y = translate_wheel_delta(delta);
                self.dispatch(
                    event_loop,
                    PlatformEvent::Input(InputEvent::MouseWheel { delta_y }),
                );
            }
            WindowEvent::RedrawRequested => {
                // Deliver pending visibility/resize transitions first, and
                // skip the frame entirely while the window is hidden.
                self.flush_window_state(event_loop);
                let hidden = self
                    .window_state
                    .as_ref()
                    .map_or(false, |state| !state.accepts_redraw());
                if !hidden {
                    if self.loading { self.loading_redraws += 1; }
                    self.dispatch(event_loop, PlatformEvent::RedrawRequested);
                    #[cfg(feature = "lifecycle-probe")]
                    if let Some(left) = self.probe_frame.as_mut().filter(|_| !self.loading) {
                        *left = left.saturating_sub(1);
                    }
                }
            }
            _ => {}
        }
    }

    /// Raw relative mouse motion (`DeviceEvent::MouseMotion`) is forwarded as
    /// `InputEvent::MouseDelta` only while the window has keyboard focus.
    fn device_event(
        &mut self,
        event_loop: &ActiveEventLoop,
        _device_id: DeviceId,
        event: DeviceEvent,
    ) {
        if let DeviceEvent::MouseMotion { delta: (dx, dy) } = event {
            if self.focused {
                self.dispatch(
                    event_loop,
                    PlatformEvent::Input(InputEvent::MouseDelta { dx, dy }),
                );
            }
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        #[cfg(feature = "lifecycle-probe")]
        if !self.loading && self.probe_frame == Some(0) && self.window.is_some() && !event_loop.exiting() {
            self.probe_frame = None;
            let old = self.window.as_ref().unwrap().1.clone();
            self.suspended(event_loop);
            (self.handler)(&old, PlatformEvent::Suspended);
            if std::env::var_os("GWE_CLOSE_SUSPENDED").is_some() {
                (self.handler)(&old, PlatformEvent::Input(InputEvent::CloseRequested));
                self.exit(event_loop);
                return;
            }
            drop(old);
            if !event_loop.exiting() {
                self.resumed(event_loop);
            }
        }
        // Recover even when the OS changes foreground ownership before a
        // Focused(false) event is delivered (for example during startup).
        if let Some((win, _)) = &self.window {
            if win.is_cursor_captured() && !win.can_capture_cursor() {
                win.set_cursor_capture(false);
            }
        }
        self.flush_window_state(event_loop);
        self.drain_pending(event_loop);
        if let Some((win, _)) = &self.window {
            let mut next = win.retry_at.lock().unwrap();
            if let Some(at) = *next {
                if at <= std::time::Instant::now() {
                    *next = None;
                    drop(next);
                    event_loop.set_control_flow(winit::event_loop::ControlFlow::Wait);
                    win.window.request_redraw();
                } else {
                    event_loop.set_control_flow(winit::event_loop::ControlFlow::WaitUntil(at));
                }
            }
        }
    }

    fn exiting(&mut self, _event_loop: &ActiveEventLoop) {
        if let Some((win, _)) = &self.window {
            win.release_capture();
        }
    }

    fn suspended(&mut self, event_loop: &ActiveEventLoop) {
        if let Some((win, wref)) = &self.window {
            win.release_capture();
            if (self.handler)(wref, PlatformEvent::Suspended) == Flow::Exit {
                self.exit(event_loop);
            }
        }
        self.window = None;
        self.window_state = None;
        self.focused = false;
        self.modifiers = ModifiersState::empty();
    }
}

/// Filters the text of a key event into an `InputEvent::Text` payload.
///
/// Returns `None` for key releases, when a shortcut modifier (Ctrl / Alt /
/// Super) is held, when the platform reports no text, and when nothing but
/// control characters is produced (`\r`, `\t`, `\u{8}` stay key events).
pub fn translate_text(text: Option<&str>, pressed: bool, shortcut: bool) -> Option<String> {
    if !pressed || shortcut {
        return None;
    }
    let text = text?;
    let filtered: String = text.chars().filter(|ch| !ch.is_control()).collect();
    (!filtered.is_empty()).then_some(filtered)
}

#[cfg(test)]
mod tests {
    use super::*;
    use winit::dpi::PhysicalPosition;

    #[test]
    fn every_contract_key_has_winit_mapping_and_roundtrips() {
        let all = Key::all();
        assert!(all.len() > 100, "expected full key map, got {}", all.len());
        for key in all {
            assert_ne!(key, Key::Unknown);
            let code = winit_key_code(key)
                .unwrap_or_else(|| panic!("no winit KeyCode for {key:?}"));
            assert_eq!(
                translate_key_code(code),
                key,
                "winit code {code:?} does not map back to {key:?}"
            );
            assert_eq!(translate_key(PhysicalKey::Code(code)), key);
        }
    }

    #[test]
    fn all_keys_list_has_no_duplicates() {
        let mut all = Key::all();
        let before = all.len();
        all.sort_by_key(|k| format!("{k:?}"));
        all.dedup();
        assert_eq!(all.len(), before, "Key::all() contains duplicates");
    }

    #[test]
    fn digits_cover_0_to_9_and_out_of_range_is_rejected() {
        let codes = [
            KeyCode::Digit0,
            KeyCode::Digit1,
            KeyCode::Digit2,
            KeyCode::Digit3,
            KeyCode::Digit4,
            KeyCode::Digit5,
            KeyCode::Digit6,
            KeyCode::Digit7,
            KeyCode::Digit8,
            KeyCode::Digit9,
        ];
        for (n, code) in codes.into_iter().enumerate() {
            assert_eq!(translate_key_code(code), Key::Digit(n as u8));
            assert_eq!(winit_key_code(Key::Digit(n as u8)), Some(code));
        }
        assert_eq!(winit_key_code(Key::Digit(10)), None);
        assert_eq!(winit_key_code(Key::Digit(255)), None);
        assert_eq!(winit_key_code(Key::Unknown), None);
    }

    #[test]
    fn unmapped_winit_keys_become_unknown() {
        let unmapped = [
            KeyCode::F13,
            KeyCode::F35,
            KeyCode::MediaPlayPause,
            KeyCode::AudioVolumeUp,
            KeyCode::BrowserBack,
            KeyCode::Fn,
            KeyCode::Help,
            KeyCode::NumpadMemoryAdd,
            KeyCode::Meta,
        ];
        for code in unmapped {
            assert_eq!(translate_key_code(code), Key::Unknown, "code {code:?}");
            assert_eq!(
                translate_key(PhysicalKey::Code(code)),
                Key::Unknown,
                "physical {code:?}"
            );
        }
    }

    #[test]
    fn letters_and_named_keys_map_to_distinct_variants() {
        assert_eq!(translate_key_code(KeyCode::KeyW), Key::KeyW);
        assert_eq!(translate_key_code(KeyCode::KeyZ), Key::KeyZ);
        assert_eq!(translate_key_code(KeyCode::KeyB), Key::KeyB);
        assert_eq!(translate_key_code(KeyCode::Quote), Key::Apostrophe);
        assert_eq!(translate_key_code(KeyCode::SuperLeft), Key::SuperLeft);
        assert_eq!(translate_key_code(KeyCode::SuperRight), Key::SuperRight);
        assert_eq!(translate_key_code(KeyCode::Numpad0), Key::Numpad0);
        assert_eq!(translate_key_code(KeyCode::Numpad9), Key::Numpad9);
        assert_eq!(translate_key_code(KeyCode::NumpadAdd), Key::NumpadAdd);
        assert_eq!(translate_key_code(KeyCode::NumpadEnter), Key::NumpadEnter);
        assert_eq!(translate_key_code(KeyCode::F12), Key::F12);
        assert_eq!(translate_key_code(KeyCode::PrintScreen), Key::PrintScreen);
        assert_ne!(
            translate_key_code(KeyCode::Digit5),
            translate_key_code(KeyCode::Numpad5)
        );
    }

    #[test]
    fn mouse_buttons_convert() {
        use winit::event::MouseButton as W;
        assert_eq!(translate_mouse_button(W::Left), MouseButton::Left);
        assert_eq!(translate_mouse_button(W::Right), MouseButton::Right);
        assert_eq!(translate_mouse_button(W::Middle), MouseButton::Middle);
        assert_eq!(translate_mouse_button(W::Back), MouseButton::Back);
        assert_eq!(translate_mouse_button(W::Forward), MouseButton::Forward);
        assert_eq!(translate_mouse_button(W::Other(7)), MouseButton::Other(7));
        assert_eq!(translate_mouse_button(W::Other(255)), MouseButton::Other(255));
    }

    #[test]
    fn wheel_delta_units_are_lines() {
        assert_eq!(translate_wheel_delta(MouseScrollDelta::LineDelta(0.0, 1.0)), 1.0);
        assert_eq!(translate_wheel_delta(MouseScrollDelta::LineDelta(3.0, -2.5)), -2.5);
        assert_eq!(
            translate_wheel_delta(MouseScrollDelta::PixelDelta(PhysicalPosition::new(0.0, 40.0))),
            1.0
        );
        assert_eq!(
            translate_wheel_delta(MouseScrollDelta::PixelDelta(PhysicalPosition::new(10.0, -20.0))),
            -0.5
        );
        assert_eq!(
            translate_wheel_delta(MouseScrollDelta::PixelDelta(PhysicalPosition::new(0.0, 0.0))),
            0.0
        );
    }

    #[test]
    fn input_event_variants_keep_derives() {
        let a = InputEvent::MouseDelta { dx: 1.5, dy: -2.25 };
        let b = a.clone();
        assert_eq!(a, b);
        let c = InputEvent::CursorCaptureChanged { captured: false };
        assert_ne!(c, InputEvent::CursorCaptureChanged { captured: true });
        let m = InputEvent::ModifiersChanged {
            shift: true,
            ctrl: false,
            alt: false,
            super_key: false,
        };
        assert_eq!(
            m,
            InputEvent::ModifiersChanged {
                shift: true,
                ctrl: false,
                alt: false,
                super_key: false,
            }
        );
        assert_ne!(
            m,
            InputEvent::ModifiersChanged {
                shift: false,
                ctrl: false,
                alt: false,
                super_key: false,
            }
        );
        let _debug = format!("{a:?} {c:?} {m:?}");
    }

    #[test]
    fn modifier_state_maps_to_all_four_flags() {
        assert_eq!(
            translate_modifiers(ModifiersState::empty()),
            (false, false, false, false)
        );
        assert_eq!(
            translate_modifiers(ModifiersState::SHIFT),
            (true, false, false, false)
        );
        assert_eq!(
            translate_modifiers(ModifiersState::CONTROL),
            (false, true, false, false)
        );
        assert_eq!(
            translate_modifiers(ModifiersState::ALT),
            (false, false, true, false)
        );
        assert_eq!(
            translate_modifiers(ModifiersState::SUPER),
            (false, false, false, true)
        );
        assert_eq!(
            translate_modifiers(ModifiersState::SHIFT | ModifiersState::CONTROL),
            (true, true, false, false)
        );
    }

    #[test]
    fn text_events_filter_control_chars_and_shortcuts() {
        assert_eq!(translate_text(Some("a"), true, false), Some("a".to_owned()));
        assert_eq!(translate_text(Some("я"), true, false), Some("я".to_owned()));
        assert_eq!(translate_text(Some(" "), true, false), Some(" ".to_owned()));
        assert_eq!(translate_text(None, true, false), None);
        assert_eq!(translate_text(Some("a"), false, false), None, "release");
        assert_eq!(translate_text(Some("a"), true, true), None, "shortcut held");
        assert_eq!(translate_text(Some("\r"), true, false), None, "Enter is a key");
        assert_eq!(translate_text(Some("\t"), true, false), None, "Tab is a key");
        assert_eq!(
            translate_text(Some("\u{8}"), true, false),
            None,
            "Backspace is a key"
        );
        assert_eq!(
            translate_text(Some("a\u{7}b"), true, false),
            Some("ab".to_owned())
        );
        let text = InputEvent::Text("hi".to_owned());
        assert_eq!(text.clone(), InputEvent::Text("hi".into()));
        assert_ne!(text, InputEvent::Text("ho".into()));
    }

    fn test_window_desc() -> WindowDesc {
        WindowDesc {
            title: "test".to_owned(),
            width: 320,
            height: 200,
            visible: false,
            resizable: false,
            vsync: true,
            window_mode: WindowMode::Windowed,
        }
    }

    fn test_app() -> WinitApp {
        WinitApp::new(
            test_window_desc(),
            Box::new(|_, _| Flow::Continue),
        )
    }

    #[cfg(windows)]
    #[test]
    #[ignore = "requires a Windows desktop"]
    fn a_background_window_does_not_change_the_desktop_clip() {
        use std::{cell::Cell, rc::Rc};
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            GetForegroundWindow, ShowWindow, SW_SHOWNOACTIVATE,
        };
        use winit::platform::windows::EventLoopBuilderExtWindows;

        let mut builder = EventLoop::builder();
        builder.with_any_thread(true);
        let event_loop = builder.build().expect("Windows event loop");
        let result = Rc::new(Cell::new(None));
        let output = result.clone();
        let handler = Box::new(move |window: &WindowRef, event| {
            if let PlatformEvent::Resumed(_) = event {
                let handle = window.window_handle().unwrap();
                let raw_window_handle::RawWindowHandle::Win32(handle) = handle.as_raw() else {
                    return Flow::Exit;
                };
                // SAFETY: this test owns the live HWND and shows it without
                // taking focus from the user's current window.
                let hwnd = handle.hwnd.get() as _;
                unsafe { ShowWindow(hwnd, SW_SHOWNOACTIVATE) };
                let background = unsafe { GetForegroundWindow() != hwnd };
                let before = windows_cursor::current_clip();
                if background {
                    window.set_cursor_capture(true);
                }
                output.set(Some((
                    background,
                    before,
                    windows_cursor::current_clip(),
                    window.is_cursor_captured(),
                )));
                return Flow::Exit;
            }
            Flow::Continue
        });
        let mut app = WinitApp::new(test_window_desc(), handler);
        event_loop.run_app(&mut app).unwrap();
        let (background, before, after, captured) = result.get().expect("background window resumed");
        assert!(background, "the smoke window never needs foreground focus");
        assert!(before.is_some(), "desktop clip is readable");
        assert_eq!(before, after);
        assert!(!captured);
    }

    #[test]
    fn window_failure_keeps_stage_and_first_cause() {
        let mut app = test_app();
        assert_eq!(WindowStage::EventLoop.to_string(), "event-loop");
        assert_eq!(WindowStage::WindowCreate.to_string(), "window-create");
        assert_eq!(WindowStage::RunLoop.to_string(), "run-loop");
        assert_eq!(WindowStage::NoWindow.to_string(), "no-window");

        // A clean run that never created a window is not a success.
        let err = app
            .finish(Ok(()))
            .expect_err("a run without a window must not report success");
        assert!(err.starts_with("no-window: "), "{err}");
        assert!(err.contains("without creating a window"), "{err}");

        // The first failure is kept with its stage; later ones are ignored.
        assert!(app.record_failure(WindowStage::WindowCreate, "create_window failed: boom"));
        assert!(!app.record_failure(WindowStage::RunLoop, "secondary error"));
        let failure = app.failure.as_ref().expect("failure recorded");
        assert_eq!(failure.stage, WindowStage::WindowCreate);
        assert!(failure.message.contains("boom"), "{:?}", failure.message);

        // The recorded failure wins over a clean `run_app` result and names
        // its stage.
        let err = app.finish(Ok(())).expect_err("recorded failure is returned");
        assert!(err.starts_with("window-create: "), "{err}");
        assert!(err.contains("boom"), "{err}");

        // A loop error without a recorded window failure reports `run-loop`.
        let plain = test_app();
        let err = plain
            .finish(Err("event loop closed".to_owned()))
            .expect_err("run_app error is not a success");
        assert_eq!(err, "run-loop: event loop closed");

        // A created window plus clean run is the only success.
        let mut ok = test_app();
        ok.window_created = true;
        assert_eq!(ok.finish(Ok(())), Ok(()));
        assert!(ok.failure.is_none());
    }
}
