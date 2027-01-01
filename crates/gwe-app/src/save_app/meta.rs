//! Save metadata helpers for the app save/load pipeline: level identity /
//! fingerprint, the [`SaveStore`] (slot directory + preserved unknown
//! sections), `Weather/Time` and `LuaMeta` payload codecs and the slot
//! listing used by the console `saves` command.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, UNIX_EPOCH};

use gwe_core::SharedCVars;
use gwe_lua_api::LuaApi;
use gwe_net_session::net_app::{self, Fnv1a64};
use gwe_save::io::{SlotRevision, SlotSettle};
use gwe_save::slot::{SlotKind, SlotSource};
use gwe_save::{
    IoStats, Reader, ResolvedSlot, Section, SlotInfo, SlotIo, SlotManager, Writer,
};

use crate::cvars_app;

use super::io::SaveEvent;
use super::preview::{preview_from_file, SavePreview};

use super::sections::{read_string, MAX_STRING_BYTES};
use super::WEATHER_CVARS;

/// Maximum Lua module names in `LuaMeta`.
const MAX_LUA_MODULES: usize = 4_096;
/// Each allowed key can appear at most once, including in fully populated slots.
const MAX_WEATHER_ENTRIES: usize = WEATHER_CVARS.len();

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
    /// (the same hashes and game definitions manifest the handshake
    /// validates): two independent 64-bit FNV-1a hashes over the level name,
    /// the identity hashes and the manifest version/hash.
    ///
    /// Version 2 includes the configs manifest (plan 95 N3): a save written
    /// with other effective definitions is refused by the fingerprint check.
    pub fn from_identity(identity: &net_app::LevelIdentity) -> Self {
        let mut hasher = Fnv1a64::new();
        hasher.update(b"GWESAVE level fingerprint v2");
        hasher.update(&identity.manifest_version.to_le_bytes());
        hasher.update(&identity.manifest_hash.to_le_bytes());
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

/// Parsed slot views cached per resolved slot (`(canonical key, source)`,
/// plan 70 S2) and file identity, so a menu refresh does not re-read a slot
/// whose file did not change, never mixes metadata of one version with the
/// preview of another, and keeps an own and a legacy version of the same name
/// apart.
#[derive(Default)]
struct ViewCache {
    epoch: u64,
    entries: BTreeMap<(String, SlotSource), CachedView>,
    /// Slot files actually read (parsed) since the store was created.
    reads: u64,
    /// Cached views reused without reading the file.
    hits: u64,
}

#[derive(Clone, PartialEq, Eq)]
pub(super) struct PreviousOffer {
    source: SlotSource,
    rev: u64,
    len: usize,
    digest: u64,
    damaged: Option<(usize, u64)>,
}

impl PreviousOffer {
    pub(super) fn new(source: SlotSource, rev: u64, raw: &[u8]) -> Self {
        let mut hash = Fnv1a64::new();
        hash.update(raw);
        Self { source, rev, len: raw.len(), digest: hash.finish(), damaged: None }
    }

    pub(super) fn matches_recovery(&self, rev: u64, raw: &[u8], damaged: &Self) -> bool {
        let mut offer = Self::new(SlotSource::Own, rev, raw);
        offer.damaged = Some((damaged.len, damaged.digest));
        *self == offer
    }

    pub(super) fn recovery(rev: u64, raw: &[u8], damaged: &[u8]) -> Self {
        let mut offer = Self::new(SlotSource::Own, rev, raw);
        let mut hash = Fnv1a64::new();
        hash.update(damaged);
        offer.damaged = Some((damaged.len(), hash.finish()));
        offer
    }
}

/// Save directory + level identity + unknown sections preserved across a
/// load/save cycle + the background write queue (plan 53 S1; ordered slot
/// operations plan 62 Q1). One per application run.
pub struct SaveStore {
    /// Set only after the window has mounted a concrete world.
    pub(super) world: Option<crate::world_barrier::WorldId>,
    require_sim: bool,
    require_player: bool,
    root: String,
    /// When set, slot files live under this directory's `appdata/saves`
    /// instead of the game root's (plan 93 S0: tests isolate their saves in a
    /// temporary directory while still reading the real asset root for the
    /// level identity). `None` in the application.
    saves_root: Option<String>,
    level: Option<String>,
    identity: Option<SaveIdentity>,
    atlas: super::atlas::Archive,
    unknown: Vec<Section>,
    /// Outer option distinguishes a committed load from an ordinary frame.
    pub(super) runoff_restore: Option<Option<gwe_render::rain_cover::RunoffSnapshot>>,
    /// Background IO writer, created lazily on the first background save.
    io: Option<Arc<SlotIo>>,
    // The slot reader reserves payload space alongside the current scene.
    pub(crate) scene_bytes: usize,
    pub(super) reader: std::sync::Weak<()>,
    io_capacity: usize,
    /// Mailbox of finished background writes ([`SaveEvent`]) pushed by the
    /// completion sink of the IO thread and drained by the host per frame.
    events: Arc<Mutex<Vec<SaveEvent>>>,
    /// Parsed slot views, keyed by slot revision / file identity.
    views: Mutex<ViewCache>,
    menu_cache: Arc<Mutex<ViewCache>>,
    view_epoch: std::sync::atomic::AtomicU64,
    /// Slots whose newest accepted save failed: the next load command of that
    /// slot explicitly takes the last successful version instead of failing
    /// again (the world is never replaced silently). Keyed by the resolved
    /// canonical slot key (plan 70 S2); the value is the source the offer was
    /// made for, so a source change (`Own` <-> `Legacy`) invalidates it.
    previous_offer: Mutex<BTreeMap<String, PreviousOffer>>,
    /// Updated only after successful installation, including console loads.
    pub(super) installations: u64,
    prior_world_jobs: u64,
    menu_deletes: BTreeMap<String, gwe_save::io::DeleteReceipt>,
}

impl SaveStore {
    pub(crate) fn bind_world(&mut self, world: crate::world_barrier::WorldId) {
        self.world = Some(world);
    }

    /// Creates a store for `root` with the loaded `level` (`None` when the
    /// run has no real level — saves then fail with a clear error).
    pub fn new(root: &str, level: Option<&str>) -> Self {
        Self {
            world: None,
            require_sim: false,
            require_player: false,
            root: root.to_owned(),
            saves_root: None,
            level: level.map(str::to_owned),
            identity: None,
            atlas: Default::default(),
            unknown: Vec::new(),
            runoff_restore: None,
            io: None,
            scene_bytes: 0,
            reader: std::sync::Weak::new(),
            io_capacity: super::io::DEFAULT_MAX_PENDING_SAVES,
            events: Arc::new(Mutex::new(Vec::new())),
            views: Mutex::new(ViewCache::default()),
            menu_cache: Default::default(),
            view_epoch: Default::default(),
            previous_offer: Mutex::new(BTreeMap::new()),
            installations: 0,
            prior_world_jobs: 0,
            menu_deletes: BTreeMap::new(),
        }
    }

    // A worker can wait for an accepted revision without owning the live
    // store. In particular it cannot consume a recovery offer after cancel.
    pub(super) fn read_context(&self) -> Self {
        let mut reader = Self::new(&self.root, self.level.as_deref());
        reader.saves_root = self.saves_root.clone();
        reader.identity = self.identity.clone();
        reader.io = self.io.clone();
        reader.previous_offer = Mutex::new(
            self.previous_offer.lock().unwrap_or_else(|e| e.into_inner()).clone()
        );
        reader
    }

    pub(super) fn accept_read_context(&mut self, reader: Self) {
        self.identity = reader.identity;
        self.previous_offer = reader.previous_offer;
    }

    pub(crate) fn require_components(&mut self, sim: bool, player: bool) {
        self.require_sim = sim;
        self.require_player = player;
    }

    pub(super) fn check_components(&self, sim: bool, player: bool) -> Result<(), String> {
        if self.require_sim && !sim {
            return Err("cannot save an incomplete world: requested simulation is missing".into());
        }
        if self.require_player && !player {
            return Err("cannot save an incomplete world: requested player is missing".into());
        }
        Ok(())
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
        let root = self.saves_root.as_deref().unwrap_or(&self.root);
        SlotManager::for_appdata_kind(root, SlotKind::Client)
    }

    /// Redirects slot writes, deletes and reads to `root`'s `appdata/saves`
    /// while the game root (`root()`) keeps serving the level identity.
    ///
    /// Plan 93 S0: tests point this at their own temporary directory so they
    /// never write into the real profile's saves. Call before the first save
    /// or load (the store caches nothing until then).
    #[cfg(test)]
    pub(crate) fn set_saves_root(&mut self, root: &str) {
        self.saves_root = Some(root.to_owned());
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

    pub(crate) fn atlas(&self) -> &super::atlas::Archive { &self.atlas }

    pub(crate) fn atlas_mut(&mut self) -> &mut super::atlas::Archive { &mut self.atlas }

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
            self.runoff_restore = None;
        }
    }

    pub(crate) fn apply_runoff_restore(&mut self, renderer: &mut gwe_render::Renderer, cvars: &SharedCVars) {
        if let Some(snapshot) = self.runoff_restore.take() {
            renderer.restore_puddle_runoff(snapshot.filter(|_| super::runoff_enabled(cvars)));
        }
    }

    /// Consume only the prepared fingerprint. Never adopt the worker's save
    /// queue, atlas, or slot state. Called after the world generation check.
    pub(super) fn take_cached_identity(&mut self) -> Option<SaveIdentity> {
        self.identity.take()
    }

    pub(crate) fn install_travel_identity(&mut self, root: &str, identity: SaveIdentity) {
        if self.root == root && self.level.as_deref() == Some(identity.level.as_str()) {
            self.identity = Some(identity);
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
            self.io = Some(Arc::new(io));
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
        self.io.as_deref()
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

    /// Waits (bounded by `timeout`) until every pending background write /
    /// delete is finished (plan 90 L1): the process never hangs on a stuck
    /// disk; writes still pending when the bound expires are returned by slot
    /// name together with the final counters.
    pub fn flush_saves_bounded(&mut self, timeout: Duration) -> (IoStats, Vec<String>) {
        let Some(io) = self.io.as_ref() else {
            return (IoStats::default(), Vec::new());
        };
        let deadline = Instant::now() + timeout;
        loop {
            let pending = io.pending_slots();
            if pending.is_empty() {
                return (io.stats(), Vec::new());
            }
            for slot in &pending {
                let now = Instant::now();
                if now >= deadline {
                    return (io.stats(), io.pending_slots());
                }
                if io.wait_slot(slot, deadline - now).is_err() {
                    return (io.stats(), io.pending_slots());
                }
            }
        }
    }

    /// Waits (bounded by `timeout`) until no background write of `slot` is
    /// pending, so a reader never sees a stale slot file. A timeout is a
    /// readable error (`save slot '<slot>': ...`).
    ///
    /// Plan 70 S2: the wait uses the resolved slot — the requested spelling
    /// and the display name `slot` resolves to on disk (a pending write of
    /// `CaseA` is waited for when the caller asks for `casea`).
    pub fn wait_pending_slot(&self, slot: &str, timeout: Duration) -> Result<(), String> {
        let Some(io) = &self.io else {
            return Ok(());
        };
        io.wait_slot(slot, timeout)
            .map_err(|e| format!("save slot '{slot}': {e}"))
    }

    /// Resolves `slot` to its single [`ResolvedSlot`] (plan 70 S2): the
    /// canonical case-insensitive key, the display name on disk and the
    /// source directory of the version.
    pub fn resolve_slot(&self, slot: &str) -> Result<ResolvedSlot, String> {
        self.slot_manager().resolve(slot).map_err(|e| e.to_string())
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

    pub(crate) fn world_installed(&mut self) {
        self.installations = self.installations.wrapping_add(1);
        if let Some(io) = &self.io {
            let stats = io.stats();
            self.prior_world_jobs = stats.submitted + stats.delete_submitted;
        }
        self.previous_offer.get_mut().unwrap_or_else(|e| e.into_inner()).clear();
    }

    pub fn is_current_job(&self, id: gwe_save::JobId) -> bool {
        id > self.prior_world_jobs
    }

    /// The frame polls the same receipt until completion, even if a newer
    /// write is accepted before the next refresh.
    pub fn queue_menu_delete(&mut self, slot: &str) -> Result<u64, String> {
        let key = ResolvedSlot::key_of(slot);
        if let Some(receipt) = self.menu_deletes.get(&key) {
            return Ok(receipt.id);
        }
        let receipt = self.slot_io().try_delete(
            slot, Duration::from_millis(super::LOAD_WAIT_PENDING_MS)
        ).map_err(|e| format!("save slot '{slot}': {e}"))?;
        let id = receipt.id;
        self.menu_deletes.insert(key, receipt);
        self.clear_previous_version_offer(slot);
        self.invalidate_view(slot);
        Ok(id)
    }

    pub fn take_delete_results(&mut self) -> Vec<(String, gwe_save::io::DeleteReceipt)> {
        let mut done = Vec::new();
        self.menu_deletes.retain(|slot, receipt| {
            if receipt.result().is_some() {
                done.push((slot.clone(), receipt.clone()));
                return false;
            }
            true
        });
        for (slot, _) in &done {
            self.invalidate_view(slot);
        }
        done
    }

    /// Deletes `slot` in the writer's queue order (plan 62 Q1): a write that
    /// was already accepted for the slot lands first, so a confirmed delete is
    /// never undone by it. Without a background writer nothing is pending and
    /// the file is removed directly.
    ///
    /// Plan 70 S2: only the own namespace is removed. A slot that exists only
    /// as an inherited legacy save is refused (`LegacyOnly`) — removing it
    /// requires [`SaveStore::delete_slot_source`] with [`SlotSource::Legacy`].
    /// The delete invalidates the cached view and the previous-revision offer
    /// of the slot (the source may have changed, `Own` -> `Legacy`).
    pub fn delete_slot(&self, slot: &str) -> Result<(), String> {
        let result = match &self.io {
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
        };
        self.clear_previous_version_offer(slot);
        self.invalidate_view(slot);
        result
    }

    /// Deletes `slot` from the explicitly chosen source (plan 70 S2):
    /// [`SlotSource::Own`] behaves like [`SaveStore::delete_slot`];
    /// [`SlotSource::Legacy`] removes the inherited shared file after any
    /// pending write of the slot finished. A foreign or unverifiable file is
    /// refused and stays intact (plan 70 S1).
    pub fn delete_slot_source(&self, slot: &str, source: SlotSource) -> Result<(), String> {
        if source == SlotSource::Own {
            return self.delete_slot(slot);
        }
        let result = self
            .wait_pending_slot(slot, Duration::from_millis(super::LOAD_WAIT_PENDING_MS))
            .and_then(|()| {
                self.slot_manager()
                    .delete_source(slot, SlotSource::Legacy)
                    .map_err(|e| format!("save slot '{slot}': {e}"))
            });
        self.clear_previous_version_offer(slot);
        self.invalidate_view(slot);
        result
    }

    pub(super) fn confirm_previous(&self, slot: &str, version: PreviousOffer) -> bool {
        let key = ResolvedSlot::key_of(slot);
        let mut offers = self.previous_offer.lock().unwrap_or_else(|e| e.into_inner());
        if offers.remove(&key).as_ref() == Some(&version) {
            return true;
        }
        // Keep only a bounded set of unconfirmed offers.
        if offers.len() >= gwe_save::io::MAX_TRACKED_SLOTS {
            offers.pop_first();
        }
        offers.insert(key, version);
        false
    }

    /// Drops a pending offer of `slot` (a newer save was accepted, the slot
    /// was deleted or its source changed).
    pub fn clear_previous_version_offer(&self, slot: &str) {
        let key = ResolvedSlot::key_of(slot);
        let mut offers = match self.previous_offer.lock() {
            Ok(offers) => offers,
            Err(poison) => poison.into_inner(),
        };
        offers.remove(&key);
    }

    /// Drops the cached slot view of `slot` (all sources of the canonical
    /// case-insensitive key, plan 70 S2).
    pub fn invalidate_view(&self, slot: &str) {
        let key = ResolvedSlot::key_of(slot);
        // Never wait on the reader. A busy cache misses this removal and
        // will be cleared on its own thread before the replacement scan.
        let mut menu = self.menu_cache.try_lock().ok();
        let epoch = self.view_epoch.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        if let Some(cache) = menu.as_mut() {
            if cache.epoch == epoch {
                cache.entries.retain(|(name, _), _| *name != key);
                cache.epoch = epoch.wrapping_add(1);
            }
        }
        drop(menu);
        let mut cache = match self.views.lock() {
            Ok(cache) => cache,
            Err(poison) => poison.into_inner(),
        };
        cache
            .entries
            .retain(|(entry_key, _), _| *entry_key != key);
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

/// Maximum UTF-8 byte length of one `Weather/Time` value string (plan 68 D2):
/// the same limit the cvar registry enforces on
/// `r_weather_dynamic_state` (`cvars_app::WEATHER_VALUE_MAX_BYTES`), applied
/// identically on write and on read so a saved slot always decodes back.
const MAX_WEATHER_VALUE_BYTES: usize = cvars_app::WEATHER_VALUE_MAX_BYTES;

/// Dynamic-weather machine state cvar name (`v1;cur=...;...` format).
const DYNAMIC_STATE_CVAR: &str = crate::weather_app::DYNAMIC_STATE_CVAR;

/// Fields every `v1` dynamic weather state string must carry (the `slot`
/// field is optional: the tolerant parser defaults it to `0`).
const DYNAMIC_STATE_REQUIRED: [&str; 9] =
    ["cur", "tgt", "tr", "be", "he", "t", "trs", "rng", "seed"];

/// Longest accepted weather class name in a dynamic state (the shipped names
/// are `clear`, `pasmurno`, `rain`, `groza`; custom graphs may add their own).
const MAX_WEATHER_CLASS_BYTES: usize = 32;

/// Validates one `Weather/Time` value before it is written to a slot: the
/// byte limit is checked for every value; a non-empty
/// `r_weather_dynamic_state` must be a well-formed `v1` machine state (the
/// state is never truncated — an invalid value is refused before the slot is
/// replaced). Empty values (e.g. the state before dynamic weather started)
/// are always accepted.
fn validate_weather_value(name: &str, value: &str) -> Result<(), String> {
    if name == "r_puddle_state" && !value.is_empty() && crate::weather_app::parse_puddles(value).is_none() {
        return Err("Weather/Time: invalid puddle snapshot".to_owned());
    }
    if name == crate::climate::LEAF_LITTER_STATE
        && !value.is_empty()
        && crate::climate::parse_leaf_litter_snapshot(value).is_none()
    {
        return Err("Weather/Time: invalid leaf litter snapshot".to_owned());
    }
    if name == crate::climate::SNOW_STATE {
        if value.len() > crate::climate::STATE_MAX || !crate::climate::valid_snapshot(value) {
            return Err("Weather/Time: invalid snow snapshot".to_owned());
        }
        return Ok(());
    }
    if value.len() > MAX_WEATHER_VALUE_BYTES {
        return Err(format!(
            "Weather/Time '{name}': value is {} bytes (limit {MAX_WEATHER_VALUE_BYTES})",
            value.len()
        ));
    }
    if name == DYNAMIC_STATE_CVAR && !value.is_empty() {
        validate_dynamic_state(value)
            .map_err(|e| format!("Weather/Time '{name}': {e}"))?;
    }
    Ok(())
}

/// Checks the `v1;key=value;...` dynamic weather state produced by
/// `weather_app_math::encode_dynamic_state`: `v1` version tag, known keys
/// without duplicates, required keys present, identifier-shaped class names
/// (`cur`/`tgt`, 1..=32 ASCII letters/digits/`_`/`-`), `tr` in `0|1`,
/// non-negative finite timers/time, `u64` `trs`/`rng`/`seed` and `slot` in
/// `0..=23` when present.
fn validate_dynamic_state(text: &str) -> Result<(), String> {
    const KEYS: [&str; 10] = [
        "cur", "tgt", "tr", "be", "he", "t", "trs", "rng", "slot", "seed",
    ];
    let mut parts = text.split(';');
    if parts.next() != Some("v1") {
        return Err("dynamic state: expected the `v1;...` format".to_owned());
    }
    let mut seen: Vec<&str> = Vec::with_capacity(KEYS.len());
    for part in parts {
        let Some((key, value)) = part.split_once('=') else {
            return Err(format!(
                "dynamic state: malformed field '{part}' (expected key=value)"
            ));
        };
        if !KEYS.contains(&key) {
            return Err(format!("dynamic state: unknown field '{key}'"));
        }
        if seen.contains(&key) {
            return Err(format!("dynamic state: duplicate field '{key}'"));
        }
        seen.push(key);
        match key {
            "cur" | "tgt" => {
                if value.is_empty()
                    || value.len() > MAX_WEATHER_CLASS_BYTES
                    || !value
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
                {
                    return Err(format!("dynamic state: invalid weather class '{value}'"));
                }
            }
            "tr" => {
                if value != "0" && value != "1" {
                    return Err(format!("dynamic state: 'tr' must be 0 or 1, got '{value}'"));
                }
            }
            "be" | "he" => {
                let v: f32 = value
                    .parse()
                    .map_err(|_| format!("dynamic state: '{key}' is not a number: '{value}'"))?;
                if !v.is_finite() || v < 0.0 {
                    return Err(format!("dynamic state: '{key}' must be finite and >= 0, got '{value}'"));
                }
            }
            "t" => {
                let v: f64 = value
                    .parse()
                    .map_err(|_| format!("dynamic state: 't' is not a number: '{value}'"))?;
                if !v.is_finite() || v < 0.0 {
                    return Err(format!("dynamic state: 't' must be finite and >= 0, got '{value}'"));
                }
            }
            "trs" | "rng" | "seed" => {
                value
                    .parse::<u64>()
                    .map_err(|_| format!("dynamic state: '{key}' is not a u64: '{value}'"))?;
            }
            "slot" => {
                let v: u8 = value
                    .parse()
                    .map_err(|_| format!("dynamic state: 'slot' is not 0..=23: '{value}'"))?;
                if v > 23 {
                    return Err(format!("dynamic state: 'slot' is out of 0..=23: '{value}'"));
                }
            }
            _ => {}
        }
    }
    for required in DYNAMIC_STATE_REQUIRED {
        if !seen.contains(&required) {
            return Err(format!("dynamic state: missing field '{required}'"));
        }
    }
    Ok(())
}

pub(super) fn encode_weather(cvars: &SharedCVars) -> Result<Vec<u8>, String> {
    let reg = cvars_app::lock(cvars);
    let mut w = Writer::new();
    let mut count = 0u32;
    let mut w2 = Writer::new();
    for name in WEATHER_CVARS {
        let Some(value) = reg.get(name) else {
            continue;
        };
        if *name == "r_puddle_state" && (value.is_empty() || !reg.get_bool("r_puddle_save").unwrap_or(false)) {
            continue;
        }
        if *name == crate::climate::LEAF_LITTER_STATE
            && (value.is_empty()
                || !reg
                    .get_bool(crate::climate::LEAF_LITTER_SAVE)
                    .unwrap_or(false))
        {
            continue;
        }
        validate_weather_value(name, value)?;
        w2.str(name);
        w2.str(value);
        count += 1;
    }
    w.u32(count);
    w.raw(w2.as_slice());
    Ok(w.into_vec())
}

pub(super) fn decode_weather(payload: &[u8]) -> Result<Vec<(String, String)>, String> {
    let mut r = Reader::new(payload);
    let count = r.u32().map_err(|e| format!("Weather/Time: {e}"))? as usize;
    if count > MAX_WEATHER_ENTRIES {
        return Err(format!(
            "Weather/Time: {count} entries exceed the limit of {MAX_WEATHER_ENTRIES}"
        ));
    }
    let mut pairs: Vec<(String, String)> = Vec::with_capacity(count);
    for index in 0..count {
        let name = read_string(&mut r, &format!("Weather/Time name {index}"), MAX_STRING_BYTES)?;
        if !WEATHER_CVARS.contains(&name.as_str()) {
            return Err(format!("Weather/Time: unknown cvar '{name}'"));
        }
        if pairs.iter().any(|(existing, _)| *existing == name) {
            return Err(format!("Weather/Time: duplicate cvar '{name}'"));
        }
        let value = read_string(
            &mut r,
            &format!("Weather/Time '{name}' value"),
            if name == crate::climate::SNOW_STATE { crate::climate::STATE_MAX } else { MAX_WEATHER_VALUE_BYTES },
        )?;
        validate_weather_value(&name, &value)?;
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
    /// Only populated when the primary is damaged. The load command checks
    /// both files again and requests confirmation before installing anything.
    pub recovery_tick: Option<u64>,
}

impl SlotView {
    /// `true` when the slot can be loaded right now (valid file, no pending
    /// write that would replace it).
    pub fn can_load(&self) -> bool {
        !self.pending && (self.info.is_valid() || self.recovery_tick.is_some())
    }
}

/// Ordering rank of a source: the own namespace before the legacy shared
/// directory for the same slot name (plan 70 S2).
fn source_sort_rank(source: SlotSource) -> u8 {
    match source {
        SlotSource::Own => 0,
        SlotSource::Legacy => 1,
    }
}

/// Lists the save slots with their preview metadata (plan 62 Q1; resolved
/// per source entry plan 70 S2).
///
/// Every slot file is read and parsed **once**: the metadata of [`SlotView`]
/// and its `Preview` section come from the same bytes, so a refresh can never
/// show the metadata of one version next to the preview of another. A corrupt
/// slot keeps its error and has no preview; a valid 44A slot has
/// `preview = None`. The list is built from [`SlotManager::slot_entries`]:
/// an inherited legacy save is a separate entry ([`SlotInfo::source`] =
/// [`SlotSource::Legacy`]) even when the own namespace holds a version of the
/// same name, and views are cached per resolved slot (canonical key + source)
/// and file identity (writer revision, file size and modification time),
/// re-parsed when the revision changes or a background write finishes.
///
/// Slots with an accepted but unfinished write are listed as
/// [`SlotView::pending`]: their names are reserved, so the menu never hands
/// out the same "new save" name to a second save before the first one lands.
pub fn list_save_views(store: &SaveStore) -> Result<Vec<SlotView>, String> {
    scan_views(store.slot_manager(), view_revisions(store), &store.views, 0, || false)
}

type Revisions = BTreeMap<String, SlotRevision>;

fn view_revisions(store: &SaveStore) -> Revisions {
    store.slot_io_opt()
        .map(|io| io.slot_revisions().into_iter()
            .map(|rev| (ResolvedSlot::key_of(&rev.slot), rev)).collect())
        .unwrap_or_default()
}

type ScanResult = Result<Vec<SlotView>, String>;

/// One reader per panel. Superseding requests collapse into one retry.
/// Its cache is private so console reads and write invalidations never wait on it.
#[derive(Default)]
pub(crate) struct MenuScan {
    worker: Option<std::thread::JoinHandle<ScanResult>>,
    epoch: u64,
    revisions: Revisions,
    cancelled: Arc<std::sync::atomic::AtomicBool>,
    requested: bool,
}

impl MenuScan {
    pub fn cancel(&mut self) {
        self.cancelled.store(true, std::sync::atomic::Ordering::Relaxed);
        self.requested = false;
    }

    pub fn request(&mut self) {
        self.cancel();
        self.requested = true;
    }

    pub fn poll(&mut self, store: &SaveStore) -> Option<ScanResult> {
        use std::sync::atomic::Ordering::Relaxed;
        if !self.requested || self.worker.as_ref().is_some_and(|job| !job.is_finished()) {
            return None;
        }
        let epoch = store.view_epoch.load(Relaxed);
        let revisions = view_revisions(store);
        if let Some(job) = self.worker.take() {
            let result = job.join().unwrap_or_else(|_| Err("slot reader panicked".into()));
            if !self.cancelled.load(Relaxed) && self.epoch == epoch && self.revisions == revisions {
                self.requested = false;
                return Some(result);
            }
        }
        self.epoch = epoch;
        self.revisions = revisions.clone();
        let manager = store.slot_manager();
        self.cancelled = Default::default();
        let cancelled = self.cancelled.clone();
        let cache = store.menu_cache.clone();
        match std::thread::Builder::new().name("slot-list".into()).spawn(move || {
            scan_views(manager, revisions, &cache, epoch, || cancelled.load(Relaxed))
        }) {
            Ok(worker) => self.worker = Some(worker),
            Err(error) => {
                self.requested = false;
                return Some(Err(error.to_string()));
            }
        }
        None
    }
}

impl Drop for MenuScan {
    fn drop(&mut self) {
        self.cancel();
    }
}

fn scan_views(
    manager: SlotManager,
    revisions: Revisions,
    views: &Mutex<ViewCache>,
    epoch: u64,
    cancelled: impl Fn() -> bool,
) -> ScanResult {
    let entries = manager
        .slot_entries()
        .map_err(|e| format!("saves: {e}"))?;
    // Keep unavailable entries out of automatic names even when they are
    // directories or cannot be opened for classification. Scan before taking
    // the cache lock so enumeration failure cannot yield an empty menu.
    let occupied = manager.occupied_names().map_err(|e| format!("saves: {e}"))?;
    let mut cache = match views.lock() {
        Ok(cache) => cache,
        Err(poison) => poison.into_inner(),
    };
    if cache.epoch != epoch {
        cache.entries.clear();
        cache.epoch = epoch;
    }
    let mut out: Vec<SlotView> = Vec::with_capacity(entries.len() + revisions.len());
    let mut listed = std::collections::BTreeSet::new();
    for (resolved, path) in entries {
        if cancelled() { return Err("slot scan cancelled".into()); }
        let pending = resolved.source == SlotSource::Own
            && revisions
                .get(&resolved.key)
                .is_some_and(|rev| rev.has_pending());
        let meta = std::fs::metadata(&path).ok();
        let key = ViewKey {
            rev: revisions.get(&resolved.key).map_or(0, |rev| rev.committed),
            len: meta.as_ref().map_or(0, |m| m.len()),
            modified_ns: meta
                .and_then(|m| m.modified().ok())
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map_or(0, |d| d.as_nanos()),
        };
        let cache_key = (resolved.key.clone(), resolved.source);
        let cached = cache
            .entries
            .get(&cache_key)
            // The invalid row depends on a second physical file. Its tick
            // must disappear if the backup was repaired, replaced or moved.
            .filter(|entry| entry.view.info.is_valid() && entry.key == key && entry.view.info.path == path)
            .map(|entry| entry.view.clone());
        if let Some(mut view) = cached {
            view.pending = pending;
            cache.hits += 1;
            out.push(view);
            listed.insert(cache_key);
            continue;
        }
        // One read, one parse of the resolved source entry: metadata and
        // preview of the same version.
        match manager.read_listed_slot(&resolved) {
            Ok((info, file)) => {
                cache.reads += 1;
                let recovery_tick = if !pending && file.is_none() && resolved.source == SlotSource::Own
                    && info.size <= gwe_save::MAX_FILE_BYTES as u64
                {
                    manager.previous_generation(&resolved.name).ok().map(|copy| copy.metadata.tick)
                } else {
                    None
                };
                let view = SlotView {
                    info,
                    preview: file.as_ref().and_then(preview_from_file),
                    pending,
                    recovery_tick,
                };
                cache.entries.insert(
                    cache_key.clone(),
                    CachedView {
                        key,
                        view: view.clone(),
                    },
                );
                out.push(view);
                listed.insert(cache_key);
            }
            // The name remains occupied on a transient sharing/permission
            // error, even when the file has no readable metadata.
            Err(error) => {
                listed.insert(cache_key);
                out.push(SlotView {
                    info: SlotInfo {
                        slot: resolved.name, path, size: key.len, metadata: None,
                        error: Some(error.to_string()), source: resolved.source,
                    },
                    preview: None, pending, recovery_tick: None,
                });
            }
        }
    }
    // Accepted but not yet committed slots: reserve their names.
    for rev in revisions.values() {
        let slot = &rev.slot;
        if rev.pending == 0 {
            continue;
        }
        let key = ResolvedSlot::key_of(slot);
        if listed.contains(&(key.clone(), SlotSource::Own)) {
            continue;
        }
        out.push(SlotView {
            info: SlotInfo {
                slot: slot.clone(),
                path: manager.path_for(slot).unwrap_or_default(),
                size: 0,
                metadata: None,
                error: None,
                source: SlotSource::Own,
            },
            preview: None,
            pending: true,
            recovery_tick: None,
        });
        listed.insert((key, SlotSource::Own));
    }
    for slot in occupied {
        let key = ResolvedSlot::key_of(&slot);
        if listed.contains(&(key.clone(), SlotSource::Own)) || listed.contains(&(key, SlotSource::Legacy)) {
            continue;
        }
        out.push(SlotView {
            info: SlotInfo {
                path: manager.path_for(&slot).unwrap_or_default(),
                slot, size: 0, metadata: None,
                error: Some("slot name occupied by an unavailable entry".to_owned()),
                source: SlotSource::Own,
            },
            preview: None,
            pending: false,
            recovery_tick: None,
        });
    }
    cache.entries.retain(|key, _| listed.contains(key));
    out.sort_by(|a, b| {
        a.info
            .slot
            .cmp(&b.info.slot)
            .then_with(|| source_sort_rank(a.info.source).cmp(&source_sort_rank(b.info.source)))
    });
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
/// An inherited legacy save (plan 70 S2) is labelled with the explicit
/// `[legacy]` source marker so it is never mistaken for an own version.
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
        None => match view.recovery_tick {
            Some(tick) => format!("{} | damaged, backup tick {tick}", view.info.slot),
            None => format!("{} | invalid save", view.info.slot),
        },
    };
    if view.pending && view.info.metadata.is_some() {
        label.push_str(" | saving...");
    }
    if view.info.source == SlotSource::Legacy {
        label = format!("{LEGACY_SOURCE_MARK} {label}");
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

/// Marker put in front of a slot row that comes from the legacy shared
/// directory (an explicit import source, plan 70 S2).
pub const LEGACY_SOURCE_MARK: &str = "[legacy]";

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
    if let Some(tick) = view.recovery_tick {
        return format!(
            "Slot '{}' — {}. Backup tick {tick}. Select Load to request recovery.",
            info.slot, info.error.as_deref().unwrap_or("damaged primary")
        );
    }
    if !info.is_valid() {
        return format!(
            "Slot '{}' is invalid: {}\nFile: {}\n{} B — the slot cannot be loaded.",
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
    if info.source == SlotSource::Legacy {
        out.push_str(&format!(
            "\nsource: legacy shared save {LEGACY_SOURCE_MARK} — load imports this version; the next save writes the application namespace; deleting it needs an explicit legacy choice",
            ));
        out.push_str(&format!("\nfile: {}", info.path.display()));
    }
    out
}

/// Console `saves` command: `saves` lists the slots with metadata and preview
/// (`saves delete <slot>` removes the own slot file; `saves delete <slot>
/// legacy` removes an inherited legacy save explicitly, plan 70 S2 — without
/// that explicit source choice a legacy-only slot is refused).
pub fn console_saves(store: &SaveStore, args: &[String]) -> Result<String, String> {
    match args.first().map(String::as_str) {
        None => format_save_list(store),
        Some("delete") => {
            let Some(slot) = args.get(1) else {
                return Err("usage: saves delete <slot> [own|legacy]".to_owned());
            };
            if args.len() > 3 {
                return Err("usage: saves delete <slot> [own|legacy]".to_owned());
            }
            let source = match args.get(2).map(String::as_str) {
                None | Some("own") => SlotSource::Own,
                Some("legacy") => SlotSource::Legacy,
                Some(other) => {
                    return Err(format!(
                        "usage: saves delete <slot> [own|legacy] (unknown source '{other}')"
                    ))
                }
            };
            store
                .delete_slot_source(slot, source)
                .map_err(|e| format!("saves delete '{slot}': {e}"))?;
            Ok(format!(
                "saves: deleted slot '{slot}' ({})",
                source.label()
            ))
        }
        Some(other) => Err(format!(
            "unknown saves option '{other}' (expected `saves` or `saves delete <slot> [own|legacy]`)"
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
        let legacy_mark = if info.source == SlotSource::Legacy {
            format!("{LEGACY_SOURCE_MARK} ")
        } else {
            String::new()
        };
        match &info.metadata {
            Some(meta) => {
                out.push_str(&format!(
                    "\n  {legacy_mark}{} — {} B | level '{}' | tick {} | game {:.1} s | {:.3} h | saved {} ms | engine {}",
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
                out.push_str(&format!("\n  {legacy_mark}{} — saving...", info.slot));
            }
            None => {
                out.push_str(&format!(
                    "\n  {legacy_mark}{} — {} B | invalid: {}",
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
            source: SlotSource::Own,
        };
        // Pre-44D slot: no preview section.
        let old = SlotView {
            info: info.clone(),
            preview: None,
            pending: false,
            recovery_tick: None,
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
            recovery_tick: None,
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
                source: SlotSource::Own,
            },
            preview: None,
            pending: false,
            recovery_tick: None,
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
            props: None,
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

    /// One-entry `Weather/Time` payload (`name` → `value`).
    fn weather_payload(name: &str, value: &str) -> Vec<u8> {
        let mut w = Writer::new();
        w.u32(1);
        w.str(name);
        w.str(value);
        w.into_vec()
    }

    /// Canonical `v1` dynamic weather state padded with leading zeros in
    /// `rng` to exactly `len` bytes (still a valid `u64`).
    fn dynamic_state_of_len(len: usize) -> String {
        let head = "v1;cur=clear;tgt=rain;tr=1;be=0.5;he=0;t=61.5;trs=1;rng=";
        let tail = ";slot=0;seed=42";
        let digits = len - head.len() - tail.len();
        assert!(digits >= 1);
        format!("{head}{}7{tail}", "0".repeat(digits - 1))
    }

    #[test]
    fn weather_value_byte_limit_is_symmetric_ascii_and_utf8() {
        // ASCII boundary on a plain string value: 511/512 read, 513 refused.
        let ok511 = "a".repeat(511);
        let ok512 = "a".repeat(512);
        let over513 = "a".repeat(513);
        assert_eq!(
            decode_weather(&weather_payload("r_weather", &ok511))
                .expect("511 bytes ASCII")
                .len(),
            1
        );
        assert_eq!(
            decode_weather(&weather_payload("r_weather", &ok512))
                .expect("512 bytes ASCII")
                .len(),
            1
        );
        let err = decode_weather(&weather_payload("r_weather", &over513)).unwrap_err();
        assert!(err.contains("513") && err.contains("512"), "{err}");

        // UTF-8 U+6674 is 3 bytes: 170 chars = 510 bytes; 171 chars = 513.
        let u511 = format!("{}a", "\u{6674}".repeat(170));
        let u512 = format!("{}ab", "\u{6674}".repeat(170));
        let u513 = "\u{6674}".repeat(171);
        assert_eq!(u511.len(), 511);
        assert_eq!(u512.len(), 512);
        assert_eq!(u513.len(), 513);
        assert!(decode_weather(&weather_payload("r_weather", &u511)).is_ok());
        assert!(decode_weather(&weather_payload("r_weather", &u512)).is_ok());
        let err = decode_weather(&weather_payload("r_weather", &u513)).unwrap_err();
        assert!(err.contains("513") && err.contains("512"), "{err}");

        // A multi-byte character straddling the 512-byte boundary: the
        // writer never splits it; 511/512 bytes end on whole characters and
        // one more 4-byte character overflows.
        let edge511 = format!("{}{}", "\u{6674}".repeat(169), "\u{1F600}");
        assert_eq!(edge511.len(), 511);
        let edge512 = format!("{edge511}x");
        assert_eq!(edge512.len(), 512);
        assert!(decode_weather(&weather_payload("r_weather", &edge511)).is_ok());
        assert!(decode_weather(&weather_payload("r_weather", &edge512)).is_ok());
        let edge515 = format!("{edge511}\u{1F600}");
        let err = decode_weather(&weather_payload("r_weather", &edge515)).unwrap_err();
        assert!(err.contains("515") && err.contains("512"), "{err}");

        // A payload whose declared length ends inside a UTF-8 sequence is
        // rejected as invalid UTF-8 (never truncated on a split character).
        let mut split = Vec::new();
        split.extend_from_slice(&1u32.to_le_bytes());
        split.extend_from_slice(&(9u32).to_le_bytes());
        split.extend_from_slice(b"r_weather");
        split.extend_from_slice(&512u32.to_le_bytes());
        split.extend_from_slice(&vec![b'a'; 510]);
        split.extend_from_slice(&"\u{6674}".as_bytes()[..2]);
        let err = decode_weather(&split).unwrap_err();
        assert!(err.contains("UTF-8"), "{err}");

        // The cvar side enforces the same 512-byte limit for
        // `r_weather_dynamic_state` (171 × U+6674 = 513 bytes is refused on
        // input, 512 bytes is accepted).
        let cvars = cvars_app::new_registry();
        {
            let mut reg = cvars_app::lock(&cvars);
            let err = reg.set("r_weather_dynamic_state", &u513).unwrap_err().to_string();
            assert!(err.contains("max 512 bytes"), "{err}");
            reg.set("r_weather_dynamic_state", &u512)
                .expect("512-byte UTF-8 fits the cvar");
            assert_eq!(reg.get("r_weather_dynamic_state"), Some(u512.as_str()));
        }
        // The cvar accepts the 512-byte string but the state codec refuses it
        // (not a `v1` state), so no unreadable slot is written.
        let err = encode_weather(&cvars).expect_err("junk state refused at encode");
        assert!(err.contains("dynamic state"), "{err}");

        // Valid dynamic state at 511/512/513 bytes: cvar accepts 512, refuses
        // 513; the codec reads 512 and refuses 513.
        let state512 = dynamic_state_of_len(512);
        let state513 = dynamic_state_of_len(513);
        assert_eq!(state512.len(), 512);
        assert_eq!(state513.len(), 513);
        assert_eq!(
            decode_weather(&weather_payload(
                "r_weather_dynamic_state",
                &state512
            ))
            .expect("512-byte state decodes")
            .len(),
            1
        );
        let err = decode_weather(&weather_payload("r_weather_dynamic_state", &state513))
            .unwrap_err();
        assert!(err.contains("513") && err.contains("512"), "{err}");
        let cvars = cvars_app::new_registry();
        {
            let mut reg = cvars_app::lock(&cvars);
            reg.set("r_weather_dynamic_state", &state512)
                .expect("512-byte state fits the cvar");
            let err = reg.set("r_weather_dynamic_state", &state513).unwrap_err().to_string();
            assert!(err.contains("max 512 bytes"), "{err}");
            assert_eq!(
                reg.get("r_weather_dynamic_state"),
                Some(state512.as_str()),
                "a refused set leaves the previous value"
            );
        }
        let bytes = encode_weather(&cvars).expect("encode 512-byte state");
        let pairs = decode_weather(&bytes).expect("decode 512-byte state");
        assert_eq!(
            pairs
                .iter()
                .find(|(k, _)| k == "r_weather_dynamic_state")
                .map(|(_, v)| v.as_str()),
            Some(state512.as_str())
        );
    }

    #[test]
    fn weather_empty_and_valid_values_roundtrip() {
        let cvars = cvars_app::new_registry();
        {
            let mut reg = cvars_app::lock(&cvars);
            reg.set("r_weather", "weather_default_groza").unwrap();
            reg.set("r_weather_hour", "21").unwrap();
            reg.set("r_weather_dynamic_state", "").unwrap();
        }
        let bytes = encode_weather(&cvars).expect("empty state encodes");
        let pairs = decode_weather(&bytes).expect("decode empty state");
        let find = |name: &str| {
            pairs
                .iter()
                .find(|(k, _)| k == name)
                .map(|(_, v)| v.as_str())
        };
        assert_eq!(find("r_weather"), Some("weather_default_groza"));
        assert_eq!(find("r_weather_hour"), Some("21"));
        assert_eq!(find("r_weather_dynamic_state"), Some(""));

        let state = "v1;cur=clear;tgt=rain;tr=1;be=0.5;he=0;t=61.5;trs=1;rng=7;slot=0;seed=42";
        let cvars = cvars_app::new_registry();
        cvars_app::lock(&cvars)
            .set("r_weather_dynamic_state", state)
            .unwrap();
        let bytes = encode_weather(&cvars).expect("valid state encodes");
        let pairs = decode_weather(&bytes).expect("decode valid state");
        assert_eq!(
            pairs
                .iter()
                .find(|(k, _)| k == "r_weather_dynamic_state")
                .map(|(_, v)| v.as_str()),
            Some(state),
            "decode(encode(x)) == x for a valid state"
        );
        // The slot field is optional (the tolerant parser defaults it to 0).
        let no_slot = "v1;cur=groza;tgt=groza;tr=0;be=0;he=12.5;t=12.5;trs=3;rng=9;seed=7";
        let mut w = Writer::new();
        w.u32(2);
        w.str("r_weather_dynamic_state");
        w.str(no_slot);
        w.str("r_weather");
        w.str("weather_default_clear");
        let pairs = decode_weather(&w.into_vec()).expect("state without slot decodes");
        assert_eq!(pairs[0].1, no_slot);
    }

    #[test]
    fn weather_dynamic_state_structure_is_validated() {
        let good = "v1;cur=clear;tgt=rain;tr=1;be=0.5;he=0;t=61.5;trs=1;rng=7;slot=0;seed=42";
        assert!(validate_dynamic_state(good).is_ok());
        let bad = [
            "garbage",
            "v2;cur=clear;tgt=rain;tr=1;be=0.5;he=0;t=61.5;trs=1;rng=7;seed=42",
            "v1;cur=clear;cur=rain;tgt=rain;tr=1;be=0.5;he=0;t=61.5;trs=1;rng=7;seed=42",
            "v1;cur=clear;tgt=rain;tr=1;be=0.5;he=0;t=61.5;trs=1;rng=7",
            "v1;cur=clear;tgt=rain;tr=1;be=0.5;he=0;t=61.5;trs=1;rng=7;seed=42;extra=1",
            "v1;cur=clear;tgt=rain;tr=1;be=0.5;he=0;t=61.5;trs=1;rng=7;seed=42;oops",
            "v1;cur=;tgt=rain;tr=1;be=0.5;he=0;t=61.5;trs=1;rng=7;seed=42",
            "v1;cur=bad class;tgt=rain;tr=1;be=0.5;he=0;t=61.5;trs=1;rng=7;seed=42",
            "v1;cur=clear;tgt=rain;tr=2;be=0.5;he=0;t=61.5;trs=1;rng=7;seed=42",
            "v1;cur=clear;tgt=rain;tr=1;be=-1;he=0;t=61.5;trs=1;rng=7;seed=42",
            "v1;cur=clear;tgt=rain;tr=1;be=NaN;he=0;t=61.5;trs=1;rng=7;seed=42",
            "v1;cur=clear;tgt=rain;tr=1;be=inf;he=0;t=61.5;trs=1;rng=7;seed=42",
            "v1;cur=clear;tgt=rain;tr=1;be=0.5;he=0;t=-1;trs=1;rng=7;seed=42",
            "v1;cur=clear;tgt=rain;tr=1;be=0.5;he=0;t=NaN;trs=1;rng=7;seed=42",
            "v1;cur=clear;tgt=rain;tr=1;be=0.5;he=0;t=61.5;trs=x;rng=7;seed=42",
            "v1;cur=clear;tgt=rain;tr=1;be=0.5;he=0;t=61.5;trs=1;rng=7;seed=42;slot=24",
            "v1;cur=clear;tgt=rain;tr=1;be=0.5;he=0;t=61.5;trs=1;rng=7;seed=42;slot=x",
        ];
        for text in bad {
            assert!(
                validate_dynamic_state(text).is_err(),
                "must reject: {text}"
            );
            let err = decode_weather(&weather_payload("r_weather_dynamic_state", text))
                .expect_err("junk state in a slot is refused");
            assert!(err.contains("r_weather_dynamic_state"), "{err}");
        }
        // Encode refuses the same junk before any slot is written.
        let cvars = cvars_app::new_registry();
        cvars_app::lock(&cvars)
            .set("r_weather_dynamic_state", "garbage")
            .unwrap();
        assert!(encode_weather(&cvars).is_err());
    }

    #[test]
    fn refused_weather_encode_keeps_the_previous_slot() {
        let root = std::env::temp_dir().join(format!("gwe-app-d2-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let root_text = root.to_string_lossy().to_string();
        let store = SaveStore::new(&root_text, Some("testlevel"));
        let cvars = cvars_app::new_registry();
        cvars_app::lock(&cvars)
            .set("r_weather_dynamic_state", "v1;cur=clear;tgt=rain;tr=1;be=0.5;he=0;t=61.5;trs=1;rng=7;slot=0;seed=42")
            .unwrap();
        let good = encode_weather(&cvars).expect("valid encode");
        let mut meta = gwe_save::SaveMetadata {
            slot: "quick".to_owned(),
            display_name: "quick".to_owned(),
            level: "testlevel".to_owned(),
            ..gwe_save::SaveMetadata::default()
        };
        meta.fingerprint = [3u8; 16];
        let mut file = gwe_save::SaveFile::new(meta);
        file.set_section(Section::new("Weather/Time", 1, good.clone()))
            .expect("set section");
        let saved = store.slot_manager().save("quick", &file).expect("save");
        // A junk state is refused at encode: the slot file is untouched.
        cvars_app::lock(&cvars)
            .set("r_weather_dynamic_state", "garbage")
            .unwrap();
        let err = encode_weather(&cvars).expect_err("junk refused");
        assert!(err.contains("dynamic state"), "{err}");
        let bytes = std::fs::read(&saved.path).expect("slot file");
        let reread = store.slot_manager().load_bytes("quick").expect("reload slot");
        assert_eq!(bytes, reread);
        let (info, loaded) = store.slot_manager().read_slot("quick").expect("read slot");
        assert!(info.is_valid(), "{:?}", info.error);
        let section = loaded
            .and_then(|f| f.section("Weather/Time").cloned())
            .expect("Weather/Time section");
        assert_eq!(section.bytes, good, "previous slot content intact");
        assert!(decode_weather(&section.bytes).is_ok());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn puddle_state_slot_is_optional_and_validated() {
        let reg = cvars_app::new_registry();
        let read = || decode_weather(&encode_weather(&reg).unwrap()).unwrap()
            .into_iter().find(|(k, _)| k == "r_puddle_state").map(|(_, v)| v);
        assert_eq!(read(), None);
        let state = "v1:3f800000:3f000000";
        cvars_app::lock(&reg).set("r_puddle_state", state).unwrap();
        assert_eq!(read().as_deref(), Some(state));
        assert_eq!(crate::weather_app::parse_puddles(state), Some((1.0, 0.5)));
        for bad in ["v2:3f800000:3f000000", "v1:7fc00000:00000000", "v1:00000000:40000000", "x"] {
            assert!(validate_weather_value("r_puddle_state", bad).is_err());
        }
        cvars_app::lock(&reg).set("r_puddle_save", "0").unwrap();
        assert_eq!(read(), None);
    }

    #[test]
    fn leaf_litter_snapshot_is_optional_and_validated_on_write_and_read() {
        use crate::climate::{LEAF_LITTER_SAVE, LEAF_LITTER_STATE};

        let cvars = cvars_app::new_registry();
        let entries = || decode_weather(&encode_weather(&cvars).unwrap()).unwrap();
        let snapshot = || {
            entries()
                .into_iter()
                .find(|(name, _)| name == LEAF_LITTER_STATE)
                .map(|(_, value)| value)
        };
        assert_eq!(snapshot(), None);
        let state = "v2:3fd80000000000003fe0000000000000bfd0000000000000";
        cvars_app::lock(&cvars).set(LEAF_LITTER_STATE, state).unwrap();
        assert_eq!(snapshot().as_deref(), Some(state));
        cvars_app::lock(&cvars).set(LEAF_LITTER_SAVE, "0").unwrap();
        assert_eq!(snapshot(), None);
        {
            let mut reg = cvars_app::lock(&cvars);
            assert!(reg.set(LEAF_LITTER_SAVE, "invalid").is_err());
            assert!(reg.set(LEAF_LITTER_STATE, &format!("{state}0")).is_err());
            let archive = reg.archive_text();
            assert!(archive.contains(LEAF_LITTER_SAVE));
            assert!(!archive.contains(LEAF_LITTER_STATE));
        }
        cvars_app::lock(&cvars).set(LEAF_LITTER_SAVE, "1").unwrap();
        for bad in [
            "v2:3fd8000000000000",
            "v2:3fd80000000000007ff80000000000000000000000000000",
            "v2:3fd80000000000003ff00000000000003ff0000000000000",
            "v1:7ff8000000000000",
            "v1:7ff0000000000000",
            "v1:bfd8000000000000",
            "v1:3ff0000000000001",
            "v1:3fd800000000000",
            "v1:+000000000000000",
        ] {
            cvars_app::lock(&cvars).set(LEAF_LITTER_STATE, bad).unwrap();
            assert!(encode_weather(&cvars).is_err(), "{bad}");
            let mut payload = Writer::new();
            payload.u32(1);
            payload.str(LEAF_LITTER_STATE);
            payload.str(bad);
            assert!(decode_weather(&payload.into_vec()).is_err(), "{bad}");
        }
    }

    #[test]
    fn snow_slot_accepts_full_history_and_rejects_bad_mass_and_contacts() {
        let registry = cvars_app::new_registry();
        let row = "000000000000000000000000000000003f8000003f80000000000000";
        let state = format!("v1;10;-5.25;1234.125;{}", row.repeat(64));
        cvars_app::lock(&registry).set(crate::climate::SNOW_STATE, &state).unwrap();
        let bytes = encode_weather(&registry).unwrap();
        let pairs = decode_weather(&bytes).unwrap();
        assert!(pairs.iter().any(|(k, v)| k == crate::climate::SNOW_STATE && v == &state));
        let page = format!("0123456789abcdef{row}");
        let full = format!("v1;10;-5.25;1234.125;p2:{}", page.repeat(1024));
        cvars_app::lock(&registry).set(crate::climate::SNOW_STATE, &full).unwrap();
        let pairs = decode_weather(&encode_weather(&registry).unwrap()).unwrap();
        assert!(pairs.iter().any(|(k, v)| k == crate::climate::SNOW_STATE && v == &full));
        assert!(validate_weather_value(crate::climate::SNOW_STATE, &format!("{full}{page}")).is_err());
        for value in ["v2;1;2;3;", "v1;NaN;2;3;", "v1;1;2;31536000;", "v1;1;2;3;garbage",
                      &format!("v1;10;0;0;{}", row.repeat(65)), &format!("v1;0;0;0;{row}")] {
            assert!(validate_weather_value(crate::climate::SNOW_STATE, value).is_err());
        }
    }

    #[test]
    fn ice_slot_round_trips_with_full_footprint_history() {
        let registry = cvars_app::new_registry();
        let row = "000000000000000000000000000000003f8000003f80000000000000";
        let marks = format!("p2:{}", format!("0123456789abcdef{row}").repeat(1024));
        let mut ice = crate::ice::Ice::new(4.);
        ice.advance(86_400., -30., 1., 10.);
        let state = format!("v2;10;-5.25;1234.125;{marks};4;{}", ice.snapshot());
        assert!(state.len() <= crate::climate::STATE_MAX);
        let expected = [
            ("g_water_freeze", "1"),
            ("g_ice_heat_exchange", "1.5"),
            ("g_ice_support", "1"),
            ("g_swim", "1"),
            ("g_swim_depth", "0.88"),
            ("g_swim_speed", "3"),
            ("g_swim_vertical", "2"),
            ("g_swim_npc", "1"),
            ("g_swim_npc_depth", "0.8"),
            ("g_swim_npc_speed", "1.7"),
            ("g_swim_npc_vertical", "1.1"),
            ("g_ice_npc_exit", "0"),
            ("g_ice_npc_exit_time", "1"),
            ("g_ice_npc_exit_reach", "2"),
            ("g_water_current_x", "-1"),
            ("g_water_current_z", "-1"),
            ("g_ice_exit", "0"),
            ("g_ice_exit_time", "0.8"),
            ("g_ice_exit_reach", "1.3"),
            ("g_buoyancy", "1"),
            ("g_buoyancy_density", "2.3"),
            ("g_buoyancy_drag", "2.5"),
            ("g_buoyancy_angular_drag", "1.5"),
            ("g_ice_npc", "0"),
            ("g_ice_npc_kg", "51"),
            ("g_ice_npc_budget", "23"),
            ("g_ice_props", "0"),
            ("g_ice_prop_scale", "70"),
            ("g_ice_min_cm", "8"),
            ("g_ice_load_kg", "120"),
            ("g_ice_break_radius", "0.8"),
            ("g_water_initial_c", "4"),
            (crate::climate::SNOW_STATE, state.as_str()),
        ];
        {
            let mut reg = cvars_app::lock(&registry);
            for (name, value) in expected {
                reg.set(name, value).unwrap();
            }
        }
        let pairs = decode_weather(&encode_weather(&registry).unwrap()).unwrap();
        for (name, value) in expected {
            assert!(pairs.iter().any(|(k, v)| k == name && v == value), "{name}");
        }
        // Combine the largest footprint history with eight levels of damage.
        let mut full = format!("{};i1:", state.replacen("v2;", "v3;", 1));
        for level in 0..8 {
            for i in 0..16 {
                let x = (i as f32 * 2.).to_bits();
                full.push_str(&format!("{level:016x}{x:08x}000000003f8000003f800000"));
            }
        }
        cvars_app::lock(&registry).set(crate::climate::SNOW_STATE, &full).unwrap();
        let pairs = decode_weather(&encode_weather(&registry).unwrap()).unwrap();
        assert!(pairs.iter().any(|(k, v)| k == crate::climate::SNOW_STATE && v == &full));
        for invalid in [
            format!("v2;10;-5.25;1234.125;{marks};4"),
            format!("v2;10;-5.25;1234.125;{marks};31;{}", ice.snapshot()),
            format!("v2;10;-5.25;1234.125;{marks};4;v1,0,NaN,0"),
            format!("{state};extra"),
            format!("{};i1:invalid", state.replacen("v2;", "v3;", 1)),
            format!("{};", state.replacen("v2;", "v3;", 1)),
        ] {
            assert!(validate_weather_value(crate::climate::SNOW_STATE, &invalid).is_err());
        }
    }
}
