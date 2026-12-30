//! Offline placement of a real actor or prop for a deterministic water route.
//! The water plane, heat, damage, movement and final pose use the regular game paths.
use crate::{moving_prop::Props, player::PlayerSystem, sim_app::SimRuntime, Config};
use gwe_physics::{BodyId, Vec3};
use gwe_render::snow_tracks::SnowTracks;

#[derive(Clone, Copy, Debug, PartialEq)]
enum Target {
    Player,
    Npc,
    Prop,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct Route {
    target: Target,
    x: f32,
    z: f32,
    frame: u64,
    height: f32,
    body: Option<BodyId>,
}

impl Route {
    pub(crate) fn parse(text: &str) -> Result<Self, String> {
        let err = "expected --stress-water player|npc|prop,X,Z,FRAME[,HEIGHT]";
        let mut fields = text.split(',');
        let target = match fields.next() {
            Some("player") => Target::Player,
            Some("npc") => Target::Npc,
            Some("prop") => Target::Prop,
            _ => return Err(err.into()),
        };
        let mut coord = || fields.next()?.parse::<f32>().ok().filter(|v| v.is_finite());
        let x = coord().ok_or(err)?;
        let z = coord().ok_or(err)?;
        let frame = fields.next().and_then(|s| s.parse().ok()).filter(|f| *f > 0).ok_or(err)?;
        let height = match fields.next() {
            None => 0.045,
            Some(s) => s.parse::<f32>().ok()
                .filter(|v| (0.02..=6.).contains(v)).ok_or(err)?,
        };
        if fields.next().is_some() {
            return Err(err.into());
        }
        Ok(Self { target, x, z, frame, height, body: None })
    }

    pub(crate) fn validate(&self, cfg: &Config) -> Result<(), String> {
        if !cfg.headless || !cfg.play || cfg.net_host || cfg.net_connect.is_some()
            || cfg.stress_platform || cfg.test_scene || cfg.level_transitions
            || self.target == Target::Npc && !cfg.sim
            || self.target == Target::Prop && cfg.moving_prop.is_none()
        {
            return Err("water route requires offline --headless --play, --sim for npc or --moving-prop for prop".into());
        }
        Ok(())
    }

    pub(crate) fn place(
        &mut self,
        frame: u64,
        tracks: &SnowTracks,
        player: Option<&mut PlayerSystem>,
        mut sim: Option<&mut SimRuntime>,
        props: Option<&mut Props>,
    ) -> Result<(), String> {
        if frame != self.frame {
            return Ok(());
        }
        let y = tracks.water_height_at(self.x, self.z).ok_or("water route outside liquid CFORM")?;
        let pl = player.ok_or("water route requires a player")?;
        let feet = Vec3::new(self.x, y + self.height, self.z);
        match self.target {
            Target::Player => {
                let delta = glam::Vec3::from_array(feet.to_array()) - pl.controller.player.position;
                pl.nudge_position(delta, sim.as_mut().map(|rt| &mut rt.sim.physics))?;
            }
            Target::Npc => {
                let world = &mut sim.ok_or("missing water route simulation")?.sim;
                if !world.remove_agent(0) || !world.respawn_agent(0, Some(feet + Vec3::Y * 0.9)) {
                    return Err("water route could not place the first NPC".into());
                }
            }
            Target::Prop => {
                let world = pl.physics_world_mut(sim.as_mut().map(|rt| &mut rt.sim.physics))
                    .ok_or("missing water route physics")?;
                self.body = Some(props.ok_or("missing water route props")?.water_probe(world, feet)?);
            }
        }
        println!("water route: {:?} x={} y={y:.5} z={} frame={frame}", self.target, self.x, self.z);
        Ok(())
    }

    pub(crate) fn trace(
        &self,
        frame: u64,
        tracks: &SnowTracks,
        player: Option<&mut PlayerSystem>,
        mut sim: Option<&mut SimRuntime>,
    ) {
        if frame < self.frame {
            return;
        }
        let Some(pl) = player else { return };
        let pos = match self.target {
            Target::Player => Some(pl.controller.player.position.to_array()),
            Target::Npc => sim.as_deref().and_then(|rt| rt.sim.character_position(0))
                .map(|p| [p.x, p.y - 0.9, p.z]),
            Target::Prop => self.body.and_then(|id| {
                pl.physics_world_mut(sim.as_mut().map(|rt| &mut rt.sim.physics))?
                    .liquid_load(id).map(|p| p.0)
            }),
        };
        if let Some([x, y, z]) = pos {
            let swimming = match self.target {
                Target::Player => pl.swimming(),
                Target::Npc => sim.as_deref().is_some_and(|rt| rt.sim.npc_swimming(0)),
                Target::Prop => false,
            };
            println!("water sample: frame={frame} {:?} x={x:.4} y={y:.4} z={z:.4} swimming={} closed={} damage={} climbing={}",
                self.target, swimming, tracks.ice_closed(x, z), tracks.ice_damage().len(),
                match self.target {
                    Target::Player => pl.climbing_ice(),
                    Target::Npc => sim.as_deref().is_some_and(|rt| rt.sim.npc_climbing_ice(0)),
                    Target::Prop => false,
                });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn water_route_is_strictly_offline() {
        let route = Route::parse("npc,-180,183,240").unwrap();
        let mut cfg = Config { headless: true, play: true, sim: true, ..Default::default() };
        assert!(route.validate(&cfg).is_ok());
        assert_eq!(route.height, 0.045);
        assert_eq!(Route::parse("player,-180,183,461,1.8").unwrap().height, 1.8);
        for bad in ["0", "-1", "inf", "NaN", "6.01", "0.5,0.6"] {
            assert!(Route::parse(&format!("player,0,0,1,{bad}")).is_err());
        }
        cfg.net_host = true;
        assert!(route.validate(&cfg).is_err());
        for bad in ["player,NaN,0,1", "npc,0,0,0", "prop,0,0,1,1,2", "boat,0,0,1"] {
            assert!(Route::parse(bad).is_err());
        }
    }
}
