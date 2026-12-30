//! `gwe.dialogs.*` — X-Ray dialogue graphs in Lua (wave 19D).
//!
//! The layer bridges [`gwe_dialogs`] (the dialogue XML parser and the phrase
//! graph engine) to Lua and to the application UI:
//!
//! * [`SharedDialogs`] — the shared state: the lazily loaded [`DialogDb`], the
//!   actor dialogue state the engine reads and mutates (info flags, facts,
//!   relation, faction) plus the live inventory / wallet ([`SharedInventory`]
//!   gives money and item counts), the active session and the script hook
//!   registries ([`SharedDialogs::register_predicate_owned`] /
//!   [`SharedDialogs::register_action_owned`], owned by the registering module
//!   and dropped on unload / hot-reload, like `gwe.ai` selectors);
//! * the [`DialogHost`] implementation ([`gwe_dialogs::DialogHost`]) over that
//!   state — money, items, info flags, facts and the pre-resolved script
//!   predicates;
//! * the Lua natives (`gwe.dialogs._*`) and the Lua prelude
//!   ([`DIALOGS_PRELUDE`]) that turns them into the mod-facing API.
//!
//! # Lua surface
//!
//! | Lua | Meaning |
//! |---|---|
//! | `gwe.dialogs.list()` | 1-based array of every loaded dialog id (sorted) |
//! | `gwe.dialogs.has(id)` | `true` when the dialog is in the database |
//! | `gwe.dialogs.available(id[, profile])` | `true` or `false, reasons` (dialog-level `precondition` / `has_info` / `dont_has_info`; with `profile`: the dialog must also be linked from the NPC profile `start_dialog` / `actor_dialog` list) |
//! | `gwe.dialogs.open(id)` | starts a session → state table, or `nil, err` |
//! | `gwe.dialogs.current()` | state table of the open session, or `nil` |
//! | `gwe.dialogs.select(index)` | chooses a reply (the `index` field of `replies`) → step table, or `nil, err` |
//! | `gwe.dialogs.close()` | drops the open session (`true` when one was open) |
//! | `gwe.dialogs.info()` | session flags / events log / database counters (see below) |
//! | `gwe.dialogs.set_info(id, on)` / `has_info(id)` | set / read an actor info portion (game state for the next session) |
//! | `gwe.dialogs.register_predicate(name, fn)` | script predicate callback for `<precondition>module.func` |
//! | `gwe.dialogs.register_action(name, fn)` | script action callback for `<action>module.func` |
//!
//! State table (`open` / `current`) fields: `id`, `phrase` (current phrase
//! id), `text` (`<text>` of the phrase: a localization key or literal text),
//! `script_text`, `caption`, `finished`, `finish_reason`
//! (`no_replies` / `no_available_replies` / `step_limit` / `jump:<dialog>`),
//! `replies` = array of `{ index, phrase, text, script_text, to_dialog,
//! available, is_dummy, is_final, reason, blocked_by }` where `index` is the
//! 0-based engine reply index handed to `select`, `reason` is the first failed
//! condition label (`has_info:x`, `predicate_false:m.f`, ...) and `blocked_by`
//! is the array of every failed condition label.
//!
//! Step table (`select`) fields: `index`, `phrase`, `text`, `script_text`,
//! `jump_to`, `finished`, `finish_reason`, `actions` (script actions invoked)
//! and `events` (log lines of the call).
//!
//! `info()` table: `dialog`, `phrase`, `steps`, `finished`, `finish_reason`,
//! `infos` / `facts` (arrays), `money`, `relation`, `predicates` / `actions`
//! (registered hook names), `errors` (Lua hook errors, added by the prelude),
//! `events` (formatted session log), `loaded`, `load_ms`, `dialogs`,
//! `phrases`, `reports`, `errors_total`.
//!
//! # Error model
//!
//! * **Argument errors** (wrong Lua type, empty id, non-integer index) are
//!   raised with `error(...)` from the Lua prelude.
//! * **Domain failures** (unknown dialog, dialog without a static start
//!   phrase, unavailable reply, out-of-range index, finished session) return
//!   `nil, err` — the `gwe.trade.*` / `gwe.inventory.*` style; they never
//!   panic and never change the dialog state.
//! * A **Lua predicate** that raises an error is isolated with `pcall`: the
//!   predicate counts as `false` and the message is recorded in
//!   `gwe.dialogs.info().errors`. A **Lua action** error is isolated the same
//!   way.
//! * An unregistered script predicate fails its condition
//!   (`predicate_unknown:<name>`), exactly as in `gwe-dialogs`; an
//!   unregistered script action is logged with `ok = false`.
//!
//! # How script hooks are resolved
//!
//! Rust natives cannot call back into Lua (the VM thread is busy executing
//! them), so the prelude resolves the script predicates of a dialog *before*
//! each native call: `gwe.dialogs._predicts(id)` lists every
//! `(name, args)` pair the dialog graph can ask for, the prelude calls the
//! registered Lua predicate of each one with a context table
//! (`{ name, args, dialog, phrase, money, relation, faction, infos, facts }`)
//! and passes the results to the native as `env.preds`. Script actions that
//! the engine executed during a call are returned in `actions` and invoked by
//! the prelude right after the native returns.
//!
//! # Data source
//!
//! [`DialogDb::load_gamedata`] over the opened root
//! (`configs/gameplay/dialogs*.xml`, `character_dialogs*.xml`,
//! `character_desc*.xml`). The database is immutable and shared; loading is
//! done once (see [`SharedDialogs::from_root`]). A missing or broken catalog
//! yields an empty database with diagnostics, never a panic.
//!
//! # Threading
//!
//! All state lives in a `Mutex` inside [`SharedDialogs`] (`Arc`-shared between
//! the VM natives and the host); every operation locks it for the duration of
//! one engine call. No operation locks while calling Lua.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, RwLock, Weak};
use crate::world::WorldView;

use gwe_dialogs::{
    ConditionFailure, DialogCondition, DialogDb, DialogError, DialogEvent, DialogHost,
    DialogSession, FinishReason, ReplyOption,
};
use gwe_script::{ScriptError, ScriptHost, ScriptResult, ScriptValue};

use crate::error::LuaApiError;
use crate::gameplay::{array, native, table, SharedInventory};

/// Maximum number of registered script predicates (`gwe.dialogs.register_predicate`).
pub const MAX_DIALOG_PREDICATES: usize = 128;
/// Maximum number of registered script actions (`gwe.dialogs.register_action`).
pub const MAX_DIALOG_ACTIONS: usize = 128;

// ---------------------------------------------------------------------------
// Public snapshots (shared by Lua and the application UI)
// ---------------------------------------------------------------------------

/// One reply option of the current phrase (see [`ReplyOption`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DialogReplyInfo {
    /// 0-based engine reply index (handed to [`SharedDialogs::select`]).
    pub index: usize,
    /// Target phrase id inside the dialog (`""` for a cross-dialog jump).
    pub phrase: String,
    /// Target dialog id for a `to` jump.
    pub to_dialog: Option<String>,
    /// Display text (`tdisp` override or the target phrase `<text>`: a
    /// localization key or literal text).
    pub text: String,
    /// Script text callback of the target phrase (`<script_text>`), if any.
    pub script_text: Option<String>,
    /// Target phrase `is_final` flag.
    pub is_final: bool,
    /// Target phrase has no text and no script text (dummy line).
    pub is_dummy: bool,
    /// `true` when every condition passes and the reply can be selected.
    pub available: bool,
    /// Every failed condition label (`has_info:x`, `predicate_false:m.f`, ...).
    pub blocked_by: Vec<String>,
}

impl DialogReplyInfo {
    /// First failed condition label (the reason shown for a locked reply).
    pub fn reason(&self) -> Option<&str> {
        self.blocked_by.first().map(String::as_str)
    }
}

/// State of the open dialog session.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DialogSnapshot {
    /// Opaque identity of this presentation. Never reused after load or reopen.
    pub revision: u64,
    /// Dialog id.
    pub id: String,
    /// Current phrase id (`""` when none).
    pub phrase: String,
    /// `<text>` of the current phrase (localization key or literal text).
    pub text: String,
    /// `<script_text>` of the current phrase.
    pub script_text: Option<String>,
    /// `<caption>` of the dialog, if any.
    pub caption: Option<String>,
    /// Reply options of the current phrase in XML order.
    pub replies: Vec<DialogReplyInfo>,
    /// The session ended (`finish_reason` tells why).
    pub finished: bool,
    /// `no_replies` / `no_available_replies` / `step_limit` / `jump:<dialog>`.
    pub finish_reason: Option<String>,
}

impl DialogSnapshot {
    /// First available reply index, if any.
    pub fn first_available(&self) -> Option<usize> {
        self.replies.iter().find(|r| r.available).map(|r| r.index)
    }
}

/// Result of [`SharedDialogs::select`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DialogStepInfo {
    /// Selected reply index.
    pub index: usize,
    /// Phrase that was said.
    pub phrase: String,
    /// `<text>` of the said phrase.
    pub text: String,
    /// `<script_text>` of the said phrase.
    pub script_text: Option<String>,
    /// Target dialog id of a cross-dialog jump.
    pub jump_to: Option<String>,
    /// The session finished with this step.
    pub finished: bool,
    /// Why it finished.
    pub finish_reason: Option<String>,
    /// Script actions the engine invoked during this step (`(name, ok)`).
    pub actions: Vec<(String, bool)>,
    /// Formatted log lines appended by this step.
    pub events: Vec<String>,
    /// State after the step (absent for a cross-dialog jump).
    pub snapshot: Option<DialogSnapshot>,
}

// ---------------------------------------------------------------------------
// Host binding
// ---------------------------------------------------------------------------

/// [`DialogHost`] over the shared actor state + the pre-resolved script
/// predicates of one call.
struct HostState<'a> {
    stashes: &'a quests::stash::Catalog,
    live: &'a mut quests::live::Offers,
    now: Option<u128>,
    infos: &'a mut BTreeSet<String>,
    facts: &'a mut BTreeSet<String>,
    relation: &'a mut i32,
    faction: &'a Option<String>,
    inventory: &'a SharedInventory,
    /// Pre-resolved predicate results (`name` / `name(a,b)` → value).
    resolved: &'a BTreeMap<String, bool>,
    /// Registered script actions (name → owner): a registered name has a Lua
    /// action the prelude invokes right after the native returns, so the
    /// engine log records `ok = true` for it.
    actions: &'a BTreeMap<String, Option<String>>,
    /// Script actions the engine invoked during this call.
    calls: Vec<(String, Vec<String>, bool)>,
}

/// Predicate lookup key: bare name when called without arguments.
fn predicate_key(name: &str, args: &[&str]) -> String {
    if args.is_empty() {
        name.to_owned()
    } else {
        format!("{name}({})", args.join(","))
    }
}

impl DialogHost for HostState<'_> {
    fn has_info(&self, id: &str) -> bool {
        self.infos.contains(id)
    }

    fn set_info(&mut self, id: &str, enabled: bool) {
        if enabled {
            self.infos.insert(id.to_owned());
        } else {
            self.infos.remove(id);
        }
    }

    fn money(&self) -> i64 {
        self.inventory.money()
    }

    fn relation(&self) -> i32 {
        *self.relation
    }

    fn faction(&self) -> Option<&str> {
        self.faction.as_deref()
    }

    fn fact(&self, name: &str) -> bool {
        self.facts.contains(name)
    }

    fn item_count(&self, section: &str) -> u32 {
        self.inventory.count(section)
    }

    fn add_money(&mut self, delta: i64) -> bool {
        if delta >= 0 {
            if self.inventory.money().checked_add(delta).is_none() {
                return false;
            }
            self.inventory.add_money(delta);
            true
        } else {
            // `i64::MIN` has no positive counterpart: refuse instead of
            // panicking on `-delta`.
            match delta.checked_neg() {
                Some(amount) => self.inventory.spend_money(amount),
                None => false,
            }
        }
    }

    fn give_item(&mut self, section: &str, count: u32) -> bool {
        // Plan 74 S1: the same section-name rule as the save writer applies
        // before the item is added; an invalid item is refused (no mutation).
        if count == 0 || self.inventory.count(section).checked_add(count).is_none() {
            return false;
        }
        match self.inventory.try_add(section, count) {
            Ok(_) => true,
            Err(err) => {
                log::warn!(target: "gwe_lua", "dialogs: give_item refused: {err}");
                false
            }
        }
    }

    fn take_item(&mut self, section: &str, count: u32) -> bool {
        self.inventory.remove(section, count)
    }

    fn set_fact(&mut self, name: &str, value: bool) {
        if name.starts_with("@gwe/stash/") || name.starts_with(quests::PREFIX) || name.starts_with(quests::STORY_PREFIX) { return; }
        if value {
            self.facts.insert(name.to_owned());
        } else {
            self.facts.remove(name);
        }
    }

    fn change_relation(&mut self, delta: i32) {
        *self.relation = relation_add(*self.relation, delta);
    }

    fn predicate(&mut self, name: &str, args: &[&str]) -> Option<bool> {
        if let Some(result) = quests::stash::predicate(name) {
            return Some(result);
        }
        if let Some(result) = quests::live::predicate(self, name, args) {
            return Some(result);
        }
        if let Some(result) = quests::offer::predicate(self, name, args) {
            return Some(result);
        }
        let key = predicate_key(name, args);
        self.resolved
            .get(&key)
            .or_else(|| self.resolved.get(name))
            .copied()
    }

    fn action(&mut self, name: &str, args: &[&str]) -> bool {
        if quests::stash::handles(name) {
            return false;
        }
        if quests::live::handles(name) {
            return quests::live::apply(self, name, args);
        }
        if quests::offer::handles(name) {
            return quests::offer::apply(self, name, args);
        }
        // The Lua-side registry mirrors the Rust one: a registered name has a
        // Lua action that the prelude invokes right after the native returns.
        let ok = self.actions.contains_key(name);
        self.calls.push((
            name.to_owned(),
            args.iter().map(|a| (*a).to_owned()).collect(),
            ok,
        ));
        ok
    }
}

fn relation_add(current: i32, delta: i32) -> i32 {
    current.saturating_add(delta)
}

// ---------------------------------------------------------------------------
// Shared state
// ---------------------------------------------------------------------------

/// The active session: plain state, rebuilt into a [`DialogSession`] borrow on
/// every call ([`DialogSession::resume`]).
#[derive(Clone, Debug)]
struct ActiveDialog {
    speaker: Option<(u64, u64)>,
    revision: u64,
    id: String,
    phrase: String,
    steps: usize,
    finished: bool,
    finish_reason: Option<String>,
    replies: Vec<DialogReplyInfo>,
    script_text: Option<String>,
}

fn next_revision() -> u64 {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

impl ActiveDialog {
    fn validate(&self) -> Result<(), String> {
        if self.id.is_empty() || self.id.len() > MAX_DIALOG_ID_BYTES ||
            self.phrase.len() > MAX_DIALOG_ID_BYTES || self.replies.len() > MAX_SAVE_REPLIES ||
            self.script_text.as_deref().is_some_and(|s| s.len() > MAX_DIALOG_TEXT_BYTES) ||
            self.finish_reason.as_deref().is_some_and(|s| s.len() > MAX_DIALOG_TEXT_BYTES) {
            return Err("dialog session exceeds save limits".into());
        }
        for (index, reply) in self.replies.iter().enumerate() {
            if reply.index != index || reply.phrase.len() > MAX_DIALOG_ID_BYTES ||
                reply.text.len() > MAX_DIALOG_TEXT_BYTES ||
                reply.to_dialog.as_deref().is_some_and(|s| s.len() > MAX_DIALOG_TEXT_BYTES) ||
                reply.script_text.as_deref().is_some_and(|s| s.len() > MAX_DIALOG_TEXT_BYTES) ||
                reply.blocked_by.len() > MAX_SAVE_BLOCKED_BY ||
                reply.blocked_by.iter().any(|reason| reason.len() > MAX_DIALOG_ID_BYTES) {
                return Err(format!("dialog reply {index} exceeds save limits"));
            }
        }
        Ok(())
    }

    fn snapshot(&self, db: &DialogDb) -> DialogSnapshot {
        let dialog = db.dialog(&self.id);
        DialogSnapshot {
            revision: self.revision,
            id: self.id.clone(),
            phrase: self.phrase.clone(),
            text: dialog
                .and_then(|d| d.phrase(&self.phrase))
                .map(|p| p.text.clone())
                .unwrap_or_default(),
            script_text: self.script_text.clone(),
            caption: dialog.and_then(|d| d.caption.clone()),
            replies: self.replies.clone(),
            finished: self.finished,
            finish_reason: self.finish_reason.clone(),
        }
    }
}

/// Hot-reload bookkeeping of the script hook registries.
#[derive(Clone, Debug)]
struct HookReload {
    module: String,
    old_predicates: Vec<String>,
    old_actions: Vec<String>,
    kept_predicates: Vec<String>,
    kept_actions: Vec<String>,
}

struct DialogInner {
    stashes: quests::stash::Catalog,
    live: quests::live::Offers,
    supplies: Option<Arc<quests::dynamic::Catalog>>,
    world: Weak<RwLock<Arc<WorldView>>>,
    root: Option<PathBuf>,
    db: Option<Arc<DialogDb>>,
    load_ms: f64,
    inventory: SharedInventory,
    active: Option<ActiveDialog>,
    events: Vec<String>,
    infos: BTreeSet<String>,
    facts: BTreeSet<String>,
    campaign_journal: Weak<Mutex<DialogInner>>,
    quest_timers: quests::QuestTimers,
    quest_catalog: Option<Arc<gwe_assets::ltx::LtxDocument>>,
    quest_definitions: BTreeMap<String, legacy_quests::Definition>,
    relation: i32,
    faction: Option<String>,
    /// Script predicates: name → owning module (`None` = host).
    predicates: BTreeMap<String, Option<String>>,
    /// Script actions: name → owning module (`None` = host).
    actions: BTreeMap<String, Option<String>>,
    reload: Option<HookReload>,
}

impl DialogInner {
    fn new(root: Option<PathBuf>, inventory: SharedInventory) -> Self {
        Self {
            stashes: Default::default(),
            live: Default::default(),
            supplies: None,
            world: Weak::new(),
            root,
            db: None,
            load_ms: 0.0,
            inventory,
            active: None,
            events: Vec::new(),
            infos: BTreeSet::new(),
            facts: BTreeSet::new(),
            campaign_journal: Weak::new(),
            quest_timers: quests::QuestTimers::default(),
            quest_catalog: None,
            quest_definitions: BTreeMap::new(),
            relation: 0,
            faction: None,
            predicates: BTreeMap::new(),
            actions: BTreeMap::new(),
            reload: None,
        }
    }

    /// Only run engine code while holding both locks. Built-ins either
    /// commit wallet, stacks, flags and relation together, or change nothing.
    fn transact<T>(&mut self, speaker: Option<(u64, u64)>, resolved: &BTreeMap<String, bool>,
        run: impl FnOnce(&mut HostState<'_>) -> Result<T, String>) -> Result<T, String> {
        // The entity can retire during Lua predicates, but cannot disappear
        // between this validation and the built-in exchange.
        let world = self.world.upgrade();
        let view = world.as_ref().map(|world| world.read().unwrap_or_else(|e| e.into_inner()));
        let _participant = speaker.map(|key| {
            view.as_ref().ok_or("dialog world retired")?.hold_speaker(key)
        }).transpose()?;
        let mut infos = self.infos.clone();
        let mut facts = self.facts.clone();
        let mut relation = self.relation;
        let mut live = self.live.clone();
        self.inventory.exchange(|inventory| {
            let result = run(&mut HostState {
                stashes: &self.stashes,
                live: &mut live,
                now: self.quest_timers.now,
                infos: &mut infos,
                facts: &mut facts,
                relation: &mut relation,
                faction: &self.faction,
                inventory: &inventory,
                resolved,
                actions: &self.actions,
                calls: Vec::new(),
            })?;
            check_flags(&infos)?;
            check_flags(&facts)?;
            self.live = live;
            self.infos = infos;
            self.facts = facts;
            self.relation = relation;
            Ok(result)
        })
    }

    /// Splits the mutable state into a [`HostState`] for one engine call.
    fn host<'a>(&'a mut self, resolved: &'a BTreeMap<String, bool>) -> HostState<'a> {
        HostState {
            stashes: &self.stashes,
            live: &mut self.live,
            now: self.quest_timers.now,
            infos: &mut self.infos,
            facts: &mut self.facts,
            relation: &mut self.relation,
            faction: &self.faction,
            inventory: &self.inventory,
            resolved,
            actions: &self.actions,
            calls: Vec::new(),
        }
    }
}

/// Shared dialogue state of the application: the dialogue database, the actor
/// dialogue state (info flags, facts, relation, faction), the live
/// wallet/inventory the engine reads ([`SharedInventory`]), the active session
/// and the script hook registries.
#[derive(Clone)]
pub struct SharedDialogs {
    inner: Arc<Mutex<DialogInner>>,
}

impl Default for SharedDialogs {
    fn default() -> Self {
        Self::empty()
    }
}

impl std::fmt::Debug for SharedDialogs {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let inner = self.lock();
        f.debug_struct("SharedDialogs")
            .field("loaded", &inner.db.is_some())
            .field("dialogs", &inner.db.as_ref().map(|db| db.len()).unwrap_or(0))
            .field("active", &inner.active.as_ref().map(|a| a.id.as_str()))
            .field("predicates", &inner.predicates.len())
            .field("actions", &inner.actions.len())
            .finish()
    }
}

impl SharedDialogs {
    /// Let the simulation Lua VM read the player-owned journal without taking
    /// ownership of UI inventory, callbacks or conversation state.
    pub fn bind_campaign_journal(&self, player: &Self) {
        self.lock().campaign_journal = Arc::downgrade(&player.inner);
    }

    /// Retain the same player across a replacement VM or a level transfer.
    pub fn inherit_campaign_journal(&self, previous: &Self) {
        let journal = previous.lock().campaign_journal.clone();
        self.lock().campaign_journal = journal;
    }

    /// Empty state: no game root, no database, empty inventory (used as the
    /// [`crate::LuaApiConfig::dialogs`] default; [`crate::LuaApi::open`] fills
    /// it from the opened root).
    pub fn empty() -> Self {
        Self {
            inner: Arc::new(Mutex::new(DialogInner::new(
                None,
                SharedInventory::empty(),
            ))),
        }
    }

    /// State bound to a game root and a live inventory; the dialogue database
    /// is read on first use ([`Self::load_db`] logs the load time).
    pub fn from_root(root: impl Into<PathBuf>, inventory: SharedInventory) -> Self {
        Self {
            inner: Arc::new(Mutex::new(DialogInner::new(Some(root.into()), inventory))),
        }
    }

    /// Create a private book sharing only already loaded definitions and spawn data.
    pub fn fork_order_book(&self, inventory: SharedInventory) -> Self {
        let template = self.lock();
        let mut book = DialogInner::new(template.root.clone(), inventory);
        book.db = template.db.clone();
        book.supplies = template.supplies.clone();
        book.quest_catalog = template.quest_catalog.clone();
        book.quest_definitions = template.quest_definitions.clone();
        book.stashes = template.stashes.clone();
        Self { inner: Arc::new(Mutex::new(book)) }
    }

    /// `true` when nothing is configured yet (no root, no database, no hooks):
    /// [`crate::LuaApi::open`] replaces such a state with one built from the
    /// opened root.
    pub fn is_empty(&self) -> bool {
        let inner = self.lock();
        inner.root.is_none()
            && inner.db.is_none()
            && inner.predicates.is_empty()
            && inner.actions.is_empty()
    }

    fn lock(&self) -> MutexGuard<'_, DialogInner> {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub(crate) fn staged(&self, module: &str) -> Self {
        let copy = Self::empty();
        copy.replace_registrations(self);
        copy.begin_module_reload(module);
        copy
    }

    pub(crate) fn replace_registrations(&self, other: &Self) {
        let staged = other.lock();
        let mut active = self.lock();
        active.predicates.clone_from(&staged.predicates);
        active.actions.clone_from(&staged.actions);
    }

    /// Whether the dialogue database has been loaded already.
    pub fn is_loaded(&self) -> bool {
        self.lock().db.is_some()
    }

    /// Time the database load took in milliseconds (`0` before the first use).
    pub fn load_ms(&self) -> f64 {
        self.lock().load_ms
    }

    /// Loads (once) and returns the dialogue database. A missing or broken
    /// catalog yields an empty database with diagnostics, never a panic.
    pub fn load_db(&self) -> Arc<DialogDb> {
        let mut inner = self.lock();
        load_locked(&mut inner)
    }

    pub(crate) fn bind_world(&self, view: &Arc<RwLock<Arc<WorldView>>>) {
        self.lock().world = Arc::downgrade(view);
    }

    /// Number of dialogs in the loaded database (loads it on demand).
    pub fn dialog_count(&self) -> usize {
        self.load_db().len()
    }

    // ---- actor dialogue state --------------------------------------------

    /// Sets (`on = true`) or clears an actor info portion.
    pub fn set_info(&self, id: &str, on: bool) {
        let mut inner = self.lock();
        if let Err(error) = set_info_locked(&mut inner.infos, id, on) {
            log::warn!("dialog info refused: {error}");
        }
    }

    /// Whether the actor holds the info portion.
    pub fn has_info(&self, id: &str) -> bool {
        self.lock().infos.contains(id)
    }

    /// Info portions currently held by the actor, sorted.
    pub fn infos(&self) -> Vec<String> {
        self.lock().infos.iter().cloned().collect()
    }

    /// Actor facts (`{actor_set_fact(...)}`), sorted.
    pub fn facts(&self) -> Vec<String> {
        self.lock().facts.iter().cloned().collect()
    }

    /// NPC relation to the actor (`{actor_relation_ge(...)}`).
    pub fn relation(&self) -> i32 {
        self.lock().relation
    }

    /// Sets the NPC relation to the actor.
    pub fn set_relation(&self, value: i32) {
        self.lock().relation = value;
    }

    /// Faction id (`{actor_faction_is(...)}`), if set.
    pub fn faction(&self) -> Option<String> {
        self.lock().faction.clone()
    }

    /// Sets the faction id (`{actor_faction_is(...)}`).
    pub fn set_faction(&self, faction: Option<&str>) {
        if faction.is_none_or(|id| id.len() <= MAX_DIALOG_TEXT_BYTES) {
            self.lock().faction = faction.map(str::to_owned);
        }
    }

    /// Formatted session log lines accumulated since the dialog was opened.
    pub fn events(&self) -> Vec<String> {
        self.lock().events.clone()
    }

    /// Id of the open dialog, if any.
    pub fn active_dialog(&self) -> Option<String> {
        self.lock().active.as_ref().map(|a| a.id.clone())
    }

    // ---- script hook registries ------------------------------------------

    /// Registers a script predicate name owned by `owner` (the module that
    /// registered it; `None` = host). Returns `false` on an empty name or a
    /// full registry; re-registering an existing name returns `true` and marks
    /// it as kept during a reload cycle.
    pub fn register_predicate_owned(&self, name: &str, owner: Option<&str>) -> bool {
        let mut inner = self.lock();
        register_hook(&mut inner, name, owner, true)
    }

    /// Registers a script action name owned by `owner`. See
    /// [`Self::register_predicate_owned`].
    pub fn register_action_owned(&self, name: &str, owner: Option<&str>) -> bool {
        let mut inner = self.lock();
        register_hook(&mut inner, name, owner, false)
    }

    /// Registered script predicate names, sorted.
    pub fn predicates(&self) -> Vec<String> {
        self.lock().predicates.keys().cloned().collect()
    }

    /// Registered script action names, sorted.
    pub fn actions(&self) -> Vec<String> {
        self.lock().actions.keys().cloned().collect()
    }

    /// Drops every script predicate / action registered by `module` (module
    /// unload). Returns tagged names (`predicate:<name>` / `action:<name>`) so
    /// the Lua prelude can clear its tables.
    pub fn drop_module(&self, module: &str) -> Vec<String> {
        let mut inner = self.lock();
        let mut dropped = Vec::new();
        drop_hooks(&mut inner, module, &mut dropped);
        dropped
    }

    /// Starts a hot-reload cycle of `module`: records its registered hooks so
    /// [`Self::finish_module_reload`] can drop what the new version did not
    /// re-register (or roll back a failed attempt).
    pub fn begin_module_reload(&self, module: &str) {
        let mut inner = self.lock();
        let old_predicates: Vec<String> = inner
            .predicates
            .iter()
            .filter(|(_, owner)| owner.as_deref() == Some(module))
            .map(|(name, _)| name.clone())
            .collect();
        let old_actions: Vec<String> = inner
            .actions
            .iter()
            .filter(|(_, owner)| owner.as_deref() == Some(module))
            .map(|(name, _)| name.clone())
            .collect();
        inner.reload = Some(HookReload {
            module: module.to_owned(),
            old_predicates,
            old_actions,
            kept_predicates: Vec::new(),
            kept_actions: Vec::new(),
        });
    }

    /// Finishes the reload cycle started by [`Self::begin_module_reload`].
    ///
    /// * `commit = true` (reload succeeded): drops the module's pre-reload
    ///   hooks that the new version did not re-register;
    /// * `commit = false` (reload rolled back): drops what the failed attempt
    ///   registered and keeps the pre-reload registry.
    ///
    /// Returns tagged names (`predicate:<name>` / `action:<name>`).
    pub fn finish_module_reload(&self, module: &str, commit: bool) -> Vec<String> {
        let mut inner = self.lock();
        let Some(reload) = inner.reload.take() else {
            return Vec::new();
        };
        if reload.module != module {
            inner.reload = Some(reload);
            return Vec::new();
        }
        let mut dropped = Vec::new();
        if commit {
            for name in &reload.old_predicates {
                if !reload.kept_predicates.iter().any(|k| k == name) {
                    inner.predicates.remove(name);
                    dropped.push(format!("predicate:{name}"));
                }
            }
            for name in &reload.old_actions {
                if !reload.kept_actions.iter().any(|k| k == name) {
                    inner.actions.remove(name);
                    dropped.push(format!("action:{name}"));
                }
            }
        } else {
            let stale_predicates: Vec<String> = inner
                .predicates
                .iter()
                .filter(|(name, owner)| {
                    owner.as_deref() == Some(module) && !reload.old_predicates.iter().any(|o| o == *name)
                })
                .map(|(name, _)| name.clone())
                .collect();
            for name in stale_predicates {
                inner.predicates.remove(&name);
                dropped.push(format!("predicate:{name}"));
            }
            let stale_actions: Vec<String> = inner
                .actions
                .iter()
                .filter(|(name, owner)| {
                    owner.as_deref() == Some(module) && !reload.old_actions.iter().any(|o| o == *name)
                })
                .map(|(name, _)| name.clone())
                .collect();
            for name in stale_actions {
                inner.actions.remove(&name);
                dropped.push(format!("action:{name}"));
            }
        }
        dropped
    }

    // ---- dialog operations (Rust API, also used by the app UI) -----------

    /// Dialog ids of the loaded database, sorted.
    pub fn list(&self) -> Vec<String> {
        self.load_db().dialog_ids().map(str::to_owned).collect()
    }

    /// Whether the dialog is in the loaded database.
    pub fn has(&self, id: &str) -> bool {
        self.load_db().contains(id)
    }

    /// Dialog-level availability: the dialog must exist and every dialog-level
    /// condition (`precondition` / `has_info` / `dont_has_info`) must pass.
    /// With `profile` the dialog must also be linked from that NPC profile
    /// (`start_dialog` / `actor_dialog` list). Returns the failed labels: an
    /// empty vector means available.
    pub fn available(&self, id: &str, profile: Option<&str>) -> Vec<String> {
        let mut guard = self.lock();
        let db = load_locked(&mut guard);
        let resolved = BTreeMap::new();
        let mut host = guard.host(&resolved);
        availability(&db, id, profile, &mut host)
    }

    /// [`Self::available`] with pre-resolved script predicate results (the
    /// Lua prelude resolves the registered Lua predicates of the dialog).
    pub fn available_with(
        &self,
        id: &str,
        profile: Option<&str>,
        resolved: &BTreeMap<String, bool>,
    ) -> Vec<String> {
        let mut guard = self.lock();
        let db = load_locked(&mut guard);
        let mut host = guard.host(resolved);
        availability(&db, id, profile, &mut host)
    }

    /// Starts a dialog session (`open`): checks the dialog and its start
    /// phrase, says phrase `"0"` (running its actions) and lists the replies.
    /// Dialog-level preconditions are **not** checked (call
    /// [`Self::available`] first); [`Self::open_with`] takes pre-resolved
    /// script predicate results.
    pub fn open(&self, id: &str) -> Result<DialogSnapshot, String> {
        self.open_with(id, &BTreeMap::new())
    }

    /// [`Self::open`] with pre-resolved script predicate results
    /// (`"module.func"` / `"module.func(a,b)"` → value). The Lua prelude
    /// resolves them with the registered Lua predicates.
    pub fn open_with(
        &self,
        id: &str,
        resolved: &BTreeMap<String, bool>,
    ) -> Result<DialogSnapshot, String> {
        Ok(self.open_with_calls(id, resolved, None)?.0)
    }

    /// State of the open session, if any.
    pub fn current(&self) -> Option<DialogSnapshot> {
        let mut guard = self.lock();
        let db = load_locked(&mut guard);
        let active = guard.active.clone()?;
        Some(active.snapshot(&db))
    }

    /// Chooses reply `index` of the current phrase, see
    /// [`Self::select_with`].
    pub fn select(&self, index: usize) -> Result<DialogStepInfo, String> {
        self.select_with(index, &BTreeMap::new())
    }

    /// Chooses reply `index` of the current phrase: says the target phrase,
    /// runs its actions, re-evaluates the next replies. Errors (no open
    /// session, finished session, index out of range, reply unavailable) leave
    /// the state untouched.
    pub fn select_with(
        &self,
        index: usize,
        resolved: &BTreeMap<String, bool>,
    ) -> Result<DialogStepInfo, String> {
        Ok(self.select_checked(index, resolved, None)?.0)
    }

    /// Reject events from a panel which displayed a previous presentation.
    pub fn select_presented(&self, index: usize, revision: u64) -> Result<DialogStepInfo, String> {
        Ok(self.select_checked(index, &BTreeMap::new(), Some(revision))?.0)
    }

    fn select_checked(&self, index: usize, resolved: &BTreeMap<String, bool>, expected: Option<u64>)
        -> Result<(DialogStepInfo, Vec<(String, Vec<String>, bool)>), String> {
        let mut guard = self.lock();
        let db = load_locked(&mut guard);
        let db_ref: &DialogDb = &db;
        let active = guard
            .active
            .clone()
            .ok_or_else(|| "no open dialog".to_owned())?;
        if expected.is_some_and(|rev| rev != active.revision) {
            return Err("stale dialog reply".into());
        }
        if active.finished {
            return Err("dialog session already finished".to_owned());
        }
        let (info, next, calls) = guard.transact(active.speaker, resolved, |host| {
            let mut session =
                DialogSession::resume(db_ref, host, &active.id, &active.phrase, active.steps)
                    .map_err(error_text)?;
            if let Some(shown) = active.replies.get(index) {
                let current = session.replies().get(index).ok_or("dialog reply disappeared")?;
                if shown.index != index || shown.phrase != current.phrase_id || shown.to_dialog != current.to_dialog {
                    return Err("dialog reply changed".into());
                }
            }
            let step = session.select(host, index).map_err(error_text)?;
            require_exchange(session.log().events())?;
            let events = format_events(session.log().events());
            let calls: Vec<(String, bool)> = host
                .calls
                .iter()
                .map(|(name, _, ok)| (name.clone(), *ok))
                .collect();
            let next = ActiveDialog {
                speaker: active.speaker,
                revision: next_revision(),
                id: session.dialog_id().to_owned(),
                phrase: session.current_phrase_id().unwrap_or("").to_owned(),
                steps: session.steps(),
                finished: session.is_finished(),
                finish_reason: session.finish_reason().map(finish_reason_str),
                replies: session.replies().iter().map(reply_info).collect(),
                script_text: session.current_phrase().and_then(|p| p.script_text.clone()),
            };
            let snapshot = if step.jump_to.is_some() {
                None
            } else {
                Some(next.snapshot(db_ref))
            };
            let info = DialogStepInfo {
                index: step.index,
                phrase: step.phrase_id.clone(),
                text: step.text.clone(),
                script_text: step.script_text.clone(),
                jump_to: step.jump_to.clone(),
                finished: step.finished,
                finish_reason: step.finish_reason.as_ref().map(finish_reason_str),
                actions: calls,
                events,
                snapshot,
            };
            next.validate()?;
            Ok((info, next, take_calls(host)))
        })?;
        append_events(&mut guard.events, &info.events);
        guard.active = Some(next);
        Ok((info, calls))
    }

    /// Closes the open session (`true` when one was open).
    pub fn close(&self) -> bool {
        let mut guard = self.lock();
        let had = guard.active.take().is_some();
        guard.events.clear();
        had
    }

    /// Script predicate calls of a dialog graph: every `<precondition>` /
    /// `{=module.func}` of the dialog, its phrases and its replies, as
    /// `(name, args)` pairs (deduplicated, XML order).
    pub fn script_predicates(&self, id: &str) -> Vec<(String, Vec<String>)> {
        let db = self.load_db();
        let Some(dialog) = db.dialog(id) else {
            return Vec::new();
        };
        let mut out: Vec<(String, Vec<String>)> = Vec::new();
        let mut push = |name: String, args: Vec<String>| {
            if !out
                .iter()
                .any(|(n, a)| *n == name && a.len() == args.len() && a.iter().zip(&args).all(|(x, y)| x == y))
            {
                out.push((name, args));
            }
        };
        for cond in &dialog.conditions {
            collect_condition(cond, &mut push);
        }
        for phrase in &dialog.phrases {
            for cond in &phrase.conditions {
                collect_condition(cond, &mut push);
            }
            for reply in &phrase.replies {
                if let Some(cond) = &reply.cond {
                    collect_condition(cond, &mut push);
                }
            }
        }
        out
    }
}

fn collect_condition(cond: &DialogCondition, push: &mut impl FnMut(String, Vec<String>)) {
    match cond {
        DialogCondition::Script(call) => push(call.name.clone(), Vec::new()),
        DialogCondition::Expr(expr) => {
            if expr.is_script() {
                let name = expr.name.trim_start_matches('=').to_owned();
                push(name, expr.args.clone());
            }
        }
        DialogCondition::HasInfo(_) | DialogCondition::DontHasInfo(_) => {}
    }
}

fn check_flags(flags: &BTreeSet<String>) -> Result<(), String> {
    if flags.len() > MAX_SAVE_DIALOG_LIST || flags.iter().any(|id| id.len() > MAX_DIALOG_TEXT_BYTES) {
        return Err("dialog flags exceed save limits".into());
    }
    Ok(())
}

fn set_info_locked(infos: &mut BTreeSet<String>, id: &str, on: bool) -> Result<(), String> {
    if on {
        if id.len() > MAX_DIALOG_TEXT_BYTES || (infos.len() >= MAX_SAVE_DIALOG_LIST && !infos.contains(id)) {
            return Err("dialog info exceeds save limits".into());
        }
        infos.insert(id.to_owned());
    } else {
        infos.remove(id);
    }
    Ok(())
}

fn require_exchange(events: &[DialogEvent]) -> Result<(), String> {
    for event in events {
        if let DialogEvent::ScriptAction { name, ok: false, .. } = event {
            if quests::offer::handles(name) || quests::live::handles(name) || quests::stash::handles(name) {
                return Err(format!("dialog quest refused: {name}"));
            }
        }
        if let DialogEvent::BuiltinAction { ok: false, action, .. } = event {
            return Err(format!("dialog transaction refused: {action}"));
        }
    }
    Ok(())
}

// Keep diagnostics bounded independently of the durable flags. Trim in
// chunks to avoid shifting the entire log on every step of a long session.
fn diagnostic(mut label: String) -> String {
    label.truncate(label.floor_char_boundary(MAX_DIALOG_ID_BYTES));
    label
}

fn append_events(events: &mut Vec<String>, lines: &[String]) {
    const HISTORY: usize = 1024;
    let tail = &lines[lines.len().saturating_sub(HISTORY)..];
    if events.len() + tail.len() > HISTORY {
        let keep = (HISTORY - tail.len()).min(HISTORY / 2);
        events.drain(..events.len().saturating_sub(keep));
    }
    events.extend(tail.iter().cloned().map(diagnostic));
}

fn graph_key(db: &DialogDb, id: &str) -> Option<u64> {
    use std::hash::{DefaultHasher, Hash, Hasher};
    let d = db.dialog(id)?;
    let mut hash = DefaultHasher::new();
    // Source paths and rendered translations do not participate. If the
    // hash implementation changes, safely close the unverified session.
    (&d.id, &d.init_func, &d.conditions, &d.actions, &d.phrases).hash(&mut hash);
    Some(hash.finish())
}

fn load_locked(inner: &mut DialogInner) -> Arc<DialogDb> {
    if let Some(db) = &inner.db {
        return db.clone();
    }
    let started = std::time::Instant::now();
    let db = match &inner.root {
        Some(root) => DialogDb::load_gamedata(root),
        None => DialogDb::new(),
    };
    let ms = started.elapsed().as_secs_f64() * 1000.0;
    let stats = db.stats();
    log::debug!(
        target: "gwe_lua",
        "dialogs: loaded {} dialog(s), {} phrase(s), {} condition(s), {} action(s), {} error(s) in {:.2} ms",
        stats.dialogs,
        stats.phrases,
        stats.conditions,
        stats.actions,
        stats.errors,
        ms
    );
    let db = Arc::new(db);
    inner.db = Some(db.clone());
    inner.load_ms = ms;
    db
}

fn availability(
    db: &DialogDb,
    id: &str,
    profile: Option<&str>,
    host: &mut dyn DialogHost,
) -> Vec<String> {
    let mut reasons = Vec::new();
    if !db.contains(id) {
        reasons.push(format!("unknown_dialog:{id}"));
        return reasons;
    }
    if let Some(profile) = profile {
        match db.profile(profile) {
            None => reasons.push(format!("profile_unknown:{profile}")),
            Some(p) => {
                if !p.all_dialogs().any(|d| d == id) {
                    reasons.push(format!("profile_no_dialog:{profile}"));
                }
            }
        }
    }
    match db.check_dialog(id, host) {
        Ok(failures) => reasons.extend(failures.iter().map(ConditionFailure::label)),
        Err(e) => reasons.push(error_text(e)),
    }
    reasons
}

fn register_hook(inner: &mut DialogInner, name: &str, owner: Option<&str>, predicate: bool) -> bool {
    let name = name.trim();
    if name.is_empty() {
        return false;
    }
    let owner = owner.filter(|o| !o.is_empty()).map(str::to_owned);
    let (map, limit, kept_field) = if predicate {
        (
            &mut inner.predicates,
            MAX_DIALOG_PREDICATES,
            true, // kept_predicates
        )
    } else {
        (&mut inner.actions, MAX_DIALOG_ACTIONS, false)
    };
    if let Some(previous) = map.get(name) {
        if owner.is_some() && previous != &owner {
            return false;
        }
        if let Some(reload) = inner.reload.as_mut() {
            if owner.as_deref() == Some(reload.module.as_str()) {
                let kept = if kept_field {
                    &mut reload.kept_predicates
                } else {
                    &mut reload.kept_actions
                };
                if !kept.iter().any(|k| k == name) {
                    kept.push(name.to_owned());
                }
            }
        }
        return true;
    }
    if map.len() >= limit {
        return false;
    }
    map.insert(name.to_owned(), owner);
    true
}

fn drop_hooks(inner: &mut DialogInner, module: &str, dropped: &mut Vec<String>) {
    let predicates: Vec<String> = inner
        .predicates
        .iter()
        .filter(|(_, owner)| owner.as_deref() == Some(module))
        .map(|(name, _)| name.clone())
        .collect();
    for name in predicates {
        inner.predicates.remove(&name);
        dropped.push(format!("predicate:{name}"));
    }
    let actions: Vec<String> = inner
        .actions
        .iter()
        .filter(|(_, owner)| owner.as_deref() == Some(module))
        .map(|(name, _)| name.clone())
        .collect();
    for name in actions {
        inner.actions.remove(&name);
        dropped.push(format!("action:{name}"));
    }
}

// ---------------------------------------------------------------------------
// Engine value formatting
// ---------------------------------------------------------------------------

/// Engine error text (`unknown dialog 'x'`, `reply 2 ('7') is not available:
/// ...`).
fn error_text(error: DialogError) -> String {
    error.to_string()
}

fn finish_reason_str(reason: &FinishReason) -> String {
    match reason {
        FinishReason::NoReplies => "no_replies".to_owned(),
        FinishReason::NoAvailableReplies => "no_available_replies".to_owned(),
        FinishReason::JumpToDialog(to) => format!("jump:{to}"),
        FinishReason::StepLimit => "step_limit".to_owned(),
    }
}

fn reply_info(option: &ReplyOption) -> DialogReplyInfo {
    DialogReplyInfo {
        index: option.index,
        phrase: option.phrase_id.clone(),
        to_dialog: option.to_dialog.clone(),
        text: option.text.clone(),
        script_text: option.script_text.clone(),
        is_final: option.is_final,
        is_dummy: option.is_dummy(),
        available: option.available,
        blocked_by: option.blocked_by.iter().take(MAX_SAVE_BLOCKED_BY).map(ConditionFailure::label).map(diagnostic).collect(),
    }
}

/// Formats one session log event as a stable single line.
fn format_event(event: &DialogEvent) -> String {
    match event {
        DialogEvent::DialogStarted { dialog } => format!("started:{dialog}"),
        DialogEvent::PhraseSaid {
            dialog,
            phrase,
            text,
        } => format!("phrase:{dialog}:{phrase}:{text}"),
        DialogEvent::InfoChanged {
            dialog,
            phrase,
            info,
            enabled,
        } => format!("info:{dialog}:{phrase}:{info}={enabled}"),
        DialogEvent::ScriptAction {
            dialog,
            phrase,
            name,
            ok,
        } => format!("action:{dialog}:{phrase}:{name}:ok={ok}"),
        DialogEvent::BuiltinAction {
            dialog,
            phrase,
            action,
            ok,
        } => format!("builtin:{dialog}:{phrase}:{action}:ok={ok}"),
        DialogEvent::ConditionFailed {
            dialog,
            phrase,
            condition,
            failure,
        } => format!(
            "condition:{dialog}:{phrase}:{condition}:{}",
            failure.label()
        ),
        DialogEvent::JumpToDialog { from, to } => format!("jump:{from}->{to}"),
        DialogEvent::DialogFinished { dialog, reason } => {
            format!("finished:{dialog}:{}", finish_reason_str(reason))
        }
        DialogEvent::Diagnostic { dialog, message } => format!("diag:{dialog}:{message}"),
    }
}

fn format_events(events: &[DialogEvent]) -> Vec<String> {
    events.iter().map(format_event).collect()
}

// ---------------------------------------------------------------------------
// Lua natives
// ---------------------------------------------------------------------------

fn str_arg<'a>(args: &'a [ScriptValue], index: usize, what: &str) -> ScriptResult<&'a str> {
    args.get(index)
        .and_then(ScriptValue::as_str)
        .ok_or_else(|| ScriptError::native(format!("gwe.dialogs: expected a string for `{what}`")))
}

fn index_arg(args: &[ScriptValue], index: usize) -> ScriptResult<usize> {
    match args.get(index) {
        Some(ScriptValue::Int(v)) if *v >= 0 => Ok(*v as usize),
        Some(ScriptValue::Number(n)) if n.is_finite() && *n >= 0.0 && n.fract() == 0.0 => {
            Ok(*n as usize)
        }
        _ => Err(ScriptError::native(
            "gwe.dialogs: expected a non-negative integer reply index",
        )),
    }
}

fn str_array(values: &[String]) -> ScriptValue {
    array(
        values
            .iter()
            .map(|v| ScriptValue::Str(v.clone()))
            .collect(),
    )
}

/// Reads the pre-resolved predicate map from the `env` table argument
/// (`{ preds = { ["module.func"] = true } }`).
fn env_predicates(args: &[ScriptValue], index: usize) -> BTreeMap<String, bool> {
    let mut out = BTreeMap::new();
    let Some(ScriptValue::Table(entries)) = args.get(index) else {
        return out;
    };
    let preds = entries
        .iter()
        .find(|(key, _)| key.as_str() == Some("preds"))
        .map(|(_, value)| value);
    let Some(ScriptValue::Table(preds)) = preds else {
        return out;
    };
    for (key, value) in preds {
        if let (Some(key), Some(value)) = (key.as_str(), value.as_bool()) {
            out.insert(key.to_owned(), value);
        }
    }
    out
}

fn reply_table(reply: &DialogReplyInfo) -> ScriptValue {
    table(vec![
        ("index", ScriptValue::Int(reply.index as i64)),
        ("phrase", ScriptValue::Str(reply.phrase.clone())),
        (
            "to_dialog",
            match &reply.to_dialog {
                Some(to) => ScriptValue::Str(to.clone()),
                None => ScriptValue::Nil,
            },
        ),
        ("text", ScriptValue::Str(reply.text.clone())),
        (
            "script_text",
            match &reply.script_text {
                Some(text) => ScriptValue::Str(text.clone()),
                None => ScriptValue::Nil,
            },
        ),
        ("is_final", ScriptValue::Bool(reply.is_final)),
        ("is_dummy", ScriptValue::Bool(reply.is_dummy)),
        ("available", ScriptValue::Bool(reply.available)),
        (
            "reason",
            match reply.reason() {
                Some(reason) => ScriptValue::Str(reason.to_owned()),
                None => ScriptValue::Nil,
            },
        ),
        ("blocked_by", str_array(&reply.blocked_by)),
    ])
}

fn opt_str(value: &Option<String>) -> ScriptValue {
    match value {
        Some(text) => ScriptValue::Str(text.clone()),
        None => ScriptValue::Nil,
    }
}

fn snapshot_table(snapshot: &DialogSnapshot) -> ScriptValue {
    table(vec![
        ("id", ScriptValue::Str(snapshot.id.clone())),
        ("revision", ScriptValue::Int(snapshot.revision as i64)),
        ("phrase", ScriptValue::Str(snapshot.phrase.clone())),
        ("text", ScriptValue::Str(snapshot.text.clone())),
        ("script_text", opt_str(&snapshot.script_text)),
        ("caption", opt_str(&snapshot.caption)),
        ("finished", ScriptValue::Bool(snapshot.finished)),
        ("finish_reason", opt_str(&snapshot.finish_reason)),
        (
            "replies",
            array(snapshot.replies.iter().map(reply_table).collect()),
        ),
    ])
}

fn calls_table(calls: &[(String, Vec<String>, bool)]) -> ScriptValue {
    array(
        calls
            .iter()
            .map(|(name, args, ok)| {
                table(vec![
                    ("name", ScriptValue::Str(name.clone())),
                    ("args", str_array(args)),
                    ("ok", ScriptValue::Bool(*ok)),
                ])
            })
            .collect(),
    )
}

/// Script actions host state observed during a call (`open` / `select`).
fn take_calls(host: &mut HostState<'_>) -> Vec<(String, Vec<String>, bool)> {
    std::mem::take(&mut host.calls)
}

fn error_result(message: String) -> ScriptValue {
    table(vec![
        ("ok", ScriptValue::Bool(false)),
        ("err", ScriptValue::Str(message)),
    ])
}

fn list_native(shared: &SharedDialogs, _args: &[ScriptValue]) -> ScriptResult<ScriptValue> {
    let ids = shared.list();
    Ok(str_array(&ids))
}

fn has_native(shared: &SharedDialogs, args: &[ScriptValue]) -> ScriptResult<ScriptValue> {
    let id = str_arg(args, 0, "id")?;
    Ok(ScriptValue::Bool(shared.has(id)))
}

fn available_native(shared: &SharedDialogs, args: &[ScriptValue]) -> ScriptResult<ScriptValue> {
    let id = str_arg(args, 0, "id")?;
    let profile = args.get(1).and_then(ScriptValue::as_str);
    let resolved = env_predicates(args, 2);
    let reasons = shared.available_with(id, profile, &resolved);
    Ok(table(vec![
        ("ok", ScriptValue::Bool(reasons.is_empty())),
        ("reasons", str_array(&reasons)),
    ]))
}

fn predicts_native(shared: &SharedDialogs, args: &[ScriptValue]) -> ScriptResult<ScriptValue> {
    let Some(id) = args.first().and_then(ScriptValue::as_str) else {
        return Ok(array(Vec::new()));
    };
    let calls = shared
        .script_predicates(id)
        .into_iter()
        .map(|(name, call_args)| {
            let key = if call_args.is_empty() {
                name.clone()
            } else {
                format!("{name}({})", call_args.join(","))
            };
            table(vec![
                ("name", ScriptValue::Str(name.clone())),
                ("key", ScriptValue::Str(key)),
                ("args", str_array(&call_args)),
                ("script", ScriptValue::Str(name)),
            ])
        })
        .collect();
    Ok(array(calls))
}

fn speaker_native(shared: &SharedDialogs, args: &[ScriptValue]) -> ScriptResult<ScriptValue> {
    let id = index_arg(args, 0)? as u64;
    let world = shared.lock().world.upgrade();
    let generation = world.and_then(|w| w.read().unwrap_or_else(|e| e.into_inner()).speaker(id));
    Ok(generation.map(|n| ScriptValue::Int(n as i64)).unwrap_or(ScriptValue::Nil))
}

fn open_native(shared: &SharedDialogs, args: &[ScriptValue]) -> ScriptResult<ScriptValue> {
    let id = str_arg(args, 0, "id")?;
    let resolved = env_predicates(args, 1);
    // `open_with` needs the action calls too: re-open through the shared
    // helper that returns both.
    let speaker = match args.get(2) {
        None | Some(ScriptValue::Nil) => None,
        _ => Some((index_arg(args, 2)? as u64, index_arg(args, 3)? as u64)),
    };
    match shared.open_with_calls(id, &resolved, speaker) {
        Ok((snapshot, calls)) => {
            let entries = vec![
                ("ok", ScriptValue::Bool(true)),
                ("id", ScriptValue::Str(snapshot.id.clone())),
        ("revision", ScriptValue::Int(snapshot.revision as i64)),
                ("phrase", ScriptValue::Str(snapshot.phrase.clone())),
                ("text", ScriptValue::Str(snapshot.text.clone())),
                ("script_text", opt_str(&snapshot.script_text)),
                ("caption", opt_str(&snapshot.caption)),
                ("finished", ScriptValue::Bool(snapshot.finished)),
                ("finish_reason", opt_str(&snapshot.finish_reason)),
                (
                    "replies",
                    array(snapshot.replies.iter().map(reply_table).collect()),
                ),
                ("actions", calls_table(&calls)),
                ("events", str_array(&shared.events())),
            ];
            Ok(table(entries))
        }
        Err(err) => Ok(error_result(err)),
    }
}

fn select_native(shared: &SharedDialogs, args: &[ScriptValue]) -> ScriptResult<ScriptValue> {
    let index = index_arg(args, 0)?;
    let resolved = env_predicates(args, 1);
    let revision = index_arg(args, 2)? as u64;
    let id = str_arg(args, 3, "id")?;
    match shared.select_checked(index, &resolved, Some(revision)) {
        Ok((step, calls)) => {
            Ok(table(vec![
                ("ok", ScriptValue::Bool(true)),
                ("id", ScriptValue::Str(id.to_owned())),
                ("index", ScriptValue::Int(step.index as i64)),
                ("phrase", ScriptValue::Str(step.phrase.clone())),
                ("text", ScriptValue::Str(step.text.clone())),
                ("script_text", opt_str(&step.script_text)),
                ("jump_to", opt_str(&step.jump_to)),
                ("finished", ScriptValue::Bool(step.finished)),
                ("finish_reason", opt_str(&step.finish_reason)),
                ("actions", calls_table(&calls)),
                ("events", str_array(&step.events)),
                (
                    "snapshot",
                    match &step.snapshot {
                        Some(snapshot) => snapshot_table(snapshot),
                        None => ScriptValue::Nil,
                    },
                ),
            ]))
        }
        Err(err) => Ok(error_result(err)),
    }
}

fn current_native(shared: &SharedDialogs, _args: &[ScriptValue]) -> ScriptResult<ScriptValue> {
    match shared.current() {
        Some(snapshot) => Ok(snapshot_table(&snapshot)),
        None => Ok(ScriptValue::Nil),
    }
}

fn close_native(shared: &SharedDialogs, _args: &[ScriptValue]) -> ScriptResult<ScriptValue> {
    Ok(ScriptValue::Bool(shared.close()))
}

fn context_native(shared: &SharedDialogs, _args: &[ScriptValue]) -> ScriptResult<ScriptValue> {
    let db = shared.load_db();
    let guard = shared.lock();
    let active = guard.active.clone();
    Ok(table(vec![
        ("revision", ScriptValue::Int(active.as_ref().map_or(0, |a| a.revision as i64))),
        ("money", ScriptValue::Int(guard.inventory.money())),
        ("relation", ScriptValue::Int(i64::from(guard.relation))),
        (
            "faction",
            match &guard.faction {
                Some(faction) => ScriptValue::Str(faction.clone()),
                None => ScriptValue::Nil,
            },
        ),
        (
            "infos",
            str_array(&guard.infos.iter().cloned().collect::<Vec<_>>()),
        ),
        (
            "facts",
            str_array(&guard.facts.iter().cloned().collect::<Vec<_>>()),
        ),
        (
            "dialog",
            match &active {
                Some(a) => ScriptValue::Str(a.id.clone()),
                None => ScriptValue::Nil,
            },
        ),
        (
            "phrase",
            match &active {
                Some(a) => ScriptValue::Str(a.phrase.clone()),
                None => ScriptValue::Nil,
            },
        ),
        ("dialogs", ScriptValue::Int(db.len() as i64)),
    ]))
}

fn info_native(shared: &SharedDialogs, _args: &[ScriptValue]) -> ScriptResult<ScriptValue> {
    let mut guard = shared.lock();
    let db = load_locked(&mut guard);
    let active = guard.active.clone();
    let stats = db.stats();
    Ok(table(vec![
        ("loaded", ScriptValue::Bool(true)),
        (
            "load_ms",
            ScriptValue::Number(guard.load_ms),
        ),
        ("dialogs", ScriptValue::Int(stats.dialogs as i64)),
        ("phrases", ScriptValue::Int(stats.phrases as i64)),
        ("replies", ScriptValue::Int(stats.replies as i64)),
        ("errors_total", ScriptValue::Int(stats.errors as i64)),
        ("money", ScriptValue::Int(guard.inventory.money())),
        ("relation", ScriptValue::Int(i64::from(guard.relation))),
        (
            "infos",
            str_array(&guard.infos.iter().cloned().collect::<Vec<_>>()),
        ),
        (
            "facts",
            str_array(&guard.facts.iter().cloned().collect::<Vec<_>>()),
        ),
        (
            "predicates",
            str_array(&guard.predicates.keys().cloned().collect::<Vec<_>>()),
        ),
        (
            "actions",
            str_array(&guard.actions.keys().cloned().collect::<Vec<_>>()),
        ),
        (
            "events",
            str_array(&guard.events.clone()),
        ),
        (
            "dialog",
            match &active {
                Some(a) => ScriptValue::Str(a.id.clone()),
                None => ScriptValue::Nil,
            },
        ),
        (
            "phrase",
            match &active {
                Some(a) => ScriptValue::Str(a.phrase.clone()),
                None => ScriptValue::Nil,
            },
        ),
        (
            "steps",
            ScriptValue::Int(active.as_ref().map(|a| a.steps as i64).unwrap_or(0)),
        ),
        (
            "finished",
            ScriptValue::Bool(active.as_ref().map(|a| a.finished).unwrap_or(false)),
        ),
        (
            "finish_reason",
            active
                .as_ref()
                .and_then(|a| a.finish_reason.clone())
                .map(ScriptValue::Str)
                .unwrap_or(ScriptValue::Nil),
        ),
    ]))
}

mod legacy_quests;
mod quests;
pub use quests::QuestJournalEntry;
use quests::{bind_story, quest_accept, quest_accept_catalog, quest_catalog, quest_finish, quest_journal};

fn set_info_native(shared: &SharedDialogs, args: &[ScriptValue]) -> ScriptResult<ScriptValue> {
    let id = str_arg(args, 0, "id")?;
    let on = match args.get(1) {
        Some(ScriptValue::Bool(v)) => *v,
        Some(ScriptValue::Int(v)) => *v != 0,
        Some(ScriptValue::Number(v)) => *v != 0.0,
        None => true,
        _ => {
            return Err(ScriptError::native(
                "gwe.dialogs.set_info: expected a boolean for `on`",
            ))
        }
    };
    set_info_locked(&mut shared.lock().infos, id, on).map_err(ScriptError::native)?;
    Ok(ScriptValue::Bool(on))
}

fn has_info_native(shared: &SharedDialogs, args: &[ScriptValue]) -> ScriptResult<ScriptValue> {
    let id = str_arg(args, 0, "id")?;
    Ok(ScriptValue::Bool(shared.has_info(id)))
}

fn register_predicate_native(
    shared: &SharedDialogs,
    args: &[ScriptValue],
) -> ScriptResult<ScriptValue> {
    let name = str_arg(args, 0, "name")?;
    let owner = args.get(1).and_then(ScriptValue::as_str);
    Ok(ScriptValue::Bool(shared.register_predicate_owned(name, owner)))
}

fn register_action_native(
    shared: &SharedDialogs,
    args: &[ScriptValue],
) -> ScriptResult<ScriptValue> {
    let name = str_arg(args, 0, "name")?;
    let owner = args.get(1).and_then(ScriptValue::as_str);
    Ok(ScriptValue::Bool(shared.register_action_owned(name, owner)))
}

/// Host hook: drops the hooks owned by `module` (module unload).
fn release_module_native(
    shared: &SharedDialogs,
    args: &[ScriptValue],
) -> ScriptResult<ScriptValue> {
    let Some(module) = args.first().and_then(ScriptValue::as_str) else {
        return Ok(array(Vec::new()));
    };
    let dropped = shared.drop_module(module);
    Ok(str_array(&dropped))
}

/// Registers every `gwe.dialogs.*` native function on the VM.
pub(crate) fn register_natives(
    host: &Arc<dyn ScriptHost>,
    shared: &SharedDialogs,
    registrations: &crate::lifecycle::Registrations,
) -> Result<(), LuaApiError> {
    macro_rules! staged {
        ($name:literal, $func:ident) => {{
            let shared = shared.clone();
            let registrations = registrations.clone();
            host.register_fn($name, native(move |args| {
                $func(&registrations.dialogs(&shared), args)
            }))?;
        }};
    }
    macro_rules! reg {
        ($name:literal, $func:ident) => {{
            let shared = shared.clone();
            host.register_fn($name, native(move |args| $func(&shared, args)))?;
        }};
    }
    reg!("gwe.dialogs._list", list_native);
    reg!("gwe.dialogs._has", has_native);
    reg!("gwe.dialogs._available", available_native);
    reg!("gwe.dialogs._predicts", predicts_native);
    reg!("gwe.dialogs._speaker", speaker_native);
    reg!("gwe.dialogs._open", open_native);
    reg!("gwe.dialogs._select", select_native);
    reg!("gwe.dialogs._current", current_native);
    reg!("gwe.dialogs._close", close_native);
    reg!("gwe.dialogs._info", info_native);
    reg!("gwe.dialogs._context", context_native);
    reg!("gwe.dialogs._quest_accept", quest_accept);
    reg!("gwe.dialogs._quest_accept_catalog", quest_accept_catalog);
    reg!("gwe.dialogs._quest_catalog", quest_catalog);
    reg!("gwe.dialogs._quest_finish", quest_finish);
    reg!("gwe.dialogs._quest_journal", quest_journal);
    reg!("gwe.dialogs._bind_story", bind_story);
    reg!("gwe.dialogs._set_info", set_info_native);
    reg!("gwe.dialogs._has_info", has_info_native);
    staged!("gwe.dialogs._register_predicate", register_predicate_native);
    staged!("gwe.dialogs._register_action", register_action_native);
    staged!("gwe.dialogs._release_module", release_module_native);
    Ok(())
}

// ---------------------------------------------------------------------------
// Lua prelude
// ---------------------------------------------------------------------------

/// Lua prelude of `gwe.dialogs.*` (evaluated once when the VM opens).
pub(crate) const DIALOGS_PRELUDE: &str = r#"
gwe = gwe or {}
gwe.dialogs = gwe.dialogs or {}
gwe.dialogs._predicates = gwe.dialogs._predicates or {}
gwe.dialogs._actions = gwe.dialogs._actions or {}
gwe.dialogs._errors = gwe.dialogs._errors or {}

local dl = gwe.dialogs
local native_open, native_select, native_close = dl._open, dl._select, dl._close
dl._open, dl._select, dl._close = nil, nil, nil
local checking = false
local qa, qf, qj = dl._quest_accept, dl._quest_finish, dl._quest_journal
dl._quest_accept, dl._quest_finish, dl._quest_journal = nil, nil, nil
local qac, qc = dl._quest_accept_catalog, dl._quest_catalog
dl._quest_accept_catalog, dl._quest_catalog = nil, nil
local bind_story = dl._bind_story
dl._bind_story = nil
gwe.quests = {
    rebind_story = function(name, old_level, old_slot, old_generation, level, slot, generation)
        if checking or old_generation == nil then return false end
        return bind_story(name, level, slot, generation, old_level, old_slot, old_generation)
    end,
    bind_story = function(name, level, slot, generation)
        if checking then return false end
        return bind_story(name, level, slot, generation)
    end,
    accept = function(id, level, target, kind, condition, reward, duration_ms)
        if checking then return false end
        return qa(id, level, target, kind, condition, reward or 0, duration_ms)
    end,
    accept_catalog = function(id, level, target, duration_ms)
        if checking then return false end
        return qac(id, level, target, duration_ms)
    end,
    catalog = function() return qc() end,
    turn_in = function(id)
        if checking then return false end
        return qf(id, true)
    end,
    cancel = function(id)
        if checking then return false end
        return qf(id, false)
    end,
    journal = function() return qj() end,
    markers = function(level)
        if type(level) ~= "string" then error("gwe.quests.markers: level must be a string", 2) end
        return qj(level)
    end,
}
local owner, bind = __gwe_owner, gwe._bind
local text_callbacks = {}

local function dl_str(value, what, fname, level)
    if type(value) ~= "string" or not value:match("%S") then
        error(fname .. ": " .. what .. " must be a non-empty string", level or 3)
    end
    return value
end

-- Evaluates every registered Lua predicate the dialog graph may ask for and
-- returns the `env` table handed to the natives (`env.preds[key] = value`).
-- Predicate errors are isolated with `pcall` (the predicate counts as false).
local function collect_env(id)
    local env = { preds = {} }
    if type(id) ~= "string" or id == "" then
        return env
    end
    local calls = dl._predicts(id)
    if type(calls) ~= "table" or #calls == 0 then
        return env
    end
    local ctx = dl._context() or {}
    ctx.dialog = id
    for _, call in ipairs(calls) do
        local fn = dl._predicates[call.name]
        if type(fn) == "function" then
            ctx.name = call.name
            ctx.args = call.args or {}
            checking = true
            local ok, result = pcall(fn, ctx)
            checking = false
            if ok then
                env.preds[call.key] = (result == true) or (result ~= nil and result ~= false)
            else
                env.preds[call.key] = false
                dl._errors[#dl._errors + 1] = "predicate " .. call.name .. ": " .. tostring(result)
            end
        end
    end
    return env
end

-- Invokes the registered Lua actions executed by the engine during a call.
local function run_actions(res)
    if type(res) ~= "table" or type(res.actions) ~= "table" then
        return
    end
    for _, call in ipairs(res.actions) do
        local fn = dl._actions[call.name]
        if type(fn) == "function" then
            local ctx = dl._context() or {}
            ctx.name = call.name
            ctx.args = call.args or {}
            ctx.dialog = res.id
            ctx.phrase = res.phrase
            local ok, err = pcall(fn, ctx)
            if not ok then
                dl._errors[#dl._errors + 1] = "action " .. call.name .. ": " .. tostring(err)
            end
        end
    end
end

local function resolve_text(row, id)
    if type(row) ~= "table" or row.script_text == nil then return end
    local entry = text_callbacks[row.script_text]
    if entry == nil then return end
    local ctx = dl._context() or {}
    ctx.dialog, ctx.phrase, ctx.name = id, row.phrase, row.script_text
    local was_checking = checking
    checking = true
    local ok, value = pcall(entry.fn, ctx)
    checking = was_checking
    if ok and type(value) == "string" and #value <= 65536 then
        row.text = value
    elseif not ok then
        dl._errors[#dl._errors + 1] = "script_text " .. row.script_text .. ": " .. tostring(value)
    end
end

local function resolve_snapshot_text(snapshot)
    if type(snapshot) ~= "table" or checking then return snapshot end
    resolve_text(snapshot, snapshot.id)
    for _, reply in ipairs(snapshot.replies or {}) do
        resolve_text(reply, snapshot.id)
    end
    return snapshot
end

local function result(res, fname)
    if type(res) == "table" then
        if res.ok then
            return res
        end
        return nil, res.err or (fname .. " failed")
    end
    return nil, fname .. " failed"
end

function dl.list()
    return dl._list()
end

function dl.has(id)
    dl_str(id, "dialog id", "gwe.dialogs.has")
    return dl._has(id)
end

function dl.available(id, profile)
    if checking then return false, { "recursive predicate" } end
    dl_str(id, "dialog id", "gwe.dialogs.available")
    if profile ~= nil then
        dl_str(profile, "profile", "gwe.dialogs.available")
    end
    local res = dl._available(id, profile, collect_env(id))
    if type(res) ~= "table" then
        return false, { "gwe.dialogs.available failed" }
    end
    if res.ok then
        return true
    end
    return false, res.reasons or {}
end

function dl.open(id, speaker)
    if checking then return nil, "predicate cannot change dialog" end
    dl_str(id, "dialog id", "gwe.dialogs.open")
    dl._errors = {}
    local generation
    if speaker ~= nil then
        generation = dl._speaker(speaker)
        if generation == nil then return nil, "missing dialog participant" end
    end
    local res, err = result(native_open(id, collect_env(id), speaker, generation), "gwe.dialogs.open")
    if not res then
        return nil, err
    end
    run_actions(res)
    return resolve_snapshot_text(res)
end

function dl.select(index, revision)
    if checking then return nil, "predicate cannot change dialog" end
    if type(index) ~= "number" or index ~= math.floor(index) or index < 0 then
        error("gwe.dialogs.select: index must be a non-negative integer", 2)
    end
    local ctx = dl._context() or {}
    if not ctx.dialog then return nil, "no open dialog" end
    if revision ~= nil and revision ~= ctx.revision then return nil, "stale dialog reply" end
    local res, err = result(native_select(index, collect_env(ctx.dialog), ctx.revision, ctx.dialog), "gwe.dialogs.select")
    if not res then
        return nil, err
    end
    run_actions(res)
    resolve_text(res, res.id or ctx.dialog)
    resolve_snapshot_text(res.snapshot)
    return res
end

function dl.current()
    return resolve_snapshot_text(dl._current())
end

function dl.close()
    if checking then return false, "predicate cannot change dialog" end
    local closed = native_close()
    return closed == true
end

function dl.info()
    local info = dl._info()
    if type(info) ~= "table" then
        return {}
    end
    info.errors = dl._errors
    return info
end

function dl.set_info(id, on)
    if checking then return nil, "predicate cannot change dialog" end
    dl_str(id, "info id", "gwe.dialogs.set_info")
    if on ~= nil and type(on) ~= "boolean" then
        error("gwe.dialogs.set_info: on must be a boolean", 2)
    end
    return dl._set_info(id, on)
end

function dl.has_info(id)
    dl_str(id, "info id", "gwe.dialogs.has_info")
    return dl._has_info(id)
end

function dl.register_predicate(name, fn)
    dl_str(name, "name", "gwe.dialogs.register_predicate")
    if type(fn) ~= "function" then
        error("gwe.dialogs.register_predicate: predicate must be a function", 2)
    end
    local ok = dl._register_predicate(name, (owner()))
    if ok then
        dl._predicates[name] = bind(fn, dl._predicates[name])
    end
    return ok
end

function dl.register_action(name, fn)
    dl_str(name, "name", "gwe.dialogs.register_action")
    if type(fn) ~= "function" then
        error("gwe.dialogs.register_action: action must be a function", 2)
    end
    local ok = dl._register_action(name, (owner()))
    if ok then
        dl._actions[name] = bind(fn, dl._actions[name])
    end
    return ok
end

function dl.register_text(name, fn)
    dl_str(name, "name", "gwe.dialogs.register_text")
    if type(fn) ~= "function" then
        error("gwe.dialogs.register_text: callback must be a function", 2)
    end
    if checking then return false end
    local module = owner()
    local current = text_callbacks[name]
    if current ~= nil and current.module ~= module then return false end
    text_callbacks[name] = { module = module, fn = bind(fn, current and current.fn) }
    return true
end

-- Host hook: drops the hooks owned by `module` (unload / failed reload).
function dl._drop_module(module)
    if type(module) ~= "string" or module == "" then
        return 0
    end
    local dropped = dl._release_module(module)
    if type(dropped) ~= "table" then
        return 0
    end
    local count = 0
    for name, entry in pairs(text_callbacks) do
        if entry.module == module then
            text_callbacks[name] = nil
            count = count + 1
        end
    end
    for _, tagged in ipairs(dropped) do
        local kind, name = tostring(tagged):match("^(%a+):(.*)$")
        if kind == "predicate" then
            dl._predicates[name] = nil
            count = count + 1
        elseif kind == "action" then
            dl._actions[name] = nil
            count = count + 1
        end
    end
    return count
end
"#;

// ---------------------------------------------------------------------------
// Internals used by the natives / the application
// ---------------------------------------------------------------------------

impl SharedDialogs {
    /// [`Self::open_with`] plus the script action calls the engine performed
    /// during the call (`(name, ok)`), used by the Lua native.
    fn open_with_calls(
        &self,
        id: &str,
        resolved: &BTreeMap<String, bool>,
        speaker: Option<(u64, u64)>,
    ) -> Result<(DialogSnapshot, Vec<(String, Vec<String>, bool)>), String> {
        let mut guard = self.lock();
        let db = load_locked(&mut guard);
        let db_ref: &DialogDb = &db;
        if id == "gwe_dynamic" && guard.live.is_empty() {
            return Err("no live quest giver".into());
        }
        let (snapshot, events, active, calls) = guard.transact(speaker, resolved, |host| {
            let session = DialogSession::start(db_ref, host, id).map_err(error_text)?;
            require_exchange(session.log().events())?;
            let events = format_events(session.log().events());
            let active = ActiveDialog {
                speaker,
                revision: next_revision(),
                id: session.dialog_id().to_owned(),
                phrase: session.current_phrase_id().unwrap_or("").to_owned(),
                steps: session.steps(),
                finished: session.is_finished(),
                finish_reason: session.finish_reason().map(finish_reason_str),
                replies: session.replies().iter().map(reply_info).collect(),
                script_text: session.current_phrase().and_then(|p| p.script_text.clone()),
            };
            let snapshot = active.snapshot(db_ref);
            let calls = take_calls(host);
            active.validate()?;
            Ok((snapshot, events, active, calls))
        })?;
        guard.active = Some(active);
        guard.events.clear();
        append_events(&mut guard.events, &events);
        Ok((snapshot, calls))
    }
}

impl SharedDialogs {
    /// Writes the mutable dialogue state to a save section payload (plan
    /// 44A): the active session (dialog id, phrase, step counter, replies,
    /// finished / finish reason, script text), the actor dialogue state
    /// (info portions, facts, relation, faction) and the event log. The
    /// dialogue database and the script predicate / action registries are
    /// derived from the level configs and the Lua modules and are not stored.
    pub fn encode_state(&self, w: &mut gwe_save::Writer) {
        let inner = self.lock();
        // A live NPC lease has no stable identity across world installation.
        // Save its confirmed flags and inventory, never a resumable old reply.
        let saved = inner.active.as_ref().filter(|a| a.speaker.is_none() && a.id != "gwe_dynamic");
        match saved {
            Some(active) => {
                w.bool(true);
                w.str(&active.id);
                w.str(&active.phrase);
                w.u64(active.steps as u64);
                w.bool(active.finished);
                write_dialog_opt_str(w, active.finish_reason.as_deref());
                w.u32(active.replies.len().min(u32::MAX as usize) as u32);
                for reply in &active.replies {
                    w.u32(reply.index.min(u32::MAX as usize) as u32);
                    w.str(&reply.phrase);
                    write_dialog_opt_str(w, reply.to_dialog.as_deref());
                    w.str(&reply.text);
                    write_dialog_opt_str(w, reply.script_text.as_deref());
                    w.bool(reply.is_final);
                    w.bool(reply.is_dummy);
                    w.bool(reply.available);
                    w.u32(reply.blocked_by.len().min(u32::MAX as usize) as u32);
                    for reason in &reply.blocked_by {
                        w.str(reason);
                    }
                }
                write_dialog_opt_str(w, active.script_text.as_deref());
            }
            None => w.bool(false),
        }
        write_dialog_str_list(w, &inner.events);
        let infos: Vec<&str> = inner.infos.iter().map(String::as_str).collect();
        write_dialog_str_refs(w, &infos);
        let facts: Vec<&str> = inner.facts.iter().map(String::as_str).collect();
        write_dialog_str_refs(w, &facts);
        w.i32(inner.relation);
        write_dialog_opt_str(w, inner.faction.as_deref());
        let key = saved.and_then(|a| graph_key(inner.db.as_deref()?, &a.id));
        w.u64(key.unwrap_or(0));
    }

    /// Resets the mutable dialogue state to the initial state (plan 101A/S1):
    /// no active session, empty event log, no info portions / facts, neutral
    /// relation and no faction. Used when a save has no `Dialogs` section so
    /// the previous world's dialogue progress does not leak into the loaded
    /// one. The dialogue database and the script hook registries are kept.
    pub fn reset_state(&self) {
        let mut inner = self.lock();
        inner.live.clear();
        inner.active = None;
        inner.events.clear();
        inner.infos.clear();
        inner.facts.clear();
        inner.quest_timers = quests::QuestTimers::default();
        inner.relation = 0;
        inner.faction = None;
    }

    /// Restores the mutable dialogue state from a save section payload
    /// written by [`Self::encode_state`]. The whole payload is validated
    /// before the live state is replaced, so a decode error leaves the current
    /// dialogue state untouched.
    pub fn decode_state(&self, r: &mut gwe_save::Reader<'_>) -> Result<(), String> {
        self.decode_version(r, None)
    }

    /// The enclosing save supplies the version. A truncated v2 must never
    /// be mistaken for an older session lacking its graph identity.
    pub fn decode_version(&self, r: &mut gwe_save::Reader<'_>, version: Option<u32>) -> Result<(), String> {
        let active_flag = r.bool().map_err(|e| format!("dialogs: active flag: {e}"))?;
        let active = if active_flag {
            Some(read_dialog_active(r)?)
        } else {
            None
        };
        let events = read_dialog_str_list(r, "dialogs: events")?;
        let infos = read_dialog_str_list(r, "dialogs: infos")?;
        let facts = read_dialog_str_list(r, "dialogs: facts")?;
        let relation = r.i32().map_err(|e| format!("dialogs: relation: {e}"))?;
        let faction = read_dialog_opt_str(r, "dialogs: faction")?;
        let key = if version == Some(2) || (version.is_none() && !r.is_empty()) {
            Some(r.u64().map_err(|e| format!("dialogs: graph identity: {e}"))?)
        } else {
            None
        };
        let mut inner = self.lock();
        inner.live.clear();
        inner.active = active.filter(|a| {
            if a.id == "gwe_dynamic" { return false; }
            let Some(key) = key else { return false };
            let db = load_locked(&mut inner);
            let matches = graph_key(&db, &a.id) == Some(key) &&
                db.dialog(&a.id).is_some_and(|d| d.phrase(&a.phrase).is_some()) &&
                a.validate().is_ok();
            if !matches { log::warn!("closed stale dialogue '{}' on load", a.id); }
            matches
        });
        inner.events.clear();
        append_events(&mut inner.events, &events);
        inner.infos = infos.into_iter().collect();
        inner.facts = facts.into_iter().collect();
        inner.stashes.invalidate_level();
        inner.quest_timers = quests::QuestTimers::restore(&inner.facts);
        inner.relation = relation;
        inner.faction = faction.filter(|f| !f.is_empty());
        Ok(())
    }
}

/// Maximum dialog replies in one saved active session.
const MAX_SAVE_REPLIES: usize = 4_096;
/// Maximum blocked-by reasons per reply.
const MAX_SAVE_BLOCKED_BY: usize = 256;
/// Maximum dialogue strings (events / infos / facts) in one save payload.
const MAX_SAVE_DIALOG_LIST: usize = 65_536;
/// Maximum byte length of a dialogue id / phrase / reason string.
const MAX_DIALOG_ID_BYTES: usize = 256;
/// Maximum byte length of a dialogue text / script text string.
const MAX_DIALOG_TEXT_BYTES: usize = 65_536;

fn write_dialog_opt_str(w: &mut gwe_save::Writer, value: Option<&str>) {
    match value {
        Some(text) => {
            w.bool(true);
            w.str(text);
        }
        None => w.bool(false),
    }
}

fn read_dialog_opt_str(
    r: &mut gwe_save::Reader<'_>,
    what: &str,
) -> Result<Option<String>, String> {
    let present = r.bool().map_err(|e| format!("{what}: {e}"))?;
    if !present {
        return Ok(None);
    }
    let text = r
        .str_limited(MAX_DIALOG_TEXT_BYTES, "dialog text")
        .map_err(|e| format!("{what}: {e}"))?;
    Ok(Some(text.to_owned()))
}

fn write_dialog_str_list(w: &mut gwe_save::Writer, values: &[String]) {
    let refs: Vec<&str> = values.iter().map(String::as_str).collect();
    write_dialog_str_refs(w, &refs);
}

fn write_dialog_str_refs(w: &mut gwe_save::Writer, values: &[&str]) {
    w.u32(values.len().min(u32::MAX as usize) as u32);
    for value in values {
        w.str(value);
    }
}

fn read_dialog_str_list(
    r: &mut gwe_save::Reader<'_>,
    what: &str,
) -> Result<Vec<String>, String> {
    let count = r.u32().map_err(|e| format!("{what}: {e}"))? as usize;
    if count > MAX_SAVE_DIALOG_LIST {
        return Err(format!(
            "{what}: {count} entries exceed the limit of {MAX_SAVE_DIALOG_LIST}"
        ));
    }
    let mut out = Vec::with_capacity(count.min(256));
    for index in 0..count {
        let value = r
            .str_limited(MAX_DIALOG_TEXT_BYTES, "dialogue string")
            .map_err(|e| format!("{what}[{index}]: {e}"))?;
        out.push(value.to_owned());
    }
    Ok(out)
}

fn read_dialog_active(r: &mut gwe_save::Reader<'_>) -> Result<ActiveDialog, String> {
    let id = r
        .str_limited(MAX_DIALOG_ID_BYTES, "dialogs: active id")
        .map_err(|e| format!("dialogs: active id: {e}"))?
        .to_owned();
    if id.is_empty() {
        return Err("dialogs: active dialog has an empty id".to_owned());
    }
    let phrase = r
        .str_limited(MAX_DIALOG_ID_BYTES, "dialogs: active phrase")
        .map_err(|e| format!("dialogs: active phrase: {e}"))?
        .to_owned();
    let steps_raw = r.u64().map_err(|e| format!("dialogs: active steps: {e}"))?;
    let steps = usize::try_from(steps_raw)
        .map_err(|_| format!("dialogs: active steps {steps_raw} out of range"))?;
    let finished = r.bool().map_err(|e| format!("dialogs: active finished: {e}"))?;
    let finish_reason = read_dialog_opt_str(r, "dialogs: active finish_reason")?;
    let reply_count = r.u32().map_err(|e| format!("dialogs: replies: {e}"))? as usize;
    if reply_count > MAX_SAVE_REPLIES {
        return Err(format!(
            "dialogs: {reply_count} replies exceed the limit of {MAX_SAVE_REPLIES}"
        ));
    }
    let mut replies = Vec::with_capacity(reply_count.min(64));
    for i in 0..reply_count {
        let what = format!("dialogs: reply {i}");
        let index = r.u32().map_err(|e| format!("{what} index: {e}"))? as usize;
        let phrase = r
            .str_limited(MAX_DIALOG_ID_BYTES, "dialog reply phrase")
            .map_err(|e| format!("{what} phrase: {e}"))?
            .to_owned();
        let to_dialog = read_dialog_opt_str(r, &format!("{what} to_dialog"))?;
        let text = r
            .str_limited(MAX_DIALOG_TEXT_BYTES, "dialog reply text")
            .map_err(|e| format!("{what} text: {e}"))?
            .to_owned();
        let script_text = read_dialog_opt_str(r, &format!("{what} script_text"))?;
        let is_final = r.bool().map_err(|e| format!("{what} is_final: {e}"))?;
        let is_dummy = r.bool().map_err(|e| format!("{what} is_dummy: {e}"))?;
        let available = r.bool().map_err(|e| format!("{what} available: {e}"))?;
        let blocked_count = r
            .u32()
            .map_err(|e| format!("{what} blocked_by: {e}"))? as usize;
        if blocked_count > MAX_SAVE_BLOCKED_BY {
            return Err(format!(
                "{what}: {blocked_count} blocked_by reasons exceed the limit of {MAX_SAVE_BLOCKED_BY}"
            ));
        }
        let mut blocked_by = Vec::with_capacity(blocked_count.min(16));
        for j in 0..blocked_count {
            let reason = r
                .str_limited(MAX_DIALOG_ID_BYTES, "dialog blocked_by reason")
                .map_err(|e| format!("{what} blocked_by[{j}]: {e}"))?
                .to_owned();
            blocked_by.push(reason);
        }
        replies.push(DialogReplyInfo {
            index,
            phrase,
            to_dialog,
            text,
            script_text,
            is_final,
            is_dummy,
            available,
            blocked_by,
        });
    }
    let script_text = read_dialog_opt_str(r, "dialogs: active script_text")?;
    Ok(ActiveDialog {
        speaker: None,
        revision: next_revision(),
        id,
        phrase,
        steps,
        finished,
        finish_reason,
        replies,
        script_text,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_shared_state_is_safe() {
        let shared = SharedDialogs::empty();
        assert!(shared.is_empty());
        assert!(shared.list().is_empty());
        assert!(!shared.has("nope"));
        assert!(shared.current().is_none());
        assert!(shared.open("nope").is_err());
        assert!(shared.select(0).is_err());
        assert!(!shared.close());
        assert!(shared.available("nope", None).iter().any(|r| r == "unknown_dialog:nope"));
        assert!(format!("{shared:?}").contains("SharedDialogs"));
    }

    #[test]
    fn hook_registries_are_module_owned_and_clean_up() {
        let shared = SharedDialogs::empty();
        assert!(shared.register_predicate_owned("m.pred", Some("mod_a")));
        assert!(shared.register_action_owned("m.act", Some("mod_a")));
        assert!(shared.register_predicate_owned("host.pred", None));
        assert_eq!(shared.predicates(), vec!["host.pred", "m.pred"]);
        assert_eq!(shared.actions(), vec!["m.act"]);
        // Re-register is idempotent; empty names are rejected.
        assert!(shared.register_predicate_owned("m.pred", Some("mod_a")));
        assert!(!shared.register_predicate_owned("  ", Some("mod_a")));
        // Dropping mod_a keeps the host-owned hook.
        let dropped = shared.drop_module("mod_a");
        assert_eq!(dropped, vec!["predicate:m.pred", "action:m.act"]);
        assert_eq!(shared.predicates(), vec!["host.pred"]);
        assert!(shared.actions().is_empty());
    }

    #[test]
    fn reload_cycle_drops_unregistered_hooks_and_rolls_back() {
        let shared = SharedDialogs::empty();
        shared.register_predicate_owned("m.kept", Some("mod_a"));
        shared.register_predicate_owned("m.gone", Some("mod_a"));
        shared.register_predicate_owned("other.pred", Some("mod_b"));
        shared.begin_module_reload("mod_a");
        // The new version re-registers one predicate only.
        assert!(shared.register_predicate_owned("m.kept", Some("mod_a")));
        assert!(shared.register_predicate_owned("m.new", Some("mod_a")));
        let dropped = shared.finish_module_reload("mod_a", true);
        assert_eq!(dropped, vec!["predicate:m.gone"]);
        assert_eq!(
            shared.predicates(),
            vec!["m.kept", "m.new", "other.pred"]
        );
        // Failed reload: what the failed attempt added is dropped, the
        // pre-reload registry stays.
        shared.begin_module_reload("mod_a");
        assert!(shared.register_predicate_owned("m.bad", Some("mod_a")));
        let dropped = shared.finish_module_reload("mod_a", false);
        assert_eq!(dropped, vec!["predicate:m.bad"]);
        assert_eq!(shared.predicates(), vec!["m.kept", "m.new", "other.pred"]);
    }

    #[test]
    fn predicate_keys_and_hook_limits() {
        assert_eq!(predicate_key("m.f", &[]), "m.f");
        assert_eq!(predicate_key("m.f", &["a", "b"]), "m.f(a,b)");
        let shared = SharedDialogs::empty();
        for i in 0..MAX_DIALOG_PREDICATES {
            assert!(shared.register_predicate_owned(&format!("m.p{i}"), None));
        }
        assert!(!shared.register_predicate_owned("m.overflow", None));
        assert_eq!(shared.predicates().len(), MAX_DIALOG_PREDICATES);
    }
}
