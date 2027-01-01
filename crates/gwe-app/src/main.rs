//! GWE spike application: CLI, headless offscreen renderer and winit window
//! mode with multi-camera rendering, screenshot readback and timing report.
//!
//! With `--root` the app loads a real level (`level.geom` + `level.cform` +
//! a real DDS texture) through `gwe-assets` / `gwe-assets-xray` and renders it;
//! `--test-scene` (or a failed load) keeps the procedural cube test scene.

// Wave 23A: the player controller, water field and network session moved to the
// `gwe-net-session` crate so the dedicated `gwe-headless --dedicated` server drives the
// exact same code; the imports keep the `crate::player`, `crate::net_app`, ... paths.
use gwe_net_session::{net_app, player, water_field};

mod audio_app;
mod startup;
#[cfg(feature = "alloc-report")]
mod alloc_report;
mod body_app;
mod controls_app;
mod cpu_pools;
mod cull;
mod cutaway_app;
mod details;
mod free_cam;
mod input_app;
mod window_input;
mod actor_environment;
mod items_app;
mod level;
mod npc;
mod npc_snow;
mod player_frame;
mod camera_motion;
mod fire_feedback;
mod shader_report;
mod sim_app;
mod sim_view;
mod statics;
mod moving_prop;
mod trample;
mod ui_app;
mod ui_lua_app;
mod campaign_fx;
mod x8_pickup_qa;
mod ui_router;
mod viewmodel_app;
mod weapon_app;
mod world_barrier;
mod world_view;
mod sim_owner;
mod transition_probe;
mod neighbors;
mod journey;
mod transit;
use gwe_headless::travel_policy;
mod diplomacy;
mod territory;
mod offline_routes;
mod climate;
mod ice;
mod climate_clock;
mod climate_temperature;
mod weather_app;
#[cfg(test)]
mod weather_app_tests;
mod hud_app;
mod dialog_app;
mod live_dialog;
mod pda_app;
mod console_app;
mod console_host;
mod cvars_app;
mod cvars_runtime;
mod overlays_ui;
mod os_stats;
mod registry_app;
mod resolution_app;
mod save_app;
mod save_menu_app;
mod save_ui;
mod stats_app;
mod frame_pace;
mod mt_timeline;
mod stress;
mod stress_platform;
mod stress_water;
mod frame_telemetry;
use std::cell::RefCell;
use std::collections::HashSet;
use std::path::Path;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Instant;

use gwe_input::{ActionId, Context};
use gwe_platform::{Flow, InputEvent, MouseButton, Platform, PlatformEvent, SharedWindow, WindowRef};
use gwe_profiler::ProfileMode;
use gwe_assets::AssetRoot;
use gwe_assets_xray::{dds_cube_atlas, DdsCubeAtlas};
use gwe_render::{
    animate_default_views, animate_views, effective_profile, resolve_clouds, CloudMode,
    CloudOverrides, CloudPreset, CloudProfileKind, CloudProfiles, CloudQuality, CloudSettings,
    FrameReport, RainSettings, RenderPreset, Renderer, RendererConfig, ShadowSettings, SkySettings,
    SkyTextures, ThunderboltSettings, TonemapMode, TonemapSettings, ViewFocus, ViewId, WaterMode,
    Weather,
    WeatherDay, WeatherFxMode, WeatherFxSettings, WorldTexture, WorldTextureFormat,
};
use gwe_rhi as rhi;
use gwe_rhi::{Capabilities, Device, DeviceDesc, RhiError, RhiInstance, TextureData};
use gwe_rhi_wgpu::{RenderBackend, WgpuInstance};
use gwe_ui::{PointerButton as UiPointerButton, UiEvent, UiKey};

const DEFAULT_ROOT: &str = r"D:\Games\GlobalWarRust";
/// Scroll step of one mouse-wheel notch for the Lua UI (`gwe-ui` scrolls in dp).
const WHEEL_DP_PER_NOTCH: f32 = 48.0;

#[derive(Clone, Debug)]
struct Config {
    root: String,
    /// Level name to load; `None` = default (`factory`, else first level).
    level: Option<String>,
    frames: u64,
    width: u32,
    height: u32,
    /// Window presentation mode (`r_window_mode` / `--window-mode`,
    /// `--fullscreen`, `--borderless`, `--windowed`).
    window_mode: gwe_platform::WindowMode,
    /// Graphics API for both windowed and offscreen rendering.
    backend: RenderBackend,
    /// Per-axis CLI overrides: `true` when `--width` / `--height` were passed
    /// on the CLI; the axis then wins over `r_resolution` / `--resolution`
    /// (plan 87 R2: one priority per axis, `--width`/`--height` >
    /// `r_resolution`).
    cli_width: bool,
    cli_height: bool,
    screenshot: Option<String>,
    headless: bool,
    vsync: bool,
    /// Skip asset loading and draw the procedural cube test scene.
    test_scene: bool,
    /// Allow the diagnostic procedural scene when a requested level fails to
    /// load (plan 90 L2): by default a requested level / game mode is strict
    /// and a missing world exits with code 2 before the window is created.
    allow_fallback: bool,
    /// Profiling mode (`--profile` / `GWE_PROFILE`, default `off`).
    profile: ProfileMode,
    /// Path of the JSON metrics dump written on exit (`--metrics-out`).
    metrics_out: Option<String>,
    /// Log filter (`--log-level`, env `RUST_LOG` overrides it when set).
    log_level: Option<String>,
    /// Number of animated skinned NPC instances to render (`--npcs`, 0 = off).
    npcs: u32,
    crowd: gwe_render::CrowdOptions,
    npc_models: Vec<String>,
    npc_gear: Vec<String>,
    npc_face_material: bool,
    /// First-person play mode (`--play`): player physics on `level.cform`,
    /// mouse look, WASD movement and the player camera.
    play: bool,
    /// Keep diagnostic inset cameras even in first-person play.
    demo_views: bool,
    /// Live initial preference, distinct from physical target availability.
    optic_views: bool,
    optic_targets: bool,
    stress_tape: Option<String>,
    stress_trace: Option<String>,
    stress_platform: bool,
    stress_water: Option<stress_water::Route>,
    /// Free inspection camera (`--free-cam`): WASD + mouse look, no player
    /// physics and no orbit animation; mutually exclusive with `--play`.
    free_cam: bool,
    /// World simulation (`--sim`): ticks `WorldSim` for the loaded level and
    /// renders its agents as skinned NPCs.
    sim: bool,
    /// Number of simulated agents (`--sim-agents`, default 200).
    sim_agents: usize,
    campaign_scale: u32,
    campaign_epoch_ms: u64,
    /// Maximum number of simulated agents rendered as skinned NPCs (`--sim-render`, default 64).
    transition_probe: bool,
    travel_alife: bool,
    level_transitions: bool,
    travel_wait_peers: usize,
    travel_route: Vec<String>,
    npc_travel: Option<(Vec<usize>, String)>,
    sim_render: usize,
    /// Culling distance of the simulated agents from the camera (`--sim-distance`, default 100 m).
    sim_distance: f32,
    /// Real combat inside the world simulation (`--combat`): NPC shots/damage.
    sim_combat: bool,
    /// GlobalWar UI screen shown over the scene (`--ui <screen>`), e.g.
    /// `gw_main_tiles`, `maingame_16`, `ui_mm_opt`; `None` = no UI overlay.
    ui: Option<String>,
    /// Localization language of the UI screen (`--ui-lang`, default `rus`).
    ui_lang: String,
    lua_ui_scale: f32,
    lua_campaign: bool,
    qa_x8_pickup: bool,
    lua_ui_dpi: bool,
    /// Lua UI module to load (`--ui-lua <module>`):
    /// `<root>/gamedata/scripts/<module>/main.lua`.
    ui_lua: Option<String>,
    /// Lua UI screen to present (`--ui-screen <name>`; default: module name).
    ui_screen: Option<String>,
    /// Attach the Rust-side HUD + inventory overlay (`--ui-hud`): built from
    /// the live shared gameplay state and drawn in the same UI frame as the
    /// Lua screen (requires `--ui-lua`).
    ui_hud: bool,
    /// Start with the HUD inventory panel open (`--hud-inventory`).
    hud_inventory: bool,
    /// Dialogue panel (`--dialog <id>`): the X-Ray dialogue graph of the
    /// opened root (`gwe-dialogs`) shown in a panel built on `gwe-ui`. Without
    /// `--ui-lua` the UI pass runs in overlay-only mode; with it the panel is
    /// appended after the Lua screen / HUD.
    dialog: Option<String>,
    /// NPC profile checked for `--dialog <id>` (`--dialog-profile <id>`):
    /// logs whether the profile offers the dialog (`character_desc*.xml`).
    dialog_profile: Option<String>,
    /// Disable per-view world frustum/far culling (`--no-cull`): every view
    /// draws all allowed geometry, respecting item state.
    no_cull: bool,
    moving_prop: Option<String>,
    /// Detailed cull stats (`--cull-stats`): split frustum vs far rejections
    /// (second companion cull pass per view) and log the per-view report.
    cull_stats: bool,
    /// Override the far plane of every view camera in meters (`--view-far`).
    view_far: Option<f32>,
    /// Freeze the orbit animation clock at this time in seconds
    /// (`--fixed-time`) for reproducible screenshots / A/B comparisons.
    fixed_time: Option<f32>,
    /// Draw-range budget factor of the culler (`--cull-budget`, default 1;
    /// `0` = every exact visible run, unlimited draw calls).
    cull_budget: u32,
    /// Skip the spawn static objects (`--no-statics`).
    no_statics: bool,
    /// Append the `level.cform` collider overlay (`--draw-colliders`).
    draw_colliders: bool,
    /// PBR-lite materials (THM bump maps + specular): on by default,
    /// `--no-pbr` turns the bump / specular slots off (A/B baseline).
    /// PBR-lite materials (THM bump maps + specular): on by default,
    /// `--no-pbr` turns the bump / specular slots off (A/B baseline).
    pbr: bool,
    /// Strict geometry (`--strict-geom`): a level whose `level.geom` has a
    /// vertex buffer with damaged data (plan 86 M1) fails to load instead of
    /// only logging the rejected buffer.
    strict_geom: bool,
    /// Cascaded shadow maps (`--shadows`): off by default (pixel-identical to
    /// no shadows); the other `--shadow-*` flags tune the settings.
    shadows: bool,
    /// Shadow map resolution per cascade (`--shadow-res`, default 2048).
    shadow_res: u32,
    /// Shadow cascades (`--shadow-cascades`, default 2).
    shadow_cascades: u32,
    /// Furthest shadow distance (`--shadow-distance`, default 120 m).
    shadow_distance: f32,
    /// PCF radius (`--shadow-pcf`, default 1 = 3x3).
    shadow_pcf: u32,
    /// Tone mapping curve (`--tonemap`, default `none`).
    tonemap: TonemapMode,
    /// Exposure multiplier (`--exposure`, default 1.0).
    exposure: f32,
    /// HDR pipeline (`--hdr` default on, `--no-hdr` = legacy in-shader tone
    /// mapping): scene views render linear colour into `Rgba16Float` targets
    /// and exposure / tone mapping run in the Primary Composite pass.
    hdr: bool,
    /// Deferred-lite pipeline (`--deferred`): GBuffer -> full-screen lighting
    /// -> sky -> transparent forward; off by default (forward scene pass).
    deferred: bool,
    contact_shadows: bool,
    contact_ao: bool,
    gtao: bool,
    local_bounce: bool,
    visual_options: cvars_app::VisualOptions,
    rt_profile: u32,
    floor_probes: bool,
    /// Detail objects (X-Ray `level.details`: grass / clutter; `--details
    /// on|off` / `--no-details`): on by default when the level ships the file.
    details: bool,
    /// Detail radius / fade distance in metres (`--detail-radius`, 5..60,
    /// default 30).
    detail_radius: f32,
    /// Detail decompression density (`--detail-density`, 0.1..0.99, default
    /// 0.6 = X-Ray `r__detail_density`).
    detail_density: f32,
    /// Extra instance scale multiplier (`--detail-scale`, 0.2..4, default 1).
    detail_scale: f32,
    /// `r__detail_height` decompression height/scale (`--detail-height`,
    /// 0.01..16, default 1).
    detail_height: f32,
    detail_trample: bool,
    /// Procedural sky pass (`--sky` default on, `--no-sky` disables it).
    sky: bool,
    /// Weather file name (`--weather <name>` → `weathers/<name>.ltx`) for the
    /// sky colours + fog; `None` = default clear sky.
    weather: Option<String>,
    /// Hour section of the weather file (`--weather-hour HH`, 0..=23; default
    /// 12 = the noon `*_12` section).
    weather_hour: u8,
    /// Weather effects v2 mode (`--weather-fx low|high` / `r_weather_fx`):
    /// `low` (default) = off, `high` = lightning + lens flares.
    weather_fx: WeatherFxMode,
    /// Lightning bolts + flash (`--no-lightning` / `r_lightning`).
    lightning: bool,
    /// Sun / moon lens flares (`--no-flares` / `r_flares`).
    flares: bool,
    /// Hourly weather cycle (`--weather-cycle <seconds per game day>`,
    /// 0 = off: frozen at `--weather-hour`).
    weather_cycle: f32,
    /// Cloud layer of the weather (`--no-clouds` disables it; A/B).
    clouds: bool,
    /// Cloud system overrides (`--clouds <mode>`, `--cloud-density`,
    /// `--cloud-opacity`, `--cloud-shadow`, `--cloud-speed`, `--cloud-scale`,
    /// `--clouds-quality`; wave 21).
    cloud_overrides: CloudOverrides,
    /// Water shader branch for `effects\water` materials (`--no-water` = A/B).
    water: bool,
    water_ssr: bool,
    /// Water shader mode (`--water xray|high` / `--water-quality`): default
    /// `xray` keeps the Wave 20B port, `high` is GWE water v2.
    water_mode: WaterMode,
    /// Free camera override (`--camera x,y,z,yaw_deg,pitch_deg`) applied to
    /// every view after the orbit / player camera; `None` keeps the normal
    /// camera logic.
    camera: Option<[f32; 5]>,
    /// Deterministic motion for headless temporal comparisons.
    camera_sweep: Option<CameraSweep>,
    visual_cadence: Option<visual_cadence::Cadence>,
    wind_sweep: Option<visual_cadence::WindSweep>,
    /// Rain streaks from `rain_density` (`--no-rain` = A/B).
    rain: bool,
    /// Cutaway targets (`--cutaway-entity`, repeatable / comma list):
    /// `player`, `npc:<i>`, `agent:<i>` or bare `<i>` (agent under `--sim`,
    /// otherwise a decorative NPC).
    cutaway_entities: Vec<cutaway_app::CutawayEntity>,
    /// `--dump-bindings`: print the serialized binding layout and exit.
    dump_bindings: bool,
    /// `--bind <action>=<binding>` entries (applied in order, saved to
    /// `<root>/appdata/controls.ltx`); `[context.]action=binding` or
    /// `action=none` (unbind).
    binds: Vec<String>,
    /// `--reset-bindings`: restore the default layout and save it.
    reset_bindings: bool,
    /// Sound (`--no-audio` disables it; enabled by default).
    no_audio: bool,
    /// Master volume multiplier (`--audio-volume F`, 0..=2, default 1.0).
    audio_volume: f32,
    /// `--items-selftest`: scripted pickup + `player_damaged` event at
    /// startup (verifies the item/inventory/event pipeline and logs the
    /// results).
    items_selftest: bool,
    /// `--rpreset <name>`: X-Ray render preset (wave 20A):
    /// `gamedata/configs/rspec_<name>.ltx` (+ optional
    /// `shaders_new_<name>.ltx` overlay), names in [`gwe_render::RPRESET_NAMES`].
    rpreset: Option<String>,
    /// `--rspec <path>`: explicit render preset/spec file (`rspec_*.ltx`,
    /// `shaders_new_*.ltx`, `shaders_vanilla.ltx`); mutually exclusive with
    /// `--rpreset`.
    rspec: Option<String>,
    /// `--report-shaders`: print the level blender-name inventory + GWE
    /// family coverage (no GPU) and exit.
    report_shaders: bool,
    /// External shader file options (`--shader-dir`, `--shader-cache`,
    /// `--pipeline-cache`, `--shader-cache-clear`), filled once by the CLI parser.
    shader_files: gwe_render::shader_files::ShaderFileOptions,
    /// CLI flags explicitly given (preset values do not override them).
    cli_shadows: bool,
    cli_shadow_distance: bool,
    cli_shadow_pcf: bool,
    cli_tonemap: bool,
    /// Multipliers applied to the [`gwe_render::Environment`] after the
    /// preset (`r2_sun_lumscale`, `r2_sun_lumscale_amb`); `1.0` without a
    /// preset keeps the renderer defaults unchanged.
    sun_lumscale: f32,
    amb_lumscale: f32,
    /// `--cvar name=value` arguments (repeatable, applied with `set_from_cli`).
    cvars: Vec<String>,
    /// Separate passable water only for offline worlds. Build it on slot
    /// load too, since the slot's gameplay settings arrive after world setup.
    prepare_local_ice: bool,
    optimize_water: bool,
    /// `--exec <cmd; cmd>` / `--exec <file>`: console lines run at start-up
    /// after init (windowed and headless; results logged).
    exec: Vec<String>,
    /// `--host`: listen-server UDP session (`net_port`, `net_max_clients`).
    net_host: bool,
    /// `--connect <ip:port>`: join a host session (mutually exclusive with `--host`).
    net_connect: Option<String>,
    /// `--port <N>`: UDP port of `--host` (alias of `net_port`, 1..65535).
    net_port: u16,
    /// `--max-clients <N>`: client slots of `--host` (alias of `net_max_clients`, 1..64).
    net_max_clients: usize,
    /// `--net-auto-move`: drive the local player with a deterministic synthetic walk/jump
    /// input and pace the headless loop at 60 Hz (automated host+client runs/tests, wave 22B).
    net_auto_move: bool,
    charged_jump: bool,
    camera_motion: Option<camera_motion::Strength>,
    /// `--net-script <spec>`: client-side scripted intents sent once connected (wave 22C),
    /// e.g. `wait:500,fire:nearest,wait:500,reload,pickup:nearest`.
    net_script: Option<String>,
    /// `--net-demo-item`: host adds a synthetic `medkit` item near the host spawn point for
    /// the scripted pickup demo / tests (wave 22C).
    net_demo_item: bool,
    /// `--name <string>`: player / host display name (1..=32 printable chars, default `player`).
    net_name: String,
    /// `--save <slot>`: write the world save to `<root>/appdata/saves/<slot>.gwesave` on exit.
    save: Option<String>,
    /// `--load <slot>`: load `<root>/appdata/saves/<slot>.gwesave` at start-up
    /// (after world/player/Lua init, before the first frame/tick).
    load: Option<String>,
    /// `--save-menu` (44D): open the save / load menu panel at start (windowed).
    save_menu: bool,
    /// HUD weapon viewmodel OGF (`--viewmodel <ogf>`, relative to
    /// `gamedata/meshes`); `None` = disabled (zero cost, default).
    viewmodel: Option<String>,
    /// Force aim mode of the viewmodel (`--viewmodel-aim`, deterministic
    /// screenshots; otherwise the `Aim` action / RMB drives it).
    viewmodel_aim: bool,
    flashlight: bool,
    /// `--laser`: laser sight (ЛЦУ) on the HUD viewmodel — one physics ray from
    /// the camera through the `dot` bone of the current pose + the additive
    /// dot glow at the hit (`Renderer::set_laser_dot`). Requires `--viewmodel`;
    /// `false` = disabled (zero cost, default).
    laser: bool,
    /// `--laser-color rrggbb`: dot tint override (`LaserConfig::color`).
    laser_color: Option<[f32; 3]>,
    /// `--laser-range <m>`: effective range override (`LaserConfig::range`).
    laser_range: Option<f32>,
    /// `--viewmodel-left <ogf>`: left hand / offhand HUD model OGF relative to
    /// `gamedata/meshes` (drawn through `HudLayer::Offhand`; no aim solver, no
    /// laser). May be given without `--viewmodel`; `None` = offhand off (zero
    /// cost).
    viewmodel_left: Option<String>,
    /// `--hud-suit <section>` (alias `--hud-profile <section>`): actor / outfit
    /// config section whose `player_hud_section` / `player_hud_section_left`
    /// hands profile is resolved from `gwe-items::hud` (plan 48, wave 2C-2).
    /// `None` = built-in rig constants (no config parsing).
    hud_suit: Option<String>,
    /// `--hud-item <section>`: weapon / item config section of the right slot
    /// (`hud = <section>` / `hud_item_measures` / `hud_fov`); also resolves the
    /// right model when `--viewmodel` is absent. `None` = no profile.
    hud_item: Option<String>,
    /// `--hud-item-left <section>`: weapon / item config section of the left /
    /// offhand slot (resolves its model when `--viewmodel-left` is absent).
    hud_item_left: Option<String>,
    /// First-person body rig (`--body-rig`, plan 48 wave 2C): visible legs /
    /// lower body of the worn suit; `false` = disabled (zero cost, default).
    body_rig: bool,
    /// `--body-visual <ogf>`: explicit body model override (relative to
    /// `gamedata/meshes`); `None` = resolve from the game configs.
    body_visual: Option<String>,
    /// `--body-mask <lower|all>`: precomputed body visibility mask preset.
    body_mask: body_app::MaskPreset,
    body_cut_caps: bool,
    /// `--body-shadow`: let the body cast CSM shadows (default: receiver only).
    body_shadow: bool,
    /// Weapon section (`--weapon <section>`): stats + visual from the item
    /// registry (`gwe-items`), local fire/reload (`Action::Fire` single shot
    /// per press, `Action::Reload`), bullet FX + `shot` sound; `None` =
    /// disabled (zero cost, default).
    weapon: Option<String>,
    weapon_scope: Option<String>,
    weapon_suppressor: Option<String>,
    weapon_laser: Option<String>,
    /// `--weapon-auto <ticks>`: synthetic firing every N weapon ticks (auto
    /// reload when empty; tests/benches; `0` = off, default).
    weapon_auto: u64,
    projectile_speed: u32,
    weapon_camera_ray: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            root: DEFAULT_ROOT.to_string(),
            level: None,
            frames: 0,
            width: 1280,
            height: 720,
            window_mode: gwe_platform::WindowMode::Windowed,
            backend: RenderBackend::Auto,
            cli_width: false,
            cli_height: false,
            screenshot: None,
            headless: false,
            vsync: true,
            test_scene: false,
            allow_fallback: false,
            profile: ProfileMode::Off,
            metrics_out: None,
            log_level: None,
            npcs: 6,
            crowd: Default::default(),
            npc_models: Vec::new(),
            npc_gear: Vec::new(),
            npc_face_material: true,
            play: false,
            demo_views: false,
            optic_views: true,
            optic_targets: false,
            stress_tape: None,
            stress_trace: None,
            stress_platform: false,
            stress_water: None,
            free_cam: false,
            sim: false,
            sim_agents: 200,
            campaign_scale: 1,
            campaign_epoch_ms: 0,
            transition_probe: false,
            travel_alife: false,
            level_transitions: false,
            travel_wait_peers: 0,
            travel_route: Vec::new(),
            npc_travel:None,
            sim_render: 64,
            sim_distance: sim_view::DEFAULT_CULL_DISTANCE,
            sim_combat: false,
            ui: None,
            ui_lang: "rus".to_string(),
            lua_ui_scale: 1.0,
            lua_campaign: false,
            qa_x8_pickup: false,
            lua_ui_dpi: false,
            ui_lua: None,
            ui_screen: None,
            no_cull: false,
            moving_prop: None,
            cull_stats: false,
            ui_hud: false,
            hud_inventory: false,
            dialog: None,
            dialog_profile: None,
            view_far: None,
            fixed_time: None,
            cull_budget: cull::DEFAULT_RANGE_BUDGET_FACTOR,
            no_statics: false,
            draw_colliders: false,
            pbr: true,
            strict_geom: false,
            shadows: false,
            shadow_res: ShadowSettings::default().resolution,
            shadow_cascades: ShadowSettings::default().cascades,
            shadow_distance: ShadowSettings::default().max_distance,
            shadow_pcf: ShadowSettings::default().pcf_radius,
            tonemap: TonemapMode::None,
            exposure: 1.0,
            hdr: true,
            deferred: false,
            contact_shadows: false,
            contact_ao: false,
            gtao: false,
            local_bounce: false,
            visual_options: cvars_app::VisualOptions::read(&gwe_core::CVars::new()),
            rt_profile: 0,
            floor_probes: false,
            details: true,
            detail_radius: details::DEFAULT_RADIUS,
            detail_density: gwe_assets_xray::details::DEFAULT_DETAIL_DENSITY,
            detail_scale: details::DEFAULT_SCALE,
            detail_height: details::DEFAULT_HEIGHT,
            detail_trample: true,
            sky: true,
            weather: None,
            weather_hour: 12,
            weather_fx: WeatherFxMode::Low,
            lightning: true,
            flares: true,
            weather_cycle: 0.0,
            clouds: true,
            cloud_overrides: CloudOverrides::default(),
            water: true,
            water_ssr: false,
            water_mode: WaterMode::Xray,
            camera: None,
            camera_sweep: None,
            visual_cadence: None,
            wind_sweep: None,
            rain: true,
            cutaway_entities: Vec::new(),
            dump_bindings: false,
            binds: Vec::new(),
            reset_bindings: false,
            no_audio: false,
            audio_volume: 1.0,
            items_selftest: false,
            rpreset: None,
            rspec: None,
            report_shaders: false,
            shader_files: gwe_render::shader_files::ShaderFileOptions::default(),
            cli_shadows: false,
            cli_shadow_distance: false,
            cli_shadow_pcf: false,
            cli_tonemap: false,
            sun_lumscale: 1.0,
            amb_lumscale: 1.0,
            cvars: Vec::new(),
            prepare_local_ice: false,
            optimize_water: true,
            exec: Vec::new(),
            net_host: false,
            net_connect: None,
            net_port: net_app::DEFAULT_PORT,
            net_max_clients: net_app::DEFAULT_MAX_CLIENTS,
            net_name: net_app::DEFAULT_NAME.to_string(),
            net_auto_move: false,
            charged_jump: false,
            camera_motion: None,
            net_script: None,
            net_demo_item: false,
            save: None,
            load: None,
            save_menu: false,
            viewmodel: None,
            viewmodel_aim: false,
            flashlight: false,
            laser: false,
            laser_color: None,
            laser_range: None,
            viewmodel_left: None,
            hud_suit: None,
            hud_item: None,
            hud_item_left: None,
            body_rig: false,
            body_visual: None,
            body_mask: body_app::MaskPreset::Lower,
            body_cut_caps: false,
            body_shadow: false,
            weapon: None,
            weapon_scope: None,
            weapon_suppressor: None,
            weapon_laser: None,
            weapon_auto: 0,
            projectile_speed: 0,
            weapon_camera_ray: false,
        }
    }
}

fn print_help() {
    println!("gwe — GlobalWar Engine render spike (multi-camera, FrameGraph v0)\n");
    println!("Usage: gwe [OPTIONS]");
    println!("  --root <path>        game data root (default: {DEFAULT_ROOT})");
    println!("  --level <name>       level to load (default: factory, else first level)");
    println!("  --test-scene         render the procedural cube test scene (no assets; deliberate diagnostic mode)");
    println!("  --allow-fallback     if a requested level cannot be loaded, render the procedural diagnostic scene (run-outcome outcome=fallback) instead of the strict exit code 2; without it any explicit --level / game mode / save / net request is strict");
    println!("  --frames N           render N frames then exit (0 = unlimited, default 0)");
    println!("  --width W            primary width in pixels (default 1280)");
    println!("  --height H           primary height in pixels (default 720)");
    println!("  --resolution WxH     window / render resolution, e.g. 1920x1080 (alias of r_resolution; --width/--height win)");
    println!("  --window-mode <m>    presentation mode: windowed (default) | borderless | fullscreen (alias of r_window_mode)");
    println!("  --fullscreen         same as --window-mode fullscreen");
    println!("  --borderless         same as --window-mode borderless");
    println!("  --windowed           same as --window-mode windowed");
    println!("  --screenshot <file>  save the last Primary frame as PNG");
    println!("  --headless           render offscreen without a window");
    println!("  --host               host a UDP session: listen on --port (net_port) and accept --max-clients players");
    println!("  --connect <ip:port>  join a host session, e.g. 127.0.0.1:27015 (mutually exclusive with --host)");
    println!("  --port N             UDP port of --host (alias of net_port, 1..65535, default 27015)");
    println!("  --max-clients N      client slots of --host (alias of net_max_clients, 1..64, default 8)");
    println!("  --camera-motion      enable full camera motion outside ADS (off by default)");
    println!("  --camera-minimal     enable 25% bob and landing, no roll (takes priority over --camera-motion)");
    println!("  --camera-bob N       step motion, 0..1 (overrides either enabled profile in any order)");
    println!("  --camera-roll N      gait and strafe roll, 0..1 (same override rules)");
    println!("  --camera-landing N   landing motion, 0..1 (same override rules)");
    println!("  --charged-jump       offline: release to jump, hold 10 ticks for full height");
    println!("  --net-auto-move      automate host+client runs: synthetic walk/jump input, 60 Hz headless pacing");
    println!("  --net-script <spec>  client scripted intents once connected: wait:<ms>, fire[:id|nearest], reload, interact[:id|nearest][:none|dialog|trade|use], use[:id|nearest], pickup[:id|nearest]");
    println!("  --net-demo-item      host adds a demo 'medkit' item near the host spawn (scripted pickup runs)");
    println!("  --name <string>      player / host name in the session (1..32 printable chars, default player)");
    println!("  --backend <api>      graphics API: auto (default) | vulkan | dx12 (Windows). Alias of r_backend");
    println!("  --no-vsync           disable vertical sync (window mode)");
    println!("  --fps-cap N          frame rate cap in FPS, 0 = unlimited (alias of r_fps_cap; 0..1000)");
    println!("  --profile <mode>     profiling mode: off|metrics|tracy|all (default off, env GWE_PROFILE)");
    println!("  --metrics-out <path> write CPU zone / GPU pass metrics as JSON on exit");
    println!(
        "  --no-npc-lod / --no-npc-shadow-cull   disable automatic mesh reduction / caster tests"
    );
    println!("  --npc-vram-mib N / --npc-vertex-limit N   crowd payload / exported vertices per mesh (0 = no extra cap)");
    println!("  --npc-model PATH      extra body OGF compatible with hero rig, repeatable");
    println!("  --npc-gear BONE=PATH  rigid OGF attachment at the specified joint, repeatable");
    println!("  --npcs N             decorative animated skinned NPCs in front of the player (default 6, 0 = none); no physics/collisions — simulated NPCs are --sim --sim-agents N");
    println!("  --play               first-person player on level.cform (WASD/mouse/Shift/Space, Escape releases capture)");
    println!("  --3d-scopes / --no-3d-scopes   switch supported sights between PiP and 2D (default PiP, live g_3d_scopes)");
    println!("  --demo-views         show the diagnostic ScopeLens and RearView insets during play");
    println!("  --stress-cameras 1|3 select total views for --play (one primary or all demo views)");
    println!("  --stress-water player|npc|prop,X,Z,FRAME[,HEIGHT]  offline water contact route, height in metres");
    println!("  --stress-platform     moving foot support in offline --headless --play --body-rig --npcs 0");
    println!("  --stress-tape <csv>  deterministic movement commands, one per local headless tick");
    println!("  --stress-trace <csv> write headless tick, pose, selection and submit timings (metrics)");
    println!("  --viewmodel <ogf>    HUD weapon viewmodel OGF relative to gamedata/meshes (e.g. dynamics/weapons/wpn_9a91/wpn_9a91.ogf); hands profile auto-attached from [actor] player_hud_section (configs/creatures/actor.ltx) unless --hud-suit/--hud-item* is given; off by default (zero cost)");
    println!("  --viewmodel-aim      force aim mode for the viewmodel (scope bone centred in NDC 0,0; deterministic screenshots)");
    println!("  --weapon <section>   local player weapon from the item registry (e.g. wpn_ak74_n): stats + HUD model from its visual when --viewmodel is absent; Action::Fire single shot, Action::Reload, bullet FX + shot sound; off by default (zero cost)");
    println!("  --weapon-suppressor <section>  configure a compatible suppressor (--weapon); toggle with weapon_suppressor_attached");
    println!("  --weapon-laser <section>  mount a laser alongside the sight (--laser enables the beam)");
    println!("  --weapon-scope <section>  mount a compatible sight or laser module (--laser) on the HUD weapon (--play --weapon)");
    println!("  --weapon-camera-ray  fire synthetic shots from the headless --camera override");
    println!("  --projectile-speed N  player and NPC projectile speed in m/s (1..5000, default hitscan)");
    println!("  --weapon-auto N      synthetic test/bench firing: one shot every N weapon ticks (reload when empty); requires --weapon");
    println!("  --flashlight         start with the player flashlight on (action: flashlight)");
    println!("  --moving-prop interactive  Interact within 2 m to swing a door or grab a small physics prop. Interact again to drop it. G throws a grenade");
    println!("  Network: both peers use --play --moving-prop interactive, host adds --sim. Host moves bodies and simulates grenade throws.");
    println!("  --moving-prop all     all physics props and doors, or inventory boxes on maps without either");
    println!("  --moving-prop boxes   test paper boxes at every inventory box spawn");
    println!("  --moving-prop auto|door|body|ID|box@ID|all|boxes  drive spawn bodies in offline --play or --sim (120-tick cycle)");
    println!("  --laser              laser sight (ЛЦУ) on the HUD viewmodel: ray from the camera through the `dot` bone, additive dot glow at the physics hit; requires --viewmodel (off by default, zero cost)");
    println!("  --laser-color rrggbb dot tint in hex, e.g. ff2010 (default from LaserConfig: ff0000)");
    println!("  --laser-range M      effective laser range in metres, 0.1..=20000 (default 20000 from LaserConfig)");
    println!("  --viewmodel-left <ogf>  left hand / offhand HUD model OGF relative to gamedata/meshes, drawn in HudLayer::Offhand (no aim, no laser; may be used without --viewmodel; off by default, zero cost)");
    println!("  --hud-suit <section>    actor / outfit config section (alias --hud-profile) whose hands profile (player_hud_section / player_hud_section_left) is resolved from gwe-items::hud; needs a model or --hud-item flag; optional with --viewmodel (auto-attach from [actor] player_hud_section)");
    println!("  --hud-fov <deg>      vertical equipment FOV (30..110, default 52)");
    println!("  --hud-offset-z <m>   equipment depth (-0.15..0.30, default -0.09, positive forward)");
    println!("  --hud-item <section>    weapon / item config section of the right slot: hud = <section>, hud_item_measures (hands_attach/item_attach/_16x9), hud_fov, anchors; also resolves the right model when --viewmodel is absent");
    println!("  --hud-item-left <section> weapon / item config section of the left / offhand slot (resolves its model when --viewmodel-left is absent)");
    println!("  --body-rig           first-person body rig: visible legs / lower body of the worn suit in the Primary view (off by default, zero cost)");
    println!("  --body-visual <ogf>  body model override relative to gamedata/meshes (default: [actor] visual of configs/creatures/actor.ltx); requires --body-rig");
    println!("  --body-mask lower|all  precomputed body visibility mask preset (default lower = legs, belt and abdomen); requires --body-rig");
    println!("  --body-shadow        let the body cast CSM shadows through the existing skinned shadow pass (default: receiver only); requires --body-rig");
    println!("  --free-cam           inspection camera: WASD move, Space/Ctrl up/down, mouse look, Shift x4, wheel speed, Esc release (start pose: --camera or the default camera)");
    println!("  --sim                tick the world simulation (WorldSim) and render its agents as skinned NPCs");
    println!("  --sim-agents N       number of simulated agents (default 200)");
    println!("  --sim-render N       max simulated agents rendered as skinned NPCs (default 64)");
    println!("  --sim-distance M     culling distance of simulated agents from the camera (default 100 m)");
    println!("  --combat             real combat in the world simulation (--sim): NPC shots and damage");
    println!("  --ui <screen>        GlobalWar UI screen to overlay (e.g. gw_main_tiles, maingame_16, ui_mm_opt)");
    println!("  --ui-lang rus|eng    UI localization language (default rus)");
    println!("  --ui-lua <module>    Lua UI module (scripts/<module>/main.lua) drawn through the UI pass");
    println!("  --lua-campaign        Enable the GlobalWar campaign (WorldSim on the host or offline)");
    println!("  --qa-x8-pickup        Start near the laboratory documents with their original task active");
    println!("  --lua-ui-dpi          Use monitor DPI as the minimum base UI scale");
    println!("  --lua-ui-scale N      Lua screen and HUD accessibility multiplier, 0.75..2 (default 1)");
    println!("  --ui-screen <name>   Lua UI screen to present (default: the module name)");
    println!("  --ui-hud            attach the Rust HUD + inventory overlay (with --ui-lua)");
    println!("  --hud-inventory     start with the HUD inventory panel open");
    println!("  --dialog <id>        open the X-Ray dialogue <id> (J to reopen during play)");
    println!("  --dialog-profile N   also check that dialog <id> is offered to NPC profile N");
    println!("  --no-cull            disable spatial culling, keep pickup and exclusion masks");
    println!("  --cull-stats         per-view visible visuals/batches/ranges + frustum/far cull split");
    println!("  --view-far M         override the camera far plane of every view in meters (play default 700 m)");
    println!("  --fixed-time S       freeze the animation clock (orbit + play, weather/water/rain) at S seconds");
    println!("  --camera-sweep FIRST,LAST,X,Y,Z,YAW,PITCH  interpolate --camera between 1-based headless frames");
    println!("  --visual-fps HZ[,HZ...]  repeat visual frame intervals from --fixed-time in headless mode");
    println!("  --wind-sweep V0,DEG0,V1,DEG1,SEC  interpolate wind at --visual-fps (m/s, degrees)");
    println!("  --camera X,Y,Z,YAW,PITCH  free camera override in meters / degrees (all views, after orbit/player camera)");
    println!("  --cull-budget N      draw-range budget factor of the culler (default 2, 0 = exact runs)");
    println!("  --no-portal-cull     legacy flag, ignored (world culling already uses frustum + far)");
    println!("  --no-statics         skip the spawn static objects from level.spawn (default: drawn)");
    println!("  --draw-colliders     draw the level.cform collider trimesh (green additive lines, debug)");
    println!("  --no-pbr             disable PBR-lite world materials (THM bump maps / specular; default on)");
    println!("  --strict-geom        fail the level load on a damaged vertex buffer (short record / non-finite vertex)");
    println!("  --shadows            enable cascaded shadow maps (default: off)");
    println!("  --shadow-res N       shadow map resolution per cascade, 256..4096 (default 2048)");
    println!("  --shadow-cascades N  number of shadow cascades, 1..4 (default 2)");
    println!("  --shadow-distance M  furthest shadow distance in meters, 1..5000 (default 120)");
    println!("  --shadow-pcf N       PCF kernel radius: 0 = 1x1, 1 = 3x3, 2 = 5x5 (default 1)");
    println!("  --tonemap MODE       tone mapping: none|reinhard|aces|xray (default none; `xray` = X-Ray white-point 1.7 curve)");
    println!("  --exposure F         exposure multiplier before tone mapping (default 1.0)");
    println!("  --hdr                HDR pipeline: Rgba16Float scene targets + tone map in Composite (default)");
    println!("  --no-hdr             legacy pipeline: exposure/tonemap inside the scene shaders");
    println!("  --deferred           deferred-lite: GBuffer (G0/G1/G2 + depth) -> full-screen lighting -> sky -> transparent forward");
    println!("  --contact-ao / --no-contact-ao   short-range AO (primary deferred view, default off)");
    println!("  --gtao / --no-gtao   horizon AO replaces --contact-ao (primary deferred view, default off)");
    println!("  --contact-shadows / --no-contact-shadows   sun contacts and NPC shadows from lamps and flashlight (primary deferred view, default off)");
    println!("  --local-bounce / --no-local-bounce   indirect light on nearby characters (primary deferred view, default off)");
    println!("  --no-deferred        forward scene pass (default)");
    println!("  --floor-probes / --no-floor-probes   baked floor bounce on characters (deferred, default off)");
    println!("  --details on|off     detail objects (level.details grass / clutter): on = draw when the level has the file (default), off = disabled");
    println!("  --no-details         same as `--details off`");
    println!("  --detail-radius M    detail radius / fade distance in meters, 5..60 (default 30)");
    println!("  --detail-density F   detail decompression density r__detail_density, 0.1..0.99 (default 0.6)");
    println!("  --detail-scale F     detail instance scale multiplier, 0.2..4 (default 1.0)");
    println!("  --detail-height F    detail decompression height r__detail_height, 0.01..16 (default 1.0)");
    println!("  --sky                procedural sky pass (default)");
    println!("  --no-sky             disable the procedural sky pass");
    println!("  --weather <name>     weather file gamedata/configs/weathers/<name>.ltx (e.g. weather_default_clear)");
    println!("  --weather-hour HH    hour section of the weather file (0..=23, default 12 = noon `*_12`)");
    println!("  --weather-fx <low|high>  weather effects v2: low = off (default), high = lightning bolts + sky/fog flash + sun/moon lens flares");
    println!("  --no-lightning       disable the lightning in --weather-fx high (`r_lightning 0`)");
    println!("  --no-flares          disable the lens flares in --weather-fx high (`r_flares 0`)");
    println!("  --weather-cycle S    resample the weather file's 24 hour sections at S seconds per game day (0 = frozen at --weather-hour)");
    println!("  --weather-visual / --no-weather-visual  weather visual v2 master (height fog, wet surfaces, 2nd rain layer, gusts; automatic wetness on by default)");
    println!("  --weather-fog / --no-weather-fog  analytic height fog (with --weather-visual), replaces the legacy exponential fog");
    println!("  --weather-fog-density F   height fog density at base 1/m, 0..=1 (0 = auto from weather fog_density/fog_distance)");
    println!("  --weather-fog-falloff F   height fog exponential falloff 1/m, 0..=10 (default 0.12)");
    println!("  --weather-fog-base M      height fog base height in metres, -1000..=5000 (default 0)");
    println!("  --weather-fog-top M       height fog top clamp in metres, -1000..=10000 (default 300)");
    println!("  --weather-wet F           wet surface factor, -1..=1 (-1 = auto from weather rain_density, default -1)");
    println!("  --weather-rain-layers N   rain layers: 1 legacy (default) | 2 near streaks + far veil");
    println!("  --weather-gust F          wind gust factor 0..=1 (default 0)");
    println!("  --weather-gust-period S   wind gust period seconds 0.5..=60 (default 4)");
    println!("  --campaign-scale N   new world clock multiplier (1..60, default 1), including offline ALife and dynamic weather");
    println!("  --campaign-epoch-ms N  initial campaign timestamp in milliseconds (default 0, restored from saves)");
    println!("  --npc-travel I[,J]:LEVEL  send an NPC or party through a linked exit (--headless --sim --play)");
    println!("  --travel-wait-peers N   wait for N joined clients before starting a host route");
    println!("  --travel-route A,B   exercise linked destinations in headless --play");
    println!("  --travel-alife       enable local ALife squads with level transitions (--play)");
    println!("  --level-transitions  host-led or offline travel via level changers (--play)");
    println!("  --probe-transitions  report level changer volumes and player crossings without teleporting (--play)");
    println!("  --weather-dynamic [seed]  dynamic weather transitions: hold 240 s / blend 10 s between clear|pasmurno|rain|groza (deterministic seed, default 1; default off)");
    println!("  --no-weather-dynamic      disable dynamic weather (same as `--weather-dynamic off` / `r_weather_dynamic 0`)");
    println!("  --weather-dynamic-seed N  dynamic weather PRNG seed, 0..=2147483647 (default 1; alias of r_weather_dynamic_seed)");
    println!("  --weather-dynamic-hold S  dynamic weather dwell duration seconds, 1..=3600 (default 240)");
    println!("  --weather-dynamic-blend S dynamic weather blend duration seconds, 0.5..=120 (default 10)");
    println!("  --no-clouds          no cloud layer at all (same as `--clouds off`; default on)");
    println!("  --clouds <mode>      cloud system: auto = follow the weather profile (default), off = no clouds (zero cost),");
    println!("                       legacy = the previous `sky_oblaka` two-layer look, cirrus|altocumulus|cumulus|mixed|stratus|nimbus|storm =");
    println!("                       a fixed profile, rts = sparse high cirrus without ground shadows, cinematic = maximal layers");
    println!("  --cloud-density F    cloud coverage multiplier (0 = empty, 1 = profile, default 1)");
    println!("  --cloud-opacity F    cloud opacity multiplier (0.3-0.5 = translucent, default 1)");
    println!("  --cloud-shadow F     ground cloud shadow strength 0..=1 (0 = no cloud shadows, default 1)");
    println!("  --cloud-speed F      cloud drift / evolution speed multiplier (0 = static, default 1)");
    println!("  --cloud-scale F      cloud form scale multiplier (bigger = larger, sparser clouds, default 1)");
    println!("  --clouds-quality <low|high>  cloud sampling: low = 1 octave / 2 layers, high = 2 octaves / 3 layers (default high)");
    println!("  --no-water           water materials keep the plain alpha-blend pipeline (default: water shader)");
    println!("  --water <xray|high>  water shader: xray = Wave 20B port (default), high = GWE water v2 (waves, Fresnel, sun glint, soft depth)");
    println!("  --water-ssr / --no-water-ssr   screen-space reflections for high water (HDR deferred, default off)");
    println!("  --water-quality <xray|high>  alias of --water <mode> (low = xray)");
    println!("  --no-rain            no rain streaks (`rain_density`; default on)");
    println!("  --cutaway [0|1|on|off]  enable cutaway occlusion (default off; bare flag = 1; roofs / occluders above selected entities)");
    println!("  --no-cutaway         same as `--cutaway 0`");
    println!("  --cutaway-entity <id[,id]>  targets: player, npc:<i>, agent:<i> (bare <i>: agent with --sim, else NPC); repeatable");
    println!("  --cutaway-mode dither|hide  cutout mode: dither = Bayer screen-door (default), hide = discard the roof");
    println!("  --cutaway-rays up|camera|both  rays from each target: up = roof above, camera = occluder towards the camera (default both)");
    println!("  --cutaway-alpha F    dither discard share inside a cut, 0..=1 (default 0.75)");
    println!("  --cutaway-radius M   cut sphere radius in meters, 0.05..=256 (default 1.5)");
    println!("  --cutaway-recast-ms N  recast interval in ms, 0..=10000 (default 50; 0 = every frame)");
    println!("  --cutaway-max-height M  upward ray length in meters, 0.1..=1000 (default 60)");
    println!("  --cutaway-max-targets N  max targets per recast, 0..=8 (default 8)");
    println!("  --cutaway-max-points N   max cut points per frame, 0..=32 (default 32)");
    println!("  --cutaway-all-npcs   also target all live NPCs / sim agents nearest to the camera");
    println!("  --rpreset <name>     X-Ray render preset gamedata/configs/rspec_<name>.ltx (+ shaders_new_<name>.ltx if present)");
    println!("                       names: minimum|low|default|high|extreme|gw_competitive");
    println!("  --rspec <file>       explicit render preset/spec file (rspec_*.ltx, shaders_new_*.ltx, shaders_vanilla.ltx)");
    println!("  --report-shaders     print the level blender-name inventory + GWE family coverage and exit (no GPU; no writes)");
    println!("  --shader-dir <dir>   extra WGSL shader directory (searched first; default <root>/gamedata/shaders/gwe/)");
    println!("  --shader-cache on|off  compilation cache in <root>/appdata/shaders_cache/gwe/ (default on); --shader-cache off also disables the PSO cache; --shader-cache-clear wipes it at start");
    println!("  --pipeline-cache on|off  disk Vulkan pipeline (PSO) cache pipeline_cache.bin (default: follows --shader-cache)");
    println!("  --sync-shaders / --no-sync-shaders / --sync-shaders-force  ignored for compatibility (game shaders are read-only)");
    println!("  --dump-bindings      print the input binding layout (controls.ltx format) and exit");
    println!("  P opens the in-game PDA map and quest journal");
    println!("  --bind A=B           bind action A to B, e.g. jump=KeyJ, menu.ui_accept=F, jump=none (repeatable, saves appdata/controls.ltx)");
    println!("  --reset-bindings     restore the default binding layout and save appdata/controls.ltx");
    println!("  --no-audio           disable sound (audio is on by default)");
    println!("  --items-selftest     scripted pickup + player_damaged event at startup (logs results)");
    println!("  --audio-volume F     master sound volume 0..=2 (default 1.0)");
    println!("  --cvar name=value    set any cvar (repeatable; CLI wins over the settings archive)");
    println!("  --console            open the in-game console at start (Backquote / F10 toggle it, Escape closes)");
    println!("  --exec <cmd; cmd>    run console commands at start (windowed and headless; a file path runs its lines)");
    println!("  --save <slot>        write a world save to appdata/saves/<slot>.gwesave on exit (windowed/headless); a cancelled start, an unestablished world (no presented frame) or a fatal error never writes a new snapshot (plan 90 L1)");
    println!("  --load <slot>        load appdata/saves/<slot>.gwesave at start-up (after world/player/Lua init, before the first frame)");
            println!("  --save-menu          open the save / load menu panel at start (windowed; slots, preview, Save/Load/Delete)");
            println!("  --autosave <secs|off>  periodic autosave to the `autosave` slot every <secs> simulation seconds (0/off = off, default; cvar save_autosave)");
    println!("  --showfps <mode>     statistics overlay: off|compact|detailed|full or 0..3 (alias of r_showfps; F3 cycles)");
    println!("  --log-level <level>  log filter: error|warn|info|debug|trace (env RUST_LOG overrides)");
    println!("  --help               show this help");
    println!("\n  run-outcome: one machine-readable line is printed and logged at the end of every run:");
    println!("    run-outcome: {{\"requested_level\":\"<name|null>\",\"actual_level\":\"<name|null>\",\"fallback_reason\":\"<text|null>\",\"player\":<bool>,\"sim\":<bool>,\"lua\":<bool>,\"frame_count\":<N>,\"outcome\":\"ok|fallback|cancelled|fatal\"}}");
    println!("  outcome: ok = requested world and mode ran; fallback = procedural diagnostic scene replaced a failed level load; cancelled = exit before the first presented frame; fatal = error");
}

/// Parses `--log-level` values.
fn parse_log_level(text: &str) -> Option<String> {
    let level = text.trim().to_ascii_lowercase();
    match level.as_str() {
        "error" | "warn" | "info" | "debug" | "trace" => Some(level),
        _ => None,
    }
}

mod visual_cadence;

#[derive(Clone, Copy, Debug)]
struct CameraSweep {
    first: u64,
    last: u64,
    end: [f32; 5],
}

impl CameraSweep {
    fn parse(value: &str) -> Result<Self, String> {
        let mut fields = value.splitn(3, ',');
        let mut frame = || {
            fields.next().and_then(|v| v.trim().parse::<u64>().ok())
                .ok_or("bad --camera-sweep frame")
        };
        let (first, last) = (frame()?, frame()?);
        if first == 0 || last <= first {
            return Err("--camera-sweep requires 1 <= FIRST < LAST".into());
        }
        let end = parse_camera(fields.next().ok_or("missing --camera-sweep pose")?)?;
        Ok(Self { first, last, end })
    }

    fn sample(self, start: [f32; 5], frame: u64) -> [f32; 5] {
        if frame <= self.first { return start; }
        if frame >= self.last { return self.end; }
        let k = (frame - self.first) as f32 / (self.last - self.first) as f32;
        std::array::from_fn(|i| start[i] * (1. - k) + self.end[i] * k)
    }
}

/// Parses `--camera x,y,z,yaw_deg,pitch_deg`: position in metres and the
/// view direction (yaw around +Y: `0` looks along `+Z`, positive yaw turns
/// towards `+X`; pitch `+` looks up, clamped to +-89 deg).
fn parse_camera(text: &str) -> Result<[f32; 5], String> {
    let parts: Vec<&str> = text.split(',').collect();
    if parts.len() != 5 {
        return Err(format!(
            "bad --camera: '{text}' (expected x,y,z,yaw_deg,pitch_deg)"
        ));
    }
    let mut out = [0.0f32; 5];
    for (i, p) in parts.iter().enumerate() {
        let v: f32 = p
            .trim()
            .parse()
            .map_err(|e| format!("bad --camera component {i}: {e}"))?;
        if !v.is_finite() {
            return Err(format!("bad --camera component {i}: not finite"));
        }
        out[i] = v;
    }
    if out[4].abs() > 89.0 {
        return Err(format!(
            "bad --camera pitch {} (expected -89..=89 degrees)",
            out[4]
        ));
    }
    Ok(out)
}

/// Places every view camera at the `--camera` override (if any): position +
/// yaw / pitch direction looking `10 m` ahead. Applied after the orbit /
/// player camera, before the culler reads the views, so `--play` / `--sim`
/// keep running and only the rendered camera changes.
fn apply_camera_override(views: &mut [gwe_render::RenderView], camera: Option<[f32; 5]>) {
    let Some([x, y, z, yaw_deg, pitch_deg]) = camera else {
        return;
    };
    let yaw = yaw_deg.to_radians();
    let pitch = pitch_deg.to_radians();
    let dir = glam::Vec3::new(
        yaw.sin() * pitch.cos(),
        pitch.sin(),
        yaw.cos() * pitch.cos(),
    );
    let pos = glam::Vec3::new(x, y, z);
    for v in views.iter_mut() {
        v.camera.position = pos;
        v.camera.target = pos + dir * 10.0;
        v.camera.up = glam::Vec3::Y;
    }
}

/// Parses one numeric cloud flag value (`--cloud-density 0.6`).
fn parse_cloud_number(flag: &str, text: &str) -> Result<f32, String> {
    text.trim()
        .parse::<f32>()
        .ok()
        .filter(|v| v.is_finite())
        .ok_or_else(|| format!("bad {flag}: {text} (expected a number)"))
}

/// Parses one finite float flag value and validates its inclusive range
/// (`--weather-fog-density 0.02`).
fn parse_flag_float(flag: &str, text: &str, lo: f32, hi: f32) -> Result<f32, String> {
    let v: f32 = text
        .trim()
        .parse()
        .map_err(|e| format!("bad {flag}: {e}"))?;
    if !(v.is_finite() && (lo..=hi).contains(&v)) {
        return Err(format!("bad {flag}: {text} (expected {lo}..={hi})"));
    }
    Ok(v)
}

/// Details tuning of the parsed CLI flags (`--detail-*`).
fn details_options(cfg: &Config) -> details::DetailsOptions {
    details::DetailsOptions {
        radius: cfg.detail_radius,
        density: cfg.detail_density,
        scale: cfg.detail_scale,
        height: cfg.detail_height,
        trample: cfg.detail_trample,
    }
}

/// Loads + uploads the detail objects of the loaded level (`level.details` +
/// `build_details.dds`) when `--details` is on; `None` keeps the scene
/// detail-free (`--details off`, `--test-scene`, no file).
fn attach_details(
    renderer: &mut Renderer,
    cfg: &Config,
    assets: Option<&level::LevelAssets>,
    cancel: &startup::Cancel,
) -> Option<details::DetailsSystem> {
    if !cfg.details {
        println!("details: disabled (--details off)");
        log::info!("details: disabled (--details off)");
        return None;
    }
    let Some(assets) = assets else {
        return None;
    };
    match details::DetailsSystem::load(
        &cfg.root,
        &assets.level_name,
        renderer,
        details_options(cfg),
        &assets.water,
        cancel,
    ) {
        Ok(sys) => sys,
        Err(e) => {
            log::warn!("details disabled: {e}");
            println!("details: disabled ({e})");
            None
        }
    }
}

fn parse_args() -> Result<Config, String> {
    parse_args_from(std::env::args().skip(1), std::env::var("GWE_PROFILE").ok())
}

/// Normalizes the raw argument list before parsing (and before the CLI → cvar
/// mapping `cvars_app::cli_cvars_from_args`):
///
/// * `--water <mode>` (when the next argument is a water mode) and
///   `--water-quality` → `--water-mode <mode>`: `--water` doubles as the bare
///   on/off toggle, so a bare `--water` (followed by another flag or nothing)
///   keeps working;
/// * `--clouds <mode>` (when the next argument is a cloud mode name) →
///   `--clouds-mode <mode>`: `--clouds` doubles as the bare toggle.
fn normalize_args(raw: Vec<String>) -> Vec<String> {
    let mut normalized: Vec<String> = Vec::with_capacity(raw.len());
    let mut k = 0;
    while k < raw.len() {
        // `--weather-dynamic [seed]`: bare flag = default seed 1, an explicit
        // numeric seed selects the deterministic schedule, `off` disables
        // (`--no-weather-dynamic`). Normalized to `--weather-dynamic <seed>`
        // so the parser and the cvar map consume the value uniformly.
        if raw[k] == "--weather-dynamic" {
            normalized.push("--weather-dynamic".to_string());
            if let Some(v) = raw.get(k + 1) {
                let lower = v.trim().to_ascii_lowercase();
                if lower == "off" || lower == "no" {
                    normalized.pop();
                    normalized.push("--no-weather-dynamic".to_string());
                    k += 2;
                    continue;
                }
                if v.trim().parse::<u32>().is_ok() {
                    normalized.push(v.clone());
                    k += 2;
                    continue;
                }
            }
            normalized.push("1".to_string());
            k += 1;
            continue;
        }
        if raw[k] == "--cutaway" {
            normalized.push("--cutaway".to_string());
            if let Some(v) = raw.get(k + 1) {
                if gwe_core::CVarKind::Bool.parse(v).is_some() {
                    normalized.push(v.clone());
                    k += 2;
                    continue;
                }
            }
            normalized.push("1".to_string());
            k += 1;
            continue;
        }
        if raw[k] == "--no-cutaway" {
            normalized.push("--cutaway".to_string());
            normalized.push("0".to_string());
            k += 1;
            continue;
        }
        if raw[k] == "--water" {
            if let Some(mode) = raw.get(k + 1).and_then(|v| WaterMode::parse(v)) {
                normalized.push("--water-mode".to_string());
                normalized.push(mode.as_str().to_string());
                k += 2;
                continue;
            }
        }
        if raw[k] == "--water-quality" {
            normalized.push("--water-mode".to_string());
            k += 1;
            continue;
        }
        if raw[k] == "--clouds" {
            if let Some(v) = raw.get(k + 1) {
                let mut probe = CloudOverrides::default();
                if probe.set_mode(v).is_ok() {
                    normalized.push("--clouds-mode".to_string());
                    k += 1;
                    continue;
                }
            }
        }
        // `--shader-dir=X`, `--shader-cache=on`, `--pipeline-cache=off`: split
        // once here so the parser and the cvar map see the same token stream.
        if let Some((name, value)) = raw[k].split_once('=') {
            if matches!(name, "--shader-dir" | "--shader-cache" | "--pipeline-cache") {
                normalized.push(name.to_string());
                normalized.push(value.to_string());
                k += 1;
                continue;
            }
        }
        normalized.push(raw[k].clone());
        k += 1;
    }
    normalized
}

/// Parses the command line arguments (without the program name). `gwe_profile`
/// is the `GWE_PROFILE` environment value (`--profile` wins over it).
fn parse_args_from<I: Iterator<Item = String>>(
    args: I,
    gwe_profile: Option<String>,
) -> Result<Config, String> {
    let mut cfg = Config::default();
    let mut profile_given = false;
    let mut camera_bob = None;
    let mut camera_roll = None;
    let mut camera_landing = None;
    let mut stress_cameras = None;
    let normalized = normalize_args(args.collect());
    let mut args = normalized.into_iter();
    while let Some(arg) = args.next() {
        let mut next = |name: &str| -> Result<String, String> {
            args.next().ok_or_else(|| format!("missing value for {name}"))
        };
        match arg.as_str() {
            "--root" => cfg.root = next("--root")?,
            "--level" => cfg.level = Some(next("--level")?),
            "--backend" => {
                cfg.backend = next("--backend")?
                    .parse()
                    .map_err(|e| format!("bad --backend: {e}"))?;
            }
            "--test-scene" => cfg.test_scene = true,
            "--allow-fallback" => cfg.allow_fallback = true,
            "--frames" => {
                cfg.frames = next("--frames")?
                    .parse()
                    .map_err(|e| format!("bad --frames: {e}"))?
            }
            "--width" => {
                cfg.width = next("--width")?
                    .parse()
                    .map_err(|e| format!("bad --width: {e}"))?;
                cfg.cli_width = true;
            }
            "--height" => {
                cfg.height = next("--height")?
                    .parse()
                    .map_err(|e| format!("bad --height: {e}"))?;
                cfg.cli_height = true;
            }
            "--resolution" => {
                let value = next("--resolution")?;
                let (w, h) = cvars_app::parse_resolution(&value).ok_or_else(|| {
                    format!("bad --resolution: {value} (expected WIDTHxHEIGHT, e.g. 1920x1080)")
                })?;
                // Alias of `r_resolution`: it fills only the axes the explicit
                // `--width` / `--height` flags did not set, in any flag order
                // (plan 87 R2: one priority per axis).
                if !cfg.cli_width {
                    cfg.width = w;
                }
                if !cfg.cli_height {
                    cfg.height = h;
                }
            }
            "--window-mode" => {
                let value = next("--window-mode")?;
                cfg.window_mode = gwe_platform::WindowMode::parse(&value).ok_or_else(|| {
                    format!("bad --window-mode: {value} (expected windowed|borderless|fullscreen)")
                })?;
            }
            "--fullscreen" => cfg.window_mode = gwe_platform::WindowMode::Fullscreen,
            "--borderless" => cfg.window_mode = gwe_platform::WindowMode::Borderless,
            "--windowed" => cfg.window_mode = gwe_platform::WindowMode::Windowed,
            "--screenshot" => cfg.screenshot = Some(next("--screenshot")?),
            "--headless" => cfg.headless = true,
            // External WGSL shaders and the compilation cache: the single CLI
            // parse fills `cfg.shader_files`; nothing rescans raw `argv` later.
            "--shader-dir" => {
                let value = next("--shader-dir")?;
                cfg.shader_files.dir = Some(std::path::PathBuf::from(value));
            }
            "--shader-cache" => {
                let value = next("--shader-cache")?;
                cfg.shader_files.cache =
                    gwe_render::shader_files::parse_on_off("--shader-cache", &value)?;
            }
            "--pipeline-cache" => {
                let value = next("--pipeline-cache")?;
                cfg.shader_files.pipeline_cache = Some(gwe_render::shader_files::parse_on_off(
                    "--pipeline-cache",
                    &value,
                )?);
            }
            "--shader-cache-clear" => cfg.shader_files.cache_clear = true,
            // Older launch scripts may request a sync. Game shaders are read-only.
            "--no-sync-shaders" => {}
            "--sync-shaders" | "--sync-shaders-force" | "--force-sync-shaders" => {
                eprintln!("shader sync disabled: edit gamedata/shaders/gwe directly");
            }
            "--no-vsync" => cfg.vsync = false,
            "--fps-cap" => {
                let value = next("--fps-cap")?;
                let cap: i32 = value
                    .parse()
                    .map_err(|e| format!("bad --fps-cap: {e}"))?;
                if !(0..=1000).contains(&cap) {
                    return Err(format!("bad --fps-cap: {value} (expected 0..1000)"));
                }
                cfg.cvars.push(format!("r_fps_cap={cap}"));
            }
            "--profile" => {
                let value = next("--profile")?;
                cfg.profile = ProfileMode::parse(&value).ok_or_else(|| {
                    format!("bad --profile: {value} (expected off|metrics|tracy|all)")
                })?;
                profile_given = true;
            }
            "--metrics-out" => cfg.metrics_out = Some(next("--metrics-out")?),
            "--no-npc-lod" => cfg.crowd.lod = false,
            "--no-npc-shadow-cull" => cfg.crowd.cull = false,
            "--npc-vertex-limit" => {
                cfg.crowd.vertex_limit = next("--npc-vertex-limit")?
                    .parse::<u32>()
                    .map_err(|e| format!("bad --npc-vertex-limit: {e}"))?;
            }
            "--npc-vram-mib" => {
                let mib = next("--npc-vram-mib")?
                    .parse::<u32>()
                    .map_err(|e| format!("bad --npc-vram-mib: {e}"))?;
                cfg.crowd.byte_limit = u64::from(mib) << 20;
            }
            "--npc-model" => cfg.npc_models.push(next("--npc-model")?.to_string()),
            "--npc-gear" => cfg.npc_gear.push(next("--npc-gear")?.to_string()),
            "--npcs" => {
                cfg.npcs = next("--npcs")?
                    .parse()
                    .map_err(|e| format!("bad --npcs: {e}"))?
            }
            "--combat" => cfg.sim_combat = true,
            "--play" => cfg.play = true,
            "--demo-views" => cfg.demo_views = true,
            "--3d-scopes" => cfg.optic_views = true,
            "--no-3d-scopes" => cfg.optic_views = false,
            "--stress-cameras" => {
                stress_cameras = Some(match next("--stress-cameras")?.as_str() {
                    "1" => false,
                    "3" => true,
                    _ => return Err("--stress-cameras expects 1 or 3 total views".into()),
                });
            }
            "--stress-platform" => cfg.stress_platform = true,
            "--stress-water" => cfg.stress_water = Some(stress_water::Route::parse(&next("--stress-water")?)?),
            "--stress-tape" => cfg.stress_tape = Some(next("--stress-tape")?),
            "--stress-trace" => cfg.stress_trace = Some(next("--stress-trace")?),
            "--viewmodel" => {
                let value = next("--viewmodel")?;
                cfg.viewmodel = Some(
                    viewmodel_app::validate_model_path(&value)
                        .map_err(|e| format!("bad --viewmodel: {e}"))?,
                );
            }
            "--viewmodel-aim" => cfg.viewmodel_aim = true,
            "--flashlight" => cfg.flashlight = true,
            "--moving-prop" => cfg.moving_prop = Some(next("--moving-prop")?),
            "--laser" => cfg.laser = true,
            "--laser-color" => {
                let value = next("--laser-color")?;
                cfg.laser_color = Some(
                    viewmodel_app::parse_color_hex(&value)
                        .map_err(|e| format!("bad --laser-color: {e}"))?,
                );
            }
            "--laser-range" => {
                let value = next("--laser-range")?;
                cfg.laser_range = Some(
                    viewmodel_app::parse_range(&value)
                        .map_err(|e| format!("bad --laser-range: {e}"))?,
                );
            }
            "--viewmodel-left" => {
                let value = next("--viewmodel-left")?;
                cfg.viewmodel_left = Some(
                    viewmodel_app::validate_model_path(&value)
                        .map_err(|e| format!("bad --viewmodel-left: {e}"))?,
                );
            }
            "--hud-suit" | "--hud-profile" => {
                let value = next("--hud-suit")?;
                cfg.hud_suit = Some(
                    viewmodel_app::validate_section_name(&value)
                        .map_err(|e| format!("bad --hud-suit: {e}"))?,
                );
            }
            "--hud-fov" => {
                let v = parse_flag_float("--hud-fov", &next("--hud-fov")?, 30.0, 110.0)?;
                cfg.cvars.push(format!("hud_fov={v}"));
            }
            "--hud-offset-z" => {
                let v = parse_flag_float("--hud-offset-z", &next("--hud-offset-z")?, -0.15, 0.30)?;
                cfg.cvars.push(format!("hud_offset_z={v}"));
            }
            "--hud-item" => {
                let value = next("--hud-item")?;
                cfg.hud_item = Some(
                    viewmodel_app::validate_section_name(&value)
                        .map_err(|e| format!("bad --hud-item: {e}"))?,
                );
            }
            "--hud-item-left" => {
                let value = next("--hud-item-left")?;
                cfg.hud_item_left = Some(
                    viewmodel_app::validate_section_name(&value)
                        .map_err(|e| format!("bad --hud-item-left: {e}"))?,
                );
            }
            "--body-rig" => cfg.body_rig = true,
            "--body-visual" => {
                let value = next("--body-visual")?;
                cfg.body_visual = Some(
                    body_app::validate_body_model_path(&value)
                        .map_err(|e| format!("bad --body-visual: {e}"))?,
                );
            }
            "--body-mask" => {
                let value = next("--body-mask")?;
                cfg.body_mask = body_app::MaskPreset::parse(&value)
                    .map_err(|e| format!("bad --body-mask: {e}"))?;
            }
            "--body-shadow" => cfg.body_shadow = true,
            "--free-cam" => cfg.free_cam = true,
            "--projectile-speed" => {
                cfg.projectile_speed = next("--projectile-speed")?.parse::<u32>().ok()
                    .filter(|n| (1..=5000).contains(n))
                    .ok_or("--projectile-speed expects 1..5000 m/s")?;
            }
            "--weapon" => {
                let value = next("--weapon")?;
                cfg.weapon = Some(
                    viewmodel_app::validate_section_name(&value)
                        .map_err(|e| format!("bad --weapon: {e}"))?,
                );
            }
            "--weapon-suppressor" => {
                let value = next("--weapon-suppressor")?;
                cfg.weapon_suppressor = Some(
                    viewmodel_app::validate_section_name(&value)
                        .map_err(|e| format!("bad --weapon-suppressor: {e}"))?,
                );
            }
            "--weapon-scope" => {
                let value = next("--weapon-scope")?;
                cfg.weapon_scope = Some(
                    viewmodel_app::validate_section_name(&value)
                        .map_err(|e| format!("bad --weapon-scope: {e}"))?,
                );
            }
            "--weapon-laser" => {
                let value = next("--weapon-laser")?;
                cfg.weapon_laser = Some(
                    viewmodel_app::validate_section_name(&value)
                        .map_err(|e| format!("bad --weapon-laser: {e}"))?,
                );
            }
            "--weapon-camera-ray" => cfg.weapon_camera_ray = true,
            "--weapon-auto" => {
                let value = next("--weapon-auto")?;
                cfg.weapon_auto = value
                    .parse()
                    .map_err(|e| format!("bad --weapon-auto: {e}"))?;
            }
            "--sim" => cfg.sim = true,
            "--dump-bindings" => cfg.dump_bindings = true,
            "--reset-bindings" => cfg.reset_bindings = true,
            "--no-audio" => cfg.no_audio = true,
            "--audio-volume" => {
                let value = next("--audio-volume")?;
                let volume: f32 = value
                    .parse()
                    .map_err(|e| format!("bad --audio-volume: {e}"))?;
                if !(volume.is_finite() && (0.0..=2.0).contains(&volume)) {
                    return Err(format!("bad --audio-volume: {value} (expected 0..=2)"));
                }
                cfg.audio_volume = volume;
            }
            "--bind" => cfg.binds.push(next("--bind")?),
            "--campaign-scale" => {
                cfg.campaign_scale = next("--campaign-scale")?.parse::<u32>().ok()
                    .filter(|s| (1..=60).contains(s)).ok_or("expected --campaign-scale 1..60")?;
            }
            "--campaign-epoch-ms" => {
                cfg.campaign_epoch_ms = next("--campaign-epoch-ms")?.parse()
                    .map_err(|_| "invalid --campaign-epoch-ms")?;
            }
            "--sim-agents" => {
                cfg.sim_agents = next("--sim-agents")?
                    .parse()
                    .map_err(|e| format!("bad --sim-agents: {e}"))?
            }
            "--npc-travel" => {
                let spec=next("--npc-travel")?;
                let (index,level)=spec.split_once(':').ok_or("expected --npc-travel index:level")?;
                let indices = index.split(',').map(|s| s.parse::<usize>().map_err(|_|"invalid NPC index")).collect::<Result<Vec<_>,_>>()?;
                if indices.is_empty() || indices.len()>16 { return Err("invalid travel party size".into()); }
                cfg.npc_travel = Some((indices,level.into()));
                cfg.level_transitions=true;
            }
            "--travel-wait-peers" => {
                cfg.travel_wait_peers=next("--travel-wait-peers")?.parse().map_err(|_|"invalid peer count")?;
            }
            "--travel-route" => {
                cfg.travel_route = next("--travel-route")?.split(',').map(str::to_owned).collect();
                cfg.level_transitions = true;
            }
            "--travel-alife" => {
                cfg.sim = true;
                cfg.travel_alife = true;
                cfg.level_transitions = true;
            }
            "--level-transitions" => cfg.level_transitions = true,
            "--probe-transitions" => cfg.transition_probe = true,
            "--sim-render" => {
                cfg.sim_render = next("--sim-render")?
                    .parse()
                    .map_err(|e| format!("bad --sim-render: {e}"))?
            }
            "--sim-distance" => {
                cfg.sim_distance = next("--sim-distance")?
                    .parse()
                    .map_err(|e| format!("bad --sim-distance: {e}"))?;
                if !(cfg.sim_distance.is_finite() && cfg.sim_distance >= 0.0) {
                    return Err(format!("bad --sim-distance: {}", cfg.sim_distance));
                }
            }
            "--ui" => cfg.ui = Some(next("--ui")?),
            "--ui-lang" => {
                let value = next("--ui-lang")?;
                let lang = value.trim().to_ascii_lowercase();
                if lang != "rus" && lang != "eng" {
                    return Err(format!("bad --ui-lang: {value} (expected rus|eng)"));
                }
                cfg.ui_lang = lang;
            }
            "--ui-lua" => cfg.ui_lua = Some(next("--ui-lua")?),
            "--lua-campaign" => { cfg.sim = true; cfg.lua_campaign = true; }
            "--qa-x8-pickup" => cfg.qa_x8_pickup = true,
            "--lua-ui-dpi" => cfg.lua_ui_dpi = true,
            "--lua-ui-scale" => cfg.lua_ui_scale = ui_lua_app::parse_scale(&next("--lua-ui-scale")?)?,
            "--ui-screen" => cfg.ui_screen = Some(next("--ui-screen")?),
            "--ui-hud" => cfg.ui_hud = true,
            "--hud-inventory" => cfg.hud_inventory = true,
            "--dialog" => cfg.dialog = Some(next("--dialog")?),
            "--dialog-profile" => cfg.dialog_profile = Some(next("--dialog-profile")?),
            "--no-cull" => cfg.no_cull = true,
            "--cull-stats" => cfg.cull_stats = true,
            "--view-far" => {
                let value = next("--view-far")?;
                let far: f32 = value
                    .parse()
                    .map_err(|e| format!("bad --view-far: {e}"))?;
                if !far.is_finite() || far <= 0.0 {
                    return Err(format!("bad --view-far: {value} (expected positive meters)"));
                }
                cfg.view_far = Some(far);
            }
            "--cull-budget" => {
                let value = next("--cull-budget")?;
                cfg.cull_budget = value
                    .parse()
                    .map_err(|e| format!("bad --cull-budget: {e}"))?;
            }
            "--no-portal-cull" => {} // Compatibility notice via the CVar mapping.
            "--no-statics" => cfg.no_statics = true,
            "--items-selftest" => cfg.items_selftest = true,
            "--report-shaders" => cfg.report_shaders = true,
            "--rpreset" => {
                let value = next("--rpreset")?;
                let name = value.trim().to_ascii_lowercase();
                if !gwe_render::RPRESET_NAMES.contains(&name.as_str()) {
                    return Err(format!(
                        "bad --rpreset: {value} (expected {})",
                        gwe_render::RPRESET_NAMES.join("|")
                    ));
                }
                cfg.rpreset = Some(name);
            }
            "--rspec" => {
                let value = next("--rspec")?;
                if value.trim().is_empty() {
                    return Err("bad --rspec: empty path".to_string());
                }
                cfg.rspec = Some(value);
            }
            "--draw-colliders" => cfg.draw_colliders = true,
            "--no-pbr" => cfg.pbr = false,
            "--strict-geom" => cfg.strict_geom = true,
            "--shadows" => {
                cfg.shadows = true;
                cfg.cli_shadows = true;
            }
            "--shadow-res" => {
                let value = next("--shadow-res")?;
                let res: u32 = value
                    .parse()
                    .map_err(|e| format!("bad --shadow-res: {e}"))?;
                if !(ShadowSettings::MIN_RESOLUTION..=ShadowSettings::MAX_RESOLUTION)
                    .contains(&res)
                {
                    return Err(format!(
                        "bad --shadow-res: {value} (expected {}..={})",
                        ShadowSettings::MIN_RESOLUTION,
                        ShadowSettings::MAX_RESOLUTION
                    ));
                }
                cfg.shadow_res = res;
            }
            "--shadow-cascades" => {
                let value = next("--shadow-cascades")?;
                let n: u32 = value
                    .parse()
                    .map_err(|e| format!("bad --shadow-cascades: {e}"))?;
                if !(1..=gwe_render::MAX_SHADOW_CASCADES).contains(&n) {
                    return Err(format!(
                        "bad --shadow-cascades: {value} (expected 1..={})",
                        gwe_render::MAX_SHADOW_CASCADES
                    ));
                }
                cfg.shadow_cascades = n;
            }
            "--shadow-distance" => {
                let value = next("--shadow-distance")?;
                let d: f32 = value
                    .parse()
                    .map_err(|e| format!("bad --shadow-distance: {e}"))?;
                if !(d.is_finite() && (1.0..=5000.0).contains(&d)) {
                    return Err(format!(
                        "bad --shadow-distance: {value} (expected 1..=5000 meters)"
                    ));
                }
                cfg.shadow_distance = d;
                cfg.cli_shadow_distance = true;
            }
            "--shadow-pcf" => {
                let value = next("--shadow-pcf")?;
                let n: u32 = value
                    .parse()
                    .map_err(|e| format!("bad --shadow-pcf: {e}"))?;
                if n > 2 {
                    return Err(format!("bad --shadow-pcf: {value} (expected 0|1|2)"));
                }
                cfg.shadow_pcf = n;
                cfg.cli_shadow_pcf = true;
            }
            "--tonemap" => {
                let value = next("--tonemap")?;
                cfg.tonemap = match value.trim().to_ascii_lowercase().as_str() {
                    "none" => TonemapMode::None,
                    "reinhard" => TonemapMode::Reinhard,
                    "aces" => TonemapMode::Aces,
                    "xray" => TonemapMode::Xray,
                    _ => {
                        return Err(format!(
                            "bad --tonemap: {value} (expected none|reinhard|aces|xray)"
                        ))
                    }
                };
                cfg.cli_tonemap = true;
            }
            "--exposure" => {
                let value = next("--exposure")?;
                let e: f32 = value
                    .parse()
                    .map_err(|e| format!("bad --exposure: {e}"))?;
                if !(e.is_finite() && (0.0..=100.0).contains(&e)) {
                    return Err(format!("bad --exposure: {value} (expected 0..=100)"));
                }
                cfg.exposure = e;
            }
            "--hdr" => cfg.hdr = true,
            "--no-hdr" => cfg.hdr = false,
            "--local-bounce" => cfg.local_bounce = true,
            "--no-local-bounce" => cfg.local_bounce = false,
            "--floor-probes" => cfg.floor_probes = true,
            "--no-floor-probes" => cfg.floor_probes = false,
            "--contact-ao" => cfg.contact_ao = true,
            "--no-contact-ao" => cfg.contact_ao = false,
            "--gtao" => cfg.gtao = true,
            "--no-gtao" => cfg.gtao = false,
            "--contact-shadows" => cfg.contact_shadows = true,
            "--no-contact-shadows" => cfg.contact_shadows = false,
            "--deferred" => cfg.deferred = true,
            "--no-deferred" => cfg.deferred = false,
            "--details" => {
                let value = next("--details")?;
                cfg.details = match value.trim().to_ascii_lowercase().as_str() {
                    "on" | "true" | "1" | "yes" => true,
                    "off" | "false" | "0" | "no" => false,
                    other => {
                        return Err(format!("bad --details: {other} (expected on|off)"));
                    }
                };
            }
            "--no-details" => cfg.details = false,
            "--detail-radius" => {
                let value = next("--detail-radius")?;
                let v: f32 = value
                    .parse()
                    .map_err(|e| format!("bad --detail-radius: {e}"))?;
                if !v.is_finite() {
                    return Err(format!("bad --detail-radius: {value} (expected meters)"));
                }
                cfg.detail_radius = v.clamp(details::MIN_RADIUS, details::MAX_RADIUS);
            }
            "--detail-density" => {
                let value = next("--detail-density")?;
                let v: f32 = value
                    .parse()
                    .map_err(|e| format!("bad --detail-density: {e}"))?;
                if !v.is_finite() {
                    return Err(format!("bad --detail-density: {value} (expected 0.1..0.99)"));
                }
                cfg.detail_density = v.clamp(
                    gwe_assets_xray::details::MIN_DETAIL_DENSITY,
                    gwe_assets_xray::details::MAX_DETAIL_DENSITY,
                );
            }
            "--detail-scale" => {
                let value = next("--detail-scale")?;
                let v: f32 = value
                    .parse()
                    .map_err(|e| format!("bad --detail-scale: {e}"))?;
                if !v.is_finite() {
                    return Err(format!("bad --detail-scale: {value} (expected 0.2..4)"));
                }
                cfg.detail_scale = v.clamp(details::MIN_SCALE, details::MAX_SCALE);
            }
            "--detail-height" => {
                let value = next("--detail-height")?;
                let v: f32 = value
                    .parse()
                    .map_err(|e| format!("bad --detail-height: {e}"))?;
                if !v.is_finite() {
                    return Err(format!("bad --detail-height: {value} (expected 0.01..16)"));
                }
                cfg.detail_height = v.clamp(details::MIN_HEIGHT, details::MAX_HEIGHT);
            }
            "--sky" => cfg.sky = true,
            "--no-sky" => cfg.sky = false,
            "--weather-hour" => {
                let value = next("--weather-hour")?;
                let h: u32 = value
                    .trim()
                    .parse()
                    .map_err(|e| format!("bad --weather-hour: {e}"))?;
                if h > 23 {
                    return Err(format!("bad --weather-hour: {value} (expected 0..=23)"));
                }
                cfg.weather_hour = h as u8;
            }
            "--weather-fx" => {
                let value = next("--weather-fx")?;
                cfg.weather_fx = WeatherFxMode::parse(&value)
                    .ok_or_else(|| format!("bad --weather-fx: {value} (expected low|high)"))?;
            }
            "--lightning" => cfg.lightning = true,
            "--no-lightning" => cfg.lightning = false,
            "--flares" => cfg.flares = true,
            "--no-flares" => cfg.flares = false,
            "--weather-cycle" => {
                let value = next("--weather-cycle")?;
                let s: f32 = value
                    .parse()
                    .map_err(|e| format!("bad --weather-cycle: {e}"))?;
                if !s.is_finite() || s < 0.0 {
                    return Err(format!(
                        "bad --weather-cycle: {value} (expected seconds per game day >= 0)"
                    ));
                }
                cfg.weather_cycle = s;
            }
            // ---- weather integration (plan 38 §2 remaining phase) ---------
            // Visual v2 and dynamic weather flags map to the weather cvars
            // (`r_weather_visual*`, `r_weather_dynamic*`); values are
            // validated here and applied with CLI priority via `cfg.cvars`.
            "--weather-visual" => cfg.cvars.push("r_weather_visual=1".to_string()),
            "--no-weather-visual" => cfg.cvars.push("r_weather_visual=0".to_string()),
            "--weather-fog" => cfg.cvars.push("r_weather_fog=1".to_string()),
            "--no-weather-fog" => cfg.cvars.push("r_weather_fog=0".to_string()),
            "--weather-fog-density" => {
                let value = next("--weather-fog-density")?;
                let v = parse_flag_float("--weather-fog-density", &value, 0.0, 1.0)?;
                cfg.cvars.push(format!("r_weather_fog_density={v}"));
            }
            "--weather-fog-falloff" => {
                let value = next("--weather-fog-falloff")?;
                let v = parse_flag_float("--weather-fog-falloff", &value, 0.0, 10.0)?;
                cfg.cvars.push(format!("r_weather_fog_falloff={v}"));
            }
            "--weather-fog-base" => {
                let value = next("--weather-fog-base")?;
                let v = parse_flag_float("--weather-fog-base", &value, -1000.0, 5000.0)?;
                cfg.cvars.push(format!("r_weather_fog_base={v}"));
            }
            "--weather-fog-top" => {
                let value = next("--weather-fog-top")?;
                let v = parse_flag_float("--weather-fog-top", &value, -1000.0, 10000.0)?;
                cfg.cvars.push(format!("r_weather_fog_top={v}"));
            }
            "--weather-wet" => {
                let value = next("--weather-wet")?;
                let v = parse_flag_float("--weather-wet", &value, -1.0, 1.0)?;
                cfg.cvars.push(format!("r_weather_wet={v}"));
            }
            "--weather-rain-layers" => {
                let value = next("--weather-rain-layers")?;
                let n: u32 = value
                    .trim()
                    .parse()
                    .map_err(|e| format!("bad --weather-rain-layers: {e}"))?;
                if !(1..=2).contains(&n) {
                    return Err(format!(
                        "bad --weather-rain-layers: {value} (expected 1|2)"
                    ));
                }
                cfg.cvars.push(format!("r_weather_rain_layers={n}"));
            }
            "--weather-gust" => {
                let value = next("--weather-gust")?;
                let v = parse_flag_float("--weather-gust", &value, 0.0, 1.0)?;
                cfg.cvars.push(format!("r_weather_gust={v}"));
            }
            "--weather-gust-period" => {
                let value = next("--weather-gust-period")?;
                let v = parse_flag_float("--weather-gust-period", &value, 0.5, 60.0)?;
                cfg.cvars.push(format!("r_weather_gust_period={v}"));
            }
            "--weather-dynamic" => {
                let value = next("--weather-dynamic")?;
                let lower = value.trim().to_ascii_lowercase();
                if lower == "off" || lower == "no" {
                    cfg.cvars.push("r_weather_dynamic=0".to_string());
                } else {
                    let seed: i64 = value
                        .trim()
                        .parse()
                        .map_err(|e| format!("bad --weather-dynamic: {e}"))?;
                    if !(0..=i64::from(i32::MAX)).contains(&seed) {
                        return Err(format!(
                            "bad --weather-dynamic: {value} (expected seed 0..={}, or off)",
                            i32::MAX
                        ));
                    }
                    cfg.cvars.push("r_weather_dynamic=1".to_string());
                    cfg.cvars.push(format!("r_weather_dynamic_seed={seed}"));
                }
            }
            "--no-weather-dynamic" => cfg.cvars.push("r_weather_dynamic=0".to_string()),
            "--weather-dynamic-seed" => {
                let value = next("--weather-dynamic-seed")?;
                let seed: i64 = value
                    .trim()
                    .parse()
                    .map_err(|e| format!("bad --weather-dynamic-seed: {e}"))?;
                if !(0..=i64::from(i32::MAX)).contains(&seed) {
                    return Err(format!(
                        "bad --weather-dynamic-seed: {value} (expected 0..={})",
                        i32::MAX
                    ));
                }
                cfg.cvars.push(format!("r_weather_dynamic_seed={seed}"));
            }
            "--weather-dynamic-hold" => {
                let value = next("--weather-dynamic-hold")?;
                let v = parse_flag_float("--weather-dynamic-hold", &value, 1.0, 3600.0)?;
                cfg.cvars.push(format!("r_weather_dynamic_hold={v}"));
            }
            "--weather-dynamic-blend" => {
                let value = next("--weather-dynamic-blend")?;
                let v = parse_flag_float("--weather-dynamic-blend", &value, 0.5, 120.0)?;
                cfg.cvars.push(format!("r_weather_dynamic_blend={v}"));
            }
            "--clouds" => cfg.clouds = true,
            "--no-clouds" => cfg.clouds = false,
            "--clouds-mode" => {
                let value = next("--clouds")?;
                cfg.cloud_overrides
                    .set_mode(&value)
                    .map_err(|e| format!("bad --clouds: {e}"))?;
                if !matches!(cfg.cloud_overrides.mode, Some(CloudMode::Off)) {
                    cfg.clouds = true;
                }
            }
            "--cloud-density" => {
                let value = next("--cloud-density")?;
                cfg.cloud_overrides.density_scale = Some(parse_cloud_number("--cloud-density", &value)?);
            }
            "--cloud-opacity" => {
                let value = next("--cloud-opacity")?;
                cfg.cloud_overrides.opacity_scale = Some(parse_cloud_number("--cloud-opacity", &value)?);
            }
            "--cloud-shadow" => {
                let value = next("--cloud-shadow")?;
                cfg.cloud_overrides.shadow_strength_scale =
                    Some(parse_cloud_number("--cloud-shadow", &value)?.clamp(0.0, 1.0));
            }
            "--cloud-speed" => {
                let value = next("--cloud-speed")?;
                cfg.cloud_overrides.speed_scale =
                    Some(parse_cloud_number("--cloud-speed", &value)?.max(0.0));
            }
            "--cloud-scale" => {
                let value = next("--cloud-scale")?;
                cfg.cloud_overrides.scale =
                    Some(parse_cloud_number("--cloud-scale", &value)?.clamp(0.05, 20.0));
            }
            "--clouds-quality" => {
                let value = next("--clouds-quality")?;
                cfg.cloud_overrides.quality = Some(CloudQuality::parse(&value).ok_or_else(|| {
                    format!("bad --clouds-quality: {value} (expected low|high)")
                })?);
            }
            "--water" => cfg.water = true,
            "--no-water" => cfg.water = false,
            "--water-ssr" => cfg.water_ssr = true,
            "--no-water-ssr" => cfg.water_ssr = false,
            "--water-mode" => {
                let value = next("--water")?;
                let mode = WaterMode::parse(&value)
                    .ok_or_else(|| format!("bad --water: {value} (expected xray|high)"))?;
                cfg.water_mode = mode;
                // `--water <mode>` also enables the water branch (`--no-water`
                // given later still wins).
                cfg.water = true;
            }
            // ---- cutaway occlusion (plan 39) ---------------------------------
            "--cutaway" => {
                let value = next("--cutaway")?;
                if gwe_core::CVarKind::Bool.parse(&value).is_none() {
                    return Err(format!("bad --cutaway: {value} (expected 0|1|on|off)"));
                }
            }
            "--cutaway-mode" => {
                let value = next("--cutaway-mode")?;
                gwe_render::CutawayMode::parse(&value)
                    .ok_or_else(|| format!("bad --cutaway-mode: {value} (expected dither|hide)"))?;
            }
            "--cutaway-alpha" => {
                let value = next("--cutaway-alpha")?;
                let v: f32 = value
                    .parse()
                    .map_err(|e| format!("bad --cutaway-alpha: {e}"))?;
                if !(v.is_finite() && (0.0..=1.0).contains(&v)) {
                    return Err(format!("bad --cutaway-alpha: {value} (expected 0..=1)"));
                }
            }
            "--cutaway-radius" => {
                let value = next("--cutaway-radius")?;
                let v: f32 = value
                    .parse()
                    .map_err(|e| format!("bad --cutaway-radius: {e}"))?;
                if !(v.is_finite() && (0.05..=256.0).contains(&v)) {
                    return Err(format!("bad --cutaway-radius: {value} (expected 0.05..=256)"));
                }
            }
            "--cutaway-rays" => {
                let value = next("--cutaway-rays")?;
                gwe_render::CutawayCasts::parse(&value)
                    .ok_or_else(|| format!("bad --cutaway-rays: {value} (expected up|camera|both)"))?;
            }
            "--cutaway-recast-ms" => {
                let value = next("--cutaway-recast-ms")?;
                let v: u32 = value
                    .parse()
                    .map_err(|e| format!("bad --cutaway-recast-ms: {e}"))?;
                if v > 10_000 {
                    return Err(format!("bad --cutaway-recast-ms: {value} (expected 0..=10000)"));
                }
            }
            "--cutaway-max-height" => {
                let value = next("--cutaway-max-height")?;
                let v: f32 = value
                    .parse()
                    .map_err(|e| format!("bad --cutaway-max-height: {e}"))?;
                if !(v.is_finite() && (0.1..=1000.0).contains(&v)) {
                    return Err(format!("bad --cutaway-max-height: {value} (expected 0.1..=1000)"));
                }
            }
            "--cutaway-max-targets" => {
                let value = next("--cutaway-max-targets")?;
                let v: u32 = value
                    .parse()
                    .map_err(|e| format!("bad --cutaway-max-targets: {e}"))?;
                if v > 8 {
                    return Err(format!("bad --cutaway-max-targets: {value} (expected 0..=8)"));
                }
            }
            "--cutaway-max-points" => {
                let value = next("--cutaway-max-points")?;
                let v: u32 = value
                    .parse()
                    .map_err(|e| format!("bad --cutaway-max-points: {e}"))?;
                if v > 32 {
                    return Err(format!("bad --cutaway-max-points: {value} (expected 0..=32)"));
                }
            }
            "--cutaway-all-npcs" | "--no-cutaway-all-npcs" => {}
            "--cutaway-entity" => {
                let value = next("--cutaway-entity")?;
                for id in cutaway_app::parse_entity_ids(&value)? {
                    if !cfg.cutaway_entities.contains(&id) {
                        cfg.cutaway_entities.push(id);
                    }
                }
            }
            "--visual-fps" => {
                cfg.visual_cadence = Some(visual_cadence::Cadence::parse(&next("--visual-fps")?)?);
            }
            "--wind-sweep" => {
                cfg.wind_sweep = Some(visual_cadence::WindSweep::parse(&next("--wind-sweep")?)?);
            }
            "--camera-sweep" => {
                cfg.camera_sweep = Some(CameraSweep::parse(&next("--camera-sweep")?)?);
            }
            "--camera" => {
                let value = next("--camera")?;
                cfg.camera = Some(parse_camera(&value)?);
            }
            "--rain" => cfg.rain = true,
            "--no-rain" => cfg.rain = false,
            "--weather" => {
                let value = next("--weather")?;
                let name = value.trim();
                if name.is_empty()
                    || name.contains('/')
                    || name.contains('\\')
                    || name.chars().any(|c| c.is_whitespace())
                {
                    return Err(format!(
                        "bad --weather: {value} (expected a weather file name, e.g. weather_default_clear)"
                    ));
                }
                cfg.weather = Some(name.to_string());
            }
            "--fixed-time" => {
                let value = next("--fixed-time")?;
                let t: f32 = value
                    .parse()
                    .map_err(|e| format!("bad --fixed-time: {e}"))?;
                if !t.is_finite() || t < 0.0 {
                    return Err(format!("bad --fixed-time: {value} (expected seconds >= 0)"));
                }
                cfg.fixed_time = Some(t);
            }
            // ---- CVars / console (plan 40) ---------------------------------
            // `--cvar name=value` (repeatable): generic cvar set with CLI
            // priority (validated when applied to the registry in `main`).
            "--cvar" => {
                let value = next("--cvar")?;
                if !value.contains('=') {
                    return Err(format!("bad --cvar: {value} (expected name=value)"));
                }
                cfg.cvars.push(value);
            }
            // `--console`: open the in-game console at start (`con_open`).
            "--console" => {
                cfg.cvars.push("con_open=1".to_string());
            }
            // `--exec "<cmd; cmd>"` / `--exec <file>`: console lines run after
            // init (windowed and headless); repeatable, in order.
            "--exec" => {
                let value = next("--exec")?;
                if value.trim().is_empty() {
                    return Err("bad --exec: empty command line".to_string());
                }
                cfg.exec.push(value);
            }
            // `--showfps <0|1|2|3|off|compact|detailed|full>`: alias of
            // `r_showfps` (statistics overlay mode).
            "--showfps" => {
                let value = next("--showfps")?;
                let mode = cvars_app::showfps_value(&value)?;
                cfg.cvars.push(format!("r_showfps={mode}"));
            }
            "--log-level" => {
                let value = next("--log-level")?;
                cfg.log_level = Some(
                    parse_log_level(&value)
                        .ok_or_else(|| format!("bad --log-level: {value}"))?,
                );
            }
            // ---- network session (wave 21C): `--host` / `--connect` -----------
            // The UDP port/slots map to the archived `net_port` / `net_max_clients`
            // cvars (`cvars_app::cli_cvars_from_args`); `--name` is CLI-only.
            "--host" => cfg.net_host = true,
            "--charged-jump" => cfg.charged_jump = true,
            "--camera-motion" => {
                cfg.camera_motion.get_or_insert(camera_motion::Strength::FULL);
            }
            "--camera-minimal" => cfg.camera_motion = Some(camera_motion::Strength::MINIMAL),
            "--camera-bob" | "--camera-roll" | "--camera-landing" => {
                let value = Some(parse_flag_float(&arg, &next(&arg)?, 0.0, 1.0)?);
                match arg.as_str() {
                    "--camera-bob" => camera_bob = value,
                    "--camera-roll" => camera_roll = value,
                    _ => camera_landing = value,
                }
            }
            "--net-auto-move" => cfg.net_auto_move = true,
            "--net-script" => {
                let value = next("--net-script")?;
                net_app::intents::parse_script(&value)
                    .map_err(|e| format!("bad --net-script: {e}"))?;
                cfg.net_script = Some(value);
            }
            "--net-demo-item" => cfg.net_demo_item = true,
            "--save-menu" => cfg.save_menu = true,
            "--autosave" => {
                let value = next("--autosave")?;
                let lower = value.trim().to_ascii_lowercase();
                let secs = if lower == "off" {
                    0.0f32
                } else {
                    let secs: f32 = value
                        .parse()
                        .map_err(|e| format!("bad --autosave: {e}"))?;
                    if !(secs.is_finite() && (0.0..=save_app::MAX_AUTOSAVE_SECS).contains(&secs)) {
                        return Err(format!(
                            "bad --autosave: {value} (expected seconds 0..={} or off)",
                            save_app::MAX_AUTOSAVE_SECS
                        ));
                    }
                    secs
                };
                cfg.cvars.push(format!("save_autosave={secs}"));
            }
            "--save" => {
                let value = next("--save")?;
                gwe_save::validate_slot_name(&value)
                    .map_err(|e| format!("bad --save slot '{value}': {e}"))?;
                cfg.save = Some(value);
            }
            "--load" => {
                let value = next("--load")?;
                gwe_save::validate_slot_name(&value)
                    .map_err(|e| format!("bad --load slot '{value}': {e}"))?;
                cfg.load = Some(value);
            }
            "--connect" => {
                let value = next("--connect")?;
                let trimmed = value.trim();
                let valid = !trimmed.is_empty()
                    && !trimmed.chars().any(|c| c.is_whitespace())
                    && trimmed
                        .rsplit_once(':')
                        .and_then(|(_, port)| port.parse::<u16>().ok())
                        .map_or(false, |port| port > 0);
                if !valid {
                    return Err(format!(
                        "bad --connect: {value} (expected <ip:port>, e.g. 127.0.0.1:27015)"
                    ));
                }
                cfg.net_connect = Some(trimmed.to_string());
            }
            "--port" => {
                let value = next("--port")?;
                let port: u16 = value.parse().map_err(|e| format!("bad --port: {e}"))?;
                if port == 0 {
                    return Err(format!("bad --port: {value} (expected 1..65535)"));
                }
                cfg.net_port = port;
            }
            "--max-clients" => {
                let value = next("--max-clients")?;
                let slots: usize = value
                    .parse()
                    .map_err(|e| format!("bad --max-clients: {e}"))?;
                if !(1..=net_app::MAX_CLIENTS_LIMIT).contains(&slots) {
                    return Err(format!(
                        "bad --max-clients: {value} (expected 1..={})",
                        net_app::MAX_CLIENTS_LIMIT
                    ));
                }
                cfg.net_max_clients = slots;
            }
            "--name" => {
                let value = next("--name")?;
                cfg.net_name = net_app::validate_name(&value)
                    .map_err(|e| format!("bad --name '{value}': {e}"))?;
            }
            "--help" | "-h" => {
                print_help();
                std::process::exit(0);
            }
            other => return Err(format!("unknown argument: {other}")),
        }
    }
    // Explicit amplitudes always override the profile, even if they came first.
    if let Some(strength) = &mut cfg.camera_motion {
        strength.bob = camera_bob.unwrap_or(strength.bob);
        strength.roll = camera_roll.unwrap_or(strength.roll);
        strength.landing = camera_landing.unwrap_or(strength.landing);
        if *strength == camera_motion::Strength::default() {
            cfg.camera_motion = None;
        }
    } else if camera_bob.is_some() || camera_roll.is_some() || camera_landing.is_some() {
        return Err("camera amplitudes require --camera-motion or --camera-minimal".into());
    }
    // `GWE_PROFILE` is the default source of the mode; `--profile` wins.
    if !profile_given {
        if let Some(value) = gwe_profile {
            match ProfileMode::parse(&value) {
                Some(mode) => cfg.profile = mode,
                None => {
                    return Err(format!(
                        "bad GWE_PROFILE: {value} (expected off|metrics|tracy|all)"
                    ))
                }
            }
        }
    }
    // Plan 94 D2: one final resolution check of the effective CLI values
    // before anything (world, window, GPU) is created.
    resolution_app::validate_final_resolution("cli", cfg.width, cfg.height, cfg.test_scene)?;
    if cfg.ui_lua.is_some() && cfg.ui.is_some() {
        return Err("--ui (legacy XML screen) and --ui-lua cannot be combined".to_string());
    }
    if cfg.ui_screen.is_some() && cfg.ui_lua.is_none() {
        return Err("--ui-screen requires --ui-lua".to_string());
    }
    if cfg.qa_x8_pickup && (!cfg.play || !cfg.lua_campaign || cfg.headless || cfg.net_host
        || cfg.net_connect.is_some() || cfg.load.is_some() || cfg.level.as_deref() != Some("labx8"))
    {
        return Err("--qa-x8-pickup requires a fresh offline window with --play --lua-campaign --level labx8".into());
    }
    if cfg.ui_hud && cfg.ui_lua.is_none() && !(cfg.lua_campaign && cfg.play && !cfg.headless) {
        return Err("--ui-hud requires --ui-lua".to_string());
    }
    if cfg.hud_inventory && !cfg.ui_hud {
        return Err("--hud-inventory requires --ui-hud".to_string());
    }
    // The right model may come from `--viewmodel`, the HUD profile of
    // `--hud-item` or the `--weapon` item visual; the offhand model is
    // `--viewmodel-left` / `--hud-item-left`.
    if cfg.viewmodel_aim
        && cfg.viewmodel.is_none()
        && cfg.hud_item.is_none()
        && cfg.weapon.is_none()
    {
        return Err("--viewmodel-aim requires --viewmodel".to_string());
    }
    if cfg.visual_cadence.is_some() && (!cfg.headless || cfg.fixed_time.is_none()) {
        return Err("--visual-fps requires --headless and --fixed-time".into());
    }
    if cfg.wind_sweep.is_some() && cfg.visual_cadence.is_none() {
        return Err("--wind-sweep requires --visual-fps".into());
    }
    if cfg.camera_sweep.is_some() && (!cfg.headless || cfg.camera.is_none()) {
        return Err("--camera-sweep requires --headless and --camera".into());
    }
    if cfg.laser && cfg.viewmodel.is_none() && cfg.hud_item.is_none() && cfg.weapon.is_none() {
        return Err("--laser requires --viewmodel".to_string());
    }
    if cfg.weapon_suppressor.is_some() && cfg.weapon.is_none() {
        return Err("--weapon-suppressor requires --weapon".into());
    }
    if cfg.weapon_scope.is_some() || cfg.weapon_laser.is_some() {
        if cfg.weapon.is_none() || !cfg.play || cfg.demo_views {
            return Err("--weapon-scope or --weapon-laser requires --play --weapon without --demo-views".into());
        }
        if let (Some(item), Some(weapon)) = (&cfg.hud_item, &cfg.weapon) {
            if !item.eq_ignore_ascii_case(weapon) {
                return Err("--weapon-scope or --weapon-laser requires matching --hud-item and --weapon".into());
            }
        }
    }
    if cfg.weapon_camera_ray
        && (!cfg.headless || !cfg.play || cfg.camera.is_none() || cfg.weapon_auto == 0 || cfg.demo_views)
    {
        return Err("--weapon-camera-ray requires --headless --play --camera --weapon-auto without --demo-views".into());
    }
    if cfg.projectile_speed > 0 && cfg.weapon.is_none() {
        return Err("--projectile-speed requires --weapon".into());
    }
    if cfg.weapon_auto > 0 && cfg.weapon.is_none() {
        return Err("--weapon-auto requires --weapon".to_string());
    }
    if cfg.laser_color.is_some() && !cfg.laser {
        return Err("--laser-color requires --laser".to_string());
    }
    if cfg.laser_range.is_some() && !cfg.laser {
        return Err("--laser-range requires --laser".to_string());
    }
    if cfg.hud_suit.is_some()
        && cfg.viewmodel.is_none()
        && cfg.viewmodel_left.is_none()
        && cfg.hud_item.is_none()
        && cfg.hud_item_left.is_none()
        && cfg.weapon.is_none()
    {
        return Err(
            "--hud-suit requires --weapon, --viewmodel, --viewmodel-left, --hud-item or --hud-item-left"
                .to_string(),
        );
    }
    if cfg.body_visual.is_some() && !cfg.body_rig {
        return Err("--body-visual requires --body-rig".to_string());
    }
    if cfg.body_shadow && !cfg.body_rig {
        return Err("--body-shadow requires --body-rig".to_string());
    }
    if cfg.body_mask != body_app::MaskPreset::Lower && !cfg.body_rig {
        return Err("--body-mask requires --body-rig".to_string());
    }
    if cfg.dialog_profile.is_some() && cfg.dialog.is_none() {
        return Err("--dialog-profile requires --dialog".to_string());
    }
    if cfg.rpreset.is_some() && cfg.rspec.is_some() {
        return Err("--rpreset and --rspec are mutually exclusive".to_string());
    }
    if cfg.free_cam && cfg.play {
        return Err("--play and --free-cam are mutually exclusive".to_string());
    }
    if cfg.charged_jump && (cfg.net_host || cfg.net_connect.is_some()
        || cfg.save.is_some() || cfg.load.is_some() || cfg.save_menu)
    {
        return Err("--charged-jump requires offline play without save/load flags".into());
    }
    if cfg.net_host && cfg.net_connect.is_some() {
    if cfg.net_script.is_some() && cfg.net_connect.is_none() {
        return Err("--net-script requires --connect".to_string());
    }
    if cfg.net_demo_item && !cfg.net_host {
        return Err("--net-demo-item requires --host".to_string());
    }
        return Err("--host and --connect are mutually exclusive".to_string());
    }

    if let Some(demo) = stress_cameras {
        if !cfg.play || (!demo && cfg.demo_views) {
            return Err("--stress-cameras requires --play and a consistent view count".into());
        }
        cfg.demo_views = demo;
    }
    stress::validate_config(&cfg)?;
    stress_platform::validate(&cfg)?;
    if let Some(route) = &cfg.stress_water { route.validate(&cfg)?; }
    if let Some(mode) = cfg.moving_prop.as_deref() {
        if (!cfg.play && !cfg.sim) || cfg.stress_platform || cfg.no_statics || cfg.test_scene {
            return Err("--moving-prop requires --play or --sim with level statics and no stress platform".into());
        }
        if (cfg.net_host || cfg.net_connect.is_some())
            && (mode != "interactive" || !cfg.play || (cfg.net_host && !cfg.sim)) {
            return Err("network props require --play --moving-prop interactive and --sim on the host".into());
        }
    }
    for spec in &cfg.binds {
        gwe_input::parse_bind_spec(spec).map_err(|error| format!("bad --bind '{spec}': {error}"))?;
    }
    if cfg.level_transitions
        && (!cfg.play
            || cfg.moving_prop.as_deref().is_some_and(|mode| mode != "interactive" || (!cfg.sim && cfg.net_connect.is_none()))
            || cfg.free_cam
            || cfg.stress_platform)
    {
        return Err("level transitions require --play without free camera or stress platform; moving props require interactive mode with --sim".into());
    }
    if cfg.level_transitions && cfg.net_connect.is_some() && (!cfg.travel_route.is_empty() || cfg.npc_travel.is_some() || cfg.travel_alife) {
        return Err("only a host can control network travel or ALife".into());
    }
    if cfg.level_transitions {
        cfg.npcs = 0;
    } // Demo actors have no level ownership.
    if cfg.npc_travel.is_some() && (!cfg.headless || !cfg.sim) {
        return Err("--npc-travel requires --headless --sim".into());
    }
    if cfg.travel_wait_peers>0 && (!cfg.net_host || cfg.travel_route.is_empty() || cfg.travel_wait_peers>cfg.net_max_clients as usize){
        return Err("--travel-wait-peers requires a host route and enough slots".into());
    }
    if !cfg.travel_route.is_empty() && !cfg.headless {
        return Err("--travel-route requires --headless".into());
    }
    Ok(cfg)
}

/// Builds the network session requested by `--host` / `--connect` (wave 21C):
/// the level identity/fingerprint of the loaded level (or the constant
/// test-scene identity under `--test-scene` when no level is loaded), the CLI
/// name and the UDP role (`net_port` / `net_max_clients`, `--connect`).
fn start_net_session(
    cfg: &Config,
    loaded_level: Option<&str>,
) -> Result<net_app::NetSession, String> {
    let world = match loaded_level {
        Some(level) => net_app::WorldMap::ready(level),
        None if cfg.test_scene => net_app::WorldMap::test_scene(),
        None => net_app::WorldMap::not_loaded(&format!(
            "level '{}' did not load", cfg.level.as_deref().unwrap_or("default")
        )),
    };
    let map = net_app::session_map(&cfg.root, &world)?;
    let map = if cfg.moving_prop.is_some() { map.with_props() } else { map };
    if cfg.net_host {
        net_app::NetSession::host_map(cfg.net_port, cfg.net_max_clients, &cfg.net_name, map)
    } else {
        let addr = cfg.net_connect.as_deref().unwrap_or("");
        net_app::NetSession::prepare_resumable_map(addr, &cfg.net_name, map)
    }
}

/// Shadow settings requested by the flags (`--shadows` + `--shadow-*`); the
/// renderer sanitizes them again in `Renderer::set_shadows`.
fn shadow_settings(cfg: &Config) -> ShadowSettings {
    ShadowSettings {
        enabled: cfg.shadows,
        resolution: cfg.shadow_res,
        cascades: cfg.shadow_cascades,
        max_distance: cfg.shadow_distance,
        pcf_radius: cfg.shadow_pcf,
        ..ShadowSettings::default()
    }
}

/// Tone mapping settings requested by the flags (`--tonemap`, `--exposure`).
fn tonemap_settings(cfg: &Config) -> TonemapSettings {
    TonemapSettings {
        exposure: cfg.exposure,
        mode: cfg.tonemap,
    }
}

/// Path of a render preset / spec file under `<root>/gamedata/configs`.
fn preset_config_path(root: &str, file: &str) -> std::path::PathBuf {
    Path::new(root).join("gamedata").join("configs").join(file)
}

/// Loads the `--rpreset` / `--rspec` render preset (`None` when neither is
/// given).
///
/// * `--rpreset <name>` loads `gamedata/configs/rspec_<name>.ltx` and overlays
///   `gamedata/configs/shaders_new_<name>.ltx` when that file exists (its
///   `r2_sun_lumscale*` values win, as in the GW shader pack);
/// * `--rspec <path>` loads exactly the given file (`rspec_*.ltx`,
///   `shaders_new_*.ltx`, `shaders_vanilla.ltx`; absolute or relative).
fn load_preset(cfg: &Config) -> Result<Option<RenderPreset>, String> {
    if let Some(path) = &cfg.rspec {
        let p = RenderPreset::from_file(Path::new(path))?;
        return Ok(Some(p));
    }
    let Some(name) = &cfg.rpreset else {
        return Ok(None);
    };
    let path = preset_config_path(&cfg.root, &format!("rspec_{name}.ltx"));
    let mut preset = RenderPreset::from_file(&path)?;
    let new_path = preset_config_path(&cfg.root, &format!("shaders_new_{name}.ltx"));
    if new_path.is_file() {
        preset.merge(RenderPreset::from_file(&new_path)?);
    }
    Ok(Some(preset))
}

/// Summary lines of a loaded preset (sources, key/type counts, applied vs
/// reserved).
fn preset_summary_lines(preset: &RenderPreset) -> Vec<String> {
    let tc = preset.type_counts();
    let mut lines = vec![format!(
        "preset: {} key(s) from {} | types: bool {}, i32 {}, f32 {}, string {} | applied {}, reserved {}",
        preset.len(),
        preset.sources.join(", "),
        tc.get("bool").copied().unwrap_or(0),
        tc.get("i32").copied().unwrap_or(0),
        tc.get("f32").copied().unwrap_or(0),
        tc.get("string").copied().unwrap_or(0),
        preset.applied_keys().len(),
        preset.reserved_keys().len(),
    )];
    for w in &preset.warnings {
        lines.push(format!("  preset warning: {w}"));
    }
    for k in preset.applied_keys() {
        let v = preset.get(k);
        lines.push(format!(
            "  applied {k} = {v:?} (from {})",
            preset.source_of(k).unwrap_or("?")
        ));
    }
    lines
}

/// Applies the preset keys the current renderer consumes to `cfg`; explicit
/// CLI flags (`--shadows`, `--shadow-*`, `--tonemap`) win over the preset.
/// Keys without a GWE consumer stay recorded in the preset only (reserved for
/// the deferred-lite chain / special families).
fn apply_preset_to_config(cfg: &mut Config, preset: &RenderPreset) {
    if !cfg.cli_shadows {
        if let Some(on) = preset.get_bool("r2_sun") {
            cfg.shadows = on;
        }
    }
    if !cfg.cli_shadow_distance {
        if let Some(far) = preset.get_f32("r2_sun_far") {
            if far.is_finite() {
                cfg.shadow_distance = far.clamp(1.0, 5000.0);
            }
        }
    }
    if !cfg.cli_shadow_pcf {
        if let Some(q) = preset.get("r2_sun_quality") {
            if let Some(pcf) = gwe_render::shadow_quality_to_pcf(q) {
                cfg.shadow_pcf = pcf;
            }
        }
    }
    if !cfg.cli_tonemap {
        if let Some(on) = preset.get_bool("r2_tonemap") {
            // `r2_tonemap on` selects the X-Ray curve
            // (`common_functions.h`: `rgb*(1+rgb/1.7^2)/(rgb+1)`), not the
            // generic Reinhard used before wave 20C.
            cfg.tonemap = if on {
                TonemapMode::Xray
            } else {
                TonemapMode::None
            };
        }
    }
    if let Some(v) = preset.get_f32("r2_sun_lumscale") {
        if v.is_finite() {
            cfg.sun_lumscale = v.clamp(0.0, 8.0);
        }
    }
    if let Some(v) = preset.get_f32("r2_sun_lumscale_amb") {
        if v.is_finite() {
            cfg.amb_lumscale = v.clamp(0.0, 8.0);
        }
    }
}

/// Path of a weather file under `<root>/gamedata/configs/weathers`.
fn weather_path(root: &str, name: &str) -> std::path::PathBuf {
    let file = if name.to_ascii_lowercase().ends_with(".ltx") {
        name.to_string()
    } else {
        format!("{name}.ltx")
    };
    Path::new(root)
        .join("gamedata")
        .join("configs")
        .join("weathers")
        .join(file)
}

/// Converts a packed cube map atlas ([`dds_cube_atlas`]) into a renderer
/// texture: a single-level block-compressed 3x2 face atlas.
fn cube_atlas_texture(atlas: &DdsCubeAtlas) -> Option<WorldTexture> {
    let fmt = match atlas.format {
        gwe_assets_xray::DdsFormatClass::Bc1 => WorldTextureFormat::Bc1,
        gwe_assets_xray::DdsFormatClass::Bc2 => WorldTextureFormat::Bc2,
        gwe_assets_xray::DdsFormatClass::Bc3 => WorldTextureFormat::Bc3,
        gwe_assets_xray::DdsFormatClass::Bc4 => WorldTextureFormat::Bc4,
        gwe_assets_xray::DdsFormatClass::Bc5 => WorldTextureFormat::Bc5,
        _ => return None,
    };
    let tex = WorldTexture::compressed(atlas.width, atlas.height, fmt, 1, atlas.data.clone());
    tex.is_valid().then_some(tex)
}

/// Loads the wave 20B weather textures into the renderer: the `sky_texture`
/// cube map (`sky\sky_19_cube.dds` → 3x2 BC1 atlas), the `clouds_texture`
/// layer (`sky\sky_oblaka`), the `water_normal` map of the water shader and
/// the `fx_rain` streak texture.
///
/// Missing / unreadable files keep the previous look (procedural sky
/// gradient, no clouds, flat water, procedural rain streak) and are reported
/// once at startup (never per frame).
fn apply_weather_textures(
    renderer: &mut Renderer,
    root: &AssetRoot,
    weather: Option<&Weather>,
    cfg: &Config,
) {
    let mut sky_tex: Option<WorldTexture> = None;
    let mut clouds_tex: Option<WorldTexture> = None;
    if let Some(w) = weather {
        if !w.sky_texture.is_empty() {
            let vpath = format!("textures/{}.dds", w.sky_texture.replace('\\', "/"));
            match root.read(&vpath) {
                Ok(bytes) => match dds_cube_atlas(&bytes) {
                    Ok(atlas) => match cube_atlas_texture(&atlas) {
                        Some(tex) => {
                            log::info!(
                                "weather sky: '{}' -> {}x{} {} atlas ({} faces), rotation {:.1} deg",
                                w.sky_texture,
                                tex.width,
                                tex.height,
                                tex.format.name(),
                                atlas.faces,
                                w.sky_rotation.to_degrees()
                            );
                            sky_tex = Some(tex);
                        }
                        None => log::info!(
                            "weather sky: {} ({}), keeping the procedural gradient",
                            vpath,
                            atlas.format.name()
                        ),
                    },
                    Err(e) => log::info!("weather sky: {vpath}: {e} — keeping the procedural gradient"),
                },
                Err(_) => log::info!("weather sky: {vpath} missing — keeping the procedural gradient"),
            }
        }
        if cfg.clouds && !w.clouds_texture.is_empty() {
            let vpath = format!("textures/{}.dds", w.clouds_texture.replace('\\', "/"));
            match level::load_world_texture(root, &vpath) {
                Ok(tex) => {
                    log::info!(
                        "weather clouds: '{}' -> {}x{} {} ({} mips), alpha {:.2}, tint {:?}, rotation {:.1} deg",
                        w.clouds_texture,
                        tex.width,
                        tex.height,
                        tex.format.name(),
                        tex.mips,
                        w.clouds_alpha,
                        w.clouds_color_effective(),
                        w.clouds_rotation.to_degrees()
                    );
                    clouds_tex = Some(tex);
                }
                Err(e) => log::info!("weather clouds: {vpath}: {e} — no cloud layer"),
            }
        }
    }
    if let Err(e) = renderer.set_sky_textures(SkyTextures {
        sky: sky_tex,
        clouds: clouds_tex,
    }) {
        log::warn!("weather sky textures: upload failed: {e}");
    }
    if cfg.water {
        match level::load_world_texture(root, "textures/water/water_normal.dds") {
            Ok(tex) => {
                log::info!(
                    "water normal: water\\water_normal -> {}x{} {} ({} mips)",
                    tex.width,
                    tex.height,
                    tex.format.name(),
                    tex.mips
                );
                if let Err(e) = renderer.set_water_normal(Some(&tex)) {
                    log::warn!("water normal: upload failed: {e}");
                }
            }
            Err(e) => log::info!("water normal: water\\water_normal: {e} — flat water surface"),
        }
    }
    if cfg.rain {
        match level::load_world_texture(root, "textures/fx/fx_rain.dds") {
            Ok(tex) => {
                if let Err(e) = renderer.set_rain_texture(Some(&tex)) {
                    log::warn!("rain streak texture: upload failed: {e}");
                }
            }
            Err(e) => log::info!("rain streak texture: fx\\fx_rain: {e} — procedural streak fallback"),
        }
    }
    if let Ok(texture) = level::load_world_texture(root, "textures/pfx/pfx_leaves_01.dds") {
        if let Err(e) = renderer.set_autumn_leaf_texture(&texture) {
            log::warn!("autumn leaf texture: upload failed: {e}");
        }
    }
}

/// Applies the sky / weather flags: `--no-sky` disables the procedural sky,
/// `--weather <name>` loads `gamedata/configs/weathers/<name>.ltx` (the
/// `--weather-hour` section, default `_12`) for the sky colours + fog + the
/// wave 20B sky / clouds / rain parameters and falls back to the default
/// clear sky with a warning when the file or a usable section is missing.
fn apply_sky_options(renderer: &mut Renderer, cfg: &Config) {
    let mut sky = SkySettings {
        enabled: cfg.sky,
        ..SkySettings::default()
    };
    let mut rain = RainSettings {
        enabled: cfg.rain,
        ..RainSettings::default()
    };
    let mut weather: Option<Weather> = None;
    // The base environment is the level/default environment the weather fog
    // is layered on; remember it so re-applying the weather (runtime cvar,
    // hour cycle) never inherits the previous weather's fog density/colour.
    let base_env = renderer.weather_base_env();
    renderer.set_weather_base_env(base_env);
    let mut cycle_day: Option<WeatherDay> = None;
    if let Some(name) = &cfg.weather {
        let path = weather_path(&cfg.root, name);
        match std::fs::read(&path) {
            Ok(bytes) => {
                let text = String::from_utf8_lossy(&bytes);
                match Weather::parse_at_hour(name, &text, cfg.weather_hour) {
                    Some(w) => {
                        sky = w.sky_settings();
                        sky.enabled = cfg.sky;
                        if !cfg.clouds {
                            sky.clouds_alpha = 0.0;
                        }
                        rain = RainSettings {
                            enabled: cfg.rain,
                            density: w.rain_density,
                            color: w.rain_color,
                            wind_velocity: w.wind_velocity,
                            wind_direction: w.wind_direction,
                        };
                        let mut env = base_env;
                        w.apply_to_environment(&mut env);
                        renderer.set_water_intensity(w.water_intensity);
                        renderer.set_environment(env);
                        log::info!(
                            "weather '{}': section '{}' -> sky zenith {:?}, horizon {:?}, sun {:?} (scale {:.2}), sky_texture '{}' rotation {:.1} deg, sun_dir {:?}, clouds '{:.2}' alpha {:.2} tint {:?}, far_plane {:.0}, rain {:.2} {:?} wind {:.1} m/s @ {:.0} deg, fog colour {:?}, fog density {:.5}/m",
                            name,
                            w.section,
                            sky.zenith_color,
                            sky.horizon_color,
                            sky.sun_color,
                            sky.sun_intensity,
                            w.sky_texture,
                            w.sky_rotation.to_degrees(),
                            w.sun_dir_vector(),
                            w.clouds_alpha,
                            sky.clouds_alpha,
                            sky.clouds_color,
                            w.far_plane,
                            w.rain_density,
                            w.rain_color,
                            w.wind_velocity,
                            w.wind_direction,
                            env.fog_color,
                            env.fog_density
                        );
                        if cfg.weather_cycle > 0.0 {
                            cycle_day = WeatherDay::parse(name, &text);
                        }
                        weather = Some(w);
                    }
                    None => log::warn!(
                        "weather '{}': no usable weather section in {} — using the default clear sky",
                        name,
                        path.display()
                    ),
                }
            }
            Err(e) => log::warn!(
                "weather '{}': cannot read {} ({e}) — using the default clear sky",
                name,
                path.display()
            ),
        }
    }
    renderer.set_sky(sky);
    renderer.set_sky_hour(cfg.weather_hour as f32);
    renderer.set_authored_sky(weather.as_ref().is_some_and(weather_app::authored_sky));
    renderer.set_rain(rain);
    // Weather effects v2 (`--weather-fx low|high`): the `thunderbolt.ltx`
    // parameters + the weather `bolt_period` / `bolt_duration` / `flares`
    // keys + the named `flares.ltx` section. `low` (default) = no FX at all.
    let fx_dir = Path::new(&cfg.root)
        .join("gamedata")
        .join("configs")
        .join("weathers");
    let mut bolt_text = std::fs::read_to_string(fx_dir.join("thunderbolt.ltx")).unwrap_or_default();
    if let Ok(collections) = std::fs::read(fx_dir.with_file_name("environment").join("thunderbolt_collections.ltx")) {
        bolt_text.push('\n');
        bolt_text.push_str(&String::from_utf8_lossy(&collections));
    }
    let thunderbolt = ThunderboltSettings::parse_ltx(&bolt_text);
    let flares_ltx = std::fs::read_to_string(fx_dir.join("flares.ltx")).ok();
    let fx = WeatherFxSettings {
        mode: cfg.weather_fx,
        lightning: cfg.lightning,
        flares: cfg.flares,
        thunderbolt,
        ..WeatherFxSettings::default()
    }
    .with_weather(weather.as_ref(), flares_ltx.as_deref());
    log::info!(
        "weather fx: mode {}, lightning {}, flares {}, bolt period {:.2} s / duration {:.2} s, far_plane {:.0} m, flare '{}'",
        fx.mode.as_str(),
        if fx.lightning_enabled() { "on" } else { "off" },
        if fx.flares_enabled() { "on" } else { "off" },
        fx.bolt_period,
        fx.bolt_duration,
        fx.far_plane,
        fx.flare.as_ref().map_or("-", |f| f.section.as_str())
    );
    renderer.set_weather_fx(fx);
    // Hourly weather cycle (`--weather-cycle <seconds per game day>`): the
    // renderer resamples `WeatherDay` at the animation clock every frame.
    if let (Some(day), true) = (cycle_day, cfg.weather_cycle > 0.0) {
        log::info!(
            "weather cycle: '{}' sampled at {:.1} s per game day",
            day.name,
            cfg.weather_cycle
        );
        renderer.set_weather_cycle(
            Some(day),
            cfg.weather_cycle,
            base_env,
            cfg.sky,
            cfg.clouds,
            cfg.rain,
        );
    } else {
        renderer.set_weather_cycle(None, 0.0, base_env, cfg.sky, cfg.clouds, cfg.rain);
    }
    renderer.set_weather_cycle_flares(flares_ltx);
    match AssetRoot::open(&cfg.root) {
        Ok(root) => apply_weather_textures(renderer, &root, weather.as_ref(), cfg),
        Err(e) => log::warn!(
            "weather textures: cannot open asset root '{}': {e}",
            cfg.root
        ),
    }
    // Clouds come last: they follow the weather profile and the rain wind.
    apply_cloud_options(renderer, cfg, weather.as_ref());
}

/// Applies the wave 21 cloud system flags: the weather profile (`auto`), the
/// CLI overrides, the `appdata/gwe_clouds.ltx` override (when present under
/// `--root`) and the engine presets, in the priority order
/// `code > LTX > CLI > auto` (plan §1.9).
fn apply_cloud_options(renderer: &mut Renderer, cfg: &Config, weather: Option<&Weather>) {
    // auto: the weather file selects the cloud profile (none = clear).
    let auto_profile = match weather {
        Some(w) => CloudProfiles::for_weather(w),
        None => CloudProfiles::by_kind(CloudProfileKind::Clear),
    };
    // `--no-clouds` (the wave 20B toggle) forces the off mode.
    let mut cli = cfg.cloud_overrides;
    if !cfg.clouds {
        let _ = cli.set_mode("off");
    }
    // Optional per-install override without a rebuild.
    let ltx_path = std::path::Path::new(&cfg.root)
        .join("appdata")
        .join("gwe_clouds.ltx");
    let mut ltx = CloudOverrides::default();
    if let Ok(text) = std::fs::read_to_string(&ltx_path) {
        match CloudOverrides::parse_ltx(&text) {
            Ok(o) => {
                log::info!("clouds: override '{}' applied", ltx_path.display());
                ltx = o;
            }
            Err(e) => log::warn!("clouds: {}: {e} — override ignored", ltx_path.display()),
        }
    }
    let settings = resolve_clouds(&CloudSettings::default(), &cli, &ltx, None);
    let profile = effective_profile(&auto_profile, &settings);
    renderer.set_clouds(settings, profile.clone());
    log::info!(
        "clouds: mode {:?}, preset {}, profile '{}' ({} layers, coverage {:.2}, shadow {:.2}), density x{:.2}, opacity x{:.2}, shadow x{:.2}, speed x{:.2}, scale x{:.2}, quality {}, horizon fade {:.2}",
        settings.mode,
        settings.preset.as_str(),
        profile.name,
        profile.layers.len(),
        gwe_render::coverage_fraction(&profile, &settings),
        profile.shadow_strength,
        settings.density_scale,
        settings.opacity_scale,
        settings.shadow_strength_scale,
        settings.speed_scale,
        settings.scale,
        settings.quality.as_str(),
        settings.horizon_fade
    );
}

/// Applies the shadow / tone mapping / sky / weather flags to a freshly
/// created renderer (headless and windowed paths). Disabled shadows + default
/// tonemap are the renderer's own defaults (pixel-identical to a run without
/// the flags); the sky is on by default.
fn apply_render_options(renderer: &mut Renderer, cfg: &Config) {
    renderer.set_flashlight(cfg.flashlight);
    renderer.set_shadows(shadow_settings(cfg));
    renderer.set_tonemap(tonemap_settings(cfg));
    // Wave 20B water shader branch (`--no-water` keeps the plain blend path).
    renderer.set_water(cfg.water);
    renderer.set_water_ssr(cfg.water_ssr);
    // `--water high`: GWE water v2 pipelines / depth targets (lazily, once).
    if let Err(e) = renderer.set_water_mode(cfg.water_mode) {
        log::warn!(
            "water mode {} setup failed, keeping xray: {e}",
            cfg.water_mode.as_str()
        );
    }
    apply_sky_options(renderer, cfg);
    // Deferred-lite (`--deferred`): allocates the per-view G-buffers and the
    // GBuffer / lighting pipelines once; the default stays the forward pass.
    renderer.set_local_bounce(cfg.local_bounce);
    cfg.visual_options.apply(renderer);
    renderer.set_floor_probes(cfg.deferred && cfg.floor_probes);
    renderer.set_contact_ao(cfg.contact_ao);
    renderer.set_gtao(cfg.gtao);
    renderer.set_contact_shadows(cfg.contact_shadows);
    if cfg.deferred {
        if let Err(e) = renderer.set_deferred(true) {
            log::warn!("deferred-lite setup failed, keeping the forward pipeline: {e}");
        }
    }
    if renderer.deferred() != cfg.deferred {
        log::warn!(
            "deferred-lite requested={} but renderer is {}",
            cfg.deferred,
            renderer.deferred()
        );
    }
    // Preset luminance scales (`r2_sun_lumscale`, `r2_sun_lumscale_amb`):
    // both are `1.0` without a preset, so the defaults stay unchanged.
    if cfg.sun_lumscale != 1.0 || cfg.amb_lumscale != 1.0 {
        let mut env = renderer.environment();
        env.sun_intensity = (env.sun_intensity * cfg.sun_lumscale).max(0.0);
        for c in &mut env.ambient {
            *c = (*c * cfg.amb_lumscale).max(0.0);
        }
        log::info!(
            "preset luminance: sun intensity {:.3} (x{:.2}), ambient {:?} (x{:.2})",
            env.sun_intensity,
            cfg.sun_lumscale,
            env.ambient,
            cfg.amb_lumscale
        );
        renderer.set_environment(env);
    }
}

/// Prints the shadow / tone mapping configuration of this run.
fn print_render_options(cfg: &Config, renderer: &Renderer) {
    let s = renderer.shadows();
    let t = renderer.tonemap();
    println!(
        "shadows: {} ({}x{} per cascade x {} cascades, distance {:.0} m, lambda {:.2}, pcf {}x{}, bias {:.4}/{:.3}) | tonemap: {} exposure {:.2}",
        if s.enabled { "on" } else { "off" },
        s.resolution,
        s.resolution,
        s.cascades,
        s.max_distance,
        s.split_lambda,
        2 * s.pcf_radius + 1,
        2 * s.pcf_radius + 1,
        s.depth_bias,
        s.normal_bias,
        match t.mode {
            TonemapMode::None => "none",
            TonemapMode::Reinhard => "reinhard",
            TonemapMode::Aces => "aces",
            TonemapMode::Xray => "xray",
        },
        t.exposure
    );
    println!(
        "hdr: {} | sky: {} | weather: {}",
        if cfg.hdr {
            "on (Rgba16Float scene targets + Composite tone map)"
        } else {
            "off (legacy in-shader tone mapping)"
        },
        if cfg.sky { "on" } else { "off" },
        cfg.weather.as_deref().unwrap_or("none (default clear sky)")
    );
    println!(
        "deferred: {} | G-buffer: G0 Rgba8UnormSrgb (albedo + gloss/256) + G1 Rgba16Float (normal + sun factor) + G2 Rgba16Float (static light + specular factor) + Depth32Float",
        if cfg.deferred {
            "on (GBuffer -> full-screen lighting -> sky -> transparent forward)"
        } else {
            "off (forward scene pass)"
        }
    );
    println!(
        "water: {} | mode: {} | camera override: {}",
        if cfg.water { "on" } else { "off (plain alpha blend)" },
        cfg.water_mode.as_str(),
        match cfg.camera {
            Some(c) => format!("{:.2},{:.2},{:.2} yaw {:.1} pitch {:.1}", c[0], c[1], c[2], c[3], c[4]),
            None => "none".to_string(),
        }
    );
    if let Some(name) = &cfg.rpreset {
        println!(
            "preset: --rpreset {name} (configs/rspec_{name}.ltx) | sun x{:.2}, ambient x{:.2}",
            cfg.sun_lumscale, cfg.amb_lumscale
        );
    } else if let Some(path) = &cfg.rspec {
        println!(
            "preset: --rspec {path} | sun x{:.2}, ambient x{:.2}",
            cfg.sun_lumscale, cfg.amb_lumscale
        );
    }
}

/// Initializes `env_logger`: `--log-level` is the default filter, an explicit
/// `RUST_LOG` environment variable takes priority.
fn init_logging(log_level: Option<&str>) {
    // `env_logger` + capture ring (console log window, Shift+Backquote) +
    // panic hook, installed once.
    console_app::log_capture::init(log_level);
    log::debug!("logging initialized (filter {})", log_level.unwrap_or("info"));
}

fn rerr(e: RhiError) -> String {
    format!("RHI error: {e}")
}

fn format_caps(caps: &Capabilities) -> String {
    format!(
        "parallel_encoding={} multi_view={} rt={} mesh_shaders={} bindless={} compute={} indirect={} depth_cull_caps={} timestamps={} gpu_timestamps={} max_color_attachments={} bc_textures={}",
        caps.parallel_encoding,
        caps.multi_view,
        caps.rt,
        caps.mesh_shaders,
        caps.bindless,
        caps.compute_shaders,
        caps.indirect,
        caps.supports_depth_cull(),
        caps.timestamp_queries,
        caps.gpu_timestamps,
        caps.max_color_attachments,
        caps.bc_textures
    )
}

fn log_device(device: &dyn Device) {
    let info = device.adapter_info();
    log::info!(
        "adapter: {} | backend: {} | type: {} | vendor: 0x{:04x} | device: 0x{:04x} | driver: {} ({})",
        info.name,
        info.backend,
        info.device_type,
        info.vendor,
        info.device,
        info.driver,
        info.driver_info
    );
    log::info!("capabilities: {}", format_caps(&device.capabilities()));
}

fn save_png(path: &str, data: &TextureData) -> Result<(), String> {
    if let Some(parent) = Path::new(path).parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent).map_err(|e| format!("create dir: {e}"))?;
        }
    }
    let file = std::fs::File::create(path).map_err(|e| format!("create {path}: {e}"))?;
    let writer = std::io::BufWriter::new(file);
    let mut encoder = png::Encoder::new(writer, data.width, data.height);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    let mut png_writer = encoder.write_header().map_err(|e| format!("png header: {e}"))?;
    png_writer
        .write_image_data(&data.data)
        .map_err(|e| format!("png data: {e}"))?;
    Ok(())
}

/// Programmatic sanity check of the rendered image: channel range, mean,
/// unique color count and non-background pixel ratio.
fn pixel_stats(data: &TextureData) -> String {
    let mut min = [255u8; 3];
    let mut max = [0u8; 3];
    let mut sum = [0u64; 3];
    let mut unique: HashSet<[u8; 3]> = HashSet::new();
    let mut non_clear = 0u64;
    let pixels = data.data.len() / 4;
    // Clear colour is (12, 15, 23) in 8-bit for CLEAR_BG = (0.045, 0.06, 0.09).
    let clear = [12u8, 15u8, 23u8];
    for i in 0..pixels {
        let p = &data.data[i * 4..i * 4 + 4];
        let rgb = [p[0], p[1], p[2]];
        for c in 0..3 {
            min[c] = min[c].min(rgb[c]);
            max[c] = max[c].max(rgb[c]);
            sum[c] += rgb[c] as u64;
        }
        unique.insert(rgb);
        if (rgb[0].abs_diff(clear[0]) > 4)
            || (rgb[1].abs_diff(clear[1]) > 4)
            || (rgb[2].abs_diff(clear[2]) > 4)
        {
            non_clear += 1;
        }
    }
    let mean = [
        sum[0] as f64 / pixels.max(1) as f64,
        sum[1] as f64 / pixels.max(1) as f64,
        sum[2] as f64 / pixels.max(1) as f64,
    ];
    format!(
        "min={:?} max={:?} mean=({:.1},{:.1},{:.1}) unique_colors={} non_clear={:.1}%",
        min,
        max,
        mean[0],
        mean[1],
        mean[2],
        unique.len(),
        100.0 * non_clear as f64 / pixels.max(1) as f64
    )
}

fn capture_screenshot(cfg: &Config, device: &dyn Device, renderer: &Renderer) -> Result<(), String> {
    let Some(path) = cfg.screenshot.as_deref() else {
        return Ok(());
    };
    device.poll(true);
    let data = device.read_texture(renderer.primary_texture()).map_err(rerr)?;
    let stats = pixel_stats(&data);
    save_png(path, &data)?;
    let size = std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
    println!(
        "screenshot: {} ({}x{}, {} bytes) pixels: {}",
        path, data.width, data.height, size, stats
    );
    log::info!(
        "screenshot saved: {} ({}x{}, {} bytes, {})",
        path,
        data.width,
        data.height,
        size,
        stats
    );
    Ok(())
}
/// Prints the world culling mode of this run: enabled (with visual/batch
/// counts), `--no-cull`, or disabled for a level without a visual draw map.
fn print_cull_mode(cull: &Option<cull::CullContext>, cfg: &Config) {
    match cull {
        Some(c) if cfg.no_cull => println!(
            "world culling: spatial filters disabled (--no-cull), {} hidden visuals",
            c.hidden_visuals()
        ),
        Some(c) => println!(
            "world culling: frustum + far on {} visuals / {} batches ({} local-space tree visuals always visible, range budget x{}, detailed stats {})",
            c.total_visuals(),
            c.total_batches(),
            c.uncullable_visuals(),
            cfg.cull_budget,
            cfg.cull_stats
        ),
        None => println!("world culling: disabled (no level visual draw map) — full batches"),
    }
}


fn print_summary(
    device: &dyn Device,
    renderer: &Renderer,
    npcs: Option<&npc::NpcSystem>,
    sim: Option<&sim_app::SimRuntime>,
    sim_view: Option<&sim_view::SimNpcView>,
    player: Option<&player::PlayerSystem>,
    ui: Option<&ui_app::UiScreen>,
    ui_lua: Option<&ui_lua_app::LuaUiApp>,
    cull: Option<&cull::CullContext>,
    frames_done: u64,
    wall_ms: f64,
) {
    let info = device.adapter_info();
    let caps = device.capabilities();
    let stats = renderer.stats();
    let primary = renderer.primary_size();
    println!("==== GWE render (spike S1/S2/S9) ====");
    println!(
        "adapter: {} | backend: {} | type: {} | driver: {} ({})",
        info.name, info.backend, info.device_type, info.driver, info.driver_info
    );
    println!("capabilities: {}", format_caps(&caps));
    for v in renderer.views() {
        let (w, h) = if v.id == ViewId::PRIMARY {
            primary
        } else {
            v.render_size(primary)
        };
        println!(
            "view {:<9} target {:>4}x{:<4} interval {} resolution_scale {:.2} fov {:.1} deg",
            v.name, w, h, v.frame_interval, v.resolution_scale, v.camera.fov_y_deg
        );
    }
    for s in &stats.views {
        println!(
            "view {:<9} rendered {} frames | avg framegraph build {:.3} ms | avg encode {:.3} ms",
            s.name, s.frames_rendered, s.avg_build_ms, s.avg_encode_ms
        );
    }
    if let Some(w) = renderer.world_stats() {
        println!(
            "world: {} vertices | {} indices | {} triangles | {} material batches | {} textures (largest {}x{}, {:.1} MB, {} compressed, {} mips)",
            w.vertices,
            w.indices,
            w.triangles,
            w.batches,
            w.textures,
            w.texture_width,
            w.texture_height,
            w.texture_bytes as f64 / (1024.0 * 1024.0),
            w.compressed_textures,
            w.texture_mips
        );
    }
    if let Some(s) = renderer.skinned_stats() {
        println!(
            "skinned: {} instances | {} bones | {} vertices | {} indices ({} triangles) | texture {}x{}",
            s.instances, s.bones, s.vertices, s.indices, s.triangles, s.texture_width, s.texture_height
        );
    }
    if !renderer.submitted_geometry().is_empty() {
        for (group, g) in gwe_render::renderer::PassGeometry::GROUPS.iter().zip(renderer.resident_geometry()) {
            println!("resident {group} | vertices {} indices {} geometry_bytes {} texture_bytes {}",
                g.vertices, g.indices, g.geometry_bytes, g.texture_bytes);
        }
    }
    for pass in renderer.submitted_geometry() {
        for (group, g) in gwe_render::renderer::PassGeometry::GROUPS.iter().zip(pass.groups) {
            if g.calls > 0 {
                println!("submitted {:?} / {group} | ranges {} instances {} indices {} vertices {} triangles {}",
                    pass.pass, g.calls, g.instances, g.indices, g.vertices, g.triangles);
            }
        }
    }
    let crowd = renderer.crowd_stats();
    if crowd.meshes != 0 {
        println!("skin geometry: meshes {} | exported vertices {} | bytes mesh {} textures {} storage {} total {} | last frame batch draws {} | color {} lod {:?} | shadows {:?} rejected {:?}",
            crowd.meshes, crowd.vertices, crowd.mesh_bytes, crowd.texture_bytes, crowd.storage_bytes, crowd.bytes(),
            crowd.draws, crowd.color_triangles, crowd.color_lods, crowd.shadow_triangles, crowd.rejected);
    }
    if let Some(n) = npcs {
        println!(
            "npcs: {} actors | idle '{}' + run '{}' (cross-faded) | avg CPU prep {:.3} ms/frame (sample {:.3} ms, palette upload {:.3} ms over {} frames)",
            n.count(),
            n.idle_clip_name(),
            n.run_clip_name(),
            n.avg_prep_ms(),
            n.avg_sample_ms(),
            n.avg_upload_ms(),
            n.updates()
        );
    }
    if let Some(sv) = sim_view {
        for line in sv.report_lines() {
            println!("{line}");
        }
        if let Some(pl) = player {
            let eye = pl.controller.eye();
            let fwd = player::look_dir(pl.controller.player.yaw, pl.controller.player.pitch);
            let (pw, ph) = renderer.primary_size();
            let aspect = pw.max(1) as f32 / ph.max(1) as f32;
            let half_h = (aspect * (pl.controller.cfg.fov_y_deg.to_radians() * 0.5).tan()).atan();
            let (in_view, total) = sv.visible_count(eye, fwd, half_h.cos());
            println!(
                "sim npcs in view: {in_view} of {total} rendered actors inside the Primary frustum cone (half angle {:.1} deg, no occlusion test)",
                half_h.to_degrees()
            );
        }
    }
    if let Some(rt) = sim {
        for line in rt.report_lines() {
            println!("{line}");
        }
    }
    if let Some(pl) = player {
        println!("player: {}", pl.controller.summary_line());
    }
    if let Some(u) = ui {
        for line in u.report_lines() {
            println!("{line}");
        }
    }
    if let Some(u) = ui_lua {
        for line in u.report_lines() {
            println!("{line}");
            log::info!("{line}");
        }
    }
    if let Some(c) = cull {
        for line in c.report_lines() {
            println!("{line}");
            log::info!("{line}");
        }
    }
    let shadow_cfg = renderer.shadows();
    let tm = renderer.tonemap();
    let sfs = renderer.shadow_frame_stat();
    println!(
        "shadows: {} | {}x{} x{} cascades, distance {:.0} m, pcf {}x{}, strength {:.2} | extra shadow passes {} / draw calls {} / triangles {} per frame | tonemap: {:?} exposure {:.2}",
        if shadow_cfg.enabled { "on" } else { "off" },
        shadow_cfg.resolution,
        shadow_cfg.resolution,
        shadow_cfg.cascades,
        shadow_cfg.max_distance,
        2 * shadow_cfg.pcf_radius + 1,
        2 * shadow_cfg.pcf_radius + 1,
        shadow_cfg.strength,
        sfs.passes,
        sfs.draw_calls,
        sfs.triangles,
        tm.mode,
        tm.exposure
    );
    println!(
        "deferred: {} | G-buffer {:.2} MB (G0 Rgba8UnormSrgb + G1/G2 Rgba16Float + Depth32Float, all views)",
        if renderer.deferred() { "on" } else { "off" },
        renderer.gbuffer_bytes() as f64 / (1024.0 * 1024.0)
    );
    let gpu = renderer.gpu_stats();
    for g in &gpu {
        println!(
            "gpu pass {:<9} / {:<11} {:>5} samples | avg {:.4} ms | p95 {:.4} ms | max {:.4} ms",
            g.view, g.pass, g.count, g.avg_ms, g.p95_ms, g.max_ms
        );
    }
    for g in renderer.gpu_cascade_stats() {
        println!(
            "gpu cascade {:<9} / {:<11} {:>5} samples | avg {:.4} ms | p95 {:.4} ms | max {:.4} ms",
            g.view, g.pass, g.count, g.avg_ms, g.p95_ms, g.max_ms
        );
    }
    if let Some(marks) = renderer.gpu_marks_report() {
        // Plan 53 §2 M2 item 3: per-frame measured pass sum and coverage
        // (the naive sum of pass averages over-counts views with a frame
        // interval such as RearView every 2nd frame).
        println!("{}", marks.line());
    }
    println!(
        "frames: {} | avg frame CPU {:.3} ms | avg encode CPU (max view chain) {:.3} ms | avg submit {:.3} ms | avg draw calls {:.1} | wall {:.1} ms ({:.1} FPS)",
        frames_done,
        stats.avg_frame_cpu_ms,
        stats.avg_encode_cpu_ms,
        stats.avg_submit_ms,
        stats.avg_draw_calls,
        wall_ms,
        if wall_ms > 0.0 { frames_done as f64 * 1000.0 / wall_ms } else { 0.0 }
    );
    println!(
        "profile: {} | GPU timestamps: {}",
        gwe_profiler::mode().as_str(),
        renderer.gpu_timers_enabled()
    );
}

// ---------------------------------------------------------------------------
// Headless mode
// ---------------------------------------------------------------------------

fn use_demo_views(cfg: &Config) -> bool {
    cfg.demo_views || !(cfg.play || cfg.net_host || cfg.net_connect.is_some()
        || std::env::var_os("GWE_COVER_CAPTURE_PROFILE").is_some())
}

/// Target plan of the current configuration at `width x height` (plan 94 D2).
fn target_plan_options(cfg: &Config, width: u32, height: u32) -> gwe_render::TargetPlanOptions {
    let mut plan = resolution_app::plan_options(
        width,
        height,
        use_demo_views(cfg),
        cfg.hdr,
        cfg.deferred,
        cfg.shadows.then_some((cfg.shadow_res, cfg.shadow_cascades)),
    );
    plan.optic_views = cfg.optic_targets && cfg.play && !plan.demo_views;
    plan
}

/// Post-device limit check (plan 94 D2): returns the render size to use.
/// Strict measurement returns an error without substituting the resolution;
/// interactive mode reports the downscale with an explicit message.
fn fit_render_size(cfg: &Config, device: &dyn Device, strict: bool) -> Result<(u32, u32), String> {
    let opts = target_plan_options(cfg, cfg.width, cfg.height);
    let bounds = resolution_app::bounds(cfg.test_scene);
    let fit = resolution_app::fit_device_targets(&device.capabilities(), &opts, bounds, strict)?;
    if let Some(message) = fit.message() {
        println!("{message}");
        log::warn!("{message}");
    }
    Ok((fit.width(), fit.height()))
}

fn new_game_renderer(
    cfg: &Config,
    device: Arc<dyn Device>,
    renderer: RendererConfig,
) -> Result<Renderer, RhiError> {
    let mut r = if use_demo_views(cfg) {
        Renderer::new(device, renderer)
    } else if cfg.play && cfg.optic_targets {
        Renderer::new_optics(device, renderer)
    } else {
        Renderer::new_primary(device, renderer)
    }?;
    let mut crowd = cfg.crowd;
    crowd.reserve_instances = if cfg.sim || cfg.net_connect.is_some() {
        cfg.sim_render.min(u32::MAX as usize) as u32
    } else {
        cfg.npcs
    };
    r.set_crowd_options(crowd)?;
    Ok(r)
}

/// Uploads the decoded level mesh, its material batches and textures into the
/// renderer and reports the upload time. Returns the camera focus of the
/// uploaded level.
fn upload_paced(
    renderer: &mut Renderer,
    assets: &level::LevelAssets,
    budget: &mut startup::Upload,
) -> Result<gwe_render::ViewFocus, String> {
    let _z = gwe_profiler::zone!("assets/upload");
    let t = Instant::now();
    assets.bind_snow_surface(&renderer.snow_tracks());
    renderer.set_next_dynamic_ranges(assets.moving_prop.iter().flat_map(|p| p.vertex_ranges()));
    let stats = renderer
        .upload_world_paced(
            &assets.mesh, &assets.textures, &assets.batches, assets.rain_cover.as_ref(),
            budget.quota, |device, bytes| budget.charge(bytes, || device.submit(Vec::new())),
        )
        .map_err(rerr)?;
    println!("memory: upload quota={} rounds={} largest={} oversized={}",
        budget.quota, budget.rounds, budget.largest, budget.oversized);
    let ms = t.elapsed().as_secs_f64() * 1000.0;
    println!(
        "world upload: {} vertices, {} indices ({} triangles), {} batches, {} material textures (largest {}x{}, {:.1} MB, {} compressed, {} mips) | GPU upload {:.1} ms",
        stats.vertices,
        stats.indices,
        stats.triangles,
        stats.batches,
        stats.textures,
        stats.texture_width,
        stats.texture_height,
        stats.texture_bytes as f64 / (1024.0 * 1024.0),
        stats.compressed_textures,
        stats.texture_mips,
        ms
    );
    log::info!(
        "world '{}' uploaded to GPU in {:.1} ms: {} vertices, {} indices, {} batches, {} textures (largest {}x{}, {:.1} MB, {} compressed, {} mips)",
        assets.level_name,
        ms,
        stats.vertices,
        stats.indices,
        stats.batches,
        stats.textures,
        stats.texture_width,
        stats.texture_height,
        stats.texture_bytes as f64 / (1024.0 * 1024.0),
        stats.compressed_textures,
        stats.texture_mips
    );
    Ok(assets.focus)
}

// Only owned, transferable display assets. Live Lua, gameplay, input,
// window handles and world publication remain on their respective owners.
struct DisplayAssets {
    npcs: Option<npc::NpcSystem>,
    sim_view: Option<sim_view::SimNpcView>,
    viewmodel: Option<viewmodel_app::ViewModelApp>,
    offhand: Option<viewmodel_app::OffhandApp>,
    body: Option<body_app::BodyApp>,
    ui: Option<ui_app::UiScreen>,
    details: Option<details::DetailsSystem>,
}

#[inline(never)]
fn upload_scene(
    renderer: &mut Renderer,
    cfg: &Config,
    assets: Option<&level::LevelAssets>,
    display: &mut DisplayAssets,
    cancel: &startup::Cancel,
) -> Result<Option<gwe_render::ViewFocus>, String> {
    cancel.check()?;
    let quota = startup::mib("GWE_UPLOAD_MIB", 64)?;
    let mut budget = startup::Upload::new(cancel, quota);
    if let Some(level) = assets {
        let underground = level.underground;
        renderer.set_underground(underground);
        if underground {
            renderer.set_indoor_lamps(&level.indoor_lamps);
            renderer.set_floor_probes(cfg.deferred);
            println!("underground lighting: {} local lamps, no daylight", level.indoor_lamps.len());
        }
    }
    let focus = assets.map(|a| upload_paced(renderer, a, &mut budget)).transpose()?;
    // Continue the last partial world round. No extra allowance for a
    // different material class or for each individual model.
    let world_bytes = budget.bytes;
    let budget = Arc::new(std::sync::Mutex::new(budget));
    let writes = budget.clone();
    let start = Instant::now();
    renderer.with_startup_uploads(
        quota,
        move |device, n| {
            writes.lock().unwrap().charge(n, || device.submit(Vec::new()))
        },
        |renderer| -> Result<(), String> {
            // A disabled optional asset is recoverable. A failed submission
            // or user cancellation must stop the load before publication.
            let check = || budget.lock().unwrap().check();
            check()?;
            display.details = attach_details(renderer, cfg, assets, cancel);
            check()?;
            attach_npcs(renderer, &mut display.npcs, focus, assets, cancel);
            check()?;
            attach_sim_view(renderer, &mut display.sim_view, assets, cancel);
            check()?;
            attach_viewmodel(renderer, &mut display.viewmodel);
            check()?;
            attach_offhand(renderer, &mut display.offhand);
            check()?;
            attach_body(renderer, &mut display.body);
            check()?;
            if let Some(screen) = display.ui.as_mut() {
                if let Err(e) = screen.attach(renderer) {
                    log::warn!("ui attach failed: {e}");
                    println!("ui: disabled ({e})");
                    display.ui = None;
                }
            }
            check()
        },
    )?;
    let b = budget.lock().unwrap();
    println!(
        "memory: scene upload quota={} rounds={} largest={} oversized={} world_bytes={} attachment_bytes={} attach_ms={:.3}",
        b.quota, b.rounds, b.largest, b.oversized, world_bytes, b.bytes - world_bytes,
        start.elapsed().as_secs_f64() * 1000.0,
    );
    Ok(focus)
}

/// Uploads the NPC model/texture to the renderer and places the actors around
/// the camera focus; prints the load/placement report. Disables the NPCs (and
/// keeps the rest of the render intact) when the setup fails.
fn attach_npcs(
    renderer: &mut Renderer,
    npcs: &mut Option<npc::NpcSystem>,
    focus: Option<gwe_render::ViewFocus>,
    assets: Option<&level::LevelAssets>,
    cancel: &startup::Cancel,
) {
    let Some(sys) = npcs.as_mut() else {
        return;
    };
    let mut report = Vec::new();
    let view_focus = focus.unwrap_or_default();
    let res = match assets {
        Some(a) => sys.attach(
            renderer,
            a.textures.get(a.primary_texture),
            view_focus,
            Some(&a.mesh),
            &mut report,
            cancel,
        ),
        None => sys.attach(renderer, None, view_focus, None, &mut report, cancel),
    };
    for line in &report {
        println!("  {line}");
        log::info!("{line}");
    }
    if let Err(e) = res {
        log::warn!("npc setup failed: {e}");
        println!("npcs: disabled ({e})");
        *npcs = None;
    }
}

/// Uploads the sim NPC model/texture to the renderer (the skinned mesh is
/// shared with the decorative system, which is off in sim mode). Disables the
/// sim NPC rendering (keeping the rest intact) when the setup fails.
fn attach_sim_view(
    renderer: &mut Renderer,
    sim_view: &mut Option<sim_view::SimNpcView>,
    assets: Option<&level::LevelAssets>,
    cancel: &startup::Cancel,
) {
    let Some(view) = sim_view.as_mut() else {
        return;
    };
    let mut report = Vec::new();
    let res = view.attach(
        renderer, assets.and_then(|a| a.textures.get(a.primary_texture)), &mut report, cancel,
    );
    for line in &report {
        println!("  {line}");
        log::info!("{line}");
    }
    if let Err(e) = res {
        log::warn!("sim npc setup failed: {e}");
        println!("sim npcs: disabled ({e})");
        *sim_view = None;
    }
}

/// Uploads the HUD weapon viewmodel mesh + texture into `HudLayer::Weapon`
/// (plan 48, wave 2B); disables the viewmodel (keeping the rest intact) when
/// the upload fails. No-op without `--viewmodel`.
fn local_motion_sample(
    p: &player::PlayerSystem,
    sim: Option<&sim_app::SimRuntime>,
) -> (gwe_sound::PlayerState, f64, camera_motion::MotionSample) {
    let motion = camera_motion::motion_sample(p);
    let sample = p.physics_world(sim.map(|rt| &rt.sim.physics))
        .map_or(motion, |world| motion.checked(p, world));
    (audio_app::player_state(p), p.controller.gait_cycles_at(p.alpha()), sample)
}

/// Physics world for the laser sight ray (`--laser`, plan 48 §4.1): the shared
/// `--sim` world when present, else the player's own level world; the local
/// player's capsule is excluded so the ray never hits the shooter. `None`
/// without a physics world (the laser then clears its dot, status `NoWorld`).
fn laser_world<'a>(
    sim: Option<&'a sim_app::SimRuntime>,
    player: Option<&'a player::PlayerSystem>,
) -> Option<viewmodel_app::LaserWorld<'a>> {
    match (sim, player) {
        (Some(rt), pl) => Some(viewmodel_app::LaserWorld {
            world: &rt.sim.physics,
            exclude_character: pl.map(|p| p.character),
        }),
        (None, Some(pl)) => pl
            .physics_world(None)
            .map(|w| viewmodel_app::LaserWorld {
                world: w,
                exclude_character: Some(pl.character),
            }),
        _ => None,
    }
}

fn attach_viewmodel(
    renderer: &mut Renderer,
    viewmodel: &mut Option<viewmodel_app::ViewModelApp>,
) {
    let Some(vm) = viewmodel.as_mut() else {
        return;
    };
    if let Err(e) = vm.attach(renderer) {
        log::warn!("viewmodel attach failed: {e}");
        println!("viewmodel: disabled ({e})");
        *viewmodel = None;
    }
}

/// Uploads the left hand / offhand mesh + texture into `HudLayer::Offhand`
/// (plan 48, wave 2C-2); disables the offhand (keeping the rest intact) when
/// the upload fails. No-op without `--viewmodel-left` / `--hud-item-left`.
fn attach_offhand(
    renderer: &mut Renderer,
    offhand: &mut Option<viewmodel_app::OffhandApp>,
) {
    let Some(oh) = offhand.as_mut() else {
        return;
    };
    if let Err(e) = oh.attach(renderer) {
        log::warn!("offhand attach failed: {e}");
        println!("offhand: disabled ({e})");
        *offhand = None;
    }
}

/// Uploads the first-person body mesh + texture into `HudLayer::Body`
/// (plan 48, wave 2C); disables the body rig (keeping the rest intact) when
/// the upload fails. No-op without `--body-rig`.
fn attach_body(renderer: &mut Renderer, body: &mut Option<body_app::BodyApp>) {
    let Some(b) = body.as_mut() else {
        return;
    };
    if let Err(e) = b.attach(renderer) {
        log::warn!("body rig attach failed: {e}");
        println!("body rig: disabled ({e})");
        *body = None;
    }
}

/// First-person camera position for the sim-driven NPC selection: the player
/// eye when play mode is active, otherwise the level focus centre.
#[allow(dead_code)]
fn camera_point(player: &Option<player::PlayerSystem>, focus: Option<ViewFocus>) -> glam::Vec3 {
    match player {
        Some(p) => p.controller.eye(),
        None => focus.unwrap_or_default().center,
    }
}

/// Deterministic synthetic player input for automated network runs (`--net-auto-move`):
/// walks forward with run held, strafes periodically and jumps once per 3 s window.
fn net_auto_input(tick: u64, charged: bool) -> player::PlayerInput {
    player::synthetic_input(tick, charged)
}

// ---------------------------------------------------------------------------
// Plan 90 (90A): exit reason / exit-save policy (L1) and run outcome (L2)
// ---------------------------------------------------------------------------

/// Exit code of a strict run whose requested world (level / game mode) could
/// not be established before the window or renderer was created (plan 90 L2).
const STRICT_LEVEL_EXIT_CODE: i32 = 2;

/// Why a run ended (plan 90 L1): the exit-save policy and the final
/// `run-outcome:` line are decided by the reason, not by "the process
/// returned".
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ExitReason {
    /// Requested `--frames` reached or the console `quit` command.
    Normal,
    /// The window was closed by the user / OS (`CloseRequested`).
    WindowClose,
    /// The user left with Escape / a Lua UI exit action.
    Escape,
    /// Start-up was cancelled before the first presented frame.
    Cancelled,
    /// A fatal error ended the run (network, surface acquire, interrupted
    /// present, window init, ...).
    Fatal,
}

impl ExitReason {
    /// Stable short name used in logs / diagnostics.
    fn as_str(self) -> &'static str {
        match self {
            ExitReason::Normal => "normal",
            ExitReason::WindowClose => "window-close",
            ExitReason::Escape => "escape",
            ExitReason::Cancelled => "cancelled",
            ExitReason::Fatal => "fatal",
        }
    }

    /// Normalises a user exit before the world is established (no presented
    /// frame yet: before the window, between the window and the first frame,
    /// or right after the world publication): a close / Escape during
    /// start-up is a cancellation, never a normal export (plan 90 L1).
    fn effective(self, world_established: bool) -> Self {
        match self {
            ExitReason::Normal | ExitReason::WindowClose | ExitReason::Escape
                if !world_established =>
            {
                ExitReason::Cancelled
            }
            other => other,
        }
    }
}

/// Whether the exit `--save <slot>` may write a new snapshot into the main
/// slot (plan 90 L1).
#[derive(Clone, Debug, PartialEq, Eq)]
enum ExitSaveDecision {
    /// Write the `--save <slot>` snapshot as before.
    Write,
    /// Do not write a new snapshot; the string is the diagnostic reason.
    Skip(String),
}

/// Exit-save policy (plan 90 L1): a cancelled start, an unestablished world
/// (no presented frame) and a fatal error forbid a new snapshot in the main
/// slot; a normal user exit with an established world writes as before.
fn exit_save_decision(
    reason: ExitReason,
    world_established: bool,
    already_saved: bool,
) -> ExitSaveDecision {
    if already_saved {
        return ExitSaveDecision::Skip(
            "an exit save was already handled on this run".to_string(),
        );
    }
    match reason.effective(world_established) {
        ExitReason::Fatal => ExitSaveDecision::Skip(
            "fatal error exit: no new snapshot is written to the main slot".to_string(),
        ),
        ExitReason::Cancelled => ExitSaveDecision::Skip(
            "cancelled before the first presented frame on the current surface: no new snapshot is written to the main slot"
                .to_string(),
        ),
        ExitReason::Normal | ExitReason::WindowClose | ExitReason::Escape => {
            if world_established {
                ExitSaveDecision::Write
            } else {
                ExitSaveDecision::Skip(
                    "world not established (no presented frame): no new snapshot is written to the main slot"
                        .to_string(),
                )
            }
        }
    }
}

/// One-shot exit-save gate of a run (plan 90 L1): the policy is decided once;
/// a repeated Close / finish never writes the slot a second time.
#[derive(Clone, Debug, Default)]
struct ExitSaveGate {
    decided: bool,
}

impl ExitSaveGate {
    fn decide(&mut self, reason: ExitReason, world_established: bool) -> ExitSaveDecision {
        if self.decided {
            return ExitSaveDecision::Skip(
                "exit save already handled for this run; repeated close ignored".to_string(),
            );
        }
        self.decided = true;
        exit_save_decision(reason, world_established, false)
    }
}

/// Result of the exit-save step of one windowed run.
#[derive(Debug, Default)]
struct ExitSaveOutcome {
    /// Report of the mandatory `--save <slot>` write (`None` when skipped).
    report: Option<save_app::SaveReport>,
    /// Set when the policy refused a new snapshot and a slot was requested.
    skipped: Option<String>,
    /// Error of the mandatory save (the previous slot file stays intact).
    error: Option<String>,
    /// Failed background writes flushed at exit.
    flush_failed: u64,
    /// Slots still pending when the bounded exit wait expired.
    flush_pending: Vec<String>,
}

/// Applies the exit-save policy to the store (plan 90 L1): `Write` performs
/// the mandatory `--save <slot>` write and waits for it; `Skip` never touches
/// the main slot; in both cases already accepted background writes finish
/// with the bounded wait of [`save_app::SaveStore::flush_saves_bounded`].
fn run_exit_save(
    store: &mut save_app::SaveStore,
    slot: Option<&str>,
    inputs: &save_app::SaveInputs<'_>,
    decision: &ExitSaveDecision,
) -> ExitSaveOutcome {
    let mut outcome = ExitSaveOutcome::default();
    let deadline = Instant::now() + std::time::Duration::from_millis(save_app::EXIT_FLUSH_TIMEOUT_MS);
    match decision {
        ExitSaveDecision::Write => {
            if let Some(slot) = slot {
                match save_app::save_mandatory_and_wait(store, slot, inputs) {
                    Ok(report) => outcome.report = Some(report),
                    Err(e) => outcome.error = Some(e),
                }
            }
        }
        ExitSaveDecision::Skip(why) => {
            if slot.is_some() {
                outcome.skipped = Some(why.clone());
            }
        }
    }
    let (stats, pending) = store.flush_saves_bounded(deadline.saturating_duration_since(Instant::now()));
    outcome.flush_failed = stats.failed;
    outcome.flush_pending = pending;
    outcome
}

/// Records the first error of a run and keeps it in diagnostics: later
/// errors (or a failed exit save after a fatal error) never overwrite it
/// (plan 90 L1).
fn record_first_error(slot: &Rc<RefCell<Option<String>>>, message: String) {
    let mut current = slot.borrow_mut();
    if current.is_none() {
        *current = Some(message);
    } else {
        log::error!("additional error after the first one: {message}");
    }
}

/// What the command line requires before any resource is read (plan 90 L2).
#[derive(Clone, Debug, PartialEq, Eq)]
struct RunRequirements {
    /// `--level <name>` explicitly requested (`None` = default selection).
    explicit_level: Option<String>,
    /// `--test-scene`: the procedural diagnostic scene is the deliberate mode.
    diagnostic_scene: bool,
    /// `--play` / `--sim` / `--free-cam`: the command drives the game world.
    game_mode: bool,
    /// `--allow-fallback`: a failed level load may render the diagnostic scene.
    allow_fallback: bool,
    /// Strict: a missing requested world fails with exit code 2 before the
    /// window / renderer exists (never silently falls back).
    strict: bool,
}

impl RunRequirements {
    /// Derives the run requirements from the parsed command line (plan 90
    /// L2), before any resource (level, shaders, configs) is read.
    fn from_config(cfg: &Config) -> Self {
        let explicit_level = cfg.level.clone();
        let diagnostic_scene = cfg.test_scene;
        let game_mode = cfg.play || cfg.sim || cfg.free_cam;
        let needs_world = explicit_level.is_some()
            || game_mode
            || cfg.save.is_some()
            || cfg.load.is_some()
            || cfg.save_menu
            || cfg.net_host
            || cfg.net_connect.is_some();
        let strict = !diagnostic_scene && needs_world && !cfg.allow_fallback;
        Self {
            explicit_level,
            diagnostic_scene,
            game_mode,
            allow_fallback: cfg.allow_fallback,
            strict,
        }
    }

    /// Label reported as `requested_level` in the `run-outcome:` line.
    fn requested_level_label(&self) -> Option<String> {
        if let Some(level) = &self.explicit_level {
            Some(level.clone())
        } else if self.diagnostic_scene {
            None
        } else {
            Some("default".to_string())
        }
    }
}

/// Reaction to a failed level load (plan 90 L2).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MissingLevelAction {
    /// Render the procedural diagnostic scene (`outcome=fallback`).
    DiagnosticFallback,
    /// Strict: exit with [`STRICT_LEVEL_EXIT_CODE`] before the window.
    StrictFailure,
}

/// A requested level / game that cannot be loaded is an error in strict
/// mode; only an explicit `--test-scene`, `--allow-fallback` or a bare
/// render-only run keeps the diagnostic procedural scene.
fn missing_level_action(req: &RunRequirements) -> MissingLevelAction {
    if req.strict {
        MissingLevelAction::StrictFailure
    } else {
        MissingLevelAction::DiagnosticFallback
    }
}

/// Outcome value of the `run-outcome:` line (plan 90 L2).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RunOutcomeKind {
    /// The requested world and mode ran.
    Ok,
    /// The procedural diagnostic scene replaced a failed level load.
    Fallback,
    /// Exit before the first presented frame (cancelled start).
    Cancelled,
    /// Error (fatal exit, strict missing world, ...).
    Fatal,
}

impl RunOutcomeKind {
    fn as_str(self) -> &'static str {
        match self {
            RunOutcomeKind::Ok => "ok",
            RunOutcomeKind::Fallback => "fallback",
            RunOutcomeKind::Cancelled => "cancelled",
            RunOutcomeKind::Fatal => "fatal",
        }
    }
}

/// Final outcome of a run from its error flag, fallback state and exit
/// reason (plan 90 L2).
fn final_run_outcome(
    error: bool,
    fallback: bool,
    exit_reason: Option<ExitReason>,
) -> RunOutcomeKind {
    if error || matches!(exit_reason, Some(ExitReason::Fatal)) {
        RunOutcomeKind::Fatal
    } else if matches!(exit_reason, Some(ExitReason::Cancelled)) {
        RunOutcomeKind::Cancelled
    } else if fallback {
        RunOutcomeKind::Fallback
    } else {
        RunOutcomeKind::Ok
    }
}

/// Run counters and state shared between `main`, the headless loop and the
/// window handler (plan 90 L1/L2).
#[derive(Clone, Debug, Default)]
struct RunStatus {
    travel_level: Option<String>,
    /// Presented frames of this run.
    frames_presented: u64,
    /// The player mode was active.
    player: bool,
    /// The world simulation was active.
    sim: bool,
    /// A Lua UI pass was loaded.
    lua: bool,
    /// Exit reason of a windowed run (`None` until it ends).
    exit_reason: Option<ExitReason>,
}

/// Values of the machine-readable `run-outcome:` summary line.
#[derive(Clone, Debug, PartialEq, Eq)]
struct RunOutcomeLine {
    requested_level: Option<String>,
    actual_level: Option<String>,
    fallback_reason: Option<String>,
    player: bool,
    sim: bool,
    lua: bool,
    frame_count: u64,
    outcome: RunOutcomeKind,
}

/// JSON string literal (minimal escaping for the `run-outcome:` line).
fn json_string(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    for ch in value.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// JSON value of an optional string (`null` or a quoted string).
fn json_opt_string(value: Option<&str>) -> String {
    match value {
        Some(value) => json_string(value),
        None => "null".to_string(),
    }
}

impl RunOutcomeLine {
    /// One machine-readable line: `run-outcome: {json}` with the fields
    /// `requested_level`, `actual_level`, `fallback_reason`, `player`, `sim`,
    /// `lua`, `frame_count` and `outcome` (plan 90 L2).
    fn line(&self) -> String {
        format!(
            "run-outcome: {{\"requested_level\":{},\"actual_level\":{},\"fallback_reason\":{},\"player\":{},\"sim\":{},\"lua\":{},\"frame_count\":{},\"outcome\":\"{}\"}}",
            json_opt_string(self.requested_level.as_deref()),
            json_opt_string(self.actual_level.as_deref()),
            json_opt_string(self.fallback_reason.as_deref()),
            self.player,
            self.sim,
            self.lua,
            self.frame_count,
            self.outcome.as_str()
        )
    }
}

/// Prints and logs the final `run-outcome:` line (plan 90 L2).
fn emit_run_outcome(
    requirements: &RunRequirements,
    actual_level: Option<&str>,
    fallback_reason: Option<&str>,
    status: &RunStatus,
    outcome: RunOutcomeKind,
) {
    let line = RunOutcomeLine {
        requested_level: requirements.requested_level_label(),
        actual_level: actual_level.map(str::to_owned),
        fallback_reason: fallback_reason.map(str::to_owned),
        player: status.player,
        sim: status.sim,
        lua: status.lua,
        frame_count: status.frames_presented,
        outcome,
    }
    .line();
    println!("{line}");
    log::info!("{line}");
}

fn run_headless(
    cfg: &Config,
    mut transitions: Option<transition_probe::Tracker>,
    assets: Option<Arc<level::LevelAssets>>,
    mut prop: Option<moving_prop::Props>,
    mut display: Box<DisplayAssets>,
    mut weapon: Option<weapon_app::WeaponApp>,
    mut sim: Option<sim_app::SimRuntime>,
    mut player: Option<player::PlayerSystem>,
    mut ui_lua: Option<ui_lua_app::LuaUiApp>,
    mut net: Option<net_app::NetSession>,
    cvars: gwe_core::SharedCVars,
    items: Option<items_app::ItemsApp>,
    save_store: &mut save_app::SaveStore,
    status: &Rc<RefCell<RunStatus>>,
) -> Result<(), String> {
    let mut cutaway = cutaway_app::CutawayApp::new(cfg.cutaway_entities.clone());
    // Presentational time of the cutaway scheduler: the fixed headless step,
    // never the freezeable animation / weather clock (plan 97 T1).
    let mut cutaway_clock = cutaway_app::PresentationClock::default();
    let instance = WgpuInstance::with_backend(cfg.backend).map_err(rerr)?;
    let device: Arc<dyn Device> = Arc::from(
        instance
            .open_device(None, &DeviceDesc { rt_profile: Some(cfg.rt_profile), ..Default::default() })
            .map_err(rerr)?,
    );
    log_device(&*device);
    // Plan 94 D2: the real device limits are checked against the requested
    // size and every frame target before the renderer is created.
    let (render_w, render_h) =
        fit_render_size(cfg, &*device, RunRequirements::from_config(cfg).strict)?;
    let mut renderer = new_game_renderer(
        cfg,
        device.clone(),
        RendererConfig {
            width: render_w,
            height: render_h,
            surface_format: None,
            hdr: cfg.hdr,
        },
    )
    .map_err(rerr)?;
    // Shadow maps / tone mapping flags (`--shadows`, `--tonemap`, ...):
    // disabled + default tonemap leaves the frame unchanged.
    apply_render_options(&mut renderer, cfg);
    let mut optic_runtime = cfg.optic_targets.then(|| cvars_runtime::RuntimeCvars::new(&cvars));
    let mut weather_cursor = CampaignWeather::default();
    let mut weather_rt = weather_app::WeatherRuntime::new(cfg);
    weather_rt.climate.tracks = renderer.snow_tracks();
    if let Some(pl) = player.as_mut().filter(|_| net.is_none()) {
        pl.set_snow_tracks(renderer.snow_tracks());
    }
    if let Some(pl) = player.as_mut() {
        pl.controller.set_step_length(cvars_app::lock(&cvars).get_f32("g_step_length")
            .unwrap_or(player::DEFAULT_STEP_LENGTH));
    }
    let weather_opts = cvars_app::weather_from_cvars(&cvars_app::lock(&cvars));
    let weather_opts_rev = 1u64;
    let weather_generation = 0u64;
    print_render_options(cfg, &renderer);

    let mut focus = upload_scene(
        &mut renderer, cfg, assets.as_deref(), &mut display, &startup::Cancel::default(),
    )?;
    let DisplayAssets {
        mut npcs, mut sim_view, mut viewmodel, mut offhand, mut body, mut ui, mut details,
    } = *display;
    let mut neighbors = neighbors::Neighbors::new(cfg, assets.as_deref());
    let mut items = items;
    let mut journey = journey::Journey::default();
    let mut route = cfg.travel_route.iter().peekable();
    let mut switched_count = 0;
    let mut route_selected = None;
    let mut route_eligible = None;
    const TRAVEL_WINDOW: usize = 30;
    let mut travel_frames = [0.0f64; TRAVEL_WINDOW];
    let mut travel_samples = 0usize;
    let travel_world = cfg.level_transitions.then(journey::Mount::new);
    let mut route_frame = 0;
    let mut npc_trip=cfg.npc_travel.clone();
    let mut cull = cull::CullContext::from_scene(
        assets.as_deref(), renderer.views(), items.as_ref(), cfg,
    );
    print_cull_mode(&cull, cfg);
    // CPU copies are no longer needed once uploaded.
    drop(assets);

    let mut water_route = cfg.stress_water;
    let platform = if cfg.stress_platform {
        stress_platform::validate(cfg)?;
        if body.is_none() {
            return Err("platform: missing body rig".into());
        }
        let pl = player.as_mut().ok_or("platform: missing player")?;
        Some(stress_platform::Platform::attach(pl, &mut renderer)?)
    } else {
        None
    };
    let mut trace_audio = audio_app::AudioApp::headless_trace(&cfg.root, cfg.no_audio, weapon.as_ref().map(weapon_app::WeaponApp::shot_samples));
    let mut trace_shots = trace_audio.is_some().then(sim_app::ShotFrame::default);
    let start = Instant::now();
    let mut frames_done = 0u64;
    let mut motion = camera_motion::Motion::default();
    let mut fire_camera = fire_feedback::Feedback::default();
    let mut actor_views = world_view::WorldViewStore::new(1);
    let mut client_corpses = moving_prop::ragdolls::Ragdolls::default();
    let mut remote_npc_world = world_view::RemoteNpcWorld::new(
        &cfg.root, cfg.net_connect.is_some() && world_view::equipment_enabled(true),
    );
    let mut npc_snow = npc_snow::NpcSnow::default();
    let mut stress = stress::Replay::open(cfg)?;
    let mut last_frame = Instant::now();
    // Deterministic headless stepping: one sim tick and one player step per frame.
    let fixed_dt = 1.0f32 / 60.0;
    let mut sim_ticks = 0u64;
    let mut autosave_timer = save_app::AutosaveTimer::new();
    let mut autosave_secs = 0.0f32;
    loop {
        let frame_started = Instant::now();
        if cfg.frames > 0 && frames_done >= cfg.frames {
            if switched_count < cfg.travel_route.len() {
                return Err(format!("only {switched_count} of {} transitions committed", cfg.travel_route.len()));
            }
            break;
        }
        let services = gwe_profiler::zone!("frame/services");
        // Network session poll (wave 21C): non-blocking handshake / ping-pong /
        // status; a fatal error (handshake rejected, host lost) stops the run.
        if let Some(session) = net.as_mut() {
            if sim.is_some() || journey.packing() { session.poll_for_world(); } else { session.poll(); }
            if !cfg.level_transitions && session.travel_target().is_some(){session.travel_abort();}
            if let Some(err) = session.take_fatal() {
                session.shutdown();
                // Accepted background writes still finish with the bounded
                // exit wait before the fatal error leaves (plan 90 L1).
                let (_, pending) = save_store.flush_saves_bounded(
                    std::time::Duration::from_millis(save_app::EXIT_FLUSH_TIMEOUT_MS),
                );
                if !pending.is_empty() {
                    log::warn!(
                        "exit: pending background write(s) still open after the bounded wait: {}",
                        pending.join(", ")
                    );
                }
                return Err(err);
            }
        }
        if let (Some(session), Some(items)) = (net.as_mut(), items.as_mut()) {
            while let Some(spawn) = session.take_picked_grenade() {
                let visuals = items.hide_picked_grenade(spawn);
                cull::CullContext::picked(cull.as_mut(), &visuals);
            }
        }
        if let Some(session) = net.as_mut().filter(|_| sim.is_none() && !journey.packing()) {
            let picked = session.service_world(None);
            cull::CullContext::picked(cull.as_mut(), &picked);
        }
        if let Some(lua_ui) = ui_lua.as_mut() {
            if let Some(hud) = lua_ui.hud_mut() {
                hud.set_net_indicator(net.as_ref().and_then(|session| session.net_indicator()));
                hud.set_grenade_stock(net.as_ref().and_then(|session| session.grenade_stock()));
            }
            lua_ui.pump_net();
        }
        drop(services);
        if let Some(world) = travel_world.as_ref() {
            let warm = cvars_app::world_preload_neighbors(&cvars_app::lock(&cvars)) == 2;
            if frames_done >= route_frame && route.peek().is_some() && !journey.busy() {
                route_eligible.get_or_insert(frame_started);
            }
            if frames_done >= route_frame
                && !journey.busy()
                && net.as_ref().is_none_or(|s|s.role()!=net_app::NetRole::Host || s.travel_peer_count()>=cfg.travel_wait_peers)
                && (!warm || route.peek().is_some_and(|n| neighbors.ready(n)) || frames_done - route_frame > 12000)
            {
                if let Some(n) = route.next() {
                    let t = transitions.as_mut().ok_or("missing transition graph")?;
                    route_selected = Some(Instant::now());
                    t.select_link(n)?;
                }
            }
            if let Some(epoch) = journey.poll(
                &mut neighbors,
                journey::Active {
                    net: net.as_mut(),
                    campaign_fx: None,
                    dialogs: None,
                    player: &mut player,
                    sim: &mut sim,
                    props: &mut prop,
                    items: &mut items,
                    cull: &mut cull,
                    focus: &mut focus,
                    tracker: &mut transitions,
                    renderer: &mut renderer,
                    store: save_store,
                    world: world.0,
                    details: &mut details,
                },
            ) {
                route_frame = frames_done + 30;
                motion = Default::default();
                actor_views.begin_epoch(epoch);
                status.borrow_mut().travel_level = save_store.level().map(str::to_owned);
                switched_count += 1;
                travel_samples = TRAVEL_WINDOW;
                let tick = sim.as_ref().map_or(0, |rt| rt.ticks());
                autosave_timer.reset_world(tick);
                if let Some(w) = weapon.as_mut() {
                    w.begin_world(tick, sim.as_ref().map_or(0., |rt| rt.accumulator()))?;
                }
            }
        }
        if journey.packing() {
            // Keep submitting the last published scene while the immutable source tick is owned by the packer.
            renderer.frame(None).map_err(rerr)?;
            continue;
        }
        if let Some((indices,dest))=npc_trip.take(){
            let index = indices[0];
            if indices.len()>1 {
                sim.as_mut().ok_or("missing simulation")?.sim.form_travel_party(&indices)?;
            }
            journey.traffic.send(sim.as_mut().ok_or("missing simulation")?,transitions.as_ref().ok_or("missing graph")?,index,&dest,save_store)?;
        }
        let _zframe = gwe_profiler::zone!("frame");
        // 1) World schedule (plan 62 §4 T1): the world clock is the single owner
        // of the fixed-step decision, exactly as in the windowed loop. The
        // deterministic fixed frame delta goes in; the exact step count and tick
        // numbers come out. The phases run in the same order as the window:
        // player/actions first, then the world physics, then the publication.
        // Match windowed epoch changes: show the arrival before advancing
        // either clock. Never charge old-world time to the new simulation.
        let phase = || (travel_samples != 0).then(Instant::now);
        let installed = phase();
        let world_dt = if travel_samples == TRAVEL_WINDOW { 0.0 } else { fixed_dt };
        let plan = sim.as_mut().map(|rt| rt.schedule_frame(world_dt, false));
        // 2) player physics step (headless has no keyboard: default input; the
        // `--net-auto-move` automation drives a synthetic walk/jump through the
        // network player path).
        let pl_input = if let Some(replay) = stress.as_mut() {
            let rt = sim.as_ref().ok_or("stress run missing simulation")?;
            let pl = player.as_mut().ok_or("stress run missing player")?;
            replay.input(rt.ticks(), pl, &cvars)?
        } else {
            player::PlayerInput::default()
        };
        let mut prop_steps = 0;
        let automatic = (cfg.net_auto_move && stress.is_none()).then_some(cfg.charged_jump);
        let predicted = net.as_ref().is_some_and(|s| s.role() == net_app::NetRole::Client);
        if predicted {
            player_frame::receive_props(net.as_mut(), prop.as_mut(), player.as_mut(), items.as_ref().map(items_app::ItemsApp::actor))?;
        }
        let environment = items.as_ref().filter(|_| net.is_none()).map(items_app::ItemsApp::environment);
        if cfg.prepare_local_ice {
            weather_rt.prepare_local_ice(&cvars, renderer.is_underground());
        }
        if let Some(route) = &mut water_route {
            route.place(frames_done + 1, &weather_rt.climate.tracks, player.as_mut(), sim.as_mut(), prop.as_mut())?;
        }
        if let Some(pl) = player.as_mut().filter(|_| sim.is_none() || predicted) {
            pl.automate(automatic);
            let _z = gwe_profiler::zone!("frame/player");
            let shared = sim.as_mut().map(|rt| &mut rt.sim.physics);
            if let Some(deck) = &platform {
                deck.frame(pl, &mut renderer, frames_done, fixed_dt)?;
            }
            let result = player_frame::advance_with_environment(
                pl, net.as_mut(), &pl_input, world_dt, false, shared, environment.as_ref(),
            );
            prop_steps = result.as_ref().copied().unwrap_or(0);
            if let Err(e) = result {
                if stress.is_some() {
                    return Err(format!("stress player move failed: {e}"));
                }
                log::warn!("player move failed: {e}");
            }
        }
        // 3) world simulation: exactly the scheduled ticks, then replication
        // (the same order as the windowed loop's world phase).
        if let (Some(rt), Some(plan)) = (sim.as_mut(), plan) {
            // Advance the shared pools once before any NPC or player spawns.
            renderer.advance_bullet_fx(fixed_dt);
            let mut fx = weapon_app::RendererFx::new(&mut renderer);
            let input = player_frame::WorldInput {
                prop: prop.as_mut(),
                player: player.as_mut().filter(|_| !predicted),
                actor: items.as_ref().map(items_app::ItemsApp::actor),
                host: net.as_mut().filter(|_| !predicted),
                cull: cull.as_mut(),
                environment: environment.as_ref(),
                input: pl_input,
                auto: automatic,
            };
            let ran = rt.run_ticks(&plan, Some(input), trace_shots.as_mut(), Some(&mut fx))?;
            sim_ticks += ran as u64;
            if let Some(replay) = stress.as_mut() {
                replay.after_tick(rt.ticks(), ran as u64)?;
            }
        }
        let simulated = phase();
        // Autosave (44D): due on the simulation tick interval (`save_autosave`
        // cvar; 0 = off). Saving is a pure I/O side effect — the simulation
        // continuation stays bit-identical (see `save_app::autosave`).
        if frames_done % 60 == 0 {
            autosave_secs = save_app::autosave_interval_secs(&cvars);
        }
        if autosave_secs > 0.0 {
            let _z = gwe_profiler::zone!("frame/autosave");
            let tick = if sim.is_some() {
                sim_ticks
            } else {
                frames_done + 1
            };
            let inputs = save_app::SaveInputs {
                renderer: Some(&renderer),
                props: prop.as_ref(),
                sim: sim.as_ref(),
                player: player.as_ref(),
                items: items.as_ref(),
                ui_lua: ui_lua.as_ref(),
                cvars: &cvars,
            };
            let busy = ui_lua.as_ref().map_or(false, |ui| ui.save_menu_open());
            // Background write (plan 53 S1): the frame only captures + encodes;
            // the result is printed when the completion mailbox is drained
            // below (the IO thread also logs it).
            match save_app::autosave_with_sync(
                save_store,
                &mut autosave_timer,
                autosave_secs,
                tick,
                busy,
                &inputs,
                || weather_rt.sync_state(&cvars),
            ) {
                save_app::AutosaveOutcome::Queued(job) => {
                    let line = format!(
                        "autosave: slot '{}' queued ({} B, tick {}, {:.2} ms build + {:.2} ms encode + {:.2} ms submit)",
                        job.slot, job.bytes, job.metadata.tick, job.build_ms, job.encode_ms, job.submit_ms
                    );
                    println!("{line}");
                    log::info!("{line}");
                }
                save_app::AutosaveOutcome::Saved(Ok(report)) => {
                    let line = format!(
                        "autosave: slot '{}' written ({} B, tick {})",
                        report.slot, report.bytes, report.metadata.tick
                    );
                    println!("{line}");
                    log::info!("{line}");
                }
                save_app::AutosaveOutcome::SubmitFailed(error) => {
                    let line = format!("autosave: slot '{}' failed: {error}", save_app::AUTOSAVE_SLOT);
                    eprintln!("{line}");
                    log::warn!("{line}");
                }
                _ => {}
            }
            for event in save_store.take_save_events() {
                if event.is_written() {
                    println!("{}", event.line());
                } else {
                    eprintln!("{}", event.line());
                }
            }
        }
        let camera_zone = gwe_profiler::zone!("frame/camera");
        // 3) camera views.
        let visual_elapsed = cfg.visual_cadence.as_ref().map_or(0., |c| c.elapsed(frames_done + 1));
        let t = cfg.fixed_time.map_or_else(|| start.elapsed().as_secs_f32(), |t| {
            (t as f64 + visual_elapsed) as f32
        });
        // Wave 20B animation clock: cloud scroll, water scroll, rain phase.
        renderer.set_time(t);
        renderer.set_water_contact(player.as_ref().and_then(player::PlayerSystem::water_contact));
        if let Some(p) = &mut prop {
            player_frame::render_props(p, &mut renderer, player.as_mut(), sim.as_mut(), prop_steps, predicted).map_err(|e| format!("moving prop: {e}"))?;
        }
        if let Some(route) = &water_route {
            route.trace(frames_done + 1, &weather_rt.climate.tracks, player.as_mut(), sim.as_mut());
        }
        {
            // Deterministic headless stepping: fixed 1/60 s per frame (the
            // `--fixed-time` clock only freezes renderer animation visuals).
            let stamp = sim.as_ref().map(campaign_stamp);
            if let Some(ui) = ui_lua.as_ref() {
                ui.lua_dialogs().advance_quest_clock(stamp.map(|(_, ms)| ms));
            }
            let dt_weather = weather_cursor.advance(stamp, fixed_dt);
            weather_rt.climate.stamp = stamp;
            save_store.apply_runoff_restore(&mut renderer, &cvars);
            weather_rt.frame(
                &mut renderer,
                &cvars,
                t,
                dt_weather,
                &weather_opts,
                weather_opts_rev,
                weather_generation,
            );
        }
        if let Some(pl) = player.as_ref() {
            let v = pl.controller.player.position;
            neighbors.frame(cvars_app::world_preload_neighbors(&cvars_app::lock(&cvars)), glam::Vec3::new(v.x,v.y,v.z), &device);
            if let Some(t) = transitions.as_mut() {
                let v = pl.controller.player.position;
                t.sample([v.x, v.y, v.z]);
            }
            pl.apply_views(renderer.views_mut(), focus.unwrap_or_default());
        } else {
            match focus {
                Some(focus) => animate_views(renderer.views_mut(), focus, t),
                None => animate_default_views(renderer.views_mut(), t),
            }
        }
        if let Some(strength) = cfg.camera_motion.filter(|_| cfg.camera.is_none()) {
            let sample = player.as_ref().map(|p| local_motion_sample(p, sim.as_ref()));
            motion.apply(renderer.views_mut(), sample, 0, fixed_dt, cfg.viewmodel_aim, strength);
        }
        if let Some(wind) = cfg.wind_sweep {
            let mut rain = renderer.rain();
            (rain.wind_velocity, rain.wind_direction) = wind.sample(visual_elapsed);
            renderer.set_rain(rain);
        }
        let pose = match (cfg.camera, cfg.camera_sweep) {
            (Some(start), Some(sweep)) => Some(match &cfg.visual_cadence {
                Some(c) => c.pose(sweep, start, frames_done + 1),
                None => sweep.sample(start, frames_done + 1),
            }),
            (start, _) => start,
        };
        apply_camera_override(renderer.views_mut(), pose);
        let mut optic_visible = false;
        if let Some(vm) = viewmodel.as_mut() {
            let pip = optic_runtime.as_mut().is_some_and(|rt| {
                rt.apply(&cvars, &mut renderer, details.as_mut(), cfg);
                rt.scopes_3d
            });
            let world = laser_world(sim.as_ref(), player.as_ref());
            let aim_visual = weapon.as_ref().map(weapon_app::WeaponApp::visual_frame);
            vm.prepare_aim(
                renderer.views(), false, aim_visual.is_some_and(|v| v.reload.is_some()), fixed_dt,
                viewmodel_app::near_wall::Source::Local(world.as_ref().map(|world| world.world)),
            );
            optic_visible = vm.prepare_optic(
                &mut renderer, pip, player.is_some(),
                aim_visual,
            );
            if let Some(hud) = ui_lua.as_mut().and_then(|ui| ui.hud_mut()) {
                hud.set_optic_visible(optic_visible);
            }
        }
        if let Some(far) = cfg.view_far {
            for v in renderer.views_mut() {
                v.camera.far = far;
            }
        }
        let local_shoot = weapon.as_mut().zip(player.as_ref()).and_then(|(weapon, player)| {
            let physics = player.physics_world(sim.as_ref().map(|rt| &rt.sim.physics))?;
            // Explicit camera probes use the original camera ray.
            let aim = if cfg.weapon_camera_ray {
                let cam = &renderer.views()[0].camera;
                weapon_app::WeaponAim {
                    origin: cam.position.to_array(),
                    direction: (cam.target - cam.position).normalize().to_array(),
                }
            } else {
                weapon_app::aim_from_player(player)
            };
            let schedule = plan.unwrap_or_else(|| weapon.standalone_schedule(fixed_dt, false));
            weapon.step_schedule(&schedule, weapon_app::WeaponInput { aiming: cfg.viewmodel_aim, ..Default::default() }, aim, physics, Some(player.character), |_| {});
            Some((schedule.steps, aim))
        });
        let visual = weapon.as_ref().map(weapon_app::WeaponApp::visual_frame);
        let strength = if visual.is_some() && pose.is_none() && !cfg.weapon_camera_ray
            && !cfg.viewmodel_aim && !optic_visible
            && !viewmodel.as_ref().is_some_and(|vm| vm.suppresses_fire_camera())
        {
            fire_feedback::strength(&cvars)
        } else {
            0.0
        };
        let viewport = renderer.primary_size();
        let world_epoch = sim.as_ref().map_or(0, |rt| rt.world_epoch());
        let (base_camera, crosshair_offset) = fire_camera.apply(
            renderer.views_mut(), viewport, visual, world_epoch, strength,
        );
        if let Some(hud) = ui_lua.as_mut().and_then(|ui| ui.hud_mut()) {
            hud.set_crosshair_offset(crosshair_offset);
        }
        drop(camera_zone);
        let before_publish = phase();
        let audio_epoch = actor_views.epoch();
        let published = sim.as_ref().map(|rt| {
            if actor_views.epoch() != rt.world_epoch() {
                actor_views.begin_epoch(rt.world_epoch());
            }
            actor_views.publish_world_with_listener(
                &rt.sim,
                1.0,
                player.as_ref().map(audio_app::listener_position),
            )
        });
        let audio_epoch = published.map_or(audio_epoch, |view| view.header().epoch);
        let remote_camps = net.as_ref().filter(|net| net.role() == net_app::NetRole::Client)
            .map(|net| (audio_epoch, net.remote_campfires()));
        let camps = remote_camps.map(|(_, camps)| camps)
            .or_else(|| published.map(world_view::WorldView::lit_campfires));
        renderer.set_campfire_lights(camps.into_iter().flatten().map(|fire| fire.position));
        let after_publish = phase();
        if let Some(audio) = trace_audio.as_mut() {
            let gait = player.as_ref().map(|p| (audio_epoch, p.controller.gait_cycles_at(p.alpha())));
            let materials = player.as_ref().map_or([None; 2], player::PlayerSystem::step_materials);
            let surfaces = audio_app::StepSurfaces {
                materials,
                snow: player.as_ref().map(player::PlayerSystem::step_snow).unwrap_or_default(),
                climate: &weather_rt.climate,
            };
            let flybys = trace_shots.as_mut().map(|shots| shots.take_flybys(world_epoch)).unwrap_or_default();
            let shots = trace_shots.as_mut().and_then(|shots| shots.take(world_epoch));
            audio.apply_combat_settings(&cvars);
            let pl_state = player.as_ref().map(audio_app::player_state);
            audio.frame(false, pl_state, gait, surfaces, shots, published, remote_camps);
            audio.update_swim(&cvars, false, pl_state,
                player.as_ref().is_some_and(player::PlayerSystem::swimming), audio_epoch);
            audio.play_flybys(&flybys);
        }

        // Audio samples the uncompressed surface of this contact first.
        npc_snow.frame(
            frames_done + 1,
            published,
            renderer.views().iter().find(|view| view.id == ViewId::PRIMARY)
                .map(|view| view.camera.position),
            &weather_rt.climate.tracks,
        );
        client_corpses.receive(net.as_mut());
        let remote_npcs = sim_view.as_ref().and_then(|_| remote_npc_world.update(net.as_ref()));
        let npc_world = remote_npcs.or(published);
        if let (Some(sv), Some(view)) = (sim_view.as_mut(), npc_world) {
            sv.follow_live_weapon(view, &mut renderer);
        }
        // 3b) per-view world culling (frustum + far distance).
        if let Some(c) = cull.as_mut() {
            if let Some(props) = &prop {
                c.follow_props(props);
            }
            c.update(&mut renderer);
        }
        // 3c) detail objects (grass / clutter): instances within the detail
        // radius of every view camera, with the grass trample footprints of
        // the player / simulated agents / decorative NPCs.
        if let Some(d) = details.as_mut() {
            let _z = gwe_profiler::zone!("frame/details");
            d.begin_tramplers(t);
            let cam = renderer
                .views()
                .first()
                .map(|v| v.camera.position.to_array())
                .unwrap_or([0.0; 3]);
            if let Some(pl) = player.as_ref() {
                let p = pl.controller.player.position;
                d.add_trampler([p.x, p.y, p.z], cam);
            }
            if sim_view.is_some() {
                if let Some(view) = published {
                    for p in view.agents().iter().filter_map(|agent| agent.ecs_center) {
                        d.add_actor_trampler(p.to_array(), cam);
                    }
                }
            } else if let Some(sys) = npcs.as_ref() {
                for p in sys.actor_positions() {
                    d.add_actor_trampler([p.x, p.y, p.z], cam);
                }
            }
            if let Err(e) = d.update(&mut renderer, t) {
                log::warn!("details update failed: {e}");
            }
        }
        let actors_zone = gwe_profiler::zone!("frame/actors");
        // 4) NPCs: sim-driven agents, or the decorative ring.
        let now = Instant::now();
        let dt = (now - last_frame).as_secs_f32().clamp(1.0e-4, 0.25);
        last_frame = now;
        let frame_no = frames_done + 1;
        let verbose = frame_no <= 2 || frame_no % 10 == 0 || cfg.frames == frame_no;
        if let Some(sv) = sim_view.as_mut() {
            let cull = sim_view::SimCull::from_primary(&renderer, cfg.sim_distance);
            let remote_actors = net.as_ref().map(|net| net.remote_views(net.session_ms())).unwrap_or_default();
            match sv.update_with_remote(
                npc_world.map_or(dt, |view| view.header().dt),
                npc_world,
                None,
                match net.as_ref().map(|n| n.role()) {
                    Some(net_app::NetRole::Host) => sim.as_ref().map(|rt| &rt.host_corpses),
                    Some(net_app::NetRole::Client) => Some(&client_corpses),
                    None => prop.as_ref().map(|p| &p.ragdolls),
                },
                &remote_actors,
                cull,
                &mut renderer,
            ) {
                Ok(st) => {
                    if verbose {
                        log::debug!(
                            "sim npcs: {} poses of {} agents (Primary: {} in cone, {} distance-culled, {} frustum-culled) | {} batch upload | sample {:.4} ms | upload {:.4} ms | prep {:.4} ms",
                            st.count,
                            st.total_agents,
                            st.in_cone,
                            st.culled_distance,
                            st.culled_frustum,
                            st.draw_calls,
                            st.sample_ms,
                            st.upload_ms,
                            st.prep_ms()
                        );
                    }
                }
                Err(e) => log::warn!("sim npc update failed: {e}"),
            }
        } else if let Some(sys) = npcs.as_mut() {
            // The decorative actors also need a deterministic pose sequence
            // for fixed-clock headless captures. Retain motion across frames
            // to exercise reprojection, just like the simulation above.
            let pose_dt = if cfg.fixed_time.is_some() { fixed_dt } else { dt };
            match sys.update(pose_dt, &mut renderer) {
                Ok(st) => {
                    if verbose {
                        log::debug!(
                            "npcs: {} actors | sample {:.4} ms | palette upload {:.4} ms | prep {:.4} ms",
                            st.count,
                            st.sample_ms,
                            st.upload_ms,
                            st.prep_ms()
                        );
                    }
                }
                Err(e) => log::warn!("npc update failed: {e}"),
            }
        }
        drop(actors_zone);
        // 2d) cutaway occlusion (plan 39, plan 97 T2): after the character
        // pass, so targets come from the models actually rendered this frame
        // (no-op while `cutaway = 0`).
        {
            let camera_pos = renderer
                .views()
                .first()
                .map(|v| v.camera.position)
                .unwrap_or(glam::Vec3::ZERO);
            let rendered = sim_view
                .as_ref()
                .filter(|_| published.is_some())
                .map(|sv| cutaway_app::RenderedAgents::new(sv.rendered_agents()));
            let cutaway_time = cutaway_clock.advance(fixed_dt);
            cutaway.frame(
                &mut renderer,
                &cvars,
                published,
                sim.as_ref().map(|rt| &rt.sim.physics as &dyn gwe_physics::PhysicsWorld),
                rendered,
                npcs.as_ref(),
                player.as_ref(),
                camera_pos,
                cutaway_time,
            );
        }
        let hud_zone = gwe_profiler::zone!("frame/ui");
        if let Some(screen) = ui.as_mut() {
            if let Err(e) = screen.ensure_size(&mut renderer) {
                log::warn!("ui resize rebuild failed: {e}");
            }
        }
        if let Some(lua_ui) = ui_lua.as_mut() {
            let tick = if sim.is_some() {
                sim_ticks
            } else {
                frames_done + 1
            };
            lua_ui.push_sim_tick(tick);
            let marker_world = save_store.level().zip(published).map(|(level, view)| {
                pda_app::MarkerWorld { level, view, traffic: &journey.traffic }
            });
            if let Err(e) = lua_ui.frame(fixed_dt, &mut renderer, marker_world, net.as_ref()
                .filter(|net| net.role() == net_app::NetRole::Client)
                .map(|net| (audio_epoch, net.remote_squad_reports()))) {
                log::warn!("ui_lua frame failed: {e}");
            }
        }
        // HUD weapon viewmodel (plan 48, wave 2B): after the camera views are
        // final, before `renderer.frame`; `None` (flag absent) = no calls.
        // Laser sight (plan 48 §4.1, `--laser`): right after the HUD transform
        // of this frame is fixed, still before `renderer.frame`; without the
        // flag `laser_enabled()` is false — no ray, no `set_laser_dot`.
        drop(hud_zone);
        let equip_zone = gwe_profiler::zone!("frame/equipment");
        let rendered_camera = base_camera.zip(fire_feedback::primary_mut(renderer.views_mut()))
            .map(|(base, primary)| std::mem::replace(primary, base));
        let framing = viewmodel_app::Framing::apply(&mut renderer, &cvars);
        if let Some(vm) = viewmodel.as_mut() {
            vm.update(&mut renderer, fixed_dt, framing);
        }
        if let (Some(weapon), Some(player), Some((steps, aim))) =
            (weapon.as_mut(), player.as_ref(), local_shoot)
        {
            if let Some(physics) = player.physics_world(sim.as_ref().map(|rt| &rt.sim.physics)) {
                let muzzle = if cfg.weapon_camera_ray { None } else {
                    viewmodel.as_ref().and_then(weapon_app::muzzle_from_viewmodel)
                };
                let mut fx = weapon_app::RendererFx::new(&mut renderer);
                if plan.is_none() && fixed_dt.is_finite() {
                    let visual_dt = fixed_dt.clamp(0.0, 0.25);
                    if visual_dt > 0.0 {
                        weapon_app::WeaponFxSink::advance(&mut fx, visual_dt);
                    }
                }
                if steps > 0 {
                    weapon.present_schedule(aim, physics, muzzle, &mut fx, trace_audio.as_mut());
                }
            }
        }
        if let Some(vm) = viewmodel.as_mut() {
            let movement = player.as_ref().map_or_else(
                viewmodel_app::GripMovement::default,
                |player| viewmodel_app::GripMovement::from_player(player, pl_input.sprint),
            );
            vm.update_hands(
                &mut renderer,
                movement,
                fixed_dt,
                weapon.as_ref().map(weapon_app::WeaponApp::visual_frame),
                offhand.as_ref().is_some_and(|item| item.is_visible()),
            );
            if vm.laser_enabled() {
                vm.update_laser(&mut renderer, laser_world(sim.as_ref(), player.as_ref()));
            }
        }
        // Left hand / offhand HUD layer (plan 48, wave 2C-2): a second
        // independent model at the camera, after the right viewmodel/laser
        // and before `renderer.frame`; `None` (flags absent) = no HUD calls.
        if let Some(oh) = offhand.as_mut() {
            let placement = viewmodel.as_ref().map_or(
                viewmodel_app::OffhandPlacement::Independent,
                viewmodel_app::ViewModelApp::offhand_placement,
            );
            oh.update(&mut renderer, placement, framing);
        }
        if let Some((rendered, primary)) =
            rendered_camera.zip(fire_feedback::primary_mut(renderer.views_mut()))
        {
            *primary = rendered;
        }
        weather_rt.climate.breath(
            &mut renderer, ui_lua.as_ref(),
            player.is_some() && cfg.camera.is_none() && !cfg.free_cam, fixed_dt,
        );
        // First-person body rig (plan 48, wave 2C): the legs of the worn suit
        // at the player's feet, after the camera/player are final and before
        // `renderer.frame`; `None` (flag absent) = no HUD calls at all.
        if let Some(b) = body.as_mut() {
            b.set_sole_probes(cvars_app::lock(&cvars).get_bool("r_body_sole_probes").unwrap_or(false));
            if let Some(ui) = ui_lua.as_ref() {
                b.sync_outfit(&mut renderer, &cfg.root, ui.api().equipment());
            }
            let input = player
                .as_ref()
                .map(|pl| body_app::BodyInput::from_player(pl, false));
            let world = player.as_ref().and_then(|pl| {
                pl.physics_world(sim.as_ref().map(|rt| &rt.sim.physics))
            });
            b.update(&mut renderer, input.as_ref(), fixed_dt, world.map(|w| w as &dyn gwe_physics::PhysicsWorld));
        }
        drop(equip_zone);
        let prepared = phase();
        let report = renderer.frame(None).map_err(rerr)?;
        let submitted = phase();
        if let Some(tag) = sim_view.as_mut().and_then(|view| view.take_grip_capture()) {
            if let Some(path) = cfg.screenshot.as_deref() {
                device.poll(true);
                let result = device.read_texture(renderer.primary_texture())
                    .map_err(rerr).and_then(|data| save_png(&format!("{path}.{tag}.png"), &data));
                if let Err(e) = result { log::warn!("capture {tag}: {e}"); }
            }
        }
        if let Some(replay) = stress.as_mut() {
            replay.record(
                sim.as_ref().ok_or("stress run missing simulation")?,
                sim_view.as_ref(),
                player.as_ref().ok_or("stress run missing player")?,
                &renderer,
                &report,
                start,
            )?;
        }
        if let (Some(i), Some(s), Some(b), Some(a), Some(p), Some(end)) =
            (installed, simulated, before_publish, after_publish, prepared, submitted)
        {
            let ms = |start: Instant, stop: Instant| stop.duration_since(start).as_secs_f64() * 1000.;
            let index = TRAVEL_WINDOW - travel_samples;
            travel_frames[index] = ms(frame_started,end);
            if index == 0 {
                if let Some(selected) = route_selected.take() {
                    let eligible = route_eligible.take().unwrap_or(selected);
                    log::info!("travel route selection_to_submit_ms={:.3} preselection_ms={:.3} eligible_to_submit_ms={:.3}",
                        ms(selected, end), ms(eligible, selected), ms(eligible, end));
                }
            }
            if index < 3 {
            log::info!(
                "travel {} frame submitted_ms={:.3} start_to_install_ms={:.3} sim_ms={:.3} camera_services_ms={:.3} publish_ms={:.3} prepare_ms={:.3} render_ms={:.3}",
                match index { 0 => "first", 1 => "second", _ => "third" },
                ms(frame_started,end), ms(frame_started,i), ms(i,s), ms(s,b), ms(b,a), ms(a,p), ms(p,end)
            );
            }
            if index == 1 {
                if let Some(rt) = sim.as_ref() {
                    let t = rt.sim.avg_phase_times();
                    let detail = rt.sim.avg_phase_detail();
                    log::info!("travel tick averages at frame 2 batch_ms={:.3} world_ms={:.3} contacts_ms={:.3} collect_ms={:.3} resolve_ms={:.3} apply_ms={:.3} commit_ms={:.3} tick_ms={:.3}",
                        t.move_batch_ms, t.world_step_ms, detail.contacts_ms,
                        detail.contacts_collect_ms, detail.contacts_resolve_ms, detail.contacts_apply_ms,
                        t.commit_ms, detail.tick_ms);
                }
            }
            travel_samples -= 1;
            if travel_samples == 0 {
                let peak = travel_frames.iter().enumerate().max_by(|a,b| a.1.total_cmp(b.1)).unwrap().0;
                travel_frames.sort_unstable_by(f64::total_cmp);
                log::info!("travel window frames={} median_ms={:.3} p95_ms={:.3} max_ms={:.3} peak_frame={}",
                    TRAVEL_WINDOW, (travel_frames[14]+travel_frames[15])*0.5, travel_frames[28], travel_frames[29], peak+1);
            }
        }
        frames_done += 1;
        status.borrow_mut().frames_presented = frames_done;
        if frames_done == 1 { startup::mark("first-headless"); }
        gwe_profiler::frame_mark!();
        gwe_profiler::plot("frame/cpu_ms", report.cpu_ms);
        if verbose {
            if let Some(d) = details.as_ref() {
                log::debug!("{}", d.stats_line());
            }
        }
        if verbose {
            log::debug!(
                "frame {}: cpu {:.3} ms | views: {}",
                report.frame_index,
                report.cpu_ms,
                report
                    .views
                    .iter()
                    .map(|v| format!(
                        "{}:{}{}",
                        v.name,
                        if v.rendered { "" } else { "skip " },
                        if v.rendered {
                            format!("{:.3}ms", v.build_ms + v.encode_ms)
                        } else {
                            String::new()
                        }
                    ))
                    .collect::<Vec<_>>()
                    .join(" ")
            );
        }
        if frames_done % 10 == 0 || frames_done == cfg.frames {
            let _z = gwe_profiler::zone!("frame/poll_device");
            device.poll(false);
        }
        if cfg.net_auto_move {
            let frame = std::time::Duration::from_secs_f64(1.0 / 60.0);
            let elapsed = frame_started.elapsed();
            if elapsed < frame {
                let _z = gwe_profiler::zone!("frame/wait_network");
                std::thread::sleep(frame - elapsed);
            }
        }
    }
    if let Some(session) = net.as_mut() {
        session.shutdown();
    }
    device.poll(true);
    let wall_ms = start.elapsed().as_secs_f64() * 1000.0;
    if let Some(replay) = stress {
        replay.finish()?;
    }
    if let Some(mut audio) = trace_audio {
        let clock_ticks = if sim.is_some() { sim_ticks } else { frames_done };
        audio.report_trace_clock(wall_ms * 0.001, clock_ticks as f64 * f64::from(fixed_dt));
        for line in audio.report_lines() {
            println!("{line}");
        }
        audio.shutdown();
    }
    capture_screenshot(cfg, &*device, &renderer)?;
    if let Some(b) = body.as_ref() {
        b.report_feet();
    }
    print_summary(
        &*device,
        &renderer,
        npcs.as_ref(),
        sim.as_ref(),
        sim_view.as_ref(),
        player.as_ref(),
        ui.as_ref(),
        ui_lua.as_ref(),
        cull.as_ref(),
        frames_done,
        wall_ms,
    );
    if let Some(d) = details.as_ref() {
        let line = d.summary_line();
        println!("{line}");
        log::info!("{line}");
    }
    if let Some(w) = weapon.as_ref() {
        let line = w.stats_line();
        println!("{line}");
        log::info!("{line}");
    }
    let cs = cutaway.stats();
    if cs.recasts > 0 || cs.uploads > 0 {
        let line = cs.summary_line();
        println!("{line}");
        log::info!("{line}");
    }
    weather_rt.sync_state(&cvars);
    if cfg.sim {
        let line = npc_snow.summary();
        println!("{line}");
        log::info!("{line}");
    }
    println!("{}", renderer.snow_mesh_summary());
    println!("{}", renderer.water_ice_summary());
    if let Some(line) = weather_rt.climate.summary() {
        println!("{line}");
        log::info!("{line}");
    }
    {
        let ws = weather_rt.stats();
        if ws.samples_applied > 0 || ws.visual_updates > 0 {
            let line = format!(
                "weather runtime: {} sample(s) applied, {} visual update(s), {} texture reload(s), {} cloud profile update(s), dynamic {}, surface wetness {:.3}",
                ws.samples_applied,
                ws.visual_updates,
                ws.texture_reloads,
                ws.cloud_profile_updates,
                if weather_rt.dynamic_active() { "on" } else { "off" },
                renderer.weather_visual().wetness
            );
            println!("{line}");
            log::info!("{line}");
        }
    }
    if let Some(slot) = cfg.save.as_deref() {
        let inputs = save_app::SaveInputs {
            renderer: Some(&renderer),
            props: prop.as_ref(),
            sim: sim.as_ref(),
            player: player.as_ref(),
            items: items.as_ref(),
            ui_lua: ui_lua.as_ref(),
            cvars: &cvars,
        };
        // `--save` at exit: the write goes through the background IO worker
        // like every other save, but the process waits for it and flushes
        // anything else still queued — the slot file must be complete when
        // the command returns.
        let report = save_app::save_mandatory_and_wait(save_store, slot, &inputs)
            .map_err(|e| format!("--save {slot}: {e}"))?;
        let line = format!(
            "save: slot '{}' -> {} ({} bytes, {:.2} ms build, {:.2} ms encode, {:.2} ms queue wait, {:.2} ms write, tick {}, level '{}', {} section(s))",
            report.slot,
            report.path.display(),
            report.bytes,
            report.build_ms,
            report.encode_ms,
            report.queue_wait_ms,
            report.save_ms,
            report.metadata.tick,
            report.metadata.level,
            report.sections.len()
        );
        println!("{line}");
        log::info!("{line}");
        // Any other background write finished by the flush above (e.g. a
        // pending autosave) is reported here as well.
        for event in save_store.take_save_events() {
            if event.is_written() {
                println!("{}", event.line());
            } else {
                eprintln!("{}", event.line());
            }
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Windowed mode (winit)
// ---------------------------------------------------------------------------

/// Interactive input state of `--play` (windowed mode): the action state
/// (`gwe-input`) plus cursor capture / pause flags of the window.
struct PlayInput {
    focused: bool,
    shift: bool,
    blocked: bool,
    cursor: Option<[f64; 2]>,
    // Physical edges collected before a render frame. The simulation owns
    // commands once handed off, including on zero-tick presentation frames.
    commands: std::collections::VecDeque<ActionId>,
    jumps: u8,
    /// Action state evaluated in the current binding context (Menu / Gameplay).
    input: input_app::AppInput,
    /// Cursor capture is active (mouse deltas steer the camera).
    captured: bool,
    /// Paused: capture released (Escape menu / focus loss) — no input or sim.
    paused: bool,
    /// Quick save / load presses recorded since the last frame boundary, in
    /// physical event order (plan 70 S4). Drained by [`PlayInput::quick_actions`].
    quick_events: Vec<save_ui::QuickActionEvent>,
    /// Next input event number of the quick press log.
    quick_seq: u64,
    /// World epoch of the quick actions: bumped after every successful load so
    /// presses recorded before it are recognised as stale.
    quick_epoch: u64,
}

impl PlayInput {
    fn new(bindings: controls_app::SharedBindings) -> Self {
        Self {
            input: input_app::AppInput::from_shared(bindings),
            captured: false,
            paused: false,
            quick_events: Vec::new(),
            focused: true,
            shift: false,
            blocked: false,
            cursor: None,
            commands: Default::default(),
            jumps: 0,
            quick_seq: 0,
            quick_epoch: 0,
        }
    }

    /// Drops all held actions and edge flags (focus loss / pause).
    fn clear(&mut self) {
        self.input.clear();
        self.quick_events.clear();
        self.commands.clear();
        self.jumps = 0;
    }

    /// Builds the frame input from the action state.
    fn input(&mut self) -> player::PlayerInput {
        let mut state = self.input.player_input();
        if self.jumps > 0 {
            self.jumps -= 1;
            state.jump = true;
            state.jump_release |= !state.jump_held;
        }
        state
    }

    /// Selects the binding context (Menu / Gameplay) of the action state.
    fn set_context(&mut self, context: Context) {
        if self.input.context() != context {
            self.clear();
        }
        self.input.set_context(context);
    }

    /// Feeds one platform input event into the action state and records the
    /// quick save / load presses in physical event order (plan 70 S4).
    fn feed(&mut self, event: &InputEvent) {
        let save_before = self.input.held(ActionId::QuickSave);
        let load_before = self.input.held(ActionId::QuickLoad);
        self.input.feed(event);
        for i in 0..self.input.pressed_now().len() {
            let action = self.input.pressed_now()[i];
            match action {
                ActionId::Interact | ActionId::Fire | ActionId::Reload | ActionId::ThrowGrenade => {
                    if self.commands.len() < 32 {
                        self.commands.push_back(action);
                    } else {
                        log::warn!("input: action queue full, rejected {action:?}");
                    }
                }
                ActionId::Jump if self.jumps < 8 => self.jumps += 1,
                ActionId::Jump => log::warn!("input: jump queue full"),
                ActionId::QuickSave if matches!(event, InputEvent::MouseWheel { .. }) =>
                    self.push_quick(save_ui::QuickAction::Save),
                ActionId::QuickLoad if matches!(event, InputEvent::MouseWheel { .. }) =>
                    self.push_quick(save_ui::QuickAction::Load),
                _ => {}
            }
        }
        let save_after = self.input.held(ActionId::QuickSave);
        let load_after = self.input.held(ActionId::QuickLoad);
        // A new physical press is the `held` transition caused by this event:
        // OS auto-repeat never re-inserts the key and a duplicate down while
        // held changes nothing, so neither creates a quick action. Remapped
        // keys use the same `ActionId` state.
        if save_after && !save_before {
            self.push_quick(save_ui::QuickAction::Save);
        }
        if load_after && !load_before {
            self.push_quick(save_ui::QuickAction::Load);
        }
    }

    /// Records one quick press with its input event number and world epoch.
    fn push_quick(&mut self, action: save_ui::QuickAction) {
        if self.quick_events.len() >= save_ui::MAX_QUICK_ACTIONS_PER_FRAME {
            // Never replace an accepted save with a later load on overflow.
            log::warn!("input: quick action queue full, rejected {action:?}");
            return;
        }
        let seq = self.quick_seq;
        self.quick_seq = self.quick_seq.wrapping_add(1);
        self.quick_events.push(save_ui::QuickActionEvent {
            action,
            seq,
            epoch: self.quick_epoch,
        });
    }

    /// World epoch of the quick actions (bumped after a successful load).
    fn quick_epoch(&self) -> u64 {
        self.quick_epoch
    }

    /// Publishes the world epoch after the frame's quick actions ran.
    fn set_quick_epoch(&mut self, epoch: u64) {
        self.quick_epoch = epoch;
    }

    /// Clears the frame edge flags (`just_pressed` / `just_released`); call
    /// once per frame after the input was read. Pending quick presses that no
    /// frame boundary consumed are dropped like the other frame edges.
    fn end_frame(&mut self) {
        self.input.end_frame();
        self.commands.pop_front();
        self.quick_events.clear();
    }

    /// `true` when `action` was pressed this frame.
    fn just_pressed(&self, action: ActionId) -> bool {
        if matches!(action, ActionId::Interact | ActionId::Fire | ActionId::Reload | ActionId::ThrowGrenade) {
            self.commands.front() == Some(&action)
        } else {
            self.input.just_pressed(action)
        }
    }

    /// `true` while `action` is held down (free-cam up/down/boost).
    fn held(&self, action: ActionId) -> bool {
        self.input.held(action)
    }

    /// `true` when any of `actions` was pressed this frame.
    fn just_pressed_any(&self, actions: &[ActionId]) -> bool {
        self.input.just_pressed_any(actions)
    }

    /// `gwe-ui` key edges of this frame (Menu actions mapped to `UiKey`).
    fn ui_key_edges(&self) -> Vec<(UiKey, bool)> {
        self.input.ui_key_edges()
    }
}

/// Quick save / load actions of the current frame in physical event order
/// (plans 67 Q4, 70 S4).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct QuickFrameActions {
    /// Presses recorded since the last boundary, ordered by input event
    /// number (`seq`).
    events: Vec<save_ui::QuickActionEvent>,
}

impl QuickFrameActions {
    /// `true` when no quick save / load press is pending this frame.
    fn is_empty(&self) -> bool {
        self.events.is_empty()
    }
}

impl PlayInput {
    /// Drains the quick save / load presses of this frame (plans 67 Q4, 70
    /// S4). Reading at the frame boundary, before `end_frame` clears the edge
    /// state, keeps one action per physical press (auto-repeat, key up and
    /// unrelated keys of the same press never add one) and preserves the
    /// physical order of F5 / F9 (F9 -> F5, F5 -> F9) instead of two flags.
    fn quick_actions(&mut self) -> QuickFrameActions {
        QuickFrameActions {
            events: std::mem::take(&mut self.quick_events),
        }
    }
}

/// [`ui_router::UiScreenInput`] over the presented Lua UI screen of the
/// window (`LuaUiApp` + the current viewport).
struct WindowUiSink<'a> {
    app: &'a mut ui_lua_app::LuaUiApp,
    viewport: [f32; 2],
}

impl ui_router::UiScreenInput for WindowUiSink<'_> {
    fn ui_event(&mut self, event: UiEvent) -> Option<gwe_lua_api::UiActionResult> {
        self.app.send_event(self.viewport, event)
    }
    fn has_open_modal(&self) -> bool {
        self.app.has_open_modal()
    }
    fn focus_holds_capture(&self) -> bool {
        self.app.is_capturing_input() || self.app.focus_holds_capture()
    }
}

/// Whether gameplay cursor capture should be (re)applied: gameplay wants it,
/// the console is closed, no modal dialog owns the pointer and no text field
/// or list holds the keyboard focus (plan 54 UI1 temporary measure: the
/// cursor stays with the UI while an `EditBox`/`ComboBox` owns the keyboard).
fn should_restore_capture(
    wanted: bool,
    console_visible: bool,
    dialog_or_modal_open: bool,
    focus_holds: bool,
) -> bool {
    wanted && !console_visible && !dialog_or_modal_open && !focus_holds
}

/// Whether quick save / load may run in this frame (plan 44D, 67 Q4):
/// captured gameplay, not paused, console closed and no modal dialog / save
/// menu owns the keyboard.
fn quick_actions_allowed(
    play: bool,
    captured: bool,
    paused: bool,
    console_visible: bool,
    modal: bool,
) -> bool {
    play && captured && !paused && !console_visible && !modal
}

struct WindowedState {
    // The device and its uploaded world outlive the native window. Only the
    // surface holds a SharedWindow and must be released before Suspended returns.
    surface: Option<rhi::Surface>,
    instance: WgpuInstance,
    surface_format: rhi::Format,
    presented_since_attach: bool,
    surface_retry: SurfaceRetry,
    gpu_retry: SurfaceRetry,
    device: Arc<dyn Device>,
    renderer: Renderer,
    start: Instant,
    frames_done: u64,
    /// Camera focus of the uploaded level (`None` = procedural test scene).
    focus: Option<gwe_render::ViewFocus>,
    /// Animated skinned NPCs (attached in `Resumed`), updated every redraw.
    npcs: Option<npc::NpcSystem>,
    /// HUD weapon viewmodel (plan 48, wave 2B; attached in `Resumed`).
    viewmodel: Option<viewmodel_app::ViewModelApp>,
    /// Local player weapon (`--weapon <section>`): standalone `ShotManager`,
    /// input/FX/audio wiring; `None` = flag absent (zero work).
    weapon: Option<weapon_app::WeaponApp>,
    /// Left hand / offhand HUD layer (plan 48, wave 2C-2; attached in
    /// `Resumed`).
    offhand: Option<viewmodel_app::OffhandApp>,
    /// First-person body rig (plan 48, wave 2C; attached in `Resumed`).
    body: Option<body_app::BodyApp>,
    /// Timestamp of the previous redraw (real frame delta for clip clocks).
    last_frame: Instant,
    /// World simulation (`--sim`): fixed 60 Hz steps from the frame time.
    sim: Option<sim_app::SimRuntime>,
    threaded: bool,
    presentation: sim_owner::LocalPresentation,
    owner: Option<sim_owner::Owner>,
    owner_tail: Option<(u64, sim_owner::Output)>,
    /// World identity of this window in the process registry (plan 62 §4 T3):
    /// the local-load policy and the session binding are keyed by it, never
    /// by the calling thread.
    world: world_barrier::WorldId,
    /// Successful-load generation of the windowed world (plan 101A/S3/A1):
    /// bumped on every applied load, including `--play --weapon` without
    /// `--sim`, so one-shot weapon commands and timers follow the world epoch
    /// even when no `SimRuntime` exists.
    world_generation: u64,
    /// Immutable published world versions for the render-side readers
    /// (plan 62 §4 T2): one publication per frame after the world steps.
    world_views: world_view::WorldViewStore,
    client_corpses: moving_prop::ragdolls::Ragdolls,
    remote_npc_world: world_view::RemoteNpcWorld,
    npc_snow: npc_snow::NpcSnow,
    /// Separate one-shot delivery. Reusing an NPC pose never repeats a sound.
    sim_shots: Option<sim_app::ShotFrame>,
    /// Sim-driven skinned NPCs (`--sim`).
    sim_view: Option<sim_view::SimNpcView>,
    /// First-person player (`--play`).
    player: Option<player::PlayerSystem>,
    /// Play-mode input state (action state, capture, pause).
    input: PlayInput,
    /// Free inspection camera (`--free-cam`): pose + speed, `None` = off.
    free_cam: Option<free_cam::FreeCam>,
    /// UI screen overlay (`--ui`).
    ui: Option<ui_app::UiScreen>,
    /// Lua UI overlay (`--ui-lua`).
    ui_lua: Option<ui_lua_app::LuaUiApp>,
    live_dialog_speaker: Option<live_dialog::Speaker>,
    companion_response: Option<live_dialog::CompanionResponse>,
    /// Per-view world visibility context (`None` = full batches:
    /// no level or the VB/IB pairing fallback).
    cull: Option<cull::CullContext>,
    prop: Option<moving_prop::Props>,
    /// Items gameplay state (registry, inventory, spawn items, hidden
    /// visuals for picked-up items); `None` when the root is missing.
    items: Option<items_app::ItemsApp>,
    /// Detail objects (X-Ray `level.details`); `None` = off / no data.
    details: Option<details::DetailsSystem>,
    /// In-game console (plan 40 §2): log, history, input routing.
    console: console_app::ConsoleApp,
    /// Runtime cvar layer (`cvars_runtime`): polled every frame.
    runtime: cvars_runtime::RuntimeCvars,
    /// Camera override pose (`--camera` / console `cam`), applied to every view.
    camera_override: Option<[f32; 5]>,
    motion: camera_motion::Motion,
    fire_camera: fire_feedback::Feedback,
    /// Statistics overlay sampler + the summary shared with the console.
    stats_sampler: stats_app::StatsSampler,
    stats_summary: stats_app::SharedStatsSummary,
    /// Frame-time distribution of the windowed loop (bounded ring; one INFO
    /// line every `frame_pace::FRAME_STATS_EVERY` frames).
    frame_stats: frame_pace::FrameStats,
    /// Fixed-rate frame pacer of `r_fps_cap` (deadlines keep the average
    /// frame rate on the cap despite the event-loop dispatch overhead).
    frame_pacer: frame_pace::FramePacer,
    last_cap: Option<u32>,
    /// Sequential frame attempts of the windowed loop (plan 53 §2 M2 item 1).
    frame_attempts: u64,
    /// Whether gameplay wants the cursor captured (play / free-cam): re-applied
    /// when the window regains focus or the console closes, released while the
    /// console is open. Cleared by Escape / a play+ui_lua menu.
    cursor_capture_wanted: bool,
    /// Window input router of the Lua UI screen layer (plan 54 UI1): one
    /// ordering for modal & popup → focused widget → player/exit, explicit
    /// `consumed` handling and mouse press/release pairing.
    router: ui_router::WindowInputRouter,
    /// Last applied presentation mode / client resolution of the window
    /// video-option cvars (`r_window_mode`, `r_resolution`).
    applied_window_mode: gwe_platform::WindowMode,
    applied_window_resolution: (u32, u32),
    /// Network session (`--host` / `--connect`, wave 21C); `None` = offline run.
    net: Option<net_app::NetSession>,
    /// Cutaway occlusion application layer (plan 39): cvar-driven target
    /// selection, throttled world ray-casts and the renderer upload.
    cutaway: cutaway_app::CutawayApp,
    /// Save / load menu was open on the previous frame (capture transition).
    save_menu_was_open: bool,
    /// One cancellable F9 or menu read owns the pending world switch.
    pending_load: Option<save_ui::PendingLoad>,
    /// Weather integration runtime (plan 38 §2 remaining phase): dynamic
    /// transitions, weather visuals and hourly-cycle texture/cloud reloads.
    weather_cursor: CampaignWeather,
    weather: weather_app::WeatherRuntime,
}

/// Host panels that can block gameplay input in the live windowed state
/// (plan 75 M3): the console, the HUD inventory panel and the dialogue panel.
fn host_panels(st: &WindowedState) -> ui_router::HostPanels {
    ui_router::HostPanels {
        console: st.console.visible(),
        hud_inventory: st
            .ui_lua
            .as_ref()
            .and_then(|ui| ui.hud())
            .is_some_and(|hud| hud.is_inventory_open()),
        dialog: st.ui_lua.as_ref().is_some_and(|ui| {
            ui.pda_open() || ui.dialog().is_some_and(|dialog| dialog.is_open())
        }),
    }
}

fn flashlight_pressed(input: &PlayInput, blocked: bool) -> bool {
    input.focused && input.captured && !input.paused && !blocked
        && input.just_pressed(ActionId::Flashlight)
}

/// Feeds one gameplay input event into the action state unless an open host
/// panel blocks gameplay input (plan 75 M3). Returns `true` when the event
/// reached the action state; the blocking panel gets it through its own
/// handler and the weapon / player never see it.
fn feed_gameplay_input(
    input: &mut PlayInput,
    panels: ui_router::HostPanels,
    event: &InputEvent,
) -> bool {
    if panels.blocks_gameplay() {
        return false;
    }
    input.set_context(Context::Gameplay);
    input.feed(event);
    true
}

/// Weapon input of the frame (`--weapon`): the `Fire` / `Reload` edges of
/// this frame, nothing while a host panel blocks gameplay input (plan 75 M3).
fn frame_weapon_input(
    input: &PlayInput,
    playing: bool,
    paused: bool,
    blocked: bool,
) -> weapon_app::WeaponInput {
    weapon_app::WeaponInput {
        fire: playing && !paused && !blocked && input.just_pressed(ActionId::Fire),
        reload: playing && !paused && !blocked && input.just_pressed(ActionId::Reload),
        aiming: playing && !paused && !blocked && input.held(ActionId::Aim),
    }
}

impl WindowedState {
    fn detach_window(&mut self) -> Result<(), String> {
        self.surface = None;
        self.presented_since_attach = false;
        self.drop_ui_gesture();
        self.input.clear();
        self.input.captured = false;
        self.router = ui_router::WindowInputRouter::new();
        self.revoke_owner_input("surface")?;
        self.cancel_local_input();
        self.owner_tail = None;
        self.sim_shots = self.sim_shots.take().map(|_| Default::default());
        Ok(())
    }

    // Keep focus, simulation owner, save session and frame history alive.
    // Release the obsolete swapchain before configuring the same native window.
    fn recreate_surface(&mut self, window: &WindowRef, cfg: &Config) -> Result<(), String> {
        self.surface = None;
        let surface = self.instance.create_surface(&SharedWindow::new(window.clone())).map_err(rerr)?;
        let (w, h) = window.inner_size();
        let size = resolution_app::classify_resize(
            w, h, cfg.test_scene, self.device.capabilities().max_texture_dimension_2d,
        ).map_err(|e| format!("resume window size: {e}"))?;
        let (width, height) = match size {
            gwe_render::WindowSize::Active { width, height } => (width, height),
            gwe_render::WindowSize::Paused => self.applied_window_resolution,
        };
        let format = self.device.configure_surface(&surface, width, height, cfg.vsync).map_err(rerr)?;
        if format != self.surface_format {
            return Err(format!("resume surface format changed from {:?} to {format:?}", self.surface_format));
        }
        self.surface = Some(surface);
        self.frame_pacer = frame_pace::FramePacer::new();
        self.motion = Default::default();
        self.last_frame = Instant::now();
        Ok(())
    }

    fn attach_window(&mut self, window: &WindowRef, cfg: &Config) -> Result<(), String> {
        if self.surface.is_some() {
            return Ok(());
        }
        self.recreate_surface(window, cfg)?;
        self.presentation.visibility(self.threaded, false);
        self.surface_retry = SurfaceRetry::default();
        self.input.focused = true;
        self.reconcile_input(window, true)?;
        self.last_frame = Instant::now();
        window.request_redraw();
        log::info!("window reattached: epoch {} tick {}", self.world_generation, self.visible_tick());
        Ok(())
    }
}

impl Drop for WindowedState {
    fn drop(&mut self) {
        // Plan 62 §4 T3: closing the window closes its world; the session
        // binding is dropped with it (the registry lock is only taken for the
        // short bookkeeping, never across a join, a VM wait or disk IO).
        world_barrier::close_world(self.world);
    }
}
/// One windowed frame attempt in progress (plan 62 M1): created at the entry
/// of `RedrawRequested`, completed on every exit path (presented, skipped
/// acquire, interrupted present, abort). All clocks and the history entry are
/// touched only when the profiler collects metrics (`--profile metrics`); the
/// default path pays only the `Option` / `bool` checks.
struct FrameAttemptGuard {
    tele: bool,
    attempt: frame_pace::FrameAttempt,
    phases: frame_pace::FramePhases,
    /// Wall time the attempt started (`None` while metrics are off).
    started: Option<Instant>,
}

impl FrameAttemptGuard {
    fn new(tele: bool, attempt_no: u64, tick_start: u64) -> Self {
        Self {
            tele,
            attempt: frame_pace::FrameAttempt {
                attempt: attempt_no,
                tick_start,
                ..frame_pace::FrameAttempt::default()
            },
            phases: frame_pace::FramePhases::default(),
            started: if tele { Some(Instant::now()) } else { None },
        }
    }

    /// Records the presented frame's `FrameReport` metadata: the rendered
    /// frame / snapshot index (`FrameReport::frame_index`, not the already
    /// incremented `Renderer::frame_index()`), the GPU timing source and the
    /// CPU phase split (plan 62 M1).
    fn record_presented(
        &mut self,
        report: &FrameReport,
        gpu_timers: bool,
        tick_end: u64,
        pre_acquire_ms: f64,
        acquire_ms: f64,
        autosave_ms: f64,
    ) {
        if !self.tele {
            return;
        }
        self.attempt.presented = true;
        self.attempt.rendered = true;
        self.attempt.skip = None;
        self.attempt.tick_end = tick_end;
        self.attempt.ticks = tick_end
            .saturating_sub(self.attempt.tick_start)
            .min(u64::from(u32::MAX)) as u32;
        self.attempt.snapshot = Some(report.frame_index);
        self.attempt.gpu_source = if gpu_timers {
            frame_pace::GpuTimingSource::Timers
        } else {
            frame_pace::GpuTimingSource::None
        };
        self.phases.pre_acquire_ms = pre_acquire_ms;
        self.phases.acquire_ms = acquire_ms;
        self.phases.encode_ms = report.encode_cpu_ms;
        self.phases.submit_ms = report.submit_ms;
        self.phases.present_ms = report.present_ms;
        self.phases.autosave_ms = autosave_ms;
    }

    /// Completes the attempt on any exit path (plan 62 M1): fills the outcome
    /// and the limiter part, then records the attempt, feeds the distribution
    /// and only then slices the report window. A no-op (no clock read, no
    /// allocation) while metrics are off. `present_return` is the wall time
    /// `Renderer::frame` returned for a presented frame (the physical pixel
    /// appearance on screen is not measured by it).
    #[allow(clippy::too_many_arguments)]
    fn finish(
        &self,
        stats: &mut frame_pace::FrameStats,
        skip: Option<frame_pace::SkipReason>,
        paused: Option<bool>,
        tick_end: u64,
        present_return: Option<Instant>,
        limiter_ms: f64,
        cpu_ms: f32,
    ) -> Option<frame_pace::FrameStatsReport> {
        if !self.tele {
            return None;
        }
        let mut attempt = self.attempt;
        let mut phases = self.phases;
        phases.limiter_ms = limiter_ms;
        if let Some(reason) = skip {
            attempt.presented = false;
            attempt.rendered = false;
            attempt.skip = Some(reason);
            attempt.tick_end = tick_end;
            attempt.ticks = tick_end
                .saturating_sub(attempt.tick_start)
                .min(u64::from(u32::MAX)) as u32;
        }
        if let Some(paused) = paused {
            attempt.paused = paused;
        }
        let now = Instant::now();
        let timing = frame_pace::AttemptTiming {
            attempt_start: self.started.unwrap_or(now),
            present_return,
            cpu_ms,
        };
        stats.complete_attempt(&attempt, &phases, &timing, now)
    }
}

/// Which run scenario the CLI selected: a real window or the offscreen path.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RunScenario {
    /// `--headless`: offscreen rendering, no window is requested.
    Headless,
    /// Default: a window is requested and must really be created.
    Windowed,
}

impl RunScenario {
    /// Scenario selected by the parsed CLI/config.
    fn from_config(cfg: &Config) -> Self {
        if cfg.headless {
            Self::Headless
        } else {
            Self::Windowed
        }
    }

    /// Stable short name used in diagnostics.
    fn as_str(self) -> &'static str {
        match self {
            Self::Headless => "headless",
            Self::Windowed => "windowed",
        }
    }

    /// `true` when the scenario expects a created window.
    fn requires_window(self) -> bool {
        matches!(self, Self::Windowed)
    }
}

/// Verdict of a platform run (plan 83 O1): a clean `run_app` return is only a
/// success when the requested window was really created and resumed;
/// `--headless` is a different scenario and never requests a window.
fn run_outcome(
    scenario: RunScenario,
    window_resumed: bool,
    error: Option<String>,
) -> Result<(), String> {
    if let Some(e) = error {
        return Err(e);
    }
    if scenario.requires_window() && !window_resumed {
        return Err(format!(
            "window-resume: {} run finished without a created window (the window request got no window)",
            scenario.as_str()
        ));
    }
    Ok(())
}

fn scene_load_options(load: &Config) -> level::LoadOptions {
    level::LoadOptions {
        statics: !load.no_statics,
        draw_colliders: load.draw_colliders,
        pbr: load.pbr,
        strict_geometry: load.strict_geom,
        prop_doors: load.moving_prop.is_some(),
        probe_boxes: load.moving_prop.as_deref() == Some("boxes"),
        probe_box: load.moving_prop.as_deref().and_then(|s| s.strip_prefix("box@"))
            .and_then(|id| id.parse().ok()),
    }
}

impl WindowedState {
    // Cold recovery only. Keep the CPU world and invalidate all old-device
    // preparation before recreating the surface and publishing a new renderer.
    #[inline(never)]
    fn recover_gpu(&mut self, w: &WindowRef, cfg: &Config, neighbors: &mut neighbors::Neighbors,
                   vars: &gwe_core::SharedCVars, journey: &mut journey::Journey) -> Result<(), String> {
        let start = Instant::now();
        let mut load = cfg.clone();
        cvars_app::sync_cfg_from_cvars(&mut load, &cvars_app::lock(vars));
        let (width, height) = self.applied_window_resolution;
        load.width = width;
        load.height = height;
        load.level = neighbors.source_name();
        journey.device_lost(&mut self.sim, self.net.as_mut(), neighbors)?;
        self.surface = None;
        let cancel = startup::Cancel::default();
        let mut assets = if let Some(name) = load.level.as_deref() {
            let mut a = level::load_cancelable(&load.root, Some(name), scene_load_options(&load), &cancel)
                .map_err(|e| e.to_string())?;
            if a.level_name != name { return Err("reloaded level changed identity".into()); }
            a.collision.take();
            if let Some(selector) = load.moving_prop.as_deref() {
                a.moving_prop = moving_prop::Props::prepare(&mut a, selector);
            }
            Some(a)
        } else { None };
        let instance = WgpuInstance::with_backend(load.backend).map_err(rerr)?;
        let surface = instance.create_surface(&SharedWindow::new(w.clone())).map_err(rerr)?;
        let mut display = Box::new(DisplayAssets {
            npcs: self.npcs.take(), sim_view: self.sim_view.take(),
            viewmodel: self.viewmodel.take(), offhand: self.offhand.take(),
            body: self.body.take(), ui: self.ui.take(), details: None,
        });
        let result = prepare_gpu(&load, instance, surface, assets.as_ref(), &mut display, &cancel);
        self.npcs = display.npcs.take();
        self.sim_view = display.sim_view.take();
        self.viewmodel = display.viewmodel.take();
        self.offhand = display.offhand.take();
        self.body = display.body.take();
        self.ui = display.ui.take();
        let gpu = result?;
        self.cull = cull::CullContext::from_scene(assets.as_ref(), gpu.renderer.views(), self.items.as_ref(), &load);
        drop(assets.take());
        self.details = display.details.take();
        self.renderer = gpu.renderer;
        if let Some(props) = &mut self.prop { props.invalidate_render_poses(); }
        self.device = gpu.device;
        self.instance = gpu.instance;
        self.surface = Some(gpu.surface);
        self.surface_format = gpu.format;
        self.focus = gpu.focus;
        if let Some(ui) = self.ui_lua.as_mut() { ui.reattach(); }
        self.weather.invalidate_gpu();
        self.frame_pacer = frame_pace::FramePacer::new();
        self.motion = Default::default();
        self.last_frame = Instant::now();
        self.presented_since_attach = false;
        log::warn!("GPU restored at tick {} in {:.1} ms", self.visible_tick(), start.elapsed().as_secs_f64()*1000.);
        w.request_redraw();
        Ok(())
    }
}

struct GpuStartup {
    instance: WgpuInstance,
    surface: rhi::Surface,
    device: Arc<dyn Device>,
    renderer: Renderer,
    format: rhi::Format,
    render_w: u32,
    render_h: u32,
    focus: Option<gwe_render::ViewFocus>,
}

#[inline(never)]
fn prepare_gpu(
    cfg: &Config,
    instance: WgpuInstance,
    surface: rhi::Surface,
    assets: Option<&level::LevelAssets>,
    display: &mut DisplayAssets,
    cancel: &startup::Cancel,
) -> Result<Box<GpuStartup>, String> {
    let device: Arc<dyn Device> = Arc::from(
        instance
            .open_device(Some(&surface), &DeviceDesc { rt_profile: Some(cfg.rt_profile), ..Default::default() })
            .map_err(rerr)?,
    );
    log_device(&*device);
    // Plan 94 D2: the real device limits are checked
    // against every frame target before the surface and
    // the renderer are configured.
    let (render_w, render_h) = fit_render_size(
        cfg,
        &*device,
        RunRequirements::from_config(cfg).strict,
    )?;
    let format = device
        .configure_surface(&surface, render_w, render_h, cfg.vsync)
        .map_err(rerr)?;
    log::info!(
        "surface configured: format {:?}, {}x{}, vsync {}",
        format,
        render_w,
        render_h,
        cfg.vsync
    );
    let mut renderer = new_game_renderer(
        cfg,
        device.clone(),
        RendererConfig {
            width: render_w,
            height: render_h,
            surface_format: Some(format),
            hdr: cfg.hdr,
        },
    )
    .map_err(rerr)?;
    apply_render_options(&mut renderer, cfg);
    print_render_options(cfg, &renderer);
    cancel.check()?;
    let focus = upload_scene(&mut renderer, cfg, assets, display, cancel)?;
    Ok(Box::new(GpuStartup { instance, surface, device, renderer, format, render_w, render_h, focus }))
}

#[allow(clippy::too_many_arguments)]
// Keep the initial world and renderer out of the platform handler's
// captures. Resuming must not reserve this stack space on every redraw.
#[inline(never)]
fn initialize_window_state(
    create: impl FnOnce() -> Result<WindowedState, String>,
) -> Result<Box<WindowedState>, String> {
    create().map(Box::new)
}

#[inline(never)]
fn run_windowed(
    mut startup: startup::Startup,
    cfg: &Config,
    mut transitions: Option<transition_probe::Tracker>,
    assets: Option<Arc<level::LevelAssets>>,
    mut startup_prop: Option<moving_prop::Props>,
    mut display: Box<DisplayAssets>,
    weapon: Option<weapon_app::WeaponApp>,
    sim: Option<sim_app::SimRuntime>,
    player: Option<player::PlayerSystem>,
    ui_lua: Option<ui_lua_app::LuaUiApp>,
    bindings: controls_app::SharedBindings,
    items: Option<items_app::ItemsApp>,
    console: console_app::ConsoleApp,
    cvars: gwe_core::SharedCVars,
    stats_summary: stats_app::SharedStatsSummary,
    net: Option<net_app::NetSession>,
    save_store: save_app::SaveStore,
    registries: registry_app::RegistryApp,
    status: Rc<RefCell<RunStatus>>,
) -> Result<(), String> {
    // Keep the short synthetic encounter at tick zero until both cameras exist.
    let mut wait_for_cover_peer = cfg.net_host && std::env::var_os("GWE_COVER_CAPTURE_PROFILE").is_some();
    let scenario = RunScenario::from_config(cfg);
    if !scenario.requires_window() {
        return Err(format!(
            "run scenario '{}' does not request a window; use the headless path",
            scenario.as_str()
        ));
    }
    let desc = startup::descriptor(cfg);
    // Acquire the native handles on the UI thread. Device setup, pipeline
    // creation and queued uploads run while this window still pumps events.
    let mut prepared_gpu = None;
    if let Some(window) = startup.window.as_ref().and_then(|w| w.window()) {
        let instance = WgpuInstance::with_backend(cfg.backend).map_err(rerr)?;
        let surface = instance.create_surface(&SharedWindow::new(window)).map_err(rerr)?;
        let load = cfg.clone();
        let data = assets.clone();
        match startup.run("gpu", move |cancel| {
            let result = prepare_gpu(
                &load, instance, surface, data.as_deref(), &mut display, &cancel,
            );
            (result, display)
        })? {
            Some((result, loaded)) => {
                prepared_gpu = Some(result?);
                display = loaded;
            }
            None => {
                status.borrow_mut().exit_reason = Some(ExitReason::Cancelled);
                startup::mark("cancelled");
                return Ok(());
            }
        }
    }
    let cfg = cfg.clone();
    // Binding-flag fallback used only until the window state exists.
    let mut early_input = input_app::AppInput::from_shared(bindings.clone());
    let error: Rc<RefCell<Option<String>>> = Rc::new(RefCell::new(None));
    let error_out = error.clone();
    // Set once `Resumed` created and configured the window state; a windowed
    // process exiting with this still `false` is not a success (plan 83 O1).
    let window_resumed: Rc<RefCell<bool>> = Rc::new(RefCell::new(false));
    let window_resumed_for_handler = window_resumed.clone();
    // Level CPU data is handed over to the renderer on window resume, then
    // released.
    let mut journey = journey::Journey::default();
    let mut neighbors = neighbors::Neighbors::new(&cfg, assets.as_deref());
    let level_slot: Rc<RefCell<Option<Arc<level::LevelAssets>>>> = Rc::new(RefCell::new(assets));
    let level_for_handler = level_slot.clone();
    let mut display = Some(display);
    let weapon_slot: Rc<RefCell<Option<weapon_app::WeaponApp>>> = Rc::new(RefCell::new(weapon));
    let weapon_for_handler = weapon_slot.clone();
    let sim_slot: Rc<RefCell<Option<sim_app::SimRuntime>>> = Rc::new(RefCell::new(sim));
    let sim_for_handler = sim_slot.clone();
    let player_slot: Rc<RefCell<Option<player::PlayerSystem>>> = Rc::new(RefCell::new(player));
    let player_for_handler = player_slot.clone();
    let ui_lua_slot: Rc<RefCell<Option<ui_lua_app::LuaUiApp>>> =
        Rc::new(RefCell::new(ui_lua));
    let ui_lua_for_handler = ui_lua_slot.clone();
    // Shared gameplay handles for the lazily created overlay-only UI pass
    // (Backquote / F3 in a run started without `--console` / `--showfps`),
    // captured before the items app moves into its handler slot.
    let (lazy_items, lazy_inventory, lazy_actor) = match items.as_ref() {
        Some(app) => (
            app.shared_items(),
            app.shared_inventory(),
            app.shared_actor(),
        ),
        None => {
            let inventory = gwe_lua_api::SharedInventory::empty();
            let actor = gwe_lua_api::SharedActor::new(Default::default(), inventory.clone());
            (gwe_lua_api::SharedItems::empty(), inventory, actor)
        }
    };
    let items_slot: Rc<RefCell<Option<items_app::ItemsApp>>> = Rc::new(RefCell::new(items));
    let items_for_handler = items_slot.clone();
    let console_slot: Rc<RefCell<Option<console_app::ConsoleApp>>> =
        Rc::new(RefCell::new(Some(console)));
    let console_for_handler = console_slot.clone();
    let cvars_for_handler = cvars.clone();
    let stats_for_handler = stats_summary.clone();
    let net_slot: Rc<RefCell<Option<net_app::NetSession>>> = Rc::new(RefCell::new(net));
    let net_for_handler = net_slot.clone();
    let audio_for_handler: Rc<RefCell<Option<audio_app::AudioApp>>> = Rc::new(RefCell::new(
        audio_app::AudioApp::start(&cfg.root, !cfg.no_audio, cfg.audio_volume, weapon_slot.borrow().as_ref().map(weapon_app::WeaponApp::shot_samples)),
    ));
    // World save store shared by the console host and the clean-exit `--save`.
    let save_store_for_handler = Rc::new(RefCell::new(save_store));
    // Domain registry hub (plan 45 API-2b): read only by the console
    // commands `registry_list` / `registry_owner`, never by the frame path.
    let registry_for_handler = Rc::new(registries);
    let mut state: Option<Box<WindowedState>> = None;
    // Opt-in two-window acceptance capture. Observe the actual host or
    // replicated world, never manufacture fire or PDA state on the client.
    let inspect_camp = cfg.screenshot.is_some()
        && std::env::var("GWE_CAPTURE_LIVING_WORLD").as_deref() == Ok("1");
    let mut camp_started = None;
    let mut pda_started = None;
    let mut monitor_dpi = 1.0;
    let mut first_control = false;
    let mut autosave_timer = save_app::AutosaveTimer::new();
    // Exit-save policy of this run (plan 90 L1): decided once per run.
    let exit_gate: Rc<RefCell<ExitSaveGate>> = Rc::new(RefCell::new(ExitSaveGate::default()));

    let handler = Box::new(
        move |wref: &WindowRef, event: PlatformEvent| -> Flow {
            if let PlatformEvent::Input(InputEvent::ScaleFactorChanged { scale_factor }) = &event {
                if cfg.lua_ui_dpi && scale_factor.is_finite() && *scale_factor > 0.0 {
                    monitor_dpi = *scale_factor;
                    wref.request_redraw();
                }
            }
            let _event = match &event {
                PlatformEvent::Input(_) => gwe_profiler::tracy_zone!("platform/input"),
                PlatformEvent::Resumed(_) => gwe_profiler::tracy_zone!("platform/resume"),
                PlatformEvent::Suspended => gwe_profiler::tracy_zone!("platform/suspend"),
                PlatformEvent::RedrawRequested => gwe_profiler::Zone::disabled(),
            };
            let finish = |state: &mut Option<Box<WindowedState>>,
                          wref: &WindowRef,
                          requested: ExitReason|
             -> Flow {
                // One exit decision per run (plan 90 L1): a repeated Close /
                // exit request never writes the slot a second time.
                if status.borrow().exit_reason.is_some() {
                    let line = format!(
                        "exit: repeated close/finish ignored ({}) — the exit was already handled",
                        requested.as_str()
                    );
                    println!("{line}");
                    log::warn!("{line}");
                    wref.request_close();
                    return Flow::Exit;
                }
                // Plan 90 L1: a presented frame means the world is established;
                // a close / Escape / normal exit before it is a cancelled start.
                let mut requested = requested;
                if let Some(st) = state.as_deref_mut() {
                    if let Err(e) = st.stop_owner("exit") {
                        log::error!("{e}");
                        record_first_error(&error, e);
                        requested = ExitReason::Fatal;
                    }
                }
                let world_established = state.as_ref().is_some_and(|st| st.presented_since_attach);
                let reason = requested.effective(world_established);
                {
                    let mut s = status.borrow_mut();
                    s.exit_reason = Some(reason);
                    if let Some(st) = state.as_ref() {
                        s.frames_presented = st.frames_done;
                        s.player = st.playing();
                        s.sim = st.sim.is_some();
                        s.lua |= st.ui_lua.is_some();
                    }
                }
                let line = format!(
                    "exit: reason {} (world established: {world_established})",
                    reason.as_str()
                );
                println!("{line}");
                log::info!("{line}");
                // Plan 53 §2 M2: the FPS wall clock stops when the loop ends,
                // before the exit save, the slot flush and the PNG readback.
                let run_wall_ms = state
                    .as_ref()
                    .map(|st| st.start.elapsed().as_secs_f64() * 1000.0)
                    .unwrap_or(0.0);
                if let Some(st) = state.as_deref_mut() {
                    st.weather.sync_state(&cvars_for_handler);
                }
                // Exit saves (plan 53 S1, plan 90 L1): every save goes through
                // the background IO worker; the exit-save policy decides
                // whether a new `--save <slot>` snapshot may replace the main
                // slot, and whatever was already accepted (autosaves, F5,
                // save-menu saves) still finishes with a bounded wait.
                {
                    let mut store = save_store_for_handler.borrow_mut();
                    let decision = exit_gate.borrow_mut().decide(reason, world_established);
                    let outcome = if let Some(st) = state.as_ref() {
                        // `--save <slot>`: write the world save before the
                        // window / GPU resources are dropped (only when the
                        // policy allows it).
                        let inputs = save_app::SaveInputs {
                            renderer: Some(&st.renderer),
                            props: st.prop.as_ref(),
                            sim: st.sim.as_ref(),
                            player: st.player.as_ref(),
                            items: st.items.as_ref(),
                            ui_lua: st.ui_lua.as_ref(),
                            cvars: &cvars_for_handler,
                        };
                        run_exit_save(&mut store, cfg.save.as_deref(), &inputs, &decision)
                    } else {
                        // No window state: never write a new snapshot, still
                        // finish accepted background writes with the bound.
                        let inputs = save_app::SaveInputs {
                            renderer: None,
                            props: None,
                            sim: None,
                            player: None,
                            items: None,
                            ui_lua: None,
                            cvars: &cvars_for_handler,
                        };
                        run_exit_save(&mut store, cfg.save.as_deref(), &inputs, &decision)
                    };
                    if let Some(report) = outcome.report {
                        let line = format!(
                            "save: slot '{}' -> {} ({} bytes, {:.2} ms build, {:.2} ms encode, {:.2} ms queue wait, {:.2} ms write, tick {}, level '{}', {} section(s))",
                            report.slot,
                            report.path.display(),
                            report.bytes,
                            report.build_ms,
                            report.encode_ms,
                            report.queue_wait_ms,
                            report.save_ms,
                            report.metadata.tick,
                            report.metadata.level,
                            report.sections.len()
                        );
                        println!("{line}");
                        log::info!("{line}");
                    }
                    if let Some(why) = outcome.skipped {
                        if let Some(slot) = cfg.save.as_deref() {
                            let line = format!(
                                "save: exit snapshot for slot '{slot}' skipped ({why})"
                            );
                            println!("{line}");
                            log::warn!("{line}");
                        }
                    }
                    if let Some(e) = outcome.error {
                        let slot = cfg.save.as_deref().unwrap_or("?");
                        log::error!("--save {slot}: {e}");
                        eprintln!("error: --save {slot}: {e}");
                        record_first_error(&error, format!("--save {slot}: {e}"));
                    }
                    if outcome.flush_failed > 0 {
                        let line = format!(
                            "save: {} background write(s) failed before exit",
                            outcome.flush_failed
                        );
                        log::error!("{line}");
                        eprintln!("error: {line}");
                        record_first_error(&error, line);
                    }
                    if !outcome.flush_pending.is_empty() {
                        let line = format!(
                            "save: {} slot(s) still pending after the bounded exit wait ({} ms): {}",
                            outcome.flush_pending.len(),
                            save_app::EXIT_FLUSH_TIMEOUT_MS,
                            outcome.flush_pending.join(", ")
                        );
                        println!("{line}");
                        log::warn!("{line}");
                    }
                    // The IO thread already logged each outcome; print the
                    // lines that the frame loop did not drain yet.
                    for event in store.take_save_events() {
                        if event.is_written() {
                            println!("{}", event.line());
                        } else {
                            eprintln!("{}", event.line());
                        }
                    }
                }
                if let Some(st) = state.as_ref() {
                    st.device.poll(true);
                    if let Err(e) = capture_screenshot(&cfg, &*st.device, &st.renderer) {
                        log::error!("screenshot failed: {e}");
                        record_first_error(&error, e);
                    }
                    let wall_ms = run_wall_ms;
                    if let Some(b) = st.body.as_ref() {
                        b.report_feet();
                    }
                    print_summary(
                        &*st.device,
                        &st.renderer,
                        st.npcs.as_ref(),
                        st.sim.as_ref(),
                        st.sim_view.as_ref(),
                        st.player.as_ref(),
                        st.ui.as_ref(),
                        st.ui_lua.as_ref(),
                        st.cull.as_ref(),
                        st.frames_done,
                        wall_ms,
                    );
                    let level = st.sim.as_ref().map(|rt| rt.level.as_str()).or(cfg.level.as_deref());
                    if let Err(e) = st.frame_stats.timeline.finish(level.unwrap_or("procedural")) {
                        log::error!("MT0 trace write failed: {e}");
                        record_first_error(&error, format!("MT0 trace write failed: {e}"));
                    }
                    if let Some(line) = st.frame_stats.telemetry_line() {
                        println!("{line}");
                        log::info!("{line}");
                    }
                    if let Some(line) = st.stats_sampler.statistics_line() {
                        println!("{line}");
                        log::info!("{line}");
                    }
                    if let Some(marks) = st.renderer.gpu_marks_report() {
                        let line = marks.line();
                        println!("{line}");
                        log::info!("{line}");
                    }
                    if let Some(d) = st.details.as_ref() {
                        let line = d.summary_line();
                        println!("{line}");
                        log::info!("{line}");
                    }
                    if let Some(w) = st.weapon.as_ref() {
                        let line = w.stats_line();
                        println!("{line}");
                        log::info!("{line}");
                    }
                    {
                        let cs = st.cutaway.stats();
                        if cs.recasts > 0 || cs.uploads > 0 {
                            let line = cs.summary_line();
                            println!("{line}");
                            log::info!("{line}");
                        }
                    }
                    // Statistics overlay + console report on exit: the last
                    // `stats` summary (FPS / GPU passes / sim ratio / memory)
                    // goes to the log so headless test runs can read it.
                    if let Some(ui) = st.ui_lua.as_ref() {
                        let overlay = ui.overlays().stats();
                        if overlay.is_on() {
                            let summary = st.stats_summary.get();
                            for line in crate::stats_app::report_lines(&summary, overlay.mode().as_str())
                            {
                                println!("{line}");
                                log::info!("{line}");
                            }
                        }
                    }
                    if st.console.visible() {
                        log::info!("console: {} log line(s) at exit", st.console.log().len());
                    }
                    if let Some(aud) = audio_for_handler.borrow().as_ref() {
                        for line in aud.report_lines() {
                            println!("{line}");
                            log::info!("{line}");
                        }
                        aud.shutdown();
                    }
                }
                // Clean network shutdown (sends Disconnect to the peers; logs
                // `net: listening stopped` for a host).
                if let Some(st) = state.as_deref_mut() {
                    if let Some(session) = st.net.as_mut() {
                        session.shutdown();
                    }
                }
                wref.request_close();
                Flow::Exit
            };

            if let Some(st) = state.as_deref_mut().filter(|st| st.pending_load.is_some()) {
                match &event {
                    PlatformEvent::Input(InputEvent::CloseRequested) => {
                        save_ui::cancel_load(st);
                        return finish(&mut state, wref, ExitReason::Cancelled);
                    }
                    PlatformEvent::Input(InputEvent::Key { key: gwe_platform::Key::Escape, pressed: true, repeat: false }) => {
                        save_ui::cancel_load(st);
                        wref.request_redraw();
                        return Flow::Continue;
                    }
                    PlatformEvent::Suspended => save_ui::cancel_load(st),
                    PlatformEvent::Input(InputEvent::Key { .. } | InputEvent::Text(_)
                        | InputEvent::ModifiersChanged { .. } | InputEvent::MouseButton { .. } | InputEvent::MouseWheel { .. }
                        | InputEvent::MouseMoved { .. } | InputEvent::MouseDelta { .. }) => {
                        return Flow::Continue;
                    }
                    _ => {}
                }
            }

            // A late event from the previous window cannot submit a command,
            // advance the clock or save a suspended session.
            if state.as_ref().is_some_and(|st| st.surface.is_none()) {
                match &event {
                    PlatformEvent::Resumed(_) | PlatformEvent::Suspended => {}
                    PlatformEvent::Input(InputEvent::CloseRequested) => {
                        return finish(&mut state, wref, ExitReason::WindowClose);
                    }
                    _ => return Flow::Continue,
                }
            }
            // No redraw means no consumer for MT6's bounded FX queues.
            // Use the normal input barrier and keep the final same-epoch
            // effects for exactly one delivery on the first visible frame.
            if let Some(st) = state.as_deref_mut() {
                let hidden = match &event {
                    PlatformEvent::Input(InputEvent::Occluded(value)) => Some(*value),
                    PlatformEvent::Input(InputEvent::Resized { width, height }) => {
                        Some(*width == 0 || *height == 0)
                    }
                    PlatformEvent::Input(InputEvent::PresentReset) => Some(false),
                    PlatformEvent::RedrawRequested if st.presentation.hidden() => {
                        return Flow::Continue;
                    }
                    _ => None,
                };
                if let Some(hidden) = hidden {
                    if st.presentation.visibility(st.threaded, hidden) {
                        if let Err(e) = st.revoke_owner_input("hidden") {
                            record_first_error(&error, e);
                            return finish(&mut state, wref, ExitReason::Fatal);
                        }
                        st.cancel_local_input();
                        log::info!("mt6 hidden: tick={}", st.visible_tick());
                    }
                }
            }
            // ---- in-game console input routing (plan 40 §2) -----------------
            // While open the console consumes every input event (typing, wheel
            // scroll, clicks) so the game / Lua UI / HUD never see it; while
            // closed only Backquote / F10 (open) and the toggle keys return a
            // non-`None` action. `Escape` / the same key close it.
            // Stamp before routing. Only a gameplay Jump edge can claim this event.
            let arrival = if matches!(&event, PlatformEvent::Input(InputEvent::Key { .. } | InputEvent::MouseButton { .. }))
                && gwe_profiler::mode().collects_metrics()
            {
                state.as_ref().map(|st| st.start.elapsed().as_secs_f64() * 1000.0)
            } else {
                None
            };
            macro_rules! route_input {
                ($operation:expr) => {
                    match $operation {
                        Ok(value) => value,
                        Err(e) => {
                            record_first_error(&error, e);
                            return finish(&mut state, wref, ExitReason::Fatal);
                        }
                    }
                };
            }
            if let PlatformEvent::Input(ev) = &event {
                if let Some(st) = state.as_deref_mut() {
                    let is_device = matches!(ev, InputEvent::Key { .. } | InputEvent::Text(_)
                        | InputEvent::MouseButton { .. } | InputEvent::MouseWheel { .. }
                        | InputEvent::MouseMoved { .. } | InputEvent::MouseDelta { .. });
                    match ev {
                        InputEvent::Focused(focused) => {
                            st.input.focused = *focused;
                            if !focused {
                                st.input.shift = false;
                                st.drop_ui_gesture();
                            }
                            route_input!(st.reconcile_input(wref, *focused));
                        }
                        InputEvent::ModifiersChanged { shift, .. } => st.input.shift = *shift,
                        InputEvent::CursorCaptureChanged { captured } => {
                            // A queued notification may refer to a superseded request.
                            if *captured != wref.is_cursor_captured() {
                                return Flow::Continue;
                            }
                            route_input!(st.reconcile_input(wref, false));
                        }
                        _ if is_device && !st.input.focused => return Flow::Continue,
                        _ if is_device && !matches!(ev, InputEvent::MouseMoved { .. } | InputEvent::MouseDelta { .. }) => {
                            route_input!(st.reconcile_input(wref, false));
                        }
                        _ => {}
                    }
                    if is_device && !st.console.visible() && !save_ui::menu_is_open(st)
                        && st.ui_lua.as_ref().is_some_and(|ui| ui.is_capturing_input()) {
                        st.input.feed(ev);
                        st.input.clear();
                        if let Some(ui) = st.ui_lua.as_mut() {
                            ui.poll_input_capture();
                        }
                        return Flow::Continue;
                    }
                    // Overlay motion consumes no visible state and needs no redraw.
                    if st.console.visible() && matches!(ev, InputEvent::MouseMoved { .. }
                        | InputEvent::MouseDelta { .. } | InputEvent::MouseButton { .. }) {
                        return Flow::Continue;
                    }
                    let was_closed = !st.console.visible();
                    let action = if was_closed && save_ui::menu_is_open(st) {
                        console_app::ConsoleAction::None
                    } else {
                        let WindowedState {
                            console,
                            ui_lua,
                            camera_override,
                            stats_summary,
                            net,
                            sim,
                            player,
                            items,
                            cull,
                            prop,
                            weather,
                            renderer,
                            ..
                        } = st;
                        let mut host = console_host::AppConsoleHost {
                            props: prop.as_mut(),
                            lua: ui_lua.as_mut(),
                            camera: camera_override,
                            cvars: cvars_for_handler.clone(),
                            stats: stats_summary.clone(),
                            echo: false,
                            net: net.as_ref(),
                            sim: sim.as_mut(),
                            player: player.as_mut(),
                            items: items.as_mut(),
                            cull: cull.as_mut(),
                            weather_owner: Some(weather),
                            save_renderer: Some(renderer),
                            save_store: Some(&mut *save_store_for_handler.borrow_mut()),
                            registries: Some(registry_for_handler.as_ref()),
                            mandatory_failure: None,
                        };
                        console.handle_input(ev, &mut host)
                    };
                    if action != console_app::ConsoleAction::None {
                        // Backquote / F10 opened the console in a run without a
                        // UI pass: create the overlay-only pass lazily so the
                        // panel is drawn from the next frame on.
                        if st.console.visible() && was_closed && st.ui_lua.is_none() {
                            match ui_lua_app::LuaUiApp::load_overlay_only(
                                &cfg.root,
                                &cfg.ui_lang,
                                bindings.clone(),
                                lazy_items.clone(),
                                lazy_inventory.clone(),
                                lazy_actor.clone(),
                                cvars_for_handler.clone(),
                            ) {
                                Ok(mut app) => {
                                    app.set_user_scale(cfg.lua_ui_scale);
                                    st.ui_lua = Some(app);
                                }
                                Err(e) => log::warn!("console: UI pass not started: {e}"),
                            }
                        }
                        if st.console.visible() && was_closed {
                            st.drop_ui_gesture();
                        }
                        route_input!(st.reconcile_input(wref, true));
                        return match action {
                            console_app::ConsoleAction::QuitRequested => {
                                finish(&mut state, wref, ExitReason::Normal)
                            }
                            _ => {
                                wref.request_redraw();
                                Flow::Continue
                            }
                        };
                    }
                }
            }
            match event {
                PlatformEvent::Resumed(window) => {
                    if let Some(st) = state.as_deref_mut() {
                        if let Err(e) = st.attach_window(&window, &cfg) {
                            record_first_error(&error, e);
                            return finish(&mut state, wref, ExitReason::Fatal);
                        }
                        return Flow::Continue;
                    }
                    let result = initialize_window_state(|| {
                        let level_assets = level_for_handler.borrow_mut().take();
                        let mut display = display.take().ok_or("display already consumed")?;
                        let GpuStartup { instance, surface, device, mut renderer, format,
                            render_w, render_h, focus } = *match prepared_gpu.take() {
                            Some(gpu) => gpu,
                            None => {
                                let instance = WgpuInstance::with_backend(cfg.backend).map_err(rerr)?;
                                let surface = instance.create_surface(&SharedWindow::new(window.clone())).map_err(rerr)?;
                                prepare_gpu(
                                    &cfg, instance, surface, level_assets.as_deref(),
                                    &mut display, &startup::Cancel::default(),
                                )?
                            }
                        };
                        let DisplayAssets {
                            npcs, sim_view, viewmodel, offhand, body, ui, details,
                        } = *display;
                        let mut ui_lua = ui_lua_for_handler.borrow_mut().take();
                        if let Some(lua_ui) = ui_lua.as_mut() {
                            lua_ui.reattach();
                        }
                        let items = items_for_handler.borrow_mut().take();
                        let weapon = weapon_for_handler.borrow_mut().take();
                        let sim = sim_for_handler.borrow_mut().take();
                        let mut player = player_for_handler.borrow_mut().take();
                        let cull = cull::CullContext::from_scene(
                            level_assets.as_deref(), renderer.views(), items.as_ref(), &cfg,
                        );
                        print_cull_mode(&cull, &cfg);
                        save_store_for_handler.borrow_mut().scene_bytes = level_assets.as_deref()
                            .filter(|_| cull.is_some()).map_or(0, level::LevelAssets::cull_bytes);
                        let prop = startup_prop.take();
                        drop(level_assets);
                        if let Some(pl) = player.as_ref() {
                            pl.apply_views(renderer.views_mut(), focus.unwrap_or_default());
                        }
                        // `--free-cam`: inspection camera starting at the
                        // `--camera` pose, else at the default Primary camera.
                        // The view fov / near / far come from the same orbit
                        // camera setup as the regular path (time-independent),
                        // so `--free-cam --camera P` renders like `--camera P`.
                        let free_cam = if cfg.free_cam {
                            match focus {
                                Some(f) => animate_views(renderer.views_mut(), f, 0.0),
                                None => animate_default_views(renderer.views_mut(), 0.0),
                            }
                            Some(match cfg.camera {
                                Some(pose) => free_cam::FreeCam::from_camera_pose(pose),
                                None => free_cam::FreeCam::from_view(&renderer.views()[0]),
                            })
                        } else {
                            None
                        };
                        // Plan 62 §4 T2/T3: this window's world identity, its first
                        // published version and the session bound to the world (not
                        // to the thread that created the session).
                        let epoch = sim.as_ref().map_or(1, |rt| rt.world_epoch());
                        let world_id = world_barrier::mount_world_at(epoch);
                        world_barrier::set_active_world(world_id);
                        save_store_for_handler.borrow_mut().bind_world(world_id);
                        let mut world_views = world_view::WorldViewStore::new(epoch);
                        world_views.publish_weapons = cfg.sim_render > 0 && world_view::equipment_enabled(cfg.travel_alife);
                        if let Some(rt) = sim.as_ref() {
                            world_views.publish_world(&rt.sim, rt.alpha());
                        }
                        let net = net_for_handler.borrow_mut().take();
                        let mut weather = weather_app::WeatherRuntime::new(&cfg);
                        weather.climate.tracks = renderer.snow_tracks();
                        if let Some(pl) = player.as_mut().filter(|_| net.is_none()) {
                            pl.set_snow_tracks(renderer.snow_tracks());
                        }
                        if let Some(session) = net.as_ref() {
                            let role = match session.role() {
                                net_app::NetRole::Host => world_barrier::WorldRole::Host,
                                net_app::NetRole::Client => world_barrier::WorldRole::Client,
                            };
                            world_barrier::bind_session(world_id, role);
                        }
                        let started_at = Instant::now();
                        let mut frame_stats = frame_pace::FrameStats::new_at(started_at);
                        frame_stats.timeline = mt_timeline::Timeline::from_env();
                        frame_stats.timeline.reset_world(epoch);
                        Ok(WindowedState {
                            prop,
                            // The network session still owns its synchronous tick loop.
                            threaded: !cfg.level_transitions && sim.is_some() && net.is_none() && cfg.moving_prop.is_none(),
                            owner: None,
                            presentation: Default::default(),
                            owner_tail: None,
                            world: world_id,
                            world_generation: epoch,
                            world_views,
                            client_corpses: Default::default(),
                            remote_npc_world: world_view::RemoteNpcWorld::new(
                                &cfg.root, cfg.net_connect.is_some() && world_view::equipment_enabled(true),
                            ),
                            npc_snow: npc_snow::NpcSnow::default(),
                            sim_shots: (sim.is_some() && audio_for_handler.borrow().is_some())
                                .then(sim_app::ShotFrame::default),
                            surface: Some(surface),
                            instance,
                            surface_format: format,
                            presented_since_attach: false,
                            surface_retry: SurfaceRetry::default(),
                            gpu_retry: SurfaceRetry::default(),
                            device,
                            renderer,
                            start: started_at,
                            frames_done: 0,
                            focus,
                            npcs,
                            viewmodel,
                            weapon,
                            offhand,
                            body,
                            last_frame: started_at,
                            sim,
                            sim_view,
                            player,
                            input: PlayInput::new(bindings.clone()),
                            free_cam,
                            ui,
                            ui_lua,
                            live_dialog_speaker: None,
                            companion_response: None,
                            cull,
                            details,
                            items,
                            console: console_for_handler
                                .borrow_mut()
                                .take()
                                .unwrap_or_else(|| console_app::ConsoleApp::new(cvars_for_handler.clone())),
                            runtime: cvars_runtime::RuntimeCvars::new(&cvars_for_handler),
                            camera_override: cfg.camera,
                            motion: Default::default(),
                            fire_camera: Default::default(),
                            stats_sampler: stats_app::StatsSampler::new(),
                            stats_summary: stats_for_handler.clone(),
                            frame_stats,
                            frame_pacer: frame_pace::FramePacer::new(),
                            last_cap: None,
                            frame_attempts: 0,
                            cursor_capture_wanted: false,
                            router: ui_router::WindowInputRouter::new(),
                            applied_window_mode: cfg.window_mode,
                            applied_window_resolution: (render_w, render_h),
                            net,
                            cutaway: cutaway_app::CutawayApp::new(cfg.cutaway_entities.clone()),
                            save_menu_was_open: false,
                            pending_load: None,
                            weather_cursor: CampaignWeather::default(),
                            weather,
                        })
                    });
                    match result {
                        Ok(mut st) => {
                            // Gameplay wants the cursor: free-cam always, play
                            // when there is no Lua UI menu (menu keeps it free
                            // until Enter / a click enters the game).
                            let pause_reason = st.ui_lua.as_ref().and_then(|ui| ui.startup_pause_reason());
                            st.cursor_capture_wanted = cfg.free_cam
                                || (cfg.play && st.playing() && pause_reason.is_none());
                            if cfg.free_cam {
                                // Capture the cursor for mouse look (Escape
                                // toggles the release) and log the controls.
                                window.set_cursor_capture(true);
                                st.input.captured = window.is_cursor_captured();
                                st.input.paused = !st.input.captured;
                                if let Some(fc) = st.free_cam.as_ref() {
                                    log::info!("{}", free_cam::CONTROLS_HELP);
                                    log::info!(
                                        "free-cam: cursor capture -> captured {} (pose {:.1},{:.1},{:.1} yaw {:.0} pitch {:.0}, speed {:.1} m/s)",
                                        st.input.captured,
                                        fc.position.x,
                                        fc.position.y,
                                        fc.position.z,
                                        fc.yaw.to_degrees(),
                                        fc.pitch.to_degrees(),
                                        fc.speed,
                                    );
                                }
                            }
                            if cfg.play && st.playing() {
                                if let Some(reason) = pause_reason {
                                    // Lua UI menu: keep the cursor free so the
                                    // screen is clickable; Escape / a UI click
                                    // switches between menu and gameplay.
                                    window.set_cursor_capture(false);
                                    st.input.captured = window.is_cursor_captured();
                                    st.input.paused = true;
                                    log::info!(
                                        "play+ui_lua: {reason} owns input (captured {}, paused {}). Close the panel, then press Enter or click to play",
                                        st.input.captured,
                                        st.input.paused
                                    );
                                } else {
                                    // Capture the cursor for first-person mouse look.
                                    window.set_cursor_capture(true);
                                    st.input.captured = window.is_cursor_captured();
                                    st.input.paused = !st.input.captured;
                                    log::info!(
                                        "play: cursor capture requested -> captured {} (paused {})",
                                        st.input.captured,
                                        st.input.paused
                                    );
                                }
                            }
                            if st.net.is_none() && cfg.dialog.as_deref() == Some(live_dialog::ID) {
                                let store = save_store_for_handler.borrow();
                                match st.open_live_dialog(store.level(), true) {
                                    Ok(()) => route_input!(st.reconcile_input(&window, true)),
                                    Err(error) => log::warn!("dialog: cannot open {}: {error}", live_dialog::ID),
                                }
                            }
                            if st.console.visible() {
                                // Started with `--console`: the console owns
                                // the pointer, release the gameplay capture.
                                window.set_cursor_capture(false);
                                st.input.captured = false;
                                st.input.paused = true;
                                st.input.clear();
                            }
                            {
                                let mut s = status.borrow_mut();
                                s.frames_presented = st.frames_done;
                                s.player = st.playing();
                                s.sim = st.sim.is_some();
                                s.lua = st.ui_lua.is_some();
                            }
                            state = Some(st);
                            *window_resumed_for_handler.borrow_mut() = true;
                            window.request_redraw();
                            Flow::Continue
                        }
                        Err(e) => {
                            log::error!("windowed init failed: {e}");
                            status.borrow_mut().exit_reason = Some(ExitReason::Fatal);
                            record_first_error(&error, e);
                            window.request_close();
                            Flow::Exit
                        }
                    }
                }
                PlatformEvent::Input(InputEvent::CloseRequested) => {
                    finish(&mut state, wref, ExitReason::WindowClose)
                }
                PlatformEvent::Input(InputEvent::Text(text)) => {
                    if let Some(st) = state.as_deref_mut() {
                        if !st.input.captured && !host_panels(st).blocks_gameplay()
                            && !save_ui::menu_is_open(st)
                        {
                            let (w, h) = st.renderer.primary_size();
                            if let Some(ui) = st.ui_lua.as_mut() {
                                ui.send_text([w as f32, h as f32], &text);
                            }
                        }
                    }
                    Flow::Continue
                }
                PlatformEvent::Input(InputEvent::Key { key, pressed, repeat }) => {
                    let event = InputEvent::Key {
                        key,
                        pressed,
                        repeat,
                    };
                    // Save / load menu (44D): while open it owns every key
                    // (modal overlay; F3 / F5 / F9 and the gameplay never see it).
                    if let Some(st) = state.as_deref_mut() {
                        if crate::save_ui::menu_is_open(st) {
                            let mut store = save_store_for_handler.borrow_mut();
                            // Explicit save origin (plan 68 D1): the state
                            // of the completed tick goes into the cvar first.
                            st.weather.sync_state(&cvars_for_handler);
                            let shift = st.input.shift;
                            crate::save_ui::handle_menu_key(
                                st,
                                key,
                                shift,
                                pressed,
                                repeat,
                                &mut store,
                                &cvars_for_handler,
                            );
                            st.input.end_frame();
                            wref.request_redraw();
                            return Flow::Continue;
                        }
                    }
                    // F3 (console closed, handled above: the console swallows
                    // every key while open): cycle the statistics overlay
                    // Off → Compact → Detailed → Full → Off (`r_showfps`).
                    if key == gwe_platform::Key::F3 && pressed && !repeat {
                        if let Some(st) = state.as_deref_mut() {
                            if st.ui_lua.is_none() {
                                match ui_lua_app::LuaUiApp::load_overlay_only(
                                    &cfg.root,
                                    &cfg.ui_lang,
                                    bindings.clone(),
                                    lazy_items.clone(),
                                    lazy_inventory.clone(),
                                    lazy_actor.clone(),
                                    cvars_for_handler.clone(),
                                ) {
                                    Ok(mut app) => {
                                        app.set_user_scale(cfg.lua_ui_scale);
                                        st.ui_lua = Some(app);
                                    }
                                    Err(e) => log::warn!("F3: UI pass not started: {e}"),
                                }
                            }
                            if let Some(ui) = st.ui_lua.as_mut() {
                                let mode = ui.toggle_stats_mode();
                                log::info!("F3: stats overlay {}", mode.as_str());
                                // Plan 63 M1: a fresh allocator walk on the next
                                // sample when the new mode consumes the detailed
                                // report (explicit request, bypasses the interval).
                                if matches!(
                                    mode,
                                    gwe_ui::OverlayMode::Detailed | gwe_ui::OverlayMode::Full
                                ) {
                                    st.stats_sampler.request_gpu_report();
                                }
                                wref.request_redraw();
                            }
                        }
                        return Flow::Continue;
                    }
                    // Free camera (`--free-cam`): the gameplay action state
                    // drives WASD / Space / Ctrl / Shift; Escape releases and
                    // re-captures the cursor (never exits the app).
                    if cfg.free_cam {
                        if let Some(st) = state.as_deref_mut() {
                            if st.free_cam.is_some() && !st.input.blocked {
                                if key == gwe_platform::Key::Escape && pressed && !repeat {
                                    let captured = !wref.is_cursor_captured();
                                    wref.set_cursor_capture(captured);
                                    st.cursor_capture_wanted = captured;
                                    st.input.captured = wref.is_cursor_captured();
                                    st.input.paused = !st.input.captured;
                                    if !st.input.captured {
                                        st.input.clear();
                                    }
                                    st.input.end_frame();
                                    log::info!(
                                        "free-cam: cursor capture -> captured {} (paused {})",
                                        st.input.captured,
                                        st.input.paused
                                    );
                                    return Flow::Continue;
                                }
                                if st.input.captured {
                                    st.input.set_context(Context::Gameplay);
                                    st.input.feed(&event);
                                    route_input!(st.apply_host_command(wref));
                                }
                                return Flow::Continue;
                            }
                        }
                    }
                    // Re-evaluate the campaign or explicitly selected dialogue
                    // graph after gameplay changed inventory or restored a save.
                    if key == gwe_platform::Key::KeyJ && cfg.play {
                        if let (Some(id), Some(st)) = (cfg.dialog.as_deref().or_else(|| cfg.lua_campaign.then_some(live_dialog::ID)), state.as_deref_mut()) {
                            if st.playing() && st.input.captured && !st.input_layer_open() {
                                if pressed && !repeat {
                                    if st.ui_lua.is_some() {
                                        let result = if id == live_dialog::ID {
                                            if let Some(net) = st.net.as_mut() {
                                                if net.travel_target().is_none() {
                                                    net.request_order(10);
                                                }
                                                Ok(())
                                            } else {
                                                st.open_live_dialog(save_store_for_handler.borrow().level(), cfg.dialog.is_some())
                                            }
                                        } else {
                                            st.ui_lua.as_mut().unwrap().open_dialog(id)
                                        };
                                        if let Err(error) = result {
                                            log::warn!("dialog: cannot reopen {id}: {error}");
                                        }
                                        route_input!(st.reconcile_input(wref, true));
                                        wref.request_redraw();
                                    }
                                }
                                return Flow::Continue;
                            }
                        }
                    }
                    if key == gwe_platform::Key::KeyP {
                        if let Some(st) = state.as_deref_mut() {
                            let pda_open = st.ui_lua.as_ref().is_some_and(|ui| ui.pda_open());
                            if pda_open || (cfg.play && st.playing() && st.input.captured
                                && !st.input_layer_open())
                            {
                                if pressed && !repeat {
                                    if st.ui_lua.is_none() {
                                        match ui_lua_app::LuaUiApp::load_overlay_only(
                                            &cfg.root, &cfg.ui_lang, bindings.clone(), lazy_items.clone(),
                                            lazy_inventory.clone(), lazy_actor.clone(), cvars_for_handler.clone(),
                                        ) {
                                            Ok(mut ui) => {
                                                ui.set_user_scale(cfg.lua_ui_scale);
                                                st.ui_lua = Some(ui);
                                            }
                                            Err(error) => log::warn!("PDA: UI pass not started: {error}"),
                                        }
                                    }
                                    if let Some(ui) = st.ui_lua.as_mut() {
                                        ui.toggle_pda();
                                        route_input!(st.reconcile_input(wref, true));
                                        wref.request_redraw();
                                    }
                                }
                                return Flow::Continue;
                            }
                        }
                    }
                    // HUD overlay (`--ui-hud`): Tab / I toggle the inventory
                    // panel, arrows / Enter / Space / Escape drive the open
                    // panel. Consumed keys never reach the Lua screen or the
                    // gameplay input.
                    if let Some(st) = state.as_deref_mut() {
                        let dialog_active = host_panels(st).dialog;
                        let hud_active = host_panels(st).hud_inventory;
                        if hud_active || dialog_active {
                            let overlay_key = match key {
                                k if hud_active && st.input.input.inventory_key(k) => Some(UiKey::Tab),
                                gwe_platform::Key::ArrowUp => Some(UiKey::Up),
                                gwe_platform::Key::ArrowDown => Some(UiKey::Down),
                                gwe_platform::Key::ArrowLeft => Some(UiKey::Left),
                                gwe_platform::Key::ArrowRight => Some(UiKey::Right),
                                gwe_platform::Key::Enter => Some(UiKey::Enter),
                                gwe_platform::Key::Space => Some(UiKey::Space),
                                gwe_platform::Key::Escape => Some(UiKey::Escape),
                                _ => None,
                            };
                            if let Some(k) = overlay_key {
                                let (w, h) = st.renderer.primary_size();
                                let viewport = [w.max(1) as f32, h.max(1) as f32];
                                let consumed = match st.ui_lua.as_mut() {
                                    Some(ui) => {
                                        ui.send_dialog_key(viewport, k, pressed, repeat)
                                            || ui.send_hud_key(viewport, k, pressed, repeat)
                                    }
                                    None => false,
                                };
                                if consumed {
                                    route_input!(st.reconcile_input(wref, true));
                                    return Flow::Continue;
                                }
                            }
                        }
                    }
                    let panels = state
                        .as_ref()
                        .map_or(ui_router::HostPanels::default(), |st| host_panels(st));
                    let (playing, captured) = state.as_ref().map_or((false, false), |st| {
                        (cfg.play && st.playing(), st.input.captured)
                    });
                    // Captured in game → Gameplay actions, otherwise menu actions.
                    let context = if playing && captured {
                        Context::Gameplay
                    } else {
                        Context::Menu
                    };
                    let Some(st) = state.as_deref_mut() else {
                        // Before the window state exists only Escape exits.
                        early_input.set_context(Context::Menu);
                        early_input.feed(&event);
                        let cancel = early_input.just_pressed(ActionId::UiCancel);
                        early_input.end_frame();
                        return if cancel {
                            finish(&mut state, wref, ExitReason::Escape)
                        } else {
                            Flow::Continue
                        };
                    };
                    st.input.set_context(context);
                    if context == Context::Gameplay {
                        // Plan 75 M3: an open host panel (HUD inventory,
                        // dialogue, console) owns the keyboard. The panel's
                        // own keys were delivered above; any other key is
                        // dropped here so Fire / Reload / Use / movement and
                        // quick save / load never fire behind it.
                        let jump_before = st.input.just_pressed(ActionId::Jump);
                        if !feed_gameplay_input(&mut st.input, panels, &event) {
                            st.input.end_frame();
                            return Flow::Continue;
                        }
                        if !jump_before && st.input.just_pressed(ActionId::Jump) {
                            if let Some(at) = arrival {
                                st.frame_stats.timeline.jump_pressed(at);
                            }
                        }
                        // Quick save / load (F5 / F9) are read once per frame at the
                        // frame boundary (plan 67 Q4): `just_pressed` stays set until
                        // `end_frame`, so checking it here per key event fired again
                        // for every later event of the same physical press (F9 down
                        // then up, F9 followed by another key, OS auto-repeat).
                        route_input!(st.apply_host_command(wref));
                        return Flow::Continue;
                    }
                    if panels.blocks_gameplay() {
                        return Flow::Continue;
                    }
                    if st.ui_lua.as_ref().is_some_and(|ui| ui.editing_text()) {
                        use gwe_platform::Key;
                        use gwe_ui::TextInput;
                        let command = match key {
                            Key::Backspace => Some(TextInput::Backspace),
                            Key::Delete => Some(TextInput::Delete),
                            Key::Home => Some(TextInput::Home),
                            Key::End => Some(TextInput::End),
                            Key::ArrowLeft => Some(TextInput::Left),
                            Key::ArrowRight => Some(TextInput::Right),
                            _ => None,
                        };
                        if let Some(cmd) = command {
                            if pressed {
                                let (w,h) = st.renderer.primary_size();
                                if let Some(ui) = st.ui_lua.as_mut() {
                                    ui.send_event([w as f32, h as f32], UiEvent::Text(cmd));
                                }
                            }
                            return Flow::Continue;
                        }
                        // Printable input follows as a translated Text event.
                        if !matches!(key, Key::Enter | Key::NumpadEnter | Key::Escape | Key::Tab
                            | Key::ShiftLeft | Key::ShiftRight) {
                            return Flow::Continue;
                        }
                    }
                    let decision = st.menu_device(&event, cfg.play, wref);
                    if decision.exit {
                        return finish(&mut state, wref, ExitReason::Escape);
                    }
                    Flow::Continue
                }
                PlatformEvent::Input(InputEvent::MouseButton { button, pressed }) => {
                    let ui_button = match button {
                        MouseButton::Left => Some(UiPointerButton::Left),
                        MouseButton::Right => Some(UiPointerButton::Right),
                        MouseButton::Middle => Some(UiPointerButton::Middle),
                        _ => None,
                    };
                    // Save / load menu (44D): while open the panel consumes
                    // every pointer press (modal overlay).
                    if let Some(st) = state.as_deref_mut() {
                        if crate::save_ui::menu_is_open(st) {
                            if let Some(ui_button) = ui_button {
                                let event = if pressed {
                                    UiEvent::PointerDown { button: ui_button }
                                } else {
                                    UiEvent::PointerUp { button: ui_button }
                                };
                                let mut store = save_store_for_handler.borrow_mut();
                                st.weather.sync_state(&cvars_for_handler);
                                crate::save_ui::handle_menu_event(
                                    st,
                                    event,
                                    &mut store,
                                    &cvars_for_handler,
                                );
                            }
                            st.input.end_frame();
                            wref.request_redraw();
                            return Flow::Continue;
                        }
                    }
                    let panels = state
                        .as_ref()
                        .map_or(ui_router::HostPanels::default(), |st| host_panels(st));
                    let captured_gameplay = state.as_ref().map_or(false, |st| {
                        cfg.play && st.playing() && st.input.captured
                    });
                    // Plan 75 M3: while a host panel (HUD inventory, dialogue)
                    // is open, a captured game must not receive mouse buttons:
                    // the panel owns the pointer, the button is delivered to
                    // it and never to the weapon / player.
                    if captured_gameplay && panels.blocks_gameplay() {
                        if let Some(st) = state.as_deref_mut() {
                            let (w, h) = st.renderer.primary_size();
                            let viewport = [w.max(1) as f32, h.max(1) as f32];
                            if let (Some(ui_button), Some(ui)) = (ui_button, st.ui_lua.as_mut()) {
                                let event = if pressed {
                                    UiEvent::PointerDown { button: ui_button }
                                } else {
                                    UiEvent::PointerUp { button: ui_button }
                                };
                                let _ = ui.send_dialog_event(viewport, event)
                                    || ui.send_hud_event(viewport, event);
                            }
                            st.input.end_frame();
                            wref.request_redraw();
                            return Flow::Continue;
                        }
                    }
                    let lua_menu = state
                        .as_ref()
                        .map_or(false, |st| st.ui_lua.is_some() && !st.input.captured);
                    if !lua_menu {
                        // Captured in game: mouse buttons are Fire / Aim actions.
                        // Plan 75 M3: never behind an open host panel.
                        if let Some(st) = state.as_deref_mut() {
                            if (cfg.play && st.playing() || cfg.free_cam) && st.input.captured {
                                let event = InputEvent::MouseButton { button, pressed };
                                let jump_before = st.input.just_pressed(ActionId::Jump);
                                if feed_gameplay_input(&mut st.input, panels, &event)
                                    && !jump_before && st.input.just_pressed(ActionId::Jump)
                                {
                                    if let Some(at) = arrival {
                                        st.frame_stats.timeline.jump_pressed(at);
                                    }
                                }
                                if route_input!(st.apply_host_command(wref)) {
                                    return Flow::Continue;
                                }
                            }
                        }
                    }
                    if let Some(st) = state.as_deref_mut().filter(|st| !st.input.captured && !panels.blocks_gameplay()) {
                        let event = InputEvent::MouseButton { button, pressed };
                        let decision = st.menu_device(&event, cfg.play, wref);
                        if decision.exit {
                            return finish(&mut state, wref, ExitReason::Escape);
                        }
                        if decision.capture || decision.consumed {
                            return Flow::Continue;
                        }
                    }
                    if lua_menu {
                        if let (Some(st), Some(ui_button)) = (state.as_deref_mut(), ui_button) {
                            let (w, h) = st.renderer.primary_size();
                            let viewport = [w.max(1) as f32, h.max(1) as f32];
                            // HUD overlay (`--ui-hud`): an open inventory panel
                            // consumes clicks (rows, buttons, outside close)
                            // before the Lua screen or cursor capture.
                            let overlay_consumed = match st.ui_lua.as_mut() {
                                Some(ui) => {
                                    let event = if pressed {
                                        UiEvent::PointerDown { button: ui_button }
                                    } else {
                                        UiEvent::PointerUp { button: ui_button }
                                    };
                                    ui.send_dialog_event(viewport, event)
                                        || ui.send_hud_event(viewport, event)
                                }
                                None => false,
                            };
                            if overlay_consumed {
                                return Flow::Continue;
                            }
                            // Screen layer: modal & popup → focused widget. The
                            // press and its release are one gesture: a consumed
                            // press keeps the release consumed, so a click on a
                            // field never resumes the game (plan 54 UI1).
                            let route_state = ui_router::RouteState {
                                play: cfg.play && st.playing(),
                                captured: st.input.captured,
                                ui_present: true,
                            };
                            let decision = match st.ui_lua.as_mut() {
                                Some(ui) => {
                                    let mut sink = WindowUiSink { app: ui, viewport };
                                    st.router.route_pointer(
                                        route_state,
                                        ui_button,
                                        pressed,
                                        &mut sink,
                                    )
                                }
                                None => ui_router::RouteDecision::default(),
                            };
                            if decision.capture {
                                wref.set_cursor_capture(true);
                                st.cursor_capture_wanted = true;
                                st.input.captured = wref.is_cursor_captured();
                                st.input.paused = !st.input.captured;
                                log::info!(
                                    "play+ui_lua: click -> capture {} (paused {})",
                                    st.input.captured,
                                    st.input.paused
                                );
                            }
                        }
                        return Flow::Continue;
                    }
                    // Menu context without a Lua screen: a left press in a
                    // paused `--play` game restores the capture after Escape /
                    // Alt+Tab (the router keeps one ordering for both menus).
                    if let (Some(st), Some(ui_button)) = (state.as_deref_mut(), ui_button) {
                        if !st.input.captured {
                            let route_state = ui_router::RouteState {
                                play: cfg.play && st.playing(),
                                captured: st.input.captured,
                                ui_present: false,
                            };
                            let decision = st.router.route_pointer(
                                route_state,
                                ui_button,
                                pressed,
                                &mut ui_router::NoUiScreen,
                            );
                            if decision.capture {
                                wref.set_cursor_capture(true);
                                st.cursor_capture_wanted = true;
                                st.input.captured = wref.is_cursor_captured();
                                st.input.paused = !st.input.captured;
                                log::info!(
                                    "play: click -> capture {} (paused {})",
                                    st.input.captured,
                                    st.input.paused
                                );
                            }
                        }
                    }
                    Flow::Continue
                }
                PlatformEvent::Input(InputEvent::MouseDelta { dx, dy }) => {
                    // Plan 75 M3: an open host panel (HUD inventory / dialogue)
                    // owns the pointer: the mouse does not turn the camera
                    // behind it.
                    let blocked = state
                        .as_ref()
                        .map_or(false, |st| host_panels(st).blocks_gameplay());
                    if cfg.free_cam {
                        if let Some(st) = state.as_deref_mut() {
                            if st.input.captured && !st.input.paused && !blocked {
                                if let Some(fc) = st.free_cam.as_mut() {
                                    fc.look(dx as f32, dy as f32);
                                }
                            }
                        }
                    }
                    if cfg.play {
                        if let Some(st) = state.as_deref_mut() {
                            if st.input.captured && !st.input.paused && !blocked {
                                if let Some(pl) = st.player.as_mut() {
                                    pl.controller.look(dx as f32, dy as f32);
                                } else if let Some(c) = st.owner.as_mut().and_then(|o| o.look.as_mut()) {
                                    c.look(dx as f32, dy as f32);
                                }
                            }
                        }
                    }
                    Flow::Continue
                }
                PlatformEvent::Input(InputEvent::CursorCaptureChanged { .. }) => Flow::Continue,
                PlatformEvent::Input(InputEvent::Focused(focused)) => {
                    if let Some(st) = state.as_deref_mut() {
                        st.stats_sampler.set_focused(focused);
                    }
                    Flow::Continue
                }
                PlatformEvent::Input(InputEvent::Resized { width, height }) => {
                    // Plan 94 D2: the final window size is validated after
                    // every resize; `0 x n` / `n x 0` is a pause, an
                    // over-limit size is refused with a warning.
                    let max_dim = state
                        .as_ref()
                        .map(|st| st.device.capabilities().max_texture_dimension_2d)
                        .unwrap_or(0);
                    match resolution_app::classify_resize(width, height, cfg.test_scene, max_dim) {
                        Ok(gwe_render::WindowSize::Paused) => {
                            log::info!(
                                "window: {}x{} (minimised) — rendering paused",
                                width,
                                height
                            );
                        }
                        Ok(gwe_render::WindowSize::Active { width, height }) => {
                            if let Some(st) = state.as_deref_mut() {
                                match st.device.configure_surface(
                                    st.surface.as_ref().expect("attached window"),
                                    width,
                                    height,
                                    cfg.vsync,
                                ) {
                                    Ok(fmt) => {
                                        st.update_pointer((width, height));
                                        log::info!("surface resized: {}x{} ({:?})", width, height, fmt);
                                    }
                                    Err(e) => log::warn!("surface reconfigure failed: {e}"),
                                }
                            }
                        }
                        Err(e) => {
                            log::warn!("window: resize {}x{} ignored: {e}", width, height);
                        }
                    }
                    wref.request_redraw();
                    Flow::Continue
                }
                PlatformEvent::RedrawRequested => {
                    let _zframe = gwe_profiler::zone!("frame");
                    let input_zone = gwe_profiler::zone!("frame/begin");
                    let Some(st) = state.as_deref_mut() else {
                        return Flow::Continue;
                    };
                    if journey.working() {
                        if let Some(session) = st.net.as_mut() { session.poll_for_world(); }
                        // Pump the surface without sampling input or mutating either world.
                        if let Some(surface) = st.surface.as_ref() {
                            let result = match st.device.acquire_frame(surface) {
                                Ok(frame) => st.renderer.frame(Some(frame)).map(|_| ()),
                                Err(e @ RhiError::Backend(_)) => Err(e),
                                Err(_) => Ok(()), // transient window state, retry on redraw
                            };
                            if let Err(e) = result {
                                if st.gpu_retry.device_loss(&e) {
                                    match st.recover_gpu(wref, &cfg, &mut neighbors, &cvars_for_handler, &mut journey) {
                                        Ok(()) => return Flow::Continue,
                                        Err(reason) => record_first_error(&error, reason),
                                    }
                                } else {
                                    record_first_error(&error, e.to_string());
                                }
                                return finish(&mut state, wref, ExitReason::Fatal);
                            }
                        }
                        st.last_frame = Instant::now();
                        wref.request_redraw();
                        return Flow::Continue;
                    }
                    // A menu read or suspended input batch resumes before new world
                    // work. Poll redraws never advance either simulation clock.
                    if st.pending_load.is_some()
                        && save_ui::advance_loads(st, &mut save_store_for_handler.borrow_mut(), &cvars_for_handler, &[])
                    {
                        wref.request_redraw();
                        return Flow::Continue;
                    }
                    // Plan 62 M1: one attempt object per `RedrawRequested`,
                    // completed on every exit path. Phase clocks are only read
                    // while metrics are collected; the default path skips them.
                    let profile = gwe_profiler::mode();
                    st.frame_stats.timeline.check_profile(profile);
                    let tele_metrics = profile.collects_metrics();
                    let tick_start = st.visible_tick();
                    st.frame_attempts += 1;
                    let attempt_no = st.frame_attempts;
                    let mut attempt = FrameAttemptGuard::new(tele_metrics, attempt_no, tick_start);
                    // Real frame delta, clamped so hitches do not jump the clips.
                    let now = Instant::now();
                    let elapsed = (now - st.last_frame).as_secs_f32();
                    let dt_raw = if st.presentation.begin_frame() {
                        st.frame_pacer = frame_pace::FramePacer::new();
                        st.motion = Default::default();
                        log::info!("mt6 visible: tick={tick_start} elapsed={elapsed:.3}");
                        0.
                    } else {
                        sim_owner::gameplay_delta(st.threaded, attempt_no, elapsed)
                    };
                    let dt = dt_raw.clamp(1.0e-4, 0.25);
                    // Keep the real delay visible in frame telemetry.
                    let frame_ms = if elapsed.is_finite() {
                        (elapsed * 1000.0).max(0.0)
                    } else {
                        0.0
                    };
                    st.last_frame = now;
                    let menu_open = crate::save_ui::menu_is_open(st);
                    if menu_open && !st.save_menu_was_open {
                        st.drop_ui_gesture();
                    }
                    route_input!(st.reconcile_input(wref, false));
                    st.save_menu_was_open = menu_open;
                    let playing = st.playing();
                    // A hidden startup window may never receive focus. Only a
                    // bounded local replay may drive synthetic commands there.
                    // Real device input stays blocked, as do modal layers.
                    let background_tape = cfg.net_auto_move && cfg.frames > 0
                        && (st.threaded || (st.sim.is_some() && st.net.is_none()))
                        && !st.input.focused && st.surface.is_some()
                        && st.cursor_capture_wanted && !st.input_layer_open();
                    #[cfg(test)]
                    let background_tape = background_tape || GPU_TRAVEL.load(std::sync::atomic::Ordering::Relaxed)
                        || GPU_RESTAGED.load(std::sync::atomic::Ordering::Relaxed);
                    let paused = (playing || menu_open)
                        && (!cfg.net_auto_move || (st.input.blocked && !background_tape))
                        && st.net.is_none() && (st.input.paused || !st.input.captured);
                    attempt.attempt.paused = paused;
                    // Plan 75 M3: an open host panel (HUD inventory, dialogue,
                    // console) blocks every gameplay control of the frame:
                    // movement, pickup, weapon fire / reload, aim and crouch
                    // stay neutral behind it.
                    let controls_blocked = st.input.blocked
                        || (!cfg.net_auto_move && playing && !st.input.captured);
                    drop(input_zone);
                    let services = gwe_profiler::zone!("frame/services");
                    // Network session poll (wave 21C): non-blocking socket drain +
                    // app handshake / ping-pong / status; a fatal error ends the run.
                    if let Some(session) = st.net.as_mut() {
                        if st.sim.is_some() || journey.packing() { session.poll_for_world(); } else { session.poll(); }
                        if !cfg.level_transitions && session.travel_target().is_some(){session.travel_abort();}
                        if let Some(err) = session.take_fatal() {
                            log::error!("{err}");
                            record_first_error(&error, err);
                            let tick_end = st.visible_tick();
                            let _ = attempt.finish(
                                &mut st.frame_stats,
                                Some(frame_pace::SkipReason::Aborted),
                                Some(paused),
                                tick_end,
                                None,
                                0.0,
                                0.0,
                            );
                            return finish(&mut state, wref, ExitReason::Fatal);
                        }
                    }
                    if let (Some(session), Some(items)) = (st.net.as_mut(), st.items.as_mut()) {
                        while let Some(spawn) = session.take_campaign_pickup() {
                            let visuals = items.hide_campaign_pickup(spawn);
                            cull::CullContext::picked(st.cull.as_mut(), &visuals);
                        }
                        while let Some(spawn) = session.take_picked_grenade() {
                            let visuals = items.hide_picked_grenade(spawn);
                            cull::CullContext::picked(st.cull.as_mut(), &visuals);
                        }
                    }
                    if cfg.lua_campaign || cfg.dialog.as_deref() == Some(live_dialog::ID) {
                        st.update_live_companion();
                        if let (Some(net), Some(ui)) = (
                            st.net.as_mut().filter(|net| net.travel_target().is_none()),
                            st.ui_lua.as_mut(),
                        ) {
                            if let Some(panel) = ui.dialog_mut() {
                                if !net.is_connected() {
                                    panel.orders_synced = false;
                                    if panel.remote { panel.close_dialog(); }
                                } else if !panel.orders_synced {
                                    let action = if cfg.dialog.as_deref() == Some(live_dialog::ID) { 10 } else { 12 };
                                    panel.orders_synced = net.request_order(action);
                                } else if let Some(action) = panel.take_companion_reply() {
                                    if !net.request_order(action) {
                                        panel.finish_companion_reply(action, false);
                                    }
                                } else if let Some(action) = panel.remote_reply.take() {
                                    net.request_order(action);
                                }
                            }
                            if let Some((open, success, offer)) = net.receive_order_with_offer(&ui.lua_dialogs()) {
                                if open {
                                    match ui.open_dialog(live_dialog::ID) {
                                        Ok(()) => if let Some(panel) = ui.dialog_mut() {
                                            panel.remote = true;
                                            panel.finish_companion_reply(offer, success);
                                        },
                                        Err(e) => log::warn!("dialog: network order unavailable: {e}"),
                                    }
                                } else if let Some(panel) = ui.dialog_mut().filter(|p| p.remote) {
                                    panel.close_dialog();
                                }
                                log::debug!("network order result open={open} success={success}");
                                route_input!(st.reconcile_input(wref, true));
                            }
                        }
                    }
                    if let Some(ui) = st.ui_lua.as_ref() {
                        ui.campaign_fx.submit(&mut st.renderer);
                    }
                    // Wave 22C: apply queued client intents to the authoritative world and
                    // broadcast the resulting gameplay events; hide picked item visuals.
                    if let Some(session) = st.net.as_mut().filter(|_| st.sim.is_none() && !journey.packing()) {
                        let picked = session.service_world(None);
                        cull::CullContext::picked(st.cull.as_mut(), &picked);
                    }
                    {
                        let indicator = st
                            .net
                            .as_ref()
                            .and_then(|session| session.net_indicator());
                        if let Some(lua_ui) = st.ui_lua.as_mut() {
                            if let Some(hud) = lua_ui.hud_mut() {
                                hud.set_net_indicator(indicator);
                                hud.set_grenade_stock(
                                    st.net.as_ref().and_then(|session| session.grenade_stock()),
                                );
                            }
                            lua_ui.pump_net();
                        }
                    }

                    // Runtime cvar layer (plan 40 §3): one lock + revision
                    // compare when nothing changed; on a change the renderer /
                    // details / profiler are re-configured through
                    // their setters (the rest warns "requires restart" once).
                    {
                        let WindowedState {
                            runtime,
                            renderer,
                            details,
                            ..
                        } = st;
                        runtime.apply(
                            &cvars_for_handler,
                            renderer,
                            details.as_mut(),
                            &cfg,
                        );
                    }

                    drop(services);
                    let controls = gwe_profiler::zone!("frame/input");
                    // Action context of this frame: Gameplay while the cursor is
                    // captured in game, Menu otherwise (menus / paused / UI).
                    let action_context = if (playing || cfg.free_cam) && st.input.captured && !controls_blocked {
                        Context::Gameplay
                    } else {
                        Context::Menu
                    };
                    st.input.set_context(action_context);
                    // Quick save / load (44D; plans 67 Q4, 70 S4): read at the
                    // frame boundary once per frame, in physical event order.
                    // One physical F5 / F9 press yields one action (down + up,
                    // F9 + another key and OS auto-repeat add nothing) and the
                    // presses execute in their arrival order: F9 -> F5 first
                    // loads and then saves, F5 -> F9 first saves and then
                    // loads the revision that save queued. A save rejected
                    // before the queue refuses the dependent load instead of
                    // loading the previous slot file. Remapped keys use the
                    // same `ActionId` state.
                    if st.input.just_pressed(ActionId::Flashlight) {
                        let blocked = save_ui::menu_is_open(st)
                            || st.ui_lua.as_ref().is_some_and(|ui| {
                                ui.has_open_modal() || ui.save_menu_open() || ui.editing_text()
                            });
                        if flashlight_pressed(&st.input, blocked) {
                            st.renderer.set_flashlight(!st.renderer.flashlight());
                        }
                    }
                    let quick = st.input.quick_actions();
                    // MT6 hands the sole world back at a tick boundary for live
                    // operations. Never run the same interval on both clocks.
                    // Plan 101A/A1: one consumer of the due event. While the
                    // world thread owns the world, only a pure check decides
                    // whether the next safe boundary must stop it; the timer
                    // itself is not advanced on the published (possibly stale)
                    // tick here. `poll_autosave` below consumes the event once,
                    // after the world returned to the local thread.
                    autosave_timer.observe_store(&save_store_for_handler.borrow(), st.visible_tick());
                    let due = if st.owner.is_some() {
                        autosave_timer.set_interval(st.runtime.autosave_secs);
                        autosave_timer.due_at(st.visible_tick())
                    } else { false };
                    let reason = if due { Some("autosave") }
                        else if menu_open { Some("menu") }
                        else if st.console.visible() { Some("console") }
                        else if paused { Some("pause") }
                        else if !quick.is_empty() { Some("quick_action") }
                        else if playing && !controls_blocked && st.input.just_pressed(ActionId::Interact) {
                            Some("interact")
                        } else { None };
                    let barrier = reason.is_some();
                    let dt_raw = if let Some(reason) = reason.filter(|_| st.owner.is_some()) {
                        if let Err(e) = st.stop_owner(reason) {
                            record_first_error(&error, e);
                            return finish(&mut state, wref, ExitReason::Fatal);
                        }
                        0.
                    } else { dt_raw };
                    if !journey.packing() && !quick.is_empty() {
                        let modal = st.ui_lua.as_ref().map_or(false, |ui| {
                            ui.has_open_modal()
                                || ui.save_menu_open()
                                || ui.pda_open()
                                || ui.dialog().map_or(false, |d| d.is_open())
                                // Plan 75 M3: the open HUD inventory is a
                                // blocking panel too: no quick save / load
                                // behind it.
                                || ui.hud().map_or(false, |h| h.is_inventory_open())
                        });
                        if quick_actions_allowed(
                            cfg.play && st.playing(),
                            st.input.captured,
                            st.input.paused,
                            st.console.visible(),
                            modal,
                        ) {
                            let mut store = save_store_for_handler.borrow_mut();
                            if save_ui::advance_loads(st, &mut store, &cvars_for_handler, &quick.events) {
                                let tick = st.visible_tick();
                                let _ = attempt.finish(&mut st.frame_stats, Some(frame_pace::SkipReason::Aborted),
                                    Some(true), tick, None, 0.0, 0.0);
                                wref.request_redraw();
                                return Flow::Continue;
                            }
                        }
                    }
                    // Plan 101A/S3/A1: a successful load changes the world
                    // epoch. Reset the one-shot weapon commands / clock even
                    // without `--sim` (standalone `--play --weapon`), and restart
                    // the world views, timeline and autosave countdown from the
                    // new epoch. A rejected load does not bump the generation
                    // and never re-runs executed commands.
                    if cfg.level_transitions && st.owner.is_none() {
                        #[cfg(test)]
                        if st.frames_done == 10 && GPU_TRAVEL.load(std::sync::atomic::Ordering::Relaxed) {
                            transitions.as_mut().unwrap().select_link("l02_garbage").unwrap();
                        }
                        if let Some(epoch) = journey.poll(
                            &mut neighbors,
                            journey::Active {
                                net: st.net.as_mut(),
                                campaign_fx: st.ui_lua.as_ref().map(|ui| &ui.campaign_fx),
                                dialogs: st.ui_lua.as_ref().map(|ui| ui.lua_dialogs()),
                                player: &mut st.player,
                                sim: &mut st.sim,
                                props: &mut st.prop,
                                items: &mut st.items,
                                cull: &mut st.cull,
                                focus: &mut st.focus,
                                tracker: &mut transitions,
                                renderer: &mut st.renderer,
                                store: &mut save_store_for_handler.borrow_mut(),
                                world: st.world,
                                details: &mut st.details,
                            },
                        ) {
                            st.world_generation = epoch;
                            status.borrow_mut().travel_level = neighbors.source_name();
                            if let Some(panel) = st.ui_lua.as_mut()
                                .and_then(ui_lua_app::LuaUiApp::dialog_mut)
                                .filter(|panel| panel.remote)
                            {
                                panel.close_dialog();
                                route_input!(st.reconcile_input(wref, true));
                            }
                            #[cfg(test)]
                            if GPU_RESTAGED.load(std::sync::atomic::Ordering::Relaxed) {
                                assert_eq!(neighbors.source_name().as_deref(), Some("l02_garbage"));
                                assert!(st.sim.is_some());
                                GPU_PRESENTED.store(false, std::sync::atomic::Ordering::Relaxed);
                                GPU_COMMITTED.store(true, std::sync::atomic::Ordering::Relaxed);
                            }
                        }
                    }
                    if journey.packing() {
                        let tick = attempt.attempt.tick_start;
                        let _ = attempt.finish(&mut st.frame_stats, Some(frame_pace::SkipReason::Aborted),
                                    Some(true), tick, None, 0.0, 0.0);
                        #[cfg(test)]
                        if GPU_TRAVEL.swap(false, std::sync::atomic::Ordering::Relaxed) {
                            let e = RhiError::Backend("GPU device lost: travel probe".into());
                            assert!(st.gpu_retry.device_loss(&e));
                            st.recover_gpu(wref, &cfg, &mut neighbors, &cvars_for_handler, &mut journey).unwrap();
                            assert!(st.sim.is_some() && journey.busy() && !journey.packing());
                            GPU_RESTAGED.store(true, std::sync::atomic::Ordering::Relaxed);
                        }
                        wref.request_redraw();
                        return Flow::Continue;
                    }
                    let ui_epoch = st
                        .sim
                        .as_ref()
                        .map_or(st.world_generation, |rt| rt.world_epoch());
                    let switched = st.world_views.epoch() != ui_epoch;
                    if switched {
                        st.clear_live_dialog_speaker();
                        // This frame was sampled in the previous world. Present
                        // the restored state before advancing either clock.
                        st.input.clear();
                        early_input.clear();
                        st.owner_tail = None;
                        st.motion = Default::default();
                        st.sim_shots = st.sim_shots.take().map(|_| Default::default());
                        st.router = ui_router::WindowInputRouter::new();
                        st.last_frame = Instant::now();
                        st.runtime.apply(&cvars_for_handler, &mut st.renderer, st.details.as_mut(), &cfg);
                        if let Some(audio) = audio_for_handler.borrow_mut().as_mut() {
                            audio.detach_sources();
                        }
                        let (tick, remainder) = match st.sim.as_ref() {
                            Some(rt) => (rt.ticks(), rt.accumulator()),
                            None => st
                                .weapon
                                .as_ref()
                                .map_or((0, 0.0), |w| (w.tick(), w.remainder())),
                        };
                        if let Some(weapon) = st.weapon.as_mut() {
                            if let Err(e) = weapon.begin_world(tick, remainder) {
                                record_first_error(&error, e);
                                return finish(&mut state, wref, ExitReason::Fatal);
                            }
                        }
                        st.world_views.begin_epoch(ui_epoch);
                        st.frame_stats.timeline.reset_world(ui_epoch);
                        autosave_timer.reset_world(tick);
                        if let Some(rt) = st.sim.as_ref() {
                            attempt.attempt.tick_start = rt.ticks();
                        }
                    }
                    // Deliver a key captured by `gwe.input.capture_key` even if
                    // the capture completed outside the key/mouse handlers
                    // (e.g. before `Resumed` or after a window recreate).
                    if let Some(ui) = st.ui_lua.as_mut() {
                        ui.poll_input_capture();
                    }
                    drop(controls);
                    let (dt_raw, dt) = if switched { (0.0, 0.0) } else { (dt_raw, dt) };
                    let (requested, step_length) = {
                        let reg = cvars_app::lock(&cvars_for_handler);
                        (frame_pace::sanitize_cap(reg.get_i32("r_fps_cap").unwrap_or(0)),
                         reg.get_f32("g_step_length").unwrap_or(player::DEFAULT_STEP_LENGTH))
                    };
                    if let Some(pl) = st.player.as_mut() {
                        pl.controller.set_step_length(step_length);
                    }
                    let fps_cap = frame_pace::effective_cap(requested, cfg.vsync);
                    let controls_blocked = switched || controls_blocked;
                    let mut owner_input = sim_owner::Input::default();
                    owner_input.step_length = step_length;
                    owner_input.tape = cfg.net_auto_move;
                    owner_input.camera_motion = cfg.camera_motion.is_some() && st.camera_override.is_none();
                    if cfg.prepare_local_ice {
                        st.weather.prepare_local_ice(&cvars_for_handler, st.renderer.is_underground());
                    }
                    let player_zone = gwe_profiler::zone!("frame/player");
                    let predicted = st.net.as_ref().is_some_and(|s| s.role() == net_app::NetRole::Client);
                    if predicted {
                        if let Err(e) = player_frame::receive_props(st.net.as_mut(), st.prop.as_mut(), st.player.as_mut(), st.items.as_ref().map(items_app::ItemsApp::actor)) {
                            record_first_error(&error, e);
                            return finish(&mut state, wref, ExitReason::Fatal);
                        }
                    }
                    let environment = st.items.as_ref().filter(|_| st.net.is_none())
                        .map(items_app::ItemsApp::environment);
                    let scheduled = st.sim.is_some() && !predicted;
                    let mut moved = None;
                    if playing {
                        let input = if controls_blocked || cfg.net_auto_move {
                            player::PlayerInput::default()
                        } else {
                            st.input.input()
                        };
                        owner_input.movement = input;
                        owner_input.auto = (cfg.net_auto_move && !paused && !switched
                            && (!controls_blocked || background_tape))
                            .then_some(cfg.charged_jump);
                        if let Some(pl) = st.player.as_mut().filter(|_| !scheduled) {
                            pl.automate(owner_input.auto);
                            pl.player_clock_mut().set_output_cap(fps_cap);
                            let shared = st.sim.as_mut().map(|rt| &mut rt.sim.physics);
                            match player_frame::advance_with_environment(
                                pl, st.net.as_mut(), &input, dt_raw, paused, shared, environment.as_ref(),
                            ) {
                                Ok(n) => moved = Some(n),
                                Err(e) => log::warn!("player move failed: {e}"),
                            }
                        }
                        if tele_metrics && st.owner.is_some() {
                            owner_input.jump_mark = st.frame_stats.timeline.owner_input(input.jump);
                        }
                    }
                    let props_available = st.prop.is_some()
                        && st.items.as_ref().is_none_or(|app| app.actor().snapshot().hp > 0.);
                    if !props_available || paused || !playing || controls_blocked {
                        if let Some(props) = st.prop.as_mut() {
                            props.release();
                            if let Some(net) = st.net.as_mut().filter(|_| predicted) {
                                if let Err(e) = net.send_prop_release() {
                                    log::warn!("prop release: {e}");
                                }
                            }
                        }
                    }
                    if !paused && playing && !controls_blocked && props_available
                        && st.input.just_pressed(ActionId::ThrowGrenade)
                    {
                        if let Some(net) = st.net.as_mut().filter(|_| predicted) {
                            if let Err(e) = net.send_grenade_throw() {
                                log::warn!("grenade throw: {e}");
                            }
                        } else if let (Some(props), Some(items)) = (&mut st.prop, &st.items) {
                            props.queue_grenade(items.shared_actor());
                        }
                    }
                    // 1b) pickup (`Interact` / E): nearest world item within
                    // reach in front of the player; hides its static visuals
                    // in the culler and dispatches `item_picked` to Lua.
                    if !paused && playing && !controls_blocked && st.input.just_pressed(ActionId::Interact) {
                        // The reach is verified against the player's physics world
                        // (plan 55 B5): a wall or closed door between the eye and the
                        // item rejects the pick; characters are ignored.
                        let shared = st.sim.as_ref().map(|rt| &rt.sim.physics);
                        let used_stash = if st.net.is_none() {
                            let store = save_store_for_handler.borrow();
                            match (store.level(), st.player.as_ref(), st.ui_lua.as_ref()) {
                                (Some(level), Some(player), Some(ui)) => {
                                    let eye = player.controller.eye().to_array();
                                    match ui.lua_dialogs().collect_reachable_stash(
                                        level,
                                        player.controller.player.position.to_array(),
                                        |[x, y, z]| player.physics_world(shared).is_some_and(|world| {
                                            // Some boxes have their spawn origin inside baked geometry.
                                            [0.0, 0.45, 0.9].into_iter().any(|dy| {
                                                items_app::pickup_line_clear(world, eye, [x, y + dy, z], None)
                                            })
                                        }),
                                    ) {
                                        Ok(Some(spawn_id)) => {
                                            log::info!("quest stash: collected {level}/{spawn_id}");
                                            true
                                        }
                                        Ok(None) => false,
                                        Err(error) => {
                                            log::warn!("quest stash: {error}");
                                            true
                                        }
                                    }
                                }
                                _ => false,
                            }
                        } else {
                            let store = save_store_for_handler.borrow();
                            match (store.level(), st.player.as_ref(), st.ui_lua.as_ref(), st.net.as_mut()) {
                                (Some(level), Some(player), Some(ui), Some(net))
                                    if net.travel_target().is_none() => {
                                    let feet = player.controller.player.position.to_array();
                                    ui.lua_dialogs().pending_stashes(level).iter().any(|(_, p)| {
                                        (0..3).map(|i| (p[i] - feet[i]).powi(2)).sum::<f32>() <= 4.84
                                    }) && net.request_order(11)
                                }
                                _ => false,
                            }
                        };
                        let used_prop = used_stash || match (st.player.as_ref(), st.prop.as_mut()) {
                            (Some(pl), Some(props)) if props_available => pl.physics_world(shared).is_some_and(|world| {
                                let aim = weapon_app::aim_from_player(pl);
                                if predicted {
                                    let Some(net) = st.net.as_mut() else { return false };
                                    let result = if net.assigned_peer().is_some_and(|peer| props.replica_is_holding(peer)) {
                                        net.send_prop_release()
                                    } else if let Some(spawn) = props.network_interaction_target(world, aim) {
                                        net.send_prop_interact(spawn)
                                    } else {
                                        return false;
                                    };
                                    if let Err(e) = result {
                                        log::warn!("prop interaction: {e}");
                                    }
                                    true
                                } else {
                                    props.interact(world, aim)
                                }
                            }),
                            _ => false,
                        };
                        let picked = match (st.player.as_ref(), st.items.as_mut()) {
                            _ if used_prop => None,
                            (Some(pl), Some(app)) => {
                                let eye = pl.controller.eye().to_array();
                                let physics = pl
                                    .physics_world(shared)
                                    .map(|world| world as &dyn gwe_physics::PhysicsWorld);
                                (|| {
                                    let index = app.pickup_candidate_with_detector(
                                        eye,
                                        pl.controller.player.yaw,
                                        physics,
                                        None,
                                        st.net.is_none(),
                                    )?;
                                    let candidate = &app.world()[index];
                                    if matches!(candidate.section.as_str(), "grenade_rgd5" | "grenade_f1")
                                        && st.prop.is_some()
                                    {
                                        if let Some(net) = st.net.as_mut() {
                                            if predicted {
                                                if let Err(e) = net.send_grenade_pickup(candidate.spawn_id) {
                                                    log::warn!("grenade pickup: {e}");
                                                }
                                                return None;
                                            }
                                            if !net.claim_local_grenade(candidate.spawn_id) {
                                                return None;
                                            }
                                            return Some(app.take_pickup(index));
                                        }
                                    }
                                    if cfg.lua_campaign {
                                        if let Some(net) = st.net.as_mut() {
                                            net.request_campaign_pickup(candidate.spawn_id);
                                            return None;
                                        }
                                        if let Some(bridge) = st.sim.as_ref().and_then(|rt| rt.sim.lua()) {
                                            // Campaign world items require a verified reach ray.
                                            physics?;
                                            return match app.take_campaign_pickup(index, bridge.api.inventory()) {
                                                Ok(pickup) => pickup,
                                                Err(error) => {
                                                    log::warn!("campaign pickup: {error}");
                                                    None
                                                }
                                            };
                                        }
                                    }
                                    app.take_offline_pickup(index, st.net.is_some())
                                })()
                            }
                            _ => None,
                        };
                        if let Some(pickup) = picked {
                            cull::CullContext::picked(st.cull.as_mut(), &pickup.visual_ids);
                            let fields = [
                                (
                                    "section",
                                    gwe_lua_api::EventValue::Str(pickup.section.clone()),
                                ),
                                (
                                    "count",
                                    gwe_lua_api::EventValue::Num(f64::from(pickup.count)),
                                ),
                                (
                                    "money",
                                    gwe_lua_api::EventValue::Num(pickup.money as f64),
                                ),
                                (
                                    "weight",
                                    gwe_lua_api::EventValue::Num(f64::from(pickup.weight)),
                                ),
                                (
                                    "taken",
                                    gwe_lua_api::EventValue::Num(pickup.taken as f64),
                                ),
                                (
                                    "total",
                                    gwe_lua_api::EventValue::Num(pickup.total as f64),
                                ),
                            ];
                            if let Some(ui) = st.ui_lua.as_mut() {
                                let n = ui.emit_event("item_picked", &fields);
                                log::info!(
                                    "item_picked: '{}' dispatched to {} handler(s)",
                                    pickup.section,
                                    n
                                );
                            }
                        }
                    }
                    // Weapon input edges (`--weapon`): read before `end_frame`
                    // clears `just_pressed`. Single shot per press on
                    // `Action::Fire`, reload on `Action::Reload`; without
                    // `--weapon` the flags are simply unused.
                    // Plan 75 M3: `frame_weapon_input` keeps `fire` / `reload`
                    // false while an open host panel (HUD inventory / dialogue)
                    // blocks gameplay input: the weapon never sees the edge.
                    let mut weapon_input = frame_weapon_input(&st.input, playing, paused, controls_blocked);
                    // Consume this frame's edge flags (jump / UI keys).
                    st.input.end_frame();
                    drop(player_zone);
                    // Consume each local player step immediately before its matching
                    // world step. Only the final committed view is pinned for rendering.
                    let mut sim_snap = None;
                    if wait_for_cover_peer && st.net.as_ref().is_some_and(|net| !net.joined_peers().is_empty()) {
                        wait_for_cover_peer = false;
                    }
                    let world_plan = st.sim.as_mut().map(|rt| rt.schedule_paced(dt_raw, paused || wait_for_cover_peer, fps_cap));
                    if let Some(plan) = world_plan {
                        st.frame_stats.timeline.schedule(&plan);
                        let WindowedState {
                            sim,
                            net,
                            world_views,
                            ..
                        } = st;
                        if let Some(rt) = sim.as_mut() {
                            if !paused {
                                st.renderer.advance_bullet_fx(dt);
                            }
                            let mut fx = weapon_app::RendererFx::new(&mut st.renderer);
                            let input = player_frame::WorldInput {
                                prop: st.prop.as_mut(),
                                player: st.player.as_mut().filter(|_| !predicted),
                                actor: st.items.as_ref().map(items_app::ItemsApp::actor),
                                host: net.as_mut().filter(|_| !predicted),
                                cull: st.cull.as_mut(),
                                environment: environment.as_ref(),
                                input: owner_input.movement,
                                auto: owner_input.auto,
                            };
                            match rt.run_ticks(&plan, Some(input), st.sim_shots.as_mut(), Some(&mut fx)) {
                                Ok(n) if scheduled => moved = Some(n),
                                Ok(_) => {}
                                Err(e) => {
                                    record_first_error(&error, e);
                                    return finish(&mut state, wref, ExitReason::Fatal);
                                }
                            }
                            // Plan 62 §4 T2: publish one immutable version of the
                            // committed world (epoch / tick / seq / alpha + the
                            // snapshot pair of every agent) for NPCs and details.
                            let header = world_views.publish_world_with_listener(
                                &rt.sim,
                                rt.alpha(),
                                st.player.as_ref().map(audio_app::listener_position),
                            ).header();
                            sim_snap = Some(stats_app::SimSnapshot {
                                ticks: rt.ticks(),
                                last_tick_ms: rt.last_tick_ms() as f32,
                                dt: header.dt,
                                agents: header.slots as u32,
                            });
                            st.frame_stats.timeline.publish(header.seq, header.tick, st.start);
                        }
                    }
                    if tele_metrics && playing && st.owner.is_none() {
                        if let Some((arrived, applied)) = st.frame_stats.timeline.player(
                            attempt_no, owner_input.movement.jump, paused, moved, st.start,
                        ) {
                            attempt.attempt.input_arrived_ms = Some(arrived);
                            attempt.attempt.input_consumed_ms = Some(applied);
                        }
                    }
                    // Keep the same immutable version for every consumer of this frame.
                    let frame_world = if let Some(owner) = st.owner.as_mut() {
                        match owner.read(&mut st.frame_stats.timeline, st.start, attempt_no) {
                            Ok(Some((arrived, applied))) => {
                                attempt.attempt.input_arrived_ms = Some(arrived);
                                attempt.attempt.input_consumed_ms = Some(applied);
                            }
                            Ok(None) => {}
                            Err(e) => {
                                record_first_error(&error, e);
                                return finish(&mut state, wref, ExitReason::Fatal);
                            }
                        }
                        let h = owner.frame.view.header();
                        sim_snap = Some(stats_app::SimSnapshot {
                            ticks: h.tick, last_tick_ms: owner.frame.last_ms,
                            dt: h.dt, agents: h.slots as u32,
                        });
                        Some(owner.frame.view.clone())
                    } else {
                        st.world_views.reader().pin(st.world_views.epoch())
                    };
                    let remote_camps = st.net.as_ref()
                        .filter(|net| net.role() == net_app::NetRole::Client)
                        .map(|net| net.remote_campfires());
                    let camps = remote_camps.or_else(|| {
                        frame_world.as_deref().map(world_view::WorldView::lit_campfires)
                    });
                    let inspection_fire = if inspect_camp {
                        camps.and_then(|rows| rows.first()).copied()
                    } else { None };
                    st.renderer.set_campfire_lights(
                        camps.into_iter().flatten().map(|fire| fire.position),
                    );
                    if st.live_dialog_speaker.is_some_and(|speaker| {
                        frame_world.as_deref().is_some_and(|view| !speaker.is_alive(view))
                    }) {
                        st.clear_live_dialog_speaker();
                        route_input!(st.reconcile_input(wref, true));
                    }
                    if let Some(at) = frame_world.as_ref().and_then(|v| v.captured_at()) {
                        gwe_profiler::plot("world_view/age_at_pin_ms", at.elapsed().as_secs_f64() * 1000.0);
                    }
                    let camera_zone = gwe_profiler::zone!("frame/camera");
                    // 2) camera views.
                    // Wave 20B animation clock: cloud / water scroll, rain
                    // phase. Set for every windowed frame (play and orbit) so
                    // `--play` animates the weather and `--fixed-time` freezes
                    // it; the headless loop does the same before branching.
                    let t = st
                        .runtime
                        .fixed_time
                        .or(cfg.fixed_time)
                        .unwrap_or_else(|| st.start.elapsed().as_secs_f32());
                    st.renderer.set_time(t);
                    let contact = st.player.as_ref().and_then(player::PlayerSystem::water_contact)
                        .or_else(|| st.owner.as_ref()?.frame.water_contact);
                    st.renderer.set_water_contact(contact);
                    if let Some(p) = &mut st.prop {
                        if let Err(e) = player_frame::render_props(p, &mut st.renderer, st.player.as_mut(), st.sim.as_mut(), moved.unwrap_or(0), predicted) {
                            record_first_error(&error, format!("moving prop: {e}"));
                            return finish(&mut state, wref, ExitReason::Fatal);
                        }
                    }
                    {
                        // Dynamic weather runs on frame/sim time; `--fixed-time`
                        // only freezes the renderer animation clock.
                        let stamp = st.owner.as_ref().map(|o| o.frame.campaign_stamp)
                            .or_else(|| st.sim.as_ref().map(campaign_stamp));
                        if let Some(ui) = st.ui_lua.as_ref() {
                            let dialogs=ui.lua_dialogs();
                            if st.net.is_none() { dialogs.advance_quest_clock(stamp.map(|(_, ms)| ms)); }
                            if st.net.is_none() && (cfg.lua_campaign || cfg.dialog.as_deref()==Some(live_dialog::ID)) {
                                let store=save_store_for_handler.borrow();
                                if let (Some(level),Some(view))=(store.level(),frame_world.as_deref()) {
                                    dialogs.observe_quest_actors(level, |id| {
                                        let actor = view.agent(id as usize)
                                            .filter(|a| a.identity.0 == id)
                                            .or_else(|| view.agents().iter().find(|a| a.identity.0 == id))?;
                                        Some((actor.identity.1, actor.alive))
                                    });
                                }
                            }
                        }
                        let dt_weather = st.weather_cursor.advance(stamp, dt);
                        save_store_for_handler.borrow_mut().apply_runoff_restore(
                            &mut st.renderer, &cvars_for_handler,
                        );
                        let WindowedState {
                            renderer,
                            runtime,
                            weather,
                            ..
                        } = st;
                        weather.climate.stamp = stamp;
                        weather.frame(
                            renderer,
                            &cvars_for_handler,
                            t,
                            dt_weather,
                            &runtime.weather_opts,
                            runtime.weather_opts_rev,
                            runtime.weather_generation,
                        );
                    }
                    if st.free_cam.is_some() {
                        // Free camera (`--free-cam`): its own pose drives every
                        // view (no orbit animation, no player camera and no
                        // `--camera` override — `--camera` was its start pose).
                        if st.input.captured && !st.input.paused {
                            let pin = st.input.input();
                            let up = (if st.input.held(ActionId::Jump) { 1.0 } else { 0.0 })
                                - (if st.input.held(ActionId::Crouch) { 1.0 } else { 0.0 });
                            let cam_input = free_cam::FreeCamInput {
                                forward: pin.forward,
                                strafe: pin.strafe,
                                up,
                                boost: pin.run,
                            };
                            if let Some(fc) = st.free_cam.as_mut() {
                                fc.step(dt, &cam_input);
                            }
                        }
                        if let Some(fc) = st.free_cam.as_ref() {
                            fc.apply(st.renderer.views_mut());
                        }
                    } else {
                        if let Some(ctrl) = st.player.as_ref().map(|p| &p.controller)
                            .or_else(|| st.owner.as_ref()?.look.as_ref()) {
                            let v = ctrl.player.position;
                            neighbors.frame(cvars_app::world_preload_neighbors(&cvars_app::lock(&cvars_for_handler)), glam::Vec3::new(v.x,v.y,v.z), &st.device);
                        }
                        if let Some(t) = transitions.as_mut() {
                            if let Some(ctrl) = st.player.as_ref().map(|p| &p.controller)
                                .or_else(|| st.owner.as_ref()?.look.as_ref()) {
                                let v = ctrl.player.position;
                                t.sample([v.x, v.y, v.z]);
                            }
                        }
                        if let Some(pl) = st.player.as_ref() {
                            pl.apply_views(st.renderer.views_mut(), st.focus.unwrap_or_default());
                        } else if let Some(owner) = st.owner.as_ref().filter(|o| o.look.is_some()) {
                            owner.views(&mut st.renderer);
                        } else {
                            match st.focus {
                                Some(focus) => animate_views(st.renderer.views_mut(), focus, t),
                                None => animate_default_views(st.renderer.views_mut(), t),
                            }
                        }
                        if let Some(strength) = cfg.camera_motion.filter(|_| st.camera_override.is_none()) {
                            let sample = st.player.as_ref()
                                .map(|p| local_motion_sample(p, st.sim.as_ref()))
                                .or_else(|| {
                                    let frame = &st.owner.as_ref()?.frame;
                                    Some((frame.listener?, frame.body?.gait_cycles, frame.motion_sample))
                                });
                            let ads = cfg.viewmodel_aim || st.input.held(ActionId::Aim)
                                || st.viewmodel.as_ref().is_some_and(|vm| vm.aim_active());
                            st.motion.apply(st.renderer.views_mut(), sample, st.world_views.epoch(),
                                if paused { 0. } else { dt }, ads, strength);
                        }
                        apply_camera_override(st.renderer.views_mut(), st.camera_override);
                    }
                    let mut optic_visible = false;
                    if let Some(vm) = st.viewmodel.as_mut() {
                        let player_view = st.player.is_some()
                            || st.owner.as_ref().is_some_and(|o| o.look.is_some());
                        let aiming = !paused && !controls_blocked && st.input.held(ActionId::Aim);
                        let world = laser_world(st.sim.as_ref(), st.player.as_ref());
                        let wall_source = if st.threaded {
                            viewmodel_app::near_wall::Source::Worker(
                                st.owner.as_ref().and_then(|owner| owner.frame.wall),
                            )
                        } else {
                            viewmodel_app::near_wall::Source::Local(world.as_ref().map(|world| world.world))
                        };
                        let aim_visual = st.weapon.as_ref().map(weapon_app::WeaponApp::visual_frame)
                                .or_else(|| st.owner.as_ref().and_then(|o| o.frame.weapon_visual));
                        owner_input.wall_ray = vm.prepare_aim(
                            st.renderer.views(), aiming, aim_visual.is_some_and(|v| v.reload.is_some()),
                            if paused { 0.0 } else { dt }, wall_source,
                        );
                        optic_visible = vm.prepare_optic(
                            &mut st.renderer, st.runtime.scopes_3d,
                            player_view && st.free_cam.is_none() && !paused && !controls_blocked,
                            aim_visual,
                        );
                        if let Some(hud) = st.ui_lua.as_mut().and_then(|ui| ui.hud_mut()) {
                            hud.set_optic_visible(optic_visible);
                        }
                    }
                    if let Some(far) = st.runtime.view_far.or(cfg.view_far) {
                        for v in st.renderer.views_mut() {
                            v.camera.far = far;
                        }
                    }
                    weapon_input.aiming |= !paused && !controls_blocked
                        && st.viewmodel.as_ref().is_some_and(|vm| vm.aim_active());
                    let local_steps = st.weapon.as_mut().zip(st.player.as_ref()).and_then(|(weapon, player)| {
                        let physics = player.physics_world(st.sim.as_ref().map(|rt| &rt.sim.physics))?;
                        let plan = world_plan.unwrap_or_else(|| weapon.standalone_schedule(dt_raw, paused));
                        let previous_shot = weapon.visual_frame().shot_tick;
                        weapon.step_schedule(
                            &plan, weapon_input, weapon_app::aim_from_player(player), physics, Some(player.character),
                            |segments| {
                                if let Some(net) = st.net.as_mut() {
                                    net.apply_host_weapon_contacts(physics, segments);
                                }
                            },
                        );
                        let shot = weapon.visual_frame().shot_tick;
                        if let Some(net) = st.net.as_mut() {
                            let pose = &player.controller.player;
                            net.send_weapon_actions(shot.is_some() && shot != previous_shot, weapon_input.reload,
                                pose.yaw, pose.pitch);
                        }
                        Some(plan.steps)
                    });
                    let weapon_visual = st.weapon.as_ref().map(weapon_app::WeaponApp::visual_frame)
                        .or_else(|| st.owner.as_ref().and_then(|owner| owner.frame.weapon_visual));
                    let strength = if weapon_visual.is_some()
                        && playing && !paused && !controls_blocked && st.input.focused
                        && st.free_cam.is_none() && st.camera_override.is_none()
                        && !optic_visible && !cfg.viewmodel_aim && !st.input.held(ActionId::Aim)
                        && !st.viewmodel.as_ref().is_some_and(|vm| vm.suppresses_fire_camera())
                        && st.ui_lua.as_ref().is_none_or(|ui| ui.api().actor().snapshot().hp > 0.0)
                    {
                        fire_feedback::strength(&cvars_for_handler)
                    } else {
                        0.0
                    };
                    let viewport = st.renderer.primary_size();
                    let (base_camera, crosshair_offset) = st.fire_camera.apply(
                        st.renderer.views_mut(), viewport, weapon_visual, st.world_views.epoch(), strength,
                    );
                    let detector_eye = if playing && !paused && !controls_blocked && st.input.focused
                        && st.net.is_none() && st.free_cam.is_none() && st.camera_override.is_none()
                    {
                        st.player.as_ref().map(|pl| pl.controller.eye().to_array())
                            .or_else(|| st.owner.as_ref().and_then(|owner| owner.frame.eye.map(|eye| eye.to_array())))
                    } else {
                        None
                    };
                    let (detector_signal, detector_beep) = st.items.as_mut()
                        .map_or((None, false), |items| items.update_detector(detector_eye, dt));
                    if let Some(hud) = st.ui_lua.as_mut().and_then(|ui| ui.hud_mut()) {
                        hud.set_crosshair_offset(crosshair_offset);
                        hud.set_detector_signal(detector_signal);
                    }
                    st.client_corpses.receive(st.net.as_mut());
                    let remote_npcs = st.sim_view.as_ref()
                        .and_then(|_| st.remote_npc_world.update(st.net.as_ref()));
                    let npc_world = remote_npcs.or(frame_world.as_deref());
                    if let (Some(sv), Some(view)) = (st.sim_view.as_mut(), npc_world) {
                        sv.follow_live_weapon(view, &mut st.renderer);
                    }
                    if inspect_camp {
                        if let Some(fire) = inspection_fire {
                            if let Some(camera) = fire_feedback::primary_mut(st.renderer.views_mut()) {
                                let at = glam::Vec3::from_array(fire.position);
                                *camera = gwe_render::Camera::look_at(
                                    at + glam::Vec3::new(1.7, 1.6, 2.0), at, 55.0,
                                );
                            }
                        }
                    }
                    drop(camera_zone);
                    // 2b) per-view world culling (frustum + far distance).
                    if let Some(c) = st.cull.as_mut() {
                        if let Some(props) = &st.prop {
                            c.follow_props(props);
                        }
                        c.update(&mut st.renderer);
                    }
                    // 2c) detail objects (grass / clutter) for every view, with
                    // the trample footprints of the player / NPCs / agents.
                    if let Some(d) = st.details.as_mut() {
                        let _z = gwe_profiler::zone!("frame/details");
                        d.begin_tramplers(t);
                        let cam = st
                            .renderer
                            .views()
                            .first()
                            .map(|v| v.camera.position.to_array())
                            .unwrap_or([0.0; 3]);
                        if let Some(pl) = st.player.as_ref() {
                            let p = pl.controller.player.position;
                            d.add_trampler([p.x, p.y, p.z], cam);
                        } else if let Some(pl) = st.owner.as_ref().and_then(|o| o.frame.listener) {
                            d.add_trampler(pl.position, cam);
                        }
                        if st.sim_view.is_some() {
                            // Plan 62 §4 T2: the tramplers read the published
                            // world version (epoch / tick / seq), not the live sim.
                            if let Some(view) = frame_world.as_deref() {
                                for agent in view.agents() {
                                    d.add_actor_trampler(agent.pair.curr.position.to_array(), cam);
                                }
                            }
                        } else if let Some(sys) = st.npcs.as_ref() {
                            for p in sys.actor_positions() {
                                d.add_actor_trampler([p.x, p.y, p.z], cam);
                            }
                        }
                        if let Err(e) = d.update(&mut st.renderer, t) {
                            log::warn!("details update failed: {e}");
                        }
                    }
                    let actors_zone = gwe_profiler::zone!("frame/actors");
                    // 4) NPCs: sim-driven agents, or the decorative ring.
                    if st.sim_view.is_some() {
                        let sdt = if paused { 0.0 } else { dt };
                        // Wave 22B: remote network players at the interpolation clock.
                        let remote_actors = st
                            .net
                            .as_ref()
                            .map(|session| session.remote_views(session.session_ms()))
                            .unwrap_or_default();
                        if let Some(sv) = st.sim_view.as_mut() {
                            let cull = sim_view::SimCull::from_primary(&st.renderer, cfg.sim_distance);
                            sv.exchange_ground(st.owner.as_ref().map(|o| o.frame.npc_ground).unwrap_or_default());
                            match sv.update_with_remote(
                                sdt,
                                npc_world,
                                st.sim.as_ref().map(|rt| &rt.sim.physics as &dyn gwe_physics::PhysicsWorld),
                                match st.net.as_ref().map(|n| n.role()) {
                                    Some(net_app::NetRole::Host) => st.sim.as_ref().map(|rt| &rt.host_corpses),
                                    Some(net_app::NetRole::Client) => Some(&st.client_corpses),
                                    None => st.prop.as_ref().map(|p| &p.ragdolls),
                                },
                                &remote_actors,
                                cull,
                                &mut st.renderer,
                            ) {
                                Ok(s) => log::debug!(
                                    "sim npcs: {} poses of {} agents (Primary: {} in cone, {} distance-culled, {} frustum-culled) | {} batch upload | sample {:.4} ms | upload {:.4} ms | prep {:.4} ms",
                                    s.count,
                                    s.total_agents,
                                    s.in_cone,
                                    s.culled_distance,
                                    s.culled_frustum,
                                    s.draw_calls,
                                    s.sample_ms,
                                    s.upload_ms,
                                    s.prep_ms()
                                ),
                                Err(e) => log::warn!("sim npc update failed: {e}"),
                            }
                        }
                    } else if let Some(sys) = st.npcs.as_mut() {
                        match sys.update(dt, &mut st.renderer) {
                            Ok(s) => log::debug!(
                                "npcs: {} actors | sample {:.4} ms | palette upload {:.4} ms",
                                s.count,
                                s.sample_ms,
                                s.upload_ms
                            ),
                            Err(e) => log::warn!("npc update failed: {e}"),
                        }
                    }
                    drop(actors_zone);
                    // 2d) cutaway occlusion (plan 39, plan 97 T2): after the
                    // character pass, so targets come from the models actually
                    // rendered this frame (no-op while `cutaway = 0`).
                    {
                        let camera_pos = st
                            .renderer
                            .views()
                            .first()
                            .map(|v| v.camera.position)
                            .unwrap_or(glam::Vec3::ZERO);
                        let rendered = st
                            .sim_view
                            .as_ref()
                            .map(|sv| cutaway_app::RenderedAgents::new(sv.rendered_agents()));
                        let now_ms = st.start.elapsed().as_secs_f32() * 1000.0;
                        if st.threaded {
                            owner_input.camera = camera_pos;
                            owner_input.time_ms = now_ms;
                            owner_input.rendered = rendered.unwrap_or_default();
                            owner_input.cuts =
                                cutaway_app::options_from_cvars(&cvars_app::lock(&cvars_for_handler))
                                    .with_sim_models(true, st.sim_view.is_some())
                                    .with_view(&st.renderer, &st.cutaway);
                            owner_input.cut_revision = st.cutaway.request_revision(owner_input.cuts);
                            let cuts = st.owner.as_ref().and_then(|owner| owner.frame.cuts.as_ref());
                            st.cutaway.present(cuts, owner_input.cuts, now_ms, &mut st.renderer);
                        } else {
                            let physics = st
                                .sim
                                .as_ref()
                                .map(|rt| &rt.sim.physics as &dyn gwe_physics::PhysicsWorld);
                            st.cutaway.frame(
                                &mut st.renderer,
                                &cvars_for_handler,
                                frame_world.as_deref(),
                                physics,
                                rendered,
                                st.npcs.as_ref(),
                                st.player.as_ref(),
                                camera_pos,
                                now_ms,
                            );
                        }
                    }
                    let hud_zone = gwe_profiler::zone!("frame/audio_ui");
                    // 4c) sound: listener from the player camera, footsteps, positional
                    // NPC shots from this update's committed ticks.
                    if let Some((epoch, mut tail)) = st.owner_tail.take() {
                        if epoch == st.world_views.epoch() {
                            tail.finish_frame(
                                st.weapon.as_mut(),
                                &mut st.renderer,
                                audio_for_handler.borrow_mut().as_mut(),
                                st.player.as_ref().map(audio_app::player_state),
                            );
                        }
                    }
                    if let Some(aud) = audio_for_handler.borrow_mut().as_mut() {
                        if detector_beep && aud.has_sound("detector_beep") {
                            aud.play_click("detector_beep");
                        }
                        let pl_state = st.player.as_ref().map(audio_app::player_state)
                            .or_else(|| st.owner.as_ref().and_then(|o| o.frame.listener));
                        let gait_cycles = st.player.as_ref()
                            .map(|p| p.controller.gait_cycles_at(p.alpha()))
                            .or_else(|| st.owner.as_ref().and_then(|o| o.frame.body).map(|body| body.gait_cycles));
                        let materials = st.player.as_ref().map(player::PlayerSystem::step_materials)
                            .or_else(|| st.owner.as_ref().map(|o| o.frame.step_materials))
                            .unwrap_or_default();
                        let mut flybys = if let Some(o) = st.owner.as_mut() {
                            std::mem::take(&mut o.flybys)
                        } else {
                            st.sim_shots.as_mut().map(|shots| shots.take_flybys(st.world_views.epoch()))
                                .unwrap_or_default()
                        };
                        let surfaces = audio_app::StepSurfaces {
                            materials,
                            snow: st.player.as_ref().map(player::PlayerSystem::step_snow)
                                .or_else(|| st.owner.as_ref().map(|o| o.frame.step_snow))
                                .unwrap_or_default(),
                            climate: &st.weather.climate,
                        };
                        if let Some(net) = st.net.as_mut() {
                            flybys.extend(net.take_shot_flybys().into_iter().map(|pass| sim_app::Flyby {
                                bullet: pass.bullet,
                                position: pass.position,
                                tick: pass.tick,
                                distance_sq: pass.distance_sq,
                            }));
                            flybys.sort_by(sim_app::Flyby::compare);
                        }
                        let sim_shots = if let Some(o) = st.owner.as_mut() {
                            o.sounds()
                        } else {
                            st.sim_shots.as_mut().and_then(|shots| shots.take(st.world_views.epoch()))
                        };
                        let gait = gait_cycles.map(|cycles| (st.world_views.epoch(), cycles));
                        aud.apply_combat_settings(&cvars_for_handler);
                        let remote_camps = st.net.as_ref().filter(|net| net.role() == net_app::NetRole::Client)
                            .map(|net| (st.world_views.epoch(), net.remote_campfires()));
                        aud.frame(paused, pl_state, gait, surfaces, sim_shots, frame_world.as_deref(), remote_camps);
                        let swimming = st.player.as_ref().map(player::PlayerSystem::swimming)
                            .or_else(|| st.owner.as_ref().map(|o| o.frame.swimming))
                            .unwrap_or(false);
                        aud.update_swim(&cvars_for_handler, paused, pl_state, swimming, st.world_views.epoch());
                        let alive = st.items.as_ref().is_none_or(|app| app.actor().snapshot().hp > 0.);
                        aud.update_blast_listener(alive);
                        if let Some(props) = st.prop.as_mut() {
                            let listener = st.player.as_ref().and_then(|player| {
                                let world = player.physics_world(st.sim.as_ref().map(|rt| &rt.sim.physics))?;
                                Some((world as &dyn gwe_physics::PhysicsWorld, audio_app::listener_position(player)))
                            });
                            props.play_blast_audio(aud, listener, alive, paused);
                        }
                        if !paused && alive {
                            aud.play_flybys(&flybys);
                        }
                    }
                    // Audio samples the uncompressed surface of this contact first.
                    let snow_zone = gwe_profiler::zone!("frame/npc_snow");
                    st.npc_snow.frame(
                        st.frames_done + 1,
                        frame_world.as_deref(),
                        st.renderer.views().iter().find(|view| view.id == ViewId::PRIMARY)
                            .map(|view| view.camera.position),
                        &st.weather.climate.tracks,
                    );
                    drop(snow_zone);
                    if let Some(screen) = st.ui.as_mut() {
                        if let Err(e) = screen.ensure_size(&mut st.renderer) {
                            log::warn!("ui resize rebuild failed: {e}");
                        }
                    }
                    let mut living_capture = None;
                    if inspect_camp {
                        if let Some(fire) = inspection_fire {
                            let start = *camp_started.get_or_insert_with(|| {
                                log::info!("living capture camp={} position={:?}", fire.id, fire.position);
                                (st.frames_done, std::time::Instant::now())
                            });
                            let age = st.frames_done.saturating_sub(start.0);
                            if age == 8 {
                                living_capture = Some("camp");
                            }
                            if age == 12 {
                                if st.ui_lua.is_none() {
                                    match ui_lua_app::LuaUiApp::load_overlay_only(
                                        &cfg.root, &cfg.ui_lang, bindings.clone(), lazy_items.clone(),
                                        lazy_inventory.clone(), lazy_actor.clone(), cvars_for_handler.clone(),
                                    ) {
                                        Ok(mut ui) => {
                                            ui.set_user_scale(cfg.lua_ui_scale);
                                            st.ui_lua = Some(ui);
                                        }
                                        Err(e) => log::warn!("living capture PDA: {e}"),
                                    }
                                }
                                if let Some(ui) = st.ui_lua.as_mut() {
                                    if !ui.pda_open() { ui.toggle_pda(); }
                                }
                            }
                            if age >= 12 && st.ui_lua.as_ref().is_some_and(|ui| ui.pda_open()) {
                                let reports = st.net.as_ref().filter(|n| n.role() == net_app::NetRole::Client)
                                    .map(|n| n.remote_squad_reports())
                                    .or_else(|| frame_world.as_deref().map(world_view::WorldView::squad_reports))
                                    .unwrap_or_default();
                                if !reports.is_empty() && pda_started.is_none() && start.1.elapsed().as_secs() >= 2 {
                                    log::info!("living capture reports={reports:?}");
                                    living_capture = Some("pda");
                                    pda_started = Some(std::time::Instant::now());
                                }
                            }
                        }
                    }
                    // Host UI pass: the Lua screen / HUD / dialogue plus the
                    // console panel and the statistics overlay (`sync_panels`
                    // applies `r_showfps` and rebuilds the panels only when
                    // they changed — closed console / overlay off cost zero).
                    if st.ui_lua.is_some() {
                        let tick = if st.owner.is_some() || st.sim.is_some() {
                            st.visible_tick()
                        } else { st.frames_done + 1 };
                        let (w, h) = st.renderer.primary_size();
                        let viewport = [w.max(1) as f32, h.max(1) as f32];
                        let WindowedState {
                            ui_lua: lua_slot,
                            console,
                            renderer,
                            net,
                            world_views,
                            ..
                        } = st;
                        if let Some(lua_ui) = lua_slot.as_mut() {
                            lua_ui.push_sim_tick(tick);
                            // Apply at the frame boundary so hit testing continues to use the
                            // presented geometry until the new physical viewport is ready.
                            if cfg.lua_ui_dpi {
                                lua_ui.set_user_scale(ui_lua_app::monitor_scale(
                                    viewport, cfg.lua_ui_scale, monitor_dpi,
                                ));
                            }
                            {
                                let _z = gwe_profiler::zone!("frame/sync_panels");
                                lua_ui.sync_panels(Some(console), viewport);
                            }
                            let store = save_store_for_handler.borrow();
                            let marker_world = store.level().zip(frame_world.as_deref())
                                .map(|(level, view)| pda_app::MarkerWorld {
                                    level, view, traffic: &journey.traffic,
                                });
                            if let Err(e) = lua_ui.frame(dt, renderer, marker_world, net.as_ref()
                                .filter(|net| net.role() == net_app::NetRole::Client)
                                .map(|net| (world_views.epoch(), net.remote_squad_reports()))) {
                                log::warn!("ui_lua frame failed: {e}");
                            }
                        }
                    }
                    drop(hud_zone);
                    let equip_zone = gwe_profiler::zone!("frame/equipment");
                    // HUD weapon viewmodel (plan 48, wave 2B): after the camera
                    // views are final and before `renderer.frame`. Disabled
                    // (`--viewmodel` absent) = `None`, no HUD API calls at all.
                    // Laser sight (plan 48 §4.1, `--laser`): one ray from the
                    // camera through the `dot` bone + additive glow at the hit;
                    // without the flag `laser_enabled()` is false (zero work).
                    // Place the HUD weapon and resolve its muzzle in the original camera.
                    let rendered_camera = base_camera.zip(fire_feedback::primary_mut(st.renderer.views_mut()))
                        .map(|(base, primary)| std::mem::replace(primary, base));
                    let framing = viewmodel_app::Framing::apply(&mut st.renderer, &cvars_for_handler);
                    if let Some(vm) = st.viewmodel.as_mut() {
                        vm.update(&mut st.renderer, if paused { 0.0 } else { dt }, framing);
                    }
                    // Local player weapon (`--weapon <section>`): after the HUD
                    // viewmodel update (its muzzle bone of this frame is the
                    // muzzle flash / tracer origin) and before `renderer.frame`.
                    // The world owns the FX clock even without a local weapon.
                    if let Some(o) = st.owner.as_mut() {
                        o.present(&mut st.renderer, audio_for_handler.borrow_mut().as_mut(), dt);
                    }
                    if st.weapon.is_some() {
                        let WindowedState {
                            weapon,
                            renderer,
                            player,
                            sim,
                            viewmodel,
                            ..
                        } = st;
                        let muzzle = viewmodel
                            .as_ref()
                            .and_then(weapon_app::muzzle_from_viewmodel);
                        let aim = player.as_ref().map(weapon_app::aim_from_player);
                        let world = player.as_ref().and_then(|pl| {
                            let shared = sim.as_ref().map(|rt| &rt.sim.physics);
                            pl.physics_world(shared)
                                .map(|physics| (physics, pl.character))
                        });
                        if let (Some(w), Some(aim), Some((physics, character))) =
                            (weapon.as_mut(), aim, world)
                        {
                            let mut fx = weapon_app::RendererFx::new(renderer);
                            let mut audio_slot = audio_for_handler.borrow_mut();
                            if world_plan.is_none() && !paused && dt_raw.is_finite() {
                                let visual_dt = dt_raw.clamp(0.0, 0.25);
                                if visual_dt > 0.0 {
                                    weapon_app::WeaponFxSink::advance(&mut fx, visual_dt);
                                }
                            }
                            if local_steps.is_some_and(|steps| steps > 0) {
                                w.present_schedule(aim, physics, muzzle, &mut fx, audio_slot.as_mut());
                            }
                        }
                    }
                    if let Some(vm) = st.viewmodel.as_mut() {
                        let sprint = !paused && !controls_blocked && !cfg.net_auto_move
                            && st.input.held(ActionId::Sprint) && st.input.held(ActionId::Crouch);
                        let movement = st.player.as_ref()
                            .map(|player| viewmodel_app::GripMovement::from_player(player, sprint))
                            .or_else(|| st.owner.as_ref().and_then(|o| o.frame.body).map(|body| {
                                viewmodel_app::GripMovement {
                                    speed: body.speed,
                                    phase: body.gait_cycles.fract() as f32,
                                    grounded: body.grounded,
                                    sprint,
                                }
                            }))
                            .unwrap_or_default();
                        let visual = st.weapon.as_ref().map(weapon_app::WeaponApp::visual_frame)
                            .or_else(|| st.owner.as_ref().and_then(|owner| owner.frame.weapon_visual));
                        vm.update_hands(
                            &mut st.renderer,
                            movement,
                            if paused { 0.0 } else { dt },
                            visual,
                            st.offhand.as_ref().is_some_and(|item| item.is_visible()),
                        );
                        let world = laser_world(st.sim.as_ref(), st.player.as_ref());
                        if vm.laser_enabled() {
                            if st.threaded {
                                owner_input.ray = vm.worker_laser_request(&mut st.renderer);
                            }
                            if let Some(owner) = &st.owner {
                                if let Some(current) = owner_input.ray {
                                    vm.present_worker_laser(
                                        &mut st.renderer, current, owner.frame.laser, owner.fresh,
                                    );
                                }
                            } else {
                                vm.update_laser(&mut st.renderer, world);
                            }
                        }
                    }
                    // Left hand / offhand HUD layer (plan 48, wave 2C-2): a
                    // second independent model at the camera, after the right
                    // viewmodel/laser and before `renderer.frame`. Disabled
                    // (flags absent) = `None`, no HUD API calls at all.
                    if let Some(oh) = st.offhand.as_mut() {
                        let placement = st.viewmodel.as_ref().map_or(
                            viewmodel_app::OffhandPlacement::Independent,
                            viewmodel_app::ViewModelApp::offhand_placement,
                        );
                        oh.update(&mut st.renderer, placement, framing);
                    }
                    if let Some((rendered, primary)) =
                        rendered_camera.zip(fire_feedback::primary_mut(st.renderer.views_mut()))
                    {
                        *primary = rendered;
                    }
                    st.weather.climate.breath(
                        &mut st.renderer, st.ui_lua.as_ref(),
                        st.player.is_some() && cfg.camera.is_none() && !cfg.free_cam,
                        if paused { 0. } else { dt },
                    );
                    // First-person body rig (plan 48, wave 2C): the legs of the
                    // worn suit at the player's feet, after the camera/player
                    // are final and before `renderer.frame`. Disabled
                    // (`--body-rig` absent) = `None`, no HUD API calls at all.
                    if let Some(b) = st.body.as_mut() {
                        b.set_sole_probes(cvars_app::lock(&cvars).get_bool("r_body_sole_probes").unwrap_or(false));
                        if let Some(ui) = st.ui_lua.as_ref() {
                            b.sync_outfit(&mut st.renderer, &cfg.root, ui.api().equipment());
                        }
                        // Plan 75 M3: no crouch change behind an open host panel.
                        let crouch = !paused && !controls_blocked && st.input.held(ActionId::Crouch);
                        let input = st
                            .player
                            .as_ref()
                            .map(|pl| body_app::BodyInput::from_player(pl, crouch))
                            .or_else(|| st.owner.as_ref().and_then(|o| o.frame.body)
                                .map(|body| body_app::BodyInput { crouch, ..body }));
                        let world = st.player.as_ref().and_then(|pl| {
                            pl.physics_world(st.sim.as_ref().map(|rt| &rt.sim.physics))
                        });
                        b.update(
                            &mut st.renderer,
                            input.as_ref(),
                            if paused { 0.0 } else { dt },
                            world.map(|w| w as &dyn gwe_physics::PhysicsWorld),
                        );
                        owner_input.foot_probes = b.foot_probes();
                    }
                    // Plan 62 M1: phase clocks (metrics only); the single
                    // attempt object is completed after the pacer wait (or on
                    // exit right after present), before the report slice.
                    let pre_acquire_ms = attempt
                        .started
                        .map(|t| t.elapsed().as_secs_f64() * 1000.0)
                        .unwrap_or(0.0);
                    drop(equip_zone);
                    let autosave_t0 = if tele_metrics { Some(Instant::now()) } else { None };
                    let mut autosave_ms = 0.0f64;
                    let acquire_wait;
                    let mut acquire_ms = 0.0f64;
                    let mut presented_cpu_ms = 0.0f32;
                    let mut presented_gpu_ms = 0.0f32;
                    let mut presented_draws = 0u32;
                    let mut presented_sim_ratio = 1.0f32;
                    let mut presented_tick_end = tick_start;
                    let mut presented_at: Option<Instant> = None;
                    let frame = {
                    // Autosave (44D): tick-interval driven (`save_autosave` cvar
                    // via the runtime cvar layer; 0 = off — one float compare).
                    // Saving is a pure I/O side effect; the sim continuation
                    // stays bit-identical (see `save_app::autosave`).
                    {
                        let _z = gwe_profiler::zone!("frame/autosave");
                        let secs = st.runtime.autosave_secs;
                        let tick = if st.owner.is_some() || st.sim.is_some() {
                            st.visible_tick()
                        } else { st.frames_done + 1 };
                        let mut store = save_store_for_handler.borrow_mut();
                        autosave_timer.observe_store(&store, tick);
                        if st.owner.is_some() {
                            // Plan 101A/A1: arm only, never consume a due tick
                            // on the world-thread path; `poll_autosave` saves on
                            // the next safe boundary.
                            autosave_timer.arm_tick(tick);
                            crate::save_ui::poll_save_events(st, &mut store);
                        } else {
                            crate::save_ui::poll_autosave(
                                st, &mut store, &cvars_for_handler, &mut autosave_timer, secs, tick,
                            );
                        }
                        if st.threaded && !barrier {
                            owner_input.npc_ground = st.sim_view.as_ref().map(|v| v.ground_requests()).unwrap_or_default();
                            owner_input.weapon = weapon_input;
                            owner_input.muzzle = st.viewmodel.as_ref().and_then(weapon_app::muzzle_from_viewmodel);
                            if let Err(e) = st.start_owner(owner_input) {
                                drop(store);
                                record_first_error(&error, e);
                                return finish(&mut state, wref, ExitReason::Fatal);
                            }
                        }
                    }
                        if let Some(t) = autosave_t0 {
                            autosave_ms = t.elapsed().as_secs_f64() * 1000.0;
                        }
                        acquire_wait = st.frame_pacer.wait_before_acquire(fps_cap);
                        let acq_t0 = if tele_metrics { Some(Instant::now()) } else { None };
                        let _zpresent = gwe_profiler::zone!("present");
                        #[cfg(test)]
                        let inject = st.frames_done == 30 && GPU_PROBE.swap(false, std::sync::atomic::Ordering::Relaxed);
                        #[cfg(not(test))]
                        let inject = false;
                        let acquired = if inject {
                            Err(RhiError::Backend("GPU device lost: lifecycle probe".into()))
                        } else {
                            st.device.acquire_frame(st.surface.as_ref().expect("attached window"))
                        };
                        if let Some(t) = acq_t0 {
                            acquire_ms = t.elapsed().as_secs_f64() * 1000.0;
                            attempt.phases.pre_acquire_ms = pre_acquire_ms;
                            attempt.phases.autosave_ms = autosave_ms;
                            attempt.phases.acquire_ms = acquire_ms;
                        }
                        match acquired {
                            Ok(f) => f,
                            Err(e @ (RhiError::SurfaceUnavailable | RhiError::SurfaceTimeout | RhiError::SurfaceOccluded)) => {
                                // Window occluded/minimized: skip frame and retry
                                // (the skipped attempt is completed and counted).
                                let tick_end =
                                    st.visible_tick();
                                if let Some(dist) = attempt.finish(
                                    &mut st.frame_stats,
                                    Some(frame_pace::SkipReason::AcquireUnavailable),
                                    Some(paused),
                                    tick_end,
                                    None,
                                    0.0,
                                    0.0,
                                ) {
                                    let line = dist.line(0.0, 0, 1.0);
                                    log::info!("{line}");
                                }
                                let ms = match st.surface_retry.timeout_delay(matches!(e, RhiError::SurfaceTimeout)) {
                                    Some(delay) => delay,
                                    None => {
                                        log::warn!("recreating surface after 60 consecutive acquire timeouts");
                                        if let Err(reason) = st.recreate_surface(wref, &cfg) {
                                            record_first_error(&error, format!("surface timeout recovery failed: {reason}"));
                                            return finish(&mut state, wref, ExitReason::Fatal);
                                        }
                                        16
                                    }
                                };
                                wref.request_redraw_after(std::time::Duration::from_millis(ms));
                                return Flow::Continue;
                            }
                            Err(RhiError::SurfaceOutdated) => {
                                st.surface_retry.timeouts = 0;
                                let tick_end =
                                    st.visible_tick();
                                if let Some(dist) = attempt.finish(
                                    &mut st.frame_stats,
                                    Some(frame_pace::SkipReason::SurfaceOutdated),
                                    Some(paused),
                                    tick_end,
                                    None,
                                    0.0,
                                    0.0,
                                ) {
                                    let line = dist.line(0.0, 0, 1.0);
                                    log::info!("{line}");
                                }
                                let (w, h) = wref.inner_size();
                                // Plan 94 D2: reconfigure only a valid,
                                // non-zero pending size (device limits included).
                                let max_dim =
                                    st.device.capabilities().max_texture_dimension_2d;
                                match resolution_app::classify_resize(
                                    w,
                                    h,
                                    cfg.test_scene,
                                    max_dim,
                                ) {
                                    Ok(gwe_render::WindowSize::Active { width, height }) => {
                                        if let Err(e) = st.device.configure_surface(
                                            st.surface.as_ref().expect("attached window"),
                                            width,
                                            height,
                                            cfg.vsync,
                                        ) {
                                            log::warn!("surface reconfigure failed: {e}");
                                        }
                                    }
                                    Ok(gwe_render::WindowSize::Paused) => {
                                        log::info!(
                                            "window: {}x{} (minimised) — rendering paused",
                                            w,
                                            h
                                        );
                                    }
                                    Err(e) => {
                                        log::warn!("window: {}x{} not applied: {e}", w, h);
                                    }
                                }
                                wref.request_redraw();
                                return Flow::Continue;
                            }
                            Err(e @ (RhiError::SurfaceLost(_) | RhiError::SurfaceValidation(_)))
                                if st.surface_retry.take() => {
                                let tick_end = st.visible_tick();
                                let _ = attempt.finish(
                                    &mut st.frame_stats, Some(frame_pace::SkipReason::AcquireFailed),
                                    Some(paused), tick_end, None, 0.0, 0.0,
                                );
                                log::warn!("recreating surface after acquire failure: {e}");
                                if let Err(reason) = st.recreate_surface(wref, &cfg) {
                                    record_first_error(&error, format!("{e}, recreate failed: {reason}"));
                                    return finish(&mut state, wref, ExitReason::Fatal);
                                }
                                wref.request_redraw_after(std::time::Duration::from_millis(16));
                                return Flow::Continue;
                            }
                            Err(e) => {
                                log::error!("acquire_frame failed: {e}");
                                let tick_end =
                                    st.visible_tick();
                                let _ = attempt.finish(
                                    &mut st.frame_stats,
                                    Some(frame_pace::SkipReason::AcquireFailed),
                                    Some(paused),
                                    tick_end,
                                    None,
                                    0.0,
                                    0.0,
                                );
                                if st.gpu_retry.device_loss(&e) {
                                    match st.recover_gpu(wref, &cfg, &mut neighbors, &cvars_for_handler, &mut journey) {
                                        Ok(()) => return Flow::Continue,
                                        Err(reason) => record_first_error(&error, format!("{e}, GPU recovery failed: {reason}")),
                                    }
                                } else {
                                    record_first_error(&error, e.to_string());
                                }
                                return finish(&mut state, wref, ExitReason::Fatal);
                            }
                        }
                    };
                    let result = st.renderer.frame(Some(frame));
                    let present_return = tele_metrics.then(Instant::now);
                    if tele_metrics {
                        st.frame_stats.timeline.submit(st.renderer.submit_stamp(), st.start);
                        if let Ok(report) = &result {
                            st.frame_stats.timeline.gpu_duration(report.gpu_frame_ms);
                        }
                    }
                    match result {
                        Ok(report) => {
                            let stats_zone = gwe_profiler::zone!("frame/statistics");
                            st.frames_done += 1;
                            if let Some(tag) = living_capture.map(str::to_owned).or_else(|| st.sim_view.as_mut().and_then(|v| v.take_grip_capture())) {
                                if let Some(path) = cfg.screenshot.as_deref() {
                                    st.device.poll(true);
                                    let result = st.device.read_texture(st.renderer.primary_texture())
                                        .map_err(rerr).and_then(|data| save_png(&format!("{path}.{tag}.png"), &data));
                                    if let Err(e) = result { log::warn!("capture {tag}: {e}"); }
                                }
                            }
                            st.presented_since_attach = true;
                            st.surface_retry.presented();
                            #[cfg(test)]
                            if st.gpu_retry.used || GPU_COMMITTED.load(std::sync::atomic::Ordering::Relaxed) {
                                GPU_PRESENTED.store(true, std::sync::atomic::Ordering::Relaxed);
                            }
                            st.gpu_retry.presented();
                            if st.frames_done == 1 {
                                startup::mark("first-present");
                            }
                            if !first_control && playing && st.input.focused && st.input.captured
                                && !paused && !controls_blocked && !cfg.net_auto_move && st.net.is_none()
                            {
                                first_control = true;
                                startup::mark("first-local-control");
                            }
                            status.borrow_mut().frames_presented = st.frames_done;
                            // Plan 62 M1: the presented attempt metadata is
                            // taken from `FrameReport::frame_index` (the
                            // rendered frame/snapshot, not the already bumped
                            // `Renderer::frame_index()`) and the GPU timing
                            // source; the attempt is completed after the
                            // limiter wait (or right below on exit).
                            let tick_end = st.visible_tick();
                            presented_tick_end = tick_end;
                            presented_at = present_return;
                            presented_cpu_ms = report.cpu_ms as f32;
                            attempt.record_presented(
                                &report,
                                st.renderer.submit_stamp().is_some_and(|(_, _, frame)| frame.is_some()),
                                tick_end,
                                pre_acquire_ms,
                                acquire_ms,
                                autosave_ms,
                            );
                            // Statistics sample (plan 40 §4): one Copy struct,
                            // no allocation; the overlay re-formats its text
                            // at most 4 Hz while on and does nothing while off.
                            let now_secs = st.start.elapsed().as_secs_f64();
                            let (visible_visuals, batches) = st
                                .cull
                                .as_ref()
                                .map(|c| c.last_frame_stats())
                                .unwrap_or((0, 0));
                            let total_visuals = st
                                .cull
                                .as_ref()
                                .map(|c| c.total_visuals() as u32)
                                .unwrap_or(0);
                            let npcs_rendered = match (st.sim_view.as_ref(), st.npcs.as_ref()) {
                                (Some(sv), _) => sv.rendered_last(),
                                (_, Some(sys)) => sys.count() as u32,
                                _ => 0,
                            };
                            let details_instances =
                                st.details.as_ref().map(|d| d.frame_instances()).unwrap_or(0);
                            let scene = stats_app::SceneSnapshot {
                                npcs_rendered,
                                visible_visuals,
                                total_visuals,
                                batches,
                                details_instances,
                            };
                            // Plan 63 M1/M2: only Detailed/Full F3 or the open
                            // console consume the full GPU allocator report;
                            // the app snapshot feeds the unified memory report.
                            let overlay = st.ui_lua.as_ref().map(|ui| ui.overlays().stats().mode());
                            let want_gpu_detail = st.console.visible()
                                || matches!(
                                    overlay,
                                    Some(gwe_ui::OverlayMode::Detailed | gwe_ui::OverlayMode::Full)
                                );
                            // Even the small overlay prints the memory report on exit.
                            let want_memory = st.console.visible() || overlay.is_some_and(|m| m.is_on());
                            let app_mem = st.stats_sampler.sample_ui_memory(
                                now_secs,
                                want_memory,
                                || {
                                    st.ui_lua
                                        .as_ref()
                                        .map(|ui| ui.memory_snapshot())
                                        .or_else(|| st.ui.as_ref().map(|ui| ui.memory_snapshot()))
                                        .unwrap_or_default()
                                },
                            );
                            let sample = st.stats_sampler.sample(
                                now_secs,
                                frame_ms,
                                &report,
                                &st.renderer,
                                sim_snap,
                                scene,
                                app_mem,
                                want_gpu_detail,
                                &st.stats_summary,
                            );
                            if let Some(ui) = st.ui_lua.as_mut() {
                                let _zone = gwe_profiler::zone!("stats/overlay");
                                ui.feed_stats(&sample, now_secs);
                            }
                            if let Some(d) = st.details.as_ref() {
                                if st.frames_done <= 2 || st.frames_done % 60 == 0 {
                                    log::debug!("{}", d.stats_line());
                                }
                            }
                            // Frame-time distribution line every ~300 frames
                            // (INFO): avg/p95/p99/max wall ms, FPS over the
                            // window, renderer frame CPU, GPU ms, draw calls
                            // and the sim/real ratio. Completed after the
                            // limiter wait below (or right here on exit), so
                            // the just-finished attempt and limiter belong to
                            // the window they close (plan 62 M1).
                            presented_gpu_ms = report.gpu_frame_ms as f32;
                            presented_draws = report.draw_calls;
                            presented_sim_ratio = sample.sim_ratio;
                            drop(stats_zone);
                            if let Some(start) = present_return {
                                let ms = start.elapsed().as_secs_f64() * 1000.0;
                                st.stats_sampler.record_statistics_ms(attempt_no, ms);
                                st.frame_stats.timeline.statistics(ms);
                            }
                            gwe_profiler::frame_mark!();
                            #[cfg(test)]
                            let probe_done = GPU_COMMITTED.load(std::sync::atomic::Ordering::Relaxed)
                                && st.sim.as_ref().is_some_and(|rt| rt.ticks() >= 10);
                            #[cfg(test)]
                            if probe_done { GPU_PLAYED.store(true, std::sync::atomic::Ordering::Relaxed); }
                            #[cfg(not(test))]
                            let probe_done = false;
                            if probe_done || pda_started.is_some_and(|t| t.elapsed().as_secs() >= 6) || (cfg.frames > 0 && st.frames_done >= cfg.frames) {
                                // Exit right after present: complete the
                                // attempt (limiter skipped) before leaving.
                                if let Some(dist) = attempt.finish(
                                    &mut st.frame_stats,
                                    None,
                                    Some(paused),
                                    tick_end,
                                    present_return,
                                    0.0,
                                    report.cpu_ms as f32,
                                ) {
                                    let line = dist.line(
                                        report.gpu_frame_ms as f32,
                                        report.draw_calls,
                                        sample.sim_ratio,
                                    );
                                    log::info!("{line}");
                                }
                                return finish(&mut state, wref, ExitReason::Normal);
                            }
                        }
                        Err(e) => {
                            log::error!("frame failed: {e}");
                            let tick_end = st.visible_tick();
                            let _ = attempt.finish(
                                &mut st.frame_stats,
                                Some(frame_pace::SkipReason::PresentInterrupted),
                                Some(paused),
                                tick_end,
                                None,
                                0.0,
                                0.0,
                            );
                            if st.gpu_retry.device_loss(&e) {
                                match st.recover_gpu(wref, &cfg, &mut neighbors, &cvars_for_handler, &mut journey) {
                                    Ok(()) => return Flow::Continue,
                                    Err(reason) => record_first_error(&error, format!("{e}, GPU recovery failed: {reason}")),
                                }
                            } else {
                                record_first_error(&error, e.to_string());
                            }
                            return finish(&mut state, wref, ExitReason::Fatal);
                        }
                    }
                    // Frame cap (`r_fps_cap`, 0 = uncapped): pad the frame to
                    // the cap budget only when the presentation does not pace
                    // the frame itself (`--no-vsync` / `r_vsync 0`). With vsync
                    // the FIFO present already waits for vblank and a second
                    // wait would halve the frame rate (60 Hz + cap 60 -> 30).
                    // Read live from the registry, so a console / `--cvar`
                    // change applies without a restart.
                    if st.last_cap != Some(requested) {
                        let reason = match (cfg.vsync, requested) {
                            (true, _) => "vsync",
                            (false, 0) => "uncapped",
                            _ => "software",
                        };
                        println!("frame pacing: requested={requested} effective={fps_cap} reason={reason}");
                        st.last_cap = Some(requested);
                    }
                    let dense = st.owner.is_some() && cfg.sim_agents >= 24_000;
                    let limiter_ms = if tele_metrics {
                        let lim_t0 = Instant::now();
                        st.frame_pacer.wait_after_present(fps_cap, dense);
                        (acquire_wait + lim_t0.elapsed()).as_secs_f64() * 1000.0
                    } else {
                        st.frame_pacer.wait_after_present(fps_cap, dense);
                        0.0
                    };
                    if let Some(dist) = attempt.finish(
                        &mut st.frame_stats,
                        None,
                        Some(paused),
                        presented_tick_end,
                        presented_at,
                        limiter_ms,
                        presented_cpu_ms,
                    ) {
                        let line = dist.line(presented_gpu_ms, presented_draws, presented_sim_ratio);
                        log::info!("{line}");
                    }
                    let _video_zone = gwe_profiler::zone!("frame/video");
                    // Live video options (`r_window_mode`, `r_resolution`):
                    // switch presentation mode and resize the client area.
                    {
                        let reg = cvars_app::lock(&cvars_for_handler);
                        let mode = cvars_app::window_mode_from_cvar(
                            reg.get_enum("r_window_mode").unwrap_or("windowed"),
                        );
                        let resolution = reg
                            .get("r_resolution")
                            .and_then(cvars_app::parse_resolution);
                        drop(reg);
                        if mode != st.applied_window_mode {
                            wref.set_window_mode(mode);
                            st.applied_window_mode = mode;
                            if mode == gwe_platform::WindowMode::Windowed {
                                if let Some((w, h)) = resolution {
                                    wref.set_inner_size(w, h);
                                    st.applied_window_resolution = (w, h);
                                }
                            }
                            log::info!("window: mode -> {}", mode.as_str());
                        }
                        if let Some(res) = resolution {
                            if res != st.applied_window_resolution {
                                st.applied_window_resolution = res;
                                if st.applied_window_mode == gwe_platform::WindowMode::Windowed
                                {
                                    wref.set_inner_size(res.0, res.1);
                                    log::info!("window: resolution -> {}x{}", res.0, res.1);
                                }
                            }
                        }
                    }
                    wref.request_redraw();
                    Flow::Continue
                }
                PlatformEvent::Input(InputEvent::MouseMoved { x, y }) => {
                    if let Some(st) = state.as_deref_mut() {
                        st.input.cursor = Some([x, y]);
                        st.update_pointer(wref.inner_size());
                    }
                    Flow::Continue
                }
                PlatformEvent::Input(InputEvent::MouseWheel { delta_y }) => {
                    if !delta_y.is_finite() {
                        return Flow::Continue;
                    }
                    if let Some(st) = state.as_deref_mut() {
                        // Save / load menu (44D): wheel scrolls the open panel.
                        if crate::save_ui::menu_is_open(st) {
                            let dy = (delta_y as f32) * WHEEL_DP_PER_NOTCH;
                            let mut store = save_store_for_handler.borrow_mut();
                            crate::save_ui::handle_menu_event(
                                st,
                                UiEvent::Wheel { delta_y: dy },
                                &mut store,
                                &cvars_for_handler,
                            );
                            st.input.end_frame();
                            wref.request_redraw();
                            return Flow::Continue;
                        }
                        // Plan 75 M3: an open host panel (HUD inventory,
                        // dialogue) owns the wheel: it scrolls the panel and
                        // never reaches the weapon / gameplay or the free
                        // camera speed.
                        if host_panels(st).blocks_gameplay() {
                            let dy = (delta_y as f32) * WHEEL_DP_PER_NOTCH;
                            if dy.is_finite() && dy != 0.0 {
                                let (w, h) = st.renderer.primary_size();
                                let viewport = [w.max(1) as f32, h.max(1) as f32];
                                if let Some(ui) = st.ui_lua.as_mut() {
                                    let event = UiEvent::Wheel { delta_y: dy };
                                    let _ = ui.send_dialog_event(viewport, event)
                                        || ui.send_hud_event(viewport, event);
                                }
                            }
                            st.input.end_frame();
                            wref.request_redraw();
                            return Flow::Continue;
                        }
                        let event = InputEvent::MouseWheel { delta_y };
                        if (cfg.play && st.playing() || cfg.free_cam) && st.input.captured {
                            st.input.set_context(Context::Gameplay);
                            st.input.feed(&event);
                            if route_input!(st.apply_host_command(wref)) {
                                return Flow::Continue;
                            }
                            if let Some(fc) = st.free_cam.as_mut() {
                                fc.speed_step(delta_y as f32);
                            }
                            return Flow::Continue;
                        }
                        let decision = st.menu_device(&event, cfg.play, wref);
                        if decision.exit {
                            return finish(&mut state, wref, ExitReason::Escape);
                        }
                        if decision.capture || decision.consumed {
                            return Flow::Continue;
                        }
                        let capturing = st
                            .ui_lua
                            .as_ref()
                            .map_or(false, |ui| ui.is_capturing_input());
                        if st.ui_lua.is_some() && !st.input.captured && !capturing {
                            // Platform wheel deltas are in notches; gwe-ui
                            // scrolls in dp (`Wheel.delta_y`).
                            let dy = (delta_y as f32) * WHEEL_DP_PER_NOTCH;
                            if dy.is_finite() && dy != 0.0 {
                                let (w, h) = st.renderer.primary_size();
                                let viewport = [w.max(1) as f32, h.max(1) as f32];
                                let overlay_consumed = match st.ui_lua.as_mut() {
                                    Some(ui) => {
                                        let event = UiEvent::Wheel { delta_y: dy };
                                        ui.send_dialog_event(viewport, event)
                                            || ui.send_hud_event(viewport, event)
                                    }
                                    None => false,
                                };
                                if !overlay_consumed {
                                    if let Some(ui) = st.ui_lua.as_mut() {
                                        ui.send_event(viewport, UiEvent::Wheel { delta_y: dy });
                                    }
                                }
                            }
                        }
                    }
                    Flow::Continue
                }
                PlatformEvent::Input(_) => Flow::Continue,
                PlatformEvent::Suspended => {
                    if let Some(st) = state.as_deref_mut().filter(|st| st.surface.is_some()) {
                        early_input.clear();
                        wref.set_cursor_capture(false);
                        if let Some(audio) = audio_for_handler.borrow_mut().as_mut() {
                            audio.detach_sources();
                        }
                        if let Err(e) = st.detach_window() {
                            record_first_error(&error, e);
                            return finish(&mut state, wref, ExitReason::Fatal);
                        }
                    }
                    Flow::Continue
                }
            }
        },
    );

    let platform: Box<dyn Platform> = startup.platform();
    let platform_result = platform.run(desc, handler).map_err(|e| e.to_string());
    let recorded = error_out.borrow().clone();
    let error = match platform_result {
        Err(e) => Some(e),
        Ok(()) => recorded,
    };
    // Window creation/resume failure (`window-create: ...`, `no-window: ...`,
    // surface/init error) and a clean loop return without a created window
    // are failures, never a silent success (plan 83 O1).
    let resumed = *window_resumed.borrow();
    run_outcome(scenario, resumed, error)
}

/// Exit code of the start-up `--exec` sequence when a mandatory command
/// failed (plans 67 V4, 70 S3): the dependent exit `--save` is not performed.
const EXEC_FAILED_EXIT_CODE: i32 = 2;

/// Decision of the start-up `--exec` loop for one spec (plans 67 V4, 70 S3).
#[derive(Clone, Debug, PartialEq, Eq)]
enum ExecStep {
    /// Run the next `--exec` spec.
    Next,
    /// `quit` ran: stop the sequence, perform the exit `--save`, exit 0.
    QuitSave,
    /// A mandatory command failed: stop the sequence, skip the exit
    /// `--save`, exit with [`EXEC_FAILED_EXIT_CODE`].
    Failed(String),
}

/// Maps one [`console_host::run_exec`] result to the start-up sequence
/// decision (plans 67 V4, 70 S3): an unreadable exec spec is a failed
/// scenario too.
fn exec_step(result: Result<console_host::ExecOutcome, String>) -> ExecStep {
    match result {
        Ok(console_host::ExecOutcome::Continue) => ExecStep::Next,
        Ok(console_host::ExecOutcome::Quit) => ExecStep::QuitSave,
        Ok(console_host::ExecOutcome::Failed(error)) => ExecStep::Failed(error),
        Err(error) => ExecStep::Failed(error),
    }
}

/// Initializes the external shader files and the compilation cache for a
/// rendering run (`--shader-dir`, `--shader-cache`).
/// Report / inspection modes (`--report-shaders`, `--dump-bindings`) return
/// before this is called; the guard here keeps them free of side effects.
fn init_render_shader_files(cfg: &Config) -> Result<(), String> {
    if cfg.report_shaders || cfg.dump_bindings {
        return Ok(());
    }
    let _z = gwe_profiler::zone!("assets/init_shaders");
    gwe_render::shader_files::init_shader_files(Some(Path::new(&cfg.root)), &cfg.shader_files)
}

fn main() {
    startup::mark("start");
    let cfg = match parse_args() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("error: {e}");
            eprintln!("run with --help for usage");
            std::process::exit(2);
        }
    };
    run_configured(cfg, std::env::args().skip(1).collect());
}

/// Run alone because logging and worker pools are process-global.
#[test]
#[ignore = "requires GWE_TEST_ROOT, GWE_TEST_SHADERS and Vulkan"]
fn rendered_gameplay_equipment() {
    let root = std::env::var("GWE_TEST_ROOT").unwrap();
    let shaders = std::env::var("GWE_TEST_SHADERS").unwrap();
    let args: Vec<String> = [
        "--root", &root, "--headless", "--level", "factory",
        "--shader-dir", &shaders, "--backend", "vulkan", "--play",
        "--weapon", "wpn_m4_ru556", "--weapon-scope", "acog",
        "--weapon-laser", "lsa_1", "--laser", "--deferred", "--viewmodel-aim",
        "--clouds", "rts", "--sim", "--sim-agents", "5000",
        "--sim-render", "32", "--frames", "180",
    ].into_iter().map(str::to_owned).collect();
    startup::mark("start");
    let cfg = parse_args_from(args.iter().cloned(), None).unwrap();
    run_configured(cfg, args);
}

// Run separately so global logging and worker pools belong to this scenario.
#[test]
#[ignore = "requires GWE_TEST_ROOT, GWE_TEST_SHADERS and Vulkan"]
fn rendered_travel_100k() {
    let root = std::env::var("GWE_TEST_ROOT").unwrap();
    let shaders = std::env::var("GWE_TEST_SHADERS").unwrap();
    let preload = std::env::var("GWE_TEST_PRELOAD").unwrap_or_else(|_| "0".into());
    assert!(matches!(preload.as_str(), "0" | "1" | "2"));
    let args: Vec<String> = [
        "--root", &root, "--headless", "--level", "l01_escape",
        "--shader-dir", &shaders, "--backend", "vulkan", "--play",
        "--level-transitions", "--travel-route", "l02_garbage", "--sim",
        "--sim-agents", "100000", "--sim-render", "32", "--details", "off",
        "--cvar", &format!("world_preload_neighbors={preload}"), "--frames", "850",
    ].into_iter().map(str::to_owned).collect();
    startup::mark("start");
    let cfg = parse_args_from(args.iter().cloned(), None).unwrap();
    run_configured(cfg, args);
}

fn run_configured(cfg: Config, raw_args: Vec<String>) {
    // Capture migration warnings from archived settings and legacy switches.
    init_logging(cfg.log_level.as_deref());
    // ---- CVars (plan 40 §1): one shared registry, archive < CLI ----------
    // Precedence: CLI (`--flag` mappings + `--cvar`) > archive file
    // (`<root>/appdata/gwe_settings.ltx`) > default. The effective values are
    // synced back into `cfg` so every start-up path uses them.
    let cvars = cvars_app::new_registry();
    let cvar_warnings: Vec<String>;
    {
        let mut reg = cvars_app::lock(&cvars);
        cvar_warnings = cvars_app::load_archive(&mut reg, &cfg.root);
        let normalized = normalize_args(raw_args);
        let cli_cvars = match cvars_app::cli_cvars_from_args(&normalized) {
            Ok(list) => list,
            Err(e) => {
                eprintln!("error: {e}");
                std::process::exit(2);
            }
        };
        if let Err(e) = cvars_app::apply_cli(&mut reg, &cli_cvars, &cfg.cvars) {
            eprintln!("error: {e}");
            std::process::exit(2);
        }
    }
    let mut cfg = cfg;
    cvars_app::sync_cfg_from_cvars(&mut cfg, &cvars_app::lock(&cvars));
    // The CVAR specifies live actors. Add arrival slots only after applying it.
    if cfg.level_transitions {
        if let Err(e) = transit::configure(&mut cfg) {
            eprintln!("travel startup: {e}");
            std::process::exit(2);
        }
    }
    // Plan 94 D2: one final check of the effective size after CLI + archive
    // + `--cvar`, before any resource, world or GPU object is created.
    if let Err(e) = resolution_app::validate_final_resolution(
        "configured",
        cfg.width,
        cfg.height,
        cfg.test_scene,
    ) {
        eprintln!("error: {e}");
        std::process::exit(2);
    }
    // Plan 90 L2: run requirements are derived from the command line before
    // any resource (shaders, configs, level, assets) is read.
    let requirements = RunRequirements::from_config(&cfg);
    let status: Rc<RefCell<RunStatus>> = Rc::new(RefCell::new(RunStatus::default()));
    for warning in &cvar_warnings {
        log::warn!("cvars: {warning}");
    }
    {
        let reg = cvars_app::lock(&cvars);
        let changed: Vec<String> = reg
            .list(None)
            .into_iter()
            .filter(|row| row.value != row.default)
            .map(|row| format!("{}={}", row.name, row.value))
            .collect();
        let line = format!(
            "cvars: {} registered | {} changed from default{} | archive {}",
            reg.len(),
            changed.len(),
            if changed.is_empty() {
                String::new()
            } else {
                format!(" ({})", changed.join(", "))
            },
            cvars_app::settings_path(&cfg.root).display()
        );
        println!("{line}");
        log::info!("{line}");
    }
    log::info!(
        "requirements: strict {} | diagnostic scene {} | game mode {} | allow fallback {}",
        requirements.strict,
        requirements.diagnostic_scene,
        requirements.game_mode,
        requirements.allow_fallback
    );
    gwe_profiler::init(gwe_profiler::ProfileConfig {
        mode: cfg.profile,
        ..gwe_profiler::ProfileConfig::default()
    });
    if cfg.profile != ProfileMode::Off {
        println!(
            "profile: {} | metrics {} | tracy feature {} | tracy client running {}",
            cfg.profile.as_str(),
            cfg.profile.collects_metrics(),
            gwe_profiler::tracy_feature(),
            gwe_profiler::tracy_running()
        );
    }
    // `--report-shaders`: blender-name inventory + family coverage (no GPU).
    if cfg.report_shaders {
        match shader_report::load_inventory(&cfg.root, cfg.level.as_deref()) {
            Ok((level, inv)) => {
                for line in shader_report::report_lines(&level, &inv) {
                    println!("{line}");
                    log::info!("{line}");
                }
            }
            Err(e) => {
                eprintln!("error: {e}");
                std::process::exit(2);
            }
        }
        return;
    }
    // Render preset (`--rpreset` / `--rspec`): parsed, logged and applied to
    // the settings the current renderer consumes (`apply_preset_to_config`);
    // without the flags every default stays untouched.
    let preset = match load_preset(&cfg) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("error: {e}");
            eprintln!("run with --help for usage");
            std::process::exit(2);
        }
    };
    if let Some(p) = &preset {
        for line in preset_summary_lines(p) {
            println!("{line}");
            log::info!("{line}");
        }
    }
    if let Some(p) = &preset {
        apply_preset_to_config(&mut cfg, p);
        // The preset keys the renderer consumes win over the archive for the
        // settings not given on the CLI; write them back so the cvar runtime
        // and the start-up configuration agree.
        for warning in cvars_app::write_preset_to_cvars(&cfg, &mut cvars_app::lock(&cvars)) {
            log::warn!("cvars: {warning}");
        }
    }
    let root_exists = Path::new(&cfg.root).exists();
    println!(
        "root: {} ({})",
        cfg.root,
        if root_exists { "exists" } else { "missing" }
    );
    // Input bindings: load `appdata/controls.ltx` (defaults when absent),
    // apply `--reset-bindings` / `--bind` (saves on change), `--dump-bindings`
    // prints the layout and exits.
    let bindings = match input_app::apply_cli(&cfg.root, &cfg.binds, cfg.reset_bindings) {
        Ok(map) => map,
        Err(e) => {
            eprintln!("error: {e}");
            std::process::exit(2);
        }
    };
    if cfg.dump_bindings {
        print!("{}", bindings.serialize_ltx());
        return;
    }
    // External WGSL shaders (game data `shaders/gwe/`) and the compilation
    // cache; must run before the first `Renderer::new`, after the report /
    // inspection modes have returned.
    if let Err(e) = init_render_shader_files(&cfg) {
        eprintln!("shader files: {e}");
        std::process::exit(2);
    }
    // Live binding layout shared between the window input (`AppInput`) and
    // the Lua `gwe.input.*` API (controls screen rebinds apply immediately).
    let shared_bindings = controls_app::shared(bindings.clone());

    cpu_pools::startup(cfg.headless, cfg.sim, use_demo_views(&cfg) || (cfg.play && cfg.weapon.is_some()));

    // Real game data: decoded once on CPU here, uploaded to the GPU when the
    // renderer is created. Strict mode rejects a failed request before
    // mounting a world or attaching a renderer to the loading window.
    // Every loading stage has a private completion channel. Check close
    // before consuming even a completed result. No exit save before mount.
    macro_rules! startup_step {
        ($result:expr) => {
            match $result {
                Ok(Some(value)) => value,
                Ok(None) => {
                    startup::mark("cancelled");
                    emit_run_outcome(&requirements, None, None, &status.borrow(), RunOutcomeKind::Cancelled);
                    return;
                }
                Err(e) => {
                    eprintln!("startup error: {e}");
                    emit_run_outcome(&requirements, None, None, &status.borrow(), RunOutcomeKind::Fatal);
                    std::process::exit(2);
                }
            }
        }
    }
    let mut startup = startup_step!(startup::Startup::open(&cfg).map(Some));
    let mut assets: Option<Arc<level::LevelAssets>> = None;
    let mut collision = None;
    let mut prepared_items = None;
    let mut prepared_spawn = None;
    let mut fallback_reason: Option<String> = None;
    if requirements.diagnostic_scene {
        println!("level: --test-scene — rendering the procedural test scene");
    } else {
        let _z = gwe_profiler::zone!("assets/load_level");
        let load = cfg.clone();
        let result = startup_step!(startup.run("level", move |cancel| {
            level::load_cancelable(
                &load.root,
                load.level.as_deref(),
                scene_load_options(&load),
                &cancel,
            )
        }));
        match result {
            Ok(mut loaded) => {
                collision = loaded.collision.take();
                if let Some(selector) = &cfg.moving_prop {
                    loaded.moving_prop = moving_prop::Props::prepare(&mut loaded, selector);
                    if loaded.moving_prop.is_none() {
                        eprintln!("--moving-prop {selector}: no matching spawn mesh");
                        std::process::exit(2);
                    }
                }
                prepared_items = loaded.registry.take();
                prepared_spawn = loaded.spawn.take();
                for line in &loaded.report {
                    println!("  {line}");
                    log::info!("{line}");
                }
                assets = Some(Arc::new(loaded));
            }
            Err(e) => match missing_level_action(&requirements) {
                MissingLevelAction::DiagnosticFallback => {
                    log::warn!("level not loaded ({e}); rendering the procedural test scene");
                    println!("level: not loaded ({e}) — rendering the procedural test scene");
                    fallback_reason = Some(e);
                }
                MissingLevelAction::StrictFailure => {
                    // Strict (plan 90 L2): fail with code 2 before renderer creation.
                    let line = format!(
                        "strict level: requested world could not be loaded ({e}); use --test-scene for the procedural diagnostic scene or --allow-fallback to accept the fallback"
                    );
                    eprintln!("error: {line}");
                    log::error!("{line}");
                    emit_run_outcome(
                        &requirements,
                        None,
                        None,
                        &status.borrow(),
                        RunOutcomeKind::Fatal,
                    );
                    std::process::exit(STRICT_LEVEL_EXIT_CODE);
                }
            },
        }
    }
    cfg.npc_face_material = cvars_app::lock(&cvars).get_bool("r_npc_face_material").unwrap_or(true);
    cfg.optimize_water = cvars_app::lock(&cvars).get_bool("g_water_fast").unwrap_or(true);
    cfg.prepare_local_ice = cfg.play && !cfg.net_host && cfg.net_connect.is_none()
        && (cfg.load.is_some() || {
            let reg = cvars_app::lock(&cvars);
            ["g_ice_support", "g_swim", "g_swim_npc", "g_buoyancy"]
                .iter().any(|key| reg.get_bool(key).unwrap_or(false))
        });
    let actual_level: Option<String> = assets.as_ref().map(|a| a.level_name.clone());
    let mut save_store = save_app::SaveStore::new(&cfg.root, actual_level.as_deref());
    save_store.require_components(cfg.sim, cfg.play);
    save_store.scene_bytes = assets.as_deref().map_or(0, level::LevelAssets::payload_bytes);
    // Items (`gwe-items`): item registry, live inventory / actor state
    // shared with the Lua API (`gwe.items.*`, `gwe.inventory.*`,
    // `gwe.actor.*`) and the level's `level.spawn` item list. Loaded before
    // the HUD / viewmodel resolution so `--weapon <section>` can derive its
    // HUD model from the already loaded item registry.
    let items_app: Option<items_app::ItemsApp> = if root_exists {
        let _z = gwe_profiler::zone!("assets/load_items");
        let static_visuals = assets.as_deref().map_or(&[][..], |a| a.static_visuals.as_slice());
        let app = items_app::ItemsApp::install(
            &cfg.root, actual_level.as_deref(), static_visuals, prepared_items, prepared_spawn,
        );
        let line = app.report_line();
        println!("{line}");
        log::info!("{line}");
        Some(app)
    } else {
        println!("items: disabled (root '{}' does not exist)", cfg.root);
        None
    };
    // World simulation (`--sim`) and the first-person player (`--play`): both need
    // a real loaded level (`level.cform`).
    let mut sim: Option<sim_app::SimRuntime> = None;
    let mut player_state: Option<player::PlayerSystem> = None;
    if cfg.sim || cfg.play {
        match &assets {
            Some(a) => {
                let level = a.level_name.clone();
                // Underground maps never freeze. Keep the single terrain BVH for the crowd.
                let prepare_ice = cfg.prepare_local_ice && !a.underground;
                let focus = a.focus;
                if cfg.sim {
                    let load = cfg.clone();
                    let prepared = collision.take();
                    let sim_level = level.clone();
                    let (sim_built, store, source) = startup_step!(startup.run("simulation", move |_| {
                        // Explicit CLI persistence needs the same fingerprint as F5/F9.
                        // Leave plain headless benchmarks free of unrelated disk reads.
                        let prefetch = !load.headless || load.load.is_some() || load.save.is_some();
                        let mut result = save_app::identity::build_sim(&mut save_store, prefetch, || {
                            sim_app::SimRuntime::new_with_cform_and_ice(
                                &load.root,
                                &sim_level,
                                load.sim_agents,
                                load.sim_combat,
                                load.travel_alife,
                                load.lua_campaign,
                                prepared.as_ref().map(|(mesh, bytes)| (mesh, *bytes)),
                                prepare_ice,
                            )
                        });
                        if let Ok(rt) = &mut result {
                            if prepare_ice {
                                rt.sim.physics.optimize_split_liquid(load.optimize_water);
                            }
                            if load.level_transitions {
                                rt.sim.warm_travel_graph();
                            } else if load.load.is_none() {
                                // Seed stationary pairs before MT6 starts. Restoring a save
                                // or reserving travel slots would change this roster.
                                let _zone = gwe_profiler::zone!("startup/contacts");
                                rt.sim.warm_travel_contacts();
                            }
                        }
                        (result, save_store, prepared)
                    }));
                    save_store = store;
                    collision = source;
                    match sim_built {
                        Ok(mut rt) => {
                            rt.sim.configure_campaign_clock(cfg.campaign_epoch_ms, cfg.campaign_scale)
                                .expect("validated campaign settings on a fresh world");
                            if cfg.projectile_speed != 0 {
                                assert!(rt.sim.set_shot_speed(cfg.projectile_speed));
                            }
                            if cfg.level_transitions && cfg.load.is_none(){
                                let count=rt.sim.agent_count();
                                if let Err(e)=rt.sim.reserve_travel_slots(transit::RESERVE.min(count)){
                                    eprintln!("travel reserve: {e}");std::process::exit(2);
                                }
                            }
                            for line in rt.build_lines() {
                                println!("{line}");
                                log::info!("{line}");
                            }
                            sim = Some(rt);
                        }
                        Err(e) => {
                            log::warn!("sim disabled: {e}");
                            println!("sim: disabled ({e})");
                        }
                    }
                }
                if cfg.play {
                    let pcfg = player::PlayerConfig::from_root(&cfg.root);
                    let res = match sim.as_mut() {
                        Some(rt) if cfg.qa_x8_pickup => {
                            items_app.as_ref().ok_or_else(|| "items unavailable".to_owned())
                                .and_then(|items| x8_pickup_qa::prepare(rt, items, pcfg, a.water.clone()))
                        }
                        None if cfg.qa_x8_pickup => Err("campaign simulation unavailable".into()),
                        // Share the sim physics world (one level trimesh).
                        Some(rt) => {
                            // Use the same walkable indoor floor with and without NPC simulation.
                            let focus = if level::cover_capture_profile(&a.level_name).ok().flatten().is_some() {
                                focus
                            } else {
                                player::underground_focus(&cfg.root, &a.level_name).unwrap_or(focus)
                            };
                            let foliage = rt.sim.foliage.clone();
                            player::PlayerSystem::new_shared(
                                &mut rt.sim.physics,
                                pcfg,
                                focus,
                                foliage,
                                a.water.clone(),
                            )
                        }
                        None => {
                            let root = cfg.root.clone();
                            let source = collision.take();
                            let level = level.clone();
                            let water = a.water.clone();
                            startup_step!(startup.run("physics", move |_| {
                                player::PlayerSystem::new_standalone_with_ice(
                                    &root, &level, pcfg, focus, water,
                                    source.as_ref().map(|(mesh, _)| mesh),
                                    prepare_ice,
                                )
                            }))
                        }
                    };
                    match res {
                        Ok(mut sys) => {
                            let line = format!(
                                "player: spawned on '{}' — {}",
                                level,
                                sys.controller.summary_line()
                            );
                            println!("{line}");
                            log::info!("{line}");
                            // With a world simulation, start looking at the nearest agent
                            // so the first-person frame shows the simulated NPCs.
                            if let Some(rt) = sim.as_ref().filter(|_| !cfg.qa_x8_pickup) {
                                let eye = sys.controller.eye();
                                let mut best: Option<(f32, glam::Vec3)> = None;
                                for i in 0..rt.sim.agent_count() {
                                    if let Some(p) = rt.sim.character_position(i) {
                                        let dx = p.x - eye.x;
                                        let dy = p.y - eye.y;
                                        let dz = p.z - eye.z;
                                        let d2 = dx * dx + dy * dy + dz * dz;
                                        if d2.is_finite()
                                            && best.map_or(true, |(b, _)| d2 < b)
                                        {
                                            // Aim at chest height of the agent.
                                            best = Some((
                                                d2,
                                                glam::Vec3::new(
                                                    p.x,
                                                    p.y - player::CAPSULE_CENTER + 1.2,
                                                    p.z,
                                                ),
                                            ));
                                        }
                                    }
                                }
                                if let Some((d2, target)) = best {
                                    sys.controller.face_point(target);
                                    log::info!(
                                        "play: facing nearest sim agent at {:.1} m (yaw {:.1} deg)",
                                        d2.sqrt(),
                                        sys.controller.player.yaw.to_degrees()
                                    );
                                }
                            }
                            player_state = Some(sys);
                        }
                        Err(e) => {
                            if cfg.qa_x8_pickup {
                                eprintln!("--qa-x8-pickup: {e}");
                                log::error!("--qa-x8-pickup: {e}");
                                std::process::exit(2);
                            }
                            log::warn!("play disabled: {e}");
                            println!("play: disabled ({e})");
                        }
                    }
                }
            }
            None => {
                if cfg.qa_x8_pickup {
                    eprintln!("--qa-x8-pickup: no real labx8 level loaded");
                    std::process::exit(2);
                }
                println!("sim/play: disabled (no real level loaded)");
            }
        }
    }
    drop(collision);
    // Weapon gameplay (`--weapon <section>`): stats + visual from the item
    // registry (`gwe-items`) mapped to the Shot/Bullet Manager weapon config;
    // local/SP only, bound to the equipped copy when available. `None`
    // (flag absent) = no `ShotManager`, no FX records, no audio calls.
    let weapon: Option<weapon_app::WeaponApp> = {
        let shared_items = items_app.as_ref().map(|app| app.shared_items());
        let registry = shared_items.as_ref().map(|s| s.registry());
        match weapon_app::WeaponApp::from_flag(
            registry,
            cfg.weapon.as_deref(),
            Some(&cfg.root),
            cfg.weapon_auto,
        ) {
            Ok(mut w) => {
                if let Some(weapon) = w.as_mut() {
                    assert!(weapon.set_projectile_speed(cfg.projectile_speed));
                    if let Some(section) = cfg.weapon_suppressor.as_deref() {
                        if let Err(e) = weapon.configure_suppressor(&cfg.root, section, cvars.clone()) {
                            eprintln!("error: --weapon-suppressor: {e}");
                            std::process::exit(2);
                        }
                    }
                }
                if let (Some(weapon), Some(items)) = (w.as_mut(), items_app.as_ref()) {
                    weapon.bind_inventory(items.shared_inventory());
                }
                w
            }
            Err(e) => {
                eprintln!("error: --weapon: {e}");
                log::error!("--weapon: {e}");
                std::process::exit(2);
            }
        }
    };
    if let Some(w) = weapon.as_ref() {
        let line = w.summary_line();
        println!("{line}");
        log::info!("{line}");
        if cfg.play && player_state.is_none() {
            log::warn!("weapon: --play is not active (no player) — firing input disabled");
        }
    }
    let load = cfg.clone();
    let shared = items_app.as_ref().map(|app| app.shared_items());
    let section = weapon.as_ref().map(|w| w.setup().section.clone());
    let model = weapon.as_ref().and_then(|w| w.viewmodel_model()).map(str::to_owned);
    let has_sim = sim.is_some();
    let mut transitions = None;
    if cfg.transition_probe || cfg.level_transitions {
        if let (Some(a), Some(p)) = (assets.as_ref(), player_state.as_ref()) {
            let pos = p.controller.player.position;
            match transition_probe::Tracker::new(&cfg.root, &a.level_name) {
                Ok(mut probe) => {
                    let hits = probe.sample([pos.x, pos.y, pos.z]);
                    println!("transition-probe level={} zones={} hits={hits:?}", a.level_name, probe.len());
                    transitions = Some(probe);
                }
                Err(e) => log::warn!("transition-probe: {e}"),
            }
        } else {
            log::warn!("transition-probe requires a level and a player");
        }
    }
    let has_player = player_state.is_some();
    let mut display = startup_step!(startup.run("models", move |cancel| {
        load_display(
            &load, section.as_deref(), model.as_deref(), shared.as_ref(),
            has_sim, has_player, root_exists, &cancel,
        )
    }).and_then(Option::transpose));
    let mut items_app = items_app;
    let mut shared_bindings = shared_bindings;
    let mut cvars = cvars;
    let startup_cvars = cvars_app::lock(&cvars).clone();
    let mut ui_lua: Option<ui_lua_app::LuaUiApp> = None;
    if let Some(module) = cfg.ui_lua.as_deref() {
        let _z = gwe_profiler::zone!("assets/load_ui_lua");
        let t = Instant::now();
        if !root_exists {
            println!("ui-lua: disabled (root '{}' does not exist)", cfg.root);
        } else {
            match ui_lua_app::LuaUiApp::load_with_gameplay(
                &cfg.root,
                module,
                cfg.ui_screen.as_deref(),
                &cfg.ui_lang,
                &mut shared_bindings,
                items_app.as_mut(),
                &mut cvars,
            ) {
                Ok(app) => {
                    println!(
                        "ui-lua: module '{}' screen '{}' loaded in {:.1} ms (CPU)",
                        module,
                        app.screen_name(),
                        t.elapsed().as_secs_f64() * 1000.0
                    );
                    let mut app = app;
                    app.set_user_scale(cfg.lua_ui_scale);
                    for line in app.load_report_lines() {
                        println!("  {line}");
                        log::info!("{line}");
                    }
                    ui_lua = Some(app);
                }
                Err(e) => {
                    log::warn!("ui-lua requested ({module}), not loaded: {e}");
                    println!("ui-lua: disabled ({e})");
                }
            }
        }
    }
    // `--dialog <id>`: attach the X-Ray dialogue panel (the `gwe-dialogs`
    // engine over the shared inventory) and open the dialog. Without
    // `--ui-lua` the UI pass runs in overlay-only mode (the panel is the whole
    // frame).
    // Install the campaign journal before --load even without a startup panel.
    let campaign_panel = cfg.lua_campaign && cfg.play && !cfg.headless;
    if let Some(dialog_id) = cfg.dialog.clone().or_else(|| campaign_panel.then(|| live_dialog::ID.into())) {
        if !root_exists {
            println!("dialog: disabled (root '{}' does not exist)", cfg.root);
        } else {
            if ui_lua.is_none() {
                let (shared_items, shared_inventory, shared_actor) = match items_app.as_ref() {
                    Some(app) => (
                        app.shared_items(),
                        app.shared_inventory(),
                        app.shared_actor(),
                    ),
                    None => {
                        let inventory = gwe_lua_api::SharedInventory::empty();
                        let actor =
                            gwe_lua_api::SharedActor::new(Default::default(), inventory.clone());
                        (gwe_lua_api::SharedItems::empty(), inventory, actor)
                    }
                };
                match ui_lua_app::LuaUiApp::load_overlay_only(
                    &cfg.root,
                    &cfg.ui_lang,
                    shared_bindings.clone(),
                    shared_items,
                    shared_inventory,
                    shared_actor,
                    cvars.clone(),
                ) {
                    Ok(mut app) => {
                        app.set_user_scale(cfg.lua_ui_scale);
                        for line in app.load_report_lines() {
                            println!("  {line}");
                            log::info!("{line}");
                        }
                        ui_lua = Some(app);
                    }
                    Err(e) => {
                        log::warn!("dialog: UI pass not started: {e}");
                        println!("dialog: disabled ({e})");
                    }
                }
            }
            if let Some(app) = ui_lua.as_mut() {
                if !cfg.headless {app.campaign_fx.attach(app.api());}
                let dialogs = app.lua_dialogs();
                app.enable_dialog(dialogs.clone());
                if let Some(bridge) = sim.as_ref().and_then(|rt|rt.sim.lua()) {
                    if bridge.module == "gwe_campaign" {
                        if !cfg.headless {app.campaign_fx.attach(&bridge.api);}
                        bridge.api.dialogs().bind_campaign_journal(&dialogs);
                    }
                    if let Ok(value)=bridge.api.eval("return gwe_campaign and gwe_campaign.task_labels") {
                        if let (Some(labels),Some(panel))=(value.as_str(),app.dialog_mut()) {
                            panel.set_task_labels(labels);
                        }
                    }
                }
                if let Some(profile) = cfg.dialog_profile.as_deref() {
                    let reasons = dialogs.available(&dialog_id, Some(profile));
                    let line = if reasons.is_empty() {
                        format!("dialog: '{dialog_id}' is offered to profile '{profile}'")
                    } else {
                        format!(
                            "dialog: '{dialog_id}' is NOT offered to profile '{profile}': {}",
                            reasons.join(", ")
                        )
                    };
                    println!("{line}");
                    log::info!("{line}");
                }
                if cfg.headless || dialog_id != live_dialog::ID {
                    match app.open_dialog(&dialog_id) {
                        Ok(()) => {
                            let line = format!(
                                "dialog: opened '{dialog_id}' (--dialog); panel shown in the UI pass",
                            );
                            println!("{line}");
                            log::info!("{line}");
                        }
                        Err(e) => {
                            let line = format!("dialog: cannot open '{dialog_id}': {e}");
                            println!("{line}");
                            log::warn!("{line}");
                        }
                    }
                }
                for line in app.load_report_lines() {
                    println!("  {line}");
                    log::info!("{line}");
                }
            }
        }
    }
    if let Some(ui) = ui_lua.as_mut().filter(|_| cfg.ui_hud) {
        ui.enable_hud();
        if let Some(hud) = ui.hud_mut() {
            hud.set_inventory_open(cfg.hud_inventory);
        }
    }
    if cfg.items_selftest {
        let ok = items_app::run_selftest(items_app.as_mut(), ui_lua.as_mut());
        let line = format!("items selftest: {}", if ok { "OK" } else { "FAILED" });
        println!("{line}");
        log::info!("{line}");
    }
    // ---- world saves (plan 44A): `--load` at start-up, console save/load/saves,
    // `--save` on exit (windowed / headless) ---------------------------------
    {
        // Plan 90 L2: component flags for the final `run-outcome:` line.
        let mut s = status.borrow_mut();
        s.player = player_state.is_some();
        s.sim = sim.is_some();
        s.lua = ui_lua.is_some();
    }
    let mut prop = assets.as_ref().and_then(|a| a.moving_prop.clone());
    if let Some(slot) = cfg.load.clone() {
        let mut targets = save_app::LoadTargets {
            props: prop.as_mut(),
            sim: sim.as_mut(),
            player: player_state.as_mut(),
            items: items_app.as_mut(),
            ui_lua: ui_lua.as_mut(),
            cull: None,
            cvars: &cvars,
        };
        match startup_step!(save_app::load_startup(&mut startup, &mut save_store, &slot, &mut targets)) {
            Ok(summary) => {
                log::info!(
                    "--load {slot}: restored ({} bytes, sim {}, player {}, items {}, {} lua hook(s), {} lua failure(s))",
                    summary.bytes,
                    summary.sim_restored,
                    summary.player_restored,
                    summary.items_restored,
                    summary.lua_hooks,
                    summary.lua_failures
                );
            }
            Err(e) => {
                eprintln!("error: --load {slot}: {e}");
                log::error!("--load {slot}: {e}");
                emit_run_outcome(
                    &requirements,
                    actual_level.as_deref(),
                    fallback_reason.as_deref(),
                    &status.borrow(),
                    RunOutcomeKind::Fatal,
                );
                std::process::exit(2);
            }
        }
    }
    // ---- in-game console + statistics overlay (plan 40 §2/§4) ------------
    let mut console = console_app::ConsoleApp::new(cvars.clone())
        .with_settings_path(cvars_app::settings_path(&cfg.root))
        .with_history_file(cvars_app::history_path(&cfg.root))
        .with_exec_root(&cfg.root)
        .with_max_log(cvars_app::CONSOLE_LOG_LINES);
    if cvars_app::lock(&cvars).get_bool("con_open").unwrap_or(false) {
        console.open();
    }
    let stats_summary = stats_app::shared_summary();
    // The console / overlay are drawn in the UI pass: windowed runs create
    // the overlay-only pass when they are requested without `--ui-lua` /
    // `--dialog` (interactive Backquote / F3 do the same lazily).
    let overlay_wanted = console.visible()
        || cfg.save_menu
        || cvars_app::overlay_mode_from_cvars(&cvars_app::lock(&cvars)).is_on();
    if !cfg.headless && overlay_wanted && ui_lua.is_none() {
        if !root_exists {
            println!("console: disabled (root '{}' does not exist)", cfg.root);
        } else {
            let (shared_items, shared_inventory, shared_actor) = match items_app.as_ref() {
                Some(app) => (app.shared_items(), app.shared_inventory(), app.shared_actor()),
                None => {
                    let inventory = gwe_lua_api::SharedInventory::empty();
                    let actor =
                        gwe_lua_api::SharedActor::new(Default::default(), inventory.clone());
                    (gwe_lua_api::SharedItems::empty(), inventory, actor)
                }
            };
            match ui_lua_app::LuaUiApp::load_overlay_only(
                &cfg.root,
                &cfg.ui_lang,
                shared_bindings.clone(),
                shared_items,
                shared_inventory,
                shared_actor,
                cvars.clone(),
            ) {
                Ok(mut app) => {
                    app.set_user_scale(cfg.lua_ui_scale);
                    for line in app.load_report_lines() {
                        println!("  {line}");
                        log::info!("{line}");
                    }
                    ui_lua = Some(app);
                }
                Err(e) => {
                    log::warn!("console/overlay: UI pass not started: {e}");
                    println!("console/overlay: UI pass not started ({e})");
                }
            }
        }
    }
    // `--save-menu` (44D): open the save / load menu panel in the windowed UI
    // pass (the overlay-only pass above was created for it when needed).
    if cfg.save_menu {
        if cfg.headless {
            println!("save-menu: disabled (headless run has no UI pass)");
        } else {
            let mut opened = false;
            if let Some(ui) = ui_lua.as_mut() {
                let note = format!("reading slots in {}", save_store.slot_manager().dir().display());
                ui.open_save_menu(&[], note.clone()).request_scan(true);
                let line = format!("save-menu: open ({note})");
                println!("{line}");
                log::info!("{line}");
                opened = true;
            }
            if !opened {
                log::warn!("save-menu: disabled (no UI pass; root '{}' missing or UI failed)", cfg.root);
                println!("save-menu: disabled (no UI pass)");
            }
        }
    }
    // ---- network session (wave 21C): `--host` / `--connect` ----------------
    // Started after the level load (the fingerprint hashes the loaded level's
    // files; `--test-scene` uses the constant test-scene identity) and before
    // `--exec`, so the console command `net` already sees the session.
    if cfg.net_connect.is_some() {
        if let Some(props) = prop.as_mut() {
            let installation = player_state.as_mut().and_then(|pl| pl.physics_world_mut(None))
                .ok_or_else(|| "missing client physics world".to_owned())
                .and_then(|world| props.install_network_colliders(world));
            if let Err(e) = installation {
                eprintln!("network props: {e}");
                std::process::exit(2);
            }
        }
    }
    let mut net_session: Option<net_app::NetSession> = None;
    if cfg.net_host || cfg.net_connect.is_some() {
        let loaded_level = assets.as_ref().map(|a| a.level_name.as_str());
        match start_net_session(&cfg, loaded_level) {
            Ok(session) => net_session = Some(session),
            Err(e) => {
                let line = format!("net: {e}");
                eprintln!("error: {line}");
                log::error!("{line}");
                std::process::exit(2);
            }
        }
    }
    // Wave 22B: player authority/prediction layer (needs a loaded level `level.cform`).
    if let Some(session) = net_session.as_mut() {
        match assets.as_deref() {
            Some(a) => {
                let pcfg = player::PlayerConfig::from_root(&cfg.root);
                let arena = level::cover_capture_profile(&a.level_name).ok().flatten();
                let configured = if let Some(profile) = arena.filter(|_| cfg.net_host) {
                    level::cover_capture::server(profile, pcfg, a)
                        .and_then(|players| session.install_server_players(players))
                } else {
                    session.configure_players(&cfg.root, &a.level_name, pcfg, a.focus, a.water.clone())
                };
                match configured {
                    Ok(()) => {
                        let line = format!(
                            "net: player layer enabled (level '{}', role {:?}, tick {} Hz, state {} Hz)",
                            a.level_name,
                            session.role(),
                            net_app::PLAYER_TICK_HZ,
                            net_app::PLAYER_STATE_HZ
                        );
                        println!("{line}");
                        log::info!("{line}");
                    }
                    Err(e) => {
                        log::warn!("net: player layer disabled: {e}");
                        println!("net: player layer disabled ({e})");
                    }
                }
            }
            None => {
                log::warn!("net: player layer disabled: no loaded level (players need level.cform)");
                println!("net: player layer disabled (no loaded level)");
            }
        }
    }
    // Wave 22C: Lua network bridge, authoritative items, demo item and intent script.
    if let Some(session) = net_session.as_mut() {
        if let Some(ui) = ui_lua.as_ref() {
            session.install_net_shared(ui.net_shared());
            log::info!("net: Lua gwe.net bridge installed");
        }
        if session.role() == net_app::NetRole::Host {
            if let Some(items) = items_app.as_ref() {
                session.configure_items(items);
            }
            if cfg.net_demo_item {
                let pos = player_state
                    .as_ref()
                    .map(|p| {
                        let pos = p.controller.player.position;
                        [pos.x + 1.0, pos.y, pos.z]
                    })
                    .unwrap_or([0.0, 0.0, 0.0]);
                session.add_demo_item("medkit", pos);
            }
        }
        if let Some(spec) = cfg.net_script.as_deref() {
            if let Err(e) = session.set_intent_script(spec) {
                log::error!("--net-script: {e}");
                eprintln!("error: --net-script: {e}");
                std::process::exit(2);
            }
        }
    }
    // ---- Domain registry sets (plan 45, API-2b) -------------------------
    // One hub with every registry set available to the application, built
    // once here: the frame path never touches it, `registry_list` /
    // `registry_owner` read the diagnostic view. The item registries come
    // from the already loaded item registry (no second read of the item
    // configs); the ALife set keeps its built-ins (the application loads no
    // `LevelDataset`).
    let registries = {
        let _z = gwe_profiler::zone!("registry_hub/build");
        let t = Instant::now();
        let items = match items_app.as_ref() {
            Some(app) => gwe_items::ItemRegistries::from_items(app.shared_items().registry()),
            None => gwe_items::ItemRegistries::empty(),
        };
        let app = registry_app::RegistryApp::startup(items);
        let line = format!(
            "{} | built in {:.2} ms",
            app.summary_line(),
            t.elapsed().as_secs_f64() * 1000.0
        );
        println!("{line}");
        log::info!("{line}");
        for issue in app.catalog().issues() {
            log::warn!("registries: {issue}");
        }
        app
    };
    // `--exec`: run the console lines now (after init, before the first
    // frame) and re-sync `cfg` so the effective cvar values reach the
    // renderer / game created by the run functions below.
    {
        let mut s = status.borrow_mut();
        s.player = player_state.is_some();
        s.sim = sim.is_some();
        s.lua = ui_lua.is_some();
    }
    let mut exec_quit = false;
    let mut exec_failure: Option<String> = None;
    if !cfg.exec.is_empty() {
        let mut camera_dummy = cfg.camera;
        for spec in &cfg.exec {
            let mut host = console_host::AppConsoleHost {
                props: prop.as_mut(),
                lua: ui_lua.as_mut(),
                camera: &mut camera_dummy,
                cvars: cvars.clone(),
                stats: stats_summary.clone(),
                echo: true,
                net: net_session.as_ref(),
                sim: sim.as_mut(),
                player: player_state.as_mut(),
                items: items_app.as_mut(),
                cull: None,
                weather_owner: None,
                save_renderer: None,
                save_store: Some(&mut save_store),
                registries: Some(&registries),
                mandatory_failure: None,
            };
            let line = format!("exec: {spec}");
            log::info!("{line}");
            match exec_step(console_host::run_exec(&mut console, &mut host, &cfg.root, spec)) {
                ExecStep::Next => {}
                ExecStep::QuitSave => {
                    exec_quit = true;
                    break;
                }
                ExecStep::Failed(error) => {
                    println!("error: --exec: {error}");
                    log::error!("--exec: {error}");
                    exec_failure = Some(error);
                    break;
                }
            }
        }
    }
    if let Some(failure) = exec_failure {
        // Strict start-up scenario (plans 67 V4, 70 S3): a mandatory load
        // failed, so the sequence stopped and the dependent exit `--save`
        // (`save_mandatory_and_wait`) is never performed. Writes already
        // accepted by earlier commands still finish.
        let line = format!(
            "--exec failed: the exit --save is not performed ({failure})"
        );
        println!("{line}");
        log::error!("{line}");
        let (_, pending) = save_store
            .flush_saves_bounded(std::time::Duration::from_millis(save_app::EXIT_FLUSH_TIMEOUT_MS));
        if !pending.is_empty() {
            log::warn!(
                "exit: pending background write(s) still open after the bounded wait: {}",
                pending.join(", ")
            );
        }
        emit_run_outcome(
            &requirements,
            actual_level.as_deref(),
            fallback_reason.as_deref(),
            &status.borrow(),
            RunOutcomeKind::Fatal,
        );
        std::process::exit(EXEC_FAILED_EXIT_CODE);
    }
    // Fix the renderer baseline once, after all startup scripts, load and
    // console commands, including runs with no --load or --exec.
    cvars_app::sync_first_frame(&mut cfg, startup_cvars, &cvars_app::lock(&cvars));
    // Resolve capability once, independently of the live mode. Both directions
    // must work without replacing the renderer, world or player.
    cfg.optic_targets = cfg.play && !use_demo_views(&cfg)
        && display.viewmodel.as_mut().is_some_and(|v| v.init_pip());
    if cfg.charged_jump && net_session.is_none() {
        if let Some(pl) = player_state.as_mut() {
            pl.controller.enable_charged_jump();
            log::info!("player: charged jump enabled");
        }
    }
    let result = if exec_quit {
        if let Some(slot) = cfg.save.as_deref() {
            let inputs = save_app::SaveInputs {
                renderer: None,
                props: prop.as_ref(),
                sim: sim.as_ref(),
                player: player_state.as_ref(),
                items: items_app.as_ref(),
                ui_lua: ui_lua.as_ref(),
                cvars: &cvars,
            };
            // Exit save: the write is queued like every other save, then waited
            // for (`--exec "... quit"` must leave a complete slot file) and
            // every other pending background write is flushed.
            match save_app::save_mandatory_and_wait(&mut save_store, slot, &inputs) {
                Ok(report) => {
                    let line = format!(
                        "save: slot '{}' -> {} ({} bytes, {:.2} ms build, {:.2} ms encode, {:.2} ms queue wait, {:.2} ms write, tick {}, level '{}', {} section(s))",
                        report.slot,
                        report.path.display(),
                        report.bytes,
                        report.build_ms,
                        report.encode_ms,
                        report.queue_wait_ms,
                        report.save_ms,
                        report.metadata.tick,
                        report.metadata.level,
                        report.sections.len()
                    );
                    println!("{line}");
                    log::info!("{line}");
                    Ok(())
                }
                Err(e) => Err(format!("--save {slot}: {e}")),
            }
        } else {
            Ok(())
        }
    } else if cfg.headless {
        drop(console);
        run_headless(
            &cfg,
            transitions,
            assets,
            prop,
            display,
            weapon,
            sim,
            player_state,
            ui_lua,
            net_session,
            cvars.clone(),
            items_app,
            &mut save_store,
            &status,
        )
    } else {
        run_windowed(
            startup,
            &cfg,
            transitions,
            assets,
            prop,
            display,
            weapon,
            sim,
            player_state,
            ui_lua,
            shared_bindings,
            items_app,
            console,
            cvars.clone(),
            stats_summary,
            net_session,
            save_store,
            registries,
            status.clone(),
        )
    };
    // Plan 90 L2: final machine-readable outcome line of this run (also for
    // an error, a cancelled start or a fallback to the diagnostic scene).
    {
        let final_status = status.borrow().clone();
        let outcome_kind = final_run_outcome(
            result.is_err(),
            fallback_reason.is_some(),
            final_status.exit_reason,
        );
        emit_run_outcome(
            &requirements,
            final_status.travel_level.as_deref().or(actual_level.as_deref()),
            fallback_reason.as_deref(),
            &final_status,
            outcome_kind,
        );
    }
    cpu_pools::report_ecs();
    // Clean exit: persist the cvars changed at runtime (`save` command values
    // also land here; CLI-pinned values alone never write the archive).
    if !cfg.headless {
        if let Some(line) = cvars_app::save_on_exit(&cvars, &cfg.root) {
            println!("{line}");
            log::info!("{line}");
        }
    }
    // Profiling report: only when metrics are collected (`--profile
    // metrics|all`); `off`/`tracy` print nothing and write no JSON.
    if cfg.profile.collects_metrics() {
        report_metrics(cfg.metrics_out.as_deref());
    }
    if let Err(e) = result {
        eprintln!("fatal: {e}");
        std::process::exit(1);
    }
}

// Decode owned assets while the existing loading window still processes
// events. Only copy the weapon's visual identifiers and the read-only
// registry handle. No mutable game state crosses this handoff.
#[inline(never)]
#[allow(clippy::too_many_arguments)]
fn load_display(
    cfg: &Config,
    weapon_section: Option<&str>,
    weapon_model: Option<&str>,
    items: Option<&gwe_lua_api::SharedItems>,
    has_sim: bool,
    has_player: bool,
    root_exists: bool,
    cancel: &startup::Cancel,
) -> Result<Box<DisplayAssets>, String> {
    cancel.check()?;
    // HUD profiles / hand slots (`--hud-suit` / `--hud-profile`, `--hud-item`,
    // `--hud-item-left`, plan 48 wave 2C-2; plan 48 §7 п.1): the `gwe-items::hud`
    // registries are parsed once from the game configs here (tolerant: a
    // missing root or a parse panic is logged and degrades to the built-in rig
    // constants) and turned into the right / left slot profiles (hands profile
    // of the actor / outfit section, `hud = <section>` link,
    // `hud_item_measures` + `_16x9`, `hud_fov`, `ancor_N`). Explicit
    // `--hud-suit` / `--hud-item*` flags keep the previous behaviour; with
    // `--viewmodel` and no HUD flag the hands profile of the player is
    // auto-attached from `[actor] player_hud_section` (`actor_hud` in the
    // stock configs), resolved through the same `HudSlotRegistry` path as
    // `--hud-suit <section>` and reported with an explicit `viewmodel:` line.
    // An active weapon supplies the right item when no right model or HUD
    // item was requested. The actor config supplies the default suit.
    // An empty slot does not load a separate hands mesh.
    let hud_root = std::path::Path::new(&cfg.root);
    let automatic_weapon = weapon_section.is_some() && cfg.viewmodel.is_none() && cfg.hud_item.is_none();
    let right_hud_item = if automatic_weapon {
        cfg.weapon.as_deref()
    } else {
        cfg.hud_item.as_deref()
    };
    let actor_suit = if automatic_weapon && cfg.hud_suit.is_none() {
        viewmodel_app::actor_hud_section(hud_root)
    } else {
        None
    };
    let hud_selection = viewmodel_app::resolve_hud_selection(
        hud_root,
        cfg.viewmodel.as_deref(),
        cfg.hud_suit.as_deref().or(actor_suit.as_deref()),
        right_hud_item,
        cfg.hud_item_left.as_deref(),
    );
    if let Some(line) = hud_selection.auto_log.as_deref() {
        println!("{line}");
        log::info!("{line}");
    }
    let hud_profiles: Option<viewmodel_app::HudProfiles> = if hud_selection.enabled {
        let request = viewmodel_app::HudProfileRequest {
            suit: hud_selection.suit.as_deref(),
            right_item: right_hud_item,
            left_item: cfg.hud_item_left.as_deref(),
        };
        let profiles = viewmodel_app::HudProfiles::from_configs_with_screen_mode(
            hud_root,
            &request,
            viewmodel_app::widescreen_hud(cfg.width, cfg.height),
        );
        for line in &profiles.report {
            println!("  {line}");
            log::info!("{line}");
        }
        Some(profiles)
    } else {
        None
    };
    // `--viewmodel` wins; else the `--hud-item` HUD profile visual; else the
    // `--weapon` item visual (sibling `_hud.ogf` preferred when installed).
    let right_model = cfg
        .viewmodel
        .clone()
        .or_else(|| {
            right_hud_item?;
            hud_profiles.as_ref()?.right_visual().map(str::to_owned)
        })
        .or_else(|| weapon_model.map(str::to_owned));
    let left_model = cfg
        .viewmodel_left
        .clone()
        .or_else(|| {
            cfg.hud_item_left.as_ref()?;
            hud_profiles.as_ref()?.left_visual().map(str::to_owned)
        });
    let right_rig_local = hud_profiles
        .as_ref()
        .map(|p| p.rig_local(gwe_items::hud::HudSlot::Right));
    let right_has_measures = hud_profiles
        .as_ref()
        .and_then(|profiles| profiles.right.as_ref())
        .is_some_and(|profile| profile.has_measures());
    let left_profile = hud_profiles.as_ref().and_then(|p| p.left.clone());
    let (grip, left_grip) = hud_profiles.map_or((None, None), |profiles| {
        let left = profiles.left_grip.filter(|left| {
            left_model.as_deref().is_some_and(|model| model.eq_ignore_ascii_case(&left.weapon_visual))
                && profiles.grip.as_ref().is_some_and(|right| {
                    right.anchor != left.anchor
                        && right.hands_visual.eq_ignore_ascii_case(&left.hands_visual)
                })
        });
        let right = profiles.grip.filter(|_| left_model.is_none() || left.is_some());
        (right, left)
    });
    // HUD weapon viewmodel (`--viewmodel` or the `--hud-item` visual, plan 48
    // wave 2B / 2C-2): the model is decoded once on the CPU here and uploaded
    // to `HudLayer::Weapon` when the renderer exists (`attach_viewmodel` in
    // both render loops). Without a model `from_cli` returns `None` before any
    // asset access (zero cost, no HUD API calls); a load failure is logged and
    // keeps the app running. `--laser` (plan 48 §4.1): `LaserConfig` defaults
    // (`gwe-items`) + the `--laser-color` / `--laser-range` overrides; the
    // `dot` bone mesh is stripped at load and `ViewModelApp::update_laser`
    // casts the ray.
    let laser_config: Option<gwe_items::hud::LaserConfig> = if cfg.laser {
        let mut laser = gwe_items::hud::LaserConfig::dot("gwe_app_laser");
        if let Some(color) = cfg.laser_color {
            laser.color = color;
        }
        if let Some(range) = cfg.laser_range {
            laser.range = range;
        }
        Some(laser)
    } else {
        None
    };
    cancel.check()?;
    let load_right = |model| viewmodel_app::ViewModelApp::from_cli_with_laser(
        &cfg.root, model, cfg.viewmodel_aim, laser_config.clone(),
    );
    let right = load_right(right_model.as_deref()).or_else(|error| {
        let fallback = weapon_model;
        if automatic_weapon && fallback.is_some() && fallback != right_model.as_deref() {
            log::warn!("viewmodel: {error}; trying the weapon's fallback visual");
            load_right(fallback)
        } else {
            Err(error)
        }
    });
    let mut viewmodel: Option<viewmodel_app::ViewModelApp> = match right {
        Ok(v) => v,
        Err(e) => {
            log::warn!("viewmodel disabled: {e}");
            println!("viewmodel: disabled ({e})");
            None
        }
    };
    if let (Some(vm), Some(local)) = (viewmodel.as_mut(), right_rig_local) {
        if !vm.set_rig_local(local) {
            log::warn!("viewmodel: non-finite right HUD rig transform ignored");
        }
    }
    cancel.check()?;
    if let (Some(vm), Some(grip)) = (viewmodel.as_mut(), grip) {
        vm.configure_grip(&cfg.root, &grip);
    }
    if let (Some(vm), Some(shared)) = (viewmodel.as_mut(), items) {
        let section = right_hud_item.or(weapon_section);
        if let Some(item) = section.and_then(|section| shared.registry().get(section)) {
            if item.kind == gwe_items::ItemKind::Weapon
                && !["WP_KNIFE", "WP_BINOC"].iter().any(|class| item.class.eq_ignore_ascii_case(class))
            {
                vm.enable_near_wall_pose(right_has_measures);
                if cfg.play && !use_demo_views(cfg) {
                    vm.configure_optic(&cfg.root, shared.registry(), &item.section, cfg.weapon_scope.as_deref(), cfg.weapon_laser.as_deref());
                }
            }
        }
    }
    if let Some(vm) = viewmodel.as_ref() {
        for line in vm.report_lines() {
            println!("  {line}");
            log::info!("{line}");
        }
        println!(
            "viewmodel: '{}' configured ({} bones, forced aim {}, laser {}, HUD profile {})",
            vm.model_path(),
            vm.stats().bones,
            if cfg.viewmodel_aim { "on" } else { "off" },
            if cfg.laser { "on" } else { "off" },
            if right_rig_local.is_some() { "on" } else { "off" }
        );
    }
    // Left hand / offhand (`--viewmodel-left` or the `--hud-item-left` visual,
    // plan 48 wave 2C-2): a second independent model in `HudLayer::Offhand`
    // (shared `ViewModelModel` loader, no aim solver, no laser). Without a
    // left model `from_cli` returns `None` before any asset access (zero cost).
    cancel.check()?;
    let offhand: Option<viewmodel_app::OffhandApp> = match viewmodel_app::OffhandApp::from_cli(
        &cfg.root,
        left_model.as_deref(),
        left_profile,
    ) {
        Ok(o) => o,
        Err(e) => {
            log::warn!("offhand disabled: {e}");
            println!("offhand: disabled ({e})");
            None
        }
    };
    if let (Some(vm), Some(left), Some(_)) = (viewmodel.as_mut(), left_grip.as_ref(), offhand.as_ref()) {
        vm.configure_left_grip(&cfg.root, left);
    }
    if let Some(oh) = offhand.as_ref() {
        for line in oh.report_lines() {
            println!("  {line}");
            log::info!("{line}");
        }
        let stats = oh.stats();
        println!(
            "offhand: '{}' configured ({} bones, {}, anchor '{}' {}, HUD profile {})",
            oh.model_path(),
            stats.bones,
            stats.kind.as_str(),
            stats.anchor_bone,
            if stats.anchor_found { "found" } else { "fallback" },
            if stats.profile_applied { "on" } else { "off" }
        );
    }
    // First-person body rig (`--body-rig`, plan 48 wave 2C): the model is
    // resolved from the game configs (`--body-visual` override, else `[actor]
    // visual`) and decoded once on the CPU here, then uploaded to
    // `HudLayer::Body` when the renderer exists (`attach_body` in both render
    // loops). Without the flag `from_cli` returns `None` before any asset
    // access (zero cost, no HUD API calls); a load failure is logged and keeps
    // the app running without the body.
    cancel.check()?;
    let body: Option<body_app::BodyApp> = match body_app::BodyApp::from_cli(
        &cfg.root,
        cfg.body_rig,
        cfg.body_visual.as_deref(),
        cfg.body_mask,
        cfg.body_shadow,
        cfg.body_cut_caps,
    ) {
        Ok(b) => b,
        Err(e) => {
            log::warn!("body rig disabled: {e}");
            println!("body rig: disabled ({e})");
            None
        }
    };
    if let Some(b) = body.as_ref() {
        for line in b.report_lines() {
            println!("  {line}");
            log::info!("{line}");
        }
        let stats = b.stats();
        let mask = b.mask_stats();
        println!(
            "body rig: '{}' configured from {} (mask '{}' [{}], {} / {} triangles, {} / {} vertices, {} bones, shadow caster {})",
            b.model_path(),
            b.model_source(),
            b.mask_preset().name(),
            mask.visible_bones.join(", "),
            stats.triangles,
            stats.source_triangles,
            stats.vertices,
            stats.source_vertices,
            stats.bones,
            if stats.cast_shadow { "on" } else { "off" }
        );
    }
    // Animated skinned NPCs: the model/skeleton/clips are decoded once on the
    // CPU here and uploaded to the renderer on attach. With an active world
    // simulation the rendered NPCs are the simulation agents (`--sim-render`),
    // so the decorative `--npcs` ring is skipped.
    cancel.check()?;
    let mut npcs: Option<npc::NpcSystem> = None;
    let mut sim_view: Option<sim_view::SimNpcView> = None;
    if has_sim || cfg.net_connect.is_some() {
        if cfg.npcs > 0 {
            println!(
                "npcs: decorative ring disabled (--sim renders simulation agents; --npcs {})",
                cfg.npcs
            );
        }
        if cfg.sim_render > 0 && root_exists {
            let _z = gwe_profiler::zone!("assets/load_npcs");
            let t = Instant::now();
            match sim_view::SimNpcView::load_equipped(&cfg.root, cfg.sim_render, world_view::equipment_enabled(cfg.travel_alife || cfg.net_connect.is_some())) {
                Ok(mut v) => {
                    cancel.check()?;
                    v.model.load_outfits(cfg, cancel)?;
                    if cfg.npc_face_material {
                        v.model.prepare_face(&cfg.root);
                    }
                    for line in v.report() {
                        println!("  {line}");
                        log::info!("{line}");
                    }
                    println!(
                        "sim npcs: up to {} agents rendered | model load {:.1} ms (CPU)",
                        cfg.sim_render,
                        t.elapsed().as_secs_f64() * 1000.0
                    );
                    sim_view = Some(v);
                }
                Err(e) => {
                    log::warn!("sim npcs requested ({}), model not loaded: {e}", cfg.sim_render);
                    println!("sim npcs: disabled ({e})");
                }
            }
        }
    } else if cfg.npcs == 0 {
        println!("npcs: disabled (--npcs 0)");
    } else if !root_exists {
        println!("npcs: disabled (root '{}' does not exist)", cfg.root);
    } else {
        let _z = gwe_profiler::zone!("assets/load_npcs");
        let t = Instant::now();
        match npc::NpcSystem::load(&cfg.root, cfg.npcs as usize) {
            Ok(mut sys) => {
                cancel.check()?;
                sys.model.load_outfits(cfg, cancel)?;
                for line in sys.report() {
                    println!("  {line}");
                    log::info!("{line}");
                }
                println!(
                    "npcs: {} actors configured | model load {:.1} ms (CPU)",
                    cfg.npcs,
                    t.elapsed().as_secs_f64() * 1000.0
                );
                // `--play` without `--sim`: the decorative ring follows the
                // first-person player camera; a free / orbit camera keeps the
                // attach ring.
                sys.set_player_camera(has_player);
                npcs = Some(sys);
            }
            Err(e) => {
                log::warn!("npcs requested ({}), model not loaded: {e}", cfg.npcs);
                println!("npcs: disabled ({e})");
            }
        }
    }
    // GlobalWar UI screen (`--ui`): resources, layout, draw list and DDS
    // textures are built once on the CPU here; the renderer uploads them on
    // attach (and rebuilds on a primary size change).
    cancel.check()?;
    let mut ui: Option<ui_app::UiScreen> = None;
    if let Some(screen) = cfg.ui.as_deref() {
        let _z = gwe_profiler::zone!("assets/load_ui");
        let t = Instant::now();
        if !root_exists {
            println!("ui: disabled (root '{}' does not exist)", cfg.root);
        } else {
            match ui_app::UiScreen::load(
                &cfg.root, screen, &cfg.ui_lang, cfg.width, cfg.height, cancel,
            ) {
                Ok(u) => {
                    println!(
                        "ui: screen '{}' (lang {}) built at {}x{} in {:.1} ms (CPU)",
                        u.screen_name(),
                        cfg.ui_lang,
                        cfg.width,
                        cfg.height,
                        t.elapsed().as_secs_f64() * 1000.0
                    );
                    for line in u.report_lines() {
                        println!("  {line}");
                        log::info!("{line}");
                    }
                    ui = Some(u);
                }
                Err(e) => {
                    log::warn!("ui requested ({screen}), screen not loaded: {e}");
                    println!("ui: disabled ({e})");
                }
            }
        }
    }
    cancel.check()?;
    Ok(Box::new(DisplayAssets {
        npcs, sim_view, viewmodel, offhand, body, ui, details: None,
    }))
}

/// Writes the JSON metrics dump (when requested) and prints the CPU/GPU table.
fn report_metrics(metrics_out: Option<&str>) {
    if let Some(path) = metrics_out {
        match gwe_profiler::write_json(path) {
            Ok(()) => {
                let size = std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
                println!("metrics: wrote {path} ({size} bytes)");
                log::info!("metrics written to {path} ({size} bytes)");
            }
            Err(e) => {
                log::error!("metrics write failed ({path}): {e}");
                eprintln!("metrics write failed ({path}): {e}");
            }
        }
    }
    gwe_profiler::print_table();
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hud_framing_flags_and_console_ranges() {
        let cfg = parse(&["--hud-fov", "57", "--hud-offset-z", "-0.07"]).unwrap();
        assert!(cfg.cvars.contains(&"hud_fov=57".to_string()));
        assert!(cfg.cvars.contains(&"hud_offset_z=-0.07".to_string()));
        assert!(parse(&["--hud-fov", "NaN"]).is_err());
        assert!(parse(&["--hud-offset-z", "-1"]).is_err());
        let registry = cvars_app::new_registry();
        let mut reg = cvars_app::lock(&registry);
        assert_eq!(reg.get_f32("hud_fov"), Some(52.0));
        assert!(reg.set("hud_offset_z", "0.12").is_ok());
        assert!(reg.set("hud_fov", "111").is_err());
    }

    fn parse(args: &[&str]) -> Result<Config, String> {
        parse_args_from(args.iter().map(|s| s.to_string()), None)
    }

    fn parse_env(args: &[&str], env: Option<&str>) -> Result<Config, String> {
        parse_args_from(args.iter().map(|s| s.to_string()), env.map(str::to_string))
    }

    #[test]
    fn travel_is_host_led_and_routes_require_headless() {
        assert!(parse(&["--level-transitions"]).is_err());
        assert!(parse(&["--play", "--level-transitions", "--host"]).is_ok());
        assert!(parse(&["--play","--headless","--connect","127.0.0.1:29934","--travel-route","labx8"]).is_err());
        assert!(parse(&["--play", "--travel-route", "labx8"]).is_err());
        let cfg = parse(&["--play", "--headless", "--travel-route", "labx8,pripyat"]).unwrap();
        assert_eq!(cfg.travel_route, ["labx8", "pripyat"]);
        assert!(cfg.level_transitions);
        assert_eq!(cfg.npcs, 0);
    }

    #[test]
    fn travel_interactive_physics_requires_authoritative_simulation() {
        let args = ["--play", "--level-transitions", "--moving-prop", "interactive"];
        assert!(parse(&args).is_err());
        assert!(parse(&[&args[..], &["--sim"]].concat()).is_ok());
        assert!(parse(&[&args[..], &["--sim", "--host"]].concat()).is_ok());
        assert!(parse(&[&args[..], &["--host"]].concat()).is_err());
        assert!(parse(&[&args[..], &["--connect", "127.0.0.1:5445"]].concat()).is_ok());
    }

    #[test]
    fn camera_profiles_are_opt_in_and_explicit_strengths_win_in_any_order() {
        use camera_motion::Strength;
        let motion = |args: &[&str]| parse(args).unwrap().camera_motion;
        assert_eq!(motion(&[]), None);
        assert_eq!(motion(&["--camera-motion"]), Some(Strength::FULL));
        assert_eq!(motion(&["--camera-minimal"]), Some(Strength::MINIMAL));
        let tuned = Some(Strength { bob: 0.5, roll: 0., landing: 0.25 });
        assert_eq!(motion(&["--camera-bob", "0.5", "--camera-minimal", "--camera-motion"]), tuned);
        assert_eq!(motion(&["--camera-motion", "--camera-minimal", "--camera-bob", "0.5"]), tuned);
        assert_eq!(motion(&[
            "--camera-minimal", "--camera-bob", "1", "--camera-roll", "1", "--camera-landing", "1",
        ]), Some(Strength::FULL));
        assert_eq!(motion(&[
            "--camera-motion", "--camera-bob", "0", "--camera-roll", "0", "--camera-landing", "0",
        ]), None);
        for flag in ["--camera-bob", "--camera-roll", "--camera-landing"] {
            assert!(parse(&[flag, "0.5"]).is_err());
            assert!(parse(&["--camera-motion", flag]).is_err());
            for bad in ["-0.01", "1.01", "NaN", "inf", "bad"] {
                assert!(parse(&["--camera-motion", flag, bad]).is_err());
            }
        }
    }

    #[test]
    fn cancelled_display_rejects_fallback_and_an_independent_retry_can_start() {
        let cfg = parse(&["--headless", "--npcs", "0", "--ui", "missing"]).unwrap();
        let mut loader = startup::Startup::open(&cfg).unwrap();
        let mut run = |stop| {
            let cfg = cfg.clone();
            loader.run("models", move |cancel| {
                if stop {
                    cancel.cancel();
                }
                load_display(&cfg, None, None, None, false, false, false, &cancel)
            }).and_then(Option::transpose)
        };
        assert_eq!(run(true).err().as_deref(), Some("load cancelled"));
        let display = run(false).unwrap().unwrap();
        assert!(display.ui.is_none() && display.npcs.is_none() && display.details.is_none());
    }

    #[test]
    fn viewmodel_flags_parse_and_validate_paths() {
        let cfg = parse(&[]).expect("defaults");
        assert!(cfg.viewmodel.is_none(), "viewmodel is off by default");
        assert!(!cfg.viewmodel_aim);
        let cfg = parse(&[
            "--viewmodel",
            r"dynamics\weapons\wpn_9a91\wpn_9a91.ogf",
            "--viewmodel-aim",
        ])
        .expect("viewmodel flags");
        assert_eq!(
            cfg.viewmodel.as_deref(),
            Some("dynamics/weapons/wpn_9a91/wpn_9a91.ogf")
        );
        assert!(cfg.viewmodel_aim);
        // Negative paths: missing value, bad path, aim without a model.
        assert!(parse(&["--viewmodel"]).is_err());
        assert!(parse(&["--viewmodel", ""]).is_err());
        assert!(parse(&["--viewmodel", "../evil.ogf"]).is_err());
        assert!(parse(&["--viewmodel", "/abs/wpn.ogf"]).is_err());
        assert!(parse(&["--viewmodel", r"C:\wpn.ogf"]).is_err());
        assert!(parse(&["--viewmodel", "dynamics/weapons/wpn.txt"]).is_err());
        assert!(parse(&["--viewmodel-aim"]).is_err());
        let err = parse(&["--viewmodel-aim"]).unwrap_err();
        assert!(err.contains("--viewmodel-aim requires --viewmodel"), "{err}");
    }

    #[test]
    fn weapon_flags_parse_and_validate() {
        let cfg = parse(&[]).expect("defaults");
        assert!(cfg.weapon.is_none(), "weapon is off by default");
        assert_eq!(cfg.weapon_auto, 0);
        assert!(parse(&["--weapon-camera-ray"]).is_err());
        assert!(parse(&[
            "--headless", "--play", "--camera", "1,2,3,0,0", "--weapon", "wpn_ak74_n",
            "--weapon-auto", "100", "--weapon-camera-ray",
        ]).unwrap().weapon_camera_ray);
        let cfg = parse(&["--weapon", "wpn_ak74_n", "--weapon-auto", "30"]).expect("weapon flags");
        assert_eq!(cfg.weapon.as_deref(), Some("wpn_ak74_n"));
        assert_eq!(cfg.weapon_auto, 30);
        // `--weapon` supplies the HUD model for `--viewmodel-aim` / `--laser`.
        let cfg = parse(&["--weapon", "wpn_ak74_n", "--viewmodel-aim", "--laser"])
            .expect("weapon viewmodel flags");
        assert!(cfg.viewmodel_aim && cfg.laser);
        // Syntax errors fail fast at parse time (the registry check is in main).
        assert!(parse(&["--weapon"]).is_err());
        assert!(parse(&["--weapon", ""]).is_err());
        assert!(parse(&["--weapon", "bad section"]).is_err());
        let scope = ["--play", "--weapon", "wpn_ak74_n", "--weapon-scope", "1p29"];
        assert_eq!(parse(&scope).unwrap().weapon_scope.as_deref(), Some("1p29"));
        let both = parse(&[
            "--play", "--weapon", "wpn_m4_ru556", "--weapon-laser", "lsa_1",
            "--laser", "--weapon-scope", "acog",
        ]).unwrap();
        assert_eq!(both.weapon_scope.as_deref(), Some("acog"));
        assert_eq!(both.weapon_laser.as_deref(), Some("lsa_1"));
        assert!(both.laser);
        assert!(parse(&["--weapon-laser", "lsa_1"]).is_err());
        assert!(parse(&["--weapon-suppressor", "wpn_sil_atg"]).is_err());
        assert_eq!(
            parse(&["--weapon", "wpn_ak74_n", "--weapon-suppressor", "wpn_sil_atg"])
                .unwrap().weapon_suppressor.as_deref(),
            Some("wpn_sil_atg"),
        );
        assert!(parse(&["--play", "--weapon", "wpn_m4_ru556", "--weapon-laser", "../bad"]).is_err());
        assert!(parse(&scope[1..]).is_err());
        assert!(parse(&scope[3..]).is_err());
        for extra in [&["--demo-views"][..], &["--hud-item", "wpn_mp153"], &["--weapon-scope", "../bad"]] {
            assert!(parse(&[&scope[..], extra].concat()).is_err());
        }
        assert!(parse(&["--weapon-auto", "30"]).is_err());
        assert!(parse(&["--weapon", "wpn_ak74_n", "--weapon-auto", "abc"]).is_err());
    }

    #[test]
    fn laser_flags_parse_and_validate() {
        // Default: off, zero cost (no colour / range overrides).
        let cfg = parse(&[]).expect("defaults");
        assert!(!cfg.laser, "laser is off by default");
        assert!(cfg.laser_color.is_none());
        assert!(cfg.laser_range.is_none());
        // Full laser flag set.
        let cfg = parse(&[
            "--viewmodel",
            "dynamics/weapons/wpn_bas/wpn_ak74u_isg/wpn_ak74u_isg_aimpoint_hud.ogf",
            "--laser",
            "--laser-color",
            "#ff2010",
            "--laser-range",
            "75",
        ])
        .expect("laser flags");
        assert!(cfg.laser);
        assert_eq!(
            cfg.laser_color.unwrap(),
            [1.0, 32.0 / 255.0, 16.0 / 255.0]
        );
        assert_eq!(cfg.laser_range, Some(75.0));
        // Bare `--laser` with a model uses the LaserConfig defaults.
        let cfg = parse(&["--viewmodel", "dynamics/weapons/wpn_9a91/wpn_9a91.ogf", "--laser"])
            .expect("bare --laser");
        assert!(cfg.laser);
        assert!(cfg.laser_color.is_none());
        assert!(cfg.laser_range.is_none());
        // Negative paths: `--laser` requires `--viewmodel`; overrides require
        // `--laser`; missing values and invalid colour / range are rejected.
        let err = parse(&["--laser"]).unwrap_err();
        assert!(err.contains("--laser requires --viewmodel"), "{err}");
        let err = parse(&[
            "--viewmodel",
            "dynamics/weapons/wpn_9a91/wpn_9a91.ogf",
            "--laser-color",
            "ff0000",
        ])
        .unwrap_err();
        assert!(err.contains("--laser-color requires --laser"), "{err}");
        let err = parse(&[
            "--viewmodel",
            "dynamics/weapons/wpn_9a91/wpn_9a91.ogf",
            "--laser-range",
            "10",
        ])
        .unwrap_err();
        assert!(err.contains("--laser-range requires --laser"), "{err}");
        assert!(parse(&["--viewmodel", "a/b.ogf", "--laser", "--laser-color"]).is_err());
        assert!(parse(&["--viewmodel", "a/b.ogf", "--laser", "--laser-range"]).is_err());
        assert!(parse(&[
            "--viewmodel",
            "a/b.ogf",
            "--laser",
            "--laser-color",
            "nope"
        ])
        .is_err());
        assert!(parse(&[
            "--viewmodel",
            "a/b.ogf",
            "--laser",
            "--laser-color",
            "ff00"
        ])
        .is_err());
        assert!(parse(&["--viewmodel", "a/b.ogf", "--laser", "--laser-range", "0"]).is_err());
        assert!(parse(&["--viewmodel", "a/b.ogf", "--laser", "--laser-range", "-5"]).is_err());
        assert!(parse(&["--viewmodel", "a/b.ogf", "--laser", "--laser-range", "20001"]).is_err());
        assert!(parse(&["--viewmodel", "a/b.ogf", "--laser", "--laser-range", "nan"]).is_err());
    }

    #[test]
    fn viewmodel_left_and_hud_profile_flags_parse_and_validate() {
        // Default: all off (zero cost, no config parsing, no offhand model).
        let cfg = parse(&[]).expect("defaults");
        assert!(cfg.viewmodel_left.is_none());
        assert!(cfg.hud_suit.is_none());
        assert!(cfg.hud_item.is_none());
        assert!(cfg.hud_item_left.is_none());
        // The offhand flag is valid on its own (no `--viewmodel` required).
        let cfg = parse(&["--viewmodel-left", r"dynamics\weapons\wpn_9a91\wpn_9a91.ogf"])
            .expect("viewmodel-left alone");
        assert_eq!(
            cfg.viewmodel_left.as_deref(),
            Some("dynamics/weapons/wpn_9a91/wpn_9a91.ogf")
        );
        assert!(cfg.viewmodel.is_none());
        // Full set: right + left models and all three HUD profile flags.
        let cfg = parse(&[
            "--viewmodel",
            "dynamics/weapons/wpn_bas/wpn_ak74u_isg/wpn_ak74u_isg_aimpoint_hud.ogf",
            "--viewmodel-left",
            "dynamics/weapons/wpn_9a91/wpn_9a91.ogf",
            "--hud-suit",
            "outfit_novice_base",
            "--hud-item",
            "wpn_ak74u_isg",
            "--hud-item-left",
            "wpn_eft_9a91",
        ])
        .expect("full hands flags");
        assert_eq!(cfg.hud_suit.as_deref(), Some("outfit_novice_base"));
        assert_eq!(cfg.hud_item.as_deref(), Some("wpn_ak74u_isg"));
        assert_eq!(cfg.hud_item_left.as_deref(), Some("wpn_eft_9a91"));
        assert!(cfg.viewmodel_left.is_some());
        // `--hud-profile` is an alias of `--hud-suit`.
        let cfg = parse(&[
            "--viewmodel-left",
            "a/b.ogf",
            "--hud-profile",
            "actor_hud_05",
        ])
        .expect("hud-profile alias");
        assert_eq!(cfg.hud_suit.as_deref(), Some("actor_hud_05"));
        // The right model may come from `--hud-item` alone: aim / laser are
        // accepted with it instead of `--viewmodel`.
        let cfg = parse(&["--hud-item", "wpn_groza", "--viewmodel-aim", "--laser"])
            .expect("hud-item as right model");
        assert!(cfg.viewmodel_aim);
        assert!(cfg.laser);
        // Negative paths.
        assert!(parse(&["--viewmodel-left"]).is_err());
        assert!(parse(&["--viewmodel-left", ""]).is_err());
        assert!(parse(&["--viewmodel-left", "../evil.ogf"]).is_err());
        assert!(parse(&["--viewmodel-left", r"C:\wpn.ogf"]).is_err());
        assert!(parse(&["--viewmodel-left", "dynamics/weapons/wpn.txt"]).is_err());
        assert!(parse(&["--hud-suit"]).is_err());
        assert!(parse(&["--hud-suit", "a b", "--viewmodel-left", "a/b.ogf"]).is_err());
        assert!(parse(&["--hud-suit", "a/b", "--viewmodel-left", "a/b.ogf"]).is_err());
        assert!(parse(&["--hud-item"]).is_err());
        assert!(parse(&["--hud-item", ""]).is_err());
        assert!(parse(&["--hud-item", "wpn bad"]).is_err());
        assert!(parse(&["--hud-item-left"]).is_err());
        assert!(parse(&["--hud-item-left", "wpn\\bad"]).is_err());
        assert!(parse(&["--weapon", "wpn_ak74_n", "--hud-suit", "actor_hud_05"]).is_ok());
        let err = parse(&["--hud-suit", "actor_hud_05"]).unwrap_err();
        assert!(err.contains("--hud-suit requires"), "{err}");
        // The existing aim / laser requirements keep their message when no
        // right model source is given at all.
        let err = parse(&["--viewmodel-aim"]).unwrap_err();
        assert!(err.contains("--viewmodel-aim requires --viewmodel"), "{err}");
        let err = parse(&["--laser"]).unwrap_err();
        assert!(err.contains("--laser requires --viewmodel"), "{err}");
    }

    /// Plan 48 §7 п.1: CLI flags -> HUD profile selection without a window,
    /// a GPU or a real game install (synthetic `actor.ltx` fixture).
    #[test]
    fn viewmodel_auto_attaches_hands_profile_from_actor_ltx() {
        let dir = std::env::temp_dir().join(format!("gwe-vm-hud-auto-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let creatures = dir.join("gamedata/configs/creatures");
        std::fs::create_dir_all(&creatures).expect("create fixture dir");
        std::fs::write(
            creatures.join("actor.ltx"),
            "[actor]\nplayer_hud_section = actor_hud\n",
        )
        .expect("write actor.ltx");
        let root = std::path::Path::new(&dir);
        let select = |cfg: &Config| {
            viewmodel_app::resolve_hud_selection(
                root,
                cfg.viewmodel.as_deref(),
                cfg.hud_suit.as_deref(),
                cfg.hud_item.as_deref(),
                cfg.hud_item_left.as_deref(),
            )
        };

        // (а) `--viewmodel` without HUD flags -> `player_hud_section`.
        let cfg = parse(&["--viewmodel", "dynamics/weapons/wpn_ak74/wpn_ak74.ogf"])
            .expect("viewmodel only");
        let sel = select(&cfg);
        assert!(sel.enabled);
        assert_eq!(sel.suit.as_deref(), Some("actor_hud"));
        assert_eq!(
            sel.auto_log.as_deref(),
            Some("viewmodel: hands auto-attached from actor_hud ([actor] player_hud_section)")
        );
        // (б) `--viewmodel --hud-suit X` -> X, no auto-attach line.
        let cfg = parse(&[
            "--viewmodel",
            "dynamics/weapons/wpn_ak74/wpn_ak74.ogf",
            "--hud-suit",
            "outfit_novice_base",
        ])
        .expect("explicit hud-suit");
        let sel = select(&cfg);
        assert!(sel.enabled);
        assert_eq!(sel.suit.as_deref(), Some("outfit_novice_base"));
        assert!(sel.auto_log.is_none());
        // (в) `--viewmodel --hud-item Y` -> explicit path (unchanged).
        let cfg = parse(&[
            "--viewmodel",
            "dynamics/weapons/wpn_ak74/wpn_ak74.ogf",
            "--hud-item",
            "wpn_ak74_n",
        ])
        .expect("explicit hud-item");
        let sel = select(&cfg);
        assert!(sel.enabled);
        assert!(sel.suit.is_none());
        assert!(sel.auto_log.is_none());
        // `--viewmodel-left` alone never triggers the auto-attach.
        let cfg = parse(&["--viewmodel-left", "dynamics/weapons/wpn_9a91/wpn_9a91.ogf"])
            .expect("viewmodel-left only");
        let sel = select(&cfg);
        assert!(!sel.enabled);
        assert!(sel.auto_log.is_none());
        // (г) no `--viewmodel` and no HUD flags -> as before (nothing built).
        let cfg = parse(&[]).expect("defaults");
        let sel = select(&cfg);
        assert!(!sel.enabled);
        assert!(sel.suit.is_none());
        assert!(sel.auto_log.is_none());
        // (д) `actor.ltx` without `player_hud_section` -> no hands, no panic.
        std::fs::write(creatures.join("actor.ltx"), "[actor]\nvisual = x.ogf\n")
            .expect("rewrite actor.ltx");
        let cfg = parse(&["--viewmodel", "dynamics/weapons/wpn_ak74/wpn_ak74.ogf"])
            .expect("viewmodel only");
        let sel = select(&cfg);
        assert!(!sel.enabled);
        assert!(sel.suit.is_none());
        assert!(sel.auto_log.is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn body_rig_flags_parse_and_validate_paths() {
        let cfg = parse(&[]).expect("defaults");
        assert!(!cfg.body_rig, "body rig is off by default (zero cost)");
        assert!(cfg.body_visual.is_none());
        assert_eq!(cfg.body_mask, body_app::MaskPreset::Lower);
        assert!(!cfg.body_shadow);
        let cfg = parse(&[
            "--body-rig",
            "--body-visual",
            r"actors\stalker_neutral\stalker_neutral_1.ogf",
            "--body-mask",
            "all",
            "--body-shadow",
        ])
        .expect("body flags");
        assert!(cfg.body_rig);
        assert_eq!(
            cfg.body_visual.as_deref(),
            Some("actors/stalker_neutral/stalker_neutral_1.ogf")
        );
        assert_eq!(cfg.body_mask, body_app::MaskPreset::All);
        assert!(cfg.body_shadow);
        // `--body-rig` alone uses the config model and the LowerBody mask.
        let cfg = parse(&["--body-rig"]).expect("body rig only");
        assert!(cfg.body_rig);
        assert!(cfg.body_visual.is_none());
        assert_eq!(cfg.body_mask, body_app::MaskPreset::Lower);
        // Negative paths: missing value, bad path, flags without `--body-rig`.
        assert!(parse(&["--body-visual"]).is_err());
        assert!(parse(&["--body-rig", "--body-visual", ""]).is_err());
        assert!(parse(&["--body-rig", "--body-visual", "../evil.ogf"]).is_err());
        assert!(parse(&["--body-rig", "--body-visual", "/abs/hero.ogf"]).is_err());
        assert!(parse(&["--body-rig", "--body-visual", r"C:\hero.ogf"]).is_err());
        assert!(parse(&["--body-rig", "--body-visual", "actors/hero.txt"]).is_err());
        assert!(parse(&["--body-mask"]).is_err());
        assert!(parse(&["--body-rig", "--body-mask", "arms"]).is_err());
        let err = parse(&["--body-visual", "actors/stalker_hero/stalker_hero_1.ogf"]).unwrap_err();
        assert!(err.contains("--body-visual requires --body-rig"), "{err}");
        let err = parse(&["--body-shadow"]).unwrap_err();
        assert!(err.contains("--body-shadow requires --body-rig"), "{err}");
        let err = parse(&["--body-mask", "all"]).unwrap_err();
        assert!(err.contains("--body-mask requires --body-rig"), "{err}");
        // The default mask without the flag is not an error.
        assert!(parse(&["--body-mask", "lower"]).is_ok());
    }

    #[test]
    fn statics_and_collider_flags_parse() {
        let cfg = parse(&[]).expect("defaults");
        assert!(!cfg.no_statics, "statics are drawn by default");
        assert!(!cfg.draw_colliders, "collider overlay is off by default");
        let cfg = parse(&["--no-statics", "--draw-colliders"]).expect("flags");
        assert!(cfg.no_statics);
        assert!(cfg.draw_colliders);
        let opts = level::LoadOptions {
            statics: !cfg.no_statics,
            draw_colliders: cfg.draw_colliders,
            ..level::LoadOptions::default()
        };
        assert!(!opts.statics && opts.draw_colliders);
        let d = level::LoadOptions::default();
        assert!(d.statics && !d.draw_colliders);
        assert!(parse(&["--no-static"]).is_err());
        // PBR-lite is on by default and disabled by `--no-pbr`.
        let cfg = parse(&[]).expect("defaults");
        assert!(cfg.pbr, "PBR is on by default");
        let cfg = parse(&["--no-pbr"]).expect("no-pbr");
        assert!(!cfg.pbr);
        let no_pbr = level::LoadOptions {
            pbr: false,
            ..level::LoadOptions::default()
        };
        assert!(!no_pbr.pbr);
        // Strict geometry is opt-in: off by default, enabled by `--strict-geom`.
        let cfg = parse(&[]).expect("defaults");
        assert!(!cfg.strict_geom, "strict geometry is off by default");
        assert!(!level::LoadOptions::default().strict_geometry);
        let cfg = parse(&["--strict-geom"]).expect("strict-geom");
        assert!(cfg.strict_geom);
    }

    #[test]
    fn default_config_matches_renderer_defaults() {
        let cfg = parse(&[]).expect("default args");
        assert!(!cfg.no_cull);
        assert!(!cfg.shadows);
        assert_eq!(cfg.shadow_res, 2048);
        assert_eq!(cfg.shadow_cascades, 2);
        assert_eq!(cfg.shadow_distance, 120.0);
        assert_eq!(cfg.shadow_pcf, 1);
        assert_eq!(cfg.tonemap, TonemapMode::None);
        assert_eq!(cfg.exposure, 1.0);
        assert_eq!(cfg.cull_budget, cull::DEFAULT_RANGE_BUDGET_FACTOR);
        let s = shadow_settings(&cfg);
        assert_eq!(s, ShadowSettings::default());
        assert_eq!(tonemap_settings(&cfg), TonemapSettings::default());
    }

    #[test]
    fn details_flags_parse_and_clamp() {
        let cfg = parse(&[]).expect("defaults");
        assert!(cfg.details, "details are on by default");
        assert_eq!(cfg.detail_radius, details::DEFAULT_RADIUS);
        assert!((cfg.detail_density - 0.6).abs() < 1e-6);
        assert_eq!(cfg.detail_scale, details::DEFAULT_SCALE);
        assert_eq!(cfg.detail_height, details::DEFAULT_HEIGHT);
        assert!(parse(&["--details", "off"]).expect("off").details == false);
        assert!(!parse(&["--no-details"]).expect("no-details").details);
        assert!(parse(&["--details", "ON"]).expect("on").details);
        assert!(parse(&["--details", "maybe"]).is_err());
        assert!(parse(&["--details"]).is_err());
        assert!(parse(&["--no-details", "--details", "on"]).expect("on wins").details);
        let cfg = parse(&[
            "--detail-radius",
            "45",
            "--detail-density",
            "0.8",
            "--detail-scale",
            "1.5",
            "--detail-height",
            "2",
        ])
        .expect("detail flags");
        assert_eq!(cfg.detail_radius, 45.0);
        assert!((cfg.detail_density - 0.8).abs() < 1e-6);
        assert_eq!(cfg.detail_scale, 1.5);
        assert_eq!(cfg.detail_height, 2.0);
        let o = details_options(&cfg);
        assert_eq!(
            (o.radius, o.density, o.scale, o.height),
            (45.0, cfg.detail_density, 1.5, 2.0)
        );
        // Out-of-range values clamp to the supported ranges.
        let cfg = parse(&[
            "--detail-radius",
            "999",
            "--detail-density",
            "5",
            "--detail-scale",
            "0.0",
            "--detail-height",
            "99",
        ])
        .expect("clamped high");
        assert_eq!(cfg.detail_radius, details::MAX_RADIUS);
        assert!((cfg.detail_density - 0.99).abs() < 1e-6);
        assert_eq!(cfg.detail_scale, details::MIN_SCALE);
        assert_eq!(cfg.detail_height, details::MAX_HEIGHT);
        let cfg = parse(&[
            "--detail-radius",
            "1",
            "--detail-density",
            "0",
            "--detail-scale",
            "9",
            "--detail-height",
            "0",
        ])
        .expect("clamped low");
        assert_eq!(cfg.detail_radius, details::MIN_RADIUS);
        assert!((cfg.detail_density - 0.1).abs() < 1e-6);
        assert_eq!(cfg.detail_scale, details::MAX_SCALE);
        assert_eq!(cfg.detail_height, details::MIN_HEIGHT);
        for bad in [
            vec!["--detail-radius", "nan"],
            vec!["--detail-radius", "x"],
            vec!["--detail-radius"],
            vec!["--detail-density", "inf"],
            vec!["--detail-scale", "nan"],
            vec!["--detail-height", "abc"],
            vec!["--no-detail-radius"],
        ] {
            assert!(parse(&bad).is_err(), "{bad:?} must be rejected");
        }
        // The sanitized options agree with the parsed config.
        let safe = details_options(&cfg).sanitized();
        assert_eq!((safe.radius, safe.density, safe.scale, safe.height), (cfg.detail_radius, cfg.detail_density, cfg.detail_scale, cfg.detail_height));
    }

    #[test]
    fn free_cam_flag_parses_and_rejects_play() {
        // Off by default; `--free-cam` turns it on.
        let cfg = parse(&[]).expect("defaults");
        assert!(!cfg.free_cam, "free camera is off by default");
        assert!(!cfg.play);
        let cfg = parse(&["--free-cam"]).expect("free-cam");
        assert!(cfg.free_cam && !cfg.play);
        assert!(cfg.camera.is_none(), "no start pose without --camera");
        // Start pose comes from `--camera`.
        let cfg =
            parse(&["--free-cam", "--camera", "185.8,18.9,5,30,-15"]).expect("free-cam+camera");
        assert!(cfg.free_cam);
        assert_eq!(cfg.camera, Some([185.8, 18.9, 5.0, 30.0, -15.0]));
        // Free camera and first-person play are mutually exclusive.
        let err = parse(&["--play", "--free-cam"]).expect_err("--play + --free-cam must fail");
        assert!(
            err.contains("mutually exclusive") && err.contains("--free-cam"),
            "{err}"
        );
        assert!(parse(&["--free-cam", "--play"]).is_err());
        // The default orbit path is unchanged.
        let cfg = parse(&["--camera", "1,2,3,0,0"]).expect("camera only");
        assert!(!cfg.free_cam && !cfg.play);
        // `--free-cam` is compatible with the world simulation.
        let cfg = parse(&["--free-cam", "--sim"]).expect("free-cam + sim");
        assert!(cfg.free_cam && cfg.sim);
    }
    #[test]
    fn free_cam_start_pose_matches_camera_override() {
        // `--free-cam --camera P` must set the views exactly like the orbit
        // path plus the `--camera` override (same position / direction / fov /
        // near / far), so the rendered image matches.
        let pose = [185.8f32, 18.9, 5.0, 30.0, -15.0];
        let mut orbit_views = gwe_render::view::default_views((128, 72));
        animate_default_views(&mut orbit_views, 0.0);
        apply_camera_override(&mut orbit_views, Some(pose));
        let mut fc_views = gwe_render::view::default_views((128, 72));
        animate_default_views(&mut fc_views, 0.0);
        let fc = free_cam::FreeCam::from_camera_pose(pose);
        fc.apply(&mut fc_views);
        for (a, b) in orbit_views.iter().zip(fc_views.iter()) {
            assert_eq!(a.camera.position, b.camera.position, "{}", a.name);
            assert_eq!(a.camera.target, b.camera.target, "{}", a.name);
            assert_eq!(a.camera.up, b.camera.up, "{}", a.name);
            assert_eq!(a.camera.fov_y_deg, b.camera.fov_y_deg, "{}", a.name);
            assert_eq!(a.camera.near, b.camera.near, "{}", a.name);
            assert_eq!(a.camera.far, b.camera.far, "{}", a.name);
        }
    }


    #[test]
    fn legacy_portal_shadow_and_tonemap_flags_parse() {
        let cfg = parse(&[
            "--no-portal-cull",
            "--shadows",
            "--shadow-res",
            "1024",
            "--shadow-cascades",
            "4",
            "--shadow-distance",
            "60.5",
            "--shadow-pcf",
            "2",
            "--tonemap",
            "ACES",
            "--exposure",
            "1.2",
            "--cull-budget",
            "0",
        ])
        .expect("valid flags");
        assert!(!cfg.no_cull, "legacy switch keeps frustum and far culling");
        assert!(cfg.shadows);
        assert_eq!(cfg.shadow_res, 1024);
        assert_eq!(cfg.shadow_cascades, 4);
        assert_eq!(cfg.shadow_distance, 60.5);
        assert_eq!(cfg.shadow_pcf, 2);
        assert_eq!(cfg.tonemap, TonemapMode::Aces);
        assert_eq!(cfg.exposure, 1.2);
        assert_eq!(cfg.cull_budget, 0);
        let s = shadow_settings(&cfg).sanitized();
        assert!(s.enabled);
        assert_eq!((s.resolution, s.cascades, s.max_distance, s.pcf_radius), (1024, 4, 60.5, 2));
        let t = tonemap_settings(&cfg).sanitized();
        assert_eq!((t.mode, t.exposure), (TonemapMode::Aces, 1.2));
        // All tonemap modes + lowercase parsing.
        for (text, mode) in [
            ("none", TonemapMode::None),
            ("reinhard", TonemapMode::Reinhard),
            ("aces", TonemapMode::Aces),
            ("xray", TonemapMode::Xray),
        ] {
            let c = parse(&["--tonemap", text]).expect("mode");
            assert_eq!(c.tonemap, mode);
        }
        let c = parse(&["--tonemap", "  Reinhard "]).expect("trimmed mode");
        assert_eq!(c.tonemap, TonemapMode::Reinhard);
    }

    #[test]
    fn shadow_and_tonemap_flags_validate() {
        for bad in [
            vec!["--shadow-res", "255"],
            vec!["--shadow-res", "4097"],
            vec!["--shadow-res", "abc"],
            vec!["--shadow-cascades", "0"],
            vec!["--shadow-cascades", "5"],
            vec!["--shadow-distance", "0"],
            vec!["--shadow-distance", "5001"],
            vec!["--shadow-distance", "nan"],
            vec!["--shadow-pcf", "3"],
            vec!["--shadow-pcf", "-1"],
            vec!["--tonemap", "film"],
            vec!["--tonemap"],
            vec!["--exposure", "-0.1"],
            vec!["--exposure", "100.1"],
            vec!["--exposure", "nan"],
            vec!["--shadow-res"],
            vec!["--no-such-flag"],
        ] {
            assert!(parse(&bad).is_err(), "{bad:?} must be rejected");
        }
        // Boundary values are accepted.
        assert!(parse(&["--shadow-res", "256"]).is_ok());
        assert!(parse(&["--shadow-res", "4096"]).is_ok());
        assert!(parse(&["--shadow-cascades", "1"]).is_ok());
        assert!(parse(&["--shadow-cascades", "4"]).is_ok());
        assert!(parse(&["--shadow-distance", "1"]).is_ok());
        assert!(parse(&["--shadow-distance", "5000"]).is_ok());
        assert!(parse(&["--shadow-pcf", "0"]).is_ok());
        assert!(parse(&["--exposure", "0"]).is_ok());
        assert!(parse(&["--exposure", "100"]).is_ok());
    }

    #[test]
    fn profile_flag_and_environment_fallback() {
        let cfg = parse_env(&[], Some("metrics")).expect("env profile");
        assert_eq!(cfg.profile, ProfileMode::Metrics);
        // `--profile` wins over the environment.
        let cfg = parse_env(&["--profile", "off"], Some("metrics")).expect("flag wins");
        assert_eq!(cfg.profile, ProfileMode::Off);
        assert!(parse_env(&[], Some("bogus")).is_err());
    }

    #[test]
    fn binding_flags_parse_and_validate() {
        let cfg = parse(&["--dump-bindings"]).expect("dump flag");
        assert!(cfg.dump_bindings);
        assert!(!cfg.reset_bindings);
        assert!(cfg.binds.is_empty());
        let cfg = parse(&[
            "--reset-bindings",
            "--bind",
            "jump=KeyJ",
            "--bind",
            "menu.ui_accept=F",
            "--bind",
            "sprint=none",
        ])
        .expect("bind flags");
        assert!(cfg.reset_bindings);
        assert_eq!(
            cfg.binds,
            vec![
                "jump=KeyJ".to_string(),
                "menu.ui_accept=F".to_string(),
                "sprint=none".to_string()
            ]
        );
        // Missing value / unknown action / unknown key are rejected.
        assert!(parse(&["--bind"]).is_err());
        assert!(parse(&["--bind", "jump=NoSuchKey"]).is_err());
        assert!(parse(&["--bind", "no_such_action=KeyJ"]).is_err());
        assert!(parse(&["--bind", "jump"]).is_err());
    }
    #[test]
    fn wave14c_hdr_sky_weather_flags_parse() {
        let c = parse(&[]).expect("defaults");
        assert!(c.hdr, "HDR pipeline defaults on");
        assert!(c.sky, "sky defaults on");
        assert_eq!(c.weather, None);
        let c = parse(&["--no-hdr", "--no-sky", "--weather", "weather_default_clear"])
            .expect("flags");
        assert!(!c.hdr);
        assert!(!c.sky);
        assert_eq!(c.weather.as_deref(), Some("weather_default_clear"));
        let c = parse(&["--hdr", "--sky", "--weather", "weather_rain"]).expect("flags");
        assert!(c.hdr && c.sky);
        assert_eq!(c.weather.as_deref(), Some("weather_rain"));
        assert!(parse(&["--weather"]).is_err(), "missing weather name rejected");
        assert!(parse(&["--weather", ""]).is_err(), "empty weather name rejected");
        assert!(parse(&["--weather", "a/b"]).is_err(), "path separators rejected");
    }

    #[test]
    fn wave20b_weather_toggle_and_hour_flags_parse() {
        let c = parse(&[]).expect("defaults");
        assert_eq!(c.weather_hour, 12, "noon section by default");
        assert!(c.clouds && c.water && c.rain, "clouds, water and rain default on");
        let c = parse(&["--no-clouds", "--no-water", "--no-rain"]).expect("toggles");
        assert!(!c.clouds && !c.water && !c.rain);
        let c = parse(&["--no-clouds", "--no-water", "--no-rain", "--clouds", "--water", "--rain"])
            .expect("re-enabled");
        assert!(c.clouds && c.water && c.rain);
        let c = parse(&["--weather", "weather_default_clear", "--weather-hour", "8"])
            .expect("hour 8");
        assert_eq!(c.weather_hour, 8);
        assert_eq!(c.weather.as_deref(), Some("weather_default_clear"));
        assert_eq!(parse(&["--weather-hour", "0"]).expect("midnight").weather_hour, 0);
        assert_eq!(parse(&["--weather-hour", "23"]).expect("late").weather_hour, 23);
        assert!(parse(&["--weather-hour", "24"]).is_err(), "hour > 23 rejected");
        assert!(parse(&["--weather-hour", "-1"]).is_err(), "negative hour rejected");
        assert!(parse(&["--weather-hour", "noon"]).is_err(), "non-numeric hour rejected");
        assert!(parse(&["--weather-hour"]).is_err(), "missing hour rejected");
    }

    #[test]
    fn wave23_weather_fx_flags_and_cvars_parse() {
        let c = parse(&[]).expect("defaults");
        assert_eq!(c.weather_fx, WeatherFxMode::Low, "low = off by default");
        assert!(c.lightning && c.flares);
        assert_eq!(c.weather_cycle, 0.0, "weather cycle off by default");
        let c = parse(&["--weather-fx", "high"]).expect("high");
        assert_eq!(c.weather_fx, WeatherFxMode::High);
        let c = parse(&["--weather-fx", "high", "--no-lightning", "--no-flares"]).expect("toggles");
        assert_eq!(c.weather_fx, WeatherFxMode::High);
        assert!(!c.lightning && !c.flares);
        let c = parse(&["--weather-cycle", "600"]).expect("cycle");
        assert_eq!(c.weather_cycle, 600.0);
        assert_eq!(
            parse(&["--weather-cycle", "0"]).expect("cycle 0").weather_cycle,
            0.0
        );
        assert!(parse(&["--weather-fx", "ultra"]).is_err(), "bad mode rejected");
        assert!(parse(&["--weather-fx"]).is_err(), "missing mode rejected");
        assert!(parse(&["--weather-cycle", "-5"]).is_err(), "negative period rejected");
        assert!(parse(&["--weather-cycle", "fast"]).is_err(), "junk period rejected");
        // CLI → cvar mapping (`--weather-fx high --no-lightning --no-flares`).
        let normalized = normalize_args(
            [
                "--weather-fx",
                "high",
                "--no-lightning",
                "--no-flares",
                "--weather-cycle",
                "600",
            ]
            .iter()
            .map(|s| s.to_string())
            .collect(),
        );
        let cli = cvars_app::cli_cvars_from_args(&normalized).expect("map cli");
        let cvars = cvars_app::new_registry();
        cvars_app::apply_cli(&mut cvars_app::lock(&cvars), &cli, &[]).expect("apply cli");
        {
            let reg = cvars_app::lock(&cvars);
            assert_eq!(reg.get_enum("r_weather_fx"), Some("high"));
            assert_eq!(reg.get_bool("r_lightning"), Some(false));
            assert_eq!(reg.get_bool("r_flares"), Some(false));
        }
        let mut cfg = parse(&[
            "--weather-fx",
            "high",
            "--no-lightning",
            "--no-flares",
            "--weather-cycle",
            "600",
        ])
        .expect("flags");
        cvars_app::sync_cfg_from_cvars(&mut cfg, &cvars_app::lock(&cvars));
        assert_eq!(cfg.weather_fx, WeatherFxMode::High);
        assert!(!cfg.lightning && !cfg.flares);
        assert_eq!(cfg.weather_cycle, 600.0, "non-cvar flag survives the cvar sync");
        // Runtime change of an archived weather-FX cvar is persisted.
        let fresh = cvars_app::new_registry();
        cvars_app::lock(&fresh)
            .set("r_lightning", "0")
            .expect("runtime set");
        let text = cvars_app::runtime_archive_text(&cvars_app::lock(&fresh)).unwrap_or_default();
        assert!(text.contains("r_lightning = 0"), "{text}");
    }

    #[test]
    fn wave25_weather_integration_flags_and_cvars_parse() {
        // Defaults: automatic wetness on, dynamic weather off.
        let registry = cvars_app::new_registry();
        let opts = cvars_app::weather_from_cvars(&cvars_app::lock(&registry));
        assert!(opts.visual.enabled && !opts.dynamic.enabled);
        assert_eq!(opts.dynamic.seed, 1);
        assert_eq!(opts.dynamic.hold_secs, 240.0);
        assert_eq!(opts.dynamic.blend_secs, 10.0);
        // `--weather-dynamic [seed]`: bare enables with seed 1, numeric seed,
        // `off` and `--no-weather-dynamic` disable.
        let c = parse(&["--weather-dynamic"]).expect("bare");
        assert_eq!(
            c.cvars,
            vec![
                "r_weather_dynamic=1".to_string(),
                "r_weather_dynamic_seed=1".to_string()
            ]
        );
        let c = parse(&["--weather-dynamic", "42"]).expect("seed");
        assert_eq!(
            c.cvars,
            vec![
                "r_weather_dynamic=1".to_string(),
                "r_weather_dynamic_seed=42".to_string()
            ]
        );
        let c = parse(&["--weather-dynamic", "off"]).expect("off");
        assert_eq!(c.cvars, vec!["r_weather_dynamic=0".to_string()]);
        let c = parse(&["--no-weather-dynamic"]).expect("no");
        assert_eq!(c.cvars, vec!["r_weather_dynamic=0".to_string()]);
        assert!(parse(&["--weather-dynamic", "junk"]).is_err());
        assert!(parse(&["--weather-dynamic", "-5"]).is_err());
        assert!(parse(&["--weather-dynamic", "3000000000"]).is_err());
        // Timing flags.
        let c = parse(&[
            "--weather-dynamic-seed",
            "7",
            "--weather-dynamic-hold",
            "30",
            "--weather-dynamic-blend",
            "5",
        ])
        .expect("timings");
        assert!(c.cvars.contains(&"r_weather_dynamic_seed=7".to_string()));
        assert!(c.cvars.contains(&"r_weather_dynamic_hold=30".to_string()));
        assert!(c.cvars.contains(&"r_weather_dynamic_blend=5".to_string()));
        // Visual flags.
        let c = parse(&[
            "--weather-visual",
            "--weather-fog",
            "--weather-fog-density",
            "0.02",
            "--weather-fog-falloff",
            "0.3",
            "--weather-fog-base",
            "-5",
            "--weather-fog-top",
            "150",
            "--weather-wet",
            "0.5",
            "--weather-rain-layers",
            "2",
            "--weather-gust",
            "0.4",
            "--weather-gust-period",
            "6",
        ])
        .expect("visual");
        for want in [
            "r_weather_visual=1",
            "r_weather_fog=1",
            "r_weather_fog_density=0.02",
            "r_weather_fog_falloff=0.3",
            "r_weather_fog_base=-5",
            "r_weather_fog_top=150",
            "r_weather_wet=0.5",
            "r_weather_rain_layers=2",
            "r_weather_gust=0.4",
            "r_weather_gust_period=6",
        ] {
            assert!(c.cvars.contains(&want.to_string()), "missing {want} in {:?}", c.cvars);
        }
        for bad in [
            vec!["--weather-fog-density", "2"],
            vec!["--weather-fog-falloff", "-1"],
            vec!["--weather-rain-layers", "3"],
            vec!["--weather-wet", "1.5"],
            vec!["--weather-gust-period", "0"],
            vec!["--weather-dynamic-hold", "0"],
            vec!["--weather-dynamic-blend", "121"],
        ] {
            assert!(parse(&bad).is_err(), "accepted bad flags {bad:?}");
        }
        // CLI -> cvar mapping (CLI priority) -> runtime options snapshot.
        let args = vec![
            "--weather-visual".to_string(),
            "--weather-fog".to_string(),
            "--weather-dynamic".to_string(),
            "9".to_string(),
        ];
        let normalized = normalize_args(args.clone());
        let cli = cvars_app::cli_cvars_from_args(&normalized).expect("cli map");
        let cfg = parse(&["--weather-visual", "--weather-fog", "--weather-dynamic", "9"])
            .expect("flags");
        let registry = cvars_app::new_registry();
        cvars_app::apply_cli(&mut cvars_app::lock(&registry), &cli, &cfg.cvars).expect("apply");
        let opts = cvars_app::weather_from_cvars(&cvars_app::lock(&registry));
        assert!(opts.visual.enabled && opts.visual.fog);
        assert!(opts.dynamic.enabled);
        assert_eq!(opts.dynamic.seed, 9);
        // Runtime cvar changes classify into the weather visual / dynamic groups.
        assert_eq!(cvars_runtime::classify_change("r_weather_visual"), cvars_runtime::ChangeKind::WeatherVisual);
        assert_eq!(cvars_runtime::classify_change("r_weather_fog_density"), cvars_runtime::ChangeKind::WeatherVisual);
        assert_eq!(cvars_runtime::classify_change("r_weather_dynamic_seed"), cvars_runtime::ChangeKind::WeatherDynamic);
        assert_eq!(cvars_runtime::classify_change("r_weather_dynamic_state"), cvars_runtime::ChangeKind::WeatherDynamic);
        // Archived visual/dynamic settings persist when changed at runtime; the
        // machine state cvar is never archived.
        let fresh = cvars_app::new_registry();
        {
            let mut reg = cvars_app::lock(&fresh);
            reg.set("r_weather_visual", "0").expect("runtime set");
            reg.set("r_weather_dynamic", "1").expect("runtime set");
            reg.set("r_weather_dynamic_state", "v1;cur=clear")
                .expect("runtime set");
        }
        let text = cvars_app::runtime_archive_text(&cvars_app::lock(&fresh)).unwrap_or_default();
        assert!(text.contains("r_weather_visual = 0"), "{text}");
        assert!(text.contains("r_weather_dynamic = 1"), "{text}");
        assert!(!text.contains("r_weather_dynamic_state"), "{text}");
    }

    #[test]
    fn wave20b_cube_atlas_becomes_a_valid_sky_world_texture() {
        use gwe_assets_xray::DdsFormatClass;
        let atlas = DdsCubeAtlas {
            face_size: 8,
            faces: 6,
            columns: 3,
            rows: 2,
            width: 24,
            height: 16,
            format: DdsFormatClass::Bc1,
            data: vec![0u8; 6 * 4 * 8],
        };
        let tex = super::cube_atlas_texture(&atlas).expect("bc1 atlas texture");
        assert_eq!((tex.width, tex.height), (24, 16));
        assert_eq!(tex.format, WorldTextureFormat::Bc1);
        assert_eq!(tex.mips, 1, "single face level atlas");
        assert!(tex.is_valid());
        // Uncompressed atlas payloads have no GPU block format: rejected.
        let bad = DdsCubeAtlas {
            format: DdsFormatClass::Unsupported,
            ..atlas.clone()
        };
        assert!(super::cube_atlas_texture(&bad).is_none());
    }

    #[test]
    fn wave19_hud_overlay_flags_parse() {
        let c = parse(&[]).expect("defaults");
        assert!(!c.ui_hud, "HUD overlay is opt-in");
        assert!(!c.hud_inventory);
        let c = parse(&["--ui-lua", "inventory_demo", "--ui-hud", "--hud-inventory"])
            .expect("hud flags");
        assert!(c.ui_hud && c.hud_inventory);
        assert_eq!(c.ui_lua.as_deref(), Some("inventory_demo"));
        // The overlay rides the Lua UI pass: no `--ui-lua` is an error.
        assert!(parse(&["--ui-hud"]).is_err());
        assert!(parse(&["--ui-lua", "inventory_demo", "--hud-inventory"]).is_err());
    }

    #[test]
    fn wave20_preset_and_report_flags_parse() {
        let c = parse(&[]).expect("defaults");
        assert_eq!(c.rpreset, None);
        assert_eq!(c.rspec, None);
        assert!(!c.report_shaders);
        assert_eq!(c.sun_lumscale, 1.0);
        assert_eq!(c.amb_lumscale, 1.0);
        // `--rpreset` accepts the six X-Ray preset names (case-insensitive).
        for name in gwe_render::RPRESET_NAMES {
            let c = parse(&["--rpreset", name]).expect("preset");
            assert_eq!(c.rpreset.as_deref(), Some(*name));
        }
        let c = parse(&["--rpreset", "HIGH"]).expect("upper-case preset");
        assert_eq!(c.rpreset.as_deref(), Some("high"));
        assert!(parse(&["--rpreset"]).is_err());
        assert!(parse(&["--rpreset", "ultra"]).is_err());
        // `--rspec` takes an explicit file path.
        let c = parse(&["--rspec", r"D:\x\rspec_high.ltx"]).expect("rspec path");
        assert_eq!(c.rspec.as_deref(), Some(r"D:\x\rspec_high.ltx"));
        assert!(parse(&["--rspec"]).is_err());
        assert!(parse(&["--rspec", "  "]).is_err());
        // The two preset sources are mutually exclusive.
        assert!(parse(&["--rpreset", "high", "--rspec", "x.ltx"]).is_err());
        let c = parse(&["--report-shaders"]).expect("report flag");
        assert!(c.report_shaders);
        // Explicit CLI flags are recorded (a preset cannot override them).
        let c = parse(&[
            "--shadows",
            "--tonemap",
            "aces",
            "--shadow-pcf",
            "2",
            "--shadow-distance",
            "90",
        ])
        .expect("cli flags");
        assert!(c.cli_shadows && c.cli_tonemap && c.cli_shadow_pcf && c.cli_shadow_distance);
    }

    #[test]
    fn wave20_preset_applies_to_config_and_cli_wins() {
        let root = r"D:\Games\GlobalWarRust";
        let configs = Path::new(root).join("gamedata").join("configs");
        if !configs.join("rspec_high.ltx").is_file() {
            eprintln!("skip: preset files not present");
            return;
        }
        let mut cfg = parse(&["--root", root, "--rpreset", "high"]).expect("flags");
        let preset = load_preset(&cfg).expect("load").expect("some preset");
        assert_eq!(preset.sources.len(), 2, "rspec_high + shaders_new_high overlay");
        assert!(preset
            .source_of("r2_sun")
            .is_some_and(|s| s.ends_with("rspec_high.ltx")));
        assert!(preset
            .source_of("r2_sun_lumscale")
            .is_some_and(|s| s.ends_with("shaders_new_high.ltx")));
        let summary = preset_summary_lines(&preset);
        assert!(summary[0].contains("applied 6"), "{}", summary[0]);
        apply_preset_to_config(&mut cfg, &preset);
        // r2_sun off -> shadows off; r2_sun_far 180; st_opt_medium -> pcf 1;
        // r2_tonemap on -> X-Ray white-point curve; lumscales from shaders_new_high.
        assert!(!cfg.shadows);
        assert_eq!(cfg.shadow_distance, 180.0);
        assert_eq!(cfg.shadow_pcf, 1);
        assert_eq!(cfg.tonemap, TonemapMode::Xray);
        assert_eq!(cfg.sun_lumscale, 2.5);
        assert_eq!(cfg.amb_lumscale, 1.0);
        // Explicit CLI flags win over the preset.
        let mut cfg = parse(&[
            "--root",
            root,
            "--rpreset",
            "high",
            "--tonemap",
            "aces",
            "--shadows",
            "--shadow-distance",
            "60",
        ])
        .expect("flags");
        let preset = load_preset(&cfg).expect("load").expect("some preset");
        apply_preset_to_config(&mut cfg, &preset);
        assert!(cfg.shadows);
        assert_eq!(cfg.shadow_distance, 60.0);
        assert_eq!(cfg.tonemap, TonemapMode::Aces);
        // `--rspec` loads a single explicit file (`shaders_vanilla.ltx`).
        let vanilla = configs.join("shaders_vanilla.ltx");
        let cfg2 = parse(&["--root", root, "--rspec", vanilla.to_str().unwrap()]).expect("flags");
        let preset = load_preset(&cfg2).expect("load").expect("some preset");
        assert_eq!(preset.sources.len(), 1);
        assert_eq!(preset.len(), 4);
        // A missing explicit file is an error, not a panic.
        let cfg3 = parse(&["--root", root, "--rspec", r"D:\nope\missing.ltx"]).expect("flags");
        assert!(load_preset(&cfg3).is_err());
        // No preset flags -> nothing loaded (defaults untouched).
        let cfg4 = parse(&[]).expect("defaults");
        assert!(load_preset(&cfg4).expect("load").is_none());
    }

    #[test]
    fn deferred_flags_parse_and_default_is_forward() {
        let cfg = parse(&[]).expect("defaults");
        assert!(!cfg.deferred, "forward must stay the default pipeline");
        assert!(!parse(&[]).unwrap().local_bounce);
        assert!(!parse(&[]).unwrap().floor_probes);
        assert!(parse(&["--floor-probes"]).unwrap().floor_probes);
        assert!(!parse(&["--floor-probes", "--no-floor-probes"]).unwrap().floor_probes);
        assert!(parse(&["--local-bounce"]).unwrap().local_bounce);
        assert!(!parse(&["--local-bounce", "--no-local-bounce"]).unwrap().local_bounce);
        assert!(!parse(&[]).unwrap().gtao);
        assert!(parse(&["--gtao"]).unwrap().gtao);
        let ao = parse(&["--gtao", "--contact-ao", "--no-gtao"]).unwrap();
        assert!(!ao.gtao && ao.contact_ao && !ao.deferred);
        assert!(!parse(&[]).unwrap().contact_ao);
        assert!(parse(&["--contact-ao"]).unwrap().contact_ao);
        assert!(!parse(&["--contact-ao", "--no-contact-ao"]).unwrap().contact_ao);
        assert!(!parse(&[]).unwrap().contact_shadows);
        assert!(parse(&["--contact-shadows"]).unwrap().contact_shadows);
        assert!(!parse(&["--contact-shadows", "--no-contact-shadows"]).unwrap().contact_shadows);
        let cfg = parse(&["--deferred"]).expect("deferred");
        assert!(cfg.deferred);
        // `--no-deferred` (also after `--deferred`) returns to forward.
        let cfg = parse(&["--deferred", "--no-deferred"]).expect("no-deferred");
        assert!(!cfg.deferred);
        // Flag does not disturb the other render switches.
        let cfg = parse(&["--deferred", "--no-hdr", "--no-sky", "--shadows"])
            .expect("combined flags");
        assert!(cfg.deferred && !cfg.hdr && !cfg.sky && cfg.shadows);
    }
    #[test]
    fn visual_cadence_requires_a_headless_clock() {
        assert!(parse(&["--visual-fps", "30"]).is_err());
        assert!(parse(&["--headless", "--visual-fps", "30"]).is_err());
        assert!(parse(&["--headless", "--wind-sweep", "1,2,3,4,5"]).is_err());
        assert!(parse(&["--headless", "--fixed-time", "2", "--visual-fps", "120,30",
            "--wind-sweep", "2,359,9,1,3"]).is_ok());
    }

    #[test]
    fn cloud_camera_sweep_is_frame_based_and_stops() {
        let end = "10,18,8,2,6,90,20";
        let cfg = parse(&["--headless", "--camera", "0,2,2,70,0", "--camera-sweep", end]).unwrap();
        let pan = cfg.camera_sweep.unwrap();
        let start = cfg.camera.unwrap();
        assert_eq!(pan.sample(start, 1), start);
        assert_eq!(pan.sample(start, 10), start);
        assert_eq!(pan.sample(start, 14), [4., 2., 4., 80., 10.]);
        assert_eq!(pan.sample(start, 18), pan.end);
        assert_eq!(pan.sample(start, 25), pan.end);
        assert!(parse(&["--headless", "--camera-sweep", end]).is_err());
        assert!(parse(&["--camera", "0,2,2,70,0", "--camera-sweep", end]).is_err());
        for bad in ["0,1,1,1,1,1,1", "3,3,1,1,1,1,1", "1,4,0,1,nan,0,4", "1,2"] {
            assert!(CameraSweep::parse(bad).is_err());
        }
    }

    #[test]
    fn wave22_water_mode_and_camera_flags_parse() {
        // Defaults: xray water mode (parity with the Wave 20B port), no camera override.
        let c = parse(&[]).expect("defaults");
        assert_eq!(c.water_mode, WaterMode::Xray);
        assert!(c.water, "water branch on by default");
        assert_eq!(c.camera, None);
        // Bare `--water` (followed by another flag or nothing) keeps working.
        assert!(!parse(&[]).unwrap().water_ssr);
        let ssr = parse(&["--no-water", "--water-ssr"]).unwrap();
        assert!(ssr.water_ssr && !ssr.water);
        assert!(!parse(&["--water-ssr", "--no-water-ssr"]).unwrap().water_ssr);
        let c = parse(&["--no-water", "--water"]).expect("bare --water");
        assert!(c.water);
        assert_eq!(c.water_mode, WaterMode::Xray);
        let c = parse(&["--no-water", "--water", "--rain"]).expect("bare --water + flag");
        assert!(c.water && c.rain);
        assert_eq!(c.water_mode, WaterMode::Xray);
        // `--water <mode>` selects the shader and enables the branch.
        let c = parse(&["--no-water", "--water", "high"]).expect("--water high");
        assert!(c.water);
        assert_eq!(c.water_mode, WaterMode::High);
        let c = parse(&["--water", "xray"]).expect("--water xray");
        assert_eq!(c.water_mode, WaterMode::Xray);
        let c = parse(&["--water", "high", "--no-water"]).expect("high then off");
        assert!(!c.water, "--no-water after --water high wins");
        assert_eq!(c.water_mode, WaterMode::High);
        // `--water-quality` alias (low = xray) and explicit `--water-mode`.
        let c = parse(&["--water-quality", "high"]).expect("--water-quality high");
        assert!(c.water && c.water_mode == WaterMode::High);
        let c = parse(&["--water-quality", "low"]).expect("--water-quality low");
        assert_eq!(c.water_mode, WaterMode::Xray);
        let c = parse(&["--water-mode", "high"]).expect("--water-mode high");
        assert_eq!(c.water_mode, WaterMode::High);
        assert!(parse(&["--water", "ultra"]).is_err(), "bad water mode rejected");
        assert!(parse(&["--water-mode", "high"]).is_ok());
        assert!(parse(&["--water-mode"]).is_err(), "missing water mode rejected");
        // `--camera x,y,z,yaw,pitch` parses 5 finite numbers, pitch clamped.
        let c = parse(&["--camera", "1.5,-2,3.25,90,-12.5"]).expect("--camera");
        assert_eq!(c.camera, Some([1.5, -2.0, 3.25, 90.0, -12.5]));
        assert!(parse(&["--camera", "1,2,3,4"]).is_err(), "4 components rejected");
        assert!(parse(&["--camera", "1,2,3,4,5,6"]).is_err(), "6 components rejected");
        assert!(parse(&["--camera", "1,2,x,4,5"]).is_err(), "junk rejected");
        assert!(parse(&["--camera", "1,2,NaN,4,5"]).is_err(), "NaN rejected");
        assert!(parse(&["--camera", "1,2,3,4,95"]).is_err(), "pitch > 89 rejected");
        assert!(parse(&["--camera"]).is_err(), "missing camera rejected");
        // Camera override points the view at the yaw / pitch direction.
        let mut views = gwe_render::default_views((64, 64));
        apply_camera_override(&mut views, Some([0.0, 2.0, 0.0, 0.0, 0.0]));
        let cam = views[0].camera;
        assert_eq!(cam.position, glam::Vec3::new(0.0, 2.0, 0.0));
        assert!((cam.target - glam::Vec3::new(0.0, 2.0, 10.0)).length() < 1e-4);
        apply_camera_override(&mut views, None);
        assert_eq!(views[0].camera.position, glam::Vec3::new(0.0, 2.0, 0.0));
    }

    #[test]
    fn cloud_flags_parse_and_fill_the_overrides() {
        // Defaults: clouds on, no CLI overrides (auto follows the weather).
        let c = parse(&[]).expect("defaults");
        assert!(c.clouds);
        assert_eq!(c.cloud_overrides, CloudOverrides::default());

        // `--no-clouds` equals `--clouds off`.
        let a = parse(&["--no-clouds"]).expect("--no-clouds");
        let b = parse(&["--clouds", "off"]).expect("--clouds off");
        assert!(!a.clouds && b.clouds);
        assert_eq!(a.cloud_overrides.mode, None);
        assert_eq!(b.cloud_overrides.mode, Some(CloudMode::Off));
        assert_eq!(b.cloud_overrides.enabled, Some(false));
        for c in [&a, &b] {
            let mut cli = c.cloud_overrides;
            if !c.clouds {
                let _ = cli.set_mode("off");
            }
            let s = resolve_clouds(
                &CloudSettings::default(),
                &cli,
                &CloudOverrides::default(),
                None,
            );
            assert!(!s.enabled, "off disables the clouds");
            assert_eq!(s.mode, CloudMode::Off);
        }

        // Every profile / mode value resolves to its cloud mode.
        for (value, expect) in [
            ("auto", CloudMode::Auto),
            ("legacy", CloudMode::Legacy),
            ("cirrus", CloudMode::Profile(CloudProfileKind::Cirrus)),
            ("altocumulus", CloudMode::Profile(CloudProfileKind::Altocumulus)),
            ("cumulus", CloudMode::Profile(CloudProfileKind::Cumulus)),
            ("mixed", CloudMode::Profile(CloudProfileKind::Mixed)),
            ("stratus", CloudMode::Profile(CloudProfileKind::Stratus)),
            ("nimbus", CloudMode::Profile(CloudProfileKind::Nimbus)),
            ("storm", CloudMode::Profile(CloudProfileKind::Storm)),
        ] {
            let c = parse(&["--clouds", value]).expect("cloud mode");
            assert_eq!(c.cloud_overrides.mode, Some(expect), "--clouds {value}");
            assert!(c.clouds);
        }
        let rts = parse(&["--clouds", "rts"]).expect("rts");
        assert_eq!(rts.cloud_overrides.preset, Some(CloudPreset::Rts));
        let cine = parse(&["--clouds", "cinematic"]).expect("cinematic");
        assert_eq!(cine.cloud_overrides.preset, Some(CloudPreset::Cinematic));
        assert!(parse(&["--clouds-mode", "nope"]).is_err());
        // RTS resolves to one sparse low-cost cirrus layer with no shadows.
        let settings = resolve_clouds(
            &CloudSettings::default(),
            &rts.cloud_overrides,
            &CloudOverrides::default(),
            None,
        );
        assert_eq!(settings.preset, CloudPreset::Rts);
        assert_eq!(settings.shadow_strength_scale, 0.0);
        assert_eq!(settings.max_layers, Some(1));
        assert_eq!(settings.quality, CloudQuality::Low);

        // Numeric / quality flags.
        let c = parse(&[
            "--cloud-density", "0.4", "--cloud-opacity", "0.5", "--cloud-shadow", "0.25",
            "--cloud-speed", "2", "--cloud-scale", "1.5", "--clouds-quality", "low",
        ])
        .expect("numeric flags");
        assert_eq!(c.cloud_overrides.density_scale, Some(0.4));
        assert_eq!(c.cloud_overrides.opacity_scale, Some(0.5));
        assert_eq!(c.cloud_overrides.shadow_strength_scale, Some(0.25));
        assert_eq!(c.cloud_overrides.speed_scale, Some(2.0));
        assert_eq!(c.cloud_overrides.scale, Some(1.5));
        assert_eq!(c.cloud_overrides.quality, Some(CloudQuality::Low));
        assert!(parse(&["--clouds-quality", "ultra"]).is_err());
        assert!(parse(&["--cloud-density", "x"]).is_err());
        assert!(parse(&["--cloud-shadow"]).is_err(), "missing value rejected");
        let c = parse(&["--cloud-shadow", "0"]).expect("shadow 0");
        assert_eq!(c.cloud_overrides.shadow_strength_scale, Some(0.0));
        // A bare `--clouds` toggle still works next to the value flags.
        let c = parse(&["--no-clouds", "--clouds", "--cloud-shadow", "0.5"]).expect("toggle");
        assert!(c.clouds);
        assert_eq!(c.cloud_overrides.shadow_strength_scale, Some(0.5));
    }

    /// End-to-end cvar start-up flow (no GPU): registry + archive file +
    /// CLI mapping + `--cvar` + `sync_cfg_from_cvars`.
    fn cvar_setup(root: &str, args: &[&str]) -> (Config, gwe_core::SharedCVars) {
        let mut cfg = parse(args).expect("cli parse");
        let cvars = cvars_app::new_registry();
        {
            let mut reg = cvars_app::lock(&cvars);
            let warnings = cvars_app::load_archive(&mut reg, root);
            assert!(warnings.is_empty(), "{warnings:?}");
            let normalized = normalize_args(args.iter().map(|s| (*s).to_string()).collect());
            let cli = cvars_app::cli_cvars_from_args(&normalized).expect("cli map");
            cvars_app::apply_cli(&mut reg, &cli, &cfg.cvars).expect("cli apply");
        }
        cvars_app::sync_cfg_from_cvars(&mut cfg, &cvars_app::lock(&cvars));
        (cfg, cvars)
    }

    #[test]
    fn cvar_console_exec_showfps_flags_parse() {
        let empty = parse(&[]).expect("defaults");
        assert!(empty.cvars.is_empty() && empty.exec.is_empty());
        let cfg = parse(&[
            "--cvar",
            "r_exposure=1.5",
            "--cvar",
            "r_sky=0",
            "--console",
            "--exec",
            "set r_cloud_density 0.5; cvars r_",
            "--exec",
            "cmds.cfg",
            "--showfps",
            "detailed",
        ])
        .expect("new flags");
        assert_eq!(cfg.cvars[0], "r_exposure=1.5");
        assert_eq!(cfg.cvars[1], "r_sky=0");
        assert!(cfg.cvars.contains(&"con_open=1".to_owned()));
        assert!(cfg.cvars.contains(&"r_showfps=2".to_owned()));
        assert_eq!(cfg.exec.len(), 2);
        assert_eq!(cfg.exec[0], "set r_cloud_density 0.5; cvars r_");
        assert_eq!(cfg.exec[1], "cmds.cfg");
        // Errors.
        assert!(parse(&["--cvar", "r_exposure"]).is_err(), "missing '='");
        assert!(parse(&["--cvar"]).is_err(), "missing value");
        assert!(parse(&["--showfps", "loud"]).is_err());
        assert!(parse(&["--exec", "  "]).is_err());
        assert!(parse(&["--showfps", "full", "--showfps", "off"]).is_ok());
    }

    #[test]
    fn backend_selection_uses_the_effective_cvar_before_device_creation() {
        assert_eq!(parse(&[]).unwrap().backend, RenderBackend::Auto);
        assert!(parse(&["--backend"]).is_err());
        assert!(parse(&["--backend", "dx11"]).is_err());
        for (api, expected) in [
            ("auto", RenderBackend::Auto),
            ("vulkan", RenderBackend::Vulkan),
            ("DX12", RenderBackend::Dx12),
        ] {
            let args = ["--headless", "--shader-cache-clear", "--backend", api];
            let (cfg, reg) = cvar_setup("", &args);
            assert_eq!(cfg.backend, expected);
            let reg = cvars_app::lock(&reg);
            assert_eq!(reg.get_enum("r_backend"), Some(expected.as_str()));
            assert!(reg.is_cli_locked("r_backend"));
        }
        let (cfg, _) = cvar_setup("", &["--backend", "dx12", "--cvar", "r_backend=vulkan"]);
        assert_eq!(cfg.backend, RenderBackend::Vulkan);
        let mut cfg = Config::default();
        let reg = cvars_app::new_registry();
        let mut reg = cvars_app::lock(&reg);
        assert!(reg.apply_archive("[cvars]\nr_backend = dx12\n").is_empty());
        cvars_app::sync_cfg_from_cvars(&mut cfg, &reg);
        assert_eq!(cfg.backend, RenderBackend::Dx12);
        let cli = cvars_app::cli_cvars_from_args(&["--backend".into(), "auto".into()]).unwrap();
        cvars_app::apply_cli(&mut reg, &cli, &[]).unwrap();
        cvars_app::sync_cfg_from_cvars(&mut cfg, &reg);
        assert_eq!(cfg.backend, RenderBackend::Auto);
    }

    #[test]
    fn window_mode_and_resolution_flags_map_to_cvars_and_cfg() {
        // `--window-mode` and `--resolution` parse into cfg + cvars.
        let cfg = parse(&["--window-mode", "borderless", "--resolution", "1600x900"])
            .expect("window flags");
        assert_eq!(cfg.window_mode, gwe_platform::WindowMode::Borderless);
        assert_eq!((cfg.width, cfg.height), (1600, 900));
        let (cfg, cvars) = cvar_setup(
            "",
            &["--window-mode", "borderless", "--resolution", "1600x900"],
        );
        assert_eq!(
            cvars_app::lock(&cvars).get_enum("r_window_mode"),
            Some("borderless")
        );
        assert_eq!(
            cvars_app::lock(&cvars).get("r_resolution"),
            Some("1600x900")
        );
        assert_eq!((cfg.width, cfg.height), (1600, 900));
        assert_eq!(cfg.window_mode, gwe_platform::WindowMode::Borderless);
        // Short aliases.
        let (cfg, _) = cvar_setup("", &["--fullscreen", "--resolution", "1920x1080"]);
        assert_eq!(cfg.window_mode, gwe_platform::WindowMode::Fullscreen);
        assert_eq!((cfg.width, cfg.height), (1920, 1080));
        let (cfg, _) = cvar_setup("", &["--borderless"]);
        assert_eq!(cfg.window_mode, gwe_platform::WindowMode::Borderless);
        let (cfg, _) = cvar_setup("", &["--window-mode", "fullscreen", "--windowed"]);
        assert_eq!(cfg.window_mode, gwe_platform::WindowMode::Windowed);
        // Explicit --width/--height win over r_resolution.
        let (cfg, _) = cvar_setup(
            "",
            &["--resolution", "1600x900", "--width", "1024", "--height", "576"],
        );
        assert_eq!((cfg.width, cfg.height), (1024, 576));
        // Archived r_window_mode / r_resolution reach cfg when the CLI is silent.
        let root = std::env::temp_dir().join(format!("gwe-window-cvar-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("appdata")).unwrap();
        let root_str = root.to_string_lossy().to_string();
        std::fs::write(
            cvars_app::settings_path(&root_str),
            "[cvars]\nr_window_mode = borderless\nr_resolution = 1920x1080\n",
        )
        .unwrap();
        let (cfg, _) = cvar_setup(&root_str, &["--root", root_str.as_str()]);
        assert_eq!(cfg.window_mode, gwe_platform::WindowMode::Borderless);
        assert_eq!((cfg.width, cfg.height), (1920, 1080));
        let _ = std::fs::remove_dir_all(&root);
        // Errors.
        assert!(parse(&["--window-mode", "maximized"]).is_err());
        assert!(parse(&["--resolution", "abc"]).is_err());
        assert!(parse(&["--resolution", "100x100"]).is_err(), "below minimum");
        assert!(cvars_app::cli_cvars_from_args(&["--resolution".into(), "abc".into()]).is_err());
    }

    /// Plan 87 R2: one size priority per axis — CLI `--width`/`--height` win
    /// over `r_resolution` / `--resolution`, in any flag order, and the
    /// archived `r_resolution` fills only the axes the CLI left unset.
    #[test]
    fn size_priority_is_per_axis_and_order_independent() {
        // `--width`/`--height` vs `--resolution` in both orders: identical.
        for args in [
            ["--width", "1024", "--height", "576", "--resolution", "800x600"],
            ["--resolution", "800x600", "--width", "1024", "--height", "576"],
        ] {
            let cfg = parse(&args).expect("parse");
            assert_eq!((cfg.width, cfg.height), (1024, 576), "parse {args:?}");
            let (cfg, _) = cvar_setup("", &args);
            assert_eq!((cfg.width, cfg.height), (1024, 576), "cvar_setup {args:?}");
        }
        // Only one explicit axis: the other one comes from `--resolution`.
        for args in [
            ["--width", "1024", "--resolution", "800x600"],
            ["--resolution", "800x600", "--width", "1024"],
        ] {
            let (cfg, _) = cvar_setup("", &args);
            assert_eq!((cfg.width, cfg.height), (1024, 600), "{args:?}");
        }
        for args in [
            ["--height", "576", "--resolution", "800x600"],
            ["--resolution", "800x600", "--height", "576"],
        ] {
            let (cfg, _) = cvar_setup("", &args);
            assert_eq!((cfg.width, cfg.height), (800, 576), "{args:?}");
        }
        // `--cvar r_resolution=...` acts as the resolution source for the
        // axes the explicit flags did not set; `--width` still wins its axis.
        let (cfg, _) = cvar_setup("", &["--cvar", "r_resolution=1280x720"]);
        assert_eq!((cfg.width, cfg.height), (1280, 720));
        let (cfg, _) = cvar_setup(
            "",
            &["--cvar", "r_resolution=1280x720", "--width", "1024"],
        );
        assert_eq!((cfg.width, cfg.height), (1024, 720));
        let (cfg, _) = cvar_setup(
            "",
            &["--cvar", "r_resolution=1280x720", "--width", "1024", "--height", "576"],
        );
        assert_eq!((cfg.width, cfg.height), (1024, 576));
        // Archived `r_resolution` vs CLI: only the unset axis is filled from
        // the CLI resolution, the archived pair never overrides `--width`.
        let root = std::env::temp_dir().join(format!("gwe-size-priority-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("appdata")).unwrap();
        let root_str = root.to_string_lossy().to_string();
        std::fs::write(
            cvars_app::settings_path(&root_str),
            "[cvars]\nr_resolution = 1920x1080\n",
        )
        .unwrap();
        let (cfg, _) = cvar_setup(&root_str, &["--root", root_str.as_str()]);
        assert_eq!((cfg.width, cfg.height), (1920, 1080), "archive alone");
        let (cfg, _) = cvar_setup(
            &root_str,
            &["--root", root_str.as_str(), "--width", "1024"],
        );
        assert_eq!((cfg.width, cfg.height), (1024, 1080), "archive fills height only");
        // `--resolution` is a CLI alias of `r_resolution`: it beats the
        // archive on both axes, `--height` still wins its axis.
        let (cfg, _) = cvar_setup(
            &root_str,
            &["--root", root_str.as_str(), "--resolution", "800x600"],
        );
        assert_eq!((cfg.width, cfg.height), (800, 600), "--resolution beats archive");
        let (cfg, _) = cvar_setup(
            &root_str,
            &[
                "--root",
                root_str.as_str(),
                "--resolution",
                "800x600",
                "--height",
                "576",
            ],
        );
        assert_eq!((cfg.width, cfg.height), (800, 576), "--height beats --resolution");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn npc_crowd_limits_and_control_flags_are_independent() {
        let default = parse(&[]).unwrap();
        assert!(default.crowd.lod && default.crowd.cull);
        let cfg = parse(&[
            "--no-npc-lod",
            "--npc-vertex-limit", "120000",
            "--npc-vram-mib", "48",
            "--npc-model", "meshes/a.ogf",
            "--npc-model", "meshes/b.ogf",
            "--npc-gear", "bone=meshes/c.ogf",
        ]).unwrap();
        assert!(!cfg.crowd.lod && cfg.crowd.cull);
        assert_eq!(cfg.crowd.vertex_limit, 120_000);
        assert_eq!(cfg.crowd.byte_limit, 48 << 20);
        assert_eq!(cfg.npc_models.len(), 2);
        assert_eq!(cfg.npc_gear.len(), 1);
        assert!(!parse(&["--no-npc-shadow-cull"]).unwrap().crowd.cull);
        assert!(parse(&["--npc-vram-mib", "-1"]).is_err());
        assert!(parse(&["--npc-vertex-limit", "4294967296"]).is_err());
    }

    #[test]
    fn legacy_shader_sync_flags_leave_shader_options_unchanged() {
        let plain = parse(&[]).expect("default shader options");
        for flag in [
            "--sync-shaders",
            "--no-sync-shaders",
            "--sync-shaders-force",
            "--force-sync-shaders",
        ] {
            let cfg = parse(&[flag, "--frames", "1"]).expect("legacy sync flag");
            assert_eq!(cfg.frames, 1, "{flag}");
            assert_eq!(cfg.shader_files, plain.shader_files, "{flag}");
            let normalized = normalize_args(vec![flag.to_string()]);
            let cli = cvars_app::cli_cvars_from_args(&normalized).expect("cli map");
            assert!(cli.is_empty(), "{flag}: no cvar mapping, got {cli:?}");
        }
    }

    #[test]
    fn shader_file_options_come_from_one_cli_parse() {
        let defaults = parse(&[]).expect("defaults");
        assert!(defaults.shader_files.cache);
        assert!(defaults.shader_files.dir.is_none());

        // A flag-looking value of another option belongs to that option; it
        // must not be reinterpreted as `--sync-shaders`.
        let name = parse(&["--no-sync-shaders", "--name", "--sync-shaders"]).expect("name value");
        assert_eq!(name.net_name, "--sync-shaders");
        let control = parse(&["--no-sync-shaders", "--name", "tester"]).expect("control");
        assert_eq!(control.net_name, "tester");

        // A malformed value of another option is rejected before any effect.
        assert!(parse(&["--shader-cache", "--sync-shaders"]).is_err());

        // Inline `--flag=value`, duplicates (last wins) and the caches.
        let inline = parse(&[
            "--shader-cache=off",
            "--shader-cache",
            "on",
            "--shader-dir=X:/s",
            "--pipeline-cache=off",
        ])
        .expect("inline shader flags");
        assert!(inline.shader_files.cache);
        assert_eq!(
            inline.shader_files.dir.as_deref(),
            Some(std::path::Path::new("X:/s"))
        );
        assert_eq!(inline.shader_files.pipeline_cache, Some(false));
        assert!(!inline.shader_files.cache_clear);
        assert!(parse(&["--shader-dir"]).is_err());
        assert!(parse(&["--shader-cache", "maybe"]).is_err());
        assert!(parse(&["--pipeline-cache=maybe"]).is_err());

        // `--cvar r_sync_shaders` goes through the cvar registry only and does
        // not enable the file sync.
        let cvar = parse(&["--cvar", "r_sync_shaders=1"]).expect("cvar");
        assert_eq!(cvar.shader_files, defaults.shader_files);
    }

    #[test]
    fn report_and_inspection_modes_do_not_write_into_the_game_data_tree() {
        let root = std::env::temp_dir().join(format!(
            "gwe-report-shaders-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(root.join("gamedata/levels/labx8")).unwrap();
        let level = root.join("gamedata/levels/labx8/level");
        std::fs::write(&level, b"level").unwrap();
        let root_str = root.to_string_lossy().to_string();

        // Every sync/cache writing flag is ignored in the report mode.
        let cfg = parse(&[
            "--root",
            root_str.as_str(),
            "--report-shaders",
            "--sync-shaders",
            "--sync-shaders-force",
            "--shader-cache-clear",
        ])
        .expect("report flags");
        assert!(cfg.report_shaders);
        init_render_shader_files(&cfg).expect("report init");
        assert!(
            !root.join("gamedata/shaders").exists(),
            "report mode must not create shader files under root/gamedata"
        );
        assert!(!root.join("gamedata/gamedata").exists(), "no nested gamedata");
        assert_eq!(std::fs::read(&level).unwrap(), b"level");
        assert!(
            !root.join("appdata").exists(),
            "report mode must not create the cache tree"
        );

        let cfg = parse(&["--root", root_str.as_str(), "--dump-bindings", "--sync-shaders"])
            .expect("dump flags");
        assert!(cfg.dump_bindings);
        init_render_shader_files(&cfg).expect("inspection init");
        assert!(!root.join("gamedata/shaders").exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn focus_capture_predicate_skips_console_and_modals() {
        assert!(should_restore_capture(true, false, false, false));
        assert!(!should_restore_capture(false, false, false, false));
        assert!(!should_restore_capture(true, true, false, false), "console open");
        assert!(!should_restore_capture(true, false, true, false), "dialog/modal");
        assert!(!should_restore_capture(true, true, true, false));
        // Plan 54 UI1: an `EditBox`/`ComboBox` holding the keyboard keeps the
        // cursor with the UI, so gameplay capture is not restored.
        assert!(
            !should_restore_capture(true, false, false, true),
            "focused field/list holds the pointer"
        );
    }

    #[test]
    fn cvar_precedence_cli_over_archive_over_default() {
        let root = std::env::temp_dir().join(format!("gwe-cvar-prec-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("appdata")).unwrap();
        let root_str = root.to_string_lossy().to_string();
        // The archive file sets r_exposure 1.25 and r_sky 0.
        std::fs::write(
            cvars_app::settings_path(&root_str),
            "[cvars]\nr_exposure = 1.25\nr_sky = 0\n",
        )
        .unwrap();
        // 1) No CLI flags: archive values reach `cfg` (and the renderer).
        let (cfg, cvars) = cvar_setup(&root_str, &["--root", root_str.as_str()]);
        assert_eq!(cfg.exposure, 1.25);
        assert!(!cfg.sky);
        assert_eq!(cfg.tonemap, TonemapMode::None, "default kept");
        assert_eq!(cvars_app::lock(&cvars).get_f32("r_exposure"), Some(1.25));
        // 2) CLI wins: `--cvar r_exposure=1.0` + `--sky` beat the archive.
        let (cfg, cvars) = cvar_setup(
            &root_str,
            &[
                "--root",
                root_str.as_str(),
                "--cvar",
                "r_exposure=1.0",
                "--sky",
            ],
        );
        assert_eq!(cfg.exposure, 1.0, "CLI --cvar wins over the archive");
        assert!(cfg.sky, "CLI --sky wins over the archive");
        assert_eq!(cvars_app::lock(&cvars).get_f32("r_exposure"), Some(1.0));
        // 3) A flag given with its default value still wins (explicit CLI).
        let (cfg, _) = cvar_setup(
            &root_str,
            &["--root", root_str.as_str(), "--exposure", "1.0"],
        );
        assert_eq!(cfg.exposure, 1.0, "explicit --exposure 1.0 beats archive 1.25");
        // 4) Unknown / bad `--cvar` is rejected at apply time.
        let cvars = cvars_app::new_registry();
        let mut reg = cvars_app::lock(&cvars);
        let err = cvars_app::apply_cli(&mut reg, &[], &["r_exposure=99".to_owned()]).unwrap_err();
        assert!(err.contains("bad --cvar"), "{err}");
        assert!(cvars_app::apply_cli(&mut reg, &[], &["nope=1".to_owned()]).is_err());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn runtime_archive_roundtrip_only_persists_runtime_changes() {
        let root = std::env::temp_dir().join(format!("gwe-cvar-save-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let root_str = root.to_string_lossy().to_string();
        let (_, cvars) = cvar_setup(&root_str, &[]);
        // A CLI value alone never writes the archive.
        cvars_app::lock(&cvars)
            .set_from_cli("r_exposure", "2.0")
            .unwrap();
        assert!(cvars_app::save_on_exit(&cvars, &root_str).is_none());
        assert!(!cvars_app::settings_path(&root_str).exists());
        // A runtime change (console `set`) is saved on exit and reloaded.
        cvars_app::lock(&cvars)
            .set("r_cloud_density", "0.5")
            .unwrap();
        let line = cvars_app::save_on_exit(&cvars, &root_str).expect("saved");
        assert!(line.contains("gwe_settings.ltx"), "{line}");
        let text = std::fs::read_to_string(cvars_app::settings_path(&root_str)).unwrap();
        assert!(text.contains("r_cloud_density = 0.5"), "{text}");
        assert!(!text.contains("r_exposure"), "CLI value not persisted: {text}");
        let (cfg, cvars2) = cvar_setup(&root_str, &[]);
        assert_eq!(cfg.cloud_overrides.density_scale, Some(0.5));
        assert_eq!(
            cvars_app::lock(&cvars2).get_f32("r_cloud_density"),
            Some(0.5)
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn exec_console_open_and_showfps_reach_cfg() {
        // `--showfps detailed` → r_showfps 2 → overlay mode Detailed.
        let (_, cvars) = cvar_setup("", &["--showfps", "detailed"]);
        let reg = cvars_app::lock(&cvars);
        assert_eq!(
            cvars_app::overlay_mode_from_cvars(&reg),
            gwe_ui::OverlayMode::Detailed
        );
        drop(reg);
        // `--console` → con_open 1.
        let (_, cvars) = cvar_setup("", &["--console"]);
        assert_eq!(cvars_app::lock(&cvars).get_bool("con_open"), Some(true));
        // `--exec` lines are stored verbatim, in order.
        let cfg = parse(&["--exec", "set r_exposure 1.5", "--exec", "stats"]).unwrap();
        assert_eq!(cfg.exec, vec!["set r_exposure 1.5", "stats"]);
    }

    #[test]
    fn charged_jump_is_offline_and_automates_both_heights() {
        assert!(!parse(&[]).unwrap().charged_jump);
        assert!(parse(&["--charged-jump", "--host"]).is_err());
        assert!(parse(&["--charged-jump", "--load", "slot"]).is_err());
        assert!(parse(&["--charged-jump", "--play", "--headless"]).unwrap().charged_jump);
        let tap = net_auto_input(30, true);
        assert!(tap.jump && tap.jump_release && !tap.jump_held);
        assert!(net_auto_input(210, true).jump);
        assert!((210..=220).all(|i| net_auto_input(i, true).jump_held));
        assert!(net_auto_input(221, true).jump_release);
    }

    #[test]
    fn network_campaign_client_uses_the_host_world() {
        for (extra, expected_sim) in [
            (&[][..], true),
            (&["--host"][..], true),
            (&["--connect", "127.0.0.1:27015"][..], false),
            (&["--connect", "127.0.0.1:27015", "--level-transitions"][..], false),
        ] {
            let args = ["--play", "--lua-campaign"]
                .into_iter()
                .chain(extra.iter().copied())
                .map(str::to_owned)
                .collect::<Vec<_>>();
            let mut cfg = parse_args_from(args.iter().cloned(), None).unwrap();
            let cvars = cvars_app::new_registry();
            let cli = cvars_app::cli_cvars_from_args(&normalize_args(args.clone())).unwrap();
            let mut registry = cvars_app::lock(&cvars);
            cvars_app::apply_cli(&mut registry, &cli, &cfg.cvars).unwrap();
            cvars_app::sync_cfg_from_cvars(&mut cfg, &registry);
            assert!(cfg.play && cfg.lua_campaign);
            assert_eq!(cfg.sim, expected_sim, "{args:?}");
        }
    }

    #[test]
    fn network_flags_parse_and_validate() {
        // Defaults: offline run, default port/slots/name.
        let cfg = parse(&[]).unwrap();
        assert!(!cfg.net_host && cfg.net_connect.is_none());
        assert_eq!(cfg.net_port, net_app::DEFAULT_PORT);
        assert_eq!(cfg.net_max_clients, net_app::DEFAULT_MAX_CLIENTS);
        assert_eq!(cfg.net_name, "player");

        // Host flags.
        let cfg = parse(&["--host", "--port", "27100", "--max-clients", "4", "--name", "Host"])
            .expect("host flags");
        assert!(cfg.net_host);
        assert_eq!(cfg.net_connect, None);
        assert_eq!(cfg.net_port, 27100);
        assert_eq!(cfg.net_max_clients, 4);
        assert_eq!(cfg.net_name, "Host");
        // Boundary values are accepted.
        assert!(parse(&["--host", "--port", "1", "--max-clients", "1"]).is_ok());
        assert!(parse(&["--host", "--port", "65535", "--max-clients", "64"]).is_ok());
        assert!(parse(&["--name", &"a".repeat(32)]).is_ok());

        // Client flags.
        let cfg = parse(&["--connect", "127.0.0.1:27015", "--name", " Client "])
            .expect("client flags");
        assert!(!cfg.net_host);
        assert_eq!(cfg.net_connect.as_deref(), Some("127.0.0.1:27015"));
        assert_eq!(cfg.net_name, "Client");
        assert!(parse(&["--connect", "localhost:27015"]).is_ok());

        // Mutually exclusive + bad values.
        let err = parse(&["--host", "--connect", "127.0.0.1:27015"]).unwrap_err();
        assert!(err.contains("mutually exclusive"), "{err}");
        for bad in [
            vec!["--connect", "127.0.0.1"],
            vec!["--connect", "127.0.0.1:0"],
            vec!["--connect", "127.0.0.1:abc"],
            vec!["--connect", ""],
            vec!["--connect"],
            vec!["--port", "0"],
            vec!["--port", "70000"],
            vec!["--port", "abc"],
            vec!["--port"],
            vec!["--max-clients", "0"],
            vec!["--max-clients", "65"],
            vec!["--max-clients", "x"],
            vec!["--name", ""],
            vec!["--name", "   "],
            vec!["--name", "a\nb"],
            vec!["--name", "0123456789012345678901234567890123"],
        ] {
            assert!(parse(&bad).is_err(), "{bad:?} must be rejected");
        }
        let err = parse(&["--name", "a\nb"]).unwrap_err();
        assert!(err.contains("bad --name"), "{err}");

        // `--port` / `--max-clients` map to the archived net_* cvars; `--host`,
        // `--connect`, `--name` consume their values without a cvar.
        let normalized = normalize_args(
            [
                "--host",
                "--port",
                "28000",
                "--max-clients",
                "16",
                "--name",
                "Host",
                "--connect",
                "127.0.0.1:27015",
            ]
            .into_iter()
            .map(str::to_owned)
            .collect(),
        );
        let cli = cvars_app::cli_cvars_from_args(&normalized).expect("net cli mapping");
        assert!(cli.contains(&("net_port".to_owned(), "28000".to_owned())), "{cli:?}");
        assert!(
            cli.contains(&("net_max_clients".to_owned(), "16".to_owned())),
            "{cli:?}"
        );
        assert!(!cli.iter().any(|(name, _)| name == "net_name"), "{cli:?}");
        // The cvar values reach `Config` through the regular sync.
        let (cfg, cvars) = cvar_setup("", &["--port", "28123", "--max-clients", "12"]);
        assert_eq!(cfg.net_port, 28123);
        assert_eq!(cfg.net_max_clients, 12);
        assert_eq!(cvars_app::lock(&cvars).get_i32("net_port"), Some(28123));
        assert_eq!(cvars_app::lock(&cvars).get_i32("net_max_clients"), Some(12));
        // Archived values apply when the flags are absent.
        let root = std::env::temp_dir().join(format!("gwe-net-cvar-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("appdata")).unwrap();
        let root_str = root.to_string_lossy().to_string();
        std::fs::write(
            cvars_app::settings_path(&root_str),
            "[cvars]\nnet_port = 29000\nnet_max_clients = 32\n",
        )
        .unwrap();
        let (cfg, _) = cvar_setup(&root_str, &["--root", root_str.as_str()]);
        assert_eq!(cfg.net_port, 29000);
        assert_eq!(cfg.net_max_clients, 32);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn start_net_session_uses_loaded_level_or_test_scene_identity() {
        let root = std::env::temp_dir().join(format!("gwe-net-start-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let level_dir = root.join("gamedata/levels/factory");
        std::fs::create_dir_all(&level_dir).unwrap();
        std::fs::create_dir_all(root.join("gamedata/configs")).unwrap();
        std::fs::write(level_dir.join("level.geom"), b"geom").unwrap();
        std::fs::write(level_dir.join("level.cform"), b"cform").unwrap();
        std::fs::write(level_dir.join("level.ltx"), b"[level]\n").unwrap();
        std::fs::write(root.join("gamedata/configs/system.ltx"), b"[system]\n").unwrap();
        let root_str = root.to_string_lossy().to_string();
        let free_port = |reserved: &[u16]| -> String {
            for _ in 0..16 {
                let socket = std::net::UdpSocket::bind("0.0.0.0:0").unwrap();
                let port = socket.local_addr().unwrap().port();
                drop(socket);
                if !reserved.contains(&port) {
                    return port.to_string();
                }
            }
            panic!("no free UDP port");
        };
        let port = free_port(&[]);

        // `--test-scene` without a loaded level -> constant test-scene identity.
        let cfg = parse(&[
            "--root",
            &root_str,
            "--test-scene",
            "--host",
            "--port",
            &port,
            "--name",
            "Host",
        ])
        .expect("test-scene host flags");
        let mut host = start_net_session(&cfg, None).expect("test-scene host session");
        assert_eq!(host.identity(), &net_app::LevelIdentity::test_scene());
        assert_eq!(host.role(), net_app::NetRole::Host);
        assert_eq!(host.name(), "Host");
        host.shutdown();

        // A loaded level uses its real file fingerprint; a client aimed at the
        // host's port gets a matching identity.
        let host_port = free_port(&[port.parse().unwrap()]);
        let cfg = parse(&["--root", &root_str, "--host", "--port", &host_port])
            .expect("host flags");
        let mut host = start_net_session(&cfg, Some("factory")).expect("factory host session");
        let identity = host.identity().clone();
        assert_eq!(identity.name, "factory");
        let expected = net_app::level_identity(&root_str, "factory").unwrap();
        assert_eq!(identity, expected);
        let addr = format!("127.0.0.1:{host_port}");
        let cfg = parse(&["--root", &root_str, "--connect", &addr, "--name", "Client"])
            .expect("client flags");
        assert!(start_net_session(&cfg, None).is_err(), "never publish a fallback world");
        let mut client = start_net_session(&cfg, Some("factory")).expect("client session");
        assert_eq!(client.identity(), &identity);
        assert_eq!(client.role(), net_app::NetRole::Client);
        assert!(
            client.session_resume_enabled(),
            "application client path must request resume capability before the first exchange"
        );
        assert_eq!(client.connect_addr(), addr.as_str());
        client.shutdown();
        host.shutdown();

        // A missing level is a clear error (no files under the level directory).
        let missing_port = free_port(&[host_port.parse().unwrap()]);
        let cfg = parse(&[
            "--root",
            &root_str,
            "--level",
            "nope",
            "--host",
            "--port",
            &missing_port,
        ])
        .expect("missing level flags");
        let err = match start_net_session(&cfg, None) {
            Ok(_) => panic!("missing level must fail"),
            Err(err) => err,
        };
        assert!(err.contains("level 'nope'"), "{err}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn platform_fixture_is_isolated_from_live_worlds_and_actor_meshes() {
        let valid = ["--stress-platform", "--play", "--headless", "--body-rig", "--npcs", "0"];
        assert!(parse(&valid).is_ok());
        assert!(parse(&valid[..4]).is_err());
        assert!(parse(&valid[0..1]).is_err());
        for bad in ["--sim", "--host"] {
            assert!(parse(&[valid.to_vec(), vec![bad]].concat()).is_err());
        }
    }

    #[test]
    fn stress_modes_reject_ambiguous_measurements() {
        let valid = ["--play", "--headless", "--sim", "--frames", "60", "--profile", "metrics",
            "--stress-trace", "trace.csv", "--stress-tape", "input.csv"];
        assert!(parse(&valid).is_ok());
        for bad in [vec!["--frames", "0"], vec!["--profile", "off"], vec!["--net-auto-move"],
                    vec!["--stress-cameras", "2"], vec!["--demo-views", "--stress-cameras", "1"]] {
            assert!(parse(&[valid.to_vec(), bad].concat()).is_err());
        }
        assert!(parse(&["--stress-tape", "x"]).is_err());
        assert!(!use_demo_views(&parse(&["--play", "--stress-cameras", "1"]).unwrap()));
        assert!(use_demo_views(&parse(&["--play", "--stress-cameras", "3"]).unwrap()));
    }

    #[test]
    fn optic_preference_is_live_but_target_planning_depends_on_the_weapon() {
        let default = parse(&["--play"]).unwrap();
        assert!(default.optic_views);
        assert!(!target_plan_options(&default, 640, 480).optic_views);
        let mut cfg = parse(&["--play", "--no-3d-scopes"]).unwrap();
        cfg.optic_targets = true;
        assert!(!cfg.optic_views);
        assert!(target_plan_options(&cfg, 640, 480).optic_views);
        assert!(!use_demo_views(&cfg));
        let mut demo = parse(&["--play", "--3d-scopes", "--demo-views"]).unwrap();
        demo.optic_targets = true;
        assert!(!target_plan_options(&demo, 640, 480).optic_views);
        assert!(!parse(&["--3d-scopes", "--no-3d-scopes"]).unwrap().optic_views);
    }

    #[test]
    fn play_uses_only_the_primary_view_unless_demo_views_are_requested() {
        assert!(use_demo_views(&parse(&[]).unwrap()));
        assert!(!use_demo_views(&parse(&["--play"]).unwrap()));
        assert!(use_demo_views(&parse(&["--play", "--demo-views"]).unwrap()));
    }

    #[test]
    fn cutaway_flags_parse_and_entities_dedupe() {
        use cutaway_app::CutawayEntity as E;
        let cfg = parse(&[]).expect("defaults");
        assert!(cfg.cutaway_entities.is_empty());
        parse(&["--cutaway"]).expect("bare --cutaway means on");
        parse(&["--no-cutaway"]).expect("--no-cutaway");
        parse(&["--cutaway", "off"]).expect("--cutaway off");
        parse(&[
            "--cutaway",
            "1",
            "--cutaway-mode",
            "hide",
            "--cutaway-alpha",
            "0.5",
            "--cutaway-radius",
            "2",
            "--cutaway-rays",
            "up",
            "--cutaway-recast-ms",
            "0",
            "--cutaway-max-height",
            "12",
            "--cutaway-max-targets",
            "4",
            "--cutaway-max-points",
            "16",
            "--cutaway-all-npcs",
            "--no-cutaway-all-npcs",
        ])
        .expect("valid cutaway flags");
        let bad_cases: &[&[&str]] = &[
            &["--cutaway", "maybe"],
            &["--cutaway-mode", "fade"],
            &["--cutaway-alpha", "2"],
            &["--cutaway-alpha", "nan"],
            &["--cutaway-radius", "0"],
            &["--cutaway-rays", "down"],
            &["--cutaway-recast-ms", "10001"],
            &["--cutaway-max-height", "0"],
            &["--cutaway-max-targets", "9"],
            &["--cutaway-max-points", "33"],
            &["--cutaway-entity", "npc:"],
            &["--cutaway-entity", "agent:abc"],
            &["--cutaway-entity", "foo"],
        ];
        for bad in bad_cases {
            assert!(parse(bad).is_err(), "{bad:?} must be rejected");
        }
        // Repeatable `--cutaway-entity`: comma lists, order kept, duplicates
        // dropped; a bare index stays runtime-resolved (`Index`).
        let cfg = parse(&[
            "--cutaway-entity",
            "player,npc:2",
            "--cutaway-entity",
            "npc:2,agent:1,player,3",
        ])
        .expect("entities");
        assert_eq!(
            cfg.cutaway_entities,
            vec![E::Player, E::Npc(2), E::Agent(1), E::Index(3)]
        );
    }

    /// Wave 23A: moved here from the player controller (now in `gwe-net-session`) because it
    /// needs the application level loader (`crate::level::load`). Real-level wading sanity on
    /// `factory`: the level water field (`LevelAssets.water`, `effects\\water` batches) gives
    /// full wading slowdown (`0.72`) when the feet are 1.5 m under a water surface, no
    /// slowdown above / ankle-deep, partial in between. Ignored by default.
    #[test]
    #[ignore = "real level water field: run with --ignored --nocapture"]
    fn real_level_factory_water_wade_scale() {
        let root = std::env::var("GWE_TEST_ROOT")
            .unwrap_or_else(|_| r"D:\Games\GlobalWarRust".to_string());
        let cform_path = Path::new(&root)
            .join("gamedata")
            .join("levels")
            .join("factory")
            .join("level.cform");
        if !cform_path.exists() {
            eprintln!("skip: {} is not present", cform_path.display());
            return;
        }
        let assets = crate::level::load(&root, Some("factory")).expect("load factory level");
        let f = &assets.water;
        assert!(!f.is_empty(), "factory: no water field");
        let bounds = f.bounds().expect("water bounds");
        let (cx, cz, _) = f.grid_dims();
        let cell = crate::water_field::WATER_CELL_SIZE;
        // Grid origin = floor(bounds min) - one cell margin.
        let (ox, oz) = (bounds[0].floor() - cell, bounds[2].floor() - cell);
        let mut pond: Option<(f32, f32, f32)> = None; // x, surface, z
        let mut wet = 0u32;
        for iz in 0..cz {
            let z = oz + (iz as f32 + 0.5) * cell;
            for ix in 0..cx {
                let x = ox + (ix as f32 + 0.5) * cell;
                if let Some(y) = f.surface_y(x, z) {
                    wet += 1;
                    if y < -1.0 && pond.map_or(true, |(_, py, _)| y < py) {
                        pond = Some((x, y, z));
                    }
                }
            }
        }
        assert!(wet > 0, "no wet cells in factory");
        let (px, py, pz) = pond.expect("no pond below y=-1 in factory");
        assert!(f.blocks_snow([px,py,pz]));
        assert!(f.blocks_snow([px,py-0.1,pz]));
        assert!(!f.blocks_snow([px,py+0.5,pz]));
        let water_y = f.surface_y(225.9555, 75.5316);
        println!("factory snow near the east bank: water {water_y:?}, support 0.15");
        assert!(
            (py - (-3.1)).abs() < 0.2,
            "pond surface y {py:.2} (expected ~ -3.1)"
        );
        let above = f.wade_speed_scale([px, py + 0.5, pz]);
        let ankle = f.wade_speed_scale([px, py - 0.05, pz]);
        let mid = f.wade_speed_scale([px, py - 0.5, pz]);
        let deep = f.wade_speed_scale([px, py - 1.5, pz]);
        println!(
            "factory water: {} | pond at ({px:.1}, {pz:.1}) surface {py:.2}; scale above={above:.3} ankle={ankle:.3} 0.5m={mid:.3} 1.5m={deep:.3}",
            f.stats_line()
        );
        assert_eq!(above, 1.0);
        assert_eq!(ankle, 1.0);
        assert!(mid > 0.72 && mid < 1.0, "mid wade {mid}");
        assert!((deep - 0.72).abs() < 1e-4, "deep wade {deep}");
    }

    /// Wave 23A: moved here from the water field (now in `gwe-net-session`) because it needs
    /// the application level loader (`crate::level::load`). Real factory level: the water
    /// field comes from the single `effects\\water` batch and reports sane grid stats
    /// (skipped when the test root is missing).
    #[test]
    fn real_factory_water_field_has_surfaces() {
        const ROOT: &str = r"D:\Games\GlobalWarRust";
        if !std::path::Path::new(ROOT)
            .join("gamedata")
            .join("levels")
            .join("factory")
            .join("level")
            .exists()
        {
            eprintln!("skip: factory level is not present");
            return;
        }
        let t = std::time::Instant::now();
        let a = crate::level::load(ROOT, Some("factory")).expect("load factory");
        let load_ms = t.elapsed().as_secs_f64() * 1000.0;
        let f = &a.water;
        assert!(!f.is_empty(), "factory: no water surface field");
        assert!(f.triangle_count() > 0);
        assert!(f.wet_cells() > 0);
        let (cx, cz, cells) = f.grid_dims();
        assert!(cx > 0 && cz > 0 && cells == cx as usize * cz as usize);
        let b = f.bounds().expect("water bounds");
        assert!(b[0] < b[1] && b[2] < b[3]);
        // Query the centroid of the first horizontal water triangle of the
        // water batch: the grid must report a surface there.
        let stride = gwe_render::WORLD_VERTEX_FLOATS;
        let verts = &a.mesh.vertices;
        let vpos = |i: u32| {
            let base = i as usize * stride;
            [verts[base], verts[base + 1], verts[base + 2]]
        };
        let mut found = false;
        'outer: for batch in a.batches.iter().filter(|x| x.water) {
            let start = batch.index_start as usize;
            let end = (batch.index_start + batch.index_count) as usize;
            for tri in a.mesh.indices[start..end].chunks_exact(3) {
                let (pa, pb, pc) = (vpos(tri[0]), vpos(tri[1]), vpos(tri[2]));
                let u = [pb[0] - pa[0], pb[1] - pa[1], pb[2] - pa[2]];
                let v = [pc[0] - pa[0], pc[1] - pa[1], pc[2] - pa[2]];
                let ny = u[2] * v[0] - u[0] * v[2];
                let n = [
                    u[1] * v[2] - u[2] * v[1],
                    ny,
                    u[0] * v[1] - u[1] * v[0],
                ];
                let len = (n[0] * n[0] + n[1] * n[1] + n[2] * n[2]).sqrt();
                if len <= 1e-6
                    || (n[1] / len).abs() < gwe_net_session::water_field::WATER_HORIZONTAL_NY
                {
                    continue;
                }
                let cxw = (pa[0] + pb[0] + pc[0]) / 3.0;
                let czw = (pa[2] + pb[2] + pc[2]) / 3.0;
                let cyw = (pa[1] + pb[1] + pc[1]) / 3.0;
                match f.surface_y(cxw, czw) {
                    Some(s) => {
                        assert!(
                            (s - cyw).abs() < 0.05,
                            "centroid ({cxw:.1}, {czw:.1}): surface {s} vs {cyw}"
                        );
                        found = true;
                        break 'outer;
                    }
                    None => continue,
                }
            }
        }
        assert!(found, "no water triangle centroid found in the grid");
        eprintln!(
            "factory: {} | level load {:.1} ms",
            f.stats_line(),
            load_ms
        );
    }

    use gwe_platform::Key;

    #[test]
    fn flashlight_startup_and_gameplay_key() {
        assert!(!parse(&[]).unwrap().flashlight);
        assert!(parse(&["--flashlight"]).unwrap().flashlight);
        let mut input = quick_input(gwe_input::BindingMap::defaults());
        input.captured = true;
        input.paused = false;
        input.feed(&quick_key(Key::KeyL, true, false));
        assert!(flashlight_pressed(&input, false));
        assert!(!flashlight_pressed(&input, true));
        input.end_frame();
        input.feed(&quick_key(Key::KeyL, true, true));
        assert!(!flashlight_pressed(&input, false));
        let mut map = gwe_input::BindingMap::defaults();
        map.rebind(ActionId::Flashlight, 0, gwe_input::Binding::key(Key::KeyK), Context::Gameplay);
        let mut input = quick_input(map);
        input.captured = true;
        input.paused = false;
        input.feed(&quick_key(Key::KeyL, true, false));
        assert!(!flashlight_pressed(&input, false));
        input.feed(&quick_key(Key::KeyK, true, false));
        assert!(flashlight_pressed(&input, false));
        input.focused = false;
        assert!(!flashlight_pressed(&input, false));
    }

    fn quick_key(key: Key, pressed: bool, repeat: bool) -> InputEvent {

        InputEvent::Key {
            key,
            pressed,
            repeat,
        }
    }

    fn quick_input(map: gwe_input::BindingMap) -> PlayInput {
        let mut input = PlayInput::new(controls_app::SharedBindings::new(map));
        input.set_context(Context::Gameplay);
        input
    }

    /// One frame of the windowed loop for quick actions (plans 67 Q4, 70
    /// S4): drain the presses at the frame boundary, count them and clear
    /// the edge state like the redraw does with `end_frame`.
    fn quick_frame(input: &mut PlayInput, saves: &mut usize, loads: &mut usize) {
        let quick = input.quick_actions();
        for event in &quick.events {
            match event.action {
                save_ui::QuickAction::Save => *saves += 1,
                save_ui::QuickAction::Load => *loads += 1,
            }
        }
        input.end_frame();
    }

    #[test]
    fn quick_load_fires_once_per_press_at_the_frame_boundary() {
        let mut input = quick_input(gwe_input::BindingMap::defaults());
        let (mut saves, mut loads) = (0usize, 0usize);
        // F9 down then F9 up before the frame: one load, not two.
        input.feed(&quick_key(Key::F9, true, false));
        input.feed(&quick_key(Key::F9, false, false));
        quick_frame(&mut input, &mut saves, &mut loads);
        assert_eq!((saves, loads), (0, 1));
        // No new press in the next frame: nothing fires.
        quick_frame(&mut input, &mut saves, &mut loads);
        assert_eq!((saves, loads), (0, 1));
        // F9 followed by another key before the frame: still one load.
        input.feed(&quick_key(Key::F9, true, false));
        input.feed(&quick_key(Key::KeyW, true, false));
        quick_frame(&mut input, &mut saves, &mut loads);
        assert_eq!((saves, loads), (0, 2));
        // OS auto-repeat while F9 is held: no new edge, no extra load.
        input.feed(&quick_key(Key::F9, true, true));
        quick_frame(&mut input, &mut saves, &mut loads);
        assert_eq!((saves, loads), (0, 2));
        // F5 down + up in one frame: one save, no load.
        input.feed(&quick_key(Key::F5, true, false));
        input.feed(&quick_key(Key::F5, false, false));
        quick_frame(&mut input, &mut saves, &mut loads);
        assert_eq!((saves, loads), (1, 2));
        // Two separate presses in two frames give two actions.
        input.feed(&quick_key(Key::F9, false, false));
        input.end_frame();
        input.feed(&quick_key(Key::F9, true, false));
        quick_frame(&mut input, &mut saves, &mut loads);
        input.feed(&quick_key(Key::F9, false, false));
        input.end_frame();
        input.feed(&quick_key(Key::F9, true, false));
        quick_frame(&mut input, &mut saves, &mut loads);
        assert_eq!((saves, loads), (1, 4));
        // Releasing F9 alone never loads.
        input.feed(&quick_key(Key::F9, false, false));
        quick_frame(&mut input, &mut saves, &mut loads);
        assert_eq!((saves, loads), (1, 4));
    }

    #[test]
    fn remapped_quick_keys_follow_the_same_frame_boundary_path() {
        let mut map = gwe_input::BindingMap::defaults();
        map.rebind(
            ActionId::QuickLoad,
            0,
            gwe_input::Binding::parse("KeyL").expect("KeyL"),
            Context::Gameplay,
        );
        map.rebind(
            ActionId::QuickSave,
            0,
            gwe_input::Binding::parse("KeyK").expect("KeyK"),
            Context::Gameplay,
        );
        let mut input = quick_input(map);
        let (mut saves, mut loads) = (0usize, 0usize);
        // The old F5 / F9 bindings no longer fire.
        input.feed(&quick_key(Key::F9, true, false));
        input.feed(&quick_key(Key::F5, true, false));
        quick_frame(&mut input, &mut saves, &mut loads);
        assert_eq!((saves, loads), (0, 0));
        input.feed(&quick_key(Key::F9, false, false));
        input.feed(&quick_key(Key::F5, false, false));
        input.end_frame();
        // Remapped keys: down + up before the frame still one action each.
        input.feed(&quick_key(Key::KeyL, true, false));
        input.feed(&quick_key(Key::KeyL, false, false));
        input.feed(&quick_key(Key::KeyK, true, false));
        input.feed(&quick_key(Key::KeyK, false, false));
        quick_frame(&mut input, &mut saves, &mut loads);
        assert_eq!((saves, loads), (1, 1));
        quick_frame(&mut input, &mut saves, &mut loads);
        assert_eq!((saves, loads), (1, 1));
    }

    #[test]
    fn quick_actions_are_blocked_by_modal_console_pause_and_missing_capture() {
        assert!(quick_actions_allowed(true, true, false, false, false));
        assert!(
            !quick_actions_allowed(true, true, false, false, true),
            "a modal dialog / save menu blocks quick actions"
        );
        assert!(
            !quick_actions_allowed(true, true, false, true, false),
            "an open console blocks quick actions"
        );
        assert!(
            !quick_actions_allowed(true, true, true, false, false),
            "a paused game blocks quick actions"
        );
        assert!(
            !quick_actions_allowed(true, false, false, false, false),
            "no gameplay capture blocks quick actions"
        );
        assert!(
            !quick_actions_allowed(false, true, false, false, false),
            "a run without --play blocks quick actions"
        );
    }

    /// Fake quick-action host of the plan 70 S4 tests: `quick` slot holds the
    /// last accepted save value, `live` is the current world value.
    struct Plan70QuickHost {
        live: u32,
        slot: Option<u32>,
        next_job: u64,
        reject_next_save: Option<String>,
        rejected: Vec<String>,
        calls: Vec<String>,
    }

    impl Plan70QuickHost {
        fn new(live: u32, slot: Option<u32>) -> Self {
            Self {
                live,
                slot,
                next_job: 0,
                reject_next_save: None,
                rejected: Vec::new(),
                calls: Vec::new(),
            }
        }
    }

    impl save_ui::QuickActionHost for Plan70QuickHost {
        fn quick_save(&mut self) -> Result<u64, String> {
            if let Some(error) = self.reject_next_save.take() {
                self.calls.push("save:rejected".to_owned());
                return Err(error);
            }
            self.slot = Some(self.live);
            self.next_job += 1;
            self.calls.push(format!("save:{}", self.live));
            Ok(self.next_job)
        }

        fn quick_load(&mut self) -> std::task::Poll<Result<(), String>> {
            std::task::Poll::Ready(match self.slot {
                Some(value) => {
                    self.live = value;
                    self.calls.push(format!("load:{value}"));
                    Ok(())
                }
                None => {
                    self.calls.push("load:missing".to_owned());
                    Err("slot 'quick' does not exist".to_owned())
                }
            })
        }

        fn quick_load_refused(&mut self, save_error: &str) {
            self.calls.push("load:refused".to_owned());
            self.rejected.push(save_error.to_owned());
        }
    }

    /// One frame boundary of the ordered quick actions (plan 70 S4): drain
    /// the recorded presses, run them and clear the frame edges.
    fn quick_frame_actions(
        input: &mut PlayInput,
        host: &mut Plan70QuickHost,
        epoch: &mut u64,
    ) -> save_ui::QuickActionStats {
        let quick = input.quick_actions();
        let stats = save_ui::run_quick_actions(host, &quick.events, epoch);
        // The windowed frame publishes the epoch the sequence ended with.
        input.set_quick_epoch(*epoch);
        input.end_frame();
        stats
    }

    #[test]
    fn quick_load_then_save_in_one_frame_runs_load_first() {
        let mut input = quick_input(gwe_input::BindingMap::defaults());
        let mut host = Plan70QuickHost::new(20, Some(10));
        let mut epoch = 0u64;
        input.feed(&quick_key(Key::F9, true, false));
        input.feed(&quick_key(Key::F5, true, false));
        let quick = input.quick_actions();
        assert_eq!(
            quick.events.iter().map(|e| e.action).collect::<Vec<_>>(),
            vec![save_ui::QuickAction::Load, save_ui::QuickAction::Save],
            "F9 -> F5 keeps the physical order"
        );
        let stats = save_ui::run_quick_actions(&mut host, &quick.events, &mut epoch);
        assert_eq!(
            host.calls,
            vec!["load:10", "save:10"],
            "F9 -> F5 loads first and then saves the restored world"
        );
        assert_eq!(stats.loads, 1);
        assert_eq!(stats.accepted_saves, vec![1]);
        assert_eq!(epoch, 1, "a successful load publishes a new world epoch");
        assert_eq!(host.slot, Some(10));
        input.end_frame();
    }

    #[test]
    fn quick_save_then_load_in_one_frame_loads_the_new_revision() {
        let mut input = quick_input(gwe_input::BindingMap::defaults());
        let mut host = Plan70QuickHost::new(30, Some(10));
        let mut epoch = 0u64;
        input.feed(&quick_key(Key::F5, true, false));
        input.feed(&quick_key(Key::F9, true, false));
        let quick = input.quick_actions();
        assert_eq!(
            quick.events.iter().map(|e| e.action).collect::<Vec<_>>(),
            vec![save_ui::QuickAction::Save, save_ui::QuickAction::Load],
            "F5 -> F9 keeps the physical order"
        );
        let stats = save_ui::run_quick_actions(&mut host, &quick.events, &mut epoch);
        assert_eq!(
            host.calls,
            vec!["save:30", "load:30"],
            "F5 -> F9 saves first and then loads the revision it queued"
        );
        assert_eq!(host.slot, Some(30));
        assert_eq!(host.live, 30);
        assert_eq!(stats.accepted_saves, vec![1]);
        assert_eq!(stats.loads, 1);
        assert_eq!(epoch, 1);
        input.end_frame();
    }

    #[test]
    fn quick_rejected_save_refuses_the_dependent_load() {
        let mut input = quick_input(gwe_input::BindingMap::defaults());
        let mut host = Plan70QuickHost::new(30, Some(10));
        host.reject_next_save = Some("disk full".to_owned());
        let mut epoch = 0u64;
        input.feed(&quick_key(Key::F5, true, false));
        input.feed(&quick_key(Key::F9, true, false));
        let stats = quick_frame_actions(&mut input, &mut host, &mut epoch);
        assert_eq!(host.calls, vec!["save:rejected", "load:refused"]);
        assert_eq!(stats.rejected_saves, 1);
        assert_eq!(stats.refused_loads, 1);
        assert_eq!(stats.loads, 0);
        assert_eq!(epoch, 0, "a refused load does not publish a new epoch");
        assert_eq!(host.live, 30, "the old quick slot file was not loaded");
        assert_eq!(host.slot, Some(10), "the old slot file is unchanged");
        assert_eq!(host.rejected, vec!["disk full".to_owned()]);
        // A repeated F9 in a later frame is a new explicit command: it loads.
        input.feed(&quick_key(Key::F5, false, false));
        input.feed(&quick_key(Key::F9, false, false));
        input.end_frame();
        input.feed(&quick_key(Key::F9, true, false));
        let stats = quick_frame_actions(&mut input, &mut host, &mut epoch);
        assert_eq!(stats.loads, 1);
        assert_eq!(stats.refused_loads, 0);
        assert_eq!(host.live, 10);
    }

    #[test]
    fn quick_accepted_save_lifts_the_refusal_of_a_later_load_in_the_frame() {
        let mut input = quick_input(gwe_input::BindingMap::defaults());
        let mut host = Plan70QuickHost::new(30, Some(10));
        host.reject_next_save = Some("disk full".to_owned());
        let mut epoch = 0u64;
        // F5 (rejected), release, F5 (accepted), F9: the load follows the
        // accepted save, so it waits for that revision instead of being refused.
        input.feed(&quick_key(Key::F5, true, false));
        input.feed(&quick_key(Key::F5, false, false));
        input.feed(&quick_key(Key::F5, true, false));
        input.feed(&quick_key(Key::F9, true, false));
        let stats = quick_frame_actions(&mut input, &mut host, &mut epoch);
        assert_eq!(
            host.calls,
            vec!["save:rejected", "save:30", "load:30"]
        );
        assert_eq!(stats.rejected_saves, 1);
        assert_eq!(stats.refused_loads, 0);
        assert_eq!(stats.loads, 1);
        assert_eq!(stats.accepted_saves, vec![1]);
        assert_eq!(host.live, 30);
        assert_eq!(epoch, 1);
    }

    #[test]
    fn quick_autorepeat_and_duplicate_edges_add_no_action() {
        let mut input = quick_input(gwe_input::BindingMap::defaults());
        input.feed(&quick_key(Key::F5, true, false));
        input.feed(&quick_key(Key::F5, true, true));
        input.feed(&quick_key(Key::F5, true, false));
        let quick = input.quick_actions();
        assert_eq!(
            quick.events.len(),
            1,
            "one physical press, one action: {:?}",
            quick.events
        );
        assert_eq!(quick.events[0].action, save_ui::QuickAction::Save);
        let first_seq = quick.events[0].seq;
        input.end_frame();
        // Release, spurious auto-repeat without a held key, then a new press.
        input.feed(&quick_key(Key::F5, false, false));
        input.end_frame();
        input.feed(&quick_key(Key::F5, true, true));
        assert!(input.quick_actions().is_empty());
        input.end_frame();
        input.feed(&quick_key(Key::F5, true, false));
        let quick = input.quick_actions();
        assert_eq!(quick.events.len(), 1);
        assert_eq!(quick.events[0].action, save_ui::QuickAction::Save);
        assert!(quick.events[0].seq > first_seq, "a new press gets a new event number");
        input.end_frame();
    }

    #[test]
    fn quick_stale_epoch_presses_are_dropped_and_new_epoch_presses_run() {
        let mut host = Plan70QuickHost::new(7, Some(3));
        // A press recorded in an older world epoch (before the current load).
        let stale = [save_ui::QuickActionEvent {
            action: save_ui::QuickAction::Save,
            seq: 0,
            epoch: 0,
        }];
        let mut epoch = 2u64;
        let stats = save_ui::run_quick_actions(&mut host, &stale, &mut epoch);
        assert_eq!(stats.stale, 1);
        assert!(
            host.calls.is_empty(),
            "a stale press does not touch the world or the slot"
        );
        assert_eq!(epoch, 2);
        // A press after the load is recorded in the new epoch and runs.
        let mut input = quick_input(gwe_input::BindingMap::defaults());
        input.set_quick_epoch(2);
        input.feed(&quick_key(Key::F9, true, false));
        let quick = input.quick_actions();
        assert_eq!(quick.events[0].epoch, 2);
        let stats = save_ui::run_quick_actions(&mut host, &quick.events, &mut epoch);
        assert_eq!(stats.loads, 1);
        assert_eq!(host.live, 3);
        assert_eq!(epoch, 3);
        // The next press is stamped with the epoch the load published.
        input.end_frame();
        input.feed(&quick_key(Key::F9, false, false));
        input.set_quick_epoch(epoch);
        input.feed(&quick_key(Key::F5, true, false));
        let quick = input.quick_actions();
        assert_eq!(quick.events[0].epoch, 3);
        let stats = save_ui::run_quick_actions(&mut host, &quick.events, &mut epoch);
        assert_eq!(stats.accepted_saves, vec![1]);
        assert_eq!(host.calls, vec!["load:3", "save:3"]);
        assert_eq!(epoch, 3, "a save publishes no new epoch");
    }

    #[test]
    fn quick_presses_in_later_frames_keep_their_order_with_simulation_steps() {
        let mut input = quick_input(gwe_input::BindingMap::defaults());
        let mut host = Plan70QuickHost::new(1, Some(0));
        let mut epoch = 0u64;
        // Frame 1: F5 captures the live value 1.
        input.feed(&quick_key(Key::F5, true, false));
        let stats = quick_frame_actions(&mut input, &mut host, &mut epoch);
        assert_eq!(stats.accepted_saves, vec![1]);
        assert_eq!(host.calls, vec!["save:1"]);
        // Five simulation steps (frame boundaries) pass with no new press:
        // the release and the steps add no action.
        input.feed(&quick_key(Key::F5, false, false));
        for _ in 0..5 {
            input.end_frame();
        }
        assert!(
            input.quick_actions().is_empty(),
            "no press across the simulation steps"
        );
        host.live = 99;
        // The next frame: F9 loads the value saved in frame 1, not the live 99.
        input.feed(&quick_key(Key::F9, true, false));
        let stats = quick_frame_actions(&mut input, &mut host, &mut epoch);
        assert_eq!(stats.loads, 1);
        assert_eq!(host.live, 1);
        assert_eq!(host.calls, vec!["save:1", "load:1"]);
        // Zero simulation steps: F5 and F9 in the very next frame interval.
        input.feed(&quick_key(Key::F9, false, false));
        input.end_frame();
        host.live = 42;
        input.feed(&quick_key(Key::F5, true, false));
        input.feed(&quick_key(Key::F9, true, false));
        let stats = quick_frame_actions(&mut input, &mut host, &mut epoch);
        assert_eq!(stats.accepted_saves, vec![2]);
        assert_eq!(stats.loads, 1);
        assert_eq!(host.live, 42);
        assert_eq!(host.slot, Some(42));
        assert_eq!(host.calls, vec!["save:1", "load:1", "save:42", "load:42"]);
    }

    #[test]
    fn input_edges_are_device_local_ordered_and_cancelled_on_leave() {
        let mut map = gwe_input::BindingMap::defaults();
        map.rebind(ActionId::Pause, 0, gwe_input::Binding::parse("Mouse3").unwrap(), Context::Gameplay);
        map.rebind(ActionId::QuickSave, 0, gwe_input::Binding::parse("WheelUp").unwrap(), Context::Gameplay);
        let mut input = quick_input(map);
        for i in 0..10 {
            input.feed(&InputEvent::MouseWheel { delta_y: -0.1 });
            assert_eq!(input.quick_actions().events.len(), usize::from(i == 9));
            input.end_frame();
        }
        input.feed(&InputEvent::MouseWheel { delta_y: -2.0 });
        assert_eq!(input.quick_actions().events.len(), 2);
        input.feed(&InputEvent::MouseButton { button: MouseButton::Back, pressed: true });
        assert!(input.input.pressed_now().contains(&ActionId::Pause));
        input.feed(&quick_key(Key::KeyW, true, false));
        assert!(!input.input.pressed_now().contains(&ActionId::Pause));
        input.clear();
        for _ in 0..2 {
            for pressed in [true, false] {
                input.feed(&InputEvent::MouseButton { button: MouseButton::Left, pressed });
                input.feed(&quick_key(Key::Space, pressed, false));
            }
        }
        input.feed(&quick_key(Key::KeyR, true, false));
        for _ in 0..2 {
            assert!(input.input().jump);
            assert!(frame_weapon_input(&input, true, false, false).fire);
            input.end_frame();
        }
        assert!(frame_weapon_input(&input, true, false, false).reload);
        input.clear();
        assert!(!frame_weapon_input(&input, true, false, false).reload);
        assert!(!input.input().jump);
    }

    /// Plan 75 M3: an open HUD inventory panel blocks gameplay input.
    #[test]
    fn open_hud_inventory_blocks_weapon_and_gameplay_input_until_closed() {
        use ui_router::HostPanels;
        let open = HostPanels {
            console: false,
            hud_inventory: true,
            dialog: false,
        };
        let closed = HostPanels::default();
        let mut input = quick_input(gwe_input::BindingMap::defaults());
        // Reproduction of the pre-fix path: a captured LMB press fed straight
        // into the action state (main.rs used to do this while the HUD
        // inventory panel was open) makes the weapon fire in the same frame.
        let mut direct = quick_input(gwe_input::BindingMap::defaults());
        direct.set_context(Context::Gameplay);
        direct.feed(&InputEvent::MouseButton {
            button: MouseButton::Left,
            pressed: true,
        });
        assert!(
            frame_weapon_input(&direct, true, false, false).fire,
            "the ungated path reaches the weapon (the bug)"
        );
        // Inventory open: Fire (LMB), Reload (R), Interact (E), move (W) and
        // the wheel never reach the action state or the weapon.
        assert!(!feed_gameplay_input(
            &mut input,
            open,
            &InputEvent::MouseButton {
                button: MouseButton::Left,
                pressed: true,
            }
        ));
        assert!(!feed_gameplay_input(
            &mut input,
            open,
            &quick_key(Key::KeyR, true, false)
        ));
        assert!(!feed_gameplay_input(
            &mut input,
            open,
            &quick_key(Key::KeyE, true, false)
        ));
        assert!(!feed_gameplay_input(
            &mut input,
            open,
            &quick_key(Key::KeyW, true, false)
        ));
        assert!(!feed_gameplay_input(
            &mut input,
            open,
            &InputEvent::MouseWheel { delta_y: 1.0 }
        ));
        assert!(!input.just_pressed(ActionId::Fire));
        assert!(!input.just_pressed(ActionId::Reload));
        assert!(!input.just_pressed(ActionId::Interact));
        assert!(!input.held(ActionId::MoveForward));
        assert_eq!(
            frame_weapon_input(&input, true, false, open.blocks_gameplay()),
            weapon_app::WeaponInput::default(),
            "the weapon gets no Fire / Reload edge while the panel is open"
        );
        assert_eq!(input.input(), player::PlayerInput::default());
        input.end_frame();
        // Inventory closed: the same events reach the game again and the
        // weapon sees exactly one Fire / Reload edge per press.
        assert!(feed_gameplay_input(
            &mut input,
            closed,
            &InputEvent::MouseButton {
                button: MouseButton::Left,
                pressed: true,
            }
        ));
        let fire = frame_weapon_input(&input, true, false, closed.blocks_gameplay());
        assert!(fire.fire && !fire.reload);
        input.end_frame();
        assert!(feed_gameplay_input(
            &mut input,
            closed,
            &quick_key(Key::KeyR, true, false)
        ));
        let reload = frame_weapon_input(&input, true, false, closed.blocks_gameplay());
        assert!(reload.reload && !reload.fire);
        input.end_frame();
        assert!(feed_gameplay_input(
            &mut input,
            closed,
            &quick_key(Key::KeyW, true, false)
        ));
        assert_eq!(input.input().forward, 1.0, "movement works after closing");
        // The gate itself: any of the host panels blocks gameplay input, the
        // default (nothing open) does not.
        assert!(!HostPanels::default().blocks_gameplay());
        for panels in [
            HostPanels {
                console: true,
                ..HostPanels::default()
            },
            HostPanels {
                hud_inventory: true,
                ..HostPanels::default()
            },
            HostPanels {
                dialog: true,
                ..HostPanels::default()
            },
        ] {
            assert!(panels.blocks_gameplay());
            assert!(!feed_gameplay_input(
                &mut input,
                panels,
                &quick_key(Key::KeyR, true, false)
            ));
        }
    }

    #[test]
    fn window_requested_without_window_is_not_success() {
        // `--play` / `--free-cam` are windowed scenarios: when the window is
        // requested but never created/resumed the run must fail with a named
        // stage, not exit as a silent success.
        for args in [&["--play"][..], &["--free-cam"][..]] {
            let cfg = parse(args).expect("mode flags parse");
            let scenario = RunScenario::from_config(&cfg);
            assert_eq!(scenario, RunScenario::Windowed, "{args:?}");
            assert!(scenario.requires_window(), "{args:?}");
            let err = run_outcome(scenario, false, None)
                .expect_err("window requested without a window must not succeed");
            assert!(err.contains("window-resume"), "{err}");
            assert!(err.contains("windowed"), "{err}");
            assert!(run_outcome(scenario, true, None).is_ok());
        }

        // `--headless` is a different scenario: it never requires a window.
        let headless = parse(&["--headless"]).expect("headless");
        let scenario = RunScenario::from_config(&headless);
        assert_eq!(scenario, RunScenario::Headless);
        assert!(!scenario.requires_window());
        assert_eq!(scenario.as_str(), "headless");
        assert!(run_outcome(scenario, false, None).is_ok());

        // A recorded failure (create/surface/init/level/first frame) always
        // wins over the window state and keeps its own stage text.
        assert_eq!(
            run_outcome(RunScenario::Windowed, true, Some("surface: boom".to_owned())),
            Err("surface: boom".to_owned())
        );
        assert_eq!(
            run_outcome(RunScenario::Windowed, false, Some("window-create: no display".to_owned())),
            Err("window-create: no display".to_owned())
        );
    }

    // ---- Plan 90 (90A): exit-save policy (L1) and run outcome (L2) --------

    fn exit_test_root(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("gwe-90a-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let level_dir = dir.join("gamedata").join("levels").join("testlevel");
        std::fs::create_dir_all(&level_dir).unwrap();
        let configs = dir.join("gamedata").join("configs");
        std::fs::create_dir_all(&configs).unwrap();
        std::fs::write(level_dir.join("level.geom"), b"geom-v1").unwrap();
        std::fs::write(level_dir.join("level.cform"), b"cform-v1").unwrap();
        std::fs::write(level_dir.join("level.ltx"), b"[level]\nname = testlevel\n").unwrap();
        std::fs::write(configs.join("system.ltx"), b"[system]\n").unwrap();
        dir
    }

    #[test]
    fn exit_save_policy_matrix_matches_the_l1_rules() {
        // A normal user exit with an established world writes the snapshot.
        for reason in [ExitReason::Normal, ExitReason::WindowClose, ExitReason::Escape] {
            assert_eq!(
                exit_save_decision(reason, true, false),
                ExitSaveDecision::Write,
                "{reason:?}"
            );
            // No presented frame yet (before/after the window, after
            // publication): the exit is a cancellation.
            match exit_save_decision(reason, false, false) {
                ExitSaveDecision::Skip(why) => assert!(why.contains("cancelled"), "{why}"),
                other => panic!("{reason:?} without a presented frame: {other:?}"),
            }
        }
        // Cancelled start and fatal error never write a new snapshot.
        for reason in [ExitReason::Cancelled, ExitReason::Fatal] {
            for established in [false, true] {
                assert!(
                    matches!(
                        exit_save_decision(reason, established, false),
                        ExitSaveDecision::Skip(_)
                    ),
                    "{reason:?} established {established}"
                );
            }
        }
        // An already handled exit save is never repeated.
        assert!(matches!(
            exit_save_decision(ExitReason::Normal, true, true),
            ExitSaveDecision::Skip(_)
        ));
        // Reason normalisation.
        assert_eq!(ExitReason::WindowClose.effective(false), ExitReason::Cancelled);
        assert_eq!(ExitReason::Escape.effective(false), ExitReason::Cancelled);
        assert_eq!(ExitReason::Normal.effective(false), ExitReason::Cancelled);
        assert_eq!(ExitReason::WindowClose.effective(true), ExitReason::WindowClose);
        assert_eq!(ExitReason::Fatal.effective(true), ExitReason::Fatal);
        assert_eq!(ExitReason::Cancelled.effective(true), ExitReason::Cancelled);
    }

    #[test]
    fn exit_save_gate_ignores_a_repeated_close() {
        let mut gate = ExitSaveGate::default();
        assert_eq!(
            gate.decide(ExitReason::WindowClose, true),
            ExitSaveDecision::Write
        );
        match gate.decide(ExitReason::WindowClose, true) {
            ExitSaveDecision::Skip(why) => assert!(why.contains("repeated close"), "{why}"),
            other => panic!("repeated close must not write: {other:?}"),
        }
        let mut cancelled = ExitSaveGate::default();
        match cancelled.decide(ExitReason::WindowClose, false) {
            ExitSaveDecision::Skip(why) => assert!(why.contains("cancelled"), "{why}"),
            other => panic!("cancel before the first frame must not write: {other:?}"),
        }
    }

    #[test]
    fn exit_save_paths_keep_the_existing_slot_on_cancel_and_fatal_and_write_on_normal() {
        let root = exit_test_root("exit-save");
        let cvars = cvars_app::new_registry();
        let inputs = save_app::SaveInputs {
            renderer: None,
            props: None,
            sim: None,
            player: None,
            items: None,
            ui_lua: None,
            cvars: &cvars,
        };
        let mut store = save_app::SaveStore::new(&root.to_string_lossy(), Some("testlevel"));
        // An existing correct slot from an earlier run.
        cvars_app::lock(&cvars).set("r_weather_hour", "7").unwrap();
        let first = save_app::save_to_slot(&mut store, "close90", &inputs).expect("initial slot");
        assert!(first.bytes > 0);
        let before = store.slot_manager().load_bytes("close90").unwrap();
        assert!(!before.is_empty());

        // Cancel before the window / between window and first frame / after
        // publication without a presented frame, plus fatal errors: no new
        // snapshot, the existing slot stays byte-identical.
        for (reason, established) in [
            (ExitReason::Escape, false),
            (ExitReason::WindowClose, false),
            (ExitReason::Normal, false),
            (ExitReason::Cancelled, true),
            (ExitReason::Fatal, true),
        ] {
            cvars_app::lock(&cvars).set("r_weather_hour", "13").unwrap();
            let mut gate = ExitSaveGate::default();
            let decision = gate.decide(reason, established);
            assert!(
                matches!(decision, ExitSaveDecision::Skip(_)),
                "{reason:?} established {established} -> {decision:?}"
            );
            let outcome = run_exit_save(&mut store, Some("close90"), &inputs, &decision);
            assert!(outcome.report.is_none(), "{reason:?}");
            assert!(outcome.skipped.is_some(), "{reason:?}");
            assert!(outcome.error.is_none(), "{reason:?}");
            let now = store.slot_manager().load_bytes("close90").unwrap();
            assert_eq!(now.len(), before.len(), "{reason:?}");
            assert_eq!(
                now, before,
                "{reason:?}: the existing slot must stay byte-identical"
            );
        }

        // Normal export with an established world writes as before.
        let mut gate = ExitSaveGate::default();
        let decision = gate.decide(ExitReason::Normal, true);
        assert_eq!(decision, ExitSaveDecision::Write);
        let written = run_exit_save(&mut store, Some("close90"), &inputs, &decision);
        let report = written.report.expect("normal export writes the slot");
        assert!(report.bytes > 0);
        let after_write = store.slot_manager().load_bytes("close90").unwrap();
        assert_ne!(after_write, before, "normal export replaces the slot");

        // Repeated Close: the gate refuses a second write, the slot written
        // above is not replaced again.
        cvars_app::lock(&cvars).set("r_weather_hour", "21").unwrap();
        let repeated = gate.decide(ExitReason::WindowClose, true);
        assert!(matches!(repeated, ExitSaveDecision::Skip(_)), "{repeated:?}");
        let repeated_outcome = run_exit_save(&mut store, Some("close90"), &inputs, &repeated);
        assert!(repeated_outcome.report.is_none());
        assert_eq!(
            store.slot_manager().load_bytes("close90").unwrap(),
            after_write,
            "a repeated close must not write the slot again"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn exit_save_bounded_flush_gives_up_on_a_slow_disk() {
        let root = exit_test_root("bounded-flush");
        let cvars = cvars_app::new_registry();
        let inputs = save_app::SaveInputs {
            renderer: None,
            props: None,
            sim: None,
            player: None,
            items: None,
            ui_lua: None,
            cvars: &cvars,
        };
        let mut store = save_app::SaveStore::new(&root.to_string_lossy(), Some("testlevel"));
        store.slot_io().set_hooks(gwe_save::IoHooks {
            write_delay: std::time::Duration::from_millis(400),
            fail_before_rename: false,
        });
        cvars_app::lock(&cvars).set("r_weather_hour", "7").unwrap();
        let _job = save_app::submit_save(
            &mut store,
            save_app::AUTOSAVE_SLOT,
            &inputs,
            gwe_save::SaveKind::Autosave,
        )
        .expect("queued autosave");
        let started = Instant::now();
        let (_stats, pending) = store.flush_saves_bounded(std::time::Duration::from_millis(20));
        let waited = started.elapsed();
        assert!(!pending.is_empty(), "the bounded wait reports pending writes");
        assert!(pending.iter().any(|slot| slot == save_app::AUTOSAVE_SLOT));
        assert!(
            waited.as_millis() < 350,
            "the bounded wait must return without waiting for the 400 ms write: {waited:?}"
        );
        // Cleanup: the accepted write still finishes normally.
        store.flush_saves();
        assert_eq!(store.pending_saves(), 0);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn run_requirements_are_strict_for_a_requested_level_or_game_mode() {
        // The review 90 L2 reproduction: an invalid level with --play --sim.
        let review = parse(&[
            "--level",
            "invalid_level_90",
            "--play",
            "--sim",
            "--sim-agents",
            "32",
            "--headless",
            "--frames",
            "2",
        ])
        .expect("review args");
        let req = RunRequirements::from_config(&review);
        assert!(req.strict);
        assert!(req.game_mode);
        assert!(!req.allow_fallback);
        assert_eq!(req.requested_level_label().as_deref(), Some("invalid_level_90"));
        assert_eq!(missing_level_action(&req), MissingLevelAction::StrictFailure);
        assert_eq!(STRICT_LEVEL_EXIT_CODE, 2);

        for args in [
            vec!["--level", "labx8"],
            vec!["--play"],
            vec!["--sim"],
            vec!["--free-cam"],
            vec!["--save", "slot1"],
            vec!["--load", "slot1"],
        ] {
            let cfg = parse(&args).expect("args");
            let req = RunRequirements::from_config(&cfg);
            assert!(req.strict, "{args:?} must be strict");
            assert_eq!(
                missing_level_action(&req),
                MissingLevelAction::StrictFailure,
                "{args:?}"
            );
        }

        // `--test-scene`: deliberate diagnostic scene.
        let test_scene = parse(&["--test-scene", "--play"]).expect("test scene");
        let req = RunRequirements::from_config(&test_scene);
        assert!(!req.strict);
        assert!(req.diagnostic_scene);
        assert_eq!(req.requested_level_label(), None);

        // Explicit opt-out: fallback is allowed and reported in the outcome.
        let fallback = parse(&["--level", "invalid_level_90", "--play", "--allow-fallback"])
            .expect("allow fallback");
        let req = RunRequirements::from_config(&fallback);
        assert!(req.allow_fallback);
        assert!(!req.strict);
        assert_eq!(missing_level_action(&req), MissingLevelAction::DiagnosticFallback);

        // Bare render-only run keeps the diagnostic fallback with outcome=fallback.
        let bare = parse(&["--headless", "--frames", "1"]).expect("bare render");
        let req = RunRequirements::from_config(&bare);
        assert!(!req.strict);
        assert_eq!(missing_level_action(&req), MissingLevelAction::DiagnosticFallback);
        assert_eq!(req.requested_level_label().as_deref(), Some("default"));
    }

    #[test]
    fn run_outcome_line_has_all_fields_and_distinguishes_outcomes() {
        let cfg = parse(&["--level", "labx8", "--play", "--sim"]).expect("args");
        let req = RunRequirements::from_config(&cfg);
        let status = RunStatus {
            travel_level: None,
            frames_presented: 55,
            player: true,
            sim: true,
            lua: false,
            exit_reason: Some(ExitReason::Normal),
        };
        let line = RunOutcomeLine {
            requested_level: req.requested_level_label(),
            actual_level: Some("labx8".to_string()),
            fallback_reason: None,
            player: status.player,
            sim: status.sim,
            lua: status.lua,
            frame_count: status.frames_presented,
            outcome: final_run_outcome(false, false, status.exit_reason),
        }
        .line();
        assert!(line.starts_with("run-outcome: {"), "{line}");
        assert!(line.ends_with('}'), "{line}");
        for needle in [
            "\"requested_level\":\"labx8\"",
            "\"actual_level\":\"labx8\"",
            "\"fallback_reason\":null",
            "\"player\":true",
            "\"sim\":true",
            "\"lua\":false",
            "\"frame_count\":55",
            "\"outcome\":\"ok\"",
        ] {
            assert!(line.contains(needle), "{needle} missing in {line}");
        }

        // Outcome values.
        assert_eq!(final_run_outcome(false, false, status.exit_reason), RunOutcomeKind::Ok);
        assert_eq!(
            final_run_outcome(false, true, status.exit_reason),
            RunOutcomeKind::Fallback
        );
        assert_eq!(
            final_run_outcome(false, false, Some(ExitReason::Cancelled)),
            RunOutcomeKind::Cancelled
        );
        assert_eq!(final_run_outcome(true, false, None), RunOutcomeKind::Fatal);
        assert_eq!(
            final_run_outcome(false, true, Some(ExitReason::Fatal)),
            RunOutcomeKind::Fatal
        );
        assert_eq!(RunOutcomeKind::Ok.as_str(), "ok");
        assert_eq!(RunOutcomeKind::Fallback.as_str(), "fallback");
        assert_eq!(RunOutcomeKind::Cancelled.as_str(), "cancelled");
        assert_eq!(RunOutcomeKind::Fatal.as_str(), "fatal");

        // Fallback report: actual_level null, escaped fallback_reason.
        let fallback_line = RunOutcomeLine {
            requested_level: Some("invalid_level_90".to_string()),
            actual_level: None,
            fallback_reason: Some("level not found: \"x\"\n".to_string()),
            player: false,
            sim: false,
            lua: true,
            frame_count: 2,
            outcome: RunOutcomeKind::Fallback,
        }
        .line();
        assert!(fallback_line.contains("\"requested_level\":\"invalid_level_90\""), "{fallback_line}");
        assert!(fallback_line.contains("\"actual_level\":null"), "{fallback_line}");
        assert!(
            fallback_line.contains("\"fallback_reason\":\"level not found: \\\"x\\\"\\n\""),
            "{fallback_line}"
        );
        assert!(fallback_line.contains("\"frame_count\":2"), "{fallback_line}");
        assert!(fallback_line.contains("\"outcome\":\"fallback\""), "{fallback_line}");
    }
}


// Publish the saved clock alongside the owner frame. Never sample wall time
// while an authoritative world is paused or has no new presentation.
fn campaign_stamp(rt: &sim_app::SimRuntime) -> (u64, u128) {
    let time = rt.sim.campaign_time().expect("nonzero simulation frequency");
    (rt.world_epoch(), u128::from(time.day) * 86_400_000 + u128::from(time.day_ms))
}

#[derive(Default)]
struct CampaignWeather(Option<(u64, u128)>);

impl CampaignWeather {
    fn advance(&mut self, now: Option<(u64, u128)>, fallback: f32) -> f32 {
        let old = std::mem::replace(&mut self.0, now);
        match (old, now) {
            (_, None) => fallback,
            (Some((a, start)), Some((b, end))) if a == b => end.saturating_sub(start) as f32 / 1000.,
            _ => 0.,
        }
    }
}

#[test]
fn campaign_weather_follows_publication_and_rebases_on_load() {
    let mut w = CampaignWeather::default();
    assert_eq!(w.advance(None, 0.1), 0.1);
    assert_eq!(w.advance(Some((1, 86_399_500)), 0.1), 0.);
    assert_eq!(w.advance(Some((1, 86_400_500)), 0.1), 1.);
    assert_eq!(w.advance(Some((1, 86_400_500)), 0.1), 0.);
    assert_eq!(w.advance(Some((2, 200_000_000)), 0.1), 0.);
}

/// Bound reconfiguration loops even if each replacement succeeds but cannot present.
#[derive(Default)]
struct SurfaceRetry {
    used: bool,
    good_frames: u8,
    timeouts: u8,
}

impl SurfaceRetry {
    fn device_loss(&mut self, error: &RhiError) -> bool {
        matches!(error, RhiError::Backend(reason) if reason.starts_with("GPU device lost: ")) && self.take()
    }

    fn take(&mut self) -> bool {
        if self.used { return false; }
        self.used = true;
        self.good_frames = 0;
        true
    }

    // Give transient stalls time to clear. After a sustained timeout, try
    // the same bounded recovery as a lost surface. A second sustained stall
    // backs off until the desktop can present again, preserving the world.
    fn timeout_delay(&mut self, timeout: bool) -> Option<u64> {
        if !timeout {
            self.timeouts = 0;
            return Some(250);
        }
        self.good_frames = 0;
        self.timeouts = self.timeouts.saturating_add(1);
        if self.timeouts < 60 {
            return Some(16);
        }
        if self.take() {
            self.timeouts = 0;
            return None;
        }
        Some(250)
    }

    fn presented(&mut self) {
        self.timeouts = 0;
        if self.used {
            self.good_frames += 1;
            if self.good_frames == 60 { self.used = false; }
        }
    }
}

#[test]
fn surface_retry_requires_stable_presentation() {
    let mut retry = SurfaceRetry::default();
    assert!(retry.take());
    assert!(!retry.take());
    for _ in 0..59 { retry.presented(); }
    assert!(!retry.take());
    retry.presented();
    assert!(retry.take());
    assert!(!retry.take());
}

#[test]
fn prolonged_timeouts_recover_once_then_back_off_until_stable() {
    let mut retry = SurfaceRetry::default();
    for _ in 0..59 { assert_eq!(retry.timeout_delay(true), Some(16)); }
    assert_eq!(retry.timeout_delay(false), Some(250));
    for _ in 0..59 { assert_eq!(retry.timeout_delay(true), Some(16)); }
    assert_eq!(retry.timeout_delay(true), None);
    for _ in 0..59 { retry.presented(); }
    for _ in 0..59 { assert_eq!(retry.timeout_delay(true), Some(16)); }
    for _ in 0..300 { assert_eq!(retry.timeout_delay(true), Some(250)); }
    retry.presented();
    assert!(!retry.take());
    for _ in 0..59 { retry.presented(); }
    assert!(retry.take());
}

#[test]
fn gpu_recovery_is_bounded_and_excludes_validation_errors() {
    let mut retry = SurfaceRetry::default();
    let loss = RhiError::Backend("GPU device lost: removed".into());
    assert!(!retry.device_loss(&RhiError::Backend("shader validation".into())));
    assert!(!retry.device_loss(&RhiError::SurfaceTimeout));
    assert!(retry.device_loss(&loss));
    for _ in 0..59 { retry.presented(); }
    assert!(!retry.device_loss(&loss));
    retry.presented();
    assert!(retry.device_loss(&loss));
}

#[cfg(test)]
static GPU_PROBE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
#[cfg(test)]
static GPU_PRESENTED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

#[cfg(windows)]
#[test]
#[ignore = "run alone with gwe-platform-winit/lifecycle-probe, Vulkan and game data"]
fn window_gpu_recovery_factory() {
    let root = std::env::var("GWE_TEST_ROOT").unwrap();
    let shaders = std::env::var("GWE_TEST_SHADERS").unwrap();
    let args: Vec<String> = [
        "--root", &root, "--windowed", "--level", "factory",
        "--shader-dir", &shaders, "--backend", "vulkan", "--play",
        "--weapon", "wpn_m4_ru556", "--weapon-scope", "acog",
        "--weapon-laser", "lsa_1", "--laser", "--deferred", "--viewmodel-aim",
        "--clouds", "rts", "--sim", "--sim-agents", "1000",
        "--sim-render", "32", "--net-auto-move", "--frames", "90",
    ].into_iter().map(str::to_owned).collect();
    startup::mark("start");
    let cfg = parse_args_from(args.iter().cloned(), None).unwrap();
    GPU_PROBE.store(true, std::sync::atomic::Ordering::Relaxed);
    run_configured(cfg, args);
    assert!(GPU_PRESENTED.load(std::sync::atomic::Ordering::Relaxed));
}

#[cfg(test)]
static GPU_TRAVEL: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
#[cfg(test)]
static GPU_RESTAGED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
#[cfg(test)]
static GPU_PLAYED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
#[cfg(test)]
static GPU_COMMITTED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

#[cfg(windows)]
#[test]
#[ignore = "run alone with gwe-platform-winit/lifecycle-probe, Vulkan and game data"]
fn window_gpu_recovery_during_travel() {
    let root = std::env::var("GWE_TEST_ROOT").unwrap();
    let shaders = std::env::var("GWE_TEST_SHADERS").unwrap();
    let args: Vec<String> = [
        "--root", &root, "--windowed", "--level", "l01_escape",
        "--shader-dir", &shaders, "--backend", "vulkan", "--play",
        "--sim", "--sim-agents", "1000", "--sim-render", "32",
        "--level-transitions", "--net-auto-move", "--details", "off",
        "--cvar", "world_preload_neighbors=0", "--frames", "30000",
    ].into_iter().map(str::to_owned).collect();
    startup::mark("start");
    let cfg = parse_args_from(args.iter().cloned(), None).unwrap();
    GPU_TRAVEL.store(true, std::sync::atomic::Ordering::Relaxed);
    run_configured(cfg, args);
    assert!(GPU_COMMITTED.load(std::sync::atomic::Ordering::Relaxed));
    assert!(GPU_PLAYED.load(std::sync::atomic::Ordering::Relaxed));
    assert!(GPU_PRESENTED.load(std::sync::atomic::Ordering::Relaxed));
}
