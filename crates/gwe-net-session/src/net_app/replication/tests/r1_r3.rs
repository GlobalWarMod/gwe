//! Plan 69 R1/R3 tests: one active full build per client (immutable parts + cursor, held
//! accepted baseline, bounded repeats of the same set), deltas continuing over an
//! incomplete assembly without rollback, refusal reason separation (no room / oversized /
//! closed session) and the client `SnapshotRequest` deferred bounded retry.

use std::collections::BTreeSet;

use super::*;
use crate::net_app::replication::{
    ClientReplication, HostReplication, Outgoing, RefusalKind, ReplicationConfig,
    RequestFeedback, SendFeedback, SendOutcome, MAX_HOST_RETRY_WINDOW_SNAPSHOTS,
    MAX_SEND_ATTEMPTS, MAX_SNAPSHOT_REQUEST_RETRY_MS, MAX_SNAPSHOT_REQUESTS,
    SNAPSHOT_REQUEST_REPLY_TIMEOUT_MS, SNAPSHOT_REQUEST_RETRY_MS,
};
use gwe_net::{
    DeltaHeader, DeltaWriter, NetFieldMask, NetMessage, ObjectDelta, ObjectState, PeerId,
    SnapshotDelta, Tick,
};

fn r1_config(limit: usize) -> ReplicationConfig {
    ReplicationConfig::default()
        .with_send_budget_kbps(0.0)
        .with_interest(10_000.0, 0.0)
        .with_rate_divisors(1, 1)
        .with_far_epsilon(0.0)
        .with_max_payload_bytes(limit)
}

fn r1_objects(count: usize) -> Vec<ReplicatedObject> {
    (0..count)
        .map(|index| {
            let x = (index % 32) as f32 * 2.0;
            let z = (index / 32) as f32 * 2.0;
            ReplicatedObject {
                key: index as u64,
                kind: KIND_NPC,
                state: ObjectState {
                    position: [x, 0.0, z],
                    yaw: 0.5,
                    pitch: 0.1,
                    velocity: [1.5, 0.0, 0.5],
                    anim_clip: 1,
                    anim_phase: 0.25,
                    hp: 100.0,
                    flags: FLAG_ALIVE | FLAG_MOVING,
                    npc: None,
                },
                sector: None,
            }
        })
        .collect()
}

fn item_object(key: u64) -> ReplicatedObject {
    ReplicatedObject {
        key,
        kind: KIND_ITEM,
        state: ObjectState {
            position: [0.0, 0.0, 0.0],
            yaw: 0.0,
            pitch: 0.0,
            velocity: [0.0; 3],
            anim_clip: 0,
            anim_phase: 0.0,
            hp: 0.0,
            flags: 0,
            npc: None,
        },
        sector: None,
    }
}

fn bytes_of(message: &NetMessage) -> usize {
    message.encode_envelope().len()
}

fn part_of(message: &Outgoing) -> &gwe_net::SnapshotPart {
    match &message.message {
        NetMessage::SnapshotPart(part) => part,
        other => panic!("expected SnapshotPart, got tag {}", other.tag()),
    }
}

fn delta_of(message: &Outgoing) -> &SnapshotDelta {
    match &message.message {
        NetMessage::Delta(delta) => delta,
        other => panic!("expected Delta, got tag {}", other.tag()),
    }
}

#[test]
fn r1_incomplete_build_holds_parts_deltas_continue_and_lost_ack_recovers() {
    let mut host = HostReplication::new(r1_config(37_440).with_coalesce_resend(1));
    host.client_joined(peer1());
    let mut client = ClientReplication::new();
    let mut objects = r1_objects(4095);
    let item_key = 10_000u64;
    let item_id = 0x1_0FFFu32; // keys 0..4094 then 10_000
    objects.push(item_object(item_key));

    // --- A: full build at tick 1, accepted by the transport and applied by the client.
    let out_a = host.replicate(Tick::new(1), &objects);
    assert!(out_a.len() >= 2, "A must be split into parts");
    for message in &out_a {
        let len = bytes_of(&message.message);
        assert_eq!(
            host.note_send_result(
                peer1(),
                message.tick,
                message.part_index,
                SendOutcome::Delivered { envelope_bytes: len },
            ),
            SendFeedback::Accepted
        );
    }
    assert_eq!(host.stats().snapshots_accepted, 1);
    let mut a_ack = None;
    for message in &out_a {
        let part = part_of(message);
        let outcome = client.apply_part(part, bytes_of(&message.message));
        if let Some(tick) = outcome.ack {
            a_ack = Some(tick);
        }
    }
    assert_eq!(a_ack, Some(Tick::new(1)));
    assert_eq!(client.tick(), Tick::new(1));
    assert_eq!(client.len(), 4096);
    assert!(client.object(item_id).is_some());
    // ACK A is delayed: the host still has no confirmed base.
    assert_eq!(host.stats().snapshots_confirmed, 0);

    // World changes for B: HP change plus a picked item (despawn).
    objects[0].state.hp = 40.0;
    objects.retain(|object| object.key != item_key);

    // --- B: a new full build is attempted while ACK A is still missing.
    let out_b = host.replicate(Tick::new(2), &objects);
    assert!(out_b.len() >= 2, "B must split into parts");
    assert!(out_b.iter().all(|message| message.tick == Tick::new(2)));
    let b_parts: Vec<(gwe_net::SnapshotPart, usize)> = out_b
        .iter()
        .map(|message| (part_of(message).clone(), bytes_of(&message.message)))
        .collect();
    let mut refused_parts = 0u64;
    for message in &out_b {
        let len = bytes_of(&message.message);
        let outcome = if message.part_index == 0 {
            SendOutcome::Delivered { envelope_bytes: len }
        } else {
            refused_parts += 1;
            SendOutcome::NoSpace {
                envelope_bytes: len,
                limit: 37_440,
            }
        };
        let feedback =
            host.note_send_result(peer1(), message.tick, message.part_index, outcome);
        if message.part_index == 0 {
            assert_eq!(feedback, SendFeedback::Accepted);
        } else {
            assert_eq!(feedback, SendFeedback::Deferred);
        }
    }
    assert!(refused_parts >= 1);
    let stats = host.stats();
    assert_eq!(stats.no_space_failures, refused_parts);
    assert_eq!(stats.oversized_failures, 0);
    assert_eq!(stats.closed_failures, 0);
    assert_eq!(stats.sends_suppressed, 0, "temporary refusals never suspend retries");
    assert!(
        !host.ack_client(peer1(), Tick::new(2)),
        "an incomplete build cannot advance the base"
    );

    // The client received only part 0 of B: an assembly starts, the loaded base stays at A.
    let b_first = client.apply_part(&b_parts[0].0, b_parts[0].1);
    assert!(!b_first.applied);
    assert!(client.assembly_pending());
    assert_eq!(client.assembly_tick(), Tick::new(2));
    assert_eq!(client.tick(), Tick::new(1));
    assert!(client.object(item_id).is_some());

    // --- ACK A finally arrives: the base advances to A while B is still held.
    assert!(host.ack_client(peer1(), Tick::new(1)));
    assert_eq!(host.stats().snapshots_confirmed, 1);

    // Publish tick 3: deltas from the held base A carry the HP change and the item despawn;
    // the incomplete assembly of B does not stop them.
    let out_delta = host.replicate(Tick::new(3), &objects);
    assert_eq!(out_delta.len(), 1, "only the delta is emitted, no full parts");
    let delta = delta_of(&out_delta[0]);
    assert!(!delta.is_full());
    assert_eq!(delta.header.base_tick, Tick::new(1));
    assert!(delta.despawns.contains(&item_id));
    assert!(delta.objects.iter().any(|object| object.object_id == 0x1_0000));
    let delta_len = bytes_of(&out_delta[0].message);
    assert_eq!(
        host.note_send_result(
            peer1(),
            out_delta[0].tick,
            out_delta[0].part_index,
            SendOutcome::Delivered {
                envelope_bytes: delta_len
            },
        ),
        SendFeedback::Accepted
    );
    let delta_outcome = client.apply(delta);
    assert!(
        delta_outcome.applied,
        "deltas apply to the loaded world while a full assembly is pending"
    );
    assert_eq!(delta_outcome.ack, Some(Tick::new(3)));
    assert_eq!(client.tick(), Tick::new(3));
    assert!(client.object(item_id).is_none(), "item despawn applied");
    assert!(
        (client.object(0x1_0000).expect("npc").hp - 40.0).abs() < 0.06,
        "HP change applied"
    );
    assert!(client.stats().deltas_during_assembly >= 1);
    assert!(
        !client.assembly_pending(),
        "stale incomplete assembly is dropped once the replica moved past it"
    );
    assert!(client.stats().assemblies_abandoned >= 1);

    // --- Queue frees up and the missing parts of the held build B are delivered: only the
    // unaccepted parts are retried, accepted part 0 is never queued again and the same
    // build/tick is kept. The client is already past B and repeats its current ack.
    let mut retried_parts: Vec<u32> = Vec::new();
    let mut all_b_accepted = false;
    let mut publishes = 0u32;
    let accepted_before_retry = host.stats().snapshots_accepted;
    for tick in 4..=80u64 {
        let out = host.replicate(Tick::new(tick), &objects);
        if !out.is_empty() {
            publishes += 1;
        }
        for message in &out {
            let NetMessage::SnapshotPart(part) = &message.message else {
                // The unacknowledged cumulative delta from the held base may be re-emitted
                // alongside the missing part; it is never a full snapshot.
                let delta = delta_of(message);
                assert!(!delta.is_full());
                assert_eq!(delta.header.base_tick, Tick::new(1));
                continue;
            };
            assert_eq!(
                part.tick,
                Tick::new(2),
                "the held build is re-emitted with its original tick"
            );
            assert_ne!(part.part_index, 0, "accepted part 0 is never re-queued");
            let len = bytes_of(&message.message);
            assert_eq!(
                host.note_send_result(
                    peer1(),
                    message.tick,
                    message.part_index,
                    SendOutcome::Delivered { envelope_bytes: len },
                ),
                SendFeedback::Accepted
            );
            let outcome = client.apply_part(part, len);
            assert!(!outcome.applied);
            assert_eq!(
                outcome.ack,
                Some(Tick::new(3)),
                "stale parts of a superseded build repeat the current ack"
            );
            retried_parts.push(part.part_index);
        }
        if host.stats().snapshots_accepted >= accepted_before_retry + 1 {
            all_b_accepted = true;
            break;
        }
    }
    assert!(
        all_b_accepted,
        "missing parts of the held build recover after the queue is freed (publishes {publishes})"
    );
    assert!(!retried_parts.contains(&0));
    let mut unique = retried_parts.clone();
    unique.sort_unstable();
    unique.dedup();
    assert_eq!(
        unique.len(),
        retried_parts.len(),
        "each unaccepted part is queued once: {retried_parts:?}"
    );
    assert_eq!(
        retried_parts.len(),
        out_b.len() - 1,
        "every unaccepted part of B delivered exactly once"
    );
    let stats = host.stats();
    assert_eq!(stats.snapshots_accepted, accepted_before_retry + 1);
    assert_eq!(stats.oversized_failures, 0);
    assert_eq!(stats.closed_failures, 0);
    assert_eq!(stats.no_space_failures, refused_parts);
    assert!(stats.sends_suppressed == 0);
    // The repeated ACK of the client's current tick confirms and clears the held build.
    assert!(host.ack_client(peer1(), Tick::new(3)));
}

#[test]
fn r1_lost_ack_repeats_the_same_set_boundedly_and_stale_reply_recovers_base() {
    let mut host =
        HostReplication::new(r1_config(37_440).with_coalesce_resend(1).with_history(256));
    host.client_joined(peer1());
    let mut client = ClientReplication::new();
    let objects = r1_objects(4096);

    let out = host.replicate(Tick::new(1), &objects);
    assert!(out.len() >= 2);
    let build_id = part_of(&out[0]).build_id;
    for message in &out {
        let len = bytes_of(&message.message);
        assert_eq!(
            host.note_send_result(
                peer1(),
                message.tick,
                message.part_index,
                SendOutcome::Delivered { envelope_bytes: len },
            ),
            SendFeedback::Accepted
        );
        let outcome = client.apply_part(part_of(message), len);
        if outcome.applied {
            assert_eq!(outcome.ack, Some(Tick::new(1)));
        }
    }
    assert_eq!(client.tick(), Tick::new(1));
    assert_eq!(client.len(), 4096);
    assert_eq!(host.stats().snapshots_accepted, 1);
    assert_eq!(host.stats().snapshots_confirmed, 0, "ACK lost");

    // Unchanged world: the lost ACK is recovered by a bounded repeat of the same set (same
    // tick, same build id, same immutable parts); the stale parts make the client repeat
    // its current ack.
    let mut repeats = 0u32;
    let mut suppressed = false;
    for tick in 2..=200u64 {
        let out = host.replicate(Tick::new(tick), &objects);
        if out.is_empty() {
            if host.stats().sends_suppressed > 0 {
                suppressed = true;
                break;
            }
            continue;
        }
        repeats += 1;
        for message in &out {
            let part = part_of(message);
            assert_eq!(part.tick, Tick::new(1), "repeat keeps the same set tick");
            assert_eq!(part.build_id, build_id, "repeat keeps the same build id");
            let len = bytes_of(&message.message);
            assert_eq!(
                host.note_send_result(
                    peer1(),
                    message.tick,
                    message.part_index,
                    SendOutcome::Delivered { envelope_bytes: len },
                ),
                SendFeedback::Accepted
            );
            let outcome = client.apply_part(part, len);
            assert!(!outcome.applied);
            assert_eq!(
                outcome.ack,
                Some(Tick::new(1)),
                "a stale part repeats the current ACK"
            );
        }
    }
    assert!(repeats >= 1, "a lost ACK must repeat the same set");
    assert!(suppressed, "the repeat count is bounded");
    assert!(
        repeats < MAX_SEND_ATTEMPTS + 1,
        "bounded repeats, got {repeats}"
    );
    assert_eq!(host.stats().snapshots_accepted, 1, "accepted is not counted twice");
    // The repeated ACK of the client's applied tick confirms the base exactly once.
    assert!(host.ack_client(peer1(), Tick::new(1)));
    assert_eq!(host.stats().snapshots_confirmed, 1);
    // Once confirmed, an unchanged world emits nothing.
    assert!(host.replicate(Tick::new(201), &objects).is_empty());
}

#[test]
fn r1_total_active_build_bytes_are_bounded_across_clients() {
    let objects = r1_objects(4096);
    let mut probe = HostReplication::new(r1_config(37_440));
    probe.client_joined(peer1());
    let out = probe.replicate(Tick::new(1), &objects);
    let one_build_bytes: usize = out.iter().map(|message| bytes_of(&message.message)).sum();
    assert!(one_build_bytes > 0);

    let p1 = peer1();
    let p2 = PeerId::new(2);
    let mut host = HostReplication::new(
        r1_config(37_440).with_max_active_build_bytes(one_build_bytes + 16),
    );
    host.client_joined(p1);
    host.client_joined(p2);
    let out = host.replicate(Tick::new(1), &objects);
    let peers: BTreeSet<PeerId> = out.iter().map(|message| message.peer).collect();
    assert_eq!(peers.len(), 1, "the second active build exceeds the global byte cap");
    assert_eq!(host.stats().active_build_deferred, 1);
    let built = *peers.iter().next().expect("built peer");
    let deferred = if built == p1 { p2 } else { p1 };
    for message in &out {
        let len = bytes_of(&message.message);
        host.note_send_result(
            message.peer,
            message.tick,
            message.part_index,
            SendOutcome::Delivered { envelope_bytes: len },
        );
    }
    // Accepted is not cancelled yet: the held build still owns its bytes until ACK/cancel.
    let next = host.replicate(Tick::new(2), &objects);
    assert!(
        next.iter().all(|message| message.peer != deferred),
        "the deferred peer stays deferred while the build is held"
    );
    assert_eq!(host.stats().active_build_deferred, 2);
    assert!(host.ack_client(built, Tick::new(1)));
    let after = host.replicate(Tick::new(3), &objects);
    assert!(
        after.iter().any(|message| message.peer == deferred),
        "acknowledging the held build frees its bytes for the deferred peer"
    );
    assert_eq!(host.stats().active_build_deferred, 2);
}

#[test]
fn r1_client_deltas_apply_during_assembly_and_late_build_never_rolls_back() {
    // Base world loaded at tick 1 (small single-message full snapshot).
    let small = vec![object(0, 0.0, 100.0), object(1, 2.0, 100.0)];
    let mut host = HostReplication::new(r1_config(37_440).with_history(1));
    host.client_joined(peer1());
    let mut client = ClientReplication::new();
    let base_out = host.replicate(Tick::new(1), &small);
    assert_eq!(base_out.len(), 1);
    let len = bytes_of(&base_out[0].message);
    host.note_send_result(
        peer1(),
        base_out[0].tick,
        base_out[0].part_index,
        SendOutcome::Delivered { envelope_bytes: len },
    );
    let applied = apply_all(&mut client, &base_out);
    assert!(applied[0].applied && applied[0].full);
    assert!(host.ack_client(peer1(), Tick::new(1)));
    assert_eq!(client.tick(), Tick::new(1));
    assert_eq!(client.len(), 2);

    assert!(host.request_full(peer1()));
    // Explicit recovery requests a 4096-object split full build that
    // is emitted at tick 5. Only its first part reaches the client.
    let big = r1_objects(4096);
    let build = host.replicate(Tick::new(5), &big);
    assert!(build.len() >= 2);
    let parts: Vec<(gwe_net::SnapshotPart, usize)> = build
        .iter()
        .map(|message| (part_of(message).clone(), bytes_of(&message.message)))
        .collect();
    let first = client.apply_part(&parts[0].0, parts[0].1);
    assert!(!first.applied);
    assert!(client.assembly_pending());
    assert_eq!(client.assembly_tick(), Tick::new(5));

    // A delta against the loaded base (tick 1 -> 7) arrives while the build is incomplete:
    // it applies, changes HP and moves the replica past the pending build tick.
    let mut changed = object(0, 0.0, 100.0).state;
    changed.hp = 55.0;
    let mut writer = DeltaWriter::new();
    writer.write(&changed, NetFieldMask::HP);
    let delta = SnapshotDelta {
        tick: Tick::new(7),
        header: DeltaHeader {
            base_tick: Tick::new(1),
            acked_tick: Tick::ZERO,
            ack_bits: 0,
        },
        spawns: Vec::new(),
        despawns: Vec::new(),
        objects: vec![ObjectDelta::new(0x1_0000, writer.as_slice().to_vec())],
    };
    let outcome = client.apply(&delta);
    assert!(outcome.applied, "delta applies while the assembly is pending");
    assert_eq!(outcome.ack, Some(Tick::new(7)));
    assert_eq!(client.stats().deltas_during_assembly, 1);
    assert!(!client.assembly_pending(), "stale assembly dropped");
    assert_eq!(client.tick(), Tick::new(7));
    assert_eq!(client.len(), 2);
    assert!((client.object(0x1_0000).expect("npc").hp - 55.0).abs() < 0.06);

    // The remaining parts of the older tick 5 build arrive late: stale, no rollback to the
    // tick 5 full snapshot (which would replace 2 objects with 4096 and HP 100).
    for (part, len) in &parts[1..] {
        let late = client.apply_part(part, *len);
        assert!(!late.applied);
        assert_eq!(late.ack, Some(Tick::new(7)), "stale part repeats the ack");
    }
    assert_eq!(client.tick(), Tick::new(7));
    assert_eq!(client.len(), 2, "late build never replaced the newer state");
    assert!((client.object(0x1_0000).expect("npc").hp - 55.0).abs() < 0.06);
    assert!(client.stats().stale_parts >= 1);
}

#[test]
fn r3_temporary_no_space_retries_with_bounded_timer_and_recovers_without_content_change() {
    let mut host = HostReplication::new(
        r1_config(37_440)
            .with_coalesce_resend(1)
            .with_history(512),
    );
    host.client_joined(peer1());
    let mut client = ClientReplication::new();
    let mut objects = r1_objects(2);

    // Confirmed baseline.
    let out = host.replicate(Tick::new(1), &objects);
    assert_eq!(out.len(), 1);
    let len = bytes_of(&out[0].message);
    assert_eq!(
        host.note_send_result(
            peer1(),
            out[0].tick,
            out[0].part_index,
            SendOutcome::Delivered { envelope_bytes: len },
        ),
        SendFeedback::Accepted
    );
    apply_all(&mut client, &out);
    assert!(host.ack_client(peer1(), Tick::new(1)));

    // One move, then the world stays static: the same delta is retried until space is freed.
    objects[0].state.position[0] += 3.0;
    let mut emitted_at: Vec<u64> = Vec::new();
    let mut refusals = 0u32;
    let mut delivered = false;
    for tick in 2..=400u64 {
        let out = host.replicate(Tick::new(tick), &objects);
        if out.is_empty() {
            continue;
        }
        assert_eq!(out.len(), 1);
        let delta = delta_of(&out[0]);
        assert!(!delta.is_full());
        assert_eq!(delta.header.base_tick, Tick::new(1));
        assert_eq!(delta.objects.len(), 1);
        let len = bytes_of(&out[0].message);
        emitted_at.push(tick);
        if refusals < 8 {
            refusals += 1;
            let feedback = host.note_send_result(
                peer1(),
                out[0].tick,
                out[0].part_index,
                SendOutcome::NoSpace {
                    envelope_bytes: len,
                    limit: 37_440,
                },
            );
            assert_eq!(feedback, SendFeedback::Deferred);
            continue;
        }
        // The limit is lifted: the identical delta is accepted without any coordinate change.
        assert_eq!(
            host.note_send_result(
                peer1(),
                out[0].tick,
                out[0].part_index,
                SendOutcome::Delivered { envelope_bytes: len },
            ),
            SendFeedback::Accepted
        );
        apply_all(&mut client, &out);
        assert!(host.ack_client(peer1(), Tick::new(tick)));
        delivered = true;
        break;
    }
    assert!(delivered, "temporary refusals must recover, never suspend forever");
    let stats = host.stats();
    assert_eq!(stats.no_space_failures, 8);
    assert_eq!(stats.oversized_failures, 0);
    assert_eq!(stats.closed_failures, 0);
    assert_eq!(stats.sends_suppressed, 0, "temporary refusals are never suspended");
    assert_eq!(stats.snapshots_confirmed, 2);
    assert!(
        (client.object(0x1_0000).expect("npc").position[0] - 3.0).abs() <= 0.02,
        "delta applied after recovery"
    );
    // Retry timer is deferred (never per publish) and its backoff is bounded.
    let gaps: Vec<u64> = emitted_at.windows(2).map(|pair| pair[1] - pair[0]).collect();
    assert_eq!(gaps.len(), 8, "eight refusals then one delivery: {emitted_at:?}");
    assert!(gaps.iter().all(|&gap| gap >= 1), "gaps {gaps:?}");
    assert!(
        gaps.iter().all(|&gap| gap <= MAX_HOST_RETRY_WINDOW_SNAPSHOTS.max(1)),
        "bounded retry gaps {gaps:?}"
    );
    assert!(gaps.windows(2).any(|pair| pair[1] > pair[0]), "backoff grows: {gaps:?}");
}

#[test]
fn r3_oversized_and_closed_refusals_are_distinguished_on_the_host() {
    // Closed session: terminal for this peer, no further emissions and no permanent
    // blocked fingerprint / temporary counters.
    let mut host = HostReplication::new(r1_config(37_440));
    host.client_joined(peer1());
    let objects = r1_objects(2);
    let out = host.replicate(Tick::new(1), &objects);
    assert_eq!(out.len(), 1);
    let len = bytes_of(&out[0].message);
    assert_eq!(
        host.note_send_result(
            peer1(),
            out[0].tick,
            out[0].part_index,
            SendOutcome::Closed { envelope_bytes: len },
        ),
        SendFeedback::Rejected
    );
    let stats = host.stats();
    assert_eq!(stats.closed_failures, 1);
    assert_eq!(stats.no_space_failures, 0);
    assert_eq!(stats.oversized_failures, 0);
    assert_eq!(stats.sends_suppressed, 0);
    assert!(!host.ack_client(peer1(), Tick::new(1)));
    // Emissions stop for the closed peer even when the world changes.
    let mut moved = objects.clone();
    moved[0].state.position[0] += 1.0;
    assert!(host.replicate(Tick::new(2), &moved).is_empty());
    // An explicit resync/reset cancels the closed state and emission resumes.
    assert!(host.request_full(peer1()));
    assert_eq!(host.replicate(Tick::new(3), &moved).len(), 1);

    // Oversized payload: reported as oversized (not temporary), bounded attempts then blocked.
    let mut tiny = HostReplication::new(r1_config(8));
    tiny.client_joined(peer1());
    let mut emitted = 0u32;
    for tick in 1..=40u64 {
        let out = tiny.replicate(Tick::new(tick), &objects);
        for message in &out {
            emitted += 1;
            tiny.note_send_result(
                peer1(),
                message.tick,
                message.part_index,
                SendOutcome::Refused {
                    envelope_bytes: bytes_of(&message.message),
                    limit: 8,
                    oversized: true,
                },
            );
        }
        if tiny.stats().sends_suppressed > 0 {
            break;
        }
    }
    let stats = tiny.stats();
    assert_eq!(stats.oversized_failures, u64::from(MAX_SEND_ATTEMPTS));
    assert_eq!(stats.no_space_failures, 0);
    assert_eq!(stats.closed_failures, 0);
    assert_eq!(emitted, MAX_SEND_ATTEMPTS);
    assert!(stats.sends_suppressed > 0);

    // Refusal classification helper.
    assert_eq!(
        SendOutcome::Refused {
            envelope_bytes: 10,
            limit: 10,
            oversized: false
        }
        .refusal_kind(),
        Some(RefusalKind::NoSpace)
    );
    assert_eq!(
        SendOutcome::NoSpace {
            envelope_bytes: 10,
            limit: 10
        }
        .refusal_kind(),
        Some(RefusalKind::NoSpace)
    );
    assert_eq!(
        SendOutcome::Closed { envelope_bytes: 10 }.refusal_kind(),
        Some(RefusalKind::Closed)
    );
    assert_eq!(SendOutcome::Delivered { envelope_bytes: 10 }.refusal_kind(), None);
}

#[test]
fn r3_client_snapshot_request_deferred_bounded_and_accepted_only_by_transport() {
    let t0 = Instant::now();
    let missing = SnapshotDelta::new(
        Tick::new(5),
        DeltaHeader {
            base_tick: Tick::new(4),
            acked_tick: Tick::ZERO,
            ack_bits: 0,
        },
    );

    // First emission is immediate but is NOT counted as sent before transport acceptance.
    let mut client = ClientReplication::new();
    let first = client.apply_at(&missing, t0);
    assert!(first.request_snapshot);
    assert_eq!(client.stats().snapshot_requests, 1);
    assert_eq!(client.stats().snapshot_requests_accepted, 0);

    // Local refusal of the first attempt (no room): deferred, never per frame.
    let fb = client.note_request_result_at(
        SendOutcome::NoSpace {
            envelope_bytes: 20,
            limit: 1170,
        },
        t0,
    );
    assert_eq!(fb, RequestFeedback::Deferred);
    let stats = client.stats();
    assert_eq!(stats.snapshot_request_no_space, 1);
    assert_eq!(stats.snapshot_request_failures, 1);
    assert_eq!(stats.snapshot_requests_accepted, 0);
    assert!(!client.poll_at(t0 + Duration::from_millis(50)).request_snapshot);
    assert_eq!(client.stats().snapshot_requests, 1);
    let due = client.poll_at(t0 + Duration::from_millis(SNAPSHOT_REQUEST_RETRY_MS));
    assert!(due.request_snapshot, "deferred retry emitted on the timer");
    assert_eq!(client.stats().snapshot_requests, 2);
    assert_eq!(client.stats().snapshot_request_retries, 1);

    // Transport accepts the retried request: only now it counts as sent.
    let accepted_at = t0 + Duration::from_millis(SNAPSHOT_REQUEST_RETRY_MS);
    let fb = client.note_request_result_at(
        SendOutcome::Delivered { envelope_bytes: 20 },
        accepted_at,
    );
    assert_eq!(fb, RequestFeedback::Accepted);
    assert_eq!(client.stats().snapshot_requests_accepted, 1);
    // No duplicate emission while the accepted request waits for the full snapshot.
    assert!(!client.apply_at(&missing, accepted_at + Duration::from_millis(1)).request_snapshot);
    assert!(!client
        .poll_at(accepted_at + Duration::from_millis(SNAPSHOT_REQUEST_REPLY_TIMEOUT_MS / 2))
        .request_snapshot);

    // Missing host reply: the reply timeout only schedules the deferred retry, the next
    // poll after the backoff emits it.
    let reply_deadline = accepted_at + Duration::from_millis(SNAPSHOT_REQUEST_REPLY_TIMEOUT_MS + 1);
    assert!(!client.poll_at(reply_deadline).request_snapshot);
    let mut emitted_at = reply_deadline;
    let mut last_emitted = reply_deadline;
    let mut feedbacks = Vec::new();
    for _ in 0..12 {
        let mut emitted = None;
        for ms in 1..=(MAX_SNAPSHOT_REQUEST_RETRY_MS + 1) {
            let polled = client.poll_at(emitted_at + Duration::from_millis(ms));
            if polled.request_snapshot {
                emitted = Some(emitted_at + Duration::from_millis(ms));
                break;
            }
        }
        let Some(now) = emitted else {
            break;
        };
        let gap = now.duration_since(last_emitted).as_millis() as u64;
        assert!(
            gap <= u64::from(MAX_SNAPSHOT_REQUEST_RETRY_MS as u32),
            "retry gap {gap} exceeds the bounded timer"
        );
        last_emitted = now;
        emitted_at = now;
        feedbacks.push(client.note_request_result_at(
            SendOutcome::NoSpace {
                envelope_bytes: 20,
                limit: 1170,
            },
            now,
        ));
    }
    assert_eq!(client.stats().snapshot_requests, u64::from(MAX_SNAPSHOT_REQUESTS));
    assert_eq!(
        client.stats().snapshot_request_retries,
        u64::from(MAX_SNAPSHOT_REQUESTS - 1)
    );
    assert!(feedbacks.contains(&RequestFeedback::Exhausted));
    assert!(client.stats().snapshot_requests_suppressed >= 1);
    let after = client.poll_at(emitted_at + Duration::from_secs(60));
    assert!(!after.request_snapshot, "bounded retries stop after the limit");
    assert_eq!(client.stats().snapshot_requests, u64::from(MAX_SNAPSHOT_REQUESTS));

    // A complete full snapshot resets the request state; a later resync emits again.
    let full = SnapshotDelta::new(Tick::new(20), DeltaHeader::default());
    let applied = client.apply_at(&full, emitted_at + Duration::from_secs(61));
    assert!(applied.applied && applied.full);
    assert_eq!(client.tick(), Tick::new(20));
    let resync = SnapshotDelta::new(
        Tick::new(21),
        DeltaHeader {
            base_tick: Tick::new(30),
            acked_tick: Tick::ZERO,
            ack_bits: 0,
        },
    );
    let again = client.apply_at(&resync, emitted_at + Duration::from_secs(62));
    assert!(again.request_snapshot);
    assert_eq!(
        client.stats().snapshot_requests,
        u64::from(MAX_SNAPSHOT_REQUESTS) + 1
    );

    // Oversized request is terminal (no retry), closed session is terminal (no retry).
    let mut oversized = ClientReplication::new();
    assert!(oversized.apply_at(&missing, t0).request_snapshot);
    assert_eq!(
        oversized.note_request_result_at(
            SendOutcome::Refused {
                envelope_bytes: 2_000,
                limit: 1_170,
                oversized: true,
            },
            t0,
        ),
        RequestFeedback::Failed
    );
    assert_eq!(oversized.stats().snapshot_request_oversized, 1);
    assert!(!oversized.poll_at(t0 + Duration::from_secs(60)).request_snapshot);
    assert_eq!(oversized.stats().snapshot_requests, 1);

    let mut closed = ClientReplication::new();
    assert!(closed.apply_at(&missing, t0).request_snapshot);
    assert_eq!(
        closed.note_request_result_at(SendOutcome::Closed { envelope_bytes: 20 }, t0),
        RequestFeedback::Closed
    );
    assert_eq!(closed.stats().snapshot_request_closed, 1);
    assert!(!closed.poll_at(t0 + Duration::from_secs(60)).request_snapshot);
    assert_eq!(closed.stats().snapshot_requests, 1);
}

#[test]
fn r3_request_retry_restores_exactly_one_base() {
    let mut host = HostReplication::new(r1_config(37_440).with_coalesce_resend(1));
    host.client_joined(peer1());
    let mut client = ClientReplication::new();
    let t0 = Instant::now();
    let missing = SnapshotDelta::new(
        Tick::new(5),
        DeltaHeader {
            base_tick: Tick::new(4),
            acked_tick: Tick::ZERO,
            ack_bits: 0,
        },
    );
    assert!(client.apply_at(&missing, t0).request_snapshot, "first attempt queued");
    assert_eq!(
        client.note_request_result_at(
            SendOutcome::NoSpace {
                envelope_bytes: 20,
                limit: 37_440,
            },
            t0,
        ),
        RequestFeedback::Deferred,
        "local refusal of the first SnapshotRequest"
    );
    let retry_at = t0 + Duration::from_millis(SNAPSHOT_REQUEST_RETRY_MS);
    let retried = client.apply_at(&missing, retry_at);
    assert!(!retried.request_snapshot, "not before the timer");
    let retried = client.poll_at(retry_at);
    assert!(retried.request_snapshot, "deferred retry emitted");
    assert_eq!(
        client.note_request_result_at(SendOutcome::Delivered { envelope_bytes: 20 }, retry_at),
        RequestFeedback::Accepted
    );

    // Host answers the accepted request with exactly one full snapshot, then confirms it.
    assert!(host.request_full(peer1()));
    let objects = vec![object(1, 2.0, 100.0), object(2, 3.0, 90.0)];
    let full = host.replicate(Tick::new(10), &objects);
    assert_eq!(full.len(), 1);
    let len = bytes_of(&full[0].message);
    assert_eq!(
        host.note_send_result(
            peer1(),
            full[0].tick,
            full[0].part_index,
            SendOutcome::Delivered { envelope_bytes: len },
        ),
        SendFeedback::Accepted
    );
    let applied = apply_all(&mut client, &full);
    assert!(applied[0].applied && applied[0].full);
    assert_eq!(client.tick(), Tick::new(10));
    assert_eq!(client.len(), 2);
    let cstats = client.stats();
    assert_eq!(cstats.full_snapshots, 1, "exactly one base restored");
    assert_eq!(cstats.snapshot_requests, 2);
    assert_eq!(cstats.snapshot_requests_accepted, 1);
    // The applied full snapshot satisfies the request: no further retries.
    assert!(!client.poll_at(t0 + Duration::from_secs(10)).request_snapshot);
    assert_eq!(client.stats().snapshot_requests, 2);
    assert!(host.ack_client(peer1(), Tick::new(10)));
    assert_eq!(host.stats().snapshots_confirmed, 1);
    assert!(host.replicate(Tick::new(11), &objects).is_empty());
}
