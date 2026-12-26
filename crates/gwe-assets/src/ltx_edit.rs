//! Line-preserving LTX editor (plan 50 §4, W1).
//!
//! [`LtxDocument`] is a parsed, read-only view: comments, blank lines,
//! indentation, key alignment, `#include` directives and `[section]:base`
//! headers are gone after parsing. [`LtxEditor`] keeps the original file lines
//! and edits them in place, so an untouched document round-trips byte-for-byte
//! ([`LtxEditor::from_bytes`] → [`LtxEditor::to_bytes`]):
//!
//! * [`LtxEditor::set_value`] rewrites only the value of the matching
//!   `key = value` line (indentation, alignment and the trailing `;` comment
//!   stay) and appends a line or a `[section]` block when they are missing;
//! * [`LtxEditor::remove_line`], [`LtxEditor::truncate_section`],
//!   [`LtxEditor::remove_section`], [`LtxEditor::truncate_all`] drop lines;
//! * everything else in the file (other sections, comments, includes, unknown
//!   directives) stays exactly as written.
//!
//! The parsed view ([`LtxEditor::document`]) is re-parsed after every mutation,
//! so reads match a reload from disk (including the engine quirks: `#include`
//! is not resolved here, duplicate sections are merged, a value keeps its
//! quotes). Encoding and line ending come from the source bytes
//! ([`LtxTextStyle`]); writes go through a [`LtxWriteTarget`]
//! ([`LtxEditor::save`]) — the game `gamedata` tree is never written to.

use thiserror::Error;

use crate::ltx::{strip_comment, LtxDocument, LtxSection};
use crate::ltx_write::{
    decode_ltx_bytes, detect_line_ending, encode_ltx_text, LtxEncoding, LtxTextStyle, LtxWriteError,
    LtxWriteTarget,
};

/// Errors of an LTX edit.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum LtxEditError {
    /// The editor is marked read-only (`set_readonly(true)`): the engine's
    /// `eReadOnly` flag, set on `system_ini()` / `ini_file` by default.
    #[error("ltx document is read-only")]
    ReadOnly,
    /// Invalid section name: empty or containing `[`, `]`, `;`, `#` or a line
    /// break.
    #[error("invalid ltx section name: {0}")]
    InvalidSection(String),
    /// Invalid key: empty or containing `=` or a line break.
    #[error("invalid ltx key: {0}")]
    InvalidKey(String),
    /// Invalid value: contains a line break (multi-line values are only
    /// preserved, never created).
    #[error("invalid ltx value: {0}")]
    InvalidValue(String),
    /// Invalid comment: contains a line break.
    #[error("invalid ltx comment: {0}")]
    InvalidComment(String),
}

/// One `key = value` line found by the scanner.
struct KeyLine {
    /// Index of the `key = value` line.
    start: usize,
    /// Index of the last continuation line of a multi-line quoted value
    /// (`start` for a normal line).
    end: usize,
    /// Lower-cased name of the enclosing section.
    section: String,
    /// Key as written in the file.
    key: String,
}

/// Result of scanning the raw lines.
#[derive(Default)]
struct Scan {
    /// `(line index, lower-cased name, bases)` for every `[section]` header.
    headers: Vec<(usize, String, Vec<String>)>,
    /// Every `key = value` line.
    keys: Vec<KeyLine>,
}

/// The parsed content of a line: comment stripped, trimmed.
fn code_of(line: &str) -> &str {
    strip_comment(line.trim()).trim()
}

/// Whether the value text ends inside an unterminated quote (the parser's
/// continuation condition).
fn unterminated(value: &str) -> bool {
    value.chars().filter(|c| *c == '"').count() % 2 == 1
}

/// Parse a `[section]` / `[section]:base1,base2` header line.
fn header_of(code: &str) -> Option<(String, Vec<String>)> {
    let rest = code.strip_prefix('[')?;
    let close = rest.find(']')?;
    let name = rest[..close].trim().to_ascii_lowercase();
    if name.is_empty() {
        return None;
    }
    let tail = rest[close + 1..].trim();
    let bases = tail
        .strip_prefix(':')
        .map(|after| {
            after
                .split(',')
                .map(|b| b.trim().to_ascii_lowercase())
                .filter(|b| !b.is_empty())
                .collect()
        })
        .unwrap_or_default();
    Some((name, bases))
}

/// Scan the lines exactly like the parser does: comments stripped outside
/// quotes, `#include` lines skipped, multi-line quoted values consumed.
fn scan(lines: &[String]) -> Scan {
    let mut out = Scan::default();
    let mut current: Option<String> = None;
    let mut i = 0usize;
    while i < lines.len() {
        let code = code_of(&lines[i]);
        if code.is_empty() || (code.starts_with('#') && code.contains("#include")) {
            i += 1;
            continue;
        }
        if let Some((name, bases)) = header_of(code) {
            out.headers.push((i, name.clone(), bases));
            current = Some(name);
            i += 1;
            continue;
        }
        let Some(section) = current.clone() else {
            i += 1;
            continue;
        };
        let (key_raw, value_raw) = match code.find('=') {
            Some(eq) => (code[..eq].trim(), code[eq + 1..].trim()),
            None => (code, ""),
        };
        if key_raw.is_empty() {
            i += 1;
            continue;
        }
        let mut end = i;
        let mut value = value_raw.to_owned();
        let mut open = unterminated(&value);
        while open && end + 1 < lines.len() {
            let peek = &lines[end + 1];
            let peek_trim = peek.trim();
            if let Some(b) = peek_trim.find('[') {
                if peek_trim[b + 1..].contains(']') {
                    break;
                }
            }
            value.push_str("\r\n");
            value.push_str(peek);
            end += 1;
            open = unterminated(&value);
        }
        out.keys.push(KeyLine {
            start: i,
            end,
            section,
            key: key_raw.to_owned(),
        });
        i = end + 1;
    }
    out
}

/// Validate and lower-case a section name (section names are case-insensitive
/// in X-Ray, like in [`LtxDocument::section`]).
fn validate_section(name: &str) -> Result<String, LtxEditError> {
    let trimmed = name.trim();
    let bad = trimmed.is_empty()
        || trimmed.contains('[')
        || trimmed.contains(']')
        || trimmed.contains(';')
        || trimmed.contains('#')
        || trimmed.contains('\n')
        || trimmed.contains('\r');
    if bad {
        return Err(LtxEditError::InvalidSection(name.to_owned()));
    }
    Ok(trimmed.to_ascii_lowercase())
}

/// Validate a key (an empty key is rejected: the parser has no representation
/// for a nameless line, see [`LtxEditor::set_value`]).
fn validate_key(key: &str) -> Result<(), LtxEditError> {
    if key.trim().is_empty() || key.contains('=') || key.contains('\n') || key.contains('\r') {
        return Err(LtxEditError::InvalidKey(key.to_owned()));
    }
    Ok(())
}

/// Validate a single-line value.
fn validate_value(value: &str) -> Result<(), LtxEditError> {
    if value.contains('\n') || value.contains('\r') {
        return Err(LtxEditError::InvalidValue(value.to_owned()));
    }
    Ok(())
}

/// Validate a single-line comment.
fn validate_comment(comment: &str) -> Result<(), LtxEditError> {
    if comment.contains('\n') || comment.contains('\r') {
        return Err(LtxEditError::InvalidComment(comment.to_owned()));
    }
    Ok(())
}

/// Leading whitespace of a line.
fn indent_of(line: &str) -> &str {
    let len = line.len() - line.trim_start().len();
    &line[..len]
}

/// Which lines of `keys` match `key` in `section`: exact spelling first, then
/// a case-insensitive fallback (mirrors [`LtxSection::get`]).
fn matching<'a>(keys: &'a [KeyLine], section: &str, key: &str) -> Vec<&'a KeyLine> {
    let in_section: Vec<&KeyLine> = keys.iter().filter(|k| k.section == section).collect();
    let exact: Vec<&KeyLine> = in_section
        .iter()
        .copied()
        .filter(|k| k.key == key)
        .collect();
    if !exact.is_empty() {
        return exact;
    }
    in_section
        .into_iter()
        .filter(|k| k.key.eq_ignore_ascii_case(key))
        .collect()
}

/// Line-preserving editor over an LTX document.
#[derive(Debug, Clone)]
pub struct LtxEditor {
    /// Raw lines without terminators; a BOM is not part of the lines.
    lines: Vec<String>,
    style: LtxTextStyle,
    trailing_newline: bool,
    readonly: bool,
    dirty: bool,
    doc: LtxDocument,
}

impl Default for LtxEditor {
    fn default() -> Self {
        Self::empty(LtxTextStyle::default())
    }
}

impl LtxEditor {
    /// Parse LTX text (UTF-8, line ending detected, BOM char stripped).
    pub fn parse(text: &str) -> Self {
        let _z = gwe_profiler::zone!("assets/ltx/edit");
        let (body, bom) = match text.strip_prefix('\u{FEFF}') {
            Some(rest) => (rest, true),
            None => (text, false),
        };
        let line_ending = detect_line_ending(body.as_bytes());
        let mut raw: Vec<&str> = body.split('\n').collect();
        let trailing_newline = raw.len() > 1 && raw.last() == Some(&"");
        if trailing_newline {
            raw.pop();
        }
        let lines: Vec<String> = raw
            .iter()
            .map(|l| l.strip_suffix('\r').unwrap_or(l).to_owned())
            .collect();
        let style = LtxTextStyle {
            encoding: if bom {
                LtxEncoding::Utf8Bom
            } else {
                LtxEncoding::Utf8
            },
            line_ending,
        };
        let mut editor = Self {
            lines,
            style,
            trailing_newline,
            readonly: false,
            dirty: false,
            doc: LtxDocument::default(),
        };
        editor.refresh();
        editor
    }

    /// Parse raw LTX bytes and remember the encoding they were stored with
    /// (UTF-8, UTF-8 with BOM, or a byte-preserving CP1251 view).
    pub fn from_bytes(bytes: &[u8]) -> Self {
        let (text, style) = decode_ltx_bytes(bytes);
        let mut editor = Self::parse(&text);
        editor.style = style;
        editor
    }

    /// Build an editor from a parsed document (full serialisation, see
    /// [`LtxDocument::to_ltx`]) — for new or rebuilt documents.
    pub fn from_document(doc: &LtxDocument, style: LtxTextStyle) -> Self {
        let mut editor = Self::parse(&doc.to_ltx(style));
        editor.style = style;
        editor
    }

    /// An empty document with `style`.
    pub fn empty(style: LtxTextStyle) -> Self {
        Self {
            lines: Vec::new(),
            style,
            trailing_newline: false,
            readonly: false,
            dirty: false,
            doc: LtxDocument::default(),
        }
    }

    // --- state ------------------------------------------------------------

    /// The parsed view; re-parsed after every mutation.
    pub fn document(&self) -> &LtxDocument {
        &self.doc
    }

    /// Encoding and line ending used by [`LtxEditor::to_text`] /
    /// [`LtxEditor::to_bytes`].
    pub fn style(&self) -> LtxTextStyle {
        self.style
    }

    /// Override the output encoding / line ending.
    pub fn set_style(&mut self, style: LtxTextStyle) {
        self.style = style;
    }

    /// Whether edits are refused (`set_readonly(true)`).
    pub fn is_readonly(&self) -> bool {
        self.readonly
    }

    /// Mark the document read-only (`set_readonly` of the engine handle);
    /// saves are still allowed, like `CInifile::save_as`.
    pub fn set_readonly(&mut self, readonly: bool) {
        self.readonly = readonly;
    }

    /// Whether a mutation happened since the editor was built.
    pub fn is_dirty(&self) -> bool {
        self.dirty
    }

    // --- reading (delegates to the parsed view) ---------------------------

    /// Section by name (case-insensitive).
    pub fn section(&self, name: &str) -> Option<&LtxSection> {
        self.doc.section(name)
    }

    /// All sections in document order.
    pub fn sections(&self) -> &[LtxSection] {
        self.doc.sections()
    }

    /// Section names in document order.
    pub fn section_names(&self) -> impl Iterator<Item = &str> {
        self.doc.section_names()
    }

    /// Call `f` for every section name in document order (`section_for_each`).
    pub fn section_for_each<F: FnMut(&str)>(&self, mut f: F) {
        for name in self.doc.section_names() {
            f(name);
        }
    }

    /// Number of sections.
    pub fn section_count(&self) -> usize {
        self.doc.len()
    }

    /// Whether the section exists (case-insensitive).
    pub fn contains_section(&self, name: &str) -> bool {
        self.doc.contains_section(name)
    }

    /// Number of keys of a section (0 when the section is missing).
    pub fn line_count(&self, section: &str) -> usize {
        self.doc.section(section).map(|s| s.len()).unwrap_or(0)
    }

    /// Value of `section.key`, as the parser stores it (quotes kept).
    pub fn get(&self, section: &str, key: &str) -> Option<&str> {
        self.doc.get(section, key)
    }

    /// Whether `section.key` exists (`line_exist`).
    pub fn contains_line(&self, section: &str, key: &str) -> bool {
        self.doc
            .section(section)
            .map(|s| s.contains(key))
            .unwrap_or(false)
    }

    /// The `i`-th key/value pair of a section (`r_line`), `i` from 0.
    pub fn line_at(&self, section: &str, index: usize) -> Option<(&str, &str)> {
        let s = self.doc.section(section)?;
        let (k, v) = s.items().get(index)?;
        Some((k.as_str(), v.as_str()))
    }

    // --- mutations --------------------------------------------------------

    /// Set `section.key = value`, keeping the file layout.
    ///
    /// * the key exists on a `key = value` line: only the value is replaced
    ///   (key spelling, indentation, alignment and the trailing `;` comment
    ///   stay; a multi-line value loses its continuation lines);
    /// * the key is missing (or inherited from `[section]:base`): a new
    ///   `key = value` line is appended, using the section's key indentation;
    /// * the section is missing: a `[section]` block is appended at the end
    ///   (the name is written lower-cased, as the engine does).
    ///
    /// An empty key is rejected: `w_string(section, "", value)` writes a
    /// nameless item the parser cannot represent, so the Lua adapter has to
    /// decide how to map it.
    pub fn set_value(&mut self, section: &str, key: &str, value: &str) -> Result<(), LtxEditError> {
        self.set_value_with_comment(section, key, value, None)
    }

    /// [`LtxEditor::set_value`] with an optional trailing comment
    /// (`w_string(section, key, value, comment)`).
    ///
    /// `Some(text)` writes `; text` after the value, `Some("")` removes the
    /// comment and `None` keeps the comment already on the line (a new line
    /// gets none).
    pub fn set_value_with_comment(
        &mut self,
        section: &str,
        key: &str,
        value: &str,
        comment: Option<&str>,
    ) -> Result<(), LtxEditError> {
        self.guard_readonly()?;
        let section = validate_section(section)?;
        validate_key(key)?;
        validate_value(value)?;
        if let Some(c) = comment {
            validate_comment(c)?;
        }
        // `Some(None)` = drop the comment, `Some(Some("; text"))` = set it,
        // `None` = keep whatever the line has.
        let new_comment: Option<Option<String>> = comment.map(|c| {
            let text = c.trim().trim_start_matches(';').trim();
            if text.is_empty() {
                None
            } else {
                Some(format!("; {text}"))
            }
        });

        let scan = scan(&self.lines);

        // 1. Existing key line: replace the value in place (the last duplicate
        //    wins in the parser, so that is the one rewritten).
        let hits = matching(&scan.keys, &section, key);
        if let Some(k) = hits.last() {
            let start = k.start;
            let end = k.end;
            let raw = self.lines[start].clone();
            let head = match raw.find('=') {
                Some(eq) => raw[..=eq].to_owned(),
                None => format!("{} =", raw.trim_end()),
            };
            let tail_comment = {
                let code = strip_comment(&raw);
                if code.len() < raw.len() {
                    Some(raw[code.len()..].trim().to_owned())
                } else {
                    None
                }
            };
            let mut line = if value.is_empty() {
                head
            } else {
                format!("{head} {value}")
            };
            let comment_text = match new_comment {
                Some(explicit) => explicit,
                None => tail_comment,
            };
            if let Some(c) = comment_text {
                line.push(' ');
                line.push_str(&c);
            }
            self.lines[start] = line;
            if end > start {
                self.lines.drain(start + 1..=end);
            }
            self.finish();
            return Ok(());
        }

        // 2. Section exists but the key does not: append to its last block.
        let headers: Vec<usize> = scan
            .headers
            .iter()
            .filter(|(_, name, _)| *name == section)
            .map(|(i, _, _)| *i)
            .collect();
        if let Some(&header) = headers.last() {
            let next_header = scan
                .headers
                .iter()
                .map(|(i, _, _)| *i)
                .find(|&i| i > header)
                .unwrap_or(self.lines.len());
            let block_keys: Vec<&KeyLine> = scan
                .keys
                .iter()
                .filter(|k| k.start > header && k.start < next_header)
                .collect();
            let insert_at = block_keys.last().map(|k| k.end + 1).unwrap_or(header + 1);
            let indent = block_keys
                .first()
                .map(|k| indent_of(&self.lines[k.start]).to_owned())
                .unwrap_or_default();
            let mut line = format!("{indent}{key} =");
            if !value.is_empty() {
                line.push(' ');
                line.push_str(value);
            }
            if let Some(Some(c)) = &new_comment {
                line.push(' ');
                line.push_str(c);
            }
            self.lines.insert(insert_at, line);
            self.finish();
            return Ok(());
        }

        // 3. New section at the end of the file.
        let comment = new_comment.as_ref().and_then(|c| c.as_deref());
        self.append_section_block(&section, &[], key, value, comment);
        self.finish();
        Ok(())
    }

    /// Remove every `key` line of `section` (`remove_line`). Returns whether
    /// anything was removed; a missing section or key is not an error.
    pub fn remove_line(&mut self, section: &str, key: &str) -> Result<bool, LtxEditError> {
        self.guard_readonly()?;
        validate_key(key)?;
        let section = section.trim().to_ascii_lowercase();
        let scan = scan(&self.lines);
        let mut spans: Vec<(usize, usize)> = matching(&scan.keys, &section, key)
            .into_iter()
            .map(|k| (k.start, k.end))
            .collect();
        if spans.is_empty() {
            return Ok(false);
        }
        spans.sort_by(|a, b| b.0.cmp(&a.0));
        for (start, end) in spans {
            self.lines.drain(start..=end);
        }
        self.finish();
        Ok(true)
    }

    /// Drop every key line of a section but keep the `[section]` header and
    /// its comments (`truncate` of one section). Returns whether the section
    /// exists.
    pub fn truncate_section(&mut self, section: &str) -> Result<bool, LtxEditError> {
        self.guard_readonly()?;
        let section = section.trim().to_ascii_lowercase();
        let scan = scan(&self.lines);
        let exists = scan.headers.iter().any(|(_, name, _)| *name == section);
        if !exists {
            return Ok(false);
        }
        let mut spans: Vec<(usize, usize)> = scan
            .keys
            .iter()
            .filter(|k| k.section == section)
            .map(|k| (k.start, k.end))
            .collect();
        spans.sort_by(|a, b| b.0.cmp(&a.0));
        for (start, end) in spans {
            self.lines.drain(start..=end);
        }
        self.finish();
        Ok(true)
    }

    /// Remove a whole section: every `[section]` header of that name and the
    /// lines up to the next section header. Returns whether the section
    /// existed.
    ///
    /// A blank separator line that followed the removed block is kept, so
    /// two blank lines may meet where the section used to be.
    pub fn remove_section(&mut self, section: &str) -> Result<bool, LtxEditError> {
        self.guard_readonly()?;
        let section = section.trim().to_ascii_lowercase();
        let scan = scan(&self.lines);
        let headers: Vec<usize> = scan
            .headers
            .iter()
            .filter(|(_, name, _)| *name == section)
            .map(|(i, _, _)| *i)
            .collect();
        if headers.is_empty() {
            return Ok(false);
        }
        let all: Vec<usize> = scan.headers.iter().map(|(i, _, _)| *i).collect();
        let mut spans: Vec<(usize, usize)> = headers
            .iter()
            .map(|&h| {
                let next = all.iter().copied().find(|&i| i > h).unwrap_or(self.lines.len());
                (h, next)
            })
            .collect();
        spans.sort_by(|a, b| b.0.cmp(&a.0));
        for (start, end) in spans {
            self.lines.drain(start..end);
        }
        self.finish();
        Ok(true)
    }

    /// Drop every section and key (`truncate` of `CInifile`: the engine wipes
    /// `DATA` and writes the empty file). The style is kept, the text becomes
    /// empty.
    pub fn truncate_all(&mut self) -> Result<(), LtxEditError> {
        self.guard_readonly()?;
        self.lines.clear();
        self.trailing_newline = false;
        self.finish();
        Ok(())
    }

    /// Append an empty `[section]` block at the end of the file. Returns
    /// whether it was created (`false` when the section already exists).
    pub fn add_section(&mut self, section: &str) -> Result<bool, LtxEditError> {
        self.insert_section(section, &[])
    }

    /// Append a `[section]` or `[section]:base1,base2` block at the end of
    /// the file. Returns whether it was created.
    pub fn insert_section(&mut self, section: &str, bases: &[&str]) -> Result<bool, LtxEditError> {
        self.guard_readonly()?;
        let section = validate_section(section)?;
        let bases: Vec<String> = bases
            .iter()
            .map(|b| b.trim().to_ascii_lowercase())
            .filter(|b| !b.is_empty())
            .collect();
        for b in &bases {
            validate_section(b)?;
        }
        if scan(&self.lines)
            .headers
            .iter()
            .any(|(_, name, _)| *name == section)
        {
            return Ok(false);
        }
        self.push_header(&section, &bases);
        self.finish();
        Ok(true)
    }

    /// Rewrite the `[section]:base...` header of an existing section (the
    /// last header of that name); an empty `bases` drops the inheritance.
    /// Returns whether the section exists.
    pub fn set_section_base(&mut self, section: &str, bases: &[&str]) -> Result<bool, LtxEditError> {
        self.guard_readonly()?;
        let section = section.trim().to_ascii_lowercase();
        let bases: Vec<String> = bases
            .iter()
            .map(|b| b.trim().to_ascii_lowercase())
            .filter(|b| !b.is_empty())
            .collect();
        for b in &bases {
            validate_section(b)?;
        }
        let scan = scan(&self.lines);
        let header = scan
            .headers
            .iter()
            .filter(|(_, name, _)| *name == section)
            .map(|(i, _, _)| *i)
            .last();
        let Some(header) = header else {
            return Ok(false);
        };
        let indent = indent_of(&self.lines[header]).to_owned();
        let mut line = format!("{indent}[{section}]");
        if !bases.is_empty() {
            line.push(':');
            line.push_str(&bases.join(","));
        }
        self.lines[header] = line;
        self.finish();
        Ok(true)
    }

    // --- output -----------------------------------------------------------

    /// The current document text (no BOM; the line ending is the style's).
    pub fn to_text(&self) -> String {
        let eol = self.style.line_ending.as_str();
        let mut out = String::new();
        for (i, line) in self.lines.iter().enumerate() {
            if i > 0 {
                out.push_str(eol);
            }
            out.push_str(line);
        }
        if self.trailing_newline && !self.lines.is_empty() {
            out.push_str(eol);
        }
        out
    }

    /// [`LtxEditor::to_text`] encoded with the style's encoding.
    pub fn to_bytes(&self) -> Vec<u8> {
        encode_ltx_text(&self.to_text(), self.style.encoding)
    }

    /// Write the current text to `target` under `virtual_path`
    /// (`save_as`; [`LtxWriteTarget`] decides where writes may land).
    pub fn save(
        &self,
        target: &dyn LtxWriteTarget,
        virtual_path: &str,
    ) -> Result<(), LtxWriteError> {
        target.write(virtual_path, &self.to_bytes())
    }

    // --- internals --------------------------------------------------------

    fn guard_readonly(&self) -> Result<(), LtxEditError> {
        if self.readonly {
            Err(LtxEditError::ReadOnly)
        } else {
            Ok(())
        }
    }

    /// Append `[section]:bases` (+ optional `key = value` with a `; comment`)
    /// at the end of the file, separated by a blank line when the file does
    /// not end with one.
    fn append_section_block(
        &mut self,
        section: &str,
        bases: &[String],
        key: &str,
        value: &str,
        comment: Option<&str>,
    ) {
        self.push_header(section, bases);
        let mut line = format!("{key} =");
        if !value.is_empty() {
            line.push(' ');
            line.push_str(value);
        }
        if let Some(c) = comment {
            line.push(' ');
            line.push_str(c);
        }
        self.lines.push(line);
    }

    /// Append the `[section]` header line, keeping a blank separator line
    /// before it and forcing a trailing newline for the appended block.
    fn push_header(&mut self, section: &str, bases: &[String]) {
        if !self.lines.is_empty() && !self.lines.last().map(|l| l.trim().is_empty()).unwrap_or(true)
        {
            self.lines.push(String::new());
        }
        let mut header = format!("[{section}]");
        if !bases.is_empty() {
            header.push(':');
            header.push_str(&bases.join(","));
        }
        self.lines.push(header);
        self.trailing_newline = true;
    }

    /// Mark the document dirty and re-parse the view.
    fn finish(&mut self) {
        self.dirty = true;
        self.refresh();
    }

    /// Re-parse the parsed view from the current lines.
    fn refresh(&mut self) {
        self.doc = LtxDocument::parse(&self.to_text());
    }
}
