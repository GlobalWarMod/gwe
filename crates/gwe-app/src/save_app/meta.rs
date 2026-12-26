//! Save metadata helpers for the app save/load pipeline: level identity /
//! fingerprint, the [`SaveStore`] (slot directory + preserved unknown
//! sections), `Weather/Time` and `LuaMeta` payload codecs and the slot
//! listing used by the console `saves` command.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};
use std::time::{Duration, UNIX_EPOCH};

use gwe_core::SharedCVars;
use gwe_lua_api::LuaApi;
use gwe_net_session::net_app::{self, Fnv1a64};
use gwe_save::io::{SlotRevision, SlotSettle};
use gwe_save::slot::SlotKind;
use gwe_save::{IoStats, Reader, Section, SlotInfo, SlotIo, SlotManager, Writer};

use crate::cvars_app;

use super::io::SaveEvent;
use super::preview::{preview_from_file, SavePreview};

use super::sections::{read_string, MAX_STRING_BYTES};
use super::WEATHER_CVARS;

/// Maximum Lua module names in `LuaMeta`.
const MAX_LUA_MODULES: usize = 4_096;
/// Maximum weather cvar entries.
const MAX_WEATHER_ENTRIES: usize = 64;

/// Level identity checked by a save: level name + 16-byte fingerprint of the
/// level/asset files (`level.geom`, `level.cform`, `level.ltx`,
/// `system.ltx`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SaveIdentity {
    /// Effective level name.
    pub level: String,
    /// Fingerprint stored in [`gwe_save::SaveMetadata::fingerprint`].
    pub fingerprint: [u8; 16],
}

impl SaveIdentity {
    /// Derives the save identity from the networking [`net_app::LevelIdentity`]
    /// (the same file hashes the handshake validates): two independent 64-bit
    /// FNV-1a hashes over the level name and the three file hashes.
    pub fn from_identity(identity: &net_app::LevelIdentity) -> Self {
        let mut hasher = Fnv1a64::new();
        hasher.update(b"GWESAVE level fingerprint v1");
        hasher.update(identity.name.as_bytes());
        hasher.update(&identity.configs_hash.to_le_bytes());
        hasher.update(&identity.geom_hash.to_le_bytes());
        hasher.update(&identity.cform_hash.to_le_bytes());
        let mut fingerprint = [0u8; 16];
        fingerprint[..8].copy_from_slice(&identity.combined_hash().to_le_bytes());
        fingerprint[8..].copy_from_slice(&hasher.finish().to_le_bytes());
        Self {
            level: identity.name.clone(),
            fingerprint,
        }
    }
}

/// Identity of the file bytes a cached [`SlotView`] was parsed from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ViewKey {
    /// Committed revision of the slot writer (`0` when the writer never wrote
    /// the slot).
    rev: u64,
    /// File size in bytes.
    len: u64,
    /// Modification time in nanoseconds since the Unix epoch.
    modified_ns: u128,
}

struct CachedView {
    key: ViewKey,
    view: SlotView,
}

/// Parsed slot views cached per revision, so a menu refresh does not re-read a
/// slot whose file did not change, and never mixes metadata of one version
/// with the preview of another.
#[derive(Default)]
struct ViewCache {
    entries: BTreeMap<String, CachedView>,
    /// Slot files actually read (parsed) since the store was created.
    reads: u64,
    /// Cached views reused without reading the file.
    hits: u64,
}

/// Save directory + level identity + unknown sections preserved across a
/// load/save cycle + the background write queue (plan 53 S1; ordered slot
/// operations plan 62 Q1). One per application run.
pub struct SaveStore {
    root: String,
    level: Option<String>,
    identity: Option<SaveIdentity>,
    unknown: Vec<Section>,
    /// Background IO writer, created lazily on the first background save.
    io: Option<SlotIo>,
    io_capacity: usize,
    /// Mailbox of finished background writes ([`SaveEvent`]) pushed by the
    /// completion sink of the IO thread and drained by the host per frame.
    events: Arc<Mutex<Vec<SaveEvent>>>,
    /// Parsed slot views, keyed by slot revision / file identity.
    views: Mutex<ViewCache>,
    /// Slots whose newest accepted save failed: the next load command of that
    /// slot explicitly takes the last successful version instead of failing
    /// again (the world is never replaced silently).
    previous_offer: Mutex<BTreeSet<String>>,
}

impl SaveStore {
    /// Creates a store for `root` with the loaded `level` (`None` when the
    /// run has no real level — saves then fail with a clear error).
    pub fn new(root: &str, level: Option<&str>) -> Self {
        Self {
            root: root.to_owned(),
            level: level.map(str::to_owned),
            identity: None,
            unknown: Vec::new(),
            io: None,
            io_capacity: super::io::DEFAULT_MAX_PENDING_SAVES,
            events: Arc::new(Mutex::new(Vec::new())),
            views: Mutex::new(ViewCache::default()),
            previous_offer: Mutex::new(BTreeSet::new()),
        }
    }

    /// Game root directory.
    #[allow(dead_code)]
    pub fn root(&self) -> &str {
        &self.root
    }

    /// Loaded level name (if any).
    #[allow(dead_code)]
    pub fn level(&self) -> Option<&str> {
        self.level.as_deref()
    }

    /// Slot manager for the application namespace `<root>/appdata/saves/client`
    /// (`<slot>.gwesave`, plan 67 Q1). Old application saves in the legacy
    /// shared `<root>/appdata/saves` are still listed and read as a fallback;
    /// dedicated server saves there are hidden and refused with a clear
    /// "dedicated server save" error instead of a fingerprint mismatch.
    pub fn slot_manager(&self) -> SlotManager {
        SlotManager::for_appdata_kind(&self.root, SlotKind::Client)
    }

    /// Level identity of the current run (cached; computed from the level
    /// files on first use).
    pub fn identity(&mut self) -> Result<SaveIdentity, String> {
        if let Some(identity) = &self.identity {
            return Ok(identity.clone());
        }
        let level = self
            .level
            .clone()
            .ok_or_else(|| "no loaded level (saves require a real level, not --test-scene)".to_owned())?;
        let identity =
            net_app::level_identity(&self.root, &level).map_err(|e| format!("level identity: {e}"))?;
        let save_identity = SaveIdentity::from_identity(&identity);
        self.identity = Some(save_identity.clone());
        Ok(save_identity)
    }

    /// Unknown sections preserved from the last loaded save.
    pub fn unknown_sections(&self) -> &[Section] {
        &self.unknown
    }

    /// Replaces the preserved unknown sections (after a load).
    pub fn set_unknown_sections(&mut self, sections: Vec<Section>) {
        self.unknown = sections;
    }

    /// Changes the loaded level; a different level name drops the cached
    /// level identity so the next save / load re-reads the level files.
    ///
    /// Call [`SaveStore::invalidate_identity`] as well when the level files
    /// themselves changed under the same name.
#[allow(dead_code)]
    pub fn set_level(&mut self, level: Option<&str>) {
        let level = level.map(str::to_owned);
        if self.level != level {
            self.level = level;
            self.identity = None;
        }
    }

    /// Drops the cached level identity (`level.geom` / `level.cform` /
    /// `level.ltx` / `system.ltx` changed): the next save or load recomputes
    /// the fingerprint from the files.
#[allow(dead_code)]
    pub fn invalidate_identity(&mut self) {
        self.identity = None;
    }

    /// Sets the background queue capacity (jobs); only takes effect before
    /// the writer is created. Returns `false` when the writer already exists.
#[allow(dead_code)]
    pub fn set_io_capacity(&mut self, capacity: usize) -> bool {
        if self.io.is_some() {
            return false;
        }
        self.io_capacity = capacity.max(1);
        true
    }

    /// Background slot writer, created on first use (bounded queue of
    /// [`super::io::DEFAULT_MAX_PENDING_SAVES`] jobs by default). Dropping the
    /// store flushes and joins it.
    pub fn slot_io(&mut self) -> &SlotIo {
        if self.io.is_none() {
            let io = SlotIo::with_limits(
                self.slot_manager(),
                self.io_capacity,
                gwe_save::DEFAULT_MAX_PENDING_BYTES,
            );
            io.set_completion_sink(Some(super::io::completion_sink(Arc::clone(&self.events))));
            self.io = Some(io);
        }
        self.io.as_ref().expect("writer created above")
    }

    /// Takes every finished background write reported since the last call
    /// (oldest first). The frame loop drains it to print the result line and
    /// to update the save-menu status.
    pub fn take_save_events(&self) -> Vec<SaveEvent> {
        let events = match self.events.lock() {
            Ok(mut mailbox) => std::mem::take(&mut *mailbox),
            Err(poison) => std::mem::take(&mut *poison.into_inner()),
        };
        // A finished write changes the slot list: drop the cached view of every
        // reported slot so the next refresh parses the new file.
        for event in &events {
            self.invalidate_view(&event.slot);
            if event.is_written() {
                self.clear_previous_version_offer(&event.slot);
            }
        }
        events
    }

    /// Removes and returns the finished-write event of job `id`; other queued
    /// events stay in the mailbox. Used by [`super::io::save_mandatory_and_wait`]
    /// so the host does not print the same save twice.
    pub fn take_save_event(&self, id: gwe_save::JobId) -> Option<SaveEvent> {
        let mut mailbox = match self.events.lock() {
            Ok(mailbox) => mailbox,
            Err(poison) => poison.into_inner(),
        };
        let index = mailbox.iter().position(|event| event.id == id)?;
        let event = mailbox.remove(index);
        drop(mailbox);
        self.invalidate_view(&event.slot);
        Some(event)
    }

    /// Number of finished background writes not drained yet.
    #[allow(dead_code)]
    pub fn pending_save_events(&self) -> usize {
        match self.events.lock() {
            Ok(mailbox) => mailbox.len(),
            Err(poison) => poison.into_inner().len(),
        }
    }

    /// The background writer, when one was created (`&self` accessor).
#[allow(dead_code)]
    pub fn slot_io_opt(&self) -> Option<&SlotIo> {
        self.io.as_ref()
    }

    /// Number of pending background saves (queued + in progress).
#[allow(dead_code)]
    pub fn pending_saves(&self) -> usize {
        self.io.as_ref().map_or(0, |io| io.pending())
    }

    /// Pending background saves for `slot`.
#[allow(dead_code)]
    pub fn pending_saves_for(&self, slot: &str) -> usize {
        self.io.as_ref().map_or(0, |io| io.pending_for_slot(slot))
    }

    /// Counters and timings of the background writer (`None` before the first
    /// background save).
#[allow(dead_code)]
    pub fn save_io_stats(&self) -> Option<IoStats> {
        self.io.as_ref().map(|io| io.stats())
    }

    /// Waits until every pending background save is written (exit / flush).
    /// Returns the final counters (default when no writer exists).
#[allow(dead_code)]
    pub fn flush_saves(&mut self) -> IoStats {
        match &self.io {
            Some(io) => io.flush(),
            None => IoStats::default(),
        }
    }

    /// Waits (bounded by `timeout`) until no background write of `slot` is
    /// pending, so a reader never sees a stale slot file. A timeout is a
    /// readable error (`save slot '<slot>': ...`).
    pub fn wait_pending_slot(&self, slot: &str, timeout: Duration) -> Result<(), String> {
        match &self.io {
            Some(io) => io
                .wait_slot(slot, timeout)
                .map_err(|e| format!("save slot '{slot}': {e}")),
            None => Ok(()),
        }
    }

    /// Ordered operation state of `slot` (plan 62 Q1). Without a background
    /// writer the slot never went through one, so an "empty" revision
    /// (`accepted = 0`) is returned.
    pub fn slot_revision(&self, slot: &str) -> SlotRevision {
        match &self.io {
            Some(io) => io.slot_revision(slot),
            None => SlotRevision {
                slot: slot.to_owned(),
                accepted: 0,
                settled: 0,
                last: gwe_save::io::SlotOutcomeKind::None,
                last_error: None,
                committed: 0,
                committed_bytes: 0,
                committed_digest: 0,
                pending: 0,
            },
        }
    }

    /// Waits (bounded by `timeout`) for revision `rev` of `slot` to reach a
    /// terminal state (written / failed / deleted / superseded).
    pub fn wait_slot_revision(
        &self,
        slot: &str,
        rev: u64,
        timeout: Duration,
    ) -> Result<SlotSettle, String> {
        match &self.io {
            Some(io) => io
                .wait_slot_revision(slot, rev, timeout)
                .map_err(|e| format!("save slot '{slot}': {e}")),
            None => Ok(SlotSettle {
                slot: slot.to_owned(),
                rev,
                kind: gwe_save::io::SlotOutcomeKind::None,
                error: None,
                bytes: None,
            }),
        }
    }

    /// Deletes `slot` in the writer's queue order (plan 62 Q1): a write that
    /// was already accepted for the slot lands first, so a confirmed delete is
    /// never undone by it. Without a background writer nothing is pending and
    /// the file is removed directly.
    pub fn delete_slot(&self, slot: &str) -> Result<(), String> {
        match &self.io {
            Some(io) => io
                .delete_slot(
                    slot,
                    Duration::from_millis(super::LOAD_WAIT_PENDING_MS),
                )
                .map_err(|e| format!("save slot '{slot}': {e}")),
            None => self
                .slot_manager()
                .delete(slot)
                .map_err(|e| format!("save slot '{slot}': {e}")),
        }
    }

    /// Remembers that the newest accepted save of `slot` failed: the next
    /// explicit load of the slot takes the last successful version.
    pub fn offer_previous_version(&self, slot: &str) {
        let mut offers = match self.previous_offer.lock() {
            Ok(offers) => offers,
            Err(poison) => poison.into_inner(),
        };
        offers.insert(slot.to_owned());
    }

    /// Takes (and clears) the pending "load the last successful version"
    /// offer of `slot`.
    pub fn take_previous_version_offer(&self, slot: &str) -> bool {
        let mut offers = match self.previous_offer.lock() {
            Ok(offers) => offers,
            Err(poison) => poison.into_inner(),
        };
        offers.remove(slot)
    }

    /// Drops a pending offer of `slot` (a newer save was accepted or the slot
    /// was deleted).
    pub fn clear_previous_version_offer(&self, slot: &str) {
        let mut offers = match self.previous_offer.lock() {
            Ok(offers) => offers,
            Err(poison) => poison.into_inner(),
        };
        offers.remove(slot);
    }

    /// Drops the cached slot view of `slot`.
    pub fn invalidate_view(&self, slot: &str) {
        let mut cache = match self.views.lock() {
            Ok(cache) => cache,
            Err(poison) => poison.into_inner(),
        };
        cache.entries.remove(slot);
    }

    /// `(reads, hits)` of the slot view cache: how many slot files were read
    /// and parsed, how many views came from the cache.
    #[allow(dead_code)]
    pub fn view_cache_stats(&self) -> (u64, u64) {
        let cache = match self.views.lock() {
            Ok(cache) => cache,
            Err(poison) => poison.into_inner(),
        };
        (cache.reads, cache.hits)
    }
}

// ---- Weather/Time payload -------------------------------------------------

pub(super) fn encode_weather(cvars: &SharedCVars) -> Vec<u8> {
    let reg = cvars_app::lock(cvars);
    let mut w = Writer::new();
    let mut count = 0u32;
    let mut w2 = Writer::new();
    for name in WEATHER_CVARS {
        let Some(value) = reg.get(name) else {
            continue;
        };
        w2.str(name);
        w2.str(value);
        count += 1;
    }
    w.u32(count);
    w.raw(w2.as_slice());
    w.into_vec()
}

pub(super) fn decode_weather(payload: &[u8]) -> Result<Vec<(String, String)>, String> {
    let mut r = Reader::new(payload);
    let count = r.u32().map_err(|e| format!("Weather/Time: {e}"))? as usize;
    if count > MAX_WEATHER_ENTRIES {
        return Err(format!(
            "Weather/Time: {count} entries exceed the limit of {MAX_WEATHER_ENTRIES}"
        ));
    }
    let mut pairs: Vec<(String, String)> = Vec::with_capacity(count.min(32));
    for index in 0..count {
        let name = read_string(&mut r, &format!("Weather/Time name {index}"), MAX_STRING_BYTES)?;
        if !WEATHER_CVARS.contains(&name.as_str()) {
            return Err(format!("Weather/Time: unknown cvar '{name}'"));
        }
        if pairs.iter().any(|(existing, _)| *existing == name) {
            return Err(format!("Weather/Time: duplicate cvar '{name}'"));
        }
        let value = read_string(&mut r, &format!("Weather/Time '{name}' value"), 512)?;
        pairs.push((name, value));
    }
    if !r.is_empty() {
        return Err(format!(
            "Weather/Time: {} trailing byte(s) in the section payload",
            r.remaining()
        ));
    }
    Ok(pairs)
}

// ---- LuaMeta payload ------------------------------------------------------

pub(super) fn encode_lua_meta(api: &LuaApi) -> Vec<u8> {
    let mut w = Writer::new();
    match api.module_names() {
        Ok(names) => {
            w.bool(true);
            w.u32(names.len().min(u32::MAX as usize) as u32);
            for name in names {
                w.str(&name);
            }
        }
        Err(_) => w.bool(false),
    }
    w.into_vec()
}

pub(super) fn decode_lua_meta(payload: &[u8]) -> Result<Option<Vec<String>>, String> {
    let mut r = Reader::new(payload);
    let present = r.bool().map_err(|e| format!("LuaMeta: {e}"))?;
    if !present {
        if !r.is_empty() {
            return Err(format!("LuaMeta: {} trailing byte(s)", r.remaining()));
        }
        return Ok(None);
    }
    let count = r.u32().map_err(|e| format!("LuaMeta: {e}"))? as usize;
    if count > MAX_LUA_MODULES {
        return Err(format!(
            "LuaMeta: {count} module names exceed the limit of {MAX_LUA_MODULES}"
        ));
    }
    let mut names = Vec::with_capacity(count.min(32));
    for index in 0..count {
        names.push(read_string(
            &mut r,
            &format!("LuaMeta module {index}"),
            MAX_STRING_BYTES,
        )?);
    }
    if !r.is_empty() {
        return Err(format!("LuaMeta: {} trailing byte(s)", r.remaining()));
    }
    Ok(Some(names))
}

// ---------------------------------------------------------------------------
// Slot listing (console `saves`)
// ---------------------------------------------------------------------------

/// Lists the saves in `<root>/appdata/saves` (`SlotManager::list`), with a
/// clear error for an unreadable directory.
///
/// The save menu uses [`list_save_views`] instead: it reads every slot once
/// (metadata and preview from the same bytes) and reserves pending names.
#[allow(dead_code)]
pub fn list_saves(store: &SaveStore) -> Result<Vec<SlotInfo>, String> {
    store
        .slot_manager()
        .list()
        .map_err(|e| format!("saves: {e}"))
}

/// One save slot with its parsed preview metadata (44D).
#[derive(Clone, Debug)]
pub struct SlotView {
    /// Slot file info (metadata or parse error). For a [`Self::pending`] slot
    /// without a file yet it is an empty placeholder of the reserved name.
    pub info: SlotInfo,
    /// Decoded `Preview` section (`None` for pre-44D saves or bad payloads).
    /// Parsed from the same bytes as [`Self::info`].
    pub preview: Option<SavePreview>,
    /// A write (or delete) of this slot was accepted and has not finished yet:
    /// the name is reserved, the file on disk is not the accepted version.
    pub pending: bool,
}

impl SlotView {
    /// `true` when the slot can be loaded right now (valid file, no pending
    /// write that would replace it).
    pub fn can_load(&self) -> bool {
        self.info.is_valid() && !self.pending
    }
}

/// Lists the save slots with their preview metadata (plan 62 Q1).
///
/// Every slot file is read and parsed **once**: the metadata of [`SlotView`]
/// and its `Preview` section come from the same bytes, so a refresh can never
/// show the metadata of one version next to the preview of another. A corrupt
/// slot keeps its error and has no preview; a valid 44A slot has
/// `preview = None`. Views are cached per slot revision (writer revision, file
/// size and modification time) and re-parsed when the revision changes or a
/// background write of the slot finishes.
///
/// Slots with an accepted but unfinished write are listed as
/// [`SlotView::pending`]: their names are reserved, so the menu never hands
/// out the same "new save" name to a second save before the first one lands.
pub fn list_save_views(store: &SaveStore) -> Result<Vec<SlotView>, String> {
    let manager = store.slot_manager();
    let revisions: BTreeMap<String, SlotRevision> = store
        .slot_io_opt()
        .map(|io| {
            io.slot_revisions()
                .into_iter()
                .map(|rev| (rev.slot.clone(), rev))
                .collect()
        })
        .unwrap_or_default();
    let files = manager.slot_files().map_err(|e| format!("saves: {e}"))?;
    let mut cache = match store.views.lock() {
        Ok(cache) => cache,
        Err(poison) => poison.into_inner(),
    };
    let mut out: Vec<SlotView> = Vec::with_capacity(files.len() + revisions.len());
    let mut listed: Vec<String> = Vec::with_capacity(files.len());
    for (slot, path) in files {
        let meta = std::fs::metadata(&path).ok();
        let key = ViewKey {
            rev: revisions.get(&slot).map_or(0, |rev| rev.committed),
            len: meta.as_ref().map_or(0, |m| m.len()),
            modified_ns: meta
                .and_then(|m| m.modified().ok())
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map_or(0, |d| d.as_nanos()),
        };
        let cached = cache
            .entries
            .get(&slot)
            .filter(|entry| entry.key == key)
            .map(|entry| entry.view.clone());
        if let Some(view) = cached {
            cache.hits += 1;
            out.push(view);
            listed.push(slot);
            continue;
        }
        // One read, one parse: metadata and preview of the same version.
        match manager.read_slot(&slot) {
            Ok((info, file)) => {
                cache.reads += 1;
                let view = SlotView {
                    info,
                    preview: file.as_ref().and_then(preview_from_file),
                    pending: revisions.get(&slot).is_some_and(|rev| rev.has_pending()),
                };
                cache
                    .entries
                    .insert(slot.clone(), CachedView { key, view: view.clone() });
                out.push(view);
                listed.push(slot);
            }
            // The file vanished between the directory scan and the read.
            Err(_) => {}
        }
    }
    // Accepted but not yet committed slots: reserve their names.
    for (slot, rev) in &revisions {
        if rev.pending == 0 || listed.iter().any(|name| name == slot) {
            continue;
        }
        out.push(SlotView {
            info: SlotInfo {
                slot: slot.clone(),
                path: manager.path_for(slot).unwrap_or_default(),
                size: 0,
                metadata: None,
                error: None,
            },
            preview: None,
            pending: true,
        });
        listed.push(slot.clone());
    }
    cache
        .entries
        .retain(|slot, _| listed.iter().any(|name| name == slot));
    out.sort_by(|a, b| a.info.slot.cmp(&b.info.slot));
    Ok(out)
}

/// Formats a Unix timestamp (milliseconds) as UTF-16-free UTC
/// `YYYY-MM-DD HH:MM:SS` (civil-from-days algorithm; `0` = unknown).
pub fn format_saved_at(saved_at_ms: u64) -> String {
    if saved_at_ms == 0 {
        return "unknown".to_owned();
    }
    let secs = (saved_at_ms / 1000).min(253_402_300_799) as i64;
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let (h, m, s) = (rem / 3600, (rem % 3600) / 60, rem % 60);
    // Howard Hinnant's `civil_from_days` (days since 1970-01-01).
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let mo = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if mo <= 2 { y + 1 } else { y };
    format!("{y:04}-{mo:02}-{d:02} {h:02}:{m:02}:{s:02}")
}

/// One-line slot label of the save menu list / preview row (without the
/// leading two spaces and the quick / auto / invalid markers the panel adds).
///
/// A slot with an accepted, not yet finished write carries a `saving...`
/// suffix (and a reserved new name is labelled as saving instead of invalid).
pub fn slot_row_label(view: &SlotView) -> String {
    let mut label = match &view.info.metadata {
        Some(meta) => format!(
            "{} | level '{}' | tick {} | {:.1} s game | {} B | {}",
            view.info.slot,
            meta.level,
            meta.tick,
            meta.game_time_ms as f64 / 1000.0,
            view.info.size,
            format_saved_at(meta.saved_at_ms)
        ),
        None if view.pending => format!("{} | saving...", view.info.slot),
        None => format!("{} | invalid save", view.info.slot),
    };
    if view.pending && view.info.metadata.is_some() {
        label.push_str(" | saving...");
    }
    label
}

/// Short preview summary appended to the console `saves` line (empty when the
/// save has no `Preview` section, e.g. a 44A file).
pub fn preview_summary(preview: &SavePreview) -> String {
    let mut parts: Vec<String> = Vec::new();
    if preview.has_actor {
        parts.push(format!(
            "HP {:.0}/{:.0}",
            preview.hp.max(0.0),
            preview.max_hp.max(0.0)
        ));
        parts.push(format!(
            "AMMO {}/{}",
            preview.ammo, preview.max_ammo
        ));
        parts.push(format!("money {}", preview.money));
    }
    if preview.inventory_stacks > 0 || preview.inventory_items > 0 {
        parts.push(format!(
            "inv {} stack(s)/{} item(s)",
            preview.inventory_stacks, preview.inventory_items
        ));
    }
    if preview.has_player {
        parts.push(format!(
            "player ({:.1}, {:.1}, {:.1}) yaw {:.0} pitch {:.0}",
            preview.player_pos[0],
            preview.player_pos[1],
            preview.player_pos[2],
            preview.player_yaw.to_degrees(),
            preview.player_pitch.to_degrees()
        ));
    }
    if preview.world_items > 0 || preview.picked_up > 0 {
        parts.push(format!(
            "items {}/{} taken",
            preview.picked_up, preview.world_items
        ));
    }
    if preview.sim_agents > 0 {
        parts.push(format!("agents {}", preview.sim_agents));
    }
    parts.push(format!(
        "weather {}",
        if preview.weather.is_empty() {
            "(default)"
        } else {
            preview.weather.as_str()
        }
    ));
    parts.join(" | ")
}

/// Multi-line preview / metadata text of the selected save menu slot.
pub fn slot_detail_text(view: &SlotView) -> String {
    let info = &view.info;
    if view.pending && info.metadata.is_none() {
        return format!(
            "Slot '{}' — a save is being written to this slot ({}).\nFile: {}\nThe name is reserved until the write finishes; a failed write leaves the previous file (if any) intact.",
            info.slot,
            "saving...",
            info.path.display()
        );
    }
    if !info.is_valid() {
        return format!(
            "Slot '{}' is invalid: {}\nFile: {}\n{} B — the slot cannot be loaded; Delete removes the file.",
            info.slot,
            info.error.as_deref().unwrap_or("unknown parse error"),
            info.path.display(),
            info.size
        );
    }
    let Some(meta) = &info.metadata else {
        return format!("Slot '{}' has no metadata.", info.slot);
    };
    let mut out = format!(
        "Slot '{}' — {} B — engine {}\nlevel '{}' | tick {} | game time {:.1} s ({:.3} h)\nsaved {} ({} ms)\nfingerprint {}",
        info.slot,
        info.size,
        meta.engine_version,
        meta.level,
        meta.tick,
        meta.game_time_ms as f64 / 1000.0,
        meta.hours,
        format_saved_at(meta.saved_at_ms),
        meta.saved_at_ms,
        meta.fingerprint
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<String>()
    );
    match &view.preview {
        Some(preview) => {
            out.push_str("\npreview: ");
            out.push_str(&preview_summary(preview));
        }
        None => out.push_str("\npreview: not available (pre-44D save)"),
    }
    if view.pending {
        out.push_str("\na newer save of this slot is still being written (the file above is the previous version)");
    }
    out
}

/// Console `saves` command: `saves` lists the slots with metadata and preview
/// (`saves delete <slot>` removes a slot file).
pub fn console_saves(store: &SaveStore, args: &[String]) -> Result<String, String> {
    match args.first().map(String::as_str) {
        None => format_save_list(store),
        Some("delete") => {
            let Some(slot) = args.get(1) else {
                return Err("usage: saves delete <slot>".to_owned());
            };
            if args.len() > 2 {
                return Err("usage: saves delete <slot>".to_owned());
            }
            store
                .delete_slot(slot)
                .map_err(|e| format!("saves delete '{slot}': {e}"))?;
            Ok(format!("saves: deleted slot '{slot}'"))
        }
        Some(other) => Err(format!(
            "unknown saves option '{other}' (expected `saves` or `saves delete <slot>`)"
        )),
    }
}

/// Formats the `saves` console output: one line per slot with size, level,
/// tick, game time, hours, timestamp, engine version, preview summary or the
/// parse error.
pub fn format_save_list(store: &SaveStore) -> Result<String, String> {
    let manager = store.slot_manager();
    let views = list_save_views(store)?;
    let mut out = format!(
        "saves: {} slot(s) in {}",
        views.len(),
        manager.dir().display()
    );
    for view in &views {
        let info = &view.info;
        match &info.metadata {
            Some(meta) => {
                out.push_str(&format!(
                    "\n  {} — {} B | level '{}' | tick {} | game {:.1} s | {:.3} h | saved {} ms | engine {}",
                    info.slot,
                    info.size,
                    meta.level,
                    meta.tick,
                    meta.game_time_ms as f64 / 1000.0,
                    meta.hours,
                    meta.saved_at_ms,
                    meta.engine_version
                ));
                if let Some(preview) = &view.preview {
                    out.push_str(" | preview: ");
                    out.push_str(&preview_summary(preview));
                }
                if view.pending {
                    out.push_str(" | saving...");
                }
            }
            None if view.pending => {
                out.push_str(&format!("\n  {} — saving...", info.slot));
            }
            None => {
                out.push_str(&format!(
                    "\n  {} — {} B | invalid: {}",
                    info.slot,
                    info.size,
                    info.error
                        .as_deref()
                        .unwrap_or("unknown parse error")
                ));
            }
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn saved_at_formats_utc_calendar_dates() {
        assert_eq!(format_saved_at(0), "unknown");
        assert_eq!(format_saved_at(1_000), "1970-01-01 00:00:01");
        // 2000-01-01 00:00:00 UTC = 946684800 s.
        assert_eq!(format_saved_at(946_684_800_000), "2000-01-01 00:00:00");
        // 2026-12-27 12:34:56 UTC = 1_798_374_896 s (leap years 2000/2024 handled).
        assert_eq!(format_saved_at(1_798_374_896_000), "2026-12-27 12:34:56");
        // A leap day: 2024-02-29 23:59:59 UTC.
        assert_eq!(format_saved_at(1_709_251_199_000), "2024-02-29 23:59:59");
    }

    #[test]
    fn preview_summary_and_detail_text_cover_old_and_new_saves() {
        let meta = gwe_save::SaveMetadata {
            slot: "quick".to_owned(),
            display_name: "quick".to_owned(),
            level: "factory".to_owned(),
            fingerprint: [0xab; 16],
            tick: 120,
            game_time_ms: 2000,
            hours: 2000.0 / 3_600_000.0,
            saved_at_ms: 1_700_000_000_000,
            engine_version: "0.1.0".to_owned(),
        };
        let info = SlotInfo {
            slot: "quick".to_owned(),
            path: std::path::PathBuf::from("appdata/saves/quick.gwesave"),
            size: 4425,
            metadata: Some(meta),
            error: None,
        };
        // Pre-44D slot: no preview section.
        let old = SlotView {
            info: info.clone(),
            preview: None,
            pending: false,
        };
        assert_eq!(
            slot_row_label(&old),
            "quick | level 'factory' | tick 120 | 2.0 s game | 4425 B | 2023-11-14 22:13:20"
        );
        let detail = slot_detail_text(&old);
        assert!(detail.contains("Slot 'quick' — 4425 B — engine 0.1.0"), "{detail}");
        assert!(detail.contains("preview: not available (pre-44D save)"), "{detail}");
        // 44D slot with preview metadata.
        let preview = SavePreview {
            has_actor: true,
            hp: 90.0,
            max_hp: 100.0,
            stamina: 70.0,
            max_stamina: 100.0,
            ammo: 8,
            max_ammo: 30,
            money: 500,
            inventory_stacks: 2,
            inventory_items: 3,
            has_player: true,
            player_pos: [1.0, 2.0, 3.0],
            player_yaw: 0.0,
            player_pitch: 0.0,
            world_items: 12,
            picked_up: 2,
            sim_agents: 4,
            weather: "weather_default_clear".to_owned(),
        };
        let new = SlotView {
            info,
            preview: Some(preview.clone()),
            pending: false,
        };
        let detail = slot_detail_text(&new);
        assert!(detail.contains("preview: HP 90/100 | AMMO 8/30 | money 500"), "{detail}");
        assert!(detail.contains("player (1.0, 2.0, 3.0)"), "{detail}");
        assert!(detail.contains("agents 4"), "{detail}");
        assert!(detail.contains("weather weather_default_clear"), "{detail}");
        let summary = preview_summary(&preview);
        assert!(summary.contains("inv 2 stack(s)/3 item(s)"), "{summary}");
        assert!(summary.contains("items 2/12 taken"), "{summary}");
        // Corrupt slot: row label and detail describe the error, no preview.
        let broken = SlotView {
            info: SlotInfo {
                slot: "broken".to_owned(),
                path: std::path::PathBuf::from("appdata/saves/broken.gwesave"),
                size: 9,
                metadata: None,
                error: Some("bad magic".to_owned()),
            },
            preview: None,
            pending: false,
        };
        assert_eq!(slot_row_label(&broken), "broken | invalid save");
        assert!(slot_detail_text(&broken).contains("bad magic"));
        assert!(slot_detail_text(&broken).contains("cannot be loaded"));
    }

    #[test]
    fn app_namespace_hides_server_saves_and_refuses_them_before_fingerprint() {
        let root = std::env::temp_dir().join(format!("gwe-app-ns-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let root_text = root.to_string_lossy().to_string();
        let shared = SlotManager::for_appdata(&root);
        let meta = |slot: &str| gwe_save::SaveMetadata {
            slot: slot.to_owned(),
            display_name: slot.to_owned(),
            level: "testlevel".to_owned(),
            fingerprint: [7u8; 16],
            ..gwe_save::SaveMetadata::default()
        };
        // Old application save in the legacy shared directory.
        let mut app_file = gwe_save::SaveFile::new(meta("legacy"));
        app_file
            .set_section(Section::new("Inventory", 1, Vec::new()))
            .unwrap();
        let legacy_app_path = shared.save("legacy", &app_file).unwrap().path;
        // Old dedicated server save in the same shared directory.
        let mut server_file = gwe_save::SaveFile::new(meta("quick"));
        for name in ["Meta", "Players", "Intents", "World"] {
            server_file
                .set_section(Section::new(name, 1, b"server".to_vec()))
                .unwrap();
        }
        let server_path = shared.save("quick", &server_file).unwrap().path;
        let server_bytes = std::fs::read(&server_path).unwrap();

        let mut store = SaveStore::new(&root_text, Some("testlevel"));
        // The application writes in its own `client` subdirectory.
        assert_eq!(
            store.slot_manager().dir(),
            root.join("appdata").join("saves").join("client")
        );
        // Listing shows the old application save, never the server save.
        let views = list_save_views(&store).expect("views");
        let names: Vec<&str> = views.iter().map(|view| view.info.slot.as_str()).collect();
        assert_eq!(names, vec!["legacy"], "server save is hidden: {names:?}");
        assert_eq!(views[0].info.path, legacy_app_path);
        let listed = list_saves(&store).expect("list");
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].slot, "legacy");
        // Loading the server save is refused as a server save before any
        // fingerprint comparison.
        let cvars: SharedCVars = crate::cvars_app::new_registry();
        let mut targets = super::super::LoadTargets {
            sim: None,
            player: None,
            items: None,
            ui_lua: None,
            cull: None,
            cvars: &cvars,
        };
        let err = super::super::load_slot(&mut store, "quick", &mut targets).unwrap_err();
        assert!(err.contains("dedicated server save"), "{err}");
        assert!(!err.contains("fingerprint"), "{err}");
        // A client save of the same name goes to the client directory and
        // leaves the legacy shared server file byte-identical.
        let client_path = store.slot_manager().path_for("quick").unwrap();
        let mut client_file = gwe_save::SaveFile::new(meta("quick"));
        client_file
            .set_section(Section::new("Inventory", 1, b"client".to_vec()))
            .unwrap();
        store
            .slot_manager()
            .save("quick", &client_file)
            .expect("client save");
        assert_eq!(client_path, root.join("appdata").join("saves").join("client").join("quick.gwesave"));
        assert_eq!(std::fs::read(&server_path).unwrap(), server_bytes);
        assert_eq!(
            store.slot_manager().load_bytes("quick").unwrap(),
            std::fs::read(&client_path).unwrap(),
            "the client reads its own save"
        );
        // Both names are now visible in the application list (the client
        // save shadows the legacy server name).
        let names: Vec<String> = list_save_views(&store)
            .expect("views")
            .into_iter()
            .map(|view| view.info.slot)
            .collect();
        assert_eq!(names, vec!["legacy".to_owned(), "quick".to_owned()]);
        let _ = std::fs::remove_dir_all(&root);
    }
}
