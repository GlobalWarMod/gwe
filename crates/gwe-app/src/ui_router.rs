//! Window input routing for the Lua UI screen layer (plan 54 UI1).
//!
//! One ordering for every input event of the windowed loop:
//!
//! 1. system screens and the console — save / load menu, console, HUD and
//!    dialogue overlays (owned by the host before this router);
//! 2. the active modal and popup of the Lua UI screen;
//! 3. the focused widget of the Lua UI screen;
//! 4. player / gameplay input, cursor capture changes and the explicit exit.
//!
//! Steps 2–3 are the Lua UI screen: the router feeds the event to the screen
//! ([`UiScreenInput`]), reads the explicit [`UiActionResult::consumed`] flag
//! of the event result and decides what the host does next. `consumed` comes
//! from the UI tree's own input state — never from the number of Lua
//! listeners or whether a callback succeeded — so an event handled by a
//! widget never also closes the app, releases or acquires the cursor or
//! reaches player input.
//!
//! Mouse presses are paired with their release: a gesture consumed on press
//! stays consumed on release even when the pointer left the widget, so one
//! physical click performs one action and a release after a click on a field
//! never resumes the game.

use gwe_lua_api::UiActionResult;
use gwe_ui::{PointerButton, UiAction, UiEvent, UiKey};

/// The Lua UI screen layer as seen by the router (`LuaUiApp` in the window
/// loop, a `LuaApi` screen in tests).
pub trait UiScreenInput {
    /// Feeds one event into the active screen using its cached layout;
    /// `None` when there is no screen or the event could not be delivered.
    fn ui_event(&mut self, event: UiEvent) -> Option<UiActionResult>;
    /// Whether the active screen has an open modal.
    fn has_open_modal(&self) -> bool;
    /// Whether an `EditBox` / `ComboBox` owns the keyboard focus (or a
    /// `ComboBox` popup is open): the UI keeps the pointer (temporary
    /// measure of UI1 until text/focus routing lands in UI2).
    fn focus_holds_capture(&self) -> bool;
}

/// A window without a Lua UI screen (menu without `--ui-lua`): nothing
/// claims the input, only the explicit exit / click-to-enter paths apply.
pub struct NoUiScreen;

impl UiScreenInput for NoUiScreen {
    fn ui_event(&mut self, _event: UiEvent) -> Option<UiActionResult> {
        None
    }
    fn has_open_modal(&self) -> bool {
        false
    }
    fn focus_holds_capture(&self) -> bool {
        false
    }
}

/// Host state the router reads (it never mutates it).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RouteState {
    /// `--play`-like state: a player exists and gameplay can own the cursor.
    pub play: bool,
    /// Gameplay currently owns the cursor (mouse look / player input).
    pub captured: bool,
    /// A Lua UI screen is loaded (`--ui-lua`).
    pub ui_present: bool,
}

/// What the host does after the router handled one event.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RouteDecision {
    /// The event was handled by the UI layer: no gameplay input, no capture
    /// change and no exit.
    pub consumed: bool,
    /// Explicit exit: close the window (Escape that nothing claimed).
    pub exit: bool,
    /// Enter the game: acquire gameplay cursor capture.
    pub capture: bool,
    /// The UI keeps the pointer (a modal is open or a text field / list owns
    /// the keyboard): the host must not restore gameplay capture.
    pub hold_capture: bool,
}

/// Host panels that can own input above the gameplay (plan 75 M3).
///
/// A blocking panel (console, HUD inventory, dialogue) takes the keyboard,
/// pointer buttons and the wheel first: nothing reaches the gameplay action
/// state, the player or the weapon while it is open.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HostPanels {
    /// Console panel is open.
    pub console: bool,
    /// HUD inventory panel is open.
    pub hud_inventory: bool,
    /// Dialogue panel is open.
    pub dialog: bool,
}

impl HostPanels {
    /// `true` when at least one blocking host panel is open.
    pub fn blocks_gameplay(self) -> bool {
        self.console || self.hud_inventory || self.dialog
    }
}

/// Pairs mouse presses with their releases and applies the screen-layer
/// ordering (modal & popup → focused widget → host).
#[derive(Clone, Copy, Debug, Default)]
pub struct WindowInputRouter {
    /// Left-button press was consumed by the UI layer (paired with its
    /// release, so the whole gesture stays consumed).
    press_consumed: bool,
    left_down: bool,
    modal_press: bool,
}

impl WindowInputRouter {
    pub fn new() -> Self {
        Self::default()
    }

    /// Routes one key edge through the screen layer (modal & popup →
    /// focused widget) and decides whether it falls through to player input,
    /// cursor capture or the explicit exit.
    ///
    /// `key` is the key mapped to a `UiKey` by the binding layout. Release
    /// edges are forwarded to the screen but never claim the host.
    pub fn route_key<S: UiScreenInput + ?Sized>(
        &mut self,
        state: RouteState,
        key: UiKey,
        pressed: bool,
        ui: &mut S,
    ) -> RouteDecision {
        // Captured in game: keys belong to the player, the screen is not fed.
        if state.captured {
            return RouteDecision::default();
        }
        let result = if state.ui_present {
            ui.ui_event(UiEvent::Key { key, pressed })
        } else {
            None
        };
        if !pressed {
            return RouteDecision::default();
        }
        let consumed = result.as_ref().is_some_and(|result| result.consumed);
        let hold = ui.has_open_modal() || ui.focus_holds_capture();
        match key {
            UiKey::Escape => {
                if consumed {
                    // Claimed by a focused field / open list / modal: never
                    // reused for the explicit exit.
                    RouteDecision {
                        consumed: true,
                        hold_capture: hold,
                        ..Default::default()
                    }
                } else {
                    // Explicit exit: nothing in the UI layer claimed Escape.
                    RouteDecision {
                        exit: true,
                        hold_capture: hold,
                        ..Default::default()
                    }
                }
            }
            UiKey::Enter => {
                if consumed {
                    RouteDecision {
                        consumed: true,
                        hold_capture: hold,
                        ..Default::default()
                    }
                } else if state.play && state.ui_present && !hold {
                    // Enter with nothing focused enters the game (capture).
                    RouteDecision {
                        capture: true,
                        ..Default::default()
                    }
                } else {
                    RouteDecision {
                        hold_capture: hold,
                        ..Default::default()
                    }
                }
            }
            _ => RouteDecision {
                consumed,
                hold_capture: hold,
                ..Default::default()
            },
        }
    }

    /// Routes one pointer button event through the screen layer.
    ///
    /// The press is paired with its release: a gesture consumed on press
    /// stays consumed on release even if the pointer left the widget. A left
    /// release enters a paused `--play` game only when the UI layer did not
    /// claim the gesture (empty click) or the release clicked a widget, and
    /// never while a modal or a focused field / list keeps the pointer.
    pub fn route_pointer<S: UiScreenInput + ?Sized>(
        &mut self,
        state: RouteState,
        button: PointerButton,
        pressed: bool,
        ui: &mut S,
    ) -> RouteDecision {
        // Captured in game: buttons are gameplay actions.
        if state.captured {
            return RouteDecision::default();
        }
        let left = button == PointerButton::Left;
        if !state.ui_present {
            // No screen: a click in the menu enters a paused `--play` game.
            if left && pressed && state.play {
                return RouteDecision {
                    capture: true,
                    ..Default::default()
                };
            }
            return RouteDecision::default();
        }
        if left && pressed {
            self.modal_press = ui.has_open_modal();
        }
        let result = ui.ui_event(if pressed {
            UiEvent::PointerDown { button }
        } else {
            UiEvent::PointerUp { button }
        });
        let consumed = result.as_ref().is_some_and(|result| result.consumed);
        let hold = ui.has_open_modal() || ui.focus_holds_capture();
        if pressed {
            if left {
                self.left_down = true;
                self.press_consumed = consumed;
            }
            return RouteDecision {
                consumed,
                hold_capture: hold,
                ..Default::default()
            };
        }
        // Release: pair with the press of the same gesture.
        let matched = left && std::mem::take(&mut self.left_down);
        let gesture_consumed = if left {
            let paired = consumed || self.press_consumed;
            self.press_consumed = false;
            paired
        } else {
            consumed
        };
        if !left {
            return RouteDecision {
                consumed: gesture_consumed,
                hold_capture: hold,
                ..Default::default()
            };
        }
        let clicked = result.as_ref().is_some_and(|result| {
            result
                .actions
                .iter()
                .any(|event| matches!(event.action, UiAction::Click(_)))
        });
        // A callback may close the modal or arm binding capture synchronously.
        // Its release still belongs to the old layer, even after it vanished.
        let capture = matched && !std::mem::take(&mut self.modal_press) && state.play
            && !hold && (clicked || !gesture_consumed);
        RouteDecision {
            consumed: gesture_consumed && !capture,
            exit: false,
            capture,
            hold_capture: hold,
        }
    }
}
