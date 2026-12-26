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
//! # Atomic write
//!
//! [`SlotManager::save`] encodes the [`SaveFile`] first (an encode error
//! leaves the directory untouched), then writes the bytes to a temporary
//! `.part` file in the same directory, `fsync`s it and renames it over the
//! target. On Windows the rename replaces an existing file; on any failure
//! the temporary file is removed and a previously existing slot stays
//! intact.
//!
//! # Listing
//!
//! [`SlotManager::list`] scans the directory for `*.gwesave` files and parses
//! each header, returning [`SlotInfo`] sorted by slot name. A corrupt or
//! truncated slot is still listed, with `metadata = None` and a readable
//! `error` (it never makes the whole listing fail). Temporary `.part` files
//! are ignored.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use crate::container::{SaveFile, SaveMetadata};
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

/// Kind of an existing slot file, when it parses and its sections identify one.
fn kind_of_file(path: &Path) -> Option<SlotKind> {
    let bytes = fs::read(path).ok()?;
    let file = SaveFile::parse(&bytes).ok()?;
    classify_save(&file)
}

fn foreign_kind(slot: &str, path: &Path, found: SlotKind, expected: SlotKind) -> SlotError {
    SlotError::ForeignKind {
        slot: slot.to_owned(),
        path: path.display().to_string(),
        found,
        expected,
    }
}

/// Refuses a target file of the other kind before it is replaced or removed.
fn check_file_kind(slot: &str, path: &Path, expected: SlotKind) -> Result<(), SlotError> {
    match kind_of_file(path) {
        Some(found) if found != expected => Err(foreign_kind(slot, path, found, expected)),
        _ => Ok(()),
    }
}

/// Refuses already-read bytes of the other kind before they are used.
fn check_bytes_kind(
    slot: &str,
    path: &Path,
    bytes: &[u8],
    expected: SlotKind,
) -> Result<(), SlotError> {
    let Ok(file) = SaveFile::parse(bytes) else {
        // Corrupt container: the caller reports the parse error as before.
        return Ok(());
    };
    match classify_save(&file) {
        Some(found) if found != expected => Err(foreign_kind(slot, path, found, expected)),
        _ => Ok(()),
    }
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

/// Entry of [`SlotManager::list`].
///
/// `metadata` is `Some` for a valid slot; a corrupt or truncated file is
/// still listed with `metadata = None` and the parse error in `error`.
#[derive(Clone, Debug, PartialEq)]
pub struct SlotInfo {
    /// Slot name (file stem).
    pub slot: String,
    /// Full path of the slot file.
    pub path: PathBuf,
    /// File size in bytes.
    pub size: u64,
    /// Parsed metadata, when the file is a valid save.
    pub metadata: Option<SaveMetadata>,
    /// Parse error, when the file is not a valid save.
    pub error: Option<String>,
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

    /// Creates the slot directory when it does not exist yet.
    pub fn ensure_dir(&self) -> Result<(), SlotError> {
        fs::create_dir_all(&self.dir).map_err(|error| io_error(&self.dir, error))
    }

    /// `true` when `slot` exists on disk in this namespace (a legacy shared
    /// file counts only when it is not of the other kind).
    pub fn exists(&self, slot: &str) -> Result<bool, SlotError> {
        let path = self.path_for(slot)?;
        if path.is_file() {
            return Ok(match self.kind {
                Some(kind) => match kind_of_file(&path) {
                    Some(found) => found == kind,
                    None => true,
                },
                None => true,
            });
        }
        if let Some(legacy) = self.legacy_path_for(slot)? {
            if legacy.is_file() {
                return Ok(match self.kind {
                    Some(kind) => kind_of_file(&legacy) == Some(kind),
                    None => true,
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
    pub fn encode_for_slot(&self, slot: &str, save: &SaveFile) -> Result<EncodedSlot, SlotError> {
        validate_slot_name(slot)?;
        let path = self.path_for(slot)?;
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
    pub fn write_encoded_with_hook(
        &self,
        encoded: &EncodedSlot,
        before_rename: &mut dyn FnMut() -> Result<(), std::io::Error>,
    ) -> Result<SlotInfo, SlotError> {
        validate_slot_name(&encoded.slot)?;
        let path = self.path_for(&encoded.slot)?;
        // Plan 67 Q1: a kind-scoped namespace never overwrites a file of the
        // other kind left in its directory (e.g. a legacy application save in
        // the shared root next to a server save of the same name).
        if let Some(expected) = self.kind {
            if path.is_file() {
                check_file_kind(&encoded.slot, &path, expected)?;
            }
        }
        self.ensure_dir()?;
        self.write_atomic(&path, &encoded.bytes, before_rename)?;
        Ok(SlotInfo {
            slot: encoded.slot.clone(),
            path,
            size: encoded.bytes.len() as u64,
            metadata: Some(encoded.metadata.clone()),
            error: None,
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
        let bytes = self.load_bytes(slot)?;
        Ok(SaveFile::parse(&bytes)?)
    }

    /// Reads the raw bytes of the slot `slot` without parsing them.
    ///
    /// A kind-scoped manager reads its own directory first and then the
    /// legacy shared directory (client namespace only); bytes of the other
    /// kind are refused before they reach a parser / fingerprint check.
    pub fn load_bytes(&self, slot: &str) -> Result<Vec<u8>, SlotError> {
        let own = self.path_for(slot)?;
        let (path, bytes) = match fs::read(&own) {
            Ok(bytes) => (own, bytes),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                match self.legacy_path_for(slot)? {
                    Some(legacy) if legacy.is_file() => {
                        let bytes = fs::read(&legacy).map_err(|e| io_error(&legacy, e))?;
                        (legacy, bytes)
                    }
                    _ => {
                        return Err(SlotError::NotFound {
                            slot: slot.to_owned(),
                        })
                    }
                }
            }
            Err(error) => return Err(io_error(&own, error)),
        };
        if let Some(expected) = self.kind {
            check_bytes_kind(slot, &path, &bytes, expected)?;
        }
        Ok(bytes)
    }

    /// Deletes the slot `slot` of this namespace (own directory first, then
    /// an old save of the same kind in the legacy shared directory). A file
    /// of the other kind is never removed.
    pub fn delete(&self, slot: &str) -> Result<(), SlotError> {
        let path = self.path_for(slot)?;
        if path.exists() {
            if let Some(expected) = self.kind {
                if path.is_file() {
                    check_file_kind(slot, &path, expected)?;
                }
            }
            return fs::remove_file(&path).map_err(|error| io_error(&path, error));
        }
        if let Some(legacy) = self.legacy_path_for(slot)? {
            if legacy.is_file() {
                if let Some(expected) = self.kind {
                    check_file_kind(slot, &legacy, expected)?;
                }
                return fs::remove_file(&legacy).map_err(|error| io_error(&legacy, error));
            }
        }
        Err(SlotError::NotFound {
            slot: slot.to_owned(),
        })
    }

    /// Lists every `*.gwesave` file of the namespace, sorted by slot name.
    ///
    /// A missing directory yields an empty list. Corrupt files of the own
    /// directory are listed with `error = Some(..)`; temporary files are
    /// skipped. For a kind-scoped manager files of the other kind are hidden
    /// and old saves of this kind in the legacy shared directory are
    /// included unless the own namespace shadows the name.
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
                    let (metadata, error) = match fs::read(&path) {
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
                        Err(error) => (None, Some(error.to_string())),
                    };
                    infos.push(SlotInfo {
                        slot,
                        path,
                        size,
                        metadata,
                        error,
                    });
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(io_error(&self.dir, error)),
        }
        if let (Some(legacy_dir), Some(expected)) = (&self.legacy_dir, self.kind) {
            for (slot, path) in slot_files_in(legacy_dir)? {
                if infos.iter().any(|info| info.slot == slot) {
                    continue;
                }
                // Only old saves of this kind are visible; a foreign save in
                // the shared directory belongs to the other namespace.
                if kind_of_file(&path) != Some(expected) {
                    continue;
                }
                let size = fs::metadata(&path).map(|meta| meta.len()).unwrap_or(0);
                let (metadata, error) = match fs::read(&path) {
                    Ok(bytes) => match SaveFile::parse(&bytes) {
                        Ok(file) => (Some(file.metadata), None),
                        Err(error) => (None, Some(error.to_string())),
                    },
                    Err(error) => (None, Some(error.to_string())),
                };
                infos.push(SlotInfo {
                    slot,
                    path,
                    size,
                    metadata,
                    error,
                });
            }
        }
        infos.sort_by(|a, b| a.slot.cmp(&b.slot));
        Ok(infos)
    }

    /// Slot names and paths present in the namespace, sorted by slot name.
    ///
    /// For an untyped manager the files are not read (unlike
    /// [`SlotManager::list`]); a kind-scoped manager reads the legacy shared
    /// directory only to keep files of the other kind out.
    pub fn slot_files(&self) -> Result<Vec<(String, PathBuf)>, SlotError> {
        let mut out = slot_files_in(&self.dir)?;
        if let Some(legacy_dir) = &self.legacy_dir {
            for (slot, path) in slot_files_in(legacy_dir)? {
                if out.iter().any(|(name, _)| *name == slot) {
                    continue;
                }
                if let Some(expected) = self.kind {
                    if kind_of_file(&path) != Some(expected) {
                        continue;
                    }
                }
                out.push((slot, path));
            }
            out.sort_by(|a, b| a.0.cmp(&b.0));
        }
        Ok(out)
    }

    /// Reads and parses the slot `slot` **once**: the [`SlotInfo`] (size,
    /// metadata or parse error) and the parsed [`SaveFile`] when the file is a
    /// valid save.
    ///
    /// `Err` is returned when the file cannot be read at all
    /// ([`SlotError::NotFound`], an i/o error or a bad slot name), when a
    /// kind-scoped manager finds a file of the other kind
    /// ([`SlotError::ForeignKind`]); a corrupt file yields a [`SlotInfo`] with
    /// `metadata = None`, `error = Some(..)` and `None` for the file. Metadata
    /// and the optional `Preview` section therefore always come from the same
    /// bytes.
    pub fn read_slot(&self, slot: &str) -> Result<(SlotInfo, Option<SaveFile>), SlotError> {
        let own = self.path_for(slot)?;
        let (path, bytes) = match fs::read(&own) {
            Ok(bytes) => (own, bytes),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                match self.legacy_path_for(slot)? {
                    Some(legacy) if legacy.is_file() => {
                        let bytes = fs::read(&legacy).map_err(|e| io_error(&legacy, e))?;
                        (legacy, bytes)
                    }
                    _ => {
                        return Err(SlotError::NotFound {
                            slot: slot.to_owned(),
                        })
                    }
                }
            }
            Err(error) => return Err(io_error(&own, error)),
        };
        let size = bytes.len() as u64;
        let (metadata, error, file) = match SaveFile::parse(&bytes) {
            Ok(file) => {
                if let Some(expected) = self.kind {
                    if let Some(found) = classify_save(&file) {
                        if found != expected {
                            return Err(foreign_kind(slot, &path, found, expected));
                        }
                    }
                }
                (Some(file.metadata.clone()), None, Some(file))
            }
            Err(error) => (None, Some(error.to_string()), None),
        };
        Ok((
            SlotInfo {
                slot: slot.to_owned(),
                path,
                size,
                metadata,
                error,
            },
            file,
        ))
    }

    fn write_atomic(
        &self,
        path: &Path,
        bytes: &[u8],
        before_rename: &mut dyn FnMut() -> Result<(), std::io::Error>,
    ) -> Result<(), SlotError> {
        let temp = self.temp_path(path);
        let write_result = (|| -> std::io::Result<()> {
            let mut file = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&temp)?;
            file.write_all(bytes)?;
            file.sync_all()?;
            drop(file);
            before_rename()?;
            fs::rename(&temp, path)?;
            Ok(())
        })();
        if let Err(error) = write_result {
            let _ = fs::remove_file(&temp);
            return Err(io_error(path, error));
        }
        // Best effort: flush the directory entry on Unix.
        #[cfg(unix)]
        {
            if let Ok(dir) = fs::File::open(&self.dir) {
                let _ = dir.sync_all();
            }
        }
        Ok(())
    }

    fn temp_path(&self, target: &Path) -> PathBuf {
        let counter = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let name = target
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("slot");
        self.dir
            .join(format!(".{name}.{}.{}.part", std::process::id(), counter))
    }
}

/// Slot name of a `<slot>.gwesave` path, when the name is valid.
fn slot_name_of(path: &Path) -> Option<String> {
    let extension = path.extension().and_then(|ext| ext.to_str())?;
    if extension != SLOT_EXTENSION {
        return None;
    }
    let slot = path.file_stem().and_then(|stem| stem.to_str())?;
    if validate_slot_name(slot).is_err() {
        return None;
    }
    Some(slot.to_owned())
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
}
