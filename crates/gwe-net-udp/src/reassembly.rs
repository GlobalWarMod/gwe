//! Fragment reassembly: reassembles fragmented messages per peer with TTL, count and byte
//! limits.
//!
//! The table is bounded by [`TransportConfig::max_reassemblies`] (count) and
//! [`TransportConfig::max_reassembly_bytes`] (sum of stored fragment bytes). When a new message
//! would exceed either limit, the oldest incomplete assembly is evicted (its bytes are released
//! and the eviction is counted so the peer can account it as dropped); this keeps fragmented
//! traffic flowing instead of letting one peer block reassembly for a whole TTL period.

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
    /// The fragment (or the assembly) violates the configured limits.
    Rejected,
}

#[derive(Clone, Debug)]
struct Assembly {
    frag_count: u16,
    pieces: Vec<Option<Vec<u8>>>,
    received: u16,
    bytes: usize,
    created_ms: u64,
}

impl Assembly {
    fn new(frag_count: u16, created_ms: u64) -> Self {
        Self {
            frag_count,
            pieces: vec![None; frag_count as usize],
            received: 0,
            bytes: 0,
            created_ms,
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

/// Per-peer reassembly table. Incomplete assemblies expire after
/// [`TransportConfig::reassembly_ttl_ms`]; no more than
/// [`TransportConfig::max_reassemblies`] assemblies and
/// [`TransportConfig::max_reassembly_bytes`] bytes may be buffered at once (the oldest assembly is
/// evicted first when a new one does not fit).
#[derive(Clone, Debug)]
pub struct Reassemblies {
    entries: BTreeMap<(u8, u32), Assembly>,
    ttl_ms: u64,
    max_entries: usize,
    max_bytes: usize,
    max_fragments: usize,
    total_bytes: usize,
    evicted: u64,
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
            evicted: 0,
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

    /// Total bytes buffered by incomplete assemblies.
    #[cfg(test)]
    pub fn bytes(&self) -> usize {
        self.total_bytes
    }

    /// Number of assemblies evicted because of the count/byte budget since the last call,
    /// resetting the counter. The caller accounts them as dropped.
    pub fn take_evicted(&mut self) -> u64 {
        std::mem::take(&mut self.evicted)
    }

    /// Removes the oldest incomplete assembly, if any, and returns its byte count.
    fn evict_oldest(&mut self) -> Option<usize> {
        let oldest = self
            .entries
            .iter()
            .min_by_key(|(_, assembly)| assembly.created_ms)
            .map(|(key, _)| *key)?;
        let removed = self.entries.remove(&oldest)?;
        self.total_bytes = self.total_bytes.saturating_sub(removed.bytes);
        self.evicted += 1;
        Some(removed.bytes)
    }

    /// Feeds one fragment. The key is `(channel, message_id)`; fragments of one message must carry
    /// the same `frag_count`.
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
        if payload.len() > MAX_FRAGMENT_PAYLOAD || payload.len() > self.max_bytes {
            return ReassemblyOutcome::Rejected;
        }
        let key = (channel.as_u8(), message_id);
        if !self.entries.contains_key(&key) {
            // Make room: evict the oldest incomplete assemblies until both budgets fit.
            while self.entries.len() >= self.max_entries
                || self.total_bytes.saturating_add(payload.len()) > self.max_bytes
            {
                if self.evict_oldest().is_none() {
                    return ReassemblyOutcome::Rejected;
                }
            }
            self.entries.insert(key, Assembly::new(frag_count, now_ms));
        }
        let payload_len = payload.len();
        let complete = {
            let Some(assembly) = self.entries.get_mut(&key) else {
                return ReassemblyOutcome::Rejected;
            };
            if assembly.frag_count != frag_count {
                return ReassemblyOutcome::Rejected;
            }
            if !assembly.insert(frag_index, payload) {
                return ReassemblyOutcome::Duplicate;
            }
            self.total_bytes += payload_len;
            assembly.is_complete()
        };
        if complete {
            let Some(assembly) = self.entries.remove(&key) else {
                return ReassemblyOutcome::Rejected;
            };
            self.total_bytes = self.total_bytes.saturating_sub(assembly.bytes);
            ReassemblyOutcome::Complete(assembly.assemble())
        } else {
            ReassemblyOutcome::Partial
        }
    }

    /// Drops every assembly older than the TTL. Returns the number of dropped assemblies.
    pub fn expire(&mut self, now_ms: u64) -> usize {
        let ttl = self.ttl_ms;
        let before = self.entries.len();
        self.entries
            .retain(|_, assembly| now_ms.saturating_sub(assembly.created_ms) <= ttl);
        let removed = before - self.entries.len();
        if removed > 0 {
            self.total_bytes = self.entries.values().map(|entry| entry.bytes).sum();
        }
        removed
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
        assert_eq!(
            table.insert(Channel::ReliableOrdered, 7, 1, 3, b"b".to_vec(), 0),
            ReassemblyOutcome::Rejected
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
        // Limit of concurrent assemblies: the oldest (the only) assembly is evicted, not rejected.
        assert_eq!(
            table.insert(Channel::ReliableOrdered, 10, 0, 2, b"a".to_vec(), 0),
            ReassemblyOutcome::Partial
        );
        assert_eq!(table.len(), 2);
        assert_eq!(
            table.insert(Channel::ReliableOrdered, 11, 0, 2, b"a".to_vec(), 0),
            ReassemblyOutcome::Partial
        );
        assert_eq!(table.len(), 2);
        assert_eq!(table.take_evicted(), 1);
        assert_eq!(table.take_evicted(), 0);
    }

    #[test]
    fn byte_budget_evicts_the_oldest_assembly() {
        let mut table = table(8, 4, 1000);
        table.max_bytes = 10;
        assert_eq!(
            table.insert(Channel::ReliableUnordered, 1, 0, 2, b"aaaaaa".to_vec(), 10),
            ReassemblyOutcome::Partial
        );
        assert_eq!(table.bytes(), 6);
        // 6 + 6 > 10 → the oldest assembly (message 1) is evicted, message 2 fits.
        assert_eq!(
            table.insert(Channel::ReliableUnordered, 2, 0, 2, b"bbbbbb".to_vec(), 20),
            ReassemblyOutcome::Partial
        );
        assert_eq!(table.take_evicted(), 1);
        assert_eq!(table.len(), 1);
        assert_eq!(table.bytes(), 6);
        // Evicted message 1 can no longer complete: its second fragment starts a new assembly.
        assert_eq!(
            table.insert(Channel::ReliableUnordered, 1, 1, 2, b"zz".to_vec(), 30),
            ReassemblyOutcome::Partial
        );
        assert_eq!(table.len(), 2);
        assert_eq!(table.bytes(), 8);
        // Completing message 2 now completes and releases its bytes.
        assert_eq!(
            table.insert(Channel::ReliableUnordered, 2, 1, 2, b"bb".to_vec(), 31),
            ReassemblyOutcome::Complete(b"bbbbbbbb".to_vec())
        );
        assert_eq!(table.len(), 1);
        assert_eq!(table.bytes(), 2);
        // The partially re-created message 1 has only fragment 1.
        assert_eq!(table.take_evicted(), 0);
    }

    #[test]
    fn ttl_expires_incomplete_assemblies() {
        let mut table = table(4, 4, 100);
        assert_eq!(
            table.insert(Channel::ReliableOrdered, 1, 0, 2, b"a".to_vec(), 10),
            ReassemblyOutcome::Partial
        );
        assert_eq!(
            table.insert(Channel::ReliableOrdered, 2, 0, 2, b"b".to_vec(), 90),
            ReassemblyOutcome::Partial
        );
        assert_eq!(table.expire(120), 1);
        assert_eq!(table.len(), 1);
        assert_eq!(table.bytes(), 1);
        assert_eq!(table.expire(121), 0);
    }
}
