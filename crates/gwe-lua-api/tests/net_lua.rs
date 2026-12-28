//! Integration tests for the Lua `gwe.net.*` API (wave 22C) on the real LuaJIT VM.
//!
//! Covers the offline bridge (no session), server/client session views, `peers` rows,
//! `rpc`/`rpc_to` queueing and payload limits, `on_rpc` dispatch with `pcall` isolation,
//! named-event delivery and unload / hot-reload cleanup of module-owned RPC handlers.

use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use gwe_lua_api::{
    EventValue, LuaApi, LuaApiConfig, NetPeerInfo, NetRpcValue, SharedNet, MAX_RPC_ARGS,
    MAX_RPC_STRING_BYTES,
};

static NEXT_DIR: AtomicU64 = AtomicU64::new(0);

struct TempVfs {
    root: PathBuf,
}

impl TempVfs {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "gwe-lua-api-net-{}-{}-{}",
            std::process::id(),
            tag,
            NEXT_DIR.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("gamedata").join("scripts")).unwrap();
        Self { root: dir }
    }

    fn write_module(&self, name: &str, source: &str) {
        let dir = self.root.join("gamedata").join("scripts").join(name);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("main.lua"), source).unwrap();
    }

    fn open(&self) -> LuaApi {
        LuaApi::open(&self.root, LuaApiConfig::new()).expect("open LuaApi")
    }
}

impl Drop for TempVfs {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn eval_str(api: &LuaApi, source: &str) -> String {
    api.eval(source)
        .unwrap_or_else(|error| panic!("eval `{source}`: {error}"))
        .as_str()
        .unwrap_or_else(|| panic!("eval `{source}`: expected string"))
        .to_owned()
}

fn server_net() -> (SharedNet, Vec<NetPeerInfo>) {
    let net = SharedNet::new();
    let peers = vec![
        NetPeerInfo {
            id: 1,
            name: "alice".into(),
            ping: 12.5,
            rtt: 13.0,
        },
        NetPeerInfo {
            id: 2,
            name: "bob".into(),
            ping: 20.0,
            rtt: 21.5,
        },
    ];
    net.set_session(true, true, Some(0), peers.clone());
    (net, peers)
}

fn client_net(local_peer: u16) -> SharedNet {
    let net = SharedNet::new();
    net.set_session(
        false,
        true,
        Some(local_peer),
        vec![NetPeerInfo {
            id: 0,
            name: "host".into(),
            ping: 1.5,
            rtt: 1.75,
        }],
    );
    net
}

#[test]
fn offline_bridge_reports_no_session_and_rpc_errors_clearly() {
    let vfs = TempVfs::new("offline");
    let api = vfs.open();
    assert_eq!(eval_str(&api, "return tostring(gwe.net.is_server())"), "false");
    assert_eq!(eval_str(&api, "return tostring(gwe.net.is_client())"), "false");
    assert_eq!(eval_str(&api, "return tostring(gwe.net.local_peer())"), "nil");
    assert_eq!(eval_str(&api, "return tostring(#gwe.net.peers())"), "0");
    assert_eq!(
        eval_str(
            &api,
            r#"local ok, err = gwe.net.rpc('ping', 'x')
return tostring(ok) .. '|' .. tostring(err)"#
        ),
        "nil|no active network session"
    );
    // on_rpc registers harmlessly offline and can be removed again.
    assert_eq!(
        eval_str(
            &api,
            r#"local idx = gwe.net.on_rpc('echo', function() end)
local n = gwe.net.rpc_handlers('echo')
local off = gwe.net.off_rpc('echo')
return idx .. '|' .. n .. '|' .. tostring(off) .. '|' .. gwe.net.rpc_handlers('echo')"#
        ),
        "1|1|true|0"
    );
    // Bad arguments still return a clear error offline.
    assert_eq!(
        eval_str(
            &api,
            r#"local ok, err = gwe.net.rpc('')
return tostring(ok) .. '|' .. tostring(err)"#
        ),
        "nil|gwe.net.rpc: name must be a non-empty string"
    );
    let stats = eval_str(
        &api,
        "local s = gwe.net.stats(); return s.rpc_sent .. '|' .. s.rpc_send_failed .. '|' .. s.pending_outgoing",
    );
    assert_eq!(stats, "0|0|0");
    assert_eq!(api.net().pending_outgoing(), 0);
}

#[test]
fn server_and_client_views_expose_role_local_peer_and_peer_rows() {
    let vfs = TempVfs::new("role");
    let api = vfs.open();
    let (_server, peers) = server_net();
    // The API owns one SharedNet; install the server view on it.
    api.net().set_session(true, true, Some(0), peers.clone());
    assert_eq!(eval_str(&api, "return tostring(gwe.net.is_server())"), "true");
    assert_eq!(eval_str(&api, "return tostring(gwe.net.is_client())"), "false");
    assert_eq!(eval_str(&api, "return tostring(gwe.net.local_peer())"), "0");
    let rows = eval_str(
        &api,
        r#"local p = gwe.net.peers()
local out = {}
for i = 1, #p do
    out[i] = p[i].id .. ':' .. p[i].name .. ':' .. string.format('%.1f', p[i].ping) .. ':' .. string.format('%.1f', p[i].rtt)
end
return table.concat(out, ';')"#,
    );
    assert_eq!(rows, "1:alice:12.5:13.0;2:bob:20.0:21.5");

    // Switch the same bridge to a client view.
    api.net().set_session(
        false,
        true,
        Some(3),
        vec![NetPeerInfo {
            id: 0,
            name: "host".into(),
            ping: 1.5,
            rtt: 1.75,
        }],
    );
    assert_eq!(eval_str(&api, "return tostring(gwe.net.is_server())"), "false");
    assert_eq!(eval_str(&api, "return tostring(gwe.net.is_client())"), "true");
    assert_eq!(eval_str(&api, "return tostring(gwe.net.local_peer())"), "3");
    assert_eq!(
        eval_str(
            &api,
            "local p = gwe.net.peers(); return p[1].id .. ':' .. p[1].name"
        ),
        "0:host"
    );

    // Back offline: everything resets.
    api.net().set_offline(true);
    assert_eq!(eval_str(&api, "return tostring(gwe.net.is_client())"), "false");
    assert_eq!(eval_str(&api, "return tostring(gwe.net.local_peer())"), "nil");
    assert_eq!(eval_str(&api, "return tostring(#gwe.net.peers())"), "0");
}

#[test]
fn rpc_queues_simple_payloads_and_validates_limits() {
    let vfs = TempVfs::new("rpc");
    let api = vfs.open();
    api.net().set_session(true, true, Some(0), vec![]);

    assert_eq!(
        eval_str(
            &api,
            r#"local ok = gwe.net.rpc('chat', 'hello', 42, -1.5, true, false)
return tostring(ok)"#
        ),
        "true"
    );
    let calls = api.net().take_outgoing();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].target, None);
    assert_eq!(calls[0].name, "chat");
    assert_eq!(
        calls[0].args,
        vec![
            NetRpcValue::Str("hello".into()),
            NetRpcValue::Num(42.0),
            NetRpcValue::Num(-1.5),
            NetRpcValue::Bool(true),
            NetRpcValue::Bool(false),
        ]
    );

    // Targeted RPC.
    assert_eq!(
        eval_str(&api, "return tostring(gwe.net.rpc_to(2, 'ping', 7))"),
        "true"
    );
    let calls = api.net().take_outgoing();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].target, Some(2));
    assert_eq!(calls[0].args, vec![NetRpcValue::Num(7.0)]);

    // Bad target peer ids.
    for expr in [
        "gwe.net.rpc_to(-1, 'x')",
        "gwe.net.rpc_to(70000, 'x')",
        "gwe.net.rpc_to(1.5, 'x')",
        "gwe.net.rpc_to('1', 'x')",
        "gwe.net.rpc_to(0/0, 'x')",
    ] {
        let out = eval_str(
            &api,
            &format!("local ok, err = {expr}; return tostring(ok) .. '|' .. tostring(err)"),
        );
        assert!(
            out.starts_with("nil|gwe.net.rpc_to:"),
            "{expr} -> {out}"
        );
    }

    // Payload validation errors (nothing queued).
    let too_many_args = (0..=MAX_RPC_ARGS)
        .map(|i| format!("{i}"))
        .collect::<Vec<_>>()
        .join(", ");
    let long_str = "a".repeat(MAX_RPC_STRING_BYTES + 1);
    let cases = [
        (format!("gwe.net.rpc('x', {too_many_args})"), "too many arguments"),
        (format!("gwe.net.rpc('x', '{long_str}')"), "string is too long"),
        ("gwe.net.rpc('x', 0/0)".to_string(), "finite number"),
        ("gwe.net.rpc('x', 1/0)".to_string(), "finite number"),
        ("gwe.net.rpc('x', {})".to_string(), "must be a string, number or boolean"),
        ("gwe.net.rpc('x', function() end)".to_string(), "must be a string, number or boolean"),
        ("gwe.net.rpc('x', nil)".to_string(), "must be a string, number or boolean"),
        ("gwe.net.rpc('bad name')".to_string(), "rpc name"),
        ("gwe.net.rpc('')".to_string(), "non-empty string"),
        (format!("gwe.net.rpc('{}', 1)", "a".repeat(65)), "name is too long"),
    ];
    for (expr, needle) in cases {
        let out = eval_str(
            &api,
            &format!("local ok, err = {expr}; return tostring(ok) .. '|' .. tostring(err)"),
        );
        assert!(out.starts_with("nil|"), "{expr} -> {out}");
        assert!(out.contains(needle), "{expr} -> {out} (expected '{needle}')");
    }
    assert_eq!(api.net().pending_outgoing(), 0, "invalid calls queue nothing");

    // Boundary values are accepted: 8 args, a 256-byte string, name of 64 bytes.
    let boundary_ok = eval_str(
        &api,
        &format!(
            r#"local ok = gwe.net.rpc('{}', '{}', 1, 2, 3, 4, 5, 6, 7)
return tostring(ok)"#,
            "n".repeat(64),
            "s".repeat(MAX_RPC_STRING_BYTES)
        ),
    );
    assert_eq!(boundary_ok, "true");
    assert_eq!(api.net().take_outgoing().len(), 1);
}

#[test]
fn outgoing_rpc_queue_capacity_is_enforced() {
    let vfs = TempVfs::new("cap");
    let api = vfs.open();
    api.net().set_session(false, true, Some(1), vec![]);
    let out = eval_str(
        &api,
        r#"local ok, err = true, nil
for i = 1, 65 do
    ok, err = gwe.net.rpc('spam', i)
end
return tostring(ok) .. '|' .. tostring(err)"#,
    );
    assert!(out.starts_with("nil|"), "{out}");
    assert!(out.contains("queue is full"), "{out}");
    assert_eq!(api.net().pending_outgoing(), 64);
}

#[test]
fn incoming_rpc_dispatches_to_on_rpc_with_pcall_isolation() {
    let vfs = TempVfs::new("dispatch");
    let api = vfs.open();
    api.net().set_session(false, true, Some(3), vec![]);
    let setup = r#"
__log = {}
gwe.net.on_rpc('chat', function(sender, ...)
    local n = select('#', ...)
    local parts = {}
    for i = 1, n do parts[i] = tostring(select(i, ...)) end
    __log[#__log + 1] = 'first:' .. tostring(sender) .. ':' .. table.concat(parts, ',')
end)
gwe.net.on_rpc('chat', function() error('boom') end)
gwe.net.on_rpc('chat', function(sender, text, count, flag)
    __log[#__log + 1] = 'third:' .. tostring(sender) .. ':' .. text .. ':' .. count .. ':' .. tostring(flag)
end)
"#;
    api.eval(setup).unwrap();
    assert_eq!(eval_str(&api, "return tostring(gwe.net.rpc_handlers('chat'))"), "3");

    api.net().push_incoming_rpc(
        1,
        "chat",
        vec![
            NetRpcValue::Str("hi".into()),
            NetRpcValue::Num(5.0),
            NetRpcValue::Bool(true),
        ],
    );
    let report = api.pump_net();
    assert_eq!(report.rpcs, 1);
    assert_eq!(report.events, 0);
    let log = eval_str(&api, "return table.concat(__log, '|')");
    assert_eq!(
        log,
        "first:1:hi,5,true|third:1:hi:5:true",
        "the failing middle handler must not stop the others"
    );
    assert_eq!(api.net().pending_incoming(), 0);
    assert_eq!(api.net().stats().rpc_recv, 1);

    // Unknown RPC names are counted as delivered but invoke no handler.
    api.net().push_incoming_rpc(2, "nobody", vec![]);
    let report = api.pump_net();
    assert_eq!(report.rpcs, 1);
    assert_eq!(eval_str(&api, "return table.concat(__log, '|')"), "first:1:hi,5,true|third:1:hi:5:true");

    // No handlers at all: dispatch is a harmless no-op.
    api.net().push_incoming_rpc(2, "silent", vec![]);
    let report = api.pump_net();
    assert_eq!(report.rpcs, 1);
    assert_eq!(api.net().pending_incoming(), 0);
}

#[test]
fn named_network_events_are_dispatched_to_gwe_events() {
    let vfs = TempVfs::new("events");
    let api = vfs.open();
    api.eval(
        r#"
__events = {}
gwe.events.on('net_damage', function(ev) __events[#__events + 1] = 'damage:' .. ev.target .. ':' .. ev.amount .. ':' .. ev.source end)
gwe.events.on('net_death', function(ev) __events[#__events + 1] = 'death:' .. ev.target .. ':' .. ev.killer .. ':' .. ev.killer_object end)
gwe.events.on('net_item_picked', function(ev) __events[#__events + 1] = 'pickup:' .. ev.item .. ':' .. ev.peer .. ':' .. ev.section end)
gwe.events.on('net_sound', function(ev) __events[#__events + 1] = string.format('sound:%s:%s:%.1f,%.1f,%.1f:%.1f', ev.source, ev.kind, ev.x, ev.y, ev.z, ev.radius) end)
gwe.events.on('net_anim_event', function(ev) __events[#__events + 1] = 'anim:' .. ev.object .. ':' .. ev.clip .. ':' .. string.format('%.2f', ev.phase) end)
"#,
    )
    .unwrap();
    api.net().push_named_event(
        "net_damage",
        vec![
            ("target", EventValue::Num(65536.0)),
            ("amount", EventValue::Num(17.5)),
            ("source", EventValue::Num(2.0)),
        ],
    );
    api.net().push_named_event(
        "net_death",
        vec![
            ("target", EventValue::Num(65536.0)),
            ("killer", EventValue::Num(2.0)),
            ("killer_object", EventValue::Num(0.0)),
        ],
    );
    api.net().push_named_event(
        "net_item_picked",
        vec![
            ("item", EventValue::Num(65537.0)),
            ("peer", EventValue::Num(1.0)),
            ("section", EventValue::Str("medkit_ai".into())),
        ],
    );
    api.net().push_named_event(
        "net_sound",
        vec![
            ("source", EventValue::Num(0.0)),
            ("kind", EventValue::Num(3.0)),
            ("x", EventValue::Num(1.5)),
            ("y", EventValue::Num(2.0)),
            ("z", EventValue::Num(-3.0)),
            ("radius", EventValue::Num(40.0)),
        ],
    );
    api.net().push_named_event(
        "net_anim_event",
        vec![
            ("object", EventValue::Num(65536.0)),
            ("clip", EventValue::Num(4.0)),
            ("phase", EventValue::Num(0.5)),
        ],
    );
    let report = api.pump_net();
    assert_eq!(report.events, 5);
    assert_eq!(report.rpcs, 0);
    let log = eval_str(&api, "return table.concat(__events, '|')");
    assert_eq!(
        log,
        "damage:65536:17.5:2|death:65536:2:0|pickup:65537:1:medkit_ai|sound:0:3:1.5,2.0,-3.0:40.0|anim:65536:4:0.50"
    );
    assert_eq!(api.net().pending_events(), 0);
    let stats = api.net().stats();
    assert_eq!(stats.events_recv, 5);
    assert_eq!(stats.events_dropped, 0);
}

#[test]
fn unload_and_reload_drop_only_that_modules_rpc_handlers() {
    let vfs = TempVfs::new("unload");
    let api = vfs.open();
    api.net().set_session(false, true, Some(1), vec![]);
    vfs.write_module(
        "alpha",
        r#"
gwe.net.on_rpc('echo', function(sender, text)
    gwe.net.rpc_to(sender, 'alpha', text)
end)
return {}
"#,
    );
    vfs.write_module(
        "beta",
        r#"
gwe.events.on('net_damage', function(ev) end)
gwe.net.on_rpc('echo', function(sender, text)
    gwe.net.rpc_to(sender, 'beta', text)
end)
return {}
"#,
    );
    api.load_module_vfs("alpha", "scripts/alpha/main.lua").unwrap();
    api.load_module_vfs("beta", "scripts/beta/main.lua").unwrap();
    assert_eq!(eval_str(&api, "return tostring(gwe.net.rpc_handlers('echo'))"), "2");

    // Both handlers receive an incoming RPC and reply.
    api.net()
        .push_incoming_rpc(4, "echo", vec![NetRpcValue::Str("one".into())]);
    let _ = api.pump_net();
    let mut replies: Vec<(String, Vec<NetRpcValue>)> = api
        .net()
        .take_outgoing()
        .into_iter()
        .map(|call| (call.name, call.args))
        .collect();
    replies.sort_by(|a, b| a.0.cmp(&b.0));
    assert_eq!(
        replies,
        vec![
            ("alpha".to_owned(), vec![NetRpcValue::Str("one".into())]),
            ("beta".to_owned(), vec![NetRpcValue::Str("one".into())]),
        ]
    );

    // Unloading alpha drops only its handler.
    api.unload_module("alpha").unwrap();
    assert_eq!(eval_str(&api, "return tostring(gwe.net.rpc_handlers('echo'))"), "1");
    api.net()
        .push_incoming_rpc(5, "echo", vec![NetRpcValue::Str("two".into())]);
    let _ = api.pump_net();
    let replies = api.net().take_outgoing();
    assert_eq!(replies.len(), 1);
    assert_eq!(replies[0].name, "beta");
    assert_eq!(replies[0].args, vec![NetRpcValue::Str("two".into())]);

    // Reloading beta replaces its handler (still one).
    vfs.write_module(
        "beta",
        r#"
gwe.net.on_rpc('echo', function(sender, text)
    gwe.net.rpc_to(sender, 'beta2', text)
end)
return {}
"#,
    );
    api.reload_module_vfs("beta", "scripts/beta/main.lua").unwrap();
    assert_eq!(eval_str(&api, "return tostring(gwe.net.rpc_handlers('echo'))"), "1");
    api.net()
        .push_incoming_rpc(6, "echo", vec![NetRpcValue::Str("three".into())]);
    let _ = api.pump_net();
    let replies = api.net().take_outgoing();
    assert_eq!(replies.len(), 1);
    assert_eq!(replies[0].name, "beta2");
    assert_eq!(replies[0].args, vec![NetRpcValue::Str("three".into())]);

    // A module whose chunk fails to load registers nothing.
    vfs.write_module("broken", "gwe.net.on_rpc('echo', function() end)\nerror('nope')\n");
    assert!(api.load_module_vfs("broken", "scripts/broken/main.lua").is_err());
    assert_eq!(eval_str(&api, "return tostring(gwe.net.rpc_handlers('echo'))"), "1");
}

#[test]
fn sample_mp_demo_mod_loads_and_answers_ping_and_chat() {
    // The sample mod under samples/mods/mp_demo/main.lua is copied into a temp VFS.
    let sample = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("samples")
        .join("mods")
        .join("mp_demo")
        .join("main.lua");
    let source = fs::read_to_string(&sample)
        .unwrap_or_else(|error| panic!("read sample mod {}: {error}", sample.display()));
    let vfs = TempVfs::new("mp_demo");
    vfs.write_module("mp_demo", &source);
    let api = vfs.open();
    api.net().set_session(false, true, Some(1), vec![]);
    api.load_module_vfs("mp_demo", "scripts/mp_demo/main.lua")
        .expect("mp_demo loads");

    // Ping RPC from the host answered by the mod's echo handler.
    api.net().push_incoming_rpc(0, "ping", vec![NetRpcValue::Num(123.0)]);
    let report = api.pump_net();
    assert_eq!(report.rpcs, 1);
    let calls = api.net().take_outgoing();
    assert_eq!(calls.len(), 1, "mp_demo replies to ping");
    assert_eq!(calls[0].name, "pong");
    assert_eq!(calls[0].target, Some(0), "reply goes back to the sender");
    assert_eq!(calls[0].args, vec![NetRpcValue::Num(123.0)]);

    // Chat RPC is logged through gwe.events (`net_chat`).
    api.eval("__chat = {}; gwe.events.on('net_chat', function(ev) __chat[#__chat + 1] = ev.peer .. ':' .. ev.text end)").unwrap();
    api.net().push_incoming_rpc(
        2,
        "chat",
        vec![NetRpcValue::Str("hello".into())],
    );
    let _ = api.pump_net();
    assert_eq!(eval_str(&api, "return table.concat(__chat, '|')"), "2:hello");

    // Network event handlers of the mod are subscribed.
    assert_eq!(eval_str(&api, "return tostring(gwe.events.handlers('net_damage'))"), "1");
    assert_eq!(eval_str(&api, "return tostring(gwe.events.handlers('net_death'))"), "1");
    assert_eq!(eval_str(&api, "return tostring(gwe.events.handlers('net_item_picked'))"), "1");
}

#[test]
fn offline_mp_demo_mod_is_inert_and_adds_no_network_work() {
    let sample = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("samples")
        .join("mods")
        .join("mp_demo")
        .join("main.lua");
    let source = fs::read_to_string(&sample).expect("read mp_demo");
    let vfs = TempVfs::new("mp_demo_offline");
    vfs.write_module("mp_demo", &source);
    let api = vfs.open();
    api.load_module_vfs("mp_demo", "scripts/mp_demo/main.lua")
        .expect("mp_demo loads offline");
    assert_eq!(eval_str(&api, "return tostring(gwe.net.is_server())"), "false");
    assert_eq!(eval_str(&api, "return tostring(gwe.net.is_client())"), "false");
    assert_eq!(eval_str(&api, "return tostring(gwe.net.local_peer())"), "nil");
    assert_eq!(eval_str(&api, "return tostring(#gwe.net.peers())"), "0");

    // Driving the mod's tick handler offline queues nothing on the wire and leaves every
    // counter at zero; an RPC attempt reports a clear offline error.
    let out = eval_str(
        &api,
        r#"
local before = gwe.net.stats()
gwe.events.emit('sim_tick', { int = 120 })
local after = gwe.net.stats()
local ok, err = gwe.net.rpc('ping', 1)
return tostring(before.rpc_sent) .. '|' .. tostring(after.rpc_sent) .. '|'
    .. tostring(after.rpc_sent_wire) .. '|'
    .. tostring(ok) .. '|' .. tostring(err)"#,
    );
    assert_eq!(out, "0|0|0|nil|no active network session");
    assert_eq!(api.net().pending_outgoing(), 0);
    assert_eq!(api.net().pending_incoming(), 0);
    assert_eq!(api.net().pending_events(), 0);
    // The module's own offline state remains untouched (no simulated pings/pongs).
    assert_eq!(
        eval_str(
            &api,
            "local s = gwe.net.stats(); return tostring(s.rpc_send_failed + s.rpc_dropped + s.events_dropped)"
        ),
        "0"
    );
}

#[test]
fn registration_reserves_rpc_capacity_and_rollback_releases_it() {
    let vfs = TempVfs::new("cap-registration");
    let api = vfs.open();
    let net = api.net();
    net.set_session(false, true, Some(1), vec![]);
    for _ in 1..gwe_lua_api::MAX_OUTGOING_RPC {
        net.queue_rpc(None, "existing", vec![]).unwrap();
    }
    let failure = api.host().load_module("failed", r#"
        return { on_load = function()
            assert(gwe.net.rpc("rollback"))
            error("reject candidate")
        end }
    "#).unwrap_err();
    assert!(failure.to_string().contains("reject candidate"), "{failure}");
    api.host().load_module("accepted", r#"
        return { on_load = function()
            assert(gwe.net.rpc("last"))
            local ok, err = gwe.net.rpc("overflow")
            assert(not ok and err:find("queue is full"))
        end }
    "#).unwrap();
    let pending = net.take_outgoing();
    assert_eq!(pending.len(), gwe_lua_api::MAX_OUTGOING_RPC);
    assert_eq!(pending.last().unwrap().name, "last");
    assert_eq!(net.stats().rpc_sent, pending.len() as u64);
}
