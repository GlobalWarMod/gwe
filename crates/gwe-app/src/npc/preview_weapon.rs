use super::{collect_visual, load_ogf_texture};
use glam::{Mat4, Vec3};
use gwe_anim::Skeleton;
use gwe_assets::{AssetRoot, LtxDocument};
use gwe_assets_xray::ogf::OgfFile;
use gwe_render::{SkinnedMesh, WorldTexture};

pub(super) const MASK: u64 = 1 << 63;
const CONFIG: &str = "configs/weapons/AR/w_m16a2.ltx";
const SECTION: &str = "wpn_m16a2";
const BODY_TEXTURE: &str = "wpn\\w_stcop\\wpn_m16a2";

pub(super) struct PreviewWeapon {
    pub mesh: SkinnedMesh,
    pub texture: WorldTexture,
    pub path: String,
    pub(crate) grip: Grip,
}

#[derive(Clone, Copy)]
pub(crate) struct Grip {
    joints: [usize; 3],
    pub(crate) offset: Mat4,
}

impl Grip {
    fn new(
        root: &AssetRoot,
        skeleton: &Skeleton,
        position: [f32; 3],
        orientation: [f32; 3],
    ) -> Result<Self, String> {
        let stalker = LtxDocument::load(root, "configs/creatures/m_stalker.ltx")
            .map_err(|e| e.to_string())?;
        let bone = |key| -> Result<usize, String> {
            stalker
                .get("stalker", key)
                .and_then(|name| skeleton.find_bone(name))
                .ok_or_else(|| format!("missing stalker {key} in the preview skeleton"))
        };
        let joints = [
            bone("weapon_bone0")?,
            bone("weapon_bone1")?,
            bone("weapon_bone2")?,
        ];
        let [h, p, b] = orientation.map(f32::to_radians);
        let offset = crate::statics::hpb_matrix(position, [p, h, b]);
        Ok(Self { joints, offset })
    }

    pub(crate) fn transform(self, skeleton: &Skeleton, palette: &[Mat4], reload: bool) -> Mat4 {
        let joint = |index| palette[index] * skeleton.bind_global(index);
        let [right, left, reload_left] = self.joints;
        let support = if reload { reload_left } else { left };
        grip_transform(joint(right), joint(support)) * self.offset
    }
}

impl PreviewWeapon {
    pub fn load(root: &AssetRoot, skeleton: &Skeleton) -> Result<Self, String> {
        let config = LtxDocument::load(root, CONFIG).map_err(|e| e.to_string())?;
        let path = config
            .get(SECTION, "visual")
            .and_then(crate::statics::visual_virtual_path)
            .ok_or("missing M16A2 world visual")?;
        let read = |key| config.get(SECTION, key);
        let grip = Grip::new(
            root,
            skeleton,
            vector(SECTION, "position", read("position"))?,
            vector(SECTION, "orientation", read("orientation"))?,
        )?;

        let bytes = root.read(&path).map_err(|e| e.to_string())?;
        let ogf = OgfFile::parse(&bytes).map_err(|e| e.to_string())?;
        let count = skeleton.bone_count();
        let mut mesh = SkinnedMesh {
            bone_count: (count + 1) as u32,
            ..Default::default()
        };
        let mut textures = Vec::new();
        let mut notes = Vec::new();
        // This world OGF contains the detached silencer as a separate surface.
        for child in ogf.children.iter().filter(|node| {
            node.texture.as_ref().is_some_and(|texture| {
                texture
                    .textures
                    .iter()
                    .any(|name| name.eq_ignore_ascii_case(BODY_TEXTURE))
            })
        }) {
            collect_visual(
                child,
                ogf.bones.len().max(1),
                &mut mesh.vertices,
                &mut mesh.indices,
                &mut textures,
                &mut notes,
            )?;
        }
        // The extra palette matrix transforms rigid weapon-local vertices directly.
        super::outfits::bind_gear(&mut mesh, count, Mat4::IDENTITY);
        mesh.validate()?;
        let (_, texture) = load_ogf_texture(root, &textures, &mut notes)
            .ok_or("no compatible M16A2 diffuse texture")?;
        Ok(Self {
            mesh,
            texture,
            path,
            grip,
        })
    }

    pub fn transform(&self, skeleton: &Skeleton, palette: &[Mat4], reload: bool) -> Mat4 {
        self.grip.transform(skeleton, palette, reload)
    }
}

pub(crate) struct LiveWeapon {
    pub attached_stock: bool,
    pub path: String,
    pub magazine: Option<Vec3>,
    pub grip: Grip,
    pub parts: Vec<(SkinnedMesh, WorldTexture)>,
}

impl LiveWeapon {
    pub(crate) fn load(
        root: &AssetRoot,
        skeleton: &Skeleton,
        config: &gwe_configs::ConfigDb,
        section: &str,
    ) -> Result<Self, String> {
        let read = |key| config.value(section, key);
        let path = read("visual")
            .and_then(crate::statics::visual_virtual_path)
            .ok_or("missing world visual")?;
        let grip = Grip::new(
            root,
            skeleton,
            vector(section, "position", read("position"))?,
            vector(section, "orientation", read("orientation"))?,
        )?;
        let bytes = root.read(&path).map_err(|e| e.to_string())?;
        let ogf = OgfFile::parse(&bytes).map_err(|e| e.to_string())?;
        let children = if ogf.children.is_empty() {
            std::slice::from_ref(&ogf)
        } else {
            &ogf.children
        };
        let count = skeleton.bone_count();
        let mut detachable: Vec<_> = ogf
            .bones
            .iter()
            .map(|b| {
                matches!(
                    b.name.to_ascii_lowercase().as_str(),
                    "magazin"
                        | "magazine"
                        | "wpn_mag"
                        | "wpn_magazine"
                        | "mag"
                        | "magaz"
                        | "wpn_magazin"
                )
            })
            .collect();
        // Rounds visibly seated in the magazine must travel with it.
        for _ in 0..3 {
            for (i, bone) in ogf.bones.iter().enumerate() {
                if !detachable[i]
                    && !bone.parent.is_empty()
                    && ogf
                        .bones
                        .iter()
                        .enumerate()
                        .any(|(j, b)| detachable[j] && b.name == bone.parent)
                {
                    detachable[i] = true;
                }
            }
        }
        let mut lo = Vec3::splat(f32::INFINITY);
        let mut hi = Vec3::splat(f32::NEG_INFINITY);
        let mut parts = Vec::new();
        for node in children {
            // World models may include detachable addon surfaces as OGF siblings.
            if node.texture.as_ref().is_some_and(|texture| {
                texture.textures.iter().any(|name| {
                    let path = name.to_ascii_lowercase().replace('\\', "/");
                    path.starts_with("wpn/wpn_addons/")
                        && !path.starts_with("wpn/wpn_addons/wpn_stock_")
                        && !path.starts_with("wpn/wpn_addons/wpn_pistolgrip_")
                })
            }) {
                continue;
            }
            let mut mesh = SkinnedMesh {
                bone_count: (count + 1) as u32,
                ..Default::default()
            };
            let mut paths = Vec::new();
            let mut notes = Vec::new();
            collect_visual(
                node,
                ogf.bones.len().max(1),
                &mut mesh.vertices,
                &mut mesh.indices,
                &mut paths,
                &mut notes,
            )?;
            mesh.bone_count = (count + 2) as u32;
            for v in &mut mesh.vertices {
                let weight: f32 = v
                    .bones
                    .iter()
                    .zip(v.weights)
                    .filter_map(|(&b, w)| {
                        detachable
                            .get(b as usize)
                            .copied()
                            .unwrap_or(false)
                            .then_some(w)
                    })
                    .sum();
                let moving = weight > 0.5;
                if moving {
                    let pos = Vec3::from_array(v.position);
                    lo = lo.min(pos);
                    hi = hi.max(pos);
                }
                v.bones = [(count + usize::from(moving)) as u16, 0, 0, 0];
                v.weights = [1., 0., 0., 0.];
            }
            mesh.validate()?;
            if let Some((_, texture)) = load_ogf_texture(root, &paths, &mut notes) {
                parts.push((mesh, texture));
            }
        }
        if parts.is_empty() {
            return Err("no textured world weapon surfaces".into());
        }
        // Some modular exports omit the entire shoulder stock from the
        // receiver. Only attach it if the configured grip still lacks a tail.
        let mut extra = Vec::new();
        let mut attach = |offset: &str, path: &str, moving: bool| {
            let Some((frame, addon)) = attachment(root, &ogf, offset, path) else {
                return false;
            };
            let first = extra.len();
            for node in if addon.children.is_empty() {
                std::slice::from_ref(&addon)
            } else {
                &addon.children
            } {
                let mut mesh = SkinnedMesh {
                    bone_count: (count + 2) as u32,
                    ..Default::default()
                };
                let (mut textures, mut notes) = (Vec::new(), Vec::new());
                if collect_visual(
                    node,
                    addon.bones.len().max(1),
                    &mut mesh.vertices,
                    &mut mesh.indices,
                    &mut textures,
                    &mut notes,
                )
                .is_err()
                {
                    continue;
                }
                for v in &mut mesh.vertices {
                    v.position = frame
                        .transform_point3(Vec3::from_array(v.position))
                        .to_array();
                    v.normal = frame
                        .transform_vector3(Vec3::from_array(v.normal))
                        .to_array();
                    v.bones = [(count + usize::from(moving)) as u16, 0, 0, 0];
                    v.weights = [1., 0., 0., 0.];
                }
                if mesh.validate().is_ok() {
                    if let Some((_, texture)) = load_ogf_texture(root, &textures, &mut notes) {
                        extra.push((mesh, texture));
                    }
                }
            }
            extra.len() > first
        };
        let mut attached_stock = false;
        if !parts
            .iter()
            .flat_map(|(m, _)| &m.vertices)
            .any(|v| grip.offset.transform_point3(Vec3::from_array(v.position)).z < -0.16)
        {
            for slot in 1..=8 {
                let Some(addon) = config
                    .value(section, &format!("slot_{slot}"))
                    .map(str::trim)
                    .filter(|s| {
                        (!attached_stock && s.contains("_stock_"))
                            || (read("kind") == Some("w_shotgun") && s.contains("_barrel_"))
                    })
                else {
                    continue;
                };
                let Some(offset) = config.value(section, &format!("addon_slot_{slot}_offset"))
                else {
                    continue;
                };
                let Some(path) = config
                    .value(addon, "visual")
                    .and_then(crate::statics::visual_virtual_path)
                else {
                    continue;
                };
                if attach(offset, &path, false) && addon.contains("_stock_") {
                    attached_stock = true;
                }
            }
        }
        // A modular magazine may have a socket but no receiver vertices.
        // Never draw a second copy over a magazine skinned into the weapon.
        if !lo.is_finite() {
            if let (Some(offset), Some(path)) = (
                read("addon_slot_mag_offset"),
                read("slot_mag")
                    .and_then(|id| config.value(id.trim(), "visual"))
                    .and_then(crate::statics::visual_virtual_path),
            ) {
                attach(offset, &path, true);
            }
        }
        for (mesh, _) in &extra {
            for vertex in &mesh.vertices {
                if vertex.bones[0] == (count + 1) as u16 {
                    let pos = Vec3::from_array(vertex.position);
                    lo = lo.min(pos);
                    hi = hi.max(pos);
                }
            }
        }
        parts.extend(extra);
        let magazine = (lo.is_finite() && hi.is_finite() && (hi - lo).max_element() < 0.42)
            .then(|| lo.lerp(hi, 0.5));
        // A few world exports carry an extra root translation. Only trust
        // the trigger when the configured grip is far in front of the hand
        // and the mesh actually has a shoulder-length tail behind it.
        let mut grip = grip;
        if matches!(
            read("kind"),
            Some("w_rifle" | "w_sniper" | "w_smg" | "w_shotgun")
        ) {
            let rear = parts
                .iter()
                .flat_map(|(m, _)| &m.vertices)
                .map(|v| grip.offset.transform_point3(Vec3::from_array(v.position)).z)
                .fold(f32::INFINITY, f32::min);
            if rear > -0.16 {
                if let Ok(rig) = Skeleton::from_ogf(&ogf) {
                    if let Some(trigger) = rig.find_bone("trigger") {
                        let pivot = grip
                            .offset
                            .transform_point3(rig.bind_global(trigger).w_axis.truncate());
                        let delta = Vec3::new(-0.026, 0.014, 0.025) - pivot;
                        if pivot.z > 0.17
                            && delta.length() < 0.4
                            && (0.16..=0.46).contains(&(-rear - delta.z))
                        {
                            grip.offset = Mat4::from_translation(delta) * grip.offset;
                        }
                    }
                }
            }
        }
        Ok(Self {
            path,
            grip,
            magazine,
            attached_stock,
            parts,
        })
    }
}

fn attachment(
    root: &AssetRoot,
    weapon: &OgfFile,
    offset: &str,
    path: &str,
) -> Option<(Mat4, OgfFile)> {
    let mut fields = offset.split(',').map(str::trim);
    fields.next()?;
    let mut values = [0.0f32; 6];
    for value in &mut values {
        *value = fields.next()?.parse().ok()?;
        if !value.is_finite() {
            return None;
        }
    }
    let rig = Skeleton::from_ogf(weapon).ok()?;
    let socket = rig.bind_global(rig.find_bone(fields.next()?)?);
    let [x, y, z, h, p, b] = values;
    let frame = socket * crate::statics::hpb_matrix([x, y, z], [h, p, b]);
    let stock = OgfFile::parse(&root.read(path).ok()?).ok()?;
    Some((frame, stock))
}

fn vector(section: &str, key: &str, value: Option<&str>) -> Result<[f32; 3], String> {
    let value = value.unwrap_or_default();
    let values = value
        .split(',')
        .map(|v| v.trim().parse::<f32>())
        .collect::<Result<Vec<_>, _>>();
    if let Ok(values) = values {
        if let [x, y, z] = values.as_slice() {
            if values.iter().all(|v| v.is_finite()) {
                return Ok([*x, *y, *z]);
            }
        }
    }
    Err(format!("invalid {key} for {section}: {value:?}"))
}

fn grip_transform(right: Mat4, support: Mat4) -> Mat4 {
    // CWeapon::UpdateXFormFromOwner: +Z follows the support bone, with
    // the right-hand bone's +Y setting the roll of the rifle.
    let origin = right.w_axis.truncate();
    let Some(forward) = (support.w_axis.truncate() - origin).try_normalize() else {
        return Mat4::from_translation(origin);
    };
    let side = right.y_axis.truncate().cross(forward).normalize_or_zero();
    let Some(up) = forward.cross(side).try_normalize() else {
        return Mat4::from_translation(origin);
    };
    Mat4::from_cols(
        side.extend(0.0),
        up.extend(0.0),
        forward.extend(0.0),
        origin.extend(1.0),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grip_uses_the_right_finger_origin_and_the_support_finger_direction() {
        let origin = Vec3::new(1.0, 2.0, 3.0);
        let right = Mat4::from_translation(origin);
        let support = Mat4::from_translation(origin + Vec3::X);
        let grip = grip_transform(right, support);
        assert_eq!(grip.transform_point3(Vec3::ZERO), origin);
        assert_eq!(grip.transform_vector3(Vec3::Z), Vec3::X);
        assert_eq!(grip.transform_vector3(Vec3::Y), Vec3::Y);
        assert_eq!(grip_transform(right, right), right);
    }

    #[test]
    #[ignore = "requires installed NPC and M16A2 assets"]
    fn real_smartcover_weapon_loads_as_rigid_npc_gear() {
        let path = std::env::var("GWE_TEST_ROOT").unwrap();
        let root = AssetRoot::open(path).unwrap();
        let ogf = OgfFile::parse(&root.read(super::super::HERO_OGF).unwrap()).unwrap();
        let skeleton = Skeleton::from_ogf(&ogf).unwrap();
        let weapon = PreviewWeapon::load(&root, &skeleton).unwrap();
        let count = skeleton.bone_count();
        assert_eq!(weapon.mesh.bone_count as usize, count + 1);
        assert!(weapon
            .mesh
            .vertices
            .iter()
            .all(|v| v.bones[0] as usize == count));
        let palette = vec![Mat4::IDENTITY; count];
        let grip = weapon.transform(&skeleton, &palette, false);
        assert!(grip.is_finite());
        assert_ne!(grip, weapon.transform(&skeleton, &palette, true));
    }
}
