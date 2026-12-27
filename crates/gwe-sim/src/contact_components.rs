//! MT3.2. A worker owns disjoint connected components of
//! the final watch list. Crossings, every projection sweep, and residuals
//! are separate barriers. No mutable physics state leaves the owner.
use super::*;
use rayon::prelude::*;

const MAX_GROUPS: usize = 16;
const MAX_VERTICES: usize = 32_768;
const MAX_EDGES: usize = 262_144;

#[derive(Default)]
struct Group {
    timing: dispatch::Sample,
    slots: Vec<usize>,
    agents: Vec<ContactAgent>,
    moved: Vec<bool>,
    disp: Vec<Vec3>,
    budget: Vec<f32>,
    positions: Vec<Vec3>,
    pairs: Vec<(u32, u32)>,
    report: ContactReport,
}

impl Group {
    fn clear(&mut self) {
        self.slots.clear();
        self.agents.clear();
        self.moved.clear();
        self.disp.clear();
        self.budget.clear();
        self.positions.clear();
        self.pairs.clear();
        self.report = ContactReport::default();
    }

    fn pass(&mut self) -> (Pass<'_>, &[ContactAgent], &mut [Vec3], &mut ContactReport) {
        (
            Pass {
                watch: &self.pairs,
                moved: &self.moved,
                disp: &self.disp,
                budget: &mut self.budget,
            },
            &self.agents,
            &mut self.positions,
            &mut self.report,
        )
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Auto,
    Serial,
    Components,
}

impl Default for Mode {
    fn default() -> Self {
        match std::env::var("GWE_MT_PROJECTION").as_deref() {
            Ok("components") => Mode::Components,
            Ok("serial") => Mode::Serial,
            Ok("auto") | Err(std::env::VarError::NotPresent) => Mode::Auto,
            _ => {
                eprintln!("Invalid GWE_MT_PROJECTION (auto, components, serial), using serial");
                Mode::Serial
            }
        }
    }
}

impl Mode {
    fn eligible(self, n: usize, edges: usize, width: usize) -> bool {
        self != Self::Serial
            && n <= MAX_VERTICES
            && (2..=MAX_EDGES).contains(&edges)
            && width > 1
            && (self == Self::Components || (n >= 8192 && width >= 4))
    }
}

#[derive(Default)]
pub(super) struct Components {
    mode: Mode,
    parent: Vec<i32>,
    weight: Vec<usize>,
    lane: Vec<usize>,
    local: Vec<u32>,
    groups: Vec<Group>,
    #[cfg(test)]
    used: usize,
}

// Negative roots hold the number of vertices, all other entries are indices.
fn root(parent: &mut [i32], mut i: usize) -> usize {
    while parent[i] >= 0 {
        let next = parent[i] as usize;
        if parent[next] >= 0 {
            parent[i] = parent[next];
        }
        i = next;
    }
    i
}

impl Components {
    fn partition(&mut self, n: usize, edges: &[(u32, u32)], width: usize) -> usize {
        self.parent.clear();
        self.parent.resize(n, -1);
        self.weight.clear();
        self.weight.resize(n, 0);
        for &(i, j) in edges {
            let mut a = root(&mut self.parent, i as usize);
            let mut b = root(&mut self.parent, j as usize);
            if a != b {
                if self.parent[a] > self.parent[b] {
                    std::mem::swap(&mut a, &mut b);
                }
                self.parent[a] += self.parent[b];
                self.parent[b] = a as i32;
                self.weight[a] += self.weight[b];
            }
            self.weight[a] += 1;
        }
        let count = self
            .parent
            .iter()
            .filter(|&&v| v < -1)
            .count()
            .min(width)
            .min(MAX_GROUPS);
        if count < 2 {
            return 0;
        }
        self.lane.resize(n, 0);
        self.local.resize(n, 0);
        let mut loads = [0usize; MAX_GROUPS];
        for (i, &p) in self.parent.iter().enumerate() {
            if p >= -1 {
                continue;
            }
            let bucket = (0..count).min_by_key(|&b| loads[b]).unwrap();
            self.lane[i] = bucket;
            loads[bucket] += self.weight[i];
        }
        if self.groups.len() < count {
            self.groups.resize_with(count, Group::default);
        }
        for group in &mut self.groups[..count] {
            group.clear();
        }
        for i in 0..n {
            if self.parent[i] == -1 {
                continue;
            }
            let key = root(&mut self.parent, i);
            let b = self.lane[key];
            self.lane[i] = b;
            let group = &mut self.groups[b];
            self.local[i] = group.slots.len() as u32;
            group.slots.push(i);
        }
        // Keep the exact encounter order, including D3 and long sweeps.
        for &(i, j) in edges {
            let (a, b) = (i as usize, j as usize);
            debug_assert_eq!(self.lane[a], self.lane[b]);
            self.groups[self.lane[a]]
                .pairs
                .push((self.local[a], self.local[b]));
        }
        count
    }
}

pub(super) fn solve<P: PhysicsWorld + Sync>(
    solver: &mut AgentContacts,
    physics: &P,
    agents: &[ContactAgent],
    positions: &mut [Vec3],
    report: &mut ContactReport,
) -> bool {
    let scratch = &mut solver.components;
    let n = solver.moved.len();
    #[cfg(test)]
    {
        scratch.used = 0;
    }
    if scratch.mode == Mode::Serial || (scratch.mode == Mode::Auto && n < 8192) {
        return false;
    }
    let width = rayon::current_num_threads();
    if !scratch.mode.eligible(n, solver.watch.len(), width) {
        return false;
    }
    let components = gwe_profiler::zone!("contacts/components");
    let count = scratch.partition(n, &solver.watch, width);
    if count == 0 {
        return false;
    }
    #[cfg(test)]
    {
        scratch.used = count;
    }
    let groups = &mut scratch.groups[..count];
    for g in groups.iter_mut() {
        for &idx in &g.slots {
            g.agents.push(agents[idx]);
            g.moved.push(solver.moved[idx]);
            g.disp.push(solver.disp[idx]);
            g.budget.push(solver.budget[idx]);
            g.positions.push(positions[idx]);
        }
    }
    drop(components);
    if gwe_profiler::enabled() {
        let largest = groups.iter().map(|g| g.pairs.len()).max().unwrap_or(0);
        gwe_profiler::plot("contacts/groups", count as f64);
        gwe_profiler::plot("contacts/max_group_edges", largest as f64);
        gwe_profiler::plot("contacts/watch_edges", solver.watch.len() as f64);
    }
    let cross = gwe_profiler::zone!("contacts/crossing");
    let timer = dispatch::Dispatch::begin();
    groups.par_iter_mut().for_each(|g| {
        let start = timer.now();
        let _zone = gwe_profiler::tracy_zone!(rayon, "worker/contacts/crossing");
        let (mut pass, a, p, r) = g.pass();
        pass.crossing(physics, a, p, r);
        g.timing = timer.end(start);
    });
    drop(cross);
    timer.finish(
        groups.iter().map(|g| g.timing),
        dispatch::batch_names!("mt/crossing"),
    );
    let project = gwe_profiler::zone!("contacts/project");
    for iter in 0..MAX_ITERATIONS {
        // Do not short circuit: all components must finish this sweep.
        let timer = dispatch::Dispatch::begin();
        let changed = groups
            .par_iter_mut()
            .map(|g| {
                let start = timer.now();
                let _zone = gwe_profiler::tracy_zone!(rayon, "worker/contacts/project");
                let (mut pass, a, p, r) = g.pass();
                let updated = pass.project(physics, a, p, r);
                g.timing = timer.end(start);
                updated
            })
            .reduce(|| false, |a, b| a | b);
        timer.finish(
            groups.iter().map(|g| g.timing),
            dispatch::batch_names!("mt/project"),
        );
        report.iterations = iter + 1;
        if !changed {
            break;
        }
    }
    drop(project);
    let residual = gwe_profiler::zone!("contacts/residual");
    let timer = dispatch::Dispatch::begin();
    groups.par_iter_mut().for_each(|g| {
        let start = timer.now();
        let _zone = gwe_profiler::tracy_zone!(rayon, "worker/contacts/residual");
        let (pass, _, p, r) = g.pass();
        pass.residual(p, r);
        g.timing = timer.end(start);
    });
    drop(residual);
    timer.finish(
        groups.iter().map(|g| g.timing),
        dispatch::batch_names!("mt/residual"),
    );
    let _scatter = gwe_profiler::zone!("contacts/scatter");
    for g in groups {
        for (k, &idx) in g.slots.iter().enumerate() {
            positions[idx] = g.positions[k];
            solver.budget[idx] = g.budget[k];
        }
        let r = g.report;
        report.crossing += r.crossing;
        report.corrections += r.corrections;
        report.wall_checks += r.wall_checks;
        report.wall_rejected += r.wall_rejected;
        report.ground_rejected += r.ground_rejected;
        report.residual_pairs += r.residual_pairs;
        report.max_pen_after = report.max_pen_after.max(r.max_pen_after);
    }
    true
}

#[cfg(test)]
impl AgentContacts {
    pub(crate) fn test_component_mode(&mut self, enabled: bool) {
        self.components.mode = if enabled {
            Mode::Components
        } else {
            Mode::Serial
        };
    }

    pub(crate) fn test_group_count(&self) -> usize {
        self.components.used
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn auto_skips_small_inputs_serial_pools_and_oversized_scratch() {
        for n in [8191, 8192, 8193] {
            assert_eq!(Mode::Auto.eligible(n, 9000, 24), n >= 8192);
            assert!(!Mode::Auto.eligible(n, 9000, 2));
            assert!(!Mode::Serial.eligible(n, 9000, 24));
            assert!(!Mode::Components.eligible(n, 9000, 1));
            assert!(Mode::Components.eligible(n, 9000, 2));
        }
        assert!(!Mode::Components.eligible(MAX_VERTICES + 1, 50, 24));
        assert!(!Mode::Components.eligible(12, MAX_EDGES + 1, 24));
    }

    #[test]
    fn grouping_preserves_edge_order_and_falls_back_on_one_component() {
        let mut scratch = Components::default();
        let edges = [(7, 1), (3, 4), (1, 5), (2, 0), (5, 7), (6, 3)];
        assert_eq!(scratch.partition(8, &edges, 24), 3);
        for lane in 0..3 {
            let group = &scratch.groups[lane];
            let recovered: Vec<_> = group
                .pairs
                .iter()
                .map(|&(i, j)| {
                    (
                        group.slots[i as usize] as u32,
                        group.slots[j as usize] as u32,
                    )
                })
                .collect();
            let expected: Vec<_> = edges
                .iter()
                .copied()
                .filter(|&(i, _)| scratch.lane[i as usize] == lane)
                .collect();
            assert_eq!(recovered, expected);
        }
        assert_eq!(scratch.partition(4, &[(0, 1), (1, 2), (2, 3)], 24), 0);
        assert_eq!(scratch.partition(4, &[(3, 1), (0, 2)], 24), 2);
        assert_eq!(scratch.groups[0].slots.len(), 2);
        assert_eq!(scratch.groups[1].slots.len(), 2);
    }
}
