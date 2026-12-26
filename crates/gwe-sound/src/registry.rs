//! Sound bank, sound rule and music-state registries (plan 45 §4.12, API-2a).
//!
//! The crate's [`SoundBank`] / [`SoundDirector`] APIs are untouched; this
//! module adds owner-tagged [`gwe_registry::Registry`] tables over the data
//! they are built from:
//!
//! * [`SoundRegistries::builtin`] registers the four built-in sound bank
//!   entries (`footstep_a`, `footstep_b`, `shot`, `ambient`) with their
//!   candidate file lists and the volume/priority values of
//!   [`DirectorConfig::default`] and the `PRIORITY_*` constants.
//! * Sound rules map a game event to the bank roles that play it (`footstep`,
//!   `shot`, `ambient`), and the music-state registry describes the built-in
//!   states (`silent`, `ambient`).
//! * [`bank_entry_value`] projects a bank entry to a patchable
//!   [`gwe_registry::Value`] map for `PatchLayer` data patches.
//!
//! Wiring `gwe.audio.*` onto these registries (and moving `gwe-app`'s role
//! table here) is API-2b.

use gwe_registry::{
    Ctx, HubError, Owner, Registry, RegistryError, RegistryHub, RegistryRef, RegisterOutcome,
    Value,
};

use crate::{
    DirectorConfig, PRIORITY_AMBIENT, PRIORITY_SHOT, PRIORITY_STEP,
};

/// Builtin provider id of the built-in audio data.
pub const BUILTIN_PROVIDER: &str = "gwe-sound";

/// One logical sound bank entry: the role name and its candidate files
/// (relative to the game root, first existing file wins).
#[derive(Clone, Debug, PartialEq)]
pub struct SoundEntry {
    /// Logical role (`footstep_a`, `shot`, `ambient`, ...).
    pub name: String,
    /// Candidate files relative to the game root, in priority order.
    pub candidates: Vec<String>,
    /// Volume multiplier used by the director.
    pub volume: f32,
    /// Voice priority (higher wins the voice budget).
    pub priority: i32,
}

/// One sound rule: a game event mapped to the bank roles that play it.
#[derive(Clone, Debug, PartialEq)]
pub struct SoundRule {
    /// Event name (`footstep`, `shot`, `ambient`, `ui`, ...).
    pub event: String,
    /// Bank role names played for the event (cycled round-robin for
    /// multi-role rules such as footsteps).
    pub roles: Vec<String>,
    /// Voice priority passed to the engine.
    pub priority: i32,
    /// Volume multiplier.
    pub volume: f32,
}

/// One music state: which ambient/loop role provides the background.
#[derive(Clone, Debug, PartialEq)]
pub struct MusicStateDef {
    /// State name (`silent`, `ambient`, ...).
    pub name: String,
    /// Looping bank role, `None` for silence.
    pub role: Option<String>,
    /// Looping flag of the role voice.
    pub looped: bool,
    /// Voice priority of the looping voice.
    pub priority: i32,
}

/// Built-in bank entry roles with their candidate files (mirrors the role
/// table the application feeds into [`crate::SoundBank`]).
const BUILTIN_BANKS: &[(&str, &[&str])] = &[
    (
        "footstep_a",
        &[
            "gamedata/sounds/material/human/step/asphalt1.ogg",
            "gamedata/sounds/help_4.ogg",
        ],
    ),
    (
        "footstep_b",
        &[
            "gamedata/sounds/material/human/step/asphalt2.ogg",
            "gamedata/sounds/help_6.ogg",
        ],
    ),
    (
        "shot",
        &[
            "gamedata/sounds/weapons/ak/ak_shoot1.ogg",
            "gamedata/sounds/weapons/ak/ak_shoot.ogg",
        ],
    ),
    (
        "ambient",
        &[
            "gamedata/sounds/ambient/background/marsh_bkg_1.ogg",
            "gamedata/sounds/intro_music_1.ogg",
        ],
    ),
];

/// Sound bank, sound rule and music-state registries (plan 45 §4.12).
#[derive(Clone, Debug)]
pub struct SoundRegistries {
    banks: Registry<String, SoundEntry>,
    rules: Registry<String, SoundRule>,
    states: Registry<String, MusicStateDef>,
}

impl Default for SoundRegistries {
    fn default() -> Self {
        Self::empty()
    }
}

impl SoundRegistries {
    /// Empty registries.
    pub fn empty() -> Self {
        Self {
            banks: Registry::new("sound_banks"),
            rules: Registry::new("sound_rules"),
            states: Registry::new("music_states"),
        }
    }

    /// Registries pre-populated with the built-in bank entries, sound rules
    /// and music states (dogfooding: builtins use the same `register_ordered`
    /// path as addons and take their volumes/priorities from
    /// [`DirectorConfig::default`] and the `PRIORITY_*` constants).
    pub fn builtin() -> Self {
        let mut out = Self::empty();
        let mut ctx = Ctx::builtin(BUILTIN_PROVIDER);
        let cfg = DirectorConfig::default();
        // Bank entries (order of the role table).
        for (index, (name, candidates)) in BUILTIN_BANKS.iter().enumerate() {
            let (volume, priority) = match *name {
                "footstep_a" | "footstep_b" => (cfg.step_volume, PRIORITY_STEP),
                "shot" => (cfg.shot_volume, PRIORITY_SHOT),
                "ambient" => (cfg.ambient_volume, PRIORITY_AMBIENT),
                _ => (1.0, PRIORITY_AMBIENT),
            };
            let entry = SoundEntry {
                name: (*name).to_string(),
                candidates: candidates.iter().map(|c| (*c).to_string()).collect(),
                volume,
                priority,
            };
            let _ = out.banks.register_ordered(
                (*name).to_string(),
                entry,
                index as i32,
                &mut ctx,
            );
        }
        // Sound rules.
        let rules = [
            (
                "footstep",
                vec![
                    cfg.footstep_names
                        .first()
                        .cloned()
                        .unwrap_or_else(|| "footstep_a".to_string()),
                    cfg.footstep_names
                        .get(1)
                        .cloned()
                        .unwrap_or_else(|| "footstep_b".to_string()),
                ],
                PRIORITY_STEP,
                cfg.step_volume,
            ),
            (
                "shot",
                vec![cfg.shot_name.clone()],
                PRIORITY_SHOT,
                cfg.shot_volume,
            ),
            (
                "ambient",
                vec![cfg.ambient_name.clone()],
                PRIORITY_AMBIENT,
                cfg.ambient_volume,
            ),
        ];
        for (index, (event, roles, priority, volume)) in rules.into_iter().enumerate() {
            let _ = out.rules.register_ordered(
                event.to_string(),
                SoundRule {
                    event: event.to_string(),
                    roles,
                    priority,
                    volume,
                },
                index as i32,
                &mut ctx,
            );
        }
        // Music states.
        let states = [
            MusicStateDef {
                name: "silent".to_string(),
                role: None,
                looped: false,
                priority: PRIORITY_AMBIENT,
            },
            MusicStateDef {
                name: "ambient".to_string(),
                role: Some(cfg.ambient_name.clone()),
                looped: true,
                priority: PRIORITY_AMBIENT,
            },
        ];
        for (index, state) in states.into_iter().enumerate() {
            let _ = out
                .states
                .register_ordered(state.name.clone(), state, index as i32, &mut ctx);
        }
        out
    }

    /// Register (or override) one sound bank entry.
    pub fn register_bank(
        &mut self,
        entry: SoundEntry,
        ctx: &mut Ctx,
    ) -> Result<RegisterOutcome, RegistryError> {
        let key = entry.name.to_ascii_lowercase();
        self.banks.register(key, entry, ctx)
    }

    /// Register (or override) one sound rule.
    pub fn register_rule(
        &mut self,
        rule: SoundRule,
        ctx: &mut Ctx,
    ) -> Result<RegisterOutcome, RegistryError> {
        let key = rule.event.to_ascii_lowercase();
        self.rules.register(key, rule, ctx)
    }

    /// Register (or override) one music state.
    pub fn register_state(
        &mut self,
        state: MusicStateDef,
        ctx: &mut Ctx,
    ) -> Result<RegisterOutcome, RegistryError> {
        let key = state.name.to_ascii_lowercase();
        self.states.register(key, state, ctx)
    }

    /// Bank entry by role (ASCII case-insensitive).
    pub fn bank(&self, role: &str) -> Option<&SoundEntry> {
        self.banks.get(&role.to_ascii_lowercase())
    }

    /// Candidate files of a bank role.
    pub fn candidates_for(&self, role: &str) -> Option<&[String]> {
        self.bank(role).map(|entry| entry.candidates.as_slice())
    }

    /// Sound rule by event name (ASCII case-insensitive).
    pub fn rule(&self, event: &str) -> Option<&SoundRule> {
        self.rules.get(&event.to_ascii_lowercase())
    }

    /// Music state by name (ASCII case-insensitive).
    pub fn state(&self, name: &str) -> Option<&MusicStateDef> {
        self.states.get(&name.to_ascii_lowercase())
    }

    /// Number of registered bank entries.
    pub fn len(&self) -> usize {
        self.banks.len()
    }

    /// True when no bank entry is registered.
    pub fn is_empty(&self) -> bool {
        self.banks.is_empty()
    }

    /// Number of registered sound rules.
    pub fn rule_count(&self) -> usize {
        self.rules.len()
    }

    /// Number of registered music states.
    pub fn state_count(&self) -> usize {
        self.states.len()
    }

    /// Underlying bank registry.
    pub fn banks(&self) -> &Registry<String, SoundEntry> {
        &self.banks
    }

    /// Mutable access to the bank registry.
    pub fn banks_mut(&mut self) -> &mut Registry<String, SoundEntry> {
        &mut self.banks
    }

    /// Underlying rule registry.
    pub fn rules(&self) -> &Registry<String, SoundRule> {
        &self.rules
    }

    /// Mutable access to the rule registry.
    pub fn rules_mut(&mut self) -> &mut Registry<String, SoundRule> {
        &mut self.rules
    }

    /// Underlying music-state registry.
    pub fn states(&self) -> &Registry<String, MusicStateDef> {
        &self.states
    }

    /// Mutable access to the music-state registry.
    pub fn states_mut(&mut self) -> &mut Registry<String, MusicStateDef> {
        &mut self.states
    }

    /// Owner of a bank entry, if registered.
    pub fn owner_of(&self, role: &str) -> Option<&Owner> {
        self.banks
            .get_entry(&role.to_ascii_lowercase())
            .map(|entry| &entry.owner)
    }

    /// Remove every bank entry/rule/state owned by `owner`. Returns
    /// `(banks, rules, states)`.
    pub fn remove_owner(&mut self, owner: &Owner) -> (usize, usize, usize) {
        (
            self.banks.remove_owner(owner),
            self.rules.remove_owner(owner),
            self.states.remove_owner(owner),
        )
    }

    /// Move the registries into a shared [`RegistryHub`] as `gwe-sound`.
    pub fn into_hub(self, hub: &RegistryHub) -> Result<RegistryRef<Self>, HubError> {
        hub.insert("gwe-sound.registries", self)
    }
}

/// Project a sound bank entry to a patchable [`Value`] map (`name`,
/// `volume`, `priority`, `candidates`).
pub fn bank_entry_value(entry: &SoundEntry) -> Value {
    Value::map([
        ("name", Value::Str(entry.name.clone())),
        ("volume", Value::Float(f64::from(entry.volume))),
        ("priority", Value::Int(i64::from(entry.priority))),
        (
            "candidates",
            Value::List(
                entry
                    .candidates
                    .iter()
                    .cloned()
                    .map(Value::Str)
                    .collect(),
            ),
        ),
    ])
}

#[cfg(test)]
mod tests {
    use gwe_registry::{
        AddonId, ConflictPolicy, Ctx, Owner, PatchLayer, PatchOp, PatchTarget, Scope, Value,
    };

    use super::*;

    fn addon() -> AddonId {
        AddonId::parse("test_addon").unwrap()
    }

    #[test]
    fn builtins_cover_four_banks_three_rules_and_two_music_states() {
        let reg = SoundRegistries::builtin();
        let cfg = DirectorConfig::default();
        assert_eq!(reg.len(), 4);
        assert_eq!(reg.rule_count(), 3);
        assert_eq!(reg.state_count(), 2);
        assert_eq!(reg.bank("footstep_a").unwrap().name, "footstep_a");
        assert_eq!(reg.bank("STEP_A"), None);
        assert_eq!(reg.bank("shot").unwrap().volume, cfg.shot_volume);
        assert_eq!(reg.bank("shot").unwrap().priority, PRIORITY_SHOT);
        assert_eq!(reg.bank("ambient").unwrap().volume, cfg.ambient_volume);
        assert_eq!(reg.bank("ambient").unwrap().priority, PRIORITY_AMBIENT);
        assert_eq!(reg.bank("footstep_b").unwrap().priority, PRIORITY_STEP);
        assert_eq!(reg.bank("footstep_a").unwrap().volume, cfg.step_volume);
        let candidates = reg.candidates_for("footstep_a").unwrap();
        assert_eq!(candidates.len(), 2);
        assert_eq!(
            candidates[0],
            "gamedata/sounds/material/human/step/asphalt1.ogg"
        );
        assert!(reg.candidates_for("nope").is_none());
        assert_eq!(
            reg.owner_of("shot"),
            Some(&Owner::builtin(BUILTIN_PROVIDER))
        );
        assert!(reg.banks().conflicts().is_empty());
        // Rules reference registered bank roles and carry director priorities.
        for (event, entry) in reg.rules().iter() {
            let rule = &entry.value;
            assert_eq!(event.as_str(), rule.event.as_str());
            assert!(!rule.roles.is_empty());
            for role in &rule.roles {
                assert!(reg.bank(role).is_some(), "rule {event} role {role} not in banks");
            }
        }
        let footstep = reg.rule("footstep").unwrap();
        assert_eq!(footstep.roles, vec!["footstep_a", "footstep_b"]);
        assert_eq!(footstep.priority, PRIORITY_STEP);
        assert_eq!(reg.rule("shot").unwrap().roles, vec!["shot"]);
        assert_eq!(reg.rule("AMBient").unwrap().volume, cfg.ambient_volume);
        assert!(reg.rule("explosion").is_none());
        // Music states.
        assert!(reg.state("silent").unwrap().role.is_none());
        assert!(!reg.state("silent").unwrap().looped);
        let ambient = reg.state("ambient").unwrap();
        assert_eq!(ambient.role.as_deref(), Some("ambient"));
        assert!(ambient.looped);
        assert_eq!(ambient.priority, PRIORITY_AMBIENT);
        assert!(reg.state("combat").is_none());
    }

    #[test]
    fn addon_bank_rule_state_added_and_removed_via_scope() {
        let mut reg = SoundRegistries::builtin();
        let mut ctx = Ctx::addon(addon());
        let before = (reg.len(), reg.rule_count(), reg.state_count());
        assert_eq!(
            reg.register_bank(
                SoundEntry {
                    name: "mod_shot".into(),
                    candidates: vec!["gamedata/sounds/mod/shot.ogg".into()],
                    volume: 0.5,
                    priority: 5,
                },
                &mut ctx,
            )
            .unwrap(),
            RegisterOutcome::Inserted
        );
        assert_eq!(
            reg.register_rule(
                SoundRule {
                    event: "explosion".into(),
                    roles: vec!["mod_shot".into()],
                    priority: 5,
                    volume: 0.5,
                },
                &mut ctx,
            )
            .unwrap(),
            RegisterOutcome::Inserted
        );
        assert_eq!(
            reg.register_state(
                MusicStateDef {
                    name: "combat".into(),
                    role: None,
                    looped: false,
                    priority: 2,
                },
                &mut ctx,
            )
            .unwrap(),
            RegisterOutcome::Inserted
        );
        assert_eq!(
            (reg.len(), reg.rule_count(), reg.state_count()),
            (before.0 + 1, before.1 + 1, before.2 + 1)
        );
        assert!(reg.rule("explosion").is_some());
        let scope = Scope::new(Owner::addon(addon()));
        assert_eq!(reg.remove_owner(scope.owner()), (1, 1, 1));
        assert_eq!(
            (reg.len(), reg.rule_count(), reg.state_count()),
            before
        );
        assert!(reg.bank("mod_shot").is_none());
        assert!(reg.bank("shot").is_some(), "builtins stay");
    }

    #[test]
    fn conflict_policies_on_override_and_deny() {
        let mut reg = SoundRegistries::builtin();
        let mut ctx = Ctx::addon(addon());
        let mut copy = reg.bank("shot").unwrap().clone();
        copy.volume = 0.9;
        assert_eq!(
            reg.register_bank(copy.clone(), &mut ctx).unwrap(),
            RegisterOutcome::ReplacedConflict
        );
        assert_eq!(reg.bank("shot").unwrap().volume, 0.9);
        assert_eq!(reg.banks().conflicts().len(), 1);
        assert_eq!(reg.owner_of("shot"), Some(&Owner::addon(addon())));
        assert_eq!(
            reg.register_bank(copy.clone(), &mut ctx).unwrap(),
            RegisterOutcome::ReplacedSameOwner
        );
        assert_eq!(reg.banks().conflicts().len(), 1);
        reg.banks_mut().set_policy(ConflictPolicy::Deny);
        let err = reg
            .register_bank(copy, &mut Ctx::addon(AddonId::parse("other").unwrap()))
            .unwrap_err();
        assert!(matches!(err, RegistryError::Duplicate { .. }), "{err}");
    }

    #[test]
    fn patch_layer_applies_and_rolls_back_a_bank_entry() {
        let reg = SoundRegistries::builtin();
        let entry = reg.bank("shot").unwrap();
        let mut value = bank_entry_value(entry);
        assert_eq!(value.get("name").and_then(Value::as_str), Some("shot"));
        let mut layer = PatchLayer::new();
        let mut ctx = Ctx::addon(addon());
        layer.push_with_ctx(
            PatchTarget::field("sound_banks", "shot", "volume"),
            PatchOp::Set(Value::Float(0.75)),
            &mut ctx,
        );
        layer.push_with_ctx(
            PatchTarget::field("sound_banks", "shot", "candidates"),
            PatchOp::Append(Value::Str("gamedata/sounds/mod/shot.ogg".into())),
            &mut ctx,
        );
        let report = layer
            .apply_record("sound_banks", "shot", &mut value, &|_| true)
            .unwrap();
        assert_eq!(report.applied, 2);
        assert_eq!(value.get("volume").and_then(Value::as_f64), Some(0.75));
        assert_eq!(
            value.get("candidates").and_then(Value::as_list).map(Vec::len),
            Some(3)
        );
        let before = value.clone();
        let mut bad = PatchLayer::new();
        bad.push_with_ctx(
            PatchTarget::field("sound_banks", "shot", "volume"),
            PatchOp::Set(Value::Float(0.1)),
            &mut ctx,
        );
        bad.push_with_ctx(
            PatchTarget::field("sound_banks", "shot", "volume"),
            PatchOp::Append(Value::Int(1)),
            &mut ctx,
        );
        assert!(bad
            .apply_record("sound_banks", "shot", &mut value, &|_| true)
            .is_err());
        assert_eq!(value, before, "rollback");
    }

    #[test]
    fn sound_registries_are_send_sync_and_fit_the_hub() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<SoundRegistries>();
        let hub = RegistryHub::new();
        let handle = SoundRegistries::builtin().into_hub(&hub).unwrap();
        assert_eq!(handle.name(), "gwe-sound.registries");
        assert_eq!(handle.read().len(), 4);
        assert!(hub.contains::<SoundRegistries>());
    }
}
