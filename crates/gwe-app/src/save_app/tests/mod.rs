//! Unit / integration and real-level tests for the app save/load pipeline.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use super::{now_ms, SaveStore};

mod container;
mod gameplay;
mod mt5_player;
mod q1;
mod q3;
mod real_level;
mod s1b;
mod s2;
mod t1;

const REAL_ROOT: &str = r"D:\Games\GlobalWarRust";

/// Monotonic suffix for temporary directory names so parallel tests in one
/// process never share a directory even when started in the same millisecond.
static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

fn temp_root(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "gwe-save-app-{tag}-{}-{}-{}",
        std::process::id(),
        now_ms(),
        TEMP_SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// Temporary `appdata` root for one test's saves (plan 93 S0). The game asset
/// root stays read-only; every slot write/delete of the store built by
/// [`Self::store`] goes under this directory, which is removed on drop.
pub(super) struct TempSaves {
    root: PathBuf,
}

impl TempSaves {
    pub(super) fn new(tag: &str) -> Self {
        Self {
            root: temp_root(tag),
        }
    }

    /// Store that reads level assets from `game_root` but stores slots under
    /// this temporary directory.
    pub(super) fn store(&self, game_root: &str, level: Option<&str>) -> SaveStore {
        let mut store = SaveStore::new(game_root, level);
        store.set_saves_root(&self.root.to_string_lossy());
        store
    }
}

impl Drop for TempSaves {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

/// Minimal synthetic level root (the identity only hashes the four files).
pub(crate) fn fake_level_root(tag: &str) -> PathBuf {
    let root = temp_root(tag);
    let level_dir = root.join("gamedata").join("levels").join("testlevel");
    std::fs::create_dir_all(&level_dir).unwrap();
    let configs = root.join("gamedata").join("configs");
    std::fs::create_dir_all(&configs).unwrap();
    std::fs::write(level_dir.join("level.geom"), b"geom-v1").unwrap();
    std::fs::write(level_dir.join("level.cform"), b"cform-v1").unwrap();
    std::fs::write(level_dir.join("level.ltx"), b"[level]\nname = testlevel\n").unwrap();
    std::fs::write(configs.join("system.ltx"), b"[system]\n").unwrap();
    root
}

fn real_level_ready(level: &str) -> bool {
    PathBuf::from(REAL_ROOT)
        .join("gamedata")
        .join("levels")
        .join(level)
        .join("level.cform")
        .is_file()
}
