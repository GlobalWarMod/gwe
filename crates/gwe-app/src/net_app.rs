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
//! [`level_identity`] hashes (streaming FNV-1a 64, no extra crates) the key level files under
//! `<root>/gamedata`:
//!
//! * `levels/<level>/level.geom` → `geom_hash`;
//! * `levels/<level>/level.cform` → `cform_hash`;
//! * `levels/<level>/level.ltx` + `configs/system.ltx` → `configs_hash`.
//!
//! A client with a different level name or a different hash is rejected by
//! [`ClientHello::check_against`] with a readable reason (`level mismatch: client 'labx8',
//! server 'factory'`, `level.geom hash mismatch: ...`, ...). [`level_fingerprint`] is the pure
//! `(name, combined_hash)` helper; `--test-scene` sessions use the constant
//! [`LevelIdentity::test_scene`] identity so networking can be tested without level assets.
use std::collections::HashMap;

pub mod replication;

use std::fs::File;
use std::io::Read;
use std::path::Path;
use std::time::{Duration, Instant};

use gwe_net::{
    Channel, ClientHello, Disconnect, NetEvent, NetMessage, PeerId, Ping, Pong, RejectCode,
    ServerReject, ServerWelcome, SnapshotAck, SnapshotDelta, SnapshotRequest, Tick, Transport,
    PROTOCOL_VERSION,
};
use gwe_net_udp::{TransportConfig, TransportStats, UdpTransport};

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
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LevelIdentity {
    /// Effective level name (or [`TEST_SCENE_LEVEL`]).
    pub name: String,
    /// Hash of the key configs (`level.ltx` + `configs/system.ltx`).
    pub configs_hash: u64,
    /// Hash of `level.geom`.
    pub geom_hash: u64,
    /// Hash of `level.cform`.
    pub cform_hash: u64,
}

impl LevelIdentity {
    /// Constant identity of `--test-scene` sessions (no level assets, deterministic).
    pub fn test_scene() -> Self {
        Self {
            name: TEST_SCENE_LEVEL.to_owned(),
            configs_hash: fnv1a64(b"gwe test-scene configs v1"),
            geom_hash: fnv1a64(b"gwe test-scene geom v1"),
            cform_hash: fnv1a64(b"gwe test-scene cform v1"),
        }
    }

    /// Combined fingerprint hash of the three file hashes (`level_fingerprint` value).
    pub fn combined_hash(&self) -> u64 {
        let mut hasher = Fnv1a64::new();
        hasher.update(&self.configs_hash.to_le_bytes());
        hasher.update(&self.geom_hash.to_le_bytes());
        hasher.update(&self.cform_hash.to_le_bytes());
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
            "level '{}' | configs {:#018x} geom {:#018x} cform {:#018x} combined {:#018x}",
            self.name,
            self.configs_hash,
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

/// Computes the identity of `level` under `<root>/gamedata` (see the module docs for the files
/// that are hashed). Missing files are reported with the full path.
pub fn level_identity(root: &str, level: &str) -> Result<LevelIdentity, String> {
    validate_level_name(level)?;
    let gamedata = Path::new(root).join("gamedata");
    let level_dir = gamedata.join("levels").join(level);
    let geom_path = level_dir.join("level.geom");
    let cform_path = level_dir.join("level.cform");
    let level_ltx = level_dir.join("level.ltx");
    let system_ltx = gamedata.join("configs").join("system.ltx");

    let geom_hash =
        hash_file(&geom_path).map_err(|error| format!("level '{level}': {error}"))?;
    let cform_hash =
        hash_file(&cform_path).map_err(|error| format!("level '{level}': {error}"))?;
    let mut configs = Fnv1a64::new();
    hash_file_into(&level_ltx, &mut configs)
        .map_err(|error| format!("level '{level}': {error}"))?;
    hash_file_into(&system_ltx, &mut configs)
        .map_err(|error| format!("level '{level}': {error}"))?;
    Ok(LevelIdentity {
        name: level.to_owned(),
        configs_hash: configs.finish(),
        geom_hash,
        cform_hash,
    })
}

/// Pure helper: `(level name, combined fingerprint hash)` of `level` under `root`.
#[allow(dead_code)] // public session API; exercised by the fingerprint tests and callers of the module
pub fn level_fingerprint(root: &str, level: &str) -> Result<(String, u64), String> {
    let identity = level_identity(root, level)?;
    let hash = identity.combined_hash();
    Ok((identity.name, hash))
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
    peer: PeerId,
    name: String,
}

/// A transport-connected peer that has not sent a valid `ClientHello` yet.
#[derive(Clone, Copy, Debug)]
struct PendingClient {
    since: Instant,
}

/// Active host/client session driven by the frame loop (`poll` every frame).
pub struct NetSession {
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
        let name = validate_name(&cfg.name).map_err(|error| format!("bad name: {error}"))?;
        let now = Instant::now();
        match cfg.role {
            NetRole::Host => {
                let max_clients = cfg.max_clients.clamp(1, MAX_CLIENTS_LIMIT);
                let bind = format!("0.0.0.0:{}", cfg.port);
                let mut transport_config = TransportConfig::new().with_max_peers(max_clients);
                transport_config.half_open_timeout_ms = HALF_OPEN_TIMEOUT_MS;
                let transport = UdpTransport::bind_with(&bind, transport_config)
                    .map_err(|error| format!("bind {bind}: {error}"))?;
                let stats = transport.stats();
                let session = Self {
                    role: NetRole::Host,
                    name: name.clone(),
                    identity: cfg.identity,
                    transport,
                    connect_addr: String::new(),
                    closed: false,
                    fatal: None,
                    max_clients,
                    clients: Vec::new(),
                    pending: HashMap::new(),
                    rejected: HashMap::new(),
                    server_tick: 0,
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
                    host_rep: replication::HostReplication::new(rep_config),
                    client_rep: replication::ClientReplication::new(),
                };
                let addr = session
                    .transport
                    .local_addr()
                    .unwrap_or_else(|| bind.clone());
                session.emit_info(&format!(
                    "net: listening on {addr} (udp, max clients {max_clients}, name '{name}', {})",
                    session.identity.summary_line()
                ));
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
                let transport = UdpTransport::connect_with(&addr, TransportConfig::new())
                    .map_err(|error| format!("connect {addr}: {error}"))?;
                let stats = transport.stats();
                let session = Self {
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
                    host_rep: replication::HostReplication::new(rep_config),
                    client_rep: replication::ClientReplication::new(),
                };
                session.emit_info(&format!(
                    "net: connecting to {addr} (name '{name}', {})",
                    session.identity.summary_line()
                ));
                Ok(session)
            }
        }
    }

    /// Starts a host session on `0.0.0.0:<port>` (`0` = ephemeral port, tests).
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
            "net: status {role} ({phase}) | peers {peers}/{max_clients} | rtt {rtt:.2} ms | pps tx {tx_pps:.1} rx {rx_pps:.1} | drops {drops} | bytes tx {tx_bytes} rx {rx_bytes} | level '{level}' | objs {objects}",
            phase = self.phase_label(),
            rtt = self.rtt_sample_ms(),
            drops = stats.dropped,
            tx_bytes = stats.bytes_sent,
            rx_bytes = stats.bytes_recv,
            level = self.identity.name,
        )
    }

    /// Current one-line status (console `net` command; the same line is logged every second).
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
        }
    }

    // ---- polling --------------------------------------------------------------------

    /// Polls the socket (non-blocking): receives datagrams/events, runs the app-level handshake,
    /// ping/pong, timers and the periodic status line. Cheap to call every frame.
    pub fn poll(&mut self) {
        if self.closed {
            return;
        }
        let now = Instant::now();
        let mut events: Vec<NetEvent> = Vec::new();
        self.transport.poll(&mut events);
        for event in events {
            match self.role {
                NetRole::Host => self.handle_host_event(event, now),
                NetRole::Client => self.handle_client_event(event, now),
            }
        }
        match self.role {
            NetRole::Host => self.host_timers(now),
            NetRole::Client => self.client_timers(now),
        }
        self.expire_pings(now);
        self.status_timer(now);
    }

    fn send(&mut self, peer: PeerId, channel: Channel, message: &NetMessage) -> Result<(), String> {
        let bytes = message.encode_envelope();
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
                if let Some(index) = self.clients.iter().position(|client| client.peer == peer) {
                    let client = self.clients.remove(index);
                    self.host_rep.client_left(peer);
                    self.rtt_ms.remove(&peer);
                    self.emit_info(&format!(
                        "net: client '{}' left (peer {}, {})",
                        client.name,
                        peer.raw(),
                        reason
                    ));
                } else if self.pending.remove(&peer).is_some() {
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

    fn handle_host_data(&mut self, peer: PeerId, _channel: Channel, payload: Vec<u8>, now: Instant) {
        let message = match NetMessage::decode_envelope(&payload) {
            Ok(message) => message,
            Err(error) => {
                log::warn!("net: bad message from peer {}: {error}", peer.raw());
                return;
            }
        };
        match message {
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
                if self.clients.len() >= self.max_clients {
                    let reject = ServerReject::new(
                        RejectCode::ServerFull,
                        format!("server full ({} clients)", self.max_clients),
                    );
                    self.reject_client(peer, &client_name, reject, now);
                    return;
                }
                let expected = self.identity.fingerprint();
                match hello.check_against(PROTOCOL_VERSION, &expected) {
                    Ok(()) => {
                        self.pending.remove(&peer);
                        self.clients
                            .push(JoinedClient { peer, name: client_name.clone() });
                        self.host_rep.client_joined(peer);
                        self.rtt_ms.entry(peer).or_insert(0.0);
                        self.send_welcome(peer);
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
                    }
                    Err(reject) => self.reject_client(peer, &client_name, reject, now),
                }
            }
            NetMessage::Disconnect(disconnect) => {
                if let Some(index) = self.clients.iter().position(|client| client.peer == peer) {
                    let client = self.clients.remove(index);
                    self.host_rep.client_left(peer);
                    self.rtt_ms.remove(&peer);
                    self.emit_info(&format!(
                        "net: client '{}' left (peer {}, {})",
                        client.name,
                        peer.raw(),
                        disconnect.reason
                    ));
                    self.transport.disconnect(peer);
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
            other => log::debug!(
                "net: host ignoring message tag {} from peer {}",
                other.tag(),
                peer.raw()
            ),
        }
    }

    fn send_welcome(&mut self, peer: PeerId) {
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
                if peer != PeerId::SERVER {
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

    fn handle_client_data(&mut self, _channel: Channel, payload: Vec<u8>, now: Instant) {
        let message = match NetMessage::decode_envelope(&payload) {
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
            NetMessage::Disconnect(disconnect) => {
                if matches!(self.phase, Some(ClientPhase::Connected)) {
                    self.phase = Some(ClientPhase::Failed);
                    self.fail(format!("disconnected by host: {}", disconnect.reason));
                }
            }
            other => log::debug!("net: client ignoring message tag {}", other.tag()),
        }
    }


    /// Applies a snapshot delta to the client replica and answers with `SnapshotAck` (and
    /// `SnapshotRequest` when the replica has no usable baseline).
    fn handle_client_delta(&mut self, delta: SnapshotDelta) {
        let outcome = self.client_rep.apply(&delta);
        if outcome.applied {
            log::debug!(
                "net: snapshot applied (tick {}, full {}, spawns {}, despawns {}, objects {})",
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
                "net: snapshot baseline lost, requesting a full snapshot (tick {})",
                self.client_rep.tick().raw()
            );
            if let Err(error) = self.send(PeerId::SERVER, Channel::ReliableUnordered, &request) {
                log::warn!("net: snapshot request to host failed: {error}");
            }
        }
    }
    fn send_hello(&mut self, now: Instant) {
        let hello = NetMessage::ClientHello(ClientHello {
            protocol: PROTOCOL_VERSION,
            level: self.identity.name.clone(),
            configs_hash: self.identity.configs_hash,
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
        self.closed = true;
        let now = Instant::now();
        match self.role {
            NetRole::Host => {
                let disconnect = NetMessage::Disconnect(Disconnect {
                    reason: "host shutting down".to_owned(),
                });
                let bytes = disconnect.encode_envelope();
                let peers: Vec<PeerId> = self.clients.iter().map(|client| client.peer).collect();
                for peer in peers {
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
                    let disconnect = NetMessage::Disconnect(Disconnect {
                        reason: "client quit".to_owned(),
                    });
                    let bytes = disconnect.encode_envelope();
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
    }

    // ---- replication (wave 22A) -----------------------------------------------------

    /// Effective replication tuning.
    pub fn replication_config(&self) -> replication::ReplicationConfig {
        self.host_rep.config()
    }

    /// Host: publishes `objects` at `tick` to every joined client now (no wall-clock gate) and
    /// sends the resulting snapshot deltas. No-op on a client or closed session.
    pub fn replicate_tick(&mut self, tick: Tick, objects: &[replication::ReplicatedObject]) {
        if self.closed || self.role != NetRole::Host {
            return;
        }
        let outgoing = self.host_rep.replicate(tick, objects);
        for message in outgoing {
            if let Err(error) = self.send(message.peer, message.channel, &message.message) {
                log::debug!(
                    "net: replication send to peer {} failed: {error}",
                    message.peer.raw()
                );
            }
        }
    }

    /// Host: wall-clock paced replication of the simulation world (20 Hz by default). Cheap
    /// no-op between publishes, on a client and when no client is joined.
    pub fn replicate_world_sim(&mut self, sim: &gwe_headless::sim::WorldSim) {
        if self.closed || self.role != NetRole::Host || self.host_rep.client_count() == 0 {
            return;
        }
        if !self.host_rep.publish_due(Instant::now()) {
            return;
        }
        let objects = replication::objects_from_sim(sim);
        self.replicate_tick(Tick::new(sim.tick), &objects);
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

    /// Client: replication counters.
    pub fn client_replication_stats(&self) -> replication::ClientReplicationStats {
        self.client_rep.stats()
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

    /// Tick of the client replica (`0` before the first full snapshot).
    pub fn replicated_tick(&self) -> Tick {
        self.client_rep.tick()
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
    use super::*;

    fn test_identity(name: &str) -> LevelIdentity {
        LevelIdentity {
            name: name.to_owned(),
            configs_hash: 0x1111_2222_3333_4444,
            geom_hash: 0x5555_6666_7777_8888,
            cform_hash: 0x9999_aaaa_bbbb_cccc,
        }
    }

    /// Builds the `--connect` target of a host bound to an ephemeral port (`0.0.0.0:<port>`).
    fn loopback_addr(host: &NetSession) -> String {
        let addr = host.local_addr().expect("host local address");
        addr.replace("0.0.0.0", "127.0.0.1")
    }

    /// Polls both sessions until `done` returns `true` (or ~1 s timeout).
    fn pump(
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
}
