//! API-1a: package layout validation and `import-xray` converter.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use gwe_addon::{
    codes, collect_content_files, content_hash_dir, find_case_duplicates, import_xray,
    parse_manifest, sha256_hex, validate_package, Diagnostic, ImportError, ImportFileKind,
    ImportOptions, ValidateOptions,
};

static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

fn fixture(rel: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/api1")
        .join(rel)
}

fn temp_dir(tag: &str) -> PathBuf {
    let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "gwe_api1_{}_{}_{}",
        tag,
        std::process::id(),
        seq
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

fn has_code(items: &[Diagnostic], code: &str) -> bool {
    items.iter().any(|d| d.code == code)
}

fn minimal_manifest(body: &str) -> String {
    format!(
        "schema = 1\n\n[addon]\nid = \"pkg_test\"\nname = \"Pkg Test\"\nversion = \"1.0.0\"\nkind = \"content\"\nengine = \">=0.1\"\n{body}"
    )
}

#[test]
fn fixture_packages_validate_cleanly() {
    for rel in [
        "addons/content_a",
        "addons/content_b",
        "addons/patch_balance",
        "addons/patch_balance_b",
        "addons/lib_base",
        "addons/lib_consumer",
    ] {
        let validation = validate_package(&fixture(rel), &ValidateOptions::default());
        assert!(
            validation.is_valid(),
            "{rel}: {:?}",
            validation.diagnostics
        );
        assert_eq!(validation.error_count(), 0, "{rel}");
        assert_eq!(validation.warning_count(), 0, "{rel}: {:?}", validation.diagnostics);
        let manifest = validation.manifest.as_ref().unwrap();
        assert!(!manifest.addon.id.as_str().is_empty(), "{rel}");
        assert!(validation.content_hash.as_ref().unwrap().len() == 64);
    }
}

#[test]
fn package_validation_reports_missing_manifest_and_legacy_dirs() {
    let missing_dir = validate_package(&fixture("nope"), &ValidateOptions::default());
    assert!(!missing_dir.is_valid());
    assert!(has_code(&missing_dir.diagnostics, codes::PACKAGE_DIR));

    let empty = temp_dir("pkg_empty");
    let empty_result = validate_package(&empty, &ValidateOptions::default());
    assert!(!empty_result.is_valid());
    assert!(has_code(&empty_result.diagnostics, codes::MANIFEST_MISSING));
    let _ = fs::remove_dir_all(&empty);

    let pkg = temp_dir("pkg_notices");
    write(&pkg.join("addon.toml"), &minimal_manifest(""));
    fs::create_dir_all(pkg.join("gamedata")).unwrap();
    fs::create_dir_all(pkg.join("wasm")).unwrap();
    let validation = validate_package(&pkg, &ValidateOptions::default());
    assert!(validation.is_valid(), "{:?}", validation.diagnostics);
    assert!(has_code(&validation.diagnostics, codes::LEGACY_LAYOUT));
    assert!(has_code(&validation.diagnostics, codes::WASM_EXCLUDED));
    assert!(has_code(&validation.diagnostics, codes::CONTENT_MISSING));
    let _ = fs::remove_dir_all(&pkg);
}

#[test]
fn package_validation_checks_integrity_hash() {
    let pkg = temp_dir("pkg_integrity");
    write(&pkg.join("content/data.txt"), "hello");
    let wrong = "a".repeat(64);
    write(
        &pkg.join("addon.toml"),
        &minimal_manifest(&format!(
            "\n[integrity]\nalgorithm = \"sha256\"\ncontent_hash = \"{wrong}\"\n"
        )),
    );
    let bad = validate_package(&pkg, &ValidateOptions::default());
    assert!(!bad.is_valid());
    assert!(has_code(&bad.diagnostics, codes::CONTENT_HASH_MISMATCH));

    let actual = content_hash_dir(&pkg).unwrap();
    write(
        &pkg.join("addon.toml"),
        &minimal_manifest(&format!(
            "\n[integrity]\nalgorithm = \"sha256\"\ncontent_hash = \"{actual}\"\n"
        )),
    );
    let good = validate_package(&pkg, &ValidateOptions::default());
    assert!(good.is_valid(), "{:?}", good.diagnostics);
    assert_eq!(good.content_hash.as_deref(), Some(actual.as_str()));
    let _ = fs::remove_dir_all(&pkg);
}

#[test]
fn package_validation_checks_lua_entries_modules_and_scripts_notice() {
    let pkg = temp_dir("pkg_lua");
    write(&pkg.join("content/data.txt"), "x");
    write(
        &pkg.join("addon.toml"),
        "schema = 1\n\n[addon]\nid = \"pkg_test\"\nname = \"Pkg Test\"\nversion = \"1.0.0\"\nkind = \"script\"\nengine = \">=0.1\"\napi_min = \"1.0.0\"\n\n[lua]\nentry = \"pkg_test_main\"\nmodules = [\"pkg_test_sub\"]\n",
    );
    let missing = validate_package(&pkg, &ValidateOptions::default());
    assert!(!missing.is_valid());
    assert!(has_code(&missing.diagnostics, codes::LUA_ENTRY_MISSING));
    assert!(has_code(&missing.diagnostics, codes::LUA_MODULE_MISSING));

    write(&pkg.join("scripts/pkg_test_main.lua"), "-- entry");
    write(&pkg.join("scripts/pkg_test_sub.lua"), "-- module");
    let good = validate_package(&pkg, &ValidateOptions::default());
    assert!(good.is_valid(), "{:?}", good.diagnostics);
    assert_eq!(good.warning_count(), 0);

    write(&pkg.join("addon.toml"), &minimal_manifest(""));
    let unused = validate_package(&pkg, &ValidateOptions::default());
    assert!(unused.is_valid(), "{:?}", unused.diagnostics);
    assert!(has_code(&unused.diagnostics, codes::SCRIPTS_UNUSED));
    let _ = fs::remove_dir_all(&pkg);
}

#[test]
fn package_validation_checks_plugin_libraries() {
    let pkg = temp_dir("pkg_plugin");
    write(&pkg.join("content/data.txt"), "x");
    write(
        &pkg.join("addon.toml"),
        "schema = 1\n\n[addon]\nid = \"pkg_test\"\nname = \"Pkg Test\"\nversion = \"1.0.0\"\nkind = \"library\"\nengine = \">=0.1\"\napi_min = \"1.0.0\"\n\n[plugin]\nname = \"demo_native\"\nabi = 1\nrequired = true\n",
    );
    let missing = validate_package(&pkg, &ValidateOptions::default());
    assert!(!missing.is_valid());
    assert!(has_code(&missing.diagnostics, codes::PLUGIN_LIBRARY_MISSING));

    write(&pkg.join("native/linux/x64/demo_native.so"), "so");
    let good = validate_package(&pkg, &ValidateOptions::default());
    assert!(good.is_valid(), "{:?}", good.diagnostics);
    assert_eq!(good.error_count(), 0);

    fs::remove_file(pkg.join("native/linux/x64/demo_native.so")).unwrap();
    let optional_manifest = "schema = 1\n\n[addon]\nid = \"pkg_test\"\nname = \"Pkg Test\"\nversion = \"1.0.0\"\nkind = \"library\"\nengine = \">=0.1\"\napi_min = \"1.0.0\"\n\n[plugin]\nname = \"demo_native\"\nabi = 1\nrequired = false\n";
    write(&pkg.join("addon.toml"), optional_manifest);
    let optional = validate_package(&pkg, &ValidateOptions::default());
    assert!(optional.is_valid(), "{:?}", optional.diagnostics);
    assert!(has_code(&optional.diagnostics, codes::PLUGIN_LIBRARY_OPTIONAL));
    let optional_diag = optional
        .diagnostics
        .iter()
        .find(|d| d.code == codes::PLUGIN_LIBRARY_OPTIONAL)
        .unwrap();
    assert!(optional_diag.is_warning(), "optional plugin must warn, not fail");
    assert!(optional.plugin_disabled);
    let _ = fs::remove_dir_all(&pkg);
}

#[test]
fn package_validation_checks_patches_and_case_duplicates() {
    let pkg = temp_dir("pkg_patches");
    write(&pkg.join("content/configs/a.ltx"), "[a]\nx = 1\n");
    write(&pkg.join("addon.toml"), &minimal_manifest(""));
    write(
        &pkg.join("patches/broken.patch.toml"),
        "[[patch]\ntarget = \"x\"\n",
    );
    write(&pkg.join("patches/ignored.toml"), "not a patch file");
    let broken = validate_package(&pkg, &ValidateOptions::default());
    assert!(!broken.is_valid());
    assert!(has_code(&broken.diagnostics, codes::PATCH_SYNTAX));

    write(
        &pkg.join("patches/broken.patch.toml"),
        "[[patch]]\ntarget = \"items:demo\"\nset.cost = 10\n",
    );
    let good = validate_package(&pkg, &ValidateOptions::default());
    assert!(good.is_valid(), "{:?}", good.diagnostics);
    assert_eq!(good.warning_count(), 0);

    assert!(find_case_duplicates(&pkg.join("content")).is_empty());
    let _ = fs::remove_dir_all(&pkg);
}

#[test]
fn import_xray_dry_run_maps_layout_and_reports_warnings() {
    let out = temp_dir("import_dry").join("out");
    let src = fixture("legacy_xray");
    let report = import_xray(
        &src,
        &out,
        &ImportOptions {
            dry_run: true,
            force: false,
        },
    )
    .unwrap();
    assert!(report.dry_run);
    assert!(!report.written);
    assert!(!out.exists(), "dry-run must not create the output dir");
    assert_eq!(report.id.as_str(), "legacy_xray");
    assert_eq!(report.content_hash.len(), 64);
    assert!(report.is_valid());
    let files: Vec<(&str, &str, ImportFileKind)> = report
        .files
        .iter()
        .map(|f| (f.source.as_str(), f.dest.as_str(), f.kind))
        .collect();
    assert_eq!(
        files,
        vec![
            (
                "gamedata/configs/system.ltx",
                "content/configs/system.ltx",
                ImportFileKind::Content
            ),
            (
                "gamedata/scripts/helper.lua",
                "content/scripts/helper.lua",
                ImportFileKind::Content
            ),
            (
                "gamedata/textures/test_legacy.dds",
                "content/textures/test_legacy.dds",
                ImportFileKind::Content
            ),
            (
                "bin/windows/x64/legacy_plugin.dll",
                "native/windows/x64/legacy_plugin.dll",
                ImportFileKind::Native
            ),
            (
                "gamedata/configs/mod_system_fix.ltx",
                "patches/configs/mod_system_fix.ltx",
                ImportFileKind::PatchLtx
            ),
            (
                "gamedata/scripts/legacy_xray_main.lua",
                "scripts/legacy_xray_main.lua",
                ImportFileKind::Script
            ),
        ]
    );
    let warning_codes: Vec<&str> = report.warnings.iter().map(|d| d.code).collect();
    assert!(has_code(&report.warnings, codes::IMPORT_SKIPPED), "{warning_codes:?}");
    assert!(has_code(&report.warnings, codes::IMPORT_UNSUPPORTED), "{warning_codes:?}");
    assert!(report.warning_count() >= 7);
    assert!(report.warnings.iter().any(|w| w.path.contains("mod_system_fix.ltx")));
    assert!(report.warnings.iter().any(|w| w.path.contains("legacy.db")));
    assert!(report.warnings.iter().any(|w| w.path == "merge"));
    assert!(report.warnings.iter().any(|w| w.path == "slots"));
    assert!(report.warnings.iter().any(|w| w.path == "textures"));
    assert!(report.limitations.len() >= 4);
    assert!(report.limitations.iter().any(|l| l.contains("DLTX")));

    let parsed = parse_manifest(&report.manifest_toml);
    assert!(parsed.is_valid(), "{:?}", parsed.diagnostics);
    let manifest = parsed.manifest.unwrap();
    assert_eq!(manifest.addon.id.as_str(), "legacy_xray");
    assert_eq!(manifest.addon.version.to_string(), "1.2.3");
    assert_eq!(manifest.addon.kind, "content");
    assert_eq!(manifest.addon.api_min.as_ref().unwrap().to_string(), "1.0.0");
    assert!(!manifest.addon.pack);
    assert_eq!(
        manifest
            .dependencies
            .required
            .iter()
            .map(|d| d.id.as_str())
            .collect::<Vec<_>>(),
        vec!["content_a", "lib_base"]
    );
    assert_eq!(
        manifest
            .dependencies
            .conflicts
            .iter()
            .map(|d| d.id.as_str())
            .collect::<Vec<_>>(),
        vec!["old_conflict"]
    );
    assert_eq!(
        manifest
            .dependencies
            .load_after
            .iter()
            .map(|d| d.as_str())
            .collect::<Vec<_>>(),
        vec!["content_b"]
    );
    assert_eq!(manifest.lua.as_ref().unwrap().entry.as_deref(), Some("legacy_xray_main"));
    let plugin = manifest.plugin.as_ref().unwrap();
    assert_eq!(plugin.name, "legacy_plugin");
    assert_eq!(plugin.abi, 1);
    assert!(!plugin.required);
    assert_eq!(manifest.content.len(), 1);
    assert_eq!(manifest.content[0].path, "content");
    let validation = report.validation.as_ref().unwrap();
    assert!(validation.is_valid(), "{:?}", validation.diagnostics);
}

#[test]
fn import_xray_writes_deterministic_valid_package() {
    let root = temp_dir("import_real");
    let out = root.join("out");
    let out2 = root.join("out2");
    let src = fixture("legacy_xray");
    let dry = import_xray(
        &src,
        &out,
        &ImportOptions {
            dry_run: true,
            force: false,
        },
    )
    .unwrap();
    let report = import_xray(
        &src,
        &out,
        &ImportOptions {
            dry_run: false,
            force: false,
        },
    )
    .unwrap();
    assert!(!report.dry_run);
    assert!(report.written);
    assert_eq!(report.content_hash, dry.content_hash);
    assert_eq!(report.manifest_toml, dry.manifest_toml);
    assert_eq!(
        fs::read_to_string(out.join("addon.toml")).unwrap(),
        report.manifest_toml
    );
    assert!(!out.join("gamedata").exists());
    for file in &report.files {
        assert!(out.join(&file.dest).is_file(), "missing {}", file.dest);
    }
    assert_eq!(content_hash_dir(&out).unwrap(), report.content_hash);
    let validation = report.validation.as_ref().unwrap();
    assert!(validation.is_valid(), "{:?}", validation.diagnostics);
    assert!(validation.diagnostics.is_empty(), "{:?}", validation.diagnostics);
    let standalone = validate_package(&out, &ValidateOptions::default());
    assert!(standalone.is_valid(), "{:?}", standalone.diagnostics);
    assert_eq!(standalone.content_hash.as_deref(), Some(report.content_hash.as_str()));

    let second = import_xray(
        &src,
        &out2,
        &ImportOptions {
            dry_run: false,
            force: false,
        },
    )
    .unwrap();
    assert_eq!(second.content_hash, report.content_hash);
    assert_eq!(
        fs::read(out2.join("addon.toml")).unwrap(),
        fs::read(out.join("addon.toml")).unwrap()
    );

    let exists = import_xray(
        &src,
        &out,
        &ImportOptions {
            dry_run: false,
            force: false,
        },
    )
    .unwrap_err();
    assert!(matches!(exists, ImportError::OutputExists(p) if p == out));
    let forced = import_xray(
        &src,
        &out,
        &ImportOptions {
            dry_run: false,
            force: true,
        },
    )
    .unwrap();
    assert_eq!(forced.content_hash, report.content_hash);
    let dry_existing = import_xray(
        &src,
        &out,
        &ImportOptions {
            dry_run: true,
            force: false,
        },
    )
    .unwrap();
    assert_eq!(dry_existing.content_hash, report.content_hash);
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn import_xray_rejects_non_legacy_and_handles_manifestless_or_location_folders() {
    let root = temp_dir("import_misc");
    let empty = root.join("empty");
    fs::create_dir_all(&empty).unwrap();
    let err = import_xray(
        &empty,
        &root.join("out"),
        &ImportOptions {
            dry_run: true,
            force: false,
        },
    )
    .unwrap_err();
    assert!(matches!(err, ImportError::NotALegacyAddon(_)));

    let plain = root.join("My-Legacy.Addon");
    write(&plain.join("gamedata/textures/x.dds"), "bytes");
    let report = import_xray(
        &plain,
        &root.join("plain_out"),
        &ImportOptions {
            dry_run: true,
            force: false,
        },
    )
    .unwrap();
    assert_eq!(report.id.as_str(), "my_legacy_addon");
    assert!(has_code(&report.warnings, codes::IMPORT_MANIFEST));
    let manifest = parse_manifest(&report.manifest_toml).manifest.unwrap();
    assert_eq!(manifest.addon.version.to_string(), "0.1.0");
    assert_eq!(manifest.addon.kind, "content");
    assert!(!manifest.addon.pack);
    assert!(manifest.lua.is_none());
    assert!(manifest.plugin.is_none());
    assert!(report.is_valid(), "{:?}", report.validation);

    let location = root.join("loc_pack");
    write(
        &location.join("addon.ltx"),
        "[addon]\nid = loc_pack\nname = Location Pack\nversion = 2.0.0\ntype = location\n",
    );
    write(&location.join("gamedata/configs/level.ltx"), "[level]\n");
    let location_report = import_xray(
        &location,
        &root.join("loc_out"),
        &ImportOptions {
            dry_run: true,
            force: false,
        },
    )
    .unwrap();
    let manifest = parse_manifest(&location_report.manifest_toml)
        .manifest
        .unwrap();
    assert_eq!(manifest.addon.kind, "location");
    assert!(manifest.addon.pack);
    assert_eq!(manifest.addon.version.to_string(), "2.0.0");
    assert!(location_report.is_valid(), "{:?}", location_report.validation);

    let bad_lua = root.join("bad_lua");
    write(
        &bad_lua.join("addon.ltx"),
        "[addon]\nid = bad_lua\nname = Bad Lua\nversion = 1.0.0\ntype = script\n\n[lua]\nentry = bad_lua_main\n",
    );
    write(&bad_lua.join("gamedata/configs/a.ltx"), "[a]\n");
    let lua_report = import_xray(
        &bad_lua,
        &root.join("bad_lua_out"),
        &ImportOptions {
            dry_run: true,
            force: false,
        },
    )
    .unwrap();
    assert!(lua_report
        .warnings
        .iter()
        .any(|w| w.code == codes::IMPORT_UNSUPPORTED && w.message.contains("bad_lua_main")));
    let manifest = parse_manifest(&lua_report.manifest_toml).manifest.unwrap();
    assert!(manifest.lua.is_none());
    let _ = fs::remove_dir_all(&root);
}

/// Deterministic snapshot of a directory tree: sorted `(rel, bytes)` pairs.
fn snapshot_tree(dir: &Path) -> Vec<(String, Vec<u8>)> {
    fn walk(base: &Path, rel: &str, out: &mut Vec<(String, Vec<u8>)>) {
        let current = if rel.is_empty() {
            base.to_path_buf()
        } else {
            base.join(rel)
        };
        let mut entries: Vec<_> = fs::read_dir(&current)
            .unwrap()
            .map(|e| e.unwrap())
            .collect();
        entries.sort_by_key(|e| e.file_name());
        for entry in entries {
            let name = entry.file_name().to_string_lossy().into_owned();
            let child = if rel.is_empty() {
                name
            } else {
                format!("{rel}/{name}")
            };
            let path = entry.path();
            if path.is_dir() {
                walk(base, &child, out);
            } else {
                out.push((child, fs::read(&path).unwrap()));
            }
        }
    }
    let mut out = Vec::new();
    walk(dir, "", &mut out);
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

fn sorted_dir_names(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

#[test]
fn import_xray_refuses_non_empty_destination_without_force() {
    let root = temp_dir("import_tx_dest");
    let out = root.join("pkg");
    fs::create_dir_all(&out).unwrap();
    write(&out.join("notes.txt"), "manual notes");
    let src = fixture("legacy_xray");

    // Non-empty destination without addon.toml is refused by default.
    let err = import_xray(
        &src,
        &out,
        &ImportOptions {
            dry_run: false,
            force: false,
        },
    )
    .unwrap_err();
    assert!(matches!(&err, ImportError::OutputExists(p) if p == &out), "{err}");
    assert_eq!(fs::read_to_string(out.join("notes.txt")).unwrap(), "manual notes");
    assert_eq!(sorted_dir_names(&root), vec!["pkg".to_string()]);

    // Dry run still plans against an existing destination.
    let dry = import_xray(
        &src,
        &out,
        &ImportOptions {
            dry_run: true,
            force: false,
        },
    )
    .unwrap();
    assert!(dry.dry_run && !dry.written);
    assert_eq!(fs::read_to_string(out.join("notes.txt")).unwrap(), "manual notes");

    // Force replaces the destination and removes the stale file.
    let report = import_xray(
        &src,
        &out,
        &ImportOptions {
            dry_run: false,
            force: true,
        },
    )
    .unwrap();
    assert!(report.written);
    assert!(!out.join("notes.txt").exists(), "stale file must be removed");
    assert!(out.join("addon.toml").is_file());
    assert_eq!(sorted_dir_names(&root), vec!["pkg".to_string()]);

    // An existing empty directory is accepted without force.
    let empty = root.join("empty_pkg");
    fs::create_dir_all(&empty).unwrap();
    let report = import_xray(
        &src,
        &empty,
        &ImportOptions {
            dry_run: false,
            force: false,
        },
    )
    .unwrap();
    assert!(report.written);
    assert_eq!(content_hash_dir(&empty).unwrap(), report.content_hash);
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn import_xray_reimport_removes_files_deleted_from_source() {
    let root = temp_dir("import_tx_reimport");
    let src = root.join("legacy");
    write(
        &src.join("addon.ltx"),
        "[addon]\nid = reimport_demo\nname = Reimport Demo\nversion = 1.0.0\ntype = content\n",
    );
    write(&src.join("gamedata/configs/a.ltx"), "[a]\n");
    write(&src.join("gamedata/configs/b.ltx"), "[b]\n");
    let out = root.join("pkg");
    let neighbor = root.join("neighbor.txt");
    write(&neighbor, "keep me");

    let first = import_xray(
        &src,
        &out,
        &ImportOptions {
            dry_run: false,
            force: false,
        },
    )
    .unwrap();
    assert!(out.join("content/configs/a.ltx").is_file());
    assert!(out.join("content/configs/b.ltx").is_file());
    let first_hash = first.content_hash.clone();

    // The source loses one file; a forced re-import must drop it in the output.
    fs::remove_file(src.join("gamedata/configs/b.ltx")).unwrap();
    let second = import_xray(
        &src,
        &out,
        &ImportOptions {
            dry_run: false,
            force: true,
        },
    )
    .unwrap();
    assert!(second.written);
    assert!(out.join("content/configs/a.ltx").is_file());
    assert!(
        !out.join("content/configs/b.ltx").exists(),
        "stale file from the previous import must be gone"
    );
    assert_ne!(second.content_hash, first_hash);
    assert_eq!(content_hash_dir(&out).unwrap(), second.content_hash);
    let dests: Vec<&str> = second.files.iter().map(|f| f.dest.as_str()).collect();
    assert_eq!(dests, vec!["content/configs/a.ltx"]);
    // Neighbouring files and parent directory are untouched, no temp leftovers.
    assert_eq!(fs::read_to_string(&neighbor).unwrap(), "keep me");
    assert_eq!(
        sorted_dir_names(&root),
        vec![
            "legacy".to_string(),
            "neighbor.txt".to_string(),
            "pkg".to_string()
        ]
    );
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn import_xray_validation_failure_rolls_back_and_cleans_staging() {
    let root = temp_dir("import_tx_fail");
    let src = fixture("legacy_xray");
    let out = root.join("pkg");
    let neighbor = root.join("neighbor.txt");
    write(&neighbor, "keep me");
    let good = import_xray(
        &src,
        &out,
        &ImportOptions {
            dry_run: false,
            force: false,
        },
    )
    .unwrap();
    assert!(good.written);
    let baseline = snapshot_tree(&out);

    // Legacy addon whose generated package is invalid: the [plugin] section
    // points at a library that is not present under native/.
    let bad_src = root.join("bad_legacy");
    write(
        &bad_src.join("addon.ltx"),
        "[addon]\nid = gen_invalid\nname = Gen Invalid\nversion = 1.0.0\ntype = content\n\n[plugin]\nname = missing_native\nrequired = true\n",
    );
    write(&bad_src.join("gamedata/configs/a.ltx"), "[a]\n");
    write(&bad_src.join("bin/windows/x64/readme.txt"), "not a library");

    // Forced import over a working package fails and publishes nothing.
    let err = import_xray(
        &bad_src,
        &out,
        &ImportOptions {
            dry_run: false,
            force: true,
        },
    )
    .unwrap_err();
    assert!(matches!(err, ImportError::InvalidOutput(_)), "{err}");
    assert_eq!(
        snapshot_tree(&out),
        baseline,
        "previous output must stay byte-identical after a failed import"
    );
    assert_eq!(fs::read_to_string(&neighbor).unwrap(), "keep me");
    let names = sorted_dir_names(&root);
    assert!(
        names.iter().all(|n| !n.contains("gwe-import")),
        "no staging/backup directories may remain: {names:?}"
    );
    assert_eq!(
        names,
        vec![
            "bad_legacy".to_string(),
            "neighbor.txt".to_string(),
            "pkg".to_string()
        ]
    );

    // Fresh destination: a failed import must not leave a partial package.
    let fresh = root.join("fresh_pkg");
    let err = import_xray(
        &bad_src,
        &fresh,
        &ImportOptions {
            dry_run: false,
            force: false,
        },
    )
    .unwrap_err();
    assert!(matches!(err, ImportError::InvalidOutput(_)), "{err}");
    assert!(!fresh.exists(), "no partial package may be left behind");
    let names = sorted_dir_names(&root);
    assert!(names.iter().all(|n| !n.contains("gwe-import")), "{names:?}");

    // Stale staging trees from an interrupted run are cleaned on the next run.
    let stale_tmp = root.join(".pkg.gwe-import-tmp-0-0");
    let stale_old = root.join(".pkg.gwe-import-old-0-0");
    fs::create_dir_all(stale_tmp.join("content")).unwrap();
    write(&stale_tmp.join("content/partial.txt"), "partial");
    fs::create_dir_all(&stale_old).unwrap();
    write(&stale_old.join("junk"), "junk");
    let recovered = import_xray(
        &src,
        &out,
        &ImportOptions {
            dry_run: false,
            force: true,
        },
    )
    .unwrap();
    assert!(recovered.written);
    assert_eq!(
        snapshot_tree(&out),
        baseline,
        "re-run after an interrupted import reproduces the package"
    );
    let names = sorted_dir_names(&root);
    assert!(names.iter().all(|n| !n.contains("gwe-import")), "{names:?}");
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn import_xray_mid_write_failure_keeps_previous_output() {
    let root = temp_dir("import_tx_mid");
    let src = root.join("legacy");
    write(
        &src.join("addon.ltx"),
        "[addon]\nid = mid_fail\nname = Mid Fail\nversion = 1.0.0\ntype = content\n",
    );
    write(&src.join("gamedata/configs/a.ltx"), "[a]\n");
    write(&src.join("gamedata/configs/z.ltx"), "[z]\n");
    let out = root.join("pkg");
    let first = import_xray(
        &src,
        &out,
        &ImportOptions {
            dry_run: false,
            force: false,
        },
    )
    .unwrap();
    assert!(first.written);
    let baseline = snapshot_tree(&out);
    let neighbor = root.join("neighbor.txt");
    write(&neighbor, "keep me");

    // Make the second source file unreadable so copying fails mid-way.
    let blocked = src.join("gamedata/configs/z.ltx");
    #[cfg(windows)]
    let _guard = {
        use std::os::windows::fs::OpenOptionsExt;
        fs::OpenOptions::new()
            .read(true)
            .write(true)
            .share_mode(0)
            .open(&blocked)
            .unwrap()
    };
    #[cfg(unix)]
    let _guard = {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = fs::metadata(&blocked).unwrap().permissions();
        perms.set_mode(0o000);
        fs::set_permissions(&blocked, perms).unwrap();
        if fs::read(&blocked).is_ok() {
            // Running as root: cannot simulate an unreadable file.
            let mut perms = fs::metadata(&blocked).unwrap().permissions();
            perms.set_mode(0o644);
            fs::set_permissions(&blocked, perms).unwrap();
            let _ = fs::remove_dir_all(&root);
            return;
        }
        ()
    };

    let err = import_xray(
        &src,
        &out,
        &ImportOptions {
            dry_run: false,
            force: true,
        },
    )
    .unwrap_err();
    assert!(matches!(err, ImportError::Io { .. }), "{err}");
    drop(_guard);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = fs::metadata(&blocked).unwrap().permissions();
        perms.set_mode(0o644);
        fs::set_permissions(&blocked, perms).unwrap();
    }
    assert_eq!(
        snapshot_tree(&out),
        baseline,
        "mid-write failure must not corrupt the previous package"
    );
    assert_eq!(fs::read_to_string(&neighbor).unwrap(), "keep me");
    let names = sorted_dir_names(&root);
    assert!(names.iter().all(|n| !n.contains("gwe-import")), "{names:?}");
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn package_hash_reports_read_errors_with_the_path() {
    let pkg = temp_dir("pkg_hash_io");
    write(&pkg.join("addon.toml"), &minimal_manifest(""));
    write(&pkg.join("content/a.txt"), "hello");

    let locked_path = pkg.join("content/a.txt");
    #[cfg(windows)]
    let _guard = {
        use std::os::windows::fs::OpenOptionsExt;
        fs::OpenOptions::new()
            .read(true)
            .write(true)
            .share_mode(0)
            .open(&locked_path)
            .unwrap()
    };
    #[cfg(unix)]
    let _guard = {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = fs::metadata(&locked_path).unwrap().permissions();
        perms.set_mode(0o000);
        fs::set_permissions(&locked_path, perms).unwrap();
        if fs::read(&locked_path).is_ok() {
            let mut perms = fs::metadata(&locked_path).unwrap().permissions();
            perms.set_mode(0o644);
            fs::set_permissions(&locked_path, perms).unwrap();
            let _ = fs::remove_dir_all(&pkg);
            return;
        }
        ()
    };

    let validation = validate_package(&pkg, &ValidateOptions::default());
    assert!(!validation.is_valid(), "{:?}", validation.diagnostics);
    assert!(
        has_code(&validation.diagnostics, codes::CONTENT_HASH_IO),
        "{:?}",
        validation.diagnostics
    );
    assert_eq!(validation.content_hash, None);
    let diag = validation
        .diagnostics
        .iter()
        .find(|d| d.code == codes::CONTENT_HASH_IO)
        .unwrap();
    assert!(
        diag.message.contains("a.txt"),
        "hash error must name the unreadable path: {}",
        diag.message
    );

    drop(_guard);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = fs::metadata(&locked_path).unwrap().permissions();
        perms.set_mode(0o644);
        fs::set_permissions(&locked_path, perms).unwrap();
    }
    let after = validate_package(&pkg, &ValidateOptions::default());
    assert!(after.is_valid(), "{:?}", after.diagnostics);
    assert!(after.content_hash.is_some());
    let _ = fs::remove_dir_all(&pkg);
}

#[test]
fn integrity_algorithm_supports_sha256_only_and_diagnoses_blake3() {
    let pkg = temp_dir("pkg_integrity_blake3");
    write(&pkg.join("content/data.txt"), "hello");
    let recorded = "b".repeat(64);
    write(
        &pkg.join("addon.toml"),
        &minimal_manifest(&format!(
            "\n[integrity]\nalgorithm = \"blake3\"\ncontent_hash = \"{recorded}\"\n"
        )),
    );
    let validation = validate_package(&pkg, &ValidateOptions::default());
    let diag = validation
        .diagnostics
        .iter()
        .find(|d| d.code == codes::INTEGRITY_ALGORITHM)
        .expect("blake3 must be diagnosed, not silently accepted");
    assert!(diag.is_warning());
    assert!(diag.message.contains("blake3"), "{}", diag.message);
    assert!(diag.message.contains("not verified"), "{}", diag.message);
    // The recorded blake3 hash is not compared against a SHA-256 digest.
    assert!(!has_code(&validation.diagnostics, codes::CONTENT_HASH_MISMATCH));
    let manifest = validation.manifest.as_ref().unwrap();
    assert_eq!(manifest.integrity.as_ref().unwrap().algorithm, "blake3");
    // SHA-256 remains verified and reported.
    let actual = content_hash_dir(&pkg).unwrap();
    assert_eq!(validation.content_hash.as_deref(), Some(actual.as_str()));
    write(
        &pkg.join("addon.toml"),
        &minimal_manifest(&format!(
            "\n[integrity]\nalgorithm = \"sha256\"\ncontent_hash = \"{recorded}\"\n"
        )),
    );
    let sha = validate_package(&pkg, &ValidateOptions::default());
    assert!(has_code(&sha.diagnostics, codes::CONTENT_HASH_MISMATCH));
    let _ = fs::remove_dir_all(&pkg);

    // A blake3 hash still has to be a plausible hex digest.
    let bad = minimal_manifest(
        "\n[integrity]\nalgorithm = \"blake3\"\ncontent_hash = \"short\"\n",
    );
    let outcome = parse_manifest(&bad);
    assert!(outcome.has_code(codes::INTEGRITY_HASH));
}

#[test]
fn content_hash_streaming_matches_the_reference_stream() {
    let pkg = temp_dir("pkg_hash_stream");
    write(&pkg.join("addon.toml"), &minimal_manifest(""));
    // Files spanning several streaming buffers and block boundaries.
    let large: Vec<u8> = (0..(300 * 1024 + 17u32))
        .map(|i| (i.wrapping_mul(31).wrapping_add(7) & 0xff) as u8)
        .collect();
    fs::create_dir_all(pkg.join("content")).unwrap();
    fs::write(pkg.join("content/large.bin"), &large).unwrap();
    write(&pkg.join("content/small.txt"), "small");

    let files = collect_content_files(&pkg).unwrap();
    let mut stream = Vec::new();
    for (rel, path) in &files {
        let bytes = fs::read(path).unwrap();
        stream.extend_from_slice(rel.replace('\\', "/").as_bytes());
        stream.push(0);
        stream.extend_from_slice(bytes.len().to_string().as_bytes());
        stream.push(0);
        stream.extend_from_slice(sha256_hex(&bytes).as_bytes());
        stream.push(b'\n');
    }
    let expected = sha256_hex(&stream);
    let actual = content_hash_dir(&pkg).unwrap();
    assert_eq!(actual, expected);
    assert_eq!(actual.len(), 64);
    let _ = fs::remove_dir_all(&pkg);
}