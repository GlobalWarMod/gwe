//! `Meta` section of a dedicated save (wave 44E): level name + fingerprint, protocol version,
//! world/server configuration summary and the payload codec + validation against the running
//! server.

use gwe_save::{Reader, Writer};

use super::*;
/// `kind` marker stored in `Meta` (guards against loading a non-server save).
pub const SAVE_KIND: &str = "gwe-dedicated-server";
/// Payload version of the `Meta` section.
pub const META_VERSION: u32 = 1;
/// Maximum byte length of a `Meta` string.
const MAX_META_STRING_BYTES: usize = 128;
// ---------------------------------------------------------------------------------------------
// Meta payload
// ---------------------------------------------------------------------------------------------

/// Encodes the `Meta` section payload.
///
/// Plan 67 F1: every string field is checked against the same 128-byte UTF-8
/// limit [`decode_meta`] applies ([`MAX_META_STRING_BYTES`]) and the floats
/// against finiteness before anything is written, so the writer never emits
/// a payload its reader refuses (the save slot stays intact on `Err`). Names
/// are never truncated.
pub fn encode_meta(meta: &DedicatedMeta) -> Result<Vec<u8>, String> {
    let check = |what: &'static str, value: &str| -> Result<(), String> {
        if value.len() > MAX_META_STRING_BYTES {
            return Err(format!(
                "meta: save {what} is {} (limit {MAX_META_STRING_BYTES})",
                value.len()
            ));
        }
        Ok(())
    };
    check("kind", &meta.kind)?;
    check("level", &meta.level)?;
    check("server name", &meta.server_name)?;
    if let Some(module) = &meta.lua_module {
        check("lua module", module)?;
    }
    check("engine version", &meta.engine_version)?;
    for (name, value) in [
        ("interest_radius", meta.interest_radius),
        ("interest_hysteresis", meta.interest_hysteresis),
        ("send_budget_kbps", meta.send_budget_kbps),
        ("near_fraction", meta.near_fraction),
    ] {
        if !value.is_finite() {
            return Err(format!("meta: {name} is not finite ({value})"));
        }
    }
    let mut w = Writer::new();
    w.u32(meta.meta_version);
    w.str(&meta.kind);
    w.str(&meta.level);
    w.raw(&meta.fingerprint);
    w.u32(meta.protocol_version);
    w.u64(meta.sim_tick);
    w.u32(meta.sim_hz);
    w.u32(meta.agents);
    w.u64(meta.server_ticks);
    w.u32(meta.players);
    w.u32(meta.items);
    w.u32(meta.tick_rate);
    w.str(&meta.server_name);
    w.u32(meta.max_clients);
    w.u32(meta.reconnect_grace_s);
    w.u32(meta.snapshot_hz);
    w.f32(meta.interest_radius);
    w.f32(meta.interest_hysteresis);
    w.f32(meta.send_budget_kbps);
    w.f32(meta.near_fraction);
    w.u32(meta.far_rate_divisor);
    w.u32(meta.idle_rate_divisor);
    w.bool(meta.lan_beacon);
    w.u16(meta.lan_port);
    w.bool(meta.alife);
    match &meta.lua_module {
        Some(module) => {
            w.u8(1);
            w.str(module);
        }
        None => w.u8(0),
    }
    w.bool(meta.combat);
    w.u64(meta.saved_at_ms);
    w.str(&meta.engine_version);
    Ok(w.into_vec())
}

/// Decodes and validates the `Meta` section payload.
pub fn decode_meta(bytes: &[u8]) -> Result<DedicatedMeta, String> {
    let mut r = Reader::new(bytes);
    let err = |e: gwe_save::SaveError| format!("meta: {e}");
    let meta_version = r.u32().map_err(err)?;
    if meta_version != META_VERSION {
        return Err(format!(
            "meta payload version {meta_version} (supported {META_VERSION})"
        ));
    }
    let kind = r.str_limited(MAX_META_STRING_BYTES, "kind").map_err(err)?.to_owned();
    let level = r.str_limited(MAX_META_STRING_BYTES, "level").map_err(err)?.to_owned();
    let raw = r.read_exact(16, "fingerprint").map_err(err)?;
    let mut fingerprint = [0u8; 16];
    fingerprint.copy_from_slice(raw);
    let protocol_version = r.u32().map_err(err)?;
    let sim_tick = r.u64().map_err(err)?;
    let sim_hz = r.u32().map_err(err)?;
    let agents = r.u32().map_err(err)?;
    let server_ticks = r.u64().map_err(err)?;
    let players = r.u32().map_err(err)?;
    let items = r.u32().map_err(err)?;
    let tick_rate = r.u32().map_err(err)?;
    let server_name = r.str_limited(MAX_META_STRING_BYTES, "server name").map_err(err)?.to_owned();
    let max_clients = r.u32().map_err(err)?;
    let reconnect_grace_s = r.u32().map_err(err)?;
    let snapshot_hz = r.u32().map_err(err)?;
    let interest_radius = r.f32().map_err(err)?;
    let interest_hysteresis = r.f32().map_err(err)?;
    let send_budget_kbps = r.f32().map_err(err)?;
    let near_fraction = r.f32().map_err(err)?;
    let far_rate_divisor = r.u32().map_err(err)?;
    let idle_rate_divisor = r.u32().map_err(err)?;
    let lan_beacon = r.bool().map_err(err)?;
    let lan_port = r.u16().map_err(err)?;
    let alife = r.bool().map_err(err)?;
    let lua_module = match r.u8().map_err(err)? {
        0 => None,
        1 => Some(r.str_limited(MAX_META_STRING_BYTES, "lua module").map_err(err)?.to_owned()),
        other => return Err(format!("meta: invalid lua flag {other}")),
    };
    let combat = r.bool().map_err(err)?;
    let saved_at_ms = r.u64().map_err(err)?;
    let engine_version = r.str_limited(MAX_META_STRING_BYTES, "engine version").map_err(err)?.to_owned();
    if !r.is_empty() {
        return Err(format!("meta: {} trailing byte(s)", r.remaining()));
    }
    if kind != SAVE_KIND {
        return Err(format!(
            "meta: save kind '{kind}' is not a dedicated server save ('{SAVE_KIND}')"
        ));
    }
    for (name, value) in [
        ("interest_radius", interest_radius),
        ("interest_hysteresis", interest_hysteresis),
        ("send_budget_kbps", send_budget_kbps),
        ("near_fraction", near_fraction),
    ] {
        if !value.is_finite() {
            return Err(format!("meta: {name} is not finite ({value})"));
        }
    }
    Ok(DedicatedMeta {
        kind,
        meta_version,
        level,
        fingerprint,
        protocol_version,
        sim_tick,
        sim_hz,
        agents,
        server_ticks,
        players,
        items,
        tick_rate,
        server_name,
        max_clients,
        reconnect_grace_s,
        snapshot_hz,
        interest_radius,
        interest_hysteresis,
        send_budget_kbps,
        near_fraction,
        far_rate_divisor,
        idle_rate_divisor,
        lan_beacon,
        lan_port,
        alife,
        lua_module,
        combat,
        saved_at_ms,
        engine_version,
    })
}

/// Validates decoded save metadata against the running server's configuration.
pub fn validate_meta(meta: &DedicatedMeta, expect: &SaveExpect<'_>) -> Result<(), String> {
    if meta.level != expect.level {
        return Err(format!(
            "save is for level '{}' (the server runs '{}')",
            meta.level, expect.level
        ));
    }
    if meta.fingerprint != expect.fingerprint {
        return Err(format!(
            "save fingerprint mismatch for level '{}' (level files or the game definitions manifest changed since the save, or the save was written by another identity version)",
            expect.level
        ));
    }
    // Protocol 8 adds gait phase to live player packets. The saved Players
    // section still has the v7 layout and starts a fresh phase after load.
    // Protocol 10 changes interactive prop replication. Dedicated sections
    // written with protocol 9 retain the same on-disk layout.
    // Protocol 13 adds an NPC presentation field to live snapshots.
    if !matches!(meta.protocol_version, 7 | 9 | 10 | 12 | gwe_net::PROTOCOL_VERSION) {
        return Err(format!(
            "save protocol version {} (this build speaks v{})",
            meta.protocol_version,
            gwe_net::PROTOCOL_VERSION
        ));
    }
    if meta.agents as usize != expect.agents {
        return Err(format!(
            "save agent count mismatch: save has {} agents, the server runs {}",
            meta.agents, expect.agents
        ));
    }
    if meta.sim_hz != expect.hz || meta.tick_rate != expect.tick_rate {
        return Err(format!(
            "save tick rate mismatch: save is {} Hz / server tick_rate {} Hz (server runs {} Hz)",
            meta.sim_hz, meta.tick_rate, expect.tick_rate
        ));
    }
    if meta.alife != expect.alife {
        return Err(format!(
            "save ALife mismatch: save was written with ALife {}, the server has ALife {}",
            meta.alife, expect.alife
        ));
    }
    if meta.lua_module != expect.lua_module {
        return Err(format!(
            "save Lua mismatch: save was written with Lua {:?}, the server has Lua {:?}",
            meta.lua_module, expect.lua_module
        ));
    }
    if meta.combat != expect.combat {
        return Err(format!(
            "save combat mismatch: save was written with combat {}, the server has combat {}",
            meta.combat, expect.combat
        ));
    }
    Ok(())
}

