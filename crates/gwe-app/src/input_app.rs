//! Application glue for `gwe-input` (roadmap D20): the saved layout
//! (`<root>/appdata/controls.ltx`), the `--bind` / `--reset-bindings` /
//! `--dump-bindings` CLI flags, the per-window [`AppInput`] that feeds
//! platform events into an [`ActionState`], and the translation of menu
//! actions to `gwe-ui` keys plus the first-person [`player::PlayerInput`].

use std::path::{Path, PathBuf};

use gwe_input::{parse_bind_spec, ActionId, ActionState, BindingMap, Context};
use gwe_platform::InputEvent;
use gwe_ui::UiKey;

use crate::controls_app::SharedBindings;
use crate::player;

/// Path of the saved binding layout: `<root>/appdata/controls.ltx`.
pub fn controls_path(root: &str) -> PathBuf {
    Path::new(root).join("appdata").join("controls.ltx")
}

/// Loads the saved layout; a missing or corrupt file falls back to defaults.
pub fn load_map(root: &str) -> BindingMap {
    BindingMap::load_or_default(controls_path(root))
}

/// Applies `--reset-bindings` and the `--bind` entries and saves the result
/// to `appdata/controls.ltx` when anything changed. Returns the final map.
///
/// A `--bind` entry is `[context.]action=<binding>` (see
/// [`gwe_input::parse_bind_spec`], e.g. `jump=KeyJ`, `menu.ui_accept=F`,
/// `jump=none`); the target context defaults to [`ActionId::default_context`]
/// (UI actions → `Menu`, everything else → `Gameplay`).
pub fn apply_cli(root: &str, binds: &[String], reset: bool) -> Result<BindingMap, String> {
    let mut map = if reset {
        BindingMap::defaults()
    } else {
        load_map(root)
    };
    let changed = reset || !binds.is_empty();
    for spec in binds {
        let parsed = parse_bind_spec(spec).map_err(|error| format!("--bind '{spec}': {error}"))?;
        let context = parsed
            .context
            .unwrap_or_else(|| parsed.action.default_context());
        match parsed.binding {
            Some(binding) => {
                map.rebind(parsed.action, 0, binding, context);
            }
            None => {
                map.unbind_all(parsed.action, context);
            }
        }
    }
    if changed {
        let path = controls_path(root);
        map.save_file(&path)
            .map_err(|error| format!("save {}: {error}", path.display()))?;
    }
    Ok(map)
}

/// `gwe-ui` key of a menu navigation action (`None` for gameplay actions).
pub fn ui_key_for(action: ActionId) -> Option<UiKey> {
    match action {
        ActionId::UiAccept => Some(UiKey::Enter),
        ActionId::UiCancel => Some(UiKey::Escape),
        ActionId::UiUp => Some(UiKey::Up),
        ActionId::UiDown => Some(UiKey::Down),
        ActionId::UiLeft => Some(UiKey::Left),
        ActionId::UiRight => Some(UiKey::Right),
        ActionId::UiTab => Some(UiKey::Tab),
        ActionId::UiBackTab => Some(UiKey::BackTab),
        _ => None,
    }
}

/// Runtime input of the window: the binding layout plus the live action
/// state evaluated in the current context (Menu in menus/UI screens,
/// Gameplay while the cursor is captured in game).
pub struct AppInput {
    /// Live layout shared with Lua `gwe.input.*` (checked by revision).
    shared: SharedBindings,
    /// Last map snapshot picked up from [`AppInput::shared`].
    map: BindingMap,
    /// Layout revision of `map`.
    seen_rev: u64,
    actions: ActionState,
    context: Context,
    /// Raw `Space` press/release edges seen in the Menu context: `Space` has
    /// no binding in `Menu` (it stays `Jump` in `Gameplay`) yet `gwe-ui`
    /// activates the focused widget on `UiKey::Space` as well as `Enter`.
    space_edges: Vec<bool>,
}

impl AppInput {
    /// New input with a private layout around `map` in the Menu context
    /// (menus come first).
    #[allow(dead_code)]
    pub fn new(map: BindingMap) -> Self {
        Self::from_shared(SharedBindings::new(map))
    }

    /// New input reading the live layout from `shared`: bindings changed
    /// through Lua `gwe.input.*` take effect on the next event / frame.
    pub fn from_shared(shared: SharedBindings) -> Self {
        let seen_rev = shared.revision();
        let map = shared.map();
        shared.set_context(Context::Menu);
        Self {
            shared,
            map,
            seen_rev,
            actions: ActionState::new(Context::Menu),
            context: Context::Menu,
            space_edges: Vec::new(),
        }
    }

    /// The shared layout this input reads (for tests / the controls screen).
    #[allow(dead_code)]
    pub fn shared(&self) -> &SharedBindings {
        &self.shared
    }

    /// Picks up a layout replaced through the shared state (Lua
    /// `gwe.input.rebind/unbind/reset`) and recomputes the held actions
    /// against the new map without producing edges.
    pub fn sync_map(&mut self) {
        let rev = self.shared.revision();
        if rev == self.seen_rev {
            return;
        }
        self.seen_rev = rev;
        self.map = self.shared.map();
        self.actions.refresh_bindings(&self.map);
    }

    /// Switches between Menu and Gameplay; a change recomputes held actions.
    pub fn set_context(&mut self, context: Context) {
        self.sync_map();
        self.context = context;
        self.shared.set_context(context);
        self.actions.set_context(context, &self.map);
    }

    /// Feeds one platform event into the action state.
    pub fn feed(&mut self, event: &InputEvent) {
        self.sync_map();
        // Key capture (`gwe.input.capture_key`): while armed every event is
        // swallowed here (no action fires) and the next non-repeat key press
        // or mouse button press completes it with its canonical binding name.
        if self.shared.is_capturing() {
            if let Some(name) = crate::controls_app::capture_binding_name(event) {
                self.shared.complete_capture(name);
                // The captured press is swallowed and nothing pressed before
                // the capture may stay held afterwards.
                self.actions.clear();
                return;
            }
            // Swallow presses (they must not fire actions), but still feed
            // releases so keys held before the capture began do not stick.
            if matches!(
                event,
                InputEvent::Key { pressed: false, .. }
                    | InputEvent::MouseButton { pressed: false, .. }
            ) {
                let AppInput {
                    map,
                    actions,
                    context,
                    ..
                } = self;
                actions.update(std::slice::from_ref(event), map, *context);
            }
            return;
        }
        // `Space` has no `Menu` binding (it is `Jump` in `Gameplay`), yet
        // `gwe-ui` accepts it as an activation key: pass its edges through
        // as raw menu keys while in the Menu context.
        if self.context == Context::Menu {
            if let InputEvent::Key {
                key: gwe_platform::Key::Space,
                pressed,
                repeat: false,
            } = event
            {
                self.space_edges.push(*pressed);
            }
        }
        let AppInput {
            map,
            actions,
            context,
            ..
        } = self;
        actions.update(std::slice::from_ref(event), map, *context);
    }

    /// Clears `just_pressed` / `just_released`; called once per frame.
    pub fn end_frame(&mut self) {
        self.actions.end_frame();
        self.space_edges.clear();
    }

    /// Drops held inputs and edges (pause, focus loss).
    pub fn clear(&mut self) {
        self.actions.clear();
        self.space_edges.clear();
    }


    pub fn just_pressed(&self, action: ActionId) -> bool {
        self.actions.just_pressed(action)
    }

    /// `true` when any of `actions` was pressed this frame.
    pub fn just_pressed_any(&self, actions: &[ActionId]) -> bool {
        self.actions.just_pressed_any(actions)
    }

    /// `true` while `action` is held down (not an edge): the free camera
    /// reads `Jump` / `Crouch` as up / down and `Sprint` as the boost.
    pub fn held(&self, action: ActionId) -> bool {
        self.actions.held(action)
    }

    /// `gwe-ui` key press/release edges of the current frame, in action
    /// order (input events arrive in order, so sending them in sequence keeps
    /// the chronological order of presses before releases of the same key).
    pub fn ui_key_edges(&self) -> Vec<(UiKey, bool)> {
        let mut out = Vec::new();
        for action in self.actions.just_pressed_actions() {
            if let Some(key) = ui_key_for(action) {
                out.push((key, true));
            }
        }
        for action in self.actions.just_released_actions() {
            if let Some(key) = ui_key_for(action) {
                out.push((key, false));
            }
        }
        for pressed in &self.space_edges {
            out.push((UiKey::Space, *pressed));
        }
        out
    }

    /// First-person player input of this frame, built from actions
    /// (`MoveForward/Back/Left/Right`, `Sprint` run, `Sprint` + `Crouch`
    /// sprint tier, edge-triggered `Jump`). Bindings: Shift = run (7.2 m/s),
    /// Shift + Ctrl/C = sprint (8.5 m/s).
    pub fn player_input(&self) -> player::PlayerInput {
        let run = self.actions.held(ActionId::Sprint);
        player::PlayerInput {
            forward: self.actions.axis(ActionId::MoveBack, ActionId::MoveForward),
            strafe: self.actions.axis(ActionId::MoveLeft, ActionId::MoveRight),
            run,
            sprint: run && self.actions.held(ActionId::Crouch),
            jump: self.actions.just_pressed(ActionId::Jump),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gwe_input::{Binding, BindingMap};
    use gwe_platform::Key;

    fn key_event(key: Key, pressed: bool) -> InputEvent {
        InputEvent::Key {
            key,
            pressed,
            repeat: false,
        }
    }

    #[test]
    fn controls_path_lives_in_appdata() {
        let path = controls_path("D:/Games/GlobalWarRust");
        assert!(path.ends_with(Path::new("appdata").join("controls.ltx")));
        assert!(path.to_string_lossy().contains("GlobalWarRust"));
    }

    #[test]
    fn player_input_follows_actions() {
        let mut input = AppInput::new(BindingMap::defaults());
        input.set_context(Context::Gameplay);
        assert_eq!(input.player_input(), player::PlayerInput::default());
        input.feed(&key_event(Key::KeyW, true));
        input.feed(&key_event(Key::ShiftLeft, true));
        input.feed(&key_event(Key::Space, true));
        let frame = input.player_input();
        assert_eq!(frame.forward, 1.0);
        assert_eq!(frame.strafe, 0.0);
        assert!(frame.run);
        assert!(!frame.sprint);
        assert!(frame.jump);
        // Shift + Ctrl (Crouch) adds the sprint tier.
        input.feed(&key_event(Key::ControlLeft, true));
        let sprint = input.player_input();
        assert!(sprint.run && sprint.sprint);
        input.feed(&key_event(Key::ControlLeft, false));
        let back_to_run = input.player_input();
        assert!(back_to_run.run && !back_to_run.sprint);
        // Jump is edge-triggered: next frame it is no longer set while the
        // key is still held.
        input.end_frame();
        let next = input.player_input();
        assert!(!next.jump);
        assert_eq!(next.forward, 1.0);
        // Rebind in memory: `S` no longer walks back once rebound to `KeyX`.
        input.clear();
        let mut rebound = AppInput::new(BindingMap::defaults());
        rebound.set_context(Context::Gameplay);
        // Rebinding is on `map`; check through a fresh layout.
        let mut map = BindingMap::defaults();
        map.rebind(
            ActionId::MoveBack,
            0,
            Binding::parse("KeyX").expect("KeyX"),
            Context::Gameplay,
        );
        let mut moved = AppInput::new(map);
        moved.set_context(Context::Gameplay);
        moved.feed(&key_event(Key::KeyS, true));
        assert_eq!(moved.player_input().forward, 0.0);
        moved.feed(&key_event(Key::KeyS, false));
        moved.feed(&key_event(Key::KeyX, true));
        assert_eq!(moved.player_input().forward, -1.0);
    }

    #[test]
    fn menu_actions_map_to_ui_keys() {
        let mut input = AppInput::new(BindingMap::defaults());
        input.set_context(Context::Menu);
        input.feed(&key_event(Key::ArrowDown, true));
        input.feed(&key_event(Key::Escape, true));
        let edges = input.ui_key_edges();
        assert!(edges.contains(&(UiKey::Down, true)));
        assert!(edges.contains(&(UiKey::Escape, true)));
        // Gameplay keys are not menu keys.
        assert_eq!(ui_key_for(ActionId::MoveForward), None);
        assert_eq!(ui_key_for(ActionId::UiBackTab), Some(UiKey::BackTab));
        // Enter in the menu is UiAccept, in gameplay it is unbound.
        input.end_frame();
        input.feed(&key_event(Key::Escape, false));
        input.end_frame();
        input.feed(&key_event(Key::Enter, true));
        assert!(input.just_pressed(ActionId::UiAccept));
        input.set_context(Context::Gameplay);
        input.clear();
        input.feed(&key_event(Key::Enter, true));
        assert!(!input.just_pressed(ActionId::UiAccept));
    }

    #[test]
    fn space_is_a_raw_menu_key_only_in_menu() {
        let mut input = AppInput::new(BindingMap::defaults());
        input.set_context(Context::Menu);
        input.feed(&key_event(Key::Space, true));
        let edges = input.ui_key_edges();
        assert!(edges.contains(&(UiKey::Space, true)));
        // Space is not `UiAccept` (it must not enter the game from a menu).
        assert!(!input.just_pressed(ActionId::UiAccept));
        input.end_frame();
        input.feed(&key_event(Key::Space, false));
        assert!(input.ui_key_edges().contains(&(UiKey::Space, false)));
        input.end_frame();
        // In Gameplay `Space` is `Jump`, never a menu key.
        input.clear();
        input.set_context(Context::Gameplay);
        input.feed(&key_event(Key::Space, true));
        assert!(input.player_input().jump);
        assert!(input.ui_key_edges().is_empty());
    }

    #[test]
    fn wheel_and_repeat_do_not_trigger_menu_keys() {
        let mut input = AppInput::new(BindingMap::defaults());
        input.set_context(Context::Menu);
        input.feed(&key_event(Key::ArrowUp, true));
        input.end_frame();
        // Auto-repeat of a held arrow key produces no new edge.
        input.feed(&InputEvent::Key {
            key: Key::ArrowUp,
            pressed: true,
            repeat: true,
        });
        assert!(input.ui_key_edges().is_empty());
        input.feed(&InputEvent::MouseWheel { delta_y: 1.0 });
        assert!(input.ui_key_edges().is_empty());
    }

    #[test]
    fn shared_rebind_applies_to_live_input() {
        let shared = SharedBindings::new(BindingMap::defaults());
        let mut input = AppInput::from_shared(shared.clone());
        input.set_context(Context::Gameplay);
        input.feed(&key_event(Key::Space, true));
        assert!(input.player_input().jump);
        input.end_frame();
        input.clear();
        // Lua-style rebind through the shared layout (Jump -> KeyJ).
        let mut map = shared.map();
        map.rebind(
            ActionId::Jump,
            0,
            gwe_input::Binding::parse("KeyJ").expect("KeyJ"),
            Context::Gameplay,
        );
        shared.replace_map(map);
        assert_eq!(shared.revision(), 1);
        input.sync_map();
        input.feed(&key_event(Key::Space, true));
        assert!(!input.player_input().jump, "old Space binding is gone");
        input.end_frame();
        input.feed(&key_event(Key::KeyJ, true));
        assert!(input.player_input().jump, "new KeyJ binding works live");
        input.end_frame();
        // Held actions are recomputed on a map change: KeyW held while
        // MoveForward is rebound to KeyX stops moving forward.
        input.clear();
        input.feed(&key_event(Key::KeyW, true));
        assert_eq!(input.player_input().forward, 1.0);
        let mut moved = shared.map();
        moved.rebind(
            ActionId::MoveForward,
            0,
            gwe_input::Binding::parse("KeyX").expect("KeyX"),
            Context::Gameplay,
        );
        shared.replace_map(moved);
        input.sync_map();
        assert_eq!(
            input.player_input().forward,
            0.0,
            "held KeyW is no longer MoveForward after the rebind"
        );
    }

    #[test]
    fn capture_swallows_next_press_and_reports_binding_name() {
        let shared = SharedBindings::new(BindingMap::defaults());
        let mut input = AppInput::from_shared(shared.clone());
        input.set_context(Context::Menu);
        assert!(shared.start_capture());
        // Releases and auto-repeats never complete a capture and never fire.
        input.feed(&key_event(Key::Escape, false));
        input.feed(&InputEvent::Key {
            key: Key::KeyJ,
            pressed: true,
            repeat: true,
        });
        assert!(shared.is_capturing());
        assert!(shared.take_captured().is_none());
        assert!(input.ui_key_edges().is_empty());
        input.feed(&key_event(Key::Escape, true));
        assert!(!shared.is_capturing());
        assert_eq!(shared.take_captured().as_deref(), Some("Escape"));
        // The captured Escape did not fire UiCancel (Escape leaves menus).
        assert!(!input.just_pressed(ActionId::UiCancel));
        assert!(input.ui_key_edges().is_empty());
        // Mouse capture reports Mouse0 and does not fire UI/game actions.
        assert!(shared.start_capture());
        input.set_context(Context::Gameplay);
        input.feed(&InputEvent::MouseButton {
            button: gwe_platform::MouseButton::Left,
            pressed: true,
        });
        assert_eq!(shared.take_captured().as_deref(), Some("Mouse0"));
        assert!(!input.player_input().jump);
    }
}
