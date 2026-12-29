use super::{config, AssetRoot, BodyApp, BodyModel, Renderer};
use gwe_lua_api::SharedEquipment;
use std::thread::JoinHandle;

type Prepared = Result<(BodyModel, config::ResolvedVisual), String>;

#[derive(Default)]
pub(super) struct Outfit {
    revision: Option<u64>,
    desired: Option<String>,
    attempted: Option<String>,
    pending: Option<JoinHandle<Prepared>>,
}

impl Outfit {
    fn observe(&mut self, revision: u64, read: impl FnOnce() -> Option<String>) {
        if self.revision != Some(revision) {
            self.desired = read();
            self.revision = Some(revision);
        }
    }

    fn needs_load(&self) -> bool {
        self.pending.is_none() && self.desired != self.attempted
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
        state.observe(equipment.revision(), || {
            equipment
                .equipped()
                .into_iter()
                .find(|item| item.slot == gwe_items::OUTFIT_SLOT)
                .map(|item| item.section)
        });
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
                            next.outfit = std::mem::take(&mut self.outfit);
                            *self = next;
                        }
                    }
                    Err(e) => log::warn!("body outfit: {e}"),
                }
                return;
            }
        }
        if state.needs_load() {
            let root = root.to_owned();
            let section = state.desired.clone();
            let preset = self.mask_preset;
            state.attempted.clone_from(&state.desired);
            match std::thread::Builder::new()
                .name("gwe-body-outfit".into())
                .spawn(move || {
                    let assets = AssetRoot::open(&root).map_err(|e| e.to_string())?;
                    let resolved = config::resolve_visual(&assets, None, section.as_deref())?;
                    let model = BodyModel::load_in(&assets, &resolved.relative, &preset.mask())?;
                    Ok((model, resolved))
                }) {
                Ok(worker) => state.pending = Some(worker),
                Err(e) => log::warn!("body outfit worker: {e}"),
            }
        }
    }
}

#[test]
fn outfit_revisions_coalesce_and_restore_actor() {
    let mut state = Outfit::default();
    state.observe(0, || None);
    assert!(!state.needs_load());
    state.observe(1, || Some("novice_outfit".into()));
    assert!(state.needs_load());
    state.attempted.clone_from(&state.desired);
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
