//! Plan 67 T1 tests: a rejected load is one transaction.
//!
//! Every forced failure of a late section (`Inventory` stack limit, `Actor` /
//! `Inventory` / `Equipment` / `Trade` / `Dialogs` / `Items` payloads and
//! trailing bytes, unsupported payload versions, out-of-range cvars, missing
//! recipients) must leave the live world identical (tick, simulation snapshot
//! / positions, inventory, actor, items, cvars, and the shared gameplay
//! handles when a UI pass is attached), and the valid control save must load
//! afterwards.

use super::super::*;
use super::{real_level_ready, TempSaves, REAL_ROOT};
use crate::cvars_app;
use crate::items_app::ItemsApp;
use gwe_save::{Section, Writer};

const LEVEL: &str = "labx8";

type WeatherState = (Option<String>, Option<i32>, Option<f32>);

fn weather(cvars: &gwe_core::SharedCVars) -> WeatherState {
    let reg = cvars_app::lock(cvars);
    (
        reg.get("r_weather").map(str::to_owned),
        reg.get_i32("r_weather_hour"),
        reg.get_f32("r_weather_fog_density"),
    )
}

struct World {
    sim: SimRuntime,
    items: ItemsApp,
    cvars: gwe_core::SharedCVars,
}

#[derive(Debug, PartialEq)]
struct WorldState {
    tick: u64,
    sim_ticks: u64,
    sim_snapshot: Vec<u8>,
    inventory: Vec<(String, u32)>,
    money: i64,
    actor: gwe_lua_api::ActorSnapshot,
    items_payload: Vec<u8>,
    weather: WeatherState,
}

impl World {
    fn new() -> Option<Self> {
        if !real_level_ready(LEVEL) {
            eprintln!("skip: {LEVEL} level files are not present under {REAL_ROOT}");
            return None;
        }
        let mut sim = SimRuntime::new(REAL_ROOT, LEVEL, 4).expect("build sim");
        for _ in 0..5 {
            sim.tick_once();
        }
        let items = ItemsApp::load(REAL_ROOT, Some(LEVEL), &[]);
        {
            let inv = items.shared_inventory();
            inv.add("bread", 3);
            inv.set_money(500);
            let actor = items.shared_actor();
            actor.set_hp(77.0);
            actor.set_stamina(60.0);
            actor.set_ammo(9);
        }
        let cvars = cvars_app::new_registry();
        {
            let mut reg = cvars_app::lock(&cvars);
            reg.set("r_weather", "weather_default_clear").unwrap();
            reg.set("r_weather_hour", "12").unwrap();
            reg.set("r_weather_fog_density", "0.25").unwrap();
        }
        Some(Self { sim, items, cvars })
    }

    fn state(&self) -> WorldState {
        let mut w = Writer::new();
        self.items.encode_state(&mut w);
        WorldState {
            tick: self.sim.sim.tick,
            sim_ticks: self.sim.ticks(),
            sim_snapshot: self.sim.sim.save_snapshot().expect("sim snapshot"),
            inventory: self.items.shared_inventory().list(),
            money: self.items.shared_inventory().money(),
            actor: self.items.shared_actor().snapshot(),
            items_payload: w.into_vec(),
            weather: weather(&self.cvars),
        }
    }

    fn inputs(&self) -> SaveInputs<'_> {
        SaveInputs {
            renderer: None,
            props: None,
            sim: Some(&self.sim),
            player: None,
            items: Some(&self.items),
            ui_lua: None,
            cvars: &self.cvars,
        }
    }

    /// Moves every piece of live state away from the saved one.
    fn diverge(&mut self) {
        for _ in 0..4 {
            self.sim.tick_once();
        }
        {
            let inv = self.items.shared_inventory();
            inv.add("bread", 5);
            inv.set_money(17);
            let actor = self.items.shared_actor();
            actor.set_hp(11.0);
            actor.set_stamina(3.0);
            actor.set_ammo(1);
        }
        {
            let mut reg = cvars_app::lock(&self.cvars);
            reg.set("r_weather", "weather_default_rain").unwrap();
            reg.set("r_weather_hour", "4").unwrap();
            reg.set("r_weather_fog_density", "0.75").unwrap();
        }
    }
}

fn write_variant(
    store: &mut SaveStore,
    base: &str,
    variant: &str,
    mutate: impl FnOnce(&mut gwe_save::SaveFile),
) {
    let mut file = store.slot_manager().load(base).expect("load base file");
    mutate(&mut file);
    store
        .slot_manager()
        .save(variant, &file)
        .expect("encode variant");
}

fn set_section_bytes(file: &mut gwe_save::SaveFile, name: &str, bytes: Vec<u8>) {
    file.section_mut(name)
        .unwrap_or_else(|| panic!("section '{name}' missing"))
        .bytes = bytes;
}

/// Loads `variant` into the live world and asserts it is rejected with
/// `expected` without changing the world; then loads the valid control save
/// and checks the saved state is restored.
fn reject_then_control(
    world: &mut World,
    store: &mut SaveStore,
    base: &str,
    variant: &str,
    expected: &str,
    via_console: bool,
) {
    world.diverge();
    let before = world.state();
    let err = if via_console {
        console_load(
            store,
            variant,
            None,
            Some(&mut world.sim),
            None,
            Some(&mut world.items),
            None,
            None,
            &world.cvars,
        )
        .expect_err("variant must be rejected")
    } else {
        let mut targets = LoadTargets {
            props: None,
            sim: Some(&mut world.sim),
            player: None,
            items: Some(&mut world.items),
            ui_lua: None,
            cull: None,
            cvars: &world.cvars,
        };
        load_slot(store, variant, &mut targets).expect_err("variant must be rejected")
    };
    assert!(
        err.contains(expected),
        "expected '{expected}' in error: {err}"
    );
    let after = world.state();
    println!(
        "t1 reject '{variant}' ({then}): tick {}=>{} sim_ticks {}=>{} inv {:?}=>{:?} money {}=>{} weather {:?}=>{:?}; err: {err}",
        before.tick,
        after.tick,
        before.sim_ticks,
        after.sim_ticks,
        before.inventory,
        after.inventory,
        before.money,
        after.money,
        before.weather,
        after.weather,
        then = if via_console { "console" } else { "F9" }
    );
    assert_eq!(
        after,
        before,
        "world must be unchanged after the rejected '{variant}' load"
    );
    // Control: the valid save loads and restores the saved state.
    {
        let mut targets = LoadTargets {
            props: None,
            sim: Some(&mut world.sim),
            player: None,
            items: Some(&mut world.items),
            ui_lua: None,
            cull: None,
            cvars: &world.cvars,
        };
        let summary = load_slot(store, base, &mut targets).expect("control load");
        assert!(summary.sim_restored && summary.items_restored);
    }
    assert_eq!(world.sim.sim.tick, 5, "saved tick (5 ticks)");
    assert_eq!(world.items.shared_inventory().money(), 500);
    assert_eq!(world.items.shared_inventory().count("bread"), 3);
    assert_eq!(world.items.shared_actor().snapshot().hp, 77.0);
    assert_eq!(
        weather(&world.cvars),
        (
            Some("weather_default_clear".to_owned()),
            Some(12),
            Some(0.25)
        )
    );
}

fn variants(store: &mut SaveStore, base: &str) {
    // 1. Inventory payload with a 257-byte stack section name (F1/T1 report).
    write_variant(store, base, "t1-inv257", |file| {
        let mut w = Writer::new();
        w.u32(1);
        w.str(&"a".repeat(257));
        w.u32(1);
        w.i64(0);
        set_section_bytes(file, SECTION_INVENTORY, w.into_vec());
    });
    // 2. Trailing bytes after the Actor / Inventory decoders.
    write_variant(store, base, "t1-actortrail", |file| {
        file.section_mut(SECTION_ACTOR).unwrap().bytes.push(0);
    });
    write_variant(store, base, "t1-invtrail", |file| {
        file.section_mut(SECTION_INVENTORY).unwrap().bytes.push(0);
    });
    // 3. Unsupported payload version.
    write_variant(store, base, "t1-version", |file| {
        file.section_mut(SECTION_INVENTORY).unwrap().version = 2;
    });
    // 4. Equipment / Trade / Dialogs present but no Lua UI recipient.
    write_variant(store, base, "t1-equipment", |file| {
        file.set_section(Section::new(
            SECTION_EQUIPMENT,
            VERSION_EQUIPMENT,
            vec![0u8; 8],
        ))
        .unwrap();
    });
    write_variant(store, base, "t1-trade", |file| {
        file.set_section(Section::new(SECTION_TRADE, VERSION_TRADE, vec![0u8; 9]))
            .unwrap();
    });
    write_variant(store, base, "t1-dialogs", |file| {
        file.set_section(Section::new(
            SECTION_DIALOGS,
            VERSION_DIALOGS,
            vec![0u8; 17],
        ))
        .unwrap();
    });
    // 5. Items section: present=false with trailing bytes.
    write_variant(store, base, "t1-items-absent-trail", |file| {
        set_section_bytes(file, SECTION_ITEMS, vec![0u8, 9]);
    });
    // 6. Items section: present=true with an inconsistent taken counter.
    write_variant(store, base, "t1-items-bad", |file| {
        let mut w = Writer::new();
        w.bool(true);
        w.u32(1);
        w.u32(7);
        w.str("bread");
        w.u32(1);
        w.f32(0.0);
        w.f32(0.0);
        w.f32(0.0);
        w.bool(false);
        w.bool(true);
        w.u32(0);
        w.u32(0);
        set_section_bytes(file, SECTION_ITEMS, w.into_vec());
    });
    // 7. Items present=true with a truncated payload.
    write_variant(store, base, "t1-items-trunc", |file| {
        set_section_bytes(file, SECTION_ITEMS, vec![1u8]);
    });
    // 8. Weather/Time cvar out of its declared range.
    write_variant(store, base, "t1-cvar", |file| {
        let mut w = Writer::new();
        w.u32(1);
        w.str("r_weather_fog_density");
        w.str("5.0");
        set_section_bytes(file, SECTION_WEATHER, w.into_vec());
    });
    // 9. Player state present without a player recipient.
    // 9. Player state present without a player recipient. Plan 70 B4: the
    // payload is a valid profile (the reader validates the whole controller
    // profile before the recipient check), so the load reaches the
    // "no player recipient" refusal instead of a config rejection.
    write_variant(store, base, "t1-player", |file| {
        let cfg = crate::player::PlayerConfig::default();
        let mut w = Writer::new();
        w.bool(true);
        for value in [
            cfg.walk_speed,
            cfg.run_speed,
            cfg.sprint_speed,
            cfg.ground_accel,
            cfg.ground_friction,
            cfg.air_control,
            cfg.gravity,
            cfg.jump_speed,
            cfg.eye_height,
            cfg.capsule_half_height,
            cfg.capsule_radius,
            cfg.max_slope_deg,
            cfg.max_step_height,
            cfg.step_rise_speed,
            cfg.snap_to_ground,
            cfg.mouse_sensitivity,
            cfg.max_pitch,
            cfg.fov_y_deg,
            cfg.start_yaw,
        ] {
            w.f32(value);
        }
        for _ in 0..5 {
            for _ in 0..3 {
                w.f32(0.0);
            }
        }
        w.f32(0.0); // yaw
        w.f32(0.0); // pitch
        w.bool(false); // grounded
        w.f32(0.0); // jump buffer
        w.f32(0.0); // post-edge jump grace (plan 93/S2, Player v2)
        w.bool(false); // pending jump
        w.f32(0.5); // interpolation alpha
        w.f64(0.0); // clock accumulator
        w.f32(0.5); // clock alpha
        set_section_bytes(file, SECTION_PLAYER, w.into_vec());
    });
}

#[test]
fn rejected_late_sections_leave_the_world_unchanged_and_the_control_loads() {
    let Some(mut world) = World::new() else {
        return;
    };
    let saves = TempSaves::new("t1-base");
    let mut store = saves.store(REAL_ROOT, Some(LEVEL));
    let base = format!("gwe-t1-base-{}", std::process::id());
    assert_eq!(world.sim.sim.tick, 5);
    save_to_slot(&mut store, &base, &world.inputs()).expect("base save");
    variants(&mut store, &base);
    // Plan 70 B4: a container that passes every early check (a valid
    // `GWESNAP` header with the same level, agents, tick rate and tick as the
    // runtime clock) and is rejected only by the world restore: the container
    // has no sections, so `load_snapshot` fails on the missing Sim part after
    // the tentative late sections were applied, and their rollback must leave
    // no trace.
    write_variant(&mut store, &base, "t1-sim-bad", |file| {
        let payload = file
            .section(SECTION_WORLD)
            .expect("World/Sim section")
            .bytes
            .clone();
        let data = super::super::sections::decode_world(&payload).expect("decode base World/Sim");
        let parsed = &data.snapshot;
        let snapshot = gwe_world::snapshot::encode_container(&parsed.header, &[])
            .expect("re-encode empty snapshot");
        let mut w = Writer::new();
        w.str(&data.level);
        w.u32(data.agents);
        w.u32(data.hz);
        w.f32(data.dt);
        w.u64(data.ticks);
        w.f64(data.accumulator);
        w.bytes(&snapshot);
        set_section_bytes(file, SECTION_WORLD, w.into_vec());
    });

    let cases: [(&str, &str, bool); 14] = [
        (
            "t1-inv257",
            "save inventory stack section is 257 (limit 256)",
            false,
        ),
        ("t1-actortrail", "section 'Actor' has 1 trailing byte(s)", true),
        (
            "t1-invtrail",
            "section 'Inventory' has 1 trailing byte(s)",
            false,
        ),
        (
            "t1-version",
            "section 'Inventory' has payload version 2 (supported 1)",
            false,
        ),
        (
            "t1-equipment",
            "contains section 'Equipment' but this run has no Lua UI pass",
            false,
        ),
        (
            "t1-trade",
            "contains section 'Trade' but this run has no Lua UI pass",
            false,
        ),
        (
            "t1-dialogs",
            "contains section 'Dialogs' but this run has no Lua UI pass",
            false,
        ),
        (
            "t1-items-absent-trail",
            "Items has 1 trailing byte(s)",
            false,
        ),
        (
            "t1-items-bad",
            "taken counter 0 does not match 1 taken world items",
            false,
        ),
        ("t1-items-trunc", "items: world", false),
        (
            "t1-cvar",
            "Weather/Time 'r_weather_fog_density'",
            false,
        ),
        (
            "t1-player",
            "contains first-person player state but this run has no player",
            false,
        ),
        (
            "t1-items-absent-trail",
            "Items has 1 trailing byte(s)",
            true,
        ),
        ("t1-sim-bad", "World/Sim restore", false),
    ];
    for (variant, expected, via_console) in cases {
        reject_then_control(
            &mut world,
            &mut store,
            &base,
            &variant,
            expected,
            via_console,
        );
    }

    // Missing items recipient: present=true Items section, no items app.
    world.diverge();
    let before = world.state();
    let err = {
        let mut targets = LoadTargets {
            props: None,
            sim: Some(&mut world.sim),
            player: None,
            items: None,
            ui_lua: None,
            cull: None,
            cvars: &world.cvars,
        };
        load_slot(&mut store, &base, &mut targets).expect_err("missing items recipient")
    };
    assert!(
        err.contains("contains world items but this run has no items app"),
        "{err}"
    );
    assert_eq!(
        world.state(),
        before,
        "world unchanged when the items recipient is missing"
    );
    let _ = store.slot_manager().delete(&base);
    for name in [
        "t1-inv257",
        "t1-actortrail",
        "t1-invtrail",
        "t1-version",
        "t1-equipment",
        "t1-trade",
        "t1-dialogs",
        "t1-items-absent-trail",
        "t1-items-bad",
        "t1-items-trunc",
        "t1-cvar",
        "t1-player",
        "t1-sim-bad",
    ] {
        let _ = store.slot_manager().delete(name);
    }
}

#[test]
fn rejected_late_sections_with_a_lua_ui_pass_leave_handles_and_world_unchanged() {
    let Some(mut world) = World::new() else {
        return;
    };
    // Overlay-only Lua pass on the real root: no UI module is needed, the
    // shared gameplay handles (equipment / trade / dialogs) use the root's
    // config database exactly like the windowed app.
    let mut ui = match crate::ui_lua_app::LuaUiApp::load_overlay_only(
        REAL_ROOT,
        "rus",
        gwe_lua_api::SharedInput::default_map(),
        world.items.shared_items(),
        world.items.shared_inventory(),
        world.items.shared_actor(),
        world.cvars.clone(),
    ) {
        Ok(ui) => ui,
        Err(e) => {
            eprintln!("skip: overlay Lua UI pass not available: {e}");
            return;
        }
    };
    let saves = TempSaves::new("t1-ui-base");
    let mut store = saves.store(REAL_ROOT, Some(LEVEL));
    let base = format!("gwe-t1-ui-base-{}", std::process::id());
    save_to_slot(
        &mut store,
        &base,
        &SaveInputs {
            renderer: None,
            props: None,
            sim: Some(&world.sim),
            player: None,
            items: Some(&world.items),
            ui_lua: Some(&ui),
            cvars: &world.cvars,
        },
    )
    .expect("base save with ui_lua");

    // 1. Equipment payload whose slot count exceeds the limit.
    write_variant(&mut store, &base, "t1-ui-equipment-count", |file| {
        let mut w = Writer::new();
        w.u32(65);
        w.u32(0);
        set_section_bytes(file, SECTION_EQUIPMENT, w.into_vec());
    });
    // 2. Equipment payload with one trailing byte after a valid empty state.
    write_variant(&mut store, &base, "t1-ui-equipment-trail", |file| {
        let mut bytes = vec![0u8; 8];
        bytes.push(1);
        set_section_bytes(file, SECTION_EQUIPMENT, bytes);
    });
    // 3. Trade payload truncated inside the decoder input.
    write_variant(&mut store, &base, "t1-ui-trade-trunc", |file| {
        let bytes = file
            .section(SECTION_TRADE)
            .expect("trade section")
            .bytes
            .clone();
        let short = bytes[..bytes.len().saturating_sub(3)].to_vec();
        set_section_bytes(file, SECTION_TRADE, short);
    });
    // 4. Trade payload with a trailing byte after a valid decode.
    write_variant(&mut store, &base, "t1-ui-trade-trail", |file| {
        file.section_mut(SECTION_TRADE).unwrap().bytes.push(0);
    });
    // 5. Dialogs payload truncated inside the decoder input.
    write_variant(&mut store, &base, "t1-ui-dialogs-trunc", |file| {
        let bytes = file
            .section(SECTION_DIALOGS)
            .expect("dialogs section")
            .bytes
            .clone();
        let short = bytes[..bytes.len().saturating_sub(3)].to_vec();
        set_section_bytes(file, SECTION_DIALOGS, short);
    });
    // 6. Dialogs payload with a trailing byte after a valid decode.
    write_variant(&mut store, &base, "t1-ui-dialogs-trail", |file| {
        file.section_mut(SECTION_DIALOGS).unwrap().bytes.push(0);
    });
    // 7. World/Sim snapshot rejected after the tentative equipment/items
    //    decode: their rollback must leave the handles unchanged. Plan 70 B4:
    //    the container passes every early check (a valid `GWESNAP` header for
    //    this world) and fails only in the world restore on the missing Sim
    //    section.
    write_variant(&mut store, &base, "t1-ui-sim-bad", |file| {
        let payload = file
            .section(SECTION_WORLD)
            .expect("World/Sim section")
            .bytes
            .clone();
        let data = super::super::sections::decode_world(&payload).expect("decode base World/Sim");
        let parsed = &data.snapshot;
        let snapshot = gwe_world::snapshot::encode_container(&parsed.header, &[])
            .expect("re-encode empty snapshot");
        let mut w = Writer::new();
        w.str(&data.level);
        w.u32(data.agents);
        w.u32(data.hz);
        w.f32(data.dt);
        w.u64(data.ticks);
        w.f64(data.accumulator);
        w.bytes(&snapshot);
        set_section_bytes(file, SECTION_WORLD, w.into_vec());
    });

    let cases: [(&str, &str); 7] = [
        (
            "t1-ui-equipment-count",
            "equipment: 65 equipped slots exceed the limit of 64",
        ),
        (
            "t1-ui-equipment-trail",
            "section 'Equipment' has 1 trailing byte(s)",
        ),
        ("t1-ui-trade-trunc", "trade:"),
        ("t1-ui-trade-trail", "section 'Trade' has 1 trailing byte(s)"),
        ("t1-ui-dialogs-trunc", "dialogs:"),
        (
            "t1-ui-dialogs-trail",
            "section 'Dialogs' has 1 trailing byte(s)",
        ),
        ("t1-ui-sim-bad", "World/Sim restore"),
    ];

    fn ui_state(ui: &crate::ui_lua_app::LuaUiApp) -> (Vec<u8>, Vec<u8>, Vec<u8>) {
        let api = ui.api();
        let mut w = Writer::new();
        api.equipment().encode_state(&mut w);
        let eq = w.into_vec();
        let mut w = Writer::new();
        api.trade().encode_state(&mut w).expect("encode trade");
        let trade = w.into_vec();
        let mut w = Writer::new();
        api.dialogs().encode_state(&mut w);
        let dialogs = w.into_vec();
        (eq, trade, dialogs)
    }

    for (variant, expected) in cases {
        world.diverge();
        let before_world = world.state();
        let before_ui = ui_state(&ui);
        let err = {
            let mut targets = LoadTargets {
                props: None,
                sim: Some(&mut world.sim),
                player: None,
                items: Some(&mut world.items),
                ui_lua: Some(&mut ui),
                cull: None,
                cvars: &world.cvars,
            };
            load_slot(&mut store, variant, &mut targets).expect_err("variant must be rejected")
        };
        assert!(
            err.contains(expected),
            "expected '{expected}' in error for '{variant}': {err}"
        );
        assert_eq!(
            world.state(),
            before_world,
            "world must be unchanged after the rejected '{variant}' load"
        );
        assert_eq!(
            ui_state(&ui),
            before_ui,
            "equipment / trade / dialogs must be unchanged after '{variant}'"
        );
    }

    // Control: the valid save loads with the UI pass attached.
    world.diverge();
    {
        let mut targets = LoadTargets {
            props: None,
            sim: Some(&mut world.sim),
            player: None,
            items: Some(&mut world.items),
            ui_lua: Some(&mut ui),
            cull: None,
            cvars: &world.cvars,
        };
        let summary =
            load_slot(&mut store, &base, &mut targets).expect("control load with ui_lua");
        assert!(summary.sim_restored && summary.items_restored);
    }
    assert_eq!(world.sim.sim.tick, 5);
    assert_eq!(world.items.shared_inventory().money(), 500);
    assert_eq!(
        weather(&world.cvars),
        (
            Some("weather_default_clear".to_owned()),
            Some(12),
            Some(0.25)
        )
    );
    let _ = store.slot_manager().delete(&base);
    for (variant, _) in cases {
        let _ = store.slot_manager().delete(variant);
    }
}

/// Plan 101A/S1: a save without `Dialogs` / `Equipment` sections (written by
/// a run without the Lua gameplay pass) loaded over a world with completed
/// dialogs and equipped gear resets both to their initial state instead of
/// keeping the previous world's facts and equipment.
#[test]
fn missing_dialogs_and_equipment_sections_reset_previous_state() {
    let Some(mut world) = World::new() else {
        return;
    };
    let mut ui = match crate::ui_lua_app::LuaUiApp::load_overlay_only(
        REAL_ROOT,
        "rus",
        gwe_lua_api::SharedInput::default_map(),
        world.items.shared_items(),
        world.items.shared_inventory(),
        world.items.shared_actor(),
        world.cvars.clone(),
    ) {
        Ok(ui) => ui,
        Err(e) => {
            eprintln!("skip: overlay Lua UI pass not available: {e}");
            return;
        }
    };
    let saves = TempSaves::new("t1-ui-reset");
    let mut store = saves.store(REAL_ROOT, Some(LEVEL));
    let base = format!("gwe-t1-ui-reset-{}", std::process::id());
    save_to_slot(
        &mut store,
        &base,
        &SaveInputs {
            renderer: None,
            props: None,
            sim: Some(&world.sim),
            player: None,
            items: Some(&world.items),
            ui_lua: Some(&ui),
            cvars: &world.cvars,
        },
    )
    .expect("base save with ui_lua");
    let bare = format!("gwe-t1-ui-bare-{}", std::process::id());
    write_variant(&mut store, &base, &bare, |file| {
        assert!(file.remove_section(SECTION_EQUIPMENT).is_some());
        assert!(file.remove_section(SECTION_DIALOGS).is_some());
    });

    // Dirty the live handles: equipped outfit and dialogue progress.
    let api = ui.api();
    let equipment = api.equipment().clone();
    let dialogs = api.dialogs().clone();
    world
        .items
        .shared_inventory()
        .add("alfa_outfit", 1);
    equipment
        .equip(&world.items.shared_inventory(), "alfa_outfit")
        .expect("alfa outfit equips on the real root");
    assert!(!equipment.equipped().is_empty());
    dialogs.set_info("reset_probe_info", true);
    dialogs.set_relation(7);
    dialogs.set_faction(Some("bandit"));

    {
        let mut targets = LoadTargets {
            props: None,
            sim: Some(&mut world.sim),
            player: None,
            items: Some(&mut world.items),
            ui_lua: Some(&mut ui),
            cull: None,
            cvars: &world.cvars,
        };
        load_slot(&mut store, &bare, &mut targets).expect("bare save loads");
    }
    assert!(
        equipment.equipped().is_empty(),
        "missing Equipment section must reset the equipment of the previous world"
    );
    assert!(
        !dialogs.has_info("reset_probe_info"),
        "missing Dialogs section must reset infos of the previous world"
    );
    assert_eq!(dialogs.relation(), 0);
    assert_eq!(dialogs.faction(), None);

    let _ = store.slot_manager().delete(&base);
    let _ = store.slot_manager().delete(&bare);
}

/// Exercise the F5/F9 owner paths with the actual inventory shared by the UI.
/// Selecting another copy of the same section must not change the saved copy.
#[test]
fn quick_load_restores_exact_equipped_copy_magazine_and_modules() {
    use std::time::{Duration, Instant};
    let Some(mut world) = World::new() else { return };
    let items = world.items.shared_items();
    let inv = world.items.shared_inventory();
    let mut ui = crate::ui_lua_app::LuaUiApp::load_overlay_only(
        REAL_ROOT, "rus", gwe_lua_api::SharedInput::default_map(),
        items.clone(), inv.clone(), world.items.shared_actor(), world.cvars.clone(),
    ).expect("overlay");
    let registry = items.registry();
    let db = gwe_items::EquipmentDb::from_config(registry.configs().expect("item configs"));
    let (weapon, ammo) = registry.defs().iter().find_map(|def| {
        let w = def.weapon.as_ref()?;
        db.slot_of(&def.section)?;
        if w.mag_size.unwrap_or_default() < 5 { return None; }
        let ammo = w.ammo_class.iter().find(|key| registry.get(key).is_some())?;
        Some((def.section.as_str(), ammo.as_str()))
    }).expect("equippable weapon with five compatible rounds");
    let (first, second) = inv.with_lock(|bag| {
        bag.add(weapon, 2);
        let a = bag.identify(weapon).unwrap();
        let b = bag.identify(weapon).unwrap();
        bag.wear(a, 200);
        bag.wear(b, 3500);
        bag.add(ammo, 1);
        assert!(bag.load_box(registry, b, ammo, 5));
        bag.add("acog", 1);
        assert!(bag.install_module(b, "acog"));
        (a, b)
    });
    let equipment = ui.api().equipment().clone();
    equipment.equip_instance(&inv, second).expect("equip second");
    let copies = || inv.with_lock(|bag| bag.instances().cloned().collect::<Vec<_>>());
    let saved = copies();
    assert!(saved.iter().any(|v| v.id == second && v.slot.is_some()));
    let saves = TempSaves::new("instance-f9");
    let mut store = saves.store(REAL_ROOT, Some(LEVEL));
    let world_id = crate::world_barrier::mount_world_at(world.sim.world_epoch());
    store.bind_world(world_id);
    submit_interactive_save(&mut store, QUICK_SLOT, &SaveInputs {
        renderer: None,
        props: None,
        ui_lua: Some(&ui), ..world.inputs()
    }, false).expect("F5");
    equipment.equip_instance(&inv, first).expect("swap copies");
    inv.with_lock(|bag| bag.wear(second, 1000));
    inv.set_money(0);
    assert_ne!(copies(), saved);
    let mut read = QuickRead::start(&mut store).expect("F9");
    let started = Instant::now();
    loop {
        let mut targets = LoadTargets {
            props: None,
            sim: Some(&mut world.sim), player: None, items: Some(&mut world.items),
            ui_lua: Some(&mut ui), cull: None, cvars: &world.cvars,
        };
        if let std::task::Poll::Ready(result) = read.poll(&mut store, &mut targets) {
            result.expect("install quick save");
            break;
        }
        assert!(started.elapsed() < Duration::from_secs(15));
        std::thread::sleep(Duration::from_millis(1));
    }
    crate::world_barrier::close_world(world_id);
    assert_eq!(inv.money(), 500);
    assert_eq!(copies(), saved);
    assert_eq!(inv.count(weapon), 1);
    assert_eq!(inv.count(ammo), 0);
    assert_eq!(inv.count("acog"), 0);
}
