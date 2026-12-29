//! Actions → bindings map: priorities, alternates, conflicts, LTX persistence.
//!
//! A [`BindingMap`] owns two contexts ([`Context::Gameplay`], [`Context::Menu`]).
//! Per context and action it keeps an ordered list of binding slots:
//! slot 0 is the primary binding, slot 1 the alternate, further slots are
//! additional bindings. Every slot carries a `priority: i32` (higher first);
//! equal priorities tie-break by [`ActionId::ALL`] declaration order.
//!
//! Several actions may share one key in the same context (`KeyE` =
//! `Interact` (priority 10) + `Use` (priority 0) in `Gameplay`);
//! [`BindingMap::actions_for`] returns them in priority order and
//! [`BindingMap::conflicts_for`] reports who else occupies a binding.

use std::collections::BTreeMap;
use std::path::Path;

use gwe_platform::{Key, MouseButton};

use crate::action::{ActionId, Context};
use crate::binding::{Binding, BindingInput, Modifiers};
use crate::error::InputError;

/// Slot index inside an action's binding list (`0` = primary, `1` = alternate).
pub type BindingSlot = u32;

/// Priority of a binding slot added without an explicit priority.
pub const DEFAULT_PRIORITY: i32 = 0;

/// All eight Shift/Ctrl/Alt combinations (the modifier states a physical
/// press can happen in).
fn modifier_combinations() -> impl Iterator<Item = Modifiers> {
    (0u8..8).map(|bits| Modifiers {
        shift: bits & 1 != 0,
        ctrl: bits & 2 != 0,
        alt: bits & 4 != 0,
    })
}

/// One resolved binding of the map (used for dumps and binding UIs).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BindingEntry {
    pub context: Context,
    pub action: ActionId,
    pub slot: BindingSlot,
    pub priority: i32,
    pub binding: Binding,
}

/// Binding list of one action in one context: slot index = vector index.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct SlotList {
    bindings: Vec<Binding>,
    priorities: Vec<i32>,
}

impl SlotList {
    fn push(&mut self, binding: Binding, priority: i32) -> BindingSlot {
        let slot = self.bindings.len() as BindingSlot;
        self.bindings.push(binding);
        self.priorities.push(priority);
        slot
    }

    fn is_empty(&self) -> bool {
        self.bindings.is_empty()
    }
}

/// The whole binding layout: every [`ActionId`] may be bound in every [`Context`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BindingMap {
    gameplay: BTreeMap<ActionId, SlotList>,
    menu: BTreeMap<ActionId, SlotList>,
}

impl Default for BindingMap {
    fn default() -> Self {
        Self::defaults()
    }
}

impl BindingMap {
    /// Empty map (no bindings at all).
    pub fn empty() -> Self {
        Self {
            gameplay: BTreeMap::new(),
            menu: BTreeMap::new(),
        }
    }

    /// Built-in default layout (D20):
    ///
    /// * `Gameplay`: move `KeyW`/`KeyS`/`KeyA`/`KeyD` (+ arrows), `Jump` =
    ///   `Space`, `Sprint` = `ShiftLeft` (+ `ShiftRight`), `Crouch` =
    ///   `ControlLeft` (+ `KeyC`), `Interact`/`Use` = `KeyE` (`Interact`
    ///   first), `Aim` = `Mouse1`, `Fire` = `Mouse0`, `Reload` = `KeyR`,
    ///   `Inventory` = `KeyI` (+ `Tab`), `Pause` = `Escape`.
    /// * `Menu`: `UiAccept` = `Enter` (+ `NumpadEnter`), `UiCancel` =
    ///   `Escape`, `UiUp`/`UiDown`/`UiLeft`/`UiRight` = arrows + `KeyW`/
    ///   `KeyS`/`KeyA`/`KeyD`, `UiTab` = `Tab`, `UiBackTab` = `Shift+Tab`,
    ///   `Pause` = `Escape` (lower priority than `UiCancel`).
    pub fn defaults() -> Self {
        let mut map = Self::empty();
        // --- Gameplay -------------------------------------------------------
        let g = Context::Gameplay;
        map.add_binding(ActionId::MoveForward, Binding::key(Key::KeyW), 0, g);
        map.add_alternate(ActionId::MoveForward, Binding::key(Key::ArrowUp), g);
        map.add_binding(ActionId::MoveBack, Binding::key(Key::KeyS), 0, g);
        map.add_alternate(ActionId::MoveBack, Binding::key(Key::ArrowDown), g);
        map.add_binding(ActionId::MoveLeft, Binding::key(Key::KeyA), 0, g);
        map.add_alternate(ActionId::MoveLeft, Binding::key(Key::ArrowLeft), g);
        map.add_binding(ActionId::MoveRight, Binding::key(Key::KeyD), 0, g);
        map.add_alternate(ActionId::MoveRight, Binding::key(Key::ArrowRight), g);
        map.add_binding(ActionId::Jump, Binding::key(Key::Space), 0, g);
        map.add_binding(ActionId::Sprint, Binding::key(Key::ShiftLeft), 0, g);
        map.add_alternate(ActionId::Sprint, Binding::key(Key::ShiftRight), g);
        map.add_binding(ActionId::Crouch, Binding::key(Key::ControlLeft), 0, g);
        map.add_alternate(ActionId::Crouch, Binding::key(Key::KeyC), g);
        // `E` = Interact + Use, Interact first (higher priority).
        map.add_binding(ActionId::Interact, Binding::key(Key::KeyE), 10, g);
        map.add_binding(ActionId::Use, Binding::key(Key::KeyE), 0, g);
        map.add_binding(ActionId::Aim, Binding::mouse(MouseButton::Right), 0, g);
        map.add_binding(ActionId::Fire, Binding::mouse(MouseButton::Left), 0, g);
        map.add_binding(ActionId::Flashlight, Binding::key(Key::KeyL), 0, g);
        map.add_binding(ActionId::ThrowGrenade, Binding::key(Key::KeyG), 0, g);
        map.add_binding(ActionId::Reload, Binding::key(Key::KeyR), 0, g);
        map.add_binding(ActionId::Inventory, Binding::key(Key::KeyI), 0, g);
        map.add_alternate(ActionId::Inventory, Binding::key(Key::Tab), g);
        map.add_binding(ActionId::Pause, Binding::key(Key::Escape), 0, g);
        // Quick save / quick load (plan 44D): F5 / F9 in gameplay.
        map.add_binding(ActionId::QuickSave, Binding::key(Key::F5), 0, g);
        map.add_binding(ActionId::QuickLoad, Binding::key(Key::F9), 0, g);
        // --- Menu -----------------------------------------------------------
        let m = Context::Menu;
        map.add_binding(ActionId::UiAccept, Binding::key(Key::Enter), 0, m);
        map.add_alternate(ActionId::UiAccept, Binding::key(Key::NumpadEnter), m);
        map.add_binding(ActionId::UiCancel, Binding::key(Key::Escape), 10, m);
        map.add_binding(ActionId::UiUp, Binding::key(Key::ArrowUp), 0, m);
        map.add_alternate(ActionId::UiUp, Binding::key(Key::KeyW), m);
        map.add_binding(ActionId::UiDown, Binding::key(Key::ArrowDown), 0, m);
        map.add_alternate(ActionId::UiDown, Binding::key(Key::KeyS), m);
        map.add_binding(ActionId::UiLeft, Binding::key(Key::ArrowLeft), 0, m);
        map.add_alternate(ActionId::UiLeft, Binding::key(Key::KeyA), m);
        map.add_binding(ActionId::UiRight, Binding::key(Key::ArrowRight), 0, m);
        map.add_alternate(ActionId::UiRight, Binding::key(Key::KeyD), m);
        map.add_binding(ActionId::UiTab, Binding::key(Key::Tab), 0, m);
        map.add_binding(
            ActionId::UiBackTab,
            Binding {
                input: BindingInput::Key(Key::Tab),
                modifiers: Modifiers::shift(),
            },
            0,
            m,
        );
        // `Escape` in a menu is `UiCancel` first, `Pause` second.
        map.add_binding(ActionId::Pause, Binding::key(Key::Escape), 0, m);
        map
    }

    /// Restores the built-in default layout in place.
    pub fn reset_defaults(&mut self) {
        *self = Self::defaults();
    }

    fn list(&self, context: Context) -> &BTreeMap<ActionId, SlotList> {
        match context {
            Context::Gameplay => &self.gameplay,
            Context::Menu => &self.menu,
        }
    }

    fn list_mut(&mut self, context: Context) -> &mut BTreeMap<ActionId, SlotList> {
        match context {
            Context::Gameplay => &mut self.gameplay,
            Context::Menu => &mut self.menu,
        }
    }

    /// Bindings of `action` in `context` in slot order (`slot 0` first).
    pub fn bindings(&self, action: ActionId, context: Context) -> &[Binding] {
        self.list(context)
            .get(&action)
            .map_or(&[], |list| list.bindings.as_slice())
    }

    /// Priority of the binding in `slot` of `action` in `context`.
    pub fn priority(&self, action: ActionId, slot: BindingSlot, context: Context) -> Option<i32> {
        self.list(context)
            .get(&action)
            .and_then(|list| list.priorities.get(slot as usize).copied())
    }

    /// Every binding of `context` in `(ActionId::ALL order, slot)` order.
    pub fn entries(&self, context: Context) -> Vec<BindingEntry> {
        let mut out = Vec::new();
        for action in ActionId::ALL {
            if let Some(list) = self.list(context).get(action) {
                for (index, binding) in list.bindings.iter().enumerate() {
                    out.push(BindingEntry {
                        context,
                        action: *action,
                        slot: index as BindingSlot,
                        priority: list.priorities[index],
                        binding: *binding,
                    });
                }
            }
        }
        out
    }

    /// Appends a binding as a new slot of `action` with an explicit `priority`
    /// and returns its slot index.
    pub fn add_binding(
        &mut self,
        action: ActionId,
        binding: Binding,
        priority: i32,
        context: Context,
    ) -> BindingSlot {
        self.list_mut(context)
            .entry(action)
            .or_default()
            .push(binding, priority)
    }

    /// Appends an alternate binding (same priority as the primary slot).
    pub fn add_alternate(&mut self, action: ActionId, binding: Binding, context: Context) -> BindingSlot {
        let priority = self
            .list(context)
            .get(&action)
            .and_then(|list| list.priorities.first().copied())
            .unwrap_or(DEFAULT_PRIORITY);
        self.add_binding(action, binding, priority, context)
    }

    /// Replaces the binding in `slot` of `action` in `context` (keeps the
    /// slot's priority) and returns the previous binding.
    ///
    /// A slot index at or past the end appends a new binding (keeping the
    /// primary priority) and returns `None`; every index for an action that
    /// has no bindings yet also appends (slot 0).
    pub fn rebind(
        &mut self,
        action: ActionId,
        slot: BindingSlot,
        binding: Binding,
        context: Context,
    ) -> Option<Binding> {
        let list = self.list_mut(context).entry(action).or_default();
        let index = slot as usize;
        if index < list.bindings.len() {
            Some(std::mem::replace(&mut list.bindings[index], binding))
        } else {
            let priority = list.priorities.first().copied().unwrap_or(DEFAULT_PRIORITY);
            list.push(binding, priority);
            None
        }
    }

    /// Removes the binding in `slot` of `action` in `context` (later slots
    /// shift down).
    pub fn unbind(&mut self, action: ActionId, slot: BindingSlot, context: Context) -> Option<Binding> {
        let map = self.list_mut(context);
        let list = map.get_mut(&action)?;
        let index = slot as usize;
        if index >= list.bindings.len() {
            return None;
        }
        let removed = list.bindings.remove(index);
        list.priorities.remove(index);
        if list.is_empty() {
            map.remove(&action);
        }
        Some(removed)
    }

    /// Removes every binding of `action` in `context`.
    pub fn unbind_all(&mut self, action: ActionId, context: Context) -> Vec<Binding> {
        self.list_mut(context)
            .remove(&action)
            .map(|list| list.bindings)
            .unwrap_or_default()
    }

    /// Actions triggered by `input` in `context` while `modifiers` are held,
    /// most specific first and ordered by slot priority (higher first, equal
    /// priorities in [`ActionId::ALL`] order).
    ///
    /// A binding matches when its required modifiers are all held. If any
    /// matching binding requires modifiers, bindings on the same input that
    /// require fewer modifiers are suppressed — so `Shift+Tab` triggers only
    /// `UiBackTab`, while plain `KeyW` still triggers `MoveForward` when
    /// `Shift` is held for sprinting (no `Shift+KeyW` binding exists).
    pub fn actions_for(
        &self,
        input: &BindingInput,
        modifiers: Modifiers,
        context: Context,
    ) -> Vec<ActionId> {
        let mut matches: Vec<(u32, i32, ActionId)> = Vec::new();
        for action in ActionId::ALL {
            let Some(list) = self.list(context).get(action) else {
                continue;
            };
            for (index, binding) in list.bindings.iter().enumerate() {
                if binding.input != *input || !binding.modifiers.matches(modifiers) {
                    continue;
                }
                matches.push((binding.modifiers.count(), list.priorities[index], *action));
            }
        }
        let Some(max_specificity) = matches.iter().map(|m| m.0).max() else {
            return Vec::new();
        };
        matches.retain(|m| m.0 == max_specificity);
        // Higher priority first; `sort_by` is stable so equal priorities keep
        // the `ActionId::ALL` declaration order.
        matches.sort_by(|a, b| b.1.cmp(&a.1));
        let mut out: Vec<ActionId> = Vec::new();
        for (_, _, action) in matches {
            if !out.contains(&action) {
                out.push(action);
            }
        }
        out
    }

    /// Actions (in `context`) that can resolve together with `binding`: all
    /// eight Shift/Ctrl/Alt combinations are tried, and for every combination
    /// `binding` requires it asks [`BindingMap::actions_for`] which actions
    /// the same input resolves to (so a more specific third binding takes its
    /// combination away from both). Ordered by priority (higher first) and
    /// [`ActionId::ALL`] order.
    ///
    /// `conflicts_for(Binding::key(KeyE), Context::Gameplay)` returns
    /// `[Interact, Use]` for the default layout; `Ctrl+K` and `Shift+K` clash
    /// under `Ctrl+Shift`, and plain `Tab` clashes with `Shift+Tab`.
    pub fn conflicts_for(&self, binding: &Binding, context: Context) -> Vec<ActionId> {
        let mut best: BTreeMap<ActionId, i32> = BTreeMap::new();
        for combo in modifier_combinations() {
            if !binding.modifiers.matches(combo) {
                continue;
            }
            let mut matches: Vec<(u32, i32, ActionId)> = Vec::new();
            for action in ActionId::ALL {
                let Some(list) = self.list(context).get(action) else {
                    continue;
                };
                for (index, other) in list.bindings.iter().enumerate() {
                    if other.input != binding.input || !other.modifiers.matches(combo) {
                        continue;
                    }
                    matches.push((other.modifiers.count(), list.priorities[index], *action));
                }
            }
            let Some(max_specificity) = matches.iter().map(|m| m.0).max() else {
                continue;
            };
            for (specificity, priority, action) in matches {
                if specificity != max_specificity {
                    continue;
                }
                let entry = best.entry(action).or_insert(priority);
                if priority > *entry {
                    *entry = priority;
                }
            }
        }
        let mut hits: Vec<(i32, ActionId)> = best
            .into_iter()
            .map(|(action, priority)| (priority, action))
            .collect();
        hits.sort_by(|a, b| b.0.cmp(&a.0));
        hits.into_iter().map(|(_, action)| action).collect()
    }

    /// Quick save / quick load bindings in `context` that are identical (same
    /// input and the same required modifiers): one physical press resolves to
    /// both destructive actions at once (save before load), so the layout
    /// should not keep them. Empty for the default F5 / F9 layout.
    pub fn ambiguous_quick_actions(&self, context: Context) -> Vec<Binding> {
        let saves = self.bindings(ActionId::QuickSave, context);
        let loads = self.bindings(ActionId::QuickLoad, context);
        let mut out: Vec<Binding> = Vec::new();
        for save in saves {
            if loads.contains(save) && !out.contains(save) {
                out.push(*save);
            }
        }
        out
    }

    /// Serializes the map as LTX text:
    ///
    /// ```text
    /// [gameplay]
    /// move_forward|0|0|KeyW
    /// move_forward|1|0|ArrowUp
    /// [menu]
    /// ui_accept|0|0|Enter
    /// ```
    ///
    /// Fields are `action|slot|priority|binding`; slots are written in order
    /// starting at 0 and only for actions that have bindings in the context.
    pub fn serialize_ltx(&self) -> String {
        let mut out = String::new();
        for context in Context::ALL {
            out.push('[');
            out.push_str(context.name());
            out.push_str("]\n");
            for entry in self.entries(*context) {
                out.push_str(entry.action.name());
                out.push('|');
                out.push_str(&entry.slot.to_string());
                out.push('|');
                out.push_str(&entry.priority.to_string());
                out.push('|');
                out.push_str(&entry.binding.to_string());
                out.push('\n');
            }
        }
        out
    }

    /// Replaces the whole map from [`BindingMap::serialize_ltx`] text.
    ///
    /// Blank lines and `;` / `#` comments are skipped. Any malformed line
    /// (missing section, unknown action/context, bad slot/priority/binding,
    /// out-of-order slot) is an error and leaves `self` unchanged.
    pub fn deserialize_ltx(&mut self, text: &str) -> Result<(), InputError> {
        let mut parsed = Self::empty();
        let mut context: Option<Context> = None;
        let mut saw_section = false;
        for (number, raw) in text.lines().enumerate() {
            let line_no = number + 1;
            let line = raw.trim();
            if line.is_empty() || line.starts_with(';') || line.starts_with('#') {
                continue;
            }
            if let Some(rest) = line.strip_prefix('[') {
                let Some(name) = rest.strip_suffix(']') else {
                    return Err(InputError::Parse(format!(
                        "line {line_no}: malformed section header '{line}'"
                    )));
                };
                context = Some(Context::from_name(name).ok_or_else(|| {
                    InputError::Parse(format!("line {line_no}: unknown context '{name}'"))
                })?);
                saw_section = true;
                continue;
            }
            let Some(ctx) = context else {
                return Err(InputError::Parse(format!(
                    "line {line_no}: entry before any [context] section"
                )));
            };
            let fields: Vec<&str> = line.split('|').map(str::trim).collect();
            if fields.len() != 4 {
                return Err(InputError::Parse(format!(
                    "line {line_no}: expected action|slot|priority|binding"
                )));
            }
            let action = ActionId::from_name(fields[0]).ok_or_else(|| {
                InputError::UnknownAction(format!("line {line_no}: '{}'", fields[0]))
            })?;
            let slot: BindingSlot = fields[1].parse().map_err(|_| {
                InputError::Parse(format!("line {line_no}: bad slot '{}'", fields[1]))
            })?;
            let priority: i32 = fields[2].parse().map_err(|_| {
                InputError::Parse(format!("line {line_no}: bad priority '{}'", fields[2]))
            })?;
            let binding = Binding::parse(fields[3]).map_err(|error| {
                InputError::Parse(format!("line {line_no}: {error} ({})", fields[3]))
            })?;
            let list = parsed.list_mut(ctx).entry(action).or_default();
            if slot as usize != list.bindings.len() {
                return Err(InputError::Parse(format!(
                    "line {line_no}: slot {slot} out of order (expected {})",
                    list.bindings.len()
                )));
            }
            list.push(binding, priority);
        }
        if !saw_section {
            return Err(InputError::Parse(
                "empty layout: no [context] section (use BindingMap::empty() for an empty map)".to_string(),
            ));
        }
        *self = parsed;
        Ok(())
    }

    /// Legacy files written by GWE contained both sections. Partial layouts
    /// are still accepted by deserialize_ltx for intentional import.
    fn parse_profile(text: &str) -> Result<Self, InputError> {
        let body = if text.starts_with("; gwe-controls") {
            let (header, body) = text.split_once('\n')
                .ok_or_else(|| InputError::Parse("truncated controls header".into()))?;
            if header != format!("; gwe-controls v1 bytes={}", body.len()) {
                return Err(InputError::Parse("invalid controls version or length".into()));
            }
            body
        } else {
            text
        };
        if !Context::ALL.iter().all(|ctx| {
            let header = format!("[{}]", ctx.name());
            body.lines().any(|line| line.trim().eq_ignore_ascii_case(&header))
        }) {
            return Err(InputError::Parse("incomplete controls profile, expected both sections".into()));
        }
        let mut map = Self::empty();
        map.deserialize_ltx(body)?;
        map.validate_inputs()?;
        Ok(map)
    }

    fn validate_inputs(&self) -> Result<(), InputError> {
        for &ctx in Context::ALL {
            for entry in self.entries(ctx) {
                if matches!(entry.binding.input, BindingInput::WheelDown | BindingInput::WheelUp)
                    && crate::state::is_continuous(entry.action)
                {
                    return Err(InputError::Parse(format!("{} needs a held button", entry.action.name())));
                }
            }
        }
        Ok(())
    }

    pub fn load_file(&mut self, path: impl AsRef<Path>) -> Result<(), InputError> {
        let path = path.as_ref();
        let text = std::fs::read_to_string(path)
            .map_err(|error| InputError::Io(format!("{}: {error}", path.display())))?;
        *self = Self::parse_profile(&text)?;
        Ok(())
    }

    pub fn save_file(&self, path: impl AsRef<Path>) -> Result<(), InputError> {
        self.save_checked(path.as_ref(), None, false)
    }

    /// The lock covers validation through publication. Reject edits based on
    /// another window's stale map. Only an explicit reset may replace bad data.
    pub fn save_checked(&self, path: &Path, expected: Option<&Self>, reset: bool) -> Result<(), InputError> {
        use std::{fs, io::Write};
        fn io(e: std::io::Error) -> InputError { InputError::Io(e.to_string()) }

        self.validate_inputs()?;
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            fs::create_dir_all(parent).map_err(io)?;
        }
        let sibling = |suffix: &str| {
            let mut name = path.as_os_str().to_os_string();
            name.push(suffix);
            std::path::PathBuf::from(name)
        };
        let lock = fs::OpenOptions::new().create(true).truncate(false).read(true).write(true)
            .open(sibling(".lock")).map_err(io)?;
        lock.try_lock().map_err(|e| InputError::Io(format!("controls busy: {e}")))?;
        let prior = match fs::read(path) {
            Ok(raw) => Some(raw),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(io(e)),
        };
        let previous = prior.as_deref().map(|bytes| {
            let raw = std::str::from_utf8(bytes).map_err(|e| InputError::Parse(e.to_string()))?;
            Self::parse_profile(raw)
        }).transpose();
        if !reset {
            let current = previous.as_ref().map_err(|e| InputError::Parse(format!(
                "controls unchanged ({e}), use --reset-bindings to recover"
            )))?;
            if expected.zip(current.as_ref()).is_some_and(|(base, actual)| actual != base) {
                return Err(InputError::Io("controls changed by another writer, reload before editing".into()));
            }
        }
        let body = self.serialize_ltx();
        let text = format!("; gwe-controls v1 bytes={}\n{body}", body.len());
        let publish = |target: &Path, bytes: &[u8], check: bool| -> Result<(), InputError> {
            let temp = sibling(&format!(".{}.tmp", std::process::id()));
            let mut file = fs::File::create_new(&temp).map_err(io)?;
            let result = (|| {
                file.write_all(bytes).map_err(io)?;
                file.sync_all().map_err(io)?;
                drop(file);
                let read = fs::read(&temp).map_err(io)?;
                if read != bytes || (check && Self::parse_profile(std::str::from_utf8(&read)
                    .map_err(|e| InputError::Parse(e.to_string()))?)? != *self) {
                    return Err(InputError::Io("controls read-back mismatch".into()));
                }
                fs::rename(&temp, target).map_err(io)
            })();
            if result.is_err() { let _ = fs::remove_file(temp); }
            result
        };
        if let Some(bytes) = prior {
            let backup = if previous.is_ok() { ".previous" } else { ".invalid" };
            publish(&sibling(backup), &bytes, false)?;
        }
        publish(path, text.as_bytes(), true)
    }

    /// Loads `path`; a missing or unreadable/corrupt file yields the default
    /// layout instead of an error.
    pub fn load_or_default(path: impl AsRef<Path>) -> Self {
        let path = path.as_ref();
        if !path.is_file() {
            return Self::defaults();
        }
        let mut map = Self::empty();
        match map.load_file(path) {
            Ok(()) => map,
            Err(_) => Self::defaults(),
        }
    }
}

/// Parsed `--bind` / UI specification: `[context.]action=<binding>` or
/// `[context.]action=none` (unbind every slot).
#[derive(Clone, Debug, PartialEq)]
pub struct BindSpec {
    /// Explicit context; `None` = [`ActionId::default_context`].
    pub context: Option<Context>,
    pub action: ActionId,
    /// `None` = unbind all slots of `action` in the target context.
    pub binding: Option<Binding>,
}

/// Parses `[context.]action=<binding>` / `[context.]action=none`.
///
/// Examples: `jump=KeyJ`, `move_forward=Up`, `menu.ui_accept=F`, `jump=none`.
pub fn parse_bind_spec(spec: &str) -> Result<BindSpec, InputError> {
    let trimmed = spec.trim();
    let Some((left, right)) = trimmed.split_once('=') else {
        return Err(InputError::BadBindSpec(spec.to_string()));
    };
    let left = left.trim();
    let (context, action_name) = match left.split_once('.') {
        Some((ctx, action)) => {
            let context = Context::from_name(ctx)
                .ok_or_else(|| InputError::UnknownContext(ctx.trim().to_string()))?;
            (Some(context), action.trim())
        }
        None => (None, left),
    };
    let action = ActionId::from_name(action_name)
        .ok_or_else(|| InputError::UnknownAction(action_name.to_string()))?;
    let right = right.trim();
    let binding = if right.is_empty()
        || right.eq_ignore_ascii_case("none")
        || right.eq_ignore_ascii_case("unbind")
        || right == "-"
    {
        None
    } else {
        Some(Binding::parse(right)?)
    };
    Ok(BindSpec {
        context,
        action,
        binding,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use gwe_platform::Key;

    fn key(input: Key) -> BindingInput {
        BindingInput::Key(input)
    }

    #[test]
    fn default_layout_has_primary_and_alternate_bindings() {
        let map = BindingMap::defaults();
        let fwd = map.bindings(ActionId::MoveForward, Context::Gameplay);
        assert_eq!(fwd, [Binding::key(Key::KeyW), Binding::key(Key::ArrowUp)]);
        // Both bindings trigger the action.
        let w = map.actions_for(&key(Key::KeyW), Modifiers::NONE, Context::Gameplay);
        let up = map.actions_for(&key(Key::ArrowUp), Modifiers::NONE, Context::Gameplay);
        assert_eq!(w, [ActionId::MoveForward]);
        assert_eq!(up, [ActionId::MoveForward]);
        // Sprint has the left Shift as primary and the right one as alternate.
        assert_eq!(
            map.actions_for(&key(Key::ShiftLeft), Modifiers::NONE, Context::Gameplay),
            [ActionId::Sprint]
        );
        assert_eq!(
            map.actions_for(&key(Key::ShiftRight), Modifiers::NONE, Context::Gameplay),
            [ActionId::Sprint]
        );
        // Mouse defaults: Fire = left button, Aim = right button.
        assert_eq!(
            map.actions_for(&BindingInput::Mouse(MouseButton::Left), Modifiers::NONE, Context::Gameplay),
            [ActionId::Fire]
        );
        assert_eq!(
            map.actions_for(&BindingInput::Mouse(MouseButton::Right), Modifiers::NONE, Context::Gameplay),
            [ActionId::Aim]
        );
    }

    #[test]
    fn many_actions_on_one_key_are_priority_ordered() {
        let map = BindingMap::defaults();
        // `E` = Interact + Use, Interact has the higher priority.
        let actions = map.actions_for(&key(Key::KeyE), Modifiers::NONE, Context::Gameplay);
        assert_eq!(actions, [ActionId::Interact, ActionId::Use]);
        // `Escape` in a menu: UiCancel (10) before Pause (0).
        let menu = map.actions_for(&key(Key::Escape), Modifiers::NONE, Context::Menu);
        assert_eq!(menu, [ActionId::UiCancel, ActionId::Pause]);
        // Raising Use above Interact flips the order.
        let mut flipped = map.clone();
        let other = Binding::key(Key::KeyE);
        flipped.unbind(ActionId::Use, 0, Context::Gameplay);
        flipped.add_binding(ActionId::Use, other, 20, Context::Gameplay);
        assert_eq!(
            flipped.actions_for(&key(Key::KeyE), Modifiers::NONE, Context::Gameplay),
            [ActionId::Use, ActionId::Interact]
        );
    }

    #[test]
    fn modifiers_distinguish_shift_tab_from_tab_and_keep_plain_w() {
        let map = BindingMap::defaults();
        // Plain Tab → UiTab; Shift+Tab → UiBackTab only (more specific wins).
        assert_eq!(
            map.actions_for(&key(Key::Tab), Modifiers::NONE, Context::Menu),
            [ActionId::UiTab]
        );
        assert_eq!(
            map.actions_for(&key(Key::Tab), Modifiers::shift(), Context::Menu),
            [ActionId::UiBackTab]
        );
        // Shift held for sprint must not stop `W` from moving forward.
        assert_eq!(
            map.actions_for(&key(Key::KeyW), Modifiers::shift(), Context::Gameplay),
            [ActionId::MoveForward]
        );
        // A Shift+W binding steals Shift+W from the plain W binding.
        let mut custom = map.clone();
        custom.add_binding(
            ActionId::Reload,
            Binding::parse("Shift+W").expect("shift+w"),
            0,
            Context::Gameplay,
        );
        assert_eq!(
            custom.actions_for(&key(Key::KeyW), Modifiers::shift(), Context::Gameplay),
            [ActionId::Reload]
        );
        assert_eq!(
            custom.actions_for(&key(Key::KeyW), Modifiers::NONE, Context::Gameplay),
            [ActionId::MoveForward]
        );
    }

    #[test]
    fn contexts_are_isolated() {
        let map = BindingMap::defaults();
        // Escape: Pause in gameplay, UiCancel in menus.
        assert_eq!(
            map.actions_for(&key(Key::Escape), Modifiers::NONE, Context::Gameplay),
            [ActionId::Pause]
        );
        assert_eq!(
            map.actions_for(&key(Key::Escape), Modifiers::NONE, Context::Menu),
            [ActionId::UiCancel, ActionId::Pause]
        );
        // `E` is Interact/Use in gameplay and unbound in menus.
        assert!(map
            .actions_for(&key(Key::KeyE), Modifiers::NONE, Context::Menu)
            .is_empty());
        // `Enter` is UiAccept in menus and unbound in gameplay.
        assert_eq!(
            map.actions_for(&key(Key::Enter), Modifiers::NONE, Context::Menu),
            [ActionId::UiAccept]
        );
        assert!(map
            .actions_for(&key(Key::Enter), Modifiers::NONE, Context::Gameplay)
            .is_empty());
    }

    #[test]
    fn conflicts_for_reports_who_occupies_the_key() {
        let map = BindingMap::defaults();
        let e_conflicts = map.conflicts_for(&Binding::key(Key::KeyE), Context::Gameplay);
        assert_eq!(e_conflicts, [ActionId::Interact, ActionId::Use]);
        let escape_menu = map.conflicts_for(&Binding::key(Key::Escape), Context::Menu);
        assert_eq!(escape_menu, [ActionId::UiCancel, ActionId::Pause]);
        // `Tab` is UiTab (plain) and UiBackTab (Shift+Tab): both clash on the key.
        let tab_menu = map.conflicts_for(&Binding::key(Key::Tab), Context::Menu);
        assert_eq!(tab_menu, [ActionId::UiTab, ActionId::UiBackTab]);
        // Unused key: no conflicts.
        assert!(map
            .conflicts_for(&Binding::key(Key::F7), Context::Gameplay)
            .is_empty());
    }

    #[test]
    fn conflicts_for_covers_modifier_intersections_and_more_specific_third() {
        let mut map = BindingMap::empty();
        let ctrl_k = Binding::parse("Ctrl+K").expect("Ctrl+K");
        let shift_k = Binding::parse("Shift+K").expect("Shift+K");
        map.add_binding(ActionId::Reload, ctrl_k, 0, Context::Gameplay);
        map.add_binding(ActionId::Inventory, shift_k, 0, Context::Gameplay);
        // Neither modifier set contains the other, yet Ctrl+Shift resolves both.
        assert_eq!(
            map.conflicts_for(&ctrl_k, Context::Gameplay),
            [ActionId::Reload, ActionId::Inventory]
        );
        assert_eq!(
            map.conflicts_for(&shift_k, Context::Gameplay),
            [ActionId::Reload, ActionId::Inventory]
        );
        // A more specific third command owns Ctrl+Shift: Ctrl+K and Shift+K
        // no longer resolve together there, but both still clash with it.
        let ctrl_shift_k = Binding::parse("Ctrl+Shift+K").expect("Ctrl+Shift+K");
        map.add_binding(ActionId::Jump, ctrl_shift_k, 0, Context::Gameplay);
        assert_eq!(
            map.conflicts_for(&ctrl_k, Context::Gameplay),
            [ActionId::Jump, ActionId::Reload]
        );
        assert_eq!(
            map.conflicts_for(&shift_k, Context::Gameplay),
            [ActionId::Jump, ActionId::Inventory]
        );
        assert_eq!(
            map.conflicts_for(&ctrl_shift_k, Context::Gameplay),
            [ActionId::Jump]
        );
        // Different buttons and other contexts never clash.
        assert!(map
            .conflicts_for(&Binding::parse("Ctrl+J").expect("Ctrl+J"), Context::Gameplay)
            .is_empty());
        assert!(map
            .conflicts_for(&ctrl_shift_k, Context::Menu)
            .is_empty());
        assert!(map
            .conflicts_for(&Binding::key(Key::KeyJ), Context::Gameplay)
            .is_empty());
    }

    #[test]
    fn conflicts_for_reports_plain_tab_from_every_combo() {
        let map = BindingMap::defaults();
        // Plain Tab resolves UiTab without modifiers and UiBackTab with Shift.
        assert_eq!(
            map.conflicts_for(&Binding::key(Key::Tab), Context::Menu),
            [ActionId::UiTab, ActionId::UiBackTab]
        );
        // Ctrl+Tab reaches the same Tab bindings (Ctrl alone leaves UiTab,
        // Ctrl+Shift resolves UiBackTab).
        assert_eq!(
            map.conflicts_for(&Binding::parse("Ctrl+Tab").expect("Ctrl+Tab"), Context::Menu),
            [ActionId::UiTab, ActionId::UiBackTab]
        );
        // Plain F9 is QuickLoad in gameplay only.
        assert_eq!(
            map.conflicts_for(&Binding::key(Key::F9), Context::Gameplay),
            [ActionId::QuickLoad]
        );
        assert!(map
            .conflicts_for(&Binding::key(Key::F9), Context::Menu)
            .is_empty());
    }

    #[test]
    fn ambiguous_quick_actions_flags_identical_save_and_load_bindings() {
        let defaults = BindingMap::defaults();
        assert!(defaults
            .ambiguous_quick_actions(Context::Gameplay)
            .is_empty());
        let mut map = defaults.clone();
        map.rebind(
            ActionId::QuickSave,
            0,
            Binding::key(Key::F9),
            Context::Gameplay,
        );
        assert_eq!(
            map.ambiguous_quick_actions(Context::Gameplay),
            [Binding::key(Key::F9)]
        );
        assert!(map.ambiguous_quick_actions(Context::Menu).is_empty());
        // Distinct modifiers are not ambiguous: Ctrl+F9 suppresses plain F9.
        map.rebind(
            ActionId::QuickSave,
            0,
            Binding::parse("Ctrl+F9").expect("Ctrl+F9"),
            Context::Gameplay,
        );
        assert!(map
            .ambiguous_quick_actions(Context::Gameplay)
            .is_empty());
        // The same combination on both destructive actions is reported once.
        map.rebind(
            ActionId::QuickLoad,
            0,
            Binding::parse("Ctrl+F9").expect("Ctrl+F9"),
            Context::Gameplay,
        );
        assert_eq!(
            map.ambiguous_quick_actions(Context::Gameplay),
            [Binding::parse("Ctrl+F9").expect("Ctrl+F9")]
        );
    }

    #[test]
    fn rebind_and_unbind_in_runtime() {
        let mut map = BindingMap::defaults();
        // Rebind the primary Jump slot to J (priority preserved).
        let old = map.rebind(ActionId::Jump, 0, Binding::parse("J").expect("J"), Context::Gameplay);
        assert_eq!(old, Some(Binding::key(Key::Space)));
        assert_eq!(
            map.actions_for(&key(Key::KeyJ), Modifiers::NONE, Context::Gameplay),
            [ActionId::Jump]
        );
        assert!(map
            .actions_for(&key(Key::Space), Modifiers::NONE, Context::Gameplay)
            .is_empty());
        // Rebinding past the end appends a new slot.
        let appended = map.rebind(
            ActionId::Jump,
            5,
            Binding::parse("Mouse3").expect("mouse3"),
            Context::Gameplay,
        );
        assert_eq!(appended, None);
        assert_eq!(map.bindings(ActionId::Jump, Context::Gameplay).len(), 2);
        assert_eq!(
            map.actions_for(
                &BindingInput::Mouse(MouseButton::Back),
                Modifiers::NONE,
                Context::Gameplay
            ),
            [ActionId::Jump]
        );
        // Unbind a slot (later slots shift down), then unbind everything.
        assert_eq!(
            map.unbind(ActionId::Jump, 0, Context::Gameplay),
            Some(Binding::parse("J").expect("J"))
        );
        assert_eq!(map.bindings(ActionId::Jump, Context::Gameplay).len(), 1);
        assert!(map.unbind(ActionId::Jump, 3, Context::Gameplay).is_none());
        let removed = map.unbind_all(ActionId::Jump, Context::Gameplay);
        assert_eq!(removed.len(), 1);
        assert!(map.bindings(ActionId::Jump, Context::Gameplay).is_empty());
        // Rebinding an empty action starts at slot 0.
        map.rebind(ActionId::Jump, 0, Binding::parse("Space").expect("space"), Context::Gameplay);
        assert_eq!(
            map.actions_for(&key(Key::Space), Modifiers::NONE, Context::Gameplay),
            [ActionId::Jump]
        );
    }

    #[test]
    fn reset_defaults_restores_the_layout() {
        let mut map = BindingMap::defaults();
        map.rebind(ActionId::Jump, 0, Binding::parse("J").expect("J"), Context::Gameplay);
        map.unbind_all(ActionId::Fire, Context::Gameplay);
        assert_ne!(map, BindingMap::defaults());
        map.reset_defaults();
        assert_eq!(map, BindingMap::defaults());
    }

    #[test]
    fn ltx_roundtrip_preserves_every_context_and_slot() {
        let map = BindingMap::defaults();
        let text = map.serialize_ltx();
        assert!(text.starts_with("[gameplay]\n"));
        assert!(text.contains("move_forward|0|0|KeyW\n"));
        assert!(text.contains("move_forward|1|0|ArrowUp\n"));
        assert!(text.contains("interact|0|10|KeyE\n"));
        assert!(text.contains("use|0|0|KeyE\n"));
        assert!(text.contains("ui_back_tab|0|0|Shift+Tab\n"));
        let mut loaded = BindingMap::empty();
        loaded.deserialize_ltx(&text).expect("roundtrip");
        assert_eq!(loaded, map);
        assert_eq!(loaded.serialize_ltx(), text);
        // Runtime edits survive a roundtrip too.
        let mut edited = map.clone();
        edited.rebind(ActionId::Jump, 0, Binding::parse("Shift+J").expect("shift+j"), Context::Gameplay);
        edited.unbind_all(ActionId::Crouch, Context::Gameplay);
        let mut back = BindingMap::empty();
        back.deserialize_ltx(&edited.serialize_ltx()).expect("edited roundtrip");
        assert_eq!(back, edited);
    }

    #[test]
    fn deserialize_skips_comments_and_rejects_garbage() {
        let mut map = BindingMap::defaults();
        let text = "; comment\n# other comment\n\n[gameplay]\n\njump|0|0|Space\n\n[menu]\nui_accept|0|0|Enter\n";
        map.deserialize_ltx(text).expect("comments ok");
        assert_eq!(
            map.actions_for(&key(Key::Space), Modifiers::NONE, Context::Gameplay),
            [ActionId::Jump]
        );
        assert!(map.bindings(ActionId::MoveForward, Context::Gameplay).is_empty());
        let before = map.clone();
        for garbage in [
            "jump|0|0|Space",                     // no section
            "[osd]\njump|0|0|Space",              // unknown context
            "[gameplay]\nnot_an_action|0|0|Space",// unknown action
            "[gameplay]\njump|x|0|Space",         // bad slot
            "[gameplay]\njump|0|high|Space",      // bad priority
            "[gameplay]\njump|0|0|NoSuchKey",     // bad binding
            "[gameplay]\njump|0|0",               // missing field
            "[gameplay]\njump|1|0|Space",         // slot gap
            "[gameplay",                          // malformed header
        ] {
            let err = map.deserialize_ltx(garbage);
            assert!(err.is_err(), "must reject: {garbage}");
            assert_eq!(map, before, "failed parse must not change the map: {garbage}");
        }
    }

    #[test]
    fn bind_spec_parses_cli_form() {
        let spec = parse_bind_spec("jump=KeyJ").expect("jump");
        assert_eq!(spec.context, None);
        assert_eq!(spec.action, ActionId::Jump);
        assert_eq!(spec.binding, Some(Binding::key(Key::KeyJ)));
        assert_eq!(spec.action.default_context(), Context::Gameplay);
        let spec = parse_bind_spec("menu.ui_accept=Shift+F").expect("menu accept");
        assert_eq!(spec.context, Some(Context::Menu));
        assert_eq!(spec.action, ActionId::UiAccept);
        assert_eq!(spec.binding.unwrap().modifiers, Modifiers::shift());
        let spec = parse_bind_spec("jump=none").expect("unbind");
        assert_eq!(spec.binding, None);
        assert!(matches!(
            parse_bind_spec("jump"),
            Err(InputError::BadBindSpec(_))
        ));
        assert!(matches!(
            parse_bind_spec("nope=KeyJ"),
            Err(InputError::UnknownAction(_))
        ));
        assert!(matches!(
            parse_bind_spec("osd.jump=KeyJ"),
            Err(InputError::UnknownContext(_))
        ));
        assert!(matches!(
            parse_bind_spec("jump=NoSuchKey"),
            Err(InputError::UnknownBinding(_))
        ));
    }

    #[test]
    fn save_and_load_file_roundtrip() {
        let dir = std::env::temp_dir().join(format!(
            "gwe_input_test_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let path = dir.join("appdata").join("controls.ltx");
        // Missing file → defaults.
        assert_eq!(BindingMap::load_or_default(&path), BindingMap::defaults());
        let mut map = BindingMap::defaults();
        map.rebind(ActionId::Jump, 0, Binding::key(Key::KeyJ), Context::Gameplay);
        map.save_file(&path).expect("save");
        assert!(path.is_file());
        let loaded = BindingMap::load_or_default(&path);
        assert_eq!(loaded, map);
        // Corrupt file → defaults.
        std::fs::write(&path, "total garbage\n").expect("corrupt");
        assert_eq!(BindingMap::load_or_default(&path), BindingMap::defaults());
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod profile_tests {
    use super::*;
    use std::fs;

    #[test]
    fn updates_reject_corrupt_stale_and_truncated_profiles() {
        let root = std::env::temp_dir().join(format!("gwe-profile-{}", std::process::id()));
        fs::create_dir(&root).unwrap();
        let path = root.join("controls.ltx");
        let defaults = BindingMap::defaults();
        for bad in ["[gameplay]", "[gameplay]
jump|0|0|KeyJ", "[gameplay]
jump|0|0|KeyJ
move_forward|"] {
            fs::write(&path, bad).unwrap();
            assert!(defaults.save_file(&path).is_err());
            assert_eq!(fs::read_to_string(&path).unwrap(), bad);
        }
        fs::write(&path, [0xff]).unwrap();
        assert!(defaults.save_file(&path).is_err());
        defaults.save_checked(&path, None, true).unwrap();
        assert_eq!(fs::read(root.join("controls.ltx.invalid")).unwrap(), [0xff]);
        let raw = fs::read_to_string(&path).unwrap();
        for (i, _) in raw.match_indices(char::from(10)) {
            assert!(BindingMap::parse_profile(&raw[..i]).is_err());
        }
        let lock = fs::File::options().write(true).open(root.join("controls.ltx.lock")).unwrap();
        lock.lock().unwrap();
        assert!(BindingMap::empty().save_file(&path).is_err());
        drop(lock);
        BindingMap::empty().save_checked(&path, Some(&defaults), false).unwrap();
        assert_eq!(BindingMap::load_or_default(&path), BindingMap::empty());
        assert_eq!(fs::read_to_string(root.join("controls.ltx.previous")).unwrap(), raw);
        assert!(defaults.save_checked(&path, Some(&defaults), false).is_err());
        let mut map = defaults.clone();
        map.rebind(ActionId::MoveForward, 0, Binding::parse("WheelUp").unwrap(), Context::Gameplay);
        assert!(map.save_file(&path).is_err());
        assert_eq!(BindingMap::load_or_default(&path), BindingMap::empty());
        fs::remove_dir_all(root).unwrap();
    }
}
