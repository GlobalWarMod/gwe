use super::{config, AssetRoot, BodyApp, BodyModel, Renderer};
use gwe_lua_api::SharedEquipment;
use std::thread::JoinHandle;

type Prepared = Result<(BodyModel, config::ResolvedVisual), String>;

#[derive(Default)]
pub(super) struct Outfit {
    revision: Option<u64>,
    desired: Option<String>,
    attempted: Option<String>,
    applied: Option<String>,
    pending: Option<JoinHandle<Prepared>>,
}

impl Outfit {
    fn observe(&mut self, revision: u64, read: impl FnOnce() -> Option<String>) {
        if self.revision != Some(revision) {
            let desired = read();
            if desired != self.desired && self.pending.is_none() {
                self.attempted.clone_from(&self.applied);
            }
            self.desired = desired;
            self.revision = Some(revision);
        }
    }

    fn observe_equipment(&mut self, equipment: &SharedEquipment) {
        self.observe(equipment.revision(), || {
            equipment
                .equipped()
                .into_iter()
                .find(|item| item.slot == gwe_items::OUTFIT_SLOT)
                .map(|item| item.section)
        });
    }

    fn needs_load(&self) -> bool {
        self.pending.is_none() && self.desired != self.applied && self.desired != self.attempted
    }
}

impl BodyApp {
    /// Keep the last working body until the new suit is decoded. One worker
    /// per rig at most, including during rapid equip/unequip or save restore.
    pub fn sync_outfit(
        &mut self,
        renderer: &mut Renderer,
        root: &str,
        equipment: &SharedEquipment,
    ) {
        if self.source == "--body-visual" {
            return;
        }
        let state = &mut self.outfit;
        state.observe_equipment(equipment);
        if state.pending.as_ref().is_some_and(JoinHandle::is_finished) {
            let ready = state
                .pending
                .take()
                .unwrap()
                .join()
                .unwrap_or_else(|_| Err("body worker panicked".into()));
            if state.desired == state.attempted {
                match ready {
                    Ok((model, resolved)) => {
                        let mut next =
                            Self::from_model(model, resolved, self.mask_preset, self.cast_shadow);
                        next.visible = self.visible;
                        if let Err(e) = next.attach(renderer) {
                            log::warn!("body outfit upload: {e}");
                            if let Err(e) = self.attach(renderer) {
                                log::warn!("body outfit rollback: {e}");
                            }
                        } else {
                            state.applied.clone_from(&state.desired);
                            next.outfit = std::mem::take(&mut self.outfit);
                            *self = next;
                        }
                    }
                    Err(e) => log::warn!("body outfit: {e}"),
                }
                return;
            }
            // Discarded worker results never changed the visible body.
            state.attempted.clone_from(&state.applied);
        }
        if state.needs_load() {
            let root = root.to_owned();
            let section = state.desired.clone();
            let preset = self.mask_preset;
            let cut_caps = self.model.cut_caps;
            state.attempted.clone_from(&state.desired);
            match std::thread::Builder::new()
                .name("gwe-body-outfit".into())
                .spawn(move || prepare(&root, section.as_deref(), preset, cut_caps))
            {
                Ok(worker) => state.pending = Some(worker),
                Err(e) => log::warn!("body outfit worker: {e}"),
            }
        }
    }
}

fn prepare(root: &str, section: Option<&str>, preset: super::MaskPreset, cut_caps: bool) -> Prepared {
    let assets = AssetRoot::open(root).map_err(|e| e.to_string())?;
    let resolved = config::resolve_visual(&assets, None, section)?;
    let model = BodyModel::load_in_with_caps(&assets, &resolved.relative, &preset.mask(), cut_caps)?;
    Ok((model, resolved))
}

#[test]
#[ignore = "requires GWE_TEST_ROOT with outfit configs and actor meshes"]
fn real_equipment_changes_restore_actor_and_keep_upper_body_out_of_view() {
    let root = std::env::var("GWE_TEST_ROOT").unwrap();
    let equipment = SharedEquipment::load_configs(std::path::Path::new(&root));
    let bag = gwe_lua_api::SharedInventory::empty();
    let suit = "novice_outfit";
    bag.add(suit, 1);
    let mut state = Outfit::default();
    let preset = super::MaskPreset::Lower;
    let base = prepare(&root, None, preset, false).unwrap().1.relative;
    equipment.equip(&bag, suit).unwrap();
    state.observe_equipment(&equipment);
    assert!(state.needs_load());
    assert_eq!(state.desired.as_deref(), Some(suit));
    assert_eq!(bag.count(suit), 0);
    let (model, visual) = prepare(&root, state.desired.as_deref(), preset, false).unwrap();
    assert!(visual.source.contains(suit));
    assert_ne!(base, visual.relative);
    let mask = preset.mask();
    assert!(!model.mesh.indices.is_empty());
    for tri in model.mesh.indices.chunks_exact(3) {
        let visible = tri
            .iter()
            .filter(|&&i| {
                let v = &model.mesh.vertices[i as usize];
                mask.is_visible_bone(model.skeleton.bone_name(super::mask::dominant_bone(v)))
            })
            .count();
        assert!(
            visible >= 2,
            "upper-body triangle leaked into first person: {tri:?}"
        );
    }
    state.applied.clone_from(&state.desired);
    state.attempted.clone_from(&state.desired);
    equipment
        .unequip_slot(&bag, gwe_items::OUTFIT_SLOT)
        .unwrap();
    state.observe_equipment(&equipment);
    assert!(state.needs_load());
    assert_eq!(bag.count(suit), 1);
    assert_eq!(
        prepare(&root, state.desired.as_deref(), preset, false)
            .unwrap()
            .1
            .relative,
        base
    );
}

#[test]
fn outfit_revisions_coalesce_and_restore_actor() {
    let mut state = Outfit::default();
    state.observe(0, || None);
    assert!(!state.needs_load());
    state.observe(1, || Some("novice_outfit".into()));
    assert!(state.needs_load());
    state.attempted.clone_from(&state.desired);
    state.applied.clone_from(&state.desired);
    state.observe(1, || panic!("unchanged equipment must not allocate"));
    state.observe(2, || Some("novice_outfit".into()));
    assert!(!state.needs_load());
    state.observe(3, || None);
    assert!(state.needs_load());
    state.pending = Some(std::thread::spawn(|| Err("obsolete".into())));
    assert!(!state.needs_load());
    state.pending.take().unwrap().join().unwrap().err().unwrap();
    assert!(state.needs_load());
}

#[test]
fn cancelled_outfit_switch_keeps_the_current_model_without_reloading() {
    let mut state = Outfit::default();
    state.observe(1, || Some("novice_outfit".into()));
    state.attempted.clone_from(&state.desired);
    state.pending = Some(std::thread::spawn(|| Err("obsolete".into())));
    state.observe(2, || None);
    state.pending.take().unwrap().join().unwrap().err().unwrap();
    assert!(!state.needs_load());
    state.observe(3, || Some("novice_outfit".into()));
    assert!(state.needs_load());
}
