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

use std::collections::HashMap;
use std::time::{Duration, Instant};

use gwe_net::{Channel, NetMessage, PeerId, ResumeHello, RejectCode, ServerReject, SessionToken};

use super::NetSession;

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
    /// Grace entries currently held (disconnected, awaiting resume).
    pub active_grace: usize,
}

/// A disconnected client whose player/authority state is held for a reconnect.
#[derive(Clone, Debug)]
pub(super) struct GraceEntry {
    pub(super) token: u64,
    pub(super) name: String,
    pub(super) peer: PeerId,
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
    /// Host: token generator (SplitMix64 seeded from time/pid).
    rng: gwe_net::SplitMix64,
    /// Host: reconnect counters.
    stats: ReconnectStats,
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
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0x23c0_1234_5678_9abc);
        let seed = nanos ^ (u64::from(std::process::id()) << 32) ^ 0x9e37_79b9_7f4a_7c15;
        Self {
            grace: Duration::from_secs(u64::from(DEFAULT_RECONNECT_GRACE_S)),
            pending_resume: HashMap::new(),
            client_tokens: HashMap::new(),
            grace_entries: Vec::new(),
            rng: gwe_net::SplitMix64::new(seed),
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
            let token = self.rng.next_u64();
            if token != 0 {
                return token;
            }
        }
    }

    fn find_grace(&self, token: u64) -> Option<usize> {
        self.grace_entries
            .iter()
            .position(|entry| entry.token == token)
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
    pub(super) fn host_restore_grace_sessions(
        &mut self,
        saved: Vec<SavedGraceEntry>,
        now: Instant,
    ) -> Vec<PeerId> {
        if self.reconnect.grace.is_zero() {
            return Vec::new();
        }
        let window_ms = self.reconnect.grace.as_millis() as u64;
        let mut held = Vec::new();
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
            {
                continue;
            }
            self.reconnect.grace_entries.push(GraceEntry {
                token,
                name,
                peer,
                disconnected_at: now,
                deadline: now + Duration::from_millis(remaining_ms),
            });
            held.push(peer);
        }
        held
    }

    /// Client: asks the server for a session token on the next join (enables resume).
    pub fn enable_session_resume(&mut self) {
        if self.role == super::NetRole::Client {
            self.reconnect.enabled = true;
            self.reconnect.resume_token = None;
        }
    }

    /// Client: reconnects with a previously issued token (`enable` + `ResumeHello{token}`).
    pub fn resume_with_token(&mut self, token: u64) {
        if self.role == super::NetRole::Client {
            self.reconnect.enabled = true;
            self.reconnect.resume_token = Some(token);
        }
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
            "net: resume hello from peer {} (token {:#018x})",
            peer.raw(),
            hello.token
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
                "net: rejected resume from peer {}: token {:#018x} is already active",
                peer.raw(),
                token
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
                "net: peer {} presented unknown resume token {:#018x}; joining as a new client",
                peer.raw(),
                token
            );
            return JoinDecision::Fresh;
        };
        if self.reconnect.grace_entries[index].deadline <= now {
            self.host_finalize_grace(index, "reconnect grace expired");
            log::info!(
                "net: peer {} presented expired resume token {:#018x}; joining as a new client",
                peer.raw(),
                token
            );
            return JoinDecision::Fresh;
        }
        JoinDecision::Resumed
    }

    /// Host: performs the resume for `peer`: moves authoritative player and intent state
    /// from the previous peer id, re-adds the joined client and forces a full snapshot.
    /// Returns `(previous_peer, token)`; the caller sends `ServerWelcome` and then
    /// [`NetSession::host_send_resume_confirmation`].
    pub(super) fn host_perform_resume(
        &mut self,
        peer: PeerId,
        now: Instant,
    ) -> Option<(PeerId, u64)> {
        let token = self.reconnect.pending_resume.remove(&peer)?;
        let index = self.reconnect.find_grace(token)?;
        let entry = self.reconnect.grace_entries.remove(index);
        let old_peer = entry.peer;
        let held_for = now.duration_since(entry.disconnected_at);
        if old_peer != peer {
            if let Some(server) = self.server_players.as_mut() {
                if !server.move_peer(old_peer, peer) {
                    log::warn!(
                        "net: resume could not move player state peer {} -> {}",
                        old_peer.raw(),
                        peer.raw()
                    );
                }
            }
            if !self.wave22c.authority.resume_peer(old_peer, peer) {
                log::warn!(
                    "net: resume could not move authority state peer {} -> {}",
                    old_peer.raw(),
                    peer.raw()
                );
            }
            self.rtt_ms.remove(&old_peer);
            self.wave22c.rtt_last_ms.remove(&old_peer);
        }
        self.clients.push(super::JoinedClient {
            peer,
            name: entry.name.clone(),
        });
        // Full resync: the replication state of this peer is brand new, so the next publish
        // is a full snapshot (`base_tick == 0`) for every object in its interest set.
        self.host_rep.client_joined(peer);
        self.reconnect.client_tokens.insert(peer, token);
        self.reconnect.stats.resumed += 1;
        emit_resume_info(&format!(
            "net: client '{}' resumed (peer {} -> {}, token {:#018x}, held {:.2} s, full resync)",
            entry.name,
            old_peer.raw(),
            peer.raw(),
            token,
            held_for.as_secs_f64()
        ));
        Some((old_peer, token))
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
        self.reconnect.client_tokens.insert(peer, token);
        self.reconnect.stats.tokens_issued += 1;
        if requested != 0 {
            log::info!(
                "net: peer {} resume token {:#018x} expired or unknown; issued new token {:#018x}",
                peer.raw(),
                requested,
                token
            );
        }
        if let Err(error) = self.send(
            peer,
            Channel::ReliableOrdered,
            &NetMessage::SessionToken(SessionToken {
                token,
                resumed: false,
                previous_peer: PeerId::SERVER,
            }),
        ) {
            log::warn!("net: session token to peer {} failed: {error}", peer.raw());
        }
    }

    /// Host: parks held grace entries whose stored peer id collides with a fresh join
    /// (transport peer ids are allocated from the lowest free id and can be reused): the
    /// held player/authority state is moved to a free high peer id so the fresh client can
    /// use the reused id without touching the held session. Non-joined (parked) peers are
    /// not broadcast in `PlayerStates`, so clients never see them.
    pub(super) fn host_release_colliding_grace(&mut self, peer: PeerId) {
        let mut index = 0;
        while index < self.reconnect.grace_entries.len() {
            if self.reconnect.grace_entries[index].peer != peer {
                index += 1;
                continue;
            }
            let old = peer;
            let parked = self.find_parked_peer_id();
            let Some(parked) = parked else {
                self.host_finalize_grace(index, "no free parked peer id for grace state");
                continue;
            };
            let moved_players = match self.server_players.as_mut() {
                Some(server) => server.move_peer(old, parked),
                None => true,
            };
            let moved_authority = self.wave22c.authority.resume_peer(old, parked);
            if moved_players && moved_authority {
                self.reconnect.grace_entries[index].peer = parked;
                log::debug!(
                    "net: parked held session of peer {} under peer {} (id reused by a fresh join)",
                    old.raw(),
                    parked.raw()
                );
                index += 1;
            } else {
                self.host_finalize_grace(index, "could not park grace state for reused peer id");
            }
        }
    }

    /// Host: finds an unused high peer id for parking held grace state (`0xFFFE` downwards).
    fn find_parked_peer_id(&self) -> Option<PeerId> {
        let mut raw = 0xFFFEu16;
        while raw >= 0x8000 {
            let candidate = PeerId::new(raw);
            let joined = self.clients.iter().any(|client| client.peer == candidate);
            let held = self
                .reconnect
                .grace_entries
                .iter()
                .any(|entry| entry.peer == candidate);
            if !joined && !held {
                return Some(candidate);
            }
            raw -= 1;
        }
        None
    }

    /// Host: enters the reconnect grace window for a disconnecting client. Returns `true`
    /// when the client's session state is held (caller must not run the normal leave path).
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
        self.reconnect.grace_entries.push(GraceEntry {
            token,
            name: name.to_owned(),
            peer,
            disconnected_at: now,
            deadline: now + self.reconnect.grace,
        });
        log::info!(
            "net: client '{}' disconnected (peer {}, {}); holding session for {:.0} s (token {:#018x})",
            name,
            peer.raw(),
            reason,
            self.reconnect.grace.as_secs_f64(),
            token
        );
        println!(
            "net: client '{}' disconnected (peer {}, {}); holding session for {:.0} s (token {:#018x})",
            name,
            peer.raw(),
            reason,
            self.reconnect.grace.as_secs_f64(),
            token
        );
        true
    }

    /// Host: timer hook; finalizes every grace entry past its deadline.
    pub(super) fn host_expire_grace(&mut self, now: Instant) {
        if self.reconnect.grace_entries.is_empty() || self.closed {
            return;
        }
        let mut index = 0;
        while index < self.reconnect.grace_entries.len() {
            if self.reconnect.grace_entries[index].deadline <= now {
                self.host_finalize_grace(index, "reconnect grace expired");
            } else {
                index += 1;
            }
        }
    }

    /// Host: drops the grace entry at `index` and runs the normal leave cleanup for its
    /// peer (despawn of its player state on the next `PlayerStates`, `leave_count`).
    fn host_finalize_grace(&mut self, index: usize, reason: &str) {
        if index >= self.reconnect.grace_entries.len() {
            return;
        }
        let entry = self.reconnect.grace_entries.remove(index);
        self.reconnect.stats.expired += 1;
        self.leave_count += 1;
        self.wave22c.authority.peer_left(entry.peer);
        self.wave22c.pending_intents.retain(|(p, _)| *p != entry.peer);
        self.wave22c.rtt_last_ms.remove(&entry.peer);
        self.rtt_ms.remove(&entry.peer);
        if let Some(server) = self.server_players.as_mut() {
            server.remove_peer(entry.peer);
        }
        log::info!(
            "net: client '{}' left (peer {}, {})",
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
        self.reconnect.session_token = Some(token.token);
        if token.resumed {
            self.reconnect.resumed_from = Some(token.previous_peer);
            if !self.reconnect.enabled {
                self.reconnect.enabled = true;
            }
            let line = format!(
                "net: session resumed (previous peer {}, token {:#018x})",
                token.previous_peer.raw(),
                token.token
            );
            log::info!("{line}");
            println!("{line}");
        } else {
            log::info!(
                "net: session token issued (token {:#018x}, resume enabled)",
                token.token
            );
        }
    }
}

fn emit_resume_info(line: &str) {
    log::info!("{line}");
    println!("{line}");
}

#[cfg(test)]
mod tests;
