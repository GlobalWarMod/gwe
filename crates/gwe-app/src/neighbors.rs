//! Resident direct destinations. Only the loader owns dormant scenes.
use super::{level, startup::Cancel, Device, Renderer, RendererConfig, RhiError};
use glam::Vec3;
use gwe_alife::{GameGraph, SpawnFile};
use std::{
    collections::HashMap,
    sync::{
        mpsc::{sync_channel, Receiver, SyncSender},
        Arc,
    },
    thread::JoinHandle,
};

type Gate = (String, Vec3);
use super::transition_probe::Tracker;
type Destinations = HashMap<String, Result<Tracker, String>>;
fn exits(
    root: &str,
    name: &str,
    prepare: bool,
    target: Option<&str>,
) -> Result<(Vec<Gate>, Destinations), String> {
    let path = std::path::Path::new(root).join("gamedata/spawns/all.spawn");
    let (graph, _) = GameGraph::load_from_spawn_file(&path).map_err(|e| e.to_string())?;
    let id = graph.level_by_name(name).ok_or("unknown level")?.id;
    let spawn = SpawnFile::load_all_spawn_file(&path).map_err(|e| e.to_string())?;
    let positions: HashMap<_, _> = spawn
        .objects
        .iter()
        .map(|o| (o.spawn_id, Vec3::from(o.position)))
        .collect();
    let mut out = vec![];
    for t in &spawn.transitions {
        if let Ok((src, dst)) = t.validate_graph(&graph) {
            if src == id && src != dst {
                if let Some(&v) = positions.get(&t.spawn_id) {
                    if v.is_finite() {
                        out.push((t.level.clone(), v));
                    }
                }
            }
        }
    }
    // Retain compact trigger data, never the full spawn, while waiting for upload credits.
    let mut trackers = Destinations::new();
    if prepare {
        for (level, _) in &out {
            if target.is_none_or(|n| n == level) {
                trackers.entry(level.clone()).or_insert_with(|| {
                    Tracker::from_spawn(&graph, &spawn, level).map_err(|e| e.to_string())
                });
            }
        }
    }
    Ok((out, trackers))
}
fn rank(gates: &[Gate], at: Vec3, mode: u8) -> Vec<String> {
    let mut dist = HashMap::<&str, f32>::new();
    for (name, pos) in gates {
        let d = pos.distance_squared(at);
        dist.entry(name).and_modify(|v| *v = v.min(d)).or_insert(d);
    }
    let mut names: Vec<_> = dist.into_iter().collect();
    names.sort_by(|a, b| a.1.total_cmp(&b.1).then(a.0.cmp(b.0)));
    names
        .into_iter()
        .take(match mode {
            0 => 0,
            1 => 1,
            _ => usize::MAX,
        })
        .map(|(n, _)| n.to_owned())
        .collect()
}
use super::journey::{Local, Scene};
type Resident = std::sync::Mutex<HashMap<String, Scene>>;
type Loading = Arc<std::sync::Mutex<Option<String>>>;
struct Job {
    loading: Loading,
    scenes: std::sync::Weak<Resident>,
    idle: Arc<std::sync::atomic::AtomicBool>,
    last: Vec3,
    cancel: Cancel,
    tx: SyncSender<Vec3>,
    thread: JoinHandle<()>,
    device: Arc<dyn Device>,
    mode: u8,
}
pub struct Neighbors {
    root: String,
    source: Option<String>,
    job: Option<Job>,
    opts: level::LoadOptions,
    config: Option<super::Config>,
    frozen: super::journey::Archive,
    target: Option<String>,
}
impl Neighbors {
    pub fn new(cfg: &super::Config, assets: Option<&level::LevelAssets>) -> Self {
        Self {
            root: cfg.root.clone(),
            frozen: Default::default(),
            config: cfg.level_transitions.then(|| cfg.clone()),
            target: None,
            source: assets.map(|a| a.level_name.clone()),
            job: None,
            opts: level::LoadOptions {
                statics: !cfg.no_statics,
                draw_colliders: cfg.draw_colliders,
                pbr: cfg.pbr,
                strict_geometry: cfg.strict_geom,
                prop_doors: cfg.level_transitions && cfg.moving_prop.is_some(),
                ..Default::default()
            },
        }
    }
    /// Hand off ownership only when a transition is authorized by gameplay.
    #[allow(dead_code)]
    pub fn take_staged(&self, name: &str) -> Option<Scene> {
        let job = self.job.as_ref()?;
        if job.cancel.cancelled() {
            return None;
        }
        job.scenes.upgrade()?.try_lock().ok()?.remove(name)
    }
    pub fn source_name(&self) -> Option<String> {
        self.source.clone()
    }
    pub fn ready(&self, name: &str) -> bool {
        self.job
            .as_ref()
            .and_then(|j| j.scenes.upgrade())
            .is_some_and(|m| m.try_lock().is_ok_and(|r| r.contains_key(name)))
    }
    pub fn failed(&self, name: &str) -> bool {
        self.target.as_deref() == Some(name)
            && self.job.as_ref().is_some_and(|job| {
                job.mode == 3
                    && !job.cancel.cancelled()
                    && (job.thread.is_finished()
                        || job.idle.load(std::sync::atomic::Ordering::Acquire)
                            && job
                                .scenes
                                .upgrade()
                                .is_some_and(|m| m.lock().unwrap().is_empty()))
            })
    }
    pub(super) fn invalidate(&mut self) {
        if let Some(job) = &self.job {
            job.cancel.cancel();
            let _ = job.tx.try_send(Vec3::ZERO);
        }
    }
    pub fn request(&mut self, target: Option<&str>) {
        if let (Some(n), Some(job)) = (target, &self.job) {
            if !job.cancel.cancelled()
                && !job.thread.is_finished()
                && job.loading.lock().unwrap().as_deref() == Some(n)
            {
                return;
            }
        }
        if self.target.as_deref() != target {
            self.invalidate();
            self.target = target.map(str::to_owned);
        }
    }
    pub fn rebase(&mut self, name: &str, frozen: super::journey::Archive) {
        self.frozen = frozen;
        self.invalidate();
        self.source = Some(name.to_owned());
    }
    pub fn frame(&mut self, mode: u8, pos: Vec3, device: &Arc<dyn Device>) {
        let mode = if self.target.is_some() { 3 } else { mode };
        let Some(source) = self.source.as_ref() else {
            return;
        };
        if let Some(job) = &mut self.job {
            if job.mode == mode && Arc::ptr_eq(&job.device, device) && !job.cancel.cancelled() {
                if job.idle.load(std::sync::atomic::Ordering::Acquire)
                    && (mode == 2 || pos.distance_squared(job.last) < 100.)
                {
                    return;
                }
                if job.tx.try_send(pos).is_ok() {
                    job.last = pos;
                }
                return;
            }
            job.cancel.cancel();
            let _ = job.tx.try_send(pos);
            if !job.thread.is_finished() {
                return;
            }
            self.job.take();
        }
        if mode == 0 {
            return;
        }
        let (root, name, gpu, opts) =
            (self.root.clone(), source.clone(), device.clone(), self.opts);
        let (tx, rx) = sync_channel(1);
        let cancel = Cancel::default();
        let stop = cancel.clone();
        let resident = Arc::new(Resident::default());
        let scenes = Arc::downgrade(&resident);
        let idle = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let waiting = idle.clone();
        let loading = Loading::default();
        let active = loading.clone();
        let cfg = self.config.clone();
        let frozen = self.frozen.clone();
        let target = self.target.clone();
        match std::thread::Builder::new()
            .name("gwe-neighbors".into())
            .spawn(move || {
                if let Err(e) = run(
                    root, name, mode, pos, gpu, opts, &stop, rx, resident, waiting, cfg, target,
                    frozen, active,
                ) {
                    if !stop.cancelled() {
                        log::warn!("neighbors: {e}")
                    }
                }
            }) {
            Ok(thread) => {
                self.job = Some(Job {
                    scenes,
                    loading,
                    idle,
                    last: pos,
                    cancel,
                    tx,
                    thread,
                    mode,
                    device: device.clone(),
                })
            }
            Err(e) => log::warn!("neighbors: {e}"),
        }
    }
}
impl Drop for Neighbors {
    fn drop(&mut self) {
        if let Some(job) = self.job.take() {
            job.cancel.cancel();
            drop(job.tx);
            let _ = job.thread.join();
        }
    }
}
fn run(
    root: String,
    name: String,
    mode: u8,
    mut at: Vec3,
    gpu: Arc<dyn Device>,
    opts: level::LoadOptions,
    stop: &Cancel,
    rx: Receiver<Vec3>,
    resident: Arc<Resident>,
    idle: Arc<std::sync::atomic::AtomicBool>,
    cfg: Option<super::Config>,
    target: Option<String>,
    frozen: super::journey::Archive,
    loading: Loading,
) -> Result<(), String> {
    let (mut gates, trackers) = exits(&root, &name, cfg.is_some(), target.as_deref())?;
    if let Some(n) = target {
        gates.retain(|(k, _)| *k == n);
    }
    let budget = super::startup::mib("GWE_NEIGHBOR_MIB", if mode == 2 { 4096 } else { 1536 })?;
    let quota = super::startup::mib("GWE_ATLAS_UPLOAD_MIB", 2)?.clamp(1 << 20, 64 << 20);
    // A speculative world must not flood the active simulation's Rayon queue.
    // Reuse a small pool for all neighbours. Explicit requests retain the
    // normal throughput path. Pool creation failure keeps loading functional.
    let preparation = if mode == 2 && cfg.as_ref().is_some_and(|c| c.sim && c.sim_agents >= 32_768) {
        let width = std::thread::available_parallelism()
            .map_or(1, |n| (n.get() / 6).clamp(1, 4));
        rayon::ThreadPoolBuilder::new().num_threads(width)
            .thread_name(|i| format!("gwe-neighbor-{i}")).build().ok()
    } else {
        None
    };
    let mut ready = HashMap::<String, usize>::new();
    let mut failed = std::collections::HashSet::new();
    log::info!(
        "neighbors: {name} mode={mode} targets={:?}",
        rank(&gates, at, mode)
    );
    if gates.is_empty() {
        return Ok(());
    }

    loop {
        stop.check()?;
        let order = rank(&gates, at, mode);
        if mode == 1 {
            ready.retain(|n, _| order.contains(n));
            resident.lock().unwrap().retain(|n, _| order.contains(n));
        }
        let Some(n) = order
            .into_iter()
            .find(|k| !ready.contains_key(k) && !failed.contains(k))
        else {
            *loading.lock().unwrap() = None;
            idle.store(true, std::sync::atomic::Ordering::Release);
            while let Ok(p) = rx.recv() {
                stop.check()?;
                if mode == 1 {
                    idle.store(false, std::sync::atomic::Ordering::Release);
                    at = p;
                    break;
                }
            }
            continue;
        };
        *loading.lock().unwrap() = Some(n.clone());
        let start = std::time::Instant::now();
        let build = || -> Result<_, String> {
            let mut data = level::load_background_options(&root, &n, stop, opts)?;
            if data.level_name != n || data.batches.is_empty() {
                return Err("unexpected or empty scene".into());
            }
            let bytes = (data.mesh.vertices.len() + data.mesh.indices.len()) * 4
                + data.textures.iter().map(|t| t.data.len()).sum::<usize>();
            if bytes + ready.values().copied().sum::<usize>() > budget {
                return Err("resident payload budget exceeded".into());
            }
            stop.check()?;
            if let Some(selector) = cfg.as_ref().and_then(|cfg| cfg.moving_prop.as_deref()) {
                data.moving_prop = Some(super::moving_prop::Props::prepare(&mut data, selector)
                    .ok_or("cannot prepare staged interactive physics")?);
            }
            let props = data.moving_prop.take();
            let dynamic_ranges: Vec<_> = props.iter().flat_map(|p| p.vertex_ranges()).collect();
            let (mut renderer, local) = std::thread::scope(|scope| -> Result<_, String> {
                // One CPU job per staged scene. Join it even on upload cancellation.
                let worker = if let Some(cfg) = &cfg {
                    let registry = data.registry.take();
                    let spawn = data.spawn.take();
                    let tracker = trackers.get(&n).cloned().ok_or("missing transition graph")??;
                    let archive = frozen.get(&n).map(|b| b.as_slice());
                    let assets = &data;
                    let preparation = preparation.as_ref();
                    Some(
                        std::thread::Builder::new()
                            .name("gwe-local-prepare".into())
                            .spawn_scoped(scope, move || {
                                let started = std::time::Instant::now();
                                let result = Local::prepare(
                                    cfg, assets, registry, spawn, tracker, archive, preparation, props,
                                );
                                log::info!(
                                    "neighbors: local {} ms={:.1}",
                                    assets.level_name,
                                    started.elapsed().as_secs_f64() * 1000.
                                );
                                result
                            })
                            .map_err(|e| e.to_string())?,
                    )
                } else {
                    None
                };
                let upload = (|| -> Result<_, String> {
                    let mut renderer = Renderer::new(
                        gpu.clone(),
                        RendererConfig {
                            width: 1280,
                            height: 720,
                            surface_format: None,
                            hdr: true,
                        },
                    )
                    .map_err(|e| e.to_string())?;
                    data.bind_snow_surface(&renderer.snow_tracks());
                    let catalogue = std::path::Path::new(&root).join("gamedata/configs/game_maps_single.ltx");
                    let underground = std::fs::read(catalogue).is_ok_and(|bytes|
                        gwe_net_session::player::underground_map(&String::from_utf8_lossy(&bytes), &data.level_name));
                    renderer.set_underground(underground);
                    renderer.set_floor_probes(underground);
                    renderer.set_next_dynamic_ranges(dynamic_ranges);
                    let mut used = 0;
                    renderer
                        .upload_world_paced(
                            &data.mesh,
                            &data.textures,
                            &data.batches,
                            data.rain_cover.as_ref(),
                            quota,
                            |dev, size| {
                                if used == 0 || size > quota.saturating_sub(used) {
                                    if used > 0 {
                                        dev.submit(Vec::new())?;
                                    }
                                    at = rx
                                        .recv()
                                        .map_err(|_| RhiError::Backend("stopped".into()))?;
                                    stop.check().map_err(RhiError::Backend)?;
                                    used = 0;
                                }
                                used += size;
                                Ok(())
                            },
                        )
                        .map_err(|e| e.to_string())?;
                    gpu.submit(Vec::new()).map_err(|e| e.to_string())?;
                    if let Some(done) = gpu.submitted_work_done() {
                        let wait = std::time::Instant::now();
                        while !done.load(std::sync::atomic::Ordering::Acquire) {
                            stop.check()?;
                            if wait.elapsed().as_secs() >= 30 {
                                return Err("GPU completion timeout".into());
                            }
                            gpu.poll(false);
                            std::thread::sleep(std::time::Duration::from_millis(1));
                        }
                    }
                    if underground { renderer.set_indoor_lamps(&data.indoor_lamps); }
                    stop.check()?;
                    Ok(renderer)
                })();
                let mut local = worker
                    .map(|job| {
                        job.join()
                            .map_err(|_| "scene preparation failed".to_string())?
                    })
                    .transpose()?;
                let renderer = upload?;
                stop.check()?;
                if let (Some(local), Some(cfg)) = (&mut local, &cfg) {
                    local.finish_upload(cfg, &data, &renderer);
                }
                Ok((renderer, local))
            })?;
            let details = cfg
                .as_ref()
                .and_then(|cfg| super::attach_details(&mut renderer, cfg, Some(&data), stop));
            Ok((
                Scene {
                    renderer,
                    local,
                    details,
                },
                bytes,
            ))
        };
        let (result, identity) =
            super::save_app::identity::stage_neighbor(&root, &n, cfg.is_some(), build);
        match result {
            Ok(mut scene) => {
                if let Some(local) = scene.0.local.as_mut() {
                    local.identity = identity;
                }
                log::info!(
                    "neighbors: staged {n} bytes={} ms={:.1}",
                    scene.1,
                    start.elapsed().as_secs_f64() * 1000.
                );
                ready.insert(n.clone(), scene.1);
                resident.lock().unwrap().insert(n, scene.0);
            }
            Err(e) => {
                stop.check()?;
                log::warn!("neighbors: skip {n}: {e}");
                failed.insert(n);
            }
        }
    }
}
#[test]
fn neighbor_modes() {
    let g = vec![
        ("b".into(), Vec3::X),
        ("b".into(), Vec3::ZERO),
        ("a".into(), Vec3::Y),
    ];
    assert!(rank(&g, Vec3::ZERO, 0).is_empty());
    assert_eq!(rank(&g, Vec3::Y, 1), ["a"]);
    assert_eq!(rank(&g, Vec3::ZERO, 2), ["b", "a"]);
}

#[test]
#[ignore = "Vulkan and full spawn data"]
fn neighbor_handoff() {
    use gwe_rhi::{DeviceDesc, RhiInstance};
    let instance = gwe_rhi_wgpu::WgpuInstance::new().unwrap();
    let gpu: Arc<dyn Device> =
        Arc::from(instance.open_device(None, &DeviceDesc::default()).unwrap());
    let mut loader = Neighbors {
        root: std::env::var("GWE_TEST_ROOT").unwrap(),
        source: Some("l02_garbage".into()),
        job: None,
        opts: level::LoadOptions::default(),
        config: None,
        frozen: Default::default(),
        target: None,
    };
    let pos = Vec3::ZERO;
    let goals = rank(
        &exits(&loader.root, "l02_garbage", false, None).unwrap().0,
        pos,
        2,
    );
    assert!(goals.len() > 1);
    let start = std::time::Instant::now();
    loop {
        loader.frame(2, pos, &gpu);
        let count = loader
            .job
            .as_ref()
            .and_then(|j| j.scenes.upgrade())
            .map_or(0, |m| m.lock().unwrap().len());
        if count == goals.len() {
            break;
        }
        assert!(start.elapsed().as_secs() < 90, "only {count} staged");
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    eprintln!(
        "neighbors all={} elapsed={:?} GPU MiB={:?}",
        goals.len(),
        start.elapsed(),
        gpu.allocator_report().map(|a| a.allocated_bytes >> 20)
    );
    let time = std::time::Instant::now();
    let mut next = loader.take_staged(&goals[0]).unwrap().renderer;
    assert!(loader.take_staged(&goals[0]).is_none());
    assert!(next.frame(None).unwrap().views[0].rendered);
    gpu.poll(true);
    eprintln!("first frame {:?}", time.elapsed());
    drop(next);
    let wait = std::time::Instant::now();
    while loader.job.is_some() {
        loader.frame(0, pos, &gpu);
        assert!(wait.elapsed().as_secs() < 10);
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    gpu.poll(true);
    eprintln!(
        "released GPU MiB={:?}",
        gpu.allocator_report().map(|a| a.allocated_bytes >> 20)
    );
}
