//! Input events of the platform contract. Adapters translate native events
//! into these POD types; game/app code only sees `InputEvent`.

/// Logical key code (layout-independent for the keys we care about).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Key {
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
    ShiftLeft,
    ShiftRight,
    ControlLeft,
    ControlRight,
    AltLeft,
    AltRight,
    KeyW,
    KeyA,
    KeyS,
    KeyD,
    KeyQ,
    KeyE,
    KeyR,
    KeyF,
    KeyM,
    KeyP,
    Digit(u8),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum MouseButton {
    Left,
    Right,
    Middle,
    Other(u16),
}

/// Events delivered from the platform event loop to the application.
#[derive(Clone, Debug, PartialEq)]
pub enum InputEvent {
    /// User/OS asked to close the window (title bar button, Alt+F4, ...).
    CloseRequested,
    /// Window client area changed size (physical pixels).
    Resized { width: u32, height: u32 },
    /// DPI scale factor changed.
    ScaleFactorChanged { scale_factor: f64 },
    /// Window gained/lost keyboard focus.
    Focused(bool),
    Key { key: Key, pressed: bool, repeat: bool },
    MouseButton { button: MouseButton, pressed: bool },
    MouseMoved { x: f64, y: f64 },
    MouseWheel { delta_y: f64 },
}
