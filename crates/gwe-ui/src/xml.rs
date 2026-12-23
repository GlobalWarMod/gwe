//! Lenient X-Ray / GlobalWar UI XML parser.
//!
//! X-Ray UI XML is not strictly a single-root XML document: component files
//! contain several top-level elements, some files are only `#include`
//! directives (the engine concatenates them) and files use arbitrary element
//! names as window names.  This parser therefore builds a normal node tree
//! while accepting fragments, XML declarations, comments, CDATA, entity
//! references and `#include "..."` lines.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use quick_xml::events::{BytesStart, Event};
use quick_xml::{Reader, XmlVersion};

use crate::encoding::{decode_bytes, Encoding};

/// A parsed XML element.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct UiNode {
    pub tag: String,
    pub attrs: Vec<(String, String)>,
    /// Direct character data of this element, trimmed.
    pub text: String,
    pub children: Vec<UiNode>,
}

impl UiNode {
    pub fn attr(&self, name: &str) -> Option<&str> {
        self.attrs
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    pub fn has_attr(&self, name: &str) -> bool {
        self.attr(name).is_some()
    }

    pub fn attr_f32(&self, name: &str) -> Option<f32> {
        self.attr(name).and_then(|v| v.trim().parse::<f32>().ok())
    }

    pub fn attr_i32(&self, name: &str) -> Option<i32> {
        let v = self.attr(name)?.trim();
        if let Ok(i) = v.parse::<i32>() {
            return Some(i);
        }
        if let Ok(f) = v.parse::<f32>() {
            return Some(f as i32);
        }
        None
    }

    /// X-Ray style flag: "1" / "true" (case-insensitive) is true, everything
    /// else (including an empty value) is false.
    pub fn attr_flag(&self, name: &str) -> Option<bool> {
        let v = self.attr(name)?.trim();
        let s = v.to_ascii_lowercase();
        Some(s == "1" || s == "true" || s == "yes")
    }

    pub fn child(&self, tag: &str) -> Option<&UiNode> {
        self.children.iter().find(|c| c.tag == tag)
    }

    pub fn children_named<'a>(&'a self, tag: &'a str) -> impl Iterator<Item = &'a UiNode> + 'a {
        self.children.iter().filter(move |c| c.tag == tag)
    }

    /// Total number of elements in this subtree (including self).
    pub fn count_nodes(&self) -> usize {
        1 + self.children.iter().map(UiNode::count_nodes).sum::<usize>()
    }

    /// Depth-first iterator over this node and all descendants.
    pub fn walk<'a>(&'a self, out: &mut Vec<&'a UiNode>) {
        out.push(self);
        for c in &self.children {
            c.walk(out);
        }
    }
}

/// A parsed UI XML file (possibly a fragment with several top-level roots).
#[derive(Clone, Debug, Default)]
pub struct UiDocument {
    /// Name / path used in diagnostics.
    pub source: String,
    /// Top-level elements in document order.
    pub roots: Vec<UiNode>,
    /// Non-fatal issues (unknown attributes, encoding fallback, ...).
    pub warnings: Vec<String>,
    /// XML syntax errors encountered while parsing.
    pub errors: Vec<String>,
    pub node_count: usize,
    pub max_depth: usize,
    pub encoding: Option<Encoding>,
    /// Attributes that were preserved but are not interpreted by the layout
    /// engine; map value is the number of occurrences.
    pub unknown_attributes: BTreeMap<String, usize>,
}

/// Attributes that the v0 layout engine interprets (or that are structural
/// markers like `id`/`name`).
pub const KNOWN_ATTRIBUTES: &[&str] = &[
    "x", "y", "width", "height", "stretch", "alignment", "align", "vert_align", "complex_mode",
    "font", "text", "color", "r", "g", "b", "a", "id", "name", "texture", "window_name", "hint",
    "hint_text", "shader", "multiline", "vertical", "horizontal", "step", "min", "max", "value",
    "caption", "type", "group", "entry", "item_height", "cell_width", "cell_height", "rows_num",
    "cols_num", "id", "row", "col",
];

impl UiDocument {
    /// Parse UTF-8 (or CP1251 fallback) bytes. Never panics: errors are
    /// reported through [`UiDocument::errors`].
    pub fn parse_bytes(bytes: &[u8], source: impl Into<String>) -> Self {
        let (text, enc) = decode_bytes(bytes);
        let source = source.into();
        let mut doc = Self::parse_str_named(&text, &source);
        doc.encoding = Some(enc);
        if enc == Encoding::Cp1251 {
            doc.warnings
                .push(format!("{source}: decoded as windows-1251 fallback"));
        }
        doc
    }

    /// Parse a UTF-8 string.
    pub fn parse_str(src: &str) -> Self {
        Self::parse_str_named(src, "<str>")
    }

    pub fn parse_str_named(src: &str, source: &str) -> Self {
        let mut doc = UiDocument {
            source: source.to_string(),
            encoding: Some(Encoding::Utf8),
            ..UiDocument::default()
        };
        let src = src.strip_prefix('\u{FEFF}').unwrap_or(src);
        parse_into(src, &mut doc);
        doc
    }

    /// Parse a file, resolving leading `#include "..."` directives relative to
    /// the config directory (so `ui\maingame_16.xml` in `configs\ui\maingame.xml`
    /// resolves to `configs\ui\maingame_16.xml`).
    pub fn parse_file(path: &Path) -> Self {
        Self::parse_file_depth(path, 0)
    }

    fn parse_file_depth(path: &Path, depth: usize) -> Self {
        let source = path.display().to_string();
        let bytes = match fs::read(path) {
            Ok(b) => b,
            Err(e) => {
                let mut doc = Self::parse_str_named("", &source);
                doc.errors.push(format!("cannot read file: {e}"));
                return doc;
            }
        };
        let (text, enc) = decode_bytes(&bytes);
        if depth > 8 {
            let mut doc = Self::parse_str_named("", &source);
            doc.errors.push("include depth limit reached".to_string());
            return doc;
        }

        // Strip leading XML declaration/whitespace and consume #include lines.
        let mut rest = text.strip_prefix('\u{FEFF}').unwrap_or(&text).trim_start();
        if rest.starts_with("<?xml") {
            if let Some(pos) = rest.find("?>") {
                rest = rest[pos + 2..].trim_start();
            }
        }

        let mut doc = UiDocument {
            source: source.clone(),
            encoding: Some(enc),
            ..UiDocument::default()
        };

        while rest.starts_with("#include") {
            let line_end = rest.find('\n').unwrap_or(rest.len());
            let line = rest[..line_end].trim();
            rest = rest[line_end..].trim_start();
            let Some(inc) = extract_quoted(line) else {
                doc.warnings
                    .push(format!("{source}: malformed #include directive: {line}"));
                continue;
            };
            let resolved = resolve_include(path, &inc);
            match resolved {
                Some(inc_path) => {
                    let sub = Self::parse_file_depth(&inc_path, depth + 1);
                    merge_document(&mut doc, sub);
                }
                None => doc
                    .warnings
                    .push(format!("{source}: include not found: {inc}")),
            }
        }

        if !rest.trim().is_empty() {
            let before_warnings = doc.warnings.len();
            let _ = before_warnings;
            let sub = Self::parse_str_named(rest, &source);
            merge_document(&mut doc, sub);
        }
        doc.encoding = Some(enc);
        doc
    }

    pub fn ok(&self) -> bool {
        self.errors.is_empty()
    }

    pub fn is_fragment(&self) -> bool {
        self.roots.len() > 1
    }

    /// True if the document is a `textures_descr`-style file (`<file name>` nodes).
    pub fn root_names(&self) -> Vec<&str> {
        self.roots.iter().map(|r| r.tag.as_str()).collect()
    }
}

fn merge_document(dst: &mut UiDocument, src: UiDocument) {
    dst.roots.extend(src.roots);
    dst.warnings.extend(src.warnings);
    dst.errors.extend(src.errors);
    dst.node_count += src.node_count;
    dst.max_depth = dst.max_depth.max(src.max_depth);
    for (k, v) in src.unknown_attributes {
        *dst.unknown_attributes.entry(k).or_insert(0) += v;
    }
}

fn extract_quoted(line: &str) -> Option<String> {
    let start = line.find('"').or_else(|| line.find('\''))?;
    let quote = line.as_bytes()[start] as char;
    let rest = &line[start + 1..];
    let end = rest.find(quote)?;
    Some(rest[..end].to_string())
}

fn resolve_include(from: &Path, inc: &str) -> Option<PathBuf> {
    let rel = inc.replace('\\', "/");
    let rel_path = Path::new(&rel);
    let dir = from.parent()?;
    let file_name = rel_path.file_name()?;
    let candidates = [
        from.parent()?.parent()?.join(rel_path), // configs/ + ui/foo.xml
        dir.join(rel_path),                      // same directory + ui/foo.xml
        dir.join(file_name),                     // same directory + foo.xml
        from.parent()?.parent()?.join(file_name),
    ];
    candidates.into_iter().find(|p| p.is_file())
}

fn parse_into(src: &str, doc: &mut UiDocument) {
    let mut reader = Reader::from_str(src);
    let mut stack: Vec<UiNode> = Vec::new();
    let mut unknown_attrs: BTreeMap<String, usize> = BTreeMap::new();

    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) => {
                let node = make_node(&e, &reader, doc, &mut unknown_attrs);
                let depth = stack.len() + 1;
                if depth > doc.max_depth {
                    doc.max_depth = depth;
                }
                stack.push(node);
                doc.node_count += 1;
            }
            Ok(Event::Empty(e)) => {
                let node = make_node(&e, &reader, doc, &mut unknown_attrs);
                doc.node_count += 1;
                attach_node(&mut stack, &mut doc.roots, node);
            }
            Ok(Event::End(e)) => {
                let end_name = String::from_utf8_lossy(e.name().as_ref()).to_string();
                if let Some(mut node) = stack.pop() {
                    if node.tag != end_name {
                        doc.warnings.push(format!(
                            "{}: mismatched end tag </{}> for <{}>",
                            doc.source, end_name, node.tag
                        ));
                    }
                    node.text = node.text.trim().to_string();
                    attach_node(&mut stack, &mut doc.roots, node);
                } else {
                    doc.warnings
                        .push(format!("{}: unexpected end tag </{}>", doc.source, end_name));
                }
            }
            Ok(Event::Text(e)) => {
                if let Some(top) = stack.last_mut() {
                    match e.decode() {
                        Ok(decoded) => {
                            let text = match quick_xml::escape::unescape(&decoded) {
                                Ok(u) => u.into_owned(),
                                Err(_) => decoded.into_owned(),
                            };
                            top.text.push_str(&text);
                        }
                        Err(err) => doc.warnings.push(format!("text decode error: {err}")),
                    }
                }
            }
            Ok(Event::CData(e)) => {
                if let Some(top) = stack.last_mut() {
                    if let Ok(decoded) = e.decode() {
                        top.text.push_str(&decoded);
                    }
                }
            }
            Ok(Event::GeneralRef(e)) => {
                if let Some(top) = stack.last_mut() {
                    match e.resolve_char_ref() {
                        Ok(Some(ch)) => top.text.push(ch),
                        _ => {
                            let name = String::from_utf8_lossy(&e).to_string();
                            let replacement = match name.as_str() {
                                "amp" => "&",
                                "lt" => "<",
                                "gt" => ">",
                                "quot" => "\"",
                                "apos" => "'",
                                other => {
                                    doc.warnings
                                        .push(format!("unknown XML entity &{other};"));
                                    ""
                                }
                            };
                            if !replacement.is_empty() {
                                top.text.push_str(replacement);
                            }
                        }
                    }
                }
            }
            Ok(Event::Decl(_)) | Ok(Event::PI(_)) | Ok(Event::Comment(_)) | Ok(Event::DocType(_)) => {}
            Ok(Event::Eof) => break,
            Err(e) => {
                doc.errors.push(format!(
                    "{}: XML error at byte {}: {}",
                    doc.source,
                    reader.buffer_position(),
                    e
                ));
                break;
            }
        }
    }

    if !stack.is_empty() {
        doc.errors
            .push(format!("{}: unclosed element(s) at EOF", doc.source));
        while let Some(mut node) = stack.pop() {
            node.text = node.text.trim().to_string();
            attach_node(&mut stack, &mut doc.roots, node);
        }
    }

    if !unknown_attrs.is_empty() {
        let total: usize = unknown_attrs.values().sum();
        let sample: Vec<String> = unknown_attrs
            .iter()
            .take(12)
            .map(|(k, v)| format!("{k} x{v}"))
            .collect();
        doc.warnings.push(format!(
            "{}: {} unrecognized attribute occurrence(s): {}",
            doc.source,
            total,
            sample.join(", ")
        ));
    }
    for (k, v) in unknown_attrs {
        *doc.unknown_attributes.entry(k).or_insert(0) += v;
    }
}

fn attach_node(stack: &mut Vec<UiNode>, roots: &mut Vec<UiNode>, node: UiNode) {
    if let Some(parent) = stack.last_mut() {
        parent.children.push(node);
    } else {
        roots.push(node);
    }
}

fn make_node(
    e: &BytesStart<'_>,
    reader: &Reader<&[u8]>,
    doc: &mut UiDocument,
    unknown: &mut BTreeMap<String, usize>,
) -> UiNode {
    let tag = String::from_utf8_lossy(e.name().as_ref()).to_string();
    let mut attrs = Vec::new();
    let mut iter = e.attributes();
    iter.with_checks(false);
    for attr in iter {
        match attr {
            Ok(a) => {
                let key = String::from_utf8_lossy(a.key.as_ref()).to_string();
                let value = match a.decoded_and_normalized_value(XmlVersion::Implicit1_0, reader.decoder()) {
                    Ok(v) => v.into_owned(),
                    Err(err) => {
                        doc.warnings
                            .push(format!("{}: bad attribute {key}: {err}", doc.source));
                        String::from_utf8_lossy(&a.value).into_owned()
                    }
                };
                if !KNOWN_ATTRIBUTES.contains(&key.as_str()) {
                    *unknown.entry(key.clone()).or_insert(0) += 1;
                }
                attrs.push((key, value));
            }
            Err(err) => doc
                .warnings
                .push(format!("{}: malformed attribute on <{}>: {err}", doc.source, tag)),
        }
    }
    UiNode {
        tag,
        attrs,
        text: String::new(),
        children: Vec::new(),
    }
}
