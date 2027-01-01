use super::{decode_ogf_model, AssetRoot, OgfFile, StaticModel};
use std::{
    collections::{HashMap, VecDeque},
    fs::File,
    io::Read,
    path::PathBuf,
    sync::{Arc, Mutex, OnceLock},
    time::SystemTime,
};

#[derive(Clone, Debug, Eq, PartialEq, Hash)]
struct Key(PathBuf, u64, SystemTime);

#[derive(Default)]
struct Cache {
    entries: HashMap<Key, (Arc<StaticModel>, usize)>,
    fifo: VecDeque<Key>,
    bytes: usize,
}

fn cache() -> std::sync::MutexGuard<'static, Cache> {
    static CACHE: OnceLock<Mutex<Cache>> = OnceLock::new();
    CACHE
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

impl Cache {
    fn publish(&mut self, key: Key, model: Arc<StaticModel>, limit: usize) -> Arc<StaticModel> {
        if let Some((existing, _)) = self.entries.get(&key) {
            return existing.clone();
        }
        let cost = std::mem::size_of::<StaticModel>()
            + model.parts.capacity() * std::mem::size_of::<super::ModelPart>()
            + model
                .parts
                .iter()
                .map(|p| p.texture.capacity() + 4 * (p.verts.capacity() + p.indices.capacity()))
                .sum::<usize>()
            + model.warnings.capacity() * std::mem::size_of::<String>()
            + model.warnings.iter().map(String::capacity).sum::<usize>();
        if cost > limit {
            return model;
        }
        while self.bytes + cost > limit || self.entries.len() >= 4096 {
            let oldest = self.fifo.pop_front().unwrap();
            self.bytes -= self.entries.remove(&oldest).unwrap().1;
        }
        self.bytes += cost;
        self.fifo.push_back(key.clone());
        self.entries.insert(key, (model.clone(), cost));
        model
    }
}

// Only cache immutable model-space parts. Placement, PBR and texture indices
// are resolved independently for every scene. Never hold the lock over I/O.
pub(super) fn load(
    root: &AssetRoot,
    path: &str,
    hits: &mut usize,
) -> Result<Arc<StaticModel>, String> {
    let resolved = root.find(path).map_err(|e| format!("read: {e}"))?;
    let mut file = File::open(&resolved).map_err(|e| format!("read: {e}"))?;
    let version = |f: &File| {
        let m = f.metadata().ok()?;
        Some(Key(resolved.clone(), m.len(), m.modified().ok()?))
    };
    let key = version(&file);
    if let Some(k) = &key {
        if let Some((model, _)) = cache().entries.get(k) {
            *hits += 1;
            return Ok(model.clone());
        }
    }
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)
        .map_err(|e| format!("read: {e}"))?;
    let parsed = OgfFile::parse(&bytes).map_err(|e| format!("parse: {e}"))?;
    let mut model = decode_ogf_model(&parsed)?;
    model.door_box = super::door_box(&parsed, &bytes);
    let model = Arc::new(model);
    if let Some(k) = key.filter(|k| version(&file).as_ref() == Some(k)) {
        return Ok(cache().publish(k, model, 64 << 20));
    }
    Ok(model)
}

pub(super) fn report(hits: usize, count: usize) {
    let bytes = cache().bytes;
    log::info!("OGF geometry cache hits={hits} requested={count} retained_bytes={bytes}");
}

#[test]
fn geometry_cache_versions_and_eviction() {
    let mut c = Cache::default();
    let key = |n| Key("test.ogf".into(), n, SystemTime::UNIX_EPOCH);
    let new = || Arc::new(StaticModel::default());
    let limit = std::mem::size_of::<StaticModel>();
    let a = c.publish(key(1), new(), limit);
    assert!(Arc::ptr_eq(&a, &c.publish(key(1), new(), limit)));
    let b = c.publish(key(2), new(), limit);
    assert!(!Arc::ptr_eq(&a, &b));
    assert_eq!(Arc::strong_count(&a), 1);
    assert_eq!(c.bytes, limit);
    c.publish(key(3), new(), 0);
    assert_eq!(c.entries.len(), 1);
}
