//! CLI validation of the `--viewmodel <ogf>` model path (plan 48, wave 2B).
//!
//! The path is relative to `<root>/gamedata/meshes` (e.g.
//! `dynamics/weapons/wpn_9a91/wpn_9a91.ogf` or
//! `dynamics/weapons/wpn_bas/wpn_ak74u_isg/wpn_ak74u_isg_aimpoint_hud.ogf`).
//! Validation happens at CLI parse time (before any asset root is opened) so a
//! typo fails fast with a clear message instead of a file-system error:
//!
//! * non-empty, no control characters or whitespace;
//! * relative only — no drive letter / leading slash, no `.` / `..` components
//!   (the path can never escape the `meshes` directory);
//! * must end with `.ogf` (case-insensitive);
//! * backslashes are normalised to `/` (X-Ray / Windows style paths work).
//!
//! Reading the file (and reporting a missing model without panicking) is the
//! job of [`super::model::ViewModelModel::load`].

use std::path::{Component, Path};

/// Extension every viewmodel model must carry.
pub const MODEL_EXTENSION: &str = ".ogf";

/// Virtual path prefix of the OGF tree inside the asset root.
pub const MESH_PREFIX: &str = "meshes/";

/// Validates a `--viewmodel <ogf>` value and returns the normalised relative
/// path (`/` separators, relative to `gamedata/meshes`).
pub fn validate_model_path(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("empty model path (expected an .ogf relative to gamedata/meshes)".to_string());
    }
    if trimmed
        .chars()
        .any(|c| c.is_control() || c.is_whitespace())
    {
        return Err(format!(
            "'{raw}': path must not contain whitespace or control characters"
        ));
    }
    // Windows drive letters / NTFS streams / X-Ray `$` prefixes are never valid
    // relative mesh paths.
    if trimmed.contains(':') {
        return Err(format!(
            "'{raw}': absolute or drive-qualified paths are not allowed (expected a path relative to gamedata/meshes)"
        ));
    }
    let normalized = trimmed.replace('\\', "/");
    if normalized.starts_with('/') {
        return Err(format!(
            "'{raw}': absolute paths are not allowed (expected a path relative to gamedata/meshes)"
        ));
    }
    if !normalized.to_ascii_lowercase().ends_with(MODEL_EXTENSION) {
        return Err(format!(
            "'{raw}': expected a {MODEL_EXTENSION} model file"
        ));
    }
    for part in normalized.split('/') {
        if part.is_empty() {
            return Err(format!("'{raw}': empty path component"));
        }
        if part == "." || part == ".." {
            return Err(format!(
                "'{raw}': '.' and '..' path components are not allowed"
            ));
        }
        if part.ends_with('.') || part.starts_with('.') {
            return Err(format!(
                "'{raw}': hidden or trailing-dot path components are not allowed"
            ));
        }
    }
    // Cross-check with `std::path` (catches platform-specific absolute forms).
    if Path::new(&normalized).is_absolute()
        || Path::new(&normalized)
            .components()
            .any(|c| !matches!(c, Component::Normal(_)))
    {
        return Err(format!(
            "'{raw}': expected a plain relative path below gamedata/meshes"
        ));
    }
    Ok(normalized)
}

/// Virtual asset-root path of a validated model (`meshes/<relative>`).
pub fn model_virtual_path(relative: &str) -> String {
    format!("{MESH_PREFIX}{relative}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_real_weapon_paths_and_normalises_separators() {
        let rel = "dynamics/weapons/wpn_bas/wpn_ak74u_isg/wpn_ak74u_isg_aimpoint_hud.ogf";
        assert_eq!(validate_model_path(rel).unwrap(), rel);
        let win = r"dynamics\weapons\wpn_9a91\wpn_9a91.ogf";
        assert_eq!(
            validate_model_path(win).unwrap(),
            "dynamics/weapons/wpn_9a91/wpn_9a91.ogf"
        );
        // Extension check is case-insensitive, the path itself is preserved.
        assert_eq!(
            validate_model_path("dynamics/weapons/wpn_9a91/wpn_9a91.OGF").unwrap(),
            "dynamics/weapons/wpn_9a91/wpn_9a91.OGF"
        );
        assert_eq!(
            model_virtual_path(rel),
            format!("meshes/{rel}")
        );
    }

    #[test]
    fn rejects_negative_paths() {
        for bad in [
            "",
            "   ",
            "dynamics/weapons/wpn_9a91/wpn_9a91.txt",
            "dynamics/weapons/wpn_9a91/wpn_9a91",
            "dynamics/weapons/wpn 9a91.ogf",
            "../wpn_9a91.ogf",
            "dynamics/../../secret.ogf",
            "dynamics/./wpn_9a91.ogf",
            "/dynamics/weapons/wpn_9a91.ogf",
            r"\dynamics\weapons\wpn_9a91.ogf",
            r"C:\Games\wpn_9a91.ogf",
            "C:/Games/wpn_9a91.ogf",
            "meshes/dynamics/weapons/wpn_9a91.ogf/",
            "dynamics//weapons/wpn_9a91.ogf",
            "dynamics/weapons/.hidden.ogf",
            "dynamics/weapons/wpn_9a91.ogf.",
            "dynamics/weapons/with space.ogf",
            "dynamics/weapons/wpn_9a91.ogf\0",
        ] {
            let err = validate_model_path(bad)
                .expect_err(&format!("'{bad}' must be rejected"));
            assert!(!err.is_empty(), "'{bad}': empty error message");
        }
    }
}
