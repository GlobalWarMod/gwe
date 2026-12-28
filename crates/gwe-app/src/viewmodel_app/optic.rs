//! Fixed and removable optics use the existing Primary projection and a native
//! 4:3 HUD reticle. Never infer the presence of a scope from the mount bone.
use super::{model::hud_asset_transform, Renderer, ViewId, ViewModelApp, ViewModelModel};
use crate::weapon_app::WeaponVisualFrame;
use glam::{Mat4, Vec3};
use gwe_assets::AssetRoot;
use gwe_items::attachment::{
    main_scope_node, AttachmentRegistries, Ort, Transform, WeaponAttachmentState,
};

fn mount_local(parent: Mat4, socket: Transform, offset: [f32; 3], scale: f32) -> Option<Mat4> {
    if !scale.is_finite() || scale <= 0.0 {
        return None;
    }
    let pose = Mat4::from_rotation_translation(
        gwe_viewmodel::hpb_to_quat(Vec3::from_array(socket.rot)),
        Vec3::from_array(socket.pos),
    ) * Mat4::from_translation(Vec3::from_array(offset))
        * Mat4::from_scale(Vec3::splat(scale));
    let local = parent * hud_asset_transform(pose);
    local.is_finite().then_some(local)
}

struct MountedSight {
    model: ViewModelModel,
    local: Mat4,
}

pub(super) struct Optic {
    root: String,
    texture: String,
    fov: f32,
    mounted: Option<Box<MountedSight>>,
}

impl Optic {
    fn resolve<'a>(root: &str, value: impl Fn(&str) -> Option<&'a str>) -> Option<Self> {
        if value("scope_status")?.trim() != "1" {
            return None;
        }
        Self::mask(
            root,
            value("scope_texture")?,
            value("scope_zoom_factor")?.trim().parse().ok()?,
        )
    }

    fn mask(root: &str, name: &str, fov: f32) -> Option<Self> {
        let texture = name.trim().to_ascii_lowercase();
        // Only standalone HUD masks use this layout. A packed atlas, 3D
        // optic or missing texture must leave normal iron sights intact.
        if !texture.starts_with("wpn_crosshair")
            || !texture
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || c == b'_')
        {
            return None;
        }
        if !(1.0..90.0).contains(&fov) {
            return None;
        }
        Some(Self {
            root: root.into(),
            texture,
            fov,
            mounted: None,
        })
    }

    // Only resolve attachment tables for an explicit request. A socket in
    // the weapon config on its own must never enable a zoom.
    fn removable(
        root: &str,
        section: &str,
        requested: &str,
        weapon: &ViewModelModel,
    ) -> Result<Self, String> {
        let regs = AttachmentRegistries::from_configs(std::path::Path::new(root));
        let mut state = WeaponAttachmentState::with_defaults(&regs, section);
        if state.find(requested).is_none() {
            state
                .attach_auto(&regs, requested, Ort::Left)
                .map_err(|why| format!("{} on {section}: {}", requested, why.code()))?;
        }
        let node = state
            .find(requested)
            .ok_or("missing scope node after installation")?;
        if main_scope_node(&regs, section, &state.tree) != Some(node.id) {
            return Err(format!("{requested} is not the active sight on {section}"));
        }
        let def = regs
            .attachment(&node.section)
            .ok_or("missing addon definition")?;
        let scope = def.scope.as_ref().ok_or("addon has no sight")?;
        let mut optic = Self::mask(
            root,
            scope.scope_texture.as_deref().ok_or("missing reticle")?,
            scope.zoom_factor.ok_or("missing field of view")?,
        )
        .ok_or("invalid scope mask or field of view")?;
        let mounts = regs.weapon(section).ok_or("missing weapon sockets")?;
        if node.parent.is_some() {
            return Err("this optic needs a separate adapter model".into());
        }
        let socket = mounts.socket(&node.socket).ok_or("missing scope socket")?;
        let hud = regs
            .hud_attach()
            .get(&node.section)
            .ok_or("missing HUD attachment")?;
        let visual = if node.ort == Ort::Right && def.has_ort {
            hud.visual_right.as_ref()
        } else {
            hud.visual.as_ref()
        }
        .ok_or("missing scope visual")?;
        let adjust = mounts.add_adjust(&node.section);
        let offset = adjust
            .filter(|a| a.offset_allowed)
            .and_then(|a| a.offset)
            .unwrap_or_default();
        let scale = adjust.and_then(|a| a.scale).unwrap_or(hud.scale);
        let parent = match hud.bone.as_ref().or(socket.bone.as_ref()) {
            Some(name) => weapon
                .bones
                .get(name)
                .ok_or_else(|| format!("missing weapon bone {name}"))?,
            None => Mat4::IDENTITY,
        };
        let local =
            mount_local(parent, socket.hud, offset, scale).ok_or("invalid scope transform")?;
        let model = ViewModelModel::load(root, visual)?;
        if !model.has_scope_bone {
            return Err(format!("{} has no sight bone", model.path));
        }
        log::info!(
            "optic mount: {} on {section}/{} at {:?} scale {scale}",
            node.section,
            node.socket,
            local.w_axis.truncate()
        );
        optic.mounted = Some(Box::new(MountedSight { model, local }));
        Ok(optic)
    }

    pub(super) fn sight(&self) -> Option<(&ViewModelModel, Mat4)> {
        self.mounted.as_deref().map(|m| (&m.model, m.local))
    }

    pub(super) fn attach(&self, renderer: &mut Renderer) -> Result<(), String> {
        let root = AssetRoot::open(&self.root).map_err(|e| e.to_string())?;
        let path = format!("wpn/{}", self.texture);
        let mut notes = Vec::new();
        let (_, tex) = crate::npc::load_ogf_texture(&root, &[path], &mut notes)
            .ok_or_else(|| format!("no standalone DDS for {} ({notes:?})", self.texture))?;
        renderer.set_optic_mask(&tex).map_err(|e| e.to_string())?;
        if let Some((model, local)) = self.sight() {
            renderer
                .set_hud_weapon_optic(&model.mesh, &model.texture, local)
                .map_err(|e| e.to_string())?;
            println!("optic model: {}", model.path);
        }
        println!(
            "optic: {} ({}x{}, FOV {:.1} deg)",
            self.texture, tex.width, tex.height, self.fov
        );
        Ok(())
    }
}

fn engaged(ready: bool, forced: bool, aim: bool, weight: f32, reloading: bool) -> bool {
    ready && !reloading && (forced || (aim && weight >= 0.98))
}

impl ViewModelApp {
    pub(crate) fn configure_optic(
        &mut self,
        root: &str,
        registry: &gwe_items::ItemRegistry,
        section: &str,
        requested: Option<&str>,
    ) {
        self.optic = registry
            .configs()
            .and_then(|db| Optic::resolve(root, |key| db.value(section, key)));
        if let Some(requested) = requested {
            if self.optic.is_some() {
                log::warn!("optic: {section} already has an integrated sight");
                return;
            }
            match Optic::removable(root, section, requested, &self.model) {
                Ok(optic) => self.optic = Some(optic),
                Err(e) => log::warn!(
                    "optic: cannot mount {requested} on {section}: {e}; using normal ADS"
                ),
            }
        }
    }

    /// Called after the live player camera is reset, before culling and
    /// building the HUD. A missing mask must never produce a naked zoom.
    pub(crate) fn prepare_optic(
        &self,
        renderer: &mut Renderer,
        ready: bool,
        aim: bool,
        visual: Option<WeaponVisualFrame>,
    ) -> bool {
        let Some(optic) = &self.optic else {
            return false;
        };
        let active = engaged(
            ready && self.visible,
            self.forced_aim,
            aim,
            self.aim_blend.weight(),
            visual.is_some_and(|v| v.reload.is_some()),
        );
        if !renderer.show_optic(active) {
            return false;
        }
        if let Some(view) = renderer
            .views_mut()
            .iter_mut()
            .find(|v| v.id == ViewId::PRIMARY)
        {
            view.camera.fov_y_deg = optic.fov.min(view.camera.fov_y_deg);
            true
        } else {
            renderer.show_optic(false)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sight_transform_uses_native_socket_frame_and_scales_only_the_model() {
        let root = Mat4::from_translation(Vec3::new(0., 1., 0.));
        let socket = Transform::new([0.03, 0.1, 0.25], [0.; 3]);
        let m = mount_local(root, socket, [0.01, 0., 0.], 2.).unwrap();
        assert!(m
            .transform_point3(Vec3::ZERO)
            .abs_diff_eq(Vec3::new(-0.04, 1.1, 0.25), 1e-6));
        assert_eq!(m.transform_vector3(Vec3::X), Vec3::X * 2.);
        for bad in [0., -1., f32::NAN, f32::INFINITY] {
            assert!(mount_local(root, socket, [0.; 3], bad).is_none());
        }
    }

    #[test]
    fn real_sights_respect_the_rail_and_supply_a_lens_bone() {
        let root =
            std::env::var("GWE_GAME_ROOT").unwrap_or_else(|_| "D:/Games/GlobalWarRust".into());
        if !std::path::Path::new(&root).join("gamedata/meshes").is_dir() {
            return;
        }
        for (weapon, path, sight, other) in [
            (
                "wpn_ak74_n",
                "wpn_ak74_n/wpn_ak74_n_hud.ogf",
                "1p29",
                "acog",
            ),
            (
                "wpn_m4_ru556",
                "wpn_ru556/wpn_ru556_hud.ogf",
                "acog",
                "1p29",
            ),
        ] {
            let model =
                ViewModelModel::load(&root, &format!("dynamics/weapons/wpn_bas/{path}")).unwrap();
            let optic = Optic::removable(&root, weapon, sight, &model).unwrap();
            let (addon, local) = optic.sight().unwrap();
            let lens = local * addon.bones.get(super::super::SCOPE_BONE).unwrap();
            assert!(lens.is_finite() && lens.w_axis.truncate().length() < 1.);
            assert!(Optic::removable(&root, weapon, other, &model).is_err());
        }
    }

    #[test]
    fn only_a_fixed_optic_with_an_authored_mask_can_zoom() {
        let parse = |status: &'static str, texture: &'static str, zoom: &'static str| {
            Optic::resolve("game", |key| match key {
                "scope_status" => Some(status),
                "scope_texture" => Some(texture),
                "scope_zoom_factor" => Some(zoom),
                _ => None,
            })
        };
        let optic = parse("1", "wpn_crosshair_g36", "20").unwrap();
        assert_eq!(optic.fov, 20.0);
        for status in ["0", "2"] {
            assert!(parse(status, "wpn_crosshair", "20").is_none());
        }
        for texture in [
            "none",
            "",
            "wpn_crosshair/../invalid",
            "wpn_crosshair\\other",
        ] {
            assert!(parse("1", texture, "20").is_none());
        }
        for fov in ["", "NaN", "inf", "0", "-5", "150"] {
            assert!(parse("1", "wpn_crosshair", fov).is_none());
        }
    }

    #[test]
    fn fixed_optic_waits_for_ads_and_drops_on_release_menu_or_reload() {
        assert!(!engaged(true, false, true, 0.8, false));
        assert!(engaged(true, false, true, 1.0, false));
        assert!(!engaged(true, false, false, 1.0, false));
        assert!(engaged(true, true, false, 0.0, false));
        assert!(!engaged(false, true, true, 1.0, false));
        assert!(!engaged(true, true, true, 1.0, true));
    }
}
