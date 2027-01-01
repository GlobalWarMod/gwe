//! Items gameplay layer for the app (wave 15B): item registry, live inventory
//! / actor state shared with the Lua API (`gwe.items.*`, `gwe.inventory.*`,
//! `gwe.actor.*`), the `level.spawn` item list and nearest-item pickup.
//!
//! * [`ItemsApp::load`] reads the item configs (`gwe-items`), spawns the
//!   inventory + actor handles and builds the world item list from
//!   `levels/<level>/level.spawn`, mapping each spawn object to the static
//!   visual records of the level (`LevelAssets::static_visuals`).
//! * [`ItemsApp::try_pickup`] (bound to `Interact` / `E` in `--play`) picks the
//!   nearest un-taken item within 2 m in a ±60° cone in front of the player:
//!   adds it to the inventory, marks it taken, collects its visual ids to hide
//!   in the culler (`CullContext::hide_visuals`) and logs the `pickup:` line.
//!   [`ItemsApp::try_pickup_in_world`] additionally verifies that the straight
//!   segment from the eye to the item's centre is not blocked by the static
//!   level geometry (plan 55 B5: no picking through walls/doors); candidates
//!   are tried nearest first, so a hidden item never shields a visible one.
//!   Without a physics world (`try_pickup`, `selftest_pickup`) the cone/range
//!   rule alone applies (no obstacle data available). World items have no
//!   container representation in the runtime: every item is reachable directly
//!   at its own position.
//! * Picked-up visuals are hidden by filtering them out of the cull draw list;
//!   the world GPU buffers are never rebuilt.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::path::Path;

use gwe_alife::spawn::SpawnFile;
use gwe_items::{ItemRegistry, WorldItem};
use gwe_lua_api::{ActorState, SharedActor, SharedInventory, SharedItems};
use gwe_physics::{BodyId, PhysicsWorld, Vec3 as PhysVec3};

/// Pickup radius in metres (horizontal distance from the player's eye).
pub const PICKUP_RADIUS: f32 = 2.0;
/// Vertical pickup tolerance in metres (|item.y − eye.y|). Mirrored by the server
/// (`intents::PICKUP_VERTICAL_TOLERANCE`).
pub const PICKUP_VERTICAL_TOLERANCE: f32 = 2.0;
/// Pickup cone half-angle in degrees (±60° in front of the player).
pub const PICKUP_HALF_ANGLE_DEG: f32 = 60.0;
/// Endpoint tolerance of the pickup reach ray (metres): a hit closer than this to the
/// item's centre does not block the pick (the floor the item rests on / its own surface).
/// Same 5 cm rule as the combat LOS (`gwe-sim/src/combat.rs`); mirrored by the server
/// (`intents::PICKUP_LOS_ENDPOINT_TOLERANCE`).
pub const PICKUP_LOS_ENDPOINT_TOLERANCE: f32 = 0.05;

/// Result of one successful pickup.
#[derive(Clone, Debug)]
pub struct Pickup {
    /// Picked item section.
    pub section: String,
    /// Picked stack count.
    pub count: u32,
    /// Wallet balance after the pickup.
    pub money: i64,
    /// Inventory weight in kg after the pickup.
    pub weight: f32,
    /// Number of taken items.
    pub taken: usize,
    /// Total item spawns on the level.
    pub total: usize,
    /// Visual ids of the picked object to hide in the culler.
    pub visual_ids: Vec<u32>,
}

/// Item gameplay state of the application (registry + world items).
pub struct ItemsApp {
    items: SharedItems,
    inventory: SharedInventory,
    actor: SharedActor,
    fields: std::sync::Arc<crate::actor_environment::Fields>,
    condition_rates: gwe_lua_api::ConditionRates,
    stamina_rates: crate::actor_environment::StaminaRates,
    load_cache: crate::actor_environment::LoadCache,
    world: Vec<WorldItem>,
    detector_profiles: BTreeMap<String, DetectorProfile>,
    detector_cells: BTreeMap<(i32, i32), Vec<usize>>,
    detector_scan: DetectorScan,
    /// Static visual ids per `spawn_id` (one per model part).
    visuals_by_spawn: HashMap<u32, Vec<u32>>,
    /// Stable hidden keys (plan 101A/S2): `spawn_id` of every taken world
    /// item. This is the canonical state; the culler mask below is derived
    /// from it through the current `visuals_by_spawn` mapping.
    hidden_spawns: BTreeSet<u32>,
    /// Visual ids hidden in the culler, derived from `hidden_spawns` and the
    /// current `spawn_id -> visuals` mapping of this level.
    hidden_visuals: BTreeSet<u32>,
    taken: usize,
    registry_ms: f64,
    level: Option<String>,
    spawn_items: usize,
    spawn_with_visuals: usize,
    spawn_warning: Option<String>,
}


const DETECTOR_CELL_METRES: f32 = 16.0;
const DETECTOR_SCAN_SECONDS: f32 = 0.125;

fn detector_cell(x: f32, z: f32) -> (i32, i32) {
    ((x / DETECTOR_CELL_METRES).floor() as i32, (z / DETECTOR_CELL_METRES).floor() as i32)
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct DetectorSignal {
    target: usize,
    pub distance: f32,
    pub revealed: bool,
    radius: f32,
}

#[derive(Default)]
struct DetectorScan {
    equipment: Option<(u64, Option<u64>)>,
    signal: Option<DetectorSignal>,
    until_scan: f32,
    until_beep: f32,
}

#[derive(Debug)]
struct DetectorProfile {
    radius: f32,
    reveal_radius: f32,
    targets: BTreeSet<String>,
}

fn detector_profiles(registry: &ItemRegistry) -> BTreeMap<String, DetectorProfile> {
    let Some(configs) = registry.configs() else {
        return BTreeMap::new();
    };
    registry.defs().iter().filter_map(|item| {
        if !matches!(item.class.trim(), "DET_SIMP" | "DET_ADVA" | "DET_ELIT" | "DET_SCIE") {
            return None;
        }
        let read_radius = |key| {
            configs.value(&item.section, key)?.trim().parse::<f32>().ok()
                .filter(|radius| radius.is_finite() && *radius > 0.0)
        };
        let radius = read_radius("af_radius")?;
        let reveal_radius = read_radius("af_vis_radius").unwrap_or(radius).min(radius);
        let targets = configs.resolved_items(&item.section).into_iter()
            .filter(|(key, _)| key.strip_prefix("af_class_").is_some_and(|id| id.parse::<u32>().is_ok()))
            .map(|(_, value)| value.trim().trim_matches('"').to_ascii_lowercase())
            .collect();
        Some((item.section.clone(), DetectorProfile { radius, reveal_radius, targets }))
    }).collect()
}

impl ItemsApp {
    /// Exchange level-local loot and visual mappings without invalidating
    /// existing actor, inventory or registry handles held by Lua and the HUD.
    pub(crate) fn swap_level(&mut self, other: &mut Self) {
        use std::mem::swap;
        swap(&mut self.world, &mut other.world);
        swap(&mut self.detector_cells, &mut other.detector_cells);
        self.detector_scan = DetectorScan::default();
        other.detector_scan = DetectorScan::default();
        swap(&mut self.fields, &mut other.fields);
        swap(&mut self.visuals_by_spawn, &mut other.visuals_by_spawn);
        swap(&mut self.hidden_spawns, &mut other.hidden_spawns);
        swap(&mut self.hidden_visuals, &mut other.hidden_visuals);
        swap(&mut self.taken, &mut other.taken);
        swap(&mut self.level, &mut other.level);
        swap(&mut self.spawn_items, &mut other.spawn_items);
        swap(&mut self.spawn_with_visuals, &mut other.spawn_with_visuals);
        swap(&mut self.spawn_warning, &mut other.spawn_warning);
    }

    fn base(registry: ItemRegistry, registry_ms: f64) -> Self {
        let condition_rates = registry.configs().map_or_else(
            gwe_lua_api::ConditionRates::default,
            |configs| crate::actor_environment::condition_rates(configs),
        );
        let stamina_rates = registry.configs().map_or_else(
            crate::actor_environment::StaminaRates::default,
            |configs| crate::actor_environment::StaminaRates::from_configs(configs),
        );
        let detector_profiles = detector_profiles(&registry);
        let items = SharedItems::new(registry);
        let inventory = SharedInventory::empty();
        let actor = SharedActor::new(
            ActorState {
                hp: 100.0,
                max_hp: 100.0,
                stamina: 100.0,
                max_stamina: 100.0,
                ammo: 8,
                max_ammo: 30,
            },
            inventory.clone(),
        );
        Self {
            items,
            inventory,
            actor,
            fields: Default::default(),
            condition_rates,
            stamina_rates,
            load_cache: Default::default(),
            world: Vec::new(),
            detector_profiles,
            detector_cells: BTreeMap::new(),
            detector_scan: DetectorScan::default(),
            visuals_by_spawn: HashMap::new(),
            hidden_spawns: BTreeSet::new(),
            hidden_visuals: BTreeSet::new(),
            taken: 0,
            registry_ms,
            level: None,
            spawn_items: 0,
            spawn_with_visuals: 0,
            spawn_warning: None,
        }
    }

    /// Loads the item registry from `root` (`<game>` or its `gamedata/`), the
    /// spawn item list of `level` (when given and readable) and maps spawn
    /// objects to the static visual records `static_visuals`
    /// (`(spawn_id, visual_id)` pairs from `LevelAssets::static_visuals`).
    #[cfg(test)]
    pub fn load(root: &str, level: Option<&str>, static_visuals: &[(u32, u32)]) -> Self {
        Self::install(root, level, static_visuals, None, None)
    }

    pub(crate) fn install(
        root: &str,
        level: Option<&str>,
        static_visuals: &[(u32, u32)],
        prepared: Option<ItemRegistry>,
        prepared_spawn: Option<SpawnFile>,
    ) -> Self {
        let _z = gwe_profiler::zone!("items/load");
        let registry = prepared.unwrap_or_else(|| ItemRegistry::load(Path::new(root)));
        let registry_ms = registry.stats().load_ms;
        let mut app = Self::base(registry, registry_ms);
        for (spawn_id, visual) in static_visuals {
            app.visuals_by_spawn
                .entry(*spawn_id)
                .or_default()
                .push(*visual);
        }
        if let Some(level) = level {
            if let Some(spawn) = prepared_spawn {
                app.level = Some(level.to_owned());
                app.install_spawn(level, spawn);
            } else {
                app.load_spawn(root, level);
            }
        }
        app
    }

    /// Reads `levels/<level>/level.spawn` and builds the world item list.
    ///
    /// The root is resolved once with [`gwe_assets::resolve_gamedata_path`]
    /// (the same rule as `GameDataRoot`): the installation directory, its
    /// `gamedata/` directory and mixed-case `GameData` all name one data
    /// directory, so a second `gamedata` segment is never appended (95 N3).
    fn load_spawn(&mut self, root: &str, level: &str) {
        self.level = Some(level.to_owned());
        let root_path = Path::new(root);
        let gamedata = gwe_assets::resolve_gamedata_path(root_path);
        let spawn_path = gamedata
            .join("levels")
            .join(level)
            .join("level.spawn");
        let bytes = match fs::read(&spawn_path) {
            Ok(b) => b,
            Err(e) => {
                let msg = format!("{}: {e}", spawn_path.display());
                log::warn!(target: "items", "items: level.spawn not readable ({msg})");
                self.spawn_warning = Some(msg);
                return;
            }
        };
        let spawn = match SpawnFile::parse_level_spawn(&bytes) {
            Ok(s) => s,
            Err(e) => {
                let msg = format!("{}: {e}", spawn_path.display());
                log::warn!(target: "items", "items: level.spawn parse failed ({msg})");
                self.spawn_warning = Some(msg);
                return;
            }
        };
        self.install_spawn(level, spawn);
    }

    fn install_spawn(&mut self, level: &str, spawn: SpawnFile) {
        if let Some(configs) = self.items.registry().configs() {
            self.fields = std::sync::Arc::new(crate::actor_environment::Fields::from_spawn(configs, &spawn));
        }
        let checked = gwe_items::items_from_spawn_checked(&spawn.objects, self.items.registry());
        if !checked.issues.is_empty() || !checked.owned.is_empty() {
            log::warn!(
                target: "items",
                "items: spawn validation on level '{level}': {} free, {} owned, {} rejected ({:?})",
                checked.items.len(),
                checked.owned.len(),
                checked.issues.len(),
                checked.issues.first()
            );
        }
        let mut world = checked.items;
        for item in &mut world {
            if let Some(visuals) = self.visuals_by_spawn.get(&item.spawn_id) {
                item.visual_index = visuals.first().copied();
            }
        }
        self.spawn_items = world.len();
        self.spawn_with_visuals = world.iter().filter(|w| w.visual_index.is_some()).count();
        self.world = world;
        self.rebuild_detector_index();
    }

    /// Short report line printed to the app summary and log.
    pub fn report_line(&self) -> String {
        let s = self.items.registry().stats();
        format!(
            "items: {} definitions (weapons {}, ammo {}, items {}, outfits {}) | {} spawn items on level{}, {} with visuals | registry {:.1} ms",
            s.total,
            s.weapons,
            s.ammo,
            s.items,
            s.outfits,
            self.spawn_items,
            match &self.level {
                Some(level) => format!(" '{level}'"),
                None => String::new(),
            },
            self.spawn_with_visuals,
            self.registry_ms
        )
    }

    /// Shared item registry handle (`gwe.items.*`).
    pub fn shared_items(&self) -> SharedItems {
        self.items.clone()
    }

    /// Shared inventory + wallet handle (`gwe.inventory.*`).
    pub fn shared_inventory(&self) -> SharedInventory {
        self.inventory.clone()
    }

    pub(crate) fn environment(&self) -> crate::actor_environment::ActorEnvironment {
        crate::actor_environment::ActorEnvironment {
            fields: self.fields.clone(),
            rates: self.condition_rates,
            stamina: self.stamina_rates,
            load_cache: self.load_cache.clone(),
            items: self.items.clone(),
            actor: self.actor.clone(),
        }
    }

    /// Shared actor vitals handle (`gwe.actor.*`).
    pub fn shared_actor(&self) -> SharedActor {
        self.actor.clone()
    }

    /// Publish the startup UI's actor and the same wallet its callbacks use.
    /// No game loop or save reader can observe an intermediate state here.
    pub fn install_ui_actor(&mut self, actor: SharedActor) {
        self.inventory = actor.inventory().clone();
        self.actor = actor;
        self.detector_scan = DetectorScan::default();
    }

    /// Live inventory (tests / host-side reads).
    #[allow(dead_code)]
    pub fn inventory(&self) -> &SharedInventory {
        &self.inventory
    }

    /// Live actor state (tests / host-side reads).
    #[allow(dead_code)]
    pub fn actor(&self) -> &SharedActor {
        &self.actor
    }

    /// Item registry handle.
    #[allow(dead_code)]
    pub fn items(&self) -> &SharedItems {
        &self.items
    }

    /// All world item spawns of the level (spawn order).
    #[allow(dead_code)]
    pub fn world(&self) -> &[WorldItem] {
        &self.world
    }

    /// Visual ids currently hidden (picked-up items), derived from the stable
    /// `spawn_id` keys and the current static visuals of this level.
    #[allow(dead_code)]
    pub fn hidden_visuals(&self) -> &BTreeSet<u32> {
        &self.hidden_visuals
    }

    /// Stable keys (`spawn_id`) of the taken world items whose visuals are
    /// hidden (plan 101A/S2).
    pub fn hidden_spawns(&self) -> &BTreeSet<u32> {
        &self.hidden_spawns
    }

    /// Recomputes the culler mask from `hidden_spawns` and the current
    /// `visuals_by_spawn` map (stable-key rule, plan 101A/S2).
    fn rebuild_hidden_visuals(&mut self) {
        self.hidden_visuals.clear();
        for spawn_id in &self.hidden_spawns {
            if let Some(visuals) = self.visuals_by_spawn.get(spawn_id) {
                self.hidden_visuals.extend(visuals.iter().copied());
            }
        }
    }

    /// Static visual ids of a spawn object (one per model part).
    pub fn visuals_for_spawn(&self, spawn_id: u32) -> &[u32] {
        self.visuals_by_spawn
            .get(&spawn_id)
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }

    /// Map of `spawn_id -> visual ids` (sorted for deterministic output).
    #[allow(dead_code)]
    pub fn spawn_visuals(&self) -> BTreeMap<u32, Vec<u32>> {
        self.visuals_by_spawn
            .iter()
            .map(|(k, v)| (*k, v.clone()))
            .collect()
    }

    /// Number of taken (picked-up) items.
    #[allow(dead_code)]
    pub fn taken(&self) -> usize {
        self.taken
    }

    /// Number of item spawns on the level.
    #[allow(dead_code)]
    pub fn total(&self) -> usize {
        self.world.len()
    }

    /// Warning collected while loading `level.spawn` (if any).
    #[allow(dead_code)]
    pub fn spawn_warning(&self) -> Option<&str> {
        self.spawn_warning.as_deref()
    }

    /// Attempts to pick the nearest un-taken item within [`PICKUP_RADIUS`] in
    /// a ±[`PICKUP_HALF_ANGLE_DEG`] cone in front of the player's eye
    /// (`eye` + horizontal `yaw` in radians, X-Ray convention: forward is
    /// `(-sin yaw, 0, -cos yaw)`). Adds it to the inventory, hides its static
    /// visuals and logs `pickup: <section> (+N) | money M | weight W kg |
    /// taken T/M`. Returns `None` when nothing is in reach.
    ///
    /// Range/cone only: no obstacle check (there is no physics world in this
    /// call — self test and legacy callers). `--play` uses
    /// [`Self::try_pickup_in_world`].
    pub fn try_pickup(&mut self, eye: [f32; 3], yaw: f32) -> Option<Pickup> {
        self.try_pickup_in_world(eye, yaw, None, None)
    }

    /// Like [`Self::try_pickup`], and verifies the reach through the player's
    /// physics world (plan 55 B5): the straight segment from `eye` to the
    /// item's accessible point (its centre `item.position`) must not hit static
    /// level geometry or a movable body (a closed door blocks, an open/removed
    /// door does not). Character capsules — the picking player and any NPC — are
    /// ignored by the query, and `own_body` names the item's own collider (if
    /// the item has a physics body) so it never blocks its own pickup.
    ///
    /// Candidates inside the cone/range are tried nearest first; a hidden item
    /// never shields a reachable one behind it. `physics == None` keeps the
    /// cone/range-only rule of [`Self::try_pickup`]. World items have no
    /// container representation today: an item's position is always its
    /// accessible point.
    pub fn try_pickup_in_world(
        &mut self,
        eye: [f32; 3],
        yaw: f32,
        physics: Option<&dyn PhysicsWorld>,
        own_body: Option<BodyId>,
    ) -> Option<Pickup> {
        let idx = self.pickup_candidate(eye, yaw, physics, own_body)?;
        Some(self.take_pickup(idx))
    }

    fn equipped_detector(&self) -> Option<(u64, &DetectorProfile)> {
        self.inventory.with_read(|inventory| {
            let item = inventory.instances().find(|item| item.slot == Some(9))?;
            if item.condition == 0 {
                return None;
            }
            Some((item.id, self.detector_profiles.get(&item.section)?))
        })
    }

    fn rebuild_detector_index(&mut self) {
        self.detector_scan = DetectorScan::default();
        self.detector_cells.clear();
        for (index, item) in self.world.iter().enumerate() {
            if item.taken || !self.is_detector_target(&item.section) {
                continue;
            }
            let [x, _, z] = item.position;
            self.detector_cells.entry(detector_cell(x, z)).or_default().push(index);
        }
    }

    fn is_detector_target(&self, section: &str) -> bool {
        self.detector_profiles.values().any(|profile| profile.targets.contains(section))
    }

    fn detector_signal(&self, eye: [f32; 3]) -> Option<DetectorSignal> {
        let (_, detector) = self.equipped_detector()?;
        let eye = glam::Vec3::from_array(eye);
        let radius = detector.radius;
        let (min_x, min_z) = detector_cell(eye.x - radius, eye.z - radius);
        let (max_x, max_z) = detector_cell(eye.x + radius, eye.z + radius);
        let mut nearest = None::<DetectorSignal>;
        let mut visit = |indices: &[usize]| {
            for &target in indices {
                let item = &self.world[target];
                if item.taken || !detector.targets.contains(&item.section) {
                    continue;
                }
                let distance = eye.distance(glam::Vec3::from_array(item.position));
                if distance <= radius && nearest.is_none_or(|current| {
                    distance < current.distance || distance == current.distance && target < current.target
                }) {
                    nearest = Some(DetectorSignal {
                        target, distance, radius, revealed: distance <= detector.reveal_radius,
                    });
                }
            }
        };
        // Query occupied rows for large radii, bounded by the stored cells.
        if i64::from(max_x) - i64::from(min_x) >= 128 {
            for (&(_, z), indices) in self.detector_cells.range((min_x, i32::MIN)..=(max_x, i32::MAX)) {
                if (min_z..=max_z).contains(&z) {
                    visit(indices);
                }
            }
        } else {
            for x in min_x..=max_x {
                for (_, indices) in self.detector_cells.range((x, min_z)..=(x, max_z)) {
                    visit(indices);
                }
            }
        }
        nearest
    }

    /// The HUD reads a cached sample every frame. While the detector stays
    /// equipped, spatial queries are spaced 125 ms apart and never catch up in a burst.
    pub(crate) fn update_detector(
        &mut self,
        eye: Option<[f32; 3]>,
        dt: f32,
    ) -> (Option<DetectorSignal>, bool) {
        let Some(eye) = eye.filter(|eye| eye.iter().all(|v| v.is_finite())) else {
            self.detector_scan = DetectorScan::default();
            return (None, false);
        };
        if self.detector_cells.is_empty() {
            return (None, false);
        }
        let revision = self.inventory.revision();
        if self.detector_scan.equipment.is_none_or(|(cached, _)| cached != revision) {
            let detector = self.equipped_detector().map(|(id, _)| id);
            let previous = self.detector_scan.equipment.and_then(|(_, id)| id);
            if detector != previous {
                self.detector_scan = DetectorScan::default();
            }
            self.detector_scan.equipment = Some((revision, detector));
        }
        let equipment = self.detector_scan.equipment;
        if equipment.and_then(|(_, id)| id).is_none() {
            return (None, false);
        }
        if self.actor.snapshot().hp <= 0.0 {
            self.detector_scan = DetectorScan { equipment, ..DetectorScan::default() };
            return (None, false);
        }
        self.detector_scan.until_scan -= dt;
        self.detector_scan.until_beep -= dt;
        if self.detector_scan.until_scan <= 0.0 {
            self.detector_scan.signal = self.detector_signal(eye);
            self.detector_scan.until_scan = DETECTOR_SCAN_SECONDS;
        }
        let Some(signal) = self.detector_scan.signal else {
            self.detector_scan.until_beep = 0.0;
            return (None, false);
        };
        let period = 0.18 + (signal.distance / signal.radius) * 1.02;
        self.detector_scan.until_beep = self.detector_scan.until_beep.min(period);
        let beep = self.detector_scan.until_beep <= 0.0;
        if beep {
            self.detector_scan.until_beep = period;
        }
        (Some(signal), beep)
    }

    pub fn pickup_candidate(
        &self,
        eye: [f32; 3],
        yaw: f32,
        physics: Option<&dyn PhysicsWorld>,
        own_body: Option<BodyId>,
    ) -> Option<usize> {
        self.pickup_candidate_with_detector(eye, yaw, physics, own_body, true)
    }

    pub(crate) fn pickup_candidate_with_detector(
        &self,
        eye: [f32; 3],
        yaw: f32,
        physics: Option<&dyn PhysicsWorld>,
        own_body: Option<BodyId>,
        use_detector: bool,
    ) -> Option<usize> {
        let forward = [-yaw.sin(), -yaw.cos()];
        let min_dot = PICKUP_HALF_ANGLE_DEG.to_radians().cos();
        let detector = use_detector.then(|| self.equipped_detector()).flatten()
            .map(|(_, profile)| profile);
        let mut candidates: Vec<(f32, usize)> = Vec::new();
        for (idx, item) in self.world.iter().enumerate() {
            if item.taken {
                continue;
            }
            let dx = item.position[0] - eye[0];
            let dy = item.position[1] - eye[1];
            let dz = item.position[2] - eye[2];
            if !(dx.is_finite() && dy.is_finite() && dz.is_finite()) {
                continue;
            }
            if dy.abs() > PICKUP_VERTICAL_TOLERANCE {
                continue;
            }
            let horiz2 = dx * dx + dz * dz;
            if horiz2 > PICKUP_RADIUS * PICKUP_RADIUS {
                continue;
            }
            let dist = horiz2.sqrt();
            if dist > 0.05 {
                let dot = (dx * forward[0] + dz * forward[1]) / dist;
                if dot < min_dot {
                    continue;
                }
            }
            if use_detector && self.is_detector_target(&item.section)
                && !detector.is_some_and(|profile| profile.targets.contains(&item.section)
                    && dx * dx + dy * dy + dz * dz <= profile.reveal_radius.powi(2))
            {
                continue;
            }
            candidates.push((dist, idx));
        }
        // Nearest first, spawn order breaks ties; reachability is checked in
        // this order so the closest *reachable* item wins.
        candidates.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.1.cmp(&b.1)));
        candidates.into_iter().find_map(|(_, idx)| {
            let item = &self.world[idx];
            match physics {
                Some(physics)
                    if !pickup_line_clear(physics, eye, item.position, own_body) =>
                {
                    None
                }
                _ => Some(idx),
            }
        })
    }

    pub fn hide_picked_grenade(&mut self, spawn: u32) -> Vec<u32> {
        let Some(index) = self.world.iter().position(|item| {
            item.spawn_id == spawn && !item.taken
                && matches!(item.section.as_str(), "grenade_rgd5" | "grenade_f1")
        }) else {
            return Vec::new();
        };
        self.mark_taken(index)
    }

    pub fn hide_campaign_pickup(&mut self, spawn: u32) -> Vec<u32> {
        let Some(index) = self.world.iter().position(|item| item.spawn_id == spawn && !item.taken) else {
            return Vec::new();
        };
        self.mark_taken(index)
    }

    fn mark_taken(&mut self, index: usize) -> Vec<u32> {
        if self.detector_scan.signal.is_some_and(|signal| signal.target == index) {
            self.detector_scan = DetectorScan::default();
        }
        let item = &mut self.world[index];
        item.taken = true;
        let spawn_id = item.spawn_id;
        self.taken += 1;
        let visual_ids = self.visuals_for_spawn(spawn_id).to_vec();
        self.hidden_spawns.insert(spawn_id);
        self.hidden_visuals.extend(visual_ids.iter().copied());
        visual_ids
    }

    /// Picks up a level.spawn item in an offline world. Network replication
    /// has no spawn ID for ordinary items, so a client cannot address this
    /// local entry with an authoritative pickup intent.
    pub fn take_offline_pickup(&mut self, index: usize, networked: bool) -> Option<Pickup> {
        if networked || self.world.get(index)?.taken {
            return None;
        }
        Some(self.take_pickup(index))
    }

    /// Record authored quest pickups for the campaign VM as well as the local
    /// player. Its task manager reads its own inventory, which is persisted
    /// with campaign progress and transferred when the simulation changes maps.
    pub(crate) fn take_campaign_pickup(
        &mut self,
        index: usize,
        campaign: &SharedInventory,
    ) -> Result<Option<Pickup>, String> {
        let Some(item) = self.world.get(index).filter(|item| !item.taken) else {
            return Ok(None);
        };
        let quest_item = self.items.registry().configs()
            .and_then(|configs| configs.value(&item.section, "quest_item"))
            .is_some_and(|value| matches!(value.trim().to_ascii_lowercase().as_str(), "true" | "on" | "1"));
        if !quest_item {
            return Ok(Some(self.take_pickup(index)));
        }

        let old = campaign.count(&item.section);
        let new = campaign.try_add(&item.section, item.count)?;
        if let Err(error) = self.inventory.try_add(&item.section, item.count) {
            campaign.remove(&item.section, new - old);
            return Err(error);
        }
        Ok(Some(self.finish_pickup(index)))
    }

    pub fn take_pickup(&mut self, index: usize) -> Pickup {
        let item = &self.world[index];
        self.inventory.add(&item.section, item.count);
        self.finish_pickup(index)
    }

    fn finish_pickup(&mut self, index: usize) -> Pickup {
        let section = self.world[index].section.clone();
        let count = self.world[index].count;
        let visual_ids = self.mark_taken(index);
        let total = self.world.len();

        let weight = self.inventory.weight(self.items.registry());
        let money = self.inventory.money();

        let line = format!(
            "pickup: {} (+{}) | money {} | weight {:.2} kg | taken {}/{}",
            section, count, money, weight, self.taken, total
        );
        log::info!(target: "items", "{line}");
        Pickup {
            section,
            count,
            money,
            weight,
            taken: self.taken,
            total,
            visual_ids,
        }
    }

    /// Test constructor: synthetic world items over a real registry (no
    /// `level.spawn` read, no GPU).
    #[cfg(test)]
    pub(crate) fn from_parts(
        registry: ItemRegistry,
        world: Vec<WorldItem>,
        static_visuals: &[(u32, u32)],
    ) -> Self {
        let mut app = Self::base(registry, 0.0);
        for (spawn_id, visual) in static_visuals {
            app.visuals_by_spawn
                .entry(*spawn_id)
                .or_default()
                .push(*visual);
        }
        for item in world {
            let mut item = item;
            if let Some(visuals) = app.visuals_by_spawn.get(&item.spawn_id) {
                item.visual_index = visuals.first().copied();
            }
            app.world.push(item);
        }
        app.rebuild_detector_index();
        app.spawn_items = app.world.len();
        app.spawn_with_visuals = app.world.iter().filter(|w| w.visual_index.is_some()).count();
        app
    }
}

/// `true` when the straight segment from `from` (the player's eye) to `to` (the
/// item's accessible point, its centre) hits no obstacle in `physics` (plan 55
/// B5). The ray uses [`PhysicsWorld::cast_ray_world`], which skips every
/// character capsule (the picking player and all NPCs), so the picking
/// player's own capsule never blocks the reach while static geometry and
/// movable bodies (a closed door) do. `own_body` is the item's own collider
/// when it has one: a hit on it is the item itself, not an obstacle. A hit
/// within [`PICKUP_LOS_ENDPOINT_TOLERANCE`] of `to` (the floor the item rests
/// on, its own surface) does not block either. Mirrored by the server
/// (`net_app::intents::pickup_line_clear`).
pub(crate) fn pickup_line_clear(
    physics: &dyn PhysicsWorld,
    from: [f32; 3],
    to: [f32; 3],
    own_body: Option<BodyId>,
) -> bool {
    let dx = to[0] - from[0];
    let dy = to[1] - from[1];
    let dz = to[2] - from[2];
    let dist_sq = dx * dx + dy * dy + dz * dz;
    if !dist_sq.is_finite() {
        return false;
    }
    let dist = dist_sq.sqrt();
    if dist <= 1.0e-3 {
        return true;
    }
    let hit = physics.cast_ray_world(
        PhysVec3::new(from[0], from[1], from[2]),
        PhysVec3::new(dx, dy, dz),
        dist,
    );
    if !hit.hit {
        return true;
    }
    if own_body.is_some() && hit.body == own_body {
        return true;
    }
    hit.distance >= dist - PICKUP_LOS_ENDPOINT_TOLERANCE
}

impl ItemsApp {
    /// Picks the first un-taken world item by placing the player eye 1.2 m in
    /// front of it (self test helper: exercises the real [`ItemsApp::try_pickup`]
    /// cone/range code without GPU or input).
    pub fn selftest_pickup(&mut self) -> Option<Pickup> {
        let target = self
            .world
            .iter()
            .find(|item| !item.taken)
            .map(|item| item.position)?;
        self.try_pickup([target[0], target[1] + 1.0, target[2] + 1.2], 0.0)
    }

    /// Writes the mutable item gameplay state to a save section payload (plan
    /// 44A; version 2 plan 101A/S2): the world item list (spawn id, section,
    /// count, position, visual index, taken flag), the stable `spawn_id`
    /// keys of the hidden items and the taken counter. The item registry and
    /// `visuals_by_spawn` map are derived from the level and are not stored;
    /// the culler mask is recomputed from the keys and the held level's
    /// current static visuals on load.
    pub fn encode_state(&self, w: &mut gwe_save::Writer) {
        w.u32(self.world.len().min(u32::MAX as usize) as u32);
        for item in &self.world {
            w.u32(item.spawn_id);
            w.str(&item.section);
            w.u32(item.count);
            w.f32(item.position[0]);
            w.f32(item.position[1]);
            w.f32(item.position[2]);
            match item.visual_index {
                Some(index) => {
                    w.bool(true);
                    w.u32(index);
                }
                None => w.bool(false),
            }
            w.bool(item.taken);
        }
        w.u32(self.hidden_spawns.len().min(u32::MAX as usize) as u32);
        for spawn_id in &self.hidden_spawns {
            w.u32(*spawn_id);
        }
        w.u32(self.taken.min(u32::MAX as usize) as u32);
    }

    /// Restores the mutable item gameplay state from a save section payload
    /// written by [`Self::encode_state`]. The payload is fully decoded and
    /// validated into locals before the live state is replaced; an error
    /// leaves the current items untouched.
    pub fn decode_state(&mut self, r: &mut gwe_save::Reader<'_>) -> Result<(), String> {
        let (world,hidden_spawns,taken)=Self::parse_world(r)?;
        // Plan 101A/S2: the culler mask is recomputed from the stable spawn
        // keys and the current static visuals of this level; numeric ids of a
        // different layout are never reused.
        let mut hidden_visuals = BTreeSet::new();
        for spawn_id in &hidden_spawns {
            if let Some(visuals) = self.visuals_by_spawn.get(spawn_id) {
                hidden_visuals.extend(visuals.iter().copied());
            }
        }
        self.world = world;
        self.rebuild_detector_index();
        self.hidden_spawns = hidden_spawns;
        self.hidden_visuals = hidden_visuals;
        self.taken = taken;
        self.spawn_items = self.world.len();
        Ok(())
    }

    pub(crate) fn parse_world(r:&mut gwe_save::Reader<'_>)->Result<(Vec<WorldItem>,BTreeSet<u32>,usize),String>{
        let item_count = r.u32().map_err(|e| format!("items: world: {e}"))? as usize;
        if item_count > MAX_SAVE_WORLD_ITEMS {
            return Err(format!(
                "items: {item_count} world items exceed the limit of {MAX_SAVE_WORLD_ITEMS}"
            ));
        }
        let mut world: Vec<WorldItem> = Vec::with_capacity(item_count.min(256));
        let mut seen_spawn_ids: BTreeSet<u32> = BTreeSet::new();
        for index in 0..item_count {
            let what = format!("items: world item {index}");
            let spawn_id = r.u32().map_err(|e| format!("{what} spawn_id: {e}"))?;
            let section = r
                .str_limited(MAX_ITEM_SECTION_BYTES, "item section name")
                .map_err(|e| format!("{what} section: {e}"))?
                .to_owned();
            if section.is_empty() {
                return Err(format!("{what} has an empty section"));
            }
            let count = r.u32().map_err(|e| format!("{what} count: {e}"))?;
            let x = r.f32().map_err(|e| format!("{what} position x: {e}"))?;
            let y = r.f32().map_err(|e| format!("{what} position y: {e}"))?;
            let z = r.f32().map_err(|e| format!("{what} position z: {e}"))?;
            if !(x.is_finite() && y.is_finite() && z.is_finite()) {
                return Err(format!("{what} position is not finite ({x}, {y}, {z})"));
            }
            let has_visual = r.bool().map_err(|e| format!("{what} visual flag: {e}"))?;
            let visual_index = if has_visual {
                Some(r.u32().map_err(|e| format!("{what} visual_index: {e}"))?)
            } else {
                None
            };
            let taken = r.bool().map_err(|e| format!("{what} taken: {e}"))?;
            if count == 0 {
                return Err(format!("{what} has a zero count"));
            }
            if !seen_spawn_ids.insert(spawn_id) {
                return Err(format!(
                    "{what} repeats spawn_id {spawn_id} (ambiguous item key)"
                ));
            }
            world.push(WorldItem {
                spawn_id,
                section,
                count,
                position: [x, y, z],
                visual_index,
                taken,
            });
        }
        let hidden_count = r
            .u32()
            .map_err(|e| format!("items: hidden item keys: {e}"))? as usize;
        if hidden_count > MAX_SAVE_HIDDEN_VISUALS {
            return Err(format!(
                "items: {hidden_count} hidden item keys exceed the limit of {MAX_SAVE_HIDDEN_VISUALS}"
            ));
        }
        let mut hidden_spawns = BTreeSet::new();
        for index in 0..hidden_count {
            let spawn_id = r
                .u32()
                .map_err(|e| format!("items: hidden item key {index}: {e}"))?;
            if !hidden_spawns.insert(spawn_id) {
                return Err(format!(
                    "items: hidden item key {index} repeats spawn_id {spawn_id}"
                ));
            }
        }
        let taken = r.u32().map_err(|e| format!("items: taken counter: {e}"))? as usize;
        let flagged = world.iter().filter(|item| item.taken).count();
        if taken != flagged {
            return Err(format!(
                "items: taken counter {taken} does not match {flagged} taken world items"
            ));
        }
        let taken_keys: BTreeSet<u32> = world
            .iter()
            .filter(|item| item.taken)
            .map(|item| item.spawn_id)
            .collect();
        if hidden_spawns != taken_keys {
            return Err(format!(
                "items: hidden item keys ({}) do not match the taken world items ({})",
                hidden_spawns.len(),
                taken_keys.len()
            ));
        }
        Ok((world,hidden_spawns,taken))
    }
}

/// Maximum world items in a save payload.
const MAX_SAVE_WORLD_ITEMS: usize = 1_000_000;
/// Maximum hidden visual ids in a save payload.
const MAX_SAVE_HIDDEN_VISUALS: usize = 1_000_000;
/// Maximum byte length of an item section string in a save payload.
const MAX_ITEM_SECTION_BYTES: usize = 256;

/// Scripted `--items-selftest`: picks the first world item (when the level
/// has one) and exercises the Lua event pipeline (`item_picked` from Rust,
/// `player_damaged` through `gwe.actor.apply_damage`, `money_changed`).
/// Progress lines go to stdout and the log; returns `true` when every step
/// behaved as expected.
pub fn run_selftest(
    items: Option<&mut ItemsApp>,
    ui_lua: Option<&mut crate::ui_lua_app::LuaUiApp>,
) -> bool {
    let mut ok = true;
    let mut pickup_event: Option<Pickup> = None;
    if let Some(app) = items {
        match app.selftest_pickup() {
            Some(pickup) => {
                let line = format!(
                    "selftest: pickup {} (+{}) | money {} | weight {:.2} kg | taken {}/{} | {} visual(s)",
                    pickup.section,
                    pickup.count,
                    pickup.money,
                    pickup.weight,
                    pickup.taken,
                    pickup.total,
                    pickup.visual_ids.len()
                );
                println!("{line}");
                log::info!("{line}");
                pickup_event = Some(pickup);
            }
            None => {
                if app.total() == 0 {
                    println!("selftest: no spawn items on this level (pickup skipped)");
                    log::info!("selftest: no spawn items on this level");
                } else {
                    println!(
                        "selftest: FAILED to pick any of {} world items",
                        app.total()
                    );
                    log::info!("selftest: pickup failed ({} world items)", app.total());
                    ok = false;
                }
            }
        }
    }
    if let Some(ui) = ui_lua {
        if let Some(p) = pickup_event.as_ref() {
            let fields = [
                ("section", gwe_lua_api::EventValue::Str(p.section.clone())),
                ("count", gwe_lua_api::EventValue::Num(f64::from(p.count))),
                ("money", gwe_lua_api::EventValue::Num(p.money as f64)),
                ("weight", gwe_lua_api::EventValue::Num(f64::from(p.weight))),
                ("taken", gwe_lua_api::EventValue::Num(p.taken as f64)),
                ("total", gwe_lua_api::EventValue::Num(p.total as f64)),
            ];
            let n = ui.emit_event("item_picked", &fields);
            let line = format!("selftest: item_picked emitted to {n} handler(s)");
            println!("{line}");
            log::info!("{line}");
            if n == 0 {
                ok = false;
            }
        }
        match ui.eval_lua("gwe.actor.apply_damage(20)") {
            Ok(()) => {
                let snap = ui.actor_snapshot();
                let line = format!(
                    "selftest: gwe.actor.apply_damage(20) -> hp {:.0}/{:.0}",
                    snap.hp, snap.max_hp
                );
                println!("{line}");
                log::info!("{line}");
                if (snap.hp - 80.0).abs() > 0.01 {
                    ok = false;
                }
            }
            Err(e) => {
                let line = format!("selftest: actor eval failed: {e}");
                println!("{line}");
                log::info!("{line}");
                ok = false;
            }
        }
        let n = ui.emit_event(
            "money_changed",
            &[("money", gwe_lua_api::EventValue::Num(100.0))],
        );
        let line = format!("selftest: money_changed emitted to {n} handler(s)");
        println!("{line}");
        log::info!("{line}");
    }
    ok
}

#[cfg(test)]
mod tests {
    use super::*;
    use gwe_save::{Reader, Writer};

    const ROOT: &str = r"D:\Games\GlobalWarRust";

    fn has_configs() -> bool {
        Path::new(ROOT).join("gamedata/configs").is_dir()
    }

    #[test]
    fn swap_level_keeps_global_handles_and_round_trips_loot() {
        fn assert_send<T: Send>() {}
        assert_send::<ItemsApp>();
        let mut a = ItemsApp::from_parts(
            ItemRegistry::default(), vec![world_item(7, "bread", [0.; 3])], &[(7, 42)],
        );
        let mut b = ItemsApp::from_parts(
            ItemRegistry::default(), vec![world_item(7, "medkit", [0.; 3])], &[(7, 53)],
        );
        a.level = Some("old".into());
        a.world[0].taken = true;
        a.taken = 1;
        a.hidden_spawns.insert(7);
        a.hidden_visuals.insert(42);
        let registry = a.shared_items();
        let inventory = a.shared_inventory();
        let actor = a.shared_actor();
        a.swap_level(&mut b);
        actor.set_hp(37.);
        inventory.add("bread", 2);
        assert!(std::ptr::eq(a.items().registry(), registry.registry()));
        assert_eq!(a.actor().snapshot().hp, 37.);
        assert_eq!(a.inventory().count("bread"), 2);
        assert_eq!(a.world()[0].section, "medkit");
        assert_eq!(a.visuals_for_spawn(7), &[53]);
        assert!(a.hidden_visuals().is_empty() && a.hidden_spawns().is_empty());
        assert_eq!(a.taken(), 0);
        a.swap_level(&mut b);
        assert_eq!(a.level.as_deref(), Some("old"));
        assert!(a.world()[0].taken && a.hidden_spawns().contains(&7));
        assert!(a.hidden_visuals().contains(&42));
        assert_eq!(a.taken(), 1);
    }

    fn world_item(spawn_id: u32, section: &str, pos: [f32; 3]) -> WorldItem {
        WorldItem {
            spawn_id,
            section: section.to_owned(),
            count: 1,
            position: pos,
            visual_index: None,
            taken: false,
        }
    }

    #[test]
    fn network_ordinary_pickup_leaves_the_bag_and_world_untouched() {
        let mut app = ItemsApp::from_parts(
            ItemRegistry::empty(),
            vec![world_item(7, "bread", [0.; 3])],
            &[(7, 42)],
        );
        assert!(app.take_offline_pickup(0, true).is_none());
        assert_eq!(app.inventory().count("bread"), 0);
        assert!(!app.world()[0].taken);
        assert_eq!(app.taken(), 0);
        assert!(app.hidden_visuals().is_empty());

        let pickup = app.take_offline_pickup(0, false).unwrap();
        assert_eq!(pickup.visual_ids, vec![42]);
        assert_eq!(app.inventory().count("bread"), 1);
        assert!(app.world()[0].taken);
        assert!(app.hidden_visuals().contains(&42));
        assert!(app.take_offline_pickup(0, false).is_none());
    }

    #[test]
    fn real_detector_obeys_radius_and_ignores_taken_targets() {
        if !has_configs() { return; }
        let root = Path::new(ROOT);
        let mut app = ItemsApp::from_parts(
            ItemRegistry::load(root),
            vec![world_item(10, "af_cristall", [0., 0., -1.])],
            &[],
        );
        let eye = [0.; 3];
        assert_eq!(app.detector_signal(eye), None);
        assert!(app.pickup_candidate(eye, 0., None, None).is_none());
        let equipment = gwe_lua_api::SharedEquipment::load_configs(root);
        app.inventory.add("detector_simple", 1);
        equipment.equip(&app.inventory, "detector_simple").unwrap();
        assert_eq!(app.detector_signal([0., 0., 29.]).map(|signal| signal.distance), Some(30.));
        assert_eq!(app.detector_signal([0., 0., 29.1]), None);
        assert_eq!(app.pickup_candidate(eye, 0., None, None), Some(0));
        app.take_pickup(0);
        assert_eq!(app.detector_signal(eye), None);
    }

    #[test]
    #[ignore = "requires the local detector profiles and a quiet benchmark host"]
    fn detector_index_large_world() {
        let root = Path::new(ROOT);
        let world = (0..100_000).map(|id| {
            let section = if id % 10 == 0 { "af_cristall" } else { "bread" };
            world_item(id, section, [(id % 500) as f32 * 2., 0., (id / 500) as f32 * 2.])
        }).collect();
        let mut app = ItemsApp::from_parts(ItemRegistry::load(root), world, &[]);
        let equipment = gwe_lua_api::SharedEquipment::load_configs(root);
        app.inventory.add("detector_simple", 1);
        equipment.equip(&app.inventory, "detector_simple").unwrap();
        let mut samples = Vec::with_capacity(4096);
        for i in 0..4096 {
            let eye = [(i % 950) as f32, 0., (i % 390) as f32];
            let start = std::time::Instant::now();
            let nearest = std::hint::black_box(app.detector_signal(eye)).unwrap();
            samples.push(start.elapsed().as_nanos());
            if i % 128 == 0 {
                let reference = app.world.iter().enumerate()
                    .filter(|(_, item)| item.section == "af_cristall")
                    .map(|(index, item)| (glam::Vec3::from_array(item.position)
                        .distance_squared(glam::Vec3::from_array(eye)), index))
                    .min_by(|a,b| a.partial_cmp(b).unwrap()).unwrap();
                assert_eq!(nearest.target, reference.1);
            }
        }
        samples.sort_unstable();
        println!("detector items=100000 queries=4096 p50_ns={} p95_ns={} p99_ns={}",
            samples[2047], samples[3891], samples[4055]);
    }

    #[test]
    fn detector_samples_during_movement_and_clears_after_pickup() {
        if !has_configs() { return; }
        let root = Path::new(ROOT);
        let mut app = ItemsApp::from_parts(
            ItemRegistry::load(root),
            vec![
                world_item(10, "af_cristall", [0.0, 0.0, -16.01]),
                world_item(11, "af_blood", [0.0, 0.0, 16.0]),
                world_item(12, "medkit", [0.0, 0.0, 0.0]),
            ],
            &[],
        );
        let equipment = gwe_lua_api::SharedEquipment::load_configs(root);
        app.inventory.add("detector_simple", 1);
        equipment.equip(&app.inventory, "detector_simple").unwrap();

        let (initial, beep) = app.update_detector(Some([0.0; 3]), 0.0);
        let initial = initial.unwrap();
        assert_eq!(initial.target, 1);
        assert!(beep && !initial.revealed);
        let moved = [0.0, 0.0, -15.0];
        assert_eq!(app.update_detector(Some(moved), 0.05), (Some(initial), false));
        let (near, _) = app.update_detector(Some(moved), 0.08);
        let near = near.unwrap();
        assert_eq!(near.target, 0);
        assert!(near.revealed);
        assert!((near.distance - 1.01).abs() < 0.001);

        app.take_pickup(0);
        assert_eq!(app.update_detector(Some(moved), 0.0), (None, false));
        assert_eq!(app.update_detector(None, 0.0), (None, false));
        assert!(app.update_detector(Some([0.0; 3]), 0.0).1);
        equipment.unequip_slot(&app.inventory, 9).unwrap();
        assert_eq!(app.update_detector(Some([0.0; 3]), 0.0), (None, false));

        equipment.equip(&app.inventory, "detector_simple").unwrap();
        assert!(app.update_detector(Some([0.0; 3]), 0.0).1);
        app.actor.set_hp(0.0);
        assert_eq!(app.update_detector(Some([0.0; 3]), 0.0), (None, false));
        app.actor.set_hp(100.0);
        assert!(app.update_detector(Some([0.0; 3]), 0.0).1);

        let outside_radius = [0.0, 0.0, 100.0];
        app.inventory.add("detector_simple", 1);
        let replacement = app.inventory.with_lock(|inventory| inventory.identify("detector_simple")).unwrap();
        let (cached, beep) = app.update_detector(Some(outside_radius), 0.0);
        assert_eq!(cached.map(|signal| signal.target), Some(1));
        assert!(!beep);
        equipment.equip_instance(&app.inventory, replacement).unwrap();
        assert_eq!(app.update_detector(Some(outside_radius), 0.0), (None, false));
        assert!(app.update_detector(Some([0.0; 3]), DETECTOR_SCAN_SECONDS).1);

        let (id, _) = app.equipped_detector().unwrap();
        assert_eq!(app.inventory.with_lock(|inventory| inventory.wear(id, u16::MAX)), Some(0));
        assert_eq!(app.update_detector(Some([0.0; 3]), 0.0), (None, false));
    }

    #[test]
    fn try_pickup_takes_nearest_item_in_front_within_range() {
        if !has_configs() {
            eprintln!("skip: no test root {ROOT}");
            return;
        }
        let registry = ItemRegistry::load(Path::new(ROOT));
        // Eye at (0, 1.6, 0) looking down -Z (yaw = 0), top 2 visuals of spawn 16.
        let world = vec![
            world_item(10, "bread", [0.0, 0.5, -1.5]),
            world_item(11, "ammo_9x18_fmj", [0.0, 0.5, -1.0]),
            world_item(12, "medkit", [0.0, 0.5, 5.0]),
        ];
        let mut app = ItemsApp::from_parts(
            registry,
            world,
            &[(10, 100), (10, 101), (11, 102), (12, 103)],
        );
        assert_eq!(app.total(), 3);
        assert_eq!(app.world()[0].visual_index, Some(100));
        assert_eq!(app.visuals_for_spawn(10), &[100, 101]);

        // Nearest in front is ammo (1.1 m); bread behind it (1.5 m).
        let pickup = app
            .try_pickup([0.0, 1.6, 0.0], 0.0)
            .expect("item in reach");
        assert_eq!(pickup.section, "ammo_9x18_fmj");
        assert_eq!(pickup.count, 1);
        assert_eq!(pickup.taken, 1);
        assert_eq!(pickup.total, 3);
        assert_eq!(pickup.visual_ids, vec![102]);
        assert_eq!(app.inventory().count("ammo_9x18_fmj"), 1);
        assert!(app.hidden_visuals().contains(&102));
        assert_eq!(app.spawn_visuals().get(&10), Some(&vec![100, 101]));
        // Next: bread (ahead), then nothing else.
        let pickup = app.try_pickup([0.0, 1.6, 0.0], 0.0).expect("bread");
        assert_eq!(pickup.section, "bread");
        assert_eq!(pickup.taken, 2);
        assert_eq!(pickup.visual_ids, vec![100, 101]);
        assert_eq!(app.inventory().count("bread"), 1);
        assert!(app.try_pickup([0.0, 1.6, 0.0], 0.0).is_none());
    }

    #[test]
    fn hidden_visuals_are_derived_from_the_stable_spawn_key() {
        if !has_configs() {
            eprintln!("skip: no test root {ROOT}");
            return;
        }
        let registry = ItemRegistry::load(Path::new(ROOT));
        // Spawn 7 is picked up with no static visuals known: the hidden
        // numeric mask is empty, but the stable spawn key is recorded.
        let mut app = ItemsApp::from_parts(registry, vec![world_item(7, "medkit", [0.0, 1.5, -1.0])], &[]);
        let pickup = app.try_pickup([0.0, 1.6, 0.0], 0.0).expect("pickup");
        assert_eq!(pickup.section, "medkit");
        assert!(pickup.visual_ids.is_empty());
        assert!(app.hidden_visuals().is_empty());
        assert_eq!(app.hidden_spawns().iter().copied().collect::<Vec<_>>(), vec![7]);
        let mut w = Writer::new();
        app.encode_state(&mut w);
        let bytes = w.into_vec();
        // Another layout: spawn 7 now has two parts (11 and 12), while numeric
        // visual 7 belongs to a different, untaken spawn 8.
        let registry2 = ItemRegistry::load(Path::new(ROOT));
        let mut app2 = ItemsApp::from_parts(
            registry2,
            Vec::new(),
            &[(7, 11), (7, 12), (8, 7)],
        );
        app2.decode_state(&mut Reader::new(&bytes)).expect("items");
        assert_eq!(app2.hidden_spawns().iter().copied().collect::<Vec<_>>(), vec![7]);
        assert_eq!(
            app2.hidden_visuals().iter().copied().collect::<Vec<_>>(),
            vec![11, 12],
            "only the parts of the taken spawn are hidden in the new layout"
        );
        assert!(!app2.hidden_visuals().contains(&7), "numeric id of a fresh layout must not be reused");
        assert!(app2.world()[0].taken);
    }

    #[test]
    fn try_pickup_respects_range_and_cone() {
        if !has_configs() {
            eprintln!("skip: no test root {ROOT}");
            return;
        }
        let registry = ItemRegistry::load(Path::new(ROOT));
        let world = vec![
            // Behind the player (yaw 0 looks down -Z) at 1 m.
            world_item(20, "bread", [0.0, 1.0, 1.0]),
            // Too far (3 m in front).
            world_item(21, "bread", [0.0, 1.0, -3.0]),
            // Outside the ±60° cone: 2 m ahead, 1.5 m left => ~53°? use 1.5/0.5:
            // dx=1.5, dz=-0.5 => 71.6° from forward -Z.
            world_item(22, "bread", [1.5, 1.0, -0.5]),
        ];
        let mut app = ItemsApp::from_parts(registry, world, &[]);
        assert!(app.try_pickup([0.0, 1.0, 0.0], 0.0).is_none());
        // Turning to face +X (yaw = -90° -> forward = (1, 0, 0)) reaches item 22? Not within cone yet
        // (angle from (1,0) to (1.5,-0.5) is 18°, dist 1.58 m) -> pick item 22.
        let pickup = app
            .try_pickup([0.0, 1.0, 0.0], -std::f32::consts::FRAC_PI_2)
            .expect("side item when facing +X");
        assert_eq!(pickup.section, "bread");
        assert_eq!(pickup.taken, 1);
        // Facing +Z (yaw = pi) reaches the item behind.
        let pickup = app
            .try_pickup([0.0, 1.0, 0.0], std::f32::consts::PI)
            .expect("behind item when turned around");
        assert_eq!(pickup.taken, 2);
        // Far item never reachable within 2 m.
        assert!(app.try_pickup([0.0, 1.0, 0.0], 0.0).is_none());
        // The only remaining item is 3 m away: out of reach even from 1.2 m
        // closer than the origin (1.8 m in front is in reach -> picked).
        assert!(app.try_pickup([0.0, 1.0, -1.2], 0.0).is_some());
        assert_eq!(app.taken(), 3);
    }

    #[test]
    #[ignore = "requires installed GW labx8 and quest items"]
    fn labx8_document_requires_use_in_reach_and_cannot_be_taken_twice() {
        let root = std::env::var("GWE_TEST_ROOT").unwrap();
        let section = "main_story_5_lab_x8_documents";
        let bytes = std::fs::read(Path::new(&root).join("gamedata/levels/labx8/level.spawn")).unwrap();
        let spawn = SpawnFile::parse_level_spawn(&bytes).unwrap();
        let id = spawn.objects.iter().find(|o| o.section == section).unwrap().spawn_id;
        let mut app = ItemsApp::install(&root, Some("labx8"), &[(id, 100), (id, 101)], None, Some(spawn));
        let index = app.world().iter().position(|item| item.section == section).unwrap();
        let [x, y, z] = app.world()[index].position;
        let eye = [x - 1.2, y + 0.7, z];
        let yaw = -std::f32::consts::FRAC_PI_2;
        assert_ne!(app.pickup_candidate(eye, -yaw, None, None), Some(index));
        assert_ne!(app.pickup_candidate([x, y, z + 10.], 0., None, None), Some(index));
        assert_eq!(app.pickup_candidate(eye, yaw, None, None), Some(index));
        assert!(app.take_offline_pickup(index, true).is_none());
        assert_eq!(app.inventory.count(section), 0);
        let campaign = SharedInventory::default();
        let picked = app.take_campaign_pickup(index, &campaign).unwrap().unwrap();
        assert_eq!(picked.visual_ids, vec![100, 101]);
        assert!(app.take_campaign_pickup(index, &campaign).unwrap().is_none());
        assert_eq!(campaign.count(section), 1);
        assert!(app.hidden_spawns().contains(&id));
        assert!(app.take_offline_pickup(index, false).is_none());
        assert_eq!(app.inventory.count(section), 1);
    }

    #[test]
    fn load_reads_real_labx8_spawn_without_gpu() {
        if !has_configs() || !Path::new(ROOT).join("gamedata/levels/labx8/level.spawn").is_file() {
            eprintln!("skip: no test root/level");
            return;
        }
        let app = ItemsApp::load(ROOT, Some("labx8"), &[]);
        let line = app.report_line();
        eprintln!("{line}");
        assert!(app.total() > 0, "labx8 has item spawns");
        assert!(line.starts_with("items: ") && line.contains("definitions"));
        assert!(line.contains("spawn items on level 'labx8'"));
        assert!(app.spawn_warning().is_none());
        // Synthetic static mapping: first spawn gets visual 7.
        let first = app.world()[0].spawn_id;
        let prepared = gwe_items::ItemRegistry::load(Path::new(ROOT));
        assert_eq!(prepared.defs(), app.items().registry().defs());
        let bytes = std::fs::read(Path::new(ROOT).join("gamedata/levels/labx8/level.spawn")).unwrap();
        let spawn = gwe_alife::spawn::SpawnFile::parse_level_spawn(&bytes).unwrap();
        // Replacement root cannot be read. Prepared input must be sufficient.
        let app = ItemsApp::install("unused", Some("labx8"), &[(first, 7)], Some(prepared), Some(spawn));
        assert_eq!(app.world()[0].visual_index, Some(7));
        assert_eq!(app.visuals_for_spawn(first), &[7]);
    }

    #[test]
    fn missing_root_and_level_do_not_panic() {
        let app = ItemsApp::load(r"Z:\no\such\root", Some("no_level"), &[]);
        assert_eq!(app.total(), 0);
        assert!(app.spawn_warning().is_some());
        let mut app = app;
        assert!(app.try_pickup([0.0; 3], 0.0).is_none());
    }

    // ---- Plan 55 B5: pickup reach through the physics world ---------------------------

    use gwe_physics::{BodyDesc, CharacterControllerDesc, ColliderShape};
    use gwe_physics_rapier::RapierPhysicsWorld;

    fn add_box(
        world: &mut RapierPhysicsWorld,
        center: [f32; 3],
        half: [f32; 3],
    ) -> gwe_physics::BodyId {
        let body = world
            .add_body(
                &BodyDesc::static_body(ColliderShape::cuboid(half[0], half[1], half[2]))
                    .at(PhysVec3::new(center[0], center[1], center[2])),
            )
            .expect("static box");
        world.step(1.0 / 60.0);
        body
    }

    #[test]
    fn pickup_rejects_item_behind_thin_wall_and_keeps_it_untaken() {
        if !has_configs() {
            eprintln!("skip: no test root {ROOT}");
            return;
        }
        let registry = ItemRegistry::load(Path::new(ROOT));
        // Eye at (0, 1.6, 0) looking down -Z; item 1.5 m ahead, thin wall at 0.75 m.
        let mut app = ItemsApp::from_parts(
            registry,
            vec![world_item(30, "medkit", [0.0, 1.5, -1.5])],
            &[(30, 300)],
        );
        let mut world = RapierPhysicsWorld::new();
        let wall = add_box(&mut world, [0.0, 1.5, -0.75], [1.0, 1.5, 0.05]);
        assert!(app
            .try_pickup_in_world([0.0, 1.6, 0.0], 0.0, Some(&world), None)
            .is_none());
        assert!(!app.world()[0].taken, "hidden item must stay in the world");
        assert_eq!(app.taken(), 0);
        assert_eq!(app.inventory().count("medkit"), 0);
        assert!(app.hidden_visuals().is_empty());
        // Removing the wall (an opened door) makes the same item reachable.
        world.remove_body(wall).expect("remove wall");
        world.step(1.0 / 60.0);
        let pickup = app
            .try_pickup_in_world([0.0, 1.6, 0.0], 0.0, Some(&world), None)
            .expect("item in the open");
        assert_eq!(pickup.section, "medkit");
        assert_eq!(pickup.visual_ids, vec![300]);
        assert!(app.world()[0].taken);
    }

    #[test]
    fn pickup_accepts_item_in_front_of_wall_and_skips_hidden_near_item() {
        if !has_configs() {
            eprintln!("skip: no test root {ROOT}");
            return;
        }
        let registry = ItemRegistry::load(Path::new(ROOT));
        // Item 1.0 m ahead, wall right behind it at 1.5 m: reachable.
        let mut front = ItemsApp::from_parts(
            registry,
            vec![world_item(31, "bread", [0.0, 1.5, -1.0])],
            &[],
        );
        let mut world = RapierPhysicsWorld::new();
        add_box(&mut world, [0.0, 1.5, -1.5], [1.0, 1.5, 0.05]);
        assert!(front
            .try_pickup_in_world([0.0, 1.6, 0.0], 0.0, Some(&world), None)
            .is_some());

        // Near item (1.0 m) hidden by a narrow wall, far item (1.55 m, ~23° off
        // the view axis) visible beside it: the hidden item must not shield the
        // visible one.
        let registry = ItemRegistry::load(Path::new(ROOT));
        let mut app = ItemsApp::from_parts(
            registry,
            vec![
                world_item(32, "medkit", [0.0, 1.5, -1.0]),
                world_item(33, "bread", [0.6, 1.5, -1.4]),
            ],
            &[],
        );
        let mut world = RapierPhysicsWorld::new();
        add_box(&mut world, [0.0, 1.6, -0.5], [0.15, 1.0, 0.05]);
        let pickup = app
            .try_pickup_in_world([0.0, 1.6, 0.0], 0.0, Some(&world), None)
            .expect("visible far item");
        assert_eq!(pickup.section, "bread");
        assert!(!app.world()[0].taken, "hidden near item stays");
        assert!(app.world()[1].taken);
        // Without the wall the near item is reachable again and wins as the nearest.
        let pickup = app
            .try_pickup_in_world([0.0, 1.6, 0.0], 0.0, None, None)
            .expect("nearest without obstacles");
        assert_eq!(pickup.section, "medkit");
    }

    #[test]
    fn pickup_ignores_player_capsule_and_item_own_collider() {
        if !has_configs() {
            eprintln!("skip: no test root {ROOT}");
            return;
        }
        let registry = ItemRegistry::load(Path::new(ROOT));
        let mut app = ItemsApp::from_parts(
            registry,
            vec![world_item(34, "medkit", [0.0, 1.5, -1.0])],
            &[],
        );
        let mut world = RapierPhysicsWorld::new();
        // The picking player's capsule: the eye (0, 1.6, 0) sits inside it. The
        // reach query skips character capsules, so it never blocks its own pick.
        world
            .create_character(&CharacterControllerDesc::human(PhysVec3::new(
                0.0, 0.9, 0.0,
            )))
            .expect("player capsule");
        world.step(1.0 / 60.0);
        // The item's own collider (once items get physics bodies) is not an obstacle.
        let own = add_box(&mut world, [0.0, 1.5, -1.0], [0.25, 0.25, 0.25]);
        // Without naming the item's body the ray hits it;
        assert!(app
            .try_pickup_in_world([0.0, 1.6, 0.0], 0.0, Some(&world), None)
            .is_none());
        assert!(!app.world()[0].taken);
        // with `own_body` the item is reachable and the player capsule is ignored.
        let pickup = app
            .try_pickup_in_world([0.0, 1.6, 0.0], 0.0, Some(&world), Some(own))
            .expect("own collider ignored");
        assert_eq!(pickup.section, "medkit");
    }

    #[test]
    fn pickup_respects_vertical_tolerance_range_boundary_and_table() {
        if !has_configs() {
            eprintln!("skip: no test root {ROOT}");
            return;
        }
        let empty = RapierPhysicsWorld::new();
        let eye = [0.0, 1.6, 0.0];
        // Item on another floor: horizontal 1.0 m, but 2.6 m below the eye (> 2 m).
        let mut app = ItemsApp::from_parts(
            ItemRegistry::load(Path::new(ROOT)),
            vec![world_item(35, "bread", [0.0, -1.0, -1.0])],
            &[],
        );
        assert!(app
            .try_pickup_in_world(eye, 0.0, Some(&empty), None)
            .is_none());
        // Range boundary: 1.99 m is in reach, 2.01 m is not.
        let mut near = ItemsApp::from_parts(
            ItemRegistry::load(Path::new(ROOT)),
            vec![world_item(36, "bread", [0.0, 1.5, -1.99])],
            &[],
        );
        assert!(near
            .try_pickup_in_world(eye, 0.0, Some(&empty), None)
            .is_some());
        let mut over = ItemsApp::from_parts(
            ItemRegistry::load(Path::new(ROOT)),
            vec![world_item(37, "bread", [0.0, 1.5, -2.01])],
            &[],
        );
        assert!(over
            .try_pickup_in_world(eye, 0.0, Some(&empty), None)
            .is_none());
        // Item resting on a table (top at y = 0.8, item centre y = 0.95): the ray
        // from the eye stays above the table top and the pick succeeds.
        let mut table_world = RapierPhysicsWorld::new();
        add_box(&mut table_world, [0.0, 0.4, -1.1], [1.0, 0.4, 0.5]);
        let mut on_table = ItemsApp::from_parts(
            ItemRegistry::load(Path::new(ROOT)),
            vec![world_item(38, "medkit", [0.0, 0.95, -1.2])],
            &[],
        );
        let pickup = on_table
            .try_pickup_in_world(eye, 0.0, Some(&table_world), None)
            .expect("item on table");
        assert_eq!(pickup.section, "medkit");
    }
}

/// Wave 23A: exposes the item store to the shared network session (`NetSession::configure_items`
/// takes an `ItemsSource`, implemented here by the application's item state).
impl gwe_net_session::net_app::ItemsSource for ItemsApp {
    fn world_items(&self) -> &[WorldItem] {
        &self.world
    }

    fn item_visuals(&self, spawn_id: u32) -> &[u32] {
        self.visuals_for_spawn(spawn_id)
    }
}
