//! Target environment validation of addon packages (plan 82 §3 A2).
//!
//! The dependency graph does not know the environment it prepares for. This
//! module checks a parsed manifest and the package folder against an explicit
//! [`Target`] (engine and Addon API versions, side, OS, architecture, trust)
//! and produces structured [`Diagnostic`]s. Checks stay separate from
//! [`crate::package::validate_package`]: cross-platform distribution analysis
//! (no target) validates the package layout but never claims readiness for
//! the current machine.

use std::path::Path;

use crate::diagnostic::{codes, Diagnostic};
use crate::manifest::{ContentLayer, Manifest, Side};
use crate::patches::load_addon_patches;
use crate::profile::Trust;
use crate::version::Version;

/// Operating system of a target environment (`native/<os>/<arch>/`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Os {
    /// Windows (`.dll`).
    Windows,
    /// Linux (`.so`).
    Linux,
    /// macOS (`.dylib`).
    MacOs,
}

impl Os {
    /// All supported operating systems in canonical order.
    pub const ALL: &'static [Os] = &[Os::Windows, Os::Linux, Os::MacOs];

    /// Parse `windows|win`, `linux`, `macos|mac|darwin`.
    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "windows" | "win" => Os::Windows,
            "linux" => Os::Linux,
            "macos" | "mac" | "darwin" => Os::MacOs,
            _ => return None,
        })
    }

    /// Canonical directory name (`windows`, `linux`, `macos`).
    pub fn name(&self) -> &'static str {
        match self {
            Os::Windows => "windows",
            Os::Linux => "linux",
            Os::MacOs => "macos",
        }
    }

    /// Shared library extension without the dot.
    pub fn library_extension(&self) -> &'static str {
        match self {
            Os::Windows => "dll",
            Os::Linux => "so",
            Os::MacOs => "dylib",
        }
    }

    /// Operating system this process is running on.
    pub fn host() -> Self {
        if cfg!(target_os = "windows") {
            Os::Windows
        } else if cfg!(target_os = "macos") {
            Os::MacOs
        } else {
            Os::Linux
        }
    }
}

/// CPU architecture of a target environment (`native/<os>/<arch>/`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Arch {
    /// x86-64 (`x64`).
    X64,
    /// ARM64 (`arm64`).
    Arm64,
    /// 32-bit x86 (`x86`).
    X86,
}

impl Arch {
    /// All supported architectures in canonical order.
    pub const ALL: &'static [Arch] = &[Arch::X64, Arch::Arm64, Arch::X86];

    /// Parse `x64|x86_64|amd64`, `arm64|aarch64`, `x86|i686|i386`.
    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "x64" | "x86_64" | "amd64" => Arch::X64,
            "arm64" | "aarch64" => Arch::Arm64,
            "x86" | "i686" | "i386" => Arch::X86,
            _ => return None,
        })
    }

    /// Canonical directory name (`x64`, `arm64`, `x86`).
    pub fn name(&self) -> &'static str {
        match self {
            Arch::X64 => "x64",
            Arch::Arm64 => "arm64",
            Arch::X86 => "x86",
        }
    }

    /// Architecture this process is running on.
    pub fn host() -> Self {
        if cfg!(target_arch = "aarch64") {
            Arch::Arm64
        } else if cfg!(target_arch = "x86") {
            Arch::X86
        } else {
            Arch::X64
        }
    }
}

/// Explicit target environment used for target validation (plan 82 §3 A2).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Target {
    /// Engine version the addon must accept via `[addon] engine`.
    pub engine: Version,
    /// Addon API version the host provides (`api_min` must not exceed it).
    pub api: Version,
    /// Side being prepared (`client` or host `server`).
    pub side: Side,
    /// Target operating system for `native/<os>/<arch>/` libraries.
    pub os: Os,
    /// Target architecture for `native/<os>/<arch>/` libraries.
    pub arch: Arch,
    /// Trust profile assigned to the addon by the profile/installer.
    pub trust: Trust,
}

impl Target {
    /// Build a target from explicit parts.
    pub fn new(
        engine: Version,
        api: Version,
        side: Side,
        os: Os,
        arch: Arch,
        trust: Trust,
    ) -> Self {
        Self {
            engine,
            api,
            side,
            os,
            arch,
            trust,
        }
    }

    /// Build a target for the current host OS/architecture.
    pub fn host(engine: Version, api: Version, side: Side, trust: Trust) -> Self {
        Self::new(engine, api, side, Os::host(), Arch::host(), trust)
    }
}

/// Result of checking one package against a target (or statically).
#[derive(Clone, Debug, Default)]
pub struct AddonCheck {
    /// All target/package diagnostics.
    pub diagnostics: Vec<Diagnostic>,
    /// Relative path of the selected native library (`native/<os>/<arch>/<name>.<ext>`).
    pub plugin_library: Option<String>,
    /// True when a declared plugin is unavailable (missing library or trust policy).
    pub plugin_disabled: bool,
    /// Effective Lua entry module for the checked side (`lua.entry` or matching context).
    pub lua_entry: Option<String>,
}

impl AddonCheck {
    /// True when no error diagnostic was reported.
    pub fn is_ok(&self) -> bool {
        !self.diagnostics.iter().any(Diagnostic::is_error)
    }

    /// First error diagnostic, if any.
    pub fn first_error(&self) -> Option<&Diagnostic> {
        self.diagnostics.iter().find(|d| d.is_error())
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

/// Relative path of a native library for a specific OS/architecture.
pub fn plugin_library_path(os: Os, arch: Arch, name: &str) -> String {
    format!(
        "native/{}/{}/{}.{}",
        os.name(),
        arch.name(),
        name,
        os.library_extension()
    )
}

/// Native library variants present in the package, in canonical OS/arch order.
pub fn native_variants(dir: &Path, name: &str) -> Vec<(Os, Arch, String)> {
    let mut out = Vec::new();
    for &os in Os::ALL {
        for &arch in Arch::ALL {
            let rel = plugin_library_path(os, arch, name);
            if dir.join(&rel).is_file() {
                out.push((os, arch, rel));
            }
        }
    }
    out
}

/// Content layer diagnostics (missing declared layers are warnings).
pub(crate) fn content_layer_diagnostics(dir: &Path, manifest: &Manifest) -> Vec<Diagnostic> {
    let mut out = Vec::new();
    let layers: Vec<ContentLayer> = if manifest.content.is_empty() {
        vec![ContentLayer::default()]
    } else {
        manifest.content.clone()
    };
    for (i, layer) in layers.iter().enumerate() {
        if !dir.join(&layer.path).is_dir() {
            out.push(Diagnostic::warning(
                codes::CONTENT_MISSING,
                if manifest.content.is_empty() {
                    "content".to_string()
                } else {
                    format!("content[{i}].path")
                },
                format!("content layer '{}' does not exist", layer.path),
            ));
        }
    }
    out
}

/// Lua entry/module/context checks. Returns diagnostics and the effective entry
/// for `side` (`lua.entry`, overridden by a matching `[[lua.context]]`).
pub(crate) fn lua_diagnostics(
    dir: &Path,
    manifest: &Manifest,
    side: Option<Side>,
) -> (Vec<Diagnostic>, Option<String>) {
    let mut out = Vec::new();
    let mut effective = None;
    let Some(lua) = &manifest.lua else {
        return (out, effective);
    };
    let scripts = dir.join("scripts");
    if let Some(entry) = &lua.entry {
        if !scripts.join(format!("{entry}.lua")).is_file() {
            out.push(Diagnostic::error(
                codes::LUA_ENTRY_MISSING,
                "lua.entry",
                format!("Lua entry module 'scripts/{entry}.lua' does not exist"),
            ));
        }
        effective = Some(entry.clone());
    }
    for (i, module) in lua.modules.iter().enumerate() {
        if !scripts.join(format!("{module}.lua")).is_file() {
            out.push(Diagnostic::error(
                codes::LUA_MODULE_MISSING,
                format!("lua.modules[{i}]"),
                format!("Lua module 'scripts/{module}.lua' does not exist"),
            ));
        }
    }
    let mut side_entry = None;
    for (i, context) in lua.contexts.iter().enumerate() {
        if !scripts.join(format!("{}.lua", context.entry)).is_file() {
            out.push(Diagnostic::error(
                codes::LUA_ENTRY_MISSING,
                format!("lua.context[{i}].entry"),
                format!(
                    "Lua context entry module 'scripts/{}.lua' does not exist",
                    context.entry
                ),
            ));
        }
        if side == Some(context.side) && side_entry.is_none() {
            side_entry = Some(context.entry.clone());
        }
    }
    if let Some(entry) = side_entry {
        effective = Some(entry);
    }
    (out, effective)
}

/// Native plugin checks. Returns diagnostics, the selected relative library
/// path and whether the plugin capability is disabled.
pub(crate) fn plugin_diagnostics(
    dir: &Path,
    manifest: &Manifest,
    target: Option<&Target>,
) -> (Vec<Diagnostic>, Option<String>, bool) {
    let mut out = Vec::new();
    let Some(plugin) = &manifest.plugin else {
        return (out, None, false);
    };
    if let Some(target) = target {
        if matches!(target.trust, Trust::Index | Trust::Untrusted) {
            let message = format!(
                "native plugin '{}' is not allowed for trust '{}'; capability disabled",
                plugin.name,
                target.trust.name()
            );
            if plugin.required {
                out.push(Diagnostic::error(
                    codes::PLUGIN_TRUST_DENIED,
                    "plugin.name",
                    format!("required {message}"),
                ));
            } else {
                out.push(Diagnostic::warning(
                    codes::PLUGIN_TRUST_DISABLED,
                    "plugin.name",
                    format!("optional {message}"),
                ));
            }
            return (out, None, true);
        }
        let rel = plugin_library_path(target.os, target.arch, &plugin.name);
        if dir.join(&rel).is_file() {
            return (out, Some(rel), false);
        }
        let message = if plugin.required {
            format!(
                "required plugin library '{}' is missing at '{}' for target {}/{}",
                plugin.name,
                rel,
                target.os.name(),
                target.arch.name()
            )
        } else {
            format!(
                "optional plugin library '{}' is missing at '{}' for target {}/{}; plugin capability disabled",
                plugin.name,
                rel,
                target.os.name(),
                target.arch.name()
            )
        };
        if plugin.required {
            out.push(Diagnostic::error(
                codes::PLUGIN_LIBRARY_MISSING,
                "plugin.name",
                message,
            ));
        } else {
            out.push(Diagnostic::warning(
                codes::PLUGIN_LIBRARY_OPTIONAL,
                "plugin.name",
                message,
            ));
        }
        return (out, None, true);
    }
    let variants = native_variants(dir, &plugin.name);
    if let Some((_, _, rel)) = variants.first() {
        return (out, Some(rel.clone()), false);
    }
    let message = if plugin.required {
        format!(
            "required plugin library '{}' is missing under `native/<os>/<arch>/`",
            plugin.name
        )
    } else {
        format!(
            "optional plugin library '{}' is missing under `native/<os>/<arch>/`; plugin capability disabled",
            plugin.name
        )
    };
    if plugin.required {
        out.push(Diagnostic::error(
            codes::PLUGIN_LIBRARY_MISSING,
            "plugin.name",
            message,
        ));
    } else {
        out.push(Diagnostic::warning(
            codes::PLUGIN_LIBRARY_OPTIONAL,
            "plugin.name",
            message,
        ));
    }
    (out, None, true)
}

/// Patch file diagnostics of a package (`patches/*.patch.toml`).
pub(crate) fn patch_diagnostics(dir: &Path) -> Vec<Diagnostic> {
    load_addon_patches(dir).diagnostics
}

/// Checks that depend on the target environment: engine range, `api_min`,
/// sides. (Plugins, Lua entries, layers and patches are checked separately.)
pub(crate) fn target_env_diagnostics(manifest: &Manifest, target: &Target) -> Vec<Diagnostic> {
    let mut out = Vec::new();
    if !manifest.addon.engine.matches(&target.engine) {
        out.push(Diagnostic::error(
            codes::TARGET_ENGINE_MISMATCH,
            "addon.engine",
            format!(
                "engine '{}' does not accept target engine {}",
                manifest.addon.engine.raw(),
                target.engine
            ),
        ));
    }
    let mut required_api = manifest.addon.api_min.clone();
    if let Some(plugin) = &manifest.plugin {
        if let Some(api) = &plugin.api_min {
            if required_api.as_ref().map_or(true, |current| api > current) {
                required_api = Some(api.clone());
            }
        }
    }
    if let Some(api) = required_api {
        if api > target.api {
            out.push(Diagnostic::error(
                codes::TARGET_API_UNSUPPORTED,
                "addon.api_min",
                format!("package requires Addon API {api}, target provides {}", target.api),
            ));
        }
    }
    let side_ok = match manifest.addon.sides {
        Side::Shared => true,
        side => side == target.side,
    };
    if !side_ok {
        out.push(Diagnostic::error(
            codes::TARGET_SIDE_MISMATCH,
            "addon.sides",
            format!(
                "addon side '{}' cannot run on target side '{}'",
                manifest.addon.sides.name(),
                target.side.name()
            ),
        ));
    }
    out
}

/// Check a package against an optional target.
///
/// With `target = None` only target-independent package checks run (missing
/// Lua entries, layers, patches, plugin library presence for any OS/arch);
/// the result never claims readiness for a concrete machine. With
/// `target = Some(..)` engine/API versions, side, OS/architecture library
/// variant and trust policy are checked as well.
pub fn check_addon(dir: &Path, manifest: &Manifest, target: Option<&Target>) -> AddonCheck {
    let mut out = AddonCheck::default();
    out.diagnostics
        .extend(content_layer_diagnostics(dir, manifest));
    let (lua, lua_entry) = lua_diagnostics(dir, manifest, target.map(|t| t.side));
    out.lua_entry = lua_entry;
    out.diagnostics.extend(lua);
    let (plugin, plugin_library, plugin_disabled) = plugin_diagnostics(dir, manifest, target);
    out.diagnostics.extend(plugin);
    out.plugin_library = plugin_library;
    out.plugin_disabled = plugin_disabled;
    out.diagnostics
        .extend(load_addon_patches(dir).diagnostics);
    if let Some(target) = target {
        out.diagnostics
            .extend(target_env_diagnostics(manifest, target));
    }
    out
}
