//! Directed faction dispositions compiled once from the game's relation rules.
use gwe_assets::AssetRoot;
use gwe_configs::{Attitude, CommunityCatalog};
use std::{collections::HashMap, path::Path, sync::Arc};

type Rows = HashMap<String, HashMap<String, i32>>;

#[derive(Clone, Debug, Default)]
pub(super) struct Diplomacy(Arc<Rows>);

impl Diplomacy {
    pub(super) fn load(root: &str) -> Result<Self, String> {
        let root = Path::new(root);
        let dir = if root.join("system.ltx").is_file() {
            root.to_owned()
        } else {
            gwe_assets::resolve_gamedata_path(root).join("configs")
        };
        let assets = AssetRoot::open(&dir).map_err(|e| e.to_string())?;
        let mut catalog = CommunityCatalog::load(&assets).map_err(|e| e.to_string())?;
        catalog
            .apply_custom_relations(&assets)
            .map_err(|e| e.to_string())?;
        let mut rows = Rows::new();
        for entry in catalog.relation_entries() {
            let disposition = match catalog.rules().classify(i64::from(entry.value)) {
                Attitude::Enemy => -1,
                Attitude::Friend => 1,
                Attitude::Neutral => 0,
            };
            rows.entry(entry.from_name.clone())
                .or_default()
                .insert(entry.to_name.clone(), disposition);
        }
        log::info!(
            "travel diplomacy: {} factions, {} directed pairs",
            rows.len(),
            catalog.relation_count()
        );
        Ok(Self(Arc::new(rows)))
    }

    /// Canonical lower-case keys. Never infer the reverse of a directed edge.
    pub(super) fn relation(&self, from: &str, to: &str) -> i32 {
        if from == to && !from.is_empty() {
            return 1;
        }
        self.0
            .get(from)
            .and_then(|row| row.get(to))
            .copied()
            .unwrap_or(0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn diplomacy_is_directed_and_unknown_is_neutral() {
        let d = Diplomacy(Arc::new(HashMap::from([(
            "a".into(),
            HashMap::from([("b".into(), -1)]),
        )])));
        assert_eq!(d.relation("a", "b"), -1);
        assert_eq!(d.relation("b", "a"), 0);
        assert_eq!(d.relation("b", "b"), 1);
        assert_eq!(d.relation("", ""), 0);
    }
    #[test]
    fn diplomacy_real_game() {
        let Ok(root) = std::env::var("GWE_TEST_ROOT") else {
            return;
        };
        let d = Diplomacy::load(&root).unwrap();
        assert!(d.0.values().any(|row| row.values().any(|&v| v < 0)));
    }
}
