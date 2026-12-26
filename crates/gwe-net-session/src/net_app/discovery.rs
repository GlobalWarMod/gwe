//! Wave 23C: LAN server discovery — `GWE1` UDP beacon (broadcast + loopback) and the
//! client-side [`LanDiscovery`] / [`discover`] API.
//!
//! Beacon datagram (little-endian unless noted, max [`MAX_BEACON_BYTES`]):
//!
//! | offset | size | field |
//! |---|---|---|
//! | 0 | 4 | magic `GWE1` |
//! | 4 | 1 | beacon format version ([`BEACON_VERSION`] = 2; 1 still decoded) |
//! | 5 | 2 | wire protocol ([`gwe_net::PROTOCOL_VERSION`]) |
//! | 7 | 2 | game UDP port of the server (`1..=65535`) |
//! | 9 | 2 | max clients (`1..=64`) |
//! | 11 | 2 | joined players (`0..=max_clients`) |
//! | 13 | 2 | v2: reserved slots (held reconnect sessions, `0..=max_clients - players`) |
//! | 15 | 2 | v2: slots a fresh join can take right now (`max_clients - players - reserved`) |
//! | 17 | 8 | v2: combined level fingerprint hash (`LevelIdentity::combined_hash`) |
//! | 25 | 8 | v2: server instance id (dedup key across interfaces) |
//! | 33 | 1 + n | v2: server name length + UTF-8 (`1..=128` bytes, no control chars) |
//! | .. | 1 + m | v2: level name length + UTF-8 (`1..=128` bytes, no control chars/path separators) |
//!
//! Version 1 ([`BEACON_VERSION_V1`]) is the original 29-byte header: it carries only the
//! joined count (`players`, hash at offset 13), without reserved/available slots. It is
//! still accepted on decode (`reserved = 0`, `available = max_clients - players`).
//!
//! Plan 66 C4: admission counts held reconnect sessions as occupied slots (joined +
//! reserved), so the advertised joined count alone never guarantees that a new player can
//! join: [`Beacon::reserved`] and [`Beacon::available`] are transmitted separately from
//! [`Beacon::players`] and [`LanServer::joinable`] exposes the joinable count.
//!
//! A typical beacon is ~55 bytes (`gwe-dedicated` / `factory`); sent once per
//! [`DEFAULT_BEACON_INTERVAL_MS`] (1 Hz) to `255.255.255.255:<lan_port>` and to
//! `127.0.0.1:<lan_port>` (loopback delivery for same-machine discovery). When the beacon is
//! disabled (`[server] lan_beacon = false`, the default) no socket is created and no timer
//! runs — zero overhead.
//!
//! [`LanDiscovery`] binds `0.0.0.0:<lan_port>` (`DEFAULT_LAN_PORT` 27016), polls
//! non-blockingly with strict packet validation (fuzz-safe: bounded lengths/counts, exact
//! size, magic/version/protocol checks), rate-limits per source IP
//! ([`RATE_LIMIT_PER_SEC`] datagrams/s), dedups by `(source IP, advertised port)` (updating
//! `last_seen`) and expires entries older than the TTL ([`DEFAULT_TTL_MS`] 3 s). The list is
//! capped at [`MAX_SERVERS`].

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket};
use std::time::Duration;

use gwe_net::{NetReader, NetWriter, PROTOCOL_VERSION};

/// Beacon magic prefix (`GWE1`).
pub const BEACON_MAGIC: [u8; 4] = *b"GWE1";
/// Current beacon format version (`2`: joined, reserved and available slots).
pub const BEACON_VERSION: u8 = 2;
/// Legacy beacon format version (`1`: joined count only; still decoded).
pub const BEACON_VERSION_V1: u8 = 1;
/// Default LAN beacon/discovery UDP port (`[server] lan_port`).
pub const DEFAULT_LAN_PORT: u16 = 27016;
/// Default beacon interval (1 Hz).
pub const DEFAULT_BEACON_INTERVAL_MS: u64 = 1000;
/// Default discovery entry TTL (3 missed beacons).
pub const DEFAULT_TTL_MS: u64 = 3000;
/// Maximum beacon datagram length.
pub const MAX_BEACON_BYTES: usize = 320;
/// Maximum byte length of the server/level text fields in a beacon.
pub const MAX_BEACON_TEXT_BYTES: usize = 128;
/// Maximum number of servers kept by one [`LanDiscovery`].
pub const MAX_SERVERS: usize = 64;
/// Maximum datagrams processed in one [`LanDiscovery::poll`].
pub const MAX_PACKETS_PER_POLL: usize = 256;
/// Per-source-IP datagram rate limit (packets per one-second window).
pub const RATE_LIMIT_PER_SEC: u32 = 16;
/// Smallest accepted max-clients value in a beacon.
pub const MIN_BEACON_CLIENTS: u16 = 1;
/// Largest accepted max-clients value in a beacon (matches `NetSession` limits).
pub const MAX_BEACON_CLIENTS: u16 = 64;

/// Beacon encoding/validation error (never panics on hostile input).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BeaconError {
    /// Packet shorter than the fixed header.
    TooShort,
    /// Wrong magic prefix.
    BadMagic,
    /// Unknown beacon format version.
    UnsupportedVersion(u8),
    /// Packet too long (`> MAX_BEACON_BYTES`).
    TooLarge,
    /// Field runs past the end of the packet.
    Truncated,
    /// Bytes left after the last field.
    Trailing,
    /// Invalid server/level text (empty, control chars, too long, path separators).
    InvalidText(&'static str),
    /// Game port is `0`.
    InvalidPort,
    /// `max_clients` outside `1..=64`.
    InvalidClients,
    /// `players > max_clients` (or `players + reserved > max_clients`).
    PlayersExceedClients,
    /// v2: the advertised available slots do not match `max_clients - players - reserved`.
    SlotsInconsistent,
}

impl std::fmt::Display for BeaconError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            BeaconError::TooShort => f.write_str("beacon too short"),
            BeaconError::BadMagic => f.write_str("bad beacon magic (expected GWE1)"),
            BeaconError::UnsupportedVersion(v) => write!(f, "unsupported beacon version {v}"),
            BeaconError::TooLarge => f.write_str("beacon too large"),
            BeaconError::Truncated => f.write_str("truncated beacon field"),
            BeaconError::Trailing => f.write_str("trailing bytes in beacon"),
            BeaconError::InvalidText(what) => write!(f, "invalid beacon text: {what}"),
            BeaconError::InvalidPort => f.write_str("invalid beacon port (0)"),
            BeaconError::InvalidClients => f.write_str("invalid beacon max_clients"),
            BeaconError::PlayersExceedClients => {
                f.write_str("beacon players exceed max_clients")
            }
            BeaconError::SlotsInconsistent => {
                f.write_str("beacon available slots contradict players/reserved")
            }
        }
    }
}

/// One `GWE1` LAN beacon payload.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Beacon {
    /// Wire protocol of the server ([`PROTOCOL_VERSION`]).
    pub protocol: u16,
    /// Server game UDP port (`--port` / `[server] port`).
    pub port: u16,
    /// Configured client slots.
    pub max_clients: u16,
    /// Joined clients right now.
    pub players: u16,
    /// Plan 66 C4: slots temporarily reserved for reconnect (held grace sessions). Not
    /// joinable by anyone else; admission counts them as occupied.
    pub reserved: u16,
    /// Combined level fingerprint hash ([`crate::net_app::LevelIdentity::combined_hash`]).
    pub level_hash: u64,
    /// Server instance id (dedup key; changes on restart).
    pub instance: u64,
    /// Server display name.
    pub name: String,
    /// Level name.
    pub level: String,
}

impl Beacon {
    /// Builds a beacon for `PROTOCOL_VERSION` with the given server fields (no reserved
    /// slots; use [`Self::set_slots`] to advertise held reconnect sessions).
    pub fn new(
        port: u16,
        max_clients: usize,
        players: usize,
        level_hash: u64,
        instance: u64,
        name: &str,
        level: &str,
    ) -> Self {
        let max_clients = max_clients
            .clamp(MIN_BEACON_CLIENTS as usize, MAX_BEACON_CLIENTS as usize);
        Self {
            protocol: PROTOCOL_VERSION as u16,
            port,
            max_clients: max_clients as u16,
            players: players.min(max_clients) as u16,
            reserved: 0,
            level_hash,
            instance,
            name: name.to_owned(),
            level: level.to_owned(),
        }
    }

    /// Plan 66 C4: sets the slot accounting of the advertised host from a
    /// [`NetSession::slot_availability`](crate::net_app::NetSession::slot_availability):
    /// joined clients and slots temporarily reserved for reconnect. The joinable count
    /// ([`Self::available`]) is derived and transmitted as its own field.
    pub fn set_slots(&mut self, joined: usize, reserved: usize) {
        let max = self
            .max_clients
            .clamp(MIN_BEACON_CLIENTS, MAX_BEACON_CLIENTS) as usize;
        let joined = joined.min(max);
        let reserved = reserved.min(max - joined);
        self.players = joined as u16;
        self.reserved = reserved as u16;
    }

    /// Slots a fresh join can take right now (`max_clients - players - reserved`).
    /// A zero value means a new client would be refused even if `players < max_clients`.
    pub fn available(&self) -> u16 {
        let max = self
            .max_clients
            .clamp(MIN_BEACON_CLIENTS, MAX_BEACON_CLIENTS);
        let players = self.players.min(max);
        let reserved = self.reserved.min(max - players);
        max - players - reserved
    }

    /// Serialises the beacon (validates the text fields; invalid fields are truncated to a
    /// safe placeholder so a running server always advertises a parseable beacon).
    pub fn encode(&self) -> Vec<u8> {
        let name = sanitize_text(&self.name, false);
        let level = sanitize_text(&self.level, true);
        let max_clients = self
            .max_clients
            .clamp(MIN_BEACON_CLIENTS, MAX_BEACON_CLIENTS);
        let players = self.players.min(max_clients);
        let reserved = self.reserved.min(max_clients - players);
        let available = max_clients - players - reserved;
        let mut w = NetWriter::with_capacity(64);
        w.write_raw(&BEACON_MAGIC);
        w.write_u8(BEACON_VERSION);
        w.write_u16_le(self.protocol);
        w.write_u16_le(self.port);
        w.write_u16_le(max_clients);
        w.write_u16_le(players);
        w.write_u16_le(reserved);
        w.write_u16_le(available);
        w.write_u64_le(self.level_hash);
        w.write_u64_le(self.instance);
        w.write_bytes(name.as_bytes());
        w.write_bytes(level.as_bytes());
        w.into_vec()
    }

    /// Parses and strictly validates a beacon datagram (fuzz-safe: no allocation based on
    /// unchecked counts, bounded text fields, exact length check). Version 1 beacons are
    /// still accepted: they carry no reserved slots (`reserved = 0`, `available` derived).
    pub fn decode(bytes: &[u8]) -> Result<Beacon, BeaconError> {
        if bytes.len() > MAX_BEACON_BYTES {
            return Err(BeaconError::TooLarge);
        }
        // 4 magic + 1 version (+ 2 protocol + 2 port + 2 max + 2 players [+ 2 reserved + 2
        // available]) + 8 hash + 8 instance
        const HEADER_V1: usize = 29;
        const HEADER_V2: usize = 33;
        if bytes.len() < HEADER_V1 + 2 {
            return Err(BeaconError::TooShort);
        }
        if bytes[0..4] != BEACON_MAGIC {
            return Err(BeaconError::BadMagic);
        }
        let version = bytes[4];
        if version != BEACON_VERSION && version != BEACON_VERSION_V1 {
            return Err(BeaconError::UnsupportedVersion(version));
        }
        if version == BEACON_VERSION && bytes.len() < HEADER_V2 + 2 {
            return Err(BeaconError::TooShort);
        }
        let mut r = NetReader::new(&bytes[5..]);
        let protocol = r.read_u16_le().map_err(|_| BeaconError::Truncated)?;
        let port = r.read_u16_le().map_err(|_| BeaconError::Truncated)?;
        if port == 0 {
            return Err(BeaconError::InvalidPort);
        }
        let max_clients = r.read_u16_le().map_err(|_| BeaconError::Truncated)?;
        if !(MIN_BEACON_CLIENTS..=MAX_BEACON_CLIENTS).contains(&max_clients) {
            return Err(BeaconError::InvalidClients);
        }
        let players = r.read_u16_le().map_err(|_| BeaconError::Truncated)?;
        if players > max_clients {
            return Err(BeaconError::PlayersExceedClients);
        }
        let (reserved, available) = if version == BEACON_VERSION {
            let reserved = r.read_u16_le().map_err(|_| BeaconError::Truncated)?;
            if u32::from(players) + u32::from(reserved) > u32::from(max_clients) {
                return Err(BeaconError::PlayersExceedClients);
            }
            let available = r.read_u16_le().map_err(|_| BeaconError::Truncated)?;
            if available != max_clients - players - reserved {
                return Err(BeaconError::SlotsInconsistent);
            }
            (reserved, Some(available))
        } else {
            (0, None)
        };
        let level_hash = r.read_u64_le().map_err(|_| BeaconError::Truncated)?;
        let instance = r.read_u64_le().map_err(|_| BeaconError::Truncated)?;
        let name = read_text(&mut r, "server name", false)?;
        let level = read_text(&mut r, "level name", true)?;
        if !r.is_empty() {
            return Err(BeaconError::Trailing);
        }
        let beacon = Beacon {
            protocol,
            port,
            max_clients,
            players,
            reserved,
            level_hash,
            instance,
            name,
            level,
        };
        if let Some(available) = available {
            debug_assert_eq!(beacon.available(), available);
        }
        Ok(beacon)
    }
}

fn read_text(r: &mut NetReader<'_>, what: &'static str, level: bool) -> Result<String, BeaconError> {
    let raw = r
        .read_bytes(what, MAX_BEACON_TEXT_BYTES)
        .map_err(|_| BeaconError::InvalidText(what))?;
    if raw.is_empty() {
        return Err(BeaconError::InvalidText(what));
    }
    let text = std::str::from_utf8(raw).map_err(|_| BeaconError::InvalidText(what))?;
    validate_text(text, level).map_err(|_| BeaconError::InvalidText(what))?;
    Ok(text.to_owned())
}

fn validate_text(text: &str, level: bool) -> Result<(), ()> {
    let trimmed = text.trim();
    if trimmed.is_empty() || trimmed != text {
        return Err(());
    }
    if text.len() > MAX_BEACON_TEXT_BYTES || text.chars().any(|c| c.is_control()) {
        return Err(());
    }
    if level
        && (text == "."
            || text == ".."
            || text.contains('/')
            || text.contains('\\'))
    {
        return Err(());
    }
    Ok(())
}

/// Best-effort text cleanup for encoding (matches `NetSession` name rules: ≤ 32 chars, no
/// control chars; level keeps path separators out).
fn sanitize_text(text: &str, level: bool) -> String {
    let cleaned: String = text
        .chars()
        .filter(|c| !c.is_control() && !(level && (*c == '/' || *c == '\\')))
        .take(32)
        .collect();
    let trimmed = cleaned.trim();
    if trimmed.is_empty() || trimmed == "." || trimmed == ".." {
        return if level { "unknown".to_owned() } else { "server".to_owned() };
    }
    trimmed.chars().take(MAX_BEACON_TEXT_BYTES).collect()
}

// ---------------------------------------------------------------------------------------------
// Beacon broadcaster (server side)
// ---------------------------------------------------------------------------------------------

/// UDP sender of `GWE1` beacons (`[server] lan_beacon = true`).
///
/// Binds an ephemeral UDP socket (`0.0.0.0:0`), enables broadcast and sends the encoded
/// beacon to `255.255.255.255:<lan_port>` and `127.0.0.1:<lan_port>` when due. Without
/// `tick` the broadcaster does nothing; without an instance (beacon disabled) the dedicated
/// server holds `None` and pays one branch per tick.
pub struct LanBeacon {
    socket: UdpSocket,
    lan_port: u16,
    next_due_ms: u64,
    sent: u64,
    bytes: u64,
    errors: u64,
}

impl LanBeacon {
    /// Creates the beacon socket targeting `lan_port` (`1..=65535`).
    pub fn start(lan_port: u16) -> Result<Self, String> {
        if lan_port == 0 {
            return Err("LAN beacon port must be non-zero".to_owned());
        }
        let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))
            .map_err(|error| format!("bind LAN beacon socket: {error}"))?;
        socket
            .set_broadcast(true)
            .map_err(|error| format!("enable UDP broadcast: {error}"))?;
        socket
            .set_nonblocking(true)
            .map_err(|error| format!("nonblocking LAN beacon socket: {error}"))?;
        Ok(Self {
            socket,
            lan_port,
            next_due_ms: 0,
            sent: 0,
            bytes: 0,
            errors: 0,
        })
    }

    /// Target LAN discovery port.
    pub fn lan_port(&self) -> u16 {
        self.lan_port
    }

    /// Local socket address (`0.0.0.0:<ephemeral>`).
    pub fn local_addr(&self) -> Option<SocketAddr> {
        self.socket.local_addr().ok()
    }

    /// Beacons sent (one per destination: broadcast + loopback).
    pub fn sent(&self) -> u64 {
        self.sent
    }

    /// Beacon bytes sent (both destinations, encoded payload + UDP/IP headers excluded).
    pub fn bytes(&self) -> u64 {
        self.bytes
    }

    /// Failed datagram sends.
    pub fn errors(&self) -> u64 {
        self.errors
    }

    /// Sends `beacon` when at least `interval_ms` elapsed since the previous send; returns
    /// the payload bytes written this call (`0` when not due). At least one of the two
    /// destinations must succeed; a failing destination is counted in `errors`.
    pub fn tick(&mut self, beacon: &Beacon, now_ms: u64, interval_ms: u64) -> Result<usize, String> {
        let interval = interval_ms.max(100);
        if now_ms < self.next_due_ms {
            return Ok(0);
        }
        self.next_due_ms = now_ms.saturating_add(interval);
        let payload = beacon.encode();
        let mut written = 0usize;
        let mut last_error = None;
        let targets: [(Ipv4Addr, u16); 2] = [
            (Ipv4Addr::LOCALHOST, self.lan_port),
            (Ipv4Addr::BROADCAST, self.lan_port),
        ];
        for (ip, port) in targets {
            match self.socket.send_to(&payload, SocketAddr::from((ip, port))) {
                Ok(n) => {
                    self.sent += 1;
                    self.bytes += n as u64;
                    written += n;
                }
                Err(error) => {
                    self.errors += 1;
                    last_error = Some(format!("send beacon to {ip}:{port}: {error}"));
                }
            }
        }
        if written == 0 {
            return Err(last_error.unwrap_or_else(|| "beacon send failed".to_owned()));
        }
        Ok(written)
    }
}

// ---------------------------------------------------------------------------------------------
// Discovery (client side)
// ---------------------------------------------------------------------------------------------

/// One server discovered on the LAN.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LanServer {
    /// Game endpoint (`<source IP>:<beacon.port>`).
    pub addr: SocketAddr,
    /// Parsed beacon payload.
    pub beacon: Beacon,
    /// Datagram source address (ephemeral sender socket).
    pub source: SocketAddr,
    /// First time this server was seen (`now_ms` clock of the caller).
    pub first_seen_ms: u64,
    /// Last time a beacon from this server was seen.
    pub last_seen_ms: u64,
    /// Beacons merged into this entry (1 = first sighting).
    pub updates: u32,
}

impl LanServer {
    /// Age of the last beacon at `now_ms` (saturating).
    pub fn age_ms(&self, now_ms: u64) -> u64 {
        now_ms.saturating_sub(self.last_seen_ms)
    }

    /// Plan 66 C4: slots a fresh join can take right now according to the last beacon
    /// (`0` = admission would refuse even when `beacon.players < beacon.max_clients`:
    /// the remaining slots are held for reconnect).
    pub fn joinable(&self) -> u16 {
        self.beacon.available()
    }
}

/// Discovery counters.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DiscoveryStats {
    /// Datagrams read from the socket.
    pub packets: u64,
    /// Valid `GWE1` beacons for our protocol version.
    pub valid: u64,
    /// Datagrams rejected by beacon validation.
    pub invalid: u64,
    /// Valid beacons with a different wire protocol version.
    pub ignored_protocol: u64,
    /// Datagrams dropped by the per-source-IP rate limit.
    pub rate_limited: u64,
    /// Valid beacons merged into an existing entry.
    pub deduped: u64,
    /// Entries expired by TTL.
    pub expired: u64,
    /// Valid beacons dropped because `MAX_SERVERS` was reached.
    pub overflow: u64,
    /// Currently tracked servers.
    pub servers: usize,
}

/// Result of binding a discovery listener.
pub struct LanDiscovery {
    socket: UdpSocket,
    lan_port: u16,
    ttl_ms: u64,
    servers: HashMap<(u64, u16), LanServer>,
    /// Per-source-IP `(window_start_ms, count)` rate-limit state.
    rate: HashMap<IpAddr, (u64, u32)>,
    stats: DiscoveryStats,
}

impl LanDiscovery {
    /// Binds `0.0.0.0:<lan_port>` non-blocking.
    pub fn bind(lan_port: u16) -> Result<Self, String> {
        if lan_port == 0 {
            return Err("LAN discovery port must be non-zero".to_owned());
        }
        let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, lan_port))
            .map_err(|error| format!("bind LAN discovery 0.0.0.0:{lan_port}: {error}"))?;
        socket
            .set_nonblocking(true)
            .map_err(|error| format!("nonblocking LAN discovery socket: {error}"))?;
        Ok(Self {
            socket,
            lan_port,
            ttl_ms: DEFAULT_TTL_MS,
            servers: HashMap::new(),
            rate: HashMap::new(),
            stats: DiscoveryStats::default(),
        })
    }

    /// Overrides the entry TTL in milliseconds.
    pub fn with_ttl_ms(mut self, ttl_ms: u64) -> Self {
        self.ttl_ms = ttl_ms.max(1);
        self
    }

    /// Listening port.
    pub fn lan_port(&self) -> u16 {
        self.lan_port
    }

    /// Local bound address (`0.0.0.0:<lan_port>`).
    pub fn local_addr(&self) -> Option<SocketAddr> {
        self.socket.local_addr().ok()
    }

    /// Replaces the TTL after construction.
    pub fn set_ttl_ms(&mut self, ttl_ms: u64) {
        self.ttl_ms = ttl_ms.max(1);
    }

    /// Discovery counters (with the current server count).
    pub fn stats(&self) -> DiscoveryStats {
        let mut stats = self.stats;
        stats.servers = self.servers.len();
        stats
    }

    /// Reads up to [`MAX_PACKETS_PER_POLL`] non-blocking datagrams, validates them,
    /// rate-limits per source IP, dedups and updates the server table. `now_ms` is the
    /// caller's monotonic clock (milliseconds). Returns the number of datagrams consumed.
    pub fn poll(&mut self, now_ms: u64) -> usize {
        let mut buffer = [0u8; MAX_BEACON_BYTES + 64];
        let mut processed = 0usize;
        for _ in 0..MAX_PACKETS_PER_POLL {
            let (len, source) = match self.socket.recv_from(&mut buffer) {
                Ok(received) => received,
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            };
            processed += 1;
            self.stats.packets += 1;
            // Ignore non-IPv4 sources and over-long datagrams (truncated buffer).
            if !source.is_ipv4() || len > MAX_BEACON_BYTES {
                self.stats.invalid += 1;
                continue;
            }
            if !self.allow_source(source.ip(), now_ms) {
                self.stats.rate_limited += 1;
                continue;
            }
            let beacon = match Beacon::decode(&buffer[..len]) {
                Ok(beacon) => beacon,
                Err(_) => {
                    self.stats.invalid += 1;
                    continue;
                }
            };
            if u32::from(beacon.protocol) != PROTOCOL_VERSION {
                self.stats.ignored_protocol += 1;
                continue;
            }
            self.insert(source, beacon, now_ms);
        }
        processed
    }

    fn allow_source(&mut self, ip: IpAddr, now_ms: u64) -> bool {
        let entry = self.rate.entry(ip).or_insert((now_ms, 0));
        if now_ms.saturating_sub(entry.0) >= 1000 {
            *entry = (now_ms, 0);
        }
        if entry.1 >= RATE_LIMIT_PER_SEC {
            return false;
        }
        entry.1 += 1;
        true
    }

    fn insert(&mut self, source: SocketAddr, beacon: Beacon, now_ms: u64) {
        // Dedup key: the server instance id + advertised game port. A broadcast is delivered
        // to local listeners via every interface (LAN IP and loopback), so one server can be
        // seen from several source addresses; the advertised `addr` prefers the loopback
        // sighting on the same machine and keeps the LAN IP for remote clients.
        let key = (beacon.instance, beacon.port);
        if let Some(existing) = self.servers.get_mut(&key) {
            let existing_loopback = existing.addr.ip().is_loopback();
            let new_loopback = source.ip().is_loopback();
            if new_loopback && !existing_loopback {
                existing.addr = SocketAddr::new(source.ip(), beacon.port);
                existing.source = source;
            } else if !new_loopback && !existing_loopback && existing.addr.ip() != source.ip() {
                existing.addr = SocketAddr::new(source.ip(), beacon.port);
                existing.source = source;
            }
            existing.beacon = beacon;
            existing.last_seen_ms = now_ms;
            existing.updates += 1;
            self.stats.deduped += 1;
            return;
        }
        if self.servers.len() >= MAX_SERVERS {
            self.stats.overflow += 1;
            return;
        }
        let addr = SocketAddr::new(source.ip(), beacon.port);
        self.servers.insert(
            key,
            LanServer {
                addr,
                beacon,
                source,
                first_seen_ms: now_ms,
                last_seen_ms: now_ms,
                updates: 1,
            },
        );
        self.stats.valid += 1;
    }

    /// Expires entries older than the TTL and returns the live servers sorted by address.
    pub fn servers(&mut self, now_ms: u64) -> Vec<LanServer> {
        let ttl = self.ttl_ms;
        let before = self.servers.len();
        self.servers
            .retain(|_, server| now_ms.saturating_sub(server.last_seen_ms) <= ttl);
        self.stats.expired += (before - self.servers.len()) as u64;
        let mut list: Vec<LanServer> = self.servers.values().cloned().collect();
        list.sort_by_key(|server| server.addr);
        list
    }

    /// Live servers at `now_ms` without mutating the table on expiry.
    pub fn peek(&self, now_ms: u64) -> Vec<LanServer> {
        let mut list: Vec<LanServer> = self
            .servers
            .values()
            .filter(|server| now_ms.saturating_sub(server.last_seen_ms) <= self.ttl_ms)
            .cloned()
            .collect();
        list.sort_by_key(|server| server.addr);
        list
    }
}

/// Blocking convenience: binds `lan_port`, polls for `timeout` and returns the discovered
/// servers (empty list is not an error). Uses the wall clock for TTL/rate limiting.
pub fn discover(lan_port: u16, timeout: Duration) -> Result<Vec<LanServer>, String> {
    let started = std::time::Instant::now();
    let mut discovery = LanDiscovery::bind(lan_port)?;
    let timeout = timeout.max(Duration::from_millis(1));
    loop {
        let now_ms = started.elapsed().as_millis() as u64;
        discovery.poll(now_ms);
        if started.elapsed() >= timeout {
            return Ok(discovery.servers(now_ms));
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[cfg(test)]
mod tests;
