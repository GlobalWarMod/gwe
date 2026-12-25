//! Wave 22C: player intents, authoritative server→client gameplay events and the
//! `gwe.net.rpc` payload codec.
//!
//! # Messages (protocol 4)
//!
//! | tag | message | direction | channel | purpose |
//! |---|---|---|---|---|
//! | 13 | [`IntentPacket`] | client -> server | `ReliableOrdered` | one validated gameplay intent (`Fire`, `Reload`, `Interact`, `Use`, `Pickup`) |
//! | 14 | [`GameEventPacket`] | server -> client | `ReliableOrdered` | bounded batch of authoritative gameplay events (`Damage`, `Death`, `ItemPicked`, `Sound`, `AnimEvent`) |
//! | 15 | [`IntentReject`] | server -> client | `ReliableUnordered` | why an intent was refused (seq, kind, code, short reason) |
//!
//! Player movement stays on [`crate::messages::InputPacket`] (wave 22B); intents are the
//! discrete gameplay actions layered on top.
//!
//! # Intent encoding
//!
//! `tick` (varint u64), `seq` (varint u32), `kind` (u8), then the per-kind fields:
//!
//! | kind | value | fields | typical size |
//! |---|---|---|---|
//! | `Fire` | 1 | `target` (varint u32, `0` = aim only), `yaw` (`u16` angle), `pitch` (`u16` angle) | 8–12 bytes |
//! | `Reload` | 2 | — | 4–6 bytes |
//! | `Interact` | 3 | `target` (varint u32), `context` (u8: `0` none, `1` dialog, `2` trade, `3` use) | 6–8 bytes |
//! | `Use` | 4 | `target` (varint u32) | 5–8 bytes |
//! | `Pickup` | 5 | `target` (varint u32) | 5–8 bytes |
//!
//! Decoding rejects unknown kinds ([`NetError::InvalidIntentKind`]), unknown interact
//! contexts ([`NetError::InvalidIntentContext`]), reserved object ids ([`NetError::InvalidObjectId`])
//! and non-finite/invalid numeric fields ([`NetError::InvalidIntentField`]). [`Intent::validate`]
//! applies the same rules on the sending side so a client cannot build an invalid packet.
//!
//! # Gameplay events
//!
//! | kind | event | fields | typical size |
//! |---|---|---|---|
//! | 1 | [`GameEvent::Damage`] | `target` (object id), `amount` (f32, finite, `0..=1000`), `source` (peer id, `0` = server/world) | 11–14 bytes |
//! | 2 | [`GameEvent::Death`] | `target` (object id), `killer` (peer id), `killer_object` (object id or `0`) | 8–12 bytes |
//! | 3 | [`GameEvent::ItemPicked`] | `item` (object id), `peer` (peer id), `section` (string ≤ [`MAX_ITEM_SECTION_BYTES`]) | 14–60 bytes |
//! | 4 | [`GameEvent::Sound`] | `source` (object id or `0`), `kind` (u8 `0..=7`), `position` (quantized pos), `radius` (f32, `0..=256`) | 16–22 bytes |
//! | 5 | [`GameEvent::AnimEvent`] | `object` (object id), `clip` (u16), `phase` (u16 unit `0..=1`) | 8–12 bytes |
//!
//! A [`GameEventPacket`] carries the server tick and at most [`MAX_EVENTS_PER_PACKET`] events.
//! The receiver validates every record before applying any of them: an invalid record rejects
//! the whole packet ([`GameEventPacket::validate`]).
//!
//! [`EventQueue`] is the bounded outbox/inbox used by the session layer: it keeps at most its
//! capacity (default [`MAX_EVENT_QUEUE`]) events, drops the oldest on overflow and exposes the
//! dropped counter.
//!
//! # RPC payload (`gwe.net.rpc`)
//!
//! [`RpcValue`] carries a simple positional argument list — strings, finite numbers and booleans
//! only, at most [`MAX_RPC_PAYLOAD_ARGS`] arguments, strings at most [`MAX_RPC_STRING_BYTES`]
//! bytes. [`encode_rpc_payload`] / [`decode_rpc_payload`] turn it into the opaque `args` bytes of
//! [`crate::messages::RpcCall`] (tag 9). RPC names are non-empty, at most
//! [`MAX_RPC_NAME_BYTES`] bytes and free of control characters ([`validate_rpc_name`]).

use std::collections::VecDeque;

use crate::codec::{
    dequantize_angle_u16, dequantize_unit_u16, quantize_unit_u16, NetReader, NetWriter,
};
use crate::delta::ObjectDelta;
use crate::error::NetError;
use crate::types::{PeerId, Tick};

/// Maximum number of events in one [`GameEventPacket`].
pub const MAX_EVENTS_PER_PACKET: usize = 32;
/// Default capacity of an [`EventQueue`] (bounded outbox / inbox).
pub const MAX_EVENT_QUEUE: usize = 256;
/// Maximum byte length of [`GameEvent::ItemPicked`]'s `section` string.
pub const MAX_ITEM_SECTION_BYTES: usize = 96;
/// Maximum byte length of an [`IntentReject`] `reason` string.
pub const MAX_REJECT_REASON_BYTES: usize = 128;
/// Maximum value accepted for [`GameEvent::Damage`] `amount` (also rejects `NaN`/infinite).
pub const MAX_DAMAGE_AMOUNT: f32 = 1000.0;
/// Maximum value accepted for [`GameEvent::Sound`] `radius`.
pub const MAX_SOUND_RADIUS: f32 = 256.0;
/// Highest accepted [`GameEvent::Sound`] `kind`.
pub const MAX_SOUND_KIND: u8 = 7;
/// Maximum byte length of an RPC name (`gwe.net.rpc` / `on_rpc`).
pub const MAX_RPC_NAME_BYTES: usize = 64;
/// Maximum number of positional arguments of one RPC call.
pub const MAX_RPC_PAYLOAD_ARGS: usize = 8;
/// Maximum byte length of one RPC string argument.
pub const MAX_RPC_STRING_BYTES: usize = 256;

// ---------------------------------------------------------------------------------------------
// Intents
// ---------------------------------------------------------------------------------------------

/// Discrete player gameplay intent (wave 22C). Movement is [`crate::messages::InputCommand`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum IntentKind {
    /// Shoot at `target` (object id, `0` = aim only) with view `yaw`/`pitch`.
    Fire = 1,
    /// Reload the current weapon.
    Reload = 2,
    /// Interact with `target` (object id) in `context` (`none` / dialog / trade / use).
    Interact = 3,
    /// Use `target` (object id) without taking it.
    Use = 4,
    /// Pick up the world item `target` (object id).
    Pickup = 5,
}

impl IntentKind {
    /// Every intent kind in discriminant order.
    pub const ALL: [IntentKind; 5] = [
        IntentKind::Fire,
        IntentKind::Reload,
        IntentKind::Interact,
        IntentKind::Use,
        IntentKind::Pickup,
    ];

    /// Wire discriminant.
    pub const fn as_u8(self) -> u8 {
        self as u8
    }

    /// Parses a wire discriminant; unknown values fail with [`NetError::InvalidIntentKind`].
    pub fn from_u8(raw: u8) -> Result<Self, NetError> {
        match raw {
            1 => Ok(IntentKind::Fire),
            2 => Ok(IntentKind::Reload),
            3 => Ok(IntentKind::Interact),
            4 => Ok(IntentKind::Use),
            5 => Ok(IntentKind::Pickup),
            other => Err(NetError::InvalidIntentKind(other)),
        }
    }

    /// Short lowercase name for logs and rejection reasons.
    pub const fn name(self) -> &'static str {
        match self {
            IntentKind::Fire => "fire",
            IntentKind::Reload => "reload",
            IntentKind::Interact => "interact",
            IntentKind::Use => "use",
            IntentKind::Pickup => "pickup",
        }
    }
}

/// Context of an [`IntentKind::Interact`] intent.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(u8)]
pub enum InteractContext {
    /// Plain interaction with the object (doors, switches, ...).
    #[default]
    None = 0,
    /// Start a dialogue: only the host/owner (`PeerId::SERVER`) may send it.
    Dialog = 1,
    /// Start a trade: only the host/owner (`PeerId::SERVER`) may send it.
    Trade = 2,
    /// Use the object (same semantics as [`IntentKind::Use`]).
    Use = 3,
}

impl InteractContext {
    /// Wire discriminant.
    pub const fn as_u8(self) -> u8 {
        self as u8
    }

    /// Parses a wire discriminant; unknown values fail with [`NetError::InvalidIntentContext`].
    pub fn from_u8(raw: u8) -> Result<Self, NetError> {
        match raw {
            0 => Ok(InteractContext::None),
            1 => Ok(InteractContext::Dialog),
            2 => Ok(InteractContext::Trade),
            3 => Ok(InteractContext::Use),
            other => Err(NetError::InvalidIntentContext(other)),
        }
    }

    /// Short lowercase name for logs.
    pub const fn name(self) -> &'static str {
        match self {
            InteractContext::None => "none",
            InteractContext::Dialog => "dialog",
            InteractContext::Trade => "trade",
            InteractContext::Use => "use",
        }
    }
}

/// One validated gameplay intent (see the [module docs](self)).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Intent {
    /// Client tick the intent was generated at.
    pub tick: Tick,
    /// Monotonic per-client intent sequence number (`0..`), used for duplicate rejection.
    pub seq: u32,
    /// What the player wants to do.
    pub kind: IntentKind,
    /// Target replicated object id; meaning depends on `kind` (`0` = none for `Fire`).
    pub target: u32,
    /// View yaw in radians (`Fire` only, validated finite).
    pub yaw: f32,
    /// View pitch in radians (`Fire` only, validated finite).
    pub pitch: f32,
    /// Interaction context (`Interact` only; other kinds carry `None`).
    pub context: InteractContext,
}

impl Intent {
    /// Builds a `Fire` intent (`target == 0` means "aim only", no target object).
    pub fn fire(seq: u32, tick: Tick, target: u32, yaw: f32, pitch: f32) -> Self {
        Self {
            tick,
            seq,
            kind: IntentKind::Fire,
            target,
            yaw,
            pitch,
            context: InteractContext::None,
        }
    }

    /// Builds a `Reload` intent.
    pub fn reload(seq: u32, tick: Tick) -> Self {
        Self {
            tick,
            seq,
            kind: IntentKind::Reload,
            target: 0,
            yaw: 0.0,
            pitch: 0.0,
            context: InteractContext::None,
        }
    }

    /// Builds an `Interact` intent on `target` with `context`.
    pub fn interact(seq: u32, tick: Tick, target: u32, context: InteractContext) -> Self {
        Self {
            tick,
            seq,
            kind: IntentKind::Interact,
            target,
            yaw: 0.0,
            pitch: 0.0,
            context,
        }
    }

    /// Builds a `Use` intent on `target`.
    pub fn use_item(seq: u32, tick: Tick, target: u32) -> Self {
        Self {
            tick,
            seq,
            kind: IntentKind::Use,
            target,
            yaw: 0.0,
            pitch: 0.0,
            context: InteractContext::None,
        }
    }

    /// Builds a `Pickup` intent on the world item `target`.
    pub fn pickup(seq: u32, tick: Tick, target: u32) -> Self {
        Self {
            tick,
            seq,
            kind: IntentKind::Pickup,
            target,
            yaw: 0.0,
            pitch: 0.0,
            context: InteractContext::None,
        }
    }

    /// Validates every field against the wire rules (see the [module docs](self)).
    ///
    /// Rejects: reserved/zero targets where an object id is required
    /// ([`NetError::InvalidObjectId`]), non-finite `yaw`/`pitch` or `Fire` fields on other kinds
    /// ([`NetError::InvalidIntentField`]), a non-`None` context outside `Interact`.
    pub fn validate(&self) -> Result<(), NetError> {
        match self.kind {
            IntentKind::Fire => {
                if self.target != 0 {
                    ObjectDelta::validate_id(self.target)?;
                }
                if !self.yaw.is_finite() || !self.pitch.is_finite() {
                    return Err(NetError::InvalidIntentField {
                        what: "fire aim",
                    });
                }
                if self.context != InteractContext::None {
                    return Err(NetError::InvalidIntentField {
                        what: "fire context",
                    });
                }
            }
            IntentKind::Reload => {
                if self.target != 0 {
                    return Err(NetError::InvalidIntentField {
                        what: "reload target",
                    });
                }
            }
            IntentKind::Interact => {
                ObjectDelta::validate_id(self.target)?;
            }
            IntentKind::Use | IntentKind::Pickup => {
                ObjectDelta::validate_id(self.target)?;
                if self.context != InteractContext::None {
                    return Err(NetError::InvalidIntentField {
                        what: "intent context",
                    });
                }
            }
        }
        Ok(())
    }

    /// Validates and writes the intent payload (without a message tag).
    pub fn encode(&self, w: &mut NetWriter) -> Result<(), NetError> {
        self.validate()?;
        self.write_wire(w);
        Ok(())
    }

    /// Writes the intent payload without validating (used by [`crate::NetMessage::encode`]).
    pub(crate) fn write_wire(&self, w: &mut NetWriter) {
        w.write_varint_u64(self.tick.raw());
        w.write_varint_u32(self.seq);
        w.write_u8(self.kind.as_u8());
        match self.kind {
            IntentKind::Fire => {
                w.write_varint_u32(self.target);
                w.write_angle(self.yaw);
                w.write_angle(self.pitch);
            }
            IntentKind::Reload => {}
            IntentKind::Interact => {
                w.write_varint_u32(self.target);
                w.write_u8(self.context.as_u8());
            }
            IntentKind::Use | IntentKind::Pickup => {
                w.write_varint_u32(self.target);
            }
        }
    }

    /// Reads and validates an intent payload.
    pub fn decode(r: &mut NetReader<'_>) -> Result<Self, NetError> {
        let tick = Tick::new(r.read_varint_u64()?);
        let seq = r.read_varint_u32()?;
        let kind = IntentKind::from_u8(r.read_u8()?)?;
        let mut intent = Self {
            tick,
            seq,
            kind,
            target: 0,
            yaw: 0.0,
            pitch: 0.0,
            context: InteractContext::None,
        };
        match kind {
            IntentKind::Fire => {
                intent.target = r.read_varint_u32()?;
                intent.yaw = dequantize_angle_u16(r.read_u16_le()?);
                intent.pitch = dequantize_angle_u16(r.read_u16_le()?);
            }
            IntentKind::Reload => {}
            IntentKind::Interact => {
                intent.target = r.read_varint_u32()?;
                intent.context = InteractContext::from_u8(r.read_u8()?)?;
            }
            IntentKind::Use | IntentKind::Pickup => {
                intent.target = r.read_varint_u32()?;
            }
        }
        intent.validate()?;
        Ok(intent)
    }
}

/// `IntentPacket` (tag 13): one client intent carried on the reliable ordered channel.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct IntentPacket {
    /// The intent.
    pub intent: Intent,
}

impl IntentPacket {
    /// Wraps one intent.
    pub fn new(intent: Intent) -> Self {
        Self { intent }
    }

    /// Validates the wrapped intent.
    pub fn validate(&self) -> Result<(), NetError> {
        self.intent.validate()
    }

    /// Encodes the packet payload (validated).
    pub fn encode(&self, w: &mut NetWriter) -> Result<(), NetError> {
        self.intent.encode(w)
    }

    /// Decodes the packet payload.
    pub fn decode(r: &mut NetReader<'_>) -> Result<Self, NetError> {
        Ok(Self {
            intent: Intent::decode(r)?,
        })
    }
}

// ---------------------------------------------------------------------------------------------
// Intent rejection (server -> client)
// ---------------------------------------------------------------------------------------------

/// Why the server refused an intent (compact wire code of [`IntentReject`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum IntentRejectCode {
    /// The sender peer is not a joined client (handshake unfinished, departed, spoofed id).
    UnknownPeer = 1,
    /// Per-peer intent rate limit exceeded.
    RateLimited = 2,
    /// Action cooldown (fire interval / reload in progress) not elapsed.
    Cooldown = 3,
    /// Target is out of the action's range.
    OutOfRange = 4,
    /// No clear line of sight to the target.
    Blocked = 5,
    /// No target object given (or nothing in reach).
    NoTarget = 6,
    /// The referenced object / item does not exist (or already gone).
    UnknownTarget = 7,
    /// Only the object owner / host may perform this action (dialog, trade).
    NotOwner = 8,
    /// The action is currently unavailable (no ammo, dead, already taken, ...).
    Unavailable = 9,
    /// Malformed or out-of-domain intent fields.
    Invalid = 10,
    /// Duplicate / stale sequence number.
    Duplicate = 11,
}

impl IntentRejectCode {
    /// Wire discriminant.
    pub const fn as_u8(self) -> u8 {
        self as u8
    }

    /// Parses a wire discriminant; unknown values fail with [`NetError::InvalidRejectCode`].
    pub fn from_u8(raw: u8) -> Result<Self, NetError> {
        match raw {
            1 => Ok(IntentRejectCode::UnknownPeer),
            2 => Ok(IntentRejectCode::RateLimited),
            3 => Ok(IntentRejectCode::Cooldown),
            4 => Ok(IntentRejectCode::OutOfRange),
            5 => Ok(IntentRejectCode::Blocked),
            6 => Ok(IntentRejectCode::NoTarget),
            7 => Ok(IntentRejectCode::UnknownTarget),
            8 => Ok(IntentRejectCode::NotOwner),
            9 => Ok(IntentRejectCode::Unavailable),
            10 => Ok(IntentRejectCode::Invalid),
            11 => Ok(IntentRejectCode::Duplicate),
            other => Err(NetError::InvalidRejectCode(other)),
        }
    }

    /// Short lowercase name for logs.
    pub const fn name(self) -> &'static str {
        match self {
            IntentRejectCode::UnknownPeer => "unknown-peer",
            IntentRejectCode::RateLimited => "rate-limited",
            IntentRejectCode::Cooldown => "cooldown",
            IntentRejectCode::OutOfRange => "out-of-range",
            IntentRejectCode::Blocked => "blocked",
            IntentRejectCode::NoTarget => "no-target",
            IntentRejectCode::UnknownTarget => "unknown-target",
            IntentRejectCode::NotOwner => "not-owner",
            IntentRejectCode::Unavailable => "unavailable",
            IntentRejectCode::Invalid => "invalid",
            IntentRejectCode::Duplicate => "duplicate",
        }
    }
}

/// `IntentReject` (tag 15): the server refused an intent; `reason` explains why.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IntentReject {
    /// Sequence number of the refused intent.
    pub seq: u32,
    /// Kind of the refused intent.
    pub kind: IntentKind,
    /// Machine-readable refusal code.
    pub code: IntentRejectCode,
    /// Human-readable reason (≤ [`MAX_REJECT_REASON_BYTES`] bytes on the wire).
    pub reason: String,
}

impl IntentReject {
    /// Builds a rejection, truncating `reason` to the wire limit on a char boundary.
    pub fn new(seq: u32, kind: IntentKind, code: IntentRejectCode, reason: impl Into<String>) -> Self {
        let mut reason = reason.into();
        truncate_utf8(&mut reason, MAX_REJECT_REASON_BYTES);
        Self {
            seq,
            kind,
            code,
            reason,
        }
    }

    /// Validates the fields (`reason` byte length).
    pub fn validate(&self) -> Result<(), NetError> {
        if self.reason.len() > MAX_REJECT_REASON_BYTES {
            return Err(NetError::LengthLimit {
                what: "reject reason",
                len: self.reason.len(),
                max: MAX_REJECT_REASON_BYTES,
            });
        }
        Ok(())
    }

    /// Encodes the payload (validated).
    pub fn encode(&self, w: &mut NetWriter) -> Result<(), NetError> {
        self.validate()?;
        self.write_wire(w);
        Ok(())
    }

    pub(crate) fn write_wire(&self, w: &mut NetWriter) {
        w.write_varint_u32(self.seq);
        w.write_u8(self.kind.as_u8());
        w.write_u8(self.code.as_u8());
        w.write_str(&self.reason);
    }

    /// Decodes the payload.
    pub fn decode(r: &mut NetReader<'_>) -> Result<Self, NetError> {
        let seq = r.read_varint_u32()?;
        let kind = IntentKind::from_u8(r.read_u8()?)?;
        let code = IntentRejectCode::from_u8(r.read_u8()?)?;
        let reason = r.read_string("reject reason", MAX_REJECT_REASON_BYTES)?;
        Ok(Self {
            seq,
            kind,
            code,
            reason,
        })
    }
}

fn truncate_utf8(text: &mut String, max_bytes: usize) {
    if text.len() <= max_bytes {
        return;
    }
    let mut cut = max_bytes;
    while cut > 0 && !text.is_char_boundary(cut) {
        cut -= 1;
    }
    text.truncate(cut);
}

// ---------------------------------------------------------------------------------------------
// Gameplay events (server -> clients)
// ---------------------------------------------------------------------------------------------

/// Authoritative gameplay event broadcast by the server (wave 22C).
#[derive(Clone, Debug, PartialEq)]
pub enum GameEvent {
    /// An object took damage (HP is also carried by the snapshot delta).
    Damage {
        /// Damaged replicated object id.
        target: u32,
        /// Damage amount (`0..=MAX_DAMAGE_AMOUNT`, finite).
        amount: f32,
        /// Peer that caused the damage (`PeerId::SERVER` = host/world).
        source: PeerId,
    },
    /// An object died.
    Death {
        /// Dead replicated object id.
        target: u32,
        /// Peer credited with the kill (`PeerId::SERVER` = host/world).
        killer: PeerId,
        /// Object that killed it, or `0` when the killer is a peer.
        killer_object: u32,
    },
    /// A world item was picked up and removed from the world.
    ItemPicked {
        /// Picked item replicated object id.
        item: u32,
        /// Peer that picked the item up.
        peer: PeerId,
        /// Item section (`≤ MAX_ITEM_SECTION_BYTES` bytes).
        section: String,
    },
    /// A world sound was emitted (gunshot, impact, ...).
    Sound {
        /// Emitting object id, or `0` for a world event.
        source: u32,
        /// Sound kind (`0..=MAX_SOUND_KIND`).
        kind: u8,
        /// World position of the sound.
        position: [f32; 3],
        /// Audible radius in metres (`0..=MAX_SOUND_RADIUS`).
        radius: f32,
    },
    /// An animation event on an object.
    AnimEvent {
        /// Object the animation belongs to.
        object: u32,
        /// Animation clip id.
        clip: u16,
        /// Clip phase in `0..=1`.
        phase: f32,
    },
}

/// Wire kind of a [`GameEvent`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GameEventKind {
    Damage,
    Death,
    ItemPicked,
    Sound,
    AnimEvent,
}

impl GameEventKind {
    /// Wire discriminant.
    pub const fn as_u8(self) -> u8 {
        match self {
            GameEventKind::Damage => 1,
            GameEventKind::Death => 2,
            GameEventKind::ItemPicked => 3,
            GameEventKind::Sound => 4,
            GameEventKind::AnimEvent => 5,
        }
    }

    /// Parses a wire discriminant; unknown values fail with [`NetError::InvalidGameEventKind`].
    pub fn from_u8(raw: u8) -> Result<Self, NetError> {
        match raw {
            1 => Ok(GameEventKind::Damage),
            2 => Ok(GameEventKind::Death),
            3 => Ok(GameEventKind::ItemPicked),
            4 => Ok(GameEventKind::Sound),
            5 => Ok(GameEventKind::AnimEvent),
            other => Err(NetError::InvalidGameEventKind(other)),
        }
    }

    /// Short lowercase name for logs and Lua event dispatch.
    pub const fn name(self) -> &'static str {
        match self {
            GameEventKind::Damage => "damage",
            GameEventKind::Death => "death",
            GameEventKind::ItemPicked => "item_picked",
            GameEventKind::Sound => "sound",
            GameEventKind::AnimEvent => "anim_event",
        }
    }
}

impl GameEvent {
    /// Kind of the event.
    pub const fn kind(&self) -> GameEventKind {
        match self {
            GameEvent::Damage { .. } => GameEventKind::Damage,
            GameEvent::Death { .. } => GameEventKind::Death,
            GameEvent::ItemPicked { .. } => GameEventKind::ItemPicked,
            GameEvent::Sound { .. } => GameEventKind::Sound,
            GameEvent::AnimEvent { .. } => GameEventKind::AnimEvent,
        }
    }

    /// Validates every field against the wire rules.
    pub fn validate(&self) -> Result<(), NetError> {
        match self {
            GameEvent::Damage {
                target,
                amount,
                source,
            } => {
                ObjectDelta::validate_id(*target)?;
                validate_amount(*amount, MAX_DAMAGE_AMOUNT, "damage amount")?;
                validate_peer(*source)?;
            }
            GameEvent::Death {
                target,
                killer,
                killer_object,
            } => {
                ObjectDelta::validate_id(*target)?;
                validate_peer(*killer)?;
                if *killer_object != 0 {
                    ObjectDelta::validate_id(*killer_object)?;
                }
            }
            GameEvent::ItemPicked {
                item,
                peer,
                section,
            } => {
                ObjectDelta::validate_id(*item)?;
                validate_peer(*peer)?;
                if section.len() > MAX_ITEM_SECTION_BYTES {
                    return Err(NetError::LengthLimit {
                        what: "item section",
                        len: section.len(),
                        max: MAX_ITEM_SECTION_BYTES,
                    });
                }
            }
            GameEvent::Sound {
                source,
                kind,
                position,
                radius,
            } => {
                if *source != 0 {
                    ObjectDelta::validate_id(*source)?;
                }
                if *kind > MAX_SOUND_KIND {
                    return Err(NetError::InvalidGameEventField {
                        what: "sound kind",
                    });
                }
                if !position.iter().all(|v| v.is_finite()) {
                    return Err(NetError::InvalidGameEventField {
                        what: "sound position",
                    });
                }
                if !radius.is_finite() || *radius < 0.0 || *radius > MAX_SOUND_RADIUS {
                    return Err(NetError::InvalidGameEventField {
                        what: "sound radius",
                    });
                }
            }
            GameEvent::AnimEvent {
                object,
                clip: _,
                phase,
            } => {
                ObjectDelta::validate_id(*object)?;
                if !phase.is_finite() || !(0.0..=1.0).contains(phase) {
                    return Err(NetError::InvalidGameEventField {
                        what: "anim phase",
                    });
                }
            }
        }
        Ok(())
    }

    /// Validates and writes one event record (kind byte + fields).
    pub fn encode(&self, w: &mut NetWriter) -> Result<(), NetError> {
        self.validate()?;
        self.write_wire(w);
        Ok(())
    }

    pub(crate) fn write_wire(&self, w: &mut NetWriter) {
        w.write_u8(self.kind().as_u8());
        match self {
            GameEvent::Damage {
                target,
                amount,
                source,
            } => {
                w.write_varint_u32(*target);
                w.write_f32(*amount);
                w.write_u16_le(source.raw());
            }
            GameEvent::Death {
                target,
                killer,
                killer_object,
            } => {
                w.write_varint_u32(*target);
                w.write_u16_le(killer.raw());
                w.write_varint_u32(*killer_object);
            }
            GameEvent::ItemPicked {
                item,
                peer,
                section,
            } => {
                w.write_varint_u32(*item);
                w.write_u16_le(peer.raw());
                w.write_str(section);
            }
            GameEvent::Sound {
                source,
                kind,
                position,
                radius,
            } => {
                w.write_varint_u32(*source);
                w.write_u8(*kind);
                w.write_pos(*position);
                w.write_f32(*radius);
            }
            GameEvent::AnimEvent {
                object,
                clip,
                phase,
            } => {
                w.write_varint_u32(*object);
                w.write_u16_le(*clip);
                w.write_u16_le(quantize_unit_u16(*phase));
            }
        }
    }

    /// Reads and validates one event record (kind byte + fields).
    pub fn decode(r: &mut NetReader<'_>) -> Result<Self, NetError> {
        let kind = GameEventKind::from_u8(r.read_u8()?)?;
        let event = match kind {
            GameEventKind::Damage => GameEvent::Damage {
                target: r.read_varint_u32()?,
                amount: r.read_f32()?,
                source: PeerId::new(r.read_u16_le()?),
            },
            GameEventKind::Death => GameEvent::Death {
                target: r.read_varint_u32()?,
                killer: PeerId::new(r.read_u16_le()?),
                killer_object: r.read_varint_u32()?,
            },
            GameEventKind::ItemPicked => GameEvent::ItemPicked {
                item: r.read_varint_u32()?,
                peer: PeerId::new(r.read_u16_le()?),
                section: r.read_string("item section", MAX_ITEM_SECTION_BYTES)?,
            },
            GameEventKind::Sound => GameEvent::Sound {
                source: r.read_varint_u32()?,
                kind: r.read_u8()?,
                position: r.read_pos()?,
                radius: r.read_f32()?,
            },
            GameEventKind::AnimEvent => GameEvent::AnimEvent {
                object: r.read_varint_u32()?,
                clip: r.read_u16_le()?,
                phase: dequantize_unit_u16(r.read_u16_le()?),
            },
        };
        event.validate()?;
        Ok(event)
    }
}

fn validate_amount(value: f32, max: f32, what: &'static str) -> Result<(), NetError> {
    if !value.is_finite() || value < 0.0 || value > max {
        return Err(NetError::InvalidGameEventField { what });
    }
    Ok(())
}

fn validate_peer(peer: PeerId) -> Result<(), NetError> {
    let raw = peer.raw();
    if raw == PeerId::NONE.raw() || raw > 0xFFFE {
        return Err(NetError::InvalidPeerId(raw));
    }
    Ok(())
}

/// `GameEventPacket` (tag 14): a bounded batch of authoritative gameplay events.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct GameEventPacket {
    /// Server tick the events were produced at.
    pub tick: Tick,
    /// Events in order (at most [`MAX_EVENTS_PER_PACKET`]).
    pub events: Vec<GameEvent>,
}

impl GameEventPacket {
    /// Wraps `events` at `tick` (the encoder enforces the packet event cap).
    pub fn new(tick: Tick, events: Vec<GameEvent>) -> Self {
        Self { tick, events }
    }

    /// Validates the event count and every event.
    pub fn validate(&self) -> Result<(), NetError> {
        if self.events.len() > MAX_EVENTS_PER_PACKET {
            return Err(NetError::CountLimit {
                what: "game events",
                count: self.events.len(),
                max: MAX_EVENTS_PER_PACKET,
            });
        }
        for event in &self.events {
            event.validate()?;
        }
        Ok(())
    }

    /// Validates and encodes the payload.
    pub fn encode(&self, w: &mut NetWriter) -> Result<(), NetError> {
        if self.events.len() > MAX_EVENTS_PER_PACKET {
            return Err(NetError::CountLimit {
                what: "game events",
                count: self.events.len(),
                max: MAX_EVENTS_PER_PACKET,
            });
        }
        for event in &self.events {
            event.validate()?;
        }
        self.write_wire(w);
        Ok(())
    }

    pub(crate) fn write_wire(&self, w: &mut NetWriter) {
        w.write_varint_u64(self.tick.raw());
        let count = self.events.len().min(MAX_EVENTS_PER_PACKET);
        w.write_varint_u32(count as u32);
        for event in &self.events[..count] {
            event.write_wire(w);
        }
    }

    /// Decodes and validates the payload (count cap, every event).
    pub fn decode(r: &mut NetReader<'_>) -> Result<Self, NetError> {
        let tick = Tick::new(r.read_varint_u64()?);
        let count = r.read_varint_u32()? as usize;
        if count > MAX_EVENTS_PER_PACKET {
            return Err(NetError::CountLimit {
                what: "game events",
                count,
                max: MAX_EVENTS_PER_PACKET,
            });
        }
        let mut events = Vec::with_capacity(count);
        for _ in 0..count {
            events.push(GameEvent::decode(r)?);
        }
        Ok(Self { tick, events })
    }
}

/// Bounded FIFO queue of [`GameEvent`]s (outbox on the host, inbox on a client).
///
/// Pushing into a full queue drops the **oldest** event so the freshest state wins, and counts
/// the drop in [`EventQueue::dropped`]. No allocation happens once the capacity is reached.
#[derive(Clone, Debug)]
pub struct EventQueue {
    capacity: usize,
    queue: VecDeque<GameEvent>,
    dropped: u64,
    pushed: u64,
}

impl Default for EventQueue {
    fn default() -> Self {
        Self::new(MAX_EVENT_QUEUE)
    }
}

impl EventQueue {
    /// Creates an empty queue with at least one slot.
    pub fn new(capacity: usize) -> Self {
        let capacity = capacity.max(1);
        Self {
            capacity,
            queue: VecDeque::with_capacity(capacity.min(MAX_EVENT_QUEUE)),
            dropped: 0,
            pushed: 0,
        }
    }

    /// Queue capacity.
    pub fn capacity(&self) -> usize {
        self.capacity
    }

    /// Number of queued events.
    pub fn len(&self) -> usize {
        self.queue.len()
    }

    /// `true` when empty.
    pub fn is_empty(&self) -> bool {
        self.queue.is_empty()
    }

    /// Events dropped because the queue was full.
    pub fn dropped(&self) -> u64 {
        self.dropped
    }

    /// Events ever pushed (including dropped ones).
    pub fn pushed(&self) -> u64 {
        self.pushed
    }

    /// Pushes `event`; when the queue is full the oldest queued event is dropped first.
    pub fn push(&mut self, event: GameEvent) {
        self.pushed += 1;
        if self.queue.len() == self.capacity {
            self.queue.pop_front();
            self.dropped += 1;
        }
        self.queue.push_back(event);
    }

    /// Takes up to `max` events in FIFO order.
    pub fn take_batch(&mut self, max: usize) -> Vec<GameEvent> {
        let n = max.min(self.queue.len());
        let mut out = Vec::with_capacity(n);
        for _ in 0..n {
            if let Some(event) = self.queue.pop_front() {
                out.push(event);
            }
        }
        out
    }

    /// Drops every queued event (not counted as dropped).
    pub fn clear(&mut self) {
        self.queue.clear();
    }
}

// ---------------------------------------------------------------------------------------------
// RPC payload (`gwe.net.rpc`)
// ---------------------------------------------------------------------------------------------

/// One positional RPC argument (simple types only: string, finite number, boolean).
#[derive(Clone, Debug, PartialEq)]
pub enum RpcValue {
    /// UTF-8 string (≤ [`MAX_RPC_STRING_BYTES`] bytes).
    Str(String),
    /// Finite number.
    Num(f64),
    /// Boolean.
    Bool(bool),
}

impl RpcValue {
    /// Short type name for error messages.
    pub fn type_name(&self) -> &'static str {
        match self {
            RpcValue::Str(_) => "string",
            RpcValue::Num(_) => "number",
            RpcValue::Bool(_) => "boolean",
        }
    }
}

const RPC_TAG_STR: u8 = 1;
const RPC_TAG_NUM: u8 = 2;
const RPC_TAG_BOOL: u8 = 3;

/// Validates an RPC name: non-empty, ≤ [`MAX_RPC_NAME_BYTES`] bytes, ASCII printable plus `_`,
/// `-`, `.` and `:` only (no control characters, no whitespace).
pub fn validate_rpc_name(name: &str) -> Result<(), NetError> {
    if name.is_empty()
        || name.len() > MAX_RPC_NAME_BYTES
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.' | b':'))
    {
        return Err(NetError::InvalidRpcName);
    }
    Ok(())
}

/// Validates and encodes RPC positional arguments into [`crate::messages::RpcCall::args`].
///
/// Rejects more than [`MAX_RPC_PAYLOAD_ARGS`] arguments, strings longer than
/// [`MAX_RPC_STRING_BYTES`] bytes and non-finite numbers.
pub fn encode_rpc_payload(values: &[RpcValue]) -> Result<Vec<u8>, NetError> {
    if values.len() > MAX_RPC_PAYLOAD_ARGS {
        return Err(NetError::CountLimit {
            what: "rpc arguments",
            count: values.len(),
            max: MAX_RPC_PAYLOAD_ARGS,
        });
    }
    let mut w = NetWriter::new();
    w.write_varint_u32(values.len() as u32);
    for value in values {
        match value {
            RpcValue::Str(text) => {
                if text.len() > MAX_RPC_STRING_BYTES {
                    return Err(NetError::LengthLimit {
                        what: "rpc string",
                        len: text.len(),
                        max: MAX_RPC_STRING_BYTES,
                    });
                }
                w.write_u8(RPC_TAG_STR);
                w.write_str(text);
            }
            RpcValue::Num(number) => {
                if !number.is_finite() {
                    return Err(NetError::InvalidRpcValue);
                }
                w.write_u8(RPC_TAG_NUM);
                w.write_f64(*number);
            }
            RpcValue::Bool(flag) => {
                w.write_u8(RPC_TAG_BOOL);
                w.write_bool(*flag);
            }
        }
    }
    Ok(w.into_vec())
}

/// Decodes RPC positional arguments written by [`encode_rpc_payload`].
///
/// Trailing bytes fail with [`NetError::TrailingBytes`]; unknown tags with
/// [`NetError::InvalidRpcValueTag`]; oversized counts/strings with the usual limit errors.
pub fn decode_rpc_payload(bytes: &[u8]) -> Result<Vec<RpcValue>, NetError> {
    let mut r = NetReader::new(bytes);
    let count = r.read_varint_u32()? as usize;
    if count > MAX_RPC_PAYLOAD_ARGS {
        return Err(NetError::CountLimit {
            what: "rpc arguments",
            count,
            max: MAX_RPC_PAYLOAD_ARGS,
        });
    }
    let mut out = Vec::with_capacity(count);
    for _ in 0..count {
        match r.read_u8()? {
            RPC_TAG_STR => {
                out.push(RpcValue::Str(r.read_string("rpc string", MAX_RPC_STRING_BYTES)?));
            }
            RPC_TAG_NUM => {
                let number = r.read_f64()?;
                if !number.is_finite() {
                    return Err(NetError::InvalidRpcValue);
                }
                out.push(RpcValue::Num(number));
            }
            RPC_TAG_BOOL => out.push(RpcValue::Bool(r.read_bool()?)),
            other => return Err(NetError::InvalidRpcValueTag(other)),
        }
    }
    r.finish("rpc payload")?;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_packet(message: &crate::NetMessage) -> Vec<u8> {
        message.encode_envelope()
    }

    #[test]
    fn intent_roundtrips_for_every_kind() {
        let intents = [
            Intent::fire(7, Tick::new(42), 0, 0.5, -0.25),
            Intent::fire(8, Tick::new(43), 0x1_0000, -1.5, 0.75),
            Intent::reload(9, Tick::new(44)),
            Intent::interact(10, Tick::new(45), 0x1_0001, InteractContext::None),
            Intent::interact(11, Tick::new(46), 0x1_0002, InteractContext::Dialog),
            Intent::interact(12, Tick::new(47), 0x1_0003, InteractContext::Trade),
            Intent::use_item(13, Tick::new(48), 0x1_0004),
            Intent::pickup(14, Tick::new(49), 0x1_0005),
        ];
        for intent in intents {
            let mut w = NetWriter::new();
            intent.encode(&mut w).expect("valid intent");
            let bytes = w.into_vec();
            let mut r = NetReader::new(&bytes);
            let back = Intent::decode(&mut r).expect("decode");
            r.finish("intent").unwrap();
            assert_eq!(back.kind, intent.kind);
            assert_eq!(back.tick, intent.tick);
            assert_eq!(back.seq, intent.seq);
            assert_eq!(back.target, intent.target);
            assert_eq!(back.context, intent.context);
            assert!((back.yaw - intent.yaw).abs() < 5e-3);
            assert!((back.pitch - intent.pitch).abs() < 5e-3);
            // Through the message envelope too.
            let packet = IntentPacket::new(intent);
            let message = crate::NetMessage::Intent(packet);
            let wire = write_packet(&message);
            let decoded = crate::NetMessage::decode_envelope(&wire).unwrap();
            match decoded {
                crate::NetMessage::Intent(packet) => {
                    assert_eq!(packet.intent.kind, intent.kind);
                    assert_eq!(packet.intent.target, intent.target);
                    assert_eq!(packet.intent.seq, intent.seq);
                }
                other => panic!("unexpected {other:?}"),
            }
        }
    }

    #[test]
    fn intent_encoding_is_compact() {
        let mut w = NetWriter::new();
        Intent::reload(1, Tick::new(60)).encode(&mut w).unwrap();
        assert!(w.len() <= 6, "reload intent is {} bytes", w.len());
        let mut w = NetWriter::new();
        Intent::fire(2, Tick::new(60), 0x1_0000, 0.1, 0.2)
            .encode(&mut w)
            .unwrap();
        assert!(w.len() <= 12, "fire intent is {} bytes", w.len());
        let mut w = NetWriter::new();
        Intent::pickup(3, Tick::new(60), 0x1_0000)
            .encode(&mut w)
            .unwrap();
        assert!(w.len() <= 8, "pickup intent is {} bytes", w.len());
    }

    #[test]
    fn invalid_intents_are_rejected() {
        // Reserved / zero targets.
        for target in [0u32, 0xFFFF, 0xFFFF_FFFF] {
            let intent = Intent::pickup(1, Tick::new(1), target);
            assert_eq!(intent.validate(), Err(NetError::InvalidObjectId(target)));
            let intent = Intent::use_item(1, Tick::new(1), target);
            assert_eq!(intent.validate(), Err(NetError::InvalidObjectId(target)));
            let intent = Intent::interact(1, Tick::new(1), target, InteractContext::None);
            assert_eq!(intent.validate(), Err(NetError::InvalidObjectId(target)));
        }
        // Fire with target 0 is legal (aim only), reserved ids are not.
        assert!(Intent::fire(1, Tick::new(1), 0, 0.0, 0.0).validate().is_ok());
        assert_eq!(
            Intent::fire(1, Tick::new(1), 0xFFFF, 0.0, 0.0).validate(),
            Err(NetError::InvalidObjectId(0xFFFF))
        );
        // Non-finite aim.
        assert_eq!(
            Intent::fire(1, Tick::new(1), 0, f32::NAN, 0.0).validate(),
            Err(NetError::InvalidIntentField { what: "fire aim" })
        );
        assert_eq!(
            Intent::fire(1, Tick::new(1), 0, 0.0, f32::INFINITY).validate(),
            Err(NetError::InvalidIntentField { what: "fire aim" })
        );
        // Reload must not carry a target.
        let mut reload = Intent::reload(1, Tick::new(1));
        reload.target = 0x1_0000;
        assert_eq!(
            reload.validate(),
            Err(NetError::InvalidIntentField {
                what: "reload target"
            })
        );
        // Context outside Interact.
        let mut pickup = Intent::pickup(1, Tick::new(1), 0x1_0000);
        pickup.context = InteractContext::Trade;
        assert_eq!(
            pickup.validate(),
            Err(NetError::InvalidIntentField {
                what: "intent context"
            })
        );
    }

    #[test]
    fn unknown_intent_kind_and_context_are_rejected_on_decode() {
        let mut bytes = Vec::new();
        let mut w = NetWriter::new();
        w.write_varint_u64(1);
        w.write_varint_u32(2);
        w.write_u8(99); // unknown kind
        bytes.extend_from_slice(&w.into_vec());
        let mut r = NetReader::new(&bytes);
        assert_eq!(Intent::decode(&mut r), Err(NetError::InvalidIntentKind(99)));

        let mut w = NetWriter::new();
        w.write_varint_u64(1);
        w.write_varint_u32(2);
        w.write_u8(IntentKind::Interact.as_u8());
        w.write_varint_u32(0x1_0000);
        w.write_u8(9); // unknown context
        let bytes = w.into_vec();
        let mut r = NetReader::new(&bytes);
        assert_eq!(Intent::decode(&mut r), Err(NetError::InvalidIntentContext(9)));
    }

    #[test]
    fn truncated_intent_payload_is_rejected_without_panicking() {
        for kind in IntentKind::ALL {
            let intent = match kind {
                IntentKind::Fire => Intent::fire(3, Tick::new(9), 0x1_0000, 0.2, 0.1),
                IntentKind::Reload => Intent::reload(3, Tick::new(9)),
                IntentKind::Interact => {
                    Intent::interact(3, Tick::new(9), 0x1_0000, InteractContext::Dialog)
                }
                IntentKind::Use => Intent::use_item(3, Tick::new(9), 0x1_0000),
                IntentKind::Pickup => Intent::pickup(3, Tick::new(9), 0x1_0000),
            };
            let mut w = NetWriter::new();
            intent.encode(&mut w).unwrap();
            let bytes = w.into_vec();
            for cut in 0..bytes.len() {
                let mut r = NetReader::new(&bytes[..cut]);
                assert!(
                    matches!(Intent::decode(&mut r), Err(NetError::UnexpectedEof { .. })),
                    "{kind:?} cut at {cut} of {}",
                    bytes.len()
                );
            }
        }
    }

    #[test]
    fn malformed_envelopes_are_rejected() {
        // Wrong protocol version.
        let mut bytes = vec![1u8]; // varint 1
        bytes.push(13); // intent tag
        assert_eq!(
            crate::NetMessage::decode_envelope(&bytes),
            Err(NetError::UnsupportedProtocol {
                found: 1,
                supported: crate::PROTOCOL_VERSION
            })
        );
        // Unknown message tag.
        let bytes = vec![crate::PROTOCOL_VERSION as u8, 250];
        assert_eq!(
            crate::NetMessage::decode_envelope(&bytes),
            Err(NetError::UnknownMessageTag(250))
        );
        // Garbage after a valid intent.
        let message = crate::NetMessage::Intent(IntentPacket::new(Intent::reload(1, Tick::new(1))));
        let mut bytes = message.encode_envelope();
        bytes.push(0xAA);
        assert_eq!(
            crate::NetMessage::decode_envelope(&bytes),
            Err(NetError::TrailingBytes { count: 1 })
        );
        // Random garbage bytes never panic.
        let mut seed = 0x1234_5678u32;
        for _ in 0..512 {
            let mut bytes = Vec::new();
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            let len = (seed >> 24) as usize % 24;
            for _ in 0..len {
                seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
                bytes.push((seed >> 16) as u8);
            }
            let _ = crate::NetMessage::decode_envelope(&bytes);
        }
    }

    #[test]
    fn intent_reject_roundtrip_truncates_and_validates() {
        let reject = IntentReject::new(
            5,
            IntentKind::Pickup,
            IntentRejectCode::NotOwner,
            "x".repeat(MAX_REJECT_REASON_BYTES * 3),
        );
        assert_eq!(reject.reason.len(), MAX_REJECT_REASON_BYTES);
        reject.validate().unwrap();
        let message = crate::NetMessage::IntentReject(reject.clone());
        let wire = message.encode_envelope();
        assert_eq!(crate::NetMessage::decode_envelope(&wire).unwrap(), message);

        let mut bad = reject.clone();
        bad.reason = "y".repeat(MAX_REJECT_REASON_BYTES + 1);
        assert!(matches!(
            bad.validate(),
            Err(NetError::LengthLimit {
                what: "reject reason",
                ..
            })
        ));
        // UTF-8 boundary truncation keeps valid UTF-8.
        let cyr = IntentReject::new(1, IntentKind::Fire, IntentRejectCode::Cooldown, "я".repeat(100));
        assert!(cyr.reason.len() <= MAX_REJECT_REASON_BYTES);
        assert!(std::str::from_utf8(cyr.reason.as_bytes()).is_ok());

        for raw in [0u8, 1, 11, 12, 99] {
            if raw == 1 || raw == 11 {
                assert!(IntentRejectCode::from_u8(raw).is_ok());
            } else {
                assert!(matches!(
                    IntentRejectCode::from_u8(raw),
                    Err(NetError::InvalidRejectCode(_))
                ));
            }
        }
    }

    fn sample_events() -> Vec<GameEvent> {
        vec![
            GameEvent::Damage {
                target: 0x1_0000,
                amount: 17.5,
                source: PeerId::new(2),
            },
            GameEvent::Death {
                target: 0x1_0000,
                killer: PeerId::new(2),
                killer_object: 0,
            },
            GameEvent::ItemPicked {
                item: 0x1_0001,
                peer: PeerId::new(3),
                section: "medkit_ai".to_owned(),
            },
            GameEvent::Sound {
                source: 0x1_0002,
                kind: 3,
                position: [12.5, 0.25, -7.0],
                radius: 40.0,
            },
            GameEvent::AnimEvent {
                object: 0x1_0000,
                clip: 4,
                phase: 0.5,
            },
        ]
    }

    #[test]
    fn game_events_roundtrip_and_are_compact() {
        for event in sample_events() {
            let mut w = NetWriter::new();
            event.encode(&mut w).unwrap();
            let bytes = w.into_vec();
            let mut r = NetReader::new(&bytes);
            let back = GameEvent::decode(&mut r).unwrap();
            r.finish("event").unwrap();
            assert_eq!(back.kind(), event.kind());
            match (&event, &back) {
                (
                    GameEvent::Damage {
                        target,
                        amount,
                        source,
                    },
                    GameEvent::Damage {
                        target: t2,
                        amount: a2,
                        source: s2,
                    },
                ) => {
                    assert_eq!(target, t2);
                    assert!((amount - a2).abs() < 1e-4);
                    assert_eq!(source, s2);
                }
                (
                    GameEvent::Sound {
                        position: p1,
                        radius: r1,
                        ..
                    },
                    GameEvent::Sound {
                        position: p2,
                        radius: r2,
                        ..
                    },
                ) => {
                    assert_eq!(p1, p2);
                    assert!((r1 - r2).abs() < 1e-4);
                }
                (
                    GameEvent::AnimEvent { phase: p1, .. },
                    GameEvent::AnimEvent { phase: p2, .. },
                ) => {
                    assert!((p1 - p2).abs() < 1e-4);
                }
                _ => assert_eq!(back, event),
            }
            assert!(event.encode(&mut NetWriter::new()).is_ok());
            assert!(
                bytes.len() <= 64,
                "event {:?} is {} bytes",
                event.kind(),
                bytes.len()
            );
        }
    }

    #[test]
    fn event_packet_roundtrip_and_caps() {
        let packet = GameEventPacket::new(Tick::new(77), sample_events());
        let message = crate::NetMessage::GameEvents(packet.clone());
        let wire = message.encode_envelope();
        let decoded = crate::NetMessage::decode_envelope(&wire).unwrap();
        let crate::NetMessage::GameEvents(decoded) = decoded else {
            panic!("expected game events");
        };
        assert_eq!(decoded.tick, packet.tick);
        assert_eq!(decoded.events.len(), packet.events.len());
        for (a, b) in decoded.events.iter().zip(packet.events.iter()) {
            assert_eq!(a.kind(), b.kind());
        }

        // Over the packet cap.
        let too_many: Vec<GameEvent> = (0..=MAX_EVENTS_PER_PACKET)
            .map(|_| GameEvent::Damage {
                target: 0x1_0000,
                amount: 1.0,
                source: PeerId::SERVER,
            })
            .collect();
        let packet = GameEventPacket::new(Tick::new(1), too_many);
        assert!(matches!(
            packet.validate(),
            Err(NetError::CountLimit {
                what: "game events",
                ..
            })
        ));
        // NetMessage::encode writes only the capped prefix (never an invalid packet).
        let wire = crate::NetMessage::GameEvents(packet).encode_envelope();
        let crate::NetMessage::GameEvents(decoded) = crate::NetMessage::decode_envelope(&wire).unwrap()
        else {
            panic!("expected game events");
        };
        assert_eq!(decoded.events.len(), MAX_EVENTS_PER_PACKET);
    }

    #[test]
    fn invalid_game_events_are_rejected() {
        let bad = [
            GameEvent::Damage {
                target: 0,
                amount: 1.0,
                source: PeerId::SERVER,
            },
            GameEvent::Damage {
                target: 0xFFFF,
                amount: 1.0,
                source: PeerId::SERVER,
            },
            GameEvent::Damage {
                target: 0x1_0000,
                amount: f32::NAN,
                source: PeerId::SERVER,
            },
            GameEvent::Damage {
                target: 0x1_0000,
                amount: -1.0,
                source: PeerId::SERVER,
            },
            GameEvent::Damage {
                target: 0x1_0000,
                amount: MAX_DAMAGE_AMOUNT + 1.0,
                source: PeerId::SERVER,
            },
            GameEvent::Damage {
                target: 0x1_0000,
                amount: 1.0,
                source: PeerId::NONE,
            },
            GameEvent::Death {
                target: 0x1_0000,
                killer: PeerId::NONE,
                killer_object: 0,
            },
            GameEvent::Death {
                target: 0x1_0000,
                killer: PeerId::SERVER,
                killer_object: 0xFFFF_FFFF,
            },
            GameEvent::ItemPicked {
                item: 0,
                peer: PeerId::new(1),
                section: "x".into(),
            },
            GameEvent::ItemPicked {
                item: 0x1_0000,
                peer: PeerId::NONE,
                section: "x".into(),
            },
            GameEvent::ItemPicked {
                item: 0x1_0000,
                peer: PeerId::new(1),
                section: "x".repeat(MAX_ITEM_SECTION_BYTES + 1),
            },
            GameEvent::Sound {
                source: 0x1_0000,
                kind: MAX_SOUND_KIND + 1,
                position: [0.0; 3],
                radius: 1.0,
            },
            GameEvent::Sound {
                source: 0,
                kind: 0,
                position: [0.0, f32::NAN, 0.0],
                radius: 1.0,
            },
            GameEvent::Sound {
                source: 0,
                kind: 0,
                position: [0.0; 3],
                radius: -1.0,
            },
            GameEvent::AnimEvent {
                object: 0,
                clip: 0,
                phase: 0.0,
            },
            GameEvent::AnimEvent {
                object: 0x1_0000,
                clip: 0,
                phase: 1.5,
            },
            GameEvent::AnimEvent {
                object: 0x1_0000,
                clip: 0,
                phase: f32::NAN,
            },
        ];
        for event in &bad {
            assert!(
                event.validate().is_err(),
                "expected rejection for {event:?}"
            );
            // Raw wire decoding never panics; wire-preserving failures still reject.
            let mut w = NetWriter::new();
            event.write_wire(&mut w);
            let bytes = w.into_vec();
            let _ = GameEvent::decode(&mut NetReader::new(&bytes));
        }
        // Failures that survive the wire representation reject on decode too.
        for event in [
            GameEvent::Damage {
                target: 0,
                amount: 1.0,
                source: PeerId::SERVER,
            },
            GameEvent::Damage {
                target: 0x1_0000,
                amount: f32::NAN,
                source: PeerId::SERVER,
            },
            GameEvent::Sound {
                source: 0,
                kind: MAX_SOUND_KIND + 1,
                position: [0.0; 3],
                radius: 1.0,
            },
            GameEvent::ItemPicked {
                item: 0,
                peer: PeerId::new(1),
                section: "x".into(),
            },
        ] {
            let mut w = NetWriter::new();
            event.write_wire(&mut w);
            let bytes = w.into_vec();
            assert!(GameEvent::decode(&mut NetReader::new(&bytes)).is_err());
        }
        // Valid edge cases.
        assert!(GameEvent::AnimEvent {
            object: 0x1_0000,
            clip: 0,
            phase: 1.0
        }
        .validate()
        .is_ok());
        assert!(GameEvent::Damage {
            target: 0x1_0000,
            amount: 0.0,
            source: PeerId::SERVER
        }
        .validate()
        .is_ok());
    }

    #[test]
    fn unknown_event_kind_and_oversized_packet_count_are_rejected() {
        let bytes = [99u8];
        let mut r = NetReader::new(&bytes);
        assert_eq!(
            GameEvent::decode(&mut r),
            Err(NetError::InvalidGameEventKind(99))
        );
        // Packet claiming more events than the cap.
        let mut w = NetWriter::new();
        w.write_varint_u64(1);
        w.write_varint_u32(MAX_EVENTS_PER_PACKET as u32 + 1);
        let bytes = w.into_vec();
        let mut r = NetReader::new(&bytes);
        assert!(matches!(
            GameEventPacket::decode(&mut r),
            Err(NetError::CountLimit {
                what: "game events",
                ..
            })
        ));
        // Truncated packet.
        let packet = GameEventPacket::new(Tick::new(1), sample_events());
        let mut w = NetWriter::new();
        packet.encode(&mut w).unwrap();
        let bytes = w.into_vec();
        for cut in 0..bytes.len() {
            let mut r = NetReader::new(&bytes[..cut]);
            let result = GameEventPacket::decode(&mut r);
            assert!(
                matches!(result, Err(NetError::UnexpectedEof { .. })),
                "cut {cut}: {result:?}"
            );
        }
    }

    #[test]
    fn event_queue_is_bounded_and_drops_oldest() {
        let mut queue = EventQueue::new(3);
        let event = |target: u32| GameEvent::Damage {
            target,
            amount: 1.0,
            source: PeerId::SERVER,
        };
        for i in 0..3 {
            queue.push(event(0x1_0000 + i));
        }
        assert_eq!(queue.len(), 3);
        assert_eq!(queue.dropped(), 0);
        queue.push(event(0x1_0010));
        assert_eq!(queue.len(), 3);
        assert_eq!(queue.dropped(), 1);
        assert_eq!(queue.pushed(), 4);
        let batch = queue.take_batch(2);
        assert_eq!(batch.len(), 2);
        assert!(matches!(batch[0], GameEvent::Damage { target, .. } if target == 0x1_0001));
        assert!(matches!(batch[1], GameEvent::Damage { target, .. } if target == 0x1_0002));
        assert_eq!(queue.len(), 1);
        let batch = queue.take_batch(10);
        assert_eq!(batch.len(), 1);
        assert!(matches!(batch[0], GameEvent::Damage { target, .. } if target == 0x1_0010));
        assert!(queue.is_empty());
        // Capacity is at least one.
        let mut tiny = EventQueue::new(0);
        tiny.push(event(0x1_0000));
        tiny.push(event(0x1_0001));
        assert_eq!(tiny.len(), 1);
        assert_eq!(tiny.dropped(), 1);
        tiny.clear();
        assert!(tiny.is_empty());
    }

    #[test]
    fn rpc_payload_roundtrip_and_limits() {
        let values = vec![
            RpcValue::Str("привет".to_owned()),
            RpcValue::Num(42.5),
            RpcValue::Bool(true),
            RpcValue::Bool(false),
            RpcValue::Num(-0.125),
        ];
        let bytes = encode_rpc_payload(&values).unwrap();
        assert_eq!(decode_rpc_payload(&bytes).unwrap(), values);

        // Empty payload.
        let bytes = encode_rpc_payload(&[]).unwrap();
        assert_eq!(decode_rpc_payload(&bytes).unwrap(), vec![]);

        // Too many arguments.
        let many = vec![RpcValue::Num(1.0); MAX_RPC_PAYLOAD_ARGS + 1];
        assert!(matches!(
            encode_rpc_payload(&many),
            Err(NetError::CountLimit {
                what: "rpc arguments",
                ..
            })
        ));
        // Oversized string.
        let long = vec![RpcValue::Str("a".repeat(MAX_RPC_STRING_BYTES + 1))];
        assert!(matches!(
            encode_rpc_payload(&long),
            Err(NetError::LengthLimit {
                what: "rpc string",
                ..
            })
        ));
        // Non-finite numbers.
        for bad in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            assert_eq!(
                encode_rpc_payload(&[RpcValue::Num(bad)]),
                Err(NetError::InvalidRpcValue)
            );
        }
        // Exact limits are accepted.
        let ok = vec![
            RpcValue::Str("a".repeat(MAX_RPC_STRING_BYTES)),
            RpcValue::Num(1.0),
        ];
        assert!(encode_rpc_payload(&ok).is_ok());

        // Malformed payload bytes.
        assert_eq!(decode_rpc_payload(&[]), Err(NetError::UnexpectedEof { needed: 1, available: 0 }));
        assert_eq!(
            decode_rpc_payload(&[MAX_RPC_PAYLOAD_ARGS as u8 + 1]),
            Err(NetError::CountLimit {
                what: "rpc arguments",
                count: MAX_RPC_PAYLOAD_ARGS + 1,
                max: MAX_RPC_PAYLOAD_ARGS
            })
        );
        assert_eq!(decode_rpc_payload(&[1, 9]), Err(NetError::InvalidRpcValueTag(9)));
        // Boolean tag with an invalid byte.
        assert_eq!(decode_rpc_payload(&[1, RPC_TAG_BOOL, 2]), Err(NetError::InvalidBool(2)));
        // Number tag with NaN bytes.
        let mut bytes = vec![1, RPC_TAG_NUM];
        bytes.extend_from_slice(&f64::NAN.to_le_bytes());
        assert_eq!(decode_rpc_payload(&bytes), Err(NetError::InvalidRpcValue));
        // Trailing bytes.
        let mut bytes = encode_rpc_payload(&[RpcValue::Bool(true)]).unwrap();
        bytes.push(0);
        assert_eq!(
            decode_rpc_payload(&bytes),
            Err(NetError::TrailingBytes { count: 1 })
        );
        // Oversized string length on the wire.
        let mut w = NetWriter::new();
        w.write_varint_u32(1);
        w.write_u8(RPC_TAG_STR);
        w.write_varint_u32(MAX_RPC_STRING_BYTES as u32 + 1);
        assert!(matches!(
            decode_rpc_payload(&w.into_vec()),
            Err(NetError::LengthLimit {
                what: "rpc string",
                ..
            })
        ));
        // Invalid UTF-8 string.
        let mut w = NetWriter::new();
        w.write_varint_u32(1);
        w.write_u8(RPC_TAG_STR);
        w.write_bytes(&[0xFF, 0xFE]);
        assert_eq!(decode_rpc_payload(&w.into_vec()), Err(NetError::InvalidUtf8));
    }

    #[test]
    fn rpc_names_are_validated() {
        for good in ["ping", "chat", "mod_a.echo", "net-ping", "a:b", "A1"] {
            assert!(validate_rpc_name(good).is_ok(), "{good}");
        }
        for bad in ["", " ", "bad name", "tab\tname", "slash/name", "я", &"a".repeat(MAX_RPC_NAME_BYTES + 1)] {
            assert_eq!(validate_rpc_name(bad), Err(NetError::InvalidRpcName), "{bad:?}");
        }
    }

    #[test]
    fn rpc_message_envelope_roundtrips_with_payload() {
        let payload = encode_rpc_payload(&[RpcValue::Str("hi".into()), RpcValue::Num(3.0)]).unwrap();
        let call = crate::RpcCall {
            name: "chat".to_owned(),
            args: payload,
        };
        let message = crate::NetMessage::Rpc(call.clone());
        let wire = message.encode_envelope();
        assert_eq!(crate::NetMessage::decode_envelope(&wire).unwrap(), message);
        assert_eq!(
            decode_rpc_payload(&call.args).unwrap(),
            vec![RpcValue::Str("hi".into()), RpcValue::Num(3.0)]
        );
    }
    #[test]
    fn hostile_oversized_and_truncated_wave22c_packets_are_rejected_without_panicking() {
        use crate::{NetMessage, PROTOCOL_VERSION};

        // Every prefix of a valid packet of each wave-22C tag is rejected cleanly.
        let messages = vec![
            NetMessage::Intent(IntentPacket::new(Intent::fire(
                7,
                Tick::new(42),
                0x1_0000,
                1.5,
                -0.25,
            ))),
            NetMessage::GameEvents(GameEventPacket::new(Tick::new(77), sample_events())),
            NetMessage::IntentReject(IntentReject::new(
                9,
                IntentKind::Pickup,
                IntentRejectCode::OutOfRange,
                "item is 12.5 m away".to_owned(),
            )),
        ];
        for message in &messages {
            let wire = message.encode_envelope();
            let decoded = NetMessage::decode_envelope(&wire).unwrap();
            assert_eq!(decoded.tag(), message.tag());
            // Angles are quantized on the wire; re-encoding the decoded packet is stable.
            assert_eq!(
                decoded.encode_envelope(),
                wire,
                "valid wave-22C packet must roundtrip"
            );
            for cut in 0..wire.len() {
                assert!(
                    NetMessage::decode_envelope(&wire[..cut]).is_err(),
                    "tag {} cut at {cut} of {} must fail",
                    message.tag(),
                    wire.len()
                );
            }
            let mut with_garbage = wire.clone();
            with_garbage.extend_from_slice(&[0xAA, 0xBB, 0xCC]);
            assert!(matches!(
                NetMessage::decode_envelope(&with_garbage),
                Err(NetError::TrailingBytes { count: 3 })
            ));
        }

        let version = PROTOCOL_VERSION as u8;
        // Hand-built hostile payloads: overlong varints, unknown tags/kinds/contexts, huge
        // counts and huge string lengths. All must fail without panicking or allocating.
        let hostile: Vec<Vec<u8>> = vec![
            // Overlong varint (> 10 bytes) in the intent tick.
            vec![
                version, 13, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0x01,
            ],
            // Fire target varint overflows u32.
            vec![version, 13, 1, 1, 1, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0x01, 0, 0, 0, 0],
            // Unknown intent kind 99.
            vec![version, 13, 1, 1, 99],
            // Interact with unknown context 99.
            vec![version, 13, 1, 1, 3, 1, 99],
            // Intent truncated mid-angle.
            vec![version, 13, 1, 1, 1, 1, 0],
            // Unknown tag 99 (inside the valid version).
            vec![version, 99, 1, 2, 3],
            // Old protocol version 3 with a wave-22C tag.
            vec![3, 13, 1, 1, 4],
            // Event packet claiming 0xFFFF_FFFF events.
            vec![version, 14, 1, 0xFF, 0xFF, 0xFF, 0xFF, 0x0F],
            // ItemPicked event with a 4 GiB section length.
            vec![
                version, 14, 1, 1, 3, 0x80, 0x80, 0x04, 1, 0, 0xFF, 0xFF, 0xFF, 0xFF, 0x0F,
            ],
            // Event packet truncated in the middle of an event.
            vec![version, 14, 1, 1, 1, 80, 80, 128, 63],
            // IntentReject with unknown reject code 200.
            vec![version, 15, 1, 1, 200, 0],
            // IntentReject with a huge reason length.
            vec![version, 15, 1, 1, 1, 0xFF, 0xFF, 0xFF, 0xFF, 0x0F],
        ];
        for bytes in &hostile {
            let result = NetMessage::decode_envelope(bytes);
            assert!(result.is_err(), "hostile bytes {bytes:02X?} must be rejected");
        }

        // Deterministic garbage fuzz over the wave-22C tags: never panics.
        let mut seed = 0xC0DE_22C5u32;
        for _ in 0..2048 {
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            let len = 1 + (seed >> 24) as usize % 40;
            let mut bytes = Vec::with_capacity(len + 1);
            bytes.push(version);
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            bytes.push(match seed % 3 {
                0 => 13,
                1 => 14,
                _ => 15,
            });
            for _ in 1..len {
                seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
                bytes.push((seed >> 16) as u8);
            }
            let _ = NetMessage::decode_envelope(&bytes);
        }
    }
}
