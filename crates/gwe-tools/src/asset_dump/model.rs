//! Diagnostic model of the strict asset check (`gwe-asset-dump --strict`,
//! plan 81, V1 + the report skeleton of V2).
//!
//! * The unit of account is `(resource, stage, nested id, code)`: one
//!   [`Diagnostic`] per unit. A repeat of the same refusal only raises
//!   [`Diagnostic::occurrences`]; it never adds a second diagnostic, so the
//!   unique count does not depend on how many examples are printed.
//! * A resource carries at most one outcome per [`Stage`]; the heaviest status
//!   (see [`Status::rank`]) is the resource verdict, the diagnostics stay
//!   separate.
//! * [`Baseline`] holds acknowledged violations: a diagnostic matches an entry
//!   only when profile, stage, code and resource are all equal.

use std::collections::BTreeMap;
use std::path::Path;

pub const SCHEMA_NAME: &str = "gwe-asset-check/1";
pub const SCHEMA_VERSION: u32 = 1;

/// Resource class, used by the stage table and by the profile.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub enum Kind {
    Ltx,
    Level,
    Spawn,
    Ogf,
    Omf,
    Dds,
    Thm,
}

impl Kind {
    pub const ALL: [Kind; 7] = [
        Kind::Ltx,
        Kind::Level,
        Kind::Spawn,
        Kind::Ogf,
        Kind::Omf,
        Kind::Dds,
        Kind::Thm,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Kind::Ltx => "ltx",
            Kind::Level => "level",
            Kind::Spawn => "spawn",
            Kind::Ogf => "ogf",
            Kind::Omf => "omf",
            Kind::Dds => "dds",
            Kind::Thm => "thm",
        }
    }

    pub fn parse(s: &str) -> Option<Kind> {
        Kind::ALL.iter().copied().find(|k| k.as_str() == s)
    }
}

/// Check stage of a resource (plan 81 V2: обнаружен → прочитан → разобран →
/// проверены ссылки → подготовлен ресурс потребителя → проверено значение).
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub enum Stage {
    Discovered,
    Read,
    Parsed,
    References,
    Prepared,
    Values,
}

pub const STAGES: [Stage; 6] = [
    Stage::Discovered,
    Stage::Read,
    Stage::Parsed,
    Stage::References,
    Stage::Prepared,
    Stage::Values,
];

impl Stage {
    pub fn as_str(self) -> &'static str {
        match self {
            Stage::Discovered => "discovered",
            Stage::Read => "read",
            Stage::Parsed => "parsed",
            Stage::References => "references",
            Stage::Prepared => "prepared",
            Stage::Values => "values",
        }
    }

    pub fn index(self) -> usize {
        match self {
            Stage::Discovered => 0,
            Stage::Read => 1,
            Stage::Parsed => 2,
            Stage::References => 3,
            Stage::Prepared => 4,
            Stage::Values => 5,
        }
    }

    pub fn parse(s: &str) -> Option<Stage> {
        STAGES.iter().copied().find(|stage| stage.as_str() == s)
    }
}

/// Outcome of one resource at one stage. The names follow plan 81 V2: the
/// skip statuses are kept apart from "passed" and from "failed".
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Status {
    /// Stage ran to completion on the whole resource.
    Passed,
    /// Stage ran, but a part of the resource was skipped (warning diagnostics).
    Partial,
    /// A substituted reader/asset was used instead of the original.
    Replaced,
    /// The reader does not support this resource/format.
    Unsupported,
    /// The stage was cut by a limit (prefix read, sample selection, ...).
    SkippedLimit,
    /// The resource is not part of the profile (optional format absent).
    AbsentProfile,
    /// The stage was not attempted by the tool.
    NotChecked,
    /// The stage refused the resource (an error diagnostic exists).
    Failed,
}

impl Status {
    pub const ALL: [Status; 8] = [
        Status::Passed,
        Status::Partial,
        Status::Replaced,
        Status::Unsupported,
        Status::SkippedLimit,
        Status::AbsentProfile,
        Status::NotChecked,
        Status::Failed,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Status::Passed => "passed",
            Status::Partial => "partial",
            Status::Replaced => "replaced",
            Status::Unsupported => "unsupported",
            Status::SkippedLimit => "skipped_limit",
            Status::AbsentProfile => "absent_profile",
            Status::NotChecked => "not_checked",
            Status::Failed => "failed",
        }
    }
    pub fn index(self) -> usize {
        match self {
            Status::Passed => 0,
            Status::Partial => 1,
            Status::Replaced => 2,
            Status::Unsupported => 3,
            Status::SkippedLimit => 4,
            Status::AbsentProfile => 5,
            Status::NotChecked => 6,
            Status::Failed => 7,
        }
    }

    /// Heaviest-status order used for the per-resource verdict: a higher rank
    /// wins (`Failed` is the heaviest, `Passed` the lightest). A stage that was
    /// never attempted (`NotChecked`) or is absent by profile stays below a
    /// partial/limited outcome, because it says nothing about the data.
    pub fn rank(self) -> u8 {
        match self {
            Status::Passed => 0,
            Status::NotChecked => 1,
            Status::AbsentProfile => 2,
            Status::Replaced => 3,
            Status::Partial => 4,
            Status::SkippedLimit => 5,
            Status::Unsupported => 6,
            Status::Failed => 7,
        }
    }

    /// A status that counts as a skipped mandatory stage (plan 81 V2: "для
    /// нового пропуска обязательного этапа — ошибка CI"). `Unsupported` is a
    /// reader limitation with its own status and is not a skip; `Failed` is
    /// already reported by its own diagnostics.
    pub fn is_skip(self) -> bool {
        matches!(
            self,
            Status::Partial | Status::SkippedLimit | Status::AbsentProfile | Status::NotChecked
        )
    }
}

/// Severity of a diagnostic. `Error` is a mandatory refusal (fails the
/// profile unless excused), `Warning` is a deviation that is reported but
/// does not change the exit code.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub enum Severity {
    Warning,
    Error,
}

impl Severity {
    pub fn as_str(self) -> &'static str {
        match self {
            Severity::Warning => "warning",
            Severity::Error => "error",
        }
    }
}

/// Identity of a diagnostic: resource file + stage + nested id (record, node,
/// chunk, motion, texture ...) + stable reason code.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub struct DiagnosticKey {
    pub resource: String,
    pub stage: Stage,
    pub nested: String,
    pub code: &'static str,
}

impl DiagnosticKey {
    pub fn new(resource: &str, stage: Stage, nested: &str, code: &'static str) -> Self {
        Self {
            resource: resource.to_owned(),
            stage,
            nested: nested.to_owned(),
            code,
        }
    }
}

#[derive(Clone, Debug)]
pub struct Diagnostic {
    pub key: DiagnosticKey,
    pub severity: Severity,
    /// First observed message (details are never part of the identity).
    pub message: String,
    /// How many times the same key was reported; the unique diagnostic stays one.
    pub occurrences: usize,
    /// Covered by a baseline entry.
    pub excused: bool,
}

impl Diagnostic {
    pub fn is_new_error(&self) -> bool {
        self.severity == Severity::Error && !self.excused
    }

    pub fn is_new_warning(&self) -> bool {
        self.severity == Severity::Warning && !self.excused
    }
}

#[derive(Clone, Debug)]
pub struct ResourceRecord {
    pub path: String,
    pub kind: Kind,
    pub bytes: u64,
    stages: [Option<Status>; 6],
}

impl ResourceRecord {
    pub fn status(&self, stage: Stage) -> Option<Status> {
        self.stages[stage.index()]
    }

    /// The single final status of the file: the heaviest stage outcome.
    pub fn worst(&self) -> Status {
        self.stages
            .iter()
            .flatten()
            .copied()
            .max_by_key(|s| s.rank())
            .unwrap_or(Status::Passed)
    }
}

/// One row of the aggregated stage table.
#[derive(Clone, Debug)]
pub struct StageRow {
    pub kind: Kind,
    pub stage: Stage,
    /// Counts indexed by [`Status::index`].
    pub counts: [usize; 8],
    pub total: usize,
}

#[derive(Clone, Debug, Default)]
pub struct Store {
    pub(super) inventory: Option<super::inventory::Inventory>,
    diagnostics: BTreeMap<DiagnosticKey, Diagnostic>,
    resources: BTreeMap<String, ResourceRecord>,
    incomplete: bool,
}

impl Store {
    pub fn new() -> Self {
        Self::default()
    }

    /// Register a resource (discovered file) with its byte size.
    pub fn register(&mut self, path: &str, kind: Kind, bytes: u64) {
        self.resources
            .entry(path.to_owned())
            .or_insert_with(|| ResourceRecord {
                path: path.to_owned(),
                kind,
                bytes,
                stages: [None; 6],
            });
    }

    /// Merge a stage outcome, keeping the heaviest status seen.
    pub fn stage(&mut self, path: &str, stage: Stage, status: Status) {
        if let Some(rec) = self.resources.get_mut(path) {
            let slot = &mut rec.stages[stage.index()];
            let keep = match *slot {
                Some(old) if old.rank() >= status.rank() => old,
                _ => status,
            };
            *slot = Some(keep);
        }
    }

    pub fn pass(&mut self, path: &str, stage: Stage) {
        self.stage(path, stage, Status::Passed);
    }

    pub fn has_resource(&self, path: &str) -> bool {
        self.resources.contains_key(path)
    }

    /// Add a diagnostic; a repeated key only increments `occurrences`.
    pub fn diag(&mut self, key: DiagnosticKey, severity: Severity, message: impl Into<String>) {
        if let Some(existing) = self.diagnostics.get_mut(&key) {
            existing.occurrences += 1;
            if severity > existing.severity {
                existing.severity = severity;
            }
            return;
        }
        self.diagnostics.insert(
            key.clone(),
            Diagnostic {
                key,
                severity,
                message: message.into(),
                occurrences: 1,
                excused: false,
            },
        );
    }

    /// Report a diagnostic at `resource`/`stage` and fold its severity into the
    /// stage outcome: an error makes the stage `Failed`, a warning `Partial`.
    pub fn report_at(
        &mut self,
        resource: &str,
        stage: Stage,
        nested: &str,
        code: &'static str,
        severity: Severity,
        message: impl Into<String>,
    ) {
        self.diag(
            DiagnosticKey::new(resource, stage, nested, code),
            severity,
            message,
        );
        let status = match severity {
            Severity::Error => Status::Failed,
            Severity::Warning => Status::Partial,
        };
        self.stage(resource, stage, status);
    }

    pub fn mark_incomplete(&mut self) {
        self.incomplete = true;
    }

    /// The survey could not cover the whole root (unreadable directory, a
    /// baseline resource missing on disk): the verdict is "incomplete".
    pub fn is_incomplete(&self) -> bool {
        self.incomplete
    }

    pub fn resources(&self) -> impl Iterator<Item = &ResourceRecord> {
        self.resources.values()
    }

    pub fn resource_count(&self) -> usize {
        self.resources.len()
    }

    pub fn total_bytes(&self) -> u64 {
        self.resources.values().map(|r| r.bytes).sum()
    }

    pub fn diagnostics(&self) -> impl Iterator<Item = &Diagnostic> {
        self.diagnostics.values()
    }

    pub fn unique_diagnostics(&self) -> usize {
        self.diagnostics.len()
    }

    pub fn occurrences(&self) -> usize {
        self.diagnostics.values().map(|d| d.occurrences).sum()
    }

    pub fn count_errors(&self) -> usize {
        self.diagnostics
            .values()
            .filter(|d| d.severity == Severity::Error)
            .count()
    }

    pub fn count_warnings(&self) -> usize {
        self.diagnostics
            .values()
            .filter(|d| d.severity == Severity::Warning)
            .count()
    }

    pub fn count_new_errors(&self) -> usize {
        self.diagnostics.values().filter(|d| d.is_new_error()).count()
    }

    pub fn count_new_warnings(&self) -> usize {
        self.diagnostics
            .values()
            .filter(|d| d.is_new_warning())
            .count()
    }

    pub fn count_excused(&self) -> usize {
        self.diagnostics.values().filter(|d| d.excused).count()
    }

    /// Aggregated stage table, one row per `(kind, stage)` that has at least
    /// one resource outcome.
    pub fn stage_table(&self) -> Vec<StageRow> {
        let mut rows: BTreeMap<(Kind, Stage), StageRow> = BTreeMap::new();
        for rec in self.resources.values() {
            for stage in STAGES {
                let Some(status) = rec.status(stage) else { continue };
                let row = rows.entry((rec.kind, stage)).or_insert_with(|| StageRow {
                    kind: rec.kind,
                    stage,
                    counts: [0; 8],
                    total: 0,
                });
                row.counts[status.index()] += 1;
                row.total += 1;
            }
        }
        rows.into_values().collect()
    }

    /// Mark the stages the tool did not attempt (`prepared`, `values`) as
    /// `not_checked` for every resource that was actually examined.
    pub fn fill_unchecked(&mut self) {
        for rec in self.resources.values_mut() {
            let examined = rec
                .stages
                .iter()
                .flatten()
                .any(|s| *s != Status::AbsentProfile);
            if !examined {
                continue;
            }
            for stage in [Stage::Prepared, Stage::Values] {
                if rec.stages[stage.index()].is_none() {
                    rec.stages[stage.index()] = Some(Status::NotChecked);
                }
            }
        }
    }

    /// Final per-file status distribution (one status per resource).
    pub fn worst_status_counts(&self) -> [usize; 8] {
        let mut counts = [0usize; 8];
        for rec in self.resources.values() {
            counts[rec.worst().index()] += 1;
        }
        counts
    }
}

/// One acknowledged violation: `profile`, `stage`, `code`, `resource`
/// (+ free-form note for the owner / removal condition).
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub struct BaselineEntry {
    pub profile: String,
    pub stage: Stage,
    pub code: String,
    pub resource: String,
    pub note: String,
    /// Delivery profiles identify the nested reference and engine version.
    pub target: Option<(String, String)>,
}

/// Baseline / exception file (TSV, `#` comments):
/// `profile<TAB>stage<TAB>code<TAB>resource[<TAB>note]`.
#[derive(Clone, Debug)]
pub struct Baseline {
    /// File name only (never an absolute path).
    pub label: String,
    pub entries: Vec<BaselineEntry>,
}

impl Baseline {
    pub fn parse(label: &str, text: &str) -> Result<Self, String> {
        let mut entries: Vec<BaselineEntry> = Vec::new();
        for (idx, raw) in text.lines().enumerate() {
            let line = raw.trim_end_matches(['\r', '\n']);
            let trimmed = line.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                continue;
            }
            let cols: Vec<&str> = line.split('\t').map(|c| c.trim()).collect();
            if cols.len() < 4 {
                return Err(format!(
                    "baseline line {}: expected profile<TAB>stage<TAB>code<TAB>resource[<TAB>note], got {} column(s)",
                    idx + 1,
                    cols.len()
                ));
            }
            let stage = Stage::parse(cols[1])
                .ok_or_else(|| format!("baseline line {}: unknown stage '{}'", idx + 1, cols[1]))?;
            if cols[2].is_empty() || cols[3].is_empty() || cols[0].is_empty() {
                return Err(format!(
                    "baseline line {}: profile, code and resource must not be empty",
                    idx + 1
                ));
            }
            let target = match cols.len() {
                4 | 5 => None,
                7 if !cols[4].is_empty() && !cols[6].is_empty() => {
                    Some((cols[5].to_owned(), cols[6].to_owned()))
                }
                _ => return Err(format!("baseline line {}: expected 4, 5 or 7 columns including a note and version for delivery", idx+1)),
            };
            let entry = BaselineEntry {
                profile: cols[0].to_owned(),
                stage,
                code: cols[2].to_owned(),
                resource: normalize_resource(cols[3]),
                note: cols.get(4).map(|s| (*s).to_owned()).unwrap_or_default(),
                target,
            };
            if entries.contains(&entry) {
                continue;
            }
            entries.push(entry);
        }
        entries.sort();
        Ok(Self {
            label: label.to_owned(),
            entries,
        })
    }
}

/// Match diagnostics against the baseline entries of the current profile.
///
/// * a diagnostic with an equal `(profile, stage, code, resource)` is
///   `excused`;
/// * an entry of the current profile that matches nothing is "stale" (the
///   exception disappeared) and is recorded as a `baseline.stale_entry`
///   warning;
/// * entries of other profiles are ignored.
pub fn apply_baseline(store: &mut Store, baseline: &Baseline, profile: &str) -> BaselineOutcome {
    let mut used = vec![false; baseline.entries.len()];
    for diag in store.diagnostics.values_mut() {
        for (i, entry) in baseline.entries.iter().enumerate() {
            if entry.profile != profile {
                continue;
            }
            if entry.stage == diag.key.stage
                && entry.resource == diag.key.resource
                && entry.code == diag.key.code
                && entry.target.as_ref().is_none_or(|(nested, version)| {
                    nested == &diag.key.nested && version == env!("CARGO_PKG_VERSION")
                })
            {
                diag.excused = true;
                used[i] = true;
            }
        }
    }
    let mut stale: Vec<BaselineEntry> = Vec::new();
    let mut matched = 0usize;
    for (i, entry) in baseline.entries.iter().enumerate() {
        if entry.profile != profile {
            continue;
        }
        if used[i] {
            matched += 1;
        } else {
            stale.push(entry.clone());
        }
    }
    for entry in &stale {
        store.diag(
            DiagnosticKey::new(&entry.resource, entry.stage,
                entry.target.as_ref().map_or("", |(nested, _)| nested), "baseline.stale_entry"),
            Severity::Warning,
            format!(
                "baseline entry no longer observed: code '{}' (stage '{}', profile '{}')",
                entry.code,
                entry.stage.as_str(),
                entry.profile
            ),
        );
    }
    BaselineOutcome {
        label: baseline.label.clone(),
        entries: baseline.entries.len(),
        matched,
        stale,
    }
}

#[derive(Clone, Debug)]
pub struct BaselineOutcome {
    pub label: String,
    pub entries: usize,
    pub matched: usize,
    pub stale: Vec<BaselineEntry>,
}

/// Normalise a virtual resource path: forward slashes, no leading `./`.
pub fn normalize_resource(s: &str) -> String {
    let mut out = s.trim().replace('\\', "/");
    while let Some(rest) = out.strip_prefix("./") {
        out = rest.to_owned();
    }
    while let Some(rest) = out.strip_prefix('/') {
        out = rest.to_owned();
    }
    out
}

/// FNV-1a 64 (deterministic, dependency-free run identifier).
pub fn fnv1a64(bytes: &[u8]) -> u64 {
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    for &b in bytes {
        h ^= b as u64;
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

/// Strip local absolute paths from a message: the canonical report must not
/// contain them. Also folds the text to one line and caps its length.
pub fn sanitize_message(root: &Path, message: &str) -> String {
    let mut out = message.to_owned();
    let raw = root.display().to_string();
    for variant in [raw.clone(), raw.replace('\\', "/"), raw.replace('/', "\\")] {
        if variant.is_empty() {
            continue;
        }
        out = replace_case_insensitive(&out, &variant, "<root>");
    }
    let out = out.replace('\r', " ").replace('\n', " ");
    const MAX: usize = 240;
    if out.chars().count() > MAX {
        let cut: String = out.chars().take(MAX - 3).collect();
        format!("{cut}...")
    } else {
        out
    }
}

fn replace_case_insensitive(haystack: &str, needle: &str, replacement: &str) -> String {
    let hay_lower = haystack.to_ascii_lowercase();
    let needle_lower = needle.to_ascii_lowercase();
    let mut out = String::with_capacity(haystack.len());
    let mut pos = 0usize;
    while let Some(rel) = hay_lower[pos..].find(&needle_lower) {
        let start = pos + rel;
        out.push_str(&haystack[pos..start]);
        out.push_str(replacement);
        pos = start + needle.len();
    }
    out.push_str(&haystack[pos..]);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repeated_refusal_keeps_one_diagnostic_and_counts_occurrences() {
        let mut store = Store::new();
        store.register("meshes/a.ogf", Kind::Ogf, 10);
        for _ in 0..9 {
            store.report_at("meshes/a.ogf", Stage::Parsed, "", "ogf.parse_error", Severity::Error, "bad");
        }
        assert_eq!(store.unique_diagnostics(), 1);
        assert_eq!(store.occurrences(), 9);
        assert_eq!(store.count_errors(), 1);
        assert_eq!(
            store.resources().next().unwrap().worst(),
            Status::Failed
        );
    }

    #[test]
    fn distinct_resources_stay_distinct_diagnostics() {
        let mut store = Store::new();
        for i in 0..9 {
            let path = format!("meshes/bad_{i}.ogf");
            store.register(&path, Kind::Ogf, 4);
            store.report_at(&path, Stage::Parsed, "", "ogf.parse_error", Severity::Error, "bad");
        }
        assert_eq!(store.unique_diagnostics(), 9);
        assert_eq!(store.occurrences(), 9);
        assert_eq!(store.count_new_errors(), 9);
    }

    #[test]
    fn stage_status_keeps_the_heaviest_outcome() {
        let mut store = Store::new();
        store.register("x.dds", Kind::Dds, 128);
        store.stage("x.dds", Stage::Values, Status::Unsupported);
        store.stage("x.dds", Stage::Values, Status::Passed);
        assert_eq!(
            store.resources().next().unwrap().status(Stage::Values),
            Some(Status::Unsupported)
        );
        store.stage("x.dds", Stage::Parsed, Status::Failed);
        store.pass("x.dds", Stage::Parsed);
        assert_eq!(store.resources().next().unwrap().worst(), Status::Failed);
    }

    #[test]
    fn skip_statuses_are_separated_from_failed_and_unsupported() {
        assert!(Status::Partial.is_skip());
        assert!(Status::SkippedLimit.is_skip());
        assert!(Status::AbsentProfile.is_skip());
        assert!(Status::NotChecked.is_skip());
        assert!(!Status::Unsupported.is_skip());
        assert!(!Status::Failed.is_skip());
        assert!(!Status::Passed.is_skip());
        assert!(Status::Failed.rank() > Status::Unsupported.rank());
        assert!(Status::Passed.rank() < Status::NotChecked.rank());
    }

    #[test]
    fn stage_table_and_worst_counts_are_aggregated() {
        let mut store = Store::new();
        store.register("a.ogf", Kind::Ogf, 1);
        store.register("b.ogf", Kind::Ogf, 1);
        store.pass("a.ogf", Stage::Parsed);
        store.report_at("b.ogf", Stage::Parsed, "", "ogf.parse_error", Severity::Error, "x");
        let table = store.stage_table();
        assert_eq!(table.len(), 1);
        assert_eq!(table[0].counts[Status::Passed.index()], 1);
        assert_eq!(table[0].counts[Status::Failed.index()], 1);
        assert_eq!(table[0].total, 2);
        let worst = store.worst_status_counts();
        assert_eq!(worst[Status::Passed.index()], 1);
        assert_eq!(worst[Status::Failed.index()], 1);
    }

    #[test]
    fn baseline_matches_only_equal_profile_stage_code_and_resource() {
        let text = "\
# gwe-asset-dump baseline v1
gw-default\tparsed\togf.parse_error\tmeshes/a.ogf\towner: test
other-profile\tparsed\togf.parse_error\tmeshes/a.ogf
gw-default\tparsed\togf.parse_error\tmeshes/missing.ogf
";
        let baseline = Baseline::parse("baseline.tsv", text).unwrap();
        assert_eq!(baseline.entries.len(), 3);

        let mut store = Store::new();
        store.register("meshes/a.ogf", Kind::Ogf, 1);
        store.report_at("meshes/a.ogf", Stage::Parsed, "", "ogf.parse_error", Severity::Error, "x");
        store.register("meshes/b.ogf", Kind::Ogf, 1);
        store.report_at("meshes/b.ogf", Stage::Parsed, "", "ogf.parse_error", Severity::Error, "x");

        let outcome = apply_baseline(&mut store, &baseline, "gw-default");
        assert_eq!(outcome.matched, 1);
        assert_eq!(outcome.stale.len(), 1);
        assert_eq!(outcome.stale[0].resource, "meshes/missing.ogf");
        // The excused refusal of a.ogf and the new refusal of b.ogf both exist.
        assert_eq!(store.count_errors(), 2);
        assert_eq!(store.count_new_errors(), 1);
        assert_eq!(store.count_excused(), 1);
        // A stale entry is recorded as a warning, never as an error.
        assert_eq!(store.count_warnings(), 1);
        assert!(store
            .diagnostics()
            .any(|d| d.key.code == "baseline.stale_entry" && d.severity == Severity::Warning));
    }

    #[test]
    fn delivery_exceptions_are_bound_to_one_reference_and_engine_version() {
        let mut store = Store::new();
        for name in ["a", "b", "c"] {
            store.report_at("levels/factory/level", Stage::References, name,
                "mat.texture_missing", Severity::Error, "missing");
        }
        let text = format!(
            "gw\treferences\tmat.texture_missing\tlevels/factory/level\tartist re-export\ta\t{}\n\
             gw\treferences\tmat.texture_missing\tlevels/factory/level\tartist re-export\tb\tprevious",
            env!("CARGO_PKG_VERSION")
        );
        let baseline = Baseline::parse("test", &text).unwrap();
        let outcome = apply_baseline(&mut store, &baseline, "gw");
        assert_eq!(outcome.matched, 1);
        assert_eq!(outcome.stale.len(), 1);
        assert_eq!(store.count_new_errors(), 2);
    }

    #[test]
    fn baseline_parse_rejects_malformed_lines() {
        assert!(Baseline::parse("b", "gw-default\tparsed\tcode\n").is_err());
        assert!(Baseline::parse("b", "gw-default\tbogus\tcode\tres\n").is_err());
        assert!(Baseline::parse("b", "gw-default\tparsed\t\tres\n").is_err());
        // comments, blank lines and duplicates are fine
        let ok = Baseline::parse(
            "b",
            "# c\n\ngw-default\tparsed\tc\tres\ngw-default\tparsed\tc\tres\n",
        )
        .unwrap();
        assert_eq!(ok.entries.len(), 1);
    }

    #[test]
    fn sanitize_strips_the_local_root_and_folds_lines() {
        let root = Path::new("D:\\Games\\GlobalWarRust\\gamedata");
        let msg = "i/o error on 'D:\\Games\\GlobalWarRust\\gamedata\\meshes\\a.ogf': boom\nnext";
        let clean = sanitize_message(root, msg);
        assert!(clean.contains("<root>\\meshes\\a.ogf"), "{clean}");
        assert!(!clean.contains("GlobalWarRust"), "{clean}");
        assert!(!clean.contains('\n'), "{clean}");
    }

    #[test]
    fn fnv1a64_is_stable_and_order_sensitive() {
        assert_eq!(fnv1a64(b"abc"), 0xe71fa2190541574b);
        assert_ne!(fnv1a64(b"ab"), fnv1a64(b"ba"));
        assert_eq!(fnv1a64(b"abc"), fnv1a64(b"abc"));
    }

    #[test]
    fn stage_and_kind_round_trip() {
        for s in STAGES {
            assert_eq!(Stage::parse(s.as_str()), Some(s));
        }
        for k in Kind::ALL {
            assert_eq!(Kind::parse(k.as_str()), Some(k));
        }
        assert_eq!(Stage::parse("nope"), None);
    }
}
