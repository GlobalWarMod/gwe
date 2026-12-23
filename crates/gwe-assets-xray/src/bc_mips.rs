//! BC1..BC5 mip chain generation for block-compressed DDS files that store
//! only the base level (no stored mip chain — the majority of the GW textures).
//!
//! Approach: decode the base level to RGBA8 (`dds::decode_bc`), box-filter
//! every subsequent level (`max(1, w / 2) x max(1, h / 2)`, 2x2 average of
//! the valid source pixels) and re-encode the result into the same BC
//! format (BC1 4-colour / 3-colour + 1-bit alpha, BC2 4-bit alpha, BC3
//! 8-value alpha block, BC4 single channel, BC5 two channels). The encoder
//! mirrors the decoder palette math of [`crate::dds`] so the generated
//! levels round-trip through the CPU decoder.
//!
//! Costs: the decode/encode path works on RGBA8 buffers, which is slower
//! than a direct block-space filter but simpler and exact; measured on
//! 1024x1024 BC1 ~1-3 ms in release (see `bc_mips_bench`).
//!
//! Naming follows the DDS mip layout: `BcMipLevel.level == 0` is the base
//! level (not included in [`generate_bc_mips`]); generated levels are
//! tightly packed BC block payloads (`format.level_size(w, h)` bytes).

use crate::dds::{decode_bc, lerp, rgb565, DdsFile, DdsFormatClass};
use crate::error::{XrayError, XrayResult};

/// One generated (or re-encoded) BC mip level: tightly packed BC blocks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BcMipLevel {
    /// Mip level (`0` = base image).
    pub level: u32,
    /// Level width in pixels (`max(1, base_width >> level)`).
    pub width: u32,
    /// Level height in pixels (`max(1, base_height >> level)`).
    pub height: u32,
    /// Tightly packed BC blocks of this level.
    pub data: Vec<u8>,
}

impl BcMipLevel {
    /// Byte size of the level payload.
    pub fn len(&self) -> usize {
        self.data.len()
    }

    /// `true` when the level carries no bytes.
    pub fn is_empty(&self) -> bool {
        self.data.is_empty()
    }
}

fn bc_kind(class: DdsFormatClass) -> Option<u8> {
    match class {
        DdsFormatClass::Bc1 => Some(1),
        DdsFormatClass::Bc2 => Some(2),
        DdsFormatClass::Bc3 => Some(3),
        DdsFormatClass::Bc4 => Some(4),
        DdsFormatClass::Bc5 => Some(5),
        _ => None,
    }
}

fn check_rgba(width: u32, height: u32, rgba: &[u8]) -> XrayResult<()> {
    if width == 0 || height == 0 {
        return Err(XrayError::invalid(
            "bc encode",
            format!("zero dimension {width}x{height}"),
        ));
    }
    let need = width as usize * height as usize * 4;
    if rgba.len() < need {
        return Err(XrayError::invalid(
            "bc encode",
            format!("rgba buffer {} bytes, need {need}", rgba.len()),
        ));
    }
    Ok(())
}

/// Decodes one BC level payload into RGBA8 (`width * height * 4`).
pub fn decode_bc_level(
    class: DdsFormatClass,
    payload: &[u8],
    width: u32,
    height: u32,
) -> XrayResult<Vec<u8>> {
    let kind = bc_kind(class).ok_or_else(|| {
        XrayError::invalid("bc decode", format!("not a BC format: {class}"))
    })?;
    decode_bc(payload, width as usize, height as usize, kind).map_err(|e| {
        XrayError::invalid("bc decode", format!("{}x{}: {e}", width, height))
    })
}

// ---------------------------------------------------------------------------
// Encode
// ---------------------------------------------------------------------------

fn to565(rgb: [u8; 3]) -> u16 {
    let r = (rgb[0] as u32 * 31 + 127) / 255;
    let g = (rgb[1] as u32 * 63 + 127) / 255;
    let b = (rgb[2] as u32 * 31 + 127) / 255;
    ((r << 11) | (g << 5) | b) as u16
}

fn color_palette(c0: u16, c1: u16, four: bool) -> [[u8; 3]; 4] {
    let p0 = rgb565(c0);
    let p1 = rgb565(c1);
    let mut pal = [[0u8; 3]; 4];
    pal[0] = p0;
    pal[1] = p1;
    if four {
        pal[2] = [
            lerp(p0[0], p1[0], 2, 1, 3),
            lerp(p0[1], p1[1], 2, 1, 3),
            lerp(p0[2], p1[2], 2, 1, 3),
        ];
        pal[3] = [
            lerp(p0[0], p1[0], 1, 2, 3),
            lerp(p0[1], p1[1], 1, 2, 3),
            lerp(p0[2], p1[2], 1, 2, 3),
        ];
    } else {
        pal[2] = [
            lerp(p0[0], p1[0], 1, 1, 2),
            lerp(p0[1], p1[1], 1, 1, 2),
            lerp(p0[2], p1[2], 1, 1, 2),
        ];
    }
    pal
}

fn nearest_color(pal: &[[u8; 3]; 4], count: usize, px: [u8; 3]) -> usize {
    let mut best = 0usize;
    let mut best_d = u32::MAX;
    for (i, c) in pal.iter().take(count).enumerate() {
        let dr = c[0] as i32 - px[0] as i32;
        let dg = c[1] as i32 - px[1] as i32;
        let db = c[2] as i32 - px[2] as i32;
        let d = (dr * dr + dg * dg + db * db) as u32;
        if d < best_d {
            best_d = d;
            best = i;
        }
    }
    best
}

/// Picks two endpoints from the 16 pixels (the pair spanning the channel
/// with the largest range) and quantizes them to RGB565.
fn pick_endpoints(px: &[[u8; 4]; 16], use_mask: &[bool; 16]) -> (u16, u16, bool) {
    let mut any = false;
    let mut lo = [255u8; 3];
    let mut hi = [0u8; 3];
    for i in 0..16 {
        if !use_mask[i] {
            continue;
        }
        any = true;
        for k in 0..3 {
            lo[k] = lo[k].min(px[i][k]);
            hi[k] = hi[k].max(px[i][k]);
        }
    }
    if !any {
        return (0, 0, false);
    }
    // Axis of maximum range.
    let mut axis = 0usize;
    let mut range = 0i32;
    for k in 0..3 {
        let r = hi[k] as i32 - lo[k] as i32;
        if r > range {
            range = r;
            axis = k;
        }
    }
    let mut min_idx = 0usize;
    let mut max_idx = 0usize;
    let mut min_v = 255i32;
    let mut max_v = -1i32;
    for i in 0..16 {
        if !use_mask[i] {
            continue;
        }
        let v = px[i][axis] as i32;
        if v < min_v {
            min_v = v;
            min_idx = i;
        }
        if v > max_v {
            max_v = v;
            max_idx = i;
        }
    }
    let e0 = to565([px[min_idx][0], px[min_idx][1], px[min_idx][2]]);
    let e1 = to565([px[max_idx][0], px[max_idx][1], px[max_idx][2]]);
    (e0, e1, true)
}

/// Encodes a 4x4 colour block (8 bytes).
///
/// * `punch_through`: the block is BC1 and at least one pixel has alpha <
///   128 (3-colour mode + transparent index 3, `c0 <= c1`);
/// * otherwise 4-colour mode (`c0 > c1`, so the BC1 decoder takes the
///   opaque branch; BC2/BC3 colour blocks are always 4-colour).
fn encode_color_block(px: &[[u8; 4]; 16], punch_through: bool) -> [u8; 8] {
    let mut mask = [true; 16];
    if punch_through {
        for i in 0..16 {
            mask[i] = px[i][3] >= 128;
        }
    }
    let (e0, e1, any) = pick_endpoints(px, &mask);
    let (c0, c1) = if !any {
        (0u16, 0u16)
    } else if punch_through {
        // 3-colour mode: decoder requires c0 <= c1.
        if e0 <= e1 {
            (e0, e1)
        } else {
            (e1, e0)
        }
    } else {
        // 4-colour mode: BC1 decoder requires c0 > c1.
        if e0 > e1 {
            (e0, e1)
        } else if e1 > e0 {
            (e1, e0)
        } else {
            // Equal endpoints: force the strict ordering.
            if e0 < 0xFFFF {
                (e0 + 1, e0)
            } else {
                (e0, e0 - 1)
            }
        }
    };
    let pal = color_palette(c0, c1, !punch_through);
    let mut bits: u32 = 0;
    for i in 0..16 {
        let idx = if punch_through && px[i][3] < 128 {
            3
        } else {
            nearest_color(&pal, if punch_through { 3 } else { 4 }, [px[i][0], px[i][1], px[i][2]])
        };
        bits |= (idx as u32) << (i * 2);
    }
    let mut out = [0u8; 8];
    out[0..2].copy_from_slice(&c0.to_le_bytes());
    out[2..4].copy_from_slice(&c1.to_le_bytes());
    out[4..8].copy_from_slice(&bits.to_le_bytes());
    out
}

/// Encodes 16 channel values as a BC3-alpha / BC4 / BC5 block (8 bytes).
fn encode_alpha_block(vals: &[u8; 16]) -> [u8; 8] {
    let mut mn = 255u8;
    let mut mx = 0u8;
    for &v in vals {
        mn = mn.min(v);
        mx = mx.max(v);
    }
    let (a0, a1) = (mx, mn);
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
    for i in 0..16 {
        let v = vals[i] as i32;
        let mut best = 0usize;
        let mut best_d = i32::MAX;
        let count = if a0 > a1 { 8 } else { 8 };
        for (j, &p) in pal.iter().take(count).enumerate() {
            let d = (p as i32 - v).abs();
            if d < best_d {
                best_d = d;
                best = j;
            }
        }
        bits |= (best as u64) << (i * 3);
    }
    let mut out = [0u8; 8];
    out[0] = a0;
    out[1] = a1;
    out[2..8].copy_from_slice(&bits.to_le_bytes()[..6]);
    out
}

fn gather_block(rgba: &[u8], w: usize, h: usize, x: usize, y: usize) -> [[u8; 4]; 16] {
    let mut px = [[0u8; 4]; 16];
    for i in 0..16 {
        let sx = (x + (i % 4)).min(w - 1);
        let sy = (y + (i / 4)).min(h - 1);
        let o = (sy * w + sx) * 4;
        px[i] = [rgba[o], rgba[o + 1], rgba[o + 2], rgba[o + 3]];
    }
    px
}

fn channel_block(px: &[[u8; 4]; 16], ch: usize) -> [u8; 16] {
    let mut vals = [0u8; 16];
    for i in 0..16 {
        vals[i] = px[i][ch];
    }
    vals
}

/// Encodes an RGBA8 image into a BC1..BC5 payload (`DdsFormatClass` must be
/// a block-compressed class).
pub fn encode_bc(
    class: DdsFormatClass,
    rgba: &[u8],
    width: u32,
    height: u32,
) -> XrayResult<Vec<u8>> {
    let kind = bc_kind(class).ok_or_else(|| {
        XrayError::invalid("bc encode", format!("not a BC format: {class}"))
    })?;
    check_rgba(width, height, rgba)?;
    let w = width as usize;
    let h = height as usize;
    let bw = (w + 3) / 4;
    let bh = (h + 3) / 4;
    let block_bytes = class.block_bytes().unwrap_or(8) as usize;
    let mut out = vec![0u8; bw * bh * block_bytes];
    let mut off = 0usize;
    for by in 0..bh {
        for bx in 0..bw {
            let px = gather_block(rgba, w, h, bx * 4, by * 4);
            let dst = &mut out[off..off + block_bytes];
            match kind {
                1 => {
                    let transparent = px.iter().any(|p| p[3] < 128);
                    dst.copy_from_slice(&encode_color_block(&px, transparent));
                }
                2 => {
                    for i in 0..16 {
                        let n = (px[i][3] as u32 * 15 + 127) / 255;
                        dst[i / 2] |= (n as u8) << ((i % 2) * 4);
                    }
                    dst[8..16].copy_from_slice(&encode_color_block(&px, false));
                }
                3 => {
                    dst[0..8].copy_from_slice(&encode_alpha_block(&channel_block(&px, 3)));
                    dst[8..16].copy_from_slice(&encode_color_block(&px, false));
                }
                4 => {
                    dst.copy_from_slice(&encode_alpha_block(&channel_block(&px, 0)));
                }
                5 => {
                    dst[0..8].copy_from_slice(&encode_alpha_block(&channel_block(&px, 0)));
                    dst[8..16].copy_from_slice(&encode_alpha_block(&channel_block(&px, 1)));
                }
                _ => unreachable!(),
            }
            off += block_bytes;
        }
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// Mip generation
// ---------------------------------------------------------------------------

/// Box-filter downsample: `nw = max(1, w/2)`, `nh = max(1, h/2)`; each
/// destination pixel averages the valid pixels of its 2x2 source block
/// (edge pixels are not duplicated for odd dimensions).
fn downscale_box(rgba: &[u8], w: usize, h: usize) -> (Vec<u8>, usize, usize) {
    let nw = (w / 2).max(1);
    let nh = (h / 2).max(1);
    let mut out = vec![0u8; nw * nh * 4];
    for y in 0..nh {
        let sy0 = y * 2;
        let sy1 = sy0 + 1;
        for x in 0..nw {
            let sx0 = x * 2;
            let sx1 = sx0 + 1;
            let mut acc = [0u32; 4];
            let mut n = 0u32;
            for (yy, yvalid) in [(sy0, sy0 < h), (sy1, sy1 < h)] {
                if !yvalid {
                    continue;
                }
                for (xx, xvalid) in [(sx0, sx0 < w), (sx1, sx1 < w)] {
                    if !xvalid {
                        continue;
                    }
                    let o = (yy * w + xx) * 4;
                    for k in 0..4 {
                        acc[k] += rgba[o + k] as u32;
                    }
                    n += 1;
                }
            }
            let o = (y * nw + x) * 4;
            for k in 0..4 {
                out[o + k] = ((acc[k] + n / 2) / n.max(1)) as u8;
            }
        }
    }
    (out, nw, nh)
}

/// Generates the mip chain (`level 1..full_mip_count`) for a BC1..BC5 DDS
/// file that has no stored mips (`mip_count() == 1`).
///
/// * Returns `Ok(Vec::new())` when the file already declares more than one
///   mip level (nothing to generate) — the existing chain is kept as is;
/// * returns an error for non-block-compressed formats or a truncated base
///   level;
/// * `data` is the whole DDS file buffer (the base level is read through
///   `file.pixel_data(data)`).
pub fn generate_bc_mips(file: &DdsFile, data: &[u8]) -> XrayResult<Vec<BcMipLevel>> {
    let _z = gwe_profiler::zone!("assets/dds/bc_mips");
    let kind = bc_kind(file.format).ok_or_else(|| {
        XrayError::invalid(
            "bc mips",
            format!("{} is not block compressed", file.format),
        )
    })?;
    let base_w = file.width();
    let base_h = file.height();
    if base_w == 0 || base_h == 0 {
        return Err(XrayError::invalid("bc mips", "zero dimensions"));
    }
    if file.mip_count() > 1 {
        return Ok(Vec::new());
    }
    let base_size = file.format.level_size(base_w, base_h) as usize;
    let payload = file.pixel_data(data);
    if payload.len() < base_size {
        return Err(XrayError::invalid(
            "bc mips",
            format!(
                "base level truncated: need {base_size} bytes for {base_w}x{base_h} ({}), have {}",
                file.format,
                payload.len()
            ),
        ));
    }
    let full = file.full_mip_count();
    let mut out = Vec::with_capacity(full.saturating_sub(1) as usize);
    let mut cur = decode_bc(&payload[..base_size], base_w as usize, base_h as usize, kind)
        .map_err(|e| XrayError::invalid("bc mips", format!("base decode: {e}")))?;
    let mut w = base_w as usize;
    let mut h = base_h as usize;
    for level in 1..full {
        let (next, nw, nh) = downscale_box(&cur, w, h);
        let encoded = encode_bc(file.format, &next, nw as u32, nh as u32)?;
        out.push(BcMipLevel {
            level,
            width: nw as u32,
            height: nh as u32,
            data: encoded,
        });
        cur = next;
        w = nw;
        h = nh;
    }
    Ok(out)
}
