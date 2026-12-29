//! Session-scoped barrier on the existing ordered reliable transport.
use super::*;
#[path = "travel_inventory.rs"]
mod inventory;
const CONTROL: &[u8; 4] = b"GWT1";
const WORLD: &[u8; 4] = b"GWW1";
const HEADER: usize = 12;
#[derive(Default)]
pub(super) struct Travel {
    serial: u64,
    pub(super) epochs: HashMap<PeerId, u64>,
    pending: Option<Pending>,
    redirect: Option<String>,
    staged: Option<Box<NetSession>>,
    staging: bool,
    exports: Vec<inventory::Outgoing>,
    receipts: std::collections::BTreeSet<inventory::Ticket>,
    ticket: Option<inventory::Ticket>,
    requested: bool,
    received: Option<bool>,
}
struct Pending {
    start: Instant,
    level: String,
    gate: u32,
    map: Option<SessionMap>,
    votes: HashMap<PeerId, Option<u64>>,
    committed: bool,
}
fn valid(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 128
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
}
// A remote server cannot choose a new endpoint. Only local configuration
// can authorize a different port on the same numeric host.
fn endpoint(source: &str, level: &str, ports: &str) -> Option<String> {
    let mut addr: std::net::SocketAddr = source.parse().ok()?;
    let port = ports
        .split(',')
        .filter_map(|s| s.split_once('='))
        .find(|(k, _)| *k == level)?
        .1
        .parse::<u16>()
        .ok()?;
    if port == 0 || addr.port() == port {
        return None;
    }
    addr.set_port(port);
    Some(addr.to_string())
}
#[test]
fn travel_endpoint_is_local_policy() {
    assert_eq!(
        endpoint("127.0.0.1:42", "map", "x=20,map=43").as_deref(),
        Some("127.0.0.1:43")
    );
    for s in ["map=0", "map=42", "x=43", "map=192.0.2.1:43"] {
        assert!(endpoint("127.0.0.1:42", "map", s).is_none());
    }
}
impl NetSession {
    /// One-shot administrative handoff. No world barrier or epoch change for peers staying here.
    pub fn travel_offer(&mut self, player: &str, level: &str, gate: u32) -> Result<bool, String> {
        if self.role != NetRole::Host || self.travel.pending.is_some() || !valid(level) {
            return Err("invalid transfer".into());
        }
        let mut matching = self.clients.iter().filter(|c| c.name == player);
        let Some(peer) = matching.next().map(|c| c.peer) else {
            return Ok(false);
        };
        if matching.next().is_some() {
            return Err("ambiguous travel player".into());
        }
        self.offer_peer(peer, level, gate)?;
        Ok(true)
    }
    /// Offer a validated edge to one joined peer, leaving other streams intact.
    pub fn offer_peer(&mut self, peer: PeerId, level: &str, gate: u32) -> Result<(), String> {
        if self.role != NetRole::Host
            || self.travel.pending.is_some()
            || !valid(level)
            || !self.clients.iter().any(|c| c.peer == peer)
        {
            return Err("unavailable travel peer".into());
        }
        self.travel.serial = self
            .travel
            .serial
            .checked_add(1)
            .ok_or("travel counter overflow")?;
        let mut data = gate.to_le_bytes().to_vec();
        data.extend(level.as_bytes());
        let kind = if let Some(ticket) = self.export_inventory(peer, level)? {
            data.extend(ticket);
            6
        } else {
            5
        };
        let result = self.control(peer, kind, &data);
        if result.is_err() {
            self.settle_exports(Some((self.travel.serial, peer)));
        }
        result
    }

    pub fn travel_peer_count(&self) -> usize {
        self.clients.len()
    }
    pub fn travel_target(&self) -> Option<(&str, u32)> {
        self.travel
            .pending
            .as_ref()
            .map(|p| (p.level.as_str(), p.gate))
    }
    pub fn travel_committed(&self) -> bool {
        self.travel.pending.as_ref().is_some_and(|p| p.committed)
    }
    fn control(&mut self, peer: PeerId, kind: u8, payload: &[u8]) -> Result<(), String> {
        let mut b = CONTROL.to_vec();
        b.extend(self.travel.serial.to_le_bytes());
        b.push(kind);
        b.extend(payload);
        self.transport
            .send(peer, Channel::ReliableOrdered, &b)
            .map_err(|e| format!("travel: {e}"))
    }
    pub fn travel_begin(&mut self, level: &str, gate: u32) -> Result<(), String> {
        if self.closed
            || self.role != NetRole::Host
            || self.travel.pending.is_some()
            || !valid(level)
        {
            return Err("invalid travel request".into());
        }
        self.travel.serial = self
            .travel
            .serial
            .checked_add(1)
            .ok_or("travel counter overflow")?;
        let peers = self.joined_peers();
        self.travel.pending = Some(Pending {
            start: Instant::now(),
            level: level.into(),
            gate,
            map: None,
            votes: peers.iter().copied().map(|p| (p, None)).collect(),
            committed: false,
        });
        let mut b = gate.to_le_bytes().to_vec();
        b.extend(level.as_bytes());
        for peer in peers {
            if let Err(e) = self.control(peer, 1, &b) {
                self.travel_abort();
                return Err(e);
            }
        }
        Ok(())
    }
    pub fn travel_ready(&mut self, map: SessionMap) -> Result<(), String> {
        let hash = map.network_identity().combined_hash();
        let p = self.travel.pending.as_mut().ok_or("no travel request")?;
        if p.level != map.identity.name || p.map.is_some() {
            self.travel_abort();
            return Err("wrong or duplicate travel destination".into());
        }
        if let Some(addr) = self.travel.redirect.as_ref() {
            let mut next = Self::client_map(addr, &self.name, map.clone())?;
            next.travel.staging = true;
            self.travel.staged = Some(Box::new(next));
            p.map = Some(map);
            return Ok(());
        }
        p.map = Some(map);
        if self.role == NetRole::Client {
            self.control(PeerId::SERVER, 2, &hash.to_le_bytes())?;
        }
        self.travel_poll();
        Ok(())
    }
    pub fn travel_abort(&mut self) {
        self.travel.ticket = None;
        self.travel.redirect = None;
        if let Some(mut next) = self.travel.staged.take() {
            next.shutdown()
        }
        if let Some(p) = self.travel.pending.take() {
            if p.committed && self.role == NetRole::Client {
                self.fail("travel failed after commit".into());
                return;
            }
            if self.role == NetRole::Client {
                let _ = self.control(PeerId::SERVER, 4, &[]);
            } else {
                for peer in p.votes.keys() {
                    let _ = self.control(*peer, 4, &[]);
                }
            }
            log::warn!("travel aborted {}", p.level);
        }
    }
    pub(super) fn travel_poll(&mut self) {
        self.settle_exports(None);
        let Some(p) = self.travel.pending.as_ref() else {
            return;
        };
        if self.role == NetRole::Client && !self.is_connected() {
            self.travel_abort();
            return;
        }
        // A host vote only authorizes installation. A late join or drop
        // before travel_finish invalidates the unanimous vote.
        if self.role == NetRole::Host
            && (p.votes.len() != self.clients.len()
                || self.clients.iter().any(|c| !p.votes.contains_key(&c.peer)))
        {
            self.travel_abort();
            return;
        }
        if self.travel.redirect.is_some() {
            if p.start.elapsed() > Duration::from_secs(60) {
                self.travel_abort();
                return;
            }
            if let Some(next) = self.travel.staged.as_mut() {
                next.poll();
                if next.take_fatal().is_some() {
                    self.travel_abort();
                    return;
                }
                if next.is_connected() {
                    if let Some(ticket) = self.travel.ticket {
                        if !next.travel.requested {
                            next.travel.requested = true;
                            if next.control(PeerId::SERVER, 7, &ticket).is_err() {
                                self.travel_abort();
                            }
                            return;
                        }
                        match next.travel.received {
                            Some(true) => {}
                            Some(false) => {
                                self.travel_abort();
                                return;
                            }
                            None => return,
                        }
                    }
                    self.travel.pending.as_mut().unwrap().committed = true;
                }
            }
            return;
        }
        if p.committed {
            return;
        }
        if p.start.elapsed() > Duration::from_secs(60) {
            // After voting ready the host may already have switched while
            // its reliable commit is still being retransmitted. Never
            // silently resume the old world in that ambiguous state.
            if self.role == NetRole::Client && p.map.is_some() {
                if p.start.elapsed() > Duration::from_secs(90) {
                    self.travel.pending = None;
                    self.fail("travel decision timed out".into());
                }
                return;
            }
            self.travel_abort();
            return;
        }
        if self.role != NetRole::Host {
            return;
        }
        let Some(map) = &p.map else { return };
        let hash = map.network_identity().combined_hash();
        if p.votes.values().flatten().any(|v| *v != hash) {
            log::warn!("travel destination fingerprint mismatch");
            self.travel_abort();
            return;
        }
        if p.votes.values().any(Option::is_none) {
            return;
        }
        // A unanimous vote authorizes installation on the host. Clients
        // stay staged until the host actually exchanges its live scene.
        self.travel.pending.as_mut().unwrap().committed = true;
    }
    pub fn travel_finish(
        &mut self,
        mut players: Option<players::ServerPlayers>,
    ) -> Result<(), String> {
        if !self.travel_committed() {
            return Err("travel is not committed".into());
        }
        if let Some(mut next) = self.travel.staged.take() {
            next.travel.staging = false;
            self.shutdown();
            std::mem::swap(self, &mut next);
            log::info!("travel independent session connected {}", self.connect_addr);
            return Ok(());
        }
        let mut rep = replication::HostReplication::new(self.host_rep.config());
        rep.set_max_payload(self.transport.max_payload().saturating_sub(HEADER));
        let peers = self.joined_peers();
        for peer in &peers {
            if let Some(server) = players.as_mut() {
                server.add_peer(*peer)?;
            }
            rep.client_joined(*peer);
        }
        // Held players move with the campaign but have no active transport
        // and must neither vote nor receive replication until they reconnect.
        if let Some(server) = players.as_mut() {
            for held in &self.reconnect.grace_entries {
                server.add_peer(held.peer)?;
            }
        }
        let map = self.travel.pending.take().unwrap().map.unwrap();
        if self.role == NetRole::Host {
            let hash = map.network_identity().combined_hash();
            for &peer in &peers {
                if let Err(e) = self.control(peer, 3, &hash.to_le_bytes()) {
                    self.fail(e.clone());
                    return Err(e);
                }
            }
        }
        self.travel.epochs.clear();
        if self.role == NetRole::Host {
            for peer in peers {
                self.travel.epochs.insert(peer, self.travel.serial);
            }
        } else {
            self.travel
                .epochs
                .insert(PeerId::SERVER, self.travel.serial);
        }
        self.identity = map.identity.clone();
        self.attach_map(map);
        self.host_rep = rep;
        self.client_rep = replication::ClientReplication::new();
        self.remote_players = players::RemotePlayers::new();
        self.predictor = (self.role == NetRole::Client).then(players::ClientPredictor::new);
        if let Some(old) = std::mem::replace(&mut self.server_players, players) {
            let _ = std::thread::Builder::new()
                .name("gwe-net-retire".into())
                .spawn(move || drop(old));
        }
        self.player_accum = 0.;
        self.last_player_poll = Instant::now();
        self.player_ticks_since_broadcast = 0;
        self.world_ms = None;
        self.wave22c.pending_intents.clear();
        self.wave22c.pending_game_events.clear();
        self.wave22c.authority.configure_items(&[], |_| Vec::new());
        Ok(())
    }
    pub(super) fn travel_bytes(&self, peer: PeerId, b: Vec<u8>) -> Vec<u8> {
        let Some(seq) = self.travel.epochs.get(&peer) else {
            return b;
        };
        let mut result = Vec::with_capacity(b.len() + HEADER);
        result.extend(WORLD);
        result.extend(seq.to_le_bytes());
        result.extend(b);
        result
    }
    pub(super) fn travel_input<'a>(
        &mut self,
        peer: PeerId,
        channel: Channel,
        b: &'a [u8],
    ) -> Option<&'a [u8]> {
        if b.starts_with(CONTROL) {
            if channel != Channel::ReliableOrdered || b.len() < 13 {
                return None;
            }
            let seq = u64::from_le_bytes(b[4..12].try_into().ok()?);
            if self.role == NetRole::Host && !self.clients.iter().any(|c| c.peer == peer) {
                return None;
            }
            let body = &b[13..];
            match (self.role, b[12]) {
                (NetRole::Host, 7) => {
                    let ticket = body.try_into().ok()?;
                    let ok = self.import_inventory(peer, ticket).is_ok();
                    let _ = self.control(peer, 8, &[ok as u8]);
                    return None;
                }
                (NetRole::Client, 8) if self.travel.staging && self.travel.requested => {
                    self.travel.received = Some(body == [1]);
                    return None;
                }
                (NetRole::Host, 4) => self.settle_exports(Some((seq, peer))),
                _ => {}
            }
            let (body, ticket) = if b[12] == 6 {
                let (data, key) = body.split_at_checked(body.len().checked_sub(32)?)?;
                (data, Some(key.try_into().ok()?))
            } else {
                (body, None)
            };
            if self.role == NetRole::Client
                && self.is_connected()
                && !self.travel.staging
                && matches!(b[12], 1 | 5 | 6)
                && body.len() > 4
                && seq > self.travel.serial
                && self.travel.pending.is_none()
            {
                let level = std::str::from_utf8(&body[4..]).ok()?;
                if !valid(level) {
                    return None;
                }
                if matches!(b[12], 5 | 6) {
                    let ports = std::env::var("GWE_TRAVEL_PORTS").ok()?;
                    self.travel.redirect = Some(endpoint(&self.connect_addr, level, &ports)?);
                }
                self.travel.ticket = ticket;
                self.travel.serial = seq;
                self.travel.pending = Some(Pending {
                    start: Instant::now(),
                    level: level.into(),
                    gate: u32::from_le_bytes(body[..4].try_into().ok()?),
                    map: None,
                    votes: HashMap::new(),
                    committed: false,
                });
                return None;
            }
            if seq != self.travel.serial {
                return None;
            }
            let p = self.travel.pending.as_mut()?;
            if p.committed && !(self.role == NetRole::Host && b[12] == 4) {
                return None;
            }
            match (self.role, b[12]) {
                (NetRole::Host, 4) if p.votes.contains_key(&peer) => self.travel_abort(),
                (NetRole::Client, 4) => self.travel_abort(),
                (NetRole::Host, 2) => {
                    *p.votes.get_mut(&peer)? = Some(u64::from_le_bytes(body.try_into().ok()?));
                }
                (NetRole::Client, 3) => {
                    let hash = u64::from_le_bytes(body.try_into().ok()?);
                    if p.map.as_ref()?.network_identity().combined_hash() == hash {
                        p.committed = true
                    } else {
                        self.fail("travel commit mismatch".into())
                    }
                }
                _ => {}
            }
            return None;
        }
        if let Some(epoch) = self.travel.epochs.get(&peer) {
            if b.starts_with(WORLD) && b.get(4..12) == Some(&epoch.to_le_bytes()[..]) {
                return Some(&b[HEADER..]);
            }
            return None;
        }
        Some(b)
    }
}
