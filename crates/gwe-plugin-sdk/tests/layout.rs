use std::mem::{align_of, offset_of, size_of};

use gwe_plugin_sdk::abi::*;

#[test]
fn version_constants_and_packing() {
    assert_eq!(PLUGIN_API_MAJOR, 1);
    assert_eq!(PLUGIN_API_MINOR, 0);
    assert_eq!(PLUGIN_API_PATCH, 0);
    assert_eq!(PLUGIN_API_VERSION, make_version(1, 0, 0));
    assert_eq!(PLUGIN_API_VERSION, 1u32 << 22);
    assert_eq!(make_version(1, 2, 3), (1 << 22) | (2 << 12) | 3);
    assert_eq!(make_version(0x3ff, 0x3ff, 0xfff), u32::MAX);
    assert_eq!(PLUGIN_INIT_SYMBOL, "gwe_plugin_init");
    assert_eq!(PLUGIN_API_BUILT_SYMBOL, "gwe_plugin_api_built");
}

#[test]
fn result_codes_stable() {
    assert_eq!(GWE_OK, 0);
    let codes = [
        GWE_ERROR,
        GWE_ERROR_VERSION_MISMATCH,
        GWE_ERROR_NOT_MAIN_THREAD,
        GWE_ERROR_INVALID_ARGUMENT,
        GWE_ERROR_ACCESS_DENIED,
        GWE_ERROR_NOT_FOUND,
        GWE_ERROR_NOT_SUPPORTED,
        GWE_ERROR_INVALID_STATE,
        GWE_ERROR_CRASHED,
        GWE_ERROR_BUDGET_EXCEEDED,
        GWE_ERROR_UNTRUSTED,
    ];
    let mut sorted = codes.to_vec();
    sorted.sort();
    sorted.dedup();
    assert_eq!(sorted.len(), codes.len(), "result codes must be unique");
    assert_eq!(GWE_ERROR, -1);
    assert_eq!(GWE_ERROR_VERSION_MISMATCH, -2);
    assert_eq!(GWE_ERROR_UNTRUSTED, -11);
}

#[test]
fn flag_and_id_constants() {
    assert_eq!(
        [GWE_VALUE_NIL, GWE_VALUE_BOOL, GWE_VALUE_INT, GWE_VALUE_FLOAT, GWE_VALUE_STR, GWE_VALUE_BYTES, GWE_VALUE_ARRAY, GWE_VALUE_MAP, GWE_VALUE_ENTITY, GWE_VALUE_VEC3],
        [0, 1, 2, 3, 4, 5, 6, 7, 8, 9]
    );
    assert_eq!(GWE_EVENT_FLAG_HAS_RESULT | GWE_EVENT_FLAG_BATCH | GWE_EVENT_FLAG_CRITICAL, 0b111);
    assert_eq!([GWE_HOOK_BEFORE, GWE_HOOK_AFTER, GWE_HOOK_AROUND, GWE_HOOK_REPLACE], [0, 1, 2, 3]);
    assert_eq!([GWE_SIDE_SHARED, GWE_SIDE_CLIENT, GWE_SIDE_SERVER], [0, 1, 2]);
    assert_eq!(GWE_SUB_FLAG_ONCE | GWE_SUB_FLAG_BATCH, 0b11);
    assert_eq!(GWE_PATCH_SET, 0);
    assert_eq!(GWE_PATCH_REPLACE, 5);
    assert_eq!([GWE_DIR_ADDON, GWE_DIR_ADDON_DATA, GWE_DIR_PROFILE], [0, 1, 2]);
    let caps = [
        GWE_CAP_FS_WRITE, GWE_CAP_FS_OUTSIDE, GWE_CAP_NET, GWE_CAP_PROCESS, GWE_CAP_FFI,
        GWE_CAP_INPUT, GWE_CAP_UI, GWE_CAP_CONSOLE, GWE_CAP_SAVE, GWE_CAP_THREADS,
        GWE_CAP_NATIVE, GWE_CAP_RENDER, GWE_CAP_TOOLS,
    ];
    let mut bits = 0u32;
    for cap in caps {
        assert_eq!(cap.count_ones(), 1);
        assert_eq!(bits & cap, 0, "capability bits must be unique");
        bits |= cap;
    }
    assert_eq!(bits, 0x1fff);
}

#[test]
fn scalar_struct_layouts() {
    assert_eq!(size_of::<GweSlice>(), 16);
    assert_eq!(align_of::<GweSlice>(), 8);
    assert_eq!(offset_of!(GweSlice, ptr), 0);
    assert_eq!(offset_of!(GweSlice, len), 8);
    assert_eq!(offset_of!(GweSlice, reserved), 12);
    assert_eq!(size_of::<GweVec3>(), 12);
    assert_eq!(align_of::<GweVec3>(), 4);
    assert_eq!(offset_of!(GweVec3, x), 0);
    assert_eq!(offset_of!(GweVec3, y), 4);
    assert_eq!(offset_of!(GweVec3, z), 8);
    assert_eq!(size_of::<GweEntityRef>(), 8);
    assert_eq!(offset_of!(GweEntityRef, id), 0);
    assert_eq!(offset_of!(GweEntityRef, generation), 4);
    assert_eq!(size_of::<GweValueData>(), 16);
    assert_eq!(align_of::<GweValueData>(), 8);
    assert_eq!(offset_of!(GweValueData, i), 0);
    assert_eq!(offset_of!(GweValueData, f), 0);
    assert_eq!(offset_of!(GweValueData, s), 0);
    assert_eq!(offset_of!(GweValueData, v3), 0);
    assert_eq!(offset_of!(GweValueData, entity), 0);
}

#[test]
fn gwe_value_layout_and_constructors() {
    assert_eq!(size_of::<GweValue>(), 24);
    assert_eq!(align_of::<GweValue>(), 8);
    assert_eq!(offset_of!(GweValue, r#type), 0);
    assert_eq!(offset_of!(GweValue, reserved), 4);
    assert_eq!(offset_of!(GweValue, u), 8);
    assert_eq!(GweValue::SIZE, 24);

    let nil = GweValue::nil();
    assert_eq!(nil.r#type, GWE_VALUE_NIL);
    assert!(nil.is_nil());
    assert_eq!(nil.reserved, 0);
    assert_eq!(GweValue::default().r#type, GWE_VALUE_NIL);

    let b = GweValue::bool_value(true);
    assert_eq!(b.r#type, GWE_VALUE_BOOL);
    assert_eq!(b.reserved, 0);
    assert_eq!(unsafe { b.u.i }, 1);
    assert_eq!(unsafe { GweValue::bool_value(false).u.i }, 0);

    let i = GweValue::int(-7);
    assert_eq!(i.r#type, GWE_VALUE_INT);
    assert_eq!(unsafe { i.u.i }, -7);

    let f = GweValue::float(1.5);
    assert_eq!(f.r#type, GWE_VALUE_FLOAT);
    assert_eq!(unsafe { f.u.f }, 1.5);

    let s = GweValue::string(std::ptr::null(), 0);
    assert_eq!(s.r#type, GWE_VALUE_STR);
    assert_eq!(unsafe { s.u.s.len }, 0);
    assert_eq!(unsafe { s.u.s.reserved }, 0);
    assert!(!s.is_nil());

    let v = GweValue::vec3(1.0, 2.0, 3.0);
    assert_eq!(v.r#type, GWE_VALUE_VEC3);
    assert_eq!(unsafe { v.u.v3 }, GweVec3 { x: 1.0, y: 2.0, z: 3.0 });
    assert_eq!(GweSlice::empty().len, 0);
    assert_eq!(GweSlice::default().len, 0);
    assert_eq!(GweEntityRef::default(), GweEntityRef { id: 0, generation: 0 });
}

#[test]
fn gwe_event_and_subscribe_opts_layout() {
    assert_eq!(size_of::<GweEvent>(), 32);
    assert_eq!(align_of::<GweEvent>(), 8);
    assert_eq!(GweEvent::SIZE, 32);
    assert_eq!(offset_of!(GweEvent, size), 0);
    assert_eq!(offset_of!(GweEvent, event_id), 4);
    assert_eq!(offset_of!(GweEvent, subject), 8);
    assert_eq!(offset_of!(GweEvent, reserved), 12);
    assert_eq!(offset_of!(GweEvent, args), 16);
    assert_eq!(offset_of!(GweEvent, argc), 24);
    assert_eq!(offset_of!(GweEvent, result), 28);
    let event = GweEvent {
        size: GweEvent::SIZE,
        event_id: 1,
        subject: 2,
        reserved: 0,
        args: std::ptr::null(),
        argc: 0,
        result: GWE_OK,
    };
    assert_eq!(event.size, 32);

    assert_eq!(size_of::<GweSubscribeOpts>(), 24);
    assert_eq!(align_of::<GweSubscribeOpts>(), 4);
    assert_eq!(GweSubscribeOpts::SIZE, 24);
    assert_eq!(offset_of!(GweSubscribeOpts, size), 0);
    assert_eq!(offset_of!(GweSubscribeOpts, priority), 4);
    assert_eq!(offset_of!(GweSubscribeOpts, flags), 8);
    assert_eq!(offset_of!(GweSubscribeOpts, side), 12);
    assert_eq!(offset_of!(GweSubscribeOpts, once), 16);
    assert_eq!(offset_of!(GweSubscribeOpts, reserved), 20);
    let opts = GweSubscribeOpts::new();
    assert_eq!(opts.size, 24);
    assert_eq!(opts.priority, 0);
    assert_eq!(opts.flags, 0);
    assert_eq!(opts.side, GWE_SIDE_SHARED);
    assert_eq!(opts.once, 0);
    assert_eq!(opts.reserved, 0);
    assert_eq!(GweSubscribeOpts::default().size, 24);
}

#[test]
fn gwe_plugin_desc_layout_and_defaults() {
    assert_eq!(size_of::<GwePluginDesc>(), 88);
    assert_eq!(align_of::<GwePluginDesc>(), 8);
    assert_eq!(GwePluginDesc::SIZE, 88);
    assert_eq!(offset_of!(GwePluginDesc, abi_major), 0);
    assert_eq!(offset_of!(GwePluginDesc, size), 4);
    assert_eq!(offset_of!(GwePluginDesc, api_min), 8);
    assert_eq!(offset_of!(GwePluginDesc, api_built), 12);
    assert_eq!(offset_of!(GwePluginDesc, flags), 16);
    assert_eq!(offset_of!(GwePluginDesc, reserved), 20);
    assert_eq!(offset_of!(GwePluginDesc, name), 24);
    assert_eq!(offset_of!(GwePluginDesc, version), 32);
    assert_eq!(offset_of!(GwePluginDesc, on_unload), 40);
    assert_eq!(offset_of!(GwePluginDesc, on_sim_start), 48);
    assert_eq!(offset_of!(GwePluginDesc, on_sim_tick), 56);
    assert_eq!(offset_of!(GwePluginDesc, on_save), 64);
    assert_eq!(offset_of!(GwePluginDesc, on_load), 72);
    assert_eq!(offset_of!(GwePluginDesc, on_event), 80);

    let desc = GwePluginDesc::new();
    assert_eq!(desc.abi_major, PLUGIN_API_MAJOR);
    assert_eq!(desc.size, 88);
    assert_eq!(desc.api_min, PLUGIN_API_VERSION);
    assert_eq!(desc.api_built, PLUGIN_API_VERSION);
    assert_eq!(desc.flags, 0);
    assert_eq!(desc.reserved, 0);
    assert!(desc.name.is_null());
    assert!(desc.version.is_null());
    assert!(desc.on_unload.is_none());
    assert!(desc.on_sim_start.is_none());
    assert!(desc.on_sim_tick.is_none());
    assert!(desc.on_save.is_none());
    assert!(desc.on_load.is_none());
    assert!(desc.on_event.is_none());
    assert_eq!(GwePluginDesc::default().size, 88);
}

#[test]
fn gwe_engine_api_layout() {
    assert_eq!(size_of::<GweEngineApi>(), 232);
    assert_eq!(align_of::<GweEngineApi>(), 8);
    assert_eq!(GweEngineApi::SIZE, 232);
    assert_eq!(offset_of!(GweEngineApi, abi_major), 0);
    assert_eq!(offset_of!(GweEngineApi, size), 4);
    assert_eq!(offset_of!(GweEngineApi, api_version), 8);
    assert_eq!(offset_of!(GweEngineApi, reserved), 12);
    assert_eq!(offset_of!(GweEngineApi, log), 16);
    assert_eq!(offset_of!(GweEngineApi, log_set_level), 24);
    assert_eq!(offset_of!(GweEngineApi, addon_id), 32);
    assert_eq!(offset_of!(GweEngineApi, addon_version), 40);
    assert_eq!(offset_of!(GweEngineApi, addon_dir), 48);
    assert_eq!(offset_of!(GweEngineApi, engine_build_id), 56);
    assert_eq!(offset_of!(GweEngineApi, plugin_api_version), 64);
    assert_eq!(offset_of!(GweEngineApi, is_main_thread), 72);
    assert_eq!(offset_of!(GweEngineApi, is_debug_log), 80);
    assert_eq!(offset_of!(GweEngineApi, event_id), 88);
    assert_eq!(offset_of!(GweEngineApi, event_declare), 96);
    assert_eq!(offset_of!(GweEngineApi, event_subscribe), 104);
    assert_eq!(offset_of!(GweEngineApi, event_subscribe_ex), 112);
    assert_eq!(offset_of!(GweEngineApi, event_unsubscribe), 120);
    assert_eq!(offset_of!(GweEngineApi, event_emit), 128);
    assert_eq!(offset_of!(GweEngineApi, event_has_subscribers), 136);
    assert_eq!(offset_of!(GweEngineApi, hook_register), 144);
    assert_eq!(offset_of!(GweEngineApi, hook_unregister), 152);
    assert_eq!(offset_of!(GweEngineApi, hook_point_exists), 160);
    assert_eq!(offset_of!(GweEngineApi, registry_get), 168);
    assert_eq!(offset_of!(GweEngineApi, registry_list), 176);
    assert_eq!(offset_of!(GweEngineApi, registry_register), 184);
    assert_eq!(offset_of!(GweEngineApi, registry_patch), 192);
    assert_eq!(offset_of!(GweEngineApi, registry_remove), 200);
    assert_eq!(offset_of!(GweEngineApi, registry_define), 208);
    assert_eq!(offset_of!(GweEngineApi, registry_schema), 216);
    assert_eq!(offset_of!(GweEngineApi, registry_on_change), 224);

    let api = GweEngineApi {
        abi_major: PLUGIN_API_MAJOR,
        size: GweEngineApi::SIZE,
        api_version: PLUGIN_API_VERSION,
        reserved: 0,
        log: None,
        log_set_level: None,
        addon_id: None,
        addon_version: None,
        addon_dir: None,
        engine_build_id: None,
        plugin_api_version: None,
        is_main_thread: None,
        is_debug_log: None,
        event_id: None,
        event_declare: None,
        event_subscribe: None,
        event_subscribe_ex: None,
        event_unsubscribe: None,
        event_emit: None,
        event_has_subscribers: None,
        hook_register: None,
        hook_unregister: None,
        hook_point_exists: None,
        registry_get: None,
        registry_list: None,
        registry_register: None,
        registry_patch: None,
        registry_remove: None,
        registry_define: None,
        registry_schema: None,
        registry_on_change: None,
    };
    assert_eq!(api.size, 232);
    assert_eq!(api.abi_major, 1);
}

#[test]
fn callback_types_accept_c_functions() {
    extern "C" fn on_unload(_self: *mut GwePlugin, _api: *const GweEngineApi) {}
    extern "C" fn on_save(_self: *mut GwePlugin, _api: *const GweEngineApi) -> GweResult {
        GWE_OK
    }
    let mut desc = GwePluginDesc::new();
    desc.on_unload = Some(on_unload);
    desc.on_save = Some(on_save);
    assert!(desc.on_unload.is_some());
    assert!(desc.on_save.is_some());
    let f = desc.on_save.unwrap();
    assert_eq!(f(std::ptr::null_mut(), std::ptr::null()), GWE_OK);
}
