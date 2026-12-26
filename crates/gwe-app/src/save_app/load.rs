//! Save slot loading: container/metadata validation followed by applying the
//! decoded sections to the live app state.

use std::time::{Duration, Instant};

use gwe_save::io::{container_digest, SlotOutcomeKind};
use gwe_save::{validate_slot_name, Limits, LuaSection, Reader, SaveFile, Section};

use crate::cvars_app;

use super::gameplay::{decode_hud, decode_player};
use super::meta::{decode_lua_meta, decode_weather};
use super::preview::decode_preview;
use super::sections::{
    decode_world, find_section, KNOWN_SECTIONS, REQUIRED_SECTIONS,
};
use super::{
    LoadSummary, LoadTargets, SaveStore, SECTION_ACTOR, SECTION_DIALOGS, SECTION_EQUIPMENT,
    SECTION_HUD, SECTION_INVENTORY, SECTION_ITEMS, SECTION_LUA_META, SECTION_PLAYER,
    SECTION_PREVIEW, SECTION_TRADE, SECTION_WEATHER, SECTION_WORLD,
};

fn hex16(bytes: &[u8; 16]) -> String {
    let mut out = String::with_capacity(32);
    for b in bytes {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

/// Error text returned when local save loading is refused because a network session is active
/// (plan 53 N1 centralized load policy).
pub const LOAD_REFUSED_NETWORK_SESSION: &str =
    "local save loading is disabled while a network session is active (--host/--connect): stop the session before loading a save";

/// Plan 53 N1 centralized local-load policy.
///
/// When a host or client network session is active on this thread, replacing the world from
/// a local save (F9, save menu, console `load <slot>`, start-up `--load`) is refused before
/// the file is read or any live state changes: the current world and connection stay intact
/// and replication keeps running. A full authoritative reset with a new epoch (plan 53 N5)
/// is a separate, later feature.
pub fn check_local_load_allowed() -> Result<(), String> {
    if gwe_net_session::net_app::network_session_active() {
        return Err(LOAD_REFUSED_NETWORK_SESSION.to_owned());
    }
    Ok(())
}

/// Reads the bytes of the slot version this load command targets (plan 62 Q1).
///
/// * Waits (bounded by [`super::LOAD_WAIT_PENDING_MS`]) for the revision that
///   was accepted when the command arrived to reach a terminal state.
/// * A **failed** write of that revision is an error: the previous version on
///   disk is not loaded silently. The store remembers the failure, so the next
///   explicit load of the slot takes the last successful version instead.
/// * The bytes read must be exactly the bytes of that revision (size plus the
///   container CRC32): a newer save that replaced them while loading yields an
///   error instead of substituting another version.
/// * A revision that was superseded before it was written (a coalesced
///   autosave) is retried against the new accepted revision.
fn read_slot_version(store: &mut SaveStore, slot: &str) -> Result<Vec<u8>, String> {
    let manager = store.slot_manager();
    let timeout = Duration::from_millis(super::LOAD_WAIT_PENDING_MS);
    let allow_previous = store.take_previous_version_offer(slot);
    let mut attempt = 0usize;
    loop {
        attempt += 1;
        let state = store.slot_revision(slot);
        if state.accepted == 0 {
            // Nothing of this slot went through the writer: read the file as-is.
            return manager
                .load_bytes(slot)
                .map_err(|e| format!("load slot '{slot}': {e}"));
        }
        let settle = store.wait_slot_revision(slot, state.accepted, timeout)?;
        match settle.kind {
            SlotOutcomeKind::Written => {
                let Some(id) = settle.bytes else {
                    return Err(format!(
                        "load slot '{slot}': revision {} has no committed bytes",
                        settle.rev
                    ));
                };
                let bytes = manager
                    .load_bytes(slot)
                    .map_err(|e| format!("load slot '{slot}': {e}"))?;
                let len = bytes.len() as u64;
                if len == id.bytes && container_digest(&bytes) == id.digest {
                    store.clear_previous_version_offer(slot);
                    return Ok(bytes);
                }
                // The file is not the version this command asked for: a newer
                // save replaced it while loading. Retry against the revision
                // that is accepted now; never substitute silently.
                if attempt < 3 {
                    continue;
                }
                return Err(format!(
                    "load slot '{slot}': the slot was replaced by a newer save while loading (revision {} is no longer on disk)",
                    id.rev
                ));
            }
            SlotOutcomeKind::Failed => {
                let detail = settle
                    .error
                    .as_ref()
                    .map(|error| error.to_string())
                    .unwrap_or_else(|| "unknown error".to_owned());
                if allow_previous {
                    // Explicitly requested (the previous load reported the
                    // failure): take the last successful version. A failed
                    // write never renames, so the file is still that version.
                    let bytes = manager.load_bytes(slot).map_err(|e| {
                        format!(
                            "load slot '{slot}': the newest save failed ({detail}) and there is no previous version to load: {e}"
                        )
                    })?;
                    store.clear_previous_version_offer(slot);
                    return Ok(bytes);
                }
                store.offer_previous_version(slot);
                return Err(format!(
                    "load slot '{slot}': the newest save (revision {}) failed: {detail}; the previous version of the slot is still on disk and was NOT loaded — repeat the load to take the last successful version",
                    settle.rev
                ));
            }
            SlotOutcomeKind::Deleted => {
                return Err(format!(
                    "load slot '{slot}': the slot was deleted (revision {})",
                    settle.rev
                ));
            }
            SlotOutcomeKind::Superseded | SlotOutcomeKind::None => {
                if attempt < 3 {
                    continue;
                }
                return Err(format!(
                    "load slot '{slot}': the accepted save was superseded before it was written"
                ));
            }
        }
    }
}

/// Loads `slot` and applies it to `targets`. Validation happens before any
/// live state changes (see the module docs for the transaction limits).
///
/// A pending background write of `slot` is waited for first (bounded by
/// [`super::LOAD_WAIT_PENDING_MS`]) **by revision** (plan 62 Q1): the load
/// waits for the save that was accepted when the command arrived, loads
/// exactly its bytes, and reports a failed write instead of silently loading
/// the previous version. Repeating the load after a reported failure takes the
/// last successful version.
pub fn load_slot(
    store: &mut SaveStore,
    slot: &str,
    targets: &mut LoadTargets<'_>,
) -> Result<LoadSummary, String> {
    // Plan 53 N1: refuse before touching the world/file while a network session is active.
    check_local_load_allowed()?;
    validate_slot_name(slot).map_err(|e| format!("bad slot name '{slot}': {e}"))?;
    let started = Instant::now();
    let raw = read_slot_version(store, slot)?;
    let file = SaveFile::parse(&raw).map_err(|e| format!("load slot '{slot}': {e}"))?;
    let bytes = raw.len() as u64;

    // ---- metadata: level + fingerprint ------------------------------------
    let identity = store.identity()?;
    let meta = &file.metadata;
    if meta.level != identity.level {
        return Err(format!(
            "save '{slot}' is for level '{}', current level is '{}'",
            meta.level, identity.level
        ));
    }
    if meta.fingerprint != identity.fingerprint {
        return Err(format!(
            "save '{slot}' level fingerprint mismatch for '{}' (saved {}, current {}): level.geom / level.cform / level.ltx / system.ltx changed since the save",
            meta.level,
            hex16(&meta.fingerprint),
            hex16(&identity.fingerprint)
        ));
    }

    // ---- section table validation -----------------------------------------
    let mut known: Vec<&Section> = Vec::new();
    let mut unknown: Vec<Section> = Vec::new();
    for section in file.sections() {
        match KNOWN_SECTIONS
            .iter()
            .find(|(name, _)| *name == section.name.as_str())
        {
            Some((_, version)) => {
                if section.version != *version {
                    return Err(format!(
                        "save '{slot}': section '{}' has payload version {} (supported {})",
                        section.name, section.version, version
                    ));
                }
                known.push(section);
            }
            None => {
                if section.is_required() {
                    return Err(format!(
                        "save '{slot}': unknown required section '{}' (written by a newer engine?)",
                        section.name
                    ));
                }
                unknown.push(section.clone());
            }
        }
    }
    macro_rules! find_sec {
        ($name:expr) => {
            find_section(&known, $name)
        };
    }
    for required in REQUIRED_SECTIONS {
        if find_sec!(required).is_none() {
            return Err(format!(
                "save '{slot}': missing required section '{required}'"
            ));
        }
    }

    // ---- decode / validate section payloads before mutating --------------
    let world_data = match find_sec!(SECTION_WORLD) {
        Some(section) => {
            if targets.sim.is_none() {
                return Err(format!(
                    "save '{slot}' contains a world simulation (World/Sim) but this run has no --sim world"
                ));
            }
            Some(decode_world(&section.bytes).map_err(|e| format!("save '{slot}': {e}"))?)
        }
        None => {
            if targets.sim.is_some() {
                return Err(format!(
                    "save '{slot}' has no World/Sim section (written without --sim); cannot load it into a run with a world simulation"
                ));
            }
            None
        }
    };
    if let (Some(world), Some(rt)) = (&world_data, targets.sim.as_deref()) {
        if rt.level != world.level || rt.agents != world.agents as usize || rt.hz != world.hz {
            return Err(format!(
                "save '{slot}': World/Sim is for level '{}' with {} agents at {} Hz; current world is '{}' with {} agents at {} Hz",
                world.level, world.agents, world.hz, rt.level, rt.agents, rt.hz
            ));
        }
        if (rt.dt - world.dt).abs() > 1.0e-9 {
            return Err(format!(
                "save '{slot}': World/Sim step {} s does not match the current world step {} s",
                world.dt, rt.dt
            ));
        }
    }
    let player_data = {
        let section = find_sec!(SECTION_PLAYER).expect("required section checked above");
        decode_player(&section.bytes).map_err(|e| format!("save '{slot}': {e}"))?
    };
    if player_data.is_some() && targets.player.is_none() {
        return Err(format!(
            "save '{slot}' contains first-person player state but this run has no player (start with --play)"
        ));
    }
    let weather_pairs = {
        let section = find_sec!(SECTION_WEATHER).expect("required section checked above");
        decode_weather(&section.bytes).map_err(|e| format!("save '{slot}': {e}"))?
    };
    let hud_data = match find_sec!(SECTION_HUD) {
        Some(section) => decode_hud(&section.bytes).map_err(|e| format!("save '{slot}': {e}"))?,
        None => None,
    };
    // Optional 44D preview section: validated like every known payload but
    // never applied (display metadata only); absent in 44A saves.
    if let Some(section) = find_sec!(SECTION_PREVIEW) {
        decode_preview(&section.bytes).map_err(|e| format!("save '{slot}': {e}"))?;
    }
    let lua_meta = match find_sec!(SECTION_LUA_META) {
        Some(section) => {
            decode_lua_meta(&section.bytes).map_err(|e| format!("save '{slot}': {e}"))?
        }
        None => None,
    };
    let lua_section = {
        let section = find_sec!(gwe_save::LUA_SECTION_NAME).expect("required section checked above");
        let limits = match targets.ui_lua.as_deref() {
            Some(ui) => ui.api().save().limits(),
            None => Limits::default(),
        };
        let parsed = LuaSection::from_section(section, &limits)
            .map_err(|e| format!("save '{slot}': Lua section: {e}"))?;
        if targets.ui_lua.is_none() && !parsed.is_empty() {
            return Err(format!(
                "save '{slot}' contains Lua hook data but no Lua VM is loaded (start with --ui-lua)"
            ));
        }
        if targets.ui_lua.is_none() && parsed.is_empty() {
            None
        } else {
            Some(parsed)
        }
    };
    // Section applicability for the shared gameplay handles.
    for name in [SECTION_EQUIPMENT, SECTION_TRADE, SECTION_DIALOGS] {
        if find_sec!(name).is_some() && targets.ui_lua.is_none() {
            return Err(format!(
                "save '{slot}' contains section '{name}' but this run has no Lua UI pass (--ui-lua)"
            ));
        }
    }

    // ---- apply: World/Sim -------------------------------------------------
    let mut summary = LoadSummary {
        slot: slot.to_owned(),
        bytes,
        sections: known.iter().map(|s| s.name.clone()).collect(),
        unknown_sections: unknown.iter().map(|s| s.name.clone()).collect(),
        ..LoadSummary::default()
    };
    if let (Some(world), Some(rt)) = (&world_data, targets.sim.as_deref_mut()) {
        rt.sim
            .load_snapshot(&world.snapshot)
            .map_err(|e| format!("World/Sim restore: {e}"))?;
        rt.restore_clock_state(world.ticks, world.accumulator);
        summary.sim_restored = true;
    }

    // ---- apply: Player ----------------------------------------------------
    if let Some(data) = &player_data {
        let shared = targets.sim.as_deref_mut().map(|rt| &mut rt.sim.physics);
        let player = targets.player.as_deref_mut().ok_or_else(|| {
            format!("save '{slot}' contains player state but this run has no player")
        })?;
        player.controller.cfg = data.cfg.clone();
        player
            .restore_state(
                glam::Vec3::from_array(data.position),
                glam::Vec3::from_array(data.horizontal_velocity),
                data.velocity[1],
                data.grounded,
                data.yaw,
                data.pitch,
                shared,
            )
            .map_err(|e| format!("Player restore: {e}"))?;
        player.controller.player.velocity = glam::Vec3::from_array(data.velocity);
        player.controller.player.horizontal_velocity =
            glam::Vec3::from_array(data.horizontal_velocity);
        player.controller.player.grounded = data.grounded;
        player.controller.player.spawn = glam::Vec3::from_array(data.spawn);
        player.controller.prev_position = glam::Vec3::from_array(data.prev_position);
        player.controller.set_jump_buffer(data.jump_buffer);
        player.set_pending_jump(data.pending_jump);
        player.set_alpha(data.alpha);
        player
            .player_clock_mut()
            .restore_state(data.clock_acc, data.clock_alpha);
        summary.player_restored = true;
    }

    // ---- shared gameplay handles (cloned Arcs) ----------------------------
    let (inventory, actor, equipment, trade, dialogs) = match targets.ui_lua.as_deref() {
        Some(ui) => {
            let api = ui.api();
            (
                Some(api.inventory().clone()),
                Some(api.actor().clone()),
                Some(api.equipment().clone()),
                Some(api.trade().clone()),
                Some(api.dialogs().clone()),
            )
        }
        None => (
            targets.items.as_deref().map(|app| app.shared_inventory()),
            targets.items.as_deref().map(|app| app.shared_actor()),
            None,
            None,
            None,
        ),
    };
    for (name, payload) in [
        (SECTION_ACTOR, find_sec!(SECTION_ACTOR).map(|s| s.bytes.as_slice())),
        (
            SECTION_INVENTORY,
            find_sec!(SECTION_INVENTORY).map(|s| s.bytes.as_slice()),
        ),
        (
            SECTION_EQUIPMENT,
            find_sec!(SECTION_EQUIPMENT).map(|s| s.bytes.as_slice()),
        ),
        (SECTION_TRADE, find_sec!(SECTION_TRADE).map(|s| s.bytes.as_slice())),
        (
            SECTION_DIALOGS,
            find_sec!(SECTION_DIALOGS).map(|s| s.bytes.as_slice()),
        ),
    ] {
        let Some(bytes) = payload else { continue };
        let mut reader = Reader::new(bytes);
        match name {
            SECTION_ACTOR => match actor.as_ref() {
                Some(handle) => handle
                    .decode_state(&mut reader)
                    .map_err(|e| format!("save '{slot}': {e}"))?,
                None => {
                    // No actor handle in this run: still validate the payload
                    // into a detached state so a corrupt section is rejected.
                    let probe = gwe_lua_api::SharedActor::new(
                        gwe_lua_api::ActorState::default(),
                        gwe_lua_api::SharedInventory::empty(),
                    );
                    probe
                        .decode_state(&mut reader)
                        .map_err(|e| format!("save '{slot}': {e}"))?;
                }
            },
            SECTION_INVENTORY => match inventory.as_ref() {
                Some(handle) => handle
                    .decode_state(&mut reader)
                    .map_err(|e| format!("save '{slot}': {e}"))?,
                None => {
                    let probe = gwe_lua_api::SharedInventory::empty();
                    probe
                        .decode_state(&mut reader)
                        .map_err(|e| format!("save '{slot}': {e}"))?;
                }
            },
            SECTION_EQUIPMENT => {
                let handle = equipment
                    .as_ref()
                    .ok_or_else(|| format!("save '{slot}': no equipment handle in this run"))?;
                handle
                    .decode_state(&mut reader)
                    .map_err(|e| format!("save '{slot}': {e}"))?;
            }
            SECTION_TRADE => {
                let handle = trade
                    .as_ref()
                    .ok_or_else(|| format!("save '{slot}': no trade handle in this run"))?;
                handle
                    .decode_state(&mut reader)
                    .map_err(|e| format!("save '{slot}': {e}"))?;
            }
            SECTION_DIALOGS => {
                let handle = dialogs
                    .as_ref()
                    .ok_or_else(|| format!("save '{slot}': no dialog handle in this run"))?;
                handle
                    .decode_state(&mut reader)
                    .map_err(|e| format!("save '{slot}': {e}"))?;
            }
            _ => {}
        }
        if !reader.is_empty() {
            return Err(format!(
                "save '{slot}': section '{name}' has {} trailing byte(s)",
                reader.remaining()
            ));
        }
    }

    // ---- apply: Items -----------------------------------------------------
    {
        let section = find_sec!(SECTION_ITEMS).expect("required section checked above");
        let mut reader = Reader::new(&section.bytes);
        let present = reader
            .bool()
            .map_err(|e| format!("save '{slot}': Items: {e}"))?;
        if present {
            let items = targets.items.as_deref_mut().ok_or_else(|| {
                format!("save '{slot}' contains world items but this run has no items app")
            })?;
            items
                .decode_state(&mut reader)
                .map_err(|e| format!("save '{slot}': {e}"))?;
            summary.items_restored = true;
        }
        if !reader.is_empty() {
            return Err(format!(
                "save '{slot}': Items has {} trailing byte(s)",
                reader.remaining()
            ));
        }
    }
    if let (Some(cull), Some(items)) = (targets.cull.as_deref_mut(), targets.items.as_deref()) {
        cull.clear_hidden_visuals();
        cull.hide_visuals(items.hidden_visuals().iter().copied());
    }

    // ---- apply: HUD -------------------------------------------------------
    if let Some(hud) = hud_data {
        match targets.ui_lua.as_deref_mut().and_then(|ui| ui.hud_mut()) {
            Some(app) => app.restore_ui_state(hud.open, hud.selected, hud.scroll),
            None => log::warn!(
                target: "gwe_save",
                "save '{slot}': HUD state present but no HUD panel in this run (skipped)"
            ),
        }
    }

    // ---- apply: Weather/Time ---------------------------------------------
    {
        let mut reg = cvars_app::lock(targets.cvars);
        for (name, value) in &weather_pairs {
            reg.set(name, value)
                .map_err(|e| format!("save '{slot}': Weather/Time '{name}': {e}"))?;
        }
    }

    // ---- apply: Lua hooks + module diagnostics ----------------------------
    if let (Some(parsed), Some(ui)) = (lua_section.as_ref(), targets.ui_lua.as_deref_mut()) {
        let api = ui.api();
        let save = api.save();
        save.set_slot(Some(slot));
        match save.invoke_load_hooks(parsed) {
            Ok(report) => {
                summary.lua_hooks = report.hooks_called;
                summary.lua_failures = report.failures.len();
                for failure in &report.failures {
                    log::warn!(
                        target: "gwe_save",
                        "load '{slot}': on_load hook '{}' failed: {}",
                        failure.hook,
                        failure.error
                    );
                }
                for orphan in &report.orphan_blocks {
                    log::warn!(
                        target: "gwe_save",
                        "load '{slot}': saved Lua block '{orphan}' has no matching on_load hook"
                    );
                }
                for unconsumed in &report.unconsumed {
                    log::warn!(
                        target: "gwe_save",
                        "load '{slot}': on_load hook '{}' left {} byte(s) unread",
                        unconsumed.hook,
                        unconsumed.remaining
                    );
                }
                if !report.missing_blocks.is_empty() {
                    log::info!(
                        target: "gwe_save",
                        "load '{slot}': {} on_load hook(s) had no saved block (module starts fresh): {}",
                        report.missing_blocks.len(),
                        report.missing_blocks.join(", ")
                    );
                }
            }
            Err(e) => {
                log::warn!(
                    target: "gwe_save",
                    "load '{slot}': Lua on_load hooks could not run: {e}"
                );
            }
        }
        if let Some(saved_modules) = &lua_meta {
            let current = api.module_names().unwrap_or_default();
            for module in saved_modules {
                if !current.iter().any(|m| m == module) {
                    summary.lua_missing_modules.push(module.clone());
                }
            }
            for module in &current {
                if !saved_modules.iter().any(|m| m == module) {
                    summary.lua_extra_modules.push(module.clone());
                }
            }
            if !summary.lua_missing_modules.is_empty() || !summary.lua_extra_modules.is_empty() {
                log::info!(
                    target: "gwe_save",
                    "load '{slot}': Lua modules differ from the save (saved missing now: [{}], extra now: [{}])",
                    summary.lua_missing_modules.join(", "),
                    summary.lua_extra_modules.join(", ")
                );
            }
        }
    } else if let (Some(parsed), Some(ui)) = (lua_section.as_ref(), targets.ui_lua.as_deref()) {
        // Empty Lua section or no mutable handle: report parsed modules only.
        let api = ui.api();
        if parsed.is_empty() {
            api.save().set_slot(Some(slot));
        }
    }

    // ---- preserved unknown sections ---------------------------------------
    store.set_unknown_sections(unknown);

    summary.load_ms = started.elapsed().as_secs_f64() * 1000.0;
    let line = format!(
        "load: slot '{slot}' ({} bytes, {:.2} ms, level '{}', tick {}, {} section(s), {} unknown, {} lua hook(s), {} lua failure(s))",
        summary.bytes,
        summary.load_ms,
        file.metadata.level,
        file.metadata.tick,
        summary.sections.len(),
        summary.unknown_sections.len(),
        summary.lua_hooks,
        summary.lua_failures
    );
    println!("{line}");
    log::info!(target: "gwe_save", "{line}");
    Ok(summary)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::save_app::{save_to_slot, LoadTargets, SaveInputs, SaveStore};
    use crate::sim_app::SimRuntime;
    use crate::cvars_app;
    use gwe_net::ObjectState;
    use gwe_net_session::net_app::replication::ReplicatedObject;
    use gwe_net_session::net_app::{LevelIdentity, NetSession, NetRole};

    const REAL_ROOT: &str = r"D:\Games\GlobalWarRust";

    fn real_level_ready(level: &str) -> bool {
        std::path::PathBuf::from(REAL_ROOT)
            .join("gamedata")
            .join("levels")
            .join(level)
            .join("level.cform")
            .is_file()
    }

    fn state(x: f32) -> ObjectState {
        ObjectState {
            position: [x, 0.0, 0.0],
            yaw: 0.0,
            pitch: 0.0,
            velocity: [1.0, 0.0, 0.0],
            anim_clip: 1,
            anim_phase: 0.25,
            hp: 100.0,
            flags: 0b11,
        }
    }

    fn object(key: u64, x: f32) -> ReplicatedObject {
        ReplicatedObject {
            key,
            kind: 1,
            state: state(x),
            sector: None,
        }
    }

    #[test]
    fn load_policy_refuses_while_host_or_client_session_is_active() {
        assert!(check_local_load_allowed().is_ok(), "offline load allowed");
        let identity = LevelIdentity::test_scene();
        let host = NetSession::host(0, 2, "Host", identity.clone()).expect("host");
        assert_eq!(host.role(), NetRole::Host);
        assert!(gwe_net_session::net_app::network_session_active());
        let err = check_local_load_allowed().expect_err("host active must refuse");
        assert!(err.contains("network session"), "{err}");
        let addr = host
            .local_addr()
            .expect("host local addr")
            .replace("0.0.0.0", "127.0.0.1");
        let client = NetSession::client(&addr, "Client", identity).expect("client");
        assert_eq!(client.role(), NetRole::Client);
        assert!(gwe_net_session::net_app::network_session_active());
        drop(client);
        assert!(
            gwe_net_session::net_app::network_session_active(),
            "host still active after client closed"
        );
        drop(host);
        assert!(!gwe_net_session::net_app::network_session_active());
        assert!(check_local_load_allowed().is_ok());
    }

    #[test]
    fn active_session_refuses_load_and_keeps_world_and_replication_unchanged() {
        let level = "labx8";
        if !real_level_ready(level) {
            eprintln!("skip: {level} level files are not present under {REAL_ROOT}");
            return;
        }
        // Save at tick 4200 (plan 53 N1 4200 -> 600 scenario).
        let mut saved = SimRuntime::new(REAL_ROOT, level, 1).expect("sim for save");
        saved.sim.tick = 4200;
        saved.tick_once();
        let saved_tick = saved.sim.tick;
        let mut store = SaveStore::new(REAL_ROOT, Some(level));
        let cvars = cvars_app::new_registry();
        let slot = format!("gwe-load-policy-{}", std::process::id());
        save_to_slot(
            &mut store,
            &slot,
            &SaveInputs {
                sim: Some(&saved),
                player: None,
                items: None,
                ui_lua: None,
                cvars: &cvars,
            },
        )
        .expect("save");
        assert_eq!(saved_tick, 4201);

        // Single-player F9 path (no active session) still restores the world.
        let mut offline = SimRuntime::new(REAL_ROOT, level, 1).expect("offline sim");
        offline.sim.tick = 600;
        {
            let mut targets = LoadTargets {
                sim: Some(&mut offline),
                player: None,
                items: None,
                ui_lua: None,
                cull: None,
                cvars: &cvars,
            };
            let summary = load_slot(&mut store, &slot, &mut targets).expect("offline load");
            assert!(summary.sim_restored);
            assert_eq!(offline.sim.tick, 4201, "offline load restores saved tick");
        }

        // Host + client session over loopback, joined.
        let identity = LevelIdentity::test_scene();
        let mut host = NetSession::host_with_replication(
            0,
            2,
            "Host",
            identity.clone(),
            Default::default(),
        )
        .expect("host");
        let addr = host
            .local_addr()
            .expect("host local addr")
            .replace("0.0.0.0", "127.0.0.1");
        let mut client = NetSession::client(&addr, "Client", identity).expect("client");
        let mut joined = false;
        for _ in 0..2000 {
            host.poll();
            client.poll();
            if host.joined_count() == 1 && client.is_connected() {
                joined = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        assert!(joined, "loopback session must join");

        // Ongoing replication baseline.
        let mut objects = vec![object(1, 10.0)];
        host.replicate_tick(gwe_net::Tick::new(100), &objects);
        let mut synced = false;
        for _ in 0..2000 {
            host.poll();
            client.poll();
            if client.replicated_count() == 1 {
                synced = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        assert!(synced, "client must receive the initial snapshot");
        let before = client.replicated_object(0x1_0000).expect("replicated object");
        assert!((before.position[0] - 10.0).abs() < 0.05);

        // Live world at tick 600: local load with active session must be refused before
        // touching the world/connection.
        let mut live = SimRuntime::new(REAL_ROOT, level, 1).expect("live sim");
        live.sim.tick = 600;
        let live_snapshot_before = live.sim.save_snapshot().expect("live snapshot before");
        {
            let mut targets = LoadTargets {
                sim: Some(&mut live),
                player: None,
                items: None,
                ui_lua: None,
                cull: None,
                cvars: &cvars,
            };
            let err = load_slot(&mut store, &slot, &mut targets).expect_err("load refused");
            assert!(err.contains("network session"), "{err}");
        }
        assert_eq!(live.sim.tick, 600, "world tick unchanged after refused load");
        assert_eq!(
            live.sim.save_snapshot().expect("live snapshot after"),
            live_snapshot_before,
            "world state unchanged after refused load"
        );
        assert!(host.joined_count() == 1 && client.is_connected());

        // Replication continues unchanged after the refused load.
        objects[0].state.position[0] = 20.0;
        host.replicate_tick(gwe_net::Tick::new(101), &objects);
        let mut updated = false;
        for _ in 0..2000 {
            host.poll();
            client.poll();
            if let Some(state) = client.replicated_object(0x1_0000) {
                if (state.position[0] - 20.0).abs() < 0.05 {
                    updated = true;
                    break;
                }
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        assert!(updated, "replication must continue after the refused load");
        assert_eq!(live.sim.tick, 600);
        let stats = host.host_replication_stats();
        assert!(stats.snapshots_sent >= 2, "{stats:?}");
        assert!(stats.messages_accepted >= 2, "{stats:?}");
        assert!(stats.envelope_bytes_accepted > 0, "{stats:?}");
        client.shutdown();
        host.shutdown();
    }
}
