//! Smoke probe for the platform input contract.
//!
//! Opens an 800x600 window, requests cursor capture once the window is ready,
//! counts input events for `--seconds N` (default 5), then releases the capture,
//! prints statistics and exits. `Enter` toggles cursor capture and `Escape`
//! finishes early (releasing the capture first).
//!
//! Usage:
//!   cargo run -p gwe-platform-winit --release --example input_probe -- [--seconds N]

use std::cell::RefCell;
use std::rc::Rc;
use std::time::{Duration, Instant};

use gwe_platform::{Flow, InputEvent, Key, Platform, PlatformEvent, WindowDesc, WindowRef};
use gwe_platform_winit::WinitPlatform;

#[derive(Default)]
struct Stats {
    start: Option<Instant>,
    duration: Duration,
    mouse_delta_events: u64,
    mouse_delta_dx: f64,
    mouse_delta_dy: f64,
    mouse_moved_events: u64,
    mouse_button_events: u64,
    mouse_wheel_events: u64,
    mouse_wheel_sum: f64,
    key_events: u64,
    key_presses: u64,
    other_keys: Vec<Key>,
    focused_events: Vec<bool>,
    capture_events: Vec<bool>,
    resized_events: u64,
    close_requested_events: u64,
    finished: bool,
}

fn print_report(stats: &Stats, wref: &WindowRef, reason: &str) {
    let elapsed = stats
        .start
        .map(|s| s.elapsed().as_secs_f64())
        .unwrap_or(0.0);
    println!("==== input probe report ({reason}) ====");
    println!("elapsed: {:.3} s", elapsed);
    println!(
        "MouseDelta: {} events | dx sum {:.1} | dy sum {:.1}",
        stats.mouse_delta_events, stats.mouse_delta_dx, stats.mouse_delta_dy
    );
    println!(
        "MouseMoved: {} | MouseButton: {} | MouseWheel: {} (sum {:.2} lines) | Key: {} ({} presses) | Resized: {} | CloseRequested: {}",
        stats.mouse_moved_events,
        stats.mouse_button_events,
        stats.mouse_wheel_events,
        stats.mouse_wheel_sum,
        stats.key_events,
        stats.key_presses,
        stats.resized_events,
        stats.close_requested_events
    );
    println!("Focused events: {:?}", stats.focused_events);
    println!("CursorCaptureChanged events: {:?}", stats.capture_events);
    println!(
        "non-toggle keys seen: {:?}",
        stats.other_keys.iter().take(12).collect::<Vec<_>>()
    );
    println!("is_cursor_captured at exit: {}", wref.is_cursor_captured());
}

fn parse_seconds() -> u64 {
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        if arg == "--seconds" {
            if let Some(v) = args.next() {
                if let Ok(n) = v.parse::<u64>() {
                    return n.max(1);
                }
            }
        } else if let Some(v) = arg.strip_prefix("--seconds=") {
            if let Ok(n) = v.parse::<u64>() {
                return n.max(1);
            }
        }
    }
    5
}

fn main() {
    let seconds = parse_seconds();
    let desc = WindowDesc {
        title: "GWE input probe".to_string(),
        width: 800,
        height: 600,
        visible: true,
        resizable: true,
        vsync: true,
        window_mode: gwe_platform::WindowMode::Windowed,
    };
    let stats = Rc::new(RefCell::new(Stats {
        duration: Duration::from_secs(seconds),
        ..Stats::default()
    }));
    let stats_in = stats.clone();

    let handler = Box::new(move |wref: &WindowRef, event: PlatformEvent| -> Flow {
        let mut st = stats_in.borrow_mut();
        let finish = |st: &mut Stats, wref: &WindowRef, reason: &str| -> Flow {
            if !st.finished {
                st.finished = true;
                wref.set_cursor_capture(false);
                print_report(st, wref, reason);
            }
            Flow::Exit
        };
        match event {
            PlatformEvent::Resumed(window) => {
                st.start = Some(Instant::now());
                println!(
                    "window resumed: inner size {:?}; requesting cursor capture",
                    window.inner_size()
                );
                window.set_cursor_capture(true);
                println!(
                    "after set_cursor_capture(true): is_cursor_captured={}",
                    window.is_cursor_captured()
                );
                window.request_redraw();
                Flow::Continue
            }
            PlatformEvent::RedrawRequested => {
                let expired = st
                    .start
                    .map(|s| s.elapsed() >= st.duration)
                    .unwrap_or(false);
                if expired {
                    return finish(&mut st, wref, "timer");
                }
                wref.request_redraw();
                Flow::Continue
            }
            PlatformEvent::Input(ev) => match ev {
                InputEvent::CloseRequested => {
                    st.close_requested_events += 1;
                    finish(&mut st, wref, "close requested")
                }
                InputEvent::Resized { width, height } => {
                    st.resized_events += 1;
                    println!("resized: {width}x{height}");
                    Flow::Continue
                }
                InputEvent::Occluded(occluded) => {
                    println!("occluded: {occluded}");
                    Flow::Continue
                }
                InputEvent::PresentReset => {
                    println!("present reset");
                    Flow::Continue
                }
                InputEvent::ScaleFactorChanged { scale_factor } => {
                    println!("scale factor changed: {scale_factor}");
                    Flow::Continue
                }
                InputEvent::Focused(focused) => {
                    st.focused_events.push(focused);
                    println!(
                        "focused: {focused} (is_cursor_captured={})",
                        wref.is_cursor_captured()
                    );
                    Flow::Continue
                }
                InputEvent::CursorCaptureChanged { captured } => {
                    st.capture_events.push(captured);
                    println!("cursor capture changed: {captured}");
                    Flow::Continue
                }
                InputEvent::Key {
                    key,
                    pressed,
                    repeat,
                } => {
                    st.key_events += 1;
                    if pressed && !repeat {
                        st.key_presses += 1;
                    }
                    if key == Key::Escape && pressed {
                        return finish(&mut st, wref, "escape");
                    }
                    if key == Key::Enter && pressed && !repeat {
                        let want = !wref.is_cursor_captured();
                        wref.set_cursor_capture(want);
                        println!(
                            "Enter: set_cursor_capture({want}) -> is_cursor_captured={}",
                            wref.is_cursor_captured()
                        );
                        return Flow::Continue;
                    }
                    if pressed && !repeat {
                        if st.other_keys.len() < 64 {
                            st.other_keys.push(key);
                        }
                        println!("key: {key:?} pressed");
                    }
                    Flow::Continue
                }
                InputEvent::MouseButton { button, pressed } => {
                    st.mouse_button_events += 1;
                    println!("mouse button: {button:?} pressed={pressed}");
                    Flow::Continue
                }
                InputEvent::MouseMoved { .. } => {
                    st.mouse_moved_events += 1;
                    Flow::Continue
                }
                InputEvent::MouseDelta { dx, dy } => {
                    st.mouse_delta_events += 1;
                    st.mouse_delta_dx += dx;
                    st.mouse_delta_dy += dy;
                    if st.mouse_delta_events <= 5 {
                        println!("mouse delta: dx={dx:.1} dy={dy:.1}");
                    }
                    Flow::Continue
                }
                InputEvent::MouseWheel { delta_y } => {
                    st.mouse_wheel_events += 1;
                    st.mouse_wheel_sum += delta_y;
                    println!("mouse wheel: delta_y={delta_y:.3}");
                    Flow::Continue
                }
                InputEvent::Text(text) => {
                    println!("text: {text:?}");
                    Flow::Continue
                }
                InputEvent::ModifiersChanged {
                    shift,
                    ctrl,
                    alt,
                    super_key,
                } => {
                    println!(
                        "modifiers: shift={shift} ctrl={ctrl} alt={alt} super={super_key}"
                    );
                    Flow::Continue
                }
            },
            PlatformEvent::Suspended => {
                println!("suspended");
                Flow::Continue
            }
        }
    });

    let platform: Box<dyn Platform> = Box::new(WinitPlatform);
    let result = platform.run(desc, handler);
    let st = stats.borrow();
    if let Err(e) = result {
        eprintln!("platform error: {e}");
        std::process::exit(1);
    }
    if !st.finished {
        eprintln!("probe ended without reporting stats");
        std::process::exit(2);
    }
}
