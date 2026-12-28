//! Plan 86 / M2 regressions: DDS header/mask validation, checked arithmetic,
//! A8 semantics and decode limits (never a panic on malformed headers).

use gwe_assets_xray::dds::{
    dds_cube_atlas, DdsFile, DdsFormatClass, DdsHeader, DdsPixelFormat, DDS_HEADER_SIZE,
    DDS_PIXELFORMAT_SIZE,
};

// ---------------------------------------------------------------------------
// Synthetic DDS builder
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
fn dds_raw(
    width: u32,
    height: u32,
    flags: u32,
    pitch: u32,
    mips: u32,
    pf_flags: u32,
    fourcc: &[u8; 4],
    bits: u32,
    masks: [u32; 4],
    payload: &[u8],
) -> Vec<u8> {
    let mut v = Vec::with_capacity(128 + payload.len());
    v.extend_from_slice(b"DDS ");
    v.extend_from_slice(&124u32.to_le_bytes()); // DDS_HEADER size
    v.extend_from_slice(&flags.to_le_bytes());
    v.extend_from_slice(&height.to_le_bytes());
    v.extend_from_slice(&width.to_le_bytes());
    v.extend_from_slice(&pitch.to_le_bytes());
    v.extend_from_slice(&0u32.to_le_bytes()); // depth
    v.extend_from_slice(&mips.to_le_bytes());
    for _ in 0..11 {
        v.extend_from_slice(&0u32.to_le_bytes());
    }
    v.extend_from_slice(&32u32.to_le_bytes()); // DDS_PIXELFORMAT size
    v.extend_from_slice(&pf_flags.to_le_bytes());
    v.extend_from_slice(fourcc);
    v.extend_from_slice(&bits.to_le_bytes());
    for m in masks {
        v.extend_from_slice(&m.to_le_bytes());
    }
    v.extend_from_slice(&0x1000u32.to_le_bytes()); // caps: TEXTURE
    for _ in 0..4 {
        v.extend_from_slice(&0u32.to_le_bytes());
    }
    assert_eq!(v.len(), 128);
    v.extend_from_slice(payload);
    v
}

/// Uncompressed (mask-described) DDS with `payload` bytes of pixel data.
fn unpacked(
    width: u32,
    height: u32,
    bits: u32,
    pf_flags: u32,
    masks: [u32; 4],
    payload: &[u8],
) -> Vec<u8> {
    dds_raw(width, height, 0x1007, 0, 1, pf_flags, &[0; 4], bits, masks, payload)
}

fn dx10_header(width: u32, height: u32, dxgi: u32, mips: u32, payload: &[u8]) -> Vec<u8> {
    let mut v = dds_raw(width, height, 0x1007, 0, mips, 0x4, b"DX10", 0, [0; 4], &[]);
    v.extend_from_slice(&dxgi.to_le_bytes());
    v.extend_from_slice(&3u32.to_le_bytes()); // TEXTURE2D
    v.extend_from_slice(&0u32.to_le_bytes());
    v.extend_from_slice(&1u32.to_le_bytes());
    v.extend_from_slice(&0u32.to_le_bytes());
    v.extend_from_slice(payload);
    v
}

// ---------------------------------------------------------------------------
// 1. Channel scaling: overflow in u32 -> rounding in u64
// ---------------------------------------------------------------------------

#[test]
fn full_width_red_mask_scales_without_overflow() {
    // Plan 86 / M2 reproduction: 1x1 "RGB32" whose red mask is 0xffffffff.
    // The old `(v * 255 + max / 2) / max` in u32 panicked in the debug profile
    // (overflow) and wrapped in release.
    let data = unpacked(1, 1, 32, 0x40, [0xffff_ffff, 0, 0, 0], &[0xff, 0xff, 0xff, 0xff]);
    let dds = DdsFile::parse(&data).expect("wide mask header is valid");
    assert_eq!(dds.format, DdsFormatClass::Unpacked { bits: 32 });
    assert_eq!(dds.rgba8.as_deref(), Some(&[255u8, 255, 255, 255][..]));

    let data = unpacked(1, 1, 32, 0x40, [0xffff_ffff, 0, 0, 0], &[0x00, 0x00, 0x00, 0x80]);
    let dds = DdsFile::parse(&data).expect("wide mask header is valid");
    // 0x80000000 / 0xFFFFFFFF = 0.5 -> rounds half up to 128.
    assert_eq!(dds.rgba8.as_deref(), Some(&[128u8, 128, 128, 255][..]));

    let data = unpacked(1, 1, 32, 0x40, [0xffff_ffff, 0, 0, 0], &[0, 0, 0, 0]);
    let dds = DdsFile::parse(&data).expect("wide mask header is valid");
    assert_eq!(dds.rgba8.as_deref(), Some(&[0u8, 0, 0, 255][..]));
}

#[test]
fn narrow_masks_round_to_full_range() {
    // 16 bpp RGB565: 5/6/5-bit channels.
    let mut px = Vec::new();
    for v in [0xF800u16, 0x07E0, 0x001F, 0x8000, 0xFFFF] {
        px.extend_from_slice(&v.to_le_bytes());
    }
    let data = unpacked(5, 1, 16, 0x40, [0xF800, 0x07E0, 0x001F, 0], &px);
    let dds = DdsFile::parse(&data).expect("rgb565");
    assert_eq!(dds.format, DdsFormatClass::Unpacked { bits: 16 });
    assert_eq!(
        dds.rgba8.as_deref(),
        Some(
            &[
                255, 0, 0, 255, // red
                0, 255, 0, 255, // green
                0, 0, 255, 255, // blue
                132, 0, 0, 255, // mid red (0x8000)
                255, 255, 255, 255,
            ][..]
        )
    );

    // 24 bpp packed RGB: 8-bit channels.
    let data = unpacked(
        1,
        1,
        24,
        0x40,
        [0x00FF_0000, 0x0000_FF00, 0x0000_00FF, 0],
        &[0x10, 0x20, 0x30],
    );
    let dds = DdsFile::parse(&data).expect("rgb24");
    assert_eq!(dds.format, DdsFormatClass::Unpacked { bits: 24 });
    assert_eq!(dds.rgba8.as_deref(), Some(&[0x30u8, 0x20, 0x10, 255][..]));

    // 16 bpp ARGB4444: 0xF15A = a=F, r=1, g=5, b=A.
    let data = unpacked(1, 1, 16, 0x41, [0x0F00, 0x00F0, 0x000F, 0xF000], &[0x5A, 0xF1]);
    let dds = DdsFile::parse(&data).expect("argb4444");
    assert_eq!(dds.rgba8.as_deref(), Some(&[0x11u8, 0x55, 0xAA, 0xFF][..]));
}

// ---------------------------------------------------------------------------
// 2. A8: white RGB with the alpha channel (straight alpha, as promised)
// ---------------------------------------------------------------------------

#[test]
fn a8_is_white_with_alpha() {
    // Plan 86 / M2 reproduction: A8 with value 128 used to decode as
    // [128, 128, 128, 128] (grey * alpha = double darkening under src-over).
    let data = unpacked(4, 1, 8, 0, [0, 0, 0, 0xFF], &[0, 128, 200, 255]);
    let dds = DdsFile::parse(&data).expect("a8");
    assert_eq!(dds.format, DdsFormatClass::Unpacked { bits: 8 });
    assert_eq!(
        dds.rgba8.as_deref(),
        Some(
            &[
                255, 255, 255, 0, 255, 255, 255, 128, 255, 255, 255, 200, 255, 255, 255, 255
            ][..]
        )
    );

    // DDPF_ALPHA flag set (as opposed to the mask-only files shipped in GW).
    let data = unpacked(1, 1, 8, 0x2, [0, 0, 0, 0xFF], &[128]);
    let dds = DdsFile::parse(&data).expect("a8 with DDPF_ALPHA");
    assert_eq!(dds.rgba8.as_deref(), Some(&[255u8, 255, 255, 128][..]));

    // L8 (luminance in red mask) stays grey with full alpha.
    let data = unpacked(1, 1, 8, 0x20000, [0xFF, 0, 0, 0], &[64]);
    let dds = DdsFile::parse(&data).expect("l8");
    assert_eq!(dds.rgba8.as_deref(), Some(&[64u8, 64, 64, 255][..]));

    // A8L8: luminance + alpha.
    let data = unpacked(1, 1, 16, 0x20001, [0x00FF, 0, 0, 0xFF00], &[64, 128]);
    let dds = DdsFile::parse(&data).expect("a8l8");
    assert_eq!(dds.rgba8.as_deref(), Some(&[64u8, 64, 64, 128][..]));
}

// ---------------------------------------------------------------------------
// 3. Mask validation before any pixel allocation
// ---------------------------------------------------------------------------

#[test]
fn invalid_masks_are_rejected_with_a_diagnostic() {
    // 24 bpp pixel cannot hold a mask that reaches bit 24..31.
    let data = unpacked(1, 1, 24, 0x40, [0xFF00_0000, 0x00FF_0000, 0x0000_FF00, 0], &[0, 0, 0]);
    let err = DdsFile::parse(&data).expect_err("24 bpp cannot use a 32-bit mask");
    let msg = format!("{err}");
    assert!(msg.contains("mask"), "diagnostic must name the mask: {msg}");

    // Overlapping channel masks.
    let data = unpacked(1, 1, 32, 0x40, [0x0000_00FF, 0x0000_00FF, 0, 0], &[0; 4]);
    let err = DdsFile::parse(&data).expect_err("overlapping masks");
    assert!(format!("{err}").contains("overlap"), "{err}");

    // Non-contiguous mask.
    let data = unpacked(1, 1, 32, 0x40, [0x00FF_00FF, 0, 0, 0], &[0; 4]);
    let err = DdsFile::parse(&data).expect_err("non-contiguous mask");
    assert!(format!("{err}").contains("contiguous"), "{err}");

    // 8 bpp pixel with a 16-bit alpha mask.
    let data = unpacked(1, 1, 8, 0x2, [0, 0, 0, 0xFFFF], &[0]);
    let err = DdsFile::parse(&data).expect_err("8 bpp cannot use a 16-bit mask");
    assert!(format!("{err}").contains("mask"), "{err}");

    // Header-only parse applies the same validation (no pixel decode).
    let data = unpacked(1, 1, 24, 0x40, [0xFF00_0000, 0x00FF_0000, 0x0000_FF00, 0], &[]);
    assert!(DdsFile::parse_header(&data).is_err());
}

// ---------------------------------------------------------------------------
// 4. Dimensions and decode limits checked before allocating
// ---------------------------------------------------------------------------

#[test]
fn oversized_headers_are_rejected_before_allocating() {
    // 65536 is the header limit; beyond it is rejected outright.
    let data = unpacked(65537, 1, 32, 0x40, [0xFF_0000, 0xFF00, 0xFF, 0], &[]);
    assert!(DdsFile::parse(&data).is_err());
    let data = unpacked(1, 0, 32, 0x40, [0xFF_0000, 0xFF00, 0xFF, 0], &[]);
    assert!(DdsFile::parse(&data).is_err());

    // 16384x16384 (268M pixels, 1 GiB RGBA) must not be decoded: the header
    // parses, decode reports a note and allocates nothing.
    let data = dds_raw(16384, 16384, 0x1007, 0, 1, 0x4, b"DXT1", 0, [0; 4], &[]);
    let dds = DdsFile::parse(&data).expect("header parses");
    assert!(dds.rgba8.is_none());
    let note = dds.decode_note.clone().unwrap_or_default();
    assert!(note.contains("too large"), "note: {note}");

    // 8192x8192 BC1 header without payload: header parses, the payload is
    // reported truncated instead of being panicked on / over-allocated.
    let data = dds_raw(8192, 8192, 0x1007, 0, 1, 0x4, b"DXT1", 0, [0; 4], &[]);
    let dds = DdsFile::parse(&data).expect("header parses");
    assert!(dds.rgba8.is_none());
    assert!(
        dds.decode_note.as_deref().unwrap_or("").contains("truncated"),
        "note: {:?}",
        dds.decode_note
    );

    // Mip count is clamped to the dimensions even when absurd.
    let data = dds_raw(4, 4, 0x1007, 0, u32::MAX, 0x4, b"DXT1", 0, [0; 4], &[0u8; 24]);
    let dds = DdsFile::parse(&data).expect("absurd mip count is clamped");
    assert_eq!(dds.mip_count(), 3);
    let chain = dds.mip_chain();
    assert_eq!(chain.levels, 3);
    assert_eq!(chain.mips.len(), 3);
}

#[test]
fn mip_chain_arithmetic_never_overflows() {
    // 65536x65536 unpacked 32 bpp: one level is 17 GiB (u64), the sum of the
    // 17-level chain is far outside u32 but inside u64/usize on 64-bit.
    // Declared full 17-level chain (plan 86 / M2 checked chain arithmetic).
    let data = dds_raw(
        65536,
        65536,
        0x1007,
        0,
        u32::MAX,
        0x40,
        &[0; 4],
        32,
        [0xFF_0000, 0xFF00, 0xFF, 0],
        &[],
    );
    let dds = DdsFile::parse_header(&data).expect("header parses");
    let chain = dds.mip_chain_for_len(usize::MAX);
    assert_eq!(chain.levels, 17);
    assert_eq!(chain.mips.len(), 17);
    assert_eq!(chain.base_bytes as u64, 65536u64 * 65536u64 * 4);
    assert!(chain.expected_bytes as u64 >= 65536u64 * 65536u64 * 4);
    // Against the real (header-only) buffer the chain is empty and truncated.
    let chain = dds.mip_chain();
    assert!(chain.mips.is_empty());
    assert!(chain.truncated);

    // The public level-size helper saturates instead of overflowing on
    // out-of-range arguments.
    assert!(DdsFormatClass::Unpacked { bits: 32 }.level_size(u32::MAX, u32::MAX) > 0);
    assert!(DdsFormatClass::Bc1.level_size(u32::MAX, u32::MAX) > 0);
}

// ---------------------------------------------------------------------------
// 5. Supported formats decode with the expected layout
// ---------------------------------------------------------------------------

#[test]
fn supported_unpacked_and_dx10_formats_decode() {
    // Legacy A8R8G8B8 with DDPF_RGB | DDPF_ALPHAPIXELS.
    let data = unpacked(1, 1, 32, 0x41, [0xFF_0000, 0xFF00, 0xFF, 0xFF00_0000], &[1, 2, 3, 4]);
    let dds = DdsFile::parse(&data).unwrap();
    assert_eq!(dds.rgba8.as_deref(), Some(&[3u8, 2, 1, 4][..]));

    // DX10 R8_UNORM (61): red mask only, grey luminance.
    let data = dx10_header(1, 1, 61, 1, &[128]);
    let dds = DdsFile::parse(&data).unwrap();
    assert_eq!(dds.format_desc, "DX10 R8_UNORM");
    assert_eq!(dds.rgba8.as_deref(), Some(&[128u8, 128, 128, 255][..]));

    // DX10 R8G8_UNORM (49): red + green, blue 0, alpha 255.
    let data = dx10_header(1, 1, 49, 1, &[10, 20]);
    let dds = DdsFile::parse(&data).unwrap();
    assert_eq!(dds.rgba8.as_deref(), Some(&[10u8, 20, 0, 255][..]));

    // DX10 B8G8R8A8_UNORM (87): channel order swapped.
    let data = dx10_header(1, 1, 87, 1, &[1, 2, 3, 4]);
    let dds = DdsFile::parse(&data).unwrap();
    assert_eq!(dds.rgba8.as_deref(), Some(&[3u8, 2, 1, 4][..]));

    // DX10 B5G6R5_UNORM (85): 16 bpp 5-6-5 layout (0xF800 = red).
    let data = dx10_header(1, 1, 85, 1, &[0x00, 0xF8]);
    let dds = DdsFile::parse(&data).unwrap();
    assert_eq!(dds.format, DdsFormatClass::Unpacked { bits: 16 });
    assert_eq!(dds.rgba8.as_deref(), Some(&[255u8, 0, 0, 255][..]));

    // DX10 B5G5R5A1_UNORM (86): 16 bpp 5-5-5-1 layout (0x7C00 = red, no alpha).
    let data = dx10_header(1, 1, 86, 1, &[0x00, 0x7C]);
    let dds = DdsFile::parse(&data).unwrap();
    assert_eq!(dds.format, DdsFormatClass::Unpacked { bits: 16 });
    assert_eq!(dds.rgba8.as_deref(), Some(&[255u8, 0, 0, 0][..]));

    // Unsupported fourCC: header parses, no decode, no panic.
    let data = dds_raw(4, 4, 0x1007, 0, 1, 0x4, b"XXXX", 0, [0; 4], &[0u8; 32]);
    let dds = DdsFile::parse(&data).unwrap();
    assert_eq!(dds.format, DdsFormatClass::Unsupported);
    assert!(dds.rgba8.is_none());
}

// ---------------------------------------------------------------------------
// 6. Random small headers never panic
// ---------------------------------------------------------------------------

struct Lcg(u64);
impl Lcg {
    fn next(&mut self) -> u32 {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        (self.0 >> 32) as u32
    }
    fn pick(&mut self, choices: &[u32]) -> u32 {
        let i = (self.next() as usize) % choices.len();
        choices[i]
    }
}

#[test]
fn random_small_headers_never_panic() {
    let mut rng = Lcg(0x86A_DD5);
    let fourccs: [&[u8; 4]; 7] = [b"DXT1", b"DXT3", b"DXT5", b"ATI2", b"BC4U", b"DX10", b"XXXX"];
    let mask_pool: [u32; 16] = [
        0,
        0xFF,
        0xFF00,
        0xFF_0000,
        0xFF00_0000,
        0x0F0F,
        0xFFFF_FFFF,
        0x00FF_00FF,
        0xFFFF,
        0x7FFF,
        0xFFF0,
        0x0000_00FF,
        0x0000_FF00,
        0x00FF_0000,
        0x8000_0000,
        0x100,
    ];
    let mut parsed_ok = 0u32;
    let mut decoded_ok = 0u32;
    for iter in 0..4000u32 {
        let payload_len = (rng.next() % 220) as usize;
        let mut payload = vec![0u8; payload_len];
        for b in &mut payload {
            *b = rng.next() as u8;
        }
        let width = match rng.next() % 4 {
            0 => rng.next() % 8,
            1 => rng.pick(&[1, 2, 3, 4, 5, 8, 16, 64, 512]),
            2 => rng.pick(&[256, 1024, 4096, 8192, 65536]),
            _ => rng.next() % 70000,
        };
        let height = match rng.next() % 4 {
            0 => rng.next() % 8,
            1 => rng.pick(&[1, 2, 3, 4, 5, 8, 16, 64, 512]),
            2 => rng.pick(&[256, 1024, 4096, 8192, 65536]),
            _ => rng.next() % 70000,
        };
        let flags = rng.pick(&[0x1, 0x1007, 0x2100F, 0x80000 | 0x1007, 0x8 | 0x1007, 0xFFFF_FFFF]);
        let pitch = rng.next();
        let mips = rng.pick(&[0, 1, 2, 3, 16, u32::MAX, 79]);
        let pf_flags = rng.pick(&[0, 0x1, 0x2, 0x4, 0x40, 0x41, 0x20000, 0x20001]);
        let fourcc = fourccs[(rng.next() as usize) % fourccs.len()];
        let bits = rng.pick(&[0, 8, 16, 24, 32, 7, 48, 64]);
        let masks = [
            rng.pick(&mask_pool),
            rng.pick(&mask_pool),
            rng.pick(&mask_pool),
            rng.pick(&mask_pool),
        ];
        let mut header = dds_raw(
            width, height, flags, pitch, mips, pf_flags, fourcc, bits, masks, &[],
        );
        // Truncate or keep the buffer to exercise short inputs.
        header.extend_from_slice(&payload);
        let cut = match rng.next() % 4 {
            0 => header.len().min((rng.next() % 160) as usize),
            _ => header.len(),
        };
        let bytes = &header[..cut];
        if let Ok(dds) = DdsFile::parse(bytes) {
            parsed_ok += 1;
            if let Some(rgba) = &dds.rgba8 {
                decoded_ok += 1;
                let w = dds.width() as usize;
                let h = dds.height() as usize;
                assert_eq!(
                    rgba.len(),
                    w.checked_mul(h).and_then(|p| p.checked_mul(4)).unwrap(),
                    "iter {iter}: decoded size mismatch"
                );
            }
            let _ = dds.mip_chain();
            let _ = dds.mip_chain_for_len(rng.next() as usize);
        }
        // The cube atlas path must not panic on garbage either.
        let _ = dds_cube_atlas(bytes);
    }
    assert!(parsed_ok > 0, "random headers should include parseable ones");
    let _ = decoded_ok;
}

// ---------------------------------------------------------------------------
// 7. API sanity: public header struct stays usable
// ---------------------------------------------------------------------------

#[test]
fn header_constants_and_struct_are_usable() {
    let data = unpacked(1, 1, 32, 0x41, [0xFF_0000, 0xFF00, 0xFF, 0xFF00_0000], &[1, 2, 3, 4]);
    let dds = DdsFile::parse(&data).unwrap();
    let h: &DdsHeader = &dds.header;
    assert_eq!(h.size, DDS_HEADER_SIZE);
    assert_eq!(h.pixel_format.size, DDS_PIXELFORMAT_SIZE);
    let pf: DdsPixelFormat = h.pixel_format;
    assert_eq!(pf.rgb_bit_count, 32);
    assert_eq!(pf.r_bit_mask, 0xFF_0000);
}

#[test]
fn dxgi_views_and_row_padding_never_change_neighboring_pixels() {
    for fmt in [34, 70, 73, 76, 79, 81, 82, 84, 89, 90, 92, 94] {
        let dds = DdsFile::parse(&dx10_header(1, 1, fmt, 1, &[0; 16])).unwrap();
        assert_eq!(dds.format, DdsFormatClass::Unsupported, "DXGI {fmt}");
        assert!(dds.rgba8.is_none());
    }
    let dds = DdsFile::parse(&dx10_header(1, 1, 75, 1, &[0; 16])).unwrap();
    assert_eq!(dds.format_desc, "DX10 BC2_UNORM_SRGB");
    let dds = DdsFile::parse(&dx10_header(1, 1, 88, 1, &[3, 2, 1, 0])).unwrap();
    assert_eq!(dds.rgba8.unwrap(), [1, 2, 3, 255]);
    let masks = [0xff, 0xff00, 0xff0000, 0];
    let mut bytes = dds_raw(1, 2, 0x100f, 4, 2, 0x40, &[0; 4], 24, masks,
        &[1, 2, 3, 200, 4, 5, 6, 201, 7, 8, 9]);
    let dds = DdsFile::parse(&bytes).unwrap();
    assert_eq!(dds.mip_data(&bytes, 1).unwrap(), [7, 8, 9]);
    assert_eq!(dds.rgba8.unwrap(), [1, 2, 3, 255, 4, 5, 6, 255]);
    bytes[20] = 2;
    assert!(DdsFile::parse_header(&bytes).is_err());
}
