//! Lenient XML reader for X-Ray dialogue files.
//!
//! Dialogue XML (`<game_dialogs>` documents, `character_dialogs*.xml`
//! fragments and `character_desc*.xml` profile files) uses the general X-Ray
//! XML dialect: optional XML declarations, comments, CP1251 or UTF-8, XML
//! fragments without a single root (`character_dialogs*.xml` are plain
//! `<start_dialog>` / `<actor_dialog>` lists included into a profile) and
//! `#include "..."` lines inside elements.  This parser builds a plain node
//! tree and never panics: syntax errors go to [`XmlDocument::errors`], oddities
//! to [`XmlDocument::warnings`].

use quick_xml::events::{BytesStart, Event};
use quick_xml::{Reader, XmlVersion};

use crate::encoding::{decode_bytes, Encoding};

/// A parsed XML element.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct XmlNode {
    pub tag: String,
    pub attrs: Vec<(String, String)>,
    /// Direct character data of this element, trimmed.
    pub text: String,
    pub children: Vec<XmlNode>,
}

impl XmlNode {
    /// Attribute lookup (case-insensitive name).
    pub fn attr(&self, name: &str) -> Option<&str> {
        self.attrs
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    /// First direct child element with the given tag (exact name).
    pub fn child(&self, tag: &str) -> Option<&XmlNode> {
        self.children.iter().find(|c| c.tag == tag)
    }

    /// All direct child elements with the given tag, in document order.
    pub fn children_named<'a>(&'a self, tag: &'a str) -> impl Iterator<Item = &'a XmlNode> + 'a {
        self.children.iter().filter(move |c| c.tag == tag)
    }

    /// Trimmed text of the first direct child with the given tag.
    pub fn child_text(&self, tag: &str) -> Option<&str> {
        self.child(tag).map(|c| c.text.as_str())
    }

    /// Trimmed text of every direct child with the given tag, in document order.
    pub fn child_texts<'a>(&'a self, tag: &'a str) -> impl Iterator<Item = &'a str> + 'a {
        self.children_named(tag).map(|c| c.text.as_str())
    }

    /// Depth-first iterator over this node and all descendants.
    ///
    /// Iterative (explicit stack): a deeply nested document cannot overflow the
    /// call stack.
    pub fn walk<'a>(&'a self, out: &mut Vec<&'a XmlNode>) {
        let mut stack: Vec<&'a XmlNode> = vec![self];
        while let Some(node) = stack.pop() {
            out.push(node);
            stack.extend(node.children.iter().rev());
        }
    }
}

/// Iterative drop: dropping a deeply nested tree (10 000+ levels) must not
/// overflow the call stack either. Children are drained into an explicit work
/// list, so every `XmlNode::drop` call sees an empty `children` vector.
impl Drop for XmlNode {
    fn drop(&mut self) {
        if self.children.is_empty() {
            return;
        }
        let mut stack: Vec<XmlNode> = std::mem::take(&mut self.children);
        while let Some(mut node) = stack.pop() {
            stack.append(&mut node.children);
        }
    }
}

/// A parsed XML file (possibly a fragment with several top-level elements).
#[derive(Clone, Debug, Default)]
pub struct XmlDocument {
    /// Name / path used in diagnostics.
    pub source: String,
    /// Top-level elements in document order.
    pub roots: Vec<XmlNode>,
    /// Non-fatal issues.
    pub warnings: Vec<String>,
    /// XML syntax errors encountered while parsing.
    pub errors: Vec<String>,
    /// Detected encoding (`None` before any input was parsed).
    pub encoding: Option<Encoding>,
}

impl XmlDocument {
    /// Parse raw file bytes (UTF-8 or CP1251 fallback).
    pub fn parse_bytes(bytes: &[u8], source: &str) -> Self {
        let (text, enc) = decode_bytes(bytes);
        let mut doc = Self::parse_str(&text, source);
        doc.encoding = Some(enc);
        doc
    }

    /// Parse a string (BOM and XML declaration are tolerated).
    pub fn parse_str(src: &str, source: &str) -> Self {
        let mut doc = XmlDocument {
            source: source.to_string(),
            encoding: Some(Encoding::Utf8),
            ..XmlDocument::default()
        };
        let src = src.strip_prefix('\u{FEFF}').unwrap_or(src);
        parse_into(src, &mut doc);
        doc
    }

    /// True when no XML syntax errors were recorded.
    pub fn ok(&self) -> bool {
        self.errors.is_empty()
    }

    /// Names of the top-level elements.
    pub fn root_names(&self) -> Vec<&str> {
        self.roots.iter().map(|r| r.tag.as_str()).collect()
    }
}

fn parse_into(src: &str, doc: &mut XmlDocument) {
    let mut reader = Reader::from_str(src);
    let mut stack: Vec<XmlNode> = Vec::new();

    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) => {
                let node = make_node(&e, &reader, doc);
                stack.push(node);
            }
            Ok(Event::Empty(e)) => {
                let node = make_node(&e, &reader, doc);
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
                    doc.warnings.push(format!(
                        "{}: unexpected end tag </{}>",
                        doc.source, end_name
                    ));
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
                                    doc.warnings.push(format!("unknown XML entity &{other};"));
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
            Ok(Event::Decl(_))
            | Ok(Event::PI(_))
            | Ok(Event::Comment(_))
            | Ok(Event::DocType(_)) => {}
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
}

fn attach_node(stack: &mut Vec<XmlNode>, roots: &mut Vec<XmlNode>, node: XmlNode) {
    if let Some(parent) = stack.last_mut() {
        parent.children.push(node);
    } else {
        roots.push(node);
    }
}

fn make_node(e: &BytesStart<'_>, reader: &Reader<&[u8]>, doc: &mut XmlDocument) -> XmlNode {
    let tag = String::from_utf8_lossy(e.name().as_ref()).to_string();
    let mut attrs = Vec::new();
    let mut iter = e.attributes();
    iter.with_checks(false);
    for attr in iter {
        match attr {
            Ok(a) => {
                let key = String::from_utf8_lossy(a.key.as_ref()).to_string();
                let value = match a
                    .decoded_and_normalized_value(XmlVersion::Implicit1_0, reader.decoder())
                {
                    Ok(v) => v.into_owned(),
                    Err(err) => {
                        doc.warnings
                            .push(format!("{}: bad attribute {key}: {err}", doc.source));
                        String::from_utf8_lossy(&a.value).into_owned()
                    }
                };
                attrs.push((key, value));
            }
            Err(err) => doc.warnings.push(format!(
                "{}: malformed attribute on <{}>: {err}",
                doc.source, tag
            )),
        }
    }
    XmlNode {
        tag,
        attrs,
        text: String::new(),
        children: Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_fragments_and_comments() {
        let doc = XmlDocument::parse_str(
            "<?xml version=\"1.0\"?>\n<!-- c -->\n<start_dialog>a</start_dialog>\n<actor_dialog>b</actor_dialog>\n<actor_dialog>c</actor_dialog>",
            "frag",
        );
        assert!(doc.ok(), "{:?}", doc.errors);
        assert_eq!(doc.roots.len(), 3);
        assert_eq!(doc.roots[0].tag, "start_dialog");
        assert_eq!(doc.roots[0].text, "a");
        assert_eq!(doc.roots[2].text, "c");
    }

    #[test]
    fn parses_attributes_entities_and_cdata() {
        let doc = XmlDocument::parse_str(
            "<game_dialogs><dialog id=\"d1\" priority=\"-5\"><phrase_list><phrase id=\"0\"><text>a &amp; b</text><next>1</next></phrase></phrase_list></dialog></game_dialogs>",
            "doc",
        );
        assert!(doc.ok());
        let dialog = doc.roots[0].child("dialog").unwrap();
        assert_eq!(dialog.attr("id"), Some("d1"));
        assert_eq!(dialog.attr("priority"), Some("-5"));
        let phrase = dialog
            .child("phrase_list")
            .unwrap()
            .child("phrase")
            .unwrap();
        assert_eq!(phrase.attr("id"), Some("0"));
        assert_eq!(phrase.child_text("text"), Some("a & b"));
        assert_eq!(phrase.child_texts("next").collect::<Vec<_>>(), vec!["1"]);
    }

    #[test]
    fn include_lines_inside_elements_are_text() {
        let doc = XmlDocument::parse_str(
            "<xml><specific_character id=\"p\">\n<start_dialog>s</start_dialog>\n#include \"gameplay\\character_dialogs.xml\"\n</specific_character></xml>",
            "profile",
        );
        assert!(doc.ok());
        let p = doc.roots[0].child("specific_character").unwrap();
        assert!(p
            .text
            .contains("#include \"gameplay\\character_dialogs.xml\""));
        assert_eq!(p.child_text("start_dialog"), Some("s"));
    }

    #[test]
    fn syntax_errors_are_reported_not_panicked() {
        let doc = XmlDocument::parse_str("<game_dialogs><dialog id=\"x\">", "broken");
        assert!(!doc.ok());
        assert!(!doc.errors.is_empty());
        let doc = XmlDocument::parse_str("<a></b>", "mismatch");
        assert!(!doc.warnings.is_empty() || !doc.ok());
    }

    #[test]
    fn deeply_nested_xml_walks_and_drops_without_stack_overflow() {
        // 10 000 nested elements: the parser, `walk()` and `Drop` are all
        // iterative, so this must neither panic nor abort the process.
        const DEPTH: usize = 10_000;
        let mut xml = String::with_capacity(DEPTH * 7);
        for i in 0..DEPTH {
            xml.push_str(&format!("<n i=\"{i}\">"));
        }
        xml.push_str("leaf");
        for _ in 0..DEPTH {
            xml.push_str("</n>");
        }
        let doc = XmlDocument::parse_str(&xml, "deep.xml");
        assert!(doc.ok(), "{:?}", doc.errors);
        assert!(doc.warnings.is_empty(), "{:?}", doc.warnings);
        assert_eq!(doc.roots.len(), 1);
        let mut nodes: Vec<&XmlNode> = Vec::new();
        doc.roots[0].walk(&mut nodes);
        assert_eq!(nodes.len(), DEPTH);
        let mut expected_i = 0usize;
        for node in &nodes {
            assert_eq!(node.tag, "n");
            assert_eq!(node.attr("i"), Some(expected_i.to_string().as_str()));
            expected_i += 1;
        }
        assert_eq!(nodes[DEPTH - 1].text, "leaf");
        // The last node has the root-level text; dropping the document drains
        // the whole chain iteratively.
        drop(doc);
    }
}
