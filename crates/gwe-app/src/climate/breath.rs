//! Player exhalation uses the equipped items, independently of the visible body rig.
use gwe_lua_api::SharedEquipment;

#[derive(Default)]
pub(super) struct FaceCover {
    revision: Option<u64>,
    closed: bool,
}

fn covered(slot: u8, section: &str, value: impl Fn(&str) -> Option<String>) -> bool {
    if slot != gwe_items::OUTFIT_SLOT && gwe_items::slot_name(slot) != "helmet" {
        return false;
    }
    // A mod can declare either value, including an open integrated hood.
    if let Some(flag) = value("gwe_closed_face") {
        match flag.trim().to_ascii_lowercase().as_str() {
            "true" | "1" | "yes" | "on" => return true,
            "false" | "0" | "no" | "off" => return false,
            _ => {}
        }
    }
    if slot == gwe_items::OUTFIT_SLOT {
        return value("helmet_avaliable")
            .or_else(|| value("helmet_available"))
            .is_some_and(|s| {
                matches!(
                    s.trim().to_ascii_lowercase().as_str(),
                    "0" | "no" | "off" | "false"
                )
            });
    }
    // Legacy helmets have no face flag. An open steel helmet and unknown
    // headwear leave the mouth free. Use the inherited visual for variants.
    let visual = value("visual").unwrap_or_default();
    let name = visual
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or("")
        .trim_end_matches(".ogf");
    [section, name].iter().any(|id| {
        id.starts_with("helm_respirator")
            || matches!(
                *id,
                "helm_protective"
                    | "helm_battle"
                    | "helm_battle_lucky"
                    | "helm_tactic_2"
                    | "helm_m40"
                    | "helm_kupolm2"
                    | "helm_breathe"
                    | "helm_m60m"
                    | "helm_dead"
                    | "helm_facemask"
                    | "helm_titan"
                    | "helm_altyn"
            )
    })
}

impl FaceCover {
    fn check(&mut self, kit: &SharedEquipment, items: &gwe_items::ItemRegistry) -> bool {
        let version = kit.revision();
        if self.revision != Some(version) {
            self.closed = kit.equipped().iter().any(|item| {
                covered(item.slot, &item.section, |key| {
                    let raw = items.configs()?.value(&item.section, key)?;
                    Some(raw.trim().trim_matches('"').to_owned())
                })
            });
            self.revision = Some(version);
        }
        self.closed
    }
}

fn strength(air: f32, gain: f32, covered: bool) -> f32 {
    if covered || !air.is_finite() || air >= 0. {
        return 0.;
    }
    gain * (-air / 10.).min(1.).sqrt()
}

impl super::ClimateRuntime {
    pub fn breath(
        &mut self,
        renderer: &mut gwe_render::Renderer,
        ui: Option<&crate::ui_lua_app::LuaUiApp>,
        primary: bool,
        dt: f32,
    ) {
        let gain = self.settings.map_or(0., |s| s.breath_gain);
        let air = self.thermal.as_ref().map_or(0., |t| t.air);
        let mut density = 0.;
        if primary && gain > 0. && air < 0. && !renderer.is_underground() {
            let covered = if let Some(ui) = ui {
                self.face
                    .check(ui.api().equipment(), ui.api().items().registry())
            } else {
                self.face = FaceCover::default();
                false
            };
            density = strength(air, gain, covered);
        }
        renderer.update_cold_breath(dt, density);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_a_cold_exposed_face_emits_breath() {
        for t in [0., 1., f32::NAN] {
            assert_eq!(strength(t, 1., false), 0.);
        }
        assert_eq!(strength(-15., 1., true), 0.);
        assert_eq!(strength(-15., 0., false), 0.);
        assert!(strength(-1., 1., false) < strength(-10., 1., false));
        assert!(!covered(12, "helm_hardhat", |_| None));
        assert!(covered(12, "helm_respirator_gp5", |_| None));
        assert!(covered(12, "mod", |k| (k == "gwe_closed_face")
            .then(|| "true".into())));
        assert!(!covered(12, "helm_m40", |k| (k == "gwe_closed_face")
            .then(|| "0".into())));
        assert!(covered(7, "sealed", |k| (k == "helmet_avaliable")
            .then(|| "false".into())));
        assert!(!covered(7, "open", |_| None));
        assert!(!covered(2, "helm_m40", |_| Some("true".into())));
    }

    #[test]
    fn real_equipment_changes_breath_on_equip_replace_and_remove() {
        let Ok(root) = std::env::var("GWE_TEST_ROOT") else {
            return;
        };
        let items = gwe_items::ItemRegistry::load(std::path::Path::new(&root));
        let Some(configs) = items.configs() else {
            return;
        };
        if items.get("helm_respirator").is_none() {
            return;
        }
        let kit = SharedEquipment::new(gwe_items::EquipmentDb::from_config(configs));
        let bag = gwe_lua_api::SharedInventory::default();
        let mut face = FaceCover::default();
        for (name, closed) in [
            ("helm_respirator", true),
            ("helm_hardhat", false),
            ("helm_m40", true),
        ] {
            bag.add(name, 1);
            kit.equip(&bag, name).unwrap();
            assert_eq!(face.check(&kit, &items), closed, "{name}");
        }
        kit.unequip_slot(&bag, 12).unwrap();
        assert!(!face.check(&kit, &items));
    }
}
