//! Dynamic weather transitions (plan 38 §2): the pure data/model layer.
//!
//! Reads the real GW weather configs found under
//! `<root>/gamedata/configs/weathers/`:
//!
//! * `dynamic_weather_sections.ltx` — 384 sections `[dw_<from>_<to>_<N>]`
//!   (`from`/`to` in `clear`, `pasmurno`, `rain`, `groza`; `N = 0..23`), each
//!   with 4 hourly entries `HH:MM:SS = <weather section>` around the switch
//!   hour `N`: `(N-1)%24` and `N` use the `from` weather at hour `N`,
//!   `(N+1)%24` and `(N+2)%24` use the `to` weather at hour `(N+1)%24`.
//! * `weather_dynamic_graphs.ltx` — `[dynamic_default]` with the relative
//!   weights of the next weather class: `clear = 0.5`, `pasmurno = 0.3`,
//!   `rain = 0.1`, `groza = 0.1`. The parser is generic over the graph
//!   layout, so the AtmosFear `environment/dynamic_weather_graphs.ltx`
//!   (`[atmosfear_*]`, `[dof_kernels]`, `[dynamic_default]`) parses as well.
//! * `environment.ltx` — the `#include` list and the `[weathers]` registry
//!   (16 base weather names + the 384 `dw_*` section names).
//!
//! No GPU/renderer work happens here. [`DynamicWeather`] is a deterministic
//! state machine driven by [`DynamicWeather::update`]: after each dwell
//! (`hold_secs`, default 240 s) a seeded SplitMix64 PRNG picks the next
//! weather class from the graph weights (a same-class pick just renews the
//! dwell), then the weather blends from the current to the next class over
//! `blend_secs` (default 10 s — plan §2: 5–15 s; both clamped to sane
//! ranges). The PRNG state is a single `u64` (`rng_state`/`set_rng_state`),
//! so it is trivial to serialize into saves. Per `update` the machine only
//! touches numeric state, indices and the precomputed weight table — no
//! allocations.
//!
//! The caller resolves the two [`Weather`] samples for `current_name()` /
//! `target_name()` and calls [`DynamicWeather::sample`], which blends them
//! with [`Weather::lerp`] using the smoothstep [`DynamicWeather::blend_factor`].

use crate::sky::Weather;

/// Default dwell duration in seconds before a new transition is chosen.
/// The shipped configs carry no timing; overridable via
/// [`WeatherDynamicConfig::with_timings`] / [`DynamicWeather::set_timings`].
pub const DEFAULT_HOLD_SECS: f32 = 240.0;
/// Default smooth blend duration in seconds (plan §2: 5–15 s).
pub const DEFAULT_BLEND_SECS: f32 = 10.0;
/// Minimum allowed blend duration in seconds.
pub const MIN_BLEND_SECS: f32 = 0.5;
/// Maximum allowed blend duration in seconds.
pub const MAX_BLEND_SECS: f32 = 120.0;
/// Minimum allowed dwell duration in seconds.
pub const MIN_HOLD_SECS: f32 = 1.0;
/// Maximum allowed dwell duration in seconds.
pub const MAX_HOLD_SECS: f32 = 3600.0;
/// Maximum simulation time one [`DynamicWeather::update`] call advances
/// (seconds); larger `dt` values (and non-finite ones) are clamped so one
/// call can never spin for an unbounded number of transitions.
pub const MAX_UPDATE_DT: f32 = 3600.0;

/// Weights of the shipped `weather_dynamic_graphs.ltx` `[dynamic_default]`
/// section, used when the graph file is missing or unparsable.
pub const DEFAULT_GRAPH_WEIGHTS: [(&str, f32); 4] = [
    ("clear", 0.5),
    ("pasmurno", 0.3),
    ("rain", 0.1),
    ("groza", 0.1),
];

/// Clamps a dwell duration into [`MIN_HOLD_SECS`]..=[`MAX_HOLD_SECS`];
/// non-finite values fall back to [`DEFAULT_HOLD_SECS`].
pub fn clamp_hold_secs(value: f32) -> f32 {
    if value.is_finite() {
        value.clamp(MIN_HOLD_SECS, MAX_HOLD_SECS)
    } else {
        DEFAULT_HOLD_SECS
    }
}

/// Clamps a blend duration into [`MIN_BLEND_SECS`]..=[`MAX_BLEND_SECS`];
/// non-finite values fall back to [`DEFAULT_BLEND_SECS`].
pub fn clamp_blend_secs(value: f32) -> f32 {
    if value.is_finite() {
        value.clamp(MIN_BLEND_SECS, MAX_BLEND_SECS)
    } else {
        DEFAULT_BLEND_SECS
    }
}

/// Strips an LTX `;` comment and surrounding whitespace.
fn strip_comment(raw: &str) -> &str {
    raw.split(';').next().unwrap_or("").trim()
}

/// Appends `value` to `list` when no equal entry exists yet (order kept).
fn push_unique(list: &mut Vec<String>, value: &str) {
    if !list.iter().any(|v| v == value) {
        list.push(value.to_string());
    }
}

// ---------------------------------------------------------------------------
// dynamic_weather_sections.ltx
// ---------------------------------------------------------------------------

/// One `HH:MM:SS = <weather section>` entry of a `dw_*` section.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DynamicWeatherHour {
    /// Hour of day `0..=23` (the `HH` of `HH:00:00`).
    pub hour: u8,
    /// Hourly weather section name (`default_weather_clear_00`, ...).
    pub weather: String,
}

/// One `[dw_<from>_<to>_<index>]` section of `dynamic_weather_sections.ltx`.
///
/// The shipped file has 384 records (4 `from` × 4 `to` × 24 `index`), each
/// with 4 hourly entries around the switch hour:
/// `(index-1)%24` and `index` → `from` weather at hour `index`;
/// `(index+1)%24` and `(index+2)%24` → `to` weather at hour `(index+1)%24`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DynamicWeatherSection {
    /// Full section name (`dw_clear_pasmurno_0`), lowercase.
    pub name: String,
    /// Source weather class (`clear`, `pasmurno`, `rain`, `groza`).
    pub from: String,
    /// Destination weather class.
    pub to: String,
    /// Switch slot / hour index `0..=23` (`_0` .. `_23`).
    pub index: u8,
    /// Hourly entries in file order (4 in the shipped file).
    pub hours: Vec<DynamicWeatherHour>,
}

/// Parses `dw_<from>_<to>_<index>` (`dw_` prefix, trailing `_<0..=23>`).
/// `from` is everything between `dw_` and the first following `_`, `to` is
/// everything between that `_` and the trailing `_<index>`; names are
/// lowercased.
fn parse_dw_name(raw: &str) -> Option<(String, String, u8)> {
    let name = raw.trim().to_ascii_lowercase();
    let rest = name.strip_prefix("dw_")?;
    let index_start = rest.rfind('_')?;
    let index: u8 = rest[index_start + 1..].parse().ok()?;
    if index > 23 {
        return None;
    }
    let head = &rest[..index_start];
    let sep = head.find('_')?;
    let from = &head[..sep];
    let to = &head[sep + 1..];
    if from.is_empty() || to.is_empty() {
        return None;
    }
    Some((from.to_string(), to.to_string(), index))
}

/// Parses an hourly key `HH:MM:SS` (or `HH:MM`) into the hour `0..=23`.
fn parse_hour_key(text: &str) -> Option<u8> {
    let mut parts = text.trim().split(':');
    let hour: u8 = parts.next()?.trim().parse().ok()?;
    if hour > 23 {
        return None;
    }
    let mut count = 0usize;
    for part in parts {
        let value: u8 = part.trim().parse().ok()?;
        if value > 59 {
            return None;
        }
        count += 1;
    }
    (count == 1 || count == 2).then_some(hour)
}

/// Parsed `dynamic_weather_sections.ltx` (see [`DynamicWeatherSection`]).
/// Sections keep the file order; `from_names()` / `to_names()` list the
/// weather classes in first-seen order. Unknown sections, keys or malformed
/// lines are skipped and recorded in [`Self::warnings`] instead of failing;
/// a text without any valid `dw_*` section is an error.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DynamicWeatherSections {
    sections: Vec<DynamicWeatherSection>,
    froms: Vec<String>,
    tos: Vec<String>,
    warnings: Vec<String>,
}

/// Flushes one parsed candidate section into the accumulator.
struct SectionBuilder {
    name: Option<String>,
    parsed: Option<(String, String, u8)>,
    hours: Vec<DynamicWeatherHour>,
}

impl SectionBuilder {
    fn new() -> Self {
        Self {
            name: None,
            parsed: None,
            hours: Vec::new(),
        }
    }

    fn reset(&mut self) {
        self.name = None;
        self.parsed = None;
        self.hours.clear();
    }

    fn flush(
        &mut self,
        sections: &mut Vec<DynamicWeatherSection>,
        froms: &mut Vec<String>,
        tos: &mut Vec<String>,
        warnings: &mut Vec<String>,
    ) {
        let (Some(name), Some((from, to, index))) = (self.name.take(), self.parsed.take()) else {
            self.hours.clear();
            self.name = None;
            self.parsed = None;
            return;
        };
        if self.hours.is_empty() {
            warnings.push(format!("section [{name}]: no hour entries"));
        }
        push_unique(froms, &from);
        push_unique(tos, &to);
        sections.push(DynamicWeatherSection {
            name,
            from,
            to,
            index,
            hours: std::mem::take(&mut self.hours),
        });
    }
}

impl DynamicWeatherSections {
    /// Parses `dynamic_weather_sections.ltx` text.
    ///
    /// * `[dw_<from>_<to>_<N>]` sections with `HH:MM:SS = <weather>` keys are
    ///   collected in file order (keys/values are tolerant: additional
    ///   `HH:MM` form accepted, values kept trimmed as written);
    /// * non-`dw_*` sections are skipped with a warning, as are malformed
    ///   headers, unknown keys, empty values, `#` directives and lines
    ///   without `=`;
    /// * returns an error when no valid section is found (empty/malformed
    ///   input never panics).
    pub fn parse(text: &str) -> Result<Self, String> {
        let mut sections: Vec<DynamicWeatherSection> = Vec::new();
        let mut froms: Vec<String> = Vec::new();
        let mut tos: Vec<String> = Vec::new();
        let mut warnings: Vec<String> = Vec::new();
        let mut builder = SectionBuilder::new();
        for (line_index, raw) in text.lines().enumerate() {
            let line_no = line_index + 1;
            let line = strip_comment(raw);
            if line.is_empty() {
                continue;
            }
            if let Some(rest) = line.strip_prefix('[') {
                builder.flush(&mut sections, &mut froms, &mut tos, &mut warnings);
                let Some(header) = rest.strip_suffix(']') else {
                    warnings.push(format!("line {line_no}: malformed section header"));
                    builder.reset();
                    continue;
                };
                let name = header.trim().to_ascii_lowercase();
                if !name.starts_with("dw_") {
                    warnings.push(format!(
                        "line {line_no}: unknown section [{header}] ignored"
                    ));
                    builder.reset();
                    continue;
                }
                match parse_dw_name(&name) {
                    Some(parsed) => {
                        builder.name = Some(name);
                        builder.parsed = Some(parsed);
                        builder.hours.clear();
                    }
                    None => {
                        warnings.push(format!(
                            "line {line_no}: malformed dynamic section header [{header}]"
                        ));
                        builder.reset();
                    }
                }
                continue;
            }
            if line.starts_with('#') {
                warnings.push(format!("line {line_no}: directive ignored: {line}"));
                continue;
            }
            let Some(eq) = line.find('=') else {
                warnings.push(format!("line {line_no}: missing '=': {line}"));
                continue;
            };
            let key = line[..eq].trim();
            let value = line[eq + 1..].trim();
            let Some(section_name) = builder.name.as_deref() else {
                warnings.push(format!(
                    "line {line_no}: key '{key}' outside a dw_* section"
                ));
                continue;
            };
            let Some(hour) = parse_hour_key(key) else {
                warnings.push(format!(
                    "line {line_no}: unknown key '{key}' in [{section_name}]"
                ));
                continue;
            };
            if value.is_empty() {
                warnings.push(format!(
                    "line {line_no}: empty weather value for '{key}' in [{section_name}]"
                ));
                continue;
            }
            builder.hours.push(DynamicWeatherHour {
                hour,
                weather: value.to_string(),
            });
        }
        builder.flush(&mut sections, &mut froms, &mut tos, &mut warnings);
        if sections.is_empty() {
            return Err(format!(
                "dynamic_weather_sections: no valid dw_<from>_<to>_<index> sections found ({} line(s) read)",
                text.lines().count()
            ));
        }
        Ok(Self {
            sections,
            froms,
            tos,
            warnings,
        })
    }

    /// Parsed sections in file order.
    pub fn sections(&self) -> &[DynamicWeatherSection] {
        &self.sections
    }

    /// Number of parsed `dw_*` sections (384 in the shipped file).
    pub fn section_count(&self) -> usize {
        self.sections.len()
    }

    /// `true` when no section was parsed (cannot happen for a value returned
    /// by [`Self::parse`], kept for callers constructing empty sets in tests).
    pub fn is_empty(&self) -> bool {
        self.sections.is_empty()
    }

    /// Non-fatal parser diagnostics in line order.
    pub fn warnings(&self) -> &[String] {
        &self.warnings
    }

    /// Distinct `from` weather classes in first-seen order
    /// (`clear`, `pasmurno`, `rain`, `groza`).
    pub fn from_names(&self) -> &[String] {
        &self.froms
    }

    /// Distinct `to` weather classes in first-seen order.
    pub fn to_names(&self) -> &[String] {
        &self.tos
    }

    /// `true` when `name` occurs as a `from` or `to` weather class.
    pub fn has_weather(&self, name: &str) -> bool {
        let wanted = name.trim();
        self.froms
            .iter()
            .chain(self.tos.iter())
            .any(|n| n.eq_ignore_ascii_case(wanted))
    }

    /// Index into [`Self::sections`] of `dw_<from>_<to>_<index>`.
    pub fn find_index(&self, from: &str, to: &str, index: u8) -> Option<usize> {
        let from = from.trim();
        let to = to.trim();
        self.sections.iter().position(|s| {
            s.index == index && s.from.eq_ignore_ascii_case(from) && s.to.eq_ignore_ascii_case(to)
        })
    }

    /// Index of the first `dw_<from>_<to>_*` section (any index), in file order.
    pub fn find_first_index(&self, from: &str, to: &str) -> Option<usize> {
        let from = from.trim();
        let to = to.trim();
        self.sections
            .iter()
            .position(|s| s.from.eq_ignore_ascii_case(from) && s.to.eq_ignore_ascii_case(to))
    }

    /// Index of `dw_<from>_<to>_<slot>`, falling back to the first
    /// `(from, to)` section when that slot is missing, then to `None`.
    pub fn find_for_slot(&self, from: &str, to: &str, slot: u8) -> Option<usize> {
        self.find_index(from, to, slot)
            .or_else(|| self.find_first_index(from, to))
    }

    /// Looks up one `(from, to, index)` section.
    pub fn section(&self, from: &str, to: &str, index: u8) -> Option<&DynamicWeatherSection> {
        self.find_index(from, to, index)
            .and_then(|i| self.sections.get(i))
    }

    /// All `(from, to)` sections in file order (24 in the shipped file).
    pub fn sections_for(&self, from: &str, to: &str) -> Vec<&DynamicWeatherSection> {
        let from = from.trim();
        let to = to.trim();
        self.sections
            .iter()
            .filter(|s| s.from.eq_ignore_ascii_case(from) && s.to.eq_ignore_ascii_case(to))
            .collect()
    }
}

// ---------------------------------------------------------------------------
// weather_dynamic_graphs.ltx / environment.ltx
// ---------------------------------------------------------------------------

/// One `name = weight` entry of a dynamic-weather graph.
#[derive(Clone, Debug, PartialEq)]
pub struct WeatherWeight {
    /// Weather class name (lowercase key as written).
    pub name: String,
    /// Relative weight (`0..=1000`, non-finite skipped, negative clamped to 0).
    pub weight: f32,
}

/// One `[section]` of a dynamic-weather graph file.
#[derive(Clone, Debug, PartialEq)]
pub struct WeatherGraph {
    /// Section name, lowercase (`dynamic_default`, `atmosfear_stormy`, ...).
    pub name: String,
    /// Ordered `name = weight` entries as written (duplicates kept; selection
    /// adds them up).
    pub weights: Vec<WeatherWeight>,
}

impl WeatherGraph {
    /// Sum of all weights (0 for an empty/zero section).
    pub fn total_weight(&self) -> f32 {
        self.weights.iter().map(|w| w.weight).sum()
    }
}

/// Dynamic weather graph parameters.
///
/// Real data — `gamedata/configs/weathers/weather_dynamic_graphs.ltx`:
/// `[dynamic_default]` with `clear = 0.5`, `pasmurno = 0.3`, `rain = 0.1`,
/// `groza = 0.1` (the probability of the next weather class). Every numeric
/// `key = value` section is parsed into a [`WeatherGraph`]; non-numeric
/// values are skipped with a warning. The active graph is the first
/// `dynamic_default` with a positive total weight, otherwise the first
/// section with a positive total weight; a text without any positive weight
/// is an error.
#[derive(Clone, Debug, PartialEq)]
pub struct EnvironmentDynamics {
    graphs: Vec<WeatherGraph>,
    active: usize,
    warnings: Vec<String>,
}

impl EnvironmentDynamics {
    /// The shipped GW `[dynamic_default]` graph (clear 0.5, pasmurno 0.3,
    /// rain 0.1, groza 0.1).
    pub fn default_graph() -> WeatherGraph {
        WeatherGraph {
            name: "dynamic_default".to_string(),
            weights: DEFAULT_GRAPH_WEIGHTS
                .iter()
                .map(|&(name, weight)| WeatherWeight {
                    name: name.to_string(),
                    weight,
                })
                .collect(),
        }
    }

    /// Parses a graph file (`weather_dynamic_graphs.ltx` or the AtmosFear
    /// `dynamic_weather_graphs.ltx` layout). Returns an error when no section
    /// carries a positive weight (empty/malformed input never panics).
    pub fn parse(text: &str) -> Result<Self, String> {
        let mut graphs: Vec<WeatherGraph> = Vec::new();
        let mut warnings: Vec<String> = Vec::new();
        let mut current: Option<WeatherGraph> = None;
        for (line_index, raw) in text.lines().enumerate() {
            let line_no = line_index + 1;
            let line = strip_comment(raw);
            if line.is_empty() {
                continue;
            }
            if let Some(rest) = line.strip_prefix('[') {
                if let Some(graph) = current.take() {
                    graphs.push(graph);
                }
                match rest.strip_suffix(']') {
                    Some(name) => {
                        let name = name.trim().to_ascii_lowercase();
                        if name.is_empty() {
                            warnings.push(format!("line {line_no}: empty section name"));
                        } else {
                            current = Some(WeatherGraph {
                                name,
                                weights: Vec::new(),
                            });
                        }
                    }
                    None => warnings.push(format!("line {line_no}: malformed section header")),
                }
                continue;
            }
            if line.starts_with('#') {
                warnings.push(format!("line {line_no}: directive ignored: {line}"));
                continue;
            }
            let Some(eq) = line.find('=') else {
                warnings.push(format!("line {line_no}: missing '=': {line}"));
                continue;
            };
            let key = line[..eq].trim().to_ascii_lowercase();
            let value = line[eq + 1..].trim();
            let Some(graph) = current.as_mut() else {
                warnings.push(format!("line {line_no}: key '{key}' outside a section"));
                continue;
            };
            let parsed = value
                .trim_end_matches(|c: char| c.is_ascii_alphabetic())
                .trim()
                .parse::<f32>()
                .ok()
                .filter(|v| v.is_finite());
            match parsed {
                Some(v) => graph.weights.push(WeatherWeight {
                    name: key,
                    weight: v.clamp(0.0, 1000.0),
                }),
                None => warnings.push(format!(
                    "line {line_no}: non-numeric weight '{key} = {value}' ignored"
                )),
            }
        }
        if let Some(graph) = current.take() {
            graphs.push(graph);
        }
        let active = graphs
            .iter()
            .position(|g| g.name == "dynamic_default" && g.total_weight() > 0.0)
            .or_else(|| graphs.iter().position(|g| g.total_weight() > 0.0))
            .ok_or_else(|| {
                format!(
                    "dynamic weather graph: no section with a positive weight ({} graph(s) read, {} line(s))",
                    graphs.len(),
                    text.lines().count()
                )
            })?;
        Ok(Self {
            graphs,
            active,
            warnings,
        })
    }

    /// The selected graph (`dynamic_default` when present).
    pub fn active(&self) -> &WeatherGraph {
        &self.graphs[self.active]
    }

    /// Name of the selected graph section (`dynamic_default`).
    pub fn section(&self) -> &str {
        &self.active().name
    }

    /// Ordered `(name, weight)` entries of the selected graph.
    pub fn weights(&self) -> &[WeatherWeight] {
        &self.active().weights
    }

    /// Total weight of the selected graph.
    pub fn total_weight(&self) -> f32 {
        self.active().total_weight()
    }

    /// All parsed graphs in file order.
    pub fn graphs(&self) -> &[WeatherGraph] {
        &self.graphs
    }

    /// Looks a graph up by section name (case-insensitive).
    pub fn graph(&self, name: &str) -> Option<&WeatherGraph> {
        let wanted = name.trim();
        self.graphs
            .iter()
            .find(|g| g.name.eq_ignore_ascii_case(wanted))
    }

    /// Non-fatal parser diagnostics in line order.
    pub fn warnings(&self) -> &[String] {
        &self.warnings
    }
}

impl Default for EnvironmentDynamics {
    fn default() -> Self {
        Self {
            graphs: vec![Self::default_graph()],
            active: 0,
            warnings: Vec::new(),
        }
    }
}

/// `[weathers]` registry + `#include` list of
/// `gamedata/configs/weathers/environment.ltx` (also the file included by
/// the game's weather config). Shipped file: 22 includes, 16 base weather
/// names (`map`, `default`, `arena`, ..., `yantar_indoor`) and 384 `dw_*`
/// section names. Other sections (`[weather_effects]`) are ignored.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WeatherRegistry {
    /// `#include "..."` file names in order.
    pub includes: Vec<String>,
    /// Non-`dw_*` keys of `[weathers]`, lowercase, in file order.
    pub weathers: Vec<String>,
    /// `dw_*` keys of `[weathers]`, lowercase, in file order.
    pub dynamic_sections: Vec<String>,
    /// Non-fatal parser diagnostics in line order.
    pub warnings: Vec<String>,
}

impl WeatherRegistry {
    /// Parses `environment.ltx`; never fails, records warnings for malformed
    /// lines. Lines inside sections other than `[weathers]` are ignored.
    pub fn parse(text: &str) -> Self {
        let mut registry = Self::default();
        let mut section = String::new();
        for (line_index, raw) in text.lines().enumerate() {
            let line_no = line_index + 1;
            let line = strip_comment(raw);
            if line.is_empty() {
                continue;
            }
            if let Some(rest) = line.strip_prefix("#include") {
                let token = rest.split_whitespace().next().unwrap_or("");
                let name = token.trim_matches('"').trim();
                if name.is_empty() {
                    registry
                        .warnings
                        .push(format!("line {line_no}: #include without a file"));
                } else {
                    registry.includes.push(name.to_string());
                }
                continue;
            }
            if line.starts_with('#') {
                registry
                    .warnings
                    .push(format!("line {line_no}: directive ignored: {line}"));
                continue;
            }
            if let Some(rest) = line.strip_prefix('[') {
                match rest.strip_suffix(']') {
                    Some(name) => section = name.trim().to_ascii_lowercase(),
                    None => registry
                        .warnings
                        .push(format!("line {line_no}: malformed section header")),
                }
                continue;
            }
            let Some(eq) = line.find('=') else {
                registry
                    .warnings
                    .push(format!("line {line_no}: missing '=': {line}"));
                continue;
            };
            if section != "weathers" {
                continue;
            }
            let key = line[..eq].trim().to_ascii_lowercase();
            if key.is_empty() {
                continue;
            }
            if key.starts_with("dw_") {
                push_unique(&mut registry.dynamic_sections, &key);
            } else {
                push_unique(&mut registry.weathers, &key);
            }
        }
        registry
    }

    /// `true` when nothing was parsed at all.
    pub fn is_empty(&self) -> bool {
        self.includes.is_empty() && self.weathers.is_empty() && self.dynamic_sections.is_empty()
    }

    /// `true` when `name` is a registered base weather name.
    pub fn has_weather(&self, name: &str) -> bool {
        let wanted = name.trim();
        self.weathers.iter().any(|w| w.eq_ignore_ascii_case(wanted))
    }

    /// `true` when `name` is a registered `dw_*` section.
    pub fn has_dynamic_section(&self, name: &str) -> bool {
        let wanted = name.trim();
        self.dynamic_sections
            .iter()
            .any(|d| d.eq_ignore_ascii_case(wanted))
    }
}

// ---------------------------------------------------------------------------
// Combined config
// ---------------------------------------------------------------------------

/// Combined dynamic-weather config: sections table + graph weights +
/// `[weathers]` registry + timing. Built from the real files by
/// [`Self::load_from_root`] (or [`Self::parse`] for texts/tests).
#[derive(Clone, Debug, PartialEq)]
pub struct WeatherDynamicConfig {
    /// Parsed `dynamic_weather_sections.ltx`.
    pub sections: DynamicWeatherSections,
    /// Parsed graph weights (`weather_dynamic_graphs.ltx`; default graph
    /// when the file is missing).
    pub dynamics: EnvironmentDynamics,
    /// Parsed `[weathers]` registry of `environment.ltx` (empty when absent).
    pub registry: WeatherRegistry,
    /// Dwell duration in seconds (see [`clamp_hold_secs`]).
    pub hold_secs: f32,
    /// Blend duration in seconds (see [`clamp_blend_secs`]).
    pub blend_secs: f32,
    /// Collected non-fatal diagnostics (sections + graph + registry +
    /// cross-checks).
    pub warnings: Vec<String>,
}

impl WeatherDynamicConfig {
    /// Assembles the parts, sanitizes the timings to the defaults and
    /// cross-checks the graph weight names against the parsed `dw_*`
    /// sections (a weight without any section is recorded as a warning).
    pub fn new(
        sections: DynamicWeatherSections,
        dynamics: EnvironmentDynamics,
        registry: WeatherRegistry,
    ) -> Self {
        let mut warnings: Vec<String> = Vec::new();
        warnings.extend(sections.warnings().iter().map(|w| format!("sections: {w}")));
        warnings.extend(dynamics.warnings().iter().map(|w| format!("graph: {w}")));
        warnings.extend(
            registry
                .warnings
                .iter()
                .map(|w| format!("environment: {w}")),
        );
        for weight in dynamics.weights() {
            if weight.weight > 0.0 && !sections.has_weather(&weight.name) {
                warnings.push(format!(
                    "graph: weight '{}' ({}) has no dw_* section",
                    weight.name, weight.weight
                ));
            }
        }
        Self {
            sections,
            dynamics,
            registry,
            hold_secs: DEFAULT_HOLD_SECS,
            blend_secs: DEFAULT_BLEND_SECS,
            warnings,
        }
    }

    /// Parses from texts: `sections_text` is required; a missing/empty
    /// `graph_text` uses the default graph, a missing `environment_text`
    /// yields an empty registry. Returns an error for malformed sections or
    /// graph texts (never panics).
    pub fn parse(
        sections_text: &str,
        graph_text: Option<&str>,
        environment_text: Option<&str>,
    ) -> Result<Self, String> {
        let sections = DynamicWeatherSections::parse(sections_text)?;
        let dynamics = match graph_text {
            Some(text) if !text.trim().is_empty() => EnvironmentDynamics::parse(text)?,
            _ => EnvironmentDynamics::default(),
        };
        let registry = environment_text
            .map(WeatherRegistry::parse)
            .unwrap_or_default();
        Ok(Self::new(sections, dynamics, registry))
    }

    /// Loads from a game root (`<root>/gamedata/configs/...`):
    ///
    /// * required: `weathers/dynamic_weather_sections.ltx`;
    /// * optional: `weathers/weather_dynamic_graphs.ltx` — missing or
    ///   unparsable falls back to the default graph with a warning;
    /// * optional: `weathers/environment.ltx` — missing yields an empty
    ///   registry with a warning.
    ///
    /// Errors carry the failing path and reason; never panics.
    pub fn load_from_root(root: &str) -> Result<Self, String> {
        let base = std::path::Path::new(root).join("gamedata").join("configs");
        let weathers = base.join("weathers");
        let sections_path = weathers.join("dynamic_weather_sections.ltx");
        let sections_text = std::fs::read_to_string(&sections_path)
            .map_err(|e| format!("{}: {e}", sections_path.display()))?;
        let sections = DynamicWeatherSections::parse(&sections_text)
            .map_err(|e| format!("{}: {e}", sections_path.display()))?;
        let mut warnings: Vec<String> = Vec::new();
        let graph_path = weathers.join("weather_dynamic_graphs.ltx");
        let dynamics = match std::fs::read_to_string(&graph_path) {
            Ok(text) => match EnvironmentDynamics::parse(&text) {
                Ok(graph) => graph,
                Err(e) => {
                    warnings.push(format!(
                        "{}: {e}; using default weights",
                        graph_path.display()
                    ));
                    EnvironmentDynamics::default()
                }
            },
            Err(_) => {
                warnings.push(format!(
                    "{} missing; using default weights",
                    graph_path.display()
                ));
                EnvironmentDynamics::default()
            }
        };
        let env_path = weathers.join("environment.ltx");
        let registry = match std::fs::read_to_string(&env_path) {
            Ok(text) => WeatherRegistry::parse(&text),
            Err(_) => {
                warnings.push(format!("{} missing; registry empty", env_path.display()));
                WeatherRegistry::default()
            }
        };
        let mut config = Self::new(sections, dynamics, registry);
        warnings.append(&mut config.warnings);
        config.warnings = warnings;
        Ok(config)
    }

    /// Sets the dwell/blend durations, clamped via [`clamp_hold_secs`] /
    /// [`clamp_blend_secs`].
    pub fn with_timings(mut self, hold_secs: f32, blend_secs: f32) -> Self {
        self.hold_secs = clamp_hold_secs(hold_secs);
        self.blend_secs = clamp_blend_secs(blend_secs);
        self
    }

    /// The timing actually used by [`DynamicWeather`] (sanitized copy).
    pub fn sanitized_timings(&self) -> (f32, f32) {
        (
            clamp_hold_secs(self.hold_secs),
            clamp_blend_secs(self.blend_secs),
        )
    }
}

// ---------------------------------------------------------------------------
// Pure blending helper
// ---------------------------------------------------------------------------

/// Blends two weather samples by a `0..=1` factor: `0` = `current`,
/// `0.5` = midpoint, `1` = `target` (`Weather::lerp`; non-finite factors
/// fall back to 0, out-of-range values are clamped). This is the exact
/// function [`DynamicWeather::sample`] calls with its smoothstep factor.
pub fn blend_weather(current: &Weather, target: &Weather, blend: f32) -> Weather {
    let t = if blend.is_finite() {
        blend.clamp(0.0, 1.0)
    } else {
        0.0
    };
    Weather::lerp(current, target, t)
}

// ---------------------------------------------------------------------------
// Deterministic schedule + transition state machine
// ---------------------------------------------------------------------------

/// One weighted choice mapped to an index in [`DynamicWeather::names`].
#[derive(Clone, Copy, Debug)]
struct Choice {
    name_idx: usize,
    cumulative: f32,
}

/// Deterministic dynamic-weather state machine (pure model, no GPU).
///
/// * PRNG: SplitMix64 (`state = state + 0x9E3779B97F4A7C15`, z = state;
///   z = (z ^ z>>30) * 0xBF58476D1CE4E5B9; z = (z ^ z>>27) *
///   0x94D049BB133111EB; return z ^ z>>31), unit float from the top 24 bits.
///   The state is one `u64`: reproducible from `seed`, save-friendly via
///   [`Self::rng_state`] / [`Self::set_rng_state`].
/// * Timeline: starts in `initial` with a full dwell (`hold_secs`); when the
///   dwell ends a weighted draw picks the next class from the graph weights
///   (same class → just renews the dwell), otherwise a transition begins
///   (`current_name()` = source, `target_name()` = destination) and lasts
///   `blend_secs`; on completion the target becomes current and a new dwell
///   starts. [`Self::blend_factor`] is `0` while idle and
///   `smoothstep(elapsed / blend_secs)` (`p*p*(3-2p)`) while transitioning.
/// * The `dw_*` section for the transition is looked up by
///   `(current, target, slot)` where `slot = floor(time / 3600) % 24`, with
///   a fallback to the first `(current, target)` section when that slot is
///   missing ([`Self::active_section`]).
/// * `update` allocates nothing: all lookups use indices/string slices over
///   the prebuilt `names`/`choices` vectors, and the transition section is
///   stored as an index into the config.
#[derive(Clone, Debug)]
pub struct DynamicWeather {
    config: WeatherDynamicConfig,
    /// All known weather class names, graph-weight names first.
    names: Vec<String>,
    /// Cumulative positive weight table (weight order of the active graph).
    choices: Vec<Choice>,
    total_weight: f32,
    rng: u64,
    seed: u64,
    current: usize,
    target: usize,
    transitioning: bool,
    blend_elapsed: f32,
    hold_elapsed: f32,
    time: f64,
    transitions: u64,
    active_section: Option<usize>,
    active_slot: u8,
}

impl DynamicWeather {
    /// Creates the state machine in `initial` (case-insensitive; an unknown
    /// non-empty name is added to the known names, an empty one picks the
    /// first graph class) with a full dwell before the first transition.
    /// Durations from `config` are sanitized (clamped) here.
    pub fn new(mut config: WeatherDynamicConfig, initial: &str, seed: u64) -> Self {
        let (hold, blend) = config.sanitized_timings();
        config.hold_secs = hold;
        config.blend_secs = blend;
        let mut names: Vec<String> = Vec::new();
        for weight in config.dynamics.weights() {
            if !names.iter().any(|n| n.eq_ignore_ascii_case(&weight.name)) {
                names.push(weight.name.clone());
            }
        }
        for section in config.sections.sections() {
            for name in [&section.from, &section.to] {
                if !names.iter().any(|n| n.eq_ignore_ascii_case(name)) {
                    names.push(name.clone());
                }
            }
        }
        let wanted = initial.trim().to_ascii_lowercase();
        let mut current = if wanted.is_empty() {
            0
        } else if let Some(index) = names.iter().position(|n| n == &wanted) {
            index
        } else {
            names.push(wanted);
            names.len() - 1
        };
        if names.is_empty() {
            names.push("clear".to_string());
            current = 0;
        }
        let mut choices: Vec<Choice> = Vec::new();
        let mut total_weight = 0.0f32;
        for weight in config.dynamics.weights() {
            if weight.weight > 0.0 {
                if let Some(name_idx) = names
                    .iter()
                    .position(|n| n.eq_ignore_ascii_case(&weight.name))
                {
                    total_weight += weight.weight;
                    choices.push(Choice {
                        name_idx,
                        cumulative: total_weight,
                    });
                }
            }
        }
        if choices.is_empty() {
            // Defensive fallback (parsed graphs always carry a positive
            // weight): uniform over the known classes.
            for (name_idx, _) in names.iter().enumerate() {
                total_weight += 1.0;
                choices.push(Choice {
                    name_idx,
                    cumulative: total_weight,
                });
            }
        }
        Self {
            config,
            names,
            choices,
            total_weight,
            rng: seed,
            seed,
            current,
            target: current,
            transitioning: false,
            blend_elapsed: 0.0,
            hold_elapsed: 0.0,
            time: 0.0,
            transitions: 0,
            active_section: None,
            active_slot: 0,
        }
    }

    /// Advances the schedule by `dt` seconds (non-finite or non-positive
    /// values are ignored; `dt` is clamped to [`MAX_UPDATE_DT`]). Zero
    /// allocations: only numeric state, precomputed tables and string
    /// comparisons run here.
    pub fn update(&mut self, dt: f32) {
        if !dt.is_finite() || dt <= 0.0 {
            return;
        }
        let mut remaining = dt.min(MAX_UPDATE_DT);
        let hold_secs = self.config.hold_secs;
        let blend_secs = self.config.blend_secs;
        while remaining > 0.0 {
            if self.transitioning {
                let left = (blend_secs - self.blend_elapsed).max(0.0);
                if remaining < left {
                    self.blend_elapsed += remaining;
                    self.time += f64::from(remaining);
                    remaining = 0.0;
                } else {
                    remaining -= left;
                    self.time += f64::from(left);
                    self.current = self.target;
                    self.transitioning = false;
                    self.blend_elapsed = 0.0;
                    self.hold_elapsed = 0.0;
                }
            } else {
                let left = (hold_secs - self.hold_elapsed).max(0.0);
                if remaining < left {
                    self.hold_elapsed += remaining;
                    self.time += f64::from(remaining);
                    remaining = 0.0;
                } else {
                    remaining -= left;
                    self.time += f64::from(left);
                    self.hold_elapsed = hold_secs;
                    self.begin_transition();
                }
            }
        }
    }

    /// SplitMix64 step: advances the state and returns the 64-bit output.
    fn next_u64(&mut self) -> u64 {
        self.rng = self.rng.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.rng;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    /// Uniform float in `[0, 1)` from the top 24 bits of one PRNG output.
    fn next_unit(&mut self) -> f32 {
        ((self.next_u64() >> 40) as f32) / 16_777_216.0
    }

    /// Weighted pick from the active graph (consumes one PRNG output).
    fn pick_next(&mut self) -> usize {
        let r = self.next_unit() * self.total_weight;
        let mut chosen = self
            .choices
            .last()
            .map(|c| c.name_idx)
            .unwrap_or(self.current);
        for choice in &self.choices {
            if r < choice.cumulative {
                chosen = choice.name_idx;
                break;
            }
        }
        chosen
    }

    /// Called when the dwell ends: draws the next class and either starts a
    /// transition to it or (same class) renews the dwell.
    fn begin_transition(&mut self) {
        let next = self.pick_next();
        self.hold_elapsed = 0.0;
        if next == self.current {
            self.target = self.current;
            return;
        }
        let slot = ((self.time / 3600.0).floor() as i64).rem_euclid(24) as u8;
        let section = {
            let from = self.names[self.current].as_str();
            let to = self.names[next].as_str();
            self.config.sections.find_for_slot(from, to, slot)
        };
        self.target = next;
        self.transitioning = true;
        self.blend_elapsed = 0.0;
        self.active_slot = slot;
        self.active_section = section;
        self.transitions += 1;
    }

    /// The config this machine runs on (durations already sanitized).
    pub fn config(&self) -> &WeatherDynamicConfig {
        &self.config
    }

    /// All known weather class names (graph-weight names first, then the
    /// `dw_*` `from`/`to` names, then a custom initial name when given).
    pub fn weather_names(&self) -> &[String] {
        &self.names
    }

    /// Current weather class: the source of an active transition, otherwise
    /// the settled class.
    pub fn current_name(&self) -> &str {
        &self.names[self.current]
    }

    /// Destination weather class of the active transition; equals
    /// `current_name()` while idle.
    pub fn target_name(&self) -> &str {
        &self.names[self.target]
    }

    /// `true` while blending from `current_name()` to `target_name()`.
    pub fn is_transitioning(&self) -> bool {
        self.transitioning
    }

    /// Smoothstep blend progress in `0..=1`: `0` while idle, otherwise
    /// `p*p*(3 - 2p)` with `p = elapsed / blend_secs` (C1 smooth, zero slope
    /// at both ends so there is no discontinuity at weather switches).
    pub fn blend_factor(&self) -> f32 {
        if !self.transitioning {
            return 0.0;
        }
        let secs = if self.config.blend_secs > 0.0 {
            self.config.blend_secs
        } else {
            MIN_BLEND_SECS
        };
        let p = (self.blend_elapsed / secs).clamp(0.0, 1.0);
        p * p * (3.0 - 2.0 * p)
    }

    /// Blends the caller-resolved weather samples for `current_name()` and
    /// `target_name()` with [`blend_weather`] (`Weather::lerp` at
    /// [`Self::blend_factor`]); returns a clone of `current` while idle.
    pub fn sample(&self, current: &Weather, target: &Weather) -> Weather {
        if !self.transitioning {
            return current.clone();
        }
        blend_weather(current, target, self.blend_factor())
    }

    /// Simulated time in seconds (advanced only by [`Self::update`]).
    pub fn time(&self) -> f64 {
        self.time
    }

    /// Number of transitions started so far.
    pub fn transitions_started(&self) -> u64 {
        self.transitions
    }

    /// Initial seed passed to [`Self::new`].
    pub fn seed(&self) -> u64 {
        self.seed
    }

    /// Current SplitMix64 state (save this `u64`).
    pub fn rng_state(&self) -> u64 {
        self.rng
    }

    /// Restores the SplitMix64 state (e.g. from a save); the current
    /// weather/timers are kept as they are.
    pub fn set_rng_state(&mut self, state: u64) {
        self.rng = state;
    }

    /// Dwell duration actually used (seconds).
    pub fn hold_secs(&self) -> f32 {
        self.config.hold_secs
    }

    /// Blend duration actually used (seconds).
    pub fn blend_secs(&self) -> f32 {
        self.config.blend_secs
    }

    /// Changes the dwell/blend durations (clamped via [`clamp_hold_secs`] /
    /// [`clamp_blend_secs`]); in-flight timers are clamped to the new limits.
    pub fn set_timings(&mut self, hold_secs: f32, blend_secs: f32) {
        self.config.hold_secs = clamp_hold_secs(hold_secs);
        self.config.blend_secs = clamp_blend_secs(blend_secs);
        if self.transitioning {
            self.blend_elapsed = self.blend_elapsed.min(self.config.blend_secs);
        } else {
            self.hold_elapsed = self.hold_elapsed.min(self.config.hold_secs);
        }
    }

    /// Hour slot (`floor(time / 3600) % 24`) the active/last transition
    /// looked up in the `dw_*` table.
    pub fn active_slot(&self) -> u8 {
        self.active_slot
    }

    /// The `dw_<from>_<to>_<slot>` record resolved for the active/last
    /// transition (falls back to the first `(from, to)` record); `None`
    /// while idle before any transition or when no record exists for the
    /// pair (the transition itself still runs by class name).
    pub fn active_section(&self) -> Option<&DynamicWeatherSection> {
        self.active_section
            .and_then(|index| self.config.sections.sections().get(index))
    }

    /// Snapshot of the mutable machine state (timers, RNG, current/target
    /// class) for saves, diagnostics and tests. The config is not part of
    /// the snapshot: restore it into a machine built from the same config
    /// (`DynamicWeather::new` with the matching seed) via
    /// [`Self::restore_state`].
    pub fn state(&self) -> DynamicWeatherState {
        DynamicWeatherState {
            current: self.names[self.current].clone(),
            target: self.names[self.target].clone(),
            transitioning: self.transitioning,
            blend_elapsed: self.blend_elapsed,
            hold_elapsed: self.hold_elapsed,
            time: self.time,
            transitions: self.transitions,
            rng: self.rng,
            active_slot: self.active_slot,
            seed: self.seed,
        }
    }

    /// Restores a [`DynamicWeatherState`] saved by [`Self::state`]: class
    /// names must be known to this machine (case-insensitive), non-finite
    /// timers are rejected, timers are clamped to the configured dwell /
    /// blend durations and the `dw_*` section of a transition is re-resolved
    /// by `(current, target, active_slot)`. Returns an error and leaves the
    /// machine untouched when the state does not fit this config.
    pub fn restore_state(&mut self, state: &DynamicWeatherState) -> Result<(), String> {
        let find = |name: &str| -> Result<usize, String> {
            self.names
                .iter()
                .position(|n| n.eq_ignore_ascii_case(name.trim()))
                .ok_or_else(|| format!("unknown weather class '{name}'"))
        };
        let current = find(&state.current)?;
        let target = find(&state.target)?;
        if state.seed != self.seed {
            return Err(format!(
                "seed mismatch (state {}, machine {})",
                state.seed, self.seed
            ));
        }
        if !state.blend_elapsed.is_finite()
            || !state.hold_elapsed.is_finite()
            || !state.time.is_finite()
            || state.time < 0.0
        {
            return Err("non-finite or negative dynamic weather state".to_owned());
        }
        let hold = if self.config.hold_secs > 0.0 {
            self.config.hold_secs
        } else {
            DEFAULT_HOLD_SECS
        };
        let blend = if self.config.blend_secs > 0.0 {
            self.config.blend_secs
        } else {
            DEFAULT_BLEND_SECS
        };
        let transitioning = state.transitioning;
        let new_target = if transitioning { target } else { current };
        let active = if transitioning {
            let from = self.names[current].clone();
            let to = self.names[new_target].clone();
            self.config
                .sections
                .find_for_slot(&from, &to, state.active_slot.min(23))
        } else {
            None
        };
        self.current = current;
        self.target = new_target;
        self.transitioning = transitioning;
        self.blend_elapsed = if transitioning {
            state.blend_elapsed.clamp(0.0, blend)
        } else {
            0.0
        };
        self.hold_elapsed = if transitioning {
            0.0
        } else {
            state.hold_elapsed.clamp(0.0, hold)
        };
        self.time = state.time;
        self.transitions = state.transitions;
        self.rng = state.rng;
        self.active_slot = state.active_slot.min(23);
        self.active_section = active;
        Ok(())
    }
}

/// Mutable state of a [`DynamicWeather`] machine (see
/// [`DynamicWeather::state`] / [`DynamicWeather::restore_state`]).
#[derive(Clone, Debug, PartialEq)]
pub struct DynamicWeatherState {
    /// Current weather class name.
    pub current: String,
    /// Target class name (equals `current` while idle).
    pub target: String,
    /// `true` while blending from `current` to `target`.
    pub transitioning: bool,
    /// Seconds elapsed inside the active blend (`0` while idle).
    pub blend_elapsed: f32,
    /// Seconds elapsed inside the current dwell (`0` while blending).
    pub hold_elapsed: f32,
    /// Simulated time advanced by `update` (seconds).
    pub time: f64,
    /// Number of transitions started so far.
    pub transitions: u64,
    /// SplitMix64 state.
    pub rng: u64,
    /// Hour slot of the active transition (`0..24`).
    pub active_slot: u8,
    /// Seed the machine was created with (`DynamicWeather::seed`).
    pub seed: u64,
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    const REAL_ROOTS: [&str; 2] = [r"D:\Games\GlobalWarRust", r"C:\Games\stalker\GW\GlobalWar"];

    fn real_weathers_file(name: &str) -> Option<String> {
        for root in REAL_ROOTS {
            let path = Path::new(root)
                .join("gamedata")
                .join("configs")
                .join("weathers")
                .join(name);
            if let Ok(text) = std::fs::read_to_string(&path) {
                return Some(text);
            }
        }
        None
    }

    /// Builds a full 384-section table with the same layout as the shipped
    /// `dynamic_weather_sections.ltx`.
    fn synthetic_sections_text() -> String {
        let classes = ["clear", "pasmurno", "rain", "groza"];
        let mut out = String::new();
        for index in 0..24u8 {
            for from in classes {
                for to in classes {
                    let h0 = (index + 23) % 24;
                    let h1 = index;
                    let h2 = (index + 1) % 24;
                    let h3 = (index + 2) % 24;
                    let next = (index + 1) % 24;
                    out.push_str(&format!("[dw_{from}_{to}_{index}]\n"));
                    out.push_str(&format!(
                        "{h0:02}:00:00 = default_weather_{from}_{index:02}\n"
                    ));
                    out.push_str(&format!(
                        "{h1:02}:00:00 = default_weather_{from}_{index:02}\n"
                    ));
                    out.push_str(&format!("{h2:02}:00:00 = default_weather_{to}_{next:02}\n"));
                    out.push_str(&format!(
                        "{h3:02}:00:00 = default_weather_{to}_{next:02}\n\n"
                    ));
                }
            }
        }
        out
    }

    fn schedule_config(hold: f32, blend: f32, weights: &str) -> WeatherDynamicConfig {
        let sections = synthetic_sections_text();
        let graph = format!("[dynamic_default]\n{weights}");
        WeatherDynamicConfig::parse(&sections, Some(&graph), None)
            .expect("synthetic config")
            .with_timings(hold, blend)
    }

    fn weather(name: &str, fog_density: f32) -> Weather {
        Weather::parse(
            name,
            &format!(
                "[w_12]\nfog_color = 0.2, 0.2, 0.2\nfog_density = {fog_density}\nfog_distance = 100\nsun_color = 0.5, 0.5, 0.5\n"
            ),
        )
        .expect("synthetic weather")
    }

    #[test]
    fn real_sections_parse_and_lookup() {
        let Some(text) = real_weathers_file("dynamic_weather_sections.ltx") else {
            return;
        };
        let sections = DynamicWeatherSections::parse(&text).expect("real sections");
        assert_eq!(sections.section_count(), 384);
        assert!(!sections.is_empty());
        assert!(sections.warnings().is_empty(), "{:?}", sections.warnings());
        assert_eq!(
            sections.from_names(),
            &["clear", "pasmurno", "rain", "groza"]
        );
        assert_eq!(sections.to_names(), &["clear", "pasmurno", "rain", "groza"]);
        assert_eq!(sections.sections()[0].name, "dw_clear_clear_0");
        assert_eq!(sections.sections()[383].name, "dw_groza_groza_23");
        assert!(sections.has_weather("clear"));
        assert!(sections.has_weather("groza"));
        assert!(!sections.has_weather("foggy"));
        for from in sections.from_names() {
            for to in sections.to_names() {
                assert_eq!(sections.sections_for(from, to).len(), 24);
                for index in 0..24u8 {
                    let section = sections
                        .section(from, to, index)
                        .unwrap_or_else(|| panic!("missing dw_{from}_{to}_{index}"));
                    assert_eq!(section.from, *from);
                    assert_eq!(section.to, *to);
                    assert_eq!(section.index, index);
                    assert_eq!(section.hours.len(), 4);
                    let hours: Vec<u8> = section.hours.iter().map(|h| h.hour).collect();
                    let expected_hours =
                        [(index + 23) % 24, index, (index + 1) % 24, (index + 2) % 24];
                    assert_eq!(hours, expected_hours);
                    let next = (index + 1) % 24;
                    assert_eq!(
                        section.hours[0].weather,
                        format!("default_weather_{from}_{index:02}")
                    );
                    assert_eq!(
                        section.hours[1].weather,
                        format!("default_weather_{from}_{index:02}")
                    );
                    assert_eq!(
                        section.hours[2].weather,
                        format!("default_weather_{to}_{next:02}")
                    );
                    assert_eq!(
                        section.hours[3].weather,
                        format!("default_weather_{to}_{next:02}")
                    );
                }
            }
        }
        // Deterministic parse order: parsing twice gives the same value.
        let again = DynamicWeatherSections::parse(&text).expect("reparse");
        assert_eq!(sections, again);
    }

    #[test]
    fn sections_reject_empty_and_record_warnings() {
        assert!(DynamicWeatherSections::parse("").is_err());
        assert!(DynamicWeatherSections::parse("; only a comment\n\n").is_err());
        assert!(DynamicWeatherSections::parse("junk without sections").is_err());
        // `dw_` header without an index is malformed -> no valid section.
        assert!(DynamicWeatherSections::parse("[dw_clear]\n00:00:00 = x\n").is_err());
        assert!(DynamicWeatherSections::parse("[dw_clear_rain_99]\n00:00:00 = x\n").is_err());

        let sections = DynamicWeatherSections::parse(
            "\
; comment
[other_section]
foo = bar
[dw_clear_rain_3]
22:00:00 = default_weather_clear_03
garbage line
23:00:00 = default_weather_clear_03
01:00:00 = default_weather_rain_04
99:99:99 = bad
04:00:00 =
[dw_malformed]
x = y
[dw_groza_clear_5]
04:00:00 = default_weather_groza_05
",
        )
        .expect("tolerant parse");
        assert_eq!(sections.section_count(), 2);
        let clear_rain = sections.section("clear", "rain", 3).expect("clear->rain 3");
        assert_eq!(clear_rain.hours.len(), 3);
        assert_eq!(
            clear_rain.hours.iter().map(|h| h.hour).collect::<Vec<_>>(),
            vec![22, 23, 1]
        );
        assert_eq!(
            sections
                .section("groza", "clear", 5)
                .expect("groza->clear 5")
                .hours[0]
                .weather,
            "default_weather_groza_05"
        );
        let warnings = sections.warnings();
        assert!(warnings.iter().any(|w| w.contains("other_section")));
        assert!(warnings.iter().any(|w| w.contains("missing '='")));
        assert!(warnings.iter().any(|w| w.contains("99:99:99")));
        assert!(warnings.iter().any(|w| w.contains("empty weather value")));
        assert!(warnings.iter().any(|w| w.contains("dw_malformed")));
        // Header case is normalized, values are kept as written; lookups are
        // case-insensitive.
        let upper = DynamicWeatherSections::parse(
            "[DW_Clear_Rain_3]\n01:00:00 = Default_Weather_Rain_04\n",
        )
        .expect("uppercase header");
        assert_eq!(upper.sections()[0].name, "dw_clear_rain_3");
        assert_eq!(
            upper.section("CLEAR", "RAIN", 3).expect("ci lookup").hours[0].weather,
            "Default_Weather_Rain_04"
        );
    }

    #[test]
    fn parses_real_graph_and_environment() {
        if let Some(text) = real_weathers_file("weather_dynamic_graphs.ltx") {
            let graph = EnvironmentDynamics::parse(&text).expect("real graph");
            assert_eq!(graph.section(), "dynamic_default");
            assert_eq!(graph.graphs().len(), 1);
            let weights = graph.weights();
            let names: Vec<&str> = weights.iter().map(|w| w.name.as_str()).collect();
            assert_eq!(names, vec!["clear", "pasmurno", "rain", "groza"]);
            assert!((weights[0].weight - 0.5).abs() < 1e-6);
            assert!((weights[1].weight - 0.3).abs() < 1e-6);
            assert!((weights[2].weight - 0.1).abs() < 1e-6);
            assert!((weights[3].weight - 0.1).abs() < 1e-6);
            assert!((graph.total_weight() - 1.0).abs() < 1e-6);
            assert!(graph.warnings().is_empty(), "{:?}", graph.warnings());
        }
        if let Some(text) = real_weathers_file("environment.ltx") {
            let registry = WeatherRegistry::parse(&text);
            assert_eq!(registry.weathers.len(), 16);
            assert_eq!(registry.dynamic_sections.len(), 384);
            assert_eq!(registry.includes.len(), 22);
            assert!(registry.has_weather("default"));
            assert!(registry.has_weather("marsh"));
            assert!(registry.has_dynamic_section("dw_groza_clear_23"));
            assert!(!registry.is_empty());
            assert!(registry.warnings.is_empty(), "{:?}", registry.warnings);
        }
        let atmosfear = Path::new(
            r"D:\Games\GlobalWarRust\gamedata\configs\environment\dynamic_weather_graphs.ltx",
        );
        if let Ok(text) = std::fs::read_to_string(atmosfear) {
            let graph = EnvironmentDynamics::parse(&text).expect("atmosfear graphs");
            assert_eq!(graph.section(), "dynamic_default");
            assert_eq!(graph.graphs().len(), 10);
            let names: Vec<&str> = graph.weights().iter().map(|w| w.name.as_str()).collect();
            assert_eq!(
                names,
                vec!["clear", "partly", "foggy", "cloudy", "rain", "thunder"]
            );
            assert!((graph.weights()[0].weight - 0.2).abs() < 1e-6);
            assert!(graph.graph("atmosfear_stormy").is_some());
            assert!(graph.warnings().is_empty(), "{:?}", graph.warnings());
        }
    }

    #[test]
    fn graph_parse_is_tolerant_and_clamps() {
        assert!(EnvironmentDynamics::parse("").is_err());
        assert!(EnvironmentDynamics::parse("; nothing\n[empty]\nbad = text\n").is_err());
        let graph = EnvironmentDynamics::parse(
            "\
; comment
[first]
clear = 0.5
rain = -2
[first_alt]
clear = 0
[dynamic_default]
clear = 2
pasmurno = abc
rain = 0.5
groza = -1
pasmurno = 1.5
",
        )
        .expect("tolerant graph");
        assert_eq!(graph.section(), "dynamic_default");
        assert_eq!(graph.graphs().len(), 3);
        let names: Vec<&str> = graph.weights().iter().map(|w| w.name.as_str()).collect();
        assert_eq!(names, vec!["clear", "rain", "groza", "pasmurno"]);
        assert_eq!(graph.weights()[0].weight, 2.0);
        assert_eq!(graph.weights()[1].weight, 0.5);
        assert_eq!(
            graph.weights()[2].weight,
            0.0,
            "negative weight clamped to 0"
        );
        assert_eq!(graph.weights()[3].weight, 1.5);
        assert!(graph.warnings().iter().any(|w| w.contains("abc")));
        let first = graph.graph("first").expect("first graph");
        assert_eq!(first.weights[0].weight, 0.5);
        assert_eq!(first.weights[1].weight, 0.0);
        // Without `dynamic_default`, the first positive section wins.
        let fallback =
            EnvironmentDynamics::parse("[a]\nx = 0\n[b]\ny = 1\n").expect("first positive");
        assert_eq!(fallback.section(), "b");
        assert_eq!(fallback.weights()[0].name, "y");
        // Default graph matches the shipped GW weights.
        let default = EnvironmentDynamics::default();
        assert_eq!(default.section(), "dynamic_default");
        assert_eq!(default.weights().len(), 4);
        assert!((default.total_weight() - 1.0).abs() < 1e-6);
        assert_eq!(default.weights()[0].name, "clear");
        assert_eq!(default.weights()[0].weight, 0.5);
    }

    #[test]
    fn config_parse_and_load_from_root() {
        let sections = synthetic_sections_text();
        let config = WeatherDynamicConfig::parse(
            &sections,
            Some("[dynamic_default]\nclear = 0.7\nunknown = 0.3\n"),
            Some("#include \"a.ltx\"\n#bogus\n[weathers]\nmap = sect_map\ndw_clear_rain_0 = dw_clear_rain_0\n[weather_effects]\nsurge = x\n"),
        )
        .expect("synthetic config");
        assert_eq!(config.sections.section_count(), 384);
        assert_eq!(config.dynamics.weights().len(), 2);
        assert_eq!(config.registry.weathers, vec!["map"]);
        assert_eq!(config.registry.dynamic_sections, vec!["dw_clear_rain_0"]);
        assert_eq!(config.registry.includes, vec!["a.ltx"]);
        assert!(config
            .registry
            .warnings
            .iter()
            .any(|w| w.contains("#bogus")));
        assert!(
            config.warnings.iter().any(|w| w.contains("'unknown'")),
            "{:?}",
            config.warnings
        );
        assert!(!config.warnings.iter().any(|w| w.contains("'clear'")));
        assert_eq!(config.hold_secs, DEFAULT_HOLD_SECS);
        assert_eq!(config.blend_secs, DEFAULT_BLEND_SECS);
        // Missing graph text -> default graph; missing env -> empty registry.
        let minimal = WeatherDynamicConfig::parse(&sections, None, None).expect("minimal config");
        assert_eq!(minimal.dynamics.weights().len(), 4);
        assert!(minimal.registry.is_empty());
        assert!(minimal.warnings.is_empty(), "{:?}", minimal.warnings);
        // Empty / malformed sections -> error.
        assert!(WeatherDynamicConfig::parse("", None, None).is_err());

        // Real roots when present.
        for root in REAL_ROOTS {
            let path = Path::new(root)
                .join("gamedata")
                .join("configs")
                .join("weathers")
                .join("dynamic_weather_sections.ltx");
            if !path.is_file() {
                continue;
            }
            let config = WeatherDynamicConfig::load_from_root(root).expect("load real root");
            assert_eq!(config.sections.section_count(), 384);
            assert_eq!(config.dynamics.section(), "dynamic_default");
            assert_eq!(config.dynamics.weights().len(), 4);
            assert_eq!(config.hold_secs, DEFAULT_HOLD_SECS);
            assert_eq!(config.blend_secs, DEFAULT_BLEND_SECS);
            assert_eq!(config.registry.weathers.len(), 16);
            assert_eq!(config.registry.dynamic_sections.len(), 384);
            assert!(config.warnings.is_empty(), "{root}: {:?}", config.warnings);
            let custom = config.with_timings(100.0, 5.0);
            assert_eq!(custom.hold_secs, 100.0);
            assert_eq!(custom.blend_secs, 5.0);
            break;
        }
        let err = WeatherDynamicConfig::load_from_root(r"C:\nonexistent-gwe-weather-root-xyz")
            .expect_err("missing root must error");
        assert!(err.contains("dynamic_weather_sections.ltx"), "{err}");
    }

    #[test]
    fn schedule_same_seed_reproducible_and_seed_sensitive() {
        let weights = "clear = 0.5\npasmurno = 0.3\nrain = 0.1\ngroza = 0.1\n";
        let config = schedule_config(30.0, 5.0, weights);
        let classes = ["clear", "pasmurno", "rain", "groza"];
        let run = |seed: u64| -> (Vec<String>, u64, u64) {
            let mut weather = DynamicWeather::new(config.clone(), "clear", seed);
            let mut trace = Vec::new();
            for step in 0..36_000u32 {
                weather.update(0.1);
                if step % 100 == 0 {
                    trace.push(format!(
                        "{:.1}:{}>{}:{:.4}",
                        weather.time(),
                        weather.current_name(),
                        weather.target_name(),
                        weather.blend_factor()
                    ));
                }
                for name in [weather.current_name(), weather.target_name()] {
                    assert!(classes.contains(&name), "chosen unknown class {name}");
                }
                if weather.is_transitioning() {
                    let section = weather.active_section().expect("dw_* section resolved");
                    assert_eq!(section.from, weather.current_name());
                    assert_eq!(section.to, weather.target_name());
                }
            }
            assert!(
                (weather.time() - 3600.0).abs() < 1e-2,
                "time {}",
                weather.time()
            );
            (trace, weather.rng_state(), weather.transitions_started())
        };
        let a = run(42);
        let b = run(42);
        let c = run(7);
        assert_eq!(a.0, b.0, "same seed -> identical trace");
        assert_eq!(a.1, b.1, "same seed -> same rng state");
        assert_eq!(a.2, b.2, "same seed -> same transition count");
        assert!(a.2 > 0, "transitions happen");
        assert_ne!(a.0, c.0, "different seed -> different trace");
    }

    #[test]
    fn blend_factor_is_smooth_and_continuous() {
        let config = schedule_config(10.0, 5.0, "clear = 0\npasmurno = 1\nrain = 1\ngroza = 1\n");
        let weathers = [
            ("clear", weather("clear", 0.1)),
            ("pasmurno", weather("pasmurno", 0.3)),
            ("rain", weather("rain", 0.6)),
            ("groza", weather("groza", 0.9)),
        ];
        let lookup = |name: &str| -> &Weather {
            &weathers
                .iter()
                .find(|(n, _)| *n == name)
                .expect("known class")
                .1
        };
        let mut machine = DynamicWeather::new(config, "clear", 12);
        let mut transitions = Vec::new();
        let mut starts = Vec::new();
        let mut blend_start: Option<f64> = None;
        let mut prev_factor = 0.0f32;
        let mut prev_fog: Option<f32> = None;
        let max_fog_range = 0.9f32 - 0.1f32;
        let dt = 0.1f32;
        let blend = 5.0f32;
        for _ in 0..20_000u32 {
            machine.update(dt);
            let factor = machine.blend_factor();
            if machine.is_transitioning() {
                let delta_factor = (factor - prev_factor).abs();
                assert!(
                    delta_factor <= 1.5 * dt / blend + 1e-4,
                    "blend factor jump {delta_factor} at t={}",
                    machine.time()
                );
                prev_factor = factor;
            } else {
                // Idle: `blend_factor` is defined as 0; the sampled weather
                // stays continuous across the settle (checked below).
                assert_eq!(factor, 0.0);
                prev_factor = 0.0;
            }
            let sample = machine.sample(
                lookup(machine.current_name()),
                lookup(machine.target_name()),
            );
            if let Some(prev) = prev_fog {
                let delta = (sample.fog_density - prev).abs();
                assert!(
                    delta <= max_fog_range * 1.5 * dt / blend + 1e-4,
                    "weather jump {delta} at t={} ({:?} -> {:?})",
                    machine.time(),
                    machine.current_name(),
                    machine.target_name()
                );
            }
            assert!(sample.fog_density.is_finite());
            prev_fog = Some(sample.fog_density);
            match (machine.is_transitioning(), blend_start) {
                (true, None) => {
                    blend_start = Some(machine.time());
                    starts.push(machine.time());
                }
                (false, Some(t0)) => {
                    transitions.push(machine.time() - t0);
                    blend_start = None;
                }
                _ => {}
            }
        }
        assert!(!transitions.is_empty(), "no transitions in 2000 s");
        let blend_f64 = f64::from(blend);
        for duration in &transitions {
            assert!(
                (duration - blend_f64).abs() <= 0.15,
                "blend duration {duration} != {blend}"
            );
        }
        for pair in starts.windows(2) {
            let gap = pair[1] - pair[0];
            assert!(
                gap >= blend_f64 + 10.0 - 0.2,
                "transitions closer than hold+blend: {gap}"
            );
            let k = ((gap - blend_f64) / 10.0).round();
            assert!(k >= 1.0);
            assert!(
                (gap - (blend_f64 + k * 10.0)).abs() <= 0.2,
                "gap {gap} is not blend + k*hold"
            );
        }
    }

    #[test]
    fn sample_matches_weather_lerp_at_endpoints() {
        let a = weather("clear", 0.1);
        let b = weather("rain", 0.7);
        assert_eq!(blend_weather(&a, &b, 0.0), Weather::lerp(&a, &b, 0.0));
        assert_eq!(blend_weather(&a, &b, 0.5), Weather::lerp(&a, &b, 0.5));
        assert_eq!(blend_weather(&a, &b, 1.0), Weather::lerp(&a, &b, 1.0));
        assert_eq!(blend_weather(&a, &b, f32::NAN), Weather::lerp(&a, &b, 0.0));
        assert_eq!(blend_weather(&a, &b, 5.0), Weather::lerp(&a, &b, 1.0));
        assert_eq!(blend_weather(&a, &b, -1.0), Weather::lerp(&a, &b, 0.0));

        let config = schedule_config(10.0, 6.0, "clear = 0\nrain = 1\n");
        let mut machine = DynamicWeather::new(config, "clear", 1);
        assert_eq!(machine.current_name(), "clear");
        assert_eq!(machine.target_name(), "clear");
        assert!(!machine.is_transitioning());
        assert_eq!(machine.blend_factor(), 0.0);
        // Untouched before any update: sample returns the current weather.
        assert_eq!(machine.sample(&a, &b), a.clone());
        assert_eq!(machine.time(), 0.0);

        // After the dwell the transition starts at blend factor 0.
        machine.update(10.0);
        assert!(machine.is_transitioning());
        assert_eq!(machine.current_name(), "clear");
        assert_eq!(machine.target_name(), "rain");
        assert_eq!(machine.blend_factor(), 0.0);
        assert_eq!(machine.sample(&a, &b), Weather::lerp(&a, &b, 0.0));
        // Half way: smoothstep(0.5) = 0.5 -> sample == lerp(0.5).
        machine.update(3.0);
        assert!(
            (machine.blend_factor() - 0.5).abs() < 1e-6,
            "blend {}",
            machine.blend_factor()
        );
        assert_eq!(machine.sample(&a, &b), Weather::lerp(&a, &b, 0.5));
        // Just before the end the factor approaches 1.
        machine.update(2.9);
        assert!(machine.blend_factor() > 0.99);
        assert_eq!(
            machine.sample(&a, &b),
            Weather::lerp(&a, &b, machine.blend_factor())
        );
        // The transition settles exactly at blend_secs: current becomes the
        // target, blend factor returns to 0 and sample returns the target.
        machine.update(0.1);
        assert!(!machine.is_transitioning());
        assert_eq!(machine.current_name(), "rain");
        assert_eq!(machine.target_name(), "rain");
        assert_eq!(machine.blend_factor(), 0.0);
        assert_eq!(machine.sample(&b, &b), b.clone());
        assert_eq!(machine.transitions_started(), 1);
        // Weather::lerp endpoint values equal the target weather fields.
        let end = Weather::lerp(&a, &b, 1.0);
        assert!((end.fog_density - b.fog_density).abs() < 1e-6);
    }

    #[test]
    fn missing_transition_section_falls_back() {
        // Only `dw_clear_rain_5` exists: a transition at hour slot 0 falls
        // back to the first (clear, rain) record.
        let sections = "\
[dw_clear_rain_5]
04:00:00 = default_weather_clear_05
05:00:00 = default_weather_clear_05
06:00:00 = default_weather_rain_06
07:00:00 = default_weather_rain_06
";
        let config = WeatherDynamicConfig::parse(
            sections,
            Some("[dynamic_default]\nclear = 0\nrain = 1\n"),
            None,
        )
        .expect("config")
        .with_timings(10.0, 5.0);
        assert!(config.warnings.is_empty(), "{:?}", config.warnings);
        let mut machine = DynamicWeather::new(config, "clear", 99);
        machine.update(10.0);
        assert!(machine.is_transitioning());
        assert_eq!(machine.target_name(), "rain");
        let section = machine.active_section().expect("fallback section");
        assert_eq!(section.name, "dw_clear_rain_5");
        assert_eq!(section.index, 5);
        assert_eq!(machine.active_slot(), 0, "slot comes from the clock hour");
        // The blend still runs over the configured duration.
        machine.update(2.5);
        assert!((machine.blend_factor() - 0.5).abs() < 1e-6);
        machine.update(2.5);
        assert!(!machine.is_transitioning());
        assert_eq!(machine.current_name(), "rain");

        // No (clear, rain) section at all: the class transition still runs,
        // only the `dw_*` lookup is `None`.
        let no_pair = WeatherDynamicConfig::parse(
            "[dw_groza_pasmurno_7]\n06:00:00 = default_weather_groza_08\n",
            Some("[dynamic_default]\nclear = 0\nrain = 1\n"),
            None,
        )
        .expect("config without matching pair")
        .with_timings(5.0, 2.0);
        assert!(
            no_pair.warnings.iter().any(|w| w.contains("'rain'")),
            "{:?}",
            no_pair.warnings
        );
        let mut machine = DynamicWeather::new(no_pair, "clear", 1);
        machine.update(5.0);
        assert!(machine.is_transitioning());
        assert_eq!(machine.target_name(), "rain");
        assert!(machine.active_section().is_none());

        // Pure self-loop weight: no transitions at all, dwell renews.
        let self_loop = WeatherDynamicConfig::parse(
            &synthetic_sections_text(),
            Some("[dynamic_default]\nrain = 1\n"),
            None,
        )
        .expect("self loop config")
        .with_timings(10.0, 2.0);
        let mut machine = DynamicWeather::new(self_loop, "rain", 5);
        machine.update(1000.0);
        assert!(!machine.is_transitioning());
        assert_eq!(machine.current_name(), "rain");
        assert_eq!(machine.target_name(), "rain");
        assert_eq!(machine.transitions_started(), 0);
        assert!((machine.time() - 1000.0).abs() < 1e-2);
    }

    #[test]
    fn timings_clamp_and_rng_state_roundtrip() {
        assert_eq!(clamp_blend_secs(0.0), MIN_BLEND_SECS);
        assert_eq!(clamp_blend_secs(500.0), MAX_BLEND_SECS);
        assert_eq!(clamp_blend_secs(f32::NAN), DEFAULT_BLEND_SECS);
        assert_eq!(clamp_blend_secs(f32::INFINITY), DEFAULT_BLEND_SECS);
        assert_eq!(clamp_hold_secs(0.0), MIN_HOLD_SECS);
        assert_eq!(clamp_hold_secs(1e9), MAX_HOLD_SECS);
        assert_eq!(clamp_hold_secs(f32::NAN), DEFAULT_HOLD_SECS);
        assert_eq!(clamp_hold_secs(f32::NEG_INFINITY), DEFAULT_HOLD_SECS);

        let config = schedule_config(0.0, 999.0, "clear = 0.5\nrain = 0.5\n");
        assert_eq!(config.hold_secs, MIN_HOLD_SECS);
        assert_eq!(config.blend_secs, MAX_BLEND_SECS);
        let clamped = config.with_timings(f32::NAN, -3.0);
        assert_eq!(clamped.hold_secs, DEFAULT_HOLD_SECS);
        assert_eq!(clamped.blend_secs, MIN_BLEND_SECS);

        let config = schedule_config(10.0, 5.0, "clear = 0.5\nrain = 0.5\n");
        let mut machine = DynamicWeather::new(config.clone(), "clear", 123);
        machine.update(37.5);
        let snapshot = machine.clone();
        let mut other = snapshot.clone();
        for _ in 0..500 {
            machine.update(0.5);
            other.update(0.5);
        }
        assert_eq!(machine.current_name(), other.current_name());
        assert_eq!(machine.target_name(), other.target_name());
        assert_eq!(machine.rng_state(), other.rng_state());
        assert_eq!(machine.time(), other.time());
        assert_eq!(machine.transitions_started(), other.transitions_started());
        assert_eq!(machine.seed(), 123);
        // set_timings clamps and keeps the state valid.
        let mut timed = DynamicWeather::new(config.clone(), "clear", 7);
        timed.set_timings(0.0, 999.0);
        assert_eq!(timed.hold_secs(), MIN_HOLD_SECS);
        assert_eq!(timed.blend_secs(), MAX_BLEND_SECS);
        // rng state roundtrip: restoring state reproduces the next picks.
        let state = snapshot.rng_state();
        let mut restored = snapshot.clone();
        restored.set_rng_state(state);
        assert_eq!(restored.rng_state(), state);
        let mut fresh = DynamicWeather::new(config.clone(), "clear", 0);
        fresh.set_rng_state(state);
        assert_eq!(fresh.rng_state(), state);
        // Invalid dt is ignored, huge dt is clamped to MAX_UPDATE_DT.
        let mut dt_machine = DynamicWeather::new(config, "clear", 1);
        dt_machine.update(f32::NAN);
        dt_machine.update(f32::NAN * 0.0);
        dt_machine.update(-5.0);
        assert_eq!(dt_machine.time(), 0.0);
        dt_machine.update(f32::MAX);
        assert!((dt_machine.time() - f64::from(MAX_UPDATE_DT)).abs() < 1e-2);
        // Zero / negative / NaN dt on a live machine changes nothing.
        let t0 = machine.time();
        let rng0 = machine.rng_state();
        machine.update(0.0);
        machine.update(-1.0);
        machine.update(f32::INFINITY);
        assert_eq!(machine.time(), t0);
        assert_eq!(machine.rng_state(), rng0);
    }

    #[test]
    fn timing_defaults_match_plan() {
        assert!((MIN_BLEND_SECS..=15.0).contains(&DEFAULT_BLEND_SECS));
        assert!((5.0..=15.0).contains(&DEFAULT_BLEND_SECS));
        assert!((MIN_BLEND_SECS..=MAX_BLEND_SECS).contains(&DEFAULT_BLEND_SECS));
        assert!((MIN_HOLD_SECS..=MAX_HOLD_SECS).contains(&DEFAULT_HOLD_SECS));
        assert_eq!(DEFAULT_GRAPH_WEIGHTS.iter().map(|w| w.1).sum::<f32>(), 1.0);
    }
}
