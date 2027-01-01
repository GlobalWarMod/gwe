use super::*;
use gwe_alife::SquadState;
use gwe_net::{NetReader, NetWriter};
use gwe_sim::sim::{CampfireView, SquadReport};

const CAMPS: &str = "gwe_zt_campfires_v1";
const REPORTS: &str = "gwe_zt_reports_v1";
const MAX_CAMPS: usize = 64;
const MAX_REPORTS: usize = 32;

#[derive(Clone, Debug, Default)]
pub(super) struct Cursor {
    camps: Vec<CampfireView>,
    reports: Vec<SquadReport>,
}

#[derive(Default)]
pub(super) struct LivingWorld {
    next_publish_ms: u64,
    next_refresh_ms: u64,
    view: Cursor,
}

fn encode_camps(camps: &[CampfireView]) -> Vec<u8> {
    let mut out = NetWriter::new();
    out.write_u8(camps.len() as u8);
    for fire in camps {
        out.write_u32_le(fire.id);
        for coord in fire.position {
            out.write_f32(coord);
        }
    }
    out.into_vec()
}

fn decode_camps(bytes: &[u8]) -> Option<Vec<CampfireView>> {
    let mut input = NetReader::new(bytes);
    let len = usize::from(input.read_u8().ok()?);
    if len > MAX_CAMPS {
        return None;
    }
    let mut result = Vec::with_capacity(len);
    for _ in 0..len {
        result.push(CampfireView {
            id: input.read_u32_le().ok()?,
            position: [
                input.read_f32().ok()?,
                input.read_f32().ok()?,
                input.read_f32().ok()?,
            ],
        });
    }
    (input.is_empty()
        && result
            .iter()
            .all(|fire| fire.position.iter().all(|value| value.is_finite()))
        && result.windows(2).all(|pair| pair[0].id < pair[1].id))
    .then_some(result)
}

fn encode_reports(reports: &[SquadReport]) -> Vec<u8> {
    let mut out = NetWriter::new();
    out.write_u8(reports.len() as u8);
    for report in reports {
        out.write_u32_le(report.id);
        out.write_u8(match report.state {
            SquadState::Idle => 0,
            SquadState::Moving => 1,
            SquadState::Occupying => 2,
        });
        out.write_bool(report.destination.is_some());
        if let Some(destination) = report.destination {
            out.write_u32_le(destination);
        }
        for value in [report.members, report.wounded, report.follow, report.watch] {
            out.write_u32_le(value);
        }
    }
    out.into_vec()
}

fn decode_reports(bytes: &[u8]) -> Option<Vec<SquadReport>> {
    let mut input = NetReader::new(bytes);
    let len = usize::from(input.read_u8().ok()?);
    if len > MAX_REPORTS {
        return None;
    }
    let mut result = Vec::with_capacity(len);
    for _ in 0..len {
        result.push(SquadReport {
            id: input.read_u32_le().ok()?,
            state: match input.read_u8().ok()? {
                0 => SquadState::Idle,
                1 => SquadState::Moving,
                2 => SquadState::Occupying,
                _ => return None,
            },
            destination: if input.read_bool().ok()? {
                Some(input.read_u32_le().ok()?)
            } else {
                None
            },
            members: input.read_u32_le().ok()?,
            wounded: input.read_u32_le().ok()?,
            follow: input.read_u32_le().ok()?,
            watch: input.read_u32_le().ok()?,
        });
    }
    (input.is_empty() && result.windows(2).all(|pair| pair[0].id < pair[1].id)).then_some(result)
}

fn update(name: &str, args: Vec<u8>) -> NetMessage {
    NetMessage::Rpc(RpcCall {
        name: name.into(),
        args,
    })
}

impl NetSession {
    pub(super) fn publish_living_world(&mut self, sim: &gwe_sim::sim::WorldSim) {
        let now = self.session_ms();
        if self.travel_target().is_some() || now < self.living_world.next_publish_ms {
            return;
        }
        self.living_world.next_publish_ms = now.saturating_add(250);
        // A reliable packet from the host's new map can precede installation
        // of the client's travel epoch. Refresh nonempty state after that boundary.
        let refresh = now >= self.living_world.next_refresh_ms;
        if refresh {
            self.living_world.next_refresh_ms = now.saturating_add(1000);
        }
        let camps: Vec<_> = sim.lit_campfires().collect();
        self.send_living_world(&camps, refresh, |peer, reports| {
            sim.squad_reports(u32::from(peer.raw()), reports);
        });
    }

    fn send_living_world(
        &mut self,
        camps: &[CampfireView],
        refresh: bool,
        mut reports_for: impl FnMut(PeerId, &mut Vec<SquadReport>),
    ) {
        let camp_message = update(CAMPS, encode_camps(camps));
        let mut reports = Vec::new();
        for index in 0..self.clients.len() {
            let client = &self.clients[index];
            let peer = client.peer;
            // The authenticated transport peer is the escort owner. Every report
            // packet goes only to that peer, including after a resumed session.
            reports.clear();
            reports_for(peer, &mut reports);
            reports.truncate(MAX_REPORTS);
            if (client.living_world.camps != camps || (refresh && !camps.is_empty()))
                && self
                    .send(peer, Channel::ReliableOrdered, &camp_message)
                    .is_ok()
            {
                let sent = &mut self.clients[index].living_world.camps;
                sent.clear();
                sent.extend_from_slice(camps);
            }
            if (self.clients[index].living_world.reports != reports
                || (refresh && !reports.is_empty()))
                && self
                    .send(
                        peer,
                        Channel::ReliableOrdered,
                        &update(REPORTS, encode_reports(&reports)),
                    )
                    .is_ok()
            {
                self.clients[index]
                    .living_world
                    .reports
                    .clone_from(&reports);
            }
        }
    }

    pub(super) fn handle_living_world(&mut self, sender: PeerId, call: &RpcCall) -> bool {
        if !matches!(call.name.as_str(), CAMPS | REPORTS) {
            return false;
        }
        if self.role == NetRole::Client && sender == PeerId::SERVER && self.is_connected() {
            if call.name == CAMPS {
                if let Some(camps) = decode_camps(&call.args) {
                    self.living_world.view.camps = camps;
                }
            } else if let Some(reports) = decode_reports(&call.args) {
                self.living_world.view.reports = reports;
            }
        }
        true
    }

    pub(super) fn reset_living_world(&mut self) {
        self.living_world = LivingWorld::default();
        for client in &mut self.clients {
            client.living_world = Cursor::default();
        }
    }

    /// Lit campfires received for the client's current world.
    pub fn remote_campfires(&self) -> &[CampfireView] {
        if self.role == NetRole::Client && self.is_connected() && self.travel_target().is_none() {
            &self.living_world.view.camps
        } else {
            &[]
        }
    }

    /// Squad reports addressed to this client.
    pub fn remote_squad_reports(&self) -> &[SquadReport] {
        if self.role == NetRole::Client && self.is_connected() && self.travel_target().is_none() {
            &self.living_world.view.reports
        } else {
            &[]
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::net_app::tests::{flat_session_players, loopback_addr, pump, test_identity};

    fn report(id: u32) -> SquadReport {
        SquadReport {
            id,
            state: SquadState::Moving,
            destination: Some(u32::MAX),
            members: 8,
            wounded: 1,
            follow: 2,
            watch: 3,
        }
    }

    #[test]
    fn living_world_payloads_are_bounded_and_atomic() {
        let camps: Vec<_> = (0..MAX_CAMPS as u32)
            .map(|id| CampfireView {
                id,
                position: [-2., 0.5, 6.],
            })
            .collect();
        let reports: Vec<_> = (0..MAX_REPORTS as u32).map(report).collect();
        let camp_bytes = encode_camps(&camps);
        let report_bytes = encode_reports(&reports);
        assert_eq!(decode_camps(&camp_bytes).as_deref(), Some(camps.as_slice()));
        assert_eq!(
            decode_reports(&report_bytes).as_deref(),
            Some(reports.as_slice())
        );
        assert!(decode_camps(&camp_bytes[..camp_bytes.len() - 1]).is_none());
        assert!(decode_reports(&[0, 0]).is_none());
        assert!(decode_reports(&encode_reports(&[report(1), report(1)])).is_none());
        assert!(
            decode_camps(&encode_camps(&[CampfireView {
                id: 1,
                position: [f32::NAN, 0., 0.],
            }]))
            .is_none()
        );
    }

    #[test]
    fn living_world_reports_are_private_and_reissued_on_resume() {
        let identity = test_identity("camp");
        let mut host = NetSession::host(0, 2, "Host", identity.clone()).unwrap();
        host.install_server_players(flat_session_players()).unwrap();
        host.set_reconnect_grace(Duration::from_secs(60));
        let addr = loopback_addr(&host);
        let mut alice = NetSession::client(&addr, "Alice", identity.clone()).unwrap();
        alice.enable_session_resume();
        assert!(pump(&mut host, &mut alice, |_, c| c
            .session_token()
            .is_some()));
        let mut bob = NetSession::client(&addr, "Bob", identity.clone()).unwrap();
        assert!(pump(&mut host, &mut bob, |_, c| c.is_connected()));
        let alice_peer = alice.assigned_peer().unwrap();
        let camps = [CampfireView {
            id: 42,
            position: [1., 2., 3.],
        }];
        host.send_living_world(&camps, false, |peer, reports| {
            if peer == alice_peer {
                reports.push(report(17));
            }
        });
        assert!(pump(&mut host, &mut alice, |_, c| c.remote_squad_reports()
            == [report(17)]));
        assert!(pump(&mut host, &mut bob, |_, c| c.remote_campfires() == camps));
        assert_eq!(alice.remote_campfires(), camps);
        assert!(bob.remote_squad_reports().is_empty());
        assert!(alice.handle_living_world(
            bob.assigned_peer().unwrap(),
            &RpcCall {
                name: REPORTS.into(),
                args: encode_reports(&[report(666)])
            },
        ));
        assert_eq!(alice.remote_squad_reports(), [report(17)]);

        let token = alice.session_token().unwrap();
        alice.shutdown();
        assert!(pump(&mut host, &mut alice, |h, c| h.joined_count() == 1
            && c.remote_squad_reports().is_empty()
            && c.remote_campfires().is_empty()));
        let mut alice = NetSession::client(&addr, "Alice", identity).unwrap();
        alice.resume_with_token(token);
        assert!(pump(&mut host, &mut alice, |_, c| c.session_token()
            == Some(token)));
        let resumed = alice.assigned_peer().unwrap();
        host.send_living_world(&camps, false, |peer, reports| {
            if peer == resumed {
                reports.push(report(17));
            }
        });
        assert!(pump(&mut host, &mut alice, |_, c| c.remote_squad_reports()
            == [report(17)]));
        assert_eq!(alice.remote_campfires(), camps);
        host.send_living_world(&[], false, |_, _| {});
        assert!(pump(&mut host, &mut alice, |_, c| c
            .remote_squad_reports()
            .is_empty()));
        assert!(alice.remote_campfires().is_empty());
        assert!(pump(&mut host, &mut bob, |_, c| c
            .remote_campfires()
            .is_empty()));
    }
}
