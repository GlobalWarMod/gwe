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
        let mut file = std::fs::File::open(root.find(path).map_err(|e| e.to_string())?)
            .map_err(|e| e.to_string())?;
        let len = usize::try_from(file.metadata().map_err(|e| e.to_string())?.len())
            .map_err(|_| "DDS length overflow")?;
        let mut header = [0; 148];
        let n = len.min(header.len());
        file.read_exact(&mut header[..n])
            .map_err(|e| e.to_string())?;
        let plan = Plan::new(&header[..n], len, bias)?;
        Ok(Self { file, plan })
    }

    pub(super) fn cost(&self) -> usize {
        self.plan.bytes + self.plan.decode
    }

    pub(super) fn load(mut self, cancel: &Cancel, bias: u32) -> Result<ParsedTexture, String> {
        cancel.check()?;
        self.file
            .seek(SeekFrom::Start(self.plan.offset as u64))
            .map_err(|e| e.to_string())?;
        let bytes = cancel.read_exact(self.file, self.plan.bytes)?;
        cancel.check()?;
        if let Some(mut texture) = self.plan.stored {
            texture.data = bytes;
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
