use super::*;
use gwe_lua_api::{SharedDialogs, SharedInventory};
use gwe_sim::sim::{SimConfig, WorldSim};

fn exchange(
    host: &mut NetSession,
    client: &mut NetSession,
    sim: &WorldSim,
    ui: &SharedDialogs,
    action: u8,
) -> (bool, bool) {
    assert!(client.request_order(action));
    for _ in 0..1000 {
        host.poll();
        host.tick_orders(sim);
        client.poll();
        if let Some(reply) = client.receive_order(ui) {
            return reply;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    panic!("no response to order action {action}");
}

#[test]
#[ignore = "requires GW Factory, campaign XML and scripts"]
fn order_loopback_private_delivery_stash_and_resume() {
    let root = std::env::var("GWE_ROOT").unwrap();
    let sim = WorldSim::new(&SimConfig {
        root: root.clone(),
        level: "factory".into(),
        agents: 128,
        hz: 60,
        no_nav: true,
        combat: false,
        ..Default::default()
    })
    .unwrap();
    let identity = test_identity("factory");
    let mut host = NetSession::host(0, 2, "Host", identity.clone()).unwrap();
    host.prepare_order_books(&root, "factory");
    host.install_server_players(flat_session_players()).unwrap();
    host.set_reconnect_grace(Duration::from_secs(60));
    let addr = loopback_addr(&host);
    let mut alice = NetSession::client(&addr, "Same", identity.clone()).unwrap();
    let mut bob = NetSession::client(&addr, "Other", identity.clone()).unwrap();
    alice.enable_session_resume();
    bob.enable_session_resume();
    for _ in 0..1500 {
        host.poll();
        alice.poll();
        bob.poll();
        if alice.session_token().is_some() && bob.session_token().is_some() {
            break;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    let token = alice.session_token().unwrap();
    let a = alice.assigned_peer().unwrap();
    let b = bob.assigned_peer().unwrap();
    assert_ne!(a, b);
    let inv = SharedInventory::empty();
    let ui = SharedDialogs::from_root(&root, inv.clone());
    let other = SharedDialogs::from_root(&root, SharedInventory::empty());
    let (_, _, feet) = choose_session_shot(&sim).unwrap();
    for peer in [a, b] {
        host.server_players_mut()
            .unwrap()
            .set_peer_state(peer, floor_state(peer, feet));
    }
    assert_eq!(exchange(&mut host, &mut alice, &sim, &ui, 10), (true, true));
    let (id, section, count, reward, giver) = ui.live_delivery().unwrap();
    eprintln!("order test id={id} giver={giver} item={section} x{count} reward={reward}");
    assert!(exchange(&mut host, &mut alice, &sim, &ui, 0).1);
    assert!(ui
        .quest_journal(None)
        .iter()
        .any(|q| q.id == id && q.stage == "active"));
    assert!(exchange(&mut host, &mut bob, &sim, &other, 12).1);
    assert!(other.quest_journal(None).is_empty());
    assert!(host.save_orders().unwrap().is_some());
    alice.shutdown();
    assert!(pump(&mut host, &mut alice, |h, _| h.joined_count() == 1));
    let mut alice = NetSession::client(&addr, "Same", identity).unwrap();
    alice.resume_with_token(token);
    assert!(pump(&mut host, &mut alice, |_, c| c.session_token()
        == Some(token)));
    let a = alice.assigned_peer().unwrap();
    let ui = SharedDialogs::from_root(&root, inv.clone());
    assert!(exchange(&mut host, &mut alice, &sim, &ui, 12).1);
    assert!(ui
        .quest_journal(None)
        .iter()
        .any(|q| q.id == id && q.stage == "active"));
    host.server_players_mut()
        .unwrap()
        .set_peer_state(a, floor_state(a, feet));
    host.authority_mut()
        .items_mut()
        .install_inventory(a, vec![(section.clone(), count)]);
    assert!(exchange(&mut host, &mut alice, &sim, &ui, 10).0);
    let before = inv.money();
    let revision = alice.order_revision;
    assert!(exchange(&mut host, &mut alice, &sim, &ui, 1).1);
    assert_eq!(inv.money(), before + i64::from(reward));
    assert!(ui
        .quest_journal(None)
        .iter()
        .any(|q| q.id == id && q.stage == "completed"));
    alice.order_revision = revision;
    assert!(!exchange(&mut host, &mut alice, &sim, &ui, 1).1);
    assert_eq!(inv.money(), before + i64::from(reward));
    let boxes = ui.pending_stashes("factory");
    eprintln!("order test tick={} boxes={boxes:?}", sim.tick);
    let (_, pos) = boxes[0];
    host.server_players_mut()
        .unwrap()
        .set_peer_state(a, floor_state(a, [pos[0] + 10., pos[1], pos[2]]));
    assert!(!exchange(&mut host, &mut alice, &sim, &ui, 11).1);
    for peer in [a, b] {
        host.server_players_mut()
            .unwrap()
            .set_peer_state(peer, floor_state(peer, pos));
    }
    assert!(bob.request_order(11));
    assert!(exchange(&mut host, &mut alice, &sim, &ui, 11).1);
    assert!(ui.pending_stashes("factory").is_empty());
    assert!(!exchange(&mut host, &mut alice, &sim, &ui, 11).1);
    assert!(pump(&mut host, &mut bob, |_, c| c.order_inbox.is_some()));
    assert_eq!(bob.receive_order(&other), Some((false, false)));
    assert!(host.authority().items().peer_inventory(b).is_empty());
    assert!(!host.authority().items().peer_inventory(a).is_empty());
    assert!(other.quest_journal(None).is_empty());
}
