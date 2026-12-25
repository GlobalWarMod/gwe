//! C ABI v1 of GWE native plugins (plan 45 §7.1–7.2): constants, result codes,
//! value/event/plugin descriptor layouts and the `GweEngineApi` function table.
//!
//! These Rust definitions are the single source of truth: the canonical C
//! header `include/gwe_plugin_api.h` is generated from them by
//! [`crate::generate_header`] (including `static_assert` checks of every size
//! and offset computed from the Rust layout). SDK consumers are native plugins
//! loaded by the host (`gwe-plugin`, API-4).
//!
//! # Frozen prefix of `GweEngineApi`
//!
//! API-0 freezes the header fields (`abi_major`, `size`, `api_version`,
//! `reserved`) and the v1 core/log, event, hook and registry function groups.
//! Functions are only ever appended at the end of the table; `GWE_API_HAS`
//! checks availability by `offsetof + sizeof` against the runtime `size`.
//! Later stages (API-4) append the remaining groups (data/storage, timers,
//! VFS/ini, console, world, alife, character, GOAP, effects, net, RNG, save,
//! tasks, services, Lua bridge, tools) without changing these offsets.
//!
//! There is no Wasm ABI: Wasm is excluded by owner decision Q4 (§7.7).

use std::mem::size_of;

/// Major version of the Plugin API (`GWE_PLUGIN_API_MAJOR`).
pub const PLUGIN_API_MAJOR: u32 = 1;
/// Minor version of the Plugin API (`GWE_PLUGIN_API_MINOR`).
pub const PLUGIN_API_MINOR: u32 = 0;
/// Patch version of the Plugin API (`GWE_PLUGIN_API_PATCH`).
pub const PLUGIN_API_PATCH: u32 = 0;

/// Pack a version into `u32` (10 bits major, 10 bits minor, 12 bits patch, as
/// in the X-Ray `Gwp` API).
pub const fn make_version(major: u32, minor: u32, patch: u32) -> u32 {
    ((major & 0x3ff) << 22) | ((minor & 0x3ff) << 12) | (patch & 0xfff)
}

/// Packed Plugin API version of this header (`GWE_PLUGIN_API_VERSION`).
pub const PLUGIN_API_VERSION: u32 = make_version(PLUGIN_API_MAJOR, PLUGIN_API_MINOR, PLUGIN_API_PATCH);

/// Exported plugin entry symbol (`gwe_plugin_init`).
pub const PLUGIN_INIT_SYMBOL: &str = "gwe_plugin_init";
/// Exported plugin API built-version symbol (`gwe_plugin_api_built`).
pub const PLUGIN_API_BUILT_SYMBOL: &str = "gwe_plugin_api_built";

/// Result code of a Plugin API call (`GweResult` is `int32_t`).
pub type GweResult = i32;
/// Success.
pub const GWE_OK: GweResult = 0;
/// Generic failure.
pub const GWE_ERROR: GweResult = -1;
/// Plugin and engine differ in ABI major / `api_min` rules.
pub const GWE_ERROR_VERSION_MISMATCH: GweResult = -2;
/// The call must happen on the main thread.
pub const GWE_ERROR_NOT_MAIN_THREAD: GweResult = -3;
/// An argument is invalid (including non-zero `reserved` fields).
pub const GWE_ERROR_INVALID_ARGUMENT: GweResult = -4;
/// The declared capability is missing or not granted by the trust policy.
pub const GWE_ERROR_ACCESS_DENIED: GweResult = -5;
/// The requested record/section/object was not found.
pub const GWE_ERROR_NOT_FOUND: GweResult = -6;
/// Not supported by this build or API version.
pub const GWE_ERROR_NOT_SUPPORTED: GweResult = -7;
/// The call is not allowed in the current state.
pub const GWE_ERROR_INVALID_STATE: GweResult = -8;
/// The plugin crashed earlier and is unloaded.
pub const GWE_ERROR_CRASHED: GweResult = -9;
/// A budget/limit was exceeded.
pub const GWE_ERROR_BUDGET_EXCEEDED: GweResult = -10;
/// The addon/plugin trust level does not allow this call.
pub const GWE_ERROR_UNTRUSTED: GweResult = -11;

/// Interned addon id (`uint64_t`).
pub type GweAddonId = u64;
/// Entity/object id of the world (`uint32_t`).
pub type GweObjectId = u32;
/// Declared event id (`uint32_t`).
pub type GweEventId = u32;
/// Registered hook handle (`uint64_t`).
pub type GweHookId = u64;
/// Event subscription handle (`uint64_t`).
pub type GweSubscriptionId = u64;

/// Opaque plugin instance handle (`GwePlugin` is an incomplete C type).
#[repr(C)]
pub struct GwePlugin {
    _private: [u8; 0],
}

/// `GweValue.type` constants.
pub const GWE_VALUE_NIL: u32 = 0;
/// Boolean value stored as `u.i` (0/1).
pub const GWE_VALUE_BOOL: u32 = 1;
/// Signed 64-bit integer (`u.i`).
pub const GWE_VALUE_INT: u32 = 2;
/// 64-bit float (`u.f`).
pub const GWE_VALUE_FLOAT: u32 = 3;
/// UTF-8 string (`u.s.ptr`, `u.s.len` in bytes, not NUL-terminated).
pub const GWE_VALUE_STR: u32 = 4;
/// Raw bytes (`u.s.ptr`, `u.s.len`).
pub const GWE_VALUE_BYTES: u32 = 5;
/// Array of `GweValue` (`u.s.ptr`, `u.s.len` = element count).
pub const GWE_VALUE_ARRAY: u32 = 6;
/// Map/table of key/value entries.
pub const GWE_VALUE_MAP: u32 = 7;
/// Entity reference (`u.entity`).
pub const GWE_VALUE_ENTITY: u32 = 8;
/// 3D vector (`u.v3`).
pub const GWE_VALUE_VEC3: u32 = 9;

/// `GweEvent` / `EventSchema` flags.
pub const GWE_EVENT_FLAG_HAS_RESULT: u32 = 1 << 0;
/// The event may be batched per tick.
pub const GWE_EVENT_FLAG_BATCH: u32 = 1 << 1;
/// The event is critical (cannot be cancelled silently).
pub const GWE_EVENT_FLAG_CRITICAL: u32 = 1 << 2;

/// Hook kinds (`GweHookCallback` `kind` argument, `hook_register`).
pub const GWE_HOOK_BEFORE: u32 = 0;
/// After the call.
pub const GWE_HOOK_AFTER: u32 = 1;
/// Around the call (calls `next`).
pub const GWE_HOOK_AROUND: u32 = 2;
/// Replaces the implementation.
pub const GWE_HOOK_REPLACE: u32 = 3;

/// Sides of `GweSubscribeOpts.side` (and `GwePluginDesc.flags` side bits).
pub const GWE_SIDE_SHARED: u32 = 0;
/// Client side only.
pub const GWE_SIDE_CLIENT: u32 = 1;
/// Server side only.
pub const GWE_SIDE_SERVER: u32 = 2;

/// `GweSubscribeOpts.flags`: unsubscribe after the first delivery.
pub const GWE_SUB_FLAG_ONCE: u32 = 1 << 0;
/// `GweSubscribeOpts.flags`: collect calls per tick.
pub const GWE_SUB_FLAG_BATCH: u32 = 1 << 1;

/// Capability bits (plan 45 §9.2, `GwePluginDesc.flags` high half and the
/// `capabilities` argument of the host API).
pub const GWE_CAP_FS_WRITE: u32 = 1 << 0;
/// Read other addons' layers / `$profile$`.
pub const GWE_CAP_FS_OUTSIDE: u32 = 1 << 1;
/// Network access.
pub const GWE_CAP_NET: u32 = 1 << 2;
/// Spawn OS processes.
pub const GWE_CAP_PROCESS: u32 = 1 << 3;
/// LuaJIT FFI / `os.execute`.
pub const GWE_CAP_FFI: u32 = 1 << 4;
/// Capture input.
pub const GWE_CAP_INPUT: u32 = 1 << 5;
/// Own windows/screens.
pub const GWE_CAP_UI: u32 = 1 << 6;
/// Register console commands and cvars.
pub const GWE_CAP_CONSOLE: u32 = 1 << 7;
/// Own save sections.
pub const GWE_CAP_SAVE: u32 = 1 << 8;
/// Background threads/tasks.
pub const GWE_CAP_THREADS: u32 = 1 << 9;
/// Native plugin.
pub const GWE_CAP_NATIVE: u32 = 1 << 10;
/// Render passes/shaders.
pub const GWE_CAP_RENDER: u32 = 1 << 11;
/// SDK tools/editors.
pub const GWE_CAP_TOOLS: u32 = 1 << 12;

/// Byte slice/reference (`GweSlice`): pointer plus length in bytes.
/// `registry_patch` operation codes (`GwePatchOp`).
pub const GWE_PATCH_SET: u32 = 0;
/// Recursive map merge.
pub const GWE_PATCH_MERGE: u32 = 1;
/// Append to a list.
pub const GWE_PATCH_APPEND: u32 = 2;
/// Prepend to a list.
pub const GWE_PATCH_PREPEND: u32 = 3;
/// Remove record/field.
pub const GWE_PATCH_REMOVE: u32 = 4;
/// Replace value (alias of set).
pub const GWE_PATCH_REPLACE: u32 = 5;

/// `addon_dir` scope: the addon's own read-only layer (`$addon$/<id>`).
pub const GWE_DIR_ADDON: u32 = 0;
/// `addon_dir` scope: the addon's writable data directory (`$addon_data$/<id>`).
pub const GWE_DIR_ADDON_DATA: u32 = 1;
/// `addon_dir` scope: the game profile directory (`appdata/`).
pub const GWE_DIR_PROFILE: u32 = 2;

/// Byte slice/reference (GweSlice): pointer plus length in bytes.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct GweSlice {
    /// Pointer to the data (valid until the call returns).
    pub ptr: *const u8,
    /// Length in bytes.
    pub len: u32,
    /// Must be 0.
    pub reserved: u32,
}

impl GweSlice {
    /// Empty slice.
    pub const fn empty() -> Self {
        Self {
            ptr: std::ptr::null(),
            len: 0,
            reserved: 0,
        }
    }
}

impl Default for GweSlice {
    fn default() -> Self {
        Self::empty()
    }
}

/// 3D vector (`GweVec3`).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct GweVec3 {
    /// X component.
    pub x: f32,
    /// Y component.
    pub y: f32,
    /// Z component.
    pub z: f32,
}

/// Entity reference (`GweEntityRef`).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct GweEntityRef {
    /// Entity id.
    pub id: GweObjectId,
    /// Generation counter (protects against stale ids).
    pub generation: u32,
}

/// Payload union of [`GweValue`] (`GweValue.u`).
#[repr(C)]
#[derive(Clone, Copy)]
pub union GweValueData {
    /// `GWE_VALUE_INT`, `GWE_VALUE_BOOL`.
    pub i: i64,
    /// `GWE_VALUE_FLOAT`.
    pub f: f64,
    /// `GWE_VALUE_STR`, `GWE_VALUE_BYTES`, `GWE_VALUE_ARRAY`, `GWE_VALUE_MAP`.
    pub s: GweSlice,
    /// `GWE_VALUE_VEC3`.
    pub v3: GweVec3,
    /// `GWE_VALUE_ENTITY`.
    pub entity: GweEntityRef,
}

/// POD value crossing the Plugin API boundary (plan 45 §7.2).
///
/// Strings and blobs are borrowed: they are valid until the API call returns.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct GweValue {
    /// Value type (`GWE_VALUE_*`).
    pub r#type: u32,
    /// Must be 0.
    pub reserved: u32,
    /// Payload.
    pub u: GweValueData,
}

impl GweValue {
    /// `size` value for [`GweValue`] instances.
    pub const SIZE: u32 = size_of::<GweValue>() as u32;

    /// `GWE_VALUE_NIL`.
    pub const fn nil() -> Self {
        Self {
            r#type: GWE_VALUE_NIL,
            reserved: 0,
            u: GweValueData { i: 0 },
        }
    }

    /// `GWE_VALUE_BOOL`.
    pub const fn bool_value(value: bool) -> Self {
        Self {
            r#type: GWE_VALUE_BOOL,
            reserved: 0,
            u: GweValueData {
                i: if value { 1 } else { 0 },
            },
        }
    }

    /// `GWE_VALUE_INT`.
    pub const fn int(value: i64) -> Self {
        Self {
            r#type: GWE_VALUE_INT,
            reserved: 0,
            u: GweValueData { i: value },
        }
    }

    /// `GWE_VALUE_FLOAT`.
    pub const fn float(value: f64) -> Self {
        Self {
            r#type: GWE_VALUE_FLOAT,
            reserved: 0,
            u: GweValueData { f: value },
        }
    }

    /// Borrowed string (`GWE_VALUE_STR`).
    pub fn string(ptr: *const u8, len: u32) -> Self {
        Self {
            r#type: GWE_VALUE_STR,
            reserved: 0,
            u: GweValueData {
                s: GweSlice {
                    ptr,
                    len,
                    reserved: 0,
                },
            },
        }
    }

    /// `GWE_VALUE_VEC3`.
    pub const fn vec3(x: f32, y: f32, z: f32) -> Self {
        Self {
            r#type: GWE_VALUE_VEC3,
            reserved: 0,
            u: GweValueData {
                v3: GweVec3 { x, y, z },
            },
        }
    }

    /// True for `GWE_VALUE_NIL`.
    pub fn is_nil(&self) -> bool {
        self.r#type == GWE_VALUE_NIL
    }
}

impl Default for GweValue {
    fn default() -> Self {
        Self::nil()
    }
}

/// Event payload passed to event callbacks (`GweEvent`).
#[repr(C)]
#[derive(Clone, Copy)]
pub struct GweEvent {
    /// `sizeof(GweEvent)`.
    pub size: u32,
    /// Declared event id.
    pub event_id: u32,
    /// Subject object id (0 when the event has no subject).
    pub subject: GweObjectId,
    /// Must be 0.
    pub reserved: u32,
    /// Arguments (valid until the callback returns).
    pub args: *const GweValue,
    /// Number of arguments.
    pub argc: u32,
    /// Result code filled by the callback (or the host).
    pub result: GweResult,
}

impl GweEvent {
    /// `size` value for [`GweEvent`] instances.
    pub const SIZE: u32 = size_of::<GweEvent>() as u32;
}

/// Options of `event_subscribe_ex` (`GweSubscribeOpts`, size-first struct).
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct GweSubscribeOpts {
    /// `sizeof(GweSubscribeOpts)`.
    pub size: u32,
    /// Priority (higher runs earlier), default 0.
    pub priority: i32,
    /// `GWE_SUB_FLAG_*`.
    pub flags: u32,
    /// `GWE_SIDE_*`.
    pub side: u32,
    /// Non-zero: unsubscribe after the first delivery.
    pub once: u32,
    /// Must be 0.
    pub reserved: u32,
}

impl Default for GweSubscribeOpts {
    fn default() -> Self {
        Self::new()
    }
}

impl GweSubscribeOpts {
    /// `size` value for [`GweSubscribeOpts`] instances.
    pub const SIZE: u32 = size_of::<GweSubscribeOpts>() as u32;

    /// Default options (priority 0, shared side, not once).
    pub const fn new() -> Self {
        Self {
            size: Self::SIZE,
            priority: 0,
            flags: 0,
            side: GWE_SIDE_SHARED,
            once: 0,
            reserved: 0,
        }
    }
}

/// Plugin lifecycle callback types stored in [`GwePluginDesc`] (all optional,
/// null pointer = callback not implemented).
pub type GweOnUnloadFn = Option<extern "C" fn(*mut GwePlugin, *const GweEngineApi)>;
/// Optional `on_sim_start` phase callback.
pub type GweOnSimStartFn = Option<extern "C" fn(*mut GwePlugin, *const GweEngineApi) -> GweResult>;
/// Optional `on_sim_tick` phase callback.
pub type GweOnSimTickFn =
    Option<extern "C" fn(*mut GwePlugin, *const GweEngineApi, u64) -> GweResult>;
/// Optional `on_save` phase callback.
pub type GweOnSaveFn = Option<extern "C" fn(*mut GwePlugin, *const GweEngineApi) -> GweResult>;
/// Optional `on_load` phase callback.
pub type GweOnLoadFn = Option<extern "C" fn(*mut GwePlugin, *const GweEngineApi) -> GweResult>;
/// Optional `on_event` dispatch callback.
pub type GweOnEventFn = Option<
    extern "C" fn(*mut GwePlugin, *const GweEngineApi, *const GweEvent) -> GweResult,
>;

/// Plugin descriptor filled by `gwe_plugin_init` (`GwePluginDesc`, §7.2).
#[repr(C)]
#[derive(Clone, Copy)]
pub struct GwePluginDesc {
    /// `GWE_PLUGIN_API_MAJOR` the plugin was built against.
    pub abi_major: u32,
    /// `sizeof(GwePluginDesc)`.
    pub size: u32,
    /// Minimum Plugin API version required by the plugin (`api_min`).
    pub api_min: u32,
    /// Packed Plugin API version of the plugin's headers (`api_built`).
    pub api_built: u32,
    /// Plugin flags (low 16 bits: side, high bits: declared capabilities).
    pub flags: u32,
    /// Must be 0.
    pub reserved: u32,
    /// UTF-8 NUL-terminated plugin name.
    pub name: *const u8,
    /// UTF-8 NUL-terminated plugin version.
    pub version: *const u8,
    /// Unload callback (called before the library is unloaded).
    pub on_unload: GweOnUnloadFn,
    /// Optional sim-start phase callback.
    pub on_sim_start: GweOnSimStartFn,
    /// Optional sim-tick phase callback.
    pub on_sim_tick: GweOnSimTickFn,
    /// Optional save phase callback.
    pub on_save: GweOnSaveFn,
    /// Optional load phase callback.
    pub on_load: GweOnLoadFn,
    /// Optional event dispatch callback.
    pub on_event: GweOnEventFn,
}

impl GwePluginDesc {
    /// `size` value for [`GwePluginDesc`] instances.
    pub const SIZE: u32 = size_of::<GwePluginDesc>() as u32;

    /// Empty descriptor with all callbacks unset and the correct header
    /// constants filled in.
    pub const fn new() -> Self {
        Self {
            abi_major: PLUGIN_API_MAJOR,
            size: Self::SIZE,
            api_min: PLUGIN_API_VERSION,
            api_built: PLUGIN_API_VERSION,
            flags: 0,
            reserved: 0,
            name: std::ptr::null(),
            version: std::ptr::null(),
            on_unload: None,
            on_sim_start: None,
            on_sim_tick: None,
            on_save: None,
            on_load: None,
            on_event: None,
        }
    }
}

impl Default for GwePluginDesc {
    fn default() -> Self {
        Self::new()
    }
}

/// Plugin entry point type (`gwe_plugin_init`).
pub type GwePluginInitFn =
    extern "C" fn(api: *const GweEngineApi, desc: *mut GwePluginDesc) -> GweResult;

/// Event callback type passed to `event_subscribe*`.
pub type GweEventCallback =
    extern "C" fn(*mut GwePlugin, *const GweEvent, *mut std::ffi::c_void) -> GweResult;

/// Hook callback type passed to `hook_register`.
pub type GweHookCallback = extern "C" fn(
    *mut GwePlugin,
    u32,
    GweObjectId,
    *mut GweValue,
    u32,
    *mut GweValue,
    *mut std::ffi::c_void,
) -> GweResult;

/// Registry `on_change` callback type passed to `registry_on_change`.
pub type GweRegistryChangeCallback = extern "C" fn(
    *mut GwePlugin,
    *const u8,
    u32,
    *mut std::ffi::c_void,
) -> GweResult;

// -- function pointer types of `GweEngineApi` ---------------------------------

/// `log(self, level, msg, len)`.
pub type GweFnLog = Option<extern "C" fn(*mut GwePlugin, u32, *const u8, u32)>;
/// `log_set_level(level)`.
pub type GweFnLogSetLevel = Option<extern "C" fn(u32) -> GweResult>;
/// `addon_id(self)`.
pub type GweFnAddonId = Option<extern "C" fn(*mut GwePlugin) -> GweAddonId>;
/// `addon_version(self, buf, cap, out_len)`.
pub type GweFnAddonVersion =
    Option<extern "C" fn(*mut GwePlugin, *mut u8, u32, *mut u32) -> GweResult>;
/// `addon_dir(self, scope, buf, cap, out_len)`.
pub type GweFnAddonDir =
    Option<extern "C" fn(*mut GwePlugin, u32, *mut u8, u32, *mut u32) -> GweResult>;
/// `engine_build_id()`.
pub type GweFnEngineBuildId = Option<extern "C" fn() -> u64>;
/// `plugin_api_version()`.
pub type GweFnPluginApiVersion = Option<extern "C" fn() -> u32>;
/// `is_main_thread()`.
pub type GweFnIsMainThread = Option<extern "C" fn() -> u32>;
/// `is_debug_log()`.
pub type GweFnIsDebugLog = Option<extern "C" fn() -> u32>;

/// `event_id(name, len)`.
pub type GweFnEventId = Option<extern "C" fn(*const u8, u32) -> GweEventId>;
/// `event_declare(name, len, arg_types, argc, flags)`.
pub type GweFnEventDeclare =
    Option<extern "C" fn(*const u8, u32, *const u32, u32, u32) -> GweResult>;
/// `event_subscribe(self, event, priority, cb, user)`.
pub type GweFnEventSubscribe = Option<
    extern "C" fn(*mut GwePlugin, GweEventId, i32, GweEventCallback, *mut std::ffi::c_void)
        -> GweSubscriptionId,
>;
/// `event_subscribe_ex(self, event, opts, cb, user)`.
pub type GweFnEventSubscribeEx = Option<
    extern "C" fn(
        *mut GwePlugin,
        GweEventId,
        *const GweSubscribeOpts,
        GweEventCallback,
        *mut std::ffi::c_void,
    ) -> GweSubscriptionId,
>;
/// `event_unsubscribe(self, subscription)`.
pub type GweFnEventUnsubscribe =
    Option<extern "C" fn(*mut GwePlugin, GweSubscriptionId) -> GweResult>;
/// `event_emit(self, event, subject, args, argc, out_result)`.
pub type GweFnEventEmit = Option<
    extern "C" fn(
        *mut GwePlugin,
        GweEventId,
        GweObjectId,
        *const GweValue,
        u32,
        *mut GweValue,
    ) -> GweResult,
>;
/// `event_has_subscribers(event)`.
pub type GweFnEventHasSubscribers = Option<extern "C" fn(GweEventId) -> u32>;

/// `hook_register(self, point, len, kind, priority, cb, user)`.
pub type GweFnHookRegister = Option<
    extern "C" fn(
        *mut GwePlugin,
        *const u8,
        u32,
        u32,
        i32,
        GweHookCallback,
        *mut std::ffi::c_void,
    ) -> GweHookId,
>;
/// `hook_unregister(self, hook)`.
pub type GweFnHookUnregister = Option<extern "C" fn(*mut GwePlugin, GweHookId) -> GweResult>;
/// `hook_point_exists(point, len)`.
pub type GweFnHookPointExists = Option<extern "C" fn(*const u8, u32) -> u32>;

/// `registry_get(self, registry, reg_len, id, id_len, out_value)`.
pub type GweFnRegistryGet = Option<
    extern "C" fn(*mut GwePlugin, *const u8, u32, *const u8, u32, *mut GweValue) -> GweResult,
>;
/// `registry_list(self, registry, reg_len, out_count)`.
pub type GweFnRegistryList =
    Option<extern "C" fn(*mut GwePlugin, *const u8, u32, *mut u32) -> GweResult>;
/// `registry_register(self, registry, reg_len, id, id_len, value)`.
pub type GweFnRegistryRegister = Option<
    extern "C" fn(*mut GwePlugin, *const u8, u32, *const u8, u32, *const GweValue) -> GweResult,
>;
/// `registry_patch(self, registry, reg_len, id, id_len, op, value)`.
pub type GweFnRegistryPatch = Option<
    extern "C" fn(
        *mut GwePlugin,
        *const u8,
        u32,
        *const u8,
        u32,
        u32,
        *const GweValue,
    ) -> GweResult,
>;
/// `registry_remove(self, registry, reg_len, id, id_len)`.
pub type GweFnRegistryRemove =
    Option<extern "C" fn(*mut GwePlugin, *const u8, u32, *const u8, u32) -> GweResult>;
/// `registry_define(self, registry, reg_len, schema_json, schema_len)`.
pub type GweFnRegistryDefine =
    Option<extern "C" fn(*mut GwePlugin, *const u8, u32, *const u8, u32) -> GweResult>;
/// `registry_schema(self, registry, reg_len, buf, cap, out_len)`.
pub type GweFnRegistrySchema =
    Option<extern "C" fn(*mut GwePlugin, *const u8, u32, *mut u8, u32, *mut u32) -> GweResult>;
/// `registry_on_change(self, registry, reg_len, cb, user)`.
pub type GweFnRegistryOnChange = Option<
    extern "C" fn(
        *mut GwePlugin,
        *const u8,
        u32,
        GweRegistryChangeCallback,
        *mut std::ffi::c_void,
    ) -> GweResult,
>;

/// Host function table of Plugin API v1 (`GweEngineApi`).
///
/// Header fields are frozen; functions are only appended. `size` is
/// `sizeof(GweEngineApi)` of the host build; plugins check fields with
/// `GWE_API_HAS(api, field)`.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct GweEngineApi {
    /// `GWE_PLUGIN_API_MAJOR` of the host.
    pub abi_major: u32,
    /// `sizeof(GweEngineApi)` of the host table.
    pub size: u32,
    /// Packed Plugin API version of the host (`GWE_PLUGIN_API_VERSION`).
    pub api_version: u32,
    /// Must be 0.
    pub reserved: u32,
    /// Log a message (UTF-8, `len` bytes).
    pub log: GweFnLog,
    /// Set the log level of the plugin output.
    pub log_set_level: GweFnLogSetLevel,
    /// Interned addon id of the plugin owner.
    pub addon_id: GweFnAddonId,
    /// Write the addon version into `buf` (`cap` bytes) and `out_len`.
    pub addon_version: GweFnAddonVersion,
    /// Write an addon directory path (`scope`: addon/data/profile) into `buf`.
    pub addon_dir: GweFnAddonDir,
    /// Opaque engine build id.
    pub engine_build_id: GweFnEngineBuildId,
    /// Plugin API version supported by the host.
    pub plugin_api_version: GweFnPluginApiVersion,
    /// Non-zero when called on the main thread.
    pub is_main_thread: GweFnIsMainThread,
    /// Non-zero when debug logging is enabled.
    pub is_debug_log: GweFnIsDebugLog,
    /// Intern a named event id.
    pub event_id: GweFnEventId,
    /// Declare an event schema (argument types and flags).
    pub event_declare: GweFnEventDeclare,
    /// Subscribe to a named event with default options.
    pub event_subscribe: GweFnEventSubscribe,
    /// Subscribe to a named event with explicit options.
    pub event_subscribe_ex: GweFnEventSubscribeEx,
    /// Unsubscribe by handle.
    pub event_unsubscribe: GweFnEventUnsubscribe,
    /// Emit a named event.
    pub event_emit: GweFnEventEmit,
    /// Non-zero when the event has subscribers.
    pub event_has_subscribers: GweFnEventHasSubscribers,
    /// Register a hook callback on a hook point.
    pub hook_register: GweFnHookRegister,
    /// Unregister a hook by handle.
    pub hook_unregister: GweFnHookUnregister,
    /// Non-zero when the hook point exists.
    pub hook_point_exists: GweFnHookPointExists,
    /// Get a registry record value.
    pub registry_get: GweFnRegistryGet,
    /// List registry records count.
    pub registry_list: GweFnRegistryList,
    /// Register a registry record owned by this plugin's addon.
    pub registry_register: GweFnRegistryRegister,
    /// Apply a data patch (`GwePatchOp` code, `value`).
    pub registry_patch: GweFnRegistryPatch,
    /// Remove a registry record owned by this plugin's addon.
    pub registry_remove: GweFnRegistryRemove,
    /// Define a record schema for a registry.
    pub registry_define: GweFnRegistryDefine,
    /// Get the schema of a registry.
    pub registry_schema: GweFnRegistrySchema,
    /// Subscribe to registry change notifications.
    pub registry_on_change: GweFnRegistryOnChange,
}

impl GweEngineApi {
    /// `size` value of a full v1 table (`sizeof(GweEngineApi)`).
    pub const SIZE: u32 = size_of::<GweEngineApi>() as u32;
}
