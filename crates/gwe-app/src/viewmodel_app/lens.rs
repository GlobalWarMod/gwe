//! Recover the two authored optical surfaces before uploading the opaque HUD mesh.
use super::ViewModelModel;
use glam::Vec3;
use gwe_assets::AssetRoot;
use gwe_assets_xray::ogf::OgfFile;
use std::ops::Range;

#[derive(Clone, Debug)]
pub(super) struct Surface {
    pub vertices: Vec<[f32; 3]>,
    pub indices: Vec<u32>,
    pub uvs: Vec<[f32; 2]>,
    pub texture: String,
}

#[derive(Clone, Debug)]
pub(super) struct Lens {
    pub center: Vec3,
    pub radius: f32,
    pub normal: Vec3,
    pub glass: Surface,
    pub scope: Surface,
    pub housing: Vec<(u32, String)>,
}

impl Surface {
    // All supported oculars are shallow convex discs. Area-weighted normals
    // cancel the curvature without relying on a particular triangulation.
    fn aperture(&self) -> Option<(Vec3, f32, Vec3)> {
        let mut lo = Vec3::splat(f32::INFINITY);
        let mut hi = -lo;
        let mut area = Vec3::ZERO;
        if self.indices.len() % 3 != 0 {
            return None;
        }
        let point = |i: u32| self.vertices.get(i as usize).copied().map(Vec3::from_array);
        for tri in self.indices.chunks_exact(3) {
            let [a, b, c] = [point(tri[0])?, point(tri[1])?, point(tri[2])?];
            lo = lo.min(a).min(b).min(c);
            hi = hi.max(a).max(b).max(c);
            area += (b - a).cross(c - a);
        }
        let normal = area.try_normalize()?;
        let half = (hi - lo) * 0.5;
        let radius = (half.x + half.y) * 0.5;
        let coverage = -area.z / (2.0 * std::f32::consts::PI * radius * radius);
        if normal.z > -0.98
            || !(0.003..=0.05).contains(&radius)
            || (half.x - half.y).abs() > radius * 0.08
            || half.z > radius * 0.25
            || !(0.9..=1.05).contains(&coverage)
        {
            return None;
        }
        Some(((lo + hi) * 0.5, radius, normal))
    }
}

// Use the same progressive-mesh window as the HUD loader. Check both the
// vertices and the exact reflected index sequence before removing anything.
// Earlier parts may already have had laser triangles filtered out.
fn extract(model: &ViewModelModel, part: &OgfFile, base: usize) -> Option<(Surface, Range<usize>)> {
    let mut vertices = Vec::new();
    let mut indices = Vec::new();
    crate::npc::collect_visual(
        part,
        model.mesh.bone_count as usize,
        &mut vertices,
        &mut indices,
        &mut Vec::new(),
        &mut Vec::new(),
    )
    .ok()?;
    let loaded = model.mesh.vertices.get(base..base + vertices.len())?;
    for (old, new) in vertices.iter().zip(loaded) {
        let p = Vec3::from_array(new.position);
        if !p.is_finite()
            || !new.uv.iter().all(|v| v.is_finite())
            || p != super::model::HUD_ASSET_BASIS.transform_point3(Vec3::from_array(old.position))
            || old.uv != new.uv
            || new
                .bones
                .iter()
                .zip(new.weights)
                .any(|(&bone, w)| bone != 0 && w > 0.0)
        {
            return None;
        }
    }
    for tri in indices.chunks_exact_mut(3) {
        tri.swap(1, 2);
    }
    let start = model
        .mesh
        .indices
        .iter()
        .position(|&i| i as usize >= base)?;
    let range = start..start + indices.len();
    if indices.is_empty()
        || start % 3 != 0
        || !model
            .mesh
            .indices
            .get(range.clone())?
            .iter()
            .zip(&indices)
            .all(|(&global, &local)| global as usize == base + local as usize)
    {
        return None;
    }
    let surface = Surface {
        vertices: loaded.iter().map(|v| v.position).collect(),
        uvs: loaded.iter().map(|v| v.uv).collect(),
        indices,
        texture: part.texture.as_ref()?.textures.first()?.clone(),
    };
    Some((surface, range))
}

pub(super) fn detect(root: &str, model: &mut ViewModelModel) -> Option<Lens> {
    let bytes = AssetRoot::open(root).ok()?.read(&model.virtual_path).ok()?;
    let ogf = OgfFile::parse(&bytes).ok()?;
    // Only flat skeleton child lists have an unambiguous vertex offset here.
    if ogf.vertices.is_some() {
        return None;
    }
    let mut glass = None;
    let mut scope = None;
    let mut base = 0usize;
    for child in &ogf.children {
        if !child.children.is_empty() || child.indices.is_none() {
            return None;
        }
        let texture = child.texture.as_ref()?;
        let slot = match texture.shader.as_str() {
            "models_scope_glass" => Some(&mut glass),
            "models_lense_scope" => Some(&mut scope),
            // The original G36 uses a conventional lens material and has no
            // wpn_scope bone. Its smaller models\window element stays intact.
            r"models\model"
                if model.path == "dynamics/weapons/wpn_g36/wpn_g36_hud.ogf"
                    && texture.textures.first()?.as_str()
                        == r"wpn\wpn_addons\scope_pso_1m2-1_lens_diff" =>
            {
                Some(&mut glass)
            }
            _ => None,
        };
        if let Some(slot) = slot {
            if slot.is_some() {
                return None;
            }
            *slot = Some(extract(model, child, base)?);
        }
        base = base.checked_add(child.vertices.as_ref()?.count as usize)?;
    }
    let (scope, scope_range) = scope?;
    let (glass, glass_range) = glass?;
    let (center, radius, normal) = scope.aperture()?;
    let (other, r, axis) = glass.aperture()?;
    let delta = other - center;
    if base != model.mesh.vertices.len()
        || axis.dot(normal) < 0.99
        || delta.truncate().length() > radius * 0.1
        || delta.z.abs() > radius
        || (r - radius).abs() > radius * 0.15
    {
        return None;
    }
    let mut ranges = [glass_range, scope_range];
    ranges.sort_by_key(|r| r.start);
    if ranges[0].end > ranges[1].start
        || ranges[0].len() + ranges[1].len() >= model.mesh.indices.len()
    {
        return None;
    }
    for range in ranges.into_iter().rev() {
        model.mesh.indices.drain(range);
    }
    // collect_visual appends each child as a contiguous index range.
    // Resolve ranges after removing the discs so both child orders work.
    let mut housing = Vec::new();
    let mut end_vertex = 0u32;
    let mut end_index = 0usize;
    for part in &ogf.children {
        end_vertex += part.vertices.as_ref().unwrap().count;
        let n = model.mesh.indices[end_index..].partition_point(|&i| i < end_vertex);
        if n != 0 {
            end_index += n;
            let name = part.texture.as_ref().and_then(|t| t.textures.first());
            housing.push((end_index as u32, name.cloned().unwrap_or_default()));
        }
    }
    Some(Lens {
        housing,
        center,
        radius,
        normal,
        glass,
        scope,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invalid_disc_indices_fall_back_without_panicking() {
        let mut disc = Surface {
            vertices: (0..16)
                .map(|i| {
                    let (y, x) = (i as f32 * std::f32::consts::TAU / 16.0).sin_cos();
                    [x * 0.01, -y * 0.01, 0.0]
                })
                .collect(),
            indices: (1..15).flat_map(|i| [0, i, i + 1]).collect(),
            uvs: vec![[0.0; 2]; 16],
            texture: String::new(),
        };
        assert!(disc.aperture().is_some());
        disc.indices.push(0);
        assert!(disc.aperture().is_none());
        disc.indices.extend([1, 16]);
        assert!(disc.aperture().is_none());
    }

    #[test]
    fn real_lens_materials_preserve_uvs_and_only_remove_the_two_discs() {
        let root = std::env::var("GWE_GAME_ROOT")
            .unwrap_or_else(|_| "D:/Games/GlobalWarRust/gamedata".into());
        if !AssetRoot::open(&root).is_ok_and(|r| r.root_path().join("meshes").is_dir()) {
            return;
        }
        for (path, xyz, radius, glass_tris) in [
            (
                "wpn_addon_world_models/wpn_scope_1p29_world",
                [-22.619, 95.853, -115.805],
                14.525,
                94,
            ),
            (
                "wpn_addon_world_models/wpn_scope_acog_world",
                [0.0155, 31.912, -79.100],
                10.1475,
                94,
            ),
            (
                "wpn_g3sg1/wpn_g3sg1_hud",
                [1.3005, 174.428, -104.2385],
                14.2185,
                94,
            ),
            (
                "wpn_g36/wpn_g36_hud",
                [-0.132, 123.5305, -3.0555],
                10.689,
                180,
            ),
        ] {
            let mut model =
                ViewModelModel::load(&root, &format!("dynamics/weapons/{path}.ogf")).unwrap();
            let before = model.mesh.indices.len();
            let lens = detect(&root, &mut model).expect(path);
            assert_eq!(
                lens.housing.last().unwrap().0 as usize,
                model.mesh.indices.len()
            );
            assert!(lens
                .housing
                .iter()
                .all(|(end, name)| end % 3 == 0 && !name.is_empty()));
            if path.contains("1p29") {
                assert_eq!(lens.housing.len(), 2);
                assert!(lens.housing[1].1.ends_with("eyecap"));
            }
            assert!((lens.center * 1000.0 - Vec3::from_array(xyz)).length() < 0.03);
            assert!((lens.radius * 1000.0 - radius).abs() < 0.03);
            assert!(lens.normal.z < -0.999);
            assert_eq!(lens.scope.indices.len(), 94 * 3);
            assert_eq!(lens.glass.indices.len(), glass_tris * 3);
            assert_eq!(before - model.mesh.indices.len(), (glass_tris + 94) * 3);
            assert_eq!(lens.scope.uvs.len(), 64);
            for (p, uv) in lens.scope.vertices.iter().zip(&lens.scope.uvs) {
                let q = (lens.center - Vec3::from_array(*p)) / (2.0 * lens.radius);
                assert!((q.x + 0.5 - uv[0]).abs() < 0.0025 && (q.y + 0.5 - uv[1]).abs() < 0.0025);
            }
            model.mesh.validate().unwrap();
            let kept = model.mesh.indices.clone();
            assert!(detect(&root, &mut model).is_none());
            assert_eq!(model.mesh.indices, kept);
        }
    }
}
