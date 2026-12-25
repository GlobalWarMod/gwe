//! Legacy GW LTX parser on real configs (read-only, skipped when absent) and
//! tolerant-parsing edge cases on a fixture.

use std::path::Path;

use gwe_items::attachment::*;

/// Real GlobalWar root (`<game>` with `gamedata/`); tests skip when absent.
const REAL_ROOT: &str = r"C:\Games\stalker\GW\GlobalWar";

fn real_root() -> Option<&'static Path> {
    let path = Path::new(REAL_ROOT);
    if path.join("gamedata/configs/weapons").is_dir() {
        Some(path)
    } else {
        eprintln!("skip: no real configs at {REAL_ROOT}");
        None
    }
}

fn picatinny_scope(parsed: &ParsedAttachments) -> Option<&AttachmentDef> {
    parsed.attachments.iter().find(|d| {
        d.mount == MOUNT_PICATINNY
            && d.scope.as_ref().is_some_and(|s| s.has_scope_texture)
            && d.kind.is_scope_like()
            && d.legacy.source == LegacySource::AttachmentSystem
    })
}

#[test]
fn real_configs_parse_coverage() {
    let Some(root) = real_root() else { return };
    let parsed = ParsedAttachments::load(root);
    let s = &parsed.stats;
    eprintln!(
        "GW coverage: files={} sections={} addons={} old_addons={} weapons={} new_system_weapons={} legacy_weapons={} root_sockets={} nested_sockets={} defaults={} whitelists={} required={} scopes={} lasers={} ort={} inverted={} groups={} warnings={} load_ms={:.1}",
        s.files,
        s.sections_scanned,
        s.addon_sections,
        s.old_scheme_addons,
        s.weapon_sections,
        s.attachment_system_weapons,
        s.legacy_weapons,
        s.root_sockets,
        s.nested_sockets,
        s.defaults,
        s.whitelists,
        s.required_slots,
        s.scopes,
        s.lasers,
        s.with_ort,
        s.inverted,
        s.conflict_groups,
        s.warnings,
        s.load_ms
    );
    for w in parsed.warnings.iter().take(10) {
        eprintln!("  warning: {w}");
    }
    assert!(s.files > 100, "files {}", s.files);
    assert!(s.addon_sections > 150, "addon sections {}", s.addon_sections);
    assert!(s.old_scheme_addons > 5, "old scheme {}", s.old_scheme_addons);
    assert!(s.weapon_sections > 100, "weapon sections {}", s.weapon_sections);
    assert!(s.attachment_system_weapons > 100, "new system weapons {}", s.attachment_system_weapons);
    assert!(s.root_sockets > 500, "root sockets {}", s.root_sockets);
    assert!(s.defaults > 50, "defaults {}", s.defaults);
    assert!(s.whitelists >= 4, "whitelists {}", s.whitelists);
    assert!(s.required_slots > 50, "required slots {}", s.required_slots);
    assert!(s.scopes > 30, "scopes {}", s.scopes);
    assert_eq!(s.conflict_groups, 1, "GW uses a single conflict group");
    assert!(s.warnings < 64, "too many warnings: {}", s.warnings);

    // New-system addon with conflict zone (Groza upper).
    let upper = parsed.attachment("atch_groza_upper").expect("atch_groza_upper");
    assert_eq!(upper.mount, "legacy_133");
    assert_eq!(upper.provides, vec!["legacy_134".to_owned()]);
    assert_eq!(upper.occupy_groups, vec!["groza_upper_handle_space".to_owned()]);
    assert_eq!(upper.kind, AddonKind::Attachment);
    assert_eq!(upper.cost, 600);
    assert!((upper.weight - 0.15).abs() < 1e-6);
    assert_eq!(upper.legacy.source, LegacySource::AttachmentSystem);

    // Container with a slot-level conflict override.
    let cev2 = parsed.attachment("atch_groza_cev_up_2").expect("atch_groza_cev_up_2");
    let slot1 = cev2.nested_socket("slot_1").expect("slot_1 override");
    assert_eq!(slot1.mount, MOUNT_PICATINNY);
    assert_eq!(slot1.conflict.conflict_groups, Some(vec!["groza_upper_handle_space".to_owned()]));
    assert_eq!(slot1.conflict.conflict_mode, Some(ConflictMode::Detach));

    // Nested socket types from `slot_<N>` keys.
    let barrel = parsed.attachment("atch_ks23_barrel_1").expect("atch_ks23_barrel_1");
    assert_eq!(barrel.nested_socket("slot_1").unwrap().mount, "legacy_149");
    assert_eq!(barrel.nested_socket("slot_2").unwrap().mount, "legacy_501");
    assert_eq!(barrel.provides, vec!["legacy_149".to_owned()]);

    // `has_ort` + `visual_right`.
    let plnk = parsed.attachment("plnk_1").expect("plnk_1");
    assert!(plnk.has_ort);
    assert!(plnk.visual_right.is_some());

    // Old scheme addons.
    let old_scope = parsed.attachment("wpn_addon_scope").expect("wpn_addon_scope");
    assert_eq!(old_scope.mount, MOUNT_LEGACY_SCOPE);
    assert_eq!(old_scope.legacy.source, LegacySource::OldScheme);
    assert_eq!(old_scope.legacy.raw_slot_type, Some(34463));
    assert!(old_scope.legacy.raw_slot_type_truncated);
    let old_sil = parsed.attachment("wpn_sil_9mm").expect("wpn_sil_9mm");
    assert_eq!(old_sil.mount, MOUNT_LEGACY_SILENCER);

    // RU-556: two-bone magazine socket, world offset, whitelist, defaults, adjust.
    let ru = parsed.weapon("wpn_m4_ru556").expect("wpn_m4_ru556");
    assert!(ru.use_attachment_system);
    let mag = ru.socket("slot_mag").expect("slot_mag");
    assert_eq!(mag.mount, "legacy_92");
    assert_eq!(mag.bone.as_deref(), Some("magazine"));
    assert_eq!(mag.second_bone.as_ref().unwrap().bone, "magazine2");
    assert_eq!(mag.second_bone.as_ref().unwrap().offset.pos, [0.0141174, 0.004160, 0.024961]);
    let world = mag.world.expect("slot_mag world");
    assert!((world.pos[0] + 0.010000).abs() < 1e-6);
    assert!(mag.required);
    assert_eq!(mag.whitelist.as_ref().unwrap().len(), 6);
    assert_eq!(
        ru.socket("slot_tac_grip").unwrap().mount,
        "legacy_200",
        "slot_tac_grip offset type 200"
    );
    assert!(ru.socket("slot_tac_grip").unwrap().required);
    assert!(ru.defaults.iter().any(|d| d.key() == "slot_mag" && d.section == "atch_552_mag_20_1"));
    assert!(ru.defaults.iter().any(|d| d.root_socket() == "slot_tac_grip"));
    let adjust = ru.add_adjust("atch_hk416_mag_30_1").expect("adjust");
    assert_eq!(adjust.scale, Some(1.25));
    assert_eq!(adjust.offset, Some([0.003, 0.0, -0.0115]));
    assert!(adjust.offset_allowed, "whitelisted addon offset");
    assert_eq!(ru.world_offset.map(|v| v[3]), Some(0.0));
    assert_eq!(ru.legacy_weapon.scopes.as_deref(), Some("wpn_addon_scope"));
    assert_eq!(ru.legacy_weapon.silencer_name.as_deref(), Some("wpn_sil_nato"));
    // With use_attachment_system the old scope socket is not created, the old
    // silencer socket is (WP_SILEN stays on the old scheme).
    assert!(ru.socket("scope").is_none());
    assert!(ru.socket("silencer").is_some());
    assert_eq!(ru.socket("silencer").unwrap().mount, MOUNT_LEGACY_SILENCER);

    // Groza named/numbered sockets.
    let groza = parsed.weapon("wpn_groza").expect("wpn_groza");
    assert_eq!(
        groza.sockets.iter().map(|s| s.id.as_str()).take(4).collect::<Vec<_>>(),
        vec!["slot_1", "slot_2", "slot_3", "silencer"]
    );
    assert_eq!(groza.socket("slot_1").unwrap().bone.as_deref(), Some("addon_1"));
    assert!(groza.socket("slot_2").unwrap().required);
    assert!(groza.socket("slot_3").unwrap().required);
    assert!(!groza.socket("slot_1").unwrap().required);
    assert_eq!(groza.defaults.len(), 3);
    assert!(picatinny_scope(&parsed).is_some(), "GW has picatinny scopes");
}

#[test]
fn real_configs_registries_and_validate() {
    let Some(root) = real_root() else { return };
    let regs = AttachmentRegistries::from_configs(root);
    let counts = regs.counts();
    eprintln!("GW registries: {counts:?}");
    assert!(counts.attachments > 150);
    assert!(counts.weapon_sections > 100);
    assert!(counts.policies == 4);
    assert!(counts.mounts > 20, "builtins + legacy codes: {}", counts.mounts);
    assert_eq!(counts.hud_attach, counts.attachments);
    assert_eq!(counts.conflict_groups, 1);
    let diagnostics = regs.validate();
    eprintln!("GW validate diagnostics: {}", diagnostics.len());
    for line in diagnostics.iter().take(12) {
        eprintln!("  {line}");
    }
    assert!(diagnostics.len() < 40, "unexpected amount of config diagnostics");
    assert!(regs.accepts("picatinny", "weaver"));
    assert!(regs.accepts("legacy_133", "legacy_133"));
    let hub = gwe_registry::RegistryHub::new();
    let handle = regs.into_hub(&hub).unwrap();
    assert_eq!(handle.read().counts().weapon_sections, counts.weapon_sections);
}

#[test]
fn real_groza_conflict_flow() {
    let Some(root) = real_root() else { return };
    let parsed = ParsedAttachments::load(root);
    let regs = AttachmentRegistries::from_parsed(&parsed);
    let Some(scope) = picatinny_scope(&parsed).map(|d| d.section.clone()) else {
        panic!("no picatinny scope in GW configs");
    };
    let mut tree = AttachmentTree::new();
    let report = spawn_defaults(&regs, "wpn_groza", &mut tree);
    assert!(report.warnings.is_empty(), "{:?}", report.warnings);
    let upper = tree.find("atch_groza_upper").expect("upper default").id;
    let cev1 = tree.find("atch_groza_cev_up_1").expect("cev default").id;
    let grip = tree.find("atch_groza_grip_1").expect("grip default").id;
    assert_eq!(tree.node(grip).unwrap().parent, None);
    assert_eq!(tree.node(cev1).unwrap().socket, "slot_2");

    // Required slots cannot be emptied, but can be replaced.
    assert_eq!(detach(&regs, "wpn_groza", &mut tree, cev1).unwrap_err().code(), "required_socket");
    let replaced = replace(&regs, "wpn_groza", &mut tree, cev1, "atch_groza_cev_up_2", Ort::Left).unwrap();
    assert_eq!(replaced.replaced, Some(cev1));
    assert_eq!(replaced.detached.len(), 1);
    let cev2 = replaced.node;
    assert_eq!(tree.node(cev2).unwrap().socket, "slot_2");

    // Scope into the nested slot_1 of the railed handguard evicts the upper.
    let path = SocketPath::nested(cev2, "slot_1");
    let plan = can_attach(&regs, "wpn_groza", &tree, &scope, &path).unwrap();
    assert_eq!(plan.evict, vec![upper], "atch_groza_upper occupies groza_upper_handle_space");
    let outcome = attach(&regs, "wpn_groza", &mut tree, &plan).unwrap();
    assert_eq!(outcome.evicted, vec![upper]);
    assert_eq!(
        outcome.detached.iter().map(|d| d.section.as_str()).collect::<Vec<_>>(),
        vec!["atch_groza_upper"]
    );
    assert!(tree.find("atch_groza_upper").is_none());
    assert_eq!(tree.node(outcome.node).unwrap().parent, Some(cev2));
    assert!(tree.find(&scope).is_some());
    // The weapon now counts as scoped (the scope has scope_texture).
    assert!(is_scoped(&regs, "wpn_groza", &tree));
    assert_eq!(hidden_weapon_bones(&regs, "wpn_groza", &tree), vec!["wpn_scope".to_owned()]);
}

#[test]
fn real_ru556_auto_attach_and_stats() {
    let Some(root) = real_root() else { return };
    let parsed = ParsedAttachments::load(root);
    let regs = AttachmentRegistries::from_parsed(&parsed);
    let Some(scope_def) = picatinny_scope(&parsed).cloned() else {
        panic!("no picatinny scope in GW configs");
    };
    let mut state = WeaponAttachmentState::with_defaults(&regs, "wpn_m4_ru556");
    let defaults_weight = state.weight(&regs);
    assert!(defaults_weight > 0.0, "defaults have weight");
    assert!(!state.is_scoped(&regs), "mag + tac grip do not make a scope");

    let outcome = state.attach_auto(&regs, &scope_def.section, Ort::Left).unwrap();
    assert_eq!(outcome.path, SocketPath::root("slot_1"), "scope policy picks the free slot_1");
    assert!(state.is_scoped(&regs));
    let stats = state.stats(&regs);
    assert_eq!(stats.main_scope, Some(outcome.node));
    assert!((stats.weight - (defaults_weight + scope_def.weight)).abs() < 1e-4);
    assert_eq!(stats.cost.main_scope, scope_def.cost, "weapon has scopes = wpn_addon_scope");
    assert_eq!(stats.cost.total, scope_def.cost);
    assert!(stats.hidden_bones.contains(&"wpn_scope".to_owned()));
    // The old-scheme silencer socket is still usable (WP_SILEN stays legacy).
    let sil = state.attach(&regs, "wpn_sil_nato", &SocketPath::root("silencer"), Ort::Left);
    match sil {
        Ok(out) => {
            assert_eq!(out.path, SocketPath::root("silencer"));
            let cost = state.cost(&regs);
            assert!(cost.silencer > 0);
            assert_eq!(cost.total, scope_def.cost + cost.silencer);
        }
        Err(reject) => panic!("legacy silencer socket rejected: {reject}"),
    }
}

#[test]
fn malformed_and_cancelled_lines_are_tolerated() {
    let text = r#"
[addon]
class = WP_SCOPE

[scope_x]:addon
visual = dynamics\scope_x
addon_type = base_scope
slot_type = 0
scope_texture = wpn_crosshair
inv_weight = 0.2
cost = 100

[mag_x]:addon
visual = dynamics\mag_x
addon_type = attachment
slot_type = 90
inv_weight = 0.1
cost = 50

[wpn_edge]
class = WP_AK74
use_attachment_system = true
addon_slot_1_offset = 0,0.0,0.1,0.1,0.0,0.0,0.0
addon_slot_2_offset = none
addon_slot_3_offset = 0,1,2
addon_slot_mag_offset = 90,0,0,0,0,0,0
addon_slot_mag_offset_world = 0,0,0
addon_slot_mag_offset_2 = 0,0,0,0,0,0
dont_detachable_slots = slot_mag, slot_nope
slot_1 = no_such_addon
slot_1.scope_x.slot_1 = scope_x
slot_1_addons = scope_x
"#;
    let parsed = parse_legacy_addons(&[LtxFile::parse("edge.ltx", text)]);
    let wpn = parsed.weapon("wpn_edge").expect("wpn_edge");
    // slot_2 = none cancels, slot_3 is malformed: only slot_1 and slot_mag remain.
    assert_eq!(
        wpn.sockets.iter().map(|s| s.id.as_str()).collect::<Vec<_>>(),
        vec!["slot_1", "slot_mag"]
    );
    let mag = wpn.socket("slot_mag").unwrap();
    assert!(mag.world.is_none(), "3-value _world is rejected");
    assert!(mag.second_bone.is_none(), "_2 without a second bone is ignored");
    assert!(mag.required);
    // Defaults: unknown root default and unresolved nested path are dropped.
    assert!(wpn.defaults.iter().all(|d| d.section != "no_such_addon"));
    assert_eq!(wpn.socket("slot_1").unwrap().whitelist, Some(vec!["scope_x".to_owned()]));
    // Warnings mention the malformed slot line, the unknown slot and the
    // unknown default; nothing panicked.
    let joined = parsed.warnings.join("\n");
    assert!(joined.contains("addon_slot_3_offset"), "{joined}");
    assert!(joined.contains("slot_nope"), "{joined}");
    assert!(joined.contains("no_such_addon"), "{joined}");
    assert!(joined.contains("addon_slot_mag_offset_world"), "{joined}");
    assert!(joined.contains("addon_slot_mag_offset_2"), "{joined}");
    assert!(parsed.warnings.len() <= 128);

    // Parsing a missing root is tolerant too.
    let missing = ParsedAttachments::load(Path::new(r"C:\definitely\not\here\gwe-items-test"));
    assert!(missing.attachments.is_empty());
    assert_eq!(missing.stats.warnings, 1);
    assert!(!missing.warnings.is_empty());
}
