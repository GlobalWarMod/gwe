use super::*;
use gwe_lua_api::{SharedDialogs, SharedInventory};
use gwe_sim::sim::{SimConfig, WorldSim};

fn exchange(
    host: &mut NetSession,
    client: &mut NetSession,
    sim: &mut WorldSim,
    ui: &SharedDialogs,
    action: u8,
) -> (bool, bool) {
    assert!(client.request_order(action));
    for _ in 0..1000 {
        host.poll();
        host.tick_orders(sim);
        client.poll();
        if let Some((open, ok, offer)) = client.receive_order_with_offer(ui) {
            if ok && matches!(action, 14 | 15) {
                assert!(open);
                assert_eq!(offer, if action == 14 { 15 } else { 14 });
            }
            return (open, ok);
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    panic!("no response to order action {action}");
}

fn sorted_stacks(stacks: &[(String, u32)]) -> Vec<(String, u32)> {
    let mut stacks = stacks.to_vec();
    stacks.sort_unstable();
    stacks
}

#[test]
#[ignore = "requires GW Factory, campaign XML and scripts"]
fn order_loopback_private_delivery_stash_and_resume() {
    let root = std::env::var("GWE_ROOT").unwrap();
    let mut sim = WorldSim::new(&SimConfig {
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
    assert!(exchange(&mut host, &mut alice, &mut sim, &ui, 10).0);
    // Both players see the same offer before either has hired the NPC.
    assert!(exchange(&mut host, &mut bob, &mut sim, &other, 10).0);
    assert_eq!(ui.live_delivery().unwrap().4, other.live_delivery().unwrap().4);
    assert!(exchange(&mut host, &mut alice, &mut sim, &ui, 14).1);
    assert!(!exchange(&mut host, &mut bob, &mut sim, &other, 14).1);
    assert!(sim.has_escorts());
    assert!(exchange(&mut host, &mut bob, &mut sim, &other, 10).0);
    assert!(!exchange(&mut host, &mut bob, &mut sim, &other, 15).1);
    assert!(!exchange(&mut host, &mut alice, &mut sim, &ui, 14).1);
    assert!(exchange(&mut host, &mut alice, &mut sim, &ui, 10).0);
    assert!(exchange(&mut host, &mut alice, &mut sim, &ui, 15).1);
    assert!(!sim.has_escorts());
    // Moving out of reach after opening the panel invalidates the action.
    assert!(exchange(&mut host, &mut bob, &mut sim, &other, 10).0);
    let mut far = feet;
    far[0] += 12.;
    host.server_players_mut().unwrap().set_peer_state(b, floor_state(b, far));
    assert!(!exchange(&mut host, &mut bob, &mut sim, &other, 14).1);
    assert!(!sim.has_escorts());
    host.server_players_mut().unwrap().set_peer_state(b, floor_state(b, feet));
    assert!(exchange(&mut host, &mut bob, &mut sim, &other, 10).0);
    assert!(exchange(&mut host, &mut bob, &mut sim, &other, 14).1);
    assert!(exchange(&mut host, &mut bob, &mut sim, &other, 15).1);
    assert!(!sim.has_escorts());
    assert_eq!(exchange(&mut host, &mut alice, &mut sim, &ui, 10), (true, true));
    let (id, section, count, reward, giver) = ui.live_delivery().unwrap();
    eprintln!("order test id={id} giver={giver} item={section} x{count} reward={reward}");
    assert!(exchange(&mut host, &mut alice, &mut sim, &ui, 0).1);
    assert!(ui
        .quest_journal(None)
        .iter()
        .any(|q| q.id == id && q.stage == "active"));
    assert!(exchange(&mut host, &mut bob, &mut sim, &other, 12).1);
    assert!(other.quest_journal(None).is_empty());
    assert!(host.save_orders().unwrap().is_some());
    alice.shutdown();
    assert!(pump(&mut host, &mut alice, |h, _| h.joined_count() == 1));
    let mut alice = NetSession::client(&addr, "Same", identity.clone()).unwrap();
    alice.resume_with_token(token);
    assert!(pump(&mut host, &mut alice, |_, c| c.session_token()
        == Some(token)));
    let a = alice.assigned_peer().unwrap();
    let ui = SharedDialogs::from_root(&root, inv.clone());
    assert!(exchange(&mut host, &mut alice, &mut sim, &ui, 12).1);
    assert!(ui
        .quest_journal(None)
        .iter()
        .any(|q| q.id == id && q.stage == "active"));
    host.server_players_mut()
        .unwrap()
        .set_peer_state(a, floor_state(a, feet));
    host.authority_mut()
        .items_mut()
        .install_inventory(a, vec![(section.clone(), count + 1)]);
    assert!(exchange(&mut host, &mut alice, &mut sim, &ui, 10).0);
    let before = inv.money();
    let revision = alice.order_revision;
    let mut payout_stacks = std::collections::BTreeMap::from([(section.clone(), 1)]);
    for prize in ui.live_prizes() {
        *payout_stacks.entry(prize).or_default() += 1;
    }
    let payout_stacks: Vec<_> = payout_stacks.into_iter().collect();

    // Let the server commit the UDP request without polling the client's reply.
    assert!(alice.request_order(1));
    for _ in 0..1000 {
        host.poll();
        host.tick_orders(&mut sim);
        if host.order_revisions[&a] != revision {
            break;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    let paid = before + i64::from(reward);
    assert_eq!(host.order_inventories[&a].money(), paid);
    assert_eq!(
        sorted_stacks(host.authority().items().peer_inventory(a)),
        payout_stacks
    );
    let book = &host.order_books[&a];
    assert!(book
        .quest_journal(None)
        .iter()
        .any(|q| q.id == id && q.stage == "completed"));
    let boxes = book.pending_stashes("factory");
    assert_eq!(boxes.len(), 1);
    assert!(alice.order_inbox.is_none());
    assert_eq!(inv.money(), before);
    assert_eq!(inv.list(), vec![(section, count + 1)]);
    assert!(ui.pending_stashes("factory").is_empty());

    alice.shutdown();
    assert!(pump(&mut host, &mut alice, |h, _| h.joined_count() == 1));
    drop(alice);
    let mut alice = NetSession::client(&addr, "Same", identity).unwrap();
    alice.resume_with_token(token);
    assert!(pump(&mut host, &mut alice, |_, c| c.session_token()
        == Some(token)));
    let a = alice.assigned_peer().unwrap();
    let ui = SharedDialogs::from_root(&root, inv.clone());
    alice.order_revision = revision;
    assert!(!exchange(&mut host, &mut alice, &mut sim, &ui, 1).1);
    assert_eq!(inv.money(), paid);
    assert_eq!(sorted_stacks(&inv.list()), payout_stacks);
    assert_eq!(
        sorted_stacks(host.authority().items().peer_inventory(a)),
        payout_stacks
    );
    assert!(ui
        .quest_journal(None)
        .iter()
        .any(|q| q.id == id && q.stage == "completed"));
    assert_eq!(ui.pending_stashes("factory"), boxes);
    let (_, pos) = boxes[0];
    host.server_players_mut()
        .unwrap()
        .set_peer_state(a, floor_state(a, [pos[0] + 10., pos[1], pos[2]]));
    assert!(!exchange(&mut host, &mut alice, &mut sim, &ui, 11).1);
    for peer in [a, b] {
        host.server_players_mut()
            .unwrap()
            .set_peer_state(peer, floor_state(peer, pos));
    }
    // A personal stash must stay pending if the grant would break the
    // dedicated save boundary. Freeing space permits a single later claim.
    let full: Vec<_> = (0..1024)
        .map(|i| (format!("filler_{i:04}_{}", "x".repeat(36)), 1))
        .collect();
    host.authority_mut()
        .items_mut()
        .install_inventory(a, full.clone());
    assert!(!exchange(&mut host, &mut alice, &mut sim, &ui, 11).1);
    assert_eq!(inv.list(), full);
    assert_eq!(ui.pending_stashes("factory"), boxes);
    assert_eq!(inv.money(), paid);
    host.authority_mut()
        .items_mut()
        .install_inventory(a, payout_stacks.clone());
    assert!(bob.request_order(11));
    assert!(exchange(&mut host, &mut alice, &mut sim, &ui, 11).1);
    assert!(ui.pending_stashes("factory").is_empty());
    let claimed_stacks = inv.list();
    assert_ne!(sorted_stacks(&claimed_stacks), payout_stacks);
    assert!(!exchange(&mut host, &mut alice, &mut sim, &ui, 11).1);
    assert_eq!(inv.list(), claimed_stacks);
    assert_eq!(inv.money(), paid);
    assert!(pump(&mut host, &mut bob, |_, c| c.order_inbox.is_some()));
    assert_eq!(bob.receive_order(&other), Some((false, false)));
    assert!(host.authority().items().peer_inventory(b).is_empty());
    assert_eq!(host.authority().items().peer_inventory(a), claimed_stacks);
    assert!(other.quest_journal(None).is_empty());
}

#[test]
#[ignore = "requires GW Factory, campaign XML and scripts"]
fn order_loopback_orders_round_trip() {
    let root = std::env::var("GWE_ROOT").unwrap();
    let mut sim = WorldSim::new(&SimConfig {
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
    assert!(pump(&mut host, &mut alice, |h, c| h.joined_count() == 1
        && c.is_connected()));
    let peer = alice.assigned_peer().unwrap();
    let inv = SharedInventory::empty();
    let ui = SharedDialogs::from_root(&root, inv.clone());
    let (_, _, feet) = choose_session_shot(&sim).unwrap();
    host.server_players_mut()
        .unwrap()
        .set_peer_state(peer, floor_state(peer, feet));
    assert!(exchange(&mut host, &mut alice, &mut sim, &ui, 10).0);
    let (_, section, count, reward, _) = ui.live_delivery().unwrap();
    assert!(exchange(&mut host, &mut alice, &mut sim, &ui, 0).1);
    let jobs = ui.quest_journal(None);
    assert_eq!(jobs.len(), 1);
    assert_eq!(jobs[0].stage, "active");
    assert!(exchange(&mut host, &mut alice, &mut sim, &ui, 10).0);
    let mut away = WorldSim::new(&SimConfig {
        root: root.clone(),
        level: "labx8".into(),
        agents: 16,
        no_nav: true,
        combat: false,
        ..Default::default()
    })
    .unwrap();
    for (gate, level, world) in [(1, "labx8", &mut away), (2, "factory", &mut sim)] {
        let map = session_map(&root, &WorldMap::ready(level)).unwrap();
        host.travel_begin(level, gate).unwrap();
        host.travel_ready(map.clone()).unwrap();
        assert!(pump(&mut host, &mut alice, |_, c| c
            .travel_target()
            .is_some()));
        alice.travel_ready(map).unwrap();
        assert!(pump(&mut host, &mut alice, |h, _| h.travel_committed()));
        host.travel_finish(Some(flat_session_players())).unwrap();
        host.travel_orders(level, &[], None);
        assert!(pump(&mut host, &mut alice, |_, c| c.travel_committed()));
        alice.travel_finish(None).unwrap();
        assert!(pump(&mut host, &mut alice, |h, _| !h
            .order_requests
            .is_empty()));
        host.tick_orders(world);
        assert!(pump(&mut host, &mut alice, |_, c| c.order_inbox.is_some()));
        assert_eq!(alice.receive_order(&ui), Some((false, true)));
        assert_eq!(ui.quest_journal(None), jobs);
        assert!(ui.live_delivery().is_none());
        assert!(!exchange(&mut host, &mut alice, world, &ui, 1).1);
    }
    host.server_players_mut()
        .unwrap()
        .set_peer_state(peer, floor_state(peer, feet));
    let mut pickup = feet;
    pickup[1] += 1.5;
    host.authority_mut()
        .items_mut()
        .add_item(3001, &section, count, pickup);
    let mut far = pickup;
    far[0] += 20.;
    host.authority_mut()
        .items_mut()
        .add_item(3002, &section, count, far);
    for (spawn, ok) in [(3002, false), (3001, true), (3001, false)] {
        assert!(alice.request_campaign_pickup(spawn));
        assert!(pump(&mut host, &mut alice, |h, _| !h
            .order_requests
            .is_empty()));
        host.tick_orders(&mut sim);
        assert!(pump(&mut host, &mut alice, |_, c| c.order_inbox.is_some()));
        assert_eq!(alice.receive_order(&ui), Some((false, ok)));
        assert_eq!(alice.take_campaign_pickup(), ok.then_some(spawn));
    }
    assert_eq!(inv.list(), vec![(section, count)]);
    assert!(exchange(&mut host, &mut alice, &mut sim, &ui, 10).0);
    assert!(exchange(&mut host, &mut alice, &mut sim, &ui, 1).1);
    assert_eq!(ui.quest_journal(None)[0].stage, "completed");
    assert_eq!(inv.money(), i64::from(reward));
}
