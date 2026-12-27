//! `import-xray` converter: legacy X-Ray / gw-site addon folder →
//! `addon.toml` package (plan 45 §10.1/§10.4, Q2).
//!
//! Legacy layout (read-only input):
//!
//! ```text
//! <id>/
//!   addon.ltx                 optional legacy manifest (gw-site)
//!   gamedata/...              content overlaid on the game `gamedata`
//!   bin/<os>/<arch>/<lib>     optional native plugin binary
//!   slots/                    slot providers (not represented in schema 1)
//!   merge/                    compatibility merge fragments (not converted)
//! ```
//!
//! Output package layout (Q2):
//!
//! ```text
//! <out>/
//!   addon.toml                schema 1 (generated deterministically)
//!   content/...               gamedata/ files (paths preserved)
//!   patches/configs/...       legacy `mod_*.ltx` DLTX patches preserved as files
//!   scripts/<entry>.lua       explicit legacy `[lua] entry` module (when present)
//!   native/<os>/<arch>/<lib>  legacy bin/ plugin libraries
//! ```
//!
//! The converter is deterministic (sorted traversal, fixed manifest key
//! order, no timestamps) and reports every unsupported legacy feature as a
//! warning; `dry_run` performs the full planning, manifest validation and
//! content hashing without writing files.
//!
//! Writing is transactional (plan 82 §3 A6): the package is staged in a
//! sibling temporary directory, validated there and swapped into place only
//! after validation succeeds. A failure removes the staging tree and leaves
//! any previous output (and neighbouring files) untouched; an existing
//! non-empty destination is refused unless `force` is set, and replacement
//! removes stale files that are no longer produced by the source.

use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use gwe_assets::LtxDocument;
use gwe_registry::AddonId;

use crate::diagnostic::{codes, Diagnostic, ValidateOptions};
use crate::hash::{content_hash_files, is_ignored_dir_name, is_ignored_file_name};
use crate::import_meta::{build_manifest_toml, parse_legacy_meta};
use crate::package::{validate_package, PackageValidation};
use crate::parse::parse_manifest;

static IMPORT_TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Legacy manifest filename.
pub const LEGACY_MANIFEST: &str = "addon.ltx";
/// Generated manifest filename.
pub const PACKAGE_MANIFEST: &str = "addon.toml";

/// Options of [`import_xray`].
#[derive(Clone, Debug, Default)]
pub struct ImportOptions {
    /// Plan, validate and hash without writing anything (`--dry-run`).
    pub dry_run: bool,
    /// Overwrite an existing output package (`--force`).
    pub force: bool,
}

/// Kind of a planned output file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ImportFileKind {
    /// Regular content under `content/`.
    Content,
    /// Legacy `mod_*.ltx` patch preserved under `patches/`.
    PatchLtx,
    /// Native plugin binary under `native/<os>/<arch>/`.
    Native,
    /// Lua module under `scripts/`.
    Script,
}

impl ImportFileKind {
    /// Lower-case name used in reports.
    pub fn name(&self) -> &'static str {
        match self {
            ImportFileKind::Content => "content",
            ImportFileKind::PatchLtx => "patch_ltx",
            ImportFileKind::Native => "native",
            ImportFileKind::Script => "script",
        }
    }
}

/// One planned/written file of the converted package.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImportedFile {
    /// Source path relative to the legacy addon folder (`/` separated).
    pub source: String,
    /// Destination path relative to the output package (`/` separated).
    pub dest: String,
    /// Kind of the mapped file.
    pub kind: ImportFileKind,
}

/// Result of [`import_xray`].
#[derive(Clone, Debug)]
pub struct ImportReport {
    /// Input legacy addon folder.
    pub source_dir: PathBuf,
    /// Output package folder.
    pub out_dir: PathBuf,
    /// Addon id of the generated manifest.
    pub id: AddonId,
    /// Generated `addon.toml` text.
    pub manifest_toml: String,
    /// Files copied/mapped in deterministic order.
    pub files: Vec<ImportedFile>,
    /// Conversion warnings (`W_IMPORT_*`).
    pub warnings: Vec<Diagnostic>,
    /// Static list of known incompatibilities that require manual work.
    pub limitations: Vec<String>,
    /// Deterministic `content_hash` of the resulting package.
    pub content_hash: String,
    /// True when files were written (the staged package was published).
    pub written: bool,
    /// True when the run was a dry run.
    pub dry_run: bool,
    /// Package validation of the staged package (before publishing in a real
    /// run; manifest validation in a dry run).
    pub validation: Option<PackageValidation>,
}

impl ImportReport {
    /// True when no conversion warning/error exists and the generated
    /// package validates without errors.
    pub fn is_valid(&self) -> bool {
        self.warnings.iter().all(|w| !w.is_error())
            && self.validation.as_ref().map(|v| v.is_valid()).unwrap_or(true)
    }

    /// Number of warning diagnostics (`W_IMPORT_*`).
    pub fn warning_count(&self) -> usize {
        self.warnings.len()
    }
}

/// Error of [`import_xray`].
#[derive(Debug)]
pub enum ImportError {
    /// Filesystem failure.
    Io {
        /// Offending path.
        path: PathBuf,
        /// Underlying error.
        source: std::io::Error,
    },
    /// The input is not a recognisable legacy addon folder.
    NotALegacyAddon(String),
    /// Output package already exists (non-empty directory or file) and
    /// `force` is not set; nothing was written.
    OutputExists(PathBuf),
    /// Generated package failed validation in the staging directory (a
    /// converter bug or a broken source); nothing was published.
    InvalidOutput(Vec<Diagnostic>),
}

impl fmt::Display for ImportError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ImportError::Io { path, source } => {
                write!(f, "i/o error on '{}': {source}", path.display())
            }
            ImportError::NotALegacyAddon(msg) => write!(f, "{msg}"),
            ImportError::OutputExists(path) => write!(
                f,
                "output package '{}' already exists (use --force to overwrite)",
                path.display()
            ),
            ImportError::InvalidOutput(diags) => {
                let errors: Vec<String> = diags
                    .iter()
                    .filter(|d| d.is_error())
                    .map(|d| format!("[{}] {}: {}", d.code, d.path, d.message))
                    .collect();
                write!(f, "generated package is invalid: {}", errors.join("; "))
            }
        }
    }
}

impl std::error::Error for ImportError {}

fn io_err(path: &Path, source: std::io::Error) -> ImportError {
    ImportError::Io {
        path: path.to_path_buf(),
        source,
    }
}

const LIMITATIONS: &[&str] = &[
    "X-Ray DLTX `mod_*.ltx` patches are preserved under `patches/` as file-patch sources; the file-patch layer is not executed by API-1a (use declarative `patches/*.patch.toml` for registry data patches).",
    "X-Ray/gw-site `addons.*` Lua APIs, UI XML overrides and C++ plugin ABI are not compatible with GWE: Lua/UI/plugin parts require manual porting (`gwe.*`, `gwe.ui`, GWE Plugin ABI v1).",
    "Localization XML tables stay in `content/configs/text/<lang>/`; `loc/<lang>.toml` is not generated.",
    "Legacy `slots/` providers, `merge/` compatibility fragments and `.db`/`.xdb` archives are skipped.",
];

pub(crate) struct LegacyMeta {
    pub(crate) id: AddonId,
    pub(crate) name: String,
    pub(crate) version: crate::Version,
    pub(crate) kind: String,
    pub(crate) description: Option<String>,
    pub(crate) authors: Vec<String>,
    pub(crate) license: Option<String>,
    pub(crate) required: Vec<String>,
    pub(crate) conflicts: Vec<String>,
    pub(crate) load_after: Vec<String>,
    pub(crate) lua_entry: Option<String>,
    pub(crate) plugin_name: Option<String>,
    pub(crate) pack: bool,
    pub(crate) plugin_required: bool,
}

pub(crate) struct Planned {
    pub(crate) source: PathBuf,
    pub(crate) source_rel: String,
    pub(crate) dest_rel: String,
    pub(crate) kind: ImportFileKind,
}

/// Convert a legacy X-Ray / gw-site addon folder into a schema 1 package.
pub fn import_xray(
    src_dir: &Path,
    out_dir: &Path,
    options: &ImportOptions,
) -> Result<ImportReport, ImportError> {
    if !src_dir.is_dir() {
        return Err(ImportError::NotALegacyAddon(format!(
            "legacy addon folder '{}' does not exist or is not a directory",
            src_dir.display()
        )));
    }
    let gamedata = src_dir.join("gamedata");
    let legacy_manifest_path = src_dir.join(LEGACY_MANIFEST);
    let legacy_doc = if legacy_manifest_path.is_file() {
        let text = fs::read_to_string(&legacy_manifest_path)
            .map_err(|e| io_err(&legacy_manifest_path, e))?;
        Some(LtxDocument::parse(&text))
    } else {
        None
    };
    if !gamedata.is_dir() && legacy_doc.is_none() {
        return Err(ImportError::NotALegacyAddon(format!(
            "'{}' is not a legacy addon folder: expected `gamedata/` and/or `addon.ltx`",
            src_dir.display()
        )));
    }
    if !options.dry_run {
        // Default policy: refuse any non-empty destination (with or without
        // `addon.toml`) unless `--force` is given (plan 82 §3 A6).
        match fs::symlink_metadata(out_dir) {
            Ok(meta) => {
                if !meta.is_dir() {
                    return Err(ImportError::OutputExists(out_dir.to_path_buf()));
                }
                let mut entries = fs::read_dir(out_dir).map_err(|e| io_err(out_dir, e))?;
                if entries.next().is_some() && !options.force {
                    return Err(ImportError::OutputExists(out_dir.to_path_buf()));
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => return Err(io_err(out_dir, err)),
        }
    }

    let mut warnings: Vec<Diagnostic> = Vec::new();
    let meta = parse_legacy_meta(src_dir, legacy_doc.as_ref(), &mut warnings);
    let mut planned: Vec<Planned> = Vec::new();
    let mut entry_script: Option<String> = None;

    // Legacy explicit Lua entry: keep only when a matching `.lua` file exists.
    if let Some(entry) = &meta.lua_entry {
        let lua_path = gamedata.join("scripts").join(format!("{entry}.lua"));
        if lua_path.is_file() {
            entry_script = Some(format!("scripts/{entry}.lua"));
            let rel = format!("gamedata/scripts/{entry}.lua");
            planned.push(Planned {
                source: lua_path,
                source_rel: rel,
                dest_rel: format!("scripts/{entry}.lua"),
                kind: ImportFileKind::Script,
            });
            warnings.push(Diagnostic::warning(
                codes::IMPORT_UNSUPPORTED,
                "lua.entry",
                format!(
                    "legacy Lua entry '{}' uses X-Ray/gw-site APIs and must be ported to gwe.*; module copied to scripts/{entry}.lua",
                    entry
                ),
            ));
        } else {
            warnings.push(Diagnostic::warning(
                codes::IMPORT_UNSUPPORTED,
                "lua.entry",
                format!(
                    "[lua] entry '{entry}' declared in addon.ltx has no gamedata/scripts/{entry}.lua; [lua] section omitted"
                ),
            ));
        }
    }

    // gamedata/ -> content/ and patches/.
    if gamedata.is_dir() {
        let mut files = Vec::new();
        let mut archives = Vec::new();
        let mut skipped_dirs = Vec::new();
        walk_gamedata(&gamedata, "", &mut files, &mut archives, &mut skipped_dirs);
        for dir in skipped_dirs {
            warnings.push(Diagnostic::warning(
                codes::IMPORT_UNSUPPORTED,
                dir,
                "legacy alias `@...` directories are not copied (use addon aliases from the package layout)",
            ));
        }
        for archive in archives {
            warnings.push(Diagnostic::warning(
                codes::IMPORT_SKIPPED,
                archive,
                "X-Ray `.db`/`.xdb` archives are not mounted and were skipped",
            ));
        }
        for (rel, path) in files {
            let lower = rel.to_ascii_lowercase();
            if entry_script.as_deref() == Some(rel.as_str()) {
                continue;
            }
            if is_legacy_script(&lower) {
                warnings.push(Diagnostic::warning(
                    codes::IMPORT_UNSUPPORTED,
                    format!("gamedata/{rel}"),
                    "legacy Lua script copied to content/scripts/: X-Ray/gw-site script APIs must be ported to gwe.*",
                ));
            }
            if is_mod_ltx(&lower) {
                let dest = format!("patches/{rel}");
                warnings.push(Diagnostic::warning(
                    codes::IMPORT_UNSUPPORTED,
                    format!("gamedata/{rel}"),
                    format!("legacy DLTX patch preserved as `{dest}`; the file-patch layer is not executed by API-1a"),
                ));
                planned.push(Planned {
                    source: path,
                    source_rel: format!("gamedata/{rel}"),
                    dest_rel: dest,
                    kind: ImportFileKind::PatchLtx,
                });
            } else {
                planned.push(Planned {
                    source: path,
                    source_rel: format!("gamedata/{rel}"),
                    dest_rel: format!("content/{rel}"),
                    kind: ImportFileKind::Content,
                });
            }
        }
    } else {
        warnings.push(Diagnostic::warning(
            codes::IMPORT_UNSUPPORTED,
            "gamedata",
            "legacy addon has no `gamedata/` folder; only the manifest and root extras are considered",
        ));
    }

    // Root extras: bin/, slots/, merge/, known root content dirs.
    for dir in ["slots", "merge"] {
        if src_dir.join(dir).is_dir() {
            warnings.push(Diagnostic::warning(
                codes::IMPORT_UNSUPPORTED,
                dir,
                format!("legacy `{dir}/` is not representable in addon.toml schema 1 and was skipped"),
            ));
        }
    }
    for dir in [
        "ai", "anims", "configs", "levels", "meshes", "scripts", "shaders", "sounds", "spawns",
        "textures", "ui",
    ] {
        if src_dir.join(dir).is_dir() {
            warnings.push(Diagnostic::warning(
                codes::IMPORT_UNSUPPORTED,
                dir,
                format!("content folder `{dir}/` at the addon root is not mounted in the legacy layout and was skipped (expected `gamedata/{dir}/`)"),
            ));
        }
    }
    let mut plugin_name = meta.plugin_name.clone();
    let bin_dir = src_dir.join("bin");
    if bin_dir.is_dir() {
        let mut bin_files = Vec::new();
        walk_simple(&bin_dir, "", &mut bin_files);
        for (rel, path) in &bin_files {
            let stem = Path::new(rel)
                .file_stem()
                .and_then(|s| s.to_str())
                .map(str::to_string);
            let is_lib = rel
                .to_ascii_lowercase()
                .ends_with(".dll")
                || rel.to_ascii_lowercase().ends_with(".so")
                || rel.to_ascii_lowercase().ends_with(".dylib");
            if plugin_name.is_none() && is_lib {
                plugin_name = stem.clone();
            }
            planned.push(Planned {
                source: path.clone(),
                source_rel: format!("bin/{rel}"),
                dest_rel: format!("native/{rel}"),
                kind: ImportFileKind::Native,
            });
        }
        if !bin_files.is_empty() {
            warnings.push(Diagnostic::warning(
                codes::IMPORT_UNSUPPORTED,
                "bin",
                "legacy plugin binaries are copied to `native/<os>/<arch>/`; they must be ported to GWE Plugin ABI v1",
            ));
        }
    }

    // Deterministic file order by destination path.
    planned.sort_by(|a, b| a.dest_rel.cmp(&b.dest_rel));
    let manifest_toml = build_manifest_toml(&meta, &planned, plugin_name.as_deref());
    let parse_outcome = parse_manifest(&manifest_toml);
    if parse_outcome.manifest.is_none() {
        return Err(ImportError::InvalidOutput(parse_outcome.diagnostics));
    }

    let hash_entries: Vec<(String, PathBuf)> = planned
        .iter()
        .map(|p| (p.dest_rel.clone(), p.source.clone()))
        .collect();
    let content_hash = content_hash_files(hash_entries).map_err(|err| match err {
        crate::hash::HashError::Io { path, source } => io_err(&path, source),
    })?;

    let imported_files: Vec<ImportedFile> = planned
        .iter()
        .map(|p| ImportedFile {
            source: p.source_rel.clone(),
            dest: p.dest_rel.clone(),
            kind: p.kind,
        })
        .collect();

    let mut report = ImportReport {
        source_dir: src_dir.to_path_buf(),
        out_dir: out_dir.to_path_buf(),
        id: meta.id.clone(),
        manifest_toml: manifest_toml.clone(),
        files: imported_files,
        warnings,
        limitations: LIMITATIONS.iter().map(|s| s.to_string()).collect(),
        content_hash: content_hash.clone(),
        written: false,
        dry_run: options.dry_run,
        validation: None,
    };

    if options.dry_run {
        let diags = parse_outcome.diagnostics;
        report.validation = Some(PackageValidation {
            manifest: parse_outcome.manifest,
            diagnostics: diags,
            content_hash: Some(content_hash),
            ..PackageValidation::default()
        });
        return Ok(report);
    }

    // Transactional publish: build the whole package in a sibling temporary
    // directory, validate it there, then swap it into place. On any failure
    // the temporary tree is removed and an existing destination (and its
    // neighbours) stay untouched (plan 82 §3 A6).
    let validation = publish_package(out_dir, &manifest_toml, &planned, &content_hash)?;
    report.written = true;
    report.validation = Some(validation);
    Ok(report)
}

/// Sibling temporary/backup prefix for transactional output publishing.
fn import_temp_prefix(out_dir: &Path) -> Result<(PathBuf, String), ImportError> {
    let parent = match out_dir.parent() {
        Some(p) if !p.as_os_str().is_empty() => p.to_path_buf(),
        _ => PathBuf::from("."),
    };
    let Some(name) = out_dir.file_name() else {
        return Err(ImportError::Io {
            path: out_dir.to_path_buf(),
            source: std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "output directory path has no name",
            ),
        });
    };
    let prefix = format!(".{}.gwe-import-", name.to_string_lossy());
    Ok((parent, prefix))
}

fn import_temp_path(out_dir: &Path, kind: &str) -> Result<PathBuf, ImportError> {
    let (parent, prefix) = import_temp_prefix(out_dir)?;
    let seq = IMPORT_TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
    Ok(parent.join(format!("{prefix}{kind}-{}-{seq}", std::process::id())))
}

/// Remove stale temporary/backup trees of earlier interrupted runs for the
/// same destination (filesystem entries are ours by their reserved prefix).
fn cleanup_stale_import_trees(out_dir: &Path) -> Result<(), ImportError> {
    let (parent, prefix) = import_temp_prefix(out_dir)?;
    let Ok(rd) = fs::read_dir(&parent) else {
        return Ok(());
    };
    for entry in rd.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if !name.starts_with(&prefix) {
            continue;
        }
        let path = entry.path();
        let result = if path.is_dir() {
            fs::remove_dir_all(&path)
        } else {
            fs::remove_file(&path)
        };
        // Best-effort: a locked stale entry must not block a new import.
        let _ = result;
    }
    Ok(())
}

fn publish_package(
    out_dir: &Path,
    manifest_toml: &str,
    planned: &[Planned],
    expected_hash: &str,
) -> Result<PackageValidation, ImportError> {
    let (parent, _) = import_temp_prefix(out_dir)?;
    fs::create_dir_all(&parent).map_err(|e| io_err(&parent, e))?;
    cleanup_stale_import_trees(out_dir)?;
    let tmp = import_temp_path(out_dir, "tmp")?;
    let backup = import_temp_path(out_dir, "old")?;
    let staged = (|| -> Result<PackageValidation, ImportError> {
        fs::create_dir_all(&tmp).map_err(|e| io_err(&tmp, e))?;
        for p in planned {
            let dest = tmp.join(p.dest_rel.replace('/', std::path::MAIN_SEPARATOR_STR));
            if let Some(dir) = dest.parent() {
                fs::create_dir_all(dir).map_err(|e| io_err(dir, e))?;
            }
            fs::copy(&p.source, &dest).map_err(|e| io_err(&p.source, e))?;
        }
        let manifest_path = tmp.join(PACKAGE_MANIFEST);
        fs::write(&manifest_path, manifest_toml).map_err(|e| io_err(&manifest_path, e))?;
        let validation = validate_package(&tmp, &ValidateOptions::default());
        if validation.has_errors() {
            return Err(ImportError::InvalidOutput(validation.diagnostics));
        }
        match validation.content_hash.as_deref() {
            Some(actual) if actual == expected_hash => {}
            Some(actual) => {
                return Err(ImportError::Io {
                    path: out_dir.to_path_buf(),
                    source: std::io::Error::new(
                        std::io::ErrorKind::Other,
                        format!(
                            "source content changed during import: planned content_hash {expected_hash}, written {actual}"
                        ),
                    ),
                });
            }
            None => {
                return Err(ImportError::Io {
                    path: out_dir.to_path_buf(),
                    source: std::io::Error::new(
                        std::io::ErrorKind::Other,
                        "written package content_hash could not be computed",
                    ),
                });
            }
        }
        Ok(validation)
    })();
    let validation = match staged {
        Ok(validation) => validation,
        Err(err) => {
            let _ = fs::remove_dir_all(&tmp);
            return Err(err);
        }
    };
    let destination_exists = fs::symlink_metadata(out_dir).is_ok();
    if destination_exists {
        // Keep the previous version until the new tree is in place.
        if let Err(err) = fs::rename(out_dir, &backup) {
            let _ = fs::remove_dir_all(&tmp);
            return Err(io_err(out_dir, err));
        }
        if let Err(err) = fs::rename(&tmp, out_dir) {
            // Roll back to the previous version.
            let _ = fs::rename(&backup, out_dir);
            let _ = fs::remove_dir_all(&tmp);
            return Err(io_err(out_dir, err));
        }
        let _ = fs::remove_dir_all(&backup);
    } else if let Err(err) = fs::rename(&tmp, out_dir) {
        let _ = fs::remove_dir_all(&tmp);
        return Err(io_err(out_dir, err));
    }
    Ok(validation)
}

fn is_legacy_script(lower_rel: &str) -> bool {
    if !lower_rel.starts_with("scripts/") {
        return false;
    }
    lower_rel.ends_with(".lua") || lower_rel.ends_with(".script")
}

fn is_mod_ltx(lower_rel: &str) -> bool {
    if !lower_rel.starts_with("configs/") || !lower_rel.ends_with(".ltx") {
        return false;
    }
    let name = lower_rel.rsplit('/').next().unwrap_or(lower_rel);
    let Some(rest) = name.strip_prefix("mod_").and_then(|s| s.strip_suffix(".ltx")) else {
        return false;
    };
    match rest.split_once('_') {
        Some((stem, suffix)) => !stem.is_empty() && !suffix.is_empty(),
        None => false,
    }
}

fn walk_gamedata(
    gamedata: &Path,
    rel: &str,
    files: &mut Vec<(String, PathBuf)>,
    archives: &mut Vec<String>,
    skipped_dirs: &mut Vec<String>,
) {
    let dir = if rel.is_empty() {
        gamedata.to_path_buf()
    } else {
        gamedata.join(rel)
    };
    let Ok(rd) = fs::read_dir(&dir) else {
        return;
    };
    let mut names: Vec<String> = Vec::new();
    for entry in rd.flatten() {
        names.push(entry.file_name().to_string_lossy().into_owned());
    }
    names.sort_by(|a, b| {
        a.to_ascii_lowercase()
            .cmp(&b.to_ascii_lowercase())
            .then_with(|| a.cmp(b))
    });
    for name in names {
        let child_rel = if rel.is_empty() {
            name.clone()
        } else {
            format!("{rel}/{name}")
        };
        let path = gamedata.join(&child_rel);
        if path.is_dir() {
            if name.starts_with('.') || is_ignored_dir_name(&name) {
                continue;
            }
            if name.starts_with('@') {
                skipped_dirs.push(format!("gamedata/{child_rel}"));
                continue;
            }
            walk_gamedata(gamedata, &child_rel, files, archives, skipped_dirs);
        } else if path.is_file() {
            if name.starts_with('.') || is_ignored_file_name(&name) {
                continue;
            }
            let lower = name.to_ascii_lowercase();
            if lower.ends_with(".db") || lower.ends_with(".xdb") {
                archives.push(format!("gamedata/{child_rel}"));
                continue;
            }
            files.push((child_rel, path));
        }
    }
}

fn walk_simple(root: &Path, rel: &str, out: &mut Vec<(String, PathBuf)>) {
    let dir = if rel.is_empty() {
        root.to_path_buf()
    } else {
        root.join(rel)
    };
    let Ok(rd) = fs::read_dir(&dir) else {
        return;
    };
    let mut names: Vec<String> = Vec::new();
    for entry in rd.flatten() {
        names.push(entry.file_name().to_string_lossy().into_owned());
    }
    names.sort_by(|a, b| {
        a.to_ascii_lowercase()
            .cmp(&b.to_ascii_lowercase())
            .then_with(|| a.cmp(b))
    });
    for name in names {
        let child_rel = if rel.is_empty() {
            name.clone()
        } else {
            format!("{rel}/{name}")
        };
        let path = root.join(&child_rel);
        if path.is_dir() {
            if name.starts_with('.') || is_ignored_dir_name(&name) {
                continue;
            }
            walk_simple(root, &child_rel, out);
        } else if path.is_file() {
            if name.starts_with('.') || is_ignored_file_name(&name) {
                continue;
            }
            out.push((child_rel, path));
        }
    }
}

