//! Optional bodies and rigid gear, authored in the rig's bind space.
//! A mask selects mesh ranges without allocating a second animation palette.
use super::{collect_visual, load_ogf_texture, NpcModel};
use glam::{Mat4, Vec3};
use gwe_anim::Skeleton;
use gwe_assets::AssetRoot;
use gwe_assets_xray::ogf::OgfFile;
use gwe_render::{Renderer, SkinnedMaterial, SkinnedMesh, WorldTexture};

pub(crate) struct Part {
    pub(crate) path: String,
    pub(crate) mesh: SkinnedMesh,
    pub(crate) texture: WorldTexture,
    gear: bool,
}

#[derive(Default)]
pub(crate) struct Outfits {
    parts: Vec<Part>,
    pub(crate) face: Option<(SkinnedMesh, Part)>,
    bodies: Vec<u64>,
    equipment: u64,
    pub(crate) selection: Vec<(u64, u64)>,
}

impl Outfits {
    pub(crate) fn set_palette_size(&mut self, bones: u32) -> usize {
        for part in &mut self.parts {
            part.mesh.bone_count = bones;
        }
        if let Some((body, face)) = &mut self.face {
            body.bone_count = bones;
            face.mesh.bone_count = bones;
        }
        self.parts.len() + 1
    }

    pub(crate) fn attach(
        &mut self,
        r: &mut Renderer,
        report: &mut Vec<String>,
        cancel: &crate::startup::Cancel,
        primary_mask: u64,
    ) -> Result<(), String> {
        self.bodies.clear();
        self.bodies.push(primary_mask);
        self.equipment = 0;
        for (i, p) in self.parts.iter().enumerate() {
            cancel.check()?;
            let bit = 2u64 << i;
            match r.add_skinned_part(bit, &p.mesh, &p.texture, SkinnedMaterial::opaque()) {
                Ok(()) => {
                    if p.gear {
                        self.equipment |= bit;
                    } else {
                        self.bodies.push(bit);
                    }
                    report.push(format!(
                        "crowd part {}: {} exported vertices, {} triangles",
                        p.path,
                        p.mesh.vertices.len(),
                        p.mesh.indices.len() / 3
                    ));
                }
                Err(e) => report.push(format!("crowd part {} skipped: {e}", p.path)),
            }
        }
        cancel.check()
    }

    pub(crate) fn select(&mut self, ids: impl Iterator<Item = u64>) {
        self.selection.clear();
        let bodies = &self.bodies;
        let gear = self.equipment;
        self.selection.extend(ids.map(|id| {
            let body = if bodies.is_empty() {
                1
            } else {
                bodies[(id as usize) % bodies.len()]
            };
            (id, body | gear)
        }));
    }
}

impl NpcModel {
    /// Keep a distinct masked face on the standard two-part actor. Some
    /// assets name a texture family with a trailing X. Prefer the literal
    /// texture when present, then its first numbered variant.
    pub(crate) fn prepare_face(&mut self, root_path: &str) -> Option<()> {
        if self.outfits.parts.len() >= 63 {
            return None;
        }
        let root = AssetRoot::open(root_path).ok()?;
        let ogf = OgfFile::parse(&root.read(super::HERO_OGF).ok()?).ok()?;
        let [body, face] = ogf.children.as_slice() else { return None };
        let build = |node: &OgfFile| {
            let mut mesh = SkinnedMesh { bone_count: self.mesh.bone_count, ..Default::default() };
            let mut paths = Vec::new();
            collect_visual(node, mesh.bone_count as usize, &mut mesh.vertices, &mut mesh.indices,
                &mut paths, &mut Vec::new()).ok()?;
            mesh.validate().ok()?;
            Some((mesh, paths))
        };
        let (body, _) = build(body)?;
        let (mesh, mut paths) = build(face)?;
        if body.vertices.len() + mesh.vertices.len() != self.mesh.vertices.len()
            || body.indices.len() + mesh.indices.len() != self.mesh.indices.len()
        {
            return None;
        }
        if let Some(prefix) = paths.first()?.strip_suffix('x') {
            paths.push(format!("{prefix}1"));
        }
        let (path, texture) = load_ogf_texture(&root, &paths, &mut self.report)?;
        self.outfits.face = Some((body, Part { path, mesh, texture, gear: false }));
        Some(())
    }


    pub(crate) fn load_outfits(
        &mut self,
        cfg: &crate::Config,
        cancel: &crate::startup::Cancel,
    ) -> Result<(), String> {
        if cfg.npc_models.is_empty() && cfg.npc_gear.is_empty() {
            return Ok(());
        }
        let root = match AssetRoot::open(&cfg.root) {
            Ok(r) => r,
            Err(e) => {
                self.report.push(format!("crowd outfits: {e}"));
                return Ok(());
            }
        };
        let requests = cfg
            .npc_models
            .iter()
            .map(|s| (false, s))
            .chain(cfg.npc_gear.iter().map(|s| (true, s)));
        let bone_count = self.mesh.bone_count;
        let max_parts = if bone_count as usize > self.skeleton.bone_count() { 62 } else { 63 };
        for (gear, spec) in requests {
            cancel.check()?;
            if self.outfits.parts.len() == max_parts {
                self.report
                    .push(format!("crowd: at most {max_parts} additional parts"));
                break;
            }
            match part(&root, &self.skeleton, bone_count, gear, spec, cfg.crowd.vertex_limit) {
                Ok(p) => self.outfits.parts.push(p),
                Err(e) => self
                    .report
                    .push(format!("crowd part '{spec}' skipped: {e}")),
            }
        }
        cancel.check()
    }
}

fn part(
    root: &AssetRoot,
    rig: &Skeleton,
    bone_count: u32,
    gear: bool,
    spec: &str,
    limit: u32,
) -> Result<Part, String> {
    let (joint, path) = if gear {
        let (joint, path) = spec
            .split_once('=')
            .ok_or("expected joint=meshes/path.ogf")?;
        (
            Some(rig.find_bone(joint).ok_or("unknown attachment bone")?),
            path,
        )
    } else {
        (None, spec)
    };
    if !path.starts_with("meshes/")
        || !path.ends_with(".ogf")
        || path.contains([':', char::from(92)])
        || path.split('/').any(|p| matches!(p, "" | "." | ".."))
    {
        return Err("expected a relative meshes/*.ogf path".into());
    }
    let bytes = root.read(path).map_err(|e| e.to_string())?;
    let ogf = OgfFile::parse(&bytes).map_err(|e| e.to_string())?;
    let mut mesh = SkinnedMesh {
        bone_count,
        ..Default::default()
    };
    let mut textures = Vec::new();
    let mut notes = Vec::new();
    let source = if gear {
        None
    } else {
        Some(Skeleton::from_ogf(&ogf).map_err(|e| e.to_string())?)
    };
    let count = source
        .as_ref()
        .map_or(ogf.bones.len().max(1), Skeleton::bone_count);
    collect_visual(
        &ogf,
        count,
        &mut mesh.vertices,
        &mut mesh.indices,
        &mut textures,
        &mut notes,
    )?;
    if limit != 0 && mesh.vertices.len() > limit as usize {
        return Err("exported vertex budget exceeded".into());
    }
    if let Some(b) = joint {
        // Gear vertices are relative to the socket, not to the world origin.
        // skin[b] = current_global[b] * inverse_bind[b].
        bind_gear(&mut mesh, b, rig.bind_global(b));
    } else if let Some(src) = source {
        // Convert once from each source bone's local bind frame. This is
        // linear blend skinning at the target bind pose. Subsequent frames
        // share the target rig's palette, including for different bone orders.
        let mapping: Vec<_> = (0..count)
            .map(|i| {
                let b = rig.find_bone(src.bone_name(i))?;
                Some((b as u16, rig.bind_global(b) * src.inv_bind(i)))
            })
            .collect();
        for v in &mut mesh.vertices {
            let mut p = Vec3::ZERO;
            let mut n = Vec3::ZERO;
            let sum = v.weights.iter().sum::<f32>();
            if sum <= 1e-6 {
                v.weights = [1., 0., 0., 0.];
            }
            for (bone, w) in v.bones.iter_mut().zip(v.weights) {
                if w == 0. {
                    *bone = 0;
                    continue;
                }
                let (index, bind) =
                    mapping
                        .get(*bone as usize)
                        .copied()
                        .flatten()
                        .ok_or_else(|| {
                            format!(
                                "incompatible skeleton: missing {}",
                                src.bone_name(*bone as usize)
                            )
                        })?;
                let weight = if sum > 1e-6 { w / sum } else { w };
                p += bind.transform_point3(Vec3::from_array(v.position)) * weight;
                n += bind.transform_vector3(Vec3::from_array(v.normal)) * weight;
                *bone = index;
            }
            v.position = p.to_array();
            v.normal = n.normalize_or_zero().to_array();
        }
    }
    mesh.validate()?;
    let (_, texture) =
        load_ogf_texture(root, &textures, &mut notes).ok_or("no compatible diffuse texture")?;
    Ok(Part {
        path: path.to_owned(),
        mesh,
        texture,
        gear,
    })
}

pub(super) fn bind_gear(mesh: &mut SkinnedMesh, bone: usize, bind: Mat4) {
    for v in &mut mesh.vertices {
        v.position = bind.transform_point3(Vec3::from_array(v.position)).to_array();
        v.normal = bind.transform_vector3(Vec3::from_array(v.normal)).to_array();
        v.bones = [bone as u16, 0, 0, 0];
        v.weights = [1., 0., 0., 0.];
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    #[ignore = "requires installed NPC skeleton and face textures"]
    fn real_npc_face_has_its_own_geometry_and_albedo() {
        let root = std::env::var("GWE_TEST_ROOT").unwrap();
        let mut model = NpcModel::load(&root).unwrap();
        model.prepare_face(&root).unwrap();
        let (body, face) = model.outfits.face.as_ref().unwrap();
        assert_eq!(body.vertices.len() + face.mesh.vertices.len(), model.mesh.vertices.len());
        assert_eq!(body.indices.len() + face.mesh.indices.len(), model.mesh.indices.len());
        assert_ne!(face.path, model.self_texture.unwrap().0);
    }
    #[test]
    fn outfits_follow_actor_identity_across_selection_changes() {
        let mut o = Outfits {
            bodies: vec![1, 2],
            equipment: 4,
            ..Default::default()
        };
        o.select([8, 5].into_iter());
        assert_eq!(o.selection, [(8, 5), (5, 6)]);
        o.select([5].into_iter());
        assert_eq!(o.selection, [(5, 6)]);
        o.select(std::iter::empty());
        assert!(o.selection.is_empty());
    }
}
