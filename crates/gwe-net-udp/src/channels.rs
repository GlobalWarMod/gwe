//! Per-channel receive state: strict ordering (`ReliableOrdered`), dedup (`ReliableUnordered`),
//! staleness filter (`UnreliableSequenced`).
//!
//! Every channel numbers its outgoing messages with a per-channel `message_id` (0, 1, 2, ...).
//! The receive side of each channel applies its delivery guarantee to complete messages (fragments
//! are reassembled before the message reaches this module).
//!
//! All sequence comparisons use **unsigned wrapping arithmetic**: an id is "newer" when
//! `id.wrapping_sub(reference)` lies in `1..0x8000_0000`, and "behind" when the difference is
//! `0..=0x8000_0000`. Distances of exactly half the `u32` range (`0x8000_0000`) are ambiguous
//! and are treated as old/duplicate (dropped); no signed negation is ever performed, so no input
//! can overflow.

use std::collections::BTreeMap;

use gwe_net::Channel;

/// Width of the sliding dedup window of `ReliableUnordered` (messages).
///
/// Plan 66 T5: the sender's reliable message window is aligned with this width — a sender never
/// has a message more than `DEDUP_WINDOW - 1` ids behind its newest assigned `message_id`
/// unless that message was acknowledged — so a message that is merely delayed (not lost) can
/// never fall out of the receiver's window before its retransmission arrives.
pub const DEDUP_WINDOW: u32 = 256;
/// Half of the `u32` range: distances at or beyond it are not "newer".
const HALF_RANGE: u32 = 0x8000_0000;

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
    /// The reorder buffer is full (message count or byte budget): the peer violated the ordering
    /// window and must be dropped.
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

    /// `true` when `message_id` was already marked (ids older than the window, and ids exactly
    /// half the `u32` range away, count as seen).
    pub fn contains(&self, message_id: u32) -> bool {
        if !self.initialized {
            return false;
        }
        let back = self.newest.wrapping_sub(message_id);
        if back > HALF_RANGE {
            // `message_id` is newer than `newest` (wrapping): not seen yet.
            return false;
        }
        if back >= DEDUP_WINDOW {
            // Older than the window (or ambiguous half-range distance): treat as duplicate.
            return true;
        }
        self.seen[(back / 64) as usize] & (1u64 << (back % 64)) != 0
    }

    /// Marks `message_id` as seen. Returns `true` when it was new (`false` = duplicate).
    pub fn mark(&mut self, message_id: u32) -> bool {
        if !self.initialized {
            self.initialized = true;
            self.newest = message_id;
            self.seen = [1, 0, 0, 0];
            return true;
        }
        let ahead = message_id.wrapping_sub(self.newest);
        if ahead > 0 && ahead < HALF_RANGE {
            self.shift_left(ahead);
            self.newest = message_id;
            self.seen[0] |= 1;
            return true;
        }
        // Same as, older than, or half-range away from `newest`.
        let back = self.newest.wrapping_sub(message_id);
        if back >= DEDUP_WINDOW {
            return false;
        }
        let word = (back / 64) as usize;
        let mask = 1u64 << (back % 64);
        if self.seen[word] & mask != 0 {
            false
        } else {
            self.seen[word] |= mask;
            true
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
    let ahead = candidate.wrapping_sub(reference);
    ahead > 0 && ahead < HALF_RANGE
}

/// `true` when `candidate` lies behind `reference` (equal counts as behind; the exact
/// half-range distance is ambiguous and also counts as behind).
fn is_behind(candidate: u32, reference: u32) -> bool {
    candidate.wrapping_sub(reference) >= HALF_RANGE
}

/// Receive side of one channel.
#[derive(Clone, Debug)]
pub struct ChannelRecv {
    channel: Channel,
    next_expected: u32,
    reorder: BTreeMap<u32, Vec<u8>>,
    buffered_bytes: usize,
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
            buffered_bytes: 0,
            dedup: DedupWindow::new(),
            last_sequenced: None,
        }
    }

    /// Number of messages waiting in the reorder buffer.
    #[cfg(test)]
    pub fn buffered(&self) -> usize {
        self.reorder.len()
    }

    /// Payload bytes waiting in the reorder buffer.
    #[cfg(test)]
    pub fn buffered_bytes(&self) -> usize {
        self.buffered_bytes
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
                if is_behind(message_id, self.next_expected) {
                    return true;
                }
                self.reorder.contains_key(&message_id)
            }
            Channel::ReliableUnordered => self.dedup.contains(message_id),
            Channel::Unreliable | Channel::UnreliableSequenced => false,
        }
    }

    /// Pushes a complete message; every message that becomes deliverable is appended to `out` in
    /// delivery order.
    ///
    /// The `ReliableOrdered` reorder buffer is bounded by both `max_messages` (message count) and
    /// `max_bytes` (sum of buffered payload bytes); exceeding either returns
    /// [`PushOutcome::Overflow`] without buffering the message.
    pub fn push(
        &mut self,
        message_id: u32,
        payload: Vec<u8>,
        out: &mut Vec<Vec<u8>>,
        max_messages: usize,
        max_bytes: usize,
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
                if is_behind(message_id, self.next_expected) {
                    return PushOutcome::Duplicate;
                }
                if message_id == self.next_expected {
                    out.push(payload);
                    self.next_expected = self.next_expected.wrapping_add(1);
                    while let Some(queued) = self.reorder.remove(&self.next_expected) {
                        self.buffered_bytes = self.buffered_bytes.saturating_sub(queued.len());
                        out.push(queued);
                        self.next_expected = self.next_expected.wrapping_add(1);
                    }
                    return PushOutcome::Delivered;
                }
                if self.reorder.contains_key(&message_id) {
                    return PushOutcome::Duplicate;
                }
                if self.reorder.len() >= max_messages.max(1)
                    || self.buffered_bytes.saturating_add(payload.len()) > max_bytes
                {
                    return PushOutcome::Overflow;
                }
                self.buffered_bytes += payload.len();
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

    fn filled_payload(tag: u8, len: usize) -> Vec<u8> {
        vec![tag; len]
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
    fn dedup_window_edge_ids_do_not_panic() {
        // Every id at +/- half the u32 range from `newest` is handled with unsigned arithmetic.
        let mut window = DedupWindow::new();
        assert!(window.mark(0));
        // 0x8000_0000 behind 0 is ambiguous → counts as seen/duplicate and is never marked.
        assert!(window.contains(0x8000_0000));
        assert!(!window.mark(0x8000_0000));
        // 0x8000_0001 is 0x7FFF_FFFF behind 0 (too old): duplicate, never marked.
        assert!(!window.mark(0x8000_0001));
        // Exactly behind-by-one and ahead-by-one still work across the wrap boundary.
        assert!(window.mark(0xFFFF_FFFF));
        assert!(window.contains(0));
        assert!(window.contains(0xFFFF_FFFF));
        assert!(!window.contains(1));
        // A jump to the highest "newer" distance is accepted (and resets the window).
        assert!(window.mark(0x7FFF_FFFE));
        assert!(window.contains(0x7FFF_FFFE));
        // A jump of exactly half the range is treated as old/duplicate, never a panic.
        let newest = window.newest;
        assert!(!window.mark(newest.wrapping_add(0x8000_0000)));
        assert!(window.contains(newest.wrapping_add(0x8000_0000)));
    }

    #[test]
    fn ordered_and_sequenced_edge_ids_do_not_panic() {
        let mut ordered = ChannelRecv::new(Channel::ReliableOrdered);
        let mut out = Vec::new();
        // Half-range ahead is ambiguous → duplicate, not buffered, no panic.
        assert_eq!(
            ordered.push(0x8000_0000, payload(1), &mut out, 8, 1024),
            PushOutcome::Duplicate
        );
        assert!(ordered.is_duplicate(0x8000_0000));
        // Highest unambiguous future id is accepted as buffered.
        assert_eq!(
            ordered.push(0x7FFF_FFFF, payload(2), &mut out, 8, 1024),
            PushOutcome::Buffered
        );
        // Still expected at 0; a near-behind id (wrap) is a duplicate.
        assert_eq!(
            ordered.push(0xFFFF_FFFF, payload(3), &mut out, 8, 1024),
            PushOutcome::Duplicate
        );
        assert!(out.is_empty());

        // Sequenced: half-range away is never "newer".
        assert!(!seq_is_newer(0x8000_0000, 0));
        assert!(!seq_is_newer(0, 0x8000_0000));
        assert!(seq_is_newer(0x7FFF_FFFF, 0));
        assert!(seq_is_newer(0, 0x8000_0001));
        let mut sequenced = ChannelRecv::new(Channel::UnreliableSequenced);
        let mut out = Vec::new();
        assert_eq!(
            sequenced.push(0, payload(0), &mut out, 8, 1024),
            PushOutcome::Delivered
        );
        assert_eq!(
            sequenced.push(0x8000_0000, payload(1), &mut out, 8, 1024),
            PushOutcome::Stale
        );
        assert_eq!(
            sequenced.push(0xFFFF_FFFF, payload(2), &mut out, 8, 1024),
            PushOutcome::Stale
        );
        assert_eq!(out, vec![payload(0)]);
    }

    #[test]
    fn reliable_ordered_reorders_and_dedups() {
        let mut channel = ChannelRecv::new(Channel::ReliableOrdered);
        let mut out = Vec::new();
        assert_eq!(
            channel.push(1, payload(1), &mut out, 8, 1024),
            PushOutcome::Buffered
        );
        assert_eq!(
            channel.push(0, payload(0), &mut out, 8, 1024),
            PushOutcome::Delivered
        );
        assert_eq!(out, vec![payload(0), payload(1)]);
        assert_eq!(channel.next_expected(), 2);
        assert_eq!(channel.buffered(), 0);
        assert_eq!(channel.buffered_bytes(), 0);
        // Duplicates of already delivered messages.
        out.clear();
        assert_eq!(
            channel.push(1, payload(1), &mut out, 8, 1024),
            PushOutcome::Duplicate
        );
        assert_eq!(
            channel.push(0, payload(0), &mut out, 8, 1024),
            PushOutcome::Duplicate
        );
        assert!(out.is_empty());
        assert!(channel.is_duplicate(0));
        assert!(channel.is_duplicate(1));
        assert!(!channel.is_duplicate(2));
        // Duplicate of a buffered message is not buffered twice.
        assert_eq!(
            channel.push(5, payload(5), &mut out, 8, 1024),
            PushOutcome::Buffered
        );
        assert_eq!(
            channel.push(5, payload(5), &mut out, 8, 1024),
            PushOutcome::Duplicate
        );
        assert_eq!(channel.buffered(), 1);
        assert_eq!(channel.buffered_bytes(), 1);
        assert!(channel.is_duplicate(5));
    }

    #[test]
    fn reliable_ordered_overflow_is_reported() {
        let mut channel = ChannelRecv::new(Channel::ReliableOrdered);
        let mut out = Vec::new();
        for id in 1..=4u32 {
            assert_eq!(
                channel.push(id, payload(id as u8), &mut out, 4, 1024),
                PushOutcome::Buffered
            );
        }
        assert_eq!(
            channel.push(5, payload(5), &mut out, 4, 1024),
            PushOutcome::Overflow
        );
        assert!(out.is_empty());
    }

    #[test]
    fn reliable_ordered_byte_budget_overflows_and_recovers() {
        let mut channel = ChannelRecv::new(Channel::ReliableOrdered);
        let mut out = Vec::new();
        assert_eq!(
            channel.push(1, filled_payload(1, 6), &mut out, 100, 10),
            PushOutcome::Buffered
        );
        assert_eq!(channel.buffered_bytes(), 6);
        // 6 + 6 > 10 → overflow, message is not buffered.
        assert_eq!(
            channel.push(2, filled_payload(2, 6), &mut out, 100, 10),
            PushOutcome::Overflow
        );
        assert_eq!(channel.buffered(), 1);
        assert_eq!(channel.buffered_bytes(), 6);
        // A smaller message fits exactly (6 + 4 = 10).
        assert_eq!(
            channel.push(2, filled_payload(2, 4), &mut out, 100, 10),
            PushOutcome::Buffered
        );
        assert_eq!(channel.buffered_bytes(), 10);
        // Filling the hole delivers everything in order and releases the budget.
        assert_eq!(
            channel.push(0, filled_payload(0, 20), &mut out, 100, 10),
            PushOutcome::Delivered
        );
        assert_eq!(out.len(), 3);
        assert_eq!(out[0], filled_payload(0, 20));
        assert_eq!(out[1], filled_payload(1, 6));
        assert_eq!(out[2], filled_payload(2, 4));
        assert_eq!(channel.buffered(), 0);
        assert_eq!(channel.buffered_bytes(), 0);
        // A single message larger than the whole budget overflows when out of order.
        assert_eq!(
            channel.push(5, filled_payload(3, 11), &mut out, 100, 10),
            PushOutcome::Overflow
        );
        assert_eq!(channel.buffered(), 0);
        // The in-order next message is delivered regardless of the budget.
        assert_eq!(
            channel.push(3, filled_payload(3, 11), &mut out, 100, 10),
            PushOutcome::Delivered
        );
        assert_eq!(channel.buffered(), 0);
    }

    #[test]
    fn reliable_unordered_dedups_without_ordering() {
        let mut channel = ChannelRecv::new(Channel::ReliableUnordered);
        let mut out = Vec::new();
        assert_eq!(
            channel.push(2, payload(2), &mut out, 8, 1024),
            PushOutcome::Delivered
        );
        assert_eq!(
            channel.push(0, payload(0), &mut out, 8, 1024),
            PushOutcome::Delivered
        );
        assert_eq!(
            channel.push(2, payload(2), &mut out, 8, 1024),
            PushOutcome::Duplicate
        );
        assert_eq!(
            channel.push(1, payload(1), &mut out, 8, 1024),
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
            channel.push(500, payload(7), &mut out, 8, 1024),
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
                unreliable.push(id, payload(id as u8), &mut out, 8, 1024),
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
            let outcome = sequenced.push(id, payload(id as u8), &mut out, 8, 1024);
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
            sequenced.push(u32::MAX, payload(0), &mut out, 8, 1024),
            PushOutcome::Delivered
        );
        assert_eq!(
            sequenced.push(0, payload(1), &mut out, 8, 1024),
            PushOutcome::Delivered
        );
        assert_eq!(
            sequenced.push(u32::MAX, payload(2), &mut out, 8, 1024),
            PushOutcome::Stale
        );
    }

    // -------------------------------------------------------------------------------------
    // Plan 66 T5: dedup window boundary against a delayed (not lost) message.
    // -------------------------------------------------------------------------------------

    #[test]
    fn dedup_window_covers_255_messages_behind_a_delayed_zero() {
        // The delayed message 0 was lost: messages 1..=255 arrive first. Message 0 sits at
        // age 255, the oldest slot of the 256-entry window, and is still deliverable.
        let mut window = DedupWindow::new();
        for id in 1..=255u32 {
            assert!(window.mark(id), "id {id} must be new");
        }
        assert!(!window.contains(0), "255 behind: message 0 is still deliverable");
        assert!(window.mark(0), "message 0 is accepted after 255 newer ones");

        // 256 newer messages: message 0 would need age 256, which is outside the 256-entry
        // window and looks like a duplicate. The sender-side message window (a new id is
        // refused once `next_message_id - oldest_unacked >= DEDUP_WINDOW`, i.e. at most 255 ids
        // ahead of the oldest unacknowledged one) prevents a conforming sender from producing
        // this ordering while message 0 is still unacknowledged.
        let mut window = DedupWindow::new();
        for id in 1..=256u32 {
            assert!(window.mark(id), "id {id} must be new");
        }
        assert!(window.contains(0), "256 behind: out of the window");
        assert!(!window.mark(0), "out-of-window ids count as duplicates");

        // 257 newer messages are stale as well.
        let mut window = DedupWindow::new();
        for id in 1..=257u32 {
            assert!(window.mark(id), "id {id} must be new");
        }
        assert!(window.contains(0), "257 behind: out of the window");
        assert!(!window.mark(0));
    }

    #[test]
    fn dedup_window_boundary_across_wraparound() {
        let missing = u32::MAX - 100;
        let mut window = DedupWindow::new();
        for step in 1..=255u32 {
            let id = missing.wrapping_add(step);
            assert!(window.mark(id), "id {id} (step {step}) must be new");
        }
        // `missing` sits 255 ids behind the newest one, which is across the u32 wrap.
        assert_eq!(window.newest, missing.wrapping_add(255));
        assert!(!window.contains(missing));
        assert!(window.mark(missing), "delayed message across the wrap is accepted");
        // 256 newer messages push `missing` out of the window, exactly as without the wrap.
        let mut window = DedupWindow::new();
        for step in 1..=256u32 {
            assert!(window.mark(missing.wrapping_add(step)));
        }
        assert!(window.contains(missing), "256 behind across the wrap is out of window");
        assert!(!window.mark(missing));
    }
}
