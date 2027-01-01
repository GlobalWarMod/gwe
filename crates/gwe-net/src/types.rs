//! Core protocol types: protocol version, peer ids, ticks and channel kinds (D27, wave 21A).

use std::fmt;

/// Wire protocol version.
///
/// It is exchanged in the [`crate::messages::ClientHello`] handshake and prefixed to every packet
/// envelope ([`crate::messages::NetMessage::encode_envelope`]). Bump it on any incompatible change
/// of the message encoding or semantics.
///
/// * `1` — wave 21A: handshake, ping/pong, input, field-mask snapshot deltas, RPC, disconnect.
/// * `2` — wave 22A: snapshot deltas carry spawn/despawn lifecycle records (`spawns`,
///   `despawns`) and `SnapshotAck` (tag 11) acknowledges the applied snapshot baseline.
/// * `3` — wave 22B: `InputCommand` carries `run`/`sprint` in a validated flags byte, input
///   redundancy covers up to 32 commands per packet, and `PlayerStates` (tag 12) carries the
///   authoritative per-peer player simulation state (ack seq, position/velocity/angles).
/// * `4` — wave 22C: gameplay intents (`IntentPacket`, tag 13), server gameplay events
///   (`GameEventPacket`, tag 14) and intent refusals (`IntentReject`, tag 15); wave 23C
///   added resume messages (`ResumeHello`, tag 16; `SessionToken`, tag 17) as additive tags.
/// * `5` — plan 53 N2: split full snapshots (`SnapshotPart`, tag 18: build id, part index
///   and count, total bytes/spawns, checksum) so a full snapshot never exceeds the
///   transport payload limit; single-message full snapshots stay `Delta` (tag 7).
/// * `6` — plan 95 N3: `ClientHello::configs_hash` covers the versioned manifest of
///   effective game definitions (all normalized config sections, class resolution and
///   provider priorities) and the normalized `level.ltx` instead of the raw bytes of
///   `level.ltx` + `system.ltx`. The message layout is unchanged; older v5 peers are
///   rejected explicitly by the protocol version check.
/// * `7` - resumed SessionToken includes the authoritative gameplay intent boundary.
/// * `8` — `PlayerStates` carries the authoritative grounded gait cycle counter.
/// * `9` - prop interaction carries the requested spawn id and snapshots identify grab owners.
/// * `10` - interactive prop snapshots include grenades and blast events.
/// * `11` — timestamped grenade events and private health confirmations.
/// * `12` - NPC spawn identity and SmartCover presentation in snapshots.
/// * `13` - NPC presentation includes the authoritative last shot tick.
/// * `14` - NPC movement modes and authoritative airborne/death start ticks.
/// * `15` - authoritative NPC ragdoll poses (tag 19).
pub const PROTOCOL_VERSION: u32 = 15;

/// Highest addressable client peer id.
pub const MAX_CLIENTS: u16 = 0xFFFE;

/// Peer identifier.
///
/// * `PeerId(0)` ([`PeerId::SERVER`]) — the host/server itself, the local authority of a listen
///   server (`--host`). It is never a remote client.
/// * `PeerId(1..=0xFFFE)` — remote clients, assigned by the server (`ServerWelcome::peer`).
/// * `PeerId(0xFFFF)` ([`PeerId::NONE`]) — "no peer" sentinel.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PeerId(u16);

impl PeerId {
    /// The server/host peer (`0`).
    pub const SERVER: PeerId = PeerId(0);
    /// First client peer id (`1`).
    pub const FIRST_CLIENT: PeerId = PeerId(1);
    /// Last client peer id (`0xFFFE`).
    pub const LAST_CLIENT: PeerId = PeerId(MAX_CLIENTS);
    /// "No peer" sentinel (`0xFFFF`).
    pub const NONE: PeerId = PeerId(0xFFFF);

    /// Wraps a raw peer id.
    pub const fn new(raw: u16) -> Self {
        Self(raw)
    }

    /// Returns the raw peer id.
    pub const fn raw(self) -> u16 {
        self.0
    }

    /// `true` for the server/host peer (`0`).
    pub const fn is_server(self) -> bool {
        self.0 == 0
    }

    /// `true` for a remote client id (`1..=0xFFFE`).
    pub const fn is_client(self) -> bool {
        self.0 >= 1 && self.0 <= MAX_CLIENTS
    }
}

impl From<u16> for PeerId {
    fn from(raw: u16) -> Self {
        Self(raw)
    }
}

impl From<PeerId> for u16 {
    fn from(peer: PeerId) -> Self {
        peer.0
    }
}

impl fmt::Display for PeerId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.0 {
            0 => f.write_str("server"),
            0xFFFF => f.write_str("none"),
            raw => write!(f, "peer{raw}"),
        }
    }
}

/// Simulation tick counter.
///
/// The server simulates at 60 Hz; the tick is the network timeline unit (snapshot ticks, input
/// ticks, delta bases). `Tick::ZERO` (`0`) is the "no tick / full snapshot" value.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Tick(u64);

impl Tick {
    /// Tick zero (`0`).
    pub const ZERO: Tick = Tick(0);

    /// Wraps a raw tick value.
    pub const fn new(raw: u64) -> Self {
        Self(raw)
    }

    /// Returns the raw tick value.
    pub const fn raw(self) -> u64 {
        self.0
    }

    /// The next tick (wrapping at `u64::MAX`; a session never gets there).
    pub const fn next(self) -> Self {
        Self(self.0.wrapping_add(1))
    }

    /// Number of ticks from `self` to `later` (`0` when `later <= self`).
    pub const fn elapsed_to(self, later: Tick) -> u64 {
        later.0.saturating_sub(self.0)
    }
}

impl From<u64> for Tick {
    fn from(raw: u64) -> Self {
        Self(raw)
    }
}

impl From<Tick> for u64 {
    fn from(tick: Tick) -> Self {
        tick.0
    }
}

impl fmt::Display for Tick {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "tick {}", self.0)
    }
}

/// Delivery guarantees of a channel (the transport contract).
///
/// `MemoryTransport` injects raw datagram faults on every channel; ordering/dedup/retransmit
/// guarantees are provided by the protocol layer (`gwe-net-udp`, wave 21B) and verified by the
/// session code through this tag.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum Channel {
    /// Fire-and-forget: may be lost, duplicated or arrive out of order.
    Unreliable = 0,
    /// Fire-and-forget, but stale packets are dropped: a packet never arrives after a newer one.
    UnreliableSequenced = 1,
    /// Reliable, duplicates removed, delivery order is not preserved.
    ReliableUnordered = 2,
    /// Reliable, exactly once, in send order.
    ReliableOrdered = 3,
}

impl Channel {
    /// Every channel, in discriminant order.
    pub const ALL: [Channel; 4] = [
        Channel::Unreliable,
        Channel::UnreliableSequenced,
        Channel::ReliableUnordered,
        Channel::ReliableOrdered,
    ];

    /// Wire discriminant.
    pub const fn as_u8(self) -> u8 {
        self as u8
    }

    /// Parses a wire discriminant.
    pub const fn from_u8(raw: u8) -> Option<Channel> {
        match raw {
            0 => Some(Channel::Unreliable),
            1 => Some(Channel::UnreliableSequenced),
            2 => Some(Channel::ReliableUnordered),
            3 => Some(Channel::ReliableOrdered),
            _ => None,
        }
    }

    /// `true` for the reliable channels.
    pub const fn is_reliable(self) -> bool {
        matches!(self, Channel::ReliableUnordered | Channel::ReliableOrdered)
    }

    /// `true` for [`Channel::ReliableOrdered`].
    pub const fn is_ordered(self) -> bool {
        matches!(self, Channel::ReliableOrdered)
    }

    /// Short channel name for logs and error messages.
    pub const fn name(self) -> &'static str {
        match self {
            Channel::Unreliable => "unreliable",
            Channel::UnreliableSequenced => "unreliable-sequenced",
            Channel::ReliableUnordered => "reliable-unordered",
            Channel::ReliableOrdered => "reliable-ordered",
        }
    }
}

impl fmt::Display for Channel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn peer_id_ranges() {
        assert_eq!(PeerId::SERVER.raw(), 0);
        assert!(PeerId::SERVER.is_server());
        assert!(!PeerId::SERVER.is_client());
        assert!(PeerId::default().is_server(), "default peer is the server");
        assert!(PeerId::FIRST_CLIENT.is_client());
        assert!(PeerId::LAST_CLIENT.is_client());
        assert!(!PeerId::NONE.is_client());
        assert!(!PeerId::NONE.is_server());
        assert_eq!(PeerId::NONE.raw(), 0xFFFF);
        assert_eq!(PeerId::from(3u16), PeerId::new(3));
        assert_eq!(u16::from(PeerId::new(3)), 3);
        assert_eq!(PeerId::SERVER.to_string(), "server");
        assert_eq!(PeerId::NONE.to_string(), "none");
        assert_eq!(PeerId::new(7).to_string(), "peer7");
    }

    #[test]
    fn tick_arithmetic_and_display() {
        assert_eq!(Tick::ZERO.raw(), 0);
        assert_eq!(Tick::ZERO.next().raw(), 1);
        assert_eq!(Tick::new(10).elapsed_to(Tick::new(25)), 15);
        assert_eq!(Tick::new(10).elapsed_to(Tick::new(5)), 0);
        assert_eq!(Tick::new(7).to_string(), "tick 7");
        assert_eq!(Tick::from(9u64), Tick::new(9));
        assert_eq!(u64::from(Tick::new(9)), 9);
        assert!(Tick::new(1) < Tick::new(2));
    }

    #[test]
    fn channel_discriminants_roundtrip() {
        for channel in Channel::ALL {
            assert_eq!(Channel::from_u8(channel.as_u8()), Some(channel));
            assert!(!channel.name().is_empty());
        }
        assert_eq!(Channel::from_u8(4), None);
        assert_eq!(Channel::ALL.len(), 4);
        assert_eq!(Channel::Unreliable.as_u8(), 0);
        assert_eq!(Channel::ReliableOrdered.as_u8(), 3);
        assert!(!Channel::Unreliable.is_reliable());
        assert!(!Channel::UnreliableSequenced.is_reliable());
        assert!(Channel::ReliableUnordered.is_reliable());
        assert!(Channel::ReliableOrdered.is_reliable());
        assert!(Channel::ReliableOrdered.is_ordered());
        assert!(!Channel::ReliableUnordered.is_ordered());
        assert_eq!(
            format!("{}", Channel::ReliableOrdered),
            "reliable-ordered"
        );
    }
}
