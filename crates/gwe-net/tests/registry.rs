//! Registry tests for `gwe-net` (plan 45 §4.13/§8.4, stage API-2b).

use gwe_net::{
    net_event_value, net_message_value, rng_stream_value, rpc_value, validate_stream_name,
    Channel, GameEventKind, NetEventDef, NetMessageDef, NetMessageDirection, NetRegistries,
    RecipientFilter, RngAlgorithm, RngStreamDef, RpcAuthority, RpcDef, BUILTIN_PROVIDER,
    MAX_EVENTS_PER_PACKET, MAX_RPC_ARGS,
};
use gwe_registry::{
    AddonId, ConflictPolicy, Ctx, Owner, PatchLayer, PatchOp, PatchTarget, RegisterOutcome,
    RegistryError, RegistryHub, Scope, Value,
};

fn addon() -> AddonId {
    AddonId::parse("test_addon").unwrap()
}

#[test]
fn builtins_cover_protocol_messages_events_and_streams() {
    let reg = NetRegistries::builtin();
    let counts = reg.counts();
    assert_eq!(counts.messages, 18);
    assert_eq!(counts.rpcs, 0, "rpc names are free-form in the protocol");
    assert_eq!(counts.events, 5);
    assert_eq!(counts.rng_streams, 2);
    assert_eq!(reg.len(), 18);
    assert!(!reg.is_empty());
    assert_eq!(reg.rpc_count(), 0);
    assert_eq!(reg.event_count(), 5);
    assert_eq!(reg.stream_count(), 2);

    // Handshake message (tag 1) carries the real channel/direction/validator.
    let hello = reg.message("client_hello").unwrap();
    assert_eq!(hello.tag, 1);
    assert_eq!(hello.channel, Channel::ReliableOrdered);
    assert_eq!(hello.direction, NetMessageDirection::ClientToServer);
    assert_eq!(hello.schema, "client_hello.v1");
    assert_eq!(hello.validator.as_deref(), Some("ClientHello::check_against"));
    assert_eq!(hello.max_payload_bytes, 0);
    // Case-insensitive lookup.
    assert_eq!(reg.message("CLIENT_HELLO").unwrap().tag, 1);
    assert!(reg.message("no_such_message").is_none());

    // RPC message (tag 9) carries the argument byte limit.
    let rpc = reg.message("rpc").unwrap();
    assert_eq!(rpc.tag, 9);
    assert_eq!(rpc.direction, NetMessageDirection::Both);
    assert_eq!(rpc.max_payload_bytes, MAX_RPC_ARGS);
    assert_eq!(rpc.validator.as_deref(), Some("validate_rpc_name"));

    // Lookup by tag and iteration in tag order.
    let states = reg.message_by_tag(12).unwrap();
    assert_eq!(states.name, "player_states");
    assert_eq!(states.channel, Channel::Unreliable);
    assert_eq!(states.validator.as_deref(), Some("PlayerStatesPacket::validate"));
    assert!(reg.message_by_tag(0).is_none());
    assert!(reg.message_by_tag(99).is_none());
    let names: Vec<&str> = reg
        .messages()
        .iter()
        .map(|(_, entry)| entry.value.name.as_str())
        .collect();
    assert_eq!(names.first(), Some(&"client_hello"));
    assert_eq!(names.get(8), Some(&"rpc"));
    assert_eq!(names.last(), Some(&"snapshot_part"));
    assert_eq!(names.len(), 18);

    // Every message is owned by the builtin provider and nothing conflicts.
    assert_eq!(
        reg.owner_of("client_hello"),
        Some(&Owner::builtin(BUILTIN_PROVIDER))
    );
    assert!(reg.messages().conflicts().is_empty());
    assert!(reg.events().conflicts().is_empty());
    assert!(reg.rng_streams().conflicts().is_empty());

    // Server gameplay events (wave 22C) with their wire kinds.
    let damage = reg.event("damage").unwrap();
    assert_eq!(damage.kind, GameEventKind::Damage);
    assert_eq!(damage.channel, Channel::ReliableOrdered);
    assert_eq!(damage.max_per_packet, MAX_EVENTS_PER_PACKET);
    assert_eq!(damage.recipient_filter, RecipientFilter::All);
    assert_eq!(reg.event("anim_event").unwrap().kind.as_u8(), 5);
    assert!(reg.event("explosion").is_none());

    // Default RNG streams.
    let world = reg.stream("world").unwrap();
    assert_eq!(world.algorithm, RngAlgorithm::SplitMix64);
    assert_eq!(world.seed, None);
    assert!(world.server_authoritative);
    assert!(world.persistent);
    assert_eq!(reg.stream("level").unwrap().algorithm, RngAlgorithm::SplitMix64);
    assert!(reg.stream("addon:mod_a/fx").is_none());

    // Builtins are consistent with the protocol rules.
    assert!(reg.validate().is_empty(), "{:?}", reg.validate());
}

#[test]
fn addon_entries_are_added_and_removed_via_scope() {
    let mut reg = NetRegistries::builtin();
    let before = reg.counts();
    let mut ctx = Ctx::addon(addon());

    assert_eq!(
        reg.register_rpc(
            RpcDef::new("test_addon.ping", "args: none", RpcAuthority::Both),
            &mut ctx
        )
        .unwrap(),
        RegisterOutcome::Inserted
    );
    assert_eq!(
        reg.register_event(
            NetEventDef {
                name: "mod_banner".into(),
                kind: GameEventKind::Sound,
                channel: Channel::ReliableOrdered,
                max_per_packet: 4,
                recipient_filter: RecipientFilter::Interest,
            },
            &mut ctx
        )
        .unwrap(),
        RegisterOutcome::Inserted
    );
    assert_eq!(
        reg.register_stream(
            RngStreamDef {
                name: "addon:test_addon/fx".into(),
                algorithm: RngAlgorithm::SplitMix64,
                seed: Some(42),
                server_authoritative: true,
                persistent: false,
            },
            &mut ctx
        )
        .unwrap(),
        RegisterOutcome::Inserted
    );
    assert_eq!(
        reg.register_message(
            NetMessageDef {
                tag: 200,
                name: "mod_ping".into(),
                channel: Channel::Unreliable,
                direction: NetMessageDirection::Both,
                schema: "mod_ping.v1".into(),
                validator: None,
                max_payload_bytes: 64,
            },
            &mut ctx
        )
        .unwrap(),
        RegisterOutcome::Inserted
    );

    assert_eq!(reg.rpc("TEST_ADDON.PING").unwrap().max_args, 8);
    assert_eq!(reg.event("mod_banner").unwrap().max_per_packet, 4);
    assert_eq!(reg.stream("addon:test_addon/fx").unwrap().seed, Some(42));
    assert_eq!(reg.message_by_tag(200).unwrap().name, "mod_ping");
    let after = reg.counts();
    assert_eq!(after.messages, before.messages + 1);
    assert_eq!(after.rpcs, before.rpcs + 1);
    assert_eq!(after.events, before.events + 1);
    assert_eq!(after.rng_streams, before.rng_streams + 1);
    assert!(reg.validate().is_empty(), "{:?}", reg.validate());

    let scope = Scope::new(Owner::addon(addon()));
    assert_eq!(reg.remove_owner(scope.owner()), (1, 1, 1, 1));
    assert_eq!(reg.counts(), before);
    assert!(reg.rpc("test_addon.ping").is_none());
    assert!(reg.event("mod_banner").is_none());
    assert!(reg.stream("addon:test_addon/fx").is_none());
    assert!(reg.message("mod_ping").is_none());
    assert!(reg.message("rpc").is_some(), "builtins stay");
    assert!(reg.stream("world").is_some(), "builtin streams stay");
}

#[test]
fn conflict_policies_on_override_and_deny() {
    let mut reg = NetRegistries::builtin();
    let mut ctx = Ctx::addon(addon());
    let mut copy = reg.message("rpc").unwrap().clone();
    copy.schema = "rpc.v2".into();
    assert_eq!(
        reg.register_message(copy.clone(), &mut ctx).unwrap(),
        RegisterOutcome::ReplacedConflict
    );
    assert_eq!(reg.message("rpc").unwrap().schema, "rpc.v2");
    assert_eq!(reg.messages().conflicts().len(), 1);
    assert_eq!(reg.owner_of("rpc"), Some(&Owner::addon(addon())));
    assert_eq!(
        reg.register_message(copy.clone(), &mut ctx).unwrap(),
        RegisterOutcome::ReplacedSameOwner
    );
    assert_eq!(reg.messages().conflicts().len(), 1);
    reg.messages_mut().set_policy(ConflictPolicy::Deny);
    let err = reg
        .register_message(copy, &mut Ctx::addon(AddonId::parse("other").unwrap()))
        .unwrap_err();
    assert!(matches!(err, RegistryError::Duplicate { .. }), "{err}");
}

#[test]
fn patch_layer_applies_and_rolls_back_descriptors() {
    let reg = NetRegistries::builtin();
    let mut value = net_message_value(reg.message("rpc").unwrap());
    assert_eq!(value.get("tag").and_then(Value::as_i64), Some(9));
    assert_eq!(value.get("channel").and_then(Value::as_str), Some("reliable-ordered"));
    assert_eq!(value.get("direction").and_then(Value::as_str), Some("both"));
    assert_eq!(
        value.get("validator").and_then(Value::as_str),
        Some("validate_rpc_name")
    );

    let mut layer = PatchLayer::new();
    let mut ctx = Ctx::addon(addon());
    layer.push_with_ctx(
        PatchTarget::field("net_messages", "rpc", "schema"),
        PatchOp::Set(Value::Str("rpc.v2".into())),
        &mut ctx,
    );
    layer.push_with_ctx(
        PatchTarget::field("net_messages", "rpc", "max_payload_bytes"),
        PatchOp::Set(Value::Int(1024)),
        &mut ctx,
    );
    let report = layer
        .apply_record("net_messages", "rpc", &mut value, &|_| true)
        .unwrap();
    assert_eq!(report.applied, 2);
    assert_eq!(value.get("schema").and_then(Value::as_str), Some("rpc.v2"));
    assert_eq!(
        value.get("max_payload_bytes").and_then(Value::as_i64),
        Some(1024)
    );

    // A failing op rolls the whole record back.
    let before = value.clone();
    let mut bad = PatchLayer::new();
    bad.push_with_ctx(
        PatchTarget::field("net_messages", "rpc", "tag"),
        PatchOp::Set(Value::Int(7)),
        &mut ctx,
    );
    bad.push_with_ctx(
        PatchTarget::field("net_messages", "rpc", "tag"),
        PatchOp::Append(Value::Str("x".into())),
        &mut ctx,
    );
    assert!(bad
        .apply_record("net_messages", "rpc", &mut value, &|_| true)
        .is_err());
    assert_eq!(value, before, "rollback");

    // Event and stream descriptors project to patchable maps too.
    let event = net_event_value(reg.event("damage").unwrap());
    assert_eq!(event.get("kind").and_then(Value::as_str), Some("damage"));
    assert_eq!(event.get("kind_id").and_then(Value::as_i64), Some(1));
    assert_eq!(
        event.get("recipient_filter").and_then(Value::as_str),
        Some("all")
    );
    let stream = rng_stream_value(reg.stream("world").unwrap());
    assert_eq!(stream.get("algorithm").and_then(Value::as_str), Some("splitmix64"));
    assert_eq!(stream.get("seed"), Some(&Value::Null));
    assert_eq!(stream.get("persistent").and_then(Value::as_bool), Some(true));
    let rpc = rpc_value(&RpcDef::new("test_addon.ping", "args: none", RpcAuthority::Both));
    assert_eq!(rpc.get("authority").and_then(Value::as_str), Some("both"));
    assert_eq!(rpc.get("max_args").and_then(Value::as_i64), Some(8));
}

#[test]
fn validate_reports_bad_names_limits_and_tags() {
    let mut reg = NetRegistries::builtin();
    let mut ctx = Ctx::addon(addon());
    // Invalid RPC name (space is not allowed by `validate_rpc_name`).
    let mut bad_rpc = RpcDef::new("bad name", "args: none", RpcAuthority::Both);
    bad_rpc.max_args = 99;
    reg.register_rpc(bad_rpc, &mut ctx).unwrap();
    // Unreliable event channel and too many events per packet.
    reg.register_event(
        NetEventDef {
            name: "mod_bad".into(),
            kind: GameEventKind::Death,
            channel: Channel::Unreliable,
            max_per_packet: MAX_EVENTS_PER_PACKET + 1,
            recipient_filter: RecipientFilter::Explicit,
        },
        &mut ctx,
    )
    .unwrap();
    // Invalid stream name and an algorithm this build does not implement.
    reg.register_stream(
        RngStreamDef {
            name: "addon:Bad Id/x".into(),
            algorithm: RngAlgorithm::Xoshiro256StarStar,
            seed: Some(1),
            server_authoritative: false,
            persistent: false,
        },
        &mut ctx,
    )
    .unwrap();
    // Duplicate wire tag.
    reg.register_message(
        NetMessageDef {
            tag: 9,
            name: "mod_dup".into(),
            channel: Channel::Unreliable,
            direction: NetMessageDirection::Both,
            schema: "mod_dup.v1".into(),
            validator: None,
            max_payload_bytes: 0,
        },
        &mut ctx,
    )
    .unwrap();

    let problems = reg.validate();
    let joined = problems.join("\n");
    assert!(joined.contains("invalid name"), "{joined}");
    assert!(joined.contains("max_args 99 exceeds"), "{joined}");
    assert!(joined.contains("not reliable"), "{joined}");
    assert!(joined.contains("max_per_packet"), "{joined}");
    assert!(joined.contains("invalid name (world"), "{joined}");
    assert!(joined.contains("is not implemented"), "{joined}");
    assert!(joined.contains("already used by"), "{joined}");

    // Stream name grammar.
    assert!(validate_stream_name("world"));
    assert!(validate_stream_name("level"));
    assert!(validate_stream_name("level:factory"));
    assert!(validate_stream_name("addon:test_addon/fx"));
    assert!(validate_stream_name("object:42"));
    assert!(!validate_stream_name(""));
    assert!(!validate_stream_name("World"));
    assert!(!validate_stream_name("addon:test_addon"));
    assert!(!validate_stream_name("addon:test_addon/"));
    assert!(!validate_stream_name("addon:Bad/fx"));
    assert!(!validate_stream_name("object:abc"));
    assert!(!validate_stream_name("level:"));
}

#[test]
fn net_registries_are_send_sync_and_fit_the_hub() {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<NetRegistries>();
    let hub = RegistryHub::new();
    let handle = NetRegistries::builtin().into_hub(&hub).unwrap();
    assert_eq!(handle.name(), "gwe-net.registries");
    assert_eq!(handle.read().counts().messages, 18);
    assert!(hub.contains::<NetRegistries>());
}
