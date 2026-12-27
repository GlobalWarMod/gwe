//! Integration test: macros expand in a consumer crate with or without Tracy.
use gwe_profiler::{set_mode, tracy_zone, ProfileMode};
use rayon::prelude::*;

#[test]
fn worker_spans_follow_mode_and_leave_order_and_metrics_intact() {
    for threads in [1, 4] {
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(threads)
            .build()
            .unwrap();
        for mode in [
            ProfileMode::Off,
            ProfileMode::Metrics,
            ProfileMode::Tracy,
            ProfileMode::All,
        ] {
            set_mode(mode);
            let active = mode.emits_tracy() && cfg!(feature = "tracy");
            let mut out = vec![0; 10_000];
            pool.install(|| {
                out.par_iter_mut().enumerate().for_each_init(
                    || tracy_zone!(rayon, "worker/test/compute"),
                    |guard, (i, v)| {
                        assert_eq!(guard.is_active(), active);
                        *v = i * 2;
                    },
                );
                let mut mapped = vec![];
                out.par_iter()
                    .map_init(
                        || tracy_zone!(rayon, "worker/test/classify"),
                        |guard, &x| {
                            assert_eq!(guard.is_active(), active);
                            x / 2
                        },
                    )
                    .collect_into_vec(&mut mapped);
                assert!(mapped.into_iter().eq(0..10_000));
            });
            assert!(gwe_profiler::snapshot().cpu.is_empty());
        }
    }
    set_mode(ProfileMode::Off);
}
