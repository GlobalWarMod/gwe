//! Plan 78 D1–D2: community catalog, directed relations, thresholds and
//! goodwill (synthetic documents plus the real GlobalWar content, skipped
//! with a message when absent).

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use gwe_assets::AssetRoot;
use gwe_configs::{
    attitude, attitude_value, Attitude, CatalogDiagnostic, CommunityCatalog, CommunityId, Goodwill,
    PersonalAdjustments, RelationLookupError, COMMUNITY_SAVE_NAMESPACE, CUSTOM_RELATIONS_PATH,
    RELATION_VALUE_MAX, RELATION_VALUE_MIN,
};

const REAL_GAME: &str = r"D:\Games\GlobalWarRust";

static NEXT_ID: AtomicUsize = AtomicUsize::new(0);

struct TempTree {
    root: PathBuf,
}

impl TempTree {
    fn new(tag: &str) -> Self {
        let id = NEXT_ID.fetch_add(1, Ordering::SeqCst);
        let root = std::env::temp_dir().join(format!(
            "gwe-configs-rel-{}-{}-{}",
            std::process::id(),
            tag,
            id
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        Self { root }
    }

    fn write(&self, rel: &str, content: &str) {
        let path = self.root.join(rel);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, content).unwrap();
    }

    fn configs_dir(&self) -> PathBuf {
        self.root.join("configs")
    }
}

impl Drop for TempTree {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

const SYNTH_RELATIONS: &str = "\
[game_relations]
attitude_neutal_threshold = -1000
attitude_friend_threshold = 1000
communities = alpha, 0, beta, 1, actor_alpha, 2, actor_beta, 3, gamma, 4, gamma, 5, delta, 1, bad, x
";

fn synthetic_tree() -> TempTree {
    let tree = TempTree::new("synth");
    tree.write("configs/creatures/game_relations.ltx", SYNTH_RELATIONS);
    tree.write(
        "configs/creatures/relations/alpha.ltx",
        "[alpha]\nbeta = -4000\ngamma = 5000\nmissing = 100\ndelta = abc\n",
    );
    tree.write(
        "configs/creatures/relations/gamma.ltx",
        "[gamma]\nalpha = 4000\n",
    );
    tree.write(
        "configs/creatures/relations/ghost.ltx",
        "[ghost]\nalpha = -4000\n\n[gamma]\nalpha = -4000\n",
    );
    tree.write(
        "configs/creatures/game_relations_custom.ltx",
        "[alpha]\ngamma = 1000\n",
    );
    tree
}

fn synthetic_catalog(tree: &TempTree) -> CommunityCatalog {
    let assets = AssetRoot::open(tree.configs_dir()).expect("open synthetic configs");
    CommunityCatalog::load(&assets).expect("load synthetic catalog")
}

#[test]
fn synthetic_catalog_diagnoses_duplicates_unknown_ends_and_ranges() {
    let tree = synthetic_tree();
    let catalog = synthetic_catalog(&tree);

    // 5 valid communities: alpha, beta, actor_alpha, actor_beta, gamma.
    assert_eq!(catalog.communities().len(), 5);
    assert_eq!(catalog.community("alpha").unwrap().id, CommunityId(0));
    assert_eq!(catalog.community("actor_alpha").unwrap().id, CommunityId(2));
    assert_eq!(catalog.community("gamma").unwrap().team, 4);
    assert!(catalog.community("delta").is_none());

    let diagnostics = catalog.diagnostics();
    assert!(
        diagnostics
            .iter()
            .any(|d| matches!(d, CatalogDiagnostic::DuplicateCommunity { name, .. } if name == "gamma")),
        "{diagnostics:?}"
    );
    assert!(diagnostics.iter().any(|d| matches!(
        d,
        CatalogDiagnostic::DuplicateTeam { team: 1, name, first, .. }
            if name == "delta" && first == "beta"
    )));
    assert!(diagnostics.iter().any(|d| matches!(
        d,
        CatalogDiagnostic::MalformedCommunityEntry { entry, .. } if entry.contains("bad")
    )));
    assert!(diagnostics.iter().any(|d| matches!(
        d,
        CatalogDiagnostic::RelationOutOfRange { from, to, value: 5000, .. }
            if from == "alpha" && to == "gamma"
    )));
    assert!(diagnostics.iter().any(|d| matches!(
        d,
        CatalogDiagnostic::UnknownRelationEnd { from, to, unknown, .. }
            if from == "alpha" && to == "missing" && unknown == "missing"
    )));
    assert!(diagnostics.iter().any(|d| matches!(
        d,
        CatalogDiagnostic::MalformedRelationValue { from, to, value, .. }
            if from == "alpha" && to == "delta" && value == "abc"
    )));
    assert!(diagnostics.iter().any(|d| matches!(
        d,
        CatalogDiagnostic::UnknownRelationEnd { from, to, unknown, .. }
            if from == "ghost" && to == "alpha" && unknown == "ghost"
    )));
    assert!(diagnostics.iter().any(|d| matches!(
        d,
        CatalogDiagnostic::DuplicateRelation { from, to, .. } if from == "gamma" && to == "alpha"
    )));
    assert_eq!(diagnostics.len(), 8, "{diagnostics:?}");

    // Out-of-range / unknown / malformed pairs are skipped; a duplicate pair
    // is overridden by the later document.
    assert_eq!(catalog.relation_value("alpha", "beta"), Some(-4000));
    assert_eq!(catalog.relation_value("alpha", "gamma"), Some(0));
    assert_eq!(catalog.relation_value("alpha", "missing"), None);
    assert_eq!(catalog.relation_value("gamma", "alpha"), Some(-4000));
    assert_eq!(catalog.relation_count(), 2);

    // Local section keys and sources are kept per pair and per document.
    let entry = catalog.relation_entry("alpha", "beta").unwrap();
    assert_eq!(entry.source, "creatures/relations/alpha.ltx");
    assert_eq!(entry.section, "alpha");
    assert_eq!(entry.from, CommunityId(0));
    assert_eq!(entry.to, CommunityId(1));
    let gamma_entry = catalog.relation_entry("gamma", "alpha").unwrap();
    assert_eq!(gamma_entry.source, "creatures/relations/ghost.ltx");
    assert_eq!(gamma_entry.section, "gamma");

    let docs = catalog.documents();
    assert_eq!(docs.len(), 4, "{docs:?}");
    assert_eq!(docs[0].source, "creatures/game_relations.ltx");
    assert_eq!(docs[0].sections, vec!["game_relations".to_string()]);
    let relation_docs: Vec<&str> = docs[1..].iter().map(|d| d.source.as_str()).collect();
    assert_eq!(
        relation_docs,
        [
            "creatures/relations/alpha.ltx",
            "creatures/relations/gamma.ltx",
            "creatures/relations/ghost.ltx"
        ]
    );
    assert_eq!(docs[1].sections, vec!["alpha".to_string()]);
    assert_eq!(docs[2].sections, vec!["gamma".to_string()]);
    assert_eq!(docs[3].sections, vec!["ghost".to_string(), "gamma".to_string()]);
}

#[test]
fn synthetic_catalog_keeps_asymmetry_and_actor_fallback() {
    let tree = synthetic_tree();
    let catalog = synthetic_catalog(&tree);
    // alpha -> beta = -4000; the reverse pair is absent = 0 (never mirrored).
    assert_eq!(catalog.relation_value("alpha", "beta"), Some(-4000));
    assert_eq!(catalog.relation_value("beta", "alpha"), Some(0));
    assert!(catalog.relation_entry("beta", "alpha").is_none());
    // actor_* variants resolve through the base community pair.
    assert_eq!(catalog.relation_value("actor_alpha", "actor_beta"), Some(-4000));
    assert_eq!(catalog.relation_value("actor_beta", "actor_alpha"), Some(0));
    assert_eq!(
        catalog.relation_entry("actor_alpha", "actor_beta").unwrap().from_name,
        "alpha"
    );
}

#[test]
fn custom_relations_apply_separately_and_change_the_version() {
    let tree = synthetic_tree();
    let assets = AssetRoot::open(tree.configs_dir()).unwrap();
    let base = CommunityCatalog::load(&assets).unwrap();
    let base_version = base.version();
    assert_ne!(base_version, 0);
    // The base catalog does not read game_relations_custom.ltx.
    assert!(base
        .documents()
        .iter()
        .all(|d| d.source != CUSTOM_RELATIONS_PATH));
    assert_eq!(base.relation_value("alpha", "gamma"), Some(0));

    let mut with_custom = base.clone();
    let diagnostics = with_custom.apply_custom_relations(&assets).unwrap();
    assert!(diagnostics.is_empty(), "{diagnostics:?}");
    assert_eq!(with_custom.relation_value("alpha", "gamma"), Some(1000));
    assert_ne!(with_custom.version(), base_version);
    assert_eq!(base.version(), base_version, "base catalog is untouched");
    let custom_doc = with_custom.documents().last().unwrap();
    assert_eq!(custom_doc.source, CUSTOM_RELATIONS_PATH);
    assert_eq!(custom_doc.sections, vec!["alpha".to_string()]);
    assert_eq!(custom_doc.relations, 1);
    let entry = with_custom.relation_entry("alpha", "gamma").unwrap();
    assert_eq!(entry.value, 1000);
    assert_eq!(entry.source, CUSTOM_RELATIONS_PATH);
}

#[test]
fn save_keys_and_lookup_errors() {
    let tree = synthetic_tree();
    let catalog = synthetic_catalog(&tree);
    let c = catalog.community("actor_alpha").unwrap();
    assert_eq!(
        c.save_key,
        format!("{COMMUNITY_SAVE_NAMESPACE}:actor_alpha")
    );
    assert_eq!(catalog.community_by_save_key(&c.save_key).unwrap().name, "actor_alpha");
    assert_eq!(
        catalog.community_by_save_key("gw.relations.community:removed_mod").unwrap_err(),
        RelationLookupError::UnknownSaveKey {
            key: "gw.relations.community:removed_mod".to_string()
        }
    );
    assert_eq!(catalog.community_by_id(CommunityId(2)).unwrap().name, "actor_alpha");
    assert!(catalog.community_by_id(CommunityId(99)).is_none());
    assert_eq!(catalog.relation_value("nope", "alpha"), None);
    assert_eq!(
        attitude(&catalog, "alpha", "nope", PersonalAdjustments::NONE).unwrap_err(),
        RelationLookupError::UnknownCommunity {
            name: "nope".to_string()
        }
    );
}

#[test]
fn thresholds_and_goodwill_bounds_are_enforced() {
    let tree = synthetic_tree();
    let catalog = synthetic_catalog(&tree);
    let rules = *catalog.rules();
    assert_eq!(rules.neutral_threshold, -1000);
    assert_eq!(rules.friend_threshold, 1000);
    assert_eq!(rules.goodwill_min, -8000);
    assert_eq!(rules.goodwill_max, 1000);
    assert_eq!((Goodwill::MIN, Goodwill::MAX), (-8000, 1000));
    assert_eq!((RELATION_VALUE_MIN, RELATION_VALUE_MAX), (-4000, 4000));

    // Synthetic catalog has no beta -> alpha pair (0 base), so the personal
    // adjustments drive the boundary cases.
    let zero = PersonalAdjustments::NONE;
    let personal = |v: i64| PersonalAdjustments::new(Goodwill::clamped(v), Goodwill::ZERO);
    assert_eq!(attitude(&catalog, "beta", "alpha", zero).unwrap(), Attitude::Neutral);
    assert_eq!(
        attitude(&catalog, "beta", "alpha", personal(-999)).unwrap(),
        Attitude::Neutral
    );
    assert_eq!(
        attitude(&catalog, "beta", "alpha", personal(-1000)).unwrap(),
        Attitude::Neutral
    );
    assert!(rules.is_hostile(attitude_value(&catalog, "beta", "alpha", personal(-1000)).unwrap()));
    assert_eq!(
        attitude(&catalog, "beta", "alpha", personal(-1001)).unwrap(),
        Attitude::Enemy
    );
    assert_eq!(
        attitude(&catalog, "beta", "alpha", personal(999)).unwrap(),
        Attitude::Neutral
    );
    assert_eq!(
        attitude(&catalog, "beta", "alpha", personal(1000)).unwrap(),
        Attitude::Friend
    );
    assert_eq!(
        attitude(
            &catalog,
            "beta",
            "alpha",
            PersonalAdjustments::new(Goodwill::clamped(1000), Goodwill::clamped(1))
        )
        .unwrap(),
        Attitude::Friend
    );
    assert_eq!(
        attitude_value(
            &catalog,
            "beta",
            "alpha",
            PersonalAdjustments::new(Goodwill::clamped(1000), Goodwill::clamped(1))
        )
        .unwrap(),
        1001
    );
    // Goodwill limits clamp the adjustments, never the base relation (±4000
    // stays intact: -4000 + clamped 1000 = -3000 is still an enemy).
    assert_eq!(
        attitude(
            &catalog,
            "alpha",
            "beta",
            PersonalAdjustments::new(Goodwill::clamped(5000), Goodwill::ZERO)
        )
        .unwrap(),
        Attitude::Enemy
    );
    assert_eq!(
        attitude_value(
            &catalog,
            "alpha",
            "beta",
            PersonalAdjustments::new(Goodwill::clamped(5000), Goodwill::ZERO)
        )
        .unwrap(),
        -3000
    );
    assert_eq!(Goodwill::try_new(1001), None);
    assert_eq!(Goodwill::try_new(-8001), None);
    assert_eq!(Goodwill::try_new(-8000), Some(Goodwill::clamped(-8000)));
}

fn real_configs_dir() -> Option<PathBuf> {
    let p = Path::new(REAL_GAME).join("gamedata").join("configs");
    if p.join("creatures").join("game_relations.ltx").is_file() {
        Some(p)
    } else {
        eprintln!(
            "skipping real relation catalog test: {} is not present",
            p.display()
        );
        None
    }
}

#[test]
fn real_catalog_matches_the_plan_numbers() {
    let Some(dir) = real_configs_dir() else {
        return;
    };
    let assets = AssetRoot::open(&dir).unwrap();
    let catalog = CommunityCatalog::load(&assets).unwrap();
    assert!(catalog.diagnostics().is_empty(), "{:?}", catalog.diagnostics());

    // 86 communities (41 actor_* variants), 44 relation documents.
    let communities = catalog.communities();
    assert_eq!(communities.len(), 86);
    assert_eq!(
        communities.iter().filter(|c| c.name.starts_with("actor_")).count(),
        41
    );
    let relation_docs: Vec<&str> = catalog
        .documents()
        .iter()
        .skip(1)
        .map(|d| d.source.as_str())
        .collect();
    assert_eq!(relation_docs.len(), 44);
    assert!(relation_docs
        .iter()
        .all(|s| s.starts_with("creatures/relations/") && s.ends_with(".ltx")));
    assert!(catalog
        .documents()
        .iter()
        .all(|d| d.source != CUSTOM_RELATIONS_PATH));
    // Every relation document has one local section named after the file.
    for doc in catalog.documents().iter().skip(1) {
        assert_eq!(doc.sections.len(), 1, "{}", doc.source);
        let stem = doc.source.rsplit('/').next().unwrap().trim_end_matches(".ltx");
        assert_eq!(doc.sections[0], stem, "{}", doc.source);
    }

    // 787 directed pairs: 723 x -4000, 20 x +2000, 44 x +4000.
    assert_eq!(catalog.relation_count(), 787);
    let count = |v: i32| catalog.relation_entries().filter(|e| e.value == v).count();
    assert_eq!(count(-4000), 723);
    assert_eq!(count(2000), 20);
    assert_eq!(count(4000), 44);

    // Asymmetry: arena_enemy -> dead = -4000, the reverse is absent (0).
    assert_eq!(catalog.relation_value("arena_enemy", "dead"), Some(-4000));
    assert_eq!(catalog.relation_value("dead", "arena_enemy"), Some(0));
    let arena = catalog.relation_entry("arena_enemy", "dead").unwrap();
    assert_eq!(arena.source, "creatures/relations/arena_enemy.ltx");
    assert_eq!(arena.section, "arena_enemy");

    // Full 86 x 86 matrix with the actor_ fallback: 3040 non-zero entries,
    // 4356 zeros and exactly 6 unordered pairs with differing directions.
    let mut nonzero = 0usize;
    let mut asymmetric = 0usize;
    for (i, a) in communities.iter().enumerate() {
        for (j, b) in communities.iter().enumerate() {
            if catalog.relation_value(&a.name, &b.name).unwrap() != 0 {
                nonzero += 1;
            }
            if i < j {
                let ab = catalog.relation_value(&a.name, &b.name).unwrap();
                let ba = catalog.relation_value(&b.name, &a.name).unwrap();
                if ab != ba {
                    asymmetric += 1;
                }
            }
        }
    }
    assert_eq!(nonzero, 3040);
    assert_eq!(86 * 86 - nonzero, 4356);
    assert_eq!(asymmetric, 6);

    // Thresholds with the data typo, goodwill limits.
    let rules = catalog.rules();
    assert_eq!(rules.neutral_threshold, -1000);
    assert_eq!(rules.friend_threshold, 1000);
    assert_eq!((rules.goodwill_min, rules.goodwill_max), (-8000, 1000));

    // Attitude examples on real pairs: arena_enemy -> dead is an enemy,
    // the reverse direction is neutral; a personal grudge turns an ally into
    // an enemy; removing the adjustment restores the base attitude.
    assert_eq!(
        attitude(&catalog, "arena_enemy", "dead", PersonalAdjustments::NONE).unwrap(),
        Attitude::Enemy
    );
    assert_eq!(
        attitude(&catalog, "dead", "arena_enemy", PersonalAdjustments::NONE).unwrap(),
        Attitude::Neutral
    );
    let grudge = PersonalAdjustments::new(Goodwill::clamped(-8000), Goodwill::ZERO);
    assert_eq!(
        attitude(&catalog, "dead", "dead", PersonalAdjustments::NONE).unwrap(),
        Attitude::Friend
    );
    assert_eq!(
        attitude(&catalog, "dead", "dead", grudge).unwrap(),
        Attitude::Enemy
    );
    assert_eq!(
        attitude(&catalog, "dead", "dead", PersonalAdjustments::NONE).unwrap(),
        Attitude::Friend,
        "ceasefire: dropping the adjustment restores neutrality/friendship"
    );
    assert_eq!(
        attitude_value(&catalog, "dead", "dead", grudge).unwrap(),
        4000 - 8000
    );
}

#[test]
fn real_custom_file_is_separate_from_the_base_catalog() {
    let Some(dir) = real_configs_dir() else {
        return;
    };
    let custom_path = dir.join("creatures").join("game_relations_custom.ltx");
    if !custom_path.is_file() {
        eprintln!(
            "skipping real custom relation test: {} is not present",
            custom_path.display()
        );
        return;
    }
    let assets = AssetRoot::open(&dir).unwrap();
    let base = CommunityCatalog::load(&assets).unwrap();
    let base_version = base.version();
    assert_eq!(base.relation_count(), 787);
    assert!(base
        .documents()
        .iter()
        .all(|d| d.source != CUSTOM_RELATIONS_PATH));

    let mut with_custom = base.clone();
    let diagnostics = with_custom.apply_custom_relations(&assets).unwrap();
    assert!(diagnostics.is_empty(), "{diagnostics:?}");
    assert!(
        with_custom.relation_count() > 787,
        "custom relations add pairs: {}",
        with_custom.relation_count()
    );
    assert_ne!(with_custom.version(), base_version);
    assert_eq!(base.version(), base_version);
    assert_eq!(base.relation_count(), 787);
    let custom_doc = with_custom.documents().last().unwrap();
    assert_eq!(custom_doc.source, CUSTOM_RELATIONS_PATH);
    assert!(custom_doc.sections.contains(&"faction_1".to_string()));
    let entry = with_custom.relation_entry("osoznanie", "faction_1").unwrap();
    assert_eq!(entry.value, -4000);
    assert_eq!(entry.source, CUSTOM_RELATIONS_PATH);
}

#[test]
fn rule_snapshot_is_immutable_for_the_tick() {
    let tree = synthetic_tree();
    let catalog = Arc::new(synthetic_catalog(&tree));
    let snapshot = catalog.publish_rules(42);
    assert_eq!(snapshot.tick(), 42);
    assert_eq!(snapshot.version(), catalog.version());
    let before = snapshot.version();
    let base_attr = snapshot
        .attitude("alpha", "beta", PersonalAdjustments::NONE)
        .unwrap();
    assert_eq!(base_attr, Attitude::Enemy);

    // A newer catalog version (with overrides applied) does not affect the
    // published snapshot.
    let mut updated = (*catalog).clone();
    let assets = AssetRoot::open(tree.configs_dir()).unwrap();
    updated.apply_custom_relations(&assets).unwrap();
    let next = Arc::new(updated);
    let next_snapshot = next.publish_rules(43);
    assert_ne!(next_snapshot.version(), before);
    assert_eq!(snapshot.version(), before, "published rules stay immutable");
    assert_eq!(
        snapshot.attitude("alpha", "beta", PersonalAdjustments::NONE).unwrap(),
        base_attr
    );
    assert_eq!(
        snapshot.attitude("alpha", "gamma", PersonalAdjustments::NONE).unwrap(),
        Attitude::Neutral
    );
    assert_eq!(
        next_snapshot
            .attitude("alpha", "gamma", PersonalAdjustments::NONE)
            .unwrap(),
        Attitude::Friend
    );
    // Classification helpers on the snapshot use its own rules version.
    assert_eq!(snapshot.classify(-1001), Attitude::Enemy);
    assert_eq!(snapshot.classify(-1000), Attitude::Neutral);
    assert_eq!(snapshot.classify(1000), Attitude::Friend);
    let cloned = snapshot.clone();
    assert_eq!(cloned.tick(), 42);
}

#[test]
fn load_from_root_accepts_the_configs_and_gamedata_style_roots() {
    let tree = synthetic_tree();
    tree.write("configs/system.ltx", "[system]\n");
    let via_configs = CommunityCatalog::load_from_root(&tree.configs_dir()).unwrap();
    let via_game = CommunityCatalog::load_from_root(&tree.root).unwrap();
    assert_eq!(via_configs.version(), via_game.version());
    assert_eq!(via_configs.communities().len(), 5);
    let missing = CommunityCatalog::load_from_root(Path::new(r"Z:\definitely\not\here"));
    assert!(missing.is_err());
}
