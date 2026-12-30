//! Full authoritative prop snapshots and client interaction requests.
use super::{Channel, ClientPhase, NetRole, NetSession, PeerId, Transport};
use gwe_physics_rapier::RapierPhysicsWorld;
use std::collections::{BTreeMap, BTreeSet, VecDeque};

const SNAPSHOT: &[u8; 4] = b"GWP1";
const TIMED_SNAPSHOT: &[u8; 4] = b"GWP2";
const INTERACT: &[u8; 4] = b"GWI2";
const PICKUP_GRENADE: &[u8; 4] = b"GWK1";
const GRENADE_PICKED: &[u8; 4] = b"GWK2";
const GRENADE_STOCK: &[u8; 4] = b"GWK3";
const PLAYER_HEALTH: &[u8; 4] = b"GWH1";
const MAX_PICKED_GRENADE_BATCH: usize = 64;
const THROW_GRENADE: &[u8; 4] = b"GWG1";
const RELEASE: &[u8; 4] = b"GWR1";
const SNAPSHOT_HEADER: usize = SNAPSHOT.len() + size_of::<u64>();
const SNAPSHOT_CHANNEL: Channel = Channel::ReliableUnordered;
const INTERACT_CHANNEL: Channel = Channel::ReliableOrdered;

/// Upper bound for an opaque full prop snapshot before session framing.
pub const MAX_PROP_SNAPSHOT_BYTES: usize = 16 * 1024;

#[derive(Default)]
pub(super) struct PropStream {
    serial: u64,
    last_sent: Vec<u8>,
    last_clients: usize,
    idle: u8,
    applied: u64,
    bytes: u64,
    latest: Option<Vec<u8>>,
    audio_window: Option<(u64, u64)>,
    audio_start: BTreeMap<PeerId, u64>,
    interactions: VecDeque<(PeerId, u32)>,
    releases: BTreeSet<PeerId>,
    grenade_throws: VecDeque<PeerId>,
    grenade_pickups: VecDeque<(PeerId, u32)>,
    picked_grenades: BTreeSet<u32>,
    grenade_sync: BTreeMap<PeerId, usize>,
    sent_grenade_stock: BTreeMap<PeerId, [u32; 2]>,
    grenade_stock: Option<[u32; 2]>,
    sent_health: BTreeMap<PeerId, u32>,
    health: Option<f32>,
    health_changed: bool,
    reset_grabs: bool,
    client_may_hold: bool,
}

impl PropStream {
    pub(super) fn forget_peer(&mut self, peer: PeerId) {
        self.last_sent.clear();
        self.interactions.retain(|&(pending, _)| pending != peer);
        self.releases.insert(peer);
        self.grenade_throws.retain(|pending| *pending != peer);
        self.grenade_pickups.retain(|&(pending, _)| pending != peer);
        self.grenade_sync.remove(&peer);
        self.sent_grenade_stock.remove(&peer);
        self.sent_health.remove(&peer);
        self.audio_start.remove(&peer);
    }

    pub(super) fn clear_pending(&mut self) {
        self.last_sent.clear();
        self.latest = None;
        self.audio_window = None;
        self.audio_start.clear();
        self.interactions.clear();
        self.releases.clear();
        self.grenade_throws.clear();
        self.grenade_pickups.clear();
        self.picked_grenades.clear();
        self.grenade_sync.clear();
        self.sent_grenade_stock.clear();
        self.grenade_stock = None;
        self.sent_health.clear();
        self.health = None;
        self.health_changed = false;
        self.reset_grabs = true;
        self.client_may_hold = false;
    }
}

impl NetSession {
    pub(super) fn report_props(&self) {
        if self.props_enabled() {
            log::info!("net props {:?}: serial={} consumed={} payload_bytes={}",
                self.role, self.props.serial, self.props.applied, self.props.bytes);
        }
    }

    pub(super) fn props_enabled(&self) -> bool {
        self.map.as_ref().is_some_and(|map| map.props)
    }

    fn props_active(&self) -> bool {
        self.props_enabled() && self.is_connected() && self.travel_target().is_none()
    }

    /// Broadcast a complete prop snapshot to each joined client. Reliable delivery handles
    /// datagram loss and the per-world serial allows the receiver to skip older snapshots.
    pub(super) fn note_prop_join(&mut self, peer: PeerId) {
        if self.props_enabled() {
            self.props.audio_start.entry(peer).or_insert(self.world_ms.unwrap_or(0));
        }
    }

    pub fn prop_audio_window(&self) -> Option<(u64, u64)> {
        self.props.audio_window
    }

    pub fn send_props(&mut self, data: &[u8]) -> Result<(), String> {
        self.send_prop_snapshot(data, None)
    }

    pub fn send_timed_props(&mut self, data: &[u8]) -> Result<(), String> {
        self.send_prop_snapshot(data, self.world_ms)
    }

    fn send_prop_snapshot(&mut self, data: &[u8], world_ms: Option<u64>) -> Result<(), String> {
        if self.role != NetRole::Host || !self.props_active() {
            return Err("prop replication requires an active opted-in host".into());
        }
        if data.is_empty() || data.len() > MAX_PROP_SNAPSHOT_BYTES {
            return Err("prop snapshot size is outside the supported range".into());
        }
        self.sync_picked_grenades();
        self.sync_grenade_stock();
        self.sync_player_health();
        // Idle objects need only an occasional full refresh. A join or
        // disconnect must force the next update even at equal peer counts.
        if self.props.last_sent == data && self.props.last_clients == self.clients.len()
            && self.props.idle < 19
        {
            self.props.idle += 1;
            return Ok(());
        }
        let serial = self
            .props
            .serial
            .checked_add(1)
            .ok_or("prop snapshot serial exhausted")?;
        self.props.serial = serial;
        let mut first_error = None;
        for client in &self.clients {
            let peer = client.peer;
            let mut bytes = Vec::with_capacity(SNAPSHOT_HEADER + 16 + data.len());
            bytes.extend_from_slice(if world_ms.is_some() { TIMED_SNAPSHOT } else { SNAPSHOT });
            bytes.extend_from_slice(&serial.to_le_bytes());
            if let Some(now) = world_ms {
                let start = self.props.audio_start.get(&peer).copied().unwrap_or(0).min(now);
                bytes.extend_from_slice(&start.to_le_bytes());
                bytes.extend_from_slice(&now.to_le_bytes());
            }
            bytes.extend_from_slice(data);
            let framed = self.travel_bytes(peer, bytes);
            if let Err(error) = self.transport.send(peer, SNAPSHOT_CHANNEL, &framed) {
                first_error.get_or_insert_with(|| {
                    format!("prop snapshot to peer {}: {error}", peer.raw())
                });
            }
        }
        if let Some(error) = first_error {
            self.props.last_sent.clear();
            return Err(error);
        }
        self.props.last_clients = self.clients.len();
        self.props.last_sent.clear();
        self.props.last_sent.extend_from_slice(data);
        self.props.idle = 0;
        self.props.bytes += (data.len() * self.clients.len()) as u64;
        Ok(())
    }

    /// Take the newest full snapshot received since the last call.
    pub fn take_props(&mut self) -> Option<Vec<u8>> {
        if !self.props_active() || self.role != NetRole::Client {
            return None;
        }
        let bytes = self.props.latest.take()?;
        self.props.applied += 1;
        self.props.bytes += bytes.len() as u64;
        Some(bytes)
    }

    /// Request interaction with a specific level spawn, verified against the host's aim.
    pub fn send_prop_interact(&mut self, spawn: u32) -> Result<(), String> {
        let mut bytes = INTERACT.to_vec();
        bytes.extend_from_slice(&spawn.to_le_bytes());
        self.send_prop_request(bytes)?;
        self.props.client_may_hold = true;
        Ok(())
    }

    /// Relinquish a prop when the player drops it or loses local control.
    pub fn send_prop_release(&mut self) -> Result<(), String> {
        if self.props.client_may_hold && self.props_active() {
            self.send_prop_request(RELEASE.to_vec())?;
            self.props.client_may_hold = false;
        }
        Ok(())
    }

    fn send_prop_request(&mut self, request: Vec<u8>) -> Result<(), String> {
        if self.role != NetRole::Client || !self.props_active() {
            return Err("prop interaction requires an active opted-in client".into());
        }
        let bytes = self.travel_bytes(PeerId::SERVER, request);
        self.transport
            .send(PeerId::SERVER, INTERACT_CHANNEL, &bytes)
            .map_err(|error| error.to_string())
    }

    /// Take one pending request from a joined client. Only one request per peer can be queued.
    pub fn take_prop_interact(&mut self) -> Option<(PeerId, u32)> {
        if !self.props_active() || self.role != NetRole::Host {
            return None;
        }
        self.props.interactions.pop_front()
    }

    pub fn send_grenade_pickup(&mut self, spawn: u32) -> Result<(), String> {
        let mut bytes = PICKUP_GRENADE.to_vec();
        bytes.extend_from_slice(&spawn.to_le_bytes());
        self.send_prop_request(bytes)
    }

    pub fn take_picked_grenade(&mut self) -> Option<u32> {
        self.props.picked_grenades.pop_first()
    }

    /// The local client's confirmed RGD-5 and F-1 counts, in that order.
    pub fn grenade_stock(&self) -> Option<[u32; 2]> {
        self.props_active().then_some(self.props.grenade_stock).flatten()
    }

    pub fn take_player_health(&mut self) -> Option<f32> {
        std::mem::take(&mut self.props.health_changed).then_some(self.props.health).flatten()
    }

    pub(super) fn prop_player_dead(&self) -> bool {
        self.props.health == Some(0.)
    }

    /// Apply terminal contacts from the host's local weapon tick against the
    /// same collision world that produced them.
    pub fn apply_host_weapon_contacts(
        &mut self,
        world: &gwe_physics_rapier::RapierPhysicsWorld,
        segments: &[gwe_sim::sim::FlightSegment],
    ) {
        if self.role != NetRole::Host || self.closed || self.travel_target().is_some() {
            return;
        }
        let Some(server) = self.server_players.as_mut() else { return };
        for segment in segments {
            let contact = segment.contact
                .and_then(|character| world.network_character_owner(character))
                .and_then(|owner| u16::try_from(owner).ok())
                .map(PeerId::new);
            self.shot_audio.queue(super::shot_audio::ConfirmedShot {
                source: PeerId::SERVER, contact, from: segment.from, to: segment.to,
                flight: Some((segment.bullet, segment.continues)),
            });
            let Some(victim) = contact.filter(|_| !segment.continues) else { continue };
            if self.wave22c.authority.damage_peer(victim, super::intents::NET_SHOT_DAMAGE) == Some(0.) {
                server.set_peer_dead(victim);
                self.props.releases.insert(victim);
            }
        }
    }

    pub fn damage_prop_players(&mut self, mut damage_at: impl FnMut([f32; 3]) -> f32) {
        if self.role != NetRole::Host || !self.props_active() {
            return;
        }
        let Some(server) = self.server_players.as_mut() else { return };
        for client in &self.clients {
            let peer = client.peer;
            if let Some((eye, _)) = server.prop_aim(peer) {
                if self.wave22c.authority.damage_peer(peer, damage_at(eye)) == Some(0.) {
                    server.set_peer_dead(peer);
                    self.props.releases.insert(peer);
                }
            }
        }
    }

    pub(super) fn sync_player_health(&mut self) {
        for client in &self.clients {
            let peer = client.peer;
            let Some(hp) = self.wave22c.authority.peer_hp(peer) else { continue };
            if self.props.sent_health.get(&peer) == Some(&hp.to_bits()) {
                continue;
            }
            let mut bytes = PLAYER_HEALTH.to_vec();
            bytes.extend_from_slice(&hp.to_le_bytes());
            let bytes = self.travel_bytes(peer, bytes);
            if self.transport.send(peer, INTERACT_CHANNEL, &bytes).is_ok() {
                self.props.sent_health.insert(peer, hp.to_bits());
            }
        }
    }

    fn sync_grenade_stock(&mut self) {
        for client in &self.clients {
            let peer = client.peer;
            let inventory = self.wave22c.authority.items().peer_inventory(peer);
            let stock = ["grenade_rgd5", "grenade_f1"].map(|section| {
                inventory.iter().find(|(name, _)| name == section).map_or(0, |(_, count)| *count)
            });
            if self.props.sent_grenade_stock.get(&peer) == Some(&stock) {
                continue;
            }
            let mut bytes = GRENADE_STOCK.to_vec();
            for count in stock {
                bytes.extend_from_slice(&count.to_le_bytes());
            }
            let bytes = self.travel_bytes(peer, bytes);
            if self.transport.send(peer, INTERACT_CHANNEL, &bytes).is_ok() {
                self.props.sent_grenade_stock.insert(peer, stock);
            }
        }
    }

    pub(super) fn apply_grenade_pickups(&mut self) -> Vec<u32> {
        if self.role != NetRole::Host || !self.props_active() {
            return Vec::new();
        }
        let mut visuals = Vec::new();
        while let Some((peer, spawn)) = self.props.grenade_pickups.pop_front() {
            visuals.extend(self.pickup_prop_grenade(peer, spawn));
        }
        visuals
    }

    pub(super) fn report_grenade_picked(&mut self, peer: PeerId, spawn: u32) {
        if let Err(error) = self.send_picked_grenades(peer, &[spawn]) {
            self.props.grenade_sync.remove(&peer);
            log::warn!("grenade pickup notification to peer {}: {error}", peer.raw());
        }
    }

    fn send_picked_grenades(&mut self, peer: PeerId, spawns: &[u32]) -> Result<(), String> {
        let mut bytes = GRENADE_PICKED.to_vec();
        for spawn in spawns {
            bytes.extend_from_slice(&spawn.to_le_bytes());
        }
        let bytes = self.travel_bytes(peer, bytes);
        self.transport.send(peer, INTERACT_CHANNEL, &bytes).map_err(|error| error.to_string())
    }

    fn sync_picked_grenades(&mut self) {
        // Joining clients only replay the settled world state. This cursor advances
        // after reliable enqueue and never invokes the pickup or inventory path.
        let items = self.wave22c.authority.items().items();
        let peers: Vec<_> = self.clients.iter().filter_map(|client| {
            let index = self.props.grenade_sync.get(&client.peer).copied().unwrap_or(0);
            (index < items.len()).then_some((client.peer, index))
        }).collect();
        for (peer, mut index) in peers {
            let mut spawns = Vec::new();
            for item in &self.wave22c.authority.items().items()[index..] {
                index += 1;
                if item.taken && super::intents::is_grenade(&item.section) {
                    spawns.push(item.spawn_id);
                    if spawns.len() == MAX_PICKED_GRENADE_BATCH {
                        break;
                    }
                }
            }
            if spawns.is_empty() || self.send_picked_grenades(peer, &spawns).is_ok() {
                self.props.grenade_sync.insert(peer, index);
            }
        }
    }

    pub(super) fn reset_grenade_sync(&mut self) {
        self.props.grenade_sync.clear();
    }

    pub(super) fn broadcast_grenade_picked(&mut self, spawn: u32) {
        self.props.picked_grenades.insert(spawn);
        let peers: Vec<_> = self.clients.iter().map(|client| client.peer).collect();
        for peer in peers {
            self.report_grenade_picked(peer, spawn);
        }
    }

    pub fn claim_local_grenade(&mut self, spawn: u32) -> bool {
        if self.role != NetRole::Host || !self.props_active() {
            return false;
        }
        if !self.wave22c.authority.items_mut().claim_local_grenade(spawn) {
            return false;
        }
        self.broadcast_grenade_picked(spawn);
        true
    }

    pub fn send_grenade_throw(&mut self) -> Result<(), String> {
        self.send_prop_request(THROW_GRENADE.to_vec())
    }

    pub fn take_grenade_throw(&mut self) -> Option<PeerId> {
        if self.role != NetRole::Host || !self.props_active() {
            return None;
        }
        while let Some(peer) = self.props.grenade_throws.pop_front() {
            if self.wave22c.authority.peer_can_act(peer) {
                return Some(peer);
            }
        }
        None
    }

    pub fn consume_prop_item(&mut self, peer: PeerId, section: &str) -> bool {
        self.role == NetRole::Host
            && self.props_active()
            && self.clients.iter().any(|client| client.peer == peer)
            && self.wave22c.authority.consume_peer_item(peer, section)
    }

    /// Explicit releases and disconnects must clear any grip before new interactions.
    pub fn take_prop_release(&mut self) -> Option<PeerId> {
        self.props.releases.pop_first()
    }

    pub fn take_prop_grab_reset(&mut self) -> bool {
        std::mem::take(&mut self.props.reset_grabs)
    }

    /// Access the server-side physics scene used by remote player controllers.
    pub fn prop_world_mut(&mut self) -> Option<&mut RapierPhysicsWorld> {
        self.server_players
            .as_mut()
            .map(super::players::ServerPlayers::world_mut)
    }

    /// Authoritative eye and orientation of a joined player with active prop interaction.
    pub fn prop_peer_aim(&self, peer: PeerId) -> Option<([f32; 3], [f32; 3])> {
        if !self.props_active() || !self.clients.iter().any(|client| client.peer == peer) {
            return None;
        }
        if !self.wave22c.authority.peer_can_act(peer) {
            return None;
        }
        self.server_players.as_ref()?.prop_aim(peer)
    }

    pub(super) fn handle_prop_message(
        &mut self,
        peer: PeerId,
        channel: Channel,
        bytes: &[u8],
    ) -> bool {
        let timed = bytes.starts_with(TIMED_SNAPSHOT);
        if let Some(payload) = bytes.strip_prefix(if timed { TIMED_SNAPSHOT } else { SNAPSHOT }) {
            // Unordered snapshots can arrive just before the reliable ordered welcome.
            if self.role == NetRole::Client
                && peer == PeerId::SERVER
                && channel == SNAPSHOT_CHANNEL
                && self.props_enabled()
                && !self.closed
                && self.travel_target().is_none()
                && matches!(
                    self.phase,
                    Some(ClientPhase::Greeting { .. } | ClientPhase::Connected)
                )
            {
                if let Some((serial, body)) = payload.split_first_chunk::<8>() {
                    let serial = u64::from_le_bytes(*serial);
                    let (window, body) = if timed {
                        let Some((start, body)) = body.split_first_chunk::<8>() else { return true };
                        let Some((now, body)) = body.split_first_chunk::<8>() else { return true };
                        let (start, now) = (u64::from_le_bytes(*start), u64::from_le_bytes(*now));
                        if start > now { return true }
                        (Some((start, now)), body)
                    } else {
                        (None, body)
                    };
                    if serial > self.props.serial
                        && (1..=MAX_PROP_SNAPSHOT_BYTES).contains(&body.len())
                    {
                        self.props.serial = serial;
                        self.props.latest = Some(body.to_vec());
                        self.props.audio_window = window;
                    }
                }
            }
            return true;
        }
        if let Some(payload) = bytes.strip_prefix(PICKUP_GRENADE) {
            if self.role == NetRole::Host
                && channel == INTERACT_CHANNEL
                && self.props_active()
                && self.clients.iter().any(|client| client.peer == peer)
                && self.wave22c.authority.peer_can_act(peer)
                && !self.props.grenade_pickups.iter().any(|&(pending, _)| pending == peer)
            {
                if let Ok(spawn) = payload.try_into() {
                    self.props.grenade_pickups.push_back((peer, u32::from_le_bytes(spawn)));
                }
            }
            return true;
        }
        if let Some(payload) = bytes.strip_prefix(GRENADE_PICKED) {
            if self.role == NetRole::Client
                && peer == PeerId::SERVER
                && channel == INTERACT_CHANNEL
                && self.props_active()
            {
                let (spawns, remainder) = payload.as_chunks::<4>();
                if remainder.is_empty() && spawns.len() <= MAX_PICKED_GRENADE_BATCH {
                    self.props.picked_grenades.extend(spawns.iter().copied().map(u32::from_le_bytes));
                }
            }
            return true;
        }
        if let Some(payload) = bytes.strip_prefix(GRENADE_STOCK) {
            if self.role == NetRole::Client
                && peer == PeerId::SERVER
                && channel == INTERACT_CHANNEL
                && self.props_active()
            {
                let (counts, remainder) = payload.as_chunks::<4>();
                if let ([rgd5, f1], true) = (counts, remainder.is_empty()) {
                    self.props.grenade_stock = Some([u32::from_le_bytes(*rgd5), u32::from_le_bytes(*f1)]);
                }
            }
            return true;
        }
        if let Some(payload) = bytes.strip_prefix(PLAYER_HEALTH) {
            if self.role == NetRole::Client
                && peer == PeerId::SERVER
                && channel == INTERACT_CHANNEL
                && self.is_connected()
                && self.travel_target().is_none()
            {
                if let Ok(bytes) = payload.try_into() {
                    let hp = f32::from_le_bytes(bytes);
                    if (0. ..=100.).contains(&hp) {
                        self.props.health_changed |= self.props.health != Some(hp);
                        self.props.health = Some(hp);
                    }
                }
            }
            return true;
        }
        if bytes.starts_with(THROW_GRENADE) {
            if bytes == THROW_GRENADE
                && self.role == NetRole::Host
                && channel == INTERACT_CHANNEL
                && self.props_active()
                && self.clients.iter().any(|client| client.peer == peer)
                && self.wave22c.authority.peer_can_act(peer)
                && !self.props.grenade_throws.contains(&peer)
            {
                self.props.grenade_throws.push_back(peer);
            }
            return true;
        }
        let interact = bytes.strip_prefix(INTERACT);
        if interact.is_some() || bytes.starts_with(RELEASE) {
            if self.role == NetRole::Host
                && channel == INTERACT_CHANNEL
                && self.props_active()
                && self.clients.iter().any(|client| client.peer == peer)
            {
                if bytes == RELEASE {
                    self.props.interactions.retain(|&(pending, _)| pending != peer);
                    self.props.releases.insert(peer);
                } else if let Some(spawn) = interact.and_then(|payload| payload.try_into().ok()) {
                    if !self.props.interactions.iter().any(|&(pending, _)| pending == peer) {
                        self.props.interactions.push_back((peer, u32::from_le_bytes(spawn)));
                    }
                }
            }
            return true;
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::net_app::{
        session_map,
        tests::{flat_session_players, loopback_addr, map_root, pump},
        WorldMap,
    };

    #[test]
    fn host_weapon_contact_damages_remote_capsule_and_confirms_death() {
        use gwe_physics::{BodyDesc, ColliderShape, PhysicsWorld, Vec3};
        use gwe_physics_rapier::RapierPhysicsWorld;
        use gwe_sim::sim::FlightSegment;

        let root = map_root("host-weapon-contact");
        let map = session_map(&root.to_string_lossy(), &WorldMap::ready("map1")).unwrap();
        let mut host = NetSession::host_map(0, 4, "Host", map.clone()).unwrap();
        host.install_server_players(flat_session_players()).unwrap();
        let mut client = NetSession::client_map(&loopback_addr(&host), "Client", map).unwrap();
        assert!(pump(&mut host, &mut client, |h, c| h.joined_count() == 1 && c.is_connected()));
        let peer = client.assigned_peer().unwrap();

        let mut world = RapierPhysicsWorld::with_gravity(Vec3::new(0., -9.81, 0.));
        let origin = Vec3::new(0., 1., 0.);
        let direction = Vec3::new(1., 0., 0.);
        let wall = world.add_body(
            &BodyDesc::static_body(ColliderShape::cuboid(0.1, 1., 1.))
                .at(Vec3::new(2., 1., 0.)),
        ).unwrap();
        world.sync_network_character_proxies(
            &[(u32::from(peer.raw()), Vec3::new(4., 1., 0.))], 0.5, 0.3,
        ).unwrap();
        world.step(1. / 60.);
        let wall_hit = world.cast_ray_excluding(origin, direction, 8., None, None);
        assert_eq!(wall_hit.body, Some(wall));
        host.apply_host_weapon_contacts(&world, &[FlightSegment {
            bullet: 1, tick: 1, from: origin.to_array(), to: wall_hit.point.to_array(),
            source: None, contact: wall_hit.character, continues: false,
        }]);
        assert_eq!(host.authority().peer_hp(peer), Some(100.));
        world.remove_body(wall).unwrap();
        world.step(1. / 60.);

        let hit = world.cast_ray_excluding(origin, direction, 8., None, None);
        assert!(hit.character.is_some());
        for bullet in 2..=6 {
            host.apply_host_weapon_contacts(&world, &[FlightSegment {
                bullet, tick: bullet, from: origin.to_array(), to: hit.point.to_array(),
                source: None, contact: hit.character, continues: false,
            }]);
            if bullet == 2 {
                assert!(pump(&mut host, &mut client, |_, c| c.props.health == Some(80.)));
            }
        }
        assert!(pump(&mut host, &mut client, |_, c| c.props.health == Some(0.)));
        assert_eq!(client.take_player_health(), Some(0.));
        let state = host.server_players().unwrap().state_of(peer).unwrap();
        assert_eq!(state.flags & super::super::players::PLAYER_FLAG_ALIVE, 0);
        assert!(!host.authority().peer_can_act(peer));
        assert_eq!(host.take_prop_release(), Some(peer));
        client.shutdown();
        host.shutdown();
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn grenade_damage_is_confirmed_by_host_and_blocks_dead_player_actions() {
        let root = map_root("grenade-peer-damage");
        let map = session_map(&root.to_string_lossy(), &WorldMap::ready("map1"))
            .unwrap()
            .with_props();
        let mut host = NetSession::host_map(0, 4, "Host", map.clone()).unwrap();
        host.install_server_players(flat_session_players()).unwrap();
        let mut client = NetSession::client_map(&loopback_addr(&host), "Client", map).unwrap();
        assert!(pump(&mut host, &mut client, |h, c| h.joined_count() == 1 && c.is_connected()));
        let peer = client.assigned_peer().unwrap();

        let eye = host.prop_peer_aim(peer).unwrap().0;
        host.damage_prop_players(|position| {
            assert_eq!(position, eye);
            25.
        });
        host.send_props(b"same props").unwrap();
        assert!(pump(&mut host, &mut client, |_, c| c.props.health == Some(75.)));
        assert_eq!(client.take_player_health(), Some(75.));

        host.damage_prop_players(|_| 100.);
        host.send_props(b"same props").unwrap();
        assert!(pump(&mut host, &mut client, |_, c| c.props.health == Some(0.)));
        assert_eq!(client.take_player_health(), Some(0.));
        assert!(host.prop_peer_aim(peer).is_none());
        let state = host.server_players().unwrap().state_of(peer).unwrap();
        assert_eq!(state.flags & super::super::players::PLAYER_FLAG_ALIVE, 0);
        assert!(!host.authority().peer_can_act(peer));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn first_timed_prop_snapshot_reports_join_floor_and_current_world_clock() {
        let root = map_root("timed-props");
        let map = session_map(&root.to_string_lossy(), &WorldMap::ready("map1"))
            .unwrap()
            .with_props();
        let mut host = NetSession::host_map(0, 4, "Host", map.clone()).unwrap();
        host.sync_world_clock(60, 60);
        let mut client = NetSession::client_map(&loopback_addr(&host), "Client", map).unwrap();
        assert!(pump(&mut host, &mut client, |h, c| h.joined_count() == 1 && c.is_connected()));
        host.sync_world_clock(66, 60);
        host.send_timed_props(b"timed").unwrap();
        assert!(pump(&mut host, &mut client, |_, c| c.prop_audio_window().is_some()));
        assert_eq!(client.prop_audio_window(), Some((1000, 1100)));
        assert_eq!(client.take_props().as_deref(), Some(&b"timed"[..]));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn grenade_pickup_requests_are_validated_and_confirmed_to_the_client() {
        let root = map_root("grenade-pickup");
        let map = session_map(&root.to_string_lossy(), &WorldMap::ready("map1"))
            .unwrap()
            .with_props();
        let mut host = NetSession::host_map(0, 4, "Host", map.clone()).unwrap();
        host.install_server_players(flat_session_players()).unwrap();
        let mut client = NetSession::client_map(&loopback_addr(&host), "Client", map).unwrap();
        assert!(pump(&mut host, &mut client, |h, c| h.joined_count() == 1 && c.is_connected()));
        let peer = client.assigned_peer().unwrap();
        host.send_props(b"props test").unwrap();
        assert!(pump(&mut host, &mut client, |_, c| c.grenade_stock() == Some([0, 0])));
        let [x, y, z] = host.server_players().unwrap().state_of(peer).unwrap().position;
        let eye = y + crate::player::EYE_HEIGHT;
        let items = host.authority_mut().items_mut();
        items.add_item(14, "grenade_f1", 1, [x + 25., eye, z]);
        items.add_item(15, "medkit", 1, [x, eye, z]);
        items.add_item(16, "grenade_f1", 1, [x, eye, z]);

        client.send_grenade_pickup(16).unwrap();
        assert!(pump(&mut host, &mut client, |h, _| !h.props.grenade_pickups.is_empty()));
        host.authority_mut().set_peer_alive(peer, false);
        host.apply_grenade_pickups();
        assert!(host.authority().items().peer_inventory(peer).is_empty());
        host.authority_mut().set_peer_alive(peer, true);

        for spawn in [14, 15, 16, 16] {
            client.send_grenade_pickup(spawn).unwrap();
            assert!(pump(&mut host, &mut client, |h, _| !h.props.grenade_pickups.is_empty()));
            host.apply_grenade_pickups();
            if spawn != 16 {
                assert!(host.authority().items().peer_inventory(peer).is_empty());
            }
        }
        assert_eq!(host.authority().items().peer_inventory(peer), &[("grenade_f1".to_owned(), 1)]);
        assert!(!host.claim_local_grenade(16));
        assert!(pump(&mut host, &mut client, |_, c| c.props.picked_grenades.contains(&16)));
        assert_eq!(client.take_picked_grenade(), Some(16));
        assert_eq!(client.take_picked_grenade(), None);
        host.send_props(b"props test").unwrap();
        assert!(pump(&mut host, &mut client, |_, c| c.grenade_stock() == Some([0, 1])));

        let map = host.map.clone().unwrap();
        let mut late = NetSession::client_map(&loopback_addr(&host), "Late", map).unwrap();
        assert!(pump(&mut host, &mut late, |h, c| h.joined_count() == 2 && c.is_connected()));
        let late_peer = late.assigned_peer().unwrap();
        host.send_props(b"props test").unwrap();
        assert!(pump(&mut host, &mut late, |_, c| c.props.picked_grenades.contains(&16)));
        assert_eq!(late.take_picked_grenade(), Some(16));
        assert!(pump(&mut host, &mut late, |_, c| c.grenade_stock() == Some([0, 0])));
        assert!(host.authority().items().peer_inventory(late_peer).is_empty());
        late.send_grenade_pickup(16).unwrap();
        assert!(pump(&mut host, &mut late, |h, _| !h.props.grenade_pickups.is_empty()));
        host.apply_grenade_pickups();
        assert!(host.authority().items().peer_inventory(late_peer).is_empty());
        assert!(host.consume_prop_item(peer, "grenade_f1"));
        assert!(!host.consume_prop_item(peer, "grenade_f1"));
        host.send_props(b"props test").unwrap();
        assert!(pump(&mut host, &mut client, |_, c| c.grenade_stock() == Some([0, 0])));
        late.shutdown();
        client.shutdown();
        host.shutdown();
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn grenade_request_is_world_bound_and_uses_owned_inventory() {
        let root = map_root("grenade-stream");
        let map = session_map(&root.to_string_lossy(), &WorldMap::ready("map1"))
            .unwrap()
            .with_props();
        let mut host = NetSession::host_map(0, 4, "Host", map.clone()).unwrap();
        let mut client = NetSession::client_map(&loopback_addr(&host), "Client", map).unwrap();
        assert!(pump(&mut host, &mut client, |h, c| h.joined_count() == 1 && c.is_connected()));
        let peer = client.assigned_peer().unwrap();
        assert!(host.send_grenade_throw().is_err());
        assert!(!host.consume_prop_item(peer, "grenade_f1"));
        assert!(host.handle_prop_message(peer, Channel::ReliableUnordered, THROW_GRENADE));
        assert_eq!(host.take_grenade_throw(), None);

        let key = host.add_demo_item("grenade_f1", [0.; 3]).unwrap();
        host.authority_mut().items_mut().pickup(key, peer).unwrap();
        client.send_grenade_throw().unwrap();
        client.send_grenade_throw().unwrap();
        assert!(pump(&mut host, &mut client, |h, _| !h.props.grenade_throws.is_empty()));
        assert_eq!(host.take_grenade_throw(), Some(peer));
        assert_eq!(host.take_grenade_throw(), None);
        assert!(!host.consume_prop_item(PeerId::new(peer.raw() + 1), "grenade_f1"));
        assert!(host.handle_prop_message(peer, INTERACT_CHANNEL, THROW_GRENADE));
        assert_eq!(host.props.grenade_throws.len(), 1);
        host.authority_mut().set_peer_alive(peer, false);
        assert_eq!(host.take_grenade_throw(), None);
        assert!(!host.consume_prop_item(peer, "grenade_f1"));
        assert!(host.handle_prop_message(peer, INTERACT_CHANNEL, THROW_GRENADE));
        assert_eq!(host.take_grenade_throw(), None);
        host.authority_mut().set_peer_alive(peer, true);
        assert!(host.consume_prop_item(peer, "grenade_f1"));
        assert!(!host.consume_prop_item(peer, "grenade_f1"));

        assert!(host.handle_prop_message(peer, INTERACT_CHANNEL, THROW_GRENADE));
        assert_eq!(host.props.grenade_throws.len(), 1);
        host.travel_begin("map2", 1).unwrap();
        assert!(host.props.grenade_throws.is_empty());
        assert_eq!(host.take_grenade_throw(), None);
        client.shutdown();
        host.shutdown();
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn prop_loopback_tracks_latest_snapshot_and_world() {
        let root = map_root("prop-stream");
        let source = session_map(&root.to_string_lossy(), &WorldMap::ready("map1")).unwrap();
        let destination = session_map(&root.to_string_lossy(), &WorldMap::ready("map2"))
            .unwrap()
            .with_props();
        let mut host = NetSession::host_map(0, 4, "Host", source.clone().with_props()).unwrap();
        let addr = loopback_addr(&host);
        let mut mismatch = NetSession::client_map(&addr, "Mismatch", source.clone()).unwrap();
        assert!(pump(&mut host, &mut mismatch, |h, c| h.joined_count() == 0
            && c.fatal().is_some()));
        mismatch.shutdown();

        let mut client = NetSession::client_map(&addr, "Client", source.with_props()).unwrap();
        assert!(pump(&mut host, &mut client, |h, c| h.joined_count() == 1
            && c.is_connected()));
        let peer = client.assigned_peer().unwrap();
        assert!(host
            .send_props(&vec![0; MAX_PROP_SNAPSHOT_BYTES + 1])
            .is_err());
        assert!(client.send_props(b"forged").is_err());
        assert!(host.send_prop_interact(42).is_err());

        let full = vec![3; MAX_PROP_SNAPSHOT_BYTES];
        host.send_props(&full).unwrap();
        assert!(pump(&mut host, &mut client, |_, c| c
            .props
            .latest
            .is_some()));
        assert_eq!(client.take_props().as_ref(), Some(&full));
        let serial = host.props.serial;
        host.send_props(&full).unwrap();
        assert_eq!(host.props.serial, serial);

        host.send_props(b"new").unwrap();
        assert!(pump(&mut host, &mut client, |_, c| c
            .props
            .latest
            .is_some()));
        assert_eq!(client.take_props().as_deref(), Some(&b"new"[..]));
        let mut old = SNAPSHOT.to_vec();
        old.extend_from_slice(&1u64.to_le_bytes());
        old.extend_from_slice(b"old");
        host.transport.send(peer, SNAPSHOT_CHANNEL, &old).unwrap();

        client.send_prop_interact(42).unwrap();
        client.send_prop_interact(42).unwrap();
        assert!(pump(&mut host, &mut client, |h, _| !h
            .props
            .interactions
            .is_empty()));
        assert_eq!(host.take_prop_interact(), Some((peer, 42)));
        assert_eq!(host.take_prop_interact(), None);
        assert_eq!(client.take_props(), None);

        client.send_prop_interact(42).unwrap();
        client.send_prop_release().unwrap();
        assert!(pump(&mut host, &mut client, |h, _| h.props.releases.contains(&peer)));
        assert_eq!(host.take_prop_release(), Some(peer));
        assert_eq!(host.take_prop_interact(), None);

        host.send_props(b"pending").unwrap();
        assert!(pump(&mut host, &mut client, |_, c| c
            .props
            .latest
            .is_some()));
        client.send_prop_interact(42).unwrap();
        assert!(pump(&mut host, &mut client, |h, _| !h
            .props
            .interactions
            .is_empty()));
        host.travel_begin("map2", 1).unwrap();
        host.travel_ready(destination.clone()).unwrap();
        assert!(pump(&mut host, &mut client, |_, c| c
            .travel_target()
            .is_some()));
        assert!(client.take_props().is_none());
        assert!(host.take_prop_interact().is_none());
        client.travel_ready(destination).unwrap();
        assert!(pump(&mut host, &mut client, |h, _| h.travel_committed()));
        host.travel_finish(None).unwrap();
        assert!(pump(&mut host, &mut client, |_, c| c.travel_committed()));
        client.travel_finish(None).unwrap();
        assert!(client.take_props().is_none());
        assert!(host.take_prop_interact().is_none());

        let mut wrong_world = SNAPSHOT.to_vec();
        wrong_world.extend_from_slice(&100u64.to_le_bytes());
        wrong_world.extend_from_slice(b"wrong world");
        host.transport
            .send(peer, SNAPSHOT_CHANNEL, &wrong_world)
            .unwrap();
        host.send_props(b"destination").unwrap();
        assert!(pump(&mut host, &mut client, |_, c| c
            .props
            .latest
            .is_some()));
        assert_eq!(client.take_props().as_deref(), Some(&b"destination"[..]));
        client.send_prop_interact(43).unwrap();
        assert!(pump(&mut host, &mut client, |h, _| !h.props.interactions.is_empty()));
        client.shutdown();
        assert!(pump(&mut host, &mut client, |h, _| h.joined_count() == 0));
        assert_eq!(host.take_prop_release(), Some(peer));
        assert_eq!(host.take_prop_interact(), None);
        host.shutdown();
        std::fs::remove_dir_all(&root).unwrap();
    }
}
