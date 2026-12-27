//! Target resolution, dependency propagation and deterministic load ordering
//! helpers of the addon resolver (plan 45 §3.3, plan 82 §3 A3).

use std::cmp::Reverse;
use std::collections::{BinaryHeap, BTreeMap, BTreeSet, HashMap, HashSet};

use gwe_registry::AddonId;

use crate::diagnostic::{codes, Diagnostic};
use crate::discovery::Discovery;
use crate::manifest::DependencySpec;
use crate::resolve::{AddonState, EdgeKind, GraphEdge, Target, Work};
use crate::version::{Version, VersionRange};

/// Providers grouped by capability name, then by unique owner index, with the
/// set of tags declared by that owner for the capability (plan 82 §3 A3).
pub(crate) type Providers = BTreeMap<String, BTreeMap<usize, BTreeSet<String>>>;

/// Shared read-only inputs of graph resolution.
pub(crate) struct GraphCtx<'a> {
    pub(crate) discovery: &'a Discovery,
    pub(crate) by_id: &'a BTreeMap<String, usize>,
    pub(crate) providers: &'a Providers,
    pub(crate) slots: &'a BTreeMap<String, String>,
}

pub(crate) fn build_by_id(discovery: &Discovery) -> BTreeMap<String, usize> {
    let mut map = BTreeMap::new();
    for (i, candidate) in discovery.candidates.iter().enumerate() {
        if candidate.duplicate_of.is_some() {
            continue;
        }
        if let Some(id) = &candidate.id {
            map.entry(id.as_str().to_string()).or_insert(i);
        }
    }
    map
}

pub(crate) fn build_by_provides(discovery: &Discovery) -> Providers {
    let mut map: Providers = BTreeMap::new();
    for (i, candidate) in discovery.candidates.iter().enumerate() {
        if candidate.duplicate_of.is_some() {
            continue;
        }
        let Some(manifest) = &candidate.manifest else {
            continue;
        };
        for provides in &manifest.dependencies.provides {
            let tags = map
                .entry(provides.name.clone())
                .or_default()
                .entry(i)
                .or_default();
            if let Some(tag) = &provides.tag {
                tags.insert(tag.clone());
            }
        }
    }
    map
}

pub(crate) fn labels_of(discovery: &Discovery, indices: &[usize]) -> Vec<String> {
    indices
        .iter()
        .map(|&i| discovery.candidates[i].label().to_string())
        .collect()
}

fn target_version(discovery: &Discovery, idx: usize) -> Version {
    discovery.candidates[idx]
        .manifest
        .as_ref()
        .map(|m| m.addon.version.clone())
        .unwrap_or_else(|| Version::new(0, 0, 0))
}

fn range_ok(range: &Option<VersionRange>, version: &Version) -> bool {
    range.as_ref().map(|r| r.matches(version)).unwrap_or(true)
}

pub(crate) fn resolve_target(dep: &DependencySpec, work: &[Work], ctx: &GraphCtx<'_>) -> Target {
    if let Some(&idx) = ctx.by_id.get(&dep.id) {
        return check_direct(dep, ctx.discovery, work, idx);
    }
    let Some(owners) = ctx.providers.get(&dep.id) else {
        return Target::Missing;
    };
    // Tag filtering is static: tags are declared by the manifest, not state.
    let mut matching_owners: Vec<usize> = owners
        .iter()
        .filter(|(_, tags)| match &dep.tag {
            None => true,
            Some(tag) => tags.contains(tag),
        })
        .map(|(&idx, _)| idx)
        .collect();
    if matching_owners.is_empty() {
        let mut available: Vec<String> = owners
            .values()
            .flat_map(|tags| tags.iter().cloned())
            .collect();
        available.sort();
        available.dedup();
        return Target::TagMismatch {
            needed: dep.tag.clone().unwrap_or_default(),
            available,
        };
    }
    matching_owners.sort_unstable();
    let active_providers: Vec<usize> = matching_owners
        .iter()
        .copied()
        .filter(|&idx| work[idx].state == AddonState::Active)
        .collect();
    if active_providers.is_empty() {
        if let Some(&idx) = matching_owners
            .iter()
            .find(|&&idx| work[idx].state == AddonState::Disabled)
        {
            return Target::Disabled(idx);
        }
        if let Some(&idx) = matching_owners
            .iter()
            .find(|&&idx| work[idx].state == AddonState::Failed)
        {
            return Target::Failed(idx);
        }
        return Target::Missing;
    }
    let matching: Vec<usize> = active_providers
        .iter()
        .copied()
        .filter(|&idx| range_ok(&dep.range, &target_version(ctx.discovery, idx)))
        .collect();
    if matching.len() == 1 {
        return Target::Found(matching[0]);
    }
    if matching.len() > 1 {
        // Explicit profile slot choice disambiguates providers (plan 82 §3 A3/A4).
        if let Some(choice) = ctx.slots.get(&dep.id) {
            if let Some(&idx) = matching.iter().find(|&&idx| {
                ctx.discovery.candidates[idx]
                    .id
                    .as_ref()
                    .is_some_and(|id| id.as_str() == choice.as_str())
            }) {
                return Target::Found(idx);
            }
        }
        return Target::Ambiguous(matching);
    }
    let first = active_providers[0];
    Target::VersionMismatch {
        actual: target_version(ctx.discovery, first),
        needed: dep
            .range
            .as_ref()
            .map(|r| r.raw().to_string())
            .unwrap_or_default(),
    }
}

pub(crate) fn check_direct(
    dep: &DependencySpec,
    discovery: &Discovery,
    work: &[Work],
    idx: usize,
) -> Target {
    match work[idx].state {
        AddonState::Disabled => Target::Disabled(idx),
        AddonState::Failed | AddonState::Skipped => Target::Failed(idx),
        AddonState::Active => {
            let version = target_version(discovery, idx);
            if range_ok(&dep.range, &version) {
                Target::Found(idx)
            } else {
                Target::VersionMismatch {
                    actual: version,
                    needed: dep
                        .range
                        .as_ref()
                        .map(|r| r.raw().to_string())
                        .unwrap_or_default(),
                }
            }
        }
    }
}

/// Propagate required dependency failure to a fixed point.
///
/// With `ambiguity_fatal = false` ambiguous providers are skipped so that
/// candidates can still be excluded by other failures/cycles before the final
/// ambiguity decision (plan 82 §3 A3). Returns true when a state changed.
pub(crate) fn propagate_required(
    work: &mut [Work],
    ctx: &GraphCtx<'_>,
    diagnostics: &mut Vec<Diagnostic>,
    ambiguity_fatal: bool,
) -> bool {
    let mut any_changed = false;
    loop {
        let mut changed = false;
        for i in 0..work.len() {
            if work[i].state != AddonState::Active {
                continue;
            }
            let Some(manifest) = &ctx.discovery.candidates[i].manifest else {
                continue;
            };
            let label = ctx.discovery.candidates[i].label().to_string();
            let mut failure: Option<(&'static str, String)> = None;
            for dep in &manifest.dependencies.required {
                match resolve_target(dep, work, ctx) {
                    Target::Found(_) => {}
                    Target::Missing => {
                        failure = Some((
                            codes::RESOLVE_MISSING_DEPENDENCY,
                            format!("missing dependency '{}'", dep.id),
                        ));
                    }
                    Target::Disabled(target) => {
                        failure = Some((
                            codes::RESOLVE_DEPENDENCY_DISABLED,
                            format!(
                                "dependency '{}' is disabled",
                                ctx.discovery.candidates[target].label()
                            ),
                        ));
                    }
                    Target::Failed(target) => {
                        failure = Some((
                            codes::RESOLVE_DEPENDENCY_FAILED,
                            format!(
                                "dependency '{}' is failed",
                                ctx.discovery.candidates[target].label()
                            ),
                        ));
                    }
                    Target::VersionMismatch { actual, needed } => {
                        failure = Some((
                            codes::RESOLVE_VERSION_MISMATCH,
                            format!(
                                "dependency '{}' is version {actual}, needed {needed}",
                                dep.id
                            ),
                        ));
                    }
                    Target::Ambiguous(providers) => {
                        if ambiguity_fatal {
                            failure = Some((
                                codes::RESOLVE_AMBIGUOUS_PROVIDER,
                                format!(
                                    "ambiguous provider for dependency '{}': {}",
                                    dep.id,
                                    labels_of(ctx.discovery, &providers).join(", ")
                                ),
                            ));
                        }
                    }
                    Target::TagMismatch { needed, available } => {
                        failure = Some((
                            codes::RESOLVE_TAG_MISMATCH,
                            format!(
                                "dependency '{}' requires tag '{}' but providers declare: {}",
                                dep.id,
                                needed,
                                if available.is_empty() {
                                    "(none)".to_string()
                                } else {
                                    available.join(", ")
                                }
                            ),
                        ));
                    }
                }
                if failure.is_some() {
                    break;
                }
            }
            if let Some((code, message)) = failure {
                work[i].state = AddonState::Failed;
                work[i].reason = Some(message.clone());
                diagnostics.push(Diagnostic::error(
                    code,
                    format!("addon.{label}.dependencies.required"),
                    message,
                ));
                changed = true;
                any_changed = true;
            }
        }
        if !changed {
            break;
        }
    }
    any_changed
}

/// Find the first active addon whose required dependency is ambiguous after
/// all determinable failures/cycles were applied. Returns
/// `(consumer, dependency id, provider indices, message)`.
pub(crate) fn first_ambiguous_consumer(
    work: &[Work],
    ctx: &GraphCtx<'_>,
) -> Option<(usize, String, Vec<usize>, String)> {
    for i in 0..work.len() {
        if work[i].state != AddonState::Active {
            continue;
        }
        let Some(manifest) = &ctx.discovery.candidates[i].manifest else {
            continue;
        };
        for dep in &manifest.dependencies.required {
            if let Target::Ambiguous(providers) = resolve_target(dep, work, ctx) {
                let message = format!(
                    "ambiguous provider for dependency '{}': {}",
                    dep.id,
                    labels_of(ctx.discovery, &providers).join(", ")
                );
                return Some((i, dep.id.clone(), providers, message));
            }
        }
    }
    None
}

/// Deduplicating edge collector (plan 82 §3 A7). The old `add_edge` scanned
/// the whole edge list on every call, which made graph construction
/// `O(E²)`; a hash set keeps it `O(E)` and the caller still sorts the result.
pub(crate) struct EdgeSet {
    edges: Vec<GraphEdge>,
    seen: HashSet<(AddonId, AddonId, EdgeKind)>,
}

impl EdgeSet {
    pub(crate) fn new() -> Self {
        Self {
            edges: Vec::new(),
            seen: HashSet::new(),
        }
    }

    pub(crate) fn add(&mut self, from: AddonId, to: AddonId, kind: EdgeKind) {
        if self.seen.insert((from.clone(), to.clone(), kind)) {
            self.edges.push(GraphEdge { from, to, kind });
        }
    }

    pub(crate) fn into_edges(self) -> Vec<GraphEdge> {
        self.edges
    }
}

/// Order the active addons (plan 45 §3.3, plan 82 §3 A7).
///
/// Kahn's algorithm over unique edges with two priority queues: one holding
/// the fully ready nodes (all hard and soft predecessors placed) and one
/// holding nodes whose hard predecessors are placed (used to break soft
/// cycles). Both are ordered by `(priority, source_index, candidate index)` so
/// the result is identical to the old quadratic implementation: ties keep the
/// discovery order and the first ready node wins. Complexity is
/// `O((V + E) log V)`; the `O(R log R)` label sort only runs when a soft cycle
/// is actually broken (the warning text itself is that size).
pub(crate) fn order_active(
    discovery: &Discovery,
    work: &[Work],
    active: &[usize],
    edges: &[GraphEdge],
    diagnostics: &mut Vec<Diagnostic>,
) -> Vec<usize> {
    let _ = work;
    let n = discovery.candidates.len();
    // `id -> candidate index`, last active candidate wins (same mapping the
    // old `BTreeMap::collect` produced).
    let mut index_of: HashMap<&str, usize> = HashMap::with_capacity(active.len());
    for &i in active {
        if let Some(id) = discovery.candidates[i].id.as_ref() {
            index_of.insert(id.as_str(), i);
        }
    }
    let key_of = |i: usize| -> (i32, usize, usize) {
        let manifest_priority = discovery.candidates[i]
            .manifest
            .as_ref()
            .map(|m| m.addon.priority)
            .unwrap_or(0);
        let priority = discovery.candidates[i]
            .priority_override
            .unwrap_or(manifest_priority);
        (priority, discovery.candidates[i].source_index, i)
    };
    // Unique predecessors are counted per node (hard-only and hard-or-soft);
    // successors are listed once so every placement decrements them once.
    let mut hard_remaining: Vec<u32> = vec![0; n];
    let mut any_remaining: Vec<u32> = vec![0; n];
    let mut hard_succ: Vec<Vec<usize>> = vec![Vec::new(); n];
    let mut any_succ: Vec<Vec<usize>> = vec![Vec::new(); n];
    let mut hard_seen: HashSet<(usize, usize)> = HashSet::with_capacity(edges.len());
    let mut any_seen: HashSet<(usize, usize)> = HashSet::with_capacity(edges.len());
    for edge in edges {
        let (Some(&from), Some(&to)) = (
            index_of.get(edge.from.as_str()),
            index_of.get(edge.to.as_str()),
        ) else {
            continue;
        };
        if from == to {
            continue;
        }
        if any_seen.insert((from, to)) {
            any_remaining[to] += 1;
            any_succ[from].push(to);
        }
        if edge.kind == EdgeKind::Required && hard_seen.insert((from, to)) {
            hard_remaining[to] += 1;
            hard_succ[from].push(to);
        }
    }
    let mut placed: Vec<bool> = vec![false; n];
    let mut ready: BinaryHeap<Reverse<(i32, usize, usize)>> = BinaryHeap::new();
    let mut hard_ready: BinaryHeap<Reverse<(i32, usize, usize)>> = BinaryHeap::new();
    let mut remaining: BTreeSet<usize> = BTreeSet::new();
    for &i in active {
        remaining.insert(i);
        let key = key_of(i);
        if any_remaining[i] == 0 {
            ready.push(Reverse(key));
            hard_ready.push(Reverse(key));
        } else if hard_remaining[i] == 0 {
            hard_ready.push(Reverse(key));
        }
    }
    let mut order: Vec<usize> = Vec::with_capacity(active.len());
    while !remaining.is_empty() {
        let mut chosen: Option<usize> = None;
        while let Some(&Reverse((_, _, i))) = ready.peek() {
            ready.pop();
            if !placed[i] {
                chosen = Some(i);
                break;
            }
        }
        let mut cycle_broken = false;
        if chosen.is_none() {
            // No node has all soft predecessors placed: break the soft cycle
            // by the best node whose hard predecessors are placed.
            cycle_broken = true;
            while let Some(&Reverse((_, _, i))) = hard_ready.peek() {
                hard_ready.pop();
                if !placed[i] {
                    chosen = Some(i);
                    break;
                }
            }
        }
        if chosen.is_none() {
            // Should be unreachable: required cycles are failed beforehand.
            chosen = remaining.iter().copied().min_by_key(|&i| key_of(i));
        }
        let chosen = chosen.expect("remaining is not empty");
        if cycle_broken {
            let mut labels: Vec<String> = remaining
                .iter()
                .map(|&i| discovery.candidates[i].label().to_string())
                .collect();
            labels.sort();
            let chosen_label = discovery.candidates[chosen].label().to_string();
            diagnostics.push(Diagnostic::warning(
                codes::RESOLVE_LOAD_CYCLE,
                format!("addon.{chosen_label}.load_order"),
                format!(
                    "load_after/load_before cycle among: {}; '{}' loads first",
                    labels.join(", "),
                    chosen_label
                ),
            ));
        }
        remaining.remove(&chosen);
        placed[chosen] = true;
        order.push(chosen);
        for &succ in &hard_succ[chosen] {
            if placed[succ] {
                continue;
            }
            hard_remaining[succ] -= 1;
            if hard_remaining[succ] == 0 {
                hard_ready.push(Reverse(key_of(succ)));
            }
        }
        for &succ in &any_succ[chosen] {
            if placed[succ] {
                continue;
            }
            any_remaining[succ] -= 1;
            if any_remaining[succ] == 0 {
                ready.push(Reverse(key_of(succ)));
            }
        }
    }
    order
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn tarjan(
    v: usize,
    adjacency: &BTreeMap<usize, Vec<usize>>,
    index: &mut usize,
    stack: &mut Vec<usize>,
    on_stack: &mut BTreeSet<usize>,
    indices: &mut BTreeMap<usize, usize>,
    low: &mut BTreeMap<usize, usize>,
    components: &mut Vec<Vec<usize>>,
) {
    indices.insert(v, *index);
    low.insert(v, *index);
    *index += 1;
    stack.push(v);
    on_stack.insert(v);
    if let Some(neighbors) = adjacency.get(&v) {
        for &w in neighbors {
            if !indices.contains_key(&w) {
                tarjan(w, adjacency, index, stack, on_stack, indices, low, components);
                let lw = low[&w];
                let lv = low[&v];
                if lw < lv {
                    low.insert(v, lw);
                }
            } else if on_stack.contains(&w) {
                let iw = indices[&w];
                let lv = low[&v];
                if iw < lv {
                    low.insert(v, iw);
                }
            }
        }
    }
    if low[&v] == indices[&v] {
        let mut comp = Vec::new();
        while let Some(w) = stack.pop() {
            on_stack.remove(&w);
            comp.push(w);
            if w == v {
                break;
            }
        }
        comp.sort_unstable();
        components.push(comp);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::discovery::{CandidateSource, DiscoveredAddon, Discovery};
    use crate::manifest::Manifest;
    use crate::parse::parse_manifest;
    use crate::resolve::Work;
    use std::path::PathBuf;

    /// Old `order_active` kept verbatim as the reference oracle of plan 82 §3
    /// A7 (quadratic but trivially readable): every optimization must produce
    /// the same order and the same diagnostics.
    pub(super) fn order_active_reference(
        discovery: &Discovery,
        work: &[Work],
        active: &[usize],
        edges: &[GraphEdge],
        diagnostics: &mut Vec<Diagnostic>,
    ) -> Vec<usize> {
        let index_of: BTreeMap<&str, usize> = active
            .iter()
            .filter_map(|&i| {
                discovery.candidates[i]
                    .id
                    .as_ref()
                    .map(|id| (id.as_str(), i))
            })
            .collect();
        let mut hard_preds: BTreeMap<usize, BTreeSet<usize>> = BTreeMap::new();
        let mut soft_preds: BTreeMap<usize, BTreeSet<usize>> = BTreeMap::new();
        let mut succs: BTreeMap<usize, BTreeSet<usize>> = BTreeMap::new();
        for &i in active {
            hard_preds.insert(i, BTreeSet::new());
            soft_preds.insert(i, BTreeSet::new());
            succs.insert(i, BTreeSet::new());
        }
        for edge in edges {
            let (Some(&from), Some(&to)) = (
                index_of.get(edge.from.as_str()),
                index_of.get(edge.to.as_str()),
            ) else {
                continue;
            };
            if from == to {
                continue;
            }
            let bucket = if edge.kind == EdgeKind::Required {
                hard_preds.get_mut(&to)
            } else {
                soft_preds.get_mut(&to)
            };
            if let Some(preds) = bucket {
                preds.insert(from);
            }
            if let Some(list) = succs.get_mut(&from) {
                list.insert(to);
            }
        }
        let priority_of = |i: usize| -> (i32, usize) {
            let manifest_priority = discovery.candidates[i]
                .manifest
                .as_ref()
                .map(|m| m.addon.priority)
                .unwrap_or(0);
            let priority = discovery.candidates[i]
                .priority_override
                .unwrap_or(manifest_priority);
            (priority, discovery.candidates[i].source_index)
        };
        let mut remaining: BTreeSet<usize> = active.iter().copied().collect();
        let mut placed: BTreeSet<usize> = BTreeSet::new();
        let mut order: Vec<usize> = Vec::new();
        while !remaining.is_empty() {
            let mut ready: Vec<usize> = remaining
                .iter()
                .copied()
                .filter(|i| {
                    hard_preds[i].iter().all(|p| placed.contains(p))
                        && soft_preds[i].iter().all(|p| placed.contains(p))
                })
                .collect();
            let mut cycle_broken = false;
            if ready.is_empty() {
                ready = remaining
                    .iter()
                    .copied()
                    .filter(|i| hard_preds[i].iter().all(|p| placed.contains(p)))
                    .collect();
                cycle_broken = true;
            }
            if ready.is_empty() {
                ready = remaining.iter().copied().collect();
            }
            ready.sort_by_key(|&i| priority_of(i));
            let chosen = ready[0];
            if cycle_broken {
                let mut labels: Vec<String> = remaining
                    .iter()
                    .map(|&i| discovery.candidates[i].label().to_string())
                    .collect();
                labels.sort();
                let chosen_label = discovery.candidates[chosen].label().to_string();
                diagnostics.push(Diagnostic::warning(
                    codes::RESOLVE_LOAD_CYCLE,
                    format!("addon.{chosen_label}.load_order"),
                    format!(
                        "load_after/load_before cycle among: {}; '{}' loads first",
                        labels.join(", "),
                        chosen_label
                    ),
                ));
            }
            remaining.remove(&chosen);
            placed.insert(chosen);
            order.push(chosen);
            let _ = (&succs, work);
        }
        order
    }

    /// Synthetic graph description shared by the equivalence and perf tests.
    pub(super) struct GraphSpec {
        pub(super) ids: Vec<String>,
        pub(super) priorities: Vec<i32>,
        pub(super) required: Vec<Vec<String>>,
        pub(super) optional: Vec<Vec<String>>,
        pub(super) load_after: Vec<Vec<String>>,
        pub(super) load_before: Vec<Vec<String>>,
    }

    impl GraphSpec {
        pub(super) fn new(n: usize) -> Self {
            Self {
                ids: (0..n).map(|i| format!("n{i}")).collect(),
                priorities: vec![0; n],
                required: vec![Vec::new(); n],
                optional: vec![Vec::new(); n],
                load_after: vec![Vec::new(); n],
                load_before: vec![Vec::new(); n],
            }
        }
    }

    fn toml_list(items: &[String]) -> String {
        items
            .iter()
            .map(|s| format!("\"{s}\""))
            .collect::<Vec<_>>()
            .join(", ")
    }

    fn manifest_of(
        id: &str,
        priority: i32,
        required: &[String],
        optional: &[String],
        load_after: &[String],
        load_before: &[String],
    ) -> Manifest {
        let mut text = format!(
            "schema = 1\n[addon]\nid = \"{id}\"\nname = \"{id}\"\nversion = \"1.0.0\"\nkind = \"library\"\nengine = \">=0.1\"\npriority = {priority}\n"
        );
        if !required.is_empty()
            || !optional.is_empty()
            || !load_after.is_empty()
            || !load_before.is_empty()
        {
            text.push_str("[dependencies]\n");
            for (key, items) in [
                ("required", required),
                ("optional", optional),
                ("load_after", load_after),
                ("load_before", load_before),
            ] {
                if !items.is_empty() {
                    text.push_str(&format!("{key} = [{}]\n", toml_list(items)));
                }
            }
        }
        parse_manifest(&text)
            .manifest
            .expect("synthetic manifest must parse")
    }

    pub(super) fn discovery_of(spec: &GraphSpec) -> Discovery {
        let candidates = (0..spec.ids.len())
            .map(|i| DiscoveredAddon {
                dir: PathBuf::from(format!("gwe-a7-synthetic/{}", spec.ids[i])),
                dir_name: spec.ids[i].clone(),
                manifest: Some(manifest_of(
                    &spec.ids[i],
                    spec.priorities[i],
                    &spec.required[i],
                    &spec.optional[i],
                    &spec.load_after[i],
                    &spec.load_before[i],
                )),
                diagnostics: Vec::new(),
                id: AddonId::parse(&spec.ids[i]).ok(),
                enabled: true,
                trust: None,
                priority_override: None,
                source: CandidateSource::AddonDir { dir_index: 0 },
                source_index: i,
                duplicate_of: None,
            })
            .collect();
        Discovery {
            candidates,
            diagnostics: Vec::new(),
            profile: None,
        }
    }

    fn edges_of(spec: &GraphSpec) -> Vec<GraphEdge> {
        let mut out = Vec::new();
        for (i, id) in spec.ids.iter().enumerate() {
            let Ok(own) = AddonId::parse(id) else {
                continue;
            };
            let mut push = |from: &str, to: &AddonId, kind: EdgeKind| {
                if let Ok(from) = AddonId::parse(from) {
                    out.push(GraphEdge {
                        from,
                        to: to.clone(),
                        kind,
                    });
                }
            };
            for dep in &spec.required[i] {
                push(dep, &own, EdgeKind::Required);
            }
            for dep in &spec.optional[i] {
                push(dep, &own, EdgeKind::Optional);
            }
            for dep in &spec.load_after[i] {
                push(dep, &own, EdgeKind::LoadAfter);
            }
            for dep in &spec.load_before[i] {
                if let Ok(to) = AddonId::parse(dep) {
                    out.push(GraphEdge {
                        from: own.clone(),
                        to,
                        kind: EdgeKind::LoadBefore,
                    });
                }
            }
        }
        out
    }

    fn active_work(n: usize) -> (Vec<usize>, Vec<Work>) {
        let work = (0..n)
            .map(|_| Work {
                state: AddonState::Active,
                reason: None,
            })
            .collect();
        ((0..n).collect(), work)
    }

    struct Lcg(u64);

    impl Lcg {
        fn next(&mut self) -> u64 {
            self.0 = self
                .0
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            self.0 >> 33
        }
        fn below(&mut self, n: usize) -> usize {
            (self.next() % n as u64) as usize
        }
    }

    fn random_spec(n: usize, seed: u64) -> GraphSpec {
        let mut spec = GraphSpec::new(n);
        let mut rng = Lcg(seed.wrapping_mul(0x9e3779b97f4a7c15) ^ 0x5deece66d);
        for i in 0..n {
            // A few duplicate ids exercise the id -> index table (last active
            // candidate wins, exactly like the old `BTreeMap::collect`).
            if n > 1 && rng.below(20) == 0 {
                spec.ids[i] = format!("n{}", rng.below(n));
            }
            spec.priorities[i] = (rng.below(4) as i32) - 1;
            for _ in 0..rng.below(4) {
                let target = format!("n{}", rng.below(n));
                spec.required[i].push(target.clone());
                if rng.below(4) == 0 {
                    spec.required[i].push(target);
                }
            }
            for _ in 0..rng.below(3) {
                if rng.below(6) == 0 {
                    spec.required[i].push("ghost_addon".to_string());
                } else {
                    spec.optional[i].push(format!("n{}", rng.below(n)));
                }
            }
            for _ in 0..rng.below(3) {
                spec.load_after[i].push(format!("n{}", rng.below(n)));
            }
            for _ in 0..rng.below(3) {
                spec.load_before[i].push(format!("n{}", rng.below(n)));
            }
        }
        spec
    }

    fn assert_same_order(spec: &GraphSpec) {
        let discovery = discovery_of(spec);
        let (active, work) = active_work(spec.ids.len());
        let edges = edges_of(spec);
        let mut new_diags = Vec::new();
        let got = order_active(&discovery, &work, &active, &edges, &mut new_diags);
        let mut ref_diags = Vec::new();
        let want = order_active_reference(&discovery, &work, &active, &edges, &mut ref_diags);
        assert_eq!(got, want, "order diverged from the reference implementation");
        assert_eq!(
            new_diags, ref_diags,
            "diagnostics diverged from the reference implementation"
        );
        // Both must be a permutation of the active set.
        let mut sorted = got.clone();
        sorted.sort_unstable();
        assert_eq!(sorted, active);
    }

    #[test]
    fn optimized_order_matches_reference_on_generated_graphs_1_to_64() {
        for n in 1..=64usize {
            for seed in 0..12u64 {
                let spec = random_spec(n, seed);
                assert_same_order(&spec);
            }
        }
    }

    #[test]
    fn optimized_order_matches_reference_on_fixed_cases() {
        // Empty active set.
        let discovery = discovery_of(&GraphSpec::new(0));
        let mut diags = Vec::new();
        assert!(order_active(&discovery, &[], &[], &[], &mut diags).is_empty());
        assert!(diags.is_empty());

        // Soft cycle with priority and discovery-order ties.
        let mut spec = GraphSpec::new(4);
        spec.priorities = vec![1, 1, 0, 1];
        spec.load_after[0].push("n1".to_string());
        spec.load_after[1].push("n2".to_string());
        spec.load_after[2].push("n0".to_string());
        assert_same_order(&spec);

        // Hard cycle (only reachable from the fallback branch of the old
        // implementation; required cycles are rejected before ordering).
        let mut spec = GraphSpec::new(3);
        spec.required[0].push("n1".to_string());
        spec.required[1].push("n0".to_string());
        spec.required[2].push("n0".to_string());
        assert_same_order(&spec);

        // Duplicated edges, self loops and unknown ids.
        let mut spec = GraphSpec::new(3);
        spec.required[1] = vec!["n0".to_string(), "n0".to_string()];
        spec.load_after[1] = vec!["n0".to_string(), "n0".to_string()];
        spec.load_before[0] = vec!["n0".to_string(), "missing".to_string()];
        assert_same_order(&spec);
    }

}
