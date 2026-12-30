//! Story ids of spawn packets: `[story_object]` names of the object spawn ini
//! (GlobalWar style) and the numeric `m_story_id` / `m_spawn_story_id` of the
//! `CSE_ALifeObject` state (`CSE_ALifeObject::STATE_Write`), over synthetic
//! packets and over the real GlobalWar content (`D:\Games\GlobalWarRust`).

use std::path::PathBuf;

use gwe_alife::{
    story_name_from_spawn_ini, AlifeRegistries, SpawnFile, SpawnObject, StoryIndex,
    StoryObjectKind, INVALID_STORY_ID, STATE_SPAWN_STORY_ID_VERSION,
};

/// Build one spawn packet the way `CSE_Abstract::Spawn_Write` does for state
/// version 128 (GlobalWar content), followed by `state`.
fn packet(section: &str, name: &str, version: u16, state: &[u8]) -> Vec<u8> {
    let mut p = Vec::new();
    p.extend_from_slice(&1u16.to_le_bytes()); // M_SPAWN
    p.extend_from_slice(section.as_bytes());
    p.push(0);
    p.extend_from_slice(name.as_bytes());
    p.push(0);
    p.push(0); // game id
    p.push(0); // rp
    for _ in 0..6 {
        p.extend_from_slice(&0f32.to_le_bytes()); // position + angle
    }
    p.extend_from_slice(&0u16.to_le_bytes()); // respawn time
    p.extend_from_slice(&1u16.to_le_bytes()); // id
    p.extend_from_slice(&0xFFFFu16.to_le_bytes()); // parent
    p.extend_from_slice(&0xFFFFu16.to_le_bytes()); // phantom
    p.extend_from_slice(&0x0020u16.to_le_bytes()); // flags: M_SPAWN_VERSION
    p.extend_from_slice(&version.to_le_bytes());
    if version > 120 {
        p.extend_from_slice(&0xFFFFu16.to_le_bytes()); // game type
    }
    if version > 69 {
        p.extend_from_slice(&12u16.to_le_bytes()); // script server object version
    }
    if version > 70 {
        if version > 93 {
            p.extend_from_slice(&0u16.to_le_bytes()); // client data size
        } else {
            p.push(0);
        }
    }
    if version > 79 {
        p.extend_from_slice(&0u16.to_le_bytes()); // m_tSpawnID
    }
    let state_size = (state.len() + 2) as u16; // the state size field counts itself
    p.extend_from_slice(&state_size.to_le_bytes());
    p.extend_from_slice(state);
    p
}

/// `CSE_ALifeObject::STATE_Write` head with the given spawn ini and story ids.
fn alife_state(ini: &str, story_id: u32, spawn_story_id: u32, tail: &[u8]) -> Vec<u8> {
    let mut s = Vec::new();
    s.extend_from_slice(&3u16.to_le_bytes()); // graph id
    s.extend_from_slice(&0.5f32.to_le_bytes()); // distance
    s.extend_from_slice(&1u32.to_le_bytes()); // direct control
    s.extend_from_slice(&0x0002_AB70u32.to_le_bytes()); // node id
    s.extend_from_slice(&0xFFFF_FFBAu32.to_le_bytes()); // alife flags
    s.extend_from_slice(ini.as_bytes());
    s.push(0);
    s.extend_from_slice(&story_id.to_le_bytes());
    s.extend_from_slice(&spawn_story_id.to_le_bytes());
    s.extend_from_slice(tail);
    s
}

/// Pack packets into a `level.spawn` (`[u32 id][u32 size][packet]`).
fn level_spawn(packets: &[Vec<u8>]) -> Vec<u8> {
    let mut out = Vec::new();
    for (i, pkt) in packets.iter().enumerate() {
        out.extend_from_slice(&(i as u32).to_le_bytes());
        out.extend_from_slice(&(pkt.len() as u32).to_le_bytes());
        out.extend_from_slice(pkt);
    }
    out
}

fn parse_level(packets: &[Vec<u8>]) -> SpawnFile {
    SpawnFile::parse_level_spawn(&level_spawn(packets)).expect("parse level.spawn")
}

#[test]
fn spawn_ini_story_object_key_form() {
    let ini = "[story_object]\r\nstory_id = mar_a3_sr_sleep_id\r\n[logic]\r\ncfg = scripts\\sr_sleep.ltx";
    let pkt = packet(
        "space_restrictor",
        "mar_a3_sr_sleep",
        128,
        &alife_state(ini, INVALID_STORY_ID, INVALID_STORY_ID, &[0; 4]),
    );
    let f = parse_level(&[pkt]);
    let o = &f.objects[0];
    assert_eq!(o.story_name.as_deref(), Some("mar_a3_sr_sleep_id"));
    assert_eq!(o.story_id, None);
    assert_eq!(o.spawn_story_id, None);
    assert_eq!(f.story_object("mar_a3_sr_sleep_id").map(|o| o.spawn_id), Some(0));
    // Names are matched ASCII case-insensitively.
    assert_eq!(f.story_object("MAR_A3_SR_SLEEP_ID").map(|o| o.spawn_id), Some(0));
    assert_eq!(f.story_object("nope"), None);
    assert_eq!(f.story_objects().count(), 1);
}

#[test]
fn spawn_ini_story_object_bare_name_form() {
    let ini = "[story_object]\r\nmar_dvor_anomal_zone_spot";
    let pkt = packet(
        "space_restrictor",
        "mar_dvor_anomal_zone_spot",
        128,
        &alife_state(ini, INVALID_STORY_ID, INVALID_STORY_ID, &[]),
    );
    let f = parse_level(&[pkt]);
    assert_eq!(f.objects[0].story_name.as_deref(), Some("mar_dvor_anomal_zone_spot"));
}

#[test]
fn numeric_story_ids_from_state() {
    let pkt_zero = packet(
        "inventory_box",
        "esc_treasure_1",
        128,
        &alife_state("", 235, INVALID_STORY_ID, &[]),
    );
    let pkt_both = packet(
        "inventory_box",
        "gar_treasure_quest_old_pda",
        128,
        &alife_state("", 715, 7, &[]),
    );
    let pkt_none = packet(
        "physic_object",
        "pri_hotel_door",
        128,
        &alife_state("", INVALID_STORY_ID, INVALID_STORY_ID, &[]),
    );
    let f = parse_level(&[pkt_zero, pkt_both, pkt_none]);
    assert_eq!(f.objects[0].story_id, Some(235));
    assert_eq!(f.objects[0].spawn_story_id, None);
    assert_eq!(f.objects[0].story_name, None);
    assert_eq!(f.objects[1].story_id, Some(715));
    assert_eq!(f.objects[1].spawn_story_id, Some(7));
    assert_eq!(f.objects[2].story_id, None);
    assert_eq!(f.objects[2].spawn_story_id, None);
    assert_eq!(f.story_object_by_id(715).map(|o| o.spawn_id), Some(1));
    assert_eq!(f.story_object_by_id(999), None);
    assert_eq!(f.story_objects().count(), 2);
}

#[test]
fn object_with_name_and_numeric_id_has_both() {
    let ini = "[story_object]\r\nstory_id = door_alarm";
    let pkt = packet(
        "physic_object",
        "door_alarm",
        128,
        &alife_state(ini, 900, INVALID_STORY_ID, &[]),
    );
    let f = parse_level(&[pkt]);
    let o = &f.objects[0];
    assert_eq!(o.story_name.as_deref(), Some("door_alarm"));
    assert_eq!(o.story_id, Some(900));
    assert_eq!(f.story_objects().count(), 1, "one object, two keys");
}

#[test]
fn graph_point_state_is_not_an_alife_state() {
    // `CSE_ALifeGraphPoint::STATE_Write`: two Z-strings and four u8 values.
    let mut state = Vec::new();
    state.extend_from_slice(b"l01_escape\0");
    state.extend_from_slice(b"l01_escape_1\0");
    state.extend_from_slice(&[0u8, 0, 0, 0]);
    let pkt = packet("graph_point", "l01_escape_1", 128, &state);
    let f = parse_level(&[pkt]);
    let o = &f.objects[0];
    assert!(o.is_graph_point());
    assert_eq!(o.story_name, None);
    assert_eq!(o.story_id, None);
    assert_eq!(o.spawn_story_id, None);
    assert_eq!(f.story_objects().count(), 0);
}

#[test]
fn legacy_state_versions_are_not_read() {
    // State layout before `m_wVersion > 111` has extra spawn fields before the
    // state size; story ids are only read from newer states.
    assert_eq!(STATE_SPAWN_STORY_ID_VERSION, 111);
    for version in [96u16, 100, 111] {
        let ini = "[story_object]\nstory_id = legacy";
        let pkt = packet("space_restrictor", "legacy", version, &alife_state(ini, 5, 6, &[]));
        let f = parse_level(&[pkt]);
        let o = &f.objects[0];
        assert_eq!(o.version, version);
        assert_eq!(o.story_name, None, "version {version}");
        assert_eq!(o.story_id, None, "version {version}");
        assert_eq!(o.spawn_story_id, None, "version {version}");
    }
    // Everything before the story ids of the state still parses.
    assert_eq!(f_section_ok(), "space_restrictor");
}

fn f_section_ok() -> String {
    let pkt = packet("space_restrictor", "x", 100, &alife_state("", 0, 0, &[]));
    parse_level(&[pkt]).objects[0].section.clone()
}

#[test]
fn spawn_ini_name_extraction_rules() {
    assert_eq!(
        story_name_from_spawn_ini("[story_object]\r\nstory_id = foo_id\r\n[logic]\r\ncfg = a.ltx").as_deref(),
        Some("foo_id")
    );
    assert_eq!(
        story_name_from_spawn_ini("[story_object]\r\nbar_id").as_deref(),
        Some("bar_id")
    );
    assert_eq!(
        story_name_from_spawn_ini("[Story_Object]\n  story_id = q  \n").as_deref(),
        Some("q")
    );
    assert_eq!(
        story_name_from_spawn_ini("[story_object]\nstory_id = foo ; note\n").as_deref(),
        Some("foo")
    );
    assert_eq!(
        story_name_from_spawn_ini("; comment\n[story_object]\n; c\nbaz\n").as_deref(),
        Some("baz")
    );
    assert_eq!(story_name_from_spawn_ini("[logic]\ncfg = x\n"), None);
    assert_eq!(story_name_from_spawn_ini("[story_object]\n"), None);
    assert_eq!(story_name_from_spawn_ini(""), None);
    // The first usable line of the section decides: another key is the name.
    assert_eq!(
        story_name_from_spawn_ini("[story_object]\nother_key = v\nstory_id = late\n").as_deref(),
        Some("other_key")
    );
}

#[test]
fn story_index_lookup_and_conflicts() {
    let mk = |name: &str, ini_name: &str, story: u32| {
        let ini = format!("[story_object]\nstory_id = {ini_name}");
        packet("space_restrictor", name, 128, &alife_state(&ini, story, INVALID_STORY_ID, &[]))
    };
    let f = parse_level(&[
        mk("a", "alpha_id", 10),
        mk("b", "beta_id", 11),
        mk("c", "ALPHA_ID", 11), // duplicate name and duplicate numeric id
    ]);
    let idx = StoryIndex::build(&f);
    assert_eq!(idx.name_count(), 2);
    assert_eq!(idx.id_count(), 2);
    assert_eq!(idx.spawn_story_id_count(), 0);
    assert_eq!(idx.object_count(), 3);
    assert!(!idx.is_empty());
    assert_eq!(idx.by_name("alpha_id"), Some(0));
    assert_eq!(idx.by_name("Alpha_Id"), Some(0), "case-insensitive, first wins");
    assert_eq!(idx.by_id(11), Some(1));
    assert_eq!(idx.object(&f, "beta_id").map(|o| o.spawn_id), Some(1));
    assert_eq!(idx.numeric_object(&f, 10).map(|o| o.spawn_id), Some(0));
    let conflicts = idx.conflicts();
    assert_eq!(conflicts.len(), 2, "duplicate name + duplicate numeric id");
    assert_eq!(conflicts[0].story, "alpha_id");
    assert_eq!(conflicts[0].first_spawn_id, 0);
    assert_eq!(conflicts[0].duplicate_spawn_id, 2);
    assert_eq!(conflicts[1].story, "story_id:11");
    let names: Vec<(&str, u32)> = idx.names(&f).collect();
    assert_eq!(names, vec![("alpha_id", 0), ("beta_id", 1)]);
}

#[test]
fn registry_takes_spawn_story_objects() {
    let ini = "[story_object]\r\nstory_id = mar_test_id";
    let pkt = packet(
        "space_restrictor",
        "mar_test",
        128,
        &alife_state(ini, 12, INVALID_STORY_ID, &[]),
    );
    let f = parse_level(&[pkt]);
    let mut regs = AlifeRegistries::empty();
    assert_eq!(regs.register_spawn_story_objects(&f), 1);
    let def = regs.story_object("mar_test_id").expect("registered");
    assert_eq!(def.story_id, "mar_test_id");
    assert_eq!(def.section, "space_restrictor");
    assert_eq!(def.kind, StoryObjectKind::Other);
    // Numeric state ids are not string story ids.
    assert!(regs.story_object("12").is_none());
    assert_eq!(regs.register_spawn_story_objects(&f), 1);
}

fn content_root() -> Option<PathBuf> {
    let p = PathBuf::from(r"D:\Games\GlobalWarRust");
    if p.join("gamedata").is_dir() {
        Some(p)
    } else {
        eprintln!("skipping real-data test: {} is not present", p.display());
        None
    }
}

#[test]
fn real_all_spawn_story_ids() {
    let Some(root) = content_root() else {
        return;
    };
    let path = root.join("gamedata").join("spawns").join("all.spawn");
    let all = SpawnFile::load_all_spawn_file(&path).expect("load all.spawn");
    assert_eq!(all.objects.len(), 22_081);

    // Every packet is state version 128 and its ALife state head parses.
    assert!(all.objects.iter().all(|o| o.version == 128));
    let names: Vec<&SpawnObject> = all.objects.iter().filter(|o| o.story_name.is_some()).collect();
    assert_eq!(names.len(), 369, "spawn ini [story_object] names");
    let numeric: Vec<&SpawnObject> = all.objects.iter().filter(|o| o.story_id.is_some()).collect();
    assert_eq!(numeric.len(), 18, "numeric m_story_id objects");
    assert!(all.objects.iter().all(|o| o.spawn_story_id.is_none()), "no m_spawn_story_id");

    // Known objects.
    let sleep = all.story_object("mar_a3_sr_sleep_id").expect("mar_a3_sr_sleep_id");
    assert_eq!(sleep.spawn_id, 736);
    assert_eq!(sleep.section, "space_restrictor");
    assert_eq!(sleep.name, "mar_a3_sr_sleep");
    let chg = all.story_object("mar_sr_level_changer_esc_south").expect("level changer");
    assert_eq!(chg.spawn_id, 752);
    assert_eq!(all.story_object("MAR_DVOR_ANOMAL_ZONE_SPOT").map(|o| o.spawn_id), Some(777));
    let trader = all.story_object_by_id(235).expect("numeric story id 235");
    assert_eq!(trader.spawn_id, 1816);
    assert_eq!(trader.section, "m_trader");
    assert_eq!(all.story_object_by_id(822).map(|o| o.name.as_str()), Some("pri_hotel_door"));

    // 369 names + 18 numeric ids, one object carries both keys.
    assert_eq!(all.story_objects().count(), 386);
    let both = all
        .objects
        .iter()
        .filter(|o| o.story_name.is_some() && o.story_id.is_some())
        .count();
    assert_eq!(both, 1);

    let idx = StoryIndex::build(&all);
    assert_eq!(idx.name_count(), 369);
    assert_eq!(idx.id_count(), 18);
    assert_eq!(idx.spawn_story_id_count(), 0);
    assert_eq!(idx.object_count(), 386);
    assert!(idx.conflicts().is_empty(), "story keys of all.spawn are unique");
    assert_eq!(idx.by_name("mar_dvor_anomal_zone_spot"), Some(777));
    assert_eq!(idx.by_id(822).map(|i| all.objects[i].name.as_str()), Some("pri_hotel_door"));

    // The named story ids belong to the sections GlobalWar puts them on.
    let mut named_sections: Vec<(String, usize)> = Vec::new();
    for o in &names {
        let sec = o.section.clone();
        match named_sections.iter_mut().find(|(s, _)| *s == sec) {
            Some((_, n)) => *n += 1,
            None => named_sections.push((sec, 1)),
        }
    }
    named_sections.sort();
    assert_eq!(named_sections[0], ("door_lab_x8".to_string(), 8));
    let restrictors = named_sections
        .iter()
        .find(|(s, _)| s == "space_restrictor")
        .map(|(_, n)| *n);
    assert_eq!(restrictors, Some(276));
}

#[test]
fn real_all_spawn_story_registry() {
    let Some(root) = content_root() else {
        return;
    };
    let path = root.join("gamedata").join("spawns").join("all.spawn");
    let all = SpawnFile::load_all_spawn_file(&path).expect("load all.spawn");
    let mut regs = AlifeRegistries::empty();
    assert_eq!(regs.register_spawn_story_objects(&all), 369);
    let def = regs.story_object("mar_a3_sr_sleep_id").expect("registered");
    assert_eq!(def.section, "space_restrictor");
    assert_eq!(def.kind, StoryObjectKind::Other);
    let mut kinds: Vec<(String, usize)> = Vec::new();
    for (key, def) in regs.story_objects().iter() {
        let _ = key;
        let name = def.value.kind.name().to_string();
        match kinds.iter_mut().find(|(k, _)| *k == name) {
            Some((_, n)) => *n += 1,
            None => kinds.push((name, 1)),
        }
    }
    kinds.sort();
    assert_eq!(kinds, vec![("other".to_string(), 368), ("smart_terrain".to_string(), 1)]);
}

#[test]
fn real_level_spawn_story_ids() {
    let Some(root) = content_root() else {
        return;
    };
    let levels_dir = root.join("gamedata").join("levels");
    let mut level_dirs: Vec<PathBuf> = std::fs::read_dir(&levels_dir)
        .expect("levels dir")
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.join("level.spawn").is_file())
        .collect();
    level_dirs.sort();
    // The test content root ships factory / fake_start / labx8 (real_data.rs
    // relies on them too); a full copy carries all 37 level.spawn files.
    for required in ["factory", "fake_start", "labx8"] {
        assert!(
            level_dirs
                .iter()
                .any(|d| d.file_name().is_some_and(|n| n == required)),
            "missing level {required}"
        );
    }

    let mut total_names = 0usize;
    let mut total_numeric = 0usize;
    let mut total_both = 0usize;
    for dir in &level_dirs {
        let level = dir.file_name().unwrap().to_string_lossy().to_string();
        let bytes = std::fs::read(dir.join("level.spawn")).expect("read level.spawn");
        let file = SpawnFile::parse_level_spawn(&bytes).expect("parse level.spawn");
        let names = file.objects.iter().filter(|o| o.story_name.is_some()).count();
        let numeric = file.objects.iter().filter(|o| o.story_id.is_some()).count();
        let both = file
            .objects
            .iter()
            .filter(|o| o.story_name.is_some() && o.story_id.is_some())
            .count();
        total_names += names;
        total_numeric += numeric;
        total_both += both;
        match level.as_str() {
            "labx8" => {
                assert_eq!(file.objects.len(), 367);
                assert_eq!((names, numeric, both), (3, 0, 0), "labx8");
                assert_eq!(file.story_objects().count(), 3);
            }
            "factory" => {
                assert_eq!(file.objects.len(), 358);
                assert_eq!((names, numeric, both), (4, 0, 0), "factory");
            }
            "l01_escape" => {
                assert_eq!(file.objects.len(), 1477);
                assert_eq!((names, numeric, both), (15, 8, 0), "l01_escape");
            }
            "zaton" => {
                assert_eq!(file.objects.len(), 2070);
                assert_eq!((names, numeric, both), (23, 0, 0), "zaton");
            }
            "fake_start" => {
                assert_eq!(file.objects.len(), 4);
                assert_eq!((names, numeric, both), (0, 0, 0), "fake_start");
            }
            _ => {}
        }
        // Graph points have no ALife state; they never carry story keys.
        for gp in file.objects_in_section("graph_point") {
            assert_eq!(gp.story_name, None);
            assert_eq!(gp.story_id, None);
            assert_eq!(gp.spawn_story_id, None);
        }
    }
    // A full content copy carries all 37 level.spawn files of GlobalWar; the
    // whole-level totals are checked only then.
    if level_dirs.len() >= 37 {
        assert_eq!(total_names, 381, "named story objects across level.spawn files");
        assert_eq!(total_numeric, 43, "numeric story ids across level.spawn files");
        assert_eq!(total_both, 1);
    }
}

#[test]
fn v128_zone_geometry_requires_complete_custom_zone_state() {
    use gwe_alife::spawn::TriggerShape;
    let mut tail = vec![1, 0]; // one sphere
    for value in [1.0_f32, 2.0, 3.0, 4.0] {
        tail.extend_from_slice(&value.to_le_bytes());
    }
    tail.push(1); // restrictor kind
    tail.extend_from_slice(&0.02_f32.to_le_bytes());
    for value in [u32::MAX, 8, 20, 1] {
        tail.extend_from_slice(&value.to_le_bytes());
    }
    let complete = alife_state("", INVALID_STORY_ID, INVALID_STORY_ID, &tail);
    let truncated = alife_state("", INVALID_STORY_ID, INVALID_STORY_ID, &tail[..tail.len() - 1]);
    let spawn = parse_level(&[
        packet("zone_radiation", "", 128, &complete),
        packet("zone_radiation", "", 128, &truncated),
    ]);
    let zone = &spawn.zone_geometry[&0];
    assert_eq!(zone.shapes, [TriggerShape::Sphere([1.0, 2.0, 3.0], 4.0)]);
    assert_eq!(zone.max_power, 0.02);
    assert_eq!(zone.enabled_seconds, 8);
    assert_eq!(zone.disabled_seconds, 20);
    assert_eq!(zone.offset_seconds, 1);
    assert!(!spawn.zone_geometry.contains_key(&1));
}
