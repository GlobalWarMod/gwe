//! Per-peer protocol state: outgoing frame queue, ack/retransmit/RTT bookkeeping, channel
//! receive state and timers.

use std::collections::{BTreeMap, VecDeque};
use std::net::SocketAddr;

use gwe_net::{Channel, PeerId};

use crate::channels::{ChannelRecv, PushOutcome};
use crate::config::{
    TransportConfig, MAX_DATAGRAM_LEN, MAX_FRAGMENT_PAYLOAD, MAX_FRAME_PAYLOAD,
};
use crate::packet::{self, frame_wire_len, FrameSlice, PacketKind, PacketWriter};
use crate::reassembly::{Reassemblies, ReassemblyOutcome};
use crate::socket::DatagramSocket;
use crate::stats::{Counters, PeerStats};

/// Disconnect reason: no datagrams from the peer within `timeout_ms`.
pub const REASON_TIMEOUT: &str = "timeout";
/// Disconnect reason: a frame exceeded `max_retransmits` without being acknowledged.
pub const REASON_RETRANSMIT_LIMIT: &str = "retransmit limit";
/// Disconnect reason: the `ReliableOrdered` reorder buffer overflowed (`max_ordered_messages`).
pub const REASON_ORDERED_OVERFLOW: &str = "ordered buffer overflow";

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
    /// `true` once the handshake completed.
    pub connected: bool,
    /// Next datagram sequence number to assign.
    pub next_packet_seq: u32,
    /// Next per-channel `message_id`.
    next_message_id: [u32; 4],
    /// Frames waiting to be packed into datagrams.
    pending: VecDeque<OutgoingFrame>,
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
    /// Time of the last valid datagram received from the peer.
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
    /// Creates fresh state for `peer` reachable at `addr`. `connected` is `false` for the client
    /// side of a pending handshake.
    pub fn new(
        peer: PeerId,
        addr: SocketAddr,
        connected: bool,
        now_ms: u64,
        config: &TransportConfig,
    ) -> Self {
        Self {
            peer,
            addr,
            connected,
            next_packet_seq: 0,
            next_message_id: [0; 4],
            pending: VecDeque::new(),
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
    pub fn observe_seq(&mut self, seq: u32) -> bool {
        if !self.recv_any {
            self.recv_any = true;
            self.recv_ack = seq;
            self.recv_ack_bits = 0;
            return true;
        }
        let diff = seq.wrapping_sub(self.recv_ack) as i32;
        if diff > 0 {
            let shift = diff as u32;
            if shift >= 32 {
                self.recv_ack_bits = if shift == 32 { 1u32 << 31 } else { 0 };
            } else {
                self.recv_ack_bits = (self.recv_ack_bits << shift) | (1u32 << (shift - 1));
            }
            self.recv_ack = seq;
            true
        } else if diff == 0 {
            false
        } else {
            let age = (-diff) as u32;
            if age > 32 {
                return false;
            }
            let bit = 1u32 << (age - 1);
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
            let diff = ack.wrapping_sub(seq) as i32;
            let is_acked = if diff == 0 {
                true
            } else if diff > 0 {
                let age = diff as u32;
                age <= 32 && (ack_bits & (1u32 << (age - 1))) != 0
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

    /// Sends a control packet (`Connect`, `ConnectAck`, `KeepAlive`, `Disconnect`).
    pub fn send_control(
        &mut self,
        kind: PacketKind,
        extra: &[u8],
        socket: &mut DatagramSocket,
        counters: &mut Counters,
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
        counters.control_packets_sent += 1;
        counters.control_bytes_sent += len as u64;
        if !delivered {
            counters.dropped += 1;
        }
    }

    /// Queues one message on `channel` (fragmenting it when it does not fit into one frame) and
    /// flushes the send queue to the socket.
    pub fn queue_send(
        &mut self,
        channel: Channel,
        payload: &[u8],
        config: &TransportConfig,
        socket: &mut DatagramSocket,
        counters: &mut Counters,
        now_ms: u64,
    ) -> Result<(), gwe_net::TransportError> {
        let max = config.max_payload();
        if payload.len() > max {
            return Err(gwe_net::TransportError::PayloadTooLarge {
                len: payload.len(),
                max,
            });
        }
        let slot = channel.as_u8() as usize;
        let message_id = self.next_message_id[slot];
        self.next_message_id[slot] = message_id.wrapping_add(1);
        self.stats.messages_sent += 1;
        if payload.len() <= MAX_FRAME_PAYLOAD {
            self.pending.push_back(OutgoingFrame {
                channel,
                message_id,
                frag_index: 0,
                frag_count: 1,
                payload: payload.to_vec(),
                attempts: 0,
            });
        } else {
            let frag_count = payload.len().div_ceil(MAX_FRAGMENT_PAYLOAD);
            if frag_count > config.max_fragments_clamped() || frag_count > u16::MAX as usize {
                return Err(gwe_net::TransportError::PayloadTooLarge {
                    len: payload.len(),
                    max,
                });
            }
            for (index, chunk) in payload.chunks(MAX_FRAGMENT_PAYLOAD).enumerate() {
                self.pending.push_back(OutgoingFrame {
                    channel,
                    message_id,
                    frag_index: index as u16,
                    frag_count: frag_count as u16,
                    payload: chunk.to_vec(),
                    attempts: 0,
                });
                self.stats.fragments_sent += 1;
            }
        }
        self.flush(socket, config, counters, now_ms);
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
    pub fn flush(
        &mut self,
        socket: &mut DatagramSocket,
        config: &TransportConfig,
        counters: &mut Counters,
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
                    self.emit_packet(writer, frames, socket, counters, now_ms);
                }
                if !self.send_window_allows(config, now_ms) {
                    break;
                }
                current = Some((PacketWriter::new(), Vec::new()));
            }
            let Some(frame) = self.pending.pop_front() else {
                break;
            };
            let reliable = frame.channel.is_reliable();
            let (writer, frames) = current.as_mut().expect("packet started above");
            writer.push_frame(&frame.as_slice());
            if reliable {
                frames.push(frame);
            }
        }
        if let Some((writer, frames)) = current.take() {
            self.emit_packet(writer, frames, socket, counters, now_ms);
        }
    }

    fn emit_packet(
        &mut self,
        writer: PacketWriter,
        frames: Vec<OutgoingFrame>,
        socket: &mut DatagramSocket,
        counters: &mut Counters,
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
            counters.dropped += 1;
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
    /// 1. timeout (`timeout_ms` without any datagram from the peer);
    /// 2. retransmission of unacknowledged frames older than the effective interval;
    /// 3. `Connect` retry (client before the handshake) or keep-alive (`heartbeat_ms` without
    ///    sending anything).
    pub fn poll_timers(
        &mut self,
        socket: &mut DatagramSocket,
        config: &TransportConfig,
        counters: &mut Counters,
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
                self.pending.push_front(frame);
            }
        }

        if !self.connected {
            if now_ms.saturating_sub(self.last_handshake_ms) >= config.connect_retry_ms {
                self.send_control(PacketKind::Connect, &[], socket, counters, now_ms);
            }
        } else if self.ack_due || now_ms.saturating_sub(self.last_send_ms) >= config.heartbeat_ms {
            // Acknowledge received datagrams promptly (even when there is nothing to send) or
            // refresh the peer's keep-alive timer when the link is idle.
            self.send_control(PacketKind::KeepAlive, &[], socket, counters, now_ms);
        }

        self.flush(socket, config, counters, now_ms);
        PeerTimer::None
    }

    /// Processes the frames of a fresh (not duplicate) Data datagram and appends delivered
    /// messages to `out`. Returns `Err(reason)` when the peer must be disconnected.
    pub fn handle_frames(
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
        PeerState::new(PeerId::FIRST_CLIENT, addr(), true, 0, config)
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
}
