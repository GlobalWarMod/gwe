//! `Players` / `Items` / `Intents` payload codecs and the `NetSession` save hooks (wave 44E).

use std::time::Instant;

use gwe_net::Tick;
use gwe_save::{Reader, SaveError, Writer};

use super::super::{NetRole, NetSession};
use super::*;
// ---------------------------------------------------------------------------------------------
// Payload codecs
// ---------------------------------------------------------------------------------------------

fn write_player_state(w: &mut Writer, state: &PlayerState) {
    w.u16(state.peer.raw());
    w.u32(state.acked_seq);
    for value in state.position {
        w.f32(value);
    }
    for value in state.velocity {
        w.f32(value);
    }
    w.f32(state.yaw);
    w.f32(state.pitch);
    w.bool(state.grounded);
    w.u32(state.flags);
}

fn read_player_state(r: &mut Reader) -> Result<PlayerState, SaveError> {
    Ok(PlayerState {
        gait_phase: None,
        peer: PeerId::new(r.u16()?),
        acked_seq: r.u32()?,
        position: [r.f32()?, r.f32()?, r.f32()?],
        velocity: [r.f32()?, r.f32()?, r.f32()?],
        yaw: r.f32()?,
        pitch: r.f32()?,
        grounded: r.bool()?,
        flags: r.u32()?,
    })
}

fn check_version(version: u32, what: &str) -> Result<(), String> {
    if version != SERVER_SECTION_VERSION {
        return Err(format!(
            "{what} payload version {version} (supported {SERVER_SECTION_VERSION})"
        ));
    }
    Ok(())
}

fn check_end(r: &Reader, what: &str) -> Result<(), String> {
    if !r.is_empty() {
        return Err(format!("{what}: {} trailing byte(s)", r.remaining()));
    }
    Ok(())
}

/// Encodes the `Players` section payload (`SavedPlayers` + held reconnect sessions).
pub fn encode_players_section(session: &SavedSession) -> Result<Vec<u8>, String> {
    validate_saved_players(&session.players).map_err(|e| format!("players: {e}"))?;
    validate_saved_grace(session)?;
    let mut w = Writer::new();
    w.u32(SERVER_SECTION_VERSION);
    let players = &session.players;
    w.u64(players.tick);
    match &players.host {
        Some(host) => {
            w.u8(1);
            write_player_state(&mut w, host);
        }
        None => w.u8(0),
    }
    w.u32(players.peers.len() as u32);
    for peer in &players.peers {
        write_player_state(&mut w, &peer.state);
        match peer.last_accepted_seq {
            Some(seq) => {
                w.u8(1);
                w.u32(seq);
            }
            None => w.u8(0),
        }
        w.u32(peer.last_applied_seq);
        w.u64(peer.commands_applied);
        w.u32(peer.queue.len() as u32);
        for command in &peer.queue {
            w.u32(command.seq);
            w.u64(command.tick.raw());
            w.f32(command.axes[0]);
            w.f32(command.axes[1]);
            w.f32(command.yaw);
            w.f32(command.pitch);
            w.u32(command.buttons);
            w.u8(command.flags());
        }
    }
    w.u32(session.grace.len() as u32);
    for entry in &session.grace {
        w.u64(entry.token);
        w.u16(entry.peer.raw());
        w.u64(entry.remaining_ms);
        w.str(&entry.name);
    }
    Ok(w.into_vec())
}

/// Decodes and validates a `Players` section payload.
pub fn decode_players_section(bytes: &[u8]) -> Result<SavedSession, String> {
    let mut r = Reader::new(bytes);
    let version = r.u32().map_err(|e| format!("players: {e}"))?;
    check_version(version, "players")?;
    let tick = r.u64().map_err(|e| format!("players: {e}"))?;
    let host = match r.u8().map_err(|e| format!("players: {e}"))? {
        0 => None,
        1 => Some(read_player_state(&mut r).map_err(|e| format!("players host: {e}"))?),
        other => return Err(format!("players: invalid host flag {other}")),
    };
    let peer_count = r.u32().map_err(|e| format!("players: {e}"))? as usize;
    if peer_count > MAX_SAVED_PEERS {
        return Err(format!(
            "players: {peer_count} peers exceed the limit of {MAX_SAVED_PEERS}"
        ));
    }
    let mut peers = Vec::with_capacity(peer_count);
    for index in 0..peer_count {
        let what = format!("players[{index}]");
        let state = read_player_state(&mut r).map_err(|e| format!("{what}: {e}"))?;
        let last_accepted_seq = match r.u8().map_err(|e| format!("{what}: {e}"))? {
            0 => None,
            1 => Some(r.u32().map_err(|e| format!("{what}: {e}"))?),
            other => return Err(format!("{what}: invalid seq flag {other}")),
        };
        let last_applied_seq = r.u32().map_err(|e| format!("{what}: {e}"))?;
        let commands_applied = r.u64().map_err(|e| format!("{what}: {e}"))?;
        let queue_len = r.u32().map_err(|e| format!("{what}: {e}"))? as usize;
        if queue_len > MAX_INPUT_QUEUE {
            return Err(format!(
                "{what}: {queue_len} queued commands exceed the limit of {MAX_INPUT_QUEUE}"
            ));
        }
        let mut queue = Vec::with_capacity(queue_len);
        for slot in 0..queue_len {
            let seq = r.u32().map_err(|e| format!("{what}.queue[{slot}]: {e}"))?;
            let tick = Tick::new(r.u64().map_err(|e| format!("{what}.queue[{slot}]: {e}"))?);
            let axes = [
                r.f32().map_err(|e| format!("{what}.queue[{slot}]: {e}"))?,
                r.f32().map_err(|e| format!("{what}.queue[{slot}]: {e}"))?,
            ];
            let yaw = r.f32().map_err(|e| format!("{what}.queue[{slot}]: {e}"))?;
            let pitch = r.f32().map_err(|e| format!("{what}.queue[{slot}]: {e}"))?;
            let buttons = r.u32().map_err(|e| format!("{what}.queue[{slot}]: {e}"))?;
            let flags = r.u8().map_err(|e| format!("{what}.queue[{slot}]: {e}"))?;
            let mut command = InputCommand {
                tick,
                seq,
                axes,
                yaw,
                pitch,
                buttons,
                jump: false,
                run: false,
                sprint: false,
            };
            command
                .set_flags(flags)
                .map_err(|e| format!("{what}.queue[{slot}]: {e}"))?;
            queue.push(command);
        }
        peers.push(SavedPeer {
            peer: state.peer,
            state,
            last_accepted_seq,
            last_applied_seq,
            commands_applied,
            queue,
        });
    }
    let grace_count = r.u32().map_err(|e| format!("players: {e}"))? as usize;
    if grace_count > MAX_SAVED_PEERS {
        return Err(format!(
            "players: {grace_count} grace entries exceed the limit of {MAX_SAVED_PEERS}"
        ));
    }
    let mut grace = Vec::with_capacity(grace_count);
    for index in 0..grace_count {
        let what = format!("grace[{index}]");
        let token = r.u64().map_err(|e| format!("{what}: {e}"))?;
        let peer = PeerId::new(r.u16().map_err(|e| format!("{what}: {e}"))?);
        let remaining_ms = r.u64().map_err(|e| format!("{what}: {e}"))?;
        let name = r
            .str_limited(MAX_SAVED_STRING_BYTES, "grace name")
            .map_err(|e| format!("{what}: {e}"))?
            .to_owned();
        grace.push(SavedGraceEntry {
            token,
            name,
            peer,
            remaining_ms,
        });
    }
    check_end(&r, "players")?;
    let session = SavedSession {
        players: SavedPlayers { tick, host, peers },
        grace,
    };
    validate_saved_players(&session.players)?;
    validate_saved_grace(&session)?;
    Ok(session)
}

/// Encodes the `Items` section payload (authoritative items + inventories).
pub fn encode_items_section(saved: &SavedItems) -> Result<Vec<u8>, String> {
    validate_items(saved)?;
    let mut w = Writer::new();
    w.u32(SERVER_SECTION_VERSION);
    w.u32(saved.items.len() as u32);
    for item in &saved.items {
        w.u64(item.key);
        w.u32(item.spawn_id);
        w.str(&item.section);
        w.u32(item.count);
        for value in item.position {
            w.f32(value);
        }
        w.u32(item.visual_ids.len() as u32);
        for id in &item.visual_ids {
            w.u32(*id);
        }
        // Plan 69 C1: taken flag (0 = in the world, 1 = taken by a live session owner,
        // 2 = taken with no owner after the owner left for good). Still payload version 1:
        // earlier builds wrote only 0/1 and are read unchanged; they reject flag 2 with a
        // readable "invalid taken flag" error instead of silently misreading an item.
        if !item.taken {
            w.u8(0);
        } else if let Some(peer) = item.taken_by {
            w.u8(1);
            w.u16(peer.raw());
        } else {
            w.u8(2);
        }
    }
    w.u32(saved.inventories.len() as u32);
    for (peer, entries) in &saved.inventories {
        w.u16(peer.raw());
        w.u32(entries.len() as u32);
        for (section, count) in entries {
            w.str(section);
            w.u32(*count);
        }
    }
    Ok(w.into_vec())
}

/// Decodes and validates an `Items` section payload.
pub fn decode_items_section(bytes: &[u8]) -> Result<SavedItems, String> {
    let mut r = Reader::new(bytes);
    let version = r.u32().map_err(|e| format!("items: {e}"))?;
    check_version(version, "items")?;
    let item_count = r.u32().map_err(|e| format!("items: {e}"))? as usize;
    if item_count > MAX_SAVED_ITEMS {
        return Err(format!(
            "items: {item_count} items exceed the limit of {MAX_SAVED_ITEMS}"
        ));
    }
    let mut items = Vec::with_capacity(item_count.min(1024));
    for index in 0..item_count {
        let what = format!("items[{index}]");
        let key = r.u64().map_err(|e| format!("{what}: {e}"))?;
        let spawn_id = r.u32().map_err(|e| format!("{what}: {e}"))?;
        let section = r
            .str_limited(MAX_SAVED_STRING_BYTES, "item section")
            .map_err(|e| format!("{what}: {e}"))?
            .to_owned();
        let count = r.u32().map_err(|e| format!("{what}: {e}"))?;
        let position = [
            r.f32().map_err(|e| format!("{what}: {e}"))?,
            r.f32().map_err(|e| format!("{what}: {e}"))?,
            r.f32().map_err(|e| format!("{what}: {e}"))?,
        ];
        let visual_count = r.u32().map_err(|e| format!("{what}: {e}"))? as usize;
        if visual_count > MAX_SAVED_VISUAL_IDS {
            return Err(format!(
                "{what}: {visual_count} visual ids exceed the limit of {MAX_SAVED_VISUAL_IDS}"
            ));
        }
        let mut visual_ids = Vec::with_capacity(visual_count.min(64));
        for slot in 0..visual_count {
            visual_ids.push(
                r.u32()
                    .map_err(|e| format!("{what}.visuals[{slot}]: {e}"))?,
            );
        }
        let (taken, taken_by) = match r.u8().map_err(|e| format!("{what}: {e}"))? {
            0 => (false, None),
            1 => (
                true,
                Some(PeerId::new(r.u16().map_err(|e| format!("{what}: {e}"))?)),
            ),
            2 => (true, None),
            other => return Err(format!("{what}: invalid taken flag {other}")),
        };
        items.push(ServerItem {
            key,
            spawn_id,
            section,
            count,
            position,
            visual_ids,
            taken,
            taken_by,
        });
    }
    let inventory_count = r.u32().map_err(|e| format!("items: {e}"))? as usize;
    if inventory_count > MAX_SAVED_PEERS {
        return Err(format!(
            "items: {inventory_count} inventories exceed the limit of {MAX_SAVED_PEERS}"
        ));
    }
    let mut inventories = Vec::with_capacity(inventory_count);
    for index in 0..inventory_count {
        let what = format!("inventories[{index}]");
        let peer = PeerId::new(r.u16().map_err(|e| format!("{what}: {e}"))?);
        let entry_count = r.u32().map_err(|e| format!("{what}: {e}"))? as usize;
        if entry_count > MAX_SAVED_INVENTORY_ENTRIES {
            return Err(format!(
                "{what}: {entry_count} entries exceed the limit of {MAX_SAVED_INVENTORY_ENTRIES}"
            ));
        }
        let mut entries = Vec::with_capacity(entry_count.min(64));
        for slot in 0..entry_count {
            let section = r
                .str_limited(MAX_SAVED_STRING_BYTES, "inventory section")
                .map_err(|e| format!("{what}[{slot}]: {e}"))?
                .to_owned();
            let count = r
                .u32()
                .map_err(|e| format!("{what}[{slot}]: {e}"))?;
            entries.push((section, count));
        }
        inventories.push((peer, entries));
    }
    check_end(&r, "items")?;
    let saved = SavedItems {
        items,
        inventories,
    };
    validate_items(&saved)?;
    Ok(saved)
}

/// Encodes the `Intents` section payload (per-peer authority state + clock base).
pub fn encode_intents_section(authority: &SavedAuthority) -> Result<Vec<u8>, String> {
    validate_peer_actions(&authority.peers)?;
    let mut w = Writer::new();
    // Keep v1 byte-for-byte when no partial health would be lost.
    let wounded = authority.peers.iter().any(|p| p.alive && p.hp < 100.);
    w.u32(if wounded { 2 } else { SERVER_SECTION_VERSION });
    w.u64(authority.now_ms);
    w.u32(authority.peers.len() as u32);
    for entry in &authority.peers {
        w.u16(entry.peer.raw());
        w.bool(entry.joined);
        w.bool(entry.alive);
        if wounded { w.f32(entry.hp); }
        w.bool(entry.armed);
        w.u32(entry.ammo);
        w.u64(entry.reload_until_ms);
        match entry.last_fire_ms {
            Some(value) => {
                w.u8(1);
                w.u64(value);
            }
            None => w.u8(0),
        }
        match entry.last_seq {
            Some(value) => {
                w.u8(1);
                w.u32(value);
            }
            None => w.u8(0),
        }
        w.f32(entry.tokens);
        w.u64(entry.last_token_ms);
    }
    Ok(w.into_vec())
}

/// Decodes and validates an `Intents` section payload.
pub fn decode_intents_section(bytes: &[u8]) -> Result<SavedAuthority, String> {
    let mut r = Reader::new(bytes);
    let version = r.u32().map_err(|e| format!("intents: {e}"))?;
    if version != 2 { check_version(version, "intents")?; }
    let now_ms = r.u64().map_err(|e| format!("intents: {e}"))?;
    let peer_count = r.u32().map_err(|e| format!("intents: {e}"))? as usize;
    if peer_count > MAX_SAVED_PEERS {
        return Err(format!(
            "intents: {peer_count} peers exceed the limit of {MAX_SAVED_PEERS}"
        ));
    }
    let mut peers = Vec::with_capacity(peer_count);
    for index in 0..peer_count {
        let what = format!("intents[{index}]");
        let peer = PeerId::new(r.u16().map_err(|e| format!("{what}: {e}"))?);
        let joined = r.bool().map_err(|e| format!("{what}: {e}"))?;
        let alive = r.bool().map_err(|e| format!("{what}: {e}"))?;
        let hp = if version == 2 {
            r.f32().map_err(|e| format!("{what}: {e}"))?
        } else if alive { 100. } else { 0. };
        let armed = r.bool().map_err(|e| format!("{what}: {e}"))?;
        let ammo = r.u32().map_err(|e| format!("{what}: {e}"))?;
        let reload_until_ms = r.u64().map_err(|e| format!("{what}: {e}"))?;
        let last_fire_ms = match r.u8().map_err(|e| format!("{what}: {e}"))? {
            0 => None,
            1 => Some(r.u64().map_err(|e| format!("{what}: {e}"))?),
            other => return Err(format!("{what}: invalid fire flag {other}")),
        };
        let last_seq = match r.u8().map_err(|e| format!("{what}: {e}"))? {
            0 => None,
            1 => Some(r.u32().map_err(|e| format!("{what}: {e}"))?),
            other => return Err(format!("{what}: invalid seq flag {other}")),
        };
        let tokens = r.f32().map_err(|e| format!("{what}: {e}"))?;
        let last_token_ms = r.u64().map_err(|e| format!("{what}: {e}"))?;
        peers.push(SavedPeerActions {
            peer,
            joined,
            alive,
            hp,
            armed,
            ammo,
            reload_until_ms,
            last_fire_ms,
            last_seq,
            tokens,
            last_token_ms,
        });
    }
    check_end(&r, "intents")?;
    validate_peer_actions(&peers)?;
    Ok(SavedAuthority { now_ms, peers })
}

// ---------------------------------------------------------------------------------------------
// NetSession integration
// ---------------------------------------------------------------------------------------------

impl NetSession {
    /// Host: encodes the `Players` section payload from the live authoritative player
    /// simulation plus the held reconnect sessions (joined clients that own a session token
    /// keep the full grace window so they can resume after a restart).
    pub fn encode_players_section(&self) -> Result<Vec<u8>, String> {
        if self.role != NetRole::Host {
            return Err("only a host session has server state to save".to_owned());
        }
        let server = self
            .server_players
            .as_ref()
            .ok_or_else(|| "server player layer is not configured".to_owned())?;
        let mut players = server.save_state();
        // A server save resumes characters, never the dead connection's
        // controls. Keep the legacy queue field readable for older saves.
        for peer in &mut players.peers {
            peer.queue.clear();
            peer.last_accepted_seq = (peer.last_applied_seq != 0).then_some(peer.last_applied_seq);
        }
        let session = SavedSession {
            players,
            grace: self.save_grace_snapshot(Instant::now()),
        };
        encode_players_section(&session)
    }

    /// Host: encodes the `Items` section payload from the authoritative item store.
    pub fn encode_items_section(&self) -> Result<Vec<u8>, String> {
        if self.role != NetRole::Host {
            return Err("only a host session has server state to save".to_owned());
        }
        let (items, inventories) = self.wave22c.authority.items().save_state();
        encode_items_section(&SavedItems { items, inventories })
    }

    /// Host: encodes the `Intents` section payload from the intent authority state.
    pub fn encode_intents_section(&self) -> Result<Vec<u8>, String> {
        if self.role != NetRole::Host {
            return Err("only a host session has server state to save".to_owned());
        }
        let authority = SavedAuthority {
            now_ms: self.action_ms(),
            peers: self.wave22c.authority.save_peer_actions(),
        };
        encode_intents_section(&authority)
    }

    /// Host: decodes and validates the three server section payloads without touching the
    /// session (used to validate a save before applying any part of it).
    pub fn decode_server_sections(
        players: &[u8],
        items: &[u8],
        intents: &[u8],
    ) -> Result<DecodedServerSections, String> {
        let session = decode_players_section(players)?;
        let items = decode_items_section(items)?;
        let authority = decode_intents_section(intents)?;
        Ok(DecodedServerSections {
            session,
            items,
            authority,
        })
    }

    /// Host: applies decoded server sections: restores the player simulation, the intent
    /// authority (timers rebased onto the current session clock) and the item store, and
    /// installs the saved held reconnect sessions. Restored peers without a resumable held
    /// session (no token, grace disabled, or the remaining grace already elapsed) are dropped
    /// â€” their picked-up items stay taken. All payloads were validated by
    /// [`NetSession::decode_server_sections`] (and are validated again here) before any live
    /// state changes.
    pub fn apply_server_sections(
        &mut self,
        decoded: DecodedServerSections,
    ) -> Result<ServerSaveApplied, String> {
        if self.role != NetRole::Host {
            return Err("server sections can only be applied to a host session".to_owned());
        }
        if self.server_players.is_none() {
            return Err(
                "server player layer is not configured (configure_players first)".to_owned(),
            );
        }
        validate_saved_players(&decoded.session.players)?;
        validate_saved_grace(&decoded.session)?;
        validate_peer_actions(&decoded.authority.peers)?;
        validate_items(&decoded.items)?;
        let now = Instant::now();
        let restored_peers: Vec<PeerId> = decoded
            .session
            .players
            .peers
            .iter()
            .map(|peer| peer.peer)
            .collect();
        let authority_peers = decoded.authority.peers.len();
        let items = decoded.items.items.len();
        // 1) held reconnect sessions first (pure state change of the reconnect table).
        let held = self.host_restore_grace_sessions(decoded.session.grace, now)?;
        // 2) player simulation (controllers restored to the saved authoritative states).
        if let Some(server) = self.server_players.as_mut() {
            server.restore_state(&decoded.session.players)?;
        }
        // 3) intent authority: peer actions rebased onto the new session clock + items.
        let now_ms = self.action_ms();
        self.wave22c
            .authority
            .restore_state(decoded.authority, decoded.items, now_ms)?;
        // 4) drop restored peers that cannot be resumed.
        let dropped: Vec<PeerId> = restored_peers
            .iter()
            .copied()
            .filter(|peer| !held.contains(peer))
            .collect();
        for peer in &dropped {
            if let Some(server) = self.server_players.as_mut() {
                server.remove_peer(*peer);
            }
            self.wave22c.authority.peer_left(*peer);
        }
        // 5) queued intents of the previous run never cross a save boundary.
        self.wave22c.pending_intents.clear();
        Ok(ServerSaveApplied {
            peers: restored_peers.len(),
            held: held.len(),
            dropped: dropped.len(),
            items,
            authority_peers,
        })
    }
}
