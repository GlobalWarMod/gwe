//! Integration tests for the dialogue Lua layer (`gwe.dialogs.*`, wave 19D)
//! over a real VM (`LuaApi`), plus the guarded real GW dialogue catalog.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use gwe_lua_api::{LuaApi, LuaApiConfig, SharedDialogs, SharedInventory};

const REAL_GAME: &str = r"D:\Games\GlobalWarRust";

static SEQ: AtomicU64 = AtomicU64::new(0);

fn temp_root(tag: &str) -> PathBuf {
    let id = SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "gwe-lua-dialogs-{tag}-{}-{id}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("gamedata").join("scripts")).expect("mkdir");
    dir
}

fn write_mod(root: &Path, name: &str, source: &str) {
    let dir = root.join("gamedata").join("scripts").join(name);
    std::fs::create_dir_all(&dir).expect("mkdir mod");
    std::fs::write(dir.join("main.lua"), source).expect("write mod");
}

/// Writes a synthetic dialogue catalog into `<root>/gamedata/configs/gameplay`.
fn write_dialogs(root: &Path, xml: &str) {
    let dir = root.join("gamedata").join("configs").join("gameplay");
    std::fs::create_dir_all(&dir).expect("mkdir gameplay");
    std::fs::write(dir.join("dialogs_test.xml"), xml).expect("write dialogs");
}

fn eval_str(api: &LuaApi, source: &str) -> String {
    api.eval(source)
        .unwrap_or_else(|e| panic!("eval `{source}`: {e}"))
        .as_str()
        .unwrap_or_default()
        .to_owned()
}

fn eval_int(api: &LuaApi, source: &str) -> i64 {
    api.eval(source)
        .unwrap_or_else(|e| panic!("eval `{source}`: {e}"))
        .as_i64()
        .unwrap_or_else(|| panic!("eval `{source}` did not return an integer"))
}

const BRANCH_XML: &str = r#"<game_dialogs>
    <dialog id="trader">
        <precondition>xr_conditions.same_faction</precondition>
        <phrase_list>
            <phrase id="0">
                <text>trader_0</text>
                <action>dialogs.on_open</action>
                <next>1</next>
                <next>2</next>
                <next>3</next>
            </phrase>
            <phrase id="1">
                <text>trader_trade</text>
                <give_info>asked_trade</give_info>
                <action>dialogs.open_trade</action>
            </phrase>
            <phrase id="2">
                <has_info>met_trader</has_info>
                <dont_has_info>already_asked</dont_has_info>
                <text>trader_quest</text>
                <give_info>quest_taken</give_info>
                <next>4</next>
            </phrase>
            <phrase id="3">
                <precondition>dialogs.has_special_task</precondition>
                <text>trader_special</text>
            </phrase>
            <phrase id="4">
                <text>trader_bye</text>
            </phrase>
        </phrase_list>
    </dialog>
    <dialog id="dynamic_only">
        <init_func>dialog_manager.build_dynamic</init_func>
    </dialog>
    <dialog id="expr_dialog">
        <phrase_list>
            <phrase id="0"><text>0</text><next>1</next><next>2</next></phrase>
            <phrase id="1">
                <cond>{actor_has_money(100)}</cond>
                <text>1</text>
                <action>{actor_add_money(50)}</action>
            </phrase>
            <phrase id="2">
                <cond>{actor_has_item(bread, 1)}</cond>
                <text>2</text>
            </phrase>
        </phrase_list>
    </dialog>
</game_dialogs>"#;

fn api_with_branch(tag: &str) -> (LuaApi, PathBuf) {
    let root = temp_root(tag);
    write_dialogs(&root, BRANCH_XML);
    let api = LuaApi::open(&root, LuaApiConfig::new()).expect("open LuaApi");
    (api, root)
}

#[test]
fn list_has_and_available_report_the_catalog() {
    let (api, root) = api_with_branch("catalog");
    assert_eq!(eval_int(&api, "return #gwe.dialogs.list()"), 3);
    assert_eq!(
        eval_str(&api, "local l = gwe.dialogs.list() return l[1] .. ',' .. l[3]"),
        "dynamic_only,trader"
    );
    assert_eq!(eval_int(&api, "if gwe.dialogs.has('trader') then return 1 else return 0 end"), 1);
    assert_eq!(eval_int(&api, "if gwe.dialogs.has('nope') then return 1 else return 0 end"), 0);

    // The dialog-level precondition is a script predicate: unregistered -> not
    // available with the predicate_unknown reason.
    assert_eq!(
        eval_str(
            &api,
            "local ok, reasons = gwe.dialogs.available('trader') \
             return tostring(ok) .. ':' .. tostring(reasons[1])"
        ),
        "false:predicate_unknown:xr_conditions.same_faction"
    );
    assert_eq!(
        eval_int(
            &api,
            "gwe.dialogs.register_predicate('xr_conditions.same_faction', function() return true end) \
             local ok = gwe.dialogs.available('trader') return ok and 1 or 0"
        ),
        1
    );
    // Unknown dialog: false + unknown_dialog reason (no error, no panic).
    assert_eq!(
        eval_str(
            &api,
            "local ok, reasons = gwe.dialogs.available('ghost') \
             return tostring(ok) .. ':' .. tostring(reasons[1])"
        ),
        "false:unknown_dialog:ghost"
    );
    // Profile check: an unknown profile is reported.
    assert_eq!(
        eval_str(
            &api,
            "local ok, reasons = gwe.dialogs.available('trader', 'no_such_profile') \
             return tostring(ok) .. ':' .. tostring(reasons[1])"
        ),
        "false:profile_unknown:no_such_profile"
    );
    // Argument errors are raised from the prelude.
    assert_eq!(
        eval_int(&api, "local ok = pcall(gwe.dialogs.has, '') return ok and 1 or 0"),
        0
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn open_walks_replies_selects_and_finishes() {
    let (api, root) = api_with_branch("walk");
    // A Lua action hook records calls and errors; the predicate answers true.
    let result = api
        .eval(
            r#"
            local mod = { actions = {}, errors = 0 }
            gwe.dialogs.register_predicate('xr_conditions.same_faction', function(ctx)
                return ctx.dialog == 'trader'
            end)
            gwe.dialogs.register_predicate('dialogs.has_special_task', function() return false end)
            gwe.dialogs.register_action('dialogs.on_open', function(ctx)
                mod.actions[#mod.actions + 1] = ctx.name .. '@' .. tostring(ctx.phrase)
            end)
            gwe.dialogs.register_action('dialogs.open_trade', function(ctx)
                mod.actions[#mod.actions + 1] = ctx.name .. '@' .. tostring(ctx.phrase)
            end)
            gwe.dialogs.set_info('met_trader', true)

            local state, err = gwe.dialogs.open('trader')
            assert(state, 'open failed: ' .. tostring(err))
            assert(state.id == 'trader', 'id')
            assert(state.phrase == '0', 'phrase 0')
            assert(state.text == 'trader_0', 'text 0')
            assert(#state.replies == 3, '3 replies, got ' .. #state.replies)
            assert(state.replies[1].index == 0, 'reply index 0')
            assert(state.replies[1].available == true, 'reply 0 available')
            assert(state.replies[1].text == 'trader_trade', 'reply 0 text')
            assert(state.replies[2].available == true, 'reply 1 available')
            assert(state.replies[3].available == false, 'reply 2 blocked')
            assert(state.replies[3].reason == 'predicate_false:dialogs.has_special_task',
                   'reason: ' .. tostring(state.replies[3].reason))
            assert(#state.replies[3].blocked_by == 1, 'blocked_by')

            -- Unavailable reply: nil, err; the state does not change.
            local bad, bad_err = gwe.dialogs.select(2)
            assert(bad == nil, 'blocked reply must fail')
            assert(type(bad_err) == 'string' and bad_err:find('not available'), 'err text: ' .. tostring(bad_err))
            local same = gwe.dialogs.current()
            assert(same.phrase == '0', 'state unchanged')

            -- Out of range index.
            local oor, oor_err = gwe.dialogs.select(9)
            assert(oor == nil and type(oor_err) == 'string', 'out of range')

            -- Select reply 1 ('trader_quest'): gives info + has a follow-up.
            local step = assert(gwe.dialogs.select(1))
            assert(step.phrase == '2', 'step phrase')
            assert(step.text == 'trader_quest', 'step text')
            assert(step.finished == false, 'not finished')
            assert(#step.actions == 0, 'no script actions on phrase 2')
            assert(gwe.dialogs.has_info('quest_taken') == true, 'give_info ran')

            local cur = gwe.dialogs.current()
            assert(cur.phrase == '2' and #cur.replies == 1, 'phrase 2 replies')
            assert(cur.replies[1].available == true, 'follow-up available')

            -- Say the final phrase: the dialog ends.
            local last = assert(gwe.dialogs.select(0))
            assert(last.phrase == '4', 'last phrase')
            assert(last.finished == true, 'finished')
            assert(last.finish_reason == 'no_replies', 'reason: ' .. tostring(last.finish_reason))
            assert(gwe.dialogs.current().finished == true, 'current finished')

            -- Selecting after the end fails.
            local done, done_err = gwe.dialogs.select(0)
            assert(done == nil and done_err:find('finished'), 'finished err: ' .. tostring(done_err))

            local info = gwe.dialogs.info()
            assert(info.dialog == 'trader', 'info dialog')
            assert(info.phrase == '4', 'info phrase')
            assert(info.finished == true, 'info finished')
            assert(info.finish_reason == 'no_replies', 'info reason')
            assert(info.steps == 3, 'steps: ' .. tostring(info.steps))
            assert(tostring(info.infos[1]):find('quest_taken') or info.infos[2] == 'quest_taken', 'infos list')
            assert(#info.predicates == 2, 'registered predicates')
            assert(#info.actions == 2, 'registered actions')
            assert(#info.events > 0, 'events log')
            assert(#mod.actions >= 1, 'action hook ran')
            assert(mod.actions[1] == 'dialogs.on_open@0', 'action ctx: ' .. tostring(mod.actions[1]))
            assert(gwe.dialogs.close() == true, 'close')
            assert(gwe.dialogs.close() == false, 'second close')
            assert(gwe.dialogs.current() == nil, 'closed')
            return 'ok'
            "#,
        )
        .unwrap_or_else(|e| panic!("walk failed: {e}"));
    assert_eq!(result.as_str(), Some("ok"));
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn dialog_actions_run_and_unknown_ones_are_logged() {
    let (api, root) = api_with_branch("actions");
    let out = api
        .eval(
            r#"
            local opened = 0
            gwe.dialogs.register_action('dialogs.on_open', function() opened = opened + 1 end)
            -- dialogs.open_trade stays unregistered: the engine log records ok=false
            local state = assert(gwe.dialogs.open('trader'))
            assert(opened == 1, 'registered action ran')
            local step = assert(gwe.dialogs.select(0))
            assert(step.phrase == '1', 'phrase 1')
            assert(step.finished == true, 'phrase 1 has no next links')
            assert(gwe.dialogs.has_info('asked_trade') == true, 'give_info')
            local info = gwe.dialogs.info()
            local unknown = 0
            for _, line in ipairs(info.events) do
                if line:find('dialogs.open_trade', 1, true) and line:find('ok=false', 1, true) then
                    unknown = unknown + 1
                end
            end
            assert(unknown >= 1, 'unregistered action logged as ok=false')
            assert(#info.errors == 0, 'no hook errors')
            return 'ok'
            "#,
        )
        .unwrap_or_else(|e| panic!("actions failed: {e}"));
    assert_eq!(out.as_str(), Some("ok"));
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn unknown_dialog_and_dynamic_dialog_errors_do_not_panic() {
    let (api, root) = api_with_branch("errors");
    let out = api
        .eval(
            r#"
            local state, err = gwe.dialogs.open('no_such_dialog')
            assert(state == nil and type(err) == 'string' and err:find("unknown dialog"), 'unknown: ' .. tostring(err))
            -- A dynamic `init_func` dialog has no static phrase "0".
            local dyn, dyn_err = gwe.dialogs.open('dynamic_only')
            assert(dyn == nil and type(dyn_err) == 'string', 'dynamic must fail cleanly')
            assert(dyn_err:find('start phrase'), 'dynamic err: ' .. tostring(dyn_err))
            assert(gwe.dialogs.current() == nil, 'nothing opened')
            -- Argument errors from the prelude.
            local ok1 = pcall(gwe.dialogs.open, '')
            local ok2 = pcall(gwe.dialogs.select, -1)
            local ok3 = pcall(gwe.dialogs.select, 1.5)
            assert(not ok1 and not ok2 and not ok3, 'argument errors')
            -- Events that never ran a dialog leave the VM alive.
            assert(gwe.dialogs.info().dialog == nil, 'no active dialog')
            return 'ok'
            "#,
        )
        .unwrap_or_else(|e| panic!("errors failed: {e}"));
    assert_eq!(out.as_str(), Some("ok"));
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn broken_predicate_and_action_functions_are_isolated() {
    let (api, root) = api_with_branch("hook-errors");
    let out = api
        .eval(
            r#"
            gwe.dialogs.register_predicate('xr_conditions.same_faction', function() error('boom') end)
            gwe.dialogs.register_predicate('dialogs.has_special_task', function() return true end)
            gwe.dialogs.register_action('dialogs.on_open', function() error('action boom') end)
            -- The open call must not fail because the predicate raised: it
            -- counts as false and the error is recorded.
            local state, err = gwe.dialogs.open('trader')
            assert(state, 'open failed: ' .. tostring(err))
            local info = gwe.dialogs.info()
            assert(#info.errors >= 2, 'hook errors recorded: ' .. tostring(#info.errors))
            local found_pred = false
            for _, e in ipairs(info.errors) do
                if e:find('boom', 1, true) then found_pred = true end
            end
            assert(found_pred, 'predicate error message recorded')
            assert(state.replies[3].available == true, 'healthy predicate still works')
            return 'ok'
            "#,
        )
        .unwrap_or_else(|e| panic!("hook errors failed: {e}"));
    assert_eq!(out.as_str(), Some("ok"));
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn builtin_expressions_use_the_shared_inventory() {
    let root = temp_root("expr");
    write_dialogs(&root, BRANCH_XML);
    let inventory = SharedInventory::empty();
    inventory.set_money(120);
    let api = LuaApi::open(
        &root,
        LuaApiConfig::new().with_inventory(inventory.clone()),
    )
    .expect("open LuaApi");
    let out = api
        .eval(
            r#"
            local state = assert(gwe.dialogs.open('expr_dialog'))
            assert(#state.replies == 2, 'two replies')
            assert(state.replies[1].available == true, 'money 120 >= 100')
            assert(state.replies[2].available == false, 'no bread yet')
            assert(state.replies[2].reason == 'expr_false:actor_has_item(bread, 1)',
                   'reason: ' .. tostring(state.replies[2].reason))
            -- Selecting the money branch adds 50 RUB through the shared wallet.
            local step = assert(gwe.dialogs.select(0))
            assert(step.finished == true, 'expr phrase has no next links')
            return gwe.inventory.money()
            "#,
        )
        .unwrap_or_else(|e| panic!("expr failed: {e}"));
    assert_eq!(out.as_i64(), Some(170), "money 120 + 50 via the dialog action");
    assert_eq!(inventory.money(), 170);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn module_unload_and_reload_drop_registered_hooks() {
    let root = temp_root("hooks");
    write_dialogs(&root, BRANCH_XML);
    let mod_source = |tag: &str| {
        format!(
            r#"
            local mod = {{}}
            function mod.on_load()
                gwe.dialogs.register_predicate('mod.only_pred', function() return true end)
                gwe.dialogs.register_action('mod.only_act', function() end)
                gwe.log('{tag}')
            end
            return mod
            "#
        )
    };
    write_mod(&root, "dlg_mod", &mod_source("v1"));
    let api = LuaApi::open(&root, LuaApiConfig::new()).expect("open LuaApi");
    api.load_module_vfs("dlg_mod", "scripts/dlg_mod/main.lua")
        .expect("load module");
    assert_eq!(
        api.dialogs().predicates(),
        vec!["mod.only_pred".to_string()],
        "predicate registered by the module"
    );
    assert_eq!(
        api.dialogs().actions(),
        vec!["mod.only_act".to_string()]
    );
    assert_eq!(
        eval_int(
            &api,
            "local n = 0 for _ in pairs(gwe.dialogs._predicates) do n = n + 1 end return n"
        ),
        1
    );

    // Unload: registry and Lua-side tables are cleaned.
    api.unload_module("dlg_mod").expect("unload");
    assert!(api.dialogs().predicates().is_empty(), "predicates dropped");
    assert!(api.dialogs().actions().is_empty(), "actions dropped");
    assert_eq!(
        eval_int(
            &api,
            "local n = 0 for _ in pairs(gwe.dialogs._predicates) do n = n + 1 end \
             for _ in pairs(gwe.dialogs._actions) do n = n + 1 end return n"
        ),
        0
    );

    // Reload with a version that registers nothing: the old hook is dropped.
    api.load_module_vfs("dlg_mod", "scripts/dlg_mod/main.lua")
        .expect("load module again");
    write_mod(
        &root,
        "dlg_mod",
        "local mod = {}\nfunction mod.on_load() gwe.log('v2') end\nreturn mod\n",
    );
    api.reload_module_vfs("dlg_mod", "scripts/dlg_mod/main.lua")
        .expect("reload");
    assert!(api.dialogs().predicates().is_empty(), "reload dropped the old hook");
    assert_eq!(
        eval_int(
            &api,
            "local n = 0 for _ in pairs(gwe.dialogs._predicates) do n = n + 1 end return n"
        ),
        0
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn missing_catalog_is_an_empty_database() {
    let root = temp_root("missing");
    let api = LuaApi::open(&root, LuaApiConfig::new()).expect("open LuaApi");
    assert_eq!(eval_int(&api, "return #gwe.dialogs.list()"), 0);
    assert_eq!(
        eval_int(&api, "if gwe.dialogs.has('anything') then return 1 else return 0 end"),
        0
    );
    let out = api
        .eval(
            r#"
            local state, err = gwe.dialogs.open('anything')
            assert(state == nil and type(err) == 'string', 'empty db must not panic')
            local info = gwe.dialogs.info()
            assert(info.loaded == true, 'info reports the load attempt')
            assert(info.dialogs == 0, 'no dialogs')
            return 'ok'
            "#,
        )
        .unwrap_or_else(|e| panic!("missing catalog failed: {e}"));
    assert_eq!(out.as_str(), Some("ok"));
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn shared_dialogs_rust_api_matches_the_lua_layer() {
    // The application UI drives the same state through the Rust API.
    let root = temp_root("rust-api");
    write_dialogs(&root, BRANCH_XML);
    let inventory = SharedInventory::empty();
    let dialogs = SharedDialogs::from_root(&root, inventory);
    assert!(!dialogs.is_loaded(), "lazy: nothing read yet");
    assert_eq!(dialogs.dialog_count(), 3);
    assert!(dialogs.is_loaded());
    let reasons = dialogs.available("trader", None);
    assert_eq!(
        reasons,
        vec!["predicate_unknown:xr_conditions.same_faction".to_string()]
    );
    let snapshot = dialogs.open("trader").expect("open");
    assert_eq!(snapshot.phrase, "0");
    assert_eq!(snapshot.replies.len(), 3);
    assert!(snapshot.replies[0].available);
    assert!(!snapshot.replies[2].available);
    assert_eq!(
        snapshot.replies[2].reason(),
        Some("predicate_unknown:dialogs.has_special_task")
    );
    // Reply 0 leads to phrase 1, which finishes the dialog and gives an info.
    let step = dialogs.select(0).expect("select");
    assert_eq!(step.phrase, "1");
    assert!(step.finished);
    assert!(dialogs.has_info("asked_trade"));
    assert!(dialogs.events().iter().any(|e| e.contains("info:trader:1:asked_trade=true")));
    assert!(dialogs.close());
    assert!(dialogs.current().is_none());
    let _ = std::fs::remove_dir_all(&root);
}

// ---------------------------------------------------------------------------
// Real GW dialogue catalog (guarded by the game directory presence)
// ---------------------------------------------------------------------------

fn real_game() -> Option<PathBuf> {
    let p = Path::new(REAL_GAME);
    if p.join("gamedata").join("configs").join("gameplay").is_dir() {
        Some(p.to_path_buf())
    } else {
        None
    }
}

#[test]
fn real_catalog_loads_and_the_arena_branch_walks() {
    let Some(game) = real_game() else {
        eprintln!("skipping: {REAL_GAME} is not available");
        return;
    };
    let api = LuaApi::open(&game, LuaApiConfig::new()).expect("open LuaApi on the real root");
    let out = api
        .eval(
            r#"
            local ids = gwe.dialogs.list()
            assert(#ids >= 800, 'dialogs: ' .. #ids)
            assert(gwe.dialogs.has('bar_arena_man_job'), 'arena dialog present')

            -- bar_arena_man_job: phrase 0 with 8 replies; only the first one is
            -- available without info flags.
            local ok, reasons = gwe.dialogs.available('bar_arena_man_job')
            assert(ok == true, 'arena dialog available: ' .. tostring(reasons and reasons[1]))
            local state = assert(gwe.dialogs.open('bar_arena_man_job'))
            assert(state.text == 'bar_arena_man_job_0', 'phrase text: ' .. tostring(state.text))
            assert(#state.replies == 8, '8 replies: ' .. #state.replies)
            assert(state.replies[1].available == true, 'first reply available')
            assert(state.replies[1].text == 'bar_arena_man_job_11', 'reply text')
            local blocked = 0
            for i = 2, #state.replies do
                if not state.replies[i].available then
                    blocked = blocked + 1
                    assert(state.replies[i].reason:find('has_info:', 1, true), 'blocked reason')
                end
            end
            assert(blocked == 7, 'blocked replies: ' .. blocked)

            -- Reply 0 says phrase 11, which offers "Я готов." / "Я не готов.".
            local step = assert(gwe.dialogs.select(0))
            assert(step.phrase == '11', 'phrase 11: ' .. tostring(step.phrase))
            local cur = gwe.dialogs.current()
            assert(#cur.replies == 2, 'two fight replies')
            assert(cur.replies[1].text == 'bar_arena_man_job_111', 'ready text')
            assert(cur.replies[2].text == 'bar_arena_man_job_112', 'not ready text')

            -- Taking the fight gives the arena info portions and ends the dialog.
            local last = assert(gwe.dialogs.select(0))
            assert(last.finished == true, 'finished')
            assert(gwe.dialogs.has_info('bar_arena_fight_1') == true, 'info given')
            assert(gwe.dialogs.has_info('bar_arena_fight') == true, 'info given 2')
            local info = gwe.dialogs.info()
            assert(info.load_ms >= 0, 'load_ms')
            assert(info.dialogs >= 800, 'db dialogs: ' .. tostring(info.dialogs))
            assert(info.phrases >= 4300, 'db phrases: ' .. tostring(info.phrases))
            assert(info.errors_total == 0, 'no parser errors: ' .. tostring(info.errors_total))
            return info.dialogs .. '/' .. info.phrases .. '/' .. info.replies
            "#,
        )
        .unwrap_or_else(|e| panic!("real catalog failed: {e}"));
    let text = out.as_str().unwrap_or_default().to_owned();
    eprintln!("real GW dialog catalog: dialogs/phrases/replies = {text}");
    let parts: Vec<i64> = text
        .split('/')
        .filter_map(|p| p.parse::<i64>().ok())
        .collect();
    assert_eq!(parts.len(), 3, "counter summary: {text}");
    assert!(parts[0] >= 800);
    assert!(parts[1] >= 4300);
    assert!(parts[2] >= 4700);
}

#[test]
fn real_spawn_trader_branch_uses_lua_predicates_and_actions() {
    let Some(game) = real_game() else {
        eprintln!("skipping: {REAL_GAME} is not available");
        return;
    };
    let api = LuaApi::open(&game, LuaApiConfig::new()).expect("open LuaApi on the real root");
    let out = api
        .eval(
            r#"
            local names = {
                'xr_conditions.sameFaction',
                'dialogs_axr_companion.is_non_story',
                'dialogs_axr_companion.is_not_actor_companion',
                'dialogs_axr_companion.is_actor_friend',
                'dialogs_axr_companion.is_room_in_actor_squad',
                'dialogs_axr_companion.is_not_hostage_task_giver',
                'dialogs_spawn_trader_on_smart.is_squad_camping',
                'dialogs_spawn_trader_on_smart.is_non_unique_smart',
                'dialogs_spawn_trader_on_smart.is_not_lair',
                'xr_conditions.is_squad_commander',
                'dialogs_spawn_trader_on_smart.has_money_for_trader',
                'dialogs_spawn_trader_on_smart.smart_has_not_trader',
                'dialogs_spawn_trader_on_smart.smart_has_not_mechanic',
            }
            local asked = {}
            for _, name in ipairs(names) do
            gwe.dialogs.register_predicate(name, function(ctx)
                    asked[#asked + 1] = ctx.name
                    return true
                end)
            end
            local spawned = 0
            gwe.dialogs.register_action('dialogs_spawn_trader_on_smart.allow_spawn_tarder_for_smart',
                function(ctx) spawned = spawned + 1 end)

            -- Every dialog-level precondition is a registered Lua predicate now.
            local ok, reasons = gwe.dialogs.available('dialogs_spawn_trader')
            assert(ok == true, 'available with predicates: ' .. tostring(reasons and reasons[1]))

            local state = assert(gwe.dialogs.open('dialogs_spawn_trader'))
            assert(state.replies[1].phrase == '1', 'phrase 1')
            assert(#asked >= 10, 'predicates evaluated: ' .. #asked)
            assert(gwe.dialogs.select(state.replies[1].index).phrase == '1', 'said phrase 1')
            local cur = gwe.dialogs.current()
            assert(#cur.replies == 2, 'two offers: ' .. #cur.replies)
            assert(cur.replies[1].phrase == '11' and cur.replies[2].phrase == '12', 'offer ids')
            assert(cur.replies[1].available and cur.replies[2].available, 'both offers')
            -- Trader offer -> price -> accept: the Lua action fires.
            assert(gwe.dialogs.select(cur.replies[1].index).phrase == '11', 'trade offer')
            local answer = gwe.dialogs.current()
            assert(answer.replies[1].phrase == '21', 'answer 21')
            assert(gwe.dialogs.select(answer.replies[1].index).phrase == '21', 'npc price')
            local decision = gwe.dialogs.current()
            assert(decision.replies[1].phrase == '31', 'accept 31')
            assert(decision.replies[2].phrase == '44', 'reject 44')
            local step = assert(gwe.dialogs.select(decision.replies[1].index))
            assert(step.phrase == '31', 'phrase 31')
            assert(step.text == 'dialogs_spawn_trader_accept', 'accept text')
            assert(step.finished == true, 'finished')
            assert(spawned == 1, 'action fired: ' .. spawned)
            assert(#asked >= 10, 'predicates still evaluated')
            return 'ok'
            "#,
        )
        .unwrap_or_else(|e| panic!("spawn trader branch failed: {e}"));
    assert_eq!(out.as_str(), Some("ok"));
}

#[test]
fn extreme_money_actions_are_refused_without_panicking() {
    let root = temp_root("extreme-money");
    write_dialogs(
        &root,
        r#"<game_dialogs>
        <dialog id="extreme">
            <phrase_list>
                <phrase id="0">
                    <text>0</text>
                    <action>{actor_add_money(-9223372036854775808)}</action>
                    <action>{actor_take_money(-9223372036854775808)}</action>
                    <action>{actor_add_money(9223372036854775807)}</action>
                </phrase>
            </phrase_list>
        </dialog>
    </game_dialogs>"#,
    );
    let inventory = SharedInventory::empty();
    inventory.set_money(100);
    let api = LuaApi::open(
        &root,
        LuaApiConfig::new().with_inventory(inventory.clone()),
    )
    .expect("open LuaApi");
    let out = api
        .eval(
            r#"
            local state, err = gwe.dialogs.open('extreme')
            assert(not state and err:find('transaction'))
            return gwe.inventory.money()
            "#,
        )
        .unwrap_or_else(|e| panic!("extreme money actions panicked/failed: {e}"));
    // One rejected debit rolls back the full step, including later credits.
    assert_eq!(out.as_i64(), Some(100));
    assert_eq!(inventory.money(), 100);
    let _ = std::fs::remove_dir_all(&root);
}


#[test]
fn paid_reply_is_atomic_and_uses_the_shown_revision_and_action_arguments() {
    let root = temp_root("exchange");
    write_dialogs(&root, r#"<game_dialogs>
      <dialog id="shop"><phrase_list>
        <phrase id="0"><text>buy</text><next>1</next></phrase>
        <phrase id="1"><text>paid</text><give_info>received</give_info>
          <action>{actor_take_money(60)}</action><action>{actor_give_item(bread)}</action>
          <action>{actor_take_money(40)}</action><action>{actor_take_item(ticket)}</action>
          <action>{=shop.done(bread,1)}</action>
        </phrase>
      </phrase_list></dialog></game_dialogs>"#);
    let api = LuaApi::open(&root, LuaApiConfig::new()).unwrap();
    let inv = api.inventory();
    inv.set_money(100);
    api.eval(r#"
        d = gwe.dialogs
        calls = 0
        d.register_action("shop.done", function(ctx)
            assert(ctx.dialog == "shop" and ctx.phrase == "1")
            assert(ctx.args[1] == "bread" and ctx.args[2] == "1")
            calls = calls + 1
        end)
        shown = assert(d.open("shop"))
    "#).unwrap();
    let revision = inv.revision();
    api.eval("assert(not d.select(0, shown.revision))").unwrap();
    assert_eq!(inv.money(), 100);
    assert_eq!(inv.revision(), revision);
    inv.add("ticket", 1);
    inv.set_money(99);
    api.eval("assert(not d.select(0, shown.revision))").unwrap();
    assert_eq!(inv.money(), 99);
    assert_eq!(inv.count("ticket"), 1);
    assert_eq!(inv.count("bread"), 0);
    assert!(!api.dialogs().has_info("received"));
    inv.set_money(100);
    api.eval(r#"
        assert(calls == 0)
        assert(d.select(0, shown.revision))
        assert(calls == 1, table.concat(d.info().errors, ";"))
        assert(not d.select(0, shown.revision))
        assert(d.open("shop"))
        assert(not d.select(0, shown.revision))
        assert(calls == 1)
    "#).unwrap();
    assert_eq!(inv.money(), 0);
    assert_eq!(inv.count("bread"), 1);
    assert_eq!(inv.count("ticket"), 0);
    assert!(api.dialogs().has_info("received"));
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn malformed_prices_and_quantities_never_grant_a_reward() {
    let root = temp_root("bad-amounts");
    let mut xml = String::from("<game_dialogs>");
    let bad = [
        "actor_take_money(-5)", "actor_take_money(nan)", "actor_take_money(1,2)",
        "actor_take_item(bread,0)", "actor_take_item(bread,)", "actor_give_item(bread,no)",
        "actor_give_item(bread,4294967296)", "actor_give_item(,3)", "actor_add_money(9223372036854775807)",
    ];
    for (i, action) in bad.iter().enumerate() {
        xml.push_str(&format!(r#"<dialog id="bad{i}"><phrase_list><phrase id="0"><text>trade</text>
           <give_info>paid</give_info><action>{{{action}}}</action><action>{{actor_give_item(gift)}}</action>
           </phrase></phrase_list></dialog>"#));
    }
    write_dialogs(&root, &(xml + "</game_dialogs>"));
    let api = LuaApi::open(&root, LuaApiConfig::new()).unwrap();
    api.inventory().set_money(100);
    api.inventory().add("bread", 3);
    for (i, action) in bad.iter().enumerate() {
        assert!(api.dialogs().open(&format!("bad{i}")).is_err(), "{action}");
        assert_eq!(api.inventory().money(), 100);
        assert_eq!(api.inventory().count("bread"), 3);
        assert_eq!(api.inventory().count("gift"), 0);
        assert!(!api.dialogs().has_info("paid"));
    }
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn predicates_cannot_retarget_the_session() {
    let root = temp_root("nested");
    write_dialogs(&root, r#"<game_dialogs>
        <dialog id="a"><phrase_list>
          <phrase id="0"><text>A</text><next>1</next></phrase>
          <phrase id="1"><text>A1</text><precondition>x.check</precondition><give_info>a1</give_info></phrase>
        </phrase_list></dialog>
        <dialog id="b"><phrase_list>
          <phrase id="0"><text>B</text><next>1</next></phrase>
          <phrase id="1"><text>B1</text><give_info>b1</give_info></phrase>
        </phrase_list></dialog>
    </game_dialogs>"#);
    let api = LuaApi::open(&root, LuaApiConfig::new()).unwrap();
    api.eval(r#"
        local d = gwe.dialogs
        local n = 0
        d.register_predicate("x.check", function()
            n = n + 1
            if n > 1 then
                assert(d.current().id == "a")
                assert(not d.close() and not d.open("b") and not d.select(0))
            end
            return true
        end)
        local shown = assert(d.open("a"))
        assert(d.select(0, shown.revision))
        assert(n == 2 and d.has_info("a1") and not d.has_info("b1"))
    "#).unwrap();
    let _ = std::fs::remove_dir_all(root);
}


#[test]
fn dialog_history_is_bounded_and_changed_graph_does_not_execute_old_indices() {
    let root = temp_root("restore");
    let xml = format!(r#"<game_dialogs>
        <dialog id="loop"><phrase_list>
          <phrase id="0"><text>repeat</text><next>0</next><next>1</next><next>2</next></phrase>
          <phrase id="1"><text>locked</text><has_info>{}</has_info></phrase>
          <phrase id="2"><text>take</text><action>{{actor_give_item(gift)}}</action></phrase>
        </phrase_list></dialog>
    </game_dialogs>"#, "ы".repeat(124));
    write_dialogs(&root, &xml);
    let inv = SharedInventory::empty();
    let d = SharedDialogs::from_root(&root, inv.clone());
    d.set_info("earned", true);
    d.open("loop").unwrap();
    for _ in 0..500 { d.select(0).unwrap(); }
    assert!(d.events().len() <= 1024);
    let shown = d.current().unwrap();
    assert!(shown.replies[1].reason().unwrap().len() <= 256);
    let mut w = gwe_save::Writer::new();
    d.encode_state(&mut w);
    let bytes = w.into_vec();
    let same = SharedDialogs::from_root(&root, inv.clone());
    same.decode_state(&mut gwe_save::Reader::new(&bytes)).unwrap();
    assert!(same.current().is_some());
    assert!(same.select_presented(2, shown.revision).is_err());
    let mut legacy = gwe_save::Reader::new(&bytes[..bytes.len() - 8]);
    same.decode_version(&mut legacy, Some(1)).unwrap();
    assert!(same.current().is_none() && same.has_info("earned"));
    for changed in [
        xml.replace("<next>1</next><next>2</next>", "<next>2</next><next>1</next>"),
        xml.replace("(gift)", "(other)"),
        xml.replace(r#"<dialog id="loop">"#, r#"<dialog id="gone">"#),
    ] {
        write_dialogs(&root, &changed);
        let fresh = SharedDialogs::from_root(&root, inv.clone());
        fresh.decode_state(&mut gwe_save::Reader::new(&bytes)).unwrap();
        assert!(fresh.current().is_none());
        assert!(fresh.has_info("earned"));
        assert!(fresh.select(2).is_err());
        assert_eq!(inv.count("gift"), 0);
    }
    let _ = std::fs::remove_dir_all(root);
}


#[test]
fn retired_or_reused_dialog_participant_cannot_grant_rewards() {
    let root = temp_root("retire");
    write_dialogs(&root, r#"<game_dialogs>
        <dialog id="npc"><phrase_list>
          <phrase id="0"><text>start</text><next>1</next></phrase>
          <phrase id="1"><text>accept</text><give_info>reward</give_info></phrase>
        </phrase_list></dialog>
    </game_dialogs>"#);
    let api = LuaApi::open(&root, LuaApiConfig::new()).unwrap();
    api.eval("assert(not gwe.dialogs.open('npc', 7))").unwrap();
    api.world().set_name(7, "guide");
    api.eval("shown = assert(gwe.dialogs.open('npc', 7))").unwrap();
    api.retire_entity(7);
    api.world().set_name(7, "replacement");
    api.eval(r#"
        assert(not gwe.dialogs.select(0, shown.revision))
        assert(not gwe.dialogs.has_info("reward"))
        local fresh = assert(gwe.dialogs.open("npc", 7))
        assert(fresh.revision ~= shown.revision)
        assert(gwe.dialogs.select(0, fresh.revision))
        assert(gwe.dialogs.has_info("reward"))
    "#).unwrap();
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn quest_journal_survives_reload_and_turn_in_commits_once() {
    let (api, root) = api_with_branch("quest_journal");
    api.inventory().set_money(7);
    let d = api.dialogs();
    assert_eq!(eval_int(&api, r#"
        local q = gwe.quests
        assert(q.accept("visit","factory","npc:1:3","info","visited",25))
        assert(not q.accept("visit","other","exit","info","foo",500))
        assert(not q.turn_in("visit"))
        assert(q.accept("deliver","factory","trader","item","bread",11))
        assert(not q.turn_in("deliver"))
        return #q.journal()
    "#), 2);
    let snapshot = || {
        let mut w = gwe_save::Writer::new();
        d.encode_state(&mut w);
        w.into_vec()
    };
    let bytes = snapshot();
    d.reset_state();
    assert_eq!(eval_int(&api, "return #gwe.quests.journal()"), 0);
    d.decode_state(&mut gwe_save::Reader::new(&bytes)).unwrap();
    let marks = d.quest_journal(Some("factory"));
    assert_eq!(marks.len(), 2);
    assert_eq!(marks[1].target.as_deref(), Some("npc:1:3"));
    assert!(d.quest_journal(Some("other")).is_empty());
    api.inventory().add("bread", 1);
    assert_eq!(eval_int(&api, r#"
        local q = gwe.quests
        local j = q.journal()
        assert(j[1].id == "deliver" and j[1].ready)
        assert(j[2].level == "factory" and j[2].target == "npc:1:3")
        assert(not j[2].ready)
        gwe.dialogs.set_info("visited", true)
        assert(q.journal()[2].ready)
        assert(q.turn_in("visit") and q.turn_in("deliver"))
        assert(not q.turn_in("visit"))
        assert(q.accept("cancel","factory","exit","info","visited",25))
        assert(q.cancel("cancel") and not q.turn_in("cancel"))
        return #q.journal()
    "#), 3);
    assert_eq!(api.inventory().count("bread"), 0);
    assert_eq!(api.inventory().money(), 43);
    let bytes = snapshot();
    d.reset_state();
    d.decode_state(&mut gwe_save::Reader::new(&bytes)).unwrap();
    assert_eq!(eval_int(&api, r#"
        for _, task in ipairs(gwe.quests.journal()) do
            assert(task.target == nil and not task.ready)
            assert(not gwe.quests.turn_in(task.id))
        end
        return #gwe.quests.journal()
    "#), 3);
    assert_eq!(api.inventory().money(), 43);
    assert!(d.quest_journal(Some("factory")).is_empty());
    let journal = d.quest_journal(None);
    assert_eq!(journal.len(), 3);
    assert!(journal.iter().all(|entry| entry.target.is_none()));
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn quest_deadline_restores_and_wins_over_ready_turn_in() {
    let (api, root) = api_with_branch("quest_deadline");
    let dialogs = api.dialogs();
    api.inventory().set_money(0);
    api.eval(r#"
        assert(not gwe.quests.accept("timed", "a", "marker", "info", "done", 10, 1000))
    "#).unwrap();
    dialogs.advance_quest_clock(Some(20_000));
    api.eval(r#"
        local q = gwe.quests
        assert(q.accept("timed", "a", "marker", "info", "done", 10, 1000))
        assert(q.accept("advance", "b", "marker", "info", "done", 20, 2000))
        gwe.dialogs.set_info("done", true)
    "#).unwrap();
    let mut writer = gwe_save::Writer::new();
    dialogs.encode_state(&mut writer);
    dialogs.reset_state();
    dialogs.decode_state(&mut gwe_save::Reader::new(&writer.into_vec())).unwrap();
    api.eval(r#"assert(not gwe.quests.turn_in("timed"))"#).unwrap();

    dialogs.advance_quest_clock(Some(20_999));
    api.eval(r#"
        local j = gwe.quests.journal()
        assert(j[2].id == "timed" and j[2].ready and j[2].deadline_ms == "21000")
    "#).unwrap();
    dialogs.advance_quest_clock(Some(21_000));
    api.eval(r#"
        local q = gwe.quests
        local task = q.journal()[2]
        assert(task.stage == "expired" and task.target == nil and not task.ready)
        assert(not q.turn_in("timed") and not q.cancel("timed"))
        assert(q.turn_in("advance") and not q.turn_in("advance"))
    "#).unwrap();
    dialogs.advance_quest_clock(Some(30_000));
    assert_eq!(api.inventory().money(), 20);
    assert_eq!(eval_str(&api, "return gwe.quests.journal()[1].stage"), "completed");
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn quest_catalog_imports_ltx_includes_and_refuses_unsupported_behaviors() {
    let (api, root) = api_with_branch("quest_catalog");
    let config = root.join("gamedata/configs/misc");
    std::fs::create_dir_all(config.join("tasks")).unwrap();
    std::fs::write(config.join("task_manager.ltx"), "#include \"tasks\\sample.ltx\"\n").unwrap();
    std::fs::write(config.join("tasks/sample.ltx"), r#"
[visit]
title = visit_title
target = exit
condlist_0 = {+visited} complete

[dynamic]
title_functor = legacy_title
target_functor = legacy_target
condlist_0 = {=predicate()} complete
on_complete = %=legacy_reward%
"#).unwrap();
    api.eval(r#"
        local q = gwe.quests
        local entries = q.catalog()
        assert(#entries == 2)
        assert(entries[1].id == "dynamic" and not entries[1].supported)
        assert(entries[1].target_functor == "legacy_target")
        assert(entries[2].id == "visit" and entries[2].supported)
        assert(not q.accept_catalog("dynamic", "factory", "exit"))
        assert(q.accept_catalog("VISIT", "factory", entries[2].target))
        assert(q.journal()[1].title == "visit_title")
        assert(not q.turn_in("visit"))
        gwe.dialogs.set_info("visited", true)
        assert(q.turn_in("visit"))
        assert(not q.turn_in("visit"))
    "#).unwrap();
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn quest_catalog_imports_real_global_war_tasks_when_installed() {
    let root = [Path::new(REAL_GAME), Path::new(r"C:\Games\stalker\GW\GlobalWar")]
        .into_iter().find(|root| root.join("gamedata/configs/misc/task_manager.ltx").is_file());
    let Some(root) = root else { return };
    let api = LuaApi::open(root, LuaApiConfig::default()).unwrap();
    let coverage = eval_str(&api, r#"
        local entries = gwe.quests.catalog()
        assert(#entries >= 100)
        local found, supported = false, 0
        for _, task in ipairs(entries) do
            if task.supported then supported = supported + 1 end
            if task.id == "warlab_kill_crazy_entity" then
                found = task.title == "warlab_kill_crazy_entity_title" and task.supported
            end
        end
        assert(found and supported >= 16 and supported < #entries)
        local q, d = gwe.quests, gwe.dialogs
        assert(q.accept_catalog("warlab_kill_crazy_entity", "warlab"))
        assert(#q.markers("warlab") == 0)
        d.set_info("warlab_kill_crazy_entity_task_started", true)
        local marker = q.markers("warlab")[1]
        assert(marker.target == "warlab_invisible_stalker")
        assert(marker.descr == "warlab_kill_crazy_entity_1")
        d.set_info("warlab_main_polter_scene_start", true)
        marker = q.markers("warlab")[1]
        assert(marker.target == "warlab_main_poltergeist_1")
        assert(marker.descr == "warlab_kill_crazy_entity_2")
        d.set_info("warlab_main_polter_dead", true)
        assert(q.turn_in("warlab_kill_crazy_entity"))
        assert(not q.turn_in("warlab_kill_crazy_entity"))
        return ("%d/%d"):format(supported, #entries)
    "#);
    eprintln!("Global War LTX quest support: {coverage}");

    api.inventory().add("main_story_1_quest_case", 1);
    api.eval(r#"
        local q, d = gwe.quests, gwe.dialogs
        assert(q.accept_catalog("main_1_search_agr_ug", "l03_agroprom"))
        d.set_info("main_1_search_agr_ug_task_done", true)
        d.set_info("main_2_search_labx18_task_done", true)
        d.set_info("main_3_search_labx16_task_done", true)
        d.set_info("main_4_search_labx10_task_done", true)
        d.set_info("main_5_search_labx8_task_done", true)
        d.set_info("main_6_search_jup_ug_task_done", true)
        d.set_info("main_7_search_mon_con_task_done", true)
        assert(q.turn_in("main_1_search_agr_ug"))
        assert(not q.turn_in("main_1_search_agr_ug"))
        assert(d.has_info("main_1_search_agr_ug_task_done"))
        assert(not d.has_info("warlab_password_info"))
        assert(#q.journal() == 2)
    "#).unwrap();
    assert_eq!(api.inventory().count("main_story_1_quest_case"), 1);
}


#[test]
fn catalog_conditions_and_effects_are_transactional_and_project_active_markers() {
    let (api, root) = api_with_branch("quest_catalog_effects");
    let config = root.join("gamedata/configs/misc");
    std::fs::create_dir_all(&config).unwrap();
    std::fs::write(config.join("task_manager.ltx"), r#"
[effects]
title = effects_title
descr = effects_descr
icon = effects_icon
target = exit
on_init = %+started%
condlist_0 = {+started -blocked =actor_has_item_count(bread:2)} complete %+branch%, {+failed} fail
on_complete = %+done =reward_money(30) =remove_item(bread:3)%
on_fail = %-started +failure%
reward_money = 5
reward_item = medkit

[cancel_task]
target = store
condlist_0 = {+done} complete
on_cancel = {+started} %+cancelled%, %+cancel_fallback%

[unsupported]
target = store
condlist_0 = {+done} complete
on_complete = {+started} %=unavailable_effect()%, %+done%

[timed_task]
target = exit
condlist_0 = {+done} complete
on_fail = %+expired%
"#).unwrap();
    api.dialogs().advance_quest_clock(Some(20_000));
    api.inventory().add("bread", 2);
    api.eval(r#"
        local q, d = gwe.quests, gwe.dialogs
        assert(q.accept_catalog("effects", "factory"))
        assert(q.accept_catalog("cancel_task", "another_level"))
        assert(not q.accept_catalog("unsupported", "another_level"))
        assert(q.accept_catalog("timed_task", "factory", nil, 100))
        assert(d.has_info("started") and #q.markers("unknown") == 0)
        local m = q.markers("factory")
        assert(#m == 2 and m[1].target == "exit" and m[1].icon == "effects_icon")
        assert(m[1].descr == "effects_descr" and m[1].ready)
        assert(not q.turn_in("effects"))
        assert(not d.has_info("done") and not d.has_info("branch"))
        assert(q.cancel("cancel_task") and d.has_info("cancelled"))
        assert(not d.has_info("cancel_fallback"))
    "#).unwrap();
    assert_eq!(api.inventory().money(), 0);
    assert_eq!(api.inventory().count("bread"), 2);
    api.inventory().add("bread", 1);
    api.dialogs().advance_quest_clock(Some(20_100));
    api.eval(r#"
        local q, d = gwe.quests, gwe.dialogs
        assert(not q.turn_in("timed_task") and d.has_info("expired"))
        assert(q.turn_in("EFFECTS") and not q.turn_in("effects"))
        assert(d.has_info("branch") and d.has_info("done"))
        assert(#q.markers("factory") == 0)
    "#).unwrap();
    assert_eq!(api.inventory().money(), 35);
    assert_eq!(api.inventory().count("bread"), 0);
    assert_eq!(api.inventory().count("medkit"), 1);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn script_text_resolves_lua_replies_and_keeps_fallback_on_error() {
    let root = temp_root("script_text");
    write_dialogs(&root, r#"<game_dialogs>
      <dialog id="dynamic_text"><phrase_list>
        <phrase id="0"><text>start</text><next>1</next><next>2</next></phrase>
        <phrase id="1"><text>fallback</text><script_text>task.text</script_text></phrase>
        <phrase id="2"><text>fallback_error</text><script_text>task.error</script_text></phrase>
      </phrase_list></dialog>
    </game_dialogs>"#);
    let api = LuaApi::open(&root, LuaApiConfig::default()).unwrap();
    api.eval(r#"
        local d = gwe.dialogs
        assert(d.register_text("task.text", function(ctx)
            assert(ctx.dialog == "dynamic_text" and ctx.phrase == "1")
            assert(not d.set_info("text_side_effect", true))
            return "task_text_id"
        end))
        assert(d.register_text("task.error", function() error("text callback error") end))
        local view = assert(d.open("dynamic_text"))
        assert(view.replies[1].text == "task_text_id")
        assert(view.replies[2].text == "fallback_error")
        assert(not d.has_info("text_side_effect"))
        assert(d.current().replies[1].text == "task_text_id")
        local step = assert(d.select(view.replies[1].index, view.revision))
        assert(step.text == "task_text_id")
    "#).unwrap();
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn campaign_actor_binding_survives_reload_and_rejects_recycled_slots() {
    let (api, root) = api_with_branch("campaign_binding");
    api.eval(r#"
        assert(gwe.quests.bind_story("Guide","factory",0,3))
        assert(gwe.quests.bind_story("guide","factory",0,3))
        assert(not gwe.quests.bind_story("guide","factory",0,4))
    "#).unwrap();
    let mut writer = gwe_save::Writer::new();
    api.dialogs().encode_state(&mut writer);
    let bytes = writer.into_vec();
    let fresh = SharedDialogs::from_root(&root, SharedInventory::empty());
    fresh.decode_state(&mut gwe_save::Reader::new(&bytes)).unwrap();
    assert_eq!(fresh.story_actor("GUIDE"), Some(("factory".into(), 0, 3)));
    assert_eq!(fresh.story_actor("guid"), None);
}

#[test]
fn campaign_respawn_requires_matching_identity_and_survives_reload() {
    let (api, root) = api_with_branch("campaign_respawn");
    api.eval(r#"
        local q = gwe.quests
        assert(not q.rebind_story("guide","factory",0,3,"labx8",7,1))
        assert(q.bind_story("Guide","factory",0,3))
        assert(not q.rebind_story("guide","factory",0,2,"labx8",7,1))
        assert(q.rebind_story("GUIDE","FACTORY",0,3,"labx8",7,1))
        assert(not q.rebind_story("guide","factory",0,3,"factory",0,4))
    "#).unwrap();
    let mut writer = gwe_save::Writer::new();
    api.dialogs().encode_state(&mut writer);
    let bytes = writer.into_vec();
    let fresh = SharedDialogs::from_root(&root, SharedInventory::empty());
    fresh.decode_state(&mut gwe_save::Reader::new(&bytes)).unwrap();
    assert_eq!(fresh.story_actor("guide"), Some(("labx8".into(), 7, 1)));
}

#[test]
fn supply_dialog_rechecks_delivery_and_rolls_back_overflow() {
    let root = temp_root("supply");
    write_dialogs(
        &root,
        include_str!("../../../samples/campaign/gamedata/configs/gameplay/dialogs_gwe_supply.xml"),
    );
    let api = LuaApi::open(&root, LuaApiConfig::new()).unwrap();
    let d = api.dialogs();
    let inv = api.inventory();
    let offer = d.open("gwe_supply").unwrap();
    assert!(offer.replies[0].available && !offer.replies[1].available);
    d.select_presented(0, offer.revision).unwrap();
    d.close();
    inv.add("bandage", 1);
    let ready = d.open("gwe_supply").unwrap();
    assert!(!ready.replies[0].available && ready.replies[1].available);
    inv.remove("bandage", 1);
    assert!(d.select_presented(1, ready.revision).is_err());
    inv.add("bandage", 1);
    inv.set_money(i64::MAX);
    assert!(d.select_presented(1, ready.revision).is_err());
    assert_eq!(inv.count("bandage"), 1);
    assert_eq!(d.quest_journal(None)[0].stage, "active");
    inv.set_money(7);
    d.select_presented(1, ready.revision).unwrap();
    assert!(d.select_presented(1, ready.revision).is_err());
    assert_eq!(inv.money(), 507);
    assert_eq!(inv.count("bandage"), 0);
    assert_eq!(d.quest_journal(None)[0].stage, "completed");
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
#[ignore = "requires installed GW campaign and dynamic dialogue XML"]
fn live_delivery_follows_the_original_giver_and_rejects_recycled_slots() {
    let root = std::env::var("GWE_ROOT").unwrap();
    let inv = SharedInventory::empty();
    let d = SharedDialogs::from_root(&root, inv.clone());
    assert!(d.open("gwe_dynamic").is_err());
    let giver = Some(("factory", 42, 3));
    d.set_live_speaker(giver);
    let (task, item, count, reward, target) = d.live_delivery().unwrap();
    assert!(task.starts_with("simulation_task_"));
    assert_eq!(target, "npc:42:3");
    assert!((1..=4).contains(&count) && reward > 0);
    let start = d.open("gwe_dynamic").unwrap();
    d.select_presented(0, start.revision).unwrap();
    let mut writer = gwe_save::Writer::new();
    d.encode_state(&mut writer);
    let bytes = writer.into_vec();
    let d = SharedDialogs::from_root(root, inv.clone());
    d.decode_state(&mut gwe_save::Reader::new(&bytes)).unwrap();
    assert!(d.active_dialog().is_none());
    if count > 1 {inv.add(&item, count - 1);}
    d.set_live_speaker(giver);
    assert!(!d.open("gwe_dynamic").unwrap().replies[1].available);
    inv.add(&item, 1);
    let shown = d.open("gwe_dynamic").unwrap();
    assert!(shown.replies[1].available);
    for other in [None, Some(("factory",42,4)), Some(("factory",43,3)), Some(("labx8",42,3))] {
        d.set_live_speaker(other);
        assert!(d.select_presented(1, shown.revision).is_err());
        if other.is_some() {
            assert!(!d.open("gwe_dynamic").unwrap().replies[1].available);
        }
    }
    assert_eq!(inv.money(),0);
    assert_eq!(inv.count(&item),count);
    d.set_live_speaker(giver);
    let shown = d.open("gwe_dynamic").unwrap();
    inv.set_money(i64::MAX);
    assert!(d.select_presented(1,shown.revision).is_err());
    assert_eq!(inv.count(&item),count);
    inv.set_money(0);
    d.select_presented(1,shown.revision).unwrap();
    assert_eq!(inv.money(),i64::from(reward));
    assert_eq!(inv.count(&item),0);
    inv.add(&item,count);
    let after = d.open("gwe_dynamic").unwrap();
    assert!(!after.replies[0].available && !after.replies[1].available);
    assert_eq!(d.quest_journal(None)[0].stage,"completed");
    for (faction, id) in [("freedom","simulation_task_2"),("bandit","simulation_task_13"),("army","simulation_task_14")] {
        d.bind_supply_giver(None,faction);
        d.bind_supply_giver(giver,faction);
        assert_eq!(d.live_delivery().unwrap().0,id);
    }
}

#[test]
#[ignore = "requires installed GW campaign and dynamic dialogue XML"]
fn gw_orders_observe_death_cooldown_and_bounty_identity() {
    let root = std::env::var("GWE_ROOT").unwrap();
    let inv = SharedInventory::empty();
    let d = SharedDialogs::from_root(&root, inv.clone());
    let giver = Some(("factory", 42, 3));
    let targets = [("bandit", 90, 2)];
    d.advance_quest_clock(Some(5000));
    d.bind_campaign_giver(giver, "stalker", &targets);
    d.open("gwe_dynamic").unwrap();
    d.select(0).unwrap();
    let current = d.open("gwe_dynamic").unwrap();
    d.observe_quest_actors("labx8", |_| Some((3, false)));
    d.observe_quest_actors("factory", |_| None);
    assert_eq!(d.quest_journal(None)[0].stage, "active");
    d.observe_quest_actor_deaths("labx8", &[(42, 3)]);
    d.observe_quest_actor_deaths("factory", &[(42, 4)]);
    assert_eq!(d.quest_journal(None)[0].stage, "active");
    d.observe_quest_actor_deaths("factory", &[(42, 3)]);
    assert_eq!(d.quest_journal(None)[0].stage, "failed");
    assert!(d.select_presented(1, current.revision).is_err());
    let mut w = gwe_save::Writer::new();
    d.encode_state(&mut w);
    let bytes = w.into_vec();
    let d = SharedDialogs::from_root(&root, inv.clone());
    d.decode_state(&mut gwe_save::Reader::new(&bytes)).unwrap();
    let new_giver = Some(("factory", 42, 4));
    let find = |id: &str| {
        d.bind_campaign_giver(new_giver, "stalker", &targets);
        d.open("gwe_dynamic").unwrap();
        for _ in 0..16 {
            if d.live_delivery().unwrap().0 == id {
                return true;
            }
            if d.select(3).is_err() {
                break;
            }
        }
        false
    };
    d.advance_quest_clock(Some(5000 + 86_400_000 - 1));
    assert!(!find("simulation_task_1") || !d.current().unwrap().replies[0].available);
    d.advance_quest_clock(Some(5000 + 86_400_000));
    assert!(find("simulation_task_1"));
    d.select(0).unwrap();
    d.open("gwe_dynamic").unwrap();
    d.select(4).unwrap();
    assert_eq!(d.quest_journal(None)[0].stage, "cancelled");
    assert!(find("simulation_task_11"));
    d.select(0).unwrap();
    d.observe_quest_actors("factory", |id| {
        if id == 90 {
            Some((3, false))
        } else {
            Some((4, true))
        }
    });
    assert_eq!(inv.money(), 0);
    assert_eq!(
        d.quest_journal(None)
            .iter()
            .find(|q| q.id == "simulation_task_11")
            .unwrap()
            .stage,
        "failed"
    );
    assert!(find("simulation_task_12"));
    d.select(0).unwrap();
    d.observe_quest_actor_deaths("factory", &[(90, 3)]);
    assert!(find("simulation_task_12"));
    assert!(!d.current().unwrap().replies[1].available);
    d.observe_quest_actor_deaths("factory", &[(90, 2)]);
    assert!(find("simulation_task_12"));
    d.select(1).unwrap();
    assert_eq!(inv.count("wpn_sig550"), 1);
    assert_eq!(inv.count("vodka"), 1);
    assert!(d.select(1).is_err());
}

#[test]
#[ignore = "requires installed GW campaign and dynamic dialogue XML"]
fn gw_orders_all_simulation_templates_and_saved_stash() {
    let root = std::env::var("GWE_ROOT").unwrap();
    let inv = SharedInventory::empty();
    let mut d = SharedDialogs::from_root(&root, inv.clone());
    let mut time = 1000u128;
    let mut collected = 0;
    for (number, community) in [
        (1, "stalker"),
        (2, "freedom"),
        (3, "stalker"),
        (4, "stalker"),
        (5, "stalker"),
        (6, "dolg"),
        (11, "stalker"),
        (12, "stalker"),
        (13, "bandit"),
        (14, "army"),
        (15, "army"),
        (16, "bandit"),
        (17, "army"),
        (18, "killer"),
    ] {
        let task = format!("simulation_task_{number}");
        let giver = Some(("factory", 42, 3));
        let targets = [("bandit", 91, 2), ("stalker", 92, 1)];
        d.advance_quest_clock(Some(time));
        d.bind_campaign_giver(giver, community, &targets);
        d.open("gwe_dynamic").unwrap();
        for _ in 0..12 {
            if d.live_delivery().unwrap().0 == task {
                break;
            }
            d.select(3).unwrap_or_else(|e| panic!("{task}: {e}"));
        }
        let (id, item, count, reward, _) = d.live_delivery().unwrap();
        assert_eq!(id, task);
        let money = inv.money();
        d.select(0).unwrap();
        if item.starts_with("npc:") {
            d.observe_quest_actors("factory", |id| match id {
                91 => Some((2, false)),
                92 => Some((1, false)),
                _ => Some((3, true)),
            });
        } else {
            inv.add(&item, count);
        }
        let mut writer = gwe_save::Writer::new();
        d.encode_state(&mut writer);
        d = SharedDialogs::from_root(&root, inv.clone());
        d.decode_state(&mut gwe_save::Reader::new(&writer.into_vec()))
            .unwrap();
        d.advance_quest_clock(Some(time));
        d.bind_campaign_giver(giver, community, &targets);
        assert!(
            d.open("gwe_dynamic").unwrap().replies[1].available,
            "{task}"
        );
        let prizes = d.live_prizes();
        let before = inv.count("ammo_5.56x45_ap");
        d.select(1).unwrap();
        if number == 1 {
            assert_eq!(inv.count("ammo_5.56x45_ap"), before + 2);
        }
        assert!(reward > 0 || !prizes.is_empty(), "{task}");
        assert_eq!(inv.money(), money + i64::from(reward));
        assert!(d
            .quest_journal(None)
            .iter()
            .any(|q| q.id == task && q.stage == "completed"));
        let mut writer = gwe_save::Writer::new();
        d.encode_state(&mut writer);
        d.decode_state(&mut gwe_save::Reader::new(&writer.into_vec()))
            .unwrap();
        d.advance_quest_clock(Some(time));
        d.bind_campaign_giver(giver, community, &targets);
        assert_eq!(d.open("gwe_dynamic").unwrap().replies.len(), 5);
        for (spawn_id, [x, y, z]) in d.pending_stashes("factory") {
            assert_eq!(d.collect_nearby_stash("labx8", [x, y, z]).unwrap(), None);
            assert_eq!(d.collect_nearby_stash("factory", [x, y + 3.0, z]).unwrap(), None);
            assert_eq!(d.collect_nearby_stash("factory", [x, y, z]).unwrap(), Some(spawn_id));
            assert_eq!(d.collect_nearby_stash("factory", [x, y, z]).unwrap(), None);
            collected += 1;
        }
        let mut writer = gwe_save::Writer::new();
        d.encode_state(&mut writer);
        d.decode_state(&mut gwe_save::Reader::new(&writer.into_vec())).unwrap();
        assert!(d.pending_stashes("factory").is_empty());
        time += 1903;
    }
    assert!(collected > 0);
    println!("GW templates=14 caches={collected}");
}

#[test]
fn campaign_journal_reads_from_player_across_vm_replacement() {
    let (ui, root) = api_with_branch("campaign_player");
    let sim = LuaApi::open(&root, LuaApiConfig::new()).unwrap();
    let next = LuaApi::open(&root, LuaApiConfig::new()).unwrap();
    sim.dialogs().bind_campaign_journal(ui.dialogs());
    next.dialogs().inherit_campaign_journal(sim.dialogs());
    ui.eval("assert(gwe.quests.accept('job','factory','giver','item','bread',10))").unwrap();
    for bridge in [&sim, &next] {
        assert_eq!(eval_str(bridge, "return gwe.quests.journal()[1].stage"), "active");
        assert!(bridge.dialogs().quest_journal(None).is_empty());
    }
    ui.eval("assert(gwe.quests.cancel('job'))").unwrap();
    assert_eq!(eval_str(&next, "return gwe.quests.journal()[1].stage"), "cancelled");
    drop(ui);
    assert_eq!(eval_int(&next, "return #gwe.quests.journal()"), 0);
    let _ = std::fs::remove_dir_all(root);
}
