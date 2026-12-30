//! Wave 44E: serializable server state of the host session (server saves on `GWESAVE\0`).
//!
//! The dedicated server (and any host) saves its networked state into three container
//! sections of the `GWESAVE\0` v1 file (see `docs/saves.md` Â§9/Â§10 and `docs/net.md` Â§12):
//!
//! * **`Players`** ([`encode_players_section`] / [`decode_players_section`]) â€” every simulated
//!   peer of [`ServerPlayers`](super::players::ServerPlayers): authoritative [`PlayerState`]
//!   (position, velocity, yaw, pitch, grounded, flags/alive), the input sequence watermarks
//!   (`last_accepted_seq` / `last_applied_seq`), the applied-command counter and the bounded
//!   pending [`InputCommand`] queue (jump/run/sprint flags included), the optional host player
//!   state, the player simulation tick, plus the held reconnect sessions
//!   ([`SavedGraceEntry`]: session token, client name, peer id, remaining grace time);
//! * **`Items`** ([`encode_items_section`] / [`decode_items_section`]) â€” the authoritative item
//!   store: every item (replication key, spawn id, section, count, position, static visual
//!   ids, `taken_by` owner) and the per-peer inventories;
//! * **`Intents`** ([`encode_intents_section`] / [`decode_intents_section`]) â€” the per-peer
//!   intent authority state (alive/armed, ammo, reload deadline, fire cooldown, last intent
//!   `seq`, rate-limit token bucket) plus the session clock base `now_ms` the timestamps were
//!   taken at (timers are rebased onto the new session clock on restore).
//!
//! Payloads are little-endian `gwe_save::{Writer, Reader}` streams starting with a `u32`
//! payload version ([`SERVER_SECTION_VERSION`]); decoding validates everything (payload
//! version, counts against [`MAX_SAVED_PEERS`] / [`MAX_SAVED_ITEMS`] / queue length, string
//! lengths, unique keys/peers/tokens, peer id domains, finite floats, `key == ITEM_KEY_BASE +
//! spawn_id`, ammo/token ranges) and returns a readable error instead of panicking on hostile
//! or truncated bytes.
//!
//! [`NetSession::decode_server_sections`] decodes and validates all three payloads without
//! touching the session; [`NetSession::apply_server_sections`] then restores the player
//! simulation, the intent authority and the items in one step. Saved sessions without a
//! resume token (or with the reconnect grace window disabled) are dropped at apply time â€”
//! their picked-up items stay taken â€” so fresh clients never inherit stale player state.
//! Reconnect semantics after a load follow wave 23C: a client presenting a saved session
//! token within the restored grace window resumes into its restored player state with a full
//! snapshot resync; a fresh client spawns at the level focus and parks the held session.

use std::collections::HashSet;
use std::fmt::Write as _;

use gwe_net::{InputCommand, PeerId, PlayerState};

use super::intents::{ServerItem, INTENT_RATE_BURST, ITEM_KEY_BASE, MAX_AMMO};
use super::players::MAX_INPUT_QUEUE;
use super::reconnect::{SavedGraceEntry, MAX_RECONNECT_GRACE_S};

/// Payload version of the `Players` / `Items` / `Intents` server sections (44E).
pub const SERVER_SECTION_VERSION: u32 = 1;
/// Maximum simulated peers in a saved `Players` section (client slots of a host).
pub const MAX_SAVED_PEERS: usize = 64;
/// Maximum items in a saved `Items` section.
pub const MAX_SAVED_ITEMS: usize = 65_536;
/// Maximum inventory entries per peer in a saved `Items` section.
pub const MAX_SAVED_INVENTORY_ENTRIES: usize = 1_024;
/// Maximum static visual ids per saved item.
pub const MAX_SAVED_VISUAL_IDS: usize = 1_024;
/// Maximum byte length of a saved string (client name, item section).
pub const MAX_SAVED_STRING_BYTES: usize = 128;
/// Maximum item stack count in a saved item / inventory entry.
pub const MAX_SAVED_COUNT: u32 = 1_000_000;

// ---------------------------------------------------------------------------------------------
// Saved data model
// ---------------------------------------------------------------------------------------------

/// Saved state of one simulated client peer (`ServerPlayers`).
#[derive(Clone, Debug, PartialEq)]
pub struct SavedPeer {
    /// Client peer id (`1..=0xFFFE`).
    pub peer: PeerId,
    /// Last published authoritative state (`state.peer == peer`).
    pub state: PlayerState,
    /// Highest input command `seq` accepted from the peer (`None` = no input yet).
    pub last_accepted_seq: Option<u32>,
    /// Last input command `seq` applied by the server simulation.
    pub last_applied_seq: u32,
    /// Commands consumed and applied since the peer joined.
    pub commands_applied: u64,
    /// Pending (unapplied) input commands in queue order (bounded by [`MAX_INPUT_QUEUE`]).
    pub queue: Vec<InputCommand>,
}

/// Saved `ServerPlayers` state: player tick, optional host player and every simulated peer.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SavedPlayers {
    /// Server player simulation tick (60 Hz counter).
    pub tick: u64,
    /// Host player state (`PeerId::SERVER`), `None` on a dedicated server.
    pub host: Option<PlayerState>,
    /// Simulated client peers, ascending by peer id.
    pub peers: Vec<SavedPeer>,
}

/// Saved `Players` section payload: player simulation + held reconnect sessions.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SavedSession {
    /// Authoritative player simulation state.
    pub players: SavedPlayers,
    /// Held reconnect sessions (grace entries) that can resume after the load.
    pub grace: Vec<SavedGraceEntry>,
}

/// Saved per-peer intent authority state (`ServerAuthority`).
#[derive(Clone, Debug, PartialEq)]
pub struct SavedPeerActions {
    /// Client peer id (`1..=0xFFFE`).
    pub peer: PeerId,
    /// Peer is registered in the authority.
    pub joined: bool,
    /// Peer is alive (dead peers cannot fire/reload/pick up).
    pub alive: bool,
    /// Authoritative health, including partial damage before disconnect.
    pub hp: f32,
    /// Peer carries a weapon.
    pub armed: bool,
    /// Magazine ammo (`<= MAX_AMMO`).
    pub ammo: u32,
    /// Reload completion deadline in session milliseconds (`0` = not reloading).
    pub reload_until_ms: u64,
    /// Last accepted `Fire` timestamp in session milliseconds.
    pub last_fire_ms: Option<u64>,
    /// Last accepted intent `seq`.
    pub last_seq: Option<u32>,
    /// Rate-limit token bucket level (`0..=INTENT_RATE_BURST`).
    pub tokens: f32,
    /// Last token refill timestamp in session milliseconds.
    pub last_token_ms: u64,
}

/// Saved `Intents` section payload: per-peer authority state + session clock base.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SavedAuthority {
    /// Session clock (`NetSession::session_ms`) the timestamps above were taken at.
    pub now_ms: u64,
    /// Per-peer authority entries, ascending by peer id.
    pub peers: Vec<SavedPeerActions>,
}

/// Saved authoritative item store (`Items` section payload).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SavedItems {
    /// Every item (taken or not), in insertion order.
    pub items: Vec<ServerItem>,
    /// Per-peer inventories (ascending by peer id).
    pub inventories: Vec<(PeerId, Vec<(String, u32)>)>,
}

/// Decoded server save sections (validated, not yet applied to a session).
#[derive(Clone, Debug)]
pub struct DecodedServerSections {
    /// `Players` payload.
    pub session: SavedSession,
    /// `Items` payload.
    pub items: SavedItems,
    /// `Intents` payload.
    pub authority: SavedAuthority,
}

/// Result of [`NetSession::apply_server_sections`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ServerSaveApplied {
    /// Simulated peers restored from the `Players` section.
    pub peers: usize,
    /// Peers held for a reconnect (resumable within the restored grace window).
    pub held: usize,
    /// Restored peers dropped because they have no resumable held session.
    pub dropped: usize,
    /// Items restored from the `Items` section (taken or not).
    pub items: usize,
    /// Per-peer authority entries restored from the `Intents` section.
    pub authority_peers: usize,
}

// ---------------------------------------------------------------------------------------------
// Validation
// ---------------------------------------------------------------------------------------------

fn finite(value: f32, what: &str) -> Result<(), String> {
    if value.is_finite() {
        Ok(())
    } else {
        Err(format!("{what}: non-finite float ({value})"))
    }
}

fn validate_text(value: &str, what: &str) -> Result<(), String> {
    if value.is_empty() {
        return Err(format!("{what}: empty string"));
    }
    if value.len() > MAX_SAVED_STRING_BYTES {
        return Err(format!(
            "{what}: string of {} bytes exceeds {MAX_SAVED_STRING_BYTES}",
            value.len()
        ));
    }
    if value.chars().any(char::is_control) {
        return Err(format!("{what}: control characters are not allowed"));
    }
    Ok(())
}

fn validate_player_state(state: &PlayerState, expected: Option<PeerId>, what: &str) -> Result<(), String> {
    if let Some(peer) = expected {
        if state.peer != peer {
            return Err(format!(
                "{what}: state peer {} does not match entry peer {}",
                state.peer.raw(),
                peer.raw()
            ));
        }
    } else if state.peer != PeerId::SERVER {
        return Err(format!(
            "{what}: host state must use PeerId::SERVER, got {}",
            state.peer.raw()
        ));
    }
    for (index, value) in state.position.iter().enumerate() {
        finite(*value, &format!("{what}: position[{index}]"))?;
    }
    for (index, value) in state.velocity.iter().enumerate() {
        finite(*value, &format!("{what}: velocity[{index}]"))?;
    }
    finite(state.yaw, &format!("{what}: yaw"))?;
    finite(state.pitch, &format!("{what}: pitch"))?;
    Ok(())
}

fn validate_command(command: &InputCommand, what: &str) -> Result<(), String> {
    for (index, axis) in command.axes.iter().enumerate() {
        finite(*axis, &format!("{what}: axes[{index}]"))?;
        if *axis < -1.0 || *axis > 1.0 {
            return Err(format!(
                "{what}: axes[{index}] = {axis} is out of range -1..=1"
            ));
        }
    }
    finite(command.yaw, &format!("{what}: yaw"))?;
    finite(command.pitch, &format!("{what}: pitch"))?;
    Ok(())
}

/// Validates a saved player simulation state (counts, peer ids, floats, queue bounds).
pub fn validate_saved_players(saved: &SavedPlayers) -> Result<(), String> {
    if saved.peers.len() > MAX_SAVED_PEERS {
        return Err(format!(
            "players: {} peers exceed the limit of {MAX_SAVED_PEERS}",
            saved.peers.len()
        ));
    }
    if let Some(host) = &saved.host {
        validate_player_state(host, None, "host")?;
    }
    for (index, peer) in saved.peers.iter().enumerate() {
        let what = format!("players[{index}]");
        if !peer.peer.is_client() {
            return Err(format!(
                "{what}: peer {} is not a client peer id",
                peer.peer.raw()
            ));
        }
        if saved.peers[..index].iter().any(|other| other.peer == peer.peer) {
            return Err(format!("{what}: duplicate peer {}", peer.peer.raw()));
        }
        validate_player_state(&peer.state, Some(peer.peer), &what)?;
        if peer.queue.len() > MAX_INPUT_QUEUE {
            return Err(format!(
                "{what}: {} queued commands exceed the limit of {MAX_INPUT_QUEUE}",
                peer.queue.len()
            ));
        }
        for (slot, command) in peer.queue.iter().enumerate() {
            validate_command(command, &format!("{what}.queue[{slot}]"))?;
        }
    }
    Ok(())
}

/// Validates the held reconnect sessions of a saved `Players` section.
pub fn validate_saved_grace(session: &SavedSession) -> Result<(), String> {
    if session.grace.len() > MAX_SAVED_PEERS {
        return Err(format!(
            "grace: {} entries exceed the limit of {MAX_SAVED_PEERS}",
            session.grace.len()
        ));
    }
    let max_ms = u64::from(MAX_RECONNECT_GRACE_S) * 1000;
    for (index, entry) in session.grace.iter().enumerate() {
        let what = format!("grace[{index}]");
        if entry.token == 0 {
            return Err(format!("{what}: zero resume token"));
        }
        if !entry.peer.is_client() {
            return Err(format!(
                "{what}: peer {} is not a client peer id",
                entry.peer.raw()
            ));
        }
        validate_text(&entry.name, &format!("{what}.name"))?;
        if entry.remaining_ms > max_ms {
            return Err(format!(
                "{what}: remaining {0} ms exceeds the maximum grace {max_ms} ms",
                entry.remaining_ms
            ));
        }
        if session.grace[..index].iter().any(|other| other.token == entry.token) {
            return Err(format!("{what}: duplicate resume token"));
        }
        if session.grace[..index].iter().any(|other| other.peer == entry.peer) {
            return Err(format!("{what}: duplicate peer {}", entry.peer.raw()));
        }
        if !session.players.peers.iter().any(|peer| peer.peer == entry.peer) {
            return Err(format!(
                "{what}: peer {} has no saved player state",
                entry.peer.raw()
            ));
        }
    }
    Ok(())
}

/// Validates saved per-peer intent authority entries.
pub fn validate_peer_actions(actions: &[SavedPeerActions]) -> Result<(), String> {
    if actions.len() > MAX_SAVED_PEERS {
        return Err(format!(
            "intents: {} peers exceed the limit of {MAX_SAVED_PEERS}",
            actions.len()
        ));
    }
    for (index, entry) in actions.iter().enumerate() {
        let what = format!("intents[{index}]");
        if !(0.0..=100.0).contains(&entry.hp) || entry.alive != (entry.hp > 0.0) {
            return Err(format!("{what}: inconsistent health"));
        }
        if !entry.peer.is_client() {
            return Err(format!(
                "{what}: peer {} is not a client peer id",
                entry.peer.raw()
            ));
        }
        if actions[..index].iter().any(|other| other.peer == entry.peer) {
            return Err(format!("{what}: duplicate peer {}", entry.peer.raw()));
        }
        if entry.ammo > MAX_AMMO {
            return Err(format!(
                "{what}: ammo {} exceeds MAX_AMMO {MAX_AMMO}",
                entry.ammo
            ));
        }
        finite(entry.tokens, &format!("{what}.tokens"))?;
        if entry.tokens < 0.0 || entry.tokens > INTENT_RATE_BURST {
            return Err(format!(
                "{what}: tokens {} out of range 0..={}",
                entry.tokens,
                INTENT_RATE_BURST
            ));
        }
    }
    Ok(())
}

/// Validates a saved authoritative item store (keys, sections, counts, floats, owners).
///
/// Linear in the number of items: a duplicate key is found through a set of the
/// keys seen so far (the prefix scan made a full 65 536-item save quadratic,
/// review 95 N2) and the diagnostic paths are written into reused buffers
/// instead of being formatted for every element. The validation order and every
/// error message are unchanged.
pub fn validate_items(saved: &SavedItems) -> Result<(), String> {
    if saved.items.len() > MAX_SAVED_ITEMS {
        return Err(format!(
            "items: {} items exceed the limit of {MAX_SAVED_ITEMS}",
            saved.items.len()
        ));
    }
    let mut seen_keys: HashSet<u64> = HashSet::with_capacity(saved.items.len());
    let mut what = String::with_capacity(24);
    let mut sub = String::with_capacity(40);
    for (index, item) in saved.items.iter().enumerate() {
        what.clear();
        let _ = write!(&mut what, "items[{index}]");
        let expected_key = ITEM_KEY_BASE + u64::from(item.spawn_id);
        if item.key != expected_key {
            return Err(format!(
                "{what}: key {} does not match ITEM_KEY_BASE + spawn_id ({expected_key})",
                item.key
            ));
        }
        if !seen_keys.insert(item.key) {
            return Err(format!("{what}: duplicate item key {}", item.key));
        }
        sub.clear();
        let _ = write!(&mut sub, "{what}.section");
        validate_text(&item.section, &sub)?;
        if item.count > MAX_SAVED_COUNT {
            return Err(format!(
                "{what}: count {} exceeds {MAX_SAVED_COUNT}",
                item.count
            ));
        }
        for (axis, value) in item.position.iter().enumerate() {
            if value.is_finite() {
                continue;
            }
            sub.clear();
            let _ = write!(&mut sub, "{what}.position[{axis}]");
            finite(*value, &sub)?;
        }
        if item.visual_ids.len() > MAX_SAVED_VISUAL_IDS {
            return Err(format!(
                "{what}: {} visual ids exceed the limit of {MAX_SAVED_VISUAL_IDS}",
                item.visual_ids.len()
            ));
        }
        if let Some(peer) = item.taken_by {
            if !peer.is_client() {
                return Err(format!(
                    "{what}: taken_by peer {} is not a client peer id",
                    peer.raw()
                ));
            }
        }
        if !item.taken && item.taken_by.is_some() {
            return Err(format!(
                "{what}: owner peer {} set on an item that is still in the world",
                item.taken_by.map(|peer| peer.raw()).unwrap_or(0)
            ));
        }
    }
    if saved.inventories.len() > MAX_SAVED_PEERS {
        return Err(format!(
            "items: {} inventories exceed the limit of {MAX_SAVED_PEERS}",
            saved.inventories.len()
        ));
    }
    let mut seen_peers: HashSet<PeerId> = HashSet::with_capacity(saved.inventories.len());
    for (index, (peer, entries)) in saved.inventories.iter().enumerate() {
        what.clear();
        let _ = write!(&mut what, "inventories[{index}]");
        if !peer.is_client() {
            return Err(format!(
                "{what}: peer {} is not a client peer id",
                peer.raw()
            ));
        }
        if !seen_peers.insert(*peer) {
            return Err(format!("{what}: duplicate peer {}", peer.raw()));
        }
        if entries.len() > MAX_SAVED_INVENTORY_ENTRIES {
            return Err(format!(
                "{what}: {} entries exceed the limit of {MAX_SAVED_INVENTORY_ENTRIES}",
                entries.len()
            ));
        }
        for (slot, (section, count)) in entries.iter().enumerate() {
            sub.clear();
            let _ = write!(&mut sub, "{what}[{slot}].section");
            validate_text(section, &sub)?;
            if *count > MAX_SAVED_COUNT {
                return Err(format!(
                    "{what}[{slot}]: count {count} exceeds {MAX_SAVED_COUNT}"
                ));
            }
        }
    }
    Ok(())
}

mod codec;
pub use codec::*;

#[cfg(test)]
mod tests;
