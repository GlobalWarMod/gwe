//! Deterministic dependency resolver and load-order computation (plan 45
//! §3.3, Q3).
//!
//! Input is the [`Discovery`] from [`crate::discovery::discover`]. The
//! resolver:
//!
//! 1. marks failed manifests, duplicates (`skipped`) and disabled addons;
//! 2. resolves `dependencies.required` (direct ids and virtual `provides`
//!    packages) to a fixed point: missing / disabled / failed / version
//!    mismatch / ambiguous provider fail the dependent transitively;
//! 3. detects required dependency cycles (Tarjan SCC) and fails every addon
//!    in a cycle (`dependency cycle among: a, b`);
//! 4. records `conflicts` as warnings (addons stay active, plan 45 §3.1);
//! 5. orders active addons: `required` dependencies load first, then
//!    `load_after`/`load_before` and active `optional` dependencies as soft
//!    edges (soft cycles are broken deterministically with a warning), then
//!    `priority` (greater loads later = higher) and discovery order
//!    (earlier loads earlier). The final `rank = 0..N-1` is assigned in load
//!    order: **greater rank = higher priority** in VFS layers and registries.
//!
//! Every error/conflict message is deterministic and independent of hash-map
//! iteration order.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use gwe_registry::AddonId;

use crate::diagnostic::{codes, Diagnostic};
use crate::discovery::Discovery;
use crate::manifest::Manifest;
use crate::profile::Trust;
use crate::resolve_order::{
    add_edge, build_by_id, build_by_provides, labels_of, order_active, propagate_required,
    resolve_target, tarjan,
};
use crate::version::Version;

/// Lifecycle state of a discovered addon after resolution.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AddonState {
    /// Will be mounted/loaded at its `rank`.
    Active,
    /// Disabled in the profile.
    Disabled,
    /// Invalid manifest, unresolved dependency, cycle or failed dependency.
    Failed,
    /// Duplicate id (first discovered addon wins).
    Skipped,
}

impl AddonState {
    /// Lower-case state name used by reports/CLI (`active`, `failed`, ...).
    pub fn name(&self) -> &'static str {
        match self {
            AddonState::Active => "active",
            AddonState::Disabled => "disabled",
            AddonState::Failed => "failed",
            AddonState::Skipped => "skipped",
        }
    }
}

/// Kind of a load-order edge (`from` loads before `to`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum EdgeKind {
    /// Hard `dependencies.required` edge.
    Required,
    /// Optional dependency that is installed and active.
    Optional,
    /// Soft `dependencies.load_after` edge.
    LoadAfter,
    /// Soft `dependencies.load_before` edge.
    LoadBefore,
}

impl EdgeKind {
    /// Name used in graph output.
    pub fn name(&self) -> &'static str {
        match self {
            EdgeKind::Required => "required",
            EdgeKind::Optional => "optional",
            EdgeKind::LoadAfter => "load_after",
            EdgeKind::LoadBefore => "load_before",
        }
    }
}

/// One order edge: `from` must load before `to`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GraphEdge {
    /// Earlier addon.
    pub from: AddonId,
    /// Later addon.
    pub to: AddonId,
    /// Edge kind.
    pub kind: EdgeKind,
}

/// A declared `conflicts` pair among active addons (warning, not an error).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DependencyConflict {
    /// First addon id (lexicographically smaller).
    pub a: AddonId,
    /// Second addon id.
    pub b: AddonId,
    /// Addon whose manifest declared the conflict.
    pub declared_by: AddonId,
    /// Human-readable description.
    pub message: String,
}

/// Resolved addon record (one per discovered candidate, in discovery order).
#[derive(Clone, Debug)]
pub struct ResolvedAddon {
    /// Addon id when known (manifest or profile entry).
    pub id: Option<AddonId>,
    /// Display label (id or folder name).
    pub label: String,
    /// Addon version when the manifest parsed.
    pub version: Option<Version>,
    /// Addon kind when the manifest parsed.
    pub kind: Option<String>,
    /// Validated manifest (cloned from discovery for host integration).
    pub manifest: Option<Manifest>,
    /// Package folder.
    pub dir: PathBuf,
    /// Final state.
    pub state: AddonState,
    /// Failure/skip/disable reason.
    pub reason: Option<String>,
    /// Load rank (`0..N-1` for active addons; greater = higher priority).
    pub rank: Option<u16>,
    /// Effective tie-break priority.
    pub priority: i32,
    /// Whether enabled in the profile (always true for explicit dirs).
    pub enabled: bool,
    /// Trust level assigned by the profile.
    pub trust: Option<Trust>,
    /// Index of the first candidate with the same id (duplicates only).
    pub duplicate_of: Option<usize>,
    /// Discovery sequence number.
    pub source_index: usize,
}

/// Result of [`resolve`].
#[derive(Clone, Debug, Default)]
pub struct Resolution {
    /// All candidates in discovery order.
    pub addons: Vec<ResolvedAddon>,
    /// Active addon ids in load order (`rank = 0..N-1`).
    pub active_order: Vec<AddonId>,
    /// Order edges among active addons (`from` loads before `to`).
    pub edges: Vec<GraphEdge>,
    /// Declared conflicts among active addons.
    pub conflicts: Vec<DependencyConflict>,
    /// Resolution diagnostics (errors and warnings).
    pub diagnostics: Vec<Diagnostic>,
}

impl Resolution {
    /// Iterate active addons in load order (ascending rank).
    pub fn active(&self) -> impl Iterator<Item = &ResolvedAddon> {
        self.active_order
            .iter()
            .filter_map(|id| self.get(id.as_str()))
    }

    /// Active addon ids in load order.
    pub fn order(&self) -> &[AddonId] {
        &self.active_order
    }

    /// First resolved record with the given id.
    pub fn get(&self, id: &str) -> Option<&ResolvedAddon> {
        self.addons
            .iter()
            .find(|a| a.id.as_ref().is_some_and(|i| i.as_str() == id))
    }

    /// Rank of an active addon.
    pub fn rank_of(&self, id: &str) -> Option<u16> {
        self.get(id).and_then(|a| a.rank)
    }

    /// True when at least one addon is `failed`.
    pub fn has_failures(&self) -> bool {
        self.addons
            .iter()
            .any(|a| a.state == AddonState::Failed)
    }

    /// Error diagnostics of the resolution.
    pub fn errors(&self) -> impl Iterator<Item = &Diagnostic> {
        self.diagnostics.iter().filter(|d| d.is_error())
    }

    /// Warning diagnostics of the resolution.
    pub fn warnings(&self) -> impl Iterator<Item = &Diagnostic> {
        self.diagnostics.iter().filter(|d| d.is_warning())
    }
}

pub(crate) struct Work {
    pub(crate) state: AddonState,
    pub(crate) reason: Option<String>,
}

pub(crate) enum Target {
    Found(usize),
    Missing,
    Disabled(usize),
    Failed(usize),
    VersionMismatch {
        actual: Version,
        needed: String,
    },
    Ambiguous(Vec<usize>),
}

/// Unified admission outcome of discovery + resolution (plan 82 §3 A1).
///
/// Single source of truth for reports (text/JSON), process exit codes and
/// lock publication: a working lock is only published and accepted when
/// `is_ok()` is true, i.e. there are no error diagnostics of discovery or
/// resolution and no failed addon.
#[derive(Clone, Debug)]
pub struct Admission {
    /// All diagnostics in report order: discovery-level, per-candidate
    /// (prefixed with `addon.<label>.`) and resolution diagnostics.
    pub diagnostics: Vec<Diagnostic>,
    /// Number of error diagnostics.
    pub errors: usize,
    /// Number of warning diagnostics.
    pub warnings: usize,
    /// True when at least one addon is in the `failed` state.
    pub resolution_failed: bool,
}

impl Admission {
    /// Evaluate the unified admission outcome for a discovery and resolution.
    pub fn evaluate(discovery: &Discovery, resolution: &Resolution) -> Self {
        let mut diagnostics = discovery.diagnostics.clone();
        for candidate in &discovery.candidates {
            let label = candidate.label().to_string();
            for diag in &candidate.diagnostics {
                let mut d = diag.clone();
                d.path = format!("addon.{label}.{}", d.path);
                diagnostics.push(d);
            }
        }
        diagnostics.extend(resolution.diagnostics.clone());
        let errors = diagnostics.iter().filter(|d| d.is_error()).count();
        let warnings = diagnostics.iter().filter(|d| d.is_warning()).count();
        let resolution_failed = resolution.has_failures();
        Self {
            diagnostics,
            errors,
            warnings,
            resolution_failed,
        }
    }

    /// True when discovery and resolution succeeded: no error diagnostics and
    /// no failed addon. Warnings, disabled addons and skipped duplicates do
    /// not block admission.
    pub fn is_ok(&self) -> bool {
        self.errors == 0 && !self.resolution_failed
    }
}

/// Resolve dependencies and load order from a discovery result.
pub fn resolve(discovery: &Discovery) -> Resolution {
    let n = discovery.candidates.len();
    let mut work: Vec<Work> = discovery
        .candidates
        .iter()
        .map(|candidate| {
            if candidate.duplicate_of.is_some() {
                Work {
                    state: AddonState::Skipped,
                    reason: Some("duplicate addon id".to_string()),
                }
            } else if candidate.manifest.is_none() {
                let reason = candidate
                    .diagnostics
                    .iter()
                    .find(|d| d.is_error())
                    .map(|d| d.message.clone())
                    .unwrap_or_else(|| "manifest validation failed".to_string());
                Work {
                    state: AddonState::Failed,
                    reason: Some(reason),
                }
            } else if !candidate.enabled {
                Work {
                    state: AddonState::Disabled,
                    reason: Some("disabled in profile".to_string()),
                }
            } else {
                Work {
                    state: AddonState::Active,
                    reason: None,
                }
            }
        })
        .collect();
    let mut diagnostics: Vec<Diagnostic> = Vec::new();
    let mut edges: Vec<GraphEdge> = Vec::new();

    let by_id = build_by_id(discovery);
    let by_provides = build_by_provides(discovery);

    // Required dependency closure to a fixed point.
    propagate_required(
        discovery,
        &mut work,
        &by_id,
        &by_provides,
        &mut diagnostics,
    );

    // Required cycles (Tarjan SCC over active addons).
    let mut changed = true;
    while changed {
        changed = false;
        let active: Vec<usize> = (0..n).filter(|&i| work[i].state == AddonState::Active).collect();
        let mut adjacency: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
        for &i in &active {
            let mut deps = Vec::new();
            if let Some(manifest) = &discovery.candidates[i].manifest {
                for dep in &manifest.dependencies.required {
                    if let Target::Found(target) =
                        resolve_target(dep, discovery, &work, &by_id, &by_provides)
                    {
                        if work[target].state == AddonState::Active {
                            deps.push(target);
                        }
                    }
                }
            }
            deps.sort_unstable();
            deps.dedup();
            adjacency.insert(i, deps);
        }
        let mut index = 0usize;
        let mut stack: Vec<usize> = Vec::new();
        let mut on_stack: BTreeSet<usize> = BTreeSet::new();
        let mut indices: BTreeMap<usize, usize> = BTreeMap::new();
        let mut low: BTreeMap<usize, usize> = BTreeMap::new();
        let mut components: Vec<Vec<usize>> = Vec::new();
        for &v in &active {
            if !indices.contains_key(&v) {
                tarjan(
                    v,
                    &adjacency,
                    &mut index,
                    &mut stack,
                    &mut on_stack,
                    &mut indices,
                    &mut low,
                    &mut components,
                );
            }
        }
        let mut cycles: Vec<Vec<usize>> = components
            .into_iter()
            .filter(|comp| {
                comp.len() > 1
                    || comp
                        .first()
                        .is_some_and(|v| adjacency.get(v).is_some_and(|d| d.contains(v)))
            })
            .collect();
        if cycles.is_empty() {
            break;
        }
        cycles.sort_by_key(|comp| {
            let mut labels: Vec<String> = comp
                .iter()
                .map(|&i| discovery.candidates[i].label().to_string())
                .collect();
            labels.sort();
            labels
        });
        for comp in cycles {
            let mut labels: Vec<String> = comp
                .iter()
                .map(|&i| discovery.candidates[i].label().to_string())
                .collect();
            labels.sort();
            let msg = format!("dependency cycle among: {}", labels.join(", "));
            for &i in &comp {
                if work[i].state == AddonState::Active {
                    work[i].state = AddonState::Failed;
                    work[i].reason = Some(msg.clone());
                    let label = discovery.candidates[i].label().to_string();
                    diagnostics.push(Diagnostic::error(
                        codes::RESOLVE_CYCLE,
                        format!("addon.{label}.dependencies.required"),
                        msg.clone(),
                    ));
                }
            }
            changed = true;
        }
        if changed {
            propagate_required(
                discovery,
                &mut work,
                &by_id,
                &by_provides,
                &mut diagnostics,
            );
        }
    }

    // Final edges, conflicts and optional warnings among active addons.
    let active: Vec<usize> = (0..n).filter(|&i| work[i].state == AddonState::Active).collect();
    let mut conflicts: Vec<DependencyConflict> = Vec::new();
    let mut conflict_keys: BTreeSet<(String, String)> = BTreeSet::new();
    for &i in &active {
        let candidate = &discovery.candidates[i];
        let label = candidate.label().to_string();
        let Some(manifest) = &candidate.manifest else {
            continue;
        };
        let own_id = candidate.id.clone().expect("active addon has an id");
        for dep in &manifest.dependencies.required {
            if let Target::Found(target) =
                resolve_target(dep, discovery, &work, &by_id, &by_provides)
            {
                if work[target].state == AddonState::Active {
                    add_edge(
                        &mut edges,
                        discovery.candidates[target].id.clone().expect("id"),
                        own_id.clone(),
                        EdgeKind::Required,
                    );
                }
            }
        }
        for dep in &manifest.dependencies.optional {
            match resolve_target(dep, discovery, &work, &by_id, &by_provides) {
                Target::Found(target) if work[target].state == AddonState::Active => {
                    add_edge(
                        &mut edges,
                        discovery.candidates[target].id.clone().expect("id"),
                        own_id.clone(),
                        EdgeKind::Optional,
                    );
                }
                Target::Found(target) => diagnostics.push(Diagnostic::warning(
                    codes::RESOLVE_OPTIONAL_MISSING,
                    format!("addon.{label}.dependencies.optional"),
                    format!(
                        "optional dependency '{}' is {} and is ignored",
                        dep.id,
                        work[target].state.name()
                    ),
                )),
                Target::Missing => diagnostics.push(Diagnostic::warning(
                    codes::RESOLVE_OPTIONAL_MISSING,
                    format!("addon.{label}.dependencies.optional"),
                    format!("optional dependency '{}' is not installed", dep.id),
                )),
                Target::Disabled(target) | Target::Failed(target) => diagnostics.push(
                    Diagnostic::warning(
                        codes::RESOLVE_OPTIONAL_MISSING,
                        format!("addon.{label}.dependencies.optional"),
                        format!(
                            "optional dependency '{}' is {} and is ignored",
                            dep.id,
                            work[target].state.name()
                        ),
                    ),
                ),
                Target::VersionMismatch { actual, needed } => {
                    diagnostics.push(Diagnostic::warning(
                        codes::RESOLVE_OPTIONAL_INCOMPATIBLE,
                        format!("addon.{label}.dependencies.optional"),
                        format!(
                            "optional dependency '{}' is version {actual}, needed {needed}",
                            dep.id
                        ),
                    ));
                }
                Target::Ambiguous(providers) => diagnostics.push(Diagnostic::warning(
                    codes::RESOLVE_OPTIONAL_INCOMPATIBLE,
                    format!("addon.{label}.dependencies.optional"),
                    format!(
                        "optional dependency '{}' has ambiguous providers: {}",
                        dep.id,
                        labels_of(discovery, &providers).join(", ")
                    ),
                )),
            }
        }
        for dep in &manifest.dependencies.conflicts {
            let Some(target) = by_id.get(&dep.id).copied() else {
                continue;
            };
            if target == i || work[target].state != AddonState::Active {
                continue;
            }
            let other_manifest = match &discovery.candidates[target].manifest {
                Some(m) => m,
                None => continue,
            };
            if let Some(range) = &dep.range {
                if !range.matches(&other_manifest.addon.version) {
                    continue;
                }
            }
            let other_id = discovery.candidates[target]
                .id
                .clone()
                .expect("active addon id");
            let (a, b) = if own_id.as_str() <= other_id.as_str() {
                (own_id.clone(), other_id.clone())
            } else {
                (other_id.clone(), own_id.clone())
            };
            let key = (a.as_str().to_string(), b.as_str().to_string());
            if conflict_keys.insert(key) {
                let message = format!(
                    "'{}' conflicts with '{}' (declared by '{}')",
                    a.as_str(),
                    b.as_str(),
                    own_id.as_str()
                );
                diagnostics.push(Diagnostic::warning(
                    codes::RESOLVE_CONFLICT,
                    format!("addon.{label}.dependencies.conflicts"),
                    message.clone(),
                ));
                conflicts.push(DependencyConflict {
                    a,
                    b,
                    declared_by: own_id.clone(),
                    message,
                });
            }
        }
        for id in &manifest.dependencies.load_after {
            if let Some(&target) = by_id.get(id.as_str()) {
                if work[target].state == AddonState::Active {
                    add_edge(
                        &mut edges,
                        id.clone(),
                        own_id.clone(),
                        EdgeKind::LoadAfter,
                    );
                }
            }
        }
        for id in &manifest.dependencies.load_before {
            if let Some(&target) = by_id.get(id.as_str()) {
                if work[target].state == AddonState::Active {
                    add_edge(
                        &mut edges,
                        own_id.clone(),
                        id.clone(),
                        EdgeKind::LoadBefore,
                    );
                }
            }
        }
    }
    conflicts.sort_by(|x, y| {
        (x.a.as_str(), x.b.as_str())
            .cmp(&(y.a.as_str(), y.b.as_str()))
    });
    edges.sort_by(|x, y| {
        (x.from.as_str(), x.to.as_str(), x.kind).cmp(&(y.from.as_str(), y.to.as_str(), y.kind))
    });

    // Order active addons: required deps first, then soft edges, priority and
    // discovery order; soft cycles are broken deterministically.
    let rank_order = order_active(discovery, &work, &active, &edges, &mut diagnostics);
    let mut rank_of: BTreeMap<usize, u16> = BTreeMap::new();
    let mut active_order: Vec<AddonId> = Vec::new();
    for (rank, &idx) in rank_order.iter().enumerate() {
        rank_of.insert(idx, rank as u16);
        active_order.push(
            discovery.candidates[idx]
                .id
                .clone()
                .expect("active addon id"),
        );
    }

    let addons: Vec<ResolvedAddon> = discovery
        .candidates
        .iter()
        .enumerate()
        .map(|(i, candidate)| {
            let manifest = candidate.manifest.clone();
            let effective_priority = candidate.priority_override.unwrap_or_else(|| {
                manifest
                    .as_ref()
                    .map(|m| m.addon.priority)
                    .unwrap_or(0)
            });
            ResolvedAddon {
                id: candidate.id.clone(),
                label: candidate.label().to_string(),
                version: manifest.as_ref().map(|m| m.addon.version.clone()),
                kind: manifest.as_ref().map(|m| m.addon.kind.clone()),
                manifest,
                dir: candidate.dir.clone(),
                state: work[i].state,
                reason: work[i].reason.clone(),
                rank: rank_of.get(&i).copied(),
                priority: effective_priority,
                enabled: candidate.enabled,
                trust: candidate.trust,
                duplicate_of: candidate.duplicate_of,
                source_index: candidate.source_index,
            }
        })
        .collect();

    Resolution {
        addons,
        active_order,
        edges,
        conflicts,
        diagnostics,
    }
}
