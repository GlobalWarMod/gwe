//! Directed level changers for dormant travellers. No scene or spawn ownership.
use gwe_alife::{GameGraph, SpawnFile};
use std::collections::BTreeMap;

#[derive(Default, Clone, Debug)]
pub(super) struct Routes(BTreeMap<String, BTreeMap<String, Vec<[f32; 3]>>>);

impl Routes {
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
}
