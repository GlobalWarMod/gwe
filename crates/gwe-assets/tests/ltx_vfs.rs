//! Tests for the `gwe-assets` contract: VFS + LTX parser.
//!
//! Real-data tests use the GlobalWar test tree at `D:\Games\GlobalWarRust`
//! when it is present (they are skipped on other machines).

use std::fs;
use std::path::{Path, PathBuf};

use gwe_assets::{AssetError, AssetRoot, LtxDocument};

const DATA_INSTALL: &str = r"D:\Games\GlobalWarRust";

fn data_install() -> Option<PathBuf> {
    let p = PathBuf::from(DATA_INSTALL);
    if p.join("gamedata").is_dir() {
        Some(p)
    } else {
        None
    }
}

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "gwe_assets_test_{}_{}_{}",
        tag,
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir_all(&dir).unwrap();
    dir
}

// ---------------------------------------------------------------------------
// LTX synthetic
// ---------------------------------------------------------------------------

#[test]
fn ltx_basic_sections_comments_and_quotes() {
    let text = "\u{FEFF}; header comment
[Section_One] ; trailing comment
Key_A = value_a
key_b = \"spaced value ; not a comment\" ; real comment
// full line comment
list = a, b, c
url = http://example.com/x
dup = first
dup = second
empty =
flag_only

[second]:section_one
Key_A = overridden
own = 1

[third]:second,missing_base
x = y
";
    let doc = LtxDocument::parse(text);
    assert_eq!(doc.len(), 3);
    assert_eq!(doc.section_names().collect::<Vec<_>>(), vec!["section_one", "second", "third"]);

    let s = doc.section("SECTION_ONE").expect("case-insensitive section lookup");
    assert_eq!(s.get("Key_A"), Some("value_a"));
    // Comments stripped, quoted spaces preserved verbatim (quotes kept, as in xr_ini).
    assert_eq!(s.get("key_b"), Some("\"spaced value ; not a comment\""));
    assert_eq!(s.get("list"), Some("a,b,c"));
    // The engine's `//` comment heuristic also cuts "http://": the first
    // `/` followed by `/` starts a comment (same behaviour as xr_ini.cpp).
    assert_eq!(s.get("url"), Some("http:"));
    // Last duplicate wins, order kept at first declaration.
    assert_eq!(s.get("dup"), Some("second"));
    assert_eq!(s.get("empty"), Some(""));
    assert_eq!(s.get("flag_only"), Some(""));
    assert!(s.contains("KEY_A"), "case-insensitive key fallback");

    let second = doc.section("second").unwrap();
    assert_eq!(second.base, vec!["section_one"]);
    // Inherited from base, own key overrides.
    assert_eq!(second.get("Key_A"), Some("overridden"));
    assert_eq!(second.get("list"), Some("a,b,c"));
    assert_eq!(second.get("own"), Some("1"));

    let third = doc.section("third").unwrap();
    assert_eq!(third.get("key_a"), Some("overridden"), "transitive inheritance");
    assert_eq!(third.get("own"), Some("1"));
    assert_eq!(third.get("x"), Some("y"));
    assert!(doc.warnings().iter().any(|w| w.contains("missing_base")));
}

#[test]
fn ltx_multiline_value() {
    let text = "[s]\ndesc = \"line one\nline two\nline three\"\nafter = ok\n[next]\nk = v\n";
    let doc = LtxDocument::parse(text);
    let s = doc.section("s").unwrap();
    assert_eq!(s.get("desc"), Some("\"line one\r\nline two\r\nline three\""));
    assert_eq!(s.get("after"), Some("ok"));
    assert_eq!(doc.get("next", "k"), Some("v"));
}

#[test]
fn ltx_parse_records_includes_without_resolving() {
    let doc = LtxDocument::parse("#include \"a.ltx\"\n#include \"sub/b.ltx\"\n[x]\nk=v\n");
    assert_eq!(doc.includes(), &["a.ltx".to_owned(), "sub/b.ltx".to_owned()]);
    assert_eq!(doc.get("x", "k"), Some("v"));
    assert!(doc.missing_includes().is_empty());
}

#[test]
fn ltx_real_files() {
    let Some(install) = data_install() else {
        eprintln!("skip: {} not present", DATA_INSTALL);
        return;
    };
    let root = AssetRoot::open(&install).unwrap();
    assert!(root.root_path().ends_with("gamedata"));

    // fsgame.ltx lives next to gamedata (read + parse via plain file API).
    // It is a flat `$alias$ = recurse|notif|root|add|...` list without
    // sections; CInifile ignores keys before the first section header, so the
    // section-level document is empty and that is expected. No includes.
    let fsgame_path = install.join("fsgame.ltx");
    let fsgame_text = gwe_assets::decode_text(&fs::read(&fsgame_path).unwrap());
    let fsgame = LtxDocument::parse(&fsgame_text);
    assert!(fsgame.is_empty(), "fsgame.ltx has no [sections]");
    assert!(fsgame.includes().is_empty());
    assert!(fsgame.warnings().is_empty(), "warnings: {:?}", fsgame.warnings());
    assert!(fsgame_text.contains("$game_meshes$"));
    // The same text with a section header parsed normally.
    let with_section = LtxDocument::parse(&format!("[fs]\n{fsgame_text}"));
    assert_eq!(
        with_section.get("fs", "$game_meshes$").map(|v| v.contains("meshes")),
        Some(true)
    );

    // configs/fonts.ltx: includes relative files and uses inheritance.
    let fonts = LtxDocument::load(&root, "configs/fonts.ltx").expect("load fonts.ltx");
    assert!(fonts.len() > 5, "fonts.ltx sections: {}", fonts.len());
    assert_eq!(fonts.get("font_default", "size"), Some("14"));
    assert_eq!(fonts.get("font_default", "name"), Some("Arial"));
    assert_eq!(fonts.get("font_letterica", "name"), Some("Letterica"));
    assert_eq!(
        fonts.get("font_letterica", "shader"),
        Some("hud\\font"),
        "inherited from [font_default]"
    );
    assert_eq!(fonts.get("font_letterica", "size"), Some("14"));
    let inc = fonts.includes();
    assert!(inc.iter().any(|i| i == "gw_load_fonts.ltx"), "includes: {inc:?}");

    // configs/game.ltx: includes many files.
    let game = LtxDocument::load(&root, "configs/game.ltx").expect("load game.ltx");
    assert!(game.len() > 10, "game.ltx sections: {}", game.len());
    assert!(
        game.missing_includes().is_empty(),
        "missing includes: {:?}",
        game.missing_includes()
    );

    // A config with base inheritance from defines.ltx.
    let defines = LtxDocument::load(&root, "configs/defines.ltx").expect("load defines.ltx");
    let booster = defines.section("booster").expect("[booster]");
    assert_eq!(booster.base, vec!["identity_immunities"]);

    // VFS: list_dir, case-insensitive lookup, traversal rejection.
    let cfg = root.list_dir("configs").unwrap();
    assert!(cfg.iter().any(|n| n == "game.ltx"));
    assert!(cfg.iter().any(|n| n == "text/"));
    assert!(root.exists("CONFIGS/GAME.LTX"));
    assert!(matches!(root.resolve("configs/../meshes"), Err(AssetError::InvalidPath(..))));
    assert!(matches!(root.resolve("C:/Windows/x"), Err(AssetError::InvalidPath(..))));
    assert!(matches!(root.read("configs/definitely_missing.ltx"), Err(AssetError::NotFound(_))));
}

#[test]
fn vfs_synthetic_includes_glob_cycle_and_root_variants() {
    let base = temp_dir("vfs");
    let gd = base.join("gamedata");
    fs::create_dir_all(gd.join("configs/sub")).unwrap();
    fs::create_dir_all(gd.join("configs/glob")).unwrap();
    fs::write(gd.join("configs/main.ltx"), "#include \"sub/a.ltx\"\n#include \"glob/*.ltx\"\n#include \"missing.ltx\"\n#include \"cycle_a.ltx\"\n[main]\nk = 1\n").unwrap();
    fs::write(gd.join("configs/sub/a.ltx"), "[included]\nv = from_a\n").unwrap();
    fs::write(gd.join("configs/glob/x.ltx"), "[gx]\nv = x\n").unwrap();
    fs::write(gd.join("configs/glob/y.ltx"), "[gy]\nv = y\n").unwrap();
    fs::write(gd.join("configs/cycle_a.ltx"), "#include \"cycle_b.ltx\"\n[ca]\nv=1\n").unwrap();
    fs::write(gd.join("configs/cycle_b.ltx"), "#include \"cycle_a.ltx\"\n[cb]\nv=1\n").unwrap();

    // Open via the parent (containing gamedata/) and via gamedata directly.
    let root1 = AssetRoot::open(&base).unwrap();
    let root2 = AssetRoot::open(&gd).unwrap();
    assert_eq!(root1.root_path(), root2.root_path());

    for root in [&root1, &root2] {
        let doc = LtxDocument::load(root, "configs/main.ltx").unwrap();
        assert_eq!(doc.get("main", "k"), Some("1"));
        assert_eq!(doc.get("included", "v"), Some("from_a"));
        assert_eq!(doc.get("gx", "v"), Some("x"));
        assert_eq!(doc.get("gy", "v"), Some("y"));
        assert_eq!(doc.get("ca", "v"), Some("1"));
        assert_eq!(doc.get("cb", "v"), Some("1"));
        assert!(doc.missing_includes().iter().any(|m| m.contains("missing.ltx")));
        assert!(doc.warnings().iter().any(|w| w.contains("cycle")));
        assert!(doc.includes().iter().any(|i| i == "glob/*.ltx"));
    }

    // Root that does not exist must fail.
    assert!(matches!(AssetRoot::open(base.join("nope")), Err(AssetError::RootNotFound(_))));
    let _ = fs::remove_dir_all(Path::new(&base));
}
