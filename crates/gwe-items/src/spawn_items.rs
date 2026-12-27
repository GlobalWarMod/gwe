//! `level.spawn` -> [`WorldItem`] list (see [`items_from_spawn`]).
//!
//! Review 95 N1: a spawn record only becomes a free world item after its
//! place in the world has been validated. Records owned by a parent object
//! (inventory contents), with a dangling/self/cyclic parent reference or a
//! duplicate spawn id are rejected into [`SpawnItems::issues`] instead of
//! being emitted as a second free item.

use std::collections::{HashMap, HashSet};

use gwe_alife::spawn::SpawnObject;

use crate::ItemRegistry;

/// Parent id value meaning "no parent" (`CSE_Abstract::m_tParentID` sentinel).
/// All records carrying it are unrelated roots, never linked to each other.
pub const NO_PARENT: u16 = u16::MAX;

/// One item instance placed in the world by `level.spawn`.
#[derive(Clone, Debug, PartialEq)]
pub struct WorldItem {
    /// `spawn_id` of the spawn object (`level.spawn` unique id).
    pub spawn_id: u32,
    /// Item section (lower-case).
    pub section: String,
    /// Stack count (1 for one spawn object).
    pub count: u32,
    /// World position of the spawn object.
    pub position: [f32; 3],
    /// First rendered visual id of the object (`None` when it has no rendered
    /// static geometry, e.g. `--no-statics` or a missing model).
    pub visual_index: Option<u32>,
    /// Whether the item has already been picked up.
    pub taken: bool,
}

/// Why a spawn record did not become a free world item.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SpawnItemIssueKind {
    /// The record has a parent object: it is inventory content of its owner
    /// and must not be handed out as a free world item.
    OwnedByParent,
    /// The record names itself as its parent.
    SelfParent,
    /// The parent id does not exist among the spawn records.
    UnknownParent,
    /// The parent chain loops back to the record.
    ParentCycle,
    /// Another free item record already claimed this spawn id (replication
    /// key collision): the first record is kept, the duplicate rejected.
    DuplicateSpawnId,
}

/// One rejected spawn record with the reason (diagnostics; never silent).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SpawnItemIssue {
    /// Spawn id of the rejected record.
    pub spawn_id: u32,
    /// Object id of the rejected record (`0xFFFF` = none).
    pub object_id: u16,
    /// Item section (lower-case).
    pub section: String,
    /// Rejection reason.
    pub kind: SpawnItemIssueKind,
}

/// Validated result of [`items_from_spawn_checked`]: free world items plus
/// the rejected records and the count of records that belong to an owner.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SpawnItems {
    /// Free world items (spawn order preserved, unique spawn ids).
    pub items: Vec<WorldItem>,
    /// Owned inventory contents that exist as spawn records but are not free
    /// world items.
    pub owned: Vec<WorldItem>,
    /// Rejected records with their reasons.
    pub issues: Vec<SpawnItemIssue>,
}

/// Collects spawn objects whose section resolves to a registered item
/// definition into [`WorldItem`]s, validating each record's place in the
/// world before emitting it (spawn order preserved).
///
/// Only records with no parent ([`NO_PARENT`]) and a unique spawn id become
/// free world items; parented records are returned in [`SpawnItems::owned`],
/// invalid parent links and duplicate spawn ids in [`SpawnItems::issues`].
///
/// `visual_index` is left `None`: the application maps `spawn_id` to the
/// rendered static visual records (`LevelAssets::static_visuals`) itself.
/// Spawn objects that are not items (NPCs, zones, smart terrains, containers,
/// ...) are skipped.
pub fn items_from_spawn_checked(objects: &[SpawnObject], registry: &ItemRegistry) -> SpawnItems {
    let mut out = SpawnItems::default();
    // Object ids of the spawn set: `NO_PARENT` is the "no object" sentinel and
    // must not link unrelated records together.
    let mut by_id: HashMap<u16, usize> = HashMap::new();
    for (index, obj) in objects.iter().enumerate() {
        if obj.id != NO_PARENT {
            by_id.entry(obj.id).or_insert(index);
        }
    }
    let parent_of = |index: usize| -> Option<usize> {
        let parent = objects[index].parent;
        if parent == NO_PARENT {
            return None;
        }
        by_id.get(&parent).copied()
    };
    // Follow the parent chain of `index`: `Some(true)` when it loops.
    let has_cycle = |index: usize| -> bool {
        let mut cursor = index;
        let mut steps = 0usize;
        while let Some(parent_index) = parent_of(cursor) {
            steps += 1;
            if parent_index == index || steps > objects.len() {
                return true;
            }
            cursor = parent_index;
        }
        false
    };

    let mut seen_spawn_ids: HashSet<u32> = HashSet::with_capacity(objects.len());
    for (index, obj) in objects.iter().enumerate() {
        let section = obj.section.trim().to_ascii_lowercase();
        if section.is_empty() || registry.get(&section).is_none() {
            continue;
        }
        let item = WorldItem {
            spawn_id: obj.spawn_id,
            section: section.clone(),
            count: 1,
            position: obj.position,
            visual_index: None,
            taken: false,
        };
        let issue = |kind| SpawnItemIssue {
            spawn_id: obj.spawn_id,
            object_id: obj.id,
            section: section.clone(),
            kind,
        };
        if obj.parent != NO_PARENT {
            let kind = if obj.id != NO_PARENT && obj.parent == obj.id {
                SpawnItemIssueKind::SelfParent
            } else if !by_id.contains_key(&obj.parent) {
                SpawnItemIssueKind::UnknownParent
            } else if has_cycle(index) {
                SpawnItemIssueKind::ParentCycle
            } else {
                SpawnItemIssueKind::OwnedByParent
            };
            if kind == SpawnItemIssueKind::OwnedByParent {
                out.owned.push(item);
            } else {
                out.issues.push(issue(kind));
            }
            continue;
        }
        // A free item claim on the replication key (`ITEM_KEY_BASE +
        // spawn_id`): the first record keeps it, a second record is rejected
        // instead of creating a second item with the same key.
        if !seen_spawn_ids.insert(obj.spawn_id) {
            out.issues.push(issue(SpawnItemIssueKind::DuplicateSpawnId));
            continue;
        }
        out.items.push(item);
    }
    out
}

/// Collects the free world items of `objects` (validated: no parented
/// content, no duplicate spawn ids). Use [`items_from_spawn_checked`] for the
/// diagnostics of rejected records.
pub fn items_from_spawn(objects: &[SpawnObject], registry: &ItemRegistry) -> Vec<WorldItem> {
    items_from_spawn_checked(objects, registry).items
}
