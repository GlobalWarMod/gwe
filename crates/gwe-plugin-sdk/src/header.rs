//! Generator of the canonical C header `include/gwe_plugin_api.h` (plan 45
//! §7.2/§7.4).
//!
//! The Rust definitions in [`crate::abi`] are the single source of truth: the
//! header text comes from `header_template.h.in`, into which this module
//! injects `GWE_STATIC_ASSERT` checks for every struct size, alignment and
//! field offset computed from the Rust layout (`size_of`, `align_of`,
//! `offset_of!`). A C compiler compiling the header therefore verifies that
//! the hand-written C declarations match the Rust definitions; the
//! `header_is_up_to_date` and `c_abi` integration tests keep the committed
//! `include/gwe_plugin_api.h` in sync.

use std::mem::{align_of, offset_of, size_of};

use crate::abi::{
    GweEngineApi, GweEntityRef, GweEvent, GwePluginDesc, GweSlice, GweSubscribeOpts, GweValue,
    GweValueData, GweVec3,
};

const TEMPLATE: &str = include_str!("header_template.h.in");
const MARKER: &str = "/* @@GENERATED_LAYOUT_ASSERTS@@ */\n";

/// Generate the full contents of `gwe_plugin_api.h`.
pub fn generate_header() -> String {
    let (before, after) = TEMPLATE
        .split_once(MARKER)
        .expect("header template must contain the layout asserts marker");
    let mut out = String::with_capacity(TEMPLATE.len() + 8192);
    out.push_str(before);
    out.push_str("/* Layout checks generated from the Rust definitions (src/abi.rs): */\n");
    write_layout_asserts(&mut out);
    out.push_str(after);
    out
}

fn write_struct(out: &mut String, name: &str, size: usize, align: usize, fields: &[(&str, usize)]) {
    out.push_str(&format!(
        "GWE_STATIC_ASSERT(sizeof({name}) == {size}, \"sizeof({name})\");\n"
    ));
    out.push_str(&format!(
        "GWE_STATIC_ASSERT(_Alignof({name}) == {align}, \"alignment of {name}\");\n"
    ));
    for (field, offset) in fields {
        out.push_str(&format!(
            "GWE_STATIC_ASSERT(offsetof({name}, {field}) == {offset}, \"offsetof({name}, {field})\");\n"
        ));
    }
}

fn write_layout_asserts(out: &mut String) {
    write_struct(
        out,
        "GweSlice",
        size_of::<GweSlice>(),
        align_of::<GweSlice>(),
        &[
            ("ptr", offset_of!(GweSlice, ptr)),
            ("len", offset_of!(GweSlice, len)),
            ("reserved", offset_of!(GweSlice, reserved)),
        ],
    );
    write_struct(
        out,
        "GweVec3",
        size_of::<GweVec3>(),
        align_of::<GweVec3>(),
        &[
            ("x", offset_of!(GweVec3, x)),
            ("y", offset_of!(GweVec3, y)),
            ("z", offset_of!(GweVec3, z)),
        ],
    );
    write_struct(
        out,
        "GweEntityRef",
        size_of::<GweEntityRef>(),
        align_of::<GweEntityRef>(),
        &[
            ("id", offset_of!(GweEntityRef, id)),
            ("generation", offset_of!(GweEntityRef, generation)),
        ],
    );
    write_struct(
        out,
        "GweValueData",
        size_of::<GweValueData>(),
        align_of::<GweValueData>(),
        &[
            ("i", offset_of!(GweValueData, i)),
            ("f", offset_of!(GweValueData, f)),
            ("s", offset_of!(GweValueData, s)),
            ("v3", offset_of!(GweValueData, v3)),
            ("entity", offset_of!(GweValueData, entity)),
        ],
    );
    write_struct(
        out,
        "GweValue",
        size_of::<GweValue>(),
        align_of::<GweValue>(),
        &[
            ("type", offset_of!(GweValue, r#type)),
            ("reserved", offset_of!(GweValue, reserved)),
            ("u", offset_of!(GweValue, u)),
        ],
    );
    write_struct(
        out,
        "GweEvent",
        size_of::<GweEvent>(),
        align_of::<GweEvent>(),
        &[
            ("size", offset_of!(GweEvent, size)),
            ("event_id", offset_of!(GweEvent, event_id)),
            ("subject", offset_of!(GweEvent, subject)),
            ("reserved", offset_of!(GweEvent, reserved)),
            ("args", offset_of!(GweEvent, args)),
            ("argc", offset_of!(GweEvent, argc)),
            ("result", offset_of!(GweEvent, result)),
        ],
    );
    write_struct(
        out,
        "GweSubscribeOpts",
        size_of::<GweSubscribeOpts>(),
        align_of::<GweSubscribeOpts>(),
        &[
            ("size", offset_of!(GweSubscribeOpts, size)),
            ("priority", offset_of!(GweSubscribeOpts, priority)),
            ("flags", offset_of!(GweSubscribeOpts, flags)),
            ("side", offset_of!(GweSubscribeOpts, side)),
            ("once", offset_of!(GweSubscribeOpts, once)),
            ("reserved", offset_of!(GweSubscribeOpts, reserved)),
        ],
    );
    write_struct(
        out,
        "GwePluginDesc",
        size_of::<GwePluginDesc>(),
        align_of::<GwePluginDesc>(),
        &[
            ("abi_major", offset_of!(GwePluginDesc, abi_major)),
            ("size", offset_of!(GwePluginDesc, size)),
            ("api_min", offset_of!(GwePluginDesc, api_min)),
            ("api_built", offset_of!(GwePluginDesc, api_built)),
            ("flags", offset_of!(GwePluginDesc, flags)),
            ("reserved", offset_of!(GwePluginDesc, reserved)),
            ("name", offset_of!(GwePluginDesc, name)),
            ("version", offset_of!(GwePluginDesc, version)),
            ("on_unload", offset_of!(GwePluginDesc, on_unload)),
            ("on_sim_start", offset_of!(GwePluginDesc, on_sim_start)),
            ("on_sim_tick", offset_of!(GwePluginDesc, on_sim_tick)),
            ("on_save", offset_of!(GwePluginDesc, on_save)),
            ("on_load", offset_of!(GwePluginDesc, on_load)),
            ("on_event", offset_of!(GwePluginDesc, on_event)),
        ],
    );
    write_struct(
        out,
        "GweEngineApi",
        size_of::<GweEngineApi>(),
        align_of::<GweEngineApi>(),
        &[
            ("abi_major", offset_of!(GweEngineApi, abi_major)),
            ("size", offset_of!(GweEngineApi, size)),
            ("api_version", offset_of!(GweEngineApi, api_version)),
            ("reserved", offset_of!(GweEngineApi, reserved)),
            ("log", offset_of!(GweEngineApi, log)),
            ("log_set_level", offset_of!(GweEngineApi, log_set_level)),
            ("addon_id", offset_of!(GweEngineApi, addon_id)),
            ("addon_version", offset_of!(GweEngineApi, addon_version)),
            ("addon_dir", offset_of!(GweEngineApi, addon_dir)),
            ("engine_build_id", offset_of!(GweEngineApi, engine_build_id)),
            (
                "plugin_api_version",
                offset_of!(GweEngineApi, plugin_api_version),
            ),
            ("is_main_thread", offset_of!(GweEngineApi, is_main_thread)),
            ("is_debug_log", offset_of!(GweEngineApi, is_debug_log)),
            ("event_id", offset_of!(GweEngineApi, event_id)),
            ("event_declare", offset_of!(GweEngineApi, event_declare)),
            ("event_subscribe", offset_of!(GweEngineApi, event_subscribe)),
            (
                "event_subscribe_ex",
                offset_of!(GweEngineApi, event_subscribe_ex),
            ),
            (
                "event_unsubscribe",
                offset_of!(GweEngineApi, event_unsubscribe),
            ),
            ("event_emit", offset_of!(GweEngineApi, event_emit)),
            (
                "event_has_subscribers",
                offset_of!(GweEngineApi, event_has_subscribers),
            ),
            ("hook_register", offset_of!(GweEngineApi, hook_register)),
            ("hook_unregister", offset_of!(GweEngineApi, hook_unregister)),
            (
                "hook_point_exists",
                offset_of!(GweEngineApi, hook_point_exists),
            ),
            ("registry_get", offset_of!(GweEngineApi, registry_get)),
            ("registry_list", offset_of!(GweEngineApi, registry_list)),
            (
                "registry_register",
                offset_of!(GweEngineApi, registry_register),
            ),
            ("registry_patch", offset_of!(GweEngineApi, registry_patch)),
            ("registry_remove", offset_of!(GweEngineApi, registry_remove)),
            ("registry_define", offset_of!(GweEngineApi, registry_define)),
            ("registry_schema", offset_of!(GweEngineApi, registry_schema)),
            (
                "registry_on_change",
                offset_of!(GweEngineApi, registry_on_change),
            ),
        ],
    );
}
