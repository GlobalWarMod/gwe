use super::*;
use gwe_lua_api::{SharedDialogs, SharedInventory};

#[test]
#[ignore = "requires GWE_ORDER_TRAVEL_ROOT with the GW campaign overlay and both levels"]
fn dedicated_private_order_survives_udp_rotation() {
    order_rotation(false);
}

#[test]
#[ignore = "requires GWE_ORDER_TRAVEL_ROOT with the GW campaign overlay and both levels"]
fn dedicated_order_disconnect_during_travel_vote() {
    order_rotation(true);
}

fn order_rotation(interrupt: bool) {
    let Ok(asset_root) = std::env::var("GWE_ORDER_TRAVEL_ROOT") else {
        eprintln!("skipping dedicated order rotation: GWE_ORDER_TRAVEL_ROOT is unset");
        return;
    };
    #[cfg(windows)]
    let asset_root = asset_root.replace('/', r"\");
    let source = "l01_escape";
    let destination = "l02_garbage";
    let child = std::env::var("GWE_TEST_CRASH_PROFILE").ok();
    let profile = child
        .is_none()
        .then(|| TempProfile::from_assets("order-travel", Path::new(&asset_root)));
    let root = child
        .clone()
        .unwrap_or_else(|| profile.as_ref().unwrap().path_str());
    let mut options = dedicated_options(source);
    options.root = root.clone();
    options.demo_item = false;
    options.cli.reconnect_grace_s = Some(60);
    options.sim.combat = false;
    options.save = Some(unique_slot("order-travel"));
    options.travel_route = vec![destination.into(), source.into()];
    options.travel_wait_peers = 2;

    if child.is_some() {
        options.sim.lua_module = Some("gwe_campaign".into());
        options.save = Some("crash".into());
    }
    let source_map = net_app::session_map(&root, &net_app::WorldMap::ready(source)).unwrap();
    let destination_map =
        net_app::session_map(&root, &net_app::WorldMap::ready(destination)).unwrap();
    let mut server = DedicatedServer::start(&options).unwrap();
    let addr = server.connect_addr().unwrap();
    let mut alice = resumable_client(&addr, "Alice", &source_map.network_identity());
    assert!(pump_until(&mut server, &mut [&mut alice], |_, clients| {
        clients[0].session_token().is_some()
    }));

    let token = alice.session_token().unwrap();
    let identity = source_map.network_identity();
    let peer = alice.assigned_peer().unwrap();
    let sim = server.sim();
    let pos = (0..sim.agent_count())
        .find_map(|i| {
            let p = sim.agent_position(i)?;
            [
                [0.8, 0.6, 0.0],
                [0.0, 0.6, 0.8],
                [-0.8, 0.6, 0.0],
                [0.0, 0.6, -0.8],
            ]
            .into_iter()
            .find_map(|[x, y, z]| {
                let eye = [p.x + x, p.y + y, p.z + z];
                (sim.agent_alive(i)
                    && !sim.is_hostile_to_player(i)
                    && sim.net_line_of_sight(eye, i))
                .then_some([eye[0], eye[1] - 0.9, eye[2]])
            })
        })
        .expect("living giver in reach");
    server
        .session_mut()
        .server_players_mut()
        .unwrap()
        .set_peer_state(peer, moved_state(peer, pos));

    let alice_ui = SharedDialogs::from_root(&root, SharedInventory::empty());
    for action in [10, 0] {
        assert!(alice.request_order(action));
        assert!(
            pump_until(&mut server, &mut [&mut alice], |_, clients| {
                clients[0]
                    .receive_order(&alice_ui)
                    .is_some_and(|(_, ok)| ok)
            }),
            "order action {action}"
        );
    }
    let job = alice_ui
        .quest_journal(None)
        .into_iter()
        .find(|quest| quest.stage == "active")
        .expect("accepted order on the source level");

    if child.is_some() {
        server.durable_test_checkpoint();
        std::fs::write(Path::new(&root).join("owner"), format!("{token}\n{job:?}")).unwrap();
    }
    let mut bob = resumable_client(&addr, "Bob", &source_map.network_identity());
    for (destination, destination_map) in [(destination, destination_map), (source, source_map)] {
        assert!(
            pump_until(&mut server, &mut [&mut alice, &mut bob], |_, clients| {
                clients.iter().all(|client| {
                    client
                        .travel_target()
                        .is_some_and(|(level, _)| level == destination)
                })
            }),
            "both clients receive the travel offer"
        );
        if interrupt {
            // One client voted yes, the owner disappears before voting.
            bob.travel_ready(destination_map.clone()).unwrap();
            // Leave Alice's UDP socket open without polling or sending Goodbye.
            // A graceful shutdown would bypass the lost-peer timeout path.
            let started = std::time::Instant::now();
            while server.session().joined_count() != 1
                || server.session().travel_target().is_some()
                || bob.travel_target().is_some()
            {
                assert!(
                    started.elapsed() < Duration::from_secs(60),
                    "lost peer blocked travel"
                );
                server.tick_once();
                pump_client(&mut bob);
                std::thread::sleep(Duration::from_millis(12));
            }
            eprintln!("lost peer rollback {:?}", started.elapsed());
            drop(alice);
            assert_eq!(server.level(), source);
            assert!(bob.is_connected());
            assert!(bob.request_order(12));
            let other = SharedDialogs::from_root(&root, SharedInventory::empty());
            assert!(pump_until(&mut server, &mut [&mut bob], |_, c| c[0]
                .receive_order(&other)
                == Some((false, true))));
            assert!(other.quest_journal(None).is_empty());
            let mut resumed = resumable_client(&addr, "Alice", &identity);
            resumed.resume_with_token(token);
            assert!(pump_until(
                &mut server,
                &mut [&mut resumed, &mut bob],
                |_, c| c[0].session_token() == Some(token)
            ));
            let ui = SharedDialogs::from_root(&root, SharedInventory::empty());
            assert!(resumed.request_order(12));
            assert!(pump_until(
                &mut server,
                &mut [&mut resumed, &mut bob],
                |_, c| c[0].receive_order(&ui) == Some((false, true))
            ));
            assert_eq!(ui.quest_journal(None), vec![job]);
            assert_eq!(server.level(), source);
            let saved = server.finish().save.unwrap();
            assert!(saved.sections.iter().any(|s| s == "PlayerOrders"));
            assert!(
                !saved
                    .sections
                    .iter()
                    .any(|s| s == &format!("Campaign/{source}"))
            );
            return;
        }
        for client in [&mut alice, &mut bob] {
            client.travel_ready(destination_map.clone()).unwrap();
        }
        assert!(
            pump_until(&mut server, &mut [&mut alice, &mut bob], |_, clients| {
                clients.iter().all(|client| client.travel_committed())
            }),
            "both clients receive the destination commit"
        );
        assert_eq!(server.level(), destination);
        for client in [&mut alice, &mut bob] {
            client.travel_finish(None).unwrap();
        }
        assert_eq!(alice.assigned_peer(), Some(peer));

        let arrived_ui = SharedDialogs::from_root(&root, SharedInventory::empty());
        let bob_ui = SharedDialogs::from_root(&root, SharedInventory::empty());
        if destination != source {
            assert!(bob.request_order(12));
        }
        let mut alice_received = false;
        let mut bob_received = false;
        assert!(
            pump_until(&mut server, &mut [&mut alice, &mut bob], |_, clients| {
                alice_received |= clients[0].receive_order(&arrived_ui).is_some();
                bob_received |= clients[1].receive_order(&bob_ui).is_some();
                alice_received && bob_received
            }),
            "both clients receive their destination journals"
        );
        assert_eq!(arrived_ui.quest_journal(None), vec![job.clone()]);
        assert!(bob_ui.quest_journal(None).is_empty());
    }
    server.finish();
}

#[test]
#[ignore = "requires GWE_ORDER_TRAVEL_ROOT with both campaign maps"]
fn dedicated_crash_rotation() {
    if std::env::var_os("GWE_TEST_CRASH_PROFILE").is_some() {
        order_rotation(false);
        panic!("child missed crash boundary");
    }
    let root = std::env::var("GWE_ORDER_TRAVEL_ROOT").unwrap();
    #[cfg(windows)]
    let root = root.replace('/', r"\");
    for phase in ["prepared", "installed", "publishing", "published"] {
        let profile = TempProfile::from_assets("travel-kill", Path::new(&root));
        let dir = profile.path_str();
        let marker = Path::new(&dir).join("ready");
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["dedicated_crash_rotation", "--ignored", "--nocapture"])
            .env("GWE_TEST_CRASH_PROFILE", &dir)
            .env("GWE_TEST_CRASH_PHASE", phase)
            .spawn()
            .unwrap();
        let start = std::time::Instant::now();
        while std::fs::read_to_string(&marker).as_deref().ok() != Some(phase) {
            assert!(
                child.try_wait().unwrap().is_none(),
                "child exited before {phase}"
            );
            if start.elapsed() > Duration::from_secs(120) {
                let _ = child.kill();
                let _ = child.wait();
                panic!("timeout before {phase}");
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        child.kill().unwrap();
        assert!(!child.wait().unwrap().success());
        let owner = std::fs::read_to_string(Path::new(&dir).join("owner")).unwrap();
        let (token, job) = owner.split_once('\n').unwrap();
        let token: u64 = token.parse().unwrap();
        let level = if phase == "published" {
            "l02_garbage"
        } else {
            "l01_escape"
        };
        let mut opts = dedicated_options(level);
        opts.root = dir.clone();
        opts.cli.reconnect_grace_s = Some(60);
        opts.demo_item = false;
        opts.sim.combat = false;
        opts.sim.lua_module = Some("gwe_campaign".into());
        opts.load = Some("crash".into());
        let mut server = DedicatedServer::start(&opts).unwrap();
        assert_eq!(server.level(), level);
        let info = server.loaded_save().unwrap();
        assert_eq!(
            info.sections
                .iter()
                .filter(|s| s.starts_with("Campaign/"))
                .count(),
            usize::from(phase == "published")
        );
        assert!(!info.sections.contains(&format!("Campaign/{level}")));
        let map = net_app::session_map(&dir, &net_app::WorldMap::ready(level)).unwrap();
        let mut alice = resumable_client(
            &server.connect_addr().unwrap(),
            "Alice",
            &map.network_identity(),
        );
        alice.resume_with_token(token);
        assert!(pump_until(&mut server, &mut [&mut alice], |_, c| c[0]
            .session_token()
            == Some(token)));
        let ui = SharedDialogs::from_root(&dir, SharedInventory::empty());
        assert!(alice.request_order(12));
        assert!(pump_until(&mut server, &mut [&mut alice], |_, c| c[0]
            .receive_order(&ui)
            .is_some()));
        let rows = ui.quest_journal(None);
        assert_eq!(rows.len(), 1);
        assert_eq!(format!("{:?}", rows[0]), job);
        eprintln!("recovered phase={phase} level={level} job={}", rows[0].id);
        server.finish();
    }
}
