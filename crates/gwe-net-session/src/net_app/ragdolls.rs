use std::collections::{BTreeMap, HashMap};

use gwe_net::{RagdollDelta, RagdollPose, RagdollSnapshot, MAX_RAGDOLL_POSES};

use super::{Channel, NetMessage, NetRole, NetSession, PeerId, Transport};

const SEND_INTERVAL_TICKS: u64 = 6;
pub(super) const RAGDOLL_CHANNEL: Channel = Channel::ReliableOrdered;

type Poses = BTreeMap<(u32, u32), RagdollPose>;

#[derive(Default)]
pub(super) struct RagdollStream {
    sent: HashMap<PeerId, (u64, Poses)>,
    received: Replica,
    staged: Replica,
}

#[derive(Default)]
struct Replica {
    tick: Option<u64>,
    poses: Poses,
    changed: bool,
}

impl Replica {
    fn apply(&mut self, update: RagdollDelta) {
        if self.tick.is_some_and(|tick| update.tick <= tick) {
            return;
        }
        let removed = update
            .removed
            .iter()
            .filter(|id| self.poses.contains_key(*id))
            .count();
        let added = update
            .poses
            .iter()
            .filter(|pose| !self.poses.contains_key(&pose.identity))
            .count();
        if self.poses.len() - removed + added > MAX_RAGDOLL_POSES {
            return;
        }
        for identity in update.removed {
            self.poses.remove(&identity);
        }
        for pose in update.poses {
            self.poses.insert(pose.identity, pose);
        }
        self.tick = Some(update.tick);
        self.changed = true;
    }

    fn take(&mut self) -> Option<RagdollSnapshot> {
        if !std::mem::take(&mut self.changed) {
            return None;
        }
        Some(RagdollSnapshot {
            tick: self.tick?,
            poses: self.poses.values().cloned().collect(),
        })
    }
}

impl RagdollStream {
    pub(super) fn forget_peer(&mut self, peer: PeerId) {
        self.sent.remove(&peer);
    }

    pub(super) fn apply(&mut self, update: RagdollDelta, staged: bool) {
        if staged {
            self.staged.apply(update);
        } else {
            self.received.apply(update);
        }
    }

    pub(super) fn finish_travel(&mut self) {
        self.sent.clear();
        self.received = std::mem::take(&mut self.staged);
    }
}

impl NetSession {
    /// Submit the current pose set after a committed host simulation tick.
    /// The session limits updates to 10 Hz at a 60 Hz simulation rate.
    pub fn send_ragdolls(&mut self, snapshot: &RagdollSnapshot) -> Result<(), String> {
        if self.role != NetRole::Host || !self.is_connected() || self.travel_target().is_some() {
            return Err("ragdoll replication requires an active host".into());
        }
        if self.clients.is_empty()
            || self.clients.iter().all(|client| {
                self.ragdolls
                    .sent
                    .get(&client.peer)
                    .is_some_and(|(tick, _)| {
                        snapshot.tick.saturating_sub(*tick) < SEND_INTERVAL_TICKS
                    })
            })
        {
            return Ok(());
        }
        snapshot.validate().map_err(|error| error.to_string())?;
        let current: Poses = snapshot
            .poses
            .iter()
            .map(|pose| (pose.identity, pose.clone()))
            .collect();
        let mut first_error = None;
        for client in &self.clients {
            let peer = client.peer;
            let (poses, removed) = if let Some((tick, previous)) = self.ragdolls.sent.get_mut(&peer)
            {
                if snapshot.tick.saturating_sub(*tick) < SEND_INTERVAL_TICKS {
                    continue;
                }
                let poses: Vec<_> = current
                    .values()
                    .filter(|&pose| previous.get(&pose.identity) != Some(pose))
                    .cloned()
                    .collect();
                let removed: Vec<_> = previous
                    .keys()
                    .filter(|id| !current.contains_key(*id))
                    .copied()
                    .collect();
                if poses.is_empty() && removed.is_empty() {
                    *tick = snapshot.tick;
                    continue;
                }
                (poses, removed)
            } else {
                (snapshot.poses.clone(), Vec::new())
            };
            let delta = NetMessage::RagdollDelta(RagdollDelta {
                tick: snapshot.tick,
                poses,
                removed,
            });
            let wire = self.travel_bytes(peer, delta.encode_envelope());
            match self.transport.send(peer, RAGDOLL_CHANNEL, &wire) {
                Ok(()) => {
                    self.ragdolls
                        .sent
                        .insert(peer, (snapshot.tick, current.clone()));
                }
                Err(error) => {
                    first_error.get_or_insert_with(|| {
                        format!("ragdoll update to peer {}: {error}", peer.raw())
                    });
                }
            }
        }
        first_error.map_or(Ok(()), Err)
    }

    /// Take the latest reconstructed pose set since the last call.
    pub fn take_ragdolls(&mut self) -> Option<RagdollSnapshot> {
        if self.role != NetRole::Client || !self.is_connected() || self.travel_target().is_some() {
            return None;
        }
        self.ragdolls.received.take()
    }
}

#[cfg(test)]
mod tests {
    use gwe_net::{RagdollPart, RAGDOLL_PARTS};

    use super::*;
    use crate::net_app::tests::{loopback_addr, pump, test_identity};

    fn pose(identity: (u32, u32)) -> RagdollPose {
        RagdollPose {
            identity,
            born: 7,
            parts: [RagdollPart {
                position: [1.0, 2.0, 3.0],
                rotation: [0.0, 0.0, 0.0, 1.0],
            }; RAGDOLL_PARTS],
        }
    }

    #[test]
    fn ragdoll_loopback_sends_late_join_baseline_and_removes_old_incarnation() {
        let map = test_identity("factory");
        let mut host = NetSession::host(0, 4, "Host", map.clone()).unwrap();
        let mut client = NetSession::client(&loopback_addr(&host), "Client", map).unwrap();
        let mut snapshot = RagdollSnapshot {
            tick: 10,
            poses: (0..MAX_RAGDOLL_POSES as u32)
                .map(|id| pose((id, 1)))
                .collect(),
        };
        // A corpse already exists when the client joins.
        host.send_ragdolls(&snapshot).unwrap();
        assert!(pump(&mut host, &mut client, |h, c| h.joined_count() == 1
            && c.is_connected()));
        host.send_ragdolls(&snapshot).unwrap();
        assert!(pump(&mut host, &mut client, |_, c| c
            .ragdolls
            .received
            .changed));
        assert_eq!(client.take_ragdolls(), Some(snapshot.clone()));

        snapshot.tick += 1;
        snapshot.poses[0] = pose((0, 2));
        snapshot.poses[0].parts[0].position[0] += 1.0;
        host.send_ragdolls(&snapshot).unwrap();
        assert_eq!(host.ragdolls.sent[&host.clients[0].peer].0, 10);
        snapshot.tick = 16;
        host.send_ragdolls(&snapshot).unwrap();
        assert!(pump(&mut host, &mut client, |_, c| c
            .ragdolls
            .received
            .changed));
        assert_eq!(client.take_ragdolls(), Some(snapshot.clone()));

        snapshot.tick += 6;
        snapshot.poses.clear();
        host.send_ragdolls(&snapshot).unwrap();
        assert!(pump(&mut host, &mut client, |_, c| c
            .ragdolls
            .received
            .changed));
        assert_eq!(client.take_ragdolls(), Some(snapshot));
    }

    #[test]
    fn ragdoll_replica_installs_staged_epoch_and_rejects_stale_ticks() {
        let mut stream = RagdollStream::default();
        for (tick, id, staged) in [(180, 0, false), (8, 1, true), (7, 2, true)] {
            stream.apply(
                RagdollDelta {
                    tick,
                    poses: vec![pose((id, 0))],
                    removed: Vec::new(),
                },
                staged,
            );
        }
        assert_eq!(stream.received.take().unwrap().poses, vec![pose((0, 0))]);
        stream.finish_travel();
        assert_eq!(
            stream.received.take().unwrap(),
            RagdollSnapshot {
                tick: 8,
                poses: vec![pose((1, 0))],
            }
        );
    }
}
