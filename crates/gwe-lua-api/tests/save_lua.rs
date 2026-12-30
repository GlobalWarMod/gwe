//! Integration tests for the Lua `gwe.save.*` layer (plan 44, stage 44C) over
//! a real LuaJIT VM (`LuaApi`): writer/reader primitives, binary strings, the
//! pure-table codec (deterministic bytes cross-checked against
//! `gwe_save::value`), cycles/shared refs, unsupported types, limits, hook
//! pcall isolation, module ownership/reload/unload, `gwe.save.write/read`,
//! slot/is_loading state and the container/slot roundtrip with
//! `gwe_save::SaveFile` + `SlotManager`.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use gwe_lua_api::{LuaApi, LuaApiConfig, LuaSave};
use gwe_save::lua::{LuaBlock, LuaSection};
use gwe_save::{Key, Limits, SaveFile, SaveMetadata, Section, SlotManager, TableGraph, Value};

static SEQ: AtomicU64 = AtomicU64::new(0);

struct TempRoot {
    root: PathBuf,
}

impl TempRoot {
    fn new(tag: &str) -> Self {
        let id = SEQ.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "gwe-lua-save-{tag}-{}-{id}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("gamedata").join("scripts")).expect("mkdir");
        Self { root }
    }

    fn open(&self) -> LuaApi {
        LuaApi::open(&self.root, LuaApiConfig::new()).expect("open LuaApi")
    }

    fn write_mod(&self, name: &str, source: &str) {
        let dir = self.root.join("gamedata").join("scripts").join(name);
        std::fs::create_dir_all(&dir).expect("mkdir mod");
        std::fs::write(dir.join("main.lua"), source).expect("write mod");
    }

    fn root(&self) -> &Path {
        &self.root
    }
}

impl Drop for TempRoot {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn eval_str(api: &LuaApi, source: &str) -> String {
    api.eval(source)
        .unwrap_or_else(|error| panic!("eval `{source}`: {error}"))
        .as_str()
        .unwrap_or_else(|| panic!("eval `{source}` did not return a string"))
        .to_owned()
}

fn eval_i64(api: &LuaApi, source: &str) -> i64 {
    api.eval(source)
        .unwrap_or_else(|error| panic!("eval `{source}`: {error}"))
        .as_i64()
        .unwrap_or_else(|| panic!("eval `{source}` did not return an integer"))
}

fn hex_lua_string(expr: &str) -> String {
    format!(
        r#"(function()
            local s = {expr}
            if type(s) ~= "string" then return "not-a-string:" .. type(s) end
            return (string.gsub(s, ".", function(c) return string.format("%02x", string.byte(c)) end))
        end)()"#
    )
}

fn save(api: &LuaApi) -> &LuaSave {
    api.save()
}

#[test]
fn primitives_and_binary_strings_roundtrip() {
    let temp = TempRoot::new("primitives");
    temp.write_mod(
        "save_mod",
        r##"
local mod = {}

gwe.save.on_save(function(w)
    w:u8(250)
    w:i8(-100)
    w:u16(65000)
    w:i16(-30000)
    w:u32(4000000000)
    w:i32(-2000000000)
    w:u64("18446744073709551615")
    w:i64("-9223372036854775808")
    w:f32(-1.5)
    w:f64(3.141592653589793)
    w:bool(true)
    w:bool(false)
    w:string("привет\0мир")
    w:bytes("\0\1\255\254binary\0")
    w:vec2(1.25, -2.5)
    w:vec3(1.0, 2.0, 3.0)
    _G.save_written_len = w:len()
    local raw = w:raw()
    _G.save_raw_matches = (raw == w:raw()) and (#raw == w:len())
end)

gwe.save.on_load(function(r)
    local slot = gwe.save.slot()
    local loading = gwe.save.is_loading()
    local u8 = r:u8()
    local i8 = r:i8()
    local u16 = r:u16()
    local i16 = r:i16()
    local u32 = r:u32()
    local i32 = r:i32()
    local u64s = r:u64str()
    local i64s = r:i64str()
    local f32 = r:f32()
    local f64 = r:f64()
    local bt = r:bool()
    local bf = r:bool()
    local text = r:string()
    local blob = r:bytes()
    local x2, y2 = r:vec2()
    local x3, y3, z3 = r:vec3()
    local tail = r:eof()
    local remaining = r:remaining()
    _G.loaded = table.concat({
        tostring(u8), tostring(i8), tostring(u16), tostring(i16),
        tostring(u32), tostring(i32), u64s, i64s,
        string.format("%.0f", tonumber(u64s)), string.format("%.0f", tonumber(i64s)),
        tostring(f32), string.format("%.17g", f64), tostring(bt), tostring(bf),
        text, (string.gsub(blob, ".", function(c) return string.format("%02x", string.byte(c)) end)),
        tostring(x2), tostring(y2), tostring(x3), tostring(y3), tostring(z3),
        tostring(tail), tostring(remaining), tostring(loading), tostring(slot),
    }, "|")
end)

return mod
"##,
    );
    let api = temp.open();
    api.load_module_vfs("save_mod", "scripts/save_mod/main.lua")
        .expect("load module");
    assert_eq!(save(&api).hook_counts().unwrap(), (1, 1));
    let slot_value = eval_str(&api, "return tostring(gwe.save.slot())");
    assert_eq!(slot_value, "nil", "no slot set yet");
    assert_eq!(eval_i64(&api, "return gwe.save.is_loading() and 1 or 0"), 0);

    save(&api).set_slot(Some("quick"));
    assert_eq!(save(&api).slot().as_deref(), Some("quick"));
    let collected = save(&api).collect_save_sections().expect("collect");
    assert_eq!(collected.hooks_called, 1);
    assert!(collected.failures.is_empty(), "{:?}", collected.failures);
    assert_eq!(collected.section.hooks.len(), 1);
    assert_eq!(collected.section.hooks[0].name, "save_mod");
    assert!(collected.section.raw.is_empty());
    let data = collected.section.hooks[0].data.clone();
    assert_eq!(
        eval_i64(&api, "return save_raw_matches and 1 or 0"),
        1,
        "w:raw() must equal the written bytes"
    );
    assert_eq!(
        eval_i64(&api, "return save_written_len"),
        data.len() as i64
    );

    // Check the wire bytes of the first fields with the Rust codec.
    let mut expected = gwe_save::Writer::new();
    expected.u8(250);
    expected.i8(-100);
    expected.u16(65000);
    expected.i16(-30000);
    expected.u32(4_000_000_000);
    expected.i32(-2_000_000_000);
    expected.u64(u64::MAX);
    expected.i64(i64::MIN);
    expected.f32(-1.5);
    expected.f64(3.141592653589793);
    expected.bool(true);
    expected.bool(false);
    expected.str("привет\0мир");
    expected.bytes(b"\0\x01\xFF\xFEbinary\0");
    expected.vec2(1.25, -2.5);
    expected.vec3(1.0, 2.0, 3.0);
    assert_eq!(data, expected.as_slice());

    // Store through the container + slot manager and load it back.
    let limits = Limits::default();
    let mut metadata = SaveMetadata {
        slot: String::new(),
        display_name: "Примитивы".to_owned(),
        level: "factory".to_owned(),
        fingerprint: [3u8; 16],
        tick: 42,
        game_time_ms: 1000,
        hours: 0.5,
        saved_at_ms: 1_766_000_000_000,
        engine_version: "gwe test".to_owned(),
    };
    metadata.slot.clear();
    let mut file = SaveFile::new(metadata);
    let lua_section = collected.to_section(&limits).expect("Lua section");
    assert_eq!(lua_section.name, "Lua");
    file.set_section(lua_section).unwrap();
    file.set_section(Section::new("World/Sim", 1, vec![1, 2, 3]))
        .unwrap();
    let slots = SlotManager::new(temp.root().join("appdata").join("saves"));
    let info = slots.save("quick", &file).expect("save slot");
    assert_eq!(info.metadata.as_ref().unwrap().slot, "quick");
    let loaded_file = slots.load("quick").expect("load slot");
    let loaded_section = LuaSection::from_section(
        loaded_file.section("Lua").expect("Lua section"),
        &limits,
    )
    .expect("decode Lua section");
    assert_eq!(loaded_section, collected.section);

    // Fresh VM state: drop `_G.loaded`, run the on_load hooks.
    api.eval("_G.loaded = nil").unwrap();
    let report = save(&api).invoke_load_hooks(&loaded_section).expect("load hooks");
    assert_eq!(report.hooks_called, 1);
    assert!(report.failures.is_empty(), "{:?}", report.failures);
    assert!(report.missing_blocks.is_empty(), "{:?}", report.missing_blocks);
    assert!(report.unconsumed.is_empty(), "{:?}", report.unconsumed);
    assert!(report.orphan_blocks.is_empty(), "{:?}", report.orphan_blocks);
    assert!(!save(&api).is_loading(), "is_loading must be false after load");
    assert_eq!(
        eval_str(&api, "return _G.loaded"),
        "250|-100|65000|-30000|4000000000|-2000000000|\
         18446744073709551615|-9223372036854775808|\
         18446744073709551616|-9223372036854775808|\
         -1.5|3.1415926535897931|true|false|\
         привет\0мир|0001fffe62696e61727900|\
         1.25|-2.5|1|2|3|true|0|true|quick"
    );
}

#[test]
fn table_codec_matches_rust_value_format_and_roundtrips() {
    let temp = TempRoot::new("tables");
    temp.write_mod(
        "table_mod",
        r#"
local mod = {}

gwe.save.on_save(function(w)
    local t = {
        [1] = { 10, 20 },
        [2] = "two",
        a = 1,
        nested = { x = -0.25, y = true },
        [true] = 1.5,
    }
    w:table(t)
    _G.table_len = w:len()
end)

gwe.save.on_load(function(r)
    local t = r:table()
    _G.table_loaded = table.concat({
        t[1][1], t[1][2], t[2], t.a, t.nested.x, tostring(t.nested.y),
        tostring(t[true]), tostring(r:eof()),
    }, "|")
end)

return mod
"#,
    );
    let api = temp.open();
    api.load_module_vfs("table_mod", "scripts/table_mod/main.lua")
        .expect("load module");
    let collected = save(&api).collect_save_sections().expect("collect");
    assert_eq!(collected.hooks_called, 1, "{:?}", collected.failures);
    assert!(collected.failures.is_empty(), "{:?}", collected.failures);
    let data = collected.section.hooks[0].data.clone();

    // The same table built as a Rust TableGraph must encode byte-for-byte
    // identically (tags, key order, number discriminant).
    let mut graph = TableGraph::new();
    let array = graph.add_table(vec![
        (Key::int(1), Value::Int(10)),
        (Key::int(2), Value::Int(20)),
    ]);
    let nested = graph.add_table(vec![
        (Key::Str("x".into()), Value::Float(-0.25)),
        (Key::Str("y".into()), Value::Bool(true)),
    ]);
    let root = graph.add_table(vec![
        (Key::int(1), Value::Table(array)),
        (Key::int(2), Value::Str("two".into())),
        (Key::Str("a".into()), Value::Int(1)),
        (Key::Str("nested".into()), Value::Table(nested)),
        (Key::Bool(true), Value::Float(1.5)),
    ]);
    let limits = Limits::default();
    let rust_bytes = graph.encode_table(root, &limits).unwrap();
    assert_eq!(data, rust_bytes, "Lua and Rust table encoders must agree");
    assert_eq!(eval_i64(&api, "return table_len"), data.len() as i64);

    // Decode in Lua.
    let report = save(&api)
        .invoke_load_hooks(&collected.section)
        .expect("load hooks");
    assert_eq!(report.hooks_called, 1, "{:?}", report.failures);
    assert!(report.failures.is_empty(), "{:?}", report.failures);
    assert_eq!(
        eval_str(&api, "return _G.table_loaded"),
        "10|20|two|1|-0.25|true|1.5|true"
    );

    // And the Rust decoder reads the Lua-written bytes.
    let (decoded, value) = TableGraph::decode(&data, &limits).expect("decode");
    assert_eq!(value, Value::Table(0));
    assert_eq!(
        decoded.table(0).unwrap().get(&Key::Str("a".into())),
        Some(&Value::Int(1))
    );
}

#[test]
fn table_cycles_shared_refs_and_table_options() {
    let temp = TempRoot::new("cycles");
    let api = temp.open();
    // Cycles allowed by default: written as REFs and restored as the same table.
    api.eval(
        r#"
gwe.save.on_save(function(w)
    local t = { name = "root" }
    t.self = t
    t.child = { back = t }
    w:table(t)
end)
gwe.save.on_load(function(r)
    local t = r:table()
    _G.cycle_ok = (t.self == t) and (t.child.back == t) and (t.name == "root")
end)
"#,
    )
    .unwrap();
    let collected = save(&api).collect_save_sections().unwrap();
    assert!(collected.failures.is_empty(), "{:?}", collected.failures);
    let data = &collected.section.hooks[0].data;
    // root (TABLE), "name" (STRING), "self" (REF 0), "child" (TABLE with "back" REF 0).
    assert!(data.windows(5).any(|w| w[0] == 0x07 && w[1..5] == 0u32.to_le_bytes()));
    let report = save(&api).invoke_load_hooks(&collected.section).unwrap();
    assert_eq!(report.hooks_called, 1, "{:?}", report.failures);
    assert_eq!(eval_i64(&api, "return cycle_ok and 1 or 0"), 1);

    // Shared references work even with cycles disabled.
    let temp = TempRoot::new("shared");
    let api = temp.open();
    api.eval(
        r#"
gwe.save.on_save(function(w)
    local shared = { value = 7 }
    local root = { a = shared, b = shared }
    w:table(root, { cycles = false })
end)
gwe.save.on_load(function(r)
    local t = r:table()
    _G.shared_ok = (t.a == t.b) and (t.a.value == 7)
end)
"#,
    )
    .unwrap();
    let collected = save(&api).collect_save_sections().unwrap();
    assert!(collected.failures.is_empty(), "{:?}", collected.failures);
    let report = save(&api).invoke_load_hooks(&collected.section).unwrap();
    assert_eq!(report.hooks_called, 1, "{:?}", report.failures);
    assert_eq!(eval_i64(&api, "return shared_ok and 1 or 0"), 1);

    // Cycles rejected when disabled: clear error, hook fails cleanly.
    let temp = TempRoot::new("no_cycles");
    let api = temp.open();
    api.eval(
        r#"
gwe.save.on_save(function(w)
    local t = { name = "loop" }
    t.self = t
    w:table(t, { cycles = false })
end)
"#,
    )
    .unwrap();
    let collected = save(&api).collect_save_sections().unwrap();
    assert_eq!(collected.hooks_called, 0);
    assert_eq!(collected.failures.len(), 1);
    assert_eq!(collected.failures[0].hook, "global");
    assert!(
        collected.failures[0].error.contains("cycle detected"),
        "{}",
        collected.failures[0].error
    );
    assert!(collected.section.hooks.is_empty(), "failed hook stores nothing");

    // The global `allow_cycles = false` limit rejects cycles too (and is
    // honoured by the Rust encoder/decoder as well).
    let temp = TempRoot::new("no_cycles_limit");
    let api = temp.open();
    let mut limits = Limits::default();
    limits.allow_cycles = false;
    save(&api).set_limits(limits);
    api.eval(
        r#"
gwe.save.on_save(function(w)
    local t = { }
    t.self = t
    w:table(t)
end)
"#,
    )
    .unwrap();
    let collected = save(&api).collect_save_sections().unwrap();
    assert_eq!(collected.failures.len(), 1);
    assert!(
        collected.failures[0].error.contains("cycle detected"),
        "{}",
        collected.failures[0].error
    );
}

#[test]
fn unsupported_types_and_over_limit_errors_are_clear() {
    fn single_hook_error(temp: &TempRoot, limits: Limits, hook: &str) -> String {
        let api = temp.open();
        save(&api).set_limits(limits);
        api.eval(hook).expect("eval hook");
        let collected = save(&api).collect_save_sections().expect("collect");
        assert_eq!(collected.hooks_called, 0, "hook must fail: {hook}");
        assert_eq!(collected.failures.len(), 1, "{:?}", collected.failures);
        collected.failures[0].error.clone()
    }

    // Function value.
    let temp = TempRoot::new("fn");
    let err = single_hook_error(
        &temp,
        Limits::default(),
        r#"gwe.save.on_save(function(w) w:table({ cb = function() end }) end)"#,
    );
    assert!(err.contains("cannot serialize function"), "{err}");
    assert!(err.contains("$.cb"), "{err}");

    // Userdata value (`Vector`).
    let temp = TempRoot::new("userdata");
    let err = single_hook_error(
        &temp,
        Limits::default(),
        r#"gwe.save.on_save(function(w) w:table({ pos = gwe.vector(1, 2, 3) }) end)"#,
    );
    assert!(err.contains("cannot serialize userdata"), "{err}");

    // Thread value.
    let temp = TempRoot::new("thread");
    let err = single_hook_error(
        &temp,
        Limits::default(),
        r#"gwe.save.on_save(function(w) w:table({ co = coroutine.create(function() end) }) end)"#,
    );
    assert!(err.contains("cannot serialize thread"), "{err}");

    // Table used as a key.
    let temp = TempRoot::new("table_key");
    let err = single_hook_error(
        &temp,
        Limits::default(),
        r#"gwe.save.on_save(function(w) w:table({ [{}] = 1 }) end)"#,
    );
    assert!(err.contains("cannot serialize table key of type table"), "{err}");

    // Non-table to w:table.
    let temp = TempRoot::new("not_table");
    let err = single_hook_error(
        &temp,
        Limits::default(),
        r#"gwe.save.on_save(function(w) w:table(5) end)"#,
    );
    assert!(err.contains("expected a table, got number"), "{err}");

    // Depth limit.
    let temp = TempRoot::new("depth");
    let mut limits = Limits::default();
    limits.max_table_depth = 2;
    let err = single_hook_error(
        &temp,
        limits,
        r#"gwe.save.on_save(function(w) w:table({ a = { b = { c = { d = 1 } } } }) end)"#,
    );
    assert!(err.contains("nesting depth limit 2"), "{err}");

    // Entry limit.
    let temp = TempRoot::new("entries");
    let mut limits = Limits::default();
    limits.max_table_entries = 4;
    let err = single_hook_error(
        &temp,
        limits,
        r#"gwe.save.on_save(function(w) local t = {}; for i = 1, 10 do t[i] = i end; w:table(t) end)"#,
    );
    assert!(err.contains("entry limit 4"), "{err}");

    // Table count limit.
    let temp = TempRoot::new("tables");
    let mut limits = Limits::default();
    limits.max_tables = 1;
    let err = single_hook_error(
        &temp,
        limits,
        r#"gwe.save.on_save(function(w) w:table({ inner = { 1 } }) end)"#,
    );
    assert!(err.contains("table count limit 1"), "{err}");

    // Block size limit.
    let temp = TempRoot::new("blocksize");
    let mut limits = Limits::default();
    limits.max_block_bytes = 8;
    let err = single_hook_error(
        &temp,
        limits,
        r#"gwe.save.on_save(function(w) w:u32(1); w:u32(2); w:u32(3) end)"#,
    );
    assert!(err.contains("block size limit 8 bytes exceeded"), "{err}");

    // String limit.
    let temp = TempRoot::new("string");
    let mut limits = Limits::default();
    limits.max_string_bytes = 4;
    let err = single_hook_error(
        &temp,
        limits,
        r#"gwe.save.on_save(function(w) w:string("12345") end)"#,
    );
    assert!(err.contains("string is 5 bytes (limit 4)"), "{err}");

    // Out of range integer argument.
    let temp = TempRoot::new("range");
    let err = single_hook_error(
        &temp,
        Limits::default(),
        r#"gwe.save.on_save(function(w) w:u8(300) end)"#,
    );
    assert!(err.contains("writer:u8: value 300 out of range 0..255"), "{err}");

    // Non-integer where an integer is expected.
    let temp = TempRoot::new("fraction");
    let err = single_hook_error(
        &temp,
        Limits::default(),
        r#"gwe.save.on_save(function(w) w:u32(1.5) end)"#,
    );
    assert!(err.contains("expected an integer"), "{err}");

    // Non-UTF-8 `string` (must use `bytes` instead).
    let temp = TempRoot::new("utf8");
    let err = single_hook_error(
        &temp,
        Limits::default(),
        r#"gwe.save.on_save(function(w) w:string("\255\254") end)"#,
    );
    assert!(
        err.to_lowercase().contains("utf") || err.contains("string"),
        "expected a UTF-8 conversion error, got: {err}"
    );

    // Reader: reading past the end is a Lua error, not a panic; the other
    // on_load hook still runs.
    let temp = TempRoot::new("reader");
    let api = temp.open();
    api.eval(
        r#"
gwe.save.on_load(function(r)
    r:u64()
end)
gwe.save.on_load(function(r)
    _G.read_ok = r:u32()
end)
"#,
    )
    .unwrap();
    let mut section = LuaSection::new();
    section
        .add_hook(LuaBlock::new("global", vec![1, 2]))
        .unwrap();
    section
        .add_hook(LuaBlock::new("global#2", vec![9, 0, 0, 0]))
        .unwrap();
    let report = save(&api).invoke_load_hooks(&section).unwrap();
    assert_eq!(report.hooks_called, 1);
    assert_eq!(report.failures.len(), 1);
    assert_eq!(report.failures[0].hook, "global");
    assert!(
        report.failures[0].error.contains("truncated"),
        "{}",
        report.failures[0].error
    );
    assert_eq!(eval_i64(&api, "return read_ok"), 9);
}

#[test]
fn failed_hook_is_logged_and_other_hooks_continue() {
    let temp = TempRoot::new("pcall");
    let api = temp.open();
    api.eval(
        r#"
gwe.save.on_save(function(w)
    w:u32(1)
    gwe.save.write("raw_from_failed", function(w2) w2:u8(9) end)
    error("boom-save")
end)
gwe.save.on_save(function(w)
    w:u32(7)
end)
"#,
    )
    .unwrap();
    let collected = save(&api).collect_save_sections().unwrap();
    assert_eq!(collected.hooks_called, 1);
    assert_eq!(collected.failures.len(), 1);
    assert_eq!(collected.failures[0].hook, "global");
    assert!(
        collected.failures[0].error.contains("boom-save"),
        "{}",
        collected.failures[0].error
    );
    // The failed hook's block and raw block are both dropped.
    assert_eq!(collected.section.hooks.len(), 1);
    assert_eq!(collected.section.hooks[0].name, "global#2");
    assert_eq!(collected.section.hooks[0].data, vec![7, 0, 0, 0]);
    assert!(collected.section.raw.is_empty(), "{:?}", collected.section.raw);

    // Load side: failing hook and succeeding hook.
    api.eval(
        r#"
gwe.save.on_load(function(r)
    r:u32()
    error("boom-load")
end)
gwe.save.on_load(function(r)
    _G.got = r:u32()
end)
"#,
    )
    .unwrap();
    let mut section = collected.section.clone();
    section
        .add_hook(LuaBlock::new("global", vec![1, 0, 0, 0]))
        .unwrap();
    let report = save(&api).invoke_load_hooks(&section).unwrap();
    assert_eq!(report.failures.len(), 1);
    assert_eq!(report.failures[0].hook, "global");
    assert!(
        report.failures[0].error.contains("boom-load"),
        "{}",
        report.failures[0].error
    );
    assert_eq!(report.hooks_called, 1);
    assert_eq!(eval_i64(&api, "return _G.got"), 7);
    assert!(report.missing_blocks.is_empty(), "{:?}", report.missing_blocks);
    assert!(report.orphan_blocks.is_empty(), "{:?}", report.orphan_blocks);
}

#[test]
fn hooks_are_module_scoped_and_follow_unload_and_reload() {
    let temp = TempRoot::new("modules");
    let module_source = |tag: &str| {
        format!(
            r#"
local mod = {{}}
gwe.save.on_save(function(w)
    w:u32(2)
    w:string("{tag}")
end)
gwe.save.on_load(function(r)
    local version = r:u32()
    _G.loaded_tag = r:string()
end)
return mod
"#
        )
    };
    temp.write_mod("mod_a", &module_source("alpha"));
    temp.write_mod("mod_b", &module_source("beta"));
    // A module registering its hook from the lifecycle `on_load`, not the chunk.
    temp.write_mod(
        "mod_c",
        r#"
local mod = {}
function mod.on_load()
    gwe.save.on_load(function(r)
        _G.mod_c_loaded = true
    end)
end
return mod
"#,
    );
    let api = temp.open();
    api.load_module_vfs("mod_a", "scripts/mod_a/main.lua").unwrap();
    api.load_module_vfs("mod_b", "scripts/mod_b/main.lua").unwrap();
    api.load_module_vfs("mod_c", "scripts/mod_c/main.lua").unwrap();
    assert_eq!(save(&api).hook_counts().unwrap(), (2, 3));

    let collected = save(&api).collect_save_sections().unwrap();
    assert_eq!(collected.hooks_called, 2);
    let names: Vec<&str> = collected
        .section
        .hooks
        .iter()
        .map(|b| b.name.as_str())
        .collect();
    assert_eq!(names, vec!["mod_a", "mod_b"]);
    // First hook writes version 2 + "alpha".
    let mut expected = gwe_save::Writer::new();
    expected.u32(2);
    expected.str("alpha");
    assert_eq!(collected.section.hooks[0].data, expected.as_slice());

    // Loading gives the load hooks their blocks in order.
    let report = save(&api).invoke_load_hooks(&collected.section).unwrap();
    assert_eq!(report.hooks_called, 2, "{:?}", report.failures);
    assert_eq!(eval_str(&api, "return _G.loaded_tag"), "beta");
    // mod_c's on_load hook has no saved block: reported, not an error.
    assert_eq!(report.missing_blocks, vec!["mod_c".to_owned()]);
    assert!(report.orphan_blocks.is_empty(), "{:?}", report.orphan_blocks);

    // Unload mod_a: its hooks are dropped.
    api.unload_module("mod_a").expect("unload mod_a");
    assert_eq!(save(&api).hook_counts().unwrap(), (1, 2));
    let collected = save(&api).collect_save_sections().unwrap();
    assert_eq!(collected.section.hooks.len(), 1);
    assert_eq!(collected.section.hooks[0].name, "mod_b");

    // Hot reload mod_b with new payload: hooks replaced cleanly (no duplicates,
    // same block name).
    temp.write_mod("mod_b", &module_source("beta-v2"));
    api.reload_module_vfs("mod_b", "scripts/mod_b/main.lua")
        .expect("reload mod_b");
    assert_eq!(save(&api).hook_counts().unwrap(), (1, 2));
    let collected = save(&api).collect_save_sections().unwrap();
    assert_eq!(collected.section.hooks.len(), 1);
    assert_eq!(collected.section.hooks[0].name, "mod_b");
    let mut expected = gwe_save::Writer::new();
    expected.u32(2);
    expected.str("beta-v2");
    assert_eq!(collected.section.hooks[0].data, expected.as_slice());

    // A failed reload rolls back to the previous version (hooks unchanged).
    temp.write_mod("mod_b", "return {");
    let error = api
        .reload_module_vfs("mod_b", "scripts/mod_b/main.lua")
        .expect_err("broken source must fail");
    assert!(error.to_string().len() > 0);
    assert_eq!(save(&api).hook_counts().unwrap(), (1, 2));
    let collected = save(&api).collect_save_sections().unwrap();
    assert_eq!(collected.section.hooks.len(), 1);
    let mut expected = gwe_save::Writer::new();
    expected.u32(2);
    expected.str("beta-v2");
    assert_eq!(collected.section.hooks[0].data, expected.as_slice());

    // Orphan saved block: a block no load hook claims is reported.
    let mut section = collected.section.clone();
    section
        .add_hook(LuaBlock::new("ghost_mod", vec![1, 2, 3]))
        .unwrap();
    let report = save(&api).invoke_load_hooks(&section).unwrap();
    assert_eq!(report.orphan_blocks, vec!["ghost_mod".to_owned()]);
    assert_eq!(report.hooks_called, 1);
}

#[test]
fn write_read_raw_blocks_slot_and_loading_state() {
    let temp = TempRoot::new("raw");
    temp.write_mod(
        "raw_mod",
        r##"
local mod = {}

gwe.save.on_save(function(w)
    _G.save_seen_slot = gwe.save.slot()
    _G.save_seen_loading = gwe.save.is_loading()
    w:u32(1)
    local ok = gwe.save.write("quests", function(w2)
        w2:u32(2)
        w2:string("q1")
        w2:bytes("\0\255")
    end)
    assert(ok == true)
end)

gwe.save.on_load(function(r)
    _G.load_seen_slot = gwe.save.slot()
    _G.load_seen_loading = gwe.save.is_loading()
    local raw = gwe.save.read("quests")
    _G.raw_hex = (raw == nil) and "nil" or (string.gsub(raw, ".", function(c)
        return string.format("%02x", string.byte(c))
    end))
    _G.raw_missing = (gwe.save.read("nope") == nil)
    -- A saved hook block is readable by name too.
    local own = gwe.save.read("raw_mod")
    _G.own_hex = (own == nil) and "nil" or (string.gsub(own, ".", function(c)
        return string.format("%02x", string.byte(c))
    end))
    -- Hook data still comes from the reader.
    _G.loaded_first = r:u32()
    -- Unread bytes are legal: this hook only consumes 4 of its block's 12? no:
    -- it reads the u32 written above and leaves the rest to exercise leftover.
end)

return mod
"##,
    );
    let api = temp.open();
    api.load_module_vfs("raw_mod", "scripts/raw_mod/main.lua")
        .unwrap();
    assert_eq!(
        eval_str(&api, "return tostring(gwe.save.read('quests'))"),
        "nil",
        "read outside a load returns nil"
    );
    // write outside a save fails with a clear message.
    let outside = eval_str(
        &api,
        r#"local ok, e = pcall(function() gwe.save.write("x", function() end) end); return tostring(e)"#,
    );
    assert!(
        outside.contains("no save is in progress"),
        "unexpected: {outside}"
    );

    save(&api).set_slot(Some("auto"));
    let collected = save(&api).collect_save_sections().unwrap();
    assert_eq!(collected.hooks_called, 1, "{:?}", collected.failures);
    assert_eq!(collected.section.raw.len(), 1);
    let raw_block = &collected.section.raw[0];
    assert_eq!(raw_block.name, "quests");
    let mut expected_raw = gwe_save::Writer::new();
    expected_raw.u32(2);
    expected_raw.str("q1");
    expected_raw.bytes(&[0, 255]);
    assert_eq!(raw_block.data, expected_raw.as_slice());
    assert_eq!(eval_str(&api, "return _G.save_seen_slot"), "auto");
    assert_eq!(eval_i64(&api, "return _G.save_seen_loading and 1 or 0"), 0);
    assert_eq!(
        eval_str(&api, "return gwe.save.slot()"),
        "auto",
        "slot stays visible after collect"
    );

    // `raw_block` belongs to the raw list; `find` sees both lists.
    assert!(collected.section.hook("quests").is_none());
    assert_eq!(
        collected.section.find("quests").map(|b| b.name.as_str()),
        Some("quests")
    );

    let report = save(&api).invoke_load_hooks(&collected.section).unwrap();
    assert_eq!(report.hooks_called, 1, "{:?}", report.failures);
    assert!(report.failures.is_empty(), "{:?}", report.failures);
    assert_eq!(eval_str(&api, "return _G.load_seen_slot"), "auto");
    assert_eq!(eval_i64(&api, "return _G.load_seen_loading and 1 or 0"), 1);
    assert_eq!(
        eval_str(&api, "return _G.raw_hex"),
        "020000000200000071310200000000ff",
        "gwe.save.read returns the binary block"
    );
    assert_eq!(eval_i64(&api, "return _G.raw_missing and 1 or 0"), 1);
    // The hook block data is readable by its name ("raw_mod").
    assert_eq!(
        eval_str(&api, "return _G.own_hex"),
        "01000000"
    );
    assert_eq!(eval_i64(&api, "return _G.loaded_first"), 1);
    // The hook left 8 bytes unread (the block is 12? no: 4 bytes read of 4).
    assert!(!save(&api).is_loading(), "is_loading resets after load");

    // Clearing the slot shows nil again.
    save(&api).set_slot(None);
    assert_eq!(eval_str(&api, "return tostring(gwe.save.slot())"), "nil");
}

#[test]
fn unconsumed_bytes_are_reported_and_missing_blocks_skipped() {
    let temp = TempRoot::new("unconsumed");
    let api = temp.open();
    api.eval(
        r#"
gwe.save.on_load(function(r)
    _G.partial = r:u32()
end)
"#,
    )
    .unwrap();
    let mut section = LuaSection::new();
    let mut w = gwe_save::Writer::new();
    w.u32(5);
    w.u32(99); // never read by the hook
    section
        .add_hook(LuaBlock::new("global", w.into_vec()))
        .unwrap();
    let report = save(&api).invoke_load_hooks(&section).unwrap();
    assert_eq!(report.hooks_called, 1);
    assert_eq!(report.unconsumed.len(), 1);
    assert_eq!(report.unconsumed[0].hook, "global");
    assert_eq!(report.unconsumed[0].remaining, 4);
    assert_eq!(eval_i64(&api, "return _G.partial"), 5);

    // A load hook with no saved block is skipped and reported.
    let report = save(&api).invoke_load_hooks(&LuaSection::new()).unwrap();
    assert_eq!(report.hooks_called, 0);
    assert_eq!(report.missing_blocks, vec!["global".to_owned()]);
    assert!(report.failures.is_empty());
}

#[test]
fn hooks_can_be_registered_unregistered_from_eval_and_bad_args_rejected() {
    let temp = TempRoot::new("badargs");
    let api = temp.open();
    let err = eval_str(
        &api,
        r#"local ok, e = pcall(function() gwe.save.on_save(5) end); return tostring(e)"#,
    );
    assert!(err.contains("gwe.save.on_save: expected a function, got number"), "{err}");
    let err = eval_str(
        &api,
        r#"local ok, e = pcall(function() gwe.save.on_load("x") end); return tostring(e)"#,
    );
    assert!(err.contains("gwe.save.on_load: expected a function, got string"), "{err}");
    assert_eq!(save(&api).hook_counts().unwrap(), (0, 0));

    // Empty registry collects an empty section.
    let collected = save(&api).collect_save_sections().unwrap();
    assert_eq!(collected.hooks_called, 0);
    assert!(collected.section.is_empty());
    let report = save(&api).invoke_load_hooks(&collected.section).unwrap();
    assert_eq!(report.hooks_called, 0);
    assert!(report.missing_blocks.is_empty());

    // Dropping an unknown module is a no-op.
    assert_eq!(save(&api).drop_module("missing").unwrap(), 0);
    assert!(save(&api).begin_module_reload("missing").is_ok());
    assert_eq!(save(&api).finish_module_reload("missing", true).unwrap(), 0);
}

#[test]
fn lua_table_encode_decode_timing_sanity() {
    let temp = TempRoot::new("timing");
    let api = temp.open();
    api.eval(
        r#"
_G.big_table = {}
for i = 1, 2000 do
    _G.big_table[i] = { id = i, name = "agent-" .. i, hp = i * 0.5, alive = (i % 2 == 0) }
end
gwe.save.on_save(function(w)
    w:table(_G.big_table)
end)
gwe.save.on_load(function(r)
    _G.big_loaded = r:table()
    _G.big_loaded_ok = (#_G.big_loaded == 2000)
        and (_G.big_loaded[2000].name == "agent-2000")
        and (_G.big_loaded[2000].hp == 1000)
        and (_G.big_loaded[1].alive == false)
end)
"#,
    )
    .unwrap();
    let start = std::time::Instant::now();
    let collected = save(&api).collect_save_sections().unwrap();
    let encode = start.elapsed();
    assert_eq!(collected.hooks_called, 1, "{:?}", collected.failures);
    let size = collected.section.hooks[0].data.len();
    let start = std::time::Instant::now();
    let report = save(&api).invoke_load_hooks(&collected.section).unwrap();
    let decode = start.elapsed();
    assert_eq!(report.hooks_called, 1, "{:?}", report.failures);
    assert_eq!(eval_i64(&api, "return _G.big_loaded_ok and 1 or 0"), 1);
    println!(
        "gwe-lua-api save bench: lua table 2000 rows -> {size} bytes, encode (on_save hook) {encode:?}, decode (on_load hook) {decode:?}"
    );
    // Loose sanity bound: table serialization of 2000 records across the Lua
    // boundary stays well under a frame budget on the test machine.
    assert!(encode.as_millis() < 500, "table encode took {encode:?}");
    assert!(decode.as_millis() < 500, "table decode took {decode:?}");
}

#[test]
fn rust_driven_limits_roundtrip_and_u64_strings() {
    let temp = TempRoot::new("u64");
    let api = temp.open();
    api.eval(
        r#"
gwe.save.on_save(function(w)
    w:u64("18446744073709551615")
    w:i64("-9223372036854775808")
    w:u64(1152921504606846976) -- 2^60 as a Lua number
    w:u64("0")
end)
gwe.save.on_load(function(r)
    _G.u_max = r:u64str()
    _G.u_max_big = tonumber(_G.u_max) > 1e19
    _G.i_min = r:i64str()
    _G.i_min_negative = tonumber(_G.i_min) < 0
    _G.two60 = string.format("%.0f", r:u64())
    _G.zero = r:u64str()
    _G.done = r:eof()
    -- u64str/i64str are exact; u64/i64 return Lua numbers.
end)
"#,
    )
    .unwrap();
    let collected = save(&api).collect_save_sections().unwrap();
    assert_eq!(collected.hooks_called, 1, "{:?}", collected.failures);
    let report = save(&api).invoke_load_hooks(&collected.section).unwrap();
    assert_eq!(report.hooks_called, 1, "{:?}", report.failures);
    assert_eq!(eval_str(&api, "return _G.u_max"), "18446744073709551615");
    assert_eq!(eval_i64(&api, "return _G.u_max_big and 1 or 0"), 1);
    assert_eq!(eval_str(&api, "return _G.i_min"), "-9223372036854775808");
    assert_eq!(eval_i64(&api, "return _G.i_min_negative and 1 or 0"), 1);
    assert_eq!(eval_str(&api, "return _G.two60"), "1152921504606846976");
    assert_eq!(eval_str(&api, "return _G.zero"), "0");
    assert_eq!(eval_i64(&api, "return _G.done and 1 or 0"), 1);
    // The exact bytes are 8+8+8+8.
    assert_eq!(collected.section.hooks[0].data.len(), 32);
    let _ = hex_lua_string("x");
}

#[test]
fn strict_progress_hooks_block_cached_gameplay_calls_and_release_guard() {
    let root = TempRoot::new("strict_guard");
    let api = root.open();
    api.eval(r#"
        local add = gwe.inventory.add
        gwe.save.on_save(function(w)
            w:u32(777)
            add("bread", 1)
        end)
        gwe.save.on_load(function(r)
            assert(r:u32() == 777)
            add("bread", 1)
        end)
    "#).unwrap();
    let err = api.save().collect_save_sections_strict().unwrap_err();
    assert!(err.to_string().contains("native operation"), "{err}");
    let producer = root.open();
    producer.eval("gwe.save.on_save(function(w) w:u32(777) end)").unwrap();
    let section = producer.save().collect_save_sections_strict().unwrap().section;
    let err = api.save().invoke_load_hooks_strict(&section).unwrap_err();
    assert!(err.to_string().contains("native operation"), "{err}");
    assert!(!api.save().is_loading());
    assert_eq!(eval_i64(&api, "return gwe.inventory.count('bread')"), 0);
    api.eval("gwe.inventory.add('bread', 1)").unwrap();
    assert_eq!(eval_i64(&api, "return gwe.inventory.count('bread')"), 1);
}

#[test]
fn strict_load_requires_exact_registration_and_full_consumption() {
    let root = TempRoot::new("strict_blocks");
    let api = root.open();
    api.eval("gwe.save.on_save(function(w) w:u32(31) end)").unwrap();
    let section = api.save().collect_save_sections_strict().unwrap().section;
    assert!(api.save().invoke_load_hooks_strict(&section).is_err());
    api.eval("gwe.save.on_load(function(r) if consume then restored = r:u32() end end)").unwrap();
    assert!(api.save().invoke_load_hooks_strict(&LuaSection::new()).is_err());
    assert!(api.save().invoke_load_hooks_strict(&section).is_err());
    api.eval("consume = true").unwrap();
    assert_eq!(api.save().invoke_load_hooks_strict(&section).unwrap().hooks_called, 1);
    assert_eq!(eval_i64(&api, "return restored"), 31);
}

#[test]
fn strict_journal_reverts_aliases_cycles_and_late_install_failures() {
    let root = TempRoot::new("strict_journal");
    let api = root.open();
    api.eval(r#"
        progress = { inner = { value = 5 } }
        progress.self = progress
        local alias = progress.inner
        function check_progress()
            assert(progress.self == progress and progress.inner == alias)
            assert(alias.value == 5 and not alias.new and not unexpected)
            return 1
        end
        gwe.save.on_save(function(w) w:u32(17) end)
        gwe.save.on_save(function(w) w:u32(31) end)
        gwe.save.on_load(function(r)
            alias.value = r:u32()
            alias.new = true
            progress.inner = nil
            progress.self = nil
            unexpected = true
        end)
        gwe.save.on_load(function(r)
            if not accept then error("reject after mutation") end
            restored = r:u32()
        end)
    "#).unwrap();
    let section = api.save().collect_save_sections_strict().unwrap().section;
    assert!(api.save().invoke_load_hooks_strict(&section).is_err());
    assert_eq!(eval_i64(&api, "return check_progress()"), 1);
    api.eval("accept = true").unwrap();
    let (_, journal) = api.save().prepare_load_hooks_strict(&section).unwrap();
    let host = api.host().clone();
    std::thread::spawn(move || {
        assert!(host.eval("unexpected = true").is_err());
        assert!(host.call("gwe.save._commit_journal", &[]).is_err());
    }).join().unwrap();
    // Even the original caller cannot open a nested transaction.
    assert!(api.host().call("gwe.save._begin_journal", &[]).is_err());
    drop(journal);
    let host = api.host().clone();
    std::thread::spawn(move || host.eval("return 1").unwrap()).join().unwrap();
    assert_eq!(eval_i64(&api, "return check_progress()"), 1);
    assert_eq!(eval_i64(&api, "return restored or 0"), 0);
    api.save().invoke_load_hooks_strict(&section).unwrap();
    assert_eq!(eval_i64(&api, "return restored"), 31);
}

#[test]
fn strict_save_failure_restores_globals_even_when_dispatch_table_is_replaced() {
    let root = TempRoot::new("strict_save_rollback");
    let api = root.open();
    api.eval(r#"
        initial = 10
        gwe.save.on_save(function(w)
            initial = 25
            gwe = nil
            error("reject")
        end)
    "#).unwrap();
    assert!(api.save().collect_save_sections_strict().is_err());
    assert_eq!(eval_i64(&api, "return initial"), 10);
    assert_eq!(api.save().hook_counts().unwrap(), (1, 0));
}

#[test]
fn strict_hooks_cannot_advance_or_reseed_the_cached_vm_rng() {
    let root = TempRoot::new("strict_rng");
    let api = root.open();
    api.eval(r#"
        local draw, seed = math.random, math.randomseed
        seed(2825)
        expected = draw(1, 1000000)
        seed(2825)
        gwe.save.on_save(function(w)
            assert(not pcall(draw))
            assert(not pcall(seed, 1))
            w:u32(17)
        end)
        gwe.save.on_load(function(r)
            assert(r:u32() == 17)
            draw()
        end)
    "#).unwrap();
    let section = api.save().collect_save_sections_strict().unwrap().section;
    assert!(api.save().invoke_load_hooks_strict(&section).is_err());
    assert_eq!(eval_i64(&api, "return math.random(1, 1000000)"), eval_i64(&api, "return expected"));
}

#[test]
fn strict_rollback_restores_private_function_environment_and_binding() {
    let root = TempRoot::new("strict_function_environment");
    let api = root.open();
    api.eval(r#"
        local env = { counter = 7 }
        function private_read() return counter end
        setfenv(private_read, env)
        gwe.save.on_save(function(w)
            env.counter = 8
            setfenv(private_read, { counter = 9 })
            error("reject")
        end)
    "#).unwrap();
    assert!(api.save().collect_save_sections_strict().is_err());
    assert_eq!(eval_i64(&api, "return private_read()"), 7);
}

#[test]
fn strict_hooks_cannot_consume_suspended_threads_or_external_facts() {
    let root = TempRoot::new("strict_external_state");
    let api = root.open();
    api.eval(r#"
        local resume, clock, time, date, getenv =
            coroutine.resume, os.clock, os.time, os.date, os.getenv
        local function sequence()
            coroutine.yield(7, nil, 9)
            return 11
        end
        local co = coroutine.create(sequence)
        local next_item = coroutine.wrap(sequence)
        local function probe()
            assert(not pcall(resume, co))
            assert(not pcall(next_item))
            assert(not pcall(clock))
            assert(not pcall(time))
            assert(not pcall(date))
            assert(not pcall(getenv, "PATH"))
        end
        gwe.save.on_save(function(w)
            probe()
            w:u32(17)
        end)
        gwe.save.on_load(function(r)
            assert(r:u32() == 17)
            probe()
        end)
        function check_threads()
            local ok, a, b, c = resume(co)
            assert(ok and a == 7 and b == nil and c == 9)
            local x, y, z = next_item()
            assert(x == 7 and y == nil and z == 9)
            assert(next_item() == 11)
            assert(type(time()) == "number")
        end
    "#).unwrap();
    let section = api.save().collect_save_sections_strict().unwrap().section;
    api.save().invoke_load_hooks_strict(&section).unwrap();
    api.eval("check_threads()").unwrap();
}

#[test]
fn strict_hooks_cannot_use_cached_io_or_advance_open_files() {
    for sandbox in [gwe_script::SandboxLevel::Standard, gwe_script::SandboxLevel::Trusted] {
        let root = TempRoot::new("strict_files");
        let api = LuaApi::open(root.root(), LuaApiConfig::new().with_sandbox(sandbox)).unwrap();
        api.eval(r#"
            local open, output, write = io.open, io.output, io.stdout.write
            local initial = output()
            local probe = function() end
            if type(io.stdout) == "userdata" then
                local f = assert(io.tmpfile())
                assert(f:write("first\nsecond\n"))
                assert(f:seek("set", 0))
                local next_line = f:lines()
                probe = function()
                    assert(not pcall(next_line))
                    assert(not pcall(f.seek, f, "set", 1))
                    assert(not pcall(f.close, f))
                    assert(not pcall(f.write, f, "changed"))
                end
                function check_file()
                    assert(next_line() == "first")
                    assert(next_line() == "second")
                    assert(f:close())
                end
            else
                function check_file() end
            end
            local function attempt()
                assert(not pcall(open, "missing", "r"))
                assert(not pcall(output, io.stderr))
                assert(not pcall(write, io.stdout, ""))
                probe()
            end
            gwe.save.on_save(function(w) attempt(); w:u8(19) end)
            gwe.save.on_load(function(r) assert(r:u8() == 19); attempt() end)
            function check_defaults() assert(output() == initial) end
        "#).unwrap();
        let section = api.save().collect_save_sections_strict().unwrap().section;
        api.save().invoke_load_hooks_strict(&section).unwrap();
        api.eval("check_defaults(); check_file()").unwrap();
    }
}

#[test]
fn journal_can_roll_back_more_strings_than_the_luajit_reference_stack() {
    let root = TempRoot::new("campaign_journal");
    let api = root.open();
    api.eval(r#"
        large = {}
        for i = 1, 40000 do large["key" .. i] = "value" .. i end
        local calls = 0
        gwe.save.on_save(function(w)
            calls = calls + 1
            if calls == 1 then
                large.key40000 = nil
                error("intentional rollback")
            end
            assert(large.key40000 == "value40000")
            w:u32(1)
        end)
    "#).unwrap();
    let err = api.save().collect_save_sections_strict().unwrap_err().to_string();
    assert!(err.contains("intentional rollback"), "{err}");
    api.save().collect_save_sections_strict().unwrap();
}
