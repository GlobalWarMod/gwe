//! Sim-driven skinned NPCs: renders the agents of `gwe_headless::sim::WorldSim`
//! with the hero model and the idle/run clips already used by the decorative
//! [`crate::npc::NpcSystem`].
//!
//! Every frame the selected agents (the `max_instances` agents nearest to the
//! camera at first update) are read from the simulation (`character_position`),
//! converted to feet positions, moved/rotated from the per-frame displacement
//! (yaw follows the movement direction, idle <-> run blend follows the speed)
//! and uploaded as skinned instances. The GPU does the skinning.

use std::f32::consts::TAU;
use std::time::Instant;

use glam::{Mat4, Vec3};
use gwe_anim::{sample_skinning_batch, ActorAnim};
use gwe_headless::sim::WorldSim;
use gwe_render::{Renderer, SkinnedInstance, WorldTexture};

use crate::npc::NpcModel;
use crate::player::CAPSULE_CENTER;

/// Agent tints (same palette as the decorative NPC system).
const TINTS: [[f32; 4]; 8] = [
    [1.35, 0.95, 0.75, 1.0],
    [0.70, 1.05, 1.35, 1.0],
    [1.35, 1.20, 0.60, 1.0],
    [0.75, 1.30, 0.80, 1.0],
    [1.30, 0.70, 1.10, 1.0],
    [0.95, 0.85, 1.35, 1.0],
    [1.35, 0.80, 0.55, 1.0],
    [0.80, 1.30, 1.25, 1.0],
];

/// Horizontal speed (m/s) above which an agent counts as moving.
const MOVE_SPEED_MIN: f32 = 0.25;
/// Horizontal speed (m/s) at which the run clip is fully faded in.
const RUN_SPEED_FULL: f32 = 3.0;
/// Exponential smoothing factor of the per-agent speed.
const SPEED_SMOOTH: f32 = 0.35;
/// Turn rate (rad/s) of the agent yaw towards its movement direction.
const TURN_RATE: f32 = 8.0;
/// Run-weight blend rate (1/s).
const RUN_BLEND_RATE: f32 = 10.0;

/// Per-frame CPU timing of the sim-driven NPC renderer.
#[derive(Clone, Copy, Debug, Default)]
pub struct SimNpcFrameStats {
    /// Number of agents rendered this frame.
    pub count: usize,
    /// Time spent animating/skinning the palettes (`gwe-anim` batch).
    pub sample_ms: f64,
    /// Time spent uploading palettes/instance uniforms.
    pub upload_ms: f64,
}

impl SimNpcFrameStats {
    pub fn prep_ms(&self) -> f64 {
        self.sample_ms + self.upload_ms
    }
}

/// One rendered simulation agent.
#[derive(Clone, Copy, Debug)]
struct SimActor {
    /// Agent index in the [`WorldSim`].
    agent: usize,
    /// Animation phase offset (s).
    phase: f32,
    /// Extra phase offset of the run clip (s).
    run_phase: f32,
    tint: [f32; 4],
    /// Facing yaw from the movement direction (model forward is +Z).
    yaw: f32,
    /// Smoothed horizontal speed (m/s).
    speed: f32,
    /// Idle -> run cross-fade weight.
    run: f32,
    /// Previous frame feet position (movement delta source).
    prev: Vec3,
    /// Current feet position (model origin).
    feet: Vec3,
    /// Previous position initialized from the sim.
    primed: bool,
}

impl SimActor {
    fn new(agent: usize) -> Self {
        let fi = agent as f32;
        Self {
            agent,
            phase: 0.37 * fi,
            run_phase: 0.13 * fi,
            tint: TINTS[agent % TINTS.len()],
            yaw: (fi * 2.399_963) % TAU,
            speed: 0.0,
            run: 0.0,
            prev: Vec3::ZERO,
            feet: Vec3::ZERO,
            primed: false,
        }
    }
}

/// Shortest-arc interpolation between two angles.
fn lerp_angle(from: f32, to: f32, t: f32) -> f32 {
    let mut delta = (to - from) % TAU;
    if delta > std::f32::consts::PI {
        delta -= TAU;
    } else if delta < -std::f32::consts::PI {
        delta += TAU;
    }
    from + delta * t.clamp(0.0, 1.0)
}

/// Sim-driven skinned NPC renderer (owns the loaded model + actor states).
pub struct SimNpcView {
    model: NpcModel,
    max_instances: usize,
    actors: Vec<SimActor>,
    palettes: Vec<Vec<Mat4>>,
    elapsed: f32,
    placed: bool,
    updates: u64,
    last_sample_ms: f64,
    sample_ms_sum: f64,
    upload_ms_sum: f64,
}

impl SimNpcView {
    /// Loads the hero model (mesh + skeleton + idle/run clips) once.
    pub fn load(root_path: &str, max_instances: usize) -> Result<Self, String> {
        let model = NpcModel::load(root_path)?;
        Ok(Self {
            model,
            max_instances,
            actors: Vec::new(),
            palettes: Vec::new(),
            elapsed: 0.0,
            placed: false,
            updates: 0,
            last_sample_ms: 0.0,
            sample_ms_sum: 0.0,
            upload_ms_sum: 0.0,
        })
    }

    pub fn report(&self) -> &[String] {
        self.model.report()
    }

    pub fn idle_clip_name(&self) -> &str {
        &self.model.idle_name
    }

    pub fn run_clip_name(&self) -> &str {
        &self.model.run_name
    }
    pub fn avg_sample_ms(&self) -> f64 {
        if self.updates == 0 {
            0.0
        } else {
            self.sample_ms_sum / self.updates as f64
        }
    }

    pub fn avg_upload_ms(&self) -> f64 {
        if self.updates == 0 {
            0.0
        } else {
            self.upload_ms_sum / self.updates as f64
        }
    }

    pub fn avg_prep_ms(&self) -> f64 {
        self.avg_sample_ms() + self.avg_upload_ms()
    }

    /// Uploads the skinned mesh + texture (the same hero mesh the decorative
    /// system uses). Call once after the renderer is created.
    pub fn attach(
        &mut self,
        renderer: &mut Renderer,
        level_texture: Option<&WorldTexture>,
        report: &mut Vec<String>,
    ) -> Result<(), String> {
        let _z = gwe_profiler::zone!("sim/npc_attach");
        let (note, texture) = self.model.resolve_texture(level_texture);
        report.push(format!("sim npc texture: {note}"));
        let stats = renderer
            .set_skinned_mesh(&self.model.mesh, &texture)
            .map_err(|e| format!("set_skinned_mesh: {e}"))?;
        report.push(format!(
            "sim npc mesh uploaded: {} vertices ({} bones), {} indices ({} triangles), texture {}x{}",
            stats.vertices,
            stats.bones,
            stats.indices,
            stats.triangles,
            stats.texture_width,
            stats.texture_height
        ));
        self.placed = true;
        Ok(())
    }

    /// Picks the `max_instances` agents nearest to `camera` (capsule-center
    /// distance) and initializes their actor state from the simulation.
    fn select_agents(&mut self, sim: &WorldSim, camera: Vec3) {
        let _z = gwe_profiler::zone!("sim/npc_select");
        let n = sim.agent_count();
        let mut ranked: Vec<(f32, usize)> = Vec::with_capacity(n);
        for i in 0..n {
            let Some(pos) = sim.character_position(i) else {
                continue;
            };
            if !(pos.x.is_finite() && pos.y.is_finite() && pos.z.is_finite()) {
                continue;
            }
            let d = (pos.x - camera.x).powi(2) + (pos.y - camera.y).powi(2) + (pos.z - camera.z).powi(2);
            ranked.push((d, i));
        }
        ranked.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal).then(a.1.cmp(&b.1)));
        self.actors = ranked
            .into_iter()
            .take(self.max_instances)
            .map(|(_, i)| SimActor::new(i))
            .collect();
        let bones = self.model.skeleton.bone_count();
        self.palettes = vec![vec![Mat4::IDENTITY; bones]; self.actors.len()];
    }

    /// Reads the selected agents from the simulation, updates yaw/speed/run
    /// weights, samples the skinning palettes and uploads the instances.
    pub fn update(
        &mut self,
        dt: f32,
        sim: &WorldSim,
        camera: Vec3,
        renderer: &mut Renderer,
    ) -> Result<SimNpcFrameStats, String> {
        let _z = gwe_profiler::zone!("sim/npc_update");
        if !self.placed {
            return Ok(SimNpcFrameStats::default());
        }
        if self.actors.is_empty() {
            self.select_agents(sim, camera);
            if self.actors.is_empty() {
                return Ok(SimNpcFrameStats::default());
            }
        }
        let dt = if dt.is_finite() { dt.max(0.0) } else { 0.0 };
        self.elapsed += dt;

        // --- state from the simulation positions ----------------------------
        let t_sample = Instant::now();
        for actor in &mut self.actors {
            let Some(pos) = sim.character_position(actor.agent) else {
                continue;
            };
            if !(pos.x.is_finite() && pos.y.is_finite() && pos.z.is_finite()) {
                continue;
            }
            let feet = Vec3::new(pos.x, pos.y - CAPSULE_CENTER, pos.z);
            if !actor.primed {
                actor.prev = feet;
                actor.feet = feet;
                actor.primed = true;
                continue;
            }
            if dt > 1e-4 {
                let d = feet - actor.prev;
                let hs = ((d.x * d.x + d.z * d.z).sqrt()) / dt;
                if hs.is_finite() {
                    actor.speed += (hs - actor.speed) * SPEED_SMOOTH;
                }
                if hs > MOVE_SPEED_MIN {
                    // Model forward is +Z: rotate yaw so +Z points along the movement.
                    let target = d.x.atan2(d.z);
                    actor.yaw = lerp_angle(actor.yaw, target, dt * TURN_RATE);
                }
                let target_run = ((actor.speed - MOVE_SPEED_MIN) / (RUN_SPEED_FULL - MOVE_SPEED_MIN))
                    .clamp(0.0, 1.0);
                actor.run += (target_run - actor.run) * (dt * RUN_BLEND_RATE).min(1.0);
            }
            actor.prev = actor.feet;
            actor.feet = feet;
        }

        // --- skinning batch -------------------------------------------------
        let bone_count = self.model.skeleton.bone_count();
        if self.palettes.len() != self.actors.len()
            || self.palettes.iter().any(|p| p.len() != bone_count)
        {
            self.palettes = vec![vec![Mat4::IDENTITY; bone_count]; self.actors.len()];
        }
        let time = self.elapsed;
        let mut anims: Vec<ActorAnim<'_>> = Vec::with_capacity(self.actors.len());
        for a in &self.actors {
            let local = time + a.phase;
            anims.push(ActorAnim {
                skeleton: &self.model.skeleton,
                clip: &self.model.idle,
                time: local,
                fade_clip: Some(&self.model.run),
                fade_time: local + a.run_phase,
                fade: a.run.clamp(0.0, 1.0),
            });
        }
        {
            let _zs = gwe_profiler::zone!("sim/npc_sample_batch");
            sample_skinning_batch(&anims, &mut self.palettes);
        }
        self.last_sample_ms = t_sample.elapsed().as_secs_f64() * 1000.0;

        // --- upload instances ----------------------------------------------
        let t_upload = Instant::now();
        let models: Vec<Mat4> = self
            .actors
            .iter()
            .map(|a| Mat4::from_translation(a.feet) * Mat4::from_rotation_y(a.yaw))
            .collect();
        let instances: Vec<SkinnedInstance<'_>> = self
            .actors
            .iter()
            .zip(models.iter())
            .zip(self.palettes.iter())
            .map(|((a, model), skin)| SkinnedInstance {
                model: *model,
                tint: a.tint,
                skin: skin.as_slice(),
            })
            .collect();
        renderer
            .set_skinned_instances(&instances)
            .map_err(|e| format!("set_skinned_instances: {e}"))?;
        let upload_ms = t_upload.elapsed().as_secs_f64() * 1000.0;
        self.updates += 1;
        self.sample_ms_sum += self.last_sample_ms;
        self.upload_ms_sum += upload_ms;
        Ok(SimNpcFrameStats {
            count: self.actors.len(),
            sample_ms: self.last_sample_ms,
            upload_ms,
        })
    }

    /// Counts rendered actors inside a cone around `forward` from `eye`
    /// (`(in_cone, total)`); used to check that the sim NPCs are in the
    /// Primary frustum at the current camera pose (no occlusion test).
    pub fn visible_count(&self, eye: Vec3, forward: Vec3, cos_half_fov: f32) -> (usize, usize) {
        let fwd = match forward.try_normalize() {
            Some(f) => f,
            None => return (0, self.actors.len()),
        };
        let in_cone = self
            .actors
            .iter()
            .filter(|a| {
                // Chest height above the feet.
                let p = a.feet + Vec3::Y * 1.1;
                let d = p - eye;
                let dist_sq = d.length_squared();
                dist_sq > 0.01 && d.dot(fwd) > 0.0 && d.dot(fwd) / dist_sq.sqrt() >= cos_half_fov
            })
            .count();
        (in_cone, self.actors.len())
    }

    /// Summary lines for the run report.
    pub fn report_lines(&self) -> Vec<String> {
        let moving = self.actors.iter().filter(|a| a.run > 0.5).count();
        vec![format!(
            "sim npcs: rendered {} of up to {} | idle '{}' + run '{}' (cross-faded, yaw from movement) | {} moving (run>0.5) | avg CPU prep {:.3} ms/frame (sample {:.3} ms, palette upload {:.3} ms over {} frames)",
            self.actors.len(),
            self.max_instances,
            self.idle_clip_name(),
            self.run_clip_name(),
            moving,
            self.avg_prep_ms(),
            self.avg_sample_ms(),
            self.avg_upload_ms(),
            self.updates
        )]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lerp_angle_takes_the_short_way() {
        // From 170 deg to -170 deg: +20 deg across the seam, not -340.
        let from = 170.0_f32.to_radians();
        let to = -170.0_f32.to_radians();
        let mid = lerp_angle(from, to, 0.5);
        let expect = 180.0_f32.to_radians();
        let diff = (mid - expect).abs();
        assert!(diff < 1e-4 || (diff - TAU).abs() < 1e-4, "mid {mid}");
        // Regular interpolation.
        let a = lerp_angle(0.0, 1.0, 0.5);
        assert!((a - 0.5).abs() < 1e-6);
        // Clamped factor.
        assert!((lerp_angle(0.0, 1.0, 2.0) - 1.0).abs() < 1e-6);
        assert!((lerp_angle(0.0, 1.0, -1.0) - 0.0).abs() < 1e-6);
    }

    #[test]
    fn actor_direction_matches_model_forward() {
        // Model forward is +Z: for a movement along +X the yaw must turn +Z to +X.
        let yaw = lerp_angle(0.0, 1.0_f32.atan2(0.0), 1.0);
        let fwd = Mat4::from_rotation_y(yaw).transform_vector3(Vec3::Z);
        assert!(fwd.x > 0.99 && fwd.z.abs() < 0.01, "forward {fwd:?}");
    }
}
