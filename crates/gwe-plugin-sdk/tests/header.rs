use std::fs;
use std::path::PathBuf;

use gwe_plugin_sdk::abi::*;
use gwe_plugin_sdk::generate_header;

fn header_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("include")
        .join("gwe_plugin_api.h")
}

fn committed_header() -> String {
    fs::read_to_string(header_path()).expect("include/gwe_plugin_api.h must exist")
}

#[test]
fn committed_header_matches_generator() {
    let generated = generate_header();
    let committed = committed_header();
    assert_eq!(
        committed, generated,
        "include/gwe_plugin_api.h is stale; regenerate with `cargo run -p gwe-plugin-sdk --bin gwe-plugin-sdk-gen`"
    );
}

#[test]
fn header_has_include_guard_and_version_macros() {
    let header = committed_header();
    assert!(header.starts_with("/*\n * gwe_plugin_api.h"));
    assert!(header.contains("#ifndef GWE_PLUGIN_API_H"));
    assert!(header.contains("#define GWE_PLUGIN_API_H"));
    assert!(header.contains("#endif /* GWE_PLUGIN_API_H */"));
    assert!(header.contains("#include <stdint.h>"));
    assert!(header.contains("#include <stddef.h>"));
    assert!(header.contains("#define GWE_PLUGIN_API_MAJOR 1u"));
    assert!(header.contains("#define GWE_PLUGIN_API_MINOR 0u"));
    assert!(header.contains("#define GWE_PLUGIN_API_PATCH 0u"));
    assert!(header.contains("#define GWE_PLUGIN_API_VERSION GWE_MAKE_VERSION(GWE_PLUGIN_API_MAJOR, GWE_PLUGIN_API_MINOR, GWE_PLUGIN_API_PATCH)"));
    assert!(header.contains("#define GWE_API_HAS(api, field)"));
    assert!(header.contains("GWE_STATIC_ASSERT(cond, msg)"));
    assert!(header.contains("GWE_PLUGIN_INIT_SYMBOL \"gwe_plugin_init\""));
    assert!(header.contains("GWE_PLUGIN_API_BUILT_SYMBOL \"gwe_plugin_api_built\""));
    assert!(header.contains("GWE_EXPORT"));
    assert!(header.contains("GWE_CALL"));
}

#[test]
fn header_declares_every_struct_and_function_field() {
    let header = committed_header();
    for name in [
        "GwePluginDesc",
        "GweEngineApi",
        "GweValue",
        "GweValueData",
        "GweSlice",
        "GweVec3",
        "GweEntityRef",
        "GweEvent",
        "GweSubscribeOpts",
    ] {
        assert!(header.contains(name), "header misses type {name}");
    }
    for field in [
        "abi_major",
        "size",
        "api_version",
        "reserved",
        "log",
        "log_set_level",
        "addon_id",
        "addon_version",
        "addon_dir",
        "engine_build_id",
        "plugin_api_version",
        "is_main_thread",
        "is_debug_log",
        "event_id",
        "event_declare",
        "event_subscribe",
        "event_subscribe_ex",
        "event_unsubscribe",
        "event_emit",
        "event_has_subscribers",
        "hook_register",
        "hook_unregister",
        "hook_point_exists",
        "registry_get",
        "registry_list",
        "registry_register",
        "registry_patch",
        "registry_remove",
        "registry_define",
        "registry_schema",
        "registry_on_change",
    ] {
        assert!(
            header.contains(&format!("offsetof(GweEngineApi, {field}) == ")),
            "header misses generated layout assert for GweEngineApi.{field}"
        );
    }
    for code in [
        "GWE_OK",
        "GWE_ERROR",
        "GWE_ERROR_VERSION_MISMATCH",
        "GWE_ERROR_NOT_MAIN_THREAD",
        "GWE_ERROR_INVALID_ARGUMENT",
        "GWE_ERROR_ACCESS_DENIED",
        "GWE_ERROR_NOT_FOUND",
        "GWE_ERROR_NOT_SUPPORTED",
        "GWE_ERROR_INVALID_STATE",
        "GWE_ERROR_CRASHED",
        "GWE_ERROR_BUDGET_EXCEEDED",
        "GWE_ERROR_UNTRUSTED",
    ] {
        assert!(header.contains(code), "header misses {code}");
    }
    for cap in [
        "GWE_CAP_FS_WRITE",
        "GWE_CAP_FS_OUTSIDE",
        "GWE_CAP_NET",
        "GWE_CAP_PROCESS",
        "GWE_CAP_FFI",
        "GWE_CAP_INPUT",
        "GWE_CAP_UI",
        "GWE_CAP_CONSOLE",
        "GWE_CAP_SAVE",
        "GWE_CAP_THREADS",
        "GWE_CAP_NATIVE",
        "GWE_CAP_RENDER",
        "GWE_CAP_TOOLS",
    ] {
        assert!(header.contains(cap), "header misses {cap}");
    }
    assert!(header.contains("GWE_HOOK_BEFORE"));
    assert!(header.contains("GWE_HOOK_REPLACE"));
    assert!(header.contains("GWE_VALUE_VEC3"));
    assert!(header.contains("GWE_EVENT_FLAG_HAS_RESULT"));
    assert!(header.contains("GWE_PATCH_SET"));
    assert!(header.contains("GWE_DIR_ADDON_DATA"));
    // No Wasm ABI (decision Q4): only the explanatory comment may mention it.
    assert!(!header.contains("GweWasm"));
    assert!(!header.contains("wasm_"));
    assert!(!header.contains("WASM_"));
}

#[test]
fn generated_layout_asserts_match_rust_layout() {
    let header = committed_header();
    let expected = [
        format!("GWE_STATIC_ASSERT(sizeof(GweValue) == {}, ", std::mem::size_of::<GweValue>()),
        format!("GWE_STATIC_ASSERT(sizeof(GweEngineApi) == {}, ", std::mem::size_of::<GweEngineApi>()),
        format!("GWE_STATIC_ASSERT(sizeof(GwePluginDesc) == {}, ", std::mem::size_of::<GwePluginDesc>()),
        format!(
            "GWE_STATIC_ASSERT(offsetof(GweEngineApi, registry_on_change) == {}, ",
            std::mem::offset_of!(GweEngineApi, registry_on_change)
        ),
        format!(
            "GWE_STATIC_ASSERT(offsetof(GweValue, u) == {}, ",
            std::mem::offset_of!(GweValue, u)
        ),
        format!(
            "GWE_STATIC_ASSERT(offsetof(GwePluginDesc, on_event) == {}, ",
            std::mem::offset_of!(GwePluginDesc, on_event)
        ),
    ];
    for line in expected {
        assert!(header.contains(&line), "header misses layout assert: {line}");
    }
    assert_eq!(std::mem::size_of::<GweValue>(), 24);
    assert_eq!(std::mem::size_of::<GweEngineApi>(), 232);
    assert_eq!(std::mem::size_of::<GwePluginDesc>(), 88);
    assert!(header.contains("GWE_STATIC_ASSERT(sizeof(GweValue) == 24, \"sizeof(GweValue)\");"));
    assert!(header.contains("GWE_STATIC_ASSERT(sizeof(GweEngineApi) == 232, \"sizeof(GweEngineApi)\");"));
    assert!(header.contains("GWE_STATIC_ASSERT(sizeof(GwePluginDesc) == 88, \"sizeof(GwePluginDesc)\");"));
}

#[test]
fn header_generator_is_deterministic() {
    let a = generate_header();
    let b = generate_header();
    assert_eq!(a, b);
    assert!(a.lines().count() > 300);
    let assert_count = a.matches("GWE_STATIC_ASSERT(").count();
    assert!(assert_count > 80, "expected many layout asserts, got {assert_count}");
    // Sanity: the header mentions the frozen v1 groups.
    assert!(a.contains("/* core / log */"));
    assert!(a.contains("/* events */"));
    assert!(a.contains("/* hooks */"));
    assert!(a.contains("/* registries / extension points */"));
    assert!(a.contains("GWE_PLUGIN_API_VERSION"));
    assert_eq!(PLUGIN_API_MAJOR, 1);
}
