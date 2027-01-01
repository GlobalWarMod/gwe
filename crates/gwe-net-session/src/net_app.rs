//! Host/client network session of the application (wave 21C, D27).
//!
//! [`NetSession`] sits on top of the `gwe-net-udp` transport ([`UdpTransport`]) and the
//! `gwe-net` contract:
//!
//! * **Host** (`--host`, `--port`/`net_port`, `--max-clients`/`net_max_clients`, `--name`):
//!   binds an UDP socket on `0.0.0.0:<port>`, runs the transport handshake, waits for the
//!   application-level [`ClientHello`] of every connected peer, validates it against the host
//!   level fingerprint ([`LevelIdentity`]) and answers [`ServerWelcome`] (join) or
//!   [`ServerReject`] (refusal with a clear reason), logs join/leave events and keeps the link
//!   alive with ping/pong.
//! * **Client** (`--connect <ip:port>`, `--name`): connects to the host, sends [`ClientHello`]
//!   with [`PROTOCOL_VERSION`], level name and file hashes, waits for [`ServerWelcome`] or
//!   [`ServerReject`] (retries the hello every [`HELLO_RETRY`]), reports RTT and exits with a
//!   clear fatal error on rejection/timeout/lost host.
//! * Both roles emit a one-line status every [`STATUS_INTERVAL`] (`net: status ...`: role,
//!   phase, level, peers joined/max, RTT ms, packets/s rx/tx, drops) and expose the same line
//!   through [`NetSession::status_line`] (console command `net`).
//!
//! Polling is non-blocking and cheap: one `recv` loop (bounded by the transport) + a few timer
//! checks per frame; with no network activity the cost is one `WouldBlock` receive plus timer
//! comparisons (see the `idle_poll_is_cheap` test). Without `--host`/`--connect` no session is
//! created at all (zero overhead of the single-player runs).
//!
//! # Application handshake
//!
//! ```text
//! client                                        host
//!   (UDP transport handshake: Connect/ConnectAck/Connected, wave 21B)
//!   ClientHello  [protocol, level, configs_hash, geom_hash, cform_hash, name]
//!                                      ------>  check_against(host protocol + fingerprint)
//!   ServerWelcome [protocol, peer, tick, max_clients, server_name]   (join: logged)
//!                                      <------  or ServerReject [code, reason] (grace, then drop)
//!   Ping/Pong every second (RTT)         <---->  Ping/Pong, status line every second
//! ```
//!
//! # Level fingerprint
//!
//! [`level_identity`] hashes under the merged [`GameDataRoot`] (the installation root and its
//! `gamedata/` directory resolve to the same data directory, with unified separators):
//!
//! * `levels/<level>/level.geom` → `geom_hash` (raw file bytes);
//! * `levels/<level>/level.cform` → `cform_hash` (raw file bytes);
//! * `configs_hash` — the effective game definitions from the versioned
//!   [`gwe_configs::manifest::GameManifest`] (every normalized section of the whole config
//!   tree after inheritance resolution, provider order, class-resolution version) together
//!   with the normalized definitions of `levels/<level>/level.ltx` (plan 95 N3): editing
//!   `configs/weapons/alt.ltx` changes the class of a section and therefore the identity,
//!   while a comment or a translation edit does not.
//!
//! The manifest version and hash are carried on [`LevelIdentity`] (`manifest_version`,
//! `manifest_hash`) and in [`WorldDataProfile`]. [`GameDataRoot::manifest`] computes the
//! shared result once; `session_map` / `validate_map_identity` reuse it for the identity and
//! the profile. The handshake wire layout is unchanged (`configs_hash`, `geom_hash`,
//! `cform_hash`), but the meaning of `configs_hash` changed in protocol v6: older peers are
//! rejected explicitly by the protocol version check (`PROTOCOL_VERSION`).
//!
//! A client with a different level name or a different hash is rejected by
use std::collections::HashMap;
use std::time::Instant;

pub mod discovery;
pub mod intents;
pub mod players;
mod props;
mod ragdolls;
mod shot_audio;
mod orders;
mod order_wire;
mod living_world;
pub use shot_audio::ShotFlyby;
pub use props::MAX_PROP_SNAPSHOT_BYTES;
mod travel;
pub mod reconnect;
pub mod server_save;
pub mod replication;

use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::Duration;

use gwe_configs::manifest::GameManifest;

use gwe_lua_api::{EventValue, NetPeerInfo, NetRpcValue, SharedNet};
use gwe_net::{
    decode_rpc_payload, encode_rpc_payload, validate_rpc_name, Channel, ClientHello, Disconnect,
    EventQueue, GameEvent, GameEventPacket, Intent, IntentPacket, IntentReject, NetEvent,
    NetMessage, PeerId, Ping, PlayerStatesPacket, Pong, RejectCode, RpcCall, RpcValue,
    ServerReject, ServerWelcome, SnapshotAck, SnapshotDelta, SnapshotPart, SnapshotRequest, Tick,
    Transport, TransportError, MAX_EVENTS_PER_PACKET, PROTOCOL_VERSION,
};
use gwe_net_udp::{TransportConfig, TransportStats, UdpTransport};

use crate::water_field::WaterField;
use gwe_items::WorldItem;

/// Authoritative presentation of an NPC in the client's interest set.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RemoteNpc {
    pub slot: u32,
    pub generation: u32,
    pub position: [f32; 3],
    pub velocity: [f32; 3],
    pub yaw: f32,
    pub hp: f32,
    pub tick: u64,
    pub alive: bool,
    pub grounded: bool,
    pub swimming: bool,
    pub downed: bool,
    pub air_since_tick: Option<u64>,
    pub death_tick: Option<u64>,
    pub motion_epoch: u32,
    pub weapon: u64,
    pub cover: Option<gwe_configs::cover_profiles::CoverPose>,
    /// Server tick of this living NPC's most recent confirmed shot.
    pub last_shot_tick: Option<u64>,
    pub reload_window: Option<(u64, u64)>,
    pub ammo: u32,
    pub aiming: bool,
}

/// Source of the host's authoritative world items consumed by [`NetSession::configure_items`].
///
/// `gwe-app` implements it for `items_app::ItemsApp` (items from the level spawn + static
/// visual ids); the dedicated server (`gwe-headless --dedicated`) passes its own item list
/// and empty visuals.
pub trait ItemsSource {
    /// World items replicated as kind [`replication::KIND_ITEM`].
    fn world_items(&self) -> &[WorldItem];
    /// Static visual ids of a spawn object (empty when there is no renderer).
    fn item_visuals(&self, spawn_id: u32) -> &[u32];
}

/// Default UDP port of a host (`net_port` cvar default, `--port`).
pub const DEFAULT_PORT: u16 = 27015;
/// Default client slots of a host (`net_max_clients` cvar default, `--max-clients`).
pub const DEFAULT_MAX_CLIENTS: usize = 8;
/// Maximum client slots of a host (matches the `net_max_clients` cvar domain `1..=64`).
pub const MAX_CLIENTS_LIMIT: usize = 64;
/// Maximum character count of a player / host name (`--name`).
pub const MAX_NAME_CHARS: usize = 32;
/// Default player / host name (`--name`).
pub const DEFAULT_NAME: &str = "player";
/// Level name used by `--test-scene` sessions (no level assets, constant fingerprint).
pub const TEST_SCENE_LEVEL: &str = "test_scene";

// ---------------------------------------------------------------------------------------------
// Active session registry (plan 53 N1 load policy)
// ---------------------------------------------------------------------------------------------

/// Live [`NetSession`] instances: `(session id, owning thread)`. Used by the application to
/// refuse local save loading while a host or client session is active on the same thread.
static ACTIVE_SESSIONS: Mutex<Vec<(u64, std::thread::ThreadId)>> = Mutex::new(Vec::new());
static NEXT_SESSION_ID: AtomicU64 = AtomicU64::new(1);

fn activity_register() -> u64 {
    let id = NEXT_SESSION_ID.fetch_add(1, Ordering::Relaxed);
    if let Ok(mut sessions) = ACTIVE_SESSIONS.lock() {
        sessions.push((id, std::thread::current().id()));
    }
    id
}

fn activity_unregister(id: u64) {
    if id == 0 {
        return;
    }
    if let Ok(mut sessions) = ACTIVE_SESSIONS.lock() {
        sessions.retain(|(entry, _)| *entry != id);
    }
}

/// Plan 53 N1: `true` when a host or client [`NetSession`] is currently active on the
/// calling thread. Local save loading (`load_slot`) is refused while this is true: replacing
/// the world under an active session would desynchronize the replication base/epoch.
pub fn network_session_active() -> bool {
    let current = std::thread::current().id();
    ACTIVE_SESSIONS
        .lock()
        .map(|sessions| sessions.iter().any(|(_, thread)| *thread == current))
        .unwrap_or(false)
}

/// Interval of the application-level ping/pong heartbeat.
pub const PING_INTERVAL: Duration = Duration::from_secs(1);
/// Interval of the periodic `net: status ...` line.
pub const STATUS_INTERVAL: Duration = Duration::from_secs(1);
/// Retry interval of the client `ClientHello` while waiting for the welcome/reject.
pub const HELLO_RETRY: Duration = Duration::from_millis(500);
/// Time the client waits for `ServerWelcome`/`ServerReject` after the transport connected.
pub const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
/// Time the host waits for the `ClientHello` of a connected transport peer.
pub const PENDING_TIMEOUT: Duration = Duration::from_secs(10);
/// Lifetime of a transport half-open handshake on the host. The session object is created
/// before the renderer initialises and the first `poll` happens when the frame loop starts
/// (often ~1-2 s later), and the client may need a moment before it answers the `ConnectAck`;
/// the transport default (1 s) would expire the valid confirmation of a slow first poll.
pub const HALF_OPEN_TIMEOUT_MS: u64 = 10_000;
/// How long the host keeps a rejected peer connected so the reliable `ServerReject` can be
/// retransmitted before the peer is disconnected.
pub const REJECT_GRACE: Duration = Duration::from_millis(300);
/// Fixed server player simulation rate (Hz, wave 22B).
pub const PLAYER_TICK_HZ: u32 = 60;
/// Authoritative `PlayerStates` broadcast rate (Hz, wave 22B; every second server tick).
pub const PLAYER_STATE_HZ: u32 = 30;
/// Maximum server player ticks simulated per `poll` call (hitch guard).
pub const MAX_PLAYER_TICKS_PER_POLL: u32 = 4;

// ---------------------------------------------------------------------------------------------
// Hashing / level identity
// ---------------------------------------------------------------------------------------------

/// Streaming FNV-1a 64-bit hasher (deterministic, dependency-free).
#[derive(Clone, Copy, Debug)]
pub struct Fnv1a64 {
    state: u64,
}

impl Fnv1a64 {
    /// FNV-1a 64 offset basis.
    pub const OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
    /// FNV-1a 64 prime.
    pub const PRIME: u64 = 0x0000_0100_0000_01b3;

    /// New hasher at the offset basis.
    pub const fn new() -> Self {
        Self {
            state: Self::OFFSET_BASIS,
        }
    }

    /// Feeds `bytes` into the state.
    pub fn update(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            self.state ^= u64::from(byte);
            self.state = self.state.wrapping_mul(Self::PRIME);
        }
    }

    /// Current hash value.
    pub const fn finish(&self) -> u64 {
        self.state
    }
}

impl Default for Fnv1a64 {
    fn default() -> Self {
        Self::new()
    }
}

/// One-shot FNV-1a 64 of `bytes`.
pub fn fnv1a64(bytes: &[u8]) -> u64 {
    let mut hasher = Fnv1a64::new();
    hasher.update(bytes);
    hasher.finish()
}

/// Streams `path` through `hasher` (64 KiB buffer) and folds the byte length so file
/// boundaries inside one combined hash stay distinct. Returns the updated hash value.
fn hash_file_into(path: &Path, hasher: &mut Fnv1a64) -> Result<u64, String> {
    let mut file =
        File::open(path).map_err(|error| format!("cannot read {}: {error}", path.display()))?;
    let mut buffer = [0u8; 64 * 1024];
    let mut length = 0u64;
    loop {
        let read = file
            .read(&mut buffer)
            .map_err(|error| format!("cannot read {}: {error}", path.display()))?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
        length += read as u64;
    }
    hasher.update(&length.to_le_bytes());
    Ok(hasher.finish())
}

/// Hashes one file with FNV-1a 64.
fn hash_file(path: &Path) -> Result<u64, String> {
    let mut hasher = Fnv1a64::new();
    hash_file_into(path, &mut hasher)
}

/// The level/config identity a session validates in the handshake.
/// The level/config identity a session validates in the handshake.
///
/// `configs_hash` covers the effective game definitions manifest (plan 95 N3)
/// and the normalized `level.ltx`; `manifest_version`/`manifest_hash` carry
/// the manifest identity explicitly for the save fingerprint and reports.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LevelIdentity {
    /// Effective level name (or [`TEST_SCENE_LEVEL`]).
    pub name: String,
    /// Hash of the effective game definitions manifest and `level.ltx`
    /// (protocol v6; earlier builds hashed only `level.ltx` + `system.ltx`).
    pub configs_hash: u64,
    /// Hash of `level.geom`.
    pub geom_hash: u64,
    /// Hash of `level.cform`.
    pub cform_hash: u64,
    /// Version of the game definitions manifest ([`gwe_configs::manifest::MANIFEST_VERSION`]).
    pub manifest_version: u32,
    /// Hash of the game definitions manifest (`GameManifest::hash`).
    pub manifest_hash: u64,
}

/// Version of the level data profile the saves and route bindings are tied to
/// (plan 58, R3; version 2 adds the game definitions manifest, plan 95 N3).
/// Bumped whenever the set of level data defining a profile changes
/// (`level.ai`, `level.spawn`, `level.game`, the `all.spawn` subgraph, the
/// configs manifest); the world snapshot carries its own `Profile` section
/// with the concrete hashes and rejects a mismatch explicitly.
pub const LEVEL_PROFILE_VERSION: u32 = 2;

impl LevelIdentity {
    /// Constant identity of `--test-scene` sessions (no level assets, deterministic).
    pub fn test_scene() -> Self {
        Self {
            name: TEST_SCENE_LEVEL.to_owned(),
            configs_hash: fnv1a64(b"gwe test-scene configs v2"),
            geom_hash: fnv1a64(b"gwe test-scene geom v1"),
            cform_hash: fnv1a64(b"gwe test-scene cform v1"),
            manifest_version: gwe_configs::manifest::MANIFEST_VERSION,
            manifest_hash: fnv1a64(b"gwe test-scene manifest v1"),
        }
    }

    /// Combined fingerprint hash of the identity (`level_fingerprint` value).
    pub fn combined_hash(&self) -> u64 {
        let mut hasher = Fnv1a64::new();
        hasher.update(&self.configs_hash.to_le_bytes());
        hasher.update(&self.geom_hash.to_le_bytes());
        hasher.update(&self.cform_hash.to_le_bytes());
        hasher.update(&self.manifest_version.to_le_bytes());
        hasher.update(&self.manifest_hash.to_le_bytes());
        hasher.finish()
    }

    /// The [`gwe_net::LevelFingerprint`] the host compares [`ClientHello`]s against.
    pub fn fingerprint(&self) -> gwe_net::LevelFingerprint {
        gwe_net::LevelFingerprint {
            level: self.name.clone(),
            configs_hash: self.configs_hash,
            geom_hash: self.geom_hash,
            cform_hash: self.cform_hash,
        }
    }

    /// One-line summary for logs.
    pub fn summary_line(&self) -> String {
        format!(
            "level '{}' | configs {:#018x} (manifest v{} {:#018x}) geom {:#018x} cform {:#018x} combined {:#018x}",
            self.name,
            self.configs_hash,
            self.manifest_version,
            self.manifest_hash,
            self.geom_hash,
            self.cform_hash,
            self.combined_hash()
        )
    }
}

/// Rejects level names that could escape `<root>/gamedata/levels` or are empty.
fn validate_level_name(level: &str) -> Result<(), String> {
    if level.is_empty()
        || level == "."
        || level == ".."
        || level.contains('/')
        || level.contains('\\')
        || level.chars().any(|c| c.is_control())
    {
        return Err(format!("invalid level name '{level}'"));
    }
    Ok(())
}

/// Typed game-data root shared by the network identity and world profile.
///
/// The user may pass either the installation directory (`.../GlobalWarRust`) or
/// its `gamedata/` directory itself, with either separator style and any case
/// of the trailing `gamedata` name; both resolve to one `gamedata` directory so
/// `level_identity` and `world_data_profile` always hash the same files.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GameDataRoot {
    gamedata: PathBuf,
}

impl GameDataRoot {
    /// Resolves a user-supplied root once into the merged `gamedata` directory.
    ///
    /// Pure lexical resolution first (both `/` and `\` are separators, trailing
    /// separators are dropped, a trailing `gamedata` component is matched
    /// case-insensitively), then a filesystem check for a directory that is
    /// already a data directory (contains `gamedata/`, or `configs/`/`levels/`
    /// directly). The result is stable for every spelling of the same root.
    pub fn resolve(root: &str) -> Self {
        Self {
            gamedata: gwe_assets::resolve_gamedata_dir(root),
        }
    }

    /// Resolves a filesystem path root (see [`GameDataRoot::resolve`]).
    pub fn from_path(root: &Path) -> Self {
        Self::resolve(&root.to_string_lossy())
    }

    /// The resolved `gamedata` directory.
    pub fn gamedata(&self) -> &Path {
        &self.gamedata
    }

    /// Directory of one level (`<gamedata>/levels/<level>`).
    pub fn level_dir(&self, level: &str) -> PathBuf {
        self.gamedata.join("levels").join(level)
    }

    /// `configs` directory (`<gamedata>/configs`).
    pub fn configs_dir(&self) -> PathBuf {
        self.gamedata.join("configs")
    }

    /// `spawns` directory (`<gamedata>/spawns`).
    pub fn spawns_dir(&self) -> PathBuf {
        self.gamedata.join("spawns")
    }

    /// Computes the identity of `level` under this root (see the module docs
    /// for the files that are hashed). Missing files name the full path.
    ///
    /// Loads the versioned game definitions manifest; callers that also need
    /// the world data profile of the same snapshot share it through
    /// [`GameDataRoot::manifest`] + [`GameDataRoot::level_identity_with_manifest`].
    pub fn level_identity(&self, level: &str) -> Result<LevelIdentity, String> {
        // Validate the level and its geometry first: a bad root or level names
        // the missing level file, then the manifest is loaded once.
        validate_level_name(level)?;
        let (geom_hash, cform_hash) = self.level_geometry_hashes(level)?;
        let manifest = self.manifest()?;
        self.identity_from_parts(level, geom_hash, cform_hash, &manifest)
    }

    /// Computes the identity of `level` against an already computed game
    /// definitions manifest (plan 95 N3).
    pub fn level_identity_with_manifest(
        &self,
        level: &str,
        manifest: &GameManifest,
    ) -> Result<LevelIdentity, String> {
        validate_level_name(level)?;
        let (geom_hash, cform_hash) = self.level_geometry_hashes(level)?;
        self.identity_from_parts(level, geom_hash, cform_hash, manifest)
    }

    fn level_geometry_hashes(&self, level: &str) -> Result<(u64, u64), String> {
        let level_dir = self.level_dir(level);
        let geom_hash = hash_file(&level_dir.join("level.geom"))
            .map_err(|error| format!("level '{level}': {error}"))?;
        let cform_hash = hash_file(&level_dir.join("level.cform"))
            .map_err(|error| format!("level '{level}': {error}"))?;
        Ok((geom_hash, cform_hash))
    }

    fn identity_from_parts(
        &self,
        level: &str,
        geom_hash: u64,
        cform_hash: u64,
        manifest: &GameManifest,
    ) -> Result<LevelIdentity, String> {
        let level_ltx = self.level_dir(level).join("level.ltx");
        let level_bytes = std::fs::read(&level_ltx).map_err(|error| {
            format!("level '{level}': cannot read {}: {error}", level_ltx.display())
        })?;
        let level_hash = gwe_configs::manifest::document_hash(&gwe_assets::decode_text(&level_bytes));
        let mut configs = Fnv1a64::new();
        configs.update(CONFIGS_HASH_DOMAIN);
        configs.update(&manifest.manifest_version.to_le_bytes());
        configs.update(&manifest.hash.to_le_bytes());
        configs.update(&level_hash.to_le_bytes());
        Ok(LevelIdentity {
            name: level.to_owned(),
            configs_hash: configs.finish(),
            geom_hash,
            cform_hash,
            manifest_version: manifest.manifest_version,
            manifest_hash: manifest.hash,
        })
    }

    /// Loads the versioned manifest of the effective game definitions under
    /// this root (plan 95 N3): the shared result the network identity, the
    /// world data profile and the save fingerprint are all derived from.
    pub fn manifest(&self) -> Result<GameManifest, String> {
        GameManifest::load(&self.gamedata).map_err(|error| {
            format!(
                "game definitions manifest under {}: {error}",
                self.configs_dir().display()
            )
        })
    }
}

/// Computes the identity of `level` under `root` (the installation directory or
/// its `gamedata/` directory; see the module docs for the files that are
/// hashed). Missing files are reported with the full path.
pub fn level_identity(root: &str, level: &str) -> Result<LevelIdentity, String> {
    GameDataRoot::resolve(root).level_identity(level)
}

/// Pure helper: `(level name, combined fingerprint hash)` of `level` under `root`.
#[allow(dead_code)] // public session API; exercised by the fingerprint tests and callers of the module
pub fn level_fingerprint(root: &str, level: &str) -> Result<(String, u64), String> {
    let identity = level_identity(root, level)?;
    let hash = identity.combined_hash();
    Ok((identity.name, hash))
}

// ---------------------------------------------------------------------------------------------
// World readiness / map identity gate (plan 64 W1)
// ---------------------------------------------------------------------------------------------

/// Prefix of `all.spawn` covered by the world data profile (the subgraph the
/// 58/R3 snapshot `Profile` binding hashes).
const WORLD_PROFILE_ALL_SPAWN_PREFIX_BYTES: u64 = 1 << 20;

/// What the application's world loader produced before a network session is
/// published (plan 64 W1).
///
/// A session must not open with an identity hashed from the map files on disk
/// while the running world is something else (or nothing): the CLI level name
/// (`--level`, the `factory` default) is only a request, not a loaded world.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WorldMap {
    /// A level finished loading: `level` is the level that is really in the
    /// world (not merely the requested name).
    Ready {
        /// Loaded level name.
        level: String,
    },
    /// `--test-scene`: the explicit diagnostic viewer, no level assets.
    TestScene,
    /// Nothing is loaded (or the level load failed) — no session may start.
    NotLoaded {
        /// Why there is no world (the load error, or `"level not loaded"`).
        reason: String,
    },
}

impl WorldMap {
    /// A level that finished loading.
    pub fn ready(level: &str) -> Self {
        WorldMap::Ready {
            level: level.to_owned(),
        }
    }

    /// The diagnostic `--test-scene` viewer.
    pub fn test_scene() -> Self {
        WorldMap::TestScene
    }

    /// No playable world (`reason` is the load failure or `"level not loaded"`).
    pub fn not_loaded(reason: &str) -> Self {
        WorldMap::NotLoaded {
            reason: reason.to_owned(),
        }
    }

    /// Whether a network session may be published from this state at all.
    pub fn is_playable(&self) -> bool {
        !matches!(self, WorldMap::NotLoaded { .. })
    }
}

/// Data profile of the world a session is bound to (plan 64 W1): the level
/// data that defines the playable world — `level.ai`, `level.spawn`,
/// `level.game` and the `all.spawn` subgraph — hashed from the same snapshot
/// read as the identity. It is the world-side counterpart of the 58/R3
/// snapshot `Profile` binding (same file set, same FNV-1a 64 with the total
/// size and prefix length folded in), so a session, a save and a snapshot
/// Domain separator of the v2 `configs_hash` (game definitions manifest +
/// normalized `level.ltx`, protocol v6).
const CONFIGS_HASH_DOMAIN: &[u8] = b"gwe configs identity v2";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WorldDataProfile {
    /// Version of the binding (`LEVEL_PROFILE_VERSION`).
    pub profile_version: u32,
    /// `level.ai` size in bytes (`0` when absent).
    pub ai_bytes: u64,
    /// `level.ai` hash.
    pub ai_hash: u64,
    /// `level.spawn` size in bytes.
    pub spawn_bytes: u64,
    /// `level.spawn` hash.
    pub spawn_hash: u64,
    /// `level.game` size in bytes.
    pub game_bytes: u64,
    /// `level.game` hash.
    pub game_hash: u64,
    /// `all.spawn` size in bytes.
    pub all_spawn_bytes: u64,
    /// `all.spawn` subgraph (prefix) hash.
    pub all_spawn_hash: u64,
    /// Version of the game definitions manifest the world was validated
    /// against (plan 95 N3).
    pub manifest_version: u32,
    /// Hash of the game definitions manifest (`GameManifest::hash`).
    pub manifest_hash: u64,
}

impl WorldDataProfile {
    /// Empty profile of the `--test-scene` viewer (no level data).
    pub const fn empty() -> Self {
        Self {
            profile_version: LEVEL_PROFILE_VERSION,
            ai_bytes: 0,
            ai_hash: 0,
            spawn_bytes: 0,
            spawn_hash: 0,
            game_bytes: 0,
            game_hash: 0,
            all_spawn_bytes: 0,
            all_spawn_hash: 0,
            manifest_version: gwe_configs::manifest::MANIFEST_VERSION,
            manifest_hash: 0,
        }
    }

    /// Rejects a profile produced by another profile or manifest version
    /// instead of silently comparing hashes of incompatible layouts.
    pub fn validate_version(&self) -> Result<(), String> {
        if self.profile_version != LEVEL_PROFILE_VERSION {
            return Err(format!(
                "unsupported world data profile version {} (this build writes {LEVEL_PROFILE_VERSION})",
                self.profile_version
            ));
        }
        if self.manifest_version != gwe_configs::manifest::MANIFEST_VERSION {
            return Err(format!(
                "unsupported game definitions manifest version {} (this build writes {})",
                self.manifest_version,
                gwe_configs::manifest::MANIFEST_VERSION
            ));
        }
        Ok(())
    }

    /// Combined hash of every profile field.
    pub fn combined_hash(&self) -> u64 {
        let mut hasher = Fnv1a64::new();
        hasher.update(&self.profile_version.to_le_bytes());
        for value in [
            self.ai_bytes,
            self.ai_hash,
            self.spawn_bytes,
            self.spawn_hash,
            self.game_bytes,
            self.game_hash,
            self.all_spawn_bytes,
            self.all_spawn_hash,
            u64::from(self.manifest_version),
            self.manifest_hash,
        ] {
            hasher.update(&value.to_le_bytes());
        }
        hasher.finish()
    }

    /// One-line summary for logs.
    pub fn summary_line(&self) -> String {
        format!(
            "profile v{} ai {:#018x} ({} B) spawn {:#018x} ({} B) game {:#018x} ({} B) all.spawn {:#018x} ({} B) manifest v{} {:#018x}",
            self.profile_version,
            self.ai_hash,
            self.ai_bytes,
            self.spawn_hash,
            self.spawn_bytes,
            self.game_hash,
            self.game_bytes,
            self.all_spawn_hash,
            self.all_spawn_bytes,
            self.manifest_version,
            self.manifest_hash
        )
    }
}

/// Hashes one profile file with the 58/R3 `Profile` binding scheme: FNV-1a 64
/// over the total size, the hashed prefix length and the first `prefix_bytes`
/// bytes; `(0, 0)` when the file is absent or unreadable.
fn hash_profile_file(path: &Path, prefix_bytes: u64) -> (u64, u64) {
    use std::io::Read;
    let Ok(meta) = std::fs::metadata(path) else {
        return (0, 0);
    };
    if !meta.is_file() {
        return (0, 0);
    }
    let total = meta.len();
    let Ok(file) = std::fs::File::open(path) else {
        return (0, 0);
    };
    let mut hasher = Fnv1a64::new();
    hasher.update(&total.to_le_bytes());
    hasher.update(&prefix_bytes.to_le_bytes());
    let mut reader = std::io::BufReader::new(file).take(prefix_bytes);
    let mut buffer = [0u8; 64 * 1024];
    loop {
        match reader.read(&mut buffer) {
            Ok(0) => break,
            Ok(read) => hasher.update(&buffer[..read]),
            Err(_) => return (0, 0),
        }
    }
    (total, hasher.finish())
}

impl GameDataRoot {
    /// Computes the world data profile of `level` under this root.
    ///
    /// Loads the game definitions manifest for its `manifest_version` /
    /// `manifest_hash`; callers that also need the identity of the same
    /// snapshot share it through [`GameDataRoot::manifest`] +
    /// [`GameDataRoot::world_data_profile_with_manifest`].
    pub fn world_data_profile(&self, level: &str) -> Result<WorldDataProfile, String> {
        let manifest = self.manifest()?;
        self.world_data_profile_with_manifest(level, &manifest)
    }

    /// Computes the world data profile of `level` against an already computed
    /// game definitions manifest (plan 95 N3).
    pub fn world_data_profile_with_manifest(
        &self,
        level: &str,
        manifest: &GameManifest,
    ) -> Result<WorldDataProfile, String> {
        validate_level_name(level)?;
        let level_dir = self.level_dir(level);
        let (ai_bytes, ai_hash) = hash_profile_file(&level_dir.join("level.ai"), u64::MAX);
        let (spawn_bytes, spawn_hash) = hash_profile_file(&level_dir.join("level.spawn"), u64::MAX);
        let (game_bytes, game_hash) = hash_profile_file(&level_dir.join("level.game"), u64::MAX);
        let (all_spawn_bytes, all_spawn_hash) = hash_profile_file(
            &self.spawns_dir().join("all.spawn"),
            WORLD_PROFILE_ALL_SPAWN_PREFIX_BYTES,
        );
        let profile = WorldDataProfile {
            profile_version: LEVEL_PROFILE_VERSION,
            ai_bytes,
            ai_hash,
            spawn_bytes,
            spawn_hash,
            game_bytes,
            game_hash,
            all_spawn_bytes,
            all_spawn_hash,
            manifest_version: manifest.manifest_version,
            manifest_hash: manifest.hash,
        };
        profile.validate_version()?;
        Ok(profile)
    }
}

/// Computes the world data profile of `level` under `root` (the installation
/// directory or its `gamedata/` directory; both resolve to the same files).
pub fn world_data_profile(root: &str, level: &str) -> Result<WorldDataProfile, String> {
    GameDataRoot::resolve(root).world_data_profile(level)
}

/// The validated map of a network session (plan 64 W1): the handshake
/// identity and the world data profile of the same world. Only
/// [`session_map`] / [`validate_map_identity`] build it, so a `SessionMap`
/// passed to [`NetSession::host_map`] / [`NetSession::client_map`] is known
/// to describe the loaded world and never an unloaded or different map.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionMap {
    identity: LevelIdentity,
    profile: WorldDataProfile,
    test_scene: bool,
    props: bool,
}

impl SessionMap {
    /// Require interactive prop replication in this world's network handshake.
    pub fn with_props(mut self) -> Self {
        self.props = true;
        self
    }

    /// Include world data in the existing handshake field, keeping save
    /// fingerprints independent from the negotiated network profile.
    pub fn network_identity(&self) -> LevelIdentity {
        let mut identity = self.identity.clone();
        if !self.test_scene {
            let mut hash = Fnv1a64::new();
            hash.update(b"gwe-network-world-v1");
            hash.update(&identity.configs_hash.to_le_bytes());
            hash.update(&self.profile.combined_hash().to_le_bytes());
            identity.configs_hash = hash.finish();
        }
        if self.props {
            let mut hash = Fnv1a64::new();
            hash.update(b"gwe-network-props-v2");
            hash.update(&identity.configs_hash.to_le_bytes());
            identity.configs_hash = hash.finish();
        }
        identity
    }

    /// Handshake identity (level name + the effective game definitions
    /// manifest + `level.ltx` + `level.geom` / `level.cform`).
    pub fn identity(&self) -> &LevelIdentity {
        &self.identity
    }

    /// World data profile of the same world.
    pub fn profile(&self) -> &WorldDataProfile {
        &self.profile
    }

    /// `true` for the diagnostic `--test-scene` viewer.
    pub fn test_scene(&self) -> bool {
        self.test_scene
    }

    /// One-line summary for logs.
    pub fn summary_line(&self) -> String {
        format!(
            "{} | {}{}",
            self.identity.summary_line(),
            self.profile.summary_line(),
            if self.test_scene { " | test-scene" } else { "" }
        )
    }
}

/// Error of a world that is not loaded: a network session must not publish an
/// identity hashed from map files while no playable world is running.
fn world_not_loaded(reason: &str) -> String {
    format!("network session refused: the game world is not loaded ({reason})")
}

/// Resolves the map a network session is about to publish (plan 64 W1):
///
/// * [`WorldMap::NotLoaded`] — an error: no session without a loaded world;
/// * [`WorldMap::TestScene`] — the constant test-scene identity and an empty
///   profile;
/// * [`WorldMap::Ready`] — the game definitions manifest loaded once, and the
///   identity plus the world data profile of the same snapshot derived from it.
pub fn session_map(root: &str, world: &WorldMap) -> Result<SessionMap, String> {
    match world {
        WorldMap::NotLoaded { reason } => Err(world_not_loaded(reason)),
        WorldMap::TestScene => Ok(SessionMap {
            identity: LevelIdentity::test_scene(),
            profile: WorldDataProfile::empty(),
            test_scene: true,
            props: false,
        }),
        WorldMap::Ready { level } => {
            let data = GameDataRoot::resolve(root);
            // One manifest computation shared by the identity and the profile.
            let manifest = data.manifest()?;
            let identity = data.level_identity_with_manifest(level, &manifest)?;
            let profile = data.world_data_profile_with_manifest(level, &manifest)?;
            Ok(SessionMap {
                identity,
                profile,
                test_scene: false,
                props: false,
            })
        }
    }
}

/// Checks that an already hashed `identity` describes the loaded world
/// `world` under `root` (plan 64 W1) and returns the validated [`SessionMap`]:
///
/// * an unloaded world is refused;
/// * the `--test-scene` identity is valid only for the `--test-scene` viewer,
///   and a loaded level must never publish the test-scene identity;
/// * the identity's level name must equal the loaded level;
/// * every hash is recomputed from the resolved [`GameDataRoot`] and compared, so a map
///   (or the game definitions manifest) that changed between the identity hash and the
///   session start is a reported mismatch naming the changed input.
pub fn validate_map_identity(
    root: &str,
    world: &WorldMap,
    identity: &LevelIdentity,
) -> Result<SessionMap, String> {
    match world {
        WorldMap::NotLoaded { reason } => Err(world_not_loaded(reason)),
        WorldMap::TestScene => {
            let expected = LevelIdentity::test_scene();
            if *identity != expected {
                return Err(format!(
                    "map identity mismatch: the '--test-scene' viewer can only publish the test-scene identity, got {}",
                    identity.summary_line()
                ));
            }
            Ok(SessionMap {
                identity: expected,
                profile: WorldDataProfile::empty(),
                test_scene: true,
                props: false,
            })
        }
        WorldMap::Ready { level } => {
            if identity.name == TEST_SCENE_LEVEL {
                return Err(format!(
                    "map identity mismatch: the test-scene identity cannot be published for the loaded level '{level}'"
                ));
            }
            if identity.name != *level {
                return Err(format!(
                    "map identity mismatch: the session identity is for level '{}' but the loaded world is '{level}'",
                    identity.name
                ));
            }
            let data = GameDataRoot::resolve(root);
            let manifest = data.manifest()?;
            let fresh = data.level_identity_with_manifest(level, &manifest)?;
            let mut changed: Vec<&str> = Vec::new();
            if fresh.configs_hash != identity.configs_hash {
                changed.push("level.ltx + configs/system.ltx (game definitions manifest)");
            }
            if fresh.geom_hash != identity.geom_hash {
                changed.push("level.geom");
            }
            if fresh.cform_hash != identity.cform_hash {
                changed.push("level.cform");
            }
            if !changed.is_empty() {
                return Err(format!(
                    "map identity mismatch for level '{level}': {} changed since the identity was hashed (identity {}, current {})",
                    changed.join(", "),
                    identity.summary_line(),
                    fresh.summary_line()
                ));
            }
            let profile = data.world_data_profile_with_manifest(level, &manifest)?;
            Ok(SessionMap {
                identity: identity.clone(),
                profile,
                test_scene: false,
                props: false,
            })
        }
    }
}
// ---------------------------------------------------------------------------------------------
// Name validation
// ---------------------------------------------------------------------------------------------

/// Validates a CLI player/host name: trimmed, non-empty, printable (no control characters),
/// at most [`MAX_NAME_CHARS`] characters. Returns the trimmed name.
pub fn validate_name(raw: &str) -> Result<String, String> {
    if raw.chars().any(|c| c.is_control()) {
        return Err("control characters are not allowed".to_owned());
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("name is empty".to_owned());
    }
    let chars = trimmed.chars().count();
    if chars > MAX_NAME_CHARS {
        return Err(format!(
            "name is too long ({chars} chars, max {MAX_NAME_CHARS})"
        ));
    }
    Ok(trimmed.to_owned())
}

/// Sanitises a name received from the wire for display/logs: drops control characters, keeps at
/// most [`MAX_NAME_CHARS`] characters, falls back to [`DEFAULT_NAME`] when empty.
pub fn display_name(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .filter(|c| !c.is_control())
        .take(MAX_NAME_CHARS)
        .collect();
    let cleaned = cleaned.trim();
    if cleaned.is_empty() {
        DEFAULT_NAME.to_owned()
    } else {
        cleaned.to_owned()
    }
}

// ---------------------------------------------------------------------------------------------
// Session
// ---------------------------------------------------------------------------------------------

/// Session role (`--host` or `--connect`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NetRole {
    /// Listen server: binds the UDP port and accepts clients.
    Host,
    /// Client: connects to a host `ip:port`.
    Client,
}

/// Configuration of one [`NetSession`].
#[derive(Clone, Debug)]
pub struct NetConfig {
    /// Host or client.
    pub role: NetRole,
    /// `ip:port` the client connects to (`--connect`); unused for a host.
    pub connect: Option<String>,
    /// UDP port the host binds (`--port` / `net_port`); `0` binds an ephemeral port (tests).
    pub port: u16,
    /// Maximum number of clients of a host (`--max-clients` / `net_max_clients`, `1..=64`).
    pub max_clients: usize,
    /// Player / host display name (`--name`).
    pub name: String,
    /// Level identity validated by the handshake.
    pub identity: LevelIdentity,
}

/// Client-side phase of the application handshake.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ClientPhase {
    /// Waiting for the UDP transport handshake (`NetEvent::Connected`).
    TransportConnecting,
    /// Transport connected, `ClientHello` sent, waiting for `ServerWelcome`/`ServerReject`.
    Greeting {
        since: Instant,
        last_hello: Instant,
        local_peer: PeerId,
    },
    /// Handshake accepted: `ServerWelcome` received.
    Connected,
    /// The host rejected the handshake (`ServerReject`).
    Rejected,
    /// Fatal error (timeout, lost host, wrong welcome); the frame loop must stop.
    Failed,
}

/// A joined client of a host.
#[derive(Clone, Debug)]
struct JoinedClient {
    // A transport slot can be reused between two complete roster updates.
    incarnation: u32,
    living_world: living_world::Cursor,
    peer: PeerId,
    name: String,
}



/// Wave 22C session state: intent authority, pending gameplay events, client event counters,
/// the Lua network bridge and the `--net-script` runner. Kept in one `Default` struct so the
/// [`NetSession`] constructors only add one field.
struct Wave22c {
    /// Host: validated intent authority (peers, ammo/reload, items).
    authority: intents::ServerAuthority,
    /// Host: intents received from clients waiting for `service_world`.
    pending_intents: Vec<(PeerId, Intent)>,
    /// Host: authoritative gameplay events waiting to be broadcast.
    pending_game_events: EventQueue,
    /// Client: applied network event / reject counters.
    client_event_stats: intents::ClientEventStats,
    /// Active Lua bridge (`gwe.net.*`), installed by the application.
    net_shared: Option<SharedNet>,
    /// Latest RTT sample per peer (milliseconds) for `gwe.net.peers()`.
    rtt_last_ms: HashMap<PeerId, f32>,
    /// Client: scripted intent steps (`--net-script`).
    script: Vec<intents::ScriptStep>,
    /// Client: next script step index.
    script_index: usize,
    /// Client: earliest instant of the next script step.
    script_ready_at: Option<Instant>,
    /// Client: newest sent intent across scripted and direct actions, including live retries.
    sent_intent_seq: Option<u32>,
    /// Rate-limited rejection logging: `(peer, code)` → last logged instant.
    reject_log: HashMap<(u16, u8), Instant>,
    /// Host: `GameEvents` packets sent.
    game_event_packets_sent: u64,
    /// Host: gameplay events sent (batched).
    game_events_sent: u64,
}

impl Default for Wave22c {
    fn default() -> Self {
        Self {
            authority: intents::ServerAuthority::new(),
            pending_intents: Vec::new(),
            pending_game_events: EventQueue::new(gwe_net::MAX_EVENT_QUEUE),
            client_event_stats: intents::ClientEventStats::default(),
            net_shared: None,
            rtt_last_ms: HashMap::new(),
            script: Vec::new(),
            script_index: 0,
            script_ready_at: None,
            sent_intent_seq: None,
            reject_log: HashMap::new(),
            game_event_packets_sent: 0,
            game_events_sent: 0,
        }
    }
}
/// A transport-connected peer that has not sent a valid `ClientHello` yet.
#[derive(Clone, Copy, Debug)]
struct PendingClient {
    since: Instant,
}

/// Active host/client session driven by the frame loop (`poll` every frame).
pub struct NetSession {
    living_world: living_world::LivingWorld,
    order_root: String,
    order_template: gwe_lua_api::SharedDialogs,
    escort_changes: Vec<(PeerId, Option<PeerId>)>,
    order_requests: std::collections::VecDeque<(PeerId, u32, u8, Option<u32>)>,
    order_pickups: std::collections::VecDeque<u32>,
    order_books: HashMap<PeerId, gwe_lua_api::SharedDialogs>,
    order_revisions: HashMap<PeerId, u32>,
    order_inventories: HashMap<PeerId, gwe_lua_api::SharedInventory>,
    order_inbox: Option<Vec<u8>>,
    order_parts: HashMap<PeerId, order_wire::Transfer>,
    order_partial: Vec<u8>,
    order_total: usize,
    order_revision: u32,
    travel: travel::Travel,
    props: props::PropStream,
    shot_audio: shot_audio::ShotAudio,
    ragdolls: ragdolls::RagdollStream,
    role: NetRole,
    name: String,
    identity: LevelIdentity,
    transport: UdpTransport,
    connect_addr: String,
    closed: bool,
    fatal: Option<String>,
    // ---- host ------------------------------------------------------------
    max_clients: usize,
    clients: Vec<JoinedClient>,
    pending: HashMap<PeerId, PendingClient>,
    rejected: HashMap<PeerId, (ServerReject, Instant)>,
    server_tick: u64,
    // ---- session summary counters (wave 23A dedicated server) ---------------
    /// Accepted client joins since start.
    join_count: u64,
    /// Client leaves / disconnects since start.
    leave_count: u64,
    /// Rejected handshakes since start.
    reject_count: u64,
    // ---- client ----------------------------------------------------------
    assigned_peer: Option<PeerId>,
    phase: Option<ClientPhase>,
    host_name: Option<String>,
    // ---- common ----------------------------------------------------------
    tick_counter: u64,
    pings: HashMap<(PeerId, u64), Instant>,
    rtt_ms: HashMap<PeerId, f32>,
    last_ping: Instant,
    last_status: Instant,
    last_stats: TransportStats,
    last_stats_at: Instant,
    // ---- replication (wave 22A) -------------------------------------------
    /// Host-side snapshot producer (unused on a client).
    host_rep: replication::HostReplication,
    /// Client-side replicated world view (unused on a host).
    client_rep: replication::ClientReplication,
    // ---- players (wave 22B) ------------------------------------------------
    /// Host: authoritative per-peer player simulation (`None` until `configure_players`).
    server_players: Option<players::ServerPlayers>,
    /// Client: local prediction/reconciliation (`None` until `configure_players`).
    predictor: Option<players::ClientPredictor>,
    /// Client: remote player interpolation buffer.
    remote_players: players::RemotePlayers,
    /// Session start (monotonic ms for remote interpolation timestamps).
    started: Instant,
    /// Host: accumulator of real time towards 60 Hz player ticks.
    player_accum: f64,
    /// Last poll instant used for the player tick accumulator.
    last_player_poll: Instant,
    /// Host: player ticks since the last `PlayerStates` broadcast.
    player_ticks_since_broadcast: u32,
    // Gameplay deadlines follow the world, unlike transport and grace timers.
    world_ms: Option<u64>,
    /// Host: `PlayerStates` broadcasts sent.
    player_broadcasts: u64,
    /// Host: player ticks simulated.
    player_ticks: u64,
    /// Client: `PlayerStates` packets received.
    player_state_packets: u64,
    /// Wave 22C session state (intent authority, events, Lua bridge, script).
    wave22c: Wave22c,
    /// Wave 23C: reconnect/resume state (host grace table + client token half).
    reconnect: reconnect::ReconnectState,
    /// Plan 53 N1: id in the active-session registry (`0` = not registered/closed).
    activity: u64,
    /// Plan 64 W1: the validated map this session was published with (set by
    /// [`NetSession::start_with_map`] / [`NetSession::host_map`] /
    /// [`NetSession::client_map`]; `None` for the identity-only constructors).
    map: Option<SessionMap>,
}

#[allow(dead_code)] // session accessors are used by the console, tests and the next network waves
impl NetSession {
    /// Starts a session from a [`NetConfig`]: binds the host socket or starts the client
    /// transport handshake. Logs the `net: listening ...` / `net: connecting ...` line.
    pub fn start(cfg: NetConfig) -> Result<Self, String> {
        Self::start_with_replication(cfg, replication::ReplicationConfig::default())
    }

    /// Like [`NetSession::start`] with an explicit replication configuration (wave 22A).
    pub fn start_with_replication(
        cfg: NetConfig,
        rep_config: replication::ReplicationConfig,
    ) -> Result<Self, String> {
        Self::start_with_transport(cfg, rep_config, TransportConfig::new())
    }

    /// Wave 22C: starts a session with an explicit transport configuration (fault injection in
    /// tests: loss / duplicate / reorder vector).
    pub fn start_with_transport(
        cfg: NetConfig,
        rep_config: replication::ReplicationConfig,
        base_transport: TransportConfig,
    ) -> Result<Self, String> {
        Self::start_inner(cfg, rep_config, base_transport, false)
    }

    /// The callback owns a private host with no socket, activity marker or
    /// listening notice. A rejected restore never accepts an incoming packet.
    pub fn start_restored_host(
        cfg: NetConfig,
        rep_config: replication::ReplicationConfig,
        restore: impl FnOnce(&mut Self) -> Result<(), String>,
    ) -> Result<Self, String> {
        if cfg.role != NetRole::Host {
            return Err("server restoration requires a host".into());
        }
        let port = cfg.port;
        let mut session = Self::start_inner(cfg, rep_config, TransportConfig::new(), true)?;
        restore(&mut session)?;
        session.listen(port)?;
        Ok(session)
    }

    fn listen(&mut self, port: u16) -> Result<(), String> {
        let bind = if std::env::var("GWE_NET_LOOPBACK_ONLY").as_deref()==Ok("1") { format!("127.0.0.1:{port}") } else { format!("0.0.0.0:{port}") };
        self.transport.start_listening(&bind).map_err(|error| format!("bind {bind}: {error}"))?;
        let now = Instant::now();
        // Authority deadlines have already been rebased against session_ms().
        // Reset only the poll clocks, never the session timeline.
        self.last_player_poll = now;
        self.last_ping = now;
        self.last_status = now;
        self.last_stats_at = now;
        self.closed = false;
        let addr = self.transport.local_addr().unwrap_or(bind);
        self.emit_info(&format!(
            "net: listening on {addr} (udp, max clients {}, name '{}', {})",
            self.max_clients, self.name, self.identity.summary_line()
        ));
        self.activity = activity_register();
        Ok(())
    }

    fn start_inner(
        cfg: NetConfig,
        rep_config: replication::ReplicationConfig,
        base_transport: TransportConfig,
        defer_connect: bool,
    ) -> Result<Self, String> {
        let name = validate_name(&cfg.name).map_err(|error| format!("bad name: {error}"))?;
        let now = Instant::now();
        match cfg.role {
            NetRole::Host => {
                let max_clients = cfg.max_clients.clamp(1, MAX_CLIENTS_LIMIT);
                let mut transport_config = base_transport.with_max_peers(max_clients);
                transport_config.half_open_timeout_ms = HALF_OPEN_TIMEOUT_MS;
                let transport = UdpTransport::prepare_server(transport_config);
                let stats = transport.stats();
                let payload_limit = transport.max_payload();
                let mut host_rep = replication::HostReplication::new(rep_config);
                host_rep.set_max_payload(payload_limit);
                let mut session = Self {
                    travel: travel::Travel::default(),
                    props: props::PropStream::default(),
                    shot_audio: shot_audio::ShotAudio::default(),
                    ragdolls: ragdolls::RagdollStream::default(),
                    living_world: Default::default(),
                    order_root: Default::default(),
                    order_template: Default::default(),
                    escort_changes: Vec::new(),
                    order_requests: Default::default(),
                    order_pickups: Default::default(),
                    order_books: Default::default(),
                    order_revisions: Default::default(),
                    order_inventories: Default::default(),
                    order_inbox: Default::default(),
                    order_parts: Default::default(),
                    order_partial: Default::default(),
                    order_total: 0,
                    order_revision: Default::default(),
                    role: NetRole::Host,
                    name: name.clone(),
                    identity: cfg.identity,
                    transport,
                    connect_addr: String::new(),
                    closed: true,
                    fatal: None,
                    max_clients,
                    clients: Vec::new(),
                    pending: HashMap::new(),
                    rejected: HashMap::new(),
                    server_tick: 0,
                    join_count: 0,
                    leave_count: 0,
                    reject_count: 0,
                    assigned_peer: Some(PeerId::SERVER),
                    phase: None,
                    host_name: Some(name.clone()),
                    tick_counter: 0,
                    pings: HashMap::new(),
                    rtt_ms: HashMap::new(),
                    last_ping: now,
                    last_status: now,
                    last_stats: stats,
                    last_stats_at: now,
                    host_rep,
                    client_rep: replication::ClientReplication::new(),
                    server_players: None,
                    predictor: None,
                    remote_players: players::RemotePlayers::new(),
                    started: now,
                    player_accum: 0.0,
                    last_player_poll: now,
                    player_ticks_since_broadcast: 0,
                    world_ms: None,
                    player_broadcasts: 0,
                    player_ticks: 0,
                    player_state_packets: 0,
                    wave22c: Wave22c::default(),
                    reconnect: reconnect::ReconnectState::default(),
                    activity: 0,
                    map: None,
                };
                if !defer_connect {
                    session.listen(cfg.port)?;
                }
                Ok(session)
            }
            NetRole::Client => {
                let addr = cfg
                    .connect
                    .as_deref()
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                    .ok_or_else(|| "missing connect address".to_owned())?
                    .to_owned();
                let connect = if defer_connect {
                    UdpTransport::prepare_client
                } else {
                    UdpTransport::connect_with
                };
                let transport = connect(&addr, base_transport)
                    .map_err(|error| format!("connect {addr}: {error}"))?;
                let stats = transport.stats();
                let payload_limit = transport.max_payload();
                let mut host_rep = replication::HostReplication::new(rep_config);
                host_rep.set_max_payload(payload_limit);
                let mut session = Self {
                    travel: travel::Travel::default(),
                    props: props::PropStream::default(),
                    shot_audio: shot_audio::ShotAudio::default(),
                    ragdolls: ragdolls::RagdollStream::default(),
                    living_world: Default::default(),
                    order_root: Default::default(),
                    order_template: Default::default(),
                    escort_changes: Vec::new(),
                    order_requests: Default::default(),
                    order_pickups: Default::default(),
                    order_books: Default::default(),
                    order_revisions: Default::default(),
                    order_inventories: Default::default(),
                    order_inbox: Default::default(),
                    order_parts: Default::default(),
                    order_partial: Default::default(),
                    order_total: 0,
                    order_revision: Default::default(),
                    role: NetRole::Client,
                    name: name.clone(),
                    identity: cfg.identity,
                    transport,
                    connect_addr: addr.clone(),
                    closed: false,
                    fatal: None,
                    max_clients: 1,
                    clients: Vec::new(),
                    pending: HashMap::new(),
                    rejected: HashMap::new(),
                    server_tick: 0,
                    join_count: 0,
                    leave_count: 0,
                    reject_count: 0,
                    assigned_peer: None,
                    phase: Some(ClientPhase::TransportConnecting),
                    host_name: None,
                    tick_counter: 0,
                    pings: HashMap::new(),
                    rtt_ms: HashMap::new(),
                    last_ping: now,
                    last_status: now,
                    last_stats: stats,
                    last_stats_at: now,
                    host_rep,
                    client_rep: replication::ClientReplication::new(),
                    server_players: None,
                    predictor: None,
                    remote_players: players::RemotePlayers::new(),
                    started: now,
                    player_accum: 0.0,
                    last_player_poll: now,
                    player_ticks_since_broadcast: 0,
                    world_ms: None,
                    player_broadcasts: 0,
                    player_ticks: 0,
                    player_state_packets: 0,
                    wave22c: Wave22c::default(),
                    reconnect: reconnect::ReconnectState::default(),
                    activity: 0,
                    map: None,
                };
                session.emit_info(&format!(
                    "net: connecting to {addr} (name '{name}', {})",
                    session.identity.summary_line()
                ));
                session.activity = activity_register();
                Ok(session)
            }
        }
    }

    /// Starts a host session on `0.0.0.0:<port>` (`0` = ephemeral port, tests).

    /// Wave 22C: host session with explicit replication + transport configuration (fault
    /// injection for delivery tests).
    pub fn host_with_transport(
        port: u16,
        max_clients: usize,
        name: &str,
        identity: LevelIdentity,
        rep_config: replication::ReplicationConfig,
        transport: TransportConfig,
    ) -> Result<Self, String> {
        Self::start_with_transport(
            NetConfig {
                role: NetRole::Host,
                connect: None,
                port,
                max_clients,
                name: name.to_owned(),
                identity,
            },
            rep_config,
            transport,
        )
    }

    /// Wave 22C: client session with explicit replication + transport configuration.
    pub fn client_with_transport(
        addr: &str,
        name: &str,
        identity: LevelIdentity,
        rep_config: replication::ReplicationConfig,
        transport: TransportConfig,
    ) -> Result<Self, String> {
        Self::start_with_transport(
            NetConfig {
                role: NetRole::Client,
                connect: Some(addr.to_owned()),
                port: DEFAULT_PORT,
                max_clients: DEFAULT_MAX_CLIENTS,
                name: name.to_owned(),
                identity,
            },
            rep_config,
            transport,
        )
    }
    pub fn host(
        port: u16,
        max_clients: usize,
        name: &str,
        identity: LevelIdentity,
    ) -> Result<Self, String> {
        Self::start(NetConfig {
            role: NetRole::Host,
            connect: None,
            port,
            max_clients,
            name: name.to_owned(),
            identity,
        })
    }

    /// Starts a client session to `addr` (`"ip:port"`).
    pub fn client(addr: &str, name: &str, identity: LevelIdentity) -> Result<Self, String> {
        Self::start(NetConfig {
            role: NetRole::Client,
            connect: Some(addr.to_owned()),
            port: DEFAULT_PORT,
            max_clients: DEFAULT_MAX_CLIENTS,
            name: name.to_owned(),
            identity,
        })
    }

    /// App startup can include GPU uploads and a slow --exec sequence.
    /// A cancelled startup must not occupy a server slot.
    pub fn prepare_resumable_client(addr: &str, name: &str, identity: LevelIdentity) -> Result<Self, String> {
        let mut session = Self::start_inner(
            NetConfig {
                role: NetRole::Client,
                connect: Some(addr.to_owned()),
                port: DEFAULT_PORT,
                max_clients: DEFAULT_MAX_CLIENTS,
                name: name.to_owned(),
                identity,
            },
            replication::ReplicationConfig::default(),
            TransportConfig::new(),
            true,
        )?;
        session.enable_session_resume();
        Ok(session)
    }

    /// Stage the client with the identity resolved for the loaded world.
    pub fn prepare_resumable_map(addr: &str, name: &str, map: SessionMap) -> Result<Self, String> {
        let mut session = Self::prepare_resumable_client(addr, name, map.identity.clone())?;
        session.attach_map(map);
        session.enable_auto_return();
        Ok(session)
    }

    /// Starts a host session with a custom [`replication::ReplicationConfig`] (tests, tuning).
    pub fn host_with_replication(
        port: u16,
        max_clients: usize,
        name: &str,
        identity: LevelIdentity,
        rep_config: replication::ReplicationConfig,
    ) -> Result<Self, String> {
        Self::start_with_replication(
            NetConfig {
                role: NetRole::Host,
                connect: None,
                port,
                max_clients,
                name: name.to_owned(),
                identity,
            },
            rep_config,
        )
    }

    /// Starts a client session with a custom [`replication::ReplicationConfig`].
    pub fn client_with_replication(
        addr: &str,
        name: &str,
        identity: LevelIdentity,
        rep_config: replication::ReplicationConfig,
    ) -> Result<Self, String> {
        Self::start_with_replication(
            NetConfig {
                role: NetRole::Client,
                connect: Some(addr.to_owned()),
                port: DEFAULT_PORT,
                max_clients: DEFAULT_MAX_CLIENTS,
                name: name.to_owned(),
                identity,
            },
            rep_config,
        )
    }

    // ---- map-gated constructors (plan 64 W1) --------------------------------------

    /// Starts a session from a [`NetConfig`] and the validated [`SessionMap`]
    /// of the loaded world (plan 64 W1).
    ///
    /// A session is only published with a map that was resolved through
    /// [`session_map`] / [`validate_map_identity`]: an unloaded world, a map
    /// that changed since the identity hash or a mismatching identity is an
    /// error before the socket is bound / connected. `cfg.identity` must be
    /// the map's identity.
    pub fn start_with_map(cfg: NetConfig, map: SessionMap) -> Result<Self, String> {
        if cfg.identity != map.identity {
            return Err(format!(
                "map identity mismatch: the session configuration carries {} but the validated map is {}",
                cfg.identity.summary_line(),
                map.identity.summary_line()
            ));
        }
        let mut session = Self::start_with_replication(cfg, replication::ReplicationConfig::default())?;
        session.attach_map(map);
        Ok(session)
    }

    /// Starts a host session for the validated map of the loaded world (plan
    /// 64 W1); the session logs and exposes the map it was published with.
    pub fn host_map(
        port: u16,
        max_clients: usize,
        name: &str,
        map: SessionMap,
    ) -> Result<Self, String> {
        Self::start_with_map(
            NetConfig {
                role: NetRole::Host,
                connect: None,
                port,
                max_clients,
                name: name.to_owned(),
                identity: map.identity.clone(),
            },
            map,
        )
    }

    /// Starts a client session for the validated map of the loaded world
    /// (plan 64 W1).
    pub fn client_map(addr: &str, name: &str, map: SessionMap) -> Result<Self, String> {
        Self::start_with_map(
            NetConfig {
                role: NetRole::Client,
                connect: Some(addr.to_owned()),
                port: DEFAULT_PORT,
                max_clients: DEFAULT_MAX_CLIENTS,
                name: name.to_owned(),
                identity: map.identity.clone(),
            },
            map,
        )
    }

    /// Binds the validated map to the session and logs it.
    fn attach_map(&mut self, map: SessionMap) {
        self.emit_info(&format!("net: world map ready: {}", map.summary_line()));
        self.map = Some(map);
    }

    /// The validated map this session was published with (plan 64 W1);
    /// `None` for the identity-only constructors.
    pub fn map(&self) -> Option<&SessionMap> {
        self.map.as_ref()
    }
    // ---- accessors ------------------------------------------------------------------

    /// Host or client.
    pub fn role(&self) -> NetRole {
        self.role
    }

    /// Effective player / host name.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Level identity validated by the handshake.
    pub fn identity(&self) -> &LevelIdentity {
        &self.identity
    }

    /// `ip:port` of the client target (`--connect`); empty for a host.
    pub fn connect_addr(&self) -> &str {
        &self.connect_addr
    }

    /// Local socket address of the transport (`0.0.0.0:27015` for a host).
    pub fn local_addr(&self) -> Option<String> {
        self.transport.local_addr()
    }

    /// Host: names of the joined clients in join order.
    pub fn joined_names(&self) -> Vec<String> {
        self.clients.iter().map(|c| c.name.clone()).collect()
    }

    /// Host: peer ids of the joined clients in join order (diagnostics/benchmarks).
    pub fn joined_peers(&self) -> Vec<PeerId> {
        self.clients.iter().map(|client| client.peer).collect()
    }

    /// Host: number of joined clients.
    pub fn joined_count(&self) -> usize {
        self.clients.len()
    }

    /// Host: configured client slots.
    pub fn max_clients(&self) -> usize {
        self.max_clients
    }

    /// Client: assigned peer id (from the transport `ConnectAck`).
    pub fn assigned_peer(&self) -> Option<PeerId> {
        self.assigned_peer
    }

    /// Client: host display name after `ServerWelcome`.
    pub fn host_name(&self) -> Option<&str> {
        self.host_name.as_deref()
    }

    /// Client: `true` when the handshake completed; host: `true` while listening.
    pub fn is_connected(&self) -> bool {
        if self.closed {
            return false;
        }
        match self.role {
            NetRole::Host => true,
            NetRole::Client => matches!(self.phase, Some(ClientPhase::Connected)),
        }
    }

    /// The session has been shut down.
    pub fn is_closed(&self) -> bool {
        self.closed
    }

    /// Returns (and clears) the fatal error that must stop the frame loop.
    pub fn take_fatal(&mut self) -> Option<String> {
        self.fatal.take()
    }

    /// The pending fatal error, if any (does not clear it).
    pub fn fatal(&self) -> Option<&str> {
        self.fatal.as_deref()
    }

    // ---- logging --------------------------------------------------------------------

    fn emit_info(&self, line: &str) {
        println!("{line}");
        log::info!("{line}");
    }

    /// Records a fatal session error (logged once); the frame loop turns it into a non-zero
    /// exit through [`NetSession::take_fatal`].
    fn fail(&mut self, message: String) {
        if self.fatal.is_some() {
            return;
        }
        let line = if message.starts_with("net:") {
            message
        } else {
            format!("net: {message}")
        };
        log::error!("{line}");
        self.fatal = Some(line);
    }

    // ---- status ---------------------------------------------------------------------

    fn phase_label(&self) -> &'static str {
        match self.role {
            NetRole::Host => "listening",
            NetRole::Client => match self.phase {
                Some(ClientPhase::TransportConnecting) => "connecting",
                Some(ClientPhase::Greeting { .. }) => "handshaking",
                Some(ClientPhase::Connected) => "connected",
                Some(ClientPhase::Rejected) => "rejected",
                Some(ClientPhase::Failed) => "failed",
                None => "closed",
            },
        }
    }

    fn rtt_sample_ms(&self) -> f32 {
        let samples: Vec<f32> = match self.role {
            NetRole::Host => self
                .clients
                .iter()
                .filter_map(|client| self.rtt_ms.get(&client.peer).copied())
                .filter(|value| *value > 0.0)
                .collect(),
            NetRole::Client => self
                .rtt_ms
                .get(&PeerId::SERVER)
                .copied()
                .filter(|value| *value > 0.0)
                .into_iter()
                .collect(),
        };
        if samples.is_empty() {
            self.transport.stats().rtt_ms_estimate
        } else {
            samples.iter().sum::<f32>() / samples.len() as f32
        }
    }

    fn format_status(&self, stats: &TransportStats, tx_pps: f64, rx_pps: f64) -> String {
        let (role, peers, max_clients) = match self.role {
            NetRole::Host => ("host", self.clients.len(), self.max_clients),
            NetRole::Client => {
                let connected = usize::from(matches!(self.phase, Some(ClientPhase::Connected)));
                ("client", connected, 1usize)
            }
        };
        let objects = match self.role {
            NetRole::Host => self.host_rep.current_objects(),
            NetRole::Client => self.client_rep.len(),
        };
        format!(
            "net: status {role} ({phase}) | peers {peers}/{max_clients} | rtt {rtt:.2} ms | pps tx {tx_pps:.1} rx {rx_pps:.1} | drops {drops} | bytes tx {tx_bytes} rx {rx_bytes} | level '{level}' | objs {objects} | {players}",
            phase = self.phase_label(),
            rtt = self.rtt_sample_ms(),
            drops = stats.dropped,
            tx_bytes = stats.bytes_sent,
            rx_bytes = stats.bytes_recv,
            level = self.identity.name,
            players = self.players_status(),
        )
    }

    /// One-line summary of the wave 22B player state (part of [`NetSession::status_line`]).
    pub fn players_status(&self) -> String {
        match self.role {
            NetRole::Host => {
                let simulated = self
                    .server_players
                    .as_ref()
                    .map_or(0, |server| server.peer_count());
                let host_player = self
                    .server_players
                    .as_ref()
                    .map_or(false, |server| server.state_of(PeerId::SERVER).is_some());
                format!(
                    "players {} simulated{} | player ticks {} | state tx {}",
                    simulated,
                    if host_player { " + host" } else { "" },
                    self.player_ticks,
                    self.player_broadcasts
                )
            }
            NetRole::Client => match self.predictor.as_ref() {
                Some(predictor) => {
                    let stats = predictor.stats();
                    format!(
                        "players {} remote | local seq {} pending {} | err {:.2} m | corr {} ign {} snap {}",
                        self.remote_players.len(),
                        predictor.next_seq().saturating_sub(1),
                        predictor.pending_len(),
                        stats.last_error_m,
                        stats.smoothed,
                        stats.ignored,
                        stats.snapped
                    )
                }
                None => format!("players {} remote", self.remote_players.len()),
            },
        }
    }

    /// Wave 22B: enables the player layer of this session (host: loads the level physics world
    /// and creates the per-peer simulation; client: creates the local predictor). Safe to call
    /// once after the level assets were loaded; without it only world replication runs.
    pub fn configure_players(
        &mut self,
        root: &str,
        level: &str,
        config: crate::player::PlayerConfig,
        focus: gwe_render::ViewFocus,
        water: WaterField,
    ) -> Result<(), String> {
        match self.role {
            NetRole::Host => {
                let server = players::ServerPlayers::load(root, level, config, focus, water)?;
                self.prepare_order_books(root, level);
                self.server_players = Some(server);
                Ok(())
            }
            NetRole::Client => {
                self.predictor = Some(players::ClientPredictor::new());
                Ok(())
            }
        }
    }

    /// Host: `true` when the authoritative player simulation is configured.
    pub fn has_server_players(&self) -> bool {
        self.server_players.is_some()
    }

    /// Host: installs a prepared authoritative player simulation (tests inject a synthetic
    /// physics world; the app loads the level world in [`NetSession::configure_players`]).
    pub fn install_server_players(&mut self, server: players::ServerPlayers) -> Result<(), String> {
        if self.role != NetRole::Host {
            return Err("server players can only be installed on a host session".to_owned());
        }
        self.server_players = Some(server);
        Ok(())
    }

    /// Client: enables local prediction with an empty predictor (tests; the app calls
    /// [`NetSession::configure_players`]).
    pub fn enable_client_predictor(&mut self) {
        if self.role == NetRole::Client {
            self.predictor = Some(players::ClientPredictor::new());
        }
    }

    /// Host: authoritative player simulation access (tests / diagnostics).
    pub fn server_players(&self) -> Option<&players::ServerPlayers> {
        self.server_players.as_ref()
    }

    /// Host: mutable authoritative player simulation access (tests).
    pub fn server_players_mut(&mut self) -> Option<&mut players::ServerPlayers> {
        self.server_players.as_mut()
    }

    /// Client: predictor access (tests / diagnostics).
    pub fn predictor(&self) -> Option<&players::ClientPredictor> {
        self.predictor.as_ref()
    }

    /// Client: remote players buffer.
    pub fn remote_players(&self) -> &players::RemotePlayers {
        &self.remote_players
    }

    /// Host: server player simulation counters.
    pub fn server_player_stats(&self) -> Option<players::ServerPlayerStats> {
        self.server_players.as_ref().map(|server| server.stats())
    }

    /// Client: predictor counters.
    pub fn predictor_stats(&self) -> Option<players::PredictorStats> {
        self.predictor.as_ref().map(|predictor| predictor.stats())
    }

    /// Client: `PlayerStates` packets received so far.
    pub fn player_state_packets(&self) -> u64 {
        self.player_state_packets
    }

    /// Client: remote player views interpolated at `now_ms` (monotonic since session start).
    pub fn remote_views(&self, now_ms: u64) -> Vec<players::RemotePlayerView> {
        self.remote_players.views(now_ms)
    }

    /// Client: remote players converted to skinned actor views for `sim_view`.
    pub fn remote_actors(&self, now_ms: u64) -> Vec<players::RemoteActorView> {
        self.remote_players
            .views(now_ms)
            .iter()
            .map(|view| view.actor_view())
            .collect()
    }

    /// Monotonic session time in milliseconds (same clock as remote interpolation timestamps).
    pub fn session_ms(&self) -> u64 {
        self.started.elapsed().as_millis() as u64
    }

    /// Host: steps the authoritative player simulation `ticks` times immediately and broadcasts
    /// the resulting `PlayerStates` (deterministic tests / benchmarks; `poll` does this at 60 Hz).
    pub fn host_step_players(&mut self, ticks: u32) {
        if self.closed || self.role != NetRole::Host {
            return;
        }
        if let Some(server) = self.server_players.as_mut() {
            for _ in 0..ticks {
                server.step();
                self.player_ticks += 1;
            }
        }
        self.host_broadcast_players();
    }

    /// Host: broadcasts the current authoritative player list to every joined client and points
    /// each client's interest-set viewer at its own authoritative player position (wave 23B).
    fn host_broadcast_players(&mut self) {
        if self.closed || self.role != NetRole::Host {
            return;
        }
        if self.clients.is_empty() {
            return;
        }
        let Some(packet) = self.server_players.as_ref().map(|server| server.packet()) else {
            return;
        };
        self.sync_client_viewers_from_players();
        // Wave 23C: only joined clients (+ the host player) are published; held grace
        // sessions keep their player state server-side without appearing as ghost players.
        let joined: Vec<PeerId> = self.clients.iter().map(|client| client.peer).collect();
        let mut states = packet.states;
        states.retain(|state| state.peer == PeerId::SERVER || joined.contains(&state.peer));
        for state in &mut states {
            if let Some(client) = self.clients.iter().find(|client| client.peer == state.peer) {
                // Player flags reserve bits 0..1 for alive and grounded. Bits
                // 2..31 identify the connection, never the secret resume token.
                state.flags = (state.flags & 3) | (client.incarnation << 2);
            }
        }
        let packet = PlayerStatesPacket::new(packet.tick, states);
        let message = NetMessage::PlayerStates(packet);
        if self.travel_target().is_some() { return; }
        let bytes = message.encode_envelope();
        let mut tagged = None;
        for peer in joined {
            let bytes = if self.travel.epochs.contains_key(&peer) {
                tagged.get_or_insert_with(|| self.travel_bytes(peer, bytes.clone())).as_slice()
            } else {
                bytes.as_slice()
            };
            if let Err(error) = self.transport.send(peer, Channel::Unreliable, &bytes) {
                log::debug!(
                    "net: player states to peer {} failed: {error}",
                    peer.raw()
                );
            }
        }
        self.player_broadcasts += 1;
        self.player_ticks_since_broadcast = 0;
    }

    /// Host: wall-clock paced fixed 60 Hz player ticks and 30 Hz `PlayerStates` broadcast.
    fn host_player_pump(&mut self, now: Instant) {
        if self.server_players.is_none() {
            return;
        }
        let elapsed = now
            .duration_since(self.last_player_poll)
            .as_secs_f64()
            .clamp(0.0, 0.25);
        self.last_player_poll = now;
        let dt = 1.0 / f64::from(PLAYER_TICK_HZ);
        self.player_accum += elapsed;
        let due = (self.player_accum / dt).floor().max(0.0) as u32;
        let ticks = due.min(MAX_PLAYER_TICKS_PER_POLL);
        // Drop excess whole ticks on a stall, but preserve fractional phase.
        self.player_accum -= f64::from(due) * dt;
        let broadcast_every = (PLAYER_TICK_HZ / PLAYER_STATE_HZ.max(1)).max(1);
        for _ in 0..ticks {
            if let Some(server) = self.server_players.as_mut() {
                server.step();
            }
            self.player_ticks += 1;
            self.player_ticks_since_broadcast += 1;
        }
        if self.player_ticks_since_broadcast >= broadcast_every {
            self.host_broadcast_players();
        }
    }

    /// Synchronize joined peers into the host player's movement world before its step.
    pub fn sync_host_player_collision(
        &self,
        player: &crate::player::PlayerSystem,
        world: &mut gwe_physics_rapier::RapierPhysicsWorld,
    ) -> Result<(), String> {
        players::sync_collision_poses(world, &player.controller.cfg, &self.host_player_collision_poses(&player.controller.cfg))
    }

    fn host_player_collision_poses(
        &self,
        config: &crate::player::PlayerConfig,
    ) -> Vec<(u32, gwe_physics::Vec3)> {
        if self.closed || self.travel_target().is_some() {
            return Vec::new();
        }
        let Some(server) = self.server_players.as_ref() else { return Vec::new() };
        self.clients.iter()
            .filter_map(|client| server.state_of(client.peer))
            .filter_map(|state| players::collision_pose(&state, config))
            .collect()
    }

    /// Local-player step of this frame (wave 22B):
    ///
    /// * **Host**: the host player runs its local `PlayerSystem` unchanged and its state is
    ///   published to clients as `PeerId::SERVER` when the player simulation is configured.
    /// * **Client** (`Connected` + configured predictor): predicted fixed stepping with input
    ///   commands sent in `InputPacket`s; before the first authoritative local state and without
    ///   a session it is exactly the offline [`PlayerSystem::apply_frame`] path.
    pub fn step_local_player(
        &mut self,
        input: &crate::player::PlayerInput,
        frame_dt: f32,
        paused: bool,
        player: &mut crate::player::PlayerSystem,
        mut shared: Option<&mut gwe_physics_rapier::RapierPhysicsWorld>,
    ) -> Result<usize, String> {
        match self.role {
            NetRole::Host => {
                let config = player.controller.cfg;
                let poses = self.host_player_collision_poses(&config);
                if let Some(world) = player.physics_world_mut(shared.as_deref_mut()) {
                    players::sync_collision_poses(world, &config, &poses)?;
                }
                let steps = player.apply_frame(input, frame_dt, paused, shared.as_deref_mut())?;
                let state = players::state_from_player_opt(
                    PeerId::SERVER,
                    0,
                    player,
                    shared.as_deref(),
                );
                if let Some(server) = self.server_players.as_mut() {
                    server.set_host_state(Some(state));
                }
                Ok(steps)
            }
            NetRole::Client => {
                let connected = !self.closed
                    && self.travel_target().is_none()
                    && matches!(self.phase, Some(ClientPhase::Connected));
                let config = player.controller.cfg;
                let poses: Vec<_> = if connected {
                    self.remote_players.collision_states()
                        .filter_map(|state| players::collision_pose(state, &config))
                        .collect()
                } else {
                    Vec::new()
                };
                if let Some(world) = player.physics_world_mut(shared.as_deref_mut()) {
                    players::sync_collision_poses(world, &config, &poses)?;
                }
                if connected {
                    let dead = self.prop_player_dead();
                    if let Some(pred) = self.predictor.as_mut() {
                        if pred.try_sync(player, shared.as_deref_mut())? {
                            let steps = pred.step_frame(
                                input,
                                frame_dt,
                                paused || dead,
                                player,
                                shared.as_deref_mut(),
                            )?;
                            if dead {
                                return Ok(steps);
                            }
                            let now_ms = self.started.elapsed().as_millis() as u64;
                            let packet = pred.input_packet(now_ms);
                            if let Some(packet) = packet {
                                let message = NetMessage::Input(packet);
                                if let Err(error) =
                                    self.send(PeerId::SERVER, Channel::Unreliable, &message)
                                {
                                    log::debug!("net: input send failed: {error}");
                                }
                            }
                            return Ok(steps);
                        }
                    }
                }
                // Not connected / before the first authoritative state: offline behaviour.
                // Plan 66 I3: the display-only reconciliation offset only belongs to an
                // active prediction; clear it on the offline / not-synced fallback so a
                // reset predictor never leaves a stale camera offset behind.
                player.set_view_offset(glam::Vec3::ZERO);
                player.apply_frame(input, frame_dt, paused, shared)
            }
        }
    }

    /// Client: applies a received `PlayerStates` packet to the predictor and remote players.
    fn handle_client_player_states(&mut self, packet: PlayerStatesPacket, now: Instant) {
        let local_peer = self
            .assigned_peer
            .or_else(|| self.transport.local_peer())
            .unwrap_or(PeerId::FIRST_CLIENT);
        let now_ms = now.duration_since(self.started).as_millis() as u64;
        self.player_state_packets += 1;
        if let Some(pred) = self.predictor.as_mut() {
            pred.on_states(&packet, local_peer);
        }
        let update = self.remote_players.on_states(&packet, local_peer, now_ms);
        for peer in &update.spawned {
            log::info!("net: player {} spawned", peer.raw());
        }
        for peer in &update.despawned {
            log::info!("net: player {} despawned", peer.raw());
        }
    }

    /// Client: resets the predictor / remote players when the host link drops.
    fn reset_client_players(&mut self) {
        self.props = props::PropStream::default();
        self.ragdolls = ragdolls::RagdollStream::default();
        self.shot_audio.reset();
        if self.predictor.is_some() {
            self.predictor = Some(players::ClientPredictor::new());
        }
        self.remote_players.clear();
    }

    /// Current one-line status (console `net` command; the same line is logged every second).
    /// Host: `(accepted joins, leaves, rejected handshakes)` since the session started.
    pub fn host_session_counts(&self) -> (u64, u64, u64) {
        (self.join_count, self.leave_count, self.reject_count)
    }

    /// Live UDP transport statistics (packets, bytes, retransmits, drops, RTT estimate).
    pub fn transport_stats(&self) -> TransportStats {
        self.transport.stats()
    }

    /// Number of Connect datagrams dropped at the transport's half-open cap.
    pub fn half_open_drops(&self) -> u64 {
        self.transport.half_open_drops()
    }

    /// Wave 23B: per-peer UDP transport statistics (bytes/packets/retransmits/drops/RTT).
    pub fn peer_stats(&self, peer: PeerId) -> Option<gwe_net_udp::PeerStats> {
        self.transport.peer_stats(peer)
    }

    pub fn status_line(&self) -> String {
        let stats = self.transport.stats();
        let now = Instant::now();
        let dt = now
            .duration_since(self.last_stats_at)
            .as_secs_f64()
            .max(1e-3);
        let tx_pps = stats.packets_sent.saturating_sub(self.last_stats.packets_sent) as f64 / dt;
        let rx_pps = stats.packets_recv.saturating_sub(self.last_stats.packets_recv) as f64 / dt;
        self.format_status(&stats, tx_pps, rx_pps)
    }

    /// Computes the status line and advances the packets/s snapshot.
    fn refresh_status(&mut self, now: Instant) -> String {
        let stats = self.transport.stats();
        let dt = now
            .duration_since(self.last_stats_at)
            .as_secs_f64()
            .max(1e-3);
        let tx_pps = stats.packets_sent.saturating_sub(self.last_stats.packets_sent) as f64 / dt;
        let rx_pps = stats.packets_recv.saturating_sub(self.last_stats.packets_recv) as f64 / dt;
        self.last_stats = stats;
        self.last_stats_at = now;
        self.format_status(&stats, tx_pps, rx_pps)
    }

    fn status_timer(&mut self, now: Instant) {
        if now.duration_since(self.last_status) >= STATUS_INTERVAL {
            self.last_status = now;
            let line = self.refresh_status(now);
            self.emit_info(&line);
            if let Some(activity) = self.activity_status() {
                self.emit_info(&activity);
            }
        }
    }

    // ---- polling --------------------------------------------------------------------

    /// Polls the socket (non-blocking): receives datagrams/events, runs the app-level handshake,
    /// ping/pong, timers and the periodic status line. Cheap to call every frame.
    pub fn poll(&mut self) {
        self.poll_inner(true);
    }

    /// Service transport without consuming a second wall-clock player schedule.
    /// Pair with begin_world_tick / commit_world_tick on the simulation owner.
    pub fn poll_for_world(&mut self) {
        self.poll_inner(false);
    }

    fn poll_inner(&mut self, standalone: bool) {
        let _z = gwe_profiler::zone!("net/poll");
        if self.closed {
            return;
        }
        let now = Instant::now();
        if !self.drive_return(now) {
            return;
        }
        let mut events: Vec<NetEvent> = Vec::new();
        self.transport.poll(&mut events);
        if self.role == NetRole::Host {
            // Plan 69 C2: expired grace records are finalized once, before any new join of
            // this poll is admitted, with the same `now` the admission uses. Otherwise the
            // first poll after a deadline still counts the expired reserve in `active_grace`
            // and answers `ServerFull`, freeing the slot only one poll later. The boundary
            // stays as agreed: a record is expired at `deadline <= now`, so a resume exactly
            // at the deadline is still refused as expired.
            self.host_expire_grace(now);
        }
        for event in events {
            if self.reconnect.retry_at.is_some() {
                break;
            }
            match self.role {
                NetRole::Host => self.handle_host_event(event, now),
                NetRole::Client => self.handle_client_event(event, now),
            }
        }
        match self.role {
            NetRole::Host => {
                self.host_timers(now);
                if standalone {
                    self.host_player_pump(now);
                } else {
                    self.last_player_poll = now;
                }
            }
            NetRole::Client => {
                self.client_timers(now);
                let outcome = self.client_rep.expire_assembly();
                self.finish_client_snapshot_outcome(outcome, "assembly");
            }
        }
        self.travel_poll();
        if self.role == NetRole::Host && self.travel_target().is_none() {
            self.sync_player_health();
        }
        self.expire_pings(now);
        self.host_flush_game_events();
        self.run_intent_script();
        self.sync_net_shared();
        self.status_timer(now);
    }

    fn send(&mut self, peer: PeerId, channel: Channel, message: &NetMessage) -> Result<(), String> {
        let bytes = self.travel_bytes(peer, message.encode_envelope());
        self.transport
            .send(peer, channel, &bytes)
            .map_err(|error| format!("send to peer {}: {error}", peer.raw()))
    }

    // ---- ping/pong ------------------------------------------------------------------

    fn send_ping(&mut self, peer: PeerId, now: Instant) {
        let marker = self.tick_counter;
        self.tick_counter = self.tick_counter.wrapping_add(1);
        self.pings.insert((peer, marker), now);
        let message = NetMessage::Ping(Ping {
            tick: Tick::new(marker),
        });
        if let Err(error) = self.send(peer, Channel::Unreliable, &message) {
            log::debug!("net: ping to peer {} failed: {error}", peer.raw());
        }
    }

    fn note_pong(&mut self, peer: PeerId, tick: Tick, now: Instant) {
        let Some(sent_at) = self.pings.remove(&(peer, tick.raw())) else {
            return;
        };
        let rtt = now.duration_since(sent_at).as_secs_f64() * 1000.0;
        if !rtt.is_finite() || rtt < 0.0 {
            return;
        }
        let rtt = rtt as f32;
        self.wave22c.rtt_last_ms.insert(peer, rtt);
        let slot = self.rtt_ms.entry(peer).or_insert(0.0);
        *slot = if *slot <= 0.0 {
            rtt
        } else {
            *slot * 0.5 + rtt * 0.5
        };
    }

    fn expire_pings(&mut self, now: Instant) {
        if self.pings.is_empty() {
            return;
        }
        self.pings
            .retain(|_, sent_at| now.duration_since(*sent_at) < Duration::from_secs(10));
    }

    // ---- host -----------------------------------------------------------------------

    fn handle_host_event(&mut self, event: NetEvent, now: Instant) {
        match event {
            NetEvent::Connected { peer } => {
                self.pending
                    .insert(peer, PendingClient { since: now });
                log::debug!(
                    "net: host: transport connected peer {} (waiting for hello)",
                    peer.raw()
                );
            }
            NetEvent::Disconnected { peer, reason } => {
                self.travel.epochs.remove(&peer);
                self.props.forget_peer(peer);
                self.ragdolls.forget_peer(peer);
                self.shot_audio.forget_peer(peer);
                if let Some(index) = self.clients.iter().position(|client| client.peer == peer) {
                    let client = self.clients.remove(index);
                    self.order_parts.remove(&peer);
                    self.order_requests.retain(|(p, ..)| *p != peer);
                    // Wave 23C: hold the player/authority state for a reconnect within grace.
                    if self.host_enter_grace(peer, &client.name, &reason, now) {
                        self.host_rep.client_left(peer);
                        self.wave22c.pending_intents.retain(|(p, _)| *p != peer);
                        self.wave22c.rtt_last_ms.remove(&peer);
                        self.rtt_ms.remove(&peer);
                        return;
                    }
                    self.leave_count += 1;
                    self.host_rep.client_left(peer);
                    self.discard_orders(peer);
                    self.wave22c.authority.peer_left(peer);
                    self.wave22c.pending_intents.retain(|(p, _)| *p != peer);
                    self.wave22c.rtt_last_ms.remove(&peer);
                    if let Some(server) = self.server_players.as_mut() {
                        server.remove_peer(peer);
                    }
                    self.rtt_ms.remove(&peer);
                    self.emit_info(&format!(
                        "net: client '{}' left (peer {}, {})",
                        client.name,
                        peer.raw(),
                        reason
                    ));
                    self.player_ticks_since_broadcast = PLAYER_TICK_HZ;
                } else if self.pending.remove(&peer).is_some() {
                    self.host_forget_pending_resume(peer);
                    log::warn!(
                        "net: client handshake dropped (peer {}, {})",
                        peer.raw(),
                        reason
                    );
                } else {
                    self.rejected.remove(&peer);
                    log::debug!(
                        "net: host: peer {} disconnected ({})",
                        peer.raw(),
                        reason
                    );
                }
            }
            NetEvent::Data {
                peer,
                channel,
                payload,
            } => self.handle_host_data(peer, channel, payload, now),
        }
    }

    fn handle_host_data(&mut self, peer: PeerId, channel: Channel, payload: Vec<u8>, now: Instant) {
        let Some(payload) = self.travel_input(peer, channel, &payload) else {return};
        if self.handle_prop_message(peer, channel, payload) {
            return;
        }
        let message = match NetMessage::decode_envelope(payload) {
            Ok(message) => message,
            Err(error) => {
                log::warn!("net: bad message from peer {}: {error}", peer.raw());
                return;
            }
        };
        match message {
            NetMessage::ResumeHello(hello) => self.host_handle_resume_hello(peer, hello),
            NetMessage::ClientHello(hello) => {
                if self.clients.iter().any(|client| client.peer == peer) {
                    // Repeated hello (lost welcome): answer with the welcome again.
                    self.send_welcome(peer);
                    return;
                }
                if let Some((reject, _)) = self.rejected.get(&peer) {
                    let reject = reject.clone();
                    self.send_server_reject(peer, &reject);
                    return;
                }
                if !self.pending.contains_key(&peer) {
                    self.pending.insert(peer, PendingClient { since: now });
                }
                let client_name = display_name(&hello.name);
                let expected = self.map.as_ref().map_or_else(
                    || self.identity.fingerprint(),
                    |map| map.network_identity().fingerprint(),
                );
                match hello.check_against(PROTOCOL_VERSION, &expected) {
                    Ok(()) => {
                        let decision = self.host_join_decide(peer, now);
                        if let reconnect::JoinDecision::Rejected(reject) = decision {
                            self.reject_client(peer, &client_name, reject, now);
                            return;
                        }
                        let resumed = matches!(decision, reconnect::JoinDecision::Resumed);
                        // Wave 23C: a held grace entry reserves its slot; a resume consumes it.
                        if !resumed
                            && self.clients.len() + self.reconnect_stats().active_grace
                                >= self.max_clients
                        {
                            let reject = ServerReject::new(
                                RejectCode::ServerFull,
                                format!("server full ({} clients)", self.max_clients),
                            );
                            self.reject_client(peer, &client_name, reject, now);
                            return;
                        }
                        self.pending.remove(&peer);
                        if resumed {
                            // Plan 66 C1: the resume is performed atomically; a refused
                            // relocation keeps both sessions and does not confirm the resume.
                            match self.host_perform_resume(peer, now) {
                                Ok((old_peer, token)) => {
                                    self.rtt_ms.entry(peer).or_insert(0.0);
                                    self.send_welcome(peer);
                                    self.host_send_resume_confirmation(peer, token, old_peer);
                                    self.send_ping(peer, now);
                                    self.player_ticks_since_broadcast = PLAYER_TICK_HZ;
                                }
                                Err(error) => {
                                    let reject = ServerReject::new(
                                        RejectCode::Other,
                                        format!("session resume failed: {error}"),
                                    );
                                    self.reject_client(peer, &client_name, reject, now);
                                }
                            }
                            return;
                        }
                        // Plan 66 C1: held sessions still keyed by this (reused) peer id are
                        // parked atomically; a refusal keeps them and refuses the fresh join.
                        if let Err(error) = self.host_release_colliding_grace(peer) {
                            let reject = ServerReject::new(
                                RejectCode::Other,
                                format!("cannot keep held session for reused peer id: {error}"),
                            );
                            self.reject_client(peer, &client_name, reject, now);
                            return;
                        }
                        // Plan 66 C4: the authoritative player is prepared before the join is
                        // confirmed; when the capsule cannot be placed no client record,
                        // reservation or Welcome is published and the client gets the reason.
                        if let Some(server) = self.server_players.as_mut() {
                            if let Err(error) = server.add_peer(peer) {
                                log::warn!(
                                    "net: host player spawn for peer {} refused: {error}",
                                    peer.raw()
                                );
                                let reject = ServerReject::new(
                                    RejectCode::Other,
                                    format!("cannot prepare player: {error}"),
                                );
                                self.reject_client(peer, &client_name, reject, now);
                                return;
                            }
                        }
                        self.join_count += 1;
                        self.clients
                            .push(JoinedClient { peer, living_world: Default::default(), incarnation: self.join_count.wrapping_add(self.reconnect.stats.resumed) as u32, name: client_name.clone() });
                        self.host_rep.client_joined(peer);
                        self.wave22c.authority.peer_joined(peer);
                        self.rtt_ms.entry(peer).or_insert(0.0);
                        self.send_welcome(peer);
                        self.host_fresh_join_token(peer);
                        self.emit_info(&format!(
                            "net: client '{}' joined (peer {})",
                            client_name,
                            peer.raw()
                        ));
                        log::info!(
                            "net: client '{}' hello: protocol {}, level '{}', name '{}' (peer {})",
                            client_name,
                            hello.protocol,
                            hello.level,
                            client_name,
                            peer.raw()
                        );
                        self.send_ping(peer, now);
                        self.player_ticks_since_broadcast = PLAYER_TICK_HZ;
                    }
                    Err(reject) => self.reject_client(peer, &client_name, reject, now),
                }
            }
            NetMessage::Disconnect(disconnect) => {
                if let Some(index) = self.clients.iter().position(|client| client.peer == peer) {
                    let client = self.clients.remove(index);
                    self.order_parts.remove(&peer);
                    self.order_requests.retain(|(p, ..)| *p != peer);
                    self.props.forget_peer(peer);
                    self.ragdolls.forget_peer(peer);
                    self.shot_audio.forget_peer(peer);
                    if self.host_enter_grace(peer, &client.name, &disconnect.reason, now) {
                        self.host_rep.client_left(peer);
                        self.wave22c.pending_intents.retain(|(p, _)| *p != peer);
                        self.wave22c.rtt_last_ms.remove(&peer);
                        self.rtt_ms.remove(&peer);
                        self.transport.disconnect(peer);
                        return;
                    }
                    self.leave_count += 1;
                    self.host_rep.client_left(peer);
                    self.discard_orders(peer);
                    self.wave22c.authority.peer_left(peer);
                    self.wave22c.pending_intents.retain(|(p, _)| *p != peer);
                    self.wave22c.rtt_last_ms.remove(&peer);
                    if let Some(server) = self.server_players.as_mut() {
                        server.remove_peer(peer);
                    }
                    self.rtt_ms.remove(&peer);
                    self.emit_info(&format!(
                        "net: client '{}' left (peer {}, {})",
                        client.name,
                        peer.raw(),
                        disconnect.reason
                    ));
                    self.transport.disconnect(peer);
                    self.player_ticks_since_broadcast = PLAYER_TICK_HZ;
                } else if self.pending.remove(&peer).is_some() || self.rejected.remove(&peer).is_some()
                {
                    self.transport.disconnect(peer);
                }
            }
            NetMessage::Ping(ping) => {
                let pong = NetMessage::Pong(Pong { tick: ping.tick });
                if let Err(error) = self.send(peer, Channel::Unreliable, &pong) {
                    log::debug!("net: pong to peer {} failed: {error}", peer.raw());
                }
            }
            NetMessage::Pong(pong) => self.note_pong(peer, pong.tick, now),
            NetMessage::Input(packet) => {
                // Transport may assign an id still held in grace. Do not feed
                // input into a parked character before admission completes.
                if !self.clients.iter().any(|client| client.peer == peer) {
                    return;
                }
                if let Some(server) = self.server_players.as_mut() {
                    let accepted = server.handle_input(peer, &packet);
                    log::trace!(
                        "net: input from peer {}: {} commands, {} accepted, acked seq {}",
                        peer.raw(),
                        packet.commands.len(),
                        accepted,
                        server.acked_seq(peer)
                    );
                } else {
                    log::debug!(
                        "net: host ignoring input from peer {} (no player simulation)",
                        peer.raw()
                    );
                }
            }
            NetMessage::SnapshotAck(ack) => {
                self.host_rep.ack_client(peer, ack.tick);
            }
            NetMessage::SnapshotRequest(request) => {
                log::debug!(
                    "net: peer {} requested a full snapshot (replica tick {})",
                    peer.raw(),
                    request.tick.raw()
                );
                self.host_rep.request_full(peer);
            }
            NetMessage::Intent(packet) => self.handle_host_intent(peer, packet.intent, now),
            NetMessage::Rpc(call) => self.handle_incoming_rpc(peer, call),
            other => log::debug!(
                "net: host ignoring message tag {} from peer {}",
                other.tag(),
                peer.raw()
            ),
        }
    }

    fn send_welcome(&mut self, peer: PeerId) {
        self.note_prop_join(peer);
        let welcome = NetMessage::ServerWelcome(ServerWelcome {
            protocol: PROTOCOL_VERSION,
            peer,
            tick: Tick::new(self.server_tick),
            max_clients: self.max_clients.min(u16::MAX as usize) as u16,
            server_name: self.name.clone(),
        });
        if let Err(error) = self.send(peer, Channel::ReliableOrdered, &welcome) {
            log::warn!("net: welcome to peer {} failed: {error}", peer.raw());
        }
    }

    fn send_server_reject(&mut self, peer: PeerId, reject: &ServerReject) {
        let message = NetMessage::ServerReject(reject.clone());
        if let Err(error) = self.send(peer, Channel::ReliableOrdered, &message) {
            log::warn!("net: reject to peer {} failed: {error}", peer.raw());
        }
    }

    fn reject_client(&mut self, peer: PeerId, client_name: &str, reject: ServerReject, now: Instant) {
        self.pending.remove(&peer);
        // A refused handshake never keeps a recorded resume intent for the peer id.
        self.host_forget_pending_resume(peer);
        self.reject_count += 1;
        self.send_server_reject(peer, &reject);
        self.emit_info(&format!(
            "net: rejected client '{}' (peer {}): {} [{:?}]",
            client_name,
            peer.raw(),
            reject.reason,
            reject.code
        ));
        self.rejected.insert(peer, (reject, now));
    }

    fn host_timers(&mut self, now: Instant) {
        // Plan 69 C2: the reconnect grace expiry is not run here anymore: `poll` finalizes the
        // expired records once, before the events (and so before any join) of the same poll.
        // Rejected peers: keep the reliable reject alive for a short grace, then drop the peer.
        let due: Vec<PeerId> = self
            .rejected
            .iter()
            .filter(|(_, (_, at))| now.duration_since(*at) >= REJECT_GRACE)
            .map(|(peer, _)| *peer)
            .collect();
        for peer in due {
            self.rejected.remove(&peer);
            self.transport.disconnect(peer);
        }
        // Connected transport peers that never sent a valid hello.
        let stale: Vec<PeerId> = self
            .pending
            .iter()
            .filter(|(_, pending)| now.duration_since(pending.since) >= PENDING_TIMEOUT)
            .map(|(peer, _)| *peer)
            .collect();
        for peer in stale {
            self.pending.remove(&peer);
            self.host_forget_pending_resume(peer);
            self.emit_info(&format!(
                "net: client handshake timeout (peer {})",
                peer.raw()
            ));
            self.transport.disconnect(peer);
        }
        // Heartbeat to every joined client.
        if now.duration_since(self.last_ping) >= PING_INTERVAL {
            self.last_ping = now;
            let peers: Vec<PeerId> = self.clients.iter().map(|client| client.peer).collect();
            for peer in peers {
                self.send_ping(peer, now);
            }
        }
        self.server_tick = self.server_tick.wrapping_add(1);
    }

    // ---- client ---------------------------------------------------------------------

    fn handle_client_event(&mut self, event: NetEvent, now: Instant) {
        match event {
            NetEvent::Connected { peer } => {
                if peer != PeerId::SERVER {
                    return;
                }
                if matches!(self.phase, Some(ClientPhase::TransportConnecting)) {
                    let local_peer = self.transport.local_peer().unwrap_or(PeerId::SERVER);
                    self.assigned_peer = Some(local_peer);
                    self.phase = Some(ClientPhase::Greeting {
                        since: now,
                        last_hello: now,
                        local_peer,
                    });
                    self.send_hello(now);
                }
            }
            NetEvent::Disconnected { peer, reason } => {
                self.travel.epochs.remove(&peer);
                if peer != PeerId::SERVER {
                    return;
                }
                self.props = props::PropStream::default();
                self.ragdolls = ragdolls::RagdollStream::default();
                self.shot_audio.reset();
                self.reset_living_world();
                if !matches!(self.phase, Some(ClientPhase::Rejected | ClientPhase::Failed) | None)
                    && self.schedule_return(now)
                {
                    return;
                }
                match self.phase {
                    Some(ClientPhase::TransportConnecting) => {
                        self.phase = Some(ClientPhase::Failed);
                        self.fail(format!(
                            "connect failed: no response from {} ({reason})",
                            self.connect_addr
                        ));
                    }
                    Some(ClientPhase::Greeting { .. }) => {
                        self.phase = Some(ClientPhase::Failed);
                        self.fail(format!(
                            "connect failed: disconnected during handshake ({reason})"
                        ));
                    }
                    Some(ClientPhase::Connected) => {
                        self.phase = Some(ClientPhase::Failed);
                        self.reset_client_players();
                        self.fail(format!("disconnected: {reason}"));
                    }
                    Some(ClientPhase::Rejected)
                    | Some(ClientPhase::Failed)
                    | None => {}
                }
            }
            NetEvent::Data {
                peer,
                channel,
                payload,
            } => {
                if peer == PeerId::SERVER {
                    self.handle_client_data(channel, payload, now);
                }
            }
        }
    }

    fn handle_client_data(&mut self, channel: Channel, payload: Vec<u8>, now: Instant) {
        let Some(payload) = self.travel_input(PeerId::SERVER, channel, &payload) else {return};
        if self.handle_shot_audio(channel, payload, now)
            || self.handle_prop_message(PeerId::SERVER, channel, payload) {
            return;
        }
        let wire_len = payload.len();
        let message = match NetMessage::decode_envelope(payload) {
            Ok(message) => message,
            Err(error) => {
                log::warn!("net: bad message from host: {error}");
                return;
            }
        };
        match message {
            NetMessage::ServerWelcome(welcome) => {
                if matches!(
                    self.phase,
                    Some(ClientPhase::Connected)
                        | Some(ClientPhase::Rejected)
                        | Some(ClientPhase::Failed)
                ) {
                    return;
                }
                if welcome.protocol != PROTOCOL_VERSION {
                    self.phase = Some(ClientPhase::Failed);
                    self.fail(format!(
                        "handshake rejected: protocol mismatch: server {}, client {}",
                        welcome.protocol, PROTOCOL_VERSION
                    ));
                    return;
                }
                let local_peer = self.assigned_peer.or_else(|| self.transport.local_peer());
                if let Some(local) = local_peer {
                    if local != welcome.peer {
                        self.phase = Some(ClientPhase::Failed);
                        self.fail(format!(
                            "handshake failed: server assigned peer {} but the transport assigned {}",
                            welcome.peer.raw(),
                            local.raw()
                        ));
                        self.transport.disconnect(PeerId::SERVER);
                        return;
                    }
                }
                let host_name = display_name(&welcome.server_name);
                self.host_name = Some(host_name.clone());
                self.phase = Some(ClientPhase::Connected);
                let rtt = self.rtt_sample_ms();
                self.emit_info(&format!(
                    "net: connected (host '{}', peer {}, RTT {:.2} ms, max clients {}, level '{}', server tick {})",
                    host_name,
                    welcome.peer.raw(),
                    rtt,
                    welcome.max_clients,
                    self.identity.name,
                    welcome.tick.raw()
                ));
                self.last_ping = now;
                self.send_ping(PeerId::SERVER, now);
            }
            NetMessage::ServerReject(reject) => {
                if matches!(
                    self.phase,
                    Some(ClientPhase::Connected) | Some(ClientPhase::Failed)
                ) {
                    return;
                }
                if (reject.code == RejectCode::ServerFull || reject.reason == "session resume token is already active")
                    && self.schedule_return(now)
                {
                    return;
                }
                self.phase = Some(ClientPhase::Rejected);
                self.fail(format!("handshake rejected: {}", reject.reason));
                self.transport.disconnect(PeerId::SERVER);
            }
            NetMessage::Ping(ping) => {
                let pong = NetMessage::Pong(Pong { tick: ping.tick });
                if let Err(error) = self.send(PeerId::SERVER, Channel::Unreliable, &pong) {
                    log::debug!("net: pong to host failed: {error}");
                }
            }
            NetMessage::Pong(pong) => self.note_pong(PeerId::SERVER, pong.tick, now),
            NetMessage::Delta(delta) => self.handle_client_delta(delta),
            NetMessage::SnapshotPart(part) => self.handle_client_part(part, wire_len),
            NetMessage::RagdollDelta(delta)
                if self.is_connected() && channel == ragdolls::RAGDOLL_CHANNEL =>
            {
                self.ragdolls.apply(delta, false);
            }
            NetMessage::PlayerStates(states) => self.handle_client_player_states(states, now),
            NetMessage::Disconnect(disconnect) => {
                if matches!(self.phase, Some(ClientPhase::Connected)) {
                    if disconnect.reason == "host shutting down" && self.schedule_return(now) {
                        return;
                    }
                    self.phase = Some(ClientPhase::Failed);
                    self.reset_client_players();
                    self.fail(format!("disconnected by host: {}", disconnect.reason));
                }
            }
            NetMessage::GameEvents(packet) => self.handle_client_game_events(packet),
            NetMessage::IntentReject(reject) => self.handle_client_intent_reject(reject),
            NetMessage::Rpc(call) => self.handle_incoming_rpc(PeerId::SERVER, call),
            NetMessage::SessionToken(token) => self.client_handle_session_token(token, now),
            NetMessage::ResumeHello(_) => {}
            other => log::debug!("net: client ignoring message tag {}", other.tag()),
        }
    }


    /// Applies a snapshot delta to the client replica and answers with `SnapshotAck` (and
    /// `SnapshotRequest` when the replica has no usable baseline).
    fn handle_client_delta(&mut self, delta: SnapshotDelta) {
        let outcome = self.client_rep.apply(&delta);
        self.finish_client_snapshot_outcome(outcome, "delta");
    }

    /// Applies one part of a split full snapshot (plan 53 N2) and answers with `SnapshotAck`
    /// once the complete snapshot was assembled and applied atomically.
    fn handle_client_part(&mut self, part: SnapshotPart, wire_len: usize) {
        let outcome = self.client_rep.apply_part(&part, wire_len);
        self.finish_client_snapshot_outcome(outcome, "part");
    }

    fn finish_client_snapshot_outcome(
        &mut self,
        outcome: replication::ClientApplyOutcome,
        what: &str,
    ) {
        if outcome.applied {
            log::debug!(
                "net: snapshot applied ({what}) (tick {}, full {}, spawns {}, despawns {}, objects {})",
                self.client_rep.tick().raw(),
                outcome.full,
                outcome.spawns,
                outcome.despawns,
                outcome.updated_objects
            );
        }
        if let Some(tick) = outcome.ack {
            let ack = NetMessage::SnapshotAck(SnapshotAck { tick });
            if let Err(error) = self.send(PeerId::SERVER, Channel::Unreliable, &ack) {
                log::debug!("net: snapshot ack to host failed: {error}");
            }
        }
        if outcome.request_snapshot {
            let request = NetMessage::SnapshotRequest(SnapshotRequest {
                tick: self.client_rep.tick(),
            });
            log::info!(
                "net: snapshot baseline lost or assembly '{what}' incomplete, requesting a full snapshot (tick {})",
                self.client_rep.tick().raw()
            );
            if let Err(error) = self.send(PeerId::SERVER, Channel::ReliableUnordered, &request) {
                log::warn!("net: snapshot request to host failed: {error}");
            }
        }
    }
    fn send_hello(&mut self, now: Instant) {
        // Wave 23C: optional resume capability/token message, ordered before ClientHello.
        self.client_send_resume_hello();
        let hello = NetMessage::ClientHello(ClientHello {
            protocol: PROTOCOL_VERSION,
            level: self.identity.name.clone(),
            configs_hash: self.map.as_ref().map_or(self.identity.configs_hash, |map| {
                map.network_identity().configs_hash
            }),
            geom_hash: self.identity.geom_hash,
            cform_hash: self.identity.cform_hash,
            name: self.name.clone(),
        });
        if let Err(error) = self.send(PeerId::SERVER, Channel::ReliableOrdered, &hello) {
            log::debug!("net: hello send failed: {error}");
        }
        if let Some(ClientPhase::Greeting {
            since, local_peer, ..
        }) = self.phase
        {
            self.phase = Some(ClientPhase::Greeting {
                since,
                last_hello: now,
                local_peer,
            });
        }
    }

    fn client_timers(&mut self, now: Instant) {
        match self.phase {
            Some(ClientPhase::Greeting {
                since,
                last_hello,
                local_peer,
            }) => {
                if now.duration_since(since) >= HANDSHAKE_TIMEOUT {
                    if self.schedule_return(now) {
                        return;
                    }
                    self.phase = Some(ClientPhase::Failed);
                    self.fail(format!(
                        "connect failed: handshake timeout ({} s) - is a matching host running at {}?",
                        HANDSHAKE_TIMEOUT.as_secs(),
                        self.connect_addr
                    ));
                    self.transport.disconnect(PeerId::SERVER);
                } else if now.duration_since(last_hello) >= HELLO_RETRY {
                    self.phase = Some(ClientPhase::Greeting {
                        since,
                        last_hello,
                        local_peer,
                    });
                    self.send_hello(now);
                }
            }
            Some(ClientPhase::Connected) => {
                if now.duration_since(self.last_ping) >= PING_INTERVAL {
                    self.last_ping = now;
                    self.send_ping(PeerId::SERVER, now);
                    // Recover even when every ACK of the last full build was
                    // lost and its bounded retransmissions are exhausted.
                    let tick = self.client_rep.tick();
                    if tick != Tick::ZERO {
                        let ack = NetMessage::SnapshotAck(SnapshotAck { tick });
                        let _ = self.send(PeerId::SERVER, Channel::Unreliable, &ack);
                    }
                }
            }
            _ => {}
        }
    }

    // ---- shutdown -------------------------------------------------------------------

    /// Cleanly closes the session: sends `Disconnect` to the peers, closes the transport and
    /// logs `net: listening stopped` (host). Idempotent; also called from `Drop`.
    pub fn shutdown(&mut self) {
        if self.closed {
            return;
        }
        self.report_props();
        self.closed = true;
        let activity = self.activity;
        self.activity = 0;
        activity_unregister(activity);
        let now = Instant::now();
        match self.role {
            NetRole::Host => {
                let disconnect = NetMessage::Disconnect(Disconnect {
                    reason: "host shutting down".to_owned(),
                });
                let peers: Vec<PeerId> = self.clients.iter().map(|client| client.peer).collect();
                for peer in peers {
                    let bytes = self.travel_bytes(peer, disconnect.encode_envelope());
                    let _ = self.transport.send(peer, Channel::ReliableOrdered, &bytes);
                }
                let status = self.refresh_status(now);
                self.emit_info(&status);
                self.transport.close();
                self.emit_info("net: listening stopped");
            }
            NetRole::Client => {
                let connected = matches!(self.phase, Some(ClientPhase::Connected));
                if connected {
                    self.persist_return();
                    let disconnect = NetMessage::Disconnect(Disconnect {
                        reason: "client quit".to_owned(),
                    });
                    let bytes = self.travel_bytes(PeerId::SERVER,disconnect.encode_envelope());
                    let _ = self
                        .transport
                        .send(PeerId::SERVER, Channel::ReliableOrdered, &bytes);
                    let status = self.refresh_status(now);
                    self.emit_info(&status);
                }
                self.transport.close();
                if connected {
                    self.emit_info("net: disconnected");
                }
            }
        }
        if let Some(shared) = &self.wave22c.net_shared {
            shared.set_offline(true);
        }
    }

    // ---- replication (wave 22A) -----------------------------------------------------

    /// Effective replication tuning.
    pub fn replication_config(&self) -> replication::ReplicationConfig {
        self.host_rep.config()
    }

    /// Host: publishes `objects` at `tick` to every joined client now (no wall-clock gate) and
    /// sends the resulting snapshot deltas/parts. No-op on a client or closed session.
    ///
    /// Plan 53 N1: every emitted message is encoded once, its real envelope size compared to
    /// the transport payload limit and the transport outcome reported back to
    /// [`replication::HostReplication::note_send_result`] so formatted / accepted / confirmed
    /// counters stay separate, a refused or oversized send never advances a base and retries
    /// of the same content are bounded.
    pub fn replicate_tick(&mut self, tick: Tick, objects: &[replication::ReplicatedObject]) {
        if self.closed || self.role != NetRole::Host {
            return;
        }
        if self.travel_target().is_some(){return;}
        let outgoing = self.host_rep.replicate(tick, objects);
        if let Some(server) = self.server_players.as_ref() {
            for client in &self.clients {
                if let Some(state) = server.state_of(client.peer) {
                    self.host_rep.record_shooter(client.peer, tick, state.position);
                }
            }
        }
        let limit = self.transport.max_payload();
        for message in outgoing {
            let bytes = self.travel_bytes(message.peer,message.message.encode_envelope());
            let envelope_bytes = bytes.len();
            let outcome = if envelope_bytes > limit {
                replication::SendOutcome::Refused {
                    envelope_bytes,
                    limit,
                    oversized: true,
                }
            } else {
                match self.transport.send(message.peer, message.channel, &bytes) {
                    Ok(()) => replication::SendOutcome::Delivered { envelope_bytes },
                    Err(TransportError::Closed | TransportError::NotConnected(_)) => {
                        replication::SendOutcome::Closed { envelope_bytes }
                    }
                    Err(error) => {
                        let oversized = matches!(error, TransportError::PayloadTooLarge { .. });
                        if !oversized {
                            log::debug!(
                                "net: replication send to peer {} failed: {error}",
                                message.peer.raw()
                            );
                        }
                        replication::SendOutcome::Refused {
                            envelope_bytes,
                            limit,
                            oversized,
                        }
                    }
                }
            };
            self.host_rep.note_send_result(
                message.peer,
                message.tick,
                message.part_index,
                outcome,
            );
        }
    }

    /// Host: wall-clock paced replication of the simulation world (20 Hz by default). Cheap
    /// no-op between publishes, on a client and when no client is joined.
    ///
    /// Wave 23B: before each publish the per-client interest viewers are refreshed from the
    /// authoritative player positions (`ServerPlayers`), so the interest set is centred on the
    /// real player instead of the default origin.
    pub fn replicate_world_sim(&mut self, sim: &gwe_sim::sim::WorldSim) {
        let _z = gwe_profiler::zone!("net/replicate");
        if self.closed || self.role != NetRole::Host || self.host_rep.client_count() == 0 {
            return;
        }
        if !self.host_rep.publish_world_tick(Tick::new(sim.tick), sim.hz) {
            return;
        }
        self.publish_living_world(sim);
        self.sync_client_viewers_from_players();
        let mut objects = replication::objects_from_sim(sim);
        objects.extend(self.wave22c.authority.replicated_objects());
        self.replicate_tick(Tick::new(sim.tick), &objects);
    }

    /// Wave 23B: points every joined client's interest-set viewer at its authoritative player
    /// position from [`players::ServerPlayers`] (the actual player position, not the default
    /// origin). Clients without an authoritative player state keep their current viewer.
    /// Returns the number of viewers updated; no-op (`0`) on a client or without players.
    pub fn sync_client_viewers_from_players(&mut self) -> usize {
        if self.role != NetRole::Host {
            return 0;
        }
        let viewers: Vec<(PeerId, [f32; 3])> = match self.server_players.as_ref() {
            Some(server) => self
                .clients
                .iter()
                .filter_map(|client| {
                    server
                        .state_of(client.peer)
                        .map(|state| (client.peer, state.position))
                })
                .collect(),
            None => return 0,
        };
        let mut updated = 0;
        for (peer, position) in viewers {
            if self.host_rep.set_client_viewer(peer, position) {
                updated += 1;
            }
        }
        updated
    }

    /// Host: viewer position of `peer` (interest set centre).
    pub fn set_client_viewer(&mut self, peer: PeerId, position: [f32; 3]) -> bool {
        self.host_rep.set_client_viewer(peer, position)
    }

    /// Host: visible sectors of `peer` for the optional sector filter.
    pub fn set_client_visible_sectors(&mut self, peer: PeerId, sectors: Option<Vec<u32>>) -> bool {
        self.host_rep.set_client_visible_sectors(peer, sectors)
    }

    /// Host: replication counters.
    pub fn host_replication_stats(&self) -> replication::HostReplicationStats {
        self.host_rep.stats()
    }

    /// Wave 23B: per-client replication traffic/scheduling counters (`None` unknown peer).
    pub fn host_client_traffic(&self, peer: PeerId) -> Option<replication::ClientTrafficStats> {
        self.host_rep.client_traffic(peer)
    }

    /// Pending visible spawns and updates since the last publication. Returns the first
    /// dirty tick (before rate/budget selection), initial class and whether that id occurs
    /// in the supplied, still outstanding snapshot. A loopback observer can pass the tick
    /// just applied on the client to measure delivery independently of the return ACK.
    pub fn host_pending_changes(
        &self,
        peer: PeerId,
        observed: Tick,
    ) -> impl Iterator<Item = (Tick, replication::InterestTier, bool)> + '_ {
        self.host_rep.pending_changes(peer, observed)
    }

    /// Client: replication counters.
    pub fn client_replication_stats(&self) -> replication::ClientReplicationStats {
        self.client_rep.stats()
    }

    /// Transport payload limit in bytes (full snapshots above it are split into parts; each
    /// emitted envelope above it is refused and counted, plan 53 N1/N2).
    pub fn replication_payload_limit(&self) -> usize {
        self.transport.max_payload()
    }

    /// Plan 53 N1: time peer `peer` spent without a confirmed base snapshot, in ms.
    pub fn host_client_without_base_ms(&self, peer: PeerId) -> Option<u64> {
        self.host_rep.client_without_base_ms(peer)
    }

    /// Plan 53 N1/N2: one-line diagnostics of the host replication stages (formatted /
    /// accepted / confirmed / failures / oversized / retries / suppressed / without base /
    /// parts / payload limit).
    pub fn replication_diagnostics_line(&self) -> String {
        let stats = self.host_rep.stats();
        let parts_formatted_total = stats.formatted_parts;
        let client_parts: u64 = self
            .clients
            .iter()
            .filter_map(|client| self.host_rep.client_traffic(client.peer))
            .map(|traffic| traffic.formatted_parts)
            .sum();
        let without_base_max = stats.max_without_base_ms;
        format!(
            "net: replication limit {} B | formatted {} snapshots / {} parts (client sum {}) | accepted {} snapshots / {} messages / {} B | confirmed {} | failures {} (oversized {}) | retries {} | suppressed {} | without-base total {} ms max {} ms | full {} delta {} coalesced {} evictions {}",
            self.transport.max_payload(),
            stats.formatted_snapshots,
            parts_formatted_total,
            client_parts,
            stats.snapshots_accepted,
            stats.messages_accepted,
            stats.envelope_bytes_accepted,
            stats.snapshots_confirmed,
            stats.send_failures,
            stats.oversized_failures,
            stats.retries,
            stats.sends_suppressed,
            stats.time_without_base_ms,
            without_base_max,
            stats.full_snapshots_sent,
            stats.deltas_sent,
            stats.coalesced,
            stats.history_evictions
        )
    }

    /// Client: number of replicated objects (`0` on a host).
    pub fn replicated_count(&self) -> usize {
        self.client_rep.len()
    }

    /// Client: replicated state of `object_id`.
    pub fn replicated_object(&self, object_id: u32) -> Option<gwe_net::ObjectState> {
        self.client_rep.object(object_id).copied()
    }

    /// Client: `(object_id, kind, state)` of every replicated object in ascending id order.
    pub fn replicated_objects(&self) -> Vec<(u32, u16, gwe_net::ObjectState)> {
        self.client_rep
            .objects()
            .map(|(id, kind, state)| (id, kind, *state))
            .collect()
    }

    /// NPCs, including corpses, from the latest installed snapshot of the current level.
    pub fn remote_npcs(&self) -> impl Iterator<Item = RemoteNpc> + '_ {
        use gwe_configs::cover_profiles::{CoverPose, CoverProfile};

        let tick = self.replicated_tick().raw();
        let ready = self.role == NetRole::Client && self.is_connected()
            && self.travel_target().is_none();
        self.client_rep.objects().filter_map(move |(_, kind, state)| {
            if !ready || kind != replication::KIND_NPC {
                return None;
            }
            let npc = state.npc?;
            let cover = npc.cover.filter(|pose| pose.since_tick <= tick).and_then(|pose| {
                Some(CoverPose {
                    profile: *CoverProfile::ALL.get(usize::from(pose.profile))?,
                    yaw: pose.yaw,
                    since_tick: pose.since_tick,
                })
            });
            Some(RemoteNpc {
                slot: npc.slot,
                generation: npc.generation,
                position: state.position,
                velocity: state.velocity,
                yaw: state.yaw,
                hp: state.hp,
                tick,
                alive: state.flags & replication::FLAG_ALIVE != 0,
                grounded: state.flags & replication::FLAG_GROUNDED != 0,
                swimming: state.flags & replication::FLAG_SWIMMING != 0,
                downed: state.flags & replication::FLAG_DOWNED != 0,
                air_since_tick: npc.air_since_tick,
                death_tick: npc.death_tick,
                motion_epoch: npc.motion_epoch,
                weapon: npc.weapon,
                cover,
                last_shot_tick: npc.last_shot_tick,
                reload_window: npc.reload_window,
                ammo: npc.ammo,
                aiming: npc.aiming,
            })
        })
    }

    /// World epoch of the connected client. Changes when a level commits.
    pub fn remote_npc_epoch(&self) -> u64 {
        self.travel.epochs.get(&PeerId::SERVER).copied().unwrap_or_default()
    }

    /// Tick of the client replica (`0` before the first full snapshot).
    pub fn replicated_tick(&self) -> Tick {
        self.client_rep.tick()
    }
}

impl NetSession {

    // ---- wave 22C: intents, gameplay events, items, Lua bridge and scripts --------------

    /// Installs the Lua network bridge (`gwe.net.*`) from the UI pass; `NetSession::poll`
    /// updates its view and forwards RPC calls both ways.
    pub fn install_net_shared(&mut self, shared: SharedNet) {
        self.wave22c.net_shared = Some(shared);
    }

    /// Installed Lua network bridge, if any.
    pub fn net_shared(&self) -> Option<&SharedNet> {
        self.wave22c.net_shared.as_ref()
    }

    /// Host: installs the authoritative world items from `source` (the application's
    /// `ItemsApp::world()` + static visuals, or the dedicated server's item list). Replaces
    /// any previous item list.
    pub fn configure_items(&mut self, source: &dyn ItemsSource) {
        if self.role != NetRole::Host {
            return;
        }
        self.wave22c.authority.configure_items(source.world_items(), |spawn| {
            source.item_visuals(spawn).to_vec()
        });
        self.reset_grenade_sync();
        log::info!(
            "net: items configured ({} world item(s) replicated as kind {})",
            self.wave22c.authority.items().items().len(),
            replication::KIND_ITEM
        );
    }

    /// One authoritative pickup attempt for a known grenade spawn in interactive play.
    fn pickup_prop_grenade(&mut self, peer: PeerId, spawn: u32) -> Vec<u32> {
        let key = intents::ITEM_KEY_BASE + u64::from(spawn);
        let authority = &mut self.wave22c.authority;
        let Some(item) = authority.items().item(key).filter(|item| {
            intents::is_grenade(&item.section)
        }) else {
            return Vec::new();
        };
        if item.taken {
            self.report_grenade_picked(peer, spawn);
            return Vec::new();
        }
        if !authority.peer_can_act(peer) {
            return Vec::new();
        }
        let Ok(item) = authority.pickup_item(peer, key, self.server_players.as_ref()) else {
            return Vec::new();
        };
        self.broadcast_grenade_picked(spawn);
        item.visual_ids
    }

    /// Host: adds a synthetic demo item (`--net-demo-item`) at `position` and returns its
    /// replication key (`ITEM_KEY_BASE + 999_999`).
    pub fn add_demo_item(&mut self, section: &str, position: [f32; 3]) -> Option<u64> {
        if self.role != NetRole::Host {
            return None;
        }
        let key = self
            .wave22c
            .authority
            .items_mut()
            .add_item(999_999, section, 1, position);
        self.emit_info(&format!(
            "net: demo item '{section}' added at [{:.2}, {:.2}, {:.2}] (key {key})",
            position[0], position[1], position[2]
        ));
        Some(key)
    }

    /// Host: authoritative intent validator / item ownership state.
    pub fn authority(&self) -> &intents::ServerAuthority {
        &self.wave22c.authority
    }

    /// Host: mutable authority (tests / demo setup).
    pub fn authority_mut(&mut self) -> &mut intents::ServerAuthority {
        &mut self.wave22c.authority
    }

    /// Host: intent counters.
    pub fn intent_stats(&self) -> &intents::IntentStats {
        self.wave22c.authority.stats()
    }

    /// Client: received/applied gameplay event counters.
    pub fn client_event_stats(&self) -> intents::ClientEventStats {
        self.wave22c.client_event_stats.clone()
    }

    /// Host: `(events, packets)` of broadcast `GameEvents`.
    pub fn host_game_event_stats(&self) -> (u64, u64) {
        (
            self.wave22c.game_events_sent,
            self.wave22c.game_event_packets_sent,
        )
    }

    /// Compact indicator for the HUD network badge (`None` once the session is closed).
    pub fn net_indicator(&self) -> Option<intents::NetIndicator> {
        if self.closed {
            return None;
        }
        let stats = self.transport.stats();
        match self.role {
            NetRole::Host => Some(intents::NetIndicator {
                is_host: true,
                connected: true,
                peers: self.clients.len(),
                max_clients: self.max_clients,
                rtt_ms: self.rtt_sample_ms(),
                drops: stats.dropped,
            }),
            NetRole::Client => {
                let connected = matches!(self.phase, Some(ClientPhase::Connected));
                Some(intents::NetIndicator {
                    is_host: false,
                    connected,
                    peers: usize::from(connected),
                    max_clients: 1,
                    rtt_ms: self.rtt_sample_ms(),
                    drops: stats.dropped,
                })
            }
        }
    }

    /// Client: installs a scripted intent sequence (`--net-script`, parsed by
    /// [`intents::parse_script`]) executed once the handshake completes.
    pub fn set_intent_script(&mut self, spec: &str) -> Result<(), String> {
        let steps = intents::parse_script(spec)?;
        let count = steps.len();
        self.wave22c.script = steps;
        self.wave22c.script_index = 0;
        self.wave22c.script_ready_at = None;
        if count > 0 {
            log::info!("net: intent script configured ({count} step(s))");
        }
        Ok(())
    }

    /// Client: validates and sends one gameplay intent to the host on the reliable ordered
    /// channel. Returns `Err` when offline / not connected / invalid.
    pub fn send_intent(&mut self, intent: Intent) -> Result<(), String> {
        intent
            .validate()
            .map_err(|error| format!("invalid intent: {error}"))?;
        if self.role != NetRole::Client {
            return Err("intents can only be sent by a client session".to_owned());
        }
        if !matches!(self.phase, Some(ClientPhase::Connected)) {
            return Err("client is not connected".to_owned());
        }
        let seq = intent.seq;
        self.send(
            PeerId::SERVER,
            Channel::ReliableOrdered,
            &NetMessage::Intent(IntentPacket::new(intent)),
        )?;
        // A replay can be sent deliberately. Do not rewind the next fresh command.
        if self.wave22c.sent_intent_seq.map_or(true, |last| players::seq_after(seq, last)) {
            self.wave22c.sent_intent_seq = Some(seq);
        }
        Ok(())
    }

    pub fn send_weapon_actions(&mut self, fire: bool, reload: bool, yaw: f32, pitch: f32) {
        if self.role != NetRole::Client || !self.is_connected()
            || self.awaiting_intent_boundary() || self.travel_target().is_some()
        {
            return;
        }
        let tick = self.replicated_tick();
        if fire {
            let seq = players::seq_next(self.wave22c.sent_intent_seq.unwrap_or(0));
            if let Err(error) = self.send_intent(Intent::fire(seq, tick, 0, yaw, pitch)) {
                log::debug!("net: fire intent: {error}");
            }
        }
        if reload {
            let seq = players::seq_next(self.wave22c.sent_intent_seq.unwrap_or(0));
            if let Err(error) = self.send_intent(Intent::reload(seq, tick)) {
                log::debug!("net: reload intent: {error}");
            }
        }
    }

    /// Host: applies every queued client intent against the authoritative world at
    /// `session_ms()`, broadcasts the resulting gameplay events and returns the static visual
    /// ids of items picked up (for the host culler). No-op on a client / closed session.
    pub fn service_world(&mut self, sim: Option<&mut gwe_sim::sim::WorldSim>) -> Vec<u32> {
        let mut sim = sim;
        let picked = self.apply_intents(sim.as_deref_mut());
        if let Some(sim) = sim {
            if self.role == NetRole::Host { self.tick_orders(sim); }
            self.send_shot_audio(sim);
        }
        self.host_flush_game_events();
        picked
    }

    // The absolute tick owns the phase, including after a checkpoint. Only
    // multiply the phase within a second so even very old worlds cannot wrap.
    fn player_steps_at(tick: u64, world_hz: u32) -> u64 {
        let hz = u64::from(world_hz.max(1));
        let rate = u64::from(PLAYER_TICK_HZ);
        ((tick % hz) * rate % hz + rate) / hz
    }

    /// Establish the same clock before restoring timed actions and on each
    /// authoritative tick. Integer conversion avoids drift at 30/60/144 Hz.
    pub fn sync_world_clock(&mut self, tick: u64, hz: u32) {
        let ms = u128::from(tick) * 1000 / u128::from(hz.max(1));
        self.world_ms = Some(ms.min(u128::from(u64::MAX)) as u64);
    }

    fn action_ms(&self) -> u64 {
        // Leave room for a shot just before a restart. The save format stores
        // unsigned last-shot timestamps, so rebasing at zero would otherwise
        // restart the entire cooldown. Only intent timestamps use this epoch.
        intents::action_time(self.world_ms.unwrap_or_else(|| self.session_ms()))
    }

    /// After local movement and before the NPC world step. Keep the 60 Hz
    /// authoritative player rate for dedicated worlds running at other rates.
    pub fn begin_world_tick(
        &mut self,
        local: Option<&crate::player::PlayerSystem>,
        sim: &mut gwe_sim::sim::WorldSim,
    ) -> Vec<u32> {
        if self.closed || self.role != NetRole::Host {
            return Vec::new();
        }
        self.sync_world_clock(sim.tick, sim.hz);
        if let Some(server) = self.server_players.as_mut() {
            server.host_character = local.map(|player| player.character);
            server.host_shot_damage = 0.;
            if let Some(local) = local {
                let state = players::state_from_player_opt(
                    PeerId::SERVER, 0, local, Some(&sim.physics),
                );
                server.set_host_state(Some(state));
            }
            for client in &self.clients {
                if self.wave22c.authority.peer_hp(client.peer) == Some(0.) {
                    server.set_peer_dead(client.peer);
                }
            }
            for _ in 0..Self::player_steps_at(sim.tick, sim.hz) {
                server.step();
                self.player_ticks += 1;
                self.player_ticks_since_broadcast += 1;
            }
        }
        if sim.has_escorts() {
            sim.clear_escort_players();
            if let Some(local) = local {
                sim.set_escort_player(0, Some(local.controller.player.position.to_array()));
            }
            if let Some(server) = self.server_players.as_ref() {
                for state in server.player_states().into_iter().filter(|s| s.peer != PeerId::SERVER) {
                    if self.wave22c.authority.peer_hp(state.peer).is_some_and(|hp| hp > 0.0) {
                        sim.set_escort_player(u32::from(state.peer.raw()), Some(state.position));
                    }
                }
            }
        }
        let mut picked = self.apply_intents(Some(sim));
        picked.extend(self.apply_grenade_pickups());
        picked
    }

    /// Drain validated guest hits once, on the same tick as local actor damage.
    pub fn take_host_shot_damage(&mut self) -> f32 {
        self.server_players.as_mut().map_or(0., |server| std::mem::take(&mut server.host_shot_damage))
    }

    /// Expose confirmations and replication only after completing the world step.
    pub fn commit_world_tick(&mut self, sim: &mut gwe_sim::sim::WorldSim) {
        if self.closed || self.role != NetRole::Host {
            return;
        }
        self.sync_world_clock(sim.tick, sim.hz);
        self.tick_orders(sim);
        self.send_shot_audio(sim);
        self.host_flush_game_events();
        if self.player_ticks_since_broadcast >= (PLAYER_TICK_HZ / PLAYER_STATE_HZ.max(1)).max(1) {
            self.host_broadcast_players();
        }
        self.replicate_world_sim(sim);
    }

    fn apply_intents(&mut self, mut sim: Option<&mut gwe_sim::sim::WorldSim>) -> Vec<u32> {
        let _z = gwe_profiler::zone!("net/service_world");
        if self.closed || self.role != NetRole::Host {
            return Vec::new();
        }
        let pending = std::mem::take(&mut self.wave22c.pending_intents);
        if pending.is_empty() {
            return Vec::new();
        }
        let now_ms = self.action_ms();
        let mut picked_visuals = Vec::new();
        for (peer, intent) in pending {
            if !self.clients.iter().any(|client| client.peer == peer) {
                self.reject_intent(
                    peer,
                    &intent,
                    gwe_net::IntentRejectCode::UnknownPeer,
                    format!("peer {} is not a joined client", peer.raw()),
                );
                continue;
            }
            let result = self.wave22c.authority.handle_intent(
                peer,
                intent,
                now_ms,
                &self.host_rep,
                self.server_players.as_ref(),
                sim.as_deref_mut(),
            );
            match result {
                Ok(accepted) => {
                    if let Some(shot) = accepted.shot {
                        if shot.contact == Some(PeerId::SERVER) {
                            if let Some(server) = self.server_players.as_mut() {
                                server.host_shot_damage += intents::NET_SHOT_DAMAGE;
                            }
                        }
                        self.shot_audio.queue(shot);
                    }
                    if let Some(victim) = accepted.killed_peer {
                        if let Some(players) = self.server_players.as_mut() {
                            players.set_peer_dead(victim);
                        }
                    }
                    picked_visuals.extend(accepted.picked_visual_ids.iter().copied());
                    log::info!(
                        "net: accepted '{}' intent seq {} from peer {} ({} event(s))",
                        accepted.kind.name(),
                        intent.seq,
                        peer.raw(),
                        accepted.events.len()
                    );
                    for event in accepted.events {
                        if let GameEvent::ItemPicked { item, section, .. } = &event {
                            if self.props_enabled() && intents::is_grenade(section) {
                                if let Some(spawn) = self.host_rep.key_of_object_id(*item)
                                    .and_then(|key| self.wave22c.authority.items().item(key))
                                    .map(|item| item.spawn_id)
                                {
                                    self.broadcast_grenade_picked(spawn);
                                }
                            }
                        }
                        if let Some(shared) = &self.wave22c.net_shared {
                            intents::ServerAuthority::publish_named_event(shared, &event);
                        }
                        self.wave22c.pending_game_events.push(event);
                    }
                }
                Err(rejection) => {
                    self.reject_intent(peer, &intent, rejection.code, rejection.reason);
                }
            }
        }
        picked_visuals
    }

    /// Host: queues/validates a received client intent (`poll` -> `service_world`).
    fn handle_host_intent(&mut self, peer: PeerId, intent: Intent, _now: Instant) {
        if !self.clients.iter().any(|client| client.peer == peer) {
            self.reject_intent(
                peer,
                &intent,
                gwe_net::IntentRejectCode::UnknownPeer,
                format!("peer {} is not a joined client", peer.raw()),
            );
            return;
        }
        let queue = &self.wave22c.pending_intents;
        let peer_limit = intents::MAX_PENDING_INTENTS.div_ceil(self.clients.len().max(1));
        if queue.len() >= intents::MAX_PENDING_INTENTS
            || queue.iter().filter(|(source, _)| *source == peer).count() >= peer_limit
        {
            self.reject_intent(
                peer,
                &intent,
                gwe_net::IntentRejectCode::RateLimited,
                format!(
                    "intent queue full ({} per peer, {} total)",
                    peer_limit, intents::MAX_PENDING_INTENTS
                ),
            );
            return;
        }
        self.wave22c.pending_intents.push((peer, intent));
    }

    /// Sends an `IntentReject` to `peer`, logs it (rate limited to one line per second per
    /// peer and code) and queues a `net_intent_rejected` named event for the host Lua bridge.
    fn reject_intent(
        &mut self,
        peer: PeerId,
        intent: &Intent,
        code: gwe_net::IntentRejectCode,
        reason: String,
    ) {
        let reject = IntentReject::new(intent.seq, intent.kind, code, reason.clone());
        if self.clients.iter().any(|client| client.peer == peer) {
            let _ = self.send(
                peer,
                Channel::ReliableUnordered,
                &NetMessage::IntentReject(reject),
            );
        }
        let line = format!(
            "rejected '{}' intent seq {} from peer {}: {} [{}]",
            intent.kind.name(),
            intent.seq,
            peer.raw(),
            reason,
            code.name()
        );
        let now = Instant::now();
        let key = (peer.raw(), code.as_u8());
        let due = self
            .wave22c
            .reject_log
            .get(&key)
            .map_or(true, |last| now.duration_since(*last) >= Duration::from_secs(1));
        if due {
            self.wave22c.reject_log.insert(key, now);
            log::warn!("net: {line}");
        } else {
            log::debug!("net: {line}");
        }
        if let Some(shared) = &self.wave22c.net_shared {
            shared.push_named_event(
                "net_intent_rejected",
                vec![
                    ("seq", EventValue::Num(f64::from(intent.seq))),
                    ("peer", EventValue::Num(f64::from(peer.raw()))),
                    ("kind", EventValue::Str(intent.kind.name().to_owned())),
                    ("code", EventValue::Str(code.name().to_owned())),
                    ("reason", EventValue::Str(reason)),
                ],
            );
        }
    }

    /// Host: broadcasts queued authoritative gameplay events in bounded `GameEvents` packets.
    fn host_flush_game_events(&mut self) {
        if self.closed
            || self.role != NetRole::Host
            || self.wave22c.pending_game_events.is_empty()
        {
            return;
        }
        if self.clients.is_empty() {
            self.wave22c.pending_game_events.clear();
            return;
        }
        let peers: Vec<PeerId> = self.clients.iter().map(|client| client.peer).collect();
        while !self.wave22c.pending_game_events.is_empty() {
            let batch = self
                .wave22c
                .pending_game_events
                .take_batch(MAX_EVENTS_PER_PACKET);
            if batch.is_empty() {
                break;
            }
            let count = batch.len() as u64;
            let packet = GameEventPacket::new(Tick::new(self.server_tick.max(1)), batch);
            let message = NetMessage::GameEvents(packet);
            for &peer in &peers {
                if let Err(error) = self.send(peer, Channel::ReliableOrdered, &message) {
                    log::debug!(
                        "net: game events to peer {} failed: {error}",
                        peer.raw()
                    );
                }
            }
            self.wave22c.game_events_sent += count;
            self.wave22c.game_event_packets_sent += 1;
        }
    }

    /// Client: applies an authoritative `GameEvents` packet and queues the
    /// Lua named events (`net_damage`, `net_death`, `net_item_picked`, `net_sound`,
    /// `net_anim_event`).
    ///
    /// Plan 66 G1 / plan 62 Q4: the replicated snapshot stream owns HP, flags and object
    /// existence; events are one-shot effects. Stale packets (older event-stream tick) and
    /// duplicate deliveries of the same event are dropped before any effect fires.
    fn handle_client_game_events(&mut self, packet: GameEventPacket) {
        self.wave22c.client_event_stats.packets += 1;
        if self.client_rep.is_stale_event_tick(packet.tick) {
            self.wave22c.client_event_stats.stale_packets += 1;
            log::debug!(
                "net: stale game events packet at tick {} ignored (event stream tick {})",
                packet.tick.raw(),
                self.client_rep
                    .event_stream_tick()
                    .map_or(0, |tick| tick.raw())
            );
            return;
        }
        let mut events_applied = 0u64;
        for (index, event) in packet.events.iter().enumerate() {
            match self
                .client_rep
                .note_event(packet.tick, index as u16, event)
            {
                replication::EventDisposition::Apply => {}
                replication::EventDisposition::Duplicate => {
                    self.wave22c.client_event_stats.duplicates += 1;
                    log::debug!(
                        "net: duplicate game event #{index} at tick {} ignored",
                        packet.tick.raw()
                    );
                    continue;
                }
                replication::EventDisposition::Stale => {
                    self.wave22c.client_event_stats.stale_packets += 1;
                    continue;
                }
            }
            match event {
                GameEvent::Damage {
                    target, amount, ..
                } => {
                    if self
                        .client_rep
                        .apply_event_damage(*target, *amount)
                        .is_some()
                    {
                        self.wave22c.client_event_stats.damage += 1;
                    } else {
                        self.wave22c.client_event_stats.unknown_target += 1;
                    }
                }
                GameEvent::Death { target, .. } => {
                    if self.client_rep.apply_event_death(*target) {
                        self.wave22c.client_event_stats.deaths += 1;
                    } else {
                        self.wave22c.client_event_stats.unknown_target += 1;
                    }
                }
                GameEvent::ItemPicked { item, .. } => {
                    let _ = self.client_rep.apply_event_pickup(*item);
                    self.wave22c.client_event_stats.picked += 1;
                }
                GameEvent::Sound { .. } => self.wave22c.client_event_stats.sounds += 1,
                GameEvent::AnimEvent { .. } => self.wave22c.client_event_stats.anims += 1,
            }
            self.wave22c.client_event_stats.events += 1;
            events_applied += 1;
            if let Some(shared) = &self.wave22c.net_shared {
                intents::ServerAuthority::publish_named_event(shared, event);
            }
        }
        log::debug!(
            "net: {} game event(s) at tick {} applied (damage {}, deaths {}, picked {})",
            events_applied,
            packet.tick.raw(),
            self.wave22c.client_event_stats.damage,
            self.wave22c.client_event_stats.deaths,
            self.wave22c.client_event_stats.picked
        );
    }

    /// Client: records an `IntentReject` received from the host and delivers
    /// `net_intent_rejected` to Lua.
    fn handle_client_intent_reject(&mut self, reject: IntentReject) {
        self.wave22c.client_event_stats.rejects += 1;
        self.wave22c.client_event_stats.last_reject_reason = Some(reject.reason.clone());
        log::warn!(
            "net: intent '{}' seq {} rejected by host: {} [{}]",
            reject.kind.name(),
            reject.seq,
            reject.reason,
            reject.code.name()
        );
        if let Some(shared) = &self.wave22c.net_shared {
            shared.push_named_event(
                "net_intent_rejected",
                vec![
                    ("seq", EventValue::Num(f64::from(reject.seq))),
                    ("peer", EventValue::Num(0.0)),
                    ("kind", EventValue::Str(reject.kind.name().to_owned())),
                    ("code", EventValue::Str(reject.code.name().to_owned())),
                    ("reason", EventValue::Str(reject.reason)),
                ],
            );
        }
    }

    /// Routes one incoming `Rpc` message (tag 9) into the Lua network bridge.
    fn handle_incoming_rpc(&mut self, sender: PeerId, call: RpcCall) {
        if self.role == NetRole::Host && !self.clients.iter().any(|c| c.peer == sender) {
            log::warn!(
                "net: rpc '{}' from non-joined peer {} dropped",
                call.name,
                sender.raw()
            );
            return;
        }
        if self.handle_living_world(sender, &call) || self.handle_order_rpc(sender, &call) { return; }
        if let Err(error) = validate_rpc_name(&call.name) {
            log::warn!(
                "net: rpc with invalid name from peer {} dropped: {error}",
                sender.raw()
            );
            return;
        }
        let args = match decode_rpc_payload(&call.args) {
            Ok(args) => args,
            Err(error) => {
                log::warn!(
                    "net: malformed rpc '{}' from peer {} dropped: {error}",
                    call.name,
                    sender.raw()
                );
                return;
            }
        };
        let values: Vec<NetRpcValue> = args
            .into_iter()
            .map(|value| match value {
                RpcValue::Str(text) => NetRpcValue::Str(text),
                RpcValue::Num(number) => NetRpcValue::Num(number),
                RpcValue::Bool(flag) => NetRpcValue::Bool(flag),
            })
            .collect();
        log::debug!(
            "net: rpc '{}' from peer {} queued for Lua ({} arg(s))",
            call.name,
            sender.raw(),
            values.len()
        );
        if let Some(shared) = &self.wave22c.net_shared {
            shared.push_incoming_rpc(sender.raw(), &call.name, values);
        }
    }

    /// Sends one queued Lua RPC call on the wire (client → server; server → one/all clients).
    fn send_net_rpc(&mut self, call: gwe_lua_api::NetOutgoingRpc) -> bool {
        let ok = self.try_send_rpc(&call);
        if let Some(shared) = &self.wave22c.net_shared {
            shared.note_rpc_sent(ok);
        }
        if !ok {
            log::warn!(
                "net: rpc '{}' (target {:?}) was not sent",
                call.name,
                call.target
            );
        }
        ok
    }

    fn try_send_rpc(&mut self, call: &gwe_lua_api::NetOutgoingRpc) -> bool {
        if validate_rpc_name(&call.name).is_err() {
            return false;
        }
        let values: Vec<RpcValue> = call
            .args
            .iter()
            .map(|arg| match arg {
                NetRpcValue::Str(text) => RpcValue::Str(text.clone()),
                NetRpcValue::Num(number) => RpcValue::Num(*number),
                NetRpcValue::Bool(flag) => RpcValue::Bool(*flag),
            })
            .collect();
        let args = match encode_rpc_payload(&values) {
            Ok(args) => args,
            Err(error) => {
                log::warn!("net: rpc '{}' payload rejected: {error}", call.name);
                return false;
            }
        };
        let message = NetMessage::Rpc(RpcCall {
            name: call.name.clone(),
            args,
        });
        match self.role {
            NetRole::Host => {
                let targets: Vec<PeerId> = match call.target {
                    Some(raw) => {
                        let peer = PeerId::new(raw);
                        if peer.is_client() && self.clients.iter().any(|c| c.peer == peer) {
                            vec![peer]
                        } else {
                            log::warn!("net: rpc '{}' to unknown peer {}", call.name, raw);
                            return false;
                        }
                    }
                    None => self.clients.iter().map(|c| c.peer).collect(),
                };
                if targets.is_empty() {
                    return false;
                }
                let mut sent = false;
                for peer in targets {
                    match self.send(peer, Channel::ReliableOrdered, &message) {
                        Ok(()) => sent = true,
                        Err(error) => log::debug!(
                            "net: rpc '{}' to peer {} failed: {error}",
                            call.name,
                            peer.raw()
                        ),
                    }
                }
                sent
            }
            NetRole::Client => {
                if !matches!(self.phase, Some(ClientPhase::Connected)) {
                    return false;
                }
                self.send(PeerId::SERVER, Channel::ReliableOrdered, &message)
                    .is_ok()
            }
        }
    }

    /// Pushes the session view (`is_server`/`is_client`/`local_peer`/`peers`) into the Lua
    /// bridge and sends RPC calls queued by Lua.
    fn sync_net_shared(&mut self) {
        let Some(shared) = self.wave22c.net_shared.clone() else {
            return;
        };
        let server = self.role == NetRole::Host;
        let connected = match self.role {
            NetRole::Host => true,
            NetRole::Client => matches!(self.phase, Some(ClientPhase::Connected)),
        };
        let local_peer = match self.role {
            NetRole::Host => Some(PeerId::SERVER.raw()),
            NetRole::Client => self
                .assigned_peer
                .or_else(|| self.transport.local_peer())
                .map(|peer| peer.raw()),
        };
        let mut peers: Vec<NetPeerInfo> = Vec::new();
        match self.role {
            NetRole::Host => {
                for client in &self.clients {
                    peers.push(NetPeerInfo {
                        id: client.peer.raw(),
                        name: client.name.clone(),
                        ping: self
                            .wave22c
                            .rtt_last_ms
                            .get(&client.peer)
                            .copied()
                            .unwrap_or(0.0),
                        rtt: self.rtt_ms.get(&client.peer).copied().unwrap_or(0.0),
                    });
                }
            }
            NetRole::Client => {
                if connected {
                    peers.push(NetPeerInfo {
                        id: PeerId::SERVER.raw(),
                        name: self
                            .host_name
                            .clone()
                            .unwrap_or_else(|| "server".to_owned()),
                        ping: self
                            .wave22c
                            .rtt_last_ms
                            .get(&PeerId::SERVER)
                            .copied()
                            .unwrap_or(0.0),
                        rtt: self
                            .rtt_ms
                            .get(&PeerId::SERVER)
                            .copied()
                            .unwrap_or(0.0),
                    });
                    let local = self.assigned_peer.or_else(|| self.transport.local_peer());
                    for peer in self.remote_players.peers() {
                        if peer == PeerId::SERVER || Some(peer) == local {
                            continue;
                        }
                        peers.push(NetPeerInfo {
                            id: peer.raw(),
                            name: format!("peer{}", peer.raw()),
                            ping: 0.0,
                            rtt: 0.0,
                        });
                    }
                }
            }
        }
        shared.set_session(server, connected, local_peer, peers);
        let outgoing = shared.take_outgoing();
        for call in outgoing {
            self.send_net_rpc(call);
        }
    }

    /// Client: resolves the target of a scripted intent: explicit ids are sent as-is; `None`
    /// picks the nearest replicated NPC (`item == false`) or item (`item == true`) to the
    /// local player's authoritative position.
    fn script_target(&self, explicit: Option<u32>, item: bool) -> Option<u32> {
        if let Some(id) = explicit {
            return Some(id);
        }
        let origin = self
            .predictor
            .as_ref()
            .and_then(|predictor| predictor.authoritative_position())
            .unwrap_or([0.0; 3]);
        let mut best: Option<(f32, u32)> = None;
        for (id, kind, state) in self.client_rep.objects() {
            let matches = if item {
                kind == replication::KIND_ITEM
            } else {
                kind == replication::KIND_NPC && state.flags & replication::FLAG_ALIVE != 0
            };
            if !matches {
                continue;
            }
            let dx = state.position[0] - origin[0];
            let dy = state.position[1] - origin[1];
            let dz = state.position[2] - origin[2];
            let d2 = dx * dx + dy * dy + dz * dz;
            if best.map_or(true, |(best_d2, _)| d2 < best_d2) {
                best = Some((d2, id));
            }
        }
        best.map(|(_, id)| id)
    }

    /// Client: runs the next `--net-script` step when its delay elapsed and the client is
    /// connected; `None` targets wait for a matching replicated object.
    fn run_intent_script(&mut self) {
        if self.role != NetRole::Client
            || self.closed
            || self.awaiting_intent_boundary()
            || self.wave22c.script.is_empty()
            || self.wave22c.script_index >= self.wave22c.script.len()
        {
            return;
        }
        if !matches!(self.phase, Some(ClientPhase::Connected)) {
            return;
        }
        let now = Instant::now();
        let delay_ms = self.wave22c.script[self.wave22c.script_index].delay_ms;
        let ready_at = *self
            .wave22c
            .script_ready_at
            .get_or_insert_with(|| now + Duration::from_millis(delay_ms));
        if now < ready_at {
            return;
        }
        let action = self.wave22c.script[self.wave22c.script_index].action.clone();
        let seq = players::seq_next(self.wave22c.sent_intent_seq.unwrap_or(0));
        let tick = Tick::new(u64::from(seq));
        let intent = match action {
            intents::ScriptAction::Reload => Intent::reload(seq, tick),
            intents::ScriptAction::Fire(target) => {
                let Some(id) = self.script_target(target, false) else {
                    log::debug!("net: script waiting for a replicated NPC to fire at");
                    return;
                };
                Intent::fire(seq, self.replicated_tick(), id, 0.0, 0.0)
            }
            intents::ScriptAction::Interact(target, context) => {
                let Some(id) = self.script_target(target, false) else {
                    log::debug!("net: script waiting for a replicated target to interact with");
                    return;
                };
                Intent::interact(seq, tick, id, context)
            }
            intents::ScriptAction::Use(target) => {
                let Some(id) = self.script_target(target, false) else {
                    log::debug!("net: script waiting for a replicated target to use");
                    return;
                };
                Intent::use_item(seq, tick, id)
            }
            intents::ScriptAction::Pickup(target) => {
                let Some(id) = self.script_target(target, true) else {
                    log::debug!("net: script waiting for a replicated item to pick up");
                    return;
                };
                Intent::pickup(seq, tick, id)
            }
        };
        let label = format!(
            "{} (target {}, context {})",
            intent.kind.name(),
            intent.target,
            intent.context.name()
        );
        match self.send_intent(intent) {
            Ok(()) => {
                self.wave22c.script_index += 1;
                let next = self.wave22c.script_index;
                self.wave22c.script_ready_at = self
                    .wave22c
                    .script
                    .get(next)
                    .map(|step| now + Duration::from_millis(step.delay_ms));
                log::info!(
                    "net: script sent intent seq {seq}: {label} [{}/{}]",
                    self.wave22c.script_index,
                    self.wave22c.script.len()
                );
                if self.wave22c.script_index >= self.wave22c.script.len() {
                    log::info!(
                        "net: script finished ({} step(s) sent)",
                        self.wave22c.script.len()
                    );
                }
            }
            Err(error) => {
                log::warn!("net: script intent '{label}' failed: {error}");
                self.wave22c.script_index += 1;
                let next = self.wave22c.script_index;
                self.wave22c.script_ready_at = self
                    .wave22c
                    .script
                    .get(next)
                    .map(|step| now + Duration::from_millis(step.delay_ms));
            }
        }
    }

    /// One-line 22C activity summary for the periodic status line (only when something
    /// happened: intents, gameplay events, RPC or script steps).
    fn activity_status(&self) -> Option<String> {
        let rpc = self
            .wave22c
            .net_shared
            .as_ref()
            .map(|shared| shared.stats())
            .unwrap_or_default();
        match self.role {
            NetRole::Host => {
                let stats = self.wave22c.authority.stats();
                let script = (!self.wave22c.script.is_empty()) as usize;
                let _ = script;
                if stats.received == 0
                    && self.wave22c.game_event_packets_sent == 0
                    && rpc.rpc_recv == 0
                    && rpc.rpc_sent_wire == 0
                {
                    return None;
                }
                let rejected: Vec<String> = stats
                    .rejected_by
                    .iter()
                    .map(|(code, count)| format!("{code}={count}"))
                    .collect();
                let items = self.wave22c.authority.items();
                let taken = items.items().iter().filter(|i| i.taken_by.is_some()).count();
                Some(format!(
                    "net: intents recv {} accepted {} rejected {} [{}] | fire {} reload {} interact {} use {} pickup {} | damage {:.1} kills {} | events tx {} in {} packet(s) | items {} (taken {}) | rpc tx {} rx {}",
                    stats.received,
                    stats.accepted,
                    stats.rejected,
                    rejected.join(" "),
                    stats.fire,
                    stats.reload,
                    stats.interact,
                    stats.use_item,
                    stats.pickup,
                    stats.damage,
                    stats.kills,
                    self.wave22c.game_events_sent,
                    self.wave22c.game_event_packets_sent,
                    items.items().len(),
                    taken,
                    rpc.rpc_sent_wire,
                    rpc.rpc_recv
                ))
            }
            NetRole::Client => {
                let stats = self.wave22c.client_event_stats.clone();
                if stats.packets == 0
                    && stats.rejects == 0
                    && rpc.rpc_recv == 0
                    && rpc.rpc_sent_wire == 0
                    && self.wave22c.script.is_empty()
                {
                    return None;
                }
                Some(format!(
                    "net: events rx {} packet(s) {} event(s) [damage {} death {} pickup {} sound {} anim {} unknown {}] | rejects {} | rpc tx {} rx {} | script {}/{}",
                    stats.packets,
                    stats.events,
                    stats.damage,
                    stats.deaths,
                    stats.picked,
                    stats.sounds,
                    stats.anims,
                    stats.unknown_target,
                    stats.rejects,
                    rpc.rpc_sent_wire,
                    rpc.rpc_recv,
                    self.wave22c.script_index,
                    self.wave22c.script.len()
                ))
            }
        }
    }
}
impl Drop for NetSession {
    fn drop(&mut self) {
        self.shutdown();
    }
}

// ---------------------------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    mod order_loopback;
    mod order_large;
    use super::*;

    pub(super) fn test_identity(name: &str) -> LevelIdentity {
        LevelIdentity {
            name: name.to_owned(),
            configs_hash: 0x1111_2222_3333_4444,
            geom_hash: 0x5555_6666_7777_8888,
            cform_hash: 0x9999_aaaa_bbbb_cccc,
            manifest_version: gwe_configs::manifest::MANIFEST_VERSION,
            manifest_hash: 0xdddd_eeee_ffff_0001,
        }
    }

    /// Builds the `--connect` target of a host bound to an ephemeral port (`0.0.0.0:<port>`).
    pub(super) fn loopback_addr(host: &NetSession) -> String {
        let addr = host.local_addr().expect("host local address");
        addr.replace("0.0.0.0", "127.0.0.1")
    }

    /// Polls both sessions until `done` returns `true` (or ~1 s timeout).
    pub(super) fn pump(
        host: &mut NetSession,
        client: &mut NetSession,
        mut done: impl FnMut(&NetSession, &NetSession) -> bool,
    ) -> bool {
        for _ in 0..1000 {
            host.poll();
            client.poll();
            if done(host, client) {
                return true;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        false
    }

    fn temp_root(tag: &str) -> std::path::PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let root = std::env::temp_dir().join(format!(
            "gwe-net-app-{tag}-{}-{nanos}",
            std::process::id(),
        ));
        let _ = std::fs::remove_dir_all(&root);
        root
    }

    // ---- hashing / fingerprint ------------------------------------------------------

    #[test]
    fn fnv1a64_matches_reference_vectors() {
        assert_eq!(fnv1a64(b""), 0xcbf2_9ce4_8422_2325);
        assert_eq!(fnv1a64(b"a"), 0xaf63_dc4c_8601_ec8c);
        assert_eq!(fnv1a64(b"foobar"), 0x8594_4171_f739_67e8);
        // Streaming updates give the same result as one shot.
        let mut hasher = Fnv1a64::new();
        hasher.update(b"foo");
        hasher.update(b"bar");
        assert_eq!(hasher.finish(), fnv1a64(b"foobar"));
    }

    #[test]
    fn level_fingerprint_is_deterministic_and_reports_missing_files() {
        let root = temp_root("fingerprint");
        let root_str = root.to_string_lossy().to_string();
        let level_dir = root.join("gamedata/levels/testlvl");
        std::fs::create_dir_all(&level_dir).unwrap();
        std::fs::create_dir_all(root.join("gamedata/configs")).unwrap();
        std::fs::write(level_dir.join("level.geom"), b"geom-bytes").unwrap();
        std::fs::write(level_dir.join("level.cform"), b"cform-bytes").unwrap();
        std::fs::write(level_dir.join("level.ltx"), b"[level]\nname = testlvl\n").unwrap();
        std::fs::write(
            root.join("gamedata/configs/system.ltx"),
            b"[system]\nversion = 1\n",
        )
        .unwrap();

        let first = level_fingerprint(&root_str, "testlvl").expect("fingerprint");
        let second = level_fingerprint(&root_str, "testlvl").expect("fingerprint again");
        assert_eq!(first, second, "same files -> same (name, hash)");
        assert_eq!(first.0, "testlvl");
        let identity = level_identity(&root_str, "testlvl").expect("identity");
        assert_eq!(identity.name, "testlvl");
        assert_eq!(first.1, identity.combined_hash());
        assert_eq!(identity.fingerprint().level, "testlvl");
        assert!(identity.geom_hash != 0 && identity.cform_hash != 0 && identity.configs_hash != 0);

        // A changed file changes only its hash and the combined hash.
        std::fs::write(level_dir.join("level.geom"), b"geom-bytes-v2").unwrap();
        let changed = level_identity(&root_str, "testlvl").expect("changed identity");
        assert_ne!(changed.geom_hash, identity.geom_hash);
        assert_eq!(changed.cform_hash, identity.cform_hash);
        assert_eq!(changed.configs_hash, identity.configs_hash);
        assert_ne!(changed.combined_hash(), identity.combined_hash());
        std::fs::write(level_dir.join("level.cform"), b"cform-bytes-v2").unwrap();
        std::fs::write(
            root.join("gamedata/configs/system.ltx"),
            b"[system]\nversion = 2\n",
        )
        .unwrap();
        let changed2 = level_identity(&root_str, "testlvl").expect("changed2 identity");
        assert_ne!(changed2.cform_hash, changed.cform_hash);
        assert_ne!(changed2.configs_hash, changed.configs_hash);

        // Missing / invalid levels and configs fail with the full path or level name.
        let err = level_fingerprint(&root_str, "missing").unwrap_err();
        assert!(err.contains("level.geom"), "{err}");
        assert!(err.contains("missing"), "{err}");
        let err = level_fingerprint(&root_str, "../escape").unwrap_err();
        assert!(err.contains("invalid level name"), "{err}");
        assert!(level_fingerprint(&root_str, "").is_err());
        std::fs::remove_file(level_dir.join("level.cform")).unwrap();
        let err = level_fingerprint(&root_str, "testlvl").unwrap_err();
        assert!(err.contains("level.cform"), "{err}");
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn both_root_forms_and_separator_or_case_variants_give_the_same_fingerprints() {
        // Installation root with `<root>/gamedata/...` plus a second tree whose
        // data directory is literally named `GameData` (mixed case).
        let root = map_root("o2-forms");
        let root_str = root.to_string_lossy().to_string();
        let nested = format!("{root_str}/gamedata");
        let nested_backslash = format!("{root_str}\\gamedata\\");
        let trailing = format!("{root_str}/gamedata/");
        let mixed_root = temp_root("o2-mixed");
        let data = mixed_root.join("GameData");
        for level in ["map1"] {
            let level_dir = data.join("levels").join(level);
            std::fs::create_dir_all(&level_dir).unwrap();
            std::fs::write(level_dir.join("level.geom"), format!("geom-{level}")).unwrap();
            std::fs::write(level_dir.join("level.cform"), format!("cform-{level}")).unwrap();
            std::fs::write(level_dir.join("level.ltx"), format!("[level]\nname = {level}\n"))
                .unwrap();
            std::fs::write(level_dir.join("level.ai"), b"ai-graph").unwrap();
            std::fs::write(level_dir.join("level.spawn"), b"spawn-table").unwrap();
            std::fs::write(level_dir.join("level.game"), b"game-table").unwrap();
        }
        std::fs::create_dir_all(data.join("configs")).unwrap();
        std::fs::create_dir_all(data.join("spawns")).unwrap();
        std::fs::write(data.join("configs/system.ltx"), b"[system]\n").unwrap();
        std::fs::write(data.join("spawns/all.spawn"), b"all-spawn").unwrap();
        let mixed_root_str = mixed_root.to_string_lossy().to_string();
        let mixed_form = format!("{mixed_root_str}/GameData");

        let expected_identity = level_identity(&root_str, "map1").expect("install root identity");
        let expected_profile = world_data_profile(&root_str, "map1").expect("install root profile");
        assert_eq!(
            expected_profile.ai_bytes, 8,
            "the profile must read the level files, not treat the gamedata path as missing"
        );
        for form in [
            root_str.as_str(),
            nested.as_str(),
            nested_backslash.as_str(),
            trailing.as_str(),
        ] {
            assert_eq!(
                level_identity(form, "map1").expect("level identity"),
                expected_identity,
                "level identity differs for root form {form}"
            );
            assert_eq!(
                world_data_profile(form, "map1").expect("world profile"),
                expected_profile,
                "world profile differs for root form {form}"
            );
            let map = session_map(form, &WorldMap::ready("map1")).expect("session map");
            assert_eq!(map.identity(), &expected_identity, "session identity for {form}");
            assert_eq!(map.profile(), &expected_profile, "session profile for {form}");
        }
        // Mixed-case `GameData`: the typed root detects it case-insensitively
        // and both the install root and the data directory agree.
        let mixed_identity = level_identity(&mixed_form, "map1").expect("mixed gamedata identity");
        assert_eq!(
            level_identity(&mixed_root_str, "map1").expect("mixed install identity"),
            mixed_identity
        );
        assert_eq!(
            world_data_profile(&mixed_form, "map1").expect("mixed gamedata profile"),
            world_data_profile(&mixed_root_str, "map1").expect("mixed install profile")
        );
        // A bad root still reports the rejected path instead of silently using
        // the parent directory.
        let missing = format!("{root_str}/gamedata/nope");
        let err = level_identity(&missing, "map1").unwrap_err();
        assert!(err.contains("level.geom"), "{err}");
        std::fs::remove_dir_all(&root).unwrap();
        std::fs::remove_dir_all(&mixed_root).unwrap();
    }

    // ---- world readiness / map identity gate (plan 64 W1) --------------------------

    /// Minimal level tree for the map gate: the three identity files, the
    /// world profile files and `map2` as a second complete level.
    pub(super) fn map_root(tag: &str) -> std::path::PathBuf {
        let root = temp_root(tag);
        for level in ["map1", "map2"] {
            let level_dir = root.join("gamedata/levels").join(level);
            std::fs::create_dir_all(&level_dir).unwrap();
            std::fs::write(level_dir.join("level.geom"), format!("geom-{level}")).unwrap();
            std::fs::write(level_dir.join("level.cform"), format!("cform-{level}")).unwrap();
            std::fs::write(level_dir.join("level.ltx"), format!("[level]\nname = {level}\n"))
                .unwrap();
            std::fs::write(level_dir.join("level.ai"), b"ai-graph").unwrap();
            std::fs::write(level_dir.join("level.spawn"), b"spawn-table").unwrap();
            std::fs::write(level_dir.join("level.game"), b"game-table").unwrap();
        }
        std::fs::create_dir_all(root.join("gamedata/configs")).unwrap();
        std::fs::create_dir_all(root.join("gamedata/spawns")).unwrap();
        std::fs::write(root.join("gamedata/configs/system.ltx"), b"[system]\n").unwrap();
        std::fs::write(root.join("gamedata/spawns/all.spawn"), b"all-spawn").unwrap();
        root
    }

    #[test]
    fn session_map_refuses_an_unloaded_world_and_profiles_the_loaded_one() {
        let root = map_root("w1-unloaded");
        let root_str = root.to_string_lossy().to_string();

        // No loaded world: no map is produced, the reason is reported.
        let err = session_map(
            &root_str,
            &WorldMap::not_loaded("level load failed: parse level.geom"),
        )
        .expect_err("an unloaded world must be refused");
        assert!(err.contains("game world is not loaded"), "{err}");
        assert!(err.contains("parse level.geom"), "{err}");
        let identity = level_identity(&root_str, "map1").expect("identity");
        assert!(!WorldMap::not_loaded("level not loaded").is_playable());
        let err = validate_map_identity(
            &root_str,
            &WorldMap::not_loaded("level not loaded"),
            &identity,
        )
        .expect_err("an unloaded world must be refused");
        assert!(err.contains("game world is not loaded"), "{err}");

        // A loaded level: identity + data profile of the same snapshot.
        let map = session_map(&root_str, &WorldMap::ready("map1")).expect("map");
        assert_eq!(map.identity(), &identity);
        assert!(!map.test_scene());
        let profile = *map.profile();
        assert_eq!(profile.profile_version, LEVEL_PROFILE_VERSION);
        assert_eq!((profile.ai_bytes, profile.spawn_bytes), (8, 11));
        assert_eq!((profile.game_bytes, profile.all_spawn_bytes), (10, 9));
        assert!(
            profile.ai_hash != 0
                && profile.spawn_hash != 0
                && profile.game_hash != 0
                && profile.all_spawn_hash != 0
        );
        assert!(map.summary_line().contains("profile v2"), "{}", map.summary_line());

        // The data profile is part of the map: a changed `level.ai` changes it
        // without touching the v1 handshake identity.
        std::fs::write(root.join("gamedata/levels/map1/level.ai"), b"ai-graph-v2").unwrap();
        let changed = session_map(&root_str, &WorldMap::ready("map1")).expect("map again");
        assert_eq!(changed.identity(), map.identity());
        assert_ne!(changed.network_identity(), map.network_identity());
        assert_ne!(changed.profile(), &profile);
        assert_ne!(changed.profile().ai_hash, profile.ai_hash);
        assert_eq!(changed.profile().spawn_hash, profile.spawn_hash);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn map_identity_mismatch_names_the_world_or_the_changed_file() {
        let root = map_root("w1-mismatch");
        let root_str = root.to_string_lossy().to_string();
        let map1 = session_map(&root_str, &WorldMap::ready("map1")).expect("map1");

        // The identity is for another level than the loaded world.
        let err = validate_map_identity(&root_str, &WorldMap::ready("map2"), map1.identity())
            .expect_err("another level must be refused");
        assert!(err.contains("map identity mismatch"), "{err}");
        assert!(err.contains("'map2'"), "{err}");
        assert!(err.contains("'map1'"), "{err}");

        // A loaded level must never publish the diagnostic test-scene identity.
        let err =
            validate_map_identity(&root_str, &WorldMap::ready("map1"), &LevelIdentity::test_scene())
                .expect_err("test-scene identity on a loaded level");
        assert!(err.contains("test-scene identity"), "{err}");

        // The test-scene viewer only accepts its constant identity.
        let err = validate_map_identity(&root_str, &WorldMap::test_scene(), map1.identity())
            .expect_err("a real identity on the test-scene viewer");
        assert!(err.contains("test-scene"), "{err}");
        let scene = session_map(&root_str, &WorldMap::test_scene()).expect("test scene map");
        assert!(scene.test_scene());
        assert_eq!(scene.identity(), &LevelIdentity::test_scene());
        assert_eq!(scene.profile(), &WorldDataProfile::empty());

        // The same identity validates against its world and carries the profile.
        let validated =
            validate_map_identity(&root_str, &WorldMap::ready("map1"), map1.identity())
                .expect("validated map");
        assert_eq!(&validated, &map1);

        // A map that changed between the identity hash and the session start
        // is a mismatch naming the file.
        std::fs::write(root.join("gamedata/levels/map1/level.geom"), b"geom-changed").unwrap();
        let err = validate_map_identity(&root_str, &WorldMap::ready("map1"), map1.identity())
            .expect_err("a changed geom must be refused");
        assert!(err.contains("map identity mismatch"), "{err}");
        assert!(err.contains("level.geom"), "{err}");
        std::fs::write(root.join("gamedata/levels/map1/level.cform"), b"cform-changed").unwrap();
        std::fs::write(root.join("gamedata/configs/system.ltx"), b"[system]\nv = 2\n").unwrap();
        let err = validate_map_identity(&root_str, &WorldMap::ready("map1"), map1.identity())
            .expect_err("changed cform/configs must be refused");
        assert!(err.contains("level.cform"), "{err}");
        assert!(err.contains("system.ltx"), "{err}");
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// Plan 95 N3: the identity and the world data profile include the
    /// effective game definitions manifest, so editing only
    /// `configs/weapons/alt.ltx` changes them (the review reproduction), while
    /// a comment or translation edit does not.
    #[test]
    fn config_weapons_alt_ltx_changes_the_map_identity_and_profile() {
        let root = map_root("n3-manifest");
        let root_str = root.to_string_lossy().to_string();
        std::fs::write(
            root.join("gamedata/configs/system.ltx"),
            b"#include \"weapons\\*.ltx\"\n[system]\nversion = 1\n",
        )
        .unwrap();
        std::fs::create_dir_all(root.join("gamedata/configs/weapons")).unwrap();
        std::fs::write(
            root.join("gamedata/configs/weapons/alt.ltx"),
            b"[unlisted]\nclass = WP_SCOPE\n",
        )
        .unwrap();

        let identity = level_identity(&root_str, "map1").expect("identity");
        let profile = world_data_profile(&root_str, "map1").expect("profile");
        let map = session_map(&root_str, &WorldMap::ready("map1")).expect("map");
        assert_eq!(
            identity.manifest_version,
            gwe_configs::manifest::MANIFEST_VERSION
        );
        assert_ne!(identity.manifest_hash, 0);
        assert_eq!(profile.manifest_version, identity.manifest_version);
        assert_eq!(profile.manifest_hash, identity.manifest_hash);
        assert_eq!(map.identity(), &identity);
        assert_eq!(map.profile(), &profile);
        profile.validate_version().expect("profile version supported");

        // Comment or translation edit: same definitions, same identity/profile.
        std::fs::write(
            root.join("gamedata/configs/weapons/alt.ltx"),
            b"; a comment\n[unlisted]\nclass = \"WP_SCOPE\" // note\n",
        )
        .unwrap();
        std::fs::create_dir_all(root.join("gamedata/configs/text/rus")).unwrap();
        std::fs::write(
            root.join("gamedata/configs/text/rus/st_items.xml"),
            "<string id=\"st_x\">Old</string>",
        )
        .unwrap();
        assert_eq!(level_identity(&root_str, "map1").expect("identity"), identity);
        assert_eq!(world_data_profile(&root_str, "map1").expect("profile"), profile);
        assert!(
            validate_map_identity(&root_str, &WorldMap::ready("map1"), &identity).is_ok(),
            "a comment/translation edit must not invalidate the session identity"
        );

        // Review 95 N3 reproduction: only `alt.ltx` changes the class.
        std::fs::write(
            root.join("gamedata/configs/weapons/alt.ltx"),
            b"[unlisted]\nclass = II_FOOD\n",
        )
        .unwrap();
        let changed = level_identity(&root_str, "map1").expect("changed identity");
        let changed_profile = world_data_profile(&root_str, "map1").expect("changed profile");
        assert_ne!(changed.configs_hash, identity.configs_hash);
        assert_ne!(changed.manifest_hash, identity.manifest_hash);
        assert_ne!(changed_profile.manifest_hash, profile.manifest_hash);
        assert_ne!(changed_profile.combined_hash(), profile.combined_hash());
        assert_eq!(changed.geom_hash, identity.geom_hash);
        assert_eq!(changed_profile.ai_hash, profile.ai_hash);
        // The stale identity is refused with the changed input named.
        let err = validate_map_identity(&root_str, &WorldMap::ready("map1"), &identity)
            .expect_err("a changed config class must refuse the old identity");
        assert!(err.contains("map identity mismatch"), "{err}");
        assert!(err.contains("game definitions manifest"), "{err}");
        assert!(err.contains("system.ltx"), "{err}");
        // Different profile / manifest versions are refused explicitly.
        let mut wrong = profile;
        wrong.manifest_version += 1;
        let err = wrong.validate_version().expect_err("manifest version");
        assert!(err.contains("manifest version"), "{err}");
        let mut old_profile = profile;
        old_profile.profile_version = 1;
        let err = old_profile.validate_version().expect_err("profile version");
        assert!(err.contains("profile version 1"), "{err}");
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn travel_survives_wan_and_revokes_votes_on_departure() {
        let root = map_root("travel-wan");
        let map = session_map(&root.to_string_lossy(), &WorldMap::ready("map1")).unwrap();
        let wan = |seed| TransportConfig::new()
            .with_timeouts(100, 250, 10_000)
            .with_faults(gwe_net_udp::LinkFaults::new()
                .with_loss(0.15)
                .with_delay(25, 65)
                .with_duplicate(0.10)
                .with_seed(seed));
        let mut host = NetSession::host_with_transport(
            0, 4, "Host", map.identity.clone(), Default::default(), wan(1401),
        ).unwrap();
        let mut client = NetSession::client_with_transport(
            &loopback_addr(&host), "Client", map.identity.clone(), Default::default(), wan(1402),
        ).unwrap();
        let wait = |h: &mut NetSession, c: &mut NetSession, done: fn(&NetSession, &NetSession)->bool| {
            let start = Instant::now();
            while !done(h, c) {
                assert!(start.elapsed() < Duration::from_secs(10));
                h.poll();
                c.poll();
                std::thread::sleep(Duration::from_millis(2));
            }
        };
        wait(&mut host, &mut client, |h,c| h.joined_count()==1 && c.is_connected());
        for gate in 1..=2 {
            host.travel_begin("map1", gate).unwrap();
            host.travel_ready(map.clone()).unwrap();
            wait(&mut host, &mut client, |_,c| c.travel_target().is_some());
            assert_eq!(client.travel_target(), Some(("map1",gate)));
            client.travel_ready(map.clone()).unwrap();
            wait(&mut host, &mut client, |h,_| h.travel_committed());
            if gate == 1 {
                host.travel_finish(None).unwrap();
                wait(&mut host, &mut client, |_,c| c.travel_committed());
                client.travel_finish(None).unwrap();
            } else {
                // Simulate departure between the unanimous vote and installation.
                host.clients.clear();
                host.travel_poll();
                assert!(host.travel_target().is_none());
                assert!(host.travel_finish(None).is_err());
            }
        }
        client.shutdown();
        host.shutdown();
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn travel_barrier_requires_matching_maps_and_resets_epoch() {
        let root = map_root("travel-gate");
        let map = session_map(&root.to_string_lossy(), &WorldMap::ready("map1")).unwrap();
        let mut host = NetSession::host_map(0, 4, "Host", map.clone()).unwrap();
        let mut client = NetSession::client_map(&loopback_addr(&host), "Client", map.clone()).unwrap();
        assert!(pump(&mut host,&mut client,|h,c|h.joined_count()==1 && c.is_connected()));
        use crate::player::{PlayerInput, PlayerSystem};
        use gwe_physics::PhysicsWorld;
        let mut scene = flat_session_players();
        let config = *scene.config();
        let mut local = PlayerSystem::new_shared(
            scene.world_mut(),
            config,
            gwe_render::ViewFocus { center: glam::Vec3::new(0.0, 1.2, 0.0), radius: 3.0 },
            gwe_assets_xray::FoliageField::empty(),
            WaterField::default(),
        ).unwrap();
        let tick_collision = |client: &mut NetSession, local: &mut PlayerSystem, scene: &mut players::ServerPlayers| {
            client.step_local_player(&PlayerInput::default(), 0.0, true, local, Some(scene.world_mut())).unwrap();
            scene.world().stats().characters
        };
        let mut remote = floor_state(PeerId::SERVER, [0.0, 0.02, -2.0]);
        remote.flags |= players::PLAYER_FLAG_ALIVE;
        client.handle_client_player_states(
            PlayerStatesPacket::new(Tick::new(1), vec![remote]),
            Instant::now(),
        );
        assert_eq!(tick_collision(&mut client, &mut local, &mut scene), 2);

        host.travel_begin("map1",8).unwrap();
        assert!(pump(&mut host,&mut client,|_,c|c.travel_target()==Some(("map1",8))));
        assert_eq!(tick_collision(&mut client, &mut local, &mut scene), 1);
        let mut wrong=map.clone();
        wrong.identity.configs_hash ^= 1;
        client.travel_ready(wrong).unwrap();
        host.travel_ready(map.clone()).unwrap();
        assert!(pump(&mut host,&mut client,|h,c|h.travel_target().is_none() && c.travel_target().is_none()));
        assert_eq!(tick_collision(&mut client, &mut local, &mut scene), 2);
        host.travel_begin("map1",9).unwrap();
        host.travel_ready(map.clone()).unwrap();
        assert!(!host.travel_committed());
        assert!(pump(&mut host,&mut client,|_,c|c.travel_target()==Some(("map1",9))));
        client.travel_ready(map.clone()).unwrap();
        assert!(pump(&mut host,&mut client,|h,_|h.travel_committed()));
        assert!(!client.travel_committed());
        // A failed host installation still leaves both worlds intact.
        host.travel_abort();
        assert!(pump(&mut host,&mut client,|_,c|c.travel_target().is_none()));
        host.travel_begin("map1",10).unwrap();
        assert!(pump(&mut host,&mut client,|_,c|c.travel_target()==Some(("map1",10))));
        client.travel_ready(map.clone()).unwrap();
        host.travel_ready(map).unwrap();
        assert!(pump(&mut host,&mut client,|h,_|h.travel_committed()));
        host.travel_finish(None).unwrap();
        assert!(pump(&mut host,&mut client,|_,c|c.travel_committed()));
        client.travel_finish(None).unwrap();
        assert_eq!(tick_collision(&mut client, &mut local, &mut scene), 1);
        let peer=host.joined_peers()[0];
        let wire=host.travel_bytes(peer,vec![1,2]);
        assert!(client.travel_input(PeerId::SERVER,Channel::Unreliable,&[1,2]).is_none());
        assert_eq!(client.travel_input(PeerId::SERVER,Channel::Unreliable,&wire),Some(&[1,2][..]));
        client.shutdown();
        host.shutdown();
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn host_and_client_publish_the_validated_map() {
        let root = map_root("w1-session");
        let root_str = root.to_string_lossy().to_string();
        let map = session_map(&root_str, &WorldMap::ready("map1")).expect("map");

        let mut host = NetSession::host_map(0, 4, "Host", map.clone()).expect("host map");
        assert_eq!(host.map().map(SessionMap::identity), Some(map.identity()));
        assert_eq!(host.identity(), map.identity());
        // The v1 handshake fingerprint is the same identity as before the gate.
        assert_eq!(
            host.identity().fingerprint(),
            level_identity(&root_str, "map1").unwrap().fingerprint()
        );
        let addr = loopback_addr(&host);
        let mut client = NetSession::client_map(&addr, "Client", map.clone()).expect("client map");
        assert_eq!(client.map().map(SessionMap::test_scene), Some(false));
        let joined = pump(&mut host, &mut client, |host, client| {
            host.joined_count() == 1 && client.is_connected()
        });
        assert!(joined, "the handshake with the validated map must complete");
        assert_eq!(host.joined_names(), vec!["Client".to_owned()]);
        let mut changed_profile = map.clone();
        changed_profile.profile.spawn_hash ^= 1;
        let mut incompatible = NetSession::client_map(&addr, "WrongWorld", changed_profile).unwrap();
        assert!(pump(&mut host, &mut incompatible, |_, c| c.fatal().is_some()));
        assert_eq!(host.joined_count(), 1);
        host.shutdown();
        client.shutdown();

        // A configuration whose identity disagrees with the validated map is
        // refused before any socket is bound.
        let mut changed = map.identity().clone();
        changed.geom_hash ^= 1;
        let err = match NetSession::start_with_map(
            NetConfig {
                role: NetRole::Host,
                connect: None,
                port: 0,
                max_clients: 4,
                name: "Host".to_owned(),
                identity: changed,
            },
            map.clone(),
        ) {
            Ok(_) => panic!("a mismatching identity must be refused"),
            Err(err) => err,
        };
        assert!(err.contains("map identity mismatch"), "{err}");

        // The diagnostic viewer publishes the constant test-scene map.
        let scene = session_map(&root_str, &WorldMap::test_scene()).expect("test scene map");
        let mut viewer = NetSession::host_map(0, 2, "Viewer", scene).expect("test-scene host");
        assert_eq!(
            viewer.map().map(SessionMap::identity),
            Some(&LevelIdentity::test_scene())
        );
        viewer.shutdown();
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn test_scene_identity_is_constant_and_matches_itself() {
        let a = LevelIdentity::test_scene();
        let b = LevelIdentity::test_scene();
        assert_eq!(a, b);
        assert_eq!(a.name, TEST_SCENE_LEVEL);
        let hello = ClientHello {
            protocol: PROTOCOL_VERSION,
            level: a.name.clone(),
            configs_hash: a.configs_hash,
            geom_hash: a.geom_hash,
            cform_hash: a.cform_hash,
            name: "Client".to_owned(),
        };
        assert_eq!(hello.check_against(PROTOCOL_VERSION, &a.fingerprint()), Ok(()));
        let factory = test_identity("factory");
        let reject = hello
            .check_against(PROTOCOL_VERSION, &factory.fingerprint())
            .unwrap_err();
        assert_eq!(reject.code, RejectCode::LevelMismatch);
        assert!(reject.reason.contains("test_scene"), "{}", reject.reason);
        assert!(reject.reason.contains("factory"), "{}", reject.reason);
    }

    // ---- handshake messages ---------------------------------------------------------

    #[test]
    fn handshake_messages_roundtrip_and_validate_protocol_level_and_hashes() {
        let identity = test_identity("factory");
        let hello = ClientHello {
            protocol: PROTOCOL_VERSION,
            level: identity.name.clone(),
            configs_hash: identity.configs_hash,
            geom_hash: identity.geom_hash,
            cform_hash: identity.cform_hash,
            name: "Client".to_owned(),
        };
        let message = NetMessage::ClientHello(hello.clone());
        let bytes = message.encode_envelope();
        assert_eq!(NetMessage::decode_envelope(&bytes).unwrap(), message);
        assert_eq!(
            hello.check_against(PROTOCOL_VERSION, &identity.fingerprint()),
            Ok(())
        );

        // Protocol mismatch.
        let reject = hello
            .check_against(PROTOCOL_VERSION + 1, &identity.fingerprint())
            .unwrap_err();
        assert_eq!(reject.code, RejectCode::ProtocolVersion);
        assert!(reject.reason.contains("protocol mismatch"), "{}", reject.reason);

        // Level name mismatch.
        let reject = hello
            .check_against(PROTOCOL_VERSION, &test_identity("labx8").fingerprint())
            .unwrap_err();
        assert_eq!(reject.code, RejectCode::LevelMismatch);
        assert_eq!(
            reject.reason,
            "level mismatch: client 'factory', server 'labx8'"
        );

        // Configs / geom / cform hash mismatch.
        let mut changed = identity.clone();
        changed.configs_hash ^= 1;
        assert_eq!(
            hello
                .check_against(PROTOCOL_VERSION, &changed.fingerprint())
                .unwrap_err()
                .code,
            RejectCode::ConfigsMismatch
        );
        let mut changed = identity.clone();
        changed.geom_hash ^= 1;
        let reject = hello
            .check_against(PROTOCOL_VERSION, &changed.fingerprint())
            .unwrap_err();
        assert_eq!(reject.code, RejectCode::GeomMismatch);
        assert!(reject.reason.contains("level.geom hash mismatch"), "{}", reject.reason);
        let mut changed = identity.clone();
        changed.cform_hash ^= 1;
        assert_eq!(
            hello
                .check_against(PROTOCOL_VERSION, &changed.fingerprint())
                .unwrap_err()
                .code,
            RejectCode::CformMismatch
        );

        // ServerWelcome / ServerReject / Ping / Pong / Disconnect roundtrip.
        let welcome = NetMessage::ServerWelcome(ServerWelcome {
            protocol: PROTOCOL_VERSION,
            peer: PeerId::new(3),
            tick: Tick::new(42),
            max_clients: 8,
            server_name: "Host".to_owned(),
        });
        assert_eq!(
            NetMessage::decode_envelope(&welcome.encode_envelope()).unwrap(),
            welcome
        );
        let reject = ServerReject::new(RejectCode::LevelMismatch, "level mismatch".to_owned());
        let message = NetMessage::ServerReject(reject.clone());
        assert_eq!(
            NetMessage::decode_envelope(&message.encode_envelope()).unwrap(),
            message
        );
        for message in [
            NetMessage::Ping(Ping { tick: Tick::new(7) }),
            NetMessage::Pong(Pong { tick: Tick::new(7) }),
            NetMessage::Disconnect(Disconnect {
                reason: "bye".to_owned(),
            }),
        ] {
            assert_eq!(
                NetMessage::decode_envelope(&message.encode_envelope()).unwrap(),
                message
            );
        }
    }

    #[test]
    fn names_are_validated_and_sanitised() {
        assert_eq!(validate_name("  Host  ").unwrap(), "Host");
        assert_eq!(validate_name("Клиент 1").unwrap(), "Клиент 1");
        assert_eq!(validate_name(&"a".repeat(MAX_NAME_CHARS)).unwrap(), "a".repeat(MAX_NAME_CHARS));
        assert!(validate_name("").is_err());
        assert!(validate_name("   ").is_err());
        assert!(validate_name("a\nb").is_err());
        assert!(validate_name("a\tb").is_err());
        assert!(validate_name("\u{7}b").is_err());
        let long = "a".repeat(MAX_NAME_CHARS + 1);
        let err = validate_name(&long).unwrap_err();
        assert!(err.contains("too long"), "{err}");
        assert_eq!(display_name("Client\n"), "Client");
        assert_eq!(display_name("  \u{1}  "), DEFAULT_NAME);
        assert_eq!(display_name(&"b".repeat(100)).chars().count(), MAX_NAME_CHARS);
    }

    // ---- loopback integration -------------------------------------------------------

    #[test]
    fn generation_restore_failure_precedes_udp_bind_and_listening() {
        let occupied = std::net::UdpSocket::bind("0.0.0.0:0").unwrap();
        let cfg = NetConfig {
            role: NetRole::Host, connect: None,
            port: occupied.local_addr().unwrap().port(), max_clients: 2,
            name: "restore".into(), identity: test_identity("factory"),
        };
        let result = NetSession::start_restored_host(
            cfg, replication::ReplicationConfig::default(), |session| {
                assert!(session.local_addr().is_none());
                assert!(!session.is_connected());
                Err("rejected session snapshot".into())
            },
        );
        assert_eq!(result.err().as_deref(), Some("rejected session snapshot"));
    }

    #[test]
    fn host_client_handshake_join_leave_and_ping() {
        let identity = test_identity("factory");
        let mut host = NetSession::host(0, 4, "Host", identity.clone()).expect("host");
        let addr = loopback_addr(&host);
        let mut client = NetSession::client(&addr, "Client", identity).expect("client");
        assert_eq!(host.role(), NetRole::Host);
        assert_eq!(client.role(), NetRole::Client);
        assert!(client.assigned_peer().is_none());

        let joined = pump(&mut host, &mut client, |host, client| {
            host.joined_count() == 1 && client.is_connected()
        });
        assert!(joined, "handshake must complete: host peers {}, client phase {:?}", host.joined_count(), client.phase);
        assert_eq!(host.joined_names(), vec!["Client".to_owned()]);
        assert_eq!(client.host_name(), Some("Host"));
        assert_eq!(client.assigned_peer(), Some(PeerId::new(1)));
        assert_eq!(client.assigned_peer(), client.transport.local_peer());
        assert_eq!(host.max_clients(), 4);

        // Status lines describe both sides.
        let host_status = host.status_line();
        assert!(host_status.contains("host (listening)"), "{host_status}");
        assert!(host_status.contains("peers 1/4"), "{host_status}");
        let client_status = client.status_line();
        assert!(client_status.contains("client (connected)"), "{client_status}");
        assert!(client_status.contains("peers 1/1"), "{client_status}");

        // Application-level ping/pong gives an RTT sample on both sides.
        client.send_ping(PeerId::SERVER, Instant::now());
        let pinged = pump(&mut host, &mut client, |host, client| {
            host.rtt_ms.get(&PeerId::new(1)).copied().unwrap_or(0.0) > 0.0
                && client.rtt_ms.get(&PeerId::SERVER).copied().unwrap_or(0.0) > 0.0
        });
        assert!(pinged, "ping/pong must yield RTT on both sides");
        assert!(client.status_line().contains("rtt "), "{}", client.status_line());

        // Clean client leave: host logs/removes the client.
        client.shutdown();
        let left = pump(&mut host, &mut client, |host, _| host.joined_count() == 0);
        assert!(left, "host must see the client leave");
        assert!(host.joined_names().is_empty());
        assert!(client.is_closed());
        assert!(host.status_line().contains("peers 0/4"), "{}", host.status_line());
        host.shutdown();
        assert!(host.is_closed());
        // Shutdown is idempotent (also called from `Drop`).
        host.shutdown();
        client.shutdown();
    }

    #[test]
    fn slow_first_poll_after_connect_ack_still_completes() {
        // Regression (real 2-process runs): the host acks the client's `Connect` on its first
        // poll, but the client's first poll can happen ~1-2 s later (renderer initialisation
        // runs between session creation and the frame loop). The transport's default 1 s
        // half-open lifetime expired the valid confirmation in that window.
        let identity = test_identity("factory");
        let mut host = NetSession::host(0, 4, "Host", identity.clone()).expect("host");
        let addr = loopback_addr(&host);
        let mut client = NetSession::client(&addr, "Client", identity).expect("client");
        // Host answers the initial `Connect` (half-open entry + `ConnectAck`), then nobody
        // polls for longer than the transport default half-open timeout.
        host.poll();
        std::thread::sleep(Duration::from_millis(1200));
        let joined = pump(&mut host, &mut client, |host, client| {
            host.joined_count() == 1 && client.is_connected()
        });
        assert!(joined, "slow client confirm must still join");
        assert_eq!(host.joined_names(), vec!["Client".to_owned()]);
        client.shutdown();
        host.shutdown();
    }

    #[test]
    fn client_with_wrong_level_name_is_rejected_with_a_clear_reason() {
        let mut host = NetSession::host(0, 4, "Host", test_identity("factory")).expect("host");
        let addr = loopback_addr(&host);
        let mut client = NetSession::client(&addr, "Client", test_identity("labx8")).expect("client");
        let rejected = pump(&mut host, &mut client, |_, client| client.fatal().is_some());
        assert!(rejected, "client must be rejected");
        let fatal = client.take_fatal().expect("fatal message");
        assert_eq!(
            fatal,
            "net: handshake rejected: level mismatch: client 'labx8', server 'factory'"
        );
        assert!(host.joined_names().is_empty(), "no client may join");
        client.shutdown();
        host.shutdown();
    }

    #[test]
    fn client_with_wrong_geom_hash_is_rejected() {
        let mut host = NetSession::host(0, 4, "Host", test_identity("factory")).expect("host");
        let addr = loopback_addr(&host);
        let mut other = test_identity("factory");
        other.geom_hash ^= 0xdead_beef;
        let mut client = NetSession::client(&addr, "Client", other).expect("client");
        let rejected = pump(&mut host, &mut client, |_, client| client.fatal().is_some());
        assert!(rejected, "client must be rejected");
        let fatal = client.take_fatal().expect("fatal message");
        assert!(fatal.starts_with("net: handshake rejected: "), "{fatal}");
        assert!(fatal.contains("level.geom hash mismatch"), "{fatal}");
        assert!(host.joined_names().is_empty());
        client.shutdown();
        host.shutdown();
    }

    #[test]
    fn client_with_wrong_protocol_or_configs_is_rejected() {
        let mut host = NetSession::host(0, 4, "Host", test_identity("factory")).expect("host");
        let addr = loopback_addr(&host);
        let mut other = test_identity("factory");
        other.configs_hash = other.configs_hash.wrapping_add(5);
        let mut client = NetSession::client(&addr, "Client", other).expect("client");
        let rejected = pump(&mut host, &mut client, |_, client| client.fatal().is_some());
        assert!(rejected);
        let fatal = client.take_fatal().expect("fatal message");
        assert!(fatal.contains("configs hash mismatch"), "{fatal}");
        client.shutdown();
        host.shutdown();
    }

    #[test]
    fn multiple_clients_join_up_to_the_slot_limit() {
        let identity = test_identity("factory");
        let mut host = NetSession::host(0, 2, "Host", identity.clone()).expect("host");
        let addr = loopback_addr(&host);
        let mut first = NetSession::client(&addr, "First", identity.clone()).expect("first");
        let mut second = NetSession::client(&addr, "Second", identity.clone()).expect("second");
        let mut third = NetSession::client(&addr, "Third", identity.clone()).expect("third");
        // Poll the host against each client until both slots are filled.
        let mut done = false;
        for _ in 0..1000 {
            host.poll();
            first.poll();
            second.poll();
            third.poll();
            if host.joined_count() == 2 && first.is_connected() && second.is_connected() {
                done = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(done, "two clients must join; host has {:?}", host.joined_names());
        let mut names = host.joined_names();
        names.sort();
        assert_eq!(names, vec!["First".to_owned(), "Second".to_owned()]);
        assert!(first.assigned_peer().unwrap().raw() <= 2);
        assert!(second.assigned_peer().unwrap().raw() <= 2);
        assert_ne!(first.assigned_peer(), second.assigned_peer());
        // The third connection has no transport slot: the transport ignores its Connect, so
        // the client never receives a welcome (the test stops before its 5 s timeout).
        first.shutdown();
        second.shutdown();
        third.shutdown();
        host.shutdown();
    }

    #[test]
    fn client_connect_without_host_fails_after_the_transport_timeout() {
        // Grab a free UDP port: bind an ephemeral socket and drop it.
        let probe = std::net::UdpSocket::bind("127.0.0.1:0").expect("probe socket");
        let addr = probe.local_addr().unwrap().to_string();
        drop(probe);
        let mut client =
            NetSession::client(&addr, "Client", test_identity("factory")).expect("client");
        let started = Instant::now();
        let mut fatal = None;
        while started.elapsed() < Duration::from_secs(8) {
            client.poll();
            if let Some(message) = client.take_fatal() {
                fatal = Some(message);
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        let fatal = fatal.expect("connect to an unbound port must fail");
        assert!(fatal.starts_with("net: connect failed:"), "{fatal}");
        assert!(fatal.contains("no response"), "{fatal}");
        assert!(fatal.contains(&addr), "{fatal}");
        assert!(started.elapsed() >= Duration::from_secs(4), "transport timeout ~5 s");
        client.shutdown();
    }

    #[test]
    fn idle_poll_is_cheap() {
        let mut host = NetSession::host(0, 4, "Host", test_identity("factory")).expect("host");
        // Warm up (socket syscalls, lazily initialised state).
        for _ in 0..100 {
            host.poll();
        }
        let iterations = 20_000u32;
        let started = Instant::now();
        for _ in 0..iterations {
            host.poll();
        }
        let elapsed = started.elapsed();
        let per_poll_us = elapsed.as_secs_f64() * 1e6 / f64::from(iterations);
        println!("net: idle host poll cost {per_poll_us:.2} us/call");
        assert!(
            per_poll_us < 500.0,
            "idle poll is too expensive: {per_poll_us:.2} us/call"
        );
        host.shutdown();
    }

    // ---- wave 22C: session-level intent / event / RPC / fault-injection tests ----------

    pub(super) fn flat_session_players() -> players::ServerPlayers {
        use crate::player::PlayerConfig;
        use gwe_assets_xray::FoliageField;
        use gwe_physics::{BodyDesc, ColliderShape, PhysicsWorld, Vec3 as PVec3};
        use gwe_physics_rapier::RapierPhysicsWorld;
        use gwe_render::ViewFocus;
        let cfg = PlayerConfig::default();
        let mut world = RapierPhysicsWorld::with_gravity(PVec3::new(0.0, cfg.gravity, 0.0));
        world
            .add_body(
                &BodyDesc::static_body(ColliderShape::cuboid(80.0, 0.5, 80.0))
                    .at(PVec3::new(0.0, -0.5, 0.0))
                    .with_material(0.9, 0.0),
            )
            .unwrap();
        world.step(1.0 / 60.0);
        let focus = ViewFocus {
            center: glam::Vec3::new(0.0, 1.2, 0.0),
            radius: 3.0,
        };
        players::ServerPlayers::from_world(world, cfg, focus, FoliageField::empty(), WaterField::default())
    }

    fn floor_state(peer: PeerId, position: [f32; 3]) -> gwe_net::PlayerState {
        gwe_net::PlayerState {
            gait_phase: None,
            peer,
            acked_seq: 0,
            position,
            velocity: [0.0; 3],
            yaw: 0.0,
            pitch: 0.0,
            grounded: true,
            flags: 0,
        }
    }

    fn item_object(key: u64, position: [f32; 3]) -> replication::ReplicatedObject {
        replication::ReplicatedObject {
            key,
            kind: replication::KIND_ITEM,
            state: gwe_net::ObjectState {
                position,
                ..Default::default()
            },
            sector: None,
        }
    }

    fn replicated_id_of_kind(session: &NetSession, kind: u16) -> Option<u32> {
        session
            .replicated_objects()
            .into_iter()
            .find(|(_, object_kind, _)| *object_kind == kind)
            .map(|(id, _, _)| id)
    }

    #[test]
    fn net_session_intents_events_pickup_and_duplicate_replay() {
        let identity = test_identity("factory");
        let mut host = NetSession::host(0, 2, "Host", identity.clone()).expect("host");
        host.install_server_players(flat_session_players()).unwrap();
        let host_net = gwe_lua_api::SharedNet::new();
        host.install_net_shared(host_net.clone());
        let addr = loopback_addr(&host);
        let mut client = NetSession::client(&addr, "One", identity.clone()).expect("client");
        let client_net = gwe_lua_api::SharedNet::new();
        client.install_net_shared(client_net.clone());
        let mut joined = false;
        for _ in 0..2000 {
            host.poll();
            client.poll();
            if host.joined_count() == 1 && client.is_connected() {
                joined = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(joined, "client must join; host has {:?}", host.joined_names());
        let peer = client.assigned_peer().expect("assigned peer");
        assert!(host.authority().has_peer(peer));

        // Publish one authoritative item near the joined peer.
        let pos = host
            .server_players()
            .unwrap()
            .state_of(peer)
            .expect("peer state")
            .position;
        let item_pos = [pos[0] + 0.5, pos[1], pos[2]];
        let key = host
            .authority_mut()
            .items_mut()
            .add_item(7, "medkit", 2, item_pos);
        host.replicate_tick(Tick::new(1), &[item_object(key, item_pos)]);
        let mut replicated = false;
        for _ in 0..2000 {
            host.poll();
            client.poll();
            if client.replicated_count() == 1 {
                replicated = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(replicated, "item must replicate to the client");
        let item_id = replicated_id_of_kind(&client, replication::KIND_ITEM).expect("item id");

        // 1) Fire (aim-only): accepted, Sound broadcast to Lua on both sides.
        client
            .send_intent(Intent::fire(1, Tick::new(10), 0, 0.0, 0.0))
            .unwrap();
        let mut fired = false;
        for _ in 0..2000 {
            host.poll();
            assert!(host.service_world(None).is_empty());
            client.poll();
            if client.client_event_stats().sounds == 1 {
                fired = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(fired, "Sound event must reach the client: {:?}", client.client_event_stats());
        assert_eq!(host.intent_stats().accepted, 1);
        assert_eq!(host.intent_stats().fire, 1);
        assert_eq!(host.authority().peer_ammo(peer), Some(intents::MAX_AMMO - 1));
        let host_events: Vec<String> = host_net
            .take_incoming_events()
            .into_iter()
            .map(|event| event.name)
            .collect();
        assert_eq!(host_events, vec!["net_sound".to_owned()]);
        let client_events: Vec<String> = client_net
            .take_incoming_events()
            .into_iter()
            .map(|event| event.name)
            .collect();
        assert_eq!(client_events, vec!["net_sound".to_owned()]);

        // 2) Pickup: accepted once, item moves to the peer inventory; the replica drops the
        // item when the authoritative despawn delta arrives (plan 66 G1: events are effects).
        client
            .send_intent(Intent::pickup(2, Tick::new(20), item_id))
            .unwrap();
        let mut picked = false;
        for _ in 0..2000 {
            host.poll();
            let _ = host.service_world(None);
            client.poll();
            if client.client_event_stats().picked == 1 && host.intent_stats().accepted == 2 {
                picked = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(picked, "ItemPicked must arrive: {:?}", client.client_event_stats());
        assert_eq!(
            host.authority().items().item(key).unwrap().taken_by,
            Some(peer)
        );
        assert_eq!(
            host.authority().items().peer_inventory(peer),
            &[("medkit".to_owned(), 2)]
        );
        assert!(
            replicated_id_of_kind(&client, replication::KIND_ITEM).is_some(),
            "ItemPicked is effects-only: the replica keeps the item until the despawn delta"
        );
        host.replicate_tick(Tick::new(2), &[]);
        let mut despawned = false;
        for _ in 0..2000 {
            host.poll();
            client.poll();
            if replicated_id_of_kind(&client, replication::KIND_ITEM).is_none() {
                despawned = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(
            despawned,
            "picked item must disappear from the client replica via the despawn delta: {:?}",
            client.client_event_stats()
        );
        let client_events: Vec<String> = client_net
            .take_incoming_events()
            .into_iter()
            .map(|event| event.name)
            .collect();
        assert_eq!(client_events, vec!["net_item_picked".to_owned()]);

        // 3) Replaying the exact pickup sequence is rejected as Duplicate and changes nothing.
        client
            .send_intent(Intent::pickup(2, Tick::new(20), item_id))
            .unwrap();
        let mut rejected = false;
        for _ in 0..2000 {
            host.poll();
            let _ = host.service_world(None);
            client.poll();
            if client.client_event_stats().rejects == 1 {
                rejected = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(rejected, "duplicate pickup must be rejected");
        assert!(
            client
                .client_event_stats()
                .last_reject_reason
                .unwrap_or_default()
                .contains("duplicate or stale"),
            "{:?}",
            client.client_event_stats()
        );
        assert_eq!(
            host.authority().items().peer_inventory(peer),
            &[("medkit".to_owned(), 2)],
            "replayed pickup must not duplicate the inventory"
        );
        assert_eq!(host.intent_stats().pickup, 1);
        assert_eq!(host.intent_stats().accepted, 2);
        let client_events: Vec<String> = client_net
            .take_incoming_events()
            .into_iter()
            .map(|event| event.name)
            .collect();
        assert_eq!(client_events, vec!["net_intent_rejected".to_owned()]);

        // 4) Replaying the earlier fire sequence spends no second round.
        client
            .send_intent(Intent::fire(1, Tick::new(10), 0, 0.0, 0.0))
            .unwrap();
        let mut rejected = false;
        for _ in 0..2000 {
            host.poll();
            let _ = host.service_world(None);
            client.poll();
            if client.client_event_stats().rejects == 2 {
                rejected = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(rejected);
        assert_eq!(host.authority().peer_ammo(peer), Some(intents::MAX_AMMO - 1));
        assert_eq!(host.intent_stats().fire, 1);
        assert_eq!(host.intent_stats().rejected, 2);

        // 5) A foreign peer id never reaches the authority queue or changes state.
        let received_before = host.intent_stats().received;
        host.handle_host_intent(
            PeerId::new(99),
            Intent::reload(1, Tick::new(1)),
            Instant::now(),
        );
        assert!(host.wave22c.pending_intents.is_empty());
        assert_eq!(host.intent_stats().received, received_before);
        assert_eq!(host.joined_count(), 1);
        client.shutdown();
        host.shutdown();
    }

    #[test]
    fn net_session_pickup_race_between_two_clients_has_one_winner() {
        let identity = test_identity("factory");
        let mut host = NetSession::host(0, 2, "Host", identity.clone()).expect("host");
        host.install_server_players(flat_session_players()).unwrap();
        let addr = loopback_addr(&host);
        let mut c1 = NetSession::client(&addr, "First", identity.clone()).expect("c1");
        let mut c2 = NetSession::client(&addr, "Second", identity.clone()).expect("c2");
        let mut joined = false;
        for _ in 0..2000 {
            host.poll();
            c1.poll();
            c2.poll();
            if host.joined_count() == 2 && c1.is_connected() && c2.is_connected() {
                joined = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(joined, "both clients must join");
        let p1 = c1.assigned_peer().unwrap();
        let p2 = c2.assigned_peer().unwrap();
        assert_ne!(p1, p2);
        let key = host
            .authority_mut()
            .items_mut()
            .add_item(7, "medkit", 2, [0.5, 0.0, 0.0]);
        host.replicate_tick(Tick::new(1), &[item_object(key, [0.5, 0.0, 0.0])]);
        let mut replicated = false;
        for _ in 0..2000 {
            host.poll();
            c1.poll();
            c2.poll();
            if c1.replicated_count() == 1 && c2.replicated_count() == 1 {
                replicated = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(replicated, "item must replicate to both clients");
        let item_id = replicated_id_of_kind(&c1, replication::KIND_ITEM).expect("item id");
        assert_eq!(
            replicated_id_of_kind(&c2, replication::KIND_ITEM),
            Some(item_id),
            "both clients see the same object id"
        );

        // Both intents are queued before a single authoritative `service_world` pass.
        c1.send_intent(Intent::pickup(1, Tick::new(1), item_id)).unwrap();
        c2.send_intent(Intent::pickup(1, Tick::new(1), item_id)).unwrap();
        let mut queued = false;
        for _ in 0..2000 {
            host.poll();
            if host.wave22c.pending_intents.len() == 2 {
                queued = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(queued, "both race intents must queue before service_world");
        if let Some(players) = host.server_players_mut() {
            players.set_peer_state(p1, floor_state(p1, [0.0, 0.0, 0.0]));
            players.set_peer_state(p2, floor_state(p2, [0.0, 0.0, 0.0]));
        }
        let picked_visuals = host.service_world(None);
        assert!(picked_visuals.is_empty(), "synthetic item has no static visuals");
        assert!(host.wave22c.pending_intents.is_empty());
        // Publish the authoritative despawn (plan 66 G1: the replica removes the picked item).
        host.replicate_tick(Tick::new(2), &[]);

        let stats = host.intent_stats();
        assert_eq!(stats.pickup, 1, "exactly one pickup accepted: {stats:?}");
        assert_eq!(stats.accepted, 1);
        assert_eq!(stats.rejected, 1);
        assert_eq!(*stats.rejected_by.get("unavailable").unwrap_or(&0), 1);
        let winner = host
            .authority()
            .items()
            .item(key)
            .unwrap()
            .taken_by
            .expect("item has an owner");
        assert!(winner == p1 || winner == p2);
        let loser = if winner == p1 { p2 } else { p1 };
        assert_eq!(
            host.authority().items().peer_inventory(winner),
            &[("medkit".to_owned(), 2)]
        );
        assert!(host.authority().items().peer_inventory(loser).is_empty());

        // Both clients converge: each gets ItemPicked and removes the item; the loser also
        // receives a typed rejection naming the winning peer.
        let mut converged = false;
        for _ in 0..2000 {
            host.poll();
            c1.poll();
            c2.poll();
            if c1.client_event_stats().picked == 1
                && c2.client_event_stats().picked == 1
                && (c1.client_event_stats().rejects + c2.client_event_stats().rejects) == 1
            {
                converged = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(
            converged,
            "c1 {:?} c2 {:?}",
            c1.client_event_stats(),
            c2.client_event_stats()
        );
        assert!(replicated_id_of_kind(&c1, replication::KIND_ITEM).is_none());
        assert!(replicated_id_of_kind(&c2, replication::KIND_ITEM).is_none());
        let loser_client = if winner == p1 { &c2 } else { &c1 };
        let reason = loser_client
            .client_event_stats()
            .last_reject_reason
            .unwrap_or_default();
        assert!(
            reason.contains(&format!("already picked up by peer {}", winner.raw())),
            "{reason}"
        );
        c1.shutdown();
        c2.shutdown();
        host.shutdown();
    }

    #[test]
    fn net_session_rpc_roundtrip_and_malformed_rpc_dropped() {
        let identity = test_identity("factory");
        let mut host = NetSession::host(0, 2, "Host", identity.clone()).expect("host");
        let host_net = gwe_lua_api::SharedNet::new();
        host.install_net_shared(host_net.clone());
        let addr = loopback_addr(&host);
        let mut client = NetSession::client(&addr, "One", identity.clone()).expect("client");
        let client_net = gwe_lua_api::SharedNet::new();
        client.install_net_shared(client_net.clone());
        let mut joined = false;
        for _ in 0..2000 {
            host.poll();
            client.poll();
            if host.joined_count() == 1 && client.is_connected() {
                joined = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(joined);
        let peer = client.assigned_peer().unwrap();

        // Client -> host RPC queued through the Lua bridge (`gwe.net.rpc`).
        client.poll(); // syncs the bridge session view
        client_net
            .queue_rpc(Some(0), "ping", vec![gwe_lua_api::NetRpcValue::Num(7.0)])
            .unwrap();
        let mut ping_received = false;
        for _ in 0..2000 {
            client.poll();
            host.poll();
            if host_net.pending_incoming() > 0 {
                ping_received = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(ping_received, "host must receive the client RPC");
        let incoming = host_net.take_incoming_rpc();
        assert_eq!(incoming.len(), 1);
        assert_eq!(incoming[0].sender, peer.raw());
        assert_eq!(incoming[0].name, "ping");
        assert_eq!(incoming[0].args, vec![gwe_lua_api::NetRpcValue::Num(7.0)]);

        // Host -> specific client RPC reply (`gwe.net.rpc_to`).
        host_net
            .queue_rpc(
                Some(peer.raw()),
                "pong",
                vec![gwe_lua_api::NetRpcValue::Num(7.0)],
            )
            .unwrap();
        let mut pong_received = false;
        for _ in 0..2000 {
            host.poll();
            client.poll();
            if client_net.pending_incoming() > 0 {
                pong_received = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(pong_received, "client must receive the host RPC");
        let incoming = client_net.take_incoming_rpc();
        assert_eq!(incoming.len(), 1);
        assert_eq!(incoming[0].sender, 0);
        assert_eq!(incoming[0].name, "pong");
        assert_eq!(incoming[0].args, vec![gwe_lua_api::NetRpcValue::Num(7.0)]);
        let recv_before_malformed = host_net.stats().rpc_recv;
        assert_eq!(recv_before_malformed, 1, "one valid RPC counted so far");
        // Malformed RPC names/payloads on the wire are dropped without panic or delivery.
        let malformed = [
            RpcCall {
                name: "bad name".to_owned(),
                args: Vec::new(),
            },
            RpcCall {
                name: "chat".to_owned(),
                args: vec![9u8],
            },
            RpcCall {
                name: "a".repeat(65),
                args: Vec::new(),
            },
            RpcCall {
                name: "chat".to_owned(),
                args: vec![1u8, 2u8], // string tag with an invalid UTF-8 length
            },
        ];
        for call in malformed {
            client
                .send(
                    PeerId::SERVER,
                    Channel::ReliableOrdered,
                    &NetMessage::Rpc(call),
                )
                .unwrap();
            for _ in 0..20 {
                client.poll();
                host.poll();
                std::thread::sleep(Duration::from_millis(1));
            }
            assert_eq!(
                host_net.pending_incoming(),
                0,
                "malformed RPC must not reach Lua"
            );
        }
        assert_eq!(
            host_net.stats().rpc_recv,
            recv_before_malformed,
            "malformed RPC not counted"
        );
        // A structurally valid RPC with an invalid name sent server -> client is dropped too.
        host.send(
            peer,
            Channel::ReliableOrdered,
            &NetMessage::Rpc(RpcCall {
                name: "bad name".to_owned(),
                args: Vec::new(),
            }),
        )
        .unwrap();
        for _ in 0..50 {
            host.poll();
            client.poll();
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(client_net.pending_incoming(), 0);
        client.shutdown();
        host.shutdown();
    }

    #[test]
    fn pending_intent_queue_overflow_rejects_cleanly() {
        let identity = test_identity("factory");
        let mut host = NetSession::host(0, 1, "Host", identity.clone()).expect("host");
        let host_net = gwe_lua_api::SharedNet::new();
        host.install_net_shared(host_net.clone());
        let addr = loopback_addr(&host);
        let mut client = NetSession::client(&addr, "One", identity.clone()).expect("client");
        let mut joined = false;
        for _ in 0..2000 {
            host.poll();
            client.poll();
            if host.joined_count() == 1 && client.is_connected() {
                joined = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(joined);
        let peer = client.assigned_peer().unwrap();

        for seq in 1..=intents::MAX_PENDING_INTENTS as u32 {
            host.handle_host_intent(
                peer,
                Intent::reload(seq, Tick::new(u64::from(seq))),
                Instant::now(),
            );
        }
        assert_eq!(host.wave22c.pending_intents.len(), intents::MAX_PENDING_INTENTS);
        // One more intent overflows the bounded queue: rejected with the typed reason, no queue
        // growth and no authority state change.
        host.handle_host_intent(
            peer,
            Intent::reload(999, Tick::new(999)),
            Instant::now(),
        );
        assert_eq!(host.wave22c.pending_intents.len(), intents::MAX_PENDING_INTENTS);
        assert_eq!(host.intent_stats().received, 0, "authority not touched");

        let mut saw_reject = false;
        for _ in 0..2000 {
            host.poll();
            client.poll();
            if client.client_event_stats().rejects == 1 {
                saw_reject = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(saw_reject, "overflow must produce an IntentReject");
        let reason = client.client_event_stats().last_reject_reason.unwrap_or_default();
        assert!(reason.contains("intent queue full"), "{reason}");
        let names: Vec<String> = host_net
            .take_incoming_events()
            .into_iter()
            .map(|event| event.name)
            .collect();
        assert_eq!(names, vec!["net_intent_rejected".to_owned()]);
        client.shutdown();
        host.shutdown();
    }

    #[test]
    fn player_schedule_uses_absolute_world_phase_at_any_restore_tick() {
        for hz in [10u32, 30, 40, 59, 60, 90, 120, 144] {
            for origin in [0u64, 1, 31, 99_999, u64::MAX - 144] {
                let steps: u64 = (origin..origin + u64::from(hz))
                    .map(|tick| NetSession::player_steps_at(tick, hz))
                    .sum();
                assert_eq!(steps, u64::from(PLAYER_TICK_HZ));
            }
        }
    }

    fn session_test_sim(agents: usize) -> Option<gwe_sim::sim::WorldSim> {
        const REAL_ROOT: &str = r"D:\Games\GlobalWarRust";
        if !std::path::Path::new(REAL_ROOT)
            .join("gamedata")
            .join("levels")
            .is_dir()
        {
            return None;
        }
        let cfg = gwe_sim::sim::SimConfig {
            root: REAL_ROOT.to_owned(),
            level: "labx8".to_owned(),
            agents,
            hz: 60,
            no_nav: true,
            combat: true,
            ..Default::default()
        };
        gwe_sim::sim::WorldSim::new(&cfg).ok()
    }

    /// Finds an agent with a clear line of sight from a point ~1 m away (chest height) and
    /// returns `(agent, shooter_chest, shooter_feet)`.
    fn choose_session_shot(sim: &gwe_sim::sim::WorldSim) -> Option<(usize, [f32; 3], [f32; 3])> {
        for agent in 0..sim.agent_count() {
            let pos = sim.agent_position(agent)?;
            for offset in [
                [0.8f32, 0.6, 0.0],
                [0.0, 0.6, 0.8],
                [-0.8, 0.6, 0.0],
                [0.0, 1.0, 0.0],
            ] {
                let from = [pos.x + offset[0], pos.y + offset[1], pos.z + offset[2]];
                if sim.net_line_of_sight(from, agent) {
                    return Some((agent, from, [from[0], from[1] - 0.9, from[2]]));
                }
            }
        }
        None
    }

    fn lossy_transport(loss: f32, seed: u64) -> TransportConfig {
        TransportConfig::new()
            .with_timeouts(25, 150, 5_000)
            .with_faults(
                gwe_net_udp::LinkFaults::new()
                    .with_loss(loss)
                    .with_delay(0, 8)
                    .with_duplicate(0.10)
                    .with_seed(seed),
            )
    }

    #[test]
    fn net_session_two_clients_fire_race_kills_npc_once() {
        let identity = test_identity("factory");
        let mut host = NetSession::host(0, 2, "Host", identity.clone()).expect("host");
        host.install_server_players(flat_session_players()).unwrap();
        let addr = loopback_addr(&host);
        let mut c1 = NetSession::client(&addr, "First", identity.clone()).expect("c1");
        let mut c2 = NetSession::client(&addr, "Second", identity.clone()).expect("c2");
        let mut joined = false;
        for _ in 0..2000 {
            host.poll();
            c1.poll();
            c2.poll();
            if host.joined_count() == 2 && c1.is_connected() && c2.is_connected() {
                joined = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(joined, "both clients must join");
        let p1 = c1.assigned_peer().unwrap();
        let p2 = c2.assigned_peer().unwrap();

        let Some(mut sim) = session_test_sim(1) else {
            eprintln!("skipping two-client fire race: no game assets at D:\\Games\\GlobalWarRust");
            c1.shutdown();
            c2.shutdown();
            host.shutdown();
            return;
        };
        let Some((agent, _from, feet)) = choose_session_shot(&sim) else {
            eprintln!("skipping two-client fire race: no clear LOS candidate");
            c1.shutdown();
            c2.shutdown();
            host.shutdown();
            return;
        };
        // Pre-damage to 20 HP: either racing shot is lethal if it is accepted first.
        assert_eq!(sim.apply_net_damage(agent, 80.0).unwrap().hp_after, 20.0);
        let objects = replication::objects_from_sim(&sim);
        host.replicate_tick(Tick::new(1), &objects);
        let mut replicated = false;
        for _ in 0..2000 {
            host.poll();
            c1.poll();
            c2.poll();
            if replicated_id_of_kind(&c1, replication::KIND_NPC).is_some()
                && replicated_id_of_kind(&c2, replication::KIND_NPC).is_some()
            {
                replicated = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(replicated, "NPC must replicate to both clients");
        let npc_id = replicated_id_of_kind(&c1, replication::KIND_NPC).unwrap();
        assert_eq!(replicated_id_of_kind(&c2, replication::KIND_NPC), Some(npc_id));

        c1.send_intent(Intent::fire(1, Tick::new(1), npc_id, 0.0, 0.0))
            .unwrap();
        c2.send_intent(Intent::fire(1, Tick::new(1), npc_id, 0.0, 0.0))
            .unwrap();
        let mut queued = false;
        for _ in 0..2000 {
            host.poll();
            if host.wave22c.pending_intents.len() == 2 {
                queued = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(queued, "both racing shots must queue before service_world");
        if let Some(players) = host.server_players_mut() {
            players.set_peer_state(p1, floor_state(p1, feet));
            players.set_peer_state(p2, floor_state(p2, feet));
        }
        assert!(host.service_world(Some(&mut sim)).is_empty());
        // Publish the authoritative dead state (plan 66 G1: HP/flags come from the replica,
        // the Death event is effects only).
        let dead_objects = replication::objects_from_sim(&sim);
        host.replicate_tick(Tick::new(2), &dead_objects);

        let stats = host.intent_stats();
        assert_eq!(stats.fire, 1, "one shot accepted: {stats:?}");
        assert_eq!(stats.accepted, 1);
        assert_eq!(stats.kills, 1, "NPC death applied once");
        assert_eq!(stats.rejected, 1);
        assert_eq!(*stats.rejected_by.get("unavailable").unwrap_or(&0), 1);
        assert_eq!(sim.agent_hp(agent), 0.0);
        assert!(!sim.net_agent_alive(agent));
        let ammo: Vec<Option<u32>> = vec![
            host.authority().peer_ammo(p1),
            host.authority().peer_ammo(p2),
        ];
        assert!(
            ammo.contains(&Some(intents::MAX_AMMO - 1))
                && ammo.contains(&Some(intents::MAX_AMMO)),
            "only the winner spends a round: {ammo:?}"
        );

        let mut converged = false;
        for _ in 0..2000 {
            host.poll();
            c1.poll();
            c2.poll();
            let s1 = c1.client_event_stats();
            let s2 = c2.client_event_stats();
            if s1.damage == 1
                && s2.damage == 1
                && s1.deaths == 1
                && s2.deaths == 1
                && s1.sounds == 1
                && s2.sounds == 1
                && (s1.rejects + s2.rejects) == 1
            {
                converged = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(
            converged,
            "c1 {:?} c2 {:?}",
            c1.client_event_stats(),
            c2.client_event_stats()
        );
        for (name, client) in [("c1", &c1), ("c2", &c2)] {
            let state = client.replicated_object(npc_id).expect("npc replicated");
            assert_eq!(state.hp, 0.0, "{name}: hp after death");
            assert_eq!(state.flags & replication::FLAG_ALIVE, 0, "{name}: dead flag");
        }
        let loser = if c1.client_event_stats().rejects == 1 {
            &c1
        } else {
            &c2
        };
        let reason = loser.client_event_stats().last_reject_reason.unwrap_or_default();
        assert!(reason.contains("not alive"), "{reason}");
        c1.shutdown();
        c2.shutdown();
        host.shutdown();
    }

    #[test]
    fn net_session_delivery_survives_25_percent_loss_and_reorder() {
        let identity = test_identity("factory");
        let mut host = NetSession::host_with_transport(
            0,
            2,
            "Host",
            identity.clone(),
            replication::ReplicationConfig::default(),
            lossy_transport(0.25, 0x22C0_0001),
        )
        .expect("lossy host");
        host.install_server_players(flat_session_players()).unwrap();
        let host_net = gwe_lua_api::SharedNet::new();
        host.install_net_shared(host_net.clone());
        let addr = loopback_addr(&host);
        let mut c1 = NetSession::client_with_transport(
            &addr,
            "First",
            identity.clone(),
            replication::ReplicationConfig::default(),
            lossy_transport(0.25, 0x22C0_0002),
        )
        .expect("lossy c1");
        let mut c2 = NetSession::client_with_transport(
            &addr,
            "Second",
            identity.clone(),
            replication::ReplicationConfig::default(),
            lossy_transport(0.25, 0x22C0_0003),
        )
        .expect("lossy c2");
        let c1_net = gwe_lua_api::SharedNet::new();
        let c2_net = gwe_lua_api::SharedNet::new();
        c1.install_net_shared(c1_net.clone());
        c2.install_net_shared(c2_net.clone());

        let mut joined = false;
        for _ in 0..6000 {
            host.poll();
            c1.poll();
            c2.poll();
            if host.joined_count() == 2 && c1.is_connected() && c2.is_connected() {
                joined = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(
            joined,
            "both clients must join over a lossy link; host joined {}",
            host.joined_count()
        );
        let p1 = c1.assigned_peer().unwrap();
        let p2 = c2.assigned_peer().unwrap();
        assert!(host.authority().has_peer(p1) && host.authority().has_peer(p2));

        let mut sim = session_test_sim(1);
        let npc = match sim.as_ref() {
            Some(sim) => choose_session_shot(sim),
            None => None,
        };
        let (npc_agent, feet) = match npc {
            Some((agent, _from, feet)) => (Some(agent), feet),
            None => {
                eprintln!("no sim/LOS: loss test covers delivery of ItemPicked only");
                (None, [0.0, 0.0, 0.0])
            }
        };
        let item_pos = [feet[0] + 0.5, feet[1], feet[2]];
        let key = host
            .authority_mut()
            .items_mut()
            .add_item(7, "medkit", 2, item_pos);
        let mut objects = sim
            .as_ref()
            .map(replication::objects_from_sim)
            .unwrap_or_default();
        objects.extend(host.authority().replicated_objects());
        host.replicate_tick(Tick::new(1), &objects);

        let reset_peers = |host: &mut NetSession| {
            if let Some(players) = host.server_players_mut() {
                players.set_peer_state(p1, floor_state(p1, feet));
                players.set_peer_state(p2, floor_state(p2, feet));
            }
        };
        let mut replicated = false;
        for _ in 0..6000 {
            host.poll();
            reset_peers(&mut host);
            c1.poll();
            c2.poll();
            let item_ready = replicated_id_of_kind(&c1, replication::KIND_ITEM).is_some()
                && replicated_id_of_kind(&c2, replication::KIND_ITEM).is_some();
            let npc_ready = npc_agent.is_none()
                || (replicated_id_of_kind(&c1, replication::KIND_NPC).is_some()
                    && replicated_id_of_kind(&c2, replication::KIND_NPC).is_some());
            if item_ready && npc_ready {
                replicated = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(replicated, "objects must replicate over the lossy link");
        let item_id = replicated_id_of_kind(&c1, replication::KIND_ITEM).unwrap();
        assert_eq!(replicated_id_of_kind(&c2, replication::KIND_ITEM), Some(item_id));
        let npc_id = replicated_id_of_kind(&c1, replication::KIND_NPC);
        if npc_agent.is_some() {
            assert_eq!(npc_id, replicated_id_of_kind(&c2, replication::KIND_NPC));
            assert!(npc_id.is_some());
        }

        // 1) Pickup by c1: event must arrive on both clients in order (ItemPicked).
        c1.send_intent(Intent::pickup(1, Tick::new(1), item_id)).unwrap();
        let mut picked = false;
        for _ in 0..6000 {
            host.poll();
            reset_peers(&mut host);
            let _ = host.service_world(sim.as_mut());
            c1.poll();
            c2.poll();
            if c1.client_event_stats().picked == 1 && c2.client_event_stats().picked == 1 {
                picked = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(
            picked,
            "ItemPicked must arrive on both clients: c1 {:?} c2 {:?}",
            c1.client_event_stats(),
            c2.client_event_stats()
        );
        assert_eq!(host.authority().items().item(key).unwrap().taken_by, Some(p1));
        assert_eq!(host.authority().items().peer_inventory(p2), &[] as &[(String, u32)]);
        // Publish the authoritative despawn (plan 66 G1: the replica removes the picked item).
        let mut item_gone = false;
        let mut repl_tick = 2u64;
        for _ in 0..4000 {
            repl_tick += 1;
            let mut objects = sim
                .as_ref()
                .map(replication::objects_from_sim)
                .unwrap_or_default();
            objects.extend(host.authority().replicated_objects());
            host.replicate_tick(Tick::new(repl_tick), &objects);
            host.poll();
            reset_peers(&mut host);
            c1.poll();
            c2.poll();
            if replicated_id_of_kind(&c1, replication::KIND_ITEM).is_none()
                && replicated_id_of_kind(&c2, replication::KIND_ITEM).is_none()
            {
                item_gone = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(
            item_gone,
            "picked item must despawn from both replicas: c1 {:?} c2 {:?}",
            c1.client_event_stats(),
            c2.client_event_stats()
        );
        assert!(replicated_id_of_kind(&c1, replication::KIND_ITEM).is_none());
        assert!(replicated_id_of_kind(&c2, replication::KIND_ITEM).is_none());

        // 2) Interact with the live NPC: AnimEvent delivered to both clients.
        if let Some(npc_id) = npc_id {
            c1.send_intent(Intent::interact(2, Tick::new(2), npc_id, gwe_net::InteractContext::None))
                .unwrap();
            let mut anim = false;
            for _ in 0..6000 {
                host.poll();
                reset_peers(&mut host);
                let _ = host.service_world(sim.as_mut());
                c1.poll();
                c2.poll();
                if c1.client_event_stats().anims == 1 && c2.client_event_stats().anims == 1 {
                    anim = true;
                    break;
                }
                std::thread::sleep(Duration::from_millis(1));
            }
            assert!(
                anim,
                "AnimEvent must arrive on both clients: c1 {:?} c2 {:?}",
                c1.client_event_stats(),
                c2.client_event_stats()
            );
        }

        // 3) Five shots kill the NPC: Damage/Death/Sound delivered reliably under 25% loss.
        if let (Some(npc_id), Some(agent)) = (npc_id, npc_agent) {
            for shot in 0..5u64 {
                let seq = 3 + shot as u32;
                c1.send_intent(Intent::fire(seq, Tick::new(u64::from(seq)), npc_id, 0.0, 0.0))
                    .unwrap();
                let mut seen = false;
                for _ in 0..8000 {
                    host.poll();
                    reset_peers(&mut host);
                    let _ = host.service_world(sim.as_mut());
                    // Replicate the authoritative HP/damage delta (plan 66 G1).
                    repl_tick += 1;
                    let shot_objects = sim
                        .as_ref()
                        .map(replication::objects_from_sim)
                        .unwrap_or_default();
                    host.replicate_tick(Tick::new(repl_tick), &shot_objects);
                    c1.poll();
                    c2.poll();
                    if c1.client_event_stats().damage >= shot + 1
                        && c2.client_event_stats().damage >= shot + 1
                    {
                        seen = true;
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(1));
                }
                assert!(
                    seen,
                    "shot {shot} Damage not delivered: c1 {:?} c2 {:?} host {:?}",
                    c1.client_event_stats(),
                    c2.client_event_stats(),
                    host.intent_stats()
                );
                if shot < 4 {
                    // Fire cooldown is 250 ms measured at the host; the events were already
                    // received, so waiting 260 ms guarantees the next shot is in time.
                    std::thread::sleep(Duration::from_millis(260));
                }
            }
            let mut deaths = false;
            // Plan 66 G1: the dead HP/alive flag arrives through the replicated delta, so
            // wait for both the Death/Sound effects and the authoritative replica state.
            let replica_dead = |client: &NetSession| {
                client.replicated_object(npc_id).map_or(false, |state| {
                    state.hp <= 0.0 && state.flags & replication::FLAG_ALIVE == 0
                })
            };
            for _ in 0..4000 {
                repl_tick += 1;
                let dead_objects = sim
                    .as_ref()
                    .map(replication::objects_from_sim)
                    .unwrap_or_default();
                host.replicate_tick(Tick::new(repl_tick), &dead_objects);
                host.poll();
                reset_peers(&mut host);
                let _ = host.service_world(sim.as_mut());
                c1.poll();
                c2.poll();
                if c1.client_event_stats().deaths == 1
                    && c2.client_event_stats().deaths == 1
                    && c1.client_event_stats().sounds >= 5
                    && c2.client_event_stats().sounds >= 5
                    && replica_dead(&c1)
                    && replica_dead(&c2)
                {
                    deaths = true;
                    break;
                }
                std::thread::sleep(Duration::from_millis(1));
            }
            assert!(
                deaths,
                "Death/Sound not delivered: c1 {:?} c2 {:?}",
                c1.client_event_stats(),
                c2.client_event_stats()
            );
            let sim_ref = sim.as_ref().unwrap();
            assert_eq!(sim_ref.agent_hp(agent), 0.0, "server NPC died");
            assert!(!sim_ref.net_agent_alive(agent));
            for (name, client) in [("c1", &c1), ("c2", &c2)] {
                let state = client.replicated_object(npc_id).expect("npc replicated");
                assert_eq!(state.hp, 0.0, "{name}: replicated hp matches server");
                assert_eq!(state.flags & replication::FLAG_ALIVE, 0, "{name}: dead matches server");
            }
            let stats = host.intent_stats();
            assert_eq!(stats.fire, 5, "{stats:?}");
            assert_eq!(stats.kills, 1, "{stats:?}");
            assert!((stats.damage - 100.0).abs() < 1e-3, "{stats:?}");
            assert_eq!(stats.accepted, 7, "pickup + interact + 5 shots: {stats:?}");
            assert_eq!(stats.rejected, 0, "no duplicates/replays under loss: {stats:?}");
            for (name, client) in [("c1", &c1), ("c2", &c2)] {
                let stats = client.client_event_stats();
                assert_eq!(stats.picked, 1, "{name}: {stats:?}");
                assert_eq!(stats.anims, 1, "{name}: {stats:?}");
                assert_eq!(stats.damage, 5, "{name}: {stats:?}");
                assert_eq!(stats.deaths, 1, "{name}: {stats:?}");
                assert_eq!(stats.sounds, 5, "{name}: {stats:?}");
                assert_eq!(stats.rejects, 0, "{name}: {stats:?}");
            }
        }

        // Ordered named events observed by both clients (ReliableOrdered channel).
        let mut expected = vec!["net_item_picked".to_owned()];
        if npc_agent.is_some() {
            expected.push("net_anim_event".to_owned());
            for shot in 0..5 {
                expected.push("net_damage".to_owned());
                if shot == 4 {
                    expected.push("net_death".to_owned());
                }
                expected.push("net_sound".to_owned());
            }
        }
        for (name, shared) in [("c1", &c1_net), ("c2", &c2_net)] {
            let names: Vec<String> = shared
                .take_incoming_events()
                .into_iter()
                .map(|event| event.name)
                .collect();
            assert_eq!(names, expected, "{name}: ordered named events");
        }
        let host_names: Vec<String> = host_net
            .take_incoming_events()
            .into_iter()
            .map(|event| event.name)
            .collect();
        assert_eq!(host_names, expected, "host authoritative event order");

        let hs = host.transport.stats();
        let s1 = c1.transport.stats();
        let s2 = c2.transport.stats();
        println!(
            "22C 25% loss: host sent={} recv={} retransmits={} dropped={}; c1 sent={} recv={} retransmits={} dropped={}; c2 sent={} recv={} retransmits={} dropped={}",
            hs.packets_sent,
            hs.packets_recv,
            hs.retransmits,
            hs.dropped,
            s1.packets_sent,
            s1.packets_recv,
            s1.retransmits,
            s1.dropped,
            s2.packets_sent,
            s2.packets_recv,
            s2.retransmits,
            s2.dropped
        );
        assert!(
            hs.retransmits + s1.retransmits + s2.retransmits > 0,
            "25% loss must trigger reliable retransmissions"
        );
        assert!(
            hs.dropped + s1.dropped + s2.dropped > 0,
            "simulated loss must be counted in transport stats"
        );
        c1.shutdown();
        c2.shutdown();
        host.shutdown();
    }

    #[test]
    fn interest_viewer_follows_authoritative_player_positions() {
        let identity = test_identity("factory");
        let config = replication::ReplicationConfig::default().with_interest(100.0, 10.0);
        let mut host = NetSession::host_with_replication(0, 2, "Host", identity.clone(), config)
            .expect("host");
        host.install_server_players(flat_session_players()).unwrap();
        let addr = loopback_addr(&host);
        let mut client = NetSession::client(&addr, "Walker", identity.clone()).expect("client");
        let mut joined = false;
        for _ in 0..3000 {
            host.poll();
            client.poll();
            if host.joined_count() == 1 && client.is_connected() {
                joined = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(joined, "client must join");
        let peer = client.assigned_peer().unwrap();
        // The authoritative player is at x = 500, far from the default origin [0, 0, 0].
        host.server_players_mut()
            .unwrap()
            .set_peer_state(peer, floor_state(peer, [500.0, 0.0, 0.0]));
        assert_eq!(host.sync_client_viewers_from_players(), 1);
        assert_eq!(
            host.host_rep.client_viewer(peer),
            Some([500.0, 0.0, 0.0]),
            "viewer must follow the ServerPlayers position"
        );
        let state_at = |x: f32| gwe_net::ObjectState {
            position: [x, 0.0, 0.0],
            yaw: 0.0,
            pitch: 0.0,
            velocity: [0.0; 3],
            anim_clip: 0,
            anim_phase: 0.0,
            hp: 100.0,
            flags: replication::FLAG_ALIVE,
            npc: None,
        };
        let objects = vec![
            replication::ReplicatedObject {
                key: 1,
                kind: replication::KIND_NPC,
                state: state_at(0.0),
                sector: None,
            },
            replication::ReplicatedObject {
                key: 2,
                kind: replication::KIND_NPC,
                state: state_at(500.0),
                sector: None,
            },
        ];
        host.replicate_tick(Tick::new(1), &objects);
        let mut replicated = false;
        for _ in 0..3000 {
            host.poll();
            client.poll();
            if client.replicated_count() == 1 {
                replicated = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(replicated, "object near the player must replicate");
        let ids: Vec<u32> = client
            .replicated_objects()
            .into_iter()
            .map(|(id, _, _)| id)
            .collect();
        // key 2 at x = 500 is within 100 m of the viewer; key 1 at the origin is not.
        assert_eq!(ids, vec![0x1_0001], "interest set must be centred on the player");

        // Move the player back to the origin: the next sync + publish brings key 1 in and key 2 out.
        host.server_players_mut()
            .unwrap()
            .set_peer_state(peer, floor_state(peer, [0.0, 0.0, 0.0]));
        assert_eq!(host.sync_client_viewers_from_players(), 1);
        assert_eq!(host.host_rep.client_viewer(peer), Some([0.0, 0.0, 0.0]));
        for _ in 0..5 {
            host.poll();
            client.poll();
            std::thread::sleep(Duration::from_millis(1));
        }
        host.replicate_tick(Tick::new(2), &objects);
        let mut swapped = false;
        for _ in 0..3000 {
            host.poll();
            client.poll();
            let ids: Vec<u32> = client
                .replicated_objects()
                .into_iter()
                .map(|(id, _, _)| id)
                .collect();
            if ids == vec![0x1_0000] {
                swapped = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(swapped, "interest set must follow the player back to the origin");
        client.shutdown();
        host.shutdown();
    }
}
