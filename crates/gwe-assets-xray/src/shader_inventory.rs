//! Shader/blender name inventory of a level material table.
//!
//! X-Ray does not keep per-object `.ltx` material files with `shader` /
//! `blender` / `compiler` keys in this content set: a level's materials are
//! the `fsL_SHADERS` table of its `level` file (see
//! [`crate::level::LevelShader`]), where each entry is
//! `<blender_name>/<base_texture>[,<lmap#..>,<extra>...]`. This module counts
//! those blender names per level into a deterministic histogram
//! (`BTreeMap<String, u32>`, no `HashMap` in the public API) so the renderer
//! coverage report (`gwe-render::shader_names::ShaderCoverage`) can be built
//! without touching the GPU.

use std::collections::BTreeMap;

use crate::level::{LevelFile, LevelShader};

/// One blender/shader name with its occurrence count.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct ShaderName {
    pub name: String,
    pub count: u32,
}

/// Histogram of the blender names referenced by a level material table.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ShaderInventory {
    /// Level name the table came from (as requested, e.g. `factory`).
    pub level: String,
    /// Raw entries stored in `fsL_SHADERS` (including the reserved entry 0).
    pub table_entries: usize,
    /// Non-empty entries (materials with a blender name and/or texture).
    pub material_entries: usize,
    /// Non-empty entries whose blender name (left of `/`) is non-empty.
    pub named_entries: usize,
    /// Non-empty entries without a blender name (texture-only / malformed).
    pub unnamed_entries: usize,
    /// Blender name → occurrence count (sorted by name).
    pub names: BTreeMap<String, u32>,
    /// Parse warnings of the source `level` file.
    pub warnings: Vec<String>,
}

impl ShaderInventory {
    /// Builds the inventory of a parsed `level` file.
    pub fn from_level(level_name: &str, file: &LevelFile) -> Self {
        let mut out = ShaderInventory {
            level: level_name.to_owned(),
            table_entries: file.shader_entries.len(),
            warnings: file.warnings.clone(),
            ..Default::default()
        };
        for entry in &file.shader_entries {
            if entry.is_empty() {
                continue;
            }
            out.material_entries += 1;
            let name = entry.name.trim();
            if name.is_empty() {
                out.unnamed_entries += 1;
                continue;
            }
            out.named_entries += 1;
            *out.names.entry(name.to_owned()).or_insert(0) += 1;
        }
        out
    }

    /// Builds the inventory from raw `fsL_SHADERS` entry strings (the shape
    /// stored in the `level` file: `<blender>/<textures...>`). Useful for
    /// tests and for non-level material tables.
    pub fn from_raw_entries(level_name: &str, entries: &[String]) -> Self {
        let parsed: Vec<LevelShader> = entries
            .iter()
            .enumerate()
            .map(|(i, raw)| LevelShader::parse(u16::try_from(i).unwrap_or(u16::MAX), raw))
            .collect();
        let file = LevelFile {
            shader_count: entries.len() as u32,
            shaders: entries.to_vec(),
            shader_entries: parsed,
            ..Default::default()
        };
        Self::from_level(level_name, &file)
    }

    /// Number of distinct blender names.
    pub fn unique(&self) -> usize {
        self.names.len()
    }

    /// Total occurrences of all blender names (== `named_entries`).
    pub fn total(&self) -> u64 {
        self.names.values().map(|c| u64::from(*c)).sum()
    }

    /// Blender names sorted by occurrence count (descending), then by name.
    pub fn sorted_names(&self) -> Vec<ShaderName> {
        let mut out: Vec<ShaderName> = self
            .names
            .iter()
            .map(|(name, count)| ShaderName {
                name: name.clone(),
                count: *count,
            })
            .collect();
        out.sort_by(|a, b| b.count.cmp(&a.count).then_with(|| a.name.cmp(&b.name)));
        out
    }

    /// Occurrence count of one blender name (`None` when absent).
    pub fn count(&self, name: &str) -> Option<u32> {
        self.names.get(name).copied()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inventory_counts_and_sorts_entries() {
        let entries: Vec<String> = vec![
            "".into(),
            "default/crete\\crete_a,lmap#0_1".into(),
            "default/crete\\crete_b".into(),
            "def_shaders\\def_vertex/mtl\\mtl_a".into(),
            "effects\\water/water\\water_a".into(),
            "/orphan_texture_only".into(),
        ];
        let inv = ShaderInventory::from_raw_entries("unit", &entries);
        assert_eq!(inv.level, "unit");
        assert_eq!(inv.table_entries, 6);
        assert_eq!(inv.material_entries, 5);
        assert_eq!(inv.named_entries, 4);
        assert_eq!(inv.unnamed_entries, 1);
        assert_eq!(inv.unique(), 3);
        assert_eq!(inv.total(), 4);
        assert_eq!(inv.count("default"), Some(2));
        assert_eq!(inv.count("missing"), None);
        let sorted = inv.sorted_names();
        assert_eq!(
            sorted,
            vec![
                ShaderName {
                    name: "default".into(),
                    count: 2
                },
                ShaderName {
                    name: "def_shaders\\def_vertex".into(),
                    count: 1
                },
                ShaderName {
                    name: "effects\\water".into(),
                    count: 1
                },
            ]
        );
        // Empty table: no names, no panic.
        let empty = ShaderInventory::from_raw_entries("empty", &[]);
        assert_eq!(empty.unique(), 0);
        assert_eq!(empty.total(), 0);
        assert!(empty.sorted_names().is_empty());
    }
}
