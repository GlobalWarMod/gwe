//! Declarative data patches `patches/*.patch.toml` mapped to
//! [`gwe_registry::PatchLayer`] (plan 45 §3.5, Appendix A).
//!
//! ```toml
//! [[patch]]
//! target = "items:wpn_ak74"
//! set.cost = 15000              # `set` table at record level = field-wise set
//!
//! [[patch]]
//! target = "items:demo_addon_flask"
//! replace = { name = "st_demo_flask", cost = 50 }   # replace whole record
//!
//! [[patch]]
//! target = "trade:trader_demo"  # list record
//! append = "demo_addon_flask"
//! ```
//!
//! Mapping of TOML keys to [`PatchOp`]:
//!
//! | TOML | Target | `PatchOp` |
//! |---|---|---|
//! | `set = 42` / `set = "x"` / `set.cost = 15000` (scalar/list) | record/field | `Set` |
//! | `set = { a = 1, b = 2 }` (table) | record | `Merge` (sets listed fields, keeps others) |
//! | `set = { ... }` (table) | field | `Set` (replaces the field value) |
//! | `replace = ...` | any | `Replace` (replaces whole record/field) |
//! | `merge = { ... }` | any | `Merge` (recursive map merge) |
//! | `append = <value>` | any | `Append` (element of a list) |
//! | `prepend = <value>` | any | `Prepend` |
//! | `remove = true` | record/field | `Remove` |
//!
//! Optional keys: `condition` (string evaluated by the host) and `order`
//! (ordering offset inside the addon layer; default 0). The patch owner is
//! [`gwe_registry::Owner::Addon`] and the order key is
//! `Order::new(0, rank, seq)`: load `rank` decides precedence between addons
//! (the resolver already folded `priority` into the rank, so priority is
//! never compared a second time), and the explicit `order` only orders
//! patches inside one addon layer. `PatchLayer::push` assigns the
//! deterministic sequence number in that sorted order.

use std::fs;
use std::path::{Path, PathBuf};

use gwe_registry::{
    AddonId, Order, Owner, Patch, PatchLayer, PatchOp, PatchTarget, Value,
};
use toml::{Table, Value as Toml};

use crate::diagnostic::{codes, Diagnostic};

/// One declarative patch entry.
#[derive(Clone, Debug, PartialEq)]
pub struct PatchDef {
    /// Source file relative to the addon folder (set by [`load_addon_patches`]).
    pub source: Option<String>,
    /// Registry record target (`<registry>:<id>[.<field>]`).
    pub target: PatchTarget,
    /// Operation mapped to `gwe_registry`.
    pub op: PatchOp,
    /// Optional condition name.
    pub condition: Option<String>,
    /// Order offset inside the addon.
    pub order: i32,
}

/// Result of parsing one `.patch.toml` source.
#[derive(Clone, Debug, Default)]
pub struct PatchOutcome {
    /// Parsed patches; `None` when at least one error was reported.
    pub patches: Option<Vec<PatchDef>>,
    /// All errors and warnings.
    pub diagnostics: Vec<Diagnostic>,
}

impl PatchOutcome {
    /// Iterate errors.
    pub fn errors(&self) -> impl Iterator<Item = &Diagnostic> {
        self.diagnostics.iter().filter(|d| d.is_error())
    }

    /// Iterate warnings.
    pub fn warnings(&self) -> impl Iterator<Item = &Diagnostic> {
        self.diagnostics.iter().filter(|d| d.is_warning())
    }

    /// True when an error was reported.
    pub fn has_errors(&self) -> bool {
        self.diagnostics.iter().any(Diagnostic::is_error)
    }

    /// True when parsing succeeded.
    pub fn is_valid(&self) -> bool {
        self.patches.is_some()
    }
}

/// All patches collected from the `patches/` folder of one addon.
#[derive(Clone, Debug, Default)]
pub struct PatchCollection {
    /// Patch files in deterministic order.
    pub files: Vec<PathBuf>,
    /// Parsed patches in file/entry order.
    pub patches: Vec<PatchDef>,
    /// Diagnostics with paths prefixed by the patch file name.
    pub diagnostics: Vec<Diagnostic>,
}

impl PatchCollection {
    /// True when no error diagnostic was collected.
    pub fn is_valid(&self) -> bool {
        !self.diagnostics.iter().any(Diagnostic::is_error)
    }

    /// Number of errors.
    pub fn error_count(&self) -> usize {
        self.diagnostics.iter().filter(|d| d.is_error()).count()
    }
}

/// Parse patch definitions from TOML text.
pub fn parse_patches(src: &str) -> PatchOutcome {
    let mut diags: Vec<Diagnostic> = Vec::new();
    let table: Table = match toml::from_str(src) {
        Ok(table) => table,
        Err(err) => {
            diags.push(Diagnostic::error(
                codes::PATCH_SYNTAX,
                "<root>",
                format!("TOML syntax error: {err}"),
            ));
            return PatchOutcome {
                patches: None,
                diagnostics: diags,
            };
        }
    };
    for key in table.keys() {
        if key != "patch" {
            diags.push(Diagnostic::warning(
                codes::PATCH_UNKNOWN_KEY,
                key.clone(),
                "unknown top-level patch file key (ignored)",
            ));
        }
    }
    let mut out = Vec::new();
    if let Some(value) = table.get("patch") {
        let Toml::Array(array) = value else {
            diags.push(Diagnostic::error(
                codes::PATCH_FIELD_TYPE,
                "patch",
                format!("`patch` must be an array of tables, got {}", toml_type(value)),
            ));
            return PatchOutcome {
                patches: None,
                diagnostics: diags,
            };
        };
        for (i, item) in array.iter().enumerate() {
            let base = format!("patch[{i}]");
            let Toml::Table(entry) = item else {
                diags.push(Diagnostic::error(
                    codes::PATCH_FIELD_TYPE,
                    base,
                    format!("expected table, got {}", toml_type(item)),
                ));
                continue;
            };
            for key in entry.keys() {
                if !matches!(
                    key.as_str(),
                    "target"
                        | "set"
                        | "merge"
                        | "append"
                        | "prepend"
                        | "replace"
                        | "remove"
                        | "condition"
                        | "order"
                ) {
                    diags.push(Diagnostic::warning(
                        codes::PATCH_UNKNOWN_KEY,
                        format!("{base}.{key}"),
                        "unknown patch key (ignored)",
                    ));
                }
            }
            let target = match entry.get("target") {
                Some(Toml::String(spec)) => match PatchTarget::parse(spec) {
                    Ok(target) => target,
                    Err(err) => {
                        diags.push(Diagnostic::error(
                            codes::PATCH_TARGET,
                            format!("{base}.target"),
                            err.to_string(),
                        ));
                        continue;
                    }
                },
                Some(other) => {
                    diags.push(Diagnostic::error(
                        codes::PATCH_FIELD_TYPE,
                        format!("{base}.target"),
                        format!("`target` must be a string, got {}", toml_type(other)),
                    ));
                    continue;
                }
                None => {
                    diags.push(Diagnostic::error(
                        codes::PATCH_TARGET,
                        format!("{base}.target"),
                        "missing required field `target`",
                    ));
                    continue;
                }
            };
            let ops = ["set", "merge", "append", "prepend", "replace", "remove"];
            let present: Vec<&str> = ops
                .iter()
                .copied()
                .filter(|key| entry.contains_key(*key))
                .collect();
            if present.len() != 1 {
                diags.push(Diagnostic::error(
                    codes::PATCH_OP,
                    &base,
                    if present.is_empty() {
                        "missing patch operation (one of set, merge, append, prepend, replace, remove)"
                    } else {
                        "exactly one patch operation is allowed per [[patch]]"
                    },
                ));
                continue;
            }
            let key = present[0];
            let value = &entry[key];
            let op = match key {
                "set" => match value {
                    Toml::Table(_) if target.field.is_none() => {
                        PatchOp::Merge(toml_to_value(value))
                    }
                    _ => PatchOp::Set(toml_to_value(value)),
                },
                "merge" => PatchOp::Merge(toml_to_value(value)),
                "append" => PatchOp::Append(toml_to_value(value)),
                "prepend" => PatchOp::Prepend(toml_to_value(value)),
                "replace" => PatchOp::Replace(toml_to_value(value)),
                "remove" => match value {
                    Toml::Boolean(true) => PatchOp::Remove,
                    other => {
                        diags.push(Diagnostic::error(
                            codes::PATCH_FIELD_TYPE,
                            format!("{base}.remove"),
                            format!(
                                "`remove` must be true, got {}",
                                toml_type(other)
                            ),
                        ));
                        continue;
                    }
                },
                _ => unreachable!(),
            };
            let condition = match entry.get("condition") {
                None => None,
                Some(Toml::String(s)) => Some(s.clone()),
                Some(other) => {
                    diags.push(Diagnostic::error(
                        codes::PATCH_FIELD_TYPE,
                        format!("{base}.condition"),
                        format!("`condition` must be a string, got {}", toml_type(other)),
                    ));
                    None
                }
            };
            let order = match entry.get("order") {
                None => 0,
                Some(Toml::Integer(n)) => match i32::try_from(*n) {
                    Ok(v) => v,
                    Err(_) => {
                        diags.push(Diagnostic::error(
                            codes::PATCH_FIELD_TYPE,
                            format!("{base}.order"),
                            format!("integer {n} is out of i32 range"),
                        ));
                        0
                    }
                },
                Some(other) => {
                    diags.push(Diagnostic::error(
                        codes::PATCH_FIELD_TYPE,
                        format!("{base}.order"),
                        format!("`order` must be an integer, got {}", toml_type(other)),
                    ));
                    0
                }
            };
            out.push(PatchDef {
                source: None,
                target,
                op,
                condition,
                order,
            });
        }
    }
    let has_errors = diags.iter().any(Diagnostic::is_error);
    PatchOutcome {
        patches: if has_errors { None } else { Some(out) },
        diagnostics: diags,
    }
}

/// Parse a patch file from disk (`source` is the path shown in diagnostics).
pub fn parse_patch_file(path: &Path, source: &str) -> PatchOutcome {
    let src = match fs::read_to_string(path) {
        Ok(src) => src,
        Err(err) => {
            return PatchOutcome {
                patches: None,
                diagnostics: vec![Diagnostic::error(
                    codes::PATCH_FILE_MISSING,
                    source,
                    format!("cannot read '{}': {err}", path.display()),
                )],
            }
        }
    };
    let mut outcome = parse_patches(&src);
    for diag in &mut outcome.diagnostics {
        diag.path = format!("{source}:{}", diag.path);
    }
    if let Some(patches) = outcome.patches.as_mut() {
        for patch in patches {
            patch.source = Some(source.to_string());
        }
    }
    outcome
}

/// Load and parse every top-level `patches/*.patch.toml` file of an addon.
pub fn load_addon_patches(addon_dir: &Path) -> PatchCollection {
    let mut collection = PatchCollection::default();
    let patches_dir = addon_dir.join("patches");
    if !patches_dir.is_dir() {
        return collection;
    }
    let mut names: Vec<String> = Vec::new();
    if let Ok(rd) = fs::read_dir(&patches_dir) {
        for entry in rd.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.ends_with(".patch.toml") && entry.path().is_file() {
                names.push(name);
            }
        }
    }
    names.sort_by(|a, b| {
        a.to_ascii_lowercase()
            .cmp(&b.to_ascii_lowercase())
            .then_with(|| a.cmp(b))
    });
    for name in names {
        let path = patches_dir.join(&name);
        let source = format!("patches/{name}");
        let outcome = parse_patch_file(&path, &source);
        collection.files.push(path);
        collection.diagnostics.extend(outcome.diagnostics);
        if let Some(patches) = outcome.patches {
            collection.patches.extend(patches);
        }
    }
    collection
}

/// Append an addon's parsed patches to a [`PatchLayer`].
///
/// Precedence is controlled by the resolver's final layer order `rank`
/// (greater = higher, matching VFS layers): patches of a higher-rank addon
/// always apply after a lower-rank one, regardless of `[addon] priority`.
/// The explicit patch `order` only orders patches inside this addon layer.
/// `priority` is kept in the signature for source compatibility and is
/// deliberately not compared again (plan 82 §3 A4).
pub fn extend_patch_layer(
    layer: &mut PatchLayer,
    addon: &AddonId,
    rank: u16,
    priority: i32,
    patches: &[PatchDef],
) {
    let _ = priority;
    let owner = Owner::addon(addon.clone());
    let mut ordered: Vec<&PatchDef> = patches.iter().collect();
    ordered.sort_by_key(|def| def.order);
    for def in ordered {
        let order = Order::new(0, rank, 0);
        let mut patch = Patch::new(def.target.clone(), def.op.clone(), owner.clone())
            .with_order(order);
        if let Some(condition) = &def.condition {
            patch = patch.with_condition(condition.clone());
        }
        layer.push(patch);
    }
}

/// Convert a TOML value to a [`gwe_registry::Value`] (maps sorted by key for
/// deterministic ordering).
pub fn toml_to_value(value: &Toml) -> Value {
    match value {
        Toml::String(s) => Value::Str(s.clone()),
        Toml::Integer(n) => Value::Int(*n),
        Toml::Float(f) => Value::Float(*f),
        Toml::Boolean(b) => Value::Bool(*b),
        Toml::Datetime(dt) => Value::Str(dt.to_string()),
        Toml::Array(items) => Value::List(items.iter().map(toml_to_value).collect()),
        Toml::Table(table) => {
            let mut pairs: Vec<(String, Value)> = table
                .iter()
                .map(|(k, v)| (k.clone(), toml_to_value(v)))
                .collect();
            pairs.sort_by(|a, b| a.0.cmp(&b.0));
            Value::Map(pairs)
        }
    }
}

fn toml_type(value: &Toml) -> &'static str {
    match value {
        Toml::String(_) => "string",
        Toml::Integer(_) => "integer",
        Toml::Float(_) => "float",
        Toml::Boolean(_) => "boolean",
        Toml::Datetime(_) => "datetime",
        Toml::Array(_) => "array",
        Toml::Table(_) => "table",
    }
}
