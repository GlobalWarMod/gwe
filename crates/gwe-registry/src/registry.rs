//! Typed named registry with owners, deterministic order and conflict rules
//! (plan 45 §4.1).
//!
//! `Registry<K, T>` stores named records (`K: RegistryKey`). Iteration is
//! always sorted by ascending [`Order`] `(order, rank, seq)` with the key
//! string as a final deterministic tie-break, so the same set of registrations
//! always iterates in the same order regardless of insertion order (for equal
//! orders). Higher order is applied later and wins overrides.
//!
//! Conflict policy on a duplicate key from a *different* owner:
//!
//! | policy | behaviour |
//! |---|---|
//! | `Deny` | [`RegistryError::Duplicate`] |
//! | `Override` (default) | the newer registration replaces the entry, conflict recorded |
//! | `WarnAndReplace` | same as `Override` (kept for a compatible adapter) |
//! | `WarnAndKeepFirst` | the existing entry stays, conflict recorded |
//!
//! Re-registering the same key by the same owner always replaces the value.
//! The registry never panics on duplicate keys.

use std::collections::HashMap;

use crate::error::RegistryError;
use crate::ids::{Ctx, Order, Owner, RegistryKey};
use crate::patch::{AtomTrace, PatchError, PatchOp, PatchResult, Patchable};

/// Behaviour on a duplicate key owned by a different owner.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConflictPolicy {
    /// Reject the new registration with [`RegistryError::Duplicate`].
    Deny,
    /// Replace the entry and record the conflict (default, plan 45 §4.1).
    Override,
    /// Keep the first entry and record the conflict.
    WarnAndKeepFirst,
    /// Replace the entry and record the conflict (alias of `Override`).
    WarnAndReplace,
}

impl Default for ConflictPolicy {
    fn default() -> Self {
        ConflictPolicy::Override
    }
}

/// How a recorded conflict was resolved.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConflictResolution {
    /// The existing entry stayed.
    KeptExisting,
    /// The incoming registration replaced the existing entry.
    ReplacedExisting,
    /// A foreign owner patched an entry already patched by another owner.
    PatchApplied,
}

/// One recorded conflict (diagnostics for `addons_report.json` / `conflicts[]`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConflictRecord {
    /// Registry name.
    pub registry: String,
    /// Key of the conflicting entries.
    pub key: String,
    /// Existing owner.
    pub existing: Owner,
    /// Incoming owner.
    pub incoming: Owner,
    /// Resolution.
    pub resolution: ConflictResolution,
}

/// Result of a registration attempt.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RegisterOutcome {
    /// A new entry was inserted.
    Inserted,
    /// The same owner re-registered the key; the value was replaced.
    ReplacedSameOwner,
    /// A different owner's entry was replaced (conflict recorded).
    ReplacedConflict,
    /// A different owner's entry was kept (conflict recorded).
    KeptExisting,
}

impl RegisterOutcome {
    /// True when the new value became the active one.
    pub fn is_applied(&self) -> bool {
        matches!(
            self,
            RegisterOutcome::Inserted
                | RegisterOutcome::ReplacedSameOwner
                | RegisterOutcome::ReplacedConflict
        )
    }

    /// True when an entry from a different owner competed.
    pub fn is_conflict(&self) -> bool {
        matches!(
            self,
            RegisterOutcome::ReplacedConflict | RegisterOutcome::KeptExisting
        )
    }
}

/// Entry state (`Active` entries are visible; a host may keep disabled entries
/// for diagnostics).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EntryState {
    /// Normal, visible entry.
    Active,
    /// Kept in the table but excluded by consumers that check the state.
    Disabled,
}

/// One registered record.
#[derive(Clone, Debug, PartialEq)]
pub struct Entry<K: RegistryKey, T> {
    /// Key of the record.
    pub id: K,
    /// Value of the record.
    pub value: T,
    /// Owner of the record.
    pub owner: Owner,
    /// Order of the record.
    pub order: Order,
    /// Entry state.
    pub state: EntryState,
}

/// Result of [`Registry::patch`].
#[derive(Clone, Debug, PartialEq)]
pub struct PatchOutcome {
    /// Atom trace after the patch (owners in application order).
    pub trace: AtomTrace,
    /// True when a different owner had already patched this record.
    pub conflict: bool,
    /// What the patch did to the record: changed it, removed it or left it
    /// unchanged.
    pub result: PatchResult,
}

/// Typed named registry (plan 45 §4.1).
#[derive(Clone, Debug)]
pub struct Registry<K: RegistryKey, T> {
    name: String,
    policy: ConflictPolicy,
    entries: Vec<Entry<K, T>>,
    index: HashMap<K, usize>,
    conflicts: Vec<ConflictRecord>,
    traces: Vec<AtomTrace>,
    version: u64,
}

impl<K: RegistryKey, T> Default for Registry<K, T> {
    fn default() -> Self {
        Self::new("")
    }
}

impl<K: RegistryKey, T> Registry<K, T> {
    /// Create an empty registry with the default `Override` policy.
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            policy: ConflictPolicy::default(),
            entries: Vec::new(),
            index: HashMap::new(),
            conflicts: Vec::new(),
            traces: Vec::new(),
            version: 0,
        }
    }

    /// Create an empty registry with an explicit conflict policy.
    pub fn with_policy(name: impl Into<String>, policy: ConflictPolicy) -> Self {
        let mut registry = Self::new(name);
        registry.policy = policy;
        registry
    }

    /// Registry name (used in errors, reports and traces).
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Current conflict policy.
    pub fn policy(&self) -> ConflictPolicy {
        self.policy
    }

    /// Change the conflict policy.
    pub fn set_policy(&mut self, policy: ConflictPolicy) {
        self.policy = policy;
    }

    /// Monotonic version; bumped on every change. Consumers use it as a cache
    /// key (plan 45 §3.7).
    pub fn version(&self) -> u64 {
        self.version
    }

    /// Number of entries.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// True when the registry has no entries (fast path for P8).
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// True when `id` is registered.
    pub fn contains(&self, id: &K) -> bool {
        self.index.contains_key(id)
    }

    /// Value of the entry, if present.
    pub fn get(&self, id: &K) -> Option<&T> {
        self.index.get(id).map(|&idx| &self.entries[idx].value)
    }

    /// Whole entry, if present.
    pub fn get_entry(&self, id: &K) -> Option<&Entry<K, T>> {
        self.index.get(id).map(|&idx| &self.entries[idx])
    }

    /// Mutable access to the value without touching the version (for host
    /// subsystems that own the record and update it in place).
    pub fn get_mut(&mut self, id: &K) -> Option<&mut T> {
        let idx = *self.index.get(id)?;
        Some(&mut self.entries[idx].value)
    }

    /// Register `value` under `id` with `order = 0` in the context scope.
    pub fn register(
        &mut self,
        id: K,
        value: T,
        ctx: &mut Ctx,
    ) -> Result<RegisterOutcome, RegistryError> {
        self.register_ordered(id, value, 0, ctx)
    }

    /// Register `value` under `id` with an explicit `order`. The effective
    /// order is `(order, ctx.rank(), next_seq)`.
    pub fn register_ordered(
        &mut self,
        id: K,
        value: T,
        order: i32,
        ctx: &mut Ctx,
    ) -> Result<RegisterOutcome, RegistryError> {
        let entry_order = ctx.order(order);
        let incoming = ctx.owner().clone();
        if let Some(&idx) = self.index.get(&id) {
            let existing_owner = self.entries[idx].owner.clone();
            if existing_owner == incoming {
                let entry = &mut self.entries[idx];
                entry.value = value;
                entry.order = entry_order;
                entry.state = EntryState::Active;
                self.version += 1;
                return Ok(RegisterOutcome::ReplacedSameOwner);
            }
            let resolution = match self.policy {
                ConflictPolicy::Deny => {
                    return Err(RegistryError::Duplicate {
                        registry: self.name.clone(),
                        key: id.key_str().to_string(),
                        existing: existing_owner,
                        incoming,
                    })
                }
                ConflictPolicy::Override | ConflictPolicy::WarnAndReplace => {
                    ConflictResolution::ReplacedExisting
                }
                ConflictPolicy::WarnAndKeepFirst => ConflictResolution::KeptExisting,
            };
            self.conflicts.push(ConflictRecord {
                registry: self.name.clone(),
                key: id.key_str().to_string(),
                existing: existing_owner,
                incoming: incoming.clone(),
                resolution,
            });
            if resolution == ConflictResolution::ReplacedExisting {
                let entry = &mut self.entries[idx];
                entry.value = value;
                entry.owner = incoming;
                entry.order = entry_order;
                entry.state = EntryState::Active;
                self.version += 1;
                Ok(RegisterOutcome::ReplacedConflict)
            } else {
                Ok(RegisterOutcome::KeptExisting)
            }
        } else {
            let idx = self.entries.len();
            self.entries.push(Entry {
                id: id.clone(),
                value,
                owner: incoming,
                order: entry_order,
                state: EntryState::Active,
            });
            self.index.insert(id, idx);
            self.version += 1;
            Ok(RegisterOutcome::Inserted)
        }
    }

    /// Remove an entry. An addon/unknown owner may only remove its own entry;
    /// `Base`/`Builtin` owners may remove any entry.
    pub fn remove(&mut self, id: &K, ctx: &Ctx) -> Result<Option<Entry<K, T>>, RegistryError> {
        let Some(&idx) = self.index.get(id) else {
            return Ok(None);
        };
        let owner = self.entries[idx].owner.clone();
        if !ctx.owner().is_privileged() && owner != *ctx.owner() {
            return Err(RegistryError::NotOwner {
                registry: self.name.clone(),
                key: id.key_str().to_string(),
                owner,
                actor: ctx.owner().clone(),
            });
        }
        let entry = self.entries.remove(idx);
        self.rebuild_index();
        self.version += 1;
        Ok(Some(entry))
    }

    /// Remove every entry owned by `owner` (addon scope cleanup). Returns the
    /// number of removed entries.
    pub fn remove_owner(&mut self, owner: &Owner) -> usize {
        let before = self.entries.len();
        self.entries.retain(|entry| &entry.owner != owner);
        let removed = before - self.entries.len();
        if removed > 0 {
            self.rebuild_index();
            self.version += 1;
        }
        removed
    }

    fn rebuild_index(&mut self) {
        self.index.clear();
        for (idx, entry) in self.entries.iter().enumerate() {
            self.index.insert(entry.id.clone(), idx);
        }
    }

    /// Iterate entries in ascending order `(order, rank, seq)`, tie-broken by
    /// key string.
    pub fn iter(&self) -> impl Iterator<Item = (&K, &Entry<K, T>)> + '_ {
        let mut refs: Vec<(&K, &Entry<K, T>)> = self
            .entries
            .iter()
            .map(|entry| (&entry.id, entry))
            .collect();
        refs.sort_by(|a, b| {
            a.1.order
                .cmp(&b.1.order)
                .then_with(|| a.0.key_str().cmp(b.0.key_str()))
        });
        refs.into_iter()
    }

    /// Entries in iteration order.
    pub fn entries_sorted(&self) -> Vec<&Entry<K, T>> {
        self.iter().map(|(_, entry)| entry).collect()
    }

    /// Deterministic snapshot for saves/network/diagnostics.
    pub fn snapshot_sorted(&self) -> Vec<(K, Entry<K, T>)>
    where
        T: Clone,
    {
        self.iter().map(|(k, e)| (k.clone(), e.clone())).collect()
    }

    /// Recorded conflicts (registration and patch conflicts).
    pub fn conflicts(&self) -> &[ConflictRecord] {
        &self.conflicts
    }

    /// Atom traces recorded by [`Registry::patch`].
    pub fn traces(&self) -> &[AtomTrace] {
        &self.traces
    }
}

impl<K: RegistryKey, T: Patchable + Clone> Registry<K, T> {
    /// Apply a data patch to an existing record under `ctx.owner()`. The value
    /// is cloned first, so a failed patch leaves the record untouched.
    ///
    /// A root-level `Remove` that the patchable accepts removes the record from
    /// the registry (only its owner or a privileged owner may do that); if the
    /// patchable forbids the removal it returns an error and nothing is changed
    /// (no trace, no conflict, no version bump). A patch that leaves the value
    /// unchanged is reported as [`PatchResult::Unchanged`] without touching the
    /// version or the trace.
    pub fn patch(
        &mut self,
        id: &K,
        op: PatchOp,
        ctx: &mut Ctx,
    ) -> Result<PatchOutcome, RegistryError> {
        let Some(&idx) = self.index.get(id) else {
            return Err(RegistryError::NotFound {
                registry: self.name.clone(),
                key: id.key_str().to_string(),
            });
        };
        let key = id.key_str().to_string();
        let mut candidate = self.entries[idx].value.clone();
        let result =
            candidate
                .apply_patch(None, &op)
                .map_err(|source: PatchError| RegistryError::Patch {
                    registry: self.name.clone(),
                    key: key.clone(),
                    source,
                })?;
        if result == PatchResult::Removed {
            // Ownership is checked before any trace/conflict is recorded so a
            // rejected removal leaves the registry untouched.
            let owner = self.entries[idx].owner.clone();
            if !ctx.owner().is_privileged() && owner != *ctx.owner() {
                return Err(RegistryError::NotOwner {
                    registry: self.name.clone(),
                    key,
                    owner,
                    actor: ctx.owner().clone(),
                });
            }
        }
        if result == PatchResult::Unchanged {
            let trace = self
                .traces
                .iter()
                .find(|trace| {
                    trace.registry == self.name && trace.id == key && trace.field.is_none()
                })
                .cloned()
                .unwrap_or_else(|| AtomTrace {
                    registry: self.name.clone(),
                    id: key,
                    field: None,
                    owners: Vec::new(),
                });
            return Ok(PatchOutcome {
                trace,
                conflict: false,
                result,
            });
        }
        let incoming = ctx.owner().clone();
        let trace_pos = self.traces.iter().position(|trace| {
            trace.registry == self.name && trace.id == key && trace.field.is_none()
        });
        let mut other_owner: Option<Owner> = None;
        match trace_pos {
            Some(pos) => {
                let trace = &mut self.traces[pos];
                other_owner = trace.owners.iter().rev().find(|o| *o != &incoming).cloned();
                trace.owners.push(incoming.clone());
            }
            None => {
                self.traces.push(AtomTrace {
                    registry: self.name.clone(),
                    id: key.clone(),
                    field: None,
                    owners: vec![incoming.clone()],
                });
            }
        }
        let conflict = other_owner.is_some();
        if let Some(existing) = other_owner {
            self.conflicts.push(ConflictRecord {
                registry: self.name.clone(),
                key: key.clone(),
                existing,
                incoming,
                resolution: ConflictResolution::PatchApplied,
            });
        }
        if result == PatchResult::Removed {
            self.entries.remove(idx);
            self.rebuild_index();
        } else {
            self.entries[idx].value = candidate;
        }
        self.version += 1;
        let trace = self
            .traces
            .iter()
            .find(|trace| {
                trace.registry == self.name && trace.id == key && trace.field.is_none()
            })
            .cloned()
            .unwrap_or_default();
        Ok(PatchOutcome {
            trace,
            conflict,
            result,
        })
    }
}
