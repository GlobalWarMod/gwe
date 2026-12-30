//! Authored camp duties and a single, clip-timed dog bite.

use std::collections::{BTreeMap, BTreeSet};

use gwe_anim::clip::AnimationClip;
use gwe_assets_xray::level::LevelGame;
use serde::{Deserialize, Serialize};

use super::{dist_sq3, AssetRoot, OrderSource, TickCounters, Vec3, WorldSim};

const DAY_MS: u32 = 86_400_000;
const AT_PLACE_SQ: f32 = 0.75 * 0.75;

#[derive(Clone, Copy, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
pub(super) struct Resident {
    pub slot: usize,
    pub generation: u32,
}

/// The current civilian activity. A meeting is reciprocal and uses two camp places.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CivilianDuty {
    Waiting,
    Patrolling,
    Resting,
    Sleeping,
    Meeting(usize),
}

/// Validated animation timing and server contact parameters for one dog bite.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct DogProfile {
    clip: String,
    seconds: f32,
    contact_phase: f32,
    reach: f32,
    damage: f32,
}

impl DogProfile {
    /// Accept only the named, compatible clip supplied by the asset loader.
    pub fn from_bite_clip(
        clip: &AnimationClip,
        clip_name: &str,
        contact_phase: f32,
        reach: f32,
        damage: f32,
    ) -> Result<Self, String> {
        let profile = Self {
            clip: clip_name.to_owned(),
            seconds: clip.duration / clip.speed,
            contact_phase,
            reach,
            damage,
        };
        let has_track = clip
            .tracks
            .iter()
            .flatten()
            .any(|t| !t.rotations.is_empty());
        let finite_track = clip.tracks.iter().flatten().all(|track| {
            track
                .rotations
                .iter()
                .all(|q| q.is_finite() && q.length_squared() > 0.0)
                && track.translations.iter().all(|p| p.is_finite())
        });
        if !profile.valid()
            || !clip.name.eq_ignore_ascii_case(clip_name)
            || clip.is_fx
            || !has_track
            || !finite_track
            || clip.key_len < 2
            || !clip.speed.is_finite()
            || clip.speed <= 0.0
        {
            return Err(format!("invalid dog bite clip {clip_name}"));
        }
        Ok(profile)
    }

    /// Load the first supported species from its shipped mesh and motion set.
    pub fn load_dog_cute(root: &str) -> Result<Self, String> {
        use gwe_anim::skeleton::Skeleton;
        use gwe_assets_xray::ogf::OgfFile;
        use gwe_assets_xray::omf::OmfFile;

        let root = AssetRoot::open(root).map_err(|e| e.to_string())?;
        let mesh = root
            .read("meshes/monsters/dog/dog.ogf")
            .map_err(|e| e.to_string())?;
        let ogf = OgfFile::parse(&mesh).map_err(|e| e.to_string())?;
        let mut skeleton = Skeleton::from_ogf(&ogf).map_err(|e| e.to_string())?;
        let motion = root
            .read("meshes/monsters/dog_animation.omf")
            .map_err(|e| e.to_string())?;
        let omf = OmfFile::parse(&motion).map_err(|e| e.to_string())?;
        if let Some(params) = &omf.smparams {
            skeleton.apply_smparams(params);
        }
        let clips = AnimationClip::from_omf(&omf, &skeleton).map_err(|e| e.to_string())?;
        let name = "stand_attack_0";
        let clip = clips
            .iter()
            .find(|clip| clip.name.eq_ignore_ascii_case(name))
            .ok_or("dog_cute motion set lacks stand_attack_0")?;
        // Authored contact fraction of dog_attack_params_normal. Reach and
        // damage are GWE gameplay units for this profile revision.
        Self::from_bite_clip(clip, name, 0.2, 1.5, 15.0)
    }

    fn valid(&self) -> bool {
        !self.clip.is_empty()
            && self.clip.len() <= 128
            && (0.01..=10.0).contains(&self.seconds)
            && self.contact_phase.is_finite()
            && self.contact_phase > 0.0
            && self.contact_phase < 1.0
            && (0.5..=3.0).contains(&self.reach)
            && (0.1..=100.0).contains(&self.damage)
    }
}

/// Current one-shot pose, with a normalized phase shared with the contact timer.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DogPose<'a> {
    pub clip: &'a str,
    pub phase: f32,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct Waypoint {
    p: [f32; 3],
    next: Option<usize>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct Civ {
    route: Option<String>,
    cursor: usize,
    place: Option<usize>,
    arrived: bool,
    retry: u64,
    patrolling: bool,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
struct Bite {
    start: u64,
    contact: u64,
    end: u64,
    contacted: bool,
    start_hp: f32,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct Dog {
    #[serde(default)]
    hunt: bool,
    #[serde(default)]
    cursor: usize,
    #[serde(default)]
    last_contact: u64,
    profile: DogProfile,
    target: Option<Resident>,
    bite: Option<Bite>,
}

#[derive(Default, Deserialize, Serialize)]
pub(super) struct LifeState {
    pub synthetic_stress: bool,
    places: Vec<[f32; 3]>,
    routes: BTreeMap<String, Vec<Waypoint>>,
    // Integer keys keep the snapshot deterministic and compatible with JSON.
    civilians: BTreeMap<usize, (u32, Civ)>,
    dogs: BTreeMap<usize, (u32, Dog)>,
}

impl LifeState {
    pub(super) fn dog_matches(&self, slot: usize, generation: u32) -> bool {
        self.dogs.get(&slot).is_some_and(|(g, _)| *g == generation)
    }

    pub(super) fn is_dog(&self, slot: usize) -> bool {
        self.dogs.contains_key(&slot)
    }

    pub(super) fn controls_slot(&self, slot: usize) -> bool {
        self.dogs.contains_key(&slot) || self.civilians.contains_key(&slot)
    }

    pub(super) fn encode(&self) -> Result<Option<Vec<u8>>, String> {
        if !self.synthetic_stress
            && self.places.is_empty()
            && self.routes.is_empty()
            && self.civilians.is_empty()
            && self.dogs.is_empty()
        {
            return Ok(None);
        }
        let mut bytes = vec![1];
        serde_json::to_writer(&mut bytes, self).map_err(|e| format!("Life section: {e}"))?;
        if bytes.len() > 16 * 1024 * 1024 {
            return Err("Life section exceeds size limit".into());
        }
        Ok(Some(bytes))
    }

    pub(super) fn decode(bytes: &[u8]) -> Result<Self, String> {
        if bytes.first() != Some(&1) || bytes.len() > 16 * 1024 * 1024 {
            return Err("invalid Life section version or size".into());
        }
        serde_json::from_slice(&bytes[1..]).map_err(|e| format!("Life section: {e}"))
    }

    pub(super) fn has_owner(&self, slot: usize) -> bool {
        self.civilians.contains_key(&slot) || self.dogs.contains_key(&slot)
    }

    pub(super) fn validate(
        &self,
        n: usize,
        tick: u64,
        hz: u32,
        generation: impl Fn(usize) -> u32,
    ) -> Result<(), String> {
        let finite = |p: &[f32; 3]| p.iter().all(|x| x.is_finite());
        let mut owners = BTreeSet::new();
        if self.places.iter().any(|p| !finite(p))
            || self.routes.values().any(|points| {
                points.is_empty()
                    || points.iter().any(|point| {
                        !finite(&point.p) || point.next.is_some_and(|p| p >= points.len())
                    })
            })
        {
            return Err("invalid Life places or patrol graph".into());
        }
        for (&slot, (g, civ)) in &self.civilians {
            if slot >= n
                || *g != generation(slot)
                || self.dogs.contains_key(&slot)
                || civ
                    .place
                    .is_some_and(|p| p >= self.places.len() || !owners.insert(p))
                || civ.route.as_ref().is_some_and(|route| {
                    self.routes
                        .get(route)
                        .is_none_or(|points| civ.cursor >= points.len())
                })
                || civ.retry > tick.saturating_add(u64::from(hz))
            {
                return Err("invalid Life civilian or duplicate camp owner".into());
            }
        }
        for (&slot, (g, dog)) in &self.dogs {
            if slot >= n
                || *g != generation(slot)
                || dog.last_contact > tick
                || !dog.profile.valid()
                || dog.target.is_some_and(|t| t.slot >= n || t.slot == slot)
                || dog.bite.is_some_and(|bite| {
                    dog.target.is_none()
                        || bite.start > tick
                        || !(bite.start < bite.contact && bite.contact < bite.end)
                        || bite.end - bite.start > u64::from(hz) * 10 + 2
                        || (bite.contacted != (tick > bite.contact))
                        || !bite.start_hp.is_finite()
                        || bite.start_hp <= 0.0
                })
            {
                return Err("invalid Life dog state".into());
            }
        }
        Ok(())
    }
}

impl WorldSim {
    /// Reenable the synthetic sensory load used by the legacy headless GOAP benchmark.
    pub fn set_synthetic_stress(&mut self, enabled: bool) {
        self.life.synthetic_stress = enabled;
    }

    /// Add a camp place. Places are claimed in stable slot order by idle residents.
    pub fn add_camp_place(&mut self, p: [f32; 3]) -> Result<(), String> {
        if !p.iter().all(|v| v.is_finite())
            || self
                .life
                .places
                .iter()
                .any(|other| dist_sq3(point(p), point(*other)) < 4.0 * AT_PLACE_SQ)
        {
            return Err("camp place overlaps an existing place or has an invalid position".into());
        }
        self.life.places.push(p);
        Ok(())
    }

    /// Assign a civilian to a named `level.game` patrol by day and the camp by night.
    /// A resident without a patrol stays at the camp throughout the day.
    pub fn assign_civilian(&mut self, slot: usize, route: Option<&str>) -> Result<(), String> {
        let resident = self.live_resident(slot).ok_or("civilian must be alive")?;
        if self.agent_is_dog(slot) {
            return Err("a dog cannot claim civilian duties".into());
        }
        if let Some(name) = route.filter(|name| !self.life.routes.contains_key(*name)) {
            let root = AssetRoot::open(&self.config_root).map_err(|e| e.to_string())?;
            let data = root
                .read(&format!("levels/{}/level.game", self.config_level))
                .map_err(|e| e.to_string())?;
            let game = LevelGame::parse(&data).map_err(|e| e.to_string())?;
            let mut matching = game.patrol_graphs.iter().filter(|path| path.name == name);
            let path = matching
                .next()
                .filter(|_| matching.next().is_none())
                .ok_or_else(|| {
                    format!(
                        "missing or ambiguous patrol {name}: {}",
                        game.warnings.join("; ")
                    )
                })?;
            // Fixed-weight ties retain source order. The first slice uses one
            // deterministic branch per point and waits at a terminal waypoint.
            let points = path
                .points
                .iter()
                .zip(&path.links)
                .map(|(p, links)| Waypoint {
                    p: p.position,
                    next: links
                        .iter()
                        .filter(|link| link.weight > 0.0)
                        .reduce(|a, b| if b.weight > a.weight { b } else { a })
                        .map(|link| usize::from(link.to)),
                })
                .collect();
            self.life.routes.insert(name.to_owned(), points);
        }
        self.stop_life_order(slot);
        self.life.civilians.insert(
            slot,
            (
                resident.generation,
                Civ {
                    route: route.map(str::to_owned),
                    cursor: 0,
                    place: None,
                    arrived: false,
                    retry: 0,
                    patrolling: false,
                },
            ),
        );
        Ok(())
    }

    /// Assign the validated dog profile, with an optional initial live prey.
    pub fn assign_dog(
        &mut self,
        slot: usize,
        profile: DogProfile,
        target: Option<usize>,
    ) -> Result<(), String> {
        let resident = self.live_resident(slot).ok_or("dog must be alive")?;
        let target = target
            .map(|t| {
                self.live_resident(t)
                    .filter(|r| r.slot != slot)
                    .ok_or("dog target must be another live agent")
            })
            .transpose()?;
        self.stop_life_order(slot);
        self.life.civilians.remove(&slot);
        self.combat_drop_target(slot, true);
        self.life.dogs.insert(
            slot,
            (
                resident.generation,
                Dog {
                    hunt: false,
                    cursor: 0,
                    last_contact: 0,
                    profile,
                    target,
                    bite: None,
                },
            ),
        );
        Ok(())
    }

    /// Roaming packs can hunt authored residents, never arbitrary crowd slots.
    pub fn assign_hunting_dog(&mut self, slot: usize, profile: DogProfile) -> Result<(), String> {
        self.assign_dog(slot, profile, None)?;
        self.life.dogs.get_mut(&slot).unwrap().1.hunt = true;
        Ok(())
    }

    fn hunt_residents(&mut self, slot: usize, dog: &mut Dog) {
        let period = (u64::from(self.hz) / 4).max(1);
        if self.tick % period != slot as u64 % period || dog.bite.is_some()
            || self.critical_action(slot) || self.foreign_life_order(slot) {
            return;
        }
        let from = self.combat_ecs_pos(slot);
        let visible = |t: Resident, radius: f32| {
            if self.live_resident(t.slot) != Some(t) || !self.life.civilians.contains_key(&t.slot) {
                return false;
            }
            let p = self.combat_ecs_pos(t.slot);
            dist_sq3(from, p) <= radius * radius && (from.y - p.y).abs() <= 2.0
                && self.net_observed_los([from.x, from.y + 0.45, from.z], [p.x, p.y, p.z])
        };
        if let Some(t) = dog.target {
            if visible(t, 35.) {
                dog.last_contact = self.tick;
                return;
            }
            if self.tick.saturating_sub(dog.last_contact) < 2 * u64::from(self.hz) {
                return;
            }
            dog.target = None;
            self.stop_life_order(slot);
            return;
        }
        // Rotate a bounded slice of the ordered roster and test at most two rays.
        let roster = &self.life.civilians;
        // One probe for the nearest and one for the next eligible resident in
        // roster order. Two occluded neighbours must not starve the rest.
        let mut nearest = (f32::INFINITY, usize::MAX);
        let mut next = None;
        let mut alternate = None;
        for (&i, _) in roster.range(dog.cursor..).chain(roster.range(..dog.cursor)).take(32) {
            dog.cursor = i + 1;
            let p = self.combat_ecs_pos(i);
            let d = dist_sq3(from, p);
            if d <= 25. * 25. && (p.y-from.y).abs() <= 2. {
                if (d, i) < nearest { nearest = (d, i); }
                if next.is_none() { next = Some(i); }
                else if alternate.is_none() { alternate = Some(i); }
            }
        }
        let Some(next) = next else { return };
        dog.cursor = next + 1;
        // Avoid wasting the second ray when the nearest is first in roster order.
        let second = if next == nearest.1 { alternate } else { Some(next) };
        for i in std::iter::once(nearest.1).chain(second) {
            let t = Resident { slot: i, generation: roster[&i].0 };
            if visible(t, 25.) {
                dog.target = Some(t);
                dog.last_contact = self.tick;
                return;
            }
        }
    }

    pub fn agent_is_dog(&self, slot: usize) -> bool {
        self.agents.get(slot).is_some_and(|agent| {
            !agent.removed && self.life.dog_matches(slot, agent.generation)
        })
    }

    pub fn dog_pose(&self, slot: usize) -> Option<DogPose<'_>> {
        let (g, dog) = self.life.dogs.get(&slot)?;
        let bite = dog.bite?;
        if self.live_resident(slot)?.generation != *g {
            return None;
        }
        Some(DogPose {
            clip: &dog.profile.clip,
            phase: (self.tick.saturating_sub(bite.start.saturating_add(1)) as f32
                / (self.hz as f32 * dog.profile.seconds))
                .min(1.0),
        })
    }

    pub fn civilian_duty(&self, slot: usize) -> Option<CivilianDuty> {
        let (g, civ) = self.life.civilians.get(&slot)?;
        if self.live_resident(slot)?.generation != *g {
            return None;
        }
        if self.critical_action(slot)
            || self.foreign_life_order(slot)
            || !civ.arrived && civ.place.is_some()
        {
            return Some(CivilianDuty::Waiting);
        }
        if !self.is_camp_night() && civ.route.is_some() {
            return Some(CivilianDuty::Patrolling);
        }
        let Some(place) = civ.place else {
            return Some(CivilianDuty::Waiting);
        };
        if self.is_camp_night() {
            return Some(CivilianDuty::Sleeping);
        }
        // Pair adjacent resting residents in slot order, then check proximity.
        let mut pair = self.life.civilians.iter().filter_map(|(&i, (g, other))| {
            let here = other.place?;
            (other.arrived
                && !self.critical_action(i)
                && !self.foreign_life_order(i)
                && self.live_resident(i).is_some_and(|r| r.generation == *g))
            .then_some((i, here))
        });
        while let (Some(a), Some(b)) = (pair.next(), pair.next()) {
            let peer = if a.0 == slot {
                b
            } else if b.0 == slot {
                a
            } else {
                continue;
            };
            if dist_sq3(
                point(self.life.places[place]),
                point(self.life.places[peer.1]),
            ) <= 16.0
            {
                return Some(CivilianDuty::Meeting(peer.0));
            }
            break;
        }
        Some(CivilianDuty::Resting)
    }

    pub(super) fn life_holds(&self, slot: usize) -> bool {
        self.agent_is_dog(slot)
            || self.life.civilians.get(&slot).is_some_and(|(g, _)| {
                self.agents
                    .get(slot)
                    .is_some_and(|agent| agent.generation == *g)
            })
    }

    fn live_resident(&self, slot: usize) -> Option<Resident> {
        self.agent_alive(slot).then(|| Resident {
            slot,
            generation: self.agents[slot].generation,
        })
    }

    fn is_camp_night(&self) -> bool {
        let time = self.campaign_time().map_or(0, |time| time.day_ms as u32);
        debug_assert!(time < DAY_MS);
        !(6 * 3_600_000..22 * 3_600_000).contains(&time)
    }

    fn foreign_life_order(&self, slot: usize) -> bool {
        let a = &self.agents[slot];
        self.escort_owns_movement(slot) || (a.order.active && a.order.source != OrderSource::Life)
            || a.pending_order
                .is_some_and(|order| order.source != OrderSource::Life)
    }

    fn stop_life_order(&mut self, slot: usize) {
        if self.agents[slot]
            .pending_order
            .is_some_and(|o| o.source == OrderSource::Life)
        {
            self.agents[slot].pending_order = None;
        }
        if self.agents[slot].order.source == OrderSource::Life || !self.foreign_life_order(slot) {
            self.reset_route_facts(slot);
            let a = &mut self.agents[slot];
            a.order.active = false;
            a.order.paused = false;
            a.order.goal_node = None;
            a.order.revision = a.order.revision.wrapping_add(1);
        }
    }

    pub(super) fn retire_life(&mut self, slot: usize) {
        self.life.civilians.remove(&slot);
        self.life.dogs.remove(&slot);
    }

    pub(super) fn cancel_life_attacks(&mut self) {
        for (_, dog) in self.life.dogs.values_mut() {
            dog.bite = None;
        }
    }

    pub(super) fn step_life(&mut self, counters: &mut TickCounters) {
        if !self.life.civilians.is_empty() {
            let mut civilians = std::mem::take(&mut self.life.civilians);
            civilians.retain(|&slot, (g, _)| {
                self.live_resident(slot).is_some_and(|r| r.generation == *g)
            });
            let night = self.is_camp_night();
            let mut occupied = BTreeSet::new();
            // Release first so an incoming resident can claim a vacated place in this tick.
            for (&slot, (_, civ)) in &mut civilians {
                if self.critical_action(slot)
                    || self.foreign_life_order(slot)
                    || (!night && civ.route.is_some())
                {
                    if civ.place.take().is_some() {
                        civ.arrived = false;
                        self.stop_life_order(slot);
                    }
                }
                let patrolling = !night && civ.route.is_some();
                if patrolling != civ.patrolling {
                    self.stop_life_order(slot);
                    civ.patrolling = patrolling;
                    civ.retry = 0;
                }
                occupied.extend(civ.place);
            }
            for (&slot, (_, civ)) in &mut civilians {
                if self.critical_action(slot)
                    || self.foreign_life_order(slot)
                    || self.tick < civ.retry
                {
                    continue;
                }
                if let Some(name) = civ.route.as_ref().filter(|_| !night) {
                    let next = &self.life.routes[name][civ.cursor];
                    if self.patrol_reached(slot, next.p) {
                        if let Some(next) = next.next {
                            civ.cursor = next;
                        }
                    }
                    let p = self.life.routes[name][civ.cursor].p;
                    if !self.patrol_reached(slot, p) {
                        let target = self.patrol_target(p);
                        self.issue_life_order(slot, [target.x, target.y, target.z], &mut civ.retry);
                    }
                } else {
                    if civ.place.is_none() {
                        civ.place = (0..self.life.places.len()).find(|i| occupied.insert(*i));
                    }
                    if let Some(place) = civ.place {
                        let p = self.life.places[place];
                        civ.arrived = self.life_reached(slot, p);
                        if !civ.arrived && !self.issue_life_order(slot, p, &mut civ.retry) {
                            occupied.remove(&place);
                            civ.place = None;
                        }
                    }
                }
            }
            self.life.civilians = civilians;
        }
        if !self.life.dogs.is_empty() {
            // Reserve ongoing contacts before iterating so a lower slot cannot
            // steal a bite already in progress, including after snapshot restore.
            let mut occupied = BTreeSet::new();
            for (_, dog) in self.life.dogs.values() {
                if let (Some(t), Some(_)) = (dog.target, dog.bite) {
                    occupied.insert((t.slot, t.generation));
                }
            }
            let mut slots: Vec<_> = self.life.dogs.keys().copied().collect();
            let start = (self.tick % slots.len() as u64) as usize;
            slots.rotate_left(start);
            for slot in slots {
                let (g, mut dog) = self.life.dogs[&slot].clone();
                if self.live_resident(slot).is_some_and(|r| r.generation == g) {
                    if dog.hunt { self.hunt_residents(slot, &mut dog); }
                    self.step_dog(slot, &mut dog, counters, &mut occupied);
                    self.life.dogs.insert(slot, (g, dog));
                } else {
                    self.life.dogs.remove(&slot);
                }
            }
        }
    }

    fn patrol_target(&self, p: [f32; 3]) -> Vec3 {
        let mut target = point(p);
        if self.nav.is_none() {
            target.y += crate::spawn_layout::CAPSULE_CENTER;
        }
        target
    }

    fn patrol_reached(&self, slot: usize, p: [f32; 3]) -> bool {
        let target = self.patrol_target(p);
        let a = &self.agents[slot];
        let arrived = a.order.source == OrderSource::Life
            && a.order.failure.is_none()
            && dist_sq3(a.order.target, target) <= super::ORDER_SAME_DIST_SQ;
        let reached = if arrived {
            a.point
        } else {
            point(p) + Vec3::new(0.0, crate::spawn_layout::CAPSULE_CENTER, 0.0)
        };
        self.life_reached(slot, [reached.x, reached.y, reached.z])
    }

    fn life_reached(&self, slot: usize, p: [f32; 3]) -> bool {
        let from = self.combat_ecs_pos(slot);
        dist_sq3(from, point(p)) <= AT_PLACE_SQ
            && super::clear_arrival(&self.physics, from, point(p))
    }

    fn issue_life_order(&mut self, slot: usize, p: [f32; 3], retry: &mut u64) -> bool {
        let order = self.agents[slot].order;
        if order.source == OrderSource::Life
            && order.failure.is_some()
            && dist_sq3(order.target, point(p)) <= super::ORDER_SAME_DIST_SQ
            && self.tick >= *retry
            && *retry == 0
        {
            *retry = self.tick.saturating_add(u64::from(self.hz));
            return false;
        }
        let ok = matches!(
            self.order_agent_to(slot, point(p), None, true, OrderSource::Life),
            super::OrderOutcome::Applied | super::OrderOutcome::Unchanged
        );
        *retry = if ok {
            0
        } else {
            self.tick.saturating_add(u64::from(self.hz))
        };
        ok
    }

    fn step_dog(&mut self, slot: usize, dog: &mut Dog, counters: &mut TickCounters,
        occupied: &mut BTreeSet<(usize, u32)>) {
        let Some(target) = dog
            .target
            .filter(|t| self.live_resident(t.slot) == Some(*t))
        else {
            if dog.target.take().is_some() {
                self.stop_life_order(slot);
            }
            dog.bite = None;
            return;
        };
        let hp = self.combat_hp(slot);
        if self.foreign_life_order(slot) || self.critical_action(slot) {
            dog.bite = None;
            return;
        }
        let from = self.combat_ecs_pos(slot);
        let to = self.combat_ecs_pos(target.slot);
        let can_contact = || {
            (from.y - to.y).abs() <= 0.8
                && dist_sq3(from, to) <= dog.profile.reach * dog.profile.reach
                && self.net_observed_los([from.x, from.y + 0.45, from.z], [to.x, to.y, to.z])
        };
        if let Some(mut bite) = dog.bite {
            if hp < bite.start_hp || self.tick >= bite.end {
                dog.bite = None;
                return;
            }
            if !bite.contacted && self.tick >= bite.contact {
                bite.contacted = true;
                if can_contact() {
                    if self.combat.enabled {
                        let before = self.combat_hp(target.slot);
                        let after = (before - dog.profile.damage).max(0.0);
                        self.combat_set_hp(target.slot, after);
                        self.combat_on_damaged(
                            slot,
                            target.slot,
                            before,
                            after,
                            self.tick,
                            counters,
                        );
                        counters.non_ballistic_hits += 1;
                        counters.damage_total += f64::from(before - after);
                    } else {
                        self.apply_physics_damage(target.slot, dog.profile.damage);
                    }
                }
            }
            dog.bite = Some(bite);
        } else if can_contact() {
            self.stop_life_order(slot);
            if !occupied.insert((target.slot, target.generation)) {
                return;
            }
            let duration = (dog.profile.seconds * self.hz as f32).ceil().max(2.0) as u64;
            let contact =
                (dog.profile.seconds * self.hz as f32 * dog.profile.contact_phase).ceil() as u64;
            dog.bite = Some(Bite {
                start: self.tick,
                contact: self.tick.saturating_add(contact.clamp(1, duration - 1)),
                end: self.tick.saturating_add(duration),
                contacted: false,
                start_hp: hp,
            });
        } else if (!dog.hunt || dog.last_contact == self.tick) && (dog.hunt || self.tick % (u64::from(self.hz) / 4).max(1) == 0) {
            self.order_agent_to(slot, to, Some(4.0), true, OrderSource::Life);
        }
    }
}

fn point(p: [f32; 3]) -> Vec3 {
    Vec3::new(p[0], p[1], p[2])
}

#[cfg(test)]
mod tests {
    use gwe_assets_xray::level::{CformFace, CformMesh};

    use super::*;
    use crate::sim::SimConfig;

    struct Room {
        root: std::path::PathBuf,
        floor: CformMesh,
    }

    impl Room {
        fn new(tag: &str) -> Self {
            let root = std::env::temp_dir().join(format!("gwe-life-{}-{tag}", std::process::id()));
            std::fs::create_dir_all(root.join("gamedata")).unwrap();
            let face = |v| CformFace {
                v,
                material: 0,
                suppress_shadows: false,
                suppress_wm: false,
                sector: 0,
            };
            let floor = CformMesh {
                version: 4,
                declared_verts: 4,
                declared_faces: 2,
                aabb: [-20.0, 0.0, -20.0, 20.0, 0.0, 20.0],
                vertices: vec![
                    [-20.0, 0.0, -20.0],
                    [-20.0, 0.0, 20.0],
                    [20.0, 0.0, 20.0],
                    [20.0, 0.0, -20.0],
                ],
                faces: vec![face([0, 1, 2]), face([0, 2, 3])],
                trailing_bytes: 0,
            };
            Self { root, floor }
        }

        fn world(&self, n: usize) -> WorldSim {
            self.world_with_combat(n, false)
        }

        fn world_with_combat(&self, n: usize, combat: bool) -> WorldSim {
            WorldSim::new_with_cform(
                &SimConfig {
                    root: self.root.display().to_string(),
                    level: "life-test".into(),
                    agents: n,
                    combat,
                    no_nav: true,
                    plan_budget_us: 0,
                    nav_budget_us: 0,
                    ..Default::default()
                },
                Some((&self.floor, 116)),
            )
            .unwrap()
        }
    }

    impl Drop for Room {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    fn dog() -> DogProfile {
        DogProfile {
            clip: "stand_attack_0".into(),
            seconds: 0.5,
            contact_phase: 0.2,
            reach: 1.5,
            damage: 15.0,
        }
    }

    fn relocate(sim: &mut WorldSim, slot: usize, p: [f32; 3]) {
        assert!(sim.remove_agent(slot));
        assert!(sim.respawn_agent(slot, Some(point(p))));
    }

    #[test]
    fn quiet_camp_releases_places_and_keeps_reciprocal_meeting() {
        let room = Room::new("camp");
        let mut sim = room.world(3);
        sim.configure_campaign_clock(12 * 3_600_000, 1).unwrap();
        for (slot, x) in [(0, 0.0), (1, 2.0), (2, 5.0)] {
            relocate(&mut sim, slot, [x, 0.92, 0.0]);
            sim.assign_civilian(slot, None).unwrap();
        }
        sim.add_camp_place([0.0, 0.92, 0.0]).unwrap();
        sim.add_camp_place([2.0, 0.92, 0.0]).unwrap();
        sim.tick();
        assert_eq!(sim.civilian_duty(0), Some(CivilianDuty::Meeting(1)));
        assert_eq!(sim.civilian_duty(1), Some(CivilianDuty::Meeting(0)));
        assert_eq!(sim.civilian_duty(2), Some(CivilianDuty::Waiting));
        assert!(sim.remove_agent(0));
        sim.tick();
        assert!(sim.civilian_duty(0).is_none());
        assert_eq!(sim.life.civilians[&2].1.place, Some(0));
        for _ in 0..400 {
            let step = sim.tick();
            assert_eq!((step.alerts, step.wounds, step.kills), (0, 0, 0));
        }
        assert_eq!(sim.agent_hp(1), 100.0);
        assert_eq!(sim.agent_hp(2), 100.0);
    }

    #[test]
    fn patrol_advances_at_its_waypoint_and_switches_to_camp_at_night() {
        let room = Room::new("patrol");
        let mut sim = room.world(1);
        sim.configure_campaign_clock(22 * 3_600_000 - 1000, 1)
            .unwrap();
        relocate(&mut sim, 0, [0.0, 0.92, 0.0]);
        sim.life.routes.insert(
            "sentry".into(),
            vec![
                Waypoint {
                    p: [0.0, 0.0, 0.0],
                    next: Some(1),
                },
                Waypoint {
                    p: [5.0, 0.0, 0.0],
                    next: Some(0),
                },
            ],
        );
        sim.add_camp_place([0.0, 0.92, 0.0]).unwrap();
        sim.assign_civilian(0, Some("sentry")).unwrap();
        sim.tick();
        assert_eq!(sim.life.civilians[&0].1.cursor, 1);
        assert_eq!(sim.agent_goal(0).unwrap().x, 5.0);
        for _ in 0..70 {
            sim.tick();
        }
        assert_eq!(sim.life.civilians[&0].1.cursor, 1);
        assert_eq!(sim.life.civilians[&0].1.place, Some(0));
        assert_eq!(sim.agent_goal(0).unwrap().x, 0.0);
    }

    #[test]
    fn hunting_dog_uses_second_ray_when_first_resident_is_nearest() {
        use gwe_physics::{BodyDesc, ColliderShape, PhysicsWorld, Vec3 as V};
        let room = Room::new("second-ray");
        let mut sim = room.world(3);
        sim.physics.add_body(&BodyDesc::static_body(ColliderShape::cuboid(0.25, 2., 2.))
            .at(V::new(2., 1., 0.))).unwrap();
        for (i, x) in [0., 4., -8.].into_iter().enumerate() {
            relocate(&mut sim, i, [x, 0.92, 0.]);
            if i != 0 { sim.assign_civilian(i, None).unwrap(); }
        }
        sim.assign_hunting_dog(0, dog()).unwrap();
        sim.physics.step(1. / 60.);
        sim.tick();
        assert_eq!(sim.life.dogs[&0].1.target.unwrap().slot, 2);
    }

    #[test]
    fn hunting_dog_checks_beyond_two_occluded_residents() {
        use gwe_physics::{BodyDesc, ColliderShape, PhysicsWorld, Vec3 as V};
        let room = Room::new("hidden");
        let mut sim = room.world(4);
        sim.physics.add_body(&BodyDesc::static_body(ColliderShape::cuboid(0.25, 2., 2.))
            .at(V::new(2., 1., 0.))).unwrap();
        for (i, x) in [0., 4., 6., -8.].into_iter().enumerate() {
            relocate(&mut sim, i, [x, 0.92, 0.]);
            if i != 0 { sim.assign_civilian(i, None).unwrap(); }
        }
        sim.assign_hunting_dog(0, dog()).unwrap();
        sim.physics.step(1. / 60.);
        sim.tick();
        assert!(sim.life.dogs[&0].1.target.is_none());
        for _ in 0..32 { sim.tick(); }
        assert_eq!(sim.life.dogs[&0].1.target.unwrap().slot, 3);
    }

    #[test]
    fn hunting_dog_ignores_unassigned_slots_and_forgets_recycled_prey() {
        let room = Room::new("hunter");
        let mut sim = room.world(3);
        for (i,x) in [0.,1.,4.].into_iter().enumerate() { relocate(&mut sim, i, [x,0.92,0.]); }
        sim.assign_civilian(2,None).unwrap();
        sim.assign_hunting_dog(0,dog()).unwrap();
        sim.tick();
        assert_eq!(sim.life.dogs[&0].1.target.unwrap().slot, 2);
        let mut resumed = room.world(3);
        resumed.load_snapshot(&sim.save_snapshot().unwrap()).unwrap();
        relocate(&mut resumed, 2, [1.1,0.92,0.0]);
        for _ in 0..32 { resumed.tick(); }
        assert!(resumed.life.dogs[&0].1.hunt);
        assert!(resumed.life.dogs[&0].1.target.is_none());
        assert_eq!(resumed.agent_hp(2),100.);
    }

    fn mutant_fixture(room: &Room, mode: gwe_configs::zone_tactics::Mode) -> WorldSim {
        let mut sim = room.world_with_combat(7, true);
        let mut policy = gwe_configs::zone_tactics::Policy::parse(
            include_str!("../../../plans/zone-tactics/zone_tactics.ltx"), 60,
        ).unwrap();
        policy.mode = mode;
        policy.coordinate = false;
        sim.combat.zone_policy = Some(policy);
        for slot in [1, 3, 5] {
            assert!(sim.remove_agent(slot));
        }
        for (slot, x) in [(0, 0.0), (2, 1.1), (4, -5.0), (6, -8.0)] {
            relocate(&mut sim, slot, [x, 0.92, 0.0]);
        }
        // Slot 6 shares synthetic parity and belongs to a different squad.
        sim.agents[6].squad = Some(super::super::PARTY_BASE + 2);
        sim.assign_civilian(2, None).unwrap();
        sim.assign_hunting_dog(0, dog()).unwrap();
        for _ in 0..15 {
            sim.tick();
            if sim.agent_hp(2) < 100.0 {
                break;
            }
        }
        assert_eq!(sim.agent_hp(2), 85.0);
        sim
    }

    #[test]
    #[ignore = "requires installed Factory, ALife and dog assets"]
    fn p115_factory_confirmed_bite_and_support() {
        let root = std::env::var("GWE_ROOT").unwrap();
        let mut sim = WorldSim::new(&SimConfig {
            root: root.clone(), level: "factory".into(), agents: 7, combat: true,
            plan_budget_us: 0, nav_budget_us: 0, ..Default::default()
        }).unwrap();
        let mut policy = gwe_configs::zone_tactics::Policy::parse(
            include_str!("../../../plans/zone-tactics/zone_tactics.ltx"), 60,
        ).unwrap();
        policy.mode = gwe_configs::zone_tactics::Mode::Combat;
        sim.combat.zone_policy = Some(policy);
        let base = sim.agent_position(0).unwrap();
        for slot in [1, 3, 5] {
            assert!(sim.remove_agent(slot));
        }
        for (slot, x) in [(2, 1.1), (4, -4.0), (6, -6.0)] {
            assert!(sim.remove_agent(slot));
            assert!(sim.respawn_agent(slot, Some(Vec3::new(base.x + x, base.y, base.z))));
        }
        sim.assign_civilian(2, None).unwrap();
        sim.assign_hunting_dog(0, DogProfile::load_dog_cute(&root).unwrap()).unwrap();
        assert!(!sim.alife_slot_live(0));
        for _ in 0..156 {
            sim.tick();
        }
        let m = sim.mutant_support_metrics();
        assert!(m.threats > 0 && m.assigned > 0 && m.held_fire_behind > 0, "{m:?}");
    }

    #[test]
    fn zone_mutant_help_observes_and_recruits_only_in_combat() {
        use gwe_configs::zone_tactics::Mode;

        let room = Room::new("mutant-modes");
        let off = mutant_fixture(&room, Mode::Off);
        let observe = mutant_fixture(&room, Mode::Observe);
        assert_eq!(off.save_snapshot().unwrap(), observe.save_snapshot().unwrap());
        assert_eq!(off.mutant_support_metrics().threats, 0);
        assert!(observe.mutant_support_metrics().candidates >= 1);
        assert_eq!(observe.mutant_support_metrics().assigned, 0);

        let combat = mutant_fixture(&room, Mode::Combat);
        assert_eq!(combat.mutant_support_metrics().threats, 1);
        assert_eq!(combat.agent_combat_target(4), Some(0));
        assert_eq!(combat.agent_combat_target(6), None);

        let mut restored = room.world_with_combat(7, true);
        restored.combat.zone_policy = combat.combat.zone_policy;
        restored.load_snapshot(&combat.save_snapshot().unwrap()).unwrap();
        assert_eq!(restored.agent_combat_target(4), Some(0));
        assert!(restored.remove_agent(0));
        assert_eq!(restored.agent_combat_target(4), None);
    }

    #[test]
    fn zone_mutant_guard_holds_ammo_for_ally_behind_target() {
        use gwe_configs::zone_tactics::Mode;

        let room = Room::new("mutant-guard");
        let mut sim = mutant_fixture(&room, Mode::Combat);
        let ammo = sim.agent_ammo(4);
        for _ in 0..24 {
            sim.tick();
            if sim.mutant_support_metrics().held_fire_behind != 0 {
                break;
            }
        }
        assert!(sim.mutant_support_metrics().held_fire_behind > 0);
        assert_eq!(sim.agent_ammo(4), ammo);

        // Disable the independent guard and let the queued fire action retry.
        sim.combat.zone_policy.as_mut().unwrap().guard_allies = false;
        for _ in 0..24 {
            sim.tick();
            if sim.agent_ammo(4) < ammo {
                break;
            }
        }
        assert!(sim.agent_ammo(4) < ammo);
    }

    #[test]
    fn pack_shares_one_contact_window_across_save() {
        let room = Room::new("pack");
        let mut sim = room.world(3);
        for (i, x) in [-1.1, 0.0, 1.1].into_iter().enumerate() {
            relocate(&mut sim, i, [x, 0.92, 0.0]);
        }
        sim.assign_civilian(1, None).unwrap();
        for i in [0, 2] { sim.assign_dog(i, dog(), Some(1)).unwrap(); }
        sim.tick();
        let data = sim.save_snapshot().unwrap();
        let mut restored = room.world(3);
        restored.load_snapshot(&data).unwrap();
        for _ in 0..15 {
            restored.tick();
            assert_ne!(restored.dog_pose(0).is_some(), restored.dog_pose(2).is_some());
        }
        assert_eq!(restored.agent_hp(1), 85.0);
    }

    #[test]
    fn dog_bite_is_generation_safe_and_survives_snapshot_once() {
        let room = Room::new("bite");
        let mut sim = room.world(2);
        relocate(&mut sim, 0, [0.0, 0.92, 0.0]);
        relocate(&mut sim, 1, [1.1, 0.92, 0.0]);
        sim.assign_civilian(1, None).unwrap();
        sim.assign_dog(0, dog(), Some(1)).unwrap();
        sim.tick();
        assert!(sim.dog_pose(0).is_some());
        assert_eq!(sim.agent_hp(1), 100.0);
        let snapshot = sim.save_snapshot().unwrap();
        let mut restored = room.world(2);
        restored.load_snapshot(&snapshot).unwrap();
        for _ in 0..20 {
            restored.tick();
        }
        assert_eq!(restored.agent_hp(1), 85.0);
        let after_contact = restored.save_snapshot().unwrap();
        restored.load_snapshot(&after_contact).unwrap();
        for _ in 0..5 {
            restored.tick();
        }
        assert_eq!(restored.agent_hp(1), 85.0);

        let before = sim.agent_identity(1).unwrap();
        relocate(&mut sim, 1, [1.1, 0.92, 0.0]);
        let after = sim.agent_identity(1).unwrap();
        assert_ne!(before, after);
        sim.assign_civilian(1, None).unwrap();
        for _ in 0..20 {
            sim.tick();
        }
        assert!(sim.dog_pose(0).is_none());
        assert_eq!(sim.agent_hp(1), 100.0);
    }
}
