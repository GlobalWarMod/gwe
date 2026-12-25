//! Windowed host glue of the save / load menu (wave 44D): routes key /
//! pointer events to the open [`crate::save_menu_app::SaveMenuApp`], executes
//! the requested [`SaveMenuAction`] with the live application state, drives
//! the F5 / F9 quick save / load actions and the periodic autosave timer.
//!
//! All heavy lifting stays in `save_app` (save / load / preview / autosave)
//! and `save_menu_app` (retained UI); this module only wires them to
//! [`crate::WindowedState`].

use gwe_core::SharedCVars;
use gwe_platform::Key;
use gwe_ui::{UiEvent, UiKey};

use crate::save_app::{
    self, list_save_views, SaveInputs, SaveStore, QUICK_SLOT,
};

use crate::save_menu_app::SaveMenuAction;
use crate::WindowedState;

/// Maps a platform key to the `gwe-ui` key used by the save menu panel.
pub(crate) fn ui_key_for_platform(key: Key) -> Option<UiKey> {
    match key {
        Key::ArrowUp => Some(UiKey::Up),
        Key::ArrowDown => Some(UiKey::Down),
        Key::ArrowLeft => Some(UiKey::Left),
        Key::ArrowRight => Some(UiKey::Right),
        Key::Enter | Key::NumpadEnter => Some(UiKey::Enter),
        Key::Space => Some(UiKey::Space),
        Key::Escape => Some(UiKey::Escape),
        Key::Tab => Some(UiKey::Tab),
        _ => None,
    }
}

/// Mapping of a platform key with modifiers to a `gwe-ui` key (`Shift+Tab`
/// becomes `BackTab`).
pub(crate) fn ui_key_for_event(key: Key, shift: bool) -> Option<UiKey> {
    match (key, shift) {
        (Key::Tab, true) => Some(UiKey::BackTab),
        _ => ui_key_for_platform(key),
    }
}

/// Whether the save menu panel is open in the windowed state.
pub(crate) fn menu_is_open(st: &WindowedState) -> bool {
    st.ui_lua
        .as_ref()
        .map_or(false, |ui| ui.save_menu_open())
}

/// Viewport [width, height] in physical pixels of the primary target.
pub(crate) fn viewport(st: &WindowedState) -> [f32; 2] {
    let (w, h) = st.renderer.primary_size();
    [w.max(1) as f32, h.max(1) as f32]
}

/// Live save inputs of the windowed state.
fn save_inputs<'a>(st: &'a WindowedState, cvars: &'a SharedCVars) -> SaveInputs<'a> {
    SaveInputs {
        sim: st.sim.as_ref(),
        player: st.player.as_ref(),
        items: st.items.as_ref(),
        ui_lua: st.ui_lua.as_ref(),
        cvars,
    }
}

/// Refreshes the attached save menu slot list and status line.
fn refresh_menu(st: &mut WindowedState, store: &SaveStore, status: Option<String>) {
    let views = list_save_views(store);
    if let Some(ui) = st.ui_lua.as_mut() {
        match views {
            Ok(views) => {
                ui.refresh_save_menu(&views);
                if let Some(status) = status {
                    if let Some(menu) = ui.save_menu_mut() {
                        menu.set_status(status);
                    }
                }
            }
            Err(e) => {
                if let Some(menu) = ui.save_menu_mut() {
                    menu.set_status(format!("saves: {e}"));
                }
            }
        }
    }
}

/// Executes a save menu action against the live windowed state and refreshes
/// the menu slot list (the status line reports the outcome).
pub(crate) fn apply_menu_action(
    action: SaveMenuAction,
    st: &mut WindowedState,
    store: &mut SaveStore,
    cvars: &SharedCVars,
) {
    let status = match action {
        SaveMenuAction::Save(slot) => {
            let inputs = save_inputs(st, cvars);
            match save_app::save_to_slot(store, &slot, &inputs) {
                Ok(report) => {
                    let line = format!(
                        "save-menu: saved '{}' ({} B, {:.2} ms, tick {}, level '{}')",
                        report.slot, report.bytes, report.save_ms, report.metadata.tick, report.metadata.level
                    );
                    log::info!("{line}");
                    format!("Saved slot '{}' ({} B)", report.slot, report.bytes)
                }
                Err(e) => {
                    log::warn!("save-menu: save '{slot}' failed: {e}");
                    format!("Save failed: {e}")
                }
            }
        }
        SaveMenuAction::Load(slot) => {
            let result = {
                let mut targets = save_app::LoadTargets {
                    sim: st.sim.as_mut(),
                    player: st.player.as_mut(),
                    items: st.items.as_mut(),
                    ui_lua: st.ui_lua.as_mut(),
                    cull: st.cull.as_mut(),
                    cvars,
                };
                save_app::load_slot(store, &slot, &mut targets)
            };
            match result {
                Ok(summary) => {
                    let line = format!(
                        "save-menu: loaded '{}' ({:.2} ms, {} bytes, sim {}, player {}, items {}, {} lua hook(s), {} lua failure(s))",
                        summary.slot,
                        summary.load_ms,
                        summary.bytes,
                        summary.sim_restored,
                        summary.player_restored,
                        summary.items_restored,
                        summary.lua_hooks,
                        summary.lua_failures
                    );
                    log::info!("{line}");
                    format!("Loaded slot '{}' ({:.2} ms)", summary.slot, summary.load_ms)
                }
                Err(e) => {
                    log::warn!("save-menu: load '{slot}' failed: {e}");
                    format!("Load failed: {e}")
                }
            }
        }
        SaveMenuAction::Delete(slot) => match store.slot_manager().delete(&slot) {
            Ok(()) => {
                log::info!("save-menu: deleted slot '{slot}'");
                format!("Deleted slot '{slot}'")
            }
            Err(e) => {
                log::warn!("save-menu: delete '{slot}' failed: {e}");
                format!("Delete failed: {e}")
            }
        },
        SaveMenuAction::Refresh => "refreshed".to_owned(),
    };
    refresh_menu(st, store, Some(status));
}

/// Handles one key event while the save menu is open; the key is always
/// consumed (modal panel, F5 / F9 never fire through it).
pub(crate) fn handle_menu_key(
    st: &mut WindowedState,
    key: Key,
    shift: bool,
    pressed: bool,
    repeat: bool,
    store: &mut SaveStore,
    cvars: &SharedCVars,
) {
    let Some(ui_key) = ui_key_for_event(key, shift) else {
        return;
    };
    let action = match st.ui_lua.as_mut() {
        Some(ui) => ui.send_save_menu_key(ui_key, pressed, repeat),
        None => None,
    };
    if let Some(action) = action {
        apply_menu_action(action, st, store, cvars);
    }
}

/// Handles one pointer / wheel event while the save menu is open; returns
/// `true` when the event was consumed by the panel (or by closing it).
#[allow(clippy::too_many_arguments)]
pub(crate) fn handle_menu_event(
    st: &mut WindowedState,
    event: UiEvent,
    store: &mut SaveStore,
    cvars: &SharedCVars,
) -> bool {
    if !menu_is_open(st) {
        return false;
    }
    let vp = viewport(st);
    let action = match st.ui_lua.as_mut() {
        Some(ui) => ui.send_save_menu_event(vp, event),
        None => None,
    };
    if let Some(action) = action {
        apply_menu_action(action, st, store, cvars);
    }
    true
}

/// F5 quick save: writes the live state to the `quick` slot.
pub(crate) fn quick_save(st: &mut WindowedState, store: &mut SaveStore, cvars: &SharedCVars) {
    let inputs = save_inputs(st, cvars);
    match save_app::save_to_slot(store, QUICK_SLOT, &inputs) {
        Ok(report) => {
            let line = format!(
                "quick save (F5): slot '{}' -> {} ({} B, {:.2} ms, tick {})",
                report.slot,
                report.path.display(),
                report.bytes,
                report.save_ms,
                report.metadata.tick
            );
            println!("{line}");
            log::info!("{line}");
            refresh_menu(st, store, Some(format!("Quick save: slot '{QUICK_SLOT}'")));
        }
        Err(e) => {
            log::warn!("quick save (F5): slot '{QUICK_SLOT}' failed: {e}");
        }
    }
}

/// F9 quick load: restores the `quick` slot into the live state.
pub(crate) fn quick_load(st: &mut WindowedState, store: &mut SaveStore, cvars: &SharedCVars) {
    let result = {
        let mut targets = save_app::LoadTargets {
            sim: st.sim.as_mut(),
            player: st.player.as_mut(),
            items: st.items.as_mut(),
            ui_lua: st.ui_lua.as_mut(),
            cull: st.cull.as_mut(),
            cvars,
        };
        save_app::load_slot(store, QUICK_SLOT, &mut targets)
    };
    match result {
        Ok(summary) => {
            let line = format!(
                "quick load (F9): slot '{}' restored in {:.2} ms ({} bytes, sim {}, player {}, items {}, {} lua hook(s), {} lua failure(s))",
                summary.slot,
                summary.load_ms,
                summary.bytes,
                summary.sim_restored,
                summary.player_restored,
                summary.items_restored,
                summary.lua_hooks,
                summary.lua_failures
            );
            println!("{line}");
            log::info!("{line}");
            refresh_menu(st, store, Some(format!("Quick load: slot '{QUICK_SLOT}'")));
        }
        Err(e) => {
            log::warn!("quick load (F9): slot '{QUICK_SLOT}' failed: {e}");
        }
    }
}

/// Polls the autosave timer for one windowed frame. `tick` is the simulation
/// tick counter (or the frame counter without `--sim`). Zero work when
/// `save_autosave` is `0`.
pub(crate) fn poll_autosave(
    st: &mut WindowedState,
    store: &mut SaveStore,
    cvars: &SharedCVars,
    timer: &mut save_app::AutosaveTimer,
    secs: f32,
    tick: u64,
) {
    if secs <= 0.0 {
        // Keep the timer disabled: one branch per frame, no save work.
        timer.set_interval(0.0);
        return;
    }
    let busy = menu_is_open(st) || st.console.visible();
    let inputs = save_inputs(st, cvars);
    let _ = save_app::autosave_if_due(store, timer, secs, tick, busy, &inputs);
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn platform_keys_map_to_ui_keys() {
        assert_eq!(ui_key_for_platform(Key::ArrowUp), Some(UiKey::Up));
        assert_eq!(ui_key_for_platform(Key::ArrowDown), Some(UiKey::Down));
        assert_eq!(ui_key_for_platform(Key::Enter), Some(UiKey::Enter));
        assert_eq!(ui_key_for_platform(Key::NumpadEnter), Some(UiKey::Enter));
        assert_eq!(ui_key_for_platform(Key::Space), Some(UiKey::Space));
        assert_eq!(ui_key_for_platform(Key::Escape), Some(UiKey::Escape));
        assert_eq!(ui_key_for_platform(Key::Tab), Some(UiKey::Tab));
        assert_eq!(ui_key_for_platform(Key::F5), None);
        assert_eq!(ui_key_for_platform(Key::KeyW), None);
        // Shift+Tab is BackTab; plain Tab stays Tab.
        assert_eq!(ui_key_for_event(Key::Tab, true), Some(UiKey::BackTab));
        assert_eq!(ui_key_for_event(Key::Tab, false), Some(UiKey::Tab));
        assert_eq!(ui_key_for_event(Key::Escape, true), Some(UiKey::Escape));
    }
}
