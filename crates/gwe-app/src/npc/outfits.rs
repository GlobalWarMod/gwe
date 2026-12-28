//! Optional bodies and rigid gear, authored in the rig's bind space.
//! A mask selects mesh ranges without allocating a second animation palette.
use super::{collect_visual, load_ogf_texture, NpcModel};
use glam::Vec3;
use gwe_anim::Skeleton;
use gwe_assets::AssetRoot;
use gwe_assets_xray::ogf::OgfFile;
use gwe_render::{Renderer, SkinnedMaterial, SkinnedMesh, WorldTexture};

struct Part {
    path: String,
    mesh: SkinnedMesh,
    texture: WorldTexture,
    gear: bool,
}

#[derive(Default)]
pub(crate) struct Outfits {
    parts: Vec<Part>,
    bodies: Vec<u64>,
    equipment: u64,
    pub(crate) selection: Vec<(u64, u64)>,
}

impl Outfits {
    pub(crate) fn attach(
        &mut self,
        r: &mut Renderer,
        report: &mut Vec<String>,
        cancel: &crate::startup::Cancel,
    ) -> Result<(), String> {
        self.bodies.clear();
        self.bodies.push(1);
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
        for (gear, spec) in requests {
            cancel.check()?;
            if self.outfits.parts.len() == 63 {
                self.report
                    .push("crowd: at most 63 additional parts".into());
                break;
            }
            match part(&root, &self.skeleton, gear, spec, cfg.crowd.vertex_limit) {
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
        bone_count: rig.bone_count() as u32,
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
        let bind = rig.bind_global(b);
        for v in &mut mesh.vertices {
            v.position = bind
                .transform_point3(Vec3::from_array(v.position))
                .to_array();
            v.normal = bind
                .transform_vector3(Vec3::from_array(v.normal))
                .to_array();
            v.bones = [b as u16, 0, 0, 0];
            v.weights = [1., 0., 0., 0.];
        }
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

#[cfg(test)]
mod tests {
    use super::*;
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
