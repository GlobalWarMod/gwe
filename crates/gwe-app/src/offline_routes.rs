//! Directed level changers for dormant travellers. No scene or spawn ownership.
use gwe_alife::{GameGraph, SpawnFile};
use std::collections::BTreeMap;

#[derive(Default, Clone, Debug)]
pub(super) struct Routes(BTreeMap<String, BTreeMap<String, Vec<[f32; 3]>>>);

impl Routes {
    pub(crate) fn level_names(&self) -> impl Iterator<Item = String> + '_ {
        self.0.keys().cloned()
    }
    pub(super) fn from_spawn(graph: &GameGraph, spawn: &SpawnFile) -> Self {
        let mut routes = Self::default();
        for edge in &spawn.transitions {
            let Ok((src, dst)) = edge.validate_graph(graph) else {
                continue;
            };
            let (Some(a), Some(b)) = (graph.level(src), graph.level(dst)) else {
                continue;
            };
            if src == dst || edge.shapes.is_empty() || !edge.angles.iter().all(|v| v.is_finite()) {
                continue;
            }
            routes.insert(&a.name, &b.name, edge.position);
        }
        routes
    }

    fn insert(&mut self, from: &str, to: &str, feet: [f32; 3]) {
        let valid = |s: &str| {
            !s.is_empty()
                && s.len() <= 128
                && s != "__transit"
                && s.bytes()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-'))
        };
        if from == to || !valid(from) || !valid(to) || !feet.iter().all(|v| v.is_finite()) {
            return;
        }
        let markers = self
            .0
            .entry(from.into())
            .or_default()
            .entry(to.into())
            .or_default();
        if let Err(i) = markers.binary_search_by(|p| {
            p[0].total_cmp(&feet[0])
                .then_with(|| p[1].total_cmp(&feet[1]))
                .then_with(|| p[2].total_cmp(&feet[2]))
        }) {
            markers.insert(i, feet);
        }
    }

    /// Choose a level first so extra gates do not bias its probability.
    /// At a dead end the traveller stays available for local activation.
    pub(super) fn next(
        &self,
        current: &str,
        previous: &str,
        active: &str,
        seed: u64,
    ) -> Option<(String, [f32; 3])> {
        if current == active {
            return None;
        }
        let candidates = self
            .0
            .get(current)?
            .iter()
            .filter(|(name, _)| name.as_str() != previous && name.as_str() != active);
        let n = candidates.clone().count() as u64;
        if n == 0 {
            return None;
        }
        // SplitMix64 keeps sequential actor IDs from moving in lockstep.
        let mut k = seed.wrapping_add(0x9e3779b97f4a7c15);
        k = (k ^ (k >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
        k = (k ^ (k >> 27)).wrapping_mul(0x94d049bb133111eb);
        k ^= k >> 31;
        let (level, markers) = candidates.into_iter().nth((k % n) as usize)?;
        Some((
            level.clone(),
            markers[((k / n) % markers.len() as u64) as usize],
        ))
    }
}

/// Per-decision census, keyed by the two combat teams used by travel packets.
/// A single census can be shared by all parties in a mailbox pass.
#[derive(Default, Debug)]
pub(super) struct Front(BTreeMap<String, [usize; 2]>);
impl Front {
    pub(super) fn add(&mut self, level: &str, team: usize, count: usize) {
        let row = match self.0.get_mut(level) {
            Some(row) => row,
            None => self.0.entry(level.to_owned()).or_default(),
        };
        row[team & 1] = row[team & 1].saturating_add(count);
    }
    fn strength(&self, level: &str, team: usize) -> (usize, usize) {
        let row = self.0.get(level).copied().unwrap_or_default();
        (row[team & 1], row[(team & 1) ^ 1])
    }
}
impl Routes {
    /// Directed breadth-first search over levels only. Keep the first gate on each
    /// shortest path so intermediate levels do not require loading any scenes.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn strategic(
        &self,
        front: &Front,
        current: &str,
        previous: &str,
        active: &str,
        team: usize,
        size: usize,
        seed: u64,
        goal: Option<&str>,
    ) -> Option<(String, [f32; 3], String)> {
        use std::collections::{BTreeSet, VecDeque};
        if current == active || size == 0 {
            return None;
        }
        let (ours, enemies) = front.strength(current, team);
        let remaining = ours.saturating_sub(size);
        // Keep defenders on contested ground, and garrison newly secured objectives.
        if (enemies > 0 && remaining <= enemies) || (goal == Some(current) && remaining == 0) {
            return None;
        }
        let mut visited = BTreeSet::from([current]);
        let mut queue = VecDeque::from([(current, current, 0usize)]);
        let mut best = None;
        while let Some((at, first, hops)) = queue.pop_front() {
            let Some(edges) = self.0.get(at) else {
                continue;
            };
            for dst in edges.keys().map(String::as_str) {
                if dst == active || (hops == 0 && dst == previous) || !visited.insert(dst) {
                    continue;
                }
                let (friends, foes) = front.strength(dst, team);
                // No suicide attacks, including on intermediate legs.
                if foes > friends.saturating_add(size) {
                    continue;
                }
                let gate = if hops == 0 { dst } else { first };
                queue.push_back((dst, gate, hops + 1));
                // Reinforce threatened allies before attacking isolated enemies.
                // Secure neutral territory only if no higher priority order exists.
                let priority = match (friends, foes) {
                    (0, 0) => 1,
                    (0, _) => 2,
                    (a, b) if b >= a => 3,
                    _ => continue,
                };
                let tie = dst
                    .bytes()
                    .fold(seed, |h, b| (h ^ u64::from(b)).wrapping_mul(1099511628211));
                let score = (priority, Some(dst) == goal, std::cmp::Reverse(hops), tie);
                if best.as_ref().is_none_or(|(old, _, _)| score > *old) {
                    best = Some((score, gate, dst));
                }
            }
        }
        let (_, gate, target) = best?;
        let markers = self.0.get(current)?.get(gate)?;
        Some((
            gate.into(),
            markers[seed as usize % markers.len()],
            target.into(),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn offline_routes_skip_returns_active_and_invalid_edges() {
        let mut r = Routes::default();
        for dst in ["a", "b", "live", "../bad", "__transit"] {
            r.insert("a", dst, [0.; 3]);
        }
        r.insert("a", "bad", [f32::NAN; 3]);
        assert_eq!(r.next("a", "b", "live", 0), None);
        r.insert("a", "c", [2.; 3]);
        assert_eq!(r.next("a", "b", "live", 0), Some(("c".into(), [2.; 3])));
        assert_eq!(r.next("c", "a", "live", 0), None);
        assert_eq!(r.next("a", "b", "a", 0), None);
    }

    #[test]
    fn offline_routes_repeat_across_spawn_order_and_duplicate_markers() {
        let mut a = Routes::default();
        let mut b = Routes::default();
        for i in 0..4 {
            a.insert("a", if i == 0 { "b" } else { "c" }, [i as f32; 3]);
            let j = 3 - i;
            b.insert("a", if j == 0 { "b" } else { "c" }, [j as f32; 3]);
        }
        b.insert("a", "c", [1.; 3]);
        let mut seen = [false; 4];
        for seed in 0..64 {
            let route = a.next("a", "", "live", seed);
            assert_eq!(route, b.next("a", "", "live", seed));
            seen[route.unwrap().1[0] as usize] = true;
        }
        assert!(seen.into_iter().all(|v| v));
    }

    #[test]
    fn offline_routes_real_spawn() {
        let Ok(root) = std::env::var("GWE_TEST_ROOT") else {
            return;
        };
        let path = std::path::Path::new(&root).join("gamedata/spawns/all.spawn");
        let (graph, _) = GameGraph::load_from_spawn_file(&path).unwrap();
        let spawn = SpawnFile::load_all_spawn_file(&path).unwrap();
        let routes = Routes::from_spawn(&graph, &spawn);
        let (dst, feet) = routes
            .next("l02_garbage", "l01_escape", "l05_bar", 123)
            .unwrap();
        assert!(spawn.transitions.iter().any(|e| e.level == dst
            && e.position == feet
            && e.validate_graph(&graph)
                .is_ok_and(|(src, _)| graph.level(src).unwrap().name == "l02_garbage")));
    }

    #[test]
    fn offline_routes_reinforce_then_hold_the_objective() {
        let mut r = Routes::default();
        for (a, b) in [
            ("home", "neutral"),
            ("home", "via"),
            ("via", "fort"),
            ("fort", "neutral"),
            ("via", "home"),
        ] {
            r.insert(a, b, [2.; 3]);
        }
        let mut front = Front::default();
        front.add("home", 0, 3);
        front.add("fort", 0, 1);
        front.add("fort", 1, 3);
        let next = r
            .strategic(&front, "home", "", "live", 0, 3, 7, None)
            .unwrap();
        assert_eq!(next, ("via".into(), [2.; 3], "fort".into()));
        assert_eq!(
            r.strategic(&front, "via", "home", "live", 0, 3, 7, Some(&next.2))
                .unwrap()
                .0,
            "fort"
        );
        front.add("fort", 0, 3);
        assert!(r
            .strategic(&front, "fort", "via", "live", 0, 3, 7, Some("fort"))
            .is_none());
    }
    #[test]
    fn offline_routes_replan_if_cut_off_or_outnumbered() {
        let mut r = Routes::default();
        for dst in ["fallback", "objective", "return"] {
            r.insert("start", dst, [0.; 3]);
        }
        let mut f = Front::default();
        let route = |f: &Front, active: &str| {
            r.strategic(f, "start", "return", active, 1, 2, 2, Some("objective"))
                .unwrap()
                .0
        };
        assert_eq!(route(&f, "live"), "objective");
        assert_eq!(route(&f, "objective"), "fallback");
        f.add("objective", 0, 3);
        assert_eq!(route(&f, "live"), "fallback");
        f.add("objective", 1, 1);
        assert_eq!(route(&f, "live"), "objective");
    }
}
