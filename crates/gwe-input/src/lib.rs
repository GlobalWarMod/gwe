//! `gwe-input` — semantic input actions, rebindable bindings and action state
//! (roadmap D20, wave 13B).
//!
//! Game and UI code never read raw [`gwe_platform::Key`] values: they read
//! [`ActionId`] states from [`ActionState`], which resolves platform
//! [`gwe_platform::InputEvent`]s through a [`BindingMap`] in the current
//! [`Context`].
//!
//! * [`ActionId`] — semantic actions (`move_forward`, `jump`, `ui_accept`, ...).
//! * [`Context`] — [`Context::Gameplay`] and [`Context::Menu`] binding tables.
//! * [`Binding`] / [`BindingInput`] / [`Modifiers`] — key, mouse button or wheel
//!   plus optional Shift/Ctrl/Alt modifiers; text form `Shift+KeyW`.
//! * [`BindingMap`] — several bindings per action (slot 0 = primary, slot 1 =
//!   alternate, ...), priorities for many actions on one key, conflict
//!   queries ([`BindingMap::conflicts_for`]), runtime [`BindingMap::rebind`],
//!   LTX persistence (`controls.ltx`) and the default layout
//!   ([`BindingMap::defaults`]).
//! * [`ActionState`] — per-frame `held` / `just_pressed` / `just_released`
//!   (auto-repeat ignored, [`ActionState::end_frame`] clears edges) and
//!   [`ActionState::axis`] for movement.
//!
//! The crate is pure Rust with no window dependency: it only needs the
//! platform event types from `gwe-platform`.

mod action;
mod binding;
mod error;
mod map;
pub mod registry;
mod state;

pub use registry::{action_value, ActionDef, ContextDef, InputGroupDef, InputRegistries};

pub use action::{ActionId, Context};
pub use binding::{
    key_name, mouse_name, parse_key_name, Binding, BindingInput, Modifiers,
};
pub use error::InputError;
pub use map::{
    parse_bind_spec, BindSpec, BindingEntry, BindingMap, BindingSlot, DEFAULT_PRIORITY,
};
pub use state::ActionState;
