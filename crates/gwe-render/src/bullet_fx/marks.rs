//! Surface-aligned bullet marks share the depth-sampling alpha pass.
use super::{
    billboard_axes, push_billboard, seed_roll, BulletFx, ImpactFx,
    BULLET_FX_VERTEX_FLOATS,
};
use glam::Vec3;

pub(crate) const MARK_MAX: usize = 96;
const LIFE: f32 = 45.0;
const RANGE: f32 = 40.0;
const FADE_DISTANCE: f32 = 4.0;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MarkMaterial {
    Masonry,
    Metal,
    Wood,
    Glass,
    Soil,
}

#[derive(Clone, Debug)]
pub(super) struct Mark {
    pos: [f32; 3],
    normal: [f32; 3],
    axes: ([f32; 3], [f32; 3]),
    glass: bool,
    radius: f32,
    tint: [f32; 3],
    rim: f32,
    age: f32,
}

impl BulletFx {
    pub(super) fn add_mark(&mut self, hit: ImpactFx, material: MarkMaterial, cap: usize) {
        use MarkMaterial::*;
        let (radius, tint, rim) = match material {
            Masonry => (0.047, [0.35, 0.32, 0.27], 0.64),
            Metal => (0.028, [0.56, 0.56, 0.53], 0.85),
            Wood => (0.041, [0.37, 0.19, 0.07], 0.75),
            // Low bits already control roll. Glass uses the rim channel for shape.
            Glass => {
                let size = ((hit.seed >> 16) & 255) as f32 / 255.0;
                let shape = (hit.seed >> 24) as f32 / 255.0;
                (0.045 + 0.020 * size, [0.66, 0.79, 0.85], shape)
            }
            Soil => (0.063, [0.065, 0.038, 0.018], 0.51),
        };
        let mut axes = billboard_axes([0.0; 3], hit.normal, seed_roll(hit.seed));
        if material == Wood {
            axes.0 = axes.0.map(|x| x * 0.58);
        }
        // A full pool can evict the oldest mark without shifting every survivor.
        self.trim_marks(cap - 1);
        self.marks.push_back(Mark {
            pos: hit.pos,
            normal: hit.normal,
            axes,
            glass: material == Glass,
            radius,
            tint,
            rim,
            age: hit.age,
        });
    }

    pub(super) fn trim_marks(&mut self, cap: usize) {
        while self.marks.len() > cap {
            self.marks.pop_front();
        }
    }

    pub(super) fn advance_marks(&mut self, dt: f32) {
        self.marks.retain_mut(|m| {
            m.age += dt;
            m.age < LIFE
        });
    }

    /// Keep the additive prefix intact and draw dust and smoke over the marks.
    pub(crate) fn insert_marks(&self, out: &mut Vec<f32>, eye: [f32; 3], clouds: u32) -> u32 {
        const STRIDE: usize = 4 * BULLET_FX_VERTEX_FLOATS;
        let start = out.len();
        for m in &self.marks {
            let delta = Vec3::from_array(eye) - Vec3::from_array(m.pos);
            let distance_sq = delta.length_squared();
            if (!m.glass && delta.dot(Vec3::from_array(m.normal)) <= 0.0)
                || distance_sq >= RANGE * RANGE
            {
                continue;
            }
            let [r, g, b] = m.tint;
            let age_fade = ((LIFE - m.age) / 5.0).clamp(0.0, 1.0);
            let fade = age_fade * ((RANGE - distance_sq.sqrt()) / FADE_DISTANCE).min(1.0);
            let kind = if m.glass { 6.0 } else { 5.0 };
            push_billboard(out, m.pos, m.axes, m.radius, [r, g, b, fade], [kind, m.rim]);
        }
        let added = out.len() - start;
        if added != 0 && clouds != 0 {
            out[start - clouds as usize * STRIDE..].rotate_right(added);
        }
        (added / STRIDE) as u32
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn receiver_slope_rejects_corner_and_step_inside_depth_band() {
        let shader = std::fs::read_to_string(crate::shader_files::canonical_shader_dir().join("bullet_fx.wgsl")).unwrap();
        assert!(shader.contains("let residual = z - in.clip.z;"));
        assert!(shader.contains("any(slope > tolerance)"));
        // At 2 m with a 10 cm near plane, each pixel spans 2 mm.
        let rate = 0.1_f32 / 4.0;
        let accepts = |scene_delta: f32, plane_delta: f32| {
            (scene_delta - plane_delta).abs() * rate <= 0.35 * 0.002 * rate + 2.4e-7
        };
        assert!(accepts(0.0015, 0.0015));
        assert!(!accepts(-0.0015, 0.0015));
        assert!(!accepts(0.005, 0.0));
    }

    fn hit() -> ImpactFx {
        ImpactFx {
            mark: Some(MarkMaterial::Wood),
            normal: [0.0, 0.0, 1.0],
            ..ImpactFx::default()
        }
    }

    #[test]
    fn marks_stay_on_plane_between_additive_and_clouds() {
        let mut fx = BulletFx::new();
        assert!(fx.push_impact(hit()));
        fx.advance(1.0);
        assert!(fx.impacts().is_empty() && !fx.is_empty());
        let stride = BULLET_FX_VERTEX_FLOATS * 4;
        let mut verts = vec![7.0; 2 * stride];
        assert_eq!(fx.insert_marks(&mut verts, [0.0, 0.0, -1.0], 1), 0);
        assert_eq!(fx.insert_marks(&mut verts, [0.0, 0.0, 1.0], 1), 1);
        assert_eq!(verts[0], 7.0);
        assert_eq!(verts[2 * stride], 7.0);
        let mut other = Vec::new();
        fx.insert_marks(&mut other, [1.0; 3], 0);
        assert_eq!(&verts[stride..2 * stride], other.as_slice());
        for v in other.chunks_exact(BULLET_FX_VERTEX_FLOATS) {
            assert_eq!((v[2], v[9]), (0.0, 5.0));
        }
        fx.advance(LIFE);
        assert!(fx.is_empty());
    }

    #[test]
    fn glass_size_and_shape_vary_independently_of_roll() {
        let sample = |seed| {
            let mut fx = BulletFx::new();
            fx.add_mark(ImpactFx { seed, ..hit() }, MarkMaterial::Glass, MARK_MAX);
            let mut verts = Vec::new();
            assert_eq!(fx.insert_marks(&mut verts, [0.0, 0.0, 1.0], 0), 1);
            (fx.marks[0].radius, verts[10])
        };
        let base = sample(0);
        assert_eq!(base, sample(0));
        assert_eq!(base, sample(0xffff));
        let large = sample(0x00ff_0000);
        assert!(large.0 > base.0);
        assert_eq!(large.1, base.1);
        assert_eq!(sample(0xff00_0000), (base.0, 1.0));
        assert_eq!(base.1, 0.0);
    }

    #[test]
    fn glass_uses_two_sided_contact_plane_and_keeps_distance_limit() {
        let mut fx = BulletFx::new();
        assert!(fx.push_impact(ImpactFx {
            mark: Some(MarkMaterial::Glass),
            ..hit()
        }));
        fx.advance(1.0);
        let mut verts = Vec::new();
        for z in [-2.0, 2.0] {
            assert_eq!(fx.insert_marks(&mut verts, [0.0, 0.0, z], 0), 1);
        }
        assert_eq!(fx.insert_marks(&mut verts, [0.0, 0.0, -41.0], 0), 0);
        for v in verts.chunks_exact(BULLET_FX_VERTEX_FLOATS) {
            assert_eq!((v[2], v[9]), (0.0, 6.0));
        }
    }

    #[test]
    fn range_fade_combines_with_age_on_both_sides_of_glass_and_front_of_wood() {
        for (material, side) in [
            (MarkMaterial::Glass, -1.0),
            (MarkMaterial::Glass, 1.0),
            (MarkMaterial::Wood, 1.0),
        ] {
            let mut fx = BulletFx::new();
            fx.add_mark(hit(), material, MARK_MAX);
            fx.advance_marks(LIFE - 2.5);
            let mut verts = Vec::new();
            for (distance, alpha) in [(36.0, 0.5), (38.0, 0.25), (39.5, 0.0625)] {
                verts.clear();
                assert_eq!(fx.insert_marks(&mut verts, [0.0, 0.0, side * distance], 0), 1);
                for v in verts.chunks_exact(BULLET_FX_VERTEX_FLOATS) {
                    assert_eq!(v[8], alpha);
                }
            }
            assert_eq!(fx.insert_marks(&mut verts, [0.0, 0.0, side * 40.0], 0), 0);
        }
    }

    #[test]
    fn sustained_fire_preserves_mark_order_and_capacity_after_shrinking() {
        let mut fx = BulletFx::new();
        let capacity = fx.marks.capacity();
        let count = MARK_MAX * 3 + 2;
        for i in 0..count {
            let mut impact = hit();
            impact.pos[0] = i as f32;
            fx.add_mark(impact, MarkMaterial::Metal, MARK_MAX);
        }
        let mut settings = fx.settings();
        settings.max_impacts = 4;
        fx.set_settings(settings);
        fx.advance_marks(0.1);
        assert_eq!(fx.marks.capacity(), capacity);
        assert_eq!(fx.marks.len(), 4);
        for (i, mark) in fx.marks.iter().enumerate() {
            assert_eq!(mark.pos[0], (count - 4 + i) as f32);
        }
    }

    #[test]
    fn marks_evict_oldest_and_clear_with_world() {
        let mut fx = BulletFx::new();
        for i in 0..=MARK_MAX {
            assert!(fx.push_impact(ImpactFx {
                pos: [i as f32; 3],
                ..hit()
            }));
        }
        assert_eq!(fx.marks.len(), MARK_MAX);
        assert_eq!(fx.marks[0].pos, [1.0; 3]);
        fx.clear();
        assert!(fx.is_empty());
    }
}
