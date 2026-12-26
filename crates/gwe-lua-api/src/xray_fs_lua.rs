//! Rust natives and the Lua surface of the X-Ray file system facade
//! ([`crate::xray_vfs`]): `getFS()`, the `FS` enum table, `lfs` and the bit
//! helpers of `lua_extensions`. See `xray_vfs.rs` for the path model.

use std::sync::Arc;

use gwe_script::{NativeFn, ScriptHost, ScriptResult, ScriptValue};

use crate::error::LuaApiError;
use crate::xray_vfs::{Location, ReadOutcome, Root, Stat, XrayVfs, FS_LIST_FILES};

// --- overlay-only helpers (`lfs.mkdir` / `touch` / `remove` / `rmdir`) -----

/// `lfs.mkdir(path)`: creates a directory inside the overlay only.
pub(crate) fn mkdir(vfs: &XrayVfs, path: &str) -> Result<(), String> {
    let loc = vfs.resolve(path)?;
    if loc.root == Root::Asset {
        return Err(outside(path));
    }
    let Some(dir) = vfs.overlay_path(&loc) else {
        return Err(outside(path));
    };
    std::fs::create_dir_all(&dir).map_err(|e| format!("cannot create '{path}': {e}"))
}

/// `lfs.touch(path)`: creates an empty overlay file or updates its mtime.
pub(crate) fn touch(vfs: &XrayVfs, path: &str) -> Result<(), String> {
    let loc = vfs.resolve(path)?;
    if loc.root != Root::AppData {
        return Err(outside(path));
    }
    let Some(full) = vfs.overlay_path(&loc) else {
        return Err(outside(path));
    };
    if let Some(parent) = full.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("cannot create '{path}': {e}"))?;
    }
    let file = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(&full)
        .map_err(|e| format!("cannot touch '{path}': {e}"))?;
    file.set_modified(std::time::SystemTime::now())
        .map_err(|e| format!("cannot touch '{path}': {e}"))
}

/// `lfs.remove(path)`: deletes an overlay file.
pub(crate) fn remove(vfs: &XrayVfs, path: &str) -> Result<(), String> {
    let loc = vfs.resolve(path)?;
    if loc.root != Root::AppData {
        return Err(outside(path));
    }
    let Some(full) = vfs.overlay_path(&loc) else {
        return Err(outside(path));
    };
    if !full.is_file() {
        return Err(format!("'{path}' not found"));
    }
    std::fs::remove_file(&full).map_err(|e| format!("cannot remove '{path}': {e}"))
}

/// `lfs.rmdir(path)`: removes an empty overlay directory.
pub(crate) fn rmdir(vfs: &XrayVfs, path: &str) -> Result<(), String> {
    let loc = vfs.resolve(path)?;
    if loc.root != Root::AppData {
        return Err(outside(path));
    }
    let Some(full) = vfs.overlay_path(&loc) else {
        return Err(outside(path));
    };
    std::fs::remove_dir(&full).map_err(|e| format!("cannot remove '{path}': {e}"))
}

fn outside(path: &str) -> String {
    format!("'{path}' is outside the writable area (only appdata/... is writable)")
}

// --- natives ---------------------------------------------------------------

fn native<F>(function: F) -> NativeFn
where
    F: Fn(&[ScriptValue]) -> ScriptResult<ScriptValue> + Send + Sync + 'static,
{
    Arc::new(function)
}

fn arg_str(args: &[ScriptValue], index: usize) -> String {
    match args.get(index) {
        Some(ScriptValue::Str(text)) => text.clone(),
        Some(ScriptValue::Int(value)) => value.to_string(),
        Some(ScriptValue::Number(value)) => value.to_string(),
        _ => String::new(),
    }
}

fn array(values: Vec<ScriptValue>) -> ScriptValue {
    ScriptValue::Table(
        values
            .into_iter()
            .enumerate()
            .map(|(index, value)| (ScriptValue::Int(index as i64 + 1), value))
            .collect(),
    )
}

fn text(value: &str) -> ScriptValue {
    ScriptValue::Str(value.to_owned())
}

/// `(ok, err)` pair as a Lua array: `{true}` or `{false, message}`.
fn status(result: Result<(), String>) -> ScriptValue {
    match result {
        Ok(()) => array(vec![ScriptValue::Bool(true)]),
        Err(message) => array(vec![ScriptValue::Bool(false), ScriptValue::Str(message)]),
    }
}

fn stat_table(stat: &Stat) -> ScriptValue {
    ScriptValue::Table(vec![
        (text("mode"), text(stat.mode)),
        (text("size"), ScriptValue::Int(stat.size as i64)),
        (text("modification"), ScriptValue::Int(stat.modif)),
    ])
}

/// `(ok, err)` reply of a delete: `{removed}` or `{false, message}`.
fn delete_reply(result: Result<bool, String>) -> ScriptValue {
    match result {
        Ok(removed) => array(vec![ScriptValue::Bool(removed)]),
        Err(message) => array(vec![ScriptValue::Bool(false), ScriptValue::Str(message)]),
    }
}

/// `lfs.attributes`-style reply of a stat over an already resolved location.
fn stat_reply(vfs: &XrayVfs, loc: Result<Location, String>) -> ScriptValue {
    match loc {
        Ok(loc) => match vfs.stat_loc(&loc) {
            Some(stat) => array(vec![stat_table(&stat)]),
            None => array(vec![ScriptValue::Nil, text("no such file or directory")]),
        },
        Err(message) => array(vec![ScriptValue::Nil, ScriptValue::Str(message)]),
    }
}

/// Reply of a read over an already resolved location (`{text}` or
/// `{nil, reason}`); a denied read reports why instead of "no such file".
fn read_reply(vfs: &XrayVfs, loc: Result<Location, String>) -> ScriptValue {
    match loc {
        Ok(loc) => match vfs.read_loc_explicit(&loc) {
            ReadOutcome::Bytes(bytes) => array(vec![ScriptValue::Str(
                String::from_utf8_lossy(&bytes).into_owned(),
            )]),
            ReadOutcome::Missing => array(vec![ScriptValue::Nil, text("no such file")]),
            ReadOutcome::Denied(reason) => {
                array(vec![ScriptValue::Nil, ScriptValue::Str(reason)])
            }
        },
        Err(message) => array(vec![ScriptValue::Nil, ScriptValue::Str(message)]),
    }
}

/// Registers the `__gwe_fs_*` / `__gwe_lfs_*` natives of [`FS_PRELUDE`].
///
/// Plan 64 F2: every operation is available in two forms — the single path
/// (`__gwe_fs_exists(path)`) and the explicit alias pair
/// (`__gwe_fs_exists_pair(alias, rel)`). The pair form resolves `(alias, rel)`
/// to one typed [`Location`] and uses that single result; it never comes back
/// through the bare-name heuristic of [`XrayVfs::resolve`].
pub(crate) fn register_natives(
    host: &Arc<dyn ScriptHost>,
    vfs: &XrayVfs,
) -> Result<(), LuaApiError> {
    let shared = vfs.clone();
    host.register_fn(
        "__gwe_fs_update_path",
        native(move |args| {
            Ok(ScriptValue::Str(
                shared.update_path(&arg_str(args, 0), &arg_str(args, 1)),
            ))
        }),
    )?;

    // --- single string paths (`update_path` output or a bare path) ---------

    let shared = vfs.clone();
    host.register_fn(
        "__gwe_fs_exists",
        native(move |args| Ok(ScriptValue::Bool(shared.exists(&arg_str(args, 0))))),
    )?;

    let shared = vfs.clone();
    host.register_fn(
        "__gwe_fs_isdir",
        native(move |args| {
            let is_dir = shared
                .resolve_dir(&arg_str(args, 0))
                .map(|loc| shared.is_dir_loc(&loc))
                .unwrap_or(false);
            Ok(ScriptValue::Bool(is_dir))
        }),
    )?;

    let shared = vfs.clone();
    host.register_fn(
        "__gwe_fs_list",
        native(move |args| {
            let path = arg_str(args, 0);
            match shared.list(&path) {
                Ok(names) => Ok(array(names.into_iter().map(ScriptValue::Str).collect())),
                Err(message) => Ok(array(vec![ScriptValue::Bool(false), ScriptValue::Str(message)])),
            }
        }),
    )?;

    let shared = vfs.clone();
    host.register_fn(
        "__gwe_fs_list_ex",
        native(move |args| {
            let path = arg_str(args, 0);
            let flags = args.get(1).and_then(ScriptValue::as_i64).unwrap_or(FS_LIST_FILES);
            let mask = match args.get(2) {
                Some(ScriptValue::Str(m)) => m.clone(),
                _ => "*".to_owned(),
            };
            Ok(entries_reply(shared.list_ex(&path, flags, &mask)))
        }),
    )?;

    let shared = vfs.clone();
    host.register_fn(
        "__gwe_fs_stat",
        native(move |args| {
            let path = arg_str(args, 0);
            Ok(stat_reply(&shared, shared.resolve_dir(&path)))
        }),
    )?;

    let shared = vfs.clone();
    host.register_fn(
        "__gwe_fs_read",
        native(move |args| {
            let path = arg_str(args, 0);
            let loc = shared.resolve(&path);
            Ok(read_reply(&shared, loc))
        }),
    )?;

    let shared = vfs.clone();
    host.register_fn(
        "__gwe_fs_copy",
        native(move |args| Ok(status(shared.copy(&arg_str(args, 0), &arg_str(args, 1))))),
    )?;

    let shared = vfs.clone();
    host.register_fn(
        "__gwe_fs_delete",
        native(move |args| {
            let path = arg_str(args, 0);
            // A bare asset-directory-prefixed string is refused with a
            // diagnostic (`XrayVfs::delete_path`), never guessed.
            Ok(delete_reply(shared.delete_path(&path)))
        }),
    )?;

    // --- explicit `(alias, rel)` pairs (plan 64 F2) -------------------------

    let shared = vfs.clone();
    host.register_fn(
        "__gwe_fs_exists_pair",
        native(move |args| {
            let result = shared
                .resolve_pair(&arg_str(args, 0), &arg_str(args, 1))
                .map(|loc| shared.exists_loc(&loc))
                .unwrap_or(false);
            Ok(ScriptValue::Bool(result))
        }),
    )?;

    let shared = vfs.clone();
    host.register_fn(
        "__gwe_fs_isdir_pair",
        native(move |args| {
            let result = shared
                .resolve_pair(&arg_str(args, 0), &arg_str(args, 1))
                .map(|loc| shared.is_dir_loc(&loc))
                .unwrap_or(false);
            Ok(ScriptValue::Bool(result))
        }),
    )?;

    let shared = vfs.clone();
    host.register_fn(
        "__gwe_fs_list_pair",
        native(move |args| {
            let result = shared.list_pair(&arg_str(args, 0), &arg_str(args, 1));
            Ok(names_reply(result))
        }),
    )?;

    let shared = vfs.clone();
    host.register_fn(
        "__gwe_fs_list_ex_pair",
        native(move |args| {
            let alias = arg_str(args, 0);
            let rel = arg_str(args, 1);
            let flags = args.get(2).and_then(ScriptValue::as_i64).unwrap_or(FS_LIST_FILES);
            let mask = match args.get(3) {
                Some(ScriptValue::Str(m)) => m.clone(),
                _ => "*".to_owned(),
            };
            Ok(entries_reply(shared.list_ex_pair(&alias, &rel, flags, &mask)))
        }),
    )?;

    let shared = vfs.clone();
    host.register_fn(
        "__gwe_fs_stat_pair",
        native(move |args| {
            let loc = shared.resolve_pair(&arg_str(args, 0), &arg_str(args, 1));
            Ok(stat_reply(&shared, loc))
        }),
    )?;

    let shared = vfs.clone();
    host.register_fn(
        "__gwe_fs_read_pair",
        native(move |args| {
            let loc = shared.resolve_pair(&arg_str(args, 0), &arg_str(args, 1));
            Ok(read_reply(&shared, loc))
        }),
    )?;

    let shared = vfs.clone();
    host.register_fn(
        "__gwe_fs_delete_pair",
        native(move |args| {
            let path = shared.delete_pair(&arg_str(args, 0), &arg_str(args, 1));
            Ok(delete_reply(path))
        }),
    )?;

    // --- `lfs` overlay helpers (single paths, overlay only) -----------------

    let shared = vfs.clone();
    host.register_fn(
        "__gwe_fs_mkdir",
        native(move |args| Ok(status(mkdir(&shared, &arg_str(args, 0))))),
    )?;

    let shared = vfs.clone();
    host.register_fn(
        "__gwe_fs_touch",
        native(move |args| Ok(status(touch(&shared, &arg_str(args, 0))))),
    )?;

    let shared = vfs.clone();
    host.register_fn(
        "__gwe_fs_remove",
        native(move |args| Ok(status(remove(&shared, &arg_str(args, 0))))),
    )?;

    let shared = vfs.clone();
    host.register_fn(
        "__gwe_fs_rmdir",
        native(move |args| Ok(status(rmdir(&shared, &arg_str(args, 0))))),
    )?;

    Ok(())
}

/// Reply of a name listing: `{names...}` or `{false, message}`.
fn names_reply(result: Result<Vec<String>, String>) -> ScriptValue {
    match result {
        Ok(names) => array(names.into_iter().map(ScriptValue::Str).collect()),
        Err(message) => array(vec![ScriptValue::Bool(false), ScriptValue::Str(message)]),
    }
}

/// Reply of a `list_ex` listing: `{entry tables...}` or `{false, message}`.
fn entries_reply(result: Result<Vec<crate::xray_vfs::Entry>, String>) -> ScriptValue {
    match result {
        Ok(entries) => array(
            entries
                .into_iter()
                .map(|entry| {
                    ScriptValue::Table(vec![
                        (text("name"), ScriptValue::Str(entry.name)),
                        (text("size"), ScriptValue::Int(entry.size as i64)),
                        (text("modif"), ScriptValue::Int(entry.modif)),
                    ])
                })
                .collect(),
        ),
        Err(message) => array(vec![ScriptValue::Bool(false), ScriptValue::Str(message)]),
    }
}

/// Lua surface of the X-Ray file system: `getFS()`, the `FS` enum table, the
/// `lfs` mini-VFS and the bit helpers `lua_extensions` provided in GW
/// (`bit_or` / `bit_and` / `bit_xor` / `bit_not`, needed for `FS_*` flag
/// combinations).
pub(crate) const FS_PRELUDE: &str = r##"
-- X-Ray file system facade (plan 50 §6.3/§6.5, W1). Runs inside SHIM_PRELUDE.
local fs_log = function(message)
  if gwe and gwe.log then gwe.log(message) end
end

local function join_path(alias, rel)
  return __gwe_fs_update_path(tostring(alias or ""), rel ~= nil and tostring(rel) or "")
end

-- FS_file_list_ex items (`GetAt(i):NameShort()`) ---------------------------
local fs_item_methods = {}
function fs_item_methods:NameShort() return self._name end
function fs_item_methods:NameFull() return self._name end
function fs_item_methods:Size() return self._size end
function fs_item_methods:Modif()
  return os.date("%c", self._modif)
end
function fs_item_methods:ModifDigitOnly()
  return os.date("%m/%d/%Y %H:%M", self._modif)
end
local fs_item_mt = { __index = fs_item_methods }

-- FS_file_list_ex (`Size()`, `GetAt(i)` -> item, `Sort(flags)`) -------------
local fs_list_methods = {}
function fs_list_methods:Size() return #self._items end
function fs_list_methods:GetAt(index)
  return self._items[tonumber(index) + 1]
end
function fs_list_methods:Sort() end
local fs_list_mt = { __index = fs_list_methods }

-- FS_file_list (`GetAt(i)` -> name string) ----------------------------------
local fs_names_methods = {}
function fs_names_methods:Size() return #self._names end
function fs_names_methods:GetAt(index) return self._names[tonumber(index) + 1] end
function fs_names_methods:Free() end
local fs_names_mt = { __index = fs_names_methods }

local fs = {}

function fs:update_path(alias, rel)
  return join_path(alias, rel)
end

-- Plan 64 F2: an `(alias, name)` pair is passed to Rust as a pair, so the
-- alias keeps its own tree (`$game_scripts$`, `x` is `gamedata/scripts/x`,
-- never the config `configs/scripts/x`). A single argument stays one path.
function fs:exist(alias, name)
  if name ~= nil then
    if __gwe_fs_exists_pair(tostring(alias), tostring(name)) then return true end
    return nil
  end
  if __gwe_fs_exists(tostring(alias)) then return true end
  return nil
end

function fs:path_exist(alias)
  return __gwe_fs_isdir_pair(tostring(alias), "") or __gwe_fs_isdir(tostring(alias))
end

function fs:physical_path(alias, name)
  if name ~= nil then
    if __gwe_fs_exists_pair(tostring(alias), tostring(name)) then
      return join_path(alias, name)
    end
    return ""
  end
  local path = tostring(alias)
  if __gwe_fs_exists(path) then return path end
  return ""
end

function fs:file_copy(src, dst)
  local r = __gwe_fs_copy(tostring(src), tostring(dst))
  if r[1] then return true end
  fs_log("WARNING: getFS():file_copy failed: " .. tostring(r[2]))
  return false
end

function fs:file_delete(alias, name)
  local r
  if name ~= nil then
    r = __gwe_fs_delete_pair(tostring(alias), tostring(name))
  else
    r = __gwe_fs_delete(tostring(alias))
  end
  if r[1] ~= nil and r[2] ~= nil and type(r[1]) == "boolean" then
    fs_log("WARNING: getFS():file_delete failed: " .. tostring(r[2]))
  end
  return r[1] == true
end

function fs:file_list_open_ex(path, flags, mask)
  local entries = __gwe_fs_list_ex(tostring(path), tonumber(flags) or 1, mask ~= nil and tostring(mask) or "*")
  local items = {}
  if entries[1] ~= false then
    for i = 1, #entries do
      local entry = entries[i]
      items[i] = setmetatable({ _name = entry.name, _size = entry.size, _modif = entry.modif }, fs_item_mt)
    end
  end
  return setmetatable({ _items = items }, fs_list_mt)
end

function fs:file_list_open(alias, a, b)
  local entries, flags
  if b ~= nil then
    flags = tonumber(b) or 1
    entries = __gwe_fs_list_ex_pair(tostring(alias), tostring(a), flags, "*")
  elseif a == nil or type(a) == "number" then
    flags = tonumber(a) or 1
    entries = __gwe_fs_list_ex_pair(tostring(alias), "", flags, "*")
  else
    flags = 1
    entries = __gwe_fs_list_ex_pair(tostring(alias), tostring(a), flags, "*")
  end
  if entries[1] == false then
    return nil
  end
  local names = {}
  for i = 1, #entries do
    names[i] = entries[i].name
  end
  return setmetatable({ _names = names }, fs_names_mt)
end

function fs:rescan_path() end
function fs:append_path(alias, path)
  fs_log("WARNING: getFS():append_path is not available in GWE (alias '" .. tostring(alias) .. "' ignored)")
end

function getFS() return fs end

-- `FS` enum table (CLocatorAPI of xray-16) ---------------------------------
if rawget(_G, "FS") == nil then
  FS = {
    FS_ListFiles = 1,
    FS_ListFolders = 2,
    FS_ClampExt = 4,
    FS_RootOnly = 8,
    FS_sort_by_name_up = 0,
    FS_sort_by_name_down = 1,
    FS_sort_by_size_up = 2,
    FS_sort_by_size_down = 3,
    FS_sort_by_modif_up = 4,
    FS_sort_by_modif_down = 5,
    FSType_Virtual = 0,
    FSType_External = 1,
    FSType_Any = 2,
  }
  FS.update_path = function(alias, rel) return join_path(alias, rel) end
  FS.exist = function(alias, name)
    if name == nil then return __gwe_fs_exists(tostring(alias)) end
    return __gwe_fs_exists_pair(tostring(alias), tostring(name))
  end
  FS.path_exist = function(alias) return fs:path_exist(alias) end
  FS.physical_path = function(alias, name) return fs:physical_path(alias, name) end
  FS.file_copy = function(src, dst) return fs:file_copy(src, dst) end
  FS.file_delete = function(alias, name) return fs:file_delete(alias, name) end
  FS.file_list_open = function(...) return fs:file_list_open(...) end
  FS.file_list_open_ex = function(...) return fs:file_list_open_ex(...) end
  FS.append_path = function(alias, path) return fs:append_path(alias, path) end
  FS.rescan_path = function() end
end

-- `lfs` mini-VFS on the same file system (plan 50 §10 п.1) ------------------
local lfs = {}
lfs._VERSION = "LuaFileSystem (GWE VFS)"

function lfs.dir(path)
  local entries = __gwe_fs_list(tostring(path or "."))
  if entries[1] == false then
    error(tostring(entries[2]), 2)
  end
  local list = { ".", ".." }
  for i = 1, #entries do
    list[#list + 1] = entries[i]
  end
  local index = 0
  local function iterator()
    index = index + 1
    return list[index]
  end
  return iterator, { close = function() end }
end

function lfs.attributes(path, name)
  local r = __gwe_fs_stat(tostring(path or "."))
  local stat = r[1]
  if type(stat) ~= "table" then
    return nil, tostring(r[2] or "no such file or directory")
  end
  if name ~= nil then
    return stat[tostring(name)]
  end
  return stat
end
lfs.symlinkattributes = lfs.attributes

function lfs.currentdir() return "." end

function lfs.mkdir(path)
  local r = __gwe_fs_mkdir(tostring(path))
  if r[1] then return true end
  return nil, tostring(r[2])
end

function lfs.touch(path)
  local r = __gwe_fs_touch(tostring(path))
  if r[1] then return true end
  return nil, tostring(r[2])
end

function lfs.remove(path)
  local r = __gwe_fs_remove(tostring(path))
  if r[1] then return true end
  return nil, tostring(r[2])
end

function lfs.rmdir(path)
  local r = __gwe_fs_rmdir(tostring(path))
  if r[1] then return true end
  return nil, tostring(r[2])
end

-- `lua_extensions` bit helpers of GW (xrLuaFix) -----------------------------
if rawget(_G, "bit_or") == nil and type(bit) == "table" then
  bit_and = function(a, b) return bit.band(a, b) end
  bit_or = function(a, b) return bit.bor(a, b) end
  bit_xor = function(a, b) return bit.bxor(a, b) end
  bit_not = function(a) return bit.bnot(a) end
  bit_lshift = function(a, b) return bit.lshift(a, b) end
  bit_rshift = function(a, b) return bit.rshift(a, b) end
end

if type(package) == "table" and type(package.preload) == "table" then
  package.preload["lfs"] = function() return lfs end
end
if rawget(_G, "lfs") == nil then
  rawset(_G, "lfs", lfs)
end
"##;
