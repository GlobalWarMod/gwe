//! Lua input bindings (`gwe.input.*`, wave 14B).
//!
//! # Model
//!
//! * [`SharedInput`] is the one live binding layout shared between the
//!   application's [`crate::LuaApi`]-side layer and `gwe-app`'s `AppInput`:
//!   a [`BindingMap`], a monotonic revision (bumped on every layout change so
//!   the app knows to refresh its cached map / held actions), the current
//!   [`Context`] and the key-capture state.
//! * [`LuaInput`] is the host-side handle owned by `LuaApi`: it delivers
//!   completed key captures to the Lua callback registered with
//!   `gwe.input.capture_key(cb)` (`gwe.input._deliver(binding_name)`).
//! * The Lua surface (wrappers live in `prelude.rs`, natives in `natives.rs`):
//!
//! | Lua | Meaning |
//! |---|---|
//! | `gwe.input.actions()` | array `{ name, context, ui }` of every action |
//! | `gwe.input.bindings(action[, context])` | canonical binding names by slot |
//! | `gwe.input.entries([context])` | array `{ action, slot, priority, binding, context }` |
//! | `gwe.input.rebind(action, slot, binding[, context])` | `true, { conflicts }` or `nil, err`; saves `appdata/controls.ltx` |
//! | `gwe.input.unbind(action, slot[, context])` / `unbind_all(action[, context])` | `true` or `nil, err` |
//! | `gwe.input.reset([context])` | restore defaults (all or one context) + save |
//! | `gwe.input.conflicts(binding[, context])` | action names that clash with `binding` |
//! | `gwe.input.save()` | write `appdata/controls.ltx` → `bool` |
//! | `gwe.input.context()` | live context (`"gameplay"` / `"menu"`) |
//! | `gwe.input.capture_key(cb)` / `cancel_capture()` / `is_capturing()` | next non-repeat key / mouse press → `cb("KeyJ" / "Mouse0" ...)` |
//!
//! Saving happens before the shared layout is replaced, so a failed write
//! leaves the live layout untouched and is reported as `nil, err`.

pub(crate) mod natives;
pub(crate) mod prelude;

use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex, MutexGuard};

use gwe_input::{BindingMap, Context};
use gwe_script::{ScriptHost, ScriptValue};

/// Live binding layout + key-capture state shared between the app
/// (`AppInput`) and the Lua `gwe.input.*` API.
#[derive(Clone, Debug)]
pub struct SharedInput {
    inner: Arc<Mutex<InputState>>,
}

#[derive(Clone, Debug)]
struct InputState {
    map: BindingMap,
    revision: u64,
    context: Context,
    capture: bool,
    captured: Option<String>,
}

impl SharedInput {
    /// Shared state around `map` in the [`Context::Menu`] context (the
    /// application starts in menus, like `AppInput::new`).
    pub fn new(map: BindingMap) -> Self {
        Self {
            inner: Arc::new(Mutex::new(InputState {
                map,
                revision: 0,
                context: Context::Menu,
                capture: false,
                captured: None,
            })),
        }
    }

    /// Shared state around the built-in default layout.
    pub fn default_map() -> Self {
        Self::new(BindingMap::defaults())
    }

    fn lock(&self) -> MutexGuard<'_, InputState> {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub(crate) fn detached(&self) -> Self {
        Self {
            inner: Arc::new(Mutex::new(self.lock().clone())),
        }
    }

    /// Copy of the current binding layout.
    pub fn map(&self) -> BindingMap {
        self.lock().map.clone()
    }

    /// Layout revision: grows by one on every replaced layout (runtime
    /// rebind / unbind / reset from Lua). An unchanged revision means a cached
    /// [`BindingMap`] is still current.
    pub fn revision(&self) -> u64 {
        self.lock().revision
    }

    /// Replaces the layout and bumps [`SharedInput::revision`].
    pub fn replace_map(&self, map: BindingMap) {
        let mut state = self.lock();
        state.map = map;
        state.revision = state.revision.wrapping_add(1);
    }

    /// Live context the application currently evaluates actions in.
    pub fn context(&self) -> Context {
        self.lock().context
    }

    /// Records the application's current context (read by `gwe.input.context()`).
    pub fn set_context(&self, context: Context) {
        self.lock().context = context;
    }

    /// Arms key capture: the next non-repeat key press or mouse button press
    /// completes it (releases and auto-repeats are ignored).
    pub fn start_capture(&self) -> bool {
        let mut state = self.lock();
        state.capture = true;
        state.captured = None;
        true
    }

    /// Cancels an armed capture; returns whether a capture was armed.
    pub fn cancel_capture(&self) -> bool {
        let mut state = self.lock();
        let was = state.capture;
        state.capture = false;
        state.captured = None;
        was
    }

    /// Whether a capture is armed (input events are swallowed until it completes).
    pub fn is_capturing(&self) -> bool {
        self.lock().capture
    }

    /// Completes the armed capture with the canonical binding name
    /// (`"KeyJ"`, `"Mouse0"`, ...). Returns `false` when no capture is armed.
    pub fn complete_capture(&self, binding: impl Into<String>) -> bool {
        let mut state = self.lock();
        if !state.capture {
            return false;
        }
        state.capture = false;
        state.captured = Some(binding.into());
        true
    }

    /// Takes the completed capture waiting for delivery to Lua.
    pub fn take_captured(&self) -> Option<String> {
        self.lock().captured.take()
    }
}

/// Shared state of the `gwe.input.*` natives (cloned into their closures).
pub(crate) struct InputInner {
    pub(crate) shared: SharedInput,
    /// Saved layout path (`<root>/appdata/controls.ltx`).
    pub(crate) controls_path: PathBuf,
    pub(crate) registering_ui: Arc<AtomicBool>,
}

/// Host-side `gwe.input` handle owned by [`crate::LuaApi`].
pub struct LuaInput {
    inner: Arc<InputInner>,
    host: Arc<dyn ScriptHost>,
}

impl LuaInput {
    pub(crate) fn new(
        host: Arc<dyn ScriptHost>,
        shared: SharedInput,
        controls_path: PathBuf,
        registering_ui: Arc<AtomicBool>,
    ) -> Self {
        Self {
            inner: Arc::new(InputInner {
                shared,
                controls_path,
                registering_ui,
            }),
            host,
        }
    }

    pub(crate) fn inner(&self) -> &Arc<InputInner> {
        &self.inner
    }

    /// Live layout shared with the application's input layer.
    pub fn shared(&self) -> &SharedInput {
        &self.inner.shared
    }

    /// Path the layout is saved to (`<root>/appdata/controls.ltx`).
    pub fn controls_path(&self) -> &Path {
        &self.inner.controls_path
    }

    /// Calls the Lua `gwe.input._deliver(binding)` prelude helper (invokes the
    /// callback registered by `gwe.input.capture_key`). Callback errors are
    /// logged and reported as `false`; they never panic.
    pub fn deliver_capture(&self, binding: &str) -> bool {
        match self
            .host
            .call("gwe.input._deliver", &[ScriptValue::Str(binding.to_owned())])
        {
            Ok(_) => true,
            Err(error) => {
                log::warn!(target: "gwe_lua", "gwe.input capture callback failed: {error}");
                false
            }
        }
    }

    /// Takes a completed key capture (if any) and delivers it to the Lua
    /// callback. Returns the captured binding name.
    pub fn poll_capture(&self) -> Option<String> {
        let name = self.shared().take_captured()?;
        let delivered = self.deliver_capture(&name);
        log::debug!(
            target: "gwe_lua",
            "gwe.input: captured binding `{name}` (callback delivered {delivered})"
        );
        Some(name)
    }
}
