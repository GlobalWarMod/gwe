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

/// Compiles preprocessed WGSL to SPIR-V with naga (parse + validate + spv-out).
pub fn compile_wgsl(name: &str, src: &str) -> Result<Vec<u32>, String> {
    let module = naga::front::wgsl::parse_str(src)
        .map_err(|e| format!("{name}: WGSL parse error:\n{}", e.emit_to_string(src)))?;
    let mut validator = naga::valid::Validator::new(
        naga::valid::ValidationFlags::all(),
        naga::valid::Capabilities::empty(),
    );
    let info = validator
        .validate(&module)
        .map_err(|e| format!("{name}: WGSL validation error:\n{}", e.emit_to_string(src)))?;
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
    naga::back::spv::write_vec(&module, &info, &options, None)
        .map_err(|e| format!("{name}: SPIR-V generation error: {e}"))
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
    let key = cache_key(file, hdr, vars, src, adapter);
    let (spv_path, meta_path) = entry_paths(cache_dir, file, &key);
    if let Some(words) = read_valid_entry(&spv_path, &meta_path, &key) {
        return Ok((words, true));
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
    let words = compile_wgsl(file, src)?;
    write_entry(cache_dir, file, hdr, vars, src, adapter, &key, &spv_path, &meta_path, &words);
    Ok((words, false))
}

fn read_valid_entry(spv_path: &Path, meta_path: &Path, key: &str) -> Option<Vec<u32>> {
    let meta = std::fs::read_to_string(meta_path).ok()?;
    if json_string_field(&meta, "key").as_deref() != Some(key) {
        return None;
    }
    let expected_spv_hash = json_string_field(&meta, "spv_hash")?;
    let bytes = std::fs::read(spv_path).ok()?;
    if format!("{:016x}", fnv1a64(&bytes)) != expected_spv_hash {
        return None;
    }
    read_spv_words(&bytes)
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
        "{{\"key\":\"{}\",\"file\":\"{}\",\"hdr\":{},\"vars\":{{{}}},\"naga\":\"{}\",\"wgpu\":\"{}\",\"adapter\":\"{}\",\"wgsl_bytes\":{},\"spv_words\":{},\"spv_bytes\":{},\"spv_hash\":\"{:016x}\"}}\n",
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
