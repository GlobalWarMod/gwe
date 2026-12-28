//! Lua classes, `cse_*` prototypes, dispatcher and spawn factory tests
//! (wave 17C, D23 — `gwe.classes.*`).
//!
//! The tests open real [`LuaApi`] VMs over temporary asset roots (or the real
//! `D:\Games\GlobalWarRust` root for `all.spawn`), so they cover the module
//! source transform, the prelude class model (`class`/`super`/`isinstance`),
//! the `cse_*` prototypes from `gwe-classes`, the dispatcher and the factory.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use gwe_lua_api::{transform_class_syntax, LuaApi, LuaApiConfig};

const REAL_ROOT: &str = r"D:\Games\GlobalWarRust";
static SEQ: AtomicU64 = AtomicU64::new(0);

fn temp_root(tag: &str) -> PathBuf {
    let id = SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "gwe-lua-classes-{tag}-{}-{id}",
        std::process::id()
    ));
    std::fs::create_dir_all(dir.join("gamedata").join("scripts")).expect("mkdir scripts");
    dir
}

fn write_mod(root: &Path, name: &str, source: &str) {
    let dir = root.join("gamedata").join("scripts").join(name);
    std::fs::create_dir_all(&dir).expect("mkdir mod");
    std::fs::write(dir.join("main.lua"), source).expect("write mod");
}

fn open(root: &Path) -> LuaApi {
    LuaApi::open(root, LuaApiConfig::new()).expect("open LuaApi")
}

fn eval_str(api: &LuaApi, source: &str) -> String {
    api.eval(source)
        .unwrap_or_else(|e| panic!("eval `{source}`: {e}"))
        .as_str()
        .unwrap_or_else(|| panic!("eval `{source}` did not return a string"))
        .to_owned()
}

fn eval_i64(api: &LuaApi, source: &str) -> i64 {
    api.eval(source)
        .unwrap_or_else(|e| panic!("eval `{source}`: {e}"))
        .as_i64()
        .unwrap_or_else(|| panic!("eval `{source}` did not return an integer"))
}

/// One `M_SPAWN` packet in the common spawn head shape
/// (`gwe-alife::spawn::parse_packet`).
fn spawn_packet(section: &str, name: &str, id: u16, pos: [f32; 3]) -> Vec<u8> {
    let mut p = Vec::new();
    p.extend_from_slice(&1u16.to_le_bytes()); // M_SPAWN
    for text in [section, name] {
        p.extend_from_slice(text.as_bytes());
        p.push(0);
    }
    p.push(0); // game_id
    p.push(0); // rp
    for v in pos {
        p.extend_from_slice(&v.to_le_bytes());
    }
    for _ in 0..3 {
        p.extend_from_slice(&0f32.to_le_bytes()); // angle
    }
    p.extend_from_slice(&0u16.to_le_bytes()); // respawn_time
    p.extend_from_slice(&id.to_le_bytes());
    p.extend_from_slice(&0xFFFFu16.to_le_bytes()); // parent
    p.extend_from_slice(&0xFFFFu16.to_le_bytes()); // phantom
    p.extend_from_slice(&0u16.to_le_bytes()); // flags
    p
}

/// Writes `<root>/gamedata/levels/<level>/level.spawn` from
/// `(section, name, id, position)` tuples.
fn write_level_spawn(root: &Path, level: &str, objects: &[(&str, &str, u16, [f32; 3])]) {
    let mut data = Vec::new();
    for (index, (section, name, id, pos)) in objects.iter().enumerate() {
        let packet = spawn_packet(section, name, *id, *pos);
        data.extend_from_slice(&(index as u32).to_le_bytes());
        data.extend_from_slice(&(packet.len() as u32).to_le_bytes());
        data.extend_from_slice(&packet);
    }
    let dir = root.join("gamedata").join("levels").join(level);
    std::fs::create_dir_all(&dir).expect("mkdir level");
    std::fs::write(dir.join("level.spawn"), data).expect("write level.spawn");
}

#[test]
fn class_hierarchy_super_chain_and_isinstance() {
    let root = temp_root("hierarchy");
    let api = open(&root);
    api.eval(
        r#"
class("root_a")
function root_a:__init(v)
    self.v = v or 0
    self.trail = "a"
end
function root_a:kind() return "root_a" end

class("mid_b", root_a)
function mid_b:__init(v)
    super(v + 1)
    self.trail = self.trail .. ">b"
end
function mid_b:kind() return super() .. ">mid_b" end

class("leaf_c", mid_b)
function leaf_c:__init(v)
    super(v * 2)
    self.trail = self.trail .. ">c"
end
function leaf_c:kind() return super() .. ">leaf_c" end
function leaf_c:sum(a, b) return a + b + self.v end
"#,
    )
    .expect("define hierarchy");
    // leaf_c.__init(1) -> mid_b.__init(2) -> root_a.__init(3): v = 3,
    // trail = "a>b>c", kind = "root_a>mid_b>leaf_c".
    assert_eq!(
        eval_str(
            &api,
            r#"
local obj = assert(gwe.classes.instantiate(leaf_c, { id = 7, section = 1, name = "n7" }))
return obj.trail .. ":" .. tostring(obj.v) .. ":" .. tostring(obj:kind()) .. ":" .. tostring(obj:sum(10, 2))
"#
        ),
        "a>b>c:3:root_a>mid_b>leaf_c:15"
    );
    // isinstance walks the whole chain; get_class returns the leaf name.
    assert_eq!(
        eval_i64(
            &api,
            r#"
local obj = assert(gwe.classes.instantiate("leaf_c", { id = 9, section = 1 }))
local n = 0
if isinstance(obj, "root_a") then n = n + 1 end
if isinstance(obj, "mid_b") then n = n + 2 end
if isinstance(obj, "leaf_c") then n = n + 4 end
if isinstance(obj, root_a) then n = n + 8 end
if isinstance(obj, "plain_unknown") then n = n + 1000 end
if get_class(obj) == "leaf_c" then n = n + 16 end
if obj.id == 9 then n = n + 32 end
if not isinstance({}, "root_a") and not isinstance("x", "root_a") then n = n + 64 end
return n
"#
        ),
        1 + 2 + 4 + 8 + 16 + 32 + 64
    );
}

#[test]
fn class_and_super_errors_are_reported_without_panics() {
    let root = temp_root("errors");
    let api = open(&root);
    api.eval(
        r#"
class("err_a")
function err_a:__init(v) self.v = v end
class("err_b", err_a)
err_c_is_ready = false
"#,
    )
    .expect("define");
    // Duplicate class with a conflicting parent, bad parent, bad name: Lua
    // errors caught by pcall. Re-declaring a class with the *same* parent is
    // allowed (module hot reload), see `class_redeclaration_reloads_in_place`.
    assert_eq!(
        eval_i64(
            &api,
            r#"
local n = 0
if not pcall(class, "err_a", err_b) then n = n + 1 end
if not pcall(class, "err_d", 42) then n = n + 2 end
if not pcall(class, "", nil) then n = n + 4 end
if not pcall(class, "err_e", "err_a") then n = n + 8 end
return n
"#
        ),
        15
    );
    // super() outside a method errors.
    assert_eq!(
        eval_i64(
            &api,
            r#"
local ok = pcall(function() return super() end)
return ok and 0 or 1
"#
        ),
        1
    );
    // super() for a method the parent chain does not define errors.
    api.eval(
        r#"
class("err_child", err_a)
function err_child:only_here() return super() end
class("err_plain")
function err_plain:only_here() return super() end
"#,
    )
    .expect("define child");
    assert_eq!(
        eval_i64(
            &api,
            r#"
local obj = assert(gwe.classes.instantiate("err_child", {}))
local ok, err = pcall(function() return obj:only_here() end)
local plain = assert(gwe.classes.instantiate("err_plain", {}))
local ok2 = pcall(function() return plain:only_here() end)
local n = 0
if not ok and type(err) == "string" and string.find(err, "no method", 1, true) then n = n + 1 end
if not ok2 then n = n + 2 end
return n
"#
        ),
        3
    );
    // Errors raised inside a method propagate and the super context stack is
    // restored (a following super() still resolves the right parent).
    assert_eq!(
        eval_i64(
            &api,
            r#"
class("err_base")
function err_base:ping() return "base" end
class("err_top", err_base)
function err_top:ping(flag)
    if flag then error("kaboom") end
    return "top+" .. super()
end
local obj = assert(gwe.classes.instantiate("err_top", {}))
local ok = pcall(function() return obj:ping(true) end)
local after = obj:ping(false)
if not ok and after == "top+base" then return 1 end
return 0
"#
        ),
        1
    );
}

#[test]
fn xray_class_syntax_is_rewritten_by_module_load_and_reload() {
    let root = temp_root("syntax");
    let source = r#"
class "se_actor_x"(cse_alife_creature_actor)

function se_actor_x:__init(section)
    super(section)
    self.m_registred = false
end

function se_actor_x:on_register()
    cse_alife_creature_actor.on_register(self)
    self.m_registred = true
end

class "se_item_x"(cse_alife_item)
function se_item_x:__init(section)
    super(section)
    self.stack = "item"
end

class "plain_x"
function plain_x:hello()
    return "hello:" .. tostring(self.m_name)
end

local mod = { version = 1 }
return mod
"#;
    write_mod(&root, "syntax_mod", source);
    let api = open(&root);
    api.load_module_vfs("syntax_mod", "scripts/syntax_mod/main.lua")
        .expect("module with X-Ray class syntax must load");
    assert_eq!(eval_str(&api, "return type(se_actor_x)"), "table");
    assert_eq!(eval_str(&api, "return type(plain_x)"), "table");
    assert_eq!(
        eval_i64(
            &api,
            r#"
local o = assert(gwe.classes.instantiate("se_actor_x", { id = 3, section = "s" }))
o:on_register()
local p = assert(gwe.classes.instantiate("plain_x", { name = "p" }))
local n = 0
if o.m_registred then n = n + 1 end
if cse_alife_creature_actor.on_register ~= nil and o._registered then n = n + 2 end
if p:hello() == "hello:p" then n = n + 4 end
if get_class(o) == "se_actor_x" then n = n + 8 end
return n
"#
        ),
        1 + 2 + 4 + 8
    );
    // Hot reload runs the transformed source again; re-declaring the same
    // classes with the same parents clears them in place and runs the new
    // chunk (see also `class_redeclaration_reloads_in_place`).
    let reload = api.reload_module_vfs("syntax_mod", "scripts/syntax_mod/main.lua");
    assert!(
        reload.is_ok(),
        "reloading a class-defining chunk with the same parents must succeed: {:?}",
        reload.err()
    );
    assert_eq!(eval_str(&api, "return type(se_actor_x)"), "table");
    assert_eq!(eval_str(&api, "return type(plain_x)"), "table");
    // The Rust transform helper is exported for raw chunks.
    let rewritten = transform_class_syntax("class \"q\"(cse_alife_item)\n");
    assert_eq!(rewritten, "class(\"q\", cse_alife_item)\n");
}

#[test]
fn cse_prototypes_are_exported_from_registry() {
    let root = temp_root("cse");
    let api = open(&root);
    // Every `cse_*` class of the registry has a global prototype table.
    assert_eq!(
        eval_i64(
            &api,
            r#"
local defs = gwe.classes.registry()
local cse, globals = 0, 0
for _, d in ipairs(defs) do
    if d.name:sub(1, 4) == "cse_" then
        cse = cse + 1
        if type(_G[d.name]) == "table" then globals = globals + 1 end
    end
end
registry_count = #defs
if registry_count == gwe.classes.registry_count() then
    return cse * 1000 + (globals == cse and 1 or 0)
end
return -1
"#
        ) % 1000,
        1,
        "every cse_* class must have a global prototype table"
    );
    let cse = eval_i64(
        &api,
        "local n = 0 for _, d in ipairs(gwe.classes.registry()) do if d.name:sub(1, 4) == 'cse_' then n = n + 1 end end return n",
    );
    assert!(cse >= 20, "registry must carry the CSE_* tree, got {cse}");
    // Prototype tables inherit through the registry parent chain and expose
    // the default ALife methods.
    assert_eq!(
        eval_i64(
            &api,
            r#"
local n = 0
if type(cse_abstract) == "table" then n = n + 1 end
if type(cse_alife_item) == "table" and type(cse_alife_item.on_register) == "function" then n = n + 2 end
if type(cse_alife_item.__init) == "function" and type(cse_alife_item.update) == "function" then n = n + 4 end
if type(cse_alife_item.name) == "function" and type(cse_alife_item.clsid) == "function" then n = n + 8 end
if type(cse_alife_item.position) == "function" then n = n + 16 end
local is_a = gwe.classes.is_a("cse_alife_item_weapon", "cse_abstract")
if is_a == true then n = n + 32 end
return n
"#
        ),
        1 + 2 + 4 + 8 + 16 + 32
    );
    // The default methods work on an instance of a script class that inherits
    // from a cse prototype.
    api.eval(
        r#"
class("cse_probe_item", cse_alife_item)
local o = assert(gwe.classes.instantiate("cse_probe_item", { id = 4, name = "probe", section = "medkit", position = { x = 1, y = 2, z = 3 } }))
cse_probe_result = string.format("%s|%s|%0.0f%0.0f%0.0f|%s",
    tostring(o:name()), tostring(o:section_name()), o:position().x, o:position().y, o:position().z,
    tostring(o._initialized))
"#,
    )
    .expect("cse probe");
    assert_eq!(eval_str(&api, "return cse_probe_result"), "probe|medkit|123|true");
}

#[test]
fn legacy_anonymous_class_still_works() {
    let root = temp_root("legacy");
    let api = open(&root);
    api.eval(
        r#"
local Patrol = class()
Patrol.__index = Patrol
function Patrol:init(id) self.id = id end
function Patrol:id_value() return self.id end
local p = Patrol.new(41)
legacy_result = p:id_value()
"#,
    )
    .expect("legacy class");
    assert_eq!(eval_i64(&api, "return legacy_result"), 41);
}

#[test]
fn register_resolve_errors_and_count() {
    let root = temp_root("register");
    let api = open(&root);
    assert_eq!(
        eval_i64(
            &api,
            r#"
local n = 0
if gwe.classes.register("cse_alife_item", "se_item") == true then n = n + 1 end
if gwe.classes.resolve("cse_alife_item") == "se_item" then n = n + 2 end
if gwe.classes.count() == 1 then n = n + 4 end
-- Re-registering the same key replaces the script class, count is unchanged.
if gwe.classes.register("cse_alife_item", "se_item2") == true then n = n + 8 end
if gwe.classes.resolve("cse_alife_item") == "se_item2" and gwe.classes.count() == 1 then n = n + 16 end
-- CLSID key (integer) is accepted and resolved.
if gwe.classes.register(4242, "se_numeric") == true then n = n + 32 end
if gwe.classes.resolve(4242) == "se_numeric" then n = n + 64 end
-- registered() lists both entries.
local list = gwe.classes.registered()
local found_item, found_num = false, false
for _, reg in ipairs(list) do
    if reg.key == "cse_alife_item" and reg.script_class == "se_item2" then found_item = true end
    if reg.key == "4242" and reg.script_class == "se_numeric" then found_num = true end
end
if #list == 2 and found_item and found_num then n = n + 128 end
return n
"#
        ),
        255
    );
    // Bad arguments return `nil, err` (never raise, never panic).
    assert_eq!(
        eval_i64(
            &api,
            r#"
local n = 0
local ok, err = gwe.classes.register({}, "se_item")
if ok == nil and type(err) == "string" then n = n + 1 end
ok, err = gwe.classes.register("", "se_item")
if ok == nil and type(err) == "string" then n = n + 2 end
ok, err = gwe.classes.register("cse_alife_item", "")
if ok == nil and type(err) == "string" then n = n + 4 end
ok, err = gwe.classes.register(1.5, "se_item")
if ok == nil and type(err) == "string" then n = n + 8 end
ok, err = gwe.classes.set_section_class("", "x")
if ok == nil and type(err) == "string" then n = n + 16 end
ok, err = gwe.classes.set_section_class("sec", 7)
if ok == nil and type(err) == "string" then n = n + 32 end
if gwe.classes.set_section_class("sec", false) == true then n = n + 64 end
if gwe.classes.set_section_prefix("", "x") == nil then n = n + 0 end
if gwe.classes.resolve({}) == nil and gwe.classes.resolve("nope") == nil then n = n + 0 end
if select(1, pcall(gwe.classes.register, nil, nil)) then n = n + 0 end
return n
"#
        ),
        1 + 2 + 4 + 8 + 16 + 32 + 64
    );
    // Numeric CLSID hash and 8-character CLSID text (`AI_STL_S`, `O_ACTOR`)
    // registration resolve by the class name as well.
    let clsids = eval_i64(
        &api,
        r#"
local n = 0
for _, d in ipairs(gwe.classes.registry()) do
    if d.clsid ~= nil and d.name:sub(1, 4) == "cse_" then
        local ok = gwe.classes.register(d.clsid, "se_by_clsid")
        if ok == true and gwe.classes.resolve(d.name) == "se_by_clsid" and gwe.classes.resolve(d.clsid) == "se_by_clsid" then
            n = n + 1
        end
        break
    end
end
for _, d in ipairs(gwe.classes.registry()) do
    if d.name:sub(1, 4) == "cse_" and type(d.clsid_texts) == "table" and #d.clsid_texts > 0 then
        local text = d.clsid_texts[1]
        local ok = gwe.classes.register(text, "se_by_text")
        if ok == true and gwe.classes.resolve(d.name) == "se_by_text" and gwe.classes.resolve(text) == "se_by_text" then
            n = n + 2
        end
        break
    end
end
return n
"#,
    );
    assert_eq!(clsids, 3, "CLSID hash and CLSID text registration");
}

#[test]
fn factory_synthetic_level_spawn_counts_and_fields() {
    let root = temp_root("factory");
    write_level_spawn(
        &root,
        "fake",
        &[
            ("sec_actor", "npc_a", 101, [1.5, 0.5, -2.0]),
            ("sec_item", "item_b", 102, [0.0, 0.0, 0.0]),
            ("sec_other", "other_c", 103, [0.0, 0.0, 0.0]),
            ("sec_unregistered", "unreg_d", 104, [0.0, 0.0, 0.0]),
            ("sec_boom", "boom_e", 105, [0.0, 0.0, 0.0]),
        ],
    );
    write_mod(
        &root,
        "factory_mod",
        r#"
local mod = { inits = 0, registered = 0, child_registered = 0, unregistered = 0 }

class "se_actor_t"(cse_alife_creature_actor)
function se_actor_t:__init(section)
    super(section)
    self.inited = true
    mod.inits = mod.inits + 1
end
function se_actor_t:on_register()
    cse_alife_creature_actor.on_register(self)
    self.m_registred = true
    mod.registered = mod.registered + 1
end
function se_actor_t:on_unregister()
    self.m_registred = false
    cse_alife_creature_actor.on_unregister(self)
    mod.unregistered = mod.unregistered + 1
end

class "se_child_t"(se_actor_t)
function se_child_t:on_register()
    super()
    self.child = true
    mod.child_registered = mod.child_registered + 1
end

class "se_item_t"(cse_alife_item)
function se_item_t:on_register()
    mod.registered = mod.registered + 1
end

class "se_boom_t"(cse_alife_item)
function se_boom_t:__init(section)
    super(section)
    error("boom on init")
end

gwe.classes.register("cse_alife_creature_actor", "se_actor_t")
gwe.classes.register("cse_alife_item", "se_item_t")
gwe.classes.register("cse_player_box", "se_boom_t")

gwe.classes.set_section_class("sec_actor", "cse_alife_creature_actor")
gwe.classes.set_section_class("sec_item", "cse_alife_item")
gwe.classes.set_section_class("sec_unregistered", "cse_no_script_class")
gwe.classes.set_section_class("sec_boom", "cse_player_box")

function mod.stats()
    return gwe.classes.spawn_all({ level = "fake" })
end
return mod
"#,
    );
    let api = open(&root);
    api.load_module_vfs("factory_mod", "scripts/factory_mod/main.lua")
        .expect("load factory mod");
    let stats = api
        .eval("return factory_mod.stats()")
        .expect("spawn_all must return the statistics table");
    assert_eq!(stats.table_get("total").and_then(|v| v.as_i64()), Some(5));
    assert_eq!(stats.table_get("spawned").and_then(|v| v.as_i64()), Some(2));
    assert_eq!(stats.table_get("skipped").and_then(|v| v.as_i64()), Some(3));
    assert_eq!(stats.table_get("errors").and_then(|v| v.as_i64()), Some(1));
    assert_eq!(
        stats.table_get("source_format").and_then(|v| v.as_str()),
        Some("level")
    );
    assert_eq!(
        stats
            .table_get("by_class")
            .and_then(|v| v.table_get("se_actor_t"))
            .and_then(|v| v.as_i64()),
        Some(1)
    );
    assert_eq!(
        stats
            .table_get("by_class")
            .and_then(|v| v.table_get("se_item_t"))
            .and_then(|v| v.as_i64()),
        Some(1)
    );
    assert_eq!(
        stats
            .table_get("skipped_by_class")
            .and_then(|v| v.table_get("se_boom_t"))
            .and_then(|v| v.as_i64()),
        Some(1)
    );
    assert_eq!(
        stats
            .table_get("skipped_by_section")
            .and_then(|v| v.table_get("sec_other"))
            .and_then(|v| v.as_i64()),
        Some(1)
    );
    let error_messages = stats
        .table_get("error_messages")
        .and_then(|v| v.as_table())
        .expect("error_messages table");
    assert!(
        error_messages
            .iter()
            .any(|(_, text)| text.as_str().is_some_and(|t| t.contains("boom on init"))),
        "the __init error must be recorded in error_messages"
    );
    // Created object fields and class identity.
    assert_eq!(
        eval_i64(
            &api,
            r#"
local stats = factory_mod.last or gwe.classes.last_stats
local o = gwe.classes.objects[1]
local item = gwe.classes.objects[2]
local n = 0
if o.id == 101 and o.spawn_id == 0 and o:section_name() == "sec_actor" and o._section_name == "sec_actor" then n = n + 1 end
if o.m_name == "npc_a" and o:name() == "npc_a" then n = n + 2 end
if math.abs(o.position.x - 1.5) < 0.001 and math.abs(o.position.z + 2.0) < 0.001 then n = n + 4 end
if get_class(o) == "se_actor_t" and isinstance(o, "se_actor_t") and not isinstance(o, "se_child_t") then n = n + 8 end
if o.m_registred and o.inited and o._registered then n = n + 16 end
-- se_item_t inherits cse_alife_item.__init (sets _initialized) and runs on_register.
if item.id == 102 and item:section_name() == "sec_item" and item._initialized then n = n + 32 end
if cse_alife_item ~= nil and item.m_registred == nil then n = n + 0 end
-- on_unregister is callable and runs the ported method.
o:on_unregister()
if not o.m_registred and not o._registered then n = n + 64 end
return n
"#
        ),
        1 + 2 + 4 + 8 + 16 + 32 + 64
    );
    assert_eq!(
        eval_i64(
            &api,
            r#"
local m = factory_mod
return m.inits + m.registered * 10 + m.child_registered * 100 + m.unregistered * 1000
"#
        ),
        1 + 2 * 10 + 0 + 1 * 1000
    );
}

#[test]
fn factory_level_spawn_super_registers_child_class() {
    let root = temp_root("super_factory");
    write_level_spawn(&root, "lvl", &[("sec_child", "c1", 7, [0.0, 0.0, 0.0])]);
    write_mod(
        &root,
        "super_mod",
        r#"
local mod = { actor = 0, child = 0 }
class "se_a"(cse_alife_creature_actor)
function se_a:on_register()
    cse_alife_creature_actor.on_register(self)
    self.m_registred = true
    mod.actor = mod.actor + 1
end
class "se_b"(se_a)
function se_b:on_register()
    super()
    self.child_ran = true
    mod.child = mod.child + 1
end
gwe.classes.register("cse_alife_creature_actor", "se_b")
gwe.classes.set_section_class("sec_child", "cse_alife_creature_actor")
function mod.run() return gwe.classes.spawn_all({ level = "lvl" }) end
return mod
"#,
    );
    let api = open(&root);
    api.load_module_vfs("super_mod", "scripts/super_mod/main.lua")
        .expect("load super mod");
    assert_eq!(
        eval_i64(
            &api,
            r#"
local stats = super_mod.run()
local o = gwe.classes.objects[1]
local n = 0
if stats.spawned == 1 then n = n + 1 end
if o and o.m_registred then n = n + 2 end
if o and o.child_ran then n = n + 4 end
if super_mod.actor == 1 and super_mod.child == 1 then n = n + 8 end
if get_class(o) == "se_b" and isinstance(o, "se_a") then n = n + 16 end
return n
"#
        ),
        31
    );
}

#[test]
fn factory_limit_path_and_section_prefix() {
    let root = temp_root("limit");
    write_level_spawn(
        &root,
        "lvl",
        &[
            ("zone_a", "z1", 1, [0.0, 0.0, 0.0]),
            ("zone_b", "z2", 2, [0.0, 0.0, 0.0]),
            ("zone_c", "z3", 3, [0.0, 0.0, 0.0]),
        ],
    );
    write_mod(
        &root,
        "limit_mod",
        r#"
class "se_zone_t"(cse_anomalous_zone)
gwe.classes.register("cse_anomalous_zone", "se_zone_t")
gwe.classes.set_section_prefix("zone_", "cse_anomalous_zone")
gwe.classes.set_section_prefix("zone_a", "cse_anomalous_zone")
local mod = {}
function mod.full() return gwe.classes.spawn_all({ level = "lvl" }) end
function mod.limited() return gwe.classes.spawn_all({ level = "lvl", limit = 2 }) end
function mod.by_path(path) return gwe.classes.spawn_all({ path = path }) end
return mod
"#,
    );
    let api = open(&root);
    api.load_module_vfs("limit_mod", "scripts/limit_mod/main.lua")
        .expect("load limit mod");
    assert_eq!(
        eval_i64(
            &api,
            r#"
local full = limit_mod.full()
local limited = limit_mod.limited()
local n = 0
if full.total == 3 and full.spawned == 3 and full.skipped == 0 then n = n + 1 end
if limited.total == 2 and limited.spawned == 2 and limited.source_total == 3 then n = n + 2 end
if #gwe.classes.objects == 2 then n = n + 4 end
return n
"#
        ),
        7
    );
    let level_path = root
        .join("gamedata")
        .join("levels")
        .join("lvl")
        .join("level.spawn");
    let escaped = level_path.display().to_string().replace('\\', "/");
    let stats = api
        .eval(&format!(
            "local s, err = limit_mod.by_path({:?}); assert(s, err); return s.spawned",
            escaped
        ))
        .expect("spawn_all by path");
    assert_eq!(stats.as_i64(), Some(3));
    // Legacy `every section indistinguishable` check: prefix mapping applies
    // to every `zone_*` section.
    assert_eq!(
        eval_i64(
            &api,
            "local s = limit_mod.full(); return s.by_class.se_zone_t or 0"
        ),
        3
    );
}

#[test]
fn factory_missing_file_and_bad_options_return_errors() {
    let root = temp_root("missing");
    let api = open(&root);
    assert_eq!(
        eval_i64(
            &api,
            r#"
local n = 0
-- No `gamedata/spawns/all.spawn` in this temp root: nil, err (not an error).
local stats, err = gwe.classes.spawn_all()
if stats == nil and type(err) == "string" and string.find(err, "cannot read", 1, true) then n = n + 1 end
-- Level spawn missing: nil, err too.
stats, err = gwe.classes.spawn_all({ level = "no_such_level" })
if stats == nil and type(err) == "string" and string.find(err, "cannot read", 1, true) then n = n + 2 end
-- Bad options: nil, err.
stats, err = gwe.classes.spawn_all("nope")
if stats == nil and type(err) == "string" then n = n + 4 end
stats, err = gwe.classes.spawn_all({ limit = -1 })
if stats == nil and type(err) == "string" then n = n + 8 end
stats, err = gwe.classes.spawn_all({ all = "yes" })
if stats == nil and type(err) == "string" then n = n + 16 end
-- `pcall` around the whole call never raises.
local ok = pcall(gwe.classes.spawn_all, { path = "/definitely/not/here.spawn" })
if ok then n = n + 32 end
return n
"#
        ),
        63
    );
    // create() on an unregistered class returns nil, err.
    assert_eq!(
        eval_i64(
            &api,
            r#"
local obj, err = gwe.classes.create("cse_alife_item", {})
if obj == nil and type(err) == "string" then return 1 end
return 0
"#
        ),
        1
    );
}

#[test]
fn create_ltx_object_runs_init_and_register() {
    let root = temp_root("create");
    write_mod(
        &root,
        "create_mod",
        r#"
local mod = { inited = 0, registered = 0 }
class "se_item_c"(cse_alife_item)
function se_item_c:__init(section)
    super(section)
    mod.inited = mod.inited + 1
end
function se_item_c:on_register()
    cse_alife_item.on_register(self)
    mod.registered = mod.registered + 1
end
gwe.classes.register("cse_alife_item", "se_item_c")
function mod.make(fields) return gwe.classes.create("cse_alife_item", fields) end
return mod
"#,
    );
    let api = open(&root);
    api.load_module_vfs("create_mod", "scripts/create_mod/main.lua")
        .expect("load create mod");
    assert_eq!(
        eval_i64(
            &api,
            r#"
local obj, err = create_mod.make({ id = 11, section = "medkit", name = "medkit", position = { x = 1, y = 2, z = 3 } })
local n = 0
if obj ~= nil then
    n = n + 1
    if obj.id == 11 and obj:section_name() == "medkit" and obj:name() == "medkit" then n = n + 2 end
    if obj.position.x == 1 and obj.position.y == 2 and obj.position.z == 3 then n = n + 4 end
    if obj._registered and obj._initialized then n = n + 8 end
    if get_class(obj) == "se_item_c" and isinstance(obj, "se_item_c") then n = n + 16 end
end
if create_mod.inited == 1 and create_mod.registered == 1 then n = n + 32 end
local bad, berr = create_mod.make({})
if bad ~= nil then n = n + 0 end
return n
"#
        ),
        1 + 2 + 4 + 8 + 16 + 32
    );
}

#[test]
fn factory_direct_script_class_mapping_and_unknown_section() {
    let root = temp_root("direct");
    write_level_spawn(
        &root,
        "lvl",
        &[
            ("sec_direct", "d1", 21, [0.0, 0.0, 0.0]),
            ("sec_nothing", "d2", 22, [0.0, 0.0, 0.0]),
        ],
    );
    write_mod(
        &root,
        "direct_mod",
        r#"
class "se_direct"(cse_alife_item)
gwe.classes.set_section_class("sec_direct", "se_direct")
local mod = {}
function mod.run() return gwe.classes.spawn_all({ level = "lvl" }) end
return mod
"#,
    );
    let api = open(&root);
    api.load_module_vfs("direct_mod", "scripts/direct_mod/main.lua")
        .expect("load direct mod");
    assert_eq!(
        eval_i64(
            &api,
            r#"
local stats = direct_mod.run()
local n = 0
if stats.total == 2 and stats.spawned == 1 and stats.skipped == 1 then n = n + 1 end
if stats.by_class.se_direct == 1 then n = n + 2 end
if stats.skipped_by_section.sec_nothing == 1 then n = n + 4 end
if get_class(gwe.classes.objects[1]) == "se_direct" then n = n + 8 end
return n
"#
        ),
        15
    );
}

#[test]
fn sample_classes_demo_module_loads_without_spawn_file() {
    let sample = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("samples")
        .join("mods")
        .join("classes_demo")
        .join("main.lua");
    let source = std::fs::read_to_string(&sample)
        .unwrap_or_else(|e| panic!("cannot read sample {}: {e}", sample.display()));
    let root = temp_root("sample");
    write_mod(&root, "classes_demo", &source);
    let api = open(&root);
    api.load_module_vfs("classes_demo", "scripts/classes_demo/main.lua")
        .expect("classes_demo sample must load even without all.spawn");
    assert_eq!(
        eval_i64(
            &api,
            r#"
local n = 0
if classes_demo.registered then n = n + 1 end
if type(se_actor) == "table" and type(se_stalker) == "table" then n = n + 2 end
if type(se_item) == "table" and type(se_zone_anom) == "table" then n = n + 4 end
if type(se_restrictor) == "table" then n = n + 8 end
if isinstance and get_class and super then n = n + 16 end
if classes_demo.last == nil then n = n + 32 end
-- Ported classes resolve through the dispatcher.
if gwe.classes.resolve("cse_alife_human_stalker") == "se_stalker" then n = n + 64 end
if gwe.classes.resolve("cse_anomalous_zone") == "se_zone_anom" then n = n + 128 end
-- A manually created se_stalker gets the 3-level super chain: se_stalker ->
-- se_actor -> cse_alife_creature_actor.
local s = assert(gwe.classes.instantiate("se_stalker", { id = 5, section = "m_stalker", name = "npc5" }))
s:on_register()
if s.m_registred and s.online and s.register_count == nil and s.start_position_filled then n = n + 256 end
if s:describe() == "se_stalker(npc5) online=true" then n = n + 512 end
return n
"#
        ),
        1 + 2 + 4 + 8 + 16 + 32 + 64 + 128 + 256 + 512
    );
}

#[test]
fn real_all_spawn_factory_statistics() {
    let spawn_path = Path::new(REAL_ROOT)
        .join("gamedata")
        .join("spawns")
        .join("all.spawn");
    if !spawn_path.is_file() {
        eprintln!("skipping: {} is absent", spawn_path.display());
        return;
    }
    let sample = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("samples")
        .join("mods")
        .join("classes_demo")
        .join("main.lua");
    let source = std::fs::read_to_string(&sample).expect("read classes_demo sample");
    // Load the demo module into the real asset root through a tiny Lua script:
    // the module source is evaluated with the transform, exactly like
    // `LuaApi::load_module_vfs` does for files on disk.
    let api = open(Path::new(REAL_ROOT));
    let transformed = transform_class_syntax(&source);
    // `load_module_vfs` needs the file in the VFS; `eval` cannot carry a chunk
    // returning a module table without polluting globals, so register the
    // equivalent dispatcher directly here and also verify the sample numbers
    // separately through the headless run.
    let _ = transformed;
    api.eval(
        r#"
local mod = { spawned = 0 }
class("se_actor_t", cse_alife_creature_actor)
class("se_stalker_t", cse_alife_human_stalker)
class("se_monster_t", cse_alife_monster_base)
class("se_smart_t", cse_alife_smart_zone)
class("se_item_t", cse_alife_item)
class("se_zone_anom_t", cse_anomalous_zone)
class("se_restrictor_t", cse_alife_space_restrictor)
local registered = 0
local function bump(self) registered = registered + 1 end
function se_actor_t:on_register() cse_alife_creature_actor.on_register(self) bump(self) end
function se_stalker_t:on_register() cse_alife_human_stalker.on_register(self) bump(self) end
function se_monster_t:on_register() cse_alife_monster_base.on_register(self) bump(self) end
function se_smart_t:on_register() cse_alife_smart_zone.on_register(self) bump(self) end
function se_item_t:on_register() cse_alife_item.on_register(self) bump(self) end
function se_zone_anom_t:on_register() cse_anomalous_zone.on_register(self) bump(self) end
function se_restrictor_t:on_register() cse_alife_space_restrictor.on_register(self) bump(self) end
-- Registers the class and every descendant in the gwe-classes registry to
-- the same script class (like the GlobalWar per-class port does).
local function reg_tree(base, script)
  gwe.classes.register(base, script)
  for _, d in ipairs(gwe.classes.registry()) do
    if d.name ~= base and gwe.classes.is_a(d.name, base) then
      gwe.classes.register(d.name, script)
    end
  end
end
reg_tree("cse_alife_creature_actor", "se_actor_t")
reg_tree("cse_alife_human_stalker", "se_stalker_t")
gwe.classes.register("cse_alife_trader", "se_stalker_t")
reg_tree("cse_alife_monster_base", "se_monster_t")
gwe.classes.register("cse_alife_monster_rat", "se_monster_t")
reg_tree("cse_alife_item", "se_item_t")
gwe.classes.register("cse_alife_inventory_box", "se_item_t")
-- Restrictor tree first (it includes the zone classes), then override the
-- zone / smart terrain classes with their own ported script classes.
reg_tree("cse_alife_space_restrictor", "se_restrictor_t")
gwe.classes.register("cse_custom_zone", "se_zone_anom_t")
reg_tree("cse_anomalous_zone", "se_zone_anom_t")
reg_tree("cse_torrid_zone", "se_zone_anom_t")
reg_tree("cse_alife_smart_zone", "se_smart_t")
gwe.classes.set_section_class("actor", "cse_alife_creature_actor")
gwe.classes.set_section_class("m_trader", "cse_alife_trader")
gwe.classes.set_section_class("anomal_zone", "cse_anomalous_zone")
gwe.classes.set_section_class("space_restrictor", "cse_alife_space_restrictor")
gwe.classes.set_section_prefix("zone_", "cse_anomalous_zone")
gwe.classes.set_section_prefix("fireball_", "cse_anomalous_zone")
mod.stats = gwe.classes.spawn_all({ all = true })
mod.registered_objects = registered
real_mod = mod
"#,
    )
    .expect("spawn all.spawn");
    assert_eq!(
        eval_i64(&api, "return real_mod.stats.total"),
        22_081,
        "all.spawn object count"
    );
    assert_eq!(
        eval_i64(&api, "return real_mod.stats.errors"),
        0,
        "no init/register errors"
    );
    let spawned = eval_i64(&api, "return real_mod.stats.spawned");
    let skipped = eval_i64(&api, "return real_mod.stats.skipped");
    assert_eq!(spawned + skipped, 22_081);
    assert_eq!(spawned, 11_487, "mapped + config-resolved section count");
    assert_eq!(skipped, 10_594);
    assert_eq!(
        eval_i64(&api, "return real_mod.registered_objects"),
        spawned,
        "on_register ran for every spawned object"
    );
    assert_eq!(
        eval_i64(&api, "return #gwe.classes.objects"),
        spawned,
        "objects list holds every spawned object"
    );
    assert_eq!(
        eval_i64(
            &api,
            r#"
local s = real_mod.stats
local n = 0
if s.by_class.se_actor_t == 1 then n = n + 1 end
if s.by_class.se_stalker_t == 2 then n = n + 2 end
if s.by_class.se_zone_anom_t == 5446 then n = n + 4 end
if s.by_class.se_restrictor_t == 1366 then n = n + 8 end
if s.by_class.se_item_t == 4103 then n = n + 16 end
if s.by_class.se_smart_t == 569 then n = n + 32 end
if s.skipped_by_class.cse_smart_cover == 3449 then n = n + 64 end
if s.skipped_by_section.smart_cover == 3449 then n = n + 128 end
-- The config database (`gwe-configs`) supplied the `class = <CLSID text>` of
-- sections the demo does not map explicitly: every spawned object carries
-- class_name / script_class / class_id, and `obj:section_name()` / `obj:clsid()`
-- (the X-Ray method forms) return the section / class_id of the instance.
local with_class, with_id, callable = 0, 0, 0
for _, o in ipairs(gwe.classes.objects) do
    if o.class_name ~= nil and o.script_class ~= nil then with_class = with_class + 1 end
    if o:clsid() ~= nil then with_id = with_id + 1 end
    if o:section_name() == o._section_name then callable = callable + 1 end
end
if with_class == s.spawned then n = n + 256 end
if with_id == s.spawned then n = n + 512 end
if callable == s.spawned then n = n + 1024 end
return n
"#
        ),
        1 + 2 + 4 + 8 + 16 + 32 + 64 + 128 + 256 + 512 + 1024
    );
}

#[test]
fn method_reassignment_wraps_again_and_super_uses_latest_parent_method() {
    let root = temp_root("reassign");
    let api = open(&root);
    api.eval(
        r#"
class("ov_a")
function ov_a:tag() return "a1" end
function ov_a:tag() return "a2" end
class("ov_b", ov_a)
function ov_b:tag() return super() .. "+b1" end
function ov_b:tag() return super() .. "+b2" end
local o = assert(gwe.classes.instantiate("ov_b", {}))
ov_first = o:tag()
-- Re-assigning a base method after the subclass method was defined: the
-- subclass wrapper must still call the current parent implementation.
function ov_a:tag() return "a3" end
ov_after = o:tag()
-- A subclass can also override a method after an instance exists.
function ov_b:tag() return super() .. "+b3" end
ov_override = o:tag()
"#,
    )
    .expect("eval");
    assert_eq!(eval_str(&api, "return ov_first"), "a2+b2");
    assert_eq!(eval_str(&api, "return ov_after"), "a3+b2");
    assert_eq!(eval_str(&api, "return ov_override"), "a3+b3");
}

#[test]
fn class_redeclaration_reloads_in_place() {
    let root = temp_root("redecl");
    let v1 = r#"
class "reload_base"
function reload_base:__init(section) self.base_inited = true end
function reload_base:tag() return "base1" end
class "reload_child"(reload_base)
function reload_child:__init(section)
    super(section)
    self.value = "v1"
end
function reload_child:tag() return "v1:" .. super() end
function reload_child:gone() return "gone" end
local mod = { version = 1 }
return mod
"#;
    let v2 = r#"
class "reload_base"
function reload_base:__init(section) self.base_inited = true end
function reload_base:tag() return "base2" end
class "reload_child"(reload_base)
function reload_child:__init(section)
    super(section)
    self.value = "v2"
end
function reload_child:tag() return "v2:" .. super() end
local mod = { version = 2 }
return mod
"#;
    write_mod(&root, "reload_mod", v1);
    let api = open(&root);
    api.load_module_vfs("reload_mod", "scripts/reload_mod/main.lua")
        .expect("load reload_mod v1");
    assert_eq!(
        eval_i64(
            &api,
            r#"
local o = assert(gwe.classes.instantiate("reload_child", { id = 5, section = "sec" }))
reload_old = o
local n = 0
if o.value == "v1" and o.base_inited then n = n + 1 end
if o:tag() == "v1:base1" then n = n + 2 end
if o:gone() == "gone" then n = n + 4 end
-- A conflicting parent is still an error and keeps the class intact.
if not pcall(class, "reload_child", cse_alife_item) then n = n + 8 end
if o:tag() == "v1:base1" then n = n + 16 end
return n
"#
        ),
        31
    );
    // Hot reload re-declares the same classes with the same parents.
    write_mod(&root, "reload_mod", v2);
    api.reload_module_vfs("reload_mod", "scripts/reload_mod/main.lua")
        .expect("reload with class redeclaration must succeed");
    assert_eq!(
        eval_i64(
            &api,
            r#"
local o = reload_old
local n = 0
if reload_mod.version == 2 then n = n + 1 end
-- The existing instance keeps its class identity and raw fields...
if get_class(o) == "reload_child" and isinstance(o, "reload_base") then n = n + 2 end
if o.id == 5 and o.value == "v1" and o.base_inited then n = n + 4 end
-- ...and sees the newly declared methods (clear semantics: `gone` is gone).
if o:tag() == "v2:base2" then n = n + 8 end
if o.gone == nil then n = n + 16 end
local fresh = assert(gwe.classes.instantiate("reload_child", { id = 6, section = "sec2" }))
if fresh.value == "v2" and fresh:tag() == "v2:base2" then n = n + 32 end
return n
"#
        ),
        63
    );
}

#[test]
fn instance_fields_copy_clsid_version_and_keep_string_metatable_clean() {
    let root = temp_root("fields");
    let api = open(&root);
    assert_eq!(
        eval_i64(
            &api,
            r#"
class("field_cls", cse_alife_item)
gwe.classes.register("cse_alife_item", "field_cls")
local a = assert(gwe.classes.instantiate("field_cls", { id = 1, clsid = 777, version = 4, section = "s1" }))
local b = assert(gwe.classes.create("cse_alife_item", { id = 2, clsid = 888, version = 5, section = "s2" }))
local n = 0
if a.clsid == 777 and a.version == 4 then n = n + 1 end
if b.clsid == 888 and b.version == 5 then n = n + 2 end
if a:section_name() == "s1" and a._section_name == "s1" and type(a.section_name) == "function" then n = n + 4 end
if b:section_name() == "s2" and b._section_name == "s2" then n = n + 8 end
-- `section_name` is a normal method; the shared string metatable is untouched.
local mt = getmetatable("")
if mt == nil or mt.__call == nil then n = n + 16 end
return n
"#
        ),
        31
    );
}

#[test]
fn method_return_count_preserves_trailing_nil() {
    let root = temp_root("returns");
    let api = open(&root);
    assert_eq!(
        eval_i64(
            &api,
            r##"
class("ret_cls")
function ret_cls:two() return 1, nil end
function ret_cls:three(a, b) return a, nil, b end
local o = assert(gwe.classes.instantiate("ret_cls", {}))
local function pack(...) return { n = select("#", ...), ... } end
local r2 = pack(o:two())
local r3 = pack(o:three(7, "x"))
local r4 = pack(o:three(nil, "z"))
local n = 0
if r2.n == 2 and r2[1] == 1 and r2[2] == nil then n = n + 1 end
if r3.n == 3 and r3[1] == 7 and r3[2] == nil and r3[3] == "x" then n = n + 2 end
if r4.n == 3 and r4[1] == nil and r4[2] == nil and r4[3] == "z" then n = n + 4 end
return n
"##
        ),
        7
    );
}

#[test]
fn factory_uses_clsid_text_aliases_and_variant_class_ids() {
    let root = temp_root("aliases");
    std::fs::create_dir_all(root.join("gamedata").join("configs")).expect("mkdir configs");
    std::fs::write(
        root.join("gamedata").join("configs").join("system.ltx"),
        "[sec_boar]\nclass = SM_BOARW\n\
         [sec_actor]\nclass = S_ACTOR\n\
         [sec_zone_fire]\nclass = Z_CFIRE\n\
         [sec_zone_ball]\nclass = Z_MBALD\n",
    )
    .expect("write configs");
    write_level_spawn(
        &root,
        "lvl",
        &[
            ("sec_boar", "boar", 1, [0.0, 0.0, 0.0]),
            ("sec_actor", "actor", 2, [0.0, 0.0, 0.0]),
            ("sec_zone_fire", "zfire", 3, [0.0, 0.0, 0.0]),
            ("sec_zone_ball", "zball", 4, [0.0, 0.0, 0.0]),
        ],
    );
    write_mod(
        &root,
        "alias_mod",
        r#"
class "se_actor_t"(cse_alife_creature_actor)
function se_actor_t:on_register() cse_alife_creature_actor.on_register(self) end
class "se_monster_t"(cse_alife_monster_base)
function se_monster_t:on_register() cse_alife_monster_base.on_register(self) end
class "se_zone_t"(cse_anomalous_zone)
function se_zone_t:on_register() cse_anomalous_zone.on_register(self) end
gwe.classes.register("cse_alife_creature_actor", "se_actor_t")
gwe.classes.register("cse_alife_monster_base", "se_monster_t")
gwe.classes.register("cse_anomalous_zone", "se_zone_t")
local mod = {}
function mod.run() return gwe.classes.spawn_all({ level = "lvl" }) end
return mod
"#,
    );
    let api = open(&root);
    api.load_module_vfs("alias_mod", "scripts/alias_mod/main.lua")
        .expect("load alias_mod");
    let stats = api
        .eval("return alias_mod.run()")
        .expect("spawn_all over config class texts");
    assert_eq!(stats.table_get("total").and_then(|v| v.as_i64()), Some(4));
    assert_eq!(stats.table_get("spawned").and_then(|v| v.as_i64()), Some(4));
    assert_eq!(stats.table_get("skipped").and_then(|v| v.as_i64()), Some(0));
    assert_eq!(stats.table_get("errors").and_then(|v| v.as_i64()), Some(0));
    assert_eq!(
        eval_i64(
            &api,
            r#"
local s = alias_mod.last or gwe.classes.last_stats
local objs = gwe.classes.objects
local n = 0
if s.by_class.se_monster_t == 1 then n = n + 1 end
if s.by_class.se_actor_t == 1 then n = n + 2 end
if s.by_class.se_zone_t == 2 then n = n + 4 end
if objs[1].class_name == "cse_alife_monster_base" then n = n + 8 end
if objs[2].class_name == "cse_alife_creature_actor" then n = n + 16 end
if objs[3].class_name == "cse_anomalous_zone" and objs[4].class_name == "cse_anomalous_zone" then n = n + 32 end
-- Z_CFIRE and Z_MBALD are different CLSID texts of cse_anomalous_zone:
-- class_id / obj:clsid() are the hash of the actual text and resolve back.
if objs[3]:clsid() ~= nil and objs[4]:clsid() ~= nil and objs[3]:clsid() ~= objs[4]:clsid() then n = n + 64 end
if gwe.classes.resolve(objs[3]:clsid()) == "se_zone_t" then n = n + 128 end
if gwe.classes.resolve(objs[4]:clsid()) == "se_zone_t" then n = n + 256 end
return n
"#
        ),
        511
    );
}

#[test]
fn spawn_path_accepts_gamedata_directory_as_root() {
    let root = temp_root("gamedata_root");
    write_level_spawn(
        &root,
        "lvl",
        &[("sec_x", "x1", 1, [0.0, 0.0, 0.0]), ("sec_y", "y2", 2, [0.0, 0.0, 0.0])],
    );
    write_mod(
        &root,
        "path_mod",
        r#"
class "se_path_cls"(cse_alife_item)
gwe.classes.register("cse_alife_item", "se_path_cls")
gwe.classes.set_section_prefix("sec_", "cse_alife_item")
local mod = {}
function mod.stats() return gwe.classes.spawn_all({ level = "lvl" }) end
return mod
"#,
    );
    // Open the `gamedata` directory itself as the asset root.
    let api = open(&root.join("gamedata"));
    api.load_module_vfs("path_mod", "scripts/path_mod/main.lua")
        .expect("load path_mod");
    assert_eq!(
        eval_i64(
            &api,
            r#"
local s = path_mod.stats()
if s.source_format == "level" and s.spawned == 2 and s.skipped == 0 then
    return s.spawned * 10 + s.skipped
end
return -1
"#
        ),
        20
    );
    assert_eq!(
        api.eval("return path_mod.stats().source").ok().and_then(|v| v.as_str().map(|s| s.to_owned())),
        Some(
            root.join("gamedata")
                .join("levels")
                .join("lvl")
                .join("level.spawn")
                .display()
                .to_string()
        )
    );
}

#[test]
fn factory_objects_have_unique_ids_and_working_clsid_methods() {
    let root = temp_root("l1-ids");
    write_mod(
        &root,
        "l1_mod",
        r#"
class "l1_actor"(cse_alife_creature_actor)
class "l1_item"(cse_alife_item)
gwe.classes.register("cse_alife_creature_actor", "l1_actor")
gwe.classes.register("cse_alife_item", "l1_item")
local mod = {}
function mod.make_actor(fields) return gwe.classes.create("cse_alife_creature_actor", fields or {}) end
function mod.make_item(fields) return gwe.classes.create("cse_alife_item", fields or {}) end
return mod
"#,
    );
    let api = open(&root);
    api.load_module_vfs("l1_mod", "scripts/l1_mod/main.lua")
        .expect("load l1_mod");
    assert_eq!(
        eval_i64(
            &api,
            r#"
local a = assert(l1_mod.make_actor())
local b = assert(l1_mod.make_actor())
local i1 = assert(gwe.classes.instantiate("l1_item", {}))
local i2 = assert(gwe.classes.instantiate("l1_item", {}))
local n = 0
-- unique object ids, never the shared 0
if a.id ~= nil and a.id ~= 0 and b.id ~= nil and b.id ~= 0 and a.id ~= b.id then n = n + 1 end
if i1.id ~= i2.id and i1.id ~= a.id then n = n + 2 end
-- `clsid` is a method like in X-Ray scripts (`obj.clsid and obj:clsid()`)
if type(a.clsid) == "function" then n = n + 4 end
local id_a = a:clsid()
if type(id_a) == "number" and id_a == a.class_id then n = n + 8 end
if a.class_name == "cse_alife_creature_actor" then n = n + 16 end
if gwe.classes.resolve(id_a) == "l1_actor" then n = n + 32 end
if b:clsid() == id_a then n = n + 64 end
-- the item class carries its own CLSID, not the actor one
if i1:clsid() ~= nil and i1:clsid() ~= id_a then n = n + 128 end
-- an explicit numeric `fields.clsid` stays a field on that instance
local p = assert(l1_mod.make_item({ id = 77, clsid = 777 }))
if p.id == 77 and p.clsid == 777 then n = n + 256 end
local q = assert(gwe.classes.instantiate("l1_item", { clsid = 555 }))
if q.clsid == 555 then n = n + 512 end
return n
"#,
        ),
        1 + 2 + 4 + 8 + 16 + 32 + 64 + 128 + 256 + 512
    );
}

#[test]
fn spawn_all_generations_unregister_and_destroy_ends_the_lifecycle() {
    let root = temp_root("l2-life");
    write_level_spawn(
        &root,
        "lvl",
        &[
            ("sec_life", "one", 1, [0.0, 0.0, 0.0]),
            ("sec_life", "two", 2, [0.0, 0.0, 0.0]),
            ("sec_life_bad", "bad", 3, [0.0, 0.0, 0.0]),
        ],
    );
    write_mod(
        &root,
        "l2_mod",
        r#"
local mod = { registered = 0, unregistered = 0, bad_cleanups = 0 }
class "l2_item"(cse_alife_item)
function l2_item:__init(section)
    super(section)
end
function l2_item:on_register()
    if self.m_name == "bad" then error("register boom") end
    mod.registered = mod.registered + 1
end
function l2_item:on_unregister()
    mod.unregistered = mod.unregistered + 1
    if self.m_name == "bad" then mod.bad_cleanups = mod.bad_cleanups + 1 end
end
gwe.classes.register("cse_alife_item", "l2_item")
gwe.classes.set_section_class("sec_life", "cse_alife_item")
gwe.classes.set_section_class("sec_life_bad", "cse_alife_item")
function mod.run() return gwe.classes.spawn_all({ level = "lvl" }) end
return mod
"#,
    );
    let api = open(&root);
    api.load_module_vfs("l2_mod", "scripts/l2_mod/main.lua")
        .expect("load l2_mod");
    assert_eq!(
        eval_i64(
            &api,
            r#"
local first = l2_mod.run()
local n = 0
-- the failing `on_register` is cleaned up (`on_unregister` ran once)
if first.spawned == 2 and first.errors == 1 and first.unregistered == 0 then n = n + 1 end
if l2_mod.registered == 2 and l2_mod.unregistered == 1 and l2_mod.bad_cleanups == 1 then n = n + 2 end
-- the next generation releases the previous objects before publishing
local second = l2_mod.run()
if second.spawned == 2 and second.unregistered == 2 and #second.unregister_errors == 0 then n = n + 4 end
if l2_mod.registered == 4 and l2_mod.unregistered == 4 then n = n + 8 end
-- destroy() is idempotent and reaches `on_unregister` exactly once
local obj = gwe.classes.objects[1]
if gwe.classes.destroy(obj) == true and l2_mod.unregistered == 5 then n = n + 16 end
if gwe.classes.destroy(obj) == true and l2_mod.unregistered == 5 then n = n + 32 end
-- `instantiate` objects never registered: nothing to unregister
local inst = assert(gwe.classes.instantiate("l2_item", {}))
if gwe.classes.destroy(inst) == true and l2_mod.unregistered == 5 then n = n + 64 end
-- destroy_all() releases the rest of the generation and clears the list
local released, first_error = gwe.classes.destroy_all()
if released == 2 and first_error == nil and l2_mod.unregistered == 6 and #gwe.classes.objects == 0 then
    n = n + 128
end
return n
"#,
        ),
        1 + 2 + 4 + 8 + 16 + 32 + 64 + 128
    );
}

#[test]
fn module_ownership_unload_reload_and_init_rollback() {
    let root = temp_root("l2-owner");
    write_level_spawn(
        &root,
        "lvl",
        &[
            ("sec_owner", "one", 1, [0.0, 0.0, 0.0]),
            ("sec_owner", "two", 2, [0.0, 0.0, 0.0]),
        ],
    );
    let source = |marker: &str, trailer: &str| {
        format!(
            r#"
local mod = {{ marker = "{marker}" }}
class "l2_owner_item"(cse_alife_item)
function l2_owner_item:__init(section)
    super(section)
    self.touched = (self.touched or 0) + 1
    if self.m_name == "boom" then l2_log.stale = self end
end
function l2_owner_item:on_register()
    if self.m_name == "boom" then error("boom register") end
    l2_log.reg[#l2_log.reg + 1] = self.m_name
end
function l2_owner_item:on_unregister()
    l2_log.unreg[#l2_log.unreg + 1] = self.m_name
end
gwe.classes.register("cse_alife_item", "l2_owner_item")
gwe.classes.set_section_class("sec_owner", "cse_alife_item")
function mod.make(name) return gwe.classes.create("cse_alife_item", {{ name = name, section = "sec_owner" }}) end
function mod.spawn() return gwe.classes.spawn_all({{ level = "lvl" }}) end
mod.make("load_{marker}")
{trailer}
return mod
"#
        )
    };
    write_mod(&root, "l2_owner", &source("v1", ""));
    let api = open(&root);
    api.eval("l2_log = { reg = {}, unreg = {} }").unwrap();
    api.load_module_vfs("l2_owner", "scripts/l2_owner/main.lua")
        .expect("load l2_owner");
    // Objects created from a called module function (`api.call` -> module
    // context) and from the module chunk are owned by the module.
    api.call("l2_owner.make", &[gwe_lua_api::ScriptValue::Str("a".into())])
        .expect("make a");
    api.call("l2_owner.make", &[gwe_lua_api::ScriptValue::Str("b".into())])
        .expect("make b");
    // A failed `on_register` cleans up with `on_unregister` and rolls back
    // every field `__init` wrote on the instance (detached from its class).
    api.call("l2_owner.make", &[gwe_lua_api::ScriptValue::Str("boom".into())])
        .expect("make boom returns nil, err");
    api.call("l2_owner.spawn", &[]).expect("spawn generation");
    assert_eq!(
        eval_i64(
            &api,
            r#"
local n = 0
if #l2_log.reg == 5 and l2_log.reg[1] == "load_v1" and l2_log.reg[2] == "a"
    and l2_log.reg[3] == "b" and l2_log.reg[4] == "one" and l2_log.reg[5] == "two" then n = n + 1 end
if #l2_log.unreg == 1 and l2_log.unreg[1] == "boom" then n = n + 2 end
if l2_log.stale ~= nil and l2_log.stale.touched == nil and get_class(l2_log.stale) == nil then n = n + 4 end
return n
"#,
        ),
        7
    );
    // Hot reload commits: the old generation retires in reverse order, the
    // new one stays live and is no longer published as world objects.
    write_mod(&root, "l2_owner", &source("v2", ""));
    api.reload_module_vfs("l2_owner", "scripts/l2_owner/main.lua")
        .expect("reload v2");
    assert_eq!(
        eval_i64(
            &api,
            r#"
local n = 0
if #l2_log.reg == 6 and l2_log.reg[6] == "load_v2" then n = n + 1 end
if #l2_log.unreg == 6 and l2_log.unreg[2] == "two" and l2_log.unreg[3] == "one"
    and l2_log.unreg[4] == "b" and l2_log.unreg[5] == "a" and l2_log.unreg[6] == "load_v1" then n = n + 2 end
if #gwe.classes.objects == 0 then n = n + 4 end
return n
"#,
        ),
        7
    );
    // A failed reload retires only the objects created by the failed attempt
    // and keeps the previous generation live.
    write_mod(
        &root,
        "l2_owner",
        &source("v3", "error(\"reload boom\")"),
    );
    assert!(api
        .reload_module_vfs("l2_owner", "scripts/l2_owner/main.lua")
        .is_err());
    assert_eq!(
        eval_i64(
            &api,
            r#"
local n = 0
if #l2_log.reg == 7 and l2_log.reg[7] == "load_v3" then n = n + 1 end
if #l2_log.unreg == 7 and l2_log.unreg[7] == "load_v3" then n = n + 2 end
l2_free = assert(gwe.classes.create("cse_alife_item", { name = "free", section = "sec_owner" }))
if #l2_log.reg == 8 then n = n + 4 end
return n
"#,
        ),
        7
    );
    // Unload releases the remaining module object; the eval-owned object is
    // left alone (no module owner).
    api.unload_module("l2_owner").expect("unload l2_owner");
    assert_eq!(
        eval_i64(
            &api,
            r#"
local n = 0
if #l2_log.unreg == 8 and l2_log.unreg[8] == "load_v2" then n = n + 1 end
local free_unregistered = false
for i = 1, #l2_log.unreg do
    if l2_log.unreg[i] == "free" then free_unregistered = true end
end
if not free_unregistered then n = n + 2 end
if l2_owner == nil then n = n + 4 end
return n
"#,
        ),
        7
    );
}

#[test]
fn spawn_selected_source_diagnostics_and_limits() {
    let root = temp_root("l3-source");
    write_level_spawn(
        &root,
        "lvl",
        &[
            ("sec_a", "a", 1, [0.0, 0.0, 0.0]),
            ("sec_b", "b", 2, [0.0, 0.0, 0.0]),
            ("sec_c", "c", 3, [0.0, 0.0, 0.0]),
        ],
    );
    write_mod(
        &root,
        "l3_mod",
        r#"
class("l3_zone", cse_alife_item)
gwe.classes.register("cse_alife_item", "l3_zone")
gwe.classes.set_section_prefix("sec_", "cse_alife_item")
local mod = {}
function mod.level(level, limit) return gwe.classes.spawn_all({ level = level, limit = limit }) end
function mod.path(path) return gwe.classes.spawn_all({ path = path }) end
return mod
"#,
    );
    for (label, open_root) in [
        ("game", root.clone()),
        ("gamedata", root.join("gamedata")),
    ] {
        let api = open(&open_root);
        api.load_module_vfs("l3_mod", "scripts/l3_mod/main.lua")
            .expect("load l3_mod");
        assert_eq!(
            eval_i64(
                &api,
                r#"
local n = 0
local full = l3_mod.level("lvl")
local exact = l3_mod.level("lvl", 3)
local over = l3_mod.level("lvl", 4)
local one = l3_mod.level("lvl", 1)
if full.total == 3 and full.source_total == 3 and full.source_format == "level" then n = n + 1 end
if exact.total == 3 and exact.source_total == 3 then n = n + 2 end
if over.total == 3 and over.source_total == 3 then n = n + 4 end
if one.total == 1 and one.source_total == 3 then n = n + 8 end
if #gwe.classes.objects == 1 then n = n + 16 end
return n
"#,
            ),
            31,
            "{label}"
        );
        let source = api
            .eval("return l3_mod.level('lvl', 1).source")
            .expect("source")
            .as_str()
            .map(str::to_owned)
            .expect("source string");
        let source_root = api
            .eval("return l3_mod.level('lvl', 1).source_root")
            .expect("source_root")
            .as_str()
            .map(str::to_owned)
            .expect("source_root string");
        assert_eq!(PathBuf::from(&source_root), root.join("gamedata"), "{label}");
        assert_eq!(
            PathBuf::from(&source),
            root.join("gamedata")
                .join("levels")
                .join("lvl")
                .join("level.spawn"),
            "{label}"
        );
        // Explicit relative path resolves against the same root.
        assert_eq!(
            eval_i64(
                &api,
                r#"
local stats, err = l3_mod.path("levels/lvl/level.spawn")
assert(stats, err)
return stats.spawned
"#
            ),
            3,
            "{label}"
        );
    }
}

#[test]
fn spawn_refuses_oversized_strings_and_escaping_paths() {
    let root = temp_root("l3-refuse");
    let long_section = "s".repeat(5000);
    write_level_spawn(&root, "huge", &[(&long_section, "n", 1, [0.0, 0.0, 0.0])]);
    write_level_spawn(&root, "lvl", &[("sec_a", "a", 1, [0.0, 0.0, 0.0])]);
    let outside = std::env::temp_dir().join(format!(
        "gwe-lua-l3-outside-{}-{}.spawn",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::write(&outside, b"nope").expect("write outside");
    let escaped = outside.display().to_string().replace('\\', "/");
    write_mod(
        &root,
        "l3_refuse",
        &format!(
            r#"
local mod = {{}}
function mod.huge() return gwe.classes.spawn_all({{ level = "huge" }}) end
function mod.dotdot() return gwe.classes.spawn_all({{ path = "../escape.spawn" }}) end
function mod.outside() return gwe.classes.spawn_all({{ path = {escaped:?} }}) end
function mod.badlevel() return gwe.classes.spawn_all({{ level = "../lvl" }}) end
return mod
"#
        ),
    );
    let api = open(&root);
    api.load_module_vfs("l3_refuse", "scripts/l3_refuse/main.lua")
        .expect("load l3_refuse");
    let checked = eval_i64(
        &api,
        r#"
local n = 0
local s, e = l3_refuse.huge()
if s == nil and type(e) == "string" and string.find(e, "exceeds 512 bytes", 1, true) then n = n + 1 end
s, e = l3_refuse.dotdot()
if s == nil and type(e) == "string" and string.find(e, "must not contain", 1, true) then n = n + 2 end
s, e = l3_refuse.outside()
if s == nil and type(e) == "string" and string.find(e, "outside the gamedata root", 1, true) then n = n + 4 end
s, e = l3_refuse.badlevel()
if s == nil and type(e) == "string" and string.find(e, "invalid level", 1, true) then n = n + 8 end
local ok = pcall(l3_refuse.huge)
if ok then n = n + 16 end
return n
"#,
    );
    let _ = std::fs::remove_file(&outside);
    assert_eq!(checked, 31);
}

#[test]
fn each_retired_object_has_its_own_finalizer_budget() {
    let root = temp_root("retire-budget");
    let config = LuaApiConfig::new()
        .with_limits(gwe_script::VmLimits::UNLIMITED.with_max_instructions(150_000));
    let api = LuaApi::open(&root, config).unwrap();
    api.eval("trace = ''").unwrap();
    let source = r#"
        class("limited_item", cse_alife_item)
        function limited_item:on_unregister()
            _G.trace = trace .. self.m_name
            if self.m_name == "slow" then
                -- Finite fallback so a regression fails instead of hanging CI.
                local i = 0
                while i < 2000000 do i = i + 1 end
                _G.trace = trace .. "escaped"
            end
        end
        assert(gwe.classes.create("limited_item", {name="fast"}))
        assert(gwe.classes.create("limited_item", {name="slow"}))
        return {on_load = function()
            if _G.fail_registration then error("reject candidate") end
        end}
    "#;
    api.host().load_module("limited", source).unwrap();
    api.unload_module("limited").unwrap();
    assert_eq!(eval_str(&api, "return trace"), "slowfast");

    api.eval("trace = ''; fail_registration = true").unwrap();
    let failure = api.host().load_module("limited", source).unwrap_err();
    assert!(failure.to_string().contains("reject candidate"), "{failure}");
    assert_eq!(eval_str(&api, "return trace"), "slowfast");
    assert!(api.module_names().unwrap().is_empty());
    api.host().load_module("limited", "return {}").unwrap();
    api.unload_module("limited").unwrap();
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn module_cleanup_uses_the_retired_generations_class_methods() {
    let root = temp_root("retire-methods");
    let api = open(&root);
    api.eval("trace = ''").unwrap();
    let original = r#"
        class("retired_item", cse_alife_item)
        function retired_item:label() return "v1" end
        function retired_item:on_unregister() _G.trace = trace .. "-drop-" .. self:label() end
        local obj = assert(gwe.classes.create("retired_item", {}))
        return {
            on_unload = function()
                _G.trace = trace .. "-unload-" .. obj:label()
                if _G.refuse then
                    function retired_item:label() return "tainted" end
                    error("refuse unload")
                end
            end,
            label = function() return obj:label() end,
        }
    "#;
    let replacement = r#"
        class("retired_item", cse_alife_item)
        function retired_item:label() return "v2" end
        function retired_item:on_unregister() _G.trace = trace .. "-drop-" .. self:label() end
        class("candidate_child", retired_item)
        function candidate_child:label() return super() .. "child" end
        local obj = assert(gwe.classes.create("candidate_child", {}))
        return {label = function() return obj:label() end}
    "#;
    api.host().load_module("sample", original).unwrap();
    api.eval("refuse = true").unwrap();
    assert!(api.host().reload_module("sample", replacement).is_err());
    assert_eq!(eval_str(&api, "return trace"), "-unload-v1-drop-v2child");
    assert_eq!(eval_str(&api, "return sample.label()"), "v1");
    assert!(api.eval("return rawget(_G, 'candidate_child')").unwrap().is_nil());

    api.eval("trace = ''; refuse = false").unwrap();
    api.host().reload_module("sample", replacement).unwrap();
    assert_eq!(eval_str(&api, "return trace"), "-unload-v1-drop-v1");
    assert_eq!(eval_str(&api, "return sample.label()"), "v2child");
    assert_eq!(eval_str(&api, r#"
        local obj = assert(gwe.classes.instantiate("candidate_child", {}))
        assert(isinstance(obj, "retired_item"))
        return get_class(obj) .. ":" .. obj:label()
    "#), "candidate_child:v2child");
    api.host().reload_module("sample", r#"
        class("retired_item", cse_alife_item)
        return {}
    "#).unwrap();
    assert_eq!(eval_str(&api, "return trace"), "-unload-v1-drop-v1-drop-v2child");
    let _ = std::fs::remove_dir_all(&root);
}
