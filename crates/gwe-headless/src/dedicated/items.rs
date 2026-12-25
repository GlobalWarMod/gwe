use std::path::Path;

use gwe_items::WorldItem;
use gwe_net_session::net_app::ItemsSource;
use gwe_net_session::player::PlayerConfig;
use gwe_render::ViewFocus;

// ---------------------------------------------------------------------------------------------
// Dedicated items source (level.spawn items + empty static visuals)
// ---------------------------------------------------------------------------------------------

/// Authoritative world items of the dedicated server (`level.spawn` items; no renderer, so
/// no static visual ids). Implements [`ItemsSource`] for `NetSession::configure_items`.
pub struct DedicatedItems {
    pub(super) world: Vec<WorldItem>,
}

impl ItemsSource for DedicatedItems {
    fn world_items(&self) -> &[WorldItem] {
        &self.world
    }

    fn item_visuals(&self, _spawn_id: u32) -> &[u32] {
        &[]
    }
}

/// Loads the level's world items from `levels/<level>/level.spawn` (same item rules as the
/// application's `ItemsApp`, without visual mapping). Missing/unreadable spawn files yield
/// an empty list plus a warning message.
pub fn load_level_items(root: &str, level: &str) -> (Vec<WorldItem>, Option<String>) {
    let registry = gwe_items::ItemRegistry::load(Path::new(root));
    let spawn_path = Path::new(root)
        .join("gamedata")
        .join("levels")
        .join(level)
        .join("level.spawn");
    let bytes = match std::fs::read(&spawn_path) {
        Ok(bytes) => bytes,
        Err(error) => {
            return (
                Vec::new(),
                Some(format!("{}: {error}", spawn_path.display())),
            )
        }
    };
    match gwe_alife::spawn::SpawnFile::parse_level_spawn(&bytes) {
        Ok(spawn) => (
            gwe_items::items_from_spawn(&spawn.objects, &registry),
            None,
        ),
        Err(error) => (
            Vec::new(),
            Some(format!("{}: {error}", spawn_path.display())),
        ),
    }
}

// ---------------------------------------------------------------------------------------------
// Dedicated server
// ---------------------------------------------------------------------------------------------

/// Player feet at the level focus (same formula the server player spawn uses:
/// `spawn_player` places the feet `capsule_center_offset` below the focus centre).
pub fn spawn_feet(focus: ViewFocus, config: &PlayerConfig) -> [f32; 3] {
    [
        focus.center.x,
        focus.center.y - config.capsule_center_offset(),
        focus.center.z,
    ]
}

/// Camera/focus of a level from `level.cform`'s header AABB (same as the application's
/// `level::load`: `ViewFocus::from_aabb(cform_aabb)`); falls back to the default focus.
pub fn level_focus(root: &str, level: &str) -> ViewFocus {
    let path = Path::new(root)
        .join("gamedata")
        .join("levels")
        .join(level)
        .join("level.cform");
    match std::fs::read(&path)
        .ok()
        .and_then(|bytes| gwe_assets_xray::CformMesh::parse(&bytes).ok())
    {
        Some(mesh) => ViewFocus::from_aabb(mesh.aabb),
        None => ViewFocus::default(),
    }
}
