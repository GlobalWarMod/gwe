//! Dialogue XML parsing, character link resolution, validation and statistics.
//!
//! # What is parsed
//!
//! * `dialogs*.xml` â€” `<game_dialogs>` documents with `<dialog id="...">`
//!   nodes (the list comes from `[dialogs] files` in `configs/system.ltx`, or
//!   is taken from the directory when the LTX is absent).
//! * `character_dialogs*.xml` â€” XML fragments with `<start_dialog>` and
//!   `<actor_dialog>` nodes, included into NPC profiles.
//! * `character_desc*.xml` â€” `<specific_character id="...">` profiles with
//!   their own `<start_dialog>` / `<actor_dialog>` nodes and
//!   `#include "gameplay\\character_dialogs.xml"` directives.
//!
//! Loading never panics: unreadable files and malformed XML are recorded in
//! [`DialogDb::diagnostics`] and parsing continues with the data that could be
//! read.

use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use crate::model::{
    parse_action_token, parse_condition_token, CharacterDialogs, Diagnostic, DiagnosticKind,
    Dialog, DialogAction, DialogCondition, DialogDb, DialogStats, Phrase, ProfileDialogs, Reply,
};
use crate::xml::{XmlDocument, XmlNode};

const DIALOG_TAGS: &[&str] = &[
    "precondition",
    "action",
    "has_info",
    "dont_has_info",
    "give_info",
    "disable_info",
    "init_func",
    "caption",
    "phrase_list",
    "cond",
    "condlist",
];

const PHRASE_TAGS: &[&str] = &[
    "text",
    "script_text",
    "next",
    "precondition",
    "action",
    "has_info",
    "dont_has_info",
    "give_info",
    "disable_info",
    "is_final",
    "goodwill",
    "snd",
    "cond",
    "condlist",
];

impl DialogDb {
    /// Create an empty dialogue database.
    pub fn new() -> Self {
        DialogDb::default()
    }

    /// Parse one dialogue XML string (`<game_dialogs>` document, `<dialog>`
    /// root or fragment). Diagnostics use `source` as the file label.
    pub fn parse_str(xml: &str, source: &str) -> Self {
        let mut db = DialogDb::new();
        db.add_dialog_xml(xml.as_bytes(), source, Some(xml.to_string()));
        db.finalize();
        db
    }

    /// Load dialogues from a single dialogue XML file.
    pub fn parse_file(path: impl AsRef<Path>) -> Self {
        let mut db = DialogDb::new();
        db.load_dialog_file(path.as_ref());
        db.finalize();
        db
    }

    /// Load dialogues and character links from a directory containing
    /// `dialogs*.xml`, `character_dialogs*.xml` and `character_desc*.xml`.
    ///
    /// The file list comes from `system.ltx` in the parent `configs` directory
    /// when present (the engine's `[dialogs] files` list); otherwise every
    /// `dialogs*.xml` file in `dir` is parsed.
    pub fn load_dir(dir: impl AsRef<Path>) -> Self {
        let dir = dir.as_ref();
        let mut db = DialogDb::new();
        if !dir.is_dir() {
            db.push(
                DiagnosticKind::IoError,
                &dir.display().to_string(),
                "directory not found",
            );
            db.stats.failed_files += 1;
            db.finalize();
            return db;
        }
        let system_ltx = dir.parent().map(|p| p.join("system.ltx"));
        db.load_gameplay_dir(dir, system_ltx.as_deref());
        db.finalize();
        db
    }

    /// Load the GW dialogue database from a game root.
    ///
    /// `root` may be the game directory (`D:\Games\GlobalWarRust`), its
    /// `gamedata` directory, or the `configs/gameplay` directory itself.
    pub fn load_gamedata(root: impl AsRef<Path>) -> Self {
        let root = root.as_ref();
        let mut db = DialogDb::new();
        let gameplay = resolve_gameplay_dir(root);
        let Some(gameplay) = gameplay else {
            db.push(
                DiagnosticKind::IoError,
                &root.display().to_string(),
                "gamedata/configs/gameplay directory not found",
            );
            db.stats.failed_files += 1;
            db.finalize();
            return db;
        };
        let gamedata = gameplay
            .parent()
            .and_then(|p| p.parent())
            .map(Path::to_path_buf);
        let system_ltx = gamedata
            .as_ref()
            .map(|g| g.join("configs").join("system.ltx"));
        db.load_gameplay_dir(&gameplay, system_ltx.as_deref());
        db.finalize();
        db
    }

    /// Look up a dialog by id.
    pub fn dialog(&self, id: &str) -> Option<&Dialog> {
        self.dialogs.get(id)
    }

    /// True when a dialog with this id is loaded.
    pub fn contains(&self, id: &str) -> bool {
        self.dialogs.contains_key(id)
    }

    /// Dialogs sorted by id.
    pub fn dialogs(&self) -> impl Iterator<Item = &Dialog> {
        self.dialogs.values()
    }

    /// Dialog ids sorted (deterministic order).
    pub fn dialog_ids(&self) -> impl Iterator<Item = &str> {
        self.dialogs.keys().map(String::as_str)
    }

    /// Number of dialogs in the database.
    pub fn len(&self) -> usize {
        self.dialogs.len()
    }

    /// True when no dialogs are loaded.
    pub fn is_empty(&self) -> bool {
        self.dialogs.is_empty()
    }

    /// Coverage counters (filled by the loaders).
    pub fn stats(&self) -> &DialogStats {
        &self.stats
    }

    /// Load/validation diagnostics in discovery order.
    pub fn diagnostics(&self) -> &[Diagnostic] {
        &self.diagnostics
    }

    /// `character_dialogs*.xml` fragments in file order.
    pub fn character_dialogs(&self) -> &[CharacterDialogs] {
        &self.character_dialogs
    }

    /// NPC profiles with dialog links, sorted by profile id.
    pub fn profiles(&self) -> impl Iterator<Item = &ProfileDialogs> {
        self.profiles.values()
    }

    /// Look up the dialog links of an NPC profile (`specific_character` id).
    pub fn profile(&self, id: &str) -> Option<&ProfileDialogs> {
        self.profiles.get(id)
    }

    /// Multi-line coverage report (files, dialogs, phrases, conditions,
    /// actions, unresolved names, diagnostics).
    pub fn report(&self) -> String {
        let s = &self.stats;
        let mut out = String::new();
        out.push_str(&format!(
            "gwe-dialogs: {} dialog XML files ({} failed), {} dialogs ({} dynamic, {} static), {} phrases ({} dummy), {} replies\n",
            s.dialog_files,
            s.failed_files,
            s.dialogs,
            s.dynamic_dialogs,
            s.static_dialogs,
            s.phrases,
            s.dummy_phrases,
            s.replies
        ));
        out.push_str(&format!(
            "  conditions: {} total, {} recognized, {} unresolved (has_info/dont_has_info {}, script {}, expr {} resolved {})\n",
            s.conditions,
            s.recognized_conditions(),
            s.unresolved_conditions,
            s.info_conditions,
            s.script_conditions,
            s.expr_conditions,
            s.resolved_expr_conditions
        ));
        out.push_str(&format!(
            "  actions: {} total, {} recognized, {} unresolved (give/disable_info {}, script {}, expr {} resolved {})\n",
            s.actions,
            s.recognized_actions(),
            s.unresolved_actions,
            s.info_actions,
            s.script_actions,
            s.expr_actions,
            s.resolved_expr_actions
        ));
        out.push_str(&format!(
            "  links: {} character_dialogs fragments, {} profiles, {} missing dialog refs\n",
            s.character_dialogs, s.profiles, s.missing_dialog_refs
        ));
        out.push_str(&format!(
            "  graph: {} duplicate dialog ids, {} missing start phrases, {} missing phrase refs, {} invalid replies, {} cyclic dialogs, {} unreachable phrases\n",
            s.duplicate_dialog_ids,
            s.missing_start_phrases,
            s.missing_phrase_refs,
            s.invalid_replies,
            s.cycle_dialogs,
            s.unreachable_phrases
        ));
        out.push_str(&format!(
            "  diagnostics: {} errors, {} warnings\n",
            s.errors, s.warnings
        ));
        append_top(
            &mut out,
            "unresolved conditions",
            &s.unresolved_condition_names,
        );
        append_top(&mut out, "unresolved actions", &s.unresolved_action_names);
        append_top(&mut out, "script predicates", &s.script_condition_names);
        append_top(&mut out, "script actions", &s.script_action_names);
        out
    }

    // -----------------------------------------------------------------------
    // Loading
    // -----------------------------------------------------------------------

    fn load_gameplay_dir(&mut self, gameplay: &Path, system_ltx: Option<&Path>) {
        let mut dialog_files: Vec<PathBuf> = Vec::new();
        let listed = system_ltx
            .filter(|p| p.is_file())
            .and_then(|p| ltx_section_key(p, "dialogs", "files"));
        match listed {
            Some(names) => {
                for name in names {
                    let name = name.trim();
                    if name.is_empty() {
                        continue;
                    }
                    let file_name = if name.to_ascii_lowercase().ends_with(".xml") {
                        name.to_string()
                    } else {
                        format!("{name}.xml")
                    };
                    let path = gameplay.join(&file_name);
                    if path.is_file() {
                        dialog_files.push(path);
                    } else {
                        self.stats.failed_files += 1;
                        self.push(
                            DiagnosticKind::IoError,
                            &file_name,
                            "listed in [dialogs] files of system.ltx but not found in gameplay/",
                        );
                    }
                }
            }
            None => {
                for entry in sorted_dir_entries(gameplay) {
                    let name = entry.0.to_ascii_lowercase();
                    if name.starts_with("dialogs") && name.ends_with(".xml") {
                        dialog_files.push(entry.1);
                    }
                }
            }
        }

        for path in &dialog_files {
            self.load_dialog_file(path);
        }

        // character_dialogs*.xml fragments
        for (name, path) in sorted_dir_entries(gameplay) {
            let lower = name.to_ascii_lowercase();
            if lower.starts_with("character_dialogs") && lower.ends_with(".xml") {
                self.load_character_dialogs_file(&path);
            }
        }

        // character_desc*.xml profiles
        for (name, path) in sorted_dir_entries(gameplay) {
            let lower = name.to_ascii_lowercase();
            if lower.starts_with("character_desc") && lower.ends_with(".xml") {
                self.load_profile_file(&path, gameplay);
            }
        }
    }

    fn load_dialog_file(&mut self, path: &Path) {
        let source = file_label(path);
        let bytes = match fs::read(path) {
            Ok(b) => b,
            Err(e) => {
                self.stats.failed_files += 1;
                self.push(
                    DiagnosticKind::IoError,
                    &source,
                    format!("cannot read file: {e}"),
                );
                return;
            }
        };
        self.add_dialog_xml(&bytes, &source, None);
    }

    /// Parse dialogue XML bytes into the database (no validation/finalization).
    fn add_dialog_xml(&mut self, bytes: &[u8], source: &str, text: Option<String>) {
        let doc = match text {
            Some(t) => XmlDocument::parse_str(&t, source),
            None => XmlDocument::parse_bytes(bytes, source),
        };
        self.add_dialog_document(&doc, source);
    }

    fn add_dialog_document(&mut self, doc: &XmlDocument, source: &str) {
        self.stats.dialog_files += 1;
        let mut had_error = !doc.ok();
        for e in &doc.errors {
            self.push(DiagnosticKind::ParseError, source, e.clone());
        }
        for w in &doc.warnings {
            self.push(DiagnosticKind::ParseError, source, w.clone());
        }
        let mut dialogs_found = 0usize;
        let mut saw_root = false;
        for root in &doc.roots {
            match root.tag.as_str() {
                "game_dialogs" => {
                    saw_root = true;
                    for child in &root.children {
                        if child.tag == "dialog" {
                            dialogs_found += 1;
                            self.parse_dialog(child, source);
                        } else {
                            self.unknown_tag(
                                &child.tag,
                                source,
                                &format!("<{}> under <game_dialogs>", child.tag),
                            );
                        }
                    }
                }
                "dialog" => {
                    saw_root = true;
                    dialogs_found += 1;
                    self.parse_dialog(root, source);
                }
                other => {
                    self.unknown_tag(other, source, &format!("<{other}> root in dialogue file"));
                }
            }
        }
        // An empty <game_dialogs/> document is valid (dialogs_katacomb.xml is
        // empty); only a file without any recognised root is a parse failure.
        if dialogs_found == 0 && !saw_root && !had_error {
            had_error = true;
            self.push(
                DiagnosticKind::ParseError,
                source,
                "no <dialog> elements found",
            );
        }
        if had_error {
            self.stats.failed_files += 1;
        }
    }

    fn parse_dialog(&mut self, node: &XmlNode, source: &str) {
        for (key, _) in &node.attrs {
            if !key.eq_ignore_ascii_case("id") && !key.eq_ignore_ascii_case("priority") {
                self.unknown_attr(
                    &format!("dialog@{key}"),
                    source,
                    &format!("attribute {key} on <dialog>"),
                );
            }
        }
        let Some(id) = node.attr("id").map(str::trim).filter(|s| !s.is_empty()) else {
            self.push(
                DiagnosticKind::MissingDialogId,
                source,
                "<dialog> without id attribute",
            );
            return;
        };
        let priority = node
            .attr("priority")
            .and_then(|v| v.trim().parse::<i32>().ok())
            .unwrap_or(0);

        let mut dialog = Dialog {
            id: id.to_string(),
            priority,
            caption: None,
            init_func: None,
            conditions: Vec::new(),
            actions: Vec::new(),
            phrases: Vec::new(),
            source: source.to_string(),
        };

        for child in &node.children {
            match child.tag.as_str() {
                "precondition" => {
                    if let Some(c) = parse_condition_token(&child.text) {
                        dialog.conditions.push(c);
                    }
                }
                "has_info" => push_info_condition(&mut dialog.conditions, &child.text, true),
                "dont_has_info" => push_info_condition(&mut dialog.conditions, &child.text, false),
                "cond" => {
                    if let Some(c) = parse_condition_token(&child.text) {
                        dialog.conditions.push(c);
                    }
                }
                "condlist" => {
                    for token in split_cond_list(&child.text) {
                        if let Some(c) = parse_condition_token(token) {
                            dialog.conditions.push(c);
                        }
                    }
                }
                "action" => {
                    if let Some(a) = parse_action_token(&child.text) {
                        dialog.actions.push(a);
                    }
                }
                "give_info" => push_info_action(&mut dialog.actions, &child.text, true),
                "disable_info" => push_info_action(&mut dialog.actions, &child.text, false),
                "init_func" => {
                    let f = child.text.trim();
                    if !f.is_empty() {
                        dialog.init_func = Some(f.to_string());
                    }
                }
                "caption" => {
                    let c = child.text.trim();
                    if !c.is_empty() {
                        dialog.caption = Some(c.to_string());
                    }
                }
                "phrase_list" => {
                    for ph in &child.children {
                        if ph.tag == "phrase" {
                            if let Some(phrase) = self.parse_phrase(ph, &dialog.id, source) {
                                if dialog.phrase(&phrase.id).is_some() {
                                    self.push(
                                        DiagnosticKind::DuplicatePhraseId,
                                        source,
                                        format!(
                                            "dialog '{}': duplicate phrase id '{}' ignored",
                                            dialog.id, phrase.id
                                        ),
                                    );
                                } else {
                                    dialog.phrases.push(phrase);
                                }
                            }
                        } else {
                            self.unknown_tag(
                                &ph.tag,
                                source,
                                &format!(
                                    "<{}> inside <phrase_list> of dialog '{}'",
                                    ph.tag, dialog.id
                                ),
                            );
                        }
                    }
                }
                "phrase" => {
                    // `dialogs.xml` has `<dialog id="hello_dialog">` with a stray
                    // `<phrase id="0"/>` next to `init_func`; the engine ignores
                    // it because there is no `<phrase_list>`.
                    self.unknown_tag(
                        "phrase",
                        source,
                        &format!(
                            "stray <phrase> outside <phrase_list> in dialog '{}' ignored",
                            dialog.id
                        ),
                    );
                }
                other => {
                    if !DIALOG_TAGS.contains(&other) {
                        self.unknown_tag(
                            other,
                            source,
                            &format!("<{other}> inside dialog '{}'", dialog.id),
                        );
                    }
                }
            }
        }

        if self.dialogs.contains_key(&dialog.id) {
            self.push(
                DiagnosticKind::DuplicateDialogId,
                source,
                format!("duplicate dialog id '{}', later definition wins", dialog.id),
            );
        }
        self.dialogs.insert(dialog.id.clone(), dialog);
    }

    fn parse_phrase(&mut self, node: &XmlNode, dialog_id: &str, source: &str) -> Option<Phrase> {
        for (key, _) in &node.attrs {
            if !key.eq_ignore_ascii_case("id") {
                self.unknown_attr(
                    &format!("phrase@{key}"),
                    source,
                    &format!("attribute {key} on <phrase> in dialog '{dialog_id}'"),
                );
            }
        }
        let Some(id) = node.attr("id").map(str::trim).filter(|s| !s.is_empty()) else {
            self.push(
                DiagnosticKind::MissingPhraseId,
                source,
                format!(
                    "dialog '{dialog_id}': <phrase> without an id attribute ignored"
                ),
            );
            return None;
        };
        let mut phrase = Phrase {
            id: id.to_string(),
            text: String::new(),
            script_text: None,
            sound: None,
            is_final: false,
            goodwill: None,
            conditions: Vec::new(),
            actions: Vec::new(),
            replies: Vec::new(),
        };

        for child in &node.children {
            match child.tag.as_str() {
                "text" => phrase.text = child.text.trim().to_string(),
                "script_text" => {
                    let t = child.text.trim();
                    if !t.is_empty() {
                        phrase.script_text = Some(t.to_string());
                    }
                }
                "snd" => {
                    let t = child.text.trim();
                    if !t.is_empty() {
                        phrase.sound = Some(t.to_string());
                    }
                }
                "is_final" => phrase.is_final = flag_value(&child.text),
                "goodwill" => phrase.goodwill = child.text.trim().parse::<i32>().ok(),
                "precondition" => {
                    if let Some(c) = parse_condition_token(&child.text) {
                        phrase.conditions.push(c);
                    }
                }
                "has_info" => push_info_condition(&mut phrase.conditions, &child.text, true),
                "dont_has_info" => push_info_condition(&mut phrase.conditions, &child.text, false),
                "cond" => {
                    if let Some(c) = parse_condition_token(&child.text) {
                        phrase.conditions.push(c);
                    }
                }
                "condlist" => {
                    for token in split_cond_list(&child.text) {
                        if let Some(c) = parse_condition_token(token) {
                            phrase.conditions.push(c);
                        }
                    }
                }
                "action" => {
                    if let Some(a) = parse_action_token(&child.text) {
                        phrase.actions.push(a);
                    }
                }
                "give_info" => push_info_action(&mut phrase.actions, &child.text, true),
                "disable_info" => push_info_action(&mut phrase.actions, &child.text, false),
                "next" => {
                    if let Some(reply) = self.parse_reply(child, dialog_id, &phrase.id, source) {
                        phrase.replies.push(reply);
                    }
                }
                other => {
                    if !PHRASE_TAGS.contains(&other) {
                        self.unknown_tag(
                            other,
                            source,
                            &format!("<{other}> inside phrase '{id}' of dialog '{dialog_id}'"),
                        );
                    }
                }
            }
        }
        Some(phrase)
    }

    fn parse_reply(
        &mut self,
        node: &XmlNode,
        dialog_id: &str,
        phrase_id: &str,
        source: &str,
    ) -> Option<Reply> {
        for (key, _) in &node.attrs {
            if !key.eq_ignore_ascii_case("to")
                && !key.eq_ignore_ascii_case("cond")
                && !key.eq_ignore_ascii_case("tdisp")
            {
                self.unknown_attr(
                    &format!("next@{key}"),
                    source,
                    &format!(
                        "attribute {key} on <next> in dialog '{dialog_id}' phrase '{phrase_id}'"
                    ),
                );
            }
        }
        let mut reply = Reply {
            next: node.text.trim().to_string(),
            to_dialog: node
                .attr("to")
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty()),
            text: node
                .attr("tdisp")
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty()),
            cond: node.attr("cond").and_then(|s| parse_condition_token(s)),
            action: None,
        };

        for child in &node.children {
            match child.tag.as_str() {
                "to" => {
                    let t = child.text.trim();
                    if !t.is_empty() && reply.to_dialog.is_none() {
                        reply.to_dialog = Some(t.to_string());
                    }
                }
                "tdisp" => {
                    let t = child.text.trim();
                    if !t.is_empty() && reply.text.is_none() {
                        reply.text = Some(t.to_string());
                    }
                }
                "cond" => {
                    if reply.cond.is_none() {
                        reply.cond = parse_condition_token(&child.text);
                    }
                }
                "condlist" => {
                    for token in split_cond_list(&child.text) {
                        if reply.cond.is_some() {
                            break;
                        }
                        reply.cond = parse_condition_token(token);
                    }
                }
                "action" => {
                    if reply.action.is_none() {
                        reply.action = parse_action_token(&child.text);
                    }
                }
                other => {
                    self.unknown_tag(
                        other,
                        source,
                        &format!(
                            "<{other}> inside <next> in dialog '{dialog_id}' phrase '{phrase_id}'"
                        ),
                    );
                }
            }
        }

        if reply.next.is_empty() && reply.to_dialog.is_none() {
            self.push(
                DiagnosticKind::InvalidReply,
                source,
                format!(
                    "dialog '{dialog_id}' phrase '{phrase_id}': <next> without target phrase or to-dialog"
                ),
            );
            return None;
        }
        Some(reply)
    }

    fn load_character_dialogs_file(&mut self, path: &Path) {
        let source = file_label(path);
        let bytes = match fs::read(path) {
            Ok(b) => b,
            Err(e) => {
                self.push(
                    DiagnosticKind::IoError,
                    &source,
                    format!("cannot read file: {e}"),
                );
                return;
            }
        };
        let doc = XmlDocument::parse_bytes(&bytes, &source);
        for e in doc.errors.iter().chain(doc.warnings.iter()) {
            self.push(DiagnosticKind::ParseError, &source, e.clone());
        }
        let mut frag = CharacterDialogs {
            source: source.clone(),
            ..CharacterDialogs::default()
        };
        for root in &doc.roots {
            match root.tag.as_str() {
                "start_dialog" => {
                    let t = root.text.trim();
                    if !t.is_empty() && frag.start_dialog.is_none() {
                        frag.start_dialog = Some(t.to_string());
                    }
                }
                "actor_dialog" => {
                    let t = root.text.trim();
                    if !t.is_empty() {
                        frag.actor_dialogs.push(t.to_string());
                    }
                }
                other => self.unknown_tag(
                    other,
                    &source,
                    &format!("<{other}> in character_dialogs fragment"),
                ),
            }
        }
        self.stats.character_files += 1;
        self.character_dialogs.push(frag);
    }

    fn load_profile_file(&mut self, path: &Path, gameplay: &Path) {
        let source = file_label(path);
        let bytes = match fs::read(path) {
            Ok(b) => b,
            Err(e) => {
                self.push(
                    DiagnosticKind::IoError,
                    &source,
                    format!("cannot read file: {e}"),
                );
                return;
            }
        };
        let doc = XmlDocument::parse_bytes(&bytes, &source);
        for e in &doc.errors {
            self.push(DiagnosticKind::ParseError, &source, e.clone());
        }
        self.stats.profile_files += 1;
        let mut nodes: Vec<&XmlNode> = Vec::new();
        for root in &doc.roots {
            root.walk(&mut nodes);
        }
        for node in nodes {
            if node.tag != "specific_character" {
                continue;
            }
            let Some(id) = node.attr("id").map(str::trim).filter(|s| !s.is_empty()) else {
                continue;
            };
            let mut profile = ProfileDialogs {
                id: id.to_string(),
                source: source.clone(),
                ..ProfileDialogs::default()
            };
            for child in &node.children {
                match child.tag.as_str() {
                    "start_dialog" => {
                        let t = child.text.trim();
                        if !t.is_empty() && profile.start_dialog.is_none() {
                            profile.start_dialog = Some(t.to_string());
                        }
                    }
                    "actor_dialog" => {
                        let t = child.text.trim();
                        if !t.is_empty() {
                            profile.actor_dialogs.push(t.to_string());
                        }
                    }
                    _ => {}
                }
            }
            for inc in extract_includes(&node.text) {
                profile.includes.push(inc.clone());
                let base = inc
                    .rsplit(['\\', '/'])
                    .next()
                    .unwrap_or(&inc)
                    .to_ascii_lowercase();
                if !base.starts_with("character_dialogs") {
                    continue;
                }
                let frag = self
                    .character_dialogs
                    .iter()
                    .find(|f| {
                        f.source
                            .rsplit(['\\', '/'])
                            .next()
                            .unwrap_or(&f.source)
                            .eq_ignore_ascii_case(&base)
                    })
                    .cloned()
                    .or_else(|| {
                        // fragment was not pre-scanned (e.g. profile-only dir)
                        let cand = gameplay.join(&base);
                        if cand.is_file() {
                            self.parse_character_dialogs_fragment(&cand)
                        } else {
                            None
                        }
                    });
                if let Some(frag) = frag {
                    if profile.start_dialog.is_none() && frag.start_dialog.is_some() {
                        profile.start_dialog = frag.start_dialog.clone();
                    }
                    profile.actor_dialogs.extend(frag.actor_dialogs);
                } else {
                    self.push(
                        DiagnosticKind::MissingDialogRef,
                        &source,
                        format!("profile '{id}': include '{inc}' not found"),
                    );
                }
            }
            if profile.start_dialog.is_some() || !profile.actor_dialogs.is_empty() {
                // Duplicate `specific_character` ids are common in GW data
                // (shared death-squad templates); the later definition wins
                // silently, as with repeated profile entries in the engine.
                self.profiles.insert(profile.id.clone(), profile);
            }
        }
    }

    fn parse_character_dialogs_fragment(&mut self, path: &Path) -> Option<CharacterDialogs> {
        let bytes = fs::read(path).ok()?;
        let source = file_label(path);
        let doc = XmlDocument::parse_bytes(&bytes, &source);
        let mut frag = CharacterDialogs {
            source: source.clone(),
            ..CharacterDialogs::default()
        };
        for root in &doc.roots {
            match root.tag.as_str() {
                "start_dialog" => {
                    let t = root.text.trim();
                    if !t.is_empty() && frag.start_dialog.is_none() {
                        frag.start_dialog = Some(t.to_string());
                    }
                }
                "actor_dialog" => {
                    let t = root.text.trim();
                    if !t.is_empty() {
                        frag.actor_dialogs.push(t.to_string());
                    }
                }
                _ => {}
            }
        }
        self.character_dialogs.push(frag.clone());
        Some(frag)
    }

    // -----------------------------------------------------------------------
    // Validation and statistics
    // -----------------------------------------------------------------------

    pub(crate) fn finalize(&mut self) {
        // 1. Per-dialog graph validation (collected first, pushed afterwards so
        //    the dialog map stays immutably borrowed during the walk).
        let mut diags: Vec<(DiagnosticKind, String, String)> = Vec::new();
        for dialog in self.dialogs.values() {
            let source = dialog.source.clone();
            let dialog_id = dialog.id.clone();
            let phrase_ids: HashSet<&str> = dialog.phrases.iter().map(|p| p.id.as_str()).collect();
            let mut missing_refs: Vec<(String, String)> = Vec::new();
            for phrase in &dialog.phrases {
                for reply in &phrase.replies {
                    if let Some(target) = reply.target_phrase() {
                        if !phrase_ids.contains(target) {
                            missing_refs.push((phrase.id.clone(), target.to_string()));
                        }
                    }
                }
            }
            if !dialog.phrases.is_empty() && !phrase_ids.contains("0") {
                diags.push((
                    DiagnosticKind::MissingStartPhrase,
                    source.clone(),
                    format!("dialog '{dialog_id}' has phrases but no start phrase '0'"),
                ));
            }
            for (from, to) in missing_refs {
                diags.push((
                    DiagnosticKind::MissingPhraseRef,
                    source.clone(),
                    format!(
                        "dialog '{dialog_id}' phrase '{from}': next '{to}' is not a phrase of this dialog"
                    ),
                ));
            }

            // Cycles and reachability from phrase "0" (iterative, no recursion).
            if dialog.start_phrase().is_some() {
                let mut adjacency: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
                for phrase in &dialog.phrases {
                    adjacency.insert(
                        phrase.id.as_str(),
                        phrase
                            .replies
                            .iter()
                            .filter_map(|r| r.target_phrase())
                            .filter(|t| phrase_ids.contains(t))
                            .collect(),
                    );
                }
                if let Some(path) = find_cycle(&adjacency, "0") {
                    diags.push((
                        DiagnosticKind::Cycle,
                        source.clone(),
                        format!(
                            "dialog '{dialog_id}' has a phrase-cycle reachable from '0': {}",
                            path.join(" -> ")
                        ),
                    ));
                }
                let reachable = reachable_from(&adjacency, "0");
                for phrase in &dialog.phrases {
                    if !reachable.contains(phrase.id.as_str()) {
                        diags.push((
                            DiagnosticKind::UnreachablePhrase,
                            source.clone(),
                            format!(
                                "dialog '{dialog_id}': phrase '{}' is unreachable from '0' (ignored by the engine)",
                                phrase.id
                            ),
                        ));
                    }
                }
            }
        }
        for (kind, source, message) in diags {
            self.push(kind, &source, message);
        }

        // 2. Character fragments / profile references to dialogs.
        let mut missing_refs: Vec<(String, String)> = Vec::new();
        for frag in &self.character_dialogs {
            for d in frag.start_dialog.iter().chain(frag.actor_dialogs.iter()) {
                if !self.dialogs.contains_key(d) {
                    missing_refs.push((frag.source.clone(), d.clone()));
                }
            }
        }
        for profile in self.profiles.values() {
            for d in profile.all_dialogs() {
                if !self.dialogs.contains_key(d) {
                    missing_refs.push((profile.source.clone(), d.to_string()));
                }
            }
        }
        let mut seen: HashSet<(String, String)> = HashSet::new();
        for (source, dialog_id) in missing_refs {
            if seen.insert((source.clone(), dialog_id.clone())) {
                self.push(
                    DiagnosticKind::MissingDialogRef,
                    &source,
                    format!("references dialog '{dialog_id}' which is not defined"),
                );
            }
        }

        // 3. Statistics.
        self.compute_stats();
    }

    fn compute_stats(&mut self) {
        let mut stats = DialogStats {
            dialog_files: self.stats.dialog_files,
            failed_files: self.stats.failed_files,
            character_files: self.stats.character_files,
            profile_files: self.stats.profile_files,
            unknown_tags: self.stats.unknown_tags.clone(),
            unknown_attributes: self.stats.unknown_attributes.clone(),
            ..DialogStats::default()
        };
        stats.dialogs = self.dialogs.len();
        stats.character_dialogs = self.character_dialogs.len();
        stats.profiles = self.profiles.len();

        for dialog in self.dialogs.values() {
            if dialog.phrases.is_empty() {
                if dialog.init_func.is_some() {
                    stats.dynamic_dialogs += 1;
                }
                if dialog.init_func.is_some() {
                    stats.init_funcs += 1;
                }
            } else {
                stats.static_dialogs += 1;
                if dialog.init_func.is_some() {
                    stats.init_funcs += 1;
                }
            }
            for cond in &dialog.conditions {
                count_condition(&mut stats, cond, "dialog");
            }
            for act in &dialog.actions {
                count_action(&mut stats, act, "dialog");
            }
            for phrase in &dialog.phrases {
                stats.phrases += 1;
                if phrase.is_dummy() {
                    stats.dummy_phrases += 1;
                }
                for cond in &phrase.conditions {
                    count_condition(&mut stats, cond, "phrase");
                }
                for act in &phrase.actions {
                    count_action(&mut stats, act, "phrase");
                }
                for reply in &phrase.replies {
                    stats.replies += 1;
                    if let Some(c) = &reply.cond {
                        count_condition(&mut stats, c, "reply");
                    }
                    if let Some(a) = &reply.action {
                        count_action(&mut stats, a, "reply");
                    }
                }
            }
        }

        for d in &self.diagnostics {
            match d.kind {
                DiagnosticKind::DuplicateDialogId => stats.duplicate_dialog_ids += 1,
                DiagnosticKind::MissingStartPhrase => stats.missing_start_phrases += 1,
                DiagnosticKind::MissingPhraseRef => stats.missing_phrase_refs += 1,
                DiagnosticKind::InvalidReply => stats.invalid_replies += 1,
                DiagnosticKind::Cycle => stats.cycle_dialogs += 1,
                DiagnosticKind::UnreachablePhrase => stats.unreachable_phrases += 1,
                DiagnosticKind::MissingDialogRef => stats.missing_dialog_refs += 1,
                _ => {}
            }
            if d.is_error() {
                stats.errors += 1;
            } else {
                stats.warnings += 1;
            }
        }
        self.stats = stats;
    }

    // -----------------------------------------------------------------------
    // Diagnostics helpers
    // -----------------------------------------------------------------------

    pub(crate) fn push(&mut self, kind: DiagnosticKind, source: &str, message: impl Into<String>) {
        self.diagnostics.push(Diagnostic {
            kind,
            source: source.to_string(),
            message: message.into(),
        });
    }

    fn unknown_tag(&mut self, tag: &str, source: &str, message: &str) {
        *self.stats.unknown_tags.entry(tag.to_string()).or_insert(0) += 1;
        self.push(DiagnosticKind::UnknownTag, source, message.to_string());
    }

    fn unknown_attr(&mut self, key: &str, source: &str, message: &str) {
        *self
            .stats
            .unknown_attributes
            .entry(key.to_string())
            .or_insert(0) += 1;
        self.push(
            DiagnosticKind::UnknownAttribute,
            source,
            message.to_string(),
        );
    }
}

// ---------------------------------------------------------------------------
// Free helpers
// ---------------------------------------------------------------------------

fn count_condition(stats: &mut DialogStats, cond: &DialogCondition, _where_: &str) {
    stats.conditions += 1;
    match cond {
        DialogCondition::HasInfo(_) | DialogCondition::DontHasInfo(_) => stats.info_conditions += 1,
        DialogCondition::Script(call) => {
            stats.script_conditions += 1;
            *stats
                .script_condition_names
                .entry(call.name.clone())
                .or_insert(0) += 1;
        }
        DialogCondition::Expr(expr) => {
            stats.expr_conditions += 1;
            if expr.is_resolved() {
                stats.resolved_expr_conditions += 1;
            } else {
                stats.unresolved_conditions += 1;
                *stats
                    .unresolved_condition_names
                    .entry(expr.unresolved_name().to_string())
                    .or_insert(0) += 1;
            }
        }
    }
}

fn count_action(stats: &mut DialogStats, act: &DialogAction, _where_: &str) {
    stats.actions += 1;
    match act {
        DialogAction::GiveInfo(_) | DialogAction::DisableInfo(_) => stats.info_actions += 1,
        DialogAction::Script(call) => {
            stats.script_actions += 1;
            *stats
                .script_action_names
                .entry(call.name.clone())
                .or_insert(0) += 1;
        }
        DialogAction::Expr(expr) => {
            stats.expr_actions += 1;
            if expr.is_resolved() {
                stats.resolved_expr_actions += 1;
            } else {
                stats.unresolved_actions += 1;
                *stats
                    .unresolved_action_names
                    .entry(expr.unresolved_name().to_string())
                    .or_insert(0) += 1;
            }
        }
    }
}

fn push_info_condition(out: &mut Vec<DialogCondition>, text: &str, positive: bool) {
    let id = text.trim();
    if id.is_empty() {
        return;
    }
    if positive {
        out.push(DialogCondition::HasInfo(id.to_string()));
    } else {
        out.push(DialogCondition::DontHasInfo(id.to_string()));
    }
}

fn push_info_action(out: &mut Vec<DialogAction>, text: &str, positive: bool) {
    let id = text.trim();
    if id.is_empty() {
        return;
    }
    if positive {
        out.push(DialogAction::GiveInfo(id.to_string()));
    } else {
        out.push(DialogAction::DisableInfo(id.to_string()));
    }
}

/// Split a `condlist` value into tokens on `,` / `;` / newlines that are
/// outside `{ ... }` braces (arguments inside an expression may contain commas).
fn split_cond_list(text: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut depth = 0usize;
    let mut start = 0usize;
    for (i, ch) in text.char_indices() {
        match ch {
            '{' => depth += 1,
            '}' => depth = depth.saturating_sub(1),
            ',' | ';' | '\n' | '\r' if depth == 0 => {
                let token = text[start..i].trim();
                if !token.is_empty() {
                    out.push(token);
                }
                start = i + ch.len_utf8();
            }
            _ => {}
        }
    }
    let token = text[start..].trim();
    if !token.is_empty() {
        out.push(token);
    }
    out
}

fn flag_value(text: &str) -> bool {
    let t = text.trim().to_ascii_lowercase();
    t == "1" || t == "true" || t == "yes"
}

fn resolve_gameplay_dir(root: &Path) -> Option<PathBuf> {
    let candidates = [
        root.join("configs").join("gameplay"),
        root.join("gamedata").join("configs").join("gameplay"),
        root.to_path_buf(),
    ];
    candidates.into_iter().find(|p| p.is_dir())
}

fn sorted_dir_entries(dir: &Path) -> Vec<(String, PathBuf)> {
    let mut out = Vec::new();
    let Ok(rd) = fs::read_dir(dir) else {
        return out;
    };
    for entry in rd.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().to_string();
        out.push((name, path));
    }
    out.sort_by(|a, b| a.0.to_ascii_lowercase().cmp(&b.0.to_ascii_lowercase()));
    out
}

fn file_label(path: &Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| path.display().to_string())
}

fn append_top(out: &mut String, label: &str, map: &BTreeMap<String, usize>) {
    if map.is_empty() {
        out.push_str(&format!("  top {label}: (none)\n"));
        return;
    }
    let mut items: Vec<(&String, &usize)> = map.iter().collect();
    items.sort_by(|a, b| b.1.cmp(a.1).then_with(|| a.0.cmp(b.0)));
    let text: Vec<String> = items
        .into_iter()
        .take(10)
        .map(|(k, v)| format!("{k} x{v}"))
        .collect();
    out.push_str(&format!("  top {label}: {}\n", text.join(", ")));
}

/// Extract `#include "..."` directives from element text.
fn extract_includes(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        let Some(rest) = line.strip_prefix("#include") else {
            continue;
        };
        let rest = rest.trim();
        let quoted = if let Some(s) = rest.strip_prefix('"') {
            s.split('"').next()
        } else if let Some(s) = rest.strip_prefix('\'') {
            s.split('\'').next()
        } else {
            None
        };
        if let Some(inc) = quoted {
            let inc = inc.trim();
            if !inc.is_empty() {
                out.push(inc.to_string());
            }
        }
    }
    out
}

/// Read `[section] key = a, b, c` from an LTX file (plain line parser).
fn ltx_section_key(path: &Path, section: &str, key: &str) -> Option<Vec<String>> {
    let bytes = fs::read(path).ok()?;
    let (text, _) = crate::encoding::decode_bytes(&bytes);
    let mut in_section = false;
    for raw in text.lines() {
        let line = raw.split(';').next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        if let Some(rest) = line.strip_prefix('[') {
            if let Some(name) = rest.split(']').next() {
                in_section = name.trim().eq_ignore_ascii_case(section);
            }
            continue;
        }
        if !in_section {
            continue;
        }
        if let Some((k, v)) = line.split_once('=') {
            if k.trim().eq_ignore_ascii_case(key) {
                let values: Vec<String> = v
                    .split(',')
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .collect();
                return Some(values);
            }
        }
    }
    None
}

/// Find a cycle reachable from `start` in the phrase graph.
/// Returns the cycle path (`[a, b, ..., a]`) when one exists.
fn find_cycle<'a>(adj: &BTreeMap<&'a str, Vec<&'a str>>, start: &'a str) -> Option<Vec<String>> {
    // 0 = unvisited, 1 = on stack, 2 = done.
    let mut color: BTreeMap<&str, u8> = BTreeMap::new();
    // Iterative DFS with an explicit stack of (node, next edge index).
    let mut stack: Vec<(&'a str, usize)> = vec![(start, 0)];
    let mut path: Vec<&'a str> = vec![start];
    color.insert(start, 1);
    while let Some((node, idx)) = stack.last_mut() {
        let neighbors = adj.get(*node).map(Vec::as_slice).unwrap_or(&[]);
        if *idx >= neighbors.len() {
            color.insert(*node, 2);
            stack.pop();
            path.pop();
            continue;
        }
        let next = neighbors[*idx];
        *idx += 1;
        match color.get(next).copied().unwrap_or(0) {
            1 => {
                // Found a back edge: slice the path from `next`.
                let pos = path.iter().position(|n| *n == next).unwrap_or(0);
                let mut cycle: Vec<String> = path[pos..].iter().map(|s| s.to_string()).collect();
                cycle.push(next.to_string());
                return Some(cycle);
            }
            0 => {
                color.insert(next, 1);
                stack.push((next, 0));
                path.push(next);
            }
            _ => {}
        }
    }
    None
}

/// Set of phrase ids reachable from `start` (including `start`).
fn reachable_from<'a>(adj: &BTreeMap<&'a str, Vec<&'a str>>, start: &'a str) -> HashSet<&'a str> {
    let mut seen: HashSet<&str> = HashSet::new();
    let mut stack: Vec<&str> = vec![start];
    while let Some(node) = stack.pop() {
        if !seen.insert(node) {
            continue;
        }
        if let Some(neighbors) = adj.get(node) {
            for n in neighbors {
                if !seen.contains(n) {
                    stack.push(n);
                }
            }
        }
    }
    seen
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ltx_dialogs_list_is_parsed() {
        let dir = std::env::temp_dir().join(format!("gwe-dialogs-ltx-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let ltx = dir.join("system.ltx");
        fs::write(
            &ltx,
            "; comment\n[dialogs]\nfiles = dialogs, dialogs_bar\n\n[other]\nfiles = x\n",
        )
        .unwrap();
        let files = ltx_section_key(&ltx, "dialogs", "files").unwrap();
        assert_eq!(files, vec!["dialogs", "dialogs_bar"]);
        assert_eq!(ltx_section_key(&ltx, "missing", "files"), None);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn include_extraction() {
        let text = "\n#include \"gameplay\\character_dialogs.xml\"\n#include \"gameplay\\character_criticals_4.xml\"\n";
        let incs = extract_includes(text);
        assert_eq!(incs.len(), 2);
        assert_eq!(incs[0], "gameplay\\character_dialogs.xml");
    }

    #[test]
    fn cycle_detection_finds_and_handles_cycles() {
        let mut adj: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
        adj.insert("0", vec!["1"]);
        adj.insert("1", vec!["2"]);
        adj.insert("2", vec!["1"]);
        let cycle = find_cycle(&adj, "0").unwrap();
        assert_eq!(cycle.first(), cycle.last());
        assert!(cycle.contains(&"1".to_string()));
        assert!(cycle.contains(&"2".to_string()));

        let mut acyclic: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
        acyclic.insert("0", vec!["1", "2"]);
        acyclic.insert("1", vec!["2"]);
        acyclic.insert("2", vec![]);
        assert!(find_cycle(&acyclic, "0").is_none());
        let reach = reachable_from(&acyclic, "0");
        assert_eq!(reach.len(), 3);
    }
}
