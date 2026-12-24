//! X-Ray / GlobalWar render preset parser (`rspec_*.ltx`, `shaders_new_*.ltx`,
//! `shaders_vanilla.ltx`).
//!
//! The preset files are **sectionless** `key value` lists (`r2_sun off`,
//! `r2_dof -0.4,1.4,500`, `ssfx_gloss_minmax (0.6, 0.9, 0.0)`). To reuse the
//! project LTX parser (`gwe_assets::ltx`) the text is normalised first: a
//! synthetic `[rspec]` section header is prepended and `key value` lines
//! without `=` get an explicit `=` inserted after the first token. Comments
//! (`;`, `//`), quoting and whitespace rules remain the LTX parser's.
//!
//! Values are typed by syntax into [`PresetValue`]: `on/off/true/false/yes/no`
//! → `Bool`, integer literals → `Int(i32)`, finite real literals → `Float(f32)`,
//! everything else (enumerations like `st_opt_low`, `auto`, comma/brace lists)
//! → `Str`. Consumers coerce as needed (`get_f32`, `get_bool`, ...).

use std::collections::BTreeMap;
use std::path::Path;

use gwe_assets::ltx::LtxDocument;

/// `--rpreset <name>` names accepted by the CLI (`gamedata/configs/rspec_<name>.ltx`).
pub const RPRESET_NAMES: &[&str] = &[
    "minimum",
    "low",
    "default",
    "high",
    "extreme",
    "gw_competitive",
];

/// Preset keys the current GWE forward renderer actually applies (see
/// `apply_preset_to_config` in `gwe-app`). Every other key is recorded and
/// reported as reserved for the deferred-lite / special families.
pub const APPLIED_KEYS: &[&str] = &[
    "r2_sun",
    "r2_sun_far",
    "r2_sun_quality",
    "r2_sun_lumscale",
    "r2_sun_lumscale_amb",
    "r2_tonemap",
];

/// One typed preset value.
#[derive(Clone, Debug, PartialEq)]
pub enum PresetValue {
    Bool(bool),
    Int(i32),
    Float(f32),
    /// Strings, enumerations (`st_opt_low`, `auto`) and comma/parenthesised
    /// numeric lists (`r2_dof`, `ssfx_*`).
    Str(String),
}

impl PresetValue {
    /// Parses a raw value token by syntax (see the module docs).
    pub fn parse(raw: &str) -> Self {
        let v = raw.trim().trim_matches('"');
        match v.to_ascii_lowercase().as_str() {
            "on" | "true" | "yes" => return PresetValue::Bool(true),
            "off" | "false" | "no" => return PresetValue::Bool(false),
            _ => {}
        }
        if let Ok(i) = v.parse::<i32>() {
            return PresetValue::Int(i);
        }
        if let Ok(f) = v.parse::<f32>() {
            if f.is_finite() {
                return PresetValue::Float(f);
            }
        }
        PresetValue::Str(v.to_string())
    }

    /// Type name: `bool`, `i32`, `f32` or `string`.
    pub fn type_name(&self) -> &'static str {
        match self {
            PresetValue::Bool(_) => "bool",
            PresetValue::Int(_) => "i32",
            PresetValue::Float(_) => "f32",
            PresetValue::Str(_) => "string",
        }
    }

    pub fn as_bool(&self) -> Option<bool> {
        match self {
            PresetValue::Bool(b) => Some(*b),
            PresetValue::Str(s) => match s.to_ascii_lowercase().as_str() {
                "on" | "true" | "yes" => Some(true),
                "off" | "false" | "no" => Some(false),
                _ => None,
            },
            _ => None,
        }
    }

    pub fn as_i32(&self) -> Option<i32> {
        match self {
            PresetValue::Int(i) => Some(*i),
            PresetValue::Float(f) if f.fract() == 0.0 => Some(*f as i32),
            _ => None,
        }
    }

    pub fn as_f32(&self) -> Option<f32> {
        match self {
            PresetValue::Float(f) => Some(*f),
            PresetValue::Int(i) => Some(*i as f32),
            PresetValue::Str(s) => s.trim().parse::<f32>().ok().filter(|f| f.is_finite()),
            PresetValue::Bool(_) => None,
        }
    }

    pub fn as_str(&self) -> Option<&str> {
        match self {
            PresetValue::Str(s) => Some(s.as_str()),
            _ => None,
        }
    }

    /// Parses a comma / parenthesis separated float list (`0.4,1.4,500` or
    /// `(0.6, 0.9, 0.0)`); `None` when any token is not a finite number.
    pub fn as_floats(&self) -> Option<Vec<f32>> {
        let text = match self {
            PresetValue::Str(s) => s.as_str(),
            PresetValue::Int(_) | PresetValue::Float(_) => return Some(vec![self.as_f32()?]),
            PresetValue::Bool(_) => return None,
        };
        let body = text
            .trim()
            .trim_start_matches('(')
            .trim_end_matches(')');
        if body.is_empty() {
            return None;
        }
        let mut out = Vec::new();
        for tok in body.split(',') {
            let v: f32 = tok.trim().parse().ok()?;
            if !v.is_finite() {
                return None;
            }
            out.push(v);
        }
        Some(out)
    }
}

/// A parsed render preset: typed key/values plus their source file.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct RenderPreset {
    /// Source files in load order (paths as given by the caller).
    pub sources: Vec<String>,
    /// Key → value (keys lower-cased, `BTreeMap` keeps the order stable).
    pub keys: BTreeMap<String, PresetValue>,
    /// Key → source file it was last defined in.
    pub source_of: BTreeMap<String, String>,
    /// Non-fatal parser diagnostics.
    pub warnings: Vec<String>,
}

/// Alias matching the roadmap wording (`RenderPreset`/`RenderSpec`).
pub type RenderSpec = RenderPreset;

impl RenderPreset {
    /// Parses a preset text. `source` is recorded as the origin of the keys.
    pub fn parse_str(source: &str, text: &str) -> Self {
        let wrapped = preset_text_to_ltx(text);
        let doc = LtxDocument::parse(&wrapped);
        let mut out = RenderPreset {
            sources: vec![source.to_string()],
            ..Default::default()
        };
        for w in doc.warnings() {
            out.warnings.push(format!("{source}: {w}"));
        }
        if let Some(section) = doc.section("rspec") {
            for (key, value) in section.items() {
                let key = key.trim().to_ascii_lowercase();
                if key.is_empty() || key.starts_with('#') {
                    continue;
                }
                out.keys.insert(key.clone(), PresetValue::parse(value));
                out.source_of.insert(key, source.to_string());
            }
        } else {
            out.warnings.push(format!("{source}: no keys found"));
        }
        out
    }

    /// Reads and parses a preset file (lossy UTF-8: comments may be CP1251).
    pub fn from_file(path: &Path) -> Result<Self, String> {
        let bytes =
            std::fs::read(path).map_err(|e| format!("cannot read {}: {e}", path.display()))?;
        let text = String::from_utf8_lossy(&bytes);
        Ok(Self::parse_str(&path.display().to_string(), &text))
    }

    /// Overlays `other` on top of `self`: keys of `other` win and keep their
    /// own source file.
    pub fn merge(&mut self, other: RenderPreset) {
        for src in other.sources {
            if !self.sources.contains(&src) {
                self.sources.push(src);
            }
        }
        for (key, value) in other.keys {
            if let Some(src) = other.source_of.get(&key) {
                self.source_of.insert(key.clone(), src.clone());
            }
            self.keys.insert(key, value);
        }
        self.warnings.extend(other.warnings);
    }

    /// Typed value of a key.
    pub fn get(&self, key: &str) -> Option<&PresetValue> {
        self.keys.get(&key.to_ascii_lowercase())
    }

    pub fn get_bool(&self, key: &str) -> Option<bool> {
        self.get(key).and_then(PresetValue::as_bool)
    }

    pub fn get_i32(&self, key: &str) -> Option<i32> {
        self.get(key).and_then(PresetValue::as_i32)
    }

    pub fn get_f32(&self, key: &str) -> Option<f32> {
        self.get(key).and_then(PresetValue::as_f32)
    }

    pub fn get_str(&self, key: &str) -> Option<&str> {
        self.get(key).and_then(PresetValue::as_str)
    }

    /// Source file the key came from.
    pub fn source_of(&self, key: &str) -> Option<&str> {
        self.source_of
            .get(&key.to_ascii_lowercase())
            .map(String::as_str)
    }

    /// All keys in sorted order.
    pub fn keys(&self) -> impl Iterator<Item = &str> {
        self.keys.keys().map(String::as_str)
    }

    /// Number of keys.
    pub fn len(&self) -> usize {
        self.keys.len()
    }

    pub fn is_empty(&self) -> bool {
        self.keys.is_empty()
    }

    /// Counts of keys per value type name (`bool`, `i32`, `f32`, `string`).
    pub fn type_counts(&self) -> BTreeMap<&'static str, usize> {
        let mut out: BTreeMap<&'static str, usize> = BTreeMap::new();
        for v in self.keys.values() {
            *out.entry(v.type_name()).or_insert(0) += 1;
        }
        out
    }

    /// Keys present in the preset that the current renderer applies.
    pub fn applied_keys(&self) -> Vec<&str> {
        self.keys()
            .filter(|k| is_applied_key(k))
            .collect()
    }

    /// Keys present in the preset that are recorded but reserved (no GWE
    /// consumer yet: deferred-lite, SSAO, DOF, bloom, MSAA, ...).
    pub fn reserved_keys(&self) -> Vec<&str> {
        self.keys().filter(|k| !is_applied_key(k)).collect()
    }
}

/// Whether `key` is consumed by the current GWE renderer.
pub fn is_applied_key(key: &str) -> bool {
    let k = key.trim().to_ascii_lowercase();
    APPLIED_KEYS.contains(&k.as_str())
}

/// Maps an X-Ray shadow quality token (`st_opt_*`) to the GWE PCF radius
/// (`0` = 1×1, `1` = 3×3, `2` = 5×5); `None` for unknown tokens.
pub fn shadow_quality_to_pcf(value: &PresetValue) -> Option<u32> {
    let text = match value {
        PresetValue::Str(s) => s.trim().to_ascii_lowercase(),
        PresetValue::Bool(false) => "off".to_string(),
        PresetValue::Bool(true) => "low".to_string(),
        _ => return None,
    };
    match text.as_str() {
        "off" | "st_opt_off" => Some(0),
        "low" | "st_opt_low" => Some(0),
        "medium" | "st_opt_medium" | "st_opt_near" => Some(1),
        "high" | "st_opt_high" | "st_opt_far" => Some(2),
        _ => None,
    }
}

/// Rewrites the sectionless `key value` preset text into a `[rspec]` LTX
/// document (see the module docs).
fn preset_text_to_ltx(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 16);
    out.push_str("[rspec]\n");
    for raw in text.split('\n') {
        let line = raw.trim();
        if line.is_empty()
            || line.starts_with(';')
            || line.starts_with("//")
            || line.starts_with('[')
            || line.starts_with('#')
            || line.contains('=')
        {
            out.push_str(raw);
            out.push('\n');
            continue;
        }
        match line.find(char::is_whitespace) {
            Some(pos) => {
                let (key, value) = line.split_at(pos);
                out.push_str(key);
                out.push_str(" =");
                out.push_str(value);
                out.push('\n');
            }
            None => {
                out.push_str(line);
                out.push_str(" =\n");
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = "\
; comment line
r2_sun off
r2_sun_lumscale 1
r2_sun_depth_far_bias -0.00002
r2_dof -0.400000,1.400000,500.000000
r2_ssao st_opt_low
ph_iterations 18
r2_tonemap on
snd_cache_size auto
ssfx_gloss_method 1
ssfx_gloss_minmax (0.600000, 0.900000, 0.000000)
r4_new_shader_support off // trailing comment
";

    #[test]
    fn values_are_typed_by_syntax() {
        let p = RenderPreset::parse_str("sample.ltx", SAMPLE);
        assert_eq!(p.len(), 11);
        assert_eq!(p.get("r2_sun"), Some(&PresetValue::Bool(false)));
        assert_eq!(p.get("r2_sun_lumscale"), Some(&PresetValue::Int(1)));
        assert_eq!(
            p.get("r2_sun_depth_far_bias"),
            Some(&PresetValue::Float(-0.00002))
        );
        assert_eq!(
            p.get("r2_dof"),
            Some(&PresetValue::Str("-0.400000,1.400000,500.000000".into()))
        );
        assert_eq!(p.get("r2_ssao"), Some(&PresetValue::Str("st_opt_low".into())));
        assert_eq!(p.get("ph_iterations"), Some(&PresetValue::Int(18)));
        assert_eq!(p.get("r2_tonemap"), Some(&PresetValue::Bool(true)));
        assert_eq!(
            p.get("snd_cache_size"),
            Some(&PresetValue::Str("auto".into()))
        );
        assert_eq!(
            p.get("ssfx_gloss_minmax"),
            Some(&PresetValue::Str("(0.600000,0.900000,0.000000)".into()))
        );
        assert_eq!(p.get("r4_new_shader_support"), Some(&PresetValue::Bool(false)));
        assert_eq!(p.source_of("r2_sun"), Some("sample.ltx"));
        // Type histogram.
        let tc = p.type_counts();
        assert_eq!(tc.get("bool"), Some(&3));
        assert_eq!(tc.get("i32"), Some(&3));
        assert_eq!(tc.get("f32"), Some(&1));
        assert_eq!(tc.get("string"), Some(&4));
    }

    #[test]
    fn accessors_coerce_and_validate() {
        let p = RenderPreset::parse_str("t.ltx", SAMPLE);
        assert_eq!(p.get_bool("r2_sun"), Some(false));
        assert_eq!(p.get_bool("r2_ssao"), None);
        assert_eq!(p.get_i32("ph_iterations"), Some(18));
        assert_eq!(p.get_i32("r2_sun_lumscale"), Some(1));
        assert_eq!(p.get_f32("r2_sun_lumscale"), Some(1.0));
        assert_eq!(p.get_f32("r2_sun_depth_far_bias"), Some(-0.00002));
        assert_eq!(p.get_f32("snd_cache_size"), None);
        assert_eq!(p.get_str("r2_ssao"), Some("st_opt_low"));
        assert_eq!(p.get_str("r2_sun"), None);
        assert_eq!(p.get("missing"), None);
        assert_eq!(
            p.get("r2_dof").and_then(PresetValue::as_floats),
            Some(vec![-0.4, 1.4, 500.0])
        );
        assert_eq!(
            p.get("ssfx_gloss_minmax").and_then(PresetValue::as_floats),
            Some(vec![0.6, 0.9, 0.0])
        );
        assert_eq!(p.get("snd_cache_size").and_then(PresetValue::as_floats), None);
        // Value::parse edge cases.
        assert_eq!(PresetValue::parse("ON"), PresetValue::Bool(true));
        assert_eq!(PresetValue::parse("No"), PresetValue::Bool(false));
        assert_eq!(PresetValue::parse("0"), PresetValue::Int(0));
        assert_eq!(PresetValue::parse("0.0"), PresetValue::Float(0.0));
        assert_eq!(PresetValue::parse("nan"), PresetValue::Str("nan".into()));
        assert_eq!(PresetValue::parse("  \"text\"  "), PresetValue::Str("text".into()));
        assert_eq!(PresetValue::parse("2147483648"), PresetValue::Float(2147483648.0));
    }

    #[test]
    fn applied_and_reserved_keys_are_partitioned() {
        let p = RenderPreset::parse_str("sample.ltx", SAMPLE);
        assert_eq!(p.applied_keys(), vec!["r2_sun", "r2_sun_lumscale", "r2_tonemap"]);
        let reserved = p.reserved_keys();
        assert!(reserved.contains(&"r2_ssao"));
        assert!(reserved.contains(&"ssfx_gloss_minmax"));
        assert!(reserved.contains(&"r4_new_shader_support"));
        assert_eq!(p.applied_keys().len() + reserved.len(), p.len());
        assert!(is_applied_key("R2_SUN"));
        assert!(!is_applied_key("r2_dof"));
        assert!(RPRESET_NAMES.contains(&"gw_competitive"));
        assert_eq!(RPRESET_NAMES.len(), 6);
    }

    #[test]
    fn merge_overlays_later_source() {
        let mut base = RenderPreset::parse_str("rspec_high.ltx", "r2_sun off\nr2_sun_lumscale 1\n");
        let extra = RenderPreset::parse_str(
            "shaders_new_high.ltx",
            "r2_sun_lumscale 2.5\nr4_new_shader_support on\n",
        );
        base.merge(extra);
        assert_eq!(base.len(), 3);
        assert_eq!(base.get_f32("r2_sun_lumscale"), Some(2.5));
        assert_eq!(base.source_of("r2_sun_lumscale"), Some("shaders_new_high.ltx"));
        assert_eq!(base.source_of("r2_sun"), Some("rspec_high.ltx"));
        assert_eq!(
            base.sources,
            vec!["rspec_high.ltx".to_string(), "shaders_new_high.ltx".to_string()]
        );
        assert_eq!(base.get_bool("r4_new_shader_support"), Some(true));
    }

    #[test]
    fn shadow_quality_maps_to_pcf_radius() {
        assert_eq!(
            shadow_quality_to_pcf(&PresetValue::Str("st_opt_low".into())),
            Some(0)
        );
        assert_eq!(
            shadow_quality_to_pcf(&PresetValue::Str("st_opt_medium".into())),
            Some(1)
        );
        assert_eq!(
            shadow_quality_to_pcf(&PresetValue::Str("st_opt_high".into())),
            Some(2)
        );
        assert_eq!(shadow_quality_to_pcf(&PresetValue::Str("st_opt_off".into())), Some(0));
        assert_eq!(shadow_quality_to_pcf(&PresetValue::Str("bogus".into())), None);
        assert_eq!(shadow_quality_to_pcf(&PresetValue::Int(2)), None);
    }

    #[test]
    fn empty_or_broken_text_yields_warnings_not_panics() {
        let p = RenderPreset::parse_str("empty.ltx", "");
        assert!(p.is_empty());
        assert_eq!(p.len(), 0);
        assert_eq!(p.applied_keys().len(), 0);
        // Section header is stripped/kept as-is; keys still parse.
        let p = RenderPreset::parse_str("odd.ltx", "[rspec]\nr2_sun on\nbare_key\n");
        assert_eq!(p.get_bool("r2_sun"), Some(true));
        assert_eq!(p.get("bare_key"), Some(&PresetValue::Str(String::new())));
        // `--rpreset` rejects unknown names before touching the disk.
        assert!(!RPRESET_NAMES.contains(&"ultra"));
    }

    const DATA_CONFIGS: &str = r"D:\Games\GlobalWarRust\gamedata\configs";

    #[test]
    fn real_preset_files_parse_typed() {
        // Data-driven check of the shipped preset files: asserts the parser
        // contract (types, required keys, sane ranges, no warnings) instead of
        // the key count / exact values of the current content revision. The
        // test is skipped (green) when the game data is not installed.
        let dir = Path::new(DATA_CONFIGS);
        if !dir.is_dir() {
            eprintln!("skip real_preset_files_parse_typed: {DATA_CONFIGS} not present");
            return;
        }
        let t = |v: Option<&PresetValue>| v.map(|v| v.type_name());
        for name in RPRESET_NAMES {
            let path = dir.join(format!("rspec_{name}.ltx"));
            let p = RenderPreset::from_file(&path).expect("rspec file");
            assert!(!p.is_empty(), "{name}: empty preset");
            // Required keys and their types.
            assert!(p.get_bool("r2_sun").is_some(), "{name}: r2_sun bool");
            assert_eq!(t(p.get("r2_tonemap")), Some("bool"), "{name}: r2_tonemap");
            assert!(p.get_i32("ph_iterations").is_some(), "{name}: ph_iterations int");
            assert!(p.get_f32("r2_tf_mipbias").is_some(), "{name}: r2_tf_mipbias number");
            assert!(p.get_str("r2_ssao").is_some(), "{name}: r2_ssao string");
            // Ranges: iteration count and mip bias stay in a sane band.
            let ph = p.get_i32("ph_iterations").unwrap_or(0);
            assert!((1..=1024).contains(&ph), "{name}: ph_iterations {ph} out of range");
            let mip = p.get_f32("r2_tf_mipbias").unwrap_or(f32::NAN);
            assert!((-8.0..=8.0).contains(&mip), "{name}: r2_tf_mipbias {mip} out of range");
            for k in ["r2_sun_lumscale", "r2_sun_lumscale_amb", "r2_sun_lumscale_hemi"] {
                let v = p.get_f32(k).unwrap_or(f32::NAN);
                assert!(v.is_finite() && v > 0.0, "{name}: {k} = {v}");
            }
            assert!(p.warnings.is_empty(), "{name}: {:?}", p.warnings);
            // Every key the renderer consumes is present.
            for k in APPLIED_KEYS {
                assert!(p.get(k).is_some(), "{name}: missing applied key {k}");
            }
            assert!(!p.applied_keys().is_empty(), "{name}: no applied keys");
        }
        // `shaders_new_*` overrides the luminance scales and adds `ssfx_*`.
        for name in ["default", "high"] {
            let path = dir.join(format!("shaders_new_{name}.ltx"));
            let p = RenderPreset::from_file(&path).expect("shaders_new file");
            assert!(!p.is_empty(), "shaders_new_{name}: empty");
            for k in ["r2_sun_lumscale", "r2_sun_lumscale_amb", "r2_sun_lumscale_hemi"] {
                let v = p.get_f32(k).unwrap_or(f32::NAN);
                assert!(v.is_finite() && v > 0.0, "shaders_new_{name}: {k} = {v}");
            }
            assert!(p.get_bool("r4_new_shader_support").is_some(), "shaders_new_{name}");
            assert!(p.get_i32("ssfx_gloss_method").is_some(), "shaders_new_{name}: ssfx_gloss_method");
            let decals = p
                .get("ssfx_blood_decals")
                .and_then(PresetValue::as_floats)
                .map(|v| v.len())
                .unwrap_or(0);
            assert!(decals >= 3, "shaders_new_{name}: ssfx_blood_decals has {decals} values");
            assert!(p.warnings.is_empty(), "shaders_new_{name}: {:?}", p.warnings);
        }
        let vanilla = RenderPreset::from_file(&dir.join("shaders_vanilla.ltx")).expect("vanilla");
        assert!(!vanilla.is_empty(), "shaders_vanilla is empty");
        assert!(vanilla.get_bool("r4_new_shader_support").is_some());
        let v = vanilla.get_f32("r2_sun_lumscale").unwrap_or(f32::NAN);
        assert!(v.is_finite() && v > 0.0, "shaders_vanilla: r2_sun_lumscale = {v}");
    }

    /// Prints the preset table used by `plans/35-wave20-shader-inventory.md`
    /// (`cargo test -p gwe-render real_preset_table_for_report -- --nocapture`).
    #[test]
    fn real_preset_table_for_report() {
        let dir = Path::new(DATA_CONFIGS);
        if !dir.is_dir() {
            eprintln!("skip: {DATA_CONFIGS} not present");
            return;
        }
        let mut union: BTreeMap<String, ()> = BTreeMap::new();
        for file in [
            "rspec_minimum.ltx",
            "rspec_low.ltx",
            "rspec_default.ltx",
            "rspec_high.ltx",
            "rspec_extreme.ltx",
            "rspec_gw_competitive.ltx",
            "shaders_new_default.ltx",
            "shaders_new_high.ltx",
            "shaders_vanilla.ltx",
        ] {
            let p = RenderPreset::from_file(&dir.join(file)).expect("preset");
            for k in p.keys() {
                union.insert(k.to_string(), ());
            }
            let tc = p.type_counts();
            println!(
                "{file}: keys={} types=[bool {} i32 {} f32 {} string {}] applied={} reserved={}",
                p.len(),
                tc.get("bool").copied().unwrap_or(0),
                tc.get("i32").copied().unwrap_or(0),
                tc.get("f32").copied().unwrap_or(0),
                tc.get("string").copied().unwrap_or(0),
                p.applied_keys().len(),
                p.reserved_keys().len()
            );
            for k in p.keys() {
                let v = p.get(k).unwrap();
                println!("  {k} = {v:?} ({})", v.type_name());
            }
        }
        println!("union keys: {}", union.len());
        for k in union.keys() {
            println!("  {k}");
        }
    }
}
