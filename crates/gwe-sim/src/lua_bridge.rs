//! Host side of the mod scripting layer (`gwe-lua-api`) inside the unified
//! world tick (wave 6, task 2).
//!
//! Responsibilities:
//!
//! * opens one [`LuaApi`] on the asset root and loads the mod module from the
//!   VFS (`scripts/<module>/main.lua`);
//! * per tick queues world → Lua events within the per-tick event budget:
//!   `sim_tick` (every `tick_interval` ticks), host timer events (`timer`) and
//!   `goal_reached` events coming from the simulation;
//! * dispatches the events with a [`DrainBudget`] and collects the commands
//!   Lua issued via `gwe.command(...)`;
//! * owns the host-side timer table for `gwe.command("set_timer", ...)`
//!   (`gwe-lua-api` only parses the command; firing timers is a host duty):
//!   a due timer emits a custom `timer` event whose `text` is the timer name,
//!   `int` is the firing tick and `repeat = true` re-arms it every delay.
//!
//! # Queue classes (plan 80A contract)
//!
//! Every world -> Lua queue of this bridge belongs to one delivery class; the
//! class fixes what happens when the queue is full and what a snapshot has to
//! restore (plan 80 §7, table in [`gwe_script::host`]). This is the current
//! mapping; plan 80A only records it (no delivery change) and marks the
//! violations the later waves have to remove.
//!
//! | class | when full | restore |
//! |---|---|---|
//! | mandatory fact | reserve space before the action, refuse the command without room | recorded result / transition id, de-duplicated |
//! | last value wins | coalesce by key + generation, count the replacements | snapshot of the current value |
//! | control front | check the context, keep releases, drop only pending actions of the old context | resync the physical state |
//! | frame effect | bounded age, evict by significance | never replay an old sound/effect |
//! | service | own reserve, guaranteed exit without waiting on the same thread | check token and revision |
//!
//! Current mapping (80A, behaviour unchanged):
//!
//! * Death and scheme facts use a separate bounded FIFO in WorldSim.
//!   The outstanding tail is saved by name and generation. Only ephemeral
//!   notifications compete for the regular named-event budget.
//! * Timers are service callbacks ordered by deadline then creation sequence.
//!   A late repeat fires once and resumes at its original phase. The VM is
//!   reopened on restore, so timer callbacks do not survive a world switch.
//! * `log` (the `log` command) — frame-effect diagnostics, silently
//!   rate-limited by `LOG_PER_TICK` / `LOG_TOTAL`.

use gwe_lua_api::{
    DrainBudget, DrainStats, EventValue, GweCommand, GweEvent, LuaApi, LuaApiConfig, LuaApiError,
    ScriptScalar, ScriptValue, Vector, XrayCompat,
};
use gwe_script::EventBatch;

use crate::script_store::SharedScriptStore;

/// Maximum number of host timers armed at once.
const MAX_TIMERS: usize = 512;
/// Maximum `log` commands printed to the console per tick.
const LOG_PER_TICK: usize = 2;
/// Maximum `log` commands printed to the console over the whole run.
const LOG_TOTAL: u64 = 20;

/// One host-side timer armed by `gwe.command("set_timer", ...)`.
#[derive(Clone, Debug)]
struct HostTimer {
    owner: Option<std::sync::Weak<()>>,
    name: String,
    created: u64,
    fire_tick: u64,
    interval: u64,
    repeat: bool,
}

/// World -> Lua named gameplay events (wave 18C) delivered through
/// `gwe.events.on(name, fn)` ([`LuaApi::emit_named`]).
///
/// | variant | Lua event | payload fields |
/// |---|---|---|
/// | [`SimNamedEvent::Hit`] | `hit` | `attacker`, `victim`, `damage` |
/// | [`SimNamedEvent::ActorDamaged`] | `actor_damaged` | `entity`, `attacker`, `damage`, `hp` |
/// | [`SimNamedEvent::Death`] | `death` | `entity`, `killer` |
/// | [`SimNamedEvent::Hear`] | `hear` | `source`, `radius`, `x`, `y`, `z` |
/// | [`SimNamedEvent::SquadAlert`] | `squad_alert` | `squad`, `members`, `x`, `y`, `z` |
/// | [`SimNamedEvent::TradeStarted`] | `trade_started` | `trader`, `actor` |
/// | [`SimNamedEvent::SchemeSwitched`] | `scheme_switched` | `entity`, `scheme`, `section` |
///
/// Every queued named event is charged to the shared per-tick event budget
/// (`--lua-events`) by [`LuaBridge::queue_named`] and delivered in one batch
/// per tick.
#[derive(Clone, Debug, PartialEq)]
pub enum SimNamedEvent {
    /// A shot landed: attacker / victim agent indices and the damage dealt.
    Hit {
        /// Attacker agent index.
        attacker: u32,
        /// Victim agent index.
        victim: u32,
        /// Damage applied.
        damage: f32,
    },
    /// Legacy event shape. An NPC hit no longer emits actor damage.
    ActorDamaged {
        /// Damaged entity (agent index).
        entity: u32,
        /// Attacker agent index.
        attacker: u32,
        /// Damage applied.
        damage: f32,
        /// Health left after the hit.
        hp: f32,
    },
    /// An agent died.
    Death {
        /// Dead agent index.
        entity: u32,
        /// Killer agent index.
        killer: u32,
    },
    /// A gunshot noise event was processed (`hear`): its source, hearing radius
    /// and position.
    Hear {
        /// Shooter agent index.
        source: u32,
        /// Hearing radius in metres.
        radius: f32,
        /// Noise position X.
        x: f32,
        /// Noise position Y.
        y: f32,
        /// Noise position Z.
        z: f32,
    },
    /// A squad member was hit/killed: the squad is alerted.
    SquadAlert {
        /// ALife squad id when the victim is bound to one, otherwise `0`.
        squad: u32,
        /// Allies alerted by this event.
        members: u32,
        /// Alert position X.
        x: f32,
        /// Alert position Y.
        y: f32,
        /// Alert position Z.
        z: f32,
    },
    /// A trade dialog started (reserved for wave 19; not fired by the headless
    /// sim yet — the variant and Lua event name exist so mods can subscribe).
    TradeStarted {
        /// Trader entity / agent index.
        trader: u32,
        /// Actor entity / agent index.
        actor: u32,
    },
    /// An agent switched its logic scheme/section (host logic layer):
    /// `entity`, `scheme` (canonical scheme name) and `section` (section name).
    SchemeSwitched {
        /// Agent / entity index.
        entity: u32,
        /// Canonical scheme family name (`walker`, `camper`, ...).
        scheme: &'static str,
        /// Target section name (`walker@patrol`, ...).
        section: String,
    },
}

impl SimNamedEvent {
    /// Number of event kinds (indices of [`SimNamedEvent::kind_index`]).
    pub const KIND_COUNT: usize = 7;

    /// Lua event name (`hit`, `actor_damaged`, `death`, `hear`, `squad_alert`,
    /// `trade_started`, `scheme_switched`).
    pub fn name(&self) -> &'static str {
        match self {
            SimNamedEvent::Hit { .. } => "hit",
            SimNamedEvent::ActorDamaged { .. } => "actor_damaged",
            SimNamedEvent::Death { .. } => "death",
            SimNamedEvent::Hear { .. } => "hear",
            SimNamedEvent::SquadAlert { .. } => "squad_alert",
            SimNamedEvent::TradeStarted { .. } => "trade_started",
            SimNamedEvent::SchemeSwitched { .. } => "scheme_switched",
        }
    }

    /// Dense counter index (`0..` [`SimNamedEvent::KIND_COUNT`]).
    pub fn kind_index(&self) -> usize {
        match self {
            SimNamedEvent::Hit { .. } => 0,
            SimNamedEvent::ActorDamaged { .. } => 1,
            SimNamedEvent::Death { .. } => 2,
            SimNamedEvent::Hear { .. } => 3,
            SimNamedEvent::SquadAlert { .. } => 4,
            SimNamedEvent::TradeStarted { .. } => 5,
            SimNamedEvent::SchemeSwitched { .. } => 6,
        }
    }

    /// Payload table fields of the event (name -> value).
    pub fn fields(&self) -> Vec<(&'static str, EventValue)> {
        let f = |v: f32| EventValue::Num(v as f64);
        let n = |v: u32| EventValue::Num(v as f64);
        match self {
            SimNamedEvent::Hit {
                attacker,
                victim,
                damage,
            } => vec![
                ("attacker", n(*attacker)),
                ("victim", n(*victim)),
                ("damage", f(*damage)),
            ],
            SimNamedEvent::ActorDamaged {
                entity,
                attacker,
                damage,
                hp,
            } => vec![
                ("entity", n(*entity)),
                ("attacker", n(*attacker)),
                ("damage", f(*damage)),
                ("hp", f(*hp)),
            ],
            SimNamedEvent::Death { entity, killer } => {
                vec![("entity", n(*entity)), ("killer", n(*killer))]
            }
            SimNamedEvent::Hear {
                source,
                radius,
                x,
                y,
                z,
            } => vec![
                ("source", n(*source)),
                ("radius", f(*radius)),
                ("x", f(*x)),
                ("y", f(*y)),
                ("z", f(*z)),
            ],
            SimNamedEvent::SquadAlert {
                squad,
                members,
                x,
                y,
                z,
            } => vec![
                ("squad", n(*squad)),
                ("members", n(*members)),
                ("x", f(*x)),
                ("y", f(*y)),
                ("z", f(*z)),
            ],
            SimNamedEvent::TradeStarted { trader, actor } => {
                vec![("trader", n(*trader)), ("actor", n(*actor))]
            }
            SimNamedEvent::SchemeSwitched {
                entity,
                scheme,
                section,
            } => vec![
                ("entity", n(*entity)),
                ("scheme", EventValue::Str((*scheme).to_owned())),
                ("section", EventValue::Str(section.clone())),
            ],
        }
    }
}

/// Appends `gwe.events._dispatch("name", { field = value, ... })` for `event`
/// as a Lua expression (`Str` values are quoted and escaped, non-finite
/// numbers become `0`).
#[cfg(test)]
fn push_lua_dispatch(out: &mut String, event: &SimNamedEvent) {
    append_dispatch(out, event, None);
}

#[derive(Clone, Copy)]
pub(crate) struct FactStamp {
    pub epoch: u64,
    pub tick: u64,
    pub seq: u32,
    pub generation: u32,
    pub live: bool,
    pub source: Option<(u32, u32)>,
}

fn append_dispatch(out: &mut String, event: &SimNamedEvent, stamp: Option<FactStamp>) {
    use std::fmt::Write;
    let _ = write!(out, "gwe.events._dispatch(\"{}\", {{", event.name());
    for (i, (key, value)) in event.fields().iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        let _ = write!(out, "{key}=");
        if let Some(meta) = stamp {
            if *key == "entity" && !meta.live || *key == "killer" &&
                matches!(event, SimNamedEvent::Death { killer: u32::MAX, .. }) {
                out.push_str("nil");
                continue;
            }
        }
        match value {
            EventValue::Num(n) => {
                if n.is_finite() {
                    let _ = write!(out, "{n}");
                } else {
                    out.push('0');
                }
            }
            EventValue::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
            EventValue::Str(s) => {
                out.push('"');
                for ch in s.chars() {
                    match ch {
                        '"' => out.push_str("\\\""),
                        '\\' => out.push_str("\\\\"),
                        '\n' => out.push_str("\\n"),
                        c => out.push(c),
                    }
                }
                out.push('"');
            }
        }
    }
    if let Some(meta) = stamp {
        let entity = match event {
            SimNamedEvent::Death { entity, .. } | SimNamedEvent::SchemeSwitched { entity, .. } => entity,
            _ => unreachable!("only world transitions have a fact stamp"),
        };
        let source = if let Some((id, generation)) = meta.source {
            let _ = write!(out, ",source_id={id},source_generation={generation}");
            "npc"
        } else if matches!(event, SimNamedEvent::Death { .. }) { "unknown" } else { "logic" };
        let _ = write!(out, ",epoch={},tick={},sequence={},entity_id={},generation={},source='{source}',event_id='{}:{}:{}:{}:{}'",
            meta.epoch, meta.tick, meta.seq, entity, meta.generation,
            meta.epoch, meta.tick, entity, meta.generation, meta.seq);
    }
    out.push_str("})");
}

/// Snapshot of the offline ALife world published to Lua (`gwe.alife.squads()`,
/// `gwe.alife.terrain_count()`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AlifeLuaView {
    /// Total squads.
    pub squads: u32,
    /// Online squads.
    pub online: u32,
    /// Offline squads.
    pub offline: u32,
    /// Online agents (members of online squads).
    pub agents_online: u32,
    /// Offline agents.
    pub agents_offline: u32,
    /// Registered smart terrains (board size).
    pub terrains: u32,
    /// Terrains from the level data.
    pub terrains_real: u32,
    /// Synthetic / bench terrains.
    pub terrains_synthetic: u32,
    /// Board terrains by purpose: trade, rest, outpost, generic.
    pub purpose_trade: u32,
    /// Rest terrains.
    pub purpose_rest: u32,
    /// Outpost terrains.
    pub purpose_outpost: u32,
    /// Generic terrains.
    pub purpose_generic: u32,
    /// Squads per derived job: `[idle, guard, patrol, sleep, trade]`.
    pub jobs: [u32; 5],
}

/// Lua prelude of `gwe.alife.*` (evaluated once when the bridge opens).
const ALIFE_PRELUDE: &str = r#"
gwe = gwe or {}
gwe.alife = gwe.alife or {}
gwe.alife._state = gwe.alife._state or {
    total = 0, online = 0, offline = 0,
    agents_online = 0, agents_offline = 0,
    terrains = 0, terrains_real = 0, terrains_synthetic = 0,
    trade = 0, rest = 0, outpost = 0, generic = 0,
    jobs = { idle = 0, guard = 0, patrol = 0, sleep = 0, trade = 0 },
}
function gwe.alife._set(s)
    gwe.alife._state = s
end
function gwe.alife.terrain_count()
    return (gwe.alife._state and gwe.alife._state.terrains) or 0
end
function gwe.alife.squads()
    local s = gwe.alife._state or {}
    local j = s.jobs or {}
    return {
        total = s.total or 0,
        online = s.online or 0,
        offline = s.offline or 0,
        agents_online = s.agents_online or 0,
        agents_offline = s.agents_offline or 0,
        terrains = s.terrains or 0,
        terrains_real = s.terrains_real or 0,
        terrains_synthetic = s.terrains_synthetic or 0,
        purposes = {
            trade = s.trade or 0,
            rest = s.rest or 0,
            outpost = s.outpost or 0,
            generic = s.generic or 0,
        },
        jobs = {
            idle = j.idle or 0,
            guard = j.guard or 0,
            patrol = j.patrol or 0,
            sleep = j.sleep or 0,
            trade = j.trade or 0,
        },
    }
end
"#;
/// Kind of a command collected from Lua.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CommandKind {
    /// `move_to`
    MoveTo,
    /// `set_goal`
    SetGoal,
    /// `log`
    Log,
    /// `set_timer`
    SetTimer,
}

/// Lua API host bridge: VM handle, per-tick event buffers, timers and stats.
pub struct LuaBridge {
    /// The Lua API facade (VM + VFS + command queue).
    pub api: LuaApi,
    /// Module name loaded from `scripts/<module>/main.lua`.
    pub module: String,
    /// Maximum number of events emitted and delivered per tick.
    pub event_budget: usize,
    /// `sim_tick` interval in simulation ticks (`0` = never).
    pub tick_interval: u64,
    /// Maximum number of Lua commands applied per tick.
    pub command_budget: usize,
    /// Simulation tick rate (for `set_timer` delays in seconds).
    hz: u32,
    /// Simulation tick of the current Lua step (`gwe.tick()`).
    current_tick: u64,
    /// Remaining event budget of the current tick.
    budget_left: usize,
    timer_reserve: usize,
    /// Events queued in the current tick.
    events_this_tick: usize,
    /// Typed events (`sim_tick`, `goal_reached`) of the current tick.
    pending_events: Vec<GweEvent>,
    /// Timer names due in the current tick.
    pending_timers: Vec<(String, Option<std::sync::Weak<()>>)>,
    /// Armed host timers in insertion order.
    timers: Vec<HostTimer>,
    /// `log` lines printed this tick.
    logs_this_tick: usize,
    /// Events queued for Lua (`events_emitted` after the flush).
    pub events_emitted: u64,
    /// `goal_reached` events seen from the simulation.
    pub goal_events: u64,
    /// `sim_tick` events queued.
    pub sim_tick_events: u64,
    /// `timer` events queued.
    pub timer_events: u64,
    /// `damage` events seen from the simulation (`--combat`; includes throttled).
    pub damage_events: u64,
    /// Events dropped because the per-tick budget ran out.
    pub events_throttled: u64,
    /// Handler invocations performed by the VM.
    pub events_delivered: u64,
    /// Events skipped by the VM (no subscriber).
    pub events_skipped: u64,
    /// Handler invocations that raised an error.
    pub events_failed: u64,
    /// Number of dispatches (ticks with at least one event).
    pub dispatches: u64,
    /// Commands collected from Lua (within budget).
    pub commands_total: u64,
    /// Commands applied to the world.
    pub commands_applied: u64,
    /// Commands rejected (invalid entity / goal / timer table full).
    pub commands_rejected: u64,
    /// Commands dropped because the per-tick command budget ran out.
    pub commands_over_budget: u64,
    /// `move_to` commands handled.
    pub commands_move_to: u64,
    /// `set_goal` commands handled.
    pub commands_set_goal: u64,
    /// `log` commands handled.
    pub commands_log: u64,
    /// `set_timer` commands handled.
    pub commands_set_timer: u64,
    /// `log` lines printed to the console.
    pub logs_printed: u64,
    /// Timers armed.
    pub timers_armed: u64,
    /// Timers rejected (table full).
    pub timers_rejected: u64,
    /// Emit/dispatch errors.
    pub errors: u64,
    /// Named gameplay events queued for the current tick (reused buffer).
    pending_named: Vec<(SimNamedEvent, Option<FactStamp>)>,
    /// Named events queued within the per-tick budget (cumulative).
    pub named_events: u64,
    /// Named-event handlers invoked (`sum` of the handler counts reported by
    /// `gwe.events._dispatch`).
    pub named_delivered: u64,
    /// Named events dropped because the per-tick event budget ran out.
    pub named_throttled: u64,
    /// Obsolete scheme targets and commands refused before switching when
    /// the world queue is full. Committed switches do not use the effect quota.
    pub scheme_events_dropped: u64,
    /// Queued named events per kind (index = [`SimNamedEvent::kind_index`]):
    /// `[hit, actor_damaged, death, hear, squad_alert, trade_started]`.
    pub named_by_kind: [u64; SimNamedEvent::KIND_COUNT],
    /// Last ALife view pushed into the VM (`None` before the first publish).
    last_alife: Option<AlifeLuaView>,
    /// Rust script store behind `gwe.script.*` / the `db.storage` mirror
    /// (plan 50 §3.5, hybrid C+D); attached to the Lua API at open.
    pub script_store: SharedScriptStore,
}

impl LuaBridge {
    pub(crate) fn encode_progress(&self) -> Result<Vec<u8>, String> {
        let mut out = gwe_save::Writer::new();
        let mut part = gwe_save::Writer::new();
        self.api.actor().encode_state(&mut part);
        out.bytes(part.as_slice());
        part.clear();
        self.api.inventory().encode_state(&mut part)?;
        out.bytes(part.as_slice());
        part.clear();
        self.api.dialogs().encode_state(&mut part);
        out.bytes(part.as_slice());
        if self.module == "gwe_campaign" {
            let save = self.api.save();
            let collection = save.collect_save_sections_strict().map_err(|e| e.to_string())?;
            if collection.section.hooks.is_empty() { return Err("missing campaign save hook".into()); }
            out.bytes(&collection.section.encode(&save.limits()).map_err(|e| e.to_string())?);
        }
        Ok(out.into_vec())
    }

    fn restore_progress(api: &LuaApi, bytes: &[u8], campaign: bool) -> Result<Option<gwe_save::lua::LuaSection>, String> {
        let mut data = gwe_save::Reader::new(bytes);
        for kind in ["Actor", "Inventory", "Dialogs"] {
            let part = data.bytes().map_err(|e| format!("Lua {kind}: {e}"))?;
            let mut reader = gwe_save::Reader::new(part);
            match kind {
                "Actor" if part.len() <= 24 => return Err("Lua Actor: missing v2 conditions".into()),
                "Actor" => api.actor().decode_state(&mut reader)?,
                "Inventory" => api.inventory().decode_state(&mut reader)?,
                _ => api.dialogs().decode_version(&mut reader, Some(2))?,
            }
            if !reader.is_empty() { return Err(format!("Lua {kind}: trailing bytes")); }
        }
        let section = if campaign {
            let blob = data.bytes().map_err(|e| format!("campaign: {e}"))?;
            Some(gwe_save::lua::LuaSection::decode(blob, &api.save().limits()).map_err(|e| e.to_string())?)
        } else { None };
        if !data.is_empty() { return Err("Lua progress: trailing bytes".into()); }
        Ok(section)
    }

    fn apply_campaign_hooks(api: &LuaApi, section: &gwe_save::lua::LuaSection) -> Result<(), String> {
        let report = api.save().invoke_load_hooks_strict(section).map_err(|e| e.to_string())?;
        if !report.missing_blocks.is_empty() || !report.unconsumed.is_empty() {
            return Err("campaign hook mismatch".into());
        }
        // Decode in strict mode. Resolve task INI data only on the disposable VM.
        api.eval("gwe_campaign.apply_loaded()").map_err(|e| e.to_string())?;
        Ok(())
    }

    // Only for disposable staged worlds. On any failure discard the staged world.
    pub(crate) fn apply_staged_campaign(&self, bytes: &[u8]) -> Result<(), String> {
        let section = Self::restore_progress(&self.api, bytes, true)?
            .ok_or("campaign progress missing")?;
        Self::apply_campaign_hooks(&self.api, &section)
    }

    /// Opens the Lua API on `root` and loads `module` from
    /// `scripts/<module>/main.lua`.
    pub fn open(
        root: &str,
        module: &str,
        event_budget: usize,
        tick_interval: u64,
        hz: u32,
    ) -> Result<Self, String> {
        Self::open_restored(root, module, event_budget, tick_interval, hz, None, None, "")
    }

    /// The module runs in a private VM. Its initialization can inspect the
    /// loaded progress, but startup defaults must not overwrite earned rewards.
    pub(crate) fn open_restored(
        root: &str,
        module: &str,
        event_budget: usize,
        tick_interval: u64,
        hz: u32,
        progress: Option<&[u8]>,
        legacy_store: Option<&[u8]>,
        level: &str,
    ) -> Result<Self, String> {
        let script_store = SharedScriptStore::new();
        let campaign = module == "gwe_campaign";
        let compat = if campaign {
            XrayCompat::enabled().with_preload(["utils", "db"]).with_actor_id(0)
        } else {
            XrayCompat { shim: true, ..XrayCompat::default() }
        };
        let mut config = LuaApiConfig::new().with_xray_compat(compat)
            .with_script_store(script_store.as_host());
        if campaign { config = config.with_level_name(level); }
        let api = LuaApi::open(root, config)
            .map_err(|e| format!("lua api root '{root}': {e}"))?;
        api.eval(ALIFE_PRELUDE)
            .map_err(|e| format!("lua alife prelude: {e}"))?;
        let restore = || {
            if let Some(data) = progress {
                return Self::restore_progress(&api, data, campaign);
            } else if let Some(data) = legacy_store {
                let legacy = SharedScriptStore::new();
                legacy.restore(data)?;
                let fields = ["health", "power", "radiation", "bleeding", "satiety", "psy_health"];
                let values = fields.map(|key| match legacy.get_field(0, key) {
                    Some(gwe_lua_api::ScriptScalar::Float(value)) => Some(value),
                    Some(gwe_lua_api::ScriptScalar::Int(value)) => Some(value as f64),
                    _ => None,
                });
                api.actor().migrate_conditions(values)?;
            }
            Ok(None)
        };
        let section = restore()?;
        if campaign {
            let trace = std::env::var_os("GWE_CAMPAIGN_TRACE").is_some();
            for name in ["axr_main", "modules", "bind_stalker", "task_manager", "gw_tasks", "task_objects", "task_functor", "xr_logic", "xr_effects", "dialog_manager"] {
                if trace { eprintln!("campaign: request {name} on {level}"); }
                api.load_script_namespace(name).map_err(|e| format!("{name}: {e}"))?;
                if trace { eprintln!("campaign: loaded {name} on {level}"); }
            }
            let errors = api.script_errors().map_err(|e| e.to_string())?;
            if !errors.is_empty() { return Err(errors.join("\n")); }
            api.eval(&format!("__campaign_tick_ms = {}", 1000.0 * tick_interval.max(1) as f64 / hz.max(1) as f64)).map_err(|e| e.to_string())?;
            api.host().load_module(module, include_str!("campaign.lua")).map_err(|e| e.to_string())?;
            if let Some(section) = section {
                Self::apply_campaign_hooks(&api, &section)?;
            }
        } else {
            let vfs_path = format!("scripts/{module}/main.lua");
            api.load_module_vfs(module, &vfs_path)
                .map_err(|e| format!("lua module '{module}' ({vfs_path}): {e}"))?;
            restore()?;
        }
        let command_budget = event_budget.max(1);
        Ok(Self {
            api,
            script_store,
            module: module.to_owned(),
            event_budget,
            tick_interval,
            command_budget,
            hz: hz.max(1),
            current_tick: 0,
            budget_left: 0,
            timer_reserve: 0,
            events_this_tick: 0,
            pending_events: Vec::new(),
            pending_timers: Vec::new(),
            timers: Vec::new(),
            logs_this_tick: 0,
            events_emitted: 0,
            goal_events: 0,
            sim_tick_events: 0,
            timer_events: 0,
            damage_events: 0,
            events_throttled: 0,
            events_delivered: 0,
            events_skipped: 0,
            events_failed: 0,
            dispatches: 0,
            commands_total: 0,
            commands_applied: 0,
            commands_rejected: 0,
            commands_over_budget: 0,
            commands_move_to: 0,
            commands_set_goal: 0,
            commands_log: 0,
            commands_set_timer: 0,
            logs_printed: 0,
            timers_armed: 0,
            timers_rejected: 0,
            errors: 0,
            pending_named: Vec::new(),
            named_events: 0,
            named_delivered: 0,
            named_throttled: 0,
            scheme_events_dropped: 0,
            named_by_kind: [0; SimNamedEvent::KIND_COUNT],
            last_alife: None,
        })
    }

    /// Resets the shared per-tick event budget. Called once at the very start
    /// of [`crate::sim::WorldSim::tick`] — before the combat/logic phases queue
    /// named events — so every event of the tick (typed, named and
    /// `scheme_switched`) is charged to the same `--lua-events` budget.
    pub(crate) fn start_world_tick(&mut self, tick: u64) {
        self.reset_event_budget();
        self.reserve_timers(tick);
    }

    fn reserve_timers(&mut self, tick: u64) {
        if self.timers.is_empty() || self.timer_reserve != 0 || self.budget_left == 0 {
            return;
        }
        // At budget one alternate with normal notifications, including sim_tick.
        let quota = if self.event_budget == 1 { (tick & 1) as usize }
            else { self.event_budget.div_ceil(4) };
        let due = self.timers.iter().filter(|t| t.fire_tick <= tick &&
            t.owner.as_ref().is_none_or(|o| o.strong_count() > 0));
        self.timer_reserve = due.take(quota.min(self.budget_left)).count();
        self.budget_left -= self.timer_reserve;
    }

    pub fn reset_event_budget(&mut self) {
        self.budget_left = self.event_budget;
        self.timer_reserve = 0;
        self.events_this_tick = 0;
    }

    /// Starts one Lua tick: resets the per-tick buffers, updates `gwe.tick()`
    /// and queues `sim_tick` when the tick interval is due. The event budget
    /// is *not* reset here (see [`Self::reset_event_budget`]); `sim_tick`
    /// consumes one unit of the remaining budget.
    pub fn begin_tick(&mut self, tick: u64) {
        self.reserve_timers(tick);
        self.api.set_tick(tick);
        self.current_tick = tick;
        self.pending_events.clear();
        self.pending_timers.clear();
        self.logs_this_tick = 0;
        if self.tick_interval > 0 && tick % self.tick_interval == 0 && self.budget_left > 0 {
            self.budget_left -= 1;
            self.events_this_tick += 1;
            self.sim_tick_events += 1;
            self.pending_events.push(GweEvent::SimTick { tick });
        }
    }

    /// Queues `timer` events for every armed timer that is due at `tick`
    /// (within the remaining event budget; due timers that do not fit are
    /// retried on the next tick).
    pub fn queue_timers(&mut self, tick: u64) {
        self.budget_left += std::mem::take(&mut self.timer_reserve);
        if self.timers.is_empty() {
            return;
        }
        self.timers.sort_unstable_by_key(|t| (t.fire_tick, t.created));
        self.timers.retain_mut(|timer| {
            if timer.owner.as_ref().is_some_and(|o| o.strong_count() == 0) {
                return false;
            }
            if timer.fire_tick > tick || self.budget_left == 0 {
                return true;
            }
            self.pending_timers.push((timer.name.clone(), timer.owner.clone()));
            self.budget_left -= 1;
            self.events_this_tick += 1;
            self.timer_events += 1;
            if timer.repeat {
                let interval = timer.interval.max(1);
                let until_next = interval - (tick - timer.fire_tick) % interval;
                timer.fire_tick = tick.saturating_add(until_next);
            }
            timer.repeat
        });
    }

    pub fn queue_goal_reached(&mut self, entity: u64, goal: &str, pos: [f32; 3]) {
        self.goal_events += 1;
        if self.budget_left == 0 {
            self.events_throttled += 1;
            return;
        }
        self.budget_left -= 1;
        self.events_this_tick += 1;
        self.pending_events.push(GweEvent::GoalReached {
            entity,
            goal: goal.to_owned(),
            pos: Vector::new(pos[0], pos[1], pos[2]),
        });
    }

    /// Queues a `damage` event when the per-tick budget allows it (excess events
    /// are dropped and counted in [`Self::events_throttled`]).
    pub fn queue_damage(&mut self, entity: u64, amount: f64) {
        self.damage_events += 1;
        if self.budget_left == 0 {
            self.events_throttled += 1;
            return;
        }
        self.budget_left -= 1;
        self.events_this_tick += 1;
        self.pending_events.push(GweEvent::Damage { entity, amount });
    }

    /// Arms a host timer (`gwe.command("set_timer", name, delay, repeat)`).
    /// The delay is in seconds and converted to simulation ticks.
    pub fn arm_timer(&mut self, name: &str, delay_secs: f64, repeat: bool, tick: u64) -> bool {
        self.arm_scoped_timer(name, delay_secs, repeat, tick, None)
    }

    pub(crate) fn arm_scoped_timer(
        &mut self,
        name: &str,
        delay_secs: f64,
        repeat: bool,
        tick: u64,
        owner: Option<std::sync::Weak<()>>,
    ) -> bool {
        if !delay_secs.is_finite() || delay_secs < 0.0 {
            return false;
        }
        if self.timers.len() >= MAX_TIMERS {
            self.timers_rejected += 1;
            return false;
        }
        let delay_ticks = ((delay_secs * self.hz as f64).ceil() as u64).max(1);
        self.timers.push(HostTimer {
            owner,
            name: name.to_owned(),
            created: self.timers_armed,
            fire_tick: tick.saturating_add(delay_ticks),
            interval: delay_ticks,
            repeat,
        });
        self.timers_armed += 1;
        true
    }

    /// Number of timers currently armed.
    pub fn pending_timers(&self) -> usize {
        self.timers.iter().filter(|t| t.owner.as_ref().is_none_or(|o| o.strong_count() > 0)).count()
    }

    /// Queues one named gameplay event (wave 18C) when the per-tick event
    /// budget allows it; excess events are dropped and counted in
    /// [`Self::named_throttled`] / [`Self::events_throttled`].
    pub fn queue_named(&mut self, event: SimNamedEvent) {
        if self.budget_left == 0 {
            self.named_throttled += 1;
            self.events_throttled += 1;
            return;
        }
        self.budget_left -= 1;
        self.events_this_tick += 1;
        self.named_events += 1;
        let kind = event.kind_index();
        self.named_by_kind[kind] += 1;
        self.pending_named.push((event, None));
    }

    pub(crate) fn queue_fact(&mut self, event: SimNamedEvent, meta: FactStamp) {
        self.named_events += 1;
        self.named_by_kind[event.kind_index()] += 1;
        self.pending_named.push((event, Some(meta)));
    }

    /// Publishes the offline ALife snapshot to Lua (`gwe.alife.squads()`,
    /// `gwe.alife.terrain_count()`). Evaluates a small Lua chunk only when the
    /// view changed; returns `true` when the VM was updated.
    pub fn publish_alife(&mut self, view: &AlifeLuaView) -> bool {
        if self.last_alife.as_ref() == Some(view) {
            return false;
        }
        let view = *view;
        let jobs = view.jobs;
        let source = format!(
            "gwe.alife._set({{total={}, online={}, offline={}, agents_online={}, \
             agents_offline={}, terrains={}, terrains_real={}, terrains_synthetic={}, \
             trade={}, rest={}, outpost={}, generic={}, jobs={{idle={}, guard={}, \
             patrol={}, sleep={}, trade={}}}}})",
            view.squads,
            view.online,
            view.offline,
            view.agents_online,
            view.agents_offline,
            view.terrains,
            view.terrains_real,
            view.terrains_synthetic,
            view.purpose_trade,
            view.purpose_rest,
            view.purpose_outpost,
            view.purpose_generic,
            jobs[0],
            jobs[1],
            jobs[2],
            jobs[3],
            jobs[4],
        );
        match self.api.eval(&source) {
            Ok(_) => {
                self.last_alife = Some(view);
                true
            }
            Err(_) => {
                self.errors += 1;
                false
            }
        }
    }

    /// Emits the queued events and drains the VM within the per-tick event
    /// budget; returns the commands Lua issued.
    pub fn flush_and_dispatch(&mut self) -> Vec<GweCommand> {
        self.flush_scoped().into_iter().map(|(command, _)| command).collect()
    }

    pub(crate) fn flush_scoped(&mut self) -> Vec<(GweCommand, Option<std::sync::Weak<()>>)> {
        let _z = gwe_profiler::zone!("lua_api/step");
        if self.events_this_tick == 0 && self.pending_named.is_empty() {
            // Nothing was emitted; still collect anything queued earlier.
            return self.api.take_scoped_commands();
        }
        if !self.pending_events.is_empty() {
            let events = std::mem::take(&mut self.pending_events);
            match self.api.emit_batch(events) {
                Ok(count) => self.events_emitted += count as u64,
                Err(_) => self.errors += 1,
            }
        }
        if !self.pending_timers.is_empty() {
            let names: Vec<_> = self.pending_timers.drain(..)
                .filter(|(_, owner)| owner.as_ref().is_none_or(|o| o.strong_count() > 0))
                .map(|(name, _)| name)
                .collect();
            self.events_emitted += names.len() as u64;
            if self.emit_timer_batch(&names).is_err() {
                self.errors += 1;
            }
        }
        if !self.pending_named.is_empty() {
            // Batch named events in FIFO order and sum the handler counts.
            let events = std::mem::take(&mut self.pending_named);
            // Bound bytecode size even if a large battle generates thousands
            // of mandatory facts. Handlers enqueue commands for one later drain.
            let mut source = String::with_capacity(32 + events.len().min(128) * 128);
            for chunk in events.chunks(128) {
                source.clear();
                source.push_str("local __n = 0\n");
                for (event, stamp) in chunk {
                    source.push_str("__n = __n + ");
                    append_dispatch(&mut source, event, *stamp);
                    source.push('\n');
                }
                source.push_str("return __n\n");
                match self.api.eval(&source) {
                    Ok(value) => self.named_delivered += value.as_i64().unwrap_or(0).max(0) as u64,
                    Err(_) => self.errors += 1,
                }
            }
            self.pending_named = events;
            self.pending_named.clear();
        }
        let budget = DrainBudget::UNLIMITED.with_max_events(self.event_budget.max(1));
        match self.api.dispatch(budget) {
            Ok(stats) => {
                self.dispatches += 1;
                self.accumulate_drain(&stats);
            }
            Err(_) => self.errors += 1,
        }
        self.api.take_scoped_commands()
    }

    fn accumulate_drain(&mut self, stats: &DrainStats) {
        self.events_delivered += stats.deliveries;
        self.events_skipped += stats.skipped;
        self.events_failed += stats.failed;
    }

    fn emit_timer_batch(&self, names: &[String]) -> Result<(), LuaApiError> {
        let mut batch = EventBatch::with_capacity(names.len());
        let timer_sym = batch.symbols.intern("timer");
        let tick = self.current_tick as i64;
        for name in names {
            let text = batch.symbols.intern(name);
            batch.push_named(timer_sym, 0, tick, 0.0, text);
        }
        self.api
            .host()
            .emit(batch)
            .map_err(LuaApiError::Script)
    }

    /// Records one handled command.
    pub fn record_command(&mut self, kind: CommandKind, applied: bool) {
        self.commands_total += 1;
        if applied {
            self.commands_applied += 1;
        } else {
            self.commands_rejected += 1;
        }
        match kind {
            CommandKind::MoveTo => self.commands_move_to += 1,
            CommandKind::SetGoal => self.commands_set_goal += 1,
            CommandKind::Log => self.commands_log += 1,
            CommandKind::SetTimer => self.commands_set_timer += 1,
        }
    }

    /// Records commands dropped because the per-tick command budget ran out.
    pub fn record_over_budget(&mut self, count: u64) {
        if count == 0 {
            return;
        }
        self.commands_over_budget += count;
        self.commands_total += count;
    }

    /// Rate-limited console output of a `log` command (at most
    /// [`LOG_PER_TICK`] per tick and [`LOG_TOTAL`] per run).
    pub fn print_log(&mut self, message: &str) {
        if self.logs_this_tick >= LOG_PER_TICK || self.logs_printed >= LOG_TOTAL {
            return;
        }
        self.logs_this_tick += 1;
        self.logs_printed += 1;
        eprintln!("gwe-lua: {message}");
    }

    /// Sets a mirror field in the script store and pushes it into the Lua
    /// record (`db.storage[id].<key>`, or `db.actor.<key>` for actor vitals).
    /// `None` clears the field. Returns `false` for a key outside the mirror
    /// white list.
    pub fn script_field_set(
        &mut self,
        id: u32,
        key: &str,
        value: Option<ScriptScalar>,
    ) -> bool {
        let accepted = self.script_store.set_field(id, key, value.clone());
        if accepted && self.api.script_store_push(id, key, value.as_ref()).is_err() {
            self.errors += 1;
        }
        accepted
    }

    /// Releases a script record (`net_destroy` / `db.del_obj`): the Rust
    /// record and its Lua `db.storage[id]` entry are both dropped.
    pub fn script_release(&mut self, id: u32) -> bool {
        let released = self.script_store.lock().release(id);
        if self.api.script_store_drop(id).is_err() {
            self.errors += 1;
        }
        released
    }

    pub(crate) fn retire_agent(&mut self, slot: u32) {
        use SimNamedEvent::*;
        let id = u64::from(slot);
        self.script_remove_entity(id);
        let rejected = self.api.retire_entity(id) as u64;
        self.commands_rejected += rejected;
        self.commands_total += rejected;
        self.pending_named.retain(|(event, _)| match *event {
            Hit { attacker, victim, .. } => attacker != slot && victim != slot,
            ActorDamaged { entity, attacker, .. } => entity != slot && attacker != slot,
            Death { entity, killer } => entity != slot && killer != slot,
            Hear { source, .. } => source != slot,
            SquadAlert { .. } => true,
            TradeStarted { trader, actor } => trader != slot && actor != slot,
            SchemeSwitched { entity, .. } => entity != slot,
        });
        self.pending_events.retain(|event| !matches!(event,
            GweEvent::GoalReached { entity, .. } | GweEvent::Damage { entity, .. } if *entity == id
        ));
    }

    /// Releases the script record bound to an ECS entity (entity despawn) and
    /// drops its Lua entry; returns the removed object id.
    pub fn script_remove_entity(&mut self, entity: u64) -> Option<u32> {
        let id = self
            .script_store
            .lock()
            .remove_entity(gwe_core::EntityId::new(entity))?;
        if self.api.script_store_drop(id).is_err() {
            self.errors += 1;
        }
        Some(id)
    }

    /// Reconciles the Rust store with the Lua `db.storage` map (`db.storage[id] = nil`
    /// on an existing key bypasses `__newindex` in LuaJIT): records whose Lua
    /// entry disappeared are released. Returns how many were released.
    pub fn sync_script_store(&mut self) -> usize {
        match self.api.script_store_sync() {
            Ok(released) => released,
            Err(_) => {
                self.errors += 1;
                0
            }
        }
    }
    /// Evaluates a Lua chunk in the module VM (diagnostics/tests).
    pub fn eval(&self, source: &str) -> Result<ScriptValue, LuaApiError> {
        self.api.eval(source)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn named_event_names_and_kinds_are_stable() {
        let events = [
            (SimNamedEvent::Hit { attacker: 1, victim: 2, damage: 13.5 }, "hit", 0),
            (
                SimNamedEvent::ActorDamaged { entity: 0, attacker: 1, damage: 13.5, hp: 40.0 },
                "actor_damaged",
                1,
            ),
            (SimNamedEvent::Death { entity: 2, killer: 1 }, "death", 2),
            (
                SimNamedEvent::Hear { source: 1, radius: 60.0, x: 1.0, y: 2.0, z: 3.0 },
                "hear",
                3,
            ),
            (
                SimNamedEvent::SquadAlert { squad: 7, members: 3, x: 1.0, y: 2.0, z: 3.0 },
                "squad_alert",
                4,
            ),
            (SimNamedEvent::TradeStarted { trader: 5, actor: 0 }, "trade_started", 5),
            (
                SimNamedEvent::SchemeSwitched {
                    entity: 3,
                    scheme: "walker",
                    section: "walker@patrol".to_owned(),
                },
                "scheme_switched",
                6,
            ),
        ];
        for (event, name, kind) in events {
            assert_eq!(event.name(), name);
            assert_eq!(event.kind_index(), kind);
            assert!(kind < SimNamedEvent::KIND_COUNT);
            assert!(!event.fields().is_empty());
        }
    }

    #[test]
    fn lua_dispatch_source_is_valid_lua() {
        let mut out = String::new();
        push_lua_dispatch(
            &mut out,
            &SimNamedEvent::Hit { attacker: 1, victim: 2, damage: 12.5 },
        );
        assert_eq!(
            out,
            "gwe.events._dispatch(\"hit\", {attacker=1,victim=2,damage=12.5})"
        );
        let mut out = String::new();
        push_lua_dispatch(
            &mut out,
            &SimNamedEvent::SquadAlert { squad: 0, members: 4, x: 1.0, y: -2.5, z: 0.0 },
        );
        assert_eq!(
            out,
            "gwe.events._dispatch(\"squad_alert\", {squad=0,members=4,x=1,y=-2.5,z=0})"
        );
        // Non-finite numbers never reach the Lua chunk.
        let mut out = String::new();
        push_lua_dispatch(
            &mut out,
            &SimNamedEvent::Hit { attacker: 1, victim: 2, damage: f32::NAN },
        );
        assert!(out.ends_with("damage=0})"), "{out}");
    }
}
