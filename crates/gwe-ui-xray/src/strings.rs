//! X-Ray string table (`gamedata/configs/text/<lang>/*.xml`).
//!
//! Rule from `CStringTable::translate`: a text value is looked up by exact id;
//! if it is not in the table it is rendered as-is (literal).  We also record
//! which values were unresolved so the layout can warn about likely typos.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

use crate::xml::UiDocument;

#[derive(Clone, Debug, Default)]
pub struct StringTable {
    pub language: String,
    entries: HashMap<String, String>,
    pub files_loaded: usize,
    pub strings_loaded: usize,
    pub duplicates: usize,
    /// Number of entries added from the fallback language table.
    pub fallback_added: usize,
    pub warnings: Vec<String>,
}

impl StringTable {
    pub fn empty(language: &str) -> Self {
        Self {
            language: language.to_string(),
            ..Self::default()
        }
    }

    /// Load `configs/text/<lang>/*.xml` (root may be the game dir, the
    /// `gamedata` dir, or the text dir itself).
    pub fn load(root: &Path, lang: &str) -> Self {
        let gamedata = crate::normalize_gamedata_root(root);
        let mut table = StringTable::empty(lang);
        let Some(dir) = find_text_dir(&gamedata, lang) else {
            table
                .warnings
                .push(format!("text directory not found for language '{lang}'"));
            return table;
        };
        table.load_dir(&dir);
        table
    }

    /// One lookup policy for XML layouts, Lua screens and host-side dialogs.
    pub fn load_ui(root: &Path, lang: &str) -> Self {
        if lang == "eng" {
            Self::load(root, lang)
        } else {
            Self::load_with_fallback(root, lang, "eng")
        }
    }

    /// Load `lang` and fill missing ids from `fallback_lang` (X-Ray loads
    /// fallback languages for untranslated strings).
    pub fn load_with_fallback(root: &Path, lang: &str, fallback_lang: &str) -> Self {
        let mut table = Self::load(root, lang);
        // The small German and Polish game packs omit native menu actions.
        // Installed translations always win over the bundled supplement.
        if fallback_lang == "eng" && matches!(lang, "ger" | "pol") {
            for (id, ger, pol) in [
                ("ui_mm_save_game", "Spiel speichern", "Zapisz grę"),
                ("ui_mm_load_game", "Spiel laden", "Wczytaj grę"),
                ("ui_mm_save", "Speichern", "Zapisz"),
                ("ui_mm_delete", "Löschen", "Usuń"),
                ("ui_mm_cancel", "Abbrechen", "Anuluj"),
                ("gw_evo_ui_close", "Schließen", "Zamknij"),
                ("gw_evo_ui_confirm", "Bestätigen", "Potwierdź"),
                ("ui_mm_delete_existing_file_q", "Datei wirklich löschen?", "Czy na pewno usunąć plik?"),
            ] {
                if table.resolve(id).is_none() {
                    table.insert(id, if lang == "ger" { ger } else { pol });
                }
            }
        }
        let fallback = Self::load(root, fallback_lang);
        let mut added = 0usize;
        for (id, value) in fallback.entries {
            if !table.entries.contains_key(&id) {
                table.entries.insert(id, value);
                added += 1;
            }
        }
        table.fallback_added = added;
        table
    }

    /// Load all `*.xml` in an explicit directory.
    pub fn load_dir(&mut self, dir: &Path) {
        let mut files: Vec<PathBuf> = match fs::read_dir(dir) {
            Ok(rd) => rd
                .filter_map(|e| e.ok().map(|e| e.path()))
                .filter(|p| {
                    p.is_file()
                        && p.extension()
                            .and_then(|e| e.to_str())
                            .map(|e| e.eq_ignore_ascii_case("xml"))
                            .unwrap_or(false)
                })
                .collect(),
            Err(e) => {
                self.warnings
                    .push(format!("cannot read text dir {}: {e}", dir.display()));
                return;
            }
        };
        files.sort();
        for path in files {
            let doc = UiDocument::parse_file(&path);
            self.files_loaded += 1;
            for err in &doc.errors {
                self.warnings.push(format!("string table: {err}"));
            }
            for root in &doc.roots {
                if root.tag != "string_table" && root.tag != "strings" {
                    // Some GW tables have an extra wrapper or no wrapper.
                    collect_strings_recursive(root, self);
                } else {
                    collect_strings_recursive(root, self);
                }
            }
        }
    }

    /// Insert a single entry (mostly useful for tests / runtime overrides).
    pub fn insert(&mut self, id: impl Into<String>, value: impl Into<String>) {
        let id = id.into();
        if self.entries.insert(id, value.into()).is_some() {
            self.duplicates += 1;
        } else {
            self.strings_loaded += 1;
        }
    }

    pub fn resolve(&self, id: &str) -> Option<&str> {
        self.entries.get(id).map(String::as_str)
    }

    /// X-Ray `translate`: return the table value or the input unchanged.
    pub fn translate<'a>(&'a self, text: &'a str) -> &'a str {
        self.resolve(text).unwrap_or(text)
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// All ids (sorted) - used by tests/bench diagnostics.
    pub fn ids(&self) -> Vec<&str> {
        let mut v: Vec<&str> = self.entries.keys().map(String::as_str).collect();
        v.sort_unstable();
        v
    }
}

fn collect_strings_recursive(node: &crate::xml::UiNode, table: &mut StringTable) {
    if node.tag == "string" {
        if let Some(id) = node.attr("id") {
            let text = node
                .child("text")
                .map(|t| t.text.clone())
                .unwrap_or_else(|| node.text.clone());
            if table.entries.insert(id.to_string(), text).is_some() {
                table.duplicates += 1;
            } else {
                table.strings_loaded += 1;
            }
        }
    }
    for child in &node.children {
        collect_strings_recursive(child, table);
    }
}

pub fn find_text_dir(gamedata: &Path, lang: &str) -> Option<PathBuf> {
    let candidates = [
        gamedata.join("configs").join("text").join(lang),
        gamedata.join("text").join(lang),
        gamedata.join(lang),
    ];
    candidates.into_iter().find(|p| p.is_dir())
}
