//! GWE spike application: CLI, headless offscreen renderer and winit window
//! mode with multi-camera rendering, screenshot readback and timing report.
//!
//! With `--root` the app loads a real level (`level.geom` + `level.cform` +
//! a real DDS texture) through `gwe-assets` / `gwe-assets-xray` and renders it;
//! `--test-scene` (or a failed load) keeps the procedural cube test scene.

mod level;

use std::cell::RefCell;
use std::collections::HashSet;
use std::path::Path;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Instant;

use gwe_platform::{Flow, InputEvent, Key, Platform, PlatformEvent, SharedWindow, WindowDesc, WindowRef};
use gwe_platform_winit::WinitPlatform;
use gwe_profiler::ProfileMode;
use gwe_render::{animate_default_views, animate_views, Renderer, RendererConfig, ViewId};
use gwe_rhi as rhi;
use gwe_rhi::{Capabilities, Device, DeviceDesc, RhiError, RhiInstance, TextureData};
use gwe_rhi_wgpu::WgpuInstance;

const DEFAULT_ROOT: &str = r"D:\Games\GlobalWarRust";

#[derive(Clone, Debug)]
struct Config {
    root: String,
    /// Level name to load; `None` = default (`factory`, else first level).
    level: Option<String>,
    frames: u64,
    width: u32,
    height: u32,
    screenshot: Option<String>,
    headless: bool,
    vsync: bool,
    /// Skip asset loading and draw the procedural cube test scene.
    test_scene: bool,
    /// Profiling mode (`--profile` / `GWE_PROFILE`, default `off`).
    profile: ProfileMode,
    /// Path of the JSON metrics dump written on exit (`--metrics-out`).
    metrics_out: Option<String>,
    /// Log filter (`--log-level`, env `RUST_LOG` overrides it when set).
    log_level: Option<String>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            root: DEFAULT_ROOT.to_string(),
            level: None,
            frames: 0,
            width: 1280,
            height: 720,
            screenshot: None,
            headless: false,
            vsync: true,
            test_scene: false,
            profile: ProfileMode::Off,
            metrics_out: None,
            log_level: None,
        }
    }
}

fn print_help() {
    println!("gwe — GlobalWar Engine render spike (multi-camera, FrameGraph v0)\n");
    println!("Usage: gwe [OPTIONS]");
    println!("  --root <path>        game data root (default: {DEFAULT_ROOT})");
    println!("  --level <name>       level to load (default: factory, else first level)");
    println!("  --test-scene         render the procedural cube test scene (no assets)");
    println!("  --frames N           render N frames then exit (0 = unlimited, default 0)");
    println!("  --width W            primary width in pixels (default 1280)");
    println!("  --height H           primary height in pixels (default 720)");
    println!("  --screenshot <file>  save the last Primary frame as PNG");
    println!("  --headless           render offscreen without a window");
    println!("  --no-vsync           disable vertical sync (window mode)");
    println!("  --profile <mode>     profiling mode: off|metrics|tracy|all (default off, env GWE_PROFILE)");
    println!("  --metrics-out <path> write CPU zone / GPU pass metrics as JSON on exit");
    println!("  --log-level <level>  log filter: error|warn|info|debug|trace (env RUST_LOG overrides)");
    println!("  --help               show this help");
}

/// Parses `--log-level` values.
fn parse_log_level(text: &str) -> Option<String> {
    let level = text.trim().to_ascii_lowercase();
    match level.as_str() {
        "error" | "warn" | "info" | "debug" | "trace" => Some(level),
        _ => None,
    }
}

fn parse_args() -> Result<Config, String> {
    let mut cfg = Config::default();
    let mut profile_given = false;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        let mut next = |name: &str| -> Result<String, String> {
            args.next().ok_or_else(|| format!("missing value for {name}"))
        };
        match arg.as_str() {
            "--root" => cfg.root = next("--root")?,
            "--level" => cfg.level = Some(next("--level")?),
            "--test-scene" => cfg.test_scene = true,
            "--frames" => {
                cfg.frames = next("--frames")?
                    .parse()
                    .map_err(|e| format!("bad --frames: {e}"))?
            }
            "--width" => {
                cfg.width = next("--width")?
                    .parse()
                    .map_err(|e| format!("bad --width: {e}"))?
            }
            "--height" => {
                cfg.height = next("--height")?
                    .parse()
                    .map_err(|e| format!("bad --height: {e}"))?
            }
            "--screenshot" => cfg.screenshot = Some(next("--screenshot")?),
            "--headless" => cfg.headless = true,
            "--no-vsync" => cfg.vsync = false,
            "--profile" => {
                let value = next("--profile")?;
                cfg.profile = ProfileMode::parse(&value).ok_or_else(|| {
                    format!("bad --profile: {value} (expected off|metrics|tracy|all)")
                })?;
                profile_given = true;
            }
            "--metrics-out" => cfg.metrics_out = Some(next("--metrics-out")?),
            "--log-level" => {
                let value = next("--log-level")?;
                cfg.log_level = Some(
                    parse_log_level(&value)
                        .ok_or_else(|| format!("bad --log-level: {value}"))?,
                );
            }
            "--help" | "-h" => {
                print_help();
                std::process::exit(0);
            }
            other => return Err(format!("unknown argument: {other}")),
        }
    }
    // `GWE_PROFILE` is the default source of the mode; `--profile` wins.
    if !profile_given {
        if let Ok(value) = std::env::var("GWE_PROFILE") {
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
    if cfg.width == 0 || cfg.height == 0 {
        return Err("width/height must be > 0".to_string());
    }
    Ok(cfg)
}

/// Initializes `env_logger`: `--log-level` is the default filter, an explicit
/// `RUST_LOG` environment variable takes priority.
fn init_logging(log_level: Option<&str>) {
    let default_filter = log_level.unwrap_or("info");
    let _ = env_logger::Builder::from_env(env_logger::Env::default().default_filter_or(default_filter))
        .format_timestamp_millis()
        .try_init();
    log::debug!("logging initialized (filter {default_filter})");
}

fn rerr(e: RhiError) -> String {
    format!("RHI error: {e}")
}

fn format_caps(caps: &Capabilities) -> String {
    format!(
        "parallel_encoding={} multi_view={} rt={} mesh_shaders={} bindless={} compute={} timestamps={} gpu_timestamps={} max_color_attachments={}",
        caps.parallel_encoding,
        caps.multi_view,
        caps.rt,
        caps.mesh_shaders,
        caps.bindless,
        caps.compute_shaders,
        caps.timestamp_queries,
        caps.gpu_timestamps,
        caps.max_color_attachments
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

fn print_summary(device: &dyn Device, renderer: &Renderer, frames_done: u64, wall_ms: f64) {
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
            "world: {} vertices | {} indices | {} triangles | texture {}x{}",
            w.vertices, w.indices, w.triangles, w.texture_width, w.texture_height
        );
    }
    println!(
        "frames: {} | avg frame CPU {:.3} ms | avg encode CPU (max view chain) {:.3} ms | avg submit {:.3} ms | wall {:.1} ms ({:.1} FPS)",
        frames_done,
        stats.avg_frame_cpu_ms,
        stats.avg_encode_cpu_ms,
        stats.avg_submit_ms,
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

/// Uploads the decoded level mesh/texture into the renderer and reports the
/// upload time. Returns the camera focus of the uploaded level.
fn upload_level(
    renderer: &mut Renderer,
    assets: &level::LevelAssets,
) -> Result<gwe_render::ViewFocus, String> {
    let _z = gwe_profiler::zone!("assets/upload");
    let t = Instant::now();
    let stats = renderer
        .set_world(&assets.mesh, &assets.texture)
        .map_err(rerr)?;
    let ms = t.elapsed().as_secs_f64() * 1000.0;
    println!(
        "world upload: {} vertices, {} indices ({} triangles), texture {}x{} | GPU upload {:.1} ms",
        stats.vertices,
        stats.indices,
        stats.triangles,
        stats.texture_width,
        stats.texture_height,
        ms
    );
    log::info!(
        "world '{}' uploaded to GPU in {:.1} ms: {} vertices, {} indices, texture {}x{}",
        assets.level_name,
        ms,
        stats.vertices,
        stats.indices,
        stats.texture_width,
        stats.texture_height
    );
    Ok(assets.focus)
}

fn run_headless(cfg: &Config, assets: Option<Arc<level::LevelAssets>>) -> Result<(), String> {
    let instance = WgpuInstance::new().map_err(rerr)?;
    let device: Arc<dyn Device> = Arc::from(
        instance
            .open_device(None, &DeviceDesc::default())
            .map_err(rerr)?,
    );
    log_device(&*device);
    let mut renderer = Renderer::new(
        device.clone(),
        RendererConfig {
            width: cfg.width,
            height: cfg.height,
            surface_format: None,
        },
    )
    .map_err(rerr)?;

    let focus = match &assets {
        Some(a) => Some(upload_level(&mut renderer, a)?),
        None => None,
    };
    // CPU copies are no longer needed once uploaded.
    drop(assets);

    let start = Instant::now();
    let mut frames_done = 0u64;
    loop {
        if cfg.frames > 0 && frames_done >= cfg.frames {
            break;
        }
        let _zframe = gwe_profiler::zone!("frame");
        let t = start.elapsed().as_secs_f32();
        match focus {
            Some(focus) => animate_views(renderer.views_mut(), focus, t),
            None => animate_default_views(renderer.views_mut(), t),
        }
        let report = renderer.frame(None).map_err(rerr)?;
        frames_done += 1;
        gwe_profiler::frame_mark!();
        if frames_done <= 2 || frames_done % 10 == 0 || cfg.frames == frames_done {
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
            device.poll(false);
        }
    }
    device.poll(true);
    let wall_ms = start.elapsed().as_secs_f64() * 1000.0;
    capture_screenshot(cfg, &*device, &renderer)?;
    print_summary(&*device, &renderer, frames_done, wall_ms);
    Ok(())
}

// ---------------------------------------------------------------------------
// Windowed mode (winit)
// ---------------------------------------------------------------------------

struct WindowedState {
    surface: rhi::Surface,
    device: Arc<dyn Device>,
    renderer: Renderer,
    start: Instant,
    frames_done: u64,
    /// Camera focus of the uploaded level (`None` = procedural test scene).
    focus: Option<gwe_render::ViewFocus>,
}

fn run_windowed(cfg: &Config, assets: Option<Arc<level::LevelAssets>>) -> Result<(), String> {
    let desc = WindowDesc {
        title: "GWE".to_string(),
        width: cfg.width,
        height: cfg.height,
        visible: true,
        resizable: true,
        vsync: cfg.vsync,
    };
    let cfg = cfg.clone();
    let error: Rc<RefCell<Option<String>>> = Rc::new(RefCell::new(None));
    let error_out = error.clone();
    // Level CPU data is handed over to the renderer on window resume, then
    // released.
    let level_slot: Rc<RefCell<Option<Arc<level::LevelAssets>>>> = Rc::new(RefCell::new(assets));
    let level_for_handler = level_slot.clone();
    let mut state: Option<WindowedState> = None;

    let handler = Box::new(
        move |wref: &WindowRef, event: PlatformEvent| -> Flow {
            let finish = |state: &mut Option<WindowedState>, wref: &WindowRef| -> Flow {
                if let Some(st) = state.as_ref() {
                    st.device.poll(true);
                    if let Err(e) = capture_screenshot(&cfg, &*st.device, &st.renderer) {
                        log::error!("screenshot failed: {e}");
                        *error.borrow_mut() = Some(e);
                    }
                    let wall_ms = st.start.elapsed().as_secs_f64() * 1000.0;
                    print_summary(&*st.device, &st.renderer, st.frames_done, wall_ms);
                }
                wref.request_close();
                Flow::Exit
            };

            match event {
                PlatformEvent::Resumed(window) => {
                    let result: Result<WindowedState, String> = (|| {
                        let shared = SharedWindow::new(window.clone());
                        let instance = WgpuInstance::new().map_err(rerr)?;
                        let surface = instance.create_surface(&shared).map_err(rerr)?;
                        let device: Arc<dyn Device> = Arc::from(
                            instance
                                .open_device(Some(&surface), &DeviceDesc::default())
                                .map_err(rerr)?,
                        );
                        log_device(&*device);
                        let format = device
                            .configure_surface(&surface, cfg.width, cfg.height, cfg.vsync)
                            .map_err(rerr)?;
                        log::info!(
                            "surface configured: format {:?}, {}x{}, vsync {}",
                            format,
                            cfg.width,
                            cfg.height,
                            cfg.vsync
                        );
                        let mut renderer = Renderer::new(
                            device.clone(),
                            RendererConfig {
                                width: cfg.width,
                                height: cfg.height,
                                surface_format: Some(format),
                            },
                        )
                        .map_err(rerr)?;
                        let focus = match level_for_handler.borrow_mut().take() {
                            Some(assets) => Some(upload_level(&mut renderer, &assets)?),
                            None => None,
                        };
                        Ok(WindowedState {
                            surface,
                            device,
                            renderer,
                            start: Instant::now(),
                            frames_done: 0,
                            focus,
                        })
                    })();
                    match result {
                        Ok(st) => {
                            state = Some(st);
                            window.request_redraw();
                            Flow::Continue
                        }
                        Err(e) => {
                            log::error!("windowed init failed: {e}");
                            *error.borrow_mut() = Some(e);
                            window.request_close();
                            Flow::Exit
                        }
                    }
                }
                PlatformEvent::Input(InputEvent::CloseRequested) => {
                    finish(&mut state, wref)
                }
                PlatformEvent::Input(InputEvent::Key {
                    key: Key::Escape,
                    pressed: true,
                    ..
                }) => finish(&mut state, wref),
                PlatformEvent::Input(InputEvent::Resized { width, height }) => {
                    if let Some(st) = state.as_mut() {
                        match st.device.configure_surface(&st.surface, width, height, cfg.vsync) {
                            Ok(fmt) => log::info!("surface resized: {}x{} ({:?})", width, height, fmt),
                            Err(e) => log::warn!("surface reconfigure failed: {e}"),
                        }
                    }
                    wref.request_redraw();
                    Flow::Continue
                }
                PlatformEvent::RedrawRequested => {
                    let _zframe = gwe_profiler::zone!("frame");
                    let Some(st) = state.as_mut() else {
                        return Flow::Continue;
                    };
                    let t = st.start.elapsed().as_secs_f32();
                    match st.focus {
                        Some(focus) => animate_views(st.renderer.views_mut(), focus, t),
                        None => animate_default_views(st.renderer.views_mut(), t),
                    }
                    let frame = {
                        let _zpresent = gwe_profiler::zone!("present");
                        match st.device.acquire_frame(&st.surface) {
                            Ok(f) => f,
                            Err(RhiError::SurfaceUnavailable) => {
                                // Window occluded/minimized: skip frame and retry.
                                wref.request_redraw();
                                return Flow::Continue;
                            }
                            Err(RhiError::SurfaceOutdated) => {
                                let (w, h) = wref.inner_size();
                                if let Err(e) =
                                    st.device.configure_surface(&st.surface, w, h, cfg.vsync)
                                {
                                    log::warn!("surface reconfigure failed: {e}");
                                }
                                wref.request_redraw();
                                return Flow::Continue;
                            }
                            Err(e) => {
                                log::error!("acquire_frame failed: {e}");
                                *error.borrow_mut() = Some(e.to_string());
                                return finish(&mut state, wref);
                            }
                        }
                    };
                    match st.renderer.frame(Some(frame)) {
                        Ok(_report) => {
                            st.frames_done += 1;
                            gwe_profiler::frame_mark!();
                            if cfg.frames > 0 && st.frames_done >= cfg.frames {
                                return finish(&mut state, wref);
                            }
                        }
                        Err(e) => {
                            log::error!("frame failed: {e}");
                            *error.borrow_mut() = Some(e.to_string());
                            return finish(&mut state, wref);
                        }
                    }
                    wref.request_redraw();
                    Flow::Continue
                }
                PlatformEvent::Input(_) => Flow::Continue,
                PlatformEvent::Suspended => {
                    state = None;
                    Flow::Continue
                }
            }
        },
    );

    let platform: Box<dyn Platform> = Box::new(WinitPlatform);
    platform.run(desc, handler).map_err(|e| e.to_string())?;
    let err = error_out.borrow().clone();
    if let Some(e) = err {
        // Surface creation failure (no display / GPU present) is reported to
        // the caller so it can fall back to `--headless`.
        return Err(e);
    }
    Ok(())
}

fn main() {
    let cfg = match parse_args() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("error: {e}");
            eprintln!("run with --help for usage");
            std::process::exit(2);
        }
    };
    init_logging(cfg.log_level.as_deref());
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
    let root_exists = Path::new(&cfg.root).exists();
    println!(
        "root: {} ({})",
        cfg.root,
        if root_exists { "exists" } else { "missing" }
    );

    // Real game data: decoded once on CPU here, uploaded to the GPU when the
    // renderer is created. `--test-scene` (or any load failure) keeps the
    // procedural cube test scene.
    let mut assets: Option<Arc<level::LevelAssets>> = None;
    if cfg.test_scene {
        println!("level: --test-scene — rendering the procedural test scene");
    } else {
        let _z = gwe_profiler::zone!("assets/load_level");
        match level::load(&cfg.root, cfg.level.as_deref()) {
            Ok(loaded) => {
                for line in &loaded.report {
                    println!("  {line}");
                }
                assets = Some(Arc::new(loaded));
            }
            Err(e) => {
                log::warn!("level not loaded ({e}); rendering the procedural test scene");
                println!("level: not loaded ({e}) — rendering the procedural test scene");
            }
        }
    }
    let result = if cfg.headless {
        run_headless(&cfg, assets)
    } else {
        run_windowed(&cfg, assets)
    };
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