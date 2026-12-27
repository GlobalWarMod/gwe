//! Plan 71 / I1: releasing a modifier on the same hold of a one-shot command
//! key must not produce a second action, while continuous movement actions
//! still follow the modifier set.

use gwe_input::{ActionId, ActionState, Binding, BindingMap, Context};
use gwe_platform::{InputEvent, Key};

fn key(key: Key, pressed: bool) -> InputEvent {
    InputEvent::Key {
        key,
        pressed,
        repeat: false,
    }
}

fn repeat(key: Key) -> InputEvent {
    InputEvent::Key {
        key,
        pressed: true,
        repeat: true,
    }
}

/// Defaults with `reload` moved to `Ctrl+F9`; `quick_save` = `F5` and
/// `quick_load` = `F9` stay as in the default layout.
fn reload_ctrl_f9() -> BindingMap {
    let mut map = BindingMap::defaults();
    map.rebind(
        ActionId::Reload,
        0,
        Binding::parse("Ctrl+F9").expect("Ctrl+F9"),
        Context::Gameplay,
    );
    map
}

/// Defaults with `quick_save` moved to `Ctrl+F9`; `quick_load` stays `F9`.
fn quick_save_ctrl_f9() -> BindingMap {
    let mut map = BindingMap::defaults();
    map.rebind(
        ActionId::QuickSave,
        0,
        Binding::parse("Ctrl+F9").expect("Ctrl+F9"),
        Context::Gameplay,
    );
    map
}

#[test]
fn reload_ctrl_f9_does_not_fire_quick_load_on_modifier_release() {
    let map = reload_ctrl_f9();
    let mut state = ActionState::new(Context::Gameplay);
    // Ctrl down, F9 down, Ctrl up while F9 stays held.
    state.update(
        &[key(Key::ControlLeft, true), key(Key::F9, true)],
        &map,
        Context::Gameplay,
    );
    assert!(state.just_pressed(ActionId::Reload));
    assert!(!state.just_pressed(ActionId::QuickLoad));
    assert!(state.held(ActionId::Reload));
    assert!(!state.held(ActionId::QuickLoad));
    state.end_frame();
    state.update(&[key(Key::ControlLeft, false)], &map, Context::Gameplay);
    assert_eq!(state.just_pressed_actions().count(), 0, "no second command");
    assert!(!state.just_pressed(ActionId::QuickLoad));
    assert!(!state.just_pressed(ActionId::Reload));
    assert!(!state.just_released(ActionId::Reload));
    assert!(!state.just_released(ActionId::QuickLoad));
    assert!(state.held(ActionId::Reload));
    assert!(!state.held(ActionId::QuickLoad));
    state.end_frame();
    // Releasing the main button ends the latched command; nothing else fires.
    state.update(&[key(Key::F9, false)], &map, Context::Gameplay);
    assert!(state.just_released(ActionId::Reload));
    assert!(!state.just_pressed(ActionId::QuickLoad));
    assert!(!state.held(ActionId::Reload));
    assert!(!state.held(ActionId::QuickLoad));
    state.end_frame();
    // A fresh press of F9 resolves again: now without Ctrl it is QuickLoad.
    state.update(&[key(Key::F9, true)], &map, Context::Gameplay);
    assert!(state.just_pressed(ActionId::QuickLoad));
    assert!(!state.just_pressed(ActionId::Reload));
}

#[test]
fn quick_save_ctrl_f9_leaves_no_two_commands_on_one_hold() {
    let map = quick_save_ctrl_f9();
    let mut state = ActionState::new(Context::Gameplay);
    state.update(
        &[key(Key::ControlLeft, true), key(Key::F9, true)],
        &map,
        Context::Gameplay,
    );
    assert!(state.just_pressed(ActionId::QuickSave));
    assert!(!state.just_pressed(ActionId::QuickLoad));
    assert!(state.held(ActionId::QuickSave));
    assert!(!state.held(ActionId::QuickLoad));
    state.end_frame();
    state.update(&[key(Key::ControlLeft, false)], &map, Context::Gameplay);
    assert_eq!(state.just_pressed_actions().count(), 0);
    assert!(!state.just_pressed(ActionId::QuickLoad));
    assert!(state.held(ActionId::QuickSave));
    assert!(!state.held(ActionId::QuickLoad));
    state.end_frame();
    state.update(&[key(Key::F9, false)], &map, Context::Gameplay);
    assert!(state.just_released(ActionId::QuickSave));
    assert!(!state.just_pressed(ActionId::QuickLoad));
    assert!(!state.held(ActionId::QuickSave));
    assert!(!state.held(ActionId::QuickLoad));
}

#[test]
fn main_button_released_before_modifier_and_pressed_again() {
    let map = reload_ctrl_f9();
    let mut state = ActionState::new(Context::Gameplay);
    state.update(
        &[key(Key::ControlLeft, true), key(Key::F9, true)],
        &map,
        Context::Gameplay,
    );
    assert!(state.just_pressed(ActionId::Reload));
    state.end_frame();
    // Main button released while Ctrl is still held.
    state.update(&[key(Key::F9, false)], &map, Context::Gameplay);
    assert!(state.just_released(ActionId::Reload));
    state.end_frame();
    // Releasing the modifier afterwards produces nothing.
    state.update(&[key(Key::ControlLeft, false)], &map, Context::Gameplay);
    assert_eq!(state.just_pressed_actions().count(), 0);
    assert!(!state.just_released(ActionId::Reload));
    assert!(!state.just_released(ActionId::QuickLoad));
    state.end_frame();
    // Second physical press with Ctrl again resolves Reload anew.
    state.update(
        &[key(Key::ControlLeft, true), key(Key::F9, true)],
        &map,
        Context::Gameplay,
    );
    assert!(state.just_pressed(ActionId::Reload));
    assert!(!state.just_pressed(ActionId::QuickLoad));
    state.end_frame();
    // Releasing F9 first, then pressing it with Ctrl still held, is a new press.
    state.update(&[key(Key::F9, false)], &map, Context::Gameplay);
    state.end_frame();
    state.update(&[key(Key::F9, true)], &map, Context::Gameplay);
    assert!(state.just_pressed(ActionId::Reload));
    assert!(!state.just_pressed(ActionId::QuickLoad));
}

#[test]
fn auto_repeat_and_duplicate_down_keep_the_latched_command() {
    let map = reload_ctrl_f9();
    let mut state = ActionState::new(Context::Gameplay);
    state.update(
        &[key(Key::ControlLeft, true), key(Key::F9, true)],
        &map,
        Context::Gameplay,
    );
    assert!(state.just_pressed(ActionId::Reload));
    state.end_frame();
    // Auto-repeat of F9 while Ctrl is released must not re-resolve the key.
    state.update(&[key(Key::ControlLeft, false)], &map, Context::Gameplay);
    state.end_frame();
    state.update(&[repeat(Key::F9)], &map, Context::Gameplay);
    assert!(!state.just_pressed(ActionId::Reload));
    assert!(!state.just_pressed(ActionId::QuickLoad));
    assert!(state.held(ActionId::Reload));
    // Duplicate down without the repeat flag is not a new press either.
    state.update(&[key(Key::F9, true)], &map, Context::Gameplay);
    assert!(!state.just_pressed(ActionId::Reload));
    assert!(!state.just_pressed(ActionId::QuickLoad));
    assert!(state.held(ActionId::Reload));
    assert!(!state.held(ActionId::QuickLoad));
    state.end_frame();
    state.update(&[key(Key::F9, false)], &map, Context::Gameplay);
    assert!(state.just_released(ActionId::Reload));
    assert!(!state.held(ActionId::Reload));
}

#[test]
fn pressing_modifier_after_main_button_does_not_fire_another_command() {
    let map = reload_ctrl_f9();
    let mut state = ActionState::new(Context::Gameplay);
    state.update(&[key(Key::F9, true)], &map, Context::Gameplay);
    assert!(state.just_pressed(ActionId::QuickLoad));
    assert!(!state.just_pressed(ActionId::Reload));
    state.end_frame();
    // Pressing Ctrl while F9 is held is not a new F9 press.
    state.update(&[key(Key::ControlLeft, true)], &map, Context::Gameplay);
    assert!(!state.just_pressed(ActionId::Reload));
    assert!(!state.just_pressed(ActionId::QuickLoad));
    assert!(state.held(ActionId::QuickLoad));
    assert!(!state.held(ActionId::Reload));
    state.end_frame();
    state.update(&[key(Key::F9, false)], &map, Context::Gameplay);
    assert!(state.just_released(ActionId::QuickLoad));
    assert!(!state.just_pressed(ActionId::Reload));
}

#[test]
fn continuous_movement_recomputes_on_modifier_change() {
    let mut map = BindingMap::defaults();
    map.rebind(
        ActionId::MoveForward,
        0,
        Binding::parse("Ctrl+KeyW").expect("Ctrl+KeyW"),
        Context::Gameplay,
    );
    let mut state = ActionState::new(Context::Gameplay);
    state.update(
        &[key(Key::ControlLeft, true), key(Key::KeyW, true)],
        &map,
        Context::Gameplay,
    );
    assert!(state.held(ActionId::MoveForward));
    assert_eq!(state.axis(ActionId::MoveBack, ActionId::MoveForward), 1.0);
    state.end_frame();
    // Releasing the modifier drops the continuous action (it does not stick).
    state.update(&[key(Key::ControlLeft, false)], &map, Context::Gameplay);
    assert!(!state.held(ActionId::MoveForward));
    assert!(state.just_released(ActionId::MoveForward));
    assert_eq!(state.axis(ActionId::MoveBack, ActionId::MoveForward), 0.0);
}

#[test]
fn movement_keys_follow_shift_for_sprint() {
    let map = BindingMap::defaults();
    let mut state = ActionState::new(Context::Gameplay);
    state.update(&[key(Key::KeyW, true)], &map, Context::Gameplay);
    assert_eq!(state.axis(ActionId::MoveBack, ActionId::MoveForward), 1.0);
    state.end_frame();
    state.update(&[key(Key::ShiftLeft, true)], &map, Context::Gameplay);
    assert!(state.held(ActionId::Sprint));
    assert!(state.held(ActionId::MoveForward));
    assert_eq!(state.axis(ActionId::MoveBack, ActionId::MoveForward), 1.0);
    state.end_frame();
    state.update(&[key(Key::ShiftLeft, false)], &map, Context::Gameplay);
    assert!(!state.held(ActionId::Sprint));
    assert!(state.held(ActionId::MoveForward));
    assert!(!state.just_pressed(ActionId::MoveForward));
    assert_eq!(state.axis(ActionId::MoveBack, ActionId::MoveForward), 1.0);
}

#[test]
fn context_reentry_resets_the_press_latch() {
    let map = reload_ctrl_f9();
    let mut state = ActionState::new(Context::Gameplay);
    state.update(
        &[key(Key::ControlLeft, true), key(Key::F9, true)],
        &map,
        Context::Gameplay,
    );
    assert!(state.just_pressed(ActionId::Reload));
    state.end_frame();
    state.update(&[key(Key::ControlLeft, false)], &map, Context::Gameplay);
    assert!(state.held(ActionId::Reload));
    state.end_frame();
    // Leaving for Menu drops the gameplay binding, returning re-resolves F9
    // with the current modifiers (no Ctrl → QuickLoad) without edges.
    state.set_context(Context::Menu, &map);
    assert!(!state.held(ActionId::Reload));
    assert!(!state.held(ActionId::QuickLoad));
    assert_eq!(state.just_pressed_actions().count(), 0);
    state.set_context(Context::Gameplay, &map);
    assert!(!state.held(ActionId::Reload));
    assert!(state.held(ActionId::QuickLoad));
    assert_eq!(state.just_pressed_actions().count(), 0);
    state.end_frame();
    state.update(&[key(Key::F9, false)], &map, Context::Gameplay);
    assert!(state.just_released(ActionId::QuickLoad));
    assert!(!state.held(ActionId::QuickLoad));
}

#[test]
fn layout_change_resets_the_press_latch() {
    let map = reload_ctrl_f9();
    let mut state = ActionState::new(Context::Gameplay);
    state.update(
        &[key(Key::ControlLeft, true), key(Key::F9, true)],
        &map,
        Context::Gameplay,
    );
    assert!(state.just_pressed(ActionId::Reload));
    state.end_frame();
    state.update(&[key(Key::ControlLeft, false)], &map, Context::Gameplay);
    assert!(state.held(ActionId::Reload));
    state.end_frame();
    state.refresh_bindings(&map);
    assert_eq!(state.just_pressed_actions().count(), 0);
    assert!(!state.held(ActionId::Reload));
    assert!(state.held(ActionId::QuickLoad));
}
