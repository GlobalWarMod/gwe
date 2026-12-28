//! Command line of the strict asset check: arguments, verdict, report
//! (text + JSON) and exit codes (plan 81, V1 + the V2 report skeleton).

use std::fs;
use std::path::Path;
use std::process::ExitCode;
use std::time::Instant;

use gwe_assets::AssetRoot;

use super::model::{
    apply_baseline, fnv1a64, sanitize_message, Baseline, BaselineOutcome, Diagnostic, Kind,
    Severity, Stage, Status, Store, SCHEMA_NAME, SCHEMA_VERSION,
};
use super::scan;

pub const STRICT_USAGE: &str = "usage: gwe-asset-dump --strict --root <path> [--level <name>] [--samples N|all]
                     [--json] [--profile <id>] [--baseline <file>] [--require <kind:stage>]...

  --strict         run the strict check instead of the informational dump
  --root <path>    game directory containing gamedata/ (or the gamedata dir itself)
  --level <name>   level directory under gamedata/levels (repeatable, default: factory)
  --manifest <new-file>  also write a deterministic delivery inventory with full file checksums
  --timings        report scan timings to stderr, separately from canonical JSON
  --samples N|all  how many example diagnostics to print: 0 = none, 'all' = every unique
                   diagnostic (display only: the unique count never depends on it)
  --json           print the machine-readable report instead of the text one
  --profile <id>   profile identifier of the report (default: gw-default)
  --baseline <f>   baseline / exception file, one entry per line:
                   profile<TAB>stage<TAB>code<TAB>resource[<TAB>note] ('#' comments allowed)
  --require k:s    add a mandatory stage check, e.g. ogf:parsed (repeatable, added to the default)
  --help           show this help

exit codes: 0 - profile conditions hold; 1 - new mandatory refusal / regression;
            2 - bad arguments, unavailable root or an incomplete survey";

/// Mandatory stages of the default profile: containers, models and DDS headers
/// must be parsed completely. `--require` adds more (`ltx:parsed`, `omf:parsed`, ...).
const DEFAULT_REQUIRED: &[(Kind, Stage)] = &[
    (Kind::Level, Stage::Parsed),
    (Kind::Ogf, Stage::Parsed),
    (Kind::Dds, Stage::Parsed),
];

struct StrictArgs {
    root: String,
    level: String,
    levels: Vec<String>,
    manifest: Option<String>,
    timings: bool,
    samples: usize,
    json: bool,
    profile: String,
    baseline: Option<String>,
    require: Vec<(Kind, Stage)>,
}

fn parse_args(raw: &[String]) -> Result<Option<StrictArgs>, String> {
    let mut root = None;
    let mut levels = Vec::new();
    let mut manifest = None;
    let mut timings = false;
    let mut samples = 5usize;
    let mut json = false;
    let mut profile = "gw-default".to_owned();
    let mut baseline = None;
    let mut require: Vec<(Kind, Stage)> = Vec::new();
    let mut it = raw.iter();
    while let Some(arg) = it.next() {
        let (name, inline) = match arg.split_once('=') {
            Some((n, v)) => (n, Some(v.to_owned())),
            None => (arg.as_str(), None),
        };
        let mut value = |flag: &str| -> Result<String, String> {
            match inline.clone() {
                Some(v) => Ok(v),
                None => it
                    .next()
                    .cloned()
                    .ok_or_else(|| format!("{flag} requires a value")),
            }
        };
        match name {
            "--help" | "-h" => return Ok(None),
            "--strict" => {}
            "--json" => json = true,
            "--root" => root = Some(value("--root")?),
            "--level" => {
                let name = value("--level")?;
                if name.is_empty() || name == "." || name == ".." || name.contains(['/', '\\', ':', ',']) {
                    return Err(format!("invalid level name '{name}'"));
                }
                levels.push(name);
            }
            "--manifest" => manifest = Some(value("--manifest")?),
            "--timings" => timings = true,
            "--samples" => {
                let v = value("--samples")?;
                samples = if v.eq_ignore_ascii_case("all") {
                    usize::MAX
                } else {
                    v.parse().map_err(|_| format!("bad --samples value '{v}'"))?
                };
            }
            "--profile" => {
                let v = value("--profile")?;
                if v.is_empty() {
                    return Err("--profile must not be empty".to_owned());
                }
                profile = v;
            }
            "--baseline" => baseline = Some(value("--baseline")?),
            "--require" => {
                let v = value("--require")?;
                require.push(parse_require(&v)?);
            }
            other => return Err(format!("unknown argument '{other}'")),
        }
    }
    let root = root.ok_or("--root is required")?;
    if levels.is_empty() {
        levels.push("factory".to_owned());
    }
    levels.sort();
    levels.dedup();
    Ok(Some(StrictArgs {
        root,
        level: levels.join(","),
        levels,
        manifest,
        timings,
        samples,
        json,
        profile,
        baseline,
        require,
    }))
}

fn parse_require(spec: &str) -> Result<(Kind, Stage), String> {
    let (kind, stage) = spec
        .split_once(':')
        .ok_or_else(|| format!("bad --require value '{spec}' (expected kind:stage)"))?;
    let kind = Kind::parse(kind).ok_or_else(|| format!("unknown resource kind '{kind}'"))?;
    let stage = Stage::parse(stage).ok_or_else(|| format!("unknown stage '{stage}'"))?;
    Ok((kind, stage))
}

fn required_stages(extra: &[(Kind, Stage)]) -> Vec<(Kind, Stage)> {
    let mut out: Vec<(Kind, Stage)> = DEFAULT_REQUIRED.to_vec();
    for entry in extra {
        if !out.contains(entry) {
            out.push(*entry);
        }
    }
    out.sort();
    out
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Verdict {
    Pass,
    Fail,
    Incomplete,
}

impl Verdict {
    fn as_str(self) -> &'static str {
        match self {
            Verdict::Pass => "pass",
            Verdict::Fail => "fail",
            Verdict::Incomplete => "incomplete",
        }
    }

    fn exit_code(self) -> u8 {
        match self {
            Verdict::Pass => 0,
            Verdict::Fail => 1,
            Verdict::Incomplete => 2,
        }
    }
}

struct Report<'a> {
    root_label: String,
    root_path: &'a Path,
    args: &'a StrictArgs,
    store: &'a Store,
    required: &'a [(Kind, Stage)],
    baseline: Option<&'a BaselineOutcome>,
    run_id: String,
    verdict: Verdict,
}

impl Report<'_> {
    /// How many example diagnostics are printed (`--samples`, display only).
    fn examples(&self) -> usize {
        self.store.unique_diagnostics().min(self.args.samples)
    }
}

fn build_run_id(
    profile: &str,
    level: &str,
    required: &[(Kind, Stage)],
    store: &Store,
) -> String {
    let mut buf = String::new();
    buf.push_str(SCHEMA_NAME);
    buf.push('\n');
    buf.push_str(env!("CARGO_PKG_VERSION"));
    buf.push('\n');
    buf.push_str(profile);
    buf.push('\n');
    buf.push_str(level);
    buf.push('\n');
    for (kind, stage) in required {
        buf.push_str(kind.as_str());
        buf.push(':');
        buf.push_str(stage.as_str());
        buf.push('\n');
    }
    for rec in store.resources() {
        buf.push_str(&rec.path);
        buf.push('\t');
        buf.push_str(rec.kind.as_str());
        buf.push('\t');
        buf.push_str(&rec.bytes.to_string());
        if let Some(hash) = store.inventory.as_ref().and_then(|inv| inv.hashes.get(&rec.path)) {
            buf.push_str(&format!("\t{hash:016x}"));
        }
        buf.push('\n');
    }
    format!("{:016x}", fnv1a64(buf.as_bytes()))
}

/// A mandatory stage that was skipped (not passed, not failed, not unsupported)
/// is a CI error (plan 81 V2, item 2).
fn finalize_required(store: &mut Store, required: &[(Kind, Stage)]) {
    let mut pending: Vec<(String, Stage, Status)> = Vec::new();
    for rec in store.resources() {
        for &(kind, stage) in required {
            if rec.kind != kind {
                continue;
            }
            if let Some(status) = rec.status(stage) {
                if status.is_skip() {
                    pending.push((rec.path.clone(), stage, status));
                }
            }
        }
    }
    for (path, stage, status) in pending {
        store.report_at(
            &path,
            stage,
            status.as_str(),
            "stage.not_passed",
            Severity::Error,
            format!(
                "mandatory stage '{}' was not passed (status '{}')",
                stage.as_str(),
                status.as_str()
            ),
        );
    }
}

/// A baseline entry of the current profile that names a resource the scan did
/// not discover means the survey is incomplete (a file disappeared): exit 2.
fn check_baseline_resources(store: &mut Store, baseline: &Baseline, profile: &str) {
    let mut missing: Vec<String> = Vec::new();
    for entry in &baseline.entries {
        if entry.profile != profile || store.has_resource(&entry.resource) {
            continue;
        }
        if !missing.contains(&entry.resource) {
            missing.push(entry.resource.clone());
        }
    }
    for resource in missing {
        store.mark_incomplete();
        store.report_at(
            &resource,
            Stage::Discovered,
            "",
            "survey.missing_resource",
            Severity::Error,
            format!("baseline resource '{resource}' was not discovered in the root"),
        );
    }
}

/// Entry point for `gwe-asset-dump --strict ...`.
pub fn run(raw: &[String]) -> ExitCode {
    let args = match parse_args(raw) {
        Ok(Some(a)) => a,
        Ok(None) => {
            print!("{STRICT_USAGE}");
            return ExitCode::SUCCESS;
        }
        Err(e) => {
            eprintln!("error: {e}\n\n{STRICT_USAGE}");
            return ExitCode::from(2);
        }
    };
    let t0 = Instant::now();
    let root = match AssetRoot::open(&args.root) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("error: cannot open asset root: {e}");
            eprintln!("verdict: incomplete");
            return ExitCode::from(2);
        }
    };
    let baseline = match &args.baseline {
        None => None,
        Some(path) => match fs::read_to_string(path) {
            Ok(text) => {
                let label = Path::new(path)
                    .file_name()
                    .map(|s| s.to_string_lossy().into_owned())
                    .unwrap_or_else(|| "baseline".to_owned());
                match Baseline::parse(&label, &text) {
                    Ok(b) => Some(b),
                    Err(e) => {
                        eprintln!("error: {e}");
                        return ExitCode::from(2);
                    }
                }
            }
            Err(e) => {
                eprintln!("error: cannot read baseline '{path}': {e}");
                return ExitCode::from(2);
            }
        },
    };

    if let Some(baseline) = &baseline {
        if args.manifest.is_some() && baseline.entries.iter().any(|entry| {
            entry.profile == args.profile && (entry.target.is_none()
                || matches!(entry.code.as_str(), "level.not_found" | "delivery.case_collision" |
                    "delivery.checksum" | "ogf.invalid_window" | "ogf.size_limit"))
        }) {
            eprintln!("error: delivery exceptions require a note, nested id and engine version. Missing levels, ambiguous paths, invalid ranges and limits cannot be excused.");
            return ExitCode::from(2);
        }
    }
    let (mut store, phases) = scan::scan(&root, &args.levels, args.manifest.is_some());
    let required = required_stages(&args.require);
    finalize_required(&mut store, &required);
    if let Some(b) = &baseline {
        check_baseline_resources(&mut store, b, &args.profile);
    }
    let baseline_outcome = baseline
        .as_ref()
        .map(|b| apply_baseline(&mut store, b, &args.profile));

    let verdict = if store.is_incomplete() {
        Verdict::Incomplete
    } else if store.count_new_errors() > 0 {
        Verdict::Fail
    } else {
        Verdict::Pass
    };

    let root_label = root
        .root_path()
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "root".to_owned());
    let report = Report {
        root_label,
        root_path: root.root_path(),
        args: &args,
        store: &store,
        required: &required,
        baseline: baseline_outcome.as_ref(),
        run_id: build_run_id(&args.profile, &args.level, &required, &store),
        verdict,
    };

    if let (Some(path), Some(inv)) = (&args.manifest, &store.inventory) {
        let result = fs::File::create_new(path).and_then(|file| {
            inv.write(&mut std::io::BufWriter::new(file), &store, &report.run_id, &args.profile, &args.levels)
        });
        if let Err(e) = result {
            eprintln!("error: cannot write delivery manifest '{path}': {e}");
            return ExitCode::from(2);
        }
    }
    if args.json {
        println!("{}", render_json(&report));
    } else {
        print!("{}", render_text(&report, t0.elapsed().as_secs_f64()));
    }
    if args.timings {
        let phases = phases.iter().map(|(name, ms)| format!("{}:{ms:.3}", jstr(name))).collect::<Vec<_>>();
        eprintln!(r#"{{"run_id":{},"elapsed_ms":{:.3},"scan_ms":{{{}}}}}"#,
            jstr(&report.run_id), t0.elapsed().as_secs_f64()*1000.0, phases.join(","));
    }
    ExitCode::from(verdict.exit_code())
}

// ---------------------------------------------------------------------------
// Text report
// ---------------------------------------------------------------------------

fn render_text(r: &Report, elapsed: f64) -> String {
    let mut out = String::new();
    let st = r.store;
    out.push_str("=== GWE asset check (strict) ===\n");
    out.push_str(&format!(
        "schema: {} (v{})  engine: {}  profile: {}  run: {}\n",
        SCHEMA_NAME,
        SCHEMA_VERSION,
        env!("CARGO_PKG_VERSION"),
        r.args.profile,
        r.run_id
    ));
    out.push_str(&format!(
        "root: {}  level: {}  resources: {}  bytes: {}\n",
        r.root_label,
        r.args.level,
        st.resource_count(),
        st.total_bytes()
    ));
    out.push_str(&format!(
        "required stages: {}\n",
        format_required(r.required)
    ));
    out.push_str("\nstage table (kind / stage / statuses):\n");
    for row in st.stage_table() {
        let statuses: Vec<String> = Status::ALL
            .iter()
            .filter(|s| row.counts[s.index()] > 0)
            .map(|s| format!("{}={}", s.as_str(), row.counts[s.index()]))
            .collect();
        out.push_str(&format!(
            "  {:<5} {:<10} {} total={}\n",
            row.kind.as_str(),
            row.stage.as_str(),
            statuses.join(" "),
            row.total
        ));
    }
    let worst = st.worst_status_counts();
    let worst_line: Vec<String> = Status::ALL
        .iter()
        .filter(|s| worst[s.index()] > 0)
        .map(|s| format!("{}={}", s.as_str(), worst[s.index()]))
        .collect();
    out.push_str(&format!(
        "\nfiles: total={} final status: {}\n",
        st.resource_count(),
        worst_line.join(" ")
    ));
    out.push_str(&format!(
        "\ndiagnostics: unique={} errors={} warnings={} occurrences={} excused={} new_errors={} new_warnings={}\n",
        st.unique_diagnostics(),
        st.count_errors(),
        st.count_warnings(),
        st.occurrences(),
        st.count_excused(),
        st.count_new_errors(),
        st.count_new_warnings()
    ));
    if let Some(b) = r.baseline {
        out.push_str(&format!(
            "baseline: {} entries={} matched={} stale={}\n",
            b.label,
            b.entries,
            b.matched,
            b.stale.len()
        ));
    }
    let examples = r.examples();
    out.push_str(&format!(
        "examples: {} of {} (--samples {})\n",
        examples,
        st.unique_diagnostics(),
        samples_label(r.args.samples)
    ));
    for d in st.diagnostics().take(examples) {
        out.push_str(&format_diagnostic(r.root_path, d));
        out.push('\n');
    }
    out.push_str(&format!(
        "\nverdict: {} (new mandatory refusals: {}, excused: ", 
        r.verdict.as_str().to_uppercase(),
        st.count_new_errors(),
    ));
    out.push_str(&format!("{})\n", st.count_excused()));
    out.push_str(&format!("elapsed: {elapsed:.2}s\n"));
    out
}

fn samples_label(samples: usize) -> String {
    if samples == usize::MAX {
        "all".to_owned()
    } else {
        samples.to_string()
    }
}

fn format_required(required: &[(Kind, Stage)]) -> String {
    let parts: Vec<String> = required
        .iter()
        .map(|(k, s)| format!("{}:{}", k.as_str(), s.as_str()))
        .collect();
    if parts.is_empty() {
        "none".to_owned()
    } else {
        parts.join(", ")
    }
}

fn format_diagnostic(root: &Path, d: &Diagnostic) -> String {
    let nested = if d.key.nested.is_empty() {
        "-"
    } else {
        d.key.nested.as_str()
    };
    format!(
        "  [{}] {} | stage={} | nested={} | {} x{}{}: {}",
        d.severity.as_str(),
        d.key.resource,
        d.key.stage.as_str(),
        nested,
        d.key.code,
        d.occurrences,
        if d.excused { " (excused)" } else { "" },
        sanitize_message(root, &d.message)
    )
}

// ---------------------------------------------------------------------------
// JSON report
// ---------------------------------------------------------------------------

fn json_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out
}

pub(super) fn jstr(s: &str) -> String {
    format!("\"{}\"", json_escape(s))
}

fn status_counts_object(counts: &[usize; 8]) -> String {
    let parts: Vec<String> = Status::ALL
        .iter()
        .map(|s| format!("\"{}\":{}", s.as_str(), counts[s.index()]))
        .collect();
    format!("{{{}}}", parts.join(","))
}

fn render_json(r: &Report) -> String {
    let st = r.store;
    let mut out = String::new();
    out.push_str("{\n");
    out.push_str(&format!("  \"schema\":{},\n", jstr(SCHEMA_NAME)));
    out.push_str(&format!("  \"schema_version\":{SCHEMA_VERSION},\n"));
    out.push_str(&format!(
        "  \"engine_version\":{},\n",
        jstr(env!("CARGO_PKG_VERSION"))
    ));

    // --- delivery manifest ---
    let required_json: Vec<String> = r
        .required
        .iter()
        .map(|(k, s)| jstr(&format!("{}:{}", k.as_str(), s.as_str())))
        .collect();
    let samples_json = if r.args.samples == usize::MAX {
        "\"all\"".to_owned()
    } else {
        r.args.samples.to_string()
    };
    out.push_str("  \"manifest\":{\n");
    out.push_str(&format!("    \"profile\":{},\n", jstr(&r.args.profile)));
    out.push_str(&format!("    \"level\":{},\n", jstr(&r.args.level)));
    out.push_str(&format!("    \"root\":{},\n", jstr(&r.root_label)));
    out.push_str(&format!("    \"run_id\":{},\n", jstr(&r.run_id)));
    out.push_str(&format!("    \"samples\":{samples_json},\n"));
    out.push_str(&format!(
        "    \"required_stages\":[{}],\n",
        required_json.join(",")
    ));
    out.push_str(&format!("    \"resources\":{},\n", st.resource_count()));
    out.push_str(&format!("    \"bytes\":{},\n", st.total_bytes()));
    match r.baseline {
        Some(b) => out.push_str(&format!(
            "    \"baseline\":{{\"label\":{},\"entries\":{},\"matched\":{},\"stale\":{}}},\n",
            jstr(&b.label),
            b.entries,
            b.matched,
            b.stale.len()
        )),
        None => out.push_str("    \"baseline\":null,\n"),
    }
    out.push_str(&format!("    \"verdict\":{}\n", jstr(r.verdict.as_str())));
    out.push_str("  },\n");

    // --- stage table ---
    out.push_str("  \"stage_table\":[\n");
    let rows = st.stage_table();
    for (i, row) in rows.iter().enumerate() {
        out.push_str(&format!(
            "    {{\"kind\":{},\"stage\":{},\"counts\":{},\"total\":{}}}{}\n",
            jstr(row.kind.as_str()),
            jstr(row.stage.as_str()),
            status_counts_object(&row.counts),
            row.total,
            if i + 1 == rows.len() { "" } else { "," }
        ));
    }
    out.push_str("  ],\n");

    // --- per-file final status ---
    let worst = st.worst_status_counts();
    out.push_str(&format!(
        "  \"files\":{{\"total\":{},\"bytes\":{},\"final_status\":{}}},\n",
        st.resource_count(),
        st.total_bytes(),
        status_counts_object(&worst)
    ));

    // --- counts ---
    out.push_str(&format!(
        "  \"counts\":{{\"diagnostics_unique\":{},\"errors\":{},\"warnings\":{},\"occurrences\":{},\"excused\":{},\"new_errors\":{},\"new_warnings\":{},\"examples\":{}}},\n",
        st.unique_diagnostics(),
        st.count_errors(),
        st.count_warnings(),
        st.occurrences(),
        st.count_excused(),
        st.count_new_errors(),
        st.count_new_warnings(),
        r.examples()
    ));

    // --- unique diagnostics ---
    out.push_str("  \"diagnostics\":[\n");
    let all: Vec<&Diagnostic> = st.diagnostics().collect();
    for (i, d) in all.iter().enumerate() {
        out.push_str(&format!(
            "    {{\"resource\":{},\"stage\":{},\"nested\":{},\"code\":{},\"severity\":{},\"message\":{},\"occurrences\":{},\"excused\":{}}}{}\n",
            jstr(&d.key.resource),
            jstr(d.key.stage.as_str()),
            jstr(&d.key.nested),
            jstr(d.key.code),
            jstr(d.severity.as_str()),
            jstr(&sanitize_message(r.root_path, &d.message)),
            d.occurrences,
            d.excused,
            if i + 1 == all.len() { "" } else { "," }
        ));
    }
    out.push_str("  ],\n");

    // --- baseline outcome ---
    match r.baseline {
        Some(b) => {
            out.push_str("  \"baseline\":{\n");
            out.push_str(&format!("    \"label\":{},\n", jstr(&b.label)));
            out.push_str(&format!("    \"entries\":{},\n", b.entries));
            out.push_str(&format!("    \"matched\":{},\n", b.matched));
            out.push_str("    \"stale\":[\n");
            for (i, e) in b.stale.iter().enumerate() {
                out.push_str(&format!(
                    "      {{\"profile\":{},\"stage\":{},\"code\":{},\"resource\":{},\"note\":{}}}{}\n",
                    jstr(&e.profile),
                    jstr(e.stage.as_str()),
                    jstr(&e.code),
                    jstr(&e.resource),
                    jstr(&e.note),
                    if i + 1 == b.stale.len() { "" } else { "," }
                ));
            }
            out.push_str("    ]\n");
            out.push_str("  },\n");
        }
        None => out.push_str("  \"baseline\":null,\n"),
    }

    out.push_str(&format!("  \"verdict\":{},\n", jstr(r.verdict.as_str())));
    out.push_str(&format!(
        "  \"exit_code\":{}\n",
        r.verdict.exit_code()
    ));
    out.push_str("}");
    out
}
