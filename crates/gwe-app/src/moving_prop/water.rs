use super::*;
use gwe_render::snow_tracks::SnowTracks;

impl Props {
    /// Resolve ice support and apply liquid forces before Rapier solves contacts.
    pub(crate) fn load_ice(&self, world: &mut RapierPhysicsWorld, tracks: &SnowTracks, dt: f32) {
        if !world.local_ice_ready() {
            return;
        }
        let motion = tracks.water_motion();
        let load_ice = motion.prop_scale > 0. && tracks.ice_enabled();
        let _zone = gwe_profiler::zone!("phys/water_props");
        for prop in &self.bodies {
            if prop.door {
                continue;
            }
            let Some(id) = prop.body else { continue };
            if !load_ice && motion.buoyancy.is_none() {
                world.set_prop_liquid_passthrough(id, false);
                continue;
            }
            let Some(([x, bottom, z], speed, kg)) = world.liquid_load(id) else {
                continue;
            };
            let Some(y) = tracks.water_height_at(x, z) else {
                world.set_prop_liquid_passthrough(id, false);
                continue;
            };
            let mut closed = tracks.ice_closed(x, z);
            let below_sheet = bottom < y - 0.05 || (speed < -0.1 && bottom < y);
            let reach = (speed.max(0.) + (-world.gravity().y).max(0.) * dt) * dt + 0.012;
            if load_ice && closed && !below_sheet && speed >= -0.1 && bottom - y <= reach {
                closed = tracks
                    .ice_contact_mass([x, y, z], speed.max(0.), dt, kg * motion.prop_scale)
                    .is_some();
            }
            // Existing submerged bodies can leave the sheet without snapping onto it.
            // Intact ice retains its solid support and applies no water forces.
            world.set_prop_liquid_passthrough(id, !closed || below_sheet);
            if let Some(settings) = motion.buoyancy.filter(|_| !closed) {
                world.apply_prop_current(id, y, settings, dt, motion.current);
            }
        }
    }

    /// Reposition an existing, rendered dynamic body for a headless water route.
    /// Keep its real shape, mass and collider, but omit the periodic demo impulse.
    pub(crate) fn water_probe(
        &mut self,
        world: &mut RapierPhysicsWorld,
        center: V,
    ) -> Result<BodyId, String> {
        let p = self
            .bodies
            .iter_mut()
            .find(|p| !p.door)
            .ok_or("water route needs a dynamic prop")?;
        p.interactive = true;
        p.before_tick(world)?;
        let id = p.body.ok_or("water route needs a loaded body")?;
        let mut pose = world
            .body_transform(id)
            .ok_or("missing water route transform")?;
        pose.position = center + V::Y * p.half.y;
        world
            .set_body_transform(id, pose)
            .map_err(|e| e.to_string())?;
        Ok(id)
    }
}
