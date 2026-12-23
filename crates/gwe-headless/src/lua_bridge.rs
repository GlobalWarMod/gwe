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

use gwe_lua_api::{
    DrainBudget, DrainStats, GweCommand, GweEvent, LuaApi, LuaApiConfig, LuaApiError, ScriptValue,
    Vector,
};
use gwe_script::EventBatch;

/// Maximum number of host timers armed at once.
const MAX_TIMERS: usize = 512;
/// Maximum `log` commands printed to the console per tick.
const LOG_PER_TICK: usize = 2;
/// Maximum `log` commands printed to the console over the whole run.
const LOG_TOTAL: u64 = 20;

/// One host-side timer armed by `gwe.command("set_timer", ...)`.
#[derive(Clone, Debug)]
struct HostTimer {
    name: String,
    fire_tick: u64,
    interval: u64,
    repeat: bool,
}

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
    /// Events queued in the current tick.
    events_this_tick: usize,
    /// Typed events (`sim_tick`, `goal_reached`) of the current tick.
    pending_events: Vec<GweEvent>,
    /// Timer names due in the current tick.
    pending_timers: Vec<String>,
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
}

impl LuaBridge {
    /// Opens the Lua API on `root` and loads `module` from
    /// `scripts/<module>/main.lua`.
    pub fn open(
        root: &str,
        module: &str,
        event_budget: usize,
        tick_interval: u64,
        hz: u32,
    ) -> Result<Self, String> {
        let api = LuaApi::open(root, LuaApiConfig::new())
            .map_err(|e| format!("lua api root '{root}': {e}"))?;
        let vfs_path = format!("scripts/{module}/main.lua");
        api.load_module_vfs(module, &vfs_path)
            .map_err(|e| format!("lua module '{module}' ({vfs_path}): {e}"))?;
        let command_budget = event_budget.max(1);
        Ok(Self {
            api,
            module: module.to_owned(),
            event_budget,
            tick_interval,
            command_budget,
            hz: hz.max(1),
            current_tick: 0,
            budget_left: 0,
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
        })
    }

    /// Starts one Lua tick: resets the per-tick buffers, updates `gwe.tick()`
    /// and queues `sim_tick` when the tick interval is due.
    pub fn begin_tick(&mut self, tick: u64) {
        self.api.set_tick(tick);
        self.current_tick = tick;
        self.pending_events.clear();
        self.pending_timers.clear();
        self.budget_left = self.event_budget;
        self.events_this_tick = 0;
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
        let mut i = 0usize;
        while i < self.timers.len() {
            if self.timers[i].fire_tick > tick {
                i += 1;
                continue;
            }
            if self.budget_left == 0 {
                break;
            }
            let name = self.timers[i].name.clone();
            let interval = self.timers[i].interval.max(1);
            let repeat = self.timers[i].repeat;
            self.pending_timers.push(name);
            self.budget_left -= 1;
            self.events_this_tick += 1;
            self.timer_events += 1;
            if repeat {
                self.timers[i].fire_tick = tick.saturating_add(interval);
                i += 1;
            } else {
                self.timers.remove(i);
            }
        }
    }

    /// Queues a `goal_reached` event when the per-tick budget allows it
    /// (excess events are dropped and counted in [`Self::events_throttled`]).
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
        if !delay_secs.is_finite() || delay_secs < 0.0 {
            return false;
        }
        if self.timers.len() >= MAX_TIMERS {
            self.timers_rejected += 1;
            return false;
        }
        let delay_ticks = ((delay_secs * self.hz as f64).ceil() as u64).max(1);
        self.timers.push(HostTimer {
            name: name.to_owned(),
            fire_tick: tick.saturating_add(delay_ticks),
            interval: delay_ticks,
            repeat,
        });
        self.timers_armed += 1;
        true
    }

    /// Number of timers currently armed.
    pub fn pending_timers(&self) -> usize {
        self.timers.len()
    }

    /// Emits the queued events and drains the VM within the per-tick event
    /// budget; returns the commands Lua issued.
    pub fn flush_and_dispatch(&mut self) -> Vec<GweCommand> {
        let _z = gwe_profiler::zone!("lua_api/step");
        if self.events_this_tick == 0 {
            // Nothing was emitted; still collect anything queued earlier.
            return self.api.take_commands();
        }
        if !self.pending_events.is_empty() {
            let events = std::mem::take(&mut self.pending_events);
            match self.api.emit_batch(events) {
                Ok(count) => self.events_emitted += count as u64,
                Err(_) => self.errors += 1,
            }
        }
        if !self.pending_timers.is_empty() {
            let names = std::mem::take(&mut self.pending_timers);
            self.events_emitted += names.len() as u64;
            if self.emit_timer_batch(&names).is_err() {
                self.errors += 1;
            }
        }
        let budget = DrainBudget::UNLIMITED.with_max_events(self.event_budget.max(1));
        match self.api.dispatch(budget) {
            Ok(stats) => {
                self.dispatches += 1;
                self.accumulate_drain(&stats);
            }
            Err(_) => self.errors += 1,
        }
        self.api.take_commands()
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

    /// Evaluates a Lua chunk in the module VM (diagnostics/tests).
    pub fn eval(&self, source: &str) -> Result<ScriptValue, LuaApiError> {
        self.api.eval(source)
    }
}
