//! Application glue for the controls screen (wave 14B).
//!
//! * [`SharedBindings`] is the live binding layout shared between the
//!   application's [`crate::input_app::AppInput`] and the Lua `gwe.input.*`
//!   API (`gwe_lua_api::SharedInput`): Lua `rebind`/`unbind`/`reset` replace
//!   the layout and bump its revision, `AppInput::sync_map` picks the change
//!   up on the next event / frame.
//! * [`capture_binding_name`] translates a press event into the canonical
//!   binding name (`"KeyJ"`, `"Mouse0"`, ...) delivered to the Lua callback
//!   registered by `gwe.input.capture_key`; releases, auto-repeats and wheel
//!   events never complete a capture.

use gwe_input::{BindingInput, BindingMap};
use gwe_platform::InputEvent;

/// Shared binding layout + key-capture state (`gwe_lua_api::SharedInput`).
pub type SharedBindings = gwe_lua_api::SharedInput;

/// Creates the shared layout around the loaded binding map.
pub fn shared(bindings: BindingMap) -> SharedBindings {
    SharedBindings::new(bindings)
}

/// Canonical binding name of a press that completes a key capture, `None`
/// for anything else (release, auto-repeat, wheel, focus/resize...).
pub fn capture_binding_name(event: &InputEvent) -> Option<String> {
    match event {
        InputEvent::Key {
            key,
            pressed: true,
            repeat: false,
        } => Some(BindingInput::Key(*key).name()),
        InputEvent::MouseButton {
            button,
            pressed: true,
        } => Some(BindingInput::Mouse(*button).name()),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gwe_platform::{Key, MouseButton};

    #[test]
    fn capture_names_cover_press_only() {
        let press = InputEvent::Key {
            key: Key::KeyJ,
            pressed: true,
            repeat: false,
        };
        assert_eq!(capture_binding_name(&press).as_deref(), Some("KeyJ"));
        let repeat = InputEvent::Key {
            key: Key::KeyJ,
            pressed: true,
            repeat: true,
        };
        assert_eq!(capture_binding_name(&repeat), None);
        let release = InputEvent::Key {
            key: Key::KeyJ,
            pressed: false,
            repeat: false,
        };
        assert_eq!(capture_binding_name(&release), None);
        // Mouse buttons map to `Mouse0` (left) .. `Mouse4` (forward).
        let mouse = InputEvent::MouseButton {
            button: MouseButton::Left,
            pressed: true,
        };
        assert_eq!(capture_binding_name(&mouse).as_deref(), Some("Mouse0"));
        let mouse_release = InputEvent::MouseButton {
            button: MouseButton::Left,
            pressed: false,
        };
        assert_eq!(capture_binding_name(&mouse_release), None);
        assert_eq!(
            capture_binding_name(&InputEvent::MouseWheel { delta_y: 1.0 }),
            None
        );
    }

    #[test]
    fn shared_revision_tracks_map_replacement() {
        let shared = shared(BindingMap::defaults());
        assert_eq!(shared.revision(), 0);
        assert_eq!(shared.map(), BindingMap::defaults());
        let mut changed = shared.map();
        changed.rebind(
            gwe_input::ActionId::Jump,
            0,
            gwe_input::Binding::parse("KeyJ").expect("KeyJ"),
            gwe_input::Context::Gameplay,
        );
        shared.replace_map(changed.clone());
        assert_eq!(shared.revision(), 1);
        assert_eq!(shared.map(), changed);
    }
}
