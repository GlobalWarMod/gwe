//! Lua network API (`gwe.net.*`, wave 22C).
//!
//! [`SharedNet`] is the live bridge between the Lua VM and the active network session
//! (`gwe-app` [`NetSession`] owns a clone). Without a network session the bridge is offline:
//! `is_server()` / `is_client()` are `false`, `local_peer()` is `nil`, `peers()` is `{}`,
//! `rpc()` returns `nil, "no active network session"` and `on_rpc()` still registers harmlessly
//! (so a mod can call it in `on_load` and work in both single-player and multiplayer).
//!
//! | Lua | Meaning |
//! |---|---|
//! | `gwe.net.is_server()` | `true` on the host/listen server of an active session |
//! | `gwe.net.is_client()` | `true` on a connected client |
//! | `gwe.net.local_peer()` | local peer id (number: `0` = server, `1..` = client) or `nil` offline |
//! | `gwe.net.peers()` | array of `{ id, name, ping, rtt }` tables (`ping` = last RTT ms, `rtt` = smoothed RTT ms) |
//! | `gwe.net.rpc(name, ...)` | send a reliable RPC: client → server, server → all joined clients |
//! | `gwe.net.rpc_to(peer, name, ...)` | send a reliable RPC to one peer id (`0` = server) |
//! | `gwe.net.on_rpc(name, fn)` | subscribe `fn(sender, ...)` to an incoming RPC; returns handler index |
//! | `gwe.net.off_rpc(name[, fn])` | drop one handler (`fn`) or every handler of the calling module |
//! | `gwe.net.rpc_handlers(name)` | number of subscribers of `name` |
//! | `gwe.net.stats()` | `{ rpc_sent, rpc_recv, rpc_dropped, events_recv, events_dropped, pending_outgoing, pending_incoming }` |
//!
//! Payload rules (validated in Lua and again in Rust): at most 8 positional arguments, each a
//! string (≤ 256 UTF-8 bytes), a finite number or a boolean; the RPC name is non-empty, at most
//! 64 bytes and uses `[A-Za-z0-9_.:-]` only. Anything else returns `nil, err` and sends nothing.
//!
//! Module ownership: `on_rpc` handlers are attributed to the module that registered them via
//! `__gwe_module` (the same mechanism `gwe.events.on` uses). The VM calls
//! `gwe.events._drop_module(module)` on unload / hot-reload, which forwards to
//! `gwe.net._drop_module(module)` and removes that module's RPC handlers.
//!
//! Rust → Lua: [`crate::LuaApi::pump_net`] drains the incoming RPC and named-event queues of
//! [`SharedNet`] and calls `gwe.net._dispatch` / `gwe.events._dispatch`. Handler failures are
//! isolated with `pcall` in the Lua prelude and never break the network or other handlers.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, MutexGuard};

use gwe_script::{NativeFn, ScriptHost, ScriptResult, ScriptValue};

use crate::error::LuaApiError;
use crate::gameplay::EventValue;

/// Maximum byte length of an RPC name (`gwe.net.rpc`).
pub const MAX_RPC_NAME_BYTES: usize = 64;
/// Maximum number of positional arguments of one RPC call.
pub const MAX_RPC_ARGS: usize = 8;
/// Maximum byte length of one RPC string argument.
pub const MAX_RPC_STRING_BYTES: usize = 256;
/// Pending outgoing RPC queue capacity (overflow returns an error to `gwe.net.rpc`).
pub const MAX_OUTGOING_RPC: usize = 64;
/// Incoming RPC queue capacity (oldest dropped on overflow).
pub const MAX_INCOMING_RPC: usize = 128;
/// Incoming named-event queue capacity (oldest dropped on overflow).
pub const MAX_INCOMING_EVENTS: usize = 256;

/// One peer entry of [`SharedNet::peers`] (the Lua `gwe.net.peers()` rows).
#[derive(Clone, Debug, PartialEq)]
pub struct NetPeerInfo {
    /// Peer id (`0` = server/host, `1..=65534` = clients).
    pub id: u16,
    /// Display name of the peer.
    pub name: String,
    /// Latest measured round-trip time in milliseconds (`0.0` = no sample yet).
    pub ping: f32,
    /// Smoothed round-trip time in milliseconds (`0.0` = no sample yet).
    pub rtt: f32,
}

/// One positional RPC argument accepted from/to Lua (simple types only).
#[derive(Clone, Debug, PartialEq)]
pub enum NetRpcValue {
    /// UTF-8 string.
    Str(String),
    /// Finite number.
    Num(f64),
    /// Boolean.
    Bool(bool),
}

/// One outgoing RPC queued by Lua for the session layer to send.
#[derive(Clone, Debug, PartialEq)]
pub struct NetOutgoingRpc {
    /// Target peer id (`None` = default routing: client → server, server → all clients).
    pub target: Option<u16>,
    /// RPC name.
    pub name: String,
    /// Positional arguments.
    pub args: Vec<NetRpcValue>,
}

/// One incoming RPC delivered from the session layer to Lua.
#[derive(Clone, Debug, PartialEq)]
pub struct NetIncomingRpc {
    /// Sender peer id.
    pub sender: u16,
    /// RPC name.
    pub name: String,
    /// Positional arguments.
    pub args: Vec<NetRpcValue>,
}

/// One named gameplay event queued for `gwe.events.*` dispatch.
#[derive(Clone, Debug, PartialEq)]
pub struct NetNamedEvent {
    /// Lua event name (e.g. `net_damage`, `net_death`, `net_item_picked`).
    pub name: String,
    /// Payload fields (`EventValue`: number, string or bool).
    pub fields: Vec<(String, EventValue)>,
}

/// Counters of the bridge.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct NetStats {
    /// RPC calls queued by Lua.
    pub rpc_sent: u64,
    /// Incoming RPC calls queued for Lua.
    pub rpc_recv: u64,
    /// Incoming RPC calls dropped (queue full).
    pub rpc_dropped: u64,
    /// Named events queued for Lua.
    pub events_recv: u64,
    /// Named events dropped (queue full).
    pub events_dropped: u64,
    /// Outgoing RPC calls sent by the session layer.
    pub rpc_sent_wire: u64,
    /// Outgoing RPC calls refused/rejected by the session layer.
    pub rpc_send_failed: u64,
}

#[derive(Clone, Debug, Default, PartialEq)]
struct NetSessionView {
    active: bool,
    server: bool,
    connected: bool,
    local_peer: Option<u16>,
    peers: Vec<NetPeerInfo>,
}

#[derive(Debug)]
struct NetInner {
    view: NetSessionView,
    outgoing: VecDeque<NetOutgoingRpc>,
    incoming: VecDeque<NetIncomingRpc>,
    events: VecDeque<NetNamedEvent>,
    stats: NetStats,
}

impl NetInner {
    fn new() -> Self {
        Self {
            view: NetSessionView::default(),
            outgoing: VecDeque::new(),
            incoming: VecDeque::new(),
            events: VecDeque::new(),
            stats: NetStats::default(),
        }
    }
}

/// Shared handle to the network bridge (`Arc<Mutex<..>>`, cheap to clone).
#[derive(Clone, Debug)]
pub struct SharedNet {
    inner: Arc<Mutex<NetInner>>,
}

impl Default for SharedNet {
    fn default() -> Self {
        Self::new()
    }
}

impl SharedNet {
    /// Creates an offline network bridge (no session).
    pub fn new() -> Self {
        Self {
            inner: Arc::new(Mutex::new(NetInner::new())),
        }
    }

    fn lock(&self) -> MutexGuard<'_, NetInner> {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// `true` when no network session is installed or the session is not active.
    pub fn is_offline(&self) -> bool {
        let inner = self.lock();
        !inner.view.active
    }

    /// `true` on the host/listen server of an active session.
    pub fn is_server(&self) -> bool {
        let inner = self.lock();
        inner.view.active && inner.view.server
    }

    /// `true` when connected as a client.
    pub fn is_client(&self) -> bool {
        let inner = self.lock();
        inner.view.active && !inner.view.server && inner.view.connected
    }

    /// `true` when a session is installed and its link is usable.
    pub fn is_connected(&self) -> bool {
        let inner = self.lock();
        inner.view.active && inner.view.connected
    }

    /// Local peer id (`0` = server, `1..` = client) or `None` offline / not yet assigned.
    pub fn local_peer(&self) -> Option<u16> {
        let inner = self.lock();
        if !inner.view.active {
            return None;
        }
        inner.view.local_peer
    }

    /// Known peers of the active session (`{ id, name, ping, rtt }` rows).
    pub fn peers(&self) -> Vec<NetPeerInfo> {
        let inner = self.lock();
        if !inner.view.active {
            return Vec::new();
        }
        inner.view.peers.clone()
    }

    /// Updates the session view pushed by the network session layer. Cheap no-op when the view
    /// did not change (called every session poll).
    pub fn set_session(
        &self,
        server: bool,
        connected: bool,
        local_peer: Option<u16>,
        peers: Vec<NetPeerInfo>,
    ) {
        let view = NetSessionView {
            active: true,
            server,
            connected,
            local_peer,
            peers,
        };
        let mut inner = self.lock();
        if inner.view != view {
            inner.view = view;
        }
    }

    /// Resets the bridge to offline (no active session); queued messages are kept only if
    /// `clear_queues` is false (session shutdown clears them).
    pub fn set_offline(&self, clear_queues: bool) {
        let mut inner = self.lock();
        inner.view = NetSessionView::default();
        if clear_queues {
            inner.outgoing.clear();
            inner.incoming.clear();
            inner.events.clear();
        }
    }

    /// Counters snapshot.
    pub fn stats(&self) -> NetStats {
        self.lock().stats
    }

    /// Number of queued outgoing RPC calls (tests).
    pub fn pending_outgoing(&self) -> usize {
        self.lock().outgoing.len()
    }

    /// Number of incoming RPC calls waiting for [`crate::LuaApi::pump_net`] (tests).
    pub fn pending_incoming(&self) -> usize {
        self.lock().incoming.len()
    }

    /// Number of named events waiting for [`crate::LuaApi::pump_net`] (tests).
    pub fn pending_events(&self) -> usize {
        self.lock().events.len()
    }

    /// Queues one RPC from Lua. Validates the session state, name and payload limits.
    pub fn queue_rpc(
        &self,
        target: Option<u16>,
        name: &str,
        args: Vec<NetRpcValue>,
    ) -> Result<(), String> {
        validate_rpc_request(name, &args)?;
        let mut inner = self.lock();
        if !inner.view.active || !inner.view.connected {
            return Err("no active network session".to_owned());
        }
        if inner.outgoing.len() >= MAX_OUTGOING_RPC {
            return Err(format!(
                "rpc queue is full ({MAX_OUTGOING_RPC} pending calls)"
            ));
        }
        inner.stats.rpc_sent += 1;
        inner.outgoing.push_back(NetOutgoingRpc {
            target,
            name: name.to_owned(),
            args,
        });
        Ok(())
    }

    /// Takes every queued outgoing RPC call (session layer sends them).
    pub fn take_outgoing(&self) -> Vec<NetOutgoingRpc> {
        let mut inner = self.lock();
        let mut out = Vec::with_capacity(inner.outgoing.len());
        while let Some(call) = inner.outgoing.pop_front() {
            out.push(call);
        }
        out
    }

    /// Notes that one queued outgoing RPC was sent on the wire (`ok = false` counts a failure).
    pub fn note_rpc_sent(&self, ok: bool) {
        let mut inner = self.lock();
        if ok {
            inner.stats.rpc_sent_wire += 1;
        } else {
            inner.stats.rpc_send_failed += 1;
        }
    }

    /// Queues one incoming RPC for Lua (drops the oldest on overflow).
    pub fn push_incoming_rpc(&self, sender: u16, name: &str, args: Vec<NetRpcValue>) {
        let mut inner = self.lock();
        if inner.incoming.len() >= MAX_INCOMING_RPC {
            inner.incoming.pop_front();
            inner.stats.rpc_dropped += 1;
        }
        inner.stats.rpc_recv += 1;
        inner.incoming.push_back(NetIncomingRpc {
            sender,
            name: name.to_owned(),
            args,
        });
    }

    /// Takes every queued incoming RPC call (Lua dispatch).
    pub fn take_incoming_rpc(&self) -> Vec<NetIncomingRpc> {
        let mut inner = self.lock();
        inner.incoming.drain(..).collect()
    }

    /// Queues one named gameplay event for `gwe.events.*` (drops the oldest on overflow).
    pub fn push_named_event(&self, name: &str, fields: Vec<(&str, EventValue)>) {
        let mut inner = self.lock();
        if inner.events.len() >= MAX_INCOMING_EVENTS {
            inner.events.pop_front();
            inner.stats.events_dropped += 1;
        }
        inner.stats.events_recv += 1;
        inner.events.push_back(NetNamedEvent {
            name: name.to_owned(),
            fields: fields
                .into_iter()
                .map(|(key, value)| (key.to_owned(), value))
                .collect(),
        });
    }

    /// Takes every queued named event (Lua dispatch).
    pub fn take_incoming_events(&self) -> Vec<NetNamedEvent> {
        let mut inner = self.lock();
        inner.events.drain(..).collect()
    }
}

/// Validates an RPC request name and positional arguments (shared by the Lua native and
/// [`SharedNet::queue_rpc`]).
pub fn validate_rpc_request(name: &str, args: &[NetRpcValue]) -> Result<(), String> {
    if name.is_empty() || name.len() > MAX_RPC_NAME_BYTES {
        return Err(format!(
            "rpc name must be 1..={MAX_RPC_NAME_BYTES} bytes"
        ));
    }
    if !name
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.' | b':'))
    {
        return Err("rpc name may only use [A-Za-z0-9_.:-]".to_owned());
    }
    if args.len() > MAX_RPC_ARGS {
        return Err(format!(
            "too many rpc arguments ({} > {MAX_RPC_ARGS})",
            args.len()
        ));
    }
    for (index, arg) in args.iter().enumerate() {
        match arg {
            NetRpcValue::Str(text) => {
                if text.len() > MAX_RPC_STRING_BYTES {
                    return Err(format!(
                        "rpc argument {} string is {} bytes (max {MAX_RPC_STRING_BYTES})",
                        index + 1,
                        text.len()
                    ));
                }
            }
            NetRpcValue::Num(number) => {
                if !number.is_finite() {
                    return Err(format!(
                        "rpc argument {} must be a finite number",
                        index + 1
                    ));
                }
            }
            NetRpcValue::Bool(_) => {}
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Lua prelude + natives
// ---------------------------------------------------------------------------------------------

/// Public Lua surface of `gwe.net.*` (evaluated once when the VM opens, after the native
/// `gwe.net._*` functions are registered).
pub(crate) const NET_PRELUDE: &str = r##"
gwe = gwe or {}
gwe.net = gwe.net or {}
gwe.net._rpcs = gwe.net._rpcs or {}

local net = gwe.net
net.MAX_ARGS = 8
net.MAX_STRING_BYTES = 256
net.MAX_NAME_BYTES = 64

local function owner_module()
    local owner = rawget(_G, "__gwe_module")
    if type(owner) == "string" then
        return owner
    end
    return nil
end

function net.is_server()
    return net._is_server()
end

function net.is_client()
    return net._is_client()
end

function net.local_peer()
    local id = net._local_peer()
    if type(id) == "number" then
        return id
    end
    return nil
end

function net.peers()
    return net._peers()
end

function net.stats()
    return net._stats()
end

function net._send_rpc(target, name, ...)
    if type(name) ~= "string" or name == "" then
        return nil, "gwe.net.rpc: name must be a non-empty string"
    end
    if #name > net.MAX_NAME_BYTES then
        return nil, "gwe.net.rpc: name is too long (max " .. net.MAX_NAME_BYTES .. " bytes)"
    end
    local n = select("#", ...)
    if n > net.MAX_ARGS then
        return nil, "gwe.net.rpc: too many arguments (" .. n .. " > " .. net.MAX_ARGS .. ")"
    end
    local args = {}
    for i = 1, n do
        local v = select(i, ...)
        local t = type(v)
        if t == "string" then
            if #v > net.MAX_STRING_BYTES then
                return nil, "gwe.net.rpc: argument " .. i .. " string is too long (max " .. net.MAX_STRING_BYTES .. " bytes)"
            end
        elseif t == "number" then
            if v ~= v or v == math.huge or v == -math.huge then
                return nil, "gwe.net.rpc: argument " .. i .. " must be a finite number"
            end
        elseif t ~= "boolean" then
            return nil, "gwe.net.rpc: argument " .. i .. " must be a string, number or boolean (got " .. t .. ")"
        end
        args[i] = v
    end
    local res = net._rpc(target, name, args, n)
    if type(res) == "table" and res.ok then
        return true
    end
    return nil, (type(res) == "table" and res.err) or "gwe.net.rpc failed"
end

function net.rpc(name, ...)
    return net._send_rpc(nil, name, ...)
end

function net.rpc_to(peer, name, ...)
    if type(peer) ~= "number" or peer ~= peer or peer ~= math.floor(peer) or peer < 0 or peer > 65535 then
        return nil, "gwe.net.rpc_to: peer must be an integer peer id (0..65535)"
    end
    return net._send_rpc(peer, name, ...)
end

function net.on_rpc(name, fn)
    if type(name) ~= "string" or name == "" then
        error("gwe.net.on_rpc: name must be a non-empty string", 2)
    end
    if type(fn) ~= "function" then
        error("gwe.net.on_rpc: handler must be a function", 2)
    end
    local list = gwe.net._rpcs[name]
    if not list then
        list = {}
        gwe.net._rpcs[name] = list
    end
    list[#list + 1] = { fn = fn, module = owner_module() }
    return #list
end

function net.off_rpc(name, fn)
    local list = gwe.net._rpcs[name]
    if not list then
        return false
    end
    if fn == nil then
        local owner = owner_module()
        local kept = {}
        local removed = false
        for _, entry in ipairs(list) do
            if entry.module == owner then
                removed = true
            else
                kept[#kept + 1] = entry
            end
        end
        if #kept == 0 then
            gwe.net._rpcs[name] = nil
        elseif removed then
            gwe.net._rpcs[name] = kept
        end
        return removed
    end
    for i = #list, 1, -1 do
        if list[i].fn == fn then
            table.remove(list, i)
            if #list == 0 then
                gwe.net._rpcs[name] = nil
            end
            return true
        end
    end
    return false
end

function net.rpc_handlers(name)
    local list = gwe.net._rpcs[name]
    if not list then
        return 0
    end
    return #list
end

-- Hot-reload support (called by the host around `reload_module_vfs`): the old module's
-- handlers are detached into a stash while the new chunk runs, the VM's
-- `gwe.events._drop_module` call is suspended for this module, and the stash is either
-- committed (success) or restored (failed reload; the old module stays active).
net._stash = net._stash or {}
net._stash_seq = net._stash_seq or 0

function net._detach_module(module)
    if type(module) ~= "string" or module == "" then
        return 0
    end
    net._stash_seq = net._stash_seq + 1
    local token = net._stash_seq
    local stashed = {}
    for name, list in pairs(gwe.net._rpcs) do
        local kept = {}
        local taken = {}
        for _, entry in ipairs(list) do
            if entry.module == module then
                taken[#taken + 1] = entry
            else
                kept[#kept + 1] = entry
            end
        end
        if #taken > 0 then
            stashed[name] = taken
            if #kept == 0 then
                gwe.net._rpcs[name] = nil
            else
                gwe.net._rpcs[name] = kept
            end
        end
    end
    net._stash[token] = stashed
    net._suspend_drop = module
    return token
end

function net._finish_reload(token)
    net._stash[token] = nil
    net._suspend_drop = nil
    return 0
end

function net._restore_module(token)
    local stashed = net._stash[token]
    net._stash[token] = nil
    net._suspend_drop = nil
    if not stashed then
        return 0
    end
    local restored = 0
    for name, entries in pairs(stashed) do
        local list = gwe.net._rpcs[name] or {}
        for i = #entries, 1, -1 do
            table.insert(list, 1, entries[i])
        end
        gwe.net._rpcs[name] = list
        restored = restored + #entries
    end
    return restored
end

function net._drop_module(module)
    if type(module) ~= "string" or module == "" then
        return 0
    end
    if net._suspend_drop == module then
        return 0
    end
    local dropped = 0
    for name, list in pairs(gwe.net._rpcs) do
        local kept = {}
        for _, entry in ipairs(list) do
            if entry.module == module then
                dropped = dropped + 1
            else
                kept[#kept + 1] = entry
            end
        end
        if #kept == 0 then
            gwe.net._rpcs[name] = nil
        else
            gwe.net._rpcs[name] = kept
        end
    end
    return dropped
end

function net._dispatch(name, sender, args)
    local list = gwe.net._rpcs[name]
    if not list then
        return 0
    end
    local snapshot = {}
    for i = 1, #list do
        snapshot[i] = list[i].fn
    end
    local n = (type(args) == "table" and args.n) or 0
    local called = 0
    for _, fn in ipairs(snapshot) do
        local ok, err = pcall(fn, sender, unpack(args or {}, 1, n))
        if not ok and gwe.log then
            gwe.log("gwe.net: handler for '" .. tostring(name) .. "' failed: " .. tostring(err))
        end
        called = called + 1
    end
    return called
end
"##;

fn lock(net: &SharedNet) -> MutexGuard<'_, NetInner> {
    net.lock()
}

fn bind<F>(net: SharedNet, f: F) -> NativeFn
where
    F: Fn(&SharedNet, &[ScriptValue]) -> ScriptResult<ScriptValue> + Send + Sync + 'static,
{
    Arc::new(move |args: &[ScriptValue]| f(&net, args))
}

fn table(entries: Vec<(&str, ScriptValue)>) -> ScriptValue {
    ScriptValue::Table(
        entries
            .into_iter()
            .map(|(key, value)| (ScriptValue::Str(key.to_owned()), value))
            .collect(),
    )
}

fn failure(message: impl Into<String>) -> ScriptValue {
    table(vec![
        ("ok", ScriptValue::Bool(false)),
        ("err", ScriptValue::Str(message.into())),
    ])
}

fn number_value(value: &ScriptValue) -> Option<f64> {
    match value {
        ScriptValue::Int(v) => Some(*v as f64),
        ScriptValue::Number(v) => Some(*v),
        _ => None,
    }
}

/// Registers every `gwe.net.*` native function on the VM.
pub(crate) fn register_natives(
    host: &Arc<dyn ScriptHost>,
    net: &SharedNet,
) -> Result<(), LuaApiError> {
    host.register_fn("gwe.net._is_server", bind(net.clone(), is_server))?;
    host.register_fn("gwe.net._is_client", bind(net.clone(), is_client))?;
    host.register_fn("gwe.net._local_peer", bind(net.clone(), local_peer))?;
    host.register_fn("gwe.net._peers", bind(net.clone(), peers))?;
    host.register_fn("gwe.net._stats", bind(net.clone(), stats))?;
    host.register_fn("gwe.net._rpc", bind(net.clone(), rpc))?;
    Ok(())
}

fn is_server(net: &SharedNet, _args: &[ScriptValue]) -> ScriptResult<ScriptValue> {
    Ok(ScriptValue::Bool(net.is_server()))
}

fn is_client(net: &SharedNet, _args: &[ScriptValue]) -> ScriptResult<ScriptValue> {
    Ok(ScriptValue::Bool(net.is_client()))
}

fn local_peer(net: &SharedNet, _args: &[ScriptValue]) -> ScriptResult<ScriptValue> {
    Ok(match net.local_peer() {
        Some(id) => ScriptValue::Int(i64::from(id)),
        None => ScriptValue::Nil,
    })
}

fn peers(net: &SharedNet, _args: &[ScriptValue]) -> ScriptResult<ScriptValue> {
    let rows = net.peers();
    let items = rows
        .into_iter()
        .enumerate()
        .map(|(index, peer)| {
            (
                ScriptValue::Int(index as i64 + 1),
                table(vec![
                    ("id", ScriptValue::Int(i64::from(peer.id))),
                    ("name", ScriptValue::Str(peer.name)),
                    ("ping", ScriptValue::Number(f64::from(peer.ping))),
                    ("rtt", ScriptValue::Number(f64::from(peer.rtt))),
                ]),
            )
        })
        .collect();
    Ok(ScriptValue::Table(items))
}

fn stats(net: &SharedNet, _args: &[ScriptValue]) -> ScriptResult<ScriptValue> {
    let stats = net.stats();
    let inner = lock(net);
    Ok(table(vec![
        ("rpc_sent", ScriptValue::Int(stats.rpc_sent as i64)),
        ("rpc_recv", ScriptValue::Int(stats.rpc_recv as i64)),
        ("rpc_dropped", ScriptValue::Int(stats.rpc_dropped as i64)),
        ("events_recv", ScriptValue::Int(stats.events_recv as i64)),
        (
            "events_dropped",
            ScriptValue::Int(stats.events_dropped as i64),
        ),
        (
            "pending_outgoing",
            ScriptValue::Int(inner.outgoing.len() as i64),
        ),
        (
            "pending_incoming",
            ScriptValue::Int(inner.incoming.len() as i64),
        ),
        ("rpc_sent_wire", ScriptValue::Int(stats.rpc_sent_wire as i64)),
        (
            "rpc_send_failed",
            ScriptValue::Int(stats.rpc_send_failed as i64),
        ),
    ]))
}

/// Native `gwe.net._rpc(target, name, args_table, count)`: converts the Lua call to
/// [`SharedNet::queue_rpc`] and returns `{ ok = true }` or `{ ok = false, err = ... }`.
fn rpc(net: &SharedNet, args: &[ScriptValue]) -> ScriptResult<ScriptValue> {
    let target = match args.first() {
        None | Some(ScriptValue::Nil) => None,
        Some(value) => match number_value(value) {
            Some(number) if number.is_finite() && number >= 0.0 && number <= 65535.0 => {
                if number != number.floor() {
                    return Ok(failure("gwe.net.rpc: target peer must be an integer peer id"));
                }
                Some(number as u16)
            }
            _ => return Ok(failure("gwe.net.rpc: target peer must be a peer id (0..65535) or nil")),
        },
    };
    let name = match args.get(1).and_then(ScriptValue::as_str) {
        Some(name) => name,
        None => return Ok(failure("gwe.net.rpc: name must be a string")),
    };
    let args_list = match args.get(2).and_then(ScriptValue::as_table) {
        Some(entries) => entries,
        None => return Ok(failure("gwe.net.rpc: arguments must be a table")),
    };
    let count = args
        .get(3)
        .and_then(number_value)
        .unwrap_or(args_list.len() as f64);
    let count = if count.is_finite() && count >= 0.0 {
        count as usize
    } else {
        return Ok(failure("gwe.net.rpc: invalid argument count"));
    };
    if count > MAX_RPC_ARGS {
        return Ok(failure(format!(
            "gwe.net.rpc: too many arguments ({count} > {MAX_RPC_ARGS})"
        )));
    }
    let mut values = Vec::with_capacity(count);
    for index in 1..=count {
        let key = ScriptValue::Int(index as i64);
        let value = args_list
            .iter()
            .find(|(k, _)| match (k, &key) {
                (ScriptValue::Int(a), ScriptValue::Int(b)) => a == b,
                (ScriptValue::Number(a), ScriptValue::Int(b)) => *a == *b as f64,
                _ => false,
            })
            .map(|(_, v)| v);
        let Some(value) = value else {
            return Ok(failure(format!(
                "gwe.net.rpc: argument {index} is missing"
            )));
        };
        let converted = match value {
            ScriptValue::Str(text) => {
                if text.len() > MAX_RPC_STRING_BYTES {
                    return Ok(failure(format!(
                        "gwe.net.rpc: argument {index} string is {} bytes (max {MAX_RPC_STRING_BYTES})",
                        text.len()
                    )));
                }
                NetRpcValue::Str(text.clone())
            }
            ScriptValue::Int(v) => NetRpcValue::Num(*v as f64),
            ScriptValue::Number(v) if v.is_finite() => NetRpcValue::Num(*v),
            ScriptValue::Number(_) => {
                return Ok(failure(format!(
                    "gwe.net.rpc: argument {index} must be a finite number"
                )));
            }
            ScriptValue::Bool(v) => NetRpcValue::Bool(*v),
            other => {
                return Ok(failure(format!(
                    "gwe.net.rpc: argument {index} must be a string, number or boolean (got {})",
                    other.type_name()
                )));
            }
        };
        values.push(converted);
    }
    match net.queue_rpc(target, name, values) {
        Ok(()) => Ok(table(vec![("ok", ScriptValue::Bool(true))])),
        Err(error) => Ok(failure(error)),
    }
}

/// Builds the Lua argument table passed to `gwe.net._dispatch` (array keys `1..n` + `n`).
pub(crate) fn args_table(args: &[NetRpcValue]) -> ScriptValue {
    let mut entries: Vec<(ScriptValue, ScriptValue)> = Vec::with_capacity(args.len() + 1);
    for (index, arg) in args.iter().enumerate() {
        let value = match arg {
            NetRpcValue::Str(text) => ScriptValue::Str(text.clone()),
            NetRpcValue::Num(number) => ScriptValue::Number(*number),
            NetRpcValue::Bool(flag) => ScriptValue::Bool(*flag),
        };
        entries.push((ScriptValue::Int(index as i64 + 1), value));
    }
    entries.push((
        ScriptValue::Str("n".to_owned()),
        ScriptValue::Int(args.len() as i64),
    ));
    ScriptValue::Table(entries)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn peer(id: u16, name: &str, ping: f32, rtt: f32) -> NetPeerInfo {
        NetPeerInfo {
            id,
            name: name.to_owned(),
            ping,
            rtt,
        }
    }

    #[test]
    fn offline_bridge_reports_no_session() {
        let net = SharedNet::new();
        assert!(net.is_offline());
        assert!(!net.is_server());
        assert!(!net.is_client());
        assert!(!net.is_connected());
        assert_eq!(net.local_peer(), None);
        assert!(net.peers().is_empty());
        assert_eq!(net.stats(), NetStats::default());
        assert_eq!(
            net.queue_rpc(None, "ping", vec![]),
            Err("no active network session".to_owned())
        );
        assert_eq!(net.pending_outgoing(), 0);
    }

    #[test]
    fn session_view_roundtrips_and_set_session_is_idempotent() {
        let net = SharedNet::new();
        let peers = vec![peer(1, "alice", 12.5, 13.0), peer(2, "bob", 20.0, 21.0)];
        net.set_session(true, true, Some(0), peers.clone());
        assert!(!net.is_offline());
        assert!(net.is_server());
        assert!(!net.is_client());
        assert!(net.is_connected());
        assert_eq!(net.local_peer(), Some(0));
        assert_eq!(net.peers(), peers);
        net.set_session(true, true, Some(0), peers.clone());
        assert_eq!(net.peers(), peers);
        net.set_offline(true);
        assert!(net.is_offline());
        assert!(net.peers().is_empty());
    }

    #[test]
    fn queue_rpc_validates_session_payload_and_capacity() {
        let net = SharedNet::new();
        net.set_session(false, true, Some(2), vec![]);
        assert!(net.is_client());
        assert_eq!(net.local_peer(), Some(2));
        net.queue_rpc(None, "chat", vec![NetRpcValue::Str("hi".into())])
            .unwrap();
        assert_eq!(net.pending_outgoing(), 1);
        let calls = net.take_outgoing();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].name, "chat");
        assert_eq!(net.take_outgoing().len(), 0);
        assert_eq!(net.stats().rpc_sent, 1);

        // Payload validation.
        assert!(net.queue_rpc(None, "", vec![]).is_err());
        assert!(net.queue_rpc(None, "bad name", vec![]).is_err());
        assert!(net
            .queue_rpc(None, "x", vec![NetRpcValue::Num(f64::NAN)])
            .is_err());
        assert!(net
            .queue_rpc(
                None,
                "x",
                vec![NetRpcValue::Str("a".repeat(MAX_RPC_STRING_BYTES + 1))]
            )
            .is_err());
        assert!(net
            .queue_rpc(
                None,
                "x",
                vec![NetRpcValue::Bool(true); MAX_RPC_ARGS + 1]
            )
            .is_err());
        // Session not connected.
        net.set_session(false, false, Some(2), vec![]);
        assert_eq!(
            net.queue_rpc(None, "x", vec![]),
            Err("no active network session".to_owned())
        );
        // Queue capacity.
        net.set_session(false, true, Some(2), vec![]);
        for _ in 0..MAX_OUTGOING_RPC {
            net.queue_rpc(None, "spam", vec![]).unwrap();
        }
        assert!(net.queue_rpc(None, "spam", vec![]).is_err());
        assert_eq!(net.take_outgoing().len(), MAX_OUTGOING_RPC);
    }

    #[test]
    fn incoming_queues_are_bounded_and_drop_oldest() {
        let net = SharedNet::new();
        for i in 0..MAX_INCOMING_RPC + 5 {
            net.push_incoming_rpc(1, "rpc", vec![NetRpcValue::Num(i as f64)]);
        }
        assert_eq!(net.pending_incoming(), MAX_INCOMING_RPC);
        let calls = net.take_incoming_rpc();
        assert_eq!(calls.len(), MAX_INCOMING_RPC);
        assert_eq!(calls[0].args, vec![NetRpcValue::Num(5.0)]);
        assert_eq!(net.stats().rpc_dropped, 5);
        assert_eq!(net.stats().rpc_recv, (MAX_INCOMING_RPC + 5) as u64);

        for i in 0..MAX_INCOMING_EVENTS + 3 {
            net.push_named_event(
                "net_damage",
                vec![("target", EventValue::Num(i as f64))],
            );
        }
        assert_eq!(net.pending_events(), MAX_INCOMING_EVENTS);
        let events = net.take_incoming_events();
        assert_eq!(events.len(), MAX_INCOMING_EVENTS);
        assert_eq!(
            events[0].fields[0].1,
            EventValue::Num(3.0),
            "oldest events dropped"
        );
        assert_eq!(net.stats().events_dropped, 3);
        assert_eq!(net.stats().events_recv, (MAX_INCOMING_EVENTS + 3) as u64);
    }

    #[test]
    fn args_table_shape_is_array_plus_count() {
        let value = args_table(&[
            NetRpcValue::Str("a".into()),
            NetRpcValue::Num(2.0),
            NetRpcValue::Bool(true),
        ]);
        let ScriptValue::Table(entries) = value else {
            panic!("expected table");
        };
        assert_eq!(entries.len(), 4);
        assert_eq!(entries[0].0, ScriptValue::Int(1));
        assert_eq!(entries[0].1, ScriptValue::Str("a".into()));
        assert_eq!(entries[1].0, ScriptValue::Int(2));
        assert_eq!(entries[1].1, ScriptValue::Number(2.0));
        assert_eq!(entries[2].0, ScriptValue::Int(3));
        assert_eq!(entries[2].1, ScriptValue::Bool(true));
        assert_eq!(entries[3].0, ScriptValue::Str("n".into()));
        assert_eq!(entries[3].1, ScriptValue::Int(3));
    }

    #[test]
    fn rpc_validator_accepts_boundary_values() {
        assert!(validate_rpc_request(
            "a".repeat(MAX_RPC_NAME_BYTES).as_str(),
            &[NetRpcValue::Str("b".repeat(MAX_RPC_STRING_BYTES))],
        )
        .is_ok());
        assert!(validate_rpc_request("x", &vec![NetRpcValue::Bool(false); MAX_RPC_ARGS]).is_ok());
        assert!(validate_rpc_request(
            "x".repeat(MAX_RPC_NAME_BYTES + 1).as_str(),
            &[]
        )
        .is_err());
        assert!(validate_rpc_request("рус", &[]).is_err());
        assert!(validate_rpc_request("x", &[NetRpcValue::Num(f64::INFINITY)]).is_err());
    }
}
