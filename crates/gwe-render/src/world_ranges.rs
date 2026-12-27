//! Batch-indexed world draw ranges (plan 92 R2).
//!
//! `WorldBatchRange` names a culled index range by the **batch number** passed
//! to [`crate::Renderer::set_world_batches`] instead of resolving it back
//! through the base texture id (batches sharing a texture may differ in
//! lightmap / blend / material). When the world is published, [`RangeResolver`]
//! builds the direct `batch -> material` table stamped with the world
//! generation. Setting a range list validates every range against that table
//! (generation, batch bounds, triangle alignment) and then writes straight into
//! the reusable [`ResolvedList`] of the consumer: no temporary vector per call
//! and no per-frame filtering of the same list by the scene / shadow / gbuffer
//! / water passes. The pass partition (`opaque` / `transparent` / `water`) is
//! computed once when the list is set.

use crate::world::WorldDrawRange;

/// Bit flags of a material in the resolver's pass partition.
const FLAG_TRANSPARENT: u8 = 1;
const FLAG_WATER: u8 = 2;

/// Material pass class of every material of the published world.
pub(crate) fn material_flags(transparent: bool, water_alpha_blend: bool) -> u8 {
    let mut f = 0u8;
    if transparent {
        f |= FLAG_TRANSPARENT;
    }
    if water_alpha_blend {
        f |= FLAG_WATER;
    }
    f
}

/// One culled index range of the world mesh addressed by its batch number.
///
/// Unlike [`WorldDrawRange`] (texture id based, legacy path) the batch number
/// is the index into the `batches` slice passed to
/// [`crate::Renderer::set_world_batches`], so the material of the range is a
/// direct lookup (`generation`-checked) in the published batch table.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct WorldBatchRange {
    /// First index (element of `WorldMesh::indices`) of this range.
    pub index_start: u32,
    /// Number of indices of this range (a multiple of 3 for triangle lists).
    pub index_count: u32,
    /// Index into the `batches` slice given to `set_world_batches`.
    pub batch: u32,
}

impl WorldBatchRange {
    /// Checks that the range lies inside an index buffer of `index_len`
    /// indices, is triangle aligned and names an existing batch of
    /// `batch_count` batches.
    pub fn is_valid_for(&self, index_len: usize, batch_count: usize) -> bool {
        self.index_count > 0
            && self.index_start % 3 == 0
            && self.index_count % 3 == 0
            && (self.index_start as usize) + (self.index_count as usize) <= index_len
            && (self.batch as usize) < batch_count
    }
}

/// One resolved draw range of the world mesh: the range plus the internal
/// material of the batch that contains it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct ResolvedRange {
    pub index_start: u32,
    pub index_count: u32,
    /// Index into `WorldGpu::materials`.
    pub material: u32,
    /// Batch number (index in the `set_world_batches` slice).
    pub batch: u32,
}

/// One published material batch of the batch table.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct BatchEntry {
    pub index_start: u32,
    pub index_count: u32,
    pub texture: u32,
    pub material: u32,
}

/// Direct `batch -> material` table of the published world with its
/// generation (plan 92 R2). Rebuilt only when the world is uploaded; the
/// generation check rejects lists prepared for another world.
#[derive(Clone, Debug, Default)]
pub(crate) struct RangeResolver {
    generation: u64,
    index_count: usize,
    batches: Vec<BatchEntry>,
    material_flags: Vec<u8>,
}

impl RangeResolver {
    pub(crate) fn new(
        generation: u64,
        index_count: usize,
        batches: Vec<BatchEntry>,
        material_flags: Vec<u8>,
    ) -> Self {
        Self {
            generation,
            index_count,
            batches,
            material_flags,
        }
    }

    #[cfg(test)]
    pub(crate) fn generation(&self) -> u64 {
        self.generation
    }

    pub(crate) fn batch(&self, batch: u32) -> Option<&BatchEntry> {
        self.batches.get(batch as usize)
    }

    /// Validates every range against the batch table: existing batch, range
    /// inside that batch, inside the index buffer, non-empty and triangle
    /// aligned. Does not touch any stored list, so a failed update keeps the
    /// previous list intact (atomic install).
    pub(crate) fn validate(&self, ranges: &[WorldBatchRange]) -> Result<(), String> {
        for (ri, r) in ranges.iter().enumerate() {
            let Some(b) = self.batches.get(r.batch as usize) else {
                return Err(format!(
                    "range {ri} names batch {} of {} published batches",
                    r.batch,
                    self.batches.len()
                ));
            };
            if r.index_count == 0 {
                return Err(format!("range {ri} is empty"));
            }
            if r.index_start % 3 != 0 || r.index_count % 3 != 0 {
                return Err(format!(
                    "range {ri} {}..{} is not triangle aligned",
                    r.index_start,
                    r.index_start.saturating_add(r.index_count)
                ));
            }
            let Some(end) = r.index_start.checked_add(r.index_count) else {
                return Err(format!(
                    "range {ri} {} + {} overflows",
                    r.index_start, r.index_count
                ));
            };
            if end as usize > self.index_count {
                return Err(format!(
                    "range {ri} {}..{} is past the index buffer ({})",
                    r.index_start, end, self.index_count
                ));
            }
            let batch_end = b.index_start.saturating_add(b.index_count);
            if r.index_start < b.index_start || end > batch_end {
                return Err(format!(
                    "range {ri} {}..{} is not inside batch {} ({}..{})",
                    r.index_start, end, r.batch, b.index_start, batch_end
                ));
            }
        }
        Ok(())
    }

    /// Fills `list` from an already validated batch range list: direct
    /// `batch -> material` lookup, generation stamp and one-time pass
    /// partition. Infallible: keeps the caller's "validate first, commit
    /// second" (the previous list survives any validation error).
    pub(crate) fn commit(&self, ranges: &[WorldBatchRange], list: &mut ResolvedList) {
        list.clear();
        list.generation = self.generation;
        list.ranges.reserve(ranges.len());
        for r in ranges {
            let Some(b) = self.batches.get(r.batch as usize) else {
                continue;
            };
            let idx = list.ranges.len() as u32;
            list.ranges.push(ResolvedRange {
                index_start: r.index_start,
                index_count: r.index_count,
                material: b.material,
                batch: r.batch,
            });
            let flags = self
                .material_flags
                .get(b.material as usize)
                .copied()
                .unwrap_or(0);
            if flags & FLAG_TRANSPARENT != 0 {
                list.transparent.push(idx);
            } else {
                list.opaque.push(idx);
            }
            if flags & FLAG_WATER != 0 {
                list.water.push(idx);
            }
        }
    }
}

/// Reusable resolved draw list of one consumer (one view or one shadow
/// cascade): ranges plus their pass partition (indices into `ranges`), so the
/// scene / shadow / gbuffer / water passes never re-filter the same list.
#[derive(Clone, Debug, Default)]
pub(crate) struct ResolvedList {
    generation: u64,
    ranges: Vec<ResolvedRange>,
    /// Indices of opaque + alpha-test ranges (scene opaque pass, G-buffer,
    /// shadow casters).
    opaque: Vec<u32>,
    /// Indices of alpha-blend / additive ranges (transparent pass).
    transparent: Vec<u32>,
    /// Indices of water alpha-blend ranges (`effects\water`).
    water: Vec<u32>,
}

impl ResolvedList {
    /// Empties the list (keeps the allocated capacities) and drops its
    /// generation stamp.
    pub(crate) fn clear(&mut self) {
        self.generation = 0;
        self.ranges.clear();
        self.opaque.clear();
        self.transparent.clear();
        self.water.clear();
    }

    pub(crate) fn len(&self) -> usize {
        self.ranges.len()
    }

    #[cfg(test)]
    pub(crate) fn generation(&self) -> u64 {
        self.generation
    }

    /// `true` when the list was resolved against `resolver`'s world
    /// generation (a stale list of an older world must not be drawn).
    pub(crate) fn is_current(&self, resolver: &RangeResolver) -> bool {
        self.generation == resolver.generation
    }

    pub(crate) fn ranges(&self) -> &[ResolvedRange] {
        &self.ranges
    }

    pub(crate) fn opaque_indices(&self) -> &[u32] {
        &self.opaque
    }

    pub(crate) fn transparent_indices(&self) -> &[u32] {
        &self.transparent
    }

    pub(crate) fn water_indices(&self) -> &[u32] {
        &self.water
    }

    pub(crate) fn opaque_count(&self) -> usize {
        self.opaque.len()
    }

    pub(crate) fn opaque_range(&self, i: usize) -> &ResolvedRange {
        &self.ranges[self.opaque[i] as usize]
    }

    /// Sum of the index counts of the opaque + alpha-test ranges.
    pub(crate) fn opaque_indices_total(&self) -> u64 {
        self.opaque
            .iter()
            .map(|&i| self.ranges[i as usize].index_count as u64)
            .sum()
    }
}

impl std::ops::Index<usize> for ResolvedList {
    type Output = ResolvedRange;
    fn index(&self, i: usize) -> &ResolvedRange {
        &self.ranges[i]
    }
}

/// Converts a legacy texture-addressed range list into batch ranges using the
/// batch lookup of the published world (`source_batch_of` returns the batch
/// number of a range and must also confirm the texture id). Writes into `out`
/// (reused scratch): no per-call allocation.
pub(crate) fn legacy_to_batch_ranges(
    ranges: &[WorldDrawRange],
    mut source_batch_of: impl FnMut(&WorldDrawRange) -> Option<u32>,
    out: &mut Vec<WorldBatchRange>,
) -> Result<(), String> {
    out.clear();
    for (ri, r) in ranges.iter().enumerate() {
        let Some(batch) = source_batch_of(r) else {
            return Err(format!(
                "range {ri} {}..{} is not inside a single material batch",
                r.index_start,
                r.index_start + r.index_count
            ));
        };
        out.push(WorldBatchRange {
            index_start: r.index_start,
            index_count: r.index_count,
            batch,
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn resolver(generation: u64) -> RangeResolver {
        // Two batches: 0 = opaque 0..12 material 0, 1 = transparent 12..18
        // material 1 (water), 2 = alpha-test 18..24 material 2.
        let batches = vec![
            BatchEntry {
                index_start: 0,
                index_count: 12,
                texture: 0,
                material: 0,
            },
            BatchEntry {
                index_start: 12,
                index_count: 6,
                texture: 1,
                material: 1,
            },
            BatchEntry {
                index_start: 18,
                index_count: 6,
                texture: 0,
                material: 2,
            },
        ];
        let flags = vec![
            material_flags(false, false),
            material_flags(true, true),
            material_flags(false, false),
        ];
        RangeResolver::new(generation, 24, batches, flags)
    }

    fn range(start: u32, count: u32, batch: u32) -> WorldBatchRange {
        WorldBatchRange {
            index_start: start,
            index_count: count,
            batch,
        }
    }

    #[test]
    fn commit_resolves_batch_material_and_partitions_passes_once() {
        let res = resolver(7);
        let ranges = [
            range(0, 6, 0),
            range(12, 6, 1),
            range(18, 6, 2),
            range(6, 6, 0),
        ];
        res.validate(&ranges).expect("valid ranges");
        let mut list = ResolvedList::default();
        res.commit(&ranges, &mut list);
        assert_eq!(list.generation(), 7);
        assert!(list.is_current(&res));
        assert_eq!(list.len(), 4);
        assert_eq!(list[0].material, 0);
        assert_eq!(list[1].material, 1);
        assert_eq!(list[2].material, 2);
        assert_eq!(list[3].batch, 0);
        // Opaque + alpha-test go to the opaque pass, alpha-blend to the
        // transparent pass; water is a subset of transparent.
        assert_eq!(list.opaque_indices(), &[0, 2, 3]);
        assert_eq!(list.transparent_indices(), &[1]);
        assert_eq!(list.water_indices(), &[1]);
        assert_eq!(list.opaque_count(), 3);
        assert_eq!(list.opaque_indices_total(), 18);
        assert_eq!(list.opaque_range(1), &list[2]);
        // Re-commit keeps the same (reused) storage.
        let cap = list.ranges().as_ptr();
        res.commit(&ranges[..2], &mut list);
        assert_eq!(list.len(), 2);
        assert_eq!(list.ranges().as_ptr(), cap, "buffer reused, not reallocated");
        assert_eq!(list.transparent_indices(), &[1]);
    }

    #[test]
    fn validate_rejects_bad_batches_and_leaves_previous_list_intact() {
        let res = resolver(3);
        let mut list = ResolvedList::default();
        res.commit(&[range(0, 6, 0)], &mut list);
        for bad in [
            // Unknown batch.
            range(0, 6, 3),
            // Range crosses its batch boundary (batch 0 ends at 12).
            range(6, 12, 0),
            // Range starts before its batch.
            range(0, 6, 1),
            // Past the index buffer.
            range(18, 12, 2),
            // Empty and misaligned ranges.
            range(0, 0, 0),
            range(1, 6, 0),
            range(0, 4, 0),
        ] {
            assert!(
                res.validate(&[bad]).is_err(),
                "range {bad:?} must be rejected"
            );
        }
        // The stored list was never touched by the failed validation.
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].index_start, 0);
        assert_eq!(list.generation(), 3);
    }

    #[test]
    fn generation_change_marks_stored_lists_stale() {
        let old = resolver(1);
        let mut list = ResolvedList::default();
        old.commit(&[range(0, 6, 0)], &mut list);
        assert!(list.is_current(&old));
        let republished = resolver(2);
        assert!(!list.is_current(&republished), "old world lists are stale");
        republished.commit(&[range(0, 6, 0)], &mut list);
        assert!(list.is_current(&republished));
        assert_eq!(list.generation(), 2);
    }

    #[test]
    fn legacy_ranges_convert_to_batch_numbers_without_allocating() {
        let mut out = Vec::new();
        legacy_to_batch_ranges(
            &[
                WorldDrawRange {
                    index_start: 0,
                    index_count: 6,
                    texture: 0,
                },
                WorldDrawRange {
                    index_start: 12,
                    index_count: 6,
                    texture: 1,
                },
            ],
            |r: &WorldDrawRange| match r.index_start {
                0 => Some(0),
                12 => Some(1),
                _ => None,
            },
            &mut out,
        )
        .expect("converted");
        assert_eq!(out, vec![range(0, 6, 0), range(12, 6, 1)]);
        let cap = out.as_ptr();
        assert!(legacy_to_batch_ranges(
            &[WorldDrawRange {
                index_start: 6,
                index_count: 12,
                texture: 0,
            }],
            |_| None,
            &mut out,
        )
        .is_err());
        assert!(out.len() < 2, "failed conversion leaves no partial result");
        assert_eq!(out.as_ptr(), cap, "scratch buffer storage reused");
    }
}
