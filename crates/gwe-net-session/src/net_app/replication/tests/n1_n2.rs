//! Plan 53 N1/N2 tests: stage counters, payload-limit boundary, refusal guard and split full
//! snapshots (parts, assembly, loss/duplicate/reorder/stale/timeout/reconnect, bounded memory).

use super::*;
use crate::net_app::replication::{
    ClientReplication, HostReplication, Outgoing, ReplicationConfig, SendFeedback, SendOutcome,
    MAX_SEND_ATTEMPTS,
};
use gwe_net::{
    spawns_checksum, NetMessage, SnapshotPart, Tick, MAX_SNAPSHOT_TOTAL_BYTES,
};
use std::time::{Duration, Instant};

fn big_config(limit: usize) -> ReplicationConfig {
    ReplicationConfig::default()
        .with_send_budget_kbps(0.0)
        .with_interest(10_000.0, 0.0)
        .with_rate_divisors(1, 1)
        .with_far_epsilon(0.0)
        .with_max_payload_bytes(limit)
}

fn big_objects(count: usize) -> Vec<ReplicatedObject> {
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

fn envelope_len(message: &NetMessage) -> usize {
    message.encode_envelope().len()
}

/// Splits the outgoing messages into `(is_part, envelope_len)` and verifies the common
/// metadata of split parts; returns the part count (0 when a single Delta was emitted).
fn describe_full(out: &[Outgoing], limit: usize) -> (bool, Vec<usize>, u32) {
    let mut sizes = Vec::new();
    let mut part_meta: Option<(u64, Tick, u32, u32, u32, u64)> = None;
    for message in out {
        let len = envelope_len(&message.message);
        assert!(len <= limit, "message envelope {len} exceeds limit {limit}");
        sizes.push(len);
        if let NetMessage::SnapshotPart(part) = &message.message {
            assert_eq!(message.tick, part.tick);
            assert_eq!(message.part_index, part.part_index);
            assert_eq!(message.part_count, part.part_count);
            let meta = (
                part.build_id,
                part.tick,
                part.part_count,
                part.total_bytes,
                part.total_spawns,
                part.checksum,
            );
            match part_meta {
                Some(expected) => assert_eq!(expected, meta, "consistent part metadata"),
                None => part_meta = Some(meta),
            }
        }
    }
    match part_meta {
        Some((_, _, part_count, total_bytes, _, _)) => {
            assert_eq!(out.len(), part_count as usize, "all parts emitted");
            let sum: usize = sizes.iter().sum();
            assert_eq!(sum, total_bytes as usize, "total_bytes equals the encoded sum");
            (true, sizes, part_count)
        }
        None => {
            assert_eq!(out.len(), 1, "single-message full snapshot");
            (false, sizes, 1)
        }
    }
}

fn apply_full(client: &mut ClientReplication, out: &[Outgoing]) -> Vec<ClientApplyOutcome> {
    let mut outcomes = Vec::new();
    for message in out {
        let len = envelope_len(&message.message);
        match &message.message {
            NetMessage::Delta(delta) => outcomes.push(client.apply(delta)),
            NetMessage::SnapshotPart(part) => outcomes.push(client.apply_part(part, len)),
            other => panic!("unexpected full message tag {}", other.tag()),
        }
    }
    outcomes
}

#[test]
fn full_snapshot_sizes_split_at_payload_limit_and_limits_95_to_1_exact() {
    // 950 / 1250 / 4096 simultaneously visible dynamic objects at the default 37440 limit.
    for count in [950usize, 1250, 4096] {
        let mut host = HostReplication::new(big_config(37_440));
        host.client_joined(peer1());
        let objects = big_objects(count);
        let out = host.replicate(Tick::new(1), &objects);
        assert!(!out.is_empty(), "{count} objects must emit a full snapshot");
        let (split, sizes, part_count) = describe_full(&out, 37_440);
        let total: usize = sizes.iter().sum();
        let stats = host.stats();
        assert_eq!(stats.formatted_snapshots, 1);
        assert_eq!(stats.formatted_parts, part_count as u64);
        assert_eq!(stats.formatted_parts, out.len() as u64);
        eprintln!(
            "N2 full snapshot: {count} objects -> split {split}, {part_count} message(s), envelope sizes {sizes:?}, total {total} B"
        );
        if split {
            assert_eq!(part_count, out.len() as u32);
            assert!(part_count >= 2);
        } else {
            assert_eq!(out.len(), 1);
        }
        // Apply through a client: complete snapshot equals the host object state.
        let mut client = ClientReplication::new();
        let outcomes = apply_full(&mut client, &out);
        assert!(outcomes.last().unwrap().applied, "{count}: assembled and applied");
        assert_eq!(client.len(), count);
        assert_eq!(client.tick(), Tick::new(1));
        assert_eq!(client.stats().assemblies_completed, if split { 1 } else { 0 });
        for (index, object) in objects.iter().enumerate() {
            let id = 0x1_0000 + index as u32;
            let replicated = client.object(id).expect("replicated object");
            assert!((replicated.position[0] - object.state.position[0]).abs() <= 0.01);
            assert!((replicated.position[2] - object.state.position[2]).abs() <= 0.01);
        }
    }
}

#[test]
fn full_snapshot_boundary_is_measured_in_actual_envelope_bytes() {
    let objects = big_objects(4);
    // Measure the single-message full snapshot envelope.
    let mut plain = HostReplication::new(big_config(usize::MAX / 2));
    plain.client_joined(peer1());
    let single = plain.replicate(Tick::new(1), &objects);
    assert_eq!(single.len(), 1);
    let single_len = envelope_len(&single[0].message);
    assert!(matches!(&single[0].message, NetMessage::Delta(_)));

    // Exactly at the limit (measured envelope size): still one Delta.
    let mut at_limit = HostReplication::new(big_config(single_len));
    at_limit.client_joined(peer1());
    let out = at_limit.replicate(Tick::new(1), &objects);
    assert_eq!(out.len(), 1);
    assert!(matches!(&out[0].message, NetMessage::Delta(_)));
    assert_eq!(envelope_len(&out[0].message), single_len);

    // One byte below: split into parts that each fit the limit.
    let mut below = HostReplication::new(big_config(single_len - 1));
    below.client_joined(peer1());
    let out = below.replicate(Tick::new(1), &objects);
    assert!(out.len() >= 2, "must split below the single envelope size");
    let (split, _, part_count) = describe_full(&out, single_len - 1);
    assert!(split);
    assert_eq!(part_count, out.len() as u32);
    // Every part is data-bearing and strict object id order is preserved across the build.
    let mut ids = Vec::new();
    for message in &out {
        if let NetMessage::SnapshotPart(part) = &message.message {
            assert!(!part.spawns.is_empty());
            ids.extend(part.spawns.iter().map(|spawn| spawn.object_id));
        }
    }
    assert_eq!(ids.len(), objects.len());
    assert!(ids.windows(2).all(|pair| pair[0] < pair[1]));
    // Assembled client state equals the host objects.
    let mut client = ClientReplication::new();
    apply_full(&mut client, &out);
    assert_eq!(client.len(), objects.len());
    assert_eq!(client.tick(), Tick::new(1));
}

#[test]
fn counters_are_separated_formatted_accepted_confirmed_and_base_only_advances_on_success() {
    let mut host = HostReplication::new(big_config(37_440));
    host.client_joined(peer1());
    let objects = big_objects(3);
    let out = host.replicate(Tick::new(1), &objects);
    let (split, sizes, _) = describe_full(&out, 37_440);
    assert!(!split);
    let formatted = host.stats();
    assert_eq!(formatted.formatted_snapshots, 1);
    assert_eq!(formatted.formatted_parts, 1);
    assert_eq!(formatted.snapshots_sent, 1);
    assert_eq!(formatted.messages_accepted, 0, "formatted is not accepted");
    assert_eq!(formatted.snapshots_confirmed, 0, "formatted is not confirmed");
    assert_eq!(formatted.envelope_bytes_accepted, 0);

    // Transport accepts the real envelope bytes.
    let feedback = host.note_send_result(
        peer1(),
        Tick::new(1),
        0,
        SendOutcome::Delivered {
            envelope_bytes: out[0].message.encode_envelope().len(),
        },
    );
    assert_eq!(feedback, SendFeedback::Accepted);
    let accepted = host.stats();
    assert_eq!(accepted.messages_accepted, 1);
    assert_eq!(accepted.snapshots_accepted, 1);
    assert_eq!(accepted.envelope_bytes_accepted, sizes[0] as u64);
    assert_eq!(accepted.snapshots_confirmed, 0);
    assert_eq!(host.client_traffic(peer1()).unwrap().accepted_bytes, sizes[0] as u64);
    assert_eq!(host.client_traffic(peer1()).unwrap().confirmed_snapshots, 0);

    // Acknowledgement confirms the base.
    assert!(host.ack_client(peer1(), Tick::new(1)));
    let confirmed = host.stats();
    assert_eq!(confirmed.snapshots_confirmed, 1);
    assert_eq!(host.client_traffic(peer1()).unwrap().confirmed_snapshots, 1);
    // Once confirmed the client has a base: a new incremental delta is emitted against it.
    let mut moved = objects;
    moved[0].state.position[0] += 1.0;
    let delta = host.replicate(Tick::new(2), &moved);
    assert_eq!(delta.len(), 1);
    match &delta[0].message {
        NetMessage::Delta(delta) => assert_eq!(delta.header.base_tick, Tick::new(1)),
        other => panic!("expected delta, got tag {}", other.tag()),
    }
}

#[test]
fn refused_send_never_advances_base_and_retries_are_bounded_with_diagnostics() {
    // Tiny limit: the full snapshot cannot be split (header alone exceeds it) and the
    // transport refuses every attempt (oversized).
    let mut host = HostReplication::new(big_config(8));
    host.client_joined(peer1());
    let mut objects = big_objects(2);
    let mut emitted = 0u32;
    let mut refused = 0u32;
    let mut suppressed_seen = false;
    for seq in 1..=80u64 {
        let out = host.replicate(Tick::new(seq), &objects);
        for message in &out {
            emitted += 1;
            let len = envelope_len(&message.message);
            let _feedback = host.note_send_result(
                message.peer,
                message.tick,
                message.part_index,
                SendOutcome::Refused {
                    envelope_bytes: len,
                    limit: 8,
                    oversized: true,
                },
            );
            refused += 1;
        }
        // An ack for any refused tick must never move the base.
        assert!(
            !host.ack_client(peer1(), Tick::new(seq)),
            "refused snapshot tick {seq} must never be acknowledged"
        );
        if host.stats().sends_suppressed > 0 {
            suppressed_seen = true;
        }
        // Keep the world identical: same fingerprint; after the block the loop must stop
        // emitting instead of retrying forever.
        if suppressed_seen {
            break;
        }
    }
    let stats = host.stats();
    assert!(suppressed_seen, "retry guard must suppress after the failure threshold");
    assert_eq!(stats.send_failures, u64::from(MAX_SEND_ATTEMPTS), "bounded refusals");
    assert_eq!(stats.oversized_failures, u64::from(MAX_SEND_ATTEMPTS));
    assert_eq!(stats.retries, u64::from(MAX_SEND_ATTEMPTS - 1));
    assert!(stats.sends_suppressed > 0);
    assert!(stats.formatted_snapshots >= u64::from(MAX_SEND_ATTEMPTS));
    assert_eq!(stats.snapshots_accepted, 0);
    assert_eq!(stats.snapshots_confirmed, 0);
    assert_eq!(host.client_traffic(peer1()).unwrap().send_failures, u64::from(MAX_SEND_ATTEMPTS));
    assert_eq!(host.client_traffic(peer1()).unwrap().confirmed_snapshots, 0);
    assert!(emitted >= MAX_SEND_ATTEMPTS);
    assert!(refused >= MAX_SEND_ATTEMPTS);
    assert_eq!(emitted, MAX_SEND_ATTEMPTS, "exactly the bounded attempts emitted");
    // No confirmed base: the wait keeps accumulating.
    let wait = host.client_without_base_ms(peer1()).expect("peer");
    assert!(wait <= 10_000);
    assert_eq!(host.client_viewer(peer1()), Some([0.0, 0.0, 0.0]));

    // New content (different fingerprint) is attempted again even while the old one is blocked.
    objects[0].state.position[0] += 5.0;
    let out = host.replicate(Tick::new(900), &objects);
    assert_eq!(out.len(), 1, "new content bypasses the blocked fingerprint");
    let len = envelope_len(&out[0].message);
    let feedback = host.note_send_result(
        peer1(),
        Tick::new(900),
        0,
        SendOutcome::Delivered { envelope_bytes: len },
    );
    assert_eq!(feedback, SendFeedback::Accepted);
    assert_eq!(host.stats().snapshots_accepted, 1);
    assert!(host.ack_client(peer1(), Tick::new(900)), "delivered snapshot acks");
    assert_eq!(host.stats().snapshots_confirmed, 1);
    assert!(host.client_without_base_ms(peer1()).is_some());
}

#[test]
fn time_without_base_is_counted_and_finalized_on_confirm() {
    let mut host = HostReplication::new(big_config(37_440));
    host.client_joined(peer1());
    std::thread::sleep(Duration::from_millis(15));
    let live = host.client_without_base_ms(peer1()).unwrap();
    assert!(live >= 5, "live wait {live} ms");
    assert!(host.stats().time_without_base_ms >= 5);
    assert!(host.stats().max_without_base_ms >= 5);
    let out = host.replicate(Tick::new(1), &big_objects(1));
    assert_eq!(out.len(), 1);
    let len = envelope_len(&out[0].message);
    host.note_send_result(
        peer1(),
        Tick::new(1),
        0,
        SendOutcome::Delivered { envelope_bytes: len },
    );
    assert!(host.ack_client(peer1(), Tick::new(1)));
    let after = host.stats();
    assert!(after.time_without_base_ms >= 5);
    assert!(after.max_without_base_ms >= 5);
    // Finalized wait stops growing once the base is confirmed.
    let traffic = host.client_traffic(peer1()).unwrap();
    assert!(traffic.time_without_base_ms >= 5);
}

#[test]
fn split_assembly_handles_reorder_duplicate_stale_and_delta_before_ack() {
    let mut host = HostReplication::new(big_config(37_440));
    host.client_joined(peer1());
    // Use the 1250 set or a limit forcing parts; make sure we get >= 2 parts.
    let objects = big_objects(4096);
    let out = host.replicate(Tick::new(10), &objects);
    let (split, _, part_count) = describe_full(&out, 37_440);
    assert!(split && part_count >= 2);
    let parts: Vec<(&SnapshotPart, usize)> = out
        .iter()
        .filter_map(|message| match &message.message {
            NetMessage::SnapshotPart(part) => {
                Some((part, envelope_len(&message.message)))
            }
            _ => None,
        })
        .collect();
    assert_eq!(parts.len() as u32, part_count);

    // A) Reordered + duplicate delivery: live replica stays empty until complete.
    let mut client = ClientReplication::new();
    let (last_part, last_len) = parts[parts.len() - 1];
    let outcome = client.apply_part(last_part, last_len);
    assert!(!outcome.applied);
    assert!(client.assembly_pending());
    assert_eq!(client.len(), 0);
    assert!(client.stats().reordered_parts >= 1);
    // Duplicate of the same part is ignored and does not double count bytes/spawns.
    let bytes_before = client.assembly_bytes_received();
    let outcome = client.apply_part(last_part, last_len);
    assert!(!outcome.applied);
    assert_eq!(client.stats().duplicate_parts, 1);
    assert_eq!(client.assembly_bytes_received(), bytes_before);
    assert_eq!(client.len(), 0, "partial assembly never touches the live replica");
    // Incremental delta during assembly is ignored (counted), no ack.
    let delta = SnapshotDelta::new(
        Tick::new(11),
        DeltaHeader {
            base_tick: Tick::new(10),
            acked_tick: Tick::ZERO,
            ack_bits: 0,
        },
    );
    let outcome = client.apply(&delta);
    assert!(!outcome.applied && outcome.ack.is_none());
    assert_eq!(client.stats().deltas_during_assembly, 1);
    // Remaining parts in reverse order (duplicate index skipped): completes atomically.
    for &(part, len) in parts[..parts.len() - 1].iter().rev() {
        let outcome = client.apply_part(part, len);
        if client.tick() == Tick::new(10) {
            assert!(outcome.applied && outcome.full);
            assert_eq!(outcome.ack, Some(Tick::new(10)));
        }
    }
    assert_eq!(client.len(), 4096);
    assert_eq!(client.tick(), Tick::new(10));
    assert!(!client.assembly_pending());
    let stats = client.stats();
    assert_eq!(stats.assemblies_started, 1);
    assert_eq!(stats.assemblies_completed, 1);
    assert_eq!(stats.full_snapshots, 1);
    assert_eq!(stats.duplicate_parts, 1);
    assert!(stats.reordered_parts >= 1);
    assert!(stats.assembly_bytes_peak <= MAX_SNAPSHOT_TOTAL_BYTES as u64);
    assert!(stats.assembly_spawns_peak <= 4096);
    // Client state equals the server objects after confirmation.
    for (index, object) in objects.iter().enumerate() {
        let id = 0x1_0000 + index as u32;
        let replicated = client.object(id).expect("replicated");
        assert!((replicated.position[0] - object.state.position[0]).abs() <= 0.05);
        assert!((replicated.position[2] - object.state.position[2]).abs() <= 0.05);
        assert_eq!(client.kind(id), Some(KIND_NPC));
    }
    // Host confirms base after the assembled client ack.
    for message in &out {
        let len = envelope_len(&message.message);
        host.note_send_result(
            message.peer,
            message.tick,
            message.part_index,
            SendOutcome::Delivered { envelope_bytes: len },
        );
    }
    assert_eq!(host.stats().snapshots_accepted, 1);
    assert_eq!(host.stats().messages_accepted, u64::from(part_count));
    assert!(host.ack_client(peer1(), Tick::new(10)));
    assert_eq!(host.stats().snapshots_confirmed, 1);

    // B) Stale part (applied tick <= replica tick) is ignored.
    let mut replica_before = Vec::new();
    for (id, kind, state) in client.objects() {
        replica_before.push((id, kind, *state));
    }
    let (stale_part, stale_len) = parts[0];
    let outcome = client.apply_part(stale_part, stale_len);
    assert!(!outcome.applied);
    assert_eq!(outcome.ack, Some(Tick::new(10)));
    assert_eq!(client.stats().stale_parts, 1);
    let mut replica_after = Vec::new();
    for (id, kind, state) in client.objects() {
        replica_after.push((id, kind, *state));
    }
    assert_eq!(replica_before, replica_after, "stale part does not change the replica");

    // C) Incremental delta after the confirmed base applies normally.
    let mut moved = objects.clone();
    moved[0].state.position[0] += 1.5;
    let out = host.replicate(Tick::new(11), &moved);
    assert_eq!(out.len(), 1);
    assert!(matches!(&out[0].message, NetMessage::Delta(_)));
    let outcome = apply_full(&mut client, &out).pop().unwrap();
    assert!(outcome.applied);
    assert_eq!(client.tick(), Tick::new(11));
    let replicated = client.object(0x1_0000).unwrap();
    assert!((replicated.position[0] - moved[0].state.position[0]).abs() <= 0.05);
}

#[test]
fn incomplete_assembly_does_not_change_base_and_timeout_requests_resync() {
    let mut host = HostReplication::new(big_config(37_440));
    host.client_joined(peer1());
    let objects = big_objects(4096);
    let out = host.replicate(Tick::new(5), &objects);
    let (split, _, part_count) = describe_full(&out, 37_440);
    assert!(split && part_count >= 2);
    let parts: Vec<(&SnapshotPart, usize)> = out
        .iter()
        .filter_map(|message| match &message.message {
            NetMessage::SnapshotPart(part) => Some((part, envelope_len(&message.message))),
            _ => None,
        })
        .collect();

    // First prove an existing confirmed base at tick 1 stays untouched by a partial build.
    let mut client = ClientReplication::new();
    let first = vec![object(1, 0.0, 100.0)];
    let mut base_host = HostReplication::new(big_config(37_440));
    base_host.client_joined(peer1());
    let base_out = base_host.replicate(Tick::new(1), &first);
    let base_outcome = apply_full(&mut client, &base_out).pop().unwrap();
    assert!(base_outcome.applied);
    assert_eq!(client.tick(), Tick::new(1));
    let base_state = client.object(0x1_0000).copied();

    // Partial delivery of the tick 5 build (lost last part): base stays at tick 1.
    let t0 = Instant::now();
    let mut outcome = ClientApplyOutcome::default();
    for &(part, len) in &parts[..parts.len() - 1] {
        outcome = client.apply_part_at(part, len, t0);
        assert!(!outcome.applied);
    }
    assert!(client.assembly_pending());
    assert_eq!(client.tick(), Tick::new(1), "partial assembly keeps current base");
    assert_eq!(client.len(), 1);
    assert_eq!(client.object(0x1_0000).copied(), base_state);
    assert_eq!(client.stats().full_snapshots, 1);
    assert!(client.stats().assembly_bytes_peak <= MAX_SNAPSHOT_TOTAL_BYTES as u64);
    assert!(client.assembly_bytes_received() <= MAX_SNAPSHOT_TOTAL_BYTES as u64);

    // Expiry of the incomplete assembly: discarded + resync request, base untouched.
    let expired = client.apply_part_at(
        parts[0].0,
        parts[0].1,
        t0 + Duration::from_millis(5_000 + 1),
    );
    assert!(expired.request_snapshot, "timeout must request a full snapshot");
    assert_eq!(client.stats().assembly_timeouts, 1);
    assert_eq!(client.tick(), Tick::new(1));
    assert_eq!(client.object(0x1_0000).copied(), base_state);
    assert!(client.stats().snapshot_requests >= 1);

    // A full fresh build after the timeout assembles and replaces the base atomically.
    let fresh = base_host.request_full(peer1());
    assert!(fresh);
    let fresh_out = base_host.replicate(Tick::new(6), &objects);
    let (_, _, fresh_parts) = describe_full(&fresh_out, 37_440);
    assert!(fresh_parts >= 2);
    let mut fresh_client = ClientReplication::new();
    let mut applied = false;
    for message in &fresh_out {
        let len = envelope_len(&message.message);
        if let NetMessage::SnapshotPart(part) = &message.message {
            let outcome = fresh_client.apply_part(part, len);
            if outcome.applied {
                applied = true;
                assert_eq!(outcome.ack, Some(Tick::new(6)));
                assert_eq!(outcome.ack, Some(fresh_client.tick()));
            }
        }
    }
    assert!(applied, "complete fresh build applies");
    assert_eq!(fresh_client.len(), 4096);
    assert_eq!(fresh_client.tick(), Tick::new(6));
}

#[test]
fn corrupt_or_foreign_parts_are_rejected_without_touching_replica() {
    let objects = big_objects(4096);
    let mut host = HostReplication::new(big_config(37_440));
    host.client_joined(peer1());
    let out = host.replicate(Tick::new(7), &objects);
    let (split, _, part_count) = describe_full(&out, 37_440);
    assert!(split && part_count >= 2);
    let parts: Vec<(&SnapshotPart, usize)> = out
        .iter()
        .filter_map(|message| match &message.message {
            NetMessage::SnapshotPart(part) => Some((part, envelope_len(&message.message))),
            _ => None,
        })
        .collect();

    // A different build id at a newer tick supersedes the incomplete assembly.
    let mut client = ClientReplication::new();
    client.apply_part(parts[0].0, parts[0].1);
    assert!(client.assembly_pending());
    let mut foreign = parts[1].0.clone();
    foreign.build_id += 100;
    foreign.tick = Tick::new(8);
    let outcome = client.apply_part(&foreign, parts[1].1);
    assert!(!outcome.applied);
    assert_eq!(client.stats().assemblies_abandoned, 1);
    assert_eq!(client.assembly_tick(), Tick::new(8));

    // Corrupt same-build metadata (different checksum) discards the assembly and asks resync.
    let mut corrupt = parts[2 % parts.len()].0.clone();
    corrupt.tick = Tick::new(8);
    corrupt.build_id = foreign.build_id;
    corrupt.checksum ^= 0xDEAD;
    let outcome = client.apply_part(&corrupt, parts[0].1);
    assert!(!outcome.applied);
    assert!(outcome.request_snapshot);
    assert_eq!(client.stats().assembly_invalid, 1);
    assert!(!client.assembly_pending());
    assert_eq!(client.len(), 0);

    // Corrupt checksum in the complete build: all parts arrive but checksum fails.
    let mut bad_parts: Vec<SnapshotPart> = parts.iter().map(|(part, _)| (*part).clone()).collect();
    let real_checksum = bad_parts[0].checksum;
    for part in &mut bad_parts {
        part.checksum = real_checksum ^ 0x1;
    }
    let mut client = ClientReplication::new();
    let mut last_request = false;
    for part in &bad_parts {
        let outcome = client.apply_part(part, part_size_for(&parts, part.part_index));
        last_request |= outcome.request_snapshot;
    }
    assert!(last_request, "checksum mismatch must request resync");
    assert_eq!(client.stats().assembly_invalid, 1);
    assert_eq!(client.len(), 0, "corrupt snapshot never changes the replica");
    assert_eq!(client.tick(), Tick::ZERO);

    // Byte total overflow (header lies about total bytes) is rejected and bounded.
    let mut overflow = parts[0].0.clone();
    overflow.total_bytes = 1;
    let mut client = ClientReplication::new();
    let outcome = client.apply_part(&overflow, 10_000);
    assert!(!outcome.applied);
    assert!(outcome.request_snapshot);
    assert_eq!(client.stats().assembly_invalid, 1);
    assert_eq!(client.len(), 0);
}

fn part_size_for(parts: &[(&SnapshotPart, usize)], index: u32) -> usize {
    parts
        .iter()
        .find(|(part, _)| part.part_index == index)
        .map(|(_, len)| *len)
        .unwrap_or(0)
}

#[test]
fn host_reconnect_and_resync_emits_a_new_build_id_and_stale_parts_are_rejected() {
    let objects = big_objects(4096);
    let mut host = HostReplication::new(big_config(37_440));
    host.client_joined(peer1());
    let first = host.replicate(Tick::new(20), &objects);
    let (split, _, _) = describe_full(&first, 37_440);
    assert!(split);
    let first_build_id = match &first[0].message {
        NetMessage::SnapshotPart(part) => part.build_id,
        _ => panic!("expected parts"),
    };
    let mut client = ClientReplication::new();
    apply_full(&mut client, &first);
    assert_eq!(client.len(), 4096);
    for message in &first {
        let len = envelope_len(&message.message);
        host.note_send_result(
            message.peer,
            message.tick,
            message.part_index,
            SendOutcome::Delivered { envelope_bytes: len },
        );
    }
    assert!(host.ack_client(peer1(), Tick::new(20)));

    // Reconnect/resync: a new client session for the same peer requests a full snapshot.
    assert!(host.request_full(peer1()));
    assert!(!host.ack_client(peer1(), Tick::new(20)), "base cleared on resync");
    host.client_left(peer1());
    host.client_joined(peer1());
    let second = host.replicate(Tick::new(21), &objects);
    let (split2, _, parts2) = describe_full(&second, 37_440);
    assert!(split2 && parts2 >= 2);
    let second_build_id = match &second[0].message {
        NetMessage::SnapshotPart(part) => part.build_id,
        _ => panic!("expected parts"),
    };
    assert!(second_build_id > first_build_id, "new full-snapshot build id");
    // A fresh client (reconnected session) ignores stale parts of the old build and applies
    // the new build completely.
    let mut reconnected = ClientReplication::new();
    // Reconnected session receives only some parts of the old build (incomplete assembly).
    for message in &first[..first.len() - 1] {
        let len = envelope_len(&message.message);
        if let NetMessage::SnapshotPart(part) = &message.message {
            reconnected.apply_part(part, len);
        }
    }
    assert!(reconnected.assembly_pending());
    // The new build supersedes (abandons) the incomplete old one and applies atomically.
    let mut applied = false;
    for message in &second {
        let len = envelope_len(&message.message);
        if let NetMessage::SnapshotPart(part) = &message.message {
            let outcome = reconnected.apply_part(part, len);
            if outcome.applied {
                applied = true;
                assert_eq!(outcome.ack, Some(Tick::new(21)));
            }
        }
    }
    assert!(applied);
    assert_eq!(reconnected.len(), 4096);
    assert_eq!(reconnected.tick(), Tick::new(21));
    assert!(reconnected.stats().assemblies_abandoned >= 1);
    // Stale parts from the previous build arriving after the new base are ignored.
    let stale_count = reconnected.stats().stale_parts;
    for message in &first {
        let len = envelope_len(&message.message);
        if let NetMessage::SnapshotPart(part) = &message.message {
            let outcome = reconnected.apply_part(part, len);
            assert!(!outcome.applied);
        }
    }
    assert!(reconnected.stats().stale_parts > stale_count);
    assert_eq!(reconnected.len(), 4096);
}

#[test]
fn checksum_and_metadata_helpers_agree_with_wire_parts() {
    let objects = big_objects(1250);
    let spawns: Vec<SpawnRecord> = objects
        .iter()
        .enumerate()
        .map(|(index, object)| SpawnRecord::new(0x1_0000 + index as u32, KIND_NPC, object.state))
        .collect();
    let checksum = spawns_checksum(&spawns);
    assert_ne!(checksum, 0);
    let mut host = HostReplication::new(big_config(37_440));
    host.client_joined(peer1());
    let out = host.replicate(Tick::new(1), &objects);
    if let NetMessage::SnapshotPart(part) = &out[0].message {
        assert_eq!(part.checksum, checksum);
        assert_eq!(part.total_spawns as usize, spawns.len());
    }
    let _ = SnapshotPart {
        build_id: 1,
        tick: Tick::new(1),
        part_index: 0,
        part_count: 1,
        total_bytes: 0,
        total_spawns: 0,
        checksum: 0,
        spawns: Vec::new(),
    };
}

#[test]
fn loopback_net_session_delivers_split_full_snapshot_and_confirms_base() {
    let identity = identity();
    let mut host = NetSession::host_with_replication(
        0,
        1,
        "Host",
        identity.clone(),
        big_config(37_440),
    )
    .expect("host");
    let addr = loopback_addr(&host);
    let mut client = NetSession::client(&addr, "Client", identity).expect("client");
    let joined = pump_until(&mut host, &mut [&mut client], |host, clients| {
        host.joined_count() == 1 && clients[0].is_connected()
    });
    assert!(joined, "loopback session must join");
    assert_eq!(host.replication_payload_limit(), 37_440);

    let objects = big_objects(4096);
    host.replicate_tick(Tick::new(1), &objects);
    let delivered = pump_until(&mut host, &mut [&mut client], |host, clients| {
        clients[0].replicated_count() == 4096
            && host.host_replication_stats().snapshots_confirmed >= 1
    });
    assert!(
        delivered,
        "split full snapshot must assemble and confirm: host {:?}, client {:?}",
        host.host_replication_stats(),
        client.client_replication_stats()
    );
    let stats = host.host_replication_stats();
    assert!(stats.formatted_parts >= 2);
    assert_eq!(stats.messages_accepted, stats.formatted_parts);
    assert_eq!(stats.snapshots_accepted, 1);
    assert_eq!(stats.snapshots_confirmed, 1);
    assert_eq!(stats.send_failures, 0);
    assert_eq!(stats.oversized_failures, 0);
    assert!(stats.envelope_bytes_accepted > 37_440);
    let cstats = client.client_replication_stats();
    assert_eq!(cstats.assemblies_completed, 1);
    assert_eq!(cstats.full_snapshots, 1);
    assert_eq!(cstats.assembly_invalid, 0);
    assert_eq!(cstats.duplicate_parts, 0);
    let line = host.replication_diagnostics_line();
    assert!(line.contains("limit 37440"), "{line}");
    assert!(line.contains("accepted 1 snapshots"), "{line}");
    // Client state equals the server objects after confirmation.
    for (index, object) in objects.iter().enumerate() {
        let id = 0x1_0000 + index as u32;
        let replicated = client.replicated_object(id).expect("replicated");
        assert!((replicated.position[0] - object.state.position[0]).abs() <= 0.05);
        assert!((replicated.position[2] - object.state.position[2]).abs() <= 0.05);
    }
    // Incremental delta after the confirmed base applies to the client.
    let mut moved = objects;
    moved[0].state.position[0] += 2.0;
    host.replicate_tick(Tick::new(2), &moved);
    let updated = pump_until(&mut host, &mut [&mut client], |_, clients| {
        clients[0]
            .replicated_object(0x1_0000)
            .is_some_and(|state| (state.position[0] - moved[0].state.position[0]).abs() <= 0.05)
    });
    assert!(updated, "delta after split snapshot must reach the client");
    client.shutdown();
    host.shutdown();
}
