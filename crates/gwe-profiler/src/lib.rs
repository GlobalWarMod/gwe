//! `gwe-profiler` — profiling, CPU zone metrics, GPU pass timings and an optional
//! Tracy backend (Cargo feature `tracy`, off by default).
//!
//! # Two gates (see `gwe/plans/09-profiling.md`)
//!
//! * **Compile time:** the Tracy client is only compiled with the `tracy` feature.
//!   A production build without the feature contains no Tracy symbols at all.
//! * **Run time:** [`ProfileMode`] is a global `AtomicU32` bit set. In
//!   [`ProfileMode::Off`] the [`zone!`] macro expands to a single predictable
//!   branch (`if !enabled()`) and returns an inert guard: no clock reads, no
//!   allocations, no locks.
//!
//! # Metrics collection
//!
//! Each thread owns a small record buffer (`Vec<{name, ns}>` behind its own
//! thread-local mutex — no cross-thread contention, no allocation in a zone once
//! the buffer is warm). [`on_frame_end`]/[`frame_mark!`] drains every registered
//! thread buffer into the global per-zone aggregate (calls / total / min / max
//! and a bounded sample list for p50/p95). [`snapshot`] returns the aggregated
//! table, [`write_json`] / [`write_csv`] / [`print_table`] export it.
//!
//! GPU pass timings are recorded by the renderer with [`record_gpu_pass`] (only
//! when the mode includes metrics) and end up in the same snapshot.
//! [`gpu_plot`] does the same and additionally emits a Tracy plot point.
//!
//! # Tracy plots and messages
//!
//! [`plot`] (a numeric value on a named plot, e.g. the milliseconds of the last
//! frame or physics step) and [`message`] / [`message_fmt`] (rare text events)
//! are available with the `tracy` Cargo feature and only emit when the mode
//! includes Tracy and a client is running; without the feature, or in
//! [`ProfileMode::Off`] / [`ProfileMode::Metrics`], they are a branch and
//! nothing else. The wgpu adapter also uses raw queue timestamps to emit a
//! native Tracy GPU span per render submission on supported backends.
//! The renderer reports individual passes via [`gpu_plot`].
//!
//! # Example
//!
//! ```no_run
//! use gwe_profiler::{zone, ProfileConfig, ProfileMode};
//!
//! gwe_profiler::init(ProfileConfig {
//!     mode: ProfileMode::Metrics,
//!     ..ProfileConfig::default()
//! });
//! for _ in 0..10 {
//!     let _frame = zone!("frame");
//!     {
//!         let _z = zone!("work");
//!     }
//!     gwe_profiler::frame_mark!();
//! }
//! gwe_profiler::print_table();
//! ```

use std::collections::{HashMap, VecDeque};
use std::fmt::Write as _;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, Weak};
use std::time::Instant;

// ---------------------------------------------------------------------------
// Modes / configuration
// ---------------------------------------------------------------------------

/// Runtime profiling mode. Combined bits of "collect CPU/GPU metrics" and
/// "emit Tracy zones".
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProfileMode {
    /// Everything off (default): zones are a single branch, no timers, no data.
    Off,
    /// Collect per-zone CPU metrics and GPU pass timings into in-process tables.
    Metrics,
    /// Emit Tracy zones/frame marks (requires the `tracy` Cargo feature; without
    /// it only the CPU metrics part of the code is compiled).
    Tracy,
    /// Metrics and Tracy at the same time.
    All,
}

const BIT_METRICS: u32 = 1 << 0;
const BIT_TRACY: u32 = 1 << 1;

impl ProfileMode {
    /// Parses `off` / `metrics` / `tracy` / `all` (ASCII case-insensitive).
    pub fn parse(text: &str) -> Option<Self> {
        let t = text.trim();
        if t.eq_ignore_ascii_case("off") || t.eq_ignore_ascii_case("none") {
            Some(ProfileMode::Off)
        } else if t.eq_ignore_ascii_case("metrics") || t.eq_ignore_ascii_case("metric") {
            Some(ProfileMode::Metrics)
        } else if t.eq_ignore_ascii_case("tracy") {
            Some(ProfileMode::Tracy)
        } else if t.eq_ignore_ascii_case("all") {
            Some(ProfileMode::All)
        } else {
            None
        }
    }

    /// Canonical CLI name of the mode.
    pub fn as_str(self) -> &'static str {
        match self {
            ProfileMode::Off => "off",
            ProfileMode::Metrics => "metrics",
            ProfileMode::Tracy => "tracy",
            ProfileMode::All => "all",
        }
    }

    fn bits(self) -> u32 {
        match self {
            ProfileMode::Off => 0,
            ProfileMode::Metrics => BIT_METRICS,
            ProfileMode::Tracy => BIT_TRACY,
            ProfileMode::All => BIT_METRICS | BIT_TRACY,
        }
    }

    /// `true` when CPU/GPU metrics are collected in this mode.
    pub fn collects_metrics(self) -> bool {
        self.bits() & BIT_METRICS != 0
    }

    /// `true` when Tracy zones are emitted in this mode.
    pub fn emits_tracy(self) -> bool {
        self.bits() & BIT_TRACY != 0
    }
}

/// Profiler configuration, passed to [`init`].
#[derive(Clone, Debug)]
pub struct ProfileConfig {
    /// Runtime mode.
    pub mode: ProfileMode,
    /// Initial per-thread record buffer capacity (records). The buffer only
    /// grows; it never allocates inside a zone once warm.
    pub thread_buffer: usize,
    /// Percentiles use the last N samples merged per zone. The counters,
    /// totals and extrema cover the entire measurement epoch.
    pub max_samples_per_zone: usize,
}

impl Default for ProfileConfig {
    fn default() -> Self {
        Self {
            mode: ProfileMode::Off,
            thread_buffer: 256,
            max_samples_per_zone: 1 << 16,
        }
    }
}

// ---------------------------------------------------------------------------
// Global state
// ---------------------------------------------------------------------------

/// Bit mask of the active [`ProfileMode`].
static MODE_BITS: AtomicU32 = AtomicU32::new(0);
/// Cached "mode != Off": the only thing the `zone!` macro reads when Off.
static ENABLED: AtomicBool = AtomicBool::new(false);
/// Initial per-thread buffer capacity.
static THREAD_BUFFER_HINT: AtomicUsize = AtomicUsize::new(256);
/// Max samples kept per zone.
static MAX_SAMPLES: AtomicUsize = AtomicUsize::new(1 << 16);
// Linearized under the aggregate lock. A span belongs to its start epoch,
// even if it ends after a reset on a different thread.
static METRICS_EPOCH: AtomicU64 = AtomicU64::new(1);

/// Hard cap of records buffered on one thread before they are merged into the
/// global aggregate (bounded memory for long-running threads).
const THREAD_BUFFER_MAX: usize = 1 << 13;

/// Returns `true` when any profiling (metrics or Tracy) is active.
///
/// This is the only global read the [`zone!`] macro performs in `Off` mode.
#[inline(always)]
pub fn enabled() -> bool {
    ENABLED.load(Ordering::Relaxed)
}

/// Current runtime mode.
pub fn mode() -> ProfileMode {
    let bits = MODE_BITS.load(Ordering::Relaxed);
    match bits {
        0 => ProfileMode::Off,
        b if b == BIT_METRICS => ProfileMode::Metrics,
        b if b == BIT_TRACY => ProfileMode::Tracy,
        _ => ProfileMode::All,
    }
}

/// Applies `mode` at run time (see [`ProfileMode`]).
pub fn set_mode(mode: ProfileMode) {
    let previous = self::mode();
    MODE_BITS.store(mode.bits(), Ordering::Relaxed);
    // Release/acquire pairing: a thread that turns profiling on must publish
    // the mode bits before `enabled()` becomes observable.
    ENABLED.store(mode != ProfileMode::Off, Ordering::Relaxed);
    if mode.emits_tracy() {
        tracy_start();
    } else if previous.emits_tracy() {
        // The Tracy client cannot be stopped safely while other threads may
        // still be inside spans; switching Tracy off only stops emitting.
        log_tracy("Tracy emission disabled at run time (client stays loaded)");
    }
    if mode != ProfileMode::Off {
        log_tracy(&format!(
            "profiler mode {} (tracy feature compiled in: {})",
            mode.as_str(),
            cfg!(feature = "tracy")
        ));
    }
}

/// Initializes the profiler from `config` and applies its mode.
pub fn init(config: ProfileConfig) {
    THREAD_BUFFER_HINT.store(config.thread_buffer.max(16), Ordering::Relaxed);
    MAX_SAMPLES.store(config.max_samples_per_zone.max(16), Ordering::Relaxed);
    set_mode(config.mode);
}

/// Drops all collected CPU/GPU samples and resets the frame counter.
pub fn reset() {
    let mut agg = agg_lock();
    METRICS_EPOCH.fetch_add(1, Ordering::AcqRel);
    agg.zones.clear();
    agg.gpu.clear();
    agg.frames = 0;
    agg.next_id = 0;
    agg.last_flush_ms = 0.0;
}

/// `true` when the `tracy` Cargo feature was compiled into this build.
pub const fn tracy_feature() -> bool {
    cfg!(feature = "tracy")
}

/// Re-export of the `tracy-client` crate so that macros expanded in other
/// crates can reach it through `$crate` (only with the `tracy` feature).
#[cfg(feature = "tracy")]
#[doc(hidden)]
pub use tracy_client;

/// `true` when the Tracy client is actually running (feature on and mode set).
pub fn tracy_running() -> bool {
    #[cfg(feature = "tracy")]
    {
        tracy_client::Client::running().is_some()
    }
    #[cfg(not(feature = "tracy"))]
    {
        false
    }
}

fn log_tracy(message: &str) {
    // The profiler must stay dependency-free for logging; stdout is only used
    // for the one-time Tracy status line when the feature is compiled in.
    #[cfg(feature = "tracy")]
    {
        if mode().emits_tracy() || tracy_running() {
            println!("[gwe-profiler] {message}");
        }
    }
    #[cfg(not(feature = "tracy"))]
    {
        let _ = message;
    }
}

#[cfg(feature = "tracy")]
fn tracy_start() {
    use tracy_client::Client;
    static CLIENT: OnceLock<Mutex<Option<Client>>> = OnceLock::new();
    let slot = CLIENT.get_or_init(|| Mutex::new(None));
    let mut guard = slot.lock().unwrap_or_else(|p| p.into_inner());
    if guard.is_none() {
        // `manual-lifetime`: the client starts here, only when a runtime mode
        // asks for Tracy. Without a listening GUI it simply idles (no panic).
        let client = Client::start();
        *guard = Some(client);
    }
}

#[cfg(not(feature = "tracy"))]
fn tracy_start() {
    log_tracy(
        "tracy mode requested but the `tracy` Cargo feature is not compiled in; \
         only CPU metrics (if enabled by the mode) will be collected",
    );
}

// ---------------------------------------------------------------------------
// Time base
// ---------------------------------------------------------------------------

static EPOCH: OnceLock<Instant> = OnceLock::new();

/// Nanoseconds since the profiler epoch (first use). Monotonic.
#[inline]
fn now_ns() -> u64 {
    EPOCH.get_or_init(Instant::now).elapsed().as_nanos() as u64
}

// ---------------------------------------------------------------------------
// Per-thread record buffer
// ---------------------------------------------------------------------------

/// One zone measurement: interned-by-pointer static name plus duration.
#[derive(Clone, Copy, Debug)]
struct Record {
    epoch: u64,
    name: &'static str,
    ns: u64,
}

#[derive(Debug)]
struct ThreadBuffer {
    records: Vec<Record>,
}

impl ThreadBuffer {
    fn new() -> Self {
        Self {
            records: Vec::with_capacity(THREAD_BUFFER_HINT.load(Ordering::Relaxed)),
        }
    }
}

type SharedBuffer = Arc<Mutex<ThreadBuffer>>;

/// Registry of live thread buffers (weak refs: a finished thread's buffer is
/// dropped together with its TLS slot).
static REGISTRY: Mutex<Vec<Weak<Mutex<ThreadBuffer>>>> = Mutex::new(Vec::new());

/// Per-thread TLS slot. Its destructor merges whatever is still buffered into
/// the global aggregate when the thread exits, so no record is lost.
struct TlsSlot {
    buf: SharedBuffer,
}

impl Drop for TlsSlot {
    fn drop(&mut self) {
        flush_buffer(&self.buf);
    }
}

thread_local! {
    /// Per-thread record buffer. Deliberately not `const`-initialized: the
    /// closure registers the buffer once per thread.
    static TLS: TlsSlot = {
        let buf: SharedBuffer = Arc::new(Mutex::new(ThreadBuffer::new()));
        if let Ok(mut reg) = REGISTRY.lock() {
            reg.push(Arc::downgrade(&buf));
        }
        TlsSlot { buf }
    };
}

/// Appends one measurement to the calling thread's buffer. Lock is the
/// thread-local buffer mutex only (uncontended); the global aggregate is only
/// touched when the buffer overflows.
fn record(name: &'static str, ns: u64, epoch: u64) {
    let _ = TLS.try_with(|slot| {
        let buf = &slot.buf;
        let overflow = {
            let mut guard = match buf.lock() {
                Ok(g) => g,
                Err(poisoned) => poisoned.into_inner(),
            };
            if guard.records.len() >= THREAD_BUFFER_MAX {
                // Buffer is full: merge into the global aggregate right away.
                true
            } else {
                guard.records.push(Record { name, ns, epoch });
                false
            }
        };
        if overflow {
            let _z = crate::tracy_zone!("profiler/overflow_flush");
            // push + flush: the record that did not fit must not be dropped.
            push_record(buf, Record { name, ns, epoch });
            flush_buffer(buf);
        }
    });
}

fn push_record(buf: &SharedBuffer, rec: Record) {
    let mut guard = match buf.lock() {
        Ok(g) => g,
        Err(poisoned) => poisoned.into_inner(),
    };
    guard.records.push(rec);
}

/// Drains one thread buffer into the global aggregate.
fn flush_buffer(buf: &SharedBuffer) {
    let mut guard = match buf.lock() {
        Ok(g) => g,
        Err(poisoned) => poisoned.into_inner(),
    };
    if guard.records.is_empty() {
        return;
    }
    let mut agg = agg_lock();
    let epoch = METRICS_EPOCH.load(Ordering::Acquire);
    for rec in guard.records.drain(..) {
        if rec.epoch == epoch {
            agg.add(rec.name, rec.ns);
        }
    }
}

/// Merges the calling thread's buffered records into the global aggregate.
///
/// Not gated on [`enabled`]: records buffered before the mode was switched off
/// must still reach the aggregate.
pub fn flush_thread() {
    let _ = TLS.try_with(|slot| flush_buffer(&slot.buf));
}

/// Merges every live thread's buffered records into the global aggregate.
///
/// Not gated on [`enabled`] for the same reason as [`flush_thread`].
pub fn flush_all() {
    flush_thread();
    let live: Vec<SharedBuffer> = {
        let mut reg = match REGISTRY.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        // Drop buffers of exited threads while upgrading the live ones.
        reg.retain(|weak| weak.strong_count() > 0);
        reg.iter().filter_map(Weak::upgrade).collect()
    };
    for buf in live {
        flush_buffer(&buf);
    }
}

/// Frame boundary: merges all thread buffers into the aggregate, bumps the
/// frame counter and (with the `tracy` feature and a Tracy mode) emits a Tracy
/// frame mark. Called by [`frame_mark!`].
pub fn on_frame_end() {
    if !enabled() {
        return;
    }
    let flush = crate::tracy_zone!("profiler/flush");
    flush_all();
    {
        let mut agg = agg_lock();
        agg.frames += 1;
    }
    drop(flush);
    #[cfg(feature = "tracy")]
    {
        if mode().emits_tracy() {
            if let Some(client) = tracy_client::Client::running() {
                client.frame_mark();
            }
        }
    }
}

/// Records a synthetic duration for `name` (no clock read). Useful for
/// external timings and tests.
pub fn record_ns(name: &'static str, ns: u64) {
    if !enabled() {
        return;
    }
    record(name, ns, METRICS_EPOCH.load(Ordering::Acquire));
}

// ---------------------------------------------------------------------------
// Zone guard
// ---------------------------------------------------------------------------

/// Static source location for a Tracy zone (only with the `tracy` feature;
/// `()` otherwise so the macro is symbol-free without the feature).
#[cfg(feature = "tracy")]
pub type TracyLoc = Option<&'static tracy_client::SpanLocation>;
#[cfg(not(feature = "tracy"))]
pub type TracyLoc = ();

/// RAII zone guard. Created by the [`zone!`] macro; does nothing when the
/// profiler is off.
pub struct Zone {
    epoch: u64,
    name: &'static str,
    start_ns: u64,
    collects_metrics: bool,
    #[cfg(feature = "tracy")]
    tracy: Option<tracy_client::Span>,
}

impl Zone {
    /// Inert guard used when profiling is off: no clock, no allocation.
    #[inline(always)]
    pub fn disabled() -> Self {
        Self {
            epoch: 0,
            name: "",
            start_ns: 0,
            collects_metrics: false,
            #[cfg(feature = "tracy")]
            tracy: None,
        }
    }

    /// Starts a zone with a static name and (optionally) a prebuilt Tracy
    /// source location. Called by the `zone!("literal")` arm of the macro.
    #[inline]
    pub fn start_static(name: &'static str, loc: TracyLoc) -> Self {
        let bits = MODE_BITS.load(Ordering::Relaxed);
        let metrics = bits & BIT_METRICS != 0;
        let epoch = if metrics {
            METRICS_EPOCH.load(Ordering::Acquire)
        } else {
            0
        };
        let start_ns = if metrics { now_ns() } else { 0 };
        #[cfg(feature = "tracy")]
        let tracy = {
            let mut span = None;
            if bits & BIT_TRACY != 0 {
                if let Some(client) = tracy_client::Client::running() {
                    span = Some(match loc {
                        Some(l) => client.span(l, 0),
                        // Dynamic name fallback: allocates a source location.
                        None => client.span_alloc(Some(name), "", "", 0, 0),
                    });
                }
            }
            span
        };
        #[cfg(not(feature = "tracy"))]
        let _ = loc;
        Self {
            epoch,
            name,
            start_ns,
            collects_metrics: metrics,
            #[cfg(feature = "tracy")]
            tracy,
        }
    }

    /// Starts a zone with a runtime name. Called by the `zone!(expr)` arm.
    #[inline]
    pub fn start_dynamic(name: &'static str) -> Self {
        Self::start_static(name, empty_loc())
    }

    /// Alias of [`Zone::start_dynamic`] (RAII spelling from the spec).
    #[inline]
    pub fn new(name: &'static str) -> Self {
        Self::start_dynamic(name)
    }

    /// `true` when this guard actually records something.
    #[inline]
    pub fn is_active(&self) -> bool {
        self.collects_metrics || {
            #[cfg(feature = "tracy")]
            {
                self.tracy.is_some()
            }
            #[cfg(not(feature = "tracy"))]
            {
                false
            }
        }
    }

    /// Zone name (`""` for a disabled guard).
    #[inline]
    pub fn name(&self) -> &'static str {
        self.name
    }

    /// Microseconds elapsed so far (0 when the guard is inert).
    #[inline]
    pub fn elapsed_us(&self) -> f64 {
        if self.start_ns == 0 {
            0.0
        } else {
            now_ns().saturating_sub(self.start_ns) as f64 / 1000.0
        }
    }
}

#[cfg(feature = "tracy")]
#[inline(always)]
fn empty_loc() -> TracyLoc {
    None
}
#[cfg(not(feature = "tracy"))]
#[inline(always)]
fn empty_loc() -> TracyLoc {}

impl Drop for Zone {
    #[inline]
    fn drop(&mut self) {
        #[cfg(feature = "tracy")]
        {
            // Ends the Tracy zone (if any) before recording the metric.
            self.tracy = None;
        }
        if self.collects_metrics {
            let ns = now_ns().saturating_sub(self.start_ns);
            record(self.name, ns, self.epoch);
        }
    }
}

/// Tracing source location for a literal zone name. Expands to `()` when the
/// `tracy` Cargo feature is off, so no Tracy symbol appears in the macro.
#[cfg(feature = "tracy")]
#[macro_export]
macro_rules! tracy_span_location {
    ($name:literal) => {{
        ::core::option::Option::Some($crate::tracy_client::span_location!($name))
    }};
}

#[cfg(not(feature = "tracy"))]
#[macro_export]
macro_rules! tracy_span_location {
    ($name:literal) => {{ () }};
}

/// Starts a profiling zone for the current scope.
///
/// When [`enabled`] is `false` the expansion is a single branch that returns an
/// inert [`Zone`]: no clock read, no allocation, no lock. With the `tracy`
/// feature and a Tracy mode the zone is also emitted to Tracy.
///
/// ```
/// let _z = gwe_profiler::zone!("example");
/// ```
#[macro_export]
macro_rules! zone {
    ($name:literal) => {{
        if $crate::enabled() {
            $crate::Zone::start_static($name, $crate::tracy_span_location!($name))
        } else {
            $crate::Zone::disabled()
        }
    }};
    ($name:expr) => {{
        if $crate::enabled() {
            $crate::Zone::start_dynamic($name)
        } else {
            $crate::Zone::disabled()
        }
    }};
}

// Fine-grained worker spans must never enter the per-thread metrics buffers.
// Even in "all" mode the owner measures latency once, while Tracy sees all
// parallel jobs. Keep the feature switch here, not in every downstream crate.
#[cfg(feature = "tracy")]
#[doc(hidden)]
#[inline]
pub fn tracy_detail(
    name: &'static str,
    location: impl FnOnce() -> &'static tracy_client::SpanLocation,
    worker: Option<fn() -> Option<usize>>,
) -> Zone {
    if MODE_BITS.load(Ordering::Relaxed) & BIT_TRACY == 0 {
        return Zone::disabled();
    }
    let Some(client) = tracy_client::Client::running() else {
        return Zone::disabled();
    };
    if let Some(index) = worker {
        // Name the actual executing worker, including stolen jobs. Don't build
        // or resize the global pool, or override named encode / jobs pools.
        thread_local! {
            static NAMED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
        }
        NAMED.with(|named| {
            if !named.get() {
                if let Some(i) = index() {
                    let thread = std::thread::current();
                    if let Some(label) = thread.name() {
                        client.set_thread_name(label);
                    } else {
                        client.set_thread_name(&format!("gwe-rayon-{i}"));
                    }
                    named.set(true);
                }
            }
        });
    }
    Zone {
        epoch: 0,
        name,
        start_ns: 0,
        collects_metrics: false,
        tracy: Some(client.span(location(), 0)),
    }
}

/// Static Tracy-only detail. Use the `rayon` arm inside the executing
/// Rayon closure (e.g. as a `for_each_init` guard for one local batch).
#[cfg(feature = "tracy")]
#[macro_export]
macro_rules! tracy_zone {
    ($name:literal) => {{
        $crate::tracy_detail($name, || $crate::tracy_client::span_location!($name), None)
    }};
    (rayon, $name:literal) => {{
        $crate::tracy_detail(
            $name,
            || $crate::tracy_client::span_location!($name),
            Some(::rayon::current_thread_index),
        )
    }};
}

#[cfg(not(feature = "tracy"))]
#[macro_export]
macro_rules! tracy_zone {
    ($name:literal) => {{ $crate::Zone::disabled() }};
    (rayon, $name:literal) => {{ $crate::Zone::disabled() }};
}

/// Frame boundary marker: flushes buffered zone records, bumps the frame
/// counter and emits a Tracy frame mark (with the `tracy` feature).
#[macro_export]
macro_rules! frame_mark {
    () => {{
        if $crate::enabled() {
            $crate::on_frame_end();
        }
    }};
}

// ---------------------------------------------------------------------------
// Aggregates
// ---------------------------------------------------------------------------

#[derive(Debug, Default)]
struct ZoneAgg {
    id: u32,
    calls: u64,
    total_ns: u64,
    min_ns: u64,
    max_ns: u64,
    samples: VecDeque<u64>,
}

#[derive(Debug, Default)]
struct GpuAgg {
    count: u64,
    total_ms: f64,
    min_ms: f64,
    max_ms: f64,
    samples: VecDeque<f64>,
}

#[derive(Debug, Default)]
struct Aggregate {
    frames: u64,
    next_id: u32,
    zones: HashMap<&'static str, ZoneAgg>,
    /// view name -> pass name -> samples.
    gpu: HashMap<String, HashMap<&'static str, GpuAgg>>,
    last_flush_ms: f64,
}

static AGG: OnceLock<Mutex<Aggregate>> = OnceLock::new();

fn agg_lock() -> MutexGuard<'static, Aggregate> {
    let m = AGG.get_or_init(|| Mutex::new(Aggregate::default()));
    match m.lock() {
        Ok(g) => g,
        Err(poisoned) => poisoned.into_inner(),
    }
}

fn retain_recent<T>(samples: &mut VecDeque<T>, keep: usize, value: T) {
    // Taking every second sample can discard all even-frame spikes.
    while samples.len() >= keep {
        samples.pop_front();
    }
    samples.push_back(value);
}

impl Aggregate {
    fn add(&mut self, name: &'static str, ns: u64) {
        let max_samples = MAX_SAMPLES.load(Ordering::Relaxed);
        let next_id = self.next_id;
        let agg = self.zones.entry(name).or_insert_with(|| {
            self.next_id += 1;
            ZoneAgg {
                id: next_id,
                calls: 0,
                total_ns: 0,
                min_ns: u64::MAX,
                max_ns: 0,
                samples: VecDeque::new(),
            }
        });
        agg.calls += 1;
        agg.total_ns += ns;
        if ns < agg.min_ns {
            agg.min_ns = ns;
        }
        if ns > agg.max_ns {
            agg.max_ns = ns;
        }
        retain_recent(&mut agg.samples, max_samples, ns);
    }

    /// Records one GPU pass duration for `view`/`pass`. The view-name map
    /// lookup does not allocate on the hot path: the `String` key is created
    /// only the first time a view name is seen (so a frame with several GPU
    /// passes holds no per-pass `String` allocation).
    fn add_gpu(&mut self, view: &str, pass: &'static str, ms: f64) {
        let max_samples = MAX_SAMPLES.load(Ordering::Relaxed);
        if !self.gpu.contains_key(view) {
            self.gpu.insert(view.to_owned(), HashMap::new());
        }
        let by_view = self.gpu.get_mut(view).expect("view entry inserted above");
        let agg = by_view.entry(pass).or_insert_with(|| GpuAgg {
            count: 0,
            total_ms: 0.0,
            min_ms: f64::MAX,
            max_ms: 0.0,
            samples: VecDeque::new(),
        });
        agg.count += 1;
        agg.total_ms += ms;
        if ms < agg.min_ms {
            agg.min_ms = ms;
        }
        if ms > agg.max_ms {
            agg.max_ms = ms;
        }
        retain_recent(&mut agg.samples, max_samples, ms);
    }
}

/// Records one GPU pass duration (milliseconds) for `view`/`pass`. Only stored
/// when metrics collection is enabled.
pub fn record_gpu_pass(view: &str, pass: &'static str, ms: f64) {
    if !mode().collects_metrics() || !ms.is_finite() {
        return;
    }
    let mut agg = agg_lock();
    agg.add_gpu(view, pass, ms.max(0.0));
}

/// Convenience wrapper for GPU pass timings: stores `ms` in the
/// [`record_gpu_pass`] table and, with the `tracy` feature and a Tracy mode,
/// adds the same value to a Tracy plot named `gpu/<view>/<pass>` (milliseconds,
/// independent of the adapter's native GPU track).
///
/// Existing callers of [`record_gpu_pass`] keep working unchanged.
pub fn gpu_plot(view: &str, pass: &'static str, ms: f64) {
    if !enabled() || !ms.is_finite() {
        return;
    }
    record_gpu_pass(view, pass, ms);
    #[cfg(feature = "tracy")]
    {
        if mode().emits_tracy() {
            plot_dynamic(&format!("gpu/{view}/{pass}"), ms.max(0.0));
        }
    }
}

// ---------------------------------------------------------------------------
// Tracy plots / messages (only emitted with the `tracy` feature)
// ---------------------------------------------------------------------------

/// Number of points actually forwarded to Tracy plots (diagnostics / tests).
static PLOT_EMITS: AtomicU64 = AtomicU64::new(0);
/// Number of messages actually forwarded to Tracy (diagnostics / tests).
static MESSAGE_EMITS: AtomicU64 = AtomicU64::new(0);

/// How many times a sample was forwarded to a Tracy plot so far (monotonic; not
/// reset by [`reset`]).
pub fn plots_emitted() -> u64 {
    PLOT_EMITS.load(Ordering::Relaxed)
}

/// How many times a message was forwarded to Tracy so far (monotonic; not reset
/// by [`reset`]).
pub fn messages_emitted() -> u64 {
    MESSAGE_EMITS.load(Ordering::Relaxed)
}

/// Emits one value (for example the milliseconds of the last frame or physics
/// step) to the Tracy plot named `name`.
///
/// No-op when the profiler is off, when the mode does not emit Tracy, when no
/// Tracy client is running, or when the `tracy` feature is not compiled in; in
/// those cases the call is a single branch plus a finite check. Non-finite
/// values are dropped. Plot names are cached, so repeated calls with the same
/// static name neither allocate nor leak.
pub fn plot(name: &'static str, value: f64) {
    if !enabled() || !value.is_finite() {
        return;
    }
    #[cfg(feature = "tracy")]
    {
        if mode().emits_tracy() {
            if let Some(client) = tracy_client::Client::running() {
                client.plot(static_plot_name(name), value);
                PLOT_EMITS.fetch_add(1, Ordering::Relaxed);
            }
        }
    }
    #[cfg(not(feature = "tracy"))]
    {
        let _ = name;
    }
}

/// [`plot`] with a run-time built plot name (e.g. `gpu/<view>/<pass>`). The
/// name is interned after its first use, so the leaked string stays bounded by
/// the number of distinct names.
#[cfg(feature = "tracy")]
fn plot_dynamic(name: &str, value: f64) {
    if !enabled() || !value.is_finite() {
        return;
    }
    let Some(client) = tracy_client::Client::running() else {
        return;
    };
    if !mode().emits_tracy() {
        return;
    }
    static NAMES: OnceLock<Mutex<HashMap<String, tracy_client::PlotName>>> = OnceLock::new();
    let map = NAMES.get_or_init(|| Mutex::new(HashMap::new()));
    let plot_name = {
        let mut guard = match map.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        match guard.get(name) {
            Some(p) => *p,
            None => {
                // `PlotName::new_leak` appends the NUL terminator Tracy requires.
                let p = tracy_client::PlotName::new_leak(name.to_owned());
                guard.insert(name.to_owned(), p);
                p
            }
        }
    };
    client.plot(plot_name, value);
    PLOT_EMITS.fetch_add(1, Ordering::Relaxed);
}

/// Cached [`tracy_client::PlotName`] for a `&'static str` plot name.
#[cfg(feature = "tracy")]
fn static_plot_name(name: &'static str) -> tracy_client::PlotName {
    static NAMES: OnceLock<Mutex<HashMap<&'static str, tracy_client::PlotName>>> = OnceLock::new();
    let map = NAMES.get_or_init(|| Mutex::new(HashMap::new()));
    let mut guard = match map.lock() {
        Ok(g) => g,
        Err(poisoned) => poisoned.into_inner(),
    };
    match guard.get(name) {
        Some(p) => *p,
        None => {
            let p = tracy_client::PlotName::new_leak(name.to_owned());
            guard.insert(name, p);
            p
        }
    }
}

/// Emits a text message to Tracy with no callstack attached.
///
/// Same gating as [`plot`]: nothing happens unless the `tracy` feature is
/// compiled in, the mode emits Tracy and a client is running. Meant for rare
/// events (level load, mode switch), not for per-frame logging.
pub fn message(text: &str) {
    if !enabled() {
        return;
    }
    #[cfg(feature = "tracy")]
    {
        if mode().emits_tracy() {
            if let Some(client) = tracy_client::Client::running() {
                // `callstack_depth = 0`: collecting a stack is expensive and a
                // rare event does not need it.
                client.message(text, 0);
                MESSAGE_EMITS.fetch_add(1, Ordering::Relaxed);
            }
        }
    }
    #[cfg(not(feature = "tracy"))]
    {
        let _ = text;
    }
}

/// Formats and emits a message (see [`message`]). The text is only formatted
/// when the message would actually be emitted.
pub fn message_fmt(args: std::fmt::Arguments<'_>) {
    if !enabled() {
        return;
    }
    #[cfg(feature = "tracy")]
    {
        if mode().emits_tracy() && tracy_client::Client::running().is_some() {
            message(&args.to_string());
            return;
        }
    }
    let _ = args;
}

/// Emits a formatted Tracy message (`format_args!` syntax); nothing is
/// formatted when the profiler is off. See [`message_fmt`].
///
/// ```
/// gwe_profiler::tracy_message!("level {} loaded", "labx8");
/// ```
#[macro_export]
macro_rules! tracy_message {
    ($($arg:tt)*) => {{
        if $crate::enabled() {
            $crate::message_fmt(format_args!($($arg)*));
        }
    }};
}

// ---------------------------------------------------------------------------
// Snapshot / export
// ---------------------------------------------------------------------------

/// Aggregated statistics of one CPU zone.
#[derive(Clone, Debug, PartialEq)]
pub struct ZoneStat {
    pub id: u32,
    pub name: &'static str,
    pub calls: u64,
    /// Most recently merged samples retained for percentiles.
    pub samples: usize,
    pub total_ns: u64,
    pub min_ns: u64,
    pub max_ns: u64,
    pub avg_ns: f64,
    pub p50_ns: f64,
    pub p95_ns: f64,
}

impl ZoneStat {
    pub fn total_ms(&self) -> f64 {
        self.total_ns as f64 / 1e6
    }
    pub fn avg_ms(&self) -> f64 {
        self.avg_ns / 1e6
    }
    pub fn p50_ms(&self) -> f64 {
        self.p50_ns / 1e6
    }
    pub fn p95_ms(&self) -> f64 {
        self.p95_ns / 1e6
    }
    pub fn max_ms(&self) -> f64 {
        self.max_ns as f64 / 1e6
    }
    pub fn min_ms(&self) -> f64 {
        self.min_ns as f64 / 1e6
    }
}

/// Aggregated statistics of one GPU pass of one view.
#[derive(Clone, Debug, PartialEq)]
pub struct GpuPassStat {
    pub view: String,
    pub pass: &'static str,
    pub count: u64,
    /// Samples retained for the percentiles (`<= max_samples_per_zone`).
    pub samples: usize,
    pub total_ms: f64,
    pub avg_ms: f64,
    pub p95_ms: f64,
    pub max_ms: f64,
    pub min_ms: f64,
}

/// Snapshot metadata.
#[derive(Clone, Debug, PartialEq)]
pub struct SummaryMeta {
    pub mode: &'static str,
    pub frames: u64,
    pub zones: usize,
    pub gpu_passes: usize,
    /// Cap of retained samples per zone / GPU pass (`max_samples_per_zone`):
    /// the saved sample length of every series is bounded by this value.
    pub max_samples: usize,
    pub tracy_feature: bool,
    pub tracy_running: bool,
    pub uptime_s: f64,
}

/// Aggregated profiling snapshot: CPU zones + GPU passes + metadata.
#[derive(Clone, Debug, PartialEq)]
pub struct Summary {
    pub meta: SummaryMeta,
    pub cpu: Vec<ZoneStat>,
    pub gpu: Vec<GpuPassStat>,
}

impl Summary {
    /// `true` when nothing was recorded.
    pub fn is_empty(&self) -> bool {
        self.cpu.is_empty() && self.gpu.is_empty()
    }
}

/// Nearest-rank percentile of an ascending slice (`p` in `(0, 1]`).
fn percentile(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let idx = ((sorted.len() as f64 * p).ceil() as usize).saturating_sub(1);
    sorted[idx.min(sorted.len() - 1)]
}

fn sorted_f64(mut v: Vec<f64>) -> Vec<f64> {
    v.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    v
}

/// Flushes buffered records and returns the current aggregate.
///
/// CPU zones are sorted by total time (descending), GPU passes by view then
/// pass name.
pub fn snapshot() -> Summary {
    flush_all();
    let agg = agg_lock();
    let mut cpu: Vec<ZoneStat> = agg
        .zones
        .iter()
        .map(|(name, z)| {
            let samples: Vec<f64> = z.samples.iter().map(|&ns| ns as f64).collect();
            let sorted = sorted_f64(samples);
            let calls = z.calls.max(1);
            ZoneStat {
                id: z.id,
                name,
                calls: z.calls,
                samples: z.samples.len(),
                total_ns: z.total_ns,
                min_ns: if z.min_ns == u64::MAX { 0 } else { z.min_ns },
                max_ns: z.max_ns,
                avg_ns: z.total_ns as f64 / calls as f64,
                p50_ns: percentile(&sorted, 0.50),
                p95_ns: percentile(&sorted, 0.95),
            }
        })
        .collect();
    cpu.sort_by(|a, b| {
        b.total_ns
            .cmp(&a.total_ns)
            .then_with(|| a.name.cmp(b.name))
    });

    let mut gpu: Vec<GpuPassStat> = Vec::new();
    for (view, passes) in agg.gpu.iter() {
        for (pass, g) in passes.iter() {
            let sorted = sorted_f64(g.samples.iter().copied().collect());
            let count = g.count.max(1);
            gpu.push(GpuPassStat {
                view: view.clone(),
                pass,
                count: g.count,
                samples: g.samples.len(),
                total_ms: g.total_ms,
                avg_ms: g.total_ms / count as f64,
                p95_ms: percentile(&sorted, 0.95),
                max_ms: g.max_ms,
                min_ms: if g.min_ms == f64::MAX { 0.0 } else { g.min_ms },
            });
        }
    }
    gpu.sort_by(|a, b| a.view.cmp(&b.view).then_with(|| a.pass.cmp(b.pass)));

    Summary {
        meta: SummaryMeta {
            mode: mode().as_str(),
            frames: agg.frames,
            zones: cpu.len(),
            gpu_passes: gpu.len(),
            max_samples: MAX_SAMPLES.load(Ordering::Relaxed),
            tracy_feature: cfg!(feature = "tracy"),
            tracy_running: tracy_running(),
            uptime_s: EPOCH
                .get()
                .map(|e| e.elapsed().as_secs_f64())
                .unwrap_or(0.0),
        },
        cpu,
        gpu,
    }
}

fn json_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out
}

/// Renders `summary` as a JSON document.
///
/// Layout: `{ "meta": {...}, "cpu": [{name, calls, total_ms, avg_ms, p50_ms,
/// p95_ms, max_ms, min_ms}], "gpu": [{view, name, count, avg_ms, p95_ms,
/// max_ms, min_ms}] }`. GPU passes report the pass name under `"name"`.
pub fn to_json(summary: &Summary) -> String {
    let mut s = String::with_capacity(2048);
    s.push_str("{\n  \"meta\": {");
    let _ = write!(
        s,
        "\"mode\": \"{}\", \"frames\": {}, \"zones\": {}, \"gpu_passes\": {}, \
         \"max_samples\": {}, \"tracy_feature\": {}, \"tracy_running\": {}, \"uptime_s\": {:.3}",
        summary.meta.mode,
        summary.meta.frames,
        summary.meta.zones,
        summary.meta.gpu_passes,
        summary.meta.max_samples,
        summary.meta.tracy_feature,
        summary.meta.tracy_running,
        summary.meta.uptime_s
    );
    s.push_str("},\n  \"cpu\": [");
    for (i, z) in summary.cpu.iter().enumerate() {
        if i > 0 {
            s.push(',');
        }
        let _ = write!(
            s,
            "\n    {{\"name\": \"{}\", \"calls\": {}, \"samples\": {}, \"total_ms\": {:.4}, \"avg_ms\": {:.4}, \
             \"p50_ms\": {:.4}, \"p95_ms\": {:.4}, \"max_ms\": {:.4}, \"min_ms\": {:.4}}}",
            json_escape(z.name),
            z.calls,
            z.samples,
            z.total_ms(),
            z.avg_ms(),
            z.p50_ms(),
            z.p95_ms(),
            z.max_ms(),
            z.min_ms()
        );
    }
    if !summary.cpu.is_empty() {
        s.push_str("\n  ");
    }
    s.push_str("],\n  \"gpu\": [");
    for (i, g) in summary.gpu.iter().enumerate() {
        if i > 0 {
            s.push(',');
        }
        let _ = write!(
            s,
            "\n    {{\"view\": \"{}\", \"name\": \"{}\", \"count\": {}, \"samples\": {}, \"avg_ms\": {:.4}, \
             \"p95_ms\": {:.4}, \"max_ms\": {:.4}, \"min_ms\": {:.4}}}",
            json_escape(&g.view),
            json_escape(g.pass),
            g.count,
            g.samples,
            g.avg_ms,
            g.p95_ms,
            g.max_ms,
            g.min_ms
        );
    }
    if !summary.gpu.is_empty() {
        s.push_str("\n  ");
    }
    s.push_str("]\n}\n");
    s
}

/// Writes the current aggregate as a JSON document to `path`.
pub fn write_json(path: impl AsRef<Path>) -> std::io::Result<()> {
    let summary = snapshot();
    std::fs::write(path, to_json(&summary))
}

/// Renders `summary` as CSV (section column: `cpu`/`gpu`).
pub fn to_csv(summary: &Summary) -> String {
    let mut s = String::from(
        "section,name,view,calls,total_ms,avg_ms,p50_ms,p95_ms,max_ms,min_ms\n",
    );
    for z in &summary.cpu {
        let _ = writeln!(
            s,
            "cpu,{name},,{calls},{total:.4},{avg:.4},{p50:.4},{p95:.4},{max:.4},{min:.4}",
            name = z.name,
            calls = z.calls,
            total = z.total_ms(),
            avg = z.avg_ms(),
            p50 = z.p50_ms(),
            p95 = z.p95_ms(),
            max = z.max_ms(),
            min = z.min_ms()
        );
    }
    for g in &summary.gpu {
        let _ = writeln!(
            s,
            "gpu,{}, {}, {}, {:.4}, {:.4}, , {:.4}, {:.4}, {:.4}",
            g.pass, g.view, g.count, g.total_ms, g.avg_ms, g.p95_ms, g.max_ms, g.min_ms
        );
    }
    s
}

/// Writes the current aggregate as CSV to `path`.
pub fn write_csv(path: impl AsRef<Path>) -> std::io::Result<()> {
    let summary = snapshot();
    std::fs::write(path, to_csv(&summary))
}

/// Human-readable CPU/GPU table (`top` zones by total time; `0` = all).
pub fn format_table(summary: &Summary, top: usize) -> String {
    let mut s = String::new();
    let _ = writeln!(
        s,
        "==== profiler: mode {} | frames {} | zones {} | GPU passes {} | tracy feature {} running {} | uptime {:.2} s ====",
        summary.meta.mode,
        summary.meta.frames,
        summary.meta.zones,
        summary.meta.gpu_passes,
        summary.meta.tracy_feature,
        summary.meta.tracy_running,
        summary.meta.uptime_s
    );
    if summary.cpu.is_empty() {
        let _ = writeln!(s, "CPU zones: (empty)");
    } else {
        let _ = writeln!(
            s,
            "CPU zones (sorted by total):\n  {:<36} {:>8} {:>8} {:>10} {:>9} {:>9} {:>9} {:>9} {:>9}",
            "zone", "calls", "samples", "total ms", "avg ms", "p50 ms", "p95 ms", "max ms", "min ms"
        );
        let limit = if top == 0 { summary.cpu.len() } else { top.min(summary.cpu.len()) };
        for z in summary.cpu.iter().take(limit) {
            let _ = writeln!(
                s,
                "  {:<36} {:>8} {:>8} {:>10.3} {:>9.4} {:>9.4} {:>9.4} {:>9.4} {:>9.4}",
                z.name,
                z.calls,
                z.samples,
                z.total_ms(),
                z.avg_ms(),
                z.p50_ms(),
                z.p95_ms(),
                z.max_ms(),
                z.min_ms()
            );
        }
        if limit < summary.cpu.len() {
            let _ = writeln!(s, "  ... {} more zones", summary.cpu.len() - limit);
        }
    }
    if summary.gpu.is_empty() {
        let _ = writeln!(s, "GPU passes: (empty)");
    } else {
        let _ = writeln!(
            s,
            "GPU passes:\n  {:<12} {:<14} {:>8} {:>8} {:>10} {:>9} {:>9} {:>9} {:>9}",
            "view", "pass", "count", "samples", "total ms", "avg ms", "p95 ms", "max ms", "min ms"
        );
        for g in &summary.gpu {
            let _ = writeln!(
                s,
                "  {:<12} {:<14} {:>8} {:>8} {:>10.3} {:>9.4} {:>9.4} {:>9.4} {:>9.4}",
                g.view,
                g.pass,
                g.count,
                g.samples,
                g.total_ms,
                g.avg_ms,
                g.p95_ms,
                g.max_ms,
                g.min_ms
            );
        }
    }
    s
}

/// Prints the CPU/GPU summary table to stdout.
pub fn print_table() {
    let summary = snapshot();
    print!("{}", format_table(&summary, 64));
}

/// Prints the summary table to stdout limited to `top` CPU zones.
pub fn print_table_top(top: usize) {
    let summary = snapshot();
    print!("{}", format_table(&summary, top));
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex as StdMutex;

    /// Global state is shared by all tests in this binary: serialize them.
    static TEST_LOCK: StdMutex<()> = StdMutex::new(());

    fn guard() -> MutexGuard<'static, ()> {
        let g = match TEST_LOCK.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        reset();
        g
    }

    fn metrics() -> ProfileConfig {
        ProfileConfig {
            mode: ProfileMode::Metrics,
            ..ProfileConfig::default()
        }
    }

    #[test]
    fn off_mode_is_inert_and_records_nothing() {
        let _lock = guard();
        set_mode(ProfileMode::Off);
        assert!(!enabled());
        assert_eq!(mode(), ProfileMode::Off);
        for _ in 0..100 {
            let z = crate::zone!("off/zone");
            assert!(!z.is_active());
            assert_eq!(z.name(), "");
        }
        // Even a direct record call is dropped while off.
        record_ns("off/direct", 1_000);
        frame_mark!();
        let s = snapshot();
        assert!(s.cpu.is_empty(), "no zones must be recorded while off: {:?}", s.cpu);
        assert_eq!(s.meta.frames, 0);
        assert!(s.is_empty());
    }

    #[test]
    fn detail_follows_runtime_mode_without_adding_metrics() {
        let _lock = guard();
        for profile in [
            ProfileMode::Off,
            ProfileMode::Metrics,
            ProfileMode::All,
            ProfileMode::Tracy,
        ] {
            set_mode(profile);
            let active = cfg!(feature = "tracy") && profile.emits_tracy();
            std::thread::spawn(move || {
                let owner = crate::zone!("test/owner");
                let detail = crate::tracy_zone!("test/detail");
                assert_eq!(detail.is_active(), active);
                assert_eq!(detail.elapsed_us(), 0.0);
                assert_eq!(owner.is_active(), active || profile.collects_metrics());
            })
            .join()
            .unwrap();
            let summary = snapshot();
            assert_eq!(summary.cpu.len(), usize::from(profile.collects_metrics()));
            if let Some(entry) = summary.cpu.first() {
                assert_eq!(entry.name, "test/owner");
            }
            reset();
        }
        set_mode(ProfileMode::Off);
    }

    #[test]
    fn disabled_guard_has_zero_duration() {
        let _lock = guard();
        set_mode(ProfileMode::Off);
        let z = Zone::disabled();
        assert_eq!(z.elapsed_us(), 0.0);
        assert!(!z.is_active());
    }

    #[test]
    fn metrics_mode_records_zone_duration() {
        let _lock = guard();
        init(metrics());
        assert!(enabled());
        {
            let z = crate::zone!("metrics/work");
            assert!(z.is_active());
            assert_eq!(z.name(), "metrics/work");
            let spin = Instant::now();
            while spin.elapsed().as_micros() < 200 {
                std::hint::spin_loop();
            }
        }
        frame_mark!();
        let s = snapshot();
        assert_eq!(s.meta.frames, 1);
        let z = s.cpu.iter().find(|z| z.name == "metrics/work").expect("zone recorded");
        assert_eq!(z.calls, 1);
        assert!(z.max_ns >= 200_000, "duration ns = {}", z.max_ns);
        assert_eq!(z.min_ns, z.max_ns);
        assert!((z.avg_ns - z.max_ns as f64).abs() < 1.0);
    }

    #[test]
    fn nested_zones_are_independent() {
        let _lock = guard();
        init(metrics());
        {
            let _outer = crate::zone!("nest/outer");
            {
                let _inner = crate::zone!("nest/inner");
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
        }
        let s = snapshot();
        let outer = s.cpu.iter().find(|z| z.name == "nest/outer").unwrap();
        let inner = s.cpu.iter().find(|z| z.name == "nest/inner").unwrap();
        assert_eq!(outer.calls, 1);
        assert_eq!(inner.calls, 1);
        assert!(outer.max_ns >= inner.max_ns, "outer {} inner {}", outer.max_ns, inner.max_ns);
    }

    #[test]
    fn multithreaded_tls_records_are_merged() {
        let _lock = guard();
        init(metrics());
        const THREADS: usize = 4;
        const PER_THREAD: usize = 250;
        let mut handles = Vec::new();
        for _ in 0..THREADS {
            handles.push(std::thread::spawn(move || {
                for _ in 0..PER_THREAD {
                    let _z = crate::zone!("mt/work");
                }
            }));
        }
        for h in handles {
            h.join().unwrap();
        }
        frame_mark!();
        let s = snapshot();
        let z = s.cpu.iter().find(|z| z.name == "mt/work").expect("merged zone");
        assert_eq!(z.calls, (THREADS * PER_THREAD) as u64);
        assert!(z.total_ns > 0);
    }

    #[test]
    fn multithreaded_live_threads_are_flushed_by_frame_mark() {
        let _lock = guard();
        init(metrics());
        // A worker that stays alive while the main thread ends the frame:
        // its records must still be merged by `on_frame_end`.
        let (tx, rx) = std::sync::mpsc::channel::<()>();
        let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
        let worker = std::thread::spawn(move || {
            for _ in 0..10 {
                let _z = crate::zone!("live/work");
            }
            done_tx.send(()).unwrap();
            rx.recv().unwrap();
        });
        done_rx.recv().unwrap();
        frame_mark!();
        let s = snapshot();
        let z = s.cpu.iter().find(|z| z.name == "live/work").expect("live thread zone");
        assert_eq!(z.calls, 10);
        tx.send(()).unwrap();
        worker.join().unwrap();
    }

    #[test]
    fn percentiles_follow_nearest_rank() {
        let _lock = guard();
        init(metrics());
        for i in 1..=100u64 {
            record_ns("pct/series", i * 1_000);
        }
        let s = snapshot();
        let z = s.cpu.iter().find(|z| z.name == "pct/series").unwrap();
        assert_eq!(z.calls, 100);
        assert_eq!(z.max_ns, 100_000);
        assert_eq!(z.min_ns, 1_000);
        assert!((z.p50_ns - 50_000.0).abs() < 1.0, "p50 = {}", z.p50_ns);
        assert!((z.p95_ns - 95_000.0).abs() < 1.0, "p95 = {}", z.p95_ns);
        assert!((z.total_ns as f64 - 5_050_000.0).abs() < 1.0);
        assert!((z.avg_ns - 50_500.0).abs() < 1.0);
    }

    #[test]
    fn rolling_window_keeps_exact_totals() {
        let _lock = guard();
        init(ProfileConfig {
            mode: ProfileMode::Metrics,
            max_samples_per_zone: 64,
            ..ProfileConfig::default()
        });
        for i in 1..=1000u64 {
            record_ns("thin/series", i);
        }
        let s = snapshot();
        let z = s.cpu.iter().find(|z| z.name == "thin/series").unwrap();
        assert_eq!(z.calls, 1000);
        assert_eq!(z.total_ns, 500_500);
        assert_eq!(z.max_ns, 1000);
        assert_eq!(z.samples, 64);
        assert_eq!(z.p95_ns, 997.0);
    }

    #[test]
    fn reset_rejects_pending_tls_and_zones_open_across_the_boundary() {
        let _lock = guard();
        init(metrics());
        let barrier = std::sync::Barrier::new(2);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                let old = crate::zone!("before/open");
                record_ns("before/worker", 10);
                barrier.wait();
                barrier.wait();
                drop(old);
                record_ns("after/worker", 20);
            });
            barrier.wait();
            record_ns("before/main", 10);
            reset();
            barrier.wait();
        });
        let s = snapshot();
        assert_eq!(s.cpu.len(), 1);
        assert_eq!(s.cpu[0].name, "after/worker");
        assert_eq!(s.cpu[0].total_ns, 20);
    }

    #[test]
    fn periodic_spikes_survive_many_cpu_and_gpu_window_wraps() {
        let _lock = guard();
        init(ProfileConfig { max_samples_per_zone: 96, ..metrics() });
        for period in [2, 3, 16] {
            reset();
            for i in 0..3840 {
                let value = if i % period == 1 { 100 } else { 1 };
                record_ns("cpu", value);
                record_gpu_pass("view", "pass", value as f64);
            }
            let s = snapshot();
            assert_eq!(s.cpu[0].p95_ns, 100.0);
            assert_eq!(s.gpu[0].p95_ms, 100.0);
            assert_eq!(s.cpu[0].samples, 96);
            assert_eq!(s.gpu[0].samples, 96);
        }
    }

    #[test]
    fn gpu_passes_are_aggregated() {
        let _lock = guard();
        init(metrics());
        for i in 0..10 {
            record_gpu_pass("Primary", "Scene", 1.0 + i as f64 * 0.1);
            record_gpu_pass("ScopeLens", "Scene", 0.5);
        }
        let s = snapshot();
        assert_eq!(s.gpu.len(), 2);
        let primary = s.gpu.iter().find(|g| g.view == "Primary").unwrap();
        assert_eq!(primary.pass, "Scene");
        assert_eq!(primary.count, 10);
        assert!((primary.avg_ms - 1.45).abs() < 1e-9);
        assert!((primary.max_ms - 1.9).abs() < 1e-9);
        assert!((primary.p95_ms - 1.9).abs() < 1e-9);
        // Off: nothing recorded.
        set_mode(ProfileMode::Off);
        record_gpu_pass("Primary", "Scene", 5.0);
        assert!(snapshot().gpu.len() == 2);
    }

    #[test]
    fn add_gpu_reuses_the_view_entry_without_growing_the_map() {
        let mut agg = Aggregate::default();
        agg.add_gpu("Primary", "Scene", 1.0);
        agg.add_gpu("Primary", "Shadow", 0.25);
        let cap = agg.gpu.capacity();
        for i in 0..200 {
            agg.add_gpu("Primary", "Scene", 1.0 + i as f64 * 0.01);
            agg.add_gpu("ScopeLens", "Scene", 0.5);
        }
        // One entry per distinct view name (the `String` key is not
        // re-created/inserted on every pass) and one aggregate per pass.
        assert_eq!(agg.gpu.len(), 2);
        assert_eq!(agg.gpu.capacity(), cap);
        let primary = agg.gpu.get("Primary").unwrap();
        assert_eq!(primary.len(), 2);
        assert_eq!(primary["Scene"].count, 201);
        assert_eq!(primary["Shadow"].count, 1);
        assert_eq!(agg.gpu.get("ScopeLens").unwrap()["Scene"].count, 200);
    }

    #[test]
    fn json_is_valid_and_has_expected_fields() {
        let _lock = guard();
        init(metrics());
        {
            let _z = crate::zone!("json/zone");
        }
        record_gpu_pass("Primary", "Scene", 1.25);
        frame_mark!();
        let summary = snapshot();
        let text = to_json(&summary);
        let parsed: serde_json::Value = serde_json::from_str(&text).expect("valid JSON");
        assert_eq!(parsed["meta"]["mode"], "metrics");
        assert_eq!(parsed["meta"]["frames"], 1);
        assert!(parsed["meta"]["zones"].as_u64().unwrap() >= 1);
        let cpu = parsed["cpu"].as_array().unwrap();
        let zone = cpu.iter().find(|z| z["name"] == "json/zone").expect("cpu zone in json");
        assert_eq!(zone["calls"], 1);
        assert!(zone["total_ms"].as_f64().unwrap() >= 0.0);
        assert!(zone["avg_ms"].is_number());
        assert!(zone["p95_ms"].is_number());
        assert!(zone["max_ms"].is_number());
        let gpu = parsed["gpu"].as_array().unwrap();
        let pass = gpu.iter().find(|g| g["view"] == "Primary" && g["name"] == "Scene").unwrap();
        assert_eq!(pass["count"], 1);
        assert!((pass["avg_ms"].as_f64().unwrap() - 1.25).abs() < 1e-9);
        assert!(pass["p95_ms"].is_number());
        assert!(pass["max_ms"].is_number());

        // write_json writes the same document to disk.
        let path = std::env::temp_dir().join("gwe_profiler_test_metrics.json");
        write_json(&path).expect("write_json");
        let on_disk: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).expect("file is JSON");
        assert_eq!(on_disk["meta"]["mode"], "metrics");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn empty_summary_json_is_valid() {
        let _lock = guard();
        set_mode(ProfileMode::Off);
        let text = to_json(&snapshot());
        let parsed: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(parsed["cpu"].as_array().unwrap().len(), 0);
        assert_eq!(parsed["gpu"].as_array().unwrap().len(), 0);
        assert_eq!(parsed["meta"]["mode"], "off");
    }

    #[test]
    fn mode_strings_roundtrip() {
        for m in [ProfileMode::Off, ProfileMode::Metrics, ProfileMode::Tracy, ProfileMode::All] {
            assert_eq!(ProfileMode::parse(m.as_str()), Some(m));
        }
        assert_eq!(ProfileMode::parse("OFF"), Some(ProfileMode::Off));
        assert_eq!(ProfileMode::parse(" nope "), None);
        assert!(ProfileMode::All.collects_metrics() && ProfileMode::All.emits_tracy());
        assert!(!ProfileMode::Off.collects_metrics() && !ProfileMode::Off.emits_tracy());
        assert!(ProfileMode::Metrics.collects_metrics() && !ProfileMode::Metrics.emits_tracy());
        assert!(!ProfileMode::Tracy.collects_metrics() && ProfileMode::Tracy.emits_tracy());
    }

    #[test]
    fn switching_mode_off_stops_recording() {
        let _lock = guard();
        init(metrics());
        record_ns("switch/a", 10);
        set_mode(ProfileMode::Off);
        record_ns("switch/a", 10);
        {
            let _z = crate::zone!("switch/a");
        }
        let s = snapshot();
        let z = s.cpu.iter().find(|z| z.name == "switch/a");
        assert_eq!(z.map(|z| z.calls), Some(1));
    }

    #[test]
    fn tracy_mode_without_feature_keeps_metrics_off_but_does_not_panic() {
        let _lock = guard();
        set_mode(ProfileMode::Tracy);
        assert!(enabled());
        {
            let _z = crate::zone!("tracy/zone");
        }
        frame_mark!();
        let s = snapshot();
        // Without the `tracy` feature (and without metrics) nothing is recorded.
        if !cfg!(feature = "tracy") {
            assert!(s.cpu.is_empty());
            assert!(!tracy_running());
        }
        set_mode(ProfileMode::Off);
    }

    #[test]
    fn table_and_csv_are_rendered() {
        let _lock = guard();
        init(metrics());
        record_ns("table/zone", 2_000_000);
        record_gpu_pass("Primary", "Scene", 2.5);
        let s = snapshot();
        let table = format_table(&s, 10);
        assert!(table.contains("table/zone"), "{table}");
        assert!(table.contains("Primary"), "{table}");
        let csv = to_csv(&s);
        assert!(csv.starts_with("section,name,view,calls,total_ms"));
        assert!(csv.contains("table/zone"));
        let empty = format_table(&Summary {
            meta: SummaryMeta {
                mode: "off",
                frames: 0,
                zones: 0,
                gpu_passes: 0,
                max_samples: 0,
                tracy_feature: false,
                tracy_running: false,
                uptime_s: 0.0,
            },
            cpu: Vec::new(),
            gpu: Vec::new(),
        }, 10);
        assert!(empty.contains("CPU zones: (empty)"));
        assert!(empty.contains("GPU passes: (empty)"));
    }

    #[test]
    fn saved_sample_length_is_reported_per_zone_and_gpu_pass() {
        let _lock = guard();
        init(ProfileConfig {
            mode: ProfileMode::Metrics,
            max_samples_per_zone: 64,
            ..ProfileConfig::default()
        });
        for i in 1..=10u64 {
            record_ns("kept/small", i);
        }
        for i in 1..=1000u64 {
            record_ns("kept/thinned", i);
        }
        for i in 1..=20 {
            record_gpu_pass("Primary", "Scene", i as f64 * 0.1);
        }
        let s = snapshot();
        assert_eq!(s.meta.max_samples, 64);
        let small = s.cpu.iter().find(|z| z.name == "kept/small").unwrap();
        assert_eq!(small.calls, 10);
        assert_eq!(small.samples, 10, "all samples kept below the cap");
        let thinned = s.cpu.iter().find(|z| z.name == "kept/thinned").unwrap();
        assert_eq!(thinned.calls, 1000, "calls stay exact after thinning");
        assert!(
            thinned.samples <= 64 && thinned.samples >= 33,
            "thinned samples {} must stay within the cap",
            thinned.samples
        );
        let pass = s.gpu.iter().find(|g| g.view == "Primary").unwrap();
        assert_eq!(pass.count, 20);
        assert_eq!(pass.samples, 20);
        let text = to_json(&s);
        let parsed: serde_json::Value = serde_json::from_str(&text).expect("valid JSON");
        assert_eq!(parsed["meta"]["max_samples"], 64);
        let zone = parsed["cpu"]
            .as_array()
            .unwrap()
            .iter()
            .find(|z| z["name"] == "kept/thinned")
            .unwrap();
        assert_eq!(zone["samples"].as_u64().unwrap(), thinned.samples as u64);
        let gpu = parsed["gpu"]
            .as_array()
            .unwrap()
            .iter()
            .find(|g| g["view"] == "Primary")
            .unwrap();
        assert_eq!(gpu["samples"], 20);
        let table = format_table(&s, 10);
        assert!(table.contains("samples"), "{table}");
        assert!(table.contains("kept/thinned"), "{table}");
    }

    #[test]
    fn plot_and_message_are_inert_when_off() {
        let _lock = guard();
        set_mode(ProfileMode::Off);
        let plots = plots_emitted();
        let messages = messages_emitted();
        plot("test/plot", 1.0);
        message("test message");
        message_fmt(format_args!("test {} {}", 1, "x"));
        crate::tracy_message!("test {}", 2);
        gpu_plot("Primary", "Scene", 1.5);
        assert_eq!(plots_emitted(), plots);
        assert_eq!(messages_emitted(), messages);
        let s = snapshot();
        assert!(s.gpu.is_empty(), "gpu_plot must not record while off: {:?}", s.gpu);
        assert!(s.cpu.is_empty());
    }

    #[test]
    fn plot_and_message_are_no_ops_in_metrics_mode() {
        let _lock = guard();
        init(metrics());
        let plots = plots_emitted();
        let messages = messages_emitted();
        for _ in 0..10 {
            plot("test/metrics_plot", 2.5);
            message("metrics message");
            message_fmt(format_args!("metrics {}", 42));
        }
        // Metrics mode does not emit Tracy data: nothing is forwarded.
        assert_eq!(plots_emitted(), plots);
        assert_eq!(messages_emitted(), messages);
        // Non-finite plot values are dropped instead of reaching the plot.
        plot("test/nan", f64::NAN);
        plot("test/inf", f64::INFINITY);
        assert_eq!(plots_emitted(), plots);
        assert!(snapshot().cpu.is_empty());
    }

    #[test]
    fn gpu_plot_records_the_pass_and_keeps_record_gpu_pass_working() {
        let _lock = guard();
        init(metrics());
        gpu_plot("Primary", "Scene", 1.5);
        gpu_plot("Primary", "Scene", 2.5);
        // The legacy entry point keeps working exactly as before.
        record_gpu_pass("Primary", "Scene", 3.0);
        record_gpu_pass("ScopeLens", "Scene", 0.5);
        let s = snapshot();
        let primary = s.gpu.iter().find(|g| g.view == "Primary").unwrap();
        assert_eq!(primary.pass, "Scene");
        assert_eq!(primary.count, 3);
        assert!((primary.avg_ms - 7.0 / 3.0).abs() < 1e-9, "avg = {}", primary.avg_ms);
        assert!((primary.max_ms - 3.0).abs() < 1e-9);
        let lens = s.gpu.iter().find(|g| g.view == "ScopeLens").unwrap();
        assert_eq!(lens.count, 1);
        // `record_gpu_pass` alone does not emit a plot point.
        let plots = plots_emitted();
        record_gpu_pass("Primary", "Scene", 1.0);
        assert_eq!(plots_emitted(), plots);
    }

    #[test]
    fn plot_and_message_follow_the_tracy_mode() {
        let _lock = guard();
        set_mode(ProfileMode::Tracy);
        let plots = plots_emitted();
        let messages = messages_emitted();
        plot("test/tracy_plot", 1.25);
        plot("test/tracy_plot", 2.25); // same static name: cached PlotName
        plot("test/other_plot", 0.5);
        message("tracy message");
        message_fmt(format_args!("tracy {} {}", 1, 2));
        crate::tracy_message!("tracy macro {}", 3);
        gpu_plot("Primary", "Scene", 1.5);
        gpu_plot("Primary", "Scene", 2.0);
        assert!(snapshot().gpu.is_empty());
        if cfg!(feature = "tracy") {
            // `set_mode(Tracy)` starts a client: every point and message is forwarded.
            assert_eq!(plots_emitted(), plots + 5);
            assert_eq!(messages_emitted(), messages + 3);
        } else {
            // Without the `tracy` feature nothing can be emitted.
            assert_eq!(plots_emitted(), plots);
            assert_eq!(messages_emitted(), messages);
        }
        set_mode(ProfileMode::Off);
        // Switching off drops further plots/messages even with a live client.
        plot("test/tracy_plot", 3.0);
        message("off message");
        gpu_plot("Primary", "Scene", 3.0);
        if cfg!(feature = "tracy") {
            assert_eq!(plots_emitted(), plots + 5);
            assert_eq!(messages_emitted(), messages + 3);
        }
    }
}
