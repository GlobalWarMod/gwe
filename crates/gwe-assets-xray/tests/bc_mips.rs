//! BC1..BC5 mip generation tests: generated mips vs a CPU box average of the
//! decoded base level (per-channel mean absolute error bounds), punch-through
//! BC1 alpha coverage, error handling and dimensions.

use gwe_assets_xray::bc_mips::{decode_bc_level, encode_bc, generate_bc_mips};
use gwe_assets_xray::dds::{DdsFile, DdsFormatClass};

fn dds_bytes(fourcc: &[u8; 4], w: u32, h: u32, mips: u32, payload: &[u8]) -> Vec<u8> {
    let mut d = Vec::with_capacity(4 + 124 + payload.len());
    d.extend_from_slice(b"DDS ");
    d.extend_from_slice(&124u32.to_le_bytes()); // dwSize
    d.extend_from_slice(&0x1007u32.to_le_bytes()); // flags (no mipmap count flag unless mips>1)
    d.extend_from_slice(&h.to_le_bytes());
    d.extend_from_slice(&w.to_le_bytes());
    d.extend_from_slice(&0u32.to_le_bytes()); // pitchOrLinearSize
    d.extend_from_slice(&0u32.to_le_bytes()); // depth
    d.extend_from_slice(&mips.to_le_bytes());
    for _ in 0..11 {
        d.extend_from_slice(&0u32.to_le_bytes());
    }
    d.extend_from_slice(&32u32.to_le_bytes()); // pixel format size
    d.extend_from_slice(&0x4u32.to_le_bytes()); // DDPF_FOURCC
    d.extend_from_slice(fourcc);
    for _ in 0..5 {
        d.extend_from_slice(&0u32.to_le_bytes());
    }
    for _ in 0..5 {
        d.extend_from_slice(&0u32.to_le_bytes()); // caps..
    }
    d.extend_from_slice(payload);
    d
}

fn fourcc_of(class: DdsFormatClass) -> [u8; 4] {
    match class {
        DdsFormatClass::Bc1 => *b"DXT1",
        DdsFormatClass::Bc2 => *b"DXT3",
        DdsFormatClass::Bc3 => *b"DXT5",
        DdsFormatClass::Bc4 => *b"ATI1",
        DdsFormatClass::Bc5 => *b"ATI2",
        _ => panic!("not BC"),
    }
}

/// Test image: colour ramp along x (all channels affine in x, so the colours
/// of one 4x4 block lie on a line in RGB and BC1..BC3 can represent them
/// with 4 palette levels); alpha along y when `alpha_gradient`.
fn gradient(w: usize, h: usize, alpha_gradient: bool) -> Vec<u8> {
    let mut out = vec![0u8; w * h * 4];
    for y in 0..h {
        for x in 0..w {
            let o = (y * w + x) * 4;
            let fx = x as f32 / (w - 1) as f32;
            let fy = y as f32 / (h - 1) as f32;
            out[o] = (fx * 255.0) as u8;
            out[o + 1] = (40.0 + fx * 120.0) as u8;
            out[o + 2] = (200.0 - fx * 160.0) as u8;
            out[o + 3] = if alpha_gradient {
                (20.0 + fy * 235.0) as u8
            } else {
                255
            };
        }
    }
    out
}

fn box_avg(src: &[u8], w: usize, h: usize) -> (Vec<u8>, usize, usize) {
    let nw = (w / 2).max(1);
    let nh = (h / 2).max(1);
    let mut out = vec![0u8; nw * nh * 4];
    for y in 0..nh {
        for x in 0..nw {
            let mut acc = [0u32; 4];
            let mut n = 0u32;
            for dy in 0..2 {
                for dx in 0..2 {
                    let sx = x * 2 + dx;
                    let sy = y * 2 + dy;
                    if sx >= w || sy >= h {
                        continue;
                    }
                    let o = (sy * w + sx) * 4;
                    for k in 0..4 {
                        acc[k] += src[o + k] as u32;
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

/// Mean absolute error per channel between two same-size RGBA8 images.
fn channel_mae(a: &[u8], b: &[u8], channels: &[usize]) -> [f32; 4] {
    assert_eq!(a.len(), b.len());
    let n = a.len() / 4;
    let mut sum = [0f64; 4];
    for i in 0..n {
        for &k in channels {
            sum[k] += (a[i * 4 + k] as i32 - b[i * 4 + k] as i32).abs() as f64;
        }
    }
    let mut out = [0f32; 4];
    for &k in channels {
        out[k] = (sum[k] / n as f64) as f32;
    }
    out
}

fn check_chain(class: DdsFormatClass, rgba: &[u8], w: u32, h: u32, color_tol: f32, alpha_tol: f32) {
    let base = encode_bc(class, rgba, w, h).expect("encode base");
    assert_eq!(
        base.len(),
        class.level_size(w, h) as usize,
        "{class}: base payload size"
    );
    let bytes = dds_bytes(&fourcc_of(class), w, h, 1, &base);
    let file = DdsFile::parse(&bytes).expect("parse dds");
    assert_eq!(file.format, class);
    assert_eq!(file.mip_count(), 1);
    let mips = generate_bc_mips(&file, &bytes).expect("generate mips");
    let full = file.full_mip_count();
    assert_eq!(mips.len() as u32, full - 1, "{class}: generated level count");
    // Reference: decoded base level, then CPU box average per level.
    let mut reference = decode_bc_level(class, &base, w, h).expect("decode base");
    let mut rw = w as usize;
    let mut rh = h as usize;
    for (i, m) in mips.iter().enumerate() {
        assert_eq!(m.level, i as u32 + 1);
        let (next, nw, nh) = box_avg(&reference, rw, rh);
        assert_eq!(m.width as usize, nw, "{class}: level width");
        assert_eq!(m.height as usize, nh, "{class}: level height");
        assert_eq!(
            m.data.len(),
            class.level_size(m.width, m.height) as usize,
            "{class}: level{} payload size",
            m.level
        );
        let decoded = decode_bc_level(class, &m.data, m.width, m.height).expect("decode mip");
        let channels: &[usize] = match class {
            DdsFormatClass::Bc1 | DdsFormatClass::Bc2 | DdsFormatClass::Bc3 => &[0, 1, 2],
            DdsFormatClass::Bc4 | DdsFormatClass::Bc5 => &[0, 1],
            _ => unreachable!(),
        };
        let color = channel_mae(&decoded, &next, channels);
        for &k in channels {
            assert!(
                color[k] <= color_tol,
                "{class} level{}: channel {k} MAE {:.2} > {color_tol}",
                m.level,
                color[k]
            );
        }
        match class {
            DdsFormatClass::Bc2 => {
                let a = channel_mae(&decoded, &next, &[3]);
                assert!(a[3] <= alpha_tol, "{class} level{} alpha MAE {:.2}", m.level, a[3]);
            }
            DdsFormatClass::Bc3 => {
                let a = channel_mae(&decoded, &next, &[3]);
                assert!(a[3] <= alpha_tol, "{class} level{} alpha MAE {:.2}", m.level, a[3]);
            }
            DdsFormatClass::Bc4 | DdsFormatClass::Bc5 => {
                // BC4/BC5 decode puts the channel value in RGB; alpha is 255.
                let a = channel_mae(&decoded, &next, &[0, 1]);
                assert!(a[0] <= alpha_tol && a[1] <= alpha_tol);
            }
            _ => {}
        }
        reference = next;
        rw = nw;
        rh = nh;
    }
}

#[test]
fn bc1_mips_roundtrip() {
    let rgba = gradient(64, 64, false);
    check_chain(DdsFormatClass::Bc1, &rgba, 64, 64, 14.0, 8.0);
}

#[test]
fn bc2_mips_roundtrip() {
    let rgba = gradient(64, 64, true);
    check_chain(DdsFormatClass::Bc2, &rgba, 64, 64, 14.0, 12.0);
}

#[test]
fn bc3_mips_roundtrip() {
    let rgba = gradient(64, 64, true);
    check_chain(DdsFormatClass::Bc3, &rgba, 64, 64, 14.0, 7.0);
}

#[test]
fn bc4_bc5_mips_roundtrip() {
    let mut rgba = gradient(64, 64, true);
    // BC4 uses the R channel only; BC5 uses R and G (as decoded RGBA).
    check_chain(DdsFormatClass::Bc4, &rgba, 64, 64, 8.0, 8.0);
    for i in 0..(64 * 64) {
        rgba[i * 4 + 2] = 0;
    }
    check_chain(DdsFormatClass::Bc5, &rgba, 64, 64, 8.0, 8.0);
}

#[test]
fn bc1_punch_through_alpha_kept_and_mips_preserve_coverage() {
    // Left half opaque red, right half transparent (block-aligned boundary).
    let w = 64usize;
    let h = 64usize;
    let mut rgba = vec![0u8; w * h * 4];
    for y in 0..h {
        for x in 0..w {
            let o = (y * w + x) * 4;
            rgba[o] = 220;
            rgba[o + 1] = 40;
            rgba[o + 2] = 10;
            rgba[o + 3] = if x < w / 2 { 255 } else { 0 };
        }
    }
    let base = encode_bc(DdsFormatClass::Bc1, &rgba, w as u32, h as u32).unwrap();
    let decoded_base = decode_bc_level(DdsFormatClass::Bc1, &base, w as u32, h as u32).unwrap();
    // 1-bit alpha mode: transparent pixels decode to alpha 0, opaque to 255.
    assert_eq!(decoded_base[3], 255);
    assert_eq!(decoded_base[(w - 1) * 4 + 3], 0);
    let bytes = dds_bytes(b"DXT1", w as u32, h as u32, 1, &base);
    let file = DdsFile::parse(&bytes).unwrap();
    let mips = generate_bc_mips(&file, &bytes).unwrap();
    // Level 1 (32x32) keeps the 50/50 boundary: half the pixels opaque.
    let l1 = &mips[0];
    assert_eq!((l1.width, l1.height), (32, 32));
    let d1 = decode_bc_level(DdsFormatClass::Bc1, &l1.data, l1.width, l1.height).unwrap();
    let opaque = (0..32 * 32).filter(|&i| d1[i * 4 + 3] >= 128).count();
    assert_eq!(opaque, 32 * 16, "coverage preserved at level 1");
    // Colour stayed red-ish on the opaque side.
    assert!(d1[0] > 180 && d1[1] < 80 && d1[2] < 60);
    // Smallest level is 1x1 with roughly half alpha coverage collapsed to
    // either opaque or transparent (bounded threshold result).
    let last = mips.last().unwrap();
    assert_eq!((last.width, last.height), (1, 1));
    assert_eq!(last.data.len(), 8);
}

#[test]
fn bc_mips_error_cases_and_odd_dimensions() {
    // Odd dimensions: 5x3 → 2x1 → 1x1.
    let rgba = gradient(5, 3, false);
    // `gradient` divides by (w-1); 5 and 3 are > 1, fine.
    let base = encode_bc(DdsFormatClass::Bc1, &rgba, 5, 3).unwrap();
    let bytes = dds_bytes(b"DXT1", 5, 3, 1, &base);
    let file = DdsFile::parse(&bytes).unwrap();
    assert_eq!(file.full_mip_count(), 3, "5x3: 3 levels (5x3, 2x1, 1x1)");
    let mips = generate_bc_mips(&file, &bytes).unwrap();
    assert_eq!(mips.len(), 2);
    assert_eq!((mips[0].level, mips[0].width, mips[0].height), (1, 2, 1));
    assert_eq!((mips[1].level, mips[1].width, mips[1].height), (2, 1, 1));
    assert_eq!(mips[0].data.len(), 8);
    assert_eq!(mips[1].data.len(), 8);

    // Existing chain: nothing to generate.
    let mut two = dds_bytes(b"DXT1", 5, 3, 2, &base);
    let mut extra = vec![0u8; 8];
    extra.extend_from_slice(&[1, 2, 3, 4, 5, 6, 7, 8]);
    two.extend_from_slice(&extra);
    let file2 = DdsFile::parse(&two).unwrap();
    assert_eq!(file2.mip_count(), 2);
    assert!(generate_bc_mips(&file2, &two).unwrap().is_empty());

    // Truncated base payload.
    let short = dds_bytes(b"DXT1", 5, 3, 1, &base[..4]);
    let file3 = DdsFile::parse(&short).unwrap();
    assert!(generate_bc_mips(&file3, &short).is_err());

    // Non-BC format (unpacked 32 bpp).
    let mut d = Vec::new();
    d.extend_from_slice(b"DDS ");
    d.extend_from_slice(&124u32.to_le_bytes());
    d.extend_from_slice(&0x1007u32.to_le_bytes());
    d.extend_from_slice(&2u32.to_le_bytes());
    d.extend_from_slice(&2u32.to_le_bytes());
    d.extend_from_slice(&0u32.to_le_bytes());
    d.extend_from_slice(&0u32.to_le_bytes());
    d.extend_from_slice(&1u32.to_le_bytes());
    for _ in 0..11 {
        d.extend_from_slice(&0u32.to_le_bytes());
    }
    d.extend_from_slice(&32u32.to_le_bytes());
    d.extend_from_slice(&0x41u32.to_le_bytes()); // DDPF_RGB | DDPF_ALPHAPIXELS
    d.extend_from_slice(&[0u8; 4]);
    d.extend_from_slice(&32u32.to_le_bytes());
    d.extend_from_slice(&0x00ff_0000u32.to_le_bytes());
    d.extend_from_slice(&0x0000_ff00u32.to_le_bytes());
    d.extend_from_slice(&0x0000_00ffu32.to_le_bytes());
    d.extend_from_slice(&0xff00_0000u32.to_le_bytes());
    for _ in 0..5 {
        d.extend_from_slice(&0u32.to_le_bytes());
    }
    d.resize(d.len() + 2 * 2 * 4, 0);
    let file4 = DdsFile::parse(&d).unwrap();
    assert!(matches!(file4.format, DdsFormatClass::Unpacked { bits: 32 }));
    assert!(generate_bc_mips(&file4, &d).is_err());
}
