//! Integration tests of the ALife registries (plan 45 §4.5–4.6, API-2b).

use gwe_alife::registry::{
    job_provider_value, job_value, level_value, purpose_value, squad_value, terrain_value,
    AlifeRegistries, AlifeRegistryIssue, JobProviderDef, JobTypeDef, SpawnSectionDef,
    SpawnSectionKind, StoryObjectDef, StoryObjectKind, TerrainPurposeDef, BUILTIN_PROVIDER,
    JOB_PROVIDER_SIM_BOARD, REGISTRY_JOBS, REGISTRY_TERRAINS,
};
use gwe_alife::{
    GameLevel, SmartTerrainDef, SquadDef, SquadDefs, SquadJob, TerrainPurpose,
    DEFAULT_MAX_POPULATION,
};
use gwe_registry::{
    AddonId, ConflictPolicy, Ctx, Owner, PatchLayer, PatchOp, PatchTarget, Registry, RegistryError,
    RegistryHub, RegisterOutcome, Value,
};

fn addon(name: &str) -> AddonId {
    AddonId::parse(name).unwrap()
}

fn terrain(name: &str, level: &str, max_population: u32) -> SmartTerrainDef {
    SmartTerrainDef {
        name: name.to_string(),
        level: level.to_string(),
        config_path: Some(format!("configs/scripts/{level}/smart/{name}.ltx")),
        squad_id: Some(7),
        max_population,
        respawn_params: None,
        respawn_idle: Some(3600),
        respawn_radius: Some(20.0),
        exclusive_count: 2,
        sections: 4,
        position: Some([1.0, 2.0, 3.0]),
        spawn_id: Some(42),
    }
}

fn squad(section: &str, story_id: Option<&str>) -> SquadDef {
    SquadDef {
        section: section.to_string(),
        faction: "stalker".to_string(),
        npc: vec!["esc_wolf".to_string()],
        npc_random: Vec::new(),
        npc_in_squad: Some((1, 1)),
        npc_in_squad_error: None,
        story_id: story_id.map(|s| s.to_string()),
    }
}

fn level(id: u8, name: &str) -> GameLevel {
    GameLevel {
        id,
        name: name.to_string(),
        section: format!("level{id}"),
        offset: [0.0, 0.0, 0.0],
        guid: [0u8; 16],
    }
}

#[test]
fn builtins_match_the_board_and_spawn_defaults() {
    let reg = AlifeRegistries::with_builtins();
    let counts = reg.counts();
    assert_eq!(counts.jobs, SquadJob::COUNT);
    assert_eq!(counts.purposes, TerrainPurpose::COUNT);
    assert_eq!(counts.job_providers, 1);
    assert_eq!(counts.spawn_sections, 2);
    assert_eq!((counts.terrains, counts.squads, counts.story_objects, counts.levels), (0, 0, 0, 0));
    assert_eq!(counts.total(), SquadJob::COUNT + TerrainPurpose::COUNT + 3);

    // Job types keep the `SquadJob::ALL` order and the real dwell factors.
    let jobs: Vec<&str> = reg.jobs().iter().map(|(key, _)| key.as_str()).collect();
    let expected: Vec<&str> = SquadJob::ALL.iter().map(|job| job.name()).collect();
    assert_eq!(jobs, expected);
    let guard = reg.job("GUARD").expect("guard");
    assert_eq!((guard.index, guard.dwell_factor), (1, 1.0));
    assert_eq!(reg.job("patrol").unwrap().dwell_factor, 0.25);
    assert_eq!(reg.job("sleep").unwrap().dwell_factor, 2.0);
    assert_eq!(reg.job("trade").unwrap().dwell_factor, 1.5);
    assert!(reg.job("no_such_job").is_none());
    assert_eq!(
        reg.jobs().get_entry(&"idle".to_string()).map(|e| e.owner.clone()),
        Some(Owner::builtin(BUILTIN_PROVIDER))
    );

    // Terrain purposes in dense index order.
    let purposes: Vec<&str> = reg.purposes().iter().map(|(key, _)| key.as_str()).collect();
    assert_eq!(purposes, ["generic", "trade", "rest", "outpost"]);
    assert_eq!(reg.purpose("OUTPOST").unwrap().index, 3);

    // Deterministic job provider + the two spawn sections of the parser.
    let provider = reg.job_provider(JOB_PROVIDER_SIM_BOARD).expect("sim_board");
    assert!(provider.deterministic);
    assert_eq!(provider.purposes, ["generic", "trade", "rest", "outpost"]);
    assert_eq!(provider.source, "gwe-alife::board::job_for_terrain");
    assert_eq!(
        reg.spawn_section("smart_terrain").unwrap().kind,
        SpawnSectionKind::SmartTerrain
    );
    assert_eq!(
        reg.spawn_section("graph_point").unwrap().kind,
        SpawnSectionKind::GraphPoint
    );
    assert_eq!(DEFAULT_MAX_POPULATION, 8, "documented capacity default");
    assert!(reg.validate().is_ok(), "builtins are self-consistent");
    assert!(reg.jobs().conflicts().is_empty());
}

#[test]
fn data_driven_records_are_registered_in_source_order() {
    let mut reg = AlifeRegistries::with_builtins();
    let terrains = [terrain("esc_bar", "l01_escape", 6), terrain("army_camp", "l01_escape", 0)];
    assert_eq!(reg.register_terrains(&terrains), 2);

    let squads = SquadDefs {
        defs: vec![
            squad("esc_2_12_stalker_wolf_squad", Some("esc_wolf_squad")),
            squad("army_sim_squad_rybech", None),
        ],
        factions: vec!["stalker".to_string(), "army".to_string()],
        warnings: Vec::new(),
        warning_groups: Vec::new(),
        parent_bases: Vec::new(),
    };
    assert_eq!(reg.register_squads(&squads), 2);

    // Levels come from the game graph header.
    let graph_levels = [level(0, "l01_escape"), level(1, "l02_garbage")];
    for def in graph_levels {
        let mut ctx = Ctx::builtin(BUILTIN_PROVIDER);
        assert_eq!(
            reg.register_level(def, &mut ctx).unwrap(),
            RegisterOutcome::Inserted
        );
    }

    let counts = reg.counts();
    assert_eq!((counts.terrains, counts.squads, counts.levels), (2, 2, 2));
    assert_eq!(counts.story_objects, 1, "only the template with a story_id");
    let names: Vec<&str> = reg.terrains().iter().map(|(k, _)| k.as_str()).collect();
    assert_eq!(names, ["esc_bar", "army_camp"]);
    assert_eq!(reg.terrain("ESC_BAR").unwrap().level, "l01_escape");
    assert_eq!(reg.terrain("army_camp").unwrap().max_population, 0);

    let story = reg.story_object("ESC_WOLF_SQUAD").expect("story object");
    assert_eq!(story.section, "esc_2_12_stalker_wolf_squad");
    assert_eq!(story.kind, StoryObjectKind::Squad);
    assert!(reg.validate().is_ok(), "story object points at a squad");

    assert_eq!(reg.level("l02_garbage").unwrap().id, 1);
    assert!(reg.squad("army_sim_squad_rybech").is_some());
    assert_eq!(reg.squad("army_sim_squad_rybech").unwrap().typical_members(), 1);
}

#[test]
fn addon_override_deny_and_scope_cleanup() {
    let mut reg = AlifeRegistries::with_builtins();
    let mut ctx = Ctx::addon(addon("test_addon"));

    // A new job type owned by the addon.
    let added = JobTypeDef {
        name: "hunt".to_string(),
        index: 5,
        dwell_factor: 0.75,
    };
    assert_eq!(reg.register_job(added, &mut ctx).unwrap(), RegisterOutcome::Inserted);
    assert_eq!(reg.counts().jobs, SquadJob::COUNT + 1);
    assert_eq!(reg.job("hunt").unwrap().dwell_factor, 0.75);

    // Foreign override of a builtin job: default policy replaces + records it.
    let patched = JobTypeDef {
        name: "idle".to_string(),
        index: 0,
        dwell_factor: 3.0,
    };
    assert_eq!(
        reg.register_job(patched.clone(), &mut ctx).unwrap(),
        RegisterOutcome::ReplacedConflict
    );
    assert_eq!(reg.job("idle").unwrap().dwell_factor, 3.0);
    assert_eq!(
        reg.jobs().get_entry(&"idle".to_string()).unwrap().owner,
        Owner::addon(addon("test_addon"))
    );
    assert_eq!(reg.jobs().conflicts().len(), 1);

    // Same owner re-registers: plain replace, no new conflict.
    assert_eq!(
        reg.register_job(patched, &mut ctx).unwrap(),
        RegisterOutcome::ReplacedSameOwner
    );
    assert_eq!(reg.jobs().conflicts().len(), 1);

    // Deny rejects a foreign duplicate.
    reg.jobs_mut().set_policy(ConflictPolicy::Deny);
    let err = reg
        .register_job(
            JobTypeDef {
                name: "guard".to_string(),
                index: 1,
                dwell_factor: 9.0,
            },
            &mut ctx,
        )
        .unwrap_err();
    assert!(matches!(err, RegistryError::Duplicate { .. }), "{err}");

    // An addon job provider referencing an unknown purpose is caught by validate.
    let bad_provider = JobProviderDef {
        name: "addon_provider".to_string(),
        purposes: vec!["arena".to_string()],
        deterministic: true,
        source: "test_addon".to_string(),
    };
    assert_eq!(
        reg.register_job_provider(bad_provider, &mut ctx).unwrap(),
        RegisterOutcome::Inserted
    );
    let issues = reg.validate().unwrap_err();
    assert_eq!(
        issues,
        vec![AlifeRegistryIssue::UnknownPurpose {
            provider: "addon_provider".to_string(),
            purpose: "arena".to_string(),
        }]
    );
    // A story object of an unknown squad section is caught too.
    let mut ctx2 = Ctx::addon(addon("test_addon"));
    reg.register_story_object(
        StoryObjectDef {
            story_id: "ghost".to_string(),
            section: "missing_squad".to_string(),
            kind: StoryObjectKind::Squad,
        },
        &mut ctx2,
    )
    .unwrap();
    let issues = reg.validate().unwrap_err();
    assert!(issues.contains(&AlifeRegistryIssue::UnknownSection {
        story_id: "ghost".to_string(),
        section: "missing_squad".to_string(),
    }));

    // Scope cleanup removes every record of the addon (including the override).
    let scope = gwe_registry::Scope::new(Owner::addon(addon("test_addon")));
    let removed = reg.remove_owner(scope.owner());
    assert_eq!(removed.jobs, 2, "hunt + the overridden idle");
    assert_eq!(removed.job_providers, 1);
    assert_eq!(removed.story_objects, 1);
    assert!(reg.job("hunt").is_none());
    assert!(reg.job("idle").is_none(), "the overridden builtin moved to the addon");
    assert!(reg.job("guard").is_some(), "untouched builtins stay");
    assert!(reg.job_provider(JOB_PROVIDER_SIM_BOARD).is_some());
    assert!(reg.validate().is_ok());
}

#[test]
fn patch_layer_applies_and_rolls_back_projected_records() {
    let mut reg = AlifeRegistries::with_builtins();
    let terrains = [terrain("esc_bar", "l01_escape", 6)];
    reg.register_terrains(&terrains);
    let def = reg.terrain("esc_bar").unwrap();
    let mut value = terrain_value(def);
    assert_eq!(
        value.get("max_population").and_then(Value::as_i64),
        Some(6)
    );
    assert_eq!(value.get("has_config").and_then(Value::as_bool), Some(true));

    let mut layer = PatchLayer::new();
    let mut ctx = Ctx::addon(addon("test_addon"));
    layer.push_with_ctx(
        PatchTarget::field(REGISTRY_TERRAINS, "esc_bar", "max_population"),
        PatchOp::Set(Value::Int(12)),
        &mut ctx,
    );
    layer.push_with_ctx(
        PatchTarget::field(REGISTRY_TERRAINS, "esc_bar", "respawn_radius"),
        PatchOp::Set(Value::Float(35.0)),
        &mut ctx,
    );
    let report = layer
        .apply_record(REGISTRY_TERRAINS, "esc_bar", &mut value, &|_| true)
        .unwrap();
    assert_eq!((report.applied, report.skipped), (2, 0));
    assert_eq!(value.get("max_population").and_then(Value::as_i64), Some(12));
    assert_eq!(
        value.get("respawn_radius").and_then(Value::as_f64),
        Some(35.0)
    );

    // Failing batch: rollback leaves the record untouched.
    let before = value.clone();
    let mut bad = PatchLayer::new();
    bad.push_with_ctx(
        PatchTarget::field(REGISTRY_TERRAINS, "esc_bar", "max_population"),
        PatchOp::Set(Value::Int(1)),
        &mut ctx,
    );
    bad.push_with_ctx(
        PatchTarget::field(REGISTRY_TERRAINS, "esc_bar", "max_population"),
        PatchOp::Append(Value::Int(1)),
        &mut ctx,
    );
    assert!(bad
        .apply_record(REGISTRY_TERRAINS, "esc_bar", &mut value, &|_| true)
        .is_err());
    assert_eq!(value, before, "rollback");

    // Squad, job and level projections expose the patchable fields.
    let squad_def = squad("esc_2_12_stalker_wolf_squad", Some("esc_wolf_squad"));
    let squad_projection = squad_value(&squad_def);
    assert_eq!(
        squad_projection.get("typical_members").and_then(Value::as_i64),
        Some(1)
    );
    assert_eq!(
        squad_projection.get("story_id").and_then(Value::as_str),
        Some("esc_wolf_squad")
    );
    let job_projection = job_value(&JobTypeDef {
        name: "patrol".to_string(),
        index: 2,
        dwell_factor: 0.25,
    });
    assert_eq!(
        job_projection.get("dwell_factor").and_then(Value::as_f64),
        Some(0.25)
    );
    let provider_projection = job_provider_value(reg.job_provider(JOB_PROVIDER_SIM_BOARD).unwrap());
    assert_eq!(
        provider_projection.get("deterministic").and_then(Value::as_bool),
        Some(true)
    );
    let purpose_projection = purpose_value(&TerrainPurposeDef {
        name: "rest".to_string(),
        index: 2,
    });
    assert_eq!(purpose_projection.get("index").and_then(Value::as_i64), Some(2));
    let level_projection = level_value(&level(3, "l03_agroprom"));
    assert_eq!(level_projection.get("section").and_then(Value::as_str), Some("level3"));
    let section_projection = gwe_alife::registry::spawn_section_value(&SpawnSectionDef {
        section: "smart_terrain".to_string(),
        kind: SpawnSectionKind::SmartTerrain,
    });
    assert_eq!(
        section_projection.get("kind").and_then(Value::as_str),
        Some("smart_terrain")
    );

    // `Registry::patch` on a Value registry: foreign owner recorded, failed
    // patch rolled back.
    let mut values: Registry<String, Value> = Registry::new(REGISTRY_JOBS);
    let mut base = Ctx::builtin(BUILTIN_PROVIDER);
    values
        .register(
            "idle".to_string(),
            Value::map([("dwell_factor", Value::Float(1.0))]),
            &mut base,
        )
        .unwrap();
    let mut a = Ctx::addon(addon("addon_a"));
    let mut b = Ctx::addon(addon("addon_b"));
    let outcome = values
        .patch(
            &"idle".to_string(),
            PatchOp::Set(Value::map([("dwell_factor", Value::Float(2.0))])),
            &mut a,
        )
        .unwrap();
    assert!(!outcome.conflict);
    let outcome = values
        .patch(
            &"idle".to_string(),
            PatchOp::Set(Value::map([("dwell_factor", Value::Float(4.0))])),
            &mut b,
        )
        .unwrap();
    assert!(outcome.conflict);
    let before = values.get(&"idle".to_string()).cloned().unwrap();
    let err = values
        .patch(&"idle".to_string(), PatchOp::Append(Value::Int(1)), &mut b)
        .unwrap_err();
    assert!(matches!(err, RegistryError::Patch { .. }), "{err}");
    assert_eq!(values.get(&"idle".to_string()), Some(&before));
}

#[test]
fn registries_are_send_sync_and_fit_the_hub() {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<AlifeRegistries>();

    let hub = RegistryHub::new();
    let handle = AlifeRegistries::with_builtins().into_hub(&hub).unwrap();
    assert_eq!(handle.name(), "gwe-alife.registries");
    assert_eq!(handle.read().counts().jobs, SquadJob::COUNT);
    assert!(hub.contains::<AlifeRegistries>());
    assert_eq!(hub.names().len(), 1);
    assert_eq!(hub.names()[0].1, "gwe_alife::registry::AlifeRegistries");
    assert!(AlifeRegistries::empty().into_hub(&hub).is_err());

    // The shared handle is usable from another thread.
    let shared = handle.clone();
    let jobs = std::thread::spawn(move || shared.read().counts().jobs)
        .join()
        .unwrap();
    assert_eq!(jobs, SquadJob::COUNT);
    assert_eq!(
        AlifeRegistries::empty().counts().total(),
        0,
        "empty registries carry no builtins"
    );
}
