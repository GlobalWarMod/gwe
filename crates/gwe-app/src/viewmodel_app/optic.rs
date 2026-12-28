//! Fixed, integrated optics use the existing Primary projection and a native
//! 4:3 HUD reticle. Never infer the presence of a scope from the mount bone.
use super::{Renderer, ViewId, ViewModelApp};
use crate::weapon_app::WeaponVisualFrame;
use gwe_assets::AssetRoot;

pub(super) struct FixedOptic {
    root: String,
    texture: String,
    fov: f32,
}

impl FixedOptic {
    fn resolve<'a>(root: &str, value: impl Fn(&str) -> Option<&'a str>) -> Option<Self> {
        if value("scope_status")?.trim() != "1" {
            return None;
        }
        let texture = value("scope_texture")?.trim().to_ascii_lowercase();
        // Only standalone HUD masks use this layout. A packed atlas, 3D
        // optic or missing texture must leave normal iron sights intact.
        if !texture.starts_with("wpn_crosshair")
            || !texture.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_')
        {
            return None;
        }
        let fov: f32 = value("scope_zoom_factor")?.trim().parse().ok()?;
        if !(1.0..90.0).contains(&fov) {
            return None;
        }
        Some(Self { root: root.into(), texture, fov })
    }

    pub(super) fn attach(&self, renderer: &mut Renderer) -> Result<(), String> {
        let root = AssetRoot::open(&self.root).map_err(|e| e.to_string())?;
        let path = format!("wpn/{}", self.texture);
        let mut notes = Vec::new();
        let (_, tex) = crate::npc::load_ogf_texture(&root, &[path], &mut notes)
            .ok_or_else(|| format!("no standalone DDS for {} ({notes:?})", self.texture))?;
        renderer.set_optic_mask(&tex).map_err(|e| e.to_string())?;
        println!("optic: {} ({}x{}, FOV {:.1} deg)", self.texture, tex.width, tex.height, self.fov);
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
    ) {
        self.optic = registry.configs().and_then(|db|
            FixedOptic::resolve(root, |key| db.value(section, key))
        );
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
        let Some(optic) = &self.optic else { return false };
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
        if let Some(view) = renderer.views_mut().iter_mut().find(|v| v.id == ViewId::PRIMARY) {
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
    fn only_a_fixed_optic_with_an_authored_mask_can_zoom() {
        let parse = |status: &'static str, texture: &'static str, zoom: &'static str| {
            FixedOptic::resolve("game", |key| match key {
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
        for texture in ["none", "", "wpn_crosshair/../invalid", "wpn_crosshair\\other"] {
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
