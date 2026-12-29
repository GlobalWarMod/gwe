//! Per-peer gate crossing or one-shot administrative move on the same host.
//! No shared inventory or player data crosses this server boundary.
use super::*;
use crate::travel_volume::{contains, crosses};
use glam::{Mat3, Vec3};
use gwe_alife::spawn::TriggerShape;
struct Gate {
    id: u32,
    origin: Vec3,
    inverse: Mat3,
    shapes: Vec<TriggerShape>,
}
impl Gate {
    fn entered(&self, before: Vec3, now: Vec3) -> bool {
        let d = before.distance_squared(now);
        if !(d > 0. && d <= 64.) {
            return false;
        }
        let start = self.inverse * (before - self.origin);
        let end = self.inverse * (now - self.origin);
        !self.shapes.iter().any(|s| contains(s, start))
            && self
                .shapes
                .iter()
                .any(|s| contains(s, end) || crosses(s, start, end))
    }
}
use gwe_alife::{GameGraph, SpawnFile};
pub(super) struct Offer {
    name: String,
    dest: String,
    gates: Vec<Gate>,
    previous: std::collections::HashMap<gwe_net::PeerId, Vec3>,
    policy: crate::travel_policy::Policy,
}
impl Offer {
    pub(super) fn load(root: &str, level: &str, rotating: bool) -> Result<Option<Self>, String> {
        let name = std::env::var("GWE_TRAVEL_PLAYER").unwrap_or_default();
        let Ok(dest) = std::env::var("GWE_TRAVEL_DEST") else {
            return if name.is_empty() {
                Ok(None)
            } else {
                Err("missing GWE_TRAVEL_DEST".into())
            };
        };
        if rotating || dest == level {
            return Err("invalid travel configuration".into());
        }
        let path = Path::new(root).join("gamedata/spawns/all.spawn");
        let (graph, _) = GameGraph::load_from_spawn_file(&path).map_err(|e| e.to_string())?;
        let spawn = SpawnFile::load_all_spawn_file(&path).map_err(|e| e.to_string())?;
        let from = graph.level_by_name(level).ok_or("missing source")?.id;
        let gates: Vec<_> = spawn
            .transitions
            .iter()
            .filter(|t| {
                t.level == dest
                    && t.validate_graph(&graph)
                        .is_ok_and(|(a, b)| a == from && b != a)
                    && t.position
                        .iter()
                        .chain(t.angles.iter())
                        .all(|v| v.is_finite())
            })
            .filter_map(|t| {
                let o = spawn.objects.iter().find(|o| o.spawn_id == t.spawn_id)?;
                let [x, y, z] = o.angle;
                Some(Gate {
                    id: t.spawn_id,
                    origin: o.position.into(),
                    inverse: Mat3::from_euler(glam::EulerRot::YXZ, -y, -x, -z).transpose(),
                    shapes: t.shapes.clone(),
                })
            })
            .collect();
        if gates.is_empty() {
            return Err("missing travel edge".into());
        }
        Ok(Some(Self {
            name,
            dest,
            gates,
            previous: Default::default(),
            policy: crate::travel_policy::Policy::load(root)?,
        }))
    }
    pub(super) fn try_send(
        &mut self,
        net: &mut NetSession,
        source: &str,
        tick: u64,
    ) -> Result<bool, String> {
        if self.name.is_empty() {
            let peers = net.joined_peers();
            self.previous.retain(|p, _| peers.contains(p));
            for peer in peers {
                let Some(state) = net.server_players().and_then(|p| p.state_of(peer)) else {
                    continue;
                };
                let now = Vec3::from(state.position);
                let Some(old) = self.previous.insert(peer, now) else {
                    continue;
                };
                if let Some(gate) = self.gates.iter().find(|g| g.entered(old, now)) {
                    match self.policy.require_player(source, &self.dest, tick) {
                        Ok(()) => {
                            if let Err(e) = net.offer_peer(peer, &self.dest, gate.id) {
                                log::warn!("travel offer failed {e}")
                            }
                        }
                        Err(e) => log::warn!("travel denied {e}"),
                    }
                }
            }
            return Ok(false);
        }
        if net.travel_peer_count() == 0 {
            return Ok(false);
        }
        if !self.policy.check(source, &self.dest, "player", tick)? {
            return Err("denied by travel policy".into());
        }
        net.travel_offer(&self.name, &self.dest, self.gates[0].id)
    }
}

#[test]
fn travel_gate_crossing_skips_teleports_and_inside_motion() {
    let g = Gate {
        id: 1,
        origin: Vec3::ZERO,
        inverse: Mat3::IDENTITY,
        shapes: vec![TriggerShape::Sphere([0.; 3], 0.5)],
    };
    assert!(g.entered(-Vec3::X, Vec3::X));
    assert!(g.entered(-Vec3::X, Vec3::ZERO));
    assert!(!g.entered(Vec3::ZERO, Vec3::X));
    assert!(!g.entered(Vec3::X * 10., Vec3::ZERO));
}
