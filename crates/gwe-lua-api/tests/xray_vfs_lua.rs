//! Plan 64A (F1, F2, F3) tests of the X-Ray file system / `ini_file` shim:
//!
//! * **F1** — an unreadable or vanished source is an error before any target
//!   is opened or the handle rebound; an empty but readable file is a
//!   successful read; a never-existing path is a new document;
//! * **F2** — an explicit `(alias, rel)` pair keeps its tree (`$game_scripts$`,
//!   `x` is `gamedata/scripts/x`, never `configs/scripts/x` or its overlay),
//!   the same typed location is used for read/exists/stat/listing/delete, an
//!   ambiguous bare string is refused for delete;
//! * **F3** — `save_as` rebinds the editor and the parsed view to the new
//!   address (one revision), include parents are re-parsed, a revision
//!   conflict is reported and a partial `Both` save names the copy that
//!   landed.

use std::path::{Path, PathBuf};

use gwe_lua_api::{LuaApi, LuaApiConfig, LtxSaveMode, XrayCompat};

fn temp_root(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("gwe-vfs64-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("gamedata").join("scripts")).expect("scripts dir");
    std::fs::create_dir_all(dir.join("gamedata").join("configs").join("misc"))
        .expect("configs dir");
    std::fs::create_dir_all(dir.join("appdata")).expect("appdata dir");
    // The shim loads `_g` on open; the tests do not need its helpers.
    write_file(
        &dir.join("gamedata").join("scripts").join("_g.script"),
        "-- test _g\n",
    );
    dir
}

fn write_file(path: &Path, text: &str) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).expect("parent dir");
    }
    std::fs::write(path, text).expect("write file");
}

fn write_gamedata(root: &Path, relative: &str, text: &str) {
    write_file(&root.join("gamedata").join(relative), text);
}

fn read_gamedata(root: &Path, relative: &str) -> String {
    std::fs::read_to_string(root.join("gamedata").join(relative)).unwrap_or_default()
}

fn open_shim(root: &Path, mode: LtxSaveMode) -> LuaApi {
    LuaApi::open(
        root,
        LuaApiConfig::new().with_xray_compat(XrayCompat::enabled().with_ini_save_mode(mode)),
    )
    .expect("open LuaApi with the shim")
}

fn eval(api: &LuaApi, source: &str) -> String {
    api.eval(source)
        .unwrap_or_else(|error| panic!("eval failed: {error}\n{source}"))
        .as_str()
        .unwrap_or("")
        .to_owned()
}

// --- F1 ---------------------------------------------------------------------

#[test]
fn vanished_source_is_an_error_and_never_overwrites_a_target() {
    let root = temp_root("f1-vanished");
    let a = root.join("gamedata").join("configs").join("misc").join("a.ltx");
    let b = root.join("gamedata").join("configs").join("misc").join("b.ltx");
    write_file(&a, "[s]\r\nv = from_a\r\n");
    write_file(&b, "[s]\r\nmarker = keep_b\r\n");
    let b_before = std::fs::read(&b).expect("B before");
    let api = open_shim(&root, LtxSaveMode::GamedataConfigs);

    // Read A through a handle (no edits), then A disappears.
    let out = eval(
        &api,
        r#"
gone_ini = ini_file("misc\\a.ltx")
return tostring(gone_ini:r_string("s", "v")) .. "|" .. gone_ini:fname()
"#,
    );
    assert_eq!(out, "from_a|configs/misc/a.ltx");
    std::fs::remove_file(&a).expect("remove A");

    let out = eval(
        &api,
        r#"
local ini = gone_ini
local function has(e, s) return string.find(tostring(e), s, 1, true) ~= nil end
local ok1, err1 = ini:save_as("configs/misc/b.ltx")
local ok2, err2 = ini:save_as_direct("configs/misc/b.ltx")
-- the parsed document of the earlier read is cached; a reload re-reads the
-- source and reports the missing file (nil, message)
local read_ok, read_err = ini:reload()
return table.concat({
  tostring(ok1 == nil),
  tostring(has(err1, "cannot read")),
  tostring(has(err1, "no longer exists")),
  tostring(ok2 == nil),
  tostring(has(err2, "no longer exists")),
  tostring(read_ok == nil),
  tostring(has(read_err, "cannot read")),
  ini:fname(),
}, "|")
"#,
    );
    assert_eq!(
        out,
        "true|true|true|true|true|true|true|configs/misc/a.ltx",
        "vanished source must fail before the destination is touched"
    );
    assert_eq!(
        std::fs::read(&b).expect("B after"),
        b_before,
        "B must stay intact after a vanished source"
    );
    assert!(!a.exists(), "a failed save_as must not recreate A");

    // The handle is intact: once A is back with new content it reads and
    // saves that content.
    write_file(&a, "[s]\r\nv = restored\r\n");
    let out = eval(
        &api,
        r#"
local ini = gone_ini
ini:reload()
local v = ini:r_string("s", "v")
local ok = ini:save_as("configs/misc/b.ltx")
return tostring(v) .. "|" .. tostring(ok) .. "|" .. ini_file("misc\\b.ltx"):r_string("s", "v")
"#,
    );
    assert_eq!(out, "restored|true|restored");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn denied_source_read_is_an_error_for_both_save_forms() {
    let root = temp_root("f1-denied");
    let a = root.join("gamedata").join("configs").join("misc").join("a.ltx");
    let b = root.join("gamedata").join("configs").join("misc").join("b.ltx");
    write_file(&a, "[s]\r\nv = from_a\r\n");
    write_file(&b, "[s]\r\nmarker = keep_b\r\n");
    let b_before = std::fs::read(&b).expect("B before");
    let api = open_shim(&root, LtxSaveMode::GamedataConfigs);

    let out = eval(
        &api,
        r#"
denied_ini = ini_file("misc\\a.ltx")
return denied_ini:fname()
"#,
    );
    assert_eq!(out, "configs/misc/a.ltx");

    // Make the source unreadable for the duration of the save: on Windows an
    // exclusive handle (share_mode 0) is a real "access denied" for readers;
    // elsewhere a directory in place of the file is unreadable.
    #[cfg(windows)]
    let lock = {
        use std::os::windows::fs::OpenOptionsExt;
        std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .share_mode(0)
            .open(&a)
            .expect("exclusive lock on A")
    };
    #[cfg(not(windows))]
    let locked_dir = {
        std::fs::remove_file(&a).expect("remove A");
        std::fs::create_dir_all(&a).expect("directory in place of A");
        true
    };

    let out = eval(
        &api,
        r#"
local ini = denied_ini
local function has(e, s) return string.find(tostring(e), s, 1, true) ~= nil end
local ok1, err1 = ini:save_as("configs/misc/b.ltx")
local ok2, err2 = ini:save_as_direct("configs/misc/b.ltx")
local rw_ok, rw_err = pcall(function() ini:set_readonly(false) end)
return table.concat({
  tostring(ok1 == nil and has(err1, "cannot read")),
  tostring(ok2 == nil and has(err2, "cannot read")),
  tostring(rw_ok),
  tostring(has(rw_err, "cannot read")),
  ini:fname(),
  tostring(ini:is_readonly()),
}, "|")
"#,
    );
    assert_eq!(
        out,
        "true|true|false|true|configs/misc/a.ltx|true",
        "a denied source read must not become an empty document"
    );
    assert_eq!(
        std::fs::read(&b).expect("B after"),
        b_before,
        "B must stay intact after a denied read"
    );

    #[cfg(windows)]
    drop(lock);
    #[cfg(not(windows))]
    {
        let _ = locked_dir;
        std::fs::remove_dir(&a).expect("remove directory");
        write_file(&a, "[s]\r\nv = back\r\n");
    }

    // Recovery: once the source is readable again the same clean handle
    // copies its real content.
    let out = eval(
        &api,
        r#"
local ini = denied_ini
local ok = ini:save_as("configs/misc/b.ltx")
return tostring(ok) .. "|" .. ini_file("misc\\b.ltx"):r_string("s", "v")
"#,
    );
    assert_eq!(out, "true|from_a");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn empty_source_new_document_and_uncommitted_edits() {
    let root = temp_root("f1-cases");
    let empty = root.join("gamedata").join("configs").join("misc").join("empty.ltx");
    let b = root.join("gamedata").join("configs").join("misc").join("b.ltx");
    write_file(&empty, "");
    write_file(&b, "[s]\r\nmarker = keep_b\r\n");
    let api = open_shim(&root, LtxSaveMode::GamedataConfigs);

    // An empty but readable file is a successful read: saving a copy is
    // allowed and writes its (empty) content.
    let out = eval(
        &api,
        r#"
local ini = ini_file("misc\\empty.ltx")
local v = ini:r_string("s", "k")
local ok = ini:save_as("configs/misc/b.ltx")
return tostring(v == nil) .. "|" .. tostring(ok) .. "|" .. ini:fname()
"#,
    );
    assert_eq!(out, "true|true|configs/misc/b.ltx");
    assert!(
        std::fs::read(&b).expect("B after").is_empty(),
        "an empty readable source copies as an empty file"
    );

    // A path that never existed is a new document: copying it has nothing to
    // copy (`nothing was read`), an explicit edit creates it.
    let out = eval(
        &api,
        r#"
local fresh = ini_file("misc\\never.ltx")
local ok, err = fresh:save_as("configs/misc/b2.ltx")
local refused = tostring(ok == nil and string.find(tostring(err), "nothing was read", 1, true) ~= nil)
fresh:set_readonly(false)
fresh:w_string("s", "k", "v")
local created = fresh:save()
local copied = fresh:save_as("configs/misc/b3.ltx")
return table.concat({ refused, tostring(created), tostring(copied), fresh:fname() }, "|")
"#,
    );
    // `save_as` rebinds the handle to the copied address.
    assert_eq!(out, "true|true|true|configs/misc/b3.ltx");
    assert!(
        !root.join("gamedata").join("configs").join("misc").join("b2.ltx").exists(),
        "a refused copy must not create the destination"
    );
    assert!(read_gamedata(&root, "configs/misc/never.ltx").contains("k = v"));
    assert!(read_gamedata(&root, "configs/misc/b3.ltx").contains("k = v"));

    // An unsaved edit is the handle's own content: it saves even after the
    // source file disappears, and the handle is rebound to the new address.
    let edited = root.join("gamedata").join("configs").join("misc").join("edited.ltx");
    write_file(&edited, "[s]\r\nv = from_a\r\n");
    let out = eval(
        &api,
        r#"
edit_ini = ini_file("misc\\edited.ltx")
edit_ini:set_readonly(false)
edit_ini:w_string("s", "v", "edited")
return edit_ini:fname()
"#,
    );
    assert_eq!(out, "configs/misc/edited.ltx");
    std::fs::remove_file(&edited).expect("remove edited source");
    let out = eval(
        &api,
        r#"
local ini = edit_ini
local ok = ini:save_as("configs/misc/copy.ltx")
return tostring(ok) .. "|" .. ini_file("misc\\copy.ltx"):r_string("s", "v") .. "|" .. ini:fname()
"#,
    );
    assert_eq!(out, "true|edited|configs/misc/copy.ltx");
    let _ = std::fs::remove_dir_all(&root);
}

// --- F2 ---------------------------------------------------------------------

/// Fixture with two same-named resources: the game file `gamedata/scripts/x`
/// and the config `gamedata/configs/scripts/x` (plus `sub/y` in both trees).
fn alias_fixture(tag: &str) -> (PathBuf, LuaApi) {
    let root = temp_root(tag);
    write_gamedata(&root, "scripts/x", "[asset]\r\nmarker = asset\r\n");
    write_gamedata(&root, "configs/scripts/x", "[cfg]\r\nmarker = config\r\n");
    write_gamedata(&root, "scripts/sub/y", "asset-y");
    write_gamedata(&root, "configs/scripts/sub/y", "config-yy");
    let api = open_shim(&root, LtxSaveMode::GamedataConfigs);
    (root, api)
}

#[test]
fn explicit_alias_pair_keeps_its_tree_and_read_only_delete_is_refused() {
    let (root, api) = alias_fixture("f2-pair");
    let asset = root.join("gamedata").join("scripts").join("x");
    let config = root.join("gamedata").join("configs").join("scripts").join("x");
    let asset_before = std::fs::read(&asset).expect("asset before");
    let config_before = std::fs::read(&config).expect("config before");

    let out = eval(
        &api,
        r#"
local fs = getFS()
local out = {}
local function add(v) out[#out + 1] = tostring(v) end
-- string compatibility is unchanged
add(fs:update_path("$game_scripts$", "x"))
add(fs:update_path("$game_config$", "scripts/x"))
add(fs:update_path("$game_data$", ""))
add(fs:update_path("$app_data_root$", ""))
add(fs:update_path("$game_saves$", "a.sav"))
-- the pair form resolves the alias to its own tree
add(fs:exist("$game_scripts$", "x"))
add(fs:exist("$game_config$", "scripts/x"))
add(string.sub(__gwe_fs_read_pair("$game_scripts$", "x")[1], 1, 7))
add(string.sub(__gwe_fs_read("configs/scripts/x")[1], 1, 5))
-- mixed case in the alias and the remainder
add(fs:exist("$GAME_SCRIPTS$", "X"))
add(string.sub(__gwe_fs_read_pair("$GAME_SCRIPTS$", "x")[1], 1, 7))
-- the same typed location drives stat: file sizes differ between the trees
local asset_stat = __gwe_fs_stat_pair("$game_scripts$", "x")[1]
local config_stat = __gwe_fs_stat_pair("$game_config$", "scripts/x")[1]
add(asset_stat.mode)
add(config_stat.mode)
add(asset_stat.size ~= config_stat.size)
-- directories
add(__gwe_fs_stat_pair("$game_scripts$", "sub")[1].mode)
add(fs:path_exist("$game_scripts$"))
add(fs:path_exist("scripts/sub"))
add(fs:physical_path("$game_scripts$", "x"))
add(fs:physical_path("$game_config$", "scripts/x"))
-- listing through the pair names the same tree's sizes
local l1 = __gwe_fs_list_ex_pair("$game_scripts$", "sub", 1, "*")
local l2 = __gwe_fs_list_ex_pair("$game_config$", "scripts/sub", 1, "*")
add(l1[1].name .. ":" .. l1[1].size)
add(l2[1].name .. ":" .. l2[1].size)
local list = fs:file_list_open("$game_scripts$", "sub", 1)
add(list:Size() .. ":" .. list:GetAt(0))
-- deleting from the read-only game tree is refused
add(fs:file_delete("$game_scripts$", "x"))
-- a glued bare string is ambiguous for a destructive operation: refused
local amb = __gwe_fs_delete("scripts/x")
add(amb[1])
add(string.find(tostring(amb[2]), "ambiguous", 1, true) ~= nil)
return table.concat(out, "|")
"#,
    );
    // `asset-y` is 7 bytes, `config-yy` 9: each pair form lists its own tree.
    assert_eq!(
        out,
        "scripts/x|configs/scripts/x||appdata/|appdata/saves/a.sav|true|true|[asset]|[cfg]|true|[asset]|file|file|true|directory|true|true|scripts/x|configs/scripts/x|y:7|y:9|1:y|false|false|true",
        "explicit alias pairs must keep their tree"
    );
    assert_eq!(std::fs::read(&asset).expect("asset after"), asset_before);
    assert_eq!(std::fs::read(&config).expect("config after"), config_before);

    // An explicit rooted config delete still works and leaves the game file.
    let out = eval(&api, r#"return tostring(getFS():file_delete("$game_config$", "scripts/x"))"#);
    assert_eq!(out, "true");
    assert_eq!(std::fs::read(&asset).expect("asset still there"), asset_before);
    assert!(!config.exists(), "the config copy of the explicit delete is gone");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn alias_pair_uses_the_overlay_first_and_the_save_mode_of_the_tree() {
    // AppData mode: the overlay copy wins for the config tree, the game tree
    // file is untouched by every operation.
    let (root, api) = alias_fixture("f2-overlay-appdata");
    let overlay = root.join("appdata").join("configs").join("scripts").join("x");
    write_file(&overlay, "[ovl]\r\nmarker = overlay\r\n");
    let overlay_before = std::fs::read(&overlay).expect("overlay before");
    let asset = root.join("gamedata").join("scripts").join("x");
    let asset_before = std::fs::read(&asset).expect("asset before");
    let out = eval(
        &api,
        r#"
local fs = getFS()
return table.concat({
  string.sub(__gwe_fs_read_pair("$game_config$", "scripts/x")[1], 1, 5),
  string.sub(__gwe_fs_read_pair("$game_scripts$", "x")[1], 1, 7),
  tostring(fs:exist("$game_config$", "scripts/x")),
  tostring(fs:file_delete("$game_scripts$", "x")),
}, "|")
"#,
    );
    assert_eq!(out, "[ovl]|[asset]|true|false");
    assert_eq!(std::fs::read(&overlay).expect("overlay after"), overlay_before);
    assert_eq!(std::fs::read(&asset).expect("asset after"), asset_before);

    // AppData mode without an overlay file: the config tree resolves to the
    // game configs copy.
    let _ = std::fs::remove_dir_all(&root);
    let (root, api2) = alias_fixture("f2-overlay-both");
    let overlay = root.join("appdata").join("configs").join("scripts").join("x");
    write_file(&overlay, "[ovl]\r\nmarker = overlay\r\n");
    let asset = root.join("gamedata").join("scripts").join("x");
    let asset_before = std::fs::read(&asset).expect("asset before");
    drop(api);
    drop(api2);
    let both = open_shim(&root, LtxSaveMode::Both);
    let out = eval(
        &both,
        r#"
local fs = getFS()
return table.concat({
  string.sub(__gwe_fs_read_pair("$game_config$", "scripts/x")[1], 1, 5),
  string.sub(__gwe_fs_read_pair("$game_scripts$", "x")[1], 1, 7),
  tostring(fs:exist("$game_scripts$", "x")),
}, "|")
"#,
    );
    assert_eq!(out, "[ovl]|[asset]|true");
    assert_eq!(std::fs::read(&asset).expect("asset after"), asset_before);
    let _ = std::fs::remove_dir_all(&root);
}

// --- F3 ---------------------------------------------------------------------

#[test]
fn save_as_rebinds_the_include_base_of_the_handle_and_its_parents() {
    let root = temp_root("f3-include");
    // `a/main.ltx` includes `child.ltx` (in `a/`); `b/` has its own child.
    write_gamedata(
        &root,
        "configs/a/main.ltx",
        "; header\r\n#include \"child.ltx\"\r\n\r\n[s]\r\nname = main_a\r\n",
    );
    write_gamedata(&root, "configs/a/child.ltx", "[inc]\r\nval = from_a\r\n");
    write_gamedata(&root, "configs/b/main.ltx", "[s]\r\nname = main_b\r\n");
    write_gamedata(&root, "configs/b/child.ltx", "[inc]\r\nval = from_b\r\n");
    let api = open_shim(&root, LtxSaveMode::GamedataConfigs);

    let out = eval(
        &api,
        r#"
local h = ini_file("a\\main.ltx")
h:set_readonly(false)
local before = h:r_string("inc", "val")
h:w_string("s", "name", "moved")
local ok = h:save_as("b/main.ltx")
local after = h:r_string("inc", "val")
local fresh = ini_file("b/main.ltx"):r_string("inc", "val")
local source = ini_file("a/main.ltx"):r_string("inc", "val")
return table.concat({
  before, tostring(ok), after, fresh, source, h:fname(), h:r_string("s", "name"),
}, "|")
"#,
    );
    assert_eq!(
        out,
        "from_a|true|from_b|from_b|from_a|configs/b/main.ltx|moved",
        "the saved handle must resolve its includes against the new address"
    );
    assert!(read_gamedata(&root, "configs/b/main.ltx").contains("#include \"child.ltx\""));
    assert!(read_gamedata(&root, "configs/b/main.ltx").contains("name = moved"));
    assert!(read_gamedata(&root, "configs/a/main.ltx").contains("name = main_a"));
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn nested_include_follows_the_new_address_and_parents_are_reparsed() {
    let root = temp_root("f3-nested");
    write_gamedata(
        &root,
        "configs/a/nested/main2.ltx",
        "[s]\r\n#include \"sub/child.ltx\"\r\nname = two_a\r\n",
    );
    write_gamedata(
        &root,
        "configs/a/nested/sub/child.ltx",
        "#include \"grand.ltx\"\r\n[C]\r\nk = child_a\r\n",
    );
    write_gamedata(&root, "configs/a/nested/sub/grand.ltx", "[g]\r\nval = grand_a\r\n");
    write_gamedata(&root, "configs/b/nested/sub/child.ltx", "#include \"grand.ltx\"\r\n[C]\r\nk = child_b\r\n");
    write_gamedata(&root, "configs/b/nested/sub/grand.ltx", "[g]\r\nval = grand_b\r\n");
    // A parent document and a mask include.
    write_gamedata(
        &root,
        "configs/parent.ltx",
        "#include \"a/nested/sub/grand.ltx\"\r\n[p]\r\nval = parent\r\n",
    );
    write_gamedata(&root, "configs/masked.ltx", "#include \"a/extra*.ltx\"\r\n[m]\r\nk = masked\r\n");
    let api = open_shim(&root, LtxSaveMode::GamedataConfigs);

    let out = eval(
        &api,
        r#"
local h = ini_file("a/nested/main2.ltx")
h:set_readonly(false)
local before = h:r_string("g", "val")
h:w_string("C", "k", "edited")
local ok = h:save_as("b/nested/main2.ltx")
local after = h:r_string("g", "val")
local fresh = ini_file("b/nested/main2.ltx"):r_string("g", "val")
local source = ini_file("a/nested/main2.ltx"):r_string("g", "val")
return table.concat({
  before, tostring(ok), after, fresh, source, h:r_string("C", "k"),
}, "|")
"#,
    );
    assert_eq!(out, "grand_a|true|grand_b|grand_b|grand_a|edited");

    // Include parents already parsed are stale after the child was saved.
    let out = eval(
        &api,
        r#"
local parent = ini_file("parent.ltx")
local masked = ini_file("masked.ltx")
local p_before = parent:r_string("g", "val")
local m_before = tostring(masked:r_string("m", "extra") == nil)
local child = ini_file("a/nested/sub/grand.ltx")
child:set_readonly(false)
child:w_string("g", "val", "grand_new")
local child_ok = child:save()
local p_after = parent:r_string("g", "val")
-- a newly added file that matches the mask shows up after the save
local extra = ini_file("a/extra_one.ltx")
extra:set_readonly(false)
extra:w_string("m", "extra", "one")
local extra_ok = extra:save()
local m_after = masked:r_string("m", "extra")
return table.concat({
  p_before, tostring(child_ok), p_after,
  m_before, tostring(extra_ok), tostring(m_after),
}, "|")
"#,
    );
    assert_eq!(out, "grand_a|true|grand_new|true|true|one");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn conflicting_second_write_and_partial_both_save() {
    let root = temp_root("f3-conflict");
    write_gamedata(&root, "configs/misc/test.ltx", "[main]\r\nname = base\r\n");
    let test_path = root.join("gamedata").join("configs").join("misc").join("test.ltx");
    let api = open_shim(&root, LtxSaveMode::GamedataConfigs);
    let out = eval(
        &api,
        r#"
local a = ini_file("misc\\test.ltx")
local b = ini_file("misc\\test.ltx")
a:set_readonly(false)
b:set_readonly(false)
a:w_string("main", "name", "from_a")
b:w_string("main", "name", "from_b")
local ok_a = a:save()
local ok_b, err_b = b:save()
local function has(e, s) return string.find(tostring(e), s, 1, true) ~= nil end
local ok_b2 = b:save_as("configs/misc/other.ltx")
return table.concat({
  tostring(ok_a),
  tostring(ok_b == nil),
  tostring(has(err_b, "conflict")),
  tostring(ok_b2),
  a:fname(),
  b:fname(),
}, "|")
"#,
    );
    assert_eq!(out, "true|true|true|true|configs/misc/test.ltx|configs/misc/other.ltx");
    assert!(read_gamedata(&root, "configs/misc/test.ltx").contains("name = from_a"));
    assert!(read_gamedata(&root, "configs/misc/other.ltx").contains("name = from_b"));
    let _ = test_path;
    let _ = std::fs::remove_dir_all(&root);

    // `Both` mode: the overlay write fails after `gamedata/configs` landed —
    // the error names the copy that was updated, the handle keeps its old
    // binding and the landed copy is what a later read sees.
    let root = temp_root("f3-both-partial");
    write_gamedata(&root, "configs/misc/test.ltx", "[main]\r\nname = base\r\n");
    // A file where the overlay directory should be makes the overlay write fail.
    write_file(&root.join("appdata").join("configs"), "not a directory");
    let api = open_shim(&root, LtxSaveMode::Both);
    let out = eval(
        &api,
        r#"
local h = ini_file("misc\\test.ltx")
local ok, err = h:save_as("configs/misc/both.ltx")
local function has(e, s) return string.find(tostring(e), s, 1, true) ~= nil end
return table.concat({
  tostring(ok == nil),
  tostring(has(err, "updated gamedata/configs")),
  tostring(has(err, "overlay copy failed")),
  h:fname(),
}, "|")
"#,
    );
    assert_eq!(out, "true|true|true|configs/misc/test.ltx");
    assert!(
        read_gamedata(&root, "configs/misc/both.ltx").contains("name = base"),
        "the gamedata copy that landed must be reported"
    );
    // The cache of the destination was refreshed through the effective read:
    // a fresh handle sees the landed copy.
    let out = eval(&api, r#"return ini_file("misc\\both.ltx"):r_string("main", "name")"#);
    assert_eq!(out, "base");
    // Once the overlay directory is usable the save succeeds in both copies.
    std::fs::remove_file(root.join("appdata").join("configs")).expect("remove blocking file");
    let out = eval(
        &api,
        r#"
local h = ini_file("misc\\test.ltx")
local ok = h:save_as("configs/misc/both.ltx")
return tostring(ok) .. "|" .. h:fname()
"#,
    );
    assert_eq!(out, "true|configs/misc/both.ltx");
    assert!(read_gamedata(&root, "configs/misc/both.ltx").contains("name = base"));
    let overlay = root.join("appdata").join("configs").join("misc").join("both.ltx");
    assert!(std::fs::read_to_string(&overlay).expect("overlay after").contains("name = base"));
    let _ = std::fs::remove_dir_all(&root);
}
