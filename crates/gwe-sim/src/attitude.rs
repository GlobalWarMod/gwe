//! Plan 72/S1 + 70/B2: NPC attitude towards the player and the single
//! hostility predicate of the AI target search.
//!
//! # Why
//!
//! Combat teams are synthetic (`team = index & 1`, no factions yet) and the AI
//! target search only compares team ids. The owner decision of 2026-12-27
//! (`plans/72-weapons-ballistics-and-damage-review.md` §12 «Решение владельца
//! по дружественному урону», `plans/70` B2) makes friendly fire legal and asks
//! for a flexible, X-Ray-like reaction of an NPC to player hits:
//!
//! * a `Neutral` NPC turns `Hostile` from the first player hit;
//! * a `Friendly` NPC first loses attitude score and only becomes `Hostile`
//!   when the score is pushed into the hostile band — one small hit is not
//!   enough;
//! * the penalty shrinks slightly with the shot distance (a long shot is a
//!   smaller offence);
//! * the penalty is ~80 % while the player fights hostile NPCs (stray bullets
//!   in a mass fight must not turn everyone against the player);
//! * `Hostile` is final: nothing raises the score back.
//!
//! # Scale
//!
//! The attitude is one `i32` score in [`ATTITUDE_MIN`]..=[`ATTITUDE_MAX`] with
//! two thresholds ([`attitude_from_score`]):
//!
//! | score | [`Attitude`] |
//! |---|---|
//! | `<= ATTITUDE_HOSTILE_MAX_SCORE` (`-40`) | `Hostile` |
//! | `-39 ..= 39` | `Neutral` |
//! | `>= ATTITUDE_FRIENDLY_MIN_SCORE` (`40`) | `Friendly` |
//!
//! A fresh agent starts `Neutral` at [`ATTITUDE_NEUTRAL_SCORE`] (`0`); a
//! friendly NPC starts at [`ATTITUDE_FRIENDLY_SCORE`] (`80`), a hostile one at
//! [`ATTITUDE_HOSTILE_SCORE`] (`-40`). The state of one agent is
//! [`AttitudeState`], stored on the agent in [`crate::sim::WorldSim`] and reset
//! to `Neutral` on spawn, death and respawn.
//!
//! # Penalty of one player hit
//!
//! [`player_hit_penalty`] is the single penalty function:
//!
//! ```text
//! base    = max(damage * PLAYER_HIT_PENALTY_PER_DAMAGE, PLAYER_HIT_MIN_PENALTY)
//! dist    = lerp(1.0 @ 10 m, 0.75 @ 80 m), clamped outside
//! context = 0.8 while the player fights hostile NPCs, 1.0 otherwise
//! penalty = round(base * dist * context)   // whole score points
//! ```
//!
//! With the defaults a 15-damage hit at 10 m costs 30 points out of combat and
//! 24 points in combat: a `Neutral` NPC (0) is hostile at once (the
//! neutral-hit rule below), a `Friendly` NPC (80) needs three such hits
//! (`80 → 50 → 20 → Hostile`). A hit with non-positive or non-finite damage
//! changes nothing.
//!
//! # Neutral-hit rule
//!
//! When the attitude *before* the hit is `Neutral`, the score is forced into
//! the hostile band (`<= ATTITUDE_HOSTILE_MAX_SCORE`) whatever the penalty
//! was: the owner decision «изначально нейтральные НПС при попадании игрока
//! сразу становятся врагами». A `Friendly` NPC that a hit pushed into the
//! neutral band is `Neutral` from then on, so the *next* hit turns it hostile.
//!
//! # Hostility predicate
//!
//! [`is_hostile`] is the single predicate of the AI target search (`target`
//! and `los_candidate` in [`crate::sim`]) and of the future player weapon:
//! NPC vs NPC — different synthetic teams; NPC vs player and player vs NPC —
//! only when the NPC attitude is `Hostile`; player vs player — never. An ally
//! is never a valid target even after hitting this agent: friendly fire is
//! attributed through `last_attacker` only.
//!
//! # Persistence
//!
//! Plan 93/S3: the per-agent attitude score is part of the `Sim` snapshot
//! record (payload version 3, next to the controller resume state), so a
//! load restores the exact relationship a hit produced instead of starting
//! every agent `Neutral` again. Deleting a slot and respawning an agent still
//! resets it to `Neutral` ([`crate::sim`]); the removed-agent lifecycle
//! itself is not part of the snapshot yet.

/// Attitude of one NPC towards the local player.
///
/// Derived from the numeric score by [`attitude_from_score`]; there is no
/// separate stored label.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Attitude {
    /// Neither friend nor enemy: a first player hit turns it `Hostile`.
    Neutral,
    /// Friendly to the player: tolerates a few hits before turning hostile.
    Friendly,
    /// Enemy of the player: the only attitude the AI may pick as a target.
    Hostile,
}

impl Attitude {
    /// `true` only for [`Attitude::Hostile`].
    pub const fn is_hostile(self) -> bool {
        matches!(self, Attitude::Hostile)
    }

    /// Stable lowercase name (diagnostics, snapshots, tests).
    pub const fn as_str(self) -> &'static str {
        match self {
            Attitude::Neutral => "neutral",
            Attitude::Friendly => "friendly",
            Attitude::Hostile => "hostile",
        }
    }
}

/// Lowest attitude score (as hostile as it gets).
pub const ATTITUDE_MIN: i32 = -100;
/// Highest attitude score.
pub const ATTITUDE_MAX: i32 = 100;
/// Score at or below which the attitude is [`Attitude::Hostile`].
pub const ATTITUDE_HOSTILE_MAX_SCORE: i32 = -40;
/// Score at or above which the attitude is [`Attitude::Friendly`].
pub const ATTITUDE_FRIENDLY_MIN_SCORE: i32 = 40;
/// Default score of a fresh (neutral) agent.
pub const ATTITUDE_NEUTRAL_SCORE: i32 = 0;
/// Score a friendly NPC starts with (two points above the friendly threshold,
/// so a couple of small hits do not turn it hostile).
pub const ATTITUDE_FRIENDLY_SCORE: i32 = 80;
/// Score a hostile NPC is set to (the least hostile score of the hostile band).
pub const ATTITUDE_HOSTILE_SCORE: i32 = ATTITUDE_HOSTILE_MAX_SCORE;

/// Attitude penalty per point of damage of one player hit.
pub const PLAYER_HIT_PENALTY_PER_DAMAGE: f32 = 2.0;
/// Floor of the per-hit penalty before the distance/context multipliers
/// (a 1-damage scratch still counts).
pub const PLAYER_HIT_MIN_PENALTY: f32 = 10.0;
/// Distance (m) up to which a shot gets the full penalty.
pub const PLAYER_HIT_DISTANCE_NEAR_M: f32 = 10.0;
/// Distance (m) from which a shot gets the smallest penalty.
pub const PLAYER_HIT_DISTANCE_FAR_M: f32 = 80.0;
/// Distance multiplier at (and below) [`PLAYER_HIT_DISTANCE_NEAR_M`].
pub const PLAYER_HIT_DISTANCE_FACTOR_NEAR: f32 = 1.0;
/// Distance multiplier at (and beyond) [`PLAYER_HIT_DISTANCE_FAR_M`].
pub const PLAYER_HIT_DISTANCE_FACTOR_FAR: f32 = 0.75;
/// Context multiplier while the player is in a fight with hostile NPCs.
pub const PLAYER_HIT_IN_COMBAT_FACTOR: f32 = 0.8;

/// Attitude class of an attitude score.
pub const fn attitude_from_score(score: i32) -> Attitude {
    if score <= ATTITUDE_HOSTILE_MAX_SCORE {
        Attitude::Hostile
    } else if score >= ATTITUDE_FRIENDLY_MIN_SCORE {
        Attitude::Friendly
    } else {
        Attitude::Neutral
    }
}

/// Clamps an attitude score into [`ATTITUDE_MIN`]..=[`ATTITUDE_MAX`].
pub const fn clamp_score(score: i32) -> i32 {
    if score < ATTITUDE_MIN {
        ATTITUDE_MIN
    } else if score > ATTITUDE_MAX {
        ATTITUDE_MAX
    } else {
        score
    }
}

/// Distance multiplier of the player hit penalty: `1.0` up to 10 m, a linear
/// ramp down to `0.75` at 80 m, clamped outside. A non-finite distance
/// (including `NaN`) is treated as a point-blank shot (full penalty); an
/// infinite distance as the far limit.
pub fn distance_factor(distance_m: f32) -> f32 {
    if distance_m.is_nan() || distance_m <= PLAYER_HIT_DISTANCE_NEAR_M {
        return PLAYER_HIT_DISTANCE_FACTOR_NEAR;
    }
    if distance_m >= PLAYER_HIT_DISTANCE_FAR_M {
        return PLAYER_HIT_DISTANCE_FACTOR_FAR;
    }
    let t = (distance_m - PLAYER_HIT_DISTANCE_NEAR_M)
        / (PLAYER_HIT_DISTANCE_FAR_M - PLAYER_HIT_DISTANCE_NEAR_M);
    PLAYER_HIT_DISTANCE_FACTOR_NEAR
        + (PLAYER_HIT_DISTANCE_FACTOR_FAR - PLAYER_HIT_DISTANCE_FACTOR_NEAR) * t
}

/// Context multiplier of the player hit penalty (`0.8` inside a fight with
/// hostile NPCs, `1.0` otherwise).
pub const fn context_factor(in_combat: bool) -> f32 {
    if in_combat {
        PLAYER_HIT_IN_COMBAT_FACTOR
    } else {
        1.0
    }
}

/// Penalty (positive score points) of one player hit on an NPC.
///
/// The single formula for the friendly-fire attitude penalty: proportional to
/// the damage with a floor, scaled by the shot distance ([`distance_factor`])
/// and by the combat context ([`context_factor`]), rounded to whole score
/// points. Returns `0` when `damage` is not a finite positive number.
pub fn player_hit_penalty(damage: f32, distance_m: f32, in_combat: bool) -> i32 {
    if !damage.is_finite() || damage <= 0.0 {
        return 0;
    }
    let base = (damage * PLAYER_HIT_PENALTY_PER_DAMAGE).max(PLAYER_HIT_MIN_PENALTY);
    let raw = base * distance_factor(distance_m) * context_factor(in_combat);
    if !raw.is_finite() || raw <= 0.0 {
        return 0;
    }
    raw.round().min(i32::MAX as f32) as i32
}

/// Result of one player hit applied to an NPC attitude.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AttitudeOutcome {
    /// Attitude class before the hit.
    pub previous: Attitude,
    /// Attitude class after the hit.
    pub current: Attitude,
    /// `true` when this hit turned the NPC into an enemy of the player.
    pub became_hostile: bool,
    /// Numeric score before the hit.
    pub score_before: i32,
    /// Numeric score after the hit.
    pub score_after: i32,
    /// Penalty applied to the score (positive points).
    pub penalty: i32,
}

/// Attitude of one agent towards the player: a numeric score on the
/// [`ATTITUDE_MIN`]..=[`ATTITUDE_MAX`] scale. Default is `Neutral` (0).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AttitudeState {
    score: i32,
}

impl Default for AttitudeState {
    fn default() -> Self {
        Self::neutral()
    }
}

impl AttitudeState {
    /// Fresh neutral attitude ([`ATTITUDE_NEUTRAL_SCORE`]).
    pub const fn neutral() -> Self {
        Self {
            score: ATTITUDE_NEUTRAL_SCORE,
        }
    }

    /// Friendly attitude ([`ATTITUDE_FRIENDLY_SCORE`]).
    pub const fn friendly() -> Self {
        Self {
            score: ATTITUDE_FRIENDLY_SCORE,
        }
    }

    /// Hostile attitude ([`ATTITUDE_HOSTILE_SCORE`]).
    pub const fn hostile() -> Self {
        Self {
            score: ATTITUDE_HOSTILE_SCORE,
        }
    }

    /// State with an explicit score (clamped into the scale).
    pub const fn from_score(score: i32) -> Self {
        Self {
            score: clamp_score(score),
        }
    }

    /// State of an attitude class at its representative score.
    pub const fn from_attitude(attitude: Attitude) -> Self {
        match attitude {
            Attitude::Neutral => Self::neutral(),
            Attitude::Friendly => Self::friendly(),
            Attitude::Hostile => Self::hostile(),
        }
    }

    /// Numeric score (`ATTITUDE_MIN..=ATTITUDE_MAX`).
    pub const fn score(self) -> i32 {
        self.score
    }

    /// Attitude class of the current score.
    pub const fn attitude(self) -> Attitude {
        attitude_from_score(self.score)
    }

    /// `true` while the agent is hostile to the player.
    pub const fn is_hostile(self) -> bool {
        self.attitude().is_hostile()
    }

    /// Applies one player hit to the attitude and reports the transition.
    ///
    /// * the score drops by [`player_hit_penalty`] (never below
    ///   [`ATTITUDE_MIN`]) and never rises;
    /// * a `Neutral` agent turns `Hostile` at once: the score is pushed into
    ///   the hostile band whatever the penalty magnitude;
    /// * a `Friendly` agent only turns `Hostile` when the score crosses
    ///   [`ATTITUDE_HOSTILE_MAX_SCORE`];
    /// * an invalid (non-finite or non-positive) damage leaves the attitude
    ///   untouched (`penalty == 0`, `became_hostile == false`).
    pub fn apply_player_hit(
        &mut self,
        damage: f32,
        distance_m: f32,
        in_combat: bool,
    ) -> AttitudeOutcome {
        let previous = self.attitude();
        let score_before = self.score;
        let penalty = player_hit_penalty(damage, distance_m, in_combat);
        if penalty <= 0 {
            return AttitudeOutcome {
                previous,
                current: previous,
                became_hostile: false,
                score_before,
                score_after: score_before,
                penalty: 0,
            };
        }
        let mut next = score_before.saturating_sub(penalty);
        if previous == Attitude::Neutral && attitude_from_score(next) != Attitude::Hostile {
            // Owner decision: a neutral NPC turns hostile from the first hit.
            next = next.min(ATTITUDE_HOSTILE_MAX_SCORE);
        }
        self.score = clamp_score(next);
        let current = self.attitude();
        AttitudeOutcome {
            previous,
            current,
            became_hostile: previous != Attitude::Hostile && current == Attitude::Hostile,
            score_before,
            score_after: self.score,
            penalty,
        }
    }
}

/// One combatant as seen by the target-selection predicate.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Combatant {
    /// A simulated NPC: its synthetic combat team and its attitude towards the
    /// player.
    Agent {
        /// Synthetic team (`index & 1`).
        team: u8,
        /// Attitude towards the local player.
        attitude: Attitude,
    },
    /// The local player. `WorldSim` has no player entity yet: this variant is
    /// the hook the plan 72B weapon/fire path uses.
    Player,
}

/// Single hostility predicate of the AI target search (plans 72/S1, 70/B2).
///
/// * NPC vs NPC: hostile when the synthetic teams differ (no factions yet; the
///   attitude towards the player never makes two agents of one team enemies);
/// * NPC vs player and player vs NPC: hostile only when the NPC attitude is
///   [`Attitude::Hostile`] — a neutral or friendly NPC is never a target;
/// * player vs player: never.
///
/// Friendly fire does not change this: an ally that just hit this agent stays
/// non-targetable and is only recorded as `last_attacker`.
pub const fn is_hostile(observer: Combatant, other: Combatant) -> bool {
    match (observer, other) {
        (Combatant::Agent { team: a, .. }, Combatant::Agent { team: b, .. }) => a != b,
        (Combatant::Agent { attitude, .. }, Combatant::Player) => attitude.is_hostile(),
        (Combatant::Player, Combatant::Agent { attitude, .. }) => attitude.is_hostile(),
        (Combatant::Player, Combatant::Player) => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn thresholds_and_defaults_are_documented_values() {
        assert_eq!(AttitudeState::default(), AttitudeState::neutral());
        assert_eq!(AttitudeState::neutral().score(), 0);
        assert_eq!(AttitudeState::neutral().attitude(), Attitude::Neutral);
        assert_eq!(AttitudeState::friendly().attitude(), Attitude::Friendly);
        assert_eq!(AttitudeState::hostile().attitude(), Attitude::Hostile);
        assert!(AttitudeState::hostile().is_hostile());
        assert!(!AttitudeState::neutral().is_hostile());
        assert!(!AttitudeState::friendly().is_hostile());
        // Band boundaries.
        assert_eq!(attitude_from_score(ATTITUDE_HOSTILE_MAX_SCORE), Attitude::Hostile);
        assert_eq!(attitude_from_score(ATTITUDE_HOSTILE_MAX_SCORE + 1), Attitude::Neutral);
        assert_eq!(attitude_from_score(ATTITUDE_FRIENDLY_MIN_SCORE - 1), Attitude::Neutral);
        assert_eq!(attitude_from_score(ATTITUDE_FRIENDLY_MIN_SCORE), Attitude::Friendly);
        // Clamping.
        assert_eq!(AttitudeState::from_score(-1000).score(), ATTITUDE_MIN);
        assert_eq!(AttitudeState::from_score(1000).score(), ATTITUDE_MAX);
        assert_eq!(Attitude::Hostile.as_str(), "hostile");
    }

    #[test]
    fn neutral_npc_turns_hostile_from_the_first_player_hit() {
        let mut st = AttitudeState::neutral();
        let out = st.apply_player_hit(15.0, 10.0, false);
        assert_eq!(out.previous, Attitude::Neutral);
        assert_eq!(out.current, Attitude::Hostile);
        assert!(out.became_hostile);
        assert_eq!(out.penalty, 30);
        assert_eq!(out.score_before, 0);
        assert_eq!(out.score_after, ATTITUDE_HOSTILE_MAX_SCORE);
        assert!(st.is_hostile());
        // Even the weakest possible hit turns a neutral NPC hostile.
        let mut st = AttitudeState::neutral();
        let out = st.apply_player_hit(1.0, 200.0, true);
        assert_eq!(out.current, Attitude::Hostile);
        assert!(out.became_hostile);
        assert!(st.is_hostile());
        // A second hit keeps it hostile and still reports no new transition.
        let out = st.apply_player_hit(15.0, 10.0, false);
        assert_eq!(out.previous, Attitude::Hostile);
        assert_eq!(out.current, Attitude::Hostile);
        assert!(!out.became_hostile);
        assert!(out.score_after < ATTITUDE_HOSTILE_MAX_SCORE);
    }

    #[test]
    fn friendly_npc_needs_several_hits_to_become_hostile() {
        let mut st = AttitudeState::friendly();
        assert_eq!(st.score(), ATTITUDE_FRIENDLY_SCORE);
        // One normal hit (15 damage) costs 30 points: still friendly.
        let first = st.apply_player_hit(15.0, 10.0, false);
        assert_eq!(first.previous, Attitude::Friendly);
        assert_eq!(first.current, Attitude::Friendly);
        assert!(!first.became_hostile);
        assert_eq!(first.score_after, 50);
        // Second hit drops it out of the friendly band, not yet hostile.
        let second = st.apply_player_hit(15.0, 10.0, false);
        assert_eq!(second.previous, Attitude::Friendly);
        assert_eq!(second.current, Attitude::Neutral);
        assert!(!second.became_hostile);
        assert_eq!(second.score_after, 20);
        // Third hit: the neutral-hit rule makes it hostile.
        let third = st.apply_player_hit(15.0, 10.0, false);
        assert_eq!(third.previous, Attitude::Neutral);
        assert_eq!(third.current, Attitude::Hostile);
        assert!(third.became_hostile);
        assert!(third.score_after <= ATTITUDE_HOSTILE_MAX_SCORE);
        assert!(st.is_hostile());

        // Small hits accumulate monotonically and take longer.
        let mut st = AttitudeState::friendly();
        let mut hits = 0;
        while !st.is_hostile() {
            st.apply_player_hit(2.0, 10.0, false);
            hits += 1;
            assert!(hits <= 32, "small hits must eventually turn the NPC hostile");
        }
        assert!(hits > 3, "a small hit is not enough: {hits} hits");

        // A single heavy hit may drive a friendly NPC straight to hostile.
        let mut st = AttitudeState::friendly();
        let out = st.apply_player_hit(100.0, 10.0, false);
        assert_eq!(out.previous, Attitude::Friendly);
        assert_eq!(out.current, Attitude::Hostile);
        assert!(out.became_hostile);
        assert_eq!(out.score_after, ATTITUDE_MIN);
    }

    #[test]
    fn penalty_monotonically_shrinks_with_distance() {
        // Distance factor: full up to 10 m, 0.75 from 80 m, linear between.
        assert_eq!(distance_factor(0.0), PLAYER_HIT_DISTANCE_FACTOR_NEAR);
        assert_eq!(distance_factor(10.0), 1.0);
        assert!((distance_factor(45.0) - 0.875).abs() < 1e-6);
        assert_eq!(distance_factor(80.0), PLAYER_HIT_DISTANCE_FACTOR_FAR);
        assert_eq!(distance_factor(500.0), PLAYER_HIT_DISTANCE_FACTOR_FAR);
        assert_eq!(distance_factor(f32::INFINITY), PLAYER_HIT_DISTANCE_FACTOR_FAR);
        assert_eq!(distance_factor(f32::NAN), PLAYER_HIT_DISTANCE_FACTOR_NEAR);
        let mut prev = distance_factor(0.0);
        for step in 1..=100 {
            let f = distance_factor(step as f32);
            assert!(f <= prev, "distance factor must not grow at {step} m");
            prev = f;
        }
        // Penalty with an exact base (20 damage -> 40 points).
        assert_eq!(player_hit_penalty(20.0, 5.0, false), 40);
        assert_eq!(player_hit_penalty(20.0, 10.0, false), 40);
        assert_eq!(player_hit_penalty(20.0, 45.0, false), 35);
        assert_eq!(player_hit_penalty(20.0, 80.0, false), 30);
        assert_eq!(player_hit_penalty(20.0, 400.0, false), 30);
        let mut prev = player_hit_penalty(20.0, 0.0, false);
        for step in 1..=120 {
            let p = player_hit_penalty(20.0, step as f32, false);
            assert!(p <= prev, "penalty must not grow with distance at {step} m");
            prev = p;
        }
        // And a long shot is strictly cheaper than a close one.
        assert!(player_hit_penalty(20.0, 80.0, false) < player_hit_penalty(20.0, 10.0, false));
    }

    #[test]
    fn combat_penalty_is_80_percent_of_the_out_of_combat_penalty() {
        for (damage, distance) in [(20.0f32, 10.0f32), (20.0, 45.0), (15.0, 10.0), (15.0, 80.0), (50.0, 30.0)] {
            let calm = player_hit_penalty(damage, distance, false);
            let fight = player_hit_penalty(damage, distance, true);
            let expected = ((calm as f32) * PLAYER_HIT_IN_COMBAT_FACTOR).round() as i32;
            assert!(
                (fight - expected).abs() <= 1,
                "damage {damage} at {distance} m: calm {calm} fight {fight}"
            );
            assert!(fight <= calm);
        }
        // Exact case: 40 -> 32.
        assert_eq!(player_hit_penalty(20.0, 10.0, false), 40);
        assert_eq!(player_hit_penalty(20.0, 10.0, true), 32);
        assert_eq!(context_factor(true), 0.8);
        assert_eq!(context_factor(false), 1.0);
        // A 15-damage hit turns the friendly NPC hostile on the third hit in
        // both contexts (80 -> 50 -> 20 -> Hostile vs 80 -> 56 -> 32 -> Hostile).
        let mut calm = AttitudeState::friendly();
        let mut fight = AttitudeState::friendly();
        let mut calm_hits = 0;
        while !calm.is_hostile() {
            calm.apply_player_hit(15.0, 10.0, false);
            calm_hits += 1;
        }
        let mut fight_hits = 0;
        while !fight.is_hostile() {
            fight.apply_player_hit(15.0, 10.0, true);
            fight_hits += 1;
        }
        assert_eq!(calm_hits, 3);
        assert_eq!(fight_hits, 3);
        // At a medium damage the 80 % discount costs one more hit: 12 damage
        // costs 24 points out of combat (3 hits) and 19 points in combat (4).
        let mut calm = AttitudeState::friendly();
        let mut fight = AttitudeState::friendly();
        let mut calm_hits = 0;
        while !calm.is_hostile() {
            calm.apply_player_hit(12.0, 10.0, false);
            calm_hits += 1;
        }
        let mut fight_hits = 0;
        while !fight.is_hostile() {
            fight.apply_player_hit(12.0, 10.0, true);
            fight_hits += 1;
        }
        assert_eq!(calm_hits, 3);
        assert_eq!(fight_hits, 4);
    }

    #[test]
    fn invalid_damage_and_hostile_stickiness() {
        for damage in [0.0, -5.0, f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
            let mut st = AttitudeState::neutral();
            let before = st;
            let out = st.apply_player_hit(damage, 10.0, false);
            assert_eq!(st, before, "damage {damage} must not change the attitude");
            assert_eq!(out.penalty, 0);
            assert!(!out.became_hostile);
            assert_eq!(out.previous, out.current);
        }
        // A hostile NPC never recovers: the score only moves down, clamped.
        let mut st = AttitudeState::hostile();
        let out = st.apply_player_hit(1.0, 10.0, true);
        assert_eq!(out.previous, Attitude::Hostile);
        assert_eq!(out.current, Attitude::Hostile);
        assert!(!out.became_hostile);
        // 1 damage in combat: base 10 (floor) * 0.8 = 8 points.
        assert_eq!(out.penalty, 8);
        assert_eq!(out.score_after, ATTITUDE_HOSTILE_MAX_SCORE - 8);
        let out = st.apply_player_hit(1000.0, 10.0, false);
        assert_eq!(out.score_after, ATTITUDE_MIN);
        assert!(st.is_hostile());
    }

    #[test]
    fn hostility_predicate_covers_agents_and_player() {
        let neutral = Combatant::Agent {
            team: 0,
            attitude: Attitude::Neutral,
        };
        let friendly = Combatant::Agent {
            team: 0,
            attitude: Attitude::Friendly,
        };
        let hostile = Combatant::Agent {
            team: 1,
            attitude: Attitude::Hostile,
        };
        let enemy = Combatant::Agent {
            team: 1,
            attitude: Attitude::Neutral,
        };
        // NPC vs NPC: team only, the attitude towards the player does not matter.
        assert!(!is_hostile(neutral, friendly));
        // Same-team agents stay non-hostile whatever their attitude towards the
        // player: the attitude only decides the player pair.
        assert!(is_hostile(friendly, enemy));
        assert!(is_hostile(neutral, enemy));
        assert!(is_hostile(enemy, neutral));
        assert!(!is_hostile(hostile, enemy));
        // NPC vs player: only Hostile.
        assert!(is_hostile(hostile, Combatant::Player));
        assert!(!is_hostile(neutral, Combatant::Player));
        assert!(!is_hostile(friendly, Combatant::Player));
        // Player vs NPC: only Hostile.
        assert!(is_hostile(Combatant::Player, hostile));
        assert!(!is_hostile(Combatant::Player, neutral));
        assert!(!is_hostile(Combatant::Player, friendly));
        // Player vs player: never.
        assert!(!is_hostile(Combatant::Player, Combatant::Player));
    }
}
