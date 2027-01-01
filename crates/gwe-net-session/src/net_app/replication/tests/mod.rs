use std::time::{Duration, Instant};

use gwe_net::{
    Channel, DeltaHeader, NetMessage, ObjectState, PeerId, SnapshotDelta, SpawnRecord, Tick,
};

use crate::net_app::{LevelIdentity, NetSession};
use super::*;

mod loopback;
mod policy_23b;
mod snapshot;

fn identity() -> LevelIdentity {
    LevelIdentity {
        name: "factory".to_owned(),
        configs_hash: 0x1111_2222_3333_4444,
        geom_hash: 0x5555_6666_7777_8888,
        cform_hash: 0x9999_aaaa_bbbb_cccc,
        manifest_version: gwe_configs::manifest::MANIFEST_VERSION,
        manifest_hash: 0xdddd_eeee_ffff_0001,
    }
}

fn state(x: f32, hp: f32) -> ObjectState {
    ObjectState {
        position: [x, 0.0, 0.0],
        yaw: 0.0,
        pitch: 0.0,
        velocity: [1.0, 0.0, 0.0],
        anim_clip: 1,
        anim_phase: 0.25,
        hp,
        flags: FLAG_ALIVE,
        npc: None,
    }
}

fn object(key: u64, x: f32, hp: f32) -> ReplicatedObject {
    ReplicatedObject {
        key,
        kind: KIND_NPC,
        state: state(x, hp),
        sector: None,
    }
}

fn peer1() -> PeerId {
    PeerId::new(1)
}

fn apply_all(client: &mut ClientReplication, outgoing: &[Outgoing]) -> Vec<ClientApplyOutcome> {
    let mut outcomes = Vec::new();
    for message in outgoing {
        if let NetMessage::Delta(delta) = &message.message {
            outcomes.push(client.apply(delta));
        }
    }
    outcomes
}

fn network_objects(count: usize) -> Vec<ReplicatedObject> {
    (0..count)
        .map(|i| {
            let x = (i % 20) as f32 * 4.0 - 40.0;
            let z = (i / 20) as f32 * 4.0 - 20.0;
            ReplicatedObject {
                key: i as u64,
                kind: KIND_NPC,
                state: ObjectState {
                    position: [x, 0.0, z],
                    yaw: 0.0,
                    pitch: 0.0,
                    velocity: [1.5, 0.0, 0.0],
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

fn loopback_addr(host: &NetSession) -> String {
    host.local_addr()
        .expect("host local address")
        .replace("0.0.0.0", "127.0.0.1")
}

fn pump_until(
    host: &mut NetSession,
    clients: &mut [&mut NetSession],
    mut done: impl FnMut(&NetSession, &[&mut NetSession]) -> bool,
) -> bool {
    for _ in 0..5000 {
        host.poll();
        for client in clients.iter_mut() {
            client.poll();
        }
        if done(host, clients) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    false
}
mod n1_n2;
mod r1_r3;
