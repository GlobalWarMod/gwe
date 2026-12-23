//! Minimal X-Ray `.ltx` reader (sections, `:parent` inheritance, `#include`).
//!
//! Used for `fonts.ltx`, which in GW includes several `gw_*_fonts.ltx` files
//! and defines ~200 sections with inheritance chains.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Clone, Debug, Default)]
pub struct LtxSection {
    pub name: String,
    pub parent: Option<String>,
    pub values: Vec<(String, String)>,
}

impl LtxSection {
    fn set(&mut self, key: String, value: String) {
        if let Some(entry) = self
            .values
            .iter_mut()
            .find(|(k, _)| k.eq_ignore_ascii_case(&key))
        {
            entry.1 = value;
        } else {
            self.values.push((key, value));
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct LtxDocument {
    pub sections: HashMap<String, LtxSection>,
    pub order: Vec<String>,
    pub files: Vec<PathBuf>,
    pub warnings: Vec<String>,
}

impl LtxDocument {
    /// Load an LTX file (resolving `#include` relative to the including file's
    /// directory, depth-limited to avoid cycles).
    pub fn load_file(path: &Path) -> Self {
        let mut doc = LtxDocument::default();
        let mut visited = HashSet::new();
        doc.load_recursive(path, 0, &mut visited);
        doc
    }

    fn load_recursive(&mut self, path: &Path, depth: usize, visited: &mut HashSet<PathBuf>) {
        if depth > 8 {
            self.warnings.push(format!("{}: ltx include depth limit", path.display()));
            return;
        }
        let key = path
            .canonicalize()
            .unwrap_or_else(|_| path.to_path_buf());
        if !visited.insert(key) {
            return;
        }
        let bytes = match fs::read(path) {
            Ok(b) => b,
            Err(e) => {
                self.warnings.push(format!("{}: cannot read: {e}", path.display()));
                return;
            }
        };
        self.files.push(path.to_path_buf());
        let (text, _enc) = crate::encoding::decode_bytes(&bytes);
        let dir = path.parent().map(Path::to_path_buf).unwrap_or_default();
        let mut current: Option<String> = None;

        for raw_line in text.lines() {
            let line = raw_line.trim();
            if line.is_empty() || line.starts_with(';') || line.starts_with("//") {
                continue;
            }
            if let Some(rest) = line.strip_prefix("#include") {
                let rest = rest.trim();
                let quoted = rest
                    .strip_prefix('"')
                    .and_then(|s| s.split('"').next())
                    .or_else(|| rest.strip_prefix('\'').and_then(|s| s.split('\'').next()));
                if let Some(inc) = quoted {
                    let inc_path = dir.join(inc.replace('\\', "/"));
                    self.load_recursive(&inc_path, depth + 1, visited);
                } else {
                    self.warnings.push(format!("{}: malformed #include", path.display()));
                }
                continue;
            }
            if line.starts_with('[') {
                if let Some(close) = line.find(']') {
                    let name = line[1..close].trim().to_string();
                    let after = line[close + 1..].trim();
                    let parent = after
                        .strip_prefix(':')
                        .map(|p| p.trim().to_string())
                        .filter(|p| !p.is_empty());
                    if !self.sections.contains_key(&name) {
                        self.order.push(name.clone());
                    }
                    let entry = self.sections.entry(name.clone()).or_insert_with(|| LtxSection {
                        name: name.clone(),
                        ..LtxSection::default()
                    });
                    entry.name = name.clone();
                    if parent.is_some() {
                        entry.parent = parent;
                    }
                    current = Some(name);
                } else {
                    self.warnings
                        .push(format!("{}: malformed section header: {line}", path.display()));
                }
                continue;
            }
            if let Some(eq) = line.find('=') {
                if let Some(section_name) = &current {
                    let key = line[..eq].trim().to_string();
                    let value = line[eq + 1..].trim().to_string();
                    if let Some(section) = self.sections.get_mut(section_name) {
                        section.set(key, value);
                    }
                }
            }
        }
    }

    /// Find a section by name, case-insensitively.
    pub fn section(&self, name: &str) -> Option<&LtxSection> {
        if let Some(s) = self.sections.get(name) {
            return Some(s);
        }
        self.sections
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v)
    }

    /// Resolve inherited values of `name` (root ancestors first, child overrides).
    pub fn resolve(&self, name: &str) -> HashMap<String, String> {
        let mut chain: Vec<&LtxSection> = Vec::new();
        let mut seen = HashSet::new();
        let mut current = self.section(name).map(|s| s.name.clone());
        while let Some(section_name) = current {
            if !seen.insert(section_name.to_ascii_lowercase()) {
                break;
            }
            let Some(section) = self.section(&section_name) else {
                break;
            };
            chain.push(section);
            current = section.parent.clone();
        }
        let mut out = HashMap::new();
        for section in chain.into_iter().rev() {
            for (k, v) in &section.values {
                out.insert(k.to_ascii_lowercase(), v.clone());
            }
        }
        out
    }
}
