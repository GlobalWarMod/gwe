//! `--report-shaders`: blender/shader name inventory of a level and its
//! coverage through the GWE shader families (`gwe-render::shader_names`).
//!
//! Reads `levels/<level>/level` (`fsL_SHADERS`) through `gwe-assets`, counts
//! the blender names (`gwe-assets-xray::ShaderInventory`) and classifies them
//! (`gwe-render::classify` / `ShaderCoverage`). Works without a GPU/device.

use gwe_assets::AssetRoot;
use gwe_assets_xray::{LevelFile, ShaderInventory};
use gwe_render::{classify, GweShaderFamily, ShaderCoverage};

/// Loads `levels/<level>/level` and builds its shader inventory. When `level`
/// is `None` the same default as the renderer is used (`factory`, else the
/// first level directory).
pub fn load_inventory(
    root_path: &str,
    level: Option<&str>,
) -> Result<(String, ShaderInventory), String> {
    let root = AssetRoot::open(root_path).map_err(|e| format!("open {root_path}: {e}"))?;
    let level_name = match level {
        Some(name) => name.trim().to_string(),
        None => pick_level(&root)?,
    };
    let path = format!("levels/{level_name}/level");
    let bytes = root.read(&path).map_err(|e| format!("read {path}: {e}"))?;
    let lf = LevelFile::parse(&bytes).map_err(|e| format!("parse {path}: {e}"))?;
    let inv = ShaderInventory::from_level(&level_name, &lf);
    Ok((level_name, inv))
}

fn pick_level(root: &AssetRoot) -> Result<String, String> {
    let entries = root
        .list_dir("levels")
        .map_err(|e| format!("list levels/: {e}"))?;
    let dirs: Vec<String> = entries
        .into_iter()
        .filter(|n| n.ends_with('/'))
        .map(|n| n.trim_end_matches('/').to_string())
        .collect();
    if let Some(f) = dirs.iter().find(|d| d.eq_ignore_ascii_case("factory")) {
        return Ok(f.clone());
    }
    dirs.into_iter()
        .find(|d| root.exists(&format!("levels/{d}/level")))
        .ok_or_else(|| "no levels found under levels/".to_string())
}

/// Human readable report lines (`--report-shaders` prints them and exits).
pub fn report_lines(level: &str, inv: &ShaderInventory) -> Vec<String> {
    let cov = ShaderCoverage::from_histogram(&inv.names);
    let mut lines = Vec::new();
    lines.push(format!("shader report: level {level}"));
    lines.push(format!(
        "  shader table: {} entries ({} non-empty, {} named, {} unnamed), {} unique names, {} total uses",
        inv.table_entries,
        inv.material_entries,
        inv.named_entries,
        inv.unnamed_entries,
        inv.unique(),
        inv.total()
    ));
    lines.push("  families (pipeline: supported/reserved):".to_string());
    for fam in GweShaderFamily::ALL {
        let Some(fc) = cov.by_family.get(fam) else {
            continue;
        };
        lines.push(format!(
            "    {:<12} {:>5} uses  {:>2} names  {}  [{}]",
            fam.as_str(),
            fc.uses,
            fc.unique,
            fam.human_name(),
            if fam.is_supported() {
                "supported"
            } else {
                "reserved"
            }
        ));
    }
    lines.push(format!(
        "  coverage: {}/{} uses ({:.1}%) in families with a GWE pipeline, {} reserved, {} unknown",
        cov.supported_uses,
        cov.total_uses,
        cov.supported_percent(),
        cov.unsupported_uses,
        cov.unknown_uses
    ));
    if !cov.unknown.is_empty() {
        lines.push(format!("  unknown names: {}", cov.unknown.len()));
        for (name, count) in &cov.unknown {
            lines.push(format!("    {count:>4} x {name}"));
        }
    }
    lines.push("  names (uses x name [family | pipeline]):".to_string());
    for n in inv.sorted_names() {
        let fam = classify(&n.name);
        lines.push(format!(
            "    {:>4} x {:<40} [{} | {}]",
            n.count,
            n.name,
            fam.as_str(),
            if fam.is_supported() {
                "supported"
            } else {
                "reserved"
            }
        ));
    }
    if !inv.warnings.is_empty() {
        lines.push(format!("  level warnings: {}", inv.warnings.len()));
        for w in inv.warnings.iter().take(8) {
            lines.push(format!("    {w}"));
        }
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    #[test]
    fn report_lines_cover_empty_inventory() {
        let inv = ShaderInventory::default();
        let lines = report_lines("unit", &inv);
        assert!(lines[0].contains("level unit"));
        assert!(lines.iter().any(|l| l.contains("0 unique names")));
        assert!(lines.iter().any(|l| l.contains("coverage: 0/0 uses")));
        let cov = ShaderCoverage::from_histogram(&BTreeMap::new());
        assert_eq!(cov.unknown.len(), 0);
    }

    #[test]
    fn real_factory_report() {
        let p = std::path::Path::new(r"D:\Games\GlobalWarRust");
        if !p.join("gamedata").is_dir() {
            eprintln!("skip: data root not present");
            return;
        }
        let (level, inv) = load_inventory(r"D:\Games\GlobalWarRust", Some("factory")).expect("factory");
        assert_eq!(level, "factory");
        assert_eq!(inv.table_entries, 1022);
        assert_eq!(inv.unique(), 17);
        let lines = report_lines(&level, &inv);
        for l in &lines {
            println!("{l}");
        }
        let cov = ShaderCoverage::from_histogram(&inv.names);
        assert_eq!(cov.total_uses, 1021);
        assert_eq!(cov.unknown_uses, 0);
        assert_eq!(cov.unsupported_uses, 8); // 3 glow + 2 lightplanes + 2 selflight + 1 water
        assert_eq!(cov.supported_uses, 1013);
        assert_eq!(cov.by_family[&GweShaderFamily::Deffer].uses, 1013);
        assert_eq!(cov.by_family[&GweShaderFamily::Effects].uses, 7);
        assert_eq!(cov.by_family[&GweShaderFamily::Water].uses, 1);
    }

    #[test]
    fn real_labx8_report() {
        let p = std::path::Path::new(r"D:\Games\GlobalWarRust");
        if !p.join("gamedata").is_dir() {
            eprintln!("skip: data root not present");
            return;
        }
        let (level, inv) = load_inventory(r"D:\Games\GlobalWarRust", Some("labx8")).expect("labx8");
        assert_eq!(level, "labx8");
        assert_eq!(inv.table_entries, 155);
        assert_eq!(inv.unique(), 11);
        for l in report_lines(&level, &inv) {
            println!("{l}");
        }
        let cov = ShaderCoverage::from_histogram(&inv.names);
        assert_eq!(cov.total_uses, 154);
        assert_eq!(cov.unknown_uses, 0);
        assert_eq!(cov.unsupported_uses, 15);
        assert_eq!(cov.supported_uses, 139);
        assert_eq!(cov.by_family[&GweShaderFamily::Deffer].uses, 139);
        assert_eq!(cov.by_family[&GweShaderFamily::Water].uses, 1);
        assert_eq!(cov.by_family[&GweShaderFamily::Effects].uses, 14);
    }
}
