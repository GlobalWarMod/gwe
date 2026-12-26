//! Tests for writing LTX into `gamedata/configs` (plan 50 §10 п.6–7).
//!
//! Every write goes to a temporary game root (`<temp>/gamedata/configs`); the
//! real GW trees are only read (a config is copied into the temp root first)
//! and those tests are skipped on machines without the data.

use std::fs;
use std::path::{Path, PathBuf};

use gwe_assets::{
    AppDataTarget, AssetRoot, GamedataConfigsTarget, LtxDocument, LtxEditor, LtxEncoding, LtxFile,
    LtxLineEnding, LtxSaveMode, LtxSaveTarget, LtxWriteError, LtxWriteTarget, MemorySink,
    MAX_LTX_WRITE_BYTES,
};

const DATA_INSTALL: &str = r"D:\Games\GlobalWarRust";

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "gwe_assets_ltx_gd_{}_{}_{}",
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

/// Sorted entry names of a directory (`-` when it does not exist).
fn entries(dir: &Path) -> Vec<String> {
    let Ok(rd) = fs::read_dir(dir) else {
        return vec!["-".to_owned()];
    };
    let mut names: Vec<String> = rd
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

fn configs_dir(root: &Path) -> PathBuf {
    root.join("gamedata").join("configs")
}

/// Create a temp game root with a pre-existing config file.
fn game_root_with_file(tag: &str, name: &str, content: &str) -> PathBuf {
    let root = temp_dir(tag);
    let dir = configs_dir(&root);
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join(name), content).unwrap();
    root
}

// ---------------------------------------------------------------------------
// Path mapping, writing, directory creation
// ---------------------------------------------------------------------------

#[test]
fn gamedata_configs_target_writes_only_inside_configs() {
    let root = temp_dir("write");
    let target = GamedataConfigsTarget::new(&root).unwrap();
    let configs = configs_dir(&root);
    assert_eq!(target.configs_dir(), configs.as_path());
    assert_eq!(
        target.label(),
        format!("gamedata-configs:{}", configs.display())
    );

    // GW path relative to `gamedata/configs`.
    let mut editor = LtxEditor::parse("[s]\r\nk = old\r\n");
    editor.set_value("s", "k", "new").unwrap();
    editor.save(&target, "system.ltx").unwrap();
    assert_eq!(
        fs::read_to_string(configs.join("system.ltx")).unwrap(),
        "[s]\r\nk = new\r\n"
    );

    // Nested GW path: missing subdirectories inside `configs` are created.
    editor.save(&target, "misc/trade/trade_zat_vnz.ltx").unwrap();
    assert!(configs.join("misc/trade/trade_zat_vnz.ltx").is_file());

    // `configs/...` and `gamedata/configs/...` map to the same place.
    editor.save(&target, "configs/fonts.ltx").unwrap();
    assert!(configs.join("fonts.ltx").is_file());
    editor
        .save(&target, "gamedata/configs/plugins/xr_sound.ltx")
        .unwrap();
    assert!(configs.join("plugins/xr_sound.ltx").is_file());
    // Case-insensitive prefixes and backslash separators.
    editor
        .save(&target, "Configs\\misc\\trade\\second.ltx")
        .unwrap();
    assert!(configs.join("misc/trade/second.ltx").is_file());

    // Nothing leaked outside `gamedata/configs`: the root holds only
    // `gamedata/`, which holds only `configs/`.
    assert_eq!(entries(&root), vec!["gamedata"]);
    assert_eq!(entries(&root.join("gamedata")), vec!["configs"]);
    assert!(!root.join("system.ltx").exists());
    assert!(!root.join("gamedata").join("system.ltx").exists());
    assert!(!root.join("gamedata").join("plugins").exists());

    // The `gamedata` directory itself is accepted as the root.
    let inside = GamedataConfigsTarget::new(root.join("gamedata")).unwrap();
    inside.write("configs/deep/one.ltx", b"[d]\r\nx = 1\r\n").unwrap();
    assert_eq!(
        fs::read_to_string(configs.join("deep/one.ltx")).unwrap(),
        "[d]\r\nx = 1\r\n"
    );

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn gamedata_configs_target_rejects_unsafe_paths_without_writing() {
    let root = game_root_with_file("reject", "keep.ltx", "[k]\r\nv = 1\r\n");
    let target = GamedataConfigsTarget::new(&root).unwrap();
    let configs = configs_dir(&root);
    let before = fs::read(configs.join("keep.ltx")).unwrap();

    for bad in [
        // traversal / absolute / drive
        "../escape.ltx",
        "configs/../../escape.ltx",
        "gamedata/../escape.ltx",
        "plugins/../escape.ltx",
        "/etc/escape.ltx",
        "\\escape.ltx",
        "C:/escape.ltx",
        "C:\\escape.ltx",
        // aliases are resolved by the caller, not by the target
        "$game_data$/x.ltx",
        "$game_config$/x.ltx",
        "$addon$/my_addon/x.ltx",
        "$addon_data$/my_addon/x.ltx",
        "$profile$/x.ltx",
        // gamedata outside configs
        "gamedata/plugins/x.ltx",
        "gamedata/scripts/x.ltx",
        "gamedata/x.ltx",
        "gamedata",
        "gamedata/configs",
        "gamedata/configs/",
        "configs",
        "configs/",
        // malformed / empty / NUL
        "",
        "/",
        "a\0b.ltx",
        "configs/a\0b.ltx",
        // characters Windows does not allow / device names
        "configs/a:b.ltx",
        "configs/a*b.ltx",
        "configs/a?b.ltx",
        "configs/CON.ltx",
        "configs/trailing.",
        "configs/trailing ",
    ] {
        let err = target.write(bad, b"[s]\r\n").unwrap_err();
        assert!(
            matches!(err, LtxWriteError::InvalidPath { .. }),
            "{bad:?} must be rejected, got: {err}"
        );
    }

    // Nothing appeared anywhere in the root, the existing file is intact.
    assert_eq!(entries(&root), vec!["gamedata"]);
    assert_eq!(entries(&root.join("gamedata")), vec!["configs"]);
    assert_eq!(entries(&configs), vec!["keep.ltx"]);
    assert_eq!(fs::read(configs.join("keep.ltx")).unwrap(), before);
    assert!(!root.join("escape.ltx").exists());
    assert!(!root.join("gamedata").join("escape.ltx").exists());

    // Bad roots are refused.
    assert!(matches!(
        GamedataConfigsTarget::new(configs.as_path()),
        Err(LtxWriteError::InvalidPath { .. })
    ));
    assert!(matches!(
        GamedataConfigsTarget::new(""),
        Err(LtxWriteError::InvalidPath { .. })
    ));

    let _ = fs::remove_dir_all(&root);
}

// ---------------------------------------------------------------------------
// Atomicity, size limit, IO errors
// ---------------------------------------------------------------------------

#[test]
fn gamedata_configs_target_is_atomic_and_enforces_limit() {
    let root = temp_dir("atomic");
    let target = GamedataConfigsTarget::new(&root).unwrap();
    let configs = configs_dir(&root);

    target.write("configs/a.ltx", b"[s]\r\nv = 1\r\n").unwrap();
    let path = configs.join("a.ltx");
    assert_eq!(fs::read_to_string(&path).unwrap(), "[s]\r\nv = 1\r\n");

    // A second save replaces the file and leaves no temporary file behind.
    target.write("configs/a.ltx", b"[s]\r\nv = 2\r\n").unwrap();
    assert_eq!(fs::read_to_string(&path).unwrap(), "[s]\r\nv = 2\r\n");
    let leftovers: Vec<String> = entries(&configs)
        .into_iter()
        .filter(|n| n.contains(".tmp-"))
        .collect();
    assert!(leftovers.is_empty(), "temp files left: {leftovers:?}");

    // Over the limit: rejected before any I/O, the previous file stays.
    let huge = vec![b'x'; MAX_LTX_WRITE_BYTES + 1];
    let err = target.write("configs/a.ltx", &huge).unwrap_err();
    assert!(matches!(err, LtxWriteError::TooLarge { size, limit } if size == huge.len() && limit == MAX_LTX_WRITE_BYTES));
    assert_eq!(fs::read_to_string(&path).unwrap(), "[s]\r\nv = 2\r\n");
    assert!(!configs.join("big.ltx").exists());

    // Exactly at the limit is accepted.
    let at_limit = vec![b';'; MAX_LTX_WRITE_BYTES];
    target.write("configs/limit.ltx", &at_limit).unwrap();
    assert_eq!(
        fs::metadata(configs.join("limit.ltx")).unwrap().len(),
        MAX_LTX_WRITE_BYTES as u64
    );

    // IO error: the destination is a directory, so the rename fails and the
    // temporary file is removed.
    fs::create_dir_all(configs.join("blocked.ltx")).unwrap();
    let err = target.write("blocked.ltx", b"[s]\r\n").unwrap_err();
    assert!(matches!(err, LtxWriteError::Io { .. }), "got: {err}");
    let leftovers: Vec<String> = entries(&configs)
        .into_iter()
        .filter(|n| n.contains(".tmp-"))
        .collect();
    assert!(leftovers.is_empty(), "temp files left: {leftovers:?}");
    assert!(configs.join("blocked.ltx").is_dir());

    let _ = fs::remove_dir_all(&root);
}

#[cfg(windows)]
#[test]
fn gamedata_configs_target_reports_readonly_io_error() {
    let root = game_root_with_file("readonly", "ro.ltx", "[s]\r\nv = old\r\n");
    let target = GamedataConfigsTarget::new(&root).unwrap();
    let path = configs_dir(&root).join("ro.ltx");
    let mut perms = fs::metadata(&path).unwrap().permissions();
    perms.set_readonly(true);
    fs::set_permissions(&path, perms).unwrap();

    let err = target.write("ro.ltx", b"[s]\r\nv = new\r\n").unwrap_err();
    assert!(matches!(err, LtxWriteError::Io { .. }), "got: {err}");
    // The previous content is untouched and no temp file is left behind.
    assert_eq!(fs::read_to_string(&path).unwrap(), "[s]\r\nv = old\r\n");
    let leftovers: Vec<String> = entries(&configs_dir(&root))
        .into_iter()
        .filter(|n| n.contains(".tmp-"))
        .collect();
    assert!(leftovers.is_empty(), "temp files left: {leftovers:?}");

    let mut perms = fs::metadata(&path).unwrap().permissions();
    perms.set_readonly(false);
    fs::set_permissions(&path, perms).unwrap();
    let _ = fs::remove_dir_all(&root);
}

// ---------------------------------------------------------------------------
// Encodings, line endings
// ---------------------------------------------------------------------------

#[test]
fn gamedata_configs_target_preserves_encodings_and_line_endings() {
    let root = temp_dir("encoding");
    let target = GamedataConfigsTarget::new(&root).unwrap();
    let configs = configs_dir(&root);

    // CP1251: "ключ" = EA EB FE F7, "значение" = E7 ED E0 F7 E5 ED E8 E5.
    let raw = b"[s]\r\n\xEA\xEB\xFE\xF7 = \xE7\xED\xE0\xF7\xE5\xED\xE8\xE5\r\n";
    let mut editor = LtxEditor::from_bytes(raw);
    assert_eq!(editor.style().encoding, LtxEncoding::Cp1251);
    assert_eq!(editor.style().line_ending, LtxLineEnding::CrLf);
    editor.set_value("s", "k", "Привет").unwrap();
    editor.save(&target, "configs/cp1251.ltx").unwrap();
    let on_disk = fs::read(configs.join("cp1251.ltx")).unwrap();
    assert_eq!(on_disk, editor.to_bytes());
    assert!(on_disk.windows(6).any(|w| w == [0xCF, 0xF0, 0xE8, 0xE2, 0xE5, 0xF2]));
    assert!(std::str::from_utf8(&on_disk).is_err(), "must stay CP1251");

    // UTF-8 with BOM keeps the BOM and its CRLF.
    let bom = "\u{FEFF}[s]\r\nk = v\r\n";
    let mut editor = LtxEditor::from_bytes(bom.as_bytes());
    assert_eq!(editor.style().encoding, LtxEncoding::Utf8Bom);
    editor.set_value("s", "k", "ж").unwrap();
    editor.save(&target, "bom.ltx").unwrap();
    let bytes = fs::read(configs.join("bom.ltx")).unwrap();
    assert_eq!(&bytes[..3], &[0xEF, 0xBB, 0xBF]);
    assert_eq!(
        String::from_utf8(bytes[3..].to_vec()).unwrap(),
        "[s]\r\nk = ж\r\n"
    );

    // Plain UTF-8 LF stays LF.
    let mut editor = LtxEditor::parse("[s]\nk = v\n");
    editor.set_value("s", "k", "1").unwrap();
    editor.save(&target, "lf.ltx").unwrap();
    assert_eq!(fs::read_to_string(configs.join("lf.ltx")).unwrap(), "[s]\nk = 1\n");

    let _ = fs::remove_dir_all(&root);
}

// ---------------------------------------------------------------------------
// Read after write: AssetRoot / LtxFile see the new file
// ---------------------------------------------------------------------------

#[test]
fn read_edit_save_read_round_trip_through_gamedata_configs() {
    let root = game_root_with_file(
        "roundtrip",
        "sample.ltx",
        "[s]\r\n; comment\r\nk = old\r\nother = keep\r\n",
    );
    let target = GamedataConfigsTarget::new(&root).unwrap();
    let configs = configs_dir(&root);

    // AssetRoot has no cache: a fresh read sees what is on disk.
    let asset_root = AssetRoot::open(&root).unwrap();
    assert_eq!(
        asset_root.root_path(),
        root.join("gamedata").as_path(),
        "AssetRoot resolves to <root>/gamedata"
    );
    let mut file = LtxFile::read(&asset_root, "configs/sample.ltx").unwrap();
    assert_eq!(file.editor().get("s", "k"), Some("old"));
    file.editor_mut().set_value("s", "k", "new").unwrap();
    file.editor_mut().set_value("s2", "fresh", "1").unwrap();

    // Save into gamedata/configs through the explicit target.
    file.save(&target).unwrap();
    let on_disk = fs::read_to_string(configs.join("sample.ltx")).unwrap();
    assert_eq!(
        on_disk,
        "[s]\r\n; comment\r\nk = new\r\nother = keep\r\n\r\n[s2]\r\nfresh = 1\r\n"
    );

    // Read again through AssetRoot and LtxFile: the new values are visible
    // immediately (no reload step, no stale index).
    let again = LtxFile::read(&asset_root, "configs/sample.ltx").unwrap();
    assert_eq!(again.editor().get("s", "k"), Some("new"));
    assert_eq!(again.editor().get("s", "other"), Some("keep"));
    assert_eq!(again.editor().get("s2", "fresh"), Some("1"));
    assert_eq!(again.editor().style().line_ending, LtxLineEnding::CrLf);
    assert_eq!(again.editor().style().encoding, LtxEncoding::Utf8);
    assert!(again.editor().to_text().contains("; comment"));

    // The parsed document matches the saved bytes.
    let parsed = LtxDocument::parse(&asset_root.read_text("configs/sample.ltx").unwrap());
    assert_eq!(parsed.get("s", "k"), Some("new"));
    assert_eq!(parsed.get("s", "other"), Some("keep"));
    assert_eq!(parsed.get("s2", "fresh"), Some("1"));

    // A brand-new file in a new subdirectory is visible too.
    again
        .save_as(&target, "misc/trade/new.ltx")
        .unwrap();
    let fresh = LtxFile::read(&asset_root, "configs/misc/trade/new.ltx").unwrap();
    assert_eq!(fresh.editor().get("s", "k"), Some("new"));
    assert!(configs.join("misc/trade/new.ltx").is_file());

    let _ = fs::remove_dir_all(&root);
}

// ---------------------------------------------------------------------------
// Choosing the location: appdata vs gamedata/configs vs both
// ---------------------------------------------------------------------------

#[test]
fn save_target_selects_appdata_or_gamedata_or_both() {
    let appdata = temp_dir("appdata");
    let game = temp_dir("game");
    let mut target = LtxSaveTarget::new(&appdata, &game, LtxSaveMode::AppData).unwrap();
    let app_file = appdata.join("configs/sel.ltx");
    let game_file = configs_dir(&game).join("sel.ltx");

    let mut editor = LtxEditor::parse("[s]\r\nv = 0\r\n");
    editor.set_value("s", "v", "appdata").unwrap();
    editor.save(&target, "configs/sel.ltx").unwrap();
    assert!(app_file.is_file());
    assert!(!game_file.exists(), "AppData mode must not touch gamedata");

    // Switch to gamedata/configs: only the game tree changes.
    target.set_mode(LtxSaveMode::GamedataConfigs);
    editor.set_value("s", "v", "gamedata").unwrap();
    editor.save(&target, "configs/sel.ltx").unwrap();
    assert_eq!(fs::read_to_string(&app_file).unwrap(), "[s]\r\nv = appdata\r\n");
    assert_eq!(fs::read_to_string(&game_file).unwrap(), "[s]\r\nv = gamedata\r\n");

    // Both: the same bytes go to gamedata/configs and the appdata overlay.
    target.set_mode(LtxSaveMode::Both);
    editor.set_value("s", "v", "both").unwrap();
    editor.save(&target, "configs/sel.ltx").unwrap();
    assert_eq!(fs::read_to_string(&app_file).unwrap(), "[s]\r\nv = both\r\n");
    assert_eq!(fs::read_to_string(&game_file).unwrap(), "[s]\r\nv = both\r\n");

    // `Both` requires the common `configs/...` form: a bare GW path is
    // rejected instead of being routed differently in the two trees.
    editor.set_value("s", "v", "bare").unwrap();
    let err = editor.save(&target, "system.ltx").unwrap_err();
    assert!(matches!(err, LtxWriteError::InvalidPath { .. }), "got: {err}");
    assert!(!configs_dir(&game).join("system.ltx").exists());
    assert!(!appdata.join("system.ltx").exists());

    // The individual targets stay reachable and are not mixed silently.
    editor.save(&target, "configs/other.ltx").unwrap();
    assert!(appdata.join("configs/other.ltx").is_file());
    assert!(configs_dir(&game).join("other.ltx").is_file());
    editor
        .save(target.appdata(), "configs/only_appdata.ltx")
        .unwrap();
    assert!(appdata.join("configs/only_appdata.ltx").is_file());
    assert!(!configs_dir(&game).join("only_appdata.ltx").exists());
    editor
        .save(target.gamedata_configs(), "system.ltx")
        .unwrap();
    assert!(configs_dir(&game).join("system.ltx").is_file());
    assert!(!appdata.join("system.ltx").exists());

    // Both writes gamedata first: when it fails the overlay is untouched.
    fs::create_dir_all(configs_dir(&game).join("blocked.ltx")).unwrap();
    let err = editor.save(&target, "configs/blocked.ltx").unwrap_err();
    assert!(matches!(err, LtxWriteError::Io { .. }), "got: {err}");
    assert!(!appdata.join("configs/blocked.ltx").exists());

    // Direct targets and MemorySink still behave as before.
    let sink = MemorySink::new();
    editor.save(&sink, "configs/sel.ltx").unwrap();
    assert!(sink.contains("configs/sel.ltx"));
    let app_only = AppDataTarget::new(&appdata).unwrap();
    editor.save(&app_only, "configs/direct.ltx").unwrap();
    assert!(appdata.join("configs/direct.ltx").is_file());

    let _ = fs::remove_dir_all(&appdata);
    let _ = fs::remove_dir_all(&game);
}

// ---------------------------------------------------------------------------
// Symlink escape (best effort: skipped when links cannot be created)
// ---------------------------------------------------------------------------

#[cfg(unix)]
fn make_dir_link(target: &Path, link: &Path) -> std::io::Result<()> {
    std::os::unix::fs::symlink(target, link)
}

#[cfg(windows)]
fn make_dir_link(target: &Path, link: &Path) -> std::io::Result<()> {
    std::os::windows::fs::symlink_dir(target, link)
}

#[cfg(any(unix, windows))]
#[test]
fn symlink_escape_under_configs_is_rejected() {
    let root = temp_dir("symlink");
    let outside = temp_dir("outside");
    let configs = configs_dir(&root);
    fs::create_dir_all(&configs).unwrap();
    let link = configs.join("escape");
    if let Err(e) = make_dir_link(&outside, &link) {
        eprintln!("skip: cannot create a directory symlink here: {e}");
        let _ = fs::remove_dir_all(&root);
        let _ = fs::remove_dir_all(&outside);
        return;
    }
    let target = GamedataConfigsTarget::new(&root).unwrap();
    let err = target.write("escape/evil.ltx", b"[s]\r\n").unwrap_err();
    assert!(matches!(err, LtxWriteError::InvalidPath { .. }), "got: {err}");
    assert!(!outside.join("evil.ltx").exists(), "wrote through the link");
    // Deeper paths through the link are rejected as well.
    let err = target
        .write("configs/escape/new/deep.ltx", b"[s]\r\n")
        .unwrap_err();
    assert!(matches!(err, LtxWriteError::InvalidPath { .. }), "got: {err}");
    assert!(!outside.join("new").exists());

    // A link that stays inside configs is still inside the tree.
    let inside_dir = configs.join("real");
    fs::create_dir_all(&inside_dir).unwrap();
    let inside_link = configs.join("inside");
    if make_dir_link(&inside_dir, &inside_link).is_ok() {
        target.write("inside/ok.ltx", b"[s]\r\n").unwrap();
        assert!(inside_dir.join("ok.ltx").is_file());
    }

    let _ = fs::remove_file(&link);
    let _ = fs::remove_file(&inside_link);
    let _ = fs::remove_dir_all(&root);
    let _ = fs::remove_dir_all(&outside);
}

// ---------------------------------------------------------------------------
// Real GW config copied into a temp root (the real tree is only read)
// ---------------------------------------------------------------------------

fn repo_configs() -> Option<PathBuf> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../GlobalWar/gamedata/configs");
    root.is_dir().then(|| root.canonicalize().unwrap_or(root))
}

fn data_configs() -> Option<PathBuf> {
    let p = Path::new(DATA_INSTALL).join("gamedata/configs");
    p.is_dir().then_some(p)
}

fn copy_real_config(temp_root: &Path, source: &Path, name: &str) -> PathBuf {
    let dir = configs_dir(temp_root);
    fs::create_dir_all(&dir).unwrap();
    let dest = dir.join(name);
    fs::copy(source, &dest).unwrap();
    dest
}

#[test]
fn real_config_copy_round_trip_in_temp_root() {
    // Prefer the GW repo config (same layout as the game); fall back to the
    // test tree `D:\Games\GlobalWarRust`.
    let cases: Vec<(PathBuf, &str, &str, &str)> = if let Some(dir) = repo_configs() {
        let axr = dir.join("axr_options.ltx");
        if axr.is_file() {
            vec![(
                axr,
                "axr_options.ltx",
                "character_creation",
                "gw_command_faction",
            )]
        } else {
            Vec::new()
        }
    } else if let Some(dir) = data_configs() {
        let system = dir.join("system.ltx");
        if system.is_file() {
            vec![(system, "system.ltx", "smart_terrain", "class")]
        } else {
            Vec::new()
        }
    } else {
        Vec::new()
    };
    if cases.is_empty() {
        eprintln!("skip: no real GW config available");
        return;
    }

    for (source, name, section, key) in cases {
        let original_bytes = fs::read(&source).unwrap();
        let root = temp_dir("real");
        let dest = copy_real_config(&root, &source, name);
        let target = GamedataConfigsTarget::new(&root).unwrap();
        let asset_root = AssetRoot::open(&root).unwrap();

        let virtual_path = format!("configs/{name}");
        let mut file = LtxFile::read(&asset_root, &virtual_path).unwrap();
        let old = file
            .editor()
            .get(section, key)
            .unwrap_or_else(|| panic!("{name}: [{section}] {key} not found"))
            .to_owned();
        let sections_before = file.editor().section_count();
        let new_value = format!("{old}_gamedata_write");
        file.editor_mut().set_value(section, key, &new_value).unwrap();

        // Save through the GW bare path (`system.ltx` style) into the temp
        // root's `gamedata/configs`.
        file.save_as(&target, name).unwrap();
        assert_eq!(fs::read(&dest).unwrap(), file.editor().to_bytes());

        // Read back through AssetRoot: the edit is visible, everything else
        // is preserved.
        let reread = LtxFile::read(&asset_root, &virtual_path).unwrap();
        assert_eq!(reread.editor().get(section, key), Some(new_value.as_str()));
        assert_eq!(reread.editor().section_count(), sections_before);
        assert_eq!(
            reread.editor().style().line_ending,
            LtxLineEnding::CrLf,
            "{name}"
        );
        let reparsed = LtxDocument::parse(&asset_root.read_text(&virtual_path).unwrap());
        assert_eq!(reparsed.get(section, key), Some(new_value.as_str()));

        // The real source tree was never written.
        assert_eq!(fs::read(&source).unwrap(), original_bytes);
        let _ = fs::remove_dir_all(&root);
    }
}
