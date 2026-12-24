//! Per-peer protocol state: outgoing frame queue, ack/retransmit/RTT bookkeeping, channel
//! receive state, handshake phase and timers.

use std::collections::{BTreeMap, VecDeque};
use std::net::SocketAddr;

use gwe_net::{Channel, PeerId, TransportError};

use crate::channels::{ChannelRecv, PushOutcome};
use crate::config::{
    TransportConfig, FRAGMENT_HEADER_EXTRA, FRAME_HEADER_LEN, MAX_DATAGRAM_LEN,
    MAX_FRAGMENT_PAYLOAD, MAX_FRAME_PAYLOAD,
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
/// Text of the `TransportError::Other` returned by `send` when the outgoing frame queue (stalled
/// by `rate_limit_pps`) would exceed `TransportConfig::max_pending_bytes`.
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
    /// `connect_retry_ms` (proof of liveness) until the server answers with another
    /// `ConnectAck`. `Connected` has not been emitted yet.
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
struct SentPacket {
    sent_at_ms: u64,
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
    /// Frames waiting to be packed into datagrams.
    pending: VecDeque<OutgoingFrame>,
    /// Wire bytes currently queued in `pending`.
    pending_bytes: usize,
    /// Reliable frames waiting for acknowledgement, keyed by datagram `seq`.
    in_flight: BTreeMap<u32, SentPacket>,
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
    /// A new datagram was received since the last packet sent: an acknowledgement is due.
    ack_due: bool,
    /// Per-peer statistics.
    pub stats: PeerStats,
    rtt_valid: bool,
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
            pending: VecDeque::new(),
            pending_bytes: 0,
            in_flight: BTreeMap::new(),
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
            ack_due: false,
            stats: PeerStats::default(),
            rtt_valid: false,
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
    /// frames and updates the RTT estimate (EMA with weight 1/8).
    pub fn apply_ack(&mut self, ack: u32, ack_bits: u32, now_ms: u64) {
        if self.in_flight.is_empty() {
            return;
        }
        let mut acked: Vec<(u32, u64, bool)> = Vec::new();
        for (&seq, sent) in &self.in_flight {
            let ahead = ack.wrapping_sub(seq);
            let is_acked = if ahead == 0 {
                true
            } else if ahead < HALF_RANGE {
                ahead <= 32 && (ack_bits & (1u32 << (ahead - 1))) != 0
            } else {
                false
            };
            if is_acked {
                acked.push((seq, sent.sent_at_ms, sent.retransmitted));
            }
        }
        if acked.is_empty() {
            return;
        }
        let mut sample: Option<u64> = None;
        for (seq, sent_at, retransmitted) in &acked {
            self.in_flight.remove(seq);
            if !retransmitted {
                let elapsed = now_ms.saturating_sub(*sent_at);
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

    /// Effective retransmit interval: `max(retransmit_ms, 2 * rtt_ms_estimate)`.
    pub fn retransmit_interval_ms(&self, config: &TransportConfig) -> u64 {
        let by_rtt = self
            .rtt_ms()
            .map(|rtt| (rtt * 2.0).ceil() as u64)
            .unwrap_or(0);
        config.retransmit_ms.max(by_rtt)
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
    /// While `rate_limit_pps` paces outgoing datagrams, queued frames are bounded by
    /// `TransportConfig::max_pending_bytes`; a send that would exceed it fails with
    /// [`TransportError::Other`] and [`SEND_QUEUE_FULL`].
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
        let pending_limit = config.max_pending_bytes.max(1);
        if self.pending_bytes.saturating_add(wire_cost) > pending_limit {
            return Err(TransportError::Other(SEND_QUEUE_FULL.to_owned()));
        }

        // Commit: consume the message id and account the message only now.
        let slot = channel.as_u8() as usize;
        let message_id = self.next_message_id[slot];
        self.next_message_id[slot] = message_id.wrapping_add(1);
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
    /// sends them. Reliable frames are remembered until acknowledged. When `rate_limit_pps`
    /// stops the flush, the remaining frames stay in `pending` (still bounded by
    /// `max_pending_bytes`) and are retried on the next timer tick.
    pub fn flush(
        &mut self,
        socket: &mut DatagramSocket,
        config: &TransportConfig,
        now_ms: u64,
    ) {
        if self.pending.is_empty() {
            return;
        }
        let mut current: Option<(PacketWriter, Vec<OutgoingFrame>)> = None;
        loop {
            let Some(front) = self.pending.front() else {
                break;
            };
            let fits = current
                .as_ref()
                .is_some_and(|(writer, _)| writer.len() + front.wire_len() <= MAX_DATAGRAM_LEN);
            if !fits {
                if let Some((writer, frames)) = current.take() {
                    self.emit_packet(writer, frames, socket, now_ms);
                }
                if !self.send_window_allows(config, now_ms) {
                    break;
                }
                current = Some((PacketWriter::new(), Vec::new()));
            }
            let Some(frame) = self.pending.pop_front() else {
                break;
            };
            self.pending_bytes = self.pending_bytes.saturating_sub(frame.wire_len());
            let reliable = frame.channel.is_reliable();
            let (writer, frames) = current.as_mut().expect("packet started above");
            writer.push_frame(&frame.as_slice());
            if reliable {
                frames.push(frame);
            }
        }
        if let Some((writer, frames)) = current.take() {
            self.emit_packet(writer, frames, socket, now_ms);
        }
    }

    fn emit_packet(
        &mut self,
        writer: PacketWriter,
        frames: Vec<OutgoingFrame>,
        socket: &mut DatagramSocket,
        now_ms: u64,
    ) {
        let seq = self.next_packet_seq;
        self.next_packet_seq = self.next_packet_seq.wrapping_add(1);
        let bytes = writer.finish(PacketKind::Data, seq, self.recv_ack, self.recv_ack_bits);
        let len = bytes.len();
        let retransmitted = frames.iter().any(|frame| frame.attempts > 0);
        let delivered = socket.send(self.addr, bytes, now_ms);
        self.last_send_ms = now_ms;
        self.ack_due = false;
        self.send_window_packets += 1;
        self.stats.packets_sent += 1;
        self.stats.bytes_sent += len as u64;
        if retransmitted {
            self.stats.retransmits += 1;
        }
        if !delivered {
            self.stats.dropped += 1;
        }
        if !frames.is_empty() {
            self.in_flight.insert(
                seq,
                SentPacket {
                    sent_at_ms: now_ms,
                    retransmitted,
                    frames,
                },
            );
        }
    }

    /// Runs per-peer timers and then flushes whatever was queued:
    /// 1. timeout (`timeout_ms` without any fresh datagram from the peer);
    /// 2. retransmission of unacknowledged frames older than the effective interval;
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

        let interval = self.retransmit_interval_ms(config);
        let mut expired: Vec<u32> = Vec::new();
        for (&seq, sent) in &self.in_flight {
            if now_ms.saturating_sub(sent.sent_at_ms) >= interval {
                expired.push(seq);
            }
        }
        for seq in expired {
            let Some(sent) = self.in_flight.remove(&seq) else {
                continue;
            };
            for mut frame in sent.frames.into_iter().rev() {
                if frame.attempts >= config.max_retransmits {
                    return PeerTimer::Disconnect(REASON_RETRANSMIT_LIMIT);
                }
                frame.attempts += 1;
                self.pending_bytes = self.pending_bytes.saturating_add(frame.wire_len());
                self.pending.push_front(frame);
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
                    ReassemblyOutcome::Duplicate | ReassemblyOutcome::Rejected => {
                        self.stats.dropped += 1;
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

    /// Drops incomplete reassemblies older than the configured TTL. Returns how many expired.
    pub fn expire_reassemblies(&mut self, now_ms: u64) -> usize {
        let expired = self.reassembly.expire(now_ms);
        self.stats.dropped += expired as u64;
        expired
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
        assert_eq!(peer.retransmit_interval_ms(&config), 50);
        peer.rtt_valid = true;
        peer.stats.rtt_ms_estimate = 10.0;
        assert_eq!(peer.retransmit_interval_ms(&config), 50);
        peer.stats.rtt_ms_estimate = 80.0;
        assert_eq!(peer.retransmit_interval_ms(&config), 160);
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
}
