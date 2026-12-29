//! Inspect only the fixed DDS header before reserving buffers. A stored BC
//! chain can be read directly into the final upload payload, skipping the
//! unrequested large mip levels entirely.
use super::{
    parse_dds_biased, DdsFile, DdsFormatClass, ParsedTexture, WorldTexture, WorldTextureFormat,
};
use crate::startup::Cancel;
use gwe_assets::AssetRoot;
use std::io::{Read, Seek, SeekFrom};

pub(super) struct Request {
    file: std::fs::File,
    key: Option<Key>,
    plan: Plan,
}

struct Plan {
    offset: usize,
    bytes: usize,
    decode: usize,
    stored: Option<WorldTexture>,
    format: String,
}

impl Plan {
    fn new(header: &[u8], len: usize, bias: u32) -> Result<Self, String> {
        let dds = DdsFile::parse_header(header).map_err(|e| e.to_string())?;
        let (w, h) = (dds.width(), dds.height());
        if w > 4096 || h > 4096 {
            return Err(format!("unusable image {w}x{h}"));
        }
        let chain = dds.mip_chain_for_len(len);
        let base = chain
            .mips
            .first()
            .ok_or("missing or unsupported base mip")?;
        let fmt = match dds.format {
            DdsFormatClass::Bc1 => Some(WorldTextureFormat::Bc1),
            DdsFormatClass::Bc2 => Some(WorldTextureFormat::Bc2),
            DdsFormatClass::Bc3 => Some(WorldTextureFormat::Bc3),
            DdsFormatClass::Bc4 => Some(WorldTextureFormat::Bc4),
            DdsFormatClass::Bc5 => Some(WorldTextureFormat::Bc5),
            _ => None,
        };
        if let Some(fmt) = fmt.filter(|_| dds.mip_count() > 1 && w % 4 == 0 && h % 4 == 0) {
            let first = chain
                .mips
                .iter()
                .rposition(|m| m.level <= bias && m.width % 4 == 0 && m.height % 4 == 0)
                .unwrap_or(0);
            let chosen = &chain.mips[first..];
            let top = chosen[0];
            return Ok(Self {
                offset: top.offset,
                bytes: chosen.iter().map(|m| m.size).sum(),
                decode: 0,
                stored: Some(WorldTexture::compressed(
                    top.width,
                    top.height,
                    fmt,
                    chosen.len() as u32,
                    Vec::new(),
                )),
                format: dds.format_desc,
            });
        }
        // RGBA and generated mips only consume base pixels. Bound pitch
        // independently of width: even a tiny image can declare a huge row.
        let bytes = base
            .offset
            .checked_add(base.size)
            .ok_or("DDS size overflow")?;
        if bytes > (128 << 20) {
            return Err(format!("DDS base exceeds 128 MiB: {bytes} bytes"));
        }
        Ok(Self {
            offset: 0,
            bytes,
            decode: w as usize * h as usize * 4,
            stored: None,
            format: dds.format_desc,
        })
    }
}

impl Request {
    pub(super) fn open(
        root: &AssetRoot,
        path: &str,
        cancel: &Cancel,
        bias: u32,
    ) -> Result<Self, String> {
        cancel.check()?;
        let resolved = std::path::absolute(root.find(path).map_err(|e| e.to_string())?)
            .map_err(|e| e.to_string())?;
        let mut file = std::fs::File::open(&resolved).map_err(|e| e.to_string())?;
        let meta = file.metadata().map_err(|e| e.to_string())?;
        let key = meta
            .modified()
            .ok()
            .filter(|_| resolved.is_absolute())
            .map(|modified| Key {
                path: resolved,
                modified,
                bytes: meta.len(),
                bias,
            });
        let len = usize::try_from(meta.len()).map_err(|_| "DDS length overflow")?;
        let mut header = [0; 148];
        let n = len.min(header.len());
        file.read_exact(&mut header[..n])
            .map_err(|e| e.to_string())?;
        let plan = Plan::new(&header[..n], len, bias)?;
        Ok(Self { file, plan, key })
    }

    pub(super) fn cost(&self) -> usize {
        self.plan.bytes + self.plan.decode
    }

    pub(super) fn load(mut self, cancel: &Cancel, bias: u32) -> Result<ParsedTexture, String> {
        cancel.check()?;
        let Some(key) = self.key.take().filter(|key| key.bias == bias) else {
            return self.decode(cancel, bias);
        };
        if let Some(hit) = cache().lookup(&key) {
            return Ok(hit);
        }
        let decoded = self.decode(cancel, bias)?;
        cancel.check()?;
        Ok(cache().publish(key, decoded))
    }

    fn decode(mut self, cancel: &Cancel, bias: u32) -> Result<ParsedTexture, String> {
        self.file
            .seek(SeekFrom::Start(self.plan.offset as u64))
            .map_err(|e| e.to_string())?;
        let bytes = cancel.read_exact(self.file, self.plan.bytes)?;
        cancel.check()?;
        if let Some(mut texture) = self.plan.stored {
            texture.data = bytes.into();
            if !texture.is_valid() {
                return Err("inconsistent BC mip chain".into());
            }
            return Ok(ParsedTexture {
                texture,
                format_desc: self.plan.format,
                no_mip_bc: false,
                generated_mips: 0,
                generated_bytes: 0,
                gen_ms: 0.0,
            });
        }
        parse_dds_biased(&bytes, bias)
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::synthetic_dxt1_dds;
    use super::*;

    #[test]
    fn header_only_admission_rejects_giant_rgba_and_padded_rows() {
        let mut header = synthetic_dxt1_dds(8192, 8192, 1, &[]);
        for (offset, value) in [
            (80, 0x41u32),
            (84, 0),
            (88, 32),
            (92, 0xff),
            (96, 0xff00),
            (100, 0xff0000),
            (104, 0xff000000),
        ] {
            header[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
        }
        let rejected = Plan::new(&header, usize::MAX, 0).err().unwrap();
        assert!(rejected.contains("8192x8192"), "{rejected}");
        for offset in [12, 16] {
            header[offset..offset + 4].copy_from_slice(&4096u32.to_le_bytes());
        }
        let valid = Plan::new(&header, usize::MAX, 0).unwrap();
        assert_eq!((valid.bytes, valid.decode), ((64 << 20) + 128, 64 << 20));
        header[8] |= 8; // DDSD_PITCH
        header[20..24].copy_from_slice(&65536u32.to_le_bytes());
        assert!(Plan::new(&header, usize::MAX, 0).is_err());
    }

    #[test]
    fn reads_only_selected_bc_tail_even_for_large_trailing_data() {
        let header = synthetic_dxt1_dds(8, 8, 4, &[]);
        let tail = Plan::new(&header, usize::MAX, 3).unwrap();
        assert_eq!((tail.offset, tail.bytes, tail.decode), (128 + 32, 24, 0));
        assert_eq!(tail.stored.unwrap().mips, 3);
    }
}

use std::{
    collections::{HashMap, VecDeque},
    sync::{Arc, Mutex, MutexGuard, OnceLock, Weak},
};

#[derive(Hash, Eq, PartialEq, Clone)]
struct Key {
    path: std::path::PathBuf,
    modified: std::time::SystemTime,
    bytes: u64,
    bias: u32,
}

struct Entry {
    data: Weak<Vec<u8>>,
    width: u32,
    height: u32,
    mips: u32,
    format: WorldTextureFormat,
    desc: String,
    no_mip_bc: bool,
    generated_mips: u32,
    generated_bytes: u64,
}

// Scene owners can outlive the bounded FIFO. The weak index does not pin them.
// No file reads, decoding or GPU work under the process-wide lock.
#[derive(Default)]
struct Cache {
    entries: HashMap<Key, Entry>,
    order: VecDeque<Key>,
    hot: VecDeque<Arc<Vec<u8>>>,
    retained: usize,
    hits: u64,
    reused: u64,
    published: u64,
}

fn cache() -> MutexGuard<'static, Cache> {
    static CACHE: OnceLock<Mutex<Cache>> = OnceLock::new();
    CACHE
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

pub(super) fn report_cache() {
    let c = cache();
    let stats = (c.hits, c.published, c.reused, c.retained);
    drop(c);
    log::info!(
        "DDS cache cumulative hits={} published={} reused_bytes={} hot_bytes={}",
        stats.0,
        stats.1,
        stats.2,
        stats.3
    );
}

impl Cache {
    fn lookup(&mut self, key: &Key) -> Option<ParsedTexture> {
        let e = self.entries.get(key)?;
        let data = e.data.upgrade()?;
        self.hits += 1;
        self.reused += data.len() as u64;
        Some(ParsedTexture {
            texture: WorldTexture {
                width: e.width,
                height: e.height,
                format: e.format,
                mips: e.mips,
                data,
            },
            format_desc: e.desc.clone(),
            no_mip_bc: e.no_mip_bc,
            generated_mips: e.generated_mips,
            generated_bytes: e.generated_bytes,
            gen_ms: 0.0,
        })
    }

    fn publish(&mut self, key: Key, decoded: ParsedTexture) -> ParsedTexture {
        // A parallel reader may have finished while we decoded.
        if let Some(hit) = self.lookup(&key) {
            return hit;
        }
        const LIMIT: usize = 128 << 20;
        const MAX_KEYS: usize = 32768;
        if !self.entries.contains_key(&key) {
            if self.order.len() >= MAX_KEYS {
                self.entries.remove(&self.order.pop_front().unwrap());
            }
            self.order.push_back(key.clone());
        }
        let t = &decoded.texture;
        self.published += 1;
        self.entries.insert(
            key,
            Entry {
                data: Arc::downgrade(&t.data),
                width: t.width,
                height: t.height,
                mips: t.mips,
                format: t.format,
                desc: decoded.format_desc.clone(),
                no_mip_bc: decoded.no_mip_bc,
                generated_mips: decoded.generated_mips,
                generated_bytes: decoded.generated_bytes,
            },
        );
        if t.data.capacity() <= LIMIT {
            self.retained += t.data.capacity();
            self.hot.push_back(t.data.clone());
            while self.retained > LIMIT || self.hot.len() > 4096 {
                self.retained -= self.hot.pop_front().unwrap().capacity();
            }
        }
        decoded
    }
}

#[test]
fn shared_payload_respects_bias_version_and_scene_lifetime() {
    let mut c = Cache::default();
    let key = Key {
        path: "root/a.dds".into(),
        modified: std::time::UNIX_EPOCH,
        bytes: 132,
        bias: 0,
    };
    let a = c.publish(
        key.clone(),
        ParsedTexture {
            texture: WorldTexture::rgba8(1, 1, vec![1; 4]),
            format_desc: String::new(),
            no_mip_bc: false,
            generated_mips: 0,
            generated_bytes: 0,
            gen_ms: 0.0,
        },
    );
    c.hot.clear();
    let b = c.lookup(&key).unwrap();
    assert!(Arc::ptr_eq(&a.texture.data, &b.texture.data));
    assert_eq!(c.reused, 4);
    assert!(c
        .lookup(&Key {
            bias: 1,
            ..key.clone()
        })
        .is_none());
    assert!(c
        .lookup(&Key {
            bytes: 133,
            ..key.clone()
        })
        .is_none());
    assert!(c
        .lookup(&Key {
            path: "other/a.dds".into(),
            ..key.clone()
        })
        .is_none());
    drop((a, b));
    assert!(c.lookup(&key).is_none());
}
