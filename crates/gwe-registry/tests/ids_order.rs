use gwe_registry::{
    validate_addon_id, AddonId, AddonIdError, BuiltinId, Ctx, Order, Owner, RegistryKey,
    ADDON_ID_MAX_LEN,
};

#[test]
fn addon_id_accepts_valid_names() {
    for name in ["demo_addon", "a", "a_b_c", "x1", "0", "_under", &"a".repeat(64)] {
        let id = AddonId::parse(name).unwrap();
        assert_eq!(id.as_str(), name);
        assert!(AddonId::is_valid(name));
    }
}

#[test]
fn addon_id_rejects_empty() {
    assert_eq!(AddonId::parse(""), Err(AddonIdError::Empty));
    assert!(!AddonId::is_valid(""));
}

#[test]
fn addon_id_rejects_too_long() {
    let long = "a".repeat(ADDON_ID_MAX_LEN + 1);
    assert_eq!(
        AddonId::parse(&long),
        Err(AddonIdError::TooLong {
            len: ADDON_ID_MAX_LEN + 1
        })
    );
}

#[test]
fn addon_id_rejects_bad_chars() {
    assert_eq!(
        AddonId::parse("Demo_Addon"),
        Err(AddonIdError::InvalidChar {
            ch: 'D',
            index: 0
        })
    );
    assert!(matches!(
        AddonId::parse("demo-addon"),
        Err(AddonIdError::InvalidChar { ch: '-', index: 4 })
    ));
    assert!(matches!(
        AddonId::parse("demo addon"),
        Err(AddonIdError::InvalidChar { ch: ' ', index: 4 })
    ));
    assert!(matches!(
        AddonId::parse("имя"),
        Err(AddonIdError::InvalidChar { .. })
    ));
    assert!(validate_addon_id("Bad").is_err());
}

#[test]
fn addon_id_display_debug_and_parse() {
    let id: AddonId = "demo_addon".parse().unwrap();
    assert_eq!(id.to_string(), "demo_addon");
    assert_eq!(format!("{id:?}"), "AddonId(demo_addon)");
    assert_eq!(id.as_ref(), "demo_addon");
    assert_eq!(id.clone(), id);
    assert_eq!(AddonId::parse("demo_addon").unwrap(), id);
    assert_ne!(id, AddonId::parse("demo_addon2").unwrap());
}

#[test]
fn addon_id_error_display() {
    assert!(AddonIdError::Empty.to_string().contains("empty"));
    assert!(AddonIdError::TooLong { len: 65 }.to_string().contains("65"));
    assert!(AddonIdError::InvalidChar { ch: 'X', index: 1 }
        .to_string()
        .contains('X'));
}

#[test]
fn builtin_id_and_owner_helpers() {
    let builtin = BuiltinId::new("gw_items");
    assert_eq!(builtin.as_str(), "gw_items");
    assert_eq!(builtin.to_string(), "gw_items");
    assert_eq!(BuiltinId::new("").as_str(), "unknown");

    let owner = Owner::builtin("gw_items");
    assert!(owner.is_privileged());
    assert!(!owner.is_addon());
    assert_eq!(owner.label(), "builtin:gw_items");

    let addon_owner = Owner::addon(AddonId::parse("demo").unwrap());
    assert!(addon_owner.is_addon());
    assert!(!addon_owner.is_privileged());
    assert_eq!(addon_owner.label(), "addon:demo");
    assert_eq!(addon_owner.to_string(), "addon:demo");

    assert!(Owner::Base.is_base());
    assert!(Owner::Base.is_privileged());
    assert_eq!(Owner::Base.label(), "base");
    assert!(Owner::Unknown.is_unknown());
    assert_eq!(Owner::Unknown.label(), "unknown");
    assert_ne!(Owner::Base, Owner::Unknown);
}

#[test]
fn order_sorts_by_order_then_rank_then_seq() {
    let mut orders = vec![
        Order::new(0, 0, 2),
        Order::new(0, 0, 1),
        Order::new(0, 1, 0),
        Order::new(1, 0, 0),
        Order::new(-1, 9, 9),
    ];
    orders.sort();
    assert_eq!(
        orders,
        vec![
            Order::new(-1, 9, 9),
            Order::new(0, 0, 1),
            Order::new(0, 0, 2),
            Order::new(0, 1, 0),
            Order::new(1, 0, 0),
        ]
    );
    assert!(Order::new(0, 1, 0) > Order::new(0, 0, 99));
    assert_eq!(Order::ZERO, Order::default());
    assert!(Order::new(0, 0, 1) > Order::ZERO);
}

#[test]
fn ctx_assigns_owner_rank_and_monotonic_seq() {
    let mut ctx = Ctx::addon(AddonId::parse("demo").unwrap()).with_rank(3);
    assert_eq!(ctx.owner(), &Owner::addon(AddonId::parse("demo").unwrap()));
    assert_eq!(ctx.rank(), 3);
    assert_eq!(ctx.current_seq(), 0);
    let first = ctx.order(5);
    let second = ctx.order(5);
    assert_eq!(first.order, 5);
    assert_eq!(first.rank, 3);
    assert_eq!(first.seq, 1);
    assert_eq!(second.seq, 2);
    assert!(second > first);
    assert_eq!(ctx.next_seq(), 3);
}

#[test]
fn ctx_constructors() {
    assert!(Ctx::base().owner().is_base());
    assert!(Ctx::unknown().owner().is_unknown());
    assert!(Ctx::builtin("gw_ui").owner().is_privileged());
    assert_eq!(Ctx::builtin("gw_ui").rank(), 0);
    assert_eq!(Ctx::base().clone().owner(), &Owner::Base);
}

#[test]
fn registry_key_impls() {
    let s = String::from("wpn_ak74");
    assert_eq!(RegistryKey::key_str(&s), "wpn_ak74");
    let k: &'static str = "wpn_ak74";
    assert_eq!(RegistryKey::key_str(&k), "wpn_ak74");
    let arc: std::sync::Arc<str> = std::sync::Arc::from("wpn_ak74");
    assert_eq!(RegistryKey::key_str(&arc), "wpn_ak74");
}
