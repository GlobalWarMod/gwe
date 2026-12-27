//! `gwe-addon` CLI (plan 45 §10.1, API-1a subset):
//!
//! ```text
//! gwe-addon validate <dir> [--strict] [--json]
//! gwe-addon resolve <profile.toml> [--addon-dir <dir>]... [--out <addon.lock>] [--strict] [--json]
//! gwe-addon graph <profile.toml> [--addon-dir <dir>]... [--strict] [--dot] [--json]
//! gwe-addon verify-lock <profile.toml> <addon.lock> [--addon-dir <dir>]... [--strict] [--json]
//! gwe-addon hash <dir> [--json]
//! gwe-addon import-xray <legacy_dir> --out <dir> [--dry-run] [--force] [--json] [--report <file>]
//! ```
//!
//! Exit codes: `0` success, `1` validation/resolution/lock failure or usage
//! error in an operation, `2` invalid arguments or I/O error.

mod json;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use gwe_addon::{
    content_hash_dir, discover, import_xray, resolve, resolve_for_target, validate_package,
    verify_lock, write_lock, AddonState, Admission, Arch, Diagnostic, Discovery, DiscoveryOptions,
    ImportOptions, ImportReport, LockError, LockVerification, Os, Profile, Resolution, Side, Target,
    Trust, ValidateOptions, Version,
};

use json::{
    b, diagnostics_json, import_json, jstr, opt_jstr, resolve_json, verification_json,
};

const USAGE: &str = "usage: gwe-addon <command> [options]

Commands:
  validate <dir> [--strict] [--json]
      validate addon.toml + package layout (content, scripts, patches, native)
  resolve <profile.toml> [--addon-dir <dir>]... [--out <addon.lock>] [--strict] [--json]
      resolve dependencies and load order (rank = 0..N-1, greater = higher)
  graph <profile.toml> [--addon-dir <dir>]... [--strict] [--dot] [--json]
      print load order and dependency/order edges (text or Graphviz DOT)
  verify-lock <profile.toml> <addon.lock> [--addon-dir <dir>]... [--strict] [--json]
      compare a recorded addon.lock with the current resolution and content hashes
  hash <dir> [--json]
      print a package content_hash (same algorithm as addon.lock)
  import-xray <legacy_dir> --out <dir> [--dry-run] [--force] [--json] [--report <file>]
      convert a legacy X-Ray/gw-site addon folder into a package

Options:
  --addon-dir <dir>   extra addon root (repeatable), scanned before the profile entries
  --strict            strict manifest validation (unknown fields become errors)
  --json              deterministic JSON output
  --out <path>        lock file (resolve) or output package dir (import-xray)
  --report <file>     write the import-xray JSON report to a file
  --dry-run           import-xray: plan/validate/hash without writing
  --force             import-xray: overwrite an existing output package
  --dot               graph: Graphviz DOT output
  --engine-version <v> target engine version (enables target validation with --api-version)
  --api-version <v>   target Addon API version (enables target validation)
  --side <client|server>  target side (default client)
  --os <windows|linux|macos>  target OS (default host)
  --arch <x64|arm64|x86>  target architecture (default host)
  --trust <level>     trust profile for native plugins (default local)
  -h, --help          show this help
";

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match run(&args) {
        Ok(code) => ExitCode::from(code),
        Err(err) => {
            eprintln!("{err}");
            ExitCode::from(err.exit_code())
        }
    }
}

enum CliError {
    Usage(String),
    Message { code: u8, message: String },
}

impl CliError {
    fn exit_code(&self) -> u8 {
        match self {
            CliError::Usage(_) => 2,
            CliError::Message { code, .. } => *code,
        }
    }
}

impl std::fmt::Display for CliError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CliError::Usage(msg) => write!(f, "error: {msg}\n\n{USAGE}"),
            CliError::Message { message, .. } => write!(f, "error: {message}"),
        }
    }
}

fn io_error(path: &Path, err: std::io::Error) -> CliError {
    CliError::Message {
        code: 2,
        message: format!("cannot access '{}': {err}", path.display()),
    }
}

#[derive(Default)]
struct Args {
    positional: Vec<String>,
    addon_dirs: Vec<PathBuf>,
    out: Option<PathBuf>,
    report: Option<PathBuf>,
    json: bool,
    strict: bool,
    dry_run: bool,
    force: bool,
    dot: bool,
    engine_version: Option<String>,
    api_version: Option<String>,
    side: Option<String>,
    os: Option<String>,
    arch: Option<String>,
    trust: Option<String>,
}

fn parse_args(args: &[String]) -> Result<Args, CliError> {
    let mut out = Args::default();
    let mut i = 0;
    while i < args.len() {
        let arg = args[i].clone();
        let take_value = |name: &str, i: &mut usize| -> Result<String, CliError> {
            if *i + 1 >= args.len() {
                return Err(CliError::Usage(format!("{name} requires a value")));
            }
            *i += 1;
            Ok(args[*i].clone())
        };
        match arg.as_str() {
            "--json" => out.json = true,
            "--strict" => out.strict = true,
            "--dry-run" => out.dry_run = true,
            "--force" => out.force = true,
            "--dot" => out.dot = true,
            "--addon-dir" => out
                .addon_dirs
                .push(PathBuf::from(take_value("--addon-dir", &mut i)?)),
            "--out" => out.out = Some(PathBuf::from(take_value("--out", &mut i)?)),
            "--report" => out.report = Some(PathBuf::from(take_value("--report", &mut i)?)),
            "--engine-version" => out.engine_version = Some(take_value("--engine-version", &mut i)?),
            "--api-version" => out.api_version = Some(take_value("--api-version", &mut i)?),
            "--side" => out.side = Some(take_value("--side", &mut i)?),
            "--os" => out.os = Some(take_value("--os", &mut i)?),
            "--arch" => out.arch = Some(take_value("--arch", &mut i)?),
            "--trust" => out.trust = Some(take_value("--trust", &mut i)?),
            other if other.starts_with("--") => {
                return Err(CliError::Usage(format!("unknown option '{other}'")));
            }
            other => out.positional.push(other.to_string()),
        }
        i += 1;
    }
    Ok(out)
}

/// Build the explicit target environment when any target option is given.
/// Without target options the CLI performs cross-platform distribution
/// analysis and never claims readiness for the current machine (plan 82 §3 A2).
fn build_target(args: &Args) -> Result<Option<Target>, CliError> {
    let any = args.engine_version.is_some()
        || args.api_version.is_some()
        || args.side.is_some()
        || args.os.is_some()
        || args.arch.is_some()
        || args.trust.is_some();
    if !any {
        return Ok(None);
    }
    let engine_raw = args
        .engine_version
        .as_deref()
        .ok_or_else(|| CliError::Usage("target validation requires --engine-version".to_string()))?;
    let api_raw = args
        .api_version
        .as_deref()
        .ok_or_else(|| CliError::Usage("target validation requires --api-version".to_string()))?;
    let engine = Version::parse(engine_raw)
        .map_err(|err| CliError::Usage(format!("invalid --engine-version: {err}")))?;
    let api = Version::parse(api_raw)
        .map_err(|err| CliError::Usage(format!("invalid --api-version: {err}")))?;
    let side = match args.side.as_deref().unwrap_or("client") {
        "client" => Side::Client,
        "server" => Side::Server,
        "shared" => Side::Shared,
        other => return Err(CliError::Usage(format!("invalid --side '{other}'"))),
    };
    let os = match args.os.as_deref() {
        Some(raw) => Os::parse(raw)
            .ok_or_else(|| CliError::Usage(format!("invalid --os '{raw}'")))?,
        None => Os::host(),
    };
    let arch = match args.arch.as_deref() {
        Some(raw) => Arch::parse(raw)
            .ok_or_else(|| CliError::Usage(format!("invalid --arch '{raw}'")))?,
        None => Arch::host(),
    };
    let trust = match args.trust.as_deref() {
        Some(raw) => Trust::parse(raw)
            .ok_or_else(|| CliError::Usage(format!("invalid --trust '{raw}'")))?,
        None => Trust::Local,
    };
    Ok(Some(Target::new(engine, api, side, os, arch, trust)))
}

fn target_line(resolution: &Resolution) -> String {
    match &resolution.target {
        None => "target: not checked (cross-platform graph/package analysis only)".to_string(),
        Some(t) => format!(
            "target: engine={} api={} side={} os={} arch={} trust={}",
            t.engine,
            t.api,
            t.side.name(),
            t.os.name(),
            t.arch.name(),
            t.trust.name()
        ),
    }
}

fn run(args: &[String]) -> Result<u8, CliError> {
    let Some(command) = args.first() else {
        print!("{USAGE}");
        return Ok(0);
    };
    if matches!(command.as_str(), "-h" | "--help" | "help") {
        print!("{USAGE}");
        return Ok(0);
    }
    let parsed = parse_args(&args[1..])?;
    match command.as_str() {
        "validate" => cmd_validate(&parsed),
        "resolve" => cmd_resolve(&parsed),
        "graph" => cmd_graph(&parsed),
        "verify-lock" => cmd_verify_lock(&parsed),
        "hash" => cmd_hash(&parsed),
        "import-xray" => cmd_import_xray(&parsed),
        other => Err(CliError::Usage(format!("unknown command '{other}'"))),
    }
}

fn cmd_validate(args: &Args) -> Result<u8, CliError> {
    let dir = single_positional(args, "validate <dir>")?;
    let options = if args.strict {
        ValidateOptions::strict()
    } else {
        ValidateOptions::default()
    };
    let target = build_target(args)?;
    let validation = match &target {
        Some(target) => gwe_addon::validate_package_for_target(&dir, &options, target),
        None => validate_package(&dir, &options),
    };
    let ok = validation.is_valid();
    if args.json {
        let mut out = String::from("{");
        out.push_str(&format!("\"ok\":{}", b(ok)));
        out.push_str(&format!(",\"dir\":{}", jstr(&dir.display().to_string())));
        match &validation.manifest {
            Some(m) => {
                out.push_str(&format!(",\"id\":{}", jstr(m.addon.id.as_str())));
                out.push_str(&format!(
                    ",\"version\":{}",
                    jstr(&m.addon.version.to_string())
                ));
                out.push_str(&format!(",\"kind\":{}", jstr(&m.addon.kind)));
            }
            None => out.push_str(",\"id\":null,\"version\":null,\"kind\":null"),
        }
        out.push_str(&format!(
            ",\"content_hash\":{}",
            opt_jstr(validation.content_hash.as_deref())
        ));
        out.push_str(&format!(
            ",\"errors\":{},\"warnings\":{}",
            validation.error_count(),
            validation.warning_count()
        ));
        out.push_str(&format!(
            ",\"diagnostics\":{}}}",
            diagnostics_json(&validation.diagnostics)
        ));
        println!("{out}");
    } else {
        println!("package: {}", dir.display());
        if let Some(m) = &validation.manifest {
            println!(
                "id: {} {} kind={}",
                m.addon.id.as_str(),
                m.addon.version,
                m.addon.kind
            );
        }
        if let Some(hash) = &validation.content_hash {
            println!("content_hash: {hash}");
        }
        print_diagnostics(&validation.diagnostics);
        println!(
            "{}: {} error(s), {} warning(s)",
            if ok { "OK" } else { "FAILED" },
            validation.error_count(),
            validation.warning_count()
        );
    }
    Ok(if ok { 0 } else { 1 })
}

struct Loaded {
    profile_path: PathBuf,
    discovery: Discovery,
    resolution: Resolution,
}

fn load_profile_and_resolve(args: &Args) -> Result<Loaded, CliError> {
    let profile_arg = args
        .positional
        .first()
        .ok_or_else(|| CliError::Usage("missing <profile.toml>".to_string()))?;
    let path = PathBuf::from(profile_arg);
    let outcome = Profile::load(&path).map_err(|e| io_error(&path, e))?;
    if !outcome.is_valid() {
        print_diagnostics(&outcome.diagnostics);
        return Err(CliError::Message {
            code: 1,
            message: format!("profile '{}' is invalid", path.display()),
        });
    }
    let profile = outcome.profile.expect("valid profile");
    let discovery = discover(&DiscoveryOptions {
        addon_dirs: args.addon_dirs.clone(),
        profile: Some(profile),
        validate: if args.strict {
            ValidateOptions::strict()
        } else {
            ValidateOptions::default()
        },
    });
    let target = build_target(args)?;
    let resolution = match &target {
        Some(target) => resolve_for_target(&discovery, target),
        None => resolve(&discovery),
    };
    Ok(Loaded {
        profile_path: path,
        discovery,
        resolution,
    })
}

fn print_resolution_text(
    profile_path: &Path,
    resolution: &Resolution,
    admission: &Admission,
    lock_requested: Option<&Path>,
    lock_written: Option<&Path>,
) {
    println!("profile: {}", profile_path.display());
    println!("{}", target_line(resolution));
    let order: Vec<String> = resolution
        .active()
        .map(|a| {
            format!(
                "{} {} (rank {})",
                a.id.as_ref().map(|id| id.as_str()).unwrap_or(""),
                a.version.as_ref().map(|v| v.to_string()).unwrap_or_default(),
                a.rank.unwrap_or(0)
            )
        })
        .collect();
    println!(
        "order: {}",
        if order.is_empty() {
            "(none)".to_string()
        } else {
            order.join(", ")
        }
    );
    println!("addons:");
    for addon in &resolution.addons {
        let rank = addon
            .rank
            .map(|r| format!(" rank={r}"))
            .unwrap_or_default();
        let kind = addon
            .kind
            .as_ref()
            .map(|k| format!(" kind={k}"))
            .unwrap_or_default();
        let reason = addon
            .reason
            .as_ref()
            .map(|r| format!(" reason={r}"))
            .unwrap_or_default();
        println!(
            "  [{}] {} {} {}{}{} dir={}{}",
            addon.source_index,
            addon.label,
            addon
                .version
                .as_ref()
                .map(|v| v.to_string())
                .unwrap_or_else(|| "-".to_string()),
            addon.state.name(),
            rank,
            kind,
            addon.dir.display(),
            reason
        );
    }
    println!("edges:");
    if resolution.edges.is_empty() {
        println!("  (none)");
    } else {
        for edge in &resolution.edges {
            println!(
                "  {} -> {} [{}]",
                edge.from.as_str(),
                edge.to.as_str(),
                edge.kind.name()
            );
        }
    }
    println!("conflicts:");
    if resolution.conflicts.is_empty() {
        println!("  (none)");
    } else {
        for conflict in &resolution.conflicts {
            println!("  {}", conflict.message);
        }
    }
    print_diagnostics(&admission.diagnostics);
    if let Some(lock) = lock_written {
        println!("lock: {}", lock.display());
    } else if let Some(lock) = lock_requested {
        println!(
            "lock: {} (not written: discovery/resolution failed)",
            lock.display()
        );
    }
    println!(
        "status: {} ({} error(s), {} warning(s))",
        if admission.is_ok() { "OK" } else { "FAILED" },
        admission.errors,
        admission.warnings
    );
}

fn cmd_resolve(args: &Args) -> Result<u8, CliError> {
    let loaded = load_profile_and_resolve(args)?;
    let admission = Admission::evaluate(&loaded.discovery, &loaded.resolution);
    let mut lock_written: Option<PathBuf> = None;
    if let Some(out) = &args.out {
        // A working lock is published only when discovery and resolution
        // succeeded (plan 82 §3 A1); the old lock stays byte-for-byte intact
        // otherwise.
        if admission.is_ok() {
            write_lock(out, &loaded.resolution).map_err(|err| match err {
                LockError::Io { path, source } => io_error(&path, source),
                other => CliError::Message {
                    code: 1,
                    message: other.to_string(),
                },
            })?;
            lock_written = Some(out.clone());
        }
    }
    if args.json {
        println!(
            "{}",
            resolve_json(
                &loaded.profile_path,
                &loaded.resolution,
                &admission,
                lock_written.as_deref()
            )
        );
    } else {
        print_resolution_text(
            &loaded.profile_path,
            &loaded.resolution,
            &admission,
            args.out.as_deref(),
            lock_written.as_deref(),
        );
    }
    Ok(if admission.is_ok() { 0 } else { 1 })
}

fn cmd_graph(args: &Args) -> Result<u8, CliError> {
    let loaded = load_profile_and_resolve(args)?;
    let admission = Admission::evaluate(&loaded.discovery, &loaded.resolution);
    if args.json {
        println!(
            "{}",
            resolve_json(
                &loaded.profile_path,
                &loaded.resolution,
                &admission,
                None
            )
        );
    } else if args.dot {
        println!("digraph gwe_addons {{");
        println!("  // greater rank = higher priority (VFS layers and registries)");
        for addon in &loaded.resolution.addons {
            if let Some(rank) = addon.rank {
                println!(
                    "  \"{}\" [label=\"{} (rank {})\"];",
                    addon.label, addon.label, rank
                );
            }
        }
        for edge in &loaded.resolution.edges {
            println!(
                "  \"{}\" -> \"{}\" [label=\"{}\"];",
                edge.from.as_str(),
                edge.to.as_str(),
                edge.kind.name()
            );
        }
        println!("}}");
    } else {
        let order: Vec<&str> = loaded
            .resolution
            .active()
            .filter_map(|a| a.id.as_ref().map(|id| id.as_str()))
            .collect();
        println!("{}", target_line(&loaded.resolution));
        println!("order: {}", order.join(" "));
        for edge in &loaded.resolution.edges {
            println!(
                "{} -> {} {}",
                edge.from.as_str(),
                edge.to.as_str(),
                edge.kind.name()
            );
        }
        if loaded.resolution.edges.is_empty() {
            println!("(no edges)");
        }
        for conflict in &loaded.resolution.conflicts {
            println!("conflict: {}", conflict.message);
        }
        let inactive: Vec<String> = loaded
            .resolution
            .addons
            .iter()
            .filter(|a| a.state != AddonState::Active)
            .map(|a| {
                format!(
                    "{} {} {}",
                    a.label,
                    a.state.name(),
                    a.reason.as_deref().unwrap_or("")
                )
            })
            .collect();
        for line in inactive {
            println!("inactive: {line}");
        }
    }
    Ok(if admission.is_ok() { 0 } else { 1 })
}

fn cmd_verify_lock(args: &Args) -> Result<u8, CliError> {
    let loaded = load_profile_and_resolve(args)?;
    let admission = Admission::evaluate(&loaded.discovery, &loaded.resolution);
    let lock_arg = args
        .positional
        .get(1)
        .ok_or_else(|| CliError::Usage("missing <addon.lock>".to_string()))?;
    let lock_path = PathBuf::from(lock_arg);
    let verification = verify_lock(&lock_path, &loaded.resolution).map_err(|err| match err {
        LockError::Io { path, source } => io_error(&path, source),
        LockError::Hash(_) => CliError::Message {
            code: 2,
            message: err.to_string(),
        },
        LockError::Invalid { .. } | LockError::ResolutionFailed { .. } => CliError::Message {
            code: 1,
            message: err.to_string(),
        },
    })?;
    // Verification succeeds only when the lock matches AND discovery/resolution
    // reported no errors (plan 82 §3 A1).
    let ok = verification.is_ok() && admission.is_ok();
    if args.json {
        println!(
            "{}",
            verification_json(&verification, ok, &admission.diagnostics)
        );
    } else {
        println!("lock: {}", lock_path.display());
        print_diagnostics(&admission.diagnostics);
        print_verification(&verification, admission.is_ok());
    }
    Ok(if ok { 0 } else { 1 })
}

fn print_verification(v: &LockVerification, admission_ok: bool) {
    for diff in &v.diffs {
        println!("DIFF: {diff}");
    }
    if v.is_ok() && admission_ok {
        println!("OK: lock matches the resolution");
    } else {
        println!("FAILED: {} difference(s)", v.len());
        if !admission_ok {
            println!("FAILED: discovery/resolution reported errors; the lock is not accepted");
        }
    }
}

fn cmd_hash(args: &Args) -> Result<u8, CliError> {
    let dir = single_positional(args, "hash <dir>")?;
    if !dir.is_dir() {
        return Err(CliError::Message {
            code: 2,
            message: format!("package directory '{}' does not exist", dir.display()),
        });
    }
    let hash = content_hash_dir(&dir).map_err(|err| CliError::Message {
        code: 2,
        message: err.to_string(),
    })?;
    if args.json {
        println!(
            "{{\"ok\":true,\"dir\":{},\"content_hash\":{}}}",
            jstr(&dir.display().to_string()),
            jstr(&hash)
        );
    } else {
        println!("{hash}");
    }
    Ok(0)
}

fn cmd_import_xray(args: &Args) -> Result<u8, CliError> {
    let src = args
        .positional
        .first()
        .ok_or_else(|| CliError::Usage("import-xray requires <legacy_dir>".to_string()))?;
    let src = PathBuf::from(src);
    let out = args
        .out
        .clone()
        .ok_or_else(|| CliError::Usage("import-xray requires --out <dir>".to_string()))?;
    let options = ImportOptions {
        dry_run: args.dry_run,
        force: args.force,
    };
    let report = import_xray(&src, &out, &options).map_err(|err| {
        let code = match &err {
            gwe_addon::ImportError::Io { .. } => 2,
            _ => 1,
        };
        CliError::Message {
            code,
            message: err.to_string(),
        }
    })?;
    let ok = report.is_valid();
    let rendered = import_json(&report);
    if let Some(report_path) = &args.report {
        if let Some(parent) = report_path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent).map_err(|e| io_error(parent, e))?;
            }
        }
        fs::write(report_path, format!("{rendered}\n")).map_err(|e| io_error(report_path, e))?;
    }
    if args.json {
        println!("{rendered}");
    } else {
        print_import_report(&report);
    }
    Ok(if ok { 0 } else { 1 })
}

fn print_import_report(report: &ImportReport) {
    println!(
        "import-xray: {} -> {} ({})",
        report.source_dir.display(),
        report.out_dir.display(),
        if report.dry_run {
            "dry-run"
        } else if report.written {
            "written"
        } else {
            "not written"
        }
    );
    println!("id: {}", report.id.as_str());
    println!("content_hash: {}", report.content_hash);
    println!("files:");
    for file in &report.files {
        println!("  {} -> {} [{}]", file.source, file.dest, file.kind.name());
    }
    print_diagnostics(&report.warnings);
    println!("limitations:");
    for item in &report.limitations {
        println!("  - {item}");
    }
    if let Some(validation) = &report.validation {
        println!(
            "validation: {} ({} error(s), {} warning(s))",
            if validation.is_valid() {
                "OK"
            } else {
                "FAILED"
            },
            validation.error_count(),
            validation.warning_count()
        );
        for diag in validation.diagnostics.iter().filter(|d| d.is_error()) {
            println!("  {diag}");
        }
    }
}

fn single_positional(args: &Args, usage: &str) -> Result<PathBuf, CliError> {
    if args.positional.len() != 1 {
        return Err(CliError::Usage(format!("expected: {usage}")));
    }
    Ok(PathBuf::from(&args.positional[0]))
}

fn print_diagnostics(diags: &[Diagnostic]) {
    for diag in diags {
        let level = if diag.is_error() { "error" } else { "warning" };
        println!("{level}[{}] at {}: {}", diag.code, diag.path, diag.message);
    }
}
