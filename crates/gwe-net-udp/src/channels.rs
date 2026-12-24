//! Per-channel receive state: strict ordering (`ReliableOrdered`), dedup (`ReliableUnordered`),
//! staleness filter (`UnreliableSequenced`).
//!
//! Every channel numbers its outgoing messages with a per-channel `message_id` (0, 1, 2, ...).
//! The receive side of each channel applies its delivery guarantee to complete messages (fragments
//! are reassembled before the message reaches this module).

use std::collections::BTreeMap;

use gwe_net::Channel;

/// Width of the sliding dedup window of `ReliableUnordered` (messages).
pub const DEDUP_WINDOW: u32 = 256;

/// Result of pushing one complete message into a channel.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PushOutcome {
    /// The message was delivered (pushed to the output vector).
    Delivered,
    /// The message is waiting for an older one (`ReliableOrdered`) or was queued.
    Buffered,
    /// The message was already delivered: dropped.
    Duplicate,
    /// The message is older than the last delivered one (`UnreliableSequenced`): dropped.
    Stale,
    /// The reorder buffer is full: the peer violated the ordering window and must be dropped.
    Overflow,
}

/// Sliding 256-message dedup window for `ReliableUnordered`.
#[derive(Clone, Debug, Default)]
pub struct DedupWindow {
    newest: u32,
    seen: [u64; 4],
    initialized: bool,
}

impl DedupWindow {
    /// Empty window.
    pub fn new() -> Self {
        Self::default()
    }

    /// `true` when `message_id` was already marked (ids older than the window count as seen).
    pub fn contains(&self, message_id: u32) -> bool {
        if !self.initialized {
            return false;
        }
        let ahead = message_id.wrapping_sub(self.newest) as i32;
        if ahead > 0 {
            return false;
        }
        let age = (-ahead) as u32;
        if age >= DEDUP_WINDOW {
            return true;
        }
        self.seen[(age / 64) as usize] & (1u64 << (age % 64)) != 0
    }

    /// Marks `message_id` as seen. Returns `true` when it was new (`false` = duplicate).
    pub fn mark(&mut self, message_id: u32) -> bool {
        if !self.initialized {
            self.initialized = true;
            self.newest = message_id;
            self.seen = [1, 0, 0, 0];
            return true;
        }
        let ahead = message_id.wrapping_sub(self.newest) as i32;
        if ahead > 0 {
            self.shift_left(ahead as u32);
            self.newest = message_id;
            self.seen[0] |= 1;
            true
        } else {
            let age = (-ahead) as u32;
            if age >= DEDUP_WINDOW {
                return false;
            }
            let word = (age / 64) as usize;
            let mask = 1u64 << (age % 64);
            if self.seen[word] & mask != 0 {
                false
            } else {
                self.seen[word] |= mask;
                true
            }
        }
    }

    /// Moves every stored bit `shift` positions towards older ages.
    fn shift_left(&mut self, shift: u32) {
        if shift >= DEDUP_WINDOW {
            self.seen = [0; 4];
            return;
        }
        let word_shift = (shift / 64) as i32;
        let bit_shift = shift % 64;
        let mut out = [0u64; 4];
        for (index, slot) in out.iter_mut().enumerate() {
            let source = index as i32 - word_shift;
            if source < 0 {
                continue;
            }
            let mut value = self.seen[source as usize] << bit_shift;
            if bit_shift > 0 && source > 0 {
                value |= self.seen[(source - 1) as usize] >> (64 - bit_shift);
            }
            *slot = value;
        }
        self.seen = out;
    }
}

/// `true` when sequence number `candidate` is newer than `reference` (wrapping arithmetic).
pub fn seq_is_newer(candidate: u32, reference: u32) -> bool {
    let diff = candidate.wrapping_sub(reference) as i32;
    diff > 0
}

/// Receive side of one channel.
#[derive(Clone, Debug)]
pub struct ChannelRecv {
    channel: Channel,
    next_expected: u32,
    reorder: BTreeMap<u32, Vec<u8>>,
    dedup: DedupWindow,
    last_sequenced: Option<u32>,
}

impl ChannelRecv {
    /// Fresh receive state for `channel`.
    pub fn new(channel: Channel) -> Self {
        Self {
            channel,
            next_expected: 0,
            reorder: BTreeMap::new(),
            dedup: DedupWindow::new(),
            last_sequenced: None,
        }
    }

    /// Number of messages waiting in the reorder buffer.
    #[cfg(test)]
    pub fn buffered(&self) -> usize {
        self.reorder.len()
    }

    /// Next `message_id` expected by a `ReliableOrdered` channel.
    #[cfg(test)]
    pub fn next_expected(&self) -> u32 {
        self.next_expected
    }

    /// `true` when a complete message with `message_id` can no longer be delivered for the first
    /// time (already delivered, buffered or filtered out as stale), so reassembly work for it can
    /// be skipped. Always `false` for unreliable channels.
    pub fn is_duplicate(&self, message_id: u32) -> bool {
        match self.channel {
            Channel::ReliableOrdered => {
                if (message_id.wrapping_sub(self.next_expected) as i32) < 0 {
                    return true;
                }
                self.reorder.contains_key(&message_id)
            }
            Channel::ReliableUnordered => self.dedup.contains(message_id),
            Channel::Unreliable | Channel::UnreliableSequenced => false,
        }
    }

    /// Pushes a complete message; every message that becomes deliverable is appended to `out` in
    /// delivery order. `max_buffered` bounds the `ReliableOrdered` reorder buffer.
    pub fn push(
        &mut self,
        message_id: u32,
        payload: Vec<u8>,
        out: &mut Vec<Vec<u8>>,
        max_buffered: usize,
    ) -> PushOutcome {
        match self.channel {
            Channel::Unreliable => {
                out.push(payload);
                PushOutcome::Delivered
            }
            Channel::UnreliableSequenced => match self.last_sequenced {
                None => {
                    self.last_sequenced = Some(message_id);
                    out.push(payload);
                    PushOutcome::Delivered
                }
                Some(last) if seq_is_newer(message_id, last) => {
                    self.last_sequenced = Some(message_id);
                    out.push(payload);
                    PushOutcome::Delivered
                }
                Some(_) => PushOutcome::Stale,
            },
            Channel::ReliableUnordered => {
                if self.dedup.mark(message_id) {
                    out.push(payload);
                    PushOutcome::Delivered
                } else {
                    PushOutcome::Duplicate
                }
            }
            Channel::ReliableOrdered => {
                let ahead = message_id.wrapping_sub(self.next_expected) as i32;
                if ahead < 0 {
                    return PushOutcome::Duplicate;
                }
                if ahead == 0 {
                    out.push(payload);
                    self.next_expected = self.next_expected.wrapping_add(1);
                    while let Some(queued) = self.reorder.remove(&self.next_expected) {
                        out.push(queued);
                        self.next_expected = self.next_expected.wrapping_add(1);
                    }
                    return PushOutcome::Delivered;
                }
                if self.reorder.contains_key(&message_id) {
                    return PushOutcome::Duplicate;
                }
                if self.reorder.len() >= max_buffered.max(1) {
                    return PushOutcome::Overflow;
                }
                self.reorder.insert(message_id, payload);
                PushOutcome::Buffered
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn payload(tag: u8) -> Vec<u8> {
        vec![tag]
    }

    #[test]
    fn dedup_window_tracks_and_forgets() {
        let mut window = DedupWindow::new();
        assert!(!window.contains(0));
        assert!(window.mark(0));
        assert!(!window.mark(0));
        assert!(window.contains(0));
        for id in 1..=300u32 {
            assert!(window.mark(id), "id {id} must be new");
        }
        assert!(window.contains(300));
        assert!(window.contains(300 - (DEDUP_WINDOW - 1)));
        assert!(window.contains(10), "very old ids count as duplicates");
        assert!(!window.contains(301));
        // Re-marking a recent id is a duplicate; a jump past the window resets it.
        assert!(!window.mark(299));
        assert!(window.mark(300 + DEDUP_WINDOW + 5));
        assert!(window.contains(300 + DEDUP_WINDOW + 5));
        assert!(!window.contains(300 + DEDUP_WINDOW + 5 - 3));
        assert!(window.contains(299), "ids older than the window count as seen");
        assert!(!window.contains(300 + DEDUP_WINDOW + 6));
    }

    #[test]
    fn dedup_window_handles_bit_shifts_across_words() {
        let mut window = DedupWindow::new();
        assert!(window.mark(0));
        assert!(window.mark(63));
        assert!(window.mark(64));
        assert!(window.mark(130));
        assert!(window.contains(130));
        assert!(window.contains(64));
        assert!(window.contains(63));
        assert!(window.contains(0));
        assert!(!window.contains(1));
        assert!(!window.contains(129));
        // Slide the window by 100 entries: everything is still inside, across word boundaries.
        assert!(window.mark(230));
        assert!(window.contains(230));
        assert!(window.contains(130));
        assert!(window.contains(64));
        assert!(window.contains(63));
        assert!(window.contains(0));
        assert!(!window.contains(131));
        assert!(!window.contains(100));
        // Slide another 100 entries: only ids still inside the 256-entry window stay marked.
        assert!(window.mark(330));
        assert!(window.contains(330));
        assert!(window.contains(230));
        assert!(window.contains(130));
        assert!(!window.mark(130), "130 is still inside the window and marked");
        assert!(window.mark(140), "140 is inside the window and was never marked");
        assert!(!window.contains(329));
    }

    #[test]
    fn reliable_ordered_reorders_and_dedups() {
        let mut channel = ChannelRecv::new(Channel::ReliableOrdered);
        let mut out = Vec::new();
        assert_eq!(
            channel.push(1, payload(1), &mut out, 8),
            PushOutcome::Buffered
        );
        assert_eq!(
            channel.push(0, payload(0), &mut out, 8),
            PushOutcome::Delivered
        );
        assert_eq!(out, vec![payload(0), payload(1)]);
        assert_eq!(channel.next_expected(), 2);
        assert_eq!(channel.buffered(), 0);
        // Duplicates of already delivered messages.
        out.clear();
        assert_eq!(
            channel.push(1, payload(1), &mut out, 8),
            PushOutcome::Duplicate
        );
        assert_eq!(
            channel.push(0, payload(0), &mut out, 8),
            PushOutcome::Duplicate
        );
        assert!(out.is_empty());
        assert!(channel.is_duplicate(0));
        assert!(channel.is_duplicate(1));
        assert!(!channel.is_duplicate(2));
        // Duplicate of a buffered message is not buffered twice.
        assert_eq!(
            channel.push(5, payload(5), &mut out, 8),
            PushOutcome::Buffered
        );
        assert_eq!(
            channel.push(5, payload(5), &mut out, 8),
            PushOutcome::Duplicate
        );
        assert_eq!(channel.buffered(), 1);
        assert!(channel.is_duplicate(5));
    }

    #[test]
    fn reliable_ordered_overflow_is_reported() {
        let mut channel = ChannelRecv::new(Channel::ReliableOrdered);
        let mut out = Vec::new();
        for id in 1..=4u32 {
            assert_eq!(
                channel.push(id, payload(id as u8), &mut out, 4),
                PushOutcome::Buffered
            );
        }
        assert_eq!(
            channel.push(5, payload(5), &mut out, 4),
            PushOutcome::Overflow
        );
        assert!(out.is_empty());
    }

    #[test]
    fn reliable_unordered_dedups_without_ordering() {
        let mut channel = ChannelRecv::new(Channel::ReliableUnordered);
        let mut out = Vec::new();
        assert_eq!(
            channel.push(2, payload(2), &mut out, 8),
            PushOutcome::Delivered
        );
        assert_eq!(
            channel.push(0, payload(0), &mut out, 8),
            PushOutcome::Delivered
        );
        assert_eq!(
            channel.push(2, payload(2), &mut out, 8),
            PushOutcome::Duplicate
        );
        assert_eq!(
            channel.push(1, payload(1), &mut out, 8),
            PushOutcome::Delivered
        );
        assert_eq!(out, vec![payload(2), payload(0), payload(1)]);
        assert!(channel.is_duplicate(2));
        assert!(!channel.is_duplicate(3));
        assert!(channel.is_duplicate(0));
        assert!(!channel.is_duplicate(199));
        // Ids older than the dedup window count as duplicates.
        assert!(channel.is_duplicate(0));
        assert_eq!(
            channel.push(500, payload(7), &mut out, 8),
            PushOutcome::Delivered
        );
        assert!(!channel.is_duplicate(499));
        assert!(channel.is_duplicate(0), "old ids outside the window count as duplicates");
    }

    #[test]
    fn unreliable_passes_everything_and_sequenced_drops_stale() {
        let mut unreliable = ChannelRecv::new(Channel::Unreliable);
        let mut out = Vec::new();
        for id in [3u32, 1, 3, 2] {
            assert_eq!(
                unreliable.push(id, payload(id as u8), &mut out, 8),
                PushOutcome::Delivered
            );
        }
        assert_eq!(out.len(), 4);
        assert!(!unreliable.is_duplicate(3));

        let mut sequenced = ChannelRecv::new(Channel::UnreliableSequenced);
        let mut out = Vec::new();
        let sequence = [
            (5u32, PushOutcome::Delivered),
            (7, PushOutcome::Delivered),
            (6, PushOutcome::Stale),
            (7, PushOutcome::Stale),
            (8, PushOutcome::Delivered),
            (1, PushOutcome::Stale),
        ];
        for (id, expected) in sequence {
            let outcome = sequenced.push(id, payload(id as u8), &mut out, 8);
            assert_eq!(outcome, expected, "id {id}");
        }
        assert_eq!(out, vec![payload(5), payload(7), payload(8)]);
        assert!(!sequenced.is_duplicate(9));
    }

    #[test]
    fn sequence_wraparound_is_newer() {
        assert!(seq_is_newer(0, u32::MAX));
        assert!(seq_is_newer(1, 0));
        assert!(!seq_is_newer(0, 1));
        assert!(!seq_is_newer(5, 5));
        let mut sequenced = ChannelRecv::new(Channel::UnreliableSequenced);
        let mut out = Vec::new();
        assert_eq!(
            sequenced.push(u32::MAX, payload(0), &mut out, 8),
            PushOutcome::Delivered
        );
        assert_eq!(
            sequenced.push(0, payload(1), &mut out, 8),
            PushOutcome::Delivered
        );
        assert_eq!(
            sequenced.push(u32::MAX, payload(2), &mut out, 8),
            PushOutcome::Stale
        );
    }
}
