use std::collections::HashMap;

use glam::{Mat4, Vec3};
use gwe_anim::{AnimClipSet, AnimLibrary, AnimState, LayeredPoseView, LayeredScratch, Skeleton};
use gwe_assets::AssetRoot;
use gwe_configs::ConfigDb;
use gwe_render::{Camera, Renderer, SkinnedMaterial, ViewId};

use crate::npc::preview_weapon::{Grip, LiveWeapon};
use crate::player::CAPSULE_CENTER;
use crate::world_view::WorldView;

#[derive(Clone, Copy)]
struct Equipped {
    grip: Grip,
    single_handed: bool,
    mask: u64,
    slot: usize,
}

pub(super) struct Weapons {
    root: AssetRoot,
    config: Option<ConfigDb>,
    libraries: [AnimLibrary; 4],
    scratch: LayeredScratch,
    equipment: HashMap<String, Option<Equipped>>,
    // Bit 63 is reserved for the optional face part.
    first_bit: usize,
    next_bit: usize,
    palettes: Vec<Vec<Mat4>>,
    filter: Option<String>,
    focus: Option<(u64, (u32, u32))>,
}

impl Weapons {
    pub(super) fn new(root: AssetRoot, skeleton: &Skeleton) -> Result<Self, String> {
        let bytes = root
            .read("meshes/actors/stalker_animation.omf")
            .map_err(|e| e.to_string())?;
        let omf = gwe_assets_xray::OmfFile::parse(&bytes).map_err(|e| e.to_string())?;
        let library = |pistol: bool, ready: bool| -> Result<AnimLibrary, String> {
            let mut set = AnimClipSet::DEFAULT;
            for state in [AnimState::WalkAim, AnimState::RunAim] {
                set.set_candidates(
                    state,
                    if ready && pistol {
                        &["norm_torso_1_idle_0"]
                    } else if ready {
                        &["norm_torso_2_idle_0"]
                    } else if pistol {
                        &["norm_torso_1_aim_0"]
                    } else {
                        &["norm_torso_2_aim_0"]
                    },
                );
            }
            if !pistol {
                set.set_candidates(AnimState::Fire, &["norm_torso_2_attack_0"]);
                set.set_candidates(AnimState::Reload, &["norm_torso_2_reload_0"]);
            }
            let mut library =
                AnimLibrary::from_omf_with(&omf, skeleton, &set).map_err(|e| e.to_string())?;
            library.load_directions(&omf, skeleton);
            Ok(library)
        };
        Ok(Self {
            libraries: [
                library(true, false)?,
                library(false, false)?,
                library(true, true)?,
                library(false, true)?,
            ],
            scratch: LayeredScratch::default(),
            root,
            config: None,
            equipment: HashMap::new(),
            first_bit: 63,
            next_bit: 63,
            palettes: Vec::new(),
            filter: std::env::var("GWE_LIVE_NPC_SECTION")
                .ok()
                .filter(|s| !s.is_empty()),
            focus: None,
        })
    }

    pub(super) fn attach(&mut self, first_bit: usize) {
        self.first_bit = first_bit;
        self.next_bit = first_bit;
        self.equipment.clear();
    }

    fn equip(&mut self, section: &str, skeleton: &Skeleton, renderer: &mut Renderer) {
        if self.equipment.contains_key(section) || self.next_bit >= 63 {
            return;
        }
        let config = self
            .config
            .get_or_insert_with(|| ConfigDb::load(self.root.root_path()));
        let equipped = match LiveWeapon::load(&self.root, skeleton, config, section) {
            Ok(weapon) => {
                let mut mask = 0;
                // New crowd parts must be registered before publishing the replacement batch.
                if renderer.set_skinned_batch(&[]).is_ok() {
                    for (mesh, texture) in &weapon.parts {
                        if self.next_bit == 63 {
                            break;
                        }
                        let bit = 1u64 << self.next_bit;
                        match renderer.add_skinned_part(
                            bit,
                            mesh,
                            texture,
                            SkinnedMaterial::opaque(),
                        ) {
                            Ok(()) => {
                                mask |= bit;
                                self.next_bit += 1;
                            }
                            Err(e) => log::warn!("live npc weapon {section} surface: {e}"),
                        }
                    }
                }
                (mask != 0).then(|| {
                    log::info!("live npc weapon {section}: {}", weapon.path);
                    Equipped {
                        slot: match config.value(section, "animation_slot").map(str::trim) {
                            Some("1") => 1,
                            Some("2") => 2,
                            _ => 0,
                        },
                        grip: weapon.grip,
                        single_handed: matches!(
                            config.value(section, "single_handed").map(str::trim),
                            Some("1" | "true" | "on")
                        ),
                        mask,
                    }
                })
            }
            Err(e) => {
                log::warn!("live npc weapon {section}: {e}");
                None
            }
        };
        self.equipment.insert(section.to_owned(), equipped);
    }

    pub(super) fn camera(
        &mut self,
        world: &WorldView,
        eye: Vec3,
        skeleton: &Skeleton,
        renderer: &mut Renderer,
    ) -> bool {
        if self.first_bit >= 63 {
            return false;
        }
        let epoch = world.header().epoch;
        let Some((_, _, _, agent, section)) = world
            .agents()
            .iter()
            .filter_map(|agent| {
                let section = world.npc_weapon_section(agent.index as usize)?;
                if self
                    .filter
                    .as_deref()
                    .is_some_and(|wanted| wanted != section)
                    || !agent.grounded
                    || agent.swimming
                    || !capsule(agent.pair.curr.position).is_finite()
                    || self.equipment.get(section).is_some_and(Option::is_none)
                {
                    return None;
                }
                let priority = if agent.cover_pose.is_some() {
                    0
                } else if agent.aiming {
                    1
                } else {
                    2
                };
                let current = self.focus == Some((epoch, agent.identity));
                let distance = capsule(agent.pair.curr.position).distance_squared(eye);
                Some((priority, !current, distance, agent, section))
            })
            .min_by(|a, b| a.0.cmp(&b.0).then(a.1.cmp(&b.1)).then(a.2.total_cmp(&b.2)))
        else {
            return false;
        };
        self.equip(section, skeleton, renderer);
        if !self.equipment.get(section).is_some_and(Option::is_some) {
            return false;
        }
        let Some(primary) = renderer
            .views_mut()
            .iter_mut()
            .find(|v| v.id == ViewId::PRIMARY)
        else {
            return false;
        };
        let alpha = if agent.history_reset {
            1.0
        } else {
            world.header().alpha
        };
        let center =
            capsule(agent.pair.prev.position).lerp(capsule(agent.pair.curr.position), alpha);
        let target = center + Vec3::Y * (1.15 - CAPSULE_CENTER);
        let yaw = agent
            .cover_pose
            .map_or(agent.pair.curr.yaw, |pose| pose.yaw);
        let offset = Mat4::from_rotation_y(yaw).transform_vector3(Vec3::new(1.7, 0.30, 1.45));
        primary.camera = Camera::look_at(target + offset, target, 40.0);
        let identity = Some((epoch, agent.identity));
        if self.focus != identity {
            self.focus = identity;
            log::info!(
                "live npc grip camera: slot={} entity={:?} weapon={section} aiming={} cover={:?}",
                agent.index,
                agent.identity,
                agent.aiming,
                agent.cover_pose.map(|pose| pose.profile)
            );
        }
        true
    }

    pub(super) fn prepare(
        &mut self,
        world: Option<&WorldView>,
        selected: &[usize],
        skeleton: &Skeleton,
        renderer: &mut Renderer,
    ) {
        for section in selected
            .iter()
            .filter_map(|&slot| world?.npc_weapon_section(slot))
        {
            self.equip(section, skeleton, renderer);
        }
        if self.palettes.len() < selected.len() {
            self.palettes.resize_with(selected.len(), Vec::new);
        }
    }

    pub(super) fn for_agent<'a>(
        &'a self,
        world: &WorldView,
        slot: usize,
        fallback: &'a AnimLibrary,
    ) -> &'a AnimLibrary {
        Self::library(
            &self.libraries,
            &self.equipment,
            Some(world),
            slot,
            fallback,
        )
    }

    fn library<'a>(
        libraries: &'a [AnimLibrary; 4],
        equipment: &HashMap<String, Option<Equipped>>,
        world: Option<&WorldView>,
        slot: usize,
        fallback: &'a AnimLibrary,
    ) -> &'a AnimLibrary {
        world
            .and_then(|w| w.npc_weapon_section(slot))
            .and_then(|section| equipment.get(section).copied().flatten())
            .and_then(|item| item.slot.checked_sub(1))
            .map_or(fallback, |index| {
                &libraries[index
                    + if world.and_then(|w| w.agent(slot)).is_some_and(|a| !a.aiming) {
                        2
                    } else {
                        0
                    }]
            })
    }

    // Pose caches are keyed by animation, not equipment. Recompose only in
    // diagnostic mode, before stance, cover and ragdoll corrections.
    pub(super) fn sample(
        &mut self,
        world: Option<&WorldView>,
        selected: &[usize],
        skeleton: &Skeleton,
        mask: &[f32],
        views: &mut [LayeredPoseView],
        out: &mut [Vec<Mat4>],
        fallback: &AnimLibrary,
    ) {
        for (i, &slot) in selected.iter().enumerate() {
            let library = Self::library(&self.libraries, &self.equipment, world, slot, fallback);
            let view = &mut views[i];
            if !std::ptr::eq(library, fallback)
                && view.replace_weight == 0.0
                && view.additive == 0.0
                && matches!(
                    view.base.clip,
                    AnimState::Idle | AnimState::Walk | AnimState::Run
                )
            {
                view.upper = view.base;
                view.upper.clip = AnimState::WalkAim;
                view.upper.direction = None;
                view.upper.fade_clip = None;
                view.replace_weight = 1.0;
            }
            self.scratch
                .sample_view_skinning(library, skeleton, &views[i], mask, &mut out[i]);
        }
    }

    pub(super) fn skin(
        &mut self,
        index: usize,
        slot: usize,
        selection: &mut (u64, u64),
        world: Option<&WorldView>,
        skeleton: &Skeleton,
        pose: &[Mat4],
    ) {
        let mut matrix = Mat4::IDENTITY;
        if let Some((world, equipped)) = world.and_then(|world| {
            let section = world.npc_weapon_section(slot)?;
            Some((world, self.equipment.get(section).copied().flatten()?))
        }) {
            let reload = world.agent(slot).and_then(|a| a.reload_window).is_some();
            let transform =
                equipped
                    .grip
                    .transform(skeleton, pose, reload || equipped.single_handed);
            if transform.is_finite() {
                matrix = transform;
                selection.1 |= equipped.mask;
            }
        }
        let palette = &mut self.palettes[index];
        palette.clear();
        palette.extend_from_slice(pose);
        palette.push(matrix);
    }

    pub(super) fn palette(&self, index: usize) -> &[Mat4] {
        &self.palettes[index]
    }
}

fn capsule(position: gwe_physics::Vec3) -> Vec3 {
    Vec3::from_array(position.to_array())
}
