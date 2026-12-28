//! Lazy shared config database for the Lua API.
//!
//! The equipment layer (`gwe.actor.equip` / `equipment_stats`) and the trade
//! layer (`gwe.trade.*`) both read the typed [`ConfigDb`] of the opened root.
//! An existing item registry provides its immutable generation. Otherwise
//! the first reader initializes this handle once, independently of other roots.

use std::path::PathBuf;
use std::sync::{Arc, OnceLock};
use std::time::Instant;

use gwe_configs::ConfigDb;

/// Lazily loaded, shared [`ConfigDb`] of one game root.
#[derive(Clone, Debug)]
pub struct LazyConfigs {
    root: PathBuf,
    db: Arc<OnceLock<Arc<ConfigDb>>>,
}

impl LazyConfigs {
    /// Creates a handle for `root` (`<game>`, `gamedata/` or `configs/`); no
    /// file is read until [`LazyConfigs::get`] is called.
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self {
            root: root.into(),
            db: Arc::default(),
        }
    }

    pub(crate) fn from_items(root: &std::path::Path, items: &gwe_items::ItemRegistry) -> Self {
        let configs = Self::new(root);
        if let Some(db) = items.configs().filter(|db| db.belongs_to(root)) {
            configs.db.get_or_init(|| Arc::clone(db));
        }
        configs
    }

    /// Game root this handle parses.
    pub fn root(&self) -> &std::path::Path {
        &self.root
    }

    /// Whether the database has already been parsed.
    pub fn is_loaded(&self) -> bool {
        self.db.get().is_some()
    }

    /// Parses (once) and returns the config database. Never panics: a root
    /// without configs yields an empty database with one error entry.
    ///
    /// Initialisation is scoped to this generation, never a global lock.
    pub fn get(&self) -> Arc<ConfigDb> {
        Arc::clone(self.db.get_or_init(|| {
            let t0 = Instant::now();
            let db = Arc::new(ConfigDb::load(&self.root));
            log::debug!(
                target: "gwe_lua",
                "configs: parsed {} sections from {} in {:.1} ms (lazy, shared)",
                db.len(), self.root.display(), t0.elapsed().as_secs_f64() * 1000.0
            );
            db
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lazy_configs_parses_once_and_shares_the_database() {
        let root = std::env::temp_dir().join(format!(
            "gwe-lazy-configs-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let configs = LazyConfigs::new(&root);
        assert!(!configs.is_loaded(), "nothing is parsed before the first use");
        let first = configs.get();
        assert!(configs.is_loaded());
        let second = configs.get();
        assert!(Arc::ptr_eq(&first, &second), "the same parse is reused");
        // A clone shares the slot with the original.
        let clone = configs.clone();
        assert!(clone.is_loaded());
        assert!(Arc::ptr_eq(&first, &clone.get()));
        assert_eq!(configs.root(), root.as_path());
        // A missing configs directory yields an empty database, not a panic.
        assert!(first.is_empty());
        assert!(!first.errors().is_empty());
    }
}
