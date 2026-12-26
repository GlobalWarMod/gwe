//! X-Ray-compatible script loader tests: VFS namespaces, `require`,
//! `package`, `dofile` / `loadfile`, `io` and the sandbox levels.

use std::sync::Arc;

use gwe_script::{SandboxLevel, ScriptEngine, ScriptHost, ScriptValue, VmConfig};
use gwe_script_lua::{FsResult, LuaEngine, LuaHost, MemoryFs, ScriptFs};

fn standard_host(fs: &Arc<MemoryFs>) -> Arc<LuaHost> {
    LuaEngine::new()
        .spawn_host_with_fs(
            VmConfig::new("loader").with_sandbox(SandboxLevel::Standard),
            fs.clone(),
        )
        .expect("spawn loader VM")
}

fn eval_str(host: &Arc<LuaHost>, source: &str) -> String {
    host.eval(source)
        .unwrap_or_else(|error| panic!("eval failed: {error}\n{source}"))
        .as_str()
        .unwrap_or("")
        .to_owned()
}

#[test]
fn require_resolves_the_canonical_and_legacy_layouts() {
    let fs = Arc::new(MemoryFs::new());
    fs.insert_str("scripts/my_mod/main.lua", "return { kind = 'main', value = 7 }");
    fs.insert_str("scripts/legacy.lua", "return { kind = 'lua' }");
    fs.insert_str("scripts/old.script", "return { kind = 'script' }");
    fs.insert_str("scripts/gw_ui/kit.script", "return { kind = 'kit' }");
    fs.insert_str("scripts/group/nested/main.lua", "return { kind = 'nested' }");
    let host = standard_host(&fs);

    assert_eq!(eval_str(&host, "return require('my_mod').kind"), "main");
    assert_eq!(eval_str(&host, "return require('legacy').kind"), "lua");
    assert_eq!(eval_str(&host, "return require('old').kind"), "script");
    assert_eq!(eval_str(&host, "return require('gw_ui.kit').kind"), "kit");
    // X-Ray style `require('scripts.<path>')`.
    assert_eq!(
        eval_str(&host, "return require('scripts.gw_ui.kit').kind"),
        "kit"
    );
    assert_eq!(eval_str(&host, "return require('group.nested').kind"), "nested");
    assert_eq!(
        eval_str(&host, "return tostring(require('group.nested').value == nil)"),
        "true"
    );

    // The module table is cached: the second require returns the same table.
    assert_eq!(
        eval_str(
            &host,
            "local a = require('my_mod') local b = require('my_mod') return tostring(a == b)"
        ),
        "true"
    );
    // A module without a return value is cached as `true`.
    fs.insert_str("scripts/side_effect.lua", "counter = (counter or 0) + 1");
    assert_eq!(
        eval_str(
            &host,
            "require('side_effect') require('side_effect') return tostring(counter)"
        ),
        "1"
    );
    assert_eq!(
        eval_str(&host, "return tostring(require('side_effect'))"),
        "true"
    );
}

#[test]
fn require_uses_package_loaded_preload_and_path() {
    let fs = Arc::new(MemoryFs::new());
    fs.insert_str("scripts/plain.lua", "return { tag = 'file' }");
    fs.insert_str("scripts/alt/thing.lua", "return { tag = 'alt' }");
    let host = standard_host(&fs);

    // package.preload wins over the file system.
    assert_eq!(
        eval_str(
            &host,
            "package.preload['virtual'] = function(name) return { tag = name } end \
             return require('virtual').tag"
        ),
        "virtual"
    );
    assert_eq!(
        eval_str(&host, "return tostring(package.loaded['virtual'] ~= nil)"),
        "true"
    );
    // package.path is configurable (VFS paths only).
    assert_eq!(
        eval_str(
            &host,
            "local saved = package.path package.path = 'scripts/alt/?.lua' \
             local tag = require('thing').tag package.path = saved return tag"
        ),
        "alt"
    );
    // A missing module reports the tried paths and does not panic.
    let error = host.eval("return require('does_not_exist')").unwrap_err();
    let text = error.to_string();
    assert!(
        text.contains("module 'does_not_exist' not found"),
        "unexpected error: {text}"
    );
    assert!(text.contains("scripts/does_not_exist/main.lua"), "{text}");
}

#[test]
fn require_rejects_cycles_and_path_escapes() {
    let fs = Arc::new(MemoryFs::new());
    fs.insert_str("scripts/a.lua", "return require('b')");
    fs.insert_str("scripts/b.lua", "return require('a')");
    let host = standard_host(&fs);

    let error = host.eval("return require('a')").unwrap_err();
    let text = error.to_string();
    assert!(
        text.contains("circular dependency") && text.contains("'a'"),
        "unexpected error: {text}"
    );
    // The failed cycle does not wedge the loader: another module still loads.
    fs.insert_str("scripts/ok.lua", "return 'ok'");
    assert_eq!(eval_str(&host, "return require('ok')"), "ok");

    // Path escapes never reach the real file system.
    let error = host.eval("return require('../outside')").unwrap_err();
    assert!(
        error.to_string().contains("not found"),
        "unexpected error: {error}"
    );
    // A module name that contains path separators is not a path: dots are the
    // only separator, so `scripts...x` looks for `scripts///x` inside the VFS.
    assert!(host.eval("return require('scripts...outside')").is_err());
}

#[test]
fn lazy_globals_load_legacy_scripts_and_run_initialize_once() {
    let fs = Arc::new(MemoryFs::new());
    fs.insert_str(
        "scripts/db.script",
        "answer = 42\n\
         function db_initialize()\n  initialize_calls = (initialize_calls or 0) + 1\nend\n\
         function helper() return 1 end",
    );
    fs.insert_str("scripts/counter.lua", "loads = (loads or 0) + 1\nvalue = loads");
    fs.insert_str("scripts/from_main/main.lua", "return { kind = 'main' }");
    let host = standard_host(&fs);

    assert_eq!(eval_str(&host, "return tostring(db.answer)"), "42");
    // `<name>_initialize` ran exactly once and the namespace is cached.
    assert_eq!(eval_str(&host, "return tostring(db.initialize_calls)"), "1");
    assert_eq!(eval_str(&host, "return tostring(db.initialize_calls)"), "1");
    // The namespace table falls back to `_G` (`__index = _G`).
    assert_eq!(
        eval_str(&host, "return tostring(db.string.upper('a'))"),
        "A"
    );
    // `_G` sees the namespace and the script's globals live in it.
    assert_eq!(eval_str(&host, "return tostring(_G.db.helper())"), "1");
    assert_eq!(eval_str(&host, "return tostring(rawget(_G, 'helper'))"), "nil");

    // `.lua` is accepted as a namespace as well.
    assert_eq!(eval_str(&host, "return tostring(counter.value)"), "1");
    assert_eq!(eval_str(&host, "return tostring(counter.value)"), "1");
    // `scripts/<name>/main.lua` is a GWE module, not a namespace: a lazy global
    // read must not pick it up (it is loaded by `require` / `load_module_vfs`).
    assert_eq!(eval_str(&host, "return tostring(from_main == nil)"), "true");
    assert_eq!(eval_str(&host, "return require('from_main').kind"), "main");

    // A missing global stays nil (no error, no panic) and is cached as missing.
    assert_eq!(eval_str(&host, "return tostring(nothing_here == nil)"), "true");
    assert_eq!(eval_str(&host, "return tostring(nothing_here == nil)"), "true");
}

#[test]
fn failing_script_is_reported_not_raised() {
    let fs = Arc::new(MemoryFs::new());
    fs.insert_str("scripts/broken.script", "local x = nil\nerror('boom')");
    fs.insert_str("scripts/bad_init.script", "function bad_init_initialize() error('init boom') end");
    let host = standard_host(&fs);

    // Lazy access swallows the failure (X-Ray `auto_load` returns nil) ...
    assert_eq!(eval_str(&host, "return tostring(broken == nil)"), "true");
    let errors = host.script_errors().unwrap();
    assert!(
        errors.iter().any(|e| e.contains("boom") && e.contains("broken")),
        "errors: {errors:?}"
    );
    // ... while an explicit namespace load reports the Lua error with traceback.
    let error = host.load_script_namespace("bad_init").unwrap_err();
    let text = format!("{error:?}");
    assert!(text.contains("init boom"), "{text}");
    assert!(text.contains("bad_init_initialize"), "{text}");
    let error = host.load_script_namespace("missing_script").unwrap_err();
    assert!(error.to_string().contains("not found"), "{error}");
    assert!(host.load_script_namespace("not a name").is_err());
}

#[test]
fn global_script_loads_into_the_globals() {
    let fs = Arc::new(MemoryFs::new());
    fs.insert_str(
        "scripts/_g.script",
        "function printf(fmt, ...) return string.format(fmt, ...) end\nVERSION = 'test'",
    );
    let host = standard_host(&fs);
    host.load_script_global("_g").unwrap();
    assert_eq!(eval_str(&host, "return printf('%s', VERSION)"), "test");
    // Loading twice is a no-op.
    host.load_script_global("_g").unwrap();
    assert_eq!(eval_str(&host, "return VERSION"), "test");
    assert!(host.load_script_global("absent_global").is_err());
}

#[test]
fn dofile_and_loadfile_read_through_the_vfs() {
    let fs = Arc::new(MemoryFs::new());
    fs.insert_str("scripts/lib.lua", "local a, b = ...\nreturn { sum = (a or 0) + (b or 0) }");
    fs.insert_str("scripts/syntax_error.lua", "return (");
    let host = standard_host(&fs);

    assert_eq!(
        eval_str(&host, "return tostring(dofile('scripts/lib.lua').sum)"),
        "0"
    );
    assert_eq!(
        eval_str(&host, "local f = assert(loadfile('scripts/lib.lua')) return tostring(f(2, 3).sum)"),
        "5"
    );
    assert_eq!(
        eval_str(&host, "local f = loadfile('scripts/lib.lua') local env = { } setfenv(f, env) f(1, 1) return tostring(env.sum == nil and 'isolated' or 'leaked')"),
        "isolated"
    );
    // Missing file: `loadfile` returns nil + message, `dofile` raises.
    assert_eq!(
        eval_str(&host, "local f, err = loadfile('scripts/absent.lua') return tostring(f == nil and err ~= nil)"),
        "true"
    );
    let error = host.eval("return dofile('scripts/absent.lua')").unwrap_err();
    assert!(error.to_string().contains("cannot open"), "{error}");
    // Compile errors: `loadfile` returns nil + message, `dofile` raises.
    assert_eq!(
        eval_str(&host, "local f, err = loadfile('scripts/syntax_error.lua') return tostring(f == nil and err ~= nil)"),
        "true"
    );
    let error = host.eval("return dofile('scripts/syntax_error.lua')").unwrap_err();
    assert!(error.to_string().contains("unexpected"), "{error}");
    // `load` / `loadstring` keep stdlib behaviour.
    assert_eq!(eval_str(&host, "return tostring(loadstring('return 40 + 2')())"), "42");
    assert_eq!(eval_str(&host, "return tostring(load('return 1 + 1')())"), "2");
    // Escapes are rejected by the VFS, not resolved on the real disk.
    let error = host.eval("return dofile('../../Windows/win.ini')").unwrap_err();
    assert!(error.to_string().contains("cannot open"), "{error}");
}

#[test]
fn io_reads_and_writes_through_the_vfs() {
    let fs = Arc::new(MemoryFs::new());
    fs.insert_str(
        "scripts/data.txt",
        "first line\nsecond line\n42 rest\n",
    );
    let host = standard_host(&fs);

    assert_eq!(
        eval_str(
            &host,
            "local f = assert(io.open('scripts/data.txt', 'r')) \
             local text = f:read('*a') f:close() return text"
        ),
        "first line\nsecond line\n42 rest\n"
    );
    assert_eq!(
        eval_str(
            &host,
            "local f = assert(io.open('scripts/data.txt')) \
             local a = f:read('*l') local b = f:read('*l') local n = f:read('*n') \
             local rest = f:read('*l') f:close() return a .. '|' .. b .. '|' .. n .. '|' .. rest"
        ),
        "first line|second line|42| rest"
    );
    assert_eq!(
        eval_str(
            &host,
            "local f = assert(io.open('scripts/data.txt')) f:seek('set', 6) local part = f:read(4) \
             local pos = f:seek() f:close() return part .. '@' .. pos"
        ),
        "line@10"
    );
    assert_eq!(
        eval_str(
            &host,
            "local f = assert(io.open('scripts/data.txt')) local out = {} \
             for line in f:lines() do out[#out + 1] = line end f:close() return table.concat(out, ',')"
        ),
        "first line,second line,42 rest"
    );
    assert_eq!(
        eval_str(
            &host,
            "local out = {} for line in io.lines('scripts/data.txt') do out[#out + 1] = line end \
             return table.concat(out, '/')"
        ),
        "first line/second line/42 rest"
    );
    assert_eq!(
        eval_str(
            &host,
            "local f, err = io.open('scripts/absent.txt') return tostring(f == nil and err ~= nil)"
        ),
        "true"
    );
    assert_eq!(
        eval_str(
            &host,
            "local f = assert(io.open('scripts/data.txt')) f:close() \
             return io.type(f) .. '/' .. tostring(io.type(io.stdout))"
        ),
        "closed file/file"
    );

    // Writes go to the writable area only and are persisted through the VFS.
    assert_eq!(
        eval_str(
            &host,
            "local f = assert(io.open('appdata/out.txt', 'w')) f:write('hello ', 5) f:close() \
             local r = assert(io.open('appdata/out.txt')) local text = r:read('*a') r:close() return text"
        ),
        "hello 5"
    );
    assert_eq!(fs.get("appdata/out.txt").as_deref(), Some("hello 5"));
    assert_eq!(
        eval_str(
            &host,
            "local f = assert(io.open('appdata/out.txt', 'a')) f:write('!') f:close() \
             local r = assert(io.open('appdata/out.txt')) local text = r:read('*a') r:close() return text"
        ),
        "hello 5!"
    );
    // Writing outside the writable area is refused with a clear message.
    assert_eq!(
        eval_str(
            &host,
            "local f, err = io.open('scripts/data.txt', 'w') return tostring(f == nil and err ~= nil)"
        ),
        "true"
    );
    let error = host
        .eval("local f, err = io.open('scripts/data.txt', 'w') return err")
        .unwrap();
    let text = error.as_str().unwrap_or("").to_owned();
    assert!(text.contains("writes are not allowed here"), "{text}");

    // io.output / io.input defaults, stdout/stderr pseudo files.
    assert_eq!(
        eval_str(
            &host,
            "io.output('appdata/default.txt') io.write('via default') io.close() \
             io.input('appdata/default.txt') local text = io.read('*a') io.input(io.stdin) return text"
        ),
        "via default"
    );
    assert_eq!(
        eval_str(&host, "io.stdout:write('to log') io.stderr:write('to log') return 'ok'"),
        "ok"
    );
    assert_eq!(
        eval_str(&host, "return tostring(io.popen('cmd') == nil and io.tmpfile() == nil)"),
        "true"
    );
    assert_eq!(eval_str(&host, "return tostring(io.stdin:read('*l') == nil)"), "true");
}

#[test]
fn io_write_limits_are_enforced() {
    let mut fs = MemoryFs::new();
    fs.set_limits(8, 12);
    let fs = Arc::new(fs);
    let host = standard_host(&fs);
    assert_eq!(
        eval_str(
            &host,
            "local f = assert(io.open('appdata/ok.txt', 'w')) f:write('12345678') \
             local ok, err = f:flush() return tostring(ok) .. '/' .. tostring(err)"
        ),
        "true/nil"
    );
    assert_eq!(
        eval_str(
            &host,
            "local f = assert(io.open('appdata/big.txt', 'w')) f:write('123456789') \
             local ok, err = f:flush() f:close() return tostring(ok) .. ':' .. tostring(err ~= nil)"
        ),
        "nil:true"
    );
    assert_eq!(fs.get("appdata/big.txt"), None);
}

#[test]
fn sandbox_levels_keep_their_guarantees_with_a_loader() {
    let fs = Arc::new(MemoryFs::new());
    fs.insert_str("scripts/db.script", "answer = 42");
    fs.insert_str("scripts/mod.lua", "return { tag = 'vfs' }");

    // Strict: no loader surface at all, even with a file system attached.
    let strict = LuaEngine::new()
        .spawn_host_with_fs(
            VmConfig::new("strict-loader").with_sandbox(SandboxLevel::Strict),
            fs.clone(),
        )
        .unwrap();
    assert_eq!(
        strict.eval("return io == nil and package == nil and require == nil").unwrap(),
        ScriptValue::Bool(true)
    );
    assert_eq!(
        strict.eval("return dofile == nil and loadfile == nil").unwrap(),
        ScriptValue::Bool(true)
    );
    assert_eq!(eval_str(&strict, "return tostring(db == nil)"), "true");
    assert!(strict.load_script_namespace("db").is_err());

    // Standard: VFS-only io/package/require, no real `os.execute`.
    let standard = standard_host(&fs);
    assert_eq!(
        standard
            .eval("return io ~= nil and package ~= nil and require ~= nil and dofile ~= nil")
            .unwrap(),
        ScriptValue::Bool(true)
    );
    assert_eq!(
        standard.eval("return os.execute == nil and os.remove == nil").unwrap(),
        ScriptValue::Bool(true)
    );
    assert_eq!(eval_str(&standard, "return require('mod').tag"), "vfs");

    // Trusted: the stdlib io/package stay, the VFS searcher is added.
    let trusted = LuaEngine::new()
        .spawn_host_with_fs(
            VmConfig::new("trusted-loader").with_sandbox(SandboxLevel::Trusted),
            fs.clone(),
        )
        .unwrap();
    assert_eq!(
        trusted.eval("return io ~= nil and os.execute ~= nil").unwrap(),
        ScriptValue::Bool(true)
    );
    assert_eq!(eval_str(&trusted, "return require('mod').tag"), "vfs");
    assert_eq!(eval_str(&trusted, "return tostring(db.answer)"), "42");
}

#[test]
fn a_vm_without_a_file_system_keeps_the_old_sandbox() {
    let host = LuaEngine::new()
        .spawn_vm(VmConfig::new("plain").with_sandbox(SandboxLevel::Standard))
        .unwrap();
    assert_eq!(host.eval("return io == nil and package == nil").unwrap(), ScriptValue::Bool(true));
    assert_eq!(
        host.eval("return dofile == nil and loadfile == nil").unwrap(),
        ScriptValue::Bool(true)
    );
}

fn standard_host_with(fs: Arc<dyn ScriptFs>) -> Arc<LuaHost> {
    LuaEngine::new()
        .spawn_host_with_fs(
            VmConfig::new("loader").with_sandbox(SandboxLevel::Standard),
            fs,
        )
        .expect("spawn loader VM")
}

const G_SOURCE: &str = r#"
_G.loads = (_G.loads or 0) + 1
VERSION = "fixture-1"
function printf(fmt, ...) return string.format(fmt, ...) end
function ping(v) return utils.greet(v) .. "/" .. db.kind end
"#;

const UTILS_SOURCE: &str = r#"
_G.loads = (_G.loads or 0) + 1
value = 5
function greet(v) return "hi " .. tostring(v) end
function helper(n) return n * 2 end
function utils_initialize() _G.inits = (_G.inits or 0) + 1 end
"#;

const DB_SOURCE: &str = r#"
_G.loads = (_G.loads or 0) + 1
kind = "store"
function db_initialize() _G.inits = (_G.inits or 0) + 1 end
"#;

const KIT_SOURCE: &str = r#"
_G.loads = (_G.loads or 0) + 1
_G.kit_runs = (_G.kit_runs or 0) + 1
return { tag = "kit", id = 9 }
"#;

/// Same scripts in the flat layout (`<name>.script`, no manifest) and in the
/// migrated GW layout (`<name>/main.lua` + `scripts/gwe_layout.txt`): every
/// probe (globals of `_g`, lazy `utils`/`db` namespaces, `<name>_initialize`,
/// callbacks crossing scripts, the nested `gw_ui.kit` library and execution
/// counters) must answer identically.
fn run_parity_sequence(host: &Arc<LuaHost>) -> Vec<String> {
    host.load_script_global("_g").expect("load _g");
    let probes = [
        "return VERSION .. ':' .. tostring(loads)",
        "return utils.greet('a') .. '/' .. tostring(utils.value)",
        "return tostring(utils.helper(3))",
        "return tostring(db.kind)",
        "return tostring(inits)",
        "return ping('p')",
        "return tostring(loads)",
        "return require('gw_ui.kit').tag .. '/' .. tostring(loads)",
        "return require('scripts.gw_ui.kit').id .. '/' .. tostring(kit_runs)",
        "return tostring(inits) .. '/' .. tostring(loads)",
        "return type(printf('x %d', 2)) .. '/' .. printf('%s', 'z')",
        "return tostring(rawget(_G, 'greet') == nil and rawget(_G, 'value') == nil)",
    ];
    let out: Vec<String> = probes
        .iter()
        .map(|probe| eval_str(host, probe))
        .collect();
    assert!(
        host.script_errors().unwrap().is_empty(),
        "loader diagnostics: {:?}",
        host.script_errors().unwrap()
    );
    out
}

#[test]
fn migrated_layout_with_manifest_matches_the_flat_layout() {
    let flat = Arc::new(MemoryFs::new());
    flat.insert_str("scripts/_g.script", G_SOURCE)
        .insert_str("scripts/utils.script", UTILS_SOURCE)
        .insert_str("scripts/db.script", DB_SOURCE)
        .insert_str("scripts/gw_ui/kit.script", KIT_SOURCE);
    let flat_host = standard_host(&flat);
    let flat_out = run_parity_sequence(&flat_host);

    let migrated = Arc::new(MemoryFs::new());
    migrated
        .insert_str("scripts/_g/main.lua", G_SOURCE)
        .insert_str("scripts/utils/main.lua", UTILS_SOURCE)
        .insert_str("scripts/db/main.lua", DB_SOURCE)
        .insert_str("scripts/gw_ui/kit/main.lua", KIT_SOURCE)
        .insert_str(
            "scripts/gwe_layout.txt",
            "# migrated fixture\nglobal _g\nnamespace utils\nnamespace db\nnamespace gw_ui/kit\n",
        );
    let migrated_host = standard_host(&migrated);
    let migrated_out = run_parity_sequence(&migrated_host);

    assert_eq!(flat_out, migrated_out, "flat and migrated layouts diverged");
    assert_eq!(
        migrated_out,
        vec![
            "fixture-1:1",
            "hi a/5",
            "6",
            "store",
            "2",
            "hi p/store",
            "3",
            "kit/4",
            "9/2",
            "2/5",
            "string/z",
            "true",
        ]
    );
}

#[test]
fn manifest_absent_keeps_main_lua_a_gwe_module() {
    let fs = Arc::new(MemoryFs::new());
    fs.insert_str(
        "scripts/gwe_mod/main.lua",
        "_G.gwe_mod_runs = (_G.gwe_mod_runs or 0) + 1\nreturn { tag = 'module' }",
    );
    let host = standard_host(&fs);

    // A `<name>/main.lua` without a manifest entry is not a lazy namespace ...
    assert_eq!(eval_str(&host, "return tostring(gwe_mod == nil)"), "true");
    let error = host.load_script_namespace("gwe_mod").unwrap_err();
    assert!(error.to_string().contains("not found"), "{error}");
    assert!(
        host.script_errors().unwrap().is_empty(),
        "unlisted main.lua is not a diagnostic: {:?}",
        host.script_errors().unwrap()
    );

    // ... only an ordinary GWE module loaded explicitly (`require`).
    assert_eq!(eval_str(&host, "return require('gwe_mod').tag"), "module");
    assert_eq!(eval_str(&host, "return tostring(gwe_mod_runs)"), "1");
    // `require` never publishes the export table as a global.
    assert_eq!(eval_str(&host, "return tostring(gwe_mod == nil)"), "true");
}

#[test]
fn removed_module_is_not_resurrected_by_a_global_read() {
    let mut memory = MemoryFs::new();
    memory.set_writable_prefix("");
    memory.insert_str("scripts/ghost/main.lua", "return { tag = 'ghost' }");
    let fs = Arc::new(memory);
    let host = standard_host(&fs);

    host.load_module("ghost", "return { tag = 'ghost' }")
        .expect("load GWE module");
    assert_eq!(eval_str(&host, "return ghost.tag"), "ghost");
    host.unload_module("ghost").expect("unload GWE module");
    // The module file (`scripts/ghost/main.lua`) is still in the VFS, but it
    // is not listed in a layout manifest: reading the freed global must not
    // reload it as an X-Ray namespace.
    assert_eq!(eval_str(&host, "return tostring(ghost == nil)"), "true");
    assert!(host.script_errors().unwrap().is_empty());

    // Removing the file and invalidating the cache keeps it gone.
    fs.remove("scripts/ghost/main.lua").expect("remove module file");
    host.invalidate_script_cache().expect("invalidate loader cache");
    assert_eq!(eval_str(&host, "return tostring(ghost == nil)"), "true");
    assert!(host.script_errors().unwrap().is_empty());
}

#[test]
fn manifest_classifies_global_and_namespace_entries() {
    let fs = Arc::new(MemoryFs::new());
    fs.insert_str(
        "scripts/gwe_layout.txt",
        "# fixture\nglobal _g\nnamespace utils\nnamespace data\n",
    )
    .insert_str(
        "scripts/_g/main.lua",
        "VERSION = 'migrated'\nfunction printf(fmt, ...) return string.format(fmt, ...) end",
    )
    .insert_str(
        "scripts/utils/main.lua",
        "value = 7\nfunction utils_initialize() _G.inits = (_G.inits or 0) + 1 end\n\
         function twice(n) return n * 2 end",
    )
    .insert_str("scripts/data/main.lua", "return { keys = 3 }");
    let host = standard_host(&fs);

    // `global _g` runs straight into `_G`, not into a namespace table.
    host.load_script_global("_g").expect("load global _g");
    assert_eq!(eval_str(&host, "return VERSION"), "migrated");
    assert_eq!(eval_str(&host, "return printf('%s', 'ok')"), "ok");
    let error = host.load_script_namespace("_g").unwrap_err();
    assert!(error.to_string().contains("classified as global"), "{error}");

    // `namespace utils` loads lazily like a flat `.script`: fresh table with
    // `__index = _G`, published as the global, `<name>_initialize` once.
    assert_eq!(eval_str(&host, "return tostring(utils.value)"), "7");
    assert_eq!(eval_str(&host, "return tostring(inits)"), "1");
    assert_eq!(eval_str(&host, "return tostring(utils.twice(4))"), "8");
    assert_eq!(eval_str(&host, "return tostring(rawget(_G, 'twice') == nil)"), "true");
    let error = host.load_script_global("utils").unwrap_err();
    assert!(error.to_string().contains("classified as namespace"), "{error}");

    // `require` of a marked name answers its namespace table; aliases
    // (`scripts.utils`) resolve to the same key and the chunk still ran once.
    assert_eq!(
        eval_str(
            &host,
            "local a = require('utils') local b = require('scripts.utils') \
             return tostring(a == b and a == utils and a.value == 7)"
        ),
        "true"
    );
    assert_eq!(eval_str(&host, "return tostring(inits)"), "1");

    // A marked script that returns a table keeps it as the `require` result
    // (GW data modules: `require("scripts.gw_keybinding_data").keys`); the
    // namespace table is still created, published and initialized.
    assert_eq!(eval_str(&host, "return tostring(require('data').keys)"), "3");
    assert_eq!(
        eval_str(&host, "return tostring(type(data) == 'table' and data.keys == nil)"),
        "true"
    );
    // `require("_g")` answers the globals table the global script ran in.
    assert_eq!(eval_str(&host, "return tostring(require('_g') == _G)"), "true");
    assert!(host.script_errors().unwrap().is_empty());
}

#[test]
fn manifest_problems_and_read_errors_are_reported() {
    let fs = Arc::new(MemoryFs::new());
    fs.insert_str(
        "scripts/gwe_layout.txt",
        "global _g\nmodule legacy\nnamespace utils\nnamespace\nnamespace utils\n",
    )
    .insert_str("scripts/utils/main.lua", "value = 3");
    let host = standard_host(&fs);
    assert_eq!(eval_str(&host, "return tostring(utils.value)"), "3");
    let errors = host.script_errors().unwrap();
    assert!(
        errors.iter().any(|e| e.contains("unknown kind 'module'")),
        "errors: {errors:?}"
    );
    assert!(
        errors.iter().any(|e| e.contains("missing script name")),
        "errors: {errors:?}"
    );
    assert!(
        errors.iter().any(|e| e.contains("duplicate entry for 'utils'")),
        "errors: {errors:?}"
    );

    // A manifest that exists but cannot be read is a diagnostic, not a
    // silent fallback, and the flat layout keeps working.
    struct BrokenManifestFs {
        inner: MemoryFs,
    }
    impl ScriptFs for BrokenManifestFs {
        fn read(&self, path: &str) -> FsResult<Vec<u8>> {
            if path == "scripts/gwe_layout.txt" {
                return Err("disk error".to_owned());
            }
            self.inner.read(path)
        }
        fn exists(&self, path: &str) -> bool {
            path == "scripts/gwe_layout.txt" || self.inner.exists(path)
        }
        fn write(&self, path: &str, data: &[u8]) -> FsResult<()> {
            self.inner.write(path, data)
        }
        fn list_dir(&self, path: &str) -> FsResult<Vec<String>> {
            self.inner.list_dir(path)
        }
    }
    let inner = MemoryFs::new();
    inner.insert_str("scripts/db.script", "kind = 'flat'");
    let host = standard_host_with(Arc::new(BrokenManifestFs { inner }));
    assert_eq!(eval_str(&host, "return tostring(db.kind)"), "flat");
    let errors = host.script_errors().unwrap();
    assert!(
        errors
            .iter()
            .any(|e| e.contains("gwe_layout.txt") && e.contains("disk error")),
        "errors: {errors:?}"
    );
}

#[test]
fn invalidating_the_cache_rechecks_the_script_layers() {
    let fs = Arc::new(MemoryFs::new());
    let host = standard_host(&fs);

    // Negative cache: a missing flat script is remembered as missing ...
    assert_eq!(eval_str(&host, "return tostring(later == nil)"), "true");
    fs.insert_str("scripts/later.script", "value = 11");
    assert_eq!(eval_str(&host, "return tostring(later == nil)"), "true");
    // ... until the cache is invalidated after the layer changed.
    host.invalidate_script_cache().expect("invalidate");
    assert_eq!(eval_str(&host, "return tostring(later.value)"), "11");

    // The parsed layout manifest is cached too: `<name>/main.lua` stays a GWE
    // module until the manifest lists it and the cache is invalidated.
    fs.insert_str("scripts/mig/main.lua", "value = 22");
    assert_eq!(eval_str(&host, "return tostring(mig == nil)"), "true");
    fs.insert_str("scripts/gwe_layout.txt", "namespace mig\n");
    assert_eq!(eval_str(&host, "return tostring(mig == nil)"), "true");
    host.invalidate_script_cache().expect("invalidate");
    assert_eq!(eval_str(&host, "return tostring(mig.value)"), "22");
    assert!(host.script_errors().unwrap().is_empty());
}

#[test]
fn trusted_sandbox_require_honours_the_layout_manifest() {
    let fs = Arc::new(MemoryFs::new());
    fs.insert_str("scripts/gwe_layout.txt", "namespace utils\n")
        .insert_str("scripts/utils/main.lua", "value = 9");
    let host = LuaEngine::new()
        .spawn_host_with_fs(
            VmConfig::new("trusted-layout").with_sandbox(SandboxLevel::Trusted),
            fs,
        )
        .expect("spawn trusted VM");
    assert_eq!(
        eval_str(&host, "return tostring(require('utils').value)"),
        "9"
    );
    assert_eq!(
        eval_str(&host, "return tostring(require('utils') == utils)"),
        "true"
    );
    assert_eq!(eval_str(&host, "return tostring(utils.value)"), "9");
}