//! Native Lua functions backing `gwe.classes.*` (`register_fn` targets).
//!
//! Every function returns plain [`ScriptValue`]s (strings, numbers, booleans,
//! flat tables with named fields or 1-based arrays). Bad arguments raise a
//! Lua error (never panic); the public Lua surface in `prelude.rs` wraps the
//! mutating natives so they return `true` or `nil, err`.

use std::sync::Arc;

use gwe_script::{NativeFn, ScriptError, ScriptHost, ScriptResult, ScriptValue};

use crate::classes::spawn_read::{
    resolve_classes, CancelToken, SpawnLimits, SpawnReadError, SpawnRequest,
};
use crate::classes::{
    clsid_texts_of, def_by_clsid, def_by_clsid_text, def_by_name, defs, is_a as registry_is_a,
    ClassesInner,
};
use crate::error::LuaApiError;

/// Wraps a closure as a contract-level [`NativeFn`].
fn native<F>(function: F) -> NativeFn
where
    F: Fn(&[ScriptValue]) -> ScriptResult<ScriptValue> + Send + Sync + 'static,
{
    Arc::new(function)
}

fn str_arg<'a>(args: &'a [ScriptValue], index: usize, what: &str) -> ScriptResult<&'a str> {
    match args.get(index) {
        Some(ScriptValue::Str(text)) if !text.is_empty() => Ok(text),
        Some(other) => Err(ScriptError::native(format!(
            "gwe.classes: `{what}` must be a non-empty string, got {}",
            other.type_name()
        ))),
        None => Err(ScriptError::native(format!(
            "gwe.classes: expected a string for `{what}`"
        ))),
    }
}

fn table(entries: Vec<(&str, ScriptValue)>) -> ScriptValue {
    ScriptValue::Table(
        entries
            .into_iter()
            .map(|(key, value)| (ScriptValue::Str(key.to_owned()), value))
            .collect(),
    )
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

/// Registers every `gwe.classes._*` native function on the VM.
pub(crate) fn register(
    host: &Arc<dyn ScriptHost>,
    inner: &Arc<ClassesInner>,
) -> Result<(), LuaApiError> {
    macro_rules! reg {
        ($name:literal, $func:ident) => {{
            let inner = inner.clone();
            host.register_fn($name, native(move |args| $func(&inner, args)))?;
        }};
    }
    reg!("gwe.classes._registry", registry);
    reg!("gwe.classes._register", register_class);
    reg!("gwe.classes._set_section_class", set_section_class);
    reg!("gwe.classes._registered", registered);
    reg!("gwe.classes._registered_count", registered_count);
    reg!("gwe.classes._resolve", resolve);
    reg!("gwe.classes._is_a", is_a);
    reg!("gwe.classes._spawn_list", spawn_list);
    Ok(())
}

/// Class name or CLSID argument.
enum ClassKey {
    Name(String),
    Clsid(i64),
}

impl ClassKey {
    fn parse(value: Option<&ScriptValue>, what: &str) -> ScriptResult<Self> {
        match value {
            Some(ScriptValue::Str(name)) if !name.is_empty() => Ok(Self::Name(name.clone())),
            Some(ScriptValue::Int(clsid)) => Ok(Self::Clsid(*clsid)),
            Some(ScriptValue::Number(n)) if n.is_finite() && n.fract() == 0.0 => {
                Ok(Self::Clsid(*n as i64))
            }
            Some(other) => Err(ScriptError::native(format!(
                "gwe.classes: `{what}` must be a class name or integer clsid, got {}",
                other.type_name()
            ))),
            None => Err(ScriptError::native(format!(
                "gwe.classes: expected a class name or clsid for `{what}`"
            ))),
        }
    }
}

/// `gwe.classes._registry()` -> array of `{ name, parent, clsid, script_class, category }`.
fn registry(_inner: &ClassesInner, _args: &[ScriptValue]) -> ScriptResult<ScriptValue> {
    let list: Vec<(ScriptValue, ScriptValue)> = defs()
        .into_iter()
        .enumerate()
        .map(|(index, def)| {
            (
                ScriptValue::Int(index as i64 + 1),
                table(vec![
                    ("name", ScriptValue::Str(def.name.clone())),
                    (
                        "parent",
                        def.parent.map(ScriptValue::Str).unwrap_or(ScriptValue::Nil),
                    ),
                    (
                        "clsid",
                        def.clsid.map(ScriptValue::Int).unwrap_or(ScriptValue::Nil),
                    ),
                    (
                        "script_class",
                        def.script_class
                            .map(ScriptValue::Str)
                            .unwrap_or(ScriptValue::Nil),
                    ),
                    ("category", ScriptValue::Str(def.category)),
                    ("clsid_texts", str_list(&clsid_texts_of(&def.name))),
                ]),
            )
        })
        .collect();
    Ok(ScriptValue::Table(list))
}

/// `gwe.classes._register(key, script_class)` ->
/// `{ key, script_class, class_name?, clsid?, clsid_texts }`.
///
/// `key` may be a registry class name (`"cse_alife_item"`), an 8-character
/// X-Ray CLSID text from an LTX `class = <text>` (`"AI_STL_S"`, `"O_ACTOR"`),
/// an integer CLSID hash (`ClassDef::clsid`) or any other non-empty name
/// (script class names / test keys).
fn register_class(inner: &ClassesInner, args: &[ScriptValue]) -> ScriptResult<ScriptValue> {
    let key = ClassKey::parse(args.first(), "class")?;
    let script_class = str_arg(args, 1, "script_class")?.to_owned();
    let (primary_key, class_name, clsid, mut clsid_texts): (
        String,
        Option<String>,
        Option<i64>,
        Vec<String>,
    ) = match &key {
        ClassKey::Name(name) => {
            if let Some(def) = def_by_name(name) {
                let clsid = def.clsid;
                let texts = clsid_texts_of(&def.name);
                (def.name.clone(), Some(def.name), clsid, texts)
            } else if let Some(def) = def_by_clsid_text(name) {
                let clsid = def.clsid;
                let mut texts = clsid_texts_of(&def.name);
                if !texts.iter().any(|text| text == name) {
                    texts.push(name.clone());
                }
                (def.name.clone(), Some(def.name), clsid, texts)
            } else {
                (name.clone(), None, None, Vec::new())
            }
        }
        ClassKey::Clsid(clsid) => match def_by_clsid(*clsid) {
            Some(def) => {
                let texts = clsid_texts_of(&def.name);
                (def.name.clone(), Some(def.name), Some(*clsid), texts)
            }
            None => (clsid.to_string(), None, Some(*clsid), Vec::new()),
        },
    };
    clsid_texts.sort();
    clsid_texts.dedup();
    {
        let mut state = inner.lock();
        state.register(&primary_key, class_name.as_deref(), clsid, &script_class);
        // Every CLSID text of the class (primary, factory variants and
        // GlobalWar aliases) resolves by its own numeric hash too, so
        // `gwe.classes.resolve(obj:clsid())` works for a non-primary
        // `class = <text>` value.
        for text in &clsid_texts {
            let hash = i64::from(gwe_classes::clsid_from_text(text));
            state.by_clsid.insert(hash, script_class.clone());
        }
    }
    let mut entries = vec![
        ("key", ScriptValue::Str(primary_key)),
        ("script_class", ScriptValue::Str(script_class)),
    ];
    if let Some(name) = class_name {
        entries.push(("class_name", ScriptValue::Str(name)));
    }
    if let Some(clsid) = clsid {
        entries.push(("clsid", ScriptValue::Int(clsid)));
    }
    entries.push(("clsid_texts", str_list(&clsid_texts)));
    Ok(table(entries))
}

/// `gwe.classes._set_section_class(section, class_name | false)`.
fn set_section_class(inner: &ClassesInner, args: &[ScriptValue]) -> ScriptResult<ScriptValue> {
    let section = str_arg(args, 0, "section")?.to_owned();
    match args.get(1) {
        Some(ScriptValue::Str(class_name)) if !class_name.is_empty() => {
            inner.lock().set_section(&section, Some(class_name.clone()));
            Ok(ScriptValue::Bool(true))
        }
        Some(ScriptValue::Bool(false)) | None | Some(ScriptValue::Nil) => {
            inner.lock().set_section(&section, None);
            Ok(ScriptValue::Bool(true))
        }
        Some(other) => Err(ScriptError::native(format!(
            "gwe.classes: `class_name` must be a non-empty string or false, got {}",
            other.type_name()
        ))),
    }
}

/// `gwe.classes._registered()` -> `{ { key, script_class }, ... }`.
fn registered(inner: &ClassesInner, _args: &[ScriptValue]) -> ScriptResult<ScriptValue> {
    let state = inner.lock();
    Ok(ScriptValue::Table(
        state
            .registered
            .iter()
            .enumerate()
            .map(|(index, reg)| {
                (
                    ScriptValue::Int(index as i64 + 1),
                    table(vec![
                        ("key", ScriptValue::Str(reg.key.clone())),
                        ("script_class", ScriptValue::Str(reg.script_class.clone())),
                    ]),
                )
            })
            .collect(),
    ))
}

/// `gwe.classes._registered_count()` -> number of registrations.
fn registered_count(inner: &ClassesInner, _args: &[ScriptValue]) -> ScriptResult<ScriptValue> {
    Ok(ScriptValue::Int(inner.lock().registered.len() as i64))
}

/// `gwe.classes._resolve(key)` -> script class name | nil.
fn resolve(inner: &ClassesInner, args: &[ScriptValue]) -> ScriptResult<ScriptValue> {
    let key = ClassKey::parse(args.first(), "class")?;
    let state = inner.lock();
    let found = match key {
        ClassKey::Name(name) => state.by_name.get(&name).or_else(|| {
            // A CLSID text (`AI_STL_S`, `O_ACTOR`) or a class name with
            // different case resolves via the registry's canonical name.
            def_by_clsid_text(&name)
                .or_else(|| def_by_name(&name))
                .and_then(|def| state.by_name.get(&def.name))
        }),
        ClassKey::Clsid(clsid) => state.by_clsid.get(&clsid),
    };
    Ok(match found {
        Some(script_class) => ScriptValue::Str(script_class.clone()),
        None => ScriptValue::Nil,
    })
}

/// `gwe.classes._is_a(class_name, base_name)` -> bool.
fn is_a(_inner: &ClassesInner, args: &[ScriptValue]) -> ScriptResult<ScriptValue> {
    let name = str_arg(args, 0, "class")?;
    let base = str_arg(args, 1, "base")?;
    Ok(ScriptValue::Bool(registry_is_a(name, base)))
}

/// Options of `gwe.classes._spawn_list(opts)`.
struct SpawnOpts {
    path: Option<String>,
    level: Option<String>,
    all: bool,
    limit: Option<usize>,
}

fn parse_spawn_opts(args: &[ScriptValue]) -> ScriptResult<SpawnOpts> {
    let opts = match args.first() {
        None | Some(ScriptValue::Nil) => return Ok(SpawnOpts { path: None, level: None, all: false, limit: None }),
        Some(ScriptValue::Table(_)) => Some(&args[0]),
        Some(other) => {
            return Err(ScriptError::native(format!(
                "gwe.classes.spawn_all: opts must be a table, got {}",
                other.type_name()
            )))
        }
    };
    let field = |key: &str| opts.and_then(|value| value.table_get(key));
    let opt_string = |key: &str| -> ScriptResult<Option<String>> {
        match field(key) {
            None | Some(ScriptValue::Nil) => Ok(None),
            Some(ScriptValue::Str(text)) if !text.is_empty() => Ok(Some(text.clone())),
            Some(other) => Err(ScriptError::native(format!(
                "gwe.classes.spawn_all: `{key}` must be a non-empty string, got {}",
                other.type_name()
            ))),
        }
    };
    let path = opt_string("path")?;
    let level = opt_string("level")?;
    let all = match field("all") {
        None | Some(ScriptValue::Nil) => false,
        Some(ScriptValue::Bool(flag)) => *flag,
        Some(other) => {
            return Err(ScriptError::native(format!(
                "gwe.classes.spawn_all: `all` must be a boolean, got {}",
                other.type_name()
            )))
        }
    };
    let limit = match field("limit") {
        None | Some(ScriptValue::Nil) => None,
        Some(value) => match value.as_i64() {
            Some(n) if n >= 0 => Some(n as usize),
            _ => {
                return Err(ScriptError::native(
                    "gwe.classes.spawn_all: `limit` must be a non-negative integer",
                ))
            }
        },
    };
    Ok(SpawnOpts {
        path,
        level,
        all,
        limit,
    })
}

fn error(message: impl Into<String>) -> ScriptError {
    ScriptError::native(format!("gwe.classes.spawn_all: {}", message.into()))
}

/// `gwe.classes._spawn_list(opts)` -> `{ source, source_root, format, count,
/// listed, warnings, objects }`.
///
/// All file reading, container indexing, record parsing and config/class
/// resolution run off the VM thread in `spawn_read` (paced by record/time
/// budgets, bounded before allocation); the VM thread only converts the
/// finished immutable range into Lua values and publishes it at this call
/// boundary (review 95 L3).
fn spawn_list(inner: &ClassesInner, args: &[ScriptValue]) -> ScriptResult<ScriptValue> {
    let opts = parse_spawn_opts(args)?;
    let request = match (opts.path.as_deref(), opts.all, opts.level.as_deref()) {
        (Some(path), _, _) => SpawnRequest::Path(path.to_owned()),
        (None, false, Some(level)) => SpawnRequest::Level(level.to_owned()),
        _ => SpawnRequest::All,
    };
    let limit = opts.limit.filter(|&n| n > 0);
    let root = inner.root().to_path_buf();
    let reader = inner.spawn_reader();
    let configs = inner.configs_handle();
    let limits = SpawnLimits::default();
    let worker = std::thread::Builder::new()
        .name("gwe-spawn-read".to_owned())
        .spawn(move || {
            let token = CancelToken::new();
            let mut cancelled = |_: usize| token.is_cancelled();
            let mut list = reader.list(&root, &request, limit, &limits, &mut cancelled)?;
            let config_db = configs.get();
            let resolved = resolve_classes(std::mem::take(&mut list.records), &config_db);
            Ok::<_, SpawnReadError>((list, resolved))
        })
        .map_err(|e| error(format!("cannot start the spawn reader: {e}")))?;
    let joined = worker
        .join()
        .map_err(|_| error("the spawn reader thread panicked"))?;
    let (list, resolved) = joined.map_err(|e| error(e.to_string()))?;
    let objects: Vec<(ScriptValue, ScriptValue)> = resolved
        .into_iter()
        .enumerate()
        .map(|(index, record)| {
            let head = record.head;
            (
                ScriptValue::Int(index as i64 + 1),
                table(vec![
                    ("spawn_id", ScriptValue::Int(i64::from(head.spawn_id))),
                    ("id", ScriptValue::Int(i64::from(head.id))),
                    ("parent", ScriptValue::Int(i64::from(head.parent))),
                    ("section", ScriptValue::Str(head.section)),
                    ("name", ScriptValue::Str(head.name)),
                    ("x", ScriptValue::Number(f64::from(head.position[0]))),
                    ("y", ScriptValue::Number(f64::from(head.position[1]))),
                    ("z", ScriptValue::Number(f64::from(head.position[2]))),
                    ("ax", ScriptValue::Number(f64::from(head.angle[0]))),
                    ("ay", ScriptValue::Number(f64::from(head.angle[1]))),
                    ("az", ScriptValue::Number(f64::from(head.angle[2]))),
                    (
                        "respawn_time",
                        ScriptValue::Int(i64::from(head.respawn_time)),
                    ),
                    ("flags", ScriptValue::Int(i64::from(head.flags))),
                    ("version", ScriptValue::Int(i64::from(head.version))),
                    (
                        "class_text",
                        record
                            .class_text
                            .map(ScriptValue::Str)
                            .unwrap_or(ScriptValue::Nil),
                    ),
                    (
                        "class_name",
                        record
                            .class_name
                            .map(ScriptValue::Str)
                            .unwrap_or(ScriptValue::Nil),
                    ),
                    (
                        "class_id",
                        record.class_id.map(ScriptValue::Int).unwrap_or(ScriptValue::Nil),
                    ),
                ]),
            )
        })
        .collect();
    Ok(table(vec![
        ("source", ScriptValue::Str(list.source.display().to_string())),
        (
            "source_root",
            ScriptValue::Str(list.source_root.display().to_string()),
        ),
        (
            "format",
            ScriptValue::Str(list.format.as_str().to_owned()),
        ),
        ("count", ScriptValue::Int(list.count as i64)),
        ("listed", ScriptValue::Int(list.listed as i64)),
        ("warnings", str_list(&list.warnings)),
        ("objects", ScriptValue::Table(objects)),
    ]))
}
