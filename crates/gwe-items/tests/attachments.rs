//! Attachment registries, tree rules and aggregation (plan 47 §2B).
//! Synthetic LTX fixture written in the real GW config style.

use gwe_items::attachment::*;
use gwe_registry::{AddonId, Ctx, Owner, PatchOp, RegisterOutcome, RegistryHub, Value};

const FIXTURE: &str = r#"
[addon]
class = WP_SCOPE
addon_type = base_scope
inv_weight = 0.1
cost = 100

[picatinny_slot_type]:addon
slot_type = 0
provided_slot_type = 0

[weaver_slot_type]:addon
slot_type = 1

[scope_a]:addon,picatinny_slot_type
visual = dynamics\weapons\scope_a
addon_type = base_scope
slot_type = 0
scope_texture = wpn_crosshair
scope_zoom_factor = 25
scope_inertion_factor = 2
inv_weight = 0.2
cost = 880
inv_name = st_addon_scope_a

[scope_b]:addon,picatinny_slot_type
visual = dynamics\weapons\scope_b
addon_type = base_scope
slot_type = 0
scope_texture = none
scope_zoom_factor = 50
inv_weight = 0.3
cost = 1500

[weaver_scope]:addon,weaver_slot_type
visual = dynamics\weapons\weaver_scope
addon_type = base_scope
slot_type = 1
scope_texture = wpn_crosshair
inv_weight = 0.25
cost = 700

[plnk_a]:addon,picatinny_slot_type
visual = dynamics\weapons\plnk_a_left
visual_right = dynamics\weapons\plnk_a_right
addon_type = attachment
slot_type = 0
provided_slot_type = 0
has_ort = 1
inv_weight = 0.1
cost = 220

[mag_a]:addon
visual = dynamics\weapons\mag_a
addon_type = attachment
slot_type = 90
ammo_mag_size = 30
mag_type = ak
inv_weight = 0.1
cost = 495

[mag_b]:addon
visual = dynamics\weapons\mag_b
addon_type = attachment
slot_type = 90
ammo_mag_size = 45
mag_type = ak45
inv_weight = 0.15
cost = 600

[sil_a]:addon
visual = dynamics\weapons\sil_a
addon_type = silencer
slot_type = 500
inv_weight = 0.4
cost = 2750

[sil_b]:addon
visual = dynamics\weapons\sil_b
addon_type = silencer
slot_type = 500
inv_weight = 0.45
cost = 3000

[atch_upper]:addon
visual = dynamics\weapons\atch_upper
addon_type = attachment
slot_type = 133
provided_slot_type = 134
attachment_occupy_groups = handle_space
inv_weight = 0.1
cost = 600

[atch_cev]:addon
visual = dynamics\weapons\atch_cev
addon_type = attachment
slot_type = 135
provided_slot_type = 0
slot_1_conflict_groups = handle_space
slot_1_conflict_mode = detach
inv_weight = 0.1
cost = 300

[atch_cev_deny]:addon
visual = dynamics\weapons\atch_cev_deny
addon_type = attachment
slot_type = 136
provided_slot_type = 0
slot_1_conflict_groups = handle_space
slot_1_conflict_mode = deny
inv_weight = 0.1
cost = 300

[atch_ks]:addon
visual = dynamics\weapons\atch_ks
addon_type = attachment
slot_type = 149
provided_slot_type = 149
slot_1 = 149
slot_2 = 501
inv_weight = 0.1
cost = 300

[wpn_test]
class = WP_AK74
use_attachment_system = true
scopes = wpn_addon_scope
addon_slot_1_offset = 0,0.0,0.1,0.1,0.0,0.0,0.0
addon_slot_2_offset = 133,0,0,0,0,0,0
addon_slot_3_offset = 135,0,0,0,0,0,0
addon_slot_4_offset = 136,0,0,0,0,0,0
addon_slot_mag_offset = 90,0.002,0.08,-0.05,0,0,0,magazine,magazine2
addon_slot_mag_offset_2 = 0.014,0.004,0.025,0,0,0
addon_slot_mag_offset_world = -0.01,0.02,0.04,0,0,0
addon_slot_dtk_offset = 500,0,0,0,0,0,0
dont_detachable_slots = slot_mag
slot_mag = mag_a
slot_2 = atch_upper
slot_3 = atch_cev
slot_3.atch_cev.slot_1 = scope_a
slot_mag_addons = mag_a,mag_b
slot_dtk_addons = sil_a
mag_b_scale = 1.2
mag_b_offset = 0.001,0,0

[wpn_req]
class = WP_AK74
use_attachment_system = true
addon_slot_1_offset = 0,0,0,0,0,0,0
addon_slot_2_offset = 133,0,0,0,0,0,0
addon_slot_3_offset = 135,0,0,0,0,0,0
addon_slot_4_offset = 136,0,0,0,0,0,0
dont_detachable_slots = slot_2, slot_3
slot_2 = atch_upper
slot_3 = atch_cev

[old_pm]
class = WP_PM
scopes = wpn_addon_scope
scope_status = 2
scope_x = 55
scope_y = -6
silencer_name = wpn_sil_9mm
silencer_status = 2

[wpn_addon_scope]
class = WP_SCOPE
visual = dynamics\weapons\wpn_scope
scope_texture = wpn_crosshair
scope_zoom_factor = 25
slot_type = 99999
inv_weight = 0.2
cost = 880

[wpn_sil_9mm]
class = WP_SILEN
visual = dynamics\weapons\wpn_sil
addon_type = silencer
slot_type = 500
inv_weight = 0.2
cost = 440
"#;

fn parsed() -> ParsedAttachments {
    parse_legacy_addons(&[LtxFile::parse("fixture.ltx", FIXTURE)])
}

fn regs() -> AttachmentRegistries {
    AttachmentRegistries::from_parsed(&parsed())
}

fn addon() -> AddonId {
    AddonId::parse("test_addon").unwrap()
}

#[test]
fn legacy_parser_maps_fixture_fields() {
    let p = parsed();
    let s = &p.stats;
    assert_eq!(s.weapon_sections, 3, "wpn_test, wpn_req, old_pm: {:?}", p.weapons.iter().map(|w| &w.section).collect::<Vec<_>>());
    assert_eq!(s.attachment_system_weapons, 2);
    assert_eq!(s.legacy_weapons, 1);
    assert_eq!(s.addon_sections, 12);
    assert!(s.old_scheme_addons >= 2, "old {}", s.old_scheme_addons);
    assert_eq!(s.conflict_groups, 1);

    let scope_a = p.attachment("scope_a").unwrap();
    assert_eq!(scope_a.kind, AddonKind::BaseScope);
    assert_eq!(scope_a.mount, MOUNT_PICATINNY);
    assert_eq!(scope_a.provides, vec![MOUNT_PICATINNY.to_owned()]);
    assert_eq!(scope_a.weight, 0.2);
    assert_eq!(scope_a.cost, 880);
    assert_eq!(scope_a.name_id.as_deref(), Some("st_addon_scope_a"));
    let scope = scope_a.scope.as_ref().unwrap();
    assert!(scope.has_scope_texture);
    assert_eq!(scope.scope_texture.as_deref(), Some("wpn_crosshair"));
    assert_eq!(scope.zoom_factor, Some(25.0));
    assert_eq!(scope.aim_bone.as_deref(), Some("wpn_scope"));
    assert_eq!(scope.second_aim_bone.as_deref(), Some("wpn_scope_2"));
    assert!(scope_a.mods.iter().any(|m| m.stat == StatId::ZoomFactor && m.value == 25.0));
    assert!(scope_a.mods.iter().any(|m| m.stat == StatId::Weight && m.value == 0.2));

    let scope_b = p.attachment("scope_b").unwrap();
    let sb = scope_b.scope.as_ref().unwrap();
    assert!(sb.has_scope_texture, "scope_texture = none still counts");
    assert_eq!(sb.scope_texture, None);

    let plnk = p.attachment("plnk_a").unwrap();
    assert!(plnk.has_ort);
    assert_eq!(plnk.visual_right.as_deref(), Some("dynamics\\weapons\\plnk_a_right"));
    assert_eq!(plnk.kind, AddonKind::Attachment);

    let mag_a = p.attachment("mag_a").unwrap();
    assert_eq!(mag_a.mag_size, Some(30));
    assert_eq!(mag_a.mag_type.as_deref(), Some("ak"));
    assert!(mag_a.mods.iter().any(|m| m.stat == StatId::MagSize && m.value == 30.0));

    let sil_a = p.attachment("sil_a").unwrap();
    assert_eq!(sil_a.kind, AddonKind::Silencer);
    assert_eq!(sil_a.mount, "legacy_500");
    assert!(sil_a.mods.iter().any(|m| m.stat == StatId::Silence && m.value == 1.0));

    let upper = p.attachment("atch_upper").unwrap();
    assert_eq!(upper.occupy_groups, vec!["handle_space".to_owned()]);
    let cev = p.attachment("atch_cev").unwrap();
    let nested = cev.nested_socket("slot_1").unwrap();
    assert_eq!(nested.mount, MOUNT_PICATINNY, "from provided_slot_type");
    assert_eq!(nested.conflict.conflict_groups, Some(vec!["handle_space".to_owned()]));
    assert_eq!(nested.conflict.conflict_mode, Some(ConflictMode::Detach));

    let ks = p.attachment("atch_ks").unwrap();
    assert_eq!(ks.nested_socket("slot_1").unwrap().mount, "legacy_149");
    assert_eq!(ks.nested_socket("slot_2").unwrap().mount, "legacy_501");
    assert_eq!(ks.legacy.raw_nested, vec![(1, 149), (2, 501)]);

    let old_scope = p.attachment("wpn_addon_scope").unwrap();
    assert_eq!(old_scope.mount, MOUNT_LEGACY_SCOPE);
    assert_eq!(old_scope.legacy.source, LegacySource::OldScheme);
    assert_eq!(old_scope.legacy.raw_slot_type, Some(34463), "99999 truncated to u16");
    assert!(old_scope.legacy.raw_slot_type_truncated);
    let old_sil = p.attachment("wpn_sil_9mm").unwrap();
    assert_eq!(old_sil.mount, MOUNT_LEGACY_SILENCER);

    let wpn = p.weapon("wpn_test").unwrap();
    assert!(wpn.use_attachment_system);
    assert_eq!(
        wpn.sockets.iter().map(|s| s.id.as_str()).collect::<Vec<_>>(),
        vec!["slot_1", "slot_2", "slot_3", "slot_4", "slot_mag", "slot_dtk"]
    );
    let slot1 = wpn.socket("slot_1").unwrap();
    assert_eq!(slot1.mount, MOUNT_PICATINNY);
    assert_eq!(slot1.hud.pos, [0.0, 0.1, 0.1]);
    let mag = wpn.socket("slot_mag").unwrap();
    assert_eq!(mag.mount, "legacy_90");
    assert_eq!(mag.bone.as_deref(), Some("magazine"));
    assert_eq!(mag.second_bone.as_ref().unwrap().bone, "magazine2");
    assert_eq!(mag.second_bone.as_ref().unwrap().offset.pos, [0.014, 0.004, 0.025]);
    assert_eq!(mag.world.unwrap().pos, [-0.01, 0.02, 0.04]);
    assert!(mag.required);
    assert_eq!(mag.whitelist, Some(vec!["mag_a".to_owned(), "mag_b".to_owned()]));
    assert_eq!(wpn.socket("slot_dtk").unwrap().whitelist, Some(vec!["sil_a".to_owned()]));
    assert!(!wpn.socket("slot_1").unwrap().required);
    assert_eq!(wpn.defaults.len(), 4);
    assert!(wpn.defaults.iter().any(|d| d.key() == "slot_3.atch_cev.slot_1" && d.section == "scope_a"));
    assert!(wpn.defaults.iter().any(|d| d.root_socket() == "slot_mag" && d.section == "mag_a"));
    let adjust = wpn.add_adjust("mag_b").unwrap();
    assert_eq!(adjust.scale, Some(1.2));
    assert_eq!(adjust.offset, Some([0.001, 0.0, 0.0]));
    assert!(adjust.offset_allowed);
    assert!(wpn.slot_override("slot_1").is_none());

    let old = p.weapon("old_pm").unwrap();
    assert!(!old.use_attachment_system);
    assert_eq!(
        old.sockets.iter().map(|s| s.id.as_str()).collect::<Vec<_>>(),
        vec!["scope", "silencer"]
    );
    assert_eq!(old.socket("scope").unwrap().mount, MOUNT_LEGACY_SCOPE);
    assert_eq!(old.legacy_weapon.scopes.as_deref(), Some("wpn_addon_scope"));
    assert_eq!(old.legacy_weapon.silencer_name.as_deref(), Some("wpn_sil_9mm"));
    assert_eq!(old.legacy_weapon.scope_icon, Some([55, -6]));

    assert!(p.mount_types.iter().any(|m| m.id == "legacy_133"));
    assert!(p.mount_types.iter().all(|m| m.id != MOUNT_PICATINNY));
    assert!(p.conflict_groups.iter().any(|g| g.id == "handle_space"));
    assert!(p.warnings.is_empty(), "{:?}", p.warnings);
}

#[test]
fn registries_dogfood_owner_override_patch_scope_hub() {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<AttachmentRegistries>();
    let mut regs = regs();
    let counts = regs.counts();
    assert_eq!(counts.weapon_sections, 3);
    assert_eq!(counts.policies, 4);
    assert!(counts.mounts >= 9);
    assert!(counts.attachments >= 14);
    assert_eq!(counts.hud_attach, counts.attachments);
    assert_eq!(regs.owner_of("scope_a"), Some(&Owner::builtin("gwe-items")));
    assert!(regs.validate().is_empty(), "{:?}", regs.validate());

    // Mount accepts: picatinny accepts weaver.
    assert!(regs.accepts("picatinny", "weaver"));
    assert!(!regs.accepts("weaver", "picatinny"));
    assert!(regs.accepts("legacy_133", "legacy_133"));
    assert!(!regs.accepts("legacy_133", "picatinny"));

    // Addon registers an addon + mount + policy, overrides a builtin.
    let mut ctx = Ctx::addon(addon());
    let mut def = AttachmentDef::new("addon_scope");
    def.mount = MOUNT_PICATINNY.to_owned();
    def.cost = 42;
    assert_eq!(
        regs.attachments_mut().register("Addon_Scope", def.clone(), &mut ctx).unwrap(),
        RegisterOutcome::Inserted
    );
    assert!(regs.attachment("addon_scope").is_some(), "keys are lower-cased");
    let mut mount = MountTypeDef::new("dovetail_plus", "Dovetail plus").with_accepts(["dovetail"]);
    mount.legacy_code = None;
    assert_eq!(
        regs.mounts_mut().register("dovetail_plus", mount, &mut ctx).unwrap(),
        RegisterOutcome::Inserted
    );
    let policy = AutoSlotPolicy {
        id: "custom".to_owned(),
        matches: PolicyMatch::Kind(AddonKind::Silencer),
        steps: vec![PolicyStep::RootSocket("slot_dtk".to_owned())],
    };
    regs.policies_mut().push(policy, -5, &mut ctx);
    assert_eq!(regs.policies().select(regs.attachment("sil_a").unwrap()).unwrap().id, "custom");

    // Overriding a builtin records a conflict.
    let mut copy = regs.attachment("scope_a").unwrap().clone();
    copy.cost = 1;
    assert_eq!(
        regs.attachments_mut().register("scope_a", copy, &mut ctx).unwrap(),
        RegisterOutcome::ReplacedConflict
    );
    assert_eq!(regs.attachments().conflicts().len(), 1);
    assert_eq!(regs.owner_of("scope_a"), Some(&Owner::addon(addon())));

    // Registry::patch (Patchable) — merge a field, then a failing patch rolls back.
    let outcome = regs
        .attachments_mut()
        .patch("scope_a", PatchOp::Merge(Value::map([("cost", Value::Int(999))])), &mut ctx)
        .unwrap();
    assert!(!outcome.conflict, "first patch of the record");
    assert_eq!(regs.attachment("scope_a").unwrap().cost, 999);
    let err = regs
        .attachments_mut()
        .patch("scope_a", PatchOp::Merge(Value::map([("weight", Value::Str("bad".into()))])), &mut ctx);
    assert!(err.is_err());
    assert_eq!(regs.attachment("scope_a").unwrap().weight, 0.2, "rollback");
    // Mount accepts extension through a patch.
    regs.mounts_mut()
        .patch(
            "picatinny",
            PatchOp::Merge(Value::map([(
                "accepts",
                Value::List(vec![Value::Str("weaver".into()), Value::Str("dovetail".into())]),
            )])),
            &mut ctx,
        )
        .unwrap();
    assert!(regs.accepts("picatinny", "dovetail"));

    // PatchLayer projection (API-2a): patch an attachment value map.
    let mut layer = gwe_registry::PatchLayer::new();
    layer.push_with_ctx(
        gwe_registry::PatchTarget::field("attachments", "mag_a", "cost"),
        PatchOp::Set(Value::Int(777)),
        &mut ctx,
    );
    let mut value = regs.attachment_value("mag_a").unwrap();
    let report = layer.apply_record("attachments", "mag_a", &mut value, &|_| true).unwrap();
    assert_eq!(report.applied, 1);
    assert_eq!(value.get("cost").and_then(Value::as_i64), Some(777));

    // Scope cleanup removes everything the addon added; builtins stay.
    let before = regs.counts();
    let removed = regs.remove_owner(&Owner::addon(addon()));
    assert_eq!(removed.attachments, 2, "addon_scope + overridden scope_a");
    assert_eq!(removed.mounts, 1);
    assert_eq!(removed.policies, 1);
    assert!(removed.total() >= 4);
    assert!(regs.attachment("addon_scope").is_none());
    assert!(regs.attachment("mag_a").is_some());
    assert_eq!(regs.counts().mounts, before.mounts - 1);
    assert!(regs.owner_of("mag_a").unwrap().is_privileged());

    // Hub.
    let hub = RegistryHub::new();
    let handle = regs.clone().into_hub(&hub).unwrap();
    assert_eq!(handle.name(), "gwe-items.attachments");
    assert_eq!(handle.read().counts().weapon_sections, 3);
    assert!(hub.contains::<AttachmentRegistries>());
}

#[test]
fn spawn_defaults_is_deterministic_and_recursive() {
    let regs = regs();
    let mut tree = AttachmentTree::new();
    let report = spawn_defaults(&regs, "wpn_test", &mut tree);
    assert!(report.warnings.is_empty(), "{:?}", report.warnings);
    assert!(!report.already_spawned);
    let sections: Vec<(&str, Option<AttachId>, &str, bool)> = tree
        .nodes
        .iter()
        .map(|n| (n.section.as_str(), n.parent, n.socket.as_str(), n.from_defaults))
        .collect();
    assert_eq!(
        sections,
        vec![
            ("mag_a", None, "slot_mag", true),
            ("atch_upper", None, "slot_2", true),
            ("atch_cev", None, "slot_3", true),
            ("scope_a", Some(3), "slot_1", true),
        ]
    );
    assert_eq!(tree.nodes.iter().map(|n| n.id).collect::<Vec<_>>(), vec![1, 2, 3, 4]);
    assert_eq!(tree.path(4), vec![3, 4]);
    assert_eq!(tree.children_of(3), &[4]);
    assert!(tree.defaults_spawned);
    let again = spawn_defaults(&regs, "wpn_test", &mut tree);
    assert!(again.already_spawned);
    assert!(again.spawned.is_empty());
    assert_eq!(tree.len(), 4);
}

#[test]
fn attach_detach_replace_and_required_sockets() {
    let regs = regs();
    let mut tree = AttachmentTree::new();
    spawn_defaults(&regs, "wpn_test", &mut tree);

    // Auto slot for a scope: policy "scope" → free slot_1.
    let plan = auto_select_slot(&regs, "wpn_test", &tree, "scope_b", AttachOptions::player()).unwrap();
    assert_eq!(plan.path, SocketPath::root("slot_1"));
    let outcome = attach(&regs, "wpn_test", &mut tree, &plan).unwrap();
    assert_eq!(outcome.node, 5);
    assert_eq!(outcome.replaced, None);
    assert_eq!(tree.node(5).unwrap().section, "scope_b");

    // A picatinny rail accepts a weaver addon (mount accepts).
    let plan = can_attach(&regs, "wpn_test", &tree, "weaver_scope", &SocketPath::root("slot_1")).unwrap();
    assert_eq!(plan.replace, Some(5));
    assert_eq!(plan.path, SocketPath::root("slot_1"));

    // Replace in a required socket is allowed (socket never ends up empty).
    let outcome = replace(&regs, "wpn_test", &mut tree, 1, "mag_b", Ort::Left).unwrap();
    assert_eq!(outcome.replaced, Some(1));
    assert_eq!(outcome.node, 6);
    assert_eq!(outcome.detached.len(), 1);
    assert_eq!(outcome.detached[0].section, "mag_a");
    assert_eq!(tree.node(6).unwrap().section, "mag_b");
    // ... but detaching the required slot occupant is not.
    let reject = detach(&regs, "wpn_test", &mut tree, 6).unwrap_err();
    assert_eq!(reject.code(), "required_socket");
    assert!(matches!(reject, AttachReject::RequiredSocket { .. }));

    // Recursive detach: children first.
    let out = detach(&regs, "wpn_test", &mut tree, 3).unwrap();
    assert_eq!(
        out.detached.iter().map(|d| (d.id, d.section.as_str(), d.parent)).collect::<Vec<_>>(),
        vec![(4, "scope_a", Some(3)), (3, "atch_cev", None)]
    );
    assert!(tree.node(3).is_none() && tree.node(4).is_none());
    assert!(detach(&regs, "wpn_test", &mut tree, 3).unwrap_err().code() == "unknown_node");

    // Replacing with a rejected addon keeps the old one in place.
    let err = replace(&regs, "wpn_test", &mut tree, 2, "sil_a", Ort::Left).unwrap_err();
    assert_eq!(err.code(), "mount_mismatch");
    assert!(tree.node(2).is_some());
}

#[test]
fn reject_codes_are_reported() {
    let regs = regs();
    let mut tree = AttachmentTree::new();
    spawn_defaults(&regs, "wpn_test", &mut tree);

    let unknown = can_attach(&regs, "wpn_test", &tree, "nope", &SocketPath::root("slot_1")).unwrap_err();
    assert_eq!(unknown.code(), "unknown_section");
    let unknown_weapon = can_attach(&regs, "wpn_nope", &tree, "scope_b", &SocketPath::root("slot_1")).unwrap_err();
    assert_eq!(unknown_weapon.code(), "unknown_section");
    let unknown_socket = can_attach(&regs, "wpn_test", &tree, "scope_b", &SocketPath::root("slot_9")).unwrap_err();
    assert_eq!(unknown_socket.code(), "unknown_socket");
    assert_eq!(unknown_socket.to_string(), "unknown socket `slot_9`");
    let mismatch = can_attach(&regs, "wpn_test", &tree, "mag_b", &SocketPath::root("slot_1")).unwrap_err();
    assert_eq!(mismatch.code(), "mount_mismatch");
    // slot_dtk whitelist lists only sil_a.
    let not_whitelisted = can_attach(&regs, "wpn_test", &tree, "sil_b", &SocketPath::root("slot_dtk")).unwrap_err();
    assert_eq!(not_whitelisted.code(), "not_in_whitelist");
    // NPC options: occupied socket is rejected.
    let occupied = can_attach_with(
        &regs,
        "wpn_test",
        &tree,
        "mag_b",
        &SocketPath::root("slot_mag"),
        AttachOptions::npc(),
    )
    .unwrap_err();
    assert_eq!(occupied.code(), "occupied");
    // Right orientation requires has_ort.
    let ort = attach_to(&regs, "wpn_test", &mut tree, "sil_a", &SocketPath::root("slot_dtk"), Ort::Right).unwrap_err();
    assert_eq!(ort.code(), "ort_not_supported");
    let outcome = attach_to(&regs, "wpn_test", &mut tree, "plnk_a", &SocketPath::root("slot_1"), Ort::Right).unwrap();
    assert_eq!(outcome.ort, Ort::Right);
    assert_eq!(tree.node(outcome.node).unwrap().ort, Ort::Right);

    // No free socket for a second magazine (slot_mag occupied, nothing else
    // accepts legacy_90).
    let none = auto_select_slot(&regs, "wpn_test", &tree, "mag_b", AttachOptions::player()).unwrap_err();
    assert_eq!(none.code(), "no_free_socket");
}

#[test]
fn conflict_zones_detach_deny_not_detachable_and_no_evict() {
    let regs = regs();

    // 1. detach mode: scope into the nested slot_1 of atch_cev evicts
    //    atch_upper (it occupies handle_space).
    let mut tree = AttachmentTree::new();
    spawn_defaults(&regs, "wpn_test", &mut tree);
    let cev = tree.find("atch_cev").unwrap().id;
    let upper = tree.find("atch_upper").unwrap().id;
    let path = SocketPath::nested(cev, "slot_1");
    let plan = can_attach(&regs, "wpn_test", &tree, "scope_b", &path).unwrap();
    assert_eq!(plan.evict, vec![upper]);
    assert_eq!(plan.replace, Some(4), "the default scope_a sits there");
    let outcome = attach(&regs, "wpn_test", &mut tree, &plan).unwrap();
    assert_eq!(outcome.evicted, vec![upper]);
    assert_eq!(
        outcome.detached.iter().map(|d| d.section.as_str()).collect::<Vec<_>>(),
        vec!["scope_a", "atch_upper"],
        "replaced subtree first, then the evicted subtree"
    );
    assert!(tree.find("atch_upper").is_none());
    assert!(tree.find("scope_b").is_some());

    // 2. no_evict: the same attach conflicts but eviction is disabled.
    let mut tree = AttachmentTree::new();
    spawn_defaults(&regs, "wpn_test", &mut tree);
    let cev = tree.find("atch_cev").unwrap().id;
    let err = can_attach_with(
        &regs,
        "wpn_test",
        &tree,
        "scope_b",
        &SocketPath::nested(cev, "slot_1"),
        AttachOptions::no_evict(),
    )
    .unwrap_err();
    assert_eq!(err.code(), "conflict_not_allowed");

    // 3. deny mode: atch_cev_deny in slot_4 conflicts with atch_upper.
    let mut tree = AttachmentTree::new();
    spawn_defaults(&regs, "wpn_test", &mut tree);
    let deny_node = attach_to(&regs, "wpn_test", &mut tree, "atch_cev_deny", &SocketPath::root("slot_4"), Ort::Left)
        .unwrap()
        .node;
    let err = can_attach(&regs, "wpn_test", &tree, "scope_b", &SocketPath::nested(deny_node, "slot_1")).unwrap_err();
    assert_eq!(err.code(), "conflict_deny");
    match &err {
        AttachReject::ConflictDeny { groups, .. } => assert_eq!(groups, &vec!["handle_space".to_owned()]),
        other => panic!("unexpected {other:?}"),
    }
    // NPC dry check never evicts: conflict_not_allowed, deny wins over it.
    let mut tree = AttachmentTree::new();
    spawn_defaults(&regs, "wpn_test", &mut tree);
    let cev = tree.find("atch_cev").unwrap().id;
    let err = can_attach_with(
        &regs,
        "wpn_test",
        &tree,
        "scope_b",
        &SocketPath::nested(cev, "slot_1"),
        AttachOptions::npc(),
    )
    .unwrap_err();
    assert_eq!(err.code(), "occupied", "occupied wins over conflict checks");

    // 4. not detachable: atch_upper sits in the required slot_2 of wpn_req.
    let mut tree = AttachmentTree::new();
    spawn_defaults(&regs, "wpn_req", &mut tree);
    let cev = tree.find("atch_cev").unwrap().id;
    let err = can_attach(&regs, "wpn_req", &tree, "scope_b", &SocketPath::nested(cev, "slot_1")).unwrap_err();
    assert_eq!(err.code(), "conflict_not_detachable");
    match &err {
        AttachReject::ConflictNotDetachable { slots, .. } => assert_eq!(slots, &vec!["slot_2".to_owned()]),
        other => panic!("unexpected {other:?}"),
    }
}

#[test]
fn resolve_sockets_is_ordered_and_lists_nested_sockets() {
    let regs = regs();
    let mut tree = AttachmentTree::new();
    spawn_defaults(&regs, "wpn_test", &mut tree);
    let candidates = resolve_sockets(&regs, "wpn_test", &tree, "scope_b");
    let paths: Vec<String> = candidates.iter().map(|c| c.path.to_string()).collect();
    assert_eq!(
        paths,
        vec!["slot_1", "slot_2", "slot_3", "slot_4", "slot_mag", "slot_dtk", "#2/slot_1", "#3/slot_1"]
    );
    let by_path = |p: &str| candidates.iter().find(|c| c.path.to_string() == p).unwrap();
    assert!(by_path("slot_1").can_attach);
    assert_eq!(by_path("slot_2").reject.as_ref().unwrap().code(), "mount_mismatch");
    let nested_upper = by_path("#2/slot_1");
    assert_eq!(nested_upper.mount, "legacy_134");
    assert_eq!(nested_upper.depth, 1);
    assert_eq!(nested_upper.reject.as_ref().unwrap().code(), "mount_mismatch");
    let nested_cev = by_path("#3/slot_1");
    assert!(nested_cev.can_attach);
    assert_eq!(nested_cev.occupied, Some(4));
    assert_eq!(nested_cev.replace, Some(4));
    assert_eq!(nested_cev.evict, vec![2]);
    assert_eq!(nested_cev.mount, MOUNT_PICATINNY);
    assert!(resolve_sockets(&regs, "nope", &tree, "scope_b").is_empty());
}

#[test]
fn weight_cost_scoped_bones_and_mods() {
    let regs = regs();
    let mut state = WeaponAttachmentState::new("wpn_test");
    assert_eq!(state.weight(&regs), 0.0);
    assert!(!state.is_scoped(&regs));
    assert_eq!(state.cost(&regs).total, 0);

    let report = state.spawn_defaults(&regs);
    assert!(report.warnings.is_empty(), "{:?}", report.warnings);
    // mag_a 0.1 + atch_upper 0.1 + atch_cev 0.1 + scope_a 0.2
    assert!((state.weight(&regs) - 0.5).abs() < 1e-6, "{}", state.weight(&regs));
    assert!(state.is_scoped(&regs), "scope_a has scope_texture");
    let scope_node = state.find("scope_a").unwrap().id;
    let cost = state.cost(&regs);
    assert_eq!(cost.main_scope, 880);
    assert_eq!(cost.silencer, 0);
    assert_eq!(cost.fallback_scope, 0);
    assert_eq!(cost.total, 880);

    // Silencer adds its price and weight; still scoped.
    let sil = state.attach(&regs, "sil_a", &SocketPath::root("slot_dtk"), Ort::Left).unwrap();
    let cost = state.cost(&regs);
    assert_eq!(cost.silencer, 2750);
    assert_eq!(cost.total, 880 + 2750);
    assert!((state.weight(&regs) - 0.9).abs() < 1e-6);
    let stats = state.stats(&regs);
    assert_eq!(stats.main_scope, Some(scope_node));
    assert_eq!(stats.silencer, Some(sil.node));
    assert_eq!(stats.hidden_bones, vec!["wpn_scope".to_owned()]);
    assert_eq!(stats.node_count, 5);
    assert!(stats.mods.iter().any(|m| m.stat == StatId::ZoomFactor && m.value == 25.0));
    assert!(stats.mods.iter().any(|m| m.stat == StatId::Silence && m.value == 1.0));
    assert!(stats.mods.iter().any(|m| m.stat == StatId::MagSize && m.value == 30.0));
    assert!(stats.mods.iter().any(|m| m.stat == StatId::ZoomInertion && m.value == 2.0));

    // Without a scopes section the scope price is not added.
    let mut no_scopes = regs.clone();
    let mut ws = no_scopes.weapon("wpn_test").unwrap().clone();
    ws.legacy_weapon.scopes = None;
    let mut ctx = Ctx::builtin("test");
    no_scopes.sockets_mut().register("wpn_test", ws, &mut ctx).unwrap();
    assert_eq!(attachment_cost(&no_scopes, "wpn_test", &state.tree).main_scope, 0);
    assert_eq!(attachment_cost(&no_scopes, "wpn_test", &state.tree).silencer, 2750);
}

#[test]
fn state_store_tracks_items_deterministically() {
    let regs = regs();
    let mut store = AttachmentStateStore::new();
    store.ensure("item-b", "wpn_test").spawn_defaults(&regs);
    store.ensure("item-a", "wpn_test");
    assert_eq!(store.len(), 2);
    let ids: Vec<&String> = store.iter().map(|(id, _)| id).collect();
    assert_eq!(ids, vec!["item-a", "item-b"]);
    assert_eq!(store.get("item-a").unwrap().tree.len(), 0);
    assert_eq!(store.get("item-b").unwrap().tree.len(), 4);
    let with_defaults = AttachmentStateStore::with_defaults(&regs, "item-c", "wpn_test");
    assert_eq!(with_defaults.get("item-c").unwrap().tree.len(), 4);
    assert!(store.remove("item-a").is_some());
    assert_eq!(store.len(), 1);
}

#[test]
fn stale_plan_is_rejected_without_duplicating_slots() {
    let regs = regs();
    let mut tree = AttachmentTree::new();
    spawn_defaults(&regs, "wpn_test", &mut tree);
    let revision = tree.revision();
    let plan =
        auto_select_slot(&regs, "wpn_test", &tree, "scope_b", AttachOptions::player()).unwrap();
    assert_eq!(plan.weapon, "wpn_test");
    assert_eq!(plan.revision, revision);
    assert_eq!(plan.path, SocketPath::root("slot_1"));
    assert_eq!(plan.replace, None);
    let first = attach(&regs, "wpn_test", &mut tree, &plan).unwrap();
    assert_eq!(first.node, 5);
    assert!(tree.revision() > revision, "attach bumps the tree revision");
    let len_after_first = tree.len();

    // Re-applying the same plan must not put a second node on `slot_1`.
    let err = attach(&regs, "wpn_test", &mut tree, &plan).unwrap_err();
    assert_eq!(err.code(), "stale_plan");
    assert!(matches!(err, AttachReject::StalePlan { .. }));
    assert_eq!(tree.len(), len_after_first, "no duplicate node");
    assert_eq!(tree.find_all("scope_b").len(), 1);
    let occupants: Vec<_> = tree
        .nodes
        .iter()
        .filter(|n| n.parent.is_none() && n.socket == "slot_1")
        .collect();
    assert_eq!(
        occupants.len(),
        1,
        "slot_1 holds exactly one root addon"
    );

    // A plan built for another weapon is refused and changes nothing.
    let mut tree2 = AttachmentTree::new();
    spawn_defaults(&regs, "wpn_test", &mut tree2);
    let plan2 =
        auto_select_slot(&regs, "wpn_test", &tree2, "scope_b", AttachOptions::player()).unwrap();
    let len2 = tree2.len();
    let err = attach(&regs, "wpn_req", &mut tree2, &plan2).unwrap_err();
    assert_eq!(err.code(), "weapon_mismatch");
    assert_eq!(tree2.len(), len2, "nothing installed");
    // The plan still applies to its own weapon.
    let ok = attach(&regs, "wpn_test", &mut tree2, &plan2).unwrap();
    assert_eq!(ok.node, 5);

    // A plan whose parent was detached in between is refused: the subtree is
    // returned once by `detach` and never installed afterwards.
    let mut tree3 = AttachmentTree::new();
    spawn_defaults(&regs, "wpn_test", &mut tree3);
    let plan3 = can_attach(
        &regs,
        "wpn_test",
        &tree3,
        "scope_b",
        &SocketPath::nested(3, "slot_1"),
    )
    .unwrap();
    assert_eq!(plan3.replace, Some(4), "replaces the nested scope_a");
    let detached = detach(&regs, "wpn_test", &mut tree3, 3).unwrap().detached;
    let mut ids: Vec<AttachId> = detached.iter().map(|d| d.id).collect();
    ids.sort_unstable();
    assert_eq!(ids, vec![3, 4], "children returned exactly once");
    let len3 = tree3.len();
    let err = attach(&regs, "wpn_test", &mut tree3, &plan3).unwrap_err();
    assert_eq!(err.code(), "stale_plan");
    assert_eq!(tree3.len(), len3, "nothing installed");
}

#[test]
fn descendants_and_removal_on_missing_nodes_do_not_panic() {
    // Empty tree: `descendants(1)` used to panic on `remove(0)`.
    let mut empty = AttachmentTree::new();
    assert!(empty.descendants(1).is_empty());
    assert!(empty.remove_subtree(1).is_empty());
    assert_eq!(empty.revision(), 0, "refused removal is not a mutation");

    let regs = regs();
    let mut tree = AttachmentTree::new();
    spawn_defaults(&regs, "wpn_test", &mut tree);
    assert_eq!(tree.descendants(3), vec![4]);
    assert!(tree.descendants(99).is_empty());
    assert!(tree.remove_subtree(99).is_empty());

    // A restored tree with a parent/child cycle terminates instead of looping
    // forever; every node is still returned exactly once.
    let nodes = vec![
        AttachNode {
            id: 1,
            section: "scope_a".to_owned(),
            parent: Some(2),
            socket: "slot_1".to_owned(),
            ort: Ort::Left,
            children: vec![2],
            from_defaults: false,
        },
        AttachNode {
            id: 2,
            section: "scope_b".to_owned(),
            parent: Some(1),
            socket: "slot_1".to_owned(),
            ort: Ort::Left,
            children: vec![1],
            from_defaults: false,
        },
    ];
    let mut cyclic = AttachmentTree::from_nodes(nodes, false);
    assert_eq!(cyclic.descendants(1), vec![2]);
    let removed = cyclic.remove_subtree(1);
    let mut ids: Vec<AttachId> = removed.iter().map(|d| d.id).collect();
    ids.sort_unstable();
    assert_eq!(ids, vec![1, 2], "each node detached exactly once");
    assert!(cyclic.is_empty());
}
