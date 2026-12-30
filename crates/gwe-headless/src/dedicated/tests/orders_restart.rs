use super::*;

#[test]
#[ignore = "requires Factory and the GW campaign overlay"]
fn dedicated_private_orders_resume_after_server_restart() {
    use gwe_lua_api::{SharedDialogs, SharedInventory};
    assert!(real_assets());
    let level = "factory";
    let profile = TempProfile::new("order-restart");
    let slot = unique_slot("orders");
    let mut options = dedicated_options(level);
    options.root = profile.path_str();
    options.sim.agents = 64;
    options.sim.combat = false;
    options.cli.reconnect_grace_s = Some(60);
    options.save = Some(slot.clone());
    let identity = real_identity(level);
    let mut server = DedicatedServer::start(&options).unwrap();
    let mut alice = resumable_client(&server.connect_addr().unwrap(), "Alice", &identity);
    assert!(pump_until(&mut server, &mut [&mut alice], |_, c| c[0]
        .session_token()
        .is_some()));
    let peer = alice.assigned_peer().unwrap();
    let token = alice.session_token().unwrap();
    let sim = server.sim();
    let pos = (0..sim.agent_count())
        .find_map(|i| {
            let p = sim.agent_position(i)?;
            let eye = [p.x + 0.8, p.y + 0.6, p.z];
            (sim.agent_alive(i) && !sim.is_hostile_to_player(i) && sim.net_line_of_sight(eye, i))
                .then_some([eye[0], eye[1] - 0.9, eye[2]])
        })
        .expect("living giver");
    server
        .session_mut()
        .server_players_mut()
        .unwrap()
        .set_peer_state(peer, moved_state(peer, pos));
    let ui = SharedDialogs::from_root(REAL_ROOT, SharedInventory::empty());
    for action in [10, 0] {
        assert!(alice.request_order(action));
        assert!(
            pump_until(&mut server, &mut [&mut alice], |_, c| {
                c[0].receive_order(&ui).is_some_and(|(_, ok)| ok)
            }),
            "action {action}"
        );
    }
    let job = ui
        .quest_journal(None)
        .into_iter()
        .find(|q| q.stage == "active")
        .unwrap();
    let saved = server.finish().save.unwrap();
    assert!(saved.sections.iter().any(|s| s == "PlayerOrders"));
    drop(server);
    alice.shutdown();
    options.save = None;
    options.load = Some(slot.clone());
    let mut server = DedicatedServer::start(&options).unwrap();
    let addr = server.connect_addr().unwrap();
    // Name and recycled peer ID are insufficient to recover the held session.
    let mut fresh = resumable_client(&addr, "Alice", &identity);
    assert!(pump_until(&mut server, &mut [&mut fresh], |_, c| c[0]
        .session_token()
        .is_some()));
    let fresh_ui = SharedDialogs::from_root(REAL_ROOT, SharedInventory::empty());
    assert!(fresh.request_order(12));
    assert!(pump_until(&mut server, &mut [&mut fresh], |_, c| c[0]
        .receive_order(&fresh_ui)
        .is_some()));
    assert!(fresh_ui.quest_journal(None).is_empty());
    let mut resumed = resumable_client(&addr, "Alice", &identity);
    resumed.resume_with_token(token);
    assert!(pump_until(
        &mut server,
        &mut [&mut fresh, &mut resumed],
        |_, c| c[1].session_token() == Some(token)
    ));
    let restored = SharedDialogs::from_root(REAL_ROOT, SharedInventory::empty());
    assert!(resumed.request_order(12));
    assert!(pump_until(
        &mut server,
        &mut [&mut fresh, &mut resumed],
        |_, c| c[1].receive_order(&restored).is_some()
    ));
    assert_eq!(restored.quest_journal(None), vec![job]);
    assert_eq!(server.finish().reconnect_resumed, 1);
    let _ = profile.slot_manager().delete(&slot);
}
