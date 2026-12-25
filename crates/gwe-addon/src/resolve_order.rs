//! Target resolution, dependency propagation and deterministic load ordering
//! helpers of the addon resolver (plan 45 §3.3).

use std::collections::{BTreeMap, BTreeSet};

use gwe_registry::AddonId;

use crate::diagnostic::{codes, Diagnostic};
use crate::discovery::Discovery;
use crate::manifest::DependencySpec;
use crate::resolve::{AddonState, EdgeKind, GraphEdge, Target, Work};
use crate::version::{Version, VersionRange};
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

pub(crate) fn build_by_provides(discovery: &Discovery) -> BTreeMap<String, Vec<usize>> {
    let mut map: BTreeMap<String, Vec<usize>> = BTreeMap::new();
    for (i, candidate) in discovery.candidates.iter().enumerate() {
        if candidate.duplicate_of.is_some() {
            continue;
        }
        let Some(manifest) = &candidate.manifest else {
            continue;
        };
        for provides in &manifest.dependencies.provides {
            map.entry(provides.name.clone()).or_default().push(i);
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

pub(crate) fn resolve_target(
    dep: &DependencySpec,
    discovery: &Discovery,
    work: &[Work],
    by_id: &BTreeMap<String, usize>,
    by_provides: &BTreeMap<String, Vec<usize>>,
) -> Target {
    if let Some(&idx) = by_id.get(&dep.id) {
        return check_direct(dep, discovery, work, idx);
    }
    let Some(providers) = by_provides.get(&dep.id) else {
        return Target::Missing;
    };
    let mut active_providers: Vec<usize> = providers
        .iter()
        .copied()
        .filter(|&idx| work[idx].state == AddonState::Active)
        .collect();
    active_providers.sort_unstable();
    if active_providers.is_empty() {
        if let Some(&idx) = providers
            .iter()
            .find(|&&idx| work[idx].state == AddonState::Disabled)
        {
            return Target::Disabled(idx);
        }
        if let Some(&idx) = providers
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
        .filter(|&idx| range_ok(&dep.range, &target_version(discovery, idx)))
        .collect();
    if matching.len() == 1 {
        return Target::Found(matching[0]);
    }
    if matching.len() > 1 {
        return Target::Ambiguous(matching);
    }
    let first = active_providers[0];
    Target::VersionMismatch {
        actual: target_version(discovery, first),
        needed: dep
            .range
            .as_ref()
            .map(|r| r.raw().to_string())
            .unwrap_or_default(),
    }
}

pub(crate) fn check_direct(dep: &DependencySpec, discovery: &Discovery, work: &[Work], idx: usize) -> Target {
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

pub(crate) fn propagate_required(
    discovery: &Discovery,
    work: &mut [Work],
    by_id: &BTreeMap<String, usize>,
    by_provides: &BTreeMap<String, Vec<usize>>,
    diagnostics: &mut Vec<Diagnostic>,
) {
    loop {
        let mut changed = false;
        for i in 0..work.len() {
            if work[i].state != AddonState::Active {
                continue;
            }
            let Some(manifest) = &discovery.candidates[i].manifest else {
                continue;
            };
            let label = discovery.candidates[i].label().to_string();
            let mut failure: Option<(&'static str, String)> = None;
            for dep in &manifest.dependencies.required {
                match resolve_target(dep, discovery, work, by_id, by_provides) {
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
                                discovery.candidates[target].label()
                            ),
                        ));
                    }
                    Target::Failed(target) => {
                        failure = Some((
                            codes::RESOLVE_DEPENDENCY_FAILED,
                            format!(
                                "dependency '{}' is failed",
                                discovery.candidates[target].label()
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
                        failure = Some((
                            codes::RESOLVE_AMBIGUOUS_PROVIDER,
                            format!(
                                "ambiguous provider for dependency '{}': {}",
                                dep.id,
                                labels_of(discovery, &providers).join(", ")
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
            }
        }
        if !changed {
            break;
        }
    }
}

pub(crate) fn add_edge(edges: &mut Vec<GraphEdge>, from: AddonId, to: AddonId, kind: EdgeKind) {
    if let Some(existing) = edges
        .iter_mut()
        .find(|e| e.from == from && e.to == to && e.kind == kind)
    {
        let _ = existing;
        return;
    }
    edges.push(GraphEdge { from, to, kind });
}

pub(crate) fn order_active(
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
            // Should be unreachable: required cycles are failed beforehand.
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
        for &s in succs.get(&chosen).into_iter().flatten() {
            let _ = s;
        }
        // A node waiting on a soft edge to an already placed node becomes
        // ready automatically via `placed` checks above.
        let _ = work;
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