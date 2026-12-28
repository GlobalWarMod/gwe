//! `db` facade tests (plan 50 §3.5, hybrid C+D): `db.storage` records, the
//! mirror between Lua and the host `ScriptStoreHost`, `db.actor` proxy,
//! `_gw_internal.npc_storage`, the missing-`db.script` stub and the real
//! GlobalWar `_g.script`/`utils.script`/`db.script`/`npc_storage_bridge.script`
//! smoke.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use gwe_lua_api::{
    LuaApi, LuaApiConfig, ScriptScalar, ScriptStoreHost, ScriptStoreRef, XrayCompat,
};

const REAL_GW_ROOT: &str = r"C:\Games\stalker\GW\GlobalWar";

/// Mirror keys the test store accepts (a subset of the `gwe-sim` white list).
const TEST_KEYS: &[&str] = &[
    "health",
    "radiation",
    "bleeding",
    "power",
    "satiety",
    "psy_health",
    "active_scheme",
    "active_section",
    "enemy_id",
    "panicked",
    "meet.gtfo",
    "meet.meet_set",
    "wounded.wound_state",
];

/// Minimal in-memory [`ScriptStoreHost`] for the `gwe-lua-api` tests (the real
/// store with the full white list is `gwe-sim::script_store::ScriptStore`).
#[derive(Debug, Default)]
struct TestStore {
    inner: Mutex<TestInner>,
}

#[derive(Debug, Default)]
struct TestInner {
    records: BTreeMap<u32, BTreeMap<String, ScriptScalar>>,
    entities: BTreeMap<u32, u64>,
    next_generation: u32,
    generations: BTreeMap<u32, u32>,
}

impl TestStore {
    fn new() -> Self {
        Self::default()
    }

    fn has(&self, id: u32) -> bool {
        self.inner.lock().unwrap().records.contains_key(&id)
    }

    fn get(&self, id: u32, key: &str) -> Option<ScriptScalar> {
        self.inner
            .lock()
            .unwrap()
            .records
            .get(&id)
            .and_then(|fields| fields.get(key).cloned())
    }

    fn set(&self, id: u32, key: &str, value: Option<ScriptScalar>) -> bool {
        self.inner.lock().unwrap().set(id, key, value)
    }

    fn ids(&self) -> Vec<u32> {
        self.inner.lock().unwrap().records.keys().copied().collect()
    }
}

impl TestInner {
    fn set(&mut self, id: u32, key: &str, value: Option<ScriptScalar>) -> bool {
        if !TEST_KEYS.contains(&key) {
            return false;
        }
        if !self.records.contains_key(&id) {
            self.next_generation += 1;
            self.generations.insert(id, self.next_generation);
        }
        let fields = self.records.entry(id).or_default();
        match value {
            Some(scalar) => {
                fields.insert(key.to_owned(), scalar);
            }
            None => {
                fields.remove(key);
            }
        }
        true
    }
}

impl ScriptStoreHost for TestStore {
    fn acquire(&self, id: u32) -> bool {
        let mut inner = self.inner.lock().unwrap();
        if inner.records.contains_key(&id) {
            return false;
        }
        inner.next_generation += 1;
        let generation = inner.next_generation;
        inner.generations.insert(id, generation);
        inner.records.insert(id, BTreeMap::new());
        true
    }

    fn release(&self, id: u32) -> bool {
        let mut inner = self.inner.lock().unwrap();
        inner.entities.remove(&id);
        inner.records.remove(&id).is_some()
    }

    fn has(&self, id: u32) -> bool {
        TestStore::has(self, id)
    }

    fn ids(&self) -> Vec<u32> {
        TestStore::ids(self)
    }

    fn count(&self) -> usize {
        self.inner.lock().unwrap().records.len()
    }

    fn handle(&self, id: u32) -> Option<u64> {
        let inner = self.inner.lock().unwrap();
        inner
            .records
            .contains_key(&id)
            .then(|| (u64::from(inner.generations[&id]) << 32) | u64::from(id))
    }

    fn set_field(&self, id: u32, key: &str, value: Option<ScriptScalar>) -> bool {
        TestStore::set(self, id, key, value)
    }

    fn get_field(&self, id: u32, key: &str) -> Option<ScriptScalar> {
        TestStore::get(self, id, key)
    }

    fn field_keys(&self) -> Vec<&'static str> {
        TEST_KEYS.to_vec()
    }

    fn clear(&self) -> usize {
        let mut inner = self.inner.lock().unwrap();
        let removed = inner.records.len();
        inner.records.clear();
        inner.entities.clear();
        removed
    }

    fn entity(&self, id: u32) -> Option<u64> {
        self.inner.lock().unwrap().entities.get(&id).copied()
    }

    fn release_entity(&self, entity: u64) -> Option<u32> {
        let mut inner = self.inner.lock().unwrap();
        let id = inner
            .entities
            .iter()
            .find(|(_, bound)| **bound == entity)
            .map(|(id, _)| *id)?;
        inner.entities.remove(&id);
        inner.records.remove(&id);
        Some(id)
    }
}

fn temp_root(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("gwe-db-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("gamedata").join("scripts")).expect("temp scripts");
    std::fs::create_dir_all(dir.join("gamedata").join("configs")).expect("temp configs");
    dir
}

fn open_with_shim(root: &PathBuf, store: Option<ScriptStoreRef>) -> LuaApi {
    let mut config = LuaApiConfig::new()
        .with_level_name("l01_escape")
        .with_xray_compat(XrayCompat {
            shim: true,
            actor_id: 7,
            ..XrayCompat::default()
        });
    if let Some(store) = store {
        config = config.with_script_store(store);
    }
    LuaApi::open(root, config).expect("open LuaApi")
}

fn eval_str(api: &LuaApi, source: &str) -> String {
    api.eval(source)
        .unwrap_or_else(|error| panic!("eval failed: {error}\n{source}"))
        .as_str()
        .unwrap_or("")
        .to_owned()
}


#[test]
fn disabled_shim_keeps_db_out_of_the_vm() {
    let root = temp_root("disabled");
    let api = LuaApi::open(&root, LuaApiConfig::new()).expect("open");
    assert_eq!(
        eval_str(
            &api,
            "return tostring(db == nil) .. ':' .. tostring(gwe.script == nil) .. ':' .. tostring(_gw_internal == nil)"
        ),
        "true:true:true"
    );
    assert!(api.script_store().is_none());
    assert!(api.script_store_push(1, "enemy_id", None).is_ok());
    assert_eq!(api.script_store_sync().expect("sync"), 0);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn db_stub_surface_without_db_script() {
    let root = temp_root("stub");
    let api = open_with_shim(&root, None);
    assert!(api.script_store().is_none());
    // The `db` stub has the same surface as `scripts/db.script`.
    assert_eq!(
        eval_str(
            &api,
            "local fields = 0\n\
             for _, name in ipairs({ 'storage', 'OnlineStalkers', 'offline_objects', 'used_level_vertex_ids',\n\
               'zone_by_name', 'actor_binder', 'spawned_vertex_by_id', 'sound', 'anomaly_by_name',\n\
               'campfire_table_by_smart_names', 'signal_light', 'camp_storage', 'heli', 'dynamic_ltx',\n\
               'goodwill', 'smart_terrain_by_id', 'heli_enemies', 'anim_obj_by_name', 'no_weap_zones',\n\
               'script_ids', 'level_doors', 'plastin', 'info_restr', 'story_object', 'story_by_id',\n\
               'cc_npc', 'cc_vrb', 'cc_icc', 'trader', 'gameover_credits_started', 'vehicle' }) do\n\
               if db[name] ~= nil then fields = fields + 1 end\n\
             end\n\
             local functions = 0\n\
             for _, name in ipairs({ 'add_obj', 'del_obj', 'add_actor', 'del_actor', 'add_stalker',\n\
               'del_stalker', 'del_stalker_by_id', 'add_zone', 'del_zone', 'add_anomaly', 'del_anomaly',\n\
               'add_heli', 'del_heli', 'add_smart_terrain', 'del_smart_terrain', 'add_anim_obj',\n\
               'del_anim_obj', 'add_enemy', 'delete_enemy' }) do\n\
               if type(db[name]) == 'function' then functions = functions + 1 end\n\
             end\n\
             return fields .. '/' .. functions .. '/' .. type(db.storage) .. '/' .. type(db.actor)"
        ),
        "29/19/table/table"
    );
    // `db.storage` is a real table; `pairs` sees assigned records.
    assert_eq!(
        eval_str(
            &api,
            "db.storage[5] = { pstor = { x = 1 } }\n\
             local seen = 0\n\
             for id, record in pairs(db.storage) do\n\
               if id == 5 and record.pstor.x == 1 then seen = seen + 1 end\n\
             end\n\
             return tostring(seen)"
        ),
        "1"
    );
    // `db.add_stalker` / `OnlineStalkers` / `del_stalker_by_id`.
    assert_eq!(
        eval_str(
            &api,
            "db.add_stalker({ id = function() return 11 end })\n\
             db.add_stalker({ id = function() return 11 end })\n\
             db.add_stalker({ id = function() return 12 end })\n\
             local n = #db.OnlineStalkers\n\
             db.del_stalker_by_id(11)\n\
             return tostring(n) .. '/' .. tostring(#db.OnlineStalkers) .. '/' .. tostring(db.OnlineStalkers[1])"
        ),
        "2/1/12"
    );
    // No host store: the mirror natives are safe no-ops, records stay pure Lua.
    assert_eq!(
        eval_str(
            &api,
            "db.storage[6] = {}\n\
             db.storage[6].active_scheme = 'walker'\n\
             return db.storage[6].active_scheme .. '/' .. tostring(gwe.script.store_has(6))"
        ),
        "walker/false"
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn storage_records_pairs_mirror_and_lifecycle() {
    let root = temp_root("storage");
    let store = Arc::new(TestStore::new());
    let shared: ScriptStoreRef = store.clone();
    let api = open_with_shim(&root, Some(shared));

    // db.storage[id] = {} creates a record with a backing; pairs(db.storage) works.
    assert_eq!(
        eval_str(
            &api,
            "local obj = { id = function() return 10 end, clsid = function() return 0 end }\n\
             db.storage[10] = { object = obj, pstor = { x = 1 } }\n\
             local seen = 0\n\
             local records = 0\n\
             for id, record in pairs(db.storage) do\n\
               if id == 10 and record.pstor.x == 1 and record.object == obj then seen = seen + 1 end\n\
               records = records + 1\n\
             end\n\
             local own = 0\n\
             for _ in pairs(db.storage[10]) do own = own + 1 end\n\
             return tostring(seen) .. '/' .. records .. '/' .. own .. '/' .. type(db.storage[10])"
        ),
        "1/1/0/table"
    );
    assert!(store.has(10));
    assert_eq!(store.ids(), vec![10]);

    // Whitelisted scalar fields are mirrored to Rust; subtable fields too.
    assert_eq!(
        eval_str(
            &api,
            "db.storage[10].active_scheme = 'walker'\n\
             db.storage[10].enemy_id = 42\n\
             db.storage[10].meet = { gtfo = true }\n\
             db.storage[10].meet.gtfo = true\n\
             return tostring(db.storage[10].active_scheme) .. '/' .. tostring(db.storage[10].enemy_id)\n\
               .. '/' .. tostring(db.storage[10].meet.gtfo)"
        ),
        "walker/42/true"
    );
    assert_eq!(store.get(10, "active_scheme"), Some(ScriptScalar::Str("walker".into())));
    assert_eq!(store.get(10, "enemy_id"), Some(ScriptScalar::Int(42)));
    assert_eq!(store.get(10, "meet.gtfo"), Some(ScriptScalar::Bool(true)));

    // Clearing a field clears the mirror.
    assert_eq!(
        eval_str(&api, "db.storage[10].enemy_id = nil return tostring(db.storage[10].enemy_id)"),
        "nil"
    );
    assert_eq!(store.get(10, "enemy_id"), None);
    // Clearing a mirrored subtable clears its mirror fields.
    assert_eq!(
        eval_str(&api, "db.storage[10].meet = nil return tostring(db.storage[10].meet)"),
        "nil"
    );
    assert_eq!(store.get(10, "meet.gtfo"), None);

    // _gw_internal.npc_storage is compatible with the GW bridge surface.
    assert_eq!(
        eval_str(
            &api,
            "local ns = _gw_internal.npc_storage\n\
             local keys = ns.keys()\n\
             local has = false\n\
             for _, key in ipairs(keys) do if key == 'meet.gtfo' then has = true end end\n\
             return type(ns.set) .. '/' .. type(ns.acquire) .. '/' .. type(ns.release) .. '/' .. tostring(has)\n\
               .. '/' .. tostring(ns.handle(10) ~= nil)"
        ),
        "function/function/function/true/true"
    );

    // db.storage[id] = nil removes the Lua entry; gwe.script.store_has / store_ids
    // reconcile the Rust store (the wrapper releases it).
    assert_eq!(
        eval_str(
            &api,
            "db.storage[10] = nil\n\
             local in_pairs = false\n\
             for id in pairs(db.storage) do if id == 10 then in_pairs = true end end\n\
             return tostring(in_pairs) .. '/' .. tostring(db.storage[10]) .. '/' .. tostring(gwe.script.store_has(10))\n\
               .. '/' .. #gwe.script.store_ids()"
        ),
        "false/nil/false/0"
    );
    assert!(!store.has(10));

    // db.add_obj creates a record if missing; db.del_obj releases it.
    assert_eq!(
        eval_str(
            &api,
            "local obj = { id = function() return 20 end, clsid = function() return 0 end }\n\
             db.add_obj(obj)\n\
             local has_record = db.storage[20] ~= nil and db.storage[20].object == obj\n\
             local mirrored = gwe.script.store_has(20)\n\
             db.del_obj(obj)\n\
             return tostring(has_record) .. '/' .. tostring(mirrored) .. '/' .. tostring(db.storage[20])\n\
               .. '/' .. tostring(gwe.script.store_has(20))"
        ),
        "true/true/nil/false"
    );
    assert!(!store.has(20));

    // Explicit API: store_acquire / store_release / store_clear.
    assert_eq!(
        eval_str(
            &api,
            "local created = gwe.script.store_acquire(30)\n\
             local again = gwe.script.store_acquire(30)\n\
             local count = gwe.script.store_count()\n\
             local released = gwe.script.store_release(30)\n\
             db.storage[31] = {}\n\
             db.storage[32] = {}\n\
             local cleared = gwe.script.store_clear()\n\
             local left = 0\n\
             for _ in pairs(db.storage) do left = left + 1 end\n\
             return tostring(created) .. '/' .. tostring(again) .. '/' .. count .. '/' .. tostring(released)\n\
               .. '/' .. cleared .. '/' .. left .. '/' .. gwe.script.store_count()"
        ),
        "true/false/1/true/2/0/0"
    );
    assert!(store.ids().is_empty());
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn mirror_roundtrip_between_lua_and_rust() {
    let root = temp_root("mirror");
    let store = Arc::new(TestStore::new());
    let api = open_with_shim(&root, Some(store.clone()));
    eval_str(&api, "db.storage[40] = {}");

    // Lua -> Rust.
    eval_str(&api, "db.storage[40].enemy_id = 5");
    assert_eq!(store.get(40, "enemy_id"), Some(ScriptScalar::Int(5)));

    // Rust -> Lua via field_get fallback (subtable proxy, not cached in backing).
    eval_str(&api, "db.storage[40].wounded = {}");
    assert!(store.set(40, "wounded.wound_state", Some(ScriptScalar::Str("true".into()))));
    assert_eq!(
        eval_str(
            &api,
            "return tostring(gwe.script.field_get(40, 'wounded.wound_state')) .. '/' .. tostring(db.storage[40].wounded.wound_state)"
        ),
        "true/true"
    );
    // Lua saw the Rust value and cached it; a new Rust write is pushed into the
    // Lua backing by the host (`script_store_push`).
    assert!(store.set(40, "enemy_id", Some(ScriptScalar::Int(77))));
    api.script_store_push(40, "enemy_id", Some(&ScriptScalar::Int(77)))
        .expect("push");
    assert_eq!(
        eval_str(&api, "return tostring(db.storage[40].enemy_id)"),
        "77"
    );
    // Push `nil` clears the Lua backing field and the mirror.
    assert!(store.set(40, "enemy_id", None));
    api.script_store_push(40, "enemy_id", None).expect("push nil");
    assert_eq!(
        eval_str(&api, "return tostring(db.storage[40].enemy_id)"),
        "nil"
    );
    // Unsupported key is rejected on both sides.
    assert_eq!(
        eval_str(&api, "return tostring(gwe.script.field_set(40, 'pstor', 1))"),
        "false"
    );
    assert_eq!(
        eval_str(&api, "return tostring(gwe.script.field_set(40, 'enemy_id', {}))"),
        "false"
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn actor_proxy_methods_properties_and_dynamic_fields() {
    let root = temp_root("actor");
    let store = Arc::new(TestStore::new());
    let api = open_with_shim(&root, Some(store.clone()));

    assert_eq!(
        eval_str(
            &api,
            "return type(db.actor) .. '/' .. db.actor:id() .. '/' .. tostring(db.actor:object())\n\
               .. '/' .. tostring(db.actor:alive()) .. '/' .. type(db.actor:position())\n\
               .. '/' .. tostring(db.actor:money()) .. '/' .. tostring(db.actor:name())\n\
               .. '/' .. tostring(db.actor:level_vertex_id()) .. '/' .. tostring(db.actor:game_vertex_id())"
        ),
        "table/7/nil/true/userdata/0/actor/0/0"
    );

    // Inventory wallet and info portions go to gwe.inventory / gwe.dialogs.
    assert_eq!(
        eval_str(
            &api,
            "db.actor:give_money(150)\n\
             db.actor:give_info_portion('info_a')\n\
             local has = db.actor:has_info('info_a')\n\
             db.actor:disable_info_portion('info_a')\n\
             local gone = not db.actor:has_info('info_a')\n\
             return tostring(db.actor:money()) .. '/' .. tostring(has) .. '/' .. tostring(gone)\n\
               .. '/' .. tostring(db.actor:is_talking()) .. '/' .. tostring(db.actor:item_in_slot(0))\n\
               .. '/' .. tostring(db.actor:active_item()) .. '/' .. tostring(db.actor:active_slot())\n\
               .. '/' .. tostring(db.actor:transfer_item())"
        ),
        "150/true/true/false/nil/nil/0/false"
    );

    // Vitals: X-Ray condition properties are `Change*` DELTAS (plan 54 X4):
    // `db.actor.health = v` adds `v * max_hp` to the confirmed host hp and
    // reads return the confirmed fraction, not a cached mirror value.
    api.actor().set_hp(40.0);
    api.actor().set_stamina(20.0);
    assert_eq!(
        eval_str(
            &api,
            "local defaults = tostring(db.actor.health) .. '/' .. tostring(db.actor.power) .. '/'\n\
               .. tostring(db.actor.radiation) .. '/' .. tostring(db.actor.bleeding) .. '/'\n\
               .. tostring(db.actor.satiety) .. '/' .. tostring(db.actor.psy_health)\n\
             local before = tostring(db.actor.health) .. '/' .. tostring(db.actor.power)\n\
             db.actor.health = 0.5\n\
             db.actor.power = 0.25\n\
             db.actor.radiation = 0.1\n\
             db.actor.bleeding = 0.2\n\
             db.actor.satiety = 0.3\n\
             db.actor.psy_health = 0.4\n\
             local state = gwe.actor.state()\n\
             return defaults .. '|' .. before .. '|' .. tostring(db.actor.health) .. '/' .. tostring(state.hp)\n\
               .. '/' .. tostring(db.actor.power) .. '/' .. tostring(state.stamina)\n\
               .. '/' .. tostring(db.actor.radiation) .. '/' .. tostring(db.actor.bleeding)\n\
               .. '/' .. tostring(db.actor.satiety) .. '/' .. tostring(db.actor.psy_health)"
        ),
        "0.4/0.2/0/0/1/1|0.4/0.2|0.9/90/0.45/45/0.1/0.2/0.3/0.4"
    );
    assert_eq!(store.get(7, "health"), Some(ScriptScalar::Float(0.9)));
    assert_eq!(store.get(7, "radiation"), Some(ScriptScalar::Float(0.1)));
    assert_eq!(store.get(7, "power"), Some(ScriptScalar::Float(0.45)));

    // Dynamic fields are plain table fields.
    assert_eq!(
        eval_str(
            &api,
            "db.actor.deimos_intensity = 0.7\n\
             db.actor.afterFirstUpdate = true\n\
             local first = tostring(db.actor.deimos_intensity) .. '/' .. tostring(db.actor.afterFirstUpdate)\n\
             db.actor.deimos_intensity = nil\n\
             return first .. '/' .. tostring(db.actor.deimos_intensity)"
        ),
        "0.7/true/nil"
    );

    // Unknown fields are nil, unknown methods raise a Lua error (no panic).
    assert_eq!(
        eval_str(
            &api,
            "local ok = pcall(function() return db.actor:no_such_method() end)\n\
             return tostring(db.actor.no_such_field) .. '/' .. tostring(ok)"
        ),
        "nil/false"
    );

    // db.add_actor keeps the proxy table and delegates to the real object.
    assert_eq!(
        eval_str(
            &api,
            "local obj = { id = function() return 55 end, name = function() return 'hero' end,\n\
               position = function() return gwe.vector(1, 2, 3) end, clsid = function() return 9 end }\n\
             db.add_actor(obj)\n\
             local proxy = db.actor\n\
             local id = proxy:id()\n\
             local name = proxy:name()\n\
             local pos = proxy:position()\n\
             local same = proxy:object() == obj\n\
             local not_replaced = proxy ~= obj and type(proxy) == 'table'\n\
             local clsid = proxy:clsid()\n\
             local record = db.storage[55] ~= nil and db.storage[55].object == obj\n\
             db.del_actor()\n\
             return tostring(id) .. '/' .. tostring(name) .. '/' .. tostring(pos.x + pos.y + pos.z)\n\
               .. '/' .. tostring(same) .. '/' .. tostring(not_replaced) .. '/' .. tostring(clsid)\n\
               .. '/' .. tostring(record) .. '/' .. tostring(db.actor:id()) .. '/'\n\
               .. tostring(db.actor:object()) .. '/' .. tostring(db.actor ~= nil)"
        ),
        "55/hero/6/true/true/9/true/7/nil/true"
    );
    assert!(!store.has(55), "del_actor must release the actor record");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn real_gw_scripts_db_smoke() {
    let root = PathBuf::from(REAL_GW_ROOT);
    if !root.join("gamedata").join("scripts").join("db.script").is_file() {
        eprintln!("skip: reference GlobalWar root not found at {REAL_GW_ROOT}");
        return;
    }
    let store = Arc::new(TestStore::new());
    let api = LuaApi::open(
        &root,
        LuaApiConfig::new()
            .with_level_name("l01_escape")
            .with_xray_compat(
                XrayCompat::enabled()
                    .with_preload(["utils", "db"])
                    .with_actor_id(3),
            )
            .with_script_store(store.clone()),
    )
    .expect("open LuaApi on the real GW root");
    let errors = api.script_errors().expect("script errors");
    assert!(errors.is_empty(), "loader errors while opening: {errors:?}");
    assert!(api.script_namespace_loaded("db").unwrap());
    // (npc_storage_bridge.script is loaded lazily by `_g.empty_table` below.)

    // `db` is the real db.script namespace (not the stub): add_obj/del_obj/add_actor.
    assert_eq!(
        eval_str(
            &api,
            "local obj = { id = function() return 501 end, clsid = function() return 0 end,\n\
               name = function() return 'npc_501' end }\n\
             db.storage[501] = {}\n\
             db.add_obj(obj)\n\
             local st = db.storage[501]\n\
             st.active_scheme = 'walker'\n\
             st.enemy_id = 42\n\
             st.pstor = { key = 'value' }\n\
             st.meet = { gtfo = true }\n\
             st.meet.gtfo = true\n\
             local seen = 0\n\
             for id, record in pairs(db.storage) do\n\
               if id == 501 and record.object == obj then seen = seen + 1 end\n\
             end\n\
             local ok = tostring(st.active_scheme) .. '/' .. tostring(st.enemy_id) .. '/'\n\
               .. tostring(st.pstor.key) .. '/' .. tostring(st.meet.gtfo) .. '/' .. seen\n\
             return ok .. '/' .. tostring(gwe.script.store_has(501)) .. '/'\n\
               .. tostring(_gw_internal.npc_storage.handle(501) ~= nil) .. '/'\n\
               .. tostring(USE_MARSHAL) .. '/' .. tostring(marshal == nil)"
        ),
        "walker/42/value/true/1/true/true/false/true"
    );
    assert_eq!(store.get(501, "active_scheme"), Some(ScriptScalar::Str("walker".into())));
    assert_eq!(store.get(501, "enemy_id"), Some(ScriptScalar::Int(42)));
    assert_eq!(store.get(501, "meet.gtfo"), Some(ScriptScalar::Bool(true)));

    // _g.empty_table knows the proxy backing (npc_storage_bridge.backing_of).
    assert_eq!(
        eval_str(
            &api,
            "empty_table(db.storage[501])\n\
             return tostring(db.storage[501].active_scheme) .. '/' .. tostring(db.storage[501].pstor)\n\
               .. '/' .. tostring(db.storage[501].meet) .. '/' .. tostring(gwe.script.field_get(501, 'enemy_id'))"
        ),
        "nil/nil/nil/nil"
    );
    assert_eq!(store.get(501, "enemy_id"), None);

    // db.add_actor / db.del_actor keep the proxy.
    assert_eq!(
        eval_str(
            &api,
            "db.add_actor({ id = function() return 42 end, clsid = function() return 0 end })\n\
             local proxy = db.actor\n\
             local id = proxy:id()\n\
             local object = proxy:object() ~= nil\n\
             db.del_actor()\n\
             return tostring(id) .. '/' .. tostring(object) .. '/' .. tostring(proxy ~= nil)\n\
               .. '/' .. tostring(db.actor:id()) .. '/' .. tostring(db.actor:object())"
        ),
        "42/true/true/3/nil"
    );
    assert_eq!(
        eval_str(
            &api,
            "local obj = { id = function() return 501 end, clsid = function() return 0 end }\n\
             db.storage[501] = {}\n\
             db.add_obj(obj)\n\
             db.del_obj(obj)\n\
             return tostring(db.storage[501]) .. '/' .. tostring(gwe.script.store_has(501))"
        ),
        "nil/false"
    );
    assert!(!store.has(501));
    let errors = api.script_errors().expect("script errors");
    assert!(errors.is_empty(), "loader errors after the smoke: {errors:?}");
}

#[test]
fn xray_actor_health_and_power_are_deltas() {
    let root = temp_root("actor-delta");
    let store = Arc::new(TestStore::new());
    let api = open_with_shim(&root, Some(store.clone()));

    // Heal +0.005 (xr_effects) at 50/100 HP -> 50.5 HP (was 0.5 HP).
    api.actor().set_hp(50.0);
    assert_eq!(
        eval_str(
            &api,
            "db.actor.health = 0.005 return tostring(db.actor.health) .. '/' .. tostring(gwe.actor.state().hp)"
        ),
        "0.505/50.5"
    );
    // Negative delta, then two changes in one call (one tick).
    assert_eq!(
        eval_str(
            &api,
            "db.actor.health = -0.2 local hit = gwe.actor.state().hp db.actor.health = 0.005 db.actor.health = 0.005 return tostring(hit) .. '/' .. tostring(gwe.actor.state().hp)"
        ),
        "30.5/31.5"
    );
    // Clamp to max_hp and to 0.
    assert_eq!(
        eval_str(
            &api,
            "db.actor.health = 100000 local full = tostring(db.actor.health) .. '/' .. tostring(gwe.actor.state().hp) db.actor.health = -100000 return full .. '/' .. tostring(db.actor.health) .. '/' .. tostring(gwe.actor.state().hp)"
        ),
        "1/100/0/0"
    );
    // `power` is a delta of the confirmed stamina too (X-Ray ChangePower).
    api.actor().set_stamina(20.0);
    assert_eq!(
        eval_str(
            &api,
            "db.actor.power = 0.25 return tostring(db.actor.power) .. '/' .. tostring(gwe.actor.state().stamina)"
        ),
        "0.45/45"
    );
    assert_eq!(
        eval_str(
            &api,
            "db.actor.power = -0.1 return tostring(db.actor.power) .. '/' .. tostring(gwe.actor.state().stamina)"
        ),
        "0.35/35"
    );
    // Absolute setters stay absolute; the additive natives are available.
    assert_eq!(
        eval_str(
            &api,
            "gwe.actor.set_hp(70) local abs = gwe.actor.state().hp local changed = gwe.actor.change_hp(-0.5) return tostring(abs) .. '/' .. tostring(changed) .. '/' .. tostring(gwe.actor.state().hp)"
        ),
        "70/69.5/69.5"
    );
    // A host-side change between two Lua reads is visible immediately.
    assert_eq!(eval_str(&api, "return tostring(db.actor.health)"), "0.695");
    api.actor().set_hp(80.0);
    assert_eq!(eval_str(&api, "return tostring(db.actor.health)"), "0.8");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn xray_actor_condition_mirror_follows_actor_switch_and_save_load() {
    let root = temp_root("actor-switch");
    let store = Arc::new(TestStore::new());
    let api = open_with_shim(&root, Some(store.clone()));
    api.actor().set_hp(80.0);
    assert_eq!(
        eval_str(
            &api,
            "db.add_actor({ id = function() return 99 end }) db.actor.health = 0.1 return tostring(db.actor:id()) .. '/' .. tostring(db.actor.health)"
        ),
        "99/0.9"
    );
    assert_eq!(store.get(99, "health"), Some(ScriptScalar::Float(0.9)));
    api.actor().set_hp(80.0);
    assert_eq!(
        eval_str(
            &api,
            "db.del_actor() db.actor.health = 0.05 return tostring(db.actor:id()) .. '/' .. tostring(db.actor.health)"
        ),
        "7/0.85"
    );
    assert_eq!(store.get(7, "health"), Some(ScriptScalar::Float(0.85)));
    assert_eq!(
        store.get(99, "health"),
        None,
        "del_actor releases the previous actor record"
    );
    // The delta lands in the confirmed host state, which round-trips through
    // the save payload (`encode_state` / `decode_state`).
    api.actor().set_hp(50.0);
    assert_eq!(
        eval_str(
            &api,
            "db.actor.health = 0.005 return tostring(gwe.actor.state().hp)"
        ),
        "50.5"
    );
    let mut w = gwe_save::Writer::new();
    api.actor().encode_state(&mut w);
    let bytes = w.as_slice().to_vec();
    api.actor().set_hp(10.0);
    let mut r = gwe_save::Reader::new(&bytes);
    api.actor().decode_state(&mut r).expect("decode actor state");
    assert_eq!(api.actor().snapshot().hp, 50.5);
    assert_eq!(eval_str(&api, "return tostring(db.actor.health)"), "0.505");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn duplicate_ids_keep_the_first_owner_and_del_obj_unregisters_the_object() {
    let root = temp_root("owners");
    let store = Arc::new(TestStore::new());
    let shared: ScriptStoreRef = store.clone();
    let api = open_with_shim(&root, Some(shared));
    assert_eq!(
        eval_str(
            &api,
            "local unregistered = 0\n\
             class \"db_item\"(cse_alife_item)\n\
             function db_item:on_register() self.registered = true end\n\
             function db_item:on_unregister() unregistered = unregistered + 1 end\n\
             gwe.classes.register(\"cse_alife_item\", \"db_item\")\n\
             -- Two factory objects without an explicit id: own ids, own records.\n\
             local a = assert(gwe.classes.create(\"cse_alife_item\", { section = \"s1\" }))\n\
             local b = assert(gwe.classes.create(\"cse_alife_item\", { section = \"s2\" }))\n\
             db.add_obj(a)\n\
             db.add_obj(b)\n\
             local distinct = a.id ~= b.id and db.storage[a.id] ~= nil and db.storage[a.id].object == a\n\
               and db.storage[b.id] ~= nil and db.storage[b.id].object == b\n\
             db.del_obj(a)\n\
             local after_a = db.storage[a.id] == nil and db.storage[b.id] ~= nil\n\
               and db.storage[b.id].object == b and unregistered == 1\n\
             -- A second object with the same explicit id keeps the first owner.\n\
             local c = assert(gwe.classes.create(\"cse_alife_item\", { id = 900, section = \"s3\" }))\n\
             local d = assert(gwe.classes.create(\"cse_alife_item\", { id = 900, section = \"s4\" }))\n\
             db.add_obj(c)\n\
             db.storage[900].active_scheme = \"walker\"\n\
             db.add_obj(d)\n\
             local kept = db.storage[900].object == c and db.storage[900].active_scheme == \"walker\"\n\
             db.del_obj(d)\n\
             local after_d = db.storage[900] ~= nil and db.storage[900].object == c\n\
             db.del_obj(c)\n\
             local after_c = db.storage[900] == nil\n\
             -- The factory objects dropped by del_obj ran `on_unregister` (a, d, c).\n\
             return tostring(distinct) .. '/' .. tostring(after_a) .. '/' .. tostring(kept)\n\
               .. '/' .. tostring(after_d) .. '/' .. tostring(after_c) .. '/' .. unregistered\n\
               .. '/' .. tostring(b.registered)\n"
        ),
        "true/true/true/true/true/3/true"
    );
    assert!(!store.has(900));
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn stale_record_and_nested_proxy_never_reach_a_reused_id() {
    let root = temp_root("proxy-epoch");
    let store = Arc::new(TestStore::new());
    let api = open_with_shim(&root, Some(store.clone()));
    api.eval(r#"
        for i = 1, 100 do
            db.storage[9] = { enemy_id = 77, meet = { gtfo = true } }
            local stale, sub = db.storage[9], db.storage[9].meet
            db.storage[9] = { enemy_id = 99, meet = { gtfo = false } }
            stale.enemy_id = 23
            stale.meet = nil
            sub.gtfo = true
            local fresh = db.storage[9]
            assert(fresh.enemy_id == 99 and fresh.meet.gtfo == false)
            local replaced = fresh.meet
            fresh.meet = nil
            replaced.gtfo = true
            assert(gwe.script.field_get(9, "meet.gtfo") == nil)
            db.storage[9] = nil
            fresh.enemy_id = 42
            assert(gwe.script.store_count() == 0)
        end
        db.storage[9] = {enemy_id = 77}
        old = db.storage[9]
    "#).unwrap();
    assert!(store.release(9));
    api.eval("old.enemy_id = 1").unwrap();
    assert!(!store.has(9));
    assert!(store.acquire(9));
    assert!(store.set(9, "enemy_id", Some(ScriptScalar::Int(88))));
    assert!(store.set(9, "meet.gtfo", Some(ScriptScalar::Bool(false))));
    api.eval(r#"
        old.enemy_id = 23
        assert(db.storage[9].enemy_id == 88 and db.storage[9].meet.gtfo == false)
        assert(db.storage[9] ~= old)
        local count = 0
        for id, row in pairs(db.storage) do
            assert(id == 9 and row.enemy_id == 88)
            count = count + 1
        end
        assert(count == 1)
    "#).unwrap();
    assert_eq!(store.get(9, "enemy_id"), Some(ScriptScalar::Int(88)));
    assert!(store.set(12, "enemy_id", Some(ScriptScalar::Int(55))));
    api.eval("db.storage[12] = {}; assert(db.storage[12].enemy_id == 55)").unwrap();
    let _ = std::fs::remove_dir_all(&root);
}


#[test]
fn actor_v2_fractional_caps_and_non_finite_deltas_are_checked_before_mutation() {
    let root = temp_root("actor-profile");
    let store = Arc::new(TestStore::new());
    let api = open_with_shim(&root, Some(store.clone()));
    let actor = api.actor();
    let mut legacy = gwe_save::Writer::new();
    for x in [0.25, 0.5, 0.25, 0.5] { legacy.f32(x); }
    legacy.u32(1);
    legacy.u32(50);
    actor.decode_state(&mut gwe_save::Reader::new(legacy.as_slice())).unwrap();
    api.eval(r#"
        local a = gwe.actor
        local hit = 0
        gwe.events.on("player_damaged", function() hit = hit + 1 end)
        assert(a.heal(1) == 0.5 and a.change_stamina(1) == 0.5)
        for _, fn in ipairs({a.apply_damage, a.set_hp, a.change_hp, a.heal, a.change_stamina}) do
            assert(not pcall(fn, 1e100))
            assert(not pcall(fn, 0/0))
        end
        assert(not pcall(a.set_ammo, 4294967296))
        assert(not pcall(a.set_ammo, 1.5))
        assert(a.set_ammo(4294967295) == 50)
        assert(not pcall(function() db.actor.bleeding = 0/0 end))
        assert(not pcall(function() db.actor.radiation = 1.1 end))
        assert(not pcall(function() db.actor.satiety = math.huge end))
        assert(not pcall(function() db.actor.health = 1e100 end))
        assert(hit == 0 and db.actor.health == 1 and db.actor.power == 1)
        db.actor.health = -0.5
        db.actor.power = -0.25
        db.actor.radiation = 0.3
        assert(db.actor.health == 0.5 and db.actor.power == 0.75)
    "#).unwrap();
    assert_eq!(store.get(7, "bleeding"), None);
    let mut encoded = gwe_save::Writer::new();
    actor.encode_state(&mut encoded);
    let bytes = encoded.into_vec();
    let before = actor.snapshot();
    for value in [f32::NAN, f32::INFINITY, -1.0, 0.0] {
        let mut bad = bytes.clone();
        bad[4..8].copy_from_slice(&value.to_le_bytes());
        assert!(actor.decode_state(&mut gwe_save::Reader::new(&bad)).is_err());
        assert_eq!(actor.snapshot(), before);
    }
    for value in [f64::NAN, -0.1, 1.1] {
        let mut bad = bytes.clone();
        bad[28..36].copy_from_slice(&value.to_le_bytes());
        assert!(actor.decode_state(&mut gwe_save::Reader::new(&bad)).is_err());
        api.eval("assert(db.actor.radiation == 0.3)").unwrap();
    }
    actor.decode_state(&mut gwe_save::Reader::new(legacy.as_slice())).unwrap();
    api.eval("assert(db.actor.radiation == 0)").unwrap();
    actor.decode_state(&mut gwe_save::Reader::new(&bytes)).unwrap();
    api.eval("assert(db.actor.radiation == 0.3 and db.actor.power == 0.75)").unwrap();
    let _ = std::fs::remove_dir_all(root);
}
