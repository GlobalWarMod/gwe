//! X-Ray-compatible script loader + shim tests (plan 49, W0/W1):
//! VFS namespaces, `require`, `io`, and the real GlobalWar `_g.script` /
//! `utils.script` / `db.script` smoke on the read-only reference root.

use std::path::PathBuf;

use gwe_lua_api::{LuaApi, LuaApiConfig, XrayCompat};

/// Read-only reference copy of the GlobalWar scripts (`gamedata/scripts`).
const REAL_GW_ROOT: &str = r"C:\Games\stalker\GW\GlobalWar";

fn temp_root(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("gwe-scripts-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("gamedata").join("scripts")).expect("temp root");
    std::fs::create_dir_all(dir.join("gamedata").join("configs")).expect("temp configs");
    dir
}

fn write_script(root: &PathBuf, relative: &str, source: &str) {
    let path = root.join("gamedata").join(relative);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).expect("script dir");
    }
    std::fs::write(path, source).expect("write script");
}

fn real_gw_root() -> Option<PathBuf> {
    let root = PathBuf::from(REAL_GW_ROOT);
    let probe = root.join("gamedata").join("scripts").join("_g.script");
    probe.is_file().then_some(root)
}

fn eval_str(api: &LuaApi, source: &str) -> String {
    api.eval(source)
        .unwrap_or_else(|error| panic!("eval failed: {error}\n{source}"))
        .as_str()
        .unwrap_or("")
        .to_owned()
}

#[test]
fn require_and_module_layouts_on_the_lua_api() {
    let root = temp_root("require");
    write_script(&root, "scripts/gw_ui/kit.script", "return { name = 'kit' }");
    write_script(&root, "scripts/group/nested/main.lua", "return { name = 'nested', ping = function() return 'pong' end }");
    write_script(&root, "scripts/gwe_mod/main.lua", "return { name = 'module' }");
    write_script(&root, "scripts/legacy.lua", "return { name = 'legacy' }");
    let api = LuaApi::open(&root, LuaApiConfig::new()).expect("open LuaApi");

    assert_eq!(eval_str(&api, "return require('scripts.gw_ui.kit').name"), "kit");
    assert_eq!(eval_str(&api, "return require('gw_ui.kit').name"), "kit");
    api.require_script("group.nested").unwrap();
    assert_eq!(eval_str(&api, "return require('group.nested').ping()"), "pong");
    assert_eq!(eval_str(&api, "return require('group.nested').name"), "nested");
    assert_eq!(eval_str(&api, "return require('gwe_mod').name"), "module");
    assert_eq!(eval_str(&api, "return require('legacy').name"), "legacy");

    // `LuaApi::require_script` loads and caches the module as well.
    api.require_script("gwe_mod").expect("require_script");
    assert_eq!(
        eval_str(&api, "return tostring(package.loaded['gwe_mod'] ~= nil)"),
        "true"
    );
    let error = api.require_script("absent_module").unwrap_err();
    assert!(error.to_string().contains("not found"), "{error}");

    // The canonical GWE module layout still loads with `load_module_vfs`.
    api.load_module_vfs("gwe_mod_vfs", "scripts/gwe_mod/main.lua")
        .expect("load_module_vfs");
    assert_eq!(eval_str(&api, "return gwe_mod_vfs.name"), "module");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn lazy_namespace_loads_legacy_scripts_and_reports_errors() {
    let root = temp_root("lazy");
    write_script(&root, "scripts/utils.script", "function debug(msg) return 'dbg:' .. tostring(msg) end\nvalue = 5");
    write_script(&root, "scripts/broken.script", "error('namespace boom')");
    let api = LuaApi::open(&root, LuaApiConfig::new()).expect("open LuaApi");

    assert_eq!(eval_str(&api, "return tostring(utils.value)"), "5");
    assert_eq!(eval_str(&api, "return utils.debug('x')"), "dbg:x");
    assert!(api.script_namespace_loaded("utils").unwrap());
    assert!(!api.script_namespace_loaded("db").unwrap());

    // A failing script is swallowed by the lazy path and recorded.
    assert_eq!(eval_str(&api, "return tostring(broken == nil)"), "true");
    let errors = api.script_errors().expect("script errors");
    assert!(
        errors.iter().any(|e| e.contains("namespace boom")),
        "errors: {errors:?}"
    );

    // An explicit load reports the error with its traceback.
    write_script(&root, "scripts/bad.script", "local x = nil\nreturn x.field");
    let error = api.load_script_namespace("bad").unwrap_err();
    assert!(error.to_string().contains("bad.script"), "{error}");
    assert!(api.load_script_namespace("utils").is_ok(), "cached namespace loads again as a no-op");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn io_writes_only_into_the_appdata_area() {
    let root = temp_root("io");
    write_script(&root, "scripts/data.txt", "one\ntwo\n");
    let appdata = root.join("appdata");
    std::fs::create_dir_all(&appdata).expect("appdata");
    let api = LuaApi::open(&root, LuaApiConfig::new()).expect("open LuaApi");

    assert_eq!(
        eval_str(&api, "local f = assert(io.open('scripts/data.txt')) return f:read('*a')"),
        "one\ntwo\n"
    );
    assert_eq!(
        eval_str(
            &api,
            "local f = assert(io.open('appdata/out.txt', 'w')) f:write('hello') f:close() \
             local r = assert(io.open('appdata/out.txt')) local t = r:read('*a') r:close() return t"
        ),
        "hello"
    );
    assert_eq!(
        std::fs::read_to_string(appdata.join("out.txt")).expect("written file"),
        "hello"
    );
    // Writing outside `appdata` is refused and nothing is created in `gamedata`.
    assert_eq!(
        eval_str(
            &api,
            "local f, err = io.open('scripts/data.txt', 'w') return tostring(f == nil and err ~= nil)"
        ),
        "true"
    );
    assert_eq!(
        std::fs::read_to_string(root.join("gamedata").join("scripts").join("data.txt")).unwrap(),
        "one\ntwo\n"
    );

    // Writes disabled: an explicit error, reads still work.
    let api = LuaApi::open(&root, LuaApiConfig::new().without_script_writes()).expect("open");
    assert_eq!(
        eval_str(
            &api,
            "local f, err = io.open('appdata/out.txt', 'w') return tostring(f == nil) .. ':' .. tostring(err)"
        ),
        "true:appdata/out.txt: writes are not allowed here (only the appdata area is writable)"
    );
    assert_eq!(
        eval_str(&api, "local f = assert(io.open('scripts/data.txt')) return f:read('*l')"),
        "one"
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn level_name_comes_from_the_host() {
    let root = temp_root("level");
    let api = LuaApi::open(
        &root,
        LuaApiConfig::new().with_level_name("l01_escape"),
    )
    .expect("open LuaApi");
    assert_eq!(eval_str(&api, "return gwe.level.name()"), "l01_escape");
    api.set_level_name("l02_garbage");
    assert_eq!(eval_str(&api, "return gwe.level.name()"), "l02_garbage");
    assert_eq!(api.level_name(), "l02_garbage");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn xray_shim_smoke_on_fixtures() {
    let root = temp_root("shim");
    write_script(
        &root,
        "scripts/_g.script",
        "VERSION = 'fixture'\n\
         function printf(fmt, ...) log(fmt) end\n\
         function GetString(id) return game.translate_string(id) end\n\
         function RegisterScriptCallback(name, fn) axr_main.callback_set(name, fn) end\n\
         function UnregisterScriptCallback(name, fn) axr_main.callback_unset(name, fn) end\n\
         function SendScriptCallback(name, ...) axr_main.make_callback(name, ...) end",
    );
    write_script(
        &root,
        "scripts/utils.script",
        "function warn(msg) printf('WARN ' .. tostring(msg)) end\n\
         function debug(msg) printf('DEBUG ' .. tostring(msg)) end\n\
         function error(msg) printf('ERROR ' .. tostring(msg)) end",
    );
    write_script(
        &root,
        "scripts/db.script",
        "storage = {}\nactor = nil\n\
         function add_actor(obj) actor = obj end\n\
         function del_actor() actor = nil end",
    );
    write_script(
        &root,
        "scripts/legacy_class.script",
        "class \"legacy_class\"\nfunction legacy_class:__init(v) self.v = v end\n\
         function legacy_class:get() return self.v end\n\
         function legacy_class:make(v) return legacy_class(v) end",
    );
    let api = LuaApi::open(
        &root,
        LuaApiConfig::new()
            .with_level_name("test_level")
            .with_xray_compat(XrayCompat::enabled().with_preload(["utils", "db"]).with_actor_id(7)),
    )
    .expect("open LuaApi with xray compat");

    // Engine globals the real `_g.script` needs.
    assert_eq!(eval_str(&api, "return type(log)"), "function");
    assert_eq!(eval_str(&api, "return type(time_global)"), "function");
    assert_eq!(eval_str(&api, "return type(get_console().execute)"), "function");
    assert_eq!(eval_str(&api, "return type(ini_file)"), "table");
    assert_eq!(eval_str(&api, "return VERSION"), "fixture");
    // `printf` reaches `gwe.log` through the shim `log` (no error, returns nil).
    assert_eq!(
        eval_str(&api, "local r = printf('hello %s', 'world') return tostring(r)"),
        "nil"
    );
    // `time_global()` is milliseconds from `gwe.time()`.
    assert_eq!(
        eval_str(&api, "local t = time_global() return tostring(type(t) == 'number' and t >= 0)"),
        "true"
    );
    // `vector` from the adapter prelude still works.
    assert_eq!(eval_str(&api, "local v = vector(1, 2, 3) return tostring(v.x)"), "1");
    // `GetString` goes through `game.translate_string` → `gwe.loc`.
    assert_eq!(eval_str(&api, "return GetString('st_unknown_id')"), "st_unknown_id");
    // `utils.*` from the fixture namespace.
    assert_eq!(
        eval_str(&api, "local r = utils.warn('w') return tostring(r)"),
        "nil"
    );
    // `db.actor` is the shim proxy with the configured id.
    assert_eq!(eval_str(&api, "return tostring(db.actor:id())"), "7");
    // `level.name()` returns the configured level name.
    assert_eq!(eval_str(&api, "return level.name()"), "test_level");
    // Guard patterns of GW (`if level.get_target_obj then`, `if level.evolution_end then`)
    // must stay false: unimplemented `level.*` methods are `nil`, not stubs.
    assert_eq!(
        eval_str(
            &api,
            "local guarded = 0\n\
             if level.get_target_obj then guarded = guarded + 1 end\n\
             if level.evolution_end then guarded = guarded + 1 end\n\
             if level.object_by_id then guarded = guarded + 1 end\n\
             return tostring(guarded)"
        ),
        "0"
    );
    assert_eq!(eval_str(&api, "return tostring(level.name ~= nil)"), "true");
    // `alife()` exists and answers nil to the calls W0 knows about.
    assert_eq!(
        eval_str(&api, "return tostring(alife():object(1) == nil and alife():actor() == nil)"),
        "true"
    );
    // `sound_object` is a callable stub class with the X-Ray flags.
    assert_eq!(
        eval_str(
            &api,
            "local snd = sound_object('interface\\\\x.ogg')\n\
             local text = tostring(snd:length()) .. ':' .. tostring(snd:playing()) .. ':' .. tostring(snd:play()) \
               .. ':' .. tostring(sound_object.s3d + sound_object.looped)\n\
             snd:stop()\n\
             return text"
        ),
        "0:false:false:3"
    );
    // `lfs` is the VFS mini library over the opened root (plan 50 §10 п.1).
    assert_eq!(
        eval_str(
            &api,
            "local lfs = require('lfs') local names = {} \
             for f in lfs.dir('scripts') do names[f] = true end \
             return tostring(lfs.attributes('scripts/utils.script', 'mode')) \
               .. ':' .. tostring(lfs.attributes('nope', 'mode') == nil) \
               .. ':' .. tostring(names['utils.script'] == true) \
               .. ':' .. tostring(names['.'] == true and names['..'] == true) \
               .. ':' .. tostring(lfs.attributes('scripts', 'mode'))"
        ),
        "file:true:true:true:directory"
    );
    // `time_global()` is monotonic milliseconds (process clock, not game time).
    assert_eq!(
        eval_str(&api, "local a = time_global() local b = time_global() return tostring(b >= a and a >= 0)"),
        "true"
    );
    assert_eq!(eval_str(&api, "return tostring(game.time())"), "0");
    // `db.add_actor(obj)` keeps the proxy table: `db.actor` is never replaced
    // by the actor object (the object is delegated to, `del_actor` clears it).
    assert_eq!(
        eval_str(
            &api,
            "db.add_actor({ id = function() return 99 end })\n\
             local id = db.actor:id()\n\
             db.del_actor()\n\
             return tostring(id) .. '/' .. tostring(db.actor ~= nil) .. '/' .. tostring(db.actor:id())"
        ),
        "99/true/7"
    );
    // Callbacks: register + dispatch reaches the subscriber.
    assert_eq!(
        eval_str(
            &api,
            "received = nil\n\
             RegisterScriptCallback('actor_on_first_update', function(v) received = v end)\n\
             SendScriptCallback('actor_on_first_update', 42)\n\
             return tostring(received)"
        ),
        "42"
    );
    // Unregister stops delivery.
    assert_eq!(
        eval_str(
            &api,
            "local hits = 0\n\
             local function handler() hits = hits + 1 end\n\
             RegisterScriptCallback('save_state', handler)\n\
             SendScriptCallback('save_state')\n\
             UnregisterScriptCallback('save_state', handler)\n\
             SendScriptCallback('save_state')\n\
             return tostring(hits)"
        ),
        "1"
    );
    // `class "name"` creates a callable class table (X-Ray luabind semantics).
    assert_eq!(
        eval_str(&api, "local o = legacy_class.legacy_class(9) return tostring(o:get())"),
        "9"
    );
    assert_eq!(
        eval_str(&api, "return tostring(legacy_class.legacy_class:make(3):get())"),
        "3"
    );
    let errors = api.script_errors().expect("script errors");
    assert!(errors.is_empty(), "unexpected loader errors: {errors:?}");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn real_gw_scripts_load_in_the_headless_vm() {
    let Some(root) = real_gw_root() else {
        eprintln!("skip: reference GlobalWar root not found at {REAL_GW_ROOT}");
        return;
    };
    let api = LuaApi::open(
        &root,
        LuaApiConfig::new()
            .with_level_name("l01_escape")
            .with_xray_compat(
                XrayCompat::enabled()
                    .with_preload(["utils", "db"])
                    .with_actor_id(0),
            ),
    )
    .expect("open LuaApi on the real GW root");

    let errors = api.script_errors().expect("script errors");
    assert!(errors.is_empty(), "loader errors while opening: {errors:?}");

    // The real files (not the shim stubs) are what got loaded:
    // `_g.script` globals, `utils.script` and `db.script` functions.
    assert!(api.script_namespace_loaded("utils").unwrap());
    assert!(api.script_namespace_loaded("db").unwrap());
    assert_eq!(eval_str(&api, "return type(GAME_VERSION)"), "string");
    assert_eq!(
        eval_str(&api, "return tostring(string.find(GAME_VERSION, 'GLOBAL WAR') ~= nil)"),
        "true"
    );
    assert_eq!(eval_str(&api, "return type(utils.protect_addon_fn)"), "function");
    assert_eq!(eval_str(&api, "return type(db.add_obj)"), "function");
    assert_eq!(eval_str(&api, "return type(_G.db.storage)"), "table");

    // Smoke from plan 49 §5.1: printf / strformat / time_global / vector /
    // db.actor:id() / callbacks / level.name().
    assert_eq!(eval_str(&api, "return type(printf)"), "function");
    assert_eq!(eval_str(&api, "return strformat('%s=%d', 'a', 3)"), "a=3");
    assert_eq!(
        eval_str(&api, "return tostring(type(time_global()) == 'number')"),
        "true"
    );
    assert_eq!(
        eval_str(&api, "local v = vector(1, 2, 3) return tostring(v.x + v.y + v.z)"),
        "6"
    );
    assert_eq!(eval_str(&api, "return tostring(db.actor:id())"), "0");
    assert_eq!(eval_str(&api, "return tostring(type(db.storage))"), "table");
    assert_eq!(eval_str(&api, "return level.name()"), "l01_escape");
    assert_eq!(
        eval_str(&api, "return type(utils.debug) .. '/' .. type(utils.warn) .. '/' .. type(utils.error)"),
        "function/function/function"
    );
    // Real `_g.script` callbacks go through `axr_main` (the shim registry).
    assert_eq!(
        eval_str(
            &api,
            "local got = nil\n\
             RegisterScriptCallback('actor_on_first_update', function(v) got = v end)\n\
             SendScriptCallback('actor_on_first_update', 'smoke')\n\
             return tostring(got)"
        ),
        "smoke"
    );
    // `GetString` reaches the X-Ray string table through `gwe.loc`.
    assert_eq!(
        eval_str(&api, "return tostring(type(GetString('st_unknown_id')))"),
        "string"
    );
    let errors = api.script_errors().expect("script errors");
    assert!(errors.is_empty(), "loader errors after the smoke: {errors:?}");
}

#[test]
fn callback_error_does_not_stop_the_next_listener() {
    let root = temp_root("cb-errors");
    let api = LuaApi::open(
        &root,
        LuaApiConfig::new().with_xray_compat(XrayCompat {
            shim: true,
            actor_id: 7,
            ..XrayCompat::default()
        }),
    )
    .expect("open LuaApi with the shim");
    // The first listener throws; the second one still runs, the failure is
    // counted and only successful deliveries are reported (plan 54 X3).
    assert_eq!(
        eval_str(
            &api,
            "local seen = 0 \
             local function bad() error('boom') end \
             local function good(v) seen = seen + v end \
             axr_main.callback_set('actor_on_update', bad) \
             axr_main.callback_set('actor_on_update', good) \
             local delivered = axr_main.make_callback('actor_on_update', 2) \
             local second = axr_main.make_callback('actor_on_update', 3) \
             return tostring(seen) .. '/' .. tostring(delivered) .. '/' .. tostring(second) \
               .. '/' .. tostring(axr_main.callback_errors('actor_on_update')) \
               .. '/' .. tostring(axr_main.callback_count('actor_on_update'))"
        ),
        "5/1/1/2/2"
    );
    // UI callbacks are isolated the same way (monotonic-time log throttle).
    assert_eq!(
        eval_str(
            &api,
            "local hits = 0 \
             axr_main.callback_set('on_key_press', function() error('ui boom') end) \
             axr_main.callback_set('on_key_press', function() hits = hits + 1 end) \
             axr_main.make_callback('on_key_press', 1) \
             axr_main.make_callback('on_key_press', 1) \
             return tostring(hits) .. '/' .. tostring(axr_main.callback_errors('on_key_press'))"
        ),
        "2/2"
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn callback_accepts_event_method_objects_and_defines_priority() {
    let root = temp_root("cb-objects");
    let api = LuaApi::open(
        &root,
        LuaApiConfig::new().with_xray_compat(XrayCompat {
            shim: true,
            actor_id: 7,
            ..XrayCompat::default()
        }),
    )
    .expect("open LuaApi with the shim");
    // GW contract: an object with a method named after the event, called with
    // `self` (`dynamic_news_manager` subscribes `self`).
    assert_eq!(
        eval_str(
            &api,
            "local obj = { hits = 0 } \
             function obj:npc_on_update(v) self.hits = self.hits + v end \
             local ok = axr_main.callback_set('npc_on_update', obj) \
             local delivered = axr_main.make_callback('npc_on_update', 3) \
             return tostring(ok) .. '/' .. tostring(obj.hits) .. '/' .. tostring(delivered)"
        ),
        "true/3/1"
    );
    // Priority: function > event method > `Call` when several match.
    assert_eq!(
        eval_str(
            &api,
            "local both = { method = 0, call = 0 } \
             function both:actor_on_update(v) self.method = self.method + v end \
             function both:Call(v) self.call = self.call + v end \
             axr_main.callback_set('actor_on_update', both) \
             axr_main.make_callback('actor_on_update', 5) \
             local call_only = { calls = 0 } \
             function call_only:Call(v) self.calls = self.calls + v end \
             axr_main.callback_set('actor_on_update', call_only) \
             local delivered = axr_main.make_callback('actor_on_update', 2) \
             return tostring(both.method) .. '/' .. tostring(both.call) .. '/' \
               .. tostring(call_only.calls) .. '/' .. tostring(delivered)"
        ),
        "7/0/2/2"
    );
    // Unsupported handlers are still rejected without registering anything.
    assert_eq!(
        eval_str(
            &api,
            "local ok = axr_main.callback_set('npc_on_hit_callback', 5) \
             return tostring(ok) .. '/' .. tostring(axr_main.callback_exists('npc_on_hit_callback'))"
        ),
        "false/false"
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn callback_reregister_throttle_unsubscribe_and_owner_unload() {
    let root = temp_root("cb-throttle");
    let api = LuaApi::open(
        &root,
        LuaApiConfig::new().with_xray_compat(XrayCompat {
            shim: true,
            actor_id: 7,
            ..XrayCompat::default()
        }),
    )
    .expect("open LuaApi with the shim");
    // Re-registering the same handler updates its throttle instead of adding a
    // duplicate; a huge throttle suppresses the next dispatch, 0 re-enables it.
    assert_eq!(
        eval_str(
            &api,
            "local hits = 0 \
             local function h() hits = hits + 1 end \
             axr_main.callback_set('save_state', h, 100000) \
             axr_main.callback_set('save_state', h, 100000) \
             local count = axr_main.callback_count('save_state') \
             axr_main.make_callback('save_state') \
             axr_main.make_callback('save_state') \
             local throttled = hits \
             axr_main.callback_set('save_state', h, 0) \
             local after_reregister = axr_main.callback_count('save_state') \
             axr_main.make_callback('save_state') \
             return tostring(count) .. '/' .. tostring(after_reregister) .. '/' \
               .. tostring(throttled) .. '/' .. tostring(hits)"
        ),
        "1/1/1/2"
    );
    // Unsubscribing another listener during dispatch skips it; the loop stays
    // safe and the next dispatch sees the updated list.
    assert_eq!(
        eval_str(
            &api,
            "local calls = { a = 0, b = 0 } \
             local a, b \
             function a() calls.a = calls.a + 1 axr_main.callback_unset('on_game_load', b) end \
             function b() calls.b = calls.b + 1 end \
             axr_main.callback_set('on_game_load', a) \
             axr_main.callback_set('on_game_load', b) \
             local first = axr_main.make_callback('on_game_load') \
             local second = axr_main.make_callback('on_game_load') \
             return tostring(calls.a) .. '/' .. tostring(calls.b) .. '/' \
               .. tostring(first) .. '/' .. tostring(second)"
        ),
        "2/0/1/1"
    );
    // Owner unload: an object unregisters itself (module destroy) and stops
    // receiving events.
    assert_eq!(
        eval_str(
            &api,
            "local owner = { hits = 0 } \
             function owner:actor_on_net_destroy() self.hits = self.hits + 1 end \
             axr_main.callback_set('actor_on_net_destroy', owner) \
             axr_main.make_callback('actor_on_net_destroy') \
             axr_main.callback_unset('actor_on_net_destroy', owner) \
             local delivered = axr_main.make_callback('actor_on_net_destroy') \
             return tostring(owner.hits) .. '/' .. tostring(delivered) .. '/' \
               .. tostring(axr_main.callback_exists('actor_on_net_destroy'))"
        ),
        "1/0/false"
    );
    let _ = std::fs::remove_dir_all(&root);
}

/// Migrated GlobalWar tree on D: every GW script lives in `<name>/main.lua`
/// with a layout manifest (`scripts/gwe_layout.txt`).
const REAL_D_ROOT: &str = r"D:\Games\GlobalWarRust";

#[test]
fn layout_manifest_loads_the_migrated_scripts_on_the_lua_api() {
    let root = temp_root("layout");
    write_script(
        &root,
        "scripts/gwe_layout.txt",
        "# migrated fixture\nglobal _g\nnamespace utils\nnamespace stored\n",
    );
    write_script(
        &root,
        "scripts/_g/main.lua",
        "GAME_VERSION = 'GLOBAL WAR fixture'\n\
         function printf(fmt, ...) return string.format(fmt, ...) end",
    );
    write_script(
        &root,
        "scripts/utils/main.lua",
        "value = 5\n\
         function utils_initialize() _G.inits = (_G.inits or 0) + 1 end\n\
         function double(n) return n * 2 end",
    );
    write_script(
        &root,
        "scripts/stored/main.lua",
        "return { keys = { a = 1 } }",
    );
    write_script(&root, "scripts/gwe_mod/main.lua", "return { tag = 'module' }");
    write_script(&root, "scripts/gw_ui/kit/main.lua", "return { tag = 'kit' }");
    write_script(&root, "scripts/late/main.lua", "value = 42");

    let api = LuaApi::open(
        &root,
        LuaApiConfig::new()
            .with_xray_compat(XrayCompat::enabled().with_preload(["utils"]).with_actor_id(0)),
    )
    .expect("open LuaApi with the layout manifest");

    // `global _g` runs into `_G`; `namespace utils` becomes its namespace table.
    assert_eq!(eval_str(&api, "return GAME_VERSION"), "GLOBAL WAR fixture");
    assert!(api.script_namespace_loaded("utils").unwrap());
    assert_eq!(eval_str(&api, "return tostring(utils.value)"), "5");
    assert_eq!(eval_str(&api, "return tostring(utils.double(4))"), "8");
    assert_eq!(eval_str(&api, "return tostring(inits)"), "1");
    // `require` of a marked name is that namespace; a marked script that
    // returns a table keeps it as the `require` result (GW data modules).
    assert_eq!(
        eval_str(
            &api,
            "return tostring(require('utils') == utils and require('scripts.utils') == utils)"
        ),
        "true"
    );
    assert_eq!(
        eval_str(&api, "return tostring(require('scripts.stored').keys.a)"),
        "1"
    );
    // Nested folder modules and unlisted GWE modules keep the module path.
    assert_eq!(eval_str(&api, "return require('gw_ui.kit').tag"), "kit");
    assert_eq!(eval_str(&api, "return require('scripts.gwe_mod').tag"), "module");
    assert_eq!(eval_str(&api, "return tostring(gwe_mod == nil)"), "true");
    assert!(!api.script_namespace_loaded("gwe_mod").unwrap());
    let error = api.load_script_namespace("_g").unwrap_err();
    assert!(error.to_string().contains("classified as global"), "{error}");
    let errors = api.script_errors().expect("script errors");
    assert!(errors.is_empty(), "loader errors: {errors:?}");

    // `scripts/late/main.lua` is not in the manifest yet: the lazy global read
    // stays nil, and adding the manifest line alone changes nothing until the
    // loader cache is invalidated after the VFS layers changed.
    assert_eq!(eval_str(&api, "return tostring(late == nil)"), "true");
    write_script(
        &root,
        "scripts/gwe_layout.txt",
        "# migrated fixture\nglobal _g\nnamespace utils\nnamespace stored\nnamespace late\n",
    );
    assert_eq!(eval_str(&api, "return tostring(late == nil)"), "true");
    api.invalidate_script_cache().expect("invalidate script cache");
    assert_eq!(eval_str(&api, "return tostring(late.value)"), "42");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn real_d_migrated_scripts_load_with_the_layout_manifest() {
    let root = PathBuf::from(REAL_D_ROOT);
    let manifest = root.join("gamedata").join("scripts").join("gwe_layout.txt");
    if !manifest.is_file() {
        eprintln!(
            "skip: migrated GlobalWar root with gamedata/scripts/gwe_layout.txt not found at {REAL_D_ROOT}"
        );
        return;
    }
    let text = std::fs::read_to_string(&manifest).expect("read the D layout manifest");
    let entries: Vec<&str> = text
        .lines()
        .map(|line| line.split('#').next().unwrap_or("").trim())
        .filter(|line| !line.is_empty())
        .collect();
    use std::collections::BTreeSet;
    use std::path::Path;
    fn collect(root: &Path, dir: &Path, files: &mut BTreeSet<String>) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let entry = entry.unwrap();
            let path = entry.path();
            if entry.file_type().unwrap().is_dir() {
                collect(root, &path, files);
            } else if entry.file_name() == "main.lua" {
                let name = dir.strip_prefix(root).unwrap().to_str().unwrap().replace('\\', "/");
                files.insert(name);
            }
        }
    }
    let mut files = BTreeSet::new();
    let scripts = manifest.parent().unwrap();
    collect(scripts, scripts, &mut files);
    for demo in [
        "classes_demo", "controls_demo", "dialogs_demo", "events_demo", "gwe_demo",
        "hud_demo", "inventory_demo", "logic_demo", "mp_demo", "mp_demo/mp_demo",
        "trade_demo", "ui_demo",
    ] {
        files.remove(demo);
    }
    let mut declared = BTreeSet::new();
    for entry in &entries {
        let mut words = entry.split_whitespace();
        let kind = words.next().unwrap();
        let name = words.next().expect("missing script name");
        assert!(words.next().is_none(), "{entry}");
        assert_eq!(kind, if name == "_g" { "global" } else { "namespace" }, "{entry}");
        assert!(declared.insert(name.to_owned()), "duplicate: {name}");
    }
    for required in ["_g", "utils", "db", "axr_main", "modules", "bind_stalker", "task_manager"] {
        assert!(declared.contains(required), "missing {required}");
    }
    assert_eq!(declared, files, "manifest and campaign main.lua files drifted");

    let api = LuaApi::open(
        &root,
        LuaApiConfig::new()
            .with_level_name("l01_escape")
            .with_xray_compat(
                XrayCompat::enabled()
                    .with_preload(["utils", "db"])
                    .with_actor_id(0),
            ),
    )
    .expect("open LuaApi on the migrated D root");
    let errors = api.script_errors().expect("script errors");
    assert!(errors.is_empty(), "loader errors while opening: {errors:?}");
    assert!(api.script_namespace_loaded("utils").unwrap());
    assert!(api.script_namespace_loaded("db").unwrap());

    // Real `_g/main.lua`, `utils/main.lua`, `db/main.lua` (not the shim stubs).
    assert_eq!(eval_str(&api, "return type(GAME_VERSION)"), "string");
    assert_eq!(
        eval_str(&api, "return tostring(string.find(GAME_VERSION, 'GLOBAL WAR') ~= nil)"),
        "true"
    );
    assert_eq!(eval_str(&api, "return type(utils.protect_addon_fn)"), "function");
    assert_eq!(eval_str(&api, "return type(db.add_obj)"), "function");
    assert_eq!(eval_str(&api, "return type(_G.db.storage)"), "table");
    assert_eq!(eval_str(&api, "return strformat('%s=%d', 'a', 3)"), "a=3");

    // A marked namespace loaded lazily from `scripts/<name>/main.lua`.
    assert_eq!(
        eval_str(&api, "return type(npc_storage_bridge.install)"),
        "function"
    );
    assert_eq!(
        eval_str(&api, "return type(npc_storage_bridge.backing_of)"),
        "function"
    );
    // `require` of marked GW data scripts returns the table they return.
    assert_eq!(
        eval_str(&api, "return tostring(require('scripts.gw_keybinding_data').keys ~= nil)"),
        "true"
    );
    assert_eq!(
        eval_str(
            &api,
            "return tostring(require('scripts.gw_options_engine_rows')['tab_gameplay:check_crosshair'] ~= nil)"
        ),
        "true"
    );
    // The unlisted demo GWE modules stay modules, never lazy namespaces.

    // A shim can publish a table without running the corresponding file.
    let loaded = declared.iter()
        .filter(|name| name.as_str() != "_g" && !name.contains('/'))
        .filter(|name| api.script_namespace_loaded(name).unwrap())
        .cloned()
        .collect::<Vec<_>>()
        .join(", ");
    let executed = 1 + loaded.split(", ").filter(|name| !name.is_empty()).count();
    eprintln!(
        "real D smoke: manifest entries {}, files executed {} (loaded: _g, {loaded})",
        entries.len(),
        executed
    );
    for expected in [
        "utils",
        "db",
        "actor_proxy",
        "npc_storage_bridge",
        "gw_keybinding_data",
        "gw_options_engine_rows",
    ] {
        assert!(
            loaded.split(", ").any(|name| name == expected),
            "expected `{expected}` to run in the D smoke, loaded: {loaded}"
        );
    }
    assert!(!api.script_namespace_loaded("gwe_demo").unwrap());
    assert_eq!(eval_str(&api, "return tostring(gwe_demo == nil)"), "true");
    let errors = api.script_errors().expect("script errors");
    assert!(errors.is_empty(), "loader errors after the smoke: {errors:?}");
}
#[test]
fn campaign_bus_and_values_stay_local_to_the_vm() {
    let root = temp_root("campaign-bus");
    for _ in 0..2 {
        let api = LuaApi::open(
            &root,
            LuaApiConfig::new().with_xray_compat(XrayCompat {
                shim: true,
                ..Default::default()
            }),
        )
        .unwrap();
        api.eval(r#"
            assert(event_bus.schema("probe") == nil)
            assert(event_bus.declare("probe", "I"))
            assert(event_bus.declare("probe", "I"))
            assert(not event_bus.declare("probe", "s"))
            assert(not event_bus.has_subscribers("probe"))
            local n = 0
            local function on_probe(v) n = n + v end
            axr_main.callback_set("probe", on_probe)
            event_bus.subscribe("probe", on_probe)
            event_bus.emit("probe", 3)
            assert(n == 3)
            event_bus.unsubscribe("probe", on_probe)
            assert(not event_bus.has_subscribers("probe"))
            local v = vector():set(1,2,3)
            local w = vector():set(v)
            assert(rawequal(v:set(v),v))
            v:set(4,5,6)
            assert(w.z == 3 and v.x == 4)
            assert(not pcall(function() v:set(1,2) end))
            assert(GetARGB(255,1,2,3) == 0xff010203)
            assert(stalker_ids.action_script == 92 and stalker_ids.sound_script == 27)
            assert(move.stand == 2 and look.fire_point == 10)
            local p = net_packet()
            p:w_dir(vector():set(1,0,0))
            p:w_dir(vector():set(0,-1,0))
            p:w_sdir(vector():set(0,0,-3))
            p:w_sdir(vector():set(0,0,0))
            assert(p:r_u16()==255 and p:r_u16()==0x407e)
            assert(p:r_u16()==0x2000 and p:r_float()==3)
            p:r_seek(0)
            local target = vector()
            p:r_dir(target)
            assert(target.x==1 and p:r_dir().y==-1)
            assert(p:r_sdir().z==-3 and p:r_sdir().z==0 and p:r_eof())
            p:w_u16(1)
            local cursor=p:r_tell()
            assert(not pcall(function() p:r_sdir(target) end) and p:r_tell()==cursor)
            p = net_packet()
            p:w_u16(65535)
            p:w_s32(-123)
            p:w_float(-1.25)
            p:w_stringZ("test")
            assert(p:r_u16() == 65535 and p:r_s32() == -123)
            assert(p:r_float() == -1.25 and p:r_stringZ() == "test")
            assert(p:r_eof() and not pcall(function() p:r_u8() end))
            local t = profile_timer()
            t:start()
            t:stop()
            assert(t:time() >= 0)
        "#).unwrap();
    }
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn campaign_packet_encodes_quantized_fields_and_affine_values() {
    let root = temp_root("campaign-packet");
    let api = LuaApi::open(
        &root,
        LuaApiConfig::new().with_xray_compat(XrayCompat {
            shim: true,
            ..Default::default()
        }),
    )
    .unwrap();
    api.eval(
        r#"
        local p = net_packet()
        p:w_float_q8(0, -2, 2)
        p:w_float_q16(4, 0, 8)
        p:w_angle8(-math.pi / 2)
        p:w_angle16(2 * math.pi)
        assert(p.bytes == string.char(128, 0, 128, 191, 255, 255))
        assert(math.abs(p:r_float_q8(-2, 2) - 0.007842) < 0.000002)
        assert(math.abs(p:r_float_q16(0, 8) - 4.000061) < 0.000002)
        assert(math.abs(p:r_angle8() - 3 * math.pi / 2) < 0.007)
        assert(math.abs(p:r_angle16() - 2 * math.pi) < 0.000001)
        assert(p:r_eof())
        assert(not pcall(function() p:w_float_q8(5, 0, 4) end))
        assert(not pcall(function() p:w_angle16(math.huge) end))
        assert(p:w_tell() == 6)

        local id = ClientID()
        assert(id:value() == 0)
        id:set(0xfedcba98)
        p:w_begin(0)
        p:w_clientID(id)
        assert(p.bytes:sub(3) == string.char(0x98, 0xba, 0xdc, 0xfe))
        p:r_begin()
        local result = p:r_clientID()
        assert(result == id and not rawequal(result, id))
        result:set(1)
        assert(result ~= id and id:value() == 0xfedcba98)

        local source = matrix()
        source.c:set(-4, 5, 6)
        source._14_, source._44_ = 100, -100
        p:w_matrix(source)
        assert(p:w_tell() == 54)
        local expected = net_packet()
        for _, vector in ipairs({source.i, source.j, source.k, source.c}) do
            expected:w_vec3(vector)
        end
        assert(p.bytes:sub(7) == expected.bytes)
        local target = matrix()
        target._14_, target._24_, target._34_, target._44_ = 9, 9, 9, 9
        local translation = target.c
        p:r_matrix(target)
        assert(rawequal(target.c, translation))
        assert(target.i.x == 1 and target.j.y == 1 and target.k.z == 1)
        assert(target.c.x == -4 and target.c.y == 5 and target.c.z == 6)
        assert(target._14_ == 0 and target._24_ == 0 and target._34_ == 0 and target._44_ == 1)
        assert(p:r_eof())
        p:r_seek(7)
        assert(not pcall(function() p:r_matrix(target) end))
        assert(p:r_tell() == 7 and target.c.x == -4)
        "#,
    )
    .unwrap();
    std::fs::remove_dir_all(root).unwrap();
}
