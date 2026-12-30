use super::*;
use gwe_render::snow_tracks::SnowTracks;

impl Props {
    /// Apply a load once per fixed tick, immediately before Rapier solves contacts.
    /// The original CFORM sheet still supports other props on intact ice.
    pub(crate) fn load_ice(
        &self,
        world: &mut RapierPhysicsWorld,
        tracks: &SnowTracks,
        dt: f32,
    ) {
        if !world.local_ice_ready() {
            return;
        }
        let scale = tracks.water_motion().prop_scale;
        let enabled = scale > 0. && tracks.ice_enabled();
        let _zone = gwe_profiler::zone!("phys/ice_props");
        for prop in &self.bodies {
            if prop.door {
                continue;
            }
            let Some(id) = prop.body else { continue };
            if !enabled {
                world.set_prop_liquid_passthrough(id, false);
                continue;
            }
            let Some(([x, bottom, z], speed, kg)) = world.liquid_load(id) else { continue };
            // Open water never exerts a solid contact impulse. A body
            // already under the sheet must not snap back onto it.
            let pass = match tracks.ice_surface(x, z) {
                None => true,
                Some(y) if bottom < y - 0.05 => true,
                Some(y) if bottom - y > (speed.max(0.) + 9.81 * dt) * dt + 0.012 => {
                    !tracks.ice_closed(x, z)
                }
                Some(y) if speed < -0.1 => !tracks.ice_closed(x, z) || bottom < y,
                Some(y) => tracks
                    .ice_contact_mass([x, y, z], speed.max(0.), dt, kg * scale)
                    .is_none(),
            };
            world.set_prop_liquid_passthrough(id, pass);
        }
    }

    /// Reposition an existing, rendered dynamic body for a headless water route.
    /// Keep its real shape, mass and collider, but omit the periodic demo impulse.
    pub(crate) fn water_probe(
        &mut self,
        world: &mut RapierPhysicsWorld,
        center: V,
    ) -> Result<BodyId, String> {
        let p = self.bodies.iter_mut().find(|p| !p.door)
            .ok_or("water route needs a dynamic prop")?;
        p.interactive = true;
        p.before_tick(world)?;
        let id = p.body.ok_or("water route needs a loaded body")?;
        let mut pose = world.body_transform(id).ok_or("missing water route transform")?;
        pose.position = center + V::Y * p.half.y;
        world.set_body_transform(id, pose).map_err(|e| e.to_string())?;
        Ok(id)
    }
}
