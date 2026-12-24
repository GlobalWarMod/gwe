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
        // Data-driven check of the real `factory` level: only invariants are
        // asserted (non-empty table, no unknowns, supported > 0, family totals
        // add up to the total), never the exact entry/use counts of the
        // current content revision. Skipped (green) when the game data is not
        // installed (e.g. CI).
        let p = std::path::Path::new(r"D:\Games\GlobalWarRust");
        if !p.join("gamedata").is_dir() {
            eprintln!("skip real_factory_report: D:\\Games\\GlobalWarRust\\gamedata not present");
            return;
        }
        let (level, inv) = load_inventory(r"D:\Games\GlobalWarRust", Some("factory")).expect("factory");
        assert_eq!(level, "factory");
        // Shader table shapes.
        assert!(inv.table_entries > 0, "fsL_SHADERS table is empty");
        assert!(inv.unique() > 0, "no named blenders in the table");
        assert!(inv.unique() <= inv.table_entries);
        assert!(inv.material_entries <= inv.table_entries);
        assert!(inv.named_entries + inv.unnamed_entries <= inv.table_entries);
        let lines = report_lines(&level, &inv);
        for l in &lines {
            println!("{l}");
        }
        assert!(lines.len() > 3, "report is empty");
        assert!(lines[0].contains("shader report: level factory"));
        assert!(lines.iter().all(|l| !l.is_empty()));
        let cov = ShaderCoverage::from_histogram(&inv.names);
        assert!(cov.total_uses > 0, "no material uses");
        assert_eq!(cov.unknown_uses, 0, "classifier left real blenders unknown");
        assert!(cov.unknown.is_empty());
        assert!(cov.supported_uses > 0, "no supported blender uses");
        assert_eq!(
            cov.supported_uses + cov.unsupported_uses,
            cov.total_uses,
            "supported + reserved must add up to the total"
        );
        assert_eq!(
            cov.by_family.values().map(|f| f.uses).sum::<u64>(),
            cov.total_uses,
            "per-family uses must add up to the total"
        );
        // The deferred-lite family (all opaque/alpha-test world blenders) must
        // carry the bulk of the level.
        let deffer = cov.by_family.get(&GweShaderFamily::Deffer).map_or(0, |f| f.uses);
        assert!(deffer > 0, "no deferred-family uses in factory");
        assert!(cov.by_family.contains_key(&GweShaderFamily::Water), "water blender missing");
        let pct = cov.supported_percent();
        assert!((0.0..=100.0).contains(&pct));
        assert!(pct > 0.0, "supported share must be > 0%");
    }

    #[test]
    fn real_labx8_report() {
        // Same invariants as `real_factory_report`, on a second real level;
        // skipped when the game data is not installed.
        let p = std::path::Path::new(r"D:\Games\GlobalWarRust");
        if !p.join("gamedata").is_dir() {
            eprintln!("skip real_labx8_report: D:\\Games\\GlobalWarRust\\gamedata not present");
            return;
        }
        let (level, inv) = load_inventory(r"D:\Games\GlobalWarRust", Some("labx8")).expect("labx8");
        assert_eq!(level, "labx8");
        assert!(inv.table_entries > 0, "fsL_SHADERS table is empty");
        assert!(inv.unique() > 0, "no named blenders in the table");
        for l in report_lines(&level, &inv) {
            println!("{l}");
        }
        let cov = ShaderCoverage::from_histogram(&inv.names);
        assert!(cov.total_uses > 0);
        assert_eq!(cov.unknown_uses, 0, "classifier left real blenders unknown");
        assert!(cov.supported_uses > 0, "no supported blender uses");
        assert_eq!(cov.supported_uses + cov.unsupported_uses, cov.total_uses);
        assert_eq!(
            cov.by_family.values().map(|f| f.uses).sum::<u64>(),
            cov.total_uses
        );
        assert!(
            cov.by_family.get(&GweShaderFamily::Deffer).map_or(0, |f| f.uses) > 0,
            "no deferred-family uses in labx8"
        );
        assert!(cov.by_family.contains_key(&GweShaderFamily::Water), "water blender missing");
        assert!((0.0..=100.0).contains(&cov.supported_percent()));
    }
}
