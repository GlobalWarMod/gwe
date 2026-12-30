//! Live speaker selection for the explicit dynamic-dialog harness.
use super::{world_view::WorldView, WindowedState};
use glam::Vec3;

// Only groups used in GW simulation tasks need to cross the render snapshot.
// Unassigned sandbox agents use the neutral stalker profile. Unknown ALife
// groups remain unclassified, rather than becoming bounty targets.
const COMMUNITIES: &[&str] = &[
    "",
    "stalker",
    "csky",
    "dolg",
    "ecolog",
    "isg",
    "veter",
    "hunter",
    "posleduden",
    "angel",
    "freedom",
    "killer",
    "alfa",
    "bandit",
    "renegate",
    "varyag",
    "slizni",
    "velhan",
    "army",
    "kontrol",
    "vgr",
    "darkstalker",
    "greh",
];
pub(super) fn community_code(name: Option<&str>) -> u8 {
    let Some(name) = name else { return 1 };
    COMMUNITIES
        .iter()
        .position(|v| v.eq_ignore_ascii_case(name.trim()))
        .unwrap_or(0) as u8
}

pub(super) const ID: &str = "gwe_dynamic";

#[derive(Clone, Copy)]
pub(super) struct Speaker {
    index: u32,
    identity: (u32, u32),
}

impl Speaker {
    pub(super) fn is_alive(self, view: &WorldView) -> bool {
        view.agent(self.index as usize)
            .is_some_and(|agent| agent.alive && agent.identity == self.identity)
    }
}

impl WindowedState {
    pub(super) fn open_live_dialog(
        &mut self,
        level: Option<&str>,
        explicit: bool,
    ) -> Result<(), String> {
        let level = level.ok_or("no loaded level for the live speaker")?;
        let (world, eye) = match &self.owner {
            Some(owner) => (owner.frame.view.as_ref(), owner.frame.eye),
            None => (
                self.world_views.published(),
                self.player.as_ref().map(|player| player.controller.eye()),
            ),
        };
        let eye = eye.ok_or("a local player is required for the live speaker")?;
        let (distance_sq, speaker) = world
            .agents()
            .iter()
            .filter(|agent| agent.alive && !agent.hostile_to_player && agent.community != 0)
            .filter_map(|agent| {
                let pos = Vec3::from_array(agent.pair.curr.position.to_array());
                let distance_sq = eye.distance_squared(pos);
                (distance_sq.is_finite() && (explicit || distance_sq <= 4.0 * 4.0)).then_some((
                    distance_sq,
                    Speaker {
                        index: agent.index,
                        identity: agent.identity,
                    },
                ))
            })
            .min_by(|(a, speaker_a), (b, speaker_b)| {
                a.total_cmp(b).then(speaker_a.index.cmp(&speaker_b.index))
            })
            .ok_or("no live NPC is available for the dynamic dialog")?;

        let ui = self.ui_lua.as_mut().ok_or("dialog UI is unavailable")?;
        let (id, generation) = speaker.identity;
        let faction = COMMUNITIES[world.agent(speaker.index as usize).unwrap().community as usize];
        // One living candidate per faction is sufficient. Do not copy the whole population.
        let mut by_group = [None; COMMUNITIES.len()];
        for actor in world
            .agents()
            .iter()
            .filter(|a| a.alive && a.identity != speaker.identity && a.community != 0)
        {
            let i = actor.community as usize;
            by_group[i].get_or_insert((COMMUNITIES[i], actor.identity.0, actor.identity.1));
        }
        let candidates: Vec<_> = by_group.into_iter().flatten().collect();
        ui.lua_dialogs().bind_campaign_giver(
            Some((level, u64::from(id), u64::from(generation))),
            faction,
            &candidates,
        );
        self.live_dialog_speaker = Some(speaker);
        if let Err(error) = ui.open_dialog(ID) {
            self.clear_live_dialog_speaker();
            return Err(error);
        }
        log::info!(
            "dialog: opened '{ID}' with NPC {id}/{generation} on {level} ({:.1} m)",
            distance_sq.sqrt()
        );
        Ok(())
    }

    pub(super) fn clear_live_dialog_speaker(&mut self) {
        if self.live_dialog_speaker.take().is_none() {
            return;
        }
        if let Some(ui) = self.ui_lua.as_mut() {
            if let Some(dialog) = ui.dialog_mut() {
                dialog.close_dialog();
            }
            ui.lua_dialogs().set_live_speaker(None);
        }
    }
}
