//! Sound bank: logical sound names -> decoded PCM buffers.
//!
//! Sounds are registered by name with a path relative to the game root, then
//! decoded by [`SoundBank::load`]. Decoding is done once per file (a path cache
//! shares the buffer between names pointing to the same file) and bounded by a
//! per-file size limit and a total decoded-PCM memory limit. Any failure is
//! recorded in [`SoundBankStats::failed`] and in [`SoundBank::errors`] (logged
//! as a warning) — the rest of the bank still loads.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use gwe_audio::{AudioEngine, DecodedAudio, SoundId};

/// Function used to decode one source file into PCM (default:
/// [`gwe_audio_cpal::decode_file`], OGG/Vorbis + WAV).
pub type DecodeFn = fn(&Path) -> Result<DecodedAudio, gwe_audio::AudioError>;

/// Limits and decoder of a [`SoundBank`].
#[derive(Clone)]
pub struct BankConfig {
    /// Files larger than this are skipped (default 4 MiB — keeps giant
    /// ambient tracks out of the start-up decode).
    pub max_file_bytes: u64,
    /// Upper bound of decoded PCM memory kept in the bank (default 64 MiB).
    pub max_total_pcm_bytes: usize,
    /// Decoder of one file.
    pub decode: DecodeFn,
}

impl Default for BankConfig {
    fn default() -> Self {
        Self {
            max_file_bytes: 4 * 1024 * 1024,
            max_total_pcm_bytes: 64 * 1024 * 1024,
            decode: gwe_audio_cpal::decode_file,
        }
    }
}

/// Summary of the last [`SoundBank::load`].
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct SoundBankStats {
    /// Number of loaded logical sounds.
    pub sounds: usize,
    /// Unique decoded PCM memory in bytes (`samples.len() * 4`).
    pub bytes: u64,
    /// Total size of the source files that were decoded.
    pub file_bytes: u64,
    /// Number of names that failed to load.
    pub failed: usize,
    /// Loading wall time in milliseconds.
    pub load_ms: f64,
}

struct Entry {
    name: String,
    path: String,
}

/// Named decoded sounds of the game.
pub struct SoundBank {
    cfg: BankConfig,
    entries: Vec<Entry>,
    preloaded: Vec<(String, Arc<DecodedAudio>)>,
    ids: HashMap<String, SoundId>,
    audio: HashMap<SoundId, Arc<DecodedAudio>>,
    errors: Vec<String>,
    stats: SoundBankStats,
    next_id: u64,
}

impl SoundBank {
    /// Empty bank with the default limits and decoder.
    pub fn new() -> Self {
        Self::with_config(BankConfig::default())
    }

    /// Empty bank with custom limits/decoder.
    pub fn with_config(cfg: BankConfig) -> Self {
        Self {
            cfg,
            entries: Vec::new(),
            preloaded: Vec::new(),
            ids: HashMap::new(),
            audio: HashMap::new(),
            errors: Vec::new(),
            stats: SoundBankStats::default(),
            next_id: 1,
        }
    }

    /// Registers `name` mapped to `path` (relative to the root passed to
    /// [`SoundBank::load`]). A repeated name replaces its path.
    pub fn register(&mut self, name: &str, path: impl Into<String>) {
        let path = path.into();
        if let Some(entry) = self.entries.iter_mut().find(|e| e.name == name) {
            entry.path = path;
        } else {
            self.entries.push(Entry {
                name: name.to_owned(),
                path,
            });
        }
    }

    /// Registers an already decoded buffer under `name` (skips file decoding
    /// on the next [`SoundBank::load`]).
    pub fn register_decoded(&mut self, name: &str, audio: Arc<DecodedAudio>) {
        if let Some(slot) = self.preloaded.iter_mut().find(|(n, _)| n == name) {
            slot.1 = audio;
        } else {
            self.preloaded.push((name.to_owned(), audio));
        }
    }

    /// Decodes every registered file into the bank and returns the stats.
    /// Never fails: broken/oversized/over-budget sounds are reported in
    /// [`SoundBank::errors`] and logged as warnings.
    pub fn load(&mut self, root: &Path) -> SoundBankStats {
        let started = Instant::now();
        self.ids.clear();
        self.audio.clear();
        self.errors.clear();
        self.next_id = 1;
        let mut stats = SoundBankStats::default();
        let mut seen: HashSet<usize> = HashSet::new();

        for (name, audio) in &self.preloaded {
            let ptr = Arc::as_ptr(audio) as usize;
            if seen.insert(ptr) {
                stats.bytes += audio.samples.len() as u64 * 4;
            }
            let id = SoundId(self.next_id);
            self.next_id += 1;
            self.ids.insert(name.clone(), id);
            self.audio.insert(id, Arc::clone(audio));
        }

        // Path cache: one decode per source file, shared between names.
        let mut cache: HashMap<PathBuf, Result<Arc<DecodedAudio>, String>> = HashMap::new();
        for i in 0..self.entries.len() {
            let name = self.entries[i].name.clone();
            let rel = self.entries[i].path.clone();
            let path = root.join(&rel);
            let key = std::fs::canonicalize(&path).unwrap_or_else(|_| path.clone());

            let result = match cache.get(&key) {
                Some(cached) => cached.clone(),
                None => {
                    let decoded = self.decode_file(&path, &mut stats);
                    cache.insert(key, decoded.clone());
                    decoded
                }
            };
            match result {
                Ok(audio) => {
                    let ptr = Arc::as_ptr(&audio) as usize;
                    let add = if seen.contains(&ptr) {
                        0
                    } else {
                        (audio.samples.len() * 4) as u64
                    };
                    if stats.bytes + add > self.cfg.max_total_pcm_bytes as u64 {
                        stats.failed += 1;
                        let msg = format!(
                            "{name} ({rel}): bank memory limit exceeded ({} + {} > {} bytes)",
                            stats.bytes, add, self.cfg.max_total_pcm_bytes
                        );
                        log::warn!("sound bank: {msg}");
                        self.errors.push(msg);
                        continue;
                    }
                    if seen.insert(ptr) {
                        stats.bytes += add;
                    }
                    let id = SoundId(self.next_id);
                    self.next_id += 1;
                    self.ids.insert(name, id);
                    self.audio.insert(id, audio);
                }
                Err(msg) => {
                    stats.failed += 1;
                    let msg = format!("{name} ({rel}): {msg}");
                    log::warn!("sound bank: {msg}");
                    self.errors.push(msg);
                }
            }
        }

        stats.sounds = self.ids.len();
        stats.load_ms = started.elapsed().as_secs_f64() * 1000.0;
        self.stats = stats;
        stats
    }

    fn decode_file(&self, path: &Path, stats: &mut SoundBankStats) -> Result<Arc<DecodedAudio>, String> {
        let meta = std::fs::metadata(path).map_err(|e| format!("not readable: {e}"))?;
        if meta.len() > self.cfg.max_file_bytes {
            return Err(format!(
                "file too large: {} bytes > limit {}",
                meta.len(),
                self.cfg.max_file_bytes
            ));
        }
        let _z = gwe_profiler::zone!("sound/decode");
        let audio = (self.cfg.decode)(path).map_err(|e| format!("decode failed: {e}"))?;
        if audio.is_empty() || audio.sample_rate == 0 || audio.channels == 0 {
            return Err("decoded 0 frames".to_owned());
        }
        stats.file_bytes += meta.len();
        Ok(Arc::new(audio))
    }

    /// Sound id registered under `name`.
    pub fn sound(&self, name: &str) -> Option<SoundId> {
        self.ids.get(name).copied()
    }

    /// Whether `name` is loaded.
    pub fn has(&self, name: &str) -> bool {
        self.ids.contains_key(name)
    }

    /// Decoded buffer of a sound id.
    pub fn audio(&self, id: SoundId) -> Option<&Arc<DecodedAudio>> {
        self.audio.get(&id)
    }

    /// Playback duration of a loaded sound in seconds.
    pub fn duration(&self, name: &str) -> Option<f64> {
        let id = self.sound(name)?;
        Some(self.audio(id)?.duration_secs())
    }

    /// All loaded name -> id pairs.
    pub fn ids(&self) -> &HashMap<String, SoundId> {
        &self.ids
    }

    /// Loaded sound names in alphabetical order (sorted; registration order
    /// is not preserved).
    pub fn names(&self) -> Vec<&str> {
        let mut out: Vec<&str> = self.ids.keys().map(|s| s.as_str()).collect();
        out.sort_unstable();
        out
    }

    /// Stats of the last [`SoundBank::load`].
    pub fn stats(&self) -> SoundBankStats {
        self.stats
    }

    /// Load failures of the last [`SoundBank::load`] (one line each).
    pub fn errors(&self) -> &[String] {
        &self.errors
    }

    /// Hands every loaded buffer to `engine` ([`AudioEngine::submit_sound`]).
    /// Returns the number of sounds submitted; failures are logged.
    pub fn submit_to(&self, engine: &dyn AudioEngine) -> usize {
        let mut submitted = 0;
        for (id, audio) in &self.audio {
            match engine.submit_sound(*id, Arc::clone(audio)) {
                Ok(()) => submitted += 1,
                Err(err) => log::warn!("sound bank: submit {id:?} failed: {err}"),
            }
        }
        submitted
    }
}

impl Default for SoundBank {
    fn default() -> Self {
        Self::new()
    }
}
