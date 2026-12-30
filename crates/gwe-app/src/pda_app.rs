use std::{
    collections::BTreeMap,
    path::Path,
    sync::Arc,
    time::{Duration, Instant},
};

use gwe_assets::{ltx::LtxDocument, AssetRoot};
use gwe_lua_api::{QuestJournalEntry, SharedDialogs};
use gwe_ui::{
    Anchor, Color, Dimension, LayoutEngine, NodeId, NodeProps, PointerButton, Rect, TextShaper,
    TextWrap, Theme, UiDrawList, UiEvent, UiKey, UiScale, UiTree,
};
use gwe_ui_xray::StringTable;

const POLL_INTERVAL: Duration = Duration::from_millis(250);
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
}

#[derive(Default)]
struct MapCatalog {
    layers: BTreeMap<Layer, MapLayer>,
    levels: BTreeMap<String, LevelArea>,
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

impl MapCatalog {
    fn load(root: &Path) -> Self {
        match AssetRoot::open(root)
            .and_then(|root| LtxDocument::load(&root, "configs/game_maps_single.ltx"))
        {
            Ok(document) => Self::from_document(&document),
            Err(error) => {
                log::debug!("PDA map catalog unavailable: {error}");
                Self::default()
            }
        }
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
        let levels = document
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
                    },
                ))
            })
            .collect();
        Self { layers, levels }
    }

    /// The current journal provides a level and a target ID. Draw a level
    /// marker in the visible area without implying a local target coordinate.
    fn marker(&self, entry: &QuestJournalEntry) -> Option<(Layer, [f32; 2])> {
        entry
            .target
            .as_ref()
            .filter(|target| target.as_str() != "-")?;
        let area = self.levels.get(entry.level.as_deref()?)?;
        let [left, top, right, bottom] = self.layers.get(&area.layer)?.bounds;
        let [x0, y0, x1, y1] = area.bounds;
        let visible = Rect::new(x0, y0, x1 - x0, y1 - y0).intersect(&Rect::new(
            left,
            top,
            right - left,
            bottom - top,
        ))?;
        let [x, y] = visible.center();
        Some((
            area.layer,
            [(x - left) / (right - left), (y - top) / (bottom - top)],
        ))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Hit {
    Layer,
    Entry(usize),
}

pub(crate) struct PdaApp {
    catalog: MapCatalog,
    dialogs: SharedDialogs,
    strings: Arc<StringTable>,
    entries: Vec<QuestJournalEntry>,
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
        Self {
            catalog: MapCatalog::load(root),
            dialogs,
            strings,
            entries: Vec::new(),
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
        if let Some((layer, _)) = self
            .entries
            .get(self.selected)
            .and_then(|entry| self.catalog.marker(entry))
        {
            self.layer = layer;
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

    pub fn sync(&mut self, viewport: [f32; 2], scale: f32, shaper: &mut TextShaper) {
        if !self.open {
            if self.dirty {
                self.draw = UiDrawList::new();
                self.revision += 1;
                self.dirty = false;
            }
            return;
        }
        let now = Instant::now();
        if self
            .last_poll
            .is_none_or(|last| now.duration_since(last) >= POLL_INTERVAL)
        {
            let mut entries = self.dialogs.quest_journal(None);
            entries.sort_by_key(|entry| entry.stage != "active");
            let opening = self.last_poll.is_none();
            self.last_poll = Some(now);
            if self.entries != entries {
                let selected = self
                    .entries
                    .get(self.selected)
                    .and_then(|old| entries.iter().position(|entry| entry.id == old.id))
                    .unwrap_or(self.selected);
                self.entries = entries;
                self.pressed = None;
                self.select(selected);
            } else if opening {
                self.select(self.selected);
            }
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
        self.build_map(
            &mut tree,
            panel,
            [18.0, 80.0, map_width, inner_height - 18.0],
        );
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
            let name = self.localized(entry.title.as_deref().unwrap_or(&entry.id), &entry.id);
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
        let location = entry
            .level
            .as_deref()
            .map(|level| self.localized(level, level));
        let mut summary = stage.to_owned();
        if let Some(location) = location {
            summary.push_str("   ·   ");
            summary.push_str(location);
        }
        if let Some(target) = entry.target.as_deref().filter(|target| *target != "-") {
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
            .entries
            .iter()
            .enumerate()
            .filter_map(|(index, entry)| Some((index, self.catalog.marker(entry)?)))
            .filter(|(_, (layer, _))| *layer == self.layer);
        let mut selected = None;
        let mut drawn = std::collections::BTreeSet::new();
        for (index, (_, point)) in markers {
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
        pda.sync(viewport, 1.0, &mut shaper);
        assert!(pda.draw().indices.is_empty());
        assert_eq!(pda.revision(), 0);

        pda.toggle();
        pda.sync(viewport, 1.0, &mut shaper);
        assert!(!pda.draw().indices.is_empty());
        let open_revision = pda.revision();
        pda.sync(viewport, 1.0, &mut shaper);
        assert_eq!(pda.revision(), open_revision);

        assert!(pda.key(UiKey::Escape, true, false));
        pda.sync(viewport, 1.0, &mut shaper);
        assert!(pda.draw().indices.is_empty());
        assert_eq!(pda.revision(), open_revision + 1);
    }

    #[test]
    fn quest_pin_uses_visible_level_bounds_and_layer() {
        let catalog = MapCatalog::from_document(&LtxDocument::parse(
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
global_rect = -20,40,20,60
pda_map_layer = underground
[outside]
global_rect = 100,40,110,60
[fake]
global_rect = 10,20,10,20
",
        ));
        let mut entry = QuestJournalEntry {
            id: "quest".into(),
            stage: "active".into(),
            ready: false,
            deadline_ms: None,
            reward: 0,
            level: Some("bunker".into()),
            target: Some("stash".into()),
            title: None,
            description: None,
            icon: None,
        };
        assert_eq!(
            catalog.marker(&entry),
            Some((Layer::Underground, [0.1, 0.25]))
        );
        for level in ["outside", "fake", "unknown"] {
            entry.level = Some(level.into());
            assert!(catalog.marker(&entry).is_none());
        }
        entry.level = Some("bunker".into());
        entry.target = None;
        assert!(catalog.marker(&entry).is_none());
    }
}
