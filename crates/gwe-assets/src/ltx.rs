//! X-Ray / GlobalWar `.ltx` parser.
//!
//! Mirrors `xrCore/xr_ini.cpp` (`CInifile::Load`):
//!
//! * `[section]` headers (section names are lower-cased) with optional
//!   inheritance `[section]:base1,base2` (items of the base sections are
//!   copied into the new section first; own keys override them);
//! * `key = value` pairs, preserving declaration order; duplicate keys of a
//!   section replace the earlier value;
//! * comments start with `;` or `//` (a `;` inside a quoted string does not
//!   start a comment);
//! * values with an odd number of quotes continue on the following lines;
//! * whitespace outside quotes is stripped from values (`_parse`), quotes are
//!   kept as part of the stored value (as the engine does; strip them in the
//!   consumer if needed, like `r_string_wb`);
//! * `#include "file"` directives are resolved relative to the directory of
//!   the including file (glob patterns like `*.ltx` are supported). Missing
//!   includes and diagnostics are collected instead of aborting, so a dump
//!   tool can report on broken content.

use std::collections::HashMap;

use crate::vfs::{AssetError, AssetRoot};

/// Maximum section inheritance depth followed by
/// [`inheritance_chain`] / [`LtxDocument`] / `gwe-configs` `lookup` and
/// `resolve_items`: a base at depth 32 is still visible, depth 33 is not.
/// The single depth limit for the whole LTX graph (review 95 C2).
pub const MAX_INHERITANCE_DEPTH: usize = 32;

/// Ordered precedence chain (highest priority first) of section `start` in
/// the section graph reachable through `lookup`:
///
/// * `start` itself first (own keys win over inherited ones);
/// * then the bases in **reverse declaration order** (the last base of
///   `[section]:a,b` overrides the earlier one), recursively;
/// * every section appears at most once (its highest-precedence occurrence
///   wins, so shared sub-graphs are visited once — linear in the graph size
///   instead of exponential on diamonds, review 95 C4/C2);
/// * a base at depth > [`MAX_INHERITANCE_DEPTH`] from `start` is not included
///   and a base already on the current path cuts the cycle;
/// * unknown bases are skipped silently (diagnostics are the caller's job).
///
/// `lookup` maps a lower-case section name to its section definition.
pub fn inheritance_chain<'a, F>(start: &str, lookup: F) -> Vec<String>
where
    F: Fn(&str) -> Option<&'a LtxSection>,
{
    let mut out: Vec<String> = Vec::new();
    if lookup(start).is_none() {
        return out;
    }
    let mut seen: Vec<String> = Vec::new();
    let mut path: Vec<String> = Vec::new();
    push_inheritance_chain(
        start,
        &lookup,
        0,
        &mut path,
        &mut seen,
        &mut out,
    );
    out
}

fn push_inheritance_chain<'a, F>(
    name: &str,
    lookup: &F,
    depth: usize,
    path: &mut Vec<String>,
    seen: &mut Vec<String>,
    out: &mut Vec<String>,
) where
    F: Fn(&str) -> Option<&'a LtxSection>,
{
    if depth > MAX_INHERITANCE_DEPTH {
        return;
    }
    if path.iter().any(|p| p == name) || seen.iter().any(|s| s == name) {
        return;
    }
    let Some(section) = lookup(name) else {
        return;
    };
    seen.push(name.to_owned());
    out.push(name.to_owned());
    path.push(name.to_owned());
    for base in section.base.iter().rev() {
        if base == name {
            continue;
        }
        push_inheritance_chain(base, lookup, depth + 1, path, seen, out);
    }
    path.pop();
}

/// One `[section]` of an LTX document.
#[derive(Debug, Clone, Default)]
pub struct LtxSection {
    /// Section name (lower-cased, as the engine stores it).
    pub name: String,
    /// Base sections named after `]` (already lower-cased).
    pub base: Vec<String>,
    /// Key/value pairs in declaration order.
    pub items: Vec<(String, String)>,
}

impl LtxSection {
    /// Get a value by key.
    ///
    /// Exact (case-sensitive) match first — matching the engine — then a
    /// case-insensitive fallback for convenience.
    pub fn get(&self, key: &str) -> Option<&str> {
        if let Some((_, v)) = self.items.iter().find(|(k, _)| k == key) {
            return Some(v.as_str());
        }
        self.items
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(key))
            .map(|(_, v)| v.as_str())
    }

    /// Whether the key exists (see [`LtxSection::get`]).
    pub fn contains(&self, key: &str) -> bool {
        self.get(key).is_some()
    }

    /// All key/value pairs in order.
    pub fn items(&self) -> &[(String, String)] {
        &self.items
    }

    /// Number of keys.
    pub fn len(&self) -> usize {
        self.items.len()
    }

    /// Whether the section has no keys.
    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }
}

/// A parsed LTX document (sections in file order).
#[derive(Debug, Clone, Default)]
pub struct LtxDocument {
    sections: Vec<LtxSection>,
    index: HashMap<String, usize>,
    includes: Vec<String>,
    missing_includes: Vec<String>,
    warnings: Vec<String>,
}

impl LtxDocument {
    /// Parse LTX text without resolving `#include` directives.
    ///
    /// Include directives are still recorded in [`LtxDocument::includes`].
    /// Inheritance is resolved over the whole document afterwards (bases in
    /// reverse declaration order, transitive, depth-limited, review 95 C2).
    pub fn parse(text: &str) -> Self {
        let _z = gwe_profiler::zone!("assets/parse/ltx");
        let mut doc = Self::default();
        let mut active = Vec::new();
        parse_text(&mut doc, text, None, None, &mut active);
        doc.resolve_inheritance();
        doc
    }

    /// Parse LTX text keeping only explicit own keys and the base lists
    /// (no inheritance expansion, no `unknown base` warnings): the raw
    /// section graph used by `gwe-configs`, which resolves inheritance
    /// lazily over the merged files with the same policy as [`Self::parse`].
    pub fn parse_raw(text: &str) -> Self {
        let _z = gwe_profiler::zone!("assets/parse/ltx");
        let mut doc = Self::default();
        let mut active = Vec::new();
        parse_text(&mut doc, text, None, None, &mut active);
        doc
    }

    /// Load and parse `virtual_path` from `root`, resolving `#include`
    /// directives recursively (relative to the including file, like the
    /// engine). Fails only when the root file itself cannot be read.
    pub fn load(root: &AssetRoot, virtual_path: &str) -> Result<Self, AssetError> {
        let _z = gwe_profiler::zone!("assets/parse/ltx");
        let text = root.read_text(virtual_path)?;
        let mut doc = Self::default();
        let mut active = vec![include_key(virtual_path)];
        let dir = dir_of(virtual_path);
        parse_text(&mut doc, &text, Some(&dir), Some(root), &mut active);
        doc.resolve_inheritance();
        Ok(doc)
    }

    /// Parse LTX text and resolve includes against `root`, treating
    /// `base_dir` (virtual directory) as the directory of the text.
    pub fn parse_with_root(text: &str, root: &AssetRoot, base_dir: &str) -> Self {
        let mut doc = Self::default();
        let mut active = Vec::new();
        parse_text(&mut doc, text, Some(base_dir), Some(root), &mut active);
        doc.resolve_inheritance();
        doc
    }

    /// Look up a section by name (case-insensitive).
    pub fn section(&self, name: &str) -> Option<&LtxSection> {
        let key = name.to_ascii_lowercase();
        self.index.get(&key).map(|&i| &self.sections[i])
    }

    /// Look up a key value: `get(section, key)`.
    pub fn get(&self, section: &str, key: &str) -> Option<&str> {
        self.section(section).and_then(|s| s.get(key))
    }

    /// Whether a section exists (case-insensitive).
    pub fn contains_section(&self, name: &str) -> bool {
        self.section(name).is_some()
    }

    /// All sections in file order.
    pub fn sections(&self) -> &[LtxSection] {
        &self.sections
    }

    /// Section names in file order.
    pub fn section_names(&self) -> impl Iterator<Item = &str> {
        self.sections.iter().map(|s| s.name.as_str())
    }

    /// Number of sections.
    pub fn len(&self) -> usize {
        self.sections.len()
    }

    /// Whether the document has no sections.
    pub fn is_empty(&self) -> bool {
        self.sections.is_empty()
    }

    /// Total number of key/value items over all sections.
    pub fn item_count(&self) -> usize {
        self.sections.iter().map(|s| s.items.len()).sum()
    }

    /// Include directives encountered (as written in the files).
    pub fn includes(&self) -> &[String] {
        &self.includes
    }

    /// Includes that could not be resolved inside the asset root.
    pub fn missing_includes(&self) -> &[String] {
        &self.missing_includes
    }

    /// Non-fatal diagnostics (duplicate sections, unknown bases, cycles, ...).
    pub fn warnings(&self) -> &[String] {
        &self.warnings
    }

    fn insert_item(&mut self, section_idx: usize, key: String, value: String) {
        let sec = &mut self.sections[section_idx];
        if let Some(slot) = sec.items.iter_mut().find(|(k, _)| *k == key) {
            slot.1 = value;
        } else {
            sec.items.push((key, value));
        }
    }

    /// Expands inherited keys into every section of the document with the
    /// shared X-Ray precedence policy (`own`, then bases in reverse
    /// declaration order, recursively; depth limit
    /// [`MAX_INHERITANCE_DEPTH`], cycles cut along the current path).
    ///
    /// This runs after the whole document (including `#include`s and
    /// duplicate section headers) is collected, so a base declared later no
    /// longer loses to an earlier declaration (review 95 C2).
    fn resolve_inheritance(&mut self) {
        let sections = std::mem::take(&mut self.sections);
        let index = std::mem::take(&mut self.index);
        for (name, sec) in sections.iter().enumerate() {
            for base in &sec.base {
                if *base != sec.name && !index.contains_key(base) {
                    self.warnings.push(format!(
                        "section [{}]: unknown base section [{}]",
                        sec.name, base
                    ));
                }
            }
            let _ = name;
        }
        let mut resolved: Vec<Vec<(String, String)>> = Vec::with_capacity(sections.len());
        for sec in &sections {
            let chain = inheritance_chain(&sec.name, |name| {
                index.get(name).map(|&slot| &sections[slot])
            });
            // Apply from the lowest priority ancestor to the section itself:
            // later bases and own keys override earlier ones; the position of
            // the first declaration of a key is kept.
            let mut items: Vec<(String, String)> = Vec::new();
            for name in chain.iter().rev() {
                let Some(&slot) = index.get(name) else {
                    continue;
                };
                for (key, value) in &sections[slot].items {
                    if let Some(existing) = items.iter_mut().find(|(k, _)| k == key) {
                        existing.1 = value.clone();
                    } else {
                        items.push((key.clone(), value.clone()));
                    }
                }
            }
            resolved.push(items);
        }
        self.sections = sections
            .into_iter()
            .zip(resolved)
            .map(|(mut sec, items)| {
                sec.items = items;
                sec
            })
            .collect();
        self.index = index;
    }
}

/// Normalise a file path used in include tracking (forward slashes, lower-case).
fn include_key(path: &str) -> String {
    path.replace('\\', "/").to_ascii_lowercase()
}

/// Virtual directory part of a virtual path (empty for a top-level file).
fn dir_of(path: &str) -> String {
    let unified = path.replace('\\', "/");
    match unified.rfind('/') {
        Some(pos) => unified[..pos].to_owned(),
        None => String::new(),
    }
}

/// Join an include name onto a virtual directory, resolving `.` and `..`.
/// Returns `None` when the result escapes the root.
fn join_virtual(base_dir: &str, name: &str) -> Option<String> {
    let name = name.replace('\\', "/");
    let mut comps: Vec<&str> = if name.starts_with('/') {
        Vec::new()
    } else {
        base_dir.split('/').filter(|s| !s.is_empty()).collect()
    };
    let mut out: Vec<String> = comps.drain(..).map(|s| s.to_owned()).collect();
    for c in name.split('/') {
        match c {
            "" | "." => {}
            ".." => {
                if out.pop().is_none() {
                    return None;
                }
            }
            other => out.push(other.to_owned()),
        }
    }
    Some(out.join("/"))
}

/// Wildcard match supporting `*` and `?` (used for `#include "*.ltx"`).
fn wildcard_match(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    // DP over pattern/text lengths.
    let mut dp = vec![vec![false; t.len() + 1]; p.len() + 1];
    dp[0][0] = true;
    for i in 0..p.len() {
        if p[i] == '*' && dp[i][0] {
            dp[i + 1][0] = true;
        }
    }
    for i in 1..=p.len() {
        for j in 1..=t.len() {
            dp[i][j] = match p[i - 1] {
                '*' => dp[i - 1][j] || dp[i][j - 1],
                '?' => dp[i - 1][j - 1],
                c => dp[i - 1][j - 1] && c == t[j - 1],
            };
        }
    }
    dp[p.len()][t.len()]
}

/// Strip a `;` or `//` comment, ignoring separators inside double quotes.
pub(crate) fn strip_comment(line: &str) -> &str {
    let bytes = line.as_bytes();
    let mut in_quotes = false;
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'"' => in_quotes = !in_quotes,
            b';' if !in_quotes => return &line[..i],
            b'/' if !in_quotes && i + 1 < bytes.len() && bytes[i + 1] == b'/' => return &line[..i],
            _ => {}
        }
        i += 1;
    }
    line
}

/// Engine `_parse`: strips whitespace outside quoted strings and keeps
/// quotes. Returns `(value, inside_unterminated_quote)`.
fn parse_value(src: &str) -> (String, bool) {
    let mut out = String::with_capacity(src.len());
    let mut in_quotes = false;
    for c in src.chars() {
        if matches!(c, ' ' | '\t' | '\r' | '\n') {
            if in_quotes {
                out.push(c);
            }
            continue;
        }
        if c == '"' {
            in_quotes = !in_quotes;
        }
        out.push(c);
    }
    (out, in_quotes)
}

/// Extract the first quoted token `"..."`.
fn extract_quoted(line: &str) -> Option<String> {
    let start = line.find('"')?;
    let rest = &line[start + 1..];
    let end = rest.find('"')?;
    Some(rest[..end].to_owned())
}

const MAX_VALUE_LEN: usize = 4096;
const MAX_INCLUDE_DEPTH: usize = 64;

fn parse_text(
    doc: &mut LtxDocument,
    text: &str,
    base_dir: Option<&str>,
    root: Option<&AssetRoot>,
    active: &mut Vec<String>,
) {
    let lines: Vec<&str> = text.split('\n').collect();
    let mut idx = 0usize;
    let mut current: Option<usize> = None;

    while idx < lines.len() {
        let raw_first = lines[idx];
        idx += 1;

        let mut trimmed = raw_first.trim();
        if idx == 1 {
            // Strip UTF-8 BOM on the first line.
            trimmed = trimmed.strip_prefix('\u{FEFF}').unwrap_or(trimmed);
        }
        if trimmed.is_empty() {
            continue;
        }
        let line = strip_comment(trimmed).trim();
        if line.is_empty() {
            continue;
        }

        // --- #include -----------------------------------------------------
        if line.starts_with('#') && line.contains("#include") {
            match extract_quoted(line) {
                Some(name) => {
                    doc.includes.push(name.clone());
                    if let (Some(root), Some(base)) = (root, base_dir) {
                        handle_include(doc, &name, base, root, active);
                    }
                }
                None => doc.warnings.push(format!("bad #include line: {line}")),
            }
            continue;
        }

        // --- [section] or [section]:base1,base2 ----------------------------
        if let Some(rest) = line.strip_prefix('[') {
            let Some(close) = rest.find(']') else {
                doc.warnings.push(format!("bad section header: {line}"));
                continue;
            };
            let name = rest[..close].trim().to_ascii_lowercase();
            if name.is_empty() {
                doc.warnings.push(format!("empty section name: {line}"));
                continue;
            }
            let tail = rest[close + 1..].trim();
            let mut bases: Vec<String> = Vec::new();
            if let Some(after) = tail.strip_prefix(':') {
                for b in after.split(',') {
                    let b = b.trim().to_ascii_lowercase();
                    if !b.is_empty() {
                        bases.push(b);
                    }
                }
            }

            let sect_idx = if let Some(&existing) = doc.index.get(&name) {
                doc.warnings.push(format!("duplicate section [{name}] (merged)"));
                // A repeated section header extends the declaration: extra
                // bases are appended (a base already listed keeps its slot).
                let existing_bases = &mut doc.sections[existing].base;
                for base in &bases {
                    if !existing_bases.iter().any(|b| b == base) {
                        existing_bases.push(base.clone());
                    }
                }
                existing
            } else {
                let idx_new = doc.sections.len();
                doc.sections.push(LtxSection {
                    name: name.clone(),
                    base: bases.clone(),
                    items: Vec::new(),
                });
                doc.index.insert(name.clone(), idx_new);
                idx_new
            };
            // Inheritance is expanded once after the whole document is parsed
            // (see `resolve_inheritance`), never from bases defined so far.
            current = Some(sect_idx);
            continue;
        }

        // --- key = value ---------------------------------------------------
        let Some(sect_idx) = current else {
            // Keys before any section header are ignored (as the engine does).
            continue;
        };

        let (key_raw, value_raw_first) = match line.find('=') {
            Some(eq) => (line[..eq].trim(), line[eq + 1..].trim()),
            None => (line.trim(), ""),
        };
        if key_raw.is_empty() {
            continue;
        }
        let key = key_raw.to_owned();

        let mut value_raw = value_raw_first.to_owned();
        let (mut value, mut unterminated) = parse_value(&value_raw);

        // Multi-line quoted value: append following raw lines until the
        // quotes balance (the engine reads raw lines here, without comments).
        while unterminated {
            if idx >= lines.len() {
                value = value.trim_end_matches('"').to_owned();
                break;
            }
            let peek = lines[idx];
            // A new section header means the format is wrong: stop before it.
            if let Some(open) = peek.find('[') {
                if peek[open + 1..].contains(']') {
                    value = value.trim_end_matches('"').to_owned();
                    break;
                }
            }
            if value_raw.len() + peek.len() >= MAX_VALUE_LEN {
                value = value.trim_end_matches('"').to_owned();
                doc.warnings.push(format!("multiline value too long for key '{key}'"));
                break;
            }
            value_raw.push_str("\r\n");
            value_raw.push_str(peek);
            idx += 1;
            let (v2, inside2) = parse_value(&value_raw);
            value = v2;
            unterminated = inside2;
            if !unterminated {
                break;
            }
        }

        doc.insert_item(sect_idx, key, value);
    }
}

fn handle_include(doc: &mut LtxDocument, name: &str, base_dir: &str, root: &AssetRoot, active: &mut Vec<String>) {
    if active.len() >= MAX_INCLUDE_DEPTH {
        doc.warnings
            .push(format!("#include \"{name}\": include depth limit reached"));
        return;
    }
    let Some(target) = join_virtual(base_dir, name) else {
        doc.missing_includes
            .push(format!("{name} (leaves the asset root)"));
        return;
    };

    if name.contains('*') || name.contains('?') {
        let (dir, pattern) = match target.rfind('/') {
            Some(p) => (target[..p].to_owned(), target[p + 1..].to_owned()),
            None => (String::new(), target.clone()),
        };
        let entries = match root.list_dir(&dir) {
            Ok(e) => e,
            Err(_) => {
                doc.missing_includes.push(target.clone());
                return;
            }
        };
        let mut files: Vec<String> = entries
            .into_iter()
            .filter(|e| !e.ends_with('/'))
            .filter(|e| wildcard_match(&pattern, e))
            .collect();
        files.sort();
        if files.is_empty() {
            doc.missing_includes.push(target.clone());
            return;
        }
        for f in files {
            let rel = if dir.is_empty() { f } else { format!("{dir}/{f}") };
            load_include_file(doc, &rel, root, active);
        }
        return;
    }

    load_include_file(doc, &target, root, active);
}

fn load_include_file(doc: &mut LtxDocument, rel: &str, root: &AssetRoot, active: &mut Vec<String>) {
    let key = include_key(rel);
    if active.iter().any(|a| *a == key) {
        doc.warnings.push(format!("#include cycle: {rel}"));
        return;
    }
    let text = match root.read_text(rel) {
        Ok(t) => t,
        Err(_) => {
            doc.missing_includes.push(rel.to_owned());
            return;
        }
    };
    let dir = dir_of(rel);
    active.push(key);
    parse_text(doc, &text, Some(&dir), Some(root), active);
    active.pop();
}
