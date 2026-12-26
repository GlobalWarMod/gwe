//! Tests for the `gwe-assets` LTX writer and line-preserving editor (plan 50 §4).
//!
//! Real-data tests read the GlobalWar configs of this repository
//! (`<repo>/GlobalWar/gamedata/configs`) or the test tree at
//! `D:\Games\GlobalWarRust` when present; they only ever touch files in
//! memory (writes go to a temporary `appdata` overlay) and are skipped on
//! machines without the data.

use std::fs;
use std::path::{Path, PathBuf};

use gwe_assets::{
    decode_text, AppDataTarget, AssetRoot, LtxDocument, LtxEditError, LtxEditor, LtxEncoding,
    LtxFile, LtxLineEnding, LtxTextStyle, LtxWriteError, LtxWriteTarget, MemorySink,
};

const DATA_INSTALL: &str = r"D:\Games\GlobalWarRust";

fn repo_configs() -> Option<PathBuf> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../GlobalWar/gamedata/configs");
    root.is_dir().then(|| root.canonicalize().unwrap_or(root))
}

fn data_configs() -> Option<PathBuf> {
    let p = Path::new(DATA_INSTALL).join("gamedata/configs");
    p.is_dir().then_some(p)
}

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "gwe_assets_ltx_{}_{}_{}",
        tag,
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir_all(&dir).unwrap();
    dir
}

/// Sections of a parsed document as comparable tuples.
fn snapshot(doc: &LtxDocument) -> Vec<(String, Vec<String>, Vec<(String, String)>)> {
    doc.sections()
        .iter()
        .map(|s| (s.name.clone(), s.base.clone(), s.items().to_vec()))
        .collect()
}

fn lf() -> LtxTextStyle {
    LtxTextStyle::new().with_line_ending(LtxLineEnding::Lf)
}

// ---------------------------------------------------------------------------
// Round trip: bytes, semantics, comments, order
// ---------------------------------------------------------------------------

#[test]
fn round_trip_synthetic_is_byte_identical() {
    let text = "\u{FEFF}; header comment\r\n[Section_One] ; trailing\r\nKey_A = value_a\r\n\
                key_b = \"spaced ; not a comment\" ; real comment\r\n// full line comment\r\n\
                list = a, b, c\r\nempty =\r\nflag_only\r\n\r\n[second]:section_one\r\n\
                Key_A = overridden\r\nown = 1\r\n";
    let editor = LtxEditor::from_bytes(text.as_bytes());
    // BOM is reported in the style, not kept in the text.
    assert_eq!(editor.style().encoding, LtxEncoding::Utf8Bom);
    assert_eq!(editor.style().line_ending, LtxLineEnding::CrLf);
    assert_eq!(editor.to_bytes(), text.as_bytes());

    // The parsed view equals a direct parse of the same text.
    let direct = LtxDocument::parse(text);
    assert_eq!(snapshot(editor.document()), snapshot(&direct));
    assert_eq!(editor.get("section_one", "Key_A"), Some("value_a"));
    assert_eq!(editor.get("second", "Key_A"), Some("overridden"));
    assert_eq!(editor.get("second", "list"), Some("a,b,c"), "inherited");
    assert!(!editor.is_dirty());
}

#[test]
fn round_trip_keeps_includes_and_base_headers() {
    let text = "#include \"misc/a.ltx\"\n#include \"misc/b.ltx\"\n\n[one]\nk = 1\n\n[two]:one\nk = 2\n";
    let mut editor = LtxEditor::parse(text);
    assert_eq!(editor.to_text(), text);
    assert_eq!(editor.document().includes(), &["misc/a.ltx", "misc/b.ltx"]);
    assert_eq!(editor.section("two").unwrap().base, vec!["one"]);

    editor.set_value("two", "k", "3").unwrap();
    assert_eq!(
        editor.to_text(),
        "#include \"misc/a.ltx\"\n#include \"misc/b.ltx\"\n\n[one]\nk = 1\n\n[two]:one\nk = 3\n"
    );
    // Adding a key to [two] keeps the header and the includes untouched.
    editor.set_value("two", "new", "x").unwrap();
    let text = editor.to_text();
    assert!(text.starts_with("#include \"misc/a.ltx\"\n#include \"misc/b.ltx\"\n\n[one]\nk = 1\n\n[two]:one\nk = 3\nnew = x\n"));
    assert_eq!(editor.get("two", "k"), Some("3"));
    assert_eq!(editor.get("two", "new"), Some("x"));
}

// ---------------------------------------------------------------------------
// Editing operations
// ---------------------------------------------------------------------------

#[test]
fn set_value_remove_line_truncate_and_section_iteration() {
    let text = "; top\n[alpha]\n        a = 1\n        b = 2\n\n[beta]:alpha\n        c = 3\n";
    let mut editor = LtxEditor::parse(text);
    assert_eq!(editor.section_count(), 2);
    let mut names = Vec::new();
    editor.section_for_each(|n| names.push(n.to_owned()));
    assert_eq!(names, vec!["alpha", "beta"]);
    assert_eq!(editor.section_names().collect::<Vec<_>>(), vec!["alpha", "beta"]);
    assert!(editor.contains_line("alpha", "a"));
    assert!(editor.contains_line("beta", "a"), "inherited key");
    assert!(!editor.contains_line("alpha", "zzz"));
    assert_eq!(editor.line_count("alpha"), 2);
    assert_eq!(editor.line_at("alpha", 0), Some(("a", "1")));
    assert_eq!(editor.line_at("alpha", 5), None);

    // Replace keeps the 8-space indent and the key spelling.
    editor.set_value("alpha", "b", "20").unwrap();
    assert_eq!(editor.get("alpha", "b"), Some("20"));
    assert!(editor.to_text().contains("\n        b = 20\n"));

    // A key that only exists through inheritance is written into the section.
    editor.set_value("beta", "a", "9").unwrap();
    assert_eq!(editor.get("beta", "a"), Some("9"));
    assert_eq!(editor.get("alpha", "a"), Some("1"), "base section untouched");

    // remove_line drops the line only.
    assert!(editor.remove_line("beta", "c").unwrap());
    assert!(!editor.remove_line("beta", "c").unwrap());
    assert!(!editor.contains_line("beta", "c"));

    // truncate_section keeps the header, drops the keys.
    assert!(editor.truncate_section("alpha").unwrap());
    assert!(editor.contains_section("alpha"));
    assert_eq!(editor.line_count("alpha"), 0);
    assert!(!editor.truncate_section("missing").unwrap());

    // remove_section drops header and body.
    assert!(editor.remove_section("beta").unwrap());
    assert!(!editor.contains_section("beta"));
    assert!(!editor.remove_section("beta").unwrap());
    assert!(editor.to_text().starts_with("; top\n[alpha]\n"));
}

#[test]
fn new_sections_and_keys_are_created() {
    let mut editor = LtxEditor::empty(lf());
    assert_eq!(editor.to_text(), "");
    editor.set_value("fresh", "key", "value").unwrap();
    assert_eq!(editor.to_text(), "[fresh]\nkey = value\n");
    assert_eq!(editor.get("fresh", "key"), Some("value"));

    assert!(editor.add_section("empty").unwrap());
    assert!(!editor.add_section("empty").unwrap());
    assert!(editor.insert_section("child", &["fresh", "missing"]).unwrap());
    assert!(!editor.insert_section("child", &[]).unwrap());
    let text = editor.to_text();
    assert!(text.contains("[child]:fresh,missing\n"), "{text}");
    assert_eq!(editor.section("child").unwrap().base, vec!["fresh", "missing"]);

    // set_section_base rewrites the header in place.
    assert!(editor.set_section_base("child", &["fresh"]).unwrap());
    assert!(editor.to_text().contains("[child]:fresh\n"));
    assert!(editor.set_section_base("child", &[]).unwrap());
    assert!(editor.to_text().contains("[child]\n"));
    assert!(!editor.set_section_base("nope", &["x"]).unwrap());

    // A full rebuild of the document keeps every section and value.
    let rebuilt = LtxDocument::parse(&editor.to_text());
    assert_eq!(rebuilt.get("fresh", "key"), Some("value"));
    assert_eq!(rebuilt.section("child").unwrap().base, Vec::<String>::new());
}

#[test]
fn value_edits_preserve_trailing_comment_and_multiline_spans() {
    let text = "[s]\nk = 1 ; keep me\nml = \"line one\nline two\"\nafter = ok\n";
    let mut editor = LtxEditor::parse(text);
    assert_eq!(editor.get("s", "ml"), Some("\"line one\r\nline two\""));

    editor.set_value("s", "k", "2").unwrap();
    assert!(editor.to_text().contains("k = 2 ; keep me\n"));

    // Replacing a multi-line value drops its continuation lines.
    editor.set_value("s", "ml", "single").unwrap();
    assert_eq!(editor.get("s", "ml"), Some("single"));
    assert_eq!(editor.get("s", "after"), Some("ok"));
    assert_eq!(editor.to_text(), "[s]\nk = 2 ; keep me\nml = single\nafter = ok\n");

    // A new comment replaces the old one; an empty comment means "none".
    editor.set_value_with_comment("s", "k", "3", Some("fresh")).unwrap();
    assert!(editor.to_text().contains("k = 3 ; fresh\n"));
    editor.set_value_with_comment("s", "k", "4", Some("")).unwrap();
    assert!(editor.to_text().contains("k = 4\n"));
}

#[test]
fn truncate_all_empties_the_document_and_invalid_input_is_rejected() {
    let mut editor = LtxEditor::parse("[a]\nk = v\n\n[b]\nz = 1\n");
    editor.truncate_all().unwrap();
    assert_eq!(editor.to_text(), "");
    assert!(editor.document().is_empty());
    assert_eq!(editor.style().line_ending, LtxLineEnding::Lf);

    let mut editor = LtxEditor::parse("[s]\nk = v\n");
    assert!(matches!(editor.set_value("", "k", "v"), Err(LtxEditError::InvalidSection(_))));
    assert!(matches!(editor.set_value("a]b", "k", "v"), Err(LtxEditError::InvalidSection(_))));
    assert!(matches!(editor.set_value("s", "", "v"), Err(LtxEditError::InvalidKey(_))));
    assert!(matches!(editor.set_value("s", "a=b", "v"), Err(LtxEditError::InvalidKey(_))));
    assert!(matches!(editor.set_value("s", "k", "a\nb"), Err(LtxEditError::InvalidValue(_))));
    assert!(matches!(
        editor.set_value_with_comment("s", "k", "v", Some("a\r\nb")),
        Err(LtxEditError::InvalidComment(_))
    ));
    assert_eq!(editor.to_text(), "[s]\nk = v\n", "rejected edits change nothing");
}

#[test]
fn readonly_blocks_edits_but_not_saves() {
    let mut editor = LtxEditor::parse("[s]\nk = v\n");
    editor.set_readonly(true);
    assert!(editor.is_readonly());
    assert_eq!(editor.set_value("s", "k", "x"), Err(LtxEditError::ReadOnly));
    assert_eq!(editor.remove_line("s", "k"), Err(LtxEditError::ReadOnly));
    assert_eq!(editor.truncate_section("s"), Err(LtxEditError::ReadOnly));
    assert_eq!(editor.remove_section("s"), Err(LtxEditError::ReadOnly));
    assert_eq!(editor.truncate_all(), Err(LtxEditError::ReadOnly));
    assert_eq!(editor.add_section("t"), Err(LtxEditError::ReadOnly));
    assert_eq!(editor.insert_section("t", &[]), Err(LtxEditError::ReadOnly));
    assert_eq!(editor.set_section_base("s", &[]), Err(LtxEditError::ReadOnly));

    // save_as is allowed on a read-only document (like CInifile::save_as).
    let sink = MemorySink::new();
    editor.save(&sink, "configs/ro.ltx").unwrap();
    assert_eq!(sink.get_text("configs/ro.ltx").as_deref(), Some("[s]\nk = v\n"));

    editor.set_readonly(false);
    editor.set_value("s", "k", "w").unwrap();
    assert_eq!(editor.get("s", "k"), Some("w"));
}

// ---------------------------------------------------------------------------
// Encodings and line endings
// ---------------------------------------------------------------------------

#[test]
fn utf8_cp1251_bom_and_line_endings_round_trip() {
    // CP1251 bytes: "ключ" = EA EB FE F7, "значение" = E7 ED E0 F7 E5 ED E8 E5.
    let raw = b"[s]\r\n\xEA\xEB\xFE\xF7 = \xE7\xED\xE0\xF7\xE5\xED\xE8\xE5\r\n";
    let mut editor = LtxEditor::from_bytes(raw);
    assert_eq!(editor.style().encoding, LtxEncoding::Cp1251);
    assert_eq!(editor.style().line_ending, LtxLineEnding::CrLf);
    assert_eq!(editor.to_bytes(), raw.to_vec(), "untouched CP1251 is byte-identical");
    let key = decode_text(&raw[5..9]).to_owned();
    let value = decode_text(&raw[12..20]).to_owned();
    assert_eq!(editor.get("s", &key), Some(value.as_str()));

    // Editing a CP1251 document keeps the encoding.
    editor.set_value("s", &key, &value).unwrap();
    assert_eq!(editor.to_bytes(), raw.to_vec());
    // New Cyrillic text is encoded through the CP1251 table.
    editor.set_value("s", "k", "Привет").unwrap();
    let bytes = editor.to_bytes();
    assert!(bytes.windows(6).any(|w| w == [0xCF, 0xF0, 0xE8, 0xE2, 0xE5, 0xF2]), "Привет in CP1251");

    // UTF-8 with BOM keeps its BOM; LF stays LF.
    let bom = "\u{FEFF}[s]\nk = v\n";
    let mut editor = LtxEditor::from_bytes(bom.as_bytes());
    assert_eq!(editor.style().encoding, LtxEncoding::Utf8Bom);
    editor.set_value("s", "k", "ж").unwrap();
    let bytes = editor.to_bytes();
    assert_eq!(&bytes[..3], &[0xEF, 0xBB, 0xBF]);
    assert_eq!(String::from_utf8(bytes[3..].to_vec()).unwrap(), "[s]\nk = ж\n");

    // The style can be overridden explicitly.
    let mut editor = LtxEditor::parse("[s]\nk = v\n");
    editor.set_style(LtxTextStyle::new().with_line_ending(LtxLineEnding::CrLf));
    assert_eq!(editor.to_bytes(), b"[s]\r\nk = v\r\n".to_vec());
}

// ---------------------------------------------------------------------------
// Write targets: paths, limits, atomicity, appdata overlay
// ---------------------------------------------------------------------------

#[test]
fn write_targets_reject_escapes_absolute_paths_and_oversized_documents() {
    let sink = MemorySink::new();
    for bad in ["../x.ltx", "configs/../../x.ltx", "C:/Windows/x.ltx", "/etc/x.ltx", "", "a\0b.ltx"] {
        let err = sink.write(bad, b"[s]\n").unwrap_err();
        assert!(matches!(err, LtxWriteError::InvalidPath { .. }), "{bad}: {err}");
    }
    assert!(sink.is_empty());

    let overlay = temp_dir("overlay");
    let target = AppDataTarget::new(&overlay).unwrap();
    for bad in [
        "$game_config$/x.ltx",
        "$game_data$/x.ltx",
        "$addon$/addon/x.ltx",
        "gamedata/configs/x.ltx",
        "../outside.ltx",
        "C:/x.ltx",
        "$profile$/",
    ] {
        let err = target.write(bad, b"[s]\n").unwrap_err();
        assert!(matches!(err, LtxWriteError::InvalidPath { .. }), "{bad}: {err}");
    }
    // A gamedata directory is never accepted as an overlay root.
    assert!(matches!(
        AppDataTarget::new(overlay.join("gamedata")),
        Err(LtxWriteError::InvalidPath { .. })
    ));
    // Nothing was written outside the overlay root.
    assert!(!overlay.join("outside.ltx").exists());
    assert!(!overlay.join("gamedata").exists());
    let _ = fs::remove_dir_all(&overlay);

    // Size limit is enforced before any I/O.
    let big = vec![b'a'; gwe_assets::MAX_LTX_WRITE_BYTES + 1];
    assert!(matches!(sink.write("configs/big.ltx", &big), Err(LtxWriteError::TooLarge { .. })));
    assert!(sink.is_empty());
}

#[test]
fn appdata_target_writes_atomically_inside_the_overlay() {
    let overlay = temp_dir("appdata");
    let target = AppDataTarget::new(&overlay).unwrap();
    assert_eq!(target.label(), format!("appdata:{}", overlay.display()));

    let mut editor = LtxEditor::parse("[s]\nk = v\n");
    editor.set_value("s", "k", "1").unwrap();
    editor.save(&target, "configs/overlay.ltx").unwrap();
    let path = overlay.join("configs/overlay.ltx");
    assert_eq!(fs::read_to_string(&path).unwrap(), "[s]\nk = 1\n");

    // A second save replaces the file and leaves no temporary file behind.
    editor.set_value("s", "k", "2").unwrap();
    editor.save(&target, "configs/overlay.ltx").unwrap();
    assert_eq!(fs::read_to_string(&path).unwrap(), "[s]\nk = 2\n");
    let leftovers: Vec<String> = fs::read_dir(overlay.join("configs"))
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.contains(".tmp-"))
        .collect();
    assert!(leftovers.is_empty(), "temp files left: {leftovers:?}");

    // `$profile$` maps to the overlay root, `$addon_data$` to addons/<id>.
    editor.save(&target, "$profile$/configs/p.ltx").unwrap();
    assert!(overlay.join("configs/p.ltx").is_file());
    editor.save(&target, "$addon_data$/my_addon/data.ltx").unwrap();
    assert!(overlay.join("addons/my_addon/data.ltx").is_file());
    let _ = fs::remove_dir_all(&overlay);
}

#[test]
fn ltx_file_reads_edits_and_saves() {
    let base = temp_dir("file");
    let gd = base.join("gamedata/configs");
    fs::create_dir_all(&gd).unwrap();
    fs::write(
        gd.join("sample.ltx"),
        "[s]\r\n; comment\r\nk = old\r\nother = keep\r\n",
    )
    .unwrap();
    let root = AssetRoot::open(&base).unwrap();
    let mut file = LtxFile::read(&root, "configs/sample.ltx").unwrap();
    assert_eq!(file.path(), "configs/sample.ltx");
    assert_eq!(file.editor().get("s", "k"), Some("old"));
    file.editor_mut().set_value("s", "k", "new").unwrap();
    file.editor_mut().set_value("s2", "fresh", "1").unwrap();

    let sink = MemorySink::new();
    file.save(&sink).unwrap();
    let written = sink.get_text("configs/sample.ltx").unwrap();
    assert_eq!(written, "[s]\r\n; comment\r\nk = new\r\nother = keep\r\n\r\n[s2]\r\nfresh = 1\r\n");
    let reparsed = LtxDocument::parse(&written);
    assert_eq!(reparsed.get("s", "k"), Some("new"));
    assert_eq!(reparsed.get("s", "other"), Some("keep"));
    assert_eq!(reparsed.get("s2", "fresh"), Some("1"));

    // save_as writes under another path; with_path rebinds the handle.
    file.save_as(&sink, "configs/copy.ltx").unwrap();
    assert!(sink.contains("configs/copy.ltx"));
    assert_eq!(file.with_path("configs/copy.ltx").path(), "configs/copy.ltx");

    // The original file on disk is untouched: saves never go into gamedata.
    let on_disk = fs::read_to_string(gd.join("sample.ltx")).unwrap();
    assert!(on_disk.contains("k = old"));
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn large_document_round_trip_and_single_edit() {
    let mut text = String::new();
    for s in 0..2000 {
        text.push_str(&format!("[section_{s}]\n"));
        for k in 0..5 {
            text.push_str(&format!("        key_{k} = value_{s}_{k}\n"));
        }
        text.push('\n');
    }
    let editor = LtxEditor::parse(&text);
    assert_eq!(editor.section_count(), 2000);
    assert_eq!(editor.to_text(), text, "large file round-trips byte-for-byte");

    let mut editor = LtxEditor::parse(&text);
    editor.set_value("section_1999", "key_4", "changed").unwrap();
    assert_eq!(editor.get("section_1999", "key_4"), Some("changed"));
    assert_eq!(editor.get("section_0", "key_0"), Some("value_0_0"));
    let edited = editor.to_text();
    let lines: Vec<&str> = edited.lines().collect();
    let orig: Vec<&str> = text.lines().collect();
    assert_eq!(lines.len(), orig.len(), "no line was added or removed");
    let changed: Vec<usize> = (0..lines.len()).filter(|&i| lines[i] != orig[i]).collect();
    assert_eq!(changed.len(), 1, "exactly one line changed");
    assert_eq!(lines[changed[0]], "        key_4 = changed");
}

// ---------------------------------------------------------------------------
// Real GW configs (read-only, edits in memory)
// ---------------------------------------------------------------------------

/// Whether `section` inherits (directly or transitively) from `base`.
fn inherits_from(doc: &LtxDocument, section: &str, base: &str) -> bool {
    match doc.section(section) {
        Some(sec) => sec
            .base
            .iter()
            .any(|b| b == base || inherits_from(doc, b, base)),
        None => false,
    }
}

fn check_real_config(dir: &Path, relative: &str, section: &str, key: &str) {
    let path = dir.join(relative);
    let bytes = fs::read(&path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
    let mut editor = LtxEditor::from_bytes(&bytes);
    assert_eq!(
        editor.to_bytes(),
        bytes,
        "{relative}: untouched round trip must be byte-identical"
    );

    // The parsed view equals a direct parse of the same bytes.
    let direct = LtxDocument::parse(&decode_text(&bytes));
    assert_eq!(snapshot(editor.document()), snapshot(&direct), "{relative}");
    let old = editor
        .get(section, key)
        .unwrap_or_else(|| panic!("{relative}: [{section}] {key} not found"))
        .to_owned();
    let line_count = editor.to_text().lines().count();

    // Edit in memory only: one value changes, everything else stays.
    let new_value = format!("{old}_edited");
    editor.set_value(section, key, &new_value).unwrap();
    assert_eq!(editor.get(section, key), Some(new_value.as_str()));
    assert_eq!(editor.to_text().lines().count(), line_count, "{relative}: line count");

    let reparsed = LtxDocument::parse(&editor.to_text());
    assert_eq!(reparsed.get(section, key), Some(new_value.as_str()));
    assert_eq!(reparsed.len(), direct.len(), "{relative}: section count");
    assert_eq!(reparsed.item_count(), direct.item_count(), "{relative}: item count");
    // Every other key of the document is unchanged. Keys inherited from the
    // edited section (`[section]:base`) follow it, as they do in the engine.
    for sec in direct.sections() {
        for (k, v) in sec.items() {
            if k == key && (sec.name == section || inherits_from(&direct, &sec.name, section)) {
                continue;
            }
            assert_eq!(
                reparsed.get(&sec.name, k),
                Some(v.as_str()),
                "{relative}: [{}.{}] changed",
                sec.name,
                k
            );
        }
    }

    // Encoding / line ending of the file were detected.
    assert_eq!(editor.style().line_ending, LtxLineEnding::CrLf, "{relative}");
    assert!(matches!(
        editor.style().encoding,
        LtxEncoding::Utf8 | LtxEncoding::Utf8Bom | LtxEncoding::Cp1251
    ));

    // Saving goes to the memory sink, never back into the config tree.
    let sink = MemorySink::new();
    editor.save(&sink, relative).unwrap();
    assert_eq!(sink.get(relative).unwrap().len(), editor.to_bytes().len());
    assert_eq!(fs::read(&path).unwrap(), bytes, "{relative}: file on disk unchanged");
}
#[test]
fn real_gw_configs_round_trip_and_edit() {
    let Some(dir) = repo_configs() else {
        eprintln!("skip: GlobalWar/gamedata/configs not present");
        return;
    };
    // 358 KiB, 7k lines, UTF-8 CRLF, aligned `key<pad>= value` (faction editor config).
    check_real_config(&dir, "faction_editor_config.ltx", "alfa", "power");
    // 60 KiB options config.
    check_real_config(&dir, "axr_options.ltx", "character_creation", "gw_command_faction");
    // Font config with Cyrillic comments (UTF-8, CRLF).
    check_real_config(&dir, "fonts.ltx", "font_default", "size");
}

#[test]
fn real_gw_configs_cp1251_and_bom_files() {
    let Some(dir) = repo_configs() else {
        eprintln!("skip: GlobalWar/gamedata/configs not present");
        return;
    };
    // CP1251 file (invalid UTF-8): bytes round-trip exactly.
    let cp1251 = dir.join("misc/trade/trade_zat_vnz.ltx");
    if cp1251.is_file() {
        let bytes = fs::read(&cp1251).unwrap();
        assert!(std::str::from_utf8(&bytes).is_err(), "expected a CP1251 file");
        let editor = LtxEditor::from_bytes(&bytes);
        assert_eq!(editor.style().encoding, LtxEncoding::Cp1251);
        assert_eq!(editor.to_bytes(), bytes);
        assert!(editor.section_count() > 0);
    } else {
        eprintln!("skip: {} not present", cp1251.display());
    }

    // UTF-8 with BOM.
    let bom = dir.join("plugins/xr_sound.ltx");
    if bom.is_file() {
        let bytes = fs::read(&bom).unwrap();
        let editor = LtxEditor::from_bytes(&bytes);
        assert_eq!(editor.style().encoding, LtxEncoding::Utf8Bom);
        assert_eq!(editor.to_bytes(), bytes);
    } else {
        eprintln!("skip: {} not present", bom.display());
    }
}

/// Walk the GW configs tree and round-trip every `.ltx` file: each one must
/// come back byte-identical (encoding, BOM, line endings, comments, includes
/// and `:base` headers included).
#[test]
fn real_gw_configs_bulk_round_trip() {
    fn collect(dir: &Path, out: &mut Vec<PathBuf>) {
        let Ok(rd) = fs::read_dir(dir) else {
            return;
        };
        for entry in rd.flatten() {
            let path = entry.path();
            if path.is_dir() {
                collect(&path, out);
            } else if path
                .extension()
                .and_then(|e| e.to_str())
                .map(|e| e.eq_ignore_ascii_case("ltx"))
                .unwrap_or(false)
            {
                out.push(path);
            }
        }
    }
    let Some(dir) = repo_configs() else {
        eprintln!("skip: GlobalWar/gamedata/configs not present");
        return;
    };
    let mut files = Vec::new();
    collect(&dir, &mut files);
    files.sort();
    assert!(files.len() > 100, "expected the GW config tree, got {}", files.len());
    let mut checked = 0usize;
    let mut bytes_total = 0usize;
    for path in files {
        let meta = match fs::metadata(&path) {
            Ok(m) => m,
            Err(_) => continue,
        };
        if meta.len() > 4 * 1024 * 1024 {
            continue;
        }
        let bytes = fs::read(&path).unwrap();
        let editor = LtxEditor::from_bytes(&bytes);
        assert_eq!(
            editor.to_bytes(),
            bytes,
            "round trip changed {}",
            path.display()
        );
        bytes_total += bytes.len();
        checked += 1;
    }
    assert!(checked > 1000, "checked only {checked} files");
    eprintln!("round-tripped {checked} files, {bytes_total} bytes");
}

#[test]
fn real_test_tree_configs_round_trip() {
    let Some(dir) = data_configs() else {
        eprintln!("skip: {} not present", DATA_INSTALL);
        return;
    };
    check_real_config(&dir, "system.ltx", "smart_terrain", "class");
    check_real_config(&dir, "fonts.ltx", "font_default", "size");
}
