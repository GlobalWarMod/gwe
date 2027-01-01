use std::collections::{HashMap, HashSet};
use std::sync::mpsc::{self, Receiver, SyncSender, TryRecvError};

use glam::{Mat4, Quat, Vec3};
use gwe_anim::{
    AnimClipSet, AnimLibrary, AnimState, LayerPoseView, LayeredPoseView, LayeredScratch, Skeleton,
    SAMPLE_FPS,
};
use gwe_assets::AssetRoot;
use gwe_configs::ConfigDb;
use gwe_render::{Camera, Renderer, SkinnedMaterial, SkinnedMesh, ViewId, WorldTexture};

use crate::npc::preview_weapon::{Grip, LiveWeapon};
use crate::npc::weapon_arms::WeaponArms;
use crate::player::CAPSULE_CENTER;
use crate::world_view::WorldView;

#[derive(Clone, Copy)]
struct Equipped {
    stock: Option<stock::StockContact>,
    grip: Grip,
    magazine: Option<Vec3>,
    single_handed: bool,
    compact: bool,
    mask: u64,
    slot: usize,
}

const MAX_PENDING: usize = 8;
// Bit 63 is reserved for the optional face part.
const END_BIT: usize = 63;

struct Upload {
    section: String,
    path: String,
    equipped: Equipped,
    parts: std::vec::IntoIter<(SkinnedMesh, WorldTexture)>,
}

struct Loader {
    requests: SyncSender<String>,
    results: Receiver<(String, Result<Upload, String>)>,
    // A section counts against the limit until its GPU upload finishes.
    pending: HashSet<String>,
}

impl Loader {
    fn start(root: AssetRoot, skeleton: Skeleton) -> std::io::Result<Self> {
        let (requests, jobs) = mpsc::sync_channel::<String>(MAX_PENDING);
        let (results, completed) = mpsc::sync_channel(MAX_PENDING);
        std::thread::Builder::new()
            .name("gwe-npc-weapons".into())
            .spawn(move || {
                let mut config = None;
                while let Ok(section) = jobs.recv() {
                    let _z = gwe_profiler::zone!("npc/weapon_load");
                    let config = config.get_or_insert_with(|| ConfigDb::load(root.root_path()));
                    let result =
                        LiveWeapon::load(&root, &skeleton, config, &section).map(|weapon| {
                            let value = |key| config.value(&section, key).map(str::trim);
                            let stock = stock::StockContact::from_weapon(
                                config,
                                &section,
                                &weapon.parts,
                                weapon.grip.offset,
                                weapon.attached_stock,
                            );
                            Upload {
                                section: section.clone(),
                                path: weapon.path,
                                equipped: Equipped {
                                    stock,
                                    grip: weapon.grip,
                                    magazine: weapon.magazine,
                                    single_handed: stock.is_none() && matches!(
                                        value("single_handed"),
                                        Some("1" | "true" | "on")
                                    ),
                                    compact: stock.is_none() && value("kind") == Some("w_smg"),
                                    mask: 0,
                                    slot: match value("animation_slot") {
                                        _ if stock.is_some() => 2,
                                        _ if value("kind") == Some("w_smg") => 2,
                                        Some("1") => 1,
                                        Some("2") => 2,
                                        _ => 0,
                                    },
                                },
                                parts: weapon.parts.into_iter(),
                            }
                        });
                    if results.send((section, result)).is_err() {
                        break;
                    }
                }
            })?;
        Ok(Self {
            requests,
            results: completed,
            pending: HashSet::new(),
        })
    }

    fn request(&mut self, section: &str) {
        if self.pending.len() < MAX_PENDING && !self.pending.contains(section) {
            let section = section.to_owned();
            if self.requests.try_send(section.clone()).is_ok() {
                self.pending.insert(section);
            }
        }
    }
}

mod fingers;
mod stock;

pub(super) struct Weapons {
    support: Option<usize>,
    arms: Option<WeaponArms>,
    loader: Option<Loader>,
    upload: Option<Upload>,
    libraries: [AnimLibrary; 4],
    scratch: LayeredScratch,
    equipment: HashMap<String, Option<Equipped>>,
    first_bit: usize,
    next_bit: usize,
    palettes: Vec<Vec<Mat4>>,
    pub(super) inspect: bool,
    filter: Option<String>,
    slot_filter: Option<u32>,
    angle: f32,
    event: Option<String>,
    tracking: Option<(u64, u64)>,
    air_state: Option<(bool, bool)>,
    pub(super) capture: Option<String>,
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
            support: skeleton.find_bone("bip01_l_finger1"),
            arms: WeaponArms::new(skeleton),
            loader: Loader::start(root, skeleton.clone())
                .map_err(|e| log::warn!("live npc weapon loader: {e}"))
                .ok(),
            upload: None,
            equipment: HashMap::new(),
            first_bit: END_BIT,
            next_bit: END_BIT,
            palettes: Vec::new(),
            inspect: crate::world_view::live_npc_grip_enabled(),
            filter: std::env::var("GWE_LIVE_NPC_SECTION")
                .ok()
                .filter(|s| !s.is_empty()),
            slot_filter: std::env::var("GWE_LIVE_NPC_SLOT")
                .ok()
                .and_then(|slot| slot.parse().ok()),
            angle: std::env::var("GWE_LIVE_NPC_ANGLE")
                .ok()
                .and_then(|v| v.parse::<f32>().ok())
                .filter(|v| v.is_finite())
                .unwrap_or(0.0)
                .to_radians(),
            event: std::env::var("GWE_LIVE_NPC_EVENT")
                .ok()
                .filter(|s| matches!(s.as_str(), "reload" | "cover" | "wound" | "air")),
            tracking: None,
            air_state: None,
            capture: None,
            focus: None,
        })
    }

    pub(super) fn attach(&mut self, first_bit: usize) {
        self.first_bit = first_bit;
        self.next_bit = first_bit;
        self.equipment.clear();
        // Completed CPU data is independent of the renderer attachment.
        // Any partial upload owns bits from the previous attachment.
        if let (Some(loader), Some(upload)) = (&mut self.loader, self.upload.take()) {
            loader.pending.remove(&upload.section);
        }
    }

    fn request(&mut self, section: &str) {
        if self.next_bit < END_BIT && !self.equipment.contains_key(section) {
            if let Some(loader) = &mut self.loader {
                loader.request(section);
            }
        }
    }

    // One surface upload per NPC update. Publish the selection mask only
    // after the section's final upload so actors never use half a model.
    pub(super) fn publish(&mut self, renderer: &mut Renderer) {
        let Some(loader) = &mut self.loader else {
            return;
        };
        if self.upload.is_none() {
            match loader.results.try_recv() {
                Ok((_, Ok(upload))) => self.upload = Some(upload),
                Ok((section, Err(e))) => {
                    log::warn!("live npc weapon {section}: {e}");
                    loader.pending.remove(&section);
                    self.equipment.insert(section, None);
                    return;
                }
                Err(TryRecvError::Empty) => return,
                Err(TryRecvError::Disconnected) => {
                    log::warn!("live npc weapon loader stopped");
                    self.loader = None;
                    return;
                }
            }
        }
        let upload = self.upload.as_mut().expect("completed weapon load");
        if upload.parts.len() > END_BIT.saturating_sub(self.next_bit) {
            // Reserve enough bits for the complete model before the first upload.
            upload.equipped.mask = 0;
        } else if self.next_bit < END_BIT {
            let _z = gwe_profiler::zone!("npc/weapon_publish");
            let (mesh, texture) = upload.parts.next().expect("nonempty weapon surfaces");
            // Register the new part before the crowd submits its replacement batch.
            let bit = 1u64 << self.next_bit;
            let result = renderer.set_skinned_batch(&[]).and_then(|()| {
                renderer.add_skinned_part(bit, &mesh, &texture, SkinnedMaterial::opaque())
            });
            match result {
                Ok(()) => {
                    upload.equipped.mask |= bit;
                    self.next_bit += 1;
                }
                Err(e) => {
                    log::warn!("live npc weapon {} surface: {e}", upload.section);
                    upload.equipped.mask = 0;
                    upload.parts = Vec::new().into_iter();
                }
            }
            if self.next_bit < END_BIT && !upload.parts.as_slice().is_empty() {
                return;
            }
        }
        let upload = self.upload.take().expect("finished weapon upload");
        loader.pending.remove(&upload.section);
        let equipped = (upload.equipped.mask != 0).then(|| {
            log::info!("live npc weapon {}: {}", upload.section, upload.path);
            upload.equipped
        });
        self.equipment.insert(upload.section, equipped);
    }

    pub(super) fn camera(&mut self, world: &WorldView, eye: Vec3, renderer: &mut Renderer) -> bool {
        if self.first_bit >= END_BIT {
            return false;
        }
        let epoch = world.header().epoch;
        let air = self.event.as_deref() == Some("air");
        if self.focus.is_some_and(|(focus_epoch, identity)| {
            focus_epoch != epoch || !world.agents().iter().any(|a| (air || a.alive) && a.identity == identity)
        }) {
            self.focus = None;
            self.tracking = None;
            self.capture = None;
        }
        let reload = self.event.as_deref() == Some("reload");
        let wound = self.event.as_deref() == Some("wound");
        let active = |a: &crate::world_view::AgentView| {
            if air {
                true
            } else if wound {
                a.downed
            } else if reload {
                a.reload_window.is_some()
            } else {
                a.cover_pose.is_some()
            }
        };
        let Some((_, _, _, agent, section)) = world
            .agents()
            .iter()
            .filter_map(|agent| {
                if (!air && !agent.alive) || self.slot_filter.is_some_and(|slot| slot != agent.index) {
                    return None;
                }
                // Detached combat fixtures have no ALife weapon assignment.
                // Keep following the same actor through the exit blend.
                let section = match world.npc_weapon_section(agent.index as usize) {
                    Some(section) => section,
                    None if air => "",
                    None if self.event.as_deref() == Some("cover")
                        && (active(agent) || self.focus == Some((epoch, agent.identity))) => "",
                    None => return None,
                };
                if self
                    .filter
                    .as_deref()
                    .is_some_and(|wanted| wanted != section)
                    || (!air && !agent.grounded)
                    || agent.swimming
                    || !capsule(agent.pair.curr.position).is_finite()
                    || !section.is_empty() && match self.equipment.get(section) {
                        Some(item) => item.is_none(),
                        None => self.next_bit >= END_BIT || self.loader.is_none(),
                    }
                {
                    return None;
                }
                let priority = if self.event.is_some() {
                    if self.tracking.is_some() && self.focus != Some((epoch, agent.identity)) {
                        return None;
                    }
                    match (
                        active(agent),
                        self.equipment.get(section).is_some_and(Option::is_some),
                    ) {
                        (true, true) => 0,
                        (true, false) => 1,
                        _ => 2,
                    }
                } else if agent.cover_pose.is_some() {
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
        if !section.is_empty() {
            self.request(section);
            if !self.equipment.get(section).is_some_and(Option::is_some) {
                return false;
            }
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
        let cover = self.event.as_deref() == Some("cover");
        let height = if wound && agent.downed { 0.32 } else if cover { 0.85 } else { 1.15 };
        let target = center + Vec3::Y * (height - CAPSULE_CENTER);
        let yaw = agent
            .cover_pose
            .map_or(agent.pair.curr.yaw, |pose| pose.yaw);
        let offset =
            Mat4::from_rotation_y(yaw + self.angle).transform_vector3(Vec3::new(1.7, 0.30, 1.45))
                * if cover { 1.55 } else { 1.0 };
        primary.camera = if air {
            Camera::look_at(Vec3::new(1.6, 3.2, -6.9), Vec3::new(1.6, 2.4, 1.15), 40.)
        } else {
            Camera::look_at(target + offset, target, 40.0)
        };
        let tick = agent.pair.curr.tick;
        let identity = Some((epoch, agent.identity));
        if let Some(kind) = &self.event {
            let on = active(agent);
            if on && self.tracking.is_none() {
                let start = if air { 0 } else if cover {
                    agent.cover_pose.map_or(tick, |pose| pose.since_tick)
                } else if reload {
                    agent.reload_window.map_or(tick, |(start, _)| start)
                } else {
                    tick
                };
                self.tracking = Some((start, tick));
            }
            if let Some((start, next)) = &mut self.tracking {
                let state = (agent.grounded, agent.alive);
                let changed = air && self.air_state.replace(state) != Some(state);
                if (changed || tick >= *next) && tick.saturating_sub(*start) <= (if air { 410 } else { 144 }) {
                    let elapsed = tick.saturating_sub(*start);
                    self.capture = Some(format!("{kind}-{}-{elapsed:03}", agent.index));
                    log::info!("grip sequence {kind} tick={tick} elapsed={elapsed} slot={} weapon={section} yaw={yaw} center={center:?} generation={} shot={:?} reload={:?} cover={:?}", agent.index, agent.identity.1, agent.last_shot_tick, agent.reload_window, agent.cover_pose);
                    if air {
                        log::info!("npc air tick={tick} id={:?} y={} grounded={} since={:?} alive={} death_age={}",
                            agent.identity, agent.pair.curr.position.y, agent.grounded, agent.air_since_tick,
                            agent.alive, agent.death_age);
                    }
                    *next = tick + if air { 12 } else if elapsed < 12 { 3 } else { 9 };
                }
            }
        }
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

    pub(super) fn prepare(&mut self, world: Option<&WorldView>, selected: &[usize]) {
        for section in selected
            .iter()
            .filter_map(|&slot| world?.npc_weapon_section(slot))
        {
            self.request(section);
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

    // The animation history uses the shared library. Adjust the drawing pose
    // before sampling so stance corrections see the same clip times.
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
            let equipped = !std::ptr::eq(library, fallback);
            if equipped {
                retime_reload(view, fallback, library);
            }
            // The async mesh loader can finish halfway through a hit.
            // Apply the same envelope on both sides of that boundary.
            if view.additive > 0.0 {
                if let Some(world) = world {
                    let window = world.agent(slot).and_then(|a| a.reload_window);
                    reconcile_flinch(view, window, world.header().tick, library);
                }
            }
            if equipped {
                if view.replace_weight == 0.0
                    && (view.additive == 0.0 || view.additive_clip == AnimState::Hit)
                    && reload_pose_weight(view) == 0.0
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
        view: Option<&LayeredPoseView>,
    ) {
        let palette = &mut self.palettes[index];
        palette.clear();
        palette.extend_from_slice(pose);
        let mut matrix = Mat4::IDENTITY;
        let mut mag_shift = Vec3::ZERO;
        if let Some((world, equipped)) = world.and_then(|world| {
            let section = world.npc_weapon_section(slot)?;
            if world.agent(slot)?.downed {
                return None;
            }
            Some((world, self.equipment.get(section).copied().flatten()?))
        }) {
            let agent = world.agent(slot);
            let reload = view.map_or_else(
                || {
                    if agent.is_some_and(|a| a.reload_window.is_some()) {
                        1.0
                    } else {
                        0.0
                    }
                },
                reload_pose_weight,
            );
            let mut clearance = 0.0;
            if !equipped.single_handed
                && agent.is_some_and(|a| a.alive && !a.swimming)
                && (reload > 0.0 || view.is_none())
            {
                if let Some(arms) = &self.arms {
                    clearance = arms.clear_head(skeleton, palette);
                }
            }
            let transform = if equipped.single_handed || reload >= 1.0 {
                equipped.grip.transform(skeleton, palette, true)
            } else {
                let ready = equipped.grip.transform(skeleton, palette, false);
                if reload > 0.0 && ready.is_finite() {
                    let releasing = equipped.grip.transform(skeleton, palette, true);
                    if releasing.is_finite() {
                        blend_grip(ready, releasing, reload)
                    } else {
                        ready
                    }
                } else {
                    ready
                }
            };
            if transform.is_finite() {
                matrix = transform;
                if let Some(arms) = &self.arms {
                    matrix = arms.level_raised_reload(skeleton, palette, matrix, clearance * reload);
                }
                selection.1 |= equipped.mask;
                if reload > 0.0 {
                    if let (Some(anchor), Some(joint), Some((start, end))) = (
                        equipped.magazine,
                        self.support,
                        agent.and_then(|a| a.reload_window),
                    ) {
                        let phase = (world.header().tick.saturating_sub(start) as f32
                            + world.header().alpha
                            - 1.0)
                            / end.saturating_sub(start).max(1) as f32;
                        let palm = (palette[joint] * skeleton.bind_global(joint))
                            .w_axis
                            .truncate();
                        mag_shift = magazine_shift(phase, reload, matrix, anchor, palm);
                    }
                }
                // Compact weapons have no long fore-end. Keep the support
                // hand on the magazine well even in a rifle-sized cover pose.
                if equipped.compact && !equipped.single_handed && reload < 1.0 {
                    if let (Some(arms), Some(anchor), Some(joint)) =
                        (&self.arms, equipped.magazine, self.support)
                    {
                        let finger = (palette[joint] * skeleton.bind_global(joint)).w_axis.truncate();
                        let target = matrix.transform_point3(anchor - Vec3::Y * 0.025);
                        let shift = (target - finger).clamp_length_max(0.35) * (1.0 - reload);
                        let joints = arms.left.positions(skeleton, palette);
                        if let Some(fix) = crate::npc::weapon_arms::arm_correction(joints, shift) {
                            arms.left.apply(palette, fix, Mat4::from_translation(shift));
                        }
                    }
                }
                if let Some(agent) =
                    agent.filter(|a| a.alive && !a.swimming && reload == 0.0 && equipped.slot != 0 && clearance == 0.0)
                {
                    // The grip references finger joints, so adjust digits only after attachment.
                    fingers::apply(skeleton, palette, pose, equipped.slot == 1);
                    if agent.aiming && agent.grounded && !equipped.single_handed {
                        if let (Some(arms), Some(contact)) = (&self.arms, equipped.stock) {
                            matrix = arms.apply(contact, skeleton, palette, matrix);
                        }
                    }
                }
            }
        }
        palette.push(matrix);
        palette.push(Mat4::from_translation(mag_shift) * matrix);
    }

    pub(super) fn palette(&self, index: usize) -> &[Mat4] {
        &self.palettes[index]
    }
}

// A static hit FX replaces the upper state while the simulation keeps
// reloading. Retain the timed hand motion under the flinch, even on first sight.
pub(super) fn reconcile_flinch(
    view: &mut LayeredPoseView,
    window: Option<(u64, u64)>,
    tick: u64,
    lib: &AnimLibrary,
) {
    if view.additive_clip != AnimState::Hit || view.additive <= 0.0 {
        return;
    }
    view.additive *= 0.18;
    if let Some((start, end)) = window.filter(|&(start, end)| start <= tick && tick < end) {
        let phase = (tick - start) as f32 / (end - start) as f32;
        view.upper = LayerPoseView {
            clip: AnimState::Reload,
            time: phase * (lib.clip(AnimState::Reload).duration - 1.0 / SAMPLE_FPS).max(0.0),
            holds: true,
            ..Default::default()
        };
        view.replace_weight = 1.0;
    }
}

pub(super) fn retime_reload(view: &mut LayeredPoseView, from: &AnimLibrary, to: &AnimLibrary) {
    let end = |library: &AnimLibrary| {
        (library.clip(AnimState::Reload).duration - 1.0 / SAMPLE_FPS).max(0.0)
    };
    let retime = |time: f32| {
        let from_end = end(from);
        if from_end > 0.0 {
            (time / from_end).clamp(0.0, 1.0) * end(to)
        } else {
            0.0
        }
    };
    for layer in [&mut view.base, &mut view.upper] {
        if layer.clip == AnimState::Reload {
            layer.time = retime(layer.time);
        }
        if layer.fade_clip == Some(AnimState::Reload) {
            layer.fade_time = retime(layer.fade_time);
        }
    }
}

pub(super) fn reload_pose_weight(view: &LayeredPoseView) -> f32 {
    let layer_weight = |layer: &LayerPoseView| {
        let fade = if layer.fade_clip.is_some() {
            layer.fade
        } else {
            0.0
        };
        let mut weight = if layer.clip == AnimState::Reload {
            1.0 - fade
        } else {
            0.0
        };
        if layer.fade_clip == Some(AnimState::Reload) {
            weight += fade;
        }
        weight
    };
    let upper = view.replace_weight.clamp(0.0, 1.0);
    layer_weight(&view.base) * (1.0 - upper) + layer_weight(&view.upper) * upper
}

fn blend_grip(ready: Mat4, reload: Mat4, weight: f32) -> Mat4 {
    let ready_rotation = Quat::from_mat4(&ready).normalize();
    let reload_rotation = Quat::from_mat4(&reload).normalize();
    Mat4::from_rotation_translation(
        ready_rotation.slerp(reload_rotation, weight),
        ready
            .w_axis
            .truncate()
            .lerp(reload.w_axis.truncate(), weight),
    )
}

fn capsule(position: gwe_physics::Vec3) -> Vec3 {
    Vec3::from_array(position.to_array())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn pending_budget_includes_work_already_taken_by_the_worker() {
        let (requests, jobs) = mpsc::sync_channel(MAX_PENDING);
        let (_completed, results) = mpsc::sync_channel(MAX_PENDING);
        let mut loader = Loader {
            requests,
            results,
            pending: HashSet::new(),
        };
        loader.request("wpn_rifle");
        assert_eq!(jobs.try_recv().unwrap(), "wpn_rifle");
        loader.request("wpn_rifle");
        assert!(jobs.try_recv().is_err());

        for index in 1..MAX_PENDING {
            let section = format!("wpn_{index}");
            loader.request(&section);
            assert_eq!(jobs.try_recv().unwrap(), section);
        }
        loader.request("wpn_next");
        assert_eq!(loader.pending.len(), MAX_PENDING);
        assert!(jobs.try_recv().is_err());

        loader.pending.remove("wpn_rifle");
        loader.request("wpn_next");
        assert_eq!(jobs.try_recv().unwrap(), "wpn_next");
    }

    #[test]
    fn full_or_closed_request_channel_leaves_section_unqueued() {
        let (requests, jobs) = mpsc::sync_channel(1);
        let (_completed, results) = mpsc::sync_channel(MAX_PENDING);
        let mut loader = Loader {
            requests,
            results,
            pending: HashSet::new(),
        };
        loader.requests.try_send("wpn_other".into()).unwrap();
        loader.request("wpn_rifle");
        assert!(loader.pending.is_empty());

        drop(jobs);
        loader.request("wpn_rifle");
        assert!(loader.pending.is_empty());
    }

    #[test]
    #[ignore = "requires installed NPC and rifle assets"]
    fn worker_returns_a_textured_rifle_and_reports_invalid_sections() {
        let root = AssetRoot::open(std::env::var("GWE_TEST_ROOT").unwrap()).unwrap();
        let bytes = root
            .read("meshes/actors/stalker_hero/stalker_hero_1.ogf")
            .unwrap();
        let ogf = gwe_assets_xray::ogf::OgfFile::parse(&bytes).unwrap();
        let skeleton = Skeleton::from_ogf(&ogf).unwrap();
        let bone_count = skeleton.bone_count();
        let mut loader = Loader::start(root, skeleton).unwrap();

        loader.request("wpn_gwe_test_unknown");
        loader.request("wpn_ak74_isg");
        let (section, result) = loader
            .results
            .recv_timeout(Duration::from_secs(30))
            .unwrap();
        assert_eq!(section, "wpn_gwe_test_unknown");
        assert!(result.is_err());

        let (section, result) = loader
            .results
            .recv_timeout(Duration::from_secs(30))
            .unwrap();
        assert_eq!(section, "wpn_ak74_isg");
        let upload = result.unwrap();
        assert_eq!(upload.equipped.mask, 0);
        assert_eq!(upload.equipped.slot, 2);
        let parts = upload.parts.as_slice();
        assert!(!parts.is_empty());
        for (mesh, texture) in parts {
            assert_eq!(mesh.bone_count as usize, bone_count + 2);
            assert!(!texture.data.is_empty());
        }
    }
}

// Keep the lip aligned with the well during extraction and insertion.
// The middle of the action follows the animated support hand.
fn magazine_shift(phase: f32, weight: f32, gun: Mat4, center: Vec3, palm: Vec3) -> Vec3 {
    let edge = |lo: f32, hi: f32| {
        let t = ((phase.min(1.0 - phase) - lo) / (hi - lo)).clamp(0., 1.);
        t * t * (3. - 2. * t)
    };
    let to_hand = palm - gun.transform_point3(center);
    if !to_hand.is_finite() || !(0.0..1.0).contains(&phase) {
        return Vec3::ZERO;
    }
    let clear = gun.transform_vector3(-Vec3::Y) * 0.11;
    clear.lerp(to_hand.clamp_length_max(0.65), edge(0.24, 0.35)) * edge(0.13, 0.24) * weight
}

#[test]
fn magazine_shift_returns_to_well_and_never_uses_an_invalid_hand() {
    let shift = |p, w, hand| magazine_shift(p, w, Mat4::IDENTITY, Vec3::ZERO, hand);
    for p in [0., 0.1, 0.9, 1.] {
        assert_eq!(shift(p, 1., Vec3::X), Vec3::ZERO);
    }
    assert_eq!(shift(0.5, 1., Vec3::X * 0.4), Vec3::X * 0.4);
    assert_eq!(shift(0.5, 0., Vec3::X), Vec3::ZERO);
    assert_eq!(shift(0.5, 1., Vec3::NAN), Vec3::ZERO);
}
