//! Default F5 / F9 quick save / quick load bindings (plan 44D) and their
//! CLI rebinding through `parse_bind_spec`.

use gwe_input::{
    parse_bind_spec, ActionId, Binding, BindingInput, BindingMap, Context, Modifiers,
};
use gwe_platform::Key;

#[test]
fn f5_f9_default_to_quick_save_and_quick_load_in_gameplay() {
    let map = BindingMap::defaults();
    assert_eq!(ActionId::from_name("quick_save"), Some(ActionId::QuickSave));
    assert_eq!(ActionId::from_name("quick_load"), Some(ActionId::QuickLoad));
    assert_eq!(ActionId::QuickSave.name(), "quick_save");
    assert_eq!(ActionId::QuickLoad.name(), "quick_load");
    assert_eq!(
        map.bindings(ActionId::QuickSave, Context::Gameplay),
        [Binding::key(Key::F5)]
    );
    assert_eq!(
        map.bindings(ActionId::QuickLoad, Context::Gameplay),
        [Binding::key(Key::F9)]
    );
    assert_eq!(
        map.actions_for(&BindingInput::Key(Key::F5), Modifiers::NONE, Context::Gameplay),
        [ActionId::QuickSave]
    );
    assert_eq!(
        map.actions_for(&BindingInput::Key(Key::F9), Modifiers::NONE, Context::Gameplay),
        [ActionId::QuickLoad]
    );
    // Not bound in menus: F5 / F9 never interfere with UI navigation.
    assert!(map.bindings(ActionId::QuickSave, Context::Menu).is_empty());
    assert!(map.bindings(ActionId::QuickLoad, Context::Menu).is_empty());
    assert!(map
        .actions_for(&BindingInput::Key(Key::F5), Modifiers::NONE, Context::Menu)
        .is_empty());
    // Existing defaults are untouched.
    assert_eq!(
        map.actions_for(&BindingInput::Key(Key::Escape), Modifiers::NONE, Context::Gameplay),
        [ActionId::Pause]
    );
}

#[test]
fn quick_actions_are_remappable_through_bind_specs() {
    let spec = parse_bind_spec("quick_save=KeyK").expect("quick_save spec");
    assert_eq!(spec.action, ActionId::QuickSave);
    assert_eq!(spec.context, None);
    assert_eq!(spec.binding, Some(Binding::key(Key::KeyK)));
    let spec = parse_bind_spec("gameplay.quick_load=F8").expect("quick_load spec");
    assert_eq!(spec.action, ActionId::QuickLoad);
    assert_eq!(spec.context, Some(Context::Gameplay));
    assert_eq!(spec.binding, Some(Binding::key(Key::F8)));
    assert!(parse_bind_spec("quick_save=none").expect("unbind").binding.is_none());
    // The default layout roundtrips through controls.ltx with the new rows.
    let text = BindingMap::defaults().serialize_ltx();
    assert!(text.contains("quick_save|0|0|F5"), "{text}");
    assert!(text.contains("quick_load|0|0|F9"), "{text}");
}
