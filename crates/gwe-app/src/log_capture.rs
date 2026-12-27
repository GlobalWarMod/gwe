//! Global log capture sink (log window, Shift+Backquote).
//!
//! Replaces `env_logger`'s direct installation in `main.rs`
//! (`init_logging` → `console_app::log_capture::init`):
//!
//! * [`CaptureLogger`] wraps the `env_logger::Logger` as a `log::Log`
//!   implementation. Every record the facade offers is appended to a global
//!   in-memory ring buffer ([`LOG_RING_CAPACITY`] lines) and forwarded to
//!   `env_logger` unchanged (which applies its own filter and formatting).
//! * Records the env_logger filter would drop when the app runs at the
//!   default `info` level are still captured: `enabled` returns `true` for
//!   `ERROR` / `WARN` / `INFO` for every target, and defers to the
//!   env_logger filter for `DEBUG` / `TRACE` (so `--log-level debug` streams
//!   debug records into the ring and the terminal; at `info` they are
//!   neither captured nor printed).
//! * Multi-line messages (including panics) are split into one ring line per
//!   physical line; the ring drops the oldest lines when full.
//! * A panic hook records `panic: <message>` as an `ERROR` line (target
//!   `panic`) and then forwards to the previously installed hook.
//!
//! Consumers poll incrementally with [`since`] (sequence number) and render
//! the lines in the console log window (`gwe_ui::log_window`).

use std::collections::VecDeque;
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

use gwe_ui::{LogLineKind, LogWindowLine};

/// Capacity of the global ring buffer in lines (oldest lines are dropped).
pub const LOG_RING_CAPACITY: usize = 4096;

/// One captured log line.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LogLine {
    /// Monotonic sequence number (`1`, `2`, ...; never reused).
    pub seq: u64,
    /// Severity.
    pub level: log::Level,
    /// `log` target (e.g. `gwe_render`, `gwe_console`, `panic`).
    pub target: String,
    /// One physical line of the message (multi-line records are split).
    pub text: String,
    /// Wall-clock time of the record in milliseconds since the Unix epoch.
    pub timestamp_ms: u64,
}

impl LogLine {
    /// Level mapped onto the log window colour kind.
    pub fn ui_kind(&self) -> LogLineKind {
        match self.level {
            log::Level::Error => LogLineKind::Error,
            log::Level::Warn => LogLineKind::Warn,
            log::Level::Info => LogLineKind::Info,
            log::Level::Debug => LogLineKind::Debug,
            log::Level::Trace => LogLineKind::Trace,
        }
    }

    /// Display text of the log window row:
    /// `HH:MM:SS.mmm LEVEL target: text` (UTC time from the epoch stamp).
    pub fn display_text(&self) -> String {
        let level = match self.level {
            log::Level::Error => "ERROR",
            log::Level::Warn => "WARN ",
            log::Level::Info => "INFO ",
            log::Level::Debug => "DEBUG",
            log::Level::Trace => "TRACE",
        };
        if self.target.is_empty() {
            format!("{} {} {}", format_time(self.timestamp_ms), level, self.text)
        } else {
            format!(
                "{} {} {}: {}",
                format_time(self.timestamp_ms),
                level,
                self.target,
                self.text
            )
        }
    }

    /// Row of the console log window.
    pub fn to_window_line(&self) -> LogWindowLine {
        LogWindowLine::new(self.display_text(), self.ui_kind())
    }
}

/// Formats epoch milliseconds as `HH:MM:SS.mmm` (UTC).
pub fn format_time(timestamp_ms: u64) -> String {
    let millis = timestamp_ms % 1000;
    let secs = timestamp_ms / 1000;
    let h = (secs / 3600) % 24;
    let m = (secs / 60) % 60;
    let s = secs % 60;
    format!("{h:02}:{m:02}:{s:02}.{millis:03}")
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

struct LogRing {
    lines: VecDeque<LogLine>,
    next_seq: u64,
    capacity: usize,
}

impl LogRing {
    fn new(capacity: usize) -> Self {
        Self {
            lines: VecDeque::new(),
            next_seq: 1,
            capacity: capacity.max(1),
        }
    }

    fn push(&mut self, level: log::Level, target: &str, text: String) {
        let seq = self.next_seq;
        self.next_seq += 1;
        self.lines.push_back(LogLine {
            seq,
            level,
            target: target.to_owned(),
            text,
            timestamp_ms: now_ms(),
        });
        while self.lines.len() > self.capacity {
            self.lines.pop_front();
        }
    }

    fn last_seq(&self) -> u64 {
        self.next_seq - 1
    }
}

fn ring() -> &'static Mutex<LogRing> {
    static RING: OnceLock<Mutex<LogRing>> = OnceLock::new();
    RING.get_or_init(|| Mutex::new(LogRing::new(LOG_RING_CAPACITY)))
}

fn lock_ring() -> std::sync::MutexGuard<'static, LogRing> {
    ring().lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Splits a record message into physical lines (`""` → one empty line).
fn split_lines(message: &str) -> Vec<String> {
    if message.is_empty() {
        return vec![String::new()];
    }
    let lines: Vec<String> = message.lines().map(|l| l.trim_end_matches('\r').to_owned()).collect();
    if lines.is_empty() {
        vec![String::new()]
    } else {
        lines
    }
}

/// Appends one record to the global ring (splitting `message` into lines).
pub fn record(level: log::Level, target: &str, message: &str) {
    let mut ring = lock_ring();
    for line in split_lines(message) {
        ring.push(level, target, line);
    }
}

/// Snapshot of every retained line and the latest sequence number.
pub fn snapshot() -> (Vec<LogLine>, u64) {
    let ring = lock_ring();
    (ring.lines.iter().cloned().collect(), ring.last_seq())
}

/// Lines with `seq > after_seq` and the latest sequence number.
///
/// Plan 85 C3: the ring keeps `seq` contiguous and ascending, so the call
/// checks for new records under the single ring lock and returns an empty
/// vector at once when there are none (no walk over the retained lines).
/// When there are new records only the matching tail is cloned — the cost is
/// proportional to the new lines, not to [`LOG_RING_CAPACITY`].
pub fn since(after_seq: u64) -> (Vec<LogLine>, u64) {
    let ring = lock_ring();
    let last = ring.last_seq();
    if last <= after_seq || ring.lines.is_empty() {
        return (Vec::new(), last);
    }
    let count = (last - after_seq).min(ring.lines.len() as u64) as usize;
    let start = ring.lines.len() - count;
    let lines = ring.lines.range(start..).cloned().collect();
    (lines, last)
}

/// Latest sequence number (`0` when nothing was recorded yet).
pub fn last_seq() -> u64 {
    lock_ring().last_seq()
}

/// Drops every retained line (sequence numbers keep increasing).
pub fn clear() {
    lock_ring().lines.clear();
}

/// `log::Log` wrapper around `env_logger::Logger` that taps every record
/// into the global ring before forwarding it to `env_logger`.
pub struct CaptureLogger {
    inner: env_logger::Logger,
}

impl CaptureLogger {
    /// Logger with an explicit filter string (e.g. `"info"`, `"debug"`,
    /// `"gwe_render=debug,info"`) — used by [`init`] and tests.
    pub fn with_filter(filter: &str) -> Self {
        let mut builder = env_logger::Builder::new();
        builder.parse_filters(filter);
        builder.format_timestamp_millis();
        // Tests / direct users: do not print to stderr.
        builder.target(env_logger::Target::Pipe(Box::new(std::io::sink())));
        Self {
            inner: builder.build(),
        }
    }

    /// Whether a record of `metadata` is tapped into the ring: everything at
    /// `INFO` or above regardless of the env_logger filter, plus `DEBUG` /
    /// `TRACE` when the env_logger filter enables them.
    fn captures(&self, metadata: &log::Metadata<'_>) -> bool {
        metadata.level() <= log::Level::Info || log::Log::enabled(&self.inner, metadata)
    }
}

impl log::Log for CaptureLogger {
    fn enabled(&self, metadata: &log::Metadata<'_>) -> bool {
        self.captures(metadata)
    }

    fn log(&self, record: &log::Record<'_>) {
        if self.captures(record.metadata()) {
            record_line(record.level(), record.target(), &record.args().to_string());
        }
        // env_logger applies its own filter/format itself.
        log::Log::log(&self.inner, record);
    }

    fn flush(&self) {
        log::Log::flush(&self.inner);
    }
}

fn record_line(level: log::Level, target: &str, message: &str) {
    record(level, target, message);
}

/// Installs the panic hook that records `panic: <info>` as an `ERROR` line
/// (target `panic`) and forwards to the previous hook.
pub fn install_panic_hook() {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        record(log::Level::Error, "panic", &format!("panic: {info}"));
        previous(info);
    }));
}

/// Installs the capture logger as the global `log` logger (env_logger filter:
/// `--log-level` default, `RUST_LOG` takes priority) and the panic hook.
/// Drop-in replacement for the old `main.rs` `init_logging`.
pub fn init(log_level: Option<&str>) {
    // `main.rs` calls `init_logging` twice (before and after the cvars
    // summary): install the logger / panic hook only once.
    static INIT: std::sync::Once = std::sync::Once::new();
    INIT.call_once(|| {
        let default_filter = log_level.unwrap_or("info");
        let inner = env_logger::Builder::from_env(
            env_logger::Env::default().default_filter_or(default_filter),
        )
        .format_timestamp_millis()
        .build();
        install_panic_hook();
        let installed = log::set_boxed_logger(Box::new(CaptureLogger { inner }));
        if installed.is_ok() {
            // Filtering happens in `CaptureLogger::enabled`.
            log::set_max_level(log::LevelFilter::Trace);
        }
        log::debug!("logging capture initialized (filter {default_filter})");
    });
}
