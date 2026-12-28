//! Bounded, streaming spawn reader behind `gwe.classes.spawn_all` (review 95 L3).
//!
//! `gwe.classes._spawn_list` used to read a whole `.spawn` file and parse
//! every record before applying `limit`. This module replaces that with:
//!
//! * **root resolution** shared with `GameDataRoot`
//!   ([`gwe_assets::resolve_gamedata_dir`]): the game root and the `gamedata`
//!   directory itself resolve to one directory, so a second `gamedata` segment
//!   is never appended; explicit `path` values are resolved against that root
//!   and may not escape it;
//! * **bounded reading before allocation**: file size cap, record cap, record
//!   prefix cap (only the common spawn head is read, never the state block),
//!   string length cap, bounded diagnostics and a bounded listed range; the
//!   level and global containers are scanned as streams through a fixed
//!   buffer instead of being loaded whole;
//! * **range output + cache per content generation**: a package (parsed
//!   record prefix + scan position + warnings) is cached for one
//!   `(path, format, len, mtime)` key and only ranges up to the requested
//!   `limit` are parsed; a changed file drops the whole package, and an error
//!   or a cancelled scan drops it too;
//! * **paced, cancellable work** outside the VM thread: the scan ticks a
//!   budget (records / time) between steps, checks cancellation and the total
//!   scan budget, and only a completely finished immutable result is handed
//!   back to the VM thread, which merely converts it to Lua values.
//!
//! The module is pure Rust (no Lua types) so all limits and boundaries are
//! tested directly.

use std::fmt;
use std::fs::File;
use std::io::{BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime};

use gwe_classes::ClassRegistry;
use gwe_configs::ConfigDb;

/// Largest `.spawn` file accepted (metadata check before any read).
pub const MAX_SPAWN_FILE_BYTES: u64 = 512 * 1024 * 1024;
/// Largest number of records (objects) accepted in one file.
pub const MAX_SPAWN_RECORDS: usize = 131_072;
/// Largest number of records returned to Lua in one call.
pub const MAX_SPAWN_LISTED: usize = 32_768;
/// Largest accepted `section` / `name` Z-string of a spawn packet.
pub const MAX_SPAWN_STRING_BYTES: usize = 512;
/// Largest number of warnings kept.
pub const MAX_SPAWN_WARNINGS: usize = 16;
/// Largest total bytes of kept warnings.
pub const MAX_SPAWN_WARNING_BYTES: usize = 2048;
/// Fixed stream buffer used for every container scan.
pub const SCAN_BUFFER_BYTES: usize = 64 * 1024;
/// Records between cancellation and time-budget checks.
pub const STEP_RECORDS: usize = 1024;
/// Time between cancellation and budget checks.
pub const STEP_TIME: Duration = Duration::from_millis(2);
/// Total wall-clock budget of one read (refusal/cancel on excess).
pub const MAX_SPAWN_SCAN_TIME: Duration = Duration::from_secs(3);

const CHUNK_COMPRESSED: u32 = 0x8000_0000;
const M_SPAWN: u16 = 1;
const M_SPAWN_VERSION: u16 = 1 << 5;
const ALL_SPAWN_HEADER_CHUNK: u32 = 0;
const ALL_SPAWN_OBJECTS_CHUNK: u32 = 1;

/// `.spawn` container format.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SpawnFormat {
    /// Global `spawns/all.spawn` (chunk stream with the spawn graph).
    All,
    /// Per-level `levels/<level>/level.spawn` (`[u32][u32][packet]` list).
    Level,
}

impl SpawnFormat {
    /// Format name as reported to Lua.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::All => "all",
            Self::Level => "level",
        }
    }
}

/// What the Lua options asked for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SpawnRequest {
    /// `<gamedata>/spawns/all.spawn`.
    All,
    /// `<gamedata>/levels/<level>/level.spawn`.
    Level(String),
    /// Explicit path (relative to the `gamedata` root or absolute inside it).
    Path(String),
}

/// Bounds of one read; [`Default`] is the production policy.
#[derive(Clone, Debug)]
pub struct SpawnLimits {
    /// File size cap checked from metadata before any read.
    pub max_file_bytes: u64,
    /// Record cap of a container.
    pub max_records: usize,
    /// Maximum records returned to Lua (larger lists are truncated with a
    /// warning).
    pub max_listed: usize,
    /// Maximum length of a `section` / `name` Z-string.
    pub max_string_bytes: usize,
    /// Maximum warnings kept.
    pub max_warnings: usize,
    /// Maximum total bytes of kept warnings.
    pub max_warning_bytes: usize,
    /// Stream buffer size.
    pub buffer_bytes: usize,
    /// Records between cancellation/budget checks.
    pub step_records: usize,
    /// Time between cancellation/budget checks.
    pub step_time: Duration,
    /// Total wall-clock budget of the read.
    pub max_scan_time: Duration,
}

impl Default for SpawnLimits {
    fn default() -> Self {
        Self {
            max_file_bytes: MAX_SPAWN_FILE_BYTES,
            max_records: MAX_SPAWN_RECORDS,
            max_listed: MAX_SPAWN_LISTED,
            max_string_bytes: MAX_SPAWN_STRING_BYTES,
            max_warnings: MAX_SPAWN_WARNINGS,
            max_warning_bytes: MAX_SPAWN_WARNING_BYTES,
            buffer_bytes: SCAN_BUFFER_BYTES,
            step_records: STEP_RECORDS,
            step_time: STEP_TIME,
            max_scan_time: MAX_SPAWN_SCAN_TIME,
        }
    }
}

/// Cancellation flag shared with a running scan.
#[derive(Clone, Debug, Default)]
pub struct CancelToken {
    flag: Arc<std::sync::atomic::AtomicBool>,
}

impl CancelToken {
    /// Fresh, not cancelled token.
    pub fn new() -> Self {
        Self::default()
    }

    #[allow(dead_code)] // cancellation is driven by callers (tests, host shutdown)
    /// Requests cancellation; the running scan drops its package.
    pub fn cancel(&self) {
        self.flag.store(true, std::sync::atomic::Ordering::SeqCst);
    }

    /// Whether cancellation was requested.
    pub fn is_cancelled(&self) -> bool {
        self.flag.load(std::sync::atomic::Ordering::SeqCst)
    }
}

/// Failure of a spawn read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SpawnReadError {
    /// Malformed request (level name, explicit path).
    InvalidRequest(String),
    /// The file could not be opened, is outside the root or exceeds a limit.
    CannotRead {
        /// Path that was read.
        path: String,
        /// Reason.
        reason: String,
    },
    /// The container or a record is malformed or exceeds a limit.
    CannotParse {
        /// Path that was read.
        path: String,
        /// Reason.
        reason: String,
    },
    /// The scan was cancelled; the package was dropped.
    Cancelled,
    /// The read exceeded its wall-clock budget; the package was dropped.
    BudgetExceeded {
        /// Elapsed milliseconds.
        millis: u128,
    },
}

impl fmt::Display for SpawnReadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidRequest(message) => write!(f, "{message}"),
            Self::CannotRead { path, reason } => write!(f, "cannot read {path}: {reason}"),
            Self::CannotParse { path, reason } => write!(f, "cannot parse {path}: {reason}"),
            Self::Cancelled => write!(f, "spawn read cancelled"),
            Self::BudgetExceeded { millis } => {
                write!(f, "spawn read exceeded its budget ({millis} ms)")
            }
        }
    }
}

impl std::error::Error for SpawnReadError {}

/// Common spawn packet head (`CSE_Abstract::Spawn_Write`), the only part the
/// Lua list needs. Story ids / state blocks are never read here.
#[derive(Clone, Debug, PartialEq)]
pub struct SpawnObjectHead {
    /// Spawn id (`_SPAWN_ID` vertex id / entity chunk index).
    pub spawn_id: u32,
    /// Object id from the packet.
    pub id: u16,
    /// Parent object id.
    pub parent: u16,
    /// Section name.
    pub section: String,
    /// Spawn name (`name_replace`).
    pub name: String,
    /// World position.
    pub position: [f32; 3],
    /// World angles.
    pub angle: [f32; 3],
    /// Respawn time.
    pub respawn_time: u16,
    /// Spawn flags.
    pub flags: u16,
    /// Spawn packet version.
    pub version: u16,
}

/// A record with its config-resolved class, ready for Lua conversion.
#[derive(Clone, Debug)]
pub struct ResolvedRecord {
    /// Spawn packet head.
    pub head: SpawnObjectHead,
    /// `class = <CLSID text>` of the section, when the configs have it.
    pub class_text: Option<String>,
    /// Registry class name of `class_text`.
    pub class_name: Option<String>,
    /// Numeric CLSID hash of `class_text`.
    pub class_id: Option<i64>,
}

/// Result of one range read.
#[derive(Clone, Debug)]
pub struct SpawnList {
    /// Resolved `gamedata` directory the source was read from.
    pub source_root: PathBuf,
    /// Chosen source file.
    pub source: PathBuf,
    /// Source format.
    pub format: SpawnFormat,
    /// Total record count of the source.
    pub count: usize,
    /// Number of records in [`SpawnList::records`].
    pub listed: usize,
    /// Bounded scan warnings.
    pub warnings: Vec<String>,
    /// Parsed record prefix `[0, listed)`.
    pub records: Vec<SpawnObjectHead>,
}

/// Resolves `class = <CLSID text>` of every record against the config
/// database and the built-in class registry (pure function, no Lua).
pub fn resolve_classes(records: Vec<SpawnObjectHead>, configs: &ConfigDb) -> Vec<ResolvedRecord> {
    let registry = ClassRegistry::builtin();
    let mut resolved = std::collections::HashMap::new();
    records
        .into_iter()
        .map(|head| {
            let section = head.section.trim().to_ascii_lowercase();
            let (class_text, class_name, class_id) = resolved.entry(section).or_insert_with_key(|key| {
                let text = configs.class_of(key);
                let name = text.and_then(|alias| {
                    registry.by_clsid_text(alias).or_else(|| registry.get(alias))
                });
                (
                    text.map(str::to_owned),
                    name.map(|def| def.name.to_owned()),
                    text.map(|alias| i64::from(gwe_classes::clsid_from_text(alias))),
                )
            }).clone();
            ResolvedRecord {
                head,
                class_text,
                class_name,
                class_id,
            }
        })
        .collect()
}

// ---------------------------------------------------------------------------
// Source selection
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
struct SelectedSource {
    gamedata_root: PathBuf,
    path: PathBuf,
    format: SpawnFormat,
}

fn validate_level_name(level: &str) -> Result<(), SpawnReadError> {
    if level.is_empty()
        || level == "."
        || level == ".."
        || level.contains('/')
        || level.contains('\\')
        || level.chars().any(|c| c.is_control())
    {
        return Err(SpawnReadError::InvalidRequest(format!(
            "invalid level name '{level}'"
        )));
    }
    Ok(())
}

/// Restores the native separator style of the shared root resolver (it
/// normalises both separators to `/` for its checks and for `GameDataRoot`).
fn native_path(path: PathBuf) -> PathBuf {
    if std::path::MAIN_SEPARATOR == '/' {
        return path;
    }
    let separator = std::path::MAIN_SEPARATOR.to_string();
    PathBuf::from(path.to_string_lossy().replace('/', &separator))
}

fn select_source(root: &Path, request: &SpawnRequest) -> Result<SelectedSource, SpawnReadError> {
    let gamedata_root = native_path(gwe_assets::resolve_gamedata_path(root));
    match request {
        SpawnRequest::All => Ok(SelectedSource {
            path: gamedata_root.join("spawns").join("all.spawn"),
            format: SpawnFormat::All,
            gamedata_root,
        }),
        SpawnRequest::Level(level) => {
            validate_level_name(level)?;
            Ok(SelectedSource {
                path: gamedata_root
                    .join("levels")
                    .join(level)
                    .join("level.spawn"),
                format: SpawnFormat::Level,
                gamedata_root,
            })
        }
        SpawnRequest::Path(raw) => explicit_source(gamedata_root, raw),
    }
}

fn explicit_source(
    gamedata_root: PathBuf,
    raw: &str,
) -> Result<SelectedSource, SpawnReadError> {
    if raw.is_empty() || raw.contains('\0') || raw.chars().any(|c| c.is_control()) {
        return Err(SpawnReadError::InvalidRequest(
            "invalid spawn path".to_owned(),
        ));
    }
    let unified = raw.replace('\\', "/");
    let drive_prefix = unified.len() >= 2 && unified.as_bytes()[1] == b':';
    let absolute = drive_prefix || unified.starts_with('/');
    let mut parts: Vec<&str> = Vec::new();
    for comp in unified.split('/') {
        match comp {
            "" | "." => continue,
            ".." => {
                return Err(SpawnReadError::InvalidRequest(format!(
                    "spawn path '{raw}' must not contain '..'"
                )))
            }
            other => parts.push(other),
        }
    }
    if parts.is_empty() {
        return Err(SpawnReadError::InvalidRequest(format!(
            "invalid spawn path '{raw}'"
        )));
    }
    let format = if parts
        .last()
        .is_some_and(|name| name.eq_ignore_ascii_case("level.spawn"))
    {
        SpawnFormat::Level
    } else {
        SpawnFormat::All
    };
    let candidate = if absolute {
        PathBuf::from(&unified)
    } else {
        let mut path = gamedata_root.clone();
        for comp in &parts {
            path.push(comp);
        }
        path
    };
    let canonical_candidate = std::fs::canonicalize(&candidate).map_err(|error| {
        SpawnReadError::CannotRead {
            path: candidate.display().to_string(),
            reason: error.to_string(),
        }
    })?;
    let canonical_root = std::fs::canonicalize(&gamedata_root).map_err(|error| {
        SpawnReadError::CannotRead {
            path: gamedata_root.display().to_string(),
            reason: error.to_string(),
        }
    })?;
    if !canonical_candidate.starts_with(&canonical_root) {
        return Err(SpawnReadError::CannotRead {
            path: candidate.display().to_string(),
            reason: format!(
                "path is outside the gamedata root {}",
                gamedata_root.display()
            ),
        });
    }
    let meta = std::fs::metadata(&candidate).map_err(|error| SpawnReadError::CannotRead {
        path: candidate.display().to_string(),
        reason: error.to_string(),
    })?;
    if !meta.is_file() {
        return Err(SpawnReadError::CannotRead {
            path: candidate.display().to_string(),
            reason: "not a regular file".to_owned(),
        });
    }
    Ok(SelectedSource {
        gamedata_root,
        path: candidate,
        format,
    })
}

// ---------------------------------------------------------------------------
// Bounded warnings and scan budget
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Default)]
struct Warnings {
    items: Vec<String>,
    bytes: usize,
    suppressed: usize,
}

impl Warnings {
    fn push(&mut self, message: String, limits: &SpawnLimits) {
        if self.items.len() >= limits.max_warnings
            || self.bytes.saturating_add(message.len()) > limits.max_warning_bytes
        {
            self.suppressed += 1;
            return;
        }
        self.bytes += message.len();
        self.items.push(message);
    }

    fn output(&self, extra: Option<String>, limits: &SpawnLimits) -> Vec<String> {
        let mut out = self.items.clone();
        let mut suppressed = self.suppressed;
        if let Some(message) = extra {
            if out.len() < limits.max_warnings
                && self.bytes.saturating_add(message.len()) <= limits.max_warning_bytes
            {
                out.push(message);
            } else {
                suppressed += 1;
            }
        }
        if suppressed > 0 {
            let note = format!("{suppressed} more spawn warning(s) suppressed");
            if out.len() < limits.max_warnings.max(1)
                && self.bytes.saturating_add(note.len()) <= limits.max_warning_bytes.max(note.len())
            {
                out.push(note);
            }
        }
        out
    }
}

struct Budget {
    started: Instant,
    last_step: Instant,
    scanned: usize,
}

impl Budget {
    fn new() -> Self {
        let now = Instant::now();
        Self {
            started: now,
            last_step: now,
            scanned: 0,
        }
    }

    fn tick(
        &mut self,
        limits: &SpawnLimits,
        cancel: &mut dyn FnMut(usize) -> bool,
    ) -> Result<(), SpawnReadError> {
        self.scanned = self.scanned.saturating_add(1);
        let due = self.scanned % limits.step_records.max(1) == 0
            || self.last_step.elapsed() >= limits.step_time;
        if due {
            self.last_step = Instant::now();
            if cancel(self.scanned) {
                return Err(SpawnReadError::Cancelled);
            }
            let elapsed = self.started.elapsed();
            if elapsed > limits.max_scan_time {
                return Err(SpawnReadError::BudgetExceeded {
                    millis: elapsed.as_millis(),
                });
            }
        }
        Ok(())
    }
}

fn io_fail(path: &Path, error: std::io::Error) -> SpawnReadError {
    SpawnReadError::CannotRead {
        path: path.display().to_string(),
        reason: error.to_string(),
    }
}

fn parse_fail(path: &Path, reason: impl Into<String>) -> SpawnReadError {
    SpawnReadError::CannotParse {
        path: path.display().to_string(),
        reason: reason.into(),
    }
}

// ---------------------------------------------------------------------------
// Streaming chunk scanner
// ---------------------------------------------------------------------------

enum HeaderResult {
    Chunk(ChunkHeader),
    End,
    Trailing(u64),
    Truncated { id: u32, size: u64, avail: u64 },
    Io(std::io::Error),
}

struct ChunkHeader {
    id: u32,
    compressed: bool,
    size: u64,
    data_off: u64,
}

/// Sequential reader over the `[u32 id][u32 size][payload]` chunk stream of
/// a bounded file region. Payloads that are not needed are skipped with
/// `seek_relative`, which stays inside the read buffer for small payloads and
/// seeks over large ones without allocating.
struct Scanner {
    reader: BufReader<File>,
    pos: u64,
    end: u64,
}

impl Scanner {
    fn open(path: &Path, start: u64, end: u64, buffer_bytes: usize) -> std::io::Result<Self> {
        let file = File::open(path)?;
        let mut reader = BufReader::with_capacity(buffer_bytes.max(1024), file);
        reader.seek(SeekFrom::Start(start))?;
        Ok(Self { reader, pos: start, end })
    }

    fn position(&self) -> u64 {
        self.pos
    }

    fn header(&mut self) -> HeaderResult {
        if self.pos >= self.end {
            return HeaderResult::End;
        }
        let remaining = self.end - self.pos;
        if remaining < 8 {
            return HeaderResult::Trailing(remaining);
        }
        let mut hdr = [0u8; 8];
        if let Err(error) = self.reader.read_exact(&mut hdr) {
            return HeaderResult::Io(error);
        }
        let id_raw = u32::from_le_bytes(hdr[0..4].try_into().unwrap());
        let size = u32::from_le_bytes(hdr[4..8].try_into().unwrap()) as u64;
        let data_off = self.pos + 8;
        let avail = self.end.saturating_sub(data_off);
        if size > avail {
            return HeaderResult::Truncated {
                id: id_raw & !CHUNK_COMPRESSED,
                size,
                avail,
            };
        }
        self.pos = data_off;
        HeaderResult::Chunk(ChunkHeader {
            id: id_raw & !CHUNK_COMPRESSED,
            compressed: id_raw & CHUNK_COMPRESSED != 0,
            size,
            data_off,
        })
    }

    fn read_exact(&mut self, buf: &mut [u8]) -> std::io::Result<()> {
        self.reader.read_exact(buf)?;
        self.pos += buf.len() as u64;
        Ok(())
    }

    fn skip(&mut self, n: u64) -> std::io::Result<()> {
        if n == 0 {
            return Ok(());
        }
        self.reader.seek_relative(n as i64)?;
        self.pos += n;
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Spawn packet head parsing
// ---------------------------------------------------------------------------

fn head_limit(limits: &SpawnLimits) -> usize {
    limits.max_string_bytes.saturating_mul(2).saturating_add(64)
}

struct HeadCursor<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> HeadCursor<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }

    fn remaining(&self) -> usize {
        self.data.len().saturating_sub(self.pos)
    }

    fn read(&mut self, n: usize) -> Result<&'a [u8], String> {
        if self.remaining() < n {
            return Err(format!("truncated spawn packet head ({n} bytes needed)"));
        }
        let out = &self.data[self.pos..self.pos + n];
        self.pos += n;
        Ok(out)
    }

    fn u8(&mut self) -> Result<u8, String> {
        Ok(self.read(1)?[0])
    }

    fn u16(&mut self) -> Result<u16, String> {
        Ok(u16::from_le_bytes(self.read(2)?.try_into().unwrap()))
    }

    fn f32(&mut self) -> Result<f32, String> {
        Ok(f32::from_le_bytes(self.read(4)?.try_into().unwrap()))
    }

    fn vec3(&mut self) -> Result<[f32; 3], String> {
        Ok([self.f32()?, self.f32()?, self.f32()?])
    }

    fn string_z(&mut self, max: usize) -> Result<String, String> {
        let rest = &self.data[self.pos.min(self.data.len())..];
        let Some(nul) = rest.iter().position(|&b| b == 0) else {
            if rest.len() > max {
                return Err(format!("string exceeds {max} bytes"));
            }
            return Err("missing NUL terminator in spawn string".to_owned());
        };
        if nul > max {
            return Err(format!("string of {nul} bytes exceeds {max} bytes"));
        }
        let bytes = &rest[..nul];
        self.pos += nul + 1;
        Ok(decode_spawn_string(bytes))
    }
}

fn decode_spawn_string(bytes: &[u8]) -> String {
    match std::str::from_utf8(bytes) {
        Ok(text) => text.to_owned(),
        Err(_) => bytes.iter().map(|&b| b as char).collect(),
    }
}

fn head_from_bytes(
    packet: &[u8],
    spawn_id: u32,
    limits: &SpawnLimits,
) -> Result<SpawnObjectHead, String> {
    let mut c = HeadCursor::new(packet);
    let m = c.u16().map_err(|e| format!("object {spawn_id}: {e}"))?;
    if m != M_SPAWN {
        return Err(format!(
            "object {spawn_id}: packet id {m} != M_SPAWN ({M_SPAWN})"
        ));
    }
    let section = c
        .string_z(limits.max_string_bytes)
        .map_err(|e| format!("object {spawn_id}: section: {e}"))?;
    let name = c
        .string_z(limits.max_string_bytes)
        .map_err(|e| format!("object {spawn_id}: name: {e}"))?;
    let _game_id = c.u8().map_err(|e| format!("object {spawn_id}: {e}"))?;
    let _rp = c.u8().map_err(|e| format!("object {spawn_id}: {e}"))?;
    let position = c.vec3().map_err(|e| format!("object {spawn_id}: {e}"))?;
    let angle = c.vec3().map_err(|e| format!("object {spawn_id}: {e}"))?;
    let respawn_time = c.u16().map_err(|e| format!("object {spawn_id}: {e}"))?;
    let id = c.u16().map_err(|e| format!("object {spawn_id}: {e}"))?;
    let parent = c.u16().map_err(|e| format!("object {spawn_id}: {e}"))?;
    let _phantom = c.u16().map_err(|e| format!("object {spawn_id}: {e}"))?;
    let flags = c.u16().map_err(|e| format!("object {spawn_id}: {e}"))?;
    let version = if flags & M_SPAWN_VERSION != 0 && c.remaining() >= 2 {
        c.u16().map_err(|e| format!("object {spawn_id}: {e}"))?
    } else {
        0
    };
    Ok(SpawnObjectHead {
        spawn_id,
        id,
        parent,
        section,
        name,
        position,
        angle,
        respawn_time,
        flags,
        version,
    })
}

fn parse_packet_head(
    prefix: &[u8],
    spawn_id: u32,
    limits: &SpawnLimits,
    path: &Path,
) -> Result<SpawnObjectHead, SpawnReadError> {
    head_from_bytes(prefix, spawn_id, limits).map_err(|reason| parse_fail(path, reason))
}

// ---------------------------------------------------------------------------
// Package cache per content generation
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
struct PackageKey {
    path: PathBuf,
    format: SpawnFormat,
    len: u64,
    modified: Option<SystemTime>,
}

#[derive(Debug)]
struct PackageState {
    /// Total records (for `All` with a declared count this may be the
    /// declared count before the stream is verified).
    count: usize,
    /// `Level` only: the header scan computed `count`.
    counted: bool,
    /// Parsed record prefix `[0, records.len())`.
    records: Vec<SpawnObjectHead>,
    warnings: Warnings,
    /// `All` only: bounds of the vertex stream (`data_off`, `size`).
    vertex_region: Option<(u64, u64)>,
    /// `All` only: declared vertex count (`graph` sub-chunk 0).
    declared: Option<usize>,
    /// `All` only: where the next record scan continues (declared-count path).
    cursor: Option<u64>,
    /// `All` only: the stream was traversed to its end (or to the declared
    /// count) and `count` is final.
    stream_verified: bool,
}

#[derive(Debug)]
struct CachedPackage {
    key: PackageKey,
    state: PackageState,
}

impl PackageState {
    fn new() -> Self {
        Self {
            count: 0,
            counted: false,
            records: Vec::new(),
            warnings: Warnings::default(),
            vertex_region: None,
            declared: None,
            cursor: None,
            stream_verified: false,
        }
    }
}

/// Streaming spawn reader with a one-package cache per content generation.
#[derive(Debug, Default)]
pub struct SpawnReader {
    cache: Mutex<Option<CachedPackage>>,
}

impl SpawnReader {
    /// Creates an empty reader.
    pub fn new() -> Self {
        Self::default()
    }

    #[allow(dead_code)] // explicit release hook for host shutdown
    /// Drops the cached package (e.g. on VM shutdown).
    pub fn clear(&self) {
        *self.lock_cache() = None;
    }

    fn lock_cache(&self) -> MutexGuard<'_, Option<CachedPackage>> {
        self.cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Reads at most `limit` records (all when `None`) of the requested spawn
    /// source under `root`, parsing only that range and caching the immutable
    /// package for the file's content generation. `cancel` is polled between
    /// scan steps; a cancellation, budget refusal or parse error drops the
    /// package entirely.
    pub fn list(
        &self,
        root: &Path,
        request: &SpawnRequest,
        limit: Option<usize>,
        limits: &SpawnLimits,
        cancel: &mut dyn FnMut(usize) -> bool,
    ) -> Result<SpawnList, SpawnReadError> {
        if cancel(0) {
            return Err(SpawnReadError::Cancelled);
        }
        let selected = select_source(root, request)?;
        let meta = std::fs::metadata(&selected.path).map_err(|error| {
            SpawnReadError::CannotRead {
                path: selected.path.display().to_string(),
                reason: error.to_string(),
            }
        })?;
        if !meta.is_file() {
            return Err(SpawnReadError::CannotRead {
                path: selected.path.display().to_string(),
                reason: "not a regular file".to_owned(),
            });
        }
        let len = meta.len();
        if len > limits.max_file_bytes {
            return Err(SpawnReadError::CannotRead {
                path: selected.path.display().to_string(),
                reason: format!(
                    "file is {len} bytes, limit is {} bytes",
                    limits.max_file_bytes
                ),
            });
        }
        let key = PackageKey {
            path: selected.path.clone(),
            format: selected.format,
            len,
            modified: meta.modified().ok(),
        };
        let mut guard = self.lock_cache();
        if guard.as_ref().is_some_and(|cached| cached.key != key) {
            *guard = None;
        }
        let result = match selected.format {
            SpawnFormat::Level => read_level(&mut guard, &selected, key, limit, limits, cancel),
            SpawnFormat::All => read_all(&mut guard, &selected, key, limit, limits, cancel),
        };
        if result.is_err() {
            // Refusal/cancellation frees the whole package.
            *guard = None;
        }
        result
    }
}

fn listed_count(total: usize, limit: Option<usize>, limits: &SpawnLimits) -> usize {
    let want = limit.map_or(total, |n| n.min(total));
    want.min(limits.max_listed)
}

fn truncation_warning(
    total: usize,
    limit: Option<usize>,
    limits: &SpawnLimits,
) -> Option<String> {
    if total > limits.max_listed && limit.map_or(true, |n| n > limits.max_listed) {
        Some(format!(
            "listed truncated to {} of {} records",
            limits.max_listed, total
        ))
    } else {
        None
    }
}

// ---------------------------------------------------------------------------
// level.spawn
// ---------------------------------------------------------------------------

fn read_level(
    slot: &mut Option<CachedPackage>,
    selected: &SelectedSource,
    key: PackageKey,
    limit: Option<usize>,
    limits: &SpawnLimits,
    cancel: &mut dyn FnMut(usize) -> bool,
) -> Result<SpawnList, SpawnReadError> {
    let path = &selected.path;
    let (mut records, mut warnings, mut counted, mut count) = match slot.take() {
        Some(package) => {
            let state = package.state;
            (
                state.records,
                state.warnings,
                state.counted,
                state.count,
            )
        }
        None => (Vec::new(), Warnings::default(), false, 0),
    };
    let parse_limit = limit.map_or(limits.max_listed, |n| n.min(limits.max_listed));
    let mut budget = Budget::new();
    let mut scanner = Scanner::open(path, 0, key.len, limits.buffer_bytes).map_err(|e| io_fail(path, e))?;
    let mut index = 0usize;
    loop {
        if counted && (records.len() >= parse_limit || index >= count) {
            break;
        }
        let chunk = match scanner.header() {
            HeaderResult::Chunk(chunk) => chunk,
            HeaderResult::End => break,
            HeaderResult::Trailing(n) => {
                if !counted {
                    warnings.push(
                        format!("level.spawn: trailing {n} bytes do not form a chunk header"),
                        limits,
                    );
                }
                break;
            }
            HeaderResult::Truncated { id, size, avail } => {
                if !counted {
                    warnings.push(
                        format!(
                            "level.spawn: chunk 0x{id:X} declares {size} bytes, only {avail} available"
                        ),
                        limits,
                    );
                }
                break;
            }
            HeaderResult::Io(error) => return Err(io_fail(path, error)),
        };
        budget.tick(limits, cancel)?;
        if chunk.compressed {
            if !counted {
                warnings.push(format!("skipped compressed chunk {}", chunk.id), limits);
            }
            scanner.skip(chunk.size).map_err(|e| io_fail(path, e))?;
            continue;
        }
        if index >= limits.max_records {
            return Err(parse_fail(
                path,
                format!("record limit {} exceeded", limits.max_records),
            ));
        }
        let parse_this = index >= records.len() && index < parse_limit;
        if parse_this {
            let take = chunk.size.min(head_limit(limits) as u64) as usize;
            let mut buf = vec![0u8; take];
            scanner.read_exact(&mut buf).map_err(|e| io_fail(path, e))?;
            scanner
                .skip(chunk.size - take as u64)
                .map_err(|e| io_fail(path, e))?;
            let head = parse_packet_head(&buf, index as u32, limits, path)?;
            records.push(head);
        } else {
            scanner.skip(chunk.size).map_err(|e| io_fail(path, e))?;
        }
        index += 1;
    }
    if !counted {
        count = index;
        counted = true;
    }
    let listed = listed_count(count, limit, limits).min(records.len());
    let extra = truncation_warning(count, limit, limits);
    let output_warnings = warnings.output(extra, limits);
    let out_records = records[..listed].to_vec();
    *slot = Some(CachedPackage {
        key: key.clone(),
        state: PackageState {
            // (format is implied by the reader path)
            count,
            counted,
            records,
            warnings,
            vertex_region: None,
            declared: None,
            cursor: None,
            stream_verified: true,
        },
    });
    Ok(SpawnList {
        source_root: selected.gamedata_root.clone(),
        source: path.clone(),
        format: SpawnFormat::Level,
        count,
        listed,
        warnings: output_warnings,
        records: out_records,
    })
}

// ---------------------------------------------------------------------------
// all.spawn
// ---------------------------------------------------------------------------

struct Structure {
    vertex_region: (u64, u64),
    declared: Option<usize>,
}

fn scan_all_structure(
    path: &Path,
    file_len: u64,
    limits: &SpawnLimits,
    budget: &mut Budget,
    cancel: &mut dyn FnMut(usize) -> bool,
) -> Result<Structure, SpawnReadError> {
    let mut scanner =
        Scanner::open(path, 0, file_len, limits.buffer_bytes).map_err(|e| io_fail(path, e))?;
    let mut header_found = false;
    let mut graph_region: Option<(u64, u64)> = None;
    loop {
        let chunk = match scanner.header() {
            HeaderResult::Chunk(chunk) => chunk,
            HeaderResult::End | HeaderResult::Trailing(_) => break,
            HeaderResult::Truncated { id, size, avail } => {
                return Err(parse_fail(
                    path,
                    format!(
                        "all.spawn chunk 0x{id:X} declares {size} bytes, only {avail} available"
                    ),
                ));
            }
            HeaderResult::Io(error) => return Err(io_fail(path, error)),
        };
        budget.tick(limits, cancel)?;
        match chunk.id {
            ALL_SPAWN_HEADER_CHUNK => {
                if chunk.compressed {
                    return Err(parse_fail(
                        path,
                        "all.spawn header: compressed chunk is not supported",
                    ));
                }
                if chunk.size < 44 {
                    return Err(parse_fail(
                        path,
                        format!(
                            "all.spawn header chunk is {} bytes, 44 expected",
                            chunk.size
                        ),
                    ));
                }
                let mut header = [0u8; 44];
                scanner
                    .read_exact(&mut header)
                    .map_err(|e| io_fail(path, e))?;
                scanner
                    .skip(chunk.size - 44)
                    .map_err(|e| io_fail(path, e))?;
                header_found = true;
            }
            ALL_SPAWN_OBJECTS_CHUNK => {
                if chunk.compressed {
                    return Err(parse_fail(
                        path,
                        "all.spawn objects: compressed chunk is not supported",
                    ));
                }
                if graph_region.is_none() {
                    graph_region = Some((chunk.data_off, chunk.size));
                }
                scanner.skip(chunk.size).map_err(|e| io_fail(path, e))?;
            }
            _ => scanner.skip(chunk.size).map_err(|e| io_fail(path, e))?,
        }
        if header_found && graph_region.is_some() {
            break;
        }
    }
    if !header_found {
        return Err(parse_fail(path, "missing chunk 0x0 (all.spawn header)"));
    }
    let (graph_off, graph_len) =
        graph_region.ok_or_else(|| parse_fail(path, "missing chunk 0x1 (spawn graph)"))?;
    let mut graph = Scanner::open(
        path,
        graph_off,
        graph_off.saturating_add(graph_len),
        limits.buffer_bytes,
    )
    .map_err(|e| io_fail(path, e))?;
    let mut declared: Option<usize> = None;
    let mut vertex: Option<(u64, u64)> = None;
    loop {
        let chunk = match graph.header() {
            HeaderResult::Chunk(chunk) => chunk,
            // Old `read_chunks_lenient` ignored graph tail errors.
            HeaderResult::End | HeaderResult::Trailing(_) | HeaderResult::Truncated { .. } => {
                break
            }
            HeaderResult::Io(error) => return Err(io_fail(path, error)),
        };
        budget.tick(limits, cancel)?;
        if chunk.compressed {
            graph.skip(chunk.size).map_err(|e| io_fail(path, e))?;
            continue;
        }
        match chunk.id {
            0 if declared.is_none() => {
                if chunk.size == 4 {
                    let mut bytes = [0u8; 4];
                    graph.read_exact(&mut bytes).map_err(|e| io_fail(path, e))?;
                    declared = Some(u32::from_le_bytes(bytes) as usize);
                } else {
                    graph.skip(chunk.size).map_err(|e| io_fail(path, e))?;
                }
            }
            1 if vertex.is_none() => {
                vertex = Some((chunk.data_off, chunk.size));
                graph.skip(chunk.size).map_err(|e| io_fail(path, e))?;
            }
            _ => graph.skip(chunk.size).map_err(|e| io_fail(path, e))?,
        }
        if declared.is_some() && vertex.is_some() {
            break;
        }
    }
    let vertex_region = vertex
        .ok_or_else(|| parse_fail(path, "missing graph chunk 0x1 (spawn vertices)"))?;
    Ok(Structure {
        vertex_region,
        declared,
    })
}

/// Reads a chunk header of an inner (lenient) payload region. A malformed
/// tail consumes the remaining bytes and returns `None` (old
/// `read_chunks_lenient` behaviour for vertex / wrapper payloads).
fn inner_chunk(
    scanner: &mut Scanner,
    left: &mut u64,
    path: &Path,
) -> Result<Option<(u32, bool, u64)>, SpawnReadError> {
    if *left < 8 {
        if *left > 0 {
            scanner.skip(*left).map_err(|e| io_fail(path, e))?;
            *left = 0;
        }
        return Ok(None);
    }
    let mut hdr = [0u8; 8];
    scanner.read_exact(&mut hdr).map_err(|e| io_fail(path, e))?;
    *left -= 8;
    let id_raw = u32::from_le_bytes(hdr[0..4].try_into().unwrap());
    let size = u32::from_le_bytes(hdr[4..8].try_into().unwrap()) as u64;
    let id = id_raw & !CHUNK_COMPRESSED;
    let compressed = id_raw & CHUNK_COMPRESSED != 0;
    if size > *left {
        let rest = *left;
        scanner.skip(rest).map_err(|e| io_fail(path, e))?;
        *left = 0;
        return Ok(None);
    }
    Ok(Some((id, compressed, size)))
}

fn parse_vertex_stream(
    scanner: &mut Scanner,
    chunk_id: u32,
    payload_len: u64,
    limits: &SpawnLimits,
    path: &Path,
) -> Result<SpawnObjectHead, SpawnReadError> {
    let mut left = payload_len;
    let mut spawn_id: Option<u32> = None;
    let mut wrapper_seen = false;
    let mut packet_prefix: Option<Vec<u8>> = None;
    while let Some((id, compressed, size)) = inner_chunk(scanner, &mut left, path)? {
        if compressed {
            scanner.skip(size).map_err(|e| io_fail(path, e))?;
            left -= size;
            continue;
        }
        match id {
            0 => {
                if size >= 2 {
                    let mut bytes = [0u8; 2];
                    scanner.read_exact(&mut bytes).map_err(|e| io_fail(path, e))?;
                    spawn_id = Some(u16::from_le_bytes(bytes) as u32);
                    scanner.skip(size - 2).map_err(|e| io_fail(path, e))?;
                } else {
                    scanner.skip(size).map_err(|e| io_fail(path, e))?;
                }
                left -= size;
            }
            1 => {
                wrapper_seen = true;
                let mut wleft = size;
                let mut found_packet = false;
                while let Some((wid, wcompressed, wsize)) =
                    inner_chunk(scanner, &mut wleft, path)?
                {
                    if wcompressed || wid != 0 || found_packet {
                        scanner.skip(wsize).map_err(|e| io_fail(path, e))?;
                        wleft -= wsize;
                        continue;
                    }
                    if wsize < 2 {
                        scanner.skip(wsize).map_err(|e| io_fail(path, e))?;
                        wleft -= wsize;
                        continue;
                    }
                    let mut len_bytes = [0u8; 2];
                    scanner
                        .read_exact(&mut len_bytes)
                        .map_err(|e| io_fail(path, e))?;
                    let packet_len = u16::from_le_bytes(len_bytes) as u64;
                    let avail = wsize - 2;
                    if packet_len > avail {
                        return Err(parse_fail(
                            path,
                            format!(
                                "spawn packet declares {packet_len} bytes, only {avail} available"
                            ),
                        ));
                    }
                    let take = packet_len.min(head_limit(limits) as u64) as usize;
                    let mut prefix = vec![0u8; take];
                    scanner
                        .read_exact(&mut prefix)
                        .map_err(|e| io_fail(path, e))?;
                    scanner
                        .skip(avail - take as u64)
                        .map_err(|e| io_fail(path, e))?;
                    packet_prefix = Some(prefix);
                    found_packet = true;
                    wleft -= wsize;
                }
                if wleft > 0 {
                    scanner.skip(wleft).map_err(|e| io_fail(path, e))?;
                }
                left -= size;
            }
            _ => {
                scanner.skip(size).map_err(|e| io_fail(path, e))?;
                left -= size;
            }
        }
    }
    if left > 0 {
        scanner.skip(left).map_err(|e| io_fail(path, e))?;
    }
    let spawn_id = spawn_id.ok_or_else(|| {
        parse_fail(
            path,
            format!("spawn graph vertex chunk {chunk_id} has no id"),
        )
    })?;
    if !wrapper_seen {
        return Err(parse_fail(
            path,
            format!("vertex {spawn_id} has no entity chunk"),
        ));
    }
    let prefix = packet_prefix
        .ok_or_else(|| parse_fail(path, format!("vertex {spawn_id} has no spawn packet chunk")))?;
    parse_packet_head(&prefix, spawn_id, limits, path)
}

#[allow(clippy::too_many_arguments)]
fn read_all(
    slot: &mut Option<CachedPackage>,
    selected: &SelectedSource,
    key: PackageKey,
    limit: Option<usize>,
    limits: &SpawnLimits,
    cancel: &mut dyn FnMut(usize) -> bool,
) -> Result<SpawnList, SpawnReadError> {
    let path = &selected.path;
    let mut state = match slot.take() {
        Some(package) => package.state,
        None => PackageState::new(),
    };
    let mut budget = Budget::new();
    if state.vertex_region.is_none() {
        let structure = scan_all_structure(path, key.len, limits, &mut budget, cancel)?;
        state.vertex_region = Some(structure.vertex_region);
        state.declared = structure.declared;
        state.cursor = Some(structure.vertex_region.0);
        if let Some(declared) = structure.declared {
            if declared > limits.max_records {
                return Err(parse_fail(
                    path,
                    format!(
                        "declared record count {declared} exceeds limit {}",
                        limits.max_records
                    ),
                ));
            }
            state.count = declared;
        }
    }
    let (v_off, v_len) = state.vertex_region.expect("vertex region was initialized");
    let region_end = v_off.saturating_add(v_len);
    let declared = state.declared;
    let mut want = match limit {
        Some(n) => match declared {
            Some(d) => n.min(d).min(limits.max_listed),
            None => n.min(limits.max_listed),
        },
        None => match declared {
            Some(d) => d.min(limits.max_listed),
            None => limits.max_listed,
        },
    };
    if declared.is_none() && state.stream_verified {
        // The full stream was already counted: nothing beyond the actual
        // record count can be scanned.
        want = want.min(state.count);
    }
    let need_scan = match declared {
        Some(_) => state.records.len() < want && state.cursor.is_some() && !state.stream_verified,
        None => !state.stream_verified || state.records.len() < want,
    };
    let mut total = state.count;
    if need_scan {
        let (start, mut processed) = match declared {
            Some(_) => (
                state.cursor.unwrap_or(v_off),
                state.records.len(),
            ),
            None => (v_off, 0usize),
        };
        let mut scanner = Scanner::open(path, start, region_end, limits.buffer_bytes)
            .map_err(|e| io_fail(path, e))?;
        let mut hit_end = false;
        loop {
            if let Some(d) = declared {
                if processed >= want {
                    state.cursor = Some(scanner.position());
                    break;
                }
                if processed >= d {
                    state.cursor = None;
                    state.stream_verified = true;
                    break;
                }
            }
            let chunk = match scanner.header() {
                HeaderResult::Chunk(chunk) => chunk,
                HeaderResult::End => {
                    hit_end = true;
                    break;
                }
                HeaderResult::Trailing(n) => {
                    state.warnings.push(
                        format!("all.spawn: trailing {n} bytes do not form a chunk header"),
                        limits,
                    );
                    hit_end = true;
                    break;
                }
                HeaderResult::Truncated { id, size, avail } => {
                    state.warnings.push(
                        format!(
                            "all.spawn: chunk 0x{id:X} declares {size} bytes, only {avail} available"
                        ),
                        limits,
                    );
                    hit_end = true;
                    break;
                }
                HeaderResult::Io(error) => return Err(io_fail(path, error)),
            };
            budget.tick(limits, cancel)?;
            if processed >= limits.max_records {
                return Err(parse_fail(
                    path,
                    format!("record limit {} exceeded", limits.max_records),
                ));
            }
            if chunk.compressed {
                return Err(parse_fail(
                    path,
                    format!("spawn graph vertex chunk {} is compressed", chunk.id),
                ));
            }
            let parse_this = processed >= state.records.len() && processed < want;
            if parse_this {
                let head = parse_vertex_stream(
                    &mut scanner,
                    chunk.id,
                    chunk.size,
                    limits,
                    path,
                )?;
                state.records.push(head);
            } else {
                scanner.skip(chunk.size).map_err(|e| io_fail(path, e))?;
            }
            processed += 1;
        }
        match declared {
            Some(d) => {
                if hit_end && processed < d {
                    state.warnings.push(
                        format!(
                            "all.spawn: declared {d} records, vertex stream holds {processed}"
                        ),
                        limits,
                    );
                    total = processed;
                    state.cursor = None;
                    state.stream_verified = true;
                } else {
                    total = d;
                    if hit_end || processed >= d {
                        state.cursor = None;
                        state.stream_verified = true;
                    }
                }
            }
            None => {
                total = processed;
                state.cursor = None;
                state.stream_verified = true;
            }
        }
    }
    state.count = total;
    let listed = listed_count(total, limit, limits).min(state.records.len());
    let extra = truncation_warning(total, limit, limits);
    let warnings = state.warnings.output(extra, limits);
    let out_records = state.records[..listed].to_vec();
    let result = SpawnList {
        source_root: selected.gamedata_root.clone(),
        source: path.clone(),
        format: SpawnFormat::All,
        count: total,
        listed,
        warnings,
        records: out_records,
    };
    *slot = Some(CachedPackage { key, state });
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static SEQ: AtomicU64 = AtomicU64::new(0);

    struct TempRoot {
        path: PathBuf,
    }

    impl TempRoot {
        fn new(tag: &str) -> Self {
            let id = SEQ.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "gwe-spawn-read-{tag}-{}-{id}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(path.join("gamedata").join("levels")).expect("mkdir");
            Self { path }
        }

        fn path(&self) -> &Path {
            &self.path
        }
    }

    impl Drop for TempRoot {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }

    fn packet(section: &str, name: &str, id: u16) -> Vec<u8> {
        let mut p = Vec::new();
        p.extend_from_slice(&1u16.to_le_bytes());
        for text in [section, name] {
            p.extend_from_slice(text.as_bytes());
            p.push(0);
        }
        p.push(0);
        p.push(0);
        for _ in 0..6 {
            p.extend_from_slice(&0f32.to_le_bytes());
        }
        p.extend_from_slice(&0u16.to_le_bytes());
        p.extend_from_slice(&id.to_le_bytes());
        p.extend_from_slice(&0xFFFFu16.to_le_bytes());
        p.extend_from_slice(&0xFFFFu16.to_le_bytes());
        p.extend_from_slice(&0u16.to_le_bytes());
        p
    }

    fn write_level(root: &Path, level: &str, packets: &[Vec<u8>]) -> PathBuf {
        let mut data = Vec::new();
        for (index, payload) in packets.iter().enumerate() {
            data.extend_from_slice(&(index as u32).to_le_bytes());
            data.extend_from_slice(&(payload.len() as u32).to_le_bytes());
            data.extend_from_slice(payload);
        }
        let dir = root.join("gamedata").join("levels").join(level);
        std::fs::create_dir_all(&dir).expect("mkdir level");
        let path = dir.join("level.spawn");
        std::fs::write(&path, data).expect("write level.spawn");
        path
    }

    fn chunk(id: u32, payload: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(&id.to_le_bytes());
        out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        out.extend_from_slice(payload);
        out
    }

    fn write_all_with(root: &Path, packets: &[Vec<u8>], declared: Option<u32>) -> PathBuf {
        let mut header = vec![0u8; 44];
        header[0..4].copy_from_slice(&10u32.to_le_bytes());
        header[36..40].copy_from_slice(&(packets.len() as u32).to_le_bytes());
        let mut vertices = Vec::new();
        for (index, payload) in packets.iter().enumerate() {
            let mut inner = Vec::new();
            inner.extend_from_slice(&chunk(0, &(index as u16).to_le_bytes()));
            let mut wrapper = Vec::new();
            let mut packet_chunk = Vec::new();
            packet_chunk.extend_from_slice(&(payload.len() as u16).to_le_bytes());
            packet_chunk.extend_from_slice(payload);
            wrapper.extend_from_slice(&chunk(0, &packet_chunk));
            inner.extend_from_slice(&chunk(1, &wrapper));
            vertices.extend_from_slice(&chunk(index as u32, &inner));
        }
        let mut graph = Vec::new();
        if let Some(count) = declared {
            graph.extend_from_slice(&chunk(0, &count.to_le_bytes()));
        }
        graph.extend_from_slice(&chunk(1, &vertices));
        let mut data = Vec::new();
        data.extend_from_slice(&chunk(0, &header));
        data.extend_from_slice(&chunk(1, &graph));
        let dir = root.join("gamedata").join("spawns");
        std::fs::create_dir_all(&dir).expect("mkdir spawns");
        let path = dir.join("all.spawn");
        std::fs::write(&path, data).expect("write all.spawn");
        path
    }

    fn write_all(root: &Path, packets: &[Vec<u8>]) -> PathBuf {
        write_all_with(root, packets, Some(packets.len() as u32))
    }

    fn limits() -> SpawnLimits {
        SpawnLimits {
            max_scan_time: Duration::from_secs(30),
            ..SpawnLimits::default()
        }
    }

    fn list(
        root: &Path,
        request: &SpawnRequest,
        limit: Option<usize>,
    ) -> Result<SpawnList, SpawnReadError> {
        SpawnReader::new().list(root, request, limit, &limits(), &mut |_| false)
    }

    #[test]
    fn level_limit_boundaries_and_root_forms() {
        let root = TempRoot::new("level-limits");
        let packets = vec![
            packet("sec_a", "a", 1),
            packet("sec_b", "b", 2),
            packet("sec_c", "c", 3),
        ];
        write_level(root.path(), "lvl", &packets);
        let level = SpawnRequest::Level("lvl".to_owned());

        let full = list(root.path(), &level, None).expect("full list");
        assert_eq!(full.count, 3);
        assert_eq!(full.listed, 3);
        assert_eq!(full.records.len(), 3);
        assert_eq!(full.format, SpawnFormat::Level);
        assert_eq!(
            full.records.iter().map(|r| r.section.as_str()).collect::<Vec<_>>(),
            vec!["sec_a", "sec_b", "sec_c"]
        );

        // Exactly the limit, limit + 1 and limit smaller than the file.
        let exact = list(root.path(), &level, Some(3)).expect("limit = count");
        assert_eq!((exact.count, exact.listed), (3, 3));
        let over = list(root.path(), &level, Some(4)).expect("limit = count + 1");
        assert_eq!((over.count, over.listed), (3, 3));
        let one = list(root.path(), &level, Some(1)).expect("limit = 1");
        assert_eq!((one.count, one.listed), (3, 1));
        assert_eq!(one.records[0].section, "sec_a");

        // The game root and the `gamedata` directory itself resolve to the
        // same source: no doubled `gamedata` segment.
        let via_gamedata = list(&root.path().join("gamedata"), &level, Some(2))
            .expect("gamedata root");
        assert_eq!(via_gamedata.source, one.source);
        assert_eq!(via_gamedata.source_root, one.source_root);
        assert_eq!(
            via_gamedata.source_root,
            root.path().join("gamedata"),
            "resolved gamedata root"
        );
        let source = via_gamedata.source.to_string_lossy().replace('\\', "/");
        assert!(
            !source.contains("gamedata/gamedata"),
            "doubled gamedata segment in {source}"
        );
    }

    #[test]
    fn all_spawn_ranges_cache_and_limit_boundaries() {
        let root = TempRoot::new("all-limits");
        let packets = vec![
            packet("sec_0", "n0", 10),
            packet("sec_1", "n1", 11),
            packet("sec_2", "n2", 12),
            packet("sec_3", "n3", 13),
        ];
        write_all(root.path(), &packets);
        let all = SpawnRequest::All;

        let full = list(root.path(), &all, None).expect("full all.spawn");
        assert_eq!((full.count, full.listed), (4, 4));
        assert_eq!(full.format, SpawnFormat::All);
        assert_eq!(full.records[2].section, "sec_2");
        assert_eq!(full.records[2].spawn_id, 2);
        assert_eq!(full.records[2].id, 12);
        assert_eq!(full.warnings, Vec::<String>::new());

        let exact = list(root.path(), &all, Some(4)).expect("limit = count");
        assert_eq!((exact.count, exact.listed), (4, 4));
        let over = list(root.path(), &all, Some(5)).expect("limit = count + 1");
        assert_eq!((over.count, over.listed), (4, 4));

        // A cached package is extended to the larger range in order.
        let reader = SpawnReader::new();
        let limits = limits();
        let first = reader
            .list(root.path(), &all, Some(2), &limits, &mut |_| false)
            .expect("limit 2");
        assert_eq!((first.count, first.listed), (4, 2));
        assert_eq!(first.records.len(), 2);
        let same = reader
            .list(root.path(), &all, Some(2), &limits, &mut |_| false)
            .expect("cached limit 2");
        assert_eq!(same.records, first.records);
        let extended = reader
            .list(root.path(), &all, None, &limits, &mut |_| false)
            .expect("extended to all");
        assert_eq!((extended.count, extended.listed), (4, 4));
        assert_eq!(
            extended
                .records
                .iter()
                .map(|r| r.section.as_str())
                .collect::<Vec<_>>(),
            vec!["sec_0", "sec_1", "sec_2", "sec_3"]
        );
        assert_eq!(extended.records[3].name, "n3");
    }

    #[test]
    fn all_spawn_without_declared_count_scans_the_stream_once() {
        let root = TempRoot::new("all-nodecl");
        let packets = vec![
            packet("sec_0", "n0", 1),
            packet("sec_1", "n1", 2),
            packet("sec_2", "n2", 3),
        ];
        write_all_with(root.path(), &packets, None);
        let reader = SpawnReader::new();
        let limits = limits();
        let one = reader
            .list(root.path(), &SpawnRequest::All, Some(1), &limits, &mut |_| false)
            .expect("limit 1");
        assert_eq!((one.count, one.listed), (3, 1));
        let full = reader
            .list(root.path(), &SpawnRequest::All, None, &limits, &mut |_| false)
            .expect("full after limit 1");
        assert_eq!((full.count, full.listed), (3, 3));
        assert_eq!(full.records[2].section, "sec_2");
    }

    #[test]
    fn declared_count_mismatch_is_warned_and_adjusted() {
        let root = TempRoot::new("all-mismatch");
        let packets = vec![packet("sec_a", "a", 1), packet("sec_b", "b", 2)];
        write_all_with(root.path(), &packets, Some(5));
        let full = list(root.path(), &SpawnRequest::All, None).expect("mismatch list");
        assert_eq!((full.count, full.listed), (2, 2));
        assert!(
            full.warnings
                .iter()
                .any(|w| w.contains("declared 5 records")),
            "warnings: {:?}",
            full.warnings
        );
    }

    #[test]
    fn huge_string_and_oversized_file_are_refused_before_allocation() {
        let root = TempRoot::new("huge-string");
        let long_section = "s".repeat(10_000);
        write_level(root.path(), "lvl", &[packet(&long_section, "n", 1)]);
        let request = SpawnRequest::Level("lvl".to_owned());
        let error = list(root.path(), &request, None).expect_err("huge string must fail");
        match error {
            SpawnReadError::CannotParse { reason, .. } => {
                assert!(reason.contains("exceeds 512 bytes"), "reason: {reason}");
            }
            other => panic!("unexpected error: {other:?}"),
        }

        // The file size cap is checked from metadata before any read.
        let tiny = SpawnLimits {
            max_file_bytes: 8,
            ..limits()
        };
        let error = SpawnReader::new()
            .list(root.path(), &request, None, &tiny, &mut |_| false)
            .expect_err("oversized file must fail");
        match error {
            SpawnReadError::CannotRead { reason, .. } => {
                assert!(reason.contains("limit is 8 bytes"), "reason: {reason}");
            }
            other => panic!("unexpected error: {other:?}"),
        }
    }

    #[test]
    fn record_limit_is_enforced_on_a_huge_record_table() {
        let root = TempRoot::new("huge-records");
        let packets: Vec<Vec<u8>> = (0..5).map(|i| packet("sec", &format!("n{i}"), i)).collect();
        write_level(root.path(), "lvl", &packets);
        let request = SpawnRequest::Level("lvl".to_owned());
        let small = SpawnLimits {
            max_records: 4,
            ..limits()
        };
        let error = SpawnReader::new()
            .list(root.path(), &request, Some(1), &small, &mut |_| false)
            .expect_err("record cap must fail");
        match error {
            SpawnReadError::CannotParse { reason, .. } => {
                assert!(reason.contains("record limit 4 exceeded"), "reason: {reason}");
            }
            other => panic!("unexpected error: {other:?}"),
        }
        // The production cap accepts the real all.spawn record count.
        assert!(MAX_SPAWN_RECORDS >= 22_081);
        assert!(MAX_SPAWN_LISTED <= MAX_SPAWN_RECORDS);
    }

    #[test]
    fn listed_range_is_truncated_with_a_warning() {
        let root = TempRoot::new("listed-cap");
        let packets: Vec<Vec<u8>> = (0..4).map(|i| packet("sec", &format!("n{i}"), i)).collect();
        write_all(root.path(), &packets);
        let small = SpawnLimits {
            max_listed: 2,
            ..limits()
        };
        let result = SpawnReader::new()
            .list(root.path(), &SpawnRequest::All, None, &small, &mut |_| false)
            .expect("truncated list");
        assert_eq!((result.count, result.listed), (4, 2));
        assert_eq!(result.records.len(), 2);
        assert!(
            result
                .warnings
                .iter()
                .any(|w| w.contains("listed truncated to 2 of 4")),
            "warnings: {:?}",
            result.warnings
        );
    }

    #[test]
    fn warnings_are_bounded_by_count_and_bytes() {
        let root = TempRoot::new("warnings");
        // 20 compressed chunks: each skipped record produces one warning.
        let mut data = Vec::new();
        let payload = packet("sec", "n", 1);
        for index in 0..20u32 {
            data.extend_from_slice(&(0x8000_0000 | index).to_le_bytes());
            data.extend_from_slice(&(payload.len() as u32).to_le_bytes());
            data.extend_from_slice(&payload);
        }
        let dir = root.path().join("gamedata").join("levels").join("lvl");
        std::fs::create_dir_all(&dir).expect("mkdir");
        std::fs::write(dir.join("level.spawn"), data).expect("write");
        let small = SpawnLimits {
            max_warnings: 3,
            max_warning_bytes: 160,
            ..limits()
        };
        let result = SpawnReader::new()
            .list(
                root.path(),
                &SpawnRequest::Level("lvl".to_owned()),
                None,
                &small,
                &mut |_| false,
            )
            .expect("bounded warnings");
        assert_eq!(result.count, 0, "compressed chunks are not records");
        assert!(result.warnings.len() <= 3, "warnings: {:?}", result.warnings);
        assert!(result.warnings.iter().all(|w| w.contains("skipped compressed")));
    }

    #[test]
    fn cancellation_budget_and_clear_drop_the_package() {
        let root = TempRoot::new("cancel");
        let packets: Vec<Vec<u8>> = (0..6)
            .map(|i| packet("sec", &format!("n{i}"), i))
            .collect();
        write_level(root.path(), "lvl", &packets);
        let request = SpawnRequest::Level("lvl".to_owned());

        // A pre-cancelled token refuses before any read.
        let token = CancelToken::new();
        token.cancel();
        let reader = SpawnReader::new();
        let error = reader
            .list(root.path(), &request, None, &limits(), &mut |_| token.is_cancelled())
            .expect_err("cancelled read");
        assert_eq!(error, SpawnReadError::Cancelled);
        assert!(reader.lock_cache().is_none());

        // Cancelling in the middle of the scan drops the partial package.
        let stepping = SpawnLimits {
            step_records: 1,
            ..limits()
        };
        let error = reader
            .list(root.path(), &request, Some(1), &stepping, &mut |scanned| scanned >= 2)
            .expect_err("cancelled mid-scan");
        assert_eq!(error, SpawnReadError::Cancelled);
        assert!(
            reader.lock_cache().is_none(),
            "the partial package must be freed on cancellation"
        );

        // An exhausted time budget refuses and frees the package too.
        let exhausted = SpawnLimits {
            step_records: 1,
            max_scan_time: Duration::ZERO,
            ..limits()
        };
        let error = reader
            .list(root.path(), &request, Some(1), &exhausted, &mut |_| false)
            .expect_err("budget exceeded");
        assert!(
            matches!(error, SpawnReadError::BudgetExceeded { .. }),
            "unexpected error: {error:?}"
        );
        assert!(reader.lock_cache().is_none());

        // The reader still works afterwards and `clear` frees a good package.
        let ok = reader
            .list(root.path(), &request, Some(2), &limits(), &mut |_| false)
            .expect("read after refusals");
        assert_eq!((ok.count, ok.listed), (6, 2));
        assert!(reader.lock_cache().is_some());
        reader.clear();
        assert!(reader.lock_cache().is_none());
    }

    #[test]
    fn invalid_levels_and_paths_are_refused() {
        let root = TempRoot::new("paths");
        let packets = vec![packet("sec_a", "a", 1), packet("sec_b", "b", 2)];
        let level_path = write_level(root.path(), "lvl", &packets);
        write_all(root.path(), &packets);

        // Invalid level names (traversal, separators, control characters).
        for bad in ["../lvl", "a/b", "a\\b", "..", ".", ""] {
            let error = list(root.path(), &SpawnRequest::Level(bad.to_owned()), None)
                .expect_err("bad level name");
            assert!(
                matches!(error, SpawnReadError::InvalidRequest(_)),
                "level {bad:?}: {error:?}"
            );
        }

        // Explicit paths may not escape or contain `..`.
        let error = list(
            root.path(),
            &SpawnRequest::Path("../outside.spawn".to_owned()),
            None,
        )
        .expect_err("dot-dot path");
        assert!(matches!(error, SpawnReadError::InvalidRequest(_)));

        let outside = std::env::temp_dir().join(format!(
            "gwe-spawn-outside-{}-{}.spawn",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::write(&outside, b"not a spawn").expect("write outside");
        let error = list(
            root.path(),
            &SpawnRequest::Path(outside.display().to_string()),
            None,
        )
        .expect_err("outside path");
        let _ = std::fs::remove_file(&outside);
        match error {
            SpawnReadError::CannotRead { reason, .. } => {
                assert!(reason.contains("outside the gamedata root"), "reason: {reason}");
            }
            other => panic!("unexpected error: {other:?}"),
        }

        // Explicit relative and absolute paths inside the root are accepted.
        let relative = list(
            root.path(),
            &SpawnRequest::Path("levels/lvl/level.spawn".to_owned()),
            None,
        )
        .expect("relative path");
        assert_eq!(relative.records.len(), 2);
        let absolute = list(
            &root.path().join("gamedata"),
            &SpawnRequest::Path(
                level_path
                    .display()
                    .to_string()
                    .replace('\\', "/"),
            ),
            None,
        )
        .expect("absolute path");
        assert_eq!(absolute.count, 2);
        assert_eq!(absolute.format, SpawnFormat::Level);

        // A missing file is reported as `cannot read`.
        let error = list(root.path(), &SpawnRequest::Level("missing".to_owned()), None)
            .expect_err("missing level");
        assert!(error.to_string().starts_with("cannot read"), "{error}");
    }

    #[test]
    fn changed_file_generation_replaces_the_package() {
        let root = TempRoot::new("generation");
        let reader = SpawnReader::new();
        let limits = limits();
        let request = SpawnRequest::Level("lvl".to_owned());
        write_level(
            root.path(),
            "lvl",
            &[
                packet("sec_a", "a", 1),
                packet("sec_b", "b", 2),
                packet("sec_c", "c", 3),
            ],
        );
        let first = reader
            .list(root.path(), &request, Some(1), &limits, &mut |_| false)
            .expect("first generation");
        assert_eq!(first.count, 3);
        // A cached repeat of the same generation is served from the package.
        let repeat = reader
            .list(root.path(), &request, None, &limits, &mut |_| false)
            .expect("same generation full");
        assert_eq!((repeat.count, repeat.listed), (3, 3));

        // A new file (different length) drops the old package.
        write_level(
            root.path(),
            "lvl",
            &[
                packet("other_one", "x1", 7),
                packet("other_two", "x2", 8),
            ],
        );
        let second = reader
            .list(root.path(), &request, None, &limits, &mut |_| false)
            .expect("second generation");
        assert_eq!((second.count, second.listed), (2, 2));
        assert_eq!(second.records[0].section, "other_one");
        assert_eq!(second.records[1].section, "other_two");
    }

    #[test]
    fn large_file_small_range_cost() {
        // Real `all.spawn` (109 MB, 22 081 records): compare the full load +
        // parse of the old reader with a `limit = 1` range read.
        let real = Path::new(r"D:\Games\GlobalWarRust\gamedata\spawns\all.spawn");
        if real.is_file() {
            let root = Path::new(r"D:\Games\GlobalWarRust");
            let t0 = Instant::now();
            let baseline =
                gwe_alife::spawn::SpawnFile::load_all_spawn_file(real).expect("baseline all.spawn");
            let before = t0.elapsed();
            let limits = limits();
            let reader = SpawnReader::new();
            let t1 = Instant::now();
            let first = reader
                .list(root, &SpawnRequest::All, Some(1), &limits, &mut |_| false)
                .expect("range all.spawn");
            let after_first = t1.elapsed();
            let t2 = Instant::now();
            let second = reader
                .list(root, &SpawnRequest::All, Some(1), &limits, &mut |_| false)
                .expect("cached range all.spawn");
            let after_cached = t2.elapsed();
            assert_eq!(first.count, baseline.objects.len());
            assert_eq!(second.count, baseline.objects.len());
            assert_eq!(first.records[0].section, baseline.objects[0].section);
            assert_eq!(first.records[0].name, baseline.objects[0].name);
            eprintln!(
                "spawn_read all.spawn: {} records, {} bytes; before full load+parse {:.3} ms; after limit=1 first {:.3} ms; cached {:.3} ms",
                baseline.objects.len(),
                std::fs::metadata(real).map(|m| m.len()).unwrap_or(0),
                before.as_secs_f64() * 1000.0,
                after_first.as_secs_f64() * 1000.0,
                after_cached.as_secs_f64() * 1000.0
            );
        }

        // Large synthetic `level.spawn` (50 000 records): the old reader read
        // the whole file and parsed every record; the new one parses only the
        // requested range through a fixed buffer.
        let root = TempRoot::new("measure");
        let packets: Vec<Vec<u8>> = (0..50_000)
            .map(|i| packet(&format!("sec_{}", i % 97), &format!("n{i}"), (i % 60_000) as u16))
            .collect();
        let path = write_level(root.path(), "big", &packets);
        let t0 = Instant::now();
        let bytes = std::fs::read(&path).expect("read level.spawn");
        let baseline =
            gwe_alife::spawn::SpawnFile::parse_level_spawn(&bytes).expect("baseline level.spawn");
        let before = t0.elapsed();
        let limits = limits();
        let reader = SpawnReader::new();
        let request = SpawnRequest::Level("big".to_owned());
        let t1 = Instant::now();
        let first = reader
            .list(root.path(), &request, Some(1), &limits, &mut |_| false)
            .expect("range level.spawn");
        let after_first = t1.elapsed();
        let t2 = Instant::now();
        let second = reader
            .list(root.path(), &request, Some(1), &limits, &mut |_| false)
            .expect("cached range level.spawn");
        let after_cached = t2.elapsed();
        assert_eq!(first.count, baseline.objects.len());
        assert_eq!(second.count, baseline.objects.len());
        assert_eq!(first.records.len(), 1);
        assert_eq!(first.records[0].section, baseline.objects[0].section);
        eprintln!(
            "spawn_read level.spawn: {} records, {} bytes; before read+parse all {:.3} ms; after limit=1 first {:.3} ms; cached {:.3} ms",
            baseline.objects.len(),
            bytes.len(),
            before.as_secs_f64() * 1000.0,
            after_first.as_secs_f64() * 1000.0,
            after_cached.as_secs_f64() * 1000.0
        );
    }
}
