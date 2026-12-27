//! Lua classes and the server-object factory (`gwe.classes.*`, wave 17C, D23).
//!
//! # Model
//!
//! X-Ray scripts describe server objects with Lua classes declared as
//! `class "se_actor"(cse_alife_creature_actor)` inside their `.script` files.
//! Standard LuaJIT has no such grammar, so the Lua API layer provides three
//! pieces:
//!
//! 1. **Module source transform** ([`transform_class_syntax`]) — rewrites
//!    `class "name"(parent)` / `class "name"` declarations into
//!    `class("name", parent)` / `class("name")` calls before a module reaches
//!    the VM (see the module docs of `transform` for the scanner limits). It is
//!    applied by [`crate::LuaApi::load_module_vfs`] and
//!    [`crate::LuaApi::reload_module_vfs`]; [`crate::LuaApi::eval`] takes plain
//!    Lua (call [`transform_class_syntax`] yourself for raw X-Ray chunks).
//! 2. **Lua class model** (`prelude.rs`) — global `class(name, parent)` and
//!    `super(...)`, `isinstance(obj, class)`, `get_class(obj)`, the `cse_*`
//!    prototype tables built from the [`gwe_classes::ClassRegistry`] and one
//!    global class table per script class (so `function se_actor:__init()`
//!    keeps working). `super(...)` is implemented without the `debug` library
//!    by wrapping methods assigned to class tables; see `prelude.rs` for the
//!    mechanism and its limitations.
//! 3. **Dispatcher and factory** — `gwe.classes.register(class_or_clsid,
//!    script_class)` maps a server class name, an 8-character CLSID text
//!    (`"AI_STL_S"`, `"O_ACTOR"`) or a numeric CLSID hash to a script class;
//!    `gwe.classes.set_section_class(section, class_name)` /
//!    `set_section_prefix(prefix, class_name)` add explicit Lua rules and
//!    `gwe.classes.spawn_all(opts)` reads `gamedata/spawns/all.spawn` (or
//!    `gamedata/levels/<level>/level.spawn`), instantiates one Lua object per
//!    spawn object whose section resolves to a defined script class, runs
//!    `__init(section)` and `on_register()` and returns
//!    `{ total, spawned, skipped, errors, by_class, skipped_by_class,
//!    skipped_by_section, source, source_total, warnings, objects }`.
//!    `gwe.classes.create(class, fields)` is the LTX-section analogue for a
//!    single object and `gwe.classes.instantiate(class, fields)` builds an
//!    instance without dispatch or `on_register`.
//!
//! # Class resolution of a spawn object
//!
//! Spawn packets of `all.spawn` / `level.spawn` do not store a class id: in
//! xray-16 the class of a spawn object is the `class = <8-char CLSID text>`
//! key of its LTX section (`m_tClassID = TEXT2CLSID(section.class)`). The
//! factory therefore:
//!
//! 1. takes the explicit Lua rule (`set_section_class` exact, then the
//!    longest `set_section_prefix` match) when one exists;
//! 2. otherwise asks the config database (`gwe-configs`: `ConfigDb::load(root)`
//!    → `class_of(section)`) for the class text and resolves it through
//!    `gwe-classes` (`by_clsid_text`, then `by_name`) to the registry class
//!    name (and the numeric CLSID hash of the text);
//! 3. resolves that key to a script class: a `gwe.classes.register` override
//!    (by class name, CLSID hash or any CLSID text), then the registry's
//!    default `script_class` (`se_weapon`, ...), then a Lua class of the same
//!    name.
//!
//! The config database is loaded lazily on the first `spawn_all` call of a VM
//! (roots without configs yield an empty database and step 2 is skipped).
//!
//! # Lua surface
//!
//! | Lua | Meaning |
//! |---|---|
//! | `class(name, parent)` | define a named class (parent may be `nil`); `class(parent)` stays the legacy anonymous class |
//! | `super(...)` | call the parent class method of the same name with the current `self` |
//! | `isinstance(obj, class_or_name)` / `get_class(obj)` | class checks |
//! | `cse_abstract`, `cse_alife_object`, ... | `cse_*` prototype tables from the registry |
//! | `gwe.classes.register(key, script_class)` | map class name / CLSID hash / CLSID text -> script class (`true` or `nil, err`) |
//! | `gwe.classes.set_section_class(section, class_name)` / `set_section_prefix(prefix, class_name)` | explicit section -> class rules (`false` clears) |
//! | `gwe.classes.spawn_all([opts])` | factory over `all.spawn` / `level.spawn`; `opts = { all, level, path, limit }` |
//! | `gwe.classes.create(class, fields)` / `instantiate(class, fields)` | create one object of a class |
//! | `gwe.classes.destroy(obj)` / `destroy_all()` | end the lifecycle of one / every published object (`on_unregister`) |
//! | `gwe.classes.resolve(key)` / `registered()` / `count()` | dispatcher introspection |
//! | `gwe.classes.registry()` / `registry_count()` / `is_a(class, base)` | `gwe-classes` registry queries |
//!
//! # Spawn object fields
//!
//! Instances created by the factory carry `id` (object id), `spawn_id`,
//! `parent`, `_section_name` (string; the section name as `obj:section_name()`
//! returns it), `class_name` (registry class or mapped class key),
//! `script_class` (script class name), `class_id` (numeric CLSID hash of the
//! actual `class = <text>` value), `clsid` (input `fields.clsid`),
//! `version` (`fields.version` / spawn packet version), `m_name`,
//! `position = {x,y,z}`, `angle = {x,y,z}`, `respawn_time`, `flags`. The
//! `cse_*` default methods provide `__init(section)`, `on_register()`,
//! `on_unregister()`, `update()`, `name()`, `clsid()`, `section_name()`,
//! `position()`, `spawn_ini()`.
//!
//! The X-Ray method forms `obj:section_name()` and `obj:clsid()` work next to
//! the fields: `section_name` is a default class method reading the
//! `_section_name` field (the shared string metatable is not touched),
//! `position` is a plain `{x,y,z}` table that is callable (`obj:position()`
//! returns the same table), and `clsid()` returns `class_id` (the numeric
//! CLSID hash of the spawn class text, variant-specific).
//!
//! `create` / `instantiate` without an explicit `fields.id` (or with
//! `fields.id == 0`) give the object a fresh synthetic id (`0x40000001`, ...),
//! never 0 and never reused, so every object has its own `object_id` and its
//! own `db.storage[id]` record. `class_id` is resolved from the registry
//! definition of the input class when neither `fields.class_id` nor
//! `fields.clsid` is passed, and `clsid()` never returns the method itself.
//! A numeric `fields.clsid` stays a raw field on the instance for compatibility
//! with scripts reading `obj.clsid`; that field shadows the `clsid()` method
//! on that one instance (the documented incompatibility — read `class_id`
//! or call `obj:clsid()` on objects created without `fields.clsid`).
//!
//! # Object lifecycle
//!
//! `on_register()` runs for every object of `create` / `spawn_all`.
//! `on_unregister()` runs once for each of them: `gwe.classes.destroy(obj)`,
//! `gwe.classes.destroy_all()`, `db.del_obj(obj)` (the `db` shim) and the next
//! `gwe.classes.spawn_all` call — which releases the previous published
//! generation (`gwe.classes.objects`, last spawned first, reported in the
//! `unregistered` / `unregister_errors` statistics) before publishing the new
//! one. A failed `on_register` cleans the half-registered object up the same
//! way (arbitrary Lua effects of `__init` cannot be rolled back).
//! `instantiate` never runs `on_register`, so there is nothing to unregister.

//! # Limitations
//!
//! * Spawn objects whose section has neither an explicit Lua rule nor a
//!   `class` key in the configs (or a class with no script class defined) are
//!   counted in `skipped` (`skipped_by_section` / `skipped_by_class`).
//! * `gwe.classes.spawn_all` reads the spawn file on a worker thread
//!   (`spawn_read.rs`, review 95 L3): the container is scanned as a stream
//!   through a fixed buffer with caps on file bytes, records, record prefix
//!   bytes, string length, warnings and listed records; only the requested
//!   `limit` range is parsed, and the parsed prefix is cached per file content
//!   generation `(path, format, len, mtime)`. A cancelled scan, an exceeded
//!   budget (`MAX_SPAWN_SCAN_TIME`) or a parse error drops the package. It is
//!   a one-shot factory call, not a per-frame path: the VM thread waits for
//!   the worker and only converts the finished range into Lua values.
//! * Listed records are capped at `MAX_SPAWN_LISTED` (32 768, with a warning
//!   when truncated). The total count of `level.spawn` needs a header scan of
//!   the file on the first call; `all.spawn` uses its declared vertex count
//!   (mismatches against the stream are warned and corrected on full reads).
//! * The spawn file is resolved through `GameDataRoot`'s root rules: the game
//!   root and the `gamedata` directory itself both map to one `gamedata`
//!   directory (`<gamedata>/spawns/all.spawn`,
//!   `<gamedata>/levels/<level>/level.spawn`); an explicit `path` is relative
//!   to that directory or absolute inside it and may not contain `..`.
//! * Re-declaring a class with `class "name"(parent)` (module hot reload)
//!   clears the class table and its methods in place when the parent matches;
//!   existing instances keep their class identity and see the new methods.
//!   A conflicting parent is an error.

pub(crate) mod natives;
pub(crate) mod spawn_read;
pub(crate) mod prelude;
pub mod transform;

pub use transform::transform_class_syntax;

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard};

use gwe_classes::ClassRegistry;
use gwe_script::{ScriptHost, ScriptValue};

use crate::error::LuaApiError;

/// One class of the `gwe-classes` registry, flattened for the Lua prelude.
#[derive(Clone, Debug)]
pub(crate) struct RegDef {
    /// Class name (`"cse_alife_object"`).
    pub(crate) name: String,
    /// Parent class name (`None` for roots).
    pub(crate) parent: Option<String>,
    /// 32-bit CLSID hash of the class (`None` when the class has no factory
    /// CLSID in xray-16).
    pub(crate) clsid: Option<i64>,
    /// Default script class name (`None` unless the registry sets one).
    pub(crate) script_class: Option<String>,
    /// Category name (`"item"`, `"creature"`, ...).
    pub(crate) category: String,
}

fn convert_def(def: &gwe_classes::ClassDef) -> RegDef {
    RegDef {
        name: def.name.to_owned(),
        parent: def.parent.map(|parent| parent.to_owned()),
        clsid: def.clsid.map(i64::from),
        script_class: def
            .script_class
            .map(|script_class| script_class.to_owned()),
        category: def.category.as_str().to_owned(),
    }
}

/// Every class of the built-in registry.
pub(crate) fn defs() -> Vec<RegDef> {
    ClassRegistry::builtin()
        .iter()
        .map(convert_def)
        .collect()
}

/// One class of the built-in registry by name.
pub(crate) fn def_by_name(name: &str) -> Option<RegDef> {
    ClassRegistry::builtin().get(name).map(convert_def)
}

/// One class of the built-in registry by CLSID.
pub(crate) fn def_by_clsid(clsid: i64) -> Option<RegDef> {
    let clsid = u32::try_from(clsid).ok()?;
    ClassRegistry::builtin()
        .by_clsid(clsid)
        .map(convert_def)
}

/// One class of the built-in registry by an 8-character X-Ray CLSID text
/// (`"AI_STL_S"`, `"O_ACTOR"`, ... as written in LTX `class = ...`).
pub(crate) fn def_by_clsid_text(text: &str) -> Option<RegDef> {
    ClassRegistry::builtin().by_clsid_text(text).map(convert_def)
}

/// Every 8-character CLSID text registered for `name` in the registry
/// (primary first); empty when the class is unknown or has no factory CLSID.
pub(crate) fn clsid_texts_of(name: &str) -> Vec<String> {
    ClassRegistry::builtin()
        .clsid_texts(name)
        .iter()
        .map(|text| (*text).to_owned())
        .collect()
}

/// `true` when `name` is `base` or inherits from it in the registry.
pub(crate) fn is_a(name: &str, base: &str) -> bool {
    ClassRegistry::builtin().is_a(name, base)
}

/// One `class -> script class` registration.
#[derive(Clone, Debug)]
struct Registration {
    /// Primary key as returned to Lua (`"cse_alife_human_stalker"` or `"1234"`).
    key: String,
    /// Script class name (`"se_stalker"`).
    script_class: String,
}

/// Shared state of the `gwe.classes.*` natives (cloned into their closures).
pub(crate) struct ClassesInner {
    /// Asset root (`LuaApi::open` root); spawn files and configs are resolved
    /// against its `gamedata` directory (shared `GameDataRoot` resolution).
    root: std::path::PathBuf,
    state: Mutex<ClassesState>,
    /// Lazily loaded shared config database (`gwe-configs`) of the opened
    /// root: the *same* [`crate::LazyConfigs`] handle used by equipment /
    /// trade, so the whole session parses the config tree at most once
    /// (review 95 C4: two independent lazy parses of the same root).
    configs: crate::LazyConfigs,
    /// Bounded streaming spawn reader with its per-generation package cache
    /// (review 95 L3).
    spawn: Arc<spawn_read::SpawnReader>,
}

#[derive(Debug, Default)]
struct ClassesState {
    /// Unique registrations in registration order (keyed by primary key).
    registered: Vec<Registration>,
    /// Class name -> script class.
    by_name: BTreeMap<String, String>,
    /// CLSID -> script class.
    by_clsid: BTreeMap<i64, String>,
    /// Lowercase section name -> class name (registry class or script class).
    sections: BTreeMap<String, String>,
}

impl ClassesState {
    fn register(
        &mut self,
        key: &str,
        class_name: Option<&str>,
        clsid: Option<i64>,
        script_class: &str,
    ) {
        if let Some(existing) = self.registered.iter_mut().find(|reg| reg.key == key) {
            existing.script_class = script_class.to_owned();
        } else {
            self.registered.push(Registration {
                key: key.to_owned(),
                script_class: script_class.to_owned(),
            });
        }
        self.by_name.insert(key.to_owned(), script_class.to_owned());
        if let Some(name) = class_name {
            self.by_name
                .insert(name.to_owned(), script_class.to_owned());
        }
        if let Some(clsid) = clsid {
            self.by_clsid.insert(clsid, script_class.to_owned());
        }
    }

    fn set_section(&mut self, section: &str, class_name: Option<String>) {
        let key = section.to_ascii_lowercase();
        match class_name {
            Some(class_name) => {
                self.sections.insert(key, class_name);
            }
            None => {
                self.sections.remove(&key);
            }
        }
    }
}

impl ClassesInner {
    fn lock(&self) -> MutexGuard<'_, ClassesState> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

}

/// Registers the `gwe.classes._*` natives, evaluates the class prelude
/// (`class`, `super`, `cse_*` prototypes, `gwe.classes.*` wrappers) on `host`.
///
/// `root` is the asset root passed to [`crate::LuaApi::open`]; the spawn
/// factory reads `<root>/gamedata/spawns/all.spawn` and
/// `<root>/gamedata/levels/<level>/level.spawn`.
pub(crate) fn register_all(
    host: &Arc<dyn ScriptHost>,
    root: &Path,
    configs: crate::LazyConfigs,
) -> Result<(), LuaApiError> {
    let inner = Arc::new(ClassesInner {
        root: root.to_path_buf(),
        state: Mutex::new(ClassesState::default()),
        configs,
        spawn: Arc::new(spawn_read::SpawnReader::new()),
    });
    natives::register(host, &inner)?;
    host.eval(prelude::CLASSES_PRELUDE)?;
    Ok(())
}

/// Starts a module hot-reload cycle of the classes layer: objects created by
/// the active module generation are staged so a failed reload retires only
/// the new attempts and a committed reload retires the old generation.
pub(crate) fn begin_module_reload(host: &Arc<dyn ScriptHost>, module: &str) {
    if let Err(error) = host.call(
        "gwe.classes._begin_module_reload",
        &[ScriptValue::Str(module.to_owned())],
    ) {
        log::debug!(
            target: "gwe_lua",
            "gwe.classes: begin_module_reload('{module}'): {error}"
        );
    }
}

/// Finishes a module hot-reload cycle: `commit` retires the objects of the
/// previous generation, rollback retires the objects created by the failed
/// attempt (both with `on_unregister` in reverse creation order).
pub(crate) fn finish_module_reload(host: &Arc<dyn ScriptHost>, module: &str, commit: bool) {
    if let Err(error) = host.call(
        "gwe.classes._finish_module_reload",
        &[ScriptValue::Str(module.to_owned()), ScriptValue::Bool(commit)],
    ) {
        log::debug!(
            target: "gwe_lua",
            "gwe.classes: finish_module_reload('{module}', {commit}): {error}"
        );
    }
}

/// Releases the live objects owned by `module` (failed chunk load or module
/// unload) with `on_unregister` in reverse creation order.
pub(crate) fn drop_module(host: &Arc<dyn ScriptHost>, module: &str) {
    if let Err(error) = host.call(
        "gwe.classes._drop_module",
        &[ScriptValue::Str(module.to_owned())],
    ) {
        log::debug!(target: "gwe_lua", "gwe.classes: drop_module('{module}'): {error}");
    }
}

/// `gwe.classes.spawn_all` over the bounded streaming spawn reader (review
/// 95 L3) is exposed through [`ClassesInner::spawn_reader`].
impl ClassesInner {
    /// The LuaApi asset root (`LuaApi::open` argument).
    pub(crate) fn root(&self) -> &Path {
        &self.root
    }

    /// Shared bounded spawn reader with its per-generation package cache.
    pub(crate) fn spawn_reader(&self) -> Arc<spawn_read::SpawnReader> {
        self.spawn.clone()
    }

    /// Shared lazy config handle (the config parse also runs off the VM
    /// thread inside the spawn reader worker).
    pub(crate) fn configs_handle(&self) -> crate::LazyConfigs {
        self.configs.clone()
    }
}
