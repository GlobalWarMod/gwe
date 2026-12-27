//! Lazy shared config database for the Lua API.
//!
//! The equipment layer (`gwe.actor.equip` / `equipment_stats`) and the trade
//! layer (`gwe.trade.*`) both read the typed [`ConfigDb`] of the opened root.
//! Parsing it is the most expensive part of a Lua API open (~175 ms on the GW
//! configs), and a session that only drives the UI never touches it, so
//! [`crate::LuaApi::open`] hands both layers a [`LazyConfigs`] handle instead
//! of parsing eagerly:
//!
//! * the first layer that needs its database parses the root once;
//! * the second layer reuses the same [`ConfigDb`] (no second parse);
//! * a session that never touches equipment or trade never parses it at all.

use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Instant;

use gwe_configs::ConfigDb;

/// Lazily loaded, shared [`ConfigDb`] of one game root.
#[derive(Clone, Debug)]
pub struct LazyConfigs {
    root: PathBuf,
    db: Arc<Mutex<Option<Arc<ConfigDb>>>>,
}

impl LazyConfigs {
    /// Creates a handle for `root` (`<game>`, `gamedata/` or `configs/`); no
    /// file is read until [`LazyConfigs::get`] is called.
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self {
            root: root.into(),
            db: Arc::new(Mutex::new(None)),
        }
    }

    /// Game root this handle parses.
    pub fn root(&self) -> &std::path::Path {
        &self.root
    }

    /// Whether the database has already been parsed.
    pub fn is_loaded(&self) -> bool {
        self.lock().is_some()
    }

    fn lock(&self) -> MutexGuard<'_, Option<Arc<ConfigDb>>> {
        self.db
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Parses (once) and returns the config database. Never panics: a root
    /// without configs yields an empty database with one error entry.
    ///
    /// The parse runs outside the slot lock so a slow parse of one root does
    /// not block other readers; if another thread published a database while
    /// this one parsed, the published one wins and is returned (review 95 C4).
    pub fn get(&self) -> Arc<ConfigDb> {
        if let Some(db) = self.lock().as_ref() {
            return db.clone();
        }
        let t0 = Instant::now();
        let db = Arc::new(ConfigDb::load(&self.root));
        let ms = t0.elapsed().as_secs_f64() * 1000.0;
        log::debug!(
            target: "gwe_lua",
            "configs: parsed {} section(s), {} trade(s), {} upgrade(s) from {} in {:.1} ms (lazy, shared)",
            db.len(),
            db.trades().len(),
            db.upgrades().len(),
            self.root.display(),
            ms
        );
        let mut slot = self.lock();
        slot.get_or_insert(db).clone()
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
