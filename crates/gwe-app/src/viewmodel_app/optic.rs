//! Fixed and removable optics use either the original HUD reticle or
//! two authored OGF surfaces bound to the corresponding camera targets.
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

enum Attachment {
    Sight(Optic),
    Laser(Box<MountedSight>),
}

pub(super) struct MountedSight {
    pub(super) model: ViewModelModel,
    pub(super) local: Mat4,
}

struct Pip {
    lens: super::lens::Lens,
    reticle: gwe_render::WorldTexture,
}

fn interleave(surface: &super::lens::Surface) -> Vec<[f32; 5]> {
    surface
        .vertices
        .iter()
        .zip(&surface.uvs)
        .map(|(&[x, y, z], &[u, v])| [x, y, z, u, v])
        .collect()
}

pub(super) struct Optic {
    pip: Option<Box<Pip>>,
    pip_enabled: bool,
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
            pip: None,
            pip_enabled: false,
        })
    }

    // Only resolve attachment tables for an explicit request. A socket in
    // the weapon config on its own must never enable a zoom.
    #[cfg(test)]
    fn removable(
        root: &str,
        section: &str,
        requested: &str,
        weapon: &ViewModelModel,
    ) -> Result<Self, String> {
        match Self::attachment(root, section, requested, weapon, None)? {
            Attachment::Sight(optic) => Ok(optic),
            Attachment::Laser(_) => Err("expected sight".into()),
        }
    }

    #[cfg(test)]
    fn attachment(
        root: &str,
        section: &str,
        requested: &str,
        weapon: &ViewModelModel,
        laser: Option<&str>,
    ) -> Result<Attachment, String> {
        let regs = AttachmentRegistries::from_configs(std::path::Path::new(root));
        let mut state = WeaponAttachmentState::with_defaults(&regs, section);
        Self::mount(root, &regs, &mut state, requested, weapon, laser)
    }

    fn mount(
        root: &str,
        regs: &AttachmentRegistries,
        state: &mut WeaponAttachmentState,
        requested: &str,
        weapon: &ViewModelModel,
        laser: Option<&str>,
    ) -> Result<Attachment, String> {
        if state.find(requested).is_none() {
            state
                .attach_auto(regs, requested, Ort::Left)
                .map_err(|why| format!("{requested} on {}: {}", state.weapon, why.code()))?;
        }
        let section = state.weapon.as_str();
        let node = state
            .find(requested)
            .ok_or("missing scope node after installation")?;
        let def = regs
            .attachment(&node.section)
            .ok_or("missing addon definition")?;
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
        // Legacy rail modules can inherit a generic scope type. Require a
        // physical laser bone before accepting a reticle-less module.
        if def.kind == gwe_items::attachment::AddonKind::Lsa
            || def
                .scope
                .as_ref()
                .is_some_and(|scope| scope.scope_texture.is_none())
        {
            // Keep the mount visible even when the beam is switched off.
            let bone = laser.unwrap_or("dot");
            let model = ViewModelModel::load_with_laser_bone(root, visual, Some(bone))?;
            if model.bones.get(bone).is_none() {
                return Err(format!("{} has no {bone} bone", model.path));
            }
            log::info!("laser mount: {requested} on {section}/{}", node.socket);
            return Ok(Attachment::Laser(Box::new(MountedSight { model, local })));
        }
        if main_scope_node(regs, section, &state.tree) != Some(node.id) {
            return Err(format!("{requested} is not the active sight on {section}"));
        }
        let scope = def.scope.as_ref().ok_or("addon has no sight")?;
        let mut optic = Self::mask(
            root,
            scope.scope_texture.as_deref().ok_or("missing reticle")?,
            scope.zoom_factor.ok_or("missing field of view")?,
        )
        .ok_or("invalid scope mask or field of view")?;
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
        Ok(Attachment::Sight(optic))
    }

    pub(super) fn sight(&self) -> Option<(&ViewModelModel, Mat4)> {
        self.mounted.as_deref().map(|m| (&m.model, m.local))
    }

    pub(super) fn attach(
        &self,
        renderer: &mut Renderer,
        weapon: &ViewModelModel,
    ) -> Result<(), String> {
        if let Some(pip) = &self.pip {
            let mount = if let Some((model, local)) = self.sight() {
                renderer
                    .set_hud_weapon_optic(&model.mesh, &model.texture, local)
                    .map_err(|e| e.to_string())?;
                local
            } else {
                Mat4::IDENTITY
            };
            let lens = &pip.lens;
            let root = AssetRoot::open(&self.root).map_err(|e| e.to_string())?;
            let model = self.sight().map_or(weapon, |(model, _)| model);
            let mut sections = Vec::new();
            for (end, name) in &lens.housing {
                let canonical = name.replace('\\', "/").to_ascii_lowercase();
                let path = format!("textures/{}.dds", canonical.trim_end_matches(".dds"));
                let tex = if name.is_empty() || model.texture_path.as_ref() == Some(&path) {
                    None
                } else {
                    crate::npc::load_ogf_texture(&root, std::slice::from_ref(name), &mut Vec::new())
                        .map(|(_, tex)| tex)
                };
                sections.push((*end, tex));
            }
            if sections.iter().any(|(_, tex)| tex.is_some()) {
                renderer
                    .set_optic_albedos(self.mounted.is_some(), &sections)
                    .map_err(|e| e.to_string())?;
            }
            let coating = crate::npc::load_ogf_texture(
                &root,
                std::slice::from_ref(&lens.glass.texture),
                &mut Vec::new(),
            )
            .map(|(_, tex)| tex)
            .unwrap_or_else(|| gwe_render::WorldTexture::rgba8(1, 1, vec![20, 20, 22, 255]));
            renderer
                .set_scope_materials(
                    (&interleave(&lens.scope), &lens.scope.indices),
                    (&interleave(&lens.glass), &lens.glass.indices),
                    mount,
                    &pip.reticle,
                    &coating,
                )
                .map_err(|e| e.to_string())?;
            println!(
                "optic pip: {} ({}x{}, FOV {:.1} deg), glass {}",
                lens.scope.texture,
                pip.reticle.width,
                pip.reticle.height,
                self.fov,
                lens.glass.texture
            );
            // Cache both GPU paths before the first frame. A missing flat
            // mask must not disable a valid 3D sight.
            if let Err(e) = self.attach_mask(renderer) {
                log::warn!("optic: no 2D mask, using normal ADS when PiP is off: {e}");
            }
            return Ok(());
        }
        if let Some((model, local)) = self.sight() {
            renderer
                .set_hud_weapon_optic(&model.mesh, &model.texture, local)
                .map_err(|e| e.to_string())?;
            println!("optic model: {}", model.path);
        }
        self.attach_mask(renderer)
    }

    fn attach_mask(&self, renderer: &mut Renderer) -> Result<(), String> {
        let root = AssetRoot::open(&self.root).map_err(|e| e.to_string())?;
        let path = format!("wpn/{}", self.texture);
        let mut notes = Vec::new();
        let (_, tex) = crate::npc::load_ogf_texture(&root, &[path], &mut notes)
            .ok_or_else(|| format!("no standalone DDS for {} ({notes:?})", self.texture))?;
        renderer.set_optic_mask(&tex).map_err(|e| e.to_string())?;
        println!(
            "optic: {} ({}x{}, FOV {:.1} deg)",
            self.texture, tex.width, tex.height, self.fov
        );
        Ok(())
    }
}

fn engaged(ready: bool, aim: &gwe_viewmodel::AimBlend, reloading: bool) -> bool {
    ready && !reloading && aim.is_aiming() && aim.weight() >= 1.0
}

fn optical_camera(
    primary: gwe_render::Camera,
    fov: f32,
    rear: bool,
    viewport: (u32, u32),
) -> gwe_render::Camera {
    let mut camera = primary;
    if rear {
        camera.target = camera.position - (camera.target - camera.position);
        camera.fov_y_deg = 85.0;
    } else {
        // Preserve the projected magnification of the original full-height
        // mask across the shorter diameter of the physical eyepiece.
        camera.fov_y_deg = 2.0
            * (super::eye_relief::height_fraction(viewport) * (fov.to_radians() * 0.5).tan())
                .atan()
                .to_degrees();
    }
    camera
}

impl ViewModelApp {
    pub(crate) fn init_pip(&mut self) -> bool {
        let Some(optic) = self.optic.as_mut() else {
            return false;
        };
        if optic.pip.is_some() {
            return true;
        }
        let Ok(root) = AssetRoot::open(&optic.root) else {
            return false;
        };
        let model = match optic.mounted.as_deref_mut() {
            Some(m) => &mut m.model,
            None => &mut self.model,
        };
        // Keep the original mesh intact on fallback, including both discs.
        let prior = model.mesh.indices.clone();
        let Some(lens) = super::lens::detect(&optic.root, model) else {
            log::warn!(
                "optic: no usable optical surfaces on {}, using 2D",
                model.path
            );
            return false;
        };
        let mut notes = Vec::new();
        let Some((_, reticle)) = crate::npc::load_ogf_texture(
            &root,
            std::slice::from_ref(&lens.scope.texture),
            &mut notes,
        ) else {
            model.mesh.indices = prior;
            log::warn!(
                "optic: no 3D reticle on {}, using 2D ({notes:?})",
                model.path
            );
            return false;
        };
        optic.pip = Some(Box::new(Pip { lens, reticle }));
        true
    }

    pub(super) fn pip_eye(&self) -> Option<(Vec3, Vec3, f32)> {
        let optic = self.optic.as_ref()?;
        if !optic.pip_enabled {
            return None;
        }
        let lens = &optic.pip.as_ref()?.lens;
        let local = optic.sight().map_or(Mat4::IDENTITY, |(_, local)| local);
        Some((
            local.transform_point3(lens.center),
            local.transform_vector3(lens.normal).try_normalize()?,
            lens.radius * local.x_axis.truncate().length(),
        ))
    }

    pub(crate) fn configure_optic(
        &mut self,
        root: &str,
        registry: &gwe_items::ItemRegistry,
        section: &str,
        requested: Option<&str>,
        requested_laser: Option<&str>,
    ) {
        self.optic = registry
            .configs()
            .and_then(|db| Optic::resolve(root, |key| db.value(section, key)));
        // The previous ADS transform belongs to the old sight. Do not
        // expose its muzzle to shot FX before the next HUD update.
        self.last_applied = None;
        self.laser_generation = super::laser::next_generation();
        self.laser_mount = None;
        if requested.is_none() && requested_laser.is_none() {
            return;
        }
        let regs = AttachmentRegistries::from_configs(std::path::Path::new(root));
        let mut state = WeaponAttachmentState::with_defaults(&regs, section);
        let laser = self.laser.as_ref().map(|l| l.config.dot_bone.as_str());
        // Resolve the sight first regardless of CLI order. Only successful
        // mounts reserve sockets for the next request.
        if let Some(name) = requested {
            if self.optic.is_some() {
                log::warn!("optic: {section} already has an integrated sight");
            } else {
                let mut candidate = state.clone();
                match Optic::mount(root, &regs, &mut candidate, name, &self.model, laser) {
                    Ok(Attachment::Sight(optic)) => {
                        self.optic = Some(optic);
                        state = candidate;
                    }
                    Ok(Attachment::Laser(module)) if requested_laser.is_none() => {
                        self.laser_mount = Some(module);
                    }
                    Ok(Attachment::Laser(_)) => log::warn!("optic: {name} is a laser"),
                    Err(e) => log::warn!("optic: cannot mount {name} on {section}: {e}"),
                }
            }
        }
        if let Some(name) = requested_laser {
            match Optic::mount(root, &regs, &mut state, name, &self.model, laser) {
                Ok(Attachment::Laser(module)) => self.laser_mount = Some(module),
                Ok(Attachment::Sight(_)) => log::warn!("laser: {name} is a sight"),
                Err(e) => log::warn!("laser: cannot mount {name} on {section}: {e}"),
            }
        }
    }

    /// Called after the live player camera is reset, before culling and
    /// building the HUD. A missing mask must never produce a naked zoom.
    pub(crate) fn prepare_optic(
        &mut self,
        renderer: &mut Renderer,
        pip_enabled: bool,
        ready: bool,
        visual: Option<WeaponVisualFrame>,
    ) -> bool {
        let Some(optic) = self.optic.as_mut() else {
            // The renderer survives equipment changes, including switching
            // from a magnified sight to iron sights while holding ADS.
            renderer.show_optic(false);
            renderer.set_optic_views(false, false);
            return false;
        };
        let active = engaged(
            ready && self.visible,
            &self.aim_blend,
            visual.is_some_and(|v| v.reload.is_some()),
        );
        optic.pip_enabled = pip_enabled && optic.pip.is_some() && renderer.has_optic_views();
        if optic.pip_enabled {
            renderer.show_optic(false);
            let primary = renderer.views()[0].camera;
            let viewport = renderer.primary_size();
            for view in renderer.views_mut() {
                match view.id {
                    ViewId::SCOPE_LENS => {
                        view.camera = optical_camera(primary, optic.fov, false, viewport)
                    }
                    ViewId::REAR_VIEW => {
                        view.camera = optical_camera(primary, optic.fov, true, viewport)
                    }
                    _ => {}
                }
            }
            renderer.set_optic_views(active, ready && self.visible && !active);
            return active;
        }
        renderer.set_optic_views(false, false);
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
    #[test]
    fn optical_views_preserve_projection_and_reverse_only_rear_direction() {
        let main =
            gwe_render::Camera::look_at(Vec3::new(1.0, 0.5, 0.7), Vec3::new(2.0, -0.5, -0.1), 65.0);
        let scope = optical_camera(main, 20.0, false, (1280, 720));
        let rear = optical_camera(main, 20.0, true, (1280, 720));
        assert_eq!(scope.position, main.position);
        assert_eq!(scope.target, main.target);
        assert_eq!(rear.position, main.position);
        assert_eq!(rear.up, main.up);
        assert!(((main.target - main.position) + (rear.target - main.position)).length() < 1e-6);
        let ratio = (0.5 * scope.fov_y_deg.to_radians()).tan() / 10f32.to_radians().tan();
        assert!((ratio - 0.45).abs() < 1e-5);

        // A portrait resize shrinks the ocular in pixels relative to screen
        // height. The projected offset of a target must still match mask ADS.
        let portrait = optical_camera(main, 20.0, false, (720, 1280));
        let offset = 0.45 * 720.0 / (0.5 * portrait.fov_y_deg.to_radians()).tan();
        assert!((offset - 1280.0 / 10f32.to_radians().tan()).abs() < 0.01);
    }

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
    fn laser_module_uses_its_own_dot_on_the_m4_rail() {
        let root =
            std::env::var("GWE_GAME_ROOT").unwrap_or_else(|_| "D:/Games/GlobalWarRust".into());
        if !std::path::Path::new(&root).join("gamedata/meshes").is_dir() {
            return;
        }
        let weapon = ViewModelModel::load(
            &root,
            "dynamics/weapons/wpn_bas/wpn_ru556/wpn_ru556_hud.ogf",
        )
        .unwrap();
        assert!(weapon.bones.get("dot").is_none());
        let regs = AttachmentRegistries::from_configs(std::path::Path::new(&root));
        let mut state = WeaponAttachmentState::with_defaults(&regs, "wpn_m4_ru556");
        let Attachment::Sight(optic) =
            Optic::mount(&root, &regs, &mut state, "acog", &weapon, Some("dot")).unwrap()
        else {
            panic!("missing ACOG")
        };
        // Keep the ACOG mounted in both cases so the first rail stays occupied.
        let mut unlit = state.clone();
        let Attachment::Laser(module) =
            Optic::mount(&root, &regs, &mut state, "lsa_1", &weapon, Some("dot")).unwrap()
        else {
            panic!("laser changed ADS")
        };
        let sight = state.find("acog").unwrap();
        assert_eq!(
            main_scope_node(&regs, &state.weapon, &state.tree),
            Some(sight.id)
        );
        assert_ne!(sight.socket, state.find("lsa_1").unwrap().socket);
        assert!(optic.sight().is_some());
        let Attachment::Laser(off) =
            Optic::mount(&root, &regs, &mut unlit, "lsa_1", &weapon, None).unwrap()
        else {
            panic!("unlit laser changed ADS")
        };
        assert_eq!(module.local, off.local);
        let dot = module.local * module.model.bones.get("dot").unwrap();
        assert!(dot.is_finite());
        module.model.mesh.validate().unwrap();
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
    #[ignore = "requires GWE_TEST_ROOT with the RU556 and ACOG assets"]
    fn real_m4_optic_swap_preserves_aim_axis_at_pitch_limits() {
        use crate::viewmodel_app::near_wall::Source;
        let root = std::env::var("GWE_TEST_ROOT").unwrap();
        let registry = gwe_items::ItemRegistry::load(std::path::Path::new(&root));
        let path = "dynamics/weapons/wpn_bas/wpn_ru556/wpn_ru556_hud.ogf";
        let mut app = ViewModelApp::load(&root, path, true).unwrap();
        for size in [(1280, 720), (2560, 1080), (720, 1280)] {
            let mut views = gwe_render::default_views(size);
            app.configure_optic(&root, &registry, "wpn_m4_ru556", Some("acog"), None);
            assert!(app.init_pip());
            let fov = app.optic.as_ref().unwrap().fov;
            for pitch in [-85_f32, 0., 85.] {
                let (y, z) = pitch.to_radians().sin_cos();
                let axis = Vec3::new(0., y, -z);
                let eye = Vec3::new(12., 1.6, -8.);
                views[0].camera = gwe_render::Camera::look_at(eye, eye + axis, 68.);
                app.prepare_aim(&views, true, false, 1. / 60., Source::Local(None));
                assert!(engaged(true, &app.aim_blend, false));
                let scope = optical_camera(views[0].camera, fov, false, size);
                assert_eq!(scope.position, eye);
                assert!(((scope.target - eye).normalize() - axis).length() < 1e-5);
                assert!(scope.fov_y_deg > 0. && scope.fov_y_deg < 68.);
            }
            app.last_applied = Some(Mat4::IDENTITY);
            app.configure_optic(&root, &registry, "wpn_m4_ru556", None, None);
            assert!(app.optic.is_none());
            assert!(app.last_applied.is_none());
            assert!(!app.init_pip());
        }
    }

    #[test]
    fn reload_and_wall_interrupt_forced_and_held_aim_before_zoom_and_allows_a_smooth_return() {
        use crate::viewmodel_app::near_wall::Source;
        use gwe_physics::{BodyDesc, ColliderShape, PhysicsWorld, Vec3 as PhysicsVec3};
        use gwe_physics_rapier::RapierPhysicsWorld;

        let root =
            std::env::var("GWE_GAME_ROOT").unwrap_or_else(|_| "D:/Games/GlobalWarRust".into());
        if !std::path::Path::new(&root).join("gamedata/meshes").is_dir() {
            return;
        }
        let mut world = RapierPhysicsWorld::new();
        world
            .add_body(
                &BodyDesc::static_body(ColliderShape::cuboid(1.0, 1.0, 0.1))
                    .at(PhysicsVec3::new(0.0, 1.0, -0.45)),
            )
            .unwrap();
        world.step(1.0 / 60.0);
        let mut views = gwe_render::default_views((1280, 720));
        views[0].camera = gwe_render::Camera::look_at(Vec3::Y, Vec3::Y - Vec3::Z, 68.0);
        for forced in [true, false] {
            let path = "dynamics/weapons/wpn_bas/wpn_ru556/wpn_ru556_hud.ogf";
            let mut app = ViewModelApp::load(&root, path, forced).unwrap();
            app.enable_near_wall_pose(true);
            app.optic = Some(Optic::removable(&root, "wpn_m4_ru556", "acog", &app.model).unwrap());
            let dt = 1.0 / 144.0;
            let tick = |app: &mut ViewModelApp, source| {
                app.prepare_aim(&views, !forced, false, dt, source);
                app.frames += 1;
                engaged(true, &app.aim_blend, false)
            };
            assert_eq!(tick(&mut app, Source::Local(None)), forced);
            for _ in 0..20 {
                tick(&mut app, Source::Local(None));
            }
            assert!(tick(&mut app, Source::Local(None)));
            for _ in 0..60 {
                app.prepare_aim(&views, !forced, true, dt, Source::Local(None));
                assert!(!app.aim_blend.is_aiming());
            }
            assert!(!app.aim_active());
            assert!(!tick(&mut app, Source::Local(None)));
            assert!(app.aim_blend.weight() > 0.0 && app.aim_blend.weight() < 1.0);
            for _ in 0..20 {
                tick(&mut app, Source::Local(None));
            }
            assert!(tick(&mut app, Source::Local(None)));
            assert!(!tick(&mut app, Source::Local(Some(&world))));
            assert!(app.aim_blend.weight() > 0.9);
            for _ in 0..60 {
                assert!(!tick(&mut app, Source::Local(Some(&world))));
            }
            assert!(!app.aim_active());
            assert!(!tick(&mut app, Source::Local(None)));
            assert!(app.aim_blend.weight() > 0.0 && app.aim_blend.weight() < 1.0);
            for _ in 0..20 {
                tick(&mut app, Source::Local(None));
            }
            assert!(tick(&mut app, Source::Local(None)));
        }
    }

    #[test]
    fn fixed_optic_waits_for_ads_and_drops_on_release_menu_or_reload() {
        let mut aim = gwe_viewmodel::AimBlend::new(8.0);
        aim.update(0.05, true);
        assert!(!engaged(true, &aim, false));
        aim.update(0.1, true);
        assert!(engaged(true, &aim, false));
        assert!(!engaged(false, &aim, false));
        assert!(!engaged(true, &aim, true));
        aim.update(1.0 / 144.0, false);
        assert!(aim.weight() >= 0.98);
        assert!(!engaged(true, &aim, false));
    }
}
