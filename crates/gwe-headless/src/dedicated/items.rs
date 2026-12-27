use std::path::{Path, PathBuf};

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

/// `<gamedata>/levels/<level>/level.spawn`, with the root resolved through
/// [`gwe_assets::resolve_gamedata_path`] (review 95 N3): the installation
/// directory, its `gamedata/` directory and a mixed-case `GameData` all name
/// one data directory, so a second `gamedata` segment is never appended.
pub fn level_spawn_path(root: &str, level: &str) -> PathBuf {
    gwe_assets::resolve_gamedata_path(Path::new(root))
        .join("levels")
        .join(level)
        .join("level.spawn")
}

/// `<gamedata>/levels/<level>/level.cform` (same root rule as
/// [`level_spawn_path`]).
pub fn level_cform_path(root: &str, level: &str) -> PathBuf {
    gwe_assets::resolve_gamedata_path(Path::new(root))
        .join("levels")
        .join(level)
        .join("level.cform")
}

/// Loads the level's world items from `levels/<level>/level.spawn` (same item rules as the
/// application's `ItemsApp`, without visual mapping). Missing/unreadable spawn files yield
/// an empty list plus a warning message.
pub fn load_level_items(root: &str, level: &str) -> (Vec<WorldItem>, Option<String>) {
    let gamedata = gwe_assets::resolve_gamedata_path(Path::new(root));
    let registry = gwe_items::ItemRegistry::load(&gamedata);
    let spawn_path = level_spawn_path(root, level);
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
    let path = level_cform_path(root, level);
    match std::fs::read(&path)
        .ok()
        .and_then(|bytes| gwe_assets_xray::CformMesh::parse(&bytes).ok())
    {
        Some(mesh) => ViewFocus::from_aabb(mesh.aabb),
        None => ViewFocus::default(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_root(tag: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let root = std::env::temp_dir().join(format!(
            "gwe-dedicated-items-{tag}-{}-{nanos}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        root
    }

    fn no_double_gamedata(path: &str) -> bool {
        let lower = path.replace('\\', "/").to_ascii_lowercase();
        !lower.contains("gamedata/gamedata")
    }

    fn normalized(path: &Path) -> String {
        path.to_string_lossy()
            .replace('\\', "/")
            .to_ascii_lowercase()
    }

    #[test]
    fn root_forms_resolve_to_one_gamedata_without_a_second_segment() {
        let root = temp_root("roots");
        std::fs::create_dir_all(root.join("gamedata/levels/map1")).unwrap();
        let root_str = root.to_string_lossy().to_string();
        let nested = format!("{root_str}/gamedata");
        let trailing = format!("{root_str}\\gamedata\\");
        let expected = normalized(&root.join("gamedata/levels/map1/level.spawn"));
        for form in [root_str.as_str(), nested.as_str(), trailing.as_str()] {
            let path = level_spawn_path(form, "map1");
            assert_eq!(normalized(&path), expected, "root form {form}");
            assert!(no_double_gamedata(&path.to_string_lossy()), "{path:?}");
            let cform = level_cform_path(form, "map1");
            assert_eq!(
                normalized(&cform),
                normalized(&root.join("gamedata/levels/map1/level.cform")),
                "cform root form {form}"
            );
        }
        // Missing spawn: a readable warning naming the resolved path, with no
        // `gamedata/gamedata` segment even when the already-expanded root is passed.
        let (items, warning) = load_level_items(&nested, "map1");
        assert!(items.is_empty());
        let warning = warning.expect("missing spawn warning");
        assert!(warning.contains("level.spawn"), "{warning}");
        assert!(no_double_gamedata(&warning), "{warning}");
        assert!(warning.contains("map1"), "{warning}");
        std::fs::remove_dir_all(&root).unwrap();

        // Data directory literally named `GameData` (mixed case).
        let mixed = temp_root("mixed");
        std::fs::create_dir_all(mixed.join("GameData/levels/map1")).unwrap();
        let mixed_str = mixed.to_string_lossy().to_string();
        let mixed_nested = format!("{mixed_str}/GameData");
        let expected = normalized(&mixed.join("GameData/levels/map1/level.spawn"));
        for form in [mixed_str.as_str(), mixed_nested.as_str()] {
            let path = level_spawn_path(form, "map1");
            assert_eq!(normalized(&path), expected, "root form {form}");
            assert!(no_double_gamedata(&path.to_string_lossy()), "{path:?}");
        }
        std::fs::remove_dir_all(&mixed).unwrap();
    }
}
