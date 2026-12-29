//! SPIR-V compilation cache for the external WGSL shaders.
//!
//! Layout of `<root>/appdata/shaders_cache/gwe/`:
//! * `<stem>-<hash>.cache` — one versioned container per entry: a small
//!   header (magic + [`SHADER_CACHE_SCHEMA_VERSION`] + block lengths), the
//!   metadata JSON (hash of the preprocessed source + flags + adapter/driver +
//!   naga/wgpu versions + size/checksum of the SPIR-V payload + entry points)
//!   and the SPIR-V words emitted by `naga::back::spv`, in a single file.
//!
//! One file per entry means one publication point: the container is written
//! to a unique temporary sibling and renamed into place, so a reader never
//! sees a half-written entry or a payload paired with another entry's
//! metadata, and the previous container stays intact when a write fails.
//!
//! The hash covers everything that can change the generated SPIR-V (source
//! text, `hdr` flag, template variables, adapter/driver identity, naga and
//! wgpu versions), so a stale entry is never picked up. A missing, truncated
//! or corrupted entry is deleted and rebuilt on the spot. Reads are bounded
//! by [`MAX_META_BYTES`] / [`MAX_SPV_BYTES`] / [`MAX_CONTAINER_BYTES`]: an
//! oversized file is a cache miss with a diagnostic counter, never a panic or
//! an unbounded allocation. Cache I/O failures never fail rendering: the
//! shader still compiles, it just is not persisted.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use gwe_rhi::{ShaderEntryPoint, ShaderStage};

/// naga version the SPIR-V was generated with (`Cargo.toml`).
pub const NAGA_VERSION: &str = "31.0.1";
/// wgpu version the SPIR-V is fed into (`Cargo.toml`).
pub const WGPU_VERSION: &str = "31.0.1";

/// Schema version stored in every cache container header. Bumped whenever the
/// container layout or the metadata fields change incompatibly; a container
/// with another version (or another magic) is treated as stale and rebuilt.
pub const SHADER_CACHE_SCHEMA_VERSION: u32 = 1;
/// Magic bytes at the start of every cache container.
pub const CONTAINER_MAGIC: [u8; 8] = *b"GWESHC01";
/// Container header: magic (8) + schema version (u32 LE) + metadata length
/// (u32 LE) + SPIR-V length (u64 LE). The metadata bytes and the SPIR-V
/// payload follow the header back to back.
pub const CONTAINER_HEADER_LEN: usize = 8 + 4 + 4 + 8;
/// Upper bound for the metadata JSON block of one entry (a few hundred bytes
/// in practice, even with a long entry point list).
pub const MAX_META_BYTES: usize = 64 * 1024;
/// Upper bound for one SPIR-V payload (the largest shader in the tree is tens
/// of kilobytes of SPIR-V).
pub const MAX_SPV_BYTES: usize = 16 * 1024 * 1024;
/// Upper bound for a whole container file; checked from the directory entry
/// before any allocation and again while reading.
pub const MAX_CONTAINER_BYTES: u64 =
    (CONTAINER_HEADER_LEN + MAX_META_BYTES + MAX_SPV_BYTES) as u64;
/// Upper bound for the persisted backend pipeline cache (`pipeline_cache.bin`)
/// read back from disk.
pub const MAX_PIPELINE_CACHE_BYTES: u64 = 16 * 1024 * 1024;

static CACHE_HITS: AtomicU64 = AtomicU64::new(0);
static CACHE_MISSES: AtomicU64 = AtomicU64::new(0);
static CACHE_BYTES: AtomicU64 = AtomicU64::new(0);
/// Cache files refused because they exceeded a read limit.
static CACHE_LIMIT_REJECTS: AtomicU64 = AtomicU64::new(0);
/// Cache files that could not be written (disk / permission errors).
static CACHE_WRITE_ERRORS: AtomicU64 = AtomicU64::new(0);

/// Resets the per-process cache counters (called on `init_shader_files` and
/// at the start of `Renderer::new` so the log line describes one startup).
pub fn reset_stats() {
    CACHE_HITS.store(0, Ordering::Relaxed);
    CACHE_MISSES.store(0, Ordering::Relaxed);
    CACHE_BYTES.store(0, Ordering::Relaxed);
    CACHE_LIMIT_REJECTS.store(0, Ordering::Relaxed);
    CACHE_WRITE_ERRORS.store(0, Ordering::Relaxed);
}

/// Number of cache files refused because they exceeded a read limit since the
/// last [`reset_stats`].
pub fn limit_rejects() -> u64 {
    CACHE_LIMIT_REJECTS.load(Ordering::Relaxed)
}

/// Number of cache entries whose write failed since the last [`reset_stats`].
pub fn write_errors() -> u64 {
    CACHE_WRITE_ERRORS.load(Ordering::Relaxed)
}

fn note_limit_reject(path: &Path, reason: &str) {
    CACHE_LIMIT_REJECTS.fetch_add(1, Ordering::Relaxed);
    log::warn!(
        "shader cache: {} rejected ({reason}); treated as a cache miss",
        path.display()
    );
}

fn note_write_error(detail: &str) {
    CACHE_WRITE_ERRORS.fetch_add(1, Ordering::Relaxed);
    log::warn!("shader cache: {detail}");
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

/// Path of the cache container for `file` compiled under `key`.
pub fn entry_path(cache_dir: &Path, file: &str, key: &str) -> PathBuf {
    cache_dir.join(format!("{}-{}.cache", stem_of(file), key))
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

/// Monotonic counter that keeps temporary siblings of one process unique even
/// when several threads publish the same target at once.
static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Unique temporary sibling of `path` (process id + counter). A leading dot
/// keeps it out of a casual listing of the cache directory.
fn temp_sibling(path: &Path) -> PathBuf {
    let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "entry".to_string());
    path.with_file_name(format!(".{name}.{}.{seq}.tmp", std::process::id()))
}

/// Publishes `data` at `path` through a unique temporary sibling: exclusive
/// create, write, then rename over the target (one atomic replacement on the
/// same volume). There is deliberately no fallback to a direct write: when
/// any step fails the temporary file is removed and the error returned, so
/// the previous `path` (if any) stays intact and a reader never observes a
/// half-written file.
fn write_atomic(path: &Path, data: &[u8]) -> std::io::Result<()> {
    let tmp = temp_sibling(path);
    let prepared = (|| -> std::io::Result<()> {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)?;
        file.write_all(data)
    })();
    if let Err(e) = prepared {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    if let Err(e) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    Ok(())
}

/// Reads a whole file but never more than `limit` bytes: the directory-entry
/// size is checked before any allocation (an over-limit file is not read at
/// all) and the read itself is capped at `limit + 1` bytes, so a file that
/// grows while it is being read is detected as well. `Ok(None)` means "larger
/// than the limit"; I/O errors are returned as `Err`.
pub fn read_file_limited(path: &Path, limit: u64) -> std::io::Result<Option<Vec<u8>>> {
    let file = std::fs::File::open(path)?;
    let declared = file.metadata()?.len();
    if declared > limit {
        return Ok(None);
    }
    let mut data = Vec::with_capacity(declared as usize + 1);
    file.take(limit.saturating_add(1)).read_to_end(&mut data)?;
    if data.len() as u64 > limit {
        return Ok(None);
    }
    Ok(Some(data))
}

/// Encodes one cache container (header + metadata + SPIR-V payload). `None`
/// when a block would exceed the read limits (such an entry is never written,
/// since the reader would refuse it).
fn encode_container(meta: &str, spv: &[u8]) -> Option<Vec<u8>> {
    if meta.len() > MAX_META_BYTES || spv.len() > MAX_SPV_BYTES {
        return None;
    }
    let mut out = Vec::with_capacity(CONTAINER_HEADER_LEN + meta.len() + spv.len());
    out.extend_from_slice(&CONTAINER_MAGIC);
    out.extend_from_slice(&SHADER_CACHE_SCHEMA_VERSION.to_le_bytes());
    out.extend_from_slice(&(meta.len() as u32).to_le_bytes());
    out.extend_from_slice(&(spv.len() as u64).to_le_bytes());
    out.extend_from_slice(meta.as_bytes());
    out.extend_from_slice(spv);
    Some(out)
}

/// Why a container could not be decoded.
enum DecodeFailure {
    /// Not a container of this schema (truncated, wrong magic, other schema
    /// version, lengths inconsistent with the file size): stale/corrupt entry.
    Stale,
    /// The header declares a block larger than the read limits.
    Limit(&'static str),
}

/// Splits a container into its metadata JSON and its SPIR-V payload, checking
/// the magic, the schema version, the block limits and that the declared
/// lengths match the file exactly.
fn decode_container(data: &[u8]) -> Result<(String, &[u8]), DecodeFailure> {
    if data.len() < CONTAINER_HEADER_LEN || data[..8] != CONTAINER_MAGIC {
        return Err(DecodeFailure::Stale);
    }
    let version = u32::from_le_bytes(data[8..12].try_into().map_err(|_| DecodeFailure::Stale)?);
    if version != SHADER_CACHE_SCHEMA_VERSION {
        return Err(DecodeFailure::Stale);
    }
    let meta_len = u32::from_le_bytes(data[12..16].try_into().map_err(|_| DecodeFailure::Stale)?)
        as usize;
    let spv_len =
        u64::from_le_bytes(data[16..24].try_into().map_err(|_| DecodeFailure::Stale)?);
    if meta_len > MAX_META_BYTES {
        return Err(DecodeFailure::Limit("metadata larger than MAX_META_BYTES"));
    }
    if spv_len > MAX_SPV_BYTES as u64 {
        return Err(DecodeFailure::Limit("SPIR-V payload larger than MAX_SPV_BYTES"));
    }
    let spv_len = spv_len as usize;
    if data.len() != CONTAINER_HEADER_LEN + meta_len + spv_len {
        return Err(DecodeFailure::Stale);
    }
    let meta = std::str::from_utf8(&data[CONTAINER_HEADER_LEN..CONTAINER_HEADER_LEN + meta_len])
        .map_err(|_| DecodeFailure::Stale)?;
    let spv = &data[CONTAINER_HEADER_LEN + meta_len..];
    Ok((meta.to_string(), spv))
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
    let path = entry_path(cache_dir, file, &key);
    if let Some((words, entry_points)) = read_valid_entry(&path, &key) {
        return Ok((words, entry_points, true));
    }
    // Missing, stale, oversized or corrupt: delete whatever is left and rebuild.
    if path.exists() {
        log::debug!(
            "shader cache: stale/corrupt entry {} removed, rebuilding",
            path.display()
        );
        let _ = std::fs::remove_file(&path);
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
        &path,
        &words,
        &entry_points,
    );
    Ok((words, entry_points, false))
}

/// Reads and validates one container. Returns `None` (cache miss, rebuild) for
/// a missing, stale, oversized or corrupt entry; a limit rejection is counted
/// and logged.
fn read_valid_entry(path: &Path, key: &str) -> Option<(Vec<u32>, Vec<ShaderEntryPoint>)> {
    let data = match read_file_limited(path, MAX_CONTAINER_BYTES) {
        Ok(Some(data)) => data,
        Ok(None) => {
            note_limit_reject(path, "container file larger than MAX_CONTAINER_BYTES");
            return None;
        }
        Err(_) => return None,
    };
    let (meta, spv_bytes) = match decode_container(&data) {
        Ok(parts) => parts,
        Err(DecodeFailure::Stale) => return None,
        Err(DecodeFailure::Limit(reason)) => {
            note_limit_reject(path, reason);
            return None;
        }
    };
    if json_string_field(&meta, "key").as_deref() != Some(key) {
        return None;
    }
    let expected_spv_hash = json_string_field(&meta, "spv_hash")?;
    let entry_points = parse_entry_points_field(&json_string_field(&meta, "entry_points")?)?;
    if format!("{:016x}", fnv1a64(spv_bytes)) != expected_spv_hash {
        return None;
    }
    Some((read_spv_words(spv_bytes)?, entry_points))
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
    path: &Path,
    words: &[u32],
    entry_points: &[ShaderEntryPoint],
) {
    if let Err(e) = std::fs::create_dir_all(cache_dir) {
        note_write_error(&format!(
            "cannot create {}: {e}",
            cache_dir.display()
        ));
        return;
    }
    let bytes = spv_to_bytes(words);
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
    let Some(container) = encode_container(&meta, &bytes) else {
        note_write_error(&format!(
            "entry for {file} exceeds the cache limits ({MAX_META_BYTES} meta bytes / \
             {MAX_SPV_BYTES} SPIR-V bytes); not persisted"
        ));
        return;
    };
    if let Err(e) = write_atomic(path, &container) {
        note_write_error(&format!("cannot write {}: {e}", path.display()));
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

/// Reads the persisted pipeline cache blob, refusing files larger than
/// [`MAX_PIPELINE_CACHE_BYTES`] (the size is checked before any allocation
/// and the read is capped). A missing or empty file is `None` (cold start);
/// an oversized file is counted and logged, never loaded.
pub fn read_pipeline_cache_file(path: &Path) -> Option<Vec<u8>> {
    match read_file_limited(path, MAX_PIPELINE_CACHE_BYTES) {
        Ok(Some(data)) if !data.is_empty() => Some(data),
        Ok(Some(_)) => None,
        Ok(None) => {
            CACHE_LIMIT_REJECTS.fetch_add(1, Ordering::Relaxed);
            log::warn!(
                "pipeline cache: {} exceeds {MAX_PIPELINE_CACHE_BYTES} bytes; ignored",
                path.display()
            );
            None
        }
        Err(_) => None,
    }
}

/// Writes the pipeline cache blob through a unique temporary sibling and
/// renames it into place; the previous blob stays intact on any failure.
/// Errors are returned, never panicked on.
pub fn write_pipeline_cache_file(path: &Path, blob: &[u8]) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    write_atomic(path, blob)
}

type PipelineCacheWriteFn = dyn Fn(&Path, &[u8]) -> std::io::Result<()> + Send + Sync + 'static;

/// How many write attempts one snapshot gets before it is given up (the first
/// attempt plus `PIPELINE_CACHE_WRITE_ATTEMPTS - 1` retries after a delay).
pub const PIPELINE_CACHE_WRITE_ATTEMPTS: u32 = 3;
/// Delay before the first retry of a failed write; doubled for every further
/// attempt and capped at [`PIPELINE_CACHE_RETRY_MAX_DELAY`], so a transient
/// disk error is retried without turning into a busy loop.
pub const PIPELINE_CACHE_RETRY_BASE_DELAY: Duration = Duration::from_millis(100);
/// Upper bound for the retry backoff.
pub const PIPELINE_CACHE_RETRY_MAX_DELAY: Duration = Duration::from_secs(2);

/// Backoff before the retry that follows the `failures`-th failed attempt
/// (`1` = delay after the first failure).
pub fn pipeline_cache_retry_delay(failures: u32) -> Duration {
    let shift = failures.saturating_sub(1).min(16);
    PIPELINE_CACHE_RETRY_BASE_DELAY
        .saturating_mul(1u32 << shift)
        .min(PIPELINE_CACHE_RETRY_MAX_DELAY)
}

/// One pipeline cache snapshot with its content hash and generation.
#[derive(Debug)]
struct Snapshot {
    blob: Vec<u8>,
    hash: u64,
    /// Monotonic sequence number assigned by `submit` (diagnostics).
    generation: u64,
}

/// A snapshot whose write failed and is waiting for its next attempt.
#[derive(Debug)]
struct RetryEntry {
    snapshot: Snapshot,
    /// Failed attempts so far (>= 1).
    failures: u32,
    /// Earliest instant of the next attempt.
    due: Instant,
}

struct WriterShared {
    state: Mutex<WriterState>,
    ready: Condvar,
}

#[derive(Debug, Default)]
struct WriterState {
    /// Latest snapshot waiting for the worker. At most one snapshot is
    /// queued: a newer one replaces a still-pending older one.
    pending: Option<Snapshot>,
    /// Hash of the snapshot currently being written (`submit` dedups against
    /// it so the same blob is not queued twice while the write is running).
    in_flight: Option<u64>,
    /// Snapshot waiting for a bounded retry after a failed write; superseded
    /// by any newer snapshot and dropped (counted) on shutdown.
    retry: Option<RetryEntry>,
    /// Hash of the blob *confirmed* written to disk. Only set after a
    /// successful write, so a failed write never blocks an identical retry.
    confirmed_hash: Option<u64>,
    /// Detail of the last write error (diagnostics / tests).
    last_error: Option<String>,
    generation: u64,
    shutdown: bool,
    done: bool,
    submitted: u64,
    writes: u64,
    skipped: u64,
    errors: u64,
    dropped: u64,
}

/// Single background writer of `pipeline_cache.bin`.
///
/// The frame thread only copies the blob into the pending slot
/// ([`PipelineCacheWriter::submit`]) and returns; one worker thread per
/// writer performs the file I/O. A stale pending snapshot is replaced by a
/// newer one, a blob identical to the one already confirmed on disk, queued
/// or being written is skipped, and a failed write is counted, logged and
/// retried with an increasing delay a bounded number of times
/// ([`PIPELINE_CACHE_WRITE_ATTEMPTS`]); the failure stays visible through
/// [`PipelineCacheWriter::errors`] and
/// [`PipelineCacheWriter::last_error`]. [`PipelineCacheWriter::shutdown`]
/// waits for the pending snapshot with a bounded timeout.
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
    /// snapshot replaces a still-pending older one. A blob identical to the
    /// one already confirmed on disk, queued, being written or waiting for a
    /// retry is skipped (counted in [`Self::skipped`]); the confirmed hash is
    /// only set by the worker after a successful write, so a failed write
    /// never blocks an identical retry.
    pub fn submit(&mut self, blob: Vec<u8>) {
        let hash = blob_hash(&blob);
        {
            let mut st = self.lock();
            if st.shutdown {
                return;
            }
            let duplicate = st.confirmed_hash == Some(hash)
                || st.in_flight == Some(hash)
                || st.pending.as_ref().is_some_and(|p| p.hash == hash)
                || st.retry.as_ref().is_some_and(|r| r.snapshot.hash == hash);
            if duplicate {
                st.skipped += 1;
                return;
            }
            st.generation += 1;
            let generation = st.generation;
            // A newer snapshot supersedes a snapshot still waiting for a
            // retry: the blob is a full snapshot of the backend cache.
            if let Some(old) = st.retry.take() {
                log::debug!(
                    "pipeline cache: snapshot generation {} waiting for a retry superseded by generation {generation}",
                    old.snapshot.generation
                );
            }
            st.pending = Some(Snapshot {
                blob,
                hash,
                generation,
            });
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
            Err(e) => {
                log::warn!(
                    "pipeline cache: cannot spawn writer thread for {}: {e}",
                    self.path.display()
                );
                let mut st = self.lock();
                st.errors += 1;
                st.last_error = Some(e.to_string());
            }
        }
    }

    /// Number of snapshots accepted into the queue by the caller.
    pub fn submitted(&self) -> u64 {
        self.lock().submitted
    }

    /// Number of successful file writes.
    pub fn writes(&self) -> u64 {
        self.lock().writes
    }

    /// Number of snapshots skipped because the blob was already confirmed,
    /// queued or being written.
    pub fn skipped(&self) -> u64 {
        self.lock().skipped
    }

    /// Number of failed write attempts (each one logged). A snapshot is
    /// retried a bounded number of times; see [`Self::dropped`].
    pub fn errors(&self) -> u64 {
        self.lock().errors
    }

    /// Number of snapshots given up after the last failed attempt or dropped
    /// at shutdown before they could be written.
    pub fn dropped(&self) -> u64 {
        self.lock().dropped
    }

    /// Detail of the last failed write (or worker spawn), for diagnostics.
    pub fn last_error(&self) -> Option<String> {
        self.lock().last_error.clone()
    }

    /// Hash of the blob last *confirmed* written to disk.
    pub fn confirmed_hash(&self) -> Option<u64> {
        self.lock().confirmed_hash
    }

    /// `true` while a snapshot is queued, being written or waiting for a
    /// bounded retry.
    pub fn has_pending(&self) -> bool {
        let st = self.lock();
        st.pending.is_some() || st.in_flight.is_some() || st.retry.is_some()
    }

    /// Stops the worker, waiting at most `timeout` for the pending snapshot
    /// to be written. On timeout the worker is detached and finishes on its
    /// own. A snapshot that could not be written is reported as dropped.
    pub fn shutdown(&mut self, timeout: Duration) {
        {
            let mut st = self.lock();
            st.shutdown = true;
            if self.handle.is_none() {
                // No worker thread: nothing will ever pick up queued work.
                let queued = st.pending.take().is_some() | st.retry.take().is_some();
                if queued {
                    st.dropped += 1;
                    log::warn!(
                        "pipeline cache: no writer thread; snapshot for {} lost on shutdown",
                        self.path.display()
                    );
                }
            }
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
        // Pick the next snapshot: a fresh pending one always wins over a
        // snapshot still waiting for its retry.
        let work: Option<(Snapshot, u32)> = {
            let mut st = lock_shared(&shared);
            loop {
                if let Some(snapshot) = st.pending.take() {
                    st.retry = None;
                    break Some((snapshot, 0));
                }
                if st.shutdown {
                    if let Some(retry) = st.retry.take() {
                        st.dropped += 1;
                        log::warn!(
                            "pipeline cache: dropping snapshot generation {} for {} after {} failed write(s) on shutdown",
                            retry.snapshot.generation,
                            path.display(),
                            retry.failures
                        );
                        shared.ready.notify_all();
                    }
                    st.done = true;
                    shared.ready.notify_all();
                    break None;
                }
                let Some(due) = st.retry.as_ref().map(|r| r.due) else {
                    st = shared
                        .ready
                        .wait(st)
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    continue;
                };
                let now = Instant::now();
                if now >= due {
                    let retry = st.retry.take().expect("retry checked above");
                    break Some((retry.snapshot, retry.failures));
                }
                let (guard, _) = shared
                    .ready
                    .wait_timeout(st, due - now)
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                st = guard;
            }
        };
        let Some((snapshot, failures)) = work else {
            return;
        };
        let _z = gwe_profiler::zone!("worker/render/pso_cache");
        {
            let mut st = lock_shared(&shared);
            if st.confirmed_hash == Some(snapshot.hash) {
                st.skipped += 1;
                continue;
            }
            st.in_flight = Some(snapshot.hash);
        }
        match write(&path, &snapshot.blob) {
            Ok(()) => {
                let mut st = lock_shared(&shared);
                st.in_flight = None;
                // Confirmed only now, after the atomic rename succeeded: a
                // failed write never locks out an identical retry, and a late
                // confirmation of this snapshot leaves a newer pending
                // snapshot untouched.
                st.confirmed_hash = Some(snapshot.hash);
                st.last_error = None;
                st.writes += 1;
                shared.ready.notify_all();
            }
            Err(e) => {
                let mut st = lock_shared(&shared);
                st.in_flight = None;
                st.errors += 1;
                st.last_error = Some(e.to_string());
                let failed_attempts = failures + 1;
                if st.pending.is_some() {
                    // A newer snapshot is already queued: it supersedes this
                    // one, no retry needed.
                    log::warn!(
                        "pipeline cache: cannot write {} (attempt {failed_attempts}): {e}; a newer snapshot is queued",
                        path.display()
                    );
                } else if failed_attempts >= PIPELINE_CACHE_WRITE_ATTEMPTS {
                    st.dropped += 1;
                    log::warn!(
                        "pipeline cache: cannot write {}: {e}; giving up after {failed_attempts} attempt(s), snapshot generation {} dropped",
                        path.display(),
                        snapshot.generation
                    );
                } else {
                    let delay = pipeline_cache_retry_delay(failed_attempts);
                    log::warn!(
                        "pipeline cache: cannot write {} (attempt {failed_attempts}/{PIPELINE_CACHE_WRITE_ATTEMPTS}): {e}; retrying in {delay:?}",
                        path.display()
                    );
                    st.retry = Some(RetryEntry {
                        snapshot,
                        failures: failed_attempts,
                        due: Instant::now() + delay,
                    });
                }
                shared.ready.notify_all();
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

    #[test]
    fn cold_shader_then_hit_then_corruption_rebuild() {
        let (dir, _) = temp_cache_path("cold-hit");
        let src = "@compute @workgroup_size(1) fn main() {}";
        let file = "cold_hit.wgsl";
        let load = || load_or_compile_spirv_with_entry_points(&dir, file, false, &[], src, "test").unwrap();
        let start = Instant::now();
        let (words, _, hit) = load();
        let cold = start.elapsed();
        assert!(!hit);
        let start = Instant::now();
        let (cached, _, hit) = load();
        eprintln!("shader probe: cold {cold:?}, warm {:?}", start.elapsed());
        assert!(hit);
        assert_eq!(cached, words);
        let path = entry_path(&dir, file, &cache_key(file, false, &[], src, "test"));
        std::fs::write(&path, b"truncated").unwrap();
        let (rebuilt, _, hit) = load();
        assert!(!hit);
        assert_eq!(rebuilt, words);
        assert!(load().2);
        std::fs::remove_dir_all(dir).unwrap();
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
    fn write_error_is_retried_and_confirmed_only_after_success() {
        let (dir, path) = temp_cache_path("retry");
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
        // A failed write must not panic or block the caller; it is counted,
        // reported and retried automatically after the backoff.
        writer.submit(vec![1u8; 8]);
        wait_until(|| writer.errors() == 1);
        assert_eq!(
            writer.confirmed_hash(),
            None,
            "a failed write must not be confirmed"
        );
        assert!(writer.last_error().is_some());
        assert!(
            writer.has_pending(),
            "the failed snapshot waits for its bounded retry"
        );
        wait_until(|| writer.writes() == 1);
        assert!(!writer.has_pending());
        assert_eq!(
            writer.confirmed_hash(),
            Some(blob_hash(&vec![1u8; 8])),
            "confirmed only after the write succeeded"
        );
        assert_eq!(std::fs::read(&path).unwrap(), vec![1u8; 8]);
        assert_eq!(calls.load(Ordering::SeqCst), 2, "one automatic retry");

        // Now the identical blob is deduplicated and a newer one is written.
        writer.submit(vec![1u8; 8]);
        assert!(writer.skipped() >= 1);
        writer.submit(vec![2u8; 8]);
        writer.shutdown(Duration::from_secs(5));
        assert_eq!(writer.writes(), 2);
        assert_eq!(writer.errors(), 1);
        assert_eq!(std::fs::read(&path).unwrap(), vec![2u8; 8]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn persistent_write_error_gives_up_but_allows_an_identical_retry() {
        let (dir, path) = temp_cache_path("error");
        std::fs::create_dir_all(&dir).unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_w = Arc::clone(&calls);
        let mut writer = PipelineCacheWriter::with_writer(path.clone(), move |_p, _data| {
            calls_w.fetch_add(1, Ordering::SeqCst);
            Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "stub write failure",
            ))
        });
        writer.submit(vec![1u8; 8]);
        wait_until(|| writer.dropped() == 1);
        assert_eq!(writer.errors(), PIPELINE_CACHE_WRITE_ATTEMPTS as u64);
        assert_eq!(writer.writes(), 0);
        assert_eq!(writer.confirmed_hash(), None);
        assert!(!writer.has_pending(), "the retry is bounded and gives up");
        assert_eq!(writer.submitted(), 1);
        assert!(writer.last_error().is_some());
        assert!(!path.exists());

        // The failure cleared the dedup state: an identical snapshot is
        // accepted again (not skipped) and retried.
        writer.submit(vec![1u8; 8]);
        assert_eq!(writer.submitted(), 2);
        wait_until(|| writer.dropped() == 2);
        assert_eq!(
            writer.errors(),
            2 * PIPELINE_CACHE_WRITE_ATTEMPTS as u64
        );
        writer.shutdown(Duration::from_secs(5));
        assert!(!path.exists());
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
    fn retry_delay_doubles_and_is_capped() {
        assert_eq!(
            pipeline_cache_retry_delay(1),
            PIPELINE_CACHE_RETRY_BASE_DELAY
        );
        assert_eq!(
            pipeline_cache_retry_delay(2),
            PIPELINE_CACHE_RETRY_BASE_DELAY * 2
        );
        assert_eq!(
            pipeline_cache_retry_delay(3),
            PIPELINE_CACHE_RETRY_BASE_DELAY * 4
        );
        assert_eq!(
            pipeline_cache_retry_delay(30),
            PIPELINE_CACHE_RETRY_MAX_DELAY
        );
    }

    #[test]
    fn write_atomic_uses_unique_temps_and_keeps_the_target_on_rename_failure() {
        let (dir, path) = temp_cache_path("atomic");
        std::fs::create_dir_all(&dir).unwrap();
        // Temporary names are unique per call (pid + monotonic counter).
        let a = temp_sibling(&path);
        let b = temp_sibling(&path);
        assert_ne!(a, b);
        assert_ne!(a, path);
        assert!(a.file_name().unwrap().to_string_lossy().ends_with(".tmp"));

        // Two publications in a row replace the target and leave no temp file.
        write_atomic(&path, b"first").unwrap();
        write_atomic(&path, b"second").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"second");
        let leftovers: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|n| n.ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty(), "temp files left behind: {leftovers:?}");

        // Rename onto an existing directory fails (both platforms): the error
        // is returned, no direct-write fallback touches the target, and the
        // temporary file is removed.
        let target_dir = dir.join("occupied");
        std::fs::create_dir(&target_dir).unwrap();
        let err = write_atomic(&target_dir, b"data").unwrap_err();
        assert!(!err.to_string().is_empty());
        assert!(target_dir.is_dir(), "target must stay untouched");
        let leftovers: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|n| n.ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty(), "temp files left behind: {leftovers:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cache_versions_match_the_workspace_cargo_lock() {
        let lock = std::fs::read_to_string(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../Cargo.lock"
        ))
        .expect("workspace Cargo.lock");
        let locked = |name: &str| -> String {
            let mut matched = false;
            for line in lock.lines() {
                let line = line.trim();
                if line == "[[package]]" {
                    matched = false;
                    continue;
                }
                if let Some(rest) = line.strip_prefix("name = ") {
                    matched = rest.trim_matches('"') == name;
                } else if matched {
                    if let Some(rest) = line.strip_prefix("version = ") {
                        return rest.trim_matches('"').to_string();
                    }
                }
            }
            panic!("`{name}` not found in Cargo.lock");
        };
        assert_eq!(
            NAGA_VERSION,
            locked("naga"),
            "NAGA_VERSION drifted from Cargo.lock: bumping naga must invalidate the cache key"
        );
        assert_eq!(
            WGPU_VERSION,
            locked("wgpu"),
            "WGPU_VERSION drifted from Cargo.lock: bumping wgpu must invalidate the cache key"
        );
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
