//! Full authoritative prop snapshots and client interaction requests.
use super::{Channel, ClientPhase, NetRole, NetSession, PeerId, Transport};
use gwe_net::PlayerState;
use gwe_physics_rapier::RapierPhysicsWorld;
use std::collections::VecDeque;

const SNAPSHOT: &[u8; 4] = b"GWP1";
const INTERACT: &[u8; 4] = b"GWI1";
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
    interactions: VecDeque<PeerId>,
}

impl PropStream {
    pub(super) fn forget_peer(&mut self, peer: PeerId) {
        self.last_sent.clear();
        self.interactions.retain(|&pending| pending != peer);
    }

    pub(super) fn clear_pending(&mut self) {
        self.last_sent.clear();
        self.latest = None;
        self.interactions.clear();
    }
}

impl NetSession {
    pub(super) fn report_props(&self) {
        if self.props_enabled() {
            log::info!("net props {:?}: serial={} consumed={} payload_bytes={}",
                self.role, self.props.serial, self.props.applied, self.props.bytes);
        }
    }

    fn props_enabled(&self) -> bool {
        self.map.as_ref().is_some_and(|map| map.props)
    }

    fn props_active(&self) -> bool {
        self.props_enabled() && self.is_connected() && self.travel_target().is_none()
    }

    /// Broadcast a complete prop snapshot to each joined client. Reliable delivery handles
    /// datagram loss and the per-world serial allows the receiver to skip older snapshots.
    pub fn send_props(&mut self, data: &[u8]) -> Result<(), String> {
        if self.role != NetRole::Host || !self.props_active() {
            return Err("prop replication requires an active opted-in host".into());
        }
        if data.is_empty() || data.len() > MAX_PROP_SNAPSHOT_BYTES {
            return Err("prop snapshot size is outside the supported range".into());
        }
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
        let mut bytes = Vec::with_capacity(SNAPSHOT_HEADER + data.len());
        bytes.extend_from_slice(SNAPSHOT);
        bytes.extend_from_slice(&serial.to_le_bytes());
        bytes.extend_from_slice(data);

        let mut first_error = None;
        for client in &self.clients {
            let peer = client.peer;
            let framed = self.travel_bytes(peer, bytes.clone());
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

    /// Request a prop interaction from the host using its authoritative player state.
    pub fn send_prop_interact(&mut self) -> Result<(), String> {
        if self.role != NetRole::Client || !self.props_active() {
            return Err("prop interaction requires an active opted-in client".into());
        }
        let bytes = self.travel_bytes(PeerId::SERVER, INTERACT.to_vec());
        self.transport
            .send(PeerId::SERVER, INTERACT_CHANNEL, &bytes)
            .map_err(|error| error.to_string())
    }

    /// Take one pending request from a joined client. Only one request per peer can be queued.
    pub fn take_prop_interact(&mut self) -> Option<PeerId> {
        if !self.props_active() || self.role != NetRole::Host {
            return None;
        }
        self.props.interactions.pop_front()
    }

    /// Access the server-side physics scene used by remote player controllers.
    pub fn prop_world_mut(&mut self) -> Option<&mut RapierPhysicsWorld> {
        self.server_players
            .as_mut()
            .map(super::players::ServerPlayers::world_mut)
    }

    /// Authoritative state of a joined player that requested a prop interaction.
    pub fn prop_peer_state(&self, peer: PeerId) -> Option<PlayerState> {
        self.server_players.as_ref()?.state_of(peer)
    }

    pub(super) fn handle_prop_message(
        &mut self,
        peer: PeerId,
        channel: Channel,
        bytes: &[u8],
    ) -> bool {
        if let Some(payload) = bytes.strip_prefix(SNAPSHOT) {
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
                    if serial > self.props.serial
                        && (1..=MAX_PROP_SNAPSHOT_BYTES).contains(&body.len())
                    {
                        self.props.serial = serial;
                        self.props.latest = Some(body.to_vec());
                    }
                }
            }
            return true;
        }
        if bytes.starts_with(INTERACT) {
            if bytes == INTERACT
                && self.role == NetRole::Host
                && channel == INTERACT_CHANNEL
                && self.props_active()
                && self.clients.iter().any(|client| client.peer == peer)
                && !self.props.interactions.contains(&peer)
            {
                self.props.interactions.push_back(peer);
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
        tests::{loopback_addr, map_root, pump},
        WorldMap,
    };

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
        assert!(host.send_prop_interact().is_err());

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

        client.send_prop_interact().unwrap();
        client.send_prop_interact().unwrap();
        assert!(pump(&mut host, &mut client, |h, _| !h
            .props
            .interactions
            .is_empty()));
        assert_eq!(host.take_prop_interact(), Some(peer));
        assert_eq!(host.take_prop_interact(), None);
        assert_eq!(client.take_props(), None);

        host.send_props(b"pending").unwrap();
        assert!(pump(&mut host, &mut client, |_, c| c
            .props
            .latest
            .is_some()));
        client.send_prop_interact().unwrap();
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
        client.shutdown();
        host.shutdown();
        std::fs::remove_dir_all(&root).unwrap();
    }
}
