//! Lua VM construction: standard library selection (sandbox), the small Lua
//! prelude and the built-in userdata types (`Vector`, `Entity`).

use gwe_script::{SandboxLevel, ScriptError, ScriptResult, VmConfig};
use mlua::{Lua, LuaOptions, StdLib, Value, Variadic};

use crate::convert::map_lua_error;
use crate::loader::ScriptLoader;
use crate::types::{vector_from_lua, Entity, Vector};

/// Lua-side OOP helper available in every VM (`class(parent)`).
///
/// Keeps script-side classes in plain Lua tables with metatable inheritance;
/// engine types stay userdata (no LuaBind).
pub(crate) const PRELUDE: &str = r#"
function class(parent)
    local cls = {}
    cls.__index = cls
    cls.super = parent
    if parent then
        setmetatable(cls, { __index = parent })
    end
    function cls.new(...)
        local self = setmetatable({}, cls)
        if self.init then
            self:init(...)
        end
        return self
    end
    return cls
end
"#;

/// Standard library set for a sandbox level.
pub(crate) fn std_lib_for(sandbox: SandboxLevel) -> StdLib {
    match sandbox {
        // `debug`/`ffi` are never loaded (mlua only exposes them through `unsafe_new_with`).
        SandboxLevel::Trusted => StdLib::ALL_SAFE,
        SandboxLevel::Standard => StdLib::ALL_SAFE & !StdLib::IO & !StdLib::PACKAGE,
        SandboxLevel::Strict => StdLib::TABLE | StdLib::STRING | StdLib::MATH | StdLib::BIT,
    }
}

/// Creates a Lua state configured for `config` (libraries, prelude, built-ins)
/// and installs the X-Ray-compatible script loader when the VM was given a
/// script file system (`loader`).
pub(crate) fn create_lua(config: &VmConfig, loader: Option<&ScriptLoader>) -> ScriptResult<Lua> {
    let lua = Lua::new_with(std_lib_for(config.sandbox), LuaOptions::default())
        .map_err(|error| ScriptError::native(format!("failed to create Lua VM: {error}")))?;
    if !matches!(config.sandbox, SandboxLevel::Trusted) {
        harden(&lua).map_err(|error| map_lua_error("sandbox", error))?;
    }
    guard_external_state(&lua).map_err(|error| map_lua_error("external state", error))?;
    lua.load(PRELUDE)
        .set_name("prelude")
        .exec()
        .map_err(|error| map_lua_error("prelude", error))?;
    register_builtin_types(&lua).map_err(|error| map_lua_error("builtins", error))?;
    if let Some(loader) = loader {
        loader
            .install(&lua, config.sandbox)
            .map_err(|error| map_lua_error("script-loader", error))?;
    }
    // Standard installs its VFS-backed io table during loader setup.
    guard_file_operations(&lua).map_err(|error| map_lua_error("file operations", error))?;
    Ok(lua)
}

// A rejected transaction cannot undo file writes or rewind a cached
// iterator. Wrap both LuaJIT handles and the standard VFS implementation.
// Use rawget so an absent library never triggers the lazy module loader.
fn guard_file_operations(lua: &Lua) -> mlua::Result<()> {
    let check = lua.create_function(|lua, ()| crate::vm::check_hook_access(lua))?;
    lua.load(r#"
        local check = ...
        local function guard(f)
            return function(...)
                check()
                return f(...)
            end
        end
        local function protect(t, keys)
            for _, k in ipairs(keys) do
                local f = rawget(t, k)
                if f then t[k] = guard(f) end
            end
        end
        protect(_G, {"loadfile", "dofile"})
        local io = rawget(_G, "io")
        if not io then return end
        protect(io, {"open", "input", "output", "tmpfile", "popen"})
        local methods = getmetatable(io.stdout).__index
        for _, t in ipairs({io, methods}) do
            protect(t, {"read", "write", "seek", "flush", "close", "setvbuf"})
            local lines = t.lines
            t.lines = function(...)
                check()
                return guard(lines(...))
            end
        end
    "#)
    .set_name("strict-file-guards")
    .call::<()>(check)
}

// Install before scripts can cache references. A table journal cannot
// rewind a suspended coroutine, the native RNG, or the system clock.
// Keep Lua tail calls so wrapped coroutines retain varargs and yields.
fn guard_external_state(lua: &Lua) -> mlua::Result<()> {
    let check = lua.create_function(|lua, ()| crate::vm::check_hook_access(lua))?;
    lua.load(r#"
        local check = ...
        local function guard(f)
            return function(...)
                check()
                return f(...)
            end
        end
        math.random = guard(math.random)
        math.randomseed = guard(math.randomseed)
        if os then
            for _, k in ipairs({"time", "clock", "date", "getenv", "execute",
                                "remove", "rename", "tmpname", "exit", "setlocale"}) do
                if os[k] then os[k] = guard(os[k]) end
            end
        end
        if coroutine then
            local wrap = coroutine.wrap
            coroutine.resume = guard(coroutine.resume)
            -- Checking wrap alone misses a thread created before the hook.
            coroutine.wrap = function(f) return guard(wrap(f)) end
        end
    "#)
    .set_name("strict-hook-guards")
    .call::<()>(check)
}

/// Removes remaining file-system / process escape hatches for restricted sandboxes.
fn harden(lua: &Lua) -> mlua::Result<()> {
    let globals = lua.globals();
    for name in ["dofile", "loadfile"] {
        globals.set(name, Value::Nil)?;
    }
    if let Ok(os) = globals.get::<mlua::Table>("os") {
        for name in [
            "execute", "remove", "rename", "tmpname", "exit", "setlocale",
        ] {
            os.set(name, Value::Nil)?;
        }
    }
    Ok(())
}

fn number_arg(value: &Value, what: &str) -> mlua::Result<f64> {
    match value {
        Value::Number(n) => Ok(*n),
        Value::Integer(i) => Ok(*i as f64),
        other => Err(mlua::Error::runtime(format!(
            "expected a number for `{what}`, got {}",
            other.type_name()
        ))),
    }
}

/// Registers `Vector` / `vector` / `Entity` constructors in the globals.
fn register_builtin_types(lua: &Lua) -> mlua::Result<()> {
    let globals = lua.globals();

    let vector_ctor = lua.create_function(|_, args: Variadic<Value>| -> mlua::Result<Vector> {
        match args.len() {
            0 => Ok(Vector::ZERO),
            1 => vector_from_lua(&args[0]),
            3 => Ok(Vector::new(
                number_arg(&args[0], "x")? as f32,
                number_arg(&args[1], "y")? as f32,
                number_arg(&args[2], "z")? as f32,
            )),
            n => Err(mlua::Error::runtime(format!(
                "Vector.new expects (), (vector) or (x, y, z), got {n} arguments"
            ))),
        }
    })?;
    let vector_table = lua.create_table()?;
    vector_table.set("new", vector_ctor.clone())?;
    globals.set("Vector", vector_table)?;
    globals.set("vector", vector_ctor)?;

    let entity_ctor = lua.create_function(|_, args: Variadic<Value>| -> mlua::Result<Entity> {
        if args.len() < 2 {
            return Err(mlua::Error::runtime(
                "Entity.new expects (id, name [, position | x, y, z])",
            ));
        }
        let id = number_arg(&args[0], "id")?;
        if id.fract() != 0.0 || id < 0.0 || id > f64::from(u32::MAX) {
            return Err(mlua::Error::runtime(
                "Entity id must be an integer in 0..=4294967295",
            ));
        }
        let name = match &args[1] {
            Value::String(s) => s.to_str()?.to_owned(),
            other => {
                return Err(mlua::Error::runtime(format!(
                    "expected a string for `name`, got {}",
                    other.type_name()
                )))
            }
        };
        let position = match args.len() {
            2 => Vector::ZERO,
            3 => vector_from_lua(&args[2])?,
            5 => Vector::new(
                number_arg(&args[2], "x")? as f32,
                number_arg(&args[3], "y")? as f32,
                number_arg(&args[4], "z")? as f32,
            ),
            n => {
                return Err(mlua::Error::runtime(format!(
                    "Entity.new expects 2, 3 or 5 arguments, got {n}"
                )))
            }
        };
        Ok(Entity::new(id as u32, name, position))
    })?;
    let entity_table = lua.create_table()?;
    entity_table.set("new", entity_ctor)?;
    globals.set("Entity", entity_table)?;

    Ok(())
}