//! Input events of the platform contract. Adapters translate native events
//! into these POD types; game/app code only sees `InputEvent`.
//!
//! # Key codes
//!
//! [`Key`] is a *physical* key map (keyboard position, not the produced
//! character), so bindings such as WASD work on any layout. Adapters derive it
//! from the platform's physical key code (winit `KeyCode`), never from Win32
//! virtual-key codes or the active layout.
//!
//! Top-row digits are represented by [`Key::Digit`]`(0..=9)` (kept from the
//! original contract; `Digit(0)` is the `0`/`)` key, `Digit(1)` is `1`/`!`,
//! ...), keypad digits have dedicated [`Key::Numpad0`]..[`Key::Numpad9`]
//! variants so game bindings can tell them apart.

/// Conversion factor used to normalize high-resolution wheel deltas
/// (`PixelDelta`) into "lines" (wheel notches) for [`InputEvent::MouseWheel`].
///
/// Touchpads and precision wheels report pixel deltas; adapters divide those
/// by this constant so `1.0` is always roughly one notch of a typical wheel.
pub const WHEEL_PIXELS_PER_LINE: f64 = 40.0;

/// Logical key code (layout-independent physical key).
///
/// Every variant except [`Key::Unknown`] corresponds to a physical key that
/// adapters map from the platform key code; unmapped platform keys (media
/// keys, F13-F35, vendor keys, ...) are reported as [`Key::Unknown`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Key {
    /// Platform key that has no mapping in this contract.
    Unknown,
    Escape,
    Enter,
    Tab,
    Backspace,
    Space,
    ArrowLeft,
    ArrowRight,
    ArrowUp,
    ArrowDown,
    Insert,
    Delete,
    Home,
    End,
    PageUp,
    PageDown,
    CapsLock,
    NumLock,
    ScrollLock,
    PrintScreen,
    Pause,
    ContextMenu,
    ShiftLeft,
    ShiftRight,
    ControlLeft,
    ControlRight,
    AltLeft,
    AltRight,
    SuperLeft,
    SuperRight,
    F1,
    F2,
    F3,
    F4,
    F5,
    F6,
    F7,
    F8,
    F9,
    F10,
    F11,
    F12,
    // Letters A-Z (physical positions, US-layout names).
    KeyA,
    KeyB,
    KeyC,
    KeyD,
    KeyE,
    KeyF,
    KeyG,
    KeyH,
    KeyI,
    KeyJ,
    KeyK,
    KeyL,
    KeyM,
    KeyN,
    KeyO,
    KeyP,
    KeyQ,
    KeyR,
    KeyS,
    KeyT,
    KeyU,
    KeyV,
    KeyW,
    KeyX,
    KeyY,
    KeyZ,
    /// Top-row digit key: `Digit(0)`..=`Digit(9)` (`0`..`9` on a US layout).
    /// Values above `9` are never produced by adapters.
    Digit(u8),
    Minus,
    Equal,
    BracketLeft,
    BracketRight,
    Backslash,
    Semicolon,
    /// The `'` / `"` key (winit `Quote`).
    Apostrophe,
    Comma,
    Period,
    Slash,
    Backquote,
    /// The extra ISO key between `ShiftLeft` and `KeyZ` (`<`/`>` on ISO).
    IntlBackslash,
    // Numeric keypad.
    Numpad0,
    Numpad1,
    Numpad2,
    Numpad3,
    Numpad4,
    Numpad5,
    Numpad6,
    Numpad7,
    Numpad8,
    Numpad9,
    NumpadAdd,
    NumpadSubtract,
    NumpadMultiply,
    NumpadDivide,
    NumpadDecimal,
    NumpadEnter,
    NumpadEqual,
    NumpadComma,
}

impl Key {
    /// All key variants defined by the contract except [`Key::Unknown`],
    /// including `Digit(0..=9)`.
    ///
    /// Intended for adapter completeness tests and for key-binding UIs; the
    /// list is a snapshot of every named variant of this enum.
    pub fn all() -> Vec<Key> {
        let mut keys = vec![
            Key::Escape,
            Key::Enter,
            Key::Tab,
            Key::Backspace,
            Key::Space,
            Key::ArrowLeft,
            Key::ArrowRight,
            Key::ArrowUp,
            Key::ArrowDown,
            Key::Insert,
            Key::Delete,
            Key::Home,
            Key::End,
            Key::PageUp,
            Key::PageDown,
            Key::CapsLock,
            Key::NumLock,
            Key::ScrollLock,
            Key::PrintScreen,
            Key::Pause,
            Key::ContextMenu,
            Key::ShiftLeft,
            Key::ShiftRight,
            Key::ControlLeft,
            Key::ControlRight,
            Key::AltLeft,
            Key::AltRight,
            Key::SuperLeft,
            Key::SuperRight,
            Key::F1,
            Key::F2,
            Key::F3,
            Key::F4,
            Key::F5,
            Key::F6,
            Key::F7,
            Key::F8,
            Key::F9,
            Key::F10,
            Key::F11,
            Key::F12,
            Key::KeyA,
            Key::KeyB,
            Key::KeyC,
            Key::KeyD,
            Key::KeyE,
            Key::KeyF,
            Key::KeyG,
            Key::KeyH,
            Key::KeyI,
            Key::KeyJ,
            Key::KeyK,
            Key::KeyL,
            Key::KeyM,
            Key::KeyN,
            Key::KeyO,
            Key::KeyP,
            Key::KeyQ,
            Key::KeyR,
            Key::KeyS,
            Key::KeyT,
            Key::KeyU,
            Key::KeyV,
            Key::KeyW,
            Key::KeyX,
            Key::KeyY,
            Key::KeyZ,
            Key::Minus,
            Key::Equal,
            Key::BracketLeft,
            Key::BracketRight,
            Key::Backslash,
            Key::Semicolon,
            Key::Apostrophe,
            Key::Comma,
            Key::Period,
            Key::Slash,
            Key::Backquote,
            Key::IntlBackslash,
            Key::Numpad0,
            Key::Numpad1,
            Key::Numpad2,
            Key::Numpad3,
            Key::Numpad4,
            Key::Numpad5,
            Key::Numpad6,
            Key::Numpad7,
            Key::Numpad8,
            Key::Numpad9,
            Key::NumpadAdd,
            Key::NumpadSubtract,
            Key::NumpadMultiply,
            Key::NumpadDivide,
            Key::NumpadDecimal,
            Key::NumpadEnter,
            Key::NumpadEqual,
            Key::NumpadComma,
        ];
        for d in 0..=9u8 {
            keys.push(Key::Digit(d));
        }
        keys
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum MouseButton {
    Left,
    Right,
    Middle,
    /// Side button 4 (X1, "Back").
    Back,
    /// Side button 5 (X2, "Forward").
    Forward,
    /// Any other button: raw button index as reported by the OS/adapter.
    Other(u16),
}

/// Events delivered from the platform event loop to the application.
#[derive(Clone, Debug, PartialEq)]
pub enum InputEvent {
    /// User/OS asked to close the window (title bar button, Alt+F4, ...).
    CloseRequested,
    /// Window client area changed size (physical pixels, actual value).
    ///
    /// Zero is a real value: `{ width: 0, height: 0 }` means the client area
    /// is currently empty (minimized / hidden). Adapters coalesce bursts of
    /// resize notifications and deliver the last value once, so a resize
    /// drag produces a single event with the final size.
    Resized { width: u32, height: u32 },
    /// Window visibility changed (`plan 88/S1`).
    ///
    /// `true` means the window is occluded, minimized or has an empty client
    /// area: the application may skip heavy per-frame preparation and should
    /// not expect presenting a frame. `false` means the window is visible
    /// again; the adapter follows it with [`InputEvent::PresentReset`] and
    /// requests a fresh redraw.
    Occluded(bool),
    /// Emitted once on the hidden -> visible transition (`plan 88/S1`).
    ///
    /// The present clock and any stale frame history (pacing deadline,
    /// frame-interval statistics, interpolation state) must be reset before
    /// the first new frame is presented, so the wake-up hitch is not counted
    /// as a frame interval.
    PresentReset,
    /// DPI scale factor changed.
    ScaleFactorChanged { scale_factor: f64 },
    /// Window gained/lost keyboard focus.
    ///
    /// On focus loss the adapter releases an active cursor capture *before*
    /// this event is delivered and then emits
    /// [`InputEvent::CursorCaptureChanged`] `{ captured: false }`. The
    /// capture is not restored when focus returns; the application must call
    /// `Window::set_cursor_capture(true)` again (typically on Enter/click).
    Focused(bool),
    /// Key pressed/released. `key` is a layout-independent physical key;
    /// `repeat` is `true` for auto-repeat presses (`pressed == true`).
    Key { key: Key, pressed: bool, repeat: bool },
    /// Modifier key state changed (Shift / Ctrl / Alt / Super). Emitted by
    /// adapters that track the OS modifier state (winit
    /// `WindowEvent::ModifiersChanged`), always *before* the key press that
    /// follows the change, so listeners can e.g. tell Shift+Backquote from a
    /// plain Backquote. Purely additive: listeners that do not care ignore
    /// it, and it is never required for key bindings (which use [`Key`]).
    ModifiersChanged {
        shift: bool,
        ctrl: bool,
        alt: bool,
        super_key: bool,
    },
    MouseButton { button: MouseButton, pressed: bool },
    /// Text produced by the key press, in the active keyboard layout
    /// (layout-dependent characters, e.g. `"a"`, `"я"`, `" "`).
    ///
    /// Emitted after the corresponding [`InputEvent::Key`] press, only for
    /// non-control characters and never while a modifier such as Ctrl is
    /// held (Enter / Tab / Backspace stay key events). Text consoles and
    /// future chat input consume this event instead of mapping physical
    /// keys back to characters.
    Text(String),
    /// Absolute cursor position in the window client area, in physical
    /// pixels (origin = client area top-left).
    ///
    /// Always delivered while the cursor moves over the window; in game mode
    /// (captured cursor) prefer [`InputEvent::MouseDelta`].
    MouseMoved { x: f64, y: f64 },
    /// Raw relative mouse motion since the previous event, in raw device
    /// units (not pixels and not scaled by DPI; OS pointer acceleration and
    /// cursor position are not involved).
    ///
    /// Delivered only while the window has keyboard focus. It does **not**
    /// require cursor capture: on Windows raw mouse motion is delivered while
    /// the window is focused even without a grab, so in game mode consume
    /// `MouseDelta` and ignore `MouseMoved` (and vice versa in menus) to avoid
    /// applying the same motion twice. On platforms where raw motion requires
    /// a grab (e.g. Wayland) deltas may be absent or zero without capture.
    MouseDelta { dx: f64, dy: f64 },
    /// Mouse wheel / trackpad scroll along Y, normalized to wheel "lines"
    /// (notches): one notch of a typical mouse wheel is `1.0`, positive when
    /// the content scrolls down (wheel scrolled towards the user), matching
    /// winit's convention.
    ///
    /// High-resolution devices report fractional values; pixel deltas from
    /// touchpads/precision wheels are converted to lines by dividing by
    /// [`WHEEL_PIXELS_PER_LINE`].
    MouseWheel { delta_y: f64 },
    /// Cursor capture state changed: either applied/removed by a
    /// `Window::set_cursor_capture` request or auto-released by the adapter
    /// on focus loss. `captured == true` means the cursor is hidden and
    /// grabbed/locked to the window.
    CursorCaptureChanged { captured: bool },
}
