use super::*;
use gwe_alife::SquadState;
use gwe_assets::LtxDocument;

const CAMPS_PATH: &str = "configs/gwe/campfires.ltx";
const MAX_CAMPS: usize = 64;
const RADIUS: f32 = 12.0;
const HEIGHT: f32 = 2.5;

#[derive(Clone, Debug)]
struct Camp {
    id: u32,
    position: [f32; 3],
    state: CampState,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum CampState {
    #[default]
    Cold,
    QuietSince(u64),
    Burning,
}

impl CampState {
    fn observe(&mut self, now: u64, delay: u64, quiet: bool) {
        if *self == Self::Burning {
            return;
        }
        *self = match (*self, quiet) {
            (_, false) => Self::Cold,
            (Self::Cold, true) => Self::QuietSince(now),
            (Self::QuietSince(since), true) if now.saturating_sub(since) >= delay => Self::Burning,
            (state, true) => state,
        };
    }
}

#[derive(Default)]
pub(super) struct Camps(Vec<Camp>);

/// Lit campfire on the current level.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CampfireView {
    /// Stable identifier in the level's authored catalog.
    pub id: u32,
    /// Ground position.
    pub position: [f32; 3],
}

impl Camps {
    pub(super) fn load(root: &gwe_assets::AssetRoot, level: &str) -> Result<Self, String> {
        if !root.exists(CAMPS_PATH) {
            return Ok(Self::default());
        }
        let text = root
            .read_text(CAMPS_PATH)
            .map_err(|error| error.to_string())?;
        Self::parse(&text, level).map_err(|error| format!("{CAMPS_PATH}: {error}"))
    }

    fn parse(text: &str, level: &str) -> Result<Self, String> {
        let doc = LtxDocument::parse_raw(text);
        let mut camps = Vec::new();
        const HEADER: &str = "campfires.";
        for section in doc.sections() {
            if section.name.strip_prefix(HEADER) != Some(level) {
                continue;
            }
            for (key, value) in section.items() {
                let id = key
                    .parse::<u32>()
                    .map_err(|_| format!("invalid campfire ID {key}"))?;
                let mut coords = value.split(',').map(str::trim);
                let mut position = [0.0; 3];
                for coordinate in &mut position {
                    *coordinate = coords
                        .next()
                        .and_then(|part| part.parse::<f32>().ok())
                        .filter(|value| value.is_finite())
                        .ok_or_else(|| format!("invalid campfire position for {id}"))?;
                }
                if coords.next().is_some() || camps.len() == MAX_CAMPS {
                    return Err(format!(
                        "invalid campfire coordinates or limit exceeded at {id}"
                    ));
                }
                camps.push(Camp {
                    id,
                    position,
                    state: CampState::Cold,
                });
            }
        }
        camps.sort_unstable_by_key(|camp| camp.id);
        if camps.windows(2).any(|pair| pair[0].id == pair[1].id) {
            return Err("duplicate campfire ID".into());
        }
        Ok(Self(camps))
    }

    pub(super) fn encode_snapshot(&self) -> Option<Vec<u8>> {
        let active = self.0.iter().filter(|camp| camp.state != CampState::Cold);
        if active.clone().next().is_none() {
            return None;
        }
        let mut writer = gwe_save::Writer::new();
        writer.u32(1);
        writer.u32(active.clone().count() as u32);
        for camp in active {
            writer.u32(camp.id);
            writer.u64(match camp.state {
                CampState::QuietSince(since) => since,
                CampState::Burning => u64::MAX,
                CampState::Cold => unreachable!(),
            });
        }
        Some(writer.into_vec())
    }

    pub(super) fn decode_snapshot(&self, bytes: Option<&[u8]>, tick: u64) -> Result<Self, String> {
        let mut camps = self.0.clone();
        for camp in &mut camps {
            camp.state = CampState::Cold;
        }
        let Some(bytes) = bytes else {
            return Ok(Self(camps));
        };
        let mut reader = gwe_save::Reader::new(bytes);
        let error = |e: gwe_save::SaveError| format!("Camps: {e}");
        if reader.u32().map_err(error)? != 1 {
            return Err("unsupported Camps version".into());
        }
        let count = reader.u32().map_err(error)? as usize;
        if count == 0 || count > camps.len() {
            return Err("invalid Camps count".into());
        }
        let mut previous = None;
        for _ in 0..count {
            let id = reader.u32().map_err(error)?;
            let since = reader.u64().map_err(error)?;
            if previous.is_some_and(|last| id <= last) || (since != u64::MAX && since > tick) {
                return Err("invalid Camps record".into());
            }
            let index = camps
                .binary_search_by_key(&id, |camp| camp.id)
                .map_err(|_| format!("unknown Campfire ID {id}"))?;
            camps[index].state = if since == u64::MAX {
                CampState::Burning
            } else {
                CampState::QuietSince(since)
            };
            previous = Some(id);
        }
        if reader.remaining() != 0 {
            return Err("trailing Camps data".into());
        }
        Ok(Self(camps))
    }
}

/// Current report for an authority-verified escort owner.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SquadReport {
    /// Stable ALife squad identifier.
    pub id: u32,
    /// Current movement or occupation.
    pub state: SquadState,
    /// Occupied or ordered destination.
    pub destination: Option<u32>,
    /// Canonical ALife member count.
    pub members: u32,
    /// Owned companions in this squad at thirty health or below.
    pub wounded: u32,
    /// Owned companions following the player.
    pub follow: u32,
    /// Owned companions holding position.
    pub watch: u32,
}

impl WorldSim {
    pub(super) fn step_campfires(&mut self, tick: u64) {
        let Some(policy) = self
            .combat
            .zone_policy
            .filter(|p| p.extra_active() && p.campfires)
        else {
            // A disabled module accrues no quiet time.
            for camp in &mut self.camps.0 {
                if matches!(camp.state, CampState::QuietSince(_)) {
                    camp.state = CampState::Cold;
                }
            }
            return;
        };
        if !tick.is_multiple_of(u64::from((self.hz / 4).max(1))) {
            return;
        }
        let Some(alife) = &self.alife else { return };
        // A 64-bit candidate mask per cell permits a single ECS scan after movement.
        // Overlapping cells and hash collisions are resolved by exact distance.
        let mut cells = [0u64; 256];
        let cell = |x: f32, z: f32| {
            let key = |x: f32| ((x / RADIUS).floor() as i32 & 15) as usize;
            key(x) + 16 * key(z)
        };
        let mut quiet = 0u64;
        let mut eligible = 0u64;
        for (i, camp) in self.camps.0.iter().enumerate() {
            if camp.state == CampState::Burning {
                continue;
            }
            let [x, _, z] = camp.position;
            quiet |= 1 << i;
            for dx in [-RADIUS, 0., RADIUS] {
                for dz in [-RADIUS, 0., RADIUS] {
                    cells[cell(x + dx, z + dz)] |= 1 << i;
                }
            }
        }
        if quiet == 0 {
            return;
        }
        for (slot, agent) in self.agents.iter().enumerate() {
            if agent.removed || !agent.combat.alive {
                continue;
            }
            let Some(pos) = self.world.get::<Position>(agent.entity) else {
                continue;
            };
            let mut candidates = cells[cell(pos.0.x, pos.0.z)] & quiet;
            while candidates != 0 {
                let i = candidates.trailing_zeros() as usize;
                candidates &= candidates - 1;
                let center = CVec3::from_array(self.camps.0[i].position);
                let delta = pos.0 - center;
                if delta.y.abs() > HEIGHT || delta.x * delta.x + delta.z * delta.z > RADIUS * RADIUS
                {
                    continue;
                }
                if agent.combat.target.is_some()
                    || (agent.combat.last_shot_tick > 0
                        && tick.saturating_sub(agent.combat.last_shot_tick) < u64::from(self.hz))
                {
                    quiet &= !(1 << i);
                    continue;
                }
                let Some(squad) = agent.squad.and_then(|id| alife.world.squad(id)) else {
                    continue;
                };
                if squad.online
                    && squad.state == SquadState::Occupying
                    && (CVec3::from_array(squad.position) - center).length_squared()
                        <= RADIUS * RADIUS
                    && !self.agent_downed(slot)
                    && !self.escort.has_order(slot)
                    && !agent.moving
                    && self
                        .world
                        .get::<Agent>(agent.entity)
                        .is_some_and(|member| member.hp > 30.0)
                {
                    eligible |= 1 << i;
                }
            }
        }
        for (i, camp) in self.camps.0.iter_mut().enumerate() {
            camp.state.observe(
                tick,
                policy.campfire_ticks,
                eligible & quiet & (1 << i) != 0,
            );
        }
    }

    /// Lit state for local rendering. Switching Extra off hides lit camps.
    pub fn lit_campfires(&self) -> impl Iterator<Item = CampfireView> + '_ {
        let enabled = self
            .combat
            .zone_policy
            .is_some_and(|p| p.extra_active() && p.campfires);
        self.camps.0.iter().filter_map(move |camp| {
            (enabled && camp.state == CampState::Burning).then_some(CampfireView {
                id: camp.id,
                position: camp.position,
            })
        })
    }

    /// Current ALife status of squads with at least one companion owned by this player.
    /// The caller supplies the authenticated owner, never a request parameter.
    pub fn squad_reports(&self, player: u32, out: &mut Vec<SquadReport>) {
        out.clear();
        if !self
            .combat
            .zone_policy
            .is_some_and(|p| p.extra_active() && p.reports)
        {
            return;
        }
        let Some(alife) = &self.alife else { return };
        for (slot, generation, order) in self.escort.orders_for(player) {
            if self.agent_identity(slot).map(|id| id.1) != Some(generation)
                || !self.agent_alive(slot)
            {
                continue;
            }
            let Some(squad) = self.agent_squad(slot).and_then(|id| alife.world.squad(id)) else {
                continue;
            };
            let index = match out.binary_search_by_key(&squad.id, |report| report.id) {
                Ok(index) => index,
                Err(index) => {
                    out.insert(
                        index,
                        SquadReport {
                            id: squad.id,
                            state: squad.state,
                            destination: squad.target.or(squad.terrain),
                            members: squad.member_count,
                            wounded: 0,
                            follow: 0,
                            watch: 0,
                        },
                    );
                    index
                }
            };
            let report = &mut out[index];
            report.wounded += u32::from(self.agent_hp(slot) <= 30.0);
            match order {
                EscortOrder::Follow(_) => report.follow += 1,
                EscortOrder::Watch(_) => report.watch += 1,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn campfire_requires_continuous_quiet_and_survives_roundtrip() {
        let mut camps = Camps::parse(
            "[campfires.factory]
7 = 1, 2, 3",
            "factory",
        )
        .unwrap();
        let camp = &mut camps.0[0];
        camp.state.observe(1, 25, true);
        camp.state.observe(25, 25, false);
        camp.state.observe(26, 25, true);
        camp.state.observe(50, 25, true);
        assert_eq!(camp.state, CampState::QuietSince(26));
        let snapshot = camps.encode_snapshot().unwrap();
        let mut resumed = camps.decode_snapshot(Some(&snapshot), 50).unwrap();
        resumed.0[0].state.observe(51, 25, true);
        resumed.0[0].state.observe(52, 25, false);
        assert_eq!(resumed.0[0].state, CampState::Burning);
        let burning = resumed.encode_snapshot().unwrap();
        assert_eq!(
            camps.decode_snapshot(Some(&burning), 52).unwrap().0[0].state,
            CampState::Burning
        );
        assert!(camps.decode_snapshot(Some(&snapshot), 25).is_err());
    }

    #[test]
    fn campfire_catalog_rejects_bad_positions_and_ids() {
        assert!(Camps::parse(
            "[campfires.factory]
7 = nan,2,3",
            "factory"
        )
        .is_err());
        assert!(Camps::parse(
            "[campfires.factory]
7 = 1,2,3
07 = 1,2,3",
            "factory"
        )
        .is_err());
        assert!(Camps::parse(
            "[campfires.factory]
7 = 1,2,3",
            "other"
        )
        .unwrap()
        .0
        .is_empty());
    }
}
