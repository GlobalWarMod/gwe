use std::{
    collections::BTreeMap,
    path::Path,
    sync::{mpsc, Arc},
    time::{Duration, Instant},
};

use gwe_alife::{GameGraph, SpawnFile, SquadState};
use gwe_headless::sim::SquadReport;
use gwe_assets::{ltx::LtxDocument, AssetError, AssetRoot};
use gwe_lua_api::{QuestJournalEntry, SharedDialogs};
use gwe_ui::{
    Anchor, Color, Dimension, LayoutEngine, NodeId, NodeProps, PointerButton, Rect, TextShaper,
    TextWrap, Theme, UiDrawList, UiEvent, UiKey, UiScale, UiTree,
};
use gwe_ui_xray::StringTable;

use crate::{transit::Traffic, world_view::WorldView};

const POLL_INTERVAL: Duration = Duration::from_millis(250);
const STORY_ACTORS_PATH: &str = "configs/pda_story_npcs.csv";
const PANEL: Color = Color::rgba(0.055, 0.075, 0.065, 0.98);
const CARD: Color = Color::rgba(0.10, 0.13, 0.105, 1.0);
const LINE: Color = Color::rgba(0.28, 0.36, 0.28, 1.0);
const TEXT: Color = Color::rgba(0.90, 0.92, 0.86, 1.0);
const MUTED: Color = Color::rgba(0.67, 0.74, 0.66, 1.0);
const ACCENT: Color = Color::rgba(0.98, 0.77, 0.33, 1.0);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
enum Layer {
    #[default]
    Surface,
    Underground,
}

impl Layer {
    fn other(self) -> Self {
        match self {
            Self::Surface => Self::Underground,
            Self::Underground => Self::Surface,
        }
    }
}

struct MapLayer {
    bounds: [f32; 4],
    texture: Option<String>,
}

struct LevelArea {
    bounds: [f32; 4],
    layer: Layer,
    heading: f32,
    local_bounds: Option<[f32; 4]>,
}

#[derive(Default)]
struct MapCatalog {
    layers: BTreeMap<Layer, MapLayer>,
    levels: BTreeMap<String, LevelArea>,
    targets: BTreeMap<String, TargetPoint>,
    story_actors: BTreeMap<String, StoryActor>,
}

#[derive(PartialEq, Eq)]
struct StoryActor {
    home: String,
    identity: (u32, u32),
}

impl StoryActor {
    fn parse<'a>(
        mut fields: impl Iterator<Item = &'a str>,
        levels: &BTreeMap<String, LevelArea>,
        installed: Option<&AssetRoot>,
    ) -> Result<Self, &'static str> {
        let home = fields.next().ok_or("missing home level")?.to_ascii_lowercase();
        // An installed gameplay level can legitimately have no PDA rectangle.
        // Keep its actor bindings, without fabricating a map marker.
        if !levels.contains_key(&home) && !(home.bytes().all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-'))
            && !home.is_empty() && installed.is_some_and(|root| root.exists(&format!("levels/{home}/level")))) {
            return Err("home level has no PDA map area");
        }
        let id = fields.next().and_then(|value| value.parse::<u32>().ok())
            .filter(|&id| (id as usize) < gwe_headless::sim::MAX_SIM_AGENTS)
            .ok_or("invalid simulation slot")?;
        let generation = fields.next().and_then(|value| value.parse::<u32>().ok())
            .filter(|&generation| generation != 0)
            .ok_or("invalid generation")?;
        if fields.next().is_some() {
            return Err("unexpected extra column");
        }
        Ok(Self { home, identity: (id, generation) })
    }
}

#[derive(Clone, Debug, PartialEq)]
struct TargetPoint {
    level: String,
    layer: Layer,
    uv: [f32; 2],
}

pub(crate) struct MarkerWorld<'a> {
    pub level: &'a str,
    pub view: &'a WorldView,
    pub traffic: &'a Traffic,
}

impl MarkerWorld<'_> {
    fn position(&self, home: &str, identity: (u32, u32)) -> Option<[f32; 2]> {
        let local = self.traffic.local_quest_actor(home, identity, self.level)?;
        let agent = self.view.agent(local.0 as usize)?;
        if !agent.alive || agent.identity != local {
            return None;
        }
        let position = agent.pair.curr.position;
        Some([position.x, position.z])
    }
}

fn bounds(raw: &str) -> Option<[f32; 4]> {
    let mut parts = raw.split(',');
    let mut result = [0.0_f32; 4];
    for coordinate in &mut result {
        *coordinate = parts.next()?.trim().trim_end_matches('f').parse().ok()?;
        if !coordinate.is_finite() {
            return None;
        }
    }
    let [x0, y0, x1, y1] = result;
    (parts.next().is_none() && x1 > x0 && y1 > y0 && (x1 - x0).is_finite() && (y1 - y0).is_finite())
        .then_some(result)
}

/// Optional level-local campaign duties. Called only while constructing a
/// private world. A failed manifest cannot publish partially assigned roles.
pub(crate) fn populate_residents(
    path: &str, level: &str, sim: &mut gwe_headless::sim::WorldSim,
) -> Result<(), String> {
    let root = AssetRoot::open(Path::new(path)).map_err(|e| e.to_string())?;
    let file = format!("configs/gwe/residents/{level}.csv");
    if !root.exists(&file) {
        return Ok(());
    }
    let source = root.read_text(&file).map_err(|e| e.to_string())?;
    let doc = LtxDocument::load(&root, "configs/game_maps_single.ltx").map_err(|e| e.to_string())?;
    let mut catalog = MapCatalog::from_document(&doc);
    catalog.load_story_actors(&root)?;
    catalog.assign_residents(&source, level, sim, path).map_err(|e| format!("{file}: {e}"))
}

impl MapCatalog {
    fn assign_residents(&self, source: &str, level: &str, sim: &mut gwe_headless::sim::WorldSim, root: &str) -> Result<(), String> {
        let mut lines = source.lines().map(str::trim).filter(|s| !s.is_empty() && !s.starts_with('#'));
        if lines.next() != Some("story_id,patrol") {
            return Err("expected story_id,patrol".into());
        }
        let mut seen = std::collections::BTreeSet::new();
        let mut dogs = Vec::new();
        let mut dog_slots = std::collections::BTreeSet::new();
        for row in lines {
            let (name, route) = row.split_once(',').ok_or("missing patrol column")?;
            let route = route.trim();
            let actor = self.story_actor(name.trim()).ok_or_else(|| format!("unknown resident {name}"))?;
            let slot = actor.identity.0 as usize;
            if !actor.home.eq_ignore_ascii_case(level) || !seen.insert(slot)
                || sim.agent_identity(slot) != Some(actor.identity) || sim.agent_removed(slot)
                || route.contains(',') || route.is_empty() {
                return Err(format!("invalid, duplicate or stale resident {name}"));
            }
            if let Some(mode) = route.strip_prefix("escort:") {
                use gwe_headless::sim::EscortOrder;
                // The local campaign actor is player 0. Network clients cannot
                // select another peer by editing a local patrol row.
                let order = match mode {
                    "follow" => EscortOrder::Follow(0),
                    "watch" => EscortOrder::Watch(0),
                    _ => return Err(format!("invalid escort order for {name}")),
                };
                if !sim.set_escort_order(slot, Some(order)) {
                    return Err(format!("escort unavailable for {name}"));
                }
                continue;
            }
            if let Some(prey) = route.strip_prefix("dog:") {
                if prey.trim() == "*" {
                    dogs.push((slot, None));
                    dog_slots.insert(slot);
                    continue;
                }
                let target = self.story_actor(prey.trim()).ok_or_else(|| format!("unknown prey {prey}"))?;
                let victim = target.identity.0 as usize;
                if !target.home.eq_ignore_ascii_case(level) || sim.agent_identity(victim) != Some(target.identity) {
                    return Err(format!("invalid or stale prey {prey}"));
                }
                dogs.push((slot, Some(victim)));
                dog_slots.insert(slot);
                continue;
            }
            let p = sim.agent_position(slot).ok_or("missing spawn position")?;
            sim.add_camp_place([p.x, p.y, p.z])?;
            sim.assign_civilian(slot, (route != "-").then_some(route))?;
        }
        if !dogs.is_empty() {
            let profile = gwe_headless::sim::DogProfile::load_dog_cute(root)?;
            for (slot, prey) in dogs {
                let Some(prey) = prey else {
                    sim.assign_hunting_dog(slot, profile.clone())?;
                    continue;
                };
                if dog_slots.contains(&prey) { return Err("pack member cannot be prey".into()); }
                sim.assign_dog(slot, profile.clone(), Some(prey))?;
            }
        }
        Ok(())
    }

    fn load(path: &Path) -> Result<Self, Box<dyn std::error::Error>> {
        let root = AssetRoot::open(path)?;
        let document = LtxDocument::load(&root, "configs/game_maps_single.ltx")?;
        let mut catalog = Self::from_document(&document);
        if let Err(error) = catalog.load_story_actors(&root) {
            log::warn!("PDA story bindings in {STORY_ACTORS_PATH}: {error}");
        }
        for (name, area) in &mut catalog.levels {
            let Ok(level) = LtxDocument::load(&root, &format!("levels/{name}/level.ltx")) else {
                continue;
            };
            area.local_bounds = level
                .section(name)
                .and_then(|section| section.get("bound_rect"))
                .or_else(|| level.section("level_map")?.get("bound_rect"))
                .and_then(bounds);
        }
        if let Err(error) = catalog.load_targets(&root) {
            log::debug!("PDA quest target index unavailable: {error}");
        }
        Ok(catalog)
    }

    fn from_document(document: &LtxDocument) -> Self {
        let layers = [
            (Layer::Surface, "global_map"),
            (Layer::Underground, "global_map_underground"),
        ]
        .into_iter()
        .filter_map(|(layer, name)| {
            let section = document.section(name)?;
            Some((
                layer,
                MapLayer {
                    bounds: bounds(section.get("bound_rect")?)?,
                    texture: section
                        .get("texture")
                        .filter(|s| !s.is_empty())
                        .map(|texture| texture.replace('\\', "/")),
                },
            ))
        })
        .collect();
        let levels: BTreeMap<_, _> = document
            .section("level_maps_single")
            .into_iter()
            .flat_map(|section| section.items())
            .filter_map(|(name, _)| {
                let section = document.section(name)?;
                let layer = if section.get("pda_map_layer") == Some("underground") {
                    Layer::Underground
                } else {
                    Layer::Surface
                };
                Some((
                    name.to_owned(),
                    LevelArea {
                        bounds: bounds(section.get("global_rect")?)?,
                        layer,
                        heading: section
                            .get("pda_map_heading")
                            .and_then(|heading| heading.parse::<f32>().ok())
                            .unwrap_or(0.0),
                        local_bounds: None,
                    },
                ))
            })
            .collect();
        // Scenario data may explicitly associate a story ID with the stable
        // campaign identity of an NPC: story_id = home_level, slot, generation.
        // Spawn file indices and simulation slots have independent numbering.
        let mut story_actors = BTreeMap::<String, Option<StoryActor>>::new();
        if let Some(section) = document.section("pda_story_npcs") {
            for (name, value) in section.items() {
                let actor = StoryActor::parse(value.split(',').map(str::trim), &levels, None).ok();
                story_actors
                    .entry(name.to_ascii_lowercase())
                    .and_modify(|previous| {
                        if *previous != actor {
                            *previous = None;
                        }
                    })
                    .or_insert(actor);
            }
        }
        Self {
            layers,
            levels,
            targets: BTreeMap::new(),
            story_actors: story_actors
                .into_iter()
                .filter_map(|(name, actor)| actor.map(|actor| (name, actor)))
                .collect(),
        }
    }

    fn load_story_actors(&mut self, root: &AssetRoot) -> Result<(), String> {
        let source = match root.read_text(STORY_ACTORS_PATH) {
            Ok(source) => source,
            Err(AssetError::NotFound(_)) => return Ok(()),
            Err(error) => return Err(error.to_string()),
        };
        self.parse_story_actors(&source, root)
    }

    fn parse_story_actors(&mut self, source: &str, root: &AssetRoot) -> Result<(), String> {
        let lines = source.lines().enumerate().map(|(index, line)| (index + 1, line.trim()));
        let mut rows = lines.filter(|(_, line)| !line.is_empty() && !line.starts_with('#'));
        let Some((header_line, header)) = rows.next() else {
            return Err("missing header story_id,home_level,slot,generation".into());
        };
        if !header.split(',').map(str::trim).eq(["story_id", "home_level", "slot", "generation"]) {
            return Err(format!("line {header_line}: expected story_id,home_level,slot,generation"));
        }

        let mut actors = BTreeMap::new();
        for (line, row) in rows {
            let mut fields = row.split(',').map(str::trim);
            let name = fields.next().unwrap_or_default();
            let key = name.to_ascii_lowercase();
            if name.is_empty()
                || matches!(key.as_str(), "-" | "nil" | "never")
                || key.starts_with("npc:")
                || name.contains(|ch: char| ch.is_whitespace() || ch.is_control() || ch == '"')
            {
                return Err(format!("line {line}: invalid story ID"));
            }
            let actor = StoryActor::parse(fields, &self.levels, Some(root))
                .map_err(|error| format!("line {line}, {name}: {error}"))?;
            if actors.insert(key, actor).is_some() {
                return Err(format!("line {line}, {name}: duplicate story ID"));
            }
        }
        self.story_actors = actors;
        Ok(())
    }

    fn load_targets(&mut self, root: &AssetRoot) -> Result<(), Box<dyn std::error::Error>> {
        let path = root.find("spawns/all.spawn")?;
        let (graph, _) = GameGraph::load_from_spawn_file(&path)?;
        let spawn = SpawnFile::load_all_spawn_file(&path)?;
        let configs = LtxDocument::load(root, "configs/system.ltx").ok();
        for object in &spawn.objects {
            let Some(name) = object
                .story_name
                .as_deref()
                .or_else(|| configs.as_ref()?.section(&object.section)?.get("story_id"))
            else {
                continue;
            };
            let Some(level) = object
                .game_vertex
                .and_then(|vertex| graph.vertex(vertex.into()))
                .and_then(|vertex| graph.level(vertex.level_id))
            else {
                continue;
            };
            let [x, _, z] = object.position;
            if let Some(point) = self.project(&level.name, [x, z]) {
                self.targets
                    .entry(name.to_ascii_lowercase())
                    .or_insert(point);
            }
        }
        Ok(())
    }

    fn project(&self, level: &str, [x, z]: [f32; 2]) -> Option<TargetPoint> {
        let area = self.levels.get(level)?;
        let [min_x, min_z, max_x, max_z] = area.local_bounds?;
        let [x0, y0, x1, y1] = area.bounds;
        let width = x1 - x0;
        let height = y1 - y0;
        let u = (x - min_x) / (max_x - min_x);
        let v = (max_z - z) / (max_z - min_z);
        let heading = area.heading;
        let heading_near = |degrees: f32| (heading - degrees).abs() < 0.1;
        // X-Ray CUILevelMap::ConvertRealToLocal swaps dimensions for quarter
        // turns. The unrotated map uses a uniform zoom derived from its height.
        let [dx, dy] = if heading_near(90.0) {
            [v * height, (1.0 - u) * width]
        } else if heading_near(-90.0) {
            [(1.0 - v) * height, u * width]
        } else if (heading.abs() - 180.0).abs() < 0.1 {
            [(1.0 - u) * width, (1.0 - v) * height]
        } else if heading_near(0.0) || heading_near(360.0) || heading_near(-360.0) {
            [(x - min_x) * (height / (max_z - min_z)), v * height]
        } else {
            return None;
        };
        let [left, top, right, bottom] = self.layers.get(&area.layer)?.bounds;
        let uv = [
            (x0 + dx - left) / (right - left),
            (y0 + dy - top) / (bottom - top),
        ];
        uv.iter()
            .all(|coordinate| (0.0..=1.0).contains(coordinate))
            .then(|| TargetPoint {
                level: level.to_owned(),
                layer: area.layer,
                uv,
            })
    }

    fn marker(&self, entry: &QuestJournalEntry) -> Option<&TargetPoint> {
        let target = entry.target.as_deref()?;
        if entry.stage != "active" || matches!(target, "-" | "nil" | "never") {
            return None;
        }
        self.targets.get(&target.to_ascii_lowercase())
    }

    fn story_actor(&self, target: &str) -> Option<&StoryActor> {
        self.story_actors.get(&target.to_ascii_lowercase())
    }

    fn remote_destination(&self, dialogs: &SharedDialogs, entry: &QuestJournalEntry,
        world: &MarkerWorld<'_>) -> Option<String> {
        if entry.stage != "active" { return None; }
        let name = entry.target.as_deref()?;
        let (home, identity) = if let Some((home, id, generation)) = dialogs.story_actor(name) {
            (home, (id, generation))
        } else if let Some(reference) = name.strip_prefix("npc:") {
            let (id, generation) = reference.split_once(':')?;
            (entry.level.clone()?, (id.parse().ok()?, generation.parse().ok()?))
        } else {
            let actor = self.story_actor(name)?;
            (actor.home.clone(), actor.identity)
        };
        let level = world.traffic.quest_destination(&home, identity)?;
        (level != world.level && self.levels.contains_key(level)).then(|| level.to_owned())
    }

    fn campaign_marker(
        &self, dialogs: &SharedDialogs, entry: &QuestJournalEntry, world: Option<&MarkerWorld<'_>>,
    ) -> Option<TargetPoint> {
        if entry.stage == "active" {
            if let Some((home, id, generation)) = entry.target.as_deref().and_then(|s| dialogs.story_actor(s)) {
                return self.actor_marker(world?, &home, (id, generation));
            }
        }
        self.resolve_marker(entry, world)
    }

    fn resolve_marker(
        &self,
        entry: &QuestJournalEntry,
        world: Option<&MarkerWorld<'_>>,
    ) -> Option<TargetPoint> {
        if entry.stage != "active" {
            return None;
        }
        let target = entry.target.as_deref()?;
        if matches!(target, "-" | "nil" | "never") {
            return None;
        }
        let (home, identity) = if let Some(npc) = target.strip_prefix("npc:") {
            // Explicit NPC references use the campaign identity at the quest level.
            let (id, generation) = npc.split_once(':')?;
            (
                entry.level.as_deref()?,
                (id.parse().ok()?, generation.parse().ok()?),
            )
        } else if let Some(actor) = self.story_actor(target) {
            (actor.home.as_str(), actor.identity)
        } else {
            return self.marker(entry).cloned();
        };
        self.actor_marker(world?, home, identity)
    }

    fn actor_marker(&self, world: &MarkerWorld<'_>, home: &str, identity: (u32,u32)) -> Option<TargetPoint> {
        let position = world.position(home, identity)?;
        let [min_x, min_z, max_x, max_z] = self.levels.get(world.level)?.local_bounds?;
        if !(min_x..=max_x).contains(&position[0]) || !(min_z..=max_z).contains(&position[1]) {
            return None;
        }
        self.project(world.level, position)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Hit {
    Layer,
    Entry(usize),
}

pub(crate) struct PdaApp {
    catalog: MapCatalog,
    catalog_loading: Option<mpsc::Receiver<MapCatalog>>,
    dialogs: SharedDialogs,
    strings: Arc<StringTable>,
    entries: Vec<QuestJournalEntry>,
    markers: Vec<Option<TargetPoint>>,
    destinations: Vec<Option<String>>,
    world_epoch: Option<u64>,
    squad_reports: Vec<SquadReport>,
    last_squad_change: Option<SquadReport>,
    layer: Layer,
    selected: usize,
    first: usize,
    open: bool,
    dirty: bool,
    last_poll: Option<Instant>,
    draw: UiDrawList,
    revision: u64,
    metrics: ([f32; 2], f32),
    pointer: Option<[f32; 2]>,
    pressed: Option<Hit>,
    hit_regions: Vec<(Rect, Hit)>,
}

impl PdaApp {
    pub fn new(root: &Path, dialogs: SharedDialogs, strings: Arc<StringTable>) -> Self {
        let (send, receive) = mpsc::channel();
        let root = root.to_owned();
        let catalog_loading = std::thread::Builder::new()
            .name("pda-map-catalog".into())
            .spawn(move || match MapCatalog::load(&root) {
                Ok(catalog) => {
                    let _ = send.send(catalog);
                }
                Err(error) => log::debug!("PDA map catalog unavailable: {error}"),
            })
            .map(|_| receive)
            .map_err(|error| log::warn!("PDA map loader could not start: {error}"))
            .ok();
        Self {
            catalog: MapCatalog::default(),
            catalog_loading,
            dialogs,
            strings,
            entries: Vec::new(),
            markers: Vec::new(),
            destinations: Vec::new(),
            world_epoch: None,
            squad_reports: Vec::new(),
            last_squad_change: None,
            layer: Layer::default(),
            selected: 0,
            first: 0,
            open: false,
            dirty: false,
            last_poll: None,
            draw: UiDrawList::new(),
            revision: 0,
            metrics: ([0.0, 0.0], 0.0),
            pointer: None,
            pressed: None,
            hit_regions: Vec::new(),
        }
    }

    pub fn is_open(&self) -> bool {
        self.open
    }
    pub fn revision(&self) -> u64 {
        self.revision
    }
    pub fn draw(&self) -> &UiDrawList {
        &self.draw
    }

    pub fn toggle(&mut self) {
        self.open = !self.open;
        self.dirty = true;
        self.last_poll = None;
        self.pointer = None;
        self.pressed = None;
        self.hit_regions.clear();
    }

    fn select(&mut self, index: usize) {
        self.selected = index.min(self.entries.len().saturating_sub(1));
        if let Some(point) = self.markers.get(self.selected).and_then(Option::as_ref) {
            self.layer = point.layer;
        }
        self.dirty = true;
    }

    fn switch_layer(&mut self) {
        if self.catalog.layers.contains_key(&self.layer.other()) {
            self.layer = self.layer.other();
            self.dirty = true;
        }
    }

    pub fn key(&mut self, key: UiKey, pressed: bool, repeat: bool) -> bool {
        if !self.open {
            return false;
        }
        if pressed {
            match key {
                UiKey::Up => self.select(self.selected.saturating_sub(1)),
                UiKey::Down => self.select(self.selected + 1),
                UiKey::Left | UiKey::Right if !repeat => self.switch_layer(),
                UiKey::Escape if !repeat => self.toggle(),
                _ => {}
            }
        }
        true
    }

    pub fn event(&mut self, event: UiEvent) -> bool {
        if !self.open {
            return false;
        }
        let hit = || {
            let point = self.pointer?;
            self.hit_regions
                .iter()
                .find(|(rect, _)| rect.contains(point))
                .map(|(_, hit)| *hit)
        };
        match event {
            UiEvent::PointerMove { x, y } => self.pointer = Some([x, y]),
            UiEvent::PointerDown {
                button: PointerButton::Left,
            } => self.pressed = hit(),
            UiEvent::PointerUp {
                button: PointerButton::Left,
            } => {
                let released = hit();
                if let Some(pressed) = self
                    .pressed
                    .take()
                    .filter(|pressed| Some(*pressed) == released)
                {
                    match pressed {
                        Hit::Entry(index) => self.select(index),
                        Hit::Layer => self.switch_layer(),
                    }
                }
            }
            UiEvent::FocusLost => {
                self.pointer = None;
                self.pressed = None;
            }
            UiEvent::Wheel { delta_y } if delta_y != 0.0 => {
                let index = if delta_y > 0.0 {
                    self.selected + 1
                } else {
                    self.selected.saturating_sub(1)
                };
                self.select(index);
            }
            _ => {}
        }
        true
    }

    pub fn sync(
        &mut self,
        viewport: [f32; 2],
        scale: f32,
        shaper: &mut TextShaper,
        world: Option<MarkerWorld<'_>>,
        remote_reports: Option<(u64, &[SquadReport])>,
    ) {
        if !self.open {
            if self.dirty {
                self.draw = UiDrawList::new();
                self.revision += 1;
                self.dirty = false;
            }
            return;
        }
        let mut catalog_changed = false;
        if let Some(loader) = &self.catalog_loading {
            match loader.try_recv() {
                Ok(catalog) => {
                    self.catalog = catalog;
                    self.catalog_loading = None;
                    catalog_changed = true;
                }
                Err(mpsc::TryRecvError::Disconnected) => { self.catalog_loading = None; self.dirty = true; },
                Err(mpsc::TryRecvError::Empty) => {}
            }
        }
        let now = Instant::now();
        let epoch = remote_reports.map(|(epoch, _)| epoch)
            .or_else(|| world.as_ref().map(|world| world.view.header().epoch));
        let reports = remote_reports.map(|(_, reports)| reports)
            .or_else(|| world.as_ref().map(|world| world.view.squad_reports()))
            .unwrap_or_default();
        if catalog_changed
            || self.world_epoch != epoch
            || self.squad_reports.as_slice() != reports
            || self
                .last_poll
                .is_none_or(|last| now.duration_since(last) >= POLL_INTERVAL)
        {
            if self.world_epoch != epoch {
                self.squad_reports.clear();
                self.last_squad_change = None;
                self.dirty = true;
            }
            if self.squad_reports.as_slice() != reports {
                self.last_squad_change = reports.iter().rev().copied().find(|report| {
                    !self.squad_reports.is_empty() && !self.squad_reports.contains(report)
                }).or_else(|| self.last_squad_change.filter(|report| reports.contains(report)));
                self.squad_reports.clear();
                self.squad_reports.extend_from_slice(reports);
                self.dirty = true;
            }
            self.world_epoch = epoch;
            let mut entries = self.dialogs.quest_journal(None);
            for entry in &mut entries {
                if let Some((item, count)) = self.dialogs.delivery_requirement(&entry.id) {
                    let item = self.dialogs.supply_label(&item)
                        .map(|id| self.localized(&id, &item).to_owned()).unwrap_or(item);
                    let terms = self.localized("gwe_dynamic_terms", "{item} × {count} / {reward}")
                        .replace("{item}", &item)
                        .replace("{count}", &count.to_string())
                        .replace("{reward}", &entry.reward.to_string());
                    let key = format!("{}_name", entry.id);
                    entry.title = Some(self.localized(&key, "%s").replace("%s", &item));
                    entry.description = Some(terms);
                }
            }
            let mut stash_markers = BTreeMap::new();
            if let Some(world) = &world {
                for (spawn_id, [x, _, z]) in self.dialogs.pending_stashes(world.level) {
                    let id = format!("@gwe/stash/{}/{spawn_id}", world.level);
                    stash_markers.insert(id.clone(), self.catalog.project(world.level, [x, z]));
                    entries.push(QuestJournalEntry {
                        id,
                        stage: "active".into(),
                        ready: false,
                        deadline_ms: None,
                        reward: 0,
                        level: Some(world.level.into()),
                        target: None,
                        title: Some(self.localized("gwe_dynamic_stash_title", "Stash").into()),
                        description: Some(self.localized("gwe_dynamic_stash", "Collect the stash.").into()),
                        icon: None,
                    });
                }
            }
            entries.sort_by_key(|entry| entry.stage != "active");
            let opening = self.last_poll.is_none();
            self.last_poll = Some(now);
            let reselect = self.entries != entries;
            let selected = if reselect {
                let selected = self
                    .entries
                    .get(self.selected)
                    .and_then(|old| entries.iter().position(|entry| entry.id == old.id))
                    .unwrap_or(self.selected);
                self.entries = entries;
                self.pressed = None;
                selected
            } else {
                self.selected
            };
            let previous_layer = self
                .markers
                .get(selected)
                .and_then(Option::as_ref)
                .map(|p| p.layer);
            let markers: Vec<_> = self
                .entries
                .iter()
                .map(|entry| match stash_markers.remove(&entry.id) {
                    Some(marker) => marker,
                    None => self.catalog.campaign_marker(&self.dialogs, entry, world.as_ref()),
                })
                .collect();
            let destinations: Vec<_> = self.entries.iter().zip(&markers).map(|(entry, marker)| {
                if marker.is_some() { return None; }
                self.catalog.remote_destination(&self.dialogs, entry, world.as_ref()?)
            }).collect();
            if self.destinations != destinations {
                self.destinations = destinations;
                self.dirty = true;
            }
            if self.markers != markers {
                self.markers = markers;
                self.dirty = true;
            }
            let next_layer = self
                .markers
                .get(selected)
                .and_then(Option::as_ref)
                .map(|p| p.layer);
            if reselect || opening || previous_layer != next_layer {
                self.select(selected);
            }
            self.dirty |= catalog_changed;
        }
        if !self.dirty && self.metrics == (viewport, scale) {
            return;
        }
        self.metrics = (viewport, scale);
        self.dirty = false;
        self.revision += 1;

        let px = UiScale::from_viewport(viewport, scale).scale;
        let width = (viewport[0] / px * 0.92).min(1350.0);
        let height = (viewport[1] / px * 0.90).min(850.0);
        let mut tree = UiTree::new(Theme::default());
        let root = tree.root();
        tree.view(
            root,
            NodeProps::new()
                .size(Dimension::pct(100.0), Dimension::pct(100.0))
                .background(Color::rgba(0.0, 0.0, 0.0, 0.55)),
        );
        let panel = tree.view(
            root,
            NodeProps::new()
                .anchor(Anchor::center())
                .size(Dimension::dp(width), Dimension::dp(height))
                .background(PANEL)
                .border(LINE, 1.0)
                .radius(9.0)
                .clip_children(true),
        );
        let map_width = width * 0.45;
        let inner_height = (height - 82.0).max(0.0);
        let journal_x = map_width + 36.0;
        let journal_width = (width - journal_x - 18.0).max(0.0);

        label(
            &mut tree,
            panel,
            self.localized("pda_btn_quests", "Tasks"),
            [18.0, 12.0, width - 36.0, 36.0],
            26.0,
            ACCENT,
        );
        let layer_name = match self.layer {
            Layer::Surface => self.localized("st_gw_fe_surface", "Surface"),
            Layer::Underground => self.localized("st_gw_fe_underground", "Underground"),
        };
        let layer_control = label(
            &mut tree,
            panel,
            &format!("‹   {layer_name}   ›"),
            [18.0, 50.0, map_width, 28.0],
            18.0,
            TEXT,
        );
        let report_lines = self.squad_report_lines();
        let reports_height = 34.0 * report_lines.len() as f32;
        self.build_map(
            &mut tree,
            panel,
            [18.0, 80.0, map_width, inner_height - 18.0 - reports_height],
        );
        for (row, line) in report_lines.iter().enumerate() {
            tree.text(
                panel,
                line.as_str(),
                place([18.0, height - 20.0 - reports_height + 34.0 * row as f32, map_width, 34.0])
                    .font_size(14.0)
                    .text_color(MUTED)
                    .text_wrap(TextWrap::Wrap),
            );
        }
        let mut hits = vec![(layer_control, Hit::Layer)];
        let rows_height = inner_height * 0.52;
        let row_height = 34.0;
        let capacity = ((rows_height / row_height) as usize).max(1);
        self.first = self
            .first
            .min(self.selected)
            .max(self.selected.saturating_sub(capacity - 1));
        for (row, (index, entry)) in self
            .entries
            .iter()
            .enumerate()
            .skip(self.first)
            .take(capacity)
            .enumerate()
        {
            let y = 52.0 + row as f32 * row_height;
            let selected = index == self.selected;
            let title = entry.title.as_deref().unwrap_or(&entry.id);
            let name = self.localized(title, title);
            let area = [journal_x, y, journal_width, row_height - 3.0];
            tree.view(
                panel,
                place(area)
                    .background(if selected { LINE } else { CARD })
                    .radius(4.0),
            );
            let hit_node = label(
                &mut tree,
                panel,
                name,
                [
                    area[0] + 8.0,
                    area[1] + 4.0,
                    (area[2] - 16.0).max(0.0),
                    area[3],
                ],
                19.0,
                if selected { ACCENT } else { TEXT },
            );
            hits.push((hit_node, Hit::Entry(index)));
        }
        if self.entries.is_empty() {
            label(
                &mut tree,
                panel,
                self.localized("st_pda_no_tasks", "No tasks"),
                [journal_x, 52.0, journal_width, 28.0],
                20.0,
                MUTED,
            );
        } else if let Some(entry) = self.entries.get(self.selected) {
            self.build_detail(
                &mut tree,
                panel,
                entry,
                [
                    journal_x,
                    64.0 + rows_height,
                    journal_width,
                    (height - rows_height - 106.0).max(0.0),
                ],
            );
        }
        label(
            &mut tree,
            panel,
            &format!("Esc  {}", self.localized("pda_btn_close", "Close")),
            [journal_x, height - 33.0, journal_width, 26.0],
            17.0,
            MUTED,
        );
        let mut engine = LayoutEngine::new();
        let layout = engine.layout(&tree, shaper, viewport, scale);
        self.hit_regions = hits
            .into_iter()
            .map(|(node, hit)| (layout.rect(node), hit))
            .collect();
        self.draw.build_into(&tree, layout, shaper);
    }

    fn squad_report_lines(&self) -> Vec<String> {
        let template = self.localized("gwe_zt_squad_status", "");
        if template.is_empty() {
            return Vec::new();
        }
        let format = |report: &SquadReport| {
            let state = match report.state {
                SquadState::Idle => "gwe_zt_squad_idle",
                SquadState::Moving => "gwe_zt_squad_moving",
                SquadState::Occupying => "gwe_zt_squad_occupying",
            };
            template
                .replace("{id}", &report.id.saturating_add(1).to_string())
                .replace("{state}", self.localized(state, ""))
                .replace("{members}", &report.members.to_string())
                .replace("{wounded}", &report.wounded.to_string())
                .replace("{follow}", &report.follow.to_string())
                .replace("{watch}", &report.watch.to_string())
        };
        let mut lines: Vec<_> = self.squad_reports.iter().take(2).map(format).collect();
        if let Some(report) = &self.last_squad_change {
            let news = self.localized("gwe_zt_squad_update", "").replace("{status}", &format(report));
            lines.push(news);
        }
        lines
    }

    fn localized<'a>(&'a self, id: &str, fallback: &'a str) -> &'a str {
        self.strings.resolve(id).unwrap_or(fallback)
    }

    fn build_detail(
        &self,
        tree: &mut UiTree,
        panel: NodeId,
        entry: &QuestJournalEntry,
        area: [f32; 4],
    ) {
        let [x, y, width, height] = area;
        let stage_key = format!(
            "st_pda_task_{}",
            if entry.ready { "ready" } else { &entry.stage }
        );
        let stage = self.localized(&stage_key, if entry.ready { "Ready" } else { &entry.stage });
        let story_target = entry.target.as_deref().filter(|target| {
            !target.starts_with("npc:") && !matches!(*target, "-" | "nil" | "never")
        });
        let location = self
            .markers
            .get(self.selected)
            .and_then(Option::as_ref)
            .map(|point| point.level.as_str())
            .or_else(|| self.destinations.get(self.selected).and_then(Option::as_deref))
            .or_else(|| {
                if entry.target.as_deref().is_some_and(|target| {
                    target.starts_with("npc:") || self.catalog.story_actor(target).is_some() || self.dialogs.story_actor(target).is_some()
                }) {
                    None
                } else {
                    entry.level.as_deref()
                }
            })
            .map(|level| self.localized(level, level));
        let mut summary = stage.to_owned();
        if let Some(location) = location {
            summary.push_str("   ·   ");
            summary.push_str(location);
        }
        if let Some(target) = story_target {
            summary.push_str("   ·   ");
            summary.push_str(self.localized(target, target));
        }
        label(tree, panel, &summary, [x, y, width, 27.0], 18.0, ACCENT);
        if let Some(description) = entry.description.as_deref() {
            tree.text(
                panel,
                self.localized(description, description),
                place([x, y + 32.0, width, (height - 32.0).max(0.0)])
                    .font_size(19.0)
                    .text_color(TEXT)
                    .text_wrap(TextWrap::Wrap)
                    .clip_children(true),
            );
        }
    }

    fn build_map(&self, tree: &mut UiTree, panel: NodeId, area: [f32; 4]) {
        let [x, y, width, height] = area;
        tree.view(
            panel,
            place(area).background(CARD).border(LINE, 1.0).radius(4.0),
        );
        let Some(map) = self.catalog.layers.get(&self.layer) else {
            let key = if self.catalog_loading.is_some() { "st_pda_map_loading" } else { "st_pda_map_unavailable" };
            tree.text(panel, self.localized(key, ""), place([x + 12.0, y + 12.0, width - 24.0, 30.0]).font_size(18.0));
            return;
        };
        let [left, top, right, bottom] = map.bounds;
        let ratio = (right - left) / (bottom - top);
        let map_width = width.min(height * ratio);
        let map_height = height.min(width / ratio);
        let map_x = x + (width - map_width) * 0.5;
        let map_y = y + (height - map_height) * 0.5;
        let frame = tree.view(
            panel,
            place([map_x, map_y, map_width, map_height]).clip_children(true),
        );
        if let Some(texture) = &map.texture {
            tree.image(frame, texture, place([0.0, 0.0, map_width, map_height]));
        }
        let markers = self
            .markers
            .iter()
            .enumerate()
            .filter_map(|(index, point)| Some((index, point.as_ref()?)))
            .filter(|(_, point)| point.layer == self.layer);
        let mut selected = None;
        let mut drawn = std::collections::BTreeSet::new();
        for (index, target) in markers {
            let point = target.uv;
            if index == self.selected {
                selected = Some(point);
            } else if drawn.insert(point.map(f32::to_bits)) {
                pin(tree, frame, point, map_width, map_height, 11.0, MUTED);
            }
        }
        if let Some(point) = selected {
            pin(tree, frame, point, map_width, map_height, 18.0, ACCENT);
        }
    }
}

fn place([x, y, width, height]: [f32; 4]) -> NodeProps {
    NodeProps::new()
        .anchor(Anchor::top_left().with_offset(x, y))
        .size(
            Dimension::dp(width.max(0.0)),
            Dimension::dp(height.max(0.0)),
        )
}

fn label(
    tree: &mut UiTree,
    parent: NodeId,
    text: &str,
    area: [f32; 4],
    size: f32,
    color: Color,
) -> NodeId {
    tree.text(
        parent,
        text,
        place(area)
            .font_size(size)
            .text_color(color)
            .text_wrap(TextWrap::NoWrap)
            .max_lines(1)
            .ellipsis(true),
    )
}

fn pin(
    tree: &mut UiTree,
    parent: NodeId,
    [x, y]: [f32; 2],
    width: f32,
    height: f32,
    size: f32,
    color: Color,
) {
    // Glyphs are drawn after the texture layer, including the map image.
    tree.text(
        parent,
        "●",
        place([
            x * width - size * 0.5,
            y * height - size * 0.55,
            size,
            size * 1.4,
        ])
        .font_size(size)
        .text_color(color)
        .text_align(gwe_ui::TextAlign::Center)
        .text_wrap(TextWrap::NoWrap),
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::world_view::{AgentView, WorldViewStore};

    #[test]
    #[ignore = "requires Factory assets"]
    fn p115_escort_resident_bindings() {
        let root = std::env::var("GWE_ROOT").unwrap();
        let mut sim = gwe_headless::sim::WorldSim::new(&gwe_headless::sim::SimConfig {
            root: root.clone(), level: "factory".into(), agents: 4, ..Default::default()
        }).unwrap();
        let assets = AssetRoot::open(Path::new(&root)).unwrap();
        let mut catalog = MapCatalog::default();
        let file = "story_id,home_level,slot,generation\nlead,factory,0,1\nguard,factory,1,1";
        catalog.parse_story_actors(file, &assets).unwrap();
        assert!(catalog.story_actor("lead").is_some());
        assert!(catalog.levels.is_empty());
        assert!(catalog.parse_story_actors(&file.replace("factory", "../factory"), &assets).is_err());
        let source = "story_id,patrol\nlead,escort:follow\nguard,escort:watch";
        assert!(catalog.assign_residents(&source.replace("watch", "unknown"), "factory", &mut sim, &root).is_err());
        catalog.assign_residents(source, "factory", &mut sim, &root).unwrap();
        assert!(sim.has_escorts());
        assert!(sim.set_escort_order(0, None));
        assert!(sim.has_escorts());
        assert!(sim.set_escort_order(1, None));
        assert!(!sim.has_escorts());
    }

    #[test]
    #[ignore = "requires Factory assets"]
    fn real_resident_patrol_from_story_binding() {
        let mut sim = gwe_headless::sim::WorldSim::new(&gwe_headless::sim::SimConfig {
            root: std::env::var("GWE_ROOT").unwrap(), level: "factory".into(), agents: 10,
            ..Default::default()
        }).unwrap();
        let mut catalog = MapCatalog::default();
        let identity = sim.agent_identity(0).unwrap();
        let file = "story_id,patrol\nguide,mlz_blokpost_commander_walk";
        for generation in [identity.1 + 1, identity.1] {
            catalog.story_actors.insert("guide".into(), StoryActor {
                home: "factory".into(), identity: (identity.0, generation)
            });
            assert_eq!(catalog.assign_residents(file, "factory", &mut sim, &std::env::var("GWE_ROOT").unwrap()).is_ok(), generation == identity.1);
        }
        assert!(sim.civilian_duty(0).is_some());
        for i in [1, 2] {
            catalog.story_actors.insert(format!("dog{i}"), StoryActor {
                home: "factory".into(), identity: sim.agent_identity(i).unwrap()
            });
        }
        catalog.assign_residents("story_id,patrol\ndog1,dog:guide\ndog2,dog:guide", "factory",
            &mut sim, &std::env::var("GWE_ROOT").unwrap()).unwrap();
        assert!(sim.agent_is_dog(1) && sim.agent_is_dog(2));
    }

    #[test]
    fn campaign_story_file_validates_all_rows_before_replacing_inline_bindings() {
        let path = std::env::temp_dir().join(format!("gwe-pda-story-{}", std::process::id()));
        std::fs::create_dir_all(path.join("configs")).unwrap();
        let file = path.join(STORY_ACTORS_PATH);
        std::fs::write(path.join("configs/game_maps_single.ltx"),
            "[level_maps_single]\nfactory =\n[factory]\nglobal_rect = 20,30,70,80\n\
             [pda_story_npcs]\nlegacy = factory,2,1\n",
        ).unwrap();
        let catalog = MapCatalog::load(&path).unwrap();
        assert!(catalog.story_actor("legacy").is_some());

        let header = "story_id,home_level,slot,generation";
        std::fs::write(&file, format!("{header}\n# campaign export\nGUIDE,Factory,1,3\n")).unwrap();
        let mut catalog = MapCatalog::load(&path).unwrap();
        assert_eq!(catalog.story_actor("guide").unwrap().identity, (1, 3));
        assert!(catalog.story_actor("legacy").is_none());
        let root = AssetRoot::open(&path).unwrap();
        for (row, reason) in [
            ("new,missing,1,3", "home level"),
            ("new,factory,4294967295,3", "simulation slot"),
            ("new,factory,1,0", "generation"),
            ("new,factory,1,3,extra", "extra column"),
            ("New,factory,1,3", "duplicate story ID"),
            ("npc:1:3,factory,1,3", "invalid story ID"),
        ] {
            std::fs::write(&file, format!("{header}\nnew,factory,1,3\n{row}\n")).unwrap();
            let error = catalog.load_story_actors(&root).unwrap_err();
            assert!(error.contains("line 3") && error.contains(reason), "{error}");
            assert!(catalog.story_actor("new").is_none());
            assert!(catalog.story_actor("guide").is_some());
        }
        std::fs::remove_file(file).unwrap();
        std::fs::remove_file(path.join("configs/game_maps_single.ltx")).unwrap();
        std::fs::remove_dir(path.join("configs")).unwrap();
        std::fs::remove_dir(path).unwrap();
    }

    #[test]
    fn live_quest_pin_tracks_committed_motion_and_hides_stale_identity() {
        let mut catalog = MapCatalog::from_document(&LtxDocument::parse(
            "[global_map]\nbound_rect = 0,0,100,100\n[level_maps_single]\nfactory =\n\
             [factory]\nglobal_rect = 20,30,70,80\n\
             [pda_story_npcs]\nGuide = factory,1,3\n\
             conflict = factory,1,3\nConflict = factory,1,4\n\
             bad_generation = factory,1,0\nunknown_home = unknown,1,3\n",
        ));
        catalog.levels.get_mut("factory").unwrap().local_bounds = Some([0.0, 0.0, 50.0, 50.0]);
        let spawn_point = catalog.project("factory", [5.0, 45.0]).unwrap();
        catalog.targets.insert("guide".into(), spawn_point.clone());
        catalog
            .targets
            .insert("unbound".into(), spawn_point.clone());
        assert!(catalog.story_actor("conflict").is_none());
        assert!(catalog.story_actor("bad_generation").is_none());
        assert!(catalog.story_actor("unknown_home").is_none());
        let traffic = Traffic::default();
        let mut entry = QuestJournalEntry {
            id: "follow".into(),
            stage: "active".into(),
            ready: false,
            deadline_ms: None,
            reward: 0,
            level: Some("factory".into()),
            target: Some("npc:1:3".into()),
            title: None,
            description: None,
            icon: None,
        };
        let mut store = WorldViewStore::new(1);
        let publish = |store: &mut WorldViewStore, tick, generation, alive, x, z| {
            store.publish(tick, 1.0, 2, |index| {
                (index == 1).then(|| {
                    let mut view = AgentView {
                        identity: (1, generation),
                        alive,
                        ..Default::default()
                    };
                    view.pair.curr.position = gwe_physics::Vec3::new(x, 500.0, z);
                    view
                })
            });
        };
        let marker = |entry: &QuestJournalEntry, store: &WorldViewStore| {
            catalog.resolve_marker(
                entry,
                Some(&MarkerWorld {
                    level: "factory",
                    view: store.published(),
                    traffic: &traffic,
                }),
            )
        };
        publish(&mut store, 1, 3, true, 0.0, 50.0);
        assert_eq!(marker(&entry, &store).unwrap().uv, [0.2, 0.3]);
        entry.target = Some("GUIDE".into());
        entry.level = Some("accepted_elsewhere".into());
        assert_eq!(marker(&entry, &store).unwrap().uv, [0.2, 0.3]);
        publish(&mut store, 2, 3, true, 20.0, 40.0);
        assert_eq!(marker(&entry, &store).unwrap().uv, [0.4, 0.4]);
        publish(&mut store, 3, 3, true, 60.0, 40.0);
        assert!(marker(&entry, &store).is_none());
        publish(&mut store, 4, 3, false, 20.0, 40.0);
        assert!(marker(&entry, &store).is_none());
        publish(&mut store, 5, 4, true, 20.0, 40.0);
        assert!(marker(&entry, &store).is_none());
        assert!(catalog.resolve_marker(&entry, None).is_none());
        entry.target = Some("unbound".into());
        assert_eq!(marker(&entry, &store), Some(spawn_point));
        entry.target = Some("npc:1:4".into());
        entry.level = Some("factory".into());
        assert!(marker(&entry, &store).is_some());
        entry.stage = "completed".into();
        assert!(marker(&entry, &store).is_none());
    }

    #[test]
    fn pda_draw_is_cached_and_cleared_on_close() {
        let mut pda = PdaApp::new(
            Path::new(""),
            SharedDialogs::empty(),
            Arc::new(StringTable::empty("eng")),
        );
        let mut fonts = gwe_ui::FontBook::new();
        fonts.add(
            "DroidSans",
            include_bytes!("../../gwe-ui/tests/fixtures/DroidSans.ttf").to_vec(),
        );
        let mut shaper = TextShaper::new(fonts);

        let viewport = [1280.0, 720.0];
        pda.sync(viewport, 1.0, &mut shaper, None, None);
        assert!(pda.draw().indices.is_empty());
        assert_eq!(pda.revision(), 0);

        pda.toggle();
        pda.sync(viewport, 1.0, &mut shaper, None, None);
        assert!(!pda.draw().indices.is_empty());
        let open_revision = pda.revision();
        pda.sync(viewport, 1.0, &mut shaper, None, None);
        assert_eq!(pda.revision(), open_revision);

        assert!(pda.key(UiKey::Escape, true, false));
        pda.sync(viewport, 1.0, &mut shaper, None, None);
        assert!(pda.draw().indices.is_empty());
        assert_eq!(pda.revision(), open_revision + 1);
    }

    #[test]
    fn quest_pin_uses_target_level_and_quarter_turn() {
        let mut catalog = MapCatalog::from_document(&LtxDocument::parse(
            r"
[global_map]
bound_rect = 0,0,100,200
[global_map_underground]
bound_rect = 0,0,100,200
[level_maps_single]
outside =
bunker =
fake =
[bunker]
global_rect = 10,40,50,60
pda_map_layer = underground
pda_map_heading = 90
[outside]
global_rect = 100,40,110,60
[fake]
global_rect = 10,20,10,20
",
        ));
        catalog.levels.get_mut("bunker").unwrap().local_bounds = Some([0.0, 0.0, 4.0, 2.0]);
        let point = catalog.project("bunker", [1.0, 0.5]).unwrap();
        catalog.targets.insert("stash".into(), point);
        let mut entry = QuestJournalEntry {
            id: "quest".into(),
            stage: "active".into(),
            ready: false,
            deadline_ms: None,
            reward: 0,
            level: Some("surface_quest_giver".into()),
            target: Some("STASH".into()),
            title: None,
            description: None,
            icon: None,
        };
        let marker = catalog.marker(&entry).unwrap();
        assert_eq!(marker.level, "bunker");
        assert_eq!(marker.layer, Layer::Underground);
        assert_eq!(marker.uv, [0.25, 0.35]);
        catalog.levels.get_mut("outside").unwrap().local_bounds = Some([0.0, 0.0, 1.0, 1.0]);
        assert!(catalog.project("outside", [0.5, 0.5]).is_none());
        assert!(catalog.project("bunker", [f32::NAN, 0.0]).is_none());
        assert!(catalog.project("fake", [0.0, 0.0]).is_none());
        entry.stage = "completed".into();
        assert!(catalog.marker(&entry).is_none());
        entry.stage = "active".into();
        entry.target = Some("unknown".into());
        assert!(catalog.marker(&entry).is_none());
    }

    #[test]
    #[ignore = "requires GWE_CAMPAIGN_ROOT with the full Global War campaign"]
    fn campaign_nimble_order_tracks_bound_story_actor() {
        const HOME: &str = "l01_escape";
        const STORY: &str = "esc_2_12_stalker_nimble";
        let root = std::env::var("GWE_CAMPAIGN_ROOT").expect("full Global War installation");
        let root = Path::new(&root);
        let assets = AssetRoot::open(root).unwrap();
        let sections = LtxDocument::load(
            &assets,
            "configs/creatures/spawn_sections/spawn_sections_escape.ltx",
        )
        .unwrap();
        assert_eq!(sections.section(STORY).unwrap().get("story_id"), Some(STORY));

        let catalog = MapCatalog::load(root).unwrap();
        let api = gwe_lua_api::LuaApi::open(root, gwe_lua_api::LuaApiConfig::default()).unwrap();
        api.eval(
            r#"
            assert(gwe.quests.bind_story("esc_2_12_stalker_nimble", "l01_escape", 1, 3))
            gwe.dialogs.set_info("esc_2_12_order_in_process", true)
            assert(gwe.quests.accept_catalog("esc_2_12_nimble_items", "l01_escape"))
        "#,
        )
        .unwrap();
        let journal = || {
            api.dialogs()
                .quest_journal(None)
                .into_iter()
                .find(|entry| entry.id == "esc_2_12_nimble_items")
                .unwrap()
        };
        let [min_x, min_z, max_x, max_z] = catalog.levels[HOME].local_bounds.unwrap();
        let z = (min_z + max_z) * 0.5;
        let x_at = |fraction| min_x + (max_x - min_x) * fraction;
        let traffic = Traffic::default();
        let mut store = WorldViewStore::new(1);
        let mut publish_and_read = |tick, generation, x| {
            let view = store.publish(tick, 1.0, 2, |index| {
                (index == 1).then(|| {
                    let mut row = AgentView {
                        identity: (1, generation),
                        alive: true,
                        ..Default::default()
                    };
                    row.pair.curr.position = gwe_physics::Vec3::new(x, 0.0, z);
                    row
                })
            });
            catalog.campaign_marker(
                api.dialogs(), &journal(),
                Some(&MarkerWorld {
                    level: HOME,
                    view,
                    traffic: &traffic,
                }),
            )
        };
        assert!(publish_and_read(1, 3, x_at(0.25)).is_none());
        api.eval(r#"gwe.dialogs.set_info("esc_2_12_order_ready_task", true)"#).unwrap();
        assert_eq!(journal().target.as_deref(), Some(STORY));
        let original = publish_and_read(2, 3, x_at(0.25)).unwrap();
        assert_eq!(original, catalog.project(HOME, [x_at(0.25), z]).unwrap());
        let moved = publish_and_read(3, 3, x_at(0.75)).unwrap();
        assert_eq!(moved, catalog.project(HOME, [x_at(0.75), z]).unwrap());
        assert_ne!(original, moved);
        assert!(publish_and_read(4, 4, x_at(0.75)).is_none());
    }

    #[test]
    fn real_quest_pin_tracks_target_branches_across_levels() {
        let root = [
            Path::new(r"D:\Games\GlobalWarRust"),
            Path::new(r"C:\Games\stalker\GW\GlobalWar"),
        ]
        .into_iter()
        .find(|root| {
            ["spawns/all.spawn", "levels/l12u_sarcofag/level.ltx", "levels/l13u_warlab/level.ltx"]
                .iter()
                .all(|path| root.join("gamedata").join(path).is_file())
        });
        let Some(root) = root else { return };
        let catalog = MapCatalog::load(root).unwrap();
        let api = gwe_lua_api::LuaApi::open(root, gwe_lua_api::LuaApiConfig::default()).unwrap();
        api.eval(r#"assert(gwe.quests.accept_catalog("sar_monolith_destroy", "l12_stancia"))"#)
            .unwrap();

        let check = |level, layer, uv: [f32; 2]| {
            let entries = api.dialogs().quest_journal(None);
            let marker = catalog.marker(&entries[0]).unwrap();
            assert_eq!(marker.level, level);
            assert_eq!(marker.layer, layer);
            assert!((marker.uv[0] - uv[0]).abs() < 0.00001, "{:?}", marker.uv);
            assert!((marker.uv[1] - uv[1]).abs() < 0.00001, "{:?}", marker.uv);
        };
        check("l12u_sarcofag", Layer::Underground, [0.4103981, 0.0920061]);
        api.eval(
            r#"
            gwe.dialogs.set_info("sar2_actor_in_monolith_room", true)
            gwe.dialogs.set_info("sar2_monolith_end", true)
        "#,
        )
        .unwrap();
        assert!(catalog
            .marker(&api.dialogs().quest_journal(None)[0])
            .is_none());
        api.eval(r#"gwe.dialogs.set_info("sar_monolith_off", true)"#)
            .unwrap();
        check("l13u_warlab", Layer::Underground, [0.2950746, 0.0095225]);
        api.eval(
            r#"
            gwe.dialogs.set_info("warlab_deactivate_generators_done", true)
            assert(gwe.quests.turn_in("sar_monolith_destroy"))
        "#,
        )
        .unwrap();
        assert!(catalog
            .marker(&api.dialogs().quest_journal(None)[0])
            .is_none());
        eprintln!(
            "Global War PDA: {} projected story targets",
            catalog.targets.len()
        );
    }
}
