//! Data patches (plan 45 §3.5): typed patch operations over an ordered value
//! model, an ordered [`PatchLayer`] with transactional rollback and the
//! [`AtomTrace`] chain of owners that changed a field.
//!
//! The record model is [`Value`]: a small, deterministic, `Clone` value tree
//! (`Null`, scalars, `List`, ordered `Map`). The layer applies patches whose
//! target is a registry record (`<registry>:<id>` with an optional `.field`)
//! in ascending [`Order`] `(order, rank, seq)`; higher order is applied later
//! and wins. Applying a record is transactional: if any patch of the record
//! fails, the value passed in is left untouched.

use std::fmt;

use crate::ids::{Ctx, Order, Owner};

/// Error of a patch operation or of a patch target specification.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PatchError {
    /// A field patch was applied to a value that is not a map.
    NotAMap {
        /// Operation name (`set`, `append`, ...).
        op: &'static str,
        /// Type of the value the operation was applied to.
        found: &'static str,
    },
    /// `Append`/`Prepend` was applied to a value that is not a list.
    NotAList {
        /// Operation name.
        op: &'static str,
        /// Type of the value the operation was applied to.
        found: &'static str,
    },
    /// A patch target string has no registry prefix (`registry:id[.field]`).
    InvalidTarget(String),
    /// The target registry or record id is empty.
    EmptyTarget(String),
}

impl fmt::Display for PatchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PatchError::NotAMap { op, found } => {
                write!(f, "patch '{op}' needs a map for a field target, got {found}")
            }
            PatchError::NotAList { op, found } => {
                write!(f, "patch '{op}' needs a list, got {found}")
            }
            PatchError::InvalidTarget(spec) => write!(
                f,
                "invalid patch target '{spec}': expected '<registry>:<id>[.<field>]'"
            ),
            PatchError::EmptyTarget(spec) => {
                write!(f, "patch target '{spec}' has an empty registry or id")
            }
        }
    }
}

impl std::error::Error for PatchError {}

/// Deterministic dynamic value used by data patches.
#[derive(Clone, Debug, PartialEq)]
pub enum Value {
    /// No value.
    Null,
    /// Boolean.
    Bool(bool),
    /// Signed 64-bit integer.
    Int(i64),
    /// 64-bit float.
    Float(f64),
    /// UTF-8 string.
    Str(String),
    /// Raw bytes.
    Bytes(Vec<u8>),
    /// Ordered list.
    List(Vec<Value>),
    /// Ordered map (insertion order is preserved; keys are unique).
    Map(Vec<(String, Value)>),
}

impl Value {
    /// Name of the value type for diagnostics.
    pub fn type_name(&self) -> &'static str {
        match self {
            Value::Null => "null",
            Value::Bool(_) => "bool",
            Value::Int(_) => "int",
            Value::Float(_) => "float",
            Value::Str(_) => "string",
            Value::Bytes(_) => "bytes",
            Value::List(_) => "list",
            Value::Map(_) => "map",
        }
    }

    /// Build a map from pairs; later duplicate keys overwrite earlier ones.
    pub fn map(pairs: impl IntoIterator<Item = (impl Into<String>, Value)>) -> Self {
        let mut out: Vec<(String, Value)> = Vec::new();
        for (key, value) in pairs {
            let key = key.into();
            if let Some(pos) = out.iter().position(|(k, _)| *k == key) {
                out[pos].1 = value;
            } else {
                out.push((key, value));
            }
        }
        Value::Map(out)
    }

    /// Borrow a string value.
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Value::Str(s) => Some(s),
            _ => None,
        }
    }

    /// Get an integer value.
    pub fn as_i64(&self) -> Option<i64> {
        match self {
            Value::Int(v) => Some(*v),
            _ => None,
        }
    }

    /// Get a float value.
    pub fn as_f64(&self) -> Option<f64> {
        match self {
            Value::Float(v) => Some(*v),
            _ => None,
        }
    }

    /// Get a boolean value.
    pub fn as_bool(&self) -> Option<bool> {
        match self {
            Value::Bool(v) => Some(*v),
            _ => None,
        }
    }

    /// Borrow a list value.
    pub fn as_list(&self) -> Option<&Vec<Value>> {
        match self {
            Value::List(list) => Some(list),
            _ => None,
        }
    }

    /// Borrow a map value.
    pub fn as_map(&self) -> Option<&Vec<(String, Value)>> {
        match self {
            Value::Map(map) => Some(map),
            _ => None,
        }
    }

    /// Look up a field of a map.
    pub fn get(&self, key: &str) -> Option<&Value> {
        self.as_map()?.iter().find(|(k, _)| k == key).map(|(_, v)| v)
    }

    /// Look up a field of a map mutably.
    pub fn get_mut(&mut self, key: &str) -> Option<&mut Value> {
        self.as_map_mut()?.iter_mut().find(|(k, _)| k == key).map(|(_, v)| v)
    }

    /// Mutable map access.
    pub fn as_map_mut(&mut self) -> Option<&mut Vec<(String, Value)>> {
        match self {
            Value::Map(map) => Some(map),
            _ => None,
        }
    }

    /// Insert or overwrite a map field; returns the previous value.
    pub fn insert_field(&mut self, key: &str, value: Value) -> Option<Value> {
        let map = match self {
            Value::Map(map) => map,
            _ => return None,
        };
        if let Some(pos) = map.iter().position(|(k, _)| k == key) {
            Some(std::mem::replace(&mut map[pos].1, value))
        } else {
            map.push((key.to_string(), value));
            None
        }
    }

    /// Remove a map field.
    pub fn remove_field(&mut self, key: &str) -> Option<Value> {
        let map = self.as_map_mut()?;
        let pos = map.iter().position(|(k, _)| k == key)?;
        Some(map.remove(pos).1)
    }
}

/// Result of applying one patch operation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PatchResult {
    /// The value or one of its fields was changed (a field removal is a field
    /// change, not a record removal).
    Modified,
    /// A record-level `Remove`: the caller should drop the record.
    Removed,
    /// Nothing changed (e.g. `Remove` of a missing field).
    Unchanged,
}

/// Data patch operation (plan 45 §3.5).
#[derive(Clone, Debug, PartialEq)]
pub enum PatchOp {
    /// Replace the value (or field) as a whole.
    Set(Value),
    /// Recursively merge maps; other values are replaced.
    Merge(Value),
    /// Append an element to a list.
    Append(Value),
    /// Prepend an element to a list.
    Prepend(Value),
    /// Remove a record (no field) or a map field.
    Remove,
    /// Alias of `Set` for non-table values.
    Replace(Value),
}

impl PatchOp {
    /// Operation name used in diagnostics and traces.
    pub fn op_name(&self) -> &'static str {
        match self {
            PatchOp::Set(_) => "set",
            PatchOp::Merge(_) => "merge",
            PatchOp::Append(_) => "append",
            PatchOp::Prepend(_) => "prepend",
            PatchOp::Remove => "remove",
            PatchOp::Replace(_) => "replace",
        }
    }
}

/// Anything that can receive a patch operation (e.g. [`Value`] or a registry
/// record wrapper that knows how to map its fields).
pub trait Patchable {
    /// Apply `op` to the whole value or to one top-level field.
    fn apply_patch(&mut self, field: Option<&str>, op: &PatchOp) -> Result<PatchResult, PatchError>;
}

impl Patchable for Value {
    fn apply_patch(&mut self, field: Option<&str>, op: &PatchOp) -> Result<PatchResult, PatchError> {
        apply_op(self, field, op)
    }
}

/// Recursively merge `src` into `dst`: maps are merged key by key, every other
/// value is replaced.
pub fn merge_value(dst: &mut Value, src: &Value) {
    if let (Value::Map(d), Value::Map(s)) = (&mut *dst, src) {
        for (key, value) in s {
            if let Some(pos) = d.iter().position(|(k, _)| k == key) {
                merge_value(&mut d[pos].1, value);
            } else {
                d.push((key.clone(), value.clone()));
            }
        }
    } else {
        *dst = src.clone();
    }
}

/// Apply `op` to `current`, either at the root (`field == None`) or to a
/// top-level map field.
pub fn apply_op(
    current: &mut Value,
    field: Option<&str>,
    op: &PatchOp,
) -> Result<PatchResult, PatchError> {
    match field {
        Some(field) => apply_field(current, field, op),
        None => apply_root(current, op),
    }
}

fn apply_root(current: &mut Value, op: &PatchOp) -> Result<PatchResult, PatchError> {
    match op {
        PatchOp::Set(v) | PatchOp::Replace(v) => {
            *current = v.clone();
            Ok(PatchResult::Modified)
        }
        PatchOp::Merge(v) => {
            merge_value(current, v);
            Ok(PatchResult::Modified)
        }
        PatchOp::Append(v) => match current {
            Value::List(list) => {
                list.push(v.clone());
                Ok(PatchResult::Modified)
            }
            other => Err(PatchError::NotAList {
                op: "append",
                found: other.type_name(),
            }),
        },
        PatchOp::Prepend(v) => match current {
            Value::List(list) => {
                list.insert(0, v.clone());
                Ok(PatchResult::Modified)
            }
            other => Err(PatchError::NotAList {
                op: "prepend",
                found: other.type_name(),
            }),
        },
        PatchOp::Remove => {
            *current = Value::Null;
            Ok(PatchResult::Removed)
        }
    }
}

fn apply_field(current: &mut Value, field: &str, op: &PatchOp) -> Result<PatchResult, PatchError> {
    let map = match current {
        Value::Map(map) => map,
        other => {
            return Err(PatchError::NotAMap {
                op: op.op_name(),
                found: other.type_name(),
            })
        }
    };
    let pos = map.iter().position(|(k, _)| k == field);
    match pos {
        Some(idx) => {
            if matches!(op, PatchOp::Remove) {
                map.remove(idx);
                // Removing a map field changes the field: the record itself
                // is still present and must not be reported as removed.
                return Ok(PatchResult::Modified);
            }
            let slot = &mut map[idx].1;
            match op {
                PatchOp::Set(v) | PatchOp::Replace(v) => {
                    *slot = v.clone();
                    Ok(PatchResult::Modified)
                }
                PatchOp::Merge(v) => {
                    merge_value(slot, v);
                    Ok(PatchResult::Modified)
                }
                PatchOp::Append(v) => match slot {
                    Value::List(list) => {
                        list.push(v.clone());
                        Ok(PatchResult::Modified)
                    }
                    other => Err(PatchError::NotAList {
                        op: "append",
                        found: other.type_name(),
                    }),
                },
                PatchOp::Prepend(v) => match slot {
                    Value::List(list) => {
                        list.insert(0, v.clone());
                        Ok(PatchResult::Modified)
                    }
                    other => Err(PatchError::NotAList {
                        op: "prepend",
                        found: other.type_name(),
                    }),
                },
                PatchOp::Remove => unreachable!("remove handled above"),
            }
        }
        None => {
            if matches!(op, PatchOp::Remove) {
                return Ok(PatchResult::Unchanged);
            }
            let value = match op {
                PatchOp::Set(v) | PatchOp::Replace(v) | PatchOp::Merge(v) => v.clone(),
                PatchOp::Append(v) | PatchOp::Prepend(v) => Value::List(vec![v.clone()]),
                PatchOp::Remove => unreachable!("remove handled above"),
            };
            map.push((field.to_string(), value));
            Ok(PatchResult::Modified)
        }
    }
}

/// Target of a patch: a registry record and an optional top-level field.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct PatchTarget {
    /// Registry name (e.g. `items`).
    pub registry: String,
    /// Record id (e.g. `wpn_ak74`).
    pub id: String,
    /// Optional field inside the record.
    pub field: Option<String>,
}

impl PatchTarget {
    /// Target a whole record.
    pub fn new(registry: &str, id: &str) -> Self {
        Self {
            registry: registry.to_string(),
            id: id.to_string(),
            field: None,
        }
    }

    /// Target a field of a record.
    pub fn field(registry: &str, id: &str, field: &str) -> Self {
        Self {
            registry: registry.to_string(),
            id: id.to_string(),
            field: Some(field.to_string()),
        }
    }

    /// Parse `<registry>:<id>[.<field>]`.
    pub fn parse(spec: &str) -> Result<Self, PatchError> {
        let (registry, rest) = spec
            .split_once(':')
            .ok_or_else(|| PatchError::InvalidTarget(spec.to_string()))?;
        if registry.is_empty() || rest.is_empty() {
            return Err(PatchError::EmptyTarget(spec.to_string()));
        }
        let (id, field) = match rest.split_once('.') {
            Some((id, field)) => {
                if id.is_empty() || field.is_empty() {
                    return Err(PatchError::EmptyTarget(spec.to_string()));
                }
                (id, Some(field.to_string()))
            }
            None => (rest, None),
        };
        Ok(Self {
            registry: registry.to_string(),
            id: id.to_string(),
            field,
        })
    }
}

impl fmt::Display for PatchTarget {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.field {
            Some(field) => write!(f, "{}:{}.{}", self.registry, self.id, field),
            None => write!(f, "{}:{}", self.registry, self.id),
        }
    }
}

/// One data patch (plan 45 §3.5).
#[derive(Clone, Debug, PartialEq)]
pub struct Patch {
    /// Record (and optional field) to patch.
    pub target: PatchTarget,
    /// Operation to apply.
    pub op: PatchOp,
    /// Owner of the patch (from the active scope).
    pub owner: Owner,
    /// Application order: `(order, rank, seq)` ascending, higher wins.
    pub order: Order,
    /// Optional condition name (e.g. an addon id or a cvar name); evaluated by
    /// the caller through the `is_active` predicate of `apply_record`.
    pub condition: Option<String>,
}

impl Patch {
    /// Unconditional patch with order `(0, 0, 0)`; the layer assigns a
    /// sequence number on insertion if `order.seq == 0`.
    pub fn new(target: PatchTarget, op: PatchOp, owner: Owner) -> Self {
        Self {
            target,
            op,
            owner,
            order: Order::ZERO,
            condition: None,
        }
    }

    /// Set an explicit order.
    pub fn with_order(mut self, order: Order) -> Self {
        self.order = order;
        self
    }

    /// Set a condition name.
    pub fn with_condition(mut self, condition: impl Into<String>) -> Self {
        self.condition = Some(condition.into());
        self
    }
}

/// Chain of owners that changed one atom (`registry`, record `id`, `field`),
/// used for conflict diagnostics and `atom:`/`field:` conflict rules.
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct AtomTrace {
    /// Registry name.
    pub registry: String,
    /// Record id.
    pub id: String,
    /// Patched field; `None` when the whole record was changed or when
    /// different fields were patched by the same layer application.
    pub field: Option<String>,
    /// Owners in application order (the first one patched first).
    pub owners: Vec<Owner>,
}

/// Result of applying a layer (or a stack of layers) to one record.
#[derive(Clone, Debug, PartialEq, Default)]
pub struct PatchReport {
    /// Number of patches applied.
    pub applied: usize,
    /// Number of patches skipped because their condition evaluated to false.
    pub skipped: usize,
    /// True when a record-level `Remove` was the last root-level change of
    /// the record (a field removal does not set this flag).
    pub removed: bool,
    /// Owners and target of the applied patches.
    pub trace: AtomTrace,
}

impl PatchReport {
    /// True when at least two different owners patched the same record
    /// (conflict diagnostics per plan 45 §3.5: last wins, but recorded).
    pub fn has_conflict(&self) -> bool {
        let owners = &self.trace.owners;
        owners
            .iter()
            .enumerate()
            .any(|(i, a)| owners.iter().skip(i + 1).any(|b| a != b))
    }
}

/// Ordered collection of data patches (`patches/*.patch.toml` or runtime
/// `registry_patch` calls, plan 45 §3.5).
#[derive(Clone, Debug, Default)]
pub struct PatchLayer {
    patches: Vec<Patch>,
    next_seq: u64,
}

impl PatchLayer {
    /// Empty layer.
    pub fn new() -> Self {
        Self::default()
    }

    /// Add a patch. If `patch.order.seq == 0`, the layer assigns a sequence
    /// number preserving insertion order among auto-numbered patches.
    pub fn push(&mut self, mut patch: Patch) {
        self.next_seq += 1;
        if patch.order.seq == 0 {
            patch.order.seq = self.next_seq;
        }
        self.patches.push(patch);
    }

    /// Add a patch for the owner/rank of `ctx` with default order 0.
    pub fn push_with_ctx(
        &mut self,
        target: PatchTarget,
        op: PatchOp,
        ctx: &mut Ctx,
    ) {
        let owner = ctx.owner().clone();
        let order = ctx.order(0);
        self.push(Patch::new(target, op, owner).with_order(order));
    }

    /// Number of patches in the layer.
    pub fn len(&self) -> usize {
        self.patches.len()
    }

    /// True when the layer has no patches.
    pub fn is_empty(&self) -> bool {
        self.patches.is_empty()
    }

    /// Patches in insertion order.
    pub fn patches(&self) -> &[Patch] {
        &self.patches
    }

    /// Patches sorted by ascending `(order, rank, seq)`; ties keep insertion
    /// order (stable sort).
    pub fn sorted(&self) -> Vec<&Patch> {
        let mut refs: Vec<&Patch> = self.patches.iter().collect();
        refs.sort_by(|a, b| a.order.cmp(&b.order));
        refs
    }

    /// Apply all patches that target `registry:id` to `value`, in ascending
    /// order. Conditions are resolved through `is_active` (a patch with an
    /// inactive condition is skipped and counted in `skipped`).
    ///
    /// Transactional: if any patch fails, `value` is not modified and the
    /// error is returned (rollback).
    pub fn apply_record(
        &self,
        registry: &str,
        id: &str,
        value: &mut Value,
        is_active: &dyn Fn(&str) -> bool,
    ) -> Result<PatchReport, PatchError> {
        let mut working = value.clone();
        let mut report = PatchReport {
            applied: 0,
            skipped: 0,
            removed: false,
            trace: AtomTrace {
                registry: registry.to_string(),
                id: id.to_string(),
                field: None,
                owners: Vec::new(),
            },
        };
        let mut common_field: Option<Option<String>> = None;
        for patch in self.sorted() {
            if patch.target.registry != registry || patch.target.id != id {
                continue;
            }
            if let Some(condition) = &patch.condition {
                if !is_active(condition) {
                    report.skipped += 1;
                    continue;
                }
            }
            let result = apply_op(&mut working, patch.target.field.as_deref(), &patch.op)?;
            report.applied += 1;
            if patch.target.field.is_none() {
                // Only a root-level operation changes whether the record
                // exists: `Remove` drops it, any other root op recreates it.
                report.removed = result == PatchResult::Removed;
            }
            report.trace.owners.push(patch.owner.clone());
            match &common_field {
                None => common_field = Some(patch.target.field.clone()),
                Some(field) if *field != patch.target.field => common_field = Some(None),
                Some(_) => {}
            }
        }
        if report.applied > 0 {
            report.trace.field = common_field.flatten();
            *value = working;
        }
        Ok(report)
    }

    /// [`PatchLayer::apply_record`] with all conditions treated as active.
    pub fn apply_record_unconditional(
        &self,
        registry: &str,
        id: &str,
        value: &mut Value,
    ) -> Result<PatchReport, PatchError> {
        self.apply_record(registry, id, value, &|_| true)
    }
}

/// Apply several layers (in slice order, as a stack) to one record.
///
/// Transactional across the whole stack: if any layer fails, `value` is left
/// untouched. The returned trace lists patch owners in application order.
pub fn apply_layers(
    layers: &[&PatchLayer],
    registry: &str,
    id: &str,
    value: &mut Value,
    is_active: &dyn Fn(&str) -> bool,
) -> Result<PatchReport, PatchError> {
    let mut working = value.clone();
    let mut total = PatchReport {
        applied: 0,
        skipped: 0,
        removed: false,
        trace: AtomTrace {
            registry: registry.to_string(),
            id: id.to_string(),
            field: None,
            owners: Vec::new(),
        },
    };
    for layer in layers {
        let report = layer.apply_record(registry, id, &mut working, is_active)?;
        total.applied += report.applied;
        total.skipped += report.skipped;
        if report.applied > 0 {
            // The last layer that actually touched the record decides whether
            // the record survives; a layer without matching patches keeps it.
            total.removed = report.removed;
        }
        total.trace.field = match (&total.trace.field, &report.trace.field) {
            (None, f) if total.trace.owners.is_empty() => f.clone(),
            (a, b) if a == b => a.clone(),
            _ => None,
        };
        total.trace.owners.extend(report.trace.owners);
    }
    *value = working;
    Ok(total)
}
