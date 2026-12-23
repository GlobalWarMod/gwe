//! `gwe-platform-winit` — platform adapter built on `winit` 0.30.
//!
//! Implements the `gwe-platform` contract: creates the window on the main
//! thread, translates winit events into `gwe_platform::InputEvent`, and drives
//! `PlatformEvent::RedrawRequested` for continuous rendering.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use gwe_platform::{
    EventHandler, Flow, InputEvent, Key, MouseButton, Platform, PlatformError, PlatformEvent,
    Window, WindowDesc, WindowRef,
};
use raw_window_handle::{
    DisplayHandle, HandleError, HasDisplayHandle, HasWindowHandle, WindowHandle,
};
use winit::application::ApplicationHandler;
use winit::dpi::PhysicalSize;
use winit::event::{ElementState, MouseScrollDelta, WindowEvent};
use winit::event_loop::{ActiveEventLoop, EventLoop};
use winit::keyboard::{KeyCode, PhysicalKey};
use winit::window::{WindowAttributes, WindowId};

/// Winit-backed platform. Construct and run on the main thread.
pub struct WinitPlatform;

impl Platform for WinitPlatform {
    fn run(self: Box<Self>, desc: WindowDesc, handler: EventHandler) -> Result<(), PlatformError> {
        let event_loop = EventLoop::new().map_err(|e| PlatformError(format!("event loop: {e}")))?;
        let mut app = WinitApp {
            desc,
            handler,
            window: None,
        };
        event_loop
            .run_app(&mut app)
            .map_err(|e| PlatformError(format!("run_app: {e}")))
    }
}

struct WinitWindow {
    window: Arc<winit::window::Window>,
    close_requested: AtomicBool,
}

impl Window for WinitWindow {
    fn inner_size(&self) -> (u32, u32) {
        let size = self.window.inner_size();
        (size.width.max(1), size.height.max(1))
    }

    fn request_redraw(&self) {
        self.window.request_redraw();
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
    desc: WindowDesc,
    handler: EventHandler,
    window: Option<(Arc<WinitWindow>, WindowRef)>,
}

impl WinitApp {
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
            self.exit(event_loop);
        }
    }

    fn translate_key(physical: PhysicalKey) -> Key {
        let PhysicalKey::Code(code) = physical else {
            return Key::Unknown;
        };
        match code {
            KeyCode::Escape => Key::Escape,
            KeyCode::Enter => Key::Enter,
            KeyCode::Tab => Key::Tab,
            KeyCode::Backspace => Key::Backspace,
            KeyCode::Space => Key::Space,
            KeyCode::ArrowLeft => Key::ArrowLeft,
            KeyCode::ArrowRight => Key::ArrowRight,
            KeyCode::ArrowUp => Key::ArrowUp,
            KeyCode::ArrowDown => Key::ArrowDown,
            KeyCode::ShiftLeft => Key::ShiftLeft,
            KeyCode::ShiftRight => Key::ShiftRight,
            KeyCode::ControlLeft => Key::ControlLeft,
            KeyCode::ControlRight => Key::ControlRight,
            KeyCode::AltLeft => Key::AltLeft,
            KeyCode::AltRight => Key::AltRight,
            KeyCode::KeyW => Key::KeyW,
            KeyCode::KeyA => Key::KeyA,
            KeyCode::KeyS => Key::KeyS,
            KeyCode::KeyD => Key::KeyD,
            KeyCode::KeyQ => Key::KeyQ,
            KeyCode::KeyE => Key::KeyE,
            KeyCode::KeyR => Key::KeyR,
            KeyCode::KeyF => Key::KeyF,
            KeyCode::KeyM => Key::KeyM,
            KeyCode::KeyP => Key::KeyP,
            KeyCode::Digit1 => Key::Digit(1),
            KeyCode::Digit2 => Key::Digit(2),
            KeyCode::Digit3 => Key::Digit(3),
            KeyCode::Digit4 => Key::Digit(4),
            _ => Key::Unknown,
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
                    });
                    let wref: WindowRef = win.clone();
                    self.window = Some((win, wref.clone()));
                    log::info!(
                        "winit: window created {}x{}",
                        self.desc.width,
                        self.desc.height
                    );
                    self.dispatch(event_loop, PlatformEvent::Resumed(wref));
                }
                Err(err) => {
                    log::error!("winit: create_window failed: {err}");
                    self.exit(event_loop);
                }
            }
        }
    }

    fn window_event(
        &mut self,
        event_loop: &ActiveEventLoop,
        _window_id: WindowId,
        event: WindowEvent,
    ) {
        match event {
            WindowEvent::CloseRequested => {
                self.dispatch(event_loop, PlatformEvent::Input(InputEvent::CloseRequested));
            }
            WindowEvent::Resized(size) => {
                self.dispatch(
                    event_loop,
                    PlatformEvent::Input(InputEvent::Resized {
                        width: size.width.max(1),
                        height: size.height.max(1),
                    }),
                );
                if let Some((_, wref)) = &self.window {
                    wref.request_redraw();
                }
            }
            WindowEvent::ScaleFactorChanged { scale_factor, .. } => {
                self.dispatch(
                    event_loop,
                    PlatformEvent::Input(InputEvent::ScaleFactorChanged { scale_factor }),
                );
            }
            WindowEvent::Focused(focused) => {
                self.dispatch(event_loop, PlatformEvent::Input(InputEvent::Focused(focused)));
            }
            WindowEvent::KeyboardInput { event, .. } => {
                let key = Self::translate_key(event.physical_key);
                let pressed = event.state == ElementState::Pressed;
                self.dispatch(
                    event_loop,
                    PlatformEvent::Input(InputEvent::Key {
                        key,
                        pressed,
                        repeat: event.repeat,
                    }),
                );
            }
            WindowEvent::MouseInput { state, button, .. } => {
                let button = match button {
                    winit::event::MouseButton::Left => MouseButton::Left,
                    winit::event::MouseButton::Right => MouseButton::Right,
                    winit::event::MouseButton::Middle => MouseButton::Middle,
                    winit::event::MouseButton::Back => MouseButton::Other(4),
                    winit::event::MouseButton::Forward => MouseButton::Other(5),
                    winit::event::MouseButton::Other(n) => MouseButton::Other(n),
                };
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
                let delta_y = match delta {
                    MouseScrollDelta::LineDelta(_, y) => y as f64,
                    MouseScrollDelta::PixelDelta(pos) => pos.y,
                };
                self.dispatch(
                    event_loop,
                    PlatformEvent::Input(InputEvent::MouseWheel { delta_y }),
                );
            }
            WindowEvent::RedrawRequested => {
                self.dispatch(event_loop, PlatformEvent::RedrawRequested);
            }
            _ => {}
        }
    }

    fn suspended(&mut self, event_loop: &ActiveEventLoop) {
        if let Some((_, wref)) = &self.window {
            let _ = (self.handler)(wref, PlatformEvent::Suspended);
        }
        self.window = None;
        let _ = event_loop;
    }
}
