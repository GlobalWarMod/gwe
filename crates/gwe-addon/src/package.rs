//! Package validation (`gwe-addon validate <dir>`): manifest + package layout
//! rules of plan 45 §3.1/§3.5 (Q2): `addon.toml` at the root, content layers,
//! `scripts/` Lua entries, `native/` plugin libraries, `patches/*.patch.toml`,
//! case-only duplicate files inside a layer, legacy `gamedata/` and `wasm/`
//! notices and `[integrity] content_hash`.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;


use crate::diagnostic::{codes, Diagnostic, ValidateOptions};
use crate::hash::{content_hash_dir, is_ignored_dir_name, is_ignored_file_name};
use crate::manifest::{ContentLayer, Manifest};
use crate::parse::parse_manifest_with;
use crate::target::{self, Target};

/// Result of [`validate_package`].
#[derive(Clone, Debug, Default)]
pub struct PackageValidation {
    /// Validated manifest (`None` when the manifest is missing/invalid).
    pub manifest: Option<Manifest>,
    /// All manifest, layout and patch diagnostics.
    pub diagnostics: Vec<Diagnostic>,
    /// Deterministic `content_hash` of the package folder (when readable).
    pub content_hash: Option<String>,
    /// Relative path of the native library that was found (`None` when absent
    /// or ambiguous).
    pub plugin_library: Option<String>,
    /// True when a declared plugin is unavailable (missing library or policy).
    pub plugin_disabled: bool,
    /// True when the package was checked against a concrete [`Target`].
    pub target_checked: bool,
}

impl PackageValidation {
    /// True when no error was reported.
    pub fn is_valid(&self) -> bool {
        !self.has_errors()
    }

    /// True when at least one error was reported.
    pub fn has_errors(&self) -> bool {
        self.diagnostics.iter().any(Diagnostic::is_error)
    }

    /// Number of errors.
    pub fn error_count(&self) -> usize {
        self.diagnostics.iter().filter(|d| d.is_error()).count()
    }

    /// Number of warnings.
    pub fn warning_count(&self) -> usize {
        self.diagnostics.iter().filter(|d| d.is_warning()).count()
    }

    /// Error diagnostics.
    pub fn errors(&self) -> impl Iterator<Item = &Diagnostic> {
        self.diagnostics.iter().filter(|d| d.is_error())
    }

    /// Warning diagnostics.
    pub fn warnings(&self) -> impl Iterator<Item = &Diagnostic> {
        self.diagnostics.iter().filter(|d| d.is_warning())
    }
}

/// Validate an addon package directory (target-independent layout analysis).
pub fn validate_package(dir: &Path, options: &ValidateOptions) -> PackageValidation {
    validate_package_inner(dir, options, None)
}

/// Validate an addon package directory against a concrete target environment
/// (plan 82 §3 A2): engine/API versions, side, OS/architecture library variant
/// and trust policy are checked in addition to the layout.
pub fn validate_package_for_target(
    dir: &Path,
    options: &ValidateOptions,
    target: &Target,
) -> PackageValidation {
    validate_package_inner(dir, options, Some(target))
}

fn validate_package_inner(
    dir: &Path,
    options: &ValidateOptions,
    target: Option<&Target>,
) -> PackageValidation {
    let mut out = PackageValidation::default();
    out.target_checked = target.is_some();
    if !dir.is_dir() {
        out.diagnostics.push(Diagnostic::error(
            codes::PACKAGE_DIR,
            dir.display().to_string(),
            format!("package directory '{}' does not exist", dir.display()),
        ));
        return out;
    }
    let manifest_path = dir.join("addon.toml");
    let src = match fs::read_to_string(&manifest_path) {
        Ok(src) => src,
        Err(err) => {
            out.diagnostics.push(Diagnostic::error(
                codes::MANIFEST_MISSING,
                "addon.toml",
                format!("cannot read '{}': {err}", manifest_path.display()),
            ));
            return out;
        }
    };
    let outcome = parse_manifest_with(&src, options);
    out.diagnostics.extend(outcome.diagnostics);
    let Some(manifest) = outcome.manifest else {
        return out;
    };
    out.manifest = Some(manifest.clone());

    match content_hash_dir(dir) {
        Ok(hash) => {
            if let Some(integrity) = &manifest.integrity {
                // Only SHA-256 is implemented; other algorithms (e.g. blake3)
                // are diagnosed by the parser and their hash is not compared
                // against a different algorithm's digest.
                if integrity.algorithm == "sha256"
                    && !integrity.content_hash.is_empty()
                    && !integrity
                        .content_hash
                        .eq_ignore_ascii_case(&hash)
                {
                    out.diagnostics.push(Diagnostic::error(
                        codes::CONTENT_HASH_MISMATCH,
                        "integrity.content_hash",
                        format!(
                            "recorded content_hash '{}' does not match package content_hash '{hash}'",
                            integrity.content_hash
                        ),
                    ));
                }
            }
            out.content_hash = Some(hash);
        }
        Err(err) => out.diagnostics.push(Diagnostic::error(
            codes::CONTENT_HASH_IO,
            "content_hash",
            format!("cannot compute package content_hash: {err}"),
        )),
    }

    if dir.join("gamedata").is_dir() {
        out.diagnostics.push(Diagnostic::warning(
            codes::LEGACY_LAYOUT,
            "gamedata",
            "legacy `gamedata/` is not mounted in the package format; move files to `content/` (run `gwe-addon import-xray`)",
        ));
    }
    if dir.join("wasm").is_dir() {
        out.diagnostics.push(Diagnostic::warning(
            codes::WASM_EXCLUDED,
            "wasm",
            "`wasm/` is not supported (decision Q4: native C ABI only)",
        ));
    }

    let layers: Vec<ContentLayer> = if manifest.content.is_empty() {
        vec![ContentLayer::default()]
    } else {
        manifest.content.clone()
    };
    for (i, layer) in layers.iter().enumerate() {
        let layer_dir = dir.join(&layer.path);
        if !layer_dir.is_dir() {
            out.diagnostics.push(Diagnostic::warning(
                codes::CONTENT_MISSING,
                if manifest.content.is_empty() {
                    "content".to_string()
                } else {
                    format!("content[{i}].path")
                },
                format!("content layer '{}' does not exist", layer.path),
            ));
            continue;
        }
        for group in find_case_duplicates(&layer_dir) {
            out.diagnostics.push(Diagnostic::warning(
                codes::CASE_DUPLICATE,
                format!("{}/{}", layer.path, group[0]),
                format!(
                    "files differ only by case inside layer '{}': {} (winner is resolved by case-insensitive match)",
                    layer.path,
                    group.join(", ")
                ),
            ));
        }
    }

    let (lua_diags, _) = target::lua_diagnostics(dir, &manifest, target.map(|t| t.side));
    out.diagnostics.extend(lua_diags);
    if manifest.lua.is_none() && dir.join("scripts").is_dir() {
        out.diagnostics.push(Diagnostic::warning(
            codes::SCRIPTS_UNUSED,
            "scripts",
            "`scripts/` exists but `[lua]` is not declared; the files are not loaded",
        ));
    }

    let (plugin_diags, plugin_library, plugin_disabled) =
        target::plugin_diagnostics(dir, &manifest, target);
    out.diagnostics.extend(plugin_diags);
    out.plugin_library = plugin_library;
    out.plugin_disabled = plugin_disabled;

    let patches = target::patch_diagnostics(dir);
    out.diagnostics.extend(patches);
    if let Some(target) = target {
        out.diagnostics
            .extend(target::target_env_diagnostics(&manifest, target));
    }

    out
}

/// Case-insensitive duplicate relative paths inside one directory tree.
/// Each group contains the original relative paths in sorted order.
pub fn find_case_duplicates(root: &Path) -> Vec<Vec<String>> {
    let mut map: BTreeMap<String, Vec<String>> = BTreeMap::new();
    collect_files(root, "", &mut map);
    let mut groups: Vec<Vec<String>> = map
        .into_values()
        .filter(|names| names.len() > 1)
        .map(|mut names| {
            names.sort();
            names
        })
        .collect();
    groups.sort();
    groups
}

fn collect_files(root: &Path, rel: &str, out: &mut BTreeMap<String, Vec<String>>) {
    let dir = if rel.is_empty() {
        root.to_path_buf()
    } else {
        root.join(rel)
    };
    let Ok(rd) = fs::read_dir(&dir) else {
        return;
    };
    for entry in rd.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if is_ignored_file_name(&name) {
            continue;
        }
        let child = if rel.is_empty() {
            name.clone()
        } else {
            format!("{rel}/{name}")
        };
        let path = entry.path();
        if path.is_dir() {
            if is_ignored_dir_name(&name) {
                continue;
            }
            collect_files(root, &child, out);
        } else if path.is_file() {
            out.entry(child.to_ascii_lowercase()).or_default().push(child);
        }
    }
}
