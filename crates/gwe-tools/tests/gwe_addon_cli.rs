//! CLI smoke/integration tests for the `gwe-addon` binary (API-1a).

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};

static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_gwe-addon")
}

fn fixture(rel: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../gwe-addon/tests/fixtures/api1")
        .join(rel)
}

fn temp_dir(tag: &str) -> PathBuf {
    let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "gwe_cli_{}_{}_{}",
        tag,
        std::process::id(),
        seq
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn run(args: &[&str]) -> Output {
    Command::new(bin())
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .args(args)
        .output()
        .expect("gwe-addon binary runs")
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn path_str(path: &Path) -> &str {
    path.to_str().expect("utf-8 path")
}

#[test]
fn help_usage_errors_and_unknown_options() {
    let help = run(&["--help"]);
    assert_eq!(help.status.code(), Some(0));
    assert!(stdout(&help).contains("usage: gwe-addon <command>"));
    assert!(stdout(&help).contains("import-xray"));

    let none = run(&[]);
    assert_eq!(none.status.code(), Some(0));
    assert!(stdout(&none).contains("Commands:"));

    let unknown = run(&["frobnicate"]);
    assert_eq!(unknown.status.code(), Some(2));
    assert!(stderr(&unknown).contains("unknown command 'frobnicate'"));

    let missing = run(&["validate"]);
    assert_eq!(missing.status.code(), Some(2));
    assert!(stderr(&missing).contains("expected: validate <dir>"));

    let bad_flag = run(&["validate", "x", "--weird"]);
    assert_eq!(bad_flag.status.code(), Some(2));
    assert!(stderr(&bad_flag).contains("unknown option '--weird'"));

    let missing_out = run(&["import-xray", "some_dir"]);
    assert_eq!(missing_out.status.code(), Some(2));
    assert!(stderr(&missing_out).contains("--out"));
}

#[test]
fn validate_command_text_json_and_strict_mode() {
    let dir = fixture("addons/content_a");
    let ok = run(&["validate", path_str(&dir)]);
    assert_eq!(ok.status.code(), Some(0), "{}", stderr(&ok));
    let text = stdout(&ok);
    assert!(text.contains("id: content_a 1.0.0 kind=content"), "{text}");
    assert!(text.contains("content_hash: "));
    assert!(text.contains("OK: 0 error(s), 0 warning(s)"), "{text}");

    let json = run(&["validate", path_str(&dir), "--json"]);
    assert_eq!(json.status.code(), Some(0));
    let json_text = stdout(&json);
    assert!(json_text.contains("\"ok\":true"), "{json_text}");
    assert!(json_text.contains("\"id\":\"content_a\""));
    assert!(json_text.contains("\"kind\":\"content\""));
    assert!(json_text.contains("\"errors\":0,\"warnings\":0"));
    assert!(json_text.contains("\"diagnostics\":[]"));

    let pkg = temp_dir("validate");
    fs::write(
        pkg.join("addon.toml"),
        "schema = 1\n\n[addon]\nid = \"cli_demo\"\nname = \"CLI Demo\"\nversion = \"1.0.0\"\nkind = \"content\"\nengine = \">=0.1\"\nunknown_top = true\n",
    )
    .unwrap();
    fs::create_dir_all(pkg.join("content")).unwrap();
    fs::write(pkg.join("content/a.txt"), "a").unwrap();
    let relaxed = run(&["validate", path_str(&pkg)]);
    assert_eq!(relaxed.status.code(), Some(0), "{}", stdout(&relaxed));
    assert!(stdout(&relaxed).contains("W_UNKNOWN_FIELD"));
    let strict = run(&["validate", path_str(&pkg), "--strict"]);
    assert_eq!(strict.status.code(), Some(1), "{}", stdout(&strict));
    assert!(stdout(&strict).contains("E_UNKNOWN_FIELD"));
    assert!(stdout(&strict).contains("FAILED"));

    fs::write(pkg.join("addon.toml"), "schema = 2\n").unwrap();
    let bad = run(&["validate", path_str(&pkg), "--json"]);
    assert_eq!(bad.status.code(), Some(1));
    assert!(stdout(&bad).contains("\"ok\":false"));
    assert!(stdout(&bad).contains("E_SCHEMA_VERSION"));

    let missing = run(&["validate", path_str(&pkg.join("nope"))]);
    assert_eq!(missing.status.code(), Some(1));
    assert!(stdout(&missing).contains("E_PACKAGE_DIR"));
    let _ = fs::remove_dir_all(&pkg);
}

#[test]
fn resolve_writes_deterministic_lock_and_reports_status() {
    let profile = fixture("profiles/default.toml");
    let dir = temp_dir("resolve");
    let lock = dir.join("addon.lock");
    let first = run(&[
        "resolve",
        path_str(&profile),
        "--out",
        path_str(&lock),
    ]);
    assert_eq!(first.status.code(), Some(0), "{}", stderr(&first));
    let text = stdout(&first);
    assert!(text.contains("order: content_a 1.0.0 (rank 0), content_b 1.1.0 (rank 1)"), "{text}");
    assert!(text.contains("patch_balance 1.0.0 (rank 2)"));
    assert!(text.contains("lib_consumer 1.0.0 (rank 5)"), "{text}");
    assert!(text.contains("content_a -> content_b [required]"), "{text}");
    assert!(text.contains("lib_base -> lib_consumer [required]"), "{text}");
    assert!(text.contains("status: OK (0 error(s), 0 warning(s))"), "{text}");
    assert!(text.contains(&format!("lock: {}", lock.display())));
    let first_lock = fs::read_to_string(&lock).unwrap();
    assert!(first_lock.starts_with("schema = 2\n"));
    assert!(first_lock.contains("[[addon]]"));
    assert!(first_lock.contains("id = \"content_a\""));
    assert!(first_lock.contains("rank = 5"));

    let second = run(&[
        "resolve",
        path_str(&profile),
        "--out",
        path_str(&lock),
        "--json",
    ]);
    assert_eq!(second.status.code(), Some(0));
    let json = stdout(&second);
    assert!(json.contains("\"ok\":true"), "{json}");
    assert!(json.contains("\"order\":[{\"id\":\"content_a\",\"version\":\"1.0.0\",\"rank\":0}"));
    assert!(json.contains("{\"id\":\"content_b\",\"version\":\"1.1.0\",\"rank\":1}"));
    assert!(json.contains("\"kind\":\"required\""));
    assert!(json.contains("\"conflicts\":[]"));
    assert!(json.contains("\"diagnostics\":[]"));
    assert!(json.contains(&format!("\"lock\":\"{}\"", lock.display().to_string().replace('\\', "\\\\"))));
    assert_eq!(fs::read_to_string(&lock).unwrap(), first_lock);

    let cycle = fixture("profiles/cycle.toml");
    let failed = run(&["resolve", path_str(&cycle)]);
    assert_eq!(failed.status.code(), Some(1));
    let failed_text = stdout(&failed);
    assert!(failed_text.contains("FAILED"), "{failed_text}");
    assert!(failed_text.contains("E_RESOLVE_CYCLE"), "{failed_text}");
    assert!(failed_text.contains("status: FAILED"), "{failed_text}");
    let failed_json = run(&["resolve", path_str(&cycle), "--json"]);
    assert_eq!(failed_json.status.code(), Some(1));
    assert!(stdout(&failed_json).contains("\"ok\":false"));
    assert!(stdout(&failed_json).contains("E_RESOLVE_CYCLE"));

    let conflicts = run(&["resolve", path_str(&fixture("profiles/conflicts.toml"))]);
    assert_eq!(conflicts.status.code(), Some(0));
    let conflict_text = stdout(&conflicts);
    assert!(conflict_text.contains("W_RESOLVE_CONFLICT"), "{conflict_text}");
    assert!(conflict_text.contains("'conflict_a' conflicts with 'conflict_b'"));

    let missing = run(&["resolve", path_str(&dir.join("missing.toml"))]);
    assert_eq!(missing.status.code(), Some(2));
    assert!(stderr(&missing).contains("cannot access"));
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn graph_supports_text_dot_and_json() {
    let profile = fixture("profiles/default.toml");
    let text = run(&["graph", path_str(&profile)]);
    assert_eq!(text.status.code(), Some(0));
    let text = stdout(&text);
    assert!(
        text.starts_with("target: not checked (cross-platform graph/package analysis only)\n"),
        "{text}"
    );
    assert!(
        text.contains("order: content_a content_b patch_balance patch_balance_b lib_base lib_consumer\n"),
        "{text}"
    );
    assert!(text.contains("content_a -> content_b required"));
    assert!(text.contains("lib_base -> lib_consumer required"));

    let dot = run(&["graph", path_str(&profile), "--dot"]);
    assert_eq!(dot.status.code(), Some(0));
    let dot = stdout(&dot);
    assert!(dot.starts_with("digraph gwe_addons {\n"));
    assert!(dot.contains("\"content_a\" [label=\"content_a (rank 0)\"];"));
    assert!(dot.contains("\"content_a\" -> \"content_b\" [label=\"required\"];"));
    assert!(dot.trim_end().ends_with('}'));

    let json = run(&["graph", path_str(&profile), "--json"]);
    assert_eq!(json.status.code(), Some(0));
    let json = stdout(&json);

    assert!(json.contains("\"ok\":true"));
    assert!(json.contains("\"addons\":[{\"id\":\"content_a\""));
    assert!(json.contains("\"label\":\"content_a\",\"version\":\"1.0.0\",\"state\":\"active\""));

    let cycle = run(&["graph", path_str(&fixture("profiles/cycle.toml"))]);
    assert_eq!(cycle.status.code(), Some(1));
}

#[test]
fn verify_lock_accepts_clean_lock_and_reports_tampering() {
    let profile = fixture("profiles/default.toml");
    let dir = temp_dir("verify");
    let lock = dir.join("addon.lock");
    let resolved = run(&["resolve", path_str(&profile), "--out", path_str(&lock)]);
    assert_eq!(resolved.status.code(), Some(0), "{}", stderr(&resolved));

    let ok = run(&["verify-lock", path_str(&profile), path_str(&lock)]);
    assert_eq!(ok.status.code(), Some(0), "{}", stdout(&ok));
    assert!(stdout(&ok).contains("OK: lock matches the resolution"));

    let json_ok = run(&[
        "verify-lock",
        path_str(&profile),
        path_str(&lock),
        "--json",
    ]);
    assert_eq!(json_ok.status.code(), Some(0));
    let json_ok = stdout(&json_ok);
    assert!(json_ok.contains("\"ok\":true"));
    assert!(json_ok.contains("\"diffs\":[]"));
    assert!(json_ok.contains("\"diagnostics\":[]"));

    let tampered = fs::read_to_string(&lock)
        .unwrap()
        .replace("rank = 2", "rank = 42");
    let bad_lock = dir.join("tampered.lock");
    fs::write(&bad_lock, tampered).unwrap();
    let bad = run(&["verify-lock", path_str(&profile), path_str(&bad_lock)]);
    assert_eq!(bad.status.code(), Some(1));
    let bad_text = stdout(&bad);
    assert!(bad_text.contains("DIFF: addon 'patch_balance': rank 42, expected 2"), "{bad_text}");
    assert!(bad_text.contains("FAILED: 1 difference(s)"), "{bad_text}");
    let bad_json = run(&[
        "verify-lock",
        path_str(&profile),
        path_str(&bad_lock),
        "--json",
    ]);
    assert_eq!(bad_json.status.code(), Some(1));
    let bad_json = stdout(&bad_json);
    assert!(bad_json.contains("\"ok\":false"));
    assert!(bad_json.contains("\"kind\":\"rank\""));
    assert!(bad_json.contains("\"actual\":\"42\""));

    let missing_entry = dir.join("missing.lock");
    let zero_hash = "0".repeat(64);
    fs::write(
        &missing_entry,
        format!(
            "schema = 1\n\n[[addon]]\nid = \"content_a\"\nversion = \"1.0.0\"\nrank = 0\ncontent_hash = \"{zero_hash}\"\n"
        ),
    )
    .unwrap();
    let missing = run(&["verify-lock", path_str(&profile), path_str(&missing_entry)]);
    assert_eq!(missing.status.code(), Some(1));
    let missing_text = stdout(&missing);
    assert!(missing_text.contains("missing addon 'content_b' in lock"), "{missing_text}");

    let invalid = dir.join("invalid.lock");
    fs::write(&invalid, "schema = 3\n").unwrap();
    let invalid_run = run(&["verify-lock", path_str(&profile), path_str(&invalid)]);
    assert_eq!(invalid_run.status.code(), Some(1));
    assert!(stderr(&invalid_run).contains("E_LOCK_SCHEMA"));
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn hash_and_import_xray_cli_outputs() {
    let package = fixture("addons/content_a");
    let hash = run(&["hash", path_str(&package)]);
    assert_eq!(hash.status.code(), Some(0));
    let hash_text = stdout(&hash).trim().to_string();
    assert_eq!(hash_text.len(), 64);
    assert_eq!(
        hash_text,
        gwe_addon::content_hash_dir(&package).unwrap()
    );
    let hash_json = run(&["hash", path_str(&package), "--json"]);
    assert_eq!(hash_json.status.code(), Some(0));
    assert!(stdout(&hash_json).contains(&format!("\"content_hash\":\"{hash_text}\"")));

    let root = temp_dir("import");
    let out = root.join("pkg");
    let report = root.join("report.json");
    let legacy = fixture("legacy_xray");
    let dry = run(&[
        "import-xray",
        path_str(&legacy),
        "--out",
        path_str(&out),
        "--dry-run",
        "--json",
        "--report",
        path_str(&report),
    ]);
    assert_eq!(dry.status.code(), Some(0), "{}", stderr(&dry));
    let dry_json = stdout(&dry);
    assert!(dry_json.contains("\"ok\":true"));
    assert!(dry_json.contains("\"dry_run\":true"));
    assert!(dry_json.contains("\"written\":false"));
    assert!(dry_json.contains("\"id\":\"legacy_xray\""));
    assert!(dry_json.contains("content/configs/system.ltx"));
    assert!(dry_json.contains("patches/configs/mod_system_fix.ltx"));
    assert!(dry_json.contains("W_IMPORT_SKIPPED"));
    assert!(!out.exists());
    assert_eq!(fs::read_to_string(&report).unwrap().trim_end(), dry_json.trim_end());

    let real = run(&[
        "import-xray",
        path_str(&legacy),
        "--out",
        path_str(&out),
        "--json",
    ]);
    assert_eq!(real.status.code(), Some(0), "{}", stderr(&real));
    let real_json = stdout(&real);
    assert!(real_json.contains("\"written\":true"));
    assert!(real_json.contains("\"validation\":{\"ok\":true,\"errors\":0,\"warnings\":0"));
    let hash_field = |json: &str| -> String {
        let marker = "\"content_hash\":\"";
        let start = json.find(marker).unwrap() + marker.len();
        json[start..start + 64].to_string()
    };
    assert_eq!(hash_field(&real_json), hash_field(&dry_json));
    assert_eq!(
        gwe_addon::content_hash_dir(&out).unwrap(),
        hash_field(&real_json)
    );
    assert!(out.join("addon.toml").is_file());
    assert!(out.join("scripts/legacy_xray_main.lua").is_file());
    assert!(out.join("patches/configs/mod_system_fix.ltx").is_file());

    let again = run(&[
        "import-xray",
        path_str(&legacy),
        "--out",
        path_str(&out),
    ]);
    assert_eq!(again.status.code(), Some(1));
    assert!(stderr(&again).contains("already exists"));
    let forced = run(&[
        "import-xray",
        path_str(&legacy),
        "--out",
        path_str(&out),
        "--force",
    ]);
    assert_eq!(forced.status.code(), Some(0), "{}", stderr(&forced));
    let text = stdout(&forced);
    assert!(text.contains("import-xray: "), "{text}");
    assert!(text.contains("(written)"));
    assert!(text.contains("id: legacy_xray"));
    assert!(text.contains("files:"));

    let empty = root.join("empty");
    fs::create_dir_all(&empty).unwrap();
    let bad = run(&[
        "import-xray",
        path_str(&empty),
        "--out",
        path_str(&root.join("bad_out")),
    ]);
    assert_eq!(bad.status.code(), Some(1));
    assert!(stderr(&bad).contains("not a legacy addon"));
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn failed_resolve_keeps_lock_and_verify_lock_reports_admission_errors() {
    let dir = temp_dir("a1_admission");
    let lock = dir.join("demo.lock");
    let default_profile = fixture("profiles/default.toml");
    let cycle_profile = fixture("profiles/cycle.toml");

    // Baseline: a working lock for the clean profile.
    let good = run(&[
        "resolve",
        path_str(&default_profile),
        "--out",
        path_str(&lock),
        "--json",
    ]);
    assert_eq!(good.status.code(), Some(0), "{}", stderr(&good));
    let good_json = stdout(&good);
    assert!(good_json.contains("\"ok\":true"), "{good_json}");
    let baseline = fs::read(&lock).unwrap();
    assert!(baseline.len() > 100, "lock must contain the resolved addons");

    // 1) Resolution error must not clobber the working lock.
    let cycle_json = run(&[
        "resolve",
        path_str(&cycle_profile),
        "--out",
        path_str(&lock),
        "--json",
    ]);
    assert_eq!(cycle_json.status.code(), Some(1));
    let cj = stdout(&cycle_json);
    assert!(cj.contains("\"ok\":false"), "{cj}");
    assert!(cj.contains("\"lock\":null"), "{cj}");
    assert!(cj.contains("E_RESOLVE_CYCLE"), "{cj}");
    assert_eq!(
        fs::read(&lock).unwrap(),
        baseline,
        "failed resolve must keep the old lock byte-for-byte"
    );

    let cycle_text = run(&[
        "resolve",
        path_str(&cycle_profile),
        "--out",
        path_str(&lock),
    ]);
    assert_eq!(cycle_text.status.code(), Some(1));
    let ct = stdout(&cycle_text);
    assert!(ct.contains("status: FAILED"), "{ct}");
    assert!(ct.contains("(not written"), "{ct}");
    assert_eq!(fs::read(&lock).unwrap(), baseline);

    // 2) verify-lock must fail when discovery/resolution reports errors.
    let verify_cycle = run(&[
        "verify-lock",
        path_str(&cycle_profile),
        path_str(&lock),
        "--json",
    ]);
    assert_eq!(verify_cycle.status.code(), Some(1), "{}", stdout(&verify_cycle));
    let vc = stdout(&verify_cycle);
    assert!(vc.contains("\"ok\":false"), "{vc}");
    assert!(vc.contains("E_RESOLVE_CYCLE"), "{vc}");
    let verify_cycle_text = run(&["verify-lock", path_str(&cycle_profile), path_str(&lock)]);
    assert_eq!(verify_cycle_text.status.code(), Some(1));
    let vct = stdout(&verify_cycle_text);
    assert!(vct.contains("FAILED"), "{vct}");
    assert!(vct.contains("E_RESOLVE_CYCLE"), "{vct}");

    // 3) Missing --addon-dir (ADDON_DIR_MISSING) participates in the outcome:
    //    resolve fails and does not write the lock.
    let missing_dir = dir.join("no_such_addon_dir");
    let missing = run(&[
        "resolve",
        path_str(&default_profile),
        "--addon-dir",
        path_str(&missing_dir),
        "--out",
        path_str(&lock),
        "--json",
    ]);
    assert_eq!(missing.status.code(), Some(1), "{}", stdout(&missing));
    let mj = stdout(&missing);
    assert!(mj.contains("\"ok\":false"), "{mj}");
    assert!(mj.contains("E_ADDON_DIR_MISSING"), "{mj}");
    assert_eq!(fs::read(&lock).unwrap(), baseline);

    // verify-lock: diffs are empty, but the discovery error still fails it.
    let verify_missing = run(&[
        "verify-lock",
        path_str(&default_profile),
        path_str(&lock),
        "--addon-dir",
        path_str(&missing_dir),
        "--json",
    ]);
    assert_eq!(verify_missing.status.code(), Some(1), "{}", stdout(&verify_missing));
    let vm = stdout(&verify_missing);
    assert!(vm.contains("\"ok\":false"), "{vm}");
    assert!(vm.contains("\"diffs\":[]"), "{vm}");
    assert!(vm.contains("E_ADDON_DIR_MISSING"), "{vm}");
    let verify_missing_text = run(&[
        "verify-lock",
        path_str(&default_profile),
        path_str(&lock),
        "--addon-dir",
        path_str(&missing_dir),
    ]);
    assert_eq!(verify_missing_text.status.code(), Some(1));
    let vmt = stdout(&verify_missing_text);
    assert!(vmt.contains("E_ADDON_DIR_MISSING"), "{vmt}");
    assert!(vmt.contains("FAILED"), "{vmt}");

    // Clean lock still verifies with exit code 0.
    let clean = run(&["verify-lock", path_str(&default_profile), path_str(&lock)]);
    assert_eq!(clean.status.code(), Some(0), "{}", stdout(&clean));
    assert!(stdout(&clean).contains("OK: lock matches the resolution"));

    // No temporary lock files are left next to the lock.
    let mut names: Vec<String> = fs::read_dir(&dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    assert_eq!(names, vec!["demo.lock".to_string()]);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn target_validation_flags_and_cross_platform_analysis() {
    let profile = fixture("profiles/default.toml");
    let plain = run(&["resolve", path_str(&profile)]);
    assert_eq!(plain.status.code(), Some(0), "{}", stdout(&plain));
    assert!(
        stdout(&plain).contains("target: not checked (cross-platform graph/package analysis only)"),
        "{}",
        stdout(&plain)
    );

    let ok = run(&[
        "resolve",
        path_str(&profile),
        "--engine-version",
        "0.1.0",
        "--api-version",
        "1.0.0",
        "--side",
        "client",
        "--os",
        "windows",
        "--arch",
        "x64",
        "--trust",
        "local",
    ]);
    assert_eq!(ok.status.code(), Some(0), "{}", stdout(&ok));
    let ok_text = stdout(&ok);
    assert!(
        ok_text.contains("target: engine=0.1.0 api=1.0.0 side=client os=windows arch=x64 trust=local"),
        "{ok_text}"
    );

    let bad_engine = run(&[
        "resolve",
        path_str(&profile),
        "--engine-version",
        "0.0.0",
        "--api-version",
        "1.0.0",
    ]);
    assert_eq!(bad_engine.status.code(), Some(1), "{}", stdout(&bad_engine));
    assert!(
        stdout(&bad_engine).contains("E_TARGET_ENGINE_MISMATCH"),
        "{}",
        stdout(&bad_engine)
    );

    let missing_api = run(&["resolve", path_str(&profile), "--engine-version", "0.1.0"]);
    assert_eq!(missing_api.status.code(), Some(2));
    assert!(
        stderr(&missing_api).contains("--api-version"),
        "{}",
        stderr(&missing_api)
    );

    let bad_side = run(&[
        "resolve",
        path_str(&profile),
        "--engine-version",
        "0.1.0",
        "--api-version",
        "1.0.0",
        "--side",
        "middle",
    ]);
    assert_eq!(bad_side.status.code(), Some(2));
    assert!(stderr(&bad_side).contains("invalid --side"), "{}", stderr(&bad_side));
}