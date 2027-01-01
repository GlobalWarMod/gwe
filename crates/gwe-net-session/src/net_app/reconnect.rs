//! Wave 23C: client reconnect / session resume within a grace window.
//!
//! Protocol v4 compatible extension (new message tags only, see `gwe-net` `messages.rs`):
//!
//! * [`NetMessage::ResumeHello`] (tag 16, client -> server, reliable ordered, sent right before
//!   `ClientHello`): `token == 0` asks the server to issue a session token for a fresh join;
//!   `token != 0` asks to resume a previous session.
//! * [`NetMessage::SessionToken`] (tag 17, server -> client, reliable ordered, sent right
//!   after `ServerWelcome`): the issued token or the resume confirmation (`resumed`,
//!   `previous_peer`).
//!
//! Old v4 peers never send `ResumeHello`, so the server never sends `SessionToken` to them
//! and their behaviour (immediate leave on disconnect) is unchanged.
//!
//! Host state: clients that requested a token keep their authoritative player state
//! (`ServerPlayers`, controller/queue/input seq), intent authority (`ServerAuthority`: ammo,
//! reload timer, rate tokens, last intent `seq`, inventory, picked-up items) and name for
//! [`ReconnectState::grace`] seconds (default 45 s, `[server] reconnect_grace_s = 0`
//! disables). On drop the peer is removed from the connected client list and its replication
//! state is dropped, but no despawn is broadcast and its player/authority state is held; a
//! reconnect with the matching token re-keys that state onto the new transport peer, forces
//! a full snapshot ([`NetSession`] replication `client_joined`) and cancels the pending
//! despawn. When the grace expires the held state is finalized as a normal leave (despawn
//! broadcast, `leave_count`). Unknown/expired tokens fall back to a fresh join + new token;
//! a token that is still active on a joined peer is rejected (`ServerReject`, code `Other`).
//! Because the last intent `seq` and input watermark are kept, duplicate or late packets
//! from the old session are rejected/stale after the resume.
//!
//! Plan 66 C1 (atomic return with reused transport ids): transport peer ids are handed out
//! from the lowest free number, so a returning client can be assigned an id that still names
//! another held session. Every mapping of a session (player simulation: controller, capsule,
//! spawn reservation; intent authority: actions, inventory, item ownership; telemetry) is
//! therefore checked first and re-keyed atomically (`NetSession::host_perform_resume`,
//! `NetSession::host_release_colliding_grace`): a colliding held session is parked under a
//! free high id (its record keeps its token, name and grace deadline), and a refusal leaves
//! both sessions exactly as they were, does not confirm the resume and does not move the
//! counters. Each grace record carries a monotonic `generation`; delayed work (expiry,
//! parking, publishing) names the record by generation and never by the transport peer id,
//! so a delayed deadline can never delete a live player that reused the number.
//!
//! Plan 66 C2 (input stream continuation): a resume discards the accepted-but-unapplied
//! commands of the broken connection (`ServerPlayers::resume_input_stream`), so the
//! accepted boundary equals the applied boundary the host announces in the authoritative
//! `PlayerState.acked_seq`; the returning client continues its numbering at `acked_seq + 1`
//! (`ClientPredictor::try_sync`) and sequence comparisons are wrap-safe around `u32::MAX`.
//! The intent boundary (`ServerAuthority::peer_intent_boundary`) is kept across the resume
//! for the same reason; no protocol v5 message carries it to the client, so the caller that
//! owns the intent counter continues it (replays of old numbers stay duplicate).

use std::collections::HashMap;
use std::time::{Duration, Instant};

use gwe_net::{Channel, NetMessage, PeerId, ResumeHello, RejectCode, ServerReject, SessionToken};

use super::NetSession;

mod cache;

/// Default host reconnect grace window (`[server] reconnect_grace_s`).
pub const DEFAULT_RECONNECT_GRACE_S: u32 = 45;
/// Maximum accepted reconnect grace window in seconds.
pub const MAX_RECONNECT_GRACE_S: u32 = 600;

/// Host-side counters of the reconnect layer.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ReconnectStats {
    /// Session tokens issued to fresh joins.
    pub tokens_issued: u64,
    /// Successful resumes (state restored, full snapshot forced).
    pub resumed: u64,
    /// Grace entries finalized as expired leaves.
    pub expired: u64,
    /// Resume attempts rejected (duplicate/active token).
    pub rejected: u64,
    /// Plan 66 C1: resume/parking relocations refused before any state changed.
    pub relocation_failures: u64,
    /// Grace entries currently held (disconnected, awaiting resume).
    pub active_grace: usize,
}

/// Plan 66 C4: client-slot accounting of a host at one instant (admission and LAN beacon).
///
/// A joined client and a held reconnect session both occupy a slot: admission refuses a
/// fresh join when `joined + reserved >= max_clients`, so the advertised player count
/// alone never guarantees that a new player can join.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SlotAvailability {
    /// Configured client slots (`--max-clients`).
    pub max_clients: usize,
    /// Joined clients right now.
    pub joined: usize,
    /// Slots reserved for reconnect (held grace sessions; not joinable by anyone else).
    pub reserved: usize,
    /// Slots a fresh join can take right now (`max_clients - joined - reserved`).
    pub available: usize,
}

/// A disconnected client whose player/authority state is held for a reconnect.
#[derive(Clone, Debug)]
pub(super) struct GraceEntry {
    pub(super) token: u64,
    pub(super) name: String,
    pub(super) peer: PeerId,
    /// Plan 66 C1: generation of this record. Delayed work (expiry, relocation, parking)
    /// names the record by generation, so a transport peer id reused by another player can
    /// never make it act on a different session.
    pub(super) generation: u64,
    pub(super) disconnected_at: Instant,
    pub(super) deadline: Instant,
}

/// Wave 44E: one held reconnect session as stored in a server save (`Players` section):
/// session token, client name, peer id and the remaining grace time in milliseconds.
#[derive(Clone, Debug, PartialEq)]
pub struct SavedGraceEntry {
    /// Session resume token (`!= 0`).
    pub token: u64,
    /// Client name shown in the logs.
    pub name: String,
    /// Peer id the held player/authority state is keyed by.
    pub peer: PeerId,
    /// Grace time left at the moment of the save (milliseconds, `<= MAX_RECONNECT_GRACE_S * 1000`).
    pub remaining_ms: u64,
}

/// Result of deciding how a validated `ClientHello` should join.
pub(super) enum JoinDecision {
    /// Resume the held session bound to the presented token.
    Resumed,
    /// Fresh join (no token, unknown/expired token, or old client without resume support).
    Fresh,
    /// Duplicate/active token: reject the handshake.
    Rejected(ServerReject),
}

/// Reconnect/resume state kept inside [`NetSession`] (host and client halves).
pub struct ReconnectState {
    /// Host: reconnect grace window (`Duration::ZERO` disables holding state).
    grace: Duration,
    /// Host: `ResumeHello` tokens received from transport peers, awaiting `ClientHello`.
    pending_resume: HashMap<PeerId, u64>,
    /// Host: joined peers that own a session token (`peer -> token`).
    client_tokens: HashMap<PeerId, u64>,
    /// Host: disconnected peers held for resume.
    pub(super) grace_entries: Vec<GraceEntry>,
    /// Host: generation assigned to the next [`GraceEntry`] (`0` is never used).
    next_generation: u64,
    /// Only application clients opt into automatic reconnection.
    cache_key: Option<String>,
    pub(super) retry_at: Option<Instant>,
    retries: u8,
    /// Host: reconnect counters.
    pub(super) stats: ReconnectStats,
    // ---- client half ---------------------------------------------------------------
    /// Client: resume capability requested (`enable_session_resume`/`resume_with_token`).
    enabled: bool,
    /// Client: token to present in `ResumeHello` (`None` = ask for a new one, `0` not used).
    resume_token: Option<u64>,
    /// Client: last token issued/confirmed by the server.
    session_token: Option<u64>,
    /// Client: previous peer id when the last join was a resume.
    resumed_from: Option<PeerId>,
}

impl Default for ReconnectState {
    fn default() -> Self {
        Self {
            grace: Duration::from_secs(u64::from(DEFAULT_RECONNECT_GRACE_S)),
            pending_resume: HashMap::new(),
            client_tokens: HashMap::new(),
            grace_entries: Vec::new(),
            next_generation: 1,
            cache_key: None,
            retry_at: None,
            retries: 0,
            stats: ReconnectStats::default(),
            enabled: false,
            resume_token: None,
            session_token: None,
            resumed_from: None,
        }
    }
}

impl ReconnectState {
    /// Host: generates the next non-zero session token.
    fn next_token(&mut self) -> u64 {
        loop {
            let token = getrandom::u64().unwrap_or(0);
            if token == 0 {
                // Refuse to issue a predictable credential on RNG failure.
                return 0;
            }
            if self.find_grace(token).is_none() && !self.client_tokens.values().any(|t| *t == token) {
                return token;
            }
        }
    }

    fn find_grace(&self, token: u64) -> Option<usize> {
        self.grace_entries
            .iter()
            .position(|entry| entry.token == token)
    }

    /// Host: allocates a fresh non-zero record generation.
    fn next_generation(&mut self) -> u64 {
        let generation = self.next_generation;
        self.next_generation = self.next_generation.wrapping_add(1).max(1);
        generation
    }
}

impl NetSession {
    // ---- public API -----------------------------------------------------------------

    /// Host: sets the reconnect grace window (`Duration::ZERO` disables holding state on
    /// disconnect; clamped to [`MAX_RECONNECT_GRACE_S`]). Call before clients join.
    pub fn set_reconnect_grace(&mut self, grace: Duration) {
        let max = Duration::from_secs(u64::from(MAX_RECONNECT_GRACE_S));
        self.reconnect.grace = grace.min(max);
    }

    /// Host: effective reconnect grace window.
    pub fn reconnect_grace(&self) -> Duration {
        self.reconnect.grace
    }

    /// Host: reconnect/resume counters.
    pub fn reconnect_stats(&self) -> ReconnectStats {
        let mut stats = self.reconnect.stats;
        stats.active_grace = self.reconnect.grace_entries.len();
        stats
    }

    /// Host: session token of a joined client (`None` for a client without resume support).
    pub fn peer_session_token(&self, peer: PeerId) -> Option<u64> {
        self.reconnect.client_tokens.get(&peer).copied()
    }

    /// Plan 66 C4: client-slot accounting of this host: joined clients, slots temporarily
    /// reserved by held reconnect sessions and the slots a fresh join can take right now.
    /// The LAN beacon and admission both use these numbers (the advertised player count
    /// alone does not guarantee admission).
    pub fn slot_availability(&self) -> SlotAvailability {
        let max_clients = self.max_clients;
        let joined = self.clients.len();
        let reserved = self.reconnect.grace_entries.len();
        SlotAvailability {
            max_clients,
            joined,
            reserved,
            available: max_clients.saturating_sub(joined.saturating_add(reserved)),
        }
    }

    /// Wave 44E: held reconnect sessions to persist in a server save: every held grace entry
    /// (with its remaining grace time) plus joined clients that own a session token (they get
    /// the full grace window so they can resume after a server restart).
    pub fn save_grace_snapshot(&self, now: Instant) -> Vec<SavedGraceEntry> {
        let mut out: Vec<SavedGraceEntry> = self
            .reconnect
            .grace_entries
            .iter()
            .map(|entry| SavedGraceEntry {
                token: entry.token,
                name: entry.name.clone(),
                peer: entry.peer,
                remaining_ms: entry.deadline.saturating_duration_since(now).as_millis() as u64,
            })
            .collect();
        for client in &self.clients {
            if let Some(&token) = self.reconnect.client_tokens.get(&client.peer) {
                if out.iter().any(|entry| entry.token == token) {
                    continue;
                }
                out.push(SavedGraceEntry {
                    token,
                    name: client.name.clone(),
                    peer: client.peer,
                    remaining_ms: self.reconnect.grace.as_millis() as u64,
                });
            }
        }
        out
    }

    /// Wave 44E: installs held reconnect sessions from a server save at `now`: the remaining
    /// grace time is clamped to the current grace window and zero-remaining entries are
    /// dropped. Returns the peer ids that are now held (resumable within the window); an empty
    /// list when the reconnect grace window is disabled (`0` s).
    ///
    /// Plan 100A/S1c: the restored reserves obey `max_clients`. A save whose resumable
    /// hold count does not fit the current client limit is refused before any record is
    /// installed (no silent deletion of held players, no over-capacity reserve table).
    pub(super) fn host_restore_grace_sessions(
        &mut self,
        saved: Vec<SavedGraceEntry>,
        now: Instant,
    ) -> Result<Vec<PeerId>, String> {
        if self.reconnect.grace.is_zero() {
            return Ok(Vec::new());
        }
        let window_ms = self.reconnect.grace.as_millis() as u64;
        let mut accepted: Vec<SavedGraceEntry> = Vec::new();
        for entry in saved {
            let SavedGraceEntry {
                token,
                name,
                peer,
                remaining_ms,
            } = entry;
            if token == 0 {
                continue;
            }
            let remaining_ms = remaining_ms.min(window_ms);
            if remaining_ms == 0 {
                continue;
            }
            if self
                .reconnect
                .grace_entries
                .iter()
                .any(|other| other.token == token)
                || accepted.iter().any(|other| other.token == token)
            {
                continue;
            }
            // Plan 66 C1: a restored record never shares its peer id with a live client or
            // another held record (the saved player state would be ambiguous).
            if self.host_peer_joined(peer)
                || self.reconnect.grace_entries.iter().any(|other| other.peer == peer)
                || accepted.iter().any(|other| other.peer == peer)
            {
                log::warn!(
                    "net: restored grace session skipped: peer {} is already in use",
                    peer.raw()
                );
                continue;
            }
            accepted.push(SavedGraceEntry {
                token,
                name,
                peer,
                remaining_ms,
            });
        }
        let occupied = self
            .clients
            .len()
            .saturating_add(self.reconnect.grace_entries.len());
        if occupied.saturating_add(accepted.len()) > self.max_clients {
            return Err(format!(
                "save holds {} resumable session(s) but this server has max_clients={} ({} slot(s) already in use); refusing to restore more reserves than the client limit (raise max_clients or use a save with fewer held sessions)",
                accepted.len(),
                self.max_clients,
                occupied
            ));
        }
        let mut held = Vec::new();
        for entry in accepted {
            let generation = self.reconnect.next_generation();
            self.reconnect.grace_entries.push(GraceEntry {
                token: entry.token,
                name: entry.name,
                peer: entry.peer,
                generation,
                disconnected_at: now,
                deadline: now + Duration::from_millis(entry.remaining_ms),
            });
            held.push(entry.peer);
        }
        Ok(held)
    }

    pub(super) fn enable_auto_return(&mut self) {
        let identity = self.map.as_ref().map(super::SessionMap::network_identity);
        let key = cache::key(&self.connect_addr, &self.name, identity.as_ref().unwrap_or(&self.identity));
        self.reconnect.resume_token = cache::read(&key);
        self.reconnect.cache_key = Some(key);
    }

    pub(super) fn persist_return(&self) {
        if let (Some(key), Some(token)) = (&self.reconnect.cache_key, self.session_token()) {
            if !cache::write(key, token) {
                log::warn!("net: resume token available in memory only");
            }
        }
    }

    pub(super) fn schedule_return(&mut self, now: Instant) -> bool {
        if self.reconnect.cache_key.is_none() || self.reconnect.retries >= 5 || self.closed {
            return false;
        }
        let Some(token) = self.session_token().or(self.reconnect.resume_token) else {
            return false;
        };
        let delay = Duration::from_millis(250 << self.reconnect.retries);
        self.reconnect.retry_at = Some(now + delay);
        self.reconnect.retries += 1;
        self.reconnect.resume_token = Some(token);
        self.reconnect.resumed_from = None;
        self.phase = Some(super::ClientPhase::TransportConnecting);
        self.transport.close();
        self.assigned_peer = None;
        self.host_name = None;
        self.reset_client_players();
        self.client_rep = super::replication::ClientReplication::new();
        self.rtt_ms.clear();
        self.pings.clear();
        self.wave22c.rtt_last_ms.clear();
        if let Some(shared) = &self.wave22c.net_shared {
            shared.set_offline(true);
        }
        log::info!("net: retrying connection in {} ms", delay.as_millis());
        true
    }

    pub(super) fn drive_return(&mut self, now: Instant) -> bool {
        let Some(deadline) = self.reconnect.retry_at else { return true };
        if now < deadline {
            return false;
        }
        self.reconnect.retry_at = None;
        match super::UdpTransport::prepare_client(&self.connect_addr, *self.transport.config()) {
            Ok(transport) => {
                self.transport = transport;
                self.last_stats = self.transport.stats();
                self.last_stats_at = now;
                true
            }
            Err(error) => {
                if !self.schedule_return(now) {
                    self.fail(format!("reconnect failed: {error}"));
                }
                false
            }
        }
    }

    /// Client: asks the server for a session token on the next join (enables resume).
    pub fn enable_session_resume(&mut self) {
        if self.role == super::NetRole::Client {
            self.reconnect.enabled = true;
            self.reconnect.resume_token = None;
        }
    }

    /// Client: starts a session that agrees on session resume before the first exchange
    /// (`ResumeHello` capability request with `ClientHello`, keeps the issued token). This
    /// is the constructor of the application client path (plan 100A/S1a).
    pub fn client_resumable(
        addr: &str,
        name: &str,
        identity: super::LevelIdentity,
    ) -> Result<Self, String> {
        let mut session = Self::client(addr, name, identity)?;
        session.enable_session_resume();
        Ok(session)
    }

    /// Client: `true` when the session asks the server for a resume-capable session.
    pub fn session_resume_enabled(&self) -> bool {
        self.reconnect.enabled
    }

    /// Client: reconnects with a previously issued token (`enable` + `ResumeHello{token}`).
    pub fn resume_with_token(&mut self, token: u64) {
        if self.role == super::NetRole::Client {
            self.reconnect.enabled = true;
            self.reconnect.resume_token = Some(token);
        }
    }

    pub(super) fn awaiting_intent_boundary(&self) -> bool {
        self.reconnect.resume_token.is_some() && self.reconnect.session_token.is_none()
    }

    /// Client: last session token issued/confirmed by the server.
    pub fn session_token(&self) -> Option<u64> {
        self.reconnect.session_token
    }

    /// Client: previous peer id when the last join restored a session.
    pub fn resumed_from_peer(&self) -> Option<PeerId> {
        self.reconnect.resumed_from
    }

    // ---- host hooks (called from net_app) -------------------------------------------

    /// Host: `ResumeHello` received from `peer` (reliable ordered, before/with `ClientHello`).
    pub(super) fn host_handle_resume_hello(&mut self, peer: PeerId, hello: ResumeHello) {
        if self.role != super::NetRole::Host || self.closed {
            return;
        }
        // A repeated hello after the join is harmless: keep/refresh the recorded intent.
        self.reconnect.pending_resume.insert(peer, hello.token);
        log::debug!(
            "net: resume hello from peer {} ({})",
            peer.raw(),
            if hello.token == 0 {
                "capability request"
            } else {
                "resume request"
            }
        );
    }

    /// Host: decides how a validated `ClientHello` from `peer` joins (at `now`).
    pub(super) fn host_join_decide(&mut self, peer: PeerId, now: Instant) -> JoinDecision {
        let Some(&token) = self.reconnect.pending_resume.get(&peer) else {
            return JoinDecision::Fresh;
        };
        if token == 0 {
            // Capability request: fresh join, token issued after the join.
            return JoinDecision::Fresh;
        }
        if self.reconnect.client_tokens.values().any(|t| *t == token) {
            self.reconnect.stats.rejected += 1;
            log::warn!(
                "net: rejected resume from peer {}: presented token is already active",
                peer.raw()
            );
            return JoinDecision::Rejected(ServerReject::new(
                RejectCode::Other,
                "session resume token is already active".to_owned(),
            ));
        }
        let Some(index) = self.reconnect.find_grace(token) else {
            if self.reconnect.stats.expired > 0 {
                // Unknown token after a previous expiry: still a fresh join.
            }
            log::info!(
                "net: peer {} presented an unknown resume token; joining as a new client",
                peer.raw()
            );
            return JoinDecision::Fresh;
        };
        if self.reconnect.grace_entries[index].deadline <= now {
            let generation = self.reconnect.grace_entries[index].generation;
            self.host_finalize_grace(generation, "reconnect grace expired");
            log::info!(
                "net: peer {} presented an expired resume token; joining as a new client",
                peer.raw()
            );
            return JoinDecision::Fresh;
        }
        JoinDecision::Resumed
    }

    /// Host: `true` when `peer` is a currently joined client.
    fn host_peer_joined(&self, peer: PeerId) -> bool {
        self.clients.iter().any(|client| client.peer == peer)
    }

    /// Host: drops a recorded `ResumeHello` intent (pending/rejected handshake cleanup).
    pub(super) fn host_forget_pending_resume(&mut self, peer: PeerId) {
        self.reconnect.pending_resume.remove(&peer);
    }

    /// Host: validates that the authoritative state of `old` can be re-keyed to `new`
    /// across the player simulation (controller, capsule, spawn reservation) and the
    /// intent authority (actions, inventory, item ownership) without touching any other
    /// live client or held session. Plan 66 C1: nothing is changed here, so a refusal
    /// leaves both sessions exactly as they were.
    fn host_relocation_available(&self, old: PeerId, new: PeerId) -> Result<(), String> {
        if new == PeerId::NONE || new == PeerId::SERVER {
            return Err(format!("peer {} cannot hold client session state", new.raw()));
        }
        if old == new {
            if let Some(server) = self.server_players.as_ref() {
                if !server.has_peer(old) {
                    return Err(format!(
                        "no held player simulation state for peer {}",
                        old.raw()
                    ));
                }
            }
            return self.wave22c.authority.can_resume_peer(old, new);
        }
        if self.host_peer_joined(new) {
            return Err(format!(
                "peer {} is an active joined client (cannot take held state of peer {})",
                new.raw(),
                old.raw()
            ));
        }
        if self.reconnect.grace_entries.iter().any(|entry| entry.peer == new) {
            return Err(format!(
                "peer {} still holds another held session (cannot take over peer {})",
                new.raw(),
                old.raw()
            ));
        }
        if let Some(server) = self.server_players.as_ref() {
            if !server.has_peer(old) {
                return Err(format!(
                    "no held player simulation state for peer {}",
                    old.raw()
                ));
            }
            if server.has_peer(new) {
                return Err(format!(
                    "player simulation state for peer {} already exists",
                    new.raw()
                ));
            }
        }
        self.wave22c.authority.can_resume_peer(old, new)?;
        Ok(())
    }

    /// Host: atomically re-keys the authoritative session state of `old` to `new`
    /// (player controller/capsule/spawn reservation and intent authority actions,
    /// inventory, item ownership) plus the per-connection RTT telemetry. Every mapping is
    /// checked before any mutation and a partial move is rolled back, so a failure keeps
    /// both sessions intact. Plan 66 C1.
    fn host_relocate_session_state(&mut self, old: PeerId, new: PeerId) -> Result<(), String> {
        self.host_relocation_available(old, new)?;
        if old == new {
            return Ok(());
        }
        let moved_players = match self.server_players.as_mut() {
            Some(server) => {
                if !server.move_peer(old, new) {
                    return Err(format!(
                        "could not move player simulation state peer {} -> {}",
                        old.raw(),
                        new.raw()
                    ));
                }
                true
            }
            None => false,
        };
        if !self.wave22c.authority.resume_peer(old, new) {
            if moved_players {
                if let Some(server) = self.server_players.as_mut() {
                    let _ = server.move_peer(new, old);
                }
            }
            return Err(format!(
                "could not move intent authority state peer {} -> {}",
                old.raw(),
                new.raw()
            ));
        }
        self.move_orders(old, new);
        if let Some(rtt) = self.rtt_ms.remove(&old) {
            self.rtt_ms.insert(new, rtt);
        }
        if let Some(rtt) = self.wave22c.rtt_last_ms.remove(&old) {
            self.wave22c.rtt_last_ms.insert(new, rtt);
        }
        Ok(())
    }

    /// Host: registers a failure of a relocation without changing any session state.
    fn host_note_relocation_failure(&mut self, what: &str, peer: PeerId, error: &str) {
        self.reconnect.stats.relocation_failures += 1;
        log::warn!(
            "net: {what} refused for peer {}: {error}; both sessions kept as they were",
            peer.raw()
        );
    }

    /// Host: performs the resume for `peer`: checks every mapping and the destination
    /// first, parks a held session that still owns the destination peer id, atomically
    /// re-keys the player simulation, intent authority (actions, items, inventory),
    /// capsule reservation and telemetry, resets the resumed input stream boundary and
    /// only then publishes the join (client record, full resync, token, counters).
    ///
    /// Returns `Err(reason)` without confirming the resume and with both sessions kept
    /// when any step is refused (plan 66 C1). The caller rejects the handshake.
    pub(super) fn host_perform_resume(
        &mut self,
        peer: PeerId,
        now: Instant,
    ) -> Result<(PeerId, u64), String> {
        let Some(&token) = self.reconnect.pending_resume.get(&peer) else {
            return Err(format!(
                "peer {} has no recorded resume request",
                peer.raw()
            ));
        };
        let Some(index) = self.reconnect.find_grace(token) else {
            return Err("resume token has no held session".to_owned());
        };
        let entry = self.reconnect.grace_entries[index].clone();
        let generation = entry.generation;
        if entry.deadline <= now {
            self.host_finalize_grace(generation, "reconnect grace expired");
            return Err("resume token expired before the resume completed".to_owned());
        }
        let old_peer = entry.peer;
        let held_for = now.duration_since(entry.disconnected_at);
        if old_peer != peer {
            // A held session may still be keyed by the peer id the transport reassigned
            // to the returning client: park it first so its state survives the reuse.
            if let Some(collider) = self
                .reconnect
                .grace_entries
                .iter()
                .position(|other| other.peer == peer)
            {
                let collider_generation = self.reconnect.grace_entries[collider].generation;
                let collider_peer = self.reconnect.grace_entries[collider].peer;
                let Some(parked) = self.find_parked_peer_id(collider_peer) else {
                    let error = format!(
                        "no free parked peer id for held session peer {} (generation {collider_generation})",
                        collider_peer.raw()
                    );
                    self.host_note_relocation_failure("resume", peer, &error);
                    return Err(error);
                };
                if let Err(error) = self.host_relocate_session_state(collider_peer, parked) {
                    self.host_note_relocation_failure("resume/ parking", peer, &error);
                    return Err(error);
                }
                if let Some(record) = self
                    .reconnect
                    .grace_entries
                    .iter_mut()
                    .find(|other| other.generation == collider_generation)
                {
                    record.peer = parked;
                } else {
                    let _ = self.host_relocate_session_state(parked, collider_peer);
                    let error = format!(
                        "held session record (generation {collider_generation}) vanished while parking"
                    );
                    self.host_note_relocation_failure("resume/ parking", peer, &error);
                    return Err(error);
                }
                log::debug!(
                    "net: parked held session peer {} -> {} (generation {}) for resume of peer {}",
                    collider_peer.raw(),
                    parked.raw(),
                    collider_generation,
                    peer.raw()
                );
                if let Err(error) = self.host_relocate_session_state(old_peer, peer) {
                    // Roll the parked state back first (the collision record still names the
                    // parked id during the move), then restore the record's original peer id.
                    let _ = self.host_relocate_session_state(parked, collider_peer);
                    if let Some(record) = self
                        .reconnect
                        .grace_entries
                        .iter_mut()
                        .find(|other| other.generation == collider_generation)
                    {
                        record.peer = collider_peer;
                    }
                    self.host_note_relocation_failure("resume", peer, &error);
                    return Err(error);
                }
            } else if let Err(error) = self.host_relocate_session_state(old_peer, peer) {
                self.host_note_relocation_failure("resume", peer, &error);
                return Err(error);
            }
        } else {
            if let Some(server) = self.server_players.as_ref() {
                if !server.has_peer(old_peer) {
                    let error = format!(
                        "no held player simulation state for peer {}",
                        old_peer.raw()
                    );
                    self.host_note_relocation_failure("resume", peer, &error);
                    return Err(error);
                }
            }
            if let Err(error) = self.wave22c.authority.can_resume_peer(old_peer, peer) {
                self.host_note_relocation_failure("resume", peer, &error);
                return Err(error);
            }
        }
        // The record must still be the same one (generation, not just the peer id).
        let Some(index) = self
            .reconnect
            .grace_entries
            .iter()
            .position(|other| other.generation == generation)
        else {
            let error = format!("resume record vanished during relocation");
            self.host_note_relocation_failure("resume", peer, &error);
            return Err(error);
        };
        let entry = self.reconnect.grace_entries.remove(index);
        // Plan 66 C2: the unapplied commands accepted for the broken connection are
        // discarded, so the accepted boundary coincides with the applied boundary the
        // client receives in its authoritative state and continues numbering from there.
        if let Some(server) = self.server_players.as_mut() {
            server.set_peer_collision(peer, true);
            if let Some(boundary) = server.resume_input_stream(peer) {
                log::info!(
                    "net: resume of peer {}: input stream applied seq {}, accepted seq {} ({} queued command(s) discarded); next input seq {}",
                    peer.raw(),
                    boundary.applied_seq,
                    boundary.accepted_seq,
                    boundary.dropped_queued,
                    super::players::seq_next(boundary.applied_seq)
                );
            }
        }
        let intent_boundary = self.wave22c.authority.peer_intent_boundary(peer);
        self.reconnect.pending_resume.remove(&peer);
        self.clients.push(super::JoinedClient {
            incarnation: self.join_count.wrapping_add(self.reconnect.stats.resumed + 1) as u32,
            peer,
            name: entry.name.clone(),
            living_world: Default::default(),
        });
        // Full resync: the replication state of this peer is brand new, so the next publish
        // is a full snapshot (`base_tick == 0`) for every object in its interest set.
        self.host_rep.client_joined(peer);
        self.reconnect.client_tokens.insert(peer, token);
        self.reconnect.stats.resumed += 1;
        emit_resume_info(&format!(
            "net: client '{}' resumed (peer {} -> {}, held {:.2} s, intent boundary {}, full resync)",
            entry.name,
            old_peer.raw(),
            peer.raw(),
            held_for.as_secs_f64(),
            intent_boundary.map_or_else(|| "none".to_owned(), |seq| seq.to_string())
        ));
        Ok((old_peer, token))
    }

    /// Host: sends the resume confirmation `SessionToken` after `ServerWelcome`.
    pub(super) fn host_send_resume_confirmation(
        &mut self,
        peer: PeerId,
        token: u64,
        previous_peer: PeerId,
    ) {
        if let Err(error) = self.send(
            peer,
            Channel::ReliableOrdered,
            &NetMessage::SessionToken(SessionToken {
                token,
                resumed: true,
                previous_peer,
                intent_boundary: self.authority().peer_intent_boundary(peer).unwrap_or(0),
            }),
        ) {
            log::warn!("net: resume confirmation to peer {} failed: {error}", peer.raw());
        }
    }

    /// Host: fresh join completed; issues a session token when the client sent `ResumeHello`.
    pub(super) fn host_fresh_join_token(&mut self, peer: PeerId) {
        let Some(requested) = self.reconnect.pending_resume.remove(&peer) else {
            return;
        };
        let token = self.reconnect.next_token();
        if token == 0 {
            log::error!("net: OS randomness unavailable, resume disabled for this connection");
            return;
        }
        self.reconnect.client_tokens.insert(peer, token);
        self.reconnect.stats.tokens_issued += 1;
        if requested != 0 {
            log::info!(
                "net: peer {} resume token was expired or unknown; issued a new token",
                peer.raw()
            );
        }
        if let Err(error) = self.send(
            peer,
            Channel::ReliableOrdered,
            &NetMessage::SessionToken(SessionToken {
                token,
                resumed: false,
                previous_peer: PeerId::SERVER,
                intent_boundary: 0,
            }),
        ) {
            log::warn!("net: session token to peer {} failed: {error}", peer.raw());
        }
    }

    /// Host: parks held grace entries whose stored peer id collides with a fresh join
    /// (transport peer ids are allocated from the lowest free id and can be reused): every
    /// mapping of the held player/authority state (controller, capsule, spawn reservation,
    /// actions, inventory, items) is checked and moved atomically to a free high peer id so
    /// the fresh client can use the reused id without touching the held session.
    ///
    /// Plan 66 C1: a refusal leaves the held session exactly as it was (its record, token
    /// and state are kept, nothing is finalized on failure). Non-joined (parked) peers are
    /// not broadcast in `PlayerStates`, so clients never see them.
    pub(super) fn host_release_colliding_grace(&mut self, peer: PeerId) -> Result<(), String> {
        let mut index = 0;
        while index < self.reconnect.grace_entries.len() {
            if self.reconnect.grace_entries[index].peer != peer {
                index += 1;
                continue;
            }
            let old = peer;
            let generation = self.reconnect.grace_entries[index].generation;
            let Some(parked) = self.find_parked_peer_id(old) else {
                let error = format!(
                    "no free parked peer id for held session (peer {}, generation {generation})",
                    old.raw()
                );
                self.host_note_relocation_failure("fresh-join parking", peer, &error);
                return Err(error);
            };
            if let Err(error) = self.host_relocate_session_state(old, parked) {
                self.host_note_relocation_failure("fresh-join parking", peer, &error);
                return Err(error);
            }
            let Some(record) = self
                .reconnect
                .grace_entries
                .iter_mut()
                .find(|entry| entry.generation == generation)
            else {
                let _ = self.host_relocate_session_state(parked, old);
                let error = format!(
                    "held session record (peer {}, generation {generation}) vanished while parking",
                    old.raw()
                );
                self.host_note_relocation_failure("fresh-join parking", peer, &error);
                return Err(error);
            };
            record.peer = parked;
            log::debug!(
                "net: parked held session of peer {} under peer {} (generation {}; id reused by a fresh join)",
                old.raw(),
                parked.raw(),
                generation
            );
            index += 1;
        }
        Ok(())
    }

    /// Host: finds an unused high peer id for parking held grace state (`0xFFFE` downwards).
    ///
    /// Plan 69 C1: a candidate is only taken when the whole relocation of `old`'s held
    /// session onto it is available ([`Self::host_relocation_available`]: no live client, no
    /// other held record, no player/authority state and no item owner already bound to the
    /// candidate). A candidate skipped for its stale item mark therefore does not block the
    /// parking: the search continues downwards instead of failing the resume or the join.
    fn find_parked_peer_id(&self, old: PeerId) -> Option<PeerId> {
        let mut raw = 0xFFFEu16;
        while raw >= 0x8000 {
            let candidate = PeerId::new(raw);
            if self.host_relocation_available(old, candidate).is_ok() {
                return Some(candidate);
            }
            raw -= 1;
        }
        None
    }

    /// Host: enters the reconnect grace window for a disconnecting client. Returns `true`
    /// when the client's session state is held (caller must not run the normal leave path).
    ///
    /// Plan 69 I2: the departure applies the "control disabled" transition to the held
    /// player simulation (`ServerPlayers::disable_control`): the queued commands, held axes,
    /// buttons, carried one-shot actions and the short hold window of the broken connection
    /// are dropped, so the held body keeps stepping physics only (gravity, friction, landing)
    /// with neutral input while it waits in the reserve. The body stays in the shared physics
    /// world (it keeps colliding) but is no longer published in `PlayerStates`, and its last
    /// applied input sequence remains the boundary announced on return.
    pub(super) fn host_enter_grace(
        &mut self,
        peer: PeerId,
        name: &str,
        reason: &str,
        now: Instant,
    ) -> bool {
        if self.role != super::NetRole::Host || self.closed || self.reconnect.grace.is_zero() {
            return false;
        }
        let Some(token) = self.reconnect.client_tokens.remove(&peer) else {
            return false;
        };
        self.reconnect.pending_resume.remove(&peer);
        let generation = self.reconnect.next_generation();
        // Plan 69 I2: the held player simulation enters the "control disabled" state: no
        // queued command, held axis, carried action or hold window of the broken connection
        // survives the departure, so the reserved body stays neutral while it waits.
        if let Some(server) = self.server_players.as_mut() {
            server.set_peer_collision(peer, false);
            if let Some(boundary) = server.disable_control(peer) {
                log::info!(
                    "net: peer {} in reconnect reserve: control disabled (applied seq {}, accepted seq {}, {} queued command(s) discarded)",
                    peer.raw(),
                    boundary.applied_seq,
                    boundary.accepted_seq,
                    boundary.dropped_queued
                );
            }
        }
        self.reconnect.grace_entries.push(GraceEntry {
            token,
            name: name.to_owned(),
            peer,
            generation,
            disconnected_at: now,
            deadline: now + self.reconnect.grace,
        });
        log::info!(
            "net: client '{}' disconnected (peer {}, {}); holding session for {:.0} s (generation {generation})",
            name,
            peer.raw(),
            reason,
            self.reconnect.grace.as_secs_f64()
        );
        println!(
            "net: client '{}' disconnected (peer {}, {}); holding session for {:.0} s",
            name,
            peer.raw(),
            reason,
            self.reconnect.grace.as_secs_f64()
        );
        true
    }

    /// Host: timer hook; finalizes every grace entry past its deadline. The due records are
    /// collected as generations first: expiry names the record, never just the peer id.
    pub(super) fn host_expire_grace(&mut self, now: Instant) {
        if self.reconnect.grace_entries.is_empty() || self.closed {
            return;
        }
        let due: Vec<u64> = self
            .reconnect
            .grace_entries
            .iter()
            .filter(|entry| entry.deadline <= now)
            .map(|entry| entry.generation)
            .collect();
        for generation in due {
            self.host_finalize_grace(generation, "reconnect grace expired");
        }
    }

    /// Host: drops the grace record `generation` and runs the normal leave cleanup for its
    /// peer (despawn of its player state on the next `PlayerStates`, `leave_count`).
    ///
    /// Plan 66 C1: the delayed expiry is bound to the record generation; a record whose
    /// peer id now belongs to a joined client only drops itself and never deletes the
    /// active client's state.
    fn host_finalize_grace(&mut self, generation: u64, reason: &str) {
        let Some(index) = self
            .reconnect
            .grace_entries
            .iter()
            .position(|entry| entry.generation == generation)
        else {
            return;
        };
        let entry = self.reconnect.grace_entries.remove(index);
        if self.host_peer_joined(entry.peer) {
            log::warn!(
                "net: dropped stale grace record of '{}' (generation {generation}, peer {} is an active client)",
                entry.name,
                entry.peer.raw()
            );
            return;
        }
        self.reconnect.stats.expired += 1;
        self.leave_count += 1;
        self.discard_orders(entry.peer);
        self.wave22c.authority.peer_left(entry.peer);
        self.wave22c.pending_intents.retain(|(p, _)| *p != entry.peer);
        self.wave22c.rtt_last_ms.remove(&entry.peer);
        self.rtt_ms.remove(&entry.peer);
        if let Some(server) = self.server_players.as_mut() {
            server.remove_peer(entry.peer);
        }
        log::info!(
            "net: client '{}' left (peer {}, {}, generation {generation})",
            entry.name,
            entry.peer.raw(),
            reason
        );
        println!(
            "net: client '{}' left (peer {}, {})",
            entry.name,
            entry.peer.raw(),
            reason
        );
        self.host_broadcast_players();
    }

    // ---- client hooks ---------------------------------------------------------------

    /// Client: sends `ResumeHello` before the `ClientHello` when resume support is enabled.
    pub(super) fn client_send_resume_hello(&mut self) {
        if self.role != super::NetRole::Client || !self.reconnect.enabled || self.closed {
            return;
        }
        let token = self.reconnect.resume_token.unwrap_or(0);
        let message = NetMessage::ResumeHello(ResumeHello { token });
        if let Err(error) = self.send(PeerId::SERVER, Channel::ReliableOrdered, &message) {
            log::debug!("net: resume hello send failed: {error}");
        }
    }

    /// Client: applies a `SessionToken` from the server.
    pub(super) fn client_handle_session_token(&mut self, token: SessionToken, _now: Instant) {
        if self.role != super::NetRole::Client {
            return;
        }
        if token.token == 0 {
            return;
        }
        // A newly started client cannot infer the host's sequence from its token.
        // Live automatic return already carries the latest locally sent sequence.
        if token.resumed && self.wave22c.sent_intent_seq.is_none() {
            self.wave22c.sent_intent_seq = Some(token.intent_boundary);
        }
        self.reconnect.retries = 0;
        self.reconnect.session_token = Some(token.token);
        self.persist_return();
        if token.resumed {
            self.reconnect.resumed_from = Some(token.previous_peer);
            if !self.reconnect.enabled {
                self.reconnect.enabled = true;
            }
            let line = format!(
                "net: session resumed (previous peer {})",
                token.previous_peer.raw()
            );
            log::info!("{line}");
            println!("{line}");
        } else {
            log::info!("net: session token issued (resume enabled)");
        }
    }
}

fn emit_resume_info(line: &str) {
    log::info!("{line}");
    println!("{line}");
}

#[cfg(test)]
mod tests;
