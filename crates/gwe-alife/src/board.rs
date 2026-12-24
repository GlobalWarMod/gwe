//! Simulation board: smart terrain registry, purposes and derived squad jobs
//! (wave 18C, `plans/24-roadmap-waves17-20.md` D24 item 5).
//!
//! X-Ray ALife keeps its smart terrains on a global `SimBoard`
//! (`CSimBoard` / `simulation_objects`): every smart terrain has a type
//! (purpose), a capacity and a job for the squad staying there. This module
//! models that registry in a data-only form:
//!
//! * [`TerrainPurpose`] — what a smart terrain is for (`trade`, `rest`,
//!   `outpost`, `generic`). The GlobalWar content has no explicit purpose
//!   field, so the purpose is derived deterministically from the smart terrain
//!   name ([`TerrainPurpose::from_name`]);
//! * [`SquadJob`] — what a squad does at its current / target terrain
//!   (`idle`, `guard`, `patrol`, `sleep`, `trade`);
//! * [`SimBoard`] — the registry: one [`SimBoardEntry`] per smart terrain of
//!   the world (or of a spawn file, see [`SimBoard::from_spawn`]) with its
//!   purpose, capacity and synthetic flag;
//! * [`job_for_terrain`] — deterministic squad job selection (no RNG: the
//!   job is a pure function of the terrain purpose and the squad/terrain ids),
//!   and [`SquadJob::dwell_factor`] — how long the squad stays at the terrain
//!   compared to the base `AlifeConfig::dwell_time`.
//!
//! # Why the job is derived instead of stored
//!
//! The snapshot layer (`gwe-headless::sim_snapshot`) serialises
//! [`crate::AlifeWorldState`], whose layout is fixed by that crate: `Squad`
//! and `AlifeWorldState` carry no job field. Deriving the job from the
//! serialised squad fields (`state`, `terrain`, `target`, `id`) and the board
//! (terrain name -> purpose) means:
//!
//! * `AlifeWorld::export_state` / `import_state` roundtrip and continuation
//!   stay bit-exact with jobs included — nothing extra to serialise;
//! * the job changes exactly when the squad arrives at / departs from a
//!   terrain (the arrival dwell time is stored in `Squad::dwell_remaining`,
//!   so the job-dependent dwell is part of the existing state as well).
//!
//! # Real data (GlobalWar `D:\Games\GlobalWarRust\gamedata`, 22 081 `all.spawn`
//! objects): 569 `smart_terrain` objects (34 levels with smart configs, 575
//! `configs/scripts/<level>/smart/*.ltx` files); the `factory` test level has
//! 16 smart terrains, `labx8` has 3. `all.spawn` carries no `sim_squad_*` /
//! `online_offline_group` objects: squads are generated from the 1 408
//! `configs/misc/squad_descr.ltx` templates (48 factions).

use crate::spawn::{SpawnFile, SpawnObject};
use crate::sim::{SquadId, TerrainId};

/// Job of a squad in the offline ALife.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum SquadJob {
    /// No destination / not assigned (idle squad between moves).
    Idle,
    /// Holding the terrain for the full dwell time.
    Guard,
    /// Short stop, the squad moves on quickly.
    Patrol,
    /// Long rest at the terrain.
    Sleep,
    /// Trade stop at a trade terrain.
    Trade,
}

impl SquadJob {
    /// Number of job kinds (indices of [`SquadJob::index`]).
    pub const COUNT: usize = 5;
    /// Every job in index order.
    pub const ALL: [SquadJob; Self::COUNT] = [
        SquadJob::Idle,
        SquadJob::Guard,
        SquadJob::Patrol,
        SquadJob::Sleep,
        SquadJob::Trade,
    ];

    /// Dense index in `0..`[`SquadJob::COUNT`] (order of [`SquadJob::ALL`]).
    pub fn index(self) -> usize {
        match self {
            SquadJob::Idle => 0,
            SquadJob::Guard => 1,
            SquadJob::Patrol => 2,
            SquadJob::Sleep => 3,
            SquadJob::Trade => 4,
        }
    }

    /// Job by dense index (`None` when out of range).
    pub fn from_index(index: usize) -> Option<Self> {
        Self::ALL.get(index).copied()
    }

    /// Stable lower-case name (`idle`, `guard`, `patrol`, `sleep`, `trade`).
    pub fn name(self) -> &'static str {
        match self {
            SquadJob::Idle => "idle",
            SquadJob::Guard => "guard",
            SquadJob::Patrol => "patrol",
            SquadJob::Sleep => "sleep",
            SquadJob::Trade => "trade",
        }
    }

    /// Dwell time multiplier of the job relative to `AlifeConfig::dwell_time`.
    pub fn dwell_factor(self) -> f32 {
        match self {
            SquadJob::Idle => 1.0,
            SquadJob::Guard => 1.0,
            SquadJob::Patrol => 0.25,
            SquadJob::Sleep => 2.0,
            SquadJob::Trade => 1.5,
        }
    }
}

/// Purpose of a smart terrain on the simulation board.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum TerrainPurpose {
    /// No special purpose (misc camp, stash, point of interest).
    Generic,
    /// Trade hub (bar / trader / market).
    Trade,
    /// Rest place (lager / camp / home).
    Rest,
    /// Outpost / checkpoint / bridge guard post.
    Outpost,
}

impl TerrainPurpose {
    /// Purpose derived deterministically from a smart terrain name
    /// (ASCII case-insensitive marker table, first match wins:
    /// trade -> rest -> outpost -> generic).
    pub fn from_name(name: &str) -> Self {
        let lower = name.to_ascii_lowercase();
        const TRADE: [&str; 6] = ["bar", "trade", "bazar", "market", "trader", "shop"];
        const REST: [&str; 6] = ["lager", "camp", "rest", "sleep", "home", "farm"];
        const OUTPOST: [&str; 6] = ["post", "block", "checkpoint", "outpost", "gate", "bridge"];
        if TRADE.iter().any(|m| lower.contains(m)) {
            return TerrainPurpose::Trade;
        }
        if REST.iter().any(|m| lower.contains(m)) {
            return TerrainPurpose::Rest;
        }
        if OUTPOST.iter().any(|m| lower.contains(m)) {
            return TerrainPurpose::Outpost;
        }
        TerrainPurpose::Generic
    }

    /// Number of purpose kinds (indices of [`TerrainPurpose::index`]).
    pub const COUNT: usize = 4;

    /// Dense index (`generic` 0, `trade` 1, `rest` 2, `outpost` 3).
    pub fn index(self) -> usize {
        match self {
            TerrainPurpose::Generic => 0,
            TerrainPurpose::Trade => 1,
            TerrainPurpose::Rest => 2,
            TerrainPurpose::Outpost => 3,
        }
    }

    /// Stable lower-case name (`generic`, `trade`, `rest`, `outpost`).
    pub fn name(self) -> &'static str {
        match self {
            TerrainPurpose::Generic => "generic",
            TerrainPurpose::Trade => "trade",
            TerrainPurpose::Rest => "rest",
            TerrainPurpose::Outpost => "outpost",
        }
    }
}

/// Deterministic job of a squad at `terrain` given the terrain purpose.
///
/// Pure function of `(purpose, squad, terrain)` — no RNG, no clock.
pub fn job_for_terrain(purpose: TerrainPurpose, squad: SquadId, terrain: TerrainId) -> SquadJob {
    match purpose {
        TerrainPurpose::Trade => SquadJob::Trade,
        TerrainPurpose::Rest => SquadJob::Sleep,
        TerrainPurpose::Outpost => {
            if (squad as usize).wrapping_add(terrain as usize) % 3 == 1 {
                SquadJob::Patrol
            } else {
                SquadJob::Guard
            }
        }
        TerrainPurpose::Generic => {
            match (squad as usize)
                .wrapping_mul(7)
                .wrapping_add((terrain as usize).wrapping_mul(3))
                % 3
            {
                0 => SquadJob::Guard,
                1 => SquadJob::Patrol,
                _ => SquadJob::Sleep,
            }
        }
    }
}

/// One smart terrain on the simulation board.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SimBoardEntry {
    /// Terrain id in the ALife world (spawn order for [`SimBoard::from_spawn`]).
    pub terrain: TerrainId,
    /// Smart terrain name (config / spawn object name).
    pub name: String,
    /// Purpose of the terrain.
    pub purpose: TerrainPurpose,
    /// Capacity in agents (`0` when unknown, e.g. a spawn-file board).
    pub capacity: u32,
    /// Synthetic / bench terrain (not from the level data).
    pub synthetic: bool,
}

/// Registry of smart terrains with their purpose: the `SimBoard` of the
/// offline ALife (see the module docs).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SimBoard {
    entries: Vec<SimBoardEntry>,
}

/// Summary of a [`SimBoard`] ([`SimBoard::stats`]).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SimBoardStats {
    /// Registered terrains.
    pub terrains: usize,
    /// Terrains with [`TerrainPurpose::Generic`].
    pub generic: usize,
    /// Terrains with [`TerrainPurpose::Trade`].
    pub trade: usize,
    /// Terrains with [`TerrainPurpose::Rest`].
    pub rest: usize,
    /// Terrains with [`TerrainPurpose::Outpost`].
    pub outpost: usize,
    /// Terrains marked synthetic.
    pub synthetic: usize,
    /// Total capacity (agents).
    pub capacity: u32,
}

impl SimBoard {
    /// Empty board.
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers (or updates) a smart terrain. `terrain` is the index in the
    /// board when terrains are registered in id order (the usual case).
    pub fn register(
        &mut self,
        terrain: TerrainId,
        name: &str,
        capacity: u32,
        synthetic: bool,
        purpose: TerrainPurpose,
    ) {
        let entry = SimBoardEntry {
            terrain,
            name: name.to_owned(),
            purpose,
            capacity,
            synthetic,
        };
        if let Some(slot) = self.entries.iter_mut().find(|e| e.terrain == terrain) {
            *slot = entry;
        } else {
            self.entries.push(entry);
        }
    }

    /// Registers a terrain deriving the purpose from its name.
    pub fn register_named(
        &mut self,
        terrain: TerrainId,
        name: &str,
        capacity: u32,
        synthetic: bool,
    ) {
        let purpose = TerrainPurpose::from_name(name);
        self.register(terrain, name, capacity, synthetic, purpose);
    }

    /// Number of registered terrains.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether the board is empty.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Entries in registration order.
    pub fn entries(&self) -> &[SimBoardEntry] {
        &self.entries
    }

    /// One entry by terrain id.
    pub fn entry(&self, terrain: TerrainId) -> Option<&SimBoardEntry> {
        self.entries.get(terrain as usize).filter(|e| e.terrain == terrain).or_else(|| self.entries.iter().find(|e| e.terrain == terrain))
    }

    /// Purpose of a terrain (`Generic` when the terrain is not registered).
    /// Uses the same linear fallback as [`Self::entry`] for boards whose
    /// registration order does not match the terrain ids.
    #[inline]
    pub fn purpose(&self, terrain: TerrainId) -> TerrainPurpose {
        self.entry(terrain)
            .map_or(TerrainPurpose::Generic, |e| e.purpose)
    }

    /// Sets the purpose of a registered terrain; returns `false` when the
    /// terrain is unknown.
    pub fn set_purpose(&mut self, terrain: TerrainId, purpose: TerrainPurpose) -> bool {
        match self.entries.iter_mut().find(|e| e.terrain == terrain) {
            Some(e) => {
                e.purpose = purpose;
                true
            }
            None => false,
        }
    }

    /// Counts and capacity gauge of the board.
    pub fn stats(&self) -> SimBoardStats {
        let mut s = SimBoardStats {
            terrains: self.entries.len(),
            ..SimBoardStats::default()
        };
        for e in &self.entries {
            match e.purpose {
                TerrainPurpose::Generic => s.generic += 1,
                TerrainPurpose::Trade => s.trade += 1,
                TerrainPurpose::Rest => s.rest += 1,
                TerrainPurpose::Outpost => s.outpost += 1,
            }
            if e.synthetic {
                s.synthetic += 1;
            }
            s.capacity = s.capacity.saturating_add(e.capacity);
        }
        s
    }

    /// Builds a board from every `smart_terrain` spawn object of a spawn file
    /// (`level.spawn` or `all.spawn`), in object order; capacity is unknown
    /// (`0`) for spawn-only registrations (the LTX configs carry it, see
    /// [`crate::SmartTerrainDef`]).
    pub fn from_spawn(spawn: &SpawnFile) -> Self {
        Self::from_spawn_objects(&spawn.objects)
    }

    /// Builds a board from a spawn object slice (see [`SimBoard::from_spawn`]).
    pub fn from_spawn_objects(objects: &[SpawnObject]) -> Self {
        let mut board = SimBoard::new();
        for o in objects.iter().filter(|o| o.is_smart_terrain()) {
            let terrain = board.entries.len() as TerrainId;
            board.register_named(terrain, &o.name, 0, false);
        }
        board
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn purposes_derive_from_names() {
        assert_eq!(TerrainPurpose::from_name("esc_bar_base"), TerrainPurpose::Trade);
        assert_eq!(TerrainPurpose::from_name("army_camp"), TerrainPurpose::Rest);
        assert_eq!(TerrainPurpose::from_name("mlz_blokpost"), TerrainPurpose::Outpost);
        assert_eq!(TerrainPurpose::from_name("lx8_smart_terrain"), TerrainPurpose::Generic);
        assert_eq!(TerrainPurpose::from_name("LAGER_north"), TerrainPurpose::Rest);
    }

    #[test]
    fn jobs_are_deterministic_and_bounded() {
        for sq in 0..32u32 {
            for t in 0..8u32 {
                let a = job_for_terrain(TerrainPurpose::Generic, sq, t);
                let b = job_for_terrain(TerrainPurpose::Generic, sq, t);
                assert_eq!(a, b);
                assert!(a != SquadJob::Idle);
                assert_eq!(job_for_terrain(TerrainPurpose::Trade, sq, t), SquadJob::Trade);
                assert_eq!(job_for_terrain(TerrainPurpose::Rest, sq, t), SquadJob::Sleep);
                assert_ne!(job_for_terrain(TerrainPurpose::Outpost, sq, t), SquadJob::Idle);
            }
        }
        for job in SquadJob::ALL {
            assert_eq!(SquadJob::from_index(job.index()), Some(job));
            assert!(!job.name().is_empty());
            assert!(job.dwell_factor() > 0.0);
        }
    }

    #[test]
    fn board_registers_and_summarises() {
        let mut board = SimBoard::new();
        board.register_named(0, "t0_bar", 4, false);
        board.register_named(1, "t1_camp", 6, false);
        board.register_named(2, "t2_post", 2, true);
        board.register_named(3, "t3_point", 8, false);
        assert_eq!(board.len(), 4);
        assert_eq!(board.purpose(0), TerrainPurpose::Trade);
        assert_eq!(board.purpose(1), TerrainPurpose::Rest);
        assert_eq!(board.purpose(2), TerrainPurpose::Outpost);
        assert_eq!(board.purpose(3), TerrainPurpose::Generic);
        assert_eq!(board.purpose(99), TerrainPurpose::Generic);
        let s = board.stats();
        assert_eq!((s.terrains, s.trade, s.rest, s.outpost, s.generic), (4, 1, 1, 1, 1));
        assert_eq!(s.synthetic, 1);
        assert_eq!(s.capacity, 20);
        assert!(board.set_purpose(3, TerrainPurpose::Rest));
        assert_eq!(board.purpose(3), TerrainPurpose::Rest);
        assert!(!board.set_purpose(99, TerrainPurpose::Rest));
    }
}
