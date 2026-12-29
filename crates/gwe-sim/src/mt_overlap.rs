//! MT30. Measure the overlap of the two branches of the world step.
//! All offsets use the same monotonic clock. Neither queue delay nor time
//! outside the owner thread is a measurement of idle CPU time.
use std::time::Instant;

#[derive(Default, Debug, PartialEq)]
pub(super) struct Overlap {
    first: u64,
    physics: u64,
    collect: u64,
    exposed: u64,
    tail: u64,
}

impl Overlap {
    pub(super) fn measure(
        start: Instant,
        physics: impl FnOnce() + Send,
        collect: impl FnOnce(),
    ) -> Self {
        let clock = || start.elapsed().as_nanos() as u64;
        let mut first = 0;
        let mut end = 0;
        let mut collected = 0;
        rayon::in_place_scope(|scope| {
            scope.spawn(|_| {
                let _z = gwe_profiler::tracy_zone!(rayon, "worker/phys/world_step");
                first = clock();
                physics();
                end = clock();
            });
            let _z = gwe_profiler::zone!("sim/commit_grounded");
            collect();
            collected = clock();
        });
        Self::from_offsets(first, end, collected, clock())
    }

    fn from_offsets(first: u64, end: u64, collect: u64, joined: u64) -> Self {
        Self {
            first,
            physics: end.saturating_sub(first),
            collect,
            exposed: end.saturating_sub(collect),
            tail: joined.saturating_sub(end.max(collect)),
        }
    }

    pub(super) fn publish(&self, slow: bool) {
        macro_rules! metric {
            ($key:literal, $value:expr) => {{
                let key = concat!("mt/world/", $key);
                gwe_profiler::record_ns(key, $value);
                gwe_profiler::plot(key, $value as f64 * 1.0e-6);
                if slow {
                    gwe_profiler::record_ns(concat!("mt/slow/world/", $key), $value);
                }
            }};
        }
        metric!("first_start_ms", self.first);
        metric!("physics_ms", self.physics);
        metric!("owner_done_ms", self.collect);
        metric!("after_owner_ms", self.exposed);
        metric!("join_tail_ms", self.tail);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn world_tail_begins_after_both_branches() {
        let physics_last = Overlap::from_offsets(3, 10, 6, 12);
        assert_eq!(
            physics_last,
            Overlap {
                first: 3,
                physics: 7,
                collect: 6,
                exposed: 4,
                tail: 2,
            }
        );
        let owner_last = Overlap::from_offsets(1, 4, 9, 10);
        assert_eq!(owner_last.exposed, 0);
        assert_eq!(owner_last.tail, 1);
        let late = Overlap::from_offsets(9, 10, 3, 10);
        assert_eq!(late.exposed, 7);
        assert_eq!(late.physics, 1);
        assert_eq!(late.tail, 0);
    }
}
