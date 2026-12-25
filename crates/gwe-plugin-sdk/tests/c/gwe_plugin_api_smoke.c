/*
 * gwe_plugin_api_smoke.c — compile-time and runtime smoke test of the GWE
 * Plugin API v1 C header (plan 45 API-0 acceptance: the C fixture compiles and
 * its `_Static_assert` layout checks pass).
 *
 * The layout numbers below are hard-coded independently of the generated
 * asserts in the header, so the test verifies both the header generator and
 * the Rust `#[repr(C)]` definitions at the same time.
 */
#include "gwe_plugin_api.h"

#include <stdio.h>

/* --- constants ----------------------------------------------------------- */
GWE_STATIC_ASSERT(GWE_PLUGIN_API_MAJOR == 1u, "GWE_PLUGIN_API_MAJOR");
GWE_STATIC_ASSERT(GWE_PLUGIN_API_MINOR == 0u, "GWE_PLUGIN_API_MINOR");
GWE_STATIC_ASSERT(GWE_PLUGIN_API_PATCH == 0u, "GWE_PLUGIN_API_PATCH");
GWE_STATIC_ASSERT(GWE_PLUGIN_API_VERSION == (1u << 22), "GWE_PLUGIN_API_VERSION packing");
GWE_STATIC_ASSERT(GWE_MAKE_VERSION(1u, 2u, 3u) == ((1u << 22) | (2u << 12) | 3u), "GWE_MAKE_VERSION");
GWE_STATIC_ASSERT(GWE_OK == 0, "GWE_OK");
GWE_STATIC_ASSERT(GWE_ERROR == -1, "GWE_ERROR");
GWE_STATIC_ASSERT(GWE_ERROR_VERSION_MISMATCH == -2, "version mismatch code");
GWE_STATIC_ASSERT(GWE_ERROR_NOT_MAIN_THREAD == -3, "not main thread code");
GWE_STATIC_ASSERT(GWE_ERROR_INVALID_ARGUMENT == -4, "invalid argument code");
GWE_STATIC_ASSERT(GWE_ERROR_ACCESS_DENIED == -5, "access denied code");
GWE_STATIC_ASSERT(GWE_ERROR_NOT_FOUND == -6, "not found code");
GWE_STATIC_ASSERT(GWE_ERROR_NOT_SUPPORTED == -7, "not supported code");
GWE_STATIC_ASSERT(GWE_ERROR_INVALID_STATE == -8, "invalid state code");
GWE_STATIC_ASSERT(GWE_ERROR_CRASHED == -9, "crashed code");
GWE_STATIC_ASSERT(GWE_ERROR_BUDGET_EXCEEDED == -10, "budget exceeded code");
GWE_STATIC_ASSERT(GWE_ERROR_UNTRUSTED == -11, "untrusted code");
GWE_STATIC_ASSERT(sizeof(GweResult) == 4, "sizeof(GweResult)");
GWE_STATIC_ASSERT(GWE_VALUE_NIL == 0u && GWE_VALUE_VEC3 == 9u, "GweValue type ids");
GWE_STATIC_ASSERT(GWE_EVENT_FLAG_HAS_RESULT == 1u && GWE_EVENT_FLAG_BATCH == 2u && GWE_EVENT_FLAG_CRITICAL == 4u, "event flags");
GWE_STATIC_ASSERT(GWE_HOOK_BEFORE == 0u && GWE_HOOK_AFTER == 1u && GWE_HOOK_AROUND == 2u && GWE_HOOK_REPLACE == 3u, "hook kinds");
GWE_STATIC_ASSERT(GWE_SIDE_SHARED == 0u && GWE_SIDE_CLIENT == 1u && GWE_SIDE_SERVER == 2u, "sides");
GWE_STATIC_ASSERT(GWE_SUB_FLAG_ONCE == 1u && GWE_SUB_FLAG_BATCH == 2u, "subscription flags");
GWE_STATIC_ASSERT(GWE_CAP_FS_WRITE == (1u << 0), "cap fs_write");
GWE_STATIC_ASSERT(GWE_CAP_NATIVE == (1u << 10), "cap native");
GWE_STATIC_ASSERT(GWE_CAP_TOOLS == (1u << 12), "cap tools");
GWE_STATIC_ASSERT(GWE_PATCH_SET == 0u && GWE_PATCH_REPLACE == 5u, "patch ops");
GWE_STATIC_ASSERT(GWE_DIR_ADDON == 0u && GWE_DIR_PROFILE == 2u, "addon dir scopes");

/* --- struct sizes and alignment ----------------------------------------- */
GWE_STATIC_ASSERT(sizeof(GweSlice) == 16, "sizeof(GweSlice)");
GWE_STATIC_ASSERT(_Alignof(GweSlice) == 8, "alignof(GweSlice)");
GWE_STATIC_ASSERT(sizeof(GweVec3) == 12, "sizeof(GweVec3)");
GWE_STATIC_ASSERT(_Alignof(GweVec3) == 4, "alignof(GweVec3)");
GWE_STATIC_ASSERT(sizeof(GweEntityRef) == 8, "sizeof(GweEntityRef)");
GWE_STATIC_ASSERT(sizeof(GweValueData) == 16, "sizeof(GweValueData)");
GWE_STATIC_ASSERT(_Alignof(GweValueData) == 8, "alignof(GweValueData)");
GWE_STATIC_ASSERT(sizeof(GweValue) == 24, "sizeof(GweValue)");
GWE_STATIC_ASSERT(_Alignof(GweValue) == 8, "alignof(GweValue)");
GWE_STATIC_ASSERT(sizeof(GweEvent) == 32, "sizeof(GweEvent)");
GWE_STATIC_ASSERT(_Alignof(GweEvent) == 8, "alignof(GweEvent)");
GWE_STATIC_ASSERT(sizeof(GweSubscribeOpts) == 24, "sizeof(GweSubscribeOpts)");
GWE_STATIC_ASSERT(sizeof(GwePluginDesc) == 88, "sizeof(GwePluginDesc)");
GWE_STATIC_ASSERT(_Alignof(GwePluginDesc) == 8, "alignof(GwePluginDesc)");
GWE_STATIC_ASSERT(sizeof(GweEngineApi) == 232, "sizeof(GweEngineApi)");
GWE_STATIC_ASSERT(_Alignof(GweEngineApi) == 8, "alignof(GweEngineApi)");

/* --- field offsets: GweSlice / GweValueData / GweValue ------------------- */
GWE_STATIC_ASSERT(offsetof(GweSlice, ptr) == 0, "GweSlice.ptr");
GWE_STATIC_ASSERT(offsetof(GweSlice, len) == 8, "GweSlice.len");
GWE_STATIC_ASSERT(offsetof(GweSlice, reserved) == 12, "GweSlice.reserved");
GWE_STATIC_ASSERT(offsetof(GweVec3, x) == 0 && offsetof(GweVec3, y) == 4 && offsetof(GweVec3, z) == 8, "GweVec3 offsets");
GWE_STATIC_ASSERT(offsetof(GweEntityRef, id) == 0 && offsetof(GweEntityRef, generation) == 4, "GweEntityRef offsets");
GWE_STATIC_ASSERT(offsetof(GweValueData, i) == 0 && offsetof(GweValueData, f) == 0, "GweValueData scalar offsets");
GWE_STATIC_ASSERT(offsetof(GweValueData, s) == 0 && offsetof(GweValueData, v3) == 0 && offsetof(GweValueData, entity) == 0, "GweValueData offsets");
GWE_STATIC_ASSERT(offsetof(GweValue, type) == 0, "GweValue.type");
GWE_STATIC_ASSERT(offsetof(GweValue, reserved) == 4, "GweValue.reserved");
GWE_STATIC_ASSERT(offsetof(GweValue, u) == 8, "GweValue.u");

/* --- field offsets: GweEvent / GweSubscribeOpts / GwePluginDesc ---------- */
GWE_STATIC_ASSERT(offsetof(GweEvent, size) == 0, "GweEvent.size");
GWE_STATIC_ASSERT(offsetof(GweEvent, event_id) == 4, "GweEvent.event_id");
GWE_STATIC_ASSERT(offsetof(GweEvent, subject) == 8, "GweEvent.subject");
GWE_STATIC_ASSERT(offsetof(GweEvent, reserved) == 12, "GweEvent.reserved");
GWE_STATIC_ASSERT(offsetof(GweEvent, args) == 16, "GweEvent.args");
GWE_STATIC_ASSERT(offsetof(GweEvent, argc) == 24, "GweEvent.argc");
GWE_STATIC_ASSERT(offsetof(GweEvent, result) == 28, "GweEvent.result");
GWE_STATIC_ASSERT(offsetof(GweSubscribeOpts, size) == 0, "GweSubscribeOpts.size");
GWE_STATIC_ASSERT(offsetof(GweSubscribeOpts, priority) == 4, "GweSubscribeOpts.priority");
GWE_STATIC_ASSERT(offsetof(GweSubscribeOpts, flags) == 8, "GweSubscribeOpts.flags");
GWE_STATIC_ASSERT(offsetof(GweSubscribeOpts, side) == 12, "GweSubscribeOpts.side");
GWE_STATIC_ASSERT(offsetof(GweSubscribeOpts, once) == 16, "GweSubscribeOpts.once");
GWE_STATIC_ASSERT(offsetof(GweSubscribeOpts, reserved) == 20, "GweSubscribeOpts.reserved");
GWE_STATIC_ASSERT(offsetof(GwePluginDesc, abi_major) == 0, "GwePluginDesc.abi_major");
GWE_STATIC_ASSERT(offsetof(GwePluginDesc, size) == 4, "GwePluginDesc.size");
GWE_STATIC_ASSERT(offsetof(GwePluginDesc, api_min) == 8, "GwePluginDesc.api_min");
GWE_STATIC_ASSERT(offsetof(GwePluginDesc, api_built) == 12, "GwePluginDesc.api_built");
GWE_STATIC_ASSERT(offsetof(GwePluginDesc, flags) == 16, "GwePluginDesc.flags");
GWE_STATIC_ASSERT(offsetof(GwePluginDesc, reserved) == 20, "GwePluginDesc.reserved");
GWE_STATIC_ASSERT(offsetof(GwePluginDesc, name) == 24, "GwePluginDesc.name");
GWE_STATIC_ASSERT(offsetof(GwePluginDesc, version) == 32, "GwePluginDesc.version");
GWE_STATIC_ASSERT(offsetof(GwePluginDesc, on_unload) == 40, "GwePluginDesc.on_unload");
GWE_STATIC_ASSERT(offsetof(GwePluginDesc, on_sim_start) == 48, "GwePluginDesc.on_sim_start");
GWE_STATIC_ASSERT(offsetof(GwePluginDesc, on_sim_tick) == 56, "GwePluginDesc.on_sim_tick");
GWE_STATIC_ASSERT(offsetof(GwePluginDesc, on_save) == 64, "GwePluginDesc.on_save");
GWE_STATIC_ASSERT(offsetof(GwePluginDesc, on_load) == 72, "GwePluginDesc.on_load");
GWE_STATIC_ASSERT(offsetof(GwePluginDesc, on_event) == 80, "GwePluginDesc.on_event");

/* --- field offsets: GweEngineApi ----------------------------------------- */
GWE_STATIC_ASSERT(offsetof(GweEngineApi, abi_major) == 0, "GweEngineApi.abi_major");
GWE_STATIC_ASSERT(offsetof(GweEngineApi, size) == 4, "GweEngineApi.size");
GWE_STATIC_ASSERT(offsetof(GweEngineApi, api_version) == 8, "GweEngineApi.api_version");
GWE_STATIC_ASSERT(offsetof(GweEngineApi, reserved) == 12, "GweEngineApi.reserved");
GWE_STATIC_ASSERT(offsetof(GweEngineApi, log) == 16, "GweEngineApi.log");
GWE_STATIC_ASSERT(offsetof(GweEngineApi, log_set_level) == 24, "GweEngineApi.log_set_level");
GWE_STATIC_ASSERT(offsetof(GweEngineApi, addon_id) == 32, "GweEngineApi.addon_id");
GWE_STATIC_ASSERT(offsetof(GweEngineApi, addon_version) == 40, "GweEngineApi.addon_version");
GWE_STATIC_ASSERT(offsetof(GweEngineApi, addon_dir) == 48, "GweEngineApi.addon_dir");
GWE_STATIC_ASSERT(offsetof(GweEngineApi, engine_build_id) == 56, "GweEngineApi.engine_build_id");
GWE_STATIC_ASSERT(offsetof(GweEngineApi, plugin_api_version) == 64, "GweEngineApi.plugin_api_version");
GWE_STATIC_ASSERT(offsetof(GweEngineApi, is_main_thread) == 72, "GweEngineApi.is_main_thread");
GWE_STATIC_ASSERT(offsetof(GweEngineApi, is_debug_log) == 80, "GweEngineApi.is_debug_log");
GWE_STATIC_ASSERT(offsetof(GweEngineApi, event_id) == 88, "GweEngineApi.event_id");
GWE_STATIC_ASSERT(offsetof(GweEngineApi, event_declare) == 96, "GweEngineApi.event_declare");
GWE_STATIC_ASSERT(offsetof(GweEngineApi, event_subscribe) == 104, "GweEngineApi.event_subscribe");
GWE_STATIC_ASSERT(offsetof(GweEngineApi, event_subscribe_ex) == 112, "GweEngineApi.event_subscribe_ex");
GWE_STATIC_ASSERT(offsetof(GweEngineApi, event_unsubscribe) == 120, "GweEngineApi.event_unsubscribe");
GWE_STATIC_ASSERT(offsetof(GweEngineApi, event_emit) == 128, "GweEngineApi.event_emit");
GWE_STATIC_ASSERT(offsetof(GweEngineApi, event_has_subscribers) == 136, "GweEngineApi.event_has_subscribers");
GWE_STATIC_ASSERT(offsetof(GweEngineApi, hook_register) == 144, "GweEngineApi.hook_register");
GWE_STATIC_ASSERT(offsetof(GweEngineApi, hook_unregister) == 152, "GweEngineApi.hook_unregister");
GWE_STATIC_ASSERT(offsetof(GweEngineApi, hook_point_exists) == 160, "GweEngineApi.hook_point_exists");
GWE_STATIC_ASSERT(offsetof(GweEngineApi, registry_get) == 168, "GweEngineApi.registry_get");
GWE_STATIC_ASSERT(offsetof(GweEngineApi, registry_list) == 176, "GweEngineApi.registry_list");
GWE_STATIC_ASSERT(offsetof(GweEngineApi, registry_register) == 184, "GweEngineApi.registry_register");
GWE_STATIC_ASSERT(offsetof(GweEngineApi, registry_patch) == 192, "GweEngineApi.registry_patch");
GWE_STATIC_ASSERT(offsetof(GweEngineApi, registry_remove) == 200, "GweEngineApi.registry_remove");
GWE_STATIC_ASSERT(offsetof(GweEngineApi, registry_define) == 208, "GweEngineApi.registry_define");
GWE_STATIC_ASSERT(offsetof(GweEngineApi, registry_schema) == 216, "GweEngineApi.registry_schema");
GWE_STATIC_ASSERT(offsetof(GweEngineApi, registry_on_change) == 224, "GweEngineApi.registry_on_change");

static void GWE_CALL smoke_log(GwePlugin* self, uint32_t level, const char* msg, uint32_t len) {
    (void)self;
    (void)level;
    (void)msg;
    (void)len;
}

static GweResult GWE_CALL smoke_unsubscribe(GwePlugin* self, GweSubscriptionId subscription) {
    (void)self;
    (void)subscription;
    return GWE_OK;
}

static GweResult GWE_CALL smoke_registry_list(GwePlugin* self, const char* registry, uint32_t reg_len, uint32_t* out_count) {
    (void)self;
    (void)registry;
    (void)reg_len;
    if (out_count != 0) {
        *out_count = 0u;
    }
    return GWE_OK;
}

int main(void) {
    GweEngineApi api = {0};
    api.abi_major = GWE_PLUGIN_API_MAJOR;
    api.size = (uint32_t)sizeof(GweEngineApi);
    api.api_version = GWE_PLUGIN_API_VERSION;
    api.log = smoke_log;
    api.event_unsubscribe = smoke_unsubscribe;
    api.registry_list = smoke_registry_list;

    /* GWE_API_HAS checks offset + field size against api->size. */
    if (!GWE_API_HAS(&api, log)) return 1;
    if (!GWE_API_HAS(&api, registry_on_change)) return 2;
    if (GWE_API_HAS((const GweEngineApi*)0, log)) return 3;
    GweEngineApi partial = {0};
    partial.size = (uint32_t)offsetof(GweEngineApi, registry_on_change);
    if (GWE_API_HAS(&partial, registry_on_change)) return 4;
    if (!GWE_API_HAS(&partial, hook_point_exists)) return 5;
    partial.size = (uint32_t)offsetof(GweEngineApi, log);
    if (GWE_API_HAS(&partial, log)) return 6;
    if (GWE_API_HAS(&partial, log_set_level)) return 7;

    GwePluginDesc desc = {0};
    desc.abi_major = GWE_PLUGIN_API_MAJOR;
    desc.size = (uint32_t)sizeof(GwePluginDesc);
    desc.api_min = GWE_PLUGIN_API_VERSION;
    desc.api_built = GWE_PLUGIN_API_VERSION;
    desc.name = "smoke";
    desc.version = "1.0.0";
    desc.on_unload = 0;
    if (desc.size != 88u) return 8;

    GweSubscribeOpts opts = {0};
    opts.size = (uint32_t)sizeof(GweSubscribeOpts);
    opts.flags = GWE_SUB_FLAG_ONCE;
    opts.side = GWE_SIDE_SHARED;
    if (opts.size != 24u) return 9;

    GweValue value = {0};
    value.type = GWE_VALUE_INT;
    value.u.i = 42;
    if (value.type != GWE_VALUE_INT || value.u.i != 42) return 10;

    GweSlice slice = {0};
    slice.len = 3u;
    GweValue text = {0};
    text.type = GWE_VALUE_STR;
    text.u.s = slice;
    if (text.u.s.len != 3u) return 11;

    GweValue vec = {0};
    vec.type = GWE_VALUE_VEC3;
    vec.u.v3.x = 1.0f;
    vec.u.v3.y = 2.0f;
    vec.u.v3.z = 3.0f;
    if (vec.u.v3.z != 3.0f) return 12;

    GweEvent event = {0};
    event.size = (uint32_t)sizeof(GweEvent);
    event.event_id = 7u;
    event.subject = 9u;
    event.argc = 1u;
    event.args = &value;
    event.result = GWE_OK;
    if (event.size != 32u || event.args[0].u.i != 42) return 13;

    printf("GWE C ABI SMOKE OK (sizeof(GweEngineApi)=%u, sizeof(GwePluginDesc)=%u, sizeof(GweValue)=%u)\n",
           (unsigned)sizeof(GweEngineApi),
           (unsigned)sizeof(GwePluginDesc),
           (unsigned)sizeof(GweValue));
    return 0;
}
