//! Text decoding for GlobalWar / X-Ray config files.
//!
//! The GW install used for the port stores its UI XML and string tables as
//! UTF-8 (sometimes without a BOM and sometimes with an `encoding="windows-1251"`
//! declaration over ASCII-only content), but old X-Ray data and mods still
//! contain CP1251.  We decode UTF-8 first and fall back to a built-in CP1251
//! table, so no external encoding crate is required.

/// Detected source encoding.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Encoding {
    Utf8,
    Utf8Bom,
    Cp1251,
}

impl Encoding {
    pub fn as_str(self) -> &'static str {
        match self {
            Encoding::Utf8 => "utf-8",
            Encoding::Utf8Bom => "utf-8-bom",
            Encoding::Cp1251 => "windows-1251",
        }
    }
}

/// CP1251 mapping for bytes 0x80..=0xBF (0xC0..=0xFF is U+0410..=U+044F).
const CP1251_HIGH: [char; 64] = [
    '\u{0402}', '\u{0403}', '\u{201A}', '\u{0453}', '\u{201E}', '\u{2026}', '\u{2020}', '\u{2021}',
    '\u{20AC}', '\u{2030}', '\u{0409}', '\u{2039}', '\u{040A}', '\u{040C}', '\u{040B}', '\u{040F}',
    '\u{0452}', '\u{2018}', '\u{2019}', '\u{201C}', '\u{201D}', '\u{2022}', '\u{2013}', '\u{2014}',
    '\u{0098}', '\u{2122}', '\u{0459}', '\u{203A}', '\u{045A}', '\u{045C}', '\u{045B}', '\u{045F}',
    '\u{00A0}', '\u{040E}', '\u{045E}', '\u{0408}', '\u{00A4}', '\u{0490}', '\u{00A6}', '\u{00A7}',
    '\u{0401}', '\u{00A9}', '\u{0404}', '\u{00AB}', '\u{00AC}', '\u{00AD}', '\u{00AE}', '\u{0407}',
    '\u{00B0}', '\u{00B1}', '\u{0406}', '\u{0456}', '\u{0491}', '\u{00B5}', '\u{00B6}', '\u{00B7}',
    '\u{0451}', '\u{2116}', '\u{0454}', '\u{00BB}', '\u{0458}', '\u{0405}', '\u{0455}', '\u{0457}',
];

/// Decode raw file bytes as UTF-8 (with or without BOM) or CP1251.
pub fn decode_bytes(bytes: &[u8]) -> (String, Encoding) {
    if bytes.starts_with(&[0xEF, 0xBB, 0xBF]) {
        let rest = &bytes[3..];
        let text = match std::str::from_utf8(rest) {
            Ok(s) => s.to_string(),
            Err(_) => String::from_utf8_lossy(rest).into_owned(),
        };
        return (text, Encoding::Utf8Bom);
    }
    if let Ok(s) = std::str::from_utf8(bytes) {
        return (s.to_string(), Encoding::Utf8);
    }
    (decode_cp1251(bytes), Encoding::Cp1251)
}

/// Decode CP1251 bytes into a Rust `String`.
pub fn decode_cp1251(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len());
    for &b in bytes {
        if b < 0x80 {
            out.push(b as char);
        } else if b < 0xC0 {
            out.push(CP1251_HIGH[(b - 0x80) as usize]);
        } else {
            // 0xC0..=0xFF -> U+0410..=U+044F (А..я)
            let cp = 0x0410u32 + (b as u32 - 0xC0);
            out.push(char::from_u32(cp).unwrap_or('\u{FFFD}'));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn utf8_and_bom() {
        let (s, e) = decode_bytes("Привет".as_bytes());
        assert_eq!(s, "Привет");
        assert_eq!(e, Encoding::Utf8);
        let mut bom = vec![0xEF, 0xBB, 0xBF];
        bom.extend_from_slice("Мир".as_bytes());
        let (s, e) = decode_bytes(&bom);
        assert_eq!(s, "Мир");
        assert_eq!(e, Encoding::Utf8Bom);
    }

    #[test]
    fn cp1251_fallback() {
        // "Привет, мир! №1" in windows-1251
        let bytes: &[u8] = &[
            0xCF, 0xF0, 0xE8, 0xE2, 0xE5, 0xF2, 0x2C, 0x20, 0xEC, 0xE8, 0xF0, 0x21, 0x20, 0xB9,
            0x31,
        ];
        let (s, e) = decode_bytes(bytes);
        assert_eq!(e, Encoding::Cp1251);
        assert_eq!(s, "Привет, мир! №1");
    }
}
