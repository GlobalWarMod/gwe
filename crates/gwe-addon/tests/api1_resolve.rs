//! API-1a: profile, discovery, resolver, load order and deterministic lock.

use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use gwe_addon::{
    codes, discover, parse_profile, resolve, verify_lock, write_lock, AddonState, DiscoveryOptions,
    Lock, LockDiff, LockEntry, LockError, Profile, Resolution, ValidateOptions,
};
use gwe_registry::AddonId;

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

fn load_resolution(profile_rel: &str) -> (Resolution, Vec<String>) {
    let path = fixture(profile_rel);
    let outcome = Profile::load(&path).unwrap();
    assert!(
        outcome.is_valid(),
        "profile must parse: {:?}",
        outcome.diagnostics
    );
    let discovery = discover(&DiscoveryOptions {
        addon_dirs: Vec::new(),
        profile: outcome.profile,
        validate: ValidateOptions::default(),
    });
    let resolution = resolve(&discovery);
    let order = resolution
        .order()
        .iter()
        .map(|id| id.as_str().to_string())
        .collect();
    (resolution, order)
}

fn profile_with_base(src: &str) -> Profile {
    let mut profile = Profile::parse_str(src).expect("profile parses");
    profile.base_dir = Some(fixture("profiles"));
    profile
}

fn has_code(items: &[gwe_addon::Diagnostic], code: &str) -> bool {
    items.iter().any(|d| d.code == code)
}

#[test]
fn default_profile_resolves_load_order_and_ranks() {
    let (resolution, order) = load_resolution("profiles/default.toml");
    assert!(!resolution.has_failures(), "{:?}", resolution.diagnostics);
    assert_eq!(
        order,
        vec![
            "content_a",
            "content_b",
            "patch_balance",
            "patch_balance_b",
            "lib_base",
            "lib_consumer"
        ]
    );
    for (i, id) in order.iter().enumerate() {
        assert_eq!(resolution.rank_of(id), Some(i as u16));
    }
    let active: Vec<_> = resolution.active().collect();
    assert_eq!(active.len(), 6);
    assert_eq!(active[0].version.as_ref().unwrap().to_string(), "1.0.0");
    assert_eq!(resolution.get("content_b").unwrap().version.as_ref().unwrap().to_string(), "1.1.0");
    let edges: Vec<(String, String, &str)> = resolution
        .edges
        .iter()
        .map(|e| (e.from.as_str().to_string(), e.to.as_str().to_string(), e.kind.name()))
        .collect();
    assert!(edges.contains(&("content_a".into(), "content_b".into(), "required")));
    assert!(edges.contains(&("lib_base".into(), "lib_consumer".into(), "required")));
    assert!(resolution.conflicts.is_empty());
    assert!(resolution.errors().next().is_none());
    assert!(resolution.warnings().next().is_none());
}

#[test]
fn required_dependencies_load_before_dependents_regardless_of_list_order() {
    let profile = profile_with_base(
        r#"schema = 1

[[addons]]
id = "content_b"
path = "../addons/content_b"

[[addons]]
id = "content_a"
path = "../addons/content_a"
"#,
    );
    let discovery = discover(&DiscoveryOptions {
        addon_dirs: Vec::new(),
        profile: Some(profile),
        validate: ValidateOptions::default(),
    });
    let resolution = resolve(&discovery);
    let order: Vec<&str> = resolution.order().iter().map(AddonId::as_str).collect();
    assert_eq!(order, vec!["content_a", "content_b"]);
    assert_eq!(resolution.rank_of("content_a"), Some(0));
    assert_eq!(resolution.rank_of("content_b"), Some(1));
}

#[test]
fn later_profile_entry_has_higher_rank_and_wins_ties() {
    let profile = profile_with_base(
        r#"schema = 1

[[addons]]
id = "patch_balance_b"
path = "../addons/patch_balance_b"

[[addons]]
id = "patch_balance"
path = "../addons/patch_balance"
"#,
    );
    let discovery = discover(&DiscoveryOptions {
        addon_dirs: Vec::new(),
        profile: Some(profile),
        validate: ValidateOptions::default(),
    });
    let resolution = resolve(&discovery);
    let order: Vec<&str> = resolution.order().iter().map(AddonId::as_str).collect();
    assert_eq!(order, vec!["patch_balance_b", "patch_balance"]);
    assert_eq!(resolution.rank_of("patch_balance"), Some(1));
}

#[test]
fn declared_conflicts_are_warnings_and_keep_addons_active() {
    let (resolution, order) = load_resolution("profiles/conflicts.toml");
    assert_eq!(order, vec!["conflict_a", "conflict_b"]);
    assert!(!resolution.has_failures());
    assert_eq!(resolution.conflicts.len(), 1);
    let conflict = &resolution.conflicts[0];
    assert_eq!(conflict.a.as_str(), "conflict_a");
    assert_eq!(conflict.b.as_str(), "conflict_b");
    assert_eq!(conflict.declared_by.as_str(), "conflict_a");
    assert!(conflict.message.contains("conflict_a"));
    assert!(conflict.message.contains("conflict_b"));
    assert_eq!(resolution.errors().count(), 0);
    assert!(has_code(&resolution.diagnostics, codes::RESOLVE_CONFLICT));
}

#[test]
fn missing_optional_dependency_is_a_warning() {
    let (resolution, order) = load_resolution("profiles/optional.toml");
    assert_eq!(order, vec!["lib_base", "opt_consumer"]);
    assert!(!resolution.has_failures());
    assert_eq!(resolution.errors().count(), 0);
    let warning = resolution
        .diagnostics
        .iter()
        .find(|d| d.code == codes::RESOLVE_OPTIONAL_MISSING)
        .expect("optional missing warning");
    assert!(warning.message.contains("optional_missing"));
    assert!(warning.path.contains("opt_consumer"));
}

#[test]
fn missing_and_incompatible_required_dependencies_fail_dependents() {
    let (resolution, _) = load_resolution("profiles/failures.toml");
    assert!(resolution.has_failures());
    let active: Vec<&str> = resolution.order().iter().map(AddonId::as_str).collect();
    assert_eq!(active, vec!["lib_base"]);
    let missing = resolution.get("dep_missing").unwrap();
    assert_eq!(missing.state, AddonState::Failed);
    let reason = missing.reason.as_deref().unwrap_or_default();
    assert!(reason.contains("lib_base"), "{reason}");
    assert!(reason.contains("2.0.0"), "{reason}");
    assert!(reason.contains(">=3.0"), "{reason}");
    let absent = resolution.get("dep_absent").unwrap();
    assert_eq!(absent.state, AddonState::Failed);
    assert!(absent.reason.as_deref().unwrap_or_default().contains("no_such_addon"));
    assert!(has_code(&resolution.diagnostics, codes::RESOLVE_VERSION_MISMATCH));
    assert!(has_code(&resolution.diagnostics, codes::RESOLVE_MISSING_DEPENDENCY));
}

#[test]
fn dependency_cycle_fails_every_member() {
    let (resolution, order) = load_resolution("profiles/cycle.toml");
    assert!(order.is_empty());
    assert!(resolution.has_failures());
    for id in ["dep_cycle_a", "dep_cycle_b"] {
        let addon = resolution.get(id).unwrap();
        assert_eq!(addon.state, AddonState::Failed);
        assert!(addon
            .reason
            .as_deref()
            .unwrap_or_default()
            .contains("dependency cycle"));
    }
    let diag = resolution
        .diagnostics
        .iter()
        .find(|d| d.code == codes::RESOLVE_CYCLE)
        .expect("cycle diagnostic");
    assert!(diag.message.contains("dep_cycle_a"));
    assert!(diag.message.contains("dep_cycle_b"));
}

#[test]
fn duplicate_addon_ids_skip_the_later_candidate() {
    let discovery = discover(&DiscoveryOptions {
        addon_dirs: vec![fixture("dup_id/root1"), fixture("dup_id/root2")],
        profile: None,
        validate: ValidateOptions::default(),
    });
    let resolution = resolve(&discovery);
    let order: Vec<&str> = resolution.order().iter().map(AddonId::as_str).collect();
    assert_eq!(order, vec!["same_addon"]);
    assert_eq!(resolution.addons.len(), 2);
    let first = &resolution.addons[0];
    assert_eq!(first.state, AddonState::Active);
    assert_eq!(first.version.as_ref().unwrap().to_string(), "1.0.0");
    let second = &resolution.addons[1];
    assert_eq!(second.state, AddonState::Skipped);
    assert_eq!(second.duplicate_of, Some(0));
    assert_eq!(second.version.as_ref().unwrap().to_string(), "2.0.0");
    let diag = discovery
        .diagnostics
        .iter()
        .find(|d| d.code == codes::DUPLICATE_ID)
        .expect("duplicate diagnostic");
    assert!(diag.is_warning());
    assert!(diag.message.contains("same_addon"));
}

#[test]
fn disabled_dependency_fails_the_dependent() {
    let (resolution, order) = load_resolution("profiles/disabled.toml");
    assert!(order.is_empty());
    assert_eq!(resolution.get("content_a").unwrap().state, AddonState::Disabled);
    let consumer = resolution.get("content_b").unwrap();
    assert_eq!(consumer.state, AddonState::Failed);
    let reason = consumer.reason.as_deref().unwrap_or_default();
    assert!(reason.contains("content_a"), "{reason}");
    assert!(reason.contains("disabled"), "{reason}");
    assert!(has_code(&resolution.diagnostics, codes::RESOLVE_DEPENDENCY_DISABLED));
}

#[test]
fn explicit_addon_dirs_scan_sorted_subdirs_and_report_missing_root() {
    let missing = fixture("does_not_exist");
    let discovery = discover(&DiscoveryOptions {
        addon_dirs: vec![fixture("addons"), missing.clone()],
        profile: None,
        validate: ValidateOptions::default(),
    });
    let labels: Vec<&str> = discovery.candidates.iter().map(|c| c.label()).collect();
    assert_eq!(
        labels,
        vec![
            "conflict_a",
            "conflict_b",
            "content_a",
            "content_b",
            "dep_absent",
            "dep_cycle_a",
            "dep_cycle_b",
            "dep_missing",
            "lib_base",
            "lib_consumer",
            "opt_consumer",
            "patch_balance",
            "patch_balance_b"
        ]
    );
    assert!(discovery.candidates.iter().all(|c| c.is_valid()));
    let diag = discovery
        .diagnostics
        .iter()
        .find(|d| d.code == codes::ADDON_DIR_MISSING)
        .expect("missing root diagnostic");
    assert!(diag.path.contains("does_not_exist"));
    assert!(discovery.valid_count() == discovery.candidates.len());
}

#[test]
fn resolution_is_deterministic_across_runs() {
    let (first, _) = load_resolution("profiles/default.toml");
    let (second, _) = load_resolution("profiles/default.toml");
    let summarize = |r: &Resolution| -> Vec<String> {
        let mut out: Vec<String> = r
            .active()
            .map(|a| {
                format!(
                    "{}|{}|{}|{}",
                    a.label,
                    a.version.as_ref().map(|v| v.to_string()).unwrap_or_default(),
                    a.state.name(),
                    a.rank.unwrap_or(0)
                )
            })
            .collect();
        out.extend(r.diagnostics.iter().map(|d| format!("{}|{}", d.code, d.message)));
        out
    };
    assert_eq!(summarize(&first), summarize(&second));
    assert_eq!(first.edges, second.edges);
    assert_eq!(first.conflicts, second.conflicts);
}

#[test]
fn profile_parse_errors_and_roundtrip() {
    let outcome = parse_profile("schema = 1\n[[addons]]\nid = \"Bad-Id\"\n");
    assert!(!outcome.is_valid());
    assert!(has_code(&outcome.diagnostics, codes::PROFILE_ADDON_ID));

    let outcome = parse_profile("schema = 2\n");
    assert!(!outcome.is_valid());
    assert!(has_code(&outcome.diagnostics, codes::PROFILE_SCHEMA));

    let outcome = parse_profile("schema = [\n");
    assert!(!outcome.is_valid());
    assert!(has_code(&outcome.diagnostics, codes::PROFILE_SYNTAX));

    let outcome = parse_profile(
        "schema = 1\n[[addons]]\nid = \"a\"\n[[addons]]\nid = \"a\"\n",
    );
    assert!(has_code(&outcome.diagnostics, codes::PROFILE_DUPLICATE));

    let outcome = parse_profile("schema = 1\n[[addons]]\nid = \"a\"\ntrust = \"root\"\n");
    assert!(has_code(&outcome.diagnostics, codes::PROFILE_TRUST));

    let outcome = parse_profile("schema = 1\n[[addons]]\nid = \"a\"\npriority = \"high\"\n");
    assert!(has_code(&outcome.diagnostics, codes::PROFILE_FIELD_TYPE));

    let src = r#"schema = 1
pack = "big"

[[addons]]
id = "content_a"
enabled = true
priority = 5
order = 3
path = "../addons/content_a"
trust = "local"

[[addons]]
id = "content_b"
enabled = false
path = "../addons/content_b"

[slots]
world = "content_a"

[conflicts]
"pair:content_b" = "content_a"
"#;
    let parsed = Profile::parse_str(src).unwrap();
    assert_eq!(parsed.pack.as_deref(), Some("big"));
    assert_eq!(parsed.addons.len(), 2);
    assert_eq!(parsed.addons[0].priority, Some(5));
    assert_eq!(parsed.addons[0].order, Some(3));
    assert_eq!(parsed.addons[0].trust, Some(gwe_addon::Trust::Local));
    assert!(!parsed.addons[1].enabled);
    assert_eq!(parsed.effective_priority(&parsed.addons[0], 0), 5);
    assert_eq!(parsed.effective_priority(&parsed.addons[1], 7), 7);
    assert_eq!(parsed.slots.get("world").map(String::as_str), Some("content_a"));
    assert_eq!(
        parsed.conflicts.get("pair:content_b").map(String::as_str),
        Some("content_a")
    );
    let rendered = parsed.to_toml_string();
    let reparsed = Profile::parse_str(&rendered).unwrap();
    assert_eq!(reparsed.addons, parsed.addons);
    assert_eq!(reparsed.slots, parsed.slots);
    assert_eq!(reparsed.conflicts, parsed.conflicts);
    assert_eq!(reparsed.pack, parsed.pack);
    assert_eq!(parsed.to_toml_string(), rendered);
}

#[test]
fn profile_resolves_relative_paths_against_file_dir() {
    let path = fixture("profiles/default.toml");
    let outcome = Profile::load(&path).unwrap();
    let profile = outcome.profile.unwrap();
    assert_eq!(
        profile.base_dir.as_deref(),
        Some(fixture("profiles").as_path())
    );
    let entry = profile
        .addons
        .iter()
        .find(|a| a.id.as_str() == "content_a")
        .unwrap();
    // `resolve_addon_dir` returns `<profile dir>/../addons/content_a`; it must exist.
    assert!(profile.resolve_addon_dir(entry).join("addon.toml").is_file());
}

#[test]
fn lock_is_deterministic_and_verifies_clean_resolution() {
    let (resolution, order) = load_resolution("profiles/default.toml");
    let dir = temp_dir("lock");
    let path = dir.join("addon.lock");
    let written = write_lock(&path, &resolution).unwrap();
    assert_eq!(written.schema, 2);
    let first_text = fs::read_to_string(&path).unwrap();
    assert_eq!(first_text, written.to_toml_string());
    assert!(first_text.ends_with('\n'));
    let lock_ids: Vec<&str> = written.addons.iter().map(|e| e.id.as_str()).collect();
    assert_eq!(lock_ids, order);
    for (i, entry) in written.addons.iter().enumerate() {
        assert_eq!(entry.rank, i as u16);
        assert_eq!(entry.content_hash.len(), 64);
        assert!(entry.content_hash.chars().all(|c| c.is_ascii_hexdigit()));
    }
    assert_eq!(written.addons[0].version.to_string(), "1.0.0");
    assert_eq!(written.addons[1].version.to_string(), "1.1.0");
    // Re-writing must produce byte-identical output.
    write_lock(&path, &resolution).unwrap();
    assert_eq!(fs::read_to_string(&path).unwrap(), first_text);
    let parsed = Lock::load(&path).unwrap();
    assert_eq!(parsed, written);
    let verification = verify_lock(&path, &resolution).unwrap();
    assert!(verification.is_ok());
    assert!(verification.diffs.is_empty());
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn lock_verify_reports_missing_extra_version_rank_and_hash_diffs() {
    let (resolution, _) = load_resolution("profiles/default.toml");
    let base = Lock::from_resolution(&resolution).unwrap();

    let mut missing = base.clone();
    missing.addons.retain(|e| e.id.as_str() != "content_a");
    let diffs = missing.verify(&resolution).unwrap().diffs;
    assert!(matches!(
        &diffs[..],
        [LockDiff::Missing { id }] if id == "content_a"
    ));

    let mut extra = base.clone();
    extra.addons.push(LockEntry {
        id: AddonId::parse("ghost_addon").unwrap(),
        version: gwe_addon::Version::new(1, 0, 0),
        rank: 99,
        content_hash: "0".repeat(64),
        manifest_hash: "0".repeat(64),
        side: None,
        lua_entry: None,
        plugin_library: None,
        native_hash: None,
    });
    let diffs = extra.verify(&resolution).unwrap().diffs;
    assert!(matches!(
        &diffs[..],
        [LockDiff::Extra { id }] if id == "ghost_addon"
    ));

    let mut version = base.clone();
    version.addons[0].version = gwe_addon::Version::new(9, 9, 9);
    let diffs = version.verify(&resolution).unwrap().diffs;
    assert!(matches!(
        &diffs[..],
        [LockDiff::Version { id, expected, actual }]
            if id == "content_a" && expected == "1.0.0" && actual == "9.9.9"
    ));

    let mut rank = base.clone();
    rank.addons[2].rank = 42;
    let diffs = rank.verify(&resolution).unwrap().diffs;
    assert!(matches!(
        &diffs[..],
        [LockDiff::Rank { id, expected, actual }]
            if id == "patch_balance" && *expected == 2 && *actual == 42
    ));

    let mut hash = base.clone();
    hash.addons[1].content_hash = "f".repeat(64);
    let diffs = hash.verify(&resolution).unwrap().diffs;
    assert!(matches!(
        &diffs[..],
        [LockDiff::ContentHash { id, .. }] if id == "content_b"
    ));
}

#[test]
fn lock_parse_rejects_unknown_fields_wrong_schema_and_duplicates() {
    let wrong_schema = Lock::parse_str("schema = 3\n").unwrap_err();
    assert!(matches!(
        wrong_schema,
        LockError::Invalid { code: codes::LOCK_SCHEMA, .. }
    ));
    let syntax = Lock::parse_str("schema = [\n").unwrap_err();
    assert!(matches!(
        syntax,
        LockError::Invalid { code: codes::LOCK_SYNTAX, .. }
    ));
    let unknown = Lock::parse_str("schema = 1\nweird = true\n").unwrap_err();
    assert!(matches!(
        unknown,
        LockError::Invalid { code: codes::LOCK_INVALID, .. }
    ));
    let duplicate = Lock::parse_str(
        "schema = 1\n[[addon]]\nid = \"a\"\nversion = \"1.0.0\"\nrank = 0\ncontent_hash = \"00\"\n[[addon]]\nid = \"a\"\nversion = \"1.0.0\"\nrank = 1\ncontent_hash = \"00\"\n",
    )
    .unwrap_err();
    assert!(matches!(
        duplicate,
        LockError::Invalid { code: codes::LOCK_INVALID, .. }
    ));
}

fn sorted_entries(dir: &std::path::Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

#[test]
fn write_lock_refuses_failed_resolution_and_keeps_old_lock() {
    let (good, _) = load_resolution("profiles/default.toml");
    let (failed, _) = load_resolution("profiles/cycle.toml");
    assert!(failed.has_failures(), "cycle profile must fail");
    let dir = temp_dir("lock_failed");
    let path = dir.join("demo.lock");
    let written = write_lock(&path, &good).unwrap();
    let baseline = fs::read(&path).unwrap();
    assert_eq!(baseline, written.to_toml_string().into_bytes());

    let err = write_lock(&path, &failed).unwrap_err();
    assert!(
        matches!(&err, LockError::ResolutionFailed { failed } if *failed >= 1),
        "{err}"
    );
    assert_eq!(
        fs::read(&path).unwrap(),
        baseline,
        "the previous lock must stay byte-for-byte intact"
    );
    assert_eq!(sorted_entries(&dir), vec!["demo.lock".to_string()]);

    // Admission outcome of the failed resolution is not ok.
    let discovery = discover(&DiscoveryOptions {
        addon_dirs: Vec::new(),
        profile: Some(Profile::load(&fixture("profiles/cycle.toml")).unwrap().profile.unwrap()),
        validate: ValidateOptions::default(),
    });
    let admission = gwe_addon::Admission::evaluate(&discovery, &failed);
    assert!(!admission.is_ok());
    assert!(admission.resolution_failed);
    let (good_resolution, _) = load_resolution("profiles/default.toml");
    let good_discovery = discover(&DiscoveryOptions {
        addon_dirs: Vec::new(),
        profile: Some(
            Profile::load(&fixture("profiles/default.toml"))
                .unwrap()
                .profile
                .unwrap(),
        ),
        validate: ValidateOptions::default(),
    });
    let good_admission = gwe_addon::Admission::evaluate(&good_discovery, &good_resolution);
    assert!(good_admission.is_ok());
    assert_eq!(good_admission.errors, 0);
    // Missing explicit addon directory is an admission error.
    let missing = discover(&DiscoveryOptions {
        addon_dirs: vec![fixture("profiles/does_not_exist")],
        profile: Some(
            Profile::load(&fixture("profiles/default.toml"))
                .unwrap()
                .profile
                .unwrap(),
        ),
        validate: ValidateOptions::default(),
    });
    let missing_admission =
        gwe_addon::Admission::evaluate(&missing, &resolve(&missing));
    assert!(!missing_admission.is_ok());
    assert!(missing_admission
        .diagnostics
        .iter()
        .any(|d| d.code == codes::ADDON_DIR_MISSING && d.is_error()));
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn lock_write_is_atomic_and_cleans_temp_files() {
    let (resolution, _) = load_resolution("profiles/default.toml");
    let original = Lock::from_resolution(&resolution).unwrap();
    let dir = temp_dir("lock_atomic");
    let path = dir.join("demo.lock");

    original.write(&path).unwrap();
    let baseline = fs::read(&path).unwrap();
    assert_eq!(baseline, original.to_toml_string().into_bytes());
    assert_eq!(sorted_entries(&dir), vec!["demo.lock".to_string()]);

    // Replacement goes through a temporary file and leaves no leftovers.
    Lock::default().write(&path).unwrap();
    assert_eq!(fs::read_to_string(&path).unwrap(), "schema = 2\n");
    original.write(&path).unwrap();
    assert_eq!(fs::read(&path).unwrap(), baseline);
    assert_eq!(sorted_entries(&dir), vec!["demo.lock".to_string()]);

    // Rename onto an existing directory fails: old directory content stays
    // intact and the temporary file is removed.
    let blocked = dir.join("blocked.lock");
    fs::create_dir_all(&blocked).unwrap();
    fs::write(blocked.join("keep.txt"), "old").unwrap();
    let err = original.write(&blocked).unwrap_err();
    assert!(matches!(err, LockError::Io { .. }), "{err}");
    assert_eq!(
        fs::read_to_string(blocked.join("keep.txt")).unwrap(),
        "old"
    );
    assert_eq!(
        sorted_entries(&dir),
        vec!["blocked.lock".to_string(), "demo.lock".to_string()]
    );

    // Destination blocked by a read-only file (Windows): replacement fails
    // and the old bytes survive untouched.
    #[cfg(windows)]
    {
        let ro = dir.join("readonly.lock");
        fs::write(&ro, b"old-lock-bytes").unwrap();
        let mut perms = fs::metadata(&ro).unwrap().permissions();
        perms.set_readonly(true);
        fs::set_permissions(&ro, perms).unwrap();
        let err = original.write(&ro).unwrap_err();
        assert!(matches!(err, LockError::Io { .. }), "{err}");
        let mut perms = fs::metadata(&ro).unwrap().permissions();
        #[allow(clippy::permissions_set_readonly_false)]
        perms.set_readonly(false);
        fs::set_permissions(&ro, perms).unwrap();
        assert_eq!(fs::read(&ro).unwrap(), b"old-lock-bytes");
        assert_eq!(
            sorted_entries(&dir),
            vec![
                "blocked.lock".to_string(),
                "demo.lock".to_string(),
                "readonly.lock".to_string()
            ]
        );
    }
    let _ = fs::remove_dir_all(&dir);
}
