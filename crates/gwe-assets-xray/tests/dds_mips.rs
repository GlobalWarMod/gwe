//! DDS mip-chain tests: synthetic BC1/BC3/BC5 files with explicit level sizes,
//! truncation and `dwMipMapCount` corner cases, plus real DDS files from
//! `D:\Games\GlobalWarRust\gamedata` (when present).

use std::path::{Path, PathBuf};

use gwe_assets_xray::dds::{DdsFile, DdsFormatClass};

const DATA_ROOT: &str = r"D:\Games\GlobalWarRust\gamedata";

// ---------------------------------------------------------------------------
// Synthetic DDS builder
// ---------------------------------------------------------------------------

fn dds_header(
    width: u32,
    height: u32,
    pf_flags: u32,
    fourcc: &[u8; 4],
    bits: u32,
    masks: [u32; 4],
    mipmap_count: u32,
) -> Vec<u8> {
    let mut v = Vec::new();
    v.extend_from_slice(b"DDS ");
    v.extend_from_slice(&124u32.to_le_bytes());
    v.extend_from_slice(&0x1u32.to_le_bytes()); // flags
    v.extend_from_slice(&height.to_le_bytes());
    v.extend_from_slice(&width.to_le_bytes());
    v.extend_from_slice(&0u32.to_le_bytes()); // pitch/linear
    v.extend_from_slice(&0u32.to_le_bytes()); // depth
    v.extend_from_slice(&mipmap_count.to_le_bytes());
    for _ in 0..11 {
        v.extend_from_slice(&0u32.to_le_bytes());
    }
    v.extend_from_slice(&32u32.to_le_bytes()); // pf.size
    v.extend_from_slice(&pf_flags.to_le_bytes());
    v.extend_from_slice(fourcc);
    v.extend_from_slice(&bits.to_le_bytes());
    for m in masks {
        v.extend_from_slice(&m.to_le_bytes());
    }
    v.extend_from_slice(&0x1000u32.to_le_bytes()); // caps
    for _ in 0..4 {
        v.extend_from_slice(&0u32.to_le_bytes());
    }
    v
}

/// Legacy fourCC DDS: header + `payload` bytes.
fn dds_fourcc(width: u32, height: u32, fourcc: &[u8; 4], mips: u32, payload: usize) -> Vec<u8> {
    let mut v = dds_header(width, height, 0x4, fourcc, 0, [0; 4], mips);
    v.extend(std::iter::repeat(0xABu8).take(payload));
    v
}

/// DX10 DDS: legacy header (fourCC "DX10") + 20-byte extension + payload.
fn dds_dx10(width: u32, height: u32, dxgi: u32, mips: u32, payload: usize) -> Vec<u8> {
    let mut v = dds_header(width, height, 0x4, b"DX10", 0, [0; 4], mips);
    v.extend_from_slice(&dxgi.to_le_bytes());
    v.extend_from_slice(&3u32.to_le_bytes()); // TEXTURE2D
    v.extend_from_slice(&0u32.to_le_bytes());
    v.extend_from_slice(&1u32.to_le_bytes());
    v.extend_from_slice(&0u32.to_le_bytes());
    v.extend(std::iter::repeat(0xCDu8).take(payload));
    v
}

// ---------------------------------------------------------------------------
// Level sizes
// ---------------------------------------------------------------------------

#[test]
fn level_size_matches_block_and_pixel_layout() {
    // BC: max(1, ceil(w/4)) * max(1, ceil(h/4)) * block_bytes.
    assert_eq!(DdsFormatClass::Bc1.level_size(1024, 1024), 256 * 256 * 8);
    assert_eq!(DdsFormatClass::Bc1.level_size(8, 8), 2 * 2 * 8);
    assert_eq!(DdsFormatClass::Bc1.level_size(2, 2), 1 * 1 * 8);
    assert_eq!(DdsFormatClass::Bc1.level_size(1, 1), 8);
    assert_eq!(DdsFormatClass::Bc2.level_size(16, 16), 4 * 4 * 16);
    assert_eq!(DdsFormatClass::Bc3.level_size(1024, 512), 256 * 128 * 16);
    assert_eq!(DdsFormatClass::Bc4.level_size(4, 4), 8);
    assert_eq!(DdsFormatClass::Bc5.level_size(4, 4), 16);
    assert_eq!(DdsFormatClass::Bc5.level_size(5, 3), 2 * 1 * 16);
    // Unpacked: tight pixels.
    assert_eq!(
        DdsFormatClass::Unpacked { bits: 32 }.level_size(1024, 1024),
        1024 * 1024 * 4
    );
    assert_eq!(DdsFormatClass::Unpacked { bits: 24 }.level_size(5, 3), 45);
    assert_eq!(DdsFormatClass::Unpacked { bits: 8 }.level_size(16, 16), 256);
    assert_eq!(DdsFormatClass::Unsupported.level_size(4, 4), 0);

    assert_eq!(DdsFormatClass::Bc1.block_bytes(), Some(8));
    assert_eq!(DdsFormatClass::Bc2.block_bytes(), Some(16));
    assert_eq!(DdsFormatClass::Bc3.block_bytes(), Some(16));
    assert_eq!(DdsFormatClass::Bc4.block_bytes(), Some(8));
    assert_eq!(DdsFormatClass::Bc5.block_bytes(), Some(16));
    assert_eq!(DdsFormatClass::Unpacked { bits: 32 }.block_bytes(), None);
    assert_eq!(DdsFormatClass::Unpacked { bits: 24 }.bytes_per_pixel(), Some(3));
    assert_eq!(DdsFormatClass::Bc3.bytes_per_pixel(), None);
    assert!(DdsFormatClass::Bc3.is_compressed());
    assert!(!DdsFormatClass::Unpacked { bits: 32 }.is_compressed());
    assert!(!DdsFormatClass::Unsupported.is_compressed());
}

// ---------------------------------------------------------------------------
// Synthetic chains
// ---------------------------------------------------------------------------

#[test]
fn bc1_three_mips_offsets_and_sizes() {
    // 8x8 BC1: 2x2 blocks * 8 = 32; 4x4 -> 8; 2x2 -> one block = 8.
    let data = dds_fourcc(8, 8, b"DXT1", 3, 32 + 8 + 8);
    let dds = DdsFile::parse(&data).unwrap();
    assert_eq!(dds.format, DdsFormatClass::Bc1);
    assert!(dds.is_block_compressed());
    assert_eq!(dds.data_offset, 128);
    assert_eq!(dds.full_mip_count(), 4, "8x8 allows 4 levels");
    assert_eq!(dds.mip_count(), 3, "declared 3 levels");

    let chain = dds.mip_chain();
    assert!(chain.supported);
    assert!(!chain.truncated);
    assert_eq!(chain.declared, 3);
    assert_eq!(chain.full_chain, 4);
    assert_eq!(chain.levels, 3);
    assert_eq!(chain.mips.len(), 3);
    assert_eq!(
        chain
            .mips
            .iter()
            .map(|m| (m.level, m.width, m.height, m.offset, m.size))
            .collect::<Vec<_>>(),
        vec![
            (0, 8, 8, 128, 32),
            (1, 4, 4, 160, 8),
            (2, 2, 2, 168, 8),
        ]
    );
    assert_eq!(chain.total_bytes, 48);
    assert_eq!(chain.base_bytes, 32);
    assert_eq!(chain.expected_bytes, 48);
    assert!((chain.base_share() - 32.0 / 48.0).abs() < 1e-6);
    assert_eq!(chain.get(1).map(|m| m.offset), Some(160));
    assert!(chain.get(3).is_none());

    // Raw access mirrors the chain.
    assert_eq!(dds.pixel_data(&data).len(), 48);
    assert_eq!(dds.mip_data(&data, 0).unwrap().len(), 32);
    assert_eq!(dds.mip_data(&data, 1).unwrap().len(), 8);
    assert_eq!(dds.mip_data(&data, 1).unwrap()[0], 0xAB);
    assert!(dds.mip_data(&data, 3).is_none());
    assert!(dds.mip_data(&data, 0).unwrap().iter().all(|&b| b == 0xAB));
}

#[test]
fn bc3_and_bc5_chains() {
    // BC3 16x16, 2 mips: 4x4 blocks * 16 = 256; 8x8 -> 4 blocks * 16 = 64.
    let data = dds_fourcc(16, 16, b"DXT5", 2, 256 + 64);
    let dds = DdsFile::parse(&data).unwrap();
    assert_eq!(dds.format, DdsFormatClass::Bc3);
    let chain = dds.mip_chain();
    assert_eq!(chain.mips.len(), 2);
    assert_eq!((chain.mips[0].offset, chain.mips[0].size), (128, 256));
    assert_eq!((chain.mips[1].offset, chain.mips[1].size), (384, 64));
    assert_eq!(chain.total_bytes, 320);
    assert!(!chain.truncated);

    // BC5 (ATI2) 4x4 single mip: one 16-byte block; 2x2 is still one block.
    for dim in [4u32, 2, 1] {
        let data = dds_fourcc(dim, dim, b"ATI2", 1, 16);
        let dds = DdsFile::parse(&data).unwrap();
        assert_eq!(dds.format, DdsFormatClass::Bc5);
        let chain = dds.mip_chain();
        assert_eq!(chain.mips.len(), 1);
        assert_eq!(chain.mips[0].size, 16);
        assert_eq!(chain.total_bytes, 16);
    }

    // BC2 (DXT3) 8x8: 4 blocks * 16 = 64 bytes.
    let data = dds_fourcc(8, 8, b"DXT3", 1, 64);
    let dds = DdsFile::parse(&data).unwrap();
    assert_eq!(dds.format, DdsFormatClass::Bc2);
    assert_eq!(dds.mip_chain().mips[0].size, 64);
}

#[test]
fn zero_mipmap_count_means_one_level() {
    let data = dds_fourcc(64, 32, b"DXT1", 0, 16 * 8 * 8);
    let dds = DdsFile::parse(&data).unwrap();
    assert_eq!(dds.header.mipmap_count, 0);
    assert_eq!(dds.mip_count(), 1, "0 means a single level");
    assert_eq!(dds.full_mip_count(), 7, "64x32 allows 7 levels");
    let chain = dds.mip_chain();
    assert_eq!(chain.declared, 0);
    assert_eq!(chain.levels, 1);
    assert_eq!(chain.mips.len(), 1);
    assert_eq!(chain.mips[0].size, 16 * 8 * 8);
    assert_eq!(chain.total_bytes, chain.base_bytes);
    assert!(!chain.truncated);
}

#[test]
fn declared_levels_are_clamped_to_the_dimensions() {
    // 4x4 allows 3 levels (4, 2, 1); the header claims 10.
    let data = dds_fourcc(4, 4, b"DXT1", 10, 8 + 8 + 8);
    let dds = DdsFile::parse(&data).unwrap();
    assert_eq!(dds.full_mip_count(), 3);
    assert_eq!(dds.mip_count(), 3);
    let chain = dds.mip_chain();
    assert_eq!(chain.declared, 10);
    assert_eq!(chain.levels, 3);
    assert_eq!(chain.full_chain, 3);
    assert_eq!(chain.mips.len(), 3);
    assert_eq!(chain.total_bytes, 24);
    assert!(!chain.truncated, "the clamped chain fits the file");
}

#[test]
fn truncated_file_yields_a_cut_chain_and_a_flag() {
    // 16x16 BC3 with 3 declared levels: 256 + 64 + 16 = 336 bytes expected.
    // Give only 256 + 64 + 8 bytes of payload: the last level is partial.
    let data = dds_fourcc(16, 16, b"DXT5", 3, 256 + 64 + 8);
    let dds = DdsFile::parse(&data).unwrap();
    let chain = dds.mip_chain();
    assert!(chain.truncated);
    assert_eq!(chain.levels, 3, "declared levels");
    assert_eq!(chain.mips.len(), 2, "only the complete levels are listed");
    assert_eq!(chain.expected_bytes, 256 + 64 + 16);
    assert_eq!(chain.total_bytes, 256 + 64);
    assert_eq!(chain.base_bytes, 256);
    assert_eq!(chain.mips[1].offset + chain.mips[1].size, data.len() - 8);
    assert!(dds.mip_data(&data, 1).is_some());
    assert!(dds.mip_data(&data, 2).is_none(), "the partial level is not exposed");

    // A file cut inside the base level lists nothing at all.
    let data = dds_fourcc(16, 16, b"DXT5", 3, 100);
    let dds = DdsFile::parse(&data).unwrap();
    let chain = dds.mip_chain();
    assert!(chain.truncated);
    assert!(chain.mips.is_empty());
    assert_eq!(chain.base_bytes, 0);
    assert_eq!(chain.total_bytes, 0);
    assert_eq!(chain.expected_bytes, 256 + 64 + 16);
}

#[test]
fn header_only_parse_validates_against_an_explicit_file_len() {
    // Parse only the 128-byte header of an 8x8 BC1 file with 3 mips whose real
    // size is 128 + 32 + 8 + 8 = 176.
    let full = dds_fourcc(8, 8, b"DXT1", 3, 48);
    let header = &full[..128];
    let dds = DdsFile::parse_header(header).unwrap();
    // `file_len` is the prefix length -> the chain looks truncated...
    assert_eq!(dds.file_len, 128);
    assert!(dds.mip_chain().truncated);
    assert!(dds.mip_chain().mips.is_empty());
    // ...unless the caller passes the real file size (what `dds_stats` does).
    let chain = dds.mip_chain_for_len(full.len());
    assert!(!chain.truncated);
    assert_eq!(chain.mips.len(), 3);
    assert_eq!(chain.total_bytes, 48);
    // And `DdsFile::parse` on the whole buffer validates itself.
    let dds = DdsFile::parse(&full).unwrap();
    assert_eq!(dds.file_len, full.len());
    assert!(!dds.mip_chain().truncated);
}

#[test]
fn dx10_header_offsets_start_after_the_extension() {
    // DXGI 72 = BC1_UNORM, 16x16, 2 mips: 4x4 blocks * 8 = 128; 8x8 -> 4 * 8 = 32.
    let data = dds_dx10(16, 16, 72, 2, 128 + 32);
    let dds = DdsFile::parse(&data).unwrap();
    assert_eq!(dds.dxgi_format, Some(72));
    assert_eq!(dds.format, DdsFormatClass::Bc1);
    assert_eq!(dds.data_offset, 148);
    let chain = dds.mip_chain();
    assert_eq!(chain.mips.len(), 2);
    assert_eq!((chain.mips[0].offset, chain.mips[0].size), (148, 128));
    assert_eq!((chain.mips[1].offset, chain.mips[1].size), (276, 32));
    assert_eq!(chain.total_bytes, 160);
    assert!(!chain.truncated);
    assert_eq!(dds.pixel_data(&data).len(), 160);
    assert!(dds.mip_data(&data, 0).unwrap().iter().all(|&b| b == 0xCD));
}

#[test]
fn unsupported_format_reports_an_unsupported_chain() {
    let data = dds_fourcc(8, 8, b"XXXX", 3, 64);
    let dds = DdsFile::parse(&data).unwrap();
    assert_eq!(dds.format, DdsFormatClass::Unsupported);
    assert!(!dds.is_block_compressed());
    let chain = dds.mip_chain();
    assert!(!chain.supported);
    assert!(chain.mips.is_empty());
    assert_eq!(chain.declared, 3);
    assert_eq!(chain.levels, 3);
    assert_eq!(chain.total_bytes, 0);
}

#[test]
fn unpacked_32bpp_chain_halves_the_pixels() {
    let data = dds_header(
        8,
        8,
        0x40 | 0x1, // DDPF_RGB | DDPF_ALPHAPIXELS
        &[0; 4],
        32,
        [0x00ff_0000, 0x0000_ff00, 0x0000_00ff, 0xff00_0000],
        2,
    );
    let mut data = data;
    data.extend(std::iter::repeat(0x11u8).take(8 * 8 * 4 + 4 * 4 * 4));
    let dds = DdsFile::parse(&data).unwrap();
    assert_eq!(dds.format, DdsFormatClass::Unpacked { bits: 32 });
    assert!(!dds.is_block_compressed());
    let chain = dds.mip_chain();
    assert_eq!(chain.mips.len(), 2);
    assert_eq!((chain.mips[0].size, chain.mips[1].size), (256, 64));
    assert_eq!(chain.total_bytes, 320);
    assert!(!chain.truncated);
    assert_eq!(chain.mips[1].offset, 128 + 256);
}

// ---------------------------------------------------------------------------
// Real DDS files
// ---------------------------------------------------------------------------

fn check_chain(path: &Path) -> Option<DdsFile> {
    let data = std::fs::read(path).ok()?;
    let dds = DdsFile::parse_header(&data).ok()?;
    let chain = dds.mip_chain_for_len(data.len());
    assert!(chain.supported, "{}: unsupported format {}", path.display(), dds.format_desc);
    assert!(!chain.truncated, "{}: truncated chain", path.display());
    assert_eq!(chain.mips.len() as u32, chain.levels);
    let mut expect_off = dds.data_offset;
    let mut w = dds.header.width;
    let mut h = dds.header.height;
    let mut sum = 0usize;
    for (i, m) in chain.mips.iter().enumerate() {
        assert_eq!(m.level, i as u32, "{}: level index", path.display());
        assert_eq!((m.width, m.height), (w, h), "{}: dims halve per level", path.display());
        assert_eq!(m.offset, expect_off, "{}: contiguous mip data", path.display());
        assert_eq!(m.size as u64, dds.format.level_size(w, h), "{}: level size", path.display());
        assert!(m.offset + m.size <= data.len(), "{}: level inside the file", path.display());
        expect_off += m.size;
        sum += m.size;
        w = (w / 2).max(1);
        h = (h / 2).max(1);
    }
    assert_eq!(sum, chain.total_bytes, "{}: total bytes = sum of levels", path.display());
    assert_eq!(chain.base_bytes, chain.mips[0].size, "{}: base bytes", path.display());
    // `mip_data` agrees with the chain; level 0 == the start of the pixel data.
    let m0 = dds.mip_data(&data, 0).unwrap();
    assert_eq!(m0.len(), chain.base_bytes);
    assert_eq!(m0.as_ptr(), dds.pixel_data(&data).as_ptr());
    if let Some(last) = chain.mips.last() {
        let lv = dds.mip_data(&data, last.level).unwrap();
        assert_eq!(lv.len(), last.size);
        assert_eq!(lv[0], data[last.offset]);
    }
    // A full chain of a power-of-two compressed texture is close to 4/3 of the
    // base level (BC levels below 4x4 are padded to one block, so the exact
    // ratio is slightly higher: ~1.33..1.42 depending on the base size).
    if dds.format.is_compressed()
        && chain.levels > 1
        && chain.levels == chain.full_chain
        && w == 1
        && h == 1
        && dds.header.width.is_power_of_two()
        && dds.header.height.is_power_of_two()
        && dds.header.width >= 16
    {
        let ratio = chain.total_bytes as f64 / chain.base_bytes as f64;
        assert!(
            (1.30..=1.45).contains(&ratio),
            "{}: full chain ratio {ratio} (base {} B)",
            path.display(),
            chain.base_bytes
        );
    }
    Some(dds)
}

fn collect_dds(dir: &Path, out: &mut Vec<PathBuf>, limit: usize) {
    if out.len() >= limit {
        return;
    }
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in rd.flatten() {
        let p = entry.path();
        if p.is_dir() {
            collect_dds(&p, out, limit);
        } else if p.extension().is_some_and(|e| e.eq_ignore_ascii_case("dds")) {
            out.push(p);
        }
        if out.len() >= limit {
            return;
        }
    }
}

#[test]
fn real_dds_files_from_the_install() {
    let root = PathBuf::from(DATA_ROOT);
    if !root.join("textures").is_dir() {
        eprintln!("skip: {} not present", DATA_ROOT);
        return;
    }
    let mut files = Vec::new();
    collect_dds(&root.join("textures"), &mut files, 250);
    assert!(!files.is_empty(), "no .dds under textures/");
    let mut with_mips = 0;
    let mut bc = 0;
    let mut full_ratio_checked = 0;
    for f in &files {
        let dds = check_chain(f).unwrap_or_else(|| panic!("{}: header parse", f.display()));
        let chain = dds.mip_chain_for_len(std::fs::metadata(f).map(|m| m.len() as usize).unwrap_or(0));
        if chain.levels > 1 {
            with_mips += 1;
            if dds.format.is_compressed() && chain.levels == chain.full_chain {
                full_ratio_checked += 1;
            }
        }
        if dds.is_block_compressed() {
            bc += 1;
        }
    }
    assert!(bc > files.len() / 2, "most textures are BC: {bc} of {}", files.len());
    eprintln!(
        "checked {} real DDS files: {} with mip chains, {} BC, {} full chains",
        files.len(),
        with_mips,
        bc,
        full_ratio_checked
    );
}

#[test]
fn real_level_textures_sample() {
    let root = PathBuf::from(DATA_ROOT);
    for rel in [
        "levels/labx8/level_lods.dds",
        "levels/labx8/lmap#1_1.dds",
        "levels/factory/level_lods.dds",
        "textures/crete/crete_beton_0.dds",
    ] {
        let p = root.join(rel);
        if !p.is_file() {
            continue;
        }
        let lvl_dds = check_chain(&p).unwrap_or_else(|| panic!("{rel}: header parse"));
        let data = std::fs::read(&p).unwrap();
        let chain = lvl_dds.mip_chain_for_len(data.len());
        eprintln!(
            "{rel}: {}x{} {}, {} mip(s), base {} B, chain {} B (x{:.3})",
            lvl_dds.header.width,
            lvl_dds.header.height,
            lvl_dds.format_desc,
            chain.levels,
            chain.base_bytes,
            chain.total_bytes,
            chain.total_bytes as f64 / chain.base_bytes.max(1) as f64
        );
    }
}
