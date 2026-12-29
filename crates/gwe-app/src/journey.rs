//! Offline level travel. Only a fully prepared world can replace the active scene.
use super::{
    cull::CullContext,
    items_app::ItemsApp,
    level::LevelAssets,
    player::PlayerSystem,
    save_app::SaveStore,
    sim_app::SimRuntime,
    transition_probe::{Destination, Tracker},
    world_barrier::{WorldId, WorldSwitch},
    Config, Renderer, ViewFocus,
};
use std::collections::HashMap;
use std::time::Instant;

pub struct Scene {
    pub renderer: Renderer,
    pub details: Option<super::details::DetailsSystem>,
    pub local: Option<Box<Local>>,
}
pub struct Local {
    sim: Option<SimRuntime>,
    player: PlayerSystem,
    tracker: Tracker,
    items: ItemsApp,
    cull: Option<CullContext>,
    focus: ViewFocus,
    bytes: usize,
}
impl Local {
    pub fn prepare(cfg: &Config, a: &mut LevelAssets, r: &Renderer) -> Result<Box<Self>, String> {
        let name = &a.level_name;
        let root = &cfg.root;
        let bytes = a.payload_bytes();
        let mut sim = if cfg.sim {
            let mut rt = SimRuntime::new_with_cform(
                root,
                name,
                cfg.sim_agents,
                cfg.sim_combat,
                a.collision.as_ref().map(|(m, b)| (m, *b)),
            )?;
            rt.sim
                .configure_campaign_clock(cfg.campaign_epoch_ms, cfg.campaign_scale)
                .map_err(|e| format!("{e:?}"))?;
            if cfg.projectile_speed != 0 && !rt.sim.set_shot_speed(cfg.projectile_speed) {
                return Err("invalid projectile speed".into());
            }
            Some(rt)
        } else {
            None
        };
        let pc = super::player::PlayerConfig::from_root(root);
        let focus = super::player::underground_focus(root, name).unwrap_or(a.focus);
        let player = match sim.as_mut() {
            Some(rt) => PlayerSystem::new_shared(
                &mut rt.sim.physics,
                pc,
                focus,
                rt.sim.foliage.clone(),
                a.water.clone(),
            )?,
            None => PlayerSystem::new_standalone_with_cform(
                root,
                name,
                pc,
                focus,
                a.water.clone(),
                a.collision.as_ref().map(|(m, _)| m),
            )?,
        };
        let tracker = Tracker::new(root, name).map_err(|e| e.to_string())?;
        let items = ItemsApp::install(
            root,
            Some(name),
            &a.static_visuals,
            a.registry.take(),
            a.spawn.take(),
        );
        let cull = CullContext::from_scene(Some(a), r.views(), Some(&items), cfg);
        Ok(Box::new(Self {
            sim,
            player,
            tracker,
            items,
            cull,
            focus: a.focus,
            bytes,
        }))
    }
}
pub struct Active<'a> {
    pub player: &'a mut Option<PlayerSystem>,
    pub sim: &'a mut Option<SimRuntime>,
    pub items: &'a mut Option<ItemsApp>,
    pub cull: &'a mut Option<CullContext>,
    pub focus: &'a mut Option<ViewFocus>,
    pub tracker: &'a mut Option<Tracker>,
    pub renderer: &'a mut Renderer,
    pub store: &'a mut SaveStore,
    pub world: WorldId,
    pub details: &'a mut Option<super::details::DetailsSystem>,
}
#[derive(Default)]
pub struct Journey {
    frozen: HashMap<String, Box<Local>>,
    pending: Option<(Destination, Instant, u64)>,
    installed: Option<u64>,
}
pub struct Mount(pub WorldId);
impl Mount {
    pub fn new() -> Self {
        Self(super::world_barrier::mount_world())
    }
}
impl Drop for Mount {
    fn drop(&mut self) {
        super::world_barrier::close_world(self.0);
    }
}
impl Journey {
    pub fn busy(&self) -> bool {
        self.pending.is_some()
    }
    pub fn poll(
        &mut self,
        loader: &mut super::neighbors::Neighbors,
        mut a: Active<'_>,
    ) -> Option<u64> {
        let epoch = super::world_barrier::world_epoch(a.world)?;
        // A save restore replaces the timeline. Never resurrect its old neighbors.
        if self
            .installed
            .replace(epoch)
            .is_some_and(|old| old != epoch)
        {
            self.pending = None;
            loader.request(None);
            if let Some(level) = a.store.level() {
                loader.rebase(level, Vec::new());
            }
            let retired = std::mem::take(&mut self.frozen);
            let _ = std::thread::Builder::new()
                .name("gwe-retire".into())
                .spawn(move || drop(retired));
            return None;
        }
        if let Some(dest) = a.tracker.as_mut()?.take_destination() {
            if self.pending.is_none() {
                self.pending = Some((dest, Instant::now(), epoch));
            }
        }
        let (dest, started, generation) = self.pending.as_ref()?;
        if *generation != epoch || started.elapsed().as_secs() > 60 || loader.failed(&dest.level) {
            log::warn!(
                "travel cancelled: stale or unavailable destination {}",
                dest.level
            );
            self.pending = None;
            loader.request(None);
            return None;
        }
        let Some(mut scene) = loader.take_staged(&dest.level) else {
            loader.request(Some(&dest.level));
            return None;
        };
        loader.request(None);
        let (dest, started, generation) = self.pending.take()?;
        let source = a.store.level()?.to_owned();
        let install = Instant::now();
        let result = self.install(&source, &dest, &mut scene, &mut a, generation);
        if let Ok(e) = result {
            self.installed = Some(e);
            loader.rebase(&dest.level, self.frozen.keys().cloned().collect());
            log::info!(
                "travel committed {} -> {} epoch={} install_ms={:.3} total_ms={:.3}",
                source,
                dest.level,
                e,
                install.elapsed().as_secs_f64() * 1000.,
                started.elapsed().as_secs_f64() * 1000.
            );
        } else {
            log::warn!("travel refused {} -> {}: {:?}", source, dest.level, result);
        }
        // Retiring a whole level can involve thousands of native handles.
        let _ = std::thread::Builder::new()
            .name("gwe-retire".into())
            .spawn(move || drop(scene));
        result.ok()
    }
    fn install(
        &mut self,
        source: &str,
        d: &Destination,
        scene: &mut Scene,
        a: &mut Active<'_>,
        generation: u64,
    ) -> Result<u64, String> {
        if self.frozen.len() >= 4 && !self.frozen.contains_key(&d.level) {
            return Err("offline level capacity exhausted".into());
        }
        let player = a.player.as_mut().ok_or("no local player")?;
        let items = a.items.as_mut().ok_or("no local inventory")?;
        let tracker = a.tracker.as_mut().ok_or("no active tracker")?;
        let focus = a.focus.as_mut().ok_or("no active scene")?;
        let mut guard = WorldSwitch::begin(a.world).map_err(|e| e.to_string())?;
        guard.drain().map_err(|e| e.to_string())?;
        let epoch = guard.to_epoch();
        guard
            .verify(generation, generation, guard.from_epoch())
            .map_err(|e| e.to_string())?;
        let returning = self.frozen.contains_key(&d.level);
        let mut next = self
            .frozen
            .remove(&d.level)
            .or_else(|| scene.local.take())
            .ok_or("missing staged world")?;
        let result = guard.commit(|| -> Result<(), String> {
            if next.sim.is_some() != a.sim.is_some() {
                return Err("incompatible simulation".into());
            }
            if let (Some(source), Some(target)) = (a.sim.as_ref(), next.sim.as_mut()) {
                target.sim.align_travel_clock(&source.sim)?;
            }
            next.player.arrive(
                next.sim.as_mut().map(|rt| &mut rt.sim.physics),
                d.position,
                d.angle,
            )?;
            let pos = next.player.controller.player.position;
            next.tracker.sample([pos.x, pos.y, pos.z]);
            a.renderer
                .exchange_level(&mut scene.renderer)
                .map_err(|e| e.to_string())?;
            std::mem::swap(a.details, &mut scene.details);
            std::mem::swap(player, &mut next.player);
            std::mem::swap(a.sim, &mut next.sim);
            if let Some(rt) = a.sim.as_mut() {
                rt.enter_epoch(epoch);
            }
            std::mem::swap(a.cull, &mut next.cull);
            std::mem::swap(tracker, &mut next.tracker);
            std::mem::swap(focus, &mut next.focus);
            items.swap_level(&mut next.items);
            std::mem::swap(&mut a.store.scene_bytes, &mut next.bytes);
            a.store.set_level(Some(&d.level));
            a.store.world_installed();
            Ok(())
        });
        match result {
            Ok(e) => {
                self.frozen.insert(source.to_owned(), next);
                Ok(e)
            }
            Err(e) => {
                if returning {
                    self.frozen.insert(d.level.clone(), next);
                } else {
                    scene.local = Some(next);
                }
                Err(format!("{e:?}"))
            }
        }
    }
}
