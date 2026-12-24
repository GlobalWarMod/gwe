//! In-memory multi-node transport with deterministic fault injection (no sockets, no threads).
//!
//! [`MemoryNetwork`] owns a virtual clock and any number of [`MemoryNode`]s (each implements
//! [`Transport`]). Nodes are assigned peer ids in creation order: the first node is
//! [`PeerId::SERVER`] (`0`), the rest are clients (`1`, `2`, ...). Links between nodes are
//! established with [`MemoryNetwork::connect`]; every datagram sent over a link goes through the
//! link's [`FaultConfig`] (latency, loss, duplication, reordering) driven by a deterministic
//! [`SplitMix64`] seeded at network creation.
//!
//! # Semantics
//!
//! * Delivery is datagram-like: the transport preserves `channel` as a tag but applies no
//!   ordering, dedup or retransmission on its own (those belong to `gwe-net-udp`, wave 21B).
//!   Loss, duplication and reordering are pure fault injection.
//! * Time is virtual: a packet becomes deliverable when [`MemoryNetwork::advance_ms`] moves the
//!   clock past its `deliver_at_ms`; [`Transport::poll`] drains the node's inbox into the caller's
//!   vector.
//! * Fault rolls happen in a fixed order (loss -> latency -> reorder -> duplicate), so the same
//!   seed and the same call sequence always produce the same delivery schedule.
//! * `Connected` events are queued by [`MemoryNetwork::connect`]; `Disconnected` events are queued
//!   by [`MemoryNetwork::disconnect`] (external link loss), [`MemoryNetwork::remove_peer`] (peer
//!   shutdown) and [`Transport::disconnect`] (local close).
//!
//! [`NetPair`] is a small convenience wrapper: a fresh network with two connected nodes
//! (`a` = server, `b` = client).

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;

use crate::error::TransportError;
use crate::rng::SplitMix64;
use crate::transport::{NetEvent, Transport};
use crate::types::{Channel, PeerId};

/// Maximum payload accepted by a [`MemoryNode`]; the memory transport never fragments.
pub const MEMORY_MAX_PAYLOAD: usize = 64 * 1024;

/// Disconnect reason: the local side closed the connection ([`Transport::disconnect`]).
pub const REASON_LOCAL_DISCONNECT: &str = "local disconnect";
/// Disconnect reason: the remote side closed the connection.
pub const REASON_PEER_DISCONNECT: &str = "peer disconnected";
/// Disconnect reason: the link was torn down externally ([`MemoryNetwork::disconnect`]).
pub const REASON_DISCONNECTED: &str = "disconnected";
/// Disconnect reason: the peer node was removed ([`MemoryNetwork::remove_peer`]).
pub const REASON_PEER_SHUTDOWN: &str = "peer shutdown";

/// Fault injection settings of one link (uniform for every packet sent over it).
#[derive(Clone, Debug, PartialEq)]
pub struct FaultConfig {
    /// Minimum extra delivery latency in milliseconds.
    pub min_latency_ms: u32,
    /// Maximum extra delivery latency in milliseconds (`>= min_latency_ms`).
    pub max_latency_ms: u32,
    /// Packet loss probability (`0..=1`).
    pub loss: f32,
    /// Probability that a packet is duplicated (a second copy is delivered later).
    pub duplicate: f32,
    /// Probability that a packet is delayed by an extra amount (reordering).
    pub reorder: f32,
    /// Minimum extra delay (ms) of reordered packets and of duplicate copies.
    pub reorder_min_ms: u32,
    /// Maximum extra delay (ms) of reordered packets and of duplicate copies.
    pub reorder_max_ms: u32,
}

impl Default for FaultConfig {
    /// Lossless, zero-latency link.
    fn default() -> Self {
        Self {
            min_latency_ms: 0,
            max_latency_ms: 0,
            loss: 0.0,
            duplicate: 0.0,
            reorder: 0.0,
            reorder_min_ms: 10,
            reorder_max_ms: 40,
        }
    }
}

impl FaultConfig {
    /// Lossless, zero-latency link (same as [`FaultConfig::default`]).
    pub fn new() -> Self {
        Self::default()
    }

    /// Sets the uniform delivery latency range `min_ms..=max_ms`.
    pub fn with_latency(mut self, min_ms: u32, max_ms: u32) -> Self {
        self.min_latency_ms = min_ms;
        self.max_latency_ms = max_ms.max(min_ms);
        self
    }

    /// Sets the packet loss probability (clamped to `0..=1`).
    pub fn with_loss(mut self, loss: f32) -> Self {
        self.loss = if loss.is_nan() { 0.0 } else { loss.clamp(0.0, 1.0) };
        self
    }

    /// Sets the duplication probability (clamped to `0..=1`).
    pub fn with_duplicate(mut self, duplicate: f32) -> Self {
        self.duplicate = if duplicate.is_nan() {
            0.0
        } else {
            duplicate.clamp(0.0, 1.0)
        };
        self
    }

    /// Sets the reordering probability (clamped to `0..=1`) and the extra delay range in ms.
    pub fn with_reorder(mut self, reorder: f32, min_extra_ms: u32, max_extra_ms: u32) -> Self {
        self.reorder = if reorder.is_nan() { 0.0 } else { reorder.clamp(0.0, 1.0) };
        self.reorder_min_ms = min_extra_ms;
        self.reorder_max_ms = max_extra_ms.max(min_extra_ms);
        self
    }

    /// `true` when neither loss nor duplication is configured.
    pub fn is_lossless(&self) -> bool {
        self.loss <= 0.0 && self.duplicate <= 0.0
    }
}

#[derive(Debug)]
struct InFlight {
    deliver_at_ms: u64,
    order: u64,
    to: PeerId,
    from: PeerId,
    channel: Channel,
    payload: Vec<u8>,
}

#[derive(Debug)]
struct NodeState {
    inbox: Vec<NetEvent>,
    peers: BTreeSet<PeerId>,
}

#[derive(Debug)]
struct NetworkState {
    rng: SplitMix64,
    now_ms: u64,
    next_peer: u16,
    next_order: u64,
    nodes: BTreeMap<PeerId, NodeState>,
    in_flight: Vec<InFlight>,
    default_faults: FaultConfig,
    link_faults: BTreeMap<(u16, u16), FaultConfig>,
}

impl NetworkState {
    fn push_packet(
        &mut self,
        from: PeerId,
        to: PeerId,
        channel: Channel,
        payload: Vec<u8>,
        deliver_at_ms: u64,
    ) {
        let order = self.next_order;
        self.next_order += 1;
        self.in_flight.push(InFlight {
            deliver_at_ms,
            order,
            to,
            from,
            channel,
            payload,
        });
    }

    fn deliver_due(&mut self) {
        if self.in_flight.is_empty()
            || self.in_flight.iter().all(|p| p.deliver_at_ms > self.now_ms)
        {
            return;
        }
        let now = self.now_ms;
        let mut due = Vec::new();
        let mut rest = Vec::new();
        for packet in self.in_flight.drain(..) {
            if packet.deliver_at_ms <= now {
                due.push(packet);
            } else {
                rest.push(packet);
            }
        }
        self.in_flight = rest;
        due.sort_by_key(|p| (p.deliver_at_ms, p.order));
        for packet in due {
            if let Some(node) = self.nodes.get_mut(&packet.to) {
                node.inbox.push(NetEvent::Data {
                    peer: packet.from,
                    channel: packet.channel,
                    payload: packet.payload,
                });
            }
        }
    }

    fn drop_link_packets(&mut self, a: PeerId, b: PeerId) {
        self.in_flight
            .retain(|p| !((p.from == a && p.to == b) || (p.from == b && p.to == a)));
    }

    fn connect(&mut self, a: PeerId, b: PeerId) {
        if a == b || !self.nodes.contains_key(&a) || !self.nodes.contains_key(&b) {
            return;
        }
        if let Some(node) = self.nodes.get_mut(&a) {
            if node.peers.insert(b) {
                node.inbox.push(NetEvent::Connected { peer: b });
            }
        }
        if let Some(node) = self.nodes.get_mut(&b) {
            if node.peers.insert(a) {
                node.inbox.push(NetEvent::Connected { peer: a });
            }
        }
    }

    fn disconnect_pair(&mut self, a: PeerId, b: PeerId, a_reason: &str, b_reason: &str) {
        if let Some(node) = self.nodes.get_mut(&a) {
            if node.peers.remove(&b) {
                node.inbox.push(NetEvent::Disconnected {
                    peer: b,
                    reason: a_reason.to_owned(),
                });
            }
        }
        if let Some(node) = self.nodes.get_mut(&b) {
            if node.peers.remove(&a) {
                node.inbox.push(NetEvent::Disconnected {
                    peer: a,
                    reason: b_reason.to_owned(),
                });
            }
        }
        self.drop_link_packets(a, b);
    }

    fn remove_peer(&mut self, peer: PeerId) {
        let Some(node) = self.nodes.remove(&peer) else {
            return;
        };
        for other in node.peers {
            if let Some(other_node) = self.nodes.get_mut(&other) {
                other_node.peers.remove(&peer);
                other_node.inbox.push(NetEvent::Disconnected {
                    peer,
                    reason: REASON_PEER_SHUTDOWN.to_owned(),
                });
            }
        }
        self.in_flight.retain(|p| p.from != peer && p.to != peer);
    }

    fn enqueue_send(
        &mut self,
        from: PeerId,
        to: PeerId,
        channel: Channel,
        payload: &[u8],
    ) -> Result<(), TransportError> {
        let Some(sender) = self.nodes.get(&from) else {
            return Err(TransportError::Closed);
        };
        if !sender.peers.contains(&to) || !self.nodes.contains_key(&to) {
            return Err(TransportError::NotConnected(to));
        }
        let faults = self
            .link_faults
            .get(&(from.raw(), to.raw()))
            .cloned()
            .unwrap_or_else(|| self.default_faults.clone());
        // Fixed roll order (loss -> latency -> reorder -> duplicate) keeps the stream deterministic.
        if self.rng.chance(faults.loss) {
            return Ok(());
        }
        let mut delay_ms = self
            .rng
            .range_u32(faults.min_latency_ms, faults.max_latency_ms) as u64;
        if self.rng.chance(faults.reorder) {
            delay_ms += self
                .rng
                .range_u32(faults.reorder_min_ms, faults.reorder_max_ms) as u64;
        }
        let deliver_at_ms = self.now_ms.saturating_add(delay_ms);
        let duplicate = self.rng.chance(faults.duplicate);
        self.push_packet(from, to, channel, payload.to_vec(), deliver_at_ms);
        if duplicate {
            let extra = self
                .rng
                .range_u32(faults.reorder_min_ms, faults.reorder_max_ms)
                .max(1) as u64;
            self.push_packet(
                from,
                to,
                channel,
                payload.to_vec(),
                deliver_at_ms.saturating_add(extra),
            );
        }
        Ok(())
    }
}

/// Shared in-memory network: a deterministic virtual clock, fault configuration and nodes.
///
/// Cloning the handle is cheap (reference-counted); nodes are created with
/// [`MemoryNetwork::node`]. Single-threaded by design (test harness / session loop).
#[derive(Clone, Debug)]
pub struct MemoryNetwork {
    state: Rc<RefCell<NetworkState>>,
}

impl MemoryNetwork {
    /// Creates a lossless, zero-latency network with a deterministic seed.
    pub fn new(seed: u64) -> Self {
        Self::with_config(seed, FaultConfig::default())
    }

    /// Creates a network whose default link configuration is `faults`.
    pub fn with_config(seed: u64, faults: FaultConfig) -> Self {
        Self {
            state: Rc::new(RefCell::new(NetworkState {
                rng: SplitMix64::new(seed),
                now_ms: 0,
                next_peer: 0,
                next_order: 0,
                nodes: BTreeMap::new(),
                in_flight: Vec::new(),
                default_faults: faults,
                link_faults: BTreeMap::new(),
            })),
        }
    }

    /// Adds a node to the network and returns its handle.
    ///
    /// Peers are assigned in creation order: the first node is [`PeerId::SERVER`], the following
    /// ones are clients (`PeerId(1)`, `PeerId(2)`, ...).
    pub fn node(&self) -> MemoryNode {
        let mut state = self.state.borrow_mut();
        let raw = state.next_peer;
        state.next_peer = raw.saturating_add(1);
        let peer = PeerId::new(raw);
        state.nodes.insert(
            peer,
            NodeState {
                inbox: Vec::new(),
                peers: BTreeSet::new(),
            },
        );
        MemoryNode {
            peer,
            net: self.clone(),
        }
    }

    /// Creates two nodes on this network and connects them (`a` = first node, `b` = second).
    pub fn pair(&self) -> NetPair {
        let a = self.node();
        let b = self.node();
        self.connect(a.peer(), b.peer());
        NetPair {
            network: self.clone(),
            a,
            b,
        }
    }

    /// Connects `a` and `b`; both nodes get a [`NetEvent::Connected`] event on their next poll.
    pub fn connect(&self, a: PeerId, b: PeerId) {
        self.state.borrow_mut().connect(a, b);
    }

    /// Tears the link between `a` and `b` down from outside: both nodes get a
    /// [`NetEvent::Disconnected`] event with [`REASON_DISCONNECTED`] and in-flight packets between
    /// them are dropped.
    pub fn disconnect(&self, a: PeerId, b: PeerId) {
        self.state
            .borrow_mut()
            .disconnect_pair(a, b, REASON_DISCONNECTED, REASON_DISCONNECTED);
    }

    /// Simulates a peer crash: the node is removed, every connected peer gets a
    /// [`NetEvent::Disconnected`] event with [`REASON_PEER_SHUTDOWN`], the removed node's pending
    /// events and every in-flight packet to/from it are dropped.
    pub fn remove_peer(&self, peer: PeerId) {
        self.state.borrow_mut().remove_peer(peer);
    }

    /// Replaces the default fault configuration used by links without an override.
    pub fn set_default_faults(&self, faults: FaultConfig) {
        self.state.borrow_mut().default_faults = faults;
    }

    /// Sets (or clears, with `None`) a per-link fault override for packets `from -> to`.
    pub fn set_link_faults(&self, from: PeerId, to: PeerId, faults: Option<FaultConfig>) {
        let mut state = self.state.borrow_mut();
        match faults {
            Some(faults) => {
                state.link_faults.insert((from.raw(), to.raw()), faults);
            }
            None => {
                state.link_faults.remove(&(from.raw(), to.raw()));
            }
        }
    }

    /// Advances the virtual clock by `ms` milliseconds and delivers every packet that is due.
    pub fn advance_ms(&self, ms: u64) {
        let mut state = self.state.borrow_mut();
        state.now_ms = state.now_ms.saturating_add(ms);
        state.deliver_due();
    }

    /// Virtual time in milliseconds since the network was created.
    pub fn now_ms(&self) -> u64 {
        self.state.borrow().now_ms
    }

    /// Number of packets currently in flight (not yet delivered).
    pub fn in_flight(&self) -> usize {
        self.state.borrow().in_flight.len()
    }

    /// `true` when `a` and `b` are connected.
    pub fn is_connected(&self, a: PeerId, b: PeerId) -> bool {
        let state = self.state.borrow();
        state
            .nodes
            .get(&a)
            .map(|node| node.peers.contains(&b))
            .unwrap_or(false)
    }

    /// Peers connected to `peer`, in ascending id order.
    pub fn peers_of(&self, peer: PeerId) -> Vec<PeerId> {
        self.state
            .borrow()
            .nodes
            .get(&peer)
            .map(|node| node.peers.iter().copied().collect())
            .unwrap_or_default()
    }
}

/// Handle of one node in a [`MemoryNetwork`]; implements [`Transport`].
pub struct MemoryNode {
    peer: PeerId,
    net: MemoryNetwork,
}

impl MemoryNode {
    /// The peer id of this node.
    pub fn peer(&self) -> PeerId {
        self.peer
    }
}

impl Transport for MemoryNode {
    fn local_addr(&self) -> Option<String> {
        Some(format!("memory://peer-{}", self.peer.raw()))
    }

    fn max_payload(&self) -> usize {
        MEMORY_MAX_PAYLOAD
    }

    fn send(&mut self, peer: PeerId, channel: Channel, payload: &[u8]) -> Result<(), TransportError> {
        if payload.len() > MEMORY_MAX_PAYLOAD {
            return Err(TransportError::PayloadTooLarge {
                len: payload.len(),
                max: MEMORY_MAX_PAYLOAD,
            });
        }
        self.net
            .state
            .borrow_mut()
            .enqueue_send(self.peer, peer, channel, payload)
    }

    fn poll(&mut self, events: &mut Vec<NetEvent>) {
        let mut state = self.net.state.borrow_mut();
        if let Some(node) = state.nodes.get_mut(&self.peer) {
            events.append(&mut node.inbox);
        }
    }

    fn disconnect(&mut self, peer: PeerId) {
        self.net.state.borrow_mut().disconnect_pair(
            self.peer,
            peer,
            REASON_LOCAL_DISCONNECT,
            REASON_PEER_DISCONNECT,
        );
    }
}

/// A connected pair of in-memory nodes: `a` is the first node created (the server peer),
/// `b` the second (a client peer).
pub struct NetPair {
    /// The network both nodes live in.
    pub network: MemoryNetwork,
    /// Server-side node (`PeerId::SERVER` for a fresh network).
    pub a: MemoryNode,
    /// Client-side node.
    pub b: MemoryNode,
}

impl NetPair {
    /// Creates a connected pair on a fresh lossless, zero-latency network.
    pub fn new(seed: u64) -> Self {
        Self::with_config(seed, FaultConfig::default())
    }

    /// Creates a connected pair on a fresh network with `faults` as the default link config.
    pub fn with_config(seed: u64, faults: FaultConfig) -> Self {
        MemoryNetwork::with_config(seed, faults).pair()
    }

    /// Advances the network clock by `ms` milliseconds.
    pub fn advance_ms(&self, ms: u64) {
        self.network.advance_ms(ms);
    }

    /// Drains the pending events of `a`.
    pub fn poll_a(&mut self) -> Vec<NetEvent> {
        let mut events = Vec::new();
        self.a.poll(&mut events);
        events
    }

    /// Drains the pending events of `b`.
    pub fn poll_b(&mut self) -> Vec<NetEvent> {
        let mut events = Vec::new();
        self.b.poll(&mut events);
        events
    }

    /// Advances the clock by `ms` and returns `(a_events, b_events)`.
    pub fn step(&mut self, ms: u64) -> (Vec<NetEvent>, Vec<NetEvent>) {
        self.network.advance_ms(ms);
        (self.poll_a(), self.poll_b())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn data_events(events: &[NetEvent]) -> Vec<(PeerId, Channel, Vec<u8>)> {
        events
            .iter()
            .filter_map(|event| match event {
                NetEvent::Data {
                    peer,
                    channel,
                    payload,
                } => Some((*peer, *channel, payload.clone())),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn nodes_get_sequential_peer_ids_and_fake_addresses() {
        let net = MemoryNetwork::new(1);
        let server = net.node();
        let c1 = net.node();
        let c2 = net.node();
        assert_eq!(server.peer(), PeerId::SERVER);
        assert_eq!(c1.peer(), PeerId::FIRST_CLIENT);
        assert_eq!(c2.peer(), PeerId::new(2));
        assert_eq!(server.local_addr().as_deref(), Some("memory://peer-0"));
        assert_eq!(c1.local_addr().as_deref(), Some("memory://peer-1"));
        assert_eq!(server.max_payload(), MEMORY_MAX_PAYLOAD);
    }

    #[test]
    fn connect_queues_connected_events_on_both_sides() {
        let net = MemoryNetwork::new(1);
        let mut server = net.node();
        let mut client = net.node();
        net.connect(server.peer(), client.peer());
        assert!(net.is_connected(server.peer(), client.peer()));
        assert!(net.is_connected(client.peer(), server.peer()));
        assert_eq!(net.peers_of(server.peer()), vec![client.peer()]);

        let mut events = Vec::new();
        server.poll(&mut events);
        assert_eq!(
            events,
            vec![NetEvent::Connected {
                peer: client.peer()
            }]
        );
        events.clear();
        client.poll(&mut events);
        assert_eq!(
            events,
            vec![NetEvent::Connected {
                peer: server.peer()
            }]
        );
        // Connecting twice does not duplicate the event.
        net.connect(server.peer(), client.peer());
        events.clear();
        server.poll(&mut events);
        assert!(events.is_empty());
        // Connecting to a node that does not exist is ignored.
        net.connect(server.peer(), PeerId::new(99));
        server.poll(&mut events);
        assert!(events.is_empty());
    }

    #[test]
    fn pair_helper_is_connected_and_delivers_payload_on_the_same_channel() {
        let mut pair = NetPair::new(42);
        assert_eq!(pair.a.peer(), PeerId::SERVER);
        assert_eq!(pair.b.peer(), PeerId::FIRST_CLIENT);
        let (a_events, b_events) = pair.step(0);
        assert_eq!(
            a_events,
            vec![NetEvent::Connected { peer: pair.b.peer() }]
        );
        assert_eq!(
            b_events,
            vec![NetEvent::Connected { peer: pair.a.peer() }]
        );

        let b_peer = pair.b.peer();
        pair.a
            .send(b_peer, Channel::ReliableOrdered, b"hello")
            .unwrap();
        let (a_events, b_events) = pair.step(0);
        assert!(a_events.is_empty());
        assert_eq!(
            b_events,
            vec![NetEvent::Data {
                peer: pair.a.peer(),
                channel: Channel::ReliableOrdered,
                payload: b"hello".to_vec(),
            }]
        );
    }

    #[test]
    fn every_channel_is_delivered_with_its_tag() {
        let mut pair = NetPair::new(2);
        let _ = pair.step(0);
        // Zero-latency links preserve send order.
        for channel in Channel::ALL {
            let b_peer = pair.b.peer();
            let payload = [channel.as_u8(), 0xAA];
            pair.a.send(b_peer, channel, &payload).unwrap();
        }
        let (_, b_events) = pair.step(0);
        let delivered = data_events(&b_events);
        assert_eq!(delivered.len(), Channel::ALL.len());
        for (channel, (peer, delivered_channel, payload)) in
            Channel::ALL.iter().zip(delivered.iter())
        {
            assert_eq!(*peer, pair.a.peer());
            assert_eq!(*delivered_channel, *channel);
            assert_eq!(*payload, vec![channel.as_u8(), 0xAA]);
        }
    }

    fn delivery_schedule(seed: u64) -> Vec<(u64, u8)> {
        let faults = FaultConfig::new().with_latency(50, 150);
        let mut pair = NetPair::with_config(seed, faults);
        let _ = pair.step(0); // drain Connected events
        for i in 0..8u8 {
            let b_peer = pair.b.peer();
            pair.a.send(b_peer, Channel::Unreliable, &[i]).unwrap();
        }
        let mut times = Vec::new();
        for ms in 1..=200u64 {
            pair.advance_ms(1);
            for event in pair.poll_b() {
                if let NetEvent::Data { payload, .. } = event {
                    times.push((ms, payload[0]));
                }
            }
        }
        times.sort_unstable();
        times
    }

    #[test]
    fn latency_is_respected_and_deterministic() {
        let first = delivery_schedule(7);
        let second = delivery_schedule(7);
        assert_eq!(first, second, "same seed must produce the same schedule");
        assert_eq!(first.len(), 8);
        for (ms, _) in &first {
            assert!((50..=150).contains(ms), "delivered at {ms} ms");
        }
        assert_eq!(first.iter().map(|(_, payload)| *payload).min(), Some(0));
        assert_eq!(first.iter().map(|(_, payload)| *payload).max(), Some(7));
        let other = delivery_schedule(8);
        assert_ne!(first, other, "different seeds shuffle the latency");
    }

    #[test]
    fn zero_loss_delivers_every_packet() {
        let mut pair = NetPair::new(3);
        let _ = pair.step(0);
        for i in 0..200u8 {
            let b_peer = pair.b.peer();
            pair.a.send(b_peer, Channel::Unreliable, &[i]).unwrap();
        }
        let (_, b_events) = pair.step(0);
        assert_eq!(data_events(&b_events).len(), 200);
        assert_eq!(pair.network.in_flight(), 0);
    }

    fn delivered_under_loss(seed: u64) -> usize {
        let faults = FaultConfig::new().with_loss(0.3);
        let mut pair = NetPair::with_config(seed, faults);
        let _ = pair.step(0);
        for i in 0..200u16 {
            let b_peer = pair.b.peer();
            pair.a
                .send(b_peer, Channel::Unreliable, &i.to_le_bytes())
                .unwrap();
        }
        let (_, b_events) = pair.step(0);
        data_events(&b_events).len()
    }

    #[test]
    fn loss_drops_a_fraction_deterministically() {
        let first = delivered_under_loss(11);
        assert_eq!(first, delivered_under_loss(11));
        assert!(
            (100..175).contains(&first),
            "delivered {first} of 200 at 30% loss"
        );
    }

    #[test]
    fn reorder_delays_and_shuffles_packets() {
        let faults = FaultConfig::new().with_reorder(1.0, 10, 60);
        let mut pair = NetPair::with_config(5, faults);
        let _ = pair.step(0);
        let sent: Vec<u8> = (0..16u8).collect();
        for payload in &sent {
            let b_peer = pair.b.peer();
            pair.a.send(b_peer, Channel::Unreliable, &[*payload]).unwrap();
        }
        assert_eq!(pair.network.in_flight(), 16);
        let (_, early) = pair.step(0);
        assert!(
            data_events(&early).is_empty(),
            "reordered packets must be delayed"
        );
        let (_, later) = pair.step(100);
        let delivered: Vec<u8> = data_events(&later)
            .into_iter()
            .map(|(_, _, payload)| payload[0])
            .collect();
        let mut sorted_delivered = delivered.clone();
        sorted_delivered.sort_unstable();
        let mut sorted_sent = sent.clone();
        sorted_sent.sort_unstable();
        assert_eq!(sorted_delivered, sorted_sent);
        assert_ne!(delivered, sent, "reordering must shuffle the delivery order");
        assert_eq!(pair.network.in_flight(), 0);
    }

    #[test]
    fn duplicate_delivers_a_second_copy() {
        let faults = FaultConfig::new()
            .with_duplicate(1.0)
            .with_reorder(0.0, 5, 5);
        let mut pair = NetPair::with_config(9, faults);
        let _ = pair.step(0);
        let b_peer = pair.b.peer();
        pair.a
            .send(b_peer, Channel::ReliableOrdered, b"dup")
            .unwrap();
        assert_eq!(pair.network.in_flight(), 2);
        let (_, first) = pair.step(0);
        assert_eq!(data_events(&first).len(), 1);
        let (_, second) = pair.step(5);
        let copies = data_events(&second);
        assert_eq!(copies.len(), 1);
        assert_eq!(copies[0].2, b"dup");
        assert_eq!(copies[0].1, Channel::ReliableOrdered);
        let (_, rest) = pair.step(50);
        assert!(data_events(&rest).is_empty());
    }

    #[test]
    fn local_disconnect_notifies_both_sides_and_blocks_sends() {
        let mut pair = NetPair::new(13);
        let _ = pair.step(0);
        let a_peer = pair.a.peer();
        let b_peer = pair.b.peer();
        pair.b.disconnect(a_peer);
        let (a_events, b_events) = pair.step(1);
        assert_eq!(
            b_events,
            vec![NetEvent::Disconnected {
                peer: a_peer,
                reason: REASON_LOCAL_DISCONNECT.to_owned(),
            }]
        );
        assert_eq!(
            a_events,
            vec![NetEvent::Disconnected {
                peer: b_peer,
                reason: REASON_PEER_DISCONNECT.to_owned(),
            }]
        );
        assert!(!pair.network.is_connected(a_peer, b_peer));
        assert_eq!(
            pair.a.send(b_peer, Channel::Unreliable, &[1]),
            Err(TransportError::NotConnected(b_peer))
        );
        assert_eq!(
            pair.a.send(PeerId::new(42), Channel::Unreliable, &[1]),
            Err(TransportError::NotConnected(PeerId::new(42)))
        );
    }

    #[test]
    fn network_disconnect_is_symmetric_and_drops_in_flight_packets() {
        let faults = FaultConfig::new().with_latency(100, 100);
        let mut pair = NetPair::with_config(23, faults);
        let _ = pair.step(0);
        let b_peer = pair.b.peer();
        pair.a.send(b_peer, Channel::ReliableOrdered, b"late").unwrap();
        assert_eq!(pair.network.in_flight(), 1);
        let a_peer = pair.a.peer();
        pair.network.disconnect(a_peer, b_peer);
        assert_eq!(pair.network.in_flight(), 0);
        let (a_events, b_events) = pair.step(200);
        assert_eq!(
            a_events,
            vec![NetEvent::Disconnected {
                peer: b_peer,
                reason: REASON_DISCONNECTED.to_owned(),
            }]
        );
        assert_eq!(
            b_events,
            vec![NetEvent::Disconnected {
                peer: a_peer,
                reason: REASON_DISCONNECTED.to_owned(),
            }]
        );
    }

    #[test]
    fn remove_peer_notifies_neighbours() {
        let net = MemoryNetwork::new(21);
        let mut server = net.node();
        let c1 = net.node();
        let c2 = net.node();
        net.connect(server.peer(), c1.peer());
        net.connect(server.peer(), c2.peer());
        let mut events = Vec::new();
        server.poll(&mut events);
        events.clear();
        net.remove_peer(c1.peer());
        server.poll(&mut events);
        assert_eq!(
            events,
            vec![NetEvent::Disconnected {
                peer: c1.peer(),
                reason: REASON_PEER_SHUTDOWN.to_owned(),
            }]
        );
        assert_eq!(net.peers_of(server.peer()), vec![c2.peer()]);
        assert_eq!(net.in_flight(), 0);
        // Removing an unknown peer is a no-op.
        net.remove_peer(PeerId::new(77));
    }

    #[test]
    fn link_fault_override_works_per_direction() {
        let net = MemoryNetwork::with_config(31, FaultConfig::new().with_latency(10, 10));
        let mut a = net.node();
        let mut b = net.node();
        net.connect(a.peer(), b.peer());
        let mut events = Vec::new();
        a.poll(&mut events);
        b.poll(&mut events);
        events.clear();

        net.set_link_faults(
            a.peer(),
            b.peer(),
            Some(FaultConfig::new().with_latency(100, 100)),
        );
        let b_peer = b.peer();
        a.send(b_peer, Channel::Unreliable, b"slow").unwrap();
        net.advance_ms(50);
        b.poll(&mut events);
        assert!(events.is_empty(), "100 ms link must not deliver at 50 ms");
        net.advance_ms(50);
        b.poll(&mut events);
        assert_eq!(data_events(&events).len(), 1);
        events.clear();

        // The reverse direction still uses the default 10 ms link.
        let a_peer = a.peer();
        b.send(a_peer, Channel::Unreliable, b"fast").unwrap();
        net.advance_ms(10);
        a.poll(&mut events);
        assert_eq!(data_events(&events).len(), 1);
        events.clear();

        // Clearing the override falls back to the default.
        net.set_link_faults(a_peer, b_peer, None);
        a.send(b_peer, Channel::Unreliable, b"default").unwrap();
        net.advance_ms(10);
        b.poll(&mut events);
        assert_eq!(data_events(&events).len(), 1);
    }

    #[test]
    fn payload_limit_is_enforced() {
        let mut pair = NetPair::new(17);
        let _ = pair.step(0);
        let b_peer = pair.b.peer();
        let too_big = vec![0u8; MEMORY_MAX_PAYLOAD + 1];
        assert_eq!(
            pair.a.send(b_peer, Channel::Unreliable, &too_big),
            Err(TransportError::PayloadTooLarge {
                len: MEMORY_MAX_PAYLOAD + 1,
                max: MEMORY_MAX_PAYLOAD,
            })
        );
        assert_eq!(pair.network.in_flight(), 0);
        let exact = vec![7u8; MEMORY_MAX_PAYLOAD];
        pair.a.send(b_peer, Channel::Unreliable, &exact).unwrap();
        let (_, events) = pair.step(0);
        let delivered = data_events(&events);
        assert_eq!(delivered.len(), 1);
        assert_eq!(delivered[0].2.len(), MEMORY_MAX_PAYLOAD);
    }

    #[test]
    fn three_nodes_route_only_between_connected_peers() {
        let net = MemoryNetwork::new(77);
        let mut a = net.node();
        let mut b = net.node();
        let mut c = net.node();
        net.connect(a.peer(), b.peer());
        net.connect(a.peer(), c.peer());
        let mut events = Vec::new();
        a.poll(&mut events);
        b.poll(&mut events);
        c.poll(&mut events);
        events.clear();

        assert_eq!(net.peers_of(a.peer()), vec![b.peer(), c.peer()]);
        assert_eq!(
            b.send(c.peer(), Channel::Unreliable, b"x"),
            Err(TransportError::NotConnected(c.peer()))
        );
        let a_peer = a.peer();
        b.send(a_peer, Channel::ReliableOrdered, b"from b").unwrap();
        c.send(a_peer, Channel::ReliableOrdered, b"from c").unwrap();
        net.advance_ms(0);
        a.poll(&mut events);
        let delivered = data_events(&events);
        assert_eq!(delivered.len(), 2);
        assert_eq!(delivered[0].0, b.peer());
        assert_eq!(delivered[0].2, b"from b");
        assert_eq!(delivered[1].0, c.peer());
        assert_eq!(delivered[1].2, b"from c");
        assert_eq!(net.now_ms(), 0);
        assert!(data_events(&{
            let mut other = Vec::new();
            b.poll(&mut other);
            other
        })
        .is_empty());
    }

    #[test]
    fn pair_from_existing_network_shares_the_clock() {
        let net = MemoryNetwork::new(101);
        let mut pair = net.pair();
        assert_eq!(pair.a.peer(), PeerId::SERVER);
        assert_eq!(pair.b.peer(), PeerId::FIRST_CLIENT);
        let _ = pair.step(0);
        let mut extra = net.node();
        assert_eq!(extra.peer(), PeerId::new(2));
        let a_peer = pair.a.peer();
        net.connect(extra.peer(), a_peer);
        net.advance_ms(7);
        assert_eq!(pair.network.now_ms(), 7);
        assert_eq!(net.now_ms(), 7);
        let mut events = Vec::new();
        extra.poll(&mut events);
        // Connected event of the extra node (drained on poll, not time driven).
        assert_eq!(events, vec![NetEvent::Connected { peer: a_peer }]);
    }
}
