//! External WGSL shader files: search order, minimal preprocessor
//! (`#include` + `#if hdr`) and the process-wide resolver.
//!
//! Read WGSL from the game data tree. An explicit shader directory can
//! override individual files. Never mirror files from a checkout or executable.
//!
//! The preprocessor understands only:
//! * `#include "name.wgsl"` — recursive (cycle + depth checked);
//! * `#if local_bounce` and `#if gtao` select the optional deferred lighting variants;
//! * `#if optic` selects the optional fixed scope overlay;
//! * `#if water_ssr` selects the paired HDR copy and water surface variants;
//! * `#if water_rt_debug` isolates the water reflection source overlay;
//! * `#if hdr` / `#if !hdr` / `#else` / `#endif` — HDR vs legacy variant;
//! * `{{name}}` template variables (bind group / binding numbers) passed by
//!   the Rust builder.

use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

use gwe_rhi::{Device, RhiError, ShaderEntryPoint, ShaderErrorStage, ShaderSource};

use crate::shader_cache;

/// Maximum `#include` nesting depth.
pub const MAX_INCLUDE_DEPTH: usize = 16;
/// Maximum number of source files read (the requested shader plus every
/// `#include` occurrence) while expanding one shader. Bounds repeated
/// expansion of shared includes: a diamond graph of 17 files (double include
/// at every level up to the depth limit) is 131 071 visits without a cap,
/// while real shader trees need a few dozen. Exceeding it fails the load with
/// the include chain instead of growing memory.
pub const MAX_INCLUDE_VISITS: usize = 512;
/// Maximum total source bytes read while expanding one shader. Complements
/// [`MAX_INCLUDE_VISITS`] for a single huge include; the file size is checked
/// before reading so an over-limit file is never loaded into memory.
pub const MAX_SOURCE_BYTES: u64 = 4 * 1024 * 1024;
/// Maximum size of the expanded (preprocessed) text produced for one shader.
/// Safety net for the output string: repeated includes multiply the text, so
/// it is checked before every appended line.
pub const MAX_EXPANDED_BYTES: usize = 8 * 1024 * 1024;
/// Working shader directory relative to a game install root (the directory
/// that contains `gamedata/`).
pub const SHADER_SUBDIR: &str = "gamedata/shaders/gwe";
/// Working shader directory relative to the game data root itself (the
/// `gamedata/` directory, as opened by `gwe_assets::AssetRoot`).
pub const SHADER_DATA_SUBDIR: &str = "shaders/gwe";
/// Compilation cache directory inside the game root.
pub const CACHE_SUBDIR: &str = "appdata/shaders_cache/gwe";

/// Resolves the working shader directory for `root`.
///
/// Mirrors `gwe_assets::AssetRoot::open`: a `root` that contains `gamedata/`
/// is the install directory (shaders live under `<root>/gamedata/shaders/gwe`);
/// a `root` that is already the `gamedata` directory (named `gamedata`, or a
/// data tree with `levels/` / `configs/`) maps to `<root>/shaders/gwe` so no
/// nested `gamedata/gamedata` tree is ever written. An empty or not yet
/// populated install root keeps the legacy `<root>/gamedata/shaders/gwe` path.
pub fn shader_game_dir(root: &Path) -> PathBuf {
    if root.join("gamedata").is_dir() {
        return root.join(SHADER_SUBDIR);
    }
    let named_gamedata = root
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.eq_ignore_ascii_case("gamedata"));
    let looks_like_data = root.join("levels").is_dir() || root.join("configs").is_dir();
    if named_gamedata || looks_like_data {
        root.join(SHADER_DATA_SUBDIR)
    } else {
        root.join(SHADER_SUBDIR)
    }
}

/// Template variables without shadow/cloud placeholders.
pub const VARS_NONE: &[(&str, &str)] = &[];
/// `sky.wgsl`: cloud stack uniform at group 0, binding 6.
pub const VARS_SKY: &[(&str, &str)] = &[("group", "0"), ("cloud_binding", "6")];
/// Shadow block in group 1 (scene + lighting shaders).
pub const VARS_SHADOW_1: &[(&str, &str)] = &[
    ("group", "1"),
    ("cloud_binding", "5"),
    ("cloud_tex_binding", "6"),
    ("cloud_samp_binding", "7"),
];
/// Shadow block in group 2 (world / skinned / shadowed forward shaders).
pub const VARS_SHADOW_2: &[(&str, &str)] = &[
    ("group", "2"),
    ("cloud_binding", "5"),
    ("cloud_tex_binding", "6"),
    ("cloud_samp_binding", "7"),
];

/// CLI / runtime options for the external shader files.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ShaderFileOptions {
    /// `--shader-dir <path>`: extra directory searched first.
    pub dir: Option<PathBuf>,
    /// `--shader-cache on|off` (default `on`): disk SPIR-V compilation cache
    /// (`<stem>-<hash>.spv/.json`). Also the default for the PSO cache.
    pub cache: bool,
    /// `--pipeline-cache on|off` (default: follows `cache`): disk Vulkan
    /// pipeline cache (`pipeline_cache.bin`). `None` means "same as
    /// `cache`", so `--shader-cache off` disables both engine caches unless
    /// the PSO cache is explicitly re-enabled. Kept separate for
    /// diagnostics and benchmarks.
    pub pipeline_cache: Option<bool>,
    /// `--shader-cache-clear`: wipe the cache directory before starting.
    pub cache_clear: bool,
    /// Legacy option. The resolver never writes shader sources.
    pub sync: bool,
    /// Legacy option, ignored even when sync is requested.
    pub force_sync: bool,
}

impl Default for ShaderFileOptions {
    fn default() -> Self {
        Self {
            dir: None,
            cache: true,
            pipeline_cache: None,
            cache_clear: false,
            sync: false,
            force_sync: false,
        }
    }
}

pub fn parse_on_off(flag: &str, value: &str) -> Result<bool, String> {
    match value.trim().to_ascii_lowercase().as_str() {
        "on" | "true" | "1" | "yes" => Ok(true),
        "off" | "false" | "0" | "no" => Ok(false),
        other => Err(format!("{flag} expects `on` or `off`, got `{other}`")),
    }
}

impl ShaderFileOptions {
    /// Effective PSO cache setting: explicit `--pipeline-cache` when given,
    /// otherwise it follows `--shader-cache`.
    pub fn pipeline_cache_enabled(&self) -> bool {
        self.pipeline_cache.unwrap_or(self.cache)
    }
}

/// Tools without a game root use the same installed assets as the client.
pub fn canonical_shader_dir() -> PathBuf {
    std::env::var_os("GWE_SHADER_DIR")
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("D:/Games/GlobalWarRust/gamedata/shaders/gwe"))
}

pub fn search_dirs(root: Option<&Path>, opts: &ShaderFileOptions) -> Vec<PathBuf> {
    let game = root.map(shader_game_dir).unwrap_or_else(canonical_shader_dir);
    let mut dirs = Vec::new();
    if let Some(dir) = &opts.dir {
        if *dir != game {
            dirs.push(dir.clone());
        }
    }
    dirs.push(game);
    dirs
}

/// Copies canonical `.wgsl` files that are missing from `game_dir`. With
/// `overwrite == false` existing files are never touched (the game root takes
/// precedence); with `overwrite == true` stale copies whose bytes differ from
/// the canonical file are replaced (identical files are left alone). Returns
/// the number of files copied/updated.
pub fn sync_shader_files(
    canonical: &Path,
    game_dir: &Path,
    overwrite: bool,
) -> std::io::Result<usize> {
    if !canonical.is_dir() {
        return Ok(0);
    }
    let mut names: Vec<PathBuf> = std::fs::read_dir(canonical)?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("wgsl"))
        .collect();
    names.sort();
    if names.is_empty() {
        return Ok(0);
    }
    std::fs::create_dir_all(game_dir)?;
    let mut copied = 0;
    for src in names {
        let dest = game_dir.join(src.file_name().unwrap_or_default());
        if !dest.exists() {
            std::fs::copy(&src, &dest)?;
            copied += 1;
        } else if overwrite {
            let canonical_bytes = std::fs::read(&src)?;
            let existing_bytes = std::fs::read(&dest)?;
            if canonical_bytes != existing_bytes {
                std::fs::write(&dest, &canonical_bytes)?;
                copied += 1;
            }
        }
    }
    Ok(copied)
}

/// Shader file resolver (search directories + cache location).
#[derive(Debug)]
pub struct ShaderResolver {
    dirs: Vec<PathBuf>,
    explicit_dir: Option<PathBuf>,
    cache_dir: Option<PathBuf>,
    cache_enabled: bool,
    /// Effective PSO cache setting (`pipeline_cache.bin`); requires a known
    /// cache directory.
    pipeline_cache_enabled: bool,
}

impl ShaderResolver {
    /// Builds a resolver for `root` (game data root) and `opts`. Performs `--shader-cache-clear` when configured.
    pub fn new(root: Option<&Path>, opts: &ShaderFileOptions) -> Result<Self, String> {
        let dirs = search_dirs(root, opts);
        let cache_dir = root.map(|r| r.join(CACHE_SUBDIR));
        if opts.cache_clear {
            if let Some(dir) = &cache_dir {
                if dir.exists() {
                    std::fs::remove_dir_all(dir).map_err(|e| {
                        format!("cannot clear shader cache {}: {e}", dir.display())
                    })?;
                    log::info!("shaders: cache cleared ({})", dir.display());
                }
            }
        }
        let spirv_enabled = opts.cache && cache_dir.is_some();
        let pipeline_enabled = opts.pipeline_cache_enabled() && cache_dir.is_some();
        log::info!(
            "shaders: disk SPIR-V cache {}, pipeline cache {} ({}), dir {}",
            if spirv_enabled { "on" } else { "off" },
            if pipeline_enabled { "on" } else { "off" },
            match opts.pipeline_cache {
                None => "follows --shader-cache",
                Some(_) => "explicit --pipeline-cache",
            },
            cache_dir
                .as_ref()
                .map(|d| d.display().to_string())
                .unwrap_or_else(|| "no game root".to_string())
        );
        Ok(Self {
            dirs,
            explicit_dir: opts.dir.clone(),
            cache_dir,
            cache_enabled: opts.cache,
            pipeline_cache_enabled: pipeline_enabled,
        })
    }

    /// Cache directory when the game root is known.
    pub fn cache_dir(&self) -> Option<&Path> {
        self.cache_dir.as_deref()
    }

    pub fn cache_enabled(&self) -> bool {
        self.cache_enabled
    }

    /// `true` when the disk PSO cache (`pipeline_cache.bin`) is enabled and a
    /// cache directory is known.
    pub fn pipeline_cache_enabled(&self) -> bool {
        self.pipeline_cache_enabled
    }

    /// Path of `pipeline_cache.bin`, or `None` when the PSO cache is
    /// disabled or no cache directory is configured (no read, no write).
    pub fn pipeline_cache_path(&self) -> Option<PathBuf> {
        if !self.pipeline_cache_enabled {
            return None;
        }
        self.cache_dir.as_ref().map(|d| d.join("pipeline_cache.bin"))
    }

    /// Finds a shader file by name in the search directories.
    pub fn find(&self, name: &str) -> Option<PathBuf> {
        self.dirs
            .iter()
            .map(|d| d.join(name))
            .find(|p| p.is_file())
    }

    /// Loads and preprocesses `file` (`hdr` selects the `#if hdr` branch).
    pub fn load(&self, file: &str, hdr: bool, vars: &[(&str, &str)]) -> Result<String, String> {
        let path = self.find(file).ok_or_else(|| {
            let searched = self
                .dirs
                .iter()
                .map(|d| d.display().to_string())
                .collect::<Vec<_>>()
                .join(", ");
            format!("shader file `{file}` not found (searched: {searched})")
        })?;
        let mut pp = Preprocessor {
            dirs: &self.dirs,
            hdr,
            vars,
            stack: Vec::new(),
            out: String::new(),
            visits: 0,
            source_bytes: 0,
        };
        pp.process_file(&path, file, 0)?;
        // A loose shader from an older install may omit a current renderer
        // input. Use a matching shipped file without modifying the install.
        let (contract, required) = match file {
            "skinned_batch.wgsl"
            | "shadow_skinned_batch.wgsl"
            | "shadow_alpha_skinned_batch.wgsl"
            | "skinned_batch_gbuffer.wgsl" => ("visible_instances", true),
            "world_gbuffer.wgsl" if vars.contains(&("material_pbr", "1")) => ("let metal_class =", true),
            "lighting.wgsl" if vars.contains(&("material_pbr", "1")) => ("fn material_brdf(", true),
            "world.wgsl" | "world_gbuffer.wgsl" => ("rain_exposure(", false),
            "rain.wgsl" => ("rain_roof_height(in.world_pos)", false),
            "lighting.wgsl" if vars.contains(&("gtao", "1")) => ("fn gtao(", true),
            "lighting.wgsl" if vars.contains(&("local_bounce", "1")) => ("fn fs_bounce(", false),
            "lighting.wgsl" => ("fn sun_contact(", false),
            "water_high.wgsl" | "water_depth_copy.wgsl" if vars.contains(&("water_ssr", "1")) => {
                ("var opaque_hdr:", true)
            }
            "quad.wgsl" if vars.contains(&("optic", "1")) => ("fn fs_optic(", true),
            "bullet_fx.wgsl" => ("fn fs_dust(", false),
            _ => return Ok(pp.out),
        };
        let explicit = self.explicit_dir.as_deref() == path.parent();
        if !pp.out.contains(contract) && (required || (!explicit && pp.out.contains("fn fs_main("))) {
            let original = std::mem::take(&mut pp.out);
            for dir in &self.dirs {
                let candidate = dir.join(file);
                if candidate == path || !candidate.is_file() {
                    continue;
                }
                pp.out.clear();
                pp.process_file(&candidate, file, 0)?;
                if pp.out.contains(contract) {
                    log::warn!("stale shader {}, using {}", path.display(), candidate.display());
                    return Ok(pp.out);
                }
            }
            if required {
                return Err(format!(
                    "outdated {file}: install the matching GWE shaders or use --shader-dir"
                ));
            }
            return Ok(original);
        }
        Ok(pp.out)
    }
}

struct CondFrame {
    parent_active: bool,
    active: bool,
    else_seen: bool,
    line: usize,
}

struct Preprocessor<'a> {
    dirs: &'a [PathBuf],
    hdr: bool,
    vars: &'a [(&'a str, &'a str)],
    /// Canonical paths of the files currently being expanded (cycle check).
    stack: Vec<PathBuf>,
    out: String,
    /// Source files read so far in this resolution session.
    visits: usize,
    /// Source bytes read so far in this resolution session.
    source_bytes: u64,
}

impl Preprocessor<'_> {
    /// File names of the active include stack, optionally ending with `tail`.
    fn chain(&self, tail: Option<&str>) -> String {
        let mut chain: Vec<String> = self
            .stack
            .iter()
            .map(|p| {
                p.file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| p.display().to_string())
            })
            .collect();
        if let Some(tail) = tail {
            chain.push(tail.to_string());
        }
        chain.join(" -> ")
    }

    fn process_file(&mut self, path: &Path, display: &str, depth: usize) -> Result<(), String> {
        if depth > MAX_INCLUDE_DEPTH {
            return Err(format!(
                "{display}: include nesting exceeds the limit of {MAX_INCLUDE_DEPTH} (chain: {})",
                self.chain(Some(display))
            ));
        }
        let canonical = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        if self.stack.iter().any(|p| p == &canonical) {
            return Err(format!(
                "{display}: include cycle: {}",
                self.chain(Some(display))
            ));
        }
        self.visits += 1;
        if self.visits > MAX_INCLUDE_VISITS {
            return Err(format!(
                "{display}: include expansion exceeded the limit of {MAX_INCLUDE_VISITS} file \
                 reads (chain: {})",
                self.chain(Some(display))
            ));
        }
        // Check the declared size before reading so an oversized include is
        // refused without being loaded into memory.
        let declared = std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
        if self.source_bytes.saturating_add(declared) > MAX_SOURCE_BYTES {
            return Err(format!(
                "{display}: include expansion exceeded the limit of {MAX_SOURCE_BYTES} source \
                 bytes ({} already read, {declared} for this file; chain: {})",
                self.source_bytes,
                self.chain(Some(display))
            ));
        }
        let text = std::fs::read_to_string(path)
            .map_err(|e| format!("{display}: cannot read {}: {e}", path.display()))?;
        // Re-check after reading in case the file grew between stat and read.
        if self.source_bytes.saturating_add(text.len() as u64) > MAX_SOURCE_BYTES {
            return Err(format!(
                "{display}: include expansion exceeded the limit of {MAX_SOURCE_BYTES} source \
                 bytes ({} already read, {} for this file; chain: {})",
                self.source_bytes,
                text.len(),
                self.chain(Some(display))
            ));
        }
        self.source_bytes += text.len() as u64;
        self.stack.push(canonical);
        let result = self.process_text(&text, path, display);
        self.stack.pop();
        result
    }

    fn process_text(&mut self, text: &str, path: &Path, display: &str) -> Result<(), String> {
        let mut conds: Vec<CondFrame> = Vec::new();
        for (idx, raw_line) in text.split('\n').enumerate() {
            let line_no = idx + 1;
            let line = raw_line.trim_end_matches('\r');
            // V3 adds water bindings. Shared shaders must still load as
            // plain WGSL comments on builds predating these resources.
            let line = line.trim_start().strip_prefix("// @gwe-v3 ").unwrap_or(line);
            // V4 extends the ice uniform with snow and bounded fracture data.
            let line = line.trim_start().strip_prefix("// @gwe-v4 ").unwrap_or(line);
            // Canopy wind needs a vertex uniform added after the seasonal bindings.
            let line = line.trim_start().strip_prefix("// @gwe-tree-wind ").unwrap_or(line);
            let line = line.trim_start().strip_prefix("// @gwe-v55-leaves ").unwrap_or(line);
            let active = conds.last().map(|f| f.active).unwrap_or(true);
            let trimmed = line.trim_start();
            // Optional layout extensions are plain comments to older engines
            // sharing the same gamedata directory. Resolve as normal includes
            // here, including dependency tracking and the same path checks.
            let trimmed = trimmed.strip_prefix("// @gwe-v2 ")
                .filter(|s| s.starts_with("#include ")).unwrap_or(trimmed);
            if let Some(directive) = trimmed.strip_prefix('#') {
                let mut parts = directive.trim().splitn(2, char::is_whitespace);
                let word = parts.next().unwrap_or("").trim();
                let rest = parts.next().unwrap_or("").trim();
                match word {
                    "include" => {
                        if !active {
                            continue;
                        }
                        let name = rest
                            .strip_prefix('"')
                            .and_then(|r| r.strip_suffix('"'))
                            .ok_or_else(|| {
                                format!(
                                    "{display}:{line_no}: expected `#include \"<file>.wgsl\"`"
                                )
                            })?;
                        let include_path = self
                            .resolve_include(path, name)
                            .ok_or_else(|| {
                                format!("{display}:{line_no}: include file `{name}` not found")
                            })?;
                        self.process_file(&include_path, name, self.stack.len())?;
                    }
                    "if" => {
                        let cond = match rest {
                            "hdr" => self.hdr,
                            "!hdr" => !self.hdr,
                            "optic" => self.vars.contains(&("optic", "1")),
                            "gtao" | "material_pbr" | "rt_gi_extra" | "rt_disk"
                            | "rt_motion_vectors" | "rt_rough" | "rt_temporal_reactive"
                            | "rt_geometry_debug" | "rt_shadow_filter" | "rt_hybrid"
                            | "rt_gi_surface" | "rt_reflection_temporal" => self.vars.contains(&(rest, "1")),
                            "!rt_skip_volume" => !self.vars.contains(&("rt_skip_volume", "1")),
                            "reduced_gi" => self.vars.contains(&("reduced_gi", "1")),
                            "ray_temporal" => self.vars.contains(&("ray_temporal", "1")),
                            "ray_query" => self.vars.contains(&("ray_query", "1")),
                            "local_bounce" => self.vars.contains(&("local_bounce", "1")),
                            "water_ssr" => self.vars.contains(&("water_ssr", "1")),
                            "water_rt_debug" => self.vars.contains(&("water_rt_debug", "1")),
                            other => {
                                return Err(format!(
                                    "{display}:{line_no}: unknown `#if {other}` condition (expected `hdr`, `!hdr`, `optic`, `gtao`, `ray_query`, `ray_temporal`, `reduced_gi`, `rt_geometry_debug`, `rt_gi_extra`, `rt_gi_surface`, `rt_disk`, `rt_motion_vectors`, `rt_rough`, `!rt_skip_volume`, `local_bounce`, `water_ssr`, `water_rt_debug`, `rt_temporal_reactive`, `rt_reflection_temporal`, `rt_shadow_filter`, `rt_hybrid`, `material_pbr`)"
                                ))
                            }
                        };
                        let parent_active = active;
                        conds.push(CondFrame {
                            parent_active,
                            active: parent_active && cond,
                            else_seen: false,
                            line: line_no,
                        });
                    }
                    "else" => {
                        let frame = conds.last_mut().ok_or_else(|| {
                            format!("{display}:{line_no}: `#else` without a matching `#if`")
                        })?;
                        if frame.else_seen {
                            return Err(format!(
                                "{display}:{line_no}: duplicate `#else`"
                            ));
                        }
                        if !rest.is_empty() {
                            return Err(format!(
                                "{display}:{line_no}: `#else` does not take an argument"
                            ));
                        }
                        frame.else_seen = true;
                        frame.active = frame.parent_active && !frame.active;
                    }
                    "endif" => {
                        if conds.pop().is_none() {
                            return Err(format!(
                                "{display}:{line_no}: `#endif` without a matching `#if`"
                            ));
                        }
                    }
                    "" => {
                        return Err(format!("{display}:{line_no}: empty shader directive"));
                    }
                    other => {
                        return Err(format!(
                            "{display}:{line_no}: unknown shader directive `#{other}`"
                        ));
                    }
                }
                continue;
            }
            if !active {
                continue;
            }
            let substituted = self.substitute(line, display, line_no)?;
            if self
                .out
                .len()
                .saturating_add(substituted.len())
                .saturating_add(1)
                > MAX_EXPANDED_BYTES
            {
                return Err(format!(
                    "{display}:{line_no}: expanded shader exceeded the limit of \
                     {MAX_EXPANDED_BYTES} bytes (chain: {})",
                    self.chain(None)
                ));
            }
            self.out.push_str(&substituted);
            self.out.push('\n');
        }
        if let Some(frame) = conds.last() {
            return Err(format!(
                "{display}: unterminated `#if` from line {} (missing `#endif`)",
                frame.line
            ));
        }
        Ok(())
    }

    fn substitute(&self, line: &str, display: &str, line_no: usize) -> Result<String, String> {
        let mut out = line.to_string();
        for (name, value) in self.vars {
            if out.contains("{{") {
                out = out.replace(&format!("{{{{{name}}}}}"), value);
            }
        }
        if let Some(start) = out.find("{{") {
            let tail = &out[start..];
            let token = tail
                .find("}}")
                .map(|end| &tail[..end + 2])
                .unwrap_or(tail);
            return Err(format!(
                "{display}:{line_no}: unresolved template variable `{token}`"
            ));
        }
        Ok(out)
    }

    /// Resolves an `#include "<name>"`. Search order is unchanged: first the
    /// directory of the including file (a private include next to its parent
    /// overrides the global one), then the resolver search directories in
    /// priority order (`--shader-dir`, game shader directory).
    fn resolve_include(&self, from: &Path, name: &str) -> Option<PathBuf> {
        if let Some(parent) = from.parent() {
            let candidate = parent.join(name);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
        self.dirs
            .iter()
            .map(|d| d.join(name))
            .find(|p| p.is_file())
    }
}

static GLOBAL: RwLock<Option<Arc<ShaderResolver>>> = RwLock::new(None);

/// Installs the process-wide resolver. Called once at startup (after CLI
/// parsing, before the `Renderer` is created). Also resets the cache stats.
pub fn init_shader_files(root: Option<&Path>, opts: &ShaderFileOptions) -> Result<(), String> {
    let resolver = Arc::new(ShaderResolver::new(root, opts)?);
    shader_cache::reset_stats();
    *GLOBAL
        .write()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(resolver);
    Ok(())
}

/// Returns the active resolver; lazily installs the default one (installed
/// shaders, no game root, cache off) when [`init_shader_files`] was not called.
pub fn active_resolver() -> Arc<ShaderResolver> {
    if let Some(r) = GLOBAL
        .read()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .as_ref()
    {
        return r.clone();
    }
    let mut slot = GLOBAL
        .write()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(r) = slot.as_ref() {
        return r.clone();
    }
    let resolver = Arc::new(
        ShaderResolver::new(None, &ShaderFileOptions::default())
            .expect("default shader resolver cannot fail"),
    );
    *slot = Some(resolver.clone());
    resolver
}

/// Loads a shader through the process-wide resolver, panicking with the file
/// name and the preprocessor error when it cannot be loaded.
pub fn load_shader(file: &str, hdr: bool, vars: &[(&str, &str)]) -> String {
    try_load_shader(file, hdr, vars).unwrap_or_else(|e| panic!("{e}"))
}

/// Fallible variant of [`load_shader`] (preprocessor errors with `file:line`).
pub fn try_load_shader(file: &str, hdr: bool, vars: &[(&str, &str)]) -> Result<String, String> {
    active_resolver().load(file, hdr, vars)
}

/// Path of the persisted Vulkan pipeline cache blob, when the PSO cache is
/// enabled and a cache directory is configured
/// (`<root>/appdata/shaders_cache/gwe/pipeline_cache.bin`). `None` means the
/// PSO cache is off: neither read nor write it.
pub fn pipeline_cache_path() -> Option<PathBuf> {
    active_resolver().pipeline_cache_path()
}

/// `true` when the disk PSO cache (`pipeline_cache.bin`) is enabled.
pub fn pipeline_cache_enabled() -> bool {
    active_resolver().pipeline_cache_enabled()
}

/// Entry points (name, stage, compute workgroup size) of a parsed WGSL
/// module, taken from naga's representation rather than from source text.
pub fn entry_points_from_module(module: &naga::Module) -> Result<Vec<ShaderEntryPoint>, String> {
    shader_cache::entry_points_from_module(module)
}

/// Parses `src` with naga and returns its entry points. Errors (with the
/// shader file name) when the source cannot be parsed or declares no entry
/// points.
pub fn parse_entry_points(file: &str, src: &str) -> Result<Vec<ShaderEntryPoint>, String> {
    shader_cache::parse_wgsl_entry_points(file, src)
}

/// Loads + preprocesses `file` and returns the RHI shader source to pass to
/// `Device::create_shader`: precompiled SPIR-V when the cache is enabled
/// (and compilation succeeded), plain WGSL otherwise. Entry points and their
/// compute workgroup sizes come from the parsed module; the SPIR-V variant
/// also carries the WGSL text for a one-shot backend retry. Failures report
/// the stage, shader file name, backend and adapter.
pub fn shader_source(
    device: &dyn Device,
    file: &str,
    hdr: bool,
    vars: &[(&str, &str)],
) -> Result<ShaderSource, RhiError> {
    let resolver = active_resolver();
    let info = device.adapter_info();
    let src = resolver
        .load(file, hdr, vars)
        .map_err(|e| RhiError::shader(ShaderErrorStage::Parse, file, &info, e))?;
    if resolver.cache_enabled() {
        if let Some(cache_dir) = resolver.cache_dir() {
            // Our Vulkan SPIR-V contains PointSize, which wgpu's HLSL
            // writer rejects on DX12. Feed the original WGSL to that adapter.
            if info.backend.eq_ignore_ascii_case("dx12") {
                return Ok(ShaderSource::Wgsl(src));
            }
            let adapter = shader_cache::adapter_key(&info);
            match shader_cache::load_or_compile_spirv_with_entry_points(
                cache_dir, file, hdr, vars, &src, &adapter,
            ) {
                Ok((words, entry_points, hit)) => {
                    shader_cache::record_lookup(hit, (words.len() * 4) as u64);
                    log::debug!(
                        "shaders: {file} ({}) {} ({} entry point(s): {})",
                        if hdr { "hdr" } else { "legacy" },
                        if hit { "cache hit" } else { "compiled" },
                        entry_points.len(),
                        entry_points
                            .iter()
                            .map(|ep| ep.name.as_str())
                            .collect::<Vec<_>>()
                            .join(", ")
                    );
                    return Ok(ShaderSource::SpirV {
                        words,
                        entry_points,
                        fallback_wgsl: Some(src),
                    });
                }
                Err(e) => {
                    // Unparseable WGSL is a parse-stage failure with no
                    // useful fallback: report it here with stage/file/GPU.
                    if let Err(parse_err) = parse_entry_points(file, &src) {
                        return Err(RhiError::shader(
                            ShaderErrorStage::Parse,
                            file,
                            &info,
                            parse_err,
                        ));
                    }
                    log::warn!(
                        "shaders: SPIR-V cache path failed for {file} on backend {} (adapter `{}`): {e}; using WGSL input",
                        info.backend,
                        info.name
                    );
                }
            }
        }
    }
    Ok(ShaderSource::Wgsl(src))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gi_reconstruction_rejects_empty_and_distant_samples() {
        let resolver = ShaderResolver::new(None, &ShaderFileOptions::default()).unwrap();
        let src = resolver.load("ray_gather.wgsl", false, &[]).unwrap();
        assert!(src.contains("s.w > 0.0 && abs(s.w - depth)"));
        assert!(src.contains("min(0.075,"));
        assert!(src.contains("falloff * falloff"));
        assert_eq!(src.matches("result / max(total, support)").count(), 2);
        assert!(src.contains("fract(maps.sampling.z) >= 0.25"));
    }

    #[test]
    fn both_water_paths_resolve_the_optional_ice_extension() {
        let resolver = ShaderResolver::new(None, &ShaderFileOptions::default()).unwrap();
        for file in ["water_high.wgsl", "water_xray.wgsl"] {
            let src = resolver.load(file, true, &[]).unwrap();
            assert!(src.contains("fn ice_layer("));
            assert!(src.contains("let sheet = ice_layer("));
            assert!(!src.contains("// @gwe-v3"));
            assert!(!src.contains("// @gwe-v4"));
            assert!(src.contains("marks: array<vec4<f32>, 16>"));
        }
    }

    #[test]
    fn crowd_shader_ignores_stale_working_copy_without_overwriting_it() {
        let dir = std::env::temp_dir().join(format!(
            "gwe-crowd-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir(&dir).unwrap();
        let name = "shadow_skinned_batch.wgsl";
        let stale = dir.join(name);
        std::fs::write(&stale, "// old direct indexing").unwrap();
        let opts = ShaderFileOptions {
            dir: Some(dir.clone()),
            cache: false,
            ..Default::default()
        };
        let mut resolver = ShaderResolver::new(None, &opts).unwrap();
        assert_eq!(resolver.find(name), Some(stale.clone()));
        let resolved = resolver.load(name, false, &[]).unwrap();
        assert!(resolved.contains("visible_instances[instance_index]"));
        resolver.dirs = vec![dir.clone()];
        assert!(resolver.load(name, false, &[]).is_err());
        assert_eq!(std::fs::read_to_string(&stale).unwrap(), "// old direct indexing");
        std::fs::remove_file(stale).unwrap();
        std::fs::remove_dir(dir).unwrap();
    }

    #[test]
    fn shader_options_defaults_enable_caches_and_keep_sync_off() {
        let opts = ShaderFileOptions::default();
        assert!(opts.cache);
        assert_eq!(opts.pipeline_cache, None);
        assert!(opts.pipeline_cache_enabled());
        assert!(
            !opts.sync,
            "sync must be opt-in: default runs never write into the game data tree"
        );
        assert!(!opts.force_sync);
    }

    #[test]
    fn pipeline_cache_follows_or_overrides_the_shader_cache() {
        let off = ShaderFileOptions {
            cache: false,
            ..Default::default()
        };
        assert!(!off.pipeline_cache_enabled());
        let pso_on = ShaderFileOptions {
            cache: false,
            pipeline_cache: Some(true),
            ..Default::default()
        };
        assert!(!pso_on.cache);
        assert!(pso_on.pipeline_cache_enabled());
        let pso_off = ShaderFileOptions {
            pipeline_cache: Some(false),
            ..Default::default()
        };
        assert!(pso_off.cache);
        assert!(!pso_off.pipeline_cache_enabled());
    }

    #[test]
    fn parse_on_off_accepts_switches_and_reports_bad_values() {
        for value in ["on", "ON", "true", "1", "yes"] {
            assert!(parse_on_off("--shader-cache", value).unwrap(), "{value}");
        }
        for value in ["off", "OFF", "false", "0", "no"] {
            assert!(!parse_on_off("--shader-cache", value).unwrap(), "{value}");
        }
        let err = parse_on_off("--shader-cache", "maybe").unwrap_err();
        assert!(err.contains("--shader-cache"), "{err}");
        let err = parse_on_off("--pipeline-cache", "maybe").unwrap_err();
        assert!(err.contains("--pipeline-cache"), "{err}");
    }

    #[test]
    fn resolver_pipeline_cache_path_follows_the_options() {
        let root = std::env::temp_dir().join(format!(
            "gwe-shader-files-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let no_sync = |cache: bool, pipeline_cache: Option<bool>| ShaderFileOptions {
            dir: None,
            cache,
            pipeline_cache,
            cache_clear: false,
            sync: false,
            force_sync: false,
        };
        // `--shader-cache off`: no SPIR-V cache and no PSO cache path.
        let r = ShaderResolver::new(Some(&root), &no_sync(false, None)).unwrap();
        assert!(!r.cache_enabled());
        assert!(!r.pipeline_cache_enabled());
        assert_eq!(r.pipeline_cache_path(), None);
        // Explicit `--pipeline-cache on` keeps only the PSO cache.
        let r = ShaderResolver::new(Some(&root), &no_sync(false, Some(true))).unwrap();
        assert!(!r.cache_enabled());
        assert!(r.pipeline_cache_enabled());
        assert_eq!(
            r.pipeline_cache_path(),
            Some(root.join(CACHE_SUBDIR).join("pipeline_cache.bin"))
        );
        // Explicit `--pipeline-cache off` keeps only the SPIR-V cache.
        let r = ShaderResolver::new(Some(&root), &no_sync(true, Some(false))).unwrap();
        assert!(r.cache_enabled());
        assert!(!r.pipeline_cache_enabled());
        assert_eq!(r.pipeline_cache_path(), None);
        // Default: both on.
        let r = ShaderResolver::new(Some(&root), &no_sync(true, None)).unwrap();
        assert!(r.cache_enabled());
        assert!(r.pipeline_cache_enabled());
        assert!(r.pipeline_cache_path().is_some());
        // No game root: nothing can be persisted.
        let r = ShaderResolver::new(None, &no_sync(true, None)).unwrap();
        assert!(!r.pipeline_cache_enabled());
        assert_eq!(r.pipeline_cache_path(), None);
        let _ = std::fs::remove_dir_all(&root);
    }
}
