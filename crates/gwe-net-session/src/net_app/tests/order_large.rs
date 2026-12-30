use super::*;
use gwe_lua_api::{SharedDialogs, SharedInventory};

#[test]
fn order_large_inventory_udp_replaces_partial_and_roundtrips_save() {
    let identity = test_identity("factory");
    let mut host = NetSession::host(0, 2, "Host", identity.clone()).unwrap();
    host.set_reconnect_grace(Duration::from_secs(60));
    let mut client = NetSession::client(&loopback_addr(&host), "Alice", identity).unwrap();
    client.enable_session_resume();
    assert!(pump(&mut host, &mut client, |_, c| c
        .session_token()
        .is_some()));
    let peer = client.assigned_peer().unwrap();
    let inventory = SharedInventory::empty();
    for i in 0..1024 {
        inventory
            .try_add(&format!("item_{i:04}_{}", "x".repeat(90)), i + 1)
            .unwrap();
    }
    let book = host.order_template.fork_order_book(inventory.clone());
    host.order_books.insert(peer, book);
    host.order_inventories.insert(peer, inventory.clone());
    let mirror = SharedInventory::empty();
    let ui = SharedDialogs::from_root("", mirror.clone());
    host.send_order_view(peer, false, true);
    assert!(pump(&mut host, &mut client, |_, c| !c
        .order_partial
        .is_empty()));
    assert!(client.receive_order(&ui).is_none());
    assert!(mirror.list().is_empty());
    inventory.set_money(275);
    host.order_revisions.insert(peer, 1);
    let start = Instant::now();
    host.send_order_view(peer, false, true);
    assert!(pump(&mut host, &mut client, |_, c| c.order_inbox.is_some()));
    assert_eq!(client.receive_order(&ui), Some((false, true)));
    assert_eq!(client.order_revision, 1);
    assert_eq!(mirror.money(), 275);
    assert_eq!(mirror.list(), inventory.list());
    assert!(host.order_parts.is_empty());
    let elapsed = start.elapsed();
    let save = host.save_orders().unwrap().unwrap();
    eprintln!(
        "order large 1024 stacks {} bytes, UDP {:?}",
        save.len(),
        elapsed
    );
    assert!(save.len() > 32768);
    host.order_books.clear();
    host.order_inventories.clear();
    host.restore_orders(&save).unwrap();
    assert_eq!(host.order_inventories[&peer].list(), inventory.list());
    assert_eq!(host.order_inventories[&peer].money(), 275);
    host.send_order_view(peer, false, true);
    assert!(host.order_parts.contains_key(&peer));
    client.shutdown();
    assert!(pump(&mut host, &mut client, |h, _| h.joined_count() == 0));
    assert!(host.order_parts.is_empty());
    assert!(host.order_books.contains_key(&peer));
    host.host_expire_grace(Instant::now() + Duration::from_secs(61));
    assert!(host.order_books.is_empty());
    assert!(host.order_inventories.is_empty());
    host.restore_orders(&save).unwrap();
    assert!(host.order_books.is_empty());
}
