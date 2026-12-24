//! Native Lua functions backing `gwe.classes.*` (`register_fn` targets).
//!
//! Every function returns plain [`ScriptValue`]s (strings, numbers, booleans,
//! flat tables with named fields or 1-based arrays). Bad arguments raise a
//! Lua error (never panic); the public Lua surface in `prelude.rs` wraps the
//! mutating natives so they return `true` or `nil, err`.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use gwe_alife::spawn::SpawnFile;
use gwe_script::{NativeFn, ScriptError, ScriptHost, ScriptResult, ScriptValue};

use crate::classes::{
    clsid_of_class_text, clsid_texts_of, def_by_clsid, def_by_clsid_text, def_by_name, defs,
    is_a as registry_is_a, ClassesInner,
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

#[derive(Clone, Copy, PartialEq, Eq)]
enum SpawnFormat {
    All,
    Level,
}

impl SpawnFormat {
    fn as_str(self) -> &'static str {
        match self {
            Self::All => "all",
            Self::Level => "level",
        }
    }
}

fn load_spawn_file(path: &Path, format: SpawnFormat) -> ScriptResult<SpawnFile> {
    match format {
        SpawnFormat::All => SpawnFile::load_all_spawn_file(path).map_err(|error| {
            ScriptError::native(format!(
                "gwe.classes.spawn_all: cannot read {}: {error}",
                path.display()
            ))
        }),
        SpawnFormat::Level => {
            let bytes = std::fs::read(path).map_err(|error| {
                ScriptError::native(format!(
                    "gwe.classes.spawn_all: cannot read {}: {error}",
                    path.display()
                ))
            })?;
            SpawnFile::parse_level_spawn(&bytes).map_err(|error| {
                ScriptError::native(format!(
                    "gwe.classes.spawn_all: cannot parse {}: {error}",
                    path.display()
                ))
            })
        }
    }
}

/// `gwe.classes._spawn_list(opts)` -> `{ source, format, count, listed, warnings, objects }`.
fn spawn_list(inner: &ClassesInner, args: &[ScriptValue]) -> ScriptResult<ScriptValue> {
    let opts = parse_spawn_opts(args)?;
    // The asset root may be either the game root (with `gamedata/` inside) or
    // the `gamedata` directory itself: try `<root>/...` first, then
    // `<root>/gamedata/...`.
    let roots = [inner.root.clone(), inner.root.join("gamedata")];
    let pick = |relative: &Path| -> PathBuf {
        for root in &roots {
            let candidate = root.join(relative);
            if candidate.is_file() {
                return candidate;
            }
        }
        roots[1].join(relative)
    };
    let (path, format): (PathBuf, SpawnFormat) = if let Some(path) = opts.path {
        let path = PathBuf::from(path);
        let format = if path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.eq_ignore_ascii_case("level.spawn"))
        {
            SpawnFormat::Level
        } else {
            SpawnFormat::All
        };
        (path, format)
    } else if opts.all || opts.level.is_none() {
        (
            pick(&Path::new("spawns").join("all.spawn")),
            SpawnFormat::All,
        )
    } else {
        let level = opts.level.unwrap_or_default();
        (
            pick(&Path::new("levels").join(&level).join("level.spawn")),
            SpawnFormat::Level,
        )
    };
    let file = load_spawn_file(&path, format)?;
    let count = file.objects.len();
    let listed = match opts.limit {
        Some(limit) if limit > 0 => count.min(limit),
        _ => count,
    };
    // Resolve each section's `class = <CLSID text>` from the config database
    // (`gwe-configs`); roots without configs give `None` for every section and
    // the factory falls back to the Lua-side section map.
    let configs = inner.configs();
    let registry = gwe_classes::ClassRegistry::builtin();
    let objects: Vec<(ScriptValue, ScriptValue)> = file
        .objects
        .iter()
        .take(listed)
        .enumerate()
        .map(|(index, object)| {
            // `class = <CLSID text>` of the section from the config database
            // (e.g. `AI_STL_S`, `O_ACTOR`); `None` when the root has no configs
            // or the section carries no `class` key.
            let class_text = configs.class_of(&object.section).map(|text| text.to_owned());
            let class_name = class_text.as_deref().and_then(|text| {
                registry
                    .by_clsid_text(text)
                    .or_else(|| registry.get(text))
                    .map(|def| def.name.to_owned())
            });
            let class_id = class_text.as_deref().map(clsid_of_class_text);
            (
                ScriptValue::Int(index as i64 + 1),
                table(vec![
                    ("spawn_id", ScriptValue::Int(i64::from(object.spawn_id))),
                    ("id", ScriptValue::Int(i64::from(object.id))),
                    ("parent", ScriptValue::Int(i64::from(object.parent))),
                    ("section", ScriptValue::Str(object.section.clone())),
                    ("name", ScriptValue::Str(object.name.clone())),
                    ("x", ScriptValue::Number(f64::from(object.position[0]))),
                    ("y", ScriptValue::Number(f64::from(object.position[1]))),
                    ("z", ScriptValue::Number(f64::from(object.position[2]))),
                    ("ax", ScriptValue::Number(f64::from(object.angle[0]))),
                    ("ay", ScriptValue::Number(f64::from(object.angle[1]))),
                    ("az", ScriptValue::Number(f64::from(object.angle[2]))),
                    (
                        "respawn_time",
                        ScriptValue::Int(i64::from(object.respawn_time)),
                    ),
                    ("flags", ScriptValue::Int(i64::from(object.flags))),
                    ("version", ScriptValue::Int(i64::from(object.version))),
                    (
                        "class_text",
                        class_text
                            .map(ScriptValue::Str)
                            .unwrap_or(ScriptValue::Nil),
                    ),
                    (
                        "class_name",
                        class_name
                            .map(ScriptValue::Str)
                            .unwrap_or(ScriptValue::Nil),
                    ),
                    (
                        "class_id",
                        class_id.map(ScriptValue::Int).unwrap_or(ScriptValue::Nil),
                    ),
                ]),
            )
        })
        .collect();
    Ok(table(vec![
        ("source", ScriptValue::Str(path.display().to_string())),
        ("format", ScriptValue::Str(format.as_str().to_owned())),
        ("count", ScriptValue::Int(count as i64)),
        ("listed", ScriptValue::Int(listed as i64)),
        ("warnings", str_list(&file.warnings)),
        ("objects", ScriptValue::Table(objects)),
    ]))
}
