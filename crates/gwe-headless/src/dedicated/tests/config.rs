use super::*;
use gwe_net_session::player::PlayerConfig;
use gwe_render::ViewFocus;

// ---- settings / config parsing ----

#[test]
fn defaults_match_the_dedicated_spec() {
    let root = temp_root("defaults");
    let loaded = load_settings(root.to_str().unwrap(), &CliOverrides::default()).unwrap();
    assert!(loaded.config_path.is_none(), "no config file => defaults");
    assert!(loaded.warnings.is_empty());
    let s = loaded.settings;
    assert_eq!(s.port, net_app::DEFAULT_PORT);
    assert_eq!(s.max_clients, net_app::DEFAULT_MAX_CLIENTS);
    assert_eq!(s.name, DEFAULT_SERVER_NAME);
    assert_eq!(s.level, "factory");
    assert_eq!(s.tick_rate, TICK_HZ);
    assert_eq!(s.interest_radius, DEFAULT_INTEREST_RADIUS);
    assert_eq!(s.interest_hysteresis, DEFAULT_INTEREST_HYSTERESIS);
    assert_eq!(s.snapshot_hz, DEFAULT_SNAPSHOT_HZ);
    assert_eq!(s.send_budget_kbps, DEFAULT_SEND_BUDGET_KBPS);
    assert_eq!(s.near_fraction, DEFAULT_NEAR_FRACTION);
    assert_eq!(s.far_rate_divisor, DEFAULT_FAR_RATE_DIVISOR);
    assert_eq!(s.idle_rate_divisor, DEFAULT_IDLE_RATE_DIVISOR);
    assert_eq!(s.reconnect_grace_s, DEFAULT_RECONNECT_GRACE_S);
    assert_eq!(s.reconnect_grace_s, 45);
    assert!(!s.lan_beacon, "LAN beacon is opt-in by default");
    assert_eq!(s.lan_port, DEFAULT_LAN_PORT);
    assert_eq!(s.lan_port, 27016);
    let sim = SimSettings::default();
    assert_eq!(sim.agents, 1000);
    assert_eq!(sim.plan_budget, 32);
    assert_eq!(sim.plan_budget_us, 500);
    assert_eq!(sim.nav_budget, 32);
    assert_eq!(sim.alife_squads, 200);
    assert_eq!(sim.alife_rate, 60);
    assert_eq!(sim.lua_events, 200);
    assert_eq!(sim.lua_tick_interval, 60);
    assert!(sim.nav_pick_cheap);
    assert!(!sim.combat);
    assert!(!sim.alife);
    assert_eq!(sim.lua_module, None);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn ltx_server_section_is_parsed_and_cli_overrides_win() {
    let root = temp_root("ltx");
    write_config(
        &root,
        "; dedicated server settings\r\n[server]\r\nport = 27160\r\nmax_clients = 4\r\nname = \"Factory One\"\r\nlevel = factory\r\ntick_rate = 60\r\ninterest_radius = 180.5\r\ninterest_hysteresis = 20\r\nsnapshot_hz = 25\r\nsend_budget_kbps = 48\r\nnear_fraction = 0.25\r\nfar_rate_divisor = 3\r\nidle_rate_divisor = 6\r\nreconnect_grace_s = 90\r\nlan_beacon = yes\r\nlan_port = 27020\r\n",
    );
    let loaded = load_settings(root.to_str().unwrap(), &CliOverrides::default()).unwrap();
    assert!(loaded.config_path.is_some());
    assert!(loaded.warnings.is_empty(), "{:?}", loaded.warnings);
    let s = &loaded.settings;
    assert_eq!(s.port, 27160);
    assert_eq!(s.max_clients, 4);
    assert_eq!(s.name, "Factory One");
    assert_eq!(s.level, "factory");
    assert_eq!(s.tick_rate, 60);
    assert_eq!(s.interest_radius, 180.5);
    assert_eq!(s.interest_hysteresis, 20.0);
    assert_eq!(s.snapshot_hz, 25);
    assert_eq!(s.send_budget_kbps, 48.0);
    assert_eq!(s.near_fraction, 0.25);
    assert_eq!(s.far_rate_divisor, 3);
    assert_eq!(s.idle_rate_divisor, 6);
    assert_eq!(s.reconnect_grace_s, 90);
    assert!(s.lan_beacon);
    assert_eq!(s.lan_port, 27020);

    // CLI wins over every LTX key.
    let cli = CliOverrides {
        port: Some(27200),
        max_clients: Some(2),
        name: Some("CLI Name".to_owned()),
        level: Some("labx8".to_owned()),
        config: None,
        send_budget_kbps: Some(32.0),
        ..CliOverrides::default()
    };
    let loaded = load_settings(root.to_str().unwrap(), &cli).unwrap();
    let s = loaded.settings;
    assert_eq!(s.port, 27200);
    assert_eq!(s.max_clients, 2);
    assert_eq!(s.name, "CLI Name");
    assert_eq!(s.level, "labx8");
    assert_eq!(s.send_budget_kbps, 32.0);
    // Non-overridden LTX keys still apply.
    assert_eq!(s.interest_radius, 180.5);
    assert_eq!(s.snapshot_hz, 25);
    assert_eq!(s.reconnect_grace_s, 90);
    assert!(s.lan_beacon);
    assert_eq!(s.lan_port, 27020);

    // 23C CLI overrides: reconnect grace + LAN beacon switch/port.
    let cli = CliOverrides {
        reconnect_grace_s: Some(0),
        lan_beacon: Some(false),
        lan_port: Some(27123),
        ..CliOverrides::default()
    };
    let loaded = load_settings(root.to_str().unwrap(), &cli).unwrap();
    assert_eq!(loaded.settings.reconnect_grace_s, 0);
    assert!(!loaded.settings.lan_beacon);
    assert_eq!(loaded.settings.lan_port, 27123);

    // Explicit `--config` resolves relative to the root and missing is an error.
    let custom = root.join("appdata").join("custom.ltx");
    std::fs::write(&custom, "[server]\nport = 27300\nlevel = labx8\n").unwrap();
    let cli = CliOverrides {
        config: Some("appdata/custom.ltx".to_owned()),
        ..CliOverrides::default()
    };
    let loaded = load_settings(root.to_str().unwrap(), &cli).unwrap();
    assert_eq!(loaded.settings.port, 27300);
    assert_eq!(loaded.settings.level, "labx8");
    assert_eq!(loaded.settings.max_clients, net_app::DEFAULT_MAX_CLIENTS);
    let cli = CliOverrides {
        config: Some("appdata/nope.ltx".to_owned()),
        ..CliOverrides::default()
    };
    let err = load_settings(root.to_str().unwrap(), &cli).unwrap_err();
    assert!(err.contains("cannot read config"), "{err}");

    // Unknown keys are warnings, not errors.
    write_config(&root, "[server]\nport = 27015\nfoo = bar\n");
    let loaded = load_settings(root.to_str().unwrap(), &CliOverrides::default()).unwrap();
    assert_eq!(loaded.warnings.len(), 1);
    assert!(loaded.warnings[0].contains("foo"), "{:?}", loaded.warnings);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn settings_validation_rejects_bad_values() {
    let root = temp_root("bad");
    let root_str = root.to_str().unwrap().to_owned();
    let bad_ltx: &[(&str, &str)] = &[
        ("[other]\nport = 1\n", "missing [server]"),
        ("[server]\nport = 70000\n", "port"),
        ("[server]\nport = -1\n", "port"),
        ("[server]\nport = abc\n", "port"),
        ("[server]\nmax_clients = 0\n", "max_clients"),
        ("[server]\nmax_clients = 65\n", "max_clients"),
        ("[server]\nmax_clients = many\n", "max_clients"),
        ("[server]\nname = \"\"\n", "name"),
        ("[server]\nname = \"a\u{1}b\"\n", "name"),
        ("[server]\nlevel = ../secret\n", "level"),
        ("[server]\nlevel = a/b\n", "level"),
        ("[server]\ntick_rate = 30\n", "tick_rate"),
        ("[server]\ninterest_radius = 0\n", "interest_radius"),
        ("[server]\ninterest_radius = -5\n", "interest_radius"),
        ("[server]\ninterest_radius = NaN\n", "interest_radius"),
        ("[server]\ninterest_hysteresis = -1\n", "interest_hysteresis"),
        ("[server]\nsnapshot_hz = 0\n", "snapshot_hz"),
        ("[server]\nsnapshot_hz = 120\n", "snapshot_hz"),
        ("[server]\nsend_budget_kbps = -1\n", "send_budget_kbps"),
        ("[server]\nsend_budget_kbps = NaN\n", "send_budget_kbps"),
        ("[server]\nsend_budget_kbps = huge\n", "send_budget_kbps"),
        ("[server]\nnear_fraction = -0.1\n", "near_fraction"),
        ("[server]\nnear_fraction = 1.5\n", "near_fraction"),
        ("[server]\nfar_rate_divisor = 0\n", "far_rate_divisor"),
        ("[server]\nfar_rate_divisor = 9\n", "far_rate_divisor"),
        ("[server]\nidle_rate_divisor = 0\n", "idle_rate_divisor"),
        ("[server]\nreconnect_grace_s = 601\n", "reconnect_grace_s"),
        ("[server]\nreconnect_grace_s = -1\n", "reconnect_grace_s"),
        ("[server]\nreconnect_grace_s = soon\n", "reconnect_grace_s"),
        ("[server]\nlan_beacon = maybe\n", "lan_beacon"),
        ("[server]\nlan_port = 0\n", "lan_port"),
        ("[server]\nlan_port = 70000\n", "lan_port"),
        ("[server]\nlan_port = abc\n", "lan_port"),
    ];
    for (text, needle) in bad_ltx {
        write_config(&root, text);
        let err = load_settings(&root_str, &CliOverrides::default())
            .expect_err(&format!("must reject: {text}"));
        assert!(
            err.to_lowercase().contains(&needle.to_lowercase()),
            "{text:?}: error '{err}' must mention '{needle}'"
        );
    }
    // CLI validation too.
    write_config(&root, "[server]\nport = 27015\n");
    let cli = CliOverrides {
        name: Some("   ".to_owned()),
        ..CliOverrides::default()
    };
    assert!(load_settings(&root_str, &cli).unwrap_err().contains("--name"));
    let cli = CliOverrides {
        max_clients: Some(65),
        ..CliOverrides::default()
    };
    assert!(load_settings(&root_str, &cli)
        .unwrap_err()
        .contains("--max-clients"));
    let cli = CliOverrides {
        level: Some("..".to_owned()),
        ..CliOverrides::default()
    };
    assert!(load_settings(&root_str, &cli)
        .unwrap_err()
        .contains("--level"));
    let cli = CliOverrides {
        send_budget_kbps: Some(-1.0),
        ..CliOverrides::default()
    };
    assert!(load_settings(&root_str, &cli)
        .unwrap_err()
        .contains("--send-budget-kbps"));
    let cli = CliOverrides {
        reconnect_grace_s: Some(MAX_RECONNECT_GRACE_S + 1),
        ..CliOverrides::default()
    };
    assert!(load_settings(&root_str, &cli)
        .unwrap_err()
        .contains("--reconnect-grace-s"));
    let cli = CliOverrides {
        lan_port: Some(0),
        ..CliOverrides::default()
    };
    assert!(load_settings(&root_str, &cli)
        .unwrap_err()
        .contains("--lan-port"));
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn spawn_feet_and_level_focus_helpers() {
    let cfg = PlayerConfig::default();
    let focus = ViewFocus::from_aabb([-10.0, -2.0, 0.0, 10.0, 6.0, 20.0]);
    let feet = spawn_feet(focus, &cfg);
    assert!((feet[0] - 0.0).abs() < 1e-6);
    assert!((feet[1] - (2.0 - cfg.capsule_center_offset())).abs() < 1e-6);
    assert!((feet[2] - 10.0).abs() < 1e-6);
    // Missing level -> default focus, no panic.
    let f = level_focus(r"Z:\no\such\root", "factory");
    let default_focus = ViewFocus::default();
    assert_eq!(f.center, default_focus.center);
    assert_eq!(f.radius, default_focus.radius);
    // Missing spawn -> empty items + warning, no panic.
    let (items, warning) = load_level_items(r"Z:\no\such\root", "factory");
    assert!(items.is_empty());
    assert!(warning.is_some());
}
