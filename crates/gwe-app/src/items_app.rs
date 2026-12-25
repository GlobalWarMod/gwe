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
//! * Picked-up visuals are hidden by filtering them out of the cull draw list;
//!   the world GPU buffers are never rebuilt.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::path::Path;
use std::time::Instant;

use gwe_alife::spawn::SpawnFile;
use gwe_items::{items_from_spawn, ItemRegistry, WorldItem};
use gwe_lua_api::{ActorState, SharedActor, SharedInventory, SharedItems};

/// Pickup radius in metres (horizontal distance from the player's eye).
pub const PICKUP_RADIUS: f32 = 2.0;
/// Pickup cone half-angle in degrees (±60° in front of the player).
pub const PICKUP_HALF_ANGLE_DEG: f32 = 60.0;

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
    world: Vec<WorldItem>,
    /// Static visual ids per `spawn_id` (one per model part).
    visuals_by_spawn: HashMap<u32, Vec<u32>>,
    /// Visual ids hidden in the culler (picked-up world items).
    hidden_visuals: BTreeSet<u32>,
    taken: usize,
    registry_ms: f64,
    level: Option<String>,
    spawn_items: usize,
    spawn_with_visuals: usize,
    spawn_warning: Option<String>,
}

impl ItemsApp {
    fn base(registry: ItemRegistry, registry_ms: f64) -> Self {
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
            world: Vec::new(),
            visuals_by_spawn: HashMap::new(),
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
    pub fn load(root: &str, level: Option<&str>, static_visuals: &[(u32, u32)]) -> Self {
        let _z = gwe_profiler::zone!("items/load");
        let t0 = Instant::now();
        let registry = ItemRegistry::load(Path::new(root));
        let registry_ms = t0.elapsed().as_secs_f64() * 1000.0;
        let mut app = Self::base(registry, registry_ms);
        for (spawn_id, visual) in static_visuals {
            app.visuals_by_spawn
                .entry(*spawn_id)
                .or_default()
                .push(*visual);
        }
        if let Some(level) = level {
            app.load_spawn(root, level);
        }
        app
    }

    /// Reads `levels/<level>/level.spawn` and builds the world item list.
    fn load_spawn(&mut self, root: &str, level: &str) {
        self.level = Some(level.to_owned());
        let root_path = Path::new(root);
        let gamedata = {
            let nested = root_path.join("gamedata");
            if nested.is_dir() {
                nested
            } else {
                root_path.to_path_buf()
            }
        };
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
        let mut world = items_from_spawn(&spawn.objects, self.items.registry());
        for item in &mut world {
            if let Some(visuals) = self.visuals_by_spawn.get(&item.spawn_id) {
                item.visual_index = visuals.first().copied();
            }
        }
        self.spawn_items = world.len();
        self.spawn_with_visuals = world.iter().filter(|w| w.visual_index.is_some()).count();
        self.world = world;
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

    /// Shared actor vitals handle (`gwe.actor.*`).
    pub fn shared_actor(&self) -> SharedActor {
        self.actor.clone()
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

    /// Visual ids currently hidden (picked-up items).
    #[allow(dead_code)]
    pub fn hidden_visuals(&self) -> &BTreeSet<u32> {
        &self.hidden_visuals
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
    pub fn try_pickup(&mut self, eye: [f32; 3], yaw: f32) -> Option<Pickup> {
        let forward = [-yaw.sin(), -yaw.cos()];
        let min_dot = PICKUP_HALF_ANGLE_DEG.to_radians().cos();
        let mut best: Option<(f32, usize)> = None;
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
            if dy.abs() > PICKUP_RADIUS {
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
            if best.map_or(true, |(best_dist, _)| dist < best_dist) {
                best = Some((dist, idx));
            }
        }
        let (_, idx) = best?;
        let item = &mut self.world[idx];
        item.taken = true;
        let spawn_id = item.spawn_id;
        let section = item.section.clone();
        let count = item.count;
        self.taken += 1;
        let total = self.world.len();

        self.inventory.add(&section, count);
        let weight = self.inventory.weight(self.items.registry());
        let money = self.inventory.money();

        let visual_ids = self.visuals_for_spawn(spawn_id).to_vec();
        for visual in &visual_ids {
            self.hidden_visuals.insert(*visual);
        }
        let line = format!(
            "pickup: {} (+{}) | money {} | weight {:.2} kg | taken {}/{}",
            section, count, money, weight, self.taken, total
        );
        log::info!(target: "items", "{line}");
        Some(Pickup {
            section,
            count,
            money,
            weight,
            taken: self.taken,
            total,
            visual_ids,
        })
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
        app.spawn_items = app.world.len();
        app.spawn_with_visuals = app.world.iter().filter(|w| w.visual_index.is_some()).count();
        app
    }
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
    /// 44A): the world item list (spawn id, section, count, position, visual
    /// index, taken flag), the hidden visual ids of picked-up items and the
    /// taken counter. The item registry and `visuals_by_spawn` map are
    /// derived from the level and are not stored.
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
        w.u32(self.hidden_visuals.len().min(u32::MAX as usize) as u32);
        for visual in &self.hidden_visuals {
            w.u32(*visual);
        }
        w.u32(self.taken.min(u32::MAX as usize) as u32);
    }

    /// Restores the mutable item gameplay state from a save section payload
    /// written by [`Self::encode_state`]. The payload is fully decoded and
    /// validated into locals before the live state is replaced; an error
    /// leaves the current items untouched.
    pub fn decode_state(&mut self, r: &mut gwe_save::Reader<'_>) -> Result<(), String> {
        let item_count = r.u32().map_err(|e| format!("items: world: {e}"))? as usize;
        if item_count > MAX_SAVE_WORLD_ITEMS {
            return Err(format!(
                "items: {item_count} world items exceed the limit of {MAX_SAVE_WORLD_ITEMS}"
            ));
        }
        let mut world: Vec<WorldItem> = Vec::with_capacity(item_count.min(256));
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
            .map_err(|e| format!("items: hidden visuals: {e}"))? as usize;
        if hidden_count > MAX_SAVE_HIDDEN_VISUALS {
            return Err(format!(
                "items: {hidden_count} hidden visuals exceed the limit of {MAX_SAVE_HIDDEN_VISUALS}"
            ));
        }
        let mut hidden_visuals = BTreeSet::new();
        for index in 0..hidden_count {
            let visual = r
                .u32()
                .map_err(|e| format!("items: hidden visual {index}: {e}"))?;
            hidden_visuals.insert(visual);
        }
        let taken = r.u32().map_err(|e| format!("items: taken counter: {e}"))? as usize;
        let flagged = world.iter().filter(|item| item.taken).count();
        if taken != flagged {
            return Err(format!(
                "items: taken counter {taken} does not match {flagged} taken world items"
            ));
        }
        self.world = world;
        self.hidden_visuals = hidden_visuals;
        self.taken = taken;
        self.spawn_items = self.world.len();
        Ok(())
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

    const ROOT: &str = r"D:\Games\GlobalWarRust";

    fn has_configs() -> bool {
        Path::new(ROOT).join("gamedata/configs").is_dir()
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
        let app = ItemsApp::load(ROOT, Some("labx8"), &[(first, 7)]);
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
