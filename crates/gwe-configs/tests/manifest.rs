//! Integration tests for the versioned game definitions manifest (plan 95 N3).

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

use gwe_assets::AssetRoot;
use gwe_configs::manifest::{
    document_hash, providers_from_vfs, GameManifest, ManifestCache, ProviderEntry,
    RequiredSection, SectionMigration,
};
use gwe_configs::ConfigDb;

static NEXT_ID: AtomicUsize = AtomicUsize::new(0);

/// Temporary game root removed on drop.
struct TempRoot {
    root: PathBuf,
}

impl TempRoot {
    fn new(tag: &str) -> Self {
        let id = NEXT_ID.fetch_add(1, Ordering::SeqCst);
        let root = std::env::temp_dir().join(format!(
            "gwe-configs-manifest-{}-{}-{}",
            std::process::id(),
            tag,
            id
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("gamedata/configs")).unwrap();
        Self { root }
    }

    fn write(&self, rel: &str, content: &str) {
        let path = self.root.join("gamedata").join(rel);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, content).unwrap();
    }

    fn gamedata(&self) -> PathBuf {
        self.root.join("gamedata")
    }

    fn manifest(&self) -> GameManifest {
        GameManifest::load(&self.root).expect("manifest")
    }
}

impl Drop for TempRoot {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

/// Root with `system.ltx` including `weapons/*.ltx` and one weapon-like
/// section whose `class` is exactly the review 95 N3 reproduction case.
fn weapons_root(tag: &str) -> TempRoot {
    let root = TempRoot::new(tag);
    root.write(
        "configs/system.ltx",
        "#include \"weapons\\*.ltx\"\n#include \"misc/items.ltx\"\n[system]\nversion = 1\n",
    );
    root.write(
        "configs/weapons/alt.ltx",
        "[unlisted]\nclass = WP_SCOPE\n",
    );
    root.write(
        "configs/misc/items.ltx",
        "[food]\nclass = II_FOOD\n",
    );
    root
}

#[test]
fn editing_alt_ltx_changes_the_manifest_and_comments_or_translations_do_not() {
    let root = weapons_root("alt");
    let base = root.manifest();
    let gamedata = root.gamedata();
    let from_gamedata = GameManifest::load(&gamedata).expect("manifest from gamedata root");
    assert_eq!(
        base, from_gamedata,
        "installation root and its gamedata directory must resolve to the same manifest"
    );

    // The section resolves with its class and input-file provenance.
    let unlisted = base.section("unlisted").expect("unlisted section");
    assert_eq!(unlisted.class.as_deref(), Some("WP_SCOPE"));
    assert_eq!(unlisted.source, "weapons/alt.ltx");
    assert!(base.hash_line().starts_with("v1 "), "{}", base.hash_line());
    assert!(
        base.summary_line().contains("manifest v1"),
        "{}",
        base.summary_line()
    );

    // Comment-only and whitespace-only edits: same effective definitions.
    root.write(
        "configs/weapons/alt.ltx",
        "; the scope class\n// another comment\n[unlisted]\nclass =   \"WP_SCOPE\"   ; inline note\n",
    );
    let commented = root.manifest();
    assert!(
        base.same_definitions(&commented),
        "comment/whitespace edits must not change the definitions ({} vs {})",
        base.hash_line(),
        commented.hash_line()
    );
    assert_eq!(base.diff(&commented).report_lines(8), Vec::<String>::new());

    // Localization files (`configs/text/**`) are not effective definitions.
    root.write("configs/text/rus/st_items.xml", "<string id=\"st_x\">Старое</string>");
    let before_text = root.manifest();
    root.write("configs/text/rus/st_items.xml", "<string id=\"st_x\">Новое</string>");
    let after_text = root.manifest();
    assert_eq!(before_text, after_text);
    assert_eq!(
        base.hash_line(),
        after_text.hash_line(),
        "a translation edit must not change the manifest hash"
    );

    // The review reproduction: only `configs/weapons/alt.ltx` changes the class
    // (`WP_SCOPE` -> `II_FOOD`), which must change the manifest and its diff.
    root.write(
        "configs/weapons/alt.ltx",
        "[unlisted]\nclass = II_FOOD\n",
    );
    let changed = root.manifest();
    assert_ne!(changed.hash, base.hash);
    assert!(!base.same_definitions(&changed));
    assert_eq!(
        changed.section("unlisted").and_then(|d| d.class.as_deref()),
        Some("II_FOOD")
    );
    let diff = base.diff(&changed);
    assert!(!diff.is_empty());
    assert!(diff.added.is_empty() && diff.removed.is_empty());
    assert_eq!(diff.changed.len(), 1);
    assert_eq!(diff.changed[0].section, "unlisted");
    assert_eq!(diff.changed[0].changed_keys, vec!["class".to_owned()]);
    let lines = diff.report_lines(8);
    assert_eq!(lines.len(), 1);
    assert!(lines[0].contains("changed section 'unlisted'"), "{lines:?}");
    assert!(lines[0].contains("~class"), "{lines:?}");
    assert!(diff.summary_line().contains("1 changed sections"), "{}", diff.summary_line());
}

#[test]
fn manifest_versions_providers_and_diagnostics_are_tracked_separately() {
    let root = weapons_root("providers");
    let base = root.manifest();

    // Providers (base tree + addon layers) and their override priority are part
    // of the manifest hash.
    let db = ConfigDb::load(&root.gamedata());
    let with_addon = GameManifest::build_with_providers(
        &db,
        vec![ProviderEntry::base(), ProviderEntry::new("addon:foo", 10, 0)],
    );
    assert_ne!(with_addon.hash, base.hash);
    assert_eq!(with_addon.section_count(), base.section_count());
    let again = GameManifest::build_with_providers(
        &db,
        vec![ProviderEntry::base(), ProviderEntry::new("addon:foo", 10, 0)],
    );
    assert_eq!(with_addon, again);
    let diff = base.diff(&with_addon);
    assert!(diff.providers_changed, "{}", diff.summary_line());
    assert!(diff.report_lines(8).iter().any(|l| l.contains("providers")));

    // The layered Vfs reports the providers in override order.
    let addon_dir = root.root.join("addons/foo");
    fs::create_dir_all(addon_dir.join("configs")).unwrap();
    let vfs = gwe_assets::Vfs::from_root(AssetRoot::open(&root.gamedata()).unwrap());
    vfs.mount_addon("foo", &addon_dir, 10, 0).unwrap();
    let providers = providers_from_vfs(&vfs);
    assert_eq!(providers.len(), 2);
    assert_eq!(providers[0].id, "base");
    assert_eq!(providers[1].id, "addon:foo");
    assert_eq!(providers[1].rank, 10);
    assert_eq!(providers[1].rule, "last-wins");
    let with_vfs_providers = GameManifest::build_with_providers(&db, providers.clone());
    assert_eq!(with_vfs_providers.providers, providers);
    vfs.mount_addon("foo", &addon_dir, 20, 0).unwrap();
    let providers_rank20 = providers_from_vfs(&vfs);
    let with_rank20 = GameManifest::build_with_providers(&db, providers_rank20);
    assert_ne!(
        with_rank20.hash, with_vfs_providers.hash,
        "an override priority change must change the manifest hash"
    );

    // Input-file diagnostics are reported but never change the definitions.
    root.write(
        "configs/system.ltx",
        "#include \"nope.ltx\"\n#include \"weapons\\*.ltx\"\n#include \"misc/items.ltx\"\n[system]\nversion = 1\n",
    );
    let with_error = root.manifest();
    assert_eq!(
        with_error.hash, base.hash,
        "an unreadable include must not change the effective definitions"
    );
    assert_eq!(with_error, base);
    assert!(with_error.diagnostics.error_count >= 1);
    assert!(
        with_error
            .diagnostics
            .errors
            .iter()
            .any(|e| e.contains("nope.ltx")),
        "{:?}",
        with_error.diagnostics.errors
    );
    assert!(
        with_error.report_lines().iter().any(|l| l.starts_with("errors:")),
        "{:?}",
        with_error.report_lines()
    );
}

#[test]
fn unknown_required_section_is_refused_with_a_difference_list() {
    let root = weapons_root("required");
    let baseline = root.manifest();
    let required = [RequiredSection::new("unlisted", Some("WP_SCOPE")).with_owner("weapons")];
    baseline
        .require_sections(&baseline, &required)
        .expect("an unchanged manifest satisfies its own requirements");

    // A wrong class is refused with both values.
    let err = baseline
        .require_sections(
            &baseline,
            &[RequiredSection::new("unlisted", Some("II_FOOD")).with_owner("weapons")],
        )
        .unwrap_err();
    assert!(err.contains("game definitions manifest refused"), "{err}");
    assert!(err.contains("has class 'WP_SCOPE', required 'II_FOOD'"), "{err}");

    // A section renamed on disk: the refusal names the missing section, the
    // rename candidate and the differences vs the baseline.
    root.write(
        "configs/weapons/alt.ltx",
        "[unlisted_v2]\nclass = WP_SCOPE\n",
    );
    let renamed = root.manifest();
    let err = renamed
        .require_sections(&baseline, &[RequiredSection::new("unlisted", Some("WP_SCOPE"))])
        .unwrap_err();
    assert!(err.contains("unknown required section 'unlisted'"), "{err}");
    assert!(err.contains("renamed? candidate(s) 'unlisted_v2'"), "{err}");
    assert!(err.contains("differences vs baseline"), "{err}");
    assert!(err.contains("removed section 'unlisted'"), "{err}");
    assert!(err.contains("added section 'unlisted_v2'"), "{err}");

    // A section that never existed is refused as well, with the difference list.
    let err = baseline
        .require_sections(&baseline, &[RequiredSection::new("never_existed", None)])
        .unwrap_err();
    assert!(err.contains("unknown required section 'never_existed'"), "{err}");
    assert!(err.contains("diff"), "the refusal names the diff state: {err}");
}

#[test]
fn renamed_section_migrates_explicitly_with_class_and_owner_checks() {
    let root = weapons_root("migration");
    let baseline = root.manifest();

    // Wrong type: the actual class is named, the manifest is unchanged.
    let mut manifest = baseline.clone();
    let err = manifest
        .migrate_section(&SectionMigration::new("unlisted", "unlisted_v2", "II_FOOD", "weapons"))
        .unwrap_err();
    assert!(err.contains("has class 'WP_SCOPE', expected 'II_FOOD'"), "{err}");
    assert_eq!(manifest, baseline, "a failed migration must not change the manifest");

    // Wrong owner: the actual source file is named.
    let err = manifest
        .migrate_section(&SectionMigration::new("unlisted", "unlisted_v2", "WP_SCOPE", "misc"))
        .unwrap_err();
    assert!(err.contains("provided by 'weapons/alt.ltx'"), "{err}");
    assert!(err.contains("expected owner 'misc'"), "{err}");
    assert_eq!(manifest, baseline);

    // Missing source section.
    let err = manifest
        .migrate_section(&SectionMigration::new("ghost", "ghost_v2", "WP_SCOPE", "weapons"))
        .unwrap_err();
    assert!(err.contains("old section 'ghost' does not exist"), "{err}");

    // Existing target section.
    let err = manifest
        .migrate_section(&SectionMigration::new("unlisted", "food", "WP_SCOPE", "weapons"))
        .unwrap_err();
    assert!(err.contains("target section 'food' already exists"), "{err}");

    // A valid migration (class and owner checks pass) renames the section and
    // changes the manifest hash.
    let migration = SectionMigration::new("unlisted", "unlisted_v2", "WP_SCOPE", "weapons/alt.ltx");
    manifest.migrate_section(&migration).expect("valid migration");
    assert!(manifest.section("unlisted").is_none());
    assert_eq!(
        manifest.section("unlisted_v2").and_then(|d| d.class.as_deref()),
        Some("WP_SCOPE")
    );
    assert_ne!(manifest.hash, baseline.hash);
    assert_eq!(manifest.migrations, vec![migration.clone()]);
    // Idempotent: applying the same migration again is a no-op.
    let hash = manifest.hash;
    manifest.migrate_section(&migration).expect("repeat is a no-op");
    assert_eq!(manifest.hash, hash);
    // The migrated section satisfies a requirement on the new name.
    manifest
        .require_sections(&baseline, &[RequiredSection::new("unlisted_v2", Some("WP_SCOPE"))])
        .expect("migrated section satisfies the requirement");

    // A migration list is atomic: a failing entry leaves the manifest unchanged.
    let before = manifest.clone();
    let err = manifest
        .migrate_sections(&[
            SectionMigration::new("unlisted_v2", "unlisted_v3", "WP_SCOPE", "weapons"),
            SectionMigration::new("food", "food_v2", "WRONG_CLASS", "misc"),
        ])
        .unwrap_err();
    assert!(err.contains("expected 'WRONG_CLASS'"), "{err}");
    assert_eq!(manifest, before);
}

#[test]
fn document_hash_ignores_comments_and_whitespace() {
    let plain = document_hash("[level]\nname = testlvl\nmusic = 1\n");
    let commented = document_hash(
        "; the level\n[level]\nname =   \"testlvl\"   // inline\n\nmusic = 1\n",
    );
    assert_eq!(plain, commented);
    // In-file inheritance is resolved before hashing.
    let inherited = document_hash("[base]\nclass = A\n[child]:base\nx = 1\n");
    let expanded = document_hash("[base]\nclass = A\n[child]\nclass = A\nx = 1\n");
    assert_eq!(inherited, expanded);
    assert_ne!(plain, document_hash("[level]\nname = other\nmusic = 1\n"));
}

#[test]
fn manifest_cache_reuses_one_result_and_invalidates_on_content_change() {
    let root = weapons_root("cache");
    let cache = ManifestCache::new();
    assert!(cache.get().is_none());
    let first = cache.get_or_load(&root.root).expect("cached manifest");
    let second = cache.get_or_load(&root.root).expect("cached again");
    assert!(std::sync::Arc::ptr_eq(&first, &second));
    // Content changed: the cache keeps the old result until invalidated.
    root.write("configs/weapons/alt.ltx", "[unlisted]\nclass = II_FOOD\n");
    let still_cached = cache.get_or_load(&root.root).expect("cached");
    assert_eq!(still_cached.hash, first.hash);
    assert!(cache.get().is_some());
    cache.invalidate();
    assert!(cache.get().is_none());
    let fresh = cache.get_or_load(&root.root).expect("reloaded");
    assert_ne!(fresh.hash, first.hash);
    let _: &Path = &root.root;
}

#[test]
fn zone_policy_is_part_of_session_identity_without_system_include() {
    let root = TempRoot::new("zone-policy");
    root.write("configs/system.ltx", "[base]\nkey = 1\n");
    let base = root.manifest();
    let data = include_str!("../../../plans/zone-tactics/zone_tactics.ltx");
    root.write(gwe_configs::zone_tactics::PATH, data);
    let off = root.manifest();
    assert_ne!(base.hash, off.hash);
    root.write(gwe_configs::zone_tactics::PATH, &data.replacen("enabled = false", "enabled = true", 1));
    let active = root.manifest();
    assert_ne!(off.hash, active.hash);
}

#[test]
fn campaign_duties_and_bindings_change_session_identity() {
    let root = TempRoot::new("resident-roles");
    root.write("configs/system.ltx", "[base]\nkey = 1\n");
    let plain = root.manifest();
    root.write("configs/pda_story_npcs.csv", "story_id,home_level,slot,generation\nguide,factory,1,1");
    let bound = root.manifest();
    assert_ne!(plain.hash, bound.hash);
    let path = "configs/gwe/residents/factory.csv";
    root.write(path, "story_id,patrol\nguide,-");
    let idle = root.manifest();
    assert_ne!(bound.hash, idle.hash);
    root.write(path, "story_id,patrol\nguide,patrol_A");
    assert_ne!(idle.hash, root.manifest().hash);
}
