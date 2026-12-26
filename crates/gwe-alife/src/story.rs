//! Story id index: story id → spawn object.
//!
//! GlobalWar keeps its story ids as strings in the `[story_object]` section of
//! the object spawn ini (`scripts/story_objects.script`); the numeric
//! `m_story_id` / `m_spawn_story_id` of the `CSE_ALifeObject` state is the
//! legacy X-Ray form. Both are parsed into [`SpawnObject`] (see
//! [`crate::spawn`]) and indexed here for O(log n) lookup by name, numeric id
//! or spawn story id.
//!
//! Names are compared ASCII case-insensitively (keys are lower-cased, like the
//! `alife.story_objects` registry of [`crate::registry`]). When two objects
//! carry the same key the first one in file order wins and the duplicate is
//! listed in [`StoryIndex::conflicts`].

use std::collections::BTreeMap;

use crate::spawn::{SpawnFile, SpawnObject};

/// Two spawn objects carrying the same story key (the first object stays
/// indexed, the duplicate is reported in [`StoryIndex::conflicts`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoryConflict {
    /// Story key as stored: the spawn ini name (`mar_a3_sr_sleep_id`), or
    /// `story_id:<n>` / `spawn_story_id:<n>` for numeric state ids.
    pub story: String,
    /// Spawn id of the object indexed first.
    pub first_spawn_id: u32,
    /// Spawn id of the duplicate object.
    pub duplicate_spawn_id: u32,
}

/// Which of the three story keys is being inserted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum KeyKind {
    Name,
    Id,
    SpawnId,
}

/// Story id → object index over one [`SpawnFile`].
#[derive(Debug, Clone, Default)]
pub struct StoryIndex {
    /// Lower-cased spawn ini `[story_object]` name → object index.
    names: BTreeMap<String, usize>,
    /// Numeric `m_story_id` → object index.
    ids: BTreeMap<u32, usize>,
    /// Numeric `m_spawn_story_id` → object index.
    spawn_story_ids: BTreeMap<u32, usize>,
    /// Objects with at least one story key (object indices, ascending).
    objects: Vec<usize>,
    /// Duplicate keys met while building (first object stays indexed).
    conflicts: Vec<StoryConflict>,
}

impl StoryIndex {
    /// Build the index over the objects of `file` in file order.
    pub fn build(file: &SpawnFile) -> Self {
        let mut index = Self::default();
        for (i, obj) in file.objects.iter().enumerate() {
            let mut has_key = false;
            if let Some(name) = obj.story_name.as_deref() {
                let key = name.to_ascii_lowercase();
                if !key.is_empty() {
                    has_key = true;
                    insert_unique(
                        &mut index.names,
                        key,
                        i,
                        file,
                        &mut index.conflicts,
                        KeyKind::Name,
                    );
                }
            }
            if let Some(id) = obj.story_id {
                has_key = true;
                insert_unique(
                    &mut index.ids,
                    id,
                    i,
                    file,
                    &mut index.conflicts,
                    KeyKind::Id,
                );
            }
            if let Some(id) = obj.spawn_story_id {
                has_key = true;
                insert_unique(
                    &mut index.spawn_story_ids,
                    id,
                    i,
                    file,
                    &mut index.conflicts,
                    KeyKind::SpawnId,
                );
            }
            if has_key {
                index.objects.push(i);
            }
        }
        index
    }

    /// Object index of a spawn ini story id (ASCII case-insensitive).
    pub fn by_name(&self, story_name: &str) -> Option<usize> {
        self.names.get(&story_name.to_ascii_lowercase()).copied()
    }

    /// Object index of a numeric state `m_story_id`.
    pub fn by_id(&self, story_id: u32) -> Option<usize> {
        self.ids.get(&story_id).copied()
    }

    /// Object index of a numeric state `m_spawn_story_id`.
    pub fn by_spawn_story_id(&self, story_id: u32) -> Option<usize> {
        self.spawn_story_ids.get(&story_id).copied()
    }

    /// Spawn object of a spawn ini story id.
    pub fn object<'a>(&self, file: &'a SpawnFile, story_name: &str) -> Option<&'a SpawnObject> {
        self.by_name(story_name).and_then(|i| file.objects.get(i))
    }

    /// Spawn object of a numeric state `m_story_id`.
    pub fn numeric_object<'a>(
        &self,
        file: &'a SpawnFile,
        story_id: u32,
    ) -> Option<&'a SpawnObject> {
        self.by_id(story_id).and_then(|i| file.objects.get(i))
    }

    /// Number of distinct spawn ini story names.
    pub fn name_count(&self) -> usize {
        self.names.len()
    }

    /// Number of distinct numeric `m_story_id` values.
    pub fn id_count(&self) -> usize {
        self.ids.len()
    }

    /// Number of distinct numeric `m_spawn_story_id` values.
    pub fn spawn_story_id_count(&self) -> usize {
        self.spawn_story_ids.len()
    }

    /// Number of objects carrying at least one story key (name or numeric id).
    pub fn object_count(&self) -> usize {
        self.objects.len()
    }

    /// Whether no object carries a story key.
    pub fn is_empty(&self) -> bool {
        self.objects.is_empty()
    }

    /// Duplicate keys met while building (first object stays indexed).
    pub fn conflicts(&self) -> &[StoryConflict] {
        &self.conflicts
    }

    /// Spawn ini story names with the spawn id of their object, ascending by
    /// lower-cased name.
    pub fn names<'a>(&'a self, file: &'a SpawnFile) -> impl Iterator<Item = (&'a str, u32)> + 'a {
        self.names
            .iter()
            .filter_map(move |(key, &i)| file.objects.get(i).map(|o| (key.as_str(), o.spawn_id)))
    }
}

fn insert_unique<K: Ord + std::fmt::Display>(
    map: &mut BTreeMap<K, usize>,
    key: K,
    index: usize,
    file: &SpawnFile,
    conflicts: &mut Vec<StoryConflict>,
    kind: KeyKind,
) {
    if let Some(&first) = map.get(&key) {
        let story = match kind {
            KeyKind::Name => key.to_string(),
            KeyKind::Id => format!("story_id:{key}"),
            KeyKind::SpawnId => format!("spawn_story_id:{key}"),
        };
        conflicts.push(StoryConflict {
            story,
            first_spawn_id: file.objects[first].spawn_id,
            duplicate_spawn_id: file.objects[index].spawn_id,
        });
        return;
    }
    map.insert(key, index);
}
