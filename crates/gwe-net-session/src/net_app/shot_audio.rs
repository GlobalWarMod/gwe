//! Targeted presentation of collision-checked server bullet paths.
use super::{Channel, NetRole, NetSession, PeerId, Transport};
use glam::Vec3;
use gwe_physics::PhysicsWorld;
use std::collections::{BTreeMap, VecDeque};
use std::time::{Duration, Instant};

const MAGIC: &[u8; 4] = b"GWF1";
const RADIUS: f32 = 2.5;
const MAX_SHOTS: usize = 256;
const MAX_RAYS: usize = 4;
const MAX_PER_PACKET: usize = 2;
const MAX_QUEUE: usize = 8;
const MAX_AGE: Duration = Duration::from_millis(150);

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct ConfirmedShot {
    pub flight: Option<(u64, bool)>,
    pub source: PeerId,
    pub contact: Option<PeerId>,
    pub from: [f32; 3],
    pub to: [f32; 3],
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ShotFlyby {
    pub bullet: u64,
    pub position: [f32; 3],
    pub tick: u64,
    pub distance_sq: f32,
}

#[derive(Default)]
pub(super) struct ShotAudio {
    pending: Vec<ConfirmedShot>,
    serial: u64,
    last_tick: Option<u64>,
    received: Vec<(Instant, ShotFlyby)>,
    recent: BTreeMap<PeerId, VecDeque<(u64, u64)>>,
}

impl ShotAudio {
    pub(super) fn reset(&mut self) {
        *self = Self::default();
    }

    pub(super) fn suspend(&mut self) {
        self.pending.clear();
        self.received.clear();
    }

    pub(super) fn queue(&mut self, shot: ConfirmedShot) {
        if self.pending.len() < MAX_SHOTS {
            self.pending.push(shot);
        }
    }

    pub(super) fn forget_peer(&mut self, peer: PeerId) {
        self.recent.remove(&peer);
    }
}

fn closest_pass(from: Vec3, to: Vec3, eye: Vec3, continues: bool) -> Option<(Vec3, f32)> {
    if !eye.cmpge(from.min(to) - Vec3::splat(RADIUS)).all()
        || !eye.cmple(from.max(to) + Vec3::splat(RADIUS)).all()
    {
        return None;
    }
    let delta = to - from;
    let length_sq = delta.length_squared();
    if !length_sq.is_finite() || length_sq < 1e-8 {
        return None;
    }
    let t = (eye - from).dot(delta) / length_sq;
    if !(0. ..=1.).contains(&t) || (continues && t == 1.) {
        return None;
    }
    let point = from + t * delta;
    let distance_sq = point.distance_squared(eye);
    (distance_sq < RADIUS * RADIUS).then_some((point, distance_sq))
}

fn clear(world: &dyn PhysicsWorld, from: Vec3, eye: Vec3) -> bool {
    let displacement = eye - from;
    let distance = displacement.length();
    const GAP: f32 = 0.045;
    if distance <= 2. * GAP {
        return true;
    }
    let direction = displacement / distance;
    let p = |v: Vec3| gwe_physics::Vec3::new(v.x, v.y, v.z);
    !world
        .cast_ray_world(p(from + GAP * direction), p(direction), distance - 2. * GAP)
        .hit
}

fn encode(tick: u64, player_tick: u64, flybys: &[ShotFlyby]) -> Vec<u8> {
    let mut out = MAGIC.to_vec();
    out.extend(tick.to_le_bytes());
    out.extend(player_tick.to_le_bytes());
    for flyby in flybys {
        out.extend(flyby.bullet.to_le_bytes());
        for value in flyby.position.into_iter().chain([flyby.distance_sq]) {
            out.extend(value.to_le_bytes());
        }
    }
    out
}

fn decode(data: &[u8]) -> Option<(u64, u64, Vec<ShotFlyby>)> {
    let data = data.strip_prefix(MAGIC)?;
    let (tick, data) = data.split_first_chunk::<8>()?;
    let (player_tick, shots) = data.split_first_chunk::<8>()?;
    let tick = u64::from_le_bytes(*tick);
    let player_tick = u64::from_le_bytes(*player_tick);
    const ENTRY: usize = 24;
    if shots.is_empty() || shots.len() > MAX_PER_PACKET * ENTRY || shots.len() % ENTRY != 0 {
        return None;
    }
    let mut flybys = Vec::with_capacity(shots.len() / ENTRY);
    for chunk in shots.chunks_exact(ENTRY) {
        let bullet = u64::from_le_bytes(chunk[..8].try_into().ok()?);
        let mut values = [0.; 4];
        for (value, bytes) in values.iter_mut().zip(chunk[8..].chunks_exact(4)) {
            *value = f32::from_le_bytes(bytes.try_into().ok()?);
        }
        let [x, y, z, distance_sq] = values;
        if !values.iter().all(|value| value.is_finite())
            || !(0. ..RADIUS * RADIUS).contains(&distance_sq)
        {
            return None;
        }
        flybys.push(ShotFlyby {
            bullet,
            position: [x, y, z],
            tick,
            distance_sq,
        });
    }
    Some((tick, player_tick, flybys))
}

// Account for lag already visible on the replicated player timeline.
// A late packet must not get a fresh 150 ms in the local audio queue.
fn estimated_origin(now: Instant, latest: u64, sent: u64) -> Option<Instant> {
    let ticks = latest.saturating_sub(sent);
    let hz = u64::from(super::PLAYER_TICK_HZ);
    if ticks > hz * MAX_AGE.as_millis() as u64 / 1000 { return None; }
    now.checked_sub(Duration::from_nanos(ticks * 1_000_000_000 / hz))
}

impl NetSession {
    pub(super) fn send_shot_audio(&mut self, sim: &gwe_sim::sim::WorldSim) {
        if self.shot_audio.pending.is_empty() && sim.flight_segments().is_empty() {
            return;
        }
        let pending = std::mem::take(&mut self.shot_audio.pending);
        if self.travel_target().is_some() || !self.is_connected() {
            return;
        }
        let Some(players) = self.server_players.as_ref() else {
            return;
        };
        let shots: Vec<_> = pending
            .into_iter()
            .map(|shot| {
                if let Some((id, _)) = shot.flight {
                    return ((id & ((1 << 62) - 1)) | (1 << 62), shot);
                }
                self.shot_audio.serial = self.shot_audio.serial.wrapping_add(1);
                (self.shot_audio.serial | (1 << 63), shot)
            })
            .collect();
        let now = Instant::now();
        for listener in players.player_states() {
            let peer = listener.peer;
            let host = peer == PeerId::SERVER;
            if listener.flags & super::players::PLAYER_FLAG_ALIVE == 0
                || (!host
                    && (!self.clients.iter().any(|client| client.peer == peer)
                        || self.wave22c.authority.peer_hp(peer) == Some(0.)))
            {
                continue;
            }
            let eye = Vec3::from_array(listener.position) + Vec3::Y * players.config().eye_height;
            let recent = self.shot_audio.recent.entry(peer).or_default();
            recent.retain(|&(_, tick)| sim.tick.saturating_sub(tick) <= u64::from(sim.hz));
            let mut candidates = Vec::new();
            for &(bullet, shot) in &shots {
                if shot.source != peer && shot.contact != Some(peer) {
                    if let Some((point, distance_sq)) =
                        closest_pass(shot.from.into(), shot.to.into(), eye, shot.flight.is_some_and(|(_, continues)| continues))
                    {
                        candidates.push((distance_sq, bullet, point));
                    }
                }
            }
            // The local host already presents NPC flight segments via ShotFrame.
            if !host {
                for segment in sim.flight_segments().iter().take(MAX_SHOTS) {
                    if let Some((point, distance_sq)) = closest_pass(
                        segment.from.into(),
                        segment.to.into(),
                        eye,
                        segment.continues,
                    ) {
                        candidates.push((distance_sq, segment.bullet, point));
                    }
                }
            }
            candidates.sort_unstable_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
            let mut passes = Vec::new();
            let mut rays_left = MAX_RAYS;
            for (distance_sq, bullet, point) in candidates
                .into_iter()
                .filter(|&(_, bullet, _)| !recent.iter().any(|&(id, _)| id == bullet))
                .take(MAX_RAYS)
            {
                if rays_left < 2 {
                    break;
                }
                if passes.iter().any(|pass: &ShotFlyby| pass.bullet == bullet) {
                    continue;
                }
                rays_left -= 1;
                if !clear(players.world(), point, eye) {
                    continue;
                }
                rays_left -= 1;
                if clear(&sim.physics, point, eye) {
                    passes.push(ShotFlyby {
                        bullet,
                        position: point.to_array(),
                        tick: sim.tick,
                        distance_sq,
                    });
                    if passes.len() == MAX_PER_PACKET {
                        break;
                    }
                }
            }
            if passes.is_empty() {
                continue;
            }
            for pass in &passes {
                recent.push_back((pass.bullet, sim.tick));
            }
            while recent.len() > MAX_SHOTS {
                recent.pop_front();
            }
            if host {
                self.shot_audio
                    .received
                    .extend(passes.into_iter().map(|pass| (now, pass)));
                Self::trim_shot_audio(&mut self.shot_audio.received, now);
            } else {
                let payload = self.travel_bytes(peer, encode(sim.tick, players.tick(), &passes));
                if self
                    .transport
                    .send(peer, Channel::Unreliable, &payload)
                    .is_ok()
                {
                    gwe_profiler::plot("net/flyby_bytes", payload.len() as f64);
                }
            }
        }
    }

    pub(super) fn handle_shot_audio(
        &mut self,
        channel: Channel,
        bytes: &[u8],
        now: Instant,
    ) -> bool {
        if !bytes.starts_with(MAGIC) {
            return false;
        }
        if channel == Channel::Unreliable
            && self.role == NetRole::Client
            && self.is_connected()
            && self.travel_target().is_none()
        {
            if let Some((tick, player_tick, flybys)) = decode(bytes) {
                let latest = self.remote_players.last_tick().raw();
                let Some(origin) = estimated_origin(now, latest, player_tick) else { return true };
                if self.shot_audio.last_tick.is_none_or(|last| tick > last)
                {
                    self.shot_audio.last_tick = Some(tick);
                    self.shot_audio
                        .received
                        .extend(flybys.into_iter().map(|pass| (origin, pass)));
                    Self::trim_shot_audio(&mut self.shot_audio.received, now);
                }
            }
        }
        true
    }

    fn trim_shot_audio(queue: &mut Vec<(Instant, ShotFlyby)>, now: Instant) {
        queue.retain(|(received, _)| now.saturating_duration_since(*received) <= MAX_AGE);
        queue.sort_unstable_by(|(_, a), (_, b)| {
            a.distance_sq
                .total_cmp(&b.distance_sq)
                .then_with(|| b.tick.cmp(&a.tick))
                .then_with(|| a.bullet.cmp(&b.bullet))
        });
        queue.truncate(MAX_QUEUE);
    }

    pub fn take_shot_flybys(&mut self) -> Vec<ShotFlyby> {
        if self.travel_target().is_some() || !self.is_connected() {
            self.shot_audio.received.clear();
            return Vec::new();
        }
        Self::trim_shot_audio(&mut self.shot_audio.received, Instant::now());
        self.shot_audio
            .received
            .drain(..)
            .map(|(_, pass)| pass)
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn delayed_packet_shares_its_expiry_with_the_audio_queue() {
        let now = Instant::now();
        assert_eq!(estimated_origin(now, 15, 16), Some(now));
        assert_eq!(estimated_origin(now, 15, 5), None);
        let origin = estimated_origin(now, 15, 9).unwrap();
        let pass = ShotFlyby { tick: 9, bullet: 2, position: [1., 0., 0.], distance_sq: 1. };
        let mut queue = vec![(origin, pass)];
        NetSession::trim_shot_audio(&mut queue, now + Duration::from_millis(50));
        assert_eq!(queue.len(), 1);
        NetSession::trim_shot_audio(&mut queue, now + Duration::from_millis(51));
        assert!(queue.is_empty());
    }

    #[test]
    fn clipped_and_continuing_paths_only_report_completed_passes() {
        let eye = Vec3::ZERO;
        assert!(closest_pass(Vec3::new(-2., 1., 0.), Vec3::new(-1., 1., 0.), eye, false).is_none());
        assert!(closest_pass(Vec3::new(-2., 1., 0.), Vec3::Y, eye, true).is_none());
        assert_eq!(
            closest_pass(Vec3::new(-2., 1., 0.), Vec3::new(1., 1., 0.), eye, false),
            Some((Vec3::Y, 1.))
        );
    }

    #[test]
    fn loopback_routes_flyby_only_to_the_listener_and_drops_duplicates() {
        use super::super::{
            session_map,
            tests::{loopback_addr, map_root, pump},
            WorldMap,
        };

        let root = map_root("shot-flyby");
        let map = session_map(&root.to_string_lossy(), &WorldMap::ready("map1")).unwrap();
        let mut host = NetSession::host_map(0, 4, "Host", map.clone()).unwrap();
        let address = loopback_addr(&host);
        let mut listener = NetSession::client_map(&address, "Listener", map.clone()).unwrap();
        let mut other = NetSession::client_map(&address, "Other", map).unwrap();
        assert!(pump(&mut host, &mut listener, |_, c| c.is_connected()));
        assert!(pump(&mut host, &mut other, |_, c| c.is_connected()));
        let peer = listener.assigned_peer().unwrap();
        let pass = ShotFlyby {
            bullet: 10,
            tick: 20,
            position: [1., 2., 3.],
            distance_sq: 1.,
        };
        let payload = host.travel_bytes(peer, encode(20, 1, &[pass]));
        host.transport
            .send(peer, Channel::Unreliable, &payload)
            .unwrap();
        assert!(pump(&mut host, &mut listener, |_, c| !c
            .shot_audio
            .received
            .is_empty()));
        assert_eq!(listener.take_shot_flybys(), vec![pass]);
        assert!(listener.handle_shot_audio(Channel::Unreliable, &payload, Instant::now()));
        let earlier = encode(19, 1, &[pass]);
        assert!(listener.handle_shot_audio(Channel::Unreliable, &earlier, Instant::now()));
        assert!(listener.take_shot_flybys().is_empty());
        other.poll();
        assert!(other.take_shot_flybys().is_empty());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn guest_ray_ignores_own_mirror_and_identifies_the_host() {
        use super::super::{players, tests::flat_session_players};
        use gwe_physics_rapier::RapierPhysicsWorld;
        let mut server = flat_session_players();
        let peer = PeerId::FIRST_CLIENT;
        server.add_peer(peer).unwrap();
        let mut shooter = server.state_of(peer).unwrap();
        shooter.yaw = 0.;
        shooter.pitch = 0.;
        let mut host = shooter;
        host.position[2] -= 5.;
        server.set_host_state(Some(host));
        server.world_mut().step(1. / 60.);
        let mut sim = RapierPhysicsWorld::with_gravity(gwe_physics::Vec3::ZERO);
        let pose = players::collision_pose(&shooter, server.config()).unwrap();
        players::sync_collision_poses(&mut sim, server.config(), &[pose]).unwrap();
        sim.step(1. / 60.);
        let (shot, victim) = server.trace_aimed_shot(shooter, 0., 0., &sim, 120.).unwrap();
        assert_eq!(victim, Some(PeerId::SERVER));
        assert_eq!(shot.contact, victim);
        server.set_host_state(None);
        server.world_mut().step(1. / 60.);
        assert_eq!(server.trace_aimed_shot(shooter, 0., 0., &sim, 120.).unwrap().1, None);
    }

    #[test]
    fn aimed_ray_requires_server_orientation_and_stops_at_first_player_or_wall() {
        use super::super::tests::flat_session_players;
        use gwe_physics::{BodyDesc, ColliderShape, Vec3 as PhysicsVec};
        use gwe_physics_rapier::RapierPhysicsWorld;

        let mut players = flat_session_players();
        let shooter_id = PeerId::FIRST_CLIENT;
        let target_id = PeerId::new(shooter_id.raw() + 1);
        players.add_peer(shooter_id).unwrap();
        players.add_peer(target_id).unwrap();
        players.world_mut().step(1. / 60.);
        let mut shooter = players.state_of(shooter_id).unwrap();
        let target = players.state_of(target_id).unwrap();
        let height = players.config().eye_height;
        let from = Vec3::from_array(shooter.position) + Vec3::Y * height;
        let to = Vec3::from_array(target.position) + Vec3::Y * height;
        let direction = (to - from).normalize();
        shooter.yaw = (-direction.x).atan2(-direction.z);
        shooter.pitch = direction.y.asin();
        let world = RapierPhysicsWorld::with_gravity(PhysicsVec::ZERO);
        assert!(players
            .trace_aimed_shot(shooter, shooter.yaw + 1., shooter.pitch, &world, 120.)
            .is_none());
        let (hit, victim) = players
            .trace_aimed_shot(shooter, shooter.yaw, shooter.pitch, &world, 120.)
            .unwrap();
        assert_eq!(victim, Some(target_id));
        assert_eq!(hit.contact, victim);
        let hit_distance = from.distance(hit.to.into());

        let midpoint = from.lerp(to, 0.4);
        let mut world = world;
        world
            .add_body(
                &BodyDesc::static_body(ColliderShape::cuboid(0.06, 0.06, 0.06))
                    .at(PhysicsVec::new(midpoint.x, midpoint.y, midpoint.z)),
            )
            .unwrap();
        world.step(1. / 60.);
        let (blocked, victim) = players
            .trace_aimed_shot(shooter, shooter.yaw, shooter.pitch, &world, 120.)
            .unwrap();
        assert_eq!(victim, None);
        assert!(from.distance(blocked.to.into()) < hit_distance);
    }

    #[test]
    fn packet_checks_version_size_and_finite_coordinates() {
        let pass = ShotFlyby {
            bullet: 12,
            position: [0., 1., 2.],
            tick: 20,
            distance_sq: 1.,
        };
        let mut packet = encode(20, 42, &[pass]);
        assert_eq!(decode(&packet), Some((20, 42, vec![pass])));
        assert!(decode(&packet[..packet.len() - 1]).is_none());
        packet[28..32].copy_from_slice(&f32::NAN.to_le_bytes());
        assert!(decode(&packet).is_none());
        packet[3] = b'2';
        assert!(decode(&packet).is_none());
    }
}
