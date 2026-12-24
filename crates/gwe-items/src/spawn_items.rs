//! `level.spawn` -> [`WorldItem`] list (see [`items_from_spawn`]).

use gwe_alife::spawn::SpawnObject;

use crate::ItemRegistry;

/// One item instance placed in the world by `level.spawn`.
#[derive(Clone, Debug, PartialEq)]
pub struct WorldItem {
    /// `spawn_id` of the spawn object (`level.spawn` unique id).
    pub spawn_id: u32,
    /// Item section (lower-case).
    pub section: String,
    /// Stack count (1 for one spawn object).
    pub count: u32,
    /// World position of the spawn object.
    pub position: [f32; 3],
    /// First rendered visual id of the object (`None` when it has no rendered
    /// static geometry, e.g. `--no-statics` or a missing model).
    pub visual_index: Option<u32>,
    /// Whether the item has already been picked up.
    pub taken: bool,
}

/// Collects the spawn objects whose section resolves to a registered item
/// definition into [`WorldItem`]s (spawn order preserved).
///
/// `visual_index` is left `None`: the application maps `spawn_id` to the
/// rendered static visual records (`LevelAssets::static_visuals`) itself.
/// Spawn objects that are not items (NPCs, zones, smart terrains, containers,
/// ...) are skipped.
pub fn items_from_spawn(objects: &[SpawnObject], registry: &ItemRegistry) -> Vec<WorldItem> {
    let mut out = Vec::new();
    for obj in objects {
        let section = obj.section.trim().to_ascii_lowercase();
        if section.is_empty() || registry.get(&section).is_none() {
            continue;
        }
        out.push(WorldItem {
            spawn_id: obj.spawn_id,
            section,
            count: 1,
            position: obj.position,
            visual_index: None,
            taken: false,
        });
    }
    out
}
