//! Regression tests for plan 82 §3 A2 (target validation), A3 (identity,
//! providers, tags, deferred ambiguity, profile rules) and A4 (patch layer
//! order, lock schema 2).

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use gwe_addon::{
    codes, discover, extend_patch_layer, load_addon_patches, write_lock, Admission, Arch, Discovery,
    DiscoveryOptions, Lock, LockDiff, Os, Profile, ProfileAddon, Resolution, Side, Target, Trust,
    ValidateOptions, Version,
};
use gwe_registry::{AddonId, PatchLayer, Value};

static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

fn temp_dir(tag: &str) -> PathBuf {
    let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "gwe_a2a4_{}_{}_{}",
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

fn addon(root: &Path, dir_name: &str, manifest: &str, files: &[(&str, &str)]) -> PathBuf {
    let dir = root.join("addons").join(dir_name);
    write(&dir.join("addon.toml"), manifest);
    for (rel, text) in files {
        write(&dir.join(rel), text);
    }
    dir
}

fn base_manifest(id: &str, extra: &str) -> String {
    let engine_line = if extra.contains("engine =") {
        String::new()
    } else {
        "engine = \">=0.1\"\n".to_string()
    };
    format!(
        "schema = 1\n\n[addon]\nid = \"{id}\"\nname = \"{id}\"\nversion = \"1.0.0\"\nkind = \"content\"\n{engine_line}{extra}\n\n[[content]]\npath = \"content\"\n"
    )
}

fn profile(root: &Path, entries: &[&str]) -> Profile {
    Profile {
        schema: 1,
        addons: entries
            .iter()
            .map(|id| ProfileAddon {
                id: AddonId::parse(id).unwrap(),
                enabled: true,
                priority: None,
                order: None,
                path: Some(format!("addons/{id}")),
                trust: Some(Trust::Local),
            })
            .collect(),
        slots: BTreeMap::new(),
        conflicts: BTreeMap::new(),
        pack: None,
        base_dir: Some(root.to_path_buf()),
    }
}

fn with_priority(root: &Path, entries: &[(&str, i32)]) -> Profile {
    Profile {
        schema: 1,
        addons: entries
            .iter()
            .map(|(id, priority)| ProfileAddon {
                id: AddonId::parse(id).unwrap(),
                enabled: true,
                priority: Some(*priority),
                order: None,
                path: Some(format!("addons/{id}")),
                trust: Some(Trust::Local),
            })
            .collect(),
        slots: BTreeMap::new(),
        conflicts: BTreeMap::new(),
        pack: None,
        base_dir: Some(root.to_path_buf()),
    }
}

fn discovery(_root: &Path, profile: Profile) -> Discovery {
    discover(&DiscoveryOptions {
        addon_dirs: Vec::new(),
        profile: Some(profile),
        validate: ValidateOptions::default(),
    })
}

fn target(os: Os, arch: Arch, side: Side, trust: Trust) -> Target {
    Target::new(
        Version::new(0, 1, 0),
        Version::new(1, 0, 0),
        side,
        os,
        arch,
        trust,
    )
}

fn has_code(items: &[gwe_addon::Diagnostic], code: &str) -> bool {
    items.iter().any(|d| d.code == code)
}

#[test]
fn target_checks_engine_api_and_side() {
    let root = temp_dir("target_env");
    addon(
        &root,
        "old_engine",
        &base_manifest("old_engine", "engine = \">=900.0\""),
        &[("content/a.txt", "a")],
    );
    addon(
        &root,
        "new_api",
        &base_manifest("new_api", "api_min = \"2.0.0\""),
        &[("content/a.txt", "a")],
    );
    addon(
        &root,
        "server_only",
        &base_manifest("server_only", "sides = \"server\""),
        &[("content/a.txt", "a")],
    );
    let disc = discovery(&root, profile(&root, &["old_engine", "new_api", "server_only"]));
    let t = target(Os::Windows, Arch::X64, Side::Client, Trust::Local);
    let res = gwe_addon::resolve_for_target(&disc, &t);
    assert_eq!(res.get("old_engine").unwrap().state.name(), "failed");
    assert!(has_code(&res.diagnostics, codes::TARGET_ENGINE_MISMATCH));
    assert_eq!(res.get("new_api").unwrap().state.name(), "failed");
    assert!(has_code(&res.diagnostics, codes::TARGET_API_UNSUPPORTED));
    assert_eq!(res.get("server_only").unwrap().state.name(), "failed");
    assert!(has_code(&res.diagnostics, codes::TARGET_SIDE_MISMATCH));
    assert_eq!(res.order().len(), 0);
    let admission = Admission::evaluate(&disc, &res);
    assert!(!admission.is_ok());

    // The same profile on the matching target side stays active.
    let server = target(Os::Windows, Arch::X64, Side::Server, Trust::Local);
    let res_server = gwe_addon::resolve_for_target(&disc, &server);
    assert_eq!(res_server.get("server_only").unwrap().state.name(), "active");

    // Plain graph analysis never checks target versions/OS/side.
    let plain = gwe_addon::resolve(&disc);
    assert_eq!(plain.get("old_engine").unwrap().state.name(), "active");
    assert_eq!(plain.get("new_api").unwrap().state.name(), "active");
    assert_eq!(plain.get("server_only").unwrap().state.name(), "active");
}

#[test]
fn graph_never_keeps_a_package_with_a_missing_lua_entry_active() {
    let root = temp_dir("lua_entries");
    addon(
        &root,
        "no_main",
        &format!(
            "schema = 1\n\n[addon]\nid = \"no_main\"\nname = \"NoMain\"\nversion = \"1.0.0\"\nkind = \"script\"\nengine = \">=0.1\"\napi_min = \"1.0.0\"\n\n[lua]\nentry = \"no_main_main\"\n\n[[content]]\npath = \"content\"\n"
        ),
        &[
            ("content/a.txt", "a"),
            ("scripts/no_main_one_a.lua", "-- a"),
            ("scripts/no_main_one_b.lua", "-- b"),
        ],
    );
    let disc = discovery(&root, profile(&root, &["no_main"]));
    let res = gwe_addon::resolve(&disc);
    let addon = res.get("no_main").unwrap();
    assert_eq!(addon.state.name(), "failed", "{:?}", res.diagnostics);
    assert!(has_code(&res.diagnostics, codes::LUA_ENTRY_MISSING));
    assert!(addon.reason.as_deref().unwrap().contains("no_main_main"));
}

#[test]
fn target_selects_the_side_lua_context_and_checks_all_declared_entries() {
    let root = temp_dir("lua_contexts");
    let manifest = "schema = 1\n\n[addon]\nid = \"ctx_addon\"\nname = \"Ctx\"\nversion = \"1.0.0\"\nkind = \"script\"\nengine = \">=0.1\"\napi_min = \"1.0.0\"\n\n[lua]\nentry = \"ctx_addon_main\"\n\n[[lua.context]]\nside = \"client\"\nentry = \"ctx_addon_client\"\n\n[[lua.context]]\nside = \"server\"\nentry = \"ctx_addon_server\"\n\n[[content]]\npath = \"content\"\n";
    let dir = addon(
        &root,
        "ctx_addon",
        manifest,
        &[
            ("content/a.txt", "a"),
            ("scripts/ctx_addon_main.lua", "-- main"),
            ("scripts/ctx_addon_client.lua", "-- client"),
            ("scripts/ctx_addon_server.lua", "-- server"),
        ],
    );
    let disc = discovery(&root, profile(&root, &["ctx_addon"]));
    let client = gwe_addon::resolve_for_target(
        &disc,
        &target(Os::Windows, Arch::X64, Side::Client, Trust::Local),
    );
    assert_eq!(client.get("ctx_addon").unwrap().state.name(), "active");
    assert_eq!(
        client.get("ctx_addon").unwrap().lua_entry.as_deref(),
        Some("ctx_addon_client")
    );
    let server = gwe_addon::resolve_for_target(
        &disc,
        &target(Os::Windows, Arch::X64, Side::Server, Trust::Local),
    );
    assert_eq!(server.get("ctx_addon").unwrap().state.name(), "active");
    assert_eq!(
        server.get("ctx_addon").unwrap().lua_entry.as_deref(),
        Some("ctx_addon_server")
    );

    // Removing the server context entry invalidates the package.
    fs::remove_file(dir.join("scripts/ctx_addon_server.lua")).unwrap();
    let disc = discovery(&root, profile(&root, &["ctx_addon"]));
    let client = gwe_addon::resolve_for_target(
        &disc,
        &target(Os::Windows, Arch::X64, Side::Client, Trust::Local),
    );
    assert_eq!(client.get("ctx_addon").unwrap().state.name(), "failed");
    let diag = client
        .diagnostics
        .iter()
        .find(|d| d.code == codes::LUA_ENTRY_MISSING)
        .unwrap();
    assert!(diag.path.contains("lua.context[1].entry"), "{}", diag.path);
}

#[test]
fn target_native_plugin_requires_the_matching_os_and_arch_variant() {
    let root = temp_dir("native_os");
    let manifest = "schema = 1\n\n[addon]\nid = \"native_addon\"\nname = \"Native\"\nversion = \"1.0.0\"\nkind = \"library\"\nengine = \">=0.1\"\napi_min = \"1.0.0\"\n\n[plugin]\nname = \"demo_native\"\nabi = 1\nrequired = true\n\n[[content]]\npath = \"content\"\n";
    let dir = addon(
        &root,
        "native_addon",
        manifest,
        &[
            ("content/a.txt", "a"),
            ("native/linux/x64/demo_native.so", "so-bytes"),
        ],
    );
    let disc = discovery(&root, profile(&root, &["native_addon"]));

    // Distribution analysis (no target) finds the variant.
    let plain = gwe_addon::resolve(&disc);
    let addon = plain.get("native_addon").unwrap();
    assert_eq!(addon.state.name(), "active");
    assert_eq!(
        addon.plugin_library.as_deref(),
        Some("native/linux/x64/demo_native.so")
    );
    assert!(!addon.plugin_disabled);
    assert!(gwe_addon::validate_package(&dir, &ValidateOptions::default()).is_valid());

    // On Windows the same package must not be considered usable.
    let windows = target(Os::Windows, Arch::X64, Side::Client, Trust::Local);
    let res = gwe_addon::resolve_for_target(&disc, &windows);
    assert_eq!(res.get("native_addon").unwrap().state.name(), "failed");
    assert!(has_code(&res.diagnostics, codes::PLUGIN_LIBRARY_MISSING));
    let validation =
        gwe_addon::validate_package_for_target(&dir, &ValidateOptions::default(), &windows);
    assert!(!validation.is_valid());
    assert!(has_code(&validation.diagnostics, codes::PLUGIN_LIBRARY_MISSING));

    let linux = target(Os::Linux, Arch::X64, Side::Client, Trust::Local);
    let res = gwe_addon::resolve_for_target(&disc, &linux);
    assert_eq!(res.get("native_addon").unwrap().state.name(), "active");
    assert_eq!(
        res.get("native_addon").unwrap().plugin_library.as_deref(),
        Some("native/linux/x64/demo_native.so")
    );
    let validation =
        gwe_addon::validate_package_for_target(&dir, &ValidateOptions::default(), &linux);
    assert!(validation.is_valid(), "{:?}", validation.diagnostics);
    assert_eq!(
        validation.plugin_library.as_deref(),
        Some("native/linux/x64/demo_native.so")
    );
}

#[test]
fn optional_missing_plugin_warns_and_disables_the_capability() {
    let root = temp_dir("optional_plugin");
    let manifest = "schema = 1\n\n[addon]\nid = \"opt_native\"\nname = \"Opt\"\nversion = \"1.0.0\"\nkind = \"library\"\nengine = \">=0.1\"\napi_min = \"1.0.0\"\n\n[plugin]\nname = \"opt_native\"\nabi = 1\nrequired = false\n\n[[content]]\npath = \"content\"\n";
    let dir = addon(&root, "opt_native", manifest, &[("content/a.txt", "a")]);
    let windows = target(Os::Windows, Arch::X64, Side::Client, Trust::Local);
    let validation =
        gwe_addon::validate_package_for_target(&dir, &ValidateOptions::default(), &windows);
    assert!(validation.is_valid(), "{:?}", validation.diagnostics);
    let diag = validation
        .diagnostics
        .iter()
        .find(|d| d.code == codes::PLUGIN_LIBRARY_OPTIONAL)
        .unwrap();
    assert!(diag.is_warning());
    assert!(validation.plugin_disabled);

    let disc = discovery(&root, profile(&root, &["opt_native"]));
    let res = gwe_addon::resolve_for_target(&disc, &windows);
    let addon = res.get("opt_native").unwrap();
    assert_eq!(addon.state.name(), "active");
    assert!(addon.plugin_disabled);
    assert_eq!(addon.plugin_library, None);
    assert!(res
        .diagnostics
        .iter()
        .any(|d| d.code == codes::PLUGIN_LIBRARY_OPTIONAL && d.is_warning()));
}

#[test]
fn trust_policy_disables_or_denies_native_plugins() {
    let root = temp_dir("trust_plugin");
    let optional = "schema = 1\n\n[addon]\nid = \"opt_native\"\nname = \"Opt\"\nversion = \"1.0.0\"\nkind = \"library\"\nengine = \">=0.1\"\napi_min = \"1.0.0\"\n\n[plugin]\nname = \"opt_native\"\nabi = 1\nrequired = false\n\n[[content]]\npath = \"content\"\n";
    let required = "schema = 1\n\n[addon]\nid = \"req_native\"\nname = \"Req\"\nversion = \"1.0.0\"\nkind = \"library\"\nengine = \">=0.1\"\napi_min = \"1.0.0\"\n\n[plugin]\nname = \"req_native\"\nabi = 1\nrequired = true\n\n[[content]]\npath = \"content\"\n";
    addon(&root, "opt_native", optional, &[("content/a.txt", "a")]);
    let req_dir = addon(&root, "req_native", required, &[("content/a.txt", "a")]);
    write(
        &req_dir.join("native/windows/x64/req_native.dll"),
        "dll",
    );
    let disc = discovery(&root, profile(&root, &["opt_native", "req_native"]));
    let index = target(Os::Windows, Arch::X64, Side::Client, Trust::Index);
    let res = gwe_addon::resolve_for_target(&disc, &index);
    assert_eq!(res.get("opt_native").unwrap().state.name(), "active");
    assert!(res.get("opt_native").unwrap().plugin_disabled);
    assert!(has_code(&res.diagnostics, codes::PLUGIN_TRUST_DISABLED));
    assert_eq!(res.get("req_native").unwrap().state.name(), "failed");
    assert!(has_code(&res.diagnostics, codes::PLUGIN_TRUST_DENIED));

    // Local trust allows the required library.
    let local = target(Os::Windows, Arch::X64, Side::Client, Trust::Local);
    let res = gwe_addon::resolve_for_target(&disc, &local);
    assert_eq!(res.get("req_native").unwrap().state.name(), "active");
    assert_eq!(
        res.get("req_native").unwrap().plugin_library.as_deref(),
        Some("native/windows/x64/req_native.dll")
    );
}

#[test]
fn target_failure_cascades_through_required_dependents() {
    let root = temp_dir("cascade");
    addon(
        &root,
        "c",
        &format!(
            "schema = 1\n\n[addon]\nid = \"c\"\nname = \"C\"\nversion = \"1.0.0\"\nkind = \"content\"\nengine = \">=900.0\"\n\n[[content]]\npath = \"content\"\n"
        ),
        &[("content/a.txt", "a")],
    );
    addon(
        &root,
        "b",
        "schema = 1\n\n[addon]\nid = \"b\"\nname = \"B\"\nversion = \"1.0.0\"\nkind = \"content\"\nengine = \">=0.1\"\n\n[dependencies]\nrequired = [\"c\"]\n\n[[content]]\npath = \"content\"\n",
        &[("content/a.txt", "a")],
    );
    addon(
        &root,
        "a",
        "schema = 1\n\n[addon]\nid = \"a\"\nname = \"A\"\nversion = \"1.0.0\"\nkind = \"content\"\nengine = \">=0.1\"\n\n[dependencies]\nrequired = [\"b\"]\n\n[[content]]\npath = \"content\"\n",
        &[("content/a.txt", "a")],
    );
    let disc = discovery(&root, profile(&root, &["a", "b", "c"]));
    let t = target(Os::Windows, Arch::X64, Side::Client, Trust::Local);
    let res = gwe_addon::resolve_for_target(&disc, &t);
    for id in ["a", "b", "c"] {
        assert_eq!(
            res.get(id).unwrap().state.name(),
            "failed",
            "{id}: {:?}",
            res.diagnostics
        );
    }
    assert!(res.order().is_empty());
    assert!(has_code(&res.diagnostics, codes::TARGET_ENGINE_MISMATCH));
    assert!(has_code(&res.diagnostics, codes::RESOLVE_DEPENDENCY_FAILED));
}

#[test]
fn profile_entry_id_mismatch_rejects_package_without_inheriting_settings() {
    let root = temp_dir("id_mismatch");
    let _dir = addon(
        &root,
        "real_b",
        "schema = 1\n\n[addon]\nid = \"real_b\"\nname = \"Real B\"\nversion = \"1.0.0\"\nkind = \"content\"\nengine = \">=0.1\"\npriority = 7\n\n[[content]]\npath = \"content\"\n",
        &[("content/a.txt", "a")],
    );
    let mut prof = profile(&root, &["fake_a"]);
    prof.addons[0].path = Some("addons/real_b".to_string());
    prof.addons[0].priority = Some(100);
    prof.addons[0].trust = Some(Trust::Untrusted);
    let disc = discovery(&root, prof.clone());
    let candidate = disc.candidates.first().unwrap();
    assert_eq!(
        candidate.id.as_ref().map(AddonId::as_str),
        Some("real_b"),
        "candidate must carry the manifest id"
    );
    assert_eq!(candidate.trust, None, "trust must not be inherited");
    assert_eq!(candidate.priority_override, None);
    let diag = candidate
        .diagnostics
        .iter()
        .find(|d| d.code == codes::ADDON_ID_MISMATCH)
        .expect("id mismatch diagnostic");
    assert!(diag.is_error());
    assert!(diag.message.contains("real_b"), "{}", diag.message);
    assert!(diag.message.contains("fake_a"), "{}", diag.message);
    assert!(diag.message.contains(&root.display().to_string()), "{}", diag.message);
    assert!(diag.message.contains("addons/real_b"), "{}", diag.message);
    let res = gwe_addon::resolve(&disc);
    let addon = res.get("real_b").unwrap();
    assert_eq!(addon.state.name(), "failed");
    assert_eq!(addon.trust, None);
    assert_eq!(
        addon.priority, 7,
        "profile priority override must not be applied"
    );
    assert!(res.get("fake_a").is_none());
    assert!(!Admission::evaluate(&disc, &res).is_ok());
}

#[test]
fn provides_are_grouped_by_owner_and_tags_are_matched_separately() {
    let root = temp_dir("provides_tags");
    addon(
        &root,
        "d0000",
        "schema = 1\n\n[addon]\nid = \"d0000\"\nname = \"D\"\nversion = \"1.0.0\"\nkind = \"library\"\nengine = \">=0.1\"\n\n[dependencies]\nprovides = [\"demo.api@1\", \"demo.api@2\"]\n\n[[content]]\npath = \"content\"\n",
        &[("content/a.txt", "a")],
    );
    addon(
        &root,
        "consumer",
        "schema = 1\n\n[addon]\nid = \"consumer\"\nname = \"C\"\nversion = \"1.0.0\"\nkind = \"content\"\nengine = \">=0.1\"\n\n[dependencies]\nrequired = [\"demo.api\"]\n\n[[content]]\npath = \"content\"\n",
        &[("content/a.txt", "a")],
    );
    addon(
        &root,
        "tagged",
        "schema = 1\n\n[addon]\nid = \"tagged\"\nname = \"T\"\nversion = \"1.0.0\"\nkind = \"content\"\nengine = \">=0.1\"\n\n[dependencies]\nrequired = [\"demo.api@2\"]\n\n[[content]]\npath = \"content\"\n",
        &[("content/a.txt", "a")],
    );
    addon(
        &root,
        "wrong_tag",
        "schema = 1\n\n[addon]\nid = \"wrong_tag\"\nname = \"W\"\nversion = \"1.0.0\"\nkind = \"content\"\nengine = \">=0.1\"\n\n[dependencies]\nrequired = [\"demo.api@3\"]\n\n[[content]]\npath = \"content\"\n",
        &[("content/a.txt", "a")],
    );
    let disc = discovery(&root, profile(&root, &["d0000", "consumer", "tagged", "wrong_tag"]));
    let res = gwe_addon::resolve(&disc);
    assert_eq!(
        res.get("consumer").unwrap().state.name(),
        "active",
        "one owner declaring two tags must not be ambiguous: {:?}",
        res.diagnostics
    );
    assert_eq!(res.get("tagged").unwrap().state.name(), "active");
    assert_eq!(res.get("wrong_tag").unwrap().state.name(), "failed");
    let diag = res
        .diagnostics
        .iter()
        .find(|d| d.code == codes::RESOLVE_TAG_MISMATCH)
        .expect("tag mismatch diagnostic");
    assert!(diag.message.contains("demo.api@3") || diag.message.contains("'3'"));
    assert!(diag.message.contains("1, 2"), "{}", diag.message);
    assert!(!has_code(&res.diagnostics, codes::RESOLVE_AMBIGUOUS_PROVIDER));
}

#[test]
fn ambiguous_provider_fails_with_both_owners_and_profile_slot_resolves_it() {
    let root = temp_dir("ambiguous_slots");
    for id in ["d1", "d2"] {
        addon(
            &root,
            id,
            &format!(
                "schema = 1\n\n[addon]\nid = \"{id}\"\nname = \"{id}\"\nversion = \"1.0.0\"\nkind = \"library\"\nengine = \">=0.1\"\n\n[dependencies]\nprovides = [\"demo.api\"]\n\n[[content]]\npath = \"content\"\n"
            ),
            &[("content/a.txt", "a")],
        );
    }
    addon(
        &root,
        "consumer",
        "schema = 1\n\n[addon]\nid = \"consumer\"\nname = \"C\"\nversion = \"1.0.0\"\nkind = \"content\"\nengine = \">=0.1\"\n\n[dependencies]\nrequired = [\"demo.api\"]\n\n[[content]]\npath = \"content\"\n",
        &[("content/a.txt", "a")],
    );
    let disc = discovery(&root, profile(&root, &["d1", "d2", "consumer"]));
    let res = gwe_addon::resolve(&disc);
    assert_eq!(res.get("consumer").unwrap().state.name(), "failed");
    let diag = res
        .diagnostics
        .iter()
        .find(|d| d.code == codes::RESOLVE_AMBIGUOUS_PROVIDER)
        .expect("ambiguous diagnostic");
    assert!(diag.message.contains("d1"), "{}", diag.message);
    assert!(diag.message.contains("d2"), "{}", diag.message);
    assert!(!Admission::evaluate(&disc, &res).is_ok());

    // Explicit profile slot rule selects a provider.
    let mut prof = profile(&root, &["d1", "d2", "consumer"]);
    prof.slots.insert("demo.api".to_string(), "d2".to_string());
    let disc = discovery(&root, prof);
    let res = gwe_addon::resolve(&disc);
    assert_eq!(
        res.get("consumer").unwrap().state.name(),
        "active",
        "{:?}",
        res.diagnostics
    );
    assert_eq!(res.slots.get("demo.api").map(String::as_str), Some("d2"));
    assert!(res
        .edges
        .iter()
        .any(|e| e.from.as_str() == "d2" && e.to.as_str() == "consumer"));
    assert!(Admission::evaluate(&disc, &res).is_ok());
}

#[test]
fn transient_ambiguity_resolves_after_the_unusable_provider_fails() {
    let root = temp_dir("transient_ambiguity");
    addon(
        &root,
        "consumer",
        "schema = 1\n\n[addon]\nid = \"consumer\"\nname = \"C\"\nversion = \"1.0.0\"\nkind = \"content\"\nengine = \">=0.1\"\n\n[dependencies]\nrequired = [\"demo.api\"]\n\n[[content]]\npath = \"content\"\n",
        &[("content/a.txt", "a")],
    );
    addon(
        &root,
        "d_bad",
        "schema = 1\n\n[addon]\nid = \"d_bad\"\nname = \"Bad\"\nversion = \"1.0.0\"\nkind = \"library\"\nengine = \">=0.1\"\n\n[dependencies]\nprovides = [\"demo.api\"]\nrequired = [\"missing_dep\"]\n\n[[content]]\npath = \"content\"\n",
        &[("content/a.txt", "a")],
    );
    addon(
        &root,
        "d_good",
        "schema = 1\n\n[addon]\nid = \"d_good\"\nname = \"Good\"\nversion = \"1.0.0\"\nkind = \"library\"\nengine = \">=0.1\"\n\n[dependencies]\nprovides = [\"demo.api\"]\n\n[[content]]\npath = \"content\"\n",
        &[("content/a.txt", "a")],
    );
    let disc = discovery(&root, profile(&root, &["consumer", "d_bad", "d_good"]));
    let res = gwe_addon::resolve(&disc);
    assert_eq!(
        res.get("consumer").unwrap().state.name(),
        "active",
        "transient ambiguity must not fail the consumer: {:?}",
        res.diagnostics
    );
    assert_eq!(res.get("d_bad").unwrap().state.name(), "failed");
    assert_eq!(res.get("d_good").unwrap().state.name(), "active");
    assert!(res
        .edges
        .iter()
        .any(|e| e.from.as_str() == "d_good" && e.to.as_str() == "consumer"));
    assert!(!has_code(&res.diagnostics, codes::RESOLVE_AMBIGUOUS_PROVIDER));
}

#[test]
fn cyclic_provider_candidates_fail_deterministically_for_every_permutation() {
    let root = temp_dir("cycle_permutations");
    addon(
        &root,
        "p1",
        "schema = 1\n\n[addon]\nid = \"p1\"\nname = \"P1\"\nversion = \"1.0.0\"\nkind = \"content\"\nengine = \">=0.1\"\n\n[dependencies]\nrequired = [\"p2\"]\n\n[[content]]\npath = \"content\"\n",
        &[("content/a.txt", "a")],
    );
    addon(
        &root,
        "p2",
        "schema = 1\n\n[addon]\nid = \"p2\"\nname = \"P2\"\nversion = \"1.0.0\"\nkind = \"content\"\nengine = \">=0.1\"\n\n[dependencies]\nrequired = [\"p1\"]\n\n[[content]]\npath = \"content\"\n",
        &[("content/a.txt", "a")],
    );
    addon(
        &root,
        "p3",
        "schema = 1\n\n[addon]\nid = \"p3\"\nname = \"P3\"\nversion = \"1.0.0\"\nkind = \"content\"\nengine = \">=0.1\"\n\n[dependencies]\nrequired = [\"p1\"]\n\n[[content]]\npath = \"content\"\n",
        &[("content/a.txt", "a")],
    );
    let permutations: [[&str; 3]; 6] = [
        ["p1", "p2", "p3"],
        ["p1", "p3", "p2"],
        ["p2", "p1", "p3"],
        ["p2", "p3", "p1"],
        ["p3", "p1", "p2"],
        ["p3", "p2", "p1"],
    ];
    for order in permutations {
        let disc = discovery(&root, profile(&root, &order));
        let res: Resolution = gwe_addon::resolve(&disc);
        for id in ["p1", "p2", "p3"] {
            assert_eq!(
                res.get(id).unwrap().state.name(),
                "failed",
                "{order:?} {id}: {:?}",
                res.diagnostics
            );
        }
        assert!(res.order().is_empty());
        let cycle = res
            .diagnostics
            .iter()
            .find(|d| d.code == codes::RESOLVE_CYCLE)
            .expect("cycle diagnostic");
        assert!(cycle.message.contains("p1") && cycle.message.contains("p2"));
    }
}

#[test]
fn profile_conflict_rule_records_winner_and_reason() {
    let root = temp_dir("conflict_rule");
    addon(
        &root,
        "conflict_a",
        "schema = 1\n\n[addon]\nid = \"conflict_a\"\nname = \"A\"\nversion = \"1.0.0\"\nkind = \"content\"\nengine = \">=0.1\"\n\n[dependencies]\nconflicts = [\"conflict_b\"]\n\n[[content]]\npath = \"content\"\n",
        &[("content/a.txt", "a")],
    );
    addon(
        &root,
        "conflict_b",
        "schema = 1\n\n[addon]\nid = \"conflict_b\"\nname = \"B\"\nversion = \"1.0.0\"\nkind = \"content\"\nengine = \">=0.1\"\n\n[[content]]\npath = \"content\"\n",
        &[("content/a.txt", "a")],
    );
    let mut prof = profile(&root, &["conflict_a", "conflict_b"]);
    prof.conflicts
        .insert("pair:conflict_b".to_string(), "conflict_a".to_string());
    let disc = discovery(&root, prof);
    let res = gwe_addon::resolve(&disc);
    assert_eq!(res.conflicts.len(), 1);
    let conflict = &res.conflicts[0];
    assert_eq!(conflict.rule.as_deref(), Some("pair:conflict_b = conflict_a"));
    assert_eq!(
        conflict.winner.as_ref().map(AddonId::as_str),
        Some("conflict_a")
    );
    assert!(conflict.message.contains("selects winner 'conflict_a'"));
    assert_eq!(res.get("conflict_a").unwrap().state.name(), "active");
    assert_eq!(res.get("conflict_b").unwrap().state.name(), "active");

    // Unknown pack in profile is reported as a warning.
    let mut prof = profile(&root, &["conflict_a"]);
    prof.pack = Some("missing_pack".to_string());
    let disc = discovery(&root, prof);
    let res = gwe_addon::resolve(&disc);
    assert!(has_code(&res.diagnostics, codes::PROFILE_PACK_MISSING));
    assert_eq!(res.pack, None);
}

#[test]
fn patch_rank_wins_over_manifest_priority_and_order_is_scoped_to_addon() {
    let root = temp_dir("patch_rank");
    addon(
        &root,
        "a",
        "schema = 1\n\n[addon]\nid = \"a\"\nname = \"A\"\nversion = \"1.0.0\"\nkind = \"content\"\nengine = \">=0.1\"\n\n[[content]]\npath = \"content\"\n",
        &[
            ("content/a.txt", "a"),
            (
                "patches/x.patch.toml",
                "[[patch]]\ntarget = \"items:k.cost\"\nset = 11\n",
            ),
        ],
    );
    addon(
        &root,
        "b",
        "schema = 1\n\n[addon]\nid = \"b\"\nname = \"B\"\nversion = \"1.0.0\"\nkind = \"content\"\nengine = \">=0.1\"\n\n[dependencies]\nrequired = [\"a\"]\n\n[[content]]\npath = \"content\"\n",
        &[
            ("content/b.txt", "b"),
            (
                "patches/x.patch.toml",
                "[[patch]]\ntarget = \"items:k.cost\"\nset = 22\n",
            ),
        ],
    );
    let prof = with_priority(&root, &[("b", 0), ("a", 100)]);
    let disc = discovery(&root, prof);
    let res = gwe_addon::resolve(&disc);
    let order: Vec<&str> = res.order().iter().map(AddonId::as_str).collect();
    assert_eq!(order, vec!["a", "b"], "{:?}", res.diagnostics);
    assert_eq!(res.rank_of("a"), Some(0));
    assert_eq!(res.rank_of("b"), Some(1));

    let mut layer = PatchLayer::new();
    for addon in res.active() {
        let collection = load_addon_patches(&addon.dir);
        assert!(collection.is_valid(), "{:?}", collection.diagnostics);
        extend_patch_layer(
            &mut layer,
            addon.id.as_ref().unwrap(),
            addon.rank.unwrap(),
            addon.priority,
            &collection.patches,
        );
    }
    let mut value = Value::map([("cost", Value::Int(0))]);
    let report = layer
        .apply_record_unconditional("items", "k", &mut value)
        .unwrap();
    assert_eq!(report.applied, 2);
    assert_eq!(
        value.get("cost"),
        Some(&Value::Int(22)),
        "higher rank (b) must win the data conflict, not priority twice"
    );
    assert_eq!(
        report.trace.owners.last(),
        Some(&gwe_registry::Owner::addon(AddonId::parse("b").unwrap()))
    );

    // Explicit patch `order` only orders patches inside its own addon layer.
    let root = temp_dir("patch_order_scope");
    addon(
        &root,
        "x",
        "schema = 1\n\n[addon]\nid = \"x\"\nname = \"X\"\nversion = \"1.0.0\"\nkind = \"content\"\nengine = \">=0.1\"\n\n[[content]]\npath = \"content\"\n",
        &[
            ("content/x.txt", "x"),
            (
                "patches/x.patch.toml",
                "[[patch]]\ntarget = \"items:k.cost\"\nset = 1\norder = 50\n",
            ),
        ],
    );
    addon(
        &root,
        "y",
        "schema = 1\n\n[addon]\nid = \"y\"\nname = \"Y\"\nversion = \"1.0.0\"\nkind = \"content\"\nengine = \">=0.1\"\n\n[[content]]\npath = \"content\"\n",
        &[
            ("content/y.txt", "y"),
            (
                "patches/y.patch.toml",
                "[[patch]]\ntarget = \"items:k.cost\"\nset = 2\n",
            ),
        ],
    );
    let disc = discovery(&root, profile(&root, &["x", "y"]));
    let res = gwe_addon::resolve(&disc);
    let mut layer = PatchLayer::new();
    for addon in res.active() {
        let collection = load_addon_patches(&addon.dir);
        extend_patch_layer(
            &mut layer,
            addon.id.as_ref().unwrap(),
            addon.rank.unwrap(),
            addon.priority,
            &collection.patches,
        );
    }
    let mut value = Value::map([("cost", Value::Int(0))]);
    layer
        .apply_record_unconditional("items", "k", &mut value)
        .unwrap();
    assert_eq!(
        value.get("cost"),
        Some(&Value::Int(2)),
        "higher-rank addon must win even when a lower-rank addon sets a large order"
    );
}

#[test]
fn lock_schema2_tracks_manifest_semantics_comments_entry_and_side() {
    let root = temp_dir("lock_v2");
    let manifest = "schema = 1\n\n[addon]\nid = \"pkg\"\nname = \"Pkg\"\nversion = \"1.0.0\"\nkind = \"script\"\nengine = \">=0.1\"\napi_min = \"1.0.0\"\n\n[lua]\nentry = \"pkg_main\"\n\n[[content]]\npath = \"content\"\n";
    let dir = addon(
        &root,
        "pkg",
        manifest,
        &[
            ("content/a.txt", "a"),
            ("scripts/pkg_main.lua", "-- main"),
            ("scripts/pkg_alt.lua", "-- alt"),
        ],
    );
    let disc = discovery(&root, profile(&root, &["pkg"]));
    let res = gwe_addon::resolve(&disc);
    assert!(Admission::evaluate(&disc, &res).is_ok(), "{:?}", res.diagnostics);
    let lock = Lock::from_resolution(&res).unwrap();
    let text = lock.to_toml_string();
    assert!(text.starts_with("schema = 2\n"));
    assert!(text.contains("manifest_hash = \""));
    assert!(text.contains("side = \"shared\""));
    assert_eq!(
        lock.addons[0].manifest_hash.len(),
        64,
        "manifest hash must be recorded separately"
    );
    let parsed = Lock::parse_str(&text).unwrap();
    assert_eq!(parsed, lock);
    assert!(parsed.verify(&res).unwrap().is_ok());

    // TOML comments/whitespace do not change the semantic hash.
    write(
        &dir.join("addon.toml"),
        &format!("# comment\n\n{manifest}\n# trailing comment\n"),
    );
    let disc = discovery(&root, profile(&root, &["pkg"]));
    let res = gwe_addon::resolve(&disc);
    let diffs = lock.verify(&res).unwrap().diffs;
    assert!(diffs.is_empty(), "{diffs:?}");
    // The raw package hash ignores addon.toml, so only manifest_hash catches entry changes.
    let content_before = lock.addons[0].content_hash.clone();

    // Changing `lua.entry` only (same files) used to pass verification.
    write(
        &dir.join("addon.toml"),
        &manifest.replace("entry = \"pkg_main\"", "entry = \"pkg_alt\""),
    );
    let disc = discovery(&root, profile(&root, &["pkg"]));
    let res = gwe_addon::resolve(&disc);
    let new_lock = Lock::from_resolution(&res).unwrap();
    assert_eq!(
        new_lock.addons[0].content_hash, content_before,
        "package bytes (excluding addon.toml) are unchanged"
    );
    assert_ne!(new_lock.addons[0].manifest_hash, lock.addons[0].manifest_hash);
    let diffs = lock.verify(&res).unwrap().diffs;
    assert!(
        diffs
            .iter()
            .any(|d| matches!(d, LockDiff::ManifestHash { id, .. } if id == "pkg")),
        "{diffs:?}"
    );
    assert!(
        diffs
            .iter()
            .any(|d| matches!(d, LockDiff::LuaEntry { id, .. } if id == "pkg")),
        "{diffs:?}"
    );

    // Changing `sides` is detected as well.
    write(
        &dir.join("addon.toml"),
        &manifest
            .replace("entry = \"pkg_main\"", "entry = \"pkg_alt\"")
            .replace("engine = \">=0.1\"", "engine = \">=0.1\"\nsides = \"client\""),
    );
    let disc = discovery(&root, profile(&root, &["pkg"]));
    let res = gwe_addon::resolve(&disc);
    let diffs = lock.verify(&res).unwrap().diffs;
    assert!(
        diffs
            .iter()
            .any(|d| matches!(d, LockDiff::Side { id, .. } if id == "pkg")),
        "{diffs:?}"
    );
}

#[test]
fn lock_schema2_detects_rank_winner_change_and_legacy_schema_requires_recreate() {
    let root = temp_dir("lock_rank");
    for id in ["x", "y"] {
        addon(
            &root,
            id,
            &format!(
                "schema = 1\n\n[addon]\nid = \"{id}\"\nname = \"{id}\"\nversion = \"1.0.0\"\nkind = \"content\"\nengine = \">=0.1\"\n\n[[content]]\npath = \"content\"\n"
            ),
            &[("content/a.txt", id)],
        );
    }
    let disc = discovery(&root, profile(&root, &["x", "y"]));
    let res = gwe_addon::resolve(&disc);
    let lock = Lock::from_resolution(&res).unwrap();
    assert_eq!(
        lock.addons.iter().map(|e| e.id.as_str()).collect::<Vec<_>>(),
        vec!["x", "y"]
    );
    // Swapping profile order changes the collision winner (ranks swap).
    let disc = discovery(&root, profile(&root, &["y", "x"]));
    let res_swapped = gwe_addon::resolve(&disc);
    let diffs = lock.verify(&res_swapped).unwrap().diffs;
    assert!(
        diffs.iter().filter(|d| matches!(d, LockDiff::Rank { .. })).count() == 2,
        "{diffs:?}"
    );
    assert!(!lock.verify(&res_swapped).unwrap().is_ok());

    // Legacy schema 1 is parsed for diagnostics but never verifies as complete.
    let legacy_text = format!(
        "schema = 1\n\n[[addon]]\nid = \"x\"\nversion = \"1.0.0\"\nrank = 0\ncontent_hash = \"{}\"\n\n[[addon]]\nid = \"y\"\nversion = \"1.0.0\"\nrank = 1\ncontent_hash = \"{}\"\n",
        lock.addons[0].content_hash, lock.addons[1].content_hash
    );
    let legacy = Lock::parse_str(&legacy_text).unwrap();
    assert_eq!(legacy.schema, 1);
    assert!(legacy.addons.iter().all(|e| e.manifest_hash.is_empty()));
    let verification = legacy.verify(&res).unwrap();
    assert!(!verification.is_ok());
    assert!(matches!(
        verification.diffs.first(),
        Some(LockDiff::LegacySchema { found: 1, expected: 2 })
    ));
    let rendered = verification.diffs[0].to_string();
    assert!(rendered.contains("recreate"), "{rendered}");
    // Recreating the lock writes schema 2 and verifies cleanly.
    let dir = temp_dir("lock_legacy_write");
    let path = dir.join("addon.lock");
    let written = write_lock(&path, &res).unwrap();
    assert_eq!(written.schema, 2);
    assert!(gwe_addon::verify_lock(&path, &res).unwrap().is_ok());
}

#[test]
fn lock_schema2_records_target_pack_slots_and_native_fingerprint() {
    let root = temp_dir("lock_target");
    addon(
        &root,
        "pack_demo",
        "schema = 1\n\n[addon]\nid = \"pack_demo\"\nname = \"Pack\"\nversion = \"1.0.0\"\nkind = \"content\"\nengine = \">=0.1\"\n\n[[content]]\npath = \"content\"\n",
        &[("content/p.txt", "p")],
    );
    let plugin_dir = addon(
        &root,
        "native_demo",
        "schema = 1\n\n[addon]\nid = \"native_demo\"\nname = \"Native\"\nversion = \"1.0.0\"\nkind = \"library\"\nengine = \">=0.1\"\napi_min = \"1.0.0\"\n\n[plugin]\nname = \"native_demo\"\nabi = 1\nrequired = true\n\n[[content]]\npath = \"content\"\n",
        &[
            ("content/n.txt", "n"),
            ("native/windows/x64/native_demo.dll", "dll-v1"),
        ],
    );
    let mut prof = profile(&root, &["pack_demo", "native_demo"]);
    prof.pack = Some("pack_demo".to_string());
    prof.slots.insert("world".to_string(), "pack_demo".to_string());
    let disc = discovery(&root, prof);
    let t = target(Os::Windows, Arch::X64, Side::Client, Trust::Local);
    let res = gwe_addon::resolve_for_target(&disc, &t);
    assert!(Admission::evaluate(&disc, &res).is_ok(), "{:?}", res.diagnostics);
    let lock = Lock::from_resolution(&res).unwrap();
    let text = lock.to_toml_string();
    assert!(text.contains("[target]"), "{text}");
    assert!(text.contains("os = \"windows\""));
    assert!(text.contains("pack = \"pack_demo\""));
    assert!(text.contains("[slots]"), "{text}");
    assert!(text.contains("plugin_library = \"native/windows/x64/native_demo.dll\""));
    let native = lock
        .addons
        .iter()
        .find(|e| e.id.as_str() == "native_demo")
        .unwrap();
    assert_eq!(native.native_hash.as_ref().map(String::len), Some(64));
    let parsed = Lock::parse_str(&text).unwrap();
    assert_eq!(parsed, lock);
    assert!(parsed.verify(&res).unwrap().is_ok());

    // Local native bytes are fingerprinted separately from the package hash.
    write(&plugin_dir.join("native/windows/x64/native_demo.dll"), "dll-v2");
    let disc = discovery(&root, profile(&root, &["pack_demo", "native_demo"]));
    let res2 = gwe_addon::resolve_for_target(&disc, &t);
    let diffs = lock.verify(&res2).unwrap().diffs;
    assert!(
        diffs
            .iter()
            .any(|d| matches!(d, LockDiff::NativeHash { id, .. } if id == "native_demo")),
        "{diffs:?}"
    );
    assert!(
        diffs
            .iter()
            .any(|d| matches!(d, LockDiff::ContentHash { id, .. } if id == "native_demo")),
        "{diffs:?}"
    );

    // A target lock verified against a graph-only resolution is not accepted.
    let res_plain = gwe_addon::resolve(&disc);
    let diffs = lock.verify(&res_plain).unwrap().diffs;
    assert!(
        diffs.iter().any(|d| matches!(d, LockDiff::Target { .. })),
        "{diffs:?}"
    );
    let _ = plugin_dir;
}
