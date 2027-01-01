//! Optional server-side squad policy. All intervals are simulation time.
use gwe_assets::{AssetRoot, LtxDocument};

use crate::{ConfigDb, raw};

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

/// Tactical class of the item currently held by a combatant.
#[derive(Debug, Default, PartialEq, Eq, Clone, Copy)]
pub enum WeaponClass {
    /// Sidearm.
    Pistol,
    /// Shotgun.
    Shotgun,
    /// Rifle or generic fallback.
    #[default]
    Primary,
    /// Sniper rifle.
    Sniper,
    /// Knife or other melee weapon.
    Melee,
}

/// Tactical data resolved from an equipped weapon's resource section.
#[derive(Debug, Default, PartialEq, Clone, Copy)]
pub struct WeaponProfile {
    /// Tactical class determined from the resolved configuration.
    pub class: WeaponClass,
    /// Physical limit specified by `fire_distance`, if present and valid.
    pub fire_distance: Option<f32>,
}

impl WeaponProfile {
    /// Resolve inherited weapon metadata through the same ConfigDb as items.
    pub fn from_section(configs: &ConfigDb, section: &str) -> Self {
        let value = |key| configs.value(section, key).map(raw::clean_value);
        let class = match (value("weapon_class"), value("kind")) {
            (Some("knife" | "melee"), _) => WeaponClass::Melee,
            (Some("sniper_rifle"), _) | (_, Some("w_sniper")) => WeaponClass::Sniper,
            (Some("shotgun"), _) | (_, Some("w_shotgun")) => WeaponClass::Shotgun,
            (Some("pistol"), _) | (_, Some("w_pistol")) => WeaponClass::Pistol,
            (Some("auto_pistol"), _) if value("slot").and_then(raw::parse_f32) != Some(2.) => {
                WeaponClass::Pistol
            }
            _ => WeaponClass::Primary,
        };
        let fire_distance = value("fire_distance").and_then(raw::parse_f32).filter(|&v| v > 0.);
        Self { class, fire_distance }
    }
}

/// Validated stage-one settings. Missing file means disabled.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Policy {
    /// Enable owner-scoped squad reports.
    pub reports: bool,
    /// Enable authored campfires.
    pub campfires: bool,
    /// Continuous quiet before ignition, in simulation ticks.
    pub campfire_ticks: u64,
    /// Server mode.
    pub mode: Mode,
    /// Enable the opt-in rule modules while in Combat mode.
    pub extra_enabled: bool,
    /// Enable incapacitating firearm wounds.
    pub wounds: bool,
    /// Require a first-aid reserve for NPC treatment.
    pub medkits: bool,
    /// Enable zombie-specific wound recovery and nearby reactions.
    pub zombied: bool,
    /// Fraction of maximum health at which a torso wound incapacitates an NPC.
    pub wound_health: f32,
    /// Deterministic chance to survive a lethal torso hit.
    pub wound_survival: f32,
    /// Finishing distances while walking, marching, or already fighting.
    pub finish_distances: [f32; 3],
    /// Lifetime of a finishing attempt in simulation ticks.
    pub finish_timeout: u64,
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
    /// Sidearm tactical ceiling, in metres.
    pub pistol_range: f32,
    /// Shotgun tactical ceiling, in metres.
    pub shotgun_range: f32,
    /// Sniper rifle tactical ceiling, in metres.
    pub sniper_range: f32,
    /// Melee tactical ceiling, in metres.
    pub melee_range: f32,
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
        self.equipped_fire_range(WeaponProfile::default(), weapon_range)
    }

    /// Bound the tactical range by the policy, resolved resource and live weapon.
    pub fn equipped_fire_range(&self, weapon: WeaponProfile, weapon_range: f32) -> f32 {
        let class_range = match weapon.class {
            WeaponClass::Pistol => self.pistol_range,
            WeaponClass::Shotgun => self.shotgun_range,
            WeaponClass::Primary => self.primary_range,
            WeaponClass::Sniper => self.sniper_range,
            WeaponClass::Melee => self.melee_range,
        };
        self.engage
            .min(class_range)
            .min(weapon.fire_distance.unwrap_or(weapon_range))
            .min(weapon_range)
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

    /// Whether optional rules can change the authoritative simulation.
    pub fn extra_active(&self) -> bool {
        self.mode == Mode::Combat && self.extra_enabled
    }

    /// Parse schema one.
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
                "gwe_zt_server" => "enabled observe_only extra_enabled guard_allies coordinate",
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
        let engage = number("engage_dist", 500.)?;
        let weapon_range = |key, fallback| match doc.get("gwe_zt_weapon_range", key) {
            None => Ok(fallback),
            Some(value) => value.parse::<f32>().ok()
                .filter(|&m| m > 0. && m <= 1_000_000.)
                .ok_or_else(|| format!("invalid {key} range")),
        };
        let wounds = |key, fallback, min, max| match doc.get("gwe_zt_wounds", key) {
            None => Ok(fallback),
            Some(value) => value.parse::<f32>().ok()
                .filter(|&value| value >= min && value <= max)
                .ok_or_else(|| format!("invalid wounds.{key}")),
        };
        let extra = |key| doc.get("gwe_zt_extra", key) != Some("false");
        let campfire_delay = doc.get("gwe_zt_extra", "campfire_delay_s")
            .and_then(|seconds| seconds.parse::<f64>().ok()).unwrap_or(25.0);
        if campfire_delay <= 0.0 {
            return Err("campfire_delay_s must be positive".into());
        }
        Ok(Self {
            reports: doc.get("gwe_zt_extra", "reports") == Some("true"),
            campfires: doc.get("gwe_zt_extra", "campfires") == Some("true"),
            campfire_ticks: (campfire_delay * f64::from(hz)).ceil() as u64,
            mode,
            extra_enabled: setting("extra_enabled") == Some("true"),
            wounds: extra("wounds"),
            medkits: extra("medkits"),
            zombied: extra("zombied"),
            wound_health: wounds("health_threshold", 0.30, 0.01, 1.0)?,
            wound_survival: wounds("survive_lethal_probability", 0.50, 0.0, 1.0)?,
            finish_distances: [
                wounds("finish_walk_m", 60.0, 0.0, 500.0)?,
                wounds("finish_march_m", 25.0, 0.0, 500.0)?,
                wounds("finish_combat_m", 15.0, 0.0, 500.0)?,
            ],
            finish_timeout: (f64::from(wounds("attempt_timeout_s", 45.0, 0.001, 60.0)?)
                * f64::from(hz)).ceil() as u64,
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
            engage,
            primary_range: weapon_range("primary", engage)?,
            pistol_range: weapon_range("pistol", 35.)?,
            shotgun_range: weapon_range("shotgun", 40.)?,
            sniper_range: weapon_range("sniper", 90.)?,
            melee_range: weapon_range("melee", 10.)?,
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
    fn zone_equipped_weapon_resolves_inheritance_and_applies_every_ceiling() {
        let doc = LtxDocument::parse_raw(
            "[base]\nfire_distance = 120\n\
             [sidearm]:base\nweapon_class = pistol\n\
             [shotgun]:base\nkind = w_shotgun\n\
             [rifle]:base\nweapon_class = assault_rifle\n\
             [sniper]:base\nweapon_class = sniper_rifle\n\
             [knife]\nweapon_class = knife\n\
             [short_shotgun]:shotgun\nfire_distance = 18\n\
             [long_auto]:base\nweapon_class = auto_pistol\nslot = 2\n",
        );
        let mut configs = ConfigDb::default();
        for section in doc.sections() {
            crate::merge_section(&mut configs.sections, section);
        }
        let p = Policy::parse(PROFILE, 60).unwrap();
        for (section, class, expected) in [
            ("sidearm", WeaponClass::Pistol, 35.),
            ("shotgun", WeaponClass::Shotgun, 40.),
            ("rifle", WeaponClass::Primary, 65.),
            ("sniper", WeaponClass::Sniper, 90.),
            ("knife", WeaponClass::Melee, 10.),
            ("short_shotgun", WeaponClass::Shotgun, 18.),
            ("long_auto", WeaponClass::Primary, 65.),
            ("unknown", WeaponClass::Primary, 65.),
        ] {
            let weapon = WeaponProfile::from_section(&configs, section);
            assert_eq!(weapon.class, class, "{section}");
            assert_eq!(p.equipped_fire_range(weapon, 200.), expected, "{section}");
        }
        let sidearm = WeaponProfile::from_section(&configs, "sidearm");
        assert_eq!(sidearm.fire_distance, Some(120.));
        assert_eq!(p.equipped_fire_range(sidearm, 12.), 12.);
        let custom = PROFILE.replace("melee = 10", "melee = 11");
        let p = Policy::parse(&custom, 60).unwrap();
        assert_eq!(p.melee_range, 11.);
        assert!(Policy::parse(&custom.replace("melee = 11", "melee = 0"), 60).is_err());
    }

    #[test]
    fn extra_rules_require_combat_and_the_master_flag() {
        let off = PROFILE.replace("extra_enabled = false", "extra_enabled = true");
        assert!(!Policy::parse(&off, 60).unwrap().extra_active());
        let combat = off.replacen("enabled = false", "enabled = true", 1);
        let policy = Policy::parse(&combat, 60).unwrap();
        assert!(policy.extra_active() && policy.wounds && policy.medkits && policy.zombied);
        assert_eq!(policy.finish_timeout, 2700);
        assert_eq!(policy.finish_distances, [60., 25., 15.]);
        let observe = format!("{combat}\n[gwe_zt_server]\nobserve_only = true");
        assert!(!Policy::parse(&observe, 60).unwrap().extra_active());
        for key in ["wounds", "medkits", "zombied"] {
            let custom = combat.replace(&format!("{key} = true"), &format!("{key} = false"));
            let policy = Policy::parse(&custom, 60).unwrap();
            assert!(policy.extra_active());
            assert_eq!(policy.wounds, key != "wounds");
            assert_eq!(policy.medkits, key != "medkits");
            assert_eq!(policy.zombied, key != "zombied");
        }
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
