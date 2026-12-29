//! Integration tests for `gwe.loc` / `gwe.loc_lang` / `gwe.loc_has` and the
//! host-side `LuaApi::loc` helper (localization from `gamedata/configs/text/<lang>`).

use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use gwe_lua_api::{LuaApi, LuaApiConfig};
use gwe_ui::{FontBook, NodeKind, TextShaper};

const FONT_BYTES: &[u8] = include_bytes!("../../gwe-ui/tests/fixtures/DroidSans.ttf");

static NEXT_DIR: AtomicU64 = AtomicU64::new(0);

struct TempVfs {
    root: PathBuf,
}

impl TempVfs {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "gwe-lua-api-loc-{}-{}-{}",
            std::process::id(),
            tag,
            NEXT_DIR.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("gamedata").join("scripts")).unwrap();
        Self { root: dir }
    }

    fn write(&self, relative: &str, contents: &[u8]) {
        let path = self.root.join("gamedata").join(relative);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, contents).unwrap();
    }

    fn open(&self, config: LuaApiConfig) -> LuaApi {
        LuaApi::open(&self.root, config).expect("open LuaApi")
    }
}

impl Drop for TempVfs {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

const RUS_XML: &str = r#"<string_table>
  <string id="ui_demo_title"><text>Демо интерфейса GWE</text></string>
  <string id="ui_demo_start"><text>Начать</text></string>
</string_table>"#;

const ENG_XML: &str = r#"<string_table>
  <string id="ui_demo_title"><text>GWE UI demo</text></string>
</string_table>"#;

fn eval_str(api: &LuaApi, source: &str) -> String {
    api.eval(source)
        .unwrap_or_else(|error| panic!("eval `{source}`: {error}"))
        .as_str()
        .unwrap_or_else(|| panic!("eval `{source}`: expected string"))
        .to_owned()
}

#[test]
fn loc_resolves_returns_fallback_and_keeps_unknown_ids() {
    let vfs = TempVfs::new("resolve");
    vfs.write("configs/text/rus/strings.xml", RUS_XML.as_bytes());
    vfs.write("configs/text/eng/strings.xml", ENG_XML.as_bytes());
    let api = vfs.open(LuaApiConfig::new());

    // Host helper and Lua helper agree.
    assert_eq!(api.loc_lang(), "rus");
    assert_eq!(api.loc_len(), 2);
    assert_eq!(api.loc("ui_demo_title"), "Демо интерфейса GWE");
    assert_eq!(eval_str(&api, "gwe.loc('ui_demo_start')"), "Начать");
    assert_eq!(
        eval_str(&api, "gwe.loc('ui_demo_title')"),
        "Демо интерфейса GWE"
    );
    // Unknown id: the X-Ray `translate` rule returns the id itself ...
    assert_eq!(eval_str(&api, "gwe.loc('__nope__')"), "__nope__");
    // ... unless the mod supplied a fallback literal.
    assert_eq!(
        eval_str(&api, "gwe.loc('__nope__', 'fallback text')"),
        "fallback text"
    );
    assert_eq!(eval_str(&api, "gwe.loc_lang()"), "rus");
    assert_eq!(eval_str(&api, "tostring(gwe.loc_has('ui_demo_start'))"), "true");
    assert_eq!(eval_str(&api, "tostring(gwe.loc_has('__nope__'))"), "false");
    // Non-string id is a clean Lua error, not a panic.
    assert!(api.eval("gwe.loc(42)").is_err());
}

#[test]
fn loc_language_is_configurable() {
    let vfs = TempVfs::new("lang");
    vfs.write("configs/text/rus/strings.xml", RUS_XML.as_bytes());
    vfs.write("configs/text/eng/strings.xml", ENG_XML.as_bytes());
    let api = vfs.open(LuaApiConfig::new().with_lang("eng"));
    assert_eq!(api.loc_lang(), "eng");
    assert_eq!(eval_str(&api, "gwe.loc_lang()"), "eng");
    assert_eq!(eval_str(&api, "gwe.loc('ui_demo_title')"), "GWE UI demo");
    // Missing in `eng` (no fallback language loaded): id returned unchanged.
    assert_eq!(eval_str(&api, "gwe.loc('ui_demo_start')"), "ui_demo_start");
}

#[test]
fn loc_is_usable_when_building_screen_text() {
    let vfs = TempVfs::new("screen");
    vfs.write("configs/text/rus/strings.xml", RUS_XML.as_bytes());
    vfs.write(
        "scripts/loc_mod/main.lua",
        r#"
gwe.ui.screen("loc_screen", function(v)
    v:text({ id = "title", text = gwe.loc("ui_demo_title"), font_size = 20 })
    v:text({ id = "fallback", text = gwe.loc("__missing__", "Fallback"), font_size = 16 })
end)
return {}
"#
        .as_bytes(),
    );
    let api = vfs.open(LuaApiConfig::new());
    api.load_module_vfs("loc_mod", "scripts/loc_mod/main.lua")
        .expect("load loc module");
    let tree = api.ui().tree("loc_screen").expect("tree");
    let texts: Vec<String> = tree
        .nodes()
        .iter()
        .filter_map(|node| match &node.kind {
            NodeKind::Text(text) => Some(text.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(texts, vec!["Демо интерфейса GWE", "Fallback"]);

    // The screen still lays out and draws with the localized text.
    let mut book = FontBook::new();
    book.add("DroidSans", FONT_BYTES.to_vec());
    let mut shaper = TextShaper::new(book);
    let draw = api
        .ui()
        .draw_list("loc_screen", [640.0, 480.0], 1.0, &mut shaper)
        .expect("draw loc screen");
    assert!(draw.vertex_count() > 0);
    assert!(draw.glyph_quads > 0);
}

#[test]
fn shared_ui_catalog_prefers_primary_then_english_then_literal() {
    let vfs = TempVfs::new("fallback");
    vfs.write("configs/text/rus/strings.xml", RUS_XML.as_bytes());
    vfs.write("configs/text/eng/strings.xml", ENG_XML.as_bytes());
    vfs.write("configs/text/eng/extra.xml", br#"<string_table><string id="extra"><text>Extra</text></string></string_table>"#);
    for lang in ["rus", "deu", "eng"] {
        let api = vfs.open(LuaApiConfig::new().with_lang(lang));
        assert_eq!(api.loc_lang(), lang);
        assert_eq!(api.strings().fallback_added, match lang { "rus" => 1, "deu" => 2, _ => 0 });
        assert_eq!(eval_str(&api, "gwe.loc('extra', 'missing')"), "Extra");
        assert_eq!(eval_str(&api, "tostring(gwe.loc_has('extra'))"), "true");
        assert_eq!(eval_str(&api, "gwe.loc('absent', 'literal')"), "literal");
        assert_eq!(eval_str(&api, "gwe.loc('ui_demo_title')"),
            if lang == "rus" { "Демо интерфейса GWE" } else { "GWE UI demo" });
    }
}
