//! Per-peer protocol state: outgoing frame queue, ack/retransmit/RTT bookkeeping, channel
//! receive state, handshake phase and timers.

use std::collections::{BTreeMap, VecDeque};
use std::net::SocketAddr;

use gwe_net::{Channel, PeerId, TransportError};

use crate::channels::{ChannelRecv, PushOutcome, DEDUP_WINDOW};
use crate::config::{
    TransportConfig, FRAGMENT_HEADER_EXTRA, FRAME_HEADER_LEN, INITIAL_RTO_FACTOR,
    MAX_DATAGRAM_LEN, MAX_FRAGMENT_PAYLOAD, MAX_FRAME_PAYLOAD, RTO_BACKOFF_MAX_SHIFT,
};
use crate::packet::{self, frame_wire_len, FrameSlice, PacketKind, PacketWriter};
use crate::reassembly::{Reassemblies, ReassemblyOutcome};
use crate::socket::DatagramSocket;
use crate::stats::PeerStats;

/// Disconnect reason: no fresh datagrams from the peer within `timeout_ms`.
pub const REASON_TIMEOUT: &str = "timeout";
/// Disconnect reason: a frame exceeded `max_retransmits` without being acknowledged.
pub const REASON_RETRANSMIT_LIMIT: &str = "retransmit limit";
/// Disconnect reason: the `ReliableOrdered` reorder buffer overflowed (`max_ordered_messages` or
/// `max_ordered_bytes`).
pub const REASON_ORDERED_OVERFLOW: &str = "ordered buffer overflow";
/// Disconnect reason: confirmed fragments of a reliable message cannot be completed any more
/// (the reassembly memory budget is exhausted or a fragment conflicts with the open assembly).
/// Plan 66 T4: an explicit channel error instead of silently losing acknowledged fragments.
pub const REASON_REASSEMBLY_FAILED: &str = "fragment reassembly failed";
/// Disconnect reason: a reliable fragment assembly made no progress within the reassembly TTL.
pub const REASON_REASSEMBLY_TIMEOUT: &str = "fragment reassembly timeout";
/// Text of the `TransportError::Other` returned by `send` when the outgoing frame queue (stalled
/// by `rate_limit_pps`, by the reliable datagram window or by the total queue budget) would
/// exceed `TransportConfig::max_pending_bytes` (or the reliable message window).
pub const SEND_QUEUE_FULL: &str = "send queue is full";

/// Half of the `u32` range: distances at or beyond it are not "newer".
const HALF_RANGE: u32 = 0x8000_0000;

/// Client-side handshake phase of a peer. Server peers are always [`Handshake::Done`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Handshake {
    /// Server-side peer, or a fully handshaken client.
    Done,
    /// Client: `Connect` (no tail) is retried every `connect_retry_ms` until a `ConnectAck`
    /// with a valid assigned peer id arrives.
    Connecting,
    /// Client: `ConnectAck { assigned }` arrived; `Connect [assigned]` is retried every
    /// `connect_retry_ms` (proof of liveness). `Connected` has not been emitted yet: the
    /// handshake completes only on a `ConnectAck` whose `ack` field names one of those
    /// `Connect [assigned]` datagrams (plan 66 T2), so a duplicate or late preliminary
    /// `ConnectAck` can never finish the handshake from this side alone.
    Confirming(u16),
}

/// Outcome of [`PeerState::poll_timers`].
pub enum PeerTimer {
    /// Nothing happened that requires a transport-level reaction.
    None,
    /// The peer must be disconnected with this reason.
    Disconnect(&'static str),
}

/// One outgoing frame. Reliable frames stay in flight until acknowledged so they can be resent.
#[derive(Clone, Debug)]
pub struct OutgoingFrame {
    /// Channel the frame belongs to.
    pub channel: Channel,
    /// Per-channel message id (shared by all fragments of one message).
    pub message_id: u32,
    /// Fragment index (`0` when not fragmented).
    pub frag_index: u16,
    /// Fragment count (`1` when not fragmented).
    pub frag_count: u16,
    /// Frame payload.
    pub payload: Vec<u8>,
    /// Number of times this frame was already retransmitted.
    pub attempts: u32,
}

impl OutgoingFrame {
    /// `true` when the frame carries a fragment of a larger message.
    pub fn fragmented(&self) -> bool {
        self.frag_count > 1
    }

    /// Wire size of the frame (header + payload).
    pub fn wire_len(&self) -> usize {
        frame_wire_len(self.payload.len(), self.fragmented())
    }

    /// Borrows the frame as a wire [`FrameSlice`].
    pub fn as_slice(&self) -> FrameSlice<'_> {
        FrameSlice {
            channel: self.channel,
            flags: if self.fragmented() {
                packet::FRAME_FLAG_FRAGMENTED
            } else {
                0
            },
            message_id: self.message_id,
            frag_index: self.frag_index,
            frag_count: self.frag_count,
            payload: &self.payload,
        }
    }
}

/// One sent datagram whose reliable frames wait for an acknowledgement.
///
/// The datagram keeps its sequence number for every retransmission ("attempt") as long as
/// the peer's 32-datagram acknowledgement bitmap can still name it: an acknowledgement of
/// the original transmission (or of any retry) then closes these frames. Only when the
/// peer has acknowledged more than 32 newer datagrams is the frame set resent under a
/// fresh sequence number.
struct SentPacket {
    /// Time of the first transmission (the RTT sample base when never retransmitted).
    sent_at_ms: u64,
    /// Time of the most recent transmission (initial send or last retransmission).
    last_sent_at_ms: u64,
    /// Number of retransmission timeouts elapsed for this datagram (drives RTO backoff).
    timeouts: u32,
    /// `true` once the datagram was retransmitted (Karn: no RTT sample from it).
    retransmitted: bool,
    frames: Vec<OutgoingFrame>,
}

/// State of one connected (or connecting) peer.
pub struct PeerState {
    /// Peer id as seen by the local side.
    pub peer: PeerId,
    /// Remote socket address.
    pub addr: SocketAddr,
    /// Handshake phase: [`Handshake::Done`] for server peers and connected clients.
    pub handshake: Handshake,
    /// Next datagram sequence number to assign.
    pub next_packet_seq: u32,
    /// Next per-channel `message_id`.
    next_message_id: [u32; 4],
    /// Reliable messages not fully acknowledged yet per channel: `message_id` -> frames still
    /// waiting for an acknowledgement. Bounds the reliable message window so the receiver's
    /// `DEDUP_WINDOW` always covers every outstanding message (plan 66 T5).
    outstanding: [BTreeMap<u32, u32>; 4],
    /// Oldest reliable message id per channel that is still in `outstanding`.
    oldest_unacked: [u32; 4],
    /// Frames waiting to be packed into datagrams.
    pending: VecDeque<OutgoingFrame>,
    /// Wire bytes currently queued in `pending`.
    pending_bytes: usize,
    /// Reliable frames waiting for acknowledgement, keyed by datagram `seq`.
    in_flight: BTreeMap<u32, SentPacket>,
    /// Wire bytes of the reliable frames stored in `in_flight`.
    in_flight_bytes: usize,
    /// Highest datagram `seq` received from the peer.
    pub recv_ack: u32,
    /// Bit `i` set = datagram `recv_ack - 1 - i` was received.
    pub recv_ack_bits: u32,
    recv_any: bool,
    /// Per-channel receive state indexed by `Channel::as_u8()`.
    channels: [ChannelRecv; 4],
    /// Fragment reassembly table of this peer.
    reassembly: Reassemblies,
    /// Time of the last fresh datagram received from the peer.
    pub last_recv_ms: u64,
    /// Time of the last datagram sent to the peer.
    pub last_send_ms: u64,
    /// Time of the last handshake (`Connect`) datagram.
    pub last_handshake_ms: u64,
    /// First datagram `seq` sent as `Connect [assigned]` after entering [`Handshake::Confirming`].
    confirm_first_seq: u32,
    /// A new datagram was received since the last packet sent: an acknowledgement is due.
    ack_due: bool,
    /// Per-peer statistics.
    pub stats: PeerStats,
    rtt_valid: bool,
    /// Highest datagram sequence number the peer acknowledged receiving (its `ack` field);
    /// `None` until any acknowledgement arrives. Bounds which numbers can still be re-acked
    /// through the 32-datagram bitmap.
    remote_ack: Option<u32>,
    /// `recv_ack` value carried by the most recently sent datagram (`None` before the first
    /// send). Numbers received since then are "unreported"; an intermediate acknowledgement is
    /// sent before one of them would fall out of the 33-number window (plan 66 T3).
    reported_ack: Option<u32>,
    /// `recv_ack_bits` value carried by the most recently sent datagram.
    reported_bits: u32,
    rate_window_start_ms: u64,
    rate_window_count: u32,
    send_window_start_ms: u64,
    send_window_packets: u32,
}

impl PeerState {
    /// Creates fresh state for `peer` reachable at `addr`. Server-side peers use
    /// [`Handshake::Done`]; a client starts with [`Handshake::Connecting`].
    pub fn new(
        peer: PeerId,
        addr: SocketAddr,
        handshake: Handshake,
        now_ms: u64,
        config: &TransportConfig,
    ) -> Self {
        Self {
            peer,
            addr,
            handshake,
            next_packet_seq: 0,
            next_message_id: [0; 4],
            outstanding: std::array::from_fn(|_| BTreeMap::new()),
            oldest_unacked: [0; 4],
            pending: VecDeque::new(),
            pending_bytes: 0,
            in_flight: BTreeMap::new(),
            in_flight_bytes: 0,
            recv_ack: 0,
            recv_ack_bits: 0,
            recv_any: false,
            channels: [
                ChannelRecv::new(Channel::Unreliable),
                ChannelRecv::new(Channel::UnreliableSequenced),
                ChannelRecv::new(Channel::ReliableUnordered),
                ChannelRecv::new(Channel::ReliableOrdered),
            ],
            reassembly: Reassemblies::new(config),
            last_recv_ms: now_ms,
            last_send_ms: now_ms,
            last_handshake_ms: now_ms,
            confirm_first_seq: 0,
            ack_due: false,
            stats: PeerStats::default(),
            rtt_valid: false,
            remote_ack: None,
            reported_ack: None,
            reported_bits: 0,
            rate_window_start_ms: now_ms,
            rate_window_count: 0,
            send_window_start_ms: now_ms,
            send_window_packets: 0,
        }
    }

    /// `true` when the handshake completed (server peers and connected clients).
    pub fn is_connected(&self) -> bool {
        self.handshake == Handshake::Done
    }

    /// RTT estimate in milliseconds, `None` until the first acknowledged datagram.
    pub fn rtt_ms(&self) -> Option<f32> {
        if self.rtt_valid {
            Some(self.stats.rtt_ms_estimate)
        } else {
            None
        }
    }

    /// Number of reliable frames waiting for acknowledgement.
    #[cfg(test)]
    pub fn in_flight_frames(&self) -> usize {
        self.in_flight
            .values()
            .map(|packet| packet.frames.len())
            .sum()
    }

    fn channel(&mut self, channel: Channel) -> &mut ChannelRecv {
        &mut self.channels[channel.as_u8() as usize]
    }

    /// Marks that a Data datagram was received: the next timer tick sends an acknowledgement
    /// (a `KeepAlive` carrying `ack`/`ack_bits`) unless a data packet already carried it.
    /// Control packets (keep-alives, handshakes) are not acknowledged, so two idle peers never
    /// ping-pong acknowledgements.
    pub fn mark_ack_due(&mut self) {
        self.ack_due = true;
    }

    /// Records the acknowledgement state carried by a datagram that was just sent.
    fn note_ack_reported(&mut self) {
        self.reported_ack = Some(self.recv_ack);
        self.reported_bits = self.recv_ack_bits;
    }

    /// Marks the transition into [`Handshake::Confirming`]: the datagrams sent from now on are
    /// `Connect [assigned]` confirmations.
    pub fn begin_confirm(&mut self) {
        self.confirm_first_seq = self.next_packet_seq;
    }

    /// `true` when `ack` names a `Connect [assigned]` datagram sent since
    /// [`PeerState::begin_confirm`]. Preliminary `ConnectAck`s carry `ack == 0` and never match
    /// (the first confirmation is at least seq 1 because the initial bare `Connect` used seq 0),
    /// so a duplicate or late preliminary answer can never complete the handshake from the
    /// client side alone (plan 66 T2).
    pub fn ack_confirms_connect(&self, ack: u32) -> bool {
        let sent = self.next_packet_seq.wrapping_sub(self.confirm_first_seq);
        if sent == 0 || sent >= HALF_RANGE {
            return false;
        }
        let offset = ack.wrapping_sub(self.confirm_first_seq);
        offset < sent
    }

    /// `true` when observing `seq` would let a received-but-not-yet-reported datagram number
    /// fall out of the 33-number acknowledgement window (`recv_ack` plus `recv_ack_bits`). The
    /// caller sends an intermediate acknowledgement carrying the current state before processing
    /// the datagram, so the peer can still confirm every reliable datagram it sent (plan 66 T3).
    pub fn needs_intermediate_ack(&self, seq: u32) -> bool {
        if !self.recv_any {
            return false;
        }
        let ahead = seq.wrapping_sub(self.recv_ack);
        if ahead == 0 || ahead >= HALF_RANGE {
            return false; // duplicate or behind: the bitmap does not move
        }
        let reported = |number: u32| -> bool {
            match self.reported_ack {
                None => false,
                Some(ack) => {
                    if number == ack {
                        true
                    } else {
                        let back = ack.wrapping_sub(number);
                        back >= 1 && back <= 32 && self.reported_bits & (1u32 << (back - 1)) != 0
                    }
                }
            }
        };
        // A received number falls out of the post-observation bitmap [seq - 32, seq] when it is
        // more than 32 behind `seq`.
        let falls_out_unreported =
            |number: u32| -> bool { !reported(number) && seq.wrapping_sub(number) > 32 };
        if falls_out_unreported(self.recv_ack) {
            return true;
        }
        let mut bits = self.recv_ack_bits;
        while bits != 0 {
            let offset = bits.trailing_zeros();
            bits &= bits - 1;
            let number = self.recv_ack.wrapping_sub(offset + 1);
            if falls_out_unreported(number) {
                return true;
            }
        }
        false
    }

    /// Per-peer receive rate limit. Returns `false` when the datagram must be dropped.
    pub fn allow_incoming(&mut self, now_ms: u64, limit_pps: u32) -> bool {
        if limit_pps == 0 {
            return true;
        }
        if now_ms.saturating_sub(self.rate_window_start_ms) >= 1_000 {
            self.rate_window_start_ms = now_ms;
            self.rate_window_count = 0;
        }
        if self.rate_window_count >= limit_pps {
            return false;
        }
        self.rate_window_count += 1;
        true
    }

    /// Records the arrival of datagram `seq`; returns `true` when it was not seen before.
    ///
    /// Uses unsigned wrapping arithmetic only: `seq` is "newer" when
    /// `seq.wrapping_sub(recv_ack)` lies in `1..0x8000_0000`, and "behind" otherwise (exactly half
    /// the range away is ambiguous and treated as a duplicate). No input can overflow.
    pub fn observe_seq(&mut self, seq: u32) -> bool {
        if !self.recv_any {
            self.recv_any = true;
            self.recv_ack = seq;
            self.recv_ack_bits = 0;
            return true;
        }
        let ahead = seq.wrapping_sub(self.recv_ack);
        if ahead == 0 {
            return false;
        }
        if ahead < HALF_RANGE {
            if ahead >= 32 {
                self.recv_ack_bits = if ahead == 32 { 1u32 << 31 } else { 0 };
            } else {
                self.recv_ack_bits = (self.recv_ack_bits << ahead) | (1u32 << (ahead - 1));
            }
            self.recv_ack = seq;
            true
        } else {
            // Older than (or half the range away from) `recv_ack`.
            let back = self.recv_ack.wrapping_sub(seq);
            if back > 32 {
                return false;
            }
            let bit = 1u32 << (back - 1);
            if self.recv_ack_bits & bit != 0 {
                false
            } else {
                self.recv_ack_bits |= bit;
                true
            }
        }
    }

    /// Applies the acknowledgement fields of a received packet: drops acknowledged in-flight
    /// datagrams and updates the RTT estimate (EMA with weight 1/8).
    ///
    /// Only datagram numbers actually presented by the acknowledgement are looked up: `ack`
    /// itself and every `ack - 1 - i` whose bit `i` is set in `ack_bits`. A late, repeated or
    /// reordered acknowledgement therefore can never confirm a datagram it does not name.
    /// Datagrams that were retransmitted do not contribute RTT samples (Karn's algorithm).
    pub fn apply_ack(&mut self, ack: u32, ack_bits: u32, now_ms: u64) {
        self.note_remote_ack(ack);
        if self.in_flight.is_empty() {
            return;
        }
        let mut confirmed: Vec<SentPacket> = Vec::new();
        if let Some(sent) = self.in_flight.remove(&ack) {
            confirmed.push(sent);
        }
        let mut bits = ack_bits;
        while bits != 0 {
            let offset = bits.trailing_zeros();
            bits &= bits - 1;
            let seq = ack.wrapping_sub(offset + 1);
            if let Some(sent) = self.in_flight.remove(&seq) {
                confirmed.push(sent);
            }
        }
        if confirmed.is_empty() {
            return;
        }
        for sent in &confirmed {
            for frame in &sent.frames {
                self.in_flight_bytes = self.in_flight_bytes.saturating_sub(frame.wire_len());
                self.ack_frame_message(frame.channel, frame.message_id);
            }
        }
        let mut sample: Option<u64> = None;
        for sent in &confirmed {
            if !sent.retransmitted {
                let elapsed = now_ms.saturating_sub(sent.sent_at_ms);
                sample = Some(sample.map_or(elapsed, |current| current.max(elapsed)));
            }
        }
        if let Some(elapsed) = sample {
            let value = elapsed as f32;
            if self.rtt_valid {
                self.stats.rtt_ms_estimate = (self.stats.rtt_ms_estimate * 7.0 + value) / 8.0;
            } else {
                self.rtt_valid = true;
                self.stats.rtt_ms_estimate = value;
            }
        }
    }

    /// Accounts one acknowledged frame of a reliable message and advances `oldest_unacked` once
    /// the oldest outstanding message of the channel is fully acknowledged.
    fn ack_frame_message(&mut self, channel: Channel, message_id: u32) {
        let slot = channel.as_u8() as usize;
        let done = match self.outstanding[slot].get_mut(&message_id) {
            Some(remaining) => {
                *remaining = remaining.saturating_sub(1);
                *remaining == 0
            }
            None => false,
        };
        if !done {
            return;
        }
        self.outstanding[slot].remove(&message_id);
        let next = self.next_message_id[slot];
        if self.outstanding[slot].is_empty() {
            self.oldest_unacked[slot] = next;
            return;
        }
        let mut oldest = self.oldest_unacked[slot];
        while oldest != next && !self.outstanding[slot].contains_key(&oldest) {
            oldest = oldest.wrapping_add(1);
        }
        self.oldest_unacked[slot] = oldest;
    }

    /// Records the highest sequence number the peer acknowledged having received. Values
    /// that are older than the recorded one (reordered/stale datagrams) are ignored.
    fn note_remote_ack(&mut self, ack: u32) {
        match self.remote_ack {
            None => self.remote_ack = Some(ack),
            Some(current) => {
                let ahead = ack.wrapping_sub(current);
                if ahead > 0 && ahead < HALF_RANGE {
                    self.remote_ack = Some(ack);
                }
            }
        }
    }

    /// `true` when datagram `seq` can still be named by the peer's acknowledgement bitmap
    /// (`ack` plus the 32 `ack_bits`), so a retransmission may reuse its sequence number.
    fn seq_in_peer_ack_window(&self, seq: u32) -> bool {
        let Some(remote) = self.remote_ack else {
            return true;
        };
        let behind = remote.wrapping_sub(seq);
        // `behind` in `0..=32` is inside the ack window (ack itself plus the bitmap);
        // `behind >= HALF_RANGE` means `seq` is newer than anything the peer acknowledged.
        // Anything else is too old to be confirmed through the 32-datagram bitmap.
        !(behind > 32 && behind < HALF_RANGE)
    }

    /// Base retransmit interval for the current RTT estimate:
    /// `max(retransmit_ms, 2 * rtt_ms_estimate)`. While no RTT sample exists yet the
    /// interval is [`INITIAL_RTO_FACTOR`] times `retransmit_ms`, so the first exchange is
    /// not retransmitted before its acknowledgement can arrive.
    pub fn retransmit_interval_ms(&self, config: &TransportConfig) -> u64 {
        match self.rtt_ms() {
            Some(rtt) => config.retransmit_ms.max((rtt * 2.0).ceil() as u64),
            None => config
                .retransmit_ms
                .saturating_mul(INITIAL_RTO_FACTOR),
        }
    }

    /// Timeout of a datagram that already elapsed `timeouts` timeouts: the base interval
    /// doubled per timeout, capped at `2^RTO_BACKOFF_MAX_SHIFT` times the base.
    fn backoff_rto_ms(&self, config: &TransportConfig, timeouts: u32) -> u64 {
        let base = self.retransmit_interval_ms(config);
        let shift = timeouts.min(RTO_BACKOFF_MAX_SHIFT);
        base.saturating_mul(1u64 << shift)
    }

    /// Sends a control packet (`Connect`, `ConnectAck`, `KeepAlive`, `Disconnect`) and counts it
    /// in this peer's statistics (single accounting path).
    pub fn send_control(
        &mut self,
        kind: PacketKind,
        extra: &[u8],
        socket: &mut DatagramSocket,
        now_ms: u64,
    ) {
        let seq = self.next_packet_seq;
        self.next_packet_seq = self.next_packet_seq.wrapping_add(1);
        let bytes = packet::encode_control(kind, seq, self.recv_ack, self.recv_ack_bits, extra);
        let len = bytes.len();
        let delivered = socket.send(self.addr, bytes, now_ms);
        self.last_send_ms = now_ms;
        self.ack_due = false;
        self.note_ack_reported();
        if kind == PacketKind::Connect {
            self.last_handshake_ms = now_ms;
        }
        self.stats.packets_sent += 1;
        self.stats.bytes_sent += len as u64;
        if !delivered {
            self.stats.dropped += 1;
        }
    }

    /// Queues one message on `channel` (fragmenting it when it does not fit into one frame) and
    /// flushes the send queue to the socket.
    ///
    /// Everything is validated **before** the channel `message_id`, `messages_sent` or the frame
    /// queue are touched: a message is either fully accepted or rejected without side effects.
    /// The total outgoing queue (`pending + in_flight`, including frames waiting for a
    /// retransmission) is bounded by `TransportConfig::max_pending_bytes`; reliable messages may
    /// only use the part above `reserved_send_bytes` (unless a single message does not fit that
    /// smaller budget at all), leaving room for unreliable input/control traffic. A send that
    /// would exceed the budget fails with [`TransportError::Other`] and [`SEND_QUEUE_FULL`].
    ///
    /// Reliable channels additionally bound the span of unacknowledged `message_id`s to
    /// `DEDUP_WINDOW - 1` so the receiver's dedup window always covers every outstanding
    /// message (plan 66 T5); a send beyond that span fails with [`SEND_QUEUE_FULL`] as well.
    pub fn queue_send(
        &mut self,
        channel: Channel,
        payload: &[u8],
        config: &TransportConfig,
        socket: &mut DatagramSocket,
        now_ms: u64,
    ) -> Result<(), TransportError> {
        let max = config.max_payload();
        if payload.len() > max {
            return Err(TransportError::PayloadTooLarge {
                len: payload.len(),
                max,
            });
        }
        // Plan the frames first: number of fragments and their wire size.
        let frag_count = if payload.len() <= MAX_FRAME_PAYLOAD {
            1u16
        } else {
            let count = payload.len().div_ceil(MAX_FRAGMENT_PAYLOAD);
            if count > config.max_fragments_clamped() || count > u16::MAX as usize {
                return Err(TransportError::PayloadTooLarge {
                    len: payload.len(),
                    max,
                });
            }
            count as u16
        };
        let wire_cost = if frag_count == 1 {
            payload.len() + FRAME_HEADER_LEN
        } else {
            payload.len() + frag_count as usize * (FRAME_HEADER_LEN + FRAGMENT_HEADER_EXTRA)
        };
        let slot = channel.as_u8() as usize;
        if channel.is_reliable() {
            let span = self.next_message_id[slot].wrapping_sub(self.oldest_unacked[slot]);
            if span >= DEDUP_WINDOW {
                return Err(TransportError::Other(SEND_QUEUE_FULL.to_owned()));
            }
        }
        let budget = config.max_pending_bytes.max(1);
        let limit = if channel.is_reliable() {
            // Keep `reserved_send_bytes` free for unreliable input/control frames, but always
            // accept a single reliable message into an otherwise empty queue.
            let reserved = config.reserved_send_bytes_clamped();
            budget.saturating_sub(reserved).max(wire_cost)
        } else {
            budget
        };
        let queued = self.pending_bytes.saturating_add(self.in_flight_bytes);
        if queued.saturating_add(wire_cost) > limit {
            return Err(TransportError::Other(SEND_QUEUE_FULL.to_owned()));
        }

        // Commit: consume the message id and account the message only now.
        let message_id = self.next_message_id[slot];
        self.next_message_id[slot] = message_id.wrapping_add(1);
        if channel.is_reliable() {
            self.outstanding[slot].insert(message_id, frag_count as u32);
        }
        self.stats.messages_sent += 1;
        self.pending_bytes += wire_cost;
        if frag_count == 1 {
            self.pending.push_back(OutgoingFrame {
                channel,
                message_id,
                frag_index: 0,
                frag_count: 1,
                payload: payload.to_vec(),
                attempts: 0,
            });
        } else {
            for (index, chunk) in payload.chunks(MAX_FRAGMENT_PAYLOAD).enumerate() {
                self.pending.push_back(OutgoingFrame {
                    channel,
                    message_id,
                    frag_index: index as u16,
                    frag_count,
                    payload: chunk.to_vec(),
                    attempts: 0,
                });
                self.stats.fragments_sent += 1;
            }
        }
        self.flush(socket, config, now_ms);
        Ok(())
    }

    fn send_window_allows(&mut self, config: &TransportConfig, now_ms: u64) -> bool {
        if config.rate_limit_pps == 0 {
            return true;
        }
        if now_ms.saturating_sub(self.send_window_start_ms) >= 1_000 {
            self.send_window_start_ms = now_ms;
            self.send_window_packets = 0;
        }
        self.send_window_packets < config.rate_limit_pps
    }

    /// Packs pending frames into datagrams (coalescing frames up to [`MAX_DATAGRAM_LEN`]) and
    /// sends them. Reliable frames are remembered until acknowledged.
    ///
    /// At most `send_window_datagrams` reliable datagrams are kept in flight: reliable frames
    /// beyond the window stay in `pending` in their original order, while unreliable frames keep
    /// flowing (they are pulled out of `pending` around the stalled reliable ones), so input and
    /// control traffic is not blocked behind a large reliable backlog or a full window. When
    /// `rate_limit_pps` stops the flush, the remaining frames stay in `pending` (still bounded
    /// by `max_pending_bytes`) and are retried on the next timer tick.
    pub fn flush(
        &mut self,
        socket: &mut DatagramSocket,
        config: &TransportConfig,
        now_ms: u64,
    ) {
        if self.pending.is_empty() {
            return;
        }
        let window = config.send_window_clamped();
        let mut reliable_in_flight = self.in_flight.len();
        let mut remaining = std::mem::take(&mut self.pending);
        let mut deferred: VecDeque<OutgoingFrame> = VecDeque::new();
        let mut current: Option<(PacketWriter, Vec<OutgoingFrame>)> = None;
        let mut rate_stopped = false;
        while let Some(frame) = remaining.pop_front() {
            if rate_stopped {
                deferred.push_back(frame);
                continue;
            }
            if frame.channel.is_reliable() && reliable_in_flight >= window {
                // Reliable datagram window is full: keep the frame queued for later.
                deferred.push_back(frame);
                continue;
            }
            let fits = current.as_ref().is_some_and(|(writer, _)| {
                writer.len() + frame.wire_len() <= MAX_DATAGRAM_LEN
            });
            if !fits {
                if let Some((writer, frames)) = current.take() {
                    if self.emit_packet(writer, frames, socket, now_ms) {
                        reliable_in_flight += 1;
                    }
                }
                if !self.send_window_allows(config, now_ms) {
                    rate_stopped = true;
                    deferred.push_back(frame);
                    continue;
                }
                current = Some((PacketWriter::new(), Vec::new()));
            }
            let Some((writer, frames)) = current.as_mut() else {
                deferred.push_back(frame);
                continue;
            };
            self.pending_bytes = self.pending_bytes.saturating_sub(frame.wire_len());
            let reliable = frame.channel.is_reliable();
            writer.push_frame(&frame.as_slice());
            if reliable {
                frames.push(frame);
            }
        }
        if let Some((writer, frames)) = current.take() {
            self.emit_packet(writer, frames, socket, now_ms);
        }
        deferred.append(&mut remaining);
        self.pending = deferred;
    }

    /// Sends one Data datagram and remembers its reliable frames. Returns `true` when the
    /// datagram occupies a slot of the reliable datagram window (`in_flight`).
    fn emit_packet(
        &mut self,
        writer: PacketWriter,
        frames: Vec<OutgoingFrame>,
        socket: &mut DatagramSocket,
        now_ms: u64,
    ) -> bool {
        let seq = self.next_packet_seq;
        self.next_packet_seq = self.next_packet_seq.wrapping_add(1);
        let bytes = writer.finish(PacketKind::Data, seq, self.recv_ack, self.recv_ack_bits);
        let len = bytes.len();
        let retransmitted = frames.iter().any(|frame| frame.attempts > 0);
        let delivered = socket.send(self.addr, bytes, now_ms);
        self.last_send_ms = now_ms;
        self.ack_due = false;
        self.note_ack_reported();
        self.send_window_packets += 1;
        self.stats.packets_sent += 1;
        self.stats.bytes_sent += len as u64;
        if retransmitted {
            self.stats.retransmits += 1;
        }
        if !delivered {
            self.stats.dropped += 1;
        }
        if frames.is_empty() {
            return false;
        }
        self.in_flight_bytes += frames
            .iter()
            .map(OutgoingFrame::wire_len)
            .sum::<usize>();
        self.in_flight.insert(
            seq,
            SentPacket {
                sent_at_ms: now_ms,
                last_sent_at_ms: now_ms,
                timeouts: 0,
                retransmitted,
                frames,
            },
        );
        true
    }

    /// Runs per-peer timers and then flushes whatever was queued:
    /// 1. timeout (`timeout_ms` without any fresh datagram from the peer);
    /// 2. retransmission of unacknowledged datagrams whose RTO elapsed (bounded exponential
    ///    backoff on a base of `max(retransmit_ms, 2 * rtt)`, retried under the same `seq`);
    /// 3. handshake retries (`Connect` in [`Handshake::Connecting`], `Connect [assigned]` in
    ///    [`Handshake::Confirming`]) or keep-alive (`heartbeat_ms` without sending anything).
    pub fn poll_timers(
        &mut self,
        socket: &mut DatagramSocket,
        config: &TransportConfig,
        now_ms: u64,
    ) -> PeerTimer {
        if now_ms.saturating_sub(self.last_recv_ms) > config.timeout_ms {
            return PeerTimer::Disconnect(REASON_TIMEOUT);
        }

        let mut expired: Vec<u32> = Vec::new();
        for (&seq, sent) in &self.in_flight {
            let rto = self.backoff_rto_ms(config, sent.timeouts);
            if now_ms.saturating_sub(sent.last_sent_at_ms) >= rto {
                expired.push(seq);
            }
        }
        for seq in expired {
            let maxed = match self.in_flight.get(&seq) {
                Some(sent) => sent
                    .frames
                    .iter()
                    .any(|frame| frame.attempts >= config.max_retransmits),
                None => continue,
            };
            if maxed {
                return PeerTimer::Disconnect(REASON_RETRANSMIT_LIMIT);
            }
            if !self.send_window_allows(config, now_ms) {
                // Rate-limited: keep the datagram in flight and retry on the next tick.
                continue;
            }
            if self.seq_in_peer_ack_window(seq) {
                // Retransmit under the same sequence number: the acknowledgement of the
                // original transmission (or of any retry) names this `seq`, so it closes the
                // frames instead of always racing ahead of a fresh number.
                let mut writer = PacketWriter::new();
                {
                    let Some(sent) = self.in_flight.get(&seq) else {
                        continue;
                    };
                    for frame in &sent.frames {
                        writer.push_frame(&frame.as_slice());
                    }
                }
                let bytes =
                    writer.finish(PacketKind::Data, seq, self.recv_ack, self.recv_ack_bits);
                let len = bytes.len();
                let delivered = socket.send(self.addr, bytes, now_ms);
                self.last_send_ms = now_ms;
                self.ack_due = false;
                self.note_ack_reported();
                self.send_window_packets += 1;
                self.stats.packets_sent += 1;
                self.stats.bytes_sent += len as u64;
                self.stats.retransmits += 1;
                if !delivered {
                    self.stats.dropped += 1;
                }
                if let Some(sent) = self.in_flight.get_mut(&seq) {
                    for frame in &mut sent.frames {
                        frame.attempts += 1;
                    }
                    sent.timeouts += 1;
                    sent.retransmitted = true;
                    sent.last_sent_at_ms = now_ms;
                }
            } else {
                // The peer has acknowledged more than 32 newer datagrams, so its bitmap can
                // no longer name this sequence number: resend the frames under a fresh one.
                // The frames move from `in_flight` back to `pending`, so the total outgoing
                // queue (`pending + in_flight`) is unchanged and its budget still holds.
                let Some(sent) = self.in_flight.remove(&seq) else {
                    continue;
                };
                for mut frame in sent.frames.into_iter().rev() {
                    frame.attempts += 1;
                    let bytes = frame.wire_len();
                    self.in_flight_bytes = self.in_flight_bytes.saturating_sub(bytes);
                    self.pending_bytes = self.pending_bytes.saturating_add(bytes);
                    self.pending.push_front(frame);
                }
            }
        }

        match self.handshake {
            Handshake::Connecting => {
                if now_ms.saturating_sub(self.last_handshake_ms) >= config.connect_retry_ms {
                    self.send_control(PacketKind::Connect, &[], socket, now_ms);
                }
            }
            Handshake::Confirming(assigned) => {
                if now_ms.saturating_sub(self.last_handshake_ms) >= config.connect_retry_ms {
                    self.send_control(
                        PacketKind::Connect,
                        &assigned.to_le_bytes(),
                        socket,
                        now_ms,
                    );
                }
            }
            Handshake::Done => {
                if self.ack_due || now_ms.saturating_sub(self.last_send_ms) >= config.heartbeat_ms
                {
                    // Acknowledge received data promptly (even when there is nothing to send) or
                    // refresh the peer's keep-alive timer when the link is idle.
                    self.send_control(PacketKind::KeepAlive, &[], socket, now_ms);
                }
            }
        }

        self.flush(socket, config, now_ms);
        PeerTimer::None
    }

    /// Processes the frames of a fresh (not duplicate) Data datagram and appends delivered
    /// messages to `out`. Returns `Err(reason)` when the peer must be disconnected; messages
    /// already appended to `out` before the error stay appended and keep matching `messages_recv`.
    pub fn handle_frames(
        &mut self,
        frames: &[FrameSlice<'_>],
        config: &TransportConfig,
        now_ms: u64,
        out: &mut Vec<(Channel, Vec<u8>)>,
    ) -> Result<(), &'static str> {
        let result = self.handle_frames_inner(frames, config, now_ms, out);
        // Reassembly evictions release memory for other messages; account them as dropped.
        let evicted = self.reassembly.take_evicted();
        self.stats.dropped += evicted;
        result
    }

    fn handle_frames_inner(
        &mut self,
        frames: &[FrameSlice<'_>],
        config: &TransportConfig,
        now_ms: u64,
        out: &mut Vec<(Channel, Vec<u8>)>,
    ) -> Result<(), &'static str> {
        for frame in frames {
            if frame.is_fragmented() {
                if frame.channel.is_reliable()
                    && self.channel(frame.channel).is_duplicate(frame.message_id)
                {
                    self.stats.dropped += 1;
                    continue;
                }
                let outcome = self.reassembly.insert(
                    frame.channel,
                    frame.message_id,
                    frame.frag_index,
                    frame.frag_count,
                    frame.payload.to_vec(),
                    now_ms,
                );
                match outcome {
                    ReassemblyOutcome::Complete(payload) => {
                        self.stats.fragments_recv += 1;
                        self.deliver_message(frame.channel, frame.message_id, payload, config, out)?;
                    }
                    ReassemblyOutcome::Partial => {
                        self.stats.fragments_recv += 1;
                    }
                    ReassemblyOutcome::Duplicate => {
                        self.stats.dropped += 1;
                    }
                    ReassemblyOutcome::Rejected | ReassemblyOutcome::OverBudget => {
                        self.stats.dropped += 1;
                        if frame.channel.is_reliable() {
                            // Plan 66 T4: confirmed fragments of a reliable message can no
                            // longer be completed; report an explicit channel error instead of
                            // silently stalling the stream (the session reconnects).
                            return Err(REASON_REASSEMBLY_FAILED);
                        }
                    }
                }
            } else {
                if frame.frag_index != 0 || frame.frag_count != 1 {
                    self.stats.dropped += 1;
                    continue;
                }
                self.deliver_message(
                    frame.channel,
                    frame.message_id,
                    frame.payload.to_vec(),
                    config,
                    out,
                )?;
            }
        }
        Ok(())
    }

    fn deliver_message(
        &mut self,
        channel: Channel,
        message_id: u32,
        payload: Vec<u8>,
        config: &TransportConfig,
        out: &mut Vec<(Channel, Vec<u8>)>,
    ) -> Result<(), &'static str> {
        let mut ready: Vec<Vec<u8>> = Vec::new();
        let outcome = self.channel(channel).push(
            message_id,
            payload,
            &mut ready,
            config.max_ordered_messages,
            config.max_ordered_bytes,
        );
        match outcome {
            PushOutcome::Duplicate | PushOutcome::Stale => {
                self.stats.dropped += 1;
            }
            PushOutcome::Overflow => return Err(REASON_ORDERED_OVERFLOW),
            PushOutcome::Delivered | PushOutcome::Buffered => {}
        }
        self.stats.messages_recv += ready.len() as u64;
        for message in ready {
            out.push((channel, message));
        }
        Ok(())
    }

    /// Drops incomplete reassemblies that made no progress within the configured TTL. Unreliable
    /// assemblies expire silently (counted in `dropped`); a reliable assembly that timed out
    /// returns [`REASON_REASSEMBLY_TIMEOUT`] because its confirmed fragments can no longer be
    /// completed (plan 66 T4).
    pub fn expire_reassemblies(&mut self, now_ms: u64) -> Result<usize, &'static str> {
        let expired = self.reassembly.expire(now_ms);
        self.stats.dropped += expired.dropped as u64;
        self.stats.dropped += self.reassembly.take_evicted();
        if expired.reliable {
            return Err(REASON_REASSEMBLY_TIMEOUT);
        }
        Ok(expired.dropped)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn addr() -> SocketAddr {
        "127.0.0.1:27015".parse().expect("valid address")
    }

    fn peer_state(config: &TransportConfig) -> PeerState {
        PeerState::new(PeerId::FIRST_CLIENT, addr(), Handshake::Done, 0, config)
    }

    fn client_state(config: &TransportConfig) -> PeerState {
        PeerState::new(PeerId::SERVER, addr(), Handshake::Connecting, 0, config)
    }

    #[test]
    fn ack_bitfield_tracks_new_duplicate_and_reordered_packets() {
        let config = TransportConfig::default();
        let mut peer = peer_state(&config);
        assert!(peer.observe_seq(0));
        assert!(!peer.observe_seq(0));
        assert_eq!((peer.recv_ack, peer.recv_ack_bits), (0, 0));
        assert!(peer.observe_seq(1));
        assert_eq!((peer.recv_ack, peer.recv_ack_bits), (1, 0b1));
        assert!(peer.observe_seq(4));
        assert_eq!((peer.recv_ack, peer.recv_ack_bits), (4, 0b1100));
        // Reordered old packet: new but behind the ack.
        assert!(peer.observe_seq(2));
        assert_eq!((peer.recv_ack, peer.recv_ack_bits), (4, 0b1110));
        assert!(!peer.observe_seq(2));
        // Too old (beyond the 32-packet window).
        assert!(!peer.observe_seq(0));
        assert!(peer.observe_seq(100));
        assert_eq!(peer.recv_ack, 100);
        assert_eq!(peer.recv_ack_bits, 0);
        assert!(peer.observe_seq(99));
        assert_eq!(peer.recv_ack_bits, 0b1);
        // Advancing by more than 32 resets the bits.
        assert!(peer.observe_seq(200));
        assert_eq!(peer.recv_ack_bits, 0);
        assert!(peer.observe_seq(200 - 32));
        assert_eq!(peer.recv_ack_bits, 1 << 31);
    }

    #[test]
    fn observe_seq_edge_values_do_not_panic() {
        let config = TransportConfig::default();
        let mut peer = peer_state(&config);
        assert!(peer.observe_seq(0));
        // Exactly half the range ahead/behind: ambiguous → duplicate, no overflow.
        assert!(!peer.observe_seq(0x8000_0000));
        assert_eq!((peer.recv_ack, peer.recv_ack_bits), (0, 0));
        // Largest unambiguous "newer" step.
        assert!(peer.observe_seq(0x7FFF_FFFF));
        assert_eq!(peer.recv_ack, 0x7FFF_FFFF);
        // 0 is now exactly half the range behind → not acknowledged, no panic.
        assert!(!peer.observe_seq(0));
        // An old packet just inside the window still sets its bit.
        assert!(peer.observe_seq(0x7FFF_FFFF - 31));
        assert_eq!(peer.recv_ack_bits, 1 << 30);
        // Wrap boundary: next seq wraps to 0 and is accepted.
        assert!(peer.observe_seq(0xFFFF_FFFE));
        assert_eq!(peer.recv_ack, 0xFFFF_FFFE);
        assert!(peer.observe_seq(0));
        assert_eq!(peer.recv_ack, 0);
        // 0x8000_0000 away from 0 again → duplicate, never a panic.
        assert!(!peer.observe_seq(0x8000_0000));
        assert!(peer.observe_seq(0xFFFF_FFFF));
        assert_eq!(peer.recv_ack, 0);
        assert_eq!(peer.recv_ack_bits, 0b11);
    }

    #[test]
    fn apply_ack_edge_values_do_not_panic() {
        let config = TransportConfig::default();
        let mut peer = peer_state(&config);
        let frame = |id: u32| OutgoingFrame {
            channel: Channel::ReliableOrdered,
            message_id: id,
            frag_index: 0,
            frag_count: 1,
            payload: b"x".to_vec(),
            attempts: 0,
        };
        for seq in [0u32, 1, 0x8000_0000, 0xFFFF_FFFF] {
            peer.in_flight.insert(
                seq,
                SentPacket {
                    sent_at_ms: 0,
                    last_sent_at_ms: 0,
                    timeouts: 0,
                    retransmitted: false,
                    frames: vec![frame(seq)],
                },
            );
        }
        // ack == 1 confirms seq 1 and seq 0 (bit 0); 0x8000_0000 and 0xFFFF_FFFF stay in flight.
        peer.apply_ack(1, 0b1, 10);
        assert_eq!(peer.in_flight_frames(), 2);
        assert!(peer.in_flight.contains_key(&0x8000_0000));
        assert!(peer.in_flight.contains_key(&0xFFFF_FFFF));
        // Half-range away from 0x8000_0000: ack 0x8000_0000 confirms only that packet, the
        // wrapped 0xFFFF_FFFF stays in flight.
        peer.apply_ack(0x8000_0000, 0, 20);
        assert_eq!(peer.in_flight_frames(), 1);
        assert!(peer.in_flight.contains_key(&0xFFFF_FFFF));
        // Wrapped ack confirms 0xFFFF_FFFF with bit 0 (seq 0xFFFF_FFFE was never sent).
        peer.apply_ack(0, 0b1, 30);
        assert_eq!(peer.in_flight_frames(), 0);
    }

    #[test]
    fn apply_ack_drops_in_flight_frames_and_tracks_rtt() {
        let config = TransportConfig::default();
        let mut peer = peer_state(&config);
        peer.in_flight.insert(
            10,
            SentPacket {
                sent_at_ms: 100,
                last_sent_at_ms: 100,
                timeouts: 0,
                retransmitted: false,
                frames: vec![OutgoingFrame {
                    channel: Channel::ReliableOrdered,
                    message_id: 0,
                    frag_index: 0,
                    frag_count: 1,
                    payload: b"a".to_vec(),
                    attempts: 0,
                }],
            },
        );
        peer.in_flight.insert(
            11,
            SentPacket {
                sent_at_ms: 100,
                last_sent_at_ms: 100,
                timeouts: 0,
                retransmitted: false,
                frames: vec![OutgoingFrame {
                    channel: Channel::ReliableOrdered,
                    message_id: 1,
                    frag_index: 0,
                    frag_count: 1,
                    payload: b"b".to_vec(),
                    attempts: 0,
                }],
            },
        );
        assert_eq!(peer.in_flight_frames(), 2);
        // Ack 11 with bit 0 set for packet 10.
        peer.apply_ack(11, 0b1, 140);
        assert_eq!(peer.in_flight_frames(), 0);
        assert_eq!(peer.rtt_ms(), Some(40.0));
        // EMA with weight 1/8.
        peer.in_flight.insert(
            12,
            SentPacket {
                sent_at_ms: 200,
                last_sent_at_ms: 200,
                timeouts: 0,
                retransmitted: false,
                frames: vec![OutgoingFrame {
                    channel: Channel::ReliableUnordered,
                    message_id: 0,
                    frag_index: 0,
                    frag_count: 1,
                    payload: b"c".to_vec(),
                    attempts: 0,
                }],
            },
        );
        peer.apply_ack(12, 0, 200);
        assert!((peer.rtt_ms().unwrap() - (40.0 * 7.0) / 8.0).abs() < 1e-4);
        // Retransmitted packets do not contribute RTT samples.
        peer.in_flight.insert(
            13,
            SentPacket {
                sent_at_ms: 300,
                last_sent_at_ms: 300,
                timeouts: 1,
                retransmitted: true,
                frames: Vec::new(),
            },
        );
        let before = peer.rtt_ms().unwrap();
        peer.apply_ack(13, 0, 500);
        assert_eq!(peer.rtt_ms().unwrap(), before);
        assert_eq!(peer.in_flight_frames(), 0);
    }

    #[test]
    fn retransmit_interval_follows_rtt_with_a_floor() {
        let config = TransportConfig::new().with_timeouts(50, 500, 5000);
        let mut peer = peer_state(&config);
        // No RTT sample yet: the first exchange gets `INITIAL_RTO_FACTOR` times the base.
        assert_eq!(
            peer.retransmit_interval_ms(&config),
            50 * INITIAL_RTO_FACTOR
        );
        peer.rtt_valid = true;
        peer.stats.rtt_ms_estimate = 10.0;
        assert_eq!(peer.retransmit_interval_ms(&config), 50);
        peer.stats.rtt_ms_estimate = 80.0;
        assert_eq!(peer.retransmit_interval_ms(&config), 160);
    }

    fn test_socket() -> DatagramSocket {
        DatagramSocket::bind("127.0.0.1:0", crate::config::LinkFaults::new()).unwrap()
    }

    #[test]
    fn retransmission_reuses_the_sequence_number_and_backs_off() {
        let config = TransportConfig::new().with_timeouts(20, 5_000, 5_000);
        let mut peer = peer_state(&config);
        let mut socket = test_socket();
        peer.queue_send(Channel::ReliableOrdered, b"one", &config, &mut socket, 0)
            .unwrap();
        assert_eq!(peer.in_flight_frames(), 1);
        assert!(peer.in_flight.contains_key(&0));
        // No RTT sample: the initial interval is 5 * 20 = 100 ms.
        peer.poll_timers(&mut socket, &config, 99);
        assert_eq!(peer.stats.retransmits, 0);
        assert_eq!(peer.stats.packets_sent, 1);
        // Timeout: the same datagram number is retransmitted (same `seq`).
        peer.poll_timers(&mut socket, &config, 100);
        assert_eq!(peer.stats.retransmits, 1);
        assert_eq!(peer.stats.packets_sent, 2);
        assert_eq!(peer.in_flight.len(), 1);
        let sent = peer.in_flight.get(&0).unwrap();
        assert!(sent.retransmitted);
        assert_eq!(sent.timeouts, 1);
        assert_eq!(sent.frames[0].attempts, 1);
        assert_eq!(sent.last_sent_at_ms, 100);
        // Next timeout after the doubled interval (2 * 100 ms), then the capped one.
        peer.poll_timers(&mut socket, &config, 299);
        assert_eq!(peer.stats.retransmits, 1);
        peer.poll_timers(&mut socket, &config, 300);
        assert_eq!(peer.stats.retransmits, 2);
        assert_eq!(peer.stats.packets_sent, 3);
        assert_eq!(peer.in_flight.get(&0).unwrap().timeouts, 2);
        let capped_at = 300 + 100 * (1u64 << RTO_BACKOFF_MAX_SHIFT);
        peer.poll_timers(&mut socket, &config, capped_at - 1);
        assert_eq!(peer.stats.retransmits, 2);
        peer.poll_timers(&mut socket, &config, capped_at);
        assert_eq!(peer.stats.retransmits, 3);
        assert_eq!(peer.in_flight.len(), 1);
        assert_eq!(peer.in_flight.get(&0).unwrap().timeouts, 3);
        assert_eq!(peer.in_flight.get(&0).unwrap().frames[0].attempts, 3);
        // The acknowledgement of the original (now retransmitted) datagram closes the frames.
        let rtt_before = peer.rtt_ms();
        peer.apply_ack(0, 0, 400);
        assert_eq!(peer.in_flight_frames(), 0);
        assert_eq!(
            peer.rtt_ms(),
            rtt_before,
            "retransmitted datagrams give no RTT sample"
        );
        // A late/repeated acknowledgement confirms nothing else: the next datagram stays.
        peer.queue_send(Channel::ReliableOrdered, b"two", &config, &mut socket, 400)
            .unwrap();
        assert!(peer.in_flight.contains_key(&1));
        peer.apply_ack(0, 0, 420);
        assert!(
            peer.in_flight.contains_key(&1),
            "a stale ACK must not confirm another message"
        );
        assert_eq!(peer.in_flight_frames(), 1);
        peer.apply_ack(1, 0, 420);
        assert_eq!(peer.in_flight_frames(), 0);
    }

    #[test]
    fn retransmission_and_ack_work_across_sequence_wrap() {
        let config = TransportConfig::new().with_timeouts(20, 5_000, 5_000);
        let mut peer = peer_state(&config);
        let mut socket = test_socket();
        peer.next_packet_seq = 0xFFFF_FFFE;
        for id in 0..3u8 {
            peer.queue_send(
                Channel::ReliableOrdered,
                &[id],
                &config,
                &mut socket,
                0,
            )
            .unwrap();
        }
        let seqs: Vec<u32> = peer.in_flight.keys().copied().collect();
        assert_eq!(seqs, vec![0, 0xFFFF_FFFE, 0xFFFF_FFFF]);
        assert_eq!(peer.in_flight_frames(), 3);
        // Retransmission across the wrap keeps each sequence number.
        peer.poll_timers(&mut socket, &config, 100);
        assert_eq!(peer.stats.retransmits, 3);
        assert_eq!(
            peer.in_flight.keys().copied().collect::<Vec<_>>(),
            seqs
        );
        // An acknowledgement that wraps names all three datagrams.
        peer.apply_ack(0, 0b11, 150);
        assert_eq!(peer.in_flight_frames(), 0);
    }

    #[test]
    fn retransmission_uses_a_fresh_seq_when_the_ack_window_moved_past_it() {
        let config = TransportConfig::new().with_timeouts(20, 5_000, 5_000);
        let mut peer = peer_state(&config);
        let mut socket = test_socket();
        peer.queue_send(Channel::ReliableOrdered, b"lost", &config, &mut socket, 0)
            .unwrap();
        // The peer acknowledged 41 newer datagrams: its 32-bit bitmap can no longer name
        // seq 0, so it must be resent under a fresh sequence number.
        peer.apply_ack(41, 0, 10);
        assert!(peer.in_flight.contains_key(&0));
        peer.poll_timers(&mut socket, &config, 100);
        assert!(!peer.in_flight.contains_key(&0));
        assert_eq!(peer.in_flight.len(), 1);
        assert_eq!(peer.in_flight_frames(), 1);
        assert_eq!(peer.stats.retransmits, 1);
        let (&new_seq, packet) = peer.in_flight.iter().next().unwrap();
        assert_eq!(new_seq, 1);
        assert!(packet.retransmitted);
        assert_eq!(packet.frames[0].attempts, 1);
    }

    #[test]
    fn rate_limit_drops_packets_over_the_window() {
        let mut peer = peer_state(&TransportConfig::default());
        for _ in 0..5 {
            assert!(peer.allow_incoming(0, 5));
        }
        assert!(!peer.allow_incoming(0, 5));
        assert!(!peer.allow_incoming(999, 5));
        assert!(peer.allow_incoming(1_000, 5));
        assert!(peer.allow_incoming(0, 0), "limit 0 disables the check");
    }

    #[test]
    fn oversized_payload_is_rejected_before_consuming_the_message_id() {
        let config = TransportConfig::new()
            .with_timeouts(20, 100, 5000)
            .with_max_fragments(2);
        let mut peer = peer_state(&config);
        let mut socket =
            DatagramSocket::bind("127.0.0.1:0", crate::config::LinkFaults::new()).unwrap();
        let max = config.max_payload();
        let oversized = vec![0u8; max + 1];
        assert_eq!(
            peer.queue_send(Channel::ReliableOrdered, &oversized, &config, &mut socket, 0),
            Err(TransportError::PayloadTooLarge { len: max + 1, max })
        );
        assert_eq!(peer.next_message_id, [0; 4]);
        assert_eq!(peer.stats.messages_sent, 0);
        assert!(peer.pending.is_empty());
        assert_eq!(peer.pending_bytes, 0);

        // A valid message gets id 0 and its frames.
        let ok = vec![7u8; max];
        peer.queue_send(Channel::ReliableOrdered, &ok, &config, &mut socket, 0)
            .unwrap();
        assert_eq!(peer.next_message_id[Channel::ReliableOrdered.as_u8() as usize], 1);
        assert_eq!(peer.stats.messages_sent, 1);
        assert_eq!(
            peer.stats.fragments_sent,
            2,
            "a max-size message is exactly two fragments"
        );
    }

    #[test]
    fn send_queue_is_bounded_when_rate_limited() {
        let mut config = TransportConfig::new().with_timeouts(20, 100, 5000);
        config.rate_limit_pps = 1;
        config.max_pending_bytes = 40;
        let mut peer = peer_state(&config);
        let mut socket = DatagramSocket::bind("127.0.0.1:0", crate::config::LinkFaults::new()).unwrap();
        // Same-millisecond sends: the rate window allows exactly one datagram per second.
        // payload of 10 bytes → frame wire cost 18 bytes.
        peer.queue_send(Channel::Unreliable, &[1u8; 10], &config, &mut socket, 0)
            .unwrap();
        assert_eq!(peer.pending_bytes, 0, "the first datagram is sent immediately");
        peer.queue_send(Channel::Unreliable, &[2u8; 10], &config, &mut socket, 0)
            .unwrap();
        assert_eq!(peer.pending_bytes, 18, "rate limited: frame stays queued");
        peer.queue_send(Channel::Unreliable, &[3u8; 10], &config, &mut socket, 0)
            .unwrap();
        assert_eq!(peer.pending_bytes, 36);
        // 36 + 18 > 40 → backpressure, no state change.
        let before_messages = peer.stats.messages_sent;
        let before_pending = peer.stats.packets_sent;
        assert_eq!(
            peer.queue_send(Channel::Unreliable, &[4u8; 10], &config, &mut socket, 0),
            Err(TransportError::Other(SEND_QUEUE_FULL.to_owned()))
        );
        assert_eq!(peer.stats.messages_sent, before_messages);
        assert_eq!(peer.stats.packets_sent, before_pending);
        assert_eq!(peer.pending_bytes, 36);
        assert_eq!(peer.pending.len(), 2);

        // After the rate window rolls over the queued frames are flushed by the timers.
        peer.poll_timers(&mut socket, &config, 1_000);
        assert_eq!(peer.pending_bytes, 0);
        assert_eq!(peer.pending.len(), 0);
        assert_eq!(peer.stats.packets_sent, 3);
    }

    #[test]
    fn handshake_phases_drive_the_retry_kind() {
        let mut config = TransportConfig::new().with_timeouts(20, 50, 5000);
        config.connect_retry_ms = 10;
        let mut peer = client_state(&config);
        assert!(!peer.is_connected());
        let mut socket = DatagramSocket::bind("127.0.0.1:0", crate::config::LinkFaults::new()).unwrap();
        // Connecting: sends Connect at t=10; Confirming: sends Connect with the assigned id.
        peer.poll_timers(&mut socket, &config, 10);
        assert_eq!(peer.handshake, Handshake::Connecting);
        assert_eq!(peer.stats.packets_sent, 1);
        peer.handshake = Handshake::Confirming(7);
        peer.last_recv_ms = 10;
        peer.poll_timers(&mut socket, &config, 20);
        assert_eq!(peer.stats.packets_sent, 2);
        assert_eq!(peer.handshake, Handshake::Confirming(7));
        // Done: keep-alive is used instead of Connect.
        peer.handshake = Handshake::Done;
        peer.last_recv_ms = 20;
        peer.last_send_ms = 20;
        peer.poll_timers(&mut socket, &config, 70);
        assert_eq!(peer.stats.packets_sent, 3);
        assert!(peer.is_connected());
    }

    // -------------------------------------------------------------------------------------
    // Plan 66 T3/T5: sender windows and the intermediate acknowledgement.
    // -------------------------------------------------------------------------------------

    #[test]
    fn reliable_message_window_bounds_the_outstanding_span() {
        let config = TransportConfig::new().with_timeouts(20, 5_000, 5_000);
        let mut peer = peer_state(&config);
        let mut socket = test_socket();
        let channel = Channel::ReliableUnordered;
        let slot = channel.as_u8() as usize;
        // 256 outstanding messages (ids 0..=255) are accepted; reliable datagrams beyond the
        // 32-datagram window stay queued in `pending` but their ids count as outstanding.
        for id in 0..256u32 {
            peer.queue_send(channel, &[0u8; 8], &config, &mut socket, 0)
                .unwrap_or_else(|error| panic!("message {id} must be accepted: {error}"));
        }
        assert_eq!(peer.outstanding[slot].len(), 256);
        assert_eq!(peer.in_flight.len(), 32, "reliable datagram window");
        assert_eq!(peer.oldest_unacked[slot], 0);
        // The 257th message (id 256) would be 256 ahead of message 0: refused.
        assert_eq!(
            peer.queue_send(channel, &[0u8; 8], &config, &mut socket, 0),
            Err(TransportError::Other(SEND_QUEUE_FULL.to_owned()))
        );
        assert_eq!(peer.next_message_id[slot], 256, "rejected send consumed no id");
        // Acknowledging message 0 (datagram seq 0) advances the oldest unacked to 1 → 256 - 1 =
        // 255 < DEDUP_WINDOW → the next message is accepted.
        peer.apply_ack(0, 0, 10);
        assert_eq!(peer.oldest_unacked[slot], 1);
        peer.queue_send(channel, &[0u8; 8], &config, &mut socket, 0)
            .expect("message 256 must be accepted after message 0 was acknowledged");
        assert_eq!(peer.next_message_id[slot], 257);
    }

    #[test]
    fn reliable_message_window_wraps_with_the_message_ids() {
        let config = TransportConfig::new().with_timeouts(20, 5_000, 5_000);
        let mut peer = peer_state(&config);
        let mut socket = test_socket();
        let channel = Channel::ReliableOrdered;
        let slot = channel.as_u8() as usize;
        let start = u32::MAX - 1;
        peer.next_message_id[slot] = start;
        peer.oldest_unacked[slot] = start;
        for step in 0..256u32 {
            peer.queue_send(channel, &[0u8; 8], &config, &mut socket, 0)
                .unwrap_or_else(|error| panic!("message at step {step} must be accepted: {error}"));
        }
        assert_eq!(peer.next_message_id[slot], start.wrapping_add(256));
        assert_eq!(
            peer.queue_send(channel, &[0u8; 8], &config, &mut socket, 0),
            Err(TransportError::Other(SEND_QUEUE_FULL.to_owned()))
        );
        // Datagram 0 carries message `u32::MAX - 1`; datagram 1 carries `u32::MAX`.
        peer.apply_ack(0, 0, 10);
        assert_eq!(peer.oldest_unacked[slot], u32::MAX);
        peer.queue_send(channel, &[0u8; 8], &config, &mut socket, 0)
            .expect("the wrapped window admits one more message");
        peer.apply_ack(1, 0, 20);
        assert_eq!(
            peer.oldest_unacked[slot],
            0,
            "oldest unacked advances across the u32 wrap"
        );
    }

    #[test]
    fn intermediate_ack_is_requested_before_a_received_number_falls_out() {
        let config = TransportConfig::default();
        let mut peer = peer_state(&config);
        // Nothing received yet: never needed.
        assert!(!peer.needs_intermediate_ack(0));
        // Receive seqs 0..=31 (contiguous): the whole range fits the 33-number bitmap.
        for seq in 0..=31u32 {
            assert!(peer.observe_seq(seq));
        }
        assert_eq!(peer.recv_ack, 31);
        assert!(peer.recv_ack_bits != 0);
        // Observing 32 would drop nothing yet: the bitmap [32..0] still names 0.
        assert!(!peer.needs_intermediate_ack(32));
        assert!(peer.observe_seq(32));
        // Observing 33 would drop number 0 from the bitmap, and 0 was never reported.
        assert!(peer.needs_intermediate_ack(33));
        // After reporting (what a send does), the same observation is safe: 0 is named.
        peer.note_ack_reported();
        assert!(!peer.needs_intermediate_ack(33));
        assert!(peer.observe_seq(33));
        // Continuing: the next intermediate ack is due when the oldest received number of the
        // post-report batch (number 1) would fall out, i.e. at seq 34 + 32 = 66.
        for seq in 34..=66u32 {
            if seq < 66 {
                assert!(!peer.needs_intermediate_ack(seq), "seq {seq} must not trigger");
                assert!(peer.observe_seq(seq));
            }
        }
        assert!(peer.needs_intermediate_ack(66));
    }

    #[test]
    fn full_reliable_window_does_not_block_unreliable_traffic() {
        // Two reliable datagrams in flight; further reliable frames wait in `pending`, while
        // unreliable frames are still flushed into their own datagrams.
        let config = TransportConfig::new()
            .with_timeouts(20, 5_000, 5_000)
            .with_send_window_datagrams(2);
        let mut peer = peer_state(&config);
        let mut socket = test_socket();
        for tag in 0..3u8 {
            peer.queue_send(
                Channel::ReliableOrdered,
                &vec![tag; 1000],
                &config,
                &mut socket,
                0,
            )
            .expect("reliable send");
        }
        assert_eq!(peer.in_flight.len(), 2, "reliable datagram window is 2");
        assert_eq!(peer.pending.len(), 1, "the third reliable datagram waits");
        let packets_before = peer.stats.packets_sent;
        peer.queue_send(Channel::Unreliable, b"input", &config, &mut socket, 0)
            .expect("unreliable input must still be accepted");
        assert_eq!(
            peer.stats.packets_sent,
            packets_before + 1,
            "the unreliable frame is sent while the reliable window is full"
        );
        assert_eq!(peer.pending.len(), 1, "only the reliable frame stays queued");
        assert!(
            peer.pending.front().is_some_and(|frame| frame.channel.is_reliable()),
            "the deferred frame is the reliable one"
        );
        // Acknowledging one reliable datagram opens a slot: the deferred frame goes out.
        peer.apply_ack(0, 0, 10);
        peer.poll_timers(&mut socket, &config, 10);
        assert_eq!(peer.pending.len(), 0, "flush on the timer tick sends the frame");
        assert_eq!(peer.in_flight.len(), 2);
    }

    #[test]
    fn reliable_backlog_keeps_the_reserved_budget_for_unreliable_input() {
        // Budget 4096 bytes, 1024 reserved for unreliable traffic -> reliable limit 3072.
        let config = TransportConfig::new()
            .with_timeouts(20, 5_000, 5_000)
            .with_max_pending_bytes(4096)
            .with_reserved_send_bytes(1024);
        let mut peer = peer_state(&config);
        let mut socket = test_socket();
        // Each 1000-byte reliable message costs 1008 wire bytes (in flight or pending).
        for _ in 0..3 {
            peer.queue_send(Channel::ReliableOrdered, &[0u8; 1000], &config, &mut socket, 0)
                .expect("three reliable messages fit 3 * 1008 <= 3072");
        }
        assert_eq!(peer.in_flight_bytes, 3 * 1008);
        // A fourth reliable message would exceed the reliable limit: backpressure.
        assert_eq!(
            peer.queue_send(Channel::ReliableOrdered, &[0u8; 1000], &config, &mut socket, 0),
            Err(TransportError::Other(SEND_QUEUE_FULL.to_owned()))
        );
        // The reserved part still accepts unreliable/input frames (total 3024 + 48 <= 4096).
        peer.queue_send(Channel::Unreliable, &[7u8; 40], &config, &mut socket, 0)
            .expect("input must fit into the reserved part of the budget");
    }
}
