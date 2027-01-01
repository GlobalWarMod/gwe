//! Immutable published versions of the world for render-side readers
//! (plan 62 §4 T2).
//!
//! Detail tramplers and NPC animation read this version (plan 62 MT5).
//!
//! # Contract
//!
//! * After each owner tick (or frame in synchronous mode), the owner
//!   of the world publishes a complete [`WorldView`] — the header
//!   (`epoch`, `tick`, `seq`, `alpha`) plus the per-agent pair of completed
//!   snapshots (plan 57 L2/T1) the readers consume.
//! * Readers of this store only touch a published [`WorldView`].
//!   A version is never modified after publication: the next one is
//!   written into a free buffer of the bounded store.
//! * A slow consumer may pin a published version ([`WorldViewReader::pin`]):
//!   its buffer stays untouched. A publication that finds no free slot is
//!   skipped (`skipped()`), and the next accepted publication starts a new
//!   history (`WorldHeader::discontinuity`).
//! * A skipped simulation tick (or a new epoch) sets `discontinuity`: readers
//!   snap to the current pose instead of interpolating between two
//!   non-adjacent poses.
//! * Teleport / recovery / respawn / snapshot restore bump the agent's motion
//!   epoch; the published [`AgentView::history_reset`] tells the reader to drop
//!   its interpolation history for that agent.
//!
//! The owner copies pose pairs, physics centres and combat signals only.

#![allow(dead_code)] // the reader side is wired incrementally (plan 62 §4 T2)

use gwe_headless::sim::{AgentSnapshotPair, WorldSim};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

/// Read-only view of one simulation agent at one published world version.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct AgentView {
    /// Agent index inside the world (`WorldSim::agent_position` index).
    pub index: u32,
    /// Stable (ID, generation) within the enclosing world epoch.
    pub identity: (u32, u32),
    /// Committed motion used for animation and interpolation.
    pub pair: AgentSnapshotPair,
    /// Physics capsule used by visibility selection before interpolation.
    pub capsule: Option<gwe_physics::Vec3>,
    /// ECS position used by cutaway and headless trample, distinct from interpolation.
    pub ecs_center: Option<glam::Vec3>,
    pub alive: bool,
    /// The living NPC is incapacitated and awaiting treatment or recovery.
    pub downed: bool,
    pub community: u8,
    pub hostile_to_player: bool,
    pub grounded: bool,
    pub air_since_tick: Option<u64>,
    /// Authoritative vertical velocity at the current snapshot (m/s).
    pub vertical_speed: f32,
    pub swimming: bool,
    /// Ticks since lethal damage, saturated for restored corpses.
    pub death_age: u32,
    /// Active combat reload interval in completed ticks, with an exclusive end.
    pub reload_window: Option<(u64, u64)>,
    pub cover_pose: Option<gwe_configs::cover_profiles::CoverPose>,
    pub hp: f32,
    pub ammo: u32,
    pub last_shot_tick: Option<u64>,
    pub aiming: bool,
    /// `true` when the interpolation history of this agent must be dropped at
    /// this version: the world skipped a tick / changed epoch, the agent's
    /// motion epoch changed, or its snapshot pair is not two adjacent ticks.
    pub history_reset: bool,
}

type History = Option<((u32, u32), u32)>;

pub(crate) fn equipment_enabled(alife: bool) -> bool {
    match std::env::var("GWE_LIVE_NPC_GRIP").as_deref() {
        Ok("0") => false,
        Ok("1") => true,
        _ => alife,
    }
}

fn inspection_weapon() -> Option<String> {
    std::env::var("GWE_LIVE_NPC_FIXTURE_WEAPON")
        .ok()
        .filter(|id| live_npc_grip_enabled() && id.starts_with("wpn_"))
}

pub(crate) fn live_npc_grip_enabled() -> bool {
    std::env::var("GWE_LIVE_NPC_GRIP").as_deref() == Ok("1")
}

// Keep only the newest contact per NPC for short publication hiccups.
const NPC_CONTACT_MAX_AGE: u64 = 6;
// Approximate the contact cadence from achieved path at every animation LOD.
const NPC_STEP_METRES: f32 = 0.75;
pub(crate) const NPC_STEP_RADIUS: f32 = 12.0;
const NPC_MATERIAL_PROBES_PER_PUBLICATION: usize = 8;

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct NpcContact {
    index: u32,
    pub tick: u64,
    pub position: [f32; 3],
    pub speed: f32,
    pub material: Option<u16>,
    /// The controller's cached support at the crossing.
    pub feet: Option<[f32; 3]>,
    pub yaw: f32,
    pub right: bool,
}

impl NpcContact {
    pub(crate) fn audible_distance_sq(&self, listener: glam::Vec3) -> Option<f32> {
        let distance_sq = listener.distance_squared(glam::Vec3::from_array(self.position));
        (distance_sq < NPC_STEP_RADIUS * NPC_STEP_RADIUS).then_some(distance_sq)
    }
}

fn collect_npc_contacts(
    view: &mut WorldView,
    previous: Option<&WorldView>,
    scratch: &mut Vec<Vec<NpcContact>>,
    listener: Option<[f32; 3]>,
    mut material_at_contact: impl FnMut(usize) -> Option<u16>,
) {
    let _zone = gwe_profiler::zone!("world_view/npc_contacts");
    let tick = view.header.tick;
    let previous = previous.filter(|old| {
        old.header.epoch == view.header.epoch && tick >= old.header.tick
    });
    let old_contacts = previous.into_iter().flat_map(|old| old.npc_contacts.iter());
    let tick_advanced = previous.is_none_or(|old| old.header.tick < tick);
    let short_gap = previous.is_some_and(|old| (2..=NPC_CONTACT_MAX_AGE).contains(&(tick - old.header.tick)));
    view.npc_contacts.clear();
    // Same-tick presentation republishes alpha. Only visit rows with a queued contact.
    if !tick_advanced {
        for contact in old_contacts {
            let Some((old, row)) = previous.and_then(|old| {
                old.agent(contact.index as usize).zip(view.agent(contact.index as usize))
            }) else {
                continue;
            };
            if row.alive && row.grounded && row.identity == old.identity && row.pair.epoch == old.pair.epoch {
                view.npc_contacts.push(*contact);
            }
        }
        gwe_profiler::plot("world_view/npc_contact_material_queries", 0.0);
        return;
    }

    gather_contact_batches(view, previous, scratch, tick, short_gap);

    // Probe only new crossings. Merging ranges before ranking keeps
    // equal distances in slot order and shares one global probe budget.
    let Some(listener) = listener.map(glam::Vec3::from_array) else { return };
    let mut probes = [(f32::INFINITY, 0); NPC_MATERIAL_PROBES_PER_PUBLICATION];
    for (index, contact) in view.npc_contacts.iter().enumerate() {
        if contact.tick != tick {
            continue;
        }
        if let Some(distance_sq) = contact.audible_distance_sq(listener) {
            let rank = probes.partition_point(|probe| probe.0 <= distance_sq);
            if rank < probes.len() {
                probes.copy_within(rank..NPC_MATERIAL_PROBES_PER_PUBLICATION - 1, rank + 1);
                probes[rank] = (distance_sq, index);
            }
        }
    }
    let count = probes.partition_point(|probe| probe.0.is_finite());
    if count > 0 {
        let _zone = gwe_profiler::zone!("world_view/npc_contact_materials");
        for &(_, index) in &probes[..count] {
            let contact = &mut view.npc_contacts[index];
            contact.material = material_at_contact(contact.index as usize);
        }
    }
    gwe_profiler::plot("world_view/npc_contact_material_queries", count as f64);
}

fn gather_contact_batches(
    view: &mut WorldView,
    previous: Option<&WorldView>,
    scratch: &mut Vec<Vec<NpcContact>>,
    tick: u64,
    short_gap: bool,
) {
    // Split only an advancing publication. Reused buffers are owned by
    // the publisher, never by a pinned view. Each range starts at the
    // previous contact for its first *slot*, not its packed row offset.
    let n = view.agents.len();
    let collect = |rows: &[AgentView], out: &mut Vec<NpcContact>| {
        collect_contact_rows(rows, previous, tick, short_gap, out);
    };
    if n < 8192 || rayon::current_num_threads() < 2 {
        collect(&view.agents, &mut view.npc_contacts);
        return;
    }
    let size = n.div_ceil((rayon::current_num_threads() + 1).min(16)).max(1024);
    let count = n.div_ceil(size);
    if scratch.len() < count {
        scratch.resize_with(count, Vec::new);
    }
    let (own, tail) = view.agents.split_at(size);
    let ranges = &mut scratch[..count - 1];
    rayon::in_place_scope(|scope| {
        let collect = &collect;
        for (rows, out) in tail.chunks(size).zip(ranges.iter_mut()) {
            scope.spawn(move |_| {
                let _z = gwe_profiler::tracy_zone!(rayon, "worker/mt6/npc_contacts");
                out.clear();
                collect(rows, out);
            });
        }
        collect(own, &mut view.npc_contacts);
    });
    for contacts in ranges {
        view.npc_contacts.extend_from_slice(contacts);
    }
}

fn collect_contact_rows(
    rows: &[AgentView],
    previous: Option<&WorldView>,
    tick: u64,
    short_gap: bool,
    out: &mut Vec<NpcContact>,
) {
    let Some(first) = rows.first() else { return };
    let prior = previous.map_or(&[][..], |v| v.npc_contacts.as_slice());
    let start = prior.partition_point(|c| c.index < first.index);
    let mut old_contacts = prior[start..].iter().peekable();
    for row in rows {
        if !row.alive || !row.grounded {
            continue;
        }
        let pair = &row.pair;
        let pos = pair.curr.position;
        while old_contacts.peek().is_some_and(|contact| contact.index < row.index) {
            old_contacts.next();
        }
        let retained = old_contacts.next_if(|contact| contact.index == row.index)
            .filter(|contact| tick - contact.tick <= NPC_CONTACT_MAX_AGE);
        let moving = pair.curr.tick == tick && pair.prev.tick.checked_add(1) == Some(tick)
            && pair.actual_speed.is_finite() && pair.actual_speed >= 0.25
            && pos.is_finite() && pair.curr.path.is_finite();
        let old = if (short_gap && moving) || retained.is_some() {
            previous.and_then(|old| old.agent(row.index as usize))
                .filter(|old| old.alive && old.grounded && old.identity == row.identity && old.pair.epoch == pair.epoch)
        } else {
            None
        };
        // A short gap can hide a crossing from the last adjacent pair.
        // Recover at most one contact at the current, supported position.
        let before = if short_gap {
            old.filter(|old| Some(old.pair.curr.tick) == previous.map(|view| view.header.tick))
                .map_or(pair.prev.path, |old| old.pair.curr.path)
        } else {
            pair.prev.path
        };
        if moving && before.is_finite()
            && (before / NPC_STEP_METRES).floor() < (pair.curr.path / NPC_STEP_METRES).floor()
        {
            out.push(NpcContact {
                index: row.index,
                tick,
                position: pos.to_array(),
                speed: pair.actual_speed,
                material: None,
                feet: None,
                yaw: pair.curr.yaw,
                right: (pair.curr.path / NPC_STEP_METRES).floor() as u64 % 2 == 1,
            });
        } else if let Some(contact) = retained.filter(|_| old.is_some()) {
            out.push(*contact);
        }
    }
}

#[inline]
fn sample(
    history: &mut History,
    index: usize,
    row: Option<AgentView>,
    discontinuity: bool,
) -> Option<AgentView> {
    let Some(mut view) = row else {
        *history = None;
        return None;
    };
    let key = (view.identity, view.pair.epoch);
    let changed = history.replace(key) != Some(key);
    let pair_adjacent = view.pair.prev.tick == view.pair.curr.tick
        || view.pair.prev.tick.checked_add(1) == Some(view.pair.curr.tick);
    view.index = index as u32;
    view.history_reset = discontinuity || changed || !pair_adjacent;
    Some(view)
}

// When a reused buffer was sparse, count live slots before gathering.
// The immutable world guarantees the same presence for both passes.
// Assign disjoint packed slices in slot order, preserving per-slot history.
fn gather_sparse(
    agents: &mut Vec<AgentView>,
    history: &mut [History],
    chunk: usize,
    discontinuity: bool,
    present: impl Fn(usize) -> bool + Sync,
    read: impl Fn(usize) -> Option<AgentView> + Sync,
) {
    use rayon::prelude::*;

    let _z = gwe_profiler::tracy_zone!("mt6/publish_sparse");
    let counts: Vec<usize> = (0..history.len().div_ceil(chunk))
        .into_par_iter()
        .map(|batch| {
            let _z = gwe_profiler::tracy_zone!(rayon, "worker/mt6/count_present");
            let start = batch * chunk;
            (start..(start + chunk).min(history.len()))
                .filter(|&i| present(i))
                .count()
        })
        .collect();
    agents.resize(counts.iter().sum(), AgentView::default());
    rayon::in_place_scope(|scope| {
        let read = &read;
        let mut tail = agents.as_mut_slice();
        for (batch, (keys, count)) in history.chunks_mut(chunk).zip(counts).enumerate() {
            let (dst, rest) = tail.split_at_mut(count);
            tail = rest;
            scope.spawn(move |_| {
                let _z = gwe_profiler::tracy_zone!(rayon, "worker/mt6/publish");
                let mut written = 0;
                for (offset, key) in keys.iter_mut().enumerate() {
                    let i = batch * chunk + offset;
                    if let Some(view) = sample(key, i, read(i), discontinuity) {
                        dst[written] = view;
                        written += 1;
                    }
                }
                assert_eq!(written, count);
            });
        }
    });
}

fn gather(
    agents: &mut Vec<AgentView>,
    history: &mut [History],
    discontinuity: bool,
    present: impl Fn(usize) -> bool + Sync,
    read: impl Fn(usize) -> Option<AgentView> + Sync,
) {
    if history.len() < 8192 || rayon::current_num_threads() < 2 {
        gather_serial(agents, history, discontinuity, read);
        return;
    }
    // Give the publisher one range. Balance the rest into up to two
    // ranges per worker, keeping tasks bounded even on a narrow pool.
    let lanes = rayon::current_num_threads();
    let chunk = history.len().div_ceil(2 * lanes + 1).clamp(512, 2048);
    if agents.len() < history.len() && agents.capacity() >= history.len() {
        gather_sparse(agents, history, chunk, discontinuity, present, read);
        return;
    }
    // One writer per output row and history slot. Keep the three reusable
    // buffers dense in the common case. A removed slot only needs a compact
    // pass after all writers return. Index MAX cannot be a simulation slot.
    agents.resize(history.len(), AgentView::default());
    let mut missing = AtomicBool::new(false);
    let fill = |(batch, (dst, keys)): (usize, (&mut [AgentView], &mut [History]))| {
        let mut holes = false;
        for (offset, (row, key)) in dst.iter_mut().zip(keys).enumerate() {
            let i = batch * chunk + offset;
            if let Some(view) = sample(key, i, read(i), discontinuity) {
                *row = view;
            } else {
                row.index = u32::MAX;
                holes = true;
            }
        }
        if holes {
            missing.store(true, Ordering::Relaxed);
        }
    };
    // From outside the pool each spawn hits the shared injection queue.
    // Send pairs together and split locally, where an idle worker can
    // steal the second half. Keep the publisher working during the join.
    rayon::in_place_scope(|scope| {
        let mut ranges = agents
            .chunks_mut(chunk)
            .zip(history.chunks_mut(chunk))
            .enumerate();
        let own = ranges.next().unwrap();
        let fill = &fill;
        while let Some(left) = ranges.next() {
            let right = ranges.next();
            scope.spawn(move |_| {
                let run = |range| {
                    let _z = gwe_profiler::tracy_zone!(rayon, "worker/mt6/publish");
                    fill(range);
                };
                if let Some(right) = right {
                    rayon::join(|| run(left), || run(right));
                } else {
                    run(left);
                }
            });
        }
        let _z = gwe_profiler::tracy_zone!("mt6/publish_local");
        fill(own);
    });
    if *missing.get_mut() {
        agents.retain(|a| a.index != u32::MAX);
    }
}

fn gather_serial(
    agents: &mut Vec<AgentView>,
    history: &mut [History],
    discontinuity: bool,
    mut read: impl FnMut(usize) -> Option<AgentView>,
) {
    agents.clear();
    agents.reserve(history.len());
    for (i, key) in history.iter_mut().enumerate() {
        if let Some(view) = sample(key, i, read(i), discontinuity) {
            agents.push(view);
        }
    }
}

/// Identity of one published world version.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct WorldHeader {
    /// World epoch: bumped by the world-change barrier and by a map load.
    pub epoch: u64,
    /// Completed simulation tick of this version.
    pub tick: u64,
    /// Publication sequence number (monotonic per process).
    pub seq: u64,
    /// Interpolation factor of this version (`0..1`).
    pub alpha: f32,
    pub dt: f32,
    pub combat: bool,
    /// Occupied and vacant slots. Remote actors start after this range.
    pub slots: usize,
    /// `true` when this version neither repeats nor immediately follows the
    /// previous tick inside the same epoch (first version, skipped tick,
    /// new epoch or a publication skipped while a reader held the buffer):
    /// readers must snap, not interpolate across the gap.
    pub discontinuity: bool,
}

/// Immutable published version of the world.
#[derive(Clone, Debug, Default)]
pub struct WorldView {
    header: WorldHeader,
    captured_at: Option<Instant>,
    agents: Vec<AgentView>,
    npc_contacts: Vec<NpcContact>,
    weapon_ids: Vec<u32>,
    weapon_names: Arc<Vec<Arc<str>>>,
    squad_reports: Vec<gwe_headless::sim::SquadReport>,
    lit_campfires: Vec<gwe_headless::sim::CampfireView>,
}

impl WorldView {
    /// Header (`epoch` / `tick` / `seq` / `alpha` / `discontinuity`) of this
    /// version.
    pub fn header(&self) -> WorldHeader {
        self.header
    }

    pub(crate) fn squad_reports(&self) -> &[gwe_headless::sim::SquadReport] {
        &self.squad_reports
    }

    pub(crate) fn lit_campfires(&self) -> &[gwe_headless::sim::CampfireView] {
        &self.lit_campfires
    }

    /// Owner-side timestamp taken before copying a completed tick.
    pub fn captured_at(&self) -> Option<Instant> {
        self.captured_at
    }

    /// Number of present agents. Iterate with agents() because slots can be sparse.
    pub fn agent_count(&self) -> usize {
        self.agents.len()
    }

    /// Agent `index` of this version (`None` when the index is out of range).
    pub fn agent(&self, index: usize) -> Option<&AgentView> {
        let key = u32::try_from(index).ok()?;
        if let Some(view) = self.agents.get(index).filter(|a| a.index == key) {
            return Some(view);
        }
        let offset = self.agents.binary_search_by_key(&key, |a| a.index).ok()?;
        self.agents.get(offset)
    }

    /// Capsule-centre position of agent `index` at the current snapshot of
    /// this version (what the tramplers / cutaway targets read).
    pub fn agent_position(&self, index: usize) -> Option<[f32; 3]> {
        self.agent(index).map(|a| a.pair.curr.position.to_array())
    }

    /// All agents of this version.
    pub fn agents(&self) -> &[AgentView] {
        &self.agents
    }

    pub(crate) fn npc_weapon_section(&self, index: usize) -> Option<&str> {
        let id = self.weapon_ids.get(index)?.checked_sub(1)? as usize;
        self.weapon_names.get(id).map(AsRef::as_ref)
    }

    pub(crate) fn npc_contacts(&self) -> &[NpcContact] {
        &self.npc_contacts
    }
}

/// Render-side projection of the network replica. It has no local simulation
/// owner and is only supplied to NPC presentation and its diagnostics.
#[derive(Default)]
pub(crate) struct RemoteNpcWorld {
    view: WorldView,
    previous: Vec<AgentView>,
    weapon_sections: HashMap<u64, u32>,
    fixture_weapon: u32,
    initialized: bool,
}

/// The animator replays missing ticks up to prev, then advances once to curr.
/// A network publication can span multiple simulation steps.
fn remote_previous(
    old: gwe_headless::sim::AgentTickSnapshot,
    curr: gwe_headless::sim::AgentTickSnapshot,
) -> gwe_headless::sim::AgentTickSnapshot {
    let ticks = curr.tick.saturating_sub(old.tick);
    if ticks <= 1 {
        return old;
    }
    let fraction = 1.0 / ticks as f32;
    let angle = old.yaw - curr.yaw;
    let angle = if angle.abs() <= std::f32::consts::PI {
        angle
    } else {
        angle - std::f32::consts::TAU.copysign(angle)
    };
    gwe_headless::sim::AgentTickSnapshot {
        tick: curr.tick - 1,
        position: curr.position + (old.position - curr.position) * fraction,
        path: curr.path + (old.path - curr.path) * fraction,
        yaw: curr.yaw + angle * fraction,
    }
}

impl RemoteNpcWorld {
    pub(crate) fn new(root: &str, equipped: bool) -> Self {
        let mut world = Self::default();
        // Build the dictionary during startup, never on a snapshot's render frame.
        if equipped {
            world.load_weapon_sections(std::path::Path::new(root));
        }
        world
    }

    fn load_weapon_sections(&mut self, root: &std::path::Path) {
        use gwe_net_session::net_app::fnv1a64;
        let configs = gwe_configs::ConfigDb::load(&root);
        let mut names = Vec::new();
        for section in configs.section_names().into_iter().filter(|name| name.starts_with("wpn_")) {
            names.push(Arc::from(section));
            self.weapon_sections.insert(fnv1a64(section.as_bytes()), names.len() as u32);
        }
        if let Some(section) = inspection_weapon() {
            names.push(Arc::from(section));
            self.fixture_weapon = names.len() as u32;
        }
        self.view.weapon_names = Arc::new(names);
    }

    pub(crate) fn update(
        &mut self,
        session: Option<&gwe_net_session::net_app::NetSession>,
    ) -> Option<&WorldView> {
        use gwe_net_session::net_app::NetRole;
        let session = session.filter(|session| session.role() == NetRole::Client)?;
        if !session.is_connected() || session.travel_target().is_some() {
            self.initialized = false;
            self.view.agents.clear();
            self.view.weapon_ids.clear();
            self.view.header = WorldHeader::default();
            return Some(&self.view);
        }
        let epoch = session.remote_npc_epoch();
        let tick = session.replicated_tick().raw();
        if self.initialized && self.view.header.epoch == epoch && self.view.header.tick == tick {
            return Some(&self.view);
        }
        let reset = !self.initialized || self.view.header.epoch != epoch
            || tick < self.view.header.tick;
        self.initialized = true;
        std::mem::swap(&mut self.view.agents, &mut self.previous);
        self.view.agents.clear();
        self.view.weapon_ids.clear();
        for npc in session.remote_npcs() {
            let weapon = if !npc.alive {
                0
            } else if npc.weapon == 0 {
                self.fixture_weapon
            } else {
                self.weapon_sections.get(&npc.weapon).copied().unwrap_or(0)
            };
            if weapon != 0 {
                let index = npc.slot as usize;
                if self.view.weapon_ids.len() <= index {
                    self.view.weapon_ids.resize(index + 1, 0);
                }
                self.view.weapon_ids[index] = weapon;
            }
            let position = gwe_physics::Vec3::new(npc.position[0], npc.position[1], npc.position[2]);
            let speed = npc.velocity[0].hypot(npc.velocity[2]);
            let identity = (npc.slot, npc.generation);
            let previous = if reset {
                None
            } else {
                self.previous.binary_search_by_key(&npc.slot, |agent| agent.index).ok()
                    .map(|i| &self.previous[i])
                    .filter(|agent| agent.identity == identity && agent.pair.epoch == npc.motion_epoch)
            };
            let path = previous.map_or(0.0, |agent| {
                let old = agent.pair.curr;
                let distance = (position.x - old.position.x).hypot(position.z - old.position.z);
                old.path + distance
            });
            let curr = gwe_headless::sim::AgentTickSnapshot {
                position,
                yaw: npc.yaw,
                tick: npc.tick,
                path,
            };
            self.view.agents.push(AgentView {
                index: npc.slot,
                identity,
                pair: AgentSnapshotPair {
                    prev: previous.map_or(curr, |agent| remote_previous(agent.pair.curr, curr)),
                    curr,
                    actual_speed: speed,
                    intent_speed: speed,
                    intent: speed > 0.05,
                    epoch: npc.motion_epoch,
                    ..Default::default()
                },
                capsule: Some(position),
                alive: npc.alive,
                grounded: npc.grounded,
                air_since_tick: npc.air_since_tick,
                vertical_speed: npc.velocity[1],
                swimming: npc.swimming,
                downed: npc.downed,
                death_age: if npc.alive { 0 } else {
                    npc.death_tick.and_then(|start| tick.checked_sub(start))
                        .and_then(|age| u32::try_from(age).ok()).unwrap_or(u32::MAX)
                },
                aiming: npc.aiming,
                ammo: npc.ammo,
                last_shot_tick: npc.last_shot_tick,
                hp: npc.hp,
                reload_window: npc.reload_window,
                cover_pose: npc.cover,
                history_reset: previous.is_none(),
                ..Default::default()
            });
        }
        self.view.agents.sort_unstable_by_key(|agent| agent.index);
        let slots = self.view.agents.last().map_or(0, |agent| agent.index as usize + 1);
        self.view.header = WorldHeader {
            epoch,
            tick,
            seq: self.view.header.seq + 1,
            alpha: 1.0,
            dt: 1.0 / 60.0,
            combat: true,
            slots,
            discontinuity: reset,
        };
        self.view.captured_at = Some(Instant::now());
        Some(&self.view)
    }
}

/// The lock protects only the published pointer. Readers can keep a version
/// across threads without holding a lock during rendering or interpolation.
#[derive(Clone, Debug, Default)]
pub struct WorldViewReader(Arc<Mutex<Option<Arc<WorldView>>>>);

impl WorldViewReader {
    /// An epoch fence prevents an old request from consuming the new world.
    pub fn pin(&self, epoch: u64) -> Option<Arc<WorldView>> {
        self.0
            .lock()
            .unwrap()
            .as_ref()
            .filter(|v| v.header.epoch == epoch)
            .cloned()
    }
}

/// Single writer. Two buffers suffice in the synchronous path. A third
/// buffer permits continued publication while an older version is pinned.
/// No agent buffer is allocated when all three slots are occupied.
#[derive(Debug)]
pub struct WorldViewStore {
    slots: [Arc<WorldView>; 3],
    published: Option<usize>,
    previous: Option<usize>,
    empty: WorldView,
    reader: WorldViewReader,
    epoch: u64,
    seq: u64,
    last_tick: Option<u64>,
    // Kept by source slot. None means the slot was absent last publication.
    history: Vec<History>,
    contact_ranges: Vec<Vec<NpcContact>>,
    weapon_ids: HashMap<Arc<str>, u32>,
    weapon_names: Arc<Vec<Arc<str>>>,
    pub(crate) publish_weapons: bool,
    // Render-only equipment for detached combat fixtures. Never replace
    // real ALife equipment or alter the weapon used by the simulation.
    inspection_weapon: Option<String>,
    skipped: u64,
    /// The next accepted publication starts a new history (a publication was
    /// skipped or the epoch changed).
    history_break: bool,
}

impl WorldViewStore {
    /// Creates a store for world `epoch` (start with `1`).
    pub fn new(epoch: u64) -> Self {
        Self {
            slots: std::array::from_fn(|_| Arc::new(WorldView::default())),
            published: None,
            previous: None,
            empty: WorldView {
                header: WorldHeader {
                    epoch,
                    ..Default::default()
                },
                ..Default::default()
            },
            reader: WorldViewReader::default(),
            epoch,
            seq: 0,
            last_tick: None,
            history: Vec::new(),
            contact_ranges: Vec::new(),
            weapon_ids: HashMap::new(),
            weapon_names: Arc::default(),
            publish_weapons: live_npc_grip_enabled(),
            inspection_weapon: inspection_weapon(),
            skipped: 0,
            history_break: true,
        }
    }

    pub fn reader(&self) -> WorldViewReader {
        self.reader.clone()
    }

    /// Current world epoch of the store.
    pub fn epoch(&self) -> u64 {
        self.epoch
    }

    /// Sequence number of the last accepted publication (`0` before the first).
    pub fn seq(&self) -> u64 {
        self.seq
    }

    /// Number of publications skipped because a reader held the buffer.
    pub fn skipped(&self) -> u64 {
        self.skipped
    }

    /// The published (current) version.
    pub fn published(&self) -> &WorldView {
        self.published
            .map_or(&self.empty, |i| self.slots[i].as_ref())
    }

    pub fn previous(&self) -> &WorldView {
        self.previous
            .map_or(&self.empty, |i| self.slots[i].as_ref())
    }

    /// Revoke the old publication. Outstanding pins remain valid until
    /// released. Even with all slots pinned, readers see no stale agents.
    pub fn begin_epoch(&mut self, epoch: u64) {
        *self.reader.0.lock().unwrap() = None;
        self.epoch = epoch;
        self.last_tick = None;
        self.history.clear();
        self.weapon_ids.clear();
        self.weapon_names = Arc::default();
        self.history_break = true;
        self.empty.header = WorldHeader {
            epoch,
            seq: self.seq,
            ..Default::default()
        };
        self.previous = None;
        self.published = None;
    }

    /// Publishes the version at `tick` with interpolation factor `alpha`, built
    /// from `count` agent views supplied by `agent`.
    ///
    /// Returns the published version, or the unchanged current version when a
    /// reader holds the buffer (the publication is skipped and counted).
    #[cfg(test)]
    pub fn publish<F>(&mut self, tick: u64, alpha: f32, count: usize, agent: F) -> &WorldView
    where
        F: FnMut(usize) -> Option<AgentView>,
    {
        self.publish_version(tick, alpha, count, None, None, |dst, keys, reset| {
            gather_serial(dst, keys, reset, agent)
        })
    }

    fn publish_version<F>(
        &mut self,
        tick: u64,
        alpha: f32,
        count: usize,
        sim: Option<&WorldSim>,
        listener: Option<[f32; 3]>,
        fill: F,
    ) -> &WorldView
    where
        F: FnOnce(&mut Vec<AgentView>, &mut [History], bool),
    {
        let current = self.published;
        let previous = current.map(|i| self.slots[i].clone());
        let free = self.slots.iter_mut().enumerate().find_map(|(i, slot)| {
            if Some(i) == current {
                return None;
            }
            Arc::get_mut(slot).map(|view| (i, view))
        });
        let Some((next, slot)) = free else {
            self.skipped += 1;
            self.history_break = true;
            gwe_profiler::plot("world_view/skipped_total", self.skipped as f64);
            return self.published();
        };
        slot.captured_at = Some(Instant::now());
        let alpha = if alpha.is_finite() {
            alpha.clamp(0.0, 1.0)
        } else {
            0.0
        };
        let discontinuity = self.history_break
            || match self.last_tick {
                Some(prev) => tick != prev && prev.checked_add(1) != Some(tick),
                None => true,
            };
        self.history_break = false;
        self.seq += 1;
        let seq = self.seq;
        let epoch = self.epoch;
        self.last_tick = Some(tick);

        let history_grows = self.history.capacity() < count;
        self.history.resize(count, None);
        let agents_grow = slot.agents.capacity() < count;
        fill(&mut slot.agents, &mut self.history, discontinuity);
        slot.weapon_ids.clear();
        if let Some(sim) = sim.filter(|_| self.publish_weapons) {
            for agent in &slot.agents {
                if !agent.alive {
                    continue;
                }
                let index = agent.index as usize;
                let Some(name) = sim.npc_weapon_section(index).or(self.inspection_weapon.as_deref()) else {
                    continue;
                };
                if slot.weapon_ids.is_empty() {
                    slot.weapon_ids.resize(count, 0);
                }
                let id = if let Some(&id) = self.weapon_ids.get(name) {
                    id
                } else {
                    let name: Arc<str> = Arc::from(name);
                    let names = Arc::make_mut(&mut self.weapon_names);
                    names.push(name.clone());
                    let id = names.len() as u32;
                    self.weapon_ids.insert(name, id);
                    id
                };
                slot.weapon_ids[index] = id;
            }
        }
        slot.weapon_names = self.weapon_names.clone();
        slot.squad_reports.clear();
        slot.lit_campfires.clear();
        if let Some(sim) = sim {
            // WorldView is the local campaign owner publication. Network peers
            // use their own authenticated replication path.
            sim.squad_reports(0, &mut slot.squad_reports);
            slot.lit_campfires.extend(sim.lit_campfires());
        }
        gwe_profiler::plot(
            "world_view/buffer_growths",
            (usize::from(history_grows) + usize::from(agents_grow)) as f64,
        );
        slot.header = WorldHeader {
            epoch,
            tick,
            seq,
            alpha,
            dt: sim.map_or(0.0, |sim| sim.dt),
            combat: sim.is_some_and(WorldSim::combat_enabled),
            slots: count,
            discontinuity,
        };
        collect_npc_contacts(slot, previous.as_deref(), &mut self.contact_ranges, listener, |index| {
            sim.and_then(|sim| sim.character_step_material(index))
        });
        if let Some(sim) = sim.filter(|_| {
            previous.as_ref().is_none_or(|old| old.header.tick != tick)
        }) {
            for contact in slot.npc_contacts.iter_mut().filter(|contact| contact.tick == tick) {
                contact.feet = sim
                    .character_step_position(contact.index as usize)
                    .map(|feet| feet.to_array());
            }
        }
        gwe_profiler::plot(
            "world_view/payload_bytes",
            (std::mem::size_of::<WorldHeader>()
                + std::mem::size_of_val(slot.agents.as_slice())
                + std::mem::size_of_val(slot.weapon_ids.as_slice())
                + std::mem::size_of_val(slot.npc_contacts.as_slice())) as f64,
        );
        self.previous = self.published.replace(next);
        *self.reader.0.lock().unwrap() = Some(self.slots[next].clone());
        self.published()
    }

    /// Gather all local NPC animation and visibility inputs after the tick.
    pub fn publish_world(&mut self, sim: &WorldSim, alpha: f32) -> &WorldView {
        self.publish_world_with_listener(sim, alpha, None)
    }

    /// Gather the world and sample materials for new contacts near the listener.
    pub fn publish_world_with_listener(
        &mut self,
        sim: &WorldSim,
        alpha: f32,
        listener: Option<[f32; 3]>,
    ) -> &WorldView {
        let _z = gwe_profiler::zone!("sim/publish_world");
        let tick = sim.tick;
        let count = sim.agent_count();
        let combat = sim.combat_enabled();
        self.publish_version(tick, alpha, count, Some(sim), listener, |dst, keys, reset| {
            let read = |index| {
                // A removed slot has no snapshot pair.
                let pair = sim.agent_snapshot_pair(index)?;
                Some(AgentView {
                    index: index as u32,
                    identity: sim.agent_identity(index)?,
                    pair,
                    capsule: sim.character_position(index),
                    ecs_center: sim.agent_position(index),
                    alive: sim.agent_alive(index),
                    downed: sim.agent_downed(index),
                    community: super::live_dialog::community_code(sim.agent_squad(index)
                        .and_then(|id|sim.alife()?.world.squad(id))
                        .map(|s|s.faction.as_str())),
                    hostile_to_player: combat && sim.is_hostile_to_player(index),
                    grounded: sim.character_supported(index),
                    air_since_tick: sim.agent_air_since_tick(index),
                    vertical_speed: sim.agent_velocity(index).map_or(0.0, |velocity| velocity.y),
                    swimming: sim.npc_swimming(index),
                    death_age: sim.agent_death_age(index),
                    reload_window: if combat { sim.agent_reload_window(index) } else { None },
                    cover_pose: sim.agent_cover_pose(index),
                    hp: sim.agent_hp(index),
                    ammo: if combat { sim.agent_ammo(index) } else { 0 },
                    last_shot_tick: if combat { sim.agent_last_shot_tick(index) } else { None },
                    aiming: combat && sim.agent_combat_target(index).is_some(),
                    history_reset: false,
                })
            };
            gather(dst, keys, reset, |i| !sim.agent_removed(i), read)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remote_shot_replay_includes_intermediate_ticks_across_yaw_wrap() {
        let mut old = agent_view(9, 10, 0., 1).pair.curr;
        old.yaw = 3.13;
        old.path = 4.;
        let mut curr = old;
        curr.tick = 13;
        curr.position.x += 3.;
        curr.path += 3.;
        curr.yaw = -3.13;
        let prev = remote_previous(old, curr);
        assert_eq!(prev.tick, 12);
        assert_eq!(prev.path, 6.);
        assert!((prev.position.x - old.position.x - 2.).abs() < 0.0001);
        assert!((prev.yaw - curr.yaw).abs() < 0.01);
        assert_eq!(remote_previous(prev, curr).tick, prev.tick);
    }

    fn agent_view(prev_tick: u64, tick: u64, x: f32, epoch: u32) -> AgentView {
        AgentView {
            index: 0,
            identity: (7, 0),
            pair: AgentSnapshotPair {
                prev: gwe_headless::sim::AgentTickSnapshot {
                    tick: prev_tick,
                    position: gwe_physics::Vec3::new(x - 1.0, 0., 0.),
                    ..Default::default()
                },
                curr: gwe_headless::sim::AgentTickSnapshot {
                    tick,
                    position: gwe_physics::Vec3::new(x, 0., 0.),
                    path: 1.0,
                    ..Default::default()
                },
                epoch,
                ..Default::default()
            },
            ..Default::default()
        }
    }

    #[test]
    fn retained_npc_contact_keeps_the_material_sampled_at_its_crossing() {
        let mut store = WorldViewStore::new(1);
        let row = |tick, before, after| {
            let mut agent = agent_view(tick - 1, tick, 0.0, 0);
            agent.alive = true;
            agent.grounded = true;
            agent.pair.actual_speed = 2.0;
            agent.pair.prev.path = before;
            agent.pair.curr.path = after;
            agent.pair.curr.yaw = after;
            Some(agent)
        };
        let first = store.publish(10, 0.0, 1, |_| row(10, 0.74, 0.76));
        let mut contact = first.clone();
        collect_npc_contacts(&mut contact, None, &mut Vec::new(), Some([0.; 3]), |index| {
            assert_eq!(index, 0);
            Some(17)
        });
        contact.npc_contacts[0].feet = Some([0., -0.9, 0.]);
        assert_eq!(contact.npc_contacts()[0].material, Some(17));
        let mut next = store.publish(11, 0.0, 1, |_| row(11, 0.76, 0.78)).clone();
        collect_npc_contacts(&mut next, Some(&contact), &mut Vec::new(), Some([0.; 3]), |_| panic!("no new contact"));
        let retained = next.npc_contacts()[0];
        assert_eq!(retained.material, Some(17));
        assert_eq!(retained.feet, Some([0., -0.9, 0.]));
        assert_eq!(retained.yaw, 0.76);
        assert!(retained.right);
        assert_eq!(retained.tick, 10);

        let later = store.publish(12, 0.0, 1, |_| row(12, 1.49, 1.51));
        assert!(!later.npc_contacts()[0].right);
    }

    #[test]
    fn npc_material_probes_pick_only_the_nearest_audible_contacts_within_budget() {
        let positions = [10., 5., 22., 9., 4., 0., 3., -2., 7., 8., 2., 1., 12., -12., 6.];
        let mut store = WorldViewStore::new(1);
        let mut view = store
            .publish(10, 0.0, positions.len(), |index| {
                let mut agent = agent_view(9, 10, positions[index], 0);
                agent.alive = true;
                agent.grounded = true;
                agent.pair.actual_speed = 2.0;
                agent.pair.prev.path = 0.74;
                agent.pair.curr.path = 0.76;
                Some(agent)
            })
            .clone();
        let mut probed = Vec::new();
        collect_npc_contacts(&mut view, None, &mut Vec::new(), Some([0.; 3]), |index| {
            probed.push(index);
            Some(index as u16)
        });
        let expected = [5, 11, 7, 10, 6, 4, 1, 14];
        assert_eq!(probed, expected);
        assert_eq!(view.npc_contacts().len(), positions.len());
        for contact in view.npc_contacts() {
            let material = expected.contains(&(contact.index as usize)).then_some(contact.index as u16);
            assert_eq!(contact.material, material);
        }

        collect_npc_contacts(&mut view, None, &mut Vec::new(), Some([34., 0., 0.]), |_| panic!("at or beyond radius"));
        assert!(view.npc_contacts().iter().all(|contact| contact.material.is_none()));
        collect_npc_contacts(&mut view, None, &mut Vec::new(), None, |_| panic!("missing listener"));
    }

    #[test]
    fn parallel_material_budget_is_global_and_breaks_ties_by_slot() {
        let pool = rayon::ThreadPoolBuilder::new().num_threads(4).build().unwrap();
        let mut view = WorldView::default();
        view.header.tick = 10;
        for i in 0..10_003 {
            let mut agent = agent_view(9, 10, if i == 10_002 { 0. } else { 1. }, 0);
            agent.index = i;
            agent.alive = true;
            agent.grounded = true;
            agent.pair.actual_speed = if i % 1000 == 0 || i == 10_002 { 1. } else { 0. };
            view.agents.push(agent);
        }
        let mut probed = Vec::new();
        pool.install(|| {
            collect_npc_contacts(&mut view, None, &mut Vec::new(), Some([0.; 3]), |index| {
                probed.push(index);
                Some(index as u16)
            });
        });
        assert_eq!(probed, [10_002, 0, 1000, 2000, 3000, 4000, 5000, 6000]);
        for contact in &view.npc_contacts {
            let expected = probed.contains(&(contact.index as usize)).then_some(contact.index as u16);
            assert_eq!(contact.material, expected);
        }
    }

    #[test]
    fn parallel_contacts_follow_sparse_slots_across_gaps_and_reuse() {
        let pool = rayon::ThreadPoolBuilder::new().num_threads(4).build().unwrap();
        let mut previous = WorldView::default();
        let mut buffers = Vec::new();
        for (tick, n) in [(1, 50_003), (3, 10_003), (4, 50_001), (12, 10_001)] {
            let mut view = WorldView::default();
            view.header.tick = tick;
            for i in 0..n {
                if (i + tick) % 17 == 0 {
                    continue;
                }
                let mut row = agent_view(tick - 1, tick, i as f32, 0);
                row.index = i as u32;
                row.identity = (i as u32, u32::from(i % 11 == 0 && tick > 1));
                row.alive = i % 23 != 0;
                row.grounded = i % 13 != 0;
                row.pair.actual_speed = if (i + tick) % 5 == 0 { 1. } else { 0. };
                view.agents.push(row);
            }
            let mut expected = Vec::new();
            let gap = (2..=NPC_CONTACT_MAX_AGE).contains(&(tick - previous.header.tick));
            collect_contact_rows(&view.agents, Some(&previous), tick, gap, &mut expected);
            pool.install(|| {
                collect_npc_contacts(&mut view, Some(&previous), &mut buffers, None, |_| unreachable!());
            });
            let fields = |c: &NpcContact| (c.index, c.tick, c.position, c.speed);
            assert!(!expected.is_empty());
            assert!(view.npc_contacts.iter().map(fields).eq(expected.iter().map(fields)));
            previous = view;
        }
    }

    #[test]
    #[ignore = "requires GWE_ROOT and factory"]
    fn factory_npc_footstep_probe_cost() {
        const SAMPLES: usize = 100;
        const CROWD: usize = 1_000;
        let mut sim = WorldSim::new(&gwe_headless::sim::SimConfig {
            root: std::env::var("GWE_ROOT").unwrap(),
            level: "factory".into(),
            agents: CROWD,
            ..Default::default()
        })
        .unwrap();
        for _ in 0..10 {
            sim.tick();
        }
        let supported: Vec<_> = (0..sim.agent_count())
            .filter(|&index| sim.character_step_material(index).is_some())
            .take(NPC_MATERIAL_PROBES_PER_PUBLICATION)
            .collect();
        assert_eq!(supported.len(), NPC_MATERIAL_PROBES_PER_PUBLICATION);

        // Force simultaneous crossings to exercise the selection cap on every
        // sample. Each selected request still runs the factory collision query
        // from a real supported controller.
        let mut store = WorldViewStore::new(1);
        let mut view = store
            .publish(10, 0.0, CROWD, |index| {
                let x = 1.0 + index as f32 * 0.01;
                let mut row = agent_view(9, 10, x, 0);
                row.alive = true;
                row.grounded = true;
                row.pair.actual_speed = 2.0;
                row.pair.prev.path = 0.74;
                row.pair.curr.path = 0.76;
                Some(row)
            })
            .clone();
        let mut scratch = Vec::new();
        let mut times = [[0.0; SAMPLES]; 3];
        for frame in 0..(SAMPLES + 5) {
            for offset in 0..times.len() {
                let mode = (frame + offset) % times.len();
                let mut queries = 0;
                let start = Instant::now();
                collect_npc_contacts(&mut view, None, &mut scratch, (mode != 0).then_some([0.; 3]), |index| {
                    queries += 1;
                    if mode == 2 {
                        sim.character_step_material(supported[index])
                    } else {
                        std::hint::black_box(None)
                    }
                });
                let elapsed = start.elapsed().as_secs_f64() * 1e6;
                assert_eq!(queries, if mode == 0 { 0 } else { supported.len() });
                assert_eq!(view.npc_contacts().len(), CROWD);
                assert_eq!(
                    view.npc_contacts()
                        .iter()
                        .filter(|contact| contact.material.is_some())
                        .count(),
                    if mode == 2 { queries } else { 0 },
                );
                if frame >= 5 {
                    times[mode][frame - 5] = elapsed;
                }
            }
        }
        let mut probe_cost = std::array::from_fn::<_, SAMPLES, _>(|frame| {
            times[2][frame] - times[1][frame]
        });
        for (mode, samples) in ["no_listener", "selection", "material", "material_delta"]
            .into_iter()
            .zip(times.iter_mut().chain(std::iter::once(&mut probe_cost)))
        {
            samples.sort_by(f64::total_cmp);
            println!(
                "factory footstep mode={mode} contacts={CROWD} p50_us={:.2} p95_us={:.2}",
                samples[49], samples[94]
            );
        }
    }

    #[test]
    fn parallel_publication_matches_serial_with_holes_and_reused_slots() {
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(4)
            .build()
            .unwrap();
        let mut serial = Vec::new();
        let mut parallel = Vec::new();
        let mut a = vec![None; 10_003];
        let mut b = a.clone();
        for tick in 1..=8 {
            // Cross the chunk-size boundary with partial ranges, holes
            // and existing interpolation history on both sides.
            if tick == 3 || tick == 6 {
                let count = if tick == 3 { 50_003 } else { 10_003 };
                a.resize(count, None);
                b.resize(count, None);
            }
            let read = |i: usize| {
                if tick == 4
                    || (tick == 7 && (i == 511 || (1024..2048).contains(&i) || i == 10_002))
                    || (tick % 2 == 0 && i % 127 == 0)
                    || (tick == 3 && (i == 1023 || (4096..6144).contains(&i) || i == 50_002))
                    || (tick == 5 && i == 1024)
                {
                    return None;
                }
                let mut v = agent_view(tick - 1, tick, i as f32, u32::from(i > 200 && tick >= 3));
                v.identity = (i as u32, u32::from(tick >= 3 && i % 23 == 0));
                Some(v)
            };
            gather_serial(&mut serial, &mut a, tick == 1, read);
            let mut publish = || {
                gather(&mut parallel, &mut b, tick == 1, |i| read(i).is_some(), read)
            };
            // Exercise the standalone MT6 owner as well as nested Rayon.
            if tick % 2 == 0 {
                pool.install(publish);
            } else {
                publish();
            }
            assert_eq!(a, b);
            assert_eq!(serial, parallel);
        }
    }

    #[test]
    fn a_published_version_carries_epoch_tick_seq_and_alpha() {
        let mut store = WorldViewStore::new(1);
        assert_eq!(store.published().header().seq, 0);
        let view = store.publish(10, 0.25, 2, |i| Some(agent_view(9, 10, i as f32, 0)));
        assert_eq!(
            view.header(),
            WorldHeader {
                epoch: 1,
                tick: 10,
                seq: 1,
                alpha: 0.25,
                slots: 2,
                discontinuity: true,
                ..Default::default()
            },
            "the first version starts a history"
        );
        assert_eq!(view.agent_count(), 2);
        assert_eq!(view.agent_position(0), Some([0.0, 0.0, 0.0]));
        assert_eq!(view.agent_position(1), Some([1.0, 0.0, 0.0]));
        assert_eq!(view.agent_position(2), None);
        assert!(view.agent(0).unwrap().history_reset);

        // The next tick continues the history: adjacent pair, no reset.
        let view = store.publish(11, 0.5, 2, |i| Some(agent_view(10, 11, i as f32, 0)));
        assert_eq!(view.header().seq, 2);
        assert_eq!(view.header().tick, 11);
        assert_eq!(view.header().alpha, 0.5);
        assert!(!view.header().discontinuity);
        assert!(!view.agent(0).unwrap().history_reset);
        assert_eq!(store.seq(), 2);
    }

    #[test]
    fn sparse_slots_and_reuse_do_not_alias_neighbours() {
        let mut store = WorldViewStore::new(1);
        let make = |i: usize| agent_view(9, 10, i as f32, u32::MAX);
        store.publish(10, 0.0, 4, |i| Some(make(i)));
        let view = store.publish(10, 0.3, 4, |i| (i != 1).then(|| make(i)));
        assert_eq!(view.agent_count(), 3);
        assert_eq!(view.agent_position(1), None);
        assert_eq!(view.agent_position(2), Some([2., 0., 0.]));
        assert_eq!(view.agent(3).unwrap().index, 3);
        assert!(view.agent(usize::MAX).is_none());
        assert!(!view.header().discontinuity);
        assert!(!view.agent(2).unwrap().history_reset);
        assert_eq!(store.previous().agent(1).unwrap().index, 1);
        let view = store.publish(10, 0.6, 4, |i| {
            let mut agent = make(i);
            if i == 2 {
                agent.identity.1 += 1;
            }
            if i == 3 {
                agent.identity.0 += 1;
            }
            Some(agent)
        });
        assert!(!view.agent(0).unwrap().history_reset);
        assert!(view.agent(1).unwrap().history_reset);
        assert!(view.agent(2).unwrap().history_reset);
        assert!(view.agent(3).unwrap().history_reset);
        store.publish(10, 0.7, 0, |_| None);
        assert!(
            store
                .publish(10, 0.8, 1, |i| Some(make(i)))
                .agent(0)
                .unwrap()
                .history_reset
        );
    }

    #[test]
    fn published_view_can_be_shared_without_the_live_world() {
        fn require_shared<T: Send + Sync + 'static>() {}
        require_shared::<WorldView>();
    }

    #[test]
    #[ignore = "requires GWE_ROOT and factory"]
    fn factory_publication_matches_live_animation_inputs() {
        for agents in [1_000, 10_000, 30_000, 50_000] {
            let mut sim = WorldSim::new(&gwe_headless::sim::SimConfig {
                root: std::env::var("GWE_ROOT").unwrap(),
                level: "factory".into(),
                agents,
                combat: true,
                plan_budget_us: 0,
                nav_budget_us: 0,
                ..Default::default()
            })
            .unwrap();
            let mut store = WorldViewStore::new(1);
            let mut timings = Vec::new();
            let mut capacity = [0; 2];
            for frame in 0..24 {
                for _ in 0..[1, 0, 4][frame % 3] {
                    sim.tick();
                }
                let start = std::time::Instant::now();
                let view = store.publish_world(&sim, 0.25);
                if frame < 2 {
                    capacity[frame] = view.agents.capacity();
                } else {
                    timings.push(start.elapsed().as_secs_f64() * 1e3);
                    assert_eq!(view.agents.capacity(), capacity[frame % 2]);
                }
                assert_eq!(view.header().slots, sim.agent_count());
                assert_eq!(view.header().tick, sim.tick);
                assert_eq!(view.header().dt, sim.dt);
                assert_eq!(view.header().combat, sim.combat_enabled());
                for i in 0..sim.agent_count() {
                    let a = view.agent(i).unwrap();
                    assert_eq!(Some(a.identity), sim.agent_identity(i));
                    assert_eq!(Some(a.pair), sim.agent_snapshot_pair(i));
                    assert_eq!(a.capsule, sim.character_position(i));
                    assert_eq!(a.ecs_center, sim.agent_position(i));
                    assert_eq!(a.alive, sim.agent_alive(i));
                    assert_eq!(a.hp.to_bits(), sim.agent_hp(i).to_bits());
                    assert_eq!(a.ammo, sim.agent_ammo(i));
                    assert_eq!(a.aiming, sim.agent_combat_target(i).is_some());
                }
            }
            timings.sort_by(f64::total_cmp);
            println!(
                "MT5 publish agents={agents} bytes={} p50_ms={:.4} p95_ms={:.4}",
                std::mem::size_of_val(store.published().agents())
                    + std::mem::size_of::<WorldHeader>(),
                timings[10],
                timings[20]
            );
            if agents >= 10_000 {
                // Reuse both buffers with a hole, then fill it again.
                assert!(sim.remove_agent(1));
                for _ in 0..4 {
                    let view = store.publish_world(&sim, 0.25);
                    assert_eq!(view.agent_count(), agents - 1);
                    assert!(view.agent(1).is_none());
                    for (i, row) in view.agents().iter().enumerate() {
                        let slot = i + usize::from(i != 0);
                        assert_eq!(row.index as usize, slot);
                        assert_eq!(Some(row.pair), sim.agent_snapshot_pair(slot));
                    }
                }
                assert!(sim.respawn_agent(1, None));
                let view = store.publish_world(&sim, 0.25);
                assert_eq!(view.agent_count(), agents);
                assert!(view.agent(1).unwrap().history_reset);
            }
        }
    }

    #[test]
    #[ignore = "requires GWE_ROOT and factory"]
    fn factory_remove_and_respawn_between_publications() {
        let mut sim = WorldSim::new(&gwe_headless::sim::SimConfig {
            root: std::env::var("GWE_ROOT").unwrap(),
            level: "factory".into(),
            agents: 16,
            ..Default::default()
        })
        .unwrap();
        let mut store = WorldViewStore::new(1);
        assert!(!sim.combat_enabled());
        let first = *store.publish_world(&sim, 0.).agent(1).unwrap();
        assert_eq!(first.hp, 100.);
        let old = first.identity;
        for hit in 1..=5 {
            assert_eq!(sim.apply_net_damage(1, 20.).unwrap().killed, hit == 5);
            let damaged = *store.publish_world(&sim, 0.).agent(1).unwrap();
            assert_eq!(damaged.hp, 100. - 20. * hit as f32);
            assert_eq!(damaged.alive, hit < 5);
        }
        let dead = *store.publish_world(&sim, 0.).agent(1).unwrap();
        assert!(!dead.alive);
        assert_eq!(dead.death_age, 0);
        assert_eq!(dead.hp, 0.);
        assert!(sim.apply_net_damage(1, 1.).is_none());
        assert!(sim.remove_agent(1));
        let view = store.publish_world(&sim, 0.3);
        assert_eq!(view.agent_count(), 15);
        assert_eq!(view.header().slots, 16, "remote actor offset stays stable");
        assert!(view.agent(1).is_none());
        assert_eq!(
            view.agent(2).unwrap().identity,
            sim.agent_identity(2).unwrap()
        );
        assert!(sim.respawn_agent(1, None));
        let new = *store.publish_world(&sim, 0.6).agent(1).unwrap();
        assert_eq!(new.identity, (old.0, old.1 + 1));
        assert!(new.history_reset);
        assert!(store.previous().agent(1).is_none());
        assert!(new.alive);
        assert_eq!(new.hp, 100.);
        assert!(sim.remove_agent(1));
        assert!(sim.respawn_agent(1, None));
        let again = store.publish_world(&sim, 0.).agent(1).unwrap();
        assert!(again.history_reset);
        assert_eq!(again.identity, (old.0, old.1 + 2));
    }

    #[test]
    fn a_skipped_tick_is_marked_and_never_interpolated_as_neighbours() {
        let mut store = WorldViewStore::new(1);
        store.publish(10, 0.0, 1, |_| Some(agent_view(9, 10, 0.0, 0)));
        // Ticks 11 and 12 are missing (a hitch dropped them): the next version
        // is tick 13 and must be read as a break.
        let view = store.publish(13, 0.4, 1, |_| Some(agent_view(12, 13, 3.0, 0)));
        assert!(view.header().discontinuity, "skipped ticks must be a break");
        assert!(view.agent(0).unwrap().history_reset);
        // The pair itself is adjacent (12 -> 13) but the world jumped from 10;
        // the reader snaps to this version instead of gliding from tick 10.
        assert_eq!(view.agent(0).unwrap().pair.prev.tick, 12);
        // A regular next tick is clean again.
        let view = store.publish(14, 0.1, 1, |_| Some(agent_view(13, 14, 4.0, 0)));
        assert!(!view.header().discontinuity);
        assert!(!view.agent(0).unwrap().history_reset);
    }

    #[test]
    fn a_teleport_bumps_the_motion_epoch_and_resets_that_agents_history() {
        let mut store = WorldViewStore::new(1);
        store.publish(20, 0.0, 2, |i| Some(agent_view(19, 20, i as f32, 0)));
        // Agent 1 teleports (motion epoch 0 -> 1), agent 0 keeps walking.
        let view = store.publish(21, 0.5, 2, |i| {
            Some(agent_view(20, 21, i as f32, if i == 1 { 1 } else { 0 }))
        });
        assert!(!view.header().discontinuity);
        assert!(!view.agent(0).unwrap().history_reset);
        assert!(
            view.agent(1).unwrap().history_reset,
            "teleport resets history"
        );
        assert_eq!(view.agent(1).unwrap().pair.epoch, 1);
        // F9 / snapshot restore: the pair is two identical snapshots and the
        // epoch is bumped again.
        let view = store.publish(22, 0.0, 2, |_| Some(agent_view(21, 21, 5.0, 2)));
        assert!(view.agent(0).unwrap().history_reset);
        assert!(view.agent(1).unwrap().history_reset);
    }

    #[test]
    fn a_non_adjacent_pair_is_marked_as_a_history_break() {
        let mut store = WorldViewStore::new(1);
        store.publish(30, 0.0, 1, |_| Some(agent_view(29, 30, 0.0, 0)));
        // The agent pair itself skips a tick (prev 22, curr 32) without a
        // motion epoch change: the reader must not lerp 22 -> 32.
        let view = store.publish(31, 0.5, 1, |_| Some(agent_view(22, 32, 1.0, 0)));
        assert!(view.agent(0).unwrap().history_reset);
    }

    #[test]
    fn slow_readers_pin_real_buffers_and_only_skip_when_all_slots_are_busy() {
        let mut store = WorldViewStore::new(1);
        let reader = store.reader();
        assert!(reader.pin(1).is_none());
        let mut pins = Vec::new();
        for tick in 38..=40 {
            store.publish(tick, 0.0, 1, |_| {
                Some(agent_view(tick - 1, tick, tick as f32, 0))
            });
            pins.push(reader.pin(1).unwrap());
        }
        let held = pins[2].clone();
        for tick in 41..=44 {
            let view = store.publish(tick, 0.5, 1, |_| panic!("no spare slot"));
            assert_eq!(view.header(), held.header());
            assert_eq!(view.agent_position(0), held.agent_position(0));
        }
        assert_eq!(store.skipped(), 4);
        assert_eq!(store.seq(), 3);
        let original = pins.remove(0);
        let data = original.agents.as_ptr();
        drop(original);
        let view = store.publish(45, 0.25, 1, |_| Some(agent_view(44, 45, 5.0, 0)));
        assert_eq!(view.agents.as_ptr(), data);
        assert_eq!(view.header().tick, 45);
        assert_eq!(view.header().seq, 4);
        assert!(view.header().discontinuity);
        assert!(view.agent(0).unwrap().history_reset);
        assert_eq!(pins[0].agent_position(0), Some([39.0, 0.0, 0.0]));
        drop(pins);
        let view = store.publish(46, 0.5, 1, |_| Some(agent_view(45, 46, 6.0, 0)));
        assert!(!view.header().discontinuity);
        assert_eq!(store.skipped(), 4);
        assert_eq!(held.agent_position(0), Some([40.0, 0.0, 0.0]));
    }

    #[test]
    fn epoch_switch_with_three_busy_slots_cannot_expose_an_old_actor() {
        let mut store = WorldViewStore::new(1);
        let reader = store.reader();
        let mut pins = Vec::new();
        for tick in 1..=3 {
            store.publish(tick, 0.25, 1, |_| Some(agent_view(tick - 1, tick, 2., 0)));
            pins.push(reader.pin(1).unwrap());
        }
        store.begin_epoch(2);
        let blank = store.publish(1, 0.5, 1, |_| panic!("reader still busy"));
        assert_eq!(blank.header().epoch, 2);
        assert_eq!(blank.agent_count(), 0);
        assert!(reader.pin(1).is_none());
        assert!(reader.pin(2).is_none());
        drop(pins.pop());
        store.publish(2, 0.5, 1, |_| Some(agent_view(1, 2, 3., 1)));
        assert!(reader.pin(1).is_none());
        let new = reader.pin(2).unwrap();
        assert_eq!(new.header().seq, 4);
        assert!(new.agent(0).unwrap().history_reset);
        assert_eq!(pins[0].agent_position(0), Some([2., 0., 0.]));
        assert_eq!(new.agent_position(0), Some([3., 0., 0.]));
    }

    #[test]
    fn a_consumer_can_pin_during_extraction_without_observing_a_partial_version() {
        use std::{sync::mpsc, thread, time::Duration};

        let mut store = WorldViewStore::new(7);
        let reader = store.reader();
        store.publish(10, 0.0, 32, |_| Some(agent_view(9, 10, 1., 0)));
        let (start, go) = mpsc::channel();
        let (done, ready) = mpsc::channel();
        let slow_reader = thread::spawn(move || {
            go.recv_timeout(Duration::from_secs(5)).unwrap();
            let held = reader.pin(7).unwrap();
            done.send(()).unwrap();
            held
        });
        store.publish(11, 0.5, 32, |i| {
            if i == 16 {
                start.send(()).unwrap();
                ready.recv_timeout(Duration::from_secs(5)).unwrap();
            }
            Some(agent_view(10, 11, 2., 0))
        });
        let old = slow_reader.join().unwrap();
        for tick in 12..100 {
            store.publish(tick, 0.5, 32, |_| Some(agent_view(tick - 1, tick, 3., 0)));
        }
        assert_eq!(store.skipped(), 0);
        assert_eq!(store.published().header().tick, 99);
        assert_eq!(old.header().tick, 10);
        assert_eq!(old.agent_count(), 32);
        assert!(old.agents().iter().all(|a| a.pair.curr.tick == 10));
        assert!(old.captured_at() <= store.published().captured_at());
    }

    #[test]
    fn beginning_a_new_epoch_clears_old_versions_and_their_timers() {
        let mut store = WorldViewStore::new(1);
        store.publish(100, 0.0, 2, |i| Some(agent_view(99, 100, i as f32, 0)));
        store.publish(101, 0.5, 2, |i| Some(agent_view(100, 101, i as f32, 0)));
        store.begin_epoch(2);
        assert_eq!(store.epoch(), 2);
        assert_eq!(store.published().agent_count(), 0, "old pair dropped");
        assert_eq!(store.previous().agent_count(), 0);
        assert_eq!(store.published().header().epoch, 2);
        let view = store.publish(1, 0.0, 1, |_| Some(agent_view(0, 1, 2.0, 0)));
        assert_eq!(view.header().epoch, 2);
        assert_eq!(view.header().seq, 3, "sequence numbers stay monotonic");
        assert!(
            view.header().discontinuity,
            "the new epoch starts a history"
        );
        assert_eq!(view.agent_count(), 1);
        // Timers of the old epoch do not leak into the new one.
        let view = store.publish(2, 0.5, 1, |_| Some(agent_view(1, 2, 3.0, 0)));
        assert!(!view.header().discontinuity);
        assert!(!view.agent(0).unwrap().history_reset);
    }

    #[test]
    fn the_previous_slot_keeps_the_preceding_version_intact() {
        let mut store = WorldViewStore::new(1);
        store.publish(7, 0.0, 1, |_| Some(agent_view(6, 7, 1.0, 0)));
        store.publish(8, 0.5, 1, |_| Some(agent_view(7, 8, 2.0, 0)));
        assert_eq!(store.published().header().tick, 8);
        assert_eq!(store.previous().header().tick, 7);
        assert_eq!(store.previous().agent_position(0), Some([1.0, 0.0, 0.0]));
        store.publish(9, 0.0, 1, |_| Some(agent_view(8, 9, 3.0, 0)));
        assert_eq!(store.published().header().tick, 9);
        assert_eq!(store.previous().header().tick, 8);
        assert_eq!(store.previous().agent_position(0), Some([2.0, 0.0, 0.0]));
    }
}
