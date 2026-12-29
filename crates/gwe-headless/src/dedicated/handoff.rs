//! One-shot administrative move to another server on the same host.
//! No shared inventory or player data crosses this server boundary.
use super::*;
use gwe_alife::{GameGraph, SpawnFile};
pub(super) struct Offer {
    name: String,
    dest: String,
    gate: u32,
    policy: crate::travel_policy::Policy,
}
impl Offer {
    pub(super) fn load(root: &str, level: &str, rotating: bool) -> Result<Option<Self>, String> {
        let Ok(name) = std::env::var("GWE_TRAVEL_PLAYER") else {
            return Ok(None);
        };
        let dest = std::env::var("GWE_TRAVEL_DEST").map_err(|_| "missing GWE_TRAVEL_DEST")?;
        if rotating || name.is_empty() || dest == level {
            return Err("invalid administrative travel".into());
        }
        let path = Path::new(root).join("gamedata/spawns/all.spawn");
        let (graph, _) = GameGraph::load_from_spawn_file(&path).map_err(|e| e.to_string())?;
        let spawn = SpawnFile::load_all_spawn_file(&path).map_err(|e| e.to_string())?;
        let from = graph.level_by_name(level).ok_or("missing source")?.id;
        let gate = spawn
            .transitions
            .iter()
            .find(|t| {
                t.level == dest
                    && t.validate_graph(&graph)
                        .is_ok_and(|(a, b)| a == from && b != a)
                    && t.position
                        .iter()
                        .chain(t.angles.iter())
                        .all(|v| v.is_finite())
            })
            .ok_or("missing travel edge")?
            .spawn_id;
        Ok(Some(Self {
            name,
            dest,
            gate,
            policy: crate::travel_policy::Policy::load(root)?,
        }))
    }
    pub(super) fn try_send(
        &self,
        net: &mut NetSession,
        source: &str,
        tick: u64,
    ) -> Result<bool, String> {
        if net.travel_peer_count() == 0 {
            return Ok(false);
        }
        if !self.policy.check(source, &self.dest, "player", tick)? {
            return Err("denied by travel policy".into());
        }
        net.travel_offer(&self.name, &self.dest, self.gate)
    }
}
