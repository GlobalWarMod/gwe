//! Bone lookup abstraction used by the viewmodel rig.
//!
//! The rig never owns a skeleton: it only needs the *global* (model-space) matrix
//! of a named bone for the current pose. Any source can provide it — `gwe-anim`
//! (`Skeleton` + `LocalPose` + `compute_global_matrices`), a renderer bone palette,
//! or a plain table. Keeping the lookup behind [`BoneTransforms`] keeps this crate
//! free of animation/skeleton dependencies and allocation-free on the hot path.

use glam::Mat4;

/// Global (model-space) bone matrices of one posed skeleton.
pub trait BoneTransforms {
    /// Global matrix of the bone called `name` (case-insensitive); `None` when the
    /// skeleton has no such bone.
    fn global(&self, name: &str) -> Option<Mat4>;
}

impl<F> BoneTransforms for F
where
    F: Fn(&str) -> Option<Mat4>,
{
    fn global(&self, name: &str) -> Option<Mat4> {
        self(name)
    }
}

/// A skeleton with no bones: every lookup misses.
///
/// Useful as the weapon-side table when the addon is not parented to a bone.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct EmptyBones;

impl BoneTransforms for EmptyBones {
    #[inline]
    fn global(&self, _name: &str) -> Option<Mat4> {
        None
    }
}

/// One bone entry of a [`BoneTable`].
#[derive(Debug, Clone, PartialEq)]
struct BoneEntry {
    /// Bone name, ASCII-lowercased once at insert time.
    name: String,
    matrix: Mat4,
}

/// Owned table of `(bone name → global matrix)` pairs.
///
/// Lookup is a linear scan with a case-insensitive comparison and never
/// allocates. Small HUD skeletons (a weapon model has a few dozen bones) make
/// the linear scan faster than a hash map and keep the hot path allocation-free.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct BoneTable {
    entries: Vec<BoneEntry>,
}

impl BoneTable {
    /// Empty table.
    pub fn new() -> Self {
        Self::default()
    }

    /// Build a table from `(name, global matrix)` pairs (first occurrence wins).
    pub fn from_pairs<I, S>(pairs: I) -> Self
    where
        I: IntoIterator<Item = (S, Mat4)>,
        S: AsRef<str>,
    {
        let mut table = Self::new();
        for (name, matrix) in pairs {
            table.push(name, matrix);
        }
        table
    }

    /// Insert (or replace) a bone.
    pub fn push(&mut self, name: impl AsRef<str>, matrix: Mat4) {
        let key = name.as_ref().to_ascii_lowercase();
        if let Some(entry) = self.entries.iter_mut().find(|e| e.name == key) {
            entry.matrix = matrix;
            return;
        }
        self.entries.push(BoneEntry { name: key, matrix });
    }

    /// Number of bones.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether the table is empty.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Drop every bone.
    pub fn clear(&mut self) {
        self.entries.clear();
    }

    /// Global matrix of `name` (case-insensitive).
    pub fn get(&self, name: &str) -> Option<Mat4> {
        self.entries
            .iter()
            .find(|e| e.name.eq_ignore_ascii_case(name))
            .map(|e| e.matrix)
    }

    /// Names of all bones (lowercased), in insertion order.
    pub fn names(&self) -> impl Iterator<Item = &str> {
        self.entries.iter().map(|e| e.name.as_str())
    }
}

impl BoneTransforms for BoneTable {
    #[inline]
    fn global(&self, name: &str) -> Option<Mat4> {
        self.get(name)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn table_lookup_is_case_insensitive_and_last_write_wins() {
        let mut t = BoneTable::new();
        assert!(t.is_empty());
        t.push("WPN_SCOPE", Mat4::from_translation(glam::Vec3::X));
        t.push("wpn_scope_2", Mat4::from_translation(glam::Vec3::Y));
        assert_eq!(t.len(), 2);
        assert_eq!(
            t.get("wpn_scope"),
            Some(Mat4::from_translation(glam::Vec3::X))
        );
        assert_eq!(
            t.get("Wpn_Scope_2"),
            Some(Mat4::from_translation(glam::Vec3::Y))
        );
        assert_eq!(t.get("missing"), None);
        // Replacing an existing bone keeps the entry count.
        t.push("WPN_scope", Mat4::from_translation(glam::Vec3::Z));
        assert_eq!(t.len(), 2);
        assert_eq!(
            t.get("wpn_scope"),
            Some(Mat4::from_translation(glam::Vec3::Z))
        );
    }

    #[test]
    fn closure_and_empty_implementations() {
        let bones = |name: &str| (name == "wpn_scope").then(|| Mat4::IDENTITY);
        assert_eq!(bones.global("wpn_scope"), Some(Mat4::IDENTITY));
        assert_eq!(bones.global("other"), None);
        assert_eq!(EmptyBones.global("wpn_scope"), None);
        let t = BoneTable::from_pairs([("a", Mat4::IDENTITY)]);
        assert_eq!(t.names().collect::<Vec<_>>(), vec!["a"]);
        assert_eq!(t.get("A"), Some(Mat4::IDENTITY));
    }
}
