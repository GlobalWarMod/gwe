//! Native Lua functions backing `gwe.input.*` (`register_fn` targets).
//!
//! Every function returns plain [`ScriptValue`]s (strings, numbers, booleans,
//! flat tables with named fields or 1-based arrays). The public Lua surface
//! (`prelude.rs`) wraps the mutation natives so `rebind`/`unbind`/`reset`
//! return `true` or `nil, err`. Bad arguments raise a Lua error (never panic).

use std::sync::atomic::Ordering;
use std::sync::Arc;

use gwe_input::{
    ActionId, Binding, BindingMap, BindingSlot, Context, DEFAULT_PRIORITY,
};
use gwe_script::{NativeFn, ScriptError, ScriptHost, ScriptResult, ScriptValue};

use crate::error::LuaApiError;
use crate::input::{InputInner, SharedInput};

/// Wraps a closure as a contract-level [`NativeFn`].
fn native<F>(function: F) -> NativeFn
where
    F: Fn(&[ScriptValue]) -> ScriptResult<ScriptValue> + Send + Sync + 'static,
{
    Arc::new(function)
}

fn str_arg<'a>(args: &'a [ScriptValue], index: usize, what: &str) -> ScriptResult<&'a str> {
    args.get(index)
        .and_then(ScriptValue::as_str)
        .ok_or_else(|| ScriptError::native(format!("gwe.input: expected a string for `{what}`")))
}

fn action_arg(args: &[ScriptValue], index: usize) -> ScriptResult<ActionId> {
    let name = str_arg(args, index, "action")?;
    ActionId::from_name(name)
        .ok_or_else(|| ScriptError::native(format!("gwe.input: unknown action `{name}`")))
}

fn slot_arg(args: &[ScriptValue], index: usize) -> ScriptResult<BindingSlot> {
    let value = args
        .get(index)
        .and_then(ScriptValue::as_i64)
        .ok_or_else(|| ScriptError::native("gwe.input: expected an integer for `slot`"))?;
    u32::try_from(value)
        .map_err(|_| ScriptError::native("gwe.input: `slot` must be in 0..=4294967295"))
}

/// Optional context argument (`nil` / absent = `None`).
fn context_arg(args: &[ScriptValue], index: usize) -> ScriptResult<Option<Context>> {
    match args.get(index) {
        None | Some(ScriptValue::Nil) => Ok(None),
        Some(ScriptValue::Str(text)) => Context::from_name(text).map(Some).ok_or_else(|| {
            ScriptError::native(format!("gwe.input: unknown context `{text}`"))
        }),
        Some(other) => Err(ScriptError::native(format!(
            "gwe.input: context must be a string, got {}",
            other.type_name()
        ))),
    }
}

fn str_list(items: &[String]) -> ScriptValue {
    ScriptValue::Table(
        items
            .iter()
            .enumerate()
            .map(|(index, item)| {
                (
                    ScriptValue::Int(index as i64 + 1),
                    ScriptValue::Str(item.clone()),
                )
            })
            .collect(),
    )
}

fn table(entries: Vec<(&str, ScriptValue)>) -> ScriptValue {
    ScriptValue::Table(
        entries
            .into_iter()
            .map(|(key, value)| (ScriptValue::Str(key.to_owned()), value))
            .collect(),
    )
}

/// Mutation result table: `{ ok = true, err = "<text>" }`.
fn outcome(ok: bool, err: Option<String>) -> ScriptValue {
    let mut entries = vec![("ok", ScriptValue::Bool(ok))];
    if let Some(message) = err {
        entries.push(("err", ScriptValue::Str(message)));
    }
    table(entries)
}

/// Applies `mutate` to a copy of the shared layout, saves it to
/// `appdata/controls.ltx` and only then replaces the live layout (a failed
/// write leaves the live layout untouched). Returns the closure's value.
fn commit_map<R>(
    inner: &InputInner,
    mutate: impl FnOnce(&mut BindingMap) -> R,
) -> Result<R, String> {
    if inner.registering_ui.load(Ordering::Acquire) {
        return Err("cannot save controls while registering a UI screen".into());
    }
    let base = inner.shared.map();
    let mut map = base.clone();
    let value = mutate(&mut map);
    map.save_checked(&inner.controls_path, Some(&base), false)
        .map_err(|error| format!("save {}: {error}", inner.controls_path.display()))?;
    inner.shared.replace_map(map);
    Ok(value)
}

/// Registers every `gwe.input.*` native function on the VM.
pub(crate) fn register(host: &Arc<dyn ScriptHost>, inner: &Arc<InputInner>) -> Result<(), LuaApiError> {
    macro_rules! reg {
        ($name:literal, $func:ident) => {{
            let inner = inner.clone();
            host.register_fn($name, native(move |args| $func(&inner, args)))?;
        }};
    }
    reg!("gwe.input._actions", actions);
    reg!("gwe.input._bindings", bindings);
    reg!("gwe.input._entries", entries);
    reg!("gwe.input._rebind", rebind);
    reg!("gwe.input._unbind", unbind);
    reg!("gwe.input._unbind_all", unbind_all);
    reg!("gwe.input._reset", reset);
    reg!("gwe.input._conflicts", conflicts);
    reg!("gwe.input._save", save);
    reg!("gwe.input._context", context);
    reg!("gwe.input._start_capture", start_capture);
    reg!("gwe.input._cancel_capture", cancel_capture);
    reg!("gwe.input._is_capturing", is_capturing);
    Ok(())
}

fn actions(_inner: &InputInner, _args: &[ScriptValue]) -> ScriptResult<ScriptValue> {
    let list = ActionId::ALL
        .iter()
        .enumerate()
        .map(|(index, action)| {
            (
                ScriptValue::Int(index as i64 + 1),
                table(vec![
                    ("name", ScriptValue::Str(action.name().to_owned())),
                    (
                        "context",
                        ScriptValue::Str(action.default_context().name().to_owned()),
                    ),
                    ("ui", ScriptValue::Bool(action.is_ui())),
                ]),
            )
        })
        .collect();
    Ok(ScriptValue::Table(list))
}

fn bindings(inner: &InputInner, args: &[ScriptValue]) -> ScriptResult<ScriptValue> {
    let action = action_arg(args, 0)?;
    let context = context_arg(args, 1)?.unwrap_or_else(|| action.default_context());
    let map = inner.shared.map();
    let names: Vec<String> = map
        .bindings(action, context)
        .iter()
        .map(Binding::to_string)
        .collect();
    Ok(str_list(&names))
}

fn entries(inner: &InputInner, args: &[ScriptValue]) -> ScriptResult<ScriptValue> {
    let context = context_arg(args, 0)?.unwrap_or_else(|| inner.shared.context());
    let map = inner.shared.map();
    let list = map
        .entries(context)
        .into_iter()
        .enumerate()
        .map(|(index, entry)| {
            (
                ScriptValue::Int(index as i64 + 1),
                table(vec![
                    ("action", ScriptValue::Str(entry.action.name().to_owned())),
                    ("slot", ScriptValue::Int(i64::from(entry.slot))),
                    ("priority", ScriptValue::Int(i64::from(entry.priority))),
                    ("binding", ScriptValue::Str(entry.binding.to_string())),
                    ("context", ScriptValue::Str(entry.context.name().to_owned())),
                ]),
            )
        })
        .collect();
    Ok(ScriptValue::Table(list))
}

fn rebind(inner: &InputInner, args: &[ScriptValue]) -> ScriptResult<ScriptValue> {
    let action = action_arg(args, 0)?;
    let slot = slot_arg(args, 1)?;
    let binding_text = str_arg(args, 2, "binding")?;
    let context = context_arg(args, 3)?.unwrap_or_else(|| action.default_context());
    let binding = match Binding::parse(binding_text) {
        Ok(binding) => binding,
        Err(error) => {
            return Ok(outcome(
                false,
                Some(format!("invalid binding `{binding_text}`: {error}")),
            ))
        }
    };
    let saved = commit_map(inner, |map| {
        map.rebind(action, slot, binding, context);
        let conflicts: Vec<String> = map
            .conflicts_for(&binding, context)
            .into_iter()
            .filter(|other| *other != action)
            .map(|other| other.name().to_owned())
            .collect();
        conflicts
    });
    Ok(match saved {
        Ok(conflicts) => table(vec![
            ("ok", ScriptValue::Bool(true)),
            ("conflicts", str_list(&conflicts)),
        ]),
        Err(error) => outcome(false, Some(error)),
    })
}

fn unbind(inner: &InputInner, args: &[ScriptValue]) -> ScriptResult<ScriptValue> {
    let action = action_arg(args, 0)?;
    let slot = slot_arg(args, 1)?;
    let context = context_arg(args, 2)?.unwrap_or_else(|| action.default_context());
    Ok(match commit_map(inner, |map| map.unbind(action, slot, context)) {
        Ok(_) => outcome(true, None),
        Err(error) => outcome(false, Some(error)),
    })
}

fn unbind_all(inner: &InputInner, args: &[ScriptValue]) -> ScriptResult<ScriptValue> {
    let action = action_arg(args, 0)?;
    let context = context_arg(args, 1)?.unwrap_or_else(|| action.default_context());
    Ok(match commit_map(inner, |map| map.unbind_all(action, context)) {
        Ok(_) => outcome(true, None),
        Err(error) => outcome(false, Some(error)),
    })
}

fn reset(inner: &InputInner, args: &[ScriptValue]) -> ScriptResult<ScriptValue> {
    let context = context_arg(args, 0)?;
    let result = commit_map(inner, |map| match context {
        None => map.reset_defaults(),
        Some(ctx) => {
            let defaults = BindingMap::defaults();
            for action in ActionId::ALL {
                map.unbind_all(*action, ctx);
                for (slot, binding) in defaults.bindings(*action, ctx).iter().enumerate() {
                    let priority = defaults
                        .priority(*action, slot as BindingSlot, ctx)
                        .unwrap_or(DEFAULT_PRIORITY);
                    map.add_binding(*action, *binding, priority, ctx);
                }
            }
        }
    });
    Ok(match result {
        Ok(()) => outcome(true, None),
        Err(error) => outcome(false, Some(error)),
    })
}

fn conflicts(inner: &InputInner, args: &[ScriptValue]) -> ScriptResult<ScriptValue> {
    let binding_text = str_arg(args, 0, "binding")?;
    let binding = Binding::parse(binding_text)
        .map_err(|error| ScriptError::native(format!("gwe.input.conflicts: {error}")))?;
    let context = context_arg(args, 1)?.unwrap_or_else(|| inner.shared.context());
    let map = inner.shared.map();
    let names: Vec<String> = map
        .conflicts_for(&binding, context)
        .into_iter()
        .map(|action| action.name().to_owned())
        .collect();
    Ok(str_list(&names))
}

fn save(inner: &InputInner, _args: &[ScriptValue]) -> ScriptResult<ScriptValue> {
    let map = inner.shared.map();
    if inner.registering_ui.load(Ordering::Acquire) {
        return Ok(ScriptValue::Bool(false));
    }
    match map.save_checked(&inner.controls_path, Some(&map), false) {
        Ok(()) => Ok(ScriptValue::Bool(true)),
        Err(error) => {
            log::warn!(
                target: "gwe_lua",
                "gwe.input.save: {}: {error}",
                inner.controls_path.display()
            );
            Ok(ScriptValue::Bool(false))
        }
    }
}

fn context(inner: &InputInner, _args: &[ScriptValue]) -> ScriptResult<ScriptValue> {
    Ok(ScriptValue::Str(inner.shared.context().name().to_owned()))
}

fn start_capture(inner: &InputInner, _args: &[ScriptValue]) -> ScriptResult<ScriptValue> {
    Ok(ScriptValue::Bool(inner.shared.start_capture()))
}

fn cancel_capture(inner: &InputInner, _args: &[ScriptValue]) -> ScriptResult<ScriptValue> {
    Ok(ScriptValue::Bool(inner.shared.cancel_capture()))
}

fn is_capturing(inner: &InputInner, _args: &[ScriptValue]) -> ScriptResult<ScriptValue> {
    Ok(ScriptValue::Bool(inner.shared.is_capturing()))
}

/// Shared accessor used by tests (not part of the Lua surface).
#[allow(dead_code)]
fn shared(inner: &InputInner) -> &SharedInput {
    &inner.shared
}
