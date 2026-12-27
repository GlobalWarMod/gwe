//! Plan 78 D3: `npc_in_squad` parsing before filtering, absent vs malformed,
//! inheritance `a -> b -> c`, grouped warnings with examples and counters,
//! parent base sections from the proper document set (synthetic documents
//! plus the real GlobalWar content, skipped with a message when absent).

use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};

use gwe_alife::{load_squad_defs, parse_npc_in_squad, SquadDef, SquadDefs};
use gwe_assets::AssetRoot;

const REAL_GAME: &str = r"D:\Games\GlobalWarRust";

static NEXT_ID: AtomicUsize = AtomicUsize::new(0);

struct TempTree {
    root: PathBuf,
}

impl TempTree {
    fn new(tag: &str) -> Self {
        let id = NEXT_ID.fetch_add(1, Ordering::SeqCst);
        let root = std::env::temp_dir().join(format!(
            "gwe-alife-squad-{}-{}-{}",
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
}

impl Drop for TempTree {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn find<'a>(defs: &'a SquadDefs, section: &str) -> &'a SquadDef {
    defs.defs
        .iter()
        .find(|d| d.section == section)
        .unwrap_or_else(|| panic!("section {section} not loaded"))
}

fn synth_tree() -> TempTree {
    let tree = TempTree::new("synth");
    // Parent base section from the proper companion document.
    tree.write(
        "gamedata/configs/misc/m_online_offline_group.ltx",
        "[online_offline_group]\nGroupControlSection = spawn_group\nclass = ON_OFF_S\n",
    );
    tree.write(
        "gamedata/configs/misc/squad_descr.ltx",
        "\
[missing_base]:online_offline_group
faction = stray
npc = one

[a]:online_offline_group
faction = blue
npc = one, two
npc_in_squad = 5

[b]:a
[c]:b

[d]:online_offline_group
faction = red
npc_in_squad = 3, error, 9

[e]:online_offline_group
faction = green
npc_in_squad = 9, 1, 7

[f]:online_offline_group
faction = yellow
npc_in_squad = -1

[g]:online_offline_group
faction = gray
npc_in_squad = 9, 1

[h]:online_offline_group
faction = pink
npc_in_squad = 2, 4

[i]:online_offline_group
faction = cyan
npc = only

[j]:online_offline_group
faction = white
npc_in_squad = 3, 3

[k]:nonexistent_parent
faction = violet
npc = ghost
",
    );
    tree
}

#[test]
fn parses_tokens_before_filtering_and_separates_absence_from_error() {
    let tree = synth_tree();
    let assets = AssetRoot::open(&tree.root).expect("open asset root");
    let defs = load_squad_defs(&assets).expect("load squad defs");

    // Parent base resolved from m_online_offline_group.ltx: no bogus warning.
    assert_eq!(defs.parent_bases, vec!["online_offline_group".to_string()]);
    assert!(
        !defs
            .warnings
            .iter()
            .any(|w| w.contains("online_offline_group")),
        "{:?}",
        defs.warnings
    );

    // Valid single size and ordered pair.
    assert_eq!(find(&defs, "j").npc_in_squad, Some((3, 3)));
    assert!(find(&defs, "j").npc_in_squad_error.is_none());
    assert_eq!(find(&defs, "j").typical_members(), 3);
    assert_eq!(find(&defs, "h").npc_in_squad, Some((2, 4)));
    assert_eq!(find(&defs, "h").typical_members(), 4);

    // Inheritance a -> b -> c keeps the parsed size of a.
    for section in ["a", "b", "c"] {
        let def = find(&defs, section);
        assert_eq!(def.faction, "blue", "{section}");
        assert_eq!(def.npc, vec!["one".to_string(), "two".to_string()], "{section}");
        assert_eq!(def.npc_in_squad, Some((5, 5)), "{section}");
        assert!(def.npc_in_squad_error.is_none(), "{section}");
        assert!(def.has_valid_size(), "{section}");
    }

    // Missing key is not an error.
    let absence = find(&defs, "i");
    assert_eq!(absence.npc_in_squad, None);
    assert_eq!(absence.npc_in_squad_error, None);
    assert!(absence.has_valid_size());
    assert_eq!(absence.typical_members(), 1);

    // Malformed values are diagnosed errors, not guesses.
    let d = find(&defs, "d");
    assert_eq!(d.npc_in_squad, None, "3,error,9 must not become 3..9");
    let d_err = d.npc_in_squad_error.as_deref().expect("d error");
    assert!(d_err.contains("3 tokens"), "{d_err}");
    assert!(!d.has_valid_size());

    let e = find(&defs, "e");
    assert_eq!(e.npc_in_squad, None, "9,1,7 must not become 9..1");
    let e_err = e.npc_in_squad_error.as_deref().expect("e error");
    assert!(e_err.contains("3 tokens"), "{e_err}");

    let f = find(&defs, "f");
    assert_eq!(f.npc_in_squad, None, "-1 must not become an absent range");
    let f_err = f.npc_in_squad_error.as_deref().expect("f error");
    assert!(f_err.contains("-1"), "{f_err}");

    let g = find(&defs, "g");
    assert_eq!(g.npc_in_squad, None, "9,1 is not an ordered pair");
    let g_err = g.npc_in_squad_error.as_deref().expect("g error");
    assert!(g_err.contains("exceeds"), "{g_err}");

    let invalid: Vec<&str> = defs
        .invalid_size_templates()
        .map(|d| d.section.as_str())
        .collect();
    assert_eq!(invalid, vec!["d", "e", "f", "g"]);

    // Grouped warnings: identical messages carry a counter and examples.
    let tokens = defs
        .warning_groups
        .iter()
        .find(|g| g.message == "npc_in_squad: expected one size or a min,max pair, got 3 tokens")
        .expect("grouped token-count warning");
    assert_eq!(tokens.count, 2);
    assert_eq!(
        tokens.examples,
        vec!["d=\"3,error,9\"".to_string(), "e=\"9,1,7\"".to_string()]
    );
    let range = defs
        .warning_groups
        .iter()
        .find(|g| g.message.contains("size -1 is outside"))
        .expect("grouped range warning");
    assert_eq!(range.count, 1);
    assert_eq!(range.examples, vec!["f=\"-1\"".to_string()]);
    let order = defs
        .warning_groups
        .iter()
        .find(|g| g.message.contains("min 9 exceeds max 1"))
        .expect("grouped order warning");
    assert_eq!(order.count, 1);
    assert_eq!(order.examples, vec!["g=\"9,1\"".to_string()]);

    // Unknown base section from a template is grouped with its example.
    let missing = defs
        .warning_groups
        .iter()
        .find(|g| g.message == "section [?]: unknown base section [nonexistent_parent]")
        .expect("grouped unknown base warning");
    assert_eq!(missing.count, 1);
    assert_eq!(missing.examples, vec!["k".to_string()]);
    // `warnings` mirrors the groups as summaries.
    assert_eq!(defs.warnings.len(), defs.warning_groups.len());
    assert!(defs
        .warnings
        .iter()
        .any(|w| w == &missing.summary() && w.contains("x1")));
}

#[test]
fn parser_unit_cases() {
    assert_eq!(parse_npc_in_squad("3"), Ok((3, 3)));
    assert_eq!(parse_npc_in_squad("3, 5"), Ok((3, 5)));
    assert!(parse_npc_in_squad("3,error,9").is_err());
    assert!(parse_npc_in_squad("9,1,7").is_err());
    assert!(parse_npc_in_squad("-1").is_err());
    assert!(parse_npc_in_squad("9,1").is_err());
    assert!(parse_npc_in_squad("0").is_err());
    assert!(parse_npc_in_squad("1,,2").is_err());
}

#[test]
fn real_squad_descr_has_no_rejected_sizes_and_no_parent_noise() {
    let root = PathBuf::from(REAL_GAME);
    if !root.join("gamedata").is_dir() {
        eprintln!(
            "skipping real squad_descr test: {} is not present",
            root.display()
        );
        return;
    }
    let assets = AssetRoot::open(&root).expect("open asset root");
    let defs = load_squad_defs(&assets).expect("load squad defs");
    assert!(defs.len() >= 1400, "templates: {}", defs.len());
    assert_eq!(defs.factions.len(), 48);
    assert!(
        defs.parent_bases
            .contains(&"online_offline_group".to_string()),
        "{:?}",
        defs.parent_bases
    );
    assert!(
        !defs
            .warnings
            .iter()
            .any(|w| w.contains("online_offline_group")),
        "parent base resolved from m_online_offline_group.ltx"
    );
    assert_eq!(
        defs.invalid_size_templates().count(),
        0,
        "real content has no malformed npc_in_squad values"
    );
    // Real values include a single size and a pair.
    let rybech = find(&defs, "army_sim_squad_rybech");
    assert_eq!(rybech.npc_in_squad, Some((3, 3)));
    assert_eq!(rybech.typical_members(), 3);
    let single = defs
        .defs
        .iter()
        .find(|d| d.npc_in_squad == Some((7, 7)))
        .expect("a single-size template (`npc_in_squad = 7`)");
    assert_eq!(single.npc_in_squad, Some((7, 7)));
    let wolf = find(&defs, "esc_2_12_stalker_wolf_squad");
    assert_eq!(wolf.faction, "stalker");
    assert_eq!(wolf.npc, vec!["esc_2_12_stalker_wolf".to_string()]);
    assert_eq!(wolf.npc_in_squad, None);
    assert!(wolf.has_valid_size());
}
