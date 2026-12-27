//! Deferred queue writes (`plan 88/S2`).
//!
//! The renderer packs poses, uniforms and instance data on the CPU and hands
//! them to the device with `write_buffer` while the command list is still
//! being prepared. That preparation runs *before* `acquire_frame`, so writing
//! straight into the wgpu queue would stage GPU-side copies for a frame that
//! may never be submitted (`Lost` / `Outdated` / `Timeout` / occluded). A long
//! run of failed acquires would then accumulate pending copies linearly.
//!
//! This module keeps those writes on the CPU until the frame is actually
//! submitted (i.e. after a successful acquire). Writes are coalesced
//! latest-wins: a new write replaces the bytes it covers and keeps only the
//! untouched prefix/suffix of older ones, so the pending byte count of one
//! buffer can never exceed the span it covers, no matter how many frames are
//! dropped in a row.
//!
//! The store is generic over the backend buffer handle so the policy is
//! unit-tested without a GPU.

use std::collections::HashMap;

/// Stable per-device identity of a GPU buffer.
pub type BufferId = u64;

// Keep at most one submit's worth of reusable dynamic uploads. A full
// palette of 350 actors is ~1 MiB. Never retain a handle or a pending write.
const RECYCLE_LIMIT: usize = 8 * 1024 * 1024;
const RECYCLE_SLOTS: usize = 64;

/// One staged byte range of a buffer.
#[derive(Clone, Debug, PartialEq, Eq)]
struct StagedRange {
    offset: u64,
    bytes: Vec<u8>,
}

impl StagedRange {
    fn end(&self) -> u64 {
        self.offset + self.bytes.len() as u64
    }
}

struct BufferWrites<H> {
    handle: H,
    /// Disjoint, non-empty ranges sorted by ascending offset.
    ranges: Vec<StagedRange>,
}

/// Pending `write_buffer` calls of one device, keyed by buffer identity.
pub struct DeferredWrites<H> {
    buffers: HashMap<BufferId, BufferWrites<H>>,
    recycled: HashMap<BufferId, Vec<StagedRange>>,
    pending_bytes: usize,
}

impl<H> Default for DeferredWrites<H> {
    fn default() -> Self {
        Self::new()
    }
}

impl<H> DeferredWrites<H> {
    pub fn new() -> Self {
        Self {
            buffers: HashMap::new(),
            recycled: HashMap::new(),
            pending_bytes: 0,
        }
    }

    /// Bytes waiting to be published to the GPU queue.
    pub fn pending_bytes(&self) -> usize {
        self.pending_bytes
    }

    /// Buffers that currently hold staged bytes.
    #[cfg(test)]
    pub fn pending_buffers(&self) -> usize {
        self.buffers.len()
    }

    /// Pending bytes of one buffer.
    #[cfg(test)]
    pub fn pending_bytes_of(&self, id: BufferId) -> usize {
        self.buffers
            .get(&id)
            .map(|b| b.ranges.iter().map(|r| r.bytes.len()).sum())
            .unwrap_or(0)
    }

    /// Staged ranges of one buffer as `(offset, bytes)` in ascending order.
    #[cfg(test)]
    pub fn ranges_of(&self, id: BufferId) -> Vec<(u64, &[u8])> {
        self.buffers
            .get(&id)
            .map(|b| {
                b.ranges
                    .iter()
                    .map(|r| (r.offset, r.bytes.as_slice()))
                    .collect()
            })
            .unwrap_or_default()
    }
}

impl<H: Clone> DeferredWrites<H> {
    /// Stages `data` at `offset` for buffer `id`. Empty writes are ignored.
    ///
    /// Later writes win over earlier ones for the bytes they cover; a partial
    /// overlap keeps the untouched part of the older write.
    pub fn stage(&mut self, id: BufferId, handle: H, offset: u64, data: &[u8]) {
        if data.is_empty() {
            return;
        }
        let new_start = offset;
        let new_end = offset + data.len() as u64;
        let entry = match self.buffers.entry(id) {
            std::collections::hash_map::Entry::Vacant(slot) => {
                let mut ranges = self
                    .recycled
                    .remove(&id)
                    .unwrap_or_else(|| Vec::with_capacity(1));
                if let [r] = ranges.as_mut_slice() {
                    debug_assert!(r.bytes.is_empty());
                    r.offset = offset;
                    r.bytes.extend_from_slice(data);
                } else {
                    ranges.push(StagedRange {
                        offset,
                        bytes: data.to_vec(),
                    });
                }
                slot.insert(BufferWrites { handle, ranges });
                self.pending_bytes += data.len();
                return;
            }
            std::collections::hash_map::Entry::Occupied(slot) => slot.into_mut(),
        };
        // A dropped frame typically retries the entire pose upload. Partial
        // overwrites still go through the ordered range merge below.
        if let [r] = entry.ranges.as_mut_slice() {
            if new_start <= r.offset && new_end >= r.end() {
                self.pending_bytes -= r.bytes.len();
                r.offset = offset;
                r.bytes.clear();
                r.bytes.extend_from_slice(data);
                self.pending_bytes += data.len();
                return;
            }
        }
        let before: usize = entry.ranges.iter().map(|r| r.bytes.len()).sum();
        let old = std::mem::take(&mut entry.ranges);
        let mut merged: Vec<StagedRange> = Vec::with_capacity(old.len() + 1);
        for r in old {
            let s = r.offset;
            let e = r.end();
            if e <= new_start || s >= new_end {
                merged.push(r);
                continue;
            }
            // Overlap: keep the prefix before `new_start` and the suffix
            // after `new_end`; the covered middle is dropped.
            if s < new_start {
                let keep = (new_start - s) as usize;
                merged.push(StagedRange {
                    offset: s,
                    bytes: r.bytes[..keep].to_vec(),
                });
            }
            if e > new_end {
                let cut = (new_end - s) as usize;
                let tail = r.bytes[cut..].to_vec();
                merged.push(StagedRange {
                    offset: new_end,
                    bytes: tail,
                });
            }
        }
        merged.push(StagedRange {
            offset: new_start,
            bytes: data.to_vec(),
        });
        merged.sort_unstable_by_key(|r| r.offset);
        let after: usize = merged.iter().map(|r| r.bytes.len()).sum();
        entry.ranges = merged;
        self.pending_bytes = self.pending_bytes - before + after;
    }

    /// Releases every staged byte of a buffer (the buffer handle is gone).
    pub fn remove_buffer(&mut self, id: BufferId) {
        self.recycled.remove(&id);
        if let Some(entry) = self.buffers.remove(&id) {
            let freed: usize = entry.ranges.iter().map(|r| r.bytes.len()).sum();
            self.pending_bytes -= freed;
        }
    }

    /// Hands every staged range to `write` (per buffer, ascending offset) and
    /// empties the store. The backend calls this right before `queue.submit`,
    /// so the writes only reach the GPU once a frame was acquired.
    pub fn flush_into(&mut self, mut write: impl FnMut(H, u64, &[u8])) {
        self.pending_bytes = 0;
        self.recycled.clear();
        let mut budget = RECYCLE_LIMIT;
        for (id, entry) in self.buffers.drain() {
            let BufferWrites { handle, mut ranges } = entry;
            for r in &ranges {
                write(handle.clone(), r.offset, &r.bytes);
            }
            let metadata = ranges.capacity() * std::mem::size_of::<StagedRange>();
            if let [r] = ranges.as_mut_slice() {
                let bytes = r.bytes.capacity() + metadata;
                if bytes <= budget && self.recycled.len() < RECYCLE_SLOTS {
                    budget -= bytes;
                    r.bytes.clear();
                    self.recycled.insert(id, ranges);
                }
            }
        }
    }

    /// Drops all staged bytes without publishing them.
    #[cfg(test)]
    pub fn clear(&mut self) {
        self.buffers.clear();
        self.recycled.clear();
        self.pending_bytes = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Backend stand-in: records every published write in call order.
    #[derive(Default, Debug)]
    struct MockQueue {
        writes: Vec<(u32, u64, Vec<u8>)>,
    }

    impl MockQueue {
        fn flush(&mut self, pending: &mut DeferredWrites<u32>) {
            pending.flush_into(|handle, offset, data| {
                self.writes.push((handle, offset, data.to_vec()))
            });
        }

        fn of(&self, handle: u32) -> Vec<(u64, &[u8])> {
            self.writes
                .iter()
                .filter(|(h, _, _)| *h == handle)
                .map(|(_, off, data)| (*off, data.as_slice()))
                .collect()
        }
    }

    #[test]
    fn pose_storage_is_reused_without_replaying_or_retaining_handles() {
        use std::sync::Arc;
        let mut pending = DeferredWrites::new();
        let handle = Arc::new(1);
        pending.stage(7, handle.clone(), 0, &[1; 1024]);
        let storage = pending.ranges_of(7)[0].1.as_ptr();
        pending.stage(7, handle.clone(), 0, &[2; 1024]);
        assert_eq!(storage, pending.ranges_of(7)[0].1.as_ptr());
        pending.flush_into(|_, _, data| assert_eq!(data, [2; 1024]));
        assert_eq!(Arc::strong_count(&handle), 1);
        assert_eq!(pending.pending_bytes(), 0);
        assert_eq!(pending.pending_buffers(), 0);
        pending.stage(7, handle.clone(), 32, &[3; 64]);
        assert_eq!(storage, pending.ranges_of(7)[0].1.as_ptr());
        assert_eq!(pending.pending_bytes(), 64);
        pending.flush_into(|_, offset, data| {
            assert_eq!(offset, 32);
            assert_eq!(data, [3; 64]);
        });
        pending.remove_buffer(7);
        assert!(pending.recycled.is_empty());
        pending.flush_into(|_, _, _| panic!("stale bytes"));
    }

    #[test]
    fn recycled_uploads_are_bounded_and_expire_on_the_next_submit() {
        let mut pending = DeferredWrites::new();
        for id in 0..100 {
            pending.stage(id, (), 0, &[0; 128]);
        }
        pending.flush_into(|_, _, _| {});
        assert_eq!(pending.recycled.len(), RECYCLE_SLOTS);
        pending.stage(101, (), 0, &vec![0; RECYCLE_LIMIT + 1]);
        pending.flush_into(|_, _, _| {});
        assert!(pending.recycled.is_empty());
    }

    #[test]
    fn thousand_failed_acquires_do_not_accumulate_pending_bytes() {
        const POSE_BYTES: usize = 80 + 64 * 4; // 80 + 64 * bones
        let mut pending: DeferredWrites<u32> = DeferredWrites::new();
        for frame in 0..1_000u32 {
            // Pose packet rewritten in place every attempt, plus a uniform.
            let mut pose = vec![0u8; POSE_BYTES];
            pose[..4].copy_from_slice(&frame.to_le_bytes());
            pending.stage(1, 7, 0, &pose);
            pending.stage(2, 9, 0, &frame.to_le_bytes());
            // No submit happens while acquire keeps failing.
            assert_eq!(pending.pending_bytes(), POSE_BYTES + 4);
            assert_eq!(pending.pending_bytes_of(1), POSE_BYTES);
            assert_eq!(pending.pending_buffers(), 2);
        }
        // The first successful frame publishes only the latest pose.
        let mut queue = MockQueue::default();
        queue.flush(&mut pending);
        assert_eq!(pending.pending_bytes(), 0);
        assert_eq!(pending.pending_buffers(), 0);
        let pose = queue.of(7);
        assert_eq!(pose.len(), 1);
        assert_eq!(pose[0].0, 0);
        assert_eq!(&pose[0].1[..4], 999u32.to_le_bytes().as_slice());
        assert_eq!(queue.of(9), vec![(0u64, 999u32.to_le_bytes().as_slice())]);
    }

    #[test]
    fn partial_overlap_keeps_older_untouched_bytes() {
        let mut pending: DeferredWrites<u32> = DeferredWrites::new();
        pending.stage(1, 10, 0, &[1u8; 16]);
        pending.stage(1, 10, 8, &[2u8; 16]);
        assert_eq!(pending.pending_bytes(), 24);
        assert_eq!(
            pending.ranges_of(1),
            vec![(0u64, [1u8; 8].as_slice()), (8, [2u8; 16].as_slice())]
        );
        let mut queue = MockQueue::default();
        queue.flush(&mut pending);
        assert_eq!(
            queue.of(10),
            vec![(0u64, [1u8; 8].as_slice()), (8, [2u8; 16].as_slice())]
        );
    }

    #[test]
    fn write_covering_several_ranges_collapses_them() {
        let mut pending: DeferredWrites<u32> = DeferredWrites::new();
        pending.stage(1, 3, 0, &[7u8; 8]);
        pending.stage(1, 3, 16, &[8u8; 8]);
        pending.stage(1, 3, 4, &[9u8; 8]);
        // [0,8) 7s, [4,12) 9s -> [0,4) 7s + [4,12) 9s + [16,24) 8s.
        assert_eq!(
            pending.ranges_of(1),
            vec![
                (0u64, [7u8; 4].as_slice()),
                (4, [9u8; 8].as_slice()),
                (16, [8u8; 8].as_slice())
            ]
        );
        // A single write over the whole span replaces all of them.
        pending.stage(1, 3, 0, &[5u8; 24]);
        assert_eq!(pending.pending_bytes(), 24);
        assert_eq!(pending.ranges_of(1), vec![(0u64, [5u8; 24].as_slice())]);
    }

    #[test]
    fn write_inside_an_older_range_splits_it() {
        let mut pending: DeferredWrites<u32> = DeferredWrites::new();
        pending.stage(1, 4, 0, &[1u8; 32]);
        pending.stage(1, 4, 8, &[2u8; 8]);
        assert_eq!(pending.pending_bytes(), 32);
        let ranges = pending.ranges_of(1);
        assert_eq!(ranges.len(), 3);
        assert_eq!((ranges[0].0, ranges[0].1.len()), (0, 8));
        assert_eq!((ranges[1].0, ranges[1].1), (8, [2u8; 8].as_slice()));
        assert_eq!((ranges[2].0, ranges[2].1.len()), (16, 16));
    }

    #[test]
    fn released_buffer_drops_its_pending_bytes() {
        let mut pending: DeferredWrites<u32> = DeferredWrites::new();
        pending.stage(1, 1, 0, &[1u8; 64]);
        pending.stage(2, 2, 0, &[2u8; 32]);
        assert_eq!(pending.pending_bytes(), 96);
        pending.remove_buffer(1);
        assert_eq!(pending.pending_bytes(), 32);
        assert_eq!(pending.pending_buffers(), 1);
        assert!(pending.ranges_of(1).is_empty());
        let mut queue = MockQueue::default();
        queue.flush(&mut pending);
        assert!(queue.of(1).is_empty());
        assert_eq!(queue.of(2), vec![(0u64, [2u8; 32].as_slice())]);
        assert_eq!(pending.pending_bytes(), 0);
    }

    #[test]
    fn empty_write_and_clear_keep_the_store_empty() {
        let mut pending: DeferredWrites<u32> = DeferredWrites::new();
        pending.stage(1, 1, 0, &[]);
        assert_eq!(pending.pending_bytes(), 0);
        assert_eq!(pending.pending_buffers(), 0);
        pending.stage(1, 1, 0, &[3u8; 16]);
        pending.clear();
        assert_eq!(pending.pending_bytes(), 0);
        let mut queue = MockQueue::default();
        queue.flush(&mut pending);
        assert!(queue.writes.is_empty());
    }

    #[test]
    fn separate_buffers_do_not_mix() {
        let mut pending: DeferredWrites<u32> = DeferredWrites::new();
        for frame in 0..250u32 {
            pending.stage(1, 1, 0, &frame.to_le_bytes());
            pending.stage(2, 2, 0, &[frame as u8; 8]);
            pending.stage(2, 2, 8, &[frame as u8; 8]);
        }
        assert_eq!(pending.pending_bytes(), 4 + 16);
        let mut queue = MockQueue::default();
        queue.flush(&mut pending);
        assert_eq!(queue.of(1), vec![(0u64, 249u32.to_le_bytes().as_slice())]);
        assert_eq!(
            queue.of(2),
            vec![(0u64, [249u8; 8].as_slice()), (8, [249u8; 8].as_slice())]
        );
    }
}
