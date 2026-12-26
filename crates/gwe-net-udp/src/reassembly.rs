//! Fragment reassembly: reassembles fragmented messages per peer with TTL, count and byte
//! limits.
//!
//! Plan 66 T4: reassembling a fragment and delivering a whole message are different guarantees.
//! A datagram-level acknowledgement only proves that one fragment arrived, so a fragment that
//! was confirmed (or is part of a reliable message) must not disappear with its incomplete
//! assembly. The table therefore:
//!
//! * **reserves** the worst-case size of a message (`frag_count * MAX_FRAGMENT_PAYLOAD`) at
//!   admission; the sum of reservations never exceeds [`TransportConfig::max_reassembly_bytes`]
//!   and the assembly's actual payload can never grow past its own reservation (the bytes are
//!   re-checked before every unique fragment), so already-open assemblies cannot outgrow the
//!   memory budget;
//! * **pins** assemblies of reliable channels (`ReliableOrdered`, `ReliableUnordered`) until
//!   they complete, time out or the peer leaves: they are never evicted to make room, and a
//!   timeout of an authoritative assembly is reported ([`Expired::reliable`]) so the caller can
//!   raise an explicit channel error instead of losing confirmed fragments;
//! * **evicts** only incomplete assemblies of unreliable channels (best effort, oldest first);
//! * **releases** the reservation and the stored bytes on completion, eviction, expiry and
//!   (through `Drop` of the peer state) when the peer leaves.
//!
//! When a reliable message cannot be admitted or continued within the budget, [`insert`]
//! returns [`ReassemblyOutcome::OverBudget`] and the caller reports an explicit channel error
//! (the session reconnects) rather than silently stalling the ordered stream.
//!
//! [`insert`]: Reassemblies::insert

use std::collections::BTreeMap;

use gwe_net::Channel;

use crate::config::{TransportConfig, MAX_FRAGMENT_PAYLOAD};

/// Result of feeding one fragment into [`Reassemblies::insert`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReassemblyOutcome {
    /// The last missing fragment arrived; the complete message payload is returned.
    Complete(Vec<u8>),
    /// The fragment was stored, more fragments are needed.
    Partial,
    /// The fragment duplicates one already stored.
    Duplicate,
    /// The fragment is malformed or conflicts with the open assembly: it cannot be used.
    Rejected,
    /// A reliable message cannot be admitted or continued within the memory budget. Its
    /// confirmed fragments must not be dropped silently, so the caller reports an explicit
    /// channel error instead.
    OverBudget,
}

/// Result of [`Reassemblies::expire`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Expired {
    /// Incomplete assemblies of unreliable channels dropped silently.
    pub dropped: usize,
    /// `true` when at least one authoritative (reliable) assembly timed out: its confirmed
    /// fragments can no longer be completed, so the caller reports an explicit channel error.
    pub reliable: bool,
}

#[derive(Clone, Debug)]
struct Assembly {
    frag_count: u16,
    pieces: Vec<Option<Vec<u8>>>,
    received: u16,
    /// Stored fragment payload bytes.
    bytes: usize,
    /// Worst-case size reserved at admission (`frag_count * MAX_FRAGMENT_PAYLOAD`).
    reserved: usize,
    /// Authoritative (reliable channel): pinned until completion/expiry of its channel.
    reliable: bool,
    /// Arrival time of the most recent unique fragment (progress-based TTL).
    last_ms: u64,
}

impl Assembly {
    fn new(frag_count: u16, reserved: usize, reliable: bool, now_ms: u64) -> Self {
        Self {
            frag_count,
            pieces: vec![None; frag_count as usize],
            received: 0,
            bytes: 0,
            reserved,
            reliable,
            last_ms: now_ms,
        }
    }

    /// Stores one fragment; returns `false` when the index is out of range or already present.
    fn insert(&mut self, frag_index: u16, payload: Vec<u8>) -> bool {
        if frag_index >= self.frag_count {
            return false;
        }
        let slot = &mut self.pieces[frag_index as usize];
        if slot.is_some() {
            return false;
        }
        self.bytes += payload.len();
        self.received += 1;
        *slot = Some(payload);
        true
    }

    fn is_complete(&self) -> bool {
        self.received == self.frag_count
    }

    fn assemble(self) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.bytes);
        for piece in self.pieces.into_iter().flatten() {
            out.extend_from_slice(&piece);
        }
        out
    }
}

/// Per-peer reassembly table.
///
/// Incomplete assemblies expire after [`TransportConfig::reassembly_ttl_ms`] without a new
/// unique fragment; no more than [`TransportConfig::max_reassemblies`] assemblies and
/// [`TransportConfig::max_reassembly_bytes`] bytes of reservations may be held at once. See the
/// module documentation for the reservation/pinning rules.
#[derive(Clone, Debug)]
pub struct Reassemblies {
    entries: BTreeMap<(u8, u32), Assembly>,
    ttl_ms: u64,
    max_entries: usize,
    max_bytes: usize,
    max_fragments: usize,
    /// Actual stored payload bytes over all assemblies.
    total_bytes: usize,
    /// Sum of the worst-case reservations over all assemblies.
    reserved_bytes: usize,
    evicted: u64,
    expired_reliable: u64,
}

impl Reassemblies {
    /// Fresh table with the limits of `config`.
    pub fn new(config: &TransportConfig) -> Self {
        Self {
            entries: BTreeMap::new(),
            ttl_ms: config.reassembly_ttl_ms,
            max_entries: config.max_reassemblies.max(1),
            max_bytes: config.max_reassembly_bytes.max(MAX_FRAGMENT_PAYLOAD),
            max_fragments: config.max_fragments_clamped(),
            total_bytes: 0,
            reserved_bytes: 0,
            evicted: 0,
            expired_reliable: 0,
        }
    }

    /// Number of assemblies in progress.
    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// `true` when no assembly is in progress.
    #[cfg(test)]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Total payload bytes currently stored by incomplete assemblies.
    #[cfg(test)]
    pub fn bytes(&self) -> usize {
        self.total_bytes
    }

    /// Total worst-case bytes currently reserved by incomplete assemblies.
    #[cfg(test)]
    pub fn reserved(&self) -> usize {
        self.reserved_bytes
    }

    /// Number of assemblies evicted because of the count/byte budget since the last call,
    /// resetting the counter. The caller accounts them as dropped.
    pub fn take_evicted(&mut self) -> u64 {
        std::mem::take(&mut self.evicted)
    }

    /// Number of reliable assemblies that timed out since the last call, resetting the counter.
    #[cfg(test)]
    pub fn take_expired_reliable(&mut self) -> u64 {
        std::mem::take(&mut self.expired_reliable)
    }

    /// Releases an assembly's reservation and stored bytes.
    fn release(&mut self, assembly: &Assembly) {
        self.reserved_bytes = self.reserved_bytes.saturating_sub(assembly.reserved);
        self.total_bytes = self.total_bytes.saturating_sub(assembly.bytes);
    }

    /// Removes the oldest incomplete assembly of an unreliable channel, if any, and returns its
    /// byte count. Reliable assemblies are pinned and never evicted.
    fn evict_oldest_unreliable(&mut self) -> Option<usize> {
        let oldest = self
            .entries
            .iter()
            .filter(|(_, assembly)| !assembly.reliable)
            .min_by_key(|(_, assembly)| assembly.last_ms)
            .map(|(key, _)| *key)?;
        let removed = self.entries.remove(&oldest)?;
        self.release(&removed);
        self.evicted += 1;
        Some(removed.bytes)
    }

    /// Feeds one fragment. The key is `(channel, message_id)`; fragments of one message must carry
    /// the same `frag_count`.
    ///
    /// The outcome is either `Complete`, `Partial`, `Duplicate`, `Rejected` (malformed or
    /// conflicting fragment) or `OverBudget` (a reliable message cannot be admitted within the
    /// reservation budget).
    pub fn insert(
        &mut self,
        channel: Channel,
        message_id: u32,
        frag_index: u16,
        frag_count: u16,
        payload: Vec<u8>,
        now_ms: u64,
    ) -> ReassemblyOutcome {
        if frag_count == 0 || frag_count as usize > self.max_fragments || frag_index >= frag_count {
            return ReassemblyOutcome::Rejected;
        }
        if payload.len() > MAX_FRAGMENT_PAYLOAD {
            return ReassemblyOutcome::Rejected;
        }
        let key = (channel.as_u8(), message_id);
        let reliable = channel.is_reliable();
        if !self.entries.contains_key(&key) {
            // Reserve the worst-case size of the whole message at admission.
            let reserve = frag_count as usize * MAX_FRAGMENT_PAYLOAD;
            if reserve > self.max_bytes || payload.len() > reserve {
                return if reliable {
                    ReassemblyOutcome::OverBudget
                } else {
                    ReassemblyOutcome::Rejected
                };
            }
            // Make room by evicting incomplete unreliable assemblies (oldest first); reliable
            // assemblies are pinned, so if the budget is held by them the new message cannot be
            // admitted.
            while self.entries.len() >= self.max_entries
                || self.reserved_bytes.saturating_add(reserve) > self.max_bytes
            {
                if self.evict_oldest_unreliable().is_none() {
                    return if reliable {
                        ReassemblyOutcome::OverBudget
                    } else {
                        ReassemblyOutcome::Rejected
                    };
                }
            }
            self.entries.insert(
                key,
                Assembly::new(frag_count, reserve, reliable, now_ms),
            );
            self.reserved_bytes += reserve;
        }
        let payload_len = payload.len();
        let complete = {
            let Some(assembly) = self.entries.get_mut(&key) else {
                return ReassemblyOutcome::Rejected;
            };
            if assembly.frag_count != frag_count {
                return if assembly.reliable {
                    ReassemblyOutcome::OverBudget
                } else {
                    ReassemblyOutcome::Rejected
                };
            }
            // Re-check the bytes before every unique fragment: the reservation taken at
            // admission bounds the growth, so the table budget can never be exceeded.
            if assembly.bytes.saturating_add(payload_len) > assembly.reserved
                || self.total_bytes.saturating_add(payload_len) > self.max_bytes
            {
                return ReassemblyOutcome::OverBudget;
            }
            if !assembly.insert(frag_index, payload) {
                return ReassemblyOutcome::Duplicate;
            }
            assembly.last_ms = now_ms;
            assembly.is_complete()
        };
        self.total_bytes += payload_len;
        if complete {
            let Some(assembly) = self.entries.remove(&key) else {
                return ReassemblyOutcome::Rejected;
            };
            self.release(&assembly);
            ReassemblyOutcome::Complete(assembly.assemble())
        } else {
            ReassemblyOutcome::Partial
        }
    }

    /// Drops every incomplete assembly that made no progress for longer than the TTL. Reliable
    /// assemblies report [`Expired::reliable`] because confirmed fragments cannot be completed
    /// any more; unreliable ones are counted in [`Expired::dropped`]. All reservations and bytes
    /// are released.
    pub fn expire(&mut self, now_ms: u64) -> Expired {
        let ttl = self.ttl_ms;
        let mut expired: Vec<(u8, u32)> = Vec::new();
        for (key, assembly) in &self.entries {
            if now_ms.saturating_sub(assembly.last_ms) > ttl {
                expired.push(*key);
            }
        }
        let mut out = Expired::default();
        for key in expired {
            let Some(assembly) = self.entries.remove(&key) else {
                continue;
            };
            self.release(&assembly);
            if assembly.reliable {
                self.expired_reliable += 1;
                out.reliable = true;
            } else {
                out.dropped += 1;
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn table(max_reassemblies: usize, max_fragments: usize, ttl_ms: u64) -> Reassemblies {
        let config = TransportConfig::new()
            .with_max_fragments(max_fragments)
            .with_timeouts(100, 100, 5000);
        let mut table = Reassemblies::new(&config);
        table.max_entries = max_reassemblies;
        table.ttl_ms = ttl_ms;
        table
    }

    #[test]
    fn fragments_reassemble_in_order_and_out_of_order() {
        let mut table = table(4, 8, 1000);
        assert_eq!(
            table.insert(Channel::ReliableOrdered, 1, 0, 3, b"aa".to_vec(), 0),
            ReassemblyOutcome::Partial
        );
        assert_eq!(
            table.insert(Channel::ReliableOrdered, 1, 2, 3, b"cc".to_vec(), 5),
            ReassemblyOutcome::Partial
        );
        assert_eq!(table.len(), 1);
        assert_eq!(table.bytes(), 4);
        assert_eq!(
            table.insert(Channel::ReliableOrdered, 1, 1, 3, b"bb".to_vec(), 6),
            ReassemblyOutcome::Complete(b"aabbcc".to_vec())
        );
        assert!(table.is_empty());
        assert_eq!(table.bytes(), 0);
        assert_eq!(table.reserved(), 0, "completion returns the reservation");

        // Different channels with the same message id stay separate.
        assert_eq!(
            table.insert(Channel::ReliableUnordered, 1, 0, 2, b"x".to_vec(), 0),
            ReassemblyOutcome::Partial
        );
        assert_eq!(
            table.insert(Channel::ReliableOrdered, 1, 0, 2, b"y".to_vec(), 0),
            ReassemblyOutcome::Partial
        );
        assert_eq!(table.len(), 2);
        assert_eq!(
            table.insert(Channel::ReliableUnordered, 1, 1, 2, b"z".to_vec(), 1),
            ReassemblyOutcome::Complete(b"xz".to_vec())
        );
        assert_eq!(table.bytes(), 1);
    }

    #[test]
    fn duplicate_fragments_and_mismatches_are_rejected() {
        let mut table = table(2, 4, 1000);
        assert_eq!(
            table.insert(Channel::ReliableOrdered, 7, 0, 2, b"a".to_vec(), 0),
            ReassemblyOutcome::Partial
        );
        assert_eq!(
            table.insert(Channel::ReliableOrdered, 7, 0, 2, b"a".to_vec(), 0),
            ReassemblyOutcome::Duplicate
        );
        // A conflicting fragment count for an open reliable assembly is a protocol error.
        assert_eq!(
            table.insert(Channel::ReliableOrdered, 7, 1, 3, b"b".to_vec(), 0),
            ReassemblyOutcome::OverBudget
        );
        // Out-of-range indices and counts.
        assert_eq!(
            table.insert(Channel::ReliableOrdered, 8, 0, 0, b"a".to_vec(), 0),
            ReassemblyOutcome::Rejected
        );
        assert_eq!(
            table.insert(Channel::ReliableOrdered, 8, 2, 2, b"a".to_vec(), 0),
            ReassemblyOutcome::Rejected
        );
        assert_eq!(
            table.insert(Channel::ReliableOrdered, 8, 0, 5, b"a".to_vec(), 0),
            ReassemblyOutcome::Rejected
        );
        // Oversized fragment payload.
        assert_eq!(
            table.insert(
                Channel::ReliableOrdered,
                9,
                0,
                2,
                vec![0u8; MAX_FRAGMENT_PAYLOAD + 1],
                0
            ),
            ReassemblyOutcome::Rejected
        );
    }

    #[test]
    fn unreliable_assemblies_are_evicted_oldest_first() {
        // Unreliable channels are best effort: their incomplete assemblies are evictable.
        let mut table = table(2, 4, 1000);
        assert_eq!(
            table.insert(Channel::Unreliable, 1, 0, 2, b"a".to_vec(), 0),
            ReassemblyOutcome::Partial
        );
        assert_eq!(
            table.insert(Channel::Unreliable, 2, 0, 2, b"b".to_vec(), 5),
            ReassemblyOutcome::Partial
        );
        assert_eq!(table.len(), 2);
        // Count limit: message 1 (oldest) is evicted for message 3.
        assert_eq!(
            table.insert(Channel::Unreliable, 3, 0, 2, b"c".to_vec(), 10),
            ReassemblyOutcome::Partial
        );
        assert_eq!(table.len(), 2);
        assert_eq!(table.take_evicted(), 1);
        assert_eq!(table.take_evicted(), 0);
        // The evicted message can start over from its remaining fragment.
        assert_eq!(
            table.insert(Channel::Unreliable, 1, 1, 2, b"A".to_vec(), 11),
            ReassemblyOutcome::Partial
        );
        assert_eq!(table.take_evicted(), 1, "message 2 (oldest) was evicted");
    }

    #[test]
    fn reliable_assemblies_are_pinned_until_they_complete() {
        let mut table = table(2, 4, 1000);
        assert_eq!(
            table.insert(Channel::ReliableOrdered, 1, 0, 2, b"a".to_vec(), 0),
            ReassemblyOutcome::Partial
        );
        assert_eq!(
            table.insert(Channel::ReliableUnordered, 2, 0, 2, b"b".to_vec(), 1),
            ReassemblyOutcome::Partial
        );
        // The table is full of authoritative assemblies: a third reliable message is an explicit
        // error instead of silently dropping confirmed fragments.
        assert_eq!(
            table.insert(Channel::ReliableOrdered, 3, 0, 2, b"c".to_vec(), 2),
            ReassemblyOutcome::OverBudget
        );
        assert_eq!(table.len(), 2);
        assert_eq!(table.take_evicted(), 0);
        // An unreliable fragment cannot evict them either.
        assert_eq!(
            table.insert(Channel::Unreliable, 4, 0, 2, b"d".to_vec(), 3),
            ReassemblyOutcome::Rejected
        );
        // Both pinned assemblies still complete intact.
        assert_eq!(
            table.insert(Channel::ReliableOrdered, 1, 1, 2, b"A".to_vec(), 4),
            ReassemblyOutcome::Complete(b"aA".to_vec())
        );
        assert_eq!(table.len(), 1);
        assert_eq!(
            table.insert(Channel::ReliableOrdered, 3, 0, 2, b"c".to_vec(), 5),
            ReassemblyOutcome::Partial
        );
        assert_eq!(
            table.insert(Channel::ReliableUnordered, 2, 1, 2, b"B".to_vec(), 6),
            ReassemblyOutcome::Complete(b"bB".to_vec())
        );
    }

    #[test]
    fn byte_budget_is_reserved_at_admission_and_released() {
        let mut table = table(8, 4, 1000);
        // Each 2-fragment message reserves 2 * 1170 = 2340 bytes.
        table.max_bytes = 2 * 2 * 1170;
        assert_eq!(
            table.insert(Channel::ReliableUnordered, 1, 0, 2, b"aaaaaa".to_vec(), 10),
            ReassemblyOutcome::Partial
        );
        assert_eq!(table.bytes(), 6);
        assert_eq!(table.reserved(), 2340);
        assert_eq!(
            table.insert(Channel::ReliableUnordered, 2, 0, 2, b"bbbbbb".to_vec(), 20),
            ReassemblyOutcome::Partial
        );
        assert_eq!(table.reserved(), 2 * 2340);
        // Third reliable message exceeds the byte budget: explicit error, nothing evicted.
        assert_eq!(
            table.insert(Channel::ReliableUnordered, 3, 0, 2, b"cccccc".to_vec(), 30),
            ReassemblyOutcome::OverBudget
        );
        assert_eq!(table.len(), 2);
        assert_eq!(table.take_evicted(), 0);
        // Completion releases both the payload bytes and the reservation.
        assert_eq!(
            table.insert(Channel::ReliableUnordered, 2, 1, 2, b"bb".to_vec(), 31),
            ReassemblyOutcome::Complete(b"bbbbbbbb".to_vec())
        );
        assert_eq!(table.len(), 1);
        assert_eq!(table.bytes(), 6);
        assert_eq!(table.reserved(), 2340);
        // The freed reservation admits message 3 now.
        assert_eq!(
            table.insert(Channel::ReliableUnordered, 3, 0, 2, b"cc".to_vec(), 32),
            ReassemblyOutcome::Partial
        );
        assert_eq!(table.reserved(), 2 * 2340);
    }

    #[test]
    fn unreliable_byte_budget_evicts_the_oldest_assembly() {
        let mut table = table(8, 4, 1000);
        table.max_bytes = 2 * 1170;
        assert_eq!(
            table.insert(Channel::Unreliable, 1, 0, 2, b"aaaaaa".to_vec(), 10),
            ReassemblyOutcome::Partial
        );
        // 2 * 1170 + 2 * 1170 > budget: the oldest unreliable assembly (message 1) is evicted.
        assert_eq!(
            table.insert(Channel::Unreliable, 2, 0, 2, b"bbbbbb".to_vec(), 20),
            ReassemblyOutcome::Partial
        );
        assert_eq!(table.take_evicted(), 1);
        assert_eq!(table.len(), 1);
        assert_eq!(table.bytes(), 6);
        assert_eq!(table.reserved(), 2 * 1170);
        // The surviving assembly completes and releases its bytes and reservation.
        assert_eq!(
            table.insert(Channel::Unreliable, 2, 1, 2, b"bb".to_vec(), 30),
            ReassemblyOutcome::Complete(b"bbbbbbbb".to_vec())
        );
        assert_eq!(table.len(), 0);
        assert_eq!(table.bytes(), 0);
        assert_eq!(table.reserved(), 0);
    }

    #[test]
    fn ttl_expires_incomplete_assemblies_by_progress() {
        // Unreliable assembly: expires silently after the TTL and releases its reservation.
        {
            let mut table = table(4, 4, 100);
            assert_eq!(
                table.insert(Channel::Unreliable, 1, 0, 2, b"a".to_vec(), 10),
                ReassemblyOutcome::Partial
            );
            let expired = table.expire(110);
            assert_eq!(expired, Expired::default(), "exactly at the TTL: still alive");
            let expired = table.expire(111);
            assert_eq!(expired.dropped, 1);
            assert!(!expired.reliable);
            assert_eq!(table.len(), 0);
            assert_eq!(table.bytes(), 0);
            assert_eq!(table.reserved(), 0);
        }
        // Reliable assembly: confirmed fragments are not dropped silently; expiry is reported.
        {
            let mut table = table(4, 4, 100);
            assert_eq!(
                table.insert(Channel::ReliableOrdered, 2, 0, 2, b"b".to_vec(), 10),
                ReassemblyOutcome::Partial
            );
            let expired = table.expire(111);
            assert!(
                expired.reliable,
                "confirmed fragments of a reliable message must not be dropped silently"
            );
            assert_eq!(table.take_expired_reliable(), 1);
            assert_eq!(table.len(), 0);
            assert_eq!(table.reserved(), 0);
        }
        // Progress-based TTL: fragment at 10, next at 80 → expiry at 181, not at 111.
        {
            let mut table = table(4, 4, 100);
            assert_eq!(
                table.insert(Channel::ReliableOrdered, 3, 0, 3, b"a".to_vec(), 10),
                ReassemblyOutcome::Partial
            );
            assert_eq!(
                table.insert(Channel::ReliableOrdered, 3, 1, 3, b"b".to_vec(), 80),
                ReassemblyOutcome::Partial
            );
            assert_eq!(table.expire(170), Expired::default());
            assert_eq!(
                table.insert(Channel::ReliableOrdered, 3, 2, 3, b"c".to_vec(), 170),
                ReassemblyOutcome::Complete(b"abc".to_vec())
            );
            assert_eq!(table.len(), 0);
        }
    }

    #[test]
    fn concurrent_assemblies_never_exceed_the_memory_budget() {
        // Default limits: 16 assemblies, 512 KiB, 32 fragments, 1170-byte fragment payloads.
        let config = TransportConfig::new();
        let mut table = Reassemblies::new(&config);
        let max_bytes = config.max_reassembly_bytes;
        assert_eq!(max_bytes, 512 * 1024);
        let frag_count = 32u16;
        let payload = vec![0xABu8; MAX_FRAGMENT_PAYLOAD];
        let per_message = frag_count as usize * MAX_FRAGMENT_PAYLOAD;
        assert_eq!(per_message, 37_440);
        let admitted = max_bytes / per_message;
        assert_eq!(admitted, 14, "14 * 37 440 = 524 160 <= 524 288");

        let mut peak_bytes = 0usize;
        let mut peak_reserved = 0usize;
        // Interleave the fragments of 14 messages: every assembly grows round by round.
        for frag_index in 0..(frag_count - 1) {
            for message_id in 0..admitted as u32 {
                assert_eq!(
                    table.insert(
                        Channel::ReliableOrdered,
                        message_id,
                        frag_index,
                        frag_count,
                        payload.clone(),
                        1
                    ),
                    ReassemblyOutcome::Partial
                );
                peak_bytes = peak_bytes.max(table.bytes());
                peak_reserved = peak_reserved.max(table.reserved());
                assert!(
                    table.bytes() <= max_bytes && table.reserved() <= max_bytes,
                    "budget exceeded: bytes {} reserved {} max {max_bytes}",
                    table.bytes(),
                    table.reserved()
                );
            }
        }
        // The 15th full-size message does not fit the reservation budget.
        assert_eq!(
            table.insert(
                Channel::ReliableOrdered,
                admitted as u32,
                0,
                frag_count,
                payload.clone(),
                2
            ),
            ReassemblyOutcome::OverBudget
        );
        // Finish one message of each run: completion returns its bytes and reservation.
        for message_id in 0..admitted as u32 {
            let outcome = table.insert(
                Channel::ReliableOrdered,
                message_id,
                frag_count - 1,
                frag_count,
                payload.clone(),
                3,
            );
            assert!(matches!(outcome, ReassemblyOutcome::Complete(_)));
        }
        assert_eq!(table.len(), 0);
        assert_eq!(table.bytes(), 0);
        assert_eq!(table.reserved(), 0);
        println!(
            "14 concurrent 32-fragment assemblies: peak payload bytes={peak_bytes}, \
             peak reserved={peak_reserved}, budget={max_bytes}"
        );
        assert!(
            peak_bytes <= max_bytes && peak_reserved <= max_bytes,
            "peak memory {peak_bytes}/{peak_reserved} exceeded the budget {max_bytes}"
        );
    }
}
