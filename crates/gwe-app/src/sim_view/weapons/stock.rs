use glam::{Mat4, Vec3};
use gwe_anim::Skeleton;
use gwe_configs::ConfigDb;
use gwe_render::{SkinnedMesh, WorldTexture};

use crate::npc::weapon_arms::{WeaponArms, arm_correction};

const REAR_SLICE: f32 = 0.015;
const MAX_SHIFT: f32 = 0.16;

#[derive(Clone, Copy)]
pub(super) struct StockContact(Vec3);

impl StockContact {
    pub(super) fn from_weapon(
        config: &ConfigDb,
        section: &str,
        parts: &[(SkinnedMesh, WorldTexture)],
        grip_offset: Mat4,
        attached_stock: bool,
    ) -> Option<Self> {
        let value = |key| config.value(section, key);
        if (!attached_stock && matches!(value("single_handed"), Some("1" | "true" | "on")))
            || !matches!(
                value("kind"),
                Some("w_rifle" | "w_sniper" | "w_shotgun" | "w_smg")
            )
        {
            return None;
        }
        let positions = parts
            .iter()
            .flat_map(|(mesh, _)| &mesh.vertices)
            .map(|vertex| Vec3::from_array(vertex.position));
        Self::from_positions(positions, grip_offset)
    }

    fn from_positions(
        positions: impl Iterator<Item = Vec3> + Clone,
        grip_offset: Mat4,
    ) -> Option<Self> {
        // The X-Ray world grip points forward along +Z. Measure the butt
        // face in the same model coordinates as the rendered vertices.
        let rear = positions
            .clone()
            .filter(|position| position.is_finite())
            .map(|position| position.z)
            .reduce(f32::min)?;
        let (min, max) = positions
            .filter(|position| position.is_finite() && position.z <= rear + REAR_SLICE)
            .fold(
                (Vec3::splat(f32::INFINITY), Vec3::splat(f32::NEG_INFINITY)),
                |(min, max), position| (min.min(position), max.max(position)),
            );
        let extent = max - min;
        let center = min.lerp(max, 0.5);
        let butt = Vec3::new(center.x, center.y, rear);
        // A butt has a shoulder-sized rear face that extends behind the right
        // hand. Measure the reach after applying the configured world grip:
        // some weapon meshes have their entire geometry ahead of local Z=0.
        let reach = -grip_offset.transform_point3(butt).z;
        if !(0.012..=0.09).contains(&extent.x)
            || !(0.055..=0.20).contains(&extent.y)
            || !(0.16..=0.46).contains(&reach)
        {
            return None;
        }
        Some(Self(butt))
    }
}

impl WeaponArms {
    /// Apply to a private per-instance palette after other pose corrections.
    pub(super) fn apply(
        &self,
        contact: StockContact,
        skeleton: &Skeleton,
        skin: &mut [Mat4],
        weapon: Mat4,
    ) -> Mat4 {
        if skin.len() < skeleton.bone_count() || !weapon.is_finite() {
            return weapon;
        }
        let right = self.right.positions(skeleton, skin);
        let left = self.left.positions(skeleton, skin);
        let Some(across) = (right[0] - left[0]).try_normalize() else {
            return weapon;
        };
        let Some(front) = across.cross(Vec3::Y).try_normalize() else {
            return weapon;
        };
        let up = front.cross(across);
        // Approximate the shoulder pocket from the animated shoulder joints.
        let pocket = right[0] - 0.065 * across + 0.065 * front - 0.03 * up;
        let error = pocket - weapon.transform_point3(contact.0);
        let distance = error.length();
        if !(0.001..0.32).contains(&distance) {
            return weapon;
        }
        // Fade out on poses where the rifle is away from the shoulder.
        let fade = ((0.32 - distance) / 0.12).clamp(0.0, 1.0);
        let shift = error * (fade * MAX_SHIFT.min(distance) / distance);
        for weight in [1.0, 0.5, 0.25] {
            let shift = weight * shift;
            if let (Some(right_fix), Some(left_fix)) =
                (arm_correction(right, shift), arm_correction(left, shift))
            {
                let translate = Mat4::from_translation(shift);
                self.right.apply(skin, right_fix, translate);
                self.left.apply(skin, left_fix, translate);
                return translate * weapon;
            }
        }
        weapon
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn butt_location_uses_the_rear_face_of_each_mesh() {
        let ak = [
            Vec3::new(-0.02, -0.07, -0.28),
            Vec3::new(0.02, 0.03, -0.272),
            Vec3::new(0.09, 0.2, 0.55),
        ];
        let svd = [
            Vec3::new(-0.015, -0.04, -0.211),
            Vec3::new(0.015, 0.04, -0.209),
            Vec3::new(0.05, 0.3, 0.77),
        ];
        let ak = StockContact::from_positions(ak.into_iter(), Mat4::IDENTITY)
            .unwrap()
            .0;
        let svd = StockContact::from_positions(svd.into_iter(), Mat4::IDENTITY)
            .unwrap()
            .0;
        assert!(ak.abs_diff_eq(Vec3::new(0.0, -0.02, -0.28), 1e-6));
        assert!(svd.abs_diff_eq(Vec3::new(0.0, 0.0, -0.211), 1e-6));
        assert!(StockContact::from_positions([Vec3::NAN].into_iter(), Mat4::IDENTITY).is_none());
    }

    #[test]
    fn butt_must_extend_behind_the_configured_grip() {
        let positions = [
            Vec3::new(-0.02, -0.07, 0.02),
            Vec3::new(0.02, 0.03, 0.028),
            Vec3::new(0.09, 0.2, 0.85),
        ];
        assert!(StockContact::from_positions(positions.into_iter(), Mat4::IDENTITY).is_none());
        let offset = Mat4::from_translation(Vec3::new(0.0, 0.0, -0.25));
        assert!(StockContact::from_positions(positions.into_iter(), offset).is_some());
    }

    #[test]
    #[ignore = "requires GWE_TEST_ROOT with installed NPC and world weapon assets"]
    fn real_weapon_stock_coverage() {
        use crate::npc::preview_weapon::LiveWeapon;
        use gwe_assets::AssetRoot;
        use gwe_assets_xray::ogf::OgfFile;

        let root = AssetRoot::open(std::env::var("GWE_TEST_ROOT").unwrap()).unwrap();
        let npc = root
            .read("meshes/actors/stalker_hero/stalker_hero_1.ogf")
            .unwrap();
        let skeleton = Skeleton::from_ogf(&OgfFile::parse(&npc).unwrap()).unwrap();
        let config = ConfigDb::load(root.root_path());
        let mut loaded = std::collections::BTreeMap::new();
        let mut failed = 0;
        let mut magazines = 0;
        let mut detected = 0;
        let mut correction = 0;
        for section in config.sections_with_value("visual").filter(|section| {
            section.starts_with("wpn_")
                && config
                    .value(section, "kind")
                    .is_some_and(|kind| kind != "w_misc")
        }) {
            let weapon = match LiveWeapon::load(&root, &skeleton, &config, section) {
                Ok(w) => w,
                Err(e) => {
                    eprintln!(
                        "Stock skipped {section} {:?}: {e}",
                        config.value(section, "kind")
                    );
                    failed += 1;
                    continue;
                }
            };
            let stock =
                StockContact::from_weapon(&config, section, &weapon.parts, weapon.grip.offset, weapon.attached_stock)
                    .is_some();
            if !stock
                && matches!(
                    config.value(section, "kind"),
                    Some("w_rifle" | "w_shotgun" | "w_smg" | "w_sniper")
                )
            {
                eprintln!("No stock match: {section}");
            }
            if section.starts_with("wpn_vz61_scorpion") {
                assert!(!stock && weapon.magazine.is_some(), "{section}");
            }
            magazines += usize::from(weapon.magazine.is_some());
            loaded.insert(section, stock);
            if stock {
                detected += 1;
                if matches!(config.value(section, "animation_slot"), Some("1" | "2")) {
                    correction += 1;
                }
            }
        }
        eprintln!(
            "Stock coverage: {detected}/{} loaded weapon sections have a contact, \
             {correction} have native slots 1/2, {failed} failed to load, {magazines} detachable magazines",
            loaded.len()
        );
        for section in [
            "wpn_ak74_isg",
            "wpn_svd_m1",
            "wpn_g28",
            "wpn_ks23",
            "wpn_ks23_23_up",
            "wpn_ks23_kaban",
            "wpn_ks23_kaban_kab_up",
            "wpn_ppsh_bas",
            "wpn_ppsh_bas_uptacppsh",
            "wpn_remington700_bas_lapua700",
            "wpn_remington700_bas_magpul_pro",
            "wpn_krnk_rwap",
            "wpn_am17_rwap",
            "wpn_sr25_pmc",
            "wpn_bcm_rwap",
            "wpn_mp133_bas",
        ] {
            assert_eq!(loaded.get(section), Some(&true), "{section}");
        }
        for section in ["wpn_glock17", "wpn_vz61_scorpion"] {
            assert_eq!(loaded.get(section), Some(&false), "{section}");
        }
    }

    #[test]
    fn correction_preserves_arm_lengths_and_reaches_the_translated_grip() {
        let shoulder = Vec3::new(0.2, 1.5, 0.0);
        let elbow = shoulder + Vec3::new(0.1, -0.2, 0.16);
        let wrist = elbow + Vec3::new(-0.13, 0.1, 0.12);
        let shift = Vec3::new(0.05, 0.02, -0.07);
        let [upper, lower] = arm_correction([shoulder, elbow, wrist], shift).unwrap();
        assert!(upper.transform_point3(shoulder).abs_diff_eq(shoulder, 1e-6));
        assert!(upper
            .transform_point3(elbow)
            .abs_diff_eq(lower.transform_point3(elbow), 1e-6));
        assert!(lower
            .transform_point3(wrist)
            .abs_diff_eq(wrist + shift, 1e-6));
        assert!(arm_correction([shoulder, elbow, wrist], Vec3::Z).is_none());
    }
}
