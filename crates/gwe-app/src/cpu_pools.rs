//! Observe the pool that actually owns the work. The app can be embedded in
//! a process that has already initialized Rayon. Never reinstall that pool.
#[derive(Debug, PartialEq, Eq)]
struct Width {
    actual: usize,
    uniform: bool,
}

fn observed_width() -> Width {
    let widths = rayon::broadcast(|_| rayon::current_num_threads());
    Width {
        actual: widths.len(),
        uniform: widths.iter().all(|&n| n == widths.len()),
    }
}

fn budget(available: usize, requested: usize, views: usize) -> (usize, usize) {
    let encode = gwe_render::renderer::view_worker_budget(available, views);
    let room = available.saturating_sub(encode).max(1);
    let workers = if requested == 0 {
        room
    } else {
        requested.min(room)
    };
    (workers, encode)
}

pub(super) fn startup(headless: bool, sim: bool, demo_views: bool) {
    let available = std::thread::available_parallelism().map_or(0, usize::from);
    let request = std::env::var("RAYON_NUM_THREADS").unwrap_or_default();
    let requested = match request.parse::<usize>() {
        Ok(0) => "auto",
        Ok(_) => request.as_str(),
        Err(_) if request.is_empty() => "auto",
        Err(_) => "invalid",
    };
    let (workers, encode) = budget(
        available,
        request.parse().unwrap_or(0),
        if demo_views { 3 } else { 1 },
    );
    // An embedding host can have configured the global pool before main.
    // Keep that pool, log its actual width and avoid a private replacement.
    if let Err(error) = rayon::ThreadPoolBuilder::new()
        .num_threads(workers)
        // Let OS traces identify the same workers even without a Tracy client.
        .thread_name(|i| format!("gwe-rayon-{i}"))
        .build_global()
    {
        log::info!("cpu pools: retaining existing Rayon configuration ({error})");
    }
    let width = observed_width();
    let role = if headless { "headless" } else { "window" };
    let owner = if sim { "main" } else { "none" };
    println!(
        "cpu pools: role={role} available={available} rayon_requested={requested} rayon_actual={} uniform={} sim_owner={owner} budget={workers} encode_reserved={encode}",
        width.actual, width.uniform
    );
    if !width.uniform
        || requested == "invalid"
        || requested.parse::<usize>().is_ok_and(|n| n != width.actual)
    {
        eprintln!(
            "cpu pools: requested Rayon width {requested}, using existing width {}",
            width.actual
        );
    }
    gwe_profiler::plot("cpu/available", available as f64);
    gwe_profiler::plot("cpu/rayon_threads", width.actual as f64);
}

pub(super) fn report_ecs() {
    // try_get only. A game with no ECS workers must not create them for a log.
    let width = gwe_world::task_pool_threads().unwrap_or(0);
    println!("cpu pools: bevy_actual={width}");
    gwe_profiler::plot("cpu/bevy_threads", width as f64);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn budget_fits_available_cpus_even_for_three_views() {
        for available in 1..=64 {
            for request in [0, 1, 4, 99] {
                for views in [1, 2, 3] {
                    let (sim, enc) = budget(available, request, views);
                    assert!(sim >= 1 && sim + enc <= available && enc != 1);
                }
            }
        }
        assert_eq!(budget(24, 4, 1), (4, 0));
        assert_eq!(budget(24, 0, 3), (21, 3));
        assert_eq!(budget(2, 0, 3), (2, 0));
    }

    #[test]
    fn observes_existing_small_pools_without_resizing_them() {
        for actual in [1, 2, 4] {
            let pool = rayon::ThreadPoolBuilder::new()
                .num_threads(actual)
                .build()
                .unwrap();
            for _ in 0..2 {
                assert_eq!(
                    pool.install(observed_width),
                    Width {
                        actual,
                        uniform: true
                    }
                );
            }
        }
    }
}
