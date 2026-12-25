/*
 * gwe_plugin_api.h — GWE native plugin C ABI v1 (plan 45 §7, stage API-0).
 *
 * GENERATED FILE. Single source of truth: crates/gwe-plugin-sdk/src/abi.rs
 * (regenerate with `cargo run -p gwe-plugin-sdk --bin gwe-plugin-sdk-gen`).
 * Do not edit by hand.
 *
 * Rules of the ABI:
 *  - C types only (stdint.h / stddef.h); no C++ types, exceptions or STL.
 *  - Functions are only appended to GweEngineApi; a plugin checks optional
 *    fields with GWE_API_HAS(api, field).
 *  - Structs with a `size` field are read up to min(size, sizeof(...)).
 *  - `reserved` fields and unknown flag bits must be 0; non-zero values are
 *    rejected with GWE_ERROR_INVALID_ARGUMENT.
 *  - Memory: caller allocates, callee fills; strings are UTF-8 with explicit
 *    byte lengths and are valid until the call returns.
 *  - Wasm/WASI is not part of this ABI (owner decision Q4).
 */
#ifndef GWE_PLUGIN_API_H
#define GWE_PLUGIN_API_H

#include <stdint.h>
#include <stddef.h>

#ifdef __cplusplus
extern "C" {
#endif

#if defined(_WIN32)
#  define GWE_CALL __cdecl
#  define GWE_EXPORT __declspec(dllexport)
#else
#  define GWE_CALL
#  define GWE_EXPORT __attribute__((visibility("default")))
#endif

#if defined(__cplusplus)
#  define GWE_STATIC_ASSERT(cond, msg) static_assert(cond, msg)
#elif defined(__STDC_VERSION__) && __STDC_VERSION__ >= 201112L
#  define GWE_STATIC_ASSERT(cond, msg) _Static_assert(cond, msg)
#else
#  define GWE_STATIC_ASSERT(cond, msg) typedef char gwe_static_assert_##__LINE__[(cond) ? 1 : -1]
#endif

/* Version of the Plugin API: 10 bits major | 10 bits minor | 12 bits patch. */
#define GWE_MAKE_VERSION(major, minor, patch) \
    ((((uint32_t)(major)) & 0x3ffu) << 22 | (((uint32_t)(minor)) & 0x3ffu) << 12 | ((uint32_t)(patch) & 0xfffu))
#define GWE_PLUGIN_API_MAJOR 1u
#define GWE_PLUGIN_API_MINOR 0u
#define GWE_PLUGIN_API_PATCH 0u
#define GWE_PLUGIN_API_VERSION GWE_MAKE_VERSION(GWE_PLUGIN_API_MAJOR, GWE_PLUGIN_API_MINOR, GWE_PLUGIN_API_PATCH)

/* Exported symbols of a plugin library. */
#define GWE_PLUGIN_INIT_SYMBOL "gwe_plugin_init"
#define GWE_PLUGIN_API_BUILT_SYMBOL "gwe_plugin_api_built"

/* Result codes (GweResult = int32_t). */
typedef int32_t GweResult;
#define GWE_OK 0
#define GWE_ERROR -1
#define GWE_ERROR_VERSION_MISMATCH -2
#define GWE_ERROR_NOT_MAIN_THREAD -3
#define GWE_ERROR_INVALID_ARGUMENT -4
#define GWE_ERROR_ACCESS_DENIED -5
#define GWE_ERROR_NOT_FOUND -6
#define GWE_ERROR_NOT_SUPPORTED -7
#define GWE_ERROR_INVALID_STATE -8
#define GWE_ERROR_CRASHED -9
#define GWE_ERROR_BUDGET_EXCEEDED -10
#define GWE_ERROR_UNTRUSTED -11

/* Handles and ids. */
typedef struct GwePlugin GwePlugin; /* opaque plugin instance */
typedef struct GweEngineApi GweEngineApi; /* host function table, defined below */
typedef uint64_t GweAddonId;         /* interned addon id */
typedef uint32_t GweObjectId;        /* entity/object id of the world */
typedef uint32_t GweEventId;         /* declared event id */
typedef uint64_t GweHookId;          /* registered hook handle */
typedef uint64_t GweSubscriptionId;  /* event subscription handle */

/* GweValue.type */
#define GWE_VALUE_NIL 0u
#define GWE_VALUE_BOOL 1u
#define GWE_VALUE_INT 2u
#define GWE_VALUE_FLOAT 3u
#define GWE_VALUE_STR 4u
#define GWE_VALUE_BYTES 5u
#define GWE_VALUE_ARRAY 6u
#define GWE_VALUE_MAP 7u
#define GWE_VALUE_ENTITY 8u
#define GWE_VALUE_VEC3 9u

/* Event flags (event_declare, GweEventSchema). */
#define GWE_EVENT_FLAG_HAS_RESULT (1u << 0)
#define GWE_EVENT_FLAG_BATCH (1u << 1)
#define GWE_EVENT_FLAG_CRITICAL (1u << 2)

/* Hook kinds (hook_register, GweHookCallback kind argument). */
#define GWE_HOOK_BEFORE 0u
#define GWE_HOOK_AFTER 1u
#define GWE_HOOK_AROUND 2u
#define GWE_HOOK_REPLACE 3u

/* Sides (GweSubscribeOpts.side). */
#define GWE_SIDE_SHARED 0u
#define GWE_SIDE_CLIENT 1u
#define GWE_SIDE_SERVER 2u

/* GweSubscribeOpts.flags */
#define GWE_SUB_FLAG_ONCE (1u << 0)
#define GWE_SUB_FLAG_BATCH (1u << 1)

/* Capability bits (GwePluginDesc.flags high half, host capability queries). */
#define GWE_CAP_FS_WRITE (1u << 0)
#define GWE_CAP_FS_OUTSIDE (1u << 1)
#define GWE_CAP_NET (1u << 2)
#define GWE_CAP_PROCESS (1u << 3)
#define GWE_CAP_FFI (1u << 4)
#define GWE_CAP_INPUT (1u << 5)
#define GWE_CAP_UI (1u << 6)
#define GWE_CAP_CONSOLE (1u << 7)
#define GWE_CAP_SAVE (1u << 8)
#define GWE_CAP_THREADS (1u << 9)
#define GWE_CAP_NATIVE (1u << 10)
#define GWE_CAP_RENDER (1u << 11)
#define GWE_CAP_TOOLS (1u << 12)

/* registry_patch operation codes */
#define GWE_PATCH_SET 0u
#define GWE_PATCH_MERGE 1u
#define GWE_PATCH_APPEND 2u
#define GWE_PATCH_PREPEND 3u
#define GWE_PATCH_REMOVE 4u
#define GWE_PATCH_REPLACE 5u

/* addon_dir scopes */
#define GWE_DIR_ADDON 0u
#define GWE_DIR_ADDON_DATA 1u
#define GWE_DIR_PROFILE 2u

/* Byte slice: pointer plus byte length (not NUL-terminated). */
typedef struct GweSlice {
    const uint8_t* ptr;
    uint32_t len;
    uint32_t reserved; /* must be 0 */
} GweSlice;

/* 3D vector. */
typedef struct GweVec3 {
    float x;
    float y;
    float z;
} GweVec3;

/* Entity reference. */
typedef struct GweEntityRef {
    GweObjectId id;
    uint32_t generation;
} GweEntityRef;

/* Payload of GweValue. */
typedef union GweValueData {
    int64_t i;
    double f;
    GweSlice s;
    GweVec3 v3;
    GweEntityRef entity;
} GweValueData;

/* POD value crossing the API boundary; borrowed data is valid until return. */
typedef struct GweValue {
    uint32_t type;     /* GWE_VALUE_* */
    uint32_t reserved; /* must be 0 */
    GweValueData u;
} GweValue;

/* Event payload passed to event callbacks. */
typedef struct GweEvent {
    uint32_t size;          /* sizeof(GweEvent) */
    uint32_t event_id;
    GweObjectId subject;
    uint32_t reserved;      /* must be 0 */
    const GweValue* args;
    uint32_t argc;
    GweResult result;
} GweEvent;

/* Options of event_subscribe_ex (size-first struct). */
typedef struct GweSubscribeOpts {
    uint32_t size;     /* sizeof(GweSubscribeOpts) */
    int32_t priority;  /* higher runs earlier */
    uint32_t flags;    /* GWE_SUB_FLAG_* */
    uint32_t side;     /* GWE_SIDE_* */
    uint32_t once;     /* non-zero: unsubscribe after the first delivery */
    uint32_t reserved; /* must be 0 */
} GweSubscribeOpts;

typedef void (GWE_CALL *GweOnUnloadFn)(GwePlugin* self, const GweEngineApi* api);
typedef GweResult (GWE_CALL *GweOnSimStartFn)(GwePlugin* self, const GweEngineApi* api);
typedef GweResult (GWE_CALL *GweOnSimTickFn)(GwePlugin* self, const GweEngineApi* api, uint64_t tick);
typedef GweResult (GWE_CALL *GweOnSaveFn)(GwePlugin* self, const GweEngineApi* api);
typedef GweResult (GWE_CALL *GweOnLoadFn)(GwePlugin* self, const GweEngineApi* api);
typedef GweResult (GWE_CALL *GweOnEventFn)(GwePlugin* self, const GweEngineApi* api, const GweEvent* event);

/* Plugin descriptor filled by gwe_plugin_init (size-first struct). */
typedef struct GwePluginDesc {
    uint32_t abi_major;  /* must equal GWE_PLUGIN_API_MAJOR */
    uint32_t size;       /* sizeof(GwePluginDesc) */
    uint32_t api_min;    /* minimum Plugin API version required */
    uint32_t api_built;  /* packed version of the plugin headers */
    uint32_t flags;      /* low 16 bits: side, high bits: GWE_CAP_* */
    uint32_t reserved;   /* must be 0 */
    const char* name;    /* UTF-8, NUL-terminated */
    const char* version; /* UTF-8, NUL-terminated */
    GweOnUnloadFn on_unload;
    GweOnSimStartFn on_sim_start;
    GweOnSimTickFn on_sim_tick;
    GweOnSaveFn on_save;
    GweOnLoadFn on_load;
    GweOnEventFn on_event;
} GwePluginDesc;

/* Plugin entry point. Returns GWE_OK or a GweResult error code. */
typedef GweResult (GWE_CALL *GwePluginInitFn)(const GweEngineApi* api, GwePluginDesc* desc);

/* Callback prototypes used by the engine function table. */
typedef void (GWE_CALL *GweFnLog)(GwePlugin* self, uint32_t level, const char* msg, uint32_t len);
typedef GweResult (GWE_CALL *GweFnLogSetLevel)(uint32_t level);
typedef GweAddonId (GWE_CALL *GweFnAddonId)(GwePlugin* self);
typedef GweResult (GWE_CALL *GweFnAddonVersion)(GwePlugin* self, char* buf, uint32_t cap, uint32_t* out_len);
typedef GweResult (GWE_CALL *GweFnAddonDir)(GwePlugin* self, uint32_t scope, char* buf, uint32_t cap, uint32_t* out_len);
typedef uint64_t (GWE_CALL *GweFnEngineBuildId)(void);
typedef uint32_t (GWE_CALL *GweFnPluginApiVersion)(void);
typedef uint32_t (GWE_CALL *GweFnIsMainThread)(void);
typedef uint32_t (GWE_CALL *GweFnIsDebugLog)(void);

typedef GweResult (GWE_CALL *GweEventCallback)(GwePlugin* self, const GweEvent* event, void* user);
typedef uint32_t (GWE_CALL *GweFnEventId)(const char* name, uint32_t len);
typedef GweResult (GWE_CALL *GweFnEventDeclare)(const char* name, uint32_t len, const uint32_t* arg_types, uint32_t argc, uint32_t flags);
typedef GweSubscriptionId (GWE_CALL *GweFnEventSubscribe)(GwePlugin* self, GweEventId event, int32_t priority, GweEventCallback cb, void* user);
typedef GweSubscriptionId (GWE_CALL *GweFnEventSubscribeEx)(GwePlugin* self, GweEventId event, const GweSubscribeOpts* opts, GweEventCallback cb, void* user);
typedef GweResult (GWE_CALL *GweFnEventUnsubscribe)(GwePlugin* self, GweSubscriptionId subscription);
typedef GweResult (GWE_CALL *GweFnEventEmit)(GwePlugin* self, GweEventId event, GweObjectId subject, const GweValue* args, uint32_t argc, GweValue* out_result);
typedef uint32_t (GWE_CALL *GweFnEventHasSubscribers)(GweEventId event);

typedef GweResult (GWE_CALL *GweHookCallback)(GwePlugin* self, uint32_t kind, GweObjectId subject, GweValue* args, uint32_t argc, GweValue* result, void* user);
typedef GweHookId (GWE_CALL *GweFnHookRegister)(GwePlugin* self, const char* point, uint32_t len, uint32_t kind, int32_t priority, GweHookCallback cb, void* user);
typedef GweResult (GWE_CALL *GweFnHookUnregister)(GwePlugin* self, GweHookId hook);
typedef uint32_t (GWE_CALL *GweFnHookPointExists)(const char* point, uint32_t len);

typedef GweResult (GWE_CALL *GweFnRegistryGet)(GwePlugin* self, const char* registry, uint32_t reg_len, const char* id, uint32_t id_len, GweValue* out_value);
typedef GweResult (GWE_CALL *GweFnRegistryList)(GwePlugin* self, const char* registry, uint32_t reg_len, uint32_t* out_count);
typedef GweResult (GWE_CALL *GweFnRegistryRegister)(GwePlugin* self, const char* registry, uint32_t reg_len, const char* id, uint32_t id_len, const GweValue* value);
typedef GweResult (GWE_CALL *GweFnRegistryPatch)(GwePlugin* self, const char* registry, uint32_t reg_len, const char* id, uint32_t id_len, uint32_t op, const GweValue* value);
typedef GweResult (GWE_CALL *GweFnRegistryRemove)(GwePlugin* self, const char* registry, uint32_t reg_len, const char* id, uint32_t id_len);
typedef GweResult (GWE_CALL *GweFnRegistryDefine)(GwePlugin* self, const char* registry, uint32_t reg_len, const char* schema_json, uint32_t schema_len);
typedef GweResult (GWE_CALL *GweFnRegistrySchema)(GwePlugin* self, const char* registry, uint32_t reg_len, char* buf, uint32_t cap, uint32_t* out_len);
typedef GweResult (GWE_CALL *GweRegistryChangeCallback)(GwePlugin* self, const char* id, uint32_t id_len, void* user);
typedef GweResult (GWE_CALL *GweFnRegistryOnChange)(GwePlugin* self, const char* registry, uint32_t reg_len, GweRegistryChangeCallback cb, void* user);

/* Host function table (v1 frozen prefix: core/log, events/hooks, registries).
 * Functions are only appended; check optional fields with GWE_API_HAS. */
struct GweEngineApi {
    uint32_t abi_major;    /* GWE_PLUGIN_API_MAJOR */
    uint32_t size;         /* sizeof(GweEngineApi) of the host */
    uint32_t api_version;  /* packed Plugin API version of the host */
    uint32_t reserved;     /* must be 0 */

    /* core / log */
    GweFnLog log;
    GweFnLogSetLevel log_set_level;
    GweFnAddonId addon_id;
    GweFnAddonVersion addon_version;
    GweFnAddonDir addon_dir;
    GweFnEngineBuildId engine_build_id;
    GweFnPluginApiVersion plugin_api_version;
    GweFnIsMainThread is_main_thread;
    GweFnIsDebugLog is_debug_log;

    /* events */
    GweFnEventId event_id;
    GweFnEventDeclare event_declare;
    GweFnEventSubscribe event_subscribe;
    GweFnEventSubscribeEx event_subscribe_ex;
    GweFnEventUnsubscribe event_unsubscribe;
    GweFnEventEmit event_emit;
    GweFnEventHasSubscribers event_has_subscribers;

    /* hooks */
    GweFnHookRegister hook_register;
    GweFnHookUnregister hook_unregister;
    GweFnHookPointExists hook_point_exists;

    /* registries / extension points */
    GweFnRegistryGet registry_get;
    GweFnRegistryList registry_list;
    GweFnRegistryRegister registry_register;
    GweFnRegistryPatch registry_patch;
    GweFnRegistryRemove registry_remove;
    GweFnRegistryDefine registry_define;
    GweFnRegistrySchema registry_schema;
    GweFnRegistryOnChange registry_on_change;
};

/* Non-zero when the host table provides `field` (by offset + size). */
#define GWE_API_HAS(api, field) \
    ((api) != 0 && (api)->size >= (uint32_t)(offsetof(GweEngineApi, field) + sizeof(((const GweEngineApi*)0)->field)))

/* Layout checks generated from the Rust definitions (src/abi.rs): */
GWE_STATIC_ASSERT(sizeof(GweSlice) == 16, "sizeof(GweSlice)");
GWE_STATIC_ASSERT(_Alignof(GweSlice) == 8, "alignment of GweSlice");
GWE_STATIC_ASSERT(offsetof(GweSlice, ptr) == 0, "offsetof(GweSlice, ptr)");
GWE_STATIC_ASSERT(offsetof(GweSlice, len) == 8, "offsetof(GweSlice, len)");
GWE_STATIC_ASSERT(offsetof(GweSlice, reserved) == 12, "offsetof(GweSlice, reserved)");
GWE_STATIC_ASSERT(sizeof(GweVec3) == 12, "sizeof(GweVec3)");
GWE_STATIC_ASSERT(_Alignof(GweVec3) == 4, "alignment of GweVec3");
GWE_STATIC_ASSERT(offsetof(GweVec3, x) == 0, "offsetof(GweVec3, x)");
GWE_STATIC_ASSERT(offsetof(GweVec3, y) == 4, "offsetof(GweVec3, y)");
GWE_STATIC_ASSERT(offsetof(GweVec3, z) == 8, "offsetof(GweVec3, z)");
GWE_STATIC_ASSERT(sizeof(GweEntityRef) == 8, "sizeof(GweEntityRef)");
GWE_STATIC_ASSERT(_Alignof(GweEntityRef) == 4, "alignment of GweEntityRef");
GWE_STATIC_ASSERT(offsetof(GweEntityRef, id) == 0, "offsetof(GweEntityRef, id)");
GWE_STATIC_ASSERT(offsetof(GweEntityRef, generation) == 4, "offsetof(GweEntityRef, generation)");
GWE_STATIC_ASSERT(sizeof(GweValueData) == 16, "sizeof(GweValueData)");
GWE_STATIC_ASSERT(_Alignof(GweValueData) == 8, "alignment of GweValueData");
GWE_STATIC_ASSERT(offsetof(GweValueData, i) == 0, "offsetof(GweValueData, i)");
GWE_STATIC_ASSERT(offsetof(GweValueData, f) == 0, "offsetof(GweValueData, f)");
GWE_STATIC_ASSERT(offsetof(GweValueData, s) == 0, "offsetof(GweValueData, s)");
GWE_STATIC_ASSERT(offsetof(GweValueData, v3) == 0, "offsetof(GweValueData, v3)");
GWE_STATIC_ASSERT(offsetof(GweValueData, entity) == 0, "offsetof(GweValueData, entity)");
GWE_STATIC_ASSERT(sizeof(GweValue) == 24, "sizeof(GweValue)");
GWE_STATIC_ASSERT(_Alignof(GweValue) == 8, "alignment of GweValue");
GWE_STATIC_ASSERT(offsetof(GweValue, type) == 0, "offsetof(GweValue, type)");
GWE_STATIC_ASSERT(offsetof(GweValue, reserved) == 4, "offsetof(GweValue, reserved)");
GWE_STATIC_ASSERT(offsetof(GweValue, u) == 8, "offsetof(GweValue, u)");
GWE_STATIC_ASSERT(sizeof(GweEvent) == 32, "sizeof(GweEvent)");
GWE_STATIC_ASSERT(_Alignof(GweEvent) == 8, "alignment of GweEvent");
GWE_STATIC_ASSERT(offsetof(GweEvent, size) == 0, "offsetof(GweEvent, size)");
GWE_STATIC_ASSERT(offsetof(GweEvent, event_id) == 4, "offsetof(GweEvent, event_id)");
GWE_STATIC_ASSERT(offsetof(GweEvent, subject) == 8, "offsetof(GweEvent, subject)");
GWE_STATIC_ASSERT(offsetof(GweEvent, reserved) == 12, "offsetof(GweEvent, reserved)");
GWE_STATIC_ASSERT(offsetof(GweEvent, args) == 16, "offsetof(GweEvent, args)");
GWE_STATIC_ASSERT(offsetof(GweEvent, argc) == 24, "offsetof(GweEvent, argc)");
GWE_STATIC_ASSERT(offsetof(GweEvent, result) == 28, "offsetof(GweEvent, result)");
GWE_STATIC_ASSERT(sizeof(GweSubscribeOpts) == 24, "sizeof(GweSubscribeOpts)");
GWE_STATIC_ASSERT(_Alignof(GweSubscribeOpts) == 4, "alignment of GweSubscribeOpts");
GWE_STATIC_ASSERT(offsetof(GweSubscribeOpts, size) == 0, "offsetof(GweSubscribeOpts, size)");
GWE_STATIC_ASSERT(offsetof(GweSubscribeOpts, priority) == 4, "offsetof(GweSubscribeOpts, priority)");
GWE_STATIC_ASSERT(offsetof(GweSubscribeOpts, flags) == 8, "offsetof(GweSubscribeOpts, flags)");
GWE_STATIC_ASSERT(offsetof(GweSubscribeOpts, side) == 12, "offsetof(GweSubscribeOpts, side)");
GWE_STATIC_ASSERT(offsetof(GweSubscribeOpts, once) == 16, "offsetof(GweSubscribeOpts, once)");
GWE_STATIC_ASSERT(offsetof(GweSubscribeOpts, reserved) == 20, "offsetof(GweSubscribeOpts, reserved)");
GWE_STATIC_ASSERT(sizeof(GwePluginDesc) == 88, "sizeof(GwePluginDesc)");
GWE_STATIC_ASSERT(_Alignof(GwePluginDesc) == 8, "alignment of GwePluginDesc");
GWE_STATIC_ASSERT(offsetof(GwePluginDesc, abi_major) == 0, "offsetof(GwePluginDesc, abi_major)");
GWE_STATIC_ASSERT(offsetof(GwePluginDesc, size) == 4, "offsetof(GwePluginDesc, size)");
GWE_STATIC_ASSERT(offsetof(GwePluginDesc, api_min) == 8, "offsetof(GwePluginDesc, api_min)");
GWE_STATIC_ASSERT(offsetof(GwePluginDesc, api_built) == 12, "offsetof(GwePluginDesc, api_built)");
GWE_STATIC_ASSERT(offsetof(GwePluginDesc, flags) == 16, "offsetof(GwePluginDesc, flags)");
GWE_STATIC_ASSERT(offsetof(GwePluginDesc, reserved) == 20, "offsetof(GwePluginDesc, reserved)");
GWE_STATIC_ASSERT(offsetof(GwePluginDesc, name) == 24, "offsetof(GwePluginDesc, name)");
GWE_STATIC_ASSERT(offsetof(GwePluginDesc, version) == 32, "offsetof(GwePluginDesc, version)");
GWE_STATIC_ASSERT(offsetof(GwePluginDesc, on_unload) == 40, "offsetof(GwePluginDesc, on_unload)");
GWE_STATIC_ASSERT(offsetof(GwePluginDesc, on_sim_start) == 48, "offsetof(GwePluginDesc, on_sim_start)");
GWE_STATIC_ASSERT(offsetof(GwePluginDesc, on_sim_tick) == 56, "offsetof(GwePluginDesc, on_sim_tick)");
GWE_STATIC_ASSERT(offsetof(GwePluginDesc, on_save) == 64, "offsetof(GwePluginDesc, on_save)");
GWE_STATIC_ASSERT(offsetof(GwePluginDesc, on_load) == 72, "offsetof(GwePluginDesc, on_load)");
GWE_STATIC_ASSERT(offsetof(GwePluginDesc, on_event) == 80, "offsetof(GwePluginDesc, on_event)");
GWE_STATIC_ASSERT(sizeof(GweEngineApi) == 232, "sizeof(GweEngineApi)");
GWE_STATIC_ASSERT(_Alignof(GweEngineApi) == 8, "alignment of GweEngineApi");
GWE_STATIC_ASSERT(offsetof(GweEngineApi, abi_major) == 0, "offsetof(GweEngineApi, abi_major)");
GWE_STATIC_ASSERT(offsetof(GweEngineApi, size) == 4, "offsetof(GweEngineApi, size)");
GWE_STATIC_ASSERT(offsetof(GweEngineApi, api_version) == 8, "offsetof(GweEngineApi, api_version)");
GWE_STATIC_ASSERT(offsetof(GweEngineApi, reserved) == 12, "offsetof(GweEngineApi, reserved)");
GWE_STATIC_ASSERT(offsetof(GweEngineApi, log) == 16, "offsetof(GweEngineApi, log)");
GWE_STATIC_ASSERT(offsetof(GweEngineApi, log_set_level) == 24, "offsetof(GweEngineApi, log_set_level)");
GWE_STATIC_ASSERT(offsetof(GweEngineApi, addon_id) == 32, "offsetof(GweEngineApi, addon_id)");
GWE_STATIC_ASSERT(offsetof(GweEngineApi, addon_version) == 40, "offsetof(GweEngineApi, addon_version)");
GWE_STATIC_ASSERT(offsetof(GweEngineApi, addon_dir) == 48, "offsetof(GweEngineApi, addon_dir)");
GWE_STATIC_ASSERT(offsetof(GweEngineApi, engine_build_id) == 56, "offsetof(GweEngineApi, engine_build_id)");
GWE_STATIC_ASSERT(offsetof(GweEngineApi, plugin_api_version) == 64, "offsetof(GweEngineApi, plugin_api_version)");
GWE_STATIC_ASSERT(offsetof(GweEngineApi, is_main_thread) == 72, "offsetof(GweEngineApi, is_main_thread)");
GWE_STATIC_ASSERT(offsetof(GweEngineApi, is_debug_log) == 80, "offsetof(GweEngineApi, is_debug_log)");
GWE_STATIC_ASSERT(offsetof(GweEngineApi, event_id) == 88, "offsetof(GweEngineApi, event_id)");
GWE_STATIC_ASSERT(offsetof(GweEngineApi, event_declare) == 96, "offsetof(GweEngineApi, event_declare)");
GWE_STATIC_ASSERT(offsetof(GweEngineApi, event_subscribe) == 104, "offsetof(GweEngineApi, event_subscribe)");
GWE_STATIC_ASSERT(offsetof(GweEngineApi, event_subscribe_ex) == 112, "offsetof(GweEngineApi, event_subscribe_ex)");
GWE_STATIC_ASSERT(offsetof(GweEngineApi, event_unsubscribe) == 120, "offsetof(GweEngineApi, event_unsubscribe)");
GWE_STATIC_ASSERT(offsetof(GweEngineApi, event_emit) == 128, "offsetof(GweEngineApi, event_emit)");
GWE_STATIC_ASSERT(offsetof(GweEngineApi, event_has_subscribers) == 136, "offsetof(GweEngineApi, event_has_subscribers)");
GWE_STATIC_ASSERT(offsetof(GweEngineApi, hook_register) == 144, "offsetof(GweEngineApi, hook_register)");
GWE_STATIC_ASSERT(offsetof(GweEngineApi, hook_unregister) == 152, "offsetof(GweEngineApi, hook_unregister)");
GWE_STATIC_ASSERT(offsetof(GweEngineApi, hook_point_exists) == 160, "offsetof(GweEngineApi, hook_point_exists)");
GWE_STATIC_ASSERT(offsetof(GweEngineApi, registry_get) == 168, "offsetof(GweEngineApi, registry_get)");
GWE_STATIC_ASSERT(offsetof(GweEngineApi, registry_list) == 176, "offsetof(GweEngineApi, registry_list)");
GWE_STATIC_ASSERT(offsetof(GweEngineApi, registry_register) == 184, "offsetof(GweEngineApi, registry_register)");
GWE_STATIC_ASSERT(offsetof(GweEngineApi, registry_patch) == 192, "offsetof(GweEngineApi, registry_patch)");
GWE_STATIC_ASSERT(offsetof(GweEngineApi, registry_remove) == 200, "offsetof(GweEngineApi, registry_remove)");
GWE_STATIC_ASSERT(offsetof(GweEngineApi, registry_define) == 208, "offsetof(GweEngineApi, registry_define)");
GWE_STATIC_ASSERT(offsetof(GweEngineApi, registry_schema) == 216, "offsetof(GweEngineApi, registry_schema)");
GWE_STATIC_ASSERT(offsetof(GweEngineApi, registry_on_change) == 224, "offsetof(GweEngineApi, registry_on_change)");
#ifdef __cplusplus
}
#endif

#endif /* GWE_PLUGIN_API_H */
