//! Integration tests for the `gwe-save-info` CLI: fixture files are built with
//! the `gwe-save` writer in the test itself, then inspected through the real
//! binary (text and `--json` output, exit codes, `--list`).

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};

use gwe_save::{SaveFile, SaveMetadata, Section};

static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_gwe-save-info")
}

fn temp_dir(tag: &str) -> PathBuf {
    let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "gwe_save_info_{}_{}_{}",
        tag,
        std::process::id(),
        seq
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn run(args: &[&str]) -> Output {
    Command::new(bin())
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .args(args)
        .output()
        .expect("gwe-save-info binary runs")
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn path_str(path: &Path) -> &str {
    path.to_str().expect("utf-8 path")
}

fn clean_metadata() -> SaveMetadata {
    SaveMetadata {
        slot: "quick".to_owned(),
        display_name: "Быстрое сохранение".to_owned(),
        level: "factory".to_owned(),
        fingerprint: [
            0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99, 0xAA, 0xBB, 0xCC, 0xDD, 0xEE,
            0xFF, 0x00,
        ],
        tick: 12_345,
        game_time_ms: 3_600_500,
        hours: 2.75,
        saved_at_ms: 1_766_000_000_123,
        engine_version: "gwe 0.1.0".to_owned(),
    }
}

/// `Lua` (required) + `Player` + `World/Sim`: canonical, all known, no warnings.
fn clean_save() -> SaveFile {
    let mut file = SaveFile::new(clean_metadata());
    file.set_section(Section::new("World/Sim", 1, vec![1, 2, 3, 4]))
        .unwrap();
    file.set_section(Section::new("Lua", 1, vec![9, 8, 7]).required())
        .unwrap();
    file.set_section(Section::new("Player", 1, Vec::new())).unwrap();
    file
}

fn write_save(dir: &Path, name: &str, file: &SaveFile) -> PathBuf {
    let path = dir.join(name);
    fs::write(&path, file.encode().unwrap()).unwrap();
    path
}

#[test]
fn valid_save_text_report() {
    let dir = temp_dir("text");
    let path = write_save(&dir, "quick.gwesave", &clean_save());
    let out = run(&[path_str(&path)]);
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    let text = stdout(&out);
    for needle in [
        "valid: yes",
        "header: magic=ok version=1 flags=0",
        "match=yes",
        "metadata:",
        "  slot: quick",
        "  display_name: Быстрое сохранение",
        "  level: factory",
        "  engine_version: gwe 0.1.0",
        "  fingerprint: 112233445566778899aabbccddeeff00",
        "  tick: 12345",
        "  game_time_ms: 3600500",
        "  hours: 2.75",
        "  saved_at_ms: 1766000000123 (2025-12-17T19:33:20.123Z)",
        "  created_at_ms: absent (v1 stores only saved_at_ms)",
        "size: 241 bytes",
        "sections: 3",
        "section: name=\"Lua\" version=1 flags=0x1 required=yes length=3 offset=0 known=yes known_version=1 version_matches=yes layout=canonical",
        "section: name=\"Player\" version=1 flags=0x0 required=no length=0 offset=3 known=yes known_version=1 version_matches=yes layout=canonical",
        "section: name=\"World/Sim\" version=1 flags=0x0 required=no length=4 offset=3 known=yes known_version=1 version_matches=yes layout=canonical",
        "payload: 7 bytes",
        "validation: OK (3 section(s), 7 payload byte(s))",
    ] {
        assert!(text.contains(needle), "missing {needle:?} in:\n{text}");
    }
    assert!(!text.contains("warning:"), "{text}");
    assert!(!text.contains("error:"), "{text}");
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn valid_save_json_report_is_a_deterministic_snapshot() {
    let dir = temp_dir("json");
    let path = write_save(&dir, "quick.gwesave", &clean_save());
    let first = run(&[path_str(&path), "--json"]);
    let second = run(&[path_str(&path), "--json"]);
    assert_eq!(first.status.code(), Some(0), "{}", stderr(&first));
    assert_eq!(second.status.code(), Some(0));
    let json = stdout(&first);
    assert_eq!(json, stdout(&second), "JSON output must be deterministic");

    // Normalize the only machine-dependent field (the path literal) and compare
    // the whole document with the expected snapshot.
    let escaped_path = format!("\"{}\"", path_str(&path).replace('\\', "\\\\"));
    let normalized = json.trim_end().replace(&escaped_path, "\"<file>\"");
    let expected = concat!(
        r#"{"ok":true,"path":"<file>","size":241,"valid":true,"error":null,"#,
        r#""header":{"magic_ok":true,"version":1,"flags":0,"supported_version":1},"#,
        r#""crc":{"stored":2958553541,"stored_hex":"0xb057f1c5","computed":2958553541,"#,
        r#""computed_hex":"0xb057f1c5","match":true},"#,
        r#""metadata":{"slot":"quick","display_name":"Быстрое сохранение","level":"factory","#,
        r#""engine_version":"gwe 0.1.0","fingerprint":"112233445566778899aabbccddeeff00","#,
        r#""tick":12345,"game_time_ms":3600500,"hours":2.75,"saved_at_ms":1766000000123,"#,
        r#""saved_at_utc":"2025-12-17T19:33:20.123Z","created_at_ms":null},"#,
        r#""payload_bytes":7,"section_count":3,"sections":["#,
        r#"{"name":"Lua","version":1,"flags":1,"required":true,"length":3,"offset":0,"known":true,"known_version":1,"version_matches":true,"layout":"canonical"},"#,
        r#"{"name":"Player","version":1,"flags":0,"required":false,"length":0,"offset":3,"known":true,"known_version":1,"version_matches":true,"layout":"canonical"},"#,
        r#"{"name":"World/Sim","version":1,"flags":0,"required":false,"length":4,"offset":3,"known":true,"known_version":1,"version_matches":true,"layout":"canonical"}],"#,
        r#""warnings":[],"validation":{"ok":true,"errors":[],"warnings":[]}}"#
    );
    assert_eq!(normalized, expected);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn unknown_section_and_version_mismatch_are_warnings_not_errors() {
    let dir = temp_dir("warn");
    let mut file = clean_save();
    file.set_section(Section::new("Future/Extra", 7, vec![5, 6]))
        .unwrap();
    file.set_section(Section::new("Player", 2, vec![0])).unwrap();
    let path = write_save(&dir, "warn.gwesave", &file);
    let out = run(&[path_str(&path)]);
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    let text = stdout(&out);
    assert!(
        text.contains("section: name=\"Future/Extra\" version=7 flags=0x0 required=no length=2 offset=0 known=no known_version=n/a version_matches=n/a layout=canonical"),
        "{text}"
    );
    assert!(
        text.contains("section: name=\"Player\" version=2 flags=0x0 required=no length=1 offset=5 known=yes known_version=1 version_matches=no layout=canonical"),
        "{text}"
    );
    assert!(
        text.contains("warning: unknown section `Future/Extra` (not a known application section)"),
        "{text}"
    );
    assert!(
        text.contains("warning: section `Player` has version 2 (this build knows 1)"),
        "{text}"
    );
    assert!(
        text.contains("validation: OK (4 section(s), 10 payload byte(s))"),
        "{text}"
    );

    let json = run(&[path_str(&path), "--json"]);
    assert_eq!(json.status.code(), Some(0));
    let json_text = stdout(&json);
    assert!(json_text.contains("\"ok\":true"), "{json_text}");
    assert!(
        json_text.contains("\"warnings\":[\"unknown section `Future/Extra` (not a known application section)\",\"section `Player` has version 2 (this build knows 1)\"]"),
        "{json_text}"
    );
    assert!(
        json_text.contains("\"validation\":{\"ok\":true,\"errors\":[],\"warnings\":["),
        "{json_text}"
    );
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn corrupt_crc_is_exit_1_with_a_readable_error() {
    let dir = temp_dir("crc");
    let path = write_save(&dir, "corrupt.gwesave", &clean_save());
    let mut bytes = fs::read(&path).unwrap();
    let index = bytes.len() - 6; // inside the payload
    bytes[index] ^= 0x01;
    fs::write(&path, &bytes).unwrap();

    let out = run(&[path_str(&path)]);
    assert_eq!(out.status.code(), Some(1), "{}", stderr(&out));
    let text = stdout(&out);
    assert!(text.contains("valid: no"), "{text}");
    assert!(text.contains("error: save checksum mismatch: file has 0xb057f1c5, computed 0xa94cc084"), "{text}");
    assert!(text.contains("crc: stored=0xb057f1c5 computed=0xa94cc084 match=no"), "{text}");
    assert!(text.contains("header: magic=ok version=1 flags=0"), "{text}");
    assert!(text.contains("validation: FAILED: save checksum mismatch"), "{text}");
    assert!(!text.contains("sections:"), "{text}");

    let json = run(&[path_str(&path), "--json"]);
    assert_eq!(json.status.code(), Some(1));
    let json_text = stdout(&json);
    assert!(json_text.contains("\"ok\":false,\"path\":"), "{json_text}");
    assert!(json_text.contains("\"valid\":false"), "{json_text}");
    assert!(json_text.contains("\"error\":\"save checksum mismatch: file has 0xb057f1c5, computed 0xa94cc084\""), "{json_text}");
    assert!(json_text.contains("\"crc\":{\"stored\":2958553541,\"stored_hex\":\"0xb057f1c5\",\"computed\":2840379524,\"computed_hex\":\"0xa94cc084\",\"match\":false}"), "{json_text}");
    assert!(json_text.contains("\"metadata\":null"), "{json_text}");
    assert!(json_text.contains("\"sections\":[],\"warnings\":[]"), "{json_text}");
    assert!(json_text.contains("\"validation\":{\"ok\":false,\"errors\":[\"save checksum mismatch"), "{json_text}");
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn truncated_header_garbage_and_tiny_files_are_exit_1() {
    let dir = temp_dir("broken");
    let full = clean_save().encode().unwrap();

    // Truncated inside the header: no header fields, but a typed parse error.
    let truncated = dir.join("truncated.gwesave");
    fs::write(&truncated, &full[..10]).unwrap();
    let out = run(&[path_str(&truncated)]);
    assert_eq!(out.status.code(), Some(1), "{}", stderr(&out));
    let text = stdout(&out);
    assert!(text.contains("valid: no"), "{text}");
    assert!(text.contains("header: absent (file is shorter than 16 bytes)"), "{text}");
    assert!(text.contains("error: truncated save data"), "{text}");
    assert!(text.contains("validation: FAILED: truncated save data"), "{text}");

    // Two bytes: neither header nor CRC can be read.
    let tiny = dir.join("tiny.gwesave");
    fs::write(&tiny, [0x47u8, 0x57]).unwrap();
    let out = run(&[path_str(&tiny)]);
    assert_eq!(out.status.code(), Some(1));
    let text = stdout(&out);
    assert!(text.contains("header: absent"), "{text}");
    assert!(text.contains("crc: absent (file is shorter than 4 bytes)"), "{text}");
    assert!(text.contains("size: 2 bytes"), "{text}");

    // Garbage with a valid length: bad magic, but the raw header is still shown.
    let garbage = dir.join("garbage.gwesave");
    fs::write(&garbage, b"not a save at all").unwrap();
    let out = run(&[path_str(&garbage)]);
    assert_eq!(out.status.code(), Some(1));
    let text = stdout(&out);
    assert!(text.contains("header: magic=bad"), "{text}");
    assert!(
        text.contains("error: not a GWE save (bad magic, expected GWESAVE\\0)"),
        "{text}"
    );
    assert!(text.contains("match=no"), "{text}");
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn missing_file_and_directory_are_clear_io_errors() {
    let dir = temp_dir("missing");
    let missing = dir.join("nope.gwesave");
    let out = run(&[path_str(&missing)]);
    assert_eq!(out.status.code(), Some(2), "{}", stderr(&out));
    assert!(stdout(&out).is_empty());
    let err = stderr(&out);
    assert!(err.starts_with("error: cannot read '"), "{err}");
    assert!(err.contains("nope.gwesave"), "{err}");

    // A directory is not a save file.
    let out = run(&[path_str(&dir)]);
    assert_eq!(out.status.code(), Some(2));
    assert!(stderr(&out).contains("is a directory, expected a .gwesave file"), "{}", stderr(&out));

    // A missing saves directory for --list.
    let out = run(&["--list", path_str(&dir.join("absent"))]);
    assert_eq!(out.status.code(), Some(2));
    assert!(stderr(&out).contains("error: cannot list '"), "{}", stderr(&out));
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn usage_help_and_unknown_options() {
    let help = run(&["--help"]);
    assert_eq!(help.status.code(), Some(0));
    assert!(stdout(&help).contains("usage: gwe-save-info <file.gwesave> [--json]"));
    assert!(stdout(&help).contains("--list <saves-dir>"));

    let none = run(&[]);
    assert_eq!(none.status.code(), Some(2));
    assert!(stderr(&none).contains("expected a save file or --list <saves-dir>"));

    let unknown = run(&["--frobnicate"]);
    assert_eq!(unknown.status.code(), Some(2));
    assert!(stderr(&unknown).contains("unknown option '--frobnicate'"));

    let two = run(&["a.gwesave", "b.gwesave"]);
    assert_eq!(two.status.code(), Some(2));
    assert!(stderr(&two).contains("unexpected argument 'b.gwesave'"));

    let list_missing = run(&["--list"]);
    assert_eq!(list_missing.status.code(), Some(2));
    assert!(stderr(&list_missing).contains("--list requires a saves directory"));

    let both = run(&["--list", "saves", "a.gwesave"]);
    assert_eq!(both.status.code(), Some(2));
    assert!(stderr(&both).contains("unexpected argument 'a.gwesave'"));
}

#[test]
fn list_reports_valid_and_corrupt_slots() {
    let dir = temp_dir("list");
    write_save(&dir, "good.gwesave", &clean_save());
    let mut bad = clean_save();
    bad.metadata.tick = 99;
    let bad_path = write_save(&dir, "broken.gwesave", &bad);
    let mut bytes = fs::read(&bad_path).unwrap();
    let last_payload = bytes.len() - 6; // last payload byte: CRC mismatch, structure intact
    bytes[last_payload] ^= 0x01;
    fs::write(&bad_path, &bytes).unwrap();
    // Ignored by the slot listing: a temp part file and a foreign extension.
    fs::write(dir.join(".good.gwesave.1.0.part"), b"junk").unwrap();
    fs::write(dir.join("notes.txt"), b"junk").unwrap();

    let out = run(&["--list", path_str(&dir)]);
    assert_eq!(out.status.code(), Some(1), "{}", stderr(&out));
    let text = stdout(&out);
    assert!(text.contains("slots: 2 (valid 1, invalid 1)"), "{text}");
    assert!(text.contains("slot: name=broken valid=no size=241 error=\"save checksum mismatch"), "{text}");
    assert!(
        text.contains("slot: name=good valid=yes size=241 level=factory tick=12345 hours=2.75 saved_at_ms=1766000000123 saved_at_utc=2025-12-17T19:33:20.123Z display_name=\"Быстрое сохранение\" engine_version=\"gwe 0.1.0\""),
        "{text}"
    );
    assert!(!text.contains("notes"), "{text}");
    assert!(!text.contains("part"), "{text}");

    let json = run(&["--list", path_str(&dir), "--json"]);
    assert_eq!(json.status.code(), Some(1));
    let json_text = stdout(&json);
    assert!(json_text.contains("\"ok\":false,\"dir\":"), "{json_text}");
    assert!(json_text.contains("\"count\":2,\"valid\":1,\"invalid\":1"), "{json_text}");
    assert!(json_text.contains("\"slot\":\"broken\",\"path\":"), "{json_text}");
    assert!(json_text.contains("\"metadata\":null"), "{json_text}");
    assert!(json_text.contains("\"slot\":\"good\",\"path\":"), "{json_text}");
    assert!(json_text.contains("\"tick\":12345"), "{json_text}");
    // Deterministic listing: the same call twice yields identical bytes.
    assert_eq!(json_text, stdout(&run(&["--list", path_str(&dir), "--json"])));

    // Repair the broken slot: everything is valid and the exit code is 0.
    write_save(&dir, "broken.gwesave", &bad);
    let clean = run(&["--list", path_str(&dir)]);
    assert_eq!(clean.status.code(), Some(0), "{}", stdout(&clean));
    let text = stdout(&clean);
    assert!(text.contains("slots: 2 (valid 2, invalid 0)"), "{text}");
    assert!(text.contains("slot: name=broken valid=yes"), "{text}");
    let json = run(&["--list", path_str(&dir), "--json"]);
    assert_eq!(json.status.code(), Some(0));
    assert!(stdout(&json).contains("\"ok\":true"), "{}", stdout(&json));

    // An empty saves directory lists as zero slots and still exits 0.
    let empty = temp_dir("empty");
    let out = run(&["--list", path_str(&empty)]);
    assert_eq!(out.status.code(), Some(0));
    assert!(stdout(&out).contains("slots: 0 (valid 0, invalid 0)"), "{}", stdout(&out));
    let _ = fs::remove_dir_all(&dir);
    let _ = fs::remove_dir_all(&empty);
}
