//! Module registrations staged and published by a single VM command.
//! The VM owns the transaction boundary, including calls through ScriptHost.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, Weak};

use gwe_script::{ScriptError, ScriptHost, ScriptValue};

use crate::classes::{ClassesInner, ClassesState};
use crate::ui::{UiInner, UiSnapshot};
use crate::{GweCommand, LogicShared, LuaApiError, ScriptStoreRef, SharedDialogs, SharedNet};

type Command = (GweCommand, Option<Weak<()>>);

/// A strong lease exists only for a live or provisional module generation.
/// Consumers keep weak leases, so a repeating timer cannot keep its owner alive.
#[derive(Default)]
pub(crate) struct CommandQueue {
    leases: HashMap<i64, Arc<()>>,
    ready: Vec<Command>,
    staged: Option<Vec<Command>>,
    retiring: bool,
}

impl CommandQueue {
    pub(crate) fn push(&mut self, generation: Option<i64>, command: GweCommand, limit: usize) -> bool {
        if self.retiring {
            return false;
        }
        let lease = match generation {
            Some(id) => match self.leases.get(&id) {
                Some(lease) => Some(Arc::downgrade(lease)),
                None => return false,
            },
            None => None,
        };
        if self.ready.len() + self.staged.as_ref().map_or(0, Vec::len) >= limit {
            return false;
        }
        self.staged.as_mut().unwrap_or(&mut self.ready).push((command, lease));
        true
    }

    pub(crate) fn retire_entity(&mut self, id: u64) -> usize {
        let mut removed = 0;
        for queue in std::iter::once(&mut self.ready).chain(self.staged.iter_mut()) {
            let count = queue.len();
            queue.retain(|(command, _)| !matches!(command,
                GweCommand::MoveTo { entity, .. } | GweCommand::SetGoal { entity, .. }
                    if *entity == id
            ));
            removed += count - queue.len();
        }
        removed
    }

    pub(crate) fn take(&mut self) -> Vec<Command> {
        std::mem::take(&mut self.ready)
    }

    fn begin(&mut self, generation: Option<i64>) {
        if let Some(id) = generation {
            self.leases.insert(id, Arc::new(()));
        }
        self.staged = Some(Vec::new());
    }

    fn finish(&mut self, revoke: Option<i64>, commit: bool) {
        self.retiring = false;
        if let Some(id) = revoke {
            self.leases.remove(&id);
        }
        let pending = self.staged.take().unwrap_or_default();
        if commit {
            self.ready.retain(|(_, lease)| lease.as_ref().is_none_or(|l| l.strong_count() > 0));
            self.ready.extend(pending);
        }
    }
}

struct Snapshot {
    ui: UiSnapshot,
    classes: ClassesState,
    restore_store: Option<Box<dyn FnOnce() + Send>>,
}

impl Snapshot {
    fn capture(ui: &UiInner, classes: &ClassesInner, store: Option<&ScriptStoreRef>) -> Self {
        Self {
            ui: ui.snapshot(),
            classes: classes.lock().clone(),
            restore_store: store.and_then(|s| s.checkpoint()),
        }
    }

    fn restore(self, ui: &UiInner, classes: &ClassesInner) {
        ui.restore(self.ui);
        *classes.lock() = self.classes;
        if let Some(restore) = self.restore_store {
            restore();
        }
    }
}

struct Stage {
    module: String,
    old: Option<i64>,
    new: Option<i64>,
    original: Snapshot,
    candidate: Option<Snapshot>,
    logic: LogicShared,
    dialogs: SharedDialogs,
    net: SharedNet,
}

#[derive(Clone, Default)]
pub(crate) struct Registrations(Arc<Mutex<Option<Stage>>>);

impl Registrations {
    pub(crate) fn logic(&self, active: &LogicShared) -> LogicShared {
        match self.0.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
            None => active.clone(),
            Some(stage) if stage.candidate.is_some() => LogicShared::retiring(),
            Some(stage) => stage.logic.clone(),
        }
    }

    pub(crate) fn dialogs(&self, active: &SharedDialogs) -> SharedDialogs {
        match self.0.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
            None => active.clone(),
            Some(stage) if stage.candidate.is_some() => SharedDialogs::empty(),
            Some(stage) => stage.dialogs.clone(),
        }
    }

    pub(crate) fn net(&self, active: &SharedNet) -> SharedNet {
        match self.0.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
            None => active.clone(),
            Some(stage) if stage.candidate.is_some() => SharedNet::new(),
            Some(stage) => stage.net.clone(),
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn install(
        self,
        host: &Arc<dyn ScriptHost>,
        logic: LogicShared,
        dialogs: SharedDialogs,
        net: SharedNet,
        ui: Arc<UiInner>,
        classes: Arc<ClassesInner>,
        commands: Arc<Mutex<CommandQueue>>,
        store: Option<ScriptStoreRef>,
    ) -> Result<(), LuaApiError> {
        host.register_fn("__gwe_registration_phase", Arc::new(move |args| {
            let mut slot = self.0.lock().unwrap_or_else(|e| e.into_inner());
            let mut queue = commands.lock().unwrap_or_else(|e| e.into_inner());
            let phase = args.first().and_then(ScriptValue::as_str);
            if phase == Some("begin") {
                let module = args.get(1).and_then(ScriptValue::as_str)
                    .ok_or_else(|| ScriptError::native("module name missing"))?;
                let old = args.get(2).and_then(ScriptValue::as_i64);
                let new = args.get(3).and_then(ScriptValue::as_i64);
                queue.begin(new);
                *slot = Some(Stage {
                    module: module.to_owned(), old, new,
                    original: Snapshot::capture(&ui, &classes, store.as_ref()),
                    candidate: None,
                    logic: logic.staged(module),
                    dialogs: dialogs.staged(module),
                    net: net.staged(),
                });
            } else if phase == Some("retire") {
                let stage = slot.as_mut().ok_or_else(|| ScriptError::native("no candidate"))?;
                stage.candidate = Some(Snapshot::capture(&ui, &classes, store.as_ref()));
                ui.restore(stage.original.ui.clone());
                *classes.lock() = stage.original.classes.clone();
                queue.retiring = true;
            } else if let Some(stage) = slot.take() {
                if phase == Some("commit") {
                    if let Some(candidate) = stage.candidate {
                        candidate.restore(&ui, &classes);
                    }
                    stage.logic.finish_module_reload(&stage.module, true);
                    stage.dialogs.finish_module_reload(&stage.module, true);
                    logic.replace_registrations(&stage.logic);
                    dialogs.replace_registrations(&stage.dialogs);
                    logic.finish_commands(&stage.logic, stage.old, true);
                    net.finish_outgoing(&stage.net, stage.old, true);
                    queue.finish(stage.old, true);
                } else {
                    logic.finish_commands(&stage.logic, stage.old, false);
                    net.finish_outgoing(&stage.net, stage.old, false);
                    stage.original.restore(&ui, &classes);
                    queue.finish(stage.new, false);
                }
            }
            Ok(ScriptValue::Nil)
        }))?;
        host.eval(LIFECYCLE)?;
        Ok(())
    }
}

const LIFECYCLE: &str = r#"
local phase, install = __gwe_registration_phase, __gwe_install_lifecycle
__gwe_registration_phase, __gwe_install_lifecycle = nil, nil
local events, net, ai, dl = gwe.events, gwe.net, gwe.ai, gwe.dialogs
local ui, save, input, classes = gwe.ui, gwe.save, gwe.input, gwe.classes
local gen, xray = gwe._generation, rawget(gwe, "_xray_callbacks")

-- Copy registration containers, preserving the original functions, targets,
-- registration order and IDs. No candidate can edit the rollback snapshot.
local function copy(t)
    local result = {}
    for k, v in pairs(t) do result[k] = v end
    return result
end
local function listeners(source, remove)
    local result = {}
    for name, old in pairs(source) do
        local list = {}
        for _, entry in ipairs(old) do
            if not remove or gen(entry.invoke or entry.fn) ~= remove then
                list[#list + 1] = copy(entry)
            end
        end
        if #list > 0 then result[name] = list end
    end
    return result
end
local function hooks(source, remove)
    local result = {}
    for _, hook in ipairs(source) do
        if not remove or gen(hook.fn) ~= remove then result[#result + 1] = hook end
    end
    return result
end
local function functions(source, remove)
    local result = {}
    for key, fn in pairs(source) do
        if not remove or gen(fn) ~= remove then result[key] = fn end
    end
    return result
end
local function callbacks(source, remove)
    local result = {}
    for name, screen in pairs(source) do
        local nodes = {}
        for id, entries in pairs(screen) do nodes[id] = functions(entries, remove) end
        result[name] = nodes
    end
    return result
end
local function snapshot(remove)
    local capture = input._capture_cb
    if remove and gen(capture) == remove then capture = nil end
    return {
        events = listeners(events._subs, remove), rpc = listeners(net._rpcs, remove),
        selectors = functions(ai._selectors, remove), predicates = functions(dl._predicates, remove),
        actions = functions(dl._actions, remove), save = hooks(save._save_hooks, remove),
        load = hooks(save._load_hooks, remove), seq = save._seq, capture = capture,
        ui = callbacks(ui._callbacks, remove), old_ui = callbacks(ui._callbacks_old, remove),
        themes = copy(ui._themes),
        xray = xray and listeners(xray(), remove),
    }
end
local function apply(t)
    events._subs, net._rpcs = t.events, t.rpc
    ai._selectors, dl._predicates, dl._actions = t.selectors, t.predicates, t.actions
    save._save_hooks, save._load_hooks, save._seq = t.save, t.load, t.seq
    ui._callbacks, ui._callbacks_old, ui._themes = t.ui, t.old_ui, t.themes
    input._capture_cb = t.capture
    if xray then xray(t.xray) end
end

install(function(name, old, new)
    local original, candidate = snapshot()
    local previous_capture = input.is_capturing()
    local original_classes = classes._checkpoint()
    local rollback_db = rawget(_G, "__gwe_db_checkpoint")
    rollback_db = rollback_db and rollback_db()
    local prepared = snapshot(old)
    local prepared_classes, candidate_capture
    classes._begin_module_reload(name)
    phase("begin", name, old, new)
    apply(prepared)
    local retire_db = rawget(_G, "__gwe_db_retire")
    if old and retire_db then retire_db(old) end
    local candidate_db
    return function(action)
        if action == "retire" then
            candidate = snapshot()
            local checkpoint = rawget(_G, "__gwe_db_checkpoint")
            candidate_db = checkpoint and checkpoint()
            candidate_capture = input.is_capturing()
            prepared_classes = classes._checkpoint()
            original_classes()
            apply(original)
            -- Unload runs against a disposable copy. It can remove every
            -- registration and still fail without damaging either generation.
            apply(snapshot())
            phase(action)
            return
        end
        local commit = action == "commit"
        -- Same-name declarations replace methods in place. Resolve the
        -- destructor against the generation being retired, even if the old
        -- on_unload mutated a method before it failed.
        if prepared_classes then
            if commit then original_classes() else prepared_classes() end
        end
        classes._finish_module_reload(name, commit)
        if not commit then
            original_classes()
            if rollback_db then rollback_db() end
            apply(original)
            if previous_capture then input._start_capture() else input._cancel_capture() end
        elseif candidate then
            prepared_classes()
            if candidate_db then candidate_db() end
            apply(candidate)
            if candidate_capture and candidate.capture then input._start_capture() else input._cancel_capture() end
        end
        -- Only standalone screen reloads use the one-screen backup.
        if commit then ui._callbacks_old = {} end
        phase(action)
    end
end)
"#;
