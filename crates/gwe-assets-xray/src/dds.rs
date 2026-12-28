//! DDS (DirectDraw Surface) header parser and first-mip decoder to RGBA8.
//!
//! Supports the formats found in GlobalWar / X-Ray content:
//!
//! * legacy fourCC block compression: `DXT1` (BC1, incl. 1-bit alpha mode),
//!   `DXT3` (BC2), `DXT5` (BC3), plus `ATI1`/`BC4U` and `ATI2`/`BC5U`;
//! * legacy uncompressed layouts described by channel bit masks:
//!   `A8R8G8B8`/`X8R8G8B8` (32 bpp), `B8G8R8A8`, `R8G8B8` (24 bpp),
//!   16 bpp (1555/565/4444), `L8`/`A8L8`/`A8` (8/16 bpp);
//! * `DX10` extended headers with common DXGI formats (R8G8B8A8_UNORM/SRGB,
//!   B8G8R8A8_UNORM/SRGB, B8G8R8X8_UNORM, R8G8_UNORM, R8_UNORM, BC1..BC5).
//!
//! Only the first mip level is decoded (`rgba8`). Unknown formats parse the
//! header and leave `rgba8 = None` with a `decode_note`.

use std::fmt;

use crate::chunk::Cursor;
use crate::error::{XrayError, XrayResult};

/// "DDS " little-endian magic.
pub const DDS_MAGIC: u32 = 0x2053_4444;
pub const DDS_HEADER_SIZE: u32 = 124;
pub const DDS_PIXELFORMAT_SIZE: u32 = 32;

/// `dwFlags` bits of `DDS_HEADER`.
pub mod flags {
    pub const DDSD_CAPS: u32 = 0x1;
    pub const DDSD_HEIGHT: u32 = 0x2;
    pub const DDSD_WIDTH: u32 = 0x4;
    pub const DDSD_PITCH: u32 = 0x8;
    pub const DDSD_PIXELFORMAT: u32 = 0x1000;
    pub const DDSD_MIPMAPCOUNT: u32 = 0x20000;
    pub const DDSD_LINEARSIZE: u32 = 0x80000;
    pub const DDSD_DEPTH: u32 = 0x800000;
}

/// `dwFlags` bits of `DDS_PIXELFORMAT`.
pub mod pf_flags {
    pub const DDPF_ALPHAPIXELS: u32 = 0x1;
    pub const DDPF_ALPHA: u32 = 0x2;
    pub const DDPF_FOURCC: u32 = 0x4;
    pub const DDPF_RGB: u32 = 0x40;
    pub const DDPF_YUV: u32 = 0x200;
    pub const DDPF_LUMINANCE: u32 = 0x20000;
}

/// `DDS_PIXELFORMAT` (32 bytes).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DdsPixelFormat {
    pub size: u32,
    pub flags: u32,
    pub fourcc: [u8; 4],
    pub rgb_bit_count: u32,
    pub r_bit_mask: u32,
    pub g_bit_mask: u32,
    pub b_bit_mask: u32,
    pub a_bit_mask: u32,
}

impl DdsPixelFormat {
    pub fn has_fourcc(&self) -> bool {
        self.flags & pf_flags::DDPF_FOURCC != 0
    }

    /// FourCC as text ("DXT1", "DX10", ...) or empty string when not set.
    pub fn fourcc_text(&self) -> String {
        if !self.has_fourcc() {
            return String::new();
        }
        format_fourcc(&self.fourcc)
    }
}

fn format_fourcc(fcc: &[u8; 4]) -> String {
    if fcc.iter().all(|&b| (0x20..0x7f).contains(&b)) {
        String::from_utf8_lossy(fcc).into_owned()
    } else {
        format!("0x{:08X}", u32::from_le_bytes(*fcc))
    }
}

/// `DDS_HEADER` (124 bytes, without the 4-byte magic).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DdsHeader {
    pub size: u32,
    pub flags: u32,
    pub height: u32,
    pub width: u32,
    pub pitch_or_linear_size: u32,
    pub depth: u32,
    pub mipmap_count: u32,
    pub reserved1: [u32; 11],
    pub pixel_format: DdsPixelFormat,
    pub caps: u32,
    pub caps2: u32,
    pub caps3: u32,
    pub caps4: u32,
    pub reserved2: u32,
}

/// The `DDS_HEADER_DXT10` extension (only when fourCC == "DX10").
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DdsDx10Header {
    pub dxgi_format: u32,
    pub resource_dimension: u32,
    pub misc_flag: u32,
    pub array_size: u32,
    pub misc_flags2: u32,
}

/// Decoding class derived from the header.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DdsFormatClass {
    Bc1,
    Bc2,
    Bc3,
    Bc4,
    Bc5,
    /// Uncompressed pixel with `bits` per pixel, extracted through masks.
    Unpacked { bits: u32 },
    Unsupported,
}

impl DdsFormatClass {
    pub fn name(&self) -> &'static str {
        match self {
            DdsFormatClass::Bc1 => "BC1",
            DdsFormatClass::Bc2 => "BC2",
            DdsFormatClass::Bc3 => "BC3",
            DdsFormatClass::Bc4 => "BC4",
            DdsFormatClass::Bc5 => "BC5",
            DdsFormatClass::Unpacked { .. } => "unpacked",
            DdsFormatClass::Unsupported => "unsupported",
        }
    }
}
impl DdsFormatClass {
    /// `true` for the block-compressed classes (BC1..BC5): the file payload is
    /// already in GPU block format and can be uploaded without a CPU decode.
    pub fn is_compressed(&self) -> bool {
        matches!(
            self,
            DdsFormatClass::Bc1
                | DdsFormatClass::Bc2
                | DdsFormatClass::Bc3
                | DdsFormatClass::Bc4
                | DdsFormatClass::Bc5
        )
    }

    /// Bytes per 4x4 block for the compressed classes (`None` for unpacked).
    pub fn block_bytes(&self) -> Option<u32> {
        match self {
            DdsFormatClass::Bc1 | DdsFormatClass::Bc4 => Some(8),
            DdsFormatClass::Bc2 | DdsFormatClass::Bc3 | DdsFormatClass::Bc5 => Some(16),
            _ => None,
        }
    }

    /// Bytes per pixel for the unpacked classes (`None` for compressed).
    pub fn bytes_per_pixel(&self) -> Option<u32> {
        match self {
            DdsFormatClass::Unpacked { bits } if *bits > 0 => Some((bits + 7) / 8),
            _ => None,
        }
    }

    /// Stored size of one mip level of the given dimensions: blocks of 4x4 for
    /// BC1..BC5 (`max(1, w/4) * max(1, h/4) * block_bytes`), tightly packed
    /// pixels for unpacked formats. `0` for `Unsupported`.
    pub fn level_size(&self, width: u32, height: u32) -> u64 {
        match self {
            DdsFormatClass::Bc1 | DdsFormatClass::Bc4 => bc_level_size(width, height, 8),
            DdsFormatClass::Bc2 | DdsFormatClass::Bc3 | DdsFormatClass::Bc5 => {
                bc_level_size(width, height, 16)
            }
            DdsFormatClass::Unpacked { bits } => {
                let bpp = (*bits as u64).div_ceil(8);
                (width as u64)
                    .saturating_mul(height as u64)
                    .saturating_mul(bpp)
            }
            DdsFormatClass::Unsupported => 0,
        }
    }
}

/// Byte size of one BC mip level: `max(1, ceil(w/4)) * max(1, ceil(h/4)) * block_bytes`.
/// Saturates at `u64::MAX` for out-of-range dimensions (plan 86 / M2: no overflow).
fn bc_level_size(width: u32, height: u32, block_bytes: u64) -> u64 {
    let bw = (width.max(1) as u64).div_ceil(4).max(1);
    let bh = (height.max(1) as u64).div_ceil(4).max(1);
    bw.saturating_mul(bh).saturating_mul(block_bytes)
}

/// One mip level of a DDS file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DdsMip {
    /// Mip level (`0` = base image).
    pub level: u32,
    pub width: u32,
    pub height: u32,
    /// Byte offset from the start of the file.
    pub offset: usize,
    /// Byte size of the level as stored (BC blocks or raw pixels).
    pub size: usize,
}

/// Mip chain of a DDS file computed from its header: every level that fits
/// completely inside the file, plus the truncation flag for broken files.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DdsMipChain {
    /// Levels that lie completely inside the file, base level first.
    pub mips: Vec<DdsMip>,
    /// `dwMipMapCount` as stored (`0` means one level, per the DDS spec).
    pub declared: u32,
    /// Levels the base dimensions allow (`floor(log2(max(w, h))) + 1`).
    pub full_chain: u32,
    /// Levels the chain actually contains (`min(declared, full_chain)`).
    pub levels: u32,
    /// `true` when the declared chain does not fit in the file: `mips` is cut
    /// after the last level that fits completely.
    pub truncated: bool,
    /// `false` for formats whose level size is unknown (`Unsupported`).
    pub supported: bool,
    /// Sum of `mips[i].size` (bytes of the levels present in the file).
    pub total_bytes: usize,
    /// Bytes of the base level (`0` when even it does not fit).
    pub base_bytes: usize,
    /// Bytes of the full declared chain (`levels` levels, even if truncated).
    pub expected_bytes: usize,
}

impl DdsMipChain {
    /// Share of the full chain taken by the base level (`base / total`).
    pub fn base_share(&self) -> f32 {
        if self.total_bytes == 0 {
            0.0
        } else {
            self.base_bytes as f32 / self.total_bytes as f32
        }
    }

    /// Level with the given index, if it fits in the file.
    pub fn get(&self, level: u32) -> Option<&DdsMip> {
        self.mips.get(level as usize)
    }
}


/// Parsed DDS file with optional decoded first mip (RGBA8, row-major top-down).
#[derive(Debug, Clone)]
pub struct DdsFile {
    pub header: DdsHeader,
    pub dx10: Option<DdsDx10Header>,
    /// DXGI format (`DX10` header); `None` for legacy files.
    pub dxgi_format: Option<u32>,
    /// File offset of the pixel data.
    pub data_offset: usize,
    /// Decoding class.
    pub format: DdsFormatClass,
    /// Human readable format description (fourCC / masks / DXGI format name).
    pub format_desc: String,
    /// Length of the buffer the header was parsed from (`0` when unknown).
    /// [`DdsFile::mip_chain`] validates the chain against it; for a header
    /// parsed from a prefix use [`DdsFile::mip_chain_for_len`] instead.
    pub file_len: usize,
    /// Decoded first mip as RGBA8 (`width * height * 4` bytes).
    pub rgba8: Option<Vec<u8>>,
    /// Why decoding was skipped or failed.
    pub decode_note: Option<String>,
}

impl DdsFile {
    /// Width of the decoded image.
    pub fn width(&self) -> u32 {
        self.header.width
    }

    /// Height of the decoded image.
    pub fn height(&self) -> u32 {
        self.header.height
    }

    /// Parse a header only (no pixel decoding).
    pub fn parse_header(data: &[u8]) -> XrayResult<Self> {
        let (file, pixel_offset) = parse_header_inner(data)?;
        let _ = pixel_offset;
        Ok(file)
    }

    /// Parse the file and decode the first mip level to RGBA8 when supported.
    pub fn parse(data: &[u8]) -> XrayResult<Self> {
        let _z = gwe_profiler::zone!("assets/parse/dds");
        let (mut file, pixel_offset) = parse_header_inner(data)?;
        match decode_first_mip(data, pixel_offset, &file) {
            Ok(Some(rgba)) => file.rgba8 = Some(rgba),
            Ok(None) => {}
            Err(note) => file.decode_note = Some(note),
        }
        Ok(file)
    }

    /// Number of levels the base dimensions allow (`floor(log2(max(w, h))) + 1`).
    pub fn full_mip_count(&self) -> u32 {
        let max_dim = self.header.width.max(self.header.height).max(1);
        (32 - max_dim.leading_zeros()).max(1)
    }

    /// `dwMipMapCount` normalized: `0` means one level, never more than the
    /// dimensions allow.
    pub fn mip_count(&self) -> u32 {
        self.header.mipmap_count.max(1).min(self.full_mip_count())
    }

    /// `true` when the payload is block compressed (BC1..BC5) and can be
    /// uploaded to the GPU untouched.
    pub fn is_block_compressed(&self) -> bool {
        self.format.is_compressed()
    }

    /// Raw pixel payload (`data[data_offset..]`; empty when out of range).
    pub fn pixel_data<'a>(&self, data: &'a [u8]) -> &'a [u8] {
        let off = self.data_offset.min(data.len());
        &data[off..]
    }

    // DDSD_PITCH describes level zero. Lower levels use their tight row size.
    fn stored_size(&self, level: u32, width: u32, height: u32) -> u64 {
        if level == 0 && self.format.bytes_per_pixel().is_some()
            && self.header.flags & flags::DDSD_PITCH != 0
        {
            return u64::from(self.header.pitch_or_linear_size) * u64::from(height);
        }
        self.format.level_size(width, height)
    }

    /// Mip chain validated against the buffer length this file was parsed
    /// from (`DdsFile::file_len`).
    pub fn mip_chain(&self) -> DdsMipChain {
        self.mip_chain_for_len(self.file_len)
    }

    /// Mip chain validated against an explicit file length — use it when the
    /// header was parsed from a prefix of the file (`parse_header`) and the
    /// real size is known from the file metadata.
    ///
    /// Levels are `min(dwMipMapCount.max(1), full chain)`; a level is listed
    /// only when it lies completely inside `file_len` (so a truncated file
    /// yields a shorter list plus `truncated = true`).
    pub fn mip_chain_for_len(&self, file_len: usize) -> DdsMipChain {
        let declared = self.header.mipmap_count;
        let full_chain = self.full_mip_count();
        let levels = declared.max(1).min(full_chain);
        let mut chain = DdsMipChain {
            declared,
            full_chain,
            levels,
            supported: self.format != DdsFormatClass::Unsupported,
            ..Default::default()
        };
        if !chain.supported {
            return chain;
        }
        // Size of the declared chain regardless of what the file holds.
        {
            let (mut w, mut h) = (self.header.width, self.header.height);
            for level in 0..levels {
                let size = usize::try_from(self.stored_size(level, w, h)).unwrap_or(usize::MAX);
                chain.expected_bytes = chain.expected_bytes.saturating_add(size);
                w = (w / 2).max(1);
                h = (h / 2).max(1);
            }
        }
        let mut offset = self.data_offset;
        let mut width = self.header.width;
        let mut height = self.header.height;
        for level in 0..levels {
            // Checked level size / offset arithmetic (plan 86 / M2): a huge or
            // malformed header cuts the chain instead of overflowing.
            let Ok(size) = usize::try_from(self.stored_size(level, width, height)) else {
                chain.truncated = true;
                break;
            };
            let Some(end) = offset.checked_add(size) else {
                chain.truncated = true;
                break;
            };
            if end > file_len {
                chain.truncated = true;
                break;
            }
            if level == 0 {
                chain.base_bytes = size;
            }
            chain.mips.push(DdsMip {
                level,
                width,
                height,
                offset,
                size,
            });
            chain.total_bytes = chain.total_bytes.saturating_add(size);
            offset = end;
            width = (width / 2).max(1);
            height = (height / 2).max(1);
        }
        // A declared chain shorter than what the dimensions allow still ends
        // at a valid level; nothing more to add. A cut chain is `truncated`.
        chain
    }

    /// Raw bytes of one mip level (`data` is the whole file buffer): the BC
    /// block payload goes to the GPU as is. Level zero includes declared row
    /// padding. `None` when the level is missing or does not fit in `data`.
    pub fn mip_data<'a>(&self, data: &'a [u8], level: u32) -> Option<&'a [u8]> {
        let chain = self.mip_chain_for_len(data.len());
        let m = chain.get(level)?;
        let end = m.offset.checked_add(m.size)?;
        data.get(m.offset..end)
    }
}

/// Map a DXGI format to its description.
pub fn dxgi_format_name(fmt: u32) -> &'static str {
    match fmt {
        1 => "R32G32B32A32_TYPELESS",
        2 => "R32G32B32A32_FLOAT",
        3 => "R32G32B32A32_UINT",
        4 => "R32G32B32A32_SINT",
        10 => "R16G16B16A16_FLOAT",
        11 => "R16G16B16A16_UNORM",
        12 => "R16G16B16A16_UINT",
        13 => "R16G16B16A16_SNORM",
        14 => "R16G16B16A16_SINT",
        24 => "R10G10B10A2_UNORM",
        28 => "R8G8B8A8_UNORM",
        29 => "R8G8B8A8_UNORM_SRGB",
        30 => "R8G8B8A8_UINT",
        31 => "R8G8B8A8_SNORM",
        32 => "R8G8B8A8_SINT",
        34 => "R16G16_FLOAT",
        35 => "R16G16_UNORM",
        36 => "R16G16_UINT",
        37 => "R16G16_SNORM",
        38 => "R16G16_SINT",
        41 => "R32_FLOAT",
        42 => "R32_UINT",
        43 => "R32_SINT",
        49 => "R8G8_UNORM",
        50 => "R8G8_UINT",
        51 => "R8G8_SNORM",
        52 => "R8G8_SINT",
        54 => "R16_FLOAT",
        56 => "R16_UNORM",
        57 => "R16_UINT",
        58 => "R16_SNORM",
        59 => "R16_SINT",
        61 => "R8_UNORM",
        62 => "R8_UINT",
        63 => "R8_SNORM",
        64 => "R8_SINT",
        70 => "BC1_TYPELESS",
        71 => "BC1_UNORM",
        72 => "BC1_UNORM_SRGB",
        73 => "BC2_TYPELESS",
        74 => "BC2_UNORM",
        75 => "BC2_UNORM_SRGB",
        76 => "BC3_TYPELESS",
        77 => "BC3_UNORM",
        78 => "BC3_UNORM_SRGB",
        79 => "BC4_TYPELESS",
        80 => "BC4_UNORM",
        81 => "BC4_SNORM",
        82 => "BC5_TYPELESS",
        83 => "BC5_UNORM",
        84 => "BC5_SNORM",
        85 => "B5G6R5_UNORM",
        86 => "B5G5R5A1_UNORM",
        87 => "B8G8R8A8_UNORM",
        88 => "B8G8R8X8_UNORM",
        89 => "R10G10B10_XR_BIAS_A2_UNORM",
        90 => "B8G8R8A8_TYPELESS",
        91 => "B8G8R8A8_UNORM_SRGB",
        92 => "B8G8R8X8_TYPELESS",
        93 => "B8G8R8X8_UNORM_SRGB",
        94 => "BC6H_TYPELESS",
        95 => "BC6H_UF16",
        96 => "BC6H_SF16",
        97 => "BC7_TYPELESS",
        98 => "BC7_UNORM",
        99 => "BC7_UNORM_SRGB",
        _ => "",
    }
}

fn parse_pixel_format(cur: &mut Cursor<'_>) -> XrayResult<DdsPixelFormat> {
    let size = cur.u32()?;
    let flags = cur.u32()?;
    let fourcc: [u8; 4] = cur.read_bytes(4)?.try_into().unwrap();
    let rgb_bit_count = cur.u32()?;
    let r_bit_mask = cur.u32()?;
    let g_bit_mask = cur.u32()?;
    let b_bit_mask = cur.u32()?;
    let a_bit_mask = cur.u32()?;
    if size != DDS_PIXELFORMAT_SIZE {
        return Err(XrayError::invalid(
            "dds pixel format",
            format!("DDS_PIXELFORMAT size is {size}, expected 32"),
        ));
    }
    Ok(DdsPixelFormat {
        size,
        flags,
        fourcc,
        rgb_bit_count,
        r_bit_mask,
        g_bit_mask,
        b_bit_mask,
        a_bit_mask,
    })
}

fn parse_header_inner(data: &[u8]) -> XrayResult<(DdsFile, usize)> {
    let mut cur = Cursor::new(data);
    let magic = cur.u32()?;
    if magic != DDS_MAGIC {
        return Err(XrayError::invalid(
            "dds header",
            format!("bad magic 0x{magic:08X} (expected 'DDS ')"),
        ));
    }
    let size = cur.u32()?;
    if size != DDS_HEADER_SIZE {
        return Err(XrayError::invalid(
            "dds header",
            format!("DDS_HEADER size is {size}, expected 124"),
        ));
    }
    let header_flags = cur.u32()?;
    let height = cur.u32()?;
    let width = cur.u32()?;
    let pitch_or_linear_size = cur.u32()?;
    let depth = cur.u32()?;
    let mipmap_count = cur.u32()?;
    let mut reserved1 = [0u32; 11];
    for r in &mut reserved1 {
        *r = cur.u32()?;
    }
    let pixel_format = parse_pixel_format(&mut cur)?;
    let caps = cur.u32()?;
    let caps2 = cur.u32()?;
    let caps3 = cur.u32()?;
    let caps4 = cur.u32()?;
    let reserved2 = cur.u32()?;

    let header = DdsHeader {
        size,
        flags: header_flags,
        height,
        width,
        pitch_or_linear_size,
        depth,
        mipmap_count,
        reserved1,
        pixel_format,
        caps,
        caps2,
        caps3,
        caps4,
        reserved2,
    };

    // Validate dimensions.
    if width == 0 || height == 0 {
        return Err(XrayError::invalid("dds header", format!("zero dimension {width}x{height}")));
    }
    if width > 65536 || height > 65536 {
        return Err(XrayError::invalid(
            "dds header",
            format!("unreasonable dimensions {width}x{height}"),
        ));
    }

    // DX10 extension.
    let mut dx10 = None;
    if pixel_format.has_fourcc() && &pixel_format.fourcc == b"DX10" {
        let dxgi_format = cur.u32()?;
        let resource_dimension = cur.u32()?;
        let misc_flag = cur.u32()?;
        let array_size = cur.u32()?;
        let misc_flags2 = cur.u32()?;
        if array_size != 1 || resource_dimension != 3 {
            return Err(XrayError::invalid("dds DX10", format!(
                "unsupported dimension {resource_dimension} or array size {array_size}"
            )));
        }
        dx10 = Some(DdsDx10Header {
            dxgi_format,
            resource_dimension,
            misc_flag,
            array_size,
            misc_flags2,
        });
    }
    let pixel_offset = cur.position();

    // Classify.
    let (format, format_desc) = classify(&header.pixel_format, dx10.as_ref());
    // Validate the legacy channel masks of a packed format before any pixel
    // buffer can be allocated (plan 86 / M2): masks must fit in one pixel,
    // be contiguous and not overlap. FourCC / DX10 layouts carry no masks.
    if !header.pixel_format.has_fourcc() {
        if let DdsFormatClass::Unpacked { bits } = format {
            validate_packed_masks(&header.pixel_format, bits)?;
        }
    }
    if let Some(bpp) = format.bytes_per_pixel() {
        let row = width * bpp;
        if header_flags & flags::DDSD_PITCH != 0 && pitch_or_linear_size < row {
            return Err(XrayError::invalid("dds pitch", format!("row requires {row} bytes, pitch {pitch_or_linear_size}")));
        }
    }
    let dxgi_format = dx10.as_ref().map(|d| d.dxgi_format);

    Ok((
        DdsFile {
            header,
            dx10,
            dxgi_format,
            data_offset: pixel_offset,
            format,
            format_desc,
            file_len: data.len(),
            rgba8: None,
            decode_note: None,
        },
        pixel_offset,
    ))
}

/// Validates the channel masks of a legacy packed pixel format (plan 86 / M2):
/// every non-zero mask must fit in `bits`, be a contiguous run of bits and
/// not overlap another channel. Runs on the header only, before any pixel
/// buffer is allocated or the payload is decoded.
fn validate_packed_masks(pf: &DdsPixelFormat, bits: u32) -> XrayResult<()> {
    let channels = [
        ("R", pf.r_bit_mask),
        ("G", pf.g_bit_mask),
        ("B", pf.b_bit_mask),
        ("A", pf.a_bit_mask),
    ];
    if bits < 32 {
        let limit = (1u32 << bits) - 1;
        for (name, mask) in channels {
            if mask & !limit != 0 {
                return Err(XrayError::invalid(
                    "dds pixel format",
                    format!(
                        "{name} channel mask 0x{mask:08X} does not fit in {bits} bpp (bits 0..{bits})"
                    ),
                ));
            }
        }
    }
    for (name, mask) in channels {
        if mask != 0 && !mask_is_contiguous(mask) {
            return Err(XrayError::invalid(
                "dds pixel format",
                format!("{name} channel mask 0x{mask:08X} is not contiguous"),
            ));
        }
    }
    for i in 0..channels.len() {
        for j in (i + 1)..channels.len() {
            let (a_name, a) = channels[i];
            let (b_name, b) = channels[j];
            if a & b != 0 {
                return Err(XrayError::invalid(
                    "dds pixel format",
                    format!(
                        "{a_name} mask 0x{a:08X} and {b_name} mask 0x{b:08X} overlap"
                    ),
                ));
            }
        }
    }
    Ok(())
}

/// `true` when `mask` is a single contiguous run of set bits (`2^n - 1` shifted).
fn mask_is_contiguous(mask: u32) -> bool {
    let shifted = mask >> mask.trailing_zeros();
    shifted & shifted.wrapping_add(1) == 0
}

fn classify(pf: &DdsPixelFormat, dx10: Option<&DdsDx10Header>) -> (DdsFormatClass, String) {
    if let Some(d) = dx10 {
        let name = dxgi_format_name(d.dxgi_format);
        let shown = if name.is_empty() {
            format!("DXGI_FORMAT_{}", d.dxgi_format)
        } else {
            name.to_owned()
        };
        let class = match d.dxgi_format {
            // Typeless, signed, integer and floating point views require
            // an explicit conversion. Do not reinterpret them as UNORM.
            71 | 72 => DdsFormatClass::Bc1,
            74 | 75 => DdsFormatClass::Bc2,
            77 | 78 => DdsFormatClass::Bc3,
            80 => DdsFormatClass::Bc4,
            83 => DdsFormatClass::Bc5,
            28 | 29 | 87 | 88 | 91 | 93 => DdsFormatClass::Unpacked { bits: 32 },
            49 | 85 | 86 => DdsFormatClass::Unpacked { bits: 16 },
            61 => DdsFormatClass::Unpacked { bits: 8 },
            _ => DdsFormatClass::Unsupported,
        };
        return (class, format!("DX10 {shown}"));
    }

    if pf.has_fourcc() {
        let fcc = &pf.fourcc;
        let class = match fcc {
            b"DXT1" => DdsFormatClass::Bc1,
            b"DXT3" => DdsFormatClass::Bc2,
            b"DXT5" => DdsFormatClass::Bc3,
            b"ATI1" | b"BC4U" | b"BC4S" => DdsFormatClass::Bc4,
            b"ATI2" | b"BC5U" | b"BC5S" => DdsFormatClass::Bc5,
            _ => DdsFormatClass::Unsupported,
        };
        let name = match class {
            DdsFormatClass::Bc1 => "DXT1 (BC1)".to_owned(),
            DdsFormatClass::Bc2 => "DXT3 (BC2)".to_owned(),
            DdsFormatClass::Bc3 => "DXT5 (BC3)".to_owned(),
            DdsFormatClass::Bc4 => "ATI1/BC4".to_owned(),
            DdsFormatClass::Bc5 => "ATI2/BC5".to_owned(),
            _ => format!("fourCC {}", format_fourcc(fcc)),
        };
        return (class, name);
    }

    // Uncompressed, described by masks.
    let bits = pf.rgb_bit_count;
    let class = match bits {
        32 | 24 | 16 | 8 => DdsFormatClass::Unpacked { bits },
        _ => DdsFormatClass::Unsupported,
    };
    let desc = if class == DdsFormatClass::Unsupported {
        format!("uncompressed {bits} bpp (unsupported)")
    } else {
        let mut s = format!("{bits} bpp");
        if pf.flags & pf_flags::DDPF_RGB != 0 || pf.flags & pf_flags::DDPF_LUMINANCE != 0 {
            s.push_str(&format!(
                " R=0x{:08X} G=0x{:08X} B=0x{:08X} A=0x{:08X}",
                pf.r_bit_mask, pf.g_bit_mask, pf.b_bit_mask, pf.a_bit_mask
            ));
        }
        s
    };
    (class, desc)
}

/// Returns `Ok(None)` when decoding is not applicable (unsupported class);
/// `Err(note)` when data is too short or dimensions are too large.
fn decode_first_mip(data: &[u8], offset: usize, file: &DdsFile) -> Result<Option<Vec<u8>>, String> {
    let _z = gwe_profiler::zone!("assets/decode/dds");
    let w = file.header.width as usize;
    let h = file.header.height as usize;
    // Pixel budget checked in u64 before any decode buffer is allocated
    // (plan 86 / M2).
    let pixels = (file.header.width as u64).saturating_mul(file.header.height as u64);
    if pixels > 64 * 1024 * 1024 {
        return Err(format!("dimensions {w}x{h} too large to decode"));
    }
    let payload = &data[offset.min(data.len())..];
    match file.format {
        DdsFormatClass::Bc1 => decode_bc(payload, w, h, 1).map(Some),
        DdsFormatClass::Bc2 => decode_bc(payload, w, h, 2).map(Some),
        DdsFormatClass::Bc3 => decode_bc(payload, w, h, 3).map(Some),
        DdsFormatClass::Bc4 => decode_bc(payload, w, h, 4).map(Some),
        DdsFormatClass::Bc5 => decode_bc(payload, w, h, 5).map(Some),
        DdsFormatClass::Unpacked { bits } => decode_unpacked(payload, w, h, bits, &file.header, file.dx10.as_ref())
            .map(Some),
        DdsFormatClass::Unsupported => Ok(None),
    }
}

// ---------------------------------------------------------------------------
// Uncompressed decoding
// ---------------------------------------------------------------------------

fn extract_channel(px: u32, mask: u32, fallback: u8) -> u8 {
    if mask == 0 {
        return fallback;
    }
    let shift = mask.trailing_zeros();
    let max = (mask >> shift) as u64;
    if max == 0 {
        return fallback;
    }
    // Scale in u64 with rounding (plan 86 / M2): a full-width mask such as
    // `0xFFFFFFFF` overflows `v * 255` in u32 (panic in debug builds).
    let v = ((px & mask) >> shift) as u64;
    ((v * 255 + max / 2) / max).min(255) as u8
}

fn decode_unpacked(
    payload: &[u8],
    w: usize,
    h: usize,
    bits: u32,
    header: &DdsHeader,
    dx10: Option<&DdsDx10Header>,
) -> Result<Vec<u8>, String> {
    let bpp = (bits / 8) as usize;
    if bpp == 0 {
        return Err("zero bytes per pixel".to_owned());
    }
    let pitch = if header.flags & flags::DDSD_PITCH != 0 {
        header.pitch_or_linear_size as usize
    } else {
        w * bpp
    };
    let Some(need) = pitch.checked_mul(h) else {
        return Err(format!("pixel data size overflow for {w}x{h}x{bpp}"));
    };
    if payload.len() < need {
        return Err(format!(
            "pixel data truncated: need {need} bytes for {w}x{h}x{bpp}, have {}",
            payload.len()
        ));
    }

    // Masks: from the pixel format, adjusted for the DX10 header (which has no
    // masks of its own; in that case the pixel format masks may be zero).
    let pf = &header.pixel_format;
    let (mut rm, mut gm, mut bm, mut am) = (pf.r_bit_mask, pf.g_bit_mask, pf.b_bit_mask, pf.a_bit_mask);
    if let Some(d) = dx10 {
        match d.dxgi_format {
            28 | 29 => {
                rm = 0x0000_00ff;
                gm = 0x0000_ff00;
                bm = 0x00ff_0000;
                am = 0xff00_0000;
            }
            87 | 91 => {
                rm = 0x00ff_0000;
                gm = 0x0000_ff00;
                bm = 0x0000_00ff;
                am = 0xff00_0000;
            }
            88 | 93 => {
                rm = 0x00ff_0000;
                gm = 0x0000_ff00;
                bm = 0x0000_00ff;
                am = 0;
            }
            49 => {
                rm = 0x00ff;
                gm = 0xff00;
                bm = 0;
                am = 0;
            }
            61 => {
                rm = 0xff;
                gm = 0;
                bm = 0;
                am = 0;
            }
            // B5G6R5_UNORM (85): R bits 15..11, G 10..5, B 4..0.
            85 => {
                rm = 0xF800;
                gm = 0x07E0;
                bm = 0x001F;
                am = 0;
            }
            // B5G5R5A1_UNORM (86): A bit 15, R bits 14..10, G 9..5, B 4..0.
            86 => {
                rm = 0x7C00;
                gm = 0x03E0;
                bm = 0x001F;
                am = 0x8000;
            }
            _ => {}
        }
    }

    let mut out = vec![0u8; w * h * 4];
    for y in 0..h {
        for x in 0..w {
            let p = y * pitch + x * bpp;
            let px = match bpp {
                1 => payload[p] as u32,
                2 => u16::from_le_bytes([payload[p], payload[p + 1]]) as u32,
                3 => payload[p] as u32 | (payload[p + 1] as u32) << 8 | (payload[p + 2] as u32) << 16,
                4 => u32::from_le_bytes([payload[p], payload[p + 1], payload[p + 2], payload[p + 3]]),
                _ => return Err(format!("unsupported pixel size {bpp} bytes")),
            };
            let (r, g, b, a);
            if rm == 0 && gm == 0 && bm == 0 {
                if am != 0 {
                    // Pure alpha texture (A8): white RGB with the stored value
                    // as straight alpha (plan 86 / M2). A grey RGB would
                    // darken twice under source-over blending.
                    r = 255;
                    g = 255;
                    b = 255;
                    a = extract_channel(px, am, 255);
                } else {
                    r = 255;
                    g = 255;
                    b = 255;
                    a = 255;
                }
            } else if gm == 0 && bm == 0 {
                // Luminance (L8 / A8L8 / R8).
                let l = extract_channel(px, rm, 255);
                r = l;
                g = l;
                b = l;
                a = extract_channel(px, am, 255);
            } else {
                r = extract_channel(px, rm, 0);
                g = extract_channel(px, gm, 0);
                b = extract_channel(px, bm, 0);
                a = extract_channel(px, am, 255);
            }
            let o = (y * w + x) * 4;
            out[o] = r;
            out[o + 1] = g;
            out[o + 2] = b;
            out[o + 3] = a;
        }
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// Block compression (BC1..BC5)
// ---------------------------------------------------------------------------

pub(crate) fn rgb565(c: u16) -> [u8; 3] {
    let r = ((c >> 11) & 0x1f) as u32;
    let g = ((c >> 5) & 0x3f) as u32;
    let b = (c & 0x1f) as u32;
    [
        ((r << 3) | (r >> 2)) as u8,
        ((g << 2) | (g >> 4)) as u8,
        ((b << 3) | (b >> 2)) as u8,
    ]
}

pub(crate) fn lerp(a: u8, b: u8, wa: u32, wb: u32, den: u32) -> u8 {
    ((a as u32 * wa + b as u32 * wb + den / 2) / den) as u8
}

/// Decode the 8-byte BC1-style colour block into 16 RGBA pixels.
/// `allow_punch_through` enables the 3-colour + transparent mode when c0 <= c1.
fn decode_color_block(block: &[u8], allow_punch_through: bool, out: &mut [[u8; 4]; 16]) {
    let c0 = u16::from_le_bytes([block[0], block[1]]);
    let c1 = u16::from_le_bytes([block[2], block[3]]);
    let idx = u32::from_le_bytes([block[4], block[5], block[6], block[7]]);
    let p0 = rgb565(c0);
    let p1 = rgb565(c1);
    let mut pal = [[0u8; 4]; 4];
    pal[0] = [p0[0], p0[1], p0[2], 255];
    pal[1] = [p1[0], p1[1], p1[2], 255];
    if c0 > c1 || !allow_punch_through {
        pal[2] = [
            lerp(p0[0], p1[0], 2, 1, 3),
            lerp(p0[1], p1[1], 2, 1, 3),
            lerp(p0[2], p1[2], 2, 1, 3),
            255,
        ];
        pal[3] = [
            lerp(p0[0], p1[0], 1, 2, 3),
            lerp(p0[1], p1[1], 1, 2, 3),
            lerp(p0[2], p1[2], 1, 2, 3),
            255,
        ];
    } else {
        pal[2] = [
            lerp(p0[0], p1[0], 1, 1, 2),
            lerp(p0[1], p1[1], 1, 1, 2),
            lerp(p0[2], p1[2], 1, 1, 2),
            255,
        ];
        pal[3] = [0, 0, 0, 0];
    }
    for (i, slot) in out.iter_mut().enumerate() {
        *slot = pal[((idx >> (i * 2)) & 3) as usize];
    }
}

/// Decode an alpha block (BC3 alpha / BC4 / BC5 channel) into 16 8-bit values.
fn decode_alpha_block(block: &[u8]) -> [u8; 16] {
    let a0 = block[0];
    let a1 = block[1];
    let mut pal = [0u8; 8];
    pal[0] = a0;
    pal[1] = a1;
    if a0 > a1 {
        for i in 1..7u32 {
            let inv = 7 - i;
            pal[(i + 1) as usize] = ((a0 as u32 * inv + a1 as u32 * i + 3) / 7) as u8;
        }
    } else {
        for i in 1..5u32 {
            let inv = 5 - i;
            pal[(i + 1) as usize] = ((a0 as u32 * inv + a1 as u32 * i + 2) / 5) as u8;
        }
        pal[6] = 0;
        pal[7] = 255;
    }
    let mut bits: u64 = 0;
    for (i, b) in block[2..8].iter().enumerate() {
        bits |= (*b as u64) << (i * 8);
    }
    let mut out = [0u8; 16];
    for i in 0..16 {
        out[i] = pal[((bits >> (i * 3)) & 7) as usize];
    }
    out
}

pub(crate) fn decode_bc(payload: &[u8], w: usize, h: usize, kind: u8) -> Result<Vec<u8>, String> {
    let block_bytes: usize = match kind {
        1 => 8,
        2 | 3 => 16,
        4 => 8,
        5 => 16,
        _ => return Err(format!("unknown BC kind {kind}")),
    };
    let bw = (w + 3) / 4;
    let bh = (h + 3) / 4;
    let Some(need) = bw.checked_mul(bh).and_then(|n| n.checked_mul(block_bytes)) else {
        return Err(format!("block data size overflow for {w}x{h} (BC{kind})"));
    };
    if payload.len() < need {
        return Err(format!(
            "block data truncated: need {need} bytes for {w}x{h} (BC{kind}), have {}",
            payload.len()
        ));
    }
    let mut out = vec![0u8; w * h * 4];
    let mut off = 0usize;
    for by in 0..bh {
        for bx in 0..bw {
            let block = &payload[off..off + block_bytes];
            off += block_bytes;
            let mut px = [[0u8; 4]; 16];
            match kind {
                1 => decode_color_block(block, true, &mut px),
                2 => {
                    // 8 bytes explicit 4-bit alpha, then 8 bytes colour (always 4-colour).
                    for i in 0..16 {
                        let nib = (block[i / 2] >> ((i % 2) * 4)) & 0x0f;
                        px[i][3] = nib * 17;
                    }
                    let mut color = [[0u8; 4]; 16];
                    decode_color_block(&block[8..16], false, &mut color);
                    for i in 0..16 {
                        px[i][0] = color[i][0];
                        px[i][1] = color[i][1];
                        px[i][2] = color[i][2];
                    }
                }
                3 => {
                    let alpha = decode_alpha_block(&block[0..8]);
                    decode_color_block(&block[8..16], false, &mut px);
                    for i in 0..16 {
                        px[i][3] = alpha[i];
                    }
                }
                4 => {
                    let alpha = decode_alpha_block(&block[0..8]);
                    for i in 0..16 {
                        px[i] = [alpha[i], alpha[i], alpha[i], 255];
                    }
                }
                5 => {
                    let r = decode_alpha_block(&block[0..8]);
                    let g = decode_alpha_block(&block[8..16]);
                    for i in 0..16 {
                        px[i] = [r[i], g[i], 0, 255];
                    }
                }
                _ => unreachable!(),
            }
            // Write 4x4 block into the image.
            for (i, p) in px.iter().enumerate() {
                let x = bx * 4 + (i % 4);
                let y = by * 4 + (i / 4);
                if x < w && y < h {
                    let o = (y * w + x) * 4;
                    out[o..o + 4].copy_from_slice(p);
                }
            }
        }
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// Cube maps: 3x2 face atlas
// ---------------------------------------------------------------------------

/// `DdsHeader::caps2` bits declaring a cube map and its faces.
pub mod caps2 {
    pub const CUBEMAP: u32 = 0x200;
    pub const CUBEMAP_POSITIVEX: u32 = 0x400;
    pub const CUBEMAP_NEGATIVEX: u32 = 0x800;
    pub const CUBEMAP_POSITIVEY: u32 = 0x1000;
    pub const CUBEMAP_NEGATIVEY: u32 = 0x2000;
    pub const CUBEMAP_POSITIVEZ: u32 = 0x4000;
    pub const CUBEMAP_NEGATIVEZ: u32 = 0x8000;
    pub const ALL_FACES: u32 = 0xFC00;
}

/// Cube map description of a DDS header (the 6 faces, `+X -X +Y -Y +Z -Z`,
/// stored face after face at `DdsFile::data_offset`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DdsCubeInfo {
    /// Edge length of every (square) face.
    pub face_size: u32,
    /// Number of faces present (`6` for a complete cube map).
    pub faces: u32,
    /// Format class of the pixel payload.
    pub format: DdsFormatClass,
    /// Bytes of one 4x4 block (`8` for BC1/BC4, `16` for BC2/BC3/BC5).
    pub block_bytes: u32,
    /// Mip levels declared per face (`1` = base level only).
    pub mip_levels: u32,
}

/// The six faces of a block-compressed DDS cube map packed into one 2D
/// atlas (3 columns x 2 rows, base level only):
///
/// ```text
/// +X (0,0)  -X (1,0)  +Y (2,0)
/// -Y (0,1)  +Z (1,1)  -Z (2,1)
/// ```
///
/// The face order is the DDS/D3D cube map order; the pixel payload stays in
/// its GPU block format (no CPU decode).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DdsCubeAtlas {
    /// Edge length of one atlas face cell (texels).
    pub face_size: u32,
    /// Number of packed faces (`6`).
    pub faces: u32,
    pub columns: u32,
    pub rows: u32,
    /// Atlas width in texels (`face_size * columns`).
    pub width: u32,
    /// Atlas height in texels (`face_size * rows`).
    pub height: u32,
    /// Block-compressed format of `data`.
    pub format: DdsFormatClass,
    /// Tightly packed block rows of the atlas (row 0 = top).
    pub data: Vec<u8>,
}

impl DdsCubeAtlas {
    /// Atlas column / row of face `face` (`0..6`, DDS order).
    pub fn face_cell(&self, face: u32) -> Option<(u32, u32)> {
        if face >= self.faces {
            return None;
        }
        Some((face % self.columns, face / self.columns))
    }
}

impl DdsFile {
    /// Cube map description of this header (`None` for a plain 2D texture or
    /// an incomplete face set).
    pub fn cube_info(&self) -> Option<DdsCubeInfo> {
        let c = self.header.caps2;
        if c & caps2::CUBEMAP == 0 || c & caps2::ALL_FACES != caps2::ALL_FACES {
            return None;
        }
        if self.header.width != self.header.height {
            return None;
        }
        let block_bytes = self.format.block_bytes()?;
        let face_size = self.header.width;
        if face_size == 0 {
            return None;
        }
        Some(DdsCubeInfo {
            face_size,
            faces: 6,
            format: self.format,
            block_bytes,
            mip_levels: self.mip_count(),
        })
    }
}

/// Packs a block-compressed DDS cube map (all 6 faces, base level only) into
/// a 3x2 2D atlas (see [`DdsCubeAtlas`]).
///
/// Fails for non-cube files, uncompressed formats, faces not aligned to the
/// 4x4 block grid, mip-mapped cube maps (`mip_levels > 1`: the per-face mip
/// chains would shift the face stride) or a truncated payload.
pub fn dds_cube_atlas(bytes: &[u8]) -> XrayResult<DdsCubeAtlas> {
    let dds = DdsFile::parse_header(bytes)?;
    let info = dds.cube_info().ok_or_else(|| {
        XrayError::invalid(
            "dds cubemap",
            format!(
                "{}x{} {} is not a complete block-compressed cube map (caps2=0x{:X})",
                dds.header.width, dds.header.height, dds.format_desc, dds.header.caps2
            ),
        )
    })?;
    if info.mip_levels != 1 {
        // DDS stores a full mip chain per cube face, so the face stride would
        // not be `face_bytes`: faces 1..5 would be read out of the mip tails
        // of face 0. All shipped sky cubes are base-level only; refuse the
        // rest (the caller keeps its procedural gradient fallback).
        return Err(XrayError::invalid(
            "dds cubemap",
            format!(
                "cube map has {} mip levels; only a base-level cube map can be packed into the 3x2 face atlas",
                info.mip_levels
            ),
        ));
    }
    let face = info.face_size;
    if face % 4 != 0 {
        return Err(XrayError::invalid(
            "dds cubemap",
            format!("face size {face} is not a multiple of the 4x4 block size"),
        ));
    }
    let bb = info.block_bytes as usize;
    let bw = (face / 4) as usize;
    let bh = (face / 4) as usize;
    let face_bytes = bw.checked_mul(bh).and_then(|n| n.checked_mul(bb))
        .ok_or_else(|| XrayError::invalid("dds cubemap", "face byte count overflow"))?;
    let need = face_bytes.checked_mul(info.faces as usize)
        .and_then(|n| n.checked_add(dds.data_offset))
        .filter(|&n| n <= 512 * 1024 * 1024)
        .ok_or_else(|| XrayError::invalid("dds cubemap", "atlas exceeds 512 MiB"))?;
    if bytes.len() < need {
        return Err(XrayError::invalid(
            "dds cubemap",
            format!(
                "payload truncated: need {need} bytes for {} faces of {face}x{face}, have {}",
                info.faces,
                bytes.len()
            ),
        ));
    }
    let columns = 3u32;
    let rows = 2u32;
    let aw = bw * columns as usize;
    let mut data = vec![0u8; aw * bh * rows as usize * bb];
    for f in 0..info.faces {
        let col = (f % columns) as usize;
        let row = (f / columns) as usize;
        let src_face = dds.data_offset + f as usize * face_bytes;
        for by in 0..bh {
            let src = src_face + by * bw * bb;
            let dst = (((row * bh + by) * aw) + col * bw) * bb;
            data[dst..dst + bw * bb].copy_from_slice(&bytes[src..src + bw * bb]);
        }
    }
    Ok(DdsCubeAtlas {
        face_size: face,
        faces: info.faces,
        columns,
        rows,
        width: face * columns,
        height: face * rows,
        format: info.format,
        data,
    })
}

impl fmt::Display for DdsFormatClass {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

#[cfg(test)]
mod cube_tests {
    use super::*;

    /// Synthetic DXT1 cube map: `face_size` x `face_size`, 6 faces, each face
    /// byte-filled with `0x10 + face`.
    fn dxt1_cube(face_size: u32) -> Vec<u8> {
        let blocks = ((face_size / 4) * (face_size / 4)) as usize;
        let face_bytes = blocks * 8;
        let mut out = Vec::new();
        out.extend_from_slice(b"DDS ");
        out.extend_from_slice(&124u32.to_le_bytes());
        out.extend_from_slice(&0x1007u32.to_le_bytes()); // flags
        out.extend_from_slice(&face_size.to_le_bytes()); // height
        out.extend_from_slice(&face_size.to_le_bytes()); // width
        out.extend_from_slice(&(face_bytes as u32).to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes()); // depth
        out.extend_from_slice(&1u32.to_le_bytes()); // mipmap count
        out.extend_from_slice(&[0u8; 44]); // reserved
        // DDS_PIXELFORMAT
        out.extend_from_slice(&32u32.to_le_bytes());
        out.extend_from_slice(&0x4u32.to_le_bytes()); // DDPF_FOURCC
        out.extend_from_slice(b"DXT1");
        out.extend_from_slice(&[0u8; 20]);
        out.extend_from_slice(&0x1000u32.to_le_bytes()); // caps: TEXTURE
        out.extend_from_slice(&0xFE00u32.to_le_bytes()); // caps2: CUBEMAP | all faces
        out.extend_from_slice(&[0u8; 12]); // caps3, caps4, reserved2
        assert_eq!(out.len(), 128);
        for face in 0..6u8 {
            out.extend(std::iter::repeat(0x10 + face).take(face_bytes));
        }
        out
    }

    #[test]
    fn cube_atlas_packs_six_faces_in_3x2_cells() {
        let bytes = dxt1_cube(8);
        let atlas = dds_cube_atlas(&bytes).expect("cube atlas");
        assert_eq!(atlas.face_size, 8);
        assert_eq!(atlas.faces, 6);
        assert_eq!((atlas.columns, atlas.rows), (3, 2));
        assert_eq!((atlas.width, atlas.height), (24, 16));
        assert_eq!(atlas.format, DdsFormatClass::Bc1);
        // 24x16 BC1 = 6x4 blocks * 8 bytes.
        assert_eq!(atlas.data.len(), 6 * 4 * 8);
        // Each face is 2x2 blocks; face f lives at cell (f % 3, f / 3).
        for f in 0..6u32 {
            let (col, row) = atlas.face_cell(f).expect("cell");
            assert_eq!((col, row), (f % 3, f / 3));
            let blocks_x = atlas.width as usize / 4;
            for by in 0..2usize {
                let start = (((row as usize * 2 + by) * blocks_x) + col as usize * 2) * 8;
                assert!(
                    atlas.data[start..start + 16].iter().all(|&b| b == 0x10 + f as u8),
                    "face {f} block row {by} misplaced"
                );
            }
        }
        assert_eq!(atlas.face_cell(6), None);
    }

    #[test]
    fn cube_atlas_rejects_plain_2d_and_truncated_cubes() {
        let mut two_d = dxt1_cube(8);
        // Clear the cube map caps bits: a plain 2D DXT1 texture.
        two_d[112..116].copy_from_slice(&0x1000u32.to_le_bytes());
        assert!(dds_cube_atlas(&two_d).is_err());
        let mut truncated = dxt1_cube(8);
        truncated.truncate(truncated.len() - 8);
        assert!(dds_cube_atlas(&truncated).is_err());
        assert!(dds_cube_atlas(b"not a dds").is_err());
    }

    #[test]
    fn cube_atlas_rejects_mip_mapped_cubes() {
        // A cube map with a mip chain packs each face's chain back to back, so
        // the face stride is not `face_bytes`: `dds_cube_atlas` must refuse it
        // instead of reading faces 1..5 out of the mip tails.
        let mut mipped = dxt1_cube(8);
        // 8x8 face: full chain 8x8 -> 4x4 -> 2x2 -> 1x1 (4 levels) + the flag.
        mipped[28..32].copy_from_slice(&4u32.to_le_bytes());
        let flags = u32::from_le_bytes([mipped[8], mipped[9], mipped[10], mipped[11]]);
        mipped[8..12].copy_from_slice(&(flags | 0x20000).to_le_bytes());
        // Pad the payload so the failure is the mip check, not a truncated file.
        mipped.extend(std::iter::repeat(0u8).take(4096));
        let err = dds_cube_atlas(&mipped).expect_err("mip-mapped cube must be rejected");
        let msg = format!("{err}");
        assert!(
            msg.contains("mip levels"),
            "expected the mip-level diagnostic, got: {msg}"
        );
        // The base-level-only cube of the same size still packs.
        assert!(dds_cube_atlas(&dxt1_cube(8)).is_ok());
    }
}
