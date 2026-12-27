//! Reload state machine of the Shot/Bullet Manager: the legacy single-stage
//! reload (`tri_state_reload = false`), the xray three-stage shotgun/launcher
//! reload (`Start` → `Mid` per round → `End`, `EWeaponSubStates` in
//! `Weapon.h`), jam clearing (`eUnMisfire`) and reload cancellation (weapon
//! switch/holster).

use super::*;

/// One step of the reload state machine processed at a tick.
enum ReloadStep {
    /// Nothing due at this tick.
    Idle,
    /// A new stage started (stage, overall reload end tick).
    Stage(ShotReloadStage, u64),
    /// A jam-clearing reload finished (no ammo moved).
    JamCleared(u32, u32),
    /// A reload finished and moved rounds into the magazine.
    Reloaded(u32, u32),
}

/// Upper bound of stage transitions processed for one shooter in a single
/// `advance_reloads` call (guards catch-up after a huge tick jump or a
/// hand-crafted snapshot; the reload simply continues on the next tick).
const RELOAD_MAX_STEPS_PER_CALL: u32 = 1024;

impl ShotManager {
    /// Validates a reload command and starts the reload timer.
    ///
    /// A jammed weapon with rounds left only clears the jam (xray
    /// `CWeaponMagazined::TryReload` -> `eUnMisfire`), no ammo moves and the
    /// reload takes `reload_ticks`. Otherwise `reload_ticks` (legacy) or the
    /// tri-state schedule `Start + Mid * rounds + End` starts. Returns `false`
    /// and queues a `Rejected` event when the command is refused.
    pub(crate) fn resolve_reload(&mut self, shooter_idx: u32, tick: u64) -> bool {
        let idx = shooter_idx as usize;
        if idx >= self.shooters.len() {
            self.reject(shooter_idx, ShotReject::UnknownShooter, tick);
            return false;
        }
        if self.shooters[idx].reload_end_tick != NO_TICK {
            self.reject(shooter_idx, ShotReject::Reloading, tick);
            return false;
        }
        let s = &self.shooters[idx];
        let clear_jam = s.misfire && s.magazine > 0;
        if !clear_jam && (s.magazine >= s.config.magazine_cap || s.reserve == 0) {
            self.reject(shooter_idx, ShotReject::NothingToReload, tick);
            return false;
        }
        let cfg = s.config;
        let need = if clear_jam {
            0
        } else {
            cfg.magazine_cap.saturating_sub(s.magazine).min(s.reserve)
        };
        let tri = cfg.tri_state_reload && !clear_jam;
        // Plan 72 S4: every deadline is computed with checked arithmetic
        // before the mutation; a sum that would reach the `NO_TICK` sentinel
        // (or overflow) refuses the command instead of silently saturating
        // into "not reloading".
        let deadline = if tri {
            let start = cfg.reload_start_ticks.max(1);
            let mid = cfg.reload_mid_ticks.max(1);
            let end_ticks = cfg.reload_end_ticks.max(1);
            mid.checked_mul(u64::from(need))
                .and_then(|mids| start.checked_add(mids))
                .and_then(|total| total.checked_add(end_ticks))
                .and_then(|total| tick.checked_add(total))
                .filter(|&end| end != NO_TICK)
                .and_then(|end| Some((end, ShotReloadStage::Start, tick.checked_add(start)?)))
        } else {
            tick.checked_add(cfg.reload_ticks.max(1))
                .filter(|&end| end != NO_TICK)
                .map(|end| (end, ShotReloadStage::Mid, end))
        };
        let Some((end, stage, stage_end)) = deadline else {
            self.reject(shooter_idx, ShotReject::DeadlineOverflow, tick);
            return false;
        };
        let s = &mut self.shooters[idx];
        s.reload_end_tick = end;
        s.reload_stage = stage;
        s.reload_stage_end_tick = stage_end;
        s.reload_rounds_left = need;
        s.reload_clear_jam = clear_jam;
        self.reloading += 1;
        self.dirty = true;
        if !clear_jam {
            self.stats.reloads_started += 1;
        }
        self.push_event(ShotEvent::ReloadStarted {
            tick,
            shooter: shooter_idx,
            reload_end_tick: end,
        });
        if tri {
            self.stats.reload_stages += 1;
            self.push_event(ShotEvent::ReloadStage {
                tick,
                shooter: shooter_idx,
                stage: ShotReloadStage::Start,
                reload_end_tick: end,
            });
        }
        true
    }

    /// Advances every running reload at `tick` (shooter order): completes due
    /// stages, feeds one round per `Mid` stage of a tri-state reload and
    /// finishes due reloads (a single-stage reload moves all rounds at the
    /// end, a jam-clearing reload only clears the jam). Stage transitions are
    /// scheduled from the previous stage end tick, so a tick jump catches up
    /// without drift.
    pub(crate) fn advance_reloads(&mut self, tick: u64) {
        if self.reloading == 0 {
            return;
        }
        for i in 0..self.shooters.len() {
            for _ in 0..RELOAD_MAX_STEPS_PER_CALL {
                let shooter = i as u32;
                let step = {
                    let s = &mut self.shooters[i];
                    if s.reload_end_tick == NO_TICK || tick < s.reload_stage_end_tick {
                        ReloadStep::Idle
                    } else {
                        match s.reload_stage {
                            ShotReloadStage::Start => {
                                let mid = s.config.reload_mid_ticks.max(1);
                                s.reload_stage = ShotReloadStage::Mid;
                                s.reload_stage_end_tick =
                                    s.reload_stage_end_tick.saturating_add(mid);
                                s.reload_end_tick = s
                                    .config
                                    .tri_state_end_tick(s.reload_stage_end_tick, s.reload_rounds_left);
                                ReloadStep::Stage(ShotReloadStage::Mid, s.reload_end_tick)
                            }
                            ShotReloadStage::Mid => {
                                if s.reload_clear_jam {
                                    s.misfire = false;
                                    s.reload_end_tick = NO_TICK;
                                    s.reload_stage = ShotReloadStage::None;
                                    s.reload_stage_end_tick = 0;
                                    s.reload_clear_jam = false;
                                    ReloadStep::JamCleared(s.magazine, s.reserve)
                                } else if s.config.tri_state_reload {
                                    if s.reload_rounds_left > 0
                                        && s.magazine < s.config.magazine_cap
                                        && s.reserve > 0
                                    {
                                        s.magazine += 1;
                                        s.reserve -= 1;
                                        s.reload_rounds_left -= 1;
                                    }
                                    if s.reload_rounds_left == 0
                                        || s.magazine >= s.config.magazine_cap
                                        || s.reserve == 0
                                    {
                                        let end_ticks = s.config.reload_end_ticks.max(1);
                                        s.reload_stage = ShotReloadStage::End;
                                        s.reload_stage_end_tick =
                                            s.reload_stage_end_tick.saturating_add(end_ticks);
                                        s.reload_end_tick = s.reload_stage_end_tick;
                                        ReloadStep::Stage(ShotReloadStage::End, s.reload_end_tick)
                                    } else {
                                        let mid = s.config.reload_mid_ticks.max(1);
                                        s.reload_stage_end_tick =
                                            s.reload_stage_end_tick.saturating_add(mid);
                                        s.reload_end_tick = s.config.tri_state_end_tick(
                                            s.reload_stage_end_tick,
                                            s.reload_rounds_left,
                                        );
                                        ReloadStep::Stage(ShotReloadStage::Mid, s.reload_end_tick)
                                    }
                                } else {
                                    let need = s
                                        .config
                                        .magazine_cap
                                        .saturating_sub(s.magazine)
                                        .min(s.reserve);
                                    s.magazine += need;
                                    s.reserve -= need;
                                    s.misfire = false;
                                    s.reload_end_tick = NO_TICK;
                                    s.reload_stage = ShotReloadStage::None;
                                    s.reload_stage_end_tick = 0;
                                    s.reload_rounds_left = 0;
                                    ReloadStep::Reloaded(s.magazine, s.reserve)
                                }
                            }
                            ShotReloadStage::End => {
                                s.misfire = false;
                                s.reload_end_tick = NO_TICK;
                                s.reload_stage = ShotReloadStage::None;
                                s.reload_stage_end_tick = 0;
                                s.reload_rounds_left = 0;
                                ReloadStep::Reloaded(s.magazine, s.reserve)
                            }
                            ShotReloadStage::None => {
                                // Defensive: a reloading shooter without a stage
                                // is finished here instead of stalling.
                                s.reload_end_tick = NO_TICK;
                                s.reload_stage_end_tick = 0;
                                s.reload_rounds_left = 0;
                                ReloadStep::Reloaded(s.magazine, s.reserve)
                            }
                        }
                    }
                };
                match step {
                    ReloadStep::Idle => break,
                    ReloadStep::Stage(stage, end) => {
                        self.stats.reload_stages += 1;
                        self.push_event(ShotEvent::ReloadStage {
                            tick,
                            shooter,
                            stage,
                            reload_end_tick: end,
                        });
                    }
                    ReloadStep::JamCleared(magazine, reserve) => {
                        self.reloading -= 1;
                        self.stats.jams_cleared += 1;
                        self.push_event(ShotEvent::JamCleared {
                            tick,
                            shooter,
                            magazine,
                            reserve,
                        });
                        break;
                    }
                    ReloadStep::Reloaded(magazine, reserve) => {
                        self.reloading -= 1;
                        self.stats.reloads_done += 1;
                        self.push_event(ShotEvent::Reloaded {
                            tick,
                            shooter,
                            magazine,
                            reserve,
                        });
                        break;
                    }
                }
            }
        }
    }

    /// Fire press during the `Mid` stage of a tri-state reload: feeds the
    /// current round and jumps to the `End` stage (xray
    /// `CWeaponShotgun::Action` -> `AddCartridge(1); m_sub_state =
    /// eSubstateReloadEnd`). No shot is fired and nothing is rejected.
    pub(crate) fn interrupt_reload_mid(&mut self, shooter_idx: u32, tick: u64) {
        let idx = shooter_idx as usize;
        let (stage, end) = {
            let s = &mut self.shooters[idx];
            if s.reload_rounds_left > 0 && s.magazine < s.config.magazine_cap && s.reserve > 0 {
                s.magazine += 1;
                s.reserve -= 1;
                s.reload_rounds_left -= 1;
            }
            let end_ticks = s.config.reload_end_ticks.max(1);
            s.reload_stage = ShotReloadStage::End;
            s.reload_stage_end_tick = tick.saturating_add(end_ticks);
            s.reload_end_tick = s.reload_stage_end_tick;
            (s.reload_stage, s.reload_end_tick)
        };
        self.stats.reload_stages += 1;
        self.push_event(ShotEvent::ReloadStage {
            tick,
            shooter: shooter_idx,
            stage,
            reload_end_tick: end,
        });
    }

    /// Cancels a running reload (weapon switch/holster): the reload timer and
    /// stage stop, rounds already fed by a tri-state reload stay in the
    /// magazine and a pending jam stays (xray hides the weapon mid-animation).
    /// Returns `false` and queues a `Rejected` event when no reload is running.
    pub(crate) fn resolve_cancel_reload(&mut self, shooter_idx: u32, tick: u64) -> bool {
        let idx = shooter_idx as usize;
        if idx >= self.shooters.len() {
            self.reject(shooter_idx, ShotReject::UnknownShooter, tick);
            return false;
        }
        let s = &self.shooters[idx];
        if s.reload_end_tick == NO_TICK {
            self.reject(shooter_idx, ShotReject::NotReloading, tick);
            return false;
        }
        let (stage, magazine, reserve) = (s.reload_stage, s.magazine, s.reserve);
        let s = &mut self.shooters[idx];
        s.reload_end_tick = NO_TICK;
        s.reload_stage = ShotReloadStage::None;
        s.reload_stage_end_tick = 0;
        s.reload_rounds_left = 0;
        s.reload_clear_jam = false;
        self.reloading -= 1;
        self.stats.reloads_cancelled += 1;
        self.push_event(ShotEvent::ReloadCancelled {
            tick,
            shooter: shooter_idx,
            stage,
            magazine,
            reserve,
        });
        true
    }
}
