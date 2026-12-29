use crate::{level::LevelAssets, Renderer, RhiError};
use glam::{Quat, Vec3};
use gwe_render::WORLD_VERTEX_FLOATS as STRIDE;
use std::ops::Range;

/// Opt-in render probe. The spawn mesh moves, its collision stays unchanged.
#[derive(Clone, Debug)]
pub(crate) struct Prop {
    pub(crate) vertices: Range<usize>,
    batches: Range<usize>,
    rest: Vec<f32>,
    frame: Vec<f32>,
    pivot: Vec3,
    door: bool,
}

// Prefer actual doors and physics classes. Factory only has inventory
// boxes with usable spawn meshes, so allow that specific test fallback.
fn priority(section: &str, name: &str, class: Option<&str>) -> Option<u8> {
    if name.contains("door") || section.contains("door") {
        Some(0)
    } else if matches!(class, Some("O_PHYS_S" | "O_DSTR_S"))
        || matches!(section, "physic_object" | "physic_destroyable_object")
    {
        Some(1)
    } else if section == "inventory_box" {
        Some(2)
    } else {
        None
    }
}

impl Prop {
    pub fn prepare(level: &mut LevelAssets, selector: &str) -> Option<Self> {
        let configs = level.registry.as_ref().and_then(|r| r.configs());
        let target = selector.parse::<u32>().ok();
        let (rank, obj) = level
            .spawn
            .as_ref()?
            .objects
            .iter()
            .filter_map(|o| {
                let rank = if selector == "auto" {
                    let class = configs.and_then(|db| db.value(&o.section, "class"));
                    priority(&o.section, &o.name, class)?
                } else if target == Some(o.spawn_id) {
                    0
                } else {
                    return None;
                };
                level
                    .static_visuals
                    .iter()
                    .any(|&(id, _)| id == o.spawn_id)
                    .then_some((rank, o))
            })
            .min_by_key(|&(rank, _)| rank)?;
        if rank == 2 {
            println!("moving-prop: using inventory_box as a visual test fallback");
        }
        let pivot = Vec3::from_array(obj.position);
        let door = obj.name.contains("door") || obj.section.contains("door");
        let mut vertices = usize::MAX..0;
        let mut batches = usize::MAX..0;
        // statics.rs emits contiguous, private vertices per spawn, even
        // when its material parts share batches with other objects.
        for &(id, visual) in &level.static_visuals {
            if id != obj.spawn_id {
                continue;
            }
            let draw = level.visuals.iter().find(|d| d.visual == visual)?;
            batches.start = batches.start.min(draw.batch as usize);
            batches.end = batches.end.max(draw.batch as usize + 1);
            for &i in level
                .mesh
                .indices
                .get(draw.index_start as usize..draw.index_end() as usize)?
            {
                vertices.start = vertices.start.min(i as usize);
                vertices.end = vertices.end.max(i as usize + 1);
            }
            // Conservative swept bounds for the CPU visual culler.
            let bounds = level.bounds.visuals.get_mut(visual as usize)?;
            let r = bounds.radius + Vec3::from_array(bounds.center).distance(pivot) + 1.0;
            bounds.center = pivot.to_array();
            bounds.radius = r;
            bounds.min = (pivot - Vec3::splat(r)).to_array();
            bounds.max = (pivot + Vec3::splat(r)).to_array();
        }
        if vertices.is_empty() {
            return None;
        }
        let rest = level
            .mesh
            .vertices
            .get(vertices.start * STRIDE..vertices.end * STRIDE)?
            .to_vec();
        println!(
            "moving-prop: spawn={} name={} pivot={pivot:?} door={door}",
            obj.spawn_id, obj.name
        );
        Some(Self {
            vertices,
            batches,
            frame: rest.clone(),
            rest,
            pivot,
            door,
        })
    }

    fn pose(&mut self, time: f32) {
        let phase = 0.5 - 0.5 * (time * std::f32::consts::PI).cos();
        let rotation = Quat::from_rotation_y(phase * std::f32::consts::FRAC_PI_2);
        let lift = if self.door {
            Vec3::ZERO
        } else {
            Vec3::Y * phase
        };
        for (src, dst) in self
            .rest
            .chunks_exact(STRIDE)
            .zip(self.frame.chunks_exact_mut(STRIDE))
        {
            let p = self.pivot + rotation * (Vec3::from_slice(src) - self.pivot) + lift;
            dst[..3].copy_from_slice(&p.to_array());
            dst[5..8].copy_from_slice(&(rotation * Vec3::from_slice(&src[5..])).to_array());
        }
    }

    pub fn update(&mut self, renderer: &mut Renderer, time: f32) -> Result<(), RhiError> {
        self.pose(time);
        renderer.update_world_vertices(&self.frame, self.vertices.clone(), self.batches.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn auto_prefers_inherited_physics_classes_to_the_test_fallback() {
        assert_eq!(
            priority("inventory_box", "cache", Some("S_INVBOX")),
            Some(2)
        );
        assert_eq!(priority("box_paper", "box", Some("O_DSTR_S")), Some(1));
        assert_eq!(priority("physic_object", "lab_door", None), Some(0));
        assert_eq!(priority("campfire", "fire", None), None);
    }

    #[test]
    fn swing_rotates_normals_preserves_uv_and_rewinds_without_drift() {
        let rest = vec![2., 0., 0., 0.3, 0.7, 1., 0., 0., 0., 0.];
        let mut p = Prop {
            vertices: 3..4,
            batches: 1..2,
            frame: rest.clone(),
            rest,
            pivot: Vec3::X,
            door: true,
        };
        p.pose(1.);
        assert!(Vec3::from_slice(&p.frame).abs_diff_eq(Vec3::X - Vec3::Z, 1e-5));
        assert!(Vec3::from_slice(&p.frame[5..]).abs_diff_eq(Vec3::NEG_Z, 1e-5));
        assert_eq!(p.frame[3..5], p.rest[3..5]);
        p.door = false;
        p.pose(1.);
        assert_eq!(p.frame[1], 1.);
        p.pose(0.);
        assert_eq!(p.frame, p.rest);
    }
}
