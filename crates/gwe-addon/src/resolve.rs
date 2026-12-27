//! Deterministic dependency resolver and load-order computation (plan 45
//! §3.3, Q3, plan 82 §3 A2–A4).
//!
//! Input is the [`Discovery`] from [`crate::discovery::discover`]. The
//! resolver:
//!
//! 1. marks failed manifests, duplicates (`skipped`) and disabled addons;
//! 2. checks package integrity for the target or statically (missing Lua
//!    entries/contexts, layers, patches, native plugin presence) and marks
//!    unusable packages `failed` (plan 82 §3 A2);
//! 3. resolves `dependencies.required` (direct ids and virtual `provides`
//!    packages, grouped by unique owner and matched by tag/version) to a fixed
//!    point: missing / disabled / failed / version mismatch fail the dependent
//!    transitively; ambiguous providers are only decided after all
//!    determinable failures and cycles were excluded (plan 82 §3 A3);
//! 4. detects required dependency cycles (Tarjan SCC) and fails every addon
//!    in a cycle (`dependency cycle among: a, b`);
//! 5. records `conflicts` as warnings (addons stay active, plan 45 §3.1);
//!    an explicit profile `[conflicts]` rule records the winner and rule;
//! 6. orders active addons: `required` dependencies load first, then
//!    `load_after`/`load_before` and active `optional` dependencies as soft
//!    edges (soft cycles are broken deterministically with a warning), then
//!    `priority` (greater loads later = higher) and discovery order
//!    (earlier loads earlier). The final `rank = 0..N-1` is assigned in load
//!    order: **greater rank = higher priority** in VFS layers and registries.
//!
//! Every error/conflict message is deterministic and independent of hash-map
//! iteration order.

use std::collections::{BTreeMap, BTreeSet};

use gwe_registry::AddonId;

use crate::diagnostic::{codes, Diagnostic};
use crate::discovery::Discovery;
use crate::manifest::Manifest;
use crate::profile::Trust;
use crate::resolve_order::{
    build_by_id, build_by_provides, first_ambiguous_consumer, labels_of, order_active,
    propagate_required, resolve_target, tarjan, EdgeSet, GraphCtx,
};
use crate::target::{self as target_check, Target as TargetEnv};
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
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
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
    /// Winner selected by an explicit profile `[conflicts]` rule, if any.
    pub winner: Option<AddonId>,
    /// Profile rule that selected the winner (`pair:<id> = <winner>`), if any.
    pub rule: Option<String>,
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
    pub dir: std::path::PathBuf,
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
    /// Selected native library relative path (`native/<os>/<arch>/<name>.<ext>`).
    pub plugin_library: Option<String>,
    /// True when a declared plugin is unavailable (missing library or policy).
    pub plugin_disabled: bool,
    /// Effective Lua entry module for the resolved target side.
    pub lua_entry: Option<String>,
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
    /// Target environment used for validation (`None` for graph-only runs).
    pub target: Option<TargetEnv>,
    /// Profile slot choices that selected an active provider.
    pub slots: BTreeMap<String, String>,
    /// Active world pack id, when the profile names an installed active pack.
    pub pack: Option<AddonId>,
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
    TagMismatch {
        needed: String,
        available: Vec<String>,
    },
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

/// Resolve dependencies and load order from a discovery result (graph and
/// package-layout analysis only; target versions/OS are not checked).
pub fn resolve(discovery: &Discovery) -> Resolution {
    resolve_inner(discovery, None)
}

/// Resolve dependencies and load order and verify every active package
/// against an explicit target environment (plan 82 §3 A2): engine/API
/// versions, side, OS/architecture library variant and trust policy.
pub fn resolve_for_target(discovery: &Discovery, target: &TargetEnv) -> Resolution {
    resolve_inner(discovery, Some(target))
}

fn resolve_inner(discovery: &Discovery, target: Option<&TargetEnv>) -> Resolution {
    let n = discovery.candidates.len();
    let mut diagnostics: Vec<Diagnostic> = Vec::new();
    let mut work: Vec<Work> = Vec::with_capacity(n);
    for candidate in &discovery.candidates {
        if candidate.duplicate_of.is_some() {
            work.push(Work {
                state: AddonState::Skipped,
                reason: Some("duplicate addon id".to_string()),
            });
        } else if let Some(err) = candidate.diagnostics.iter().find(|d| d.is_error()) {
            work.push(Work {
                state: AddonState::Failed,
                reason: Some(err.message.clone()),
            });
        } else if candidate.manifest.is_none() {
            work.push(Work {
                state: AddonState::Failed,
                reason: Some("manifest validation failed".to_string()),
            });
        } else if !candidate.enabled {
            work.push(Work {
                state: AddonState::Disabled,
                reason: Some("disabled in profile".to_string()),
            });
        } else {
            work.push(Work {
                state: AddonState::Active,
                reason: None,
            });
        }
    }

    // Package/target checks (plan 82 §3 A2): the graph must never keep an
    // unusable package active. Results are recorded per candidate.
    let mut plugin_library: Vec<Option<String>> = vec![None; n];
    let mut plugin_disabled: Vec<bool> = vec![false; n];
    let mut lua_entry: Vec<Option<String>> = vec![None; n];
    for i in 0..n {
        if work[i].state != AddonState::Active {
            continue;
        }
        let Some(manifest) = &discovery.candidates[i].manifest else {
            continue;
        };
        let label = discovery.candidates[i].label().to_string();
        let check = target_check::check_addon(&discovery.candidates[i].dir, manifest, target);
        let first_error = check.first_error().map(|d| d.message.clone());
        for mut diag in check.diagnostics {
            diag.path = format!("addon.{label}.{}", diag.path);
            diagnostics.push(diag);
        }
        plugin_library[i] = check.plugin_library;
        plugin_disabled[i] = check.plugin_disabled;
        lua_entry[i] = check.lua_entry;
        if let Some(message) = first_error {
            work[i].state = AddonState::Failed;
            work[i].reason = Some(message);
        }
    }

    let by_id = build_by_id(discovery);
    let providers = build_by_provides(discovery);
    let empty_slots: BTreeMap<String, String> = BTreeMap::new();
    let slots_map: &BTreeMap<String, String> = discovery
        .profile
        .as_ref()
        .map(|p| &p.slots)
        .unwrap_or(&empty_slots);
    let ctx = GraphCtx {
        discovery,
        by_id: &by_id,
        providers: &providers,
        slots: slots_map,
    };

    // Required dependency closure to a fixed point (definite failures only).
    propagate_required(&mut work, &ctx, &mut diagnostics, false);

    // Required cycles (Tarjan SCC over active addons).
    loop {
        if !fail_required_cycles(&mut work, &ctx, &mut diagnostics) {
            break;
        }
        propagate_required(&mut work, &ctx, &mut diagnostics, false);
    }

    // Deferred ambiguity: an ambiguous provider only fails a consumer after
    // all determinable exclusions (failures, cycles) were applied. Failing one
    // consumer can remove a provider for another, so decisions are re-checked
    // after each step (plan 82 §3 A3).
    loop {
        let Some((idx, _dep_id, _providers, message)) = first_ambiguous_consumer(&work, &ctx) else {
            break;
        };
        let label = discovery.candidates[idx].label().to_string();
        work[idx].state = AddonState::Failed;
        work[idx].reason = Some(message.clone());
        diagnostics.push(Diagnostic::error(
            codes::RESOLVE_AMBIGUOUS_PROVIDER,
            format!("addon.{label}.dependencies.required"),
            message,
        ));
        propagate_required(&mut work, &ctx, &mut diagnostics, false);
    }

    // Final edges, conflicts and optional warnings among active addons.
    let active: Vec<usize> = (0..n).filter(|&i| work[i].state == AddonState::Active).collect();
    let mut edges = EdgeSet::new();
    let mut conflicts: Vec<DependencyConflict> = Vec::new();
    let mut conflict_keys: BTreeSet<(String, String)> = BTreeSet::new();
    let profile_conflicts = discovery.profile.as_ref().map(|p| &p.conflicts);
    for &i in &active {
        let candidate = &discovery.candidates[i];
        let label = candidate.label().to_string();
        let Some(manifest) = &candidate.manifest else {
            continue;
        };
        let own_id = candidate.id.clone().expect("active addon has an id");
        for dep in &manifest.dependencies.required {
            if let Target::Found(target) = resolve_target(dep, &work, &ctx) {
                if work[target].state == AddonState::Active {
                    edges.add(
                        discovery.candidates[target].id.clone().expect("id"),
                        own_id.clone(),
                        EdgeKind::Required,
                    );
                }
            }
        }
        for dep in &manifest.dependencies.optional {
            match resolve_target(dep, &work, &ctx) {
                Target::Found(target) if work[target].state == AddonState::Active => {
                    edges.add(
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
                Target::TagMismatch { needed, available } => {
                    diagnostics.push(Diagnostic::warning(
                        codes::RESOLVE_OPTIONAL_INCOMPATIBLE,
                        format!("addon.{label}.dependencies.optional"),
                        format!(
                            "optional dependency '{}' requires tag '{}' but providers declare: {}",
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
                let (winner, rule) = conflict_rule(profile_conflicts, &a, &b);
                let mut message = format!(
                    "'{}' conflicts with '{}' (declared by '{}')",
                    a.as_str(),
                    b.as_str(),
                    own_id.as_str()
                );
                if let (Some(winner), Some(rule)) = (&winner, &rule) {
                    message.push_str(&format!(
                        "; profile rule '{rule}' selects winner '{}'",
                        winner.as_str()
                    ));
                }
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
                    winner,
                    rule,
                });
            }
        }
        for id in &manifest.dependencies.load_after {
            if let Some(&target) = by_id.get(id.as_str()) {
                if work[target].state == AddonState::Active {
                    edges.add(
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
                    edges.add(
                        own_id.clone(),
                        id.clone(),
                        EdgeKind::LoadBefore,
                    );
                }
            }
        }
    }
    let mut edges = edges.into_edges();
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
    // Rank by candidate index (`None` when not active): O(N) instead of a map.
    let mut rank_of: Vec<Option<u16>> = vec![None; n];
    let mut active_order: Vec<AddonId> = Vec::new();
    for (rank, &idx) in rank_order.iter().enumerate() {
        rank_of[idx] = Some(rank as u16);
        active_order.push(
            discovery.candidates[idx]
                .id
                .clone()
                .expect("active addon id"),
        );
    }

    // Applied profile rules (slots/pack) among active addons: `by_id` holds
    // the single live candidate per id, so one lookup replaces the old scan of
    // the whole active list.
    let mut applied_slots: BTreeMap<String, String> = BTreeMap::new();
    if let Some(profile) = &discovery.profile {
        for (slot, provider) in &profile.slots {
            let is_active = by_id
                .get(provider.as_str())
                .is_some_and(|&idx| work[idx].state == AddonState::Active);
            if is_active {
                applied_slots.insert(slot.clone(), provider.clone());
            }
        }
    }
    let mut pack: Option<AddonId> = None;
    if let Some(profile) = &discovery.profile {
        if let Some(pack_raw) = &profile.pack {
            let pack_id = AddonId::parse(pack_raw).ok();
            let active_pack = pack_id.filter(|id| {
                by_id
                    .get(id.as_str())
                    .is_some_and(|&idx| work[idx].state == AddonState::Active)
            });
            match active_pack {
                Some(id) => pack = Some(id),
                None => diagnostics.push(Diagnostic::warning(
                    codes::PROFILE_PACK_MISSING,
                    "profile.pack",
                    format!("active pack '{pack_raw}' is not installed or not active"),
                )),
            }
        }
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
                rank: rank_of[i],
                priority: effective_priority,
                enabled: candidate.enabled,
                trust: candidate.trust,
                duplicate_of: candidate.duplicate_of,
                source_index: candidate.source_index,
                plugin_library: plugin_library[i].clone(),
                plugin_disabled: plugin_disabled[i],
                lua_entry: lua_entry[i].clone(),
            }
        })
        .collect();

    Resolution {
        addons,
        active_order,
        edges,
        conflicts,
        diagnostics,
        target: target.cloned(),
        slots: applied_slots,
        pack,
    }
}

fn conflict_rule(
    conflicts: Option<&BTreeMap<String, String>>,
    a: &AddonId,
    b: &AddonId,
) -> (Option<AddonId>, Option<String>) {
    let Some(conflicts) = conflicts else {
        return (None, None);
    };
    for member in [a, b] {
        let key = format!("pair:{}", member.as_str());
        if let Some(value) = conflicts.get(&key) {
            if value == a.as_str() {
                return (Some(a.clone()), Some(format!("{key} = {value}")));
            }
            if value == b.as_str() {
                return (Some(b.clone()), Some(format!("{key} = {value}")));
            }
        }
    }
    (None, None)
}

/// Fail every addon lying on a required dependency cycle. Returns true when
/// at least one addon was marked failed.
fn fail_required_cycles(
    work: &mut [Work],
    ctx: &GraphCtx<'_>,
    diagnostics: &mut Vec<Diagnostic>,
) -> bool {
    let n = work.len();
    let active: Vec<usize> = (0..n).filter(|&i| work[i].state == AddonState::Active).collect();
    let mut adjacency: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
    for &i in &active {
        let mut deps = Vec::new();
        if let Some(manifest) = &ctx.discovery.candidates[i].manifest {
            for dep in &manifest.dependencies.required {
                if let Target::Found(target) = resolve_target(dep, work, ctx) {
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
        return false;
    }
    cycles.sort_by_key(|comp| {
        let mut labels: Vec<String> = comp
            .iter()
            .map(|&i| ctx.discovery.candidates[i].label().to_string())
            .collect();
        labels.sort();
        labels
    });
    let mut changed = false;
    for comp in cycles {
        let mut labels: Vec<String> = comp
            .iter()
            .map(|&i| ctx.discovery.candidates[i].label().to_string())
            .collect();
        labels.sort();
        let msg = format!("dependency cycle among: {}", labels.join(", "));
        for &i in &comp {
            if work[i].state == AddonState::Active {
                work[i].state = AddonState::Failed;
                work[i].reason = Some(msg.clone());
                let label = ctx.discovery.candidates[i].label().to_string();
                diagnostics.push(Diagnostic::error(
                    codes::RESOLVE_CYCLE,
                    format!("addon.{label}.dependencies.required"),
                    msg.clone(),
                ));
                changed = true;
            }
        }
    }
    changed
}
