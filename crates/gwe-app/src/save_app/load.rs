//! Save slot loading: container/metadata validation followed by applying the
//! decoded sections to the live app state.

use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

use crate::startup::Cancel;
use crate::world_barrier::WorldSwitch;

use gwe_headless::sim::RouteFileCheck;
use gwe_physics::PhysicsWorld;
use gwe_save::io::{container_digest, SlotOutcomeKind};
use gwe_save::{
    validate_slot_name, Limits, LuaSection, Reader, SaveFile, Section, SlotSource, Writer,
};

use crate::cvars_app;
use crate::items_app::ItemsApp;

use super::gameplay::{decode_hud, decode_player, PlayerData};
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
    // Plan 62 §4 T3: the policy is bound to the world and its session role,
    // not to the calling thread — a world whose session was bound on another
    // thread still refuses, and a second world without a session still loads.
    crate::world_barrier::check_local_load()?;
    // Legacy single-thread guard of `gwe_net_session`: kept as an additional
    // refusal only (it can no longer permit a load the world check refuses).
    if gwe_net_session::net_app::network_session_active() {
        return Err(LOAD_REFUSED_NETWORK_SESSION.to_owned());
    }
    Ok(())
}

/// The writer journal is owned by the save store. Legacy imports bypass it.
struct SlotRead {
    raw: Vec<u8>,
    parsed: Option<Result<SaveFile, gwe_save::SaveError>>,
    key: Option<String>,
    revision: u64,
    confirmed_source: Option<SlotSource>,
    recovery: Option<super::meta::PreviousOffer>,
    failed: Option<String>,
}

impl SlotRead {
    fn recheck(&self, store: &SaveStore, slot: &str, limit: usize, cancel: &Cancel) -> Result<u64, String> {
        let current = self.key.as_ref().map_or(0, |key| store.slot_revision(key).accepted);
        // The journal only tracks this writer. An importer may also replace
        // an already committed slot without changing its local revision.
        if self.revision == current {
            let manager = store.slot_manager();
            if let Some(expected) = self.confirmed_source {
                if store.resolve_slot(slot)?.source != expected {
                    return Err(format!("load slot '{slot}': source changed during validation"));
                }
            }
            // Re-read the selected namespace even if the default resolution
            // changes between the check above and opening the file.
            let source = self.confirmed_source.or_else(|| self.key.is_none().then_some(SlotSource::Legacy));
            if self.recovery.is_none() {
                let unchanged = manager.matches_bytes(slot, source, limit, &|| cancel.cancelled(), &self.raw)
                    .map_err(|e| format!("load slot '{slot}': {e}"))?;
                if !unchanged {
                    return Err(format!("load slot '{slot}': file changed during validation"));
                }
                return Ok(current);
            }
            let raw = manager.load_bytes_limited(slot, source, limit, &|| cancel.cancelled())
                .map_err(|e| format!("load slot '{slot}': {e}"))?;
            let raw = if let Some(recovery) = &self.recovery {
                // In recovery the damaged primary is live alongside both
                // generations. Release it before reading the backup again.
                let damaged = super::meta::PreviousOffer::new(SlotSource::Own, current, &raw);
                drop(raw);
                let previous = manager.previous_generation_limited(slot, limit, &|| cancel.cancelled())
                    .map_err(|e| format!("load slot '{slot}': previous generation changed: {e}"))?;
                if !recovery.matches_recovery(current, &previous.bytes, &damaged) {
                    return Err(format!("load slot '{slot}': recovery source changed during validation"));
                }
                previous.bytes
            } else {
                raw
            };
            if self.raw != raw {
                return Err(format!("load slot '{slot}': file changed during validation"));
            }
        }
        Ok(current)
    }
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
///
/// Plan 70 S2: `source` is `Some(SlotSource::Legacy)` for an explicit import
/// of the inherited shared save (read directly, never waited for in the own
/// journal) and `None` for the default resolved load. All spellings use
/// the same case-insensitive journal key.
fn read_slot_version(
    store: &mut SaveStore,
    slot: &str,
    source: Option<SlotSource>,
    limit: usize,
    cancel: &Cancel,
) -> Result<SlotRead, String> {
    let manager = store.slot_manager();
    let load = |name: &str, source| {
        manager.read_checked(name, Some(source), limit, &|| cancel.cancelled())
    };
    let deadline = Instant::now() + Duration::from_millis(super::LOAD_WAIT_PENDING_MS);
    if source == Some(SlotSource::Legacy) {
        store.clear_previous_version_offer(slot);
        return load(slot, SlotSource::Legacy)
            .map(|read| SlotRead { raw: read.raw, parsed: Some(read.parsed), key: None, revision: 0, confirmed_source: None, recovery: None, failed: None })
            .map_err(|e| format!("load slot '{slot}': {e}"));
    }
    let key = gwe_save::ResolvedSlot::key_of(slot);
    let mut attempt = 0usize;
    loop {
        attempt += 1;
        let state = store.slot_revision(&key);
        if state.accepted == 0 {
            // Nothing of this slot went through the writer: read the file as-is.
            let selected = source.unwrap_or(store.resolve_slot(slot)?.source);
            if selected != SlotSource::Own {
                store.clear_previous_version_offer(slot);
            }
            return load(slot, selected)
                .map(|read| SlotRead { raw: read.raw, parsed: Some(read.parsed), key: Some(key), revision: 0, confirmed_source: Some(selected), recovery: None, failed: None })
                .map_err(|e| format!("load slot '{slot}': {e}"));
        }
        let io = store.slot_io_opt().expect("only the writer issues revisions");
        let settle = loop {
            cancel.check()?;
            let remaining = deadline.saturating_duration_since(Instant::now());
            match io.wait_slot_revision(&key, state.accepted, remaining.min(Duration::from_millis(32))) {
                Ok(settle) => break settle,
                Err(gwe_save::WaitSlotError::Timeout { .. }) if Instant::now() < deadline => continue,
                Err(gwe_save::WaitSlotError::Timeout { .. }) => return Err(format!(
                    "save slot '{slot}': pending write timed out after {} ms", super::LOAD_WAIT_PENDING_MS
                )),
                Err(e) => return Err(format!("save slot '{slot}': {e}")),
            }
        };
        // A refused removal is not a failed save. Keep the prior file's
        // validation (and any unacknowledged failure), but bind installation
        // to the latest *accepted* revision, including the failed delete.
        let settle = if settle.kind == SlotOutcomeKind::DeleteFailed {
            match store.slot_io_opt().and_then(|io| io.last_file_operation(&key)) {
                Some(file_op) => file_op,
                None => {
                    let source = source.unwrap_or(store.resolve_slot(slot)?.source);
                    let read = load(slot, source)
                        .map_err(|e| format!("load slot '{slot}': {e}"))?;
                    return Ok(SlotRead {
                        raw: read.raw, parsed: Some(read.parsed), key: Some(key), revision: state.accepted,
                        confirmed_source: Some(source), recovery: None, failed: None,
                    });
                }
            }
        } else {
            settle
        };
        match settle.kind {
            SlotOutcomeKind::Written => {
                let Some(id) = settle.bytes else {
                    return Err(format!(
                        "load slot '{slot}': revision {} has no committed bytes",
                        settle.rev
                    ));
                };
                let read = load(slot, SlotSource::Own)
                    .map_err(|e| format!("load slot '{slot}': {e}"))?;
                let bytes = read.raw;
                let len = bytes.len() as u64;
                if (len == id.bytes && container_digest(&bytes) == id.digest)
                    || read.parsed.is_err()
                {
                    return Ok(SlotRead {
                        raw: bytes, parsed: Some(read.parsed), key: Some(key), revision: state.accepted,
                        confirmed_source: Some(SlotSource::Own), recovery: None, failed: None,
                    });
                }
                // The file is not the version this command asked for: a newer
                // save replaced it while loading. Retry against the revision
                // that is accepted now; never substitute silently.
                if attempt < 3 && store.slot_revision(&key).accepted != state.accepted {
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
                let resolved = store.resolve_slot(slot)?;
                let selected = source.unwrap_or(resolved.source);
                let read = load(&resolved.name, selected).map_err(|e| {
                    format!("load slot '{slot}': newest save failed ({detail}), no previous version to load: {e}")
                })?;
                return Ok(SlotRead {
                    raw: read.raw, parsed: Some(read.parsed), key: Some(key), revision: state.accepted,
                    confirmed_source: Some(selected), recovery: None,
                    failed: Some(format!("revision {} failed: {detail}", settle.rev)),
                });
            }
            SlotOutcomeKind::DeleteFailed => {
                let reason = settle.error.map(|e| e.to_string()).unwrap_or_default();
                return Err(format!("load slot '{slot}': delete failed (revision {}): {reason}", settle.rev));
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

/// Ensures a section reader consumed the whole payload.
fn ensure_consumed(slot: &str, name: &str, reader: &Reader<'_>) -> Result<(), String> {
    if !reader.is_empty() {
        return Err(format!(
            "save '{slot}': section '{name}' has {} trailing byte(s)",
            reader.remaining()
        ));
    }
    Ok(())
}

/// Restores the pre-load equipment state from the `encode_state` snapshot
/// taken right before the tentative `Equipment` decode. `EquipmentState`
/// consists only of the equipped slots and the installed upgrade nodes and
/// both are written by `encode_state`, so the snapshot covers every mutable
/// field of the equipment handle.
fn restore_equipment_snapshot(handle: &gwe_lua_api::SharedEquipment, snapshot: &[u8]) {
    let mut reader = Reader::new(snapshot);
    if let Err(e) = handle.decode_state(&mut reader) {
        debug_assert!(false, "equipment rollback decode rejected: {e}");
        log::error!(
            target: "gwe_save",
            "equipment rollback after a rejected load failed: {e}"
        );
    } else if !reader.is_empty() {
        debug_assert!(
            false,
            "equipment rollback left {} byte(s)",
            reader.remaining()
        );
    }
}

fn rollback_equipment(rollback: &mut Option<(gwe_lua_api::SharedEquipment, Vec<u8>)>) {
    if let Some((handle, snapshot)) = rollback.take() {
        restore_equipment_snapshot(&handle, &snapshot);
    }
}

/// Restores the pre-load item state from the `encode_state` snapshot taken
/// right before the tentative `Items` decode. The payload carries every
/// mutable field of the items app (world items, hidden visuals, taken
/// counter); `spawn_items` is derived from the restored world list.
fn restore_items_snapshot(items: &mut ItemsApp, snapshot: &[u8]) {
    let mut reader = Reader::new(snapshot);
    if let Err(e) = items.decode_state(&mut reader) {
        debug_assert!(false, "items rollback decode rejected: {e}");
        log::error!(
            target: "gwe_save",
            "items rollback after a rejected load failed: {e}"
        );
    } else if !reader.is_empty() {
        debug_assert!(false, "items rollback left {} byte(s)", reader.remaining());
    }
}

/// Snapshot of the live player taken before a load applies the `Player`
/// section (plan 93/S2). The `Player` section is applied first — before the
/// late handles and the world — so a rejected load can put the player back
/// exactly as it was instead of leaving a partially applied section behind.
struct PlayerRollback {
    controller: gwe_net_session::player::PlayerController,
    pending_jump: bool,
    alpha: f32,
    clock_acc: f64,
    clock_alpha: f32,
    character_state: Option<gwe_physics::CharacterResumeState>,
}

impl PlayerRollback {
    /// Captures the controller fields, the gameplay timers and the physics
    /// character state of the live player.
    fn capture(
        player: &crate::player::PlayerSystem,
        shared: Option<&gwe_physics_rapier::RapierPhysicsWorld>,
    ) -> Self {
        let character_state = player
            .physics_world(shared)
            .and_then(|world| world.character_resume_state(player.character));
        Self {
            controller: player.controller.clone(),
            pending_jump: player.pending_jump(),
            alpha: player.alpha(),
            clock_acc: player.player_clock().accumulator(),
            clock_alpha: player.player_clock().alpha(),
            character_state,
        }
    }

    /// Writes the captured player state back (infallible: the values were
    /// taken from the live player).
    fn restore(
        &self,
        player: &mut crate::player::PlayerSystem,
        shared: Option<&mut gwe_physics_rapier::RapierPhysicsWorld>,
    ) {
        player.controller = self.controller.clone();
        player.set_pending_jump(self.pending_jump);
        player.set_alpha(self.alpha);
        player
            .player_clock_mut()
            .restore_state(self.clock_acc, self.clock_alpha);
        if let Some(state) = self.character_state.as_ref() {
            let character = player.character;
            if let Some(world) = player.physics_world_mut(shared) {
                if let Err(e) = world.set_character_resume_state(character, state) {
                    debug_assert!(false, "player rollback state rejected: {e}");
                    log::error!(
                        target: "gwe_save",
                        "player rollback after a rejected load failed: {e}"
                    );
                }
            }
        }
    }
}

/// Puts the live player back to the snapshot captured before the load
/// applied the `Player` section (after a later section was rejected).
fn rollback_player(rollback: &mut Option<PlayerRollback>, targets: &mut LoadTargets<'_>) {
    let Some(saved) = rollback.take() else {
        return;
    };
    let Some(player) = targets.player.as_deref_mut() else {
        return;
    };
    saved.restore(player, targets.sim.as_deref_mut().map(|rt| &mut rt.sim.physics));
}

/// Applies the decoded `Player` section to the live player. The only
/// fallible step is `restore_state` (a missing physics world or an unknown
/// character), and it fails before changing any live state.
fn apply_player(
    player: &mut crate::player::PlayerSystem,
    data: &PlayerData,
    shared: Option<&mut gwe_physics_rapier::RapierPhysicsWorld>,
) -> Result<(), String> {
    player.controller.cfg = data.cfg.clone();
    player.restore_state(
        glam::Vec3::from_array(data.position),
        glam::Vec3::from_array(data.horizontal_velocity),
        data.velocity[1],
        data.grounded,
        data.yaw,
        data.pitch,
        shared,
    )?;
    player.controller.player.velocity = glam::Vec3::from_array(data.velocity);
    player.controller.player.horizontal_velocity =
        glam::Vec3::from_array(data.horizontal_velocity);
    player.controller.player.grounded = data.grounded;
    player.controller.player.spawn = glam::Vec3::from_array(data.spawn);
    player.controller.prev_position = glam::Vec3::from_array(data.prev_position);
    // `restore_state` resets both jump timers through `reset_to`; the saved
    // values are applied afterwards (plan 93/S2: `edge_grace` was missing).
    player.controller.set_jump_buffer(data.jump_buffer);
    player.controller.set_edge_grace(data.edge_grace);
    player.set_pending_jump(data.pending_jump);
    player.set_alpha(data.alpha);
    player
        .player_clock_mut()
        .restore_state(data.clock_acc, data.clock_alpha);
    Ok(())
}

/// Loads `slot` and applies it to `targets` as one transaction (plan 67 T1).
///
/// The container, metadata, section table and every section payload —
/// including the late gameplay sections (`Actor`, `Inventory`, `Equipment`,
/// `Trade`, `Dialogs`, `Items`, HUD, `Weather/Time`, Lua, cvars) — are
/// decoded and validated before any live state changes. The late payloads
/// whose validation needs the live recipient (`Equipment` against the loaded
/// equipment database, `Items` against the live item state) are decoded
/// tentatively right before the world swap with a full `encode_state`
/// snapshot and restored if the world restore itself is rejected. Every
/// other late section is validated into detached throwaway handles, so the
/// commit after the world swap cannot fail: a rejected load leaves the live
/// world (sim/ticks, player, inventory, items, cvars) unchanged.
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
    load_slot_inner(store, slot, None, targets, || {})
}

/// Loads `slot` from the explicitly chosen `source` (plan 70 S2).
///
/// [`SlotSource::Legacy`] imports the inherited save from the shared
/// directory even when the own revision journal of this process reports the
/// own version as deleted; [`SlotSource::Own`] behaves as the default load
/// (the own namespace / revision journal).
#[cfg_attr(not(test), allow(dead_code))]
pub fn load_slot_source(
    store: &mut SaveStore,
    slot: &str,
    source: SlotSource,
    targets: &mut LoadTargets<'_>,
) -> Result<LoadSummary, String> {
    load_slot_inner(store, slot, Some(source), targets, || {})
}

fn load_slot_inner(
    store: &mut SaveStore,
    slot: &str,
    source: Option<SlotSource>,
    targets: &mut LoadTargets<'_>,
    before_install: impl FnOnce(),
) -> Result<LoadSummary, String> {
    let transition = begin_load(store)?;
    let limit = read_limit(store)?;
    let prepared = prepare_slot(store, slot, source, limit, &Cancel::default(), false)?;
    apply_slot(store, slot, targets, transition, prepared, before_install)
}

fn begin_load(store: &SaveStore) -> Result<Option<WorldSwitch>, String> {
    // Refuse before touching the file while a network session is active.
    let transition = match store.world {
        Some(id) => {
            let mut switch = crate::world_barrier::WorldSwitch::begin(id).map_err(|e| e.to_string())?;
            crate::world_barrier::check_local_load_for(id)?;
            if gwe_net_session::net_app::network_session_active() {
                return Err(LOAD_REFUSED_NETWORK_SESSION.to_owned());
            }
            // The window cannot block waiting for a worker which might itself
            // need the main thread. Refuse before any disk IO or mutation.
            let report = switch.drain().map_err(|e| e.to_string())?;
            if report.still_running != 0 {
                return Err(crate::world_barrier::SwitchError::TasksRunning(report.still_running)
                    .to_string());
            }
            Some(switch)
        }
        None => {
            check_local_load_allowed()?;
            None
        }
    };
    Ok(transition)
}

// At verification the original buffer, parsed section payloads, a second
// read and its kind-check parse can coexist. This is a payload limit, not
// an estimate of native physics, VM or allocator overhead.
fn slot_capacity(budget: usize, resident: usize) -> usize {
    (budget.saturating_sub(resident) / 4).saturating_sub(1).min(gwe_save::MAX_FILE_BYTES)
}

fn read_limit(store: &SaveStore) -> Result<usize, String> {
    let budget = crate::startup::mib("GWE_WORLD_RAM_MIB", 3072)?;
    let queued = store.save_io_stats().map_or(0, |stats| stats.pending_bytes as usize);
    let unknown = store.unknown_sections().iter().map(|s| s.bytes.capacity()).sum::<usize>();
    let archived = store.atlas().values().map(|b| b.capacity()).sum::<usize>();
    let resident = store.scene_bytes.saturating_add(queued).saturating_add(unknown).saturating_add(archived);
    let limit = slot_capacity(budget, resident);
    log::info!("memory: load budget={budget} scene={} queued={queued} unknown={unknown} slot_limit={limit}", store.scene_bytes);
    Ok(limit)
}

struct PreparedSlot {
    atlas: super::atlas::Archive,
    file: SaveFile,
    routes: Option<RouteFileCheck>,
    revision: u64,
    key: Option<String>,
    bytes: u64,
    started: Instant,
}

fn prepare_slot(
    store: &mut SaveStore,
    slot: &str,
    source: Option<SlotSource>,
    limit: usize,
    cancel: &Cancel,
    read_routes: bool,
) -> Result<PreparedSlot, String> {
    let _z = gwe_profiler::zone!("save/prepare");
    cancel.check()?;
    validate_slot_name(slot).map_err(|e| format!("bad slot name '{slot}': {e}"))?;
    let started = Instant::now();
    let mut read = read_slot_version(store, slot, source, limit, cancel)
        .inspect_err(|_| store.clear_previous_version_offer(slot))?;
    cancel.check()?;
    let mut file = match read.parsed.take().expect("initial checked read") {
        Ok(file) => {
            if let (Some(detail), Some(source)) = (&read.failed, read.confirmed_source) {
                let offer = super::meta::PreviousOffer::new(source, read.revision, &read.raw);
                if !store.confirm_previous(slot, offer) {
                    return Err(format!(
                        "load slot '{slot}': the newest save ({detail}), the previous version of the slot is still on disk at tick {} and was NOT loaded — repeat the load to take the last successful version",
                        file.metadata.tick
                    ));
                }
            }
            store.clear_previous_version_offer(slot);
            file
        }
        Err(error) if read.confirmed_source == Some(SlotSource::Own)
            && !matches!(error, gwe_save::SaveError::UnsupportedVersion { .. }) => {
            let (_, previous, parsed) = store.slot_manager().previous_generation_parsed(slot, limit, &|| cancel.cancelled()).map_err(|why| {
                store.clear_previous_version_offer(slot);
                format!("load slot '{slot}': {error}, no usable previous generation: {why}")
            })?;
            let offer = super::meta::PreviousOffer::recovery(read.revision, &previous, &read.raw);
            if !store.confirm_previous(slot, offer) {
                return Err(format!(
                    "load slot '{slot}': {error}, previous generation tick {} (revision {}) was NOT loaded — repeat the load to confirm recovery",
                    parsed.metadata.tick, read.revision
                ));
            }
            read.recovery = Some(super::meta::PreviousOffer::recovery(read.revision, &previous, &read.raw));
            read.raw = previous;
            parsed
        }
        Err(error) => {
            store.clear_previous_version_offer(slot);
            return Err(format!("load slot '{slot}': {error}"));
        }
    };
    let bytes = read.raw.len() as u64;

    // ---- metadata: level + fingerprint ------------------------------------
    cancel.check()?;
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
            "save '{slot}' level fingerprint mismatch for '{}' (saved {}, current {}): level.geom / level.cform / level.ltx / configs (game definitions manifest) changed since the save, or the save was written by another identity version",
            meta.level,
            hex16(&meta.fingerprint),
            hex16(&identity.fingerprint)
        ));
    }

    cancel.check()?;
    let atlas = super::atlas::take(&mut file, |name, bytes| {
        cancel.check()?;
        crate::journey::validate_archive(name, bytes)
    })?;
    let routes = if read_routes && file.sections().iter().any(|s| s.name == SECTION_WORLD) {
        let level = store.level().ok_or("no mounted level for route validation")?;
        Some(RouteFileCheck::read(store.root(), level, || cancel.cancelled())?)
    } else {
        None
    };
    if read.recheck(store, slot, limit, cancel)? != read.revision {
        return Err(format!("load slot '{slot}': revision changed during validation"));
    }
    cancel.check()?;
    Ok(PreparedSlot { atlas, file, routes, revision: read.revision, key: read.key, bytes, started })
}

// Only the owner holds the switch. Closing the window drops it immediately,
// even when a native read has not returned yet.
struct LoadRequest {
    transition: Option<WorldSwitch>,
    // Explicit shared imports are independent of the own writer's journal.
    revision: Option<u64>,
    #[cfg(feature = "alloc-report")]
    _sample: Option<crate::alloc_report::LoadSample>,
}

struct ReadResult {
    reader: SaveStore,
    result: Result<PreparedSlot, String>,
}

impl LoadRequest {
    fn begin(store: &SaveStore, slot: &str, source: Option<SlotSource>) -> Result<Self, String> {
        Ok(Self {
            transition: begin_load(store)?,
            revision: (source != Some(SlotSource::Legacy))
                .then(|| store.slot_revision(&gwe_save::ResolvedSlot::key_of(slot)).accepted),
            #[cfg(feature = "alloc-report")]
            _sample: crate::alloc_report::LoadSample::start(),
        })
    }

    fn finish(
        self,
        store: &mut SaveStore,
        slot: &str,
        targets: &mut LoadTargets<'_>,
        output: ReadResult,
    ) -> Result<LoadSummary, String> {
        if store.world != self.transition.as_ref().map(WorldSwitch::world)
            || store.level() != output.reader.level()
            || self.revision.is_some_and(|revision| {
                store.slot_revision(&gwe_save::ResolvedSlot::key_of(slot)).accepted != revision
            })
        {
            return Err(format!("load slot '{slot}': world or revision changed while reading"));
        }
        if self.transition.is_none() {
            check_local_load_allowed()?;
        }
        store.accept_read_context(output.reader);
        apply_slot(store, slot, targets, self.transition, output.result?, || {})
    }
}

fn read_job(
    mut reader: SaveStore,
    slot: &str,
    source: Option<SlotSource>,
    limit: usize,
    cancel: &Cancel,
) -> ReadResult {
    let result = prepare_slot(&mut reader, slot, source, limit, cancel, true);
    ReadResult { reader, result }
}

/// Keep startup pumping events during disk IO, including a cold fingerprint.
pub(crate) fn load_startup(
    startup: &mut crate::startup::Startup,
    store: &mut SaveStore,
    slot: &str,
    targets: &mut LoadTargets<'_>,
) -> Result<Option<Result<LoadSummary, String>>, String> {
    let (request, limit) = match LoadRequest::begin(store, slot, None).and_then(|r| Ok((r, read_limit(store)?))) {
        Ok(pair) => pair,
        Err(e) => return Ok(Some(Err(e))),
    };
    let reader = store.read_context();
    let name = slot.to_owned();
    let output = startup.run("slot", move |cancel| read_job(reader, &name, None, limit, &cancel))?;
    Ok(output.map(|output| request.finish(store, slot, targets, output)))
}

pub(crate) struct QuickRead {
    slot: String,
    request: Option<LoadRequest>,
    cancel: Cancel,
    rx: mpsc::Receiver<ReadResult>,
    ready: Option<ReadResult>,
}

impl QuickRead {
    pub fn start(store: &mut SaveStore) -> Result<Self, String> {
        let read = Self::start_slot(store, super::QUICK_SLOT, None)?;
        log::info!("quick load (F9): reading slot");
        Ok(read)
    }

    /// Pin the source of the selected row even if a namesake appears on disk.
    pub(crate) fn start_menu(
        store: &mut SaveStore,
        slot: &str,
        source: SlotSource,
    ) -> Result<Self, String> {
        let read = Self::start_slot(store, slot, Some(source))?;
        log::info!("save-menu: reading slot '{slot}' ({})", source.label());
        Ok(read)
    }

    pub(crate) fn slot(&self) -> &str {
        &self.slot
    }

    fn start_slot(
        store: &mut SaveStore,
        slot: &str,
        source: Option<SlotSource>,
    ) -> Result<Self, String> {
        if store.reader.upgrade().is_some() {
            return Err("previous slot read is still stopping".into());
        }
        let request = LoadRequest::begin(store, slot, source)?;
        let limit = read_limit(store)?;
        let reader = store.read_context();
        let lease = Arc::new(());
        store.reader = Arc::downgrade(&lease);
        let cancel = Cancel::default();
        let worker_cancel = cancel.clone();
        let (tx, rx) = mpsc::sync_channel(1);
        let name = slot.to_owned();
        std::thread::Builder::new().name("gwe-load-slot".into()).spawn(move || {
            let output = read_job(reader, &name, source, limit, &worker_cancel);
            drop(lease);
            if !worker_cancel.cancelled() {
                let _ = tx.send(output);
            }
        }).map_err(|e| format!("start slot load: {e}"))?;
        Ok(Self { slot: slot.to_owned(), request: Some(request), cancel, rx, ready: None })
    }

    /// Bound redraw polling while no frame is presented. A result received
    /// here is consumed on the next dispatch, after pending close/input events.
    pub fn wait_for_redraw(&mut self) {
        self.ready = self.rx.recv_timeout(Duration::from_millis(4)).ok();
    }

    pub fn poll(
        &mut self,
        store: &mut SaveStore,
        targets: &mut LoadTargets<'_>,
    ) -> std::task::Poll<Result<LoadSummary, String>> {
        use std::task::Poll;
        let output = match self.ready.take().map(Ok).unwrap_or_else(|| self.rx.try_recv()) {
            Ok(output) => output,
            Err(mpsc::TryRecvError::Empty) => return Poll::Pending,
            Err(mpsc::TryRecvError::Disconnected) => return Poll::Ready(Err("slot reader stopped".into())),
        };
        let request = self.request.take().expect("completed read consumed once");
        Poll::Ready(request.finish(store, &self.slot, targets, output))
    }
}

impl Drop for QuickRead {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

fn apply_slot(
    store: &mut SaveStore,
    slot: &str,
    targets: &mut LoadTargets<'_>,
    mut transition: Option<WorldSwitch>,
    prepared: PreparedSlot,
    before_install: impl FnOnce(),
) -> Result<LoadSummary, String> {
    let _z = gwe_profiler::zone!("save/load");
    let PreparedSlot { atlas, file, routes, revision, key, bytes, started } = prepared;
    // ---- section table validation -----------------------------------------
    let mut known: Vec<&Section> = Vec::new();
    let mut unknown: Vec<Section> = Vec::new();
    for section in file.sections() {
        match KNOWN_SECTIONS
            .iter()
            .find(|(name, _)| *name == section.name.as_str())
        {
            Some((_, version)) => {
                let legacy_progress = matches!(
                    (section.name.as_str(), section.version),
                    (SECTION_ACTOR, 1..=3) | (SECTION_DIALOGS, 1)
                );
                if section.version != *version && !legacy_progress {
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
        // Plan 70 B1: compare the two actually created worlds with the agent
        // count stored in the save (also an actual count, not a requested
        // limit); `rt.agents` is the request and may exceed map capacity.
        let current_agents = rt.sim.agent_count();
        if rt.level != world.level || current_agents != world.agents as usize || rt.hz != world.hz {
            return Err(format!(
                "save '{slot}': World/Sim is for level '{}' with {} agents at {} Hz; current world is '{}' with {} agents at {} Hz",
                world.level, world.agents, world.hz, rt.level, current_agents, rt.hz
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
    let motion = find_sec!(super::SECTION_MOTION)
        .map(|section| super::gameplay::decode_motion(&section.bytes))
        .transpose()?;
    if motion.is_some() && player_data.is_none() {
        return Err("PlayerMotion without player".into());
    }
    if player_data.is_some() && targets.player.is_none() {
        return Err(format!(
            "save '{slot}' contains first-person player state but this run has no player (start with --play)"
        ));
    }
    let weather_pairs = {
        let section = find_sec!(SECTION_WEATHER).expect("required section checked above");
        decode_weather(&section.bytes).map_err(|e| format!("save '{slot}': {e}"))?
    };
    let runoff = find_sec!(super::runoff::SECTION)
        .map(|section| super::runoff::decode(&section.bytes))
        .transpose()
        .map_err(|e| format!("save '{slot}': {e}"))?;
    // Validate the Weather/Time values against a copy of the live registry
    // (same definitions and flags): an out-of-range value is rejected before
    // any live state changes, and the commit below cannot fail.
    {
        let reg = cvars_app::lock(targets.cvars);
        let mut probe = reg.clone();
        for (name, value) in &weather_pairs {
            probe
                .set(name, value)
                .map_err(|e| format!("save '{slot}': Weather/Time '{name}': {e}"))?;
        }
    }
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

    // ---- validate the late gameplay sections before mutating --------------
    // Cloned Arcs of the live shared handles: the detached probes below never
    // touch the live objects, and the commits after the world swap reuse
    // these handles.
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
    let physics_state = match (targets.props.as_deref().filter(|props| props.persistent()), find_sec!(super::SECTION_PHYSICS)) {
        (Some(props), Some(section)) => Some(
            crate::moving_prop::PhysicsState::decode(&section.bytes, props, actor.is_some())
                .map_err(|e| format!("InteractivePhysics: {e}"))?,
        ),
        (Some(_), None) => Some(crate::moving_prop::PhysicsState::default()),
        (None, Some(_)) => return Err("save requires --moving-prop interactive for this level".into()),
        (None, None) => None,
    };
    if physics_state.is_some() && targets.sim.is_none()
        && targets.player.as_deref().and_then(|pl| pl.physics_world(None)).is_none()
    {
        return Err("InteractivePhysics requires a physics world".into());
    }
    let ragdoll_state = match find_sec!(super::SECTION_RAGDOLLS) {
        Some(section) => {
            if world_data.is_none() || targets.sim.is_none() || physics_state.is_none() {
                return Err("NPC/Ragdolls requires World/Sim and interactive physics".into());
            }
            crate::moving_prop::ragdolls::RagdollState::decode(&section.bytes)
                .map_err(|e| format!("NPC/Ragdolls: {e}"))?
        }
        None => crate::moving_prop::ragdolls::RagdollState::default(),
    };
    // Actor / Inventory: the payload is decoded into a throwaway handle (the
    // validation does not depend on the live state), so the commit below is
    // guaranteed to accept the same bytes.
    if let Some(section) = find_sec!(SECTION_ACTOR) {
        let matches_version = match section.version {
            1 => section.bytes.len() <= 24,
            2 => section.bytes.get(24..28) == Some(b"ACT2"),
            3 => section.bytes.get(24..28) == Some(b"ACT3"),
            4 => section.bytes.get(24..28) == Some(b"ACT4"),
            _ => false,
        };
        if !matches_version {
            return Err(format!("save '{slot}': actor: payload does not match version {}", section.version));
        }
        let mut reader = Reader::new(&section.bytes);
        let probe = gwe_lua_api::SharedActor::new(
            gwe_lua_api::ActorState::default(),
            gwe_lua_api::SharedInventory::empty(),
        );
        probe
            .decode_state(&mut reader)
            .map_err(|e| format!("save '{slot}': {e}"))?;
        ensure_consumed(slot, SECTION_ACTOR, &reader)?;
    }
    if let Some(section) = find_sec!(SECTION_INVENTORY) {
        let mut reader = Reader::new(&section.bytes);
        let probe = gwe_lua_api::SharedInventory::empty();
        probe
            .decode_state(&mut reader)
            .map_err(|e| format!("save '{slot}': {e}"))?;
        ensure_consumed(slot, SECTION_INVENTORY, &reader)?;
    }
    if find_sec!(SECTION_EQUIPMENT).is_some() && equipment.is_none() {
        return Err(format!("save '{slot}': no equipment handle in this run"));
    }
    if let Some(section) = find_sec!(SECTION_TRADE) {
        if trade.is_none() {
            return Err(format!("save '{slot}': no trade handle in this run"));
        }
        let mut reader = Reader::new(&section.bytes);
        let probe = gwe_lua_api::SharedTrade::empty();
        probe
            .decode_state(&mut reader)
            .map_err(|e| format!("save '{slot}': {e}"))?;
        ensure_consumed(slot, SECTION_TRADE, &reader)?;
    }
    if let Some(section) = find_sec!(SECTION_DIALOGS) {
        if dialogs.is_none() {
            return Err(format!("save '{slot}': no dialog handle in this run"));
        }
        let mut reader = Reader::new(&section.bytes);
        let probe = gwe_lua_api::SharedDialogs::empty();
        probe
            .decode_version(&mut reader, Some(section.version))
            .map_err(|e| format!("save '{slot}': {e}"))?;
        ensure_consumed(slot, SECTION_DIALOGS, &reader)?;
    }
    // Items: the present flag and the recipient are checked now, plus the
    // trailing bytes of an absent payload. A present payload is decoded into
    // the live app tentatively below (its validation does not depend on the
    // current item state and a decode error leaves it untouched).
    let items_present = {
        let section = find_sec!(SECTION_ITEMS).expect("required section checked above");
        let mut reader = Reader::new(&section.bytes);
        let present = reader
            .bool()
            .map_err(|e| format!("save '{slot}': Items: {e}"))?;
        if present && targets.items.is_none() {
            return Err(format!(
                "save '{slot}' contains world items but this run has no items app"
            ));
        }
        if !present && !reader.is_empty() {
            return Err(format!(
                "save '{slot}': Items has {} trailing byte(s)",
                reader.remaining()
            ));
        }
        present
    };

    // All detached validation is complete. A host may have started or the
    // slot may have changed since we began. Close the race before the first
    // live mutation. Early returns below release the world without a new epoch.
    let current = key.as_ref().map_or(0, |key| store.slot_revision(key).accepted);
    if transition.is_none() && current != revision {
        return Err(format!("load slot '{slot}': revision changed during validation"));
    }
    let permit = if let Some(switch) = transition.as_mut() {
        let epoch = targets.sim.as_deref().map_or(switch.from_epoch(), |rt| rt.world_epoch());
        switch.verify(epoch, revision, current).map_err(|e| e.to_string())?;
        before_install();
        if gwe_net_session::net_app::network_session_active() {
            return Err(LOAD_REFUSED_NETWORK_SESSION.to_owned());
        }
        Some(switch.start_install().map_err(|e| e.to_string())?)
    } else {
        None
    };

    // ---- apply -------------------------------------------------------------
    let mut summary = LoadSummary {
        slot: slot.to_owned(),
        bytes,
        sections: known.iter().map(|s| s.name.clone()).collect(),
        unknown_sections: unknown.iter().map(|s| s.name.clone()).collect(),
        ..LoadSummary::default()
    };

    let mut pending_lua = None;
    // Fail before installing any gameplay handles or publishing a new epoch.
    if let (Some(parsed), Some(ui)) = (lua_section.as_ref(), targets.ui_lua.as_deref()) {
        let save = ui.api().save();
        let previous = save.slot();
        save.set_slot(Some(slot));
        let result = save.prepare_load_hooks_strict(parsed);
        save.set_slot(previous.as_deref());
        let (report, journal) = result
            .map_err(|e| format!("load '{slot}': Lua hooks: {e}"))?;
        summary.lua_hooks = report.hooks_called;
        pending_lua = Some(journal);
    }

    // ---- apply: Player (plan 93/S2) ---------------------------------------
    // The `Player` section is applied before the late handles and the world:
    // `restore_state` is its only fallible live step and it fails before
    // changing any live state, so a rejected restore returns the load error
    // with nothing else applied — no false `player_restored` and no partial
    // load. The previous player state is captured so a later rejected section
    // puts the player back as well.
    let mut player_rollback: Option<PlayerRollback> = None;
    if let Some(data) = &player_data {
        let player = targets
            .player
            .as_deref_mut()
            .expect("player recipient checked above");
        let saved = PlayerRollback::capture(
            player,
            targets.sim.as_deref().map(|rt| &rt.sim.physics),
        );
        let shared = targets.sim.as_deref_mut().map(|rt| &mut rt.sim.physics);
        if let Err(e) = apply_player(player, data, shared).and_then(|()| {
            if let Some(state) = motion {
                player.controller.restore_motion(state)?;
            }
            Ok(())
        }) {
            saved.restore(
                player,
                targets.sim.as_deref_mut().map(|rt| &mut rt.sim.physics),
            );
            return Err(format!("save '{slot}': Player restore: {e}"));
        }
        player_rollback = Some(saved);
        summary.player_restored = true;
    }

    // Late sections whose validation needs the live recipient: decode now
    // (`decode_state` validates the whole payload before committing, so a
    // rejected payload leaves the recipient unchanged) and remember an
    // `encode_state` snapshot in case a later step of the load is rejected.
    let mut equipment_rollback: Option<(gwe_lua_api::SharedEquipment, Vec<u8>)> = None;
    if let (Some(handle), Some(section)) = (equipment.as_ref(), find_sec!(SECTION_EQUIPMENT)) {
        let mut w = Writer::new();
        handle.encode_state(&mut w);
        let snapshot = w.into_vec();
        let mut reader = Reader::new(&section.bytes);
        if let Err(e) = handle.decode_state(&mut reader) {
            rollback_player(&mut player_rollback, targets);
            return Err(format!("save '{slot}': {e}"));
        }
        if !reader.is_empty() {
            restore_equipment_snapshot(handle, &snapshot);
            rollback_player(&mut player_rollback, targets);
            return Err(format!(
                "save '{slot}': section '{SECTION_EQUIPMENT}' has {} trailing byte(s)",
                reader.remaining()
            ));
        }
        equipment_rollback = Some((handle.clone(), snapshot));
    }
    let mut items_rollback: Option<Vec<u8>> = None;
    let mut items_error: Option<String> = None;
    if items_present {
        let section = find_sec!(SECTION_ITEMS).expect("required section checked above");
        let items = targets.items.as_deref_mut().expect("checked above");
        let mut w = Writer::new();
        items.encode_state(&mut w);
        let snapshot = w.into_vec();
        let mut reader = Reader::new(&section.bytes);
        // Skip the present flag validated above.
        let _present = reader.bool().expect("present flag validated above");
        if let Err(e) = items.decode_state(&mut reader) {
            restore_items_snapshot(items, &snapshot);
            items_error = Some(format!("save '{slot}': {e}"));
        } else if !reader.is_empty() {
            let trailing = reader.remaining();
            restore_items_snapshot(items, &snapshot);
            items_error = Some(format!(
                "save '{slot}': Items has {trailing} trailing byte(s)"
            ));
        } else {
            summary.items_restored = true;
            items_rollback = Some(snapshot);
        }
    }
    if let Some(e) = items_error {
        // The rejected Items payload was rolled back above; undo the earlier
        // Player / Equipment state so the load leaves no partial result.
        rollback_equipment(&mut equipment_rollback);
        rollback_player(&mut player_rollback, targets);
        return Err(e);
    }

    // ---- apply: World/Sim -------------------------------------------------
    let mut world_error: Option<String> = None;
    if let (Some(world), Some(rt)) = (&world_data, targets.sim.as_deref_mut()) {
        let result = match routes {
            Some(files) => files.restore(&mut rt.sim, &world.snapshot),
            None => rt.sim.load_parsed_snapshot(&world.snapshot),
        };
        if let Err(e) = result {
            world_error = Some(format!("World/Sim restore: {e}"));
        } else {
            rt.restore_clock_state(world.ticks, world.accumulator);
            summary.sim_restored = true;
        }
    }
    if let Some(e) = world_error {
        // The rejected snapshot did not replace the world; undo the tentative
        // Player / Items / Equipment state so the load leaves no partial
        // result.
        if let Some(snapshot) = items_rollback.take() {
            if let Some(items) = targets.items.as_deref_mut() {
                restore_items_snapshot(items, &snapshot);
            }
        }
        rollback_equipment(&mut equipment_rollback);
        rollback_player(&mut player_rollback, targets);
        return Err(e);
    }
    if let Some(physics_state) = physics_state {
        let props = targets.props.as_deref_mut().expect("validated interactive props");
        if let Some(rt) = targets.sim.as_deref_mut() {
            props.restore_state(&mut rt.sim.physics, physics_state, actor.as_ref())?;
            props.ragdolls.restore_state(&mut rt.sim, ragdoll_state);
            props.sync_passages(&mut rt.sim);
        } else {
            let world = targets.player.as_deref_mut().and_then(|pl| pl.physics_world_mut(None))
                .expect("validated interactive physics world");
            props.restore_state(world, physics_state, actor.as_ref())?;
        }
    }
    // The world and the player were restored: the tentative snapshots are no
    // longer needed.
    let _ = items_rollback.take();
    let _ = equipment_rollback.take();
    let _ = player_rollback.take();

    // ---- apply: shared gameplay handles -----------------------------------
    // Actor / Inventory / Trade / Dialogs were validated into detached probes
    // above: the same bytes are accepted here without a possible error.
    if let (Some(handle), Some(section)) = (actor.as_ref(), find_sec!(SECTION_ACTOR)) {
        let mut reader = Reader::new(&section.bytes);
        if let Err(e) = handle.decode_state(&mut reader) {
            debug_assert!(false, "validated Actor section rejected on commit: {e}");
            log::error!(target: "gwe_save", "save '{slot}': Actor commit failed: {e}");
        }
    }
    if let (Some(handle), Some(section)) = (inventory.as_ref(), find_sec!(SECTION_INVENTORY)) {
        let mut reader = Reader::new(&section.bytes);
        if let Err(e) = handle.decode_state(&mut reader) {
            debug_assert!(false, "validated Inventory section rejected on commit: {e}");
            log::error!(
                target: "gwe_save",
                "save '{slot}': Inventory commit failed: {e}"
            );
        }
    }
    if let (Some(handle), Some(section)) = (trade.as_ref(), find_sec!(SECTION_TRADE)) {
        let mut reader = Reader::new(&section.bytes);
        if let Err(e) = handle.decode_state(&mut reader) {
            debug_assert!(false, "validated Trade section rejected on commit: {e}");
            log::error!(target: "gwe_save", "save '{slot}': Trade commit failed: {e}");
        }
    } else if let Some(handle) = trade.as_ref() {
        // Plan 74 S2 (second boundary): a compatible slot without a `Trade`
        // section (a save of a run without the Lua gameplay pass) starts the
        // trade state of this world from the initial state of the opened root
        // instead of keeping the previous world's traders and stock.
        if !handle.reset_to_configs() {
            log::warn!(
                target: "gwe_save",
                "save '{slot}': section '{SECTION_TRADE}' is missing and the trade handle has no config source to reset to; keeping the current traders"
            );
        }
    }
    if let (Some(handle), Some(section)) = (dialogs.as_ref(), find_sec!(SECTION_DIALOGS)) {
        let mut reader = Reader::new(&section.bytes);
        if let Err(e) = handle.decode_version(&mut reader, Some(section.version)) {
            debug_assert!(false, "validated Dialogs section rejected on commit: {e}");
            log::error!(
                target: "gwe_save",
                "save '{slot}': Dialogs commit failed: {e}"
            );
        }
    } else if let Some(handle) = dialogs.as_ref() {
        // Plan 101A/S1: a save without a `Dialogs` section (written without
        // the Lua gameplay pass) starts the loaded world from the initial
        // dialogue state instead of keeping the previous world's facts,
        // infos, relation and faction.
        handle.reset_state();
        log::debug!(
            target: "gwe_save",
            "save '{slot}': section '{SECTION_DIALOGS}' is missing; dialogue state reset to the initial state"
        );
    }
    if let Some(handle) = equipment.as_ref() {
        if find_sec!(SECTION_EQUIPMENT).is_none() {
            // Plan 101A/S1: same initial-state rule for the equipment of a
            // save without an `Equipment` section (nothing equipped / no
            // installed upgrades; the previous world's gear must not remain).
            handle.reset_state();
            log::debug!(
                target: "gwe_save",
                "save '{slot}': section '{SECTION_EQUIPMENT}' is missing; equipment state reset to the initial state"
            );
        } else if let Some(inv) = inventory.as_ref() {
            handle.migrate_instances(inv);
        }
    }
    if let (Some(cull), Some(items)) = (targets.cull.as_deref_mut(), targets.items.as_deref()) {
        cull.restore_items(items);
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
        let mut loaded_state: Option<String> = None;
        let _ = reg.set("r_puddle_state", "");
        let _ = reg.set(crate::climate::LEAF_LITTER_STATE, "");
        // A pre-climate slot cannot inherit tracks from the previous world.
        if !weather_pairs.iter().any(|(k,_)| k == crate::climate::SNOW_STATE) {
            let _ = reg.set(crate::climate::SNOW_STATE, "");
        }
        for (name, value) in &weather_pairs {
            if let Err(e) = reg.set(name, value) {
                // Values were validated against a copy of this registry above.
                debug_assert!(false, "validated Weather/Time cvar rejected on commit: {e}");
                log::warn!(
                    target: "gwe_save",
                    "save '{slot}': Weather/Time '{name}': {e}"
                );
            } else if name == crate::weather_app::DYNAMIC_STATE_CVAR {
                loaded_state = Some(value.clone());
            }
        }
        drop(reg);
        // Plan 68 D1: the saved dynamic-weather machine state is a one-shot
        // restore command with its own load generation — the weather world
        // owner applies it once before its next tick, never from the cvar
        // string publication (a repeated load of the same slot works too).
        crate::weather_app::note_load_state(targets.cvars, loaded_state.as_deref().unwrap_or(""));
    }

    // ---- publish slot + module diagnostics --------------------------------
    if let Some(ui) = targets.ui_lua.as_deref() {
        let api = ui.api();
        api.save().set_slot(Some(slot));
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
    }

    // ---- preserved unknown sections ---------------------------------------
    store.runoff_restore = Some(runoff.filter(|_| super::runoff_enabled(targets.cvars)));
    *store.atlas_mut() = atlas;
    store.set_unknown_sections(unknown);

    // Plan 70 S2: a successful load (including an explicit legacy import)
    // ends any pending "load the previous revision" offer of the slot.
    store.clear_previous_version_offer(slot);

    if let Some(permit) = permit {
        let epoch = permit.finish();
        debug_assert!(targets.sim.as_deref().is_none_or(|rt| rt.world_epoch() == epoch));
    }
    if let Some(journal) = pending_lua {
        journal.commit();
    }
    store.world_installed();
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
    use crate::save_app::{save_to_slot, LoadTargets, SaveInputs};
    use crate::sim_app::SimRuntime;
    use crate::cvars_app;
    use crate::save_app::tests::TempSaves;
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
            npc: None,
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
        // Plan 67 T3 / 70 B4: the runtime clock counter and the sim tick are
        // one pair; a save at tick 4201 carries 4201 in both places.
        saved.sim.tick = 4200;
        saved.restore_clock_state(4200, 0.0);
        saved.tick_once();
        let saved_tick = saved.sim.tick;
        let saves = TempSaves::new("load-policy");
        let mut store = saves.store(REAL_ROOT, Some(level));
        let cvars = cvars_app::new_registry();
        let slot = format!("gwe-load-policy-{}", std::process::id());
        save_to_slot(
            &mut store,
            &slot,
            &SaveInputs {
                renderer: None,
                props: None,
                sim: Some(&saved),
                player: None,
                items: None,
                ui_lua: None,
                cvars: &cvars,
            },
        )
        .expect("save");
        assert_eq!(saved_tick, 4201);

        // A degraded startup is not an explicit request for a sim-only save.
        let previous = store.slot_manager().load_bytes(&slot).unwrap();
        store.require_components(true, true);
        let incomplete = SaveInputs {
            renderer: None,
            props: None,
            sim: Some(&saved), player: None, items: None, ui_lua: None, cvars: &cvars,
        };
        assert!(save_to_slot(&mut store, &slot, &incomplete).unwrap_err().contains("player"));
        assert_eq!(store.slot_manager().load_bytes(&slot).unwrap(), previous);
        store.require_components(true, false);

        // Single-player F9 path (no active session) still restores the world.
        let mut offline = SimRuntime::new(REAL_ROOT, level, 1).expect("offline sim");
        offline.sim.tick = 600;
        {
            let mut targets = LoadTargets {
                props: None,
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

        // A window can be mounted after a successful command-line load.
        // F9 uses the same recipients. Reject a concurrent transition before
        // applying anything, then allow two repeated loads of this slot.
        {
            use crate::world_barrier::{self, WorldSwitch};
            let world = world_barrier::mount_world_at(offline.world_epoch());
            let epoch = offline.world_epoch();
            store.bind_world(world);
            let mut targets = LoadTargets {
                props: None,
                sim: Some(&mut offline),
                player: None,
                items: None,
                ui_lua: None,
                cull: None,
                cvars: &cvars,
            };
            let busy = WorldSwitch::begin(world).unwrap();
            assert!(load_slot(&mut store, &slot, &mut targets).unwrap_err().contains("switching"));
            drop(busy);
            let task = world_barrier::WorldTask::accept(world, epoch).unwrap();
            let err = load_slot(&mut store, &slot, &mut targets).unwrap_err();
            assert!(err.contains("world tasks still running"), "{err}");
            assert_eq!(world_barrier::world_epoch(world), Some(epoch));
            assert_eq!(targets.sim.as_deref().unwrap().world_epoch(), epoch);
            task.complete();
            assert!(load_slot(&mut store, "../bad", &mut targets).is_err());
            assert_eq!(world_barrier::world_epoch(world), Some(epoch));
            for n in 1..=2 {
                let summary = load_slot(&mut store, &slot, &mut targets).unwrap();
                assert!(summary.sim_restored);
                let rt = targets.sim.as_deref().unwrap();
                assert_eq!(rt.sim.tick, 4201);
                assert_eq!(rt.world_epoch(), epoch + n);
                assert_eq!(world_barrier::world_epoch(world), Some(epoch + n));
            }
            // Cancel at the last owner boundary, after the detached checks.
            let rt = targets.sim.as_deref_mut().unwrap();
            rt.tick_once();
            let retained = rt.sim.tick;
            assert_ne!(retained, saved_tick);
            let result = load_slot_inner(&mut store, &slot, None, &mut targets, || {
                world_barrier::close_world(world);
            });
            assert!(result.is_err());
            assert_eq!(targets.sim.as_deref().unwrap().sim.tick, retained);
            assert_eq!(targets.sim.as_deref().unwrap().world_epoch(), epoch + 2);
            assert_eq!(world_barrier::world_epoch(world), None);
            assert!(load_slot(&mut store, &slot, &mut targets).is_err());
            store.world = None;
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
                props: None,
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
