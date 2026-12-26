//! X-Ray-compatible script loader tests: VFS namespaces, `require`,
//! `package`, `dofile` / `loadfile`, `io` and the sandbox levels.

use std::sync::Arc;

use gwe_script::{SandboxLevel, ScriptEngine, ScriptHost, ScriptValue, VmConfig};
use gwe_script_lua::{LuaEngine, LuaHost, MemoryFs};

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