//! Registry tests for `gwe-audio` (plan 45 §4.12, stage API-2b).

use gwe_audio::{
    audio_source_value, reverb_zone_value, subtitle_value, voice_limit_value, Attenuation,
    AudioRegistries, AudioSourceDef, MixerConfig, ReverbZoneDef, SubtitleDef, VoiceLimitDef,
    BUILTIN_PROVIDER,
};
use gwe_registry::{
    AddonId, ConflictPolicy, Ctx, Owner, PatchLayer, PatchOp, PatchTarget, RegisterOutcome,
    RegistryError, RegistryHub, Scope, Value,
};

fn addon() -> AddonId {
    AddonId::parse("test_addon").unwrap()
}

fn radio_source() -> AudioSourceDef {
    AudioSourceDef {
        id: "npc_radio".into(),
        category: "ui".into(),
        looping: true,
        spatial: true,
        object: Some("npc".into()),
        socket: Some("head".into()),
        volume: 0.8,
        priority: 5,
        attenuation: Attenuation::default(),
    }
}

#[test]
fn builtins_cover_default_voice_budget_and_neutral_reverb_zone() {
    let reg = AudioRegistries::builtin();
    let counts = reg.counts();
    assert_eq!(counts.voice_limits, 1);
    assert_eq!(counts.sources, 0);
    assert_eq!(counts.reverb_zones, 1);
    assert_eq!(counts.subtitles, 0);
    assert_eq!(reg.len(), 1);
    assert!(!reg.is_empty());
    assert_eq!(reg.source_count(), 0);
    assert_eq!(reg.reverb_zone_count(), 1);
    assert_eq!(reg.subtitle_count(), 0);

    // The default voice budget is the mixer budget (32 voices).
    let default = reg.voice_limit("default").unwrap();
    assert_eq!(default.category, "default");
    assert_eq!(default.max_voices, MixerConfig::default().max_voices);
    assert_eq!(default.max_voices, 32);
    assert_eq!(default.priority, 0);
    assert!(default.steal);
    assert_eq!(reg.voice_limit("DEFAULT").unwrap().max_voices, 32);
    assert!(reg.voice_limit("ui").is_none());
    assert_eq!(
        reg.owner_of("default"),
        Some(&Owner::builtin(BUILTIN_PROVIDER))
    );

    // Neutral reverb zone.
    let zone = reg.reverb_zone("default").unwrap();
    assert_eq!(zone.preset, "none");
    assert_eq!(zone.inner_radius, 0.0);
    assert_eq!(zone.outer_radius, 0.0);
    assert_eq!(zone.priority, 0);
    assert!(reg.reverb_zone("cave").is_none());

    // No built-in sources or subtitles.
    assert!(reg.source("npc_radio").is_none());
    assert!(reg.subtitle("intro").is_none());

    assert!(reg.voice_limits().conflicts().is_empty());
    assert!(reg.reverb_zones().conflicts().is_empty());
    assert!(reg.validate().is_empty(), "{:?}", reg.validate());
}

#[test]
fn addon_entries_are_added_and_removed_via_scope() {
    let mut reg = AudioRegistries::builtin();
    let before = reg.counts();
    let mut ctx = Ctx::addon(addon());

    assert_eq!(
        reg.register_voice_limit(
            VoiceLimitDef {
                category: "ui".into(),
                max_voices: 4,
                priority: 10,
                steal: false,
            },
            &mut ctx
        )
        .unwrap(),
        RegisterOutcome::Inserted
    );
    assert_eq!(
        reg.register_source(radio_source(), &mut ctx).unwrap(),
        RegisterOutcome::Inserted
    );
    assert_eq!(
        reg.register_reverb_zone(
            ReverbZoneDef {
                id: "cave".into(),
                preset: "cave".into(),
                inner_radius: 2.0,
                outer_radius: 20.0,
                priority: 1,
            },
            &mut ctx
        )
        .unwrap(),
        RegisterOutcome::Inserted
    );
    assert_eq!(
        reg.register_subtitle(
            SubtitleDef {
                id: "sidorovich_intro".into(),
                text_key: "loc_subtitle_sidorovich_intro".into(),
                duration_ms: 3500,
                priority: 2,
            },
            &mut ctx
        )
        .unwrap(),
        RegisterOutcome::Inserted
    );

    assert_eq!(reg.voice_limit("UI").unwrap().max_voices, 4);
    let source = reg.source("NPC_RADIO").unwrap();
    assert_eq!(source.object.as_deref(), Some("npc"));
    assert_eq!(source.socket.as_deref(), Some("head"));
    assert_eq!(source.attenuation, Attenuation::default());
    assert_eq!(reg.reverb_zone("cave").unwrap().outer_radius, 20.0);
    assert_eq!(
        reg.subtitle("sidorovich_intro").unwrap().text_key,
        "loc_subtitle_sidorovich_intro"
    );
    let after = reg.counts();
    assert_eq!(after.voice_limits, before.voice_limits + 1);
    assert_eq!(after.sources, before.sources + 1);
    assert_eq!(after.reverb_zones, before.reverb_zones + 1);
    assert_eq!(after.subtitles, before.subtitles + 1);
    assert!(reg.validate().is_empty(), "{:?}", reg.validate());

    let scope = Scope::new(Owner::addon(addon()));
    assert_eq!(reg.remove_owner(scope.owner()), (1, 1, 1, 1));
    assert_eq!(reg.counts(), before);
    assert!(reg.voice_limit("ui").is_none());
    assert!(reg.source("npc_radio").is_none());
    assert!(reg.reverb_zone("cave").is_none());
    assert!(reg.subtitle("sidorovich_intro").is_none());
    assert!(reg.voice_limit("default").is_some(), "builtins stay");
    assert!(reg.reverb_zone("default").is_some(), "builtin zones stay");
}

#[test]
fn conflict_policies_on_override_and_deny() {
    let mut reg = AudioRegistries::builtin();
    let mut ctx = Ctx::addon(addon());
    let mut copy = reg.voice_limit("default").unwrap().clone();
    copy.max_voices = 64;
    assert_eq!(
        reg.register_voice_limit(copy.clone(), &mut ctx).unwrap(),
        RegisterOutcome::ReplacedConflict
    );
    assert_eq!(reg.voice_limit("default").unwrap().max_voices, 64);
    assert_eq!(reg.voice_limits().conflicts().len(), 1);
    assert_eq!(reg.owner_of("default"), Some(&Owner::addon(addon())));
    assert_eq!(
        reg.register_voice_limit(copy.clone(), &mut ctx).unwrap(),
        RegisterOutcome::ReplacedSameOwner
    );
    assert_eq!(reg.voice_limits().conflicts().len(), 1);
    reg.voice_limits_mut().set_policy(ConflictPolicy::Deny);
    let err = reg
        .register_voice_limit(copy, &mut Ctx::addon(AddonId::parse("other").unwrap()))
        .unwrap_err();
    assert!(matches!(err, RegistryError::Duplicate { .. }), "{err}");
}

#[test]
fn patch_layer_applies_and_rolls_back_descriptors() {
    let mut reg = AudioRegistries::builtin();
    let mut ctx = Ctx::addon(addon());
    reg.register_voice_limit(
        VoiceLimitDef {
            category: "ui".into(),
            max_voices: 4,
            priority: 10,
            steal: false,
        },
        &mut ctx,
    )
    .unwrap();
    reg.register_source(radio_source(), &mut ctx).unwrap();

    // Voice budget patch with rollback.
    let mut value = voice_limit_value(reg.voice_limit("ui").unwrap());
    assert_eq!(value.get("max_voices").and_then(Value::as_i64), Some(4));
    assert_eq!(value.get("steal").and_then(Value::as_bool), Some(false));
    let mut layer = PatchLayer::new();
    layer.push_with_ctx(
        PatchTarget::field("audio_voice_limits", "ui", "max_voices"),
        PatchOp::Set(Value::Int(8)),
        &mut ctx,
    );
    let report = layer
        .apply_record("audio_voice_limits", "ui", &mut value, &|_| true)
        .unwrap();
    assert_eq!(report.applied, 1);
    assert_eq!(value.get("max_voices").and_then(Value::as_i64), Some(8));
    let before = value.clone();
    let mut bad = PatchLayer::new();
    bad.push_with_ctx(
        PatchTarget::field("audio_voice_limits", "ui", "max_voices"),
        PatchOp::Set(Value::Int(1)),
        &mut ctx,
    );
    bad.push_with_ctx(
        PatchTarget::field("audio_voice_limits", "ui", "max_voices"),
        PatchOp::Append(Value::Str("x".into())),
        &mut ctx,
    );
    assert!(bad
        .apply_record("audio_voice_limits", "ui", &mut value, &|_| true)
        .is_err());
    assert_eq!(value, before, "rollback");

    // Source, reverb zone and subtitle descriptors project to maps.
    let source = audio_source_value(reg.source("npc_radio").unwrap());
    assert_eq!(source.get("category").and_then(Value::as_str), Some("ui"));
    assert_eq!(source.get("looping").and_then(Value::as_bool), Some(true));
    assert_eq!(source.get("spatial").and_then(Value::as_bool), Some(true));
    assert_eq!(source.get("object").and_then(Value::as_str), Some("npc"));
    assert_eq!(source.get("socket").and_then(Value::as_str), Some("head"));
    let volume = source.get("volume").and_then(Value::as_f64).unwrap();
    assert!((volume - 0.8).abs() < 1e-6, "{volume}");
    assert_eq!(
        source.get("max_distance").and_then(Value::as_f64),
        Some(f64::from(Attenuation::default().max_distance))
    );
    let zone = reverb_zone_value(reg.reverb_zone("default").unwrap());
    assert_eq!(zone.get("preset").and_then(Value::as_str), Some("none"));
    assert_eq!(zone.get("outer_radius").and_then(Value::as_f64), Some(0.0));
    let subtitle = subtitle_value(&SubtitleDef {
        id: "intro".into(),
        text_key: "loc_intro".into(),
        duration_ms: 1000,
        priority: 1,
    });
    assert_eq!(subtitle.get("text_key").and_then(Value::as_str), Some("loc_intro"));
    assert_eq!(subtitle.get("duration_ms").and_then(Value::as_i64), Some(1000));
}

#[test]
fn validate_reports_bad_descriptors() {
    let mut reg = AudioRegistries::builtin();
    let mut ctx = Ctx::addon(addon());

    // Empty category name.
    reg.register_voice_limit(
        VoiceLimitDef {
            category: String::new(),
            max_voices: 1,
            priority: 0,
            steal: true,
        },
        &mut ctx,
    )
    .unwrap();
    // Unknown voice category, negative volume, broken attenuation and a socket
    // without an object.
    reg.register_source(
        AudioSourceDef {
            id: "bad_source".into(),
            category: "missing".into(),
            looping: false,
            spatial: true,
            object: None,
            socket: Some("head".into()),
            volume: -1.0,
            priority: 0,
            attenuation: Attenuation {
                min_distance: 5.0,
                max_distance: 1.0,
                rolloff: 0.0,
            },
        },
        &mut ctx,
    )
    .unwrap();
    // Reverb zone with an empty preset and outer < inner.
    reg.register_reverb_zone(
        ReverbZoneDef {
            id: "bad_zone".into(),
            preset: String::new(),
            inner_radius: 10.0,
            outer_radius: 2.0,
            priority: 0,
        },
        &mut ctx,
    )
    .unwrap();
    // Subtitle without a localization key and with zero duration.
    reg.register_subtitle(
        SubtitleDef {
            id: "bad_subtitle".into(),
            text_key: String::new(),
            duration_ms: 0,
            priority: 0,
        },
        &mut ctx,
    )
    .unwrap();

    let problems = reg.validate();
    let joined = problems.join("\n");
    assert!(joined.contains("voice limit '': invalid category"), "{joined}");
    assert!(
        joined.contains("source 'bad_source': voice category 'missing' is not registered"),
        "{joined}"
    );
    assert!(joined.contains("volume -1 must be finite and >= 0"), "{joined}");
    assert!(joined.contains("max_distance must be finite and >= min_distance"), "{joined}");
    assert!(joined.contains("rolloff must be finite and > 0"), "{joined}");
    assert!(joined.contains("a socket attachment requires an object"), "{joined}");
    assert!(joined.contains("reverb zone 'bad_zone': invalid preset"), "{joined}");
    assert!(
        joined.contains("reverb zone 'bad_zone': outer_radius must be finite and >= inner_radius"),
        "{joined}"
    );
    assert!(joined.contains("subtitle 'bad_subtitle': text_key"), "{joined}");
    assert!(joined.contains("subtitle 'bad_subtitle': duration_ms must be > 0"), "{joined}");
}

#[test]
fn audio_registries_are_send_sync_and_fit_the_hub() {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<AudioRegistries>();
    let hub = RegistryHub::new();
    let handle = AudioRegistries::builtin().into_hub(&hub).unwrap();
    assert_eq!(handle.name(), "gwe-audio.registries");
    assert_eq!(handle.read().counts().voice_limits, 1);
    assert!(hub.contains::<AudioRegistries>());
}
