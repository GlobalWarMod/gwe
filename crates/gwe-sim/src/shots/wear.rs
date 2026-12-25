//! Weapon condition (wear), misfire and repair API of the Shot/Bullet
//! Manager: xray `CInventoryItem::ChangeCondition`/`SetCondition`,
//! `CWeapon::GetConditionMisfireProbability` and the repair entry points
//! (`CUIActorMenu::TryRepairItem` / `RepairEffect_CurItem`, GW `repair_type`).

use super::*;

impl ShotManager {
    /// Current condition of a shooter (`None` for an unknown slot).
    #[inline]
    pub fn condition(&self, shooter: u32) -> Option<f32> {
        self.shooters.get(shooter as usize).map(|s| s.condition)
    }

    /// Whether the weapon of a shooter is jammed (`None` for an unknown slot).
    #[inline]
    pub fn is_jammed(&self, shooter: u32) -> Option<bool> {
        self.shooters.get(shooter as usize).map(|s| s.misfire)
    }

    /// Current misfire probability of a shooter (`0` when `use_condition` is
    /// off; `None` for an unknown slot).
    pub fn misfire_probability(&self, shooter: u32) -> Option<f32> {
        self.shooters.get(shooter as usize).map(|s| {
            let condition = if s.config.use_condition {
                s.condition
            } else {
                1.0
            };
            s.config.misfire_probability(condition)
        })
    }

    /// Current reload stage of a shooter (`None` for an unknown slot).
    #[inline]
    pub fn reload_stage(&self, shooter: u32) -> Option<ShotReloadStage> {
        self.shooters.get(shooter as usize).map(|s| s.reload_stage)
    }

    /// Sets the weapon condition (xray `SetCondition` / `ChangeCondition`):
    /// clamped to `0..=1` and, for [`ShotRepairType::Limited`], to
    /// `condition_repair_cap`. Returns the stored condition; a no-op change
    /// returns `Ok` without an event. An upward change counts as a repair
    /// (`ShotStats::repairs`, `ShotStats::condition_restored`) and every real
    /// change queues a `ConditionChanged` event. A jam is not cleared.
    pub fn set_condition(
        &mut self,
        shooter: u32,
        condition: f32,
        tick: u64,
    ) -> Result<f32, ShotRepairError> {
        if !condition.is_finite() {
            return Err(ShotRepairError::BadCondition);
        }
        let Some(s) = self.shooters.get_mut(shooter as usize) else {
            return Err(ShotRepairError::UnknownShooter);
        };
        if !s.config.use_condition || s.config.repair_type == ShotRepairType::None {
            return Err(ShotRepairError::NotRepairable);
        }
        let mut target = condition.clamp(0.0, 1.0);
        if s.config.repair_type == ShotRepairType::Limited {
            target = target.min(s.config.condition_repair_cap.clamp(0.0, 1.0));
        }
        let before = s.condition;
        if (target - before).abs() < 1e-6 {
            return Ok(before);
        }
        s.condition = target;
        self.dirty = true;
        if target > before {
            self.stats.repairs += 1;
            self.stats.condition_restored += target - before;
        }
        self.push_event(ShotEvent::ConditionChanged {
            tick,
            shooter,
            condition_before: before,
            condition_after: target,
        });
        Ok(target)
    }

    /// Repairs the weapon to its repair ceiling (`ShotRepairType::Full` ->
    /// `1.0`, `ShotRepairType::Limited` -> `condition_repair_cap`; xray
    /// `RepairEffect_CurItem` -> `SetCondition(1.0)`). Fails with
    /// `NotRepairable` when repair is forbidden, `NothingToRepair` when the
    /// weapon is already at the ceiling (xray `TryRepairItem` returns at
    /// condition > 0.99) and `UnknownShooter` for a bad slot. A jam is not
    /// cleared by a repair (xray parity: a reload clears `bMisfire`).
    pub fn repair(&mut self, shooter: u32, tick: u64) -> Result<f32, ShotRepairError> {
        let Some(s) = self.shooters.get(shooter as usize) else {
            return Err(ShotRepairError::UnknownShooter);
        };
        if !s.config.use_condition {
            return Err(ShotRepairError::NotRepairable);
        }
        let ceiling = match s.config.repair_type {
            ShotRepairType::Full => 1.0,
            ShotRepairType::Limited => s.config.condition_repair_cap.clamp(0.0, 1.0),
            ShotRepairType::None => return Err(ShotRepairError::NotRepairable),
        };
        if s.condition + 1e-6 >= ceiling {
            return Err(ShotRepairError::NothingToRepair);
        }
        self.set_condition(shooter, ceiling, tick)
    }
}
