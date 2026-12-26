//! Audio voice-budget, source, reverb-zone and subtitle registries
//! (plan 45 §4.12; stage API-2b).
//!
//! The [`Mixer`](crate::Mixer)/[`VoiceBank`](crate::VoiceBank)/[`AudioEngine`](crate::AudioEngine)
//! contract is untouched; this module adds owner-tagged
//! [`gwe_registry::Registry`] tables that describe the higher-level audio
//! configuration the game layer and addons will drive:
//!
//! * Voice budgets per category ([`VoiceLimitDef`]) — the only built-in
//!   entry is `default` with the mixer budget
//!   (`MixerConfig::default().max_voices` = 32, the same as
//!   `NullConfig::default().max_voices`); the contract has no per-category
//!   constants yet, so categories are declared here for the integration step.
//! * Positional/attached sound sources ([`AudioSourceDef`]): id, voice
//!   category, looping, spatial flag, object/socket attachment descriptors,
//!   [`Attenuation`]. No built-in sources: the contract plays per-voice
//!   [`VoiceDesc`](crate::VoiceDesc) values, not named sources.
//! * Reverb zones ([`ReverbZoneDef`]): `preset`, inner/outer radius, priority;
//!   the built-in `default` zone is the neutral `none` preset with zero radii.
//!   The contract has no reverb parameters yet.
//! * Subtitles ([`SubtitleDef`]): a record carries a localization key
//!   (`text_key`), never literal text (project rule); no built-in subtitles
//!   exist.
//!
//! `gwe-sound` already owns the sound bank, sound rules and music states
//! (`SoundRegistries`); those are deliberately not duplicated here.
//!
//! Every record projects to a patchable [`Value`] map (`*_value`) for
//! `PatchLayer` data patches with rollback.

use gwe_registry::{
    Ctx, HubError, Owner, Registry, RegistryError, RegistryHub, RegistryRef, RegisterOutcome,
    Value,
};

use crate::{Attenuation, MixerConfig};

/// Builtin provider id of the built-in audio descriptors.
pub const BUILTIN_PROVIDER: &str = "gwe-audio";

/// One voice-budget descriptor: a voice category with its budget, base
/// priority and steal policy.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VoiceLimitDef {
    /// Lower-case category name (`default`, `ui`, `ambient`, ...).
    pub category: String,
    /// Maximum simultaneous voices of the category (`0` rejects every voice,
    /// matching [`MixerConfig::max_voices`]).
    pub max_voices: usize,
    /// Base voice priority of the category (higher wins when voices are
    /// stolen, see [`VoiceDesc::priority`](crate::VoiceDesc::priority)).
    pub priority: i32,
    /// `true` when voices of the category may be stolen by higher-priority
    /// voices.
    pub steal: bool,
}

/// One positional/attached audio source descriptor.
#[derive(Clone, Debug, PartialEq)]
pub struct AudioSourceDef {
    /// Lower-case source id.
    pub id: String,
    /// Voice category; must reference a [`VoiceLimitDef`].
    pub category: String,
    /// `true` when the source loops until stopped.
    pub looping: bool,
    /// `true` for a spatial (attenuated and panned) source.
    pub spatial: bool,
    /// Attachment object descriptor (for example `npc`, `weapon`), if the
    /// source follows an object.
    pub object: Option<String>,
    /// Attachment socket/bone name; requires `object`.
    pub socket: Option<String>,
    /// Linear volume multiplier (`1.0` = source level).
    pub volume: f32,
    /// Voice priority passed to the mixer.
    pub priority: i32,
    /// Distance attenuation of a spatial source.
    pub attenuation: Attenuation,
}

/// One reverb zone descriptor.
#[derive(Clone, Debug, PartialEq)]
pub struct ReverbZoneDef {
    /// Lower-case zone id.
    pub id: String,
    /// Reverb preset id (`none` for the neutral zone).
    pub preset: String,
    /// Distance within which the preset is fully applied.
    pub inner_radius: f32,
    /// Distance beyond which the preset is inaudible
    /// (`outer_radius >= inner_radius`).
    pub outer_radius: f32,
    /// Zone priority when zones overlap (higher wins).
    pub priority: i32,
}

/// One subtitle (voice line) descriptor.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SubtitleDef {
    /// Lower-case subtitle id.
    pub id: String,
    /// Localization key of the subtitle text (never literal text).
    pub text_key: String,
    /// Display duration in milliseconds (`> 0`).
    pub duration_ms: u32,
    /// Display priority when several subtitles are active (higher wins).
    pub priority: i32,
}

/// Counts of one [`AudioRegistries`] set.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AudioRegistryCounts {
    /// Registered voice-budget categories.
    pub voice_limits: usize,
    /// Registered audio sources.
    pub sources: usize,
    /// Registered reverb zones.
    pub reverb_zones: usize,
    /// Registered subtitles.
    pub subtitles: usize,
}

/// Owner-tagged audio registries (plan 45 §4.12).
#[derive(Clone, Debug)]
pub struct AudioRegistries {
    voice_limits: Registry<String, VoiceLimitDef>,
    sources: Registry<String, AudioSourceDef>,
    reverb_zones: Registry<String, ReverbZoneDef>,
    subtitles: Registry<String, SubtitleDef>,
}

impl Default for AudioRegistries {
    fn default() -> Self {
        Self::empty()
    }
}

impl AudioRegistries {
    /// Empty registries.
    pub fn empty() -> Self {
        Self {
            voice_limits: Registry::new("audio_voice_limits"),
            sources: Registry::new("audio_sources"),
            reverb_zones: Registry::new("audio_reverb_zones"),
            subtitles: Registry::new("audio_subtitles"),
        }
    }

    /// Registries pre-populated with the `default` voice budget (the
    /// [`MixerConfig::default`] budget of 32 voices) and the neutral `default`
    /// reverb zone (`none` preset). Builtins go through the same
    /// `register_ordered` path as addons and are owned by
    /// `Ctx::builtin("gwe-audio")`.
    pub fn builtin() -> Self {
        let mut out = Self::empty();
        let mut ctx = Ctx::builtin(BUILTIN_PROVIDER);
        let budget = VoiceLimitDef {
            category: "default".to_string(),
            max_voices: MixerConfig::default().max_voices,
            priority: 0,
            steal: true,
        };
        let _ = out.voice_limits.register_ordered(
            budget.category.clone(),
            budget,
            0,
            &mut ctx,
        );
        let zone = ReverbZoneDef {
            id: "default".to_string(),
            preset: "none".to_string(),
            inner_radius: 0.0,
            outer_radius: 0.0,
            priority: 0,
        };
        let _ = out
            .reverb_zones
            .register_ordered(zone.id.clone(), zone, 0, &mut ctx);
        out
    }

    /// Register (or override) one voice-budget category.
    pub fn register_voice_limit(
        &mut self,
        def: VoiceLimitDef,
        ctx: &mut Ctx,
    ) -> Result<RegisterOutcome, RegistryError> {
        let key = def.category.to_ascii_lowercase();
        self.voice_limits.register(key, def, ctx)
    }

    /// Register (or override) one audio source.
    pub fn register_source(
        &mut self,
        def: AudioSourceDef,
        ctx: &mut Ctx,
    ) -> Result<RegisterOutcome, RegistryError> {
        let key = def.id.to_ascii_lowercase();
        self.sources.register(key, def, ctx)
    }

    /// Register (or override) one reverb zone.
    pub fn register_reverb_zone(
        &mut self,
        def: ReverbZoneDef,
        ctx: &mut Ctx,
    ) -> Result<RegisterOutcome, RegistryError> {
        let key = def.id.to_ascii_lowercase();
        self.reverb_zones.register(key, def, ctx)
    }

    /// Register (or override) one subtitle descriptor.
    pub fn register_subtitle(
        &mut self,
        def: SubtitleDef,
        ctx: &mut Ctx,
    ) -> Result<RegisterOutcome, RegistryError> {
        let key = def.id.to_ascii_lowercase();
        self.subtitles.register(key, def, ctx)
    }

    /// Voice budget by category (ASCII case-insensitive).
    pub fn voice_limit(&self, category: &str) -> Option<&VoiceLimitDef> {
        self.voice_limits.get(&category.to_ascii_lowercase())
    }

    /// Audio source by id (ASCII case-insensitive).
    pub fn source(&self, id: &str) -> Option<&AudioSourceDef> {
        self.sources.get(&id.to_ascii_lowercase())
    }

    /// Reverb zone by id (ASCII case-insensitive).
    pub fn reverb_zone(&self, id: &str) -> Option<&ReverbZoneDef> {
        self.reverb_zones.get(&id.to_ascii_lowercase())
    }

    /// Subtitle by id (ASCII case-insensitive).
    pub fn subtitle(&self, id: &str) -> Option<&SubtitleDef> {
        self.subtitles.get(&id.to_ascii_lowercase())
    }

    /// Number of registered voice-budget categories.
    pub fn len(&self) -> usize {
        self.voice_limits.len()
    }

    /// True when no voice-budget category is registered.
    pub fn is_empty(&self) -> bool {
        self.voice_limits.is_empty()
    }

    /// Number of registered audio sources.
    pub fn source_count(&self) -> usize {
        self.sources.len()
    }

    /// Number of registered reverb zones.
    pub fn reverb_zone_count(&self) -> usize {
        self.reverb_zones.len()
    }

    /// Number of registered subtitles.
    pub fn subtitle_count(&self) -> usize {
        self.subtitles.len()
    }

    /// All four counts at once.
    pub fn counts(&self) -> AudioRegistryCounts {
        AudioRegistryCounts {
            voice_limits: self.voice_limits.len(),
            sources: self.sources.len(),
            reverb_zones: self.reverb_zones.len(),
            subtitles: self.subtitles.len(),
        }
    }

    /// Underlying voice-budget registry.
    pub fn voice_limits(&self) -> &Registry<String, VoiceLimitDef> {
        &self.voice_limits
    }

    /// Mutable access to the voice-budget registry.
    pub fn voice_limits_mut(&mut self) -> &mut Registry<String, VoiceLimitDef> {
        &mut self.voice_limits
    }

    /// Underlying source registry.
    pub fn sources(&self) -> &Registry<String, AudioSourceDef> {
        &self.sources
    }

    /// Mutable access to the source registry.
    pub fn sources_mut(&mut self) -> &mut Registry<String, AudioSourceDef> {
        &mut self.sources
    }

    /// Underlying reverb-zone registry.
    pub fn reverb_zones(&self) -> &Registry<String, ReverbZoneDef> {
        &self.reverb_zones
    }

    /// Mutable access to the reverb-zone registry.
    pub fn reverb_zones_mut(&mut self) -> &mut Registry<String, ReverbZoneDef> {
        &mut self.reverb_zones
    }

    /// Underlying subtitle registry.
    pub fn subtitles(&self) -> &Registry<String, SubtitleDef> {
        &self.subtitles
    }

    /// Mutable access to the subtitle registry.
    pub fn subtitles_mut(&mut self) -> &mut Registry<String, SubtitleDef> {
        &mut self.subtitles
    }

    /// Owner of a voice-budget category, if registered.
    pub fn owner_of(&self, category: &str) -> Option<&Owner> {
        self.voice_limits
            .get_entry(&category.to_ascii_lowercase())
            .map(|entry| &entry.owner)
    }

    /// Remove every voice budget/source/reverb zone/subtitle owned by `owner`.
    /// Returns `(voice_limits, sources, reverb_zones, subtitles)`.
    pub fn remove_owner(&mut self, owner: &Owner) -> (usize, usize, usize, usize) {
        (
            self.voice_limits.remove_owner(owner),
            self.sources.remove_owner(owner),
            self.reverb_zones.remove_owner(owner),
            self.subtitles.remove_owner(owner),
        )
    }

    /// Checks the registries and returns one human-readable problem per
    /// violation (empty = valid).
    ///
    /// Rules: names are non-empty lower-case; a source references a
    /// registered voice category, has a finite non-negative volume, valid
    /// [`Attenuation`] (`max_distance >= min_distance`, `rolloff > 0`) and a
    /// socket only together with an object; reverb zones have
    /// `outer_radius >= inner_radius >= 0`; subtitles carry a localization
    /// key and `duration_ms > 0`.
    pub fn validate(&self) -> Vec<String> {
        let mut problems = Vec::new();
        for (_, entry) in self.voice_limits.iter() {
            let def = &entry.value;
            if def.category.is_empty() || def.category.chars().any(char::is_control) {
                problems.push(format!("voice limit '{}': invalid category", def.category));
            }
        }
        for (_, entry) in self.sources.iter() {
            let def = &entry.value;
            if def.id.is_empty() || def.id.chars().any(char::is_control) {
                problems.push(format!("source '{}': invalid id", def.id));
            }
            if !self.voice_limits.contains(&def.category.to_ascii_lowercase()) {
                problems.push(format!(
                    "source '{}': voice category '{}' is not registered",
                    def.id, def.category
                ));
            }
            if !def.volume.is_finite() || def.volume < 0.0 {
                problems.push(format!(
                    "source '{}': volume {} must be finite and >= 0",
                    def.id, def.volume
                ));
            }
            let attenuation = &def.attenuation;
            if !attenuation.min_distance.is_finite() || attenuation.min_distance < 0.0 {
                problems.push(format!(
                    "source '{}': attenuation min_distance must be finite and >= 0",
                    def.id
                ));
            }
            if !attenuation.max_distance.is_finite()
                || attenuation.max_distance < attenuation.min_distance
            {
                problems.push(format!(
                    "source '{}': attenuation max_distance must be finite and >= min_distance",
                    def.id
                ));
            }
            if !attenuation.rolloff.is_finite() || attenuation.rolloff <= 0.0 {
                problems.push(format!(
                    "source '{}': attenuation rolloff must be finite and > 0",
                    def.id
                ));
            }
            if let Some(object) = &def.object {
                if object.is_empty() {
                    problems.push(format!("source '{}': empty attachment object", def.id));
                }
            } else if def.socket.is_some() {
                problems.push(format!(
                    "source '{}': a socket attachment requires an object",
                    def.id
                ));
            }
            if def.socket.as_deref() == Some("") {
                problems.push(format!("source '{}': empty socket name", def.id));
            }
        }
        for (_, entry) in self.reverb_zones.iter() {
            let def = &entry.value;
            if def.id.is_empty() || def.id.chars().any(char::is_control) {
                problems.push(format!("reverb zone '{}': invalid id", def.id));
            }
            if def.preset.is_empty() || def.preset.chars().any(char::is_control) {
                problems.push(format!("reverb zone '{}': invalid preset", def.id));
            }
            if !def.inner_radius.is_finite() || def.inner_radius < 0.0 {
                problems.push(format!(
                    "reverb zone '{}': inner_radius must be finite and >= 0",
                    def.id
                ));
            }
            if !def.outer_radius.is_finite() || def.outer_radius < def.inner_radius {
                problems.push(format!(
                    "reverb zone '{}': outer_radius must be finite and >= inner_radius",
                    def.id
                ));
            }
        }
        for (_, entry) in self.subtitles.iter() {
            let def = &entry.value;
            if def.id.is_empty() || def.id.chars().any(char::is_control) {
                problems.push(format!("subtitle '{}': invalid id", def.id));
            }
            if def.text_key.is_empty() || def.text_key.chars().any(char::is_control) {
                problems.push(format!(
                    "subtitle '{}': text_key must be a non-empty localization key",
                    def.id
                ));
            }
            if def.duration_ms == 0 {
                problems.push(format!(
                    "subtitle '{}': duration_ms must be > 0",
                    def.id
                ));
            }
        }
        problems
    }

    /// Move the registries into a shared [`RegistryHub`] as `gwe-audio`.
    pub fn into_hub(self, hub: &RegistryHub) -> Result<RegistryRef<Self>, HubError> {
        hub.insert("gwe-audio.registries", self)
    }
}

/// Project a voice-budget descriptor to a patchable [`Value`] map (`category`,
/// `max_voices`, `priority`, `steal`).
pub fn voice_limit_value(def: &VoiceLimitDef) -> Value {
    Value::map([
        ("category", Value::Str(def.category.clone())),
        ("max_voices", Value::Int(def.max_voices as i64)),
        ("priority", Value::Int(i64::from(def.priority))),
        ("steal", Value::Bool(def.steal)),
    ])
}

/// Project an audio source descriptor to a patchable [`Value`] map (`id`,
/// `category`, `looping`, `spatial`, `object`, `socket`, `volume`,
/// `priority`, `min_distance`, `max_distance`, `rolloff`).
pub fn audio_source_value(def: &AudioSourceDef) -> Value {
    Value::map([
        ("id", Value::Str(def.id.clone())),
        ("category", Value::Str(def.category.clone())),
        ("looping", Value::Bool(def.looping)),
        ("spatial", Value::Bool(def.spatial)),
        (
            "object",
            def.object.clone().map(Value::Str).unwrap_or(Value::Null),
        ),
        (
            "socket",
            def.socket.clone().map(Value::Str).unwrap_or(Value::Null),
        ),
        ("volume", Value::Float(f64::from(def.volume))),
        ("priority", Value::Int(i64::from(def.priority))),
        (
            "min_distance",
            Value::Float(f64::from(def.attenuation.min_distance)),
        ),
        (
            "max_distance",
            Value::Float(f64::from(def.attenuation.max_distance)),
        ),
        ("rolloff", Value::Float(f64::from(def.attenuation.rolloff))),
    ])
}

/// Project a reverb zone descriptor to a patchable [`Value`] map (`id`,
/// `preset`, `inner_radius`, `outer_radius`, `priority`).
pub fn reverb_zone_value(def: &ReverbZoneDef) -> Value {
    Value::map([
        ("id", Value::Str(def.id.clone())),
        ("preset", Value::Str(def.preset.clone())),
        ("inner_radius", Value::Float(f64::from(def.inner_radius))),
        ("outer_radius", Value::Float(f64::from(def.outer_radius))),
        ("priority", Value::Int(i64::from(def.priority))),
    ])
}

/// Project a subtitle descriptor to a patchable [`Value`] map (`id`,
/// `text_key`, `duration_ms`, `priority`).
pub fn subtitle_value(def: &SubtitleDef) -> Value {
    Value::map([
        ("id", Value::Str(def.id.clone())),
        ("text_key", Value::Str(def.text_key.clone())),
        ("duration_ms", Value::Int(i64::from(def.duration_ms))),
        ("priority", Value::Int(i64::from(def.priority))),
    ])
}
