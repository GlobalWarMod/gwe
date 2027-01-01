use super::*;

#[test]
#[ignore = "real UDP, 16 concurrent clients, loss, reordering and a timed host pause"]
fn simultaneous_lossy_join_and_host_pause() {
    use gwe_net_udp::{LinkFaults, TransportConfig};

    let transport = |seed| {
        TransportConfig::new().with_timeouts(25, 150, 5_000).with_faults(
            LinkFaults::new().with_loss(0.20).with_duplicate(0.10)
                .with_delay(0, 8).with_seed(seed),
        )
    };
    let config = ReplicationConfig::default();
    let mut host = NetSession::host_with_transport(
        0, 16, "Host", identity(), config, transport(0x3c00),
    ).expect("host");
    let addr = loopback_addr(&host);
    let mut clients: Vec<_> = (1..=16).map(|id| {
        NetSession::client_with_transport(
            &addr, &format!("Bot{id}"), identity(), config, transport(0x3c00 + id),
        ).expect("client")
    }).collect();
    let start = Instant::now();
    assert!(pump_until(&mut host, &mut clients.iter_mut().collect::<Vec<_>>(), |host, clients| {
        host.joined_count() == 16 && clients.iter().all(|client| client.is_connected())
    }), "only {} clients joined", host.joined_count());
    let joined = start.elapsed();
    let peers: Vec<_> = clients.iter().map(|client| client.assigned_peer().unwrap()).collect();
    let mut objects = network_objects(16);
    // Two batches of eight full snapshots, including reliable transport retries.
    host.replicate_tick(Tick::new(1), &objects);
    host.replicate_tick(Tick::new(2), &objects);
    assert!(pump_until(&mut host, &mut clients.iter_mut().collect::<Vec<_>>(), |_, clients| {
        clients.iter().all(|client| client.replicated_count() == objects.len())
    }), "initial snapshots did not reach all clients");
    let first = start.elapsed();
    let pause = Instant::now();
    while pause.elapsed() < Duration::from_millis(200) {
        for client in &mut clients {
            client.poll();
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    let paused = pause.elapsed();
    for object in &mut objects {
        object.state.position[0] += 1.25;
    }
    let resumed = Instant::now();
    let mut tick = 2;
    loop {
        tick += 1;
        host.poll_for_world();
        host.replicate_tick(Tick::new(tick), &objects);
        for client in &mut clients {
            client.poll();
        }
        if clients.iter().zip(&peers).all(|(client, &peer)| {
            client.is_connected() && client.assigned_peer() == Some(peer)
                && host.host_pending_changes(peer, Tick::ZERO).next().is_none()
                && objects.iter().enumerate().all(|(index, expected)| {
                    client.replicated_object(0x1_0000 + index as u32).is_some_and(|state| {
                        gwe_net::diff_mask(&state, &expected.state).is_empty()
                    })
                })
        }) {
            break;
        }
        assert!(resumed.elapsed() < Duration::from_secs(5), "replicas did not converge");
        std::thread::sleep(Duration::from_millis(10));
    }
    let stats = host.transport_stats();
    eprintln!(
        "3C lossy join={joined:?} all snapshots={first:?} pause={paused:?} convergence={:?} host drops={} half-open={} retries={}",
        resumed.elapsed(), stats.dropped, host.half_open_drops(), stats.retransmits,
    );
    assert!(stats.dropped > host.half_open_drops());
    assert_eq!(host.joined_count(), 16);
}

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


#[test]
fn npc_cover_round_trip_tracks_life_and_pose_clock() {
    use gwe_configs::cover_profiles::{CoverPose, CoverProfile};

    let identity = identity();
    let mut host = NetSession::host(0, 1, "Host", identity.clone()).expect("host");
    let mut client = NetSession::client(&loopback_addr(&host), "Client", identity)
        .expect("client");
    assert!(pump_until(&mut host, &mut [&mut client], |host, clients| {
        host.joined_count() == 1 && clients[0].is_connected()
    }));

    let mut object = object(npc_key((7, 1)), 4.0, 100.0);
    object.state.npc = Some(gwe_net::NpcPresentation {
        slot: 7,
        generation: 1,
        motion_epoch: 2,
        weapon: 0xb310_21fa_59c0_ae07,
        cover: Some(gwe_net::NpcCover { profile: 4, yaw: -0.75, since_tick: 1 }),
        last_shot_tick: None,
        reload_window: Some((1, 60)),
        ammo: 3,
        aiming: true,
        ..Default::default()
    });
    object.state.flags |= FLAG_GROUNDED;

    fn wait_for(
        host: &mut NetSession,
        client: &mut NetSession,
        tick: &mut u64,
        object: &ReplicatedObject,
        ready: impl Fn(&NetSession) -> bool,
    ) {
        for _ in 0..300 {
            host.poll();
            host.replicate_tick(Tick::new(*tick), std::slice::from_ref(object));
            *tick += 1;
            client.poll();
            if ready(client) {
                return;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        panic!("NPC presentation did not converge");
    }

    let mut tick = 2;
    wait_for(&mut host, &mut client, &mut tick, &object, |client| {
        client.remote_npcs().any(|npc| npc.cover.is_some())
    });
    let npc = client.remote_npcs().next().unwrap();
    assert_eq!((npc.slot, npc.generation), (7, 1));
    assert_eq!(npc.position, [4.0, 0.0, 0.0]);
    assert_eq!(npc.cover, Some(CoverPose {
        profile: CoverProfile::TreeLeft, yaw: -0.75, since_tick: 1,
    }));
    assert_eq!(npc.weapon, 0xb310_21fa_59c0_ae07);
    assert_eq!(npc.reload_window, Some((1, 60)));
    assert_eq!(npc.last_shot_tick, None);
    assert!(npc.alive && npc.grounded && !npc.swimming && !npc.downed);
    wait_for(&mut host, &mut client, &mut tick, &object, |client| {
        client.remote_npcs().any(|current| current.tick > npc.tick)
    });

    let change_tick = tick;
    object.state.npc.as_mut().unwrap().cover = Some(gwe_net::NpcCover {
        profile: 3, yaw: 1.0, since_tick: change_tick,
    });
    wait_for(&mut host, &mut client, &mut tick, &object, |client| {
        client.remote_npcs().any(|npc| npc.cover == Some(CoverPose {
            profile: CoverProfile::CornerRight, yaw: 1.0, since_tick: change_tick,
        }))
    });

    object.state.npc.as_mut().unwrap().cover = None;
    wait_for(&mut host, &mut client, &mut tick, &object, |client| {
        client.remote_npcs().any(|npc| npc.cover.is_none())
    });

    let shot_tick = tick;
    let npc = object.state.npc.as_mut().unwrap();
    npc.last_shot_tick = Some(shot_tick);
    npc.ammo = 2;
    npc.reload_window = None;
    wait_for(&mut host, &mut client, &mut tick, &object, |client| {
        client.remote_npcs().any(|npc| npc.last_shot_tick == Some(shot_tick) && npc.ammo == 2)
    });
    object.state.npc.as_mut().unwrap().ammo = 3;
    wait_for(&mut host, &mut client, &mut tick, &object, |client| {
        client.remote_npcs().any(|npc| npc.last_shot_tick == Some(shot_tick) && npc.ammo == 3)
    });

    let takeoff_tick = tick;
    object.state.flags &= !FLAG_GROUNDED;
    object.state.velocity = [1.0, 3.0, 0.0];
    object.state.npc.as_mut().unwrap().air_since_tick = Some(takeoff_tick);
    wait_for(&mut host, &mut client, &mut tick, &object, |client| {
        client.remote_npcs().any(|npc| {
            !npc.grounded && npc.velocity[1] == 3.0 && npc.air_since_tick == Some(takeoff_tick)
        })
    });

    object.state.flags |= FLAG_SWIMMING;
    object.state.npc.as_mut().unwrap().air_since_tick = None;
    wait_for(&mut host, &mut client, &mut tick, &object, |client| {
        client.remote_npcs().any(|npc| npc.swimming && npc.air_since_tick.is_none())
    });
    object.state.flags = FLAG_ALIVE | FLAG_GROUNDED | FLAG_DOWNED;
    wait_for(&mut host, &mut client, &mut tick, &object, |client| {
        client.remote_npcs().any(|npc| npc.alive && npc.grounded && npc.downed && !npc.swimming)
    });

    let death_tick = tick;
    object.state.flags = FLAG_GROUNDED;
    object.state.hp = 0.0;
    object.state.npc.as_mut().unwrap().death_tick = Some(death_tick);
    wait_for(&mut host, &mut client, &mut tick, &object, |client| {
        client.remote_npcs().any(|npc| {
            !npc.alive && !npc.downed && npc.death_tick == Some(death_tick) && npc.hp == 0.0
        })
    });
    object.key = npc_key((7, 2));
    let npc = object.state.npc.as_mut().unwrap();
    npc.generation = 2;
    npc.last_shot_tick = None;
    npc.death_tick = None;
    object.state.flags |= FLAG_ALIVE;
    object.state.hp = 100.0;
    wait_for(&mut host, &mut client, &mut tick, &object, |client| {
        client.remote_npcs().any(|npc| npc.generation == 2 && npc.cover.is_none()
            && npc.last_shot_tick.is_none() && npc.death_tick.is_none())
    });
}
