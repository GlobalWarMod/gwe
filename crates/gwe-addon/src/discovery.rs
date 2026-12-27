//! Addon discovery: scan explicit addon directories and profile entries,
//! parse `addon.toml` with the existing validator and record duplicate ids
//! (plan 45 §3.1–§3.3).
//!
//! Discovery order is the deterministic base of load order: entries of
//! `addon_dirs` in list order (inside each folder: an `addon.toml` directly
//! in the folder, otherwise its subfolders sorted case-insensitively by name;
//! dot-prefixed folders are skipped), then the `[[addons]]` entries of the
//! profile in list order.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use gwe_registry::AddonId;

use crate::diagnostic::{codes, Diagnostic, ValidateOptions};
use crate::manifest::Manifest;
use crate::parse::{parse_manifest_with, ParseOutcome};
use crate::profile::{Profile, Trust};

/// Where a candidate was discovered.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CandidateSource {
    /// Explicit addon root from `--addon-dir` (index in `addon_dirs`).
    AddonDir {
        /// Index in [`DiscoveryOptions::addon_dirs`].
        dir_index: usize,
    },
    /// Entry of the profile `[[addons]]` list.
    Profile {
        /// Index in [`Profile::addons`].
        index: usize,
    },
}

/// One discovered addon folder.
#[derive(Clone, Debug)]
pub struct DiscoveredAddon {
    /// Addon package folder.
    pub dir: PathBuf,
    /// Folder name (used as label when the manifest is invalid).
    pub dir_name: String,
    /// Validated manifest, `None` when parsing/validation failed.
    pub manifest: Option<Manifest>,
    /// Manifest diagnostics (errors/warnings).
    pub diagnostics: Vec<Diagnostic>,
    /// Addon id when known (from the manifest or the profile entry).
    pub id: Option<AddonId>,
    /// Whether the addon is enabled (explicit dirs are always enabled).
    pub enabled: bool,
    /// Trust level assigned by the profile (never from the manifest).
    pub trust: Option<Trust>,
    /// Priority override from the profile entry.
    pub priority_override: Option<i32>,
    /// Discovery source.
    pub source: CandidateSource,
    /// Global discovery sequence number (0-based).
    pub source_index: usize,
    /// Index of the first candidate with the same id, when this is a duplicate.
    pub duplicate_of: Option<usize>,
}

impl DiscoveredAddon {
    /// Short label: addon id or folder name.
    pub fn label(&self) -> &str {
        self.id
            .as_ref()
            .map(AddonId::as_str)
            .unwrap_or(self.dir_name.as_str())
    }

    /// True when a previous candidate already claimed the same addon id.
    pub fn is_duplicate(&self) -> bool {
        self.duplicate_of.is_some()
    }

    /// Manifest parsed and id not duplicated (still subject to resolution).
    pub fn is_valid(&self) -> bool {
        self.manifest.is_some() && self.duplicate_of.is_none() && !self.has_errors()
    }

    /// True when at least one error diagnostic was attached to this candidate
    /// (manifest parse/validation error or profile/package id mismatch).
    pub fn has_errors(&self) -> bool {
        self.diagnostics.iter().any(Diagnostic::is_error)
    }
}

/// Inputs of [`discover`].
#[derive(Clone, Debug, Default)]
pub struct DiscoveryOptions {
    /// Explicit addon roots (`--addon-dir`, each may contain one addon folder
    /// directly or several addon folders one level deep).
    pub addon_dirs: Vec<PathBuf>,
    /// Optional profile whose `[[addons]]` entries are appended after the
    /// explicit directories.
    pub profile: Option<Profile>,
    /// Manifest validation options (`strict` for `--addon-strict`).
    pub validate: ValidateOptions,
}

/// Result of discovery.
#[derive(Clone, Debug, Default)]
pub struct Discovery {
    /// Candidates in discovery order (invalid/duplicate ones included).
    pub candidates: Vec<DiscoveredAddon>,
    /// Discovery-level diagnostics (missing directories, duplicate ids).
    pub diagnostics: Vec<Diagnostic>,
    /// Profile used for discovery (slot/conflict rules and pack).
    pub profile: Option<Profile>,
}

impl Discovery {
    /// First candidate with the given id.
    pub fn get(&self, id: &str) -> Option<&DiscoveredAddon> {
        self.candidates
            .iter()
            .find(|c| c.id.as_ref().is_some_and(|a| a.as_str() == id))
    }

    /// Candidate by 0-based discovery index.
    pub fn by_index(&self, index: usize) -> Option<&DiscoveredAddon> {
        self.candidates.get(index)
    }

    /// Number of candidates with a parsed manifest and a unique id.
    pub fn valid_count(&self) -> usize {
        self.candidates.iter().filter(|c| c.is_valid()).count()
    }
}

/// Discover addons from explicit directories and an optional profile.
pub fn discover(options: &DiscoveryOptions) -> Discovery {
    let mut candidates: Vec<DiscoveredAddon> = Vec::new();
    let mut diagnostics: Vec<Diagnostic> = Vec::new();
    let mut next_seq = 0usize;

    for (dir_index, root) in options.addon_dirs.iter().enumerate() {
        if !root.is_dir() {
            diagnostics.push(Diagnostic::error(
                codes::ADDON_DIR_MISSING,
                root.display().to_string(),
                format!("addon directory '{}' does not exist", root.display()),
            ));
            continue;
        }
        if root.join("addon.toml").is_file() {
            let candidate = load_candidate(
                root.clone(),
                CandidateSource::AddonDir { dir_index },
                next_seq,
                true,
                None,
                None,
                None,
                &options.validate,
            );
            candidates.push(candidate);
            next_seq += 1;
            continue;
        }
        for sub in sorted_subdirs(root) {
            if !sub.join("addon.toml").is_file() {
                continue;
            }
            let candidate = load_candidate(
                sub,
                CandidateSource::AddonDir { dir_index },
                next_seq,
                true,
                None,
                None,
                None,
                &options.validate,
            );
            candidates.push(candidate);
            next_seq += 1;
        }
    }

    if let Some(profile) = &options.profile {
        for (index, entry) in profile.addons.iter().enumerate() {
            let dir = profile.resolve_addon_dir(entry);
            let trust = Some(entry.trust.unwrap_or_default());
            let priority = entry.priority.or(entry.order);
            let source = CandidateSource::Profile { index };
            if !dir.is_dir() {
                candidates.push(DiscoveredAddon {
                    dir_name: entry.id.as_str().to_string(),
                    dir,
                    manifest: None,
                    diagnostics: vec![Diagnostic::error(
                        codes::ADDON_DIR_MISSING,
                        format!("addons[{index}]"),
                        format!(
                            "addon directory for '{}' does not exist",
                            entry.id.as_str()
                        ),
                    )],
                    id: Some(entry.id.clone()),
                    enabled: entry.enabled,
                    trust,
                    priority_override: priority,
                    source,
                    source_index: next_seq,
                    duplicate_of: None,
                });
            } else {
                candidates.push(load_candidate(
                    dir,
                    source,
                    next_seq,
                    entry.enabled,
                    trust,
                    priority,
                    Some(entry.id.clone()),
                    &options.validate,
                ));
            }
            next_seq += 1;
        }
    }

    // Duplicate ids: the first candidate in discovery order wins; later ones
    // are `skipped` with a diagnostic (plan 45 §3.2).
    let mut first_by_id: BTreeMap<AddonId, usize> = BTreeMap::new();
    for index in 0..candidates.len() {
        let Some(id) = candidates[index].id.clone() else {
            continue;
        };
        if let Some(first) = first_by_id.get(&id).copied() {
            let first_dir = candidates[first].dir.clone();
            candidates[index].duplicate_of = Some(first);
            let label = candidates[index].label().to_string();
            let msg = format!(
                "duplicate addon id '{}': '{}' is skipped, first is '{}'",
                id.as_str(),
                candidates[index].dir.display(),
                first_dir.display()
            );
            diagnostics.push(Diagnostic::warning(
                codes::DUPLICATE_ID,
                format!("addon.{id}"),
                msg.clone(),
            ));
            candidates[index]
                .diagnostics
                .push(Diagnostic::warning(codes::DUPLICATE_ID, "addon.id", msg));
            let _ = label;
        } else {
            first_by_id.insert(id, index);
        }
    }
    Discovery {
        candidates,
        diagnostics,
        profile: options.profile.clone(),
    }
}

#[allow(clippy::too_many_arguments)]
fn load_candidate(
    dir: PathBuf,
    source: CandidateSource,
    source_index: usize,
    enabled: bool,
    trust: Option<Trust>,
    priority_override: Option<i32>,
    forced_id: Option<AddonId>,
    validate: &ValidateOptions,
) -> DiscoveredAddon {
    let dir_name = dir
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let manifest_path = dir.join("addon.toml");
    let src = match fs::read_to_string(&manifest_path) {
        Ok(s) => s,
        Err(err) => {
            return DiscoveredAddon {
                dir,
                dir_name,
                manifest: None,
                diagnostics: vec![Diagnostic::error(
                    codes::MANIFEST_MISSING,
                    "addon.toml",
                    format!("cannot read '{}': {err}", manifest_path.display()),
                )],
                id: forced_id,
                enabled,
                trust,
                priority_override,
                source,
                source_index,
                duplicate_of: None,
            };
        }
    };
    let outcome: ParseOutcome = parse_manifest_with(&src, validate);
    let manifest = outcome.manifest.clone();
    let mut diagnostics = outcome.diagnostics;
    let mut trust = trust;
    let mut priority_override = priority_override;
    let id = manifest.as_ref().map(|m| m.addon.id.clone());
    // Profile settings (trust/priority) must never be inherited by a package
    // whose manifest declares a different id (plan 82 §3 A3).
    if let (Some(m), Some(forced)) = (&manifest, &forced_id) {
        if m.addon.id != *forced {
            diagnostics.push(Diagnostic::error(
                codes::ADDON_ID_MISMATCH,
                "addon.id",
                format!(
                    "package '{}' declares id '{}', but the profile entry expects '{}'; profile settings are not applied",
                    dir.display(),
                    m.addon.id.as_str(),
                    forced.as_str()
                ),
            ));
            trust = None;
            priority_override = None;
        }
    }
    DiscoveredAddon {
        dir,
        dir_name,
        manifest,
        diagnostics,
        id: id.or(forced_id),
        enabled,
        trust,
        priority_override,
        source,
        source_index,
        duplicate_of: None,
    }
}
fn sorted_subdirs(dir: &Path) -> Vec<PathBuf> {
    let mut names: Vec<String> = Vec::new();
    if let Ok(rd) = fs::read_dir(dir) {
        for entry in rd.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.starts_with('.') {
                continue;
            }
            if entry.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                names.push(name);
            }
        }
    }
    names.sort_by(|a, b| {
        a.to_ascii_lowercase()
            .cmp(&b.to_ascii_lowercase())
            .then_with(|| a.cmp(b))
    });
    names.into_iter().map(|name| dir.join(name)).collect()
}
