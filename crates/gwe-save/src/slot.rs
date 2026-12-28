//! Slot directory: `saves/<slot>.gwesave` files with validated slot names,
//! atomic writes and metadata listing.
//!
//! # Layout
//!
//! Slot files live in one directory (given to [`SlotManager::new`]; the
//! application normally passes `<root>/appdata/saves/client`, see
//! [`SlotManager::for_appdata_kind`]) and are named `<slot>.gwesave`
//! ([`SLOT_EXTENSION`]). A slot name is 1..=[`MAX_SLOT_NAME_BYTES`] ASCII
//! characters from `a-z`, `A-Z`, `0-9`, `_` and `-`; path separators, dots,
//! whitespace, control characters and Windows reserved device names (`CON`,
//! `NUL`, `COM1`, ...) are rejected, so a slot name can never escape the
//! directory.
//!
//! # Namespaces (plan 67 Q1)
//!
//! Application (client) saves and dedicated server saves no longer share
//! slot names:
//!
//! * the **client** namespace writes `<root>/appdata/saves/client/<slot>.gwesave`
//!   ([`SlotKind::Client`]); old application saves still in the legacy shared
//!   directory `<root>/appdata/saves/<slot>.gwesave` are read as a fallback;
//! * the **server** namespace keeps `<root>/appdata/saves/<slot>.gwesave`
//!   ([`SlotKind::Server`], 44E / 66A saves and tools keep working) and
//!   refuses or hides files of the other kind.
//!
//! The kind of a legacy shared file is derived from its sections
//! ([`classify_save`]): a dedicated save always carries `Meta` + `Players` +
//! `Intents`, an application save always carries `Inventory`/`Actor`/
//! `Weather/Time` (and `Player`/`World/Sim`). A kind-scoped manager never
//! overwrites, loads or deletes a file of the other kind: the error names the
//! foreign kind instead of reporting a fingerprint mismatch.
//!
//! # Existing-file verification (plan 70 S1)
//!
//! Before a kind-scoped manager replaces or removes an existing file, the
//! file is read and classified ([`probe_file`]). An existing file whose kind
//! cannot be established — the read failed because the file is busy or
//! unreadable ([`FileUncertainty::Busy`]), the container is corrupt
//! ([`FileUncertainty::Corrupt`]), the sections identify no kind
//! ([`FileUncertainty::AmbiguousFormat`]) or the path is not a regular file
//! ([`FileUncertainty::NotAFile`]) — is never replaced or removed
//! ([`SlotError::UnknownKind`]). Only `ErrorKind::NotFound` means "absent".
//! The verification runs before the temporary file is created and again
//! right before the rename that publishes it, so a retry after an error and a
//! file changed between the first check and the publish are both re-checked.
//!
//! # Atomic write
//!
//! [`SlotManager::save`] encodes the [`SaveFile`] first (an encode error
//! leaves the directory untouched), then writes the bytes to a temporary
//! `.part` file in the same directory, `fsync`s it and renames it over the
//! target. On Windows the rename replaces an existing file; on any failure
//! before the rename the temporary file is removed and a previously existing
//! slot stays intact.
//!
//! Plan 94 S3: the temporary file is created **exclusively**
//! (`create_temp_file`): an existing file that happens to carry a candidate
//! `.part` name (a leftover of an earlier process, another writer's file) is
//! never opened, truncated or removed — the next candidate name is tried
//! instead (up to `TEMP_NAME_ATTEMPTS`). Only the temporary file this call
//! created is ever deleted. On Unix the directory entry is `fsync`ed after the
//! rename and a failure of that step is reported as
//! [`SlotError::PublishedUnconfirmed`] — the replacement is visible but its
//! durability is unconfirmed — instead of being ignored.
//!
//! [`write_file_atomic`] exposes the same replacement primitive for raw
//! snapshots that are not slot files (for example the headless `--save`
//! snapshot).
//!
//! # Bounded reads (plan 94B F3)
//!
//! Every slot read goes through `read_file_limited`: the file length is
//! checked from the open handle's metadata **before** any buffer is reserved,
//! a buffer of the known size (plus one probe byte) is reserved with
//! `try_reserve`, and at most [`MAX_FILE_BYTES`] bytes are read — one byte
//! more is an immediate refusal, so a file that grew between the check and the
//! read can never be read past the limit.
//!
//! # Deletion source (plan 70 S2)
//!
//! [`SlotManager::delete`] removes only the file of the manager's own
//! namespace. An inherited save in the legacy shared directory is reported
//! as [`SlotError::LegacyOnly`] instead of being removed implicitly, so a
//! repeated delete never silently falls back to the old shared file; use
//! [`SlotManager::delete_source`] with [`SlotSource::Legacy`] to remove it
//! explicitly.
//!
//! # Listing
//!
//! [`SlotManager::list`] scans the directory for `*.gwesave` files and parses
//! each header, returning [`SlotInfo`] sorted by slot name. A corrupt or
//! truncated slot is still listed, with `metadata = None` and a readable
//! `error` (it never makes the whole listing fail). Temporary `.part` files
//! are ignored.

use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use crate::container::{SaveFile, SaveMetadata, MAX_FILE_BYTES};
use crate::error::SaveError;

/// Extension of a slot file (`<slot>.gwesave`).
pub const SLOT_EXTENSION: &str = "gwesave";
/// Maximum byte length of a slot name.
pub const MAX_SLOT_NAME_BYTES: usize = 64;
/// Directory name used under `<root>/appdata` ([`SlotManager::for_appdata`]).
pub const SAVES_DIR_NAME: &str = "saves";
/// Subdirectory of `<root>/appdata/saves` written by the client namespace
/// ([`SlotKind::Client`], [`SlotManager::for_appdata_kind`]).
pub const CLIENT_SAVES_DIR_NAME: &str = "client";

/// Kind of save stored in a slot namespace (plan 67 Q1).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SlotKind {
    /// Application / client save: `<root>/appdata/saves/client/<slot>.gwesave`.
    Client,
    /// Dedicated server save: `<root>/appdata/saves/<slot>.gwesave` (44E).
    Server,
}

impl SlotKind {
    /// Human-readable kind used in error messages.
    pub fn label(self) -> &'static str {
        match self {
            SlotKind::Client => "application",
            SlotKind::Server => "dedicated server",
        }
    }
}

/// Derives the kind of a parsed `GWESAVE` container from its sections
/// (plan 67 Q1), or `None` when the sections do not identify one kind.
///
/// Dedicated server saves (44E) always carry `Meta`, `Players` and `Intents`;
/// application saves (44A+) always carry `Inventory`/`Actor`/`Weather/Time`
/// (plus `Player`, `World/Sim` and `Lua` when applicable). `Items` and
/// `World` are not markers: both kinds write an `Items` section (with
/// different payloads) and the application section is `World/Sim`, not
/// `World`.
pub fn classify_save(file: &SaveFile) -> Option<SlotKind> {
    let has = |name: &str| file.section(name).is_some();
    let server = has("Meta") && has("Players") && has("Intents");
    let client = has("Inventory")
        || has("Actor")
        || has("World/Sim")
        || has("Weather/Time")
        || has("Player");
    match (server, client) {
        (true, false) => Some(SlotKind::Server),
        (false, true) => Some(SlotKind::Client),
        _ => None,
    }
}

/// Where a slot file lives (plan 70 S2).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum SlotSource {
    /// The manager's own namespace directory ([`SlotManager::dir`]).
    Own,
    /// The legacy shared `<root>/appdata/saves` directory read as a fallback
    /// by the client namespace.
    Legacy,
}

impl SlotSource {
    /// Short label used in row markers, logs and error messages.
    pub fn label(self) -> &'static str {
        match self {
            SlotSource::Own => "own",
            SlotSource::Legacy => "legacy",
        }
    }
}

/// One slot as resolved by the store (plan 70 S2): a single case-insensitive
/// key, the display name that preserves the letter case, and the source
/// directory the version lives in.
///
/// [`ResolvedSlot::key`] is the one key used by the view cache, the
/// previous-revision offer and the source-aware journal lookups;
/// [`ResolvedSlot::name`] is the spelling shown to the user and stored on
/// disk. Two files whose names differ only in letter case share a key, so
/// they are never confused on a case-insensitive file system.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolvedSlot {
    /// Canonical, case-insensitive slot key (ASCII lowercase).
    pub key: String,
    /// Display / on-disk name preserving the letter case.
    pub name: String,
    /// Source directory the resolved version lives in.
    pub source: SlotSource,
}

impl ResolvedSlot {
    /// Resolution of `name` in `source`.
    pub fn new(name: &str, source: SlotSource) -> Self {
        Self {
            key: name.to_ascii_lowercase(),
            name: name.to_owned(),
            source,
        }
    }

    /// Canonical key of a slot name (ASCII lowercase).
    pub fn key_of(slot: &str) -> String {
        slot.to_ascii_lowercase()
    }
}

/// Why an existing slot path cannot be attributed to one save kind
/// (plan 70 S1). Any of these blocks replacing or deleting the file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FileUncertainty {
    /// The path exists but could not be inspected or read: the file is busy
    /// (opened without shared read, a sharing violation) or access was
    /// denied.
    Busy {
        /// Error kind reported by the filesystem.
        kind: std::io::ErrorKind,
        /// OS error message.
        message: String,
    },
    /// The file was read but is not a valid `GWESAVE` container (corrupt,
    /// truncated or not a save at all).
    Corrupt {
        /// Parse error text.
        message: String,
    },
    /// The container parsed but its sections identify no known save kind.
    AmbiguousFormat,
    /// The path exists but is not a regular file (for example a directory).
    NotAFile,
}

/// Explicit outcome of inspecting one existing slot path (plan 70 S1).
#[derive(Clone, Debug, PartialEq, Eq)]
enum FileProbe {
    /// No file at the path: the filesystem reported `ErrorKind::NotFound`.
    Absent,
    /// The file was read and its sections identify this kind.
    Kind(SlotKind),
    /// The path exists but its kind cannot be established.
    Uncertain(FileUncertainty),
}

impl FileProbe {
    /// Classified kind, `None` when absent or uncertain.
    fn kind(&self) -> Option<SlotKind> {
        match self {
            FileProbe::Kind(kind) => Some(*kind),
            _ => None,
        }
    }
}

/// Why [`read_file_limited`] returned no bytes.
#[derive(Debug)]
enum ReadLimitError {
    /// The filesystem call failed.
    Io(std::io::Error),
    /// The file is longer than the byte limit; its bytes were not read.
    TooLarge {
        /// Length from the metadata or from the bounded read.
        len: u64,
        /// Allowed maximum in bytes.
        max: usize,
    },
    /// The buffer for the known size could not be reserved (out of memory).
    NoMemory {
        /// Bytes that could not be reserved.
        bytes: usize,
        /// Allocator message.
        message: String,
    },
}

impl ReadLimitError {
    /// Text used in listings and as [`FileUncertainty::Corrupt`] reason.
    fn message(&self) -> String {
        match self {
            ReadLimitError::Io(error) => error.to_string(),
            ReadLimitError::TooLarge { len, max } => SaveError::FileTooLarge {
                len: usize::try_from(*len).unwrap_or(usize::MAX),
                max: *max,
            }
            .to_string(),
            ReadLimitError::NoMemory { bytes, message } => {
                format!("cannot reserve {bytes} bytes for the save file: {message}")
            }
        }
    }

    /// Typed slot error for `path` (plan 94B F3): an oversized file is
    /// [`SaveError::FileTooLarge`], a failed reservation is an i/o error with
    /// [`std::io::ErrorKind::OutOfMemory`].
    fn into_slot_error(self, path: &Path) -> SlotError {
        match self {
            ReadLimitError::Io(error) => io_error(path, error),
            ReadLimitError::TooLarge { len, max } => SlotError::Save(SaveError::FileTooLarge {
                len: usize::try_from(len).unwrap_or(usize::MAX),
                max,
            }),
            ReadLimitError::NoMemory { message, .. } => SlotError::Io {
                path: path.display().to_string(),
                kind: std::io::ErrorKind::OutOfMemory,
                message,
            },
        }
    }
}

/// Reads `path` but never holds or reserves room for more than `max_bytes`
/// bytes of it (plan 94B F3, slot docs "Bounded reads").
///
/// * the length is checked from the open handle's metadata **before** any
///   buffer is reserved — an oversized file is refused unread;
/// * the buffer for the known size plus one probe byte is reserved with
///   `try_reserve`, so the bounded read below never grows it infallibly;
/// * at most `max_bytes + 1` bytes are read: one byte beyond the limit (a
///   file that grew after the metadata check) is a [`ReadLimitError::TooLarge`]
///   refusal.
fn read_file_limited(path: &Path, max_bytes: usize) -> Result<Vec<u8>, ReadLimitError> {
    read_file_checked(path, max_bytes, &|| false)
}

fn read_file_checked(
    path: &Path,
    max_bytes: usize,
    cancelled: &dyn Fn() -> bool,
) -> Result<Vec<u8>, ReadLimitError> {
    let file = fs::File::open(path).map_err(ReadLimitError::Io)?;
    let declared = file.metadata().map_err(ReadLimitError::Io)?.len();
    if declared > max_bytes as u64 {
        return Err(ReadLimitError::TooLarge {
            len: declared,
            max: max_bytes,
        });
    }
    read_stream_checked(file, declared, max_bytes, cancelled)
}

/// Applies the same size and growth limits to explicitly requested imports.
pub fn read_snapshot_file(path: &Path) -> Result<Vec<u8>, SlotError> {
    read_file_limited(path, MAX_FILE_BYTES).map_err(|e| e.into_slot_error(path))
}

/// Bounded read of an already opened and size-checked stream: `declared` is
/// the length the metadata promised, `max_bytes` the hard limit.
///
/// The buffer is reserved fallibly for the declared length plus one probe byte
/// and never grows infallibly; no more than `max_bytes + 1` bytes are read, so
/// a file that outgrew its metadata is refused as soon as it crosses the
/// limit.
#[cfg(test)]
fn read_stream_limited<R: Read>(
    reader: R,
    declared: u64,
    max_bytes: usize,
) -> Result<Vec<u8>, ReadLimitError> {
    read_stream_checked(reader, declared, max_bytes, &|| false)
}

fn read_stream_checked<R: Read>(
    reader: R,
    declared: u64,
    max_bytes: usize,
    cancelled: &dyn Fn() -> bool,
) -> Result<Vec<u8>, ReadLimitError> {
    /// Stack chunk used for the bounded read; no heap growth per read.
    const CHUNK: usize = 64 * 1024;
    let capacity = usize::try_from(declared)
        .unwrap_or(max_bytes)
        .min(max_bytes)
        .saturating_add(1);
    let check = || {
        if cancelled() {
            Err(ReadLimitError::Io(std::io::Error::other("load cancelled")))
        } else {
            Ok(())
        }
    };
    check()?;
    let mut bytes: Vec<u8> = Vec::new();
    bytes
        .try_reserve_exact(capacity)
        .map_err(|error| ReadLimitError::NoMemory {
            bytes: capacity,
            message: error.to_string(),
        })?;
    let mut reader = reader.take((max_bytes as u64).saturating_add(1));
    let mut chunk = [0u8; CHUNK];
    loop {
        check()?;
        let read = match reader.read(&mut chunk) {
            Ok(0) => break,
            Ok(read) => read,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(ReadLimitError::Io(error)),
        };
        let total = bytes.len() + read;
        if total > max_bytes {
            return Err(ReadLimitError::TooLarge {
                len: total as u64,
                max: max_bytes,
            });
        }
        if total > bytes.capacity() {
            let extra = total - bytes.capacity();
            bytes
                .try_reserve_exact(extra)
                .map_err(|error| ReadLimitError::NoMemory {
                    bytes: total,
                    message: error.to_string(),
                })?;
        }
        bytes.extend_from_slice(&chunk[..read]);
    }
    Ok(bytes)
}

/// Inspects `path` and keeps absence, a classified file and every failure
/// apart (plan 70 S1): only `ErrorKind::NotFound` means "absent", an existing
/// file is never collapsed into `None`.
fn probe_file(path: &Path) -> FileProbe {
    match fs::metadata(path) {
        Ok(meta) if !meta.is_file() => return FileProbe::Uncertain(FileUncertainty::NotAFile),
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return FileProbe::Absent,
        Err(error) => {
            return FileProbe::Uncertain(FileUncertainty::Busy {
                kind: error.kind(),
                message: error.to_string(),
            })
        }
    }
    let bytes = match read_file_limited(path, MAX_FILE_BYTES) {
        Ok(bytes) => bytes,
        // The file disappeared between the metadata lookup and the read.
        Err(ReadLimitError::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => {
            return FileProbe::Absent
        }
        Err(ReadLimitError::Io(error)) => {
            return FileProbe::Uncertain(FileUncertainty::Busy {
                kind: error.kind(),
                message: error.to_string(),
            })
        }
        // A file over the size limit or a failed reservation never proves a
        // kind: replacing or deleting it stays refused.
        Err(ReadLimitError::NoMemory { message, .. }) => {
            return FileProbe::Uncertain(FileUncertainty::Busy {
                kind: std::io::ErrorKind::OutOfMemory,
                message,
            })
        }
        Err(other @ ReadLimitError::TooLarge { .. }) => {
            return FileProbe::Uncertain(FileUncertainty::Corrupt {
                message: other.message(),
            })
        }
    };
    match SaveFile::parse(&bytes) {
        Ok(file) => match classify_save(&file) {
            Some(kind) => FileProbe::Kind(kind),
            None => FileProbe::Uncertain(FileUncertainty::AmbiguousFormat),
        },
        Err(error) => FileProbe::Uncertain(FileUncertainty::Corrupt {
            message: error.to_string(),
        }),
    }
}

fn foreign_kind(slot: &str, path: &Path, found: SlotKind, expected: SlotKind) -> SlotError {
    SlotError::ForeignKind {
        slot: slot.to_owned(),
        path: path.display().to_string(),
        found,
        expected,
    }
}

/// Refuses a probed file that is not provably of `expected` kind: another
/// kind is incompatible, anything else uncertain (plan 70 S1).
fn check_probe(
    slot: &str,
    path: &Path,
    probe: FileProbe,
    expected: SlotKind,
) -> Result<(), SlotError> {
    match probe {
        FileProbe::Absent => Ok(()),
        FileProbe::Kind(found) if found == expected => Ok(()),
        FileProbe::Kind(found) => Err(foreign_kind(slot, path, found, expected)),
        FileProbe::Uncertain(reason) => Err(SlotError::UnknownKind {
            slot: slot.to_owned(),
            path: path.display().to_string(),
            reason,
        }),
    }
}

/// Refuses a target file that a kind-scoped manager may not replace or
/// remove (plan 70 S1).
fn check_file_kind(slot: &str, path: &Path, expected: SlotKind) -> Result<(), SlotError> {
    check_probe(slot, path, probe_file(path), expected)
}

/// Bytes and their single parse result. A damaged primary remains available
/// for explicit recovery, but a valid foreign slot is rejected at the boundary.
pub struct CheckedSlotRead {
    /// Original bytes for journal verification.
    pub raw: Vec<u8>,
    /// Container, or the error that determines recovery eligibility.
    pub parsed: Result<SaveFile, SaveError>,
}

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Errors returned by [`SlotManager`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SlotError {
    /// The slot name is empty, too long, has disallowed characters or is a
    /// reserved device name.
    InvalidSlotName {
        /// Slot name as given.
        slot: String,
        /// Why it was rejected.
        reason: &'static str,
    },
    /// No slot file with that name exists.
    NotFound {
        /// Slot name.
        slot: String,
    },
    /// The slot file exists but is not a valid save.
    Save(SaveError),
    /// The slot file belongs to the other save kind (plan 67 Q1): an
    /// application save offered to the server namespace or a dedicated
    /// server save offered to the application namespace.
    ForeignKind {
        /// Slot name.
        slot: String,
        /// File that holds the foreign save.
        path: String,
        /// Kind found in the file.
        found: SlotKind,
        /// Kind the namespace expects.
        expected: SlotKind,
    },
    /// A filesystem operation failed.
    Io {
        /// Path involved (lossy display).
        path: String,
        /// Error kind.
        kind: std::io::ErrorKind,
        /// OS error message.
        message: String,
    },
    /// The file at the slot path exists, but its save kind cannot be
    /// established (plan 70 S1): the file is busy or unreadable, its
    /// container is corrupt, the sections identify no kind, or the path is
    /// not a regular file. Replacing or deleting it is refused.
    UnknownKind {
        /// Slot name.
        slot: String,
        /// Existing path that could not be classified.
        path: String,
        /// Why the kind could not be established.
        reason: FileUncertainty,
    },
    /// The slot exists only as an inherited save in the legacy shared
    /// directory; [`SlotManager::delete`] does not remove it without an
    /// explicit source choice ([`SlotManager::delete_source`], plan 70 S2).
    LegacyOnly {
        /// Slot name.
        slot: String,
        /// Path of the inherited file.
        path: String,
    },
    /// The slot name differs only in ASCII letter case from an existing slot
    /// file (plan 70 S2): on Windows the two spellings address one file and
    /// on a case-sensitive file system they would become two files that
    /// collide on Windows. Refused before anything is written.
    CaseCollision {
        /// Slot name as requested.
        slot: String,
        /// Existing slot file with another spelling.
        existing: String,
        /// Source directory of the existing file.
        source: SlotSource,
    },
    /// Plan 94 S3: the new file was renamed over the target (the replacement
    /// is visible on disk), but the parent directory could not be `fsync`ed
    /// afterwards (Unix), so the durability of the rename is unconfirmed.
    /// This is not a failed write: the rename is never repeated, and the
    /// previous contents are gone.
    PublishedUnconfirmed {
        /// Path of the replaced file.
        path: String,
        /// Error reported by opening or syncing the directory.
        message: String,
    },
}

impl std::fmt::Display for SlotError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SlotError::InvalidSlotName { slot, reason } => {
                write!(f, "invalid save slot name {slot:?}: {reason}")
            }
            SlotError::NotFound { slot } => write!(f, "save slot `{slot}` does not exist"),
            SlotError::Save(error) => write!(f, "slot: {error}"),
            SlotError::ForeignKind {
                slot,
                path,
                found,
                expected,
            } => write!(
                f,
                "slot '{slot}' at {path} holds a {} save, not a {} save (application and dedicated server saves use separate slot namespaces)",
                found.label(),
                expected.label()
            ),
            SlotError::Io {
                path,
                kind,
                message,
            } => write!(f, "i/o error ({kind:?}) at {path}: {message}"),
            SlotError::UnknownKind {
                slot,
                path,
                reason,
            } => match reason {
                FileUncertainty::Busy { kind, message } => write!(
                    f,
                    "slot '{slot}' at {path} is busy or unreadable ({kind:?}: {message}); its save kind cannot be verified, refusing to replace or delete it"
                ),
                FileUncertainty::Corrupt { message } => write!(
                    f,
                    "slot '{slot}' at {path} is corrupt ({message}); its save kind cannot be verified, refusing to replace or delete it"
                ),
                FileUncertainty::AmbiguousFormat => write!(
                    f,
                    "slot '{slot}' at {path} has an ambiguous format that identifies no save kind; refusing to replace or delete it"
                ),
                FileUncertainty::NotAFile => write!(
                    f,
                    "slot '{slot}' at {path} is not a regular file; refusing to replace or delete it"
                ),
            },
            SlotError::LegacyOnly { slot, path } => write!(
                f,
                "slot '{slot}' exists only as an inherited save at {path}; removing it requires an explicit source choice"
            ),
            SlotError::CaseCollision {
                slot,
                existing,
                source,
            } => write!(
                f,
                "slot '{slot}' collides with existing slot '{existing}' in the {} directory: the names differ only in letter case and are the same file on Windows; use the existing spelling or another slot name",
                source.label()
            ),
            SlotError::PublishedUnconfirmed { path, message } => write!(
                f,
                "the file at {path} was replaced, but the durability of the directory entry could not be confirmed ({message}); the replacement is not repeated",
            ),
        }
    }
}

impl std::error::Error for SlotError {}

impl From<SaveError> for SlotError {
    fn from(error: SaveError) -> Self {
        SlotError::Save(error)
    }
}

fn io_error(path: &Path, error: std::io::Error) -> SlotError {
    SlotError::Io {
        path: path.display().to_string(),
        kind: error.kind(),
        message: error.to_string(),
    }
}

/// Validates a slot name: 1..=[`MAX_SLOT_NAME_BYTES`] characters from
/// `a-z`, `A-Z`, `0-9`, `_` and `-`, and not a Windows reserved device name.
pub fn validate_slot_name(slot: &str) -> Result<(), SlotError> {
    let fail = |reason: &'static str| SlotError::InvalidSlotName {
        slot: slot.to_owned(),
        reason,
    };
    if slot.is_empty() {
        return Err(fail("name is empty"));
    }
    if slot.len() > MAX_SLOT_NAME_BYTES {
        return Err(fail("name is longer than 64 bytes"));
    }
    if let Some(bad) = slot
        .chars()
        .find(|c| !(c.is_ascii_alphanumeric() || *c == '_' || *c == '-'))
    {
        return Err(fail(match bad {
            '/' | '\\' => "path separators are not allowed",
            '.' => "dots are not allowed",
            _ => "only a-z, A-Z, 0-9, '_' and '-' are allowed",
        }));
    }
    if is_reserved_device_name(slot) {
        return Err(fail("reserved device name"));
    }
    Ok(())
}

fn is_reserved_device_name(slot: &str) -> bool {
    let upper = slot.to_ascii_uppercase();
    if matches!(upper.as_str(), "CON" | "PRN" | "AUX" | "NUL") {
        return true;
    }
    let bytes = upper.as_bytes();
    if bytes.len() == 4 && (upper.starts_with("COM") || upper.starts_with("LPT")) {
        return bytes[3].is_ascii_digit() && bytes[3] != b'0';
    }
    false
}

/// File name of `slot`: `<slot>.gwesave`.
pub fn slot_file_name(slot: &str) -> Result<String, SlotError> {
    validate_slot_name(slot)?;
    Ok(format!("{slot}.{SLOT_EXTENSION}"))
}

/// A validated, named copy of the preceding generation. Never substituted
/// by an ordinary read. The caller must report/confirm the rollback.
#[derive(Debug)]
pub struct PreviousGeneration {
    /// Physical origin, including the preserved spelling of the extension.
    pub path: PathBuf,
    /// Full container bytes, including any optional sections.
    pub bytes: Vec<u8>,
    /// Metadata of the preceding generation.
    pub metadata: SaveMetadata,
}

fn previous_path(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(".previous");
    name.into()
}

fn checked_generation(
    path: &Path,
    slot: &str,
    expected: SlotKind,
) -> Result<Option<PreviousGeneration>, SlotError> {
    Ok(checked_generation_limited(path, slot, expected, MAX_FILE_BYTES, &|| false)?
        .map(|(bytes, file)| PreviousGeneration {
            path: path.to_owned(), bytes, metadata: file.metadata,
        }))
}

fn checked_generation_limited(
    path: &Path,
    slot: &str,
    expected: SlotKind,
    max_bytes: usize,
    cancelled: &dyn Fn() -> bool,
) -> Result<Option<(Vec<u8>, SaveFile)>, SlotError> {
    let unknown = |reason| SlotError::UnknownKind {
        slot: slot.to_owned(),
        path: path.display().to_string(),
        reason,
    };
    match fs::symlink_metadata(path) {
        Ok(meta) if !meta.is_file() => return Err(unknown(FileUncertainty::NotAFile)),
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(io_error(path, e)),
    }
    let bytes = read_file_checked(path, max_bytes, cancelled).map_err(|e| match e {
        ReadLimitError::Io(e) => unknown(FileUncertainty::Busy {
            kind: e.kind(), message: e.to_string(),
        }),
        other => unknown(FileUncertainty::Corrupt { message: other.message() }),
    })?;
    let file = SaveFile::parse(&bytes)
        .map_err(|e| unknown(FileUncertainty::Corrupt { message: e.to_string() }))?;
    let found = classify_save(&file).ok_or_else(|| unknown(FileUncertainty::AmbiguousFormat))?;
    if found != expected {
        return Err(foreign_kind(slot, path, found, expected));
    }
    if !file.metadata.slot.eq_ignore_ascii_case(slot) {
        return Err(unknown(FileUncertainty::AmbiguousFormat));
    }
    Ok(Some((bytes, file)))
}

/// Entry of [`SlotManager::list`].
///
/// `metadata` is `Some` for a valid slot; a corrupt or truncated file is
/// still listed with `metadata = None` and the parse error in `error`.
#[derive(Clone, Debug, PartialEq)]
pub struct SlotInfo {
    /// Slot name (on-disk display name, letter case preserved).
    pub slot: String,
    /// Full path of the slot file.
    pub path: PathBuf,
    /// File size in bytes.
    pub size: u64,
    /// Parsed metadata, when the file is a valid save.
    pub metadata: Option<SaveMetadata>,
    /// Parse error, when the file is not a valid save.
    pub error: Option<String>,
    /// Source directory the file lives in (own namespace or legacy shared).
    pub source: SlotSource,
}

impl SlotInfo {
    /// `true` when the slot file parsed cleanly.
    pub fn is_valid(&self) -> bool {
        self.error.is_none()
    }
}

/// A container encoded for one slot: the immutable bytes plus everything a
/// write needs ([`SlotManager::encode_for_slot`]).
///
/// Encoding happens once; the bytes are then written as-is (synchronously by
/// [`SlotManager::write_encoded`] or asynchronously by
/// [`crate::io::SlotIo`]). The size / metadata of the resulting [`SlotInfo`]
/// come from these bytes, never from a second encode.
#[derive(Clone, Debug, PartialEq)]
pub struct EncodedSlot {
    /// Slot name the bytes are destined for.
    pub slot: String,
    /// Target file path (`<dir>/<slot>.gwesave`).
    pub path: PathBuf,
    /// Metadata actually encoded in [`Self::bytes`] (an empty `slot` was
    /// filled with [`Self::slot`]).
    pub metadata: SaveMetadata,
    /// The complete `GWESAVE\0` container bytes.
    pub bytes: Vec<u8>,
}

impl EncodedSlot {
    /// Encoded size in bytes.
    pub fn len(&self) -> usize {
        self.bytes.len()
    }

    /// `true` when the container is empty (never true for a valid encode).
    pub fn is_empty(&self) -> bool {
        self.bytes.is_empty()
    }
}

/// Slot files in one directory (optionally scoped to one save kind).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SlotManager {
    dir: PathBuf,
    /// Namespace kind when this manager belongs to one kind of save
    /// (plan 67 Q1); `None` for an untyped manager (`new`, `for_appdata`).
    kind: Option<SlotKind>,
    /// Legacy shared directory `<root>/appdata/saves` read as a fallback for
    /// old client saves (only set for the client namespace).
    legacy_dir: Option<PathBuf>,
}

impl SlotManager {
    /// Manager for the slot directory `dir` (created on the first save).
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self {
            dir: dir.into(),
            kind: None,
            legacy_dir: None,
        }
    }

    /// Manager for the shared (untyped) directory `<root>/appdata/saves`.
    ///
    /// Kept for tools, tests and the dedicated server's existing directory;
    /// new code that reads or writes one kind uses [`Self::for_appdata_kind`].
    pub fn for_appdata(root: impl AsRef<Path>) -> Self {
        Self::new(
            root.as_ref()
                .join("appdata")
                .join(SAVES_DIR_NAME),
        )
    }

    /// Manager of the `kind` slot namespace under `<root>/appdata/saves`
    /// (plan 67 Q1).
    ///
    /// * [`SlotKind::Client`] writes `<root>/appdata/saves/client`; existing
    ///   application saves in the legacy shared `<root>/appdata/saves` are
    ///   still listed, read and deleted, while dedicated server files there
    ///   are hidden and refused;
    /// * [`SlotKind::Server`] keeps `<root>/appdata/saves` (44E / 66A saves
    ///   and tooling) but hides, refuses and never overwrites application
    ///   saves.
    pub fn for_appdata_kind(root: impl AsRef<Path>, kind: SlotKind) -> Self {
        let saves = root.as_ref().join("appdata").join(SAVES_DIR_NAME);
        match kind {
            SlotKind::Client => Self {
                dir: saves.join(CLIENT_SAVES_DIR_NAME),
                kind: Some(SlotKind::Client),
                legacy_dir: Some(saves),
            },
            SlotKind::Server => Self {
                dir: saves,
                kind: Some(SlotKind::Server),
                legacy_dir: None,
            },
        }
    }

    /// Namespace kind of this manager (`None` for an untyped manager).
    pub fn kind(&self) -> Option<SlotKind> {
        self.kind
    }

    /// The slot directory (the namespace directory for a kind-scoped manager).
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Path of `slot`'s file in this manager's own directory (validates the
    /// slot name). Writes always go here, never into the legacy directory.
    pub fn path_for(&self, slot: &str) -> Result<PathBuf, SlotError> {
        Ok(self.dir.join(slot_file_name(slot)?))
    }

    /// Path of `slot` in the legacy shared directory, when this manager has
    /// one (client namespace only).
    fn legacy_path_for(&self, slot: &str) -> Result<Option<PathBuf>, SlotError> {
        match &self.legacy_dir {
            Some(dir) => Ok(Some(dir.join(slot_file_name(slot)?))),
            None => Ok(None),
        }
    }

    /// On-disk spelling of `slot` in `dir`: the regular file whose stem
    /// matches `slot` ASCII case-insensitively, preferring the exact spelling.
    /// `None` when no regular file matches; a missing directory has none.
    fn slot_file_in(
        &self,
        dir: &Path,
        slot: &str,
    ) -> Result<Option<(String, PathBuf)>, SlotError> {
        // Preserve the actual extension too. On a case-sensitive filesystem
        // reconstructing `Foo.gwesave` would lose a listed `Foo.GWESAVE`.
        Ok(slot_files_in(dir)?
            .into_iter()
            .filter(|(name, _)| name.eq_ignore_ascii_case(slot))
            .min_by_key(|(name, path)| {
                (name != slot, path.extension().and_then(|e| e.to_str()) != Some(SLOT_EXTENSION))
            }))
    }

    fn resolved_path(&self, resolved: &ResolvedSlot) -> Result<PathBuf, SlotError> {
        let dir = match resolved.source {
            SlotSource::Own => &self.dir,
            SlotSource::Legacy => self.legacy_dir.as_ref().ok_or_else(|| SlotError::NotFound {
                slot: resolved.name.clone(),
            })?,
        };
        let canonical = dir.join(slot_file_name(&resolved.name)?);
        if canonical.is_file() {
            return Ok(canonical);
        }
        Ok(self.slot_file_in(dir, &resolved.name)?
            .map_or(canonical, |(_, path)| path))
    }

    /// Resolution of `slot` against one explicitly chosen source: the
    /// case-insensitive on-disk spelling when the file exists there, otherwise
    /// the requested spelling.
    fn resolve_source(&self, slot: &str, source: SlotSource) -> ResolvedSlot {
        let dir = match source {
            SlotSource::Own => Some(&self.dir),
            SlotSource::Legacy => self.legacy_dir.as_ref(),
        };
        let name = dir
            .and_then(|dir| self.slot_file_in(dir, slot).ok().flatten())
            .map(|(name, _)| name)
            .unwrap_or_else(|| slot.to_owned());
        ResolvedSlot::new(&name, source)
    }

    /// Resolves `slot` to its single [`ResolvedSlot`] (plan 70 S2): the
    /// case-insensitive key, the display name found on disk and the source
    /// directory of the version.
    ///
    /// The own namespace is preferred over the legacy shared directory (that
    /// is the version a default load reads); a name that exists nowhere
    /// resolves to the requested spelling in the own namespace (the write
    /// target). An entry that is not a regular file still occupies the exact
    /// own name, so reads of it keep failing with the i/o error instead of
    /// falling through to another file.
    pub fn resolve(&self, slot: &str) -> Result<ResolvedSlot, SlotError> {
        validate_slot_name(slot)?;
        if let Some((name, _)) = self.slot_file_in(&self.dir, slot)? {
            return Ok(ResolvedSlot::new(&name, SlotSource::Own));
        }
        if fs::symlink_metadata(self.dir.join(slot_file_name(slot)?)).is_ok() {
            return Ok(ResolvedSlot::new(slot, SlotSource::Own));
        }
        if let Some(dir) = &self.legacy_dir {
            if let Some((name, _)) = self.slot_file_in(dir, slot)? {
                return Ok(ResolvedSlot::new(&name, SlotSource::Legacy));
            }
        }
        Ok(ResolvedSlot::new(slot, SlotSource::Own))
    }

    /// Creates the slot directory when it does not exist yet.
    pub fn ensure_dir(&self) -> Result<(), SlotError> {
        fs::create_dir_all(&self.dir).map_err(|error| io_error(&self.dir, error))
    }

    /// `true` when `slot` exists on disk in this namespace (a legacy shared
    /// file counts only when it is not of the other kind). The name is
    /// matched case-insensitively on disk (plan 70 S2).
    pub fn exists(&self, slot: &str) -> Result<bool, SlotError> {
        validate_slot_name(slot)?;
        let path = match self.slot_file_in(&self.dir, slot)? {
            Some((_, path)) => path,
            None => self.path_for(slot)?,
        };
        let own = probe_file(&path);
        if own != FileProbe::Absent {
            return Ok(match (self.kind, &own) {
                // A non-file entry is not a slot (it is still refused on
                // write / delete, plan 70 S1).
                (_, FileProbe::Uncertain(FileUncertainty::NotAFile)) => false,
                (Some(kind), FileProbe::Kind(found)) => *found == kind,
                // An existing file that cannot be classified is not hidden:
                // it occupies the slot name.
                (Some(_), _) => true,
                (None, _) => true,
            });
        }
        let legacy = match &self.legacy_dir {
            Some(dir) => match self.slot_file_in(dir, slot)? {
                Some((_, path)) => Some(path),
                None => self.legacy_path_for(slot)?,
            },
            None => None,
        };
        if let Some(legacy) = legacy {
            let probe = probe_file(&legacy);
            if probe != FileProbe::Absent {
                return Ok(match (self.kind, &probe) {
                    (_, FileProbe::Uncertain(FileUncertainty::NotAFile)) => false,
                    (Some(kind), probe) => probe.kind() == Some(kind),
                    (None, _) => true,
                });
            }
        }
        Ok(false)
    }

    /// Encodes `save` for `slot` without touching the disk: fills an empty
    /// `metadata.slot` with `slot` and encodes the container exactly once.
    ///
    /// The returned [`EncodedSlot`] carries the bytes, the size and the
    /// metadata that were actually encoded, so callers never need a second
    /// encode for statistics or [`SlotInfo`].
    ///
    /// Plan 70 S2: a name that differs only in letter case from an existing
    /// slot file of the own or the legacy directory is refused before
    /// anything is encoded ([`SlotError::CaseCollision`]) — the two spellings
    /// are one file on Windows and must never become two files or overwrite
    /// each other. The exact spelling of an existing file is allowed (an
    /// explicit re-save).
    pub fn encode_for_slot(&self, slot: &str, save: &SaveFile) -> Result<EncodedSlot, SlotError> {
        validate_slot_name(slot)?;
        let mut path = self.path_for(slot)?;
        if let Some((existing, actual)) = self.slot_file_in(&self.dir, slot)? {
            path = actual;
            if existing != slot {
                return Err(SlotError::CaseCollision {
                    slot: slot.to_owned(),
                    existing,
                    source: SlotSource::Own,
                });
            }
        }
        if let Some(dir) = &self.legacy_dir {
            if let Some((existing, _)) = self.slot_file_in(dir, slot)? {
                if existing != slot {
                    return Err(SlotError::CaseCollision {
                        slot: slot.to_owned(),
                        existing,
                        source: SlotSource::Legacy,
                    });
                }
            }
        }
        let bytes = save.encode_with_slot(slot)?;
        let mut metadata = save.metadata.clone();
        if metadata.slot.is_empty() {
            metadata.slot = slot.to_owned();
        }
        Ok(EncodedSlot {
            slot: slot.to_owned(),
            path,
            metadata,
            bytes,
        })
    }

    /// Writes already encoded `encoded` bytes to the slot file atomically
    /// (temporary `.part` file in the slot directory, `fsync`, rename).
    ///
    /// No encoding happens here. A previous file with the same name is only
    /// replaced by the final rename; an error at any step removes the
    /// temporary file and leaves the previous slot intact.
    pub fn write_encoded(&self, encoded: &EncodedSlot) -> Result<SlotInfo, SlotError> {
        self.write_encoded_with_hook(encoded, &mut || Ok(()))
    }

    /// [`SlotManager::write_encoded`] with a `before_rename` seam: the hook
    /// runs after the temporary file has been written and `fsync`ed and
    /// before the atomic rename; returning an error aborts the write (the
    /// temporary file is removed and the previous slot stays intact).
    ///
    /// Production code passes a no-op hook; tests and the IO worker use it to
    /// simulate a failing disk without touching the format.
    ///
    /// A kind-scoped manager verifies the owner of an existing target file
    /// before the temporary file is created and again right before the
    /// rename (plan 70 S1), so a retry after an error and a file changed
    /// between the check and the publish are both re-verified; an
    /// unverifiable target is never replaced.
    pub fn write_encoded_with_hook(
        &self,
        encoded: &EncodedSlot,
        before_rename: &mut dyn FnMut() -> Result<(), std::io::Error>,
    ) -> Result<SlotInfo, SlotError> {
        self.publish_encoded(encoded, false, before_rename, &mut || Ok(()))
    }

    /// Lists occupied names, excluding identifiable foreign legacy files.
    /// Unreadable files,
    /// symlinks and directories with a slot name also reserve that name.
    pub fn occupied_names(&self) -> Result<Vec<String>, SlotError> {
        let mut names = Vec::new();
        for dir in std::iter::once(&self.dir).chain(&self.legacy_dir) {
            let entries = match fs::read_dir(dir) {
                Ok(entries) => entries,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => return Err(io_error(dir, e)),
            };
            for entry in entries {
                let path = entry.map_err(|e| io_error(dir, e))?.path();
                if let Some(name) = slot_name_of(&path) {
                    if dir != &self.dir && self.kind.is_some() {
                        if let FileProbe::Kind(found) = probe_file(&path) {
                            if Some(found) != self.kind {
                                continue;
                            }
                        }
                    }
                    names.push(name);
                }
            }
        }
        Ok(names)
    }

    /// Serialize the final case-insensitive lookup and publication across
    /// GWE processes. Keep the lock file: removing it would let another writer
    /// lock a different inode while an earlier handle was still open.
    fn publication_guard(&self) -> Result<fs::File, SlotError> {
        let path = self.dir.join(".gwe-publish.lock");
        let file = fs::OpenOptions::new().create(true).truncate(false)
            .read(true).write(true).open(&path).map_err(|e| io_error(&path, e))?;
        file.try_lock().map_err(|e| io_error(&path, e.into()))?;
        Ok(file)
    }

    /// Recovery is opt-in. A disappeared primary is a deleted slot. Neither
    /// legacy imports nor a different namespace can revive a stale backup.
    pub fn previous_generation(&self, slot: &str) -> Result<PreviousGeneration, SlotError> {
        self.previous_generation_limited(slot, MAX_FILE_BYTES, &|| false)
    }

    /// Same recovery checks, with the caller's remaining read budget and cancellation signal.
    pub fn previous_generation_limited(
        &self,
        slot: &str,
        max_bytes: usize,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<PreviousGeneration, SlotError> {
        let (path, bytes, file) = self.previous_generation_parsed(slot, max_bytes, cancelled)?;
        Ok(PreviousGeneration { path, bytes, metadata: file.metadata })
    }

    /// Return the exact checked container and bytes together. Recovery callers
    /// retain bytes for revision checks without decoding the container twice.
    pub fn previous_generation_parsed(
        &self,
        slot: &str,
        max_bytes: usize,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<(PathBuf, Vec<u8>, SaveFile), SlotError> {
        let resolved = self.resolve(slot)?;
        let Some(expected) = self.kind.filter(|_| resolved.source == SlotSource::Own) else {
            return Err(SlotError::NotFound { slot: slot.to_owned() });
        };
        let path = self.resolved_path(&resolved)?;
        if !path.is_file() {
            return Err(SlotError::NotFound { slot: slot.to_owned() });
        }
        let path = previous_path(&path);
        checked_generation_limited(&path, slot, expected, max_bytes.min(MAX_FILE_BYTES), cancelled)?
            .map(|(bytes, file)| (path, bytes, file))
            .ok_or_else(|| SlotError::NotFound { slot: slot.to_owned() })
    }

    /// The caller holds the publication lock. Stage a full *copy*, never
    /// a hard link to bytes another process might edit in place. The main
    /// name remains valid throughout the backup rotation.
    fn rotate_previous(
        &self,
        slot: &str,
        path: &Path,
        expected: SlotKind,
        begin_commit: &mut dyn FnMut() -> Result<(), SlotError>,
    ) -> Result<(), SlotError> {
        let Some(old) = checked_generation(path, slot, expected)? else {
            return begin_commit();
        };
        let previous = previous_path(path);
        self.write_atomic(&previous, &old.bytes, &mut || Ok(()), &mut |temp| {
            verify_written_bytes(temp, &old.bytes).map_err(|e| io_error(&previous, e))?;
            checked_generation(&previous, slot, expected)?;
            // A non-GWE writer does not participate in our namespace lock.
            verify_written_bytes(path, &old.bytes).map_err(|e| io_error(path, e))?;
            // No cancellation after beginning either namespace mutation.
            begin_commit()?;
            fs::rename(temp, &previous).map_err(|e| io_error(&previous, e))
        }).map_err(|e| match e {
            SlotError::PublishedUnconfirmed { .. } => io_error(&previous,
                std::io::Error::other(format!("previous generation sync failed, primary unchanged: {e}"))),
            other => other,
        })
    }

    pub(crate) fn publish_encoded(
        &self,
        encoded: &EncodedSlot,
        create_only: bool,
        before_rename: &mut dyn FnMut() -> Result<(), std::io::Error>,
        begin_commit: &mut dyn FnMut() -> Result<(), SlotError>,
    ) -> Result<SlotInfo, SlotError> {
        validate_slot_name(&encoded.slot)?;
        let path = match self.slot_file_in(&self.dir, &encoded.slot)? {
            Some((_, actual)) => actual,
            None => self.path_for(&encoded.slot)?,
        };
        // Plan 67 Q1 + plan 70 S1: a kind-scoped namespace never overwrites a
        // file of the other kind (e.g. a legacy application save in the shared
        // root next to a server save of the same name) nor an existing file
        // whose kind cannot be established (busy, corrupt, ambiguous, not a
        // file). Absence is only `FileProbe::Absent`.
        if let Some(expected) = self.kind {
            check_file_kind(&encoded.slot, &path, expected)?;
        }
        self.ensure_dir()?;
        let mut publish = |temp: &Path| {
            verify_written_bytes(temp, &encoded.bytes).map_err(|e| io_error(&path, e))?;
            // EncodedSlot can also be supplied by an external producer.
            // Verify the exact candidate before either name can change.
            if let Some(expected) = self.kind {
                let file = SaveFile::parse(&encoded.bytes)?;
                if let Some(found) = classify_save(&file) {
                    if found != expected {
                        return Err(foreign_kind(&encoded.slot, &path, found, expected));
                    }
                }
            }
            let _guard = self.publication_guard()?;
            if self.kind.is_some() && !path.try_exists().map_err(|e| io_error(&path, e))? {
                // Refuse to attach files from a previous lifetime to a fresh slot.
                let backup = previous_path(&path);
                match fs::symlink_metadata(&backup) {
                    Ok(_) => return Err(io_error(&backup, std::io::Error::new(
                        std::io::ErrorKind::AlreadyExists, "orphan previous generation occupies this slot",
                    ))),
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(e) => return Err(io_error(&backup, e)),
                }
            }
            if create_only {
                if self.occupied_names()?.iter().any(|name| name.eq_ignore_ascii_case(&encoded.slot)) {
                    return Err(io_error(&path, std::io::Error::new(
                        std::io::ErrorKind::AlreadyExists, "slot name already in use",
                    )));
                }
                // Link the synced file without replacement. Even an external
                // creator racing the lookup cannot have its file overwritten.
                // Filesystems without hard links fail closed.
                begin_commit()?;
                fs::hard_link(temp, &path).map_err(|e| io_error(&path, e))?;
                let _ = fs::remove_file(temp);
                return Ok(());
            }
            if let Some((existing, actual)) = self.slot_file_in(&self.dir, &encoded.slot)? {
                if existing != encoded.slot || actual != path {
                    return Err(SlotError::CaseCollision {
                        slot: encoded.slot.clone(), existing, source: SlotSource::Own,
                    });
                }
            }
            if let Some(expected) = self.kind {
                self.rotate_previous(&encoded.slot, &path, expected, begin_commit)?;
            } else {
                begin_commit()?;
            }
            fs::rename(temp, &path).map_err(|e| io_error(&path, e))
        };
        self.write_atomic(&path, &encoded.bytes, before_rename, &mut publish)?;
        Ok(SlotInfo {
            slot: encoded.slot.clone(),
            path,
            size: encoded.bytes.len() as u64,
            metadata: Some(encoded.metadata.clone()),
            error: None,
            source: SlotSource::Own,
        })
    }
    /// Encodes `save`, fills an empty `metadata.slot` with `slot`, and
    /// atomically writes `<slot>.gwesave`.
    ///
    /// Returns the written slot's [`SlotInfo`]. A previous file with the same
    /// name is only replaced by the final rename; an error at any step leaves
    /// it untouched. Equivalent to [`SlotManager::encode_for_slot`] followed
    /// by [`SlotManager::write_encoded`] (one encode).
    pub fn save(&self, slot: &str, save: &SaveFile) -> Result<SlotInfo, SlotError> {
        let encoded = self.encode_for_slot(slot, save)?;
        self.write_encoded(&encoded)
    }

    /// Reads and parses the slot `slot` (legacy shared saves of this kind are
    /// found when the own namespace has no file of that name; a file of the
    /// other kind is refused with [`SlotError::ForeignKind`]).
    pub fn load(&self, slot: &str) -> Result<SaveFile, SlotError> {
        Ok(self.read_checked(slot, None, MAX_FILE_BYTES, &|| false)?.parsed?)
    }

    /// Reads the raw bytes of the slot `slot` without parsing them.
    ///
    /// The name is resolved case-insensitively (plan 70 S2): a kind-scoped
    /// manager reads its own directory first and then the legacy shared
    /// directory (client namespace only); bytes of the other kind are refused
    /// before they reach a parser / fingerprint check.
    pub fn load_bytes(&self, slot: &str) -> Result<Vec<u8>, SlotError> {
        self.load_bytes_limited(slot, None, MAX_FILE_BYTES, &|| false)
    }

    /// Reads the raw bytes of `slot` from the explicitly chosen `source`
    /// (plan 70 S2): the explicit legacy import never falls back to the own
    /// namespace and its revision journal.
    pub fn load_bytes_source(&self, slot: &str, source: SlotSource) -> Result<Vec<u8>, SlotError> {
        self.load_bytes_limited(slot, Some(source), MAX_FILE_BYTES, &|| false)
    }

    /// Read within a shared payload budget, checking cancellation between chunks.
    /// The format limit, namespace and foreign-kind checks always apply.
    pub fn load_bytes_limited(
        &self,
        slot: &str,
        source: Option<SlotSource>,
        max_bytes: usize,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<Vec<u8>, SlotError> {
        if self.kind.is_none() {
            return Ok(self.read_for_validation(slot, source, max_bytes, cancelled)?.1);
        }
        Ok(self.read_checked(slot, source, max_bytes, cancelled)?.raw)
    }

    /// Reads once, retaining the container parsed for the slot kind check.
    pub fn read_checked(
        &self,
        slot: &str,
        source: Option<SlotSource>,
        max_bytes: usize,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<CheckedSlotRead, SlotError> {
        let (path, raw) = self.read_for_validation(slot, source, max_bytes, cancelled)?;
        let parsed = SaveFile::parse(&raw);
        if let (Some(expected), Ok(file)) = (self.kind, &parsed) {
            if let Some(found) = classify_save(file) {
                if found != expected {
                    return Err(foreign_kind(slot, &path, found, expected));
                }
            }
        }
        Ok(CheckedSlotRead { raw, parsed })
    }

    /// Verify a previously checked file without parsing an identical container.
    pub fn matches_bytes(
        &self,
        slot: &str,
        source: Option<SlotSource>,
        max_bytes: usize,
        cancelled: &dyn Fn() -> bool,
        expected: &[u8],
    ) -> Result<bool, SlotError> {
        let (_, raw) = self.read_for_validation(slot, source, max_bytes, cancelled)?;
        Ok(raw == expected)
    }

    fn read_for_validation(
        &self,
        slot: &str,
        source: Option<SlotSource>,
        max_bytes: usize,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<(PathBuf, Vec<u8>), SlotError> {
        validate_slot_name(slot)?;
        let resolved = match source {
            Some(source) => self.resolve_source(slot, source),
            None => self.resolve(slot)?,
        };
        let path = self.resolved_path(&resolved)?;
        // Plan 94B F3: bounded read — the file size is checked before the
        // buffer is reserved and at most `MAX_FILE_BYTES` bytes are read.
        let limit = max_bytes.min(MAX_FILE_BYTES);
        let bytes = read_file_checked(&path, limit, cancelled).map_err(|error| match error {
            ReadLimitError::Io(error) if error.kind() == std::io::ErrorKind::NotFound => {
                SlotError::NotFound {
                    slot: slot.to_owned(),
                }
            }
            other => other.into_slot_error(&path),
        })?;
        Ok((path, bytes))
    }

    fn remove_generations(
        &self,
        slot: &str,
        path: &Path,
        begin_commit: impl FnOnce() -> Result<(), SlotError>,
    ) -> Result<(), SlotError> {
        let _guard = self.publication_guard()?;
        let probe = probe_file(path);
        if probe == FileProbe::Absent {
            return Err(SlotError::NotFound { slot: slot.to_owned() });
        }
        let mut previous = None;
        if let Some(expected) = self.kind {
            check_probe(slot, path, probe, expected)?;
            previous = checked_generation(&previous_path(path), slot, expected)?;
        }
        begin_commit()?;
        if let Some(previous) = previous {
            fs::remove_file(&previous.path).map_err(|error| io_error(&previous.path, error))?;
        }
        fs::remove_file(path).map_err(|error| io_error(path, error))
    }

    /// Deletes `slot` from this manager's own namespace directory (the name
    /// is matched case-insensitively on disk, plan 70 S2).
    ///
    /// A file of the other kind, and any file whose kind cannot be verified
    /// (busy, corrupt, ambiguous, not a regular file), is never removed
    /// (plan 70 S1). An inherited save in the legacy shared directory is not
    /// removed implicitly either (plan 70 S2): a repeated delete after the
    /// own file is gone reports [`SlotError::LegacyOnly`], and removing it
    /// requires [`SlotManager::delete_source`] with [`SlotSource::Legacy`].
    pub fn delete(&self, slot: &str) -> Result<(), SlotError> {
        self.delete_with_gate(slot, || Ok(()))
    }

    pub(crate) fn delete_with_gate(
        &self,
        slot: &str,
        begin_commit: impl FnOnce() -> Result<(), SlotError>,
    ) -> Result<(), SlotError> {
        validate_slot_name(slot)?;
        let path = match self.slot_file_in(&self.dir, slot)? {
            Some((_, path)) => path,
            None => self.path_for(slot)?,
        };
        if probe_file(&path) != FileProbe::Absent {
            return self.remove_generations(slot, &path, begin_commit);
        }
        let legacy = match &self.legacy_dir {
            Some(dir) => match self.slot_file_in(dir, slot)? {
                Some((_, path)) => Some(path),
                None => self.legacy_path_for(slot)?,
            },
            None => None,
        };
        if let Some(legacy) = legacy {
            let probe = probe_file(&legacy);
            if probe != FileProbe::Absent {
                if let Some(expected) = self.kind {
                    check_probe(slot, &legacy, probe, expected)?;
                }
                return Err(SlotError::LegacyOnly {
                    slot: slot.to_owned(),
                    path: legacy.display().to_string(),
                });
            }
        }
        Err(SlotError::NotFound {
            slot: slot.to_owned(),
        })
    }

    /// Deletes `slot` from the explicitly chosen source directory
    /// (plan 70 S2). [`SlotSource::Legacy`] requires a legacy directory
    /// (client namespace); the name is matched case-insensitively in that
    /// directory. The existing file is verified as in [`SlotManager::delete`]:
    /// a foreign or unverifiable file is refused and stays intact (plan 70
    /// S1).
    pub fn delete_source(&self, slot: &str, source: SlotSource) -> Result<(), SlotError> {
        validate_slot_name(slot)?;
        let path = match source {
            SlotSource::Own => match self.slot_file_in(&self.dir, slot)? {
                Some((_, path)) => path,
                None => self.path_for(slot)?,
            },
            SlotSource::Legacy => match &self.legacy_dir {
                Some(dir) => match self.slot_file_in(dir, slot)? {
                    Some((_, path)) => path,
                    None => match self.legacy_path_for(slot)? {
                        Some(path) => path,
                        None => {
                            return Err(SlotError::NotFound {
                                slot: slot.to_owned(),
                            })
                        }
                    },
                },
                None => {
                    return Err(SlotError::NotFound {
                        slot: slot.to_owned(),
                    })
                }
            },
        };
        if source == SlotSource::Own && path.exists() {
            return self.remove_generations(slot, &path, || Ok(()));
        }
        let probe = probe_file(&path);
        if probe == FileProbe::Absent {
            return Err(SlotError::NotFound {
                slot: slot.to_owned(),
            });
        }
        if let Some(expected) = self.kind {
            check_probe(slot, &path, probe, expected)?;
        }
        fs::remove_file(&path).map_err(|error| io_error(&path, error))
    }

    /// Lists every `*.gwesave` file of the namespace, sorted by slot name and
    /// then source (own before legacy).
    ///
    /// A missing directory yields an empty list. Corrupt files of the own
    /// directory are listed with `error = Some(..)`; temporary files are
    /// skipped. For a kind-scoped manager files of the other kind are hidden
    /// and old saves of this kind in the legacy shared directory are listed as
    /// separate entries with [`SlotSource::Legacy`] (plan 70 S2), even when
    /// the own namespace holds a version of the same name.
    pub fn list(&self) -> Result<Vec<SlotInfo>, SlotError> {
        let mut infos: Vec<SlotInfo> = Vec::new();
        match fs::read_dir(&self.dir) {
            Ok(entries) => {
                for entry in entries {
                    let entry = entry.map_err(|error| io_error(&self.dir, error))?;
                    let path = entry.path();
                    if !path.is_file() {
                        continue;
                    }
                    let Some(slot) = slot_name_of(&path) else {
                        continue;
                    };
                    let size = entry.metadata().map(|meta| meta.len()).unwrap_or(0);
                    // Plan 94B F3: a listed file is read within the container
                    // size limit only; an oversized one is reported with an
                    // error instead of being loaded into memory.
                    let (metadata, error) = match read_file_limited(&path, MAX_FILE_BYTES) {
                        Ok(bytes) => match SaveFile::parse(&bytes) {
                            Ok(file) => {
                                if let Some(expected) = self.kind {
                                    if let Some(found) = classify_save(&file) {
                                        if found != expected {
                                            continue;
                                        }
                                    }
                                }
                                (Some(file.metadata), None)
                            }
                            Err(error) => (None, Some(error.to_string())),
                        },
                        Err(error) => (None, Some(error.message())),
                    };
                    infos.push(SlotInfo {
                        slot,
                        path,
                        size,
                        metadata,
                        error,
                        source: SlotSource::Own,
                    });
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(io_error(&self.dir, error)),
        }
        if let Some(legacy_dir) = &self.legacy_dir {
            for (slot, path) in slot_files_in(legacy_dir)? {
                // Only old saves of this kind are visible; a foreign save in
                // the shared directory belongs to the other namespace, and a
                // file whose kind cannot be verified is hidden (S1).
                if let Some(expected) = self.kind {
                    if probe_file(&path).kind() != Some(expected) {
                        continue;
                    }
                }
                let size = fs::metadata(&path).map(|meta| meta.len()).unwrap_or(0);
                let (metadata, error) = match read_file_limited(&path, MAX_FILE_BYTES) {
                    Ok(bytes) => match SaveFile::parse(&bytes) {
                        Ok(file) => (Some(file.metadata), None),
                        Err(error) => (None, Some(error.to_string())),
                    },
                    Err(error) => (None, Some(error.message())),
                };
                infos.push(SlotInfo {
                    slot,
                    path,
                    size,
                    metadata,
                    error,
                    source: SlotSource::Legacy,
                });
            }
        }
        infos.sort_by(|a, b| {
            a.slot
                .cmp(&b.slot)
                .then_with(|| source_rank(a.source).cmp(&source_rank(b.source)))
        });
        Ok(infos)
    }

    /// Slot names and paths present in the namespace, sorted by slot name.
    ///
    /// For an untyped manager the files are not read (unlike
    /// [`SlotManager::list`]); a kind-scoped manager reads the legacy shared
    /// directory only to keep files of the other kind out. Entries of the own
    /// and the legacy directory are returned separately even when they share
    /// a name (plan 70 S2).
    pub fn slot_files(&self) -> Result<Vec<(String, PathBuf)>, SlotError> {
        let mut out = slot_files_in(&self.dir)?;
        if let Some(legacy_dir) = &self.legacy_dir {
            for (slot, path) in slot_files_in(legacy_dir)? {
                if let Some(expected) = self.kind {
                    if probe_file(&path).kind() != Some(expected) {
                        continue;
                    }
                }
                out.push((slot, path));
            }
            out.sort_by(|a, b| a.0.cmp(&b.0));
        }
        Ok(out)
    }

    /// Every listed slot file with its resolved identity (plan 70 S2): the
    /// canonical key, the on-disk display name and the source directory.
    ///
    /// The own namespace comes before the legacy shared directory for the
    /// same canonical key; a legacy file is included only when it is provably
    /// of this manager's kind (the same rule as [`SlotManager::list`]).
    pub fn slot_entries(&self) -> Result<Vec<(ResolvedSlot, PathBuf)>, SlotError> {
        let mut out: Vec<(ResolvedSlot, PathBuf)> = Vec::new();
        for (name, path) in slot_files_in(&self.dir)? {
            out.push((ResolvedSlot::new(&name, SlotSource::Own), path));
        }
        if let Some(legacy_dir) = &self.legacy_dir {
            for (name, path) in slot_files_in(legacy_dir)? {
                if let Some(expected) = self.kind {
                    if probe_file(&path).kind() != Some(expected) {
                        continue;
                    }
                }
                out.push((ResolvedSlot::new(&name, SlotSource::Legacy), path));
            }
        }
        out.sort_by(|a, b| {
            a.0.name
                .cmp(&b.0.name)
                .then_with(|| source_rank(a.0.source).cmp(&source_rank(b.0.source)))
                .then_with(|| a.0.key.cmp(&b.0.key))
        });
        Ok(out)
    }

    /// Reads and parses the slot `slot` **once**: the [`SlotInfo`] (size,
    /// metadata or parse error) and the parsed [`SaveFile`] when the file is a
    /// valid save.
    ///
    /// The name is resolved case-insensitively on disk (plan 70 S2): the own
    /// namespace directory is read first and then the legacy shared directory
    /// (client namespace only). `Err` is returned when the file cannot be
    /// read at all ([`SlotError::NotFound`], an i/o error or a bad slot
    /// name), when a kind-scoped manager finds a file of the other kind
    /// ([`SlotError::ForeignKind`]); a corrupt file yields a [`SlotInfo`] with
    /// `metadata = None`, `error = Some(..)` and `None` for the file. Metadata
    /// and the optional `Preview` section therefore always come from the same
    /// bytes.
    pub fn read_slot(&self, slot: &str) -> Result<(SlotInfo, Option<SaveFile>), SlotError> {
        let resolved = self.resolve(slot)?;
        self.read_slot_resolved(slot, &resolved)
    }

    /// Reads and parses `slot` from the explicitly chosen `source` (plan 70
    /// S2): listing and explicit import read each source entry separately even
    /// when both spell it with the same name.
    pub fn read_slot_source(
        &self,
        slot: &str,
        source: SlotSource,
    ) -> Result<(SlotInfo, Option<SaveFile>), SlotError> {
        validate_slot_name(slot)?;
        let resolved = self.resolve_source(slot, source);
        self.read_slot_resolved(slot, &resolved)
    }

    /// Reads an identity returned by slot_entries without resolving its spelling again.
    pub fn read_listed_slot(
        &self,
        resolved: &ResolvedSlot,
    ) -> Result<(SlotInfo, Option<SaveFile>), SlotError> {
        validate_slot_name(&resolved.name)?;
        self.read_slot_resolved(&resolved.name, resolved)
    }

    fn read_slot_resolved(
        &self,
        slot: &str,
        resolved: &ResolvedSlot,
    ) -> Result<(SlotInfo, Option<SaveFile>), SlotError> {
        let path = self.resolved_path(resolved)?;
        let bytes = match read_file_limited(&path, MAX_FILE_BYTES) {
            Ok(bytes) => bytes,
            Err(ReadLimitError::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => {
                return Err(SlotError::NotFound {
                    slot: slot.to_owned(),
                })
            }
            // Plan 94B F3: a file over the size limit is refused before it is
            // read and reported like a corrupt slot (no metadata, typed error
            // text), never loaded into memory.
            Err(error @ ReadLimitError::TooLarge { len, .. }) => {
                return Ok((
                    SlotInfo {
                        slot: resolved.name.clone(),
                        path,
                        size: len,
                        metadata: None,
                        error: Some(error.message()),
                        source: resolved.source,
                    },
                    None,
                ))
            }
            Err(error) => return Err(error.into_slot_error(&path)),
        };
        let size = bytes.len() as u64;
        let (metadata, error, file) = match SaveFile::parse(&bytes) {
            Ok(file) => {
                if let Some(expected) = self.kind {
                    if let Some(found) = classify_save(&file) {
                        if found != expected {
                            return Err(foreign_kind(&resolved.name, &path, found, expected));
                        }
                    }
                }
                (Some(file.metadata.clone()), None, Some(file))
            }
            Err(error) => (None, Some(error.to_string()), None),
        };
        Ok((
            SlotInfo {
                slot: resolved.name.clone(),
                path,
                size,
                metadata,
                error,
                source: resolved.source,
            },
            file,
        ))
    }

    fn write_atomic(
        &self,
        path: &Path,
        bytes: &[u8],
        before_rename: &mut dyn FnMut() -> Result<(), std::io::Error>,
        publish: &mut dyn FnMut(&Path) -> Result<(), SlotError>,
    ) -> Result<(), SlotError> {
        // Plan 94 S3: the temporary file is created exclusively and becomes
        // ours only when `create_temp_file` returned it. A failed creation (a
        // candidate name already taken by a leftover of an earlier process or
        // by another writer) never removes or truncates that other file: the
        // next candidate name is tried instead.
        let first_index = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let (temp, file) = create_temp_file(&self.dir, path, first_index)?;
        if let Err(error) =
            write_and_publish(&temp, path, file, bytes, before_rename, publish)
        {
            // Only the temporary file this call created is removed; a
            // previously existing slot stays intact.
            let _ = fs::remove_file(&temp);
            return Err(error);
        }
        // The rename is visible now. On Unix the directory entry still has to
        // be `fsync`ed: a failure is reported as `PublishedUnconfirmed` and
        // the rename is never repeated.
        sync_parent_dir(&self.dir, path)
    }
}

/// Number of candidate names tried when creating the temporary `.part` file
/// (plan 94 S3): a candidate that already exists is skipped, never reused.
const TEMP_NAME_ATTEMPTS: u64 = 16;

/// Creates a new temporary file exclusively in `dir` for the target file
/// `target`: `<dir>/.<target name>.<pid>.<n>.part` with `n` starting at
/// `first_index` (plan 94 S3).
///
/// Only `create_new` is used, so a file that already carries a candidate name
/// is never opened, truncated or removed — the next name is tried instead, up
/// to [`TEMP_NAME_ATTEMPTS`] names. `Ok` means this call created that file.
fn create_temp_file(
    dir: &Path,
    target: &Path,
    first_index: u64,
) -> Result<(PathBuf, fs::File), SlotError> {
    let name = target
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("slot");
    let pid = std::process::id();
    for attempt in 0..TEMP_NAME_ATTEMPTS {
        let temp = dir.join(format!(
            ".{name}.{pid}.{}.part",
            first_index.wrapping_add(attempt)
        ));
        match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp)
        {
            Ok(file) => return Ok((temp, file)),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(io_error(target, error)),
        }
    }
    Err(io_error(
        target,
        std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            format!(
                "no free temporary file name after {TEMP_NAME_ATTEMPTS} attempts next to {}",
                target.display()
            ),
        ),
    ))
}

/// Writes `bytes` to the already created temporary file `temp`, `fsync`s it,
/// runs the `before_rename` hook, re-verifies the target and renames the
/// temporary file over `path`.
///
/// The caller owns the temporary file: on `Err` it removes `temp` and leaves
/// `path` untouched.
fn write_and_publish(
    temp: &Path,
    path: &Path,
    mut file: fs::File,
    bytes: &[u8],
    before_rename: &mut dyn FnMut() -> Result<(), std::io::Error>,
    publish: &mut dyn FnMut(&Path) -> Result<(), SlotError>,
) -> Result<(), SlotError> {
    file.write_all(bytes)
        .map_err(|error| io_error(path, error))?;
    file.sync_all().map_err(|error| io_error(path, error))?;
    drop(file);
    before_rename().map_err(|error| io_error(path, error))?;
    // Plan 70 S1: re-verify the target after the temporary file is written
    // and the hook ran, right before the rename publishes it. A file changed
    // by another writer in between is not replaced, and a retry after an
    // error always verifies the owner again.
    publish(temp)
}

/// `fsync`s the directory entry of the renamed file (plan 94 S3).
///
/// The rename already happened: a failure here does not undo it and is
/// reported as [`SlotError::PublishedUnconfirmed`]. On non-Unix platforms the
/// rename is durable through the file system journal and no directory handle
/// is opened.
#[cfg(unix)]
fn sync_parent_dir(dir: &Path, target: &Path) -> Result<(), SlotError> {
    fs::File::open(dir)
        .and_then(|handle| handle.sync_all())
        .map_err(|error| SlotError::PublishedUnconfirmed {
            path: target.display().to_string(),
            message: error.to_string(),
        })
}

/// Non-Unix: nothing to sync beyond the rename itself.
#[cfg(not(unix))]
fn sync_parent_dir(_dir: &Path, _target: &Path) -> Result<(), SlotError> {
    Ok(())
}

/// Replaces the file at `path` with `bytes` atomically (plan 94 S3): the bytes
/// go to an exclusively created temporary `.part` file in the same directory,
/// are `fsync`ed and the temporary file is renamed over `path`.
///
/// Used for raw files that are not slot files, for example the headless
/// `--save` snapshot: unlike a plain write, a failure never truncates the
/// previous contents. Only the temporary file this call created is removed on
/// error; an existing file with a candidate `.part` name is left untouched and
/// another name is tried. On Unix the directory entry is `fsync`ed after the
/// rename and a failure of that step is [`SlotError::PublishedUnconfirmed`]
/// (the replacement is visible, the rename is not repeated).
pub fn write_file_atomic(path: &Path, bytes: &[u8]) -> Result<(), SlotError> {
    let dir = match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    };
    if path.file_name().is_none() {
        return Err(io_error(
            path,
            std::io::Error::new(std::io::ErrorKind::InvalidInput, "path has no file name"),
        ));
    }
    let first_index = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let (temp, file) = create_temp_file(dir, path, first_index)?;
    let mut no_hook = || -> Result<(), std::io::Error> { Ok(()) };
    let mut publish = |temp: &Path| {
        // Raw checkpoints have no writer journal. Verify the finished file
        // before switching the public directory entry, with bounded scratch.
        verify_written_bytes(temp, bytes).map_err(|e| io_error(path, e))?;
        fs::rename(temp, path).map_err(|e| io_error(path, e))
    };
    if let Err(error) = write_and_publish(&temp, path, file, bytes, &mut no_hook, &mut publish) {
        let _ = fs::remove_file(&temp);
        return Err(error);
    }
    sync_parent_dir(dir, path)
}

fn verify_written_bytes(path: &Path, expected: &[u8]) -> std::io::Result<()> {
    let mut file = fs::File::open(path)?;
    let mut scratch = [0; 32 * 1024];
    for chunk in expected.chunks(scratch.len()) {
        file.read_exact(&mut scratch[..chunk.len()])?;
        if &scratch[..chunk.len()] != chunk {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData, "checkpoint verification mismatch",
            ));
        }
    }
    if file.read(&mut scratch[..1])? != 0 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData, "checkpoint grew during verification",
        ));
    }
    Ok(())
}

/// Slot name of a `<slot>.gwesave` path, when the name is valid.
fn slot_name_of(path: &Path) -> Option<String> {
    let extension = path.extension().and_then(|ext| ext.to_str())?;
    if !extension.eq_ignore_ascii_case(SLOT_EXTENSION) {
        return None;
    }
    let slot = path.file_stem().and_then(|stem| stem.to_str())?;
    if validate_slot_name(slot).is_err() {
        return None;
    }
    Some(slot.to_owned())
}

/// Ordering rank of a source: the own namespace before the legacy shared
/// directory for the same slot name (plan 70 S2).
fn source_rank(source: SlotSource) -> u8 {
    match source {
        SlotSource::Own => 0,
        SlotSource::Legacy => 1,
    }
}

/// Every `*.gwesave` file of `dir` with a valid slot name, sorted; a missing
/// directory is empty.
fn slot_files_in(dir: &Path) -> Result<Vec<(String, PathBuf)>, SlotError> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(io_error(dir, error)),
    };
    let mut out: Vec<(String, PathBuf)> = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|error| io_error(dir, error))?;
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let Some(slot) = slot_name_of(&path) else {
            continue;
        };
        out.push((slot, path));
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::container::Section;
    use std::time::Instant;

    static NEXT_DIR: AtomicU64 = AtomicU64::new(0);

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "gwe-save-test-{}-{}-{}",
                std::process::id(),
                tag,
                NEXT_DIR.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = fs::remove_dir_all(&dir);
            Self(dir)
        }

        fn saves(&self) -> SlotManager {
            SlotManager::new(self.0.join("saves"))
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn metadata(slot: &str, tick: u64) -> SaveMetadata {
        SaveMetadata {
            slot: slot.to_owned(),
            display_name: format!("Слот {slot}"),
            level: "factory".to_owned(),
            fingerprint: [7u8; 16],
            tick,
            game_time_ms: tick * 16,
            hours: 1.5,
            saved_at_ms: 1_766_000_000_000 + tick,
            engine_version: "gwe 0.1.0".to_owned(),
        }
    }

    fn file_for(slot: &str, tick: u64, payload: &[u8]) -> SaveFile {
        let mut file = SaveFile::new(metadata(slot, tick));
        file.set_section(Section::new("World/Sim", 1, payload.to_vec()))
            .unwrap();
        file.set_section(Section::new("Lua", 1, vec![1, 2, 3])).unwrap();
        file
    }

    #[test]
    fn mixed_case_extension_is_preserved_through_read_replace_and_delete() {
        let temp = TempDir::new("mixed-extension");
        let manager = temp.saves();
        manager.ensure_dir().unwrap();
        let path = manager.dir().join("Foo.GWESAVE");
        let original = manager.encode_for_slot("Foo", &file_for("Foo", 1, &[1])).unwrap();
        fs::write(&path, &original.bytes).unwrap();
        assert_eq!(manager.load("foo").unwrap().metadata.tick, 1);
        assert!(manager.exists("FOO").unwrap());
        let next = manager.save("Foo", &file_for("Foo", 2, &[2])).unwrap();
        assert_eq!(next.path, path);
        assert_eq!(manager.slot_files().unwrap(), vec![("Foo".to_owned(), path.clone())]);
        assert_eq!(manager.load("Foo").unwrap().metadata.tick, 2);
        manager.delete("foo").unwrap();
        assert!(!path.exists());
    }

    #[test]
    fn save_list_load_delete_roundtrip() {
        let temp = TempDir::new("roundtrip");
        let slots = temp.saves();
        // Empty directory (not even created) lists as empty.
        assert_eq!(slots.list().unwrap(), Vec::new());
        assert!(matches!(
            slots.load("quick"),
            Err(SlotError::NotFound { .. })
        ));
        let quick = slots.save("quick", &file_for("", 100, &[1, 2, 3, 4])).unwrap();
        assert_eq!(quick.slot, "quick");
        assert_eq!(quick.metadata.as_ref().unwrap().slot, "quick");
        assert!(quick.is_valid());
        assert!(quick.size > 0);
        // A second slot sorts before "quick", a third after.
        slots.save("auto-1", &file_for("auto-1", 50, &[])).unwrap();
        slots.save("z_last", &file_for("z_last", 200, &[9])).unwrap();
        let list = slots.list().unwrap();
        let names: Vec<&str> = list.iter().map(|info| info.slot.as_str()).collect();
        assert_eq!(names, vec!["auto-1", "quick", "z_last"]);
        let quick_info = &list[1];
        assert_eq!(quick_info.metadata.as_ref().unwrap().tick, 100);
        assert_eq!(quick_info.metadata.as_ref().unwrap().display_name, "Слот ");
        assert!(quick_info.is_valid());
        assert!(slots.exists("quick").unwrap());
        // Load returns the exact save (slot metadata was filled in).
        let loaded = slots.load("quick").unwrap();
        assert_eq!(loaded.metadata.slot, "quick");
        assert_eq!(loaded.metadata.tick, 100);
        assert_eq!(loaded.section_bytes("World/Sim"), Some(&[1, 2, 3, 4][..]));
        assert_eq!(loaded.section_bytes("Lua"), Some(&[1, 2, 3][..]));
        assert_eq!(slots.load_bytes("quick").unwrap(), fs::read(slots.path_for("quick").unwrap()).unwrap());
        // Re-saving replaces the slot atomically.
        slots.save("quick", &file_for("quick", 101, &[5])).unwrap();
        assert_eq!(slots.load("quick").unwrap().metadata.tick, 101);
        // Delete.
        slots.delete("quick").unwrap();
        assert!(!slots.exists("quick").unwrap());
        assert!(matches!(
            slots.delete("quick"),
            Err(SlotError::NotFound { .. })
        ));
        assert_eq!(slots.list().unwrap().len(), 2);
        // The directory holds no leftover temporary files.
        let leftovers: Vec<_> = fs::read_dir(slots.dir())
            .unwrap()
            .filter_map(|entry| entry.ok())
            .filter(|entry| entry.path().extension().and_then(|e| e.to_str()) == Some("part"))
            .collect();
        assert!(leftovers.is_empty(), "temp files left: {leftovers:?}");
        // for_appdata places the directory under <root>/appdata/saves.
        let appdata = SlotManager::for_appdata(&temp.0);
        assert_eq!(appdata.dir(), temp.0.join("appdata").join("saves"));
    }

    #[test]
    fn checked_read_retains_parse_error_and_detects_replacement() {
        let temp = TempDir::new("checked_read");
        let slots = temp.saves();
        let file = file_for("good", 42, &[1, 2, 3]);
        slots.save("good", &file).unwrap();
        let read = || slots.read_checked("good", None, MAX_FILE_BYTES, &|| false).unwrap();
        let first = read();
        assert_eq!(first.parsed.unwrap().metadata.tick, 42);
        let same = || slots.matches_bytes("good", None, MAX_FILE_BYTES, &|| false, &first.raw).unwrap();
        assert!(same());
        fs::write(slots.path_for("good").unwrap(), b"not a save at all").unwrap();
        assert!(!same());
        let damaged = read();
        assert_eq!(damaged.raw, b"not a save at all");
        assert_eq!(damaged.parsed, Err(SaveError::BadMagic));
    }

    #[test]
    fn corrupt_and_truncated_slots_are_reported_and_leave_others_intact() {
        let temp = TempDir::new("corrupt");
        let slots = temp.saves();
        slots.save("good", &file_for("good", 1, &[1, 2, 3])).unwrap();
        let path = slots.path_for("good").unwrap();
        let original = fs::read(&path).unwrap();
        // Truncated file: load fails with a typed save error.
        fs::write(&path, &original[..original.len() / 2]).unwrap();
        match slots.load("good") {
            Err(SlotError::Save(_)) => {}
            other => panic!("expected a save error, got {other:?}"),
        }
        // Garbage file: bad magic.
        fs::write(&path, b"not a save at all").unwrap();
        assert_eq!(
            slots.load("good"),
            Err(SlotError::Save(SaveError::BadMagic))
        );
        // CRC mismatch: flip a byte inside the payload.
        let mut corrupt = original.clone();
        let payload_index = original.len() - 5;
        corrupt[payload_index] ^= 0x01;
        fs::write(&path, &corrupt).unwrap();
        match slots.load("good") {
            Err(SlotError::Save(SaveError::ChecksumMismatch { .. })) => {}
            other => panic!("expected checksum mismatch, got {other:?}"),
        }
        // The listing still works and marks the broken slot.
        let list = slots.list().unwrap();
        assert_eq!(list.len(), 1);
        assert!(!list[0].is_valid());
        assert!(list[0].metadata.is_none());
        let message = list[0].error.clone().unwrap();
        assert!(message.contains("checksum"), "{message}");
        // A failed save (invalid metadata) leaves the existing slot intact.
        let mut broken = file_for("good", 2, &[9]);
        broken.metadata.level = "x".repeat(crate::container::MAX_META_STRING_BYTES + 1);
        let before = fs::read(&path).unwrap();
        assert!(matches!(
            slots.save("good", &broken),
            Err(SlotError::Save(SaveError::LimitExceeded { .. }))
        ));
        assert_eq!(fs::read(&path).unwrap(), before);
        // Saving again over a corrupt file repairs it through the rename.
        slots.save("good", &file_for("good", 3, &[4, 5])).unwrap();
        assert_eq!(slots.load("good").unwrap().metadata.tick, 3);
    }

    #[test]
    fn slot_names_reject_path_traversal_and_bad_characters() {
        let temp = TempDir::new("names");
        let slots = temp.saves();
        for bad in [
            "",
            ".",
            "..",
            "../evil",
            "..\\evil",
            "a/b",
            "a\\b",
            "sub/dir",
            "with space",
            "dot.name",
            "trailing.",
            "nul\0byte",
            "кон",
            "con",
            "CON",
            "nul",
            "aux",
            "prn",
            "com1",
            "LPT9",
            &"x".repeat(MAX_SLOT_NAME_BYTES + 1),
        ] {
            assert!(
                validate_slot_name(bad).is_err(),
                "slot name {bad:?} must be rejected"
            );
            let error = slots.save(bad, &file_for("x", 1, &[])).unwrap_err();
            assert!(
                matches!(error, SlotError::InvalidSlotName { .. }),
                "{bad:?}: {error:?}"
            );
            assert!(matches!(
                slots.load(bad),
                Err(SlotError::InvalidSlotName { .. })
            ));
            assert!(matches!(
                slots.path_for(bad),
                Err(SlotError::InvalidSlotName { .. })
            ));
        }
        assert!(validate_slot_name("quick").is_ok());
        assert!(validate_slot_name("Auto_Save-1").is_ok());
        assert!(validate_slot_name("COM0").is_ok(), "COM0 is not reserved");
        // Nothing was written outside the saves directory (nor inside it).
        assert!(!temp.0.join("evil.gwesave").exists());
        assert_eq!(slots.list().unwrap(), Vec::new());
        assert_eq!(slot_file_name("quick").unwrap(), "quick.gwesave");
    }

    #[test]
    fn synthetic_two_megabyte_payload_encode_decode_budget() {
        // ~2 MB payload: a deterministic pseudo-random dump across a couple of
        // sections (stands in for a ~1000-agent factory world save).
        let mut state = 0x9E37_79B9_7F4A_7C15u64;
        let mut next = || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        let mut big = Vec::with_capacity(2 * 1024 * 1024);
        while big.len() < 2 * 1024 * 1024 {
            big.extend_from_slice(&next().to_le_bytes());
        }
        let mut file = SaveFile::new(metadata("bench", 12_345));
        file.set_section(Section::new("World/Sim", 1, big)).unwrap();
        file.set_section(Section::new("Lua", 1, vec![0u8; 64 * 1024]))
            .unwrap();
        file.set_section(Section::new("Player", 1, vec![7u8; 4 * 1024]))
            .unwrap();

        let start = Instant::now();
        let bytes = file.encode().unwrap();
        let encode = start.elapsed();
        let start = Instant::now();
        let parsed = SaveFile::parse(&bytes).unwrap();
        let decode = start.elapsed();
        assert_eq!(parsed, file);
        assert!(bytes.len() > 2 * 1024 * 1024);
        // Budget sanity from plan 44 §1.8: encode ≤ 20 ms / load ≤ 50 ms for a
        // 1000-agent world; the core container must be far below that.
        println!(
            "gwe-save bench: {} bytes, encode {:?}, parse {:?} (2.07 MB synthetic payload)",
            bytes.len(),
            encode,
            decode
        );
        assert!(
            encode.as_millis() < 20,
            "container encode took {encode:?} (budget 20 ms)"
        );
        assert!(
            decode.as_millis() < 50,
            "container parse took {decode:?} (budget 50 ms)"
        );

        // Disk roundtrip through the slot manager.
        let temp = TempDir::new("bench");
        let slots = temp.saves();
        let start = Instant::now();
        let info = slots.save("bench", &file).unwrap();
        let save = start.elapsed();
        let start = Instant::now();
        let loaded = slots.load("bench").unwrap();
        let load = start.elapsed();
        assert_eq!(loaded, file);
        assert_eq!(info.size, bytes.len() as u64);
        println!(
            "gwe-save bench: slot save {:?} (encode+write+fsync), load {:?} (read+parse)",
            save, load
        );
    }

    #[test]
    fn encode_for_slot_encodes_once_and_write_encoded_reuses_the_bytes() {
        let temp = TempDir::new("single-encode");
        let slots = temp.saves();
        crate::container::reset_encode_calls();
        let enc = slots
            .encode_for_slot("quick", &file_for("", 5, &[1, 2, 3]))
            .unwrap();
        assert_eq!(crate::container::encode_calls(), 1, "encode_for_slot: one encode");
        assert_eq!(enc.metadata.slot, "quick", "empty slot name was filled");
        assert_eq!(enc.path, slots.path_for("quick").unwrap());
        let info = slots.write_encoded(&enc).unwrap();
        assert_eq!(
            crate::container::encode_calls(),
            1,
            "write_encoded must not encode again"
        );
        assert_eq!(info.size, enc.bytes.len() as u64);
        assert_eq!(info.metadata.as_ref().unwrap().slot, "quick");
        // save() is the same single-encode path.
        crate::container::reset_encode_calls();
        let info = slots.save("quick", &file_for("", 6, &[4])).unwrap();
        assert_eq!(crate::container::encode_calls(), 1, "save: one encode");
        assert_eq!(info.size, slots.load_bytes("quick").unwrap().len() as u64);
        assert_eq!(slots.load("quick").unwrap().metadata.tick, 6);
        // encode_with_slot and encode produce the same bytes for a filled slot.
        let filled = file_for("quick", 7, &[9]);
        assert_eq!(filled.encode().unwrap(), filled.encode_with_slot("other").unwrap());
        // An empty metadata.slot is filled with the slot name, everything else
        // stays as encoded.
        let empty_slot = file_for("", 7, &[9]);
        let mut filled_in = empty_slot.clone();
        filled_in.metadata.slot = "quick".to_owned();
        assert_eq!(
            empty_slot.encode_with_slot("quick").unwrap(),
            filled_in.encode().unwrap()
        );
    }

    #[test]
    fn write_encoded_with_hook_keeps_the_previous_file_on_failure() {
        let temp = TempDir::new("hook-fail");
        let slots = temp.saves();
        let good = slots.save("quick", &file_for("quick", 1, &[1, 2, 3])).unwrap();
        let path = good.path.clone();
        let before = fs::read(&path).unwrap();
        let enc = slots.encode_for_slot("quick", &file_for("", 2, &[4])).unwrap();
        let mut calls = 0;
        let error = slots
            .write_encoded_with_hook(&enc, &mut || {
                calls += 1;
                Err(std::io::Error::new(
                    std::io::ErrorKind::Other,
                    "simulated rename failure",
                ))
            })
            .unwrap_err();
        assert_eq!(calls, 1, "the hook runs after the temp write, before the rename");
        assert!(matches!(error, SlotError::Io { .. }), "{error:?}");
        assert_eq!(fs::read(&path).unwrap(), before, "previous slot intact");
        assert_eq!(slots.load("quick").unwrap().metadata.tick, 1);
        let leftovers: Vec<_> = fs::read_dir(slots.dir())
            .unwrap()
            .filter_map(|entry| entry.ok())
            .filter(|entry| entry.path().extension().and_then(|e| e.to_str()) == Some("part"))
            .collect();
        assert!(leftovers.is_empty(), "temp files left: {leftovers:?}");
        // A successful hook write replaces the slot.
        let mut ok_calls = 0;
        let info = slots
            .write_encoded_with_hook(&enc, &mut || {
                ok_calls += 1;
                Ok(())
            })
            .unwrap();
        assert_eq!(ok_calls, 1);
        assert_eq!(info.size, enc.bytes.len() as u64);
        assert_eq!(slots.load("quick").unwrap().metadata.tick, 2);
    }

    fn app_file(slot: &str, tick: u64, marker: &[u8]) -> SaveFile {
        let mut file = SaveFile::new(metadata(slot, tick));
        for name in ["Inventory", "Actor", "Player", "Weather/Time", "World/Sim"] {
            file.set_section(Section::new(name, 1, marker.to_vec()))
                .unwrap();
        }
        file
    }

    fn server_file(slot: &str, tick: u64, marker: &[u8]) -> SaveFile {
        let mut file = SaveFile::new(metadata(slot, tick));
        for name in ["Meta", "World", "Players", "Items", "Intents"] {
            file.set_section(Section::new(name, 1, marker.to_vec()))
                .unwrap();
        }
        file
    }

    #[test]
    fn generation_rotation_survives_process_exit_at_publication_boundaries() {
        // A subprocess exits without cleanup. The parent reopens the same
        // directory as a fresh application, including stale .part files.
        const CHILD: &str = "GWE_SAVE_TEST_2C_CHILD";
        if let Some(root) = std::env::var_os(CHILD) {
            let mode = std::env::var("GWE_SAVE_TEST_2C_STEP").unwrap();
            let manager = SlotManager::for_appdata_kind(root, SlotKind::Client);
            let next = manager.encode_for_slot("quick", &app_file("quick", 3, b"three")).unwrap();
            match mode.as_str() {
                "temporary" => {
                    let _ = manager.write_encoded_with_hook(&next, &mut || std::process::exit(76));
                    panic!("temporary hook not reached");
                }
                "backup" => {
                    let _guard = manager.publication_guard().unwrap();
                    manager.rotate_previous("quick", &next.path, SlotKind::Client, &mut || Ok(())).unwrap();
                }
                "published" => { manager.write_encoded(&next).unwrap(); }
                _ => panic!("unexpected mode"),
            }
            std::process::exit(76);
        }
        let temp = TempDir::new("generation-crash");
        let open = || SlotManager::for_appdata_kind(&temp.0, SlotKind::Client);
        let manager = open();
        manager.save("quick", &app_file("quick", 1, b"one")).unwrap();
        manager.save("quick", &app_file("quick", 2, b"two")).unwrap();
        for (step, current, previous) in [("temporary", 2, 1), ("backup", 2, 2), ("published", 3, 2)] {
            let status = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "slot::tests::generation_rotation_survives_process_exit_at_publication_boundaries"])
                .env(CHILD, &temp.0)
                .env("GWE_SAVE_TEST_2C_STEP", step)
                .status().unwrap();
            assert_eq!(status.code(), Some(76), "{step}");
            let reopened = open();
            assert_eq!(reopened.load("quick").unwrap().metadata.tick, current);
            assert_eq!(reopened.previous_generation("QUICK").unwrap().metadata.tick, previous);
            assert_eq!(reopened.list().unwrap().len(), 1);
        }
        assert_eq!(part_files(manager.dir()).len(), 1);
        let previous = manager.previous_generation("quick").unwrap();
        let (path, raw, parsed) = manager
            .previous_generation_parsed("quick", previous.bytes.len(), &|| false)
            .unwrap();
        assert_eq!(path, previous.path);
        assert_eq!(raw, previous.bytes);
        assert_eq!(parsed.metadata.tick, previous.metadata.tick);
        assert!(manager.previous_generation_parsed("quick", raw.len() - 1, &|| false).is_err());
        fs::write(manager.path_for("quick").unwrap(), b"broken in place").unwrap();
        assert_eq!(manager.previous_generation("quick").unwrap().bytes, previous.bytes);
        assert!(manager.save("quick", &app_file("quick", 4, b"four")).is_err());
    }

    #[test]
    fn generation_verifies_synced_temp_and_protects_prior_backup_and_owner() {
        let temp = TempDir::new("generation-check");
        let manager = SlotManager::for_appdata_kind(&temp.0, SlotKind::Server);
        manager.save("auto", &server_file("auto", 1, b"one")).unwrap();
        manager.save("auto", &server_file("auto", 2, b"two")).unwrap();
        let prior = manager.previous_generation("auto").unwrap();
        let next = manager.encode_for_slot("auto", &server_file("auto", 3, b"three")).unwrap();
        assert!(manager.write_encoded_with_hook(&next, &mut || {
            let temp = part_files(manager.dir());
            fs::write(manager.dir().join(&temp[0]), b"damaged")
        }).is_err());
        assert_eq!(manager.load("auto").unwrap().metadata.tick, 2);
        assert_eq!(manager.previous_generation("auto").unwrap().metadata.tick, 1);
        let lock = manager.publication_guard().unwrap();
        assert!(manager.write_encoded(&next).is_err());
        assert!(manager.delete("auto").is_err());
        drop(lock);
        let foreign = app_file("auto", 9, b"client").encode().unwrap();
        fs::write(&prior.path, &foreign).unwrap();
        assert!(manager.write_encoded(&next).is_err());
        assert!(manager.delete("auto").is_err());
        assert_eq!(fs::read(&prior.path).unwrap(), foreign);
        assert_eq!(manager.load("auto").unwrap().metadata.tick, 2);
        fs::write(&prior.path, &prior.bytes).unwrap();
        manager.delete("auto").unwrap();
        assert!(!prior.path.exists());
        assert!(!next.path.exists());
    }

    #[test]
    fn namespaced_slots_keep_client_and_server_quick_apart_in_both_orders() {
        let temp = TempDir::new("namespaces");
        let root = &temp.0;
        let server = SlotManager::for_appdata_kind(root, SlotKind::Server);
        let client = SlotManager::for_appdata_kind(root, SlotKind::Client);
        assert_eq!(server.dir(), root.join("appdata").join("saves"));
        assert_eq!(
            client.dir(),
            root.join("appdata").join("saves").join("client")
        );
        assert_eq!(server.kind(), Some(SlotKind::Server));
        assert_eq!(client.kind(), Some(SlotKind::Client));

        // Order A: server writes `quick`, then the client writes `quick`.
        let server_a = server.save("quick", &server_file("quick", 11, b"server-A")).unwrap();
        let client_a = client.save("quick", &app_file("quick", 22, b"client-A")).unwrap();
        assert_eq!(server_a.path, root.join("appdata").join("saves").join("quick.gwesave"));
        assert_eq!(client_a.path, client.dir().join("quick.gwesave"));
        assert_ne!(server_a.path, client_a.path);
        assert_eq!(server.load("quick").unwrap().metadata.tick, 11);
        assert_eq!(server.load("quick").unwrap().section("Meta").unwrap().bytes, b"server-A");
        assert_eq!(client.load("quick").unwrap().metadata.tick, 22);
        assert_eq!(
            client.load("quick").unwrap().section("Inventory").unwrap().bytes,
            b"client-A"
        );
        assert_eq!(
            server.load_bytes("quick").unwrap(),
            fs::read(server_a.path.clone()).unwrap()
        );
        assert_eq!(
            client.load_bytes("quick").unwrap(),
            fs::read(client_a.path.clone()).unwrap()
        );

        // Order B: client writes first, then the server writes the same name.
        server.delete("quick").unwrap();
        client.delete("quick").unwrap();
        client.save("quick", &app_file("quick", 33, b"client-B")).unwrap();
        server.save("quick", &server_file("quick", 44, b"server-B")).unwrap();
        assert_eq!(server.load("quick").unwrap().metadata.tick, 44);
        assert_eq!(client.load("quick").unwrap().metadata.tick, 33);

        // Two server instances share the server namespace; a client save of
        // the same name stays in its own directory.
        let server2 = SlotManager::for_appdata_kind(root, SlotKind::Server);
        assert_eq!(server2.load("quick").unwrap().metadata.tick, 44);
        server2
            .save("autosave", &server_file("autosave", 55, b"server-auto"))
            .unwrap();
        assert_eq!(server.load("autosave").unwrap().metadata.tick, 55);
        assert!(
            matches!(
                client.load("autosave"),
                Err(SlotError::ForeignKind {
                    found: SlotKind::Server,
                    expected: SlotKind::Client,
                    ..
                })
            ),
            "the client namespace never reads a server file of the shared directory"
        );
        assert!(!client.exists("autosave").unwrap());
        // Two client instances share the client namespace.
        let client2 = SlotManager::for_appdata_kind(root, SlotKind::Client);
        assert_eq!(client2.load("quick").unwrap().metadata.tick, 33);
        client2
            .save("slot2", &app_file("slot2", 66, b"client-C"))
            .unwrap();
        assert_eq!(client.load("slot2").unwrap().metadata.tick, 66);
        assert!(matches!(
            server.load("slot2"),
            Err(SlotError::NotFound { .. })
        ));
    }

    #[test]
    fn legacy_shared_saves_are_read_by_their_kind_and_foreign_kind_is_refused() {
        let temp = TempDir::new("legacy-kind");
        let root = &temp.0;
        let shared = SlotManager::for_appdata(root);
        let app_path = shared
            .save("legacy_app", &app_file("legacy_app", 101, b"old-app"))
            .unwrap()
            .path;
        let server_path = shared
            .save("legacy_server", &server_file("legacy_server", 202, b"old-server"))
            .unwrap()
            .path;
        let app_bytes = fs::read(&app_path).unwrap();
        let server_bytes = fs::read(&server_path).unwrap();

        // Client namespace: old application save is listed and read; the old
        // server save is hidden and refused with the foreign-kind message.
        let client = SlotManager::for_appdata_kind(root, SlotKind::Client);
        let names: Vec<String> = client
            .list()
            .unwrap()
            .into_iter()
            .map(|info| info.slot)
            .collect();
        assert_eq!(names, vec!["legacy_app"]);
        assert_eq!(
            client
                .slot_files()
                .unwrap()
                .into_iter()
                .map(|(slot, _)| slot)
                .collect::<Vec<_>>(),
            vec!["legacy_app"]
        );
        assert_eq!(client.load("legacy_app").unwrap().metadata.tick, 101);
        assert!(client.exists("legacy_app").unwrap());
        assert!(!client.exists("legacy_server").unwrap());
        let error = client.load_bytes("legacy_server").unwrap_err();
        assert!(
            matches!(
                error,
                SlotError::ForeignKind {
                    found: SlotKind::Server,
                    expected: SlotKind::Client,
                    ..
                }
            ),
            "{error:?}"
        );
        assert!(error.to_string().contains("dedicated server save"), "{error}");
        assert_eq!(client.read_slot("legacy_server").unwrap_err(), error);

        // A client save of the same name goes to its own directory and never
        // touches the old shared server file.
        let saved = client
            .save("legacy_server", &app_file("legacy_server", 303, b"new-client"))
            .unwrap();
        assert_eq!(saved.path, client.dir().join("legacy_server.gwesave"));
        assert_eq!(fs::read(&server_path).unwrap(), server_bytes);
        assert_eq!(
            client.load("legacy_server").unwrap().metadata.tick,
            303,
            "the new client-namespace save shadows the legacy server name"
        );

        // Server namespace: old server save is listed and read; the old app
        // save is hidden, refused and cannot be overwritten in the shared root.
        let server = SlotManager::for_appdata_kind(root, SlotKind::Server);
        let names: Vec<String> = server
            .list()
            .unwrap()
            .into_iter()
            .map(|info| info.slot)
            .collect();
        assert_eq!(names, vec!["legacy_server"]);
        assert_eq!(server.load("legacy_server").unwrap().metadata.tick, 202);
        let error = server.load_bytes("legacy_app").unwrap_err();
        assert!(
            matches!(
                error,
                SlotError::ForeignKind {
                    found: SlotKind::Client,
                    expected: SlotKind::Server,
                    ..
                }
            ),
            "{error:?}"
        );
        assert!(error.to_string().contains("application save"), "{error}");
        assert!(server
            .load_bytes("legacy_server")
            .unwrap()
            .starts_with(&server_bytes[..8]));
        let error = server
            .save("legacy_app", &server_file("legacy_app", 404, b"new-server"))
            .unwrap_err();
        assert!(matches!(error, SlotError::ForeignKind { .. }), "{error:?}");
        assert_eq!(fs::read(&app_path).unwrap(), app_bytes, "old app save intact");
        // Deleting a foreign legacy file is refused as well.
        assert!(matches!(
            server.delete("legacy_app"),
            Err(SlotError::ForeignKind { .. })
        ));
        assert_eq!(fs::read(&app_path).unwrap(), app_bytes);
        // The untyped shared manager (tools / legacy tests) still reads both.
        assert_eq!(shared.load("legacy_app").unwrap().metadata.tick, 101);
        assert_eq!(shared.load("legacy_server").unwrap().metadata.tick, 202);
    }

    #[test]
    fn foreign_kind_file_in_own_namespace_is_never_overwritten() {
        let temp = TempDir::new("foreign-own");
        let root = &temp.0;
        let client = SlotManager::for_appdata_kind(root, SlotKind::Client);
        let client_path = client.path_for("intruder").unwrap();
        fs::create_dir_all(client_path.parent().unwrap()).unwrap();
        let foreign = server_file("intruder", 7, b"server-bytes").encode().unwrap();
        fs::write(&client_path, &foreign).unwrap();
        let error = client
            .save("intruder", &app_file("intruder", 8, b"client-bytes"))
            .unwrap_err();
        assert!(matches!(error, SlotError::ForeignKind { .. }), "{error:?}");
        assert_eq!(fs::read(&client_path).unwrap(), foreign);
        assert!(matches!(
            client.load_bytes("intruder"),
            Err(SlotError::ForeignKind { .. })
        ));

        let server = SlotManager::for_appdata_kind(root, SlotKind::Server);
        let server_path = server.path_for("intruder").unwrap();
        fs::create_dir_all(server_path.parent().unwrap()).unwrap();
        let foreign = app_file("intruder", 9, b"app-bytes").encode().unwrap();
        fs::write(&server_path, &foreign).unwrap();
        let error = server
            .save("intruder", &server_file("intruder", 10, b"server-bytes"))
            .unwrap_err();
        assert!(matches!(error, SlotError::ForeignKind { .. }), "{error:?}");
        assert_eq!(fs::read(&server_path).unwrap(), foreign);
    }

    fn part_files(dir: &Path) -> Vec<String> {
        fs::read_dir(dir)
            .map(|entries| {
                entries
                    .filter_map(|entry| entry.ok())
                    .filter(|entry| {
                        entry.path().extension().and_then(|e| e.to_str()) == Some("part")
                    })
                    .map(|entry| entry.file_name().to_string_lossy().into_owned())
                    .collect()
            })
            .unwrap_or_default()
    }

    #[test]
    fn uncertain_existing_file_is_never_replaced_or_deleted() {
        // Plan 70 S1 matrix: a free foreign file, a corrupt container, an
        // ambiguous container and a non-file entry all block `save` and
        // `delete`, and the existing bytes stay intact.
        let temp = TempDir::new("s1-matrix");
        let root = &temp.0;
        let client = SlotManager::for_appdata_kind(root, SlotKind::Client);
        let server = SlotManager::for_appdata_kind(root, SlotKind::Server);
        let path = client.path_for("free").unwrap();
        fs::create_dir_all(path.parent().unwrap()).unwrap();

        // 1. Free file of the other kind: incompatible, refused.
        let foreign = server_file("free", 1, b"server-free").encode().unwrap();
        fs::write(&path, &foreign).unwrap();
        let error = client
            .save("free", &app_file("free", 2, b"client-free"))
            .unwrap_err();
        assert!(matches!(error, SlotError::ForeignKind { .. }), "{error:?}");
        assert_eq!(fs::read(&path).unwrap(), foreign);
        assert!(matches!(
            client.delete("free"),
            Err(SlotError::ForeignKind { .. })
        ));
        assert_eq!(fs::read(&path).unwrap(), foreign);

        // 2. Corrupt container: the error names corruption, bytes stay.
        let trash = b"not a save container at all".to_vec();
        fs::write(&path, &trash).unwrap();
        let error = client
            .save("free", &app_file("free", 3, b"client-free"))
            .unwrap_err();
        match &error {
            SlotError::UnknownKind {
                reason: FileUncertainty::Corrupt { message },
                ..
            } => assert!(message.contains("magic"), "{message}"),
            other => panic!("expected a corrupt uncertainty, got {other:?}"),
        }
        assert!(error.to_string().contains("corrupt"), "{error}");
        let error = client.delete("free").unwrap_err();
        assert!(
            matches!(
                error,
                SlotError::UnknownKind {
                    reason: FileUncertainty::Corrupt { .. },
                    ..
                }
            ),
            "{error:?}"
        );
        assert_eq!(fs::read(&path).unwrap(), trash);

        // 3. Valid container whose sections identify no kind: ambiguous.
        let ambiguous = SaveFile::new(metadata("free", 4)).encode().unwrap();
        fs::write(&path, &ambiguous).unwrap();
        let error = client
            .save("free", &app_file("free", 5, b"client-free"))
            .unwrap_err();
        assert!(
            matches!(
                error,
                SlotError::UnknownKind {
                    reason: FileUncertainty::AmbiguousFormat,
                    ..
                }
            ),
            "{error:?}"
        );
        assert!(error.to_string().contains("ambiguous"), "{error}");
        assert_eq!(fs::read(&path).unwrap(), ambiguous);
        assert!(matches!(
            client.delete("free"),
            Err(SlotError::UnknownKind {
                reason: FileUncertainty::AmbiguousFormat,
                ..
            })
        ));
        assert_eq!(fs::read(&path).unwrap(), ambiguous);

        // 4. Not a regular file: a directory at the slot path.
        fs::remove_file(&path).unwrap();
        fs::create_dir(&path).unwrap();
        let error = client
            .save("free", &app_file("free", 6, b"client-free"))
            .unwrap_err();
        assert!(
            matches!(
                error,
                SlotError::UnknownKind {
                    reason: FileUncertainty::NotAFile,
                    ..
                }
            ),
            "{error:?}"
        );
        assert!(error.to_string().contains("not a regular file"), "{error}");
        assert!(path.is_dir(), "the directory is left alone");
        assert!(matches!(
            client.delete("free"),
            Err(SlotError::UnknownKind {
                reason: FileUncertainty::NotAFile,
                ..
            })
        ));
        assert!(path.is_dir());

        // 5. After the obstruction is gone the slot is free again: a save of
        //    this kind succeeds and a foreign file is still refused.
        fs::remove_dir(&path).unwrap();
        client
            .save("free", &app_file("free", 7, b"client-free"))
            .unwrap();
        assert_eq!(client.load("free").unwrap().metadata.tick, 7);
        // A same-kind save replaces a same-kind file through the rename.
        client
            .save("free", &app_file("free", 8, b"client-free"))
            .unwrap();
        assert_eq!(client.load("free").unwrap().metadata.tick, 8);
        client.delete("free").unwrap();
        assert!(matches!(
            client.delete("free"),
            Err(SlotError::NotFound { .. })
        ));

        // 6. The same matrix on the shared (server namespace) directory.
        let server_path = server.path_for("quick").unwrap();
        fs::create_dir_all(server_path.parent().unwrap()).unwrap();
        fs::write(&server_path, b"garbage").unwrap();
        let error = server
            .save("quick", &server_file("quick", 9, b"server-quick"))
            .unwrap_err();
        assert!(
            matches!(
                error,
                SlotError::UnknownKind {
                    reason: FileUncertainty::Corrupt { .. },
                    ..
                }
            ),
            "{error:?}"
        );
        assert_eq!(fs::read(&server_path).unwrap(), b"garbage");
        assert!(matches!(
            server.delete("quick"),
            Err(SlotError::UnknownKind {
                reason: FileUncertainty::Corrupt { .. },
                ..
            })
        ));
        assert_eq!(fs::read(&server_path).unwrap(), b"garbage");
        // A corrupt file is refused for both operations; removing it out of
        // band frees the path again.
        fs::remove_file(&server_path).unwrap();
        server
            .save("quick", &server_file("quick", 10, b"server-quick"))
            .unwrap();
        assert_eq!(server.load("quick").unwrap().metadata.tick, 10);
        assert!(part_files(client.dir()).is_empty());
        assert!(part_files(server.dir()).is_empty());
    }

    #[cfg(windows)]
    #[test]
    fn busy_file_blocks_save_and_delete_until_the_holder_closes_it() {
        // Plan 70 S1 review matrix: the foreign file is held open without
        // shared read, so re-reading the existing bytes fails with a sharing
        // violation. Both save and delete are refused while the kind cannot
        // be verified, and the file is intact once the holder lets go.
        use std::os::windows::fs::OpenOptionsExt;

        let temp = TempDir::new("s1-busy");
        let root = &temp.0;
        let client = SlotManager::for_appdata_kind(root, SlotKind::Client);
        let path = client.path_for("held").unwrap();
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let foreign = server_file("held", 1, b"server-held").encode().unwrap();
        fs::write(&path, &foreign).unwrap();

        let holder = fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(&path)
            .unwrap();
        assert!(
            fs::read(&path).is_err(),
            "the test needs a failing read of the held file"
        );

        let error = client
            .save("held", &app_file("held", 2, b"client-held"))
            .unwrap_err();
        assert!(
            matches!(
                error,
                SlotError::UnknownKind {
                    reason: FileUncertainty::Busy { .. },
                    ..
                }
            ),
            "{error:?}"
        );
        assert!(error.to_string().contains("busy"), "{error}");
        let error = client.delete("held").unwrap_err();
        assert!(
            matches!(
                error,
                SlotError::UnknownKind {
                    reason: FileUncertainty::Busy { .. },
                    ..
                }
            ),
            "{error:?}"
        );
        assert!(part_files(client.dir()).is_empty(), "no temp file left");

        // The holder closes: the file is intact and now refused as foreign.
        drop(holder);
        assert_eq!(fs::read(&path).unwrap(), foreign);
        assert!(matches!(
            client.save("held", &app_file("held", 3, b"client-held")),
            Err(SlotError::ForeignKind { .. })
        ));
        assert!(matches!(
            client.delete("held"),
            Err(SlotError::ForeignKind { .. })
        ));
        assert_eq!(fs::read(&path).unwrap(), foreign);

        // A same-kind file is likewise protected while it is held and can be
        // replaced after the lock is released.
        let own = app_file("held", 4, b"client-held").encode().unwrap();
        fs::write(&path, &own).unwrap();
        let holder = fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(&path)
            .unwrap();
        assert!(matches!(
            client.save("held", &app_file("held", 5, b"client-held")),
            Err(SlotError::UnknownKind {
                reason: FileUncertainty::Busy { .. },
                ..
            })
        ));
        assert!(matches!(
            client.delete("held"),
            Err(SlotError::UnknownKind {
                reason: FileUncertainty::Busy { .. },
                ..
            })
        ));
        drop(holder);
        assert_eq!(fs::read(&path).unwrap(), own);
        client
            .save("held", &app_file("held", 6, b"client-held"))
            .unwrap();
        assert_eq!(client.load("held").unwrap().metadata.tick, 6);
    }

    #[test]
    fn owner_check_runs_again_on_retry_and_right_before_publish() {
        // Plan 70 S1: the owner check covers a retry after an error and a
        // file changed between the first check and the rename.
        let temp = TempDir::new("s1-reverify");
        let root = &temp.0;
        let client = SlotManager::for_appdata_kind(root, SlotKind::Client);
        client
            .save("slot", &app_file("slot", 1, b"first"))
            .unwrap();
        let path = client.path_for("slot").unwrap();
        let first = fs::read(&path).unwrap();

        // A failure after the temporary file was written leaves the slot.
        let enc = client
            .encode_for_slot("slot", &app_file("", 2, b"second"))
            .unwrap();
        let error = client
            .write_encoded_with_hook(&enc, &mut || {
                Err(std::io::Error::new(
                    std::io::ErrorKind::Other,
                    "simulated rename failure",
                ))
            })
            .unwrap_err();
        assert!(matches!(error, SlotError::Io { .. }), "{error:?}");
        assert_eq!(fs::read(&path).unwrap(), first);
        assert!(part_files(client.dir()).is_empty());

        // The retry re-verifies the owner: a foreign file that took the path
        // in the meantime is not overwritten.
        let foreign = server_file("slot", 3, b"server").encode().unwrap();
        fs::write(&path, &foreign).unwrap();
        let error = client.write_encoded(&enc).unwrap_err();
        assert!(matches!(error, SlotError::ForeignKind { .. }), "{error:?}");
        assert_eq!(fs::read(&path).unwrap(), foreign);
        // An unverifiable file (corrupt) is refused on the retry as well.
        fs::write(&path, b"corrupt").unwrap();
        let error = client.write_encoded(&enc).unwrap_err();
        assert!(
            matches!(
                error,
                SlotError::UnknownKind {
                    reason: FileUncertainty::Corrupt { .. },
                    ..
                }
            ),
            "{error:?}"
        );
        assert_eq!(fs::read(&path).unwrap(), b"corrupt");
        assert!(part_files(client.dir()).is_empty());

        // A writer that swaps the target inside the `before_rename` hook is
        // caught by the verification right before the rename.
        fs::remove_file(&path).unwrap();
        client
            .save("slot", &app_file("slot", 4, b"own"))
            .unwrap();
        let enc = client
            .encode_for_slot("slot", &app_file("", 5, b"next"))
            .unwrap();
        let racer = server_file("slot", 6, b"racer").encode().unwrap();
        let hook_path = path.clone();
        let hook_bytes = racer.clone();
        let error = client
            .write_encoded_with_hook(&enc, &mut || {
                fs::write(&hook_path, &hook_bytes).map_err(|error| {
                    std::io::Error::new(std::io::ErrorKind::Other, error.to_string())
                })
            })
            .unwrap_err();
        assert!(matches!(error, SlotError::ForeignKind { .. }), "{error:?}");
        assert_eq!(fs::read(&path).unwrap(), racer, "the racer's file stays");
        assert!(part_files(client.dir()).is_empty(), "temp file removed");

        // Once the path is ours again the same call publishes the new bytes.
        fs::remove_file(&path).unwrap();
        let info = client.write_encoded(&enc).unwrap();
        assert_eq!(info.size, enc.bytes.len() as u64);
        assert_eq!(client.load("slot").unwrap().metadata.tick, 5);
    }

    #[test]
    fn inherited_legacy_save_needs_an_explicit_source_to_be_deleted() {
        // Plan 70 S2: after the own version is deleted, a repeated delete
        // must not silently fall back to the inherited shared file.
        let temp = TempDir::new("s2-source");
        let root = &temp.0;
        let shared = SlotManager::for_appdata(root);
        let legacy_path = shared
            .save("anchor", &app_file("anchor", 4, b"legacy-old"))
            .unwrap()
            .path;
        let legacy_bytes = fs::read(&legacy_path).unwrap();
        let foreign_path = shared
            .save("foreign", &server_file("foreign", 1, b"server"))
            .unwrap()
            .path;
        let foreign_bytes = fs::read(&foreign_path).unwrap();

        let client = SlotManager::for_appdata_kind(root, SlotKind::Client);
        // A new local version shadows the inherited save, then is deleted.
        client
            .save("anchor", &app_file("anchor", 5, b"legacy-new"))
            .unwrap();
        client.delete("anchor").unwrap();
        // The inherited save is visible again as its own entry with the
        // legacy source (plan 70 S2 policy: shown separately, explicit import).
        let listed = client.list().unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].slot, "anchor");
        assert_eq!(listed[0].metadata.as_ref().unwrap().tick, 4);
        assert!(client.exists("anchor").unwrap());
        // A repeated delete refuses instead of removing it implicitly.
        let error = client.delete("anchor").unwrap_err();
        assert!(matches!(error, SlotError::LegacyOnly { .. }), "{error:?}");
        assert!(
            error.to_string().contains("explicit source choice"),
            "{error}"
        );
        assert_eq!(fs::read(&legacy_path).unwrap(), legacy_bytes);
        // A foreign legacy file is still reported as incompatible.
        assert!(matches!(
            client.delete("foreign"),
            Err(SlotError::ForeignKind {
                found: SlotKind::Server,
                ..
            })
        ));
        assert_eq!(fs::read(&foreign_path).unwrap(), foreign_bytes);

        // Deleting from the explicitly chosen source works once.
        client.delete_source("anchor", SlotSource::Legacy).unwrap();
        assert!(!legacy_path.exists());
        assert!(matches!(
            client.delete_source("anchor", SlotSource::Legacy),
            Err(SlotError::NotFound { .. })
        ));
        assert!(matches!(
            client.delete_source("anchor", SlotSource::Own),
            Err(SlotError::NotFound { .. })
        ));
        assert!(matches!(
            client.delete_source("foreign", SlotSource::Legacy),
            Err(SlotError::ForeignKind { .. })
        ));
        assert_eq!(fs::read(&foreign_path).unwrap(), foreign_bytes);

        // The server namespace has no legacy source at all.
        let server = SlotManager::for_appdata_kind(root, SlotKind::Server);
        assert!(matches!(
            server.delete_source("foreign", SlotSource::Legacy),
            Err(SlotError::NotFound { .. })
        ));
        assert_eq!(fs::read(&foreign_path).unwrap(), foreign_bytes);
    }

    #[test]
    fn slot_resolution_is_case_insensitive_and_lists_the_legacy_source_separately() {
        // Plan 70 S2: one case-insensitive key per slot, the on-disk spelling
        // as the display name and the source directory; an inherited legacy
        // save is listed as its own entry with `SlotSource::Legacy`.
        let temp = TempDir::new("s2-resolve");
        let root = &temp.0;
        let shared = SlotManager::for_appdata(root);
        let legacy_path = shared
            .save("anchor", &app_file("anchor", 4, b"legacy-old"))
            .unwrap()
            .path;
        let legacy_bytes = fs::read(&legacy_path).unwrap();
        let client = SlotManager::for_appdata_kind(root, SlotKind::Client);

        // Resolution before the own version exists: the legacy entry, key and
        // display name independent of the requested letter case.
        let resolved = client.resolve("AnChOr").unwrap();
        assert_eq!(resolved.key, "anchor");
        assert_eq!(resolved.name, "anchor");
        assert_eq!(resolved.source, SlotSource::Legacy);
        assert_eq!(client.load("ANCHOR").unwrap().metadata.tick, 4);

        // A name that differs only in case from the inherited file is refused
        // before anything is written or overwritten.
        let error = client
            .save("Anchor", &app_file("Anchor", 9, b"own"))
            .unwrap_err();
        assert!(
            matches!(
                &error,
                SlotError::CaseCollision {
                    existing,
                    source: SlotSource::Legacy,
                    ..
                } if existing == "anchor"
            ),
            "{error:?}"
        );
        assert!(error.to_string().contains("legacy"), "{error}");
        assert_eq!(fs::read(&legacy_path).unwrap(), legacy_bytes);
        assert!(!client.dir().join("Anchor.gwesave").exists());

        // The exact spelling of the legacy save becomes the own version; the
        // inherited file stays untouched and is listed as a second entry.
        let own = client
            .save("anchor", &app_file("anchor", 5, b"own-new"))
            .unwrap();
        assert_eq!(own.path, client.dir().join("anchor.gwesave"));
        assert_eq!(fs::read(&legacy_path).unwrap(), legacy_bytes);
        let listed = client.list().unwrap();
        assert_eq!(listed.len(), 2, "{listed:?}");
        assert_eq!(
            (listed[0].slot.as_str(), listed[0].source),
            ("anchor", SlotSource::Own)
        );
        assert_eq!(listed[0].metadata.as_ref().unwrap().tick, 5);
        assert_eq!(
            (listed[1].slot.as_str(), listed[1].source),
            ("anchor", SlotSource::Legacy)
        );
        assert_eq!(listed[1].metadata.as_ref().unwrap().tick, 4);
        let entries = client.slot_entries().unwrap();
        assert_eq!(
            entries
                .iter()
                .map(|(resolved, path)| (
                    resolved.key.as_str(),
                    resolved.name.as_str(),
                    resolved.source,
                    path.clone()
                ))
                .collect::<Vec<_>>(),
            vec![
                ("anchor", "anchor", SlotSource::Own, own.path.clone()),
                ("anchor", "anchor", SlotSource::Legacy, legacy_path.clone()),
            ]
        );
        // A case variant of the own version is refused as well.
        let error = client
            .save("ANCHOR", &app_file("ANCHOR", 6, b"x"))
            .unwrap_err();
        assert!(
            matches!(
                error,
                SlotError::CaseCollision {
                    source: SlotSource::Own,
                    ..
                }
            ),
            "{error:?}"
        );
        // Reading resolves the spelling: own first, an explicit source always
        // reads that source entry.
        assert_eq!(client.load("aNcHoR").unwrap().metadata.tick, 5);
        let (legacy_info, legacy_file) = client
            .read_slot_source("ANCHOR", SlotSource::Legacy)
            .unwrap();
        assert_eq!(legacy_info.source, SlotSource::Legacy);
        assert_eq!(legacy_info.slot, "anchor");
        assert_eq!(legacy_info.metadata.unwrap().tick, 4);
        assert_eq!(legacy_file.unwrap().metadata.tick, 4);
        assert_eq!(
            client.load_bytes_source("Anchor", SlotSource::Legacy).unwrap(),
            legacy_bytes
        );

        // Deleting the case variant removes the own file, not the legacy one.
        client.delete("AnChOr").unwrap();
        assert!(!own.path.exists());
        assert_eq!(fs::read(&legacy_path).unwrap(), legacy_bytes);
        assert_eq!(client.resolve("anchor").unwrap().source, SlotSource::Legacy);
        assert!(client.exists("ANCHOR").unwrap());
        // A repeated delete needs the explicit source.
        let error = client.delete("ANCHOR").unwrap_err();
        assert!(matches!(error, SlotError::LegacyOnly { .. }), "{error:?}");
        assert_eq!(fs::read(&legacy_path).unwrap(), legacy_bytes);
        client.delete_source("Anchor", SlotSource::Legacy).unwrap();
        assert!(!legacy_path.exists());
        assert!(!client.exists("anchor").unwrap());
    }

    // ---- Plan 94A S3: exclusive temporary file, own cleanup, directory sync ----

    #[test]
    fn an_existing_candidate_temp_name_is_never_reused_or_removed() {
        // Plan 94 S3: the temporary file is created exclusively; a foreign
        // file that already carries a candidate `.part` name is skipped (the
        // next name is tried) and stays byte-for-byte intact.
        let temp = TempDir::new("s3-candidate");
        let dir = &temp.0;
        fs::create_dir_all(dir).unwrap();
        let target = dir.join("slot.gwesave");
        let pid = std::process::id();
        let candidate = |index: u64| dir.join(format!(".slot.gwesave.{pid}.{index}.part"));
        let first = 7_000_000;
        let foreign_one = b"foreign one".to_vec();
        let foreign_two = b"foreign two".to_vec();
        fs::write(candidate(first), &foreign_one).unwrap();
        fs::write(candidate(first + 1), &foreign_two).unwrap();

        let (created, mut file) = create_temp_file(dir, &target, first).unwrap();
        assert_eq!(created, candidate(first + 2), "the first free name is used");
        file.write_all(b"own bytes").unwrap();
        drop(file);
        assert_eq!(fs::read(candidate(first)).unwrap(), foreign_one);
        assert_eq!(fs::read(candidate(first + 1)).unwrap(), foreign_two);

        // Every candidate name taken: the creation fails without touching any
        // of the foreign files.
        let base = 8_000_000;
        for offset in 0..TEMP_NAME_ATTEMPTS {
            fs::write(candidate(base + offset), b"occupied").unwrap();
        }
        let error = create_temp_file(dir, &target, base).unwrap_err();
        assert!(
            matches!(
                error,
                SlotError::Io {
                    kind: std::io::ErrorKind::AlreadyExists,
                    ..
                }
            ),
            "{error:?}"
        );
        for offset in 0..TEMP_NAME_ATTEMPTS {
            assert_eq!(
                fs::read(candidate(base + offset)).unwrap(),
                b"occupied",
                "candidate {} must stay intact",
                base + offset
            );
        }
    }

    #[test]
    fn a_save_next_to_foreign_part_files_leaves_every_foreign_file_intact() {
        // Plan 94 S3 (the review's `s_collision` case): foreign `.part` files
        // that happen to carry the candidate names of this save are never
        // truncated or deleted, and the save itself still succeeds.
        let temp = TempDir::new("s3-collision-save");
        let root = &temp.0;
        let client = SlotManager::for_appdata_kind(root, SlotKind::Client);
        fs::create_dir_all(client.dir()).unwrap();
        let path = client.path_for("collusion").unwrap();
        let name = path.file_name().unwrap().to_str().unwrap().to_owned();
        let pid = std::process::id();
        // The global counter is shared with other tests, so every other
        // candidate name is occupied: whichever name this save starts at, it
        // hits at least one foreign file (and a free name right after it).
        let base = TEMP_COUNTER.load(Ordering::Relaxed);
        let mut foreign = Vec::new();
        for offset in (0..2 * TEMP_NAME_ATTEMPTS).step_by(2) {
            let candidate = client
                .dir()
                .join(format!(".{name}.{pid}.{}.part", base + offset));
            fs::write(&candidate, b"foreign").unwrap();
            foreign.push(candidate);
        }
        client
            .save("collusion", &app_file("collusion", 1, b"body"))
            .unwrap();
        for candidate in &foreign {
            assert_eq!(
                fs::read(candidate).unwrap(),
                b"foreign",
                "foreign file {} must stay intact",
                candidate.display()
            );
        }
        assert_eq!(client.load("collusion").unwrap().metadata.tick, 1);
    }

    #[test]
    fn a_failed_rename_removes_only_the_created_temp_and_keeps_the_target() {
        // Plan 94 S3: a rename that fails (the target is a directory) removes
        // the temporary file this call created, leaves the target untouched
        // and does not leave a `.part` file behind. The manager is untyped so
        // the owner pre-check does not refuse the write earlier.
        let temp = TempDir::new("s3-rename");
        let slots = temp.saves();
        slots.ensure_dir().unwrap();
        let path = slots.path_for("blocked").unwrap();
        fs::create_dir(&path).unwrap();
        fs::write(path.join("inner.txt"), b"target is a directory").unwrap();
        let encoded = slots
            .encode_for_slot("blocked", &file_for("", 1, &[1, 2, 3]))
            .unwrap();
        let error = slots.write_encoded(&encoded).unwrap_err();
        assert!(matches!(error, SlotError::Io { .. }), "{error:?}");
        assert!(path.is_dir(), "the target is left as it was");
        assert_eq!(fs::read(path.join("inner.txt")).unwrap(), b"target is a directory");
        assert!(
            part_files(slots.dir()).is_empty(),
            "the created temporary file is removed"
        );
    }

    #[test]
    fn directory_sync_is_checked_and_its_failure_is_reported_as_unconfirmed() {
        // Plan 94 S3: after the rename the directory entry is synced on Unix
        // and a failure of that step is a typed error, not ignored. On the
        // other platforms the rename alone is durable and the helper is a
        // no-op.
        let temp = TempDir::new("s3-dir-sync");
        fs::create_dir_all(&temp.0).unwrap();
        let target = temp.0.join("slot.gwesave");
        assert!(
            sync_parent_dir(&temp.0, &target).is_ok(),
            "an existing directory can be synced"
        );
        let missing = temp.0.join("missing");
        let result = sync_parent_dir(&missing, &target);
        #[cfg(unix)]
        {
            let error = result.unwrap_err();
            assert!(
                matches!(error, SlotError::PublishedUnconfirmed { .. }),
                "{error:?}"
            );
            let text = error.to_string();
            assert!(text.contains("was replaced"), "{text}");
            assert!(text.contains("not repeated"), "{text}");
        }
        #[cfg(not(unix))]
        {
            assert!(result.is_ok(), "the rename alone is durable here");
        }
    }

    #[test]
    fn write_file_atomic_replaces_a_raw_file_and_keeps_a_failed_target() {
        // Plan 94 S3: the raw-snapshot helper (`gwe-headless --save`) replaces
        // the file through a temporary file and only removes the temporary
        // file it created.
        let temp = TempDir::new("s3-raw");
        let dir = &temp.0;
        fs::create_dir_all(dir).unwrap();
        let path = dir.join("snapshot.gwesnap");
        fs::write(&path, b"previous").unwrap();
        write_file_atomic(&path, b"next").unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"next");
        assert!(part_files(dir).is_empty(), "the temporary file is renamed away");

        // A directory at the target path makes the rename fail: the target is
        // untouched and only the created temporary file is removed.
        let blocked = dir.join("blocked.gwesnap");
        fs::create_dir(&blocked).unwrap();
        let error = write_file_atomic(&blocked, b"never").unwrap_err();
        assert!(matches!(error, SlotError::Io { .. }), "{error:?}");
        assert!(blocked.is_dir());
        assert!(part_files(dir).is_empty());
        // A missing parent directory is an error, not a partial file.
        let missing = dir.join("missing").join("snapshot.gwesnap");
        assert!(write_file_atomic(&missing, b"never").is_err());
    }

    // ---- Plan 94B F3: size limit checked before the file is read ----

    #[test]
    fn a_bounded_read_refuses_an_oversized_file_and_accepts_the_exact_limit() {
        let temp = TempDir::new("f3-limit");
        let dir = &temp.0;
        fs::create_dir_all(dir).unwrap();
        let path = dir.join("data.bin");
        fs::write(&path, vec![7u8; 100]).unwrap();

        // Over the limit: refused from the metadata, before anything is read.
        let error = read_file_limited(&path, 64).unwrap_err();
        assert!(
            matches!(
                error,
                ReadLimitError::TooLarge { len: 100, max: 64 }
            ),
            "{:?}",
            error.message()
        );
        // Equal to the limit: read in full.
        let bytes = read_file_limited(&path, 100).unwrap();
        assert_eq!(bytes.len(), 100);
        assert!(bytes.iter().all(|byte| *byte == 7));
        // An empty file and a missing file keep their own outcomes.
        let empty = dir.join("empty.bin");
        fs::write(&empty, b"").unwrap();
        assert!(read_file_limited(&empty, 0).unwrap().is_empty());
        let missing = dir.join("absent.bin");
        assert!(matches!(
            read_file_limited(&missing, 16),
            Err(ReadLimitError::Io(error)) if error.kind() == std::io::ErrorKind::NotFound
        ));
    }

    #[test]
    fn cancelled_chunked_read_stops_before_the_next_chunk() {
        let data = vec![3; 256 * 1024];
        let mut reader = std::io::Cursor::new(&data);
        let calls = std::cell::Cell::new(0);
        let result = read_stream_checked(&mut reader, data.len() as u64, data.len(), &|| {
            calls.set(calls.get() + 1);
            calls.get() == 3
        });
        assert!(matches!(result, Err(ReadLimitError::Io(_))));
        assert_eq!(reader.position(), 64 * 1024);
    }

    #[test]
    fn a_bounded_read_refuses_a_file_that_grows_past_the_limit_while_reading() {
        // Plan 94B F3 race: the metadata promised 4 bytes, the stream delivers
        // 10. Within the limit the bytes are read; past the limit the read is
        // refused instead of growing without bound.
        let stream = |len: usize| std::io::Cursor::new(vec![3u8; len]);
        let bytes = read_stream_limited(stream(10), 4, 16).unwrap();
        assert_eq!(bytes, vec![3u8; 10], "growth within the limit is accepted");
        let error = read_stream_limited(stream(10), 4, 8).unwrap_err();
        assert!(
            matches!(error, ReadLimitError::TooLarge { max: 8, .. }),
            "{:?}",
            error.message()
        );
        // The stream shrunk after the metadata check: the actual bytes win.
        let bytes = read_stream_limited(stream(2), 4, 16).unwrap();
        assert_eq!(bytes.len(), 2);
    }

    #[test]
    fn a_slot_over_the_file_size_limit_is_refused_without_reading_it() {
        // Plan 94B F3: a slot file larger than `MAX_FILE_BYTES` is refused from
        // its metadata (the sparse file is never read or allocated in memory);
        // it is listed and readable as a corrupt slot, and replacing or
        // deleting it stays refused (plan 70 S1).
        let temp = TempDir::new("f3-oversize-slot");
        // Kind-scoped manager: replacing or deleting an existing file is
        // refused when its kind cannot be verified (plan 70 S1).
        let slots = SlotManager::for_appdata_kind(&temp.0, SlotKind::Client);
        slots.ensure_dir().unwrap();
        let path = slots.path_for("huge").unwrap();
        let file = fs::File::create(&path).unwrap();
        let oversized = MAX_FILE_BYTES as u64 + 1;
        file.set_len(oversized).unwrap();
        drop(file);

        let error = slots.load_bytes("huge").unwrap_err();
        assert!(
            matches!(
                &error,
                SlotError::Save(SaveError::FileTooLarge { len, max })
                    if *max == MAX_FILE_BYTES && *len as u64 == oversized
            ),
            "{error:?}"
        );
        assert!(matches!(
            slots.load("huge"),
            Err(SlotError::Save(SaveError::FileTooLarge { .. }))
        ));

        // `read_slot` and `list` report it like a corrupt slot with its size.
        let (info, parsed) = slots.read_slot("huge").unwrap();
        assert!(parsed.is_none());
        assert!(info.metadata.is_none());
        assert_eq!(info.size, oversized);
        let text = info.error.unwrap();
        assert!(text.contains("maximum"), "{text}");
        let listed = slots.list().unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].size, oversized);
        assert!(listed[0].metadata.is_none());
        assert!(!listed[0].is_valid());

        // The oversized file cannot be replaced or deleted.
        let error = slots
            .save("huge", &file_for("huge", 1, &[1, 2, 3]))
            .unwrap_err();
        assert!(
            matches!(
                error,
                SlotError::UnknownKind {
                    reason: FileUncertainty::Corrupt { .. },
                    ..
                }
            ),
            "{error:?}"
        );
        assert!(matches!(
            slots.delete("huge"),
            Err(SlotError::UnknownKind {
                reason: FileUncertainty::Corrupt { .. },
                ..
            })
        ));
        assert_eq!(fs::metadata(&path).unwrap().len(), oversized);
        assert!(part_files(slots.dir()).is_empty());
    }
}
