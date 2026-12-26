//! `ini_file` / `system_ini()` / `getFS()` / `lfs` tests of the X-Ray shim
//! (plan 50 §4/§6/§10, W1): reads with `#include`/`[section]:base`, writes
//! through the `LtxSaveMode` targets (`gamedata/configs` as GW, the `appdata`
//! overlay, both), `getFS():update_path`/`exist`/`file_copy`/`file_delete`,
//! `lfs`, `time_global_async`, `gwe.configs` and a smoke on the real GW
//! scripts (read-only root: no writes).

use std::path::{Path, PathBuf};

use gwe_lua_api::{LuaApi, LuaApiConfig, LtxSaveMode, XrayCompat};

/// Read-only reference copy of the GlobalWar scripts and configs.
const REAL_GW_ROOT: &str = r"C:\Games\stalker\GW\GlobalWar";

/// `_g.script` fragment of the GW ini memo (`_g.script:2549-2658`): the class
/// methods are added to the `ini_file` table by the script itself.
const G_FRAGMENT: &str = r#"
ini_cache = setmetatable({}, { __mode = "k" })

local function r_memoize(ini, s, k, def, typ)
  local cache = ini_cache[ini]
  if not cache then
    cache = {}
    ini_cache[ini] = cache
  end
  local key = s .. "&" .. k .. "&" .. (typ or "s")
  local cached = cache[key]
  if cached ~= nil then return cached end
  if not (ini:section_exist(s) and ini:line_exist(s, k)) then
    cache[key] = def
    return def
  end
  local result = ini:r_string(s, k)
  if result then
    if typ == 0 then
      result = result == "true" or result == "1" or false
    elseif typ == 1 then
      result = tonumber(result)
    end
  end
  cache[key] = result
  return result
end

function ini_file.r_string_ex(ini, s, k, def) return r_memoize(ini, s, k, def) end
function ini_file.r_bool_ex(ini, s, k, def) return r_memoize(ini, s, k, def, 0) end
function ini_file.r_float_ex(ini, s, k, def) return r_memoize(ini, s, k, def, 1) end
function ini_file.r_line_ex(ini, s, k) return ini:r_line(s, k, "", "") end
"#;

const INC_LTX: &str = "[included]\r\nfrom_include = yes\r\n";

fn temp_root(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("gwe-ini-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("gamedata").join("scripts")).expect("scripts dir");
    std::fs::create_dir_all(dir.join("gamedata").join("configs").join("misc")).expect("configs dir");
    std::fs::create_dir_all(dir.join("appdata")).expect("appdata dir");
    dir
}

const TEST_LTX: &str = "; header comment\r\n#include \"inc.ltx\"\r\n\r\n[base]\r\nx = 1\r\n\r\n[main]:base\r\nname = \"hello world\"   ; keep me\r\ncount = 12abc\r\nratio = 0.5\r\nflag = 1\r\nflag_off = off\r\nvec = 1.0, 2.5, -3.0\r\nquoted = \"a b\"\r\n";

fn write_gamedata(root: &Path, relative: &str, text: &str) {
    let path = root.join("gamedata").join(relative);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).expect("parent dir");
    }
    std::fs::write(path, text).expect("write gamedata file");
}

fn read_gamedata(root: &Path, relative: &str) -> String {
    std::fs::read_to_string(root.join("gamedata").join(relative)).unwrap_or_default()
}

fn fixture_root(tag: &str) -> PathBuf {
    let root = temp_root(tag);
    write_gamedata(&root, "scripts/_g.script", G_FRAGMENT);
    write_gamedata(&root, "configs/misc/test.ltx", TEST_LTX);
    write_gamedata(&root, "configs/misc/inc.ltx", INC_LTX);
    write_gamedata(
        &root,
        "configs/system.ltx",
        "[actor]\r\nhealth_restore_speed = 0.001\r\n",
    );
    write_gamedata(&root, "configs/game.ltx", "[game]\r\nname = test\r\n");
    root
}

fn open_shim(root: &Path, mode: LtxSaveMode) -> LuaApi {
    LuaApi::open(
        root,
        LuaApiConfig::new().with_xray_compat(XrayCompat::enabled().with_ini_save_mode(mode)),
    )
    .expect("open LuaApi with the shim")
}

fn eval_str(api: &LuaApi, source: &str) -> String {
    api.eval(source)
        .unwrap_or_else(|error| panic!("eval failed: {error}\n{source}"))
        .as_str()
        .unwrap_or("")
        .to_owned()
}

fn real_gw_root() -> Option<PathBuf> {
    let root = PathBuf::from(REAL_GW_ROOT);
    let probe = root.join("gamedata").join("scripts").join("_g.script");
    probe.is_file().then_some(root)
}

#[test]
fn ini_file_reads_includes_base_sections_and_types() {
    let root = fixture_root("read");
    let api = open_shim(&root, LtxSaveMode::GamedataConfigs);
    let out = eval_str(
        &api,
        r#"
local ini = ini_file("misc\\test.ltx")
local names = {}
ini:section_for_each(function(name) names[#names + 1] = name end)
table.sort(names)
local v = ini:r_vector("main", "vec")
local ok, key, value = ini:r_line("main", 0, "", "")
local bad_ok = ini:r_line("main", 999, "", "")
return table.concat({
  tostring(ini:section_exist("main")),
  tostring(ini:section_exist("MAIN")),
  tostring(ini:section_exist("included")),
  tostring(ini:section_exist("nope")),
  tostring(ini:line_exist("main", "x")),
  tostring(ini:line_exist("main", "nope")),
  tostring(ini:line_count("main")),
  tostring(ini:section_count()),
  table.concat(names, ","),
  ini:r_string("main", "name"),
  tostring(ini:r_float("main", "ratio")),
  tostring(ini:r_s32("main", "count")),
  tostring(ini:r_u32("main", "x")),
  tostring(ini:r_bool("main", "flag")),
  tostring(ini:r_bool("main", "flag_off")),
  tostring(ini:r_bool("main", "nope")),
  tostring(ini:r_string("main", "nope") == nil),
  tostring(ini:r_float("main", "nope") == nil),
  ini:r_string("included", "from_include"),
  ini:r_string_wq("main", "quoted"),
  tostring(v.x) .. "/" .. tostring(v.y) .. "/" .. tostring(v.z),
  tostring(ok) .. ":" .. key .. "=" .. value,
  tostring(bad_ok),
  ini:fname(),
  tostring(ini:r_string_ex("main", "name", "def")),
  tostring(ini:r_string_ex("main", "nope", "def")),
  tostring(ini:r_bool_ex("main", "flag", false)),
  tostring(ini:r_float_ex("main", "ratio", 0)),
  tostring(ini:r_float_ex("main", "nope", 7)),
  tostring(ini_cache[ini] ~= nil),
}, "|")
"#,
    );
    assert_eq!(
        out,
        "true|true|true|false|true|false|8|3|base,included,main|\"hello world\"|0.5|12|1|true|false|false|true|true|yes|a b|1/2.5/-3|true:x=1|false|configs/misc/test.ltx|\"hello world\"|def|true|0.5|7|true",
        "unexpected read surface"
    );
    let errors = api.script_errors().expect("script errors");
    assert!(errors.is_empty(), "loader errors: {errors:?}");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn system_ini_is_a_singleton_with_a_reloadable_cache() {
    let root = fixture_root("system");
    let api = open_shim(&root, LtxSaveMode::GamedataConfigs);
    let out = eval_str(
        &api,
        r#"
local a = system_ini()
local b = system_ini()
local c = ini_file("system.ltx")
local d = ini_file("system.ltx")
return table.concat({
  tostring(rawequal(a, b)),
  tostring(c == d),
  a:r_string("actor", "health_restore_speed"),
  tostring(a:r_float("actor", "health_restore_speed")),
  tostring(game_ini():section_exist("game")),
  tostring(rawequal(game_ini(), game_ini())),
  tostring(type(openxray_ini())),
  tostring(a:section_exist("actor") and c:line_exist("actor", "health_restore_speed")),
}, "|")
"#,
    );
    assert_eq!(
        out,
        "true|false|0.001|0.001|true|true|table|true",
        "system_ini singleton / game_ini"
    );

    // An external change is picked up by `reload_system_ini()` (same Lua
    // object, cache dropped) and by a handle opened afterwards.
    std::fs::write(
        root.join("gamedata").join("configs").join("system.ltx"),
        "[actor]\r\nhealth_restore_speed = 0.25\r\n",
    )
    .expect("rewrite system.ltx");
    let out = eval_str(
        &api,
        r#"
local same = rawequal(reload_system_ini(), system_ini())
local fresh = ini_file("system.ltx")
return tostring(same) .. "|" .. system_ini():r_string("actor", "health_restore_speed")
  .. "|" .. fresh:r_string("actor", "health_restore_speed")
"#,
    );
    assert_eq!(out, "true|0.25|0.25");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn ini_file_writes_into_gamedata_configs_by_default() {
    let root = fixture_root("write");
    let api = open_shim(&root, LtxSaveMode::GamedataConfigs);
    let out = eval_str(
        &api,
        r#"
local ini = ini_file("misc\\test.ltx")
local readonly_ok, readonly_err = pcall(function() ini:w_string("main", "name", "x") end)
ini:set_readonly(false)
ini:set_override_names(true)
ini:save_at_end(false)
ini:w_string("main", "name", "changed")
ini:w_string("main", "new_key", "v")
ini:w_string("main", "", "actors\\stalker\\a.ogf")
ini:remove_line("main", "count")
local ok = ini:save()
local reread = ini_file("misc\\test.ltx"):r_string("main", "name")
local copied = ini:save_as("configs/misc/copy.ltx")
local direct = ini:save_as_direct("configs/misc/direct.ltx")
return table.concat({
  tostring(readonly_ok),
  tostring(string.find(tostring(readonly_err), "read-only", 1, true) ~= nil),
  tostring(ok),
  reread,
  ini:fname(),
  tostring(copied),
  tostring(direct),
}, "|")
"#,
    );
    assert_eq!(
        out,
        "false|true|true|changed|configs/misc/direct.ltx|true|true",
        "write surface"
    );

    // The game configs file: comments and untouched lines kept, edits applied.
    let text = read_gamedata(&root, "configs/misc/test.ltx");
    assert!(text.contains("; header comment"), "comment lost: {text}");
    assert!(text.contains("#include \"inc.ltx\""), "include lost: {text}");
    assert!(text.contains("[main]:base"), "base lost: {text}");
    assert!(text.contains("name = changed"), "value not written: {text}");
    assert!(text.contains("; keep me"), "trailing comment lost: {text}");
    assert!(text.contains("new_key = v"), "new key missing: {text}");
    assert!(text.contains("actors\\stalker\\a.ogf ="), "nameless line missing: {text}");
    assert!(!text.contains("12abc"), "removed line still there: {text}");
    assert!(text.contains("x = 1"), "base key lost: {text}");
    // `save_as` / `save_as_direct` wrote their files into `gamedata/configs`.
    assert!(read_gamedata(&root, "configs/misc/copy.ltx").contains("name = changed"));
    assert!(read_gamedata(&root, "configs/misc/direct.ltx").contains("name = changed"));
    assert!(!root.join("appdata").join("configs").exists(), "overlay touched in GamedataConfigs mode");

    // `truncate`, `truncate_section`, `add_section` and a new file.
    let out = eval_str(
        &api,
        r#"
local ini = ini_file("misc\\test.ltx")
ini:set_readonly(false)
ini:truncate_section("main")
ini:add_section("extra")
ini:w_string("extra", "k", "v")
local ok = ini:save()
local after_save = ini_file("misc\\test.ltx"):r_string("extra", "k")
local fresh = ini_file("misc\\brand_new.ltx")
fresh:set_readonly(false)
fresh:w_string("s", "k", "v")
local ok_new = fresh:save()
local fresh_value = ini_file("misc\\brand_new.ltx"):r_string("s", "k")
local trunc = ini_file("misc\\test.ltx")
trunc:set_readonly(false)
trunc:truncate()
local ok_trunc = trunc:save()
local count_after = ini_file("misc\\test.ltx"):section_count()
return table.concat({
  tostring(ok),
  tostring(after_save),
  tostring(ok_new),
  tostring(fresh_value),
  tostring(ok_trunc),
  tostring(count_after),
}, "|")
"#,
    );
    assert_eq!(out, "true|v|true|v|true|0");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn ini_file_writes_to_the_appdata_overlay_or_both() {
    // AppData mode: config writes land in the overlay, `gamedata` stays intact,
    // reads see the overlay, `save_as_direct` still writes the game tree.
    let root = fixture_root("appdata");
    let api = open_shim(&root, LtxSaveMode::AppData);
    let out = eval_str(
        &api,
        r#"
local ini = ini_file("misc\\test.ltx")
ini:set_readonly(false)
ini:w_string("main", "name", "overlay")
local ok = ini:save()
local direct = ini:save_as_direct("configs/misc/direct.ltx")
return tostring(ok) .. "|" .. tostring(direct) .. "|" .. ini_file("misc\\test.ltx"):r_string("main", "name")
"#,
    );
    assert_eq!(out, "true|true|overlay");
    let overlay = root.join("appdata").join("configs").join("misc").join("test.ltx");
    let text = std::fs::read_to_string(&overlay).expect("overlay file");
    assert!(text.contains("name = overlay"), "{text}");
    assert!(
        read_gamedata(&root, "configs/misc/test.ltx").contains("name = \"hello world\""),
        "gamedata was written in AppData mode"
    );
    assert!(read_gamedata(&root, "configs/misc/direct.ltx").contains("name = overlay"));
    assert!(!overlay.with_file_name("direct.ltx").exists(), "direct went to the overlay");

    // `appdata/...` paths always write the overlay — also the path
    // `ini_file_ex` builds from `update_path("$app_data_root$", name)` with a
    // `$game_config$` prefix (`configs/appdata/...`).
    let out = eval_str(
        &api,
        r#"
local store = ini_file("appdata/spawner.ltx")
local empty = store:section_exist("sets")
store:set_readonly(false)
store:w_string("sets", "s1_name", "alpha")
local ok = store:save()
local renamed = store:save_as("configs/appdata/spawner.ltx")
return table.concat({
  tostring(empty), tostring(ok), tostring(renamed),
  tostring(ini_file("appdata/spawner.ltx"):r_string("sets", "s1_name")),
  store:fname(),
}, "|")
"#,
    );
    assert_eq!(out, "false|true|true|alpha|appdata/spawner.ltx");
    let store = root.join("appdata").join("spawner.ltx");
    assert!(std::fs::read_to_string(&store).expect("spawner.ltx").contains("s1_name = alpha"));
    assert!(!root.join("gamedata").join("configs").join("spawner.ltx").exists());
    assert!(!root.join("gamedata").join("configs").join("appdata").exists());
    let _ = std::fs::remove_dir_all(&root);

    // Both mode: the same save lands in `gamedata/configs` and in the overlay.
    let root = fixture_root("both");
    let api = open_shim(&root, LtxSaveMode::Both);
    let out = eval_str(
        &api,
        r#"
local ini = ini_file("misc\\test.ltx")
ini:set_readonly(false)
ini:w_string("main", "name", "both")
return tostring(ini:save())
"#,
    );
    assert_eq!(out, "true");
    assert!(read_gamedata(&root, "configs/misc/test.ltx").contains("name = both"));
    let overlay = root.join("appdata").join("configs").join("misc").join("test.ltx");
    assert!(std::fs::read_to_string(overlay).expect("overlay").contains("name = both"));
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn ini_file_flags_path_safety_and_create_ini_file() {
    let root = fixture_root("safety");
    let api = open_shim(&root, LtxSaveMode::GamedataConfigs);
    let out = eval_str(
        &api,
        r#"
local ini = ini_file("misc\\test.ltx")
local created = create_ini_file("[s]\nk = v\nflag = 1\n")
local created_ok, _ = pcall(function() created:w_string("s", "k", "x") end)
local function fails(path)
  local ok, err = pcall(function() return ini_file(path) end)
  return tostring(ok) .. ":" .. tostring(string.find(tostring(err), "not allowed") ~= nil
    or string.find(tostring(err), "alias") ~= nil
    or string.find(tostring(err), "file name") ~= nil)
end
local rw = ini_file("misc\\test.ltx")
rw:set_readonly(false)
rw:w_string("main", "name", "x")
local bad_save, bad_msg = rw:save_as("..\\escape.ltx")
return table.concat({
  tostring(created:section_exist("s")),
  created:r_string("s", "k"),
  tostring(created:r_bool("s", "flag")),
  tostring(created_ok),
  fails("..\\evil.ltx"),
  fails("C:\\Windows\\win.ini"),
  fails("configs/../../x.ltx"),
  fails("$unknown$/x.ltx"),
  fails(""),
  tostring(bad_save == nil),
  tostring(type(bad_msg) == "string"),
  tostring(ini:is_readonly()),
  tostring(ini:save_at_end(false)),
  tostring(ini:set_override_names(true)),
}, "|")
"#,
    );
    assert_eq!(
        out,
        "true|v|true|false|false:true|false:true|false:true|false:true|false:true|true|true|true|true|true"
    );
    assert!(!root.join("escape.ltx").exists() && !root.join("gamedata").join("escape.ltx").exists());
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn get_fs_update_path_exist_copy_delete_and_listing() {
    let root = fixture_root("fs");
    let api = open_shim(&root, LtxSaveMode::GamedataConfigs);
    let out = eval_str(
        &api,
        r#"
local fs = getFS()
local out = {}
local function add(v) out[#out + 1] = tostring(v) end
add(fs:update_path("$game_config$", ""))
add(fs:update_path("$game_config$", "misc\\test.ltx"))
add(fs:update_path("$app_data_root$", ""))
add(fs:update_path("$game_saves$", "a.sav"))
add(fs:update_path("$game_sounds$", ""))
add(fs:update_path("$game_meshes$", "actors"))
add("[" .. fs:update_path("$game_data$", "") .. "]")
add(fs:exist("$game_config$", "misc/test.ltx"))
add(tostring(fs:exist("$game_config$", "misc/nope.ltx") == nil))
add(tostring(fs:exist("$game_saves$") == nil))
add(fs:physical_path("$game_config$", "misc/test.ltx"))
add("[" .. fs:physical_path("$game_config$", "misc/nope.ltx") .. "]")
add(fs:file_copy(fs:update_path("$game_config$", "misc/test.ltx"), fs:update_path("$game_config$", "misc/copy.ltx")))
add(fs:exist("$game_config$", "misc/copy.ltx"))
add(fs:file_copy("configs/misc/nope.ltx", "configs/misc/x.ltx"))
add(fs:file_delete("$game_config$", "misc/copy.ltx"))
add(tostring(fs:exist("$game_config$", "misc/copy.ltx") == nil))
local list = fs:file_list_open_ex("configs/misc", FS.FS_ListFiles, "*.ltx")
add(list:Size())
local first = list:GetAt(0)
add(type(first) ~= "string" and first:NameShort() ~= nil and first:Size() > 0)
local recursive = fs:file_list_open_ex("configs", bit_or(FS.FS_ListFiles, 0), "*.ltx")
local found = false
for i = 0, recursive:Size() - 1 do
  if recursive:GetAt(i):NameFull() == "misc\\test.ltx" then found = true end
end
add(found)
local flat = fs:file_list_open("$game_config$", "misc", bit_or(FS.FS_ListFiles, FS.FS_RootOnly))
local names = {}
for i = 0, flat:Size() - 1 do names[#names + 1] = flat:GetAt(i) end
table.sort(names)
add(table.concat(names, ","))
add(FS.FS_ListFiles .. "/" .. FS.FS_RootOnly .. "/" .. bit_or(FS.FS_ListFiles, FS.FS_RootOnly))
add(fs:rescan_path("$game_config$") == nil)
return table.concat(out, "|")
"#,
    );
    assert_eq!(
        out,
        "configs/|configs/misc/test.ltx|appdata/|appdata/saves/a.sav|sounds/|meshes/actors|[]|true|true|true|configs/misc/test.ltx|[]|true|true|false|true|true|2|true|true|inc.ltx,test.ltx|1/8/9|true"
    );
    assert!(read_gamedata(&root, "configs/misc/copy.ltx").is_empty(), "deleted copy still there");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn lfs_dir_attributes_mkdir_and_touch() {
    let root = fixture_root("lfs");
    let api = open_shim(&root, LtxSaveMode::GamedataConfigs);
    let out = eval_str(
        &api,
        r#"
local lfs = require("lfs")
local names = {}
for entry in lfs.dir("scripts") do names[entry] = true end
local ok_dir, err_dir = pcall(lfs.dir, "nope")
local file_stat = lfs.attributes("scripts/_g.script")
local mkdir_ok = lfs.mkdir("appdata/sub")
local mkdir_bad, mkdir_err = lfs.mkdir("scripts/x")
local touch_ok = lfs.touch("appdata/sub/a.txt")
local touch_bad, touch_err = lfs.touch("scripts/a.txt")
local created = lfs.attributes("appdata/sub/a.txt", "mode")
local removed = lfs.remove("appdata/sub/a.txt")
return table.concat({
  tostring(names["_g.script"] == true and names["."] == true and names[".."] == true),
  tostring(ok_dir),
  tostring(string.find(tostring(err_dir), "no such directory") ~= nil),
  lfs.attributes("scripts/_g.script", "mode"),
  lfs.attributes("scripts", "mode"),
  tostring(type(file_stat) == "table" and file_stat.size > 0 and file_stat.modification > 0),
  tostring(lfs.attributes("nope", "mode") == nil),
  lfs.currentdir(),
  tostring(mkdir_ok),
  tostring(mkdir_bad == nil and type(mkdir_err) == "string"),
  tostring(touch_ok),
  tostring(touch_bad == nil and type(touch_err) == "string"),
  created,
  tostring(removed),
  tostring(lfs.attributes("appdata/sub/a.txt") == nil),
}, "|")
"#,
    );
    assert_eq!(
        out,
        "true|false|true|file|directory|true|true|.|true|true|true|true|file|true|true"
    );
    assert!(root.join("appdata").join("sub").is_dir());
    assert!(!root.join("gamedata").join("scripts").join("a.txt").exists());
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn time_global_async_is_the_same_clock_and_level_time_defaults() {
    let root = fixture_root("time");
    let api = open_shim(&root, LtxSaveMode::GamedataConfigs);
    let out = eval_str(
        &api,
        r#"
local a = time_global()
local b = time_global_async()
local c = time_global_async()
local d = time_global()
return table.concat({
  tostring(type(b) == "number" and b >= 0),
  tostring(math.abs(b - a) <= 50 and c >= b and d >= a),
  tostring(gwe.level.get_time_hours()),
  tostring(gwe.level.get_time_minutes()),
  tostring(gwe.level.get_time_days()),
  tostring(level.get_time_hours()),
  tostring(level.get_time_minutes()),
  tostring(level.get_time_days()),
}, "|")
"#,
    );
    assert_eq!(out, "true|true|0|0|0|0|0|0");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn gwe_configs_facade_reads_writes_and_invalidates() {
    let root = fixture_root("configs");
    let api = open_shim(&root, LtxSaveMode::GamedataConfigs);
    let out = eval_str(
        &api,
        r#"
local section = gwe.configs.section("misc\\test.ltx", "main")
local sections = gwe.configs.sections("misc\\test.ltx")
local has_main = false
for _, name in ipairs(sections) do if name == "main" then has_main = true end end
local out = {}
local function add(v) out[#out + 1] = tostring(v) end
add(rawequal(gwe.configs.system(), system_ini()))
add(gwe.configs.read("misc\\test.ltx", "main", "name"))
add(tostring(gwe.configs.read("misc\\test.ltx", "main", "nope") == nil))
add(tostring(section.name == "\"hello world\"" and section.ratio == "0.5"))
add(has_main)
add(gwe.configs.from_string("[x]\ny = z\n"):r_string("x", "y"))
gwe.configs.write("misc\\facade.ltx", "s", "k", "v")
add(gwe.configs.save("misc\\facade.ltx"))
add(gwe.configs.read("misc\\facade.ltx", "s", "k"))
add(gwe.configs.invalidate(nil) > 0)
add(tostring(gwe.configs.read("misc\\facade.ltx", "s", "k") == "v"))
return table.concat(out, "|")
"#,
    );
    assert_eq!(out, "true|\"hello world\"|true|true|true|z|true|v|true|true");
    assert!(read_gamedata(&root, "configs/misc/facade.ltx").contains("k = v"));
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn real_gw_scripts_smoke_with_ini_fs_and_lfs() {
    let Some(root) = real_gw_root() else {
        eprintln!("skip: reference GlobalWar root not found at {REAL_GW_ROOT}");
        return;
    };
    // Read-only smoke: the reference root is never written to.
    let api = LuaApi::open(
        &root,
        LuaApiConfig::new()
            .with_level_name("l01_escape")
            .with_xray_compat(
                XrayCompat::enabled()
                    .with_preload(["utils", "db"])
                    .with_ini_save_mode(LtxSaveMode::GamedataConfigs),
            ),
    )
    .expect("open LuaApi on the real GW root");
    let errors = api.script_errors().expect("script errors");
    assert!(errors.is_empty(), "loader errors while opening: {errors:?}");

    // `system_ini()` with the real `_g.script` memo (`ini_cache`) and `_ex`.
    let out = eval_str(
        &api,
        r#"
local sys = system_ini()
local cached = utils.ini_cached("misc\\task_manager.ltx")
local again = utils.ini_cached("misc\\task_manager.ltx")
local fe = ini_file_ex("axr_options.ltx", true)
local lines = 0
for i = 0, fe.ini:line_count("character_creation") - 1 do
  local ok, key, value = fe.ini:r_line("character_creation", i, "", "")
  if ok and key ~= "" then lines = lines + 1 end
end
local sections = fe:get_sections()
local collected = fe:collect_section("character_creation")
local picked = 0
for _ in pairs(collected) do picked = picked + 1 end
local list = getFS():file_list_open_ex(getFS():update_path("$game_config$", "misc"),
  bit_or(FS.FS_ListFiles, FS.FS_RootOnly), "*.ltx")
local sound_scripts = 0
for entry in lfs.dir("scripts") do
  if string.sub(entry, -7) == ".script" then sound_scripts = sound_scripts + 1 end
end
return table.concat({
  tostring(rawequal(sys, system_ini())),
  tostring(sys:section_exist("actor")),
  tostring(type(sys:r_string("actor", "class"))),
  tostring(sys:r_string("actor", "class") == "S_ACTOR"),
  tostring(sys:r_float_ex("actor", "max_item_mass", 0) == 40),
  tostring(sys:r_bool_ex("actor", "gw_no_such_key", true)),
  tostring(type(clear_ini_cache) == "function"),
  tostring(rawequal(cached, again)),
  tostring(cached:section_exist("drx_sl_find_wish_granter_task") or cached:section_count() > 0),
  tostring(fe:section_exist("character_creation")),
  tostring(type(fe:r_value("character_creation", "new_game_faction", 0, ""))),
  tostring(lines > 0),
  tostring(picked > 0),
  tostring(#sections > 0),
  getFS():update_path("$game_config$", ""),
  tostring(getFS():exist("$game_config$", "system.ltx")),
  tostring(getFS():exist("$game_config$", "nope.ltx") == nil),
  tostring(list:Size() > 0),
  tostring(sound_scripts > 100),
  lfs.attributes("scripts/_g.script", "mode"),
  tostring(gwe.level.get_time_hours()),
  tostring(math.abs(time_global_async() - time_global()) <= 50),
}, "|")
"#,
    );
    assert_eq!(
        out,
        "true|true|string|true|true|true|true|true|true|true|string|true|true|true|configs/|true|true|true|true|file|0|true",
        "real GW ini/fs smoke"
    );
    let errors = api.script_errors().expect("script errors");
    assert!(errors.is_empty(), "loader errors after the smoke: {errors:?}");
}

#[test]
fn invalidate_keeps_uncommitted_edits_and_create_ini_file() {
    let root = fixture_root("invalidate");
    let api = open_shim(&root, LtxSaveMode::GamedataConfigs);

    // write → invalidate(nil) → save keeps the edit
    let out = eval_str(
        &api,
        r#"
local ini = ini_file("misc\\test.ltx")
local original = ini:r_string("main", "name")
ini:set_readonly(false)
ini:w_string("main", "name", "kept_after_invalidate")
local dropped = gwe.configs.invalidate(nil)
local ok = ini:save()
local reread = ini_file("misc\\test.ltx"):r_string("main", "name")
return table.concat({
  original,
  tostring(dropped > 0),
  tostring(ok),
  reread,
  ini:fname(),
}, "|")
"#,
    );
    assert_eq!(
        out,
        "\"hello world\"|true|true|kept_after_invalidate|configs/misc/test.ltx",
        "write → invalidate(nil) → save"
    );
    let text = read_gamedata(&root, "configs/misc/test.ltx");
    assert!(text.contains("name = kept_after_invalidate"), "{text}");
    assert!(text.contains("; header comment"), "comment lost: {text}");

    // write → invalidate(same path) → save keeps the edit
    let out = eval_str(
        &api,
        r#"
local ini = ini_file("misc\\test.ltx")
ini:set_readonly(false)
ini:w_string("main", "name", "kept_after_path_invalidate")
local dropped = gwe.configs.invalidate("misc\\test.ltx")
local ok = ini:save()
return table.concat({
  tostring(dropped),
  tostring(ok),
  ini_file("misc\\test.ltx"):r_string("main", "name"),
}, "|")
"#,
    );
    assert_eq!(out, "1|true|kept_after_path_invalidate", "write → invalidate(path) → save");
    assert!(
        read_gamedata(&root, "configs/misc/test.ltx").contains("name = kept_after_path_invalidate")
    );

    // create_ini_file → invalidate → save_as keeps its only copy
    let out = eval_str(
        &api,
        r#"
local created = create_ini_file("[s]\nk = v\n")
created:set_readonly(false)
created:w_string("s", "k", "edited")
gwe.configs.invalidate(nil)
local ok = created:save_as("configs/misc/created.ltx")
return table.concat({
  tostring(ok),
  tostring(created:section_exist("s")),
  created:r_string("s", "k"),
  ini_file("misc\\created.ltx"):r_string("s", "k"),
}, "|")
"#,
    );
    assert_eq!(out, "true|true|edited|edited", "create_ini_file → invalidate → save_as");
    assert!(read_gamedata(&root, "configs/misc/created.ltx").contains("k = edited"));
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn two_handles_same_path_keep_their_own_edits_across_invalidate() {
    let root = fixture_root("two-handles");
    let api = open_shim(&root, LtxSaveMode::GamedataConfigs);
    let out = eval_str(
        &api,
        r#"
local a = ini_file("misc\\test.ltx")
local b = ini_file("misc\\test.ltx")
a:set_readonly(false)
b:set_readonly(false)
a:w_string("main", "name", "from_a")
b:w_string("main", "name", "from_b")
gwe.configs.invalidate(nil)
local ok_a = a:save_as("configs/misc/from_a.ltx")
local ok_b = b:save()
return table.concat({
  tostring(ok_a),
  tostring(ok_b),
  a:fname(),
  b:fname(),
  ini_file("misc\\from_a.ltx"):r_string("main", "name"),
  ini_file("misc\\test.ltx"):r_string("main", "name"),
}, "|")
"#,
    );
    assert_eq!(
        out,
        "true|true|configs/misc/from_a.ltx|configs/misc/test.ltx|from_a|from_b"
    );
    assert!(read_gamedata(&root, "configs/misc/from_a.ltx").contains("name = from_a"));
    assert!(read_gamedata(&root, "configs/misc/test.ltx").contains("name = from_b"));
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn unreadable_source_is_an_error_and_never_overwrites_a_target() {
    let root = fixture_root("read-error");
    // An existing but unreadable path: a directory where the config file is
    // expected makes the read fail while `resolve` still sees the path.
    let broken = root
        .join("gamedata")
        .join("configs")
        .join("misc")
        .join("broken.ltx");
    std::fs::create_dir_all(&broken).expect("broken path dir");
    write_gamedata(&root, "configs/misc/target.ltx", "[t]\r\nkeep = yes\r\n");
    let target = root
        .join("gamedata")
        .join("configs")
        .join("misc")
        .join("target.ltx");
    let before = std::fs::read(&target).expect("target before");

    let api = open_shim(&root, LtxSaveMode::GamedataConfigs);
    let out = eval_str(
        &api,
        r#"
broken_ini = ini_file("misc\\broken.ltx")
local ini = broken_ini
local read_ok, read_err = pcall(function() return ini:section_exist("t") end)
local rw_ok, rw_err = pcall(function() ini:set_readonly(false) end)
local write_ok, write_err = pcall(function() ini:w_string("t", "keep", "no") end)
local save_ok, save_err = ini:save_as("configs/misc/target.ltx")
local function has(err) return string.find(tostring(err), "cannot read", 1, true) ~= nil end
return table.concat({
  tostring(read_ok),
  tostring(has(read_err)),
  tostring(rw_ok),
  tostring(has(rw_err)),
  tostring(write_ok),
  tostring(has(write_err)),
  tostring(save_ok == nil),
  tostring(has(save_err)),
}, "|")
"#,
    );
    assert_eq!(out, "false|true|false|true|false|true|true|true");
    assert_eq!(
        std::fs::read(&target).expect("target after"),
        before,
        "save_as must not overwrite the target after a failed read"
    );

    // Recovery: once the path is readable again the same failed handle works
    // (the failed read was neither cached nor turned into an owned document).
    std::fs::remove_dir(&broken).expect("remove broken dir");
    write_gamedata(&root, "configs/misc/broken.ltx", "[t]\r\nfixed = yes\r\n");
    let out = eval_str(
        &api,
        r#"
local ini = broken_ini
local before = ini:r_string("t", "fixed")
ini:set_readonly(false)
ini:w_string("t", "fixed", "recovered")
local ok = ini:save()
return table.concat({
  tostring(before),
  tostring(ok),
  ini_file("misc\\broken.ltx"):r_string("t", "fixed"),
}, "|")
"#,
    );
    assert_eq!(out, "yes|true|recovered", "recovery after a failed read");
    assert!(read_gamedata(&root, "configs/misc/broken.ltx").contains("fixed = recovered"));
    assert_eq!(
        std::fs::read(&target).expect("target still unchanged"),
        before,
        "recovery must not touch the other target"
    );
    let _ = std::fs::remove_dir_all(&root);
}
