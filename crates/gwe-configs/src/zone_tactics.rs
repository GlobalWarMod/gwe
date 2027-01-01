//! Optional server-side squad policy. All intervals are simulation time.
use gwe_assets::{AssetRoot, LtxDocument};

/// Deployment path relative to gamedata.
pub const PATH: &str = "configs/gwe/zone_tactics.ltx";

/// The observer must not change orders, reservations or RNG.
#[derive(Debug, Default, PartialEq, Eq, Clone, Copy)]
pub enum Mode {
    /// Keep the original scheduler.
    #[default]
    Off,
    /// Compute proposals only.
    Observe,
    /// Commit coordinated moves.
    Combat,
}

/// Validated stage-one settings. Missing file means disabled.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Policy {
    /// Server mode.
    pub mode: Mode,
    /// Hold a shot while another friendly occupies the corridor.
    pub guard_allies: bool,
    /// Share confirmed dog attacks with nearby available allies.
    pub monster_help: bool,
    /// Maximum distance from the attacked ally, in metres.
    pub monster_help_dist: f32,
    /// Run scheduled pair selection instead of individual maneuver selection.
    pub coordinate: bool,
    /// Consider threats near the player who issued the escort order.
    pub escort_alert: bool,
    /// Maximum scheduled groups per tick.
    pub squads: usize,
    /// Maximum considered members per group.
    pub members: usize,
    /// Minimum planning round length.
    pub interval: u64,
    /// Maximum age of a confirmed covering shot in fixed ticks.
    pub contact_ticks: u64,
    /// Maximum lifetime of a flank assignment in ticks.
    pub role_ttl: u64,
    /// Time without progress before choosing a new route.
    pub stuck_ticks: u64,
    /// Time to avoid a failed destination.
    pub retry_ticks: u64,
    /// Maximum independent targets per group.
    pub pairs: usize,
    /// Radius of cooperation in metres.
    pub radius: f32,
    /// Distance to a confirmed enemy in metres.
    pub engage: f32,
    /// Tactical ceiling for generic NPC firearms, in metres.
    pub primary_range: f32,
    /// Horizontal separation of simultaneous reservations.
    pub spacing: f32,
    /// Maximum height difference of cover candidates.
    pub floor: f32,
    /// Lateral search step.
    pub flank_step: f32,
    /// Local cover search radius.
    pub cover_radius: f32,
    /// Enable animated poses in temporary cover.
    pub temporary_covers: bool,
    /// Maximum simultaneous temporary cover poses on this level.
    pub cover_limit: usize,
    /// Minimum time between probes of the same held reservation.
    pub cover_interval: u64,
}

impl Policy {
    /// Bound coordinated fire by both the policy and the physical weapon range.
    pub fn effective_fire_range(&self, weapon_range: f32) -> f32 {
        self.engage.min(self.primary_range).min(weapon_range)
    }

    /// Read the optional profile.
    pub fn load(root: &AssetRoot, hz: u32) -> Result<Option<Self>, String> {
        if !root.exists(PATH) {
            return Ok(None);
        }
        let text = root.read_text(PATH).map_err(|e| e.to_string())?;
        Self::parse(&text, hz)
            .map(Some)
            .map_err(|e| format!("{PATH}: {e}"))
    }

    /// Parse schema one. Extra is reserved until its authoritative implementation exists.
    pub fn parse(text: &str, hz: u32) -> Result<Self, String> {
        let doc = LtxDocument::parse_raw(text);
        const GENERAL: &str = "gwe_zone_tactics";
        const SQUAD: &str = "gwe_zt_squad";
        if hz == 0 || doc.get(GENERAL, "schema") != Some("1") {
            return Err("unsupported schema or tick rate".into());
        }
        let mut keys = std::collections::BTreeSet::new();
        for section in doc.sections() {
            let allowed = match section.name.as_str() {
                GENERAL => "schema enabled observe_only extra_enabled guard_allies coordinate",
                "gwe_zt_server" => "enabled observe_only guard_allies coordinate",
                SQUAD => {
                    "pairs_per_squad monster_help monster_help_dist escort_alert update_interval_ms role_ttl_ms contact_ms close_combat_dist engage_dist squad_radius cover_radius flank_step min_spacing max_floor_delta stuck_ms retry_ms squads_per_tick members_per_squad temporary_covers cover_limit cover_interval_ms"
                }
                "gwe_zt_weapon_range" => "pistol shotgun primary sniper melee",
                "gwe_zt_extra" => {
                    "wounds medkits zombied fx reports refill strategy campfires campfire_delay_s offline_zombification_probability"
                }
                "gwe_zt_wounds" => {
                    "health_threshold survive_lethal_probability finish_walk_m finish_march_m finish_combat_m attempt_timeout_s"
                }
                "gwe_zt_hunt" => {
                    "check_radius_m quiet_s enemy_garrison_limit_m other_limit_m timeout_s retry_s own_garrison_exit_m garrison_check_s garrison_overflow_s"
                }
                "gwe_zt_assault" => {
                    "assault_gather check_radius_m gather_radius_m gather_timeout_s cancel_distance_m crush_ratio strength_radius_m battle_turns phase_s"
                }
                other => return Err(format!("unknown section {other}")),
            };
            for (key, value) in section.items() {
                let valid = match key.as_str() {
                    "guard_allies" | "coordinate" | "enabled" | "observe_only" | "extra_enabled" | "monster_help"
                    | "escort_alert" | "temporary_covers" | "wounds" | "medkits" | "zombied"
                    | "fx" | "reports" | "refill" | "strategy" | "campfires" | "assault_gather"
                    | "battle_turns" => value.parse::<bool>().is_ok(),
                    "offline_zombification_probability"
                    | "health_threshold"
                    | "survive_lethal_probability" => {
                        value.parse::<f32>().is_ok_and(|v| (0.0..=1.0).contains(&v))
                    }
                    _ => value
                        .parse::<f32>()
                        .is_ok_and(|v| (0.0..=1_000_000.0).contains(&v)),
                };
                if !valid
                    || !keys.insert((&section.name, key))
                    || !allowed.split_whitespace().any(|k| k == key)
                {
                    return Err(format!("invalid or duplicate {}.{key}", section.name));
                }
            }
        }
        if doc.get(GENERAL, "extra_enabled") == Some("true") {
            return Err("Extra is unsupported".into());
        }
        // The optional authority layer is in the manifest on every peer.
        if doc.get(GENERAL, "enabled").is_none() {
            return Err("missing enabled".into());
        }
        let setting = |key| doc.get("gwe_zt_server", key).or_else(|| doc.get(GENERAL, key));
        let mode = match setting("enabled") {
            Some("false") => Mode::Off,
            Some("true") if setting("observe_only") == Some("true") => Mode::Observe,
            Some("true") => Mode::Combat,
            _ => return Err("missing enabled".into()),
        };
        let number = |key: &str, max: f32| {
            doc.get(SQUAD, key)
                .and_then(|v| v.parse::<f32>().ok())
                .filter(|&v| v > 0.0 && v <= max)
                .ok_or_else(|| format!("invalid {key}"))
        };
        let count = |key: &str, max: usize| {
            doc.get(SQUAD, key)
                .and_then(|v| v.parse::<usize>().ok())
                .filter(|&v| v > 0 && v <= max)
                .ok_or_else(|| format!("invalid {key}"))
        };
        let members = count("members_per_squad", 64)?;
        let pairs = if doc.get(SQUAD, "pairs_per_squad").is_some() {
            count("pairs_per_squad", (members / 2).min(8))?
        } else {
            1
        };
        if members < 2 {
            return Err("squad coordination needs at least two members".into());
        }
        let duration = |key, fallback| -> Result<u64, String> {
            let ms = if doc.get(SQUAD, key).is_some() { count(key, 60000)? } else { fallback };
            Ok((ms as u64 * u64::from(hz)).div_ceil(1000))
        };
        Ok(Self {
            mode,
            guard_allies: setting("guard_allies") != Some("false"),
            monster_help: doc.get(SQUAD, "monster_help") != Some("false"),
            monster_help_dist: if doc.get(SQUAD, "monster_help_dist").is_some() {
                number("monster_help_dist", 500.)?
            } else {
                70.0
            },
            coordinate: setting("coordinate") != Some("false"),
            escort_alert: doc.get(SQUAD, "escort_alert") != Some("false"),
            squads: count("squads_per_tick", 64)?,
            members,
            pairs,
            contact_ticks: (count("contact_ms", 60000)? as u64 * u64::from(hz)).div_ceil(1000),
            role_ttl: (count("role_ttl_ms", 60000)? as u64 * u64::from(hz)).div_ceil(1000),
            stuck_ticks: duration("stuck_ms", 2500)?,
            retry_ticks: duration("retry_ms", 4000)?,
            interval: (count("update_interval_ms", 60000)? as u64 * u64::from(hz)).div_ceil(1000),
            radius: number("squad_radius", 500.)?,
            engage: number("engage_dist", 500.)?,
            primary_range: match doc.get("gwe_zt_weapon_range", "primary") {
                None => number("engage_dist", 500.)?,
                Some(value) => value.parse::<f32>().ok()
                    .filter(|&m| m > 0. && m <= 1_000_000.)
                    .ok_or("invalid primary range")?,
            },
            spacing: number("min_spacing", 30.)?,
            floor: number("max_floor_delta", 10.)?,
            flank_step: number("flank_step", 18.)?,
            cover_radius: number("cover_radius", 18.)?,
            temporary_covers: doc.get(SQUAD, "temporary_covers") != Some("false"),
            cover_limit: if doc.get(SQUAD, "cover_limit").is_some() {
                count("cover_limit", 64)?
            } else {
                6
            },
            cover_interval: duration("cover_interval_ms", 600)?,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const PROFILE: &str = include_str!("../../../plans/zone-tactics/zone_tactics.ltx");
    #[test]
    fn zone_fire_range_respects_both_limits() {
        let p = Policy::parse(PROFILE, 60).unwrap();
        assert_eq!(p.effective_fire_range(30.), 30.);
        assert_eq!(p.effective_fire_range(120.), 65.);
        assert_eq!(Policy { engage: 50., ..p }.effective_fire_range(120.), 50.);
        assert!(Policy::parse(&PROFILE.replace("primary = 65", "primary = 0"), 60).is_err());
    }

    #[test]
    fn profile_modes_and_invalid_budgets() {
        let p = Policy::parse(PROFILE, 61).unwrap();
        assert_eq!((p.mode, p.interval), (Mode::Off, 92));
        assert_eq!((p.pairs, p.role_ttl), (1, 275));
        assert_eq!(p.contact_ticks, 183);
        assert_eq!((p.cover_limit, p.cover_interval), (6, 37));
        assert!(Policy::parse(&PROFILE.replace("cover_limit = 6", "cover_limit = 65"), 60).is_err());
        assert!(p.monster_help);
        assert_eq!(p.monster_help_dist, 70.0);
        assert!(Policy::parse(&PROFILE.replace("monster_help_dist = 70", "monster_help_dist = 0"), 60).is_err());
        assert!(!Policy::parse(&PROFILE.replace("monster_help = true", "monster_help = false"), 60).unwrap().monster_help);
        assert!(Policy::parse(&PROFILE.replace("contact_ms = 3000", "contact_ms = 0"), 60).is_err());
        let multi = PROFILE.replace("[gwe_zt_squad]", "[gwe_zt_squad]\npairs_per_squad = 2");
        assert_eq!(Policy::parse(&multi, 60).unwrap().pairs, 2);
        assert!(
            Policy::parse(
                &multi.replace("members_per_squad = 12", "members_per_squad = 3"),
                60
            )
            .is_err()
        );
        assert!(
            Policy::parse(
                &PROFILE.replace("role_ttl_ms = 4500", "role_ttl_ms = 0"),
                60
            )
            .is_err()
        );
        let layered = format!("{PROFILE}\n[gwe_zt_server]\nenabled = true\ncoordinate = false\n");
        let p = Policy::parse(&layered, 60).unwrap();
        assert_eq!(p.mode, Mode::Combat);
        assert!(p.guard_allies && !p.coordinate);
        assert!(Policy::parse(&format!("{layered}guard_allies = 2"), 60).is_err());
        let active = PROFILE.replacen("enabled = false", "enabled = true", 1);
        assert_eq!(Policy::parse(&active, 60).unwrap().mode, Mode::Combat);
        assert_eq!(
            Policy::parse(
                &active.replace("schema = 1", "schema = 1\nobserve_only = true"),
                60
            )
            .unwrap()
            .mode,
            Mode::Observe
        );
        for bad in ["0", "-1", "1.5", "65", "NaN"] {
            assert!(
                Policy::parse(
                    &active.replace("squads_per_tick = 2", &format!("squads_per_tick = {bad}")),
                    60
                )
                .is_err()
            );
        }
        assert!(Policy::parse(&format!("{active}\nunknown = 2"), 60).is_err());
    }
}
