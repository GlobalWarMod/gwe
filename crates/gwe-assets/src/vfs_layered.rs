//! Layered virtual filesystem handle (plan 45 §3.4, stage API-1a).
//!
//! [`Vfs`] stacks ordered [`Layer`]s over the game `gamedata` namespace: the
//! base [`AssetRoot`] is layer 0 (lowest priority) and addon content
//! directories mount with an explicit `rank` and `order_in_addon`. The layer
//! with the greatest `(rank, order_in_addon, mount_seq)` wins a file path.
//!
//! Private/exclude glob masks hide files from the global namespace; private
//! files stay reachable through `$addon$/<id>/...` and the `@<id>/...` alias.
//! `$addon_data$/<id>/...` and `$profile$/...` resolve inside an optional
//! writable data root (the application `appdata` directory).
//!
//! With no layers mounted the observable behavior equals [`AssetRoot`]: the
//! same normalization/security rules (`..`, drive prefixes and NUL are
//! rejected), case-insensitive lookups and sorted listings. Every mount,
//! unmount or data-root change bumps [`Vfs::generation`] for cache
//! invalidation (plan 45 §3.4/§3.7).
//!
//! `Vfs` is a cheap `Clone` handle over shared state (`Arc`) and is
//! `Send + Sync`: readers take a shared lock, mount/unmount take the
//! exclusive lock.

use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};

use crate::layers::{
    find_exact_or_case_insensitive, find_in_root_cached, is_excluded, is_masked, is_private,
    normalize_layer_prefix, normalize_masks, normalize_path, parse_scoped_comps, prefix_relation,
    read_dir_index, relative_in_layer, validate_scope_id, DirCache, DirIndex, Layer, LayerId,
    PrefixLookup, ScopedPath, VfsEntry, VfsError, VfsFile, VfsMeta,
};
use crate::vfs::{decode_text, AssetRoot};

struct State {
    layers: Vec<Layer>,
    data_root: Option<PathBuf>,
    generation: u64,
    next_mount_seq: u64,
}

/// Upper bound of cached negative (not found) lookups per generation.
const MAX_NEGATIVE_ENTRIES: usize = 4096;
/// Upper bound of cached directory listings per generation.
const MAX_DIR_ENTRIES: usize = 4096;

/// Lookup caches of one generation (plan 82 §3 A7): negative results of the
/// global search and lazily built directory listings. Everything is dropped
/// as soon as [`State::generation`] changes (mount, unmount, data root), so a
/// newly installed package is always visible to the next lookup.
#[derive(Default)]
struct LookupCache {
    generation: u64,
    /// Normalized virtual paths that no visible layer provides.
    negative: HashSet<String>,
    /// Physical directory -> case-insensitive listing.
    dirs: HashMap<PathBuf, Arc<DirIndex>>,
    negative_hits: u64,
    dir_hits: u64,
}

impl LookupCache {
    /// Drop every entry built for another generation.
    fn sync(&mut self, generation: u64) {
        if self.generation != generation {
            self.generation = generation;
            self.negative.clear();
            self.dirs.clear();
        }
    }

    fn remember_negative(&mut self, key: String) {
        if self.negative.len() >= MAX_NEGATIVE_ENTRIES {
            self.negative.clear();
        }
        self.negative.insert(key);
    }
}

impl DirCache for LookupCache {
    fn dir_index(&mut self, dir: &Path) -> Arc<DirIndex> {
        if let Some(hit) = self.dirs.get(dir) {
            self.dir_hits += 1;
            return Arc::clone(hit);
        }
        let index = Arc::new(read_dir_index(dir));
        if self.dirs.len() >= MAX_DIR_ENTRIES {
            self.dirs.clear();
        }
        self.dirs
            .insert(dir.to_path_buf(), Arc::clone(&index));
        index
    }
}

/// Counters of the per-generation lookup caches of a [`Vfs`] handle
/// (plan 82 §3 A7).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct VfsCacheStats {
    /// Generation the cached entries belong to on the last lookup.
    pub generation: u64,
    /// Negative (not found) results currently cached.
    pub negative_entries: usize,
    /// Directory listings currently cached.
    pub dir_entries: usize,
    /// Lookups answered from the negative cache since the handle was created.
    pub negative_hits: u64,
    /// Case-insensitive directory lookups answered from the directory index.
    pub dir_hits: u64,
}

struct VfsInner {
    state: RwLock<State>,
    cache: Mutex<LookupCache>,
}

/// Layered, thread-safe virtual filesystem handle (cheap `Clone`).
#[derive(Clone)]
pub struct Vfs {
    inner: Arc<VfsInner>,
}

impl std::fmt::Debug for Vfs {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Vfs")
            .field("generation", &self.generation())
            .field("layers", &self.layer_count())
            .finish()
    }
}

enum Scope {
    Global,
    Addon { id: String, rest: String },
    Alias { layer_id: LayerId, rest: String },
    Data { id: Option<String>, rest: String },
}

struct Hit<'a> {
    layer: &'a Layer,
    physical: PathBuf,
    is_dir: bool,
    private: bool,
}

impl Vfs {
    /// Empty VFS (no base, no layers).
    pub fn empty() -> Self {
        Self {
            inner: Arc::new(VfsInner {
                state: RwLock::new(State {
                    layers: Vec::new(),
                    data_root: None,
                    generation: 0,
                    next_mount_seq: 1,
                }),
                cache: Mutex::new(LookupCache::default()),
            }),
        }
    }

    /// VFS with the game [`AssetRoot`] mounted as layer 0.
    pub fn from_root(root: AssetRoot) -> Self {
        let vfs = Self::empty();
        {
            let mut state = vfs.inner.state.write().expect("vfs state lock");
            state.layers.push(Layer::base(&root));
            state.generation = 1;
        }
        vfs
    }

    /// Alias of [`Vfs::from_root`].
    pub fn with_base(root: AssetRoot) -> Self {
        Self::from_root(root)
    }

    /// Configure the writable data root (`appdata` directory used by
    /// `$addon_data$/<id>` and `$profile$`); bumps the generation.
    pub fn with_data_root(self, data_root: impl Into<PathBuf>) -> Self {
        self.set_data_root(Some(data_root.into()));
        self
    }

    /// Set (or clear) the data root; bumps the generation.
    pub fn set_data_root(&self, data_root: Option<PathBuf>) -> u64 {
        let mut state = self.inner.state.write().expect("vfs state lock");
        state.data_root = data_root;
        state.generation += 1;
        state.generation
    }

    /// Current data root, if configured.
    pub fn data_root(&self) -> Option<PathBuf> {
        self.inner
            .state
            .read()
            .expect("vfs state lock")
            .data_root
            .clone()
    }

    /// Monotonic generation; changes on every mount, unmount or data-root
    /// change. Empty VFS starts at 0; mounting the base yields 1.
    pub fn generation(&self) -> u64 {
        self.inner
            .state
            .read()
            .expect("vfs state lock")
            .generation
    }

    /// Number of mounted layers (base included).
    pub fn layer_count(&self) -> usize {
        self.inner
            .state
            .read()
            .expect("vfs state lock")
            .layers
            .len()
    }

    /// Snapshot of layers ordered from lowest to highest precedence
    /// (`(rank, order_in_addon, mount_seq)` ascending).
    pub fn layers(&self) -> Vec<Layer> {
        self.inner
            .state
            .read()
            .expect("vfs state lock")
            .layers
            .clone()
    }

    /// Base [`AssetRoot`], when a base layer is mounted.
    pub fn base_root(&self) -> Option<AssetRoot> {
        let state = self.inner.state.read().expect("vfs state lock");
        state
            .layers
            .iter()
            .find(|layer| layer.id == LayerId::Base)
            .and_then(|layer| AssetRoot::open(&layer.root).ok())
    }

    /// Mount a layer. A layer with the same id, `order_in_addon` and virtual
    /// prefix is replaced (hot reload); the generation is bumped on success.
    pub fn mount(&self, layer: Layer) -> Result<u64, VfsError> {
        if !layer.root.is_dir() {
            return Err(VfsError::Layer {
                action: "mount",
                layer: layer.id.label(),
                reason: format!("root '{}' is not a directory", layer.root.display()),
            });
        }
        let prefix = normalize_layer_prefix(&layer.virtual_prefix)?;
        if let Some(alias) = &layer.alias {
            if alias.is_empty() || alias.contains('/') || alias.contains('\\') {
                return Err(VfsError::Layer {
                    action: "mount",
                    layer: layer.id.label(),
                    reason: format!("alias '{alias}' must be one non-empty path component"),
                });
            }
        }
        let mut layer = layer;
        layer.virtual_prefix = prefix;
        layer.private_masks = normalize_masks(&layer.private_masks);
        layer.exclude_masks = normalize_masks(&layer.exclude_masks);
        let mut state = self.inner.state.write().expect("vfs state lock");
        layer.mount_seq = state.next_mount_seq;
        state.next_mount_seq += 1;
        let key = (
            layer.id.clone(),
            layer.order_in_addon,
            layer.virtual_prefix.clone(),
        );
        state
            .layers
            .retain(|existing| (existing.id.clone(), existing.order_in_addon, existing.virtual_prefix.clone()) != key);
        state.layers.push(layer);
        state
            .layers
            .sort_by_key(|l| (l.rank, l.order_in_addon, l.mount_seq));
        state.generation += 1;
        Ok(state.generation)
    }

    /// Convenience: mount an addon content directory (`Layer::addon`).
    pub fn mount_addon(
        &self,
        id: &str,
        root: impl Into<PathBuf>,
        rank: u32,
        order_in_addon: u32,
    ) -> Result<u64, VfsError> {
        self.mount(
            Layer::addon(id, root, rank)
                .with_order_in_addon(order_in_addon)
                .with_alias(Some(format!("@{id}"))),
        )
    }

    /// Unmount every layer with `id`; returns the number removed. The base
    /// layer cannot be unmounted.
    pub fn unmount(&self, id: &LayerId) -> Result<usize, VfsError> {
        if *id == LayerId::Base {
            return Err(VfsError::Layer {
                action: "unmount",
                layer: id.label(),
                reason: "the base layer is permanent".to_string(),
            });
        }
        let mut state = self.inner.state.write().expect("vfs state lock");
        let before = state.layers.len();
        state.layers.retain(|layer| &layer.id != id);
        let removed = before - state.layers.len();
        if removed > 0 {
            state.generation += 1;
        }
        Ok(removed)
    }

    /// Unmount an addon by id.
    pub fn unmount_addon(&self, id: &str) -> Result<usize, VfsError> {
        self.unmount(&LayerId::Addon(id.to_string()))
    }

    /// Whether a path exists (file or directory, case-insensitive).
    pub fn exists(&self, vpath: &str) -> bool {
        self.stat(vpath).is_some()
    }

    /// Metadata of the winning provider (file or directory).
    pub fn stat(&self, vpath: &str) -> Option<VfsMeta> {
        let comps = normalize_path(vpath).ok()?;
        let state = self.inner.state.read().expect("vfs state lock");
        let mut cache = self.inner.cache.lock().expect("vfs cache lock");
        cache.sync(state.generation);
        resolve_meta(&state, &comps, vpath, &mut cache).ok()
    }

    /// Snapshot of the lookup cache counters (plan 82 §3 A7).
    pub fn cache_stats(&self) -> VfsCacheStats {
        let generation = self
            .inner
            .state
            .read()
            .expect("vfs state lock")
            .generation;
        let cache = self.inner.cache.lock().expect("vfs cache lock");
        VfsCacheStats {
            generation,
            negative_entries: cache.negative.len(),
            dir_entries: cache.dirs.len(),
            negative_hits: cache.negative_hits,
            dir_hits: cache.dir_hits,
        }
    }

    /// Resolve the winning provider as metadata (`None` when missing).
    pub fn resolve(&self, vpath: &str) -> Option<VfsMeta> {
        self.stat(vpath)
    }

    /// Metadata of the winner and every losing provider of a normal virtual
    /// path, ordered from lowest to highest precedence (the last element is
    /// the winner). Private-masked files are included with `private = true`.
    /// For scoped paths a single element is returned.
    pub fn providers(&self, vpath: &str) -> Result<Vec<VfsMeta>, VfsError> {
        let comps = normalize_path(vpath)?;
        let state = self.inner.state.read().expect("vfs state lock");
        let mut cache = self.inner.cache.lock().expect("vfs cache lock");
        cache.sync(state.generation);
        if !matches!(classify(&state, &comps)?, Scope::Global) {
            return Ok(vec![resolve_meta(&state, &comps, vpath, &mut cache)?]);
        }
        let mut out = Vec::new();
        for layer in &state.layers {
            let Some(rel) = relative_in_layer(layer, &comps) else {
                continue;
            };
            let private = is_private(layer, &rel);
            if let Some(physical) = find_in_root_cached(&layer.root, &rel, &mut *cache) {
                let is_dir = physical.is_dir();
                out.push(make_meta(layer, &comps.join("/"), physical, is_dir, private));
            }
        }
        Ok(out)
    }

    /// Open the winning file at `vpath`.
    pub fn open(&self, vpath: &str) -> Result<VfsFile, VfsError> {
        let _z = gwe_profiler::tracy_zone!("assets/vfs_open");
        let comps = normalize_path(vpath)?;
        let state = self.inner.state.read().expect("vfs state lock");
        let mut cache = self.inner.cache.lock().expect("vfs cache lock");
        cache.sync(state.generation);
        let meta = resolve_meta(&state, &comps, vpath, &mut cache)?;
        drop(cache);
        drop(state);
        if meta.is_dir {
            return Err(VfsError::NotFound(vpath.to_string()));
        }
        let file =
            File::open(&meta.physical_path).map_err(|e| VfsError::io(&meta.physical_path, e))?;
        Ok(VfsFile::new(meta, file))
    }

    /// Read the winning file as bytes.
    pub fn read(&self, vpath: &str) -> Result<Vec<u8>, VfsError> {
        let _z = gwe_profiler::tracy_zone!("assets/vfs_read");
        let mut file = self.open(vpath)?;
        file.read_all()
    }

    /// Read the winning file as text (see [`decode_text`]).
    pub fn read_text(&self, vpath: &str) -> Result<String, VfsError> {
        Ok(decode_text(&self.read(vpath)?))
    }

    /// List a directory (entry names sorted case-insensitively, directories
    /// suffixed with `/`, like [`AssetRoot::list_dir`]).
    pub fn list_dir(&self, vdir: &str) -> Result<Vec<String>, VfsError> {
        let entries = self.list_entries(vdir)?;
        Ok(entries
            .into_iter()
            .map(|e| if e.is_dir { format!("{}/", e.name) } else { e.name })
            .collect())
    }

    /// List a directory with winner provenance per entry.
    pub fn list_entries(&self, vdir: &str) -> Result<Vec<VfsEntry>, VfsError> {
        let comps = normalize_path(vdir)?;
        let state = self.inner.state.read().expect("vfs state lock");
        let mut cache = self.inner.cache.lock().expect("vfs cache lock");
        cache.sync(state.generation);
        let scope = classify(&state, &comps)?;
        let mut entries = match scope {
            Scope::Global => {
                let all: Vec<usize> = (0..state.layers.len()).collect();
                list_from_indices(&state, &all, &comps, false, &comps, vdir, &mut cache)?
            }
            Scope::Addon { id, rest } => {
                let indices = addon_indices(&state, &id);
                if indices.is_empty() {
                    return Err(VfsError::NotFound(vdir.to_string()));
                }
                let lookup = normalize_path(&rest)?;
                list_from_indices(&state, &indices, &lookup, true, &comps, vdir, &mut cache)?
            }
            Scope::Alias { layer_id, rest } => {
                let indices = layer_indices(&state, &layer_id);
                if indices.is_empty() {
                    return Err(VfsError::NotFound(vdir.to_string()));
                }
                let lookup = normalize_path(&rest)?;
                list_from_indices(&state, &indices, &lookup, true, &comps, vdir, &mut cache)?
            }
            Scope::Data { id, rest } => list_data(&state, id.as_deref(), &rest, &comps)?,
        };
        entries.sort_by(|a, b| {
            a.name
                .to_ascii_lowercase()
                .cmp(&b.name.to_ascii_lowercase())
                .then_with(|| a.name.cmp(&b.name))
        });
        Ok(entries)
    }

    /// Recursively list every visible file under `prefix` with provenance.
    pub fn list_files(&self, prefix: &str) -> Result<Vec<VfsEntry>, VfsError> {
        let mut out = Vec::new();
        self.walk_files(prefix, &mut out, 0)?;
        out.sort_by(|a, b| {
            a.path
                .to_ascii_lowercase()
                .cmp(&b.path.to_ascii_lowercase())
                .then_with(|| a.path.cmp(&b.path))
        });
        Ok(out)
    }

    fn walk_files(&self, dir: &str, out: &mut Vec<VfsEntry>, depth: usize) -> Result<(), VfsError> {
        if depth > 64 {
            return Ok(());
        }
        let entries = self.list_entries(dir)?;
        for entry in entries {
            if entry.is_dir {
                self.walk_files(&entry.path, out, depth + 1)?;
            } else {
                out.push(entry);
            }
        }
        Ok(())
    }

    /// Resolve `$addon_data$/<id>/<inner>` to a physical path inside the
    /// configured data root (without creating directories).
    pub fn resolve_data_path(&self, id: &str, inner: &str) -> Result<PathBuf, VfsError> {
        validate_scope_id(id, "addon data")?;
        let comps = normalize_path(inner)?;
        let data_root = self.data_root().ok_or(VfsError::NoDataRoot)?;
        let mut path = data_root.join("addons").join(id);
        for c in comps {
            path.push(c);
        }
        Ok(path)
    }

    /// Resolve `$profile$/<inner>` to a physical path inside the configured
    /// data root.
    pub fn resolve_profile_path(&self, inner: &str) -> Result<PathBuf, VfsError> {
        let comps = normalize_path(inner)?;
        let data_root = self.data_root().ok_or(VfsError::NoDataRoot)?;
        let mut path = data_root;
        for c in comps {
            path.push(c);
        }
        Ok(path)
    }
}

fn classify(state: &State, comps: &[String]) -> Result<Scope, VfsError> {
    Ok(match parse_scoped_comps(comps)? {
        ScopedPath::Addon { id, path } => Scope::Addon { id, rest: path },
        ScopedPath::AddonData { id, path } => Scope::Data {
            id: Some(id),
            rest: path,
        },
        ScopedPath::Profile { path } => Scope::Data { id: None, rest: path },
        ScopedPath::Virtual { .. } => {
            if let Some(first) = comps.first() {
                let alias_layer = state
                    .layers
                    .iter()
                    .rev()
                    .find(|layer| layer.alias.as_deref() == Some(first.as_str()));
                if let Some(layer) = alias_layer {
                    return Ok(Scope::Alias {
                        layer_id: layer.id.clone(),
                        rest: comps[1..].join("/"),
                    });
                }
            }
            Scope::Global
        }
    })
}

fn resolve_meta(
    state: &State,
    comps: &[String],
    raw: &str,
    cache: &mut LookupCache,
) -> Result<VfsMeta, VfsError> {
    let virtual_path = comps.join("/");
    match classify(state, comps)? {
        Scope::Global => {
            // Negative cache: the path was already proven absent in this
            // generation, so the whole layer stack can be skipped.
            if cache.negative.contains(&virtual_path) {
                cache.negative_hits += 1;
                return Err(VfsError::NotFound(raw.to_string()));
            }
            match find_global(state, comps, cache) {
                Some(hit) => Ok(hit_meta(hit, &virtual_path)),
                None => {
                    cache.remember_negative(virtual_path);
                    Err(VfsError::NotFound(raw.to_string()))
                }
            }
        }
        Scope::Addon { id, rest } => {
            let indices = addon_indices(state, &id);
            let lookup = normalize_path(&rest)?;
            find_in_indices(state, &indices, &lookup, true, cache)
                .map(|hit| hit_meta(hit, &virtual_path))
                .ok_or_else(|| VfsError::NotFound(raw.to_string()))
        }
        Scope::Alias { layer_id, rest } => {
            let indices = layer_indices(state, &layer_id);
            let lookup = normalize_path(&rest)?;
            find_in_indices(state, &indices, &lookup, true, cache)
                .map(|hit| hit_meta(hit, &virtual_path))
                .ok_or_else(|| VfsError::NotFound(raw.to_string()))
        }
        Scope::Data { id, rest } => data_meta(state, id.as_deref(), &rest, &virtual_path, raw),
    }
}

fn data_meta(
    state: &State,
    id: Option<&str>,
    rest: &str,
    virtual_path: &str,
    raw: &str,
) -> Result<VfsMeta, VfsError> {
    let path = data_physical(state, id, rest)?;
    let physical =
        find_exact_or_case_insensitive(&path).ok_or_else(|| VfsError::NotFound(raw.to_string()))?;
    let meta = fs::metadata(&physical).map_err(|e| VfsError::io(&physical, e))?;
    let layer_name = if id.is_some() { "$addon_data$" } else { "$profile$" };
    Ok(VfsMeta {
        virtual_path: virtual_path.to_string(),
        physical_path: physical,
        size: if meta.is_dir() { 0 } else { meta.len() },
        is_dir: meta.is_dir(),
        layer: LayerId::Custom(layer_name.to_string()),
        rank: u32::MAX,
        order_in_addon: 0,
        writable: true,
        private: false,
    })
}

fn data_physical(state: &State, id: Option<&str>, rest: &str) -> Result<PathBuf, VfsError> {
    let comps = normalize_path(rest)?;
    let mut path = match id {
        Some(id) => {
            validate_scope_id(id, "addon data")?;
            let root = state.data_root.as_ref().ok_or(VfsError::NoDataRoot)?;
            root.join("addons").join(id)
        }
        None => state.data_root.as_ref().ok_or(VfsError::NoDataRoot)?.clone(),
    };
    for c in comps {
        path.push(c);
    }
    Ok(path)
}

fn hit_meta(hit: Hit<'_>, virtual_path: &str) -> VfsMeta {
    make_meta(
        hit.layer,
        virtual_path,
        hit.physical,
        hit.is_dir,
        hit.private,
    )
}

fn make_meta(
    layer: &Layer,
    virtual_path: &str,
    physical: PathBuf,
    is_dir: bool,
    private: bool,
) -> VfsMeta {
    let size = if is_dir {
        0
    } else {
        fs::metadata(&physical).map(|m| m.len()).unwrap_or(0)
    };
    VfsMeta {
        virtual_path: virtual_path.to_string(),
        physical_path: physical,
        size,
        is_dir,
        layer: layer.id.clone(),
        rank: layer.rank,
        order_in_addon: layer.order_in_addon,
        writable: layer.writable,
        private,
    }
}

fn addon_indices(state: &State, id: &str) -> Vec<usize> {
    state
        .layers
        .iter()
        .enumerate()
        .filter(|(_, l)| match &l.id {
            LayerId::Addon(a) => a.eq_ignore_ascii_case(id),
            _ => false,
        })
        .map(|(i, _)| i)
        .collect()
}

fn layer_indices(state: &State, layer_id: &LayerId) -> Vec<usize> {
    state
        .layers
        .iter()
        .enumerate()
        .filter(|(_, l)| &l.id == layer_id)
        .map(|(i, _)| i)
        .collect()
}

fn find_global<'a>(
    state: &'a State,
    comps: &[String],
    cache: &mut LookupCache,
) -> Option<Hit<'a>> {
    for layer in state.layers.iter().rev() {
        let Some(rel) = relative_in_layer(layer, comps) else {
            continue;
        };
        let private = is_masked(layer, &rel);
        if private {
            continue;
        }
        if let Some(physical) = find_in_root_cached(&layer.root, &rel, cache) {
            let is_dir = physical.is_dir();
            return Some(Hit {
                layer,
                physical,
                is_dir,
                private: false,
            });
        }
    }
    None
}

fn find_in_indices<'a>(
    state: &'a State,
    indices: &[usize],
    comps: &[String],
    ignore_masks: bool,
    cache: &mut LookupCache,
) -> Option<Hit<'a>> {
    for &idx in indices.iter().rev() {
        let layer = &state.layers[idx];
        let Some(rel) = relative_in_layer(layer, comps) else {
            continue;
        };
        let private = is_private(layer, &rel);
        if is_excluded(layer, &rel) {
            continue;
        }
        if private && !ignore_masks {
            continue;
        }
        if let Some(physical) = find_in_root_cached(&layer.root, &rel, cache) {
            let is_dir = physical.is_dir();
            return Some(Hit {
                layer,
                physical,
                is_dir,
                private,
            });
        }
    }
    None
}


fn list_from_indices(
    state: &State,
    indices: &[usize],
    lookup: &[String],
    ignore_masks: bool,
    display: &[String],
    raw: &str,
    cache: &mut LookupCache,
) -> Result<Vec<VfsEntry>, VfsError> {
    let mut map: HashMap<String, VfsEntry> = HashMap::new();
    let mut any_dir = false;
    // `indices` are ascending precedence: higher layers overwrite winners.
    for &idx in indices {
        let layer = &state.layers[idx];
        let rel_base = match prefix_relation(layer, lookup) {
            PrefixLookup::Relative(rel) => rel,
            PrefixLookup::Child(name) => {
                any_dir = true;
                let mut path = display.to_vec();
                path.push(name.clone());
                map.insert(
                    name.to_lowercase(),
                    VfsEntry {
                        name,
                        path: path.join("/"),
                        is_dir: true,
                        layer: layer.id.clone(),
                        rank: layer.rank,
                        order_in_addon: layer.order_in_addon,
                        size: 0,
                    },
                );
                continue;
            }
            PrefixLookup::Outside => continue,
        };
        let Some(physical) = find_in_root_cached(&layer.root, &rel_base, cache) else {
            continue;
        };
        if !physical.is_dir() {
            continue;
        }
        any_dir = true;
        let rd = fs::read_dir(&physical).map_err(|e| VfsError::io(&physical, e))?;
        for entry in rd {
            let entry = entry.map_err(|e| VfsError::io(&physical, e))?;
            let Some(name) = entry.file_name().to_str().map(str::to_string) else {
                continue;
            };
            let mut rel = rel_base.clone();
            rel.push(name.clone());
            if is_excluded(layer, &rel) || (!ignore_masks && is_private(layer, &rel)) {
                continue;
            }
            let is_dir = entry.file_type().map(|t| t.is_dir()).unwrap_or(false);
            let size = if is_dir {
                0
            } else {
                entry.metadata().map(|m| m.len()).unwrap_or(0)
            };
            let mut path = display.to_vec();
            path.push(name.clone());
            map.insert(
                name.to_lowercase(),
                VfsEntry {
                    name,
                    path: path.join("/"),
                    is_dir,
                    layer: layer.id.clone(),
                    rank: layer.rank,
                    order_in_addon: layer.order_in_addon,
                    size,
                },
            );
        }
    }
    if !any_dir {
        return Err(VfsError::NotFound(raw.to_string()));
    }
    Ok(map.into_values().collect())
}

fn list_data(
    state: &State,
    id: Option<&str>,
    rest: &str,
    display: &[String],
) -> Result<Vec<VfsEntry>, VfsError> {
    let path = data_physical(state, id, rest)?;
    let physical = find_exact_or_case_insensitive(&path)
        .ok_or_else(|| VfsError::NotFound(display.join("/")))?;
    if !physical.is_dir() {
        return Err(VfsError::NotFound(display.join("/")));
    }
    let rd = fs::read_dir(&physical).map_err(|e| VfsError::io(&physical, e))?;
    let layer_name = if id.is_some() { "$addon_data$" } else { "$profile$" };
    let mut out = Vec::new();
    for entry in rd {
        let entry = entry.map_err(|e| VfsError::io(&physical, e))?;
        let Some(name) = entry.file_name().to_str().map(str::to_string) else {
            continue;
        };
        let is_dir = entry.file_type().map(|t| t.is_dir()).unwrap_or(false);
        let size = if is_dir {
            0
        } else {
            entry.metadata().map(|m| m.len()).unwrap_or(0)
        };
        let mut path = display.to_vec();
        path.push(name.clone());
        out.push(VfsEntry {
            name,
            path: path.join("/"),
            is_dir,
            layer: LayerId::Custom(layer_name.to_string()),
            rank: u32::MAX,
            order_in_addon: 0,
            size,
        });
    }
    Ok(out)
}
