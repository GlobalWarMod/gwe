//! LTX writer: encodings, line endings, serialisation and write targets.
//!
//! `gwe-assets` used to read `.ltx` only. Plan 50 §4 needs the opposite
//! direction for the Lua `ini_file` API (`w_string` / `remove_line` /
//! `truncate` / `save_as`):
//!
//! * [`LtxTextStyle`] — byte encoding + line ending of the file on disk;
//! * [`LtxDocument::to_ltx`] — full serialisation of a parsed document
//!   (`#include` directives first, then sections in document order);
//! * [`LtxWriteTarget`] — where a save may go: [`MemorySink`] (tests,
//!   `create_ini_file`), [`AppDataTarget`] (the writable `appdata` overlay) or
//!   [`GamedataConfigsTarget`] (the game's own `gamedata/configs` tree, as the
//!   GW scripts write it — plan 50 §10 п.7);
//! * [`LtxSaveMode`] / [`LtxSaveTarget`] — explicit choice between the
//!   `appdata` overlay, `gamedata/configs` or both;
//! * [`LtxFile`] — a document bound to a virtual path: read → edit
//!   ([`crate::LtxEditor`]) → write.
//!
//! The game `gamedata` tree is **read-only by default**: [`AppDataTarget`]
//! refuses to write outside its overlay root, and the only way into `gamedata`
//! is the explicit [`GamedataConfigsTarget`], which accepts nothing outside
//! `<root>/gamedata/configs`. Both targets reject `..`, absolute paths, drive
//! prefixes, NUL and `$game_config$`-style aliases (the caller resolves the
//! engine alias to a virtual `configs/...` path first). Existing files are
//! edited line by line through [`crate::LtxEditor`]; a full rewrite through
//! [`LtxDocument::to_ltx`] is meant for new or rebuilt documents.

use thiserror::Error;

use crate::ltx::LtxDocument;
use crate::ltx_edit::LtxEditor;
use crate::vfs::{AssetError, AssetRoot};

pub use crate::ltx_targets::{
    AppDataTarget, GamedataConfigsTarget, LtxSaveMode, LtxSaveTarget, MemorySink,
};

/// Maximum size in bytes of an LTX document accepted by a write target (8 MiB).
///
/// The largest GW config (`faction_editor_config.ltx`) is ~350 KiB, so the
/// limit is far above real data and only stops runaway writes.
pub const MAX_LTX_WRITE_BYTES: usize = 8 * 1024 * 1024;

/// Byte encoding of an LTX file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum LtxEncoding {
    /// UTF-8 without BOM. This is what the GW configs use.
    #[default]
    Utf8,
    /// UTF-8 with a leading BOM (`EF BB BF`); one GW config has one.
    Utf8Bom,
    /// Legacy single-byte encoding (CP1251): bytes are mapped 1:1 to the code
    /// points `U+0000..=U+00FF` on read (see [`crate::decode_text`]), so
    /// untouched text round-trips byte-for-byte. Characters above `U+00FF`
    /// are written through the CP1251 table; unmappable ones become `?`.
    Cp1251,
}

/// Line terminator of an LTX file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum LtxLineEnding {
    /// `\n` (Unix).
    Lf,
    /// `\r\n` (Windows / X-Ray; the default, and what GW configs use).
    #[default]
    CrLf,
}

impl LtxLineEnding {
    /// The terminator as a string slice.
    pub fn as_str(self) -> &'static str {
        match self {
            LtxLineEnding::Lf => "\n",
            LtxLineEnding::CrLf => "\r\n",
        }
    }
}

/// Encoding + line ending of an LTX file on disk.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct LtxTextStyle {
    /// Byte encoding of the file.
    pub encoding: LtxEncoding,
    /// Line terminator of the file.
    pub line_ending: LtxLineEnding,
}

impl LtxTextStyle {
    /// UTF-8 + CRLF (the GW config convention).
    pub fn new() -> Self {
        Self::default()
    }

    /// Set the encoding.
    pub fn with_encoding(mut self, encoding: LtxEncoding) -> Self {
        self.encoding = encoding;
        self
    }

    /// Set the line ending.
    pub fn with_line_ending(mut self, line_ending: LtxLineEnding) -> Self {
        self.line_ending = line_ending;
        self
    }
}

/// Detect the line ending of raw LTX bytes.
///
/// CRLF when the first `\n` is preceded by `\r`, LF otherwise; CRLF (the
/// engine convention) when the data has no newline at all.
pub fn detect_line_ending(bytes: &[u8]) -> LtxLineEnding {
    match bytes.iter().position(|&b| b == b'\n') {
        Some(0) => LtxLineEnding::Lf,
        Some(i) if bytes[i - 1] == b'\r' => LtxLineEnding::CrLf,
        Some(_) => LtxLineEnding::Lf,
        None => LtxLineEnding::CrLf,
    }
}

/// Decode raw LTX bytes and detect the style they were stored with.
///
/// The text decoding is the same as [`crate::decode_text`] (UTF-8 when the
/// bytes are valid, otherwise a byte-for-byte `U+0000..=U+00FF` mapping), so a
/// document parsed through this function holds exactly the characters the
/// parser sees. A UTF-8 BOM is stripped from the text and reported in the
/// returned style ([`LtxEncoding::Utf8Bom`]).
pub fn decode_ltx_bytes(bytes: &[u8]) -> (String, LtxTextStyle) {
    let (bom, rest) = match bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]) {
        Some(rest) => (true, rest),
        None => (false, bytes),
    };
    let (text, encoding) = match std::str::from_utf8(rest) {
        Ok(s) => (
            s.to_owned(),
            if bom {
                LtxEncoding::Utf8Bom
            } else {
                LtxEncoding::Utf8
            },
        ),
        Err(_) => (
            rest.iter().map(|&b| b as char).collect::<String>(),
            LtxEncoding::Cp1251,
        ),
    };
    let line_ending = detect_line_ending(rest);
    (
        text,
        LtxTextStyle {
            encoding,
            line_ending,
        },
    )
}

/// Encode LTX text with `encoding`; a BOM is prepended for
/// [`LtxEncoding::Utf8Bom`].
pub fn encode_ltx_text(text: &str, encoding: LtxEncoding) -> Vec<u8> {
    match encoding {
        LtxEncoding::Utf8 => text.as_bytes().to_vec(),
        LtxEncoding::Utf8Bom => {
            let mut out = Vec::with_capacity(text.len() + 3);
            out.extend_from_slice(&[0xEF, 0xBB, 0xBF]);
            out.extend_from_slice(text.as_bytes());
            out
        }
        LtxEncoding::Cp1251 => text.chars().map(|c| cp1251_byte(c).unwrap_or(b'?')).collect(),
    }
}

/// One CP1251 byte for a character.
///
/// `U+0000..=U+00FF` keep their own byte (the read side maps bytes 1:1, so
/// untouched text round-trips exactly); Cyrillic `U+0410..=U+044F`, `Ё`/`ё`
/// and the common CP1251 punctuation are mapped through the table. `None` for
/// characters CP1251 cannot represent.
fn cp1251_byte(ch: char) -> Option<u8> {
    let code = ch as u32;
    if code < 0x100 {
        return Some(code as u8);
    }
    match code {
        0x0401 => Some(0xA8),
        0x0451 => Some(0xB8),
        0x0410..=0x044F => Some(0xC0 + (code - 0x0410) as u8),
        0x2116 => Some(0xB9),
        0x2013 => Some(0x96),
        0x2014 => Some(0x97),
        0x2018 => Some(0x91),
        0x2019 => Some(0x92),
        0x201C => Some(0x93),
        0x201D => Some(0x94),
        0x2026 => Some(0x85),
        _ => None,
    }
}

impl LtxDocument {
    /// Serialise the document as LTX text.
    ///
    /// Layout: every `#include "name"` directive recorded by the parser
    /// first, a blank line, then the sections in document order; inside a
    /// section every key is written as `key = value` (`key =` for an empty
    /// value) and a blank line closes the section, like `CInifile::save_as`.
    /// A section with base sections keeps its `[section]:base1,base2` header.
    ///
    /// Caveat: the parser copies the items of base sections into the section,
    /// so a full rewrite materialises inherited keys (the values stay the
    /// same, the inheritance is flattened). Existing files should be edited
    /// through [`crate::LtxEditor`], which keeps the file as written.
    pub fn to_ltx(&self, style: LtxTextStyle) -> String {
        let eol = style.line_ending.as_str();
        let mut out = String::new();
        for inc in self.includes() {
            out.push_str("#include \"");
            out.push_str(inc);
            out.push('"');
            out.push_str(eol);
        }
        if !self.includes().is_empty() && !self.is_empty() {
            out.push_str(eol);
        }
        for section in self.sections() {
            out.push('[');
            out.push_str(&section.name);
            out.push(']');
            if !section.base.is_empty() {
                out.push(':');
                out.push_str(&section.base.join(","));
            }
            out.push_str(eol);
            for (key, value) in section.items() {
                if key.is_empty() {
                    // A nameless item: the engine writes the bare value.
                    out.push_str(value);
                } else {
                    out.push_str(key);
                    out.push_str(" =");
                    if !value.is_empty() {
                        out.push(' ');
                        out.push_str(value);
                    }
                }
                out.push_str(eol);
            }
            out.push_str(eol);
        }
        out
    }

    /// [`LtxDocument::to_ltx`] encoded with the style's encoding (a BOM is
    /// prepended for [`LtxEncoding::Utf8Bom`]).
    pub fn to_ltx_bytes(&self, style: LtxTextStyle) -> Vec<u8> {
        encode_ltx_text(&self.to_ltx(style), style.encoding)
    }
}

/// Errors of an LTX write.
#[derive(Debug, Error)]
pub enum LtxWriteError {
    /// The target refuses writes (a read-only sink).
    #[error("ltx write target '{0}' is read-only")]
    ReadOnly(String),
    /// The virtual path is not writable (traversal, absolute path, alias,
    /// empty name, ...).
    #[error("ltx path '{path}' is not writable: {reason}")]
    InvalidPath {
        /// The rejected path.
        path: String,
        /// Why it was rejected.
        reason: String,
    },
    /// The document exceeds [`MAX_LTX_WRITE_BYTES`].
    #[error("ltx document is {size} bytes, the limit is {limit}")]
    TooLarge {
        /// Requested size in bytes.
        size: usize,
        /// Configured limit in bytes.
        limit: usize,
    },
    /// Filesystem error with the physical path.
    #[error("i/o error on '{path}': {source}")]
    Io {
        /// Physical path.
        path: String,
        /// Underlying error.
        #[source]
        source: std::io::Error,
    },
}

/// Destination of an LTX write (`save` / `save_as`, plan 50 §4.4).
///
/// The game `gamedata` root is read-only except for the explicit
/// [`GamedataConfigsTarget`]: an implementation must only accept paths inside
/// its own writable area (the `appdata` overlay, `gamedata/configs` or
/// memory).
pub trait LtxWriteTarget {
    /// Short label for diagnostics (`memory`, `appdata:<path>`,
    /// `gamedata-configs:<path>`).
    fn label(&self) -> String;

    /// Write `bytes` to the virtual path `vpath`.
    fn write(&self, vpath: &str, bytes: &[u8]) -> Result<(), LtxWriteError>;
}

/// Normalise a write path: `/`-separated components, no `..`, no drive
/// prefix, no absolute path, no NUL, at least one component (a file name).
pub(crate) fn normalize_write_path(vpath: &str) -> Result<Vec<String>, LtxWriteError> {
    if vpath.starts_with('/') || vpath.starts_with('\\') {
        return Err(LtxWriteError::InvalidPath {
            path: vpath.to_owned(),
            reason: "absolute paths are not allowed".to_owned(),
        });
    }
    let comps = AssetRoot::normalize(vpath).map_err(|e| match e {
        AssetError::InvalidPath(path, reason) => LtxWriteError::InvalidPath {
            path,
            reason: reason.to_owned(),
        },
        other => LtxWriteError::InvalidPath {
            path: vpath.to_owned(),
            reason: other.to_string(),
        },
    })?;
    if comps.is_empty() {
        return Err(LtxWriteError::InvalidPath {
            path: vpath.to_owned(),
            reason: "empty path (a file name is required)".to_owned(),
        });
    }
    Ok(comps)
}

/// An LTX file bound to a virtual path: read → edit → write.
///
/// Mirrors the Lua `ini_file` handle of plan 50 §4: the file is read once
/// ([`LtxFile::read`] / [`LtxFile::from_bytes`]), edits go through the
/// line-preserving [`LtxEditor`] ([`LtxFile::editor_mut`]), and only an
/// explicit [`LtxFile::save`] / [`LtxFile::save_as`] writes bytes to a
/// [`LtxWriteTarget`]. The engine's `~CInifile` auto-save (`save_at_end`) is
/// deliberately not reproduced — the handle flags belong to the Lua adapter.
#[derive(Debug, Clone)]
pub struct LtxFile {
    path: String,
    editor: LtxEditor,
}

impl LtxFile {
    /// Read `virtual_path` from an [`AssetRoot`] and detect its encoding.
    pub fn read(root: &AssetRoot, virtual_path: &str) -> Result<Self, AssetError> {
        let bytes = root.read(virtual_path)?;
        Ok(Self {
            path: virtual_path.replace('\\', "/"),
            editor: LtxEditor::from_bytes(&bytes),
        })
    }

    /// Wrap raw bytes read elsewhere (a VFS layer, a location-pack file).
    pub fn from_bytes(virtual_path: &str, bytes: &[u8]) -> Self {
        Self {
            path: virtual_path.replace('\\', "/"),
            editor: LtxEditor::from_bytes(bytes),
        }
    }

    /// Wrap an existing editor under `virtual_path`.
    pub fn from_editor(virtual_path: &str, editor: LtxEditor) -> Self {
        Self {
            path: virtual_path.replace('\\', "/"),
            editor,
        }
    }

    /// The virtual path the file was read from.
    pub fn path(&self) -> &str {
        &self.path
    }

    /// Read-only view of the editor.
    pub fn editor(&self) -> &LtxEditor {
        &self.editor
    }

    /// Mutable editor; all edits go through it.
    pub fn editor_mut(&mut self) -> &mut LtxEditor {
        &mut self.editor
    }

    /// Clone the file under a new virtual path (what `save_as` does to the
    /// engine handle after a successful write).
    pub fn with_path(&self, virtual_path: &str) -> Self {
        Self {
            path: virtual_path.replace('\\', "/"),
            editor: self.editor.clone(),
        }
    }

    /// Split into the virtual path and the editor.
    pub fn into_parts(self) -> (String, LtxEditor) {
        (self.path, self.editor)
    }

    /// Write the current text to `target` under the file's own path.
    pub fn save(&self, target: &dyn LtxWriteTarget) -> Result<(), LtxWriteError> {
        target.write(&self.path, &self.editor.to_bytes())
    }

    /// Write the current text to `target` under `virtual_path`; the file's
    /// own path is not changed (call [`LtxFile::with_path`] to rebind).
    pub fn save_as(
        &self,
        target: &dyn LtxWriteTarget,
        virtual_path: &str,
    ) -> Result<(), LtxWriteError> {
        target.write(virtual_path, &self.editor.to_bytes())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::{Path, PathBuf};

    #[test]
    fn cp1251_table_round_trips_latin1_and_maps_cyrillic() {
        // Bytes above 0x7F were read as U+0080..U+00FF: they keep their byte.
        assert_eq!(cp1251_byte('\u{00C0}'), Some(0xC0));
        assert_eq!(cp1251_byte('\u{00FF}'), Some(0xFF));
        // Cyrillic written by a caller goes through the CP1251 table.
        assert_eq!(cp1251_byte('\u{0410}'), Some(0xC0), "А");
        assert_eq!(cp1251_byte('\u{044F}'), Some(0xFF), "я");
        assert_eq!(cp1251_byte('\u{0401}'), Some(0xA8), "Ё");
        assert_eq!(cp1251_byte('\u{0451}'), Some(0xB8), "ё");
        assert_eq!(cp1251_byte('\u{2116}'), Some(0xB9), "№");
        assert_eq!(cp1251_byte('\u{2014}'), Some(0x97), "—");
        assert_eq!(cp1251_byte('中'), None);
        assert_eq!(cp1251_byte('中'), None);
        let bytes = encode_ltx_text("[s]\nключ = значение\n", LtxEncoding::Cp1251);
        assert_eq!(&bytes[4..8], &[0xEA, 0xEB, 0xFE, 0xF7], "ключ in CP1251");
        assert_eq!(encode_ltx_text("x", LtxEncoding::Utf8Bom)[..3], [0xEF, 0xBB, 0xBF]);
    }

    #[test]
    fn style_detection_covers_utf8_bom_cp1251_and_line_endings() {
        let (text, style) = decode_ltx_bytes(b"[s]\r\nk = v\r\n");
        assert_eq!(text, "[s]\r\nk = v\r\n");
        assert_eq!(style.encoding, LtxEncoding::Utf8);
        assert_eq!(style.line_ending, LtxLineEnding::CrLf);

        let (text, style) = decode_ltx_bytes(b"\xEF\xBB\xBF[s]\nk = v\n");
        assert_eq!(text, "[s]\nk = v\n");
        assert_eq!(style.encoding, LtxEncoding::Utf8Bom);
        assert_eq!(style.line_ending, LtxLineEnding::Lf);

        // Invalid UTF-8 (CP1251 bytes) is kept byte-for-byte.
        let raw = b"[s]\r\nk = \xEA\xEB\xFE\xF7\r\n";
        let (text, style) = decode_ltx_bytes(raw);
        assert_eq!(style.encoding, LtxEncoding::Cp1251);
        assert_eq!(encode_ltx_text(&text, style.encoding), raw.to_vec());

        assert_eq!(detect_line_ending(b"no newline"), LtxLineEnding::CrLf);
        assert_eq!(detect_line_ending(b"\n"), LtxLineEnding::Lf);
    }

    #[test]
    fn document_serialisation_writes_includes_sections_and_bases() {
        let doc = LtxDocument::parse("#include \"a.ltx\"\n[one]:base\nk = v\nempty =\nflag\n");
        let text = doc.to_ltx(LtxTextStyle::new().with_line_ending(LtxLineEnding::Lf));
        assert_eq!(
            text,
            "#include \"a.ltx\"\n\n[one]:base\nk = v\nempty =\nflag =\n\n"
        );
        // Round trip through the parser keeps the values.
        let again = LtxDocument::parse(&text);
        assert_eq!(again.get("one", "k"), Some("v"));
        assert_eq!(again.get("one", "empty"), Some(""));
        assert_eq!(again.get("one", "flag"), Some(""));
        assert_eq!(again.includes(), &["a.ltx".to_owned()]);
    }

    #[test]
    fn memory_sink_validates_paths_and_size() {
        let sink = MemorySink::new();
        sink.write("configs/a.ltx", b"[s]\n").unwrap();
        assert!(sink.contains("configs/a.ltx"));
        assert_eq!(sink.get_text("configs/a.ltx").as_deref(), Some("[s]\n"));
        assert_eq!(sink.paths(), vec!["configs/a.ltx".to_owned()]);
        assert!(matches!(sink.write("../x.ltx", b""), Err(LtxWriteError::InvalidPath { .. })));
        assert!(matches!(sink.write("C:/x.ltx", b""), Err(LtxWriteError::InvalidPath { .. })));
        let huge = vec![b'x'; MAX_LTX_WRITE_BYTES + 1];
        assert!(matches!(sink.write("configs/big.ltx", &huge), Err(LtxWriteError::TooLarge { .. })));
        assert_eq!(sink.len(), 1);
    }

    #[test]
    fn appdata_target_maps_and_rejects_paths() {
        let target = AppDataTarget::new("overlay-root").unwrap();
        assert_eq!(target.resolve("configs/x.ltx").unwrap(), PathBuf::from("overlay-root/configs/x.ltx"));
        assert_eq!(target.resolve("$profile$/a/b.ltx").unwrap(), PathBuf::from("overlay-root/a/b.ltx"));
        assert_eq!(
            target.resolve("$addon_data$/my_addon/x.ltx").unwrap(),
            PathBuf::from("overlay-root/addons/my_addon/x.ltx")
        );
        for bad in [
            "$game_config$/x.ltx",
            "$game_data$/x.ltx",
            "$addon$/my_addon/x.ltx",
            "gamedata/configs/x.ltx",
            "configs/../../x.ltx",
            "C:/x.ltx",
            "$profile$/",
            "",
        ] {
            assert!(
                matches!(target.resolve(bad), Err(LtxWriteError::InvalidPath { .. })),
                "{bad} must be rejected"
            );
        }
        assert!(matches!(AppDataTarget::new("root/GAMEDATA"), Err(LtxWriteError::InvalidPath { .. })));
    }

    #[test]
    fn gamedata_configs_target_maps_and_rejects_paths() {
        let target = GamedataConfigsTarget::new("game-root").unwrap();
        let configs = PathBuf::from("game-root").join("gamedata").join("configs");
        assert_eq!(target.root(), Path::new("game-root"));
        assert_eq!(target.configs_dir(), configs.as_path());
        assert_eq!(
            target.resolve("system.ltx").unwrap(),
            configs.join("system.ltx")
        );
        assert_eq!(
            target.resolve("misc/trade/trade_zat_vnz.ltx").unwrap(),
            configs.join("misc/trade/trade_zat_vnz.ltx")
        );
        assert_eq!(
            target.resolve("configs/fonts.ltx").unwrap(),
            configs.join("fonts.ltx")
        );
        assert_eq!(
            target.resolve("gamedata/configs/fonts.ltx").unwrap(),
            configs.join("fonts.ltx")
        );
        assert_eq!(
            target.resolve("GAMEDATA\\Configs\\plugins\\xr_sound.ltx").unwrap(),
            configs.join("plugins/xr_sound.ltx")
        );
        assert_eq!(
            target.label(),
            format!("gamedata-configs:{}", configs.display())
        );
        for bad in [
            "",
            "/",
            "/etc/x.ltx",
            "\\abs.ltx",
            "C:/x.ltx",
            "C:\\x.ltx",
            "../x.ltx",
            "configs/../../x.ltx",
            "gamedata/../x.ltx",
            "gamedata/plugins/x.ltx",
            "gamedata/scripts/x.ltx",
            "gamedata/x.ltx",
            "gamedata",
            "gamedata/configs",
            "gamedata/configs/",
            "configs",
            "configs/",
            "$game_config$/x.ltx",
            "$game_data$/x.ltx",
            "$addon$/my_addon/x.ltx",
            "$addon_data$/my_addon/x.ltx",
            "$profile$/x.ltx",
            "a\0b.ltx",
            "configs/a:b.ltx",
            "configs/a*b.ltx",
            "configs/CON.ltx",
            "configs/trailing.",
        ] {
            assert!(
                matches!(target.resolve(bad), Err(LtxWriteError::InvalidPath { .. })),
                "{bad} must be rejected"
            );
        }
        // The gamedata directory itself is accepted as the root.
        let inside = GamedataConfigsTarget::new("game-root/gamedata").unwrap();
        assert_eq!(inside.configs_dir(), configs.as_path());
        assert_eq!(
            inside.resolve("system.ltx").unwrap(),
            configs.join("system.ltx")
        );
        assert!(matches!(
            GamedataConfigsTarget::new("game-root/gamedata/configs"),
            Err(LtxWriteError::InvalidPath { .. })
        ));
        assert!(matches!(
            GamedataConfigsTarget::new(""),
            Err(LtxWriteError::InvalidPath { .. })
        ));
    }

    #[test]
    fn save_target_mode_routes_and_rejects_non_configs_for_both() {
        let mut target =
            LtxSaveTarget::new("overlay-root", "game-root", LtxSaveMode::AppData).unwrap();
        let configs = PathBuf::from("game-root").join("gamedata").join("configs");
        assert_eq!(target.mode(), LtxSaveMode::AppData);
        assert_eq!(target.label(), "appdata:overlay-root");
        target.set_mode(LtxSaveMode::GamedataConfigs);
        assert_eq!(target.label(), format!("gamedata-configs:{}", configs.display()));
        target.set_mode(LtxSaveMode::Both);
        assert_eq!(
            target.label(),
            format!(
                "both(gamedata-configs:{}, appdata:overlay-root)",
                configs.display()
            )
        );
        // Both needs a `configs/...` path: both targets map it the same way.
        for bad in [
            "system.ltx",
            "gamedata/configs/x.ltx",
            "$profile$/x.ltx",
            "../x.ltx",
        ] {
            assert!(
                matches!(target.write(bad, b"[s]\n"), Err(LtxWriteError::InvalidPath { .. })),
                "{bad} must be rejected in Both mode"
            );
        }
        assert_eq!(LtxSaveMode::AppData.as_str(), "appdata");
        assert_eq!(LtxSaveMode::GamedataConfigs.as_str(), "gamedata-configs");
        assert_eq!(LtxSaveMode::Both.as_str(), "both");
    }

}
