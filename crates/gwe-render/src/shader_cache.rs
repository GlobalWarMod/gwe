//! SPIR-V compilation cache for the external WGSL shaders.
//!
//! Layout of `<root>/appdata/shaders_cache/gwe/`:
//! * `<stem>-<hash>.spv` — SPIR-V words emitted by `naga::back::spv` for the
//!   preprocessed WGSL text;
//! * `<stem>-<hash>.json` — metadata of that entry (hash of the preprocessed
//!   source + flags + adapter/driver + naga/wgpu versions + size/checksum of
//!   the `.spv` payload).
//!
//! The hash covers everything that can change the generated SPIR-V (source
//! text, `hdr` flag, template variables, adapter/driver identity, naga and
//! wgpu versions), so a stale entry is never picked up. A missing, truncated
//! or corrupted entry is deleted and rebuilt on the spot. Cache I/O failures
//! never fail rendering: the shader still compiles, it just is not persisted.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use gwe_rhi::{ShaderEntryPoint, ShaderStage};

/// naga version the SPIR-V was generated with (`Cargo.toml`).
pub const NAGA_VERSION: &str = "31.0.1";
/// wgpu version the SPIR-V is fed into (`Cargo.toml`).
pub const WGPU_VERSION: &str = "31.0.1";

static CACHE_HITS: AtomicU64 = AtomicU64::new(0);
static CACHE_MISSES: AtomicU64 = AtomicU64::new(0);
static CACHE_BYTES: AtomicU64 = AtomicU64::new(0);

/// Resets the per-process cache counters (called on `init_shader_files` and
/// at the start of `Renderer::new` so the log line describes one startup).
pub fn reset_stats() {
    CACHE_HITS.store(0, Ordering::Relaxed);
    CACHE_MISSES.store(0, Ordering::Relaxed);
    CACHE_BYTES.store(0, Ordering::Relaxed);
}

/// Records one shader source lookup (`hit` = served from the SPIR-V cache).
pub fn record_lookup(hit: bool, spv_bytes: u64) {
    if hit {
        CACHE_HITS.fetch_add(1, Ordering::Relaxed);
    } else {
        CACHE_MISSES.fetch_add(1, Ordering::Relaxed);
    }
    CACHE_BYTES.fetch_add(spv_bytes, Ordering::Relaxed);
}

/// `(hits, misses, spv_bytes_written)` since the last [`reset_stats`].
pub fn stats() -> (u64, u64, u64) {
    (
        CACHE_HITS.load(Ordering::Relaxed),
        CACHE_MISSES.load(Ordering::Relaxed),
        CACHE_BYTES.load(Ordering::Relaxed),
    )
}

/// Stable identity of the adapter/driver that produced the SPIR-V and will
/// consume it again (`AdapterInfo` flattened into one line).
pub fn adapter_key(info: &gwe_rhi::AdapterInfo) -> String {
    format!(
        "{}|{}|{}|{}|{}|{}|{}",
        info.name, info.backend, info.device_type, info.vendor, info.device, info.driver,
        info.driver_info
    )
}

const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;

fn fnv1a64_update(mut hash: u64, bytes: &[u8]) -> u64 {
    for &b in bytes {
        hash ^= b as u64;
        hash = hash.wrapping_mul(FNV_PRIME);
    }
    hash
}

fn fnv1a64(bytes: &[u8]) -> u64 {
    fnv1a64_update(FNV_OFFSET, bytes)
}

struct KeyHasher(u64);

impl KeyHasher {
    fn new() -> Self {
        Self(fnv1a64_update(FNV_OFFSET, b"gwe-shader-cache-v1"))
    }

    fn field(&mut self, text: &str) {
        self.0 = fnv1a64_update(self.0, text.as_bytes());
        // Field separator that cannot appear in the textual fields.
        self.0 = fnv1a64_update(self.0, &[0xff]);
    }
}

/// Hash of everything that determines the generated SPIR-V.
pub fn cache_key(
    file: &str,
    hdr: bool,
    vars: &[(&str, &str)],
    src: &str,
    adapter: &str,
) -> String {
    let mut h = KeyHasher::new();
    h.field(NAGA_VERSION);
    h.field(WGPU_VERSION);
    h.field(file);
    h.field(if hdr { "hdr" } else { "legacy" });
    for (k, v) in vars {
        h.field(k);
        h.field(v);
    }
    h.field(adapter);
    h.field(src);
    format!("{:016x}", h.0)
}

fn stem_of(file: &str) -> String {
    let stem = file.strip_suffix(".wgsl").unwrap_or(file);
    stem.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

fn entry_paths(cache_dir: &Path, file: &str, key: &str) -> (PathBuf, PathBuf) {
    let base = format!("{}-{}", stem_of(file), key);
    (
        cache_dir.join(format!("{base}.spv")),
        cache_dir.join(format!("{base}.json")),
    )
}

fn json_escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 8);
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out
}

fn json_string_field(json: &str, name: &str) -> Option<String> {
    let needle = format!("\"{name}\":\"");
    let start = json.find(&needle)? + needle.len();
    let rest = &json[start..];
    let end = rest.find('"')?;
    Some(rest[..end].to_string())
}

fn read_spv_words(bytes: &[u8]) -> Option<Vec<u32>> {
    if bytes.is_empty() || bytes.len() % 4 != 0 {
        return None;
    }
    let words: Vec<u32> = bytes
        .chunks_exact(4)
        .map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]]))
        .collect();
    // SPIR-V magic number (little endian) guards against a random blob.
    if words.first() != Some(&0x0723_0203) {
        return None;
    }
    Some(words)
}

fn spv_to_bytes(words: &[u32]) -> Vec<u8> {
    let mut out = Vec::with_capacity(words.len() * 4);
    for w in words {
        out.extend_from_slice(&w.to_le_bytes());
    }
    out
}

/// Writes `data` next to `path` and renames it into place so a crash never
/// leaves a half-written cache entry.
fn write_atomic(path: &Path, data: &[u8]) -> std::io::Result<()> {
    let tmp = path.with_extension(format!(
        "{}.tmp",
        path.extension().and_then(|e| e.to_str()).unwrap_or("tmp")
    ));
    std::fs::write(&tmp, data)?;
    std::fs::rename(&tmp, path).or_else(|_| {
        let _ = std::fs::remove_file(&tmp);
        std::fs::write(path, data)
    })
}

/// Parses and validates preprocessed WGSL with naga.
fn parse_and_validate_wgsl(
    name: &str,
    src: &str,
) -> Result<(naga::Module, naga::valid::ModuleInfo), String> {
    let module = naga::front::wgsl::parse_str(src)
        .map_err(|e| format!("{name}: WGSL parse error:\n{}", e.emit_to_string(src)))?;
    let mut validator = naga::valid::Validator::new(
        naga::valid::ValidationFlags::all(),
        naga::valid::Capabilities::empty(),
    );
    let info = validator
        .validate(&module)
        .map_err(|e| format!("{name}: WGSL validation error:\n{}", e.emit_to_string(src)))?;
    Ok((module, info))
}

fn write_spirv(
    name: &str,
    module: &naga::Module,
    info: &naga::valid::ModuleInfo,
) -> Result<Vec<u32>, String> {
    let options = naga::back::spv::Options {
        lang_version: (1, 0),
        flags: naga::back::spv::WriterFlags::LABEL_VARYINGS
            | naga::back::spv::WriterFlags::FORCE_POINT_SIZE,
        // WGSL `@group(g) @binding(b)` maps 1:1 to SPIR-V DescriptorSet/Binding;
        // our pipeline layouts bind resources at exactly those indices.
        fake_missing_bindings: true,
        capabilities: None,
        bounds_check_policies: naga::proc::BoundsCheckPolicies {
            index: naga::proc::BoundsCheckPolicy::Restrict,
            buffer: naga::proc::BoundsCheckPolicy::Restrict,
            image_load: naga::proc::BoundsCheckPolicy::Restrict,
            binding_array: naga::proc::BoundsCheckPolicy::Unchecked,
        },
        zero_initialize_workgroup_memory:
            naga::back::spv::ZeroInitializeWorkgroupMemoryMode::Native,
        force_loop_bounding: true,
        ..Default::default()
    };
    naga::back::spv::write_vec(module, info, &options, None)
        .map_err(|e| format!("{name}: SPIR-V generation error: {e}"))
}

/// Compiles preprocessed WGSL to SPIR-V with naga (parse + validate + spv-out).
pub fn compile_wgsl(name: &str, src: &str) -> Result<Vec<u32>, String> {
    let (module, info) = parse_and_validate_wgsl(name, src)?;
    write_spirv(name, &module, &info)
}

/// Entry points of a parsed WGSL module: name, stage and compute workgroup
/// size (`@workgroup_size` from naga's parsed representation, never guessed
/// from source text). Errors when the module declares no entry points or an
/// unsupported stage.
pub fn entry_points_from_module(module: &naga::Module) -> Result<Vec<ShaderEntryPoint>, String> {
    let mut out = Vec::with_capacity(module.entry_points.len());
    for ep in &module.entry_points {
        let stage = match ep.stage {
            naga::ShaderStage::Vertex => ShaderStage::Vertex,
            naga::ShaderStage::Fragment => ShaderStage::Fragment,
            naga::ShaderStage::Compute => ShaderStage::Compute,
            other => {
                return Err(format!(
                    "entry point `{}` has unsupported stage {other:?}",
                    ep.name
                ))
            }
        };
        // naga stores `[0; 3]` for non-compute entry points; the contract
        // defines `[1, 1, 1]` there and passes the compute `@workgroup_size`
        // attribute through verbatim.
        let workgroup_size = match stage {
            ShaderStage::Compute => ep.workgroup_size,
            ShaderStage::Vertex | ShaderStage::Fragment => [1, 1, 1],
        };
        out.push(ShaderEntryPoint {
            name: ep.name.clone(),
            stage,
            workgroup_size,
        });
    }
    if out.is_empty() {
        return Err("module declares no entry points".to_string());
    }
    Ok(out)
}

/// Parses WGSL text with naga and returns its entry point metadata. Errors
/// (with the shader file name) when the source does not parse or declares no
/// entry points.
pub fn parse_wgsl_entry_points(file: &str, src: &str) -> Result<Vec<ShaderEntryPoint>, String> {
    let module = naga::front::wgsl::parse_str(src)
        .map_err(|e| format!("shader `{file}`: parse error: {}", e.emit_to_string(src)))?;
    entry_points_from_module(&module).map_err(|e| format!("shader `{file}`: parse error: {e}"))
}

fn stage_token(stage: ShaderStage) -> &'static str {
    match stage {
        ShaderStage::Vertex => "vertex",
        ShaderStage::Fragment => "fragment",
        ShaderStage::Compute => "compute",
    }
}

/// Serializes entry points into the cache metadata field
/// `name:stage:x,y,z;...` (WGSL identifiers never contain `:`, `,` or `;`).
fn entry_points_field(entry_points: &[ShaderEntryPoint]) -> String {
    entry_points
        .iter()
        .map(|ep| {
            format!(
                "{}:{}:{},{},{}",
                ep.name,
                stage_token(ep.stage),
                ep.workgroup_size[0],
                ep.workgroup_size[1],
                ep.workgroup_size[2]
            )
        })
        .collect::<Vec<_>>()
        .join(";")
}

fn parse_entry_points_field(text: &str) -> Option<Vec<ShaderEntryPoint>> {
    if text.is_empty() {
        return None;
    }
    let mut out = Vec::new();
    for part in text.split(';') {
        let (name, rest) = part.split_once(':')?;
        let (stage, sizes) = rest.split_once(':')?;
        let stage = match stage {
            "vertex" => ShaderStage::Vertex,
            "fragment" => ShaderStage::Fragment,
            "compute" => ShaderStage::Compute,
            _ => return None,
        };
        let mut dims = sizes.split(',');
        let x: u32 = dims.next()?.parse().ok()?;
        let y: u32 = dims.next()?.parse().ok()?;
        let z: u32 = dims.next()?.parse().ok()?;
        if dims.next().is_some() || name.is_empty() {
            return None;
        }
        out.push(ShaderEntryPoint {
            name: name.to_string(),
            stage,
            workgroup_size: [x, y, z],
        });
    }
    if out.is_empty() {
        None
    } else {
        Some(out)
    }
}

/// Returns cached SPIR-V words for `src` or compiles + persists them.
/// The boolean result is `true` when the SPIR-V came from the cache.
pub fn load_or_compile_spirv(
    cache_dir: &Path,
    file: &str,
    hdr: bool,
    vars: &[(&str, &str)],
    src: &str,
    adapter: &str,
) -> Result<(Vec<u32>, bool), String> {
    let (words, _entry_points, hit) =
        load_or_compile_spirv_with_entry_points(cache_dir, file, hdr, vars, src, adapter)?;
    Ok((words, hit))
}

/// Same as [`load_or_compile_spirv`], also returning the entry point metadata
/// (name, stage, compute workgroup size) of the cached/compiled module from
/// the parsed representation. The metadata is stored in the entry `.json`
/// (the cache key is unchanged); an entry without valid metadata is treated
/// as stale and rebuilt.
pub fn load_or_compile_spirv_with_entry_points(
    cache_dir: &Path,
    file: &str,
    hdr: bool,
    vars: &[(&str, &str)],
    src: &str,
    adapter: &str,
) -> Result<(Vec<u32>, Vec<ShaderEntryPoint>, bool), String> {
    let key = cache_key(file, hdr, vars, src, adapter);
    let (spv_path, meta_path) = entry_paths(cache_dir, file, &key);
    if let Some((words, entry_points)) = read_valid_entry(&spv_path, &meta_path, &key) {
        return Ok((words, entry_points, true));
    }
    // Missing, stale or corrupt: delete whatever is left and rebuild.
    if spv_path.exists() || meta_path.exists() {
        log::debug!(
            "shader cache: stale/corrupt entry {} removed, rebuilding",
            spv_path.display()
        );
        let _ = std::fs::remove_file(&spv_path);
        let _ = std::fs::remove_file(&meta_path);
    }
    let (module, info) = parse_and_validate_wgsl(file, src)?;
    let entry_points = entry_points_from_module(&module).map_err(|e| format!("{file}: {e}"))?;
    let words = write_spirv(file, &module, &info)?;
    write_entry(
        cache_dir,
        file,
        hdr,
        vars,
        src,
        adapter,
        &key,
        &spv_path,
        &meta_path,
        &words,
        &entry_points,
    );
    Ok((words, entry_points, false))
}

fn read_valid_entry(
    spv_path: &Path,
    meta_path: &Path,
    key: &str,
) -> Option<(Vec<u32>, Vec<ShaderEntryPoint>)> {
    let meta = std::fs::read_to_string(meta_path).ok()?;
    if json_string_field(&meta, "key").as_deref() != Some(key) {
        return None;
    }
    let expected_spv_hash = json_string_field(&meta, "spv_hash")?;
    let entry_points = parse_entry_points_field(&json_string_field(&meta, "entry_points")?)?;
    let bytes = std::fs::read(spv_path).ok()?;
    if format!("{:016x}", fnv1a64(&bytes)) != expected_spv_hash {
        return None;
    }
    Some((read_spv_words(&bytes)?, entry_points))
}

#[allow(clippy::too_many_arguments)]
fn write_entry(
    cache_dir: &Path,
    file: &str,
    hdr: bool,
    vars: &[(&str, &str)],
    src: &str,
    adapter: &str,
    key: &str,
    spv_path: &Path,
    meta_path: &Path,
    words: &[u32],
    entry_points: &[ShaderEntryPoint],
) {
    if let Err(e) = std::fs::create_dir_all(cache_dir) {
        log::warn!(
            "shader cache: cannot create {}: {e}",
            cache_dir.display()
        );
        return;
    }
    let bytes = spv_to_bytes(words);
    if let Err(e) = write_atomic(spv_path, &bytes) {
        log::warn!("shader cache: cannot write {}: {e}", spv_path.display());
        return;
    }
    let vars_json = vars
        .iter()
        .map(|(k, v)| format!("\"{}\":\"{}\"", json_escape(k), json_escape(v)))
        .collect::<Vec<_>>()
        .join(",");
    let meta = format!(
        "{{\"key\":\"{}\",\"file\":\"{}\",\"hdr\":{},\"vars\":{{{}}},\"naga\":\"{}\",\"wgpu\":\"{}\",\"adapter\":\"{}\",\"wgsl_bytes\":{},\"spv_words\":{},\"spv_bytes\":{},\"spv_hash\":\"{:016x}\",\"entry_points\":\"{}\"}}\n",
        key,
        json_escape(file),
        hdr,
        vars_json,
        NAGA_VERSION,
        WGPU_VERSION,
        json_escape(adapter),
        src.len(),
        words.len(),
        bytes.len(),
        fnv1a64(&bytes),
        entry_points_field(entry_points),
    );
    if let Err(e) = write_atomic(meta_path, meta.as_bytes()) {
        log::warn!("shader cache: cannot write {}: {e}", meta_path.display());
    }
}

/// One-line startup summary (hits/misses/bytes) for the log.
pub fn stats_line(pipeline_blob_bytes: usize) -> String {
    let (hits, misses, bytes) = stats();
    format!(
        "shader cache: cached {}/{} shaders ({misses} rebuilt, {bytes} SPIR-V bytes), pipeline cache blob {pipeline_blob_bytes} bytes",
        hits,
        hits + misses
    )
}

// ---------------------------------------------------------------------------
// Pipeline cache (`pipeline_cache.bin`) persistence
// ---------------------------------------------------------------------------

/// How long shutdown waits for the background writer to finish the pending
/// snapshot before leaving the worker thread detached.
pub const PIPELINE_CACHE_SHUTDOWN_WAIT: Duration = Duration::from_secs(2);

/// Content hash used to skip rewriting an unchanged pipeline cache blob.
pub fn blob_hash(bytes: &[u8]) -> u64 {
    fnv1a64(bytes)
}

/// `true` when a new periodic pipeline cache snapshot is due (`now` is at
/// least `interval` after `last`). Pure helper so the frame-side decision is
/// testable with a controlled clock.
pub fn pipeline_cache_save_due(last: Instant, now: Instant, interval: Duration) -> bool {
    now.saturating_duration_since(last) >= interval
}

/// Writes the pipeline cache blob through a temporary file and renames it
/// into place. Errors are returned, never panicked on.
pub fn write_pipeline_cache_file(path: &Path, blob: &[u8]) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension("bin.tmp");
    std::fs::write(&tmp, blob)?;
    if std::fs::rename(&tmp, path).is_err() {
        let _ = std::fs::remove_file(&tmp);
        std::fs::write(path, blob)?;
    }
    Ok(())
}

type PipelineCacheWriteFn = dyn Fn(&Path, &[u8]) -> std::io::Result<()> + Send + Sync + 'static;

struct WriterShared {
    state: Mutex<WriterState>,
    ready: Condvar,
}

#[derive(Debug, Default)]
struct WriterState {
    /// Latest snapshot waiting for the worker. At most one snapshot is
    /// queued: a newer one replaces a still-pending older one.
    pending: Option<Vec<u8>>,
    /// Hash of the blob last written successfully.
    last_written_hash: Option<u64>,
    shutdown: bool,
    done: bool,
    submitted: u64,
    writes: u64,
    skipped: u64,
    errors: u64,
}

/// Single background writer of `pipeline_cache.bin`.
///
/// The frame thread only copies the blob into the pending slot
/// ([`PipelineCacheWriter::submit`]) and returns; one worker thread per
/// writer performs the file I/O. A stale pending snapshot is replaced by a
/// newer one, an unchanged blob is not rewritten, and write errors are
/// logged and counted without affecting the caller.
/// [`PipelineCacheWriter::shutdown`] waits for the pending snapshot with a
/// bounded timeout.
pub struct PipelineCacheWriter {
    path: PathBuf,
    shared: Arc<WriterShared>,
    handle: Option<std::thread::JoinHandle<()>>,
    write: Arc<PipelineCacheWriteFn>,
}

impl PipelineCacheWriter {
    /// Creates a writer for `path` using the default atomic file writer.
    pub fn new(path: PathBuf) -> Self {
        Self::with_writer(path, write_pipeline_cache_file)
    }

    /// Creates a writer with a custom sink (tests / diagnostics).
    pub fn with_writer<F>(path: PathBuf, write: F) -> Self
    where
        F: Fn(&Path, &[u8]) -> std::io::Result<()> + Send + Sync + 'static,
    {
        Self {
            path,
            shared: Arc::new(WriterShared {
                state: Mutex::new(WriterState::default()),
                ready: Condvar::new(),
            }),
            handle: None,
            write: Arc::new(write),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, WriterState> {
        self.shared
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Queues a fresh snapshot (never blocks on file I/O). The newest
    /// snapshot replaces a still-pending older one.
    pub fn submit(&mut self, blob: Vec<u8>) {
        {
            let mut st = self.lock();
            if st.shutdown {
                return;
            }
            st.pending = Some(blob);
            st.submitted += 1;
        }
        self.shared.ready.notify_all();
        if self.handle.is_none() {
            self.spawn_worker();
        }
    }

    fn spawn_worker(&mut self) {
        let shared = Arc::clone(&self.shared);
        let path = self.path.clone();
        let write = Arc::clone(&self.write);
        match std::thread::Builder::new()
            .name("gwe-pso-cache".to_string())
            .spawn(move || worker_loop(shared, path, write))
        {
            Ok(handle) => self.handle = Some(handle),
            Err(e) => log::warn!(
                "pipeline cache: cannot spawn writer thread for {}: {e}",
                self.path.display()
            ),
        }
    }

    /// Number of snapshots queued by the caller.
    pub fn submitted(&self) -> u64 {
        self.lock().submitted
    }

    /// Number of successful file writes.
    pub fn writes(&self) -> u64 {
        self.lock().writes
    }

    /// Number of snapshots skipped because the blob was unchanged.
    pub fn skipped(&self) -> u64 {
        self.lock().skipped
    }

    /// Number of failed writes (logged; retried on the next snapshot).
    pub fn errors(&self) -> u64 {
        self.lock().errors
    }

    /// `true` while a snapshot is waiting for the worker.
    pub fn has_pending(&self) -> bool {
        self.lock().pending.is_some()
    }

    /// Stops the worker, waiting at most `timeout` for the pending snapshot
    /// to be written. On timeout the worker is detached and finishes on its
    /// own.
    pub fn shutdown(&mut self, timeout: Duration) {
        {
            let mut st = self.lock();
            st.shutdown = true;
        }
        self.shared.ready.notify_all();
        if self.handle.is_none() {
            return;
        }
        let deadline = Instant::now() + timeout;
        let mut finished = false;
        {
            let mut st = self.lock();
            loop {
                if st.done {
                    finished = true;
                    break;
                }
                let now = Instant::now();
                if now >= deadline {
                    break;
                }
                let (guard, _) = self
                    .shared
                    .ready
                    .wait_timeout(st, deadline - now)
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                st = guard;
            }
        }
        if finished {
            if let Some(handle) = self.handle.take() {
                let _ = handle.join();
            }
        } else {
            log::warn!(
                "pipeline cache: writer still busy after {:?}; detaching it",
                timeout
            );
            self.handle = None;
        }
    }
}

impl Drop for PipelineCacheWriter {
    fn drop(&mut self) {
        self.shutdown(PIPELINE_CACHE_SHUTDOWN_WAIT);
    }
}

fn lock_shared(shared: &Arc<WriterShared>) -> std::sync::MutexGuard<'_, WriterState> {
    shared
        .state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn worker_loop(shared: Arc<WriterShared>, path: PathBuf, write: Arc<PipelineCacheWriteFn>) {
    loop {
        let blob = {
            let mut st = lock_shared(&shared);
            loop {
                if let Some(blob) = st.pending.take() {
                    break Some(blob);
                }
                if st.shutdown {
                    st.done = true;
                    shared.ready.notify_all();
                    break None;
                }
                st = shared
                    .ready
                    .wait(st)
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
            }
        };
        let Some(blob) = blob else {
            return;
        };
        let _z = gwe_profiler::zone!("worker/render/pso_cache");
        let hash = blob_hash(&blob);
        {
            let mut st = lock_shared(&shared);
            if st.last_written_hash == Some(hash) {
                st.skipped += 1;
                continue;
            }
        }
        match write(&path, &blob) {
            Ok(()) => {
                let mut st = lock_shared(&shared);
                st.last_written_hash = Some(hash);
                st.writes += 1;
            }
            Err(e) => {
                log::warn!("pipeline cache: cannot write {}: {e}", path.display());
                let mut st = lock_shared(&shared);
                st.errors += 1;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::mpsc;

    fn temp_cache_path(tag: &str) -> (PathBuf, PathBuf) {
        let dir = std::env::temp_dir().join(format!(
            "gwe-pipeline-cache-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let path = dir.join("pipeline_cache.bin");
        (dir, path)
    }

    fn wait_until(mut cond: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if cond() {
                return;
            }
            std::thread::yield_now();
        }
        panic!("condition not reached within 5 s");
    }

    #[test]
    fn schedule_is_due_only_after_interval() {
        let start = Instant::now();
        let interval = Duration::from_secs(30);
        assert!(!pipeline_cache_save_due(
            start,
            start + Duration::from_millis(29_999),
            interval
        ));
        assert!(pipeline_cache_save_due(
            start,
            start + Duration::from_secs(30),
            interval
        ));
        assert!(pipeline_cache_save_due(
            start,
            start + Duration::from_secs(95),
            interval
        ));
    }

    #[test]
    fn submit_is_async_and_keeps_only_the_freshest_snapshot() {
        let (dir, path) = temp_cache_path("async");
        std::fs::create_dir_all(&dir).unwrap();
        let caller = std::thread::current().id();
        let write_threads = Arc::new(Mutex::new(Vec::new()));
        let calls = Arc::new(AtomicUsize::new(0));
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let release_rx = Mutex::new(release_rx);
        let calls_w = Arc::clone(&calls);
        let threads_w = Arc::clone(&write_threads);
        let mut writer = PipelineCacheWriter::with_writer(path.clone(), move |p, data| {
            threads_w.lock().unwrap().push(std::thread::current().id());
            let n = calls_w.fetch_add(1, Ordering::SeqCst);
            if n == 0 {
                // Block the first write until the caller has queued newer
                // snapshots: they must replace each other in the pending slot.
                let _ = release_rx
                    .lock()
                    .unwrap()
                    .recv_timeout(Duration::from_secs(5));
            }
            write_pipeline_cache_file(p, data)
        });
        // `submit` returns immediately even while the worker is blocked.
        writer.submit(vec![1u8; 16]);
        wait_until(|| calls.load(Ordering::SeqCst) == 1);
        writer.submit(vec![2u8; 16]);
        writer.submit(vec![3u8; 16]);
        assert!(writer.has_pending());
        assert_eq!(writer.submitted(), 3);
        assert_eq!(writer.writes(), 0, "no synchronous write on the caller");
        release_tx.send(()).unwrap();
        writer.shutdown(Duration::from_secs(5));
        assert_eq!(calls.load(Ordering::SeqCst), 2, "stale pending replaced");
        assert_eq!(writer.writes(), 2);
        assert_eq!(writer.errors(), 0);
        assert!(!writer.has_pending());
        assert!(write_threads
            .lock()
            .unwrap()
            .iter()
            .all(|id| *id != caller));
        assert_eq!(std::fs::read(&path).unwrap(), vec![3u8; 16]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn unchanged_blob_is_not_rewritten() {
        let (dir, path) = temp_cache_path("dedup");
        std::fs::create_dir_all(&dir).unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_w = Arc::clone(&calls);
        let mut writer = PipelineCacheWriter::with_writer(path.clone(), move |p, data| {
            calls_w.fetch_add(1, Ordering::SeqCst);
            write_pipeline_cache_file(p, data)
        });
        writer.submit(vec![7u8; 32]);
        wait_until(|| writer.writes() == 1);
        writer.submit(vec![7u8; 32]);
        writer.shutdown(Duration::from_secs(5));
        assert_eq!(calls.load(Ordering::SeqCst), 1, "identical blob written once");
        assert_eq!(writer.writes(), 1);
        assert!(writer.skipped() >= 1);
        assert_eq!(std::fs::read(&path).unwrap(), vec![7u8; 32]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn write_error_is_counted_and_next_snapshot_retries() {
        let (dir, path) = temp_cache_path("error");
        std::fs::create_dir_all(&dir).unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_w = Arc::clone(&calls);
        let mut writer = PipelineCacheWriter::with_writer(path.clone(), move |p, data| {
            let n = calls_w.fetch_add(1, Ordering::SeqCst);
            if n == 0 {
                Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "stub write failure",
                ))
            } else {
                write_pipeline_cache_file(p, data)
            }
        });
        // A failed write must not panic or block the caller.
        writer.submit(vec![1u8; 8]);
        wait_until(|| writer.errors() == 1);
        assert!(!writer.has_pending());
        assert!(!path.exists());
        writer.submit(vec![2u8; 8]);
        writer.shutdown(Duration::from_secs(5));
        assert_eq!(writer.writes(), 1);
        assert_eq!(std::fs::read(&path).unwrap(), vec![2u8; 8]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn shutdown_is_bounded_when_writer_is_stuck() {
        let (dir, path) = temp_cache_path("stuck");
        std::fs::create_dir_all(&dir).unwrap();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let release_rx = Mutex::new(release_rx);
        let mut writer = PipelineCacheWriter::with_writer(path.clone(), move |p, data| {
            let _ = release_rx
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(5));
            write_pipeline_cache_file(p, data)
        });
        writer.submit(vec![9u8; 8]);
        let t0 = Instant::now();
        writer.shutdown(Duration::from_millis(50));
        let waited = t0.elapsed();
        assert!(
            waited < Duration::from_secs(1),
            "shutdown must be bounded, waited {waited:?}"
        );
        // Let the detached worker finish before cleaning up.
        let _ = release_tx.send(());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn entry_points_metadata_field_roundtrip_and_garbage() {
        let eps = vec![
            ShaderEntryPoint {
                name: "vs_main".to_string(),
                stage: ShaderStage::Vertex,
                workgroup_size: [1, 1, 1],
            },
            ShaderEntryPoint {
                name: "cs_main".to_string(),
                stage: ShaderStage::Compute,
                workgroup_size: [16, 2, 1],
            },
        ];
        let field = entry_points_field(&eps);
        assert_eq!(
            field,
            "vs_main:vertex:1,1,1;cs_main:compute:16,2,1"
        );
        assert_eq!(parse_entry_points_field(&field), Some(eps));
        for bad in [
            "",
            "vs_main",
            "vs_main:vertex:1,1",
            "vs_main:unknown:1,1,1",
            "vs_main:vertex:1,1,1,1",
            ":vertex:1,1,1",
            "vs_main:vertex:a,1,1",
            ";",
        ] {
            assert!(parse_entry_points_field(bad).is_none(), "{bad:?}");
        }
    }
}
