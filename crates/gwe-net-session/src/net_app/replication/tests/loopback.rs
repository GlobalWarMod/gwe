use super::*;

#[test]
fn loopback_two_clients_200_npcs_bandwidth_and_cpu() {
    let identity = identity();
    let config = ReplicationConfig::default()
        .with_snapshot_hz(20)
        .with_interest(500.0, 25.0);
    let mut host = NetSession::host_with_replication(0, 4, "Host", identity.clone(), config)
        .expect("host");
    let addr = loopback_addr(&host);
    let mut client_a = NetSession::client(&addr, "ClientA", identity.clone()).expect("client a");
    let mut client_b = NetSession::client(&addr, "ClientB", identity).expect("client b");
    let joined = pump_until(&mut host, &mut [&mut client_a, &mut client_b], |host, clients| {
        host.joined_count() == 2 && clients.iter().all(|c| c.is_connected())
    });
    assert!(joined, "two loopback clients must join");

    // Per-client viewers: both at the origin, all 200 NPCs within the 500 m radius.
    let peer_a = client_a.assigned_peer().expect("client a peer");
    let peer_b = client_b.assigned_peer().expect("client b peer");
    host.set_client_viewer(peer_a, [0.0, 0.0, 0.0]);
    host.set_client_viewer(peer_b, [0.0, 0.0, 0.0]);

    let mut objects = network_objects(200);
    let before = host.transport.stats();
    let peer_a_before = host.transport.peer_stats(peer_a).expect("peer a stats");
    let peer_b_before = host.transport.peer_stats(peer_b).expect("peer b stats");
    let started = Instant::now();
    let mut host_cpu = Duration::ZERO;
    let mut publishes = 0u32;
    let mut tick = 0u64;
    // ~1.5 s of wall-clock: 30 publishes at 50 ms (20 Hz), 3 sim ticks of 60 Hz per publish.
    for step in 0..30u32 {
        // Advance 3 sim ticks: every object moves at 1.5 m/s along +x.
        for _ in 0..3 {
            tick += 1;
            for object in objects.iter_mut() {
                object.state.position[0] += 1.5 / 60.0;
            }
        }
        host.poll();
        let t = Instant::now();
        host.replicate_tick(Tick::new(tick), &objects);
        host_cpu += t.elapsed();
        publishes += 1;
        host.poll();
        client_a.poll();
        client_b.poll();
        // Keep pacing roughly real-time (50 ms per publish); the first publish is the full
        // snapshot and is immediately available.
        let target = started + Duration::from_millis(50 * u64::from(step + 1));
        let now = Instant::now();
        if target > now {
            std::thread::sleep(target - now);
        }
        // Drain the loopback receive queues.
        for _ in 0..4 {
            host.poll();
            client_a.poll();
            client_b.poll();
        }
    }
    let elapsed = started.elapsed().as_secs_f64();
    let after = host.transport.stats();
    let peer_a_after = host.transport.peer_stats(peer_a).expect("peer a stats");
    let peer_b_after = host.transport.peer_stats(peer_b).expect("peer b stats");

    // Both clients converged to the full 200-object state.
    assert_eq!(client_a.replicated_count(), 200, "client A objects");
    assert_eq!(client_b.replicated_count(), 200, "client B objects");
    let host_state = objects.iter().map(|o| o.state).collect::<Vec<_>>();
    for client in [&client_a, &client_b] {
        for (index, expected) in host_state.iter().enumerate() {
            let object_id = 0x1_0000 + index as u32;
            let replicated = client.replicated_object(object_id).expect("replicated object");
            assert!(
                (replicated.position[0] - expected.position[0]).abs()
                    <= gwe_net::POS_MAX_ERROR_METERS + 0.01,
                "object {index} position diverged: {} vs {}",
                replicated.position[0],
                expected.position[0]
            );
        }
    }

    let wire_bytes_a = peer_a_after.bytes_sent - peer_a_before.bytes_sent;
    let wire_bytes_b = peer_b_after.bytes_sent - peer_b_before.bytes_sent;
    let packets_a = peer_a_after.packets_sent - peer_a_before.packets_sent;
    let packets_b = peer_b_after.packets_sent - peer_b_before.packets_sent;
    let bytes_per_sec_a = wire_bytes_a as f64 / elapsed;
    let bytes_per_sec_b = wire_bytes_b as f64 / elapsed;
    let cpu_per_publish_us = host_cpu.as_secs_f64() * 1e6 / f64::from(publishes);
    let cpu_per_sim_tick_us = cpu_per_publish_us / 3.0;
    let host_stats = host.host_replication_stats();
    println!(
        "net replication benchmark (200 NPCs, {} publishes at 20 Hz over {:.2} s): \
         host wire {:.1} KB/s per client (A {} bytes / {} datagrams, B {} bytes / {} datagrams), \
         total transport tx {} bytes, \
         host replicate CPU {:.1} us/publish ({:.1} us per 60 Hz sim tick), \
         snapshots sent {} (full {}, deltas {}), spawn records {}, changed records {}",
        publishes,
        elapsed,
        bytes_per_sec_a / 1024.0,
        wire_bytes_a,
        packets_a,
        wire_bytes_b,
        packets_b,
        after.bytes_sent - before.bytes_sent,
        cpu_per_publish_us,
        cpu_per_sim_tick_us,
        host_stats.snapshots_sent,
        host_stats.full_snapshots_sent,
        host_stats.deltas_sent,
        host_stats.spawns_sent,
        host_stats.objects_sent
    );
    assert!(
        bytes_per_sec_a < 200.0 * 1024.0 && bytes_per_sec_b < 200.0 * 1024.0,
        "bandwidth out of sanity bound: A {bytes_per_sec_a:.0} B/s, B {bytes_per_sec_b:.0} B/s"
    );
    assert_eq!(host_stats.full_snapshots_sent, 2, "one full snapshot per client");
    assert!(host_stats.deltas_sent > 20, "deltas must stream at 20 Hz");

    client_a.shutdown();
    client_b.shutdown();
    host.shutdown();
}

#[test]
fn loopback_resync_after_client_join_mid_stream() {
    let identity = identity();
    let config = ReplicationConfig::default().with_interest(500.0, 25.0);
    let mut host = NetSession::host_with_replication(0, 2, "Host", identity.clone(), config)
        .expect("host");
    let addr = loopback_addr(&host);
    let mut objects = network_objects(16);
    // Host keeps ticking without clients: nothing is tracked/sent.
    for tick in 1..=5u64 {
        host.replicate_tick(Tick::new(tick), &objects);
        objects[0].state.position[0] += 0.5;
    }
    assert_eq!(host.host_replication_stats().snapshots_sent, 0);

    let mut client = NetSession::client(&addr, "Late", identity.clone()).expect("client");
    let joined = pump_until(&mut host, &mut [&mut client], |host, clients| {
        host.joined_count() == 1 && clients[0].is_connected()
    });
    assert!(joined);
    assert_eq!(client.replicated_count(), 0);
    let peer = client.assigned_peer().unwrap();
    host.set_client_viewer(peer, [0.0, 0.0, 0.0]);

    // The first publish after join is a full snapshot with host-assigned ids.
    host.replicate_tick(Tick::new(6), &objects);
    let full = pump_until(&mut host, &mut [&mut client], |_, clients| {
        clients[0].replicated_count() == objects.len()
    });
    assert!(full, "late client must receive the full snapshot");
    for index in 0..objects.len() {
        let id = 0x1_0000 + index as u32;
        let state = client.replicated_object(id).expect("object");
        assert!((state.position[0] - objects[index].state.position[0]).abs() <= 0.01);
    }
    client.shutdown();
    host.shutdown();
}
