//! Plan 5W.2: measure cold construction and hand-off of two CPU scenes.
//! No player transfer, streaming renderer, server or save protocol.
#[path = "../src/process_memory.rs"]
mod process_memory;
use gwe_alife::game_graph::GameGraph;
use gwe_headless::sim::{SimConfig, WorldSim};
use process_memory::process_rss_kb;
use std::{
    path::Path,
    sync::mpsc::{sync_channel, Receiver, SyncSender},
    time::Instant,
};

fn load(root: &str, name: &str) -> Result<WorldSim, String> {
    let start = Instant::now();
    let world = WorldSim::new(&SimConfig {
        root: root.into(),
        level: name.into(),
        agents: 100,
        plan_budget_us: 0,
        nav_budget_us: 0,
        ..Default::default()
    })?;
    if world.agent_count() != 100 {
        return Err("insufficient spawns".into());
    }
    let r = &world.build;
    println!("{name} setup_ms={:.2} cform_io_parse_ms={:.2} mesh_prep_ms={:.2} body_ms={:.2} nav_ms={:.2} nav_nodes={} spawn_ms={:.2}",start.elapsed().as_secs_f64()*1000.,r.read_ms+r.parse_ms,r.trimesh_prep_ms,r.body_ms,r.nav_read_ms+r.nav_parse_ms+r.nav_grid_ms,r.nav_nodes,r.spawn_ms);
    Ok(world)
}

fn scene(root: &str, name: &str, rx: Receiver<()>, tx: SyncSender<Result<f64, String>>) {
    let start = Instant::now();
    let mut world = match load(root, name) {
        Ok(w) => w,
        Err(e) => {
            let _ = tx.send(Err(e));
            return;
        }
    };
    if tx.send(Ok(start.elapsed().as_secs_f64() * 1000.)).is_err() {
        return;
    }
    while rx.recv().is_ok() {
        let tick = Instant::now();
        let c = world.tick();
        if c.move_errors != 0 {
            let _ = tx.send(Err("move failed".into()));
            return;
        }
        if tx.send(Ok(tick.elapsed().as_secs_f64() * 1000.)).is_err() {
            return;
        }
    }
}
fn main() -> Result<(), Box<dyn std::error::Error>> {
    let root = std::env::var("GWE_ROOT")?;
    let (graph, _) =
        GameGraph::load_from_spawn_file(&Path::new(&root).join("gamedata/spawns/all.spawn"))?;
    let args: Vec<_> = std::env::args().skip(1).collect();
    if !args.is_empty()
        && (args.len() != 2
            || !matches!(args[0].as_str(), "serial" | "preload")
            || !matches!(args[1].as_str(), "l01_escape" | "pripyat"))
    {
        return Err("expected [serial|preload l01_escape|pripyat]".into());
    }
    for [a, b] in [["l01_escape", "l02_garbage"], ["pripyat", "labx8"]] {
        if args.get(1).is_some_and(|x| x != a) {
            continue;
        }
        let ids = [a, b].map(|n| graph.level_by_name(n).map(|l| l.id));
        for (from, to) in [(0, 1), (1, 0)] {
            if !graph.vertices().iter().enumerate().any(|(i, v)| {
                Some(v.level_id) == ids[from]
                    && graph.neighbors(i as u32).iter().any(|e| {
                        graph
                            .vertex(e.to)
                            .is_some_and(|w| Some(w.level_id) == ids[to])
                    })
            }) {
                return Err("missing graph link".into());
            }
        }
        if args.first().is_some_and(|x| x == "serial") {
            let mut active = load(&root, a)?;
            if active.tick().move_errors != 0 {
                return Err("source tick failed".into());
            }
            let start = Instant::now();
            drop(active);
            let release = start.elapsed();
            let mut next = load(&root, b)?;
            if next.tick().move_errors != 0 {
                return Err("target tick failed".into());
            }
            let pause = start.elapsed();
            drop(next);
            println!(
                "{a} -> {b} serial_release_ms={:.3} serial_pause_ms={:.3} peak_kib={:?}",
                release.as_secs_f64() * 1000.,
                pause.as_secs_f64() * 1000.,
                process_memory::peak_rss_kb()
            );
            continue;
        }
        let before = process_rss_kb();
        std::thread::scope(|scope| -> Result<(), String> {
            let make = |name: &'static str| {
                let (start, rx) = sync_channel(0);
                let (done, result) = sync_channel(0);
                let path = &root;
                scope.spawn(move || scene(path, name, rx, done));
                (start, result)
            };
            let active = make(a);
            let cold_a = active.1.recv().map_err(|e| e.to_string())??;
            let single = process_rss_kb();
            let pending = make(b);
            let mut ticks = 0;
            let mut max_ms = 0_f64;
            let cold_b = loop {
                match pending.1.try_recv() {
                    Ok(t) => break t?,
                    Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                        return Err("loader stopped".into())
                    }
                    Err(_) => {}
                }
                active.0.send(()).map_err(|e| e.to_string())?;
                max_ms = max_ms.max(active.1.recv().map_err(|e| e.to_string())??);
                ticks += 1;
            };
            let both = process_rss_kb();
            println!("{a} -> {b} rss_kib before={before:?} single={single:?} both={both:?}");
            let mut times = Vec::new();
            for _ in 0..100 {
                for (go, done) in [&pending, &active] {
                    let t = Instant::now();
                    go.send(()).map_err(|e| e.to_string())?;
                    done.recv().map_err(|e| e.to_string())??;
                    times.push(t.elapsed().as_secs_f64() * 1000.);
                }
            }
            let first = times[0];
            times.sort_by(f64::total_cmp);
            println!("{a} -> {b}: cold_a_ms={cold_a:.2} cold_b_ms={cold_b:.2} concurrent_ticks={ticks} concurrent_max_ms={max_ms:.3} first_ms={first:.3} handoff_tick_p95_ms={:.3} max_ms={:.3}",times[189],times[199]);
            Ok(())
        })?;
        println!("preload_peak_kib={:?}", process_memory::peak_rss_kb());
        println!("{a} -> {b} released_rss_kib={:?}", process_rss_kb());
    }
    Ok(())
}
