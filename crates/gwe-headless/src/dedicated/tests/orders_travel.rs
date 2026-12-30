use super::*;
use gwe_lua_api::{SharedDialogs, SharedInventory};

#[test]
#[ignore = "requires GWE_ORDER_TRAVEL_ROOT with the GW campaign overlay and both levels"]
fn dedicated_private_order_survives_udp_rotation() {
    let Ok(asset_root) = std::env::var("GWE_ORDER_TRAVEL_ROOT") else {
        eprintln!("skipping dedicated order rotation: GWE_ORDER_TRAVEL_ROOT is unset");
        return;
    };
    #[cfg(windows)]
    let asset_root = asset_root.replace('/', r"\");
    let source = "l01_escape";
    let destination = "l02_garbage";
    let profile = TempProfile::from_assets("order-travel", Path::new(&asset_root));
    let root = profile.path_str();
    let mut options = dedicated_options(source);
    options.root = root.clone();
    options.demo_item = false;
    options.sim.combat = false;
    options.save = Some(unique_slot("order-travel"));
    options.travel_route = vec![destination.into(), source.into()];
    options.travel_wait_peers = 2;

    let source_map = net_app::session_map(&root, &net_app::WorldMap::ready(source)).unwrap();
    let destination_map =
        net_app::session_map(&root, &net_app::WorldMap::ready(destination)).unwrap();
    let mut server = DedicatedServer::start(&options).unwrap();
    let addr = server.connect_addr().unwrap();
    let mut alice = resumable_client(&addr, "Alice", &source_map.network_identity());
    assert!(pump_until(&mut server, &mut [&mut alice], |_, clients| {
        clients[0].is_connected()
    }));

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
