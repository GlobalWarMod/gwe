//! Demo / micro-benchmark for the UI-4 Lua bindings (`gwe.ui.*`).
//!
//! Run in release for meaningful numbers:
//! `cargo run --release -p gwe-lua-api --bin ui_lua_bench`
//! (`--root <dir> --frames <n> --reloads <n> --clicks <n> --width <w> --height <h>`)
//!
//! Measures, against the `ui_demo` sample screen:
//! * Lua screen build (module load: script compile + tree build) — ms;
//! * first layout / cached layout — ms / µs (1920x1080 and 1280x720);
//! * first draw list build / cached draw — ms / µs;
//! * input → action → Lua callback round trip (checkbox toggles) — µs;
//! * hot reload (`LuaUi::reload_screen`, includes 1000-row list rebuild) — ms;
//! * cached frame loop (layout cache hit + draw cache hit) — µs.
//!
//! Uses `D:\Games\GlobalWarRust` (fonts from `gamedata/fonts`, screen script
//! from `gamedata/scripts/ui_demo/main.lua`) when present, otherwise a
//! temporary VFS root with the embedded sample + `DroidSans.ttf` fixture.

use std::error::Error;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Instant;

use gwe_lua_api::{LuaApi, LuaApiConfig, LuaApiError};
use gwe_ui::{FontBook, TextShaper, UiEvent, UiKey, PointerButton};

const DEFAULT_ROOT: &str = r"D:\Games\GlobalWarRust";
const SCREEN: &str = "ui_demo";
const SCREEN_VFS: &str = "scripts/ui_demo/main.lua";
const SAMPLE_SOURCE: &str = include_str!("../../../../samples/mods/ui_demo/main.lua");
const FONT_BYTES: &[u8] = include_bytes!("../../../gwe-ui/tests/fixtures/DroidSans.ttf");

struct Args {
    root: PathBuf,
    frames: usize,
    reloads: usize,
    clicks: usize,
    width: f32,
    height: f32,
}

fn print_help() {
    println!(
        "ui_lua_bench - GWE UI-4 Lua bindings demo / micro-benchmark\n\
         \n\
         USAGE:\n  ui_lua_bench [--root <dir>] [--frames <n>] [--reloads <n>] [--clicks <n>]\n\
         \x20               [--width <px>] [--height <px>] [--help]\n\
         \n\
         OPTIONS:\n\
         \x20 --root <dir>    asset root containing gamedata/ [default: {DEFAULT_ROOT}]\n\
         \x20 --frames <n>    cached frame loop iterations [default: 600]\n\
         \x20 --reloads <n>   hot reload iterations [default: 20]\n\
         \x20 --clicks <n>    click->callback iterations [default: 500]\n\
         \x20 --width/--height  logical viewport [default: 1920x1080]"
    );
}

fn parse_args() -> Result<Args, String> {
    let mut args = Args {
        root: PathBuf::from(DEFAULT_ROOT),
        frames: 600,
        reloads: 20,
        clicks: 500,
        width: 1920.0,
        height: 1080.0,
    };
    let mut iter = std::env::args().skip(1);
    while let Some(flag) = iter.next() {
        let mut value = |name: &str| -> Result<String, String> {
            iter.next().ok_or_else(|| format!("{name} expects a value"))
        };
        match flag.as_str() {
            "--root" => args.root = PathBuf::from(value("--root")?),
            "--frames" => {
                args.frames = value("--frames")?
                    .parse()
                    .map_err(|_| "--frames: invalid number".to_owned())?
            }
            "--reloads" => {
                args.reloads = value("--reloads")?
                    .parse()
                    .map_err(|_| "--reloads: invalid number".to_owned())?
            }
            "--clicks" => {
                args.clicks = value("--clicks")?
                    .parse()
                    .map_err(|_| "--clicks: invalid number".to_owned())?
            }
            "--width" => {
                args.width = value("--width")?
                    .parse()
                    .map_err(|_| "--width: invalid number".to_owned())?
            }
            "--height" => {
                args.height = value("--height")?
                    .parse()
                    .map_err(|_| "--height: invalid number".to_owned())?
            }
            "--help" | "-h" => {
                print_help();
                std::process::exit(0);
            }
            other => return Err(format!("unknown argument `{other}` (try --help)")),
        }
    }
    Ok(args)
}

fn stats_summary(label: &str, mut values: Vec<f64>, unit: &str) {
    if values.is_empty() {
        return;
    }
    values.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let n = values.len();
    let avg = values.iter().sum::<f64>() / n as f64;
    let p50 = values[(n - 1) / 2];
    let p95 = values[((n as f64 * 0.95).ceil() as usize).clamp(1, n) - 1];
    let max = values[n - 1];
    println!(
        "  {label:<28} avg {avg:>9.2}  p50 {p50:>9.2}  p95 {p95:>9.2}  max {max:>9.2} {unit}"
    );
}

fn temp_root() -> Result<PathBuf, Box<dyn Error>> {
    let base = std::env::var_os("PI_SCRATCH_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    let dir = base.join(format!("gwe-ui-lua-bench-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    let script = dir.join("gamedata").join(SCREEN_VFS);
    fs::create_dir_all(script.parent().expect("parent"))?;
    fs::write(&script, SAMPLE_SOURCE)?;
    Ok(dir)
}

fn build_shaper(root: &Path) -> TextShaper {
    let mut book = FontBook::new();
    let fonts_dir = root.join("gamedata").join("fonts");
    if fonts_dir.is_dir() {
        let _ = book.load_dir(&fonts_dir);
    }
    if book.is_empty() {
        book.add("DroidSans", FONT_BYTES.to_vec());
    }
    TextShaper::new(book)
}

fn run(args: Args) -> Result<(), Box<dyn Error>> {
    println!("== GWE UI-4 Lua bindings (gwe.ui.*) bench ==");
    let mut temp: Option<PathBuf> = None;
    let root = if args.root.join("gamedata").join(SCREEN_VFS).is_file() {
        println!("asset root: {} (has {SCREEN_VFS})", args.root.display());
        args.root.clone()
    } else {
        let dir = temp_root()?;
        println!(
            "asset root: {} (temp VFS with embedded ui_demo sample; `{}` has no {SCREEN_VFS})",
            dir.display(),
            args.root.display()
        );
        temp = Some(dir.clone());
        dir
    };

    let mut shaper = build_shaper(&root);
    println!(
        "fonts: {:?} ({})",
        shaper.fonts().families(),
        shaper.fonts().len()
    );

    let open_started = Instant::now();
    let api = LuaApi::open(&root, LuaApiConfig::new())?;
    let open_ms = open_started.elapsed().as_secs_f64() * 1e3;
    println!("LuaApi::open: {open_ms:.2} ms");

    let load_started = Instant::now();
    api.load_module_vfs(SCREEN, SCREEN_VFS)?;
    let load_ms = load_started.elapsed().as_secs_f64() * 1e3;
    let info = api
        .ui()
        .screen_info(SCREEN)
        .ok_or("ui_demo screen missing after module load")?;
    println!(
        "screen `{SCREEN}` built from Lua: nodes={} named={} in {load_ms:.3} ms (script build)",
        info.nodes, info.named_nodes
    );

    let ui = api.ui();
    let viewport = [args.width, args.height];

    // First layout + first draw.
    let started = Instant::now();
    let layout = ui.layout(SCREEN, viewport, 1.0, &mut shaper)?;
    let layout_first_ms = started.elapsed().as_secs_f64() * 1e3;
    let started = Instant::now();
    let draw = ui.draw_list(SCREEN, viewport, 1.0, &mut shaper)?;
    let draw_first_ms = started.elapsed().as_secs_f64() * 1e3;
    println!(
        "layout first ({:.0}x{:.0}, scale {:.3}): {layout_first_ms:.3} ms; draw first: {draw_first_ms:.3} ms \
         (vertices={}, indices={}, quads={}, glyph_quads={}, text_batches={}, clips={})",
        viewport[0],
        viewport[1],
        layout.scale.scale,
        draw.vertex_count(),
        draw.index_count(),
        draw.quad_count,
        draw.glyph_quads,
        draw.text_batch_count(),
        draw.clip_count()
    );

    // Cached layout / draw calls (second call should hit the caches).
    let started = Instant::now();
    let _ = ui.layout(SCREEN, viewport, 1.0, &mut shaper)?;
    let layout_cached_us = started.elapsed().as_secs_f64() * 1e6;
    let started = Instant::now();
    let _ = ui.draw_list(SCREEN, viewport, 1.0, &mut shaper)?;
    let draw_cached_us = started.elapsed().as_secs_f64() * 1e6;
    println!("layout cached call: {layout_cached_us:.1} µs; draw cached call: {draw_cached_us:.1} µs");

    // 1280x720 layout.
    let started = Instant::now();
    let layout720 = ui.layout(SCREEN, [1280.0, 720.0], 1.0, &mut shaper)?;
    let layout720_ms = started.elapsed().as_secs_f64() * 1e3;
    println!(
        "layout 1280x720: {layout720_ms:.3} ms (scale {:.3})",
        layout720.scale.scale
    );
    let _ = ui.layout(SCREEN, viewport, 1.0, &mut shaper)?;

    // Hot reload (re-reads VFS, re-runs Lua build + 1000-row list).
    let mut reload_ms = Vec::with_capacity(args.reloads);
    for _ in 0..args.reloads {
        let started = Instant::now();
        ui.reload_screen(SCREEN)?;
        reload_ms.push(started.elapsed().as_secs_f64() * 1e3);
    }
    stats_summary("reload_screen", reload_ms, "ms");

    // Re-layout after reload (fresh cache).
    let _ = ui.layout(SCREEN, viewport, 1.0, &mut shaper)?;

    // Cached frame loop: one access lock, layout+draw cache hits.
    let mut frame_us = Vec::with_capacity(args.frames);
    let before = ui.access(SCREEN)?.layout_counters();
    for _ in 0..args.frames {
        let started = Instant::now();
        let mut screen = ui.access(SCREEN)?;
        let list = screen.draw(viewport, 1.0, &mut shaper);
        std::hint::black_box(list.vertex_count());
        frame_us.push(started.elapsed().as_secs_f64() * 1e6);
    }
    let after = ui.access(SCREEN)?.layout_counters();
    stats_summary("cached frame (access+draw)", frame_us, "µs");
    let draw_after = ui.access(SCREEN)?.draw_counters();
    println!(
        "  cache counters: layout {} (hits {}), draw {} (hits {}) after {} frames",
        after.0 - before.0,
        after.1 - before.1,
        draw_after.0,
        draw_after.1,
        args.frames
    );
    let _ = draw;

    // Click -> action -> Lua callback: checkbox toggles (no modal).
    let check_rect = {
        let mut screen = ui.access(SCREEN)?;
        let lay = screen.layout(viewport, 1.0, &mut shaper).clone();
        let id = screen.node_id("hardcore_check").ok_or("hardcore_check missing")?;
        lay.rect(id)
    };
    let center = check_rect.center();
    ui.send_event(SCREEN, UiEvent::PointerMove { x: center[0], y: center[1] })?;
    let mut click_us = Vec::with_capacity(args.clicks);
    let mut callback_total = 0usize;
    for _ in 0..args.clicks {
        let started = Instant::now();
        let down = ui.send_event(
            SCREEN,
            UiEvent::PointerDown {
                button: PointerButton::Left,
            },
        )?;
        let up = ui.send_event(
            SCREEN,
            UiEvent::PointerUp {
                button: PointerButton::Left,
            },
        )?;
        click_us.push(started.elapsed().as_secs_f64() * 1e6);
        callback_total += down.callbacks + up.callbacks;
    }
    stats_summary("click -> action -> callback", click_us, "µs");
    println!(
        "  callbacks fired: {callback_total} (expected {})",
        args.clicks
    );
    api.take_commands();

    // Start button click opens the modal and runs its callback.
    let start_rect = {
        let mut screen = ui.access(SCREEN)?;
        let lay = screen.layout(viewport, 1.0, &mut shaper).clone();
        let id = screen.node_id("start_button").ok_or("start_button missing")?;
        lay.rect(id)
    };
    let sc = start_rect.center();
    ui.send_event(SCREEN, UiEvent::PointerMove { x: sc[0], y: sc[1] })?;
    let started = Instant::now();
    ui.send_event(
        SCREEN,
        UiEvent::PointerDown {
            button: PointerButton::Left,
        },
    )?;
    let up = ui.send_event(
        SCREEN,
        UiEvent::PointerUp {
            button: PointerButton::Left,
        },
    )?;
    let start_click_us = started.elapsed().as_secs_f64() * 1e6;
    println!(
        "start_button click (callback + set_text + modal open): {start_click_us:.1} µs (callbacks={})",
        up.callbacks
    );
    // The host re-lays out every frame before input: the modal opened by the
    // callback becomes part of the cached layout for the next input event.
    let _ = ui.layout(SCREEN, viewport, 1.0, &mut shaper)?;
    // Escape dismisses the open modal through its `on_dismiss` callback.
    let started = Instant::now();
    let esc = ui.send_event(
        SCREEN,
        UiEvent::Key {
            key: UiKey::Escape,
            pressed: true,
        },
    )?;
    let dismiss_us = started.elapsed().as_secs_f64() * 1e6;
    println!(
        "Escape dismiss modal: {dismiss_us:.1} µs (callbacks={}, actions={})",
        esc.callbacks,
        esc.actions.len()
    );
    api.take_commands();

    let stats = ui.stats();
    println!(
        "ui stats: builds={} build_errors={} reloads={} reload_errors={} events={} actions={} callbacks={} callback_errors={}",
        stats.builds,
        stats.build_errors,
        stats.reloads,
        stats.reload_errors,
        stats.events,
        stats.actions,
        stats.callbacks,
        stats.callback_errors
    );

    let _ = api.shutdown();
    if let Some(dir) = temp {
        let _ = fs::remove_dir_all(dir);
    }
    Ok(())
}

fn main() {
    let args = match parse_args() {
        Ok(args) => args,
        Err(message) => {
            eprintln!("error: {message}");
            std::process::exit(2);
        }
    };
    if let Err(error) = run(args) {
        let text = match error.downcast_ref::<LuaApiError>() {
            Some(api_error) => api_error.to_string(),
            None => error.to_string(),
        };
        eprintln!("ui_lua_bench failed: {text}");
        std::process::exit(1);
    }
}
