//! Ordered contribution list without keys (plan 45 §4.1 `ListRegistry<T>`):
//! PPA tabs, menu buttons, HUD widgets, render passes, inspector panels.
//!
//! Unlike [`crate::Registry`] duplicate values are allowed; iteration is
//! sorted by ascending [`Order`] `(order, rank, seq)` and then by the
//! registration id (stable and deterministic). An entry can be removed by its
//! id (the handle returned from [`ListRegistry::push`]) or all at once by
//! owner (addon scope cleanup).

use crate::error::RegistryError;
use crate::ids::{Ctx, Order, Owner};

/// Handle of a list entry, returned by [`ListRegistry::push`].
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, PartialOrd, Ord)]
pub struct ListId(pub u64);

/// One ordered contribution.
#[derive(Clone, Debug, PartialEq)]
pub struct ListEntry<T> {
    /// Handle of the entry.
    pub id: ListId,
    /// Contributed value.
    pub value: T,
    /// Owner of the contribution.
    pub owner: Owner,
    /// Order of the contribution.
    pub order: Order,
}

/// Ordered list of contributions (`ListRegistry<T>`, plan 45 §4.1).
#[derive(Clone, Debug)]
pub struct ListRegistry<T> {
    name: String,
    entries: Vec<ListEntry<T>>,
    next_id: u64,
    version: u64,
}

impl<T> Default for ListRegistry<T> {
    fn default() -> Self {
        Self::new("")
    }
}

impl<T> ListRegistry<T> {
    /// Create an empty list registry.
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            entries: Vec::new(),
            next_id: 0,
            version: 0,
        }
    }

    /// Registry name.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Number of contributions.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// True when there are no contributions.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Monotonic version, bumped on every change.
    pub fn version(&self) -> u64 {
        self.version
    }

    /// Append a contribution with an explicit `order`; the effective order is
    /// `(order, ctx.rank(), next_seq)`.
    pub fn push(&mut self, value: T, order: i32, ctx: &mut Ctx) -> ListId {
        self.next_id += 1;
        let id = ListId(self.next_id);
        let entry_order = ctx.order(order);
        let owner = ctx.owner().clone();
        self.entries.push(ListEntry {
            id,
            value,
            owner,
            order: entry_order,
        });
        self.version += 1;
        id
    }

    /// Append a contribution with `order = 0`.
    pub fn push_default(&mut self, value: T, ctx: &mut Ctx) -> ListId {
        self.push(value, 0, ctx)
    }

    /// Look up a contribution by handle.
    pub fn get(&self, id: ListId) -> Option<&T> {
        self.entries.iter().find(|e| e.id == id).map(|e| &e.value)
    }

    /// Look up the whole entry by handle.
    pub fn get_entry(&self, id: ListId) -> Option<&ListEntry<T>> {
        self.entries.iter().find(|e| e.id == id)
    }

    /// Remove a contribution. Owners may remove their own contributions;
    /// `Base`/`Builtin` owners may remove any.
    pub fn remove(&mut self, id: ListId, ctx: &Ctx) -> Result<Option<ListEntry<T>>, RegistryError> {
        let Some(pos) = self.entries.iter().position(|e| e.id == id) else {
            return Ok(None);
        };
        let owner = self.entries[pos].owner.clone();
        if !ctx.owner().is_privileged() && owner != *ctx.owner() {
            return Err(RegistryError::NotOwner {
                registry: self.name.clone(),
                key: format!("list#{}", id.0),
                owner,
                actor: ctx.owner().clone(),
            });
        }
        let entry = self.entries.remove(pos);
        self.version += 1;
        Ok(Some(entry))
    }

    /// Remove every contribution owned by `owner` (scope cleanup).
    pub fn remove_owner(&mut self, owner: &Owner) -> usize {
        let before = self.entries.len();
        self.entries.retain(|entry| &entry.owner != owner);
        let removed = before - self.entries.len();
        if removed > 0 {
            self.version += 1;
        }
        removed
    }

    /// Contributions in ascending `(order, rank, seq)` order; ties keep the
    /// registration id order (list ids are monotonically increasing).
    pub fn iter(&self) -> impl Iterator<Item = &ListEntry<T>> + '_ {
        let mut refs: Vec<&ListEntry<T>> = self.entries.iter().collect();
        refs.sort_by(|a, b| a.order.cmp(&b.order).then_with(|| a.id.cmp(&b.id)));
        refs.into_iter()
    }

    /// Values in iteration order.
    pub fn values(&self) -> impl Iterator<Item = &T> + '_ {
        self.iter().map(|entry| &entry.value)
    }

    /// Deterministic snapshot for saves/network/diagnostics.
    pub fn snapshot_sorted(&self) -> Vec<ListEntry<T>>
    where
        T: Clone,
    {
        self.iter().cloned().collect()
    }
}
