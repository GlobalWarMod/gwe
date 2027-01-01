//! Windowed host glue of the save / load menu (wave 44D): routes key /
//! pointer events to the open [`crate::save_menu_app::SaveMenuApp`], executes
//! the requested [`SaveMenuAction`] with the live application state, drives
//! the F5 / F9 quick save / load actions and the periodic autosave timer.
//!
//! All heavy lifting stays in `save_app` (save / load / preview / autosave)
//! and `save_menu_app` (retained UI); this module only wires them to
//! [`crate::WindowedState`].
//!
//! # Background saves (plan 53 S1, ordered operations plan 62 Q1)
//!
//! F5, the save-menu Save button and the autosave timer only capture + encode
//! the save on the frame and hand the bytes to the background IO worker
//! (`save_app::submit_save`); the frame does not wait for the disk. The status
//! line shows `Saving slot '...'...` immediately; the result is printed and
//! logged on a later frame when [`poll_save_events`] drains the completion
//! mailbox of the [`SaveStore`] (`Saved slot '...' (N B)` or
//! `Save failed: <error>`; a failed write leaves the previous slot file
//! intact).
//!
//! F9 and the menu read slots on a worker. For own slots the reader waits up
//! to `LOAD_WAIT_PENDING_MS` for the accepted save, loads that revision and
//! reports a failed write instead of silently loading the previous version; a
//! second F9 takes the last successful version. A delete goes through the same
//! writer queue (`SaveStore::delete_slot`), so a pending write of the slot can
//! never resurrect the deleted file, and the slot list reads every file once
//! (metadata and preview from the same version).

use std::task::Poll;

use gwe_core::SharedCVars;
use gwe_platform::Key;
#[cfg(test)]
use gwe_save::SaveKind;
use gwe_ui::{UiEvent, UiKey};

use crate::save_app::{
    self, SaveInputs, SaveStore, QUICK_SLOT,
};

use crate::save_menu_app::SaveMenuAction;
use crate::WindowedState;

/// Maps a platform key to the `gwe-ui` key used by the save menu panel.
pub(crate) fn ui_key_for_platform(key: Key) -> Option<UiKey> {
    match key {
        Key::ArrowUp => Some(UiKey::Up),
        Key::ArrowDown => Some(UiKey::Down),
        Key::ArrowLeft => Some(UiKey::Left),
        Key::ArrowRight => Some(UiKey::Right),
        Key::Enter | Key::NumpadEnter => Some(UiKey::Enter),
        Key::Space => Some(UiKey::Space),
        Key::Escape => Some(UiKey::Escape),
        Key::Tab => Some(UiKey::Tab),
        _ => None,
    }
}

/// Mapping of a platform key with modifiers to a `gwe-ui` key (`Shift+Tab`
/// becomes `BackTab`).
pub(crate) fn ui_key_for_event(key: Key, shift: bool) -> Option<UiKey> {
    match (key, shift) {
        (Key::Tab, true) => Some(UiKey::BackTab),
        _ => ui_key_for_platform(key),
    }
}

/// Whether the save menu panel is open in the windowed state.
pub(crate) fn menu_is_open(st: &WindowedState) -> bool {
    st.ui_lua
        .as_ref()
        .map_or(false, |ui| ui.save_menu_open())
}

/// Viewport [width, height] in physical pixels of the primary target.
pub(crate) fn viewport(st: &WindowedState) -> [f32; 2] {
    let (w, h) = st.renderer.primary_size();
    [w.max(1) as f32, h.max(1) as f32]
}

/// Live save inputs of the windowed state.
fn save_inputs<'a>(st: &'a WindowedState, cvars: &'a SharedCVars) -> SaveInputs<'a> {
    SaveInputs {
        renderer: Some(&st.renderer),
        props: st.prop.as_ref(),
        sim: st.sim.as_ref(),
        player: st.player.as_ref(),
        items: st.items.as_ref(),
        ui_lua: st.ui_lua.as_ref(),
        cvars,
    }
}

/// Refreshes the attached save menu slot list and status line.
fn refresh_menu(st: &mut WindowedState, status: Option<String>) {
    if let Some(menu) = st.ui_lua.as_mut().and_then(|ui| ui.save_menu_mut()) {
        menu.request_scan(false);
        if let Some(status) = status {
            menu.set_status(status);
        }
    }
}

/// Sets the status line of the open save menu, when there is one.
fn set_menu_status(st: &mut WindowedState, status: String) {
    if let Some(menu) = st.ui_lua.as_mut().and_then(|ui| ui.save_menu_mut()) {
        menu.set_status(status);
    }
}

/// Maximum number of quick save / load presses kept for one frame (plan 70
/// S4): the queue is bounded so a frame cannot grow it without limit.
pub(crate) const MAX_QUICK_ACTIONS_PER_FRAME: usize = 8;

/// One quick save (F5) / quick load (F9) press (plan 70 S4).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum QuickAction {
    Save,
    Load,
}

/// A quick press recorded by the input state with its input event number and
/// world epoch (plans 67 Q4, 70 S4). The number orders the presses inside one
/// frame; the epoch identifies presses recorded before a completed load.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct QuickActionEvent {
    pub(crate) action: QuickAction,
    pub(crate) seq: u64,
    pub(crate) epoch: u64,
}

/// Host operations of the frame-boundary quick actions (plan 70 S4):
/// implemented by the windowed state (`WindowQuickHost`) and by test hosts.
pub(crate) trait QuickActionHost {
    /// F5 quick save: returns the accepted write job id (the revision queued
    /// in the store's ordered writer) or the refusal raised BEFORE the save
    /// entered the queue.
    fn quick_save(&mut self) -> Result<u64, String>;
    /// F9 quick load: `Ok(())` when the world was restored.
    fn quick_load(&mut self) -> Poll<Result<(), String>>;
    /// A dependent load was refused because the save before it failed before
    /// acceptance: the previous slot file is not loaded.
    fn quick_load_refused(&mut self, save_error: &str);
}

/// Result of one frame's ordered quick actions (plan 70 S4).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct QuickActionStats {
    /// Accepted save job ids in execution order.
    pub(crate) accepted_saves: Vec<u64>,
    /// Saves rejected before the queue.
    pub(crate) rejected_saves: usize,
    /// Loads that restored the world.
    pub(crate) loads: usize,
    /// Loads refused because the save before them was rejected.
    pub(crate) refused_loads: usize,
    /// Presses dropped because they belonged to a previous world epoch.
    pub(crate) stale: usize,
    /// Unfinished load and the input events that depend on its result.
    pub(crate) deferred: Vec<QuickActionEvent>,
}

/// Executes the presses of one frame in physical event order and returns the
/// outcome (plan 70 S4).
///
/// * Presses are ordered by input event number (`seq`), so F9 -> F5 first
///   loads the slot and then saves the restored world, while F5 -> F9 first
///   queues the save and then loads the revision it produced.
/// * A save rejected before the queue clears nothing: the dependent load that
///   follows it in the same frame is refused (`quick_load_refused`) instead of
///   silently reading the previous slot file. An accepted save lifts the
///   refusal for a later load in the same frame (the load waits for that
///   accepted revision through the store journal).
/// * A successful load publishes a new world epoch (`*epoch += 1`); presses
///   recorded before the epoch of this batch are stale and dropped, while the
///   presses that follow the load in the same ordered batch act on the
///   restored world.
pub(crate) fn run_quick_actions<H: QuickActionHost>(
    host: &mut H,
    events: &[QuickActionEvent],
    epoch: &mut u64,
) -> QuickActionStats {
    let mut stats = QuickActionStats::default();
    let mut ordered: Vec<QuickActionEvent> = events.to_vec();
    ordered.sort_by_key(|event| event.seq);
    let batch_epoch = *epoch;
    let mut rejected_save: Option<String> = None;
    let mut ordered = ordered.into_iter();
    while let Some(mut event) = ordered.next() {
        if event.epoch < batch_epoch {
            // Recorded in a previous world epoch: the world it was pressed
            // in is already gone.
            stats.stale += 1;
            continue;
        }
        match event.action {
            QuickAction::Save => match host.quick_save() {
                Ok(job) => {
                    stats.accepted_saves.push(job);
                    rejected_save = None;
                }
                Err(error) => {
                    stats.rejected_saves += 1;
                    rejected_save = Some(error);
                }
            },
            QuickAction::Load => {
                if let Some(error) = rejected_save.take() {
                    host.quick_load_refused(&error);
                    stats.refused_loads += 1;
                } else {
                    match host.quick_load() {
                        Poll::Ready(Ok(())) => {
                            stats.loads += 1;
                            *epoch += 1;
                        }
                        Poll::Ready(Err(_)) => {}
                        Poll::Pending => {
                            event.epoch = *epoch;
                            stats.deferred.push(event);
                            for mut tail in ordered {
                                if tail.epoch < batch_epoch {
                                    stats.stale += 1;
                                } else {
                                    tail.epoch = *epoch;
                                    stats.deferred.push(tail);
                                }
                            }
                            break;
                        }
                    }
                }
            }
        }
    }
    stats
}

/// Kept by the window across redraws. A cancelled operation drops both
/// its private receiver and the rest of the same input batch.
pub(crate) enum PendingLoad {
    Quick {
        read: save_app::QuickRead,
        tail: Vec<QuickActionEvent>,
    },
    Menu(save_app::QuickRead),
}

pub(crate) fn cancel_load(st: &mut WindowedState) {
    match st.pending_load.take() {
        Some(PendingLoad::Menu(read)) => {
            log::info!("save-menu: load '{}' cancelled", read.slot());
            set_menu_status(st, "Load cancelled".to_owned());
        }
        Some(PendingLoad::Quick { .. }) => log::info!("quick load (F9): cancelled"),
        None => return,
    }
    st.last_frame = std::time::Instant::now();
    st.cancel_local_input();
}

/// Resume a pending read before either simulation clock advances, or start a
/// new ordered batch. Only a quick load has dependent button presses.
pub(crate) fn advance_loads(
    st: &mut WindowedState,
    store: &mut SaveStore,
    cvars: &SharedCVars,
    events: &[QuickActionEvent],
) -> bool {
    let resuming = st.pending_load.is_some();
    let mut epoch = st.input.quick_epoch();
    match st.pending_load.take() {
        Some(PendingLoad::Menu(mut read)) => {
            match poll_load(st, store, cvars, &mut read) {
                Poll::Pending => st.pending_load = Some(PendingLoad::Menu(read)),
                Poll::Ready(result) => {
                    if result.is_ok() {
                        epoch += 1;
                    }
                    report_menu_load(st, read.slot(), result);
                }
            }
        }
        Some(PendingLoad::Quick { read, tail }) => {
            advance_quick(st, store, cvars, &tail, Some(read), &mut epoch);
        }
        None => advance_quick(st, store, cvars, events, None, &mut epoch),
    }
    st.input.set_quick_epoch(epoch);
    if let Some(PendingLoad::Menu(read) | PendingLoad::Quick { read, .. }) = &mut st.pending_load {
        read.wait_for_redraw();
    }
    if resuming || st.pending_load.is_some() {
        st.last_frame = std::time::Instant::now();
    }
    st.pending_load.is_some()
}

fn advance_quick(
    st: &mut WindowedState,
    store: &mut SaveStore,
    cvars: &SharedCVars,
    events: &[QuickActionEvent],
    mut pending: Option<save_app::QuickRead>,
    epoch: &mut u64,
) {
    let resuming = pending.is_some();
    let mut host = WindowQuickHost { st, store, cvars, pending: &mut pending };
    let tail = run_quick_actions(&mut host, events, epoch).deferred;
    if let Some(read) = pending {
        if !resuming {
            st.cancel_local_input();
            st.input.shift = false;
        }
        st.pending_load = Some(PendingLoad::Quick { read, tail });
    }
}

/// Quick action host over the live windowed state (plan 70 S4).
pub(crate) struct WindowQuickHost<'a, 'b> {
    pub(crate) st: &'a mut WindowedState,
    pub(crate) store: &'b mut SaveStore,
    pub(crate) pending: &'b mut Option<save_app::QuickRead>,
    pub(crate) cvars: &'b SharedCVars,
}

impl QuickActionHost for WindowQuickHost<'_, '_> {
    fn quick_save(&mut self) -> Result<u64, String> {
        // Explicit save origin (plan 68 D1): the state of the completed tick
        // goes into the cvars before the capture.
        self.st.weather.sync_state(self.cvars);
        quick_save(self.st, self.store, self.cvars)
    }

    fn quick_load(&mut self) -> Poll<Result<(), String>> {
        quick_load(self.st, self.store, self.cvars, self.pending).map(|result| result.map(|_| ()))
    }

    fn quick_load_refused(&mut self, save_error: &str) {
        let line = format!(
            "quick load (F9): refused - the quick save (F5) before it was rejected before acceptance and the slot was not loaded: {save_error}"
        );
        println!("{line}");
        log::warn!("{line}");
        set_menu_status(
            self.st,
            format!("Load failed: quick save was rejected ({save_error})"),
        );
    }
}

/// Starts a mandatory (never coalesced) background save of `slot` and returns
/// the accepted job, or the refusal raised before the queue.
///
/// The frame only captures and encodes the state; the disk write happens on
/// the IO thread and its result is reported by [`poll_save_events`] on a later
/// frame. Queue admission never waits on the interactive path.
fn submit_mandatory_save(
    st: &mut WindowedState,
    store: &mut SaveStore,
    cvars: &SharedCVars,
    slot: &str,
    origin: &str,
    create_only: bool,
) -> Result<save_app::SaveJob, String> {
    let inputs = save_inputs(st, cvars);
    match save_app::submit_interactive_save(store, slot, &inputs, create_only) {
        Ok(job) => {
            let line = format!(
                "{origin}: slot '{}' queued ({} B, {:.2} ms build, {:.2} ms encode, {:.2} ms submit, tick {}, level '{}') — writing in background",
                job.slot,
                job.bytes,
                job.build_ms,
                job.encode_ms,
                job.submit_ms,
                job.metadata.tick,
                job.metadata.level
            );
            println!("{line}");
            log::info!("{line}");
            Ok(job)
        }
        Err(e) => {
            let line = format!("{origin}: slot '{slot}' failed: {e}");
            log::warn!("{line}");
            eprintln!("{line}");
            Err(e.to_string())
        }
    }
}

/// Drains the finished background writes of `store`: prints each result line
/// and updates the save-menu status / slot list when the panel is open.
///
/// The IO thread already logged every outcome (target `gwe_save`); this only
/// prints the same line to the console and moves the menu from
/// `Saving slot '...'...` to `Saved slot '...' (N B)` or
/// `Save failed: <error>`. Called every frame from [`poll_autosave`].
pub(crate) fn poll_save_events(st: &mut WindowedState, store: &mut SaveStore) {
    if let Some(menu) = st.ui_lua.as_mut().and_then(|ui| ui.save_menu_mut()) {
        menu.poll_scan(store);
    }
    let events = store.take_save_events();
    let deletes = store.take_delete_results();
    if events.is_empty() && deletes.is_empty() {
        return;
    }
    let menu_open = menu_is_open(st);
    let mut last_status: Option<String> = None;
    for event in &events {
        let line = event.line();
        if event.is_written() {
            println!("{line}");
        } else {
            eprintln!("{line}");
        }
        if store.is_current_job(event.id) {
            last_status = Some(event.menu_status());
        }
    }
    for (slot, receipt) in deletes {
        let status = match receipt.result().expect("drained a settled delete") {
            Ok(()) => format!("Deleted slot '{slot}'"),
            Err(e) => format!("Delete failed: {e}"),
        };
        log::info!("save-menu: job {}: {status}", receipt.id);
        if store.is_current_job(receipt.id) {
            last_status = Some(status);
        }
    }
    if menu_open {
        // A finished write changes the slot list (new slot / new metadata).
        refresh_menu(st, last_status);
    }
}

/// Executes a save menu action against the live windowed state and refreshes
/// the menu slot list (the status line reports the outcome).
pub(crate) fn apply_menu_action(
    action: SaveMenuAction,
    st: &mut WindowedState,
    store: &mut SaveStore,
    cvars: &SharedCVars,
) {
    let create_only = matches!(&action, SaveMenuAction::Create(_));
    let status = match action {
        SaveMenuAction::Create(slot) | SaveMenuAction::Save(slot) => {
            match submit_mandatory_save(st, store, cvars, &slot, "save-menu", create_only) {
                Ok(job) => format!("Saving slot '{}'...", job.slot),
                Err(error) => format!("Save failed: {error}"),
            }
        }
        SaveMenuAction::Load(slot) => {
            return start_menu_load(st, store, &slot, gwe_save::SlotSource::Own);
        }
        SaveMenuAction::LoadSource { slot, source } => {
            return start_menu_load(st, store, &slot, source);
        }
        SaveMenuAction::Delete(slot) => {
            // Plan 62 Q1: the delete goes through the writer's queue, so a
            // write of the slot that was already accepted lands first and the
            // confirmed delete is never undone by it.
            match store.queue_menu_delete(&slot) {
                Ok(id) => format!("Deleting slot '{slot}' (job {id})..."),
                Err(e) => {
                    log::warn!("save-menu: delete '{slot}' failed: {e}");
                    format!("Delete failed: {e}")
                }
            }
        }
        SaveMenuAction::DeleteSource { slot, source } => {
            // Plan 70 S2: an inherited legacy save is removed only through the
            // explicit source of the selected legacy row.
            match store.delete_slot_source(&slot, source) {
                Ok(()) => {
                    log::info!("save-menu: deleted slot '{slot}' ({})", source.label());
                    format!("Deleted slot '{slot}' ({})", source.label())
                }
                Err(e) => {
                    log::warn!(
                        "save-menu: delete '{slot}' ({}) failed: {e}",
                        source.label()
                    );
                    format!("Delete failed: {e}")
                }
            }
        }
        SaveMenuAction::Refresh => "refreshed".to_owned(),
    };
    refresh_menu(st, Some(status));
}

/// Loading does not modify the files. Keep the selected row and avoid a
/// synchronous directory scan both here and when reporting completion.
fn start_menu_load(
    st: &mut WindowedState,
    store: &mut SaveStore,
    slot: &str,
    source: gwe_save::SlotSource,
) {
    match save_app::QuickRead::start_menu(store, slot, source) {
        Ok(read) => {
            st.pending_load = Some(PendingLoad::Menu(read));
            st.cancel_local_input();
            st.input.shift = false;
            set_menu_status(st, format!("Loading slot '{slot}'... (Esc to cancel)"));
        }
        Err(error) => report_menu_load(st, slot, Err(error)),
    }
}

/// Only the window owner can apply the validated slot to the live recipients.
fn poll_load(
    st: &mut WindowedState,
    store: &mut SaveStore,
    cvars: &SharedCVars,
    read: &mut save_app::QuickRead,
) -> Poll<Result<save_app::LoadSummary, String>> {
    let mut targets = save_app::LoadTargets {
        props: st.prop.as_mut(),
        sim: st.sim.as_mut(),
        player: st.player.as_mut(),
        items: st.items.as_mut(),
        ui_lua: st.ui_lua.as_mut(),
        cull: st.cull.as_mut(),
        cvars,
    };
    let result = std::task::ready!(read.poll(store, &mut targets));
    if result.is_ok() {
        // Standalone weapon and autosave also need a generation without --sim.
        st.world_generation = st.world_generation.wrapping_add(1);
        st.renderer.clear_bullet_fx();
    }
    Poll::Ready(result)
}

fn report_menu_load(
    st: &mut WindowedState,
    label: &str,
    result: Result<save_app::LoadSummary, String>,
) {
    let status = match result {
        Ok(summary) => {
            let line = format!(
                "save-menu: loaded '{}' ({:.2} ms, {} bytes, sim {}, player {}, items {}, {} lua hook(s), {} lua failure(s))",
                summary.slot,
                summary.load_ms,
                summary.bytes,
                summary.sim_restored,
                summary.player_restored,
                summary.items_restored,
                summary.lua_hooks,
                summary.lua_failures
            );
            log::info!("{line}");
            format!("Loaded slot '{}' ({:.2} ms)", summary.slot, summary.load_ms)
        }
        Err(e) => {
            log::warn!("save-menu: load '{label}' failed: {e}");
            format!("Load failed: {e}")
        }
    };
    set_menu_status(st, status);
}

/// Handles one key event while the save menu is open; the key is always
/// consumed (modal panel, F5 / F9 never fire through it).
pub(crate) fn handle_menu_key(
    st: &mut WindowedState,
    key: Key,
    shift: bool,
    pressed: bool,
    repeat: bool,
    store: &mut SaveStore,
    cvars: &SharedCVars,
) {
    let Some(ui_key) = ui_key_for_event(key, shift) else {
        return;
    };
    let action = match st.ui_lua.as_mut() {
        Some(ui) => ui.send_save_menu_key(ui_key, pressed, repeat),
        None => None,
    };
    if let Some(action) = action {
        apply_menu_action(action, st, store, cvars);
    }
}

/// Handles one pointer / wheel event while the save menu is open; returns
/// `true` when the event was consumed by the panel (or by closing it).
#[allow(clippy::too_many_arguments)]
pub(crate) fn handle_menu_event(
    st: &mut WindowedState,
    event: UiEvent,
    store: &mut SaveStore,
    cvars: &SharedCVars,
) -> bool {
    if !menu_is_open(st) {
        return false;
    }
    let vp = viewport(st);
    let action = match st.ui_lua.as_mut() {
        Some(ui) => ui.send_save_menu_event(vp, event),
        None => None,
    };
    if let Some(action) = action {
        apply_menu_action(action, st, store, cvars);
    }
    true
}

/// F5 quick save: captures the live state into the `quick` slot and hands the
/// write to the background IO worker (mandatory job: never coalesced, bounded
/// queue wait). The frame does not wait for the disk; the result is printed /
/// logged and shown in the save menu when [`poll_save_events`] drains it.
///
/// Returns the accepted write job id (the revision this save queued), or the
/// refusal raised before the save entered the queue (plan 70 S4): a dependent
/// F9 in the same frame must not silently load the previous slot file.
pub(crate) fn quick_save(
    st: &mut WindowedState,
    store: &mut SaveStore,
    cvars: &SharedCVars,
) -> Result<u64, String> {
    match submit_mandatory_save(st, store, cvars, QUICK_SLOT, "quick save (F5)", false) {
        Ok(job) => {
            let status = format!("Saving slot '{}'...", job.slot);
            if menu_is_open(st) {
                refresh_menu(st, Some(status));
            }
            Ok(job.id)
        }
        Err(error) => {
            let status = format!("Save failed: {error}");
            if menu_is_open(st) {
                refresh_menu(st, Some(status));
            } else {
                // The error line was already printed by `submit_mandatory_save`;
                // keep the console status visible even without the save menu.
                set_menu_status(st, status);
            }
            Err(error)
        }
    }
}

/// F9 quick load: restores the `quick` slot into the live state.
///
/// A pending background write of `quick` (e.g. an F5 issued a moment ago) is
/// waited for by the reader (bounded by `LOAD_WAIT_PENDING_MS`, 5 s): the
/// load reads the new file, or fails with a clear "pending write ... did not
/// finish" error instead of reading the previous one.
///
/// Returns the completed load summary or the refusal message (plan 70 S4).
fn quick_load(
    st: &mut WindowedState,
    store: &mut SaveStore,
    cvars: &SharedCVars,
    pending: &mut Option<save_app::QuickRead>,
) -> Poll<Result<save_app::LoadSummary, String>> {
    let result = if let Some(read) = pending.as_mut() {
        let result = std::task::ready!(poll_load(st, store, cvars, read));
        *pending = None;
        result
    } else {
        match save_app::QuickRead::start(store) {
            Ok(read) => {
                *pending = Some(read);
                return Poll::Pending;
            }
            Err(error) => Err(error),
        }
    };
    Poll::Ready(match result {
        Ok(summary) => {
            let line = format!(
                "quick load (F9): slot '{}' restored in {:.2} ms ({} bytes, sim {}, player {}, items {}, {} lua hook(s), {} lua failure(s))",
                summary.slot,
                summary.load_ms,
                summary.bytes,
                summary.sim_restored,
                summary.player_restored,
                summary.items_restored,
                summary.lua_hooks,
                summary.lua_failures
            );
            println!("{line}");
            log::info!("{line}");
            // The modal menu is closed during a quick load. It refreshes
            // on open, so the owner need not rescan the save directory.
            set_menu_status(st, format!("Quick load: slot '{QUICK_SLOT}'"));
            Ok(summary)
        }
        Err(e) => {
            log::warn!("quick load (F9): slot '{QUICK_SLOT}' failed: {e}");
            eprintln!("quick load (F9): slot '{QUICK_SLOT}' failed: {e}");
            set_menu_status(st, format!("Load failed: {e}"));
            Err(e)
        }
    })
}

/// Polls the autosave timer for one windowed frame and drains the finished
/// background writes. `tick` is the simulation tick counter (or the frame
/// counter without `--sim`). Zero save work when `save_autosave` is `0`.
pub(crate) fn poll_autosave(
    st: &mut WindowedState,
    store: &mut SaveStore,
    cvars: &SharedCVars,
    timer: &mut save_app::AutosaveTimer,
    secs: f32,
    tick: u64,
) {
    // Finished background writes (autosave, F5, menu save) are reported every
    // frame, also while the autosave timer is off.
    poll_save_events(st, store);
    if secs <= 0.0 {
        // Keep the timer disabled: one branch per frame, no save work.
        timer.set_interval(0.0);
        return;
    }
    let busy = st.input.paused || menu_is_open(st) || st.console.visible()
        || st.ui_lua.as_ref().is_some_and(|ui| {
            ui.has_open_modal() || ui.dialog().is_some_and(|dialog| dialog.is_open())
        });
    let inputs = SaveInputs {
        renderer: Some(&st.renderer),
        props: st.prop.as_ref(),
        sim: st.sim.as_ref(),
        player: st.player.as_ref(),
        items: st.items.as_ref(),
        ui_lua: st.ui_lua.as_ref(),
        cvars,
    };
    let _ = save_app::autosave_with_sync(store, timer, secs, tick, busy, &inputs, || {
        st.weather.sync_state(cvars);
    });
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deferred_quick_batch_resumes_at_the_load_without_replaying_the_save() {
        #[derive(Default)]
        struct Host { saves: usize, polls: usize }
        impl QuickActionHost for Host {
            fn quick_save(&mut self) -> Result<u64, String> {
                self.saves += 1;
                Ok(self.saves as u64)
            }
            fn quick_load(&mut self) -> Poll<Result<(), String>> {
                self.polls += 1;
                if self.polls % 2 == 1 { Poll::Pending } else { Poll::Ready(Ok(())) }
            }
            fn quick_load_refused(&mut self, _: &str) { panic!("unexpected refusal"); }
        }
        use QuickAction::{Load, Save};
        let mut host = Host::default();
        let events: Vec<_> = [Save, Load, Load, Save].into_iter().enumerate()
            .map(|(seq, action)| QuickActionEvent { action, seq: seq as u64, epoch: 4 }).collect();
        let mut epoch = 4;
        let first = run_quick_actions(&mut host, &events, &mut epoch);
        assert_eq!((host.saves, epoch, first.deferred.len()), (1, 4, 3));
        let next = run_quick_actions(&mut host, &first.deferred, &mut epoch);
        assert_eq!((host.saves, epoch, next.deferred.len()), (1, 5, 2));
        let end = run_quick_actions(&mut host, &next.deferred, &mut epoch);
        assert_eq!((host.saves, epoch, end.deferred.len()), (2, 6, 0));
    }

    #[test]
    fn platform_keys_map_to_ui_keys() {
        assert_eq!(ui_key_for_platform(Key::ArrowUp), Some(UiKey::Up));
        assert_eq!(ui_key_for_platform(Key::ArrowDown), Some(UiKey::Down));
        assert_eq!(ui_key_for_platform(Key::ArrowLeft), Some(UiKey::Left));
        assert_eq!(ui_key_for_platform(Key::ArrowRight), Some(UiKey::Right));
        assert_eq!(ui_key_for_platform(Key::Enter), Some(UiKey::Enter));
        assert_eq!(ui_key_for_platform(Key::NumpadEnter), Some(UiKey::Enter));
        assert_eq!(ui_key_for_platform(Key::Space), Some(UiKey::Space));
        assert_eq!(ui_key_for_platform(Key::Escape), Some(UiKey::Escape));
        assert_eq!(ui_key_for_platform(Key::Tab), Some(UiKey::Tab));
        assert_eq!(ui_key_for_platform(Key::F5), None);
        assert_eq!(ui_key_for_platform(Key::KeyW), None);
        // Shift+Tab is BackTab; plain Tab stays Tab.
        assert_eq!(ui_key_for_event(Key::Tab, true), Some(UiKey::BackTab));
        assert_eq!(ui_key_for_event(Key::Tab, false), Some(UiKey::Tab));
        assert_eq!(ui_key_for_event(Key::Escape, true), Some(UiKey::Escape));
    }

    #[test]
    fn save_status_lines_distinguish_saving_saved_and_failed() {
        // The status strings the host shows are plain text (no UI state
        // needed): "Saving slot '...'..." while the write is queued and
        // "Saved slot '...' (N B)" / "Save failed: ..." after completion.
        let queued = format!("Saving slot '{}'...", QUICK_SLOT);
        assert_eq!(queued, "Saving slot 'quick'...");
        assert!(queued.starts_with("Saving"));
        let event = crate::save_app::SaveEvent {
            id: 1,
            slot: QUICK_SLOT.to_owned(),
            kind: SaveKind::Mandatory,
            bytes: 4096,
            queue_wait_ms: 0.5,
            write_ms: 2.5,
            path: Some(std::path::PathBuf::from("appdata/saves/quick.gwesave")),
            error: None,
        };
        assert_eq!(event.menu_status(), "Saved slot 'quick' (4096 B)");
        assert!(event.line().contains("written in background"));
        assert!(event.line().contains("quick.gwesave"));
        let failed = crate::save_app::SaveEvent {
            error: Some("i/o error at appdata/saves/quick.gwesave: disk full".to_owned()),
            path: None,
            ..event.clone()
        };
        assert_eq!(
            failed.menu_status(),
            "Save failed: i/o error at appdata/saves/quick.gwesave: disk full"
        );
        assert!(failed.line().contains("failed"));
        assert!(failed.line().contains("previous slot file is unchanged"));
        assert!(!failed.is_written());
        assert!(event.is_written());
    }
}
