use std::f32::consts::FRAC_PI_2;

/// Authored SmartCover clip families used by temporary positions.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum CoverProfile {
    LowWall,
    LowBlock,
    CornerLeft,
    CornerRight,
    TreeLeft,
    TreeRight,
}

/// Active pose of a reserved position. The yaw faces along the entry direction.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CoverPose {
    pub profile: CoverProfile,
    pub yaw: f32,
    pub since_tick: u64,
}

/// Names in the SmartCover motion bank, in playback order.
#[derive(Clone, Copy, Debug)]
pub struct CoverMotions {
    pub enter: &'static str,
    pub hold: &'static str,
    pub expose: &'static str,
    pub aim: &'static str,
    pub fire: &'static str,
    pub conceal: &'static str,
    pub reload: &'static str,
}

impl CoverProfile {
    pub const ALL: [Self; 6] = [
        Self::LowWall,
        Self::LowBlock,
        Self::CornerLeft,
        Self::CornerRight,
        Self::TreeLeft,
        Self::TreeRight,
    ];

    /// Transform from the NPC entry frame (+Z forward) to the centre of its fire sector.
    pub fn fire_offset(self) -> f32 {
        match self {
            Self::LowWall | Self::LowBlock => 0.0,
            Self::CornerLeft => -0.7_f32.atan(),
            Self::CornerRight => 0.7_f32.atan(),
            Self::TreeLeft | Self::TreeRight => 2. * FRAC_PI_2,
        }
    }

    /// Convert a world-space fire bearing to the NPC's entry yaw.
    pub fn entry_yaw(self, fire_yaw: f32) -> f32 {
        (fire_yaw - self.fire_offset())
            .sin()
            .atan2((fire_yaw - self.fire_offset()).cos())
    }

    pub fn motions(self) -> CoverMotions {
        macro_rules! family {
            ($prefix:literal, $entry:expr) => {
                CoverMotions {
                    enter: $entry,
                    hold: concat!($prefix, "idle_0"),
                    expose: concat!($prefix, "attack_in_0"),
                    aim: concat!($prefix, "attack_idle_0"),
                    fire: concat!($prefix, "attack_shoot_1"),
                    conceal: concat!($prefix, "attack_out_0"),
                    reload: concat!($prefix, "reload_0"),
                }
            };
        }
        match self {
            Self::LowWall => family!("loophole_2_", "loophole_2_in_front_0"),
            Self::LowBlock => family!("loophole_8_", "loophole_8_in_front_0"),
            Self::CornerLeft => family!(
                "loophole_stand_front_left_",
                "loophole_stand_in_front_left_0"
            ),
            Self::CornerRight => family!(
                "loophole_stand_front_right_",
                "loophole_stand_in_front_right_0"
            ),
            Self::TreeLeft => family!("loophole_4_", "loophole_4_in_front_0"),
            Self::TreeRight => family!("loophole_5_", "loophole_5_in_front_0"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cover_profile_entry_yaw_preserves_fire_bearing() {
        for profile in CoverProfile::ALL {
            for fire in [-3.1_f32, -1.0, 0.0, 1.0, 3.1] {
                let bearing = profile.entry_yaw(fire) + profile.fire_offset();
                assert!((bearing.sin() - fire.sin()).abs() < 1e-6);
                assert!((bearing.cos() - fire.cos()).abs() < 1e-6);
            }
        }
        assert!(CoverProfile::CornerLeft.entry_yaw(0.) > 0.);
        assert!(CoverProfile::CornerRight.entry_yaw(0.) < 0.);
    }
}
