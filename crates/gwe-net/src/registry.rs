//! Network registries: protocol messages, RPC names, gameplay events and RNG
//! streams (plan 45 §4.13, §8.2, §8.4; stage API-2b).
//!
//! The protocol itself (v4 tags, codecs, `NetMessage`, `GameEvent`, ...) is
//! untouched; this module adds owner-tagged [`gwe_registry::Registry`] tables
//! that describe what travels on the wire and how addons may extend it:
//!
//! * [`NetRegistries::builtin`] registers every protocol message tag of
//!   `messages.rs` (18 tags of protocol v5, in tag order)
//!   with its real channel, direction, payload schema descriptor and the
//!   validator that already guards it; the five [`GameEventKind`]s of wave 22C
//!   as server events; and the two default RNG streams (`world`, `level`).
//! * RPC names are free-form in the protocol (`validate_rpc_name`), so the
//!   RPC registry starts empty and carries the protocol limits
//!   ([`MAX_RPC_NAME_BYTES`], [`MAX_RPC_ARGS`], [`MAX_RPC_PAYLOAD_ARGS`],
//!   [`MAX_RPC_STRING_BYTES`]) per record.
//! * The RNG stream registry describes deterministic streams (`world`,
//!   `level`, `addon:<id>/<stream>`, `object:<id>`) for plan 45 §8.4;
//!   `SplitMix64` (`gwe_net::SplitMix64`) is the only algorithm implemented
//!   in this build.
//!
//! Every record projects to a patchable [`Value`] map (`*_value`) for
//! `PatchLayer` data patches with rollback.
//!
//! Wiring `gwe.net.*` / `api->net_*` onto these registries, an addon message
//! tag range in protocol v5 and RNG state in save sections are API-5/API-6.

use gwe_registry::{
    AddonId, Ctx, HubError, Owner, Registry, RegistryError, RegistryHub, RegistryRef,
    RegisterOutcome, Value,
};

use crate::intents::validate_rpc_name;
use crate::{
    Channel, GameEventKind, MAX_EVENTS_PER_PACKET, MAX_RPC_ARGS, MAX_RPC_NAME_BYTES,
    MAX_RPC_PAYLOAD_ARGS, MAX_RPC_STRING_BYTES,
};

/// Builtin provider id of the protocol definitions.
pub const BUILTIN_PROVIDER: &str = "gwe-net";

/// Maximum byte length of an RNG stream name.
pub const MAX_STREAM_NAME_BYTES: usize = 128;

/// Direction of a protocol message on the wire.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum NetMessageDirection {
    /// Client to server only.
    ClientToServer,
    /// Server to client only.
    ServerToClient,
    /// Both directions.
    Both,
}

impl NetMessageDirection {
    /// Lower-case name for logs, schemas and patches.
    pub const fn name(self) -> &'static str {
        match self {
            NetMessageDirection::ClientToServer => "client_to_server",
            NetMessageDirection::ServerToClient => "server_to_client",
            NetMessageDirection::Both => "both",
        }
    }
}

/// One protocol message descriptor: tag, channel, direction, schema and the
/// validator that already guards the payload in this crate.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NetMessageDef {
    /// Wire tag byte (first payload byte, `NetMessage::tag`).
    pub tag: u8,
    /// Lower-case message name (`client_hello`, `snapshot_ack`, ...).
    pub name: String,
    /// Transport channel the session layer sends the message on.
    pub channel: Channel,
    /// Direction of the message on the wire.
    pub direction: NetMessageDirection,
    /// Schema descriptor (`<name>.v1`); the binary layout lives in `messages.rs`.
    pub schema: String,
    /// Descriptor of the validator function that guards the payload, if any
    /// (for example `PlayerStatesPacket::validate`).
    pub validator: Option<String>,
    /// Payload byte limit of the message, `0` when only the transport
    /// [`crate::DEFAULT_MAX_PAYLOAD`] applies.
    pub max_payload_bytes: usize,
}

/// Who is allowed to issue an RPC name.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum RpcAuthority {
    /// Only a client may call it (server handles it).
    ClientToServer,
    /// Only the server may call it (clients handle it).
    ServerToClient,
    /// Both sides may call it.
    Both,
}

impl RpcAuthority {
    /// Lower-case name for logs, schemas and patches.
    pub const fn name(self) -> &'static str {
        match self {
            RpcAuthority::ClientToServer => "client_to_server",
            RpcAuthority::ServerToClient => "server_to_client",
            RpcAuthority::Both => "both",
        }
    }
}

/// One RPC name descriptor (`<id>.<name>` for addons).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RpcDef {
    /// RPC name; validated by [`validate_rpc_name`] (≤ [`MAX_RPC_NAME_BYTES`]).
    pub name: String,
    /// Argument schema descriptor (for example `args: none`).
    pub schema: String,
    /// Who may issue the call.
    pub authority: RpcAuthority,
    /// Maximum encoded argument bytes (≤ [`MAX_RPC_ARGS`]).
    pub max_args_bytes: usize,
    /// Maximum positional arguments (≤ [`MAX_RPC_PAYLOAD_ARGS`]).
    pub max_args: usize,
    /// Maximum byte length of one string argument (≤ [`MAX_RPC_STRING_BYTES`]).
    pub max_string_bytes: usize,
}

impl RpcDef {
    /// RPC descriptor with the protocol limits
    /// ([`MAX_RPC_ARGS`], [`MAX_RPC_PAYLOAD_ARGS`], [`MAX_RPC_STRING_BYTES`]).
    pub fn new(name: impl Into<String>, schema: impl Into<String>, authority: RpcAuthority) -> Self {
        Self {
            name: name.into(),
            schema: schema.into(),
            authority,
            max_args_bytes: MAX_RPC_ARGS,
            max_args: MAX_RPC_PAYLOAD_ARGS,
            max_string_bytes: MAX_RPC_STRING_BYTES,
        }
    }
}

/// Recipient filter of a server event.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum RecipientFilter {
    /// Every joined client.
    All,
    /// Clients whose interest set covers the event (replication interest).
    Interest,
    /// Explicit target peers only.
    Explicit,
}

impl RecipientFilter {
    /// Lower-case name for logs, schemas and patches.
    pub const fn name(self) -> &'static str {
        match self {
            RecipientFilter::All => "all",
            RecipientFilter::Interest => "interest",
            RecipientFilter::Explicit => "explicit",
        }
    }
}

/// One server gameplay event descriptor (a [`GameEventKind`] plus delivery
/// policy).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NetEventDef {
    /// Lower-case event name (`GameEventKind::name` for builtins).
    pub name: String,
    /// Wire kind of the event (`GameEventKind::as_u8`, `1..=5`).
    pub kind: GameEventKind,
    /// Channel the event packet travels on (must be reliable).
    pub channel: Channel,
    /// Maximum events per [`crate::GameEventPacket`] (≤ [`MAX_EVENTS_PER_PACKET`]).
    pub max_per_packet: usize,
    /// Which clients receive the event.
    pub recipient_filter: RecipientFilter,
}

/// Algorithm of a deterministic RNG stream.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum RngAlgorithm {
    /// SplitMix64 (`gwe_net::SplitMix64`), implemented in this crate.
    SplitMix64,
    /// xoshiro256** (plan 45 §8.4), declared for configuration; not
    /// implemented by this build yet (`is_implemented` is `false`).
    Xoshiro256StarStar,
}

impl RngAlgorithm {
    /// Lower-case algorithm name for logs, schemas and patches.
    pub const fn name(self) -> &'static str {
        match self {
            RngAlgorithm::SplitMix64 => "splitmix64",
            RngAlgorithm::Xoshiro256StarStar => "xoshiro256**",
        }
    }

    /// True when this build actually implements the algorithm.
    pub const fn is_implemented(self) -> bool {
        matches!(self, RngAlgorithm::SplitMix64)
    }
}

/// One deterministic RNG stream descriptor (plan 45 §8.4).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RngStreamDef {
    /// Stream name: `world`, `level`, `level:<name>`, `addon:<id>/<stream>` or
    /// `object:<id>` ([`validate_stream_name`]).
    pub name: String,
    /// Generator algorithm.
    pub algorithm: RngAlgorithm,
    /// Fixed seed; `None` derives the seed from the world seed of the session
    /// (or restores it from the save section).
    pub seed: Option<u64>,
    /// True when the server owns the stream in multiplayer (clients never
    /// advance it on their own).
    pub server_authoritative: bool,
    /// True when the stream state is persisted in a save section
    /// (`engine.rng` / `addon.<id>.rng`).
    pub persistent: bool,
}

/// Validates an RNG stream name (plan 45 §8.4):
/// `world`, `level`, `level:<name>`, `addon:<id>/<stream>` or `object:<id>`.
pub fn validate_stream_name(name: &str) -> bool {
    if name.is_empty() || name.len() > MAX_STREAM_NAME_BYTES {
        return false;
    }
    if name == "world" || name == "level" {
        return true;
    }
    if let Some(rest) = name.strip_prefix("level:") {
        return !rest.is_empty()
            && rest.len() <= 64
            && rest
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'_' | b'-'));
    }
    if let Some(rest) = name.strip_prefix("addon:") {
        let Some((id, stream)) = rest.split_once('/') else {
            return false;
        };
        return AddonId::is_valid(id)
            && !stream.is_empty()
            && stream.len() <= 64
            && stream
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'_' | b'-'));
    }
    if let Some(rest) = name.strip_prefix("object:") {
        return !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit());
    }
    false
}

/// One builtin protocol message row: `(tag, name, channel, direction, schema,
/// validator, max_payload_bytes)` taken from the `messages.rs` tag table and
/// the channels the session layer (`gwe-net-session`) sends each message on.
type BuiltinMessage = (
    u8,
    &'static str,
    Channel,
    NetMessageDirection,
    &'static str,
    Option<&'static str>,
    usize,
);

/// Every protocol message of `messages.rs` (tags 1–18, in tag order).
const BUILTIN_MESSAGES: &[BuiltinMessage] = &[
    // Handshake (reliable ordered).
    (1, "client_hello", Channel::ReliableOrdered, NetMessageDirection::ClientToServer, "client_hello.v1", Some("ClientHello::check_against"), 0),
    (2, "server_welcome", Channel::ReliableOrdered, NetMessageDirection::ServerToClient, "server_welcome.v1", None, 0),
    (3, "server_reject", Channel::ReliableOrdered, NetMessageDirection::ServerToClient, "server_reject.v1", None, 0),
    // Keep-alive.
    (4, "ping", Channel::Unreliable, NetMessageDirection::Both, "ping.v1", None, 0),
    (5, "pong", Channel::Unreliable, NetMessageDirection::Both, "pong.v1", None, 0),
    // Player input, snapshots and RPC.
    (6, "input", Channel::Unreliable, NetMessageDirection::ClientToServer, "input.v1", None, 0),
    (7, "delta", Channel::Unreliable, NetMessageDirection::ServerToClient, "snapshot_delta.v1", Some("ObjectDelta::validate_id"), 0),
    (8, "snapshot_request", Channel::ReliableUnordered, NetMessageDirection::ClientToServer, "snapshot_request.v1", None, 0),
    (9, "rpc", Channel::ReliableOrdered, NetMessageDirection::Both, "rpc.v1", Some("validate_rpc_name"), MAX_RPC_ARGS),
    (10, "disconnect", Channel::ReliableOrdered, NetMessageDirection::Both, "disconnect.v1", None, 0),
    (11, "snapshot_ack", Channel::Unreliable, NetMessageDirection::ClientToServer, "snapshot_ack.v1", None, 0),
    (12, "player_states", Channel::Unreliable, NetMessageDirection::ServerToClient, "player_states.v2", Some("PlayerStatesPacket::validate"), 0),
    // Gameplay intents and events (wave 22C).
    (13, "intent", Channel::ReliableOrdered, NetMessageDirection::ClientToServer, "intent.v1", Some("IntentPacket::validate"), 0),
    (14, "game_events", Channel::ReliableOrdered, NetMessageDirection::ServerToClient, "game_events.v1", Some("GameEventPacket::validate"), 0),
    (15, "intent_reject", Channel::ReliableUnordered, NetMessageDirection::ServerToClient, "intent_reject.v1", Some("IntentReject::validate"), 0),
    // Session resume (wave 23C).
    (16, "resume_hello", Channel::ReliableOrdered, NetMessageDirection::ClientToServer, "resume_hello.v1", None, 0),
    (17, "session_token", Channel::ReliableOrdered, NetMessageDirection::ServerToClient, "session_token.v1", None, 0),
    // Split full snapshot parts (plan 53 N2, protocol v5).
    (18, "snapshot_part", Channel::ReliableUnordered, NetMessageDirection::ServerToClient, "snapshot_part.v1", Some("SnapshotPart::decode"), 0),
    (19, "ragdoll_delta", Channel::ReliableOrdered, NetMessageDirection::ServerToClient, "ragdoll_delta.v1", Some("RagdollDelta::validate"), 0),
];
/// The five server gameplay events of wave 22C (`GameEventKind`).
const BUILTIN_EVENT_KINDS: [GameEventKind; 5] = [
    GameEventKind::Damage,
    GameEventKind::Death,
    GameEventKind::ItemPicked,
    GameEventKind::Sound,
    GameEventKind::AnimEvent,
];

/// Default RNG streams of plan 45 §8.4: `world` (seed of the session) and
/// `level` (derived per level).
const BUILTIN_STREAMS: [&str; 2] = ["world", "level"];

/// Counts of one [`NetRegistries`] set.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct NetRegistryCounts {
    /// Registered message descriptors.
    pub messages: usize,
    /// Registered RPC names.
    pub rpcs: usize,
    /// Registered server events.
    pub events: usize,
    /// Registered RNG streams.
    pub rng_streams: usize,
}

/// Owner-tagged network registries (plan 45 §4.13).
#[derive(Clone, Debug)]
pub struct NetRegistries {
    messages: Registry<String, NetMessageDef>,
    rpcs: Registry<String, RpcDef>,
    events: Registry<String, NetEventDef>,
    rng_streams: Registry<String, RngStreamDef>,
}

impl Default for NetRegistries {
    fn default() -> Self {
        Self::empty()
    }
}

impl NetRegistries {
    /// Empty registries.
    pub fn empty() -> Self {
        Self {
            messages: Registry::new("net_messages"),
            rpcs: Registry::new("net_rpcs"),
            events: Registry::new("net_events"),
            rng_streams: Registry::new("rng_streams"),
        }
    }

    /// Registries pre-populated with the protocol message table (18 tags),
    /// the five server gameplay events and the `world`/`level` RNG streams.
    /// Builtins go through the same `register_ordered` path as addons and are
    /// owned by `Ctx::builtin("gwe-net")`.
    pub fn builtin() -> Self {
        let mut out = Self::empty();
        let mut ctx = Ctx::builtin(BUILTIN_PROVIDER);
        for &(tag, name, channel, direction, schema, validator, max_payload_bytes) in BUILTIN_MESSAGES {
            let def = NetMessageDef {
                tag,
                name: name.to_string(),
                channel,
                direction,
                schema: schema.to_string(),
                validator: validator.map(str::to_string),
                max_payload_bytes,
            };
            let _ = out
                .messages
                .register_ordered(def.name.clone(), def, i32::from(tag), &mut ctx);
        }
        for (index, kind) in BUILTIN_EVENT_KINDS.iter().enumerate() {
            let name = kind.name().to_string();
            let def = NetEventDef {
                name: name.clone(),
                kind: *kind,
                channel: Channel::ReliableOrdered,
                max_per_packet: MAX_EVENTS_PER_PACKET,
                recipient_filter: RecipientFilter::All,
            };
            let _ = out
                .events
                .register_ordered(name, def, index as i32, &mut ctx);
        }
        for (index, name) in BUILTIN_STREAMS.iter().enumerate() {
            let def = RngStreamDef {
                name: (*name).to_string(),
                algorithm: RngAlgorithm::SplitMix64,
                seed: None,
                server_authoritative: true,
                persistent: true,
            };
            let _ = out
                .rng_streams
                .register_ordered((*name).to_string(), def, index as i32, &mut ctx);
        }
        out
    }

    /// Register (or override) one message descriptor. The key is the
    /// lower-cased name and the order is the wire tag, so iteration follows
    /// tag order.
    pub fn register_message(
        &mut self,
        def: NetMessageDef,
        ctx: &mut Ctx,
    ) -> Result<RegisterOutcome, RegistryError> {
        let key = def.name.to_ascii_lowercase();
        let order = i32::from(def.tag);
        self.messages.register_ordered(key, def, order, ctx)
    }

    /// Register (or override) one RPC name.
    pub fn register_rpc(
        &mut self,
        def: RpcDef,
        ctx: &mut Ctx,
    ) -> Result<RegisterOutcome, RegistryError> {
        let key = def.name.to_ascii_lowercase();
        self.rpcs.register(key, def, ctx)
    }

    /// Register (or override) one server event descriptor.
    pub fn register_event(
        &mut self,
        def: NetEventDef,
        ctx: &mut Ctx,
    ) -> Result<RegisterOutcome, RegistryError> {
        let key = def.name.to_ascii_lowercase();
        self.events.register(key, def, ctx)
    }

    /// Register (or override) one RNG stream.
    pub fn register_stream(
        &mut self,
        def: RngStreamDef,
        ctx: &mut Ctx,
    ) -> Result<RegisterOutcome, RegistryError> {
        let key = def.name.to_ascii_lowercase();
        self.rng_streams.register(key, def, ctx)
    }

    /// Message descriptor by name (ASCII case-insensitive).
    pub fn message(&self, name: &str) -> Option<&NetMessageDef> {
        self.messages.get(&name.to_ascii_lowercase())
    }

    /// Message descriptor by wire tag.
    pub fn message_by_tag(&self, tag: u8) -> Option<&NetMessageDef> {
        self.messages.iter().find(|(_, e)| e.value.tag == tag).map(|(_, e)| &e.value)
    }

    /// RPC descriptor by name (ASCII case-insensitive).
    pub fn rpc(&self, name: &str) -> Option<&RpcDef> {
        self.rpcs.get(&name.to_ascii_lowercase())
    }

    /// Server event descriptor by name (ASCII case-insensitive).
    pub fn event(&self, name: &str) -> Option<&NetEventDef> {
        self.events.get(&name.to_ascii_lowercase())
    }

    /// RNG stream descriptor by name (ASCII case-insensitive).
    pub fn stream(&self, name: &str) -> Option<&RngStreamDef> {
        self.rng_streams.get(&name.to_ascii_lowercase())
    }

    /// Number of registered message descriptors.
    pub fn len(&self) -> usize {
        self.messages.len()
    }

    /// True when no message descriptor is registered.
    pub fn is_empty(&self) -> bool {
        self.messages.is_empty()
    }

    /// Number of registered RPC names.
    pub fn rpc_count(&self) -> usize {
        self.rpcs.len()
    }

    /// Number of registered server events.
    pub fn event_count(&self) -> usize {
        self.events.len()
    }

    /// Number of registered RNG streams.
    pub fn stream_count(&self) -> usize {
        self.rng_streams.len()
    }

    /// All four counts at once.
    pub fn counts(&self) -> NetRegistryCounts {
        NetRegistryCounts {
            messages: self.messages.len(),
            rpcs: self.rpcs.len(),
            events: self.events.len(),
            rng_streams: self.rng_streams.len(),
        }
    }

    /// Underlying message registry.
    pub fn messages(&self) -> &Registry<String, NetMessageDef> {
        &self.messages
    }

    /// Mutable access to the message registry.
    pub fn messages_mut(&mut self) -> &mut Registry<String, NetMessageDef> {
        &mut self.messages
    }

    /// Underlying RPC registry.
    pub fn rpcs(&self) -> &Registry<String, RpcDef> {
        &self.rpcs
    }

    /// Mutable access to the RPC registry.
    pub fn rpcs_mut(&mut self) -> &mut Registry<String, RpcDef> {
        &mut self.rpcs
    }

    /// Underlying event registry.
    pub fn events(&self) -> &Registry<String, NetEventDef> {
        &self.events
    }

    /// Mutable access to the event registry.
    pub fn events_mut(&mut self) -> &mut Registry<String, NetEventDef> {
        &mut self.events
    }

    /// Underlying RNG stream registry.
    pub fn rng_streams(&self) -> &Registry<String, RngStreamDef> {
        &self.rng_streams
    }

    /// Mutable access to the RNG stream registry.
    pub fn rng_streams_mut(&mut self) -> &mut Registry<String, RngStreamDef> {
        &mut self.rng_streams
    }

    /// Owner of a message descriptor, if registered.
    pub fn owner_of(&self, name: &str) -> Option<&Owner> {
        self.messages
            .get_entry(&name.to_ascii_lowercase())
            .map(|entry| &entry.owner)
    }

    /// Remove every message/RPC/event/stream owned by `owner`. Returns
    /// `(messages, rpcs, events, streams)`.
    pub fn remove_owner(&mut self, owner: &Owner) -> (usize, usize, usize, usize) {
        (
            self.messages.remove_owner(owner),
            self.rpcs.remove_owner(owner),
            self.events.remove_owner(owner),
            self.rng_streams.remove_owner(owner),
        )
    }

    /// Checks the registries against the protocol rules and returns one
    /// human-readable problem per violation (empty = valid).
    ///
    /// Rules: message tags are non-zero and unique, names are non-empty
    /// lower-case; RPC names pass [`validate_rpc_name`] and stay within the
    /// protocol limits; event channels are reliable and `max_per_packet` is
    /// within `1..=MAX_EVENTS_PER_PACKET`; stream names pass
    /// [`validate_stream_name`] and use an implemented algorithm.
    pub fn validate(&self) -> Vec<String> {
        let mut problems = Vec::new();
        let mut tags: Vec<(u8, &str)> = Vec::new();
        for (_, entry) in self.messages.iter() {
            let def = &entry.value;
            let key = def.name.as_str();
            if def.tag == 0 {
                problems.push(format!("message '{key}': tag must not be 0"));
            }
            if let Some((_, other)) = tags.iter().find(|(tag, _)| *tag == def.tag) {
                problems.push(format!(
                    "message '{key}': tag {} already used by '{other}'",
                    def.tag
                ));
            }
            tags.push((def.tag, key));
            if def.schema.is_empty() {
                problems.push(format!("message '{key}': schema descriptor is empty"));
            }
            if def.validator.as_deref() == Some("") {
                problems.push(format!("message '{key}': validator descriptor is empty"));
            }
        }
        for (_, entry) in self.rpcs.iter() {
            let def = &entry.value;
            if validate_rpc_name(&def.name).is_err() {
                problems.push(format!(
                    "rpc '{}': invalid name (1..={MAX_RPC_NAME_BYTES} bytes of [A-Za-z0-9_.:-])",
                    def.name
                ));
            }
            if def.schema.is_empty() {
                problems.push(format!("rpc '{}': schema descriptor is empty", def.name));
            }
            if def.max_args_bytes == 0 || def.max_args_bytes > MAX_RPC_ARGS {
                problems.push(format!(
                    "rpc '{}': max_args_bytes {} outside 1..={MAX_RPC_ARGS}",
                    def.name, def.max_args_bytes
                ));
            }
            if def.max_args > MAX_RPC_PAYLOAD_ARGS {
                problems.push(format!(
                    "rpc '{}': max_args {} exceeds {MAX_RPC_PAYLOAD_ARGS}",
                    def.name, def.max_args
                ));
            }
            if def.max_string_bytes > MAX_RPC_STRING_BYTES {
                problems.push(format!(
                    "rpc '{}': max_string_bytes {} exceeds {MAX_RPC_STRING_BYTES}",
                    def.name, def.max_string_bytes
                ));
            }
        }
        for (_, entry) in self.events.iter() {
            let def = &entry.value;
            if !def.channel.is_reliable() {
                problems.push(format!(
                    "event '{}': channel '{}' is not reliable",
                    def.name,
                    def.channel.name()
                ));
            }
            if def.max_per_packet == 0 || def.max_per_packet > MAX_EVENTS_PER_PACKET {
                problems.push(format!(
                    "event '{}': max_per_packet {} outside 1..={MAX_EVENTS_PER_PACKET}",
                    def.name, def.max_per_packet
                ));
            }
            if def.kind.as_u8() == 0 || def.kind.as_u8() > 5 {
                problems.push(format!("event '{}': unknown wire kind", def.name));
            }
        }
        for (_, entry) in self.rng_streams.iter() {
            let def = &entry.value;
            if !validate_stream_name(&def.name) {
                problems.push(format!(
                    "rng stream '{}': invalid name (world, level[:<name>], addon:<id>/<stream>, object:<id>)",
                    def.name
                ));
            }
            if !def.algorithm.is_implemented() {
                problems.push(format!(
                    "rng stream '{}': algorithm '{}' is not implemented",
                    def.name,
                    def.algorithm.name()
                ));
            }
        }
        problems
    }

    /// Move the registries into a shared [`RegistryHub`] as `gwe-net`.
    pub fn into_hub(self, hub: &RegistryHub) -> Result<RegistryRef<Self>, HubError> {
        hub.insert("gwe-net.registries", self)
    }
}

/// Project a message descriptor to a patchable [`Value`] map (`tag`, `name`,
/// `channel`, `channel_id`, `direction`, `schema`, `validator`,
/// `max_payload_bytes`).
pub fn net_message_value(def: &NetMessageDef) -> Value {
    Value::map([
        ("tag", Value::Int(i64::from(def.tag))),
        ("name", Value::Str(def.name.clone())),
        ("channel", Value::Str(def.channel.name().to_string())),
        ("channel_id", Value::Int(i64::from(def.channel.as_u8()))),
        ("direction", Value::Str(def.direction.name().to_string())),
        ("schema", Value::Str(def.schema.clone())),
        (
            "validator",
            def.validator.clone().map(Value::Str).unwrap_or(Value::Null),
        ),
        (
            "max_payload_bytes",
            Value::Int(def.max_payload_bytes as i64),
        ),
    ])
}

/// Project an RPC descriptor to a patchable [`Value`] map (`name`, `schema`,
/// `authority`, `max_args_bytes`, `max_args`, `max_string_bytes`).
pub fn rpc_value(def: &RpcDef) -> Value {
    Value::map([
        ("name", Value::Str(def.name.clone())),
        ("schema", Value::Str(def.schema.clone())),
        ("authority", Value::Str(def.authority.name().to_string())),
        ("max_args_bytes", Value::Int(def.max_args_bytes as i64)),
        ("max_args", Value::Int(def.max_args as i64)),
        ("max_string_bytes", Value::Int(def.max_string_bytes as i64)),
    ])
}

/// Project a server event descriptor to a patchable [`Value`] map (`name`,
/// `kind`, `kind_id`, `channel`, `max_per_packet`, `recipient_filter`).
pub fn net_event_value(def: &NetEventDef) -> Value {
    Value::map([
        ("name", Value::Str(def.name.clone())),
        ("kind", Value::Str(def.kind.name().to_string())),
        ("kind_id", Value::Int(i64::from(def.kind.as_u8()))),
        ("channel", Value::Str(def.channel.name().to_string())),
        ("max_per_packet", Value::Int(def.max_per_packet as i64)),
        (
            "recipient_filter",
            Value::Str(def.recipient_filter.name().to_string()),
        ),
    ])
}

/// Project an RNG stream descriptor to a patchable [`Value`] map (`name`,
/// `algorithm`, `seed`, `server_authoritative`, `persistent`).
pub fn rng_stream_value(def: &RngStreamDef) -> Value {
    Value::map([
        ("name", Value::Str(def.name.clone())),
        ("algorithm", Value::Str(def.algorithm.name().to_string())),
        (
            "seed",
            def.seed.map(|s| Value::Int(s as i64)).unwrap_or(Value::Null),
        ),
        (
            "server_authoritative",
            Value::Bool(def.server_authoritative),
        ),
        ("persistent", Value::Bool(def.persistent)),
    ])
}
