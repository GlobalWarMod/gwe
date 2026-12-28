//! Per-frame action state: `held`, `just_pressed`, `just_released`.
//!
//! [`ActionState`] consumes raw [`InputEvent`]s plus the current
//! [`BindingMap`] and [`Context`] and exposes semantic [`ActionId`] state.
//! Auto-repeat presses are ignored (a held key never re-triggers
//! `just_pressed`); edge flags live until [`ActionState::end_frame`].
//!
//! Continuous movement actions ([`is_continuous`]) follow the current
//! modifier set on every event. One-shot commands latch the resolution of
//! the physical press of their input: releasing or pressing a modifier while
//! the main button stays held never produces a new impulse on that hold.

use std::collections::{BTreeSet, HashMap, HashSet};

use gwe_platform::{InputEvent, Key};

use crate::action::{ActionId, Context};
use crate::binding::{BindingInput, Modifiers};
use crate::map::BindingMap;

/// Live action state of the current frame.
///
/// Raw held inputs (keys / mouse buttons) are tracked to derive the active
/// modifier set; actions are recomputed after every press/release in the
/// current [`Context`]. Callers must call [`ActionState::end_frame`] once per
/// frame to clear the edge flags.
#[derive(Clone, Debug)]
pub struct ActionState {
    context: Context,
    raw: HashSet<BindingInput>,
    /// One-shot actions resolved by the physical press of each raw input;
    /// kept until that input is released or the context/map is rebuilt.
    latched: HashMap<BindingInput, Vec<ActionId>>,
    held: BTreeSet<ActionId>,
    just_pressed: BTreeSet<ActionId>,
    just_released: BTreeSet<ActionId>,
    // Per-event edges for the host (frame flags deliberately persist longer).
    pressed_now: Vec<ActionId>,
    wheel_remainder: f64,
}

/// Actions that follow the current modifier set on every event (movement
/// axes and held movement modifiers). Every other action is a one-shot
/// command whose press resolution is latched until its input is released.
pub(crate) fn is_continuous(action: ActionId) -> bool {
    matches!(
        action,
        ActionId::MoveForward
            | ActionId::MoveBack
            | ActionId::MoveLeft
            | ActionId::MoveRight
            | ActionId::Sprint
            | ActionId::Crouch
    )
}

impl Default for ActionState {
    fn default() -> Self {
        Self::new(Context::Gameplay)
    }
}

impl ActionState {
    /// Fresh state in `context` with nothing held.
    pub fn new(context: Context) -> Self {
        Self {
            context,
            raw: HashSet::new(),
            latched: HashMap::new(),
            held: BTreeSet::new(),
            just_pressed: BTreeSet::new(),
            just_released: BTreeSet::new(),
            pressed_now: Vec::new(),
            wheel_remainder: 0.0,
        }
    }

    /// Context the state is currently evaluated in.
    pub fn context(&self) -> Context {
        self.context
    }

    /// Switches the context; on a change the held actions are recomputed from
    /// the still-held raw inputs without producing any edges. The one-shot
    /// press latch is reset, so every still-held input is re-resolved against
    /// the new context and the current modifiers.
    pub fn set_context(&mut self, context: Context, map: &BindingMap) {
        if self.context == context {
            return;
        }
        self.context = context;
        self.wheel_remainder = 0.0;
        self.pressed_now.clear();
        self.just_pressed.clear();
        self.just_released.clear();
        self.rebuild_latch(map);
        self.held = self.compute_held(map);
    }

    /// Processes platform `events` in `context` (switching context when it
    /// differs from the current one). Only key presses/releases, mouse button
    /// presses/releases and wheel notches are consumed; auto-repeat presses
    /// are ignored.
    pub fn update(&mut self, events: &[InputEvent], map: &BindingMap, context: Context) {
        self.set_context(context, map);
        for event in events {
            self.pressed_now.clear();
            match event {
                InputEvent::Key {
                    key,
                    pressed,
                    repeat,
                } => {
                    if *repeat {
                        // Auto-repeat is not a new press.
                        continue;
                    }
                    self.on_button(BindingInput::Key(*key), *pressed, map);
                }
                InputEvent::MouseButton { button, pressed } => {
                    self.on_button(BindingInput::Mouse(*button), *pressed, map);
                }
                InputEvent::MouseWheel { delta_y } => {
                    // `gwe-platform`: positive `delta_y` scrolls content down
                    // (the wheel is rolled towards the user) = `WheelDown`.
                    if !delta_y.is_finite() {
                        continue;
                    }
                    // Preserve fractions across render frames. Bound work for a
                    // single OS event even if a device sends an extreme delta.
                    let total = self.wheel_remainder + delta_y.clamp(-32.0, 32.0);
                    let count = (total.abs() + 1e-7).floor() as u32;
                    self.wheel_remainder = total - count as f64 * total.signum();
                    let input = if total > 0.0 { BindingInput::WheelDown } else { BindingInput::WheelUp };
                    for _ in 0..count {
                        self.on_wheel(input, map);
                    }
                }
                _ => {}
            }
        }
    }

    /// Clears the edge flags (`just_pressed` / `just_released`); call once per
    /// frame after reading input. `held` is kept.
    pub fn end_frame(&mut self) {
        self.just_pressed.clear();
        self.just_released.clear();
        self.pressed_now.clear();
    }

    /// Newly pressed actions for the last raw event. Wheel notches can repeat.
    pub fn pressed_now(&self) -> &[ActionId] {
        &self.pressed_now
    }

    /// Drops every held input and all edge flags (focus loss, pause, ...).
    pub fn clear(&mut self) {
        self.raw.clear();
        self.wheel_remainder = 0.0;
        self.pressed_now.clear();
        self.latched.clear();
        self.held.clear();
        self.just_pressed.clear();
        self.just_released.clear();
    }

    /// Recomputes the held actions from the still-held raw inputs against
    /// `map` without changing the context (runtime rebinding via the controls
    /// screen). Current-frame edge flags are kept; the one-shot press latch
    /// is reset like on a context change.
    pub fn refresh_bindings(&mut self, map: &BindingMap) {
        self.rebuild_latch(map);
        self.held = self.compute_held(map);
    }

    /// `true` while `action` is held down.
    pub fn held(&self, action: ActionId) -> bool {
        self.held.contains(&action)
    }

    /// `true` when `action` went down this frame (never on auto-repeat).
    pub fn just_pressed(&self, action: ActionId) -> bool {
        self.just_pressed.contains(&action)
    }

    /// `true` when `action` was released this frame.
    pub fn just_released(&self, action: ActionId) -> bool {
        self.just_released.contains(&action)
    }

    /// `true` when any of `actions` was pressed this frame.
    pub fn just_pressed_any(&self, actions: &[ActionId]) -> bool {
        actions.iter().any(|action| self.just_pressed(*action))
    }

    /// Actions held right now (in [`ActionId::ALL`] order).
    pub fn held_actions(&self) -> impl Iterator<Item = ActionId> + '_ {
        self.held.iter().copied()
    }

    /// Actions pressed this frame (in [`ActionId::ALL`] order).
    pub fn just_pressed_actions(&self) -> impl Iterator<Item = ActionId> + '_ {
        self.just_pressed.iter().copied()
    }

    /// Actions released this frame (in [`ActionId::ALL`] order).
    pub fn just_released_actions(&self) -> impl Iterator<Item = ActionId> + '_ {
        self.just_released.iter().copied()
    }

    /// `-1.0` when `negative` is held, `+1.0` when `positive` is held (net
    /// axis value in `-1..=1`, `0.0` when neither/both are held).
    pub fn axis(&self, negative: ActionId, positive: ActionId) -> f32 {
        let pos = if self.held(positive) { 1.0 } else { 0.0 };
        let neg = if self.held(negative) { 1.0 } else { 0.0 };
        pos - neg
    }

    fn modifiers(&self) -> Modifiers {
        let key = |k: Key| self.raw.contains(&BindingInput::Key(k));
        Modifiers {
            shift: key(Key::ShiftLeft) || key(Key::ShiftRight),
            ctrl: key(Key::ControlLeft) || key(Key::ControlRight),
            alt: key(Key::AltLeft) || key(Key::AltRight),
        }
    }

    fn compute_held(&self, map: &BindingMap) -> BTreeSet<ActionId> {
        let modifiers = self.modifiers();
        let mut held = BTreeSet::new();
        for input in &self.raw {
            for action in map.actions_for(input, modifiers, self.context) {
                if is_continuous(action) {
                    held.insert(action);
                }
            }
            if let Some(latched) = self.latched.get(input) {
                held.extend(latched.iter().copied());
            }
        }
        held
    }

    /// One-shot actions resolved by `input` in the current context.
    fn one_shot_for(
        &self,
        input: &BindingInput,
        modifiers: Modifiers,
        map: &BindingMap,
    ) -> Vec<ActionId> {
        map.actions_for(input, modifiers, self.context)
            .into_iter()
            .filter(|action| !is_continuous(*action))
            .collect()
    }

    /// Rebuilds the one-shot latch for the still-held inputs from the current
    /// context, layout and modifiers without producing any edges.
    fn rebuild_latch(&mut self, map: &BindingMap) {
        let modifiers = self.modifiers();
        let mut latched = HashMap::new();
        for input in &self.raw {
            let actions = self.one_shot_for(input, modifiers, map);
            if !actions.is_empty() {
                latched.insert(*input, actions);
            }
        }
        self.latched = latched;
    }

    fn on_button(&mut self, input: BindingInput, pressed: bool, map: &BindingMap) {
        if pressed {
            if !self.raw.insert(input) {
                // Already held: duplicate press (or auto-repeat) is not a new
                // edge and keeps the existing latch.
                return;
            }
            // Latch the one-shot resolution of the physical press; later
            // modifier changes do not produce a new command on this hold.
            let modifiers = self.modifiers();
            let actions = self.one_shot_for(&input, modifiers, map);
            if actions.is_empty() {
                self.latched.remove(&input);
            } else {
                self.latched.insert(input, actions);
            }
        } else if !self.raw.remove(&input) {
            // Release of something not held: forget it.
            return;
        } else {
            self.latched.remove(&input);
        }
        let held = self.compute_held(map);
        for action in &held {
            if !self.held.contains(action) {
                self.just_pressed.insert(*action);
                self.pressed_now.push(*action);
            }
        }
        for action in &self.held {
            if !held.contains(action) {
                self.just_released.insert(*action);
            }
        }
        self.held = held;
    }

    /// A wheel notch is a single-frame pulse: pressed and released at once,
    /// never held.
    fn on_wheel(&mut self, input: BindingInput, map: &BindingMap) {
        let modifiers = self.modifiers();
        for action in map.actions_for(&input, modifiers, self.context) {
            self.just_pressed.insert(action);
            self.pressed_now.push(action);
            self.just_released.insert(action);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gwe_platform::MouseButton;

    use crate::binding::Binding;

    fn key(key: Key, pressed: bool) -> InputEvent {
        InputEvent::Key {
            key,
            pressed,
            repeat: false,
        }
    }

    fn repeat_key(key: Key) -> InputEvent {
        InputEvent::Key {
            key,
            pressed: true,
            repeat: true,
        }
    }

    fn button(button: MouseButton, pressed: bool) -> InputEvent {
        InputEvent::MouseButton { button, pressed }
    }

    #[test]
    fn primary_and_alternate_bindings_both_trigger() {
        let map = BindingMap::defaults();
        let mut state = ActionState::new(Context::Gameplay);
        // Primary `KeyW`.
        state.update(&[key(Key::KeyW, true)], &map, Context::Gameplay);
        assert!(state.held(ActionId::MoveForward));
        assert!(state.just_pressed(ActionId::MoveForward));
        assert!(!state.just_released(ActionId::MoveForward));
        state.update(&[key(Key::KeyW, false)], &map, Context::Gameplay);
        assert!(!state.held(ActionId::MoveForward));
        assert!(state.just_released(ActionId::MoveForward));
        state.end_frame();
        assert!(!state.just_pressed(ActionId::MoveForward));
        assert!(!state.just_released(ActionId::MoveForward));
        // Alternate `ArrowUp` (slot 1) triggers the same action.
        state.update(&[key(Key::ArrowUp, true)], &map, Context::Gameplay);
        assert!(state.held(ActionId::MoveForward));
        assert!(state.just_pressed(ActionId::MoveForward));
        // Sprint has two bindings too (left + right Shift).
        state.end_frame();
        state.update(&[key(Key::ShiftRight, true)], &map, Context::Gameplay);
        assert!(state.held(ActionId::Sprint));
        assert!(state.just_pressed(ActionId::Sprint));
    }

    #[test]
    fn one_key_can_hold_two_actions() {
        let map = BindingMap::defaults();
        let mut state = ActionState::new(Context::Gameplay);
        state.update(&[key(Key::KeyE, true)], &map, Context::Gameplay);
        assert!(state.held(ActionId::Interact));
        assert!(state.held(ActionId::Use));
        assert_eq!(
            map.actions_for(
                &BindingInput::Key(Key::KeyE),
                Modifiers::NONE,
                Context::Gameplay
            ),
            [ActionId::Interact, ActionId::Use]
        );
        state.update(&[key(Key::KeyE, false)], &map, Context::Gameplay);
        assert!(!state.held(ActionId::Interact));
        assert!(!state.held(ActionId::Use));
        assert!(state.just_released(ActionId::Interact));
        assert!(state.just_released(ActionId::Use));
    }

    #[test]
    fn repeat_presses_do_not_retrigger() {
        let map = BindingMap::defaults();
        let mut state = ActionState::new(Context::Gameplay);
        state.update(&[key(Key::Space, true)], &map, Context::Gameplay);
        assert!(state.just_pressed(ActionId::Jump));
        state.end_frame();
        // Auto-repeat while held: no new edge, still held.
        state.update(&[repeat_key(Key::Space)], &map, Context::Gameplay);
        assert!(!state.just_pressed(ActionId::Jump));
        assert!(state.held(ActionId::Jump));
        assert!(!state.just_released(ActionId::Jump));
        // Duplicate press without repeat flag also produces no edge.
        state.update(&[key(Key::Space, true)], &map, Context::Gameplay);
        assert!(!state.just_pressed(ActionId::Jump));
        state.update(&[key(Key::Space, false)], &map, Context::Gameplay);
        assert!(!state.held(ActionId::Jump));
        assert!(state.just_released(ActionId::Jump));
        assert!(state.just_pressed_any(&[ActionId::Jump]) == false);
    }

    #[test]
    fn held_state_persists_between_frames() {
        let map = BindingMap::defaults();
        let mut state = ActionState::new(Context::Gameplay);
        state.update(&[key(Key::KeyW, true)], &map, Context::Gameplay);
        state.end_frame();
        // Next frame: no events, W still held.
        state.update(&[], &map, Context::Gameplay);
        assert!(state.held(ActionId::MoveForward));
        assert!(!state.just_pressed(ActionId::MoveForward));
        state.end_frame();
        state.update(&[], &map, Context::Gameplay);
        assert!(state.held(ActionId::MoveForward));
        // Axis: forward 1, strafe 0; add D for a diagonal.
        assert_eq!(state.axis(ActionId::MoveBack, ActionId::MoveForward), 1.0);
        assert_eq!(state.axis(ActionId::MoveLeft, ActionId::MoveRight), 0.0);
        state.update(&[key(Key::KeyD, true)], &map, Context::Gameplay);
        assert_eq!(state.axis(ActionId::MoveLeft, ActionId::MoveRight), 1.0);
        // Opposite keys cancel out.
        state.update(&[key(Key::KeyA, true)], &map, Context::Gameplay);
        assert_eq!(state.axis(ActionId::MoveLeft, ActionId::MoveRight), 0.0);
        // clear() drops held state (pause / focus loss).
        state.clear();
        assert!(!state.held(ActionId::MoveForward));
        assert!(!state.held(ActionId::MoveRight));
    }

    #[test]
    fn modifiers_affect_matching() {
        let map = BindingMap::defaults();
        let mut state = ActionState::new(Context::Menu);
        // Shift+Tab in a menu: UiBackTab only.
        state.update(
            &[key(Key::ShiftLeft, true), key(Key::Tab, true)],
            &map,
            Context::Menu,
        );
        assert!(state.just_pressed(ActionId::UiBackTab));
        assert!(!state.held(ActionId::UiTab));
        state.update(&[key(Key::Tab, false)], &map, Context::Menu);
        state.end_frame();
        // Shift alone is Sprint in gameplay; W still moves forward.
        let mut game = ActionState::new(Context::Gameplay);
        game.update(
            &[key(Key::ShiftLeft, true), key(Key::KeyW, true)],
            &map,
            Context::Gameplay,
        );
        assert!(game.held(ActionId::Sprint));
        assert!(game.held(ActionId::MoveForward));
        // In a menu Shift is not a modifier for plain W navigation.
        assert_eq!(
            map.actions_for(&BindingInput::Key(Key::KeyW), Modifiers::shift(), Context::Menu),
            [ActionId::UiUp]
        );
    }

    #[test]
    fn context_switch_pause_vs_cancel_and_recompute() {
        let map = BindingMap::defaults();
        let mut state = ActionState::new(Context::Gameplay);
        // Escape in gameplay → Pause.
        state.update(&[key(Key::Escape, true)], &map, Context::Gameplay);
        assert!(state.just_pressed(ActionId::Pause));
        assert!(!state.held(ActionId::UiCancel));
        state.update(&[key(Key::Escape, false)], &map, Context::Gameplay);
        state.end_frame();
        // Escape in a menu → UiCancel (+ Pause, UiCancel first by priority).
        state.update(&[key(Key::Escape, true)], &map, Context::Menu);
        assert!(state.just_pressed(ActionId::UiCancel));
        assert_eq!(state.context(), Context::Menu);
        // Switching mid-hold recomputes held without emitting edges:
        // holding W moves forward in gameplay, navigates up in a menu.
        let mut state = ActionState::new(Context::Gameplay);
        state.update(&[key(Key::KeyW, true)], &map, Context::Gameplay);
        assert!(state.held(ActionId::MoveForward));
        state.end_frame();
        state.set_context(Context::Menu, &map);
        assert!(!state.held(ActionId::MoveForward));
        assert!(state.held(ActionId::UiUp));
        assert!(!state.just_pressed(ActionId::UiUp));
        state.set_context(Context::Gameplay, &map);
        assert!(state.held(ActionId::MoveForward));
        assert!(state.held_actions().any(|a| a == ActionId::MoveForward));
    }

    #[test]
    fn mouse_buttons_and_wheel_produce_states() {
        let map = BindingMap::defaults();
        let mut state = ActionState::new(Context::Gameplay);
        state.update(&[button(MouseButton::Left, true)], &map, Context::Gameplay);
        assert!(state.held(ActionId::Fire));
        assert!(state.just_pressed(ActionId::Fire));
        state.update(&[button(MouseButton::Left, false)], &map, Context::Gameplay);
        assert!(!state.held(ActionId::Fire));
        assert!(state.just_released(ActionId::Fire));
        // Wheel notch on a custom binding pulses pressed+released in one frame
        // (`gwe-platform`: negative `delta_y` = wheel rolled away = `WheelUp`).
        let mut custom = BindingMap::defaults();
        custom.add_binding(
            ActionId::Reload,
            Binding::with_modifiers(BindingInput::WheelUp, Modifiers::NONE),
            0,
            Context::Gameplay,
        );
        state.end_frame();
        state.update(&[InputEvent::MouseWheel { delta_y: -1.0 }], &custom, Context::Gameplay);
        assert!(state.just_pressed(ActionId::Reload));
        assert!(state.just_released(ActionId::Reload));
        assert!(!state.held(ActionId::Reload));
        state.end_frame();
        assert!(!state.just_pressed(ActionId::Reload));
    }

    #[test]
    fn runtime_rebind_changes_the_state() {
        let mut map = BindingMap::defaults();
        let mut state = ActionState::new(Context::Gameplay);
        map.rebind(
            ActionId::Jump,
            0,
            Binding::parse("KeyJ").expect("J"),
            Context::Gameplay,
        );
        state.update(&[key(Key::Space, true)], &map, Context::Gameplay);
        assert!(!state.held(ActionId::Jump));
        state.update(&[key(Key::Space, false)], &map, Context::Gameplay);
        state.update(&[key(Key::KeyJ, true)], &map, Context::Gameplay);
        assert!(state.held(ActionId::Jump));
        assert!(state.just_pressed(ActionId::Jump));
        // Unbinding removes the action from the state.
        map.unbind_all(ActionId::Jump, Context::Gameplay);
        state.update(&[key(Key::KeyJ, false)], &map, Context::Gameplay);
        assert!(!state.held(ActionId::Jump));
        state.update(&[key(Key::KeyJ, true)], &map, Context::Gameplay);
        assert!(!state.held(ActionId::Jump));
    }

    #[test]
    fn unrelated_events_are_ignored() {
        let map = BindingMap::defaults();
        let mut state = ActionState::new(Context::Gameplay);
        state.update(
            &[
                InputEvent::Resized {
                    width: 800,
                    height: 600,
                },
                InputEvent::Focused(true),
                InputEvent::MouseMoved { x: 10.0, y: 20.0 },
                InputEvent::MouseDelta { dx: 2.0, dy: -1.0 },
                InputEvent::CursorCaptureChanged { captured: true },
            ],
            &map,
            Context::Gameplay,
        );
        assert_eq!(state.held_actions().count(), 0);
        assert_eq!(state.just_pressed_actions().count(), 0);
        // Release without a press is harmless.
        state.update(&[key(Key::KeyW, false)], &map, Context::Gameplay);
        assert!(!state.held(ActionId::MoveForward));
        assert!(!state.just_released(ActionId::MoveForward));
    }

    #[test]
    fn refresh_bindings_recomputes_held_for_new_map() {
        let map = BindingMap::defaults();
        let mut state = ActionState::new(Context::Gameplay);
        state.update(&[key(Key::Space, true)], &map, Context::Gameplay);
        assert!(state.held(ActionId::Jump));
        let mut rebound = BindingMap::defaults();
        rebound.rebind(
            ActionId::Jump,
            0,
            Binding::parse("KeyJ").expect("KeyJ"),
            Context::Gameplay,
        );
        state.refresh_bindings(&rebound);
        assert!(!state.held(ActionId::Jump));
        state.clear();
        state.update(&[key(Key::KeyJ, true)], &rebound, Context::Gameplay);
        assert!(state.held(ActionId::Jump));
        assert!(state.held_actions().any(|a| a == ActionId::Jump));
    }
}
