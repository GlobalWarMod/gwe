//! Tests for the layered `Vfs` (plan 45 §3.4, API-1a).

use std::fs;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use gwe_assets::{
    glob_match, parse_scoped_path, AssetRoot, Layer, LayerId, ScopedPath, Vfs, VfsError,
};

static NEXT: AtomicU64 = AtomicU64::new(1);

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "gwe_vfs_layers_{}_{}_{}",
        tag,
        std::process::id(),
        NEXT.fetch_add(1, Ordering::SeqCst)
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn write(path: &Path, text: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, text).unwrap();
}

/// A base tree with `gamedata/` + root variant, like the real game install.
fn base_tree(tag: &str) -> (PathBuf, PathBuf) {
    let root = temp_dir(tag);
    let gamedata = root.join("gamedata");
    write(&gamedata.join("configs/system.ltx"), "base-system");
    write(&gamedata.join("configs/items/items.ltx"), "base-items");
    write(&gamedata.join("textures/Текстура_Тест.dds"), "cyr-base");
    write(&gamedata.join("scripts/shared.lua"), "base-script");
    (root, gamedata)
}

fn vfs_for(root: &Path) -> Vfs {
    Vfs::from_root(AssetRoot::open(root).unwrap())
}

#[test]
fn base_only_matches_asset_root() {
    let (root, gamedata) = base_tree("base_only");
    let asset_root = AssetRoot::open(&root).unwrap();
    let vfs = Vfs::with_base(asset_root.clone());
    assert_eq!(vfs.generation(), 1);
    assert_eq!(vfs.layer_count(), 1);
    assert_eq!(vfs.base_root().unwrap().root_path().to_path_buf(), gamedata);

    for path in [
        "configs/system.ltx",
        "configs\\system.ltx",
        "/configs/system.ltx",
        "CONFIGS/SYSTEM.LTX",
        "textures/Текстура_Тест.dds",
    ] {
        assert_eq!(vfs.read(path).unwrap(), asset_root.read(path).unwrap());
        assert_eq!(vfs.exists(path), asset_root.exists(path));
    }
    assert_eq!(vfs.read_text("configs/system.ltx").unwrap(), "base-system");

    let mut file = vfs.open("configs/system.ltx").unwrap();
    assert_eq!(file.meta.layer, LayerId::Base);
    assert_eq!(file.len(), "base-system".len() as u64);
    let mut buf = String::new();
    file.read_to_string(&mut buf).unwrap();
    assert_eq!(buf, "base-system");

    assert_eq!(
        vfs.list_dir("configs").unwrap(),
        asset_root.list_dir("configs").unwrap()
    );
    assert_eq!(vfs.list_dir("").unwrap(), asset_root.list_dir("").unwrap());

    for bad in ["../secret", "configs/../../secret", "C:/windows", "a\0b"] {
        assert!(vfs.read(bad).is_err(), "expected error for {bad:?}");
        assert!(vfs.exists(bad) == false);
    }
    assert!(matches!(
        vfs.read("configs/missing.ltx"),
        Err(VfsError::NotFound(_))
    ));
    assert!(vfs.read("configs").is_err(), "directories cannot be read");
}

#[test]
fn cyrillic_case_insensitive_lookup_and_listing() {
    let (root, _gamedata) = base_tree("cyr");
    let vfs = vfs_for(&root);
    // Lower-cased Cyrillic path resolves against the differently-cased file.
    assert_eq!(
        vfs.read("textures/текстура_тест.DDS").unwrap(),
        b"cyr-base"
    );
    let entries = vfs.list_entries("textures").unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].name, "Текстура_Тест.dds");
    assert_eq!(entries[0].path, "textures/Текстура_Тест.dds");
}

#[test]
fn generation_bumps_and_clone_shares_state() {
    let (root, _) = base_tree("gen");
    let vfs = vfs_for(&root);
    let clone = vfs.clone();
    assert_eq!(vfs.generation(), 1);
    let addon_dir = temp_dir("gen_addon");
    write(&addon_dir.join("configs/system.ltx"), "addon-system");
    let g = vfs.mount(Layer::addon("a", &addon_dir, 1)).unwrap();
    assert_eq!(g, 2);
    assert_eq!(clone.generation(), 2);
    assert_eq!(clone.read_text("configs/system.ltx").unwrap(), "addon-system");
    // Remount (hot reload) replaces the layer and bumps the generation.
    write(&addon_dir.join("configs/system.ltx"), "addon-system-v2");
    assert_eq!(vfs.mount(Layer::addon("a", &addon_dir, 1)).unwrap(), 3);
    assert_eq!(clone.read_text("configs/system.ltx").unwrap(), "addon-system-v2");
    assert_eq!(vfs.unmount_addon("a").unwrap(), 1);
    assert_eq!(vfs.generation(), 4);
    assert_eq!(vfs.read_text("configs/system.ltx").unwrap(), "base-system");
    // Unmounting nothing does not bump.
    assert_eq!(vfs.unmount_addon("a").unwrap(), 0);
    assert_eq!(vfs.generation(), 4);
    let before = vfs.generation();
    vfs.set_data_root(Some(temp_dir("gen_data")));
    assert_eq!(vfs.generation(), before + 1);
    assert!(matches!(
        vfs.unmount(&LayerId::Base),
        Err(VfsError::Layer { action: "unmount", .. })
    ));
}

#[test]
fn winner_by_rank_order_and_unmount_restores() {
    let (root, _) = base_tree("winner");
    let vfs = vfs_for(&root);
    let a = temp_dir("winner_a");
    let b = temp_dir("winner_b");
    write(&a.join("configs/system.ltx"), "a-system");
    write(&a.join("configs/only_a.ltx"), "only-a");
    write(&b.join("configs/system.ltx"), "b-system");
    write(&b.join("configs/only_b.ltx"), "only-b");

    // Lower rank first (ascending mount); higher rank wins regardless of mount order.
    vfs.mount(Layer::addon("a", &a, 1)).unwrap();
    vfs.mount(Layer::addon("b", &b, 5)).unwrap();
    let meta = vfs.stat("configs/system.ltx").unwrap();
    assert_eq!(meta.layer, LayerId::Addon("b".into()));
    assert_eq!(meta.rank, 5);
    assert_eq!(meta.order_in_addon, 0);
    assert_eq!(vfs.read_text("configs/system.ltx").unwrap(), "b-system");
    assert_eq!(vfs.read_text("configs\\system.ltx").unwrap(), "b-system");

    // A second content layer of the same addon with a greater order wins.
    let b_hd = temp_dir("winner_b_hd");
    write(&b_hd.join("configs/system.ltx"), "b-hd-system");
    vfs.mount(Layer::addon("b", &b_hd, 5).with_order_in_addon(2))
        .unwrap();
    assert_eq!(vfs.read_text("configs/system.ltx").unwrap(), "b-hd-system");
    assert_eq!(
        vfs.stat("configs/system.ltx").unwrap().order_in_addon,
        2
    );
    assert_eq!(vfs.unmount_addon("b").unwrap(), 2);
    assert_eq!(vfs.read_text("configs/system.ltx").unwrap(), "a-system");

    // Listing merges directories and reports per-entry winners.
    vfs.mount(Layer::addon("b", &b, 5)).unwrap();
    let entries = vfs.list_entries("configs").unwrap();
    let names: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
    assert_eq!(names, vec!["items", "only_a.ltx", "only_b.ltx", "system.ltx"]);
    let system = entries.iter().find(|e| e.name == "system.ltx").unwrap();
    assert_eq!(system.layer, LayerId::Addon("b".into()));
    assert_eq!(system.size, "b-system".len() as u64);
    let only_a = entries.iter().find(|e| e.name == "only_a.ltx").unwrap();
    assert_eq!(only_a.layer, LayerId::Addon("a".into()));

    // Providers lists every layer from lowest to highest precedence.
    let providers = vfs.providers("configs/system.ltx").unwrap();
    let layers: Vec<LayerId> = providers.iter().map(|m| m.layer.clone()).collect();
    assert_eq!(
        layers,
        vec![
            LayerId::Base,
            LayerId::Addon("a".into()),
            LayerId::Addon("b".into())
        ]
    );
    let listed = vfs.list_files("configs").unwrap();
    let paths: Vec<&str> = listed.iter().map(|e| e.path.as_str()).collect();
    assert_eq!(
        paths,
        vec![
            "configs/items/items.ltx",
            "configs/only_a.ltx",
            "configs/only_b.ltx",
            "configs/system.ltx"
        ]
    );
}

#[test]
fn private_masks_hidden_globally_visible_via_scope_and_alias() {
    let (root, _) = base_tree("private");
    let vfs = vfs_for(&root);
    let addon = temp_dir("private_addon");
    write(&addon.join("configs/system.ltx"), "addon-system");
    write(&addon.join("textures/addon/secret_1.dds"), "secret-1");
    write(&addon.join("textures/addon/public.dds"), "public");
    vfs.mount(
        Layer::addon("secret_mod", &addon, 3)
            .with_private(["textures/addon/secret_*.dds"]),
    )
    .unwrap();

    // Hidden from the global namespace.
    assert!(!vfs.exists("textures/addon/secret_1.dds"));
    assert!(matches!(
        vfs.read("textures/addon/secret_1.dds"),
        Err(VfsError::NotFound(_))
    ));
    let listed = vfs.list_dir("textures/addon").unwrap();
    assert_eq!(listed, vec!["public.dds"]);
    // The public sibling is visible.
    assert_eq!(vfs.read_text("textures/addon/public.dds").unwrap(), "public");
    // providers still exposes the hidden provider with private = true.
    let providers = vfs.providers("textures/addon/secret_1.dds").unwrap();
    assert_eq!(providers.len(), 1);
    assert!(providers[0].private);

    // Visible through the addon scoped root and the @<id> alias.
    assert_eq!(
        vfs.read_text("$addon$/secret_mod/textures/addon/secret_1.dds")
            .unwrap(),
        "secret-1"
    );
    assert_eq!(
        vfs.read_text("@secret_mod/textures/addon/secret_1.dds")
            .unwrap(),
        "secret-1"
    );
    let scoped = vfs.list_entries("$addon$/secret_mod/textures/addon").unwrap();
    let names: Vec<&str> = scoped.iter().map(|e| e.name.as_str()).collect();
    assert_eq!(names, vec!["public.dds", "secret_1.dds"]);
    assert!(vfs.stat("$addon$/secret_mod/textures/addon/secret_1.dds").unwrap().private);
    // The alias does not leak other addons' layers.
    assert!(vfs.stat("$addon$/secret_mod/configs/system.ltx").is_some());
    assert!(matches!(
        vfs.read("$addon$/unknown_mod/configs/system.ltx"),
        Err(VfsError::NotFound(_))
    ));
}

#[test]
fn exclude_masks_remove_files_and_inherit_scope() {
    let (root, _) = base_tree("exclude");
    let vfs = vfs_for(&root);
    let addon = temp_dir("exclude_addon");
    write(&addon.join("configs/system.ltx"), "addon-system");
    write(&addon.join("configs/level/keep.ltx"), "keep");
    write(&addon.join("configs/level/drop.ltx"), "drop");
    vfs.mount(
        Layer::addon("ex", &addon, 2).with_exclude(["configs/level/**"]),
    )
    .unwrap();
    assert_eq!(vfs.read_text("configs/system.ltx").unwrap(), "addon-system");
    assert!(!vfs.exists("configs/level/keep.ltx"));
    assert_eq!(vfs.list_dir("configs/level").unwrap(), Vec::<String>::new());
    assert!(vfs.exists("configs/level"));
    // Excluded files are not visible even through the addon scope.
    assert!(matches!(
        vfs.read("$addon$/ex/configs/level/keep.ltx"),
        Err(VfsError::NotFound(_))
    ));
}

#[test]
fn scoped_paths_and_traversal_are_rejected() {
    assert_eq!(
        parse_scoped_path("$addon$/content_a/configs/x.ltx").unwrap(),
        ScopedPath::Addon {
            id: "content_a".into(),
            path: "configs/x.ltx".into()
        }
    );
    assert_eq!(
        parse_scoped_path("$addon_data$/content_a/state.bin").unwrap(),
        ScopedPath::AddonData {
            id: "content_a".into(),
            path: "state.bin".into()
        }
    );
    assert_eq!(
        parse_scoped_path("$profile$/user.ltx").unwrap(),
        ScopedPath::Profile {
            path: "user.ltx".into()
        }
    );
    for bad in [
        "$addon$",
        "$addon$/../escape",
        "$addon$/content_a/../../escape",
        "$addon_data$",
        "$addon_data$/../x",
        "$addon_data$/content_a/../other",
        "$profile$/../secret",
        "C:/Windows/win.ini",
        "a\\..\\..\\b",
        "a\0b",
    ] {
        assert!(parse_scoped_path(bad).is_err(), "expected error for {bad:?}");
    }

    let (root, _) = base_tree("scoped");
    let vfs = vfs_for(&root);
    let a = temp_dir("scoped_a");
    write(&a.join("configs/system.ltx"), "scoped-a");
    vfs.mount(Layer::addon("scope_a", &a, 2)).unwrap();
    assert_eq!(
        vfs.read_text("$addon$/scope_a/configs/system.ltx").unwrap(),
        "scoped-a"
    );
    assert!(matches!(
        vfs.read("$addon_data$/scope_a/state.bin"),
        Err(VfsError::NoDataRoot)
    ));
    assert!(matches!(
        vfs.resolve_data_path("scope_a", "x").unwrap_err(),
        VfsError::NoDataRoot
    ));
}

#[test]
fn addon_data_and_profile_roots_resolve_in_data_root() {
    let (root, _) = base_tree("data");
    let data_root = temp_dir("data_appdata");
    write(&data_root.join("addons/content_a/state.txt"), "saved-state");
    write(&data_root.join("addons/content_b/state.txt"), "other-state");
    write(&data_root.join("user.ltx"), "profile-user");
    let vfs = vfs_for(&root).with_data_root(&data_root);

    assert_eq!(
        vfs.read_text("$addon_data$/content_a/state.txt").unwrap(),
        "saved-state"
    );
    assert_eq!(vfs.read_text("$profile$/user.ltx").unwrap(), "profile-user");
    let meta = vfs.stat("$addon_data$/content_a/state.txt").unwrap();
    assert_eq!(meta.layer, LayerId::Custom("$addon_data$".into()));
    assert!(meta.writable);
    assert_eq!(meta.rank, u32::MAX);
    assert_eq!(meta.physical_path, data_root.join("addons/content_a/state.txt"));

    let list = vfs.list_dir("$addon_data$/content_a").unwrap();
    assert_eq!(list, vec!["state.txt"]);
    assert_eq!(vfs.list_dir("$profile$").unwrap(), vec!["addons/", "user.ltx"]);

    let resolved = vfs.resolve_data_path("content_a", "nested/state.txt").unwrap();
    assert_eq!(resolved, data_root.join("addons/content_a/nested/state.txt"));
    assert_eq!(
        vfs.resolve_profile_path("user.ltx").unwrap(),
        data_root.join("user.ltx")
    );
    assert!(vfs.resolve_data_path("content_a", "../escape").is_err());
    assert!(vfs.resolve_data_path("../bad", "x").is_err());
    // Other addons' data dirs are not reachable through another id scope.
    assert!(matches!(
        vfs.read("$addon_data$/unknown/state.txt"),
        Err(VfsError::NotFound(_))
    ));
    assert_eq!(
        vfs.read_text("$addon_data$/content_b/state.txt").unwrap(),
        "other-state"
    );
}

#[test]
fn mount_validation_errors() {
    let (root, _) = base_tree("mount_err");
    let vfs = vfs_for(&root);
    let missing = temp_dir("mount_missing").join("nope");
    assert!(matches!(
        vfs.mount(Layer::addon("a", missing, 1)),
        Err(VfsError::Layer { action: "mount", .. })
    ));
    let dir = temp_dir("mount_err_dir");
    assert!(matches!(
        vfs.mount(Layer::addon("a", &dir, 1).with_prefix("../escape")),
        Err(VfsError::InvalidPath(..))
    ));
    assert!(matches!(
        vfs.mount(Layer::addon("a", &dir, 1).with_alias(Some("bad/alias"))),
        Err(VfsError::Layer { action: "mount", .. })
    ));
    assert_eq!(vfs.generation(), 1);
}

#[test]
fn virtual_prefix_layer_and_case_insensitive_dirs() {
    let (root, _) = base_tree("prefix");
    let vfs = vfs_for(&root);
    let addon = temp_dir("prefix_addon");
    write(&addon.join("system.ltx"), "prefixed");
    vfs.mount(Layer::addon("p", &addon, 1).with_prefix("configs/extra"))
        .unwrap();
    assert_eq!(vfs.read_text("configs/extra/system.ltx").unwrap(), "prefixed");
    assert_eq!(vfs.read_text("CONFIGS/EXTRA/SYSTEM.LTX").unwrap(), "prefixed");
    let entries = vfs.list_entries("configs").unwrap();
    assert!(entries.iter().any(|e| e.name == "extra" && e.is_dir));
}

#[test]
fn glob_match_rules() {
    assert!(glob_match("textures/addon/secret_*.dds", "textures/addon/secret_1.dds"));
    assert!(glob_match("textures\\addon\\secret_*.dds", "Textures/Addon/SECRET_A.DDS"));
    assert!(!glob_match("textures/addon/secret_*.dds", "textures/addon/public.dds"));
    assert!(glob_match("**/*.dds", "a.dds"));
    assert!(glob_match("**/*.dds", "x/y/z.dds"));
    assert!(glob_match("configs/**", "configs/a/b.ltx"));
    assert!(glob_match("configs/level", "CONFIGS/LEVEL"));
    assert!(glob_match("configs/?.ltx", "configs/a.ltx"));
    assert!(!glob_match("configs/?.ltx", "configs/ab.ltx"));
    assert!(!glob_match("configs/*.ltx", "configs/a/b.ltx"));
}

#[test]
fn vfs_is_send_sync_and_concurrent_reads_work() {
    fn assert_send_sync<T: Send + Sync + Clone>() {}
    assert_send_sync::<Vfs>();
    let (root, _) = base_tree("threads");
    let vfs = vfs_for(&root);
    let addon = temp_dir("threads_addon");
    write(&addon.join("configs/system.ltx"), "threaded");
    vfs.mount(Layer::addon("t", &addon, 1)).unwrap();
    let handles: Vec<_> = (0..4)
        .map(|_| {
            let vfs = vfs.clone();
            std::thread::spawn(move || {
                for _ in 0..20 {
                    assert_eq!(vfs.read_text("configs/system.ltx").unwrap(), "threaded");
                }
            })
        })
        .collect();
    for handle in handles {
        handle.join().unwrap();
    }
}

#[test]
fn negative_cache_is_invalidated_by_a_new_package() {
    let (root, _) = base_tree("negcache");
    let vfs = vfs_for(&root);
    let miss = "configs/late_pack.ltx";
    assert!(vfs.cache_stats().negative_entries == 0);
    assert!(vfs.stat(miss).is_none());
    let cold = vfs.cache_stats();
    assert_eq!(cold.generation, vfs.generation());
    assert_eq!(cold.negative_entries, 1);
    assert_eq!(cold.negative_hits, 0);
    // Repeated misses of the same path are answered from the negative cache.
    for _ in 0..5 {
        assert!(!vfs.exists(miss));
    }
    let warm = vfs.cache_stats();
    assert_eq!(warm.negative_hits, 5);
    assert_eq!(warm.negative_entries, 1);
    assert_eq!(warm.generation, cold.generation);

    // Installing a package bumps the generation: the cached miss is dropped
    // and the newly installed file is visible immediately.
    let pack = temp_dir("negcache_pack");
    write(&pack.join("configs/late_pack.ltx"), "late-pack");
    let generation = vfs.mount(Layer::addon("late_pack", &pack, 3)).unwrap();
    assert_eq!(generation, cold.generation + 1);
    assert_eq!(vfs.read_text(miss).unwrap(), "late-pack");
    let after_mount = vfs.cache_stats();
    assert_eq!(after_mount.generation, generation);
    assert_eq!(after_mount.negative_entries, 0);
    // Cache counters are cumulative, generation resets are not counted as hits.
    assert_eq!(after_mount.negative_hits, warm.negative_hits);

    // `providers` keeps enumerating every layer (it is not answered from the
    // negative cache) and stays ordered from lowest to highest precedence.
    let providers = vfs.providers(miss).unwrap();
    assert_eq!(providers.len(), 1);
    assert_eq!(providers[0].layer, LayerId::Addon("late_pack".into()));
    assert!(vfs.providers("configs/never_exists.ltx").unwrap().is_empty());

    // Unmounting bumps the generation again: the path disappears and can be
    // cached negative again.
    assert_eq!(vfs.unmount_addon("late_pack").unwrap(), 1);
    assert!(vfs.stat(miss).is_none());
    assert!(vfs.stat(miss).is_none());
    let after_unmount = vfs.cache_stats();
    assert_eq!(after_unmount.generation, generation + 1);
    assert_eq!(after_unmount.negative_entries, 1);
    assert_eq!(after_unmount.negative_hits, warm.negative_hits + 1);
}

#[test]
fn negative_cache_does_not_hide_present_files() {
    let (root, _) = base_tree("negcache_present");
    let vfs = vfs_for(&root);
    let addon = temp_dir("negcache_present_addon");
    write(&addon.join("configs/system.ltx"), "addon-system");
    vfs.mount(Layer::addon("present", &addon, 1)).unwrap();
    assert_eq!(vfs.read_text("configs/system.ltx").unwrap(), "addon-system");
    assert_eq!(vfs.read_text("configs/system.ltx").unwrap(), "addon-system");
    let stats = vfs.cache_stats();
    assert_eq!(stats.negative_hits, 0);
    assert_eq!(stats.negative_entries, 0);
    // Directory listings are reused across lookups of the same directory.
    assert_eq!(
        vfs.read("textures/текстура_тест.DDS").unwrap(),
        b"cyr-base"
    );
    assert_eq!(
        vfs.read("TEXTURES/ТЕКСТУРА_ТЕСТ.DDS").unwrap(),
        b"cyr-base"
    );
    assert!(vfs.cache_stats().dir_hits >= 1);
}

