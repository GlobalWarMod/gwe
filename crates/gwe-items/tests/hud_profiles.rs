//! HUD profiles, hand slots / measures and laser metadata: real GW config
//! coverage (read-only, skipped when absent), fixture parsing edge cases,
//! registries and rig state (plan 48, wave 2C-2).

use std::path::Path;

use gwe_items::attachment::{AttachmentRegistries, HudAttach};
use gwe_items::hud::*;
use gwe_registry::{AddonId, Ctx, Owner};

/// Real GlobalWar root (`<game>` with `gamedata/`); tests skip when absent.
const REAL_ROOT: &str = r"C:\Games\stalker\GW\GlobalWar";

fn real_root() -> Option<&'static Path> {
    let path = Path::new(REAL_ROOT);
    if path.join("gamedata/configs/creatures/actor.ltx").is_file() {
        Some(path)
    } else {
        eprintln!("skip: no real configs at {REAL_ROOT}");
        None
    }
}

fn approx(a: f32, b: f32) -> bool {
    (a - b).abs() < 1e-5
}

#[test]
fn real_configs_hud_coverage() {
    let Some(root) = real_root() else { return };
    let parsed = ParsedHud::load(root);
    let s = &parsed.stats;
    eprintln!(
        "GW hud coverage: files={} sections={} hands={} bindings={} player_hud_section={} left_refs={} weapon_hud_refs={} hud_profiles={} rigs={} measures={} hand_states={} anchors={} wide_keys={} wide_sections={} fov={} lasers={} laser_keys={} warnings={} load_ms={:.1}",
        s.files,
        s.sections_scanned,
        s.hands_profiles,
        s.hands_bindings,
        s.player_hud_section_refs,
        s.player_hud_section_left_refs,
        s.weapon_hud_refs,
        s.hud_profiles,
        s.rigs,
        s.measures_sections,
        s.hand_states,
        s.anchors,
        s.wide_16x9_keys,
        s.wide_16x9_sections,
        s.fov_keys,
        s.laser_sections,
        s.laser_keys,
        s.warnings,
        s.load_ms
    );
    for w in parsed.warnings.iter().take(10) {
        eprintln!("  warning: {w}");
    }
    assert_eq!(s.warnings, 0, "GW HUD configs must parse without warnings");
    assert!(s.files > 150, "files {}", s.files);
    assert!(s.hands_profiles > 80, "hands profiles {}", s.hands_profiles);
    assert!(s.hands_bindings > 100, "bindings {}", s.hands_bindings);
    assert!(s.player_hud_section_refs > 200, "refs {}", s.player_hud_section_refs);
    assert_eq!(s.player_hud_section_left_refs, 0, "GW has no separate left hands");
    assert!(s.weapon_hud_refs > 250, "hud refs {}", s.weapon_hud_refs);
    assert!(s.hud_profiles > 250, "hud profiles {}", s.hud_profiles);
    assert!(s.rigs > 250, "rigs {}", s.rigs);
    assert!(s.measures_sections > 250, "measures {}", s.measures_sections);
    assert!(s.hand_states > 400, "hand states {}", s.hand_states);
    assert!(s.anchors > 150, "anchors {}", s.anchors);
    assert!(s.wide_16x9_keys > 1000, "wide keys {}", s.wide_16x9_keys);
    assert!(s.wide_16x9_sections > 200, "wide sections {}", s.wide_16x9_sections);
    assert!(s.fov_keys > 80, "fov keys {}", s.fov_keys);
    assert!(s.laser_sections > 20, "laser sections {}", s.laser_sections);
    assert!(s.laser_keys > 20, "laser keys {}", s.laser_keys);

    // `[actor]` and the default hands profile.
    assert_eq!(parsed.actor_hud.as_deref(), Some("actor_hud"));
    let actor = parsed.hands_profile("actor_hud").expect("actor_hud");
    assert!(actor.is_hands());
    assert_eq!(
        actor.visual.as_deref(),
        Some("dynamics\\weapons\\wpn_hand\\wpn_hand_01")
    );
    assert_eq!(actor.anchor_for_slot(HudSlot::Right), Some("lead_gun"));
    assert_eq!(actor.anchor_for_slot(HudSlot::Left), Some("l_hand"));
    assert_eq!(actor.position, Some([-0.044, -0.156, 0.1]));
    assert_eq!(actor.orientation, Some([-0.5, 1.0, -2.0]));
    assert_eq!(actor.base, None, "[actor_hud] has no base");

    // Outfit hands profile inherits position / anchors and overrides visual.
    let no_outfit = parsed.hands_profile("actor_hud_05").expect("actor_hud_05");
    assert_eq!(
        no_outfit.visual.as_deref(),
        Some("dynamics\\weapons\\wpn_hand\\wpn_hand_no_outfit")
    );
    assert_eq!(no_outfit.base.as_deref(), Some("actor_hud"));
    assert_eq!(no_outfit.anchor_for_slot(HudSlot::Left), Some("l_hand"));
    let outfit = parsed
        .binding("outfit_novice_base")
        .expect("outfit_novice_base binding");
    assert_eq!(outfit.right.as_deref(), Some("actor_hud_05"));
    assert_eq!(outfit.left, None);

    // Groza HUD section: measures, fire/shell points, FOV modifier.
    let groza = parsed.rig("wpn_groza").expect("wpn_groza rig");
    assert_eq!(groza.hud_section.as_deref(), Some("wpn_groza_hud"));
    assert_eq!(
        groza.visual.as_deref(),
        Some("dynamics\\weapons\\wpn_groza\\wpn_groza_hud.ogf")
    );
    assert_eq!(groza.fov, None);
    assert_eq!(groza.fov_addition, Some(0.22));
    assert!(!groza.monolithic);
    assert!(!groza.laser_status);
    let aim = groza.hand_offset(HudHandState::Aim);
    assert!(approx(aim.pos[0], -0.07), "{aim:?}");
    assert!(approx(aim.pos[1], 0.0095), "{aim:?}");
    assert!(approx(aim.pos[2], -0.0465), "{aim:?}");
    let gl = groza.hand_offset(HudHandState::GrenadeLauncher);
    assert!(approx(gl.pos[0], 0.001), "{gl:?}");
    assert!(approx(groza.measures.hands_attach.pos[0], 0.011675));
    assert!(approx(groza.measures.hands_attach.pos[2], 0.1877));
    assert_eq!(groza.measures.fire_bone.as_deref(), Some("wpn_body"));
    assert_eq!(groza.measures.shell_point, [0.0, 0.0, -0.11]);
    assert_eq!(groza.measures.shell_dir, Some([0.0, 1.0, 0.0]));
    assert_eq!(groza.measures.fire_point, [0.0, 0.0049, 0.2138]);
    assert_eq!(groza.attach_place_idx, 0);
    assert_eq!(groza.zoom_hide_crosshair, Some(true));
    let profile = parsed.profile("wpn_groza_hud").expect("wpn_groza_hud");
    assert!(profile.is_weapon());
    assert!(profile.measures.as_ref().is_some_and(|m| m.has_16x9));
    assert!(profile.measures.as_ref().is_some_and(|m| !m.is_empty()));
    assert!(parsed.rig_by_hud_section("wpn_groza_hud").is_some());

    // FOV keys on real weapons.
    let ak = parsed.rig("wpn_ak74m_n").expect("wpn_ak74m_n rig");
    assert_eq!(ak.fov, Some(0.78));
    let svd = parsed.rig("wpn_svd_m1").expect("wpn_svd_m1 rig");
    assert_eq!(svd.fov, Some(0.78));
    assert_eq!(svd.fov_addition, Some(-0.2));

    // Weapon with old-scheme `laser_status = true` -> laser record.
    let butcher = parsed.laser("wpn_m4_butcher").expect("wpn_m4_butcher laser");
    assert!(butcher.enabled);
    assert_eq!(butcher.dot_bone, "dot");
    assert_eq!(butcher.color, DEFAULT_LASER_COLOR);
    assert_eq!(butcher.range, DEFAULT_LASER_RANGE);
    assert_eq!(parsed.rig("wpn_m4_butcher").unwrap().laser_status, true);

    // LSA addon (`addon_type = lsa` + visual) -> enabled laser record.
    let lsa = parsed.laser("lsa_1").expect("lsa_1 laser");
    assert!(lsa.enabled);
    assert!(lsa.is_valid());
    assert!(parsed.laser("lsa").is_none(), "lsa template has no visual");
}

#[test]
fn real_configs_hud_registries() {
    let Some(root) = real_root() else { return };
    let regs = HudRegistries::from_configs(root);
    let counts = regs.counts();
    eprintln!("GW hud registries: {counts:?}");
    assert!(counts.slot_profiles > 80);
    assert!(counts.hands_bindings > 100);
    assert!(counts.hud_profiles > 250);
    assert!(counts.rigs > 250);
    assert!(counts.lasers > 20);
    assert!(counts.anchors > 150);
    assert!(counts.measures > 250);
    assert!(counts.wide_16x9 > 200);
    let diagnostics = regs.validate();
    eprintln!("GW hud validate diagnostics: {}", diagnostics.len());
    for line in diagnostics.iter().take(12) {
        eprintln!("  {line}");
    }
    assert!(diagnostics.len() < 16, "unexpected hud diagnostics");

    // Hands resolution: actor and outfit bindings.
    let hands = regs.hands_for("outfit_novice_base", HudSlot::Right).unwrap();
    assert_eq!(hands.section, "actor_hud_05");
    assert_eq!(
        regs.hands_section_for("actor", HudSlot::Right),
        Some("actor_hud")
    );
    let left = regs.hands_for("actor", HudSlot::Left).unwrap();
    assert_eq!(left.section, "actor_hud", "left falls back to the right section");

    // Rig with hands anchors and item resolution.
    let rig = regs.rig_with_hands("wpn_groza", "actor_hud_05").unwrap();
    assert_eq!(rig.hands_section.as_deref(), Some("actor_hud_05"));
    assert_eq!(rig.anchor_for_slot(HudSlot::Right), Some("lead_gun"));
    assert_eq!(rig.anchor_for_slot(HudSlot::Left), Some("l_hand"));
    let item = regs.resolve_item("wpn_groza").unwrap();
    assert_eq!(item.hud_section.as_deref(), Some("wpn_groza_hud"));
    assert_eq!(
        item.visual.as_deref(),
        Some("dynamics\\weapons\\wpn_groza\\wpn_groza_hud.ogf")
    );
    assert!(regs.rig_by_hud_section("wpn_groza_hud").is_some());

    // Addon resolution reuses AttachmentRegistries::hud_attach.
    let attachments = AttachmentRegistries::from_configs(root);
    let addon = regs.resolve_addon(&attachments, "lsa_1").expect("lsa_1 addon");
    assert_eq!(addon.section, "lsa_1");
    assert!(addon.is_laser());
    assert!(addon.laser.as_ref().unwrap().enabled);
    assert!(addon.visual().is_some());
    assert!(regs.resolve_addon(&attachments, "nope").is_none());

    // Hub roundtrip.
    let hub = gwe_registry::RegistryHub::new();
    let handle = regs.into_hub(&hub).unwrap();
    assert_eq!(handle.read().counts().rigs, counts.rigs);
}
const FIXTURE: &str = r#"
[hud_base]
aim_hud_offset_pos = 0,0,0
aim_hud_offset_pos_16x9 = 0,0,0
aim_hud_offset_rot = 0,0,0
aim_hud_offset_rot_16x9 = 0,0,0
gl_hud_offset_pos = 0,0,0
gl_hud_offset_rot = 0,0,0

[actor_hud]
visual = dynamics\weapons\wpn_hand\wpn_hand_01
position = -0.044,-0.156,0.100
orientation = -0.5,1.0,-2.0
ancor_0 = lead_gun
ancor_1 = l_hand

[actor_hud_05]:actor_hud
visual = dynamics\weapons\wpn_hand\wpn_hand_no_outfit

[actor_hud_left]:actor_hud
visual = dynamics\weapons\wpn_hand\wpn_hand_left

[actor]
player_hud_section = actor_hud_05
player_hud_section_left = actor_hud_left

[outfit_base]
player_hud_section = actor_hud

[outfit_test]:outfit_base

[wpn_test]
class = WP_AK74
hud = wpn_test_hud
hud_fov = 0.8
weapon_hud = 0.75
hud_fov_addition_modifier = 0.1
laser_status = true

[wpn_test_hud]:hud_base
item_visual = dynamics\weapons\wpn_test\wpn_test_hud.ogf
hands_position = 0.01,-0.02,0.19
hands_position_16x9 = 0.02,-0.03,0.20
hands_orientation = 0,0,0
hands_orientation_16x9 = 0,0,0
item_position = 0.001,0.002,0.003
item_orientation = 0,0,90
aim_hud_offset_pos = -0.07,0.01,-0.05
aim_hud_offset_rot = 0,0,0
aim_hud_offset_pos_16x9 = -0.08,0.02,-0.06
aim_hud_offset_rot_16x9 = 0.1,0,0
gl_hud_offset_pos = 0.001,0,0
gl_hud_offset_rot = 0,0,0
aim_hud_correct_offset_pos = 0.001,0.002,0.003
aim_hud_correct_offset_rot = 0,0,0
aim_hud_correct_alt_offset_pos = 0.004,0.005,0.006
aim_hud_correct_alt_offset_rot = 0,0,0
lean_hud_offset_pos = 0.1,0.2,0.3
lean_hud_offset_rot = 0,0,0
lowered_hud_offset_pos = 0,0.1,0
lowered_hud_offset_pos_16x9 = 0,0.2,0
lowered_hud_offset_rot = 0,0,0
aim_hud_offset_alt_pos = -0.01,-0.02,-0.03
aim_hud_offset_alt_rot = 0,0,0
fire_bone = wpn_body
fire_point = 0,0.005,0.21
fire_bone2 = wpn_body2
fire_point2 = 0,0.006,0.31
shell_bone = wpn_body
shell_point = 0,0,-0.11
shell_dir = 0,1,0
freelook_z_offset_mul = 1.5
attach_place_idx = 1
zoom_hide_crosshair = true

[lsa_x]
visual = dynamics\weapons\addons\lsa_x.ogf
addon_type = lsa
laser_status = true
laser_color = 0,1,0,1
laser_range = 120
laser_beam = true
laser_glow_texture = glow\glow_torch_green
laser_glow_radius = 0.2
laser_brightness = 2.5
laser_min_pixels = 1.5
laser_max_pixels = 32
laser_attenuation = 0.5
laser_dot_bone = Dot_Main
laser_future_key = 42
"#;

fn fixture_parsed(widescreen: bool) -> ParsedHud {
    let file = gwe_items::attachment::LtxFile::parse("fixture.ltx", FIXTURE);
    ParsedHud::parse_files_with(&[file], widescreen)
}

#[test]
fn fixture_profiles_bindings_and_measures() {
    let wide = fixture_parsed(true);
    assert_eq!(wide.warnings, Vec::<String>::new());
    assert_eq!(wide.actor_hud.as_deref(), Some("actor_hud_05"));
    assert_eq!(wide.stats.hands_profiles, 3);
    assert_eq!(wide.stats.hud_profiles, 1);
    assert_eq!(wide.stats.rigs, 1);
    assert_eq!(wide.stats.weapon_hud_refs, 1);
    assert_eq!(wide.stats.hands_bindings, 3);
    assert_eq!(wide.stats.player_hud_section_refs, 3);
    assert_eq!(wide.stats.player_hud_section_left_refs, 1);
    assert!(wide.stats.wide_16x9_keys > 0);
    assert_eq!(wide.stats.wide_16x9_sections, 1);

    // Hands: own and inherited keys.
    let base = wide.hands_profile("actor_hud").expect("actor_hud");
    assert_eq!(base.anchor_for_slot(HudSlot::Right), Some("lead_gun"));
    assert_eq!(base.anchor_for_slot(HudSlot::Left), Some("l_hand"));
    assert_eq!(base.anchor_count(), 2);
    assert_eq!(base.position, Some([-0.044, -0.156, 0.1]));
    let no_outfit = wide.hands_profile("actor_hud_05").expect("actor_hud_05");
    assert_eq!(
        no_outfit.visual.as_deref(),
        Some("dynamics\\weapons\\wpn_hand\\wpn_hand_no_outfit")
    );
    assert_eq!(no_outfit.position, Some([-0.044, -0.156, 0.1]));
    assert_eq!(no_outfit.anchor_for_slot(HudSlot::Left), Some("l_hand"));
    assert_eq!(no_outfit.base.as_deref(), Some("actor_hud"));

    // Bindings: actor has separate left section; outfit inherits the base.
    let actor = wide.binding("actor").expect("actor binding");
    assert_eq!(actor.right.as_deref(), Some("actor_hud_05"));
    assert_eq!(actor.left.as_deref(), Some("actor_hud_left"));
    assert_eq!(actor.section_for(HudSlot::Left), Some("actor_hud_left"));
    let outfit = wide.binding("outfit_test").expect("outfit binding");
    assert_eq!(outfit.right.as_deref(), Some("actor_hud"));
    assert_eq!(outfit.left, None);

    // Widescreen measures: `_16x9` variants selected.
    let rig = wide.rig("wpn_test").expect("wpn_test rig");
    assert_eq!(rig.hud_section.as_deref(), Some("wpn_test_hud"));
    assert_eq!(rig.visual.as_deref(), Some("dynamics\\weapons\\wpn_test\\wpn_test_hud.ogf"));
    assert_eq!(rig.fov, Some(0.8));
    assert_eq!(rig.weapon_hud, Some(0.75));
    assert_eq!(rig.fov_addition, Some(0.1));
    assert!(rig.laser_status);
    assert_eq!(rig.attach_place_idx, 1);
    assert_eq!(rig.zoom_hide_crosshair, Some(true));
    let m = &rig.measures;
    assert!(m.widescreen);
    assert!(m.has_16x9);
    assert_eq!(m.hands_attach.pos, [0.02, -0.03, 0.2]);
    assert_eq!(m.hands_attach.rot, [0.0, 0.0, 0.0]);
    assert_eq!(m.item_attach.pos, [0.001, 0.002, 0.003]);
    assert_eq!(m.item_attach.rot, [0.0, 0.0, 90.0]);
    assert_eq!(m.hand_offset_pos(HudHandState::Aim), [-0.08, 0.02, -0.06]);
    assert_eq!(m.hand_offset_rot(HudHandState::Aim), [0.1, 0.0, 0.0]);
    assert_eq!(m.hand_offset_pos(HudHandState::GrenadeLauncher), [0.001, 0.0, 0.0]);
    assert_eq!(m.hand_offset(HudHandState::Correct).pos, [0.001, 0.002, 0.003]);
    assert_eq!(m.hand_offset(HudHandState::AltCorrect).pos, [0.004, 0.005, 0.006]);
    assert_eq!(m.alt_aim_offset.unwrap().pos, [-0.01, -0.02, -0.03]);
    assert_eq!(m.lean_offset.unwrap().pos, [0.1, 0.2, 0.3]);
    assert_eq!(m.lowered_offset.unwrap().pos, [0.0, 0.2, 0.0]);
    assert_eq!(m.fire_bone.as_deref(), Some("wpn_body"));
    assert_eq!(m.fire_point, [0.0, 0.005, 0.21]);
    assert_eq!(m.fire_bone2.as_deref(), Some("wpn_body2"));
    assert_eq!(m.fire_point2, [0.0, 0.006, 0.31]);
    assert_eq!(m.shell_bone.as_deref(), Some("wpn_body"));
    assert_eq!(m.shell_point, [0.0, 0.0, -0.11]);
    assert_eq!(m.shell_dir, Some([0.0, 1.0, 0.0]));
    assert_eq!(m.freelook_z_offset_mul, Some(1.5));
    assert!(m.has_fire_point() && m.has_fire_point2() && m.has_shell_point());
    assert!(!m.is_empty());
    assert_eq!(wide.stats.hand_states, 4, "aim, gl, correct, alt_correct");

    // 4:3 measures: base keys selected.
    let narrow = fixture_parsed(false);
    let narrow_rig = narrow.rig("wpn_test").unwrap();
    let nm = &narrow_rig.measures;
    assert!(!nm.widescreen);
    assert_eq!(nm.hands_attach.pos, [0.01, -0.02, 0.19]);
    assert_eq!(nm.hand_offset_pos(HudHandState::Aim), [-0.07, 0.01, -0.05]);
    assert_eq!(nm.hand_offset_rot(HudHandState::Aim), [0.0, 0.0, 0.0]);
    assert_eq!(nm.lowered_offset.unwrap().pos, [0.0, 0.1, 0.0]);

    // Laser addon: all `laser_*` keys parsed, unknown keys ignored.
    let lsa = wide.laser("lsa_x").expect("lsa_x laser");
    assert!(lsa.enabled);
    assert_eq!(lsa.dot_bone, "dot_main");
    assert_eq!(lsa.color, [0.0, 1.0, 0.0]);
    assert_eq!(lsa.range, 120.0);
    assert!(lsa.beam);
    assert_eq!(lsa.glow_texture.as_deref(), Some("glow\\glow_torch_green"));
    assert_eq!(lsa.glow_radius, 0.2);
    assert_eq!(lsa.brightness, 2.5);
    assert_eq!(lsa.min_pixels, 1.5);
    assert_eq!(lsa.max_pixels, 32.0);
    assert_eq!(lsa.attenuation, 0.5);
    assert!(lsa.is_valid());
    // Weapon `laser_status` -> enabled laser with defaults.
    let wpn_laser = wide.laser("wpn_test").expect("wpn_test laser");
    assert!(wpn_laser.enabled);
    assert_eq!(wpn_laser.dot_bone, "dot");
    assert_eq!(wpn_laser.range, DEFAULT_LASER_RANGE);
    assert_eq!(wide.stats.laser_sections, 2);
    assert_eq!(wide.stats.laser_keys, 12, "11 laser keys on lsa_x + laser_status on wpn_test");
}

#[test]
fn fixture_tolerant_parsing_reports_warnings() {
    let text = r#"
[hud_base]
aim_hud_offset_pos = 0,0,0
aim_hud_offset_rot = 0,0,0

[wpn_bad]
hud = wpn_bad_hud
hud_fov = not_a_number

[wpn_bad_hud]:hud_base
item_visual = dynamics\weapons\wpn_bad_hud.ogf
hands_position = 1,2
aim_hud_offset_rot = 1,2
fire_point = 0,0
shell_dir = x,y,z

[lsa_bad]
visual = dynamics\weapons\addons\lsa_bad.ogf
addon_type = lsa
laser_color = 1,2
laser_range = abc
laser_min_pixels = 10
laser_max_pixels = 4
laser_status = true
"#;
    let file = gwe_items::attachment::LtxFile::parse("bad.ltx", text);
    let parsed = ParsedHud::parse_files_with(&[file], false);
    let joined = parsed.warnings.join("\n");
    assert!(joined.contains("hands_position"), "{joined}");
    assert!(joined.contains("aim_hud_offset_rot"), "{joined}");
    assert!(joined.contains("fire_point"), "{joined}");
    assert!(joined.contains("shell_dir"), "{joined}");
    assert!(joined.contains("laser_color"), "{joined}");
    assert!(joined.contains("laser_range"), "{joined}");
    assert!(parsed.warnings.len() <= 128);
    assert!(parsed.stats.warnings <= 128);

    // Malformed values fall back to zero / None, never panic.
    let rig = parsed.rig("wpn_bad").expect("wpn_bad rig");
    assert_eq!(rig.fov, None);
    assert_eq!(rig.measures.hands_attach.pos, [0.0; 3]);
    assert_eq!(rig.measures.hand_offset_rot(HudHandState::Aim), [0.0; 3]);
    assert_eq!(rig.measures.fire_point, [0.0; 3]);
    assert_eq!(rig.measures.shell_dir, None);
    let bad_laser = parsed.laser("lsa_bad").expect("lsa_bad laser");
    assert_eq!(bad_laser.color, DEFAULT_LASER_COLOR);
    assert_eq!(bad_laser.range, DEFAULT_LASER_RANGE);
    assert_eq!(bad_laser.min_pixels, 10.0);
    assert_eq!(bad_laser.max_pixels, 4.0);
    assert!(!bad_laser.is_valid());

    // Missing root is tolerant too.
    let missing = ParsedHud::load(Path::new(r"C:\definitely\not\here\gwe-items-hud"));
    assert!(missing.hands.is_empty());
    assert!(missing.profiles.is_empty());
    assert!(missing.rigs.is_empty());
    assert!(missing.lasers.is_empty());
    assert_eq!(missing.stats.warnings, 1);
    assert!(!missing.warnings.is_empty());
}

#[test]
fn fixture_registries_owner_override_and_rig_state() {
    let parsed = fixture_parsed(true);
    let mut regs = HudRegistries::from_parsed(&parsed);
    let counts = regs.counts();
    assert_eq!(counts.slot_profiles, 3);
    assert_eq!(counts.hands_bindings, 3);
    assert_eq!(counts.hud_profiles, 1);
    assert_eq!(counts.rigs, 1);
    assert_eq!(counts.lasers, 2);
    assert_eq!(counts.anchors, 6, "2 anchors on each of the 3 hands profiles");
    assert_eq!(counts.measures, 1);
    assert_eq!(counts.wide_16x9, 1);
    assert_eq!(regs.validate(), Vec::<String>::new());

    // Hands resolution: right and separate left section of the actor.
    let right = regs.hands_for("actor", HudSlot::Right).unwrap();
    assert_eq!(right.section, "actor_hud_05");
    let left = regs.hands_for("actor", HudSlot::Left).unwrap();
    assert_eq!(left.section, "actor_hud_left");
    assert_eq!(regs.hands_section_for("actor", HudSlot::Left), Some("actor_hud_left"));
    let outfit = regs.hands_for("outfit_test", HudSlot::Right).unwrap();
    assert_eq!(outfit.section, "actor_hud");
    assert_eq!(outfit.anchor_for_slot(HudSlot::Right), Some("lead_gun"));

    // Rig with hands anchors and item resolution.
    let rig = regs.rig_with_hands("wpn_test", "actor_hud_05").unwrap();
    assert_eq!(rig.hands_section.as_deref(), Some("actor_hud_05"));
    assert_eq!(rig.anchor_for_slot(HudSlot::Right), Some("lead_gun"));
    assert_eq!(rig.anchor_for_slot(HudSlot::Left), Some("l_hand"));
    assert_eq!(rig.fov, Some(0.8));
    let item = regs.resolve_item("wpn_test").unwrap();
    assert_eq!(item.section, "wpn_test");
    assert_eq!(item.hud_section.as_deref(), Some("wpn_test_hud"));
    assert_eq!(
        item.visual.as_deref(),
        Some("dynamics\\weapons\\wpn_test\\wpn_test_hud.ogf")
    );
    // Direct HUD section lookup falls back to `<section>_hud`.
    let by_hud = regs.resolve_item("wpn_test_hud").unwrap();
    assert_eq!(by_hud.hud_section.as_deref(), Some("wpn_test_hud"));

    // Addon resolution reuses HudAttach + laser registry.
    let mut attachments = AttachmentRegistries::empty();
    let mut ctx = Ctx::builtin("gwe-items");
    let mut attach = HudAttach::new("lsa_x");
    attach.visual = Some("dynamics\\weapons\\addons\\lsa_x_hud.ogf".to_owned());
    attach.scale = 1.25;
    attachments
        .hud_attach_mut()
        .register("lsa_x", attach, &mut ctx)
        .unwrap();
    let addon = regs.resolve_addon(&attachments, "lsa_x").unwrap();
    assert_eq!(addon.section, "lsa_x");
    assert_eq!(addon.scale(), 1.25);
    assert_eq!(addon.visual().map(String::as_str), Some("dynamics\\weapons\\addons\\lsa_x_hud.ogf"));
    assert!(addon.is_laser());
    assert_eq!(addon.laser.as_ref().unwrap().range, 120.0);
    assert!(regs.resolve_addon(&attachments, "nope").is_none());

    // Addon scope: override a builtin record, then clean up.
    let addon_id = AddonId::parse("hud_fixture_addon").unwrap();
    let mut addon_ctx = Ctx::addon(addon_id.clone());
    let mut custom = HudProfileDef::new("actor_hud_custom", HudProfileKind::Hands);
    custom.visual = Some("dynamics\\weapons\\wpn_hand\\custom".to_owned());
    regs.slots_mut()
        .register("actor_hud_custom", custom, &mut addon_ctx)
        .unwrap();
    let mut override_profile = HudProfileDef::new("actor_hud", HudProfileKind::Hands);
    override_profile.visual = Some("dynamics\\weapons\\wpn_hand\\override".to_owned());
    regs.slots_mut()
        .register("actor_hud", override_profile, &mut addon_ctx)
        .unwrap();
    assert_eq!(
        regs.slots().owner_of("actor_hud_custom"),
        Some(&Owner::addon(addon_id.clone()))
    );
    assert!(!regs.slots().conflicts().is_empty());
    let removed = regs.remove_owner(&Owner::addon(addon_id));
    assert_eq!(removed.slot_profiles, 2);
    assert_eq!(removed.total(), 2);
    assert!(!regs.slots().contains("actor_hud_custom"));
    assert!(!regs.slots().contains("actor_hud"), "override transfers ownership");
    assert!(regs.slots().contains("actor_hud_05"), "untouched builtin survives");

    // Rig state: two independent slots, addon with laser, snapshot / clear.
    let mut state = HudRigState::new();
    assert!(state.is_empty());
    let mut right_item = regs.resolve_item("wpn_test").unwrap();
    right_item.push_addon(addon);
    assert!(state.set(HudSlot::Right, right_item).is_none());
    assert_eq!(state.active_slots(), 1);
    let left_item = HudActiveItem::new("wpn_obrez").with_visual("wpn_obrez_hud.ogf");
    assert!(state.set(HudSlot::Left, left_item).is_none());
    assert_eq!(state.active_slots(), 2);
    let snap = state.snapshot();
    assert_eq!(snap.slot(HudSlot::Right).unwrap().section, "wpn_test");
    assert!(snap.slot(HudSlot::Right).unwrap().has_laser());
    assert_eq!(
        snap.slot(HudSlot::Right).unwrap().laser().unwrap().range,
        120.0
    );
    assert_eq!(snap.slot(HudSlot::Left).unwrap().section, "wpn_obrez");
    assert!(state.clear(HudSlot::Right).is_some());
    assert_eq!(state.active_slots(), 1);
    state.clear_all();
    assert!(state.is_empty());
    assert!(state.snapshot().is_empty());
}