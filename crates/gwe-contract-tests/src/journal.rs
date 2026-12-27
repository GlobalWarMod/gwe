//! Per-tick hash journal and hash-level run comparison (plan 93, D2).
//!
//! [`TickJournal`] is a ring of the last `capacity` ticks: `(tick, hash)`
//! entries in ascending tick order. Pushing past the capacity evicts the
//! oldest entry. Two journals (or two plain entry slices) compare by tick:
//! [`first_hash_mismatch`] reports the first tick that is missing on one side
//! or whose digests differ; the detailed field diff of that tick comes from
//! [`crate::diff::first_divergence`] on the stored snapshots.

use crate::hash::StateHash;
use crate::state::TickSnapshot;
use std::collections::VecDeque;
use std::fmt;

/// One recorded tick digest.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct JournalEntry {
    pub tick: u64,
    pub hash: StateHash,
}

/// Ring of the last `capacity` per-tick digests (ascending tick order).
#[derive(Clone, Debug)]
pub struct TickJournal {
    capacity: usize,
    entries: VecDeque<JournalEntry>,
    evicted: u64,
}

impl TickJournal {
    /// Creates an empty journal keeping the last `capacity` ticks.
    ///
    /// # Panics
    /// Panics when `capacity == 0`.
    pub fn new(capacity: usize) -> Self {
        assert!(capacity > 0, "tick journal capacity must be positive");
        Self {
            capacity,
            entries: VecDeque::new(),
            evicted: 0,
        }
    }

    pub fn capacity(&self) -> usize {
        self.capacity
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Number of entries evicted by overflow since creation.
    pub fn evicted(&self) -> u64 {
        self.evicted
    }

    /// Appends a tick digest (ticks must be pushed in strictly ascending
    /// order). Returns the entry evicted by the ring, if any.
    pub fn push(&mut self, tick: u64, hash: StateHash) -> Option<JournalEntry> {
        debug_assert!(
            self.entries.back().map_or(true, |last| last.tick < tick),
            "ticks must be pushed in strictly ascending order"
        );
        let evicted = if self.entries.len() == self.capacity {
            self.entries.pop_front()
        } else {
            None
        };
        if evicted.is_some() {
            self.evicted += 1;
        }
        self.entries.push_back(JournalEntry { tick, hash });
        evicted
    }

    /// Hashes `snapshot` and appends its tick.
    pub fn push_snapshot(&mut self, snapshot: &TickSnapshot) -> Option<JournalEntry> {
        self.push(snapshot.tick, snapshot.hash())
    }

    /// Entries from oldest to newest.
    pub fn entries(&self) -> impl Iterator<Item = JournalEntry> + '_ {
        self.entries.iter().copied()
    }

    /// Entries as a contiguous vector (oldest first).
    pub fn to_vec(&self) -> Vec<JournalEntry> {
        self.entries.iter().copied().collect()
    }

    pub fn first(&self) -> Option<JournalEntry> {
        self.entries.front().copied()
    }

    pub fn last(&self) -> Option<JournalEntry> {
        self.entries.back().copied()
    }

    /// Digest recorded for `tick`, if it is still in the ring.
    pub fn hash_at(&self, tick: u64) -> Option<StateHash> {
        let index = self
            .entries
            .binary_search_by_key(&tick, |entry| entry.tick)
            .ok()?;
        self.entries.get(index).map(|entry| entry.hash)
    }

    pub fn clear(&mut self) {
        self.entries.clear();
    }

    /// First tick missing on one side or with a different digest.
    pub fn first_mismatch(&self, other: &TickJournal) -> Option<HashMismatch> {
        first_hash_mismatch(&self.to_vec(), &other.to_vec())
    }
}

/// Kind of the first hash-level mismatch.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HashMismatchKind {
    /// Both runs have the tick, the digests differ.
    Hash,
    /// The tick exists in `b` only.
    MissingInA,
    /// The tick exists in `a` only.
    MissingInB,
}

/// First hash-level discrepancy between two tick logs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HashMismatch {
    pub tick: u64,
    pub kind: HashMismatchKind,
    pub a: Option<StateHash>,
    pub b: Option<StateHash>,
}

impl fmt::Display for HashMismatch {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.kind {
            HashMismatchKind::Hash => write!(
                f,
                "tick {}: hash A={} B={}",
                self.tick,
                self.a.expect("hash mismatch has both sides"),
                self.b.expect("hash mismatch has both sides")
            ),
            HashMismatchKind::MissingInA => write!(f, "tick {}: missing in A ({})", self.tick, self.b.map(|h| h.to_hex()).unwrap_or_default()),
            HashMismatchKind::MissingInB => write!(f, "tick {}: missing in B ({})", self.tick, self.a.map(|h| h.to_hex()).unwrap_or_default()),
        }
    }
}

/// Compares two tick logs (each in ascending tick order) by digest and returns
/// the first discrepancy: a tick present on one side only, or a tick whose
/// digests differ.
pub fn first_hash_mismatch(a: &[JournalEntry], b: &[JournalEntry]) -> Option<HashMismatch> {
    debug_assert!(a.windows(2).all(|pair| pair[0].tick < pair[1].tick));
    debug_assert!(b.windows(2).all(|pair| pair[0].tick < pair[1].tick));
    let (mut i, mut j) = (0, 0);
    loop {
        match (a.get(i), b.get(j)) {
            (None, None) => return None,
            (Some(x), Some(y)) if x.tick == y.tick => {
                if x.hash != y.hash {
                    return Some(HashMismatch {
                        tick: x.tick,
                        kind: HashMismatchKind::Hash,
                        a: Some(x.hash),
                        b: Some(y.hash),
                    });
                }
                i += 1;
                j += 1;
            }
            (Some(x), Some(y)) if x.tick < y.tick => {
                return Some(HashMismatch {
                    tick: x.tick,
                    kind: HashMismatchKind::MissingInB,
                    a: Some(x.hash),
                    b: None,
                })
            }
            (Some(_), Some(y)) => {
                return Some(HashMismatch {
                    tick: y.tick,
                    kind: HashMismatchKind::MissingInA,
                    a: None,
                    b: Some(y.hash),
                })
            }
            (Some(x), None) => {
                return Some(HashMismatch {
                    tick: x.tick,
                    kind: HashMismatchKind::MissingInB,
                    a: Some(x.hash),
                    b: None,
                })
            }
            (None, Some(y)) => {
                return Some(HashMismatch {
                    tick: y.tick,
                    kind: HashMismatchKind::MissingInA,
                    a: None,
                    b: Some(y.hash),
                })
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hash::Hasher;

    fn hash(seed: u64) -> StateHash {
        let mut h = Hasher::new();
        h.u64(seed);
        h.finish()
    }

    #[test]
    fn ring_keeps_the_last_entries_and_counts_evictions() {
        let mut journal = TickJournal::new(3);
        assert!(journal.is_empty());
        for tick in 1..=3 {
            assert_eq!(journal.push(tick, hash(tick)), None);
        }
        assert_eq!(journal.len(), 3);
        assert_eq!(journal.evicted(), 0);
        assert_eq!(
            journal.entries().map(|e| e.tick).collect::<Vec<_>>(),
            vec![1, 2, 3]
        );

        // Overflow evicts the oldest entry, keeps the length at capacity.
        let evicted = journal.push(4, hash(4));
        assert_eq!(
            evicted,
            Some(JournalEntry {
                tick: 1,
                hash: hash(1)
            })
        );
        assert_eq!(journal.len(), 3);
        assert_eq!(journal.evicted(), 1);
        assert_eq!(journal.first().unwrap().tick, 2);
        assert_eq!(journal.last().unwrap().tick, 4);
        assert_eq!(journal.hash_at(1), None);
        assert_eq!(journal.hash_at(2), Some(hash(2)));
        assert_eq!(journal.hash_at(4), Some(hash(4)));

        for tick in 5..=10 {
            journal.push(tick, hash(tick));
        }
        assert_eq!(journal.len(), 3);
        assert_eq!(journal.evicted(), 7);
        assert_eq!(
            journal.entries().map(|e| e.tick).collect::<Vec<_>>(),
            vec![8, 9, 10]
        );
    }

    #[test]
    fn capacity_one_ring_keeps_the_newest_tick() {
        let mut journal = TickJournal::new(1);
        journal.push(7, hash(7));
        journal.push(8, hash(8));
        assert_eq!(journal.len(), 1);
        assert_eq!(journal.evicted(), 1);
        assert_eq!(journal.last().unwrap().tick, 8);
    }

    #[test]
    fn journal_from_snapshots_records_canonical_hashes() {
        let mut journal = TickJournal::new(8);
        let mut snapshot = TickSnapshot::new(4);
        snapshot.set_world("a", 1u64);
        journal.push_snapshot(&snapshot);
        assert_eq!(journal.len(), 1);
        assert_eq!(journal.last().unwrap().tick, 4);
        assert_eq!(journal.last().unwrap().hash, snapshot.hash());
    }

    #[test]
    fn equal_journals_have_no_mismatch() {
        let mut a = TickJournal::new(16);
        let mut b = TickJournal::new(16);
        for tick in 1..=8 {
            a.push(tick, hash(tick));
            b.push(tick, hash(tick));
        }
        assert_eq!(a.first_mismatch(&b), None);
        assert_eq!(first_hash_mismatch(&a.to_vec(), &b.to_vec()), None);
    }

    #[test]
    fn first_mismatch_reports_tick_kind_and_hashes() {
        let mut a = TickJournal::new(16);
        let mut b = TickJournal::new(16);
        for tick in 1..=8 {
            a.push(tick, hash(tick));
            b.push(tick, if tick == 5 { hash(999) } else { hash(tick) });
        }
        let mismatch = a.first_mismatch(&b).expect("hash mismatch");
        assert_eq!(mismatch.tick, 5);
        assert_eq!(mismatch.kind, HashMismatchKind::Hash);
        assert_eq!(mismatch.a, Some(hash(5)));
        assert_eq!(mismatch.b, Some(hash(999)));
        assert!(mismatch.to_string().contains("tick 5: hash A="));

        // Even if later ticks match again, the first bad tick stays first.
        b.push(9, hash(9));
        assert_eq!(a.first_mismatch(&b).unwrap().tick, 5);
    }

    #[test]
    fn missing_ticks_are_reported_by_side() {
        let mut a = TickJournal::new(16);
        let mut b = TickJournal::new(16);
        a.push(1, hash(1));
        a.push(2, hash(2));
        b.push(1, hash(1));
        let mismatch = a.first_mismatch(&b).expect("missing tick");
        assert_eq!(mismatch.tick, 2);
        assert_eq!(mismatch.kind, HashMismatchKind::MissingInB);
        assert_eq!(mismatch.b, None);

        let mismatch = b.first_mismatch(&a).expect("missing tick reversed");
        assert_eq!(mismatch.tick, 2);
        assert_eq!(mismatch.kind, HashMismatchKind::MissingInA);
        assert_eq!(mismatch.a, None);
    }

    #[test]
    fn ring_windows_compare_on_the_union() {
        // Run A kept ticks 6..=10, run B kept 1..=8: tick 1 is missing in A.
        let mut a = TickJournal::new(5);
        let mut b = TickJournal::new(8);
        for tick in 6..=10 {
            a.push(tick, hash(tick));
        }
        for tick in 1..=8 {
            b.push(tick, hash(tick));
        }
        let mismatch = a.first_mismatch(&b).expect("window mismatch");
        assert_eq!(mismatch.tick, 1);
        assert_eq!(mismatch.kind, HashMismatchKind::MissingInA);
    }
}
