//! Window-local input ownership. Only the current surface, focused window and
//! top layer may admit gameplay commands.
use super::{host_panels, save_ui, should_restore_capture, ui_router, WindowUiSink, WindowedState};
use gwe_input::{ActionId, Context};
use gwe_platform::{InputEvent, WindowRef};
use gwe_ui::{UiEvent, UiKey};

/// The frame is stretched from the fixed primary target to the full physical
/// client area. OS cursor coordinates are already physical pixels.
fn map_cursor(cursor: [f64; 2], client: (u32, u32), target: (u32, u32)) -> Option<UiEvent> {
    if client.0 == 0 || client.1 == 0 || target.0 == 0 || target.1 == 0 {
        return None;
    }
    let x = (cursor[0] * f64::from(target.0) / f64::from(client.0)) as f32;
    let y = (cursor[1] * f64::from(target.1) / f64::from(client.1)) as f32;
    (x.is_finite() && y.is_finite()).then_some(UiEvent::PointerMove { x, y })
}

impl WindowedState {
    fn viewport(&self) -> [f32; 2] {
        let (w, h) = self.renderer.primary_size();
        [w.max(1) as f32, h.max(1) as f32]
    }

    pub(super) fn drop_ui_gesture(&mut self) {
        self.input.cursor = None;
        self.router = ui_router::WindowInputRouter::new();
        let viewport = self.viewport();
        if let Some(ui) = self.ui_lua.as_mut() {
            ui.send_save_menu_event(viewport, UiEvent::FocusLost);
            ui.send_dialog_event(viewport, UiEvent::FocusLost);
            ui.send_hud_event(viewport, UiEvent::FocusLost);
            ui.send_event(viewport, UiEvent::FocusLost);
        }
    }

    pub(super) fn cancel_local_input(&mut self) {
        self.input.clear();
        if let Some(pl) = self.player.as_mut() {
            pl.set_pending_jump(false);
            pl.controller.reset_jump_hold();
            pl.controller.set_jump_buffer(0.);
        }
        if let Some(weapon) = self.weapon.as_mut() {
            weapon.cancel_input();
        }
    }

    fn layer_blocks_input(&self) -> bool {
        !self.input.focused || self.surface.is_none() || self.input_layer_open()
    }

    pub(super) fn input_layer_open(&self) -> bool {
        let panels = host_panels(self);
        let lua = self.ui_lua.as_ref();
        !should_restore_capture(
            true,
            panels.console,
            save_ui::menu_is_open(self)
                || panels.blocks_gameplay()
                || lua.is_some_and(|ui| ui.has_open_modal() || ui.is_capturing_input()),
            lua.is_some_and(|ui| ui.focus_holds_capture()),
        )
    }

    /// Re-evaluate the same policy for focus, console, overlays and redraw.
    /// A failed OS grab remains paused until another real focus or user event.
    pub(super) fn reconcile_input(&mut self, win: &WindowRef, retry: bool) -> Result<(), String> {
        let blocked = self.layer_blocks_input();
        let changed = self.input.blocked != blocked;
        let desired = self.cursor_capture_wanted && !blocked;
        let old = self.input.captured;
        self.input.blocked = blocked;
        if !desired && win.is_cursor_captured() {
            win.set_cursor_capture(false);
        } else if desired && (retry || changed) && !win.is_cursor_captured() {
            win.set_cursor_capture(true);
        }
        self.input.captured = desired && win.is_cursor_captured();
        if changed || old != self.input.captured {
            if !self.input.captured {
                let reason = if !self.input.focused {
                    "focus"
                } else if self.surface.is_none() {
                    "surface"
                } else if self.console.visible() {
                    "console"
                } else if save_ui::menu_is_open(self) {
                    "menu"
                } else if blocked {
                    "overlay"
                } else {
                    "capture"
                };
                self.revoke_owner_input(reason)?;
            }
            self.cancel_local_input();
            self.router = ui_router::WindowInputRouter::new();
        }
        self.input.paused =
            blocked || ((self.playing() || self.free_cam.is_some()) && !self.input.captured);
        Ok(())
    }

    pub(super) fn update_pointer(&mut self, client: (u32, u32)) {
        if self.input.captured || !self.input.focused || self.console.visible() {
            return;
        }
        let Some(event) = self
            .input
            .cursor
            .and_then(|pos| map_cursor(pos, client, self.renderer.primary_size()))
        else {
            return;
        };
        let viewport = self.viewport();
        if let Some(ui) = self.ui_lua.as_mut() {
            if ui.save_menu_open() {
                ui.send_save_menu_event(viewport, event);
            } else if !ui.is_capturing_input()
                && !ui.send_dialog_event(viewport, event)
                && !ui.send_hud_event(viewport, event)
            {
                ui.send_event(viewport, event);
            }
        }
    }

    /// Called only directly after feeding this device event in gameplay.
    pub(super) fn apply_host_command(&mut self, win: &WindowRef) -> Result<bool, String> {
        if self.input.input.pressed_now().contains(&ActionId::Pause) {
            self.cursor_capture_wanted = false;
        } else if self
            .input
            .input
            .pressed_now()
            .contains(&ActionId::Inventory)
            && self.ui_lua.as_ref().is_some_and(|ui| ui.has_hud())
        {
            let viewport = self.viewport();
            if let Some(ui) = self.ui_lua.as_mut() {
                ui.send_hud_key(viewport, UiKey::Tab, true, false);
            }
        } else {
            return Ok(false);
        }
        self.reconcile_input(win, false)?;
        Ok(true)
    }

    /// Keyboard, mouse and wheel bindings share one menu route. Stop at
    /// ownership changes so a wheel burst cannot accept a second screen.
    pub(super) fn route_menu_keys(
        &mut self,
        play: bool,
        win: &WindowRef,
    ) -> ui_router::RouteDecision {
        let state = ui_router::RouteState {
            play: play && self.playing(),
            captured: self.input.captured,
            ui_present: self.ui_lua.is_some(),
        };
        let viewport = self.viewport();
        let mut result = ui_router::RouteDecision::default();
        for (key, pressed) in self.input.ui_key_edges() {
            let decision = match self.ui_lua.as_mut() {
                Some(ui) => self.router.route_key(
                    state,
                    key,
                    pressed,
                    &mut WindowUiSink { app: ui, viewport },
                ),
                None => self
                    .router
                    .route_key(state, key, pressed, &mut ui_router::NoUiScreen),
            };
            result.consumed |= decision.consumed;
            result.exit |= decision.exit;
            if decision.capture && !self.layer_blocks_input() {
                self.cursor_capture_wanted = true;
                win.set_cursor_capture(true);
                self.input.captured = win.is_cursor_captured();
                self.input.paused = !self.input.captured;
                result.capture = self.input.captured;
            }
            if decision.exit || decision.capture || decision.consumed || decision.hold_capture {
                break;
            }
        }
        self.input.end_frame();
        result
    }

    pub(super) fn menu_device(
        &mut self,
        event: &InputEvent,
        play: bool,
        win: &WindowRef,
    ) -> ui_router::RouteDecision {
        self.input.set_context(Context::Menu);
        self.input.feed(event);
        self.route_menu_keys(play, win)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn cursor_uses_physical_surface_to_primary_transform() {
        for size in [(1920, 1080), (1280, 720), (1600, 1200), (2560, 1440)] {
            let pos = [size.0 as f64 / 2., size.1 as f64 / 2.];
            let Some(UiEvent::PointerMove { x, y }) = map_cursor(pos, size, (1280, 720)) else {
                panic!()
            };
            assert_eq!([x, y], [640., 360.]);
        }
        assert!(map_cursor([1., 2.], (0, 720), (1280, 720)).is_none());
        assert!(map_cursor([1., f64::NAN], (1280, 720), (1280, 720)).is_none());
    }
}
