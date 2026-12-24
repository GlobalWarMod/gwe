//! X-Ray-style NPC logic layer (wave 18A): schemes, selectors and the switch rules
//! of logic sections.
//!
//! X-Ray drives NPC behaviour from `.ltx` logic sections (`walker@path`, `camper@...`,
//! `logic@...`) with `xr_logic.switch_to_section`: every section carries event fields
//! (`on_actor_dist_le`, `on_actor_dist_ge`, `on_timer`, `on_hit`, `on_actor_damaged`,
//! `on_info`, `on_signal`, ...) which select the next section when their condition
//! holds. This module implements that model natively:
//!
//! * [`Scheme`] — the scheme families (`walker`, `camper`, `patrol`, `sleeper`,
//!   `combat`, `meet`, `follow`, `mob_home`);
//! * [`SchemeParams`] — parsed section parameters (`path_walk`, `path_look`, `use_camp`,
//!   `meet_distance`, `combat_range`, `radius`, `sniper_mode`, ...);
//! * [`Selector`] — the evaluator set (`DistanceLe/Ge`, `HpPctBelow`, `DamagedRecent`,
//!   `HeardRecent`, `EnemySeen`, `TimerElapsed`, `Always`) evaluated on a
//!   [`SelectorInput`] snapshot of the agent;
//! * [`LogicDb`] — the section registry with the switch rules; built from the built-in
//!   default table ([`LogicDb::builtin`]), from LTX text ([`LogicDb::parse_ltx`]) or from
//!   a [`gwe_configs::ConfigDb`] ([`LogicDb::from_config`]);
//! * [`SchemeRuntime`] — the per-agent state (active scheme/section, activation tick,
//!   switch counter, camper anchor, home point, patrol cursor).
//!
//! The layer is pure data + `O(rules)` evaluation: no ECS, no Lua, no heap
//! allocation on the evaluation path. The simulation phase (`gwe-headless`) feeds it a
//! [`SelectorInput`] and applies the returned section.

use std::collections::HashMap;

/// Number of ticks a damage event counts as "recent" (`DamagedRecent`).
pub const DAMAGE_RECENT_TICKS: u64 = 90;
/// Number of ticks a heard stimulus counts as "recent" (`HeardRecent`).
pub const HEARD_RECENT_TICKS: u64 = 120;

/// Sentinel tick meaning "never happened".
pub const NEVER_TICK: u64 = u64::MAX;

/// Logic scheme family of an NPC section (X-Ray `xr_logic` scheme families).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum Scheme {
    /// `walker` — walk a route / to a point.
    Walker = 0,
    /// `camper` — camp and guard a small area (also covers X-Ray `animpoint`).
    Camper = 1,
    /// `patrol` — walk a patrol route in formation.
    Patrol = 2,
    /// `sleeper` — sleep / rest in place until woken.
    Sleeper = 3,
    /// `combat` — combat scheme (uses the combat domain when enabled).
    Combat = 4,
    /// `meet` — hold a meeting point for the actor.
    Meet = 5,
    /// `follow` — follow a leader.
    Follow = 6,
    /// `mob_home` — stay inside a home area.
    MobHome = 7,
}

/// Number of [`Scheme`] variants.
pub const SCHEME_COUNT: usize = 8;

impl Scheme {
    /// All schemes in numeric order.
    pub const ALL: [Scheme; SCHEME_COUNT] = [
        Scheme::Walker,
        Scheme::Camper,
        Scheme::Patrol,
        Scheme::Sleeper,
        Scheme::Combat,
        Scheme::Meet,
        Scheme::Follow,
        Scheme::MobHome,
    ];

    /// Parses a scheme name (`"walker"`, `"mob_home"`, `"mobhome"`, ...).
    pub fn from_name(name: &str) -> Option<Scheme> {
        match name.trim().to_ascii_lowercase().as_str() {
            "walker" | "walk" => Some(Scheme::Walker),
            "camper" | "camp" | "animpoint" => Some(Scheme::Camper),
            "patrol" => Some(Scheme::Patrol),
            "sleeper" | "sleep" => Some(Scheme::Sleeper),
            "combat" | "combat_camper" => Some(Scheme::Combat),
            "meet" => Some(Scheme::Meet),
            "follow" => Some(Scheme::Follow),
            "mob_home" | "mobhome" | "home" => Some(Scheme::MobHome),
            _ => None,
        }
    }

    /// Canonical lowercase scheme name.
    pub fn name(self) -> &'static str {
        match self {
            Scheme::Walker => "walker",
            Scheme::Camper => "camper",
            Scheme::Patrol => "patrol",
            Scheme::Sleeper => "sleeper",
            Scheme::Combat => "combat",
            Scheme::Meet => "meet",
            Scheme::Follow => "follow",
            Scheme::MobHome => "mob_home",
        }
    }

    /// Stable `u8` encoding for snapshots (`0..SCHEME_COUNT`).
    #[inline]
    pub fn to_u8(self) -> u8 {
        self as u8
    }

    /// Decodes a [`Scheme::to_u8`] value.
    pub fn from_u8(value: u8) -> Option<Scheme> {
        Self::ALL.get(value as usize).copied()
    }

    /// Built-in default section name of this scheme (`walker@default`, ...).
    pub fn default_section(self) -> &'static str {
        match self {
            Scheme::Walker => "walker@default",
            Scheme::Camper => "camper@guard",
            Scheme::Patrol => "patrol@route",
            Scheme::Sleeper => "sleeper@wounded",
            Scheme::Combat => "combat@engage",
            Scheme::Meet => "meet@default",
            Scheme::Follow => "follow@leader",
            Scheme::MobHome => "mob_home@zone",
        }
    }
}

/// Selector (X-Ray evaluator) deciding whether a section switch fires.
///
/// `Distance*` measures the horizontal distance to the agent's current destination
/// point (`f32::INFINITY` while the agent is not walking, so distance rules never
/// fire on an idle agent).
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Selector {
    /// Unconditional ("else" branch of a condition list).
    Always,
    /// Horizontal distance to the current destination `<= m`.
    DistanceLe(f32),
    /// Horizontal distance to the current destination `>= m`.
    DistanceGe(f32),
    /// Health percentage strictly below `pct` (`0..=100`).
    HpPctBelow(f32),
    /// The agent took damage within [`DAMAGE_RECENT_TICKS`] ticks.
    DamagedRecent,
    /// The agent heard a stimulus within [`HEARD_RECENT_TICKS`] ticks.
    HeardRecent,
    /// The agent currently sees an enemy (`F_ALERT` / `F_IN_COMBAT` / combat target).
    EnemySeen,
    /// At least `secs` seconds passed since the current section was activated.
    TimerElapsed(f32),
}

/// Per-agent inputs of [`Selector::eval`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SelectorInput {
    /// Current simulation tick.
    pub tick: u64,
    /// Tick rate (for [`Selector::TimerElapsed`]).
    pub hz: f32,
    /// Health percentage `0..=100`.
    pub hp_pct: f32,
    /// Horizontal distance to the destination point (`f32::INFINITY` while idle).
    pub dist_to_goal: f32,
    /// Tick the current section was activated (for [`Selector::TimerElapsed`]).
    pub section_tick: u64,
    /// Tick of the last damage taken ([`NEVER_TICK`] = none).
    pub last_damage_tick: u64,
    /// Tick of the last heard stimulus ([`NEVER_TICK`] = none): a gunshot noise
    /// event the agent heard (combat hearing), never set by seeing an enemy.
    pub last_heard_tick: u64,
    /// Whether an enemy is currently perceived.
    pub enemy_seen: bool,
}

impl SelectorInput {
    /// Neutral input at `tick` (`0` Hz applied as `1`): full health, idle, no stimuli.
    pub fn new(tick: u64, hz: f32) -> Self {
        Self {
            tick,
            hz: if hz.is_finite() && hz > 0.0 { hz } else { 1.0 },
            hp_pct: 100.0,
            dist_to_goal: f32::INFINITY,
            section_tick: tick,
            last_damage_tick: NEVER_TICK,
            last_heard_tick: NEVER_TICK,
            enemy_seen: false,
        }
    }
}

impl Selector {
    /// Evaluates the selector on the agent input.
    #[inline]
    pub fn eval(&self, input: &SelectorInput) -> bool {
        match *self {
            Selector::Always => true,
            // A non-finite distance means "no destination" (an idle agent
            // carries `f32::INFINITY`): distance rules never fire then.
            Selector::DistanceLe(m) => input.dist_to_goal.is_finite() && input.dist_to_goal <= m,
            Selector::DistanceGe(m) => input.dist_to_goal.is_finite() && input.dist_to_goal >= m,
            Selector::HpPctBelow(pct) => input.hp_pct < pct,
            Selector::DamagedRecent => {
                input.last_damage_tick != NEVER_TICK
                    && input.tick.saturating_sub(input.last_damage_tick) <= DAMAGE_RECENT_TICKS
            }
            Selector::HeardRecent => {
                input.last_heard_tick != NEVER_TICK
                    && input.tick.saturating_sub(input.last_heard_tick) <= HEARD_RECENT_TICKS
            }
            Selector::EnemySeen => input.enemy_seen,
            Selector::TimerElapsed(secs) => {
                if !(secs > 0.0) {
                    return true;
                }
                let elapsed = input.tick.saturating_sub(input.section_tick) as f32 / input.hz;
                elapsed >= secs
            }
        }
    }
}

/// Parameters of a logic section (the parsed LTX fields of the scheme families).
#[derive(Clone, Debug, PartialEq)]
pub struct SchemeParams {
    /// `path_walk` — walk/patrol waypoint path name.
    pub path_walk: String,
    /// `path_look` — look waypoint path name.
    pub path_look: String,
    /// `use_camp` — camp flag of walker/animpoint.
    pub use_camp: bool,
    /// `def_state_standing`.
    pub def_state_standing: String,
    /// `def_state_moving*`.
    pub def_state_moving: String,
    /// `sound_idle`.
    pub sound_idle: String,
    /// Local movement radius of camper/sleeper/mob_home sections (m).
    pub radius: f32,
    /// Meeting distance of `meet` (`close_distance` / `meet_distance`, m).
    pub meet_distance: f32,
    /// `close_distance` of `meet` (m).
    pub close_distance: f32,
    /// `far_distance` of `meet` (m).
    pub far_distance: f32,
    /// Weapon range of `combat` sections (m).
    pub combat_range: f32,
    /// `sniper` / `sniper_mode` flag of camper/combat.
    pub sniper_mode: bool,
    /// `shoot` flag of camper.
    pub shoot: bool,
    /// `wakeable` flag of sleeper.
    pub wakeable: bool,
    /// `move_type` of patrol.
    pub move_type: String,
    /// `formation` of patrol.
    pub formation: String,
    /// `commander` of patrol.
    pub commander: String,
    /// Raw `active` / `active_cond` expression of the section.
    pub active_cond: String,
    /// `prior` priority of the section (`logic@` blocks).
    pub prior: i32,
}

impl Default for SchemeParams {
    fn default() -> Self {
        Self {
            path_walk: String::new(),
            path_look: String::new(),
            use_camp: false,
            def_state_standing: String::new(),
            def_state_moving: String::new(),
            sound_idle: String::new(),
            radius: 8.0,
            meet_distance: 3.0,
            close_distance: 2.0,
            far_distance: 3.0,
            combat_range: 30.0,
            sniper_mode: false,
            shoot: true,
            wakeable: true,
            move_type: String::new(),
            formation: String::new(),
            commander: String::new(),
            active_cond: String::new(),
            prior: 0,
        }
    }
}

fn parse_bool(value: &str) -> Option<bool> {
    match value.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Some(true),
        "0" | "false" | "no" | "off" => Some(false),
        _ => None,
    }
}

impl SchemeParams {
    /// Applies one LTX key/value pair. Returns whether the key belongs to the scheme
    /// parameter set (unknown keys are ignored by the caller).
    pub fn apply_key(&mut self, key: &str, value: &str) -> bool {
        let key = key.trim().to_ascii_lowercase();
        let value = value.trim();
        // `prior1`, `prior2` ... counters share the base key.
        let base = key.trim_end_matches(|c: char| c.is_ascii_digit()).to_owned();
        match base.as_str() {
            "path_walk" => self.path_walk = value.to_owned(),
            "path_look" => self.path_look = value.to_owned(),
            "use_camp" => {
                if let Some(v) = parse_bool(value) {
                    self.use_camp = v;
                }
            }
            "def_state_standing" => self.def_state_standing = value.to_owned(),
            "def_state_moving" | "def_state_moving1" | "def_state_moving2"
            | "def_state_moving3" => self.def_state_moving = value.to_owned(),
            "sound_idle" => self.sound_idle = value.to_owned(),
            "radius" => {
                if let Ok(v) = value.parse::<f32>() {
                    if v.is_finite() && v > 0.0 {
                        self.radius = v;
                    }
                }
            }
            "meet_distance" => {
                if let Ok(v) = value.parse::<f32>() {
                    if v.is_finite() && v >= 0.0 {
                        self.meet_distance = v;
                    }
                }
            }
            "close_distance" => {
                if let Ok(v) = value.parse::<f32>() {
                    if v.is_finite() && v >= 0.0 {
                        self.close_distance = v;
                    }
                }
            }
            "far_distance" => {
                if let Ok(v) = value.parse::<f32>() {
                    if v.is_finite() && v >= 0.0 {
                        self.far_distance = v;
                    }
                }
            }
            "combat_range" => {
                if let Ok(v) = value.parse::<f32>() {
                    if v.is_finite() && v > 0.0 {
                        self.combat_range = v;
                    }
                }
            }
            "sniper" | "sniper_mode" => {
                if let Some(v) = parse_bool(value) {
                    self.sniper_mode = v;
                }
            }
            "shoot" => {
                if let Some(v) = parse_bool(value) {
                    self.shoot = v;
                }
            }
            "wakeable" => {
                if let Some(v) = parse_bool(value) {
                    self.wakeable = v;
                }
            }
            "move_type" => self.move_type = value.to_owned(),
            "formation" => self.formation = value.to_owned(),
            "commander" => self.commander = value.to_owned(),
            "active_cond" => self.active_cond = value.to_owned(),
            "prior" => {
                if let Ok(v) = value.parse::<i32>() {
                    self.prior = v;
                }
            }
            _ => return false,
        }
        true
    }
}

/// One switch rule of a logic section: when `selector` holds, switch to `target`.
#[derive(Clone, Debug, PartialEq)]
pub struct SwitchRule {
    /// Condition that triggers the switch.
    pub selector: Selector,
    /// Target section index in the [`LogicDb`].
    pub target: u32,
    /// Target section name (diagnostics/tests).
    pub target_name: String,
}

/// Definition of one logic section.
#[derive(Clone, Debug)]
pub struct LogicSectionDef {
    /// Section name (`walker@default`, `camper@guard`, ...).
    pub name: String,
    /// Scheme family of the section.
    pub scheme: Scheme,
    /// Parsed scheme parameters.
    pub params: SchemeParams,
    /// Switch rules in declaration order; the first matching rule wins
    /// (`xr_logic.switch_to_section` semantics: a target equal to the current
    /// section is a no-op).
    pub rules: Vec<SwitchRule>,
    /// Section priority (`prior` field).
    pub prior: i32,
}

/// Section registry with the switch rules (X-Ray logic layer equivalent).
#[derive(Clone, Debug)]
pub struct LogicDb {
    sections: Vec<LogicSectionDef>,
    by_name: HashMap<String, u32>,
    /// Number of parsed rules whose target section does not exist (diagnostics).
    unresolved_rules: usize,
    /// Number of parsed distance/timer rules whose `{...}` condition cannot be
    /// represented by the built-in selector set and that were dropped instead
    /// of firing unconditionally (diagnostics).
    unresolved_conditions: usize,
    /// Number of parsed sections skipped because the name is not a scheme family.
    skipped_sections: usize,
}

impl Default for LogicDb {
    fn default() -> Self {
        Self::new()
    }
}

/// Scheme family of a section name prefix (`walker@x` -> `Some(Walker)`).
fn scheme_of_section_name(name: &str) -> Option<Scheme> {
    let prefix = name.split('@').next().unwrap_or(name);
    Scheme::from_name(prefix)
}

/// The section name is an X-Ray `logic@...` wrapper (its `active` picks the real section).
fn is_logic_wrapper(name: &str) -> bool {
    name.starts_with("logic@")
}

impl LogicDb {
    /// Creates an empty registry.
    pub fn new() -> Self {
        Self {
            sections: Vec::new(),
            by_name: HashMap::new(),
            unresolved_rules: 0,
            unresolved_conditions: 0,
            skipped_sections: 0,
        }
    }


    /// Number of registered sections.
    #[inline]
    pub fn len(&self) -> usize {
        self.sections.len()
    }

    /// Returns whether no section is registered.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.sections.is_empty()
    }

    /// All sections in registration order.
    #[inline]
    pub fn sections(&self) -> &[LogicSectionDef] {
        &self.sections
    }

    /// Looks up a section by index.
    #[inline]
    pub fn section(&self, id: u32) -> Option<&LogicSectionDef> {
        self.sections.get(id as usize)
    }

    /// Looks up a section index by name (case-insensitive).
    pub fn section_id(&self, name: &str) -> Option<u32> {
        self.by_name.get(&name.trim().to_ascii_lowercase()).copied()
    }

    /// Number of parsed rules dropped because their target section is missing.
    #[inline]
    pub fn unresolved_rules(&self) -> usize {
        self.unresolved_rules
    }

    /// Number of parsed rules dropped because their `{...}` condition is not
    /// representable by a built-in [`Selector`] (they are never fired
    /// unconditionally; see [`LogicDb::parse_ltx`]).
    #[inline]
    pub fn unresolved_conditions(&self) -> usize {
        self.unresolved_conditions
    }

    /// Number of parsed sections skipped because their name is not a scheme family.
    #[inline]
    pub fn skipped_sections(&self) -> usize {
        self.skipped_sections
    }

    /// Registers (or replaces) a section with already resolved rules.
    pub fn add_section(&mut self, mut def: LogicSectionDef) -> u32 {
        def.name = def.name.trim().to_ascii_lowercase();
        def.prior = def.params.prior;
        if let Some(&id) = self.by_name.get(&def.name) {
            self.sections[id as usize] = def;
            return id;
        }
        let id = self.sections.len() as u32;
        self.by_name.insert(def.name.clone(), id);
        self.sections.push(def);
        id
    }

    /// Appends a rule to section `from` pointing at `to` (both must exist).
    pub fn add_rule(&mut self, from: &str, selector: Selector, to: &str) -> bool {
        let (Some(from_id), Some(to_id)) = (self.section_id(from), self.section_id(to)) else {
            return false;
        };
        let def = &mut self.sections[from_id as usize];
        def.rules.push(SwitchRule {
            selector,
            target: to_id,
            target_name: to.trim().to_ascii_lowercase(),
        });
        true
    }

    /// Default section of `scheme` in this registry (`walker@default`, ...), or the
    /// first section of the scheme when the default name is absent.
    pub fn default_section(&self, scheme: Scheme) -> Option<u32> {
        if let Some(id) = self.section_id(scheme.default_section()) {
            return Some(id);
        }
        self.sections
            .iter()
            .position(|s| s.scheme == scheme)
            .map(|i| i as u32)
    }

    /// Evaluates the switch rules of `current` on `input` (`xr_logic.switch_to_section`):
    /// the first matching rule with a different target section wins. Returns `None`
    /// when the agent stays on its current section.
    pub fn next_section(&self, current: u32, input: &SelectorInput) -> Option<u32> {
        let def = self.sections.get(current as usize)?;
        for rule in &def.rules {
            if rule.target != current && rule.selector.eval(input) {
                return Some(rule.target);
            }
        }
        None
    }

    /// Builds the built-in default table used by the world sim when no LTX logic
    /// sections are loaded.
    ///
    /// All sections use the default scheme parameters; the rules give a short,
    /// deterministic cycle so that the real simulation exercises scheme switches:
    ///
    /// * `walker@default`: hurt -> `sleeper@wounded`; arrived near the destination
    ///   (`DistanceLe(2.0)`) -> `camper@guard`; roaming 2.5 s -> `walker@patrol`;
    /// * `camper@guard`: 4 s of guarding -> `walker@patrol`; hurt -> `sleeper@wounded`;
    /// * `walker@patrol`: 10 s of patrol walking -> `walker@default`; hurt -> sleeper;
    /// * `sleeper@wounded`: 8 s of rest -> `walker@default`;
    /// * the remaining families (`patrol@route`, `meet@default`, `follow@leader`,
    ///   `mob_home@zone`, `combat@engage`) return to `walker@default` after their
    ///   timer so a mod can drive them with `gwe.logic.set_scheme`.
    pub fn builtin() -> Self {
        let mut db = LogicDb::new();
        let params = |f: fn(&mut SchemeParams)| {
            let mut p = SchemeParams::default();
            f(&mut p);
            p
        };
        // Order matters: the first registered `walker@default` is the initial section.
        db.add_section(LogicSectionDef {
            name: "walker@default".to_owned(),
            scheme: Scheme::Walker,
            params: SchemeParams::default(),
            rules: Vec::new(),
            prior: 0,
        });
        db.add_section(LogicSectionDef {
            name: "walker@patrol".to_owned(),
            scheme: Scheme::Walker,
            params: SchemeParams::default(),
            rules: Vec::new(),
            prior: 0,
        });
        db.add_section(LogicSectionDef {
            name: "camper@guard".to_owned(),
            scheme: Scheme::Camper,
            params: params(|p| {
                p.radius = 8.0;
                p.shoot = true;
            }),
            rules: Vec::new(),
            prior: 0,
        });
        db.add_section(LogicSectionDef {
            name: "camper@rest".to_owned(),
            scheme: Scheme::Camper,
            params: params(|p| {
                p.radius = 4.0;
                p.shoot = false;
                p.use_camp = true;
            }),
            rules: Vec::new(),
            prior: 0,
        });
        db.add_section(LogicSectionDef {
            name: "sleeper@wounded".to_owned(),
            scheme: Scheme::Sleeper,
            params: params(|p| {
                p.radius = 4.0;
                p.shoot = false;
            }),
            rules: Vec::new(),
            prior: 0,
        });
        db.add_section(LogicSectionDef {
            name: "patrol@route".to_owned(),
            scheme: Scheme::Patrol,
            params: params(|p| {
                p.move_type = "walk".to_owned();
                p.formation = "line".to_owned();
            }),
            rules: Vec::new(),
            prior: 0,
        });
        db.add_section(LogicSectionDef {
            name: "meet@default".to_owned(),
            scheme: Scheme::Meet,
            params: params(|p| {
                p.radius = 4.0;
                p.meet_distance = 3.0;
            }),
            rules: Vec::new(),
            prior: 0,
        });
        db.add_section(LogicSectionDef {
            name: "follow@leader".to_owned(),
            scheme: Scheme::Follow,
            params: SchemeParams::default(),
            rules: Vec::new(),
            prior: 0,
        });
        db.add_section(LogicSectionDef {
            name: "mob_home@zone".to_owned(),
            scheme: Scheme::MobHome,
            params: params(|p| {
                p.radius = 20.0;
            }),
            rules: Vec::new(),
            prior: 0,
        });
        db.add_section(LogicSectionDef {
            name: "combat@engage".to_owned(),
            scheme: Scheme::Combat,
            params: params(|p| {
                p.combat_range = 35.0;
                p.shoot = true;
            }),
            rules: Vec::new(),
            prior: 0,
        });

        let rules: &[(&str, Selector, &str)] = &[
            ("walker@default", Selector::HpPctBelow(40.0), "sleeper@wounded"),
            ("walker@default", Selector::DistanceLe(2.0), "camper@guard"),
            ("walker@default", Selector::TimerElapsed(2.5), "walker@patrol"),
            ("walker@patrol", Selector::HpPctBelow(40.0), "sleeper@wounded"),
            ("walker@patrol", Selector::TimerElapsed(10.0), "walker@default"),
            ("camper@guard", Selector::HpPctBelow(40.0), "sleeper@wounded"),
            ("camper@guard", Selector::TimerElapsed(4.0), "walker@patrol"),
            ("camper@rest", Selector::TimerElapsed(6.0), "walker@default"),
            ("sleeper@wounded", Selector::TimerElapsed(8.0), "walker@default"),
            ("patrol@route", Selector::HpPctBelow(40.0), "sleeper@wounded"),
            ("patrol@route", Selector::TimerElapsed(30.0), "walker@default"),
            ("meet@default", Selector::TimerElapsed(5.0), "walker@default"),
            ("follow@leader", Selector::TimerElapsed(30.0), "walker@default"),
            ("mob_home@zone", Selector::TimerElapsed(30.0), "walker@default"),
            ("combat@engage", Selector::TimerElapsed(10.0), "walker@default"),
        ];
        for (from, selector, to) in rules {
            db.add_rule(from, *selector, to);
        }
        db
    }

    /// Parses X-Ray logic LTX text (one or more `.ltx` files concatenated).
    ///
    /// Sections whose name starts with a scheme family (`walker@`, `camper@`,
    /// `patrol@`, `sleeper@`, `combat@`, `meet@`, `follow@`, `mob_home@`, `animpoint@`)
    /// become [`LogicSectionDef`]s; `logic@...` wrappers become sections whose
    /// `active` branches are their rules; every other section is skipped (counted in
    /// [`LogicDb::skipped_sections`]). Supported rule fields are `on_actor_dist_le*`,
    /// `on_actor_dist_ge*`, `on_timer`, `on_game_timer`, `on_hit`, `on_actor_damaged`,
    /// `on_signal` and `on_info` (condition names mapped to built-in selectors).
    ///
    /// Parsing runs in two passes: all `[section]` headers are collected first
    /// and `[child]:base1,base2` inheritance is resolved against the whole
    /// text, so a base section may be declared after its child. Repeated
    /// `[section]` blocks with the same name are merged (items appended in
    /// declaration order: later parameter keys override earlier ones, rule
    /// fields accumulate). A rule whose `{...}` condition cannot be mapped to
    /// a built-in selector (e.g. `{=actor_enemy}` on `on_actor_dist_ge`) is
    /// dropped and counted in [`LogicDb::unresolved_conditions`] instead of
    /// firing unconditionally; an inheritance cycle ignores the repeated edge.
    pub fn parse_ltx(text: &str) -> Self {
        // Pass 1: collect the raw sections. `names` keeps first-seen order;
        // duplicate `[section]` blocks append to the existing entry.
        let mut names: Vec<String> = Vec::new();
        let mut own_items: Vec<Vec<(String, String)>> = Vec::new();
        let mut bases: Vec<Vec<String>> = Vec::new();
        let mut index: HashMap<String, usize> = HashMap::new();
        let mut current: Option<usize> = None;
        for line in text.lines() {
            let line = line.split(';').next().unwrap_or("").trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            if line.starts_with('[') {
                if let Some(end) = line.find(']') {
                    let header = &line[1..end];
                    let suffix = line[end + 1..].trim();
                    let name = header.trim().to_ascii_lowercase();
                    if name.is_empty() {
                        current = None;
                        continue;
                    }
                    let slot = match index.get(&name) {
                        Some(&slot) => slot,
                        None => {
                            names.push(name.clone());
                            own_items.push(Vec::new());
                            bases.push(Vec::new());
                            index.insert(name, names.len() - 1);
                            names.len() - 1
                        }
                    };
                    bases[slot].extend(
                        suffix
                            .strip_prefix(':')
                            .unwrap_or("")
                            .split(',')
                            .map(|b| b.trim().to_ascii_lowercase())
                            .filter(|b| !b.is_empty()),
                    );
                    current = Some(slot);
                }
                continue;
            }
            let Some(slot) = current else {
                continue;
            };
            match line.split_once('=') {
                Some((key, value)) => own_items[slot].push((
                    key.trim().to_ascii_lowercase(),
                    value.trim().to_owned(),
                )),
                None => own_items[slot].push((line.to_ascii_lowercase(), String::new())),
            }
        }
        // Pass 2: resolve `[child]:base` inheritance by name across the whole
        // text (memoised, cycle-safe). Base items come first (in base order;
        // a key already present is not overridden), then the section's own
        // items override inherited keys.
        fn resolve(
            slot: usize,
            own_items: &[Vec<(String, String)>],
            bases: &[Vec<String>],
            index: &HashMap<String, usize>,
            memo: &mut [Option<Vec<(String, String)>>],
            visiting: &mut [bool],
        ) -> Vec<(String, String)> {
            if let Some(done) = &memo[slot] {
                return done.clone();
            }
            visiting[slot] = true;
            let mut items: Vec<(String, String)> = Vec::new();
            for base in &bases[slot] {
                let Some(&base_slot) = index.get(base) else {
                    continue;
                };
                if base_slot == slot || visiting[base_slot] {
                    continue; // self/base cycle: ignore the repeated edge
                }
                let inherited = resolve(base_slot, own_items, bases, index, memo, visiting);
                for (k, v) in inherited {
                    let overridden = own_items[slot].iter().any(|(ok, _)| *ok == k)
                        || items.iter().any(|(ik, _)| *ik == k);
                    if !overridden {
                        items.push((k, v));
                    }
                }
            }
            items.extend(own_items[slot].iter().cloned());
            visiting[slot] = false;
            memo[slot] = Some(items.clone());
            items
        }
        let mut memo: Vec<Option<Vec<(String, String)>>> = vec![None; names.len()];
        let mut visiting = vec![false; names.len()];
        let mut out: Vec<(String, Vec<(String, String)>)> = Vec::with_capacity(names.len());
        for slot in 0..names.len() {
            let items = resolve(slot, &own_items, &bases, &index, &mut memo, &mut visiting);
            out.push((names[slot].clone(), items));
        }
        let mut db = LogicDb::new();
        db.add_raw_sections(out);
        db
    }

    /// Builds the logic table from a parsed game config database ([`ConfigDb`]):
    /// every section whose name is a scheme family or a `logic@` wrapper is imported
    /// with its resolved (inherited) items.
    pub fn from_config(config: &gwe_configs::ConfigDb) -> Self {
        let mut raw = Vec::new();
        for name in config.section_names() {
            let lower = name.to_ascii_lowercase();
            if scheme_of_section_name(&lower).is_none() && !is_logic_wrapper(&lower) {
                continue;
            }
            let items = config
                .resolved_items(name)
                .into_iter()
                .map(|(k, v)| (k.to_ascii_lowercase(), v))
                .collect();
            raw.push((lower, items));
        }
        let mut db = LogicDb::new();
        db.add_raw_sections(raw);
        db
    }

    /// Adds parsed raw sections (name, key/value items) and resolves rule targets.
    fn add_raw_sections(&mut self, raw: Vec<(String, Vec<(String, String)>)>) {
        // Pass 1: section definitions with pending rule target names.
        let mut pending: Vec<(u32, Selector, String)> = Vec::new();
        for (name_lower, items) in raw {
            let wrapper = is_logic_wrapper(&name_lower);
            let scheme = if wrapper {
                Scheme::Walker
            } else {
                match scheme_of_section_name(&name_lower) {
                    Some(scheme) => scheme,
                    None => {
                        self.skipped_sections += 1;
                        continue;
                    }
                }
            };
            let mut params = SchemeParams::default();
            let mut section_rules: Vec<(Selector, String)> = Vec::new();
            for (key, value) in &items {
                if key == "active" {
                    params.active_cond = value.clone();
                    // `active` of a `logic@` wrapper (or any section) is a condlist of
                    // target sections; parse it with the same branch parser as `on_info`.
                    for (selector, target) in parse_branches(value) {
                        section_rules.push((selector, target));
                    }
                    continue;
                }
                let (parsed, dropped) = parse_rule_field(key, value);
                self.unresolved_conditions += dropped;
                if !parsed.is_empty() {
                    section_rules.extend(parsed);
                    continue;
                }
                if dropped > 0 {
                    continue;
                }
                params.apply_key(key, value);
            }
            if wrapper && section_rules.is_empty() {
                self.skipped_sections += 1;
                continue;
            }
            let id = if let Some(&id) = self.by_name.get(&name_lower) {
                id
            } else {
                let id = self.sections.len() as u32;
                self.by_name.insert(name_lower.clone(), id);
                self.sections.push(LogicSectionDef {
                    name: name_lower.clone(),
                    scheme,
                    params: SchemeParams::default(),
                    rules: Vec::new(),
                    prior: 0,
                });
                id
            };
            {
                let def = &mut self.sections[id as usize];
                def.scheme = scheme;
                def.params = params;
                def.prior = def.params.prior;
                def.rules.clear();
            }
            for (selector, target) in section_rules {
                pending.push((id, selector, target));
            }
        }
        // Pass 2: resolve target names.
        for (from, selector, target) in pending {
            match self.by_name.get(&target) {
                Some(&to) => {
                    let def = &mut self.sections[from as usize];
                    def.rules.push(SwitchRule {
                        selector,
                        target: to,
                        target_name: target,
                    });
                }
                None => self.unresolved_rules += 1,
            }
        }
    }
}

/// Parses every `{cond} target` / bare `target` branch of a condlist value.
fn parse_branches(value: &str) -> Vec<(Selector, String)> {
    let mut branches: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut depth = 0i32;
    let mut in_pct = false;
    for ch in value.chars() {
        match ch {
            '{' => {
                depth += 1;
                current.push(ch);
            }
            '}' => {
                depth -= 1;
                current.push(ch);
            }
            '%' => {
                in_pct = !in_pct;
                current.push(ch);
            }
            ',' if depth == 0 && !in_pct => {
                branches.push(std::mem::take(&mut current));
            }
            _ => current.push(ch),
        }
    }
    if !current.trim().is_empty() {
        branches.push(current);
    }
    let mut out = Vec::new();
    for branch in branches {
        let Some(target) = parse_target(&branch) else {
            continue;
        };
        let cond = extract_conditions(&branch);
        if let Some(selector) = selector_from_condition(&cond) {
            out.push((selector, target));
        }
    }
    out
}

/// Extracts the text inside `{...}` blocks of a branch.
fn extract_conditions(branch: &str) -> String {
    let mut out = String::new();
    let mut depth = 0i32;
    for ch in branch.chars() {
        match ch {
            '{' => {
                depth += 1;
                if depth == 1 {
                    out.push(' ');
                }
            }
            '}' => {
                depth -= 1;
            }
            _ if depth > 0 => out.push(ch),
            _ => {}
        }
    }
    out
}

/// Maps an X-Ray condition expression to a built-in selector (`None`: unsupported).
fn selector_from_condition(cond: &str) -> Option<Selector> {
    let c = cond.trim().to_ascii_lowercase();
    if c.is_empty() {
        return Some(Selector::Always);
    }
    if c.contains("actor_damaged") || c.contains("actor_hit") {
        return Some(Selector::DamagedRecent);
    }
    if c.contains("hear") {
        return Some(Selector::HeardRecent);
    }
    if c.contains("enemy") || c.contains("alert") {
        return Some(Selector::EnemySeen);
    }
    None
}

/// Extracts the target section name of a branch: the first token containing `@`
/// after stripping `{...}` conditions and `%...%` effect tokens.
fn parse_target(text: &str) -> Option<String> {
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::new();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c == '{' {
            let mut depth = 1;
            i += 1;
            while i < chars.len() && depth > 0 {
                if chars[i] == '{' {
                    depth += 1;
                } else if chars[i] == '}' {
                    depth -= 1;
                }
                i += 1;
            }
            out.push(' ');
            continue;
        }
        if c == '%' {
            i += 1;
            while i < chars.len() && chars[i] != '%' {
                i += 1;
            }
            i += 1;
            out.push(' ');
            continue;
        }
        out.push(c);
        i += 1;
    }
    for token in out.split_whitespace() {
        let lower = token.to_ascii_lowercase();
        let starts_alpha = lower
            .chars()
            .next()
            .map_or(false, |c| c.is_ascii_alphabetic());
        if starts_alpha && lower.contains('@') {
            return Some(lower);
        }
    }
    None
}

/// Parses one event field (`on_*`) of a logic section into `(selector, target)`
/// rules plus the number of rules dropped because their `{...}` condition is
/// not a built-in selector.
fn parse_rule_field(key: &str, value: &str) -> (Vec<(Selector, String)>, usize) {
    let base = key.trim_end_matches(|c: char| c.is_ascii_digit());
    let number_and_target = |ctor: fn(f32) -> Selector| -> (Vec<(Selector, String)>, usize) {
        let Some((num, rest)) = value.split_once('|') else {
            return (Vec::new(), 0);
        };
        let Ok(n) = num.trim().parse::<f32>() else {
            return (Vec::new(), 0);
        };
        if !n.is_finite() {
            return (Vec::new(), 0);
        }
        // A `{...}` condition narrows the rule (e.g. `{=actor_enemy}`); the
        // distance selector alone would silently drop it, so the rule is
        // counted as unresolved instead of firing for every agent in range.
        if !extract_conditions(rest).trim().is_empty() {
            return (Vec::new(), 1);
        }
        match parse_target(rest) {
            Some(target) => (vec![(ctor(n), target)], 0),
            None => (Vec::new(), 0),
        }
    };
    match base {
        "on_actor_dist_le" | "on_actor_dist_le_nvis" => number_and_target(Selector::DistanceLe),
        "on_actor_dist_ge" | "on_actor_dist_ge_nvis" => number_and_target(Selector::DistanceGe),
        "on_timer" | "on_game_timer" => {
            let Some((num, rest)) = value.split_once('|') else {
                return (Vec::new(), 0);
            };
            let Ok(n) = num.trim().parse::<f32>() else {
                return (Vec::new(), 0);
            };
            if !n.is_finite() || n < 0.0 {
                return (Vec::new(), 0);
            }
            match parse_target(rest) {
                Some(target) => (vec![(Selector::TimerElapsed(n), target)], 0),
                None => (Vec::new(), 0),
            }
        }
        "on_hit" | "on_actor_damaged" => match parse_target(value) {
            Some(target) => (vec![(Selector::DamagedRecent, target)], 0),
            None => (Vec::new(), 0),
        },
        "on_signal" => match parse_target(value) {
            Some(target) => (vec![(Selector::HeardRecent, target)], 0),
            None => (Vec::new(), 0),
        },
        "on_info" => (parse_branches(value), 0),
        _ => (Vec::new(), 0),
    }
}

/// Per-agent runtime of the logic layer, kept in a compact `Copy` record so the
/// world simulation owns it in a parallel `Vec` (not in the GOAP brain).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SchemeRuntime {
    /// Active scheme family.
    pub scheme: Scheme,
    /// Active section index in the [`LogicDb`].
    pub section: u32,
    /// Tick the current section was activated (for `TimerElapsed`).
    pub section_tick: u64,
    /// Number of section switches performed for this agent.
    pub switches: u32,
    /// Anchor point of local schemes (camper/sleeper/meet): picked when the section
    /// was activated.
    pub anchor: [f32; 3],
    /// Home point of `mob_home` (spawn position).
    pub home: [f32; 3],
    /// Patrol cursor (waypoint chain index).
    pub patrol_cursor: u32,
    /// Last health percentage seen by the selector phase (damage detection when the
    /// combat layer is off).
    pub last_hp_pct: f32,
    /// Tick of the last damage taken ([`NEVER_TICK`] = none).
    pub last_damage_tick: u64,
    /// Tick of the last heard stimulus ([`NEVER_TICK`] = none): a gunshot noise
    /// event the agent heard (combat hearing); seeing an enemy does not set it.
    pub last_heard_tick: u64,
}

impl SchemeRuntime {
    /// Fresh runtime on section `section` (`scheme`) at `tick`, anchored at `pos`.
    pub fn new(scheme: Scheme, section: u32, tick: u64, pos: [f32; 3]) -> Self {
        Self {
            scheme,
            section,
            section_tick: tick,
            switches: 0,
            anchor: pos,
            home: pos,
            patrol_cursor: 0,
            last_hp_pct: 100.0,
            last_damage_tick: NEVER_TICK,
            last_heard_tick: NEVER_TICK,
        }
    }

    /// Switches to a new section at `tick`, re-anchoring the local schemes at `pos`.
    /// Returns `false` (and changes nothing) when the section is already active
    /// (`xr_logic.switch_to_section` on the same section is a no-op).
    pub fn switch_to(&mut self, scheme: Scheme, section: u32, tick: u64, pos: [f32; 3]) -> bool {
        if self.section == section {
            return false;
        }
        self.scheme = scheme;
        self.section = section;
        self.section_tick = tick;
        self.switches = self.switches.saturating_add(1);
        self.anchor = pos;
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scheme_names_round_trip() {
        for scheme in Scheme::ALL {
            assert_eq!(Scheme::from_name(scheme.name()), Some(scheme));
            assert_eq!(Scheme::from_u8(scheme.to_u8()), Some(scheme));
            assert!(scheme.default_section().starts_with(scheme.name()));
        }
        assert_eq!(Scheme::from_name("animpoint"), Some(Scheme::Camper));
        assert_eq!(Scheme::from_name("mobhome"), Some(Scheme::MobHome));
        assert_eq!(Scheme::from_name("nope"), None);
        assert_eq!(Scheme::from_u8(SCHEME_COUNT as u8), None);
    }

    #[test]
    fn selectors_evaluate_their_inputs() {
        let mut input = SelectorInput::new(120, 60.0);
        input.hp_pct = 35.0;
        input.dist_to_goal = 1.5;
        input.section_tick = 0;
        assert!(Selector::Always.eval(&input));
        assert!(Selector::DistanceLe(2.0).eval(&input));
        assert!(Selector::DistanceGe(1.0).eval(&input));
        assert!(Selector::DistanceGe(1.5).eval(&input));
        assert!(!Selector::DistanceGe(2.0).eval(&input));
        assert!(Selector::HpPctBelow(40.0).eval(&input));
        assert!(!Selector::HpPctBelow(35.0).eval(&input));
        // 120 ticks at 60 Hz = 2.0 s.
        assert!(Selector::TimerElapsed(2.0).eval(&input));
        assert!(!Selector::TimerElapsed(2.5).eval(&input));
        // Idle agents carry an infinite distance: distance rules never fire.
        input.dist_to_goal = f32::INFINITY;
        assert!(!Selector::DistanceLe(1000.0).eval(&input));
        assert!(!Selector::DistanceGe(1000.0).eval(&input), "an idle agent is not far away");
        // Non-finite input never matches either distance selector.
        input.dist_to_goal = f32::NAN;
        assert!(!Selector::DistanceLe(1000.0).eval(&input));
        assert!(!Selector::DistanceGe(1000.0).eval(&input));

        // Stimuli windows.
        let mut input = SelectorInput::new(200, 60.0);
        assert!(!Selector::DamagedRecent.eval(&input));
        assert!(!Selector::HeardRecent.eval(&input));
        input.last_damage_tick = 200 - DAMAGE_RECENT_TICKS;
        input.last_heard_tick = 200 - HEARD_RECENT_TICKS - 1;
        assert!(Selector::DamagedRecent.eval(&input));
        assert!(!Selector::HeardRecent.eval(&input));
        input.last_heard_tick = 200 - HEARD_RECENT_TICKS;
        assert!(Selector::HeardRecent.eval(&input));
        input.enemy_seen = true;
        assert!(Selector::EnemySeen.eval(&input));
    }

    #[test]
    fn builtin_table_switches_priority_and_noop_rules() {
        let db = LogicDb::builtin();
        let walker = db.section_id("walker@default").unwrap();
        let camper = db.section_id("camper@guard").unwrap();
        let patrol = db.section_id("walker@patrol").unwrap();
        let sleeper = db.section_id("sleeper@wounded").unwrap();
        assert_eq!(db.default_section(Scheme::Walker), Some(walker));
        for scheme in Scheme::ALL {
            assert!(db.default_section(scheme).is_some(), "missing {scheme:?}");
        }

        // Idle agent (infinite distance): walks for 2.5 s then switches to patrol.
        let mut input = SelectorInput::new(0, 60.0);
        input.section_tick = 0;
        assert_eq!(db.next_section(walker, &input), None);
        input.tick = 149;
        assert_eq!(db.next_section(walker, &input), None, "2.48 s < 2.5 s");
        input.tick = 150;
        assert_eq!(db.next_section(walker, &input), Some(patrol));

        // Near the destination: arrived rule wins over the timer.
        input.tick = 300;
        input.section_tick = 300;
        input.dist_to_goal = 1.0;
        assert_eq!(db.next_section(walker, &input), Some(camper));

        // Low health has the highest priority (first rule).
        input.hp_pct = 30.0;
        assert_eq!(db.next_section(walker, &input), Some(sleeper));

        // Patrol timers back to walker@default.
        let mut input = SelectorInput::new(600, 60.0);
        input.section_tick = 0;
        assert_eq!(db.next_section(patrol, &input), Some(walker));

        // A rule pointing at the current section is a no-op (switch_to_section).
        let mut db2 = LogicDb::builtin();
        let id = db2.section_id("walker@default").unwrap();
        db2.sections[id as usize].rules.clear();
        db2.add_rule("walker@default", Selector::Always, "walker@default");
        let input = SelectorInput::new(0, 60.0);
        assert_eq!(db2.next_section(id, &input), None);
        // Unknown section: no switching.
        assert_eq!(db.next_section(999, &input), None);
    }

    #[test]
    fn runtime_switch_is_noop_for_the_same_section() {
        let mut rt = SchemeRuntime::new(Scheme::Walker, 0, 10, [1.0, 2.0, 3.0]);
        assert!(!rt.switch_to(Scheme::Walker, 0, 20, [9.0, 9.0, 9.0]));
        assert_eq!(rt.switches, 0);
        assert_eq!(rt.section_tick, 10);
        assert_eq!(rt.anchor, [1.0, 2.0, 3.0]);
        assert!(rt.switch_to(Scheme::Camper, 2, 20, [4.0, 5.0, 6.0]));
        assert_eq!(rt.switches, 1);
        assert_eq!(rt.scheme, Scheme::Camper);
        assert_eq!(rt.section_tick, 20);
        assert_eq!(rt.anchor, [4.0, 5.0, 6.0]);
        // The home point never moves.
        assert_eq!(rt.home, [1.0, 2.0, 3.0]);
    }

    /// Real GlobalWar logic sections (excerpt of `bar_barman.ltx` and a `logic@` block
    /// of `agr_armybase_smart_logic.ltx`).
    const SAMPLE_LTX: &str = r#"
[logic@bar_barman]
active = walker@at_hole
suitable = {=check_npc_name(bar_visitors_barman_stalker_trader)} true
prior = 200

[walker@general]
use_camp = false
def_state_standing = wait
def_state_moving1 = walk
on_info = {=obj_on_job(x)} walker@zone_3, {=actor_in_zone(y)} walker@zone_1, walker@at_hole

[walker@at_hole]:walker@general
path_walk = bar_visitors_barman_hole_walk
path_look = bar_visitors_barman_hole_look
on_actor_dist_le = 5 | walker@zone_1
on_actor_dist_ge = 20 | {=actor_enemy} walker@zone_3
on_timer = 15 | walker@zone_1
on_hit = walker@zone_1

[walker@zone_1]:walker@general
path_walk = bar_visitors_barman_zone_1_walk
path_look = bar_visitors_barman_zone_1_look

[walker@zone_3]:walker@general
path_walk = bar_visitors_barman_zone_3_walk
path_look = bar_visitors_barman_zone_3_look

[meet@at_hole]
close_distance = 2
far_distance = 3.5
meet_distance = 4
close_victim = actor

[camper@guard_post]
radius = 12.5
shoot = true
sniper = 1
on_timer = 30 | walker@at_hole

[sleeper@rest]
wakeable = false

[animpoint@camp_work_1]
cover_name = agr_armybase_ap1
use_camp = true
turn_on_campfire = true

[patrol@route_1]
move_type = run
formation = line
commander = bar_barman

[mob_home@lair]
radius = 25
follow = {}
"#;

    #[test]
    fn parse_ltx_real_sections_params_and_rules() {
        let db = LogicDb::parse_ltx(SAMPLE_LTX);
        let hole = db.section_id("walker@at_hole").expect("walker@at_hole");
        let def = db.section(hole).unwrap();
        assert_eq!(def.scheme, Scheme::Walker);
        assert_eq!(def.params.path_walk, "bar_visitors_barman_hole_walk");
        assert_eq!(def.params.path_look, "bar_visitors_barman_hole_look");
        assert_eq!(def.params.def_state_standing, "wait");
        assert_eq!(def.params.def_state_moving, "walk");
        assert_eq!(def.params.use_camp, false);
        // Rules in declaration order: door distance le, timer, hit, inherited on_info.
        // The `on_actor_dist_ge = 20 | {=actor_enemy} walker@zone_3` rule carries a
        // `{...}` condition that is not a built-in selector: it is dropped and
        // counted instead of firing for every agent in range.
        let targets: Vec<(Selector, &str)> = def
            .rules
            .iter()
            .map(|r| (r.selector, r.target_name.as_str()))
            .collect();
        assert_eq!(
            targets,
            vec![
                (Selector::Always, "walker@at_hole"),
                (Selector::DistanceLe(5.0), "walker@zone_1"),
                (Selector::TimerElapsed(15.0), "walker@zone_1"),
                (Selector::DamagedRecent, "walker@zone_1"),
            ],
        );

        let meet = db.section(db.section_id("meet@at_hole").unwrap()).unwrap();
        assert_eq!(meet.scheme, Scheme::Meet);
        assert_eq!(meet.params.close_distance, 2.0);
        assert_eq!(meet.params.far_distance, 3.5);
        assert_eq!(meet.params.meet_distance, 4.0);

        let camper = db.section(db.section_id("camper@guard_post").unwrap()).unwrap();
        assert_eq!(camper.scheme, Scheme::Camper);
        assert_eq!(camper.params.radius, 12.5);
        assert_eq!(camper.params.shoot, true);
        assert_eq!(camper.params.sniper_mode, true);
        assert_eq!(camper.rules.len(), 1);
        assert_eq!(camper.rules[0].selector, Selector::TimerElapsed(30.0));
        assert_eq!(camper.rules[0].target_name, "walker@at_hole");

        let sleeper = db.section(db.section_id("sleeper@rest").unwrap()).unwrap();
        assert_eq!(sleeper.scheme, Scheme::Sleeper);
        assert_eq!(sleeper.params.wakeable, false);

        // `animpoint` is a camper scheme (camp work point).
        let anim = db.section(db.section_id("animpoint@camp_work_1").unwrap()).unwrap();
        assert_eq!(anim.scheme, Scheme::Camper);
        assert_eq!(anim.params.use_camp, true);

        let patrol = db.section(db.section_id("patrol@route_1").unwrap()).unwrap();
        assert_eq!(patrol.scheme, Scheme::Patrol);
        assert_eq!(patrol.params.move_type, "run");
        assert_eq!(patrol.params.formation, "line");
        assert_eq!(patrol.params.commander, "bar_barman");

        let home = db.section(db.section_id("mob_home@lair").unwrap()).unwrap();
        assert_eq!(home.scheme, Scheme::MobHome);
        assert_eq!(home.params.radius, 25.0);

        // `logic@` wrapper: `active = walker@at_hole` is an unconditional rule to the
        // concrete section; the `prior` field lands in the parameters.
        let wrapper = db.section(db.section_id("logic@bar_barman").unwrap()).unwrap();
        assert_eq!(wrapper.params.prior, 200);
        assert_eq!(wrapper.rules.len(), 1);
        assert_eq!(wrapper.rules[0].selector, Selector::Always);
        assert_eq!(wrapper.rules[0].target_name, "walker@at_hole");
        let mut input = SelectorInput::new(0, 60.0);
        input.dist_to_goal = 10.0;
        // The concrete section stays put on this input (self-rule is a no-op, the
        // distance/timer rules do not hold).
        assert_eq!(db.next_section(wrapper.rules[0].target, &input), None);
        assert_eq!(
            db.next_section(db.section_id("logic@bar_barman").unwrap(), &input),
            Some(hole)
        );

        // All rule targets resolved in this sample; one guarded rule was dropped.
        assert_eq!(db.unresolved_rules(), 0);
        assert_eq!(db.unresolved_conditions(), 1);
        // Unsupported sections are skipped without failing.
        let db2 = LogicDb::parse_ltx("[danger_condition@barman]\nignore_distance = 0\n");
        assert_eq!(db2.len(), 0);
        assert_eq!(db2.skipped_sections(), 1);
    }

    #[test]
    fn parse_ltx_resolves_late_bases_and_merges_duplicate_sections() {
        let db = LogicDb::parse_ltx(
            r#"
[walker@child]:walker@base
path_look = child_look
on_actor_dist_ge = 20 | walker@done
on_actor_dist_ge = 20 | {=actor_enemy} walker@enemy

[walker@base]
path_walk = base_walk
on_timer = 5 | walker@child

[walker@done]
path_walk = done_walk

[walker@child]
path_walk = child_walk

[walker@enemy]
path_walk = enemy_walk
"#,
        );
        let child = db
            .section(db.section_id("walker@child").expect("walker@child"))
            .unwrap();
        // The base is declared after the child: its items are still inherited.
        // The repeated `[walker@child]` block is merged (later key overrides).
        assert_eq!(child.params.path_walk, "child_walk");
        assert_eq!(child.params.path_look, "child_look");
        let selectors: Vec<Selector> = child.rules.iter().map(|r| r.selector).collect();
        assert!(
            selectors.contains(&Selector::TimerElapsed(5.0)),
            "inherited base rule: {selectors:?}"
        );
        assert!(
            selectors.contains(&Selector::DistanceGe(20.0)),
            "own rule from the first block: {selectors:?}"
        );
        // The `{=actor_enemy}`-guarded rule is dropped and counted, never fired
        // unconditionally for every agent in range.
        assert_eq!(db.unresolved_conditions(), 1);
        assert!(child.rules.iter().all(|r| r.target_name != "walker@enemy"));
    }

    #[test]
    fn parse_ltx_ignores_inheritance_cycles() {
        let db = LogicDb::parse_ltx(
            r#"
[walker@a]:walker@b
path_walk = a_walk

[walker@b]:walker@a
path_look = b_look
"#,
        );
        assert_eq!(db.len(), 2);
        let a = db.section(db.section_id("walker@a").expect("walker@a")).unwrap();
        let b = db.section(db.section_id("walker@b").expect("walker@b")).unwrap();
        assert_eq!(a.params.path_walk, "a_walk");
        assert_eq!(a.params.path_look, "b_look");
        assert_eq!(b.params.path_look, "b_look");
        // The cyclic edge back to `walker@a` is ignored instead of recursing.
        assert!(b.params.path_walk.is_empty());
    }

    #[test]
    fn parse_ltx_keeps_supported_branches_and_counts_unresolved_targets() {
        let db = LogicDb::parse_ltx(
            r#"
[walker@a]
on_actor_dist_le = notanumber | walker@b
on_timer = 5 | walker@missing
on_info = {=actor_damaged} walker@b

[walker@b]
path_walk = b_walk
"#,
        );
        let a = db.section(db.section_id("walker@a").unwrap()).unwrap();
        assert_eq!(a.rules.len(), 1, "rules: {:?}", a.rules);
        assert_eq!(a.rules[0].selector, Selector::DamagedRecent);
        assert_eq!(a.rules[0].target_name, "walker@b");
        assert_eq!(db.unresolved_rules(), 1, "walker@missing must be counted");
    }

    #[test]
    fn logic_db_from_config_reads_real_ltx_through_gwe_configs() {
        // Minimal configs directory: system.ltx includes one logic file.
        let dir = std::env::temp_dir().join(format!(
            "gwe-ai-scheme-cfg-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("system.ltx"), "[system]\n#include \"logic_test.ltx\"\n").unwrap();
        std::fs::write(
            dir.join("logic_test.ltx"),
            "[logic@npc_1]\nactive = walker@thread_1\nprior = 10\n\n\
             [walker@thread_1]\npath_walk = npc_1_walk\npath_look = npc_1_look\n\
             on_actor_dist_le = 3 | camper@g1\n\n\
             [camper@g1]\nradius = 6\non_timer = 12 | walker@thread_1\n",
        )
        .unwrap();
        let config = gwe_configs::ConfigDb::load_configs_dir(&dir);
        assert!(config.errors().is_empty(), "errors: {:?}", config.errors());
        let db = LogicDb::from_config(&config);
        let _ = std::fs::remove_dir_all(&dir);

        let thread = db.section(db.section_id("walker@thread_1").expect("walker@thread_1")).unwrap();
        assert_eq!(thread.scheme, Scheme::Walker);
        assert_eq!(thread.params.path_walk, "npc_1_walk");
        assert_eq!(thread.rules.len(), 1);
        assert_eq!(thread.rules[0].selector, Selector::DistanceLe(3.0));
        let camper = db.section(db.section_id("camper@g1").expect("camper@g1")).unwrap();
        assert_eq!(camper.scheme, Scheme::Camper);
        assert_eq!(camper.params.radius, 6.0);
        assert_eq!(camper.rules[0].selector, Selector::TimerElapsed(12.0));
        let wrapper = db.section(db.section_id("logic@npc_1").expect("logic@npc_1")).unwrap();
        assert_eq!(wrapper.params.prior, 10);
        assert_eq!(db.unresolved_rules(), 0);
    }

    #[test]
    fn params_parse_known_keys_and_ignore_unknown() {
        let mut p = SchemeParams::default();
        assert!(p.apply_key("path_walk", "x_walk"));
        assert!(p.apply_key("use_camp", "true"));
        assert!(p.apply_key("prior1", "45"));
        assert!(p.apply_key("sniper", "1"));
        assert!(p.apply_key("wakeable", "false"));
        assert!(p.apply_key("radius", "11.5"));
        assert!(!p.apply_key("unknown_key", "x"));
        assert!(p.apply_key("radius", "not-a-number"));
        assert_eq!(p.radius, 11.5);
        assert_eq!(p.path_walk, "x_walk");
        assert!(p.use_camp);
        assert_eq!(p.prior, 45);
        assert!(p.sniper_mode);
        assert!(!p.wakeable);
        assert_eq!(p.radius, 11.5);
        // Defaults are sane.
        let d = SchemeParams::default();
        assert_eq!(d.radius, 8.0);
        assert_eq!(d.close_distance, 2.0);
        assert_eq!(d.combat_range, 30.0);
        assert!(d.shoot);
        assert!(d.wakeable);
    }
}
