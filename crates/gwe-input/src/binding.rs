//! Bindable inputs (key / mouse button / wheel), modifier sets and a single
//! [`Binding`], plus the text names used by `controls.ltx` and `--bind`.
//!
//! Canonical names are the `gwe_platform::Key` variant names (`KeyW`,
//! `Space`, `ShiftLeft`, `ArrowUp`, `Digit3`, ...), mouse buttons are
//! `Mouse0`..`Mouse4` (left, right, middle, back, forward; `Mouse5+` for
//! `MouseButton::Other`) and the wheel is `WheelUp` / `WheelDown`. A binding
//! is written `[Shift+][Ctrl+][Alt+]<input>`; short aliases (`W`, `Shift`,
//! `Ctrl`, `Alt`, `MouseLeft`, `Up`, `Esc`, ...) are accepted when parsing.

use std::fmt;

use gwe_platform::{Key, MouseButton};

use crate::error::InputError;

/// A bindable raw input: a physical key, a mouse button or a wheel notch.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum BindingInput {
    Key(Key),
    Mouse(MouseButton),
    WheelUp,
    WheelDown,
}

impl BindingInput {
    /// Canonical name (round-trips through [`BindingInput::parse`]).
    pub fn name(self) -> String {
        match self {
            BindingInput::Key(key) => key_name(key),
            BindingInput::Mouse(button) => mouse_name(button),
            BindingInput::WheelUp => "WheelUp".to_string(),
            BindingInput::WheelDown => "WheelDown".to_string(),
        }
    }

    /// Parses a key, mouse button or wheel name (canonical or alias).
    pub fn parse(text: &str) -> Result<Self, InputError> {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return Err(InputError::UnknownBinding(text.to_string()));
        }
        let lowered: String = trimmed.to_ascii_lowercase();
        match lowered.as_str() {
            "wheelup" | "wheel_up" | "mwheelup" => return Ok(BindingInput::WheelUp),
            "wheeldown" | "wheel_down" | "mwheeldown" => return Ok(BindingInput::WheelDown),
            _ => {}
        }
        if let Some(button) = parse_mouse_name(&lowered) {
            return Ok(BindingInput::Mouse(button));
        }
        if let Some(key) = parse_key_name(trimmed) {
            return Ok(BindingInput::Key(key));
        }
        Err(InputError::UnknownBinding(trimmed.to_string()))
    }
}

impl fmt::Display for BindingInput {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.name())
    }
}

/// Modifier keys a binding requires.
///
/// A binding with modifiers matches only while **all** its modifiers are
/// held; extra held modifiers are allowed unless a more specific binding on
/// the same input takes precedence (see [`crate::BindingMap::actions_for`]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Modifiers {
    pub shift: bool,
    pub ctrl: bool,
    pub alt: bool,
}

impl Modifiers {
    /// No modifiers required.
    pub const NONE: Modifiers = Modifiers {
        shift: false,
        ctrl: false,
        alt: false,
    };

    pub const fn shift() -> Modifiers {
        Modifiers {
            shift: true,
            ctrl: false,
            alt: false,
        }
    }

    /// `true` when every modifier this set requires is held in `held`.
    pub const fn matches(self, held: Modifiers) -> bool {
        (!self.shift || held.shift) && (!self.ctrl || held.ctrl) && (!self.alt || held.alt)
    }

    /// Number of required modifiers (specificity).
    pub const fn count(self) -> u32 {
        self.shift as u32 + self.ctrl as u32 + self.alt as u32
    }

    /// `true` when no modifier is required.
    pub const fn is_empty(self) -> bool {
        !self.shift && !self.ctrl && !self.alt
    }
}

/// One binding: an input plus the modifiers it requires
/// (e.g. `Shift+KeyW` = `{ input: Key(KeyW), modifiers: { shift: true } }`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Binding {
    pub input: BindingInput,
    pub modifiers: Modifiers,
}

impl Binding {
    /// Plain key binding without modifiers.
    pub const fn key(key: Key) -> Binding {
        Binding {
            input: BindingInput::Key(key),
            modifiers: Modifiers::NONE,
        }
    }

    /// Plain mouse button binding without modifiers.
    pub const fn mouse(button: MouseButton) -> Binding {
        Binding {
            input: BindingInput::Mouse(button),
            modifiers: Modifiers::NONE,
        }
    }

    /// Binding of `input` with explicit `modifiers`.
    pub const fn with_modifiers(input: BindingInput, modifiers: Modifiers) -> Binding {
        Binding { input, modifiers }
    }

    /// Parses `[Shift+][Ctrl+][Alt+]<input>` (see the module docs for names).
    pub fn parse(text: &str) -> Result<Binding, InputError> {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return Err(InputError::Parse("empty binding".to_string()));
        }
        let parts: Vec<&str> = trimmed.split('+').map(str::trim).collect();
        if parts.iter().any(|part| part.is_empty()) {
            return Err(InputError::Parse(format!("bad binding '{trimmed}'")));
        }
        let mut modifiers = Modifiers::NONE;
        let (last, prefix) = parts.split_last().expect("non-empty split");
        // A single token is the input itself, so `Shift` alone binds the
        // Shift key and `Shift+KeyW` is W with the Shift modifier.
        for part in prefix {
            match part.to_ascii_lowercase().as_str() {
                "shift" => modifiers.shift = true,
                "ctrl" | "control" => modifiers.ctrl = true,
                "alt" => modifiers.alt = true,
                other => {
                    return Err(InputError::Parse(format!(
                        "unknown modifier '{other}' in binding '{trimmed}'"
                    )))
                }
            }
        }
        let input = BindingInput::parse(last)?;
        Ok(Binding { input, modifiers })
    }
}

impl fmt::Display for Binding {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.modifiers.shift {
            f.write_str("Shift+")?;
        }
        if self.modifiers.ctrl {
            f.write_str("Ctrl+")?;
        }
        if self.modifiers.alt {
            f.write_str("Alt+")?;
        }
        f.write_str(&self.input.name())
    }
}

/// Canonical name of a key (`gwe_platform::Key` variant name; `Digit3` for
/// top-row digits).
pub fn key_name(key: Key) -> String {
    match key {
        Key::Digit(d) => format!("Digit{d}"),
        other => simple_key_name(other).unwrap_or("Unknown").to_string(),
    }
}

fn simple_key_name(key: Key) -> Option<&'static str> {
    Some(match key {
        Key::Unknown => "Unknown",
        Key::Escape => "Escape",
        Key::Enter => "Enter",
        Key::Tab => "Tab",
        Key::Backspace => "Backspace",
        Key::Space => "Space",
        Key::ArrowLeft => "ArrowLeft",
        Key::ArrowRight => "ArrowRight",
        Key::ArrowUp => "ArrowUp",
        Key::ArrowDown => "ArrowDown",
        Key::Insert => "Insert",
        Key::Delete => "Delete",
        Key::Home => "Home",
        Key::End => "End",
        Key::PageUp => "PageUp",
        Key::PageDown => "PageDown",
        Key::CapsLock => "CapsLock",
        Key::NumLock => "NumLock",
        Key::ScrollLock => "ScrollLock",
        Key::PrintScreen => "PrintScreen",
        Key::Pause => "Pause",
        Key::ContextMenu => "ContextMenu",
        Key::ShiftLeft => "ShiftLeft",
        Key::ShiftRight => "ShiftRight",
        Key::ControlLeft => "ControlLeft",
        Key::ControlRight => "ControlRight",
        Key::AltLeft => "AltLeft",
        Key::AltRight => "AltRight",
        Key::SuperLeft => "SuperLeft",
        Key::SuperRight => "SuperRight",
        Key::F1 => "F1",
        Key::F2 => "F2",
        Key::F3 => "F3",
        Key::F4 => "F4",
        Key::F5 => "F5",
        Key::F6 => "F6",
        Key::F7 => "F7",
        Key::F8 => "F8",
        Key::F9 => "F9",
        Key::F10 => "F10",
        Key::F11 => "F11",
        Key::F12 => "F12",
        Key::KeyA => "KeyA",
        Key::KeyB => "KeyB",
        Key::KeyC => "KeyC",
        Key::KeyD => "KeyD",
        Key::KeyE => "KeyE",
        Key::KeyF => "KeyF",
        Key::KeyG => "KeyG",
        Key::KeyH => "KeyH",
        Key::KeyI => "KeyI",
        Key::KeyJ => "KeyJ",
        Key::KeyK => "KeyK",
        Key::KeyL => "KeyL",
        Key::KeyM => "KeyM",
        Key::KeyN => "KeyN",
        Key::KeyO => "KeyO",
        Key::KeyP => "KeyP",
        Key::KeyQ => "KeyQ",
        Key::KeyR => "KeyR",
        Key::KeyS => "KeyS",
        Key::KeyT => "KeyT",
        Key::KeyU => "KeyU",
        Key::KeyV => "KeyV",
        Key::KeyW => "KeyW",
        Key::KeyX => "KeyX",
        Key::KeyY => "KeyY",
        Key::KeyZ => "KeyZ",
        Key::Digit(_) => return None,
        Key::Minus => "Minus",
        Key::Equal => "Equal",
        Key::BracketLeft => "BracketLeft",
        Key::BracketRight => "BracketRight",
        Key::Backslash => "Backslash",
        Key::Semicolon => "Semicolon",
        Key::Apostrophe => "Apostrophe",
        Key::Comma => "Comma",
        Key::Period => "Period",
        Key::Slash => "Slash",
        Key::Backquote => "Backquote",
        Key::IntlBackslash => "IntlBackslash",
        Key::Numpad0 => "Numpad0",
        Key::Numpad1 => "Numpad1",
        Key::Numpad2 => "Numpad2",
        Key::Numpad3 => "Numpad3",
        Key::Numpad4 => "Numpad4",
        Key::Numpad5 => "Numpad5",
        Key::Numpad6 => "Numpad6",
        Key::Numpad7 => "Numpad7",
        Key::Numpad8 => "Numpad8",
        Key::Numpad9 => "Numpad9",
        Key::NumpadAdd => "NumpadAdd",
        Key::NumpadSubtract => "NumpadSubtract",
        Key::NumpadMultiply => "NumpadMultiply",
        Key::NumpadDivide => "NumpadDivide",
        Key::NumpadDecimal => "NumpadDecimal",
        Key::NumpadEnter => "NumpadEnter",
        Key::NumpadEqual => "NumpadEqual",
        Key::NumpadComma => "NumpadComma",
    })
}

/// Parses a canonical key name or a short alias (`W`, `Shift`, `Ctrl`, `Alt`,
/// `Up`, `Esc`, `LShift`, ...).
pub fn parse_key_name(text: &str) -> Option<Key> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return None;
    }
    let lowered = trimmed.to_ascii_lowercase();
    if let Some(key) = alias_key(&lowered) {
        return Some(key);
    }
    // Single letter (`W`) or top-row digit (`7`).
    let chars: Vec<char> = trimmed.chars().collect();
    if chars.len() == 1 {
        let c = chars[0];
        if c.is_ascii_digit() {
            return Some(Key::Digit(c as u8 - b'0'));
        }
        if c.is_ascii_alphabetic() {
            let upper = c.to_ascii_uppercase();
            return parse_key_name(&format!("Key{upper}"));
        }
    }
    // Canonical variant names, case-insensitive.
    gwe_platform::Key::all()
        .into_iter()
        .find(|key| key_name(*key).eq_ignore_ascii_case(trimmed))
}

fn alias_key(lowered: &str) -> Option<Key> {
    Some(match lowered {
        "esc" => Key::Escape,
        "return" => Key::Enter,
        "up" => Key::ArrowUp,
        "down" => Key::ArrowDown,
        "left" => Key::ArrowLeft,
        "right" => Key::ArrowRight,
        "shift" | "lshift" | "leftshift" => Key::ShiftLeft,
        "rshift" | "rightshift" => Key::ShiftRight,
        "ctrl" | "control" | "lctrl" | "leftctrl" | "leftcontrol" => Key::ControlLeft,
        "rctrl" | "rightctrl" | "rightcontrol" => Key::ControlRight,
        "alt" | "lalt" | "leftalt" => Key::AltLeft,
        "ralt" | "rightalt" => Key::AltRight,
        "win" | "super" | "lwin" | "lsuper" => Key::SuperLeft,
        "rwin" | "rsuper" => Key::SuperRight,
        "pgup" | "page_up" => Key::PageUp,
        "pgdn" | "pagedown" | "page_down" => Key::PageDown,
        "del" => Key::Delete,
        "ins" => Key::Insert,
        _ => return None,
    })
}

/// Canonical mouse button name: `Mouse0` (left) .. `Mouse4` (forward),
/// `Mouse5+` for [`MouseButton::Other`].
pub fn mouse_name(button: MouseButton) -> String {
    match button {
        MouseButton::Left => "Mouse0".to_string(),
        MouseButton::Right => "Mouse1".to_string(),
        MouseButton::Middle => "Mouse2".to_string(),
        MouseButton::Back => "Mouse3".to_string(),
        MouseButton::Forward => "Mouse4".to_string(),
        MouseButton::Other(index) => format!("Mouse{index}"),
    }
}

fn parse_mouse_name(lowered: &str) -> Option<MouseButton> {
    match lowered {
        "mouseleft" | "lmb" => return Some(MouseButton::Left),
        "mouseright" | "rmb" => return Some(MouseButton::Right),
        "mousemiddle" | "mmb" => return Some(MouseButton::Middle),
        "mouseback" => return Some(MouseButton::Back),
        "mouseforward" => return Some(MouseButton::Forward),
        _ => {}
    }
    let digits = lowered.strip_prefix("mouse")?;
    let index: u16 = digits.parse().ok()?;
    Some(match index {
        0 => MouseButton::Left,
        1 => MouseButton::Right,
        2 => MouseButton::Middle,
        3 => MouseButton::Back,
        4 => MouseButton::Forward,
        other => MouseButton::Other(other),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_key_name_roundtrips() {
        for key in Key::all() {
            let name = key_name(key);
            assert_eq!(parse_key_name(&name), Some(key), "key name {name}");
            let binding = Binding::key(key);
            let text = binding.to_string();
            assert_eq!(Binding::parse(&text), Ok(binding), "binding text {text}");
        }
    }

    #[test]
    fn every_mouse_button_name_roundtrips() {
        for button in [
            MouseButton::Left,
            MouseButton::Right,
            MouseButton::Middle,
            MouseButton::Back,
            MouseButton::Forward,
            MouseButton::Other(7),
        ] {
            let name = mouse_name(button);
            assert_eq!(parse_mouse_name(&name.to_ascii_lowercase()), Some(button), "mouse name {name}");
            assert_eq!(
                BindingInput::parse(&name),
                Ok(BindingInput::Mouse(button)),
                "binding mouse name {name}"
            );
        }
    }

    #[test]
    fn key_aliases_parse() {
        assert_eq!(BindingInput::parse("W"), Ok(BindingInput::Key(Key::KeyW)));
        assert_eq!(BindingInput::parse("w"), Ok(BindingInput::Key(Key::KeyW)));
        assert_eq!(BindingInput::parse("KeyW"), Ok(BindingInput::Key(Key::KeyW)));
        assert_eq!(BindingInput::parse("Shift"), Ok(BindingInput::Key(Key::ShiftLeft)));
        assert_eq!(BindingInput::parse("Ctrl"), Ok(BindingInput::Key(Key::ControlLeft)));
        assert_eq!(BindingInput::parse("Alt"), Ok(BindingInput::Key(Key::AltLeft)));
        assert_eq!(BindingInput::parse("Up"), Ok(BindingInput::Key(Key::ArrowUp)));
        assert_eq!(BindingInput::parse("Space"), Ok(BindingInput::Key(Key::Space)));
        assert_eq!(BindingInput::parse("Esc"), Ok(BindingInput::Key(Key::Escape)));
        assert_eq!(BindingInput::parse("5"), Ok(BindingInput::Key(Key::Digit(5))));
        assert_eq!(
            BindingInput::parse("MouseLeft"),
            Ok(BindingInput::Mouse(MouseButton::Left))
        );
        assert_eq!(
            BindingInput::parse("Mouse0"),
            Ok(BindingInput::Mouse(MouseButton::Left))
        );
        assert_eq!(
            BindingInput::parse("Mouse1"),
            Ok(BindingInput::Mouse(MouseButton::Right))
        );
        assert_eq!(
            BindingInput::parse("Mouse5"),
            Ok(BindingInput::Mouse(MouseButton::Other(5)))
        );
        assert_eq!(BindingInput::parse("WheelUp"), Ok(BindingInput::WheelUp));
        assert_eq!(BindingInput::parse("WheelDown"), Ok(BindingInput::WheelDown));
        assert!(matches!(
            BindingInput::parse("NoSuchKey"),
            Err(InputError::UnknownBinding(_))
        ));
        assert!(matches!(BindingInput::parse(""), Err(InputError::UnknownBinding(_))));
    }

    #[test]
    fn modifiers_parse_and_display() {
        let shift_w = Binding::parse("Shift+W").expect("shift+w");
        assert_eq!(
            shift_w,
            Binding {
                input: BindingInput::Key(Key::KeyW),
                modifiers: Modifiers::shift(),
            }
        );
        assert_eq!(shift_w.to_string(), "Shift+KeyW");
        assert_eq!(Binding::parse("Shift+KeyW"), Ok(shift_w));
        let all = Binding::parse("Shift+Ctrl+Alt+Mouse0").expect("all modifiers");
        assert_eq!(all.modifiers.count(), 3);
        assert_eq!(all.to_string(), "Shift+Ctrl+Alt+Mouse0");
        assert_eq!(Binding::parse(&all.to_string()), Ok(all));
        // Modifier matching is a subset check.
        assert!(Modifiers::NONE.matches(Modifiers::shift()));
        assert!(!Modifiers::shift().matches(Modifiers::NONE));
        assert!(all.modifiers.matches(all.modifiers));
        // Bad modifier / garbage.
        assert!(matches!(Binding::parse("Meta+W"), Err(InputError::Parse(_))));
        assert!(matches!(Binding::parse("Shift+"), Err(InputError::Parse(_))));
        assert!(matches!(Binding::parse(""), Err(InputError::Parse(_))));
        assert!(matches!(Binding::parse("Shift+Nope"), Err(InputError::UnknownBinding(_))));
    }
}
