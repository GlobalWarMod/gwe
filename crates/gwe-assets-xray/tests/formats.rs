//! Synthetic + real-data tests for the X-Ray / GlobalWar format readers.

use std::path::PathBuf;

use gwe_assets::AssetRoot;
use gwe_assets_xray::dds::{DdsFile, DdsFormatClass};
use gwe_assets_xray::level::{
    level_chunk, CformMesh, GeomIndexBuffer, LevelAiHeader, LevelFile, LevelGeom, LevelGame, SpawnSummary,
    VertexElement,
};
use gwe_assets_xray::ogf::{
    chunk_id, mt_type, validate_vertex_payload, vertex_format_info, FSlideWindow, OgfFile,
    OgfHeader, OGF_VERTEXFORMAT_FVF_1L, OGF_VERTEXFORMAT_FVF_2L, OGF_VERTEXFORMAT_FVF_3L,
    OGF_VERTEXFORMAT_FVF_4L, OGF_VERTEXFORMAT_FVF_NL,
};
use gwe_assets_xray::omf::OmfFile;
use gwe_assets_xray::thm::ThmFile;

const DATA_INSTALL: &str = r"D:\Games\GlobalWarRust";

fn root() -> Option<AssetRoot> {
    let p = PathBuf::from(DATA_INSTALL);
    if p.join("gamedata").is_dir() {
        AssetRoot::open(p).ok()
    } else {
        None
    }
}

// ---------------------------------------------------------------------------
// Builders for synthetic X-Ray chunk streams
// ---------------------------------------------------------------------------

fn chunk(id: u32, payload: &[u8]) -> Vec<u8> {
    let mut v = Vec::with_capacity(8 + payload.len());
    v.extend_from_slice(&id.to_le_bytes());
    v.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    v.extend_from_slice(payload);
    v
}

fn cfg(parts: &[Vec<u8>]) -> Vec<u8> {
    let mut v = Vec::new();
    for p in parts {
        v.extend_from_slice(p);
    }
    v
}

fn z(s: &str) -> Vec<u8> {
    let mut v = s.as_bytes().to_vec();
    v.push(0);
    v
}

// ---------------------------------------------------------------------------
// DDS
// ---------------------------------------------------------------------------

fn dds_header(width: u32, height: u32, pf_flags: u32, fourcc: &[u8; 4], bits: u32, masks: [u32; 4]) -> Vec<u8> {
    let mut v = Vec::new();
    v.extend_from_slice(b"DDS ");
    v.extend_from_slice(&124u32.to_le_bytes());
    v.extend_from_slice(&0x1u32.to_le_bytes()); // flags
    v.extend_from_slice(&height.to_le_bytes());
    v.extend_from_slice(&width.to_le_bytes());
    v.extend_from_slice(&0u32.to_le_bytes()); // pitch/linear
    v.extend_from_slice(&0u32.to_le_bytes()); // depth
    v.extend_from_slice(&1u32.to_le_bytes()); // mip count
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
    v.extend_from_slice(&0u32.to_le_bytes());
    v.extend_from_slice(&0u32.to_le_bytes());
    v.extend_from_slice(&0u32.to_le_bytes());
    v.extend_from_slice(&0u32.to_le_bytes());
    v
}

#[test]
fn dds_bc1_synthetic() {
    // 4x4 BC1: c0 = 0xF800 (red), c1 = 0x001F (blue), all indices 0 -> red.
    let mut data = dds_header(4, 4, 0x4, b"DXT1", 0, [0; 4]);
    data.extend_from_slice(&0xF800u16.to_le_bytes());
    data.extend_from_slice(&0x001Fu16.to_le_bytes());
    data.extend_from_slice(&0u32.to_le_bytes());
    let dds = DdsFile::parse(&data).unwrap();
    assert_eq!(dds.format, DdsFormatClass::Bc1);
    assert_eq!((dds.width(), dds.height()), (4, 4));
    let rgba = dds.rgba8.as_ref().expect("bc1 decoded");
    assert_eq!(rgba.len(), 4 * 4 * 4);
    assert_eq!(&rgba[0..4], &[255, 0, 0, 255]);
    // index 3 used with c0>c1: (c0 + 2*c1)/3 -> (85, 0, 170, 255)? index=0 so all red.
}

#[test]
fn dds_bc1_punch_through_alpha() {
    // c0 <= c1 => 3-color + transparent black for index 3.
    let mut data = dds_header(4, 4, 0x4, b"DXT1", 0, [0; 4]);
    data.extend_from_slice(&0x001Fu16.to_le_bytes()); // c0 blue (low)
    data.extend_from_slice(&0xF800u16.to_le_bytes()); // c1 red (high) -> c0 <= c1
    // all pixels index 3 -> transparent black
    data.extend_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
    let dds = DdsFile::parse(&data).unwrap();
    let rgba = dds.rgba8.as_ref().unwrap();
    assert_eq!(&rgba[0..4], &[0, 0, 0, 0]);
}

#[test]
fn dds_bc3_and_bc2_synthetic() {
    // BC3 4x4: alpha block a0=200, a1=100 -> palette; indices all 0 => alpha 200; colour all red.
    let mut data = dds_header(4, 4, 0x4, b"DXT5", 0, [0; 4]);
    let mut alpha = [0u8; 8];
    alpha[0] = 200;
    alpha[1] = 100;
    data.extend_from_slice(&alpha);
    data.extend_from_slice(&0xF800u16.to_le_bytes());
    data.extend_from_slice(&0x001Fu16.to_le_bytes());
    data.extend_from_slice(&0u32.to_le_bytes());
    let dds = DdsFile::parse(&data).unwrap();
    assert_eq!(dds.format, DdsFormatClass::Bc3);
    let rgba = dds.rgba8.as_ref().unwrap();
    assert_eq!(&rgba[0..4], &[255, 0, 0, 200]);

    // BC2 (DXT3): explicit 4-bit alpha = 0xF for all -> 255, colour blue index 0.
    let mut data = dds_header(4, 4, 0x4, b"DXT3", 0, [0; 4]);
    data.extend_from_slice(&[0xFFu8; 8]); // alpha all 0xF
    data.extend_from_slice(&0xF800u16.to_le_bytes());
    data.extend_from_slice(&0x001Fu16.to_le_bytes());
    data.extend_from_slice(&0u32.to_le_bytes());
    let dds = DdsFile::parse(&data).unwrap();
    assert_eq!(dds.format, DdsFormatClass::Bc2);
    let rgba = dds.rgba8.as_ref().unwrap();
    assert_eq!(&rgba[0..4], &[255, 0, 0, 255]);
}

#[test]
fn dds_unpacked_masks_synthetic() {
    // 2x2 A8R8G8B8 (BGRA in memory): r=0x00ff0000 g=0x0000ff00 b=0x000000ff a=0xff000000.
    let mut data = dds_header(2, 2, 0x41, &[0; 4], 32, [0x00ff_0000, 0x0000_ff00, 0x0000_00ff, 0xff00_0000]);
    // pixels: (B=10,G=20,R=30,A=255) etc.
    for (r, g, b, a) in [(1u8, 2u8, 3u8, 255u8), (10, 20, 30, 40), (200, 100, 50, 128), (255, 255, 255, 0)] {
        data.extend_from_slice(&[b, g, r, a]);
    }
    let dds = DdsFile::parse(&data).unwrap();
    assert_eq!(dds.format, DdsFormatClass::Unpacked { bits: 32 });
    let rgba = dds.rgba8.as_ref().unwrap();
    assert_eq!(rgba.len(), 2 * 2 * 4);
    assert_eq!(&rgba[0..4], &[1, 2, 3, 255]);
    assert_eq!(&rgba[4..8], &[10, 20, 30, 40]);
    assert_eq!(&rgba[8..12], &[200, 100, 50, 128]);
    assert_eq!(&rgba[12..16], &[255, 255, 255, 0]);
}

#[test]
fn dds_dx10_rgba8_synthetic() {
    let mut data = dds_header(1, 1, 0x4, b"DX10", 0, [0; 4]);
    // DDS_HEADER_DXT10
    data.extend_from_slice(&28u32.to_le_bytes()); // R8G8B8A8_UNORM
    data.extend_from_slice(&3u32.to_le_bytes()); // TEXTURE2D
    data.extend_from_slice(&0u32.to_le_bytes());
    data.extend_from_slice(&1u32.to_le_bytes());
    data.extend_from_slice(&0u32.to_le_bytes());
    data.extend_from_slice(&[1, 2, 3, 4]);
    let dds = DdsFile::parse(&data).unwrap();
    assert_eq!(dds.dxgi_format, Some(28));
    assert_eq!(dds.format_desc, "DX10 R8G8B8A8_UNORM");
    assert_eq!(dds.rgba8.as_deref(), Some(&[1u8, 2, 3, 4][..]));
}

#[test]
fn dds_rejects_garbage() {
    assert!(DdsFile::parse(b"not a dds file").is_err());
}

#[test]
fn dds_real_samples() {
    let Some(root) = root() else {
        eprintln!("skip: {} not present", DATA_INSTALL);
        return;
    };
    let mut checked = 0;
    for vp in [
        "textures/crete/crete_beton_0.dds",
        "textures/sky/sky.dds",
        "levels/labx8/level_lods.dds",
        "levels/labx8/lmap#1_1.dds",
    ] {
        if !root.exists(vp) {
            continue;
        }
        let data = root.read(vp).unwrap();
        let dds = DdsFile::parse(&data).unwrap_or_else(|e| panic!("{vp}: {e}"));
        assert!(dds.width() > 0 && dds.height() > 0);
        let rgba = dds.rgba8.as_ref().unwrap_or_else(|| panic!("{vp}: no decode"));
        assert_eq!(rgba.len(), dds.width() as usize * dds.height() as usize * 4);
        checked += 1;
    }
    assert!(checked > 0, "no real DDS sample found under textures/levels");
}

// ---------------------------------------------------------------------------
// OGF
// ---------------------------------------------------------------------------

fn ogf_header_bytes(vtype: u8, shader_id: u16) -> Vec<u8> {
    let mut v = Vec::new();
    v.push(4); // format version
    v.push(vtype);
    v.extend_from_slice(&shader_id.to_le_bytes());
    for f in [-1.0f32, -2.0, -3.0, 1.0, 2.0, 3.0, 0.0, 0.0, 0.0, 5.0] {
        v.extend_from_slice(&f.to_le_bytes());
    }
    v
}

#[test]
fn ogf_synthetic_skeleton_visual() {
    let mut chunks = Vec::new();
    chunks.push(chunk(chunk_id::OGF_HEADER, &ogf_header_bytes(mt_type::MT_SKELETON_GEOMDEF_PM, 7)));
    let mut tex = z("tex_a, tex_b");
    tex.extend_from_slice(&z("models\\test_shader"));
    chunks.push(chunk(chunk_id::OGF_TEXTURE, &tex));
    // Vertices: 2 skinned 1L verts (60 bytes each) with format 1.
    let mut verts = Vec::new();
    verts.extend_from_slice(&OGF_VERTEXFORMAT_FVF_1L.to_le_bytes());
    verts.extend_from_slice(&2u32.to_le_bytes());
    verts.extend_from_slice(&vec![0xAAu8; 120]);
    chunks.push(chunk(chunk_id::OGF_VERTICES, &verts));
    // Indices: 3 u16.
    let mut idx = Vec::new();
    idx.extend_from_slice(&3u32.to_le_bytes());
    idx.extend_from_slice(&[0, 1, 2, 0, 0, 0]);
    chunks.push(chunk(chunk_id::OGF_INDICES, &idx));
    // SWIDATA: 4 reserved + count 1 + 1 window.
    let mut swi = Vec::new();
    for _ in 0..4 {
        swi.extend_from_slice(&0u32.to_le_bytes());
    }
    swi.extend_from_slice(&1u32.to_le_bytes());
    swi.extend_from_slice(&0u32.to_le_bytes()); // offset
    swi.extend_from_slice(&1u16.to_le_bytes()); // num_tris
    swi.extend_from_slice(&3u16.to_le_bytes()); // num_verts
    chunks.push(chunk(chunk_id::OGF_SWIDATA, &swi));
    // Bones: 1 bone with parent "".
    let mut bones = Vec::new();
    bones.extend_from_slice(&1u32.to_le_bytes());
    bones.extend_from_slice(&z("root"));
    bones.extend_from_slice(&z(""));
    for _ in 0..15 {
        bones.extend_from_slice(&0.5f32.to_le_bytes());
    }
    chunks.push(chunk(chunk_id::OGF_S_BONE_NAMES, &bones));
    // Motion refs 2: count 1 + name.
    let mut refs = Vec::new();
    refs.extend_from_slice(&1u32.to_le_bytes());
    refs.extend_from_slice(&z("test_idle.omf"));
    chunks.push(chunk(chunk_id::OGF_S_MOTION_REFS2, &refs));
    chunks.push(chunk(99, b"unknown payload"));

    let data = cfg(&chunks);
    let ogf = OgfFile::parse(&data).unwrap();
    assert_eq!(ogf.header.format_version, 4);
    assert_eq!(ogf.header.vtype, mt_type::MT_SKELETON_GEOMDEF_PM);
    assert_eq!(ogf.header.shader_id, 7);
    assert_eq!(ogf.header.bbox_min, [-1.0, -2.0, -3.0]);
    assert_eq!(ogf.header.bbox_max, [1.0, 2.0, 3.0]);
    assert_eq!(ogf.header.bsphere, [0.0, 0.0, 0.0, 5.0]);
    assert_eq!(ogf.shader_name(), Some("models\\test_shader"));
    assert_eq!(ogf.texture_names(), &["tex_a".to_owned(), "tex_b".to_owned()]);
    let v = ogf.vertices.as_ref().unwrap();
    assert_eq!(v.count, 2);
    assert_eq!(v.stride, 60);
    assert_eq!(v.raw.len(), 120);
    let i = ogf.indices.as_ref().unwrap();
    assert_eq!(i.count, 3);
    assert_eq!(i.raw.len(), 6);
    assert_eq!(ogf.vertex_count(), 2);
    assert_eq!(ogf.index_count(), 3);
    assert_eq!(ogf.swi.as_ref().unwrap().sw.len(), 1);
    assert_eq!(
        ogf.swi.as_ref().unwrap().sw[0],
        FSlideWindow {
            offset: 0,
            num_tris: 1,
            num_verts: 3
        }
    );
    assert_eq!(ogf.bones.len(), 1);
    assert_eq!(ogf.bones[0].name, "root");
    assert_eq!(ogf.bones[0].parent, "");
    assert_eq!(ogf.bones[0].obb.halfsize, [0.5, 0.5, 0.5]);
    assert_eq!(ogf.motion_refs, vec!["test_idle.omf".to_owned()]);
    assert_eq!(ogf.unknown_chunks, vec![(99, 15)]);
    assert!(ogf.warnings.is_empty(), "warnings: {:?}", ogf.warnings);
}

#[test]
fn ogf_synthetic_children_and_gcontainer() {
    // Child: FVF XYZ|NORMAL|TEX1 (0x112) => 12 + 12 + 8 = 32 bytes per vertex, 1 vert, 3 indices.
    let mut child = Vec::new();
    child.push(chunk(chunk_id::OGF_HEADER, &ogf_header_bytes(mt_type::MT_NORMAL, 1)));
    let mut cv = Vec::new();
    cv.extend_from_slice(&0x112u32.to_le_bytes());
    cv.extend_from_slice(&1u32.to_le_bytes());
    cv.extend_from_slice(&vec![0u8; 32]);
    child.push(chunk(chunk_id::OGF_VERTICES, &cv));
    let mut ci = Vec::new();
    ci.extend_from_slice(&3u32.to_le_bytes());
    ci.extend_from_slice(&[0, 0, 0, 0, 0, 0]);
    child.push(chunk(chunk_id::OGF_INDICES, &ci));

    let children_payload = chunk(0, &cfg(&child));
    let mut parent = Vec::new();
    parent.push(chunk(chunk_id::OGF_HEADER, &ogf_header_bytes(mt_type::MT_HIERRARHY, 0)));
    parent.push(chunk(chunk_id::OGF_CHILDREN, &children_payload));
    // GCONTAINER: vb id/base/count + ib id/base/count.
    let mut gc = Vec::new();
    for v in [39u32, 2250, 1024, 15, 314313, 2112] {
        gc.extend_from_slice(&v.to_le_bytes());
    }
    parent.push(chunk(chunk_id::OGF_GCONTAINER, &gc));

    let ogf = OgfFile::parse(&cfg(&parent)).unwrap();
    assert_eq!(ogf.children.len(), 1);
    assert_eq!(ogf.children[0].vertex_count(), 1);
    assert_eq!(ogf.children[0].indices.as_ref().unwrap().count, 3);
    assert_eq!(ogf.vertex_count(), 1024);
    assert_eq!(ogf.total_vertex_count(), 1025);
    let c = ogf.container.unwrap();
    assert_eq!(c.vertex.id, 39);
    assert_eq!(c.vertex.base, 2250);
    assert_eq!(c.vertex.count, 1024);
    assert_eq!(c.index.id, 15);
    assert_eq!(c.index.base, 314313);
    assert_eq!(c.index.count, 2112);
}

#[test]
fn ogf_real_samples() {
    let Some(root) = root() else {
        eprintln!("skip: {} not present", DATA_INSTALL);
        return;
    };
    let samples = [
        "meshes/weapons/pm/wpn_pm.ogf",
        "meshes/physics/box/box_1a.ogf",
        "meshes/actors/stalker_hero/stalker_hero_1.ogf",
    ];
    let mut ok = 0;
    for vp in samples {
        if !root.exists(vp) {
            continue;
        }
        let data = root.read(vp).unwrap();
        let ogf = OgfFile::parse(&data).unwrap_or_else(|e| panic!("{vp}: {e}"));
        assert_eq!(ogf.header.format_version, 4);
        assert!(ogf.warnings.is_empty(), "{vp} warnings: {:?}", ogf.warnings);
        assert!(!ogf.bones.is_empty(), "{vp} has bones");
        assert!(!ogf.children.is_empty(), "{vp} has children");
        assert!(ogf.total_vertex_count() > 0, "{vp} has vertices");
        assert!(ogf.index_count() > 0 || ogf.children.iter().any(|c| c.index_count() > 0));
        ok += 1;
    }
    assert!(ok > 0, "no real OGF sample found");
}

// ---------------------------------------------------------------------------
// Wave 81A G1: truncated vertex payloads must be rejected, never panic
// ---------------------------------------------------------------------------

fn ogf_with_vertex_chunk(vtype: u8, format: u32, count: u32, raw: &[u8]) -> Vec<u8> {
    let mut verts = Vec::new();
    verts.extend_from_slice(&format.to_le_bytes());
    verts.extend_from_slice(&count.to_le_bytes());
    verts.extend_from_slice(raw);
    cfg(&[
        chunk(chunk_id::OGF_HEADER, &ogf_header_bytes(vtype, 0)),
        chunk(chunk_id::OGF_VERTICES, &verts),
    ])
}

/// Skeleton formats `1L..4L` / `NL` in both the constant and legacy literal
/// encodings, plus a static FVF declaration (`0x112`).
const VERTEX_FORMATS: [(u32, usize); 10] = [
    (OGF_VERTEXFORMAT_FVF_1L, 60),
    (1, 60),
    (OGF_VERTEXFORMAT_FVF_2L, 64),
    (2, 64),
    (OGF_VERTEXFORMAT_FVF_3L, 70),
    (3, 70),
    (OGF_VERTEXFORMAT_FVF_4L, 76),
    (4, 76),
    (OGF_VERTEXFORMAT_FVF_NL, 56),
    (0x112, 32),
];

#[test]
fn ogf_truncated_vertex_payload_is_rejected_for_all_formats() {
    // The reproduction from plan 81 G1: format 1L, 3 vertices, 24 bytes
    // instead of 180. Parse stays lenient (a warning, `vertices: None`) and
    // the validator returns a diagnostic error — neither panics.
    let fixture = ogf_with_vertex_chunk(mt_type::MT_SKELETON_GEOMDEF_ST, 1, 3, &[0u8; 24]);
    let ogf = OgfFile::parse(&fixture).expect("lenient parse");
    assert!(ogf.vertices.is_none());
    assert!(
        ogf.warnings.iter().any(|w| w.contains("OGF_VERTICES")),
        "warnings: {:?}",
        ogf.warnings
    );
    let err = validate_vertex_payload(1, 3, 24).expect_err("short 1L payload");
    let msg = err.to_string();
    assert!(msg.contains("truncated") && msg.contains("180") && msg.contains("24"), "{msg}");

    for (format, stride) in VERTEX_FORMATS {
        let vtype = if format == 0x112 {
            mt_type::MT_NORMAL
        } else {
            mt_type::MT_SKELETON_GEOMDEF_ST
        };
        let count = 3u32;
        let exact = count as usize * stride;
        // Short slices: 0, 1, 8 bytes and one byte short of the array.
        for len in [0usize, 1, 8, exact - 1] {
            let data = ogf_with_vertex_chunk(vtype, format, count, &vec![0u8; len]);
            let ogf = OgfFile::parse(&data).unwrap_or_else(|e| panic!("0x{format:08X} len {len}: {e}"));
            assert!(ogf.vertices.is_none(), "0x{format:08X} len {len} must not parse");
            assert!(
                ogf.warnings.iter().any(|w| w.contains("OGF_VERTICES")),
                "0x{format:08X} len {len} warnings: {:?}",
                ogf.warnings
            );
            let err = validate_vertex_payload(format, count, len)
                .expect_err("short payload must be rejected");
            let msg = err.to_string();
            assert!(
                msg.contains("truncated") && msg.contains(&format!("0x{format:08X}")),
                "0x{format:08X} len {len}: {msg}"
            );
        }

        // Exact length parses and keeps the format-defined stride.
        let data = ogf_with_vertex_chunk(vtype, format, count, &vec![0u8; exact]);
        let ogf = OgfFile::parse(&data).unwrap_or_else(|e| panic!("0x{format:08X} exact: {e}"));
        assert!(ogf.warnings.is_empty(), "0x{format:08X}: {:?}", ogf.warnings);
        let v = ogf.vertices.as_ref().expect("exact vertices");
        assert_eq!(v.count, count);
        assert_eq!(v.stride as usize, stride);
        assert_eq!(v.raw.len(), exact);
        let info = vertex_format_info(format).unwrap_or_else(|e| panic!("0x{format:08X}: {e}"));
        assert_eq!(info.stride, stride);
        assert!(info.pos + 12 <= stride);

        // Trailing extra bytes are tolerated (not guessed into a new stride).
        let data = ogf_with_vertex_chunk(vtype, format, count, &vec![0u8; exact + 7]);
        let ogf = OgfFile::parse(&data).unwrap_or_else(|e| panic!("0x{format:08X} extra: {e}"));
        assert!(ogf.warnings.is_empty(), "0x{format:08X}: {:?}", ogf.warnings);
        let v = ogf.vertices.as_ref().expect("extra-bytes vertices");
        assert_eq!(v.stride as usize, stride);
        assert_eq!(v.raw.len(), exact + 7);
        assert_eq!(validate_vertex_payload(format, count, exact + 7).unwrap().stride, stride);
    }
}

#[test]
fn ogf_unknown_vertex_formats_and_large_counts_are_diagnosed() {
    // Unknown declaration (format 0): diagnosed, no stride guessed from
    // divisibility (3 verts x 32 bytes used to derive stride 32).
    let data = ogf_with_vertex_chunk(mt_type::MT_SKELETON_GEOMDEF_ST, 0, 3, &[0u8; 96]);
    let ogf = OgfFile::parse(&data).unwrap();
    assert!(ogf.vertices.is_none());
    assert!(ogf.warnings.iter().any(|w| w.contains("OGF_VERTICES")));
    let msg = validate_vertex_payload(0, 3, 96).unwrap_err().to_string();
    assert!(msg.contains("0x00000000"), "{msg}");

    // FVF without position bits (only DIFFUSE -> 4 bytes): diagnosed.
    let msg = validate_vertex_payload(0x040, 1, 4).unwrap_err().to_string();
    assert!(msg.contains("no position"), "{msg}");
    assert!(vertex_format_info(0x040).is_err());

    // Huge counter with a tiny payload: error without allocation or overflow.
    for (format, _) in VERTEX_FORMATS {
        let vtype = if format == 0x112 {
            mt_type::MT_NORMAL
        } else {
            mt_type::MT_SKELETON_GEOMDEF_ST
        };
        let data = ogf_with_vertex_chunk(vtype, format, u32::MAX, &[0u8; 8]);
        let ogf = OgfFile::parse(&data).unwrap();
        assert!(ogf.vertices.is_none(), "0x{format:08X}");
        assert!(validate_vertex_payload(format, u32::MAX, 8).is_err());
    }
}

#[test]
fn ogf_defective_child_between_valid_children_is_isolated() {
    let valid_a = {
        let mut v = Vec::new();
        v.extend_from_slice(&0x112u32.to_le_bytes());
        v.extend_from_slice(&1u32.to_le_bytes());
        v.extend_from_slice(&[0u8; 32]);
        cfg(&[
            chunk(chunk_id::OGF_HEADER, &ogf_header_bytes(mt_type::MT_NORMAL, 1)),
            chunk(chunk_id::OGF_VERTICES, &v),
        ])
    };
    let defective = ogf_with_vertex_chunk(mt_type::MT_SKELETON_GEOMDEF_ST, 1, 3, &[0u8; 24]);
    let valid_b = valid_a.clone();
    let children = cfg(&[
        chunk(0, &valid_a),
        chunk(0, &defective),
        chunk(0, &valid_b),
    ]);
    let parent = cfg(&[
        chunk(chunk_id::OGF_HEADER, &ogf_header_bytes(mt_type::MT_HIERRARHY, 0)),
        chunk(chunk_id::OGF_CHILDREN, &children),
    ]);
    let ogf = OgfFile::parse(&parent).unwrap();
    assert_eq!(ogf.children.len(), 3);
    assert!(ogf.children[0].vertices.is_some());
    assert!(ogf.children[1].vertices.is_none());
    assert!(
        ogf.children[1].warnings.iter().any(|w| w.contains("OGF_VERTICES")),
        "warnings: {:?}",
        ogf.children[1].warnings
    );
    assert!(ogf.children[2].vertices.is_some());
}

// ---------------------------------------------------------------------------
// OMF / S_SMPARAMS synthetic
// ---------------------------------------------------------------------------

fn smparams_synthetic() -> Vec<u8> {
    let mut p = Vec::new();
    p.extend_from_slice(&4u16.to_le_bytes()); // version
    p.extend_from_slice(&1u16.to_le_bytes()); // part count
    p.extend_from_slice(&z("part_0"));
    p.extend_from_slice(&2u16.to_le_bytes()); // bone count
    p.extend_from_slice(&z("b_one"));
    p.extend_from_slice(&0u32.to_le_bytes()); // slot 0
    p.extend_from_slice(&z("b_two"));
    p.extend_from_slice(&1u32.to_le_bytes()); // slot 1
    p.extend_from_slice(&1u16.to_le_bytes()); // motion def count
    p.extend_from_slice(&z("idle"));
    p.extend_from_slice(&0u32.to_le_bytes()); // flags
    p.extend_from_slice(&0u16.to_le_bytes()); // bone_or_part
    p.extend_from_slice(&0u16.to_le_bytes()); // motion
    for v in [0.5f32, 0.25, 0.75, 0.5] {
        p.extend_from_slice(&v.to_le_bytes());
    }
    p.extend_from_slice(&0u32.to_le_bytes()); // marks count
    p
}

fn motions_synthetic() -> Vec<u8> {
    // chunk 0: count = 1
    let c0 = chunk(0, &1u32.to_le_bytes());
    // chunk 1: name "idle", key_len 2, 2 slots.
    let mut m = Vec::new();
    m.extend_from_slice(&z("idle"));
    m.extend_from_slice(&2u32.to_le_bytes());
    // slot 0: flags 0 (2 rot keys: crc + 16 bytes), no translation -> init_t.
    m.push(0);
    m.extend_from_slice(&0xDEADBEEFu32.to_le_bytes());
    m.extend_from_slice(&[1, 0, 2, 0, 3, 0, 4, 0]); // first key: [1,2,3,4]
    m.extend_from_slice(&[5, 0, 6, 0, 7, 0, 8, 0]); // second key
    for f in [0.0f32, 1.0, 2.0] {
        m.extend_from_slice(&f.to_le_bytes()); // init_t
    }
    // slot 1: flags = FL_RKEY_ABSENT|FL_TKEY_PRESENT|FL_TKEY_16_IS_BIT = 0x7
    m.push(0x7);
    m.extend_from_slice(&[9, 0, 10, 0, 11, 0, 12, 0]); // single rotation key
    m.extend_from_slice(&0x12345678u32.to_le_bytes()); // translation crc
    m.extend_from_slice(&vec![0u8; 2 * 6]); // 2 x CKeyQT16
    for f in [0.1f32, 0.2, 0.3] {
        m.extend_from_slice(&f.to_le_bytes()); // size_t
    }
    for f in [0.4f32, 0.5, 0.6] {
        m.extend_from_slice(&f.to_le_bytes()); // init_t
    }
    cfg(&[c0, chunk(1, &m)])
}

#[test]
fn omf_synthetic() {
    let data = cfg(&[
        chunk(chunk_id::OGF_S_SMPARAMS, &smparams_synthetic()),
        chunk(chunk_id::OGF_S_MOTIONS, &motions_synthetic()),
    ]);
    let omf = OmfFile::parse(&data).unwrap();
    let sp = omf.smparams.as_ref().unwrap();
    assert_eq!(sp.version, 4);
    assert_eq!(sp.parts.len(), 1);
    assert_eq!(sp.parts[0].name, "part_0");
    assert_eq!(sp.parts[0].bones.len(), 2);
    assert_eq!(sp.parts[0].bones[0].name, "b_one");
    assert_eq!(sp.parts[0].bones[0].slot, 0);
    assert_eq!(sp.parts[0].bones[1].slot, 1);
    assert_eq!(sp.slot_count, 2);
    assert_eq!(sp.motion_defs.len(), 1);
    assert_eq!(sp.motion_defs[0].name, "idle");
    assert!(!sp.motion_defs[0].is_fx());

    let ms = omf.motions.as_ref().unwrap();
    assert_eq!(ms.count, 1);
    assert_eq!(ms.motions.len(), 1);
    let m = &ms.motions[0];
    assert_eq!(m.name, "idle");
    assert_eq!(m.key_len, 2);
    assert!((m.duration_sec - 2.0 / 30.0).abs() < 1e-6);
    assert!(m.walk_error.is_none(), "walk error: {:?}", m.walk_error);
    assert_eq!(m.channels.len(), 2);
    assert_eq!(m.channels[0].rotation_keys, 2);
    assert_eq!(m.channels[0].first_rotation, Some([1, 2, 3, 4]));
    assert_eq!(m.channels[0].translation_keys, 0);
    assert_eq!(m.channels[0].init_t, [0.0, 1.0, 2.0]);
    assert_eq!(m.channels[1].rotation_keys, 1);
    assert_eq!(m.channels[1].first_rotation, Some([9, 10, 11, 12]));
    assert_eq!(m.channels[1].translation_keys, 2);
    assert!(m.channels[1].translation_is_16bit);
    assert_eq!(m.channels[1].size_t, Some([0.1, 0.2, 0.3]));
    assert_eq!(m.channels[1].init_t, [0.4, 0.5, 0.6]);
}

#[test]
fn omf_metadata_without_slots() {
    // Only S_MOTIONS: names and key lengths are still read.
    let data = chunk(chunk_id::OGF_S_MOTIONS, &motions_synthetic());
    let omf = OmfFile::parse(&data).unwrap();
    let ms = omf.motions.as_ref().unwrap();
    assert_eq!(ms.motions[0].name, "idle");
    assert_eq!(ms.motions[0].key_len, 2);
    assert!(ms.motions[0].channels.is_empty());
}

// ---------------------------------------------------------------------------
// THM
// ---------------------------------------------------------------------------

#[test]
fn thm_synthetic_and_real() {
    let mut tp = Vec::new();
    for v in [3u32, 0x0200_0001, 0x00ff_00ff, 0, 50, 14, 256, 128] {
        tp.extend_from_slice(&v.to_le_bytes());
    }
    let mut detail = z("detail\\detail_test");
    detail.extend_from_slice(&2.5f32.to_le_bytes());
    let mut bump = Vec::new();
    bump.extend_from_slice(&0.05f32.to_le_bytes());
    bump.extend_from_slice(&2u32.to_le_bytes());
    bump.extend_from_slice(&z("bump_map"));
    let data = cfg(&[
        chunk(0x0810, &18u16.to_le_bytes()),
        chunk(0x0813, &1u32.to_le_bytes()),
        chunk(0x0812, &tp),
        chunk(0x0814, &3u32.to_le_bytes()),
        chunk(0x0815, &detail),
        chunk(0x0817, &bump),
        chunk(0x0819, &[4u8]),
    ]);
    let thm = ThmFile::parse(&data).unwrap();
    assert_eq!(thm.version, Some(18));
    assert_eq!(thm.chunk_type, Some(1));
    assert_eq!(thm.fmt, 3);
    assert_eq!(thm.flags, 0x0200_0001);
    assert!(thm.has_alpha());
    assert_eq!(thm.width, 256);
    assert_eq!(thm.height, 128);
    assert_eq!(thm.tex_type, Some(3));
    assert_eq!(thm.detail_name.as_deref(), Some("detail\\detail_test"));
    assert_eq!(thm.detail_scale, Some(2.5));
    assert_eq!(thm.bump_name.as_deref(), Some("bump_map"));
    assert_eq!(thm.fade_delay, Some(4));

    if let Some(root) = root() {
        let mut n = 0;
        for vp in ["textures/$alphadxt1.thm", "textures/crete/crete_beton_0.thm"] {
            if !root.exists(vp) {
                continue;
            }
            let d = root.read(vp).unwrap();
            let t = ThmFile::parse(&d).unwrap_or_else(|e| panic!("{vp}: {e}"));
            assert_eq!(t.version, Some(18), "{vp}");
            assert!(t.width > 0 && t.height > 0, "{vp}: {}x{}", t.width, t.height);
            n += 1;
        }
        assert!(n > 0);
    }
}

// ---------------------------------------------------------------------------
// level.geom / level / cform / ai / game / spawn
// ---------------------------------------------------------------------------

fn vertex_decl_pos_uv() -> Vec<u8> {
    let mut d = Vec::new();
    // POSITION float3 @0 stream 0.
    d.extend_from_slice(&0u16.to_le_bytes());
    d.extend_from_slice(&0u16.to_le_bytes());
    d.extend_from_slice(&[2, 0, 0, 0]);
    // TEXCOORD float2 @12.
    d.extend_from_slice(&0u16.to_le_bytes());
    d.extend_from_slice(&12u16.to_le_bytes());
    d.extend_from_slice(&[1, 0, 5, 0]);
    // END.
    d.extend_from_slice(&[0xFF, 0x00, 0x00, 0x00, 17, 0, 0, 0]);
    d
}

#[test]
fn level_geom_synthetic() {
    let mut vb = Vec::new();
    vb.extend_from_slice(&1u32.to_le_bytes());
    vb.extend_from_slice(&vertex_decl_pos_uv());
    vb.extend_from_slice(&2u32.to_le_bytes()); // vCount
    vb.extend_from_slice(&vec![0u8; 2 * 20]);
    let mut ib = Vec::new();
    ib.extend_from_slice(&1u32.to_le_bytes());
    ib.extend_from_slice(&3u32.to_le_bytes());
    ib.extend_from_slice(&[0, 0, 1, 0, 2, 0]);
    let mut swis = Vec::new();
    swis.extend_from_slice(&1u32.to_le_bytes());
    for _ in 0..4 {
        swis.extend_from_slice(&0u32.to_le_bytes());
    }
    swis.extend_from_slice(&1u32.to_le_bytes());
    swis.extend_from_slice(&0u32.to_le_bytes());
    swis.extend_from_slice(&1u16.to_le_bytes());
    swis.extend_from_slice(&2u16.to_le_bytes());
    let data = cfg(&[
        chunk(level_chunk::FS_L_HEADER, &[17, 0, 1, 0]),
        chunk(level_chunk::FS_L_VB, &vb),
        chunk(level_chunk::FS_L_IB, &ib),
        chunk(level_chunk::FS_L_SWIS, &swis),
    ]);
    let geom = LevelGeom::parse(&data).unwrap();
    assert_eq!(geom.header, Some((17, 1)));
    assert_eq!(geom.vertex_buffers.len(), 1);
    let b = &geom.vertex_buffers[0];
    assert_eq!(b.vertex_count, 2);
    assert_eq!(b.vertex_size, 20);
    assert_eq!(b.raw.len(), 40);
    assert_eq!(b.decl[0], VertexElement { stream: 0, offset: 0, type_: 2, method: 0, usage: 0, usage_index: 0 });
    assert_eq!(b.decl[1].usage_name(), "TEXCOORD");
    assert_eq!(b.decl[2].type_, 17);
    assert!(b.decl[2].is_end());
    assert_eq!(geom.index_buffers[0], GeomIndexBuffer { index_count: 3, raw: vec![0, 0, 1, 0, 2, 0] });
    assert_eq!(geom.swis.len(), 1);
    assert_eq!(geom.swis[0].sw[0], FSlideWindow { offset: 0, num_tris: 1, num_verts: 2 });
    assert_eq!(geom.total_vertices(), 2);
    assert_eq!(geom.total_indices(), 3);
}

#[test]
fn cform_synthetic() {
    let mut d = Vec::new();
    d.extend_from_slice(&4u32.to_le_bytes());
    d.extend_from_slice(&3u32.to_le_bytes());
    d.extend_from_slice(&1u32.to_le_bytes());
    for f in [-1.0f32, -2.0, -3.0, 4.0, 5.0, 6.0] {
        d.extend_from_slice(&f.to_le_bytes());
    }
    for v in [[0.0f32, 1.0, 2.0], [3.0, 4.0, 5.0], [6.0, 7.0, 8.0]] {
        for f in v {
            d.extend_from_slice(&f.to_le_bytes());
        }
    }
    d.extend_from_slice(&0u32.to_le_bytes());
    d.extend_from_slice(&1u32.to_le_bytes());
    d.extend_from_slice(&2u32.to_le_bytes());
    // dummy: material=7, suppress_shadows=1, suppress_wm=0, sector=3
    let dummy = 7u32 | (1 << 14) | (3 << 16);
    d.extend_from_slice(&dummy.to_le_bytes());
    let m = CformMesh::parse(&d).unwrap();
    assert_eq!(m.version, 4);
    assert_eq!((m.declared_verts, m.declared_faces), (3, 1));
    assert_eq!(m.aabb, [-1.0, -2.0, -3.0, 4.0, 5.0, 6.0]);
    assert_eq!(m.vertices.len(), 3);
    assert_eq!(m.faces.len(), 1);
    assert_eq!(m.faces[0].v, [0, 1, 2]);
    assert_eq!(m.faces[0].material, 7);
    assert!(m.faces[0].suppress_shadows);
    assert!(!m.faces[0].suppress_wm);
    assert_eq!(m.faces[0].sector, 3);
    assert_eq!(m.trailing_bytes, 0);
}

#[test]
fn level_game_and_spawn_synthetic() {
    // level.game: chunk 0x1000 -> nested chunk 0 -> nested chunk 5 name.
    let name_chunk = chunk(5, &z("path_alpha"));
    let path0 = chunk(0, &name_chunk);
    let ways = chunk(0x1000, &path0);
    let game = cfg(&[ways, chunk(0x2000, &[])]);
    let lg = LevelGame::parse(&game).unwrap();
    assert_eq!(lg.patrol_paths, vec!["path_alpha".to_owned()]);
    assert_eq!(lg.rpoints_len, Some(0));

    // level.spawn: two entity chunks.
    let mut e0 = z("climable_object");
    e0.push(0);
    let spawn = cfg(&[chunk(0, &e0), chunk(1, &e0)]);
    let s = SpawnSummary::parse(&spawn).unwrap();
    assert_eq!(s.entity_count, 2);
    assert_eq!(s.first_entity_size, Some(e0.len()));
    assert!(s.first_entity_preview.starts_with("climable_object"));

    // level.ai header.
    let mut ai = Vec::new();
    for v in [10u32, 223370] {
        ai.extend_from_slice(&v.to_le_bytes());
    }
    for f in [0.7f32, 31.0, -300.0, -10.0, -300.0, 300.0, 10.0, 300.0] {
        ai.extend_from_slice(&f.to_le_bytes());
    }
    let h = LevelAiHeader::parse(&ai).unwrap();
    assert_eq!(h.version, 10);
    assert_eq!(h.vertex_count, 223370);
    assert!((h.cell_size - 0.7).abs() < 1e-6);
    assert_eq!(h.aabb[0], -300.0);
}

#[test]
fn patrol_points_links_and_invalid_sibling() {
    let mut points = 2u16.to_le_bytes().to_vec();
    for (x, flags, name) in [(0f32, 1u32, "start"), (2f32, 4u32, "gate")] {
        points.extend([x, 0.0, 0.0].into_iter().flat_map(f32::to_le_bytes));
        points.extend(flags.to_le_bytes());
        points.extend(z(name));
    }
    let mut links = vec![1u8, 0, 0, 0, 1, 0];
    links.extend(0.75f32.to_le_bytes());
    let route = |name, links: &[u8]| cfg(&[
        chunk(1, &0x13u16.to_le_bytes()), chunk(2, &points),
        chunk(3, links), chunk(5, &z(name)),
    ]);
    let good = route("good", &links);
    links[4] = 2; // The endpoint is outside the graph.
    let broken = route("broken", &links);
    let game = chunk(0x1000, &cfg(&[chunk(0, &good), chunk(1, &broken)]));
    let parsed = LevelGame::parse(&game).unwrap();
    assert_eq!(parsed.patrol_paths, ["good", "broken"]);
    assert_eq!(parsed.patrol_graphs.len(), 1);
    let path = &parsed.patrol_graphs[0];
    assert_eq!(path.points[1].position, [2.0, 0.0, 0.0]);
    assert_eq!(path.points[1].flags, 4);
    assert_eq!(path.points[1].name, "gate");
    assert_eq!(path.links[0][0].to, 1);
    assert_eq!(path.links[0][0].weight, 0.75);
    assert!(path.links[1].is_empty());
    assert!(parsed.warnings.iter().any(|w| w.contains("broken")));
}

#[test]
fn level_files_real() {
    let Some(root) = root() else {
        eprintln!("skip: {} not present", DATA_INSTALL);
        return;
    };
    // labx8 is smaller than factory; both are validated further by the dump CLI.
    let geom = LevelGeom::parse(&root.read("levels/labx8/level.geom").unwrap()).unwrap();
    assert!(geom.vertex_buffers.len() > 1);
    assert!(geom.total_vertices() > 1000);
    assert!(geom.total_indices() > 1000);
    assert!(geom.header.is_some());

    let cform = CformMesh::parse(&root.read("levels/labx8/level.cform").unwrap()).unwrap();
    assert_eq!(cform.version, 4);
    assert_eq!(cform.vertices.len(), cform.declared_verts as usize);
    assert_eq!(cform.faces.len(), cform.declared_faces as usize);
    assert_eq!(cform.trailing_bytes, 0);
    assert!(cform.declared_faces > 1000);
    assert!(cform.faces.iter().all(|f| (f.v[0] as usize) < cform.vertices.len()));

    let level = LevelFile::parse(&root.read("levels/labx8/level").unwrap()).unwrap();
    assert!(level.shader_count > 0);
    assert!(!level.visuals.is_empty());
    assert!(level.visuals.iter().any(|v| v.container.is_some()));
    assert!(level.sectors.len() > 1);
    assert!(level.warnings.is_empty(), "level warnings: {:?}", level.warnings);

    let game = LevelGame::parse(&root.read("levels/factory/level.game").unwrap()).unwrap();
    assert!(!game.patrol_paths.is_empty());

    let spawn = SpawnSummary::parse(&root.read("levels/factory/level.spawn").unwrap()).unwrap();
    assert!(spawn.entity_count > 10);

    let ai = LevelAiHeader::parse(&root.read("levels/factory/level.ai").unwrap()).unwrap();
    assert_eq!(ai.version, 10);
    assert!(ai.vertex_count > 1000);
}

#[test]
fn ogf_header_matches_preview_model_layout() {
    // Same 44-byte layout used by `level_preview_model.cpp::ReadModelBounds`.
    let data = ogf_header_bytes(mt_type::MT_NORMAL, 0);
    let h = OgfHeader::parse(&data).unwrap();
    assert_eq!(h.format_version, 4);
    assert_eq!(h.vtype, 0);
}

// ---------------------------------------------------------------------------
// IK data, motion marks, raw key arrays (phase 1 additions)
// ---------------------------------------------------------------------------

#[test]
fn ogf_ikdata_records_are_parsed_per_bone() {
    let mut bones = Vec::new();
    bones.extend_from_slice(&2u32.to_le_bytes());
    for (name, parent) in [("root", ""), ("child", "root")] {
        bones.extend_from_slice(&z(name));
        bones.extend_from_slice(&z(parent));
        bones.extend_from_slice(&[0u8; 60]);
    }
    let mut ik = Vec::new();
    for (rot, tr, mass) in [([0.0f32, -1.5707964, 0.0], [0.0f32, 0.5, 0.0], 10.0f32), ([0.0, 0.0, 0.0], [0.25, 0.0, 0.0], 3.0)] {
        ik.extend_from_slice(&1u32.to_le_bytes()); // version
        ik.extend_from_slice(&z("default_object"));
        ik.extend_from_slice(&[0u8; 112]); // SBoneShape
        ik.extend_from_slice(&2u32.to_le_bytes()); // joint type: jtJoint
        ik.extend_from_slice(&[0u8; 48]); // 3 x SJointLimit
        ik.extend_from_slice(&[0u8; 20]); // spring/damping/flags/break
        ik.extend_from_slice(&0.5f32.to_le_bytes()); // friction (version 1)
        for v in rot {
            ik.extend_from_slice(&v.to_le_bytes());
        }
        for v in tr {
            ik.extend_from_slice(&v.to_le_bytes());
        }
        ik.extend_from_slice(&mass.to_le_bytes());
        for _ in 0..3 {
            ik.extend_from_slice(&0.0f32.to_le_bytes());
        }
    }
    let data = cfg(&[
        chunk(chunk_id::OGF_HEADER, &ogf_header_bytes(mt_type::MT_SKELETON_ANIM, 0)),
        chunk(chunk_id::OGF_S_BONE_NAMES, &bones),
        chunk(chunk_id::OGF_S_IKDATA, &ik),
    ]);
    let ogf = OgfFile::parse(&data).unwrap();
    assert_eq!(ogf.ikdata.len(), 2);
    assert_eq!(ogf.ikdata[0].version, 1);
    assert_eq!(ogf.ikdata[0].game_mtl, "default_object");
    assert_eq!(ogf.ikdata[0].joint_type, 2);
    assert!((ogf.ikdata[0].friction - 0.5).abs() < 1e-6);
    assert_eq!(ogf.ikdata[0].rest_rotate, [0.0, -1.5707964, 0.0]);
    assert_eq!(ogf.ikdata[0].rest_translate, [0.0, 0.5, 0.0]);
    assert_eq!(ogf.ikdata[0].mass, 10.0);
    assert_eq!(ogf.ikdata[1].mass, 3.0);
    assert_eq!(ogf.ikdata[1].rest_translate, [0.25, 0.0, 0.0]);
}

#[test]
fn motion_keys_and_marks_are_decoded() {
    // S_SMPARAMS v4 with one motion def carrying a mark whose name is a text
    // line (`motion_marks::Load` reads it with `r_string`).
    let mut sp = Vec::new();
    sp.extend_from_slice(&4u16.to_le_bytes()); // version
    sp.extend_from_slice(&1u16.to_le_bytes()); // part count
    sp.extend_from_slice(&z("part"));
    sp.extend_from_slice(&2u16.to_le_bytes()); // bone count
    sp.extend_from_slice(&z("b_one"));
    sp.extend_from_slice(&0u32.to_le_bytes());
    sp.extend_from_slice(&z("b_two"));
    sp.extend_from_slice(&1u32.to_le_bytes());
    sp.extend_from_slice(&1u16.to_le_bytes()); // motion def count
    sp.extend_from_slice(&z("walk"));
    sp.extend_from_slice(&0x18u32.to_le_bytes()); // flags
    sp.extend_from_slice(&0u16.to_le_bytes()); // bone_or_part
    sp.extend_from_slice(&1u16.to_le_bytes()); // motion
    for v in [1.0f32, 0.5, 0.25, 0.75] {
        sp.extend_from_slice(&v.to_le_bytes());
    }
    sp.extend_from_slice(&1u32.to_le_bytes()); // mark count
    sp.extend_from_slice(b"Left foot\r\n"); // line-terminated mark name
    sp.extend_from_slice(&1u32.to_le_bytes()); // interval count
    sp.extend_from_slice(&0.25f32.to_le_bytes());
    sp.extend_from_slice(&0.75f32.to_le_bytes());

    let data = cfg(&[
        chunk(chunk_id::OGF_S_SMPARAMS, &sp),
        chunk(chunk_id::OGF_S_MOTIONS, &motions_synthetic()),
    ]);
    let omf = OmfFile::parse(&data).unwrap();
    let defs = &omf.smparams.as_ref().unwrap().motion_defs;
    assert_eq!(defs.len(), 1);
    assert_eq!(defs[0].marks.len(), 1);
    assert_eq!(defs[0].marks[0].name, "Left foot");
    assert_eq!(defs[0].marks[0].intervals, vec![(0.25, 0.75)]);

    // Raw keys of `motions_synthetic`: slot 0 has two CKeyQR keys, slot 1 has
    // one constant key plus two CKeyQT16 translations.
    let m = &omf.motions.as_ref().unwrap().motions[0];
    let c0 = &m.channels[0];
    assert_eq!(c0.rotation_raw, vec![[1, 2, 3, 4], [5, 6, 7, 8]]);
    assert!(c0.translation_raw.is_empty());
    assert_eq!(c0.translation_key(0), [0.0, 1.0, 2.0]);
    let q = c0.rotation_key(1).unwrap();
    assert!((q[0] - 5.0 / 32767.0).abs() < 1e-7);
    assert!((q[3] - 8.0 / 32767.0).abs() < 1e-7);
    // Multiple keys wrap by frame index (`frame % len`).
    assert_eq!(c0.rotation_key(17).unwrap(), c0.rotation_key(1).unwrap());

    let c1 = &m.channels[1];
    assert_eq!(c1.rotation_raw, vec![[9, 10, 11, 12]]);
    assert_eq!(c1.translation_raw, vec![[0, 0, 0], [0, 0, 0]]);
    // A single rotation key repeats for every frame.
    assert_eq!(c1.rotation_key(17).unwrap(), c1.rotation_key(0).unwrap());
    // `key * size_t + init_t`.
    let t0 = c1.translation_key(0);
    assert!((t0[0] - 0.4).abs() < 1e-6 && (t0[1] - 0.5).abs() < 1e-6 && (t0[2] - 0.6).abs() < 1e-6);
}

#[test]
fn ogf_real_ikdata_matches_bone_count() {
    let Some(root) = root() else {
        eprintln!("skip: {} not present", DATA_INSTALL);
        return;
    };
    let data = root.read("meshes/actors/stalker_hero/stalker_hero_1.ogf").unwrap();
    let ogf = OgfFile::parse(&data).unwrap();
    assert_eq!(ogf.bones.len(), 47);
    assert_eq!(ogf.ikdata.len(), 47);
    // Bone 0 (`root_stalker`) has `rest_rotate = (0, -pi, 0)` radians.
    assert!((ogf.ikdata[0].rest_rotate[1] + std::f32::consts::PI).abs() < 1e-4);
    assert_eq!(ogf.ikdata[0].rest_translate, [0.0, 0.0, 0.0]);
    // `bip01` (bone 1) is offset 0.984 up.
    assert_eq!(ogf.bones[1].name, "bip01");
    assert!((ogf.ikdata[1].rest_translate[1] - 0.984).abs() < 0.01);
}

// ---------------------------------------------------------------------------
// Tree visuals: OGF_TREEDEF2 / OGF_SWICONTAINER (wave 22)
// ---------------------------------------------------------------------------

/// `OGF_TREEDEF2` payload: 16 matrix floats (row-major, row 3 = translation),
/// 5 `c_scale` + 5 `c_bias` floats.
fn treedef2_payload(xform: [[f32; 4]; 4], c_scale: [f32; 5], c_bias: [f32; 5]) -> Vec<u8> {
    let mut td = Vec::with_capacity(104);
    for row in xform {
        for v in row {
            td.extend_from_slice(&v.to_le_bytes());
        }
    }
    for v in c_scale {
        td.extend_from_slice(&v.to_le_bytes());
    }
    for v in c_bias {
        td.extend_from_slice(&v.to_le_bytes());
    }
    td
}

#[test]
fn ogf_treedef2_and_swicontainer_are_parsed() {
    use gwe_assets_xray::ogf::OgfTreeDef;
    let xform = [
        [0.0f32, 0.0, -1.0, 0.0],
        [0.0, 1.0, 0.0, 0.0],
        [1.0, 0.0, 0.0, 0.0],
        [224.871, 6.31, -260.492, 1.0],
    ];
    let td = treedef2_payload(
        xform,
        [0.9, 0.8, 0.7, 0.6, 0.5],
        [0.1, 0.2, 0.3, 0.4, 0.5],
    );
    assert_eq!(td.len(), OgfTreeDef::PAYLOAD_LEN);
    let mut gc = Vec::new();
    for v in [1u32, 2, 4, 5, 6, 9] {
        // vb id/base/count, ib id/base/count
        gc.extend_from_slice(&v.to_le_bytes());
    }
    let data = cfg(&[
        chunk(chunk_id::OGF_HEADER, &ogf_header_bytes(mt_type::MT_TREE_PM, 3)),
        chunk(chunk_id::OGF_GCONTAINER, &gc),
        chunk(chunk_id::OGF_SWICONTAINER, &7u32.to_le_bytes()),
        chunk(chunk_id::OGF_TREEDEF2, &td),
    ]);
    let ogf = OgfFile::parse(&data).unwrap();
    assert_eq!(ogf.header.vtype, mt_type::MT_TREE_PM);
    assert_eq!(ogf.container.unwrap().vertex.id, 1);
    assert_eq!(ogf.container.unwrap().index.count, 9);
    assert_eq!(ogf.swicontainer_len, Some(4));
    assert_eq!(ogf.swicontainer, Some(7));
    assert_eq!(ogf.treedef2_len, Some(104));
    let t = ogf.treedef.expect("OGF_TREEDEF2 parsed");
    assert_eq!(t.xform, xform);
    assert_eq!(t.c_scale, [0.9, 0.8, 0.7, 0.6, 0.5]);
    assert_eq!(t.c_bias, [0.1, 0.2, 0.3, 0.4, 0.5]);
    assert!(t.is_finite());
    // Row-vector convention (`Fmatrix::transform_tiny`): translation in row 3.
    assert_eq!(t.transform_point([0.0, 0.0, 0.0]), [224.871, 6.31, -260.492]);
    assert_eq!(t.transform_point([0.0, 0.0, 1.0]), [225.871, 6.31, -260.492]);
    assert_eq!(t.transform_point([1.0, 0.0, 0.0]), [224.871, 6.31, -261.492]);
    // Truncated payload: length kept, no parsed transform, a warning.
    let short = cfg(&[
        chunk(chunk_id::OGF_HEADER, &ogf_header_bytes(mt_type::MT_TREE_ST, 0)),
        chunk(chunk_id::OGF_TREEDEF2, &[0u8; 64]),
    ]);
    let ogf2 = OgfFile::parse(&short).unwrap();
    assert_eq!(ogf2.treedef2_len, Some(64));
    assert!(ogf2.treedef.is_none());
    assert!(
        ogf2.warnings.iter().any(|w| w.contains("OGF_TREEDEF2")),
        "warnings: {:?}",
        ogf2.warnings
    );
    // Truncated SWICONTAINER: no id, a warning.
    let short_swi = cfg(&[
        chunk(chunk_id::OGF_HEADER, &ogf_header_bytes(mt_type::MT_TREE_PM, 0)),
        chunk(chunk_id::OGF_SWICONTAINER, &[1u8, 2]),
    ]);
    let ogf3 = OgfFile::parse(&short_swi).unwrap();
    assert_eq!(ogf3.swicontainer, None);
    assert_eq!(ogf3.swicontainer_len, Some(2));
    assert!(ogf3.warnings.iter().any(|w| w.contains("OGF_SWICONTAINER")));
}

#[test]
fn real_factory_trees_carry_treedef2_swiconcontainer_and_world_bbox() {
    let Some(root) = root() else {
        eprintln!("skip: {} not present", DATA_INSTALL);
        return;
    };
    let level = LevelFile::parse(&root.read("levels/factory/level").unwrap()).unwrap();
    let geom = LevelGeom::parse(&root.read("levels/factory/level.geom").unwrap()).unwrap();
    let mut st = 0u32;
    let mut pm = 0u32;
    let mut checked_st = 0u32;
    let mut checked_pm = 0u32;
    for v in &level.visuals {
        if v.vtype != mt_type::MT_TREE_ST && v.vtype != mt_type::MT_TREE_PM {
            continue;
        }
        assert_eq!(v.ogf.treedef2_len, Some(104), "tree visual TREEDEF2 payload");
        let t = v.ogf.treedef.expect("tree visual has a parsed OGF_TREEDEF2");
        assert!(t.is_finite());
        let sw = v.tree_swi_window(&geom);
        if v.vtype == mt_type::MT_TREE_PM {
            pm += 1;
            let id = v.ogf.swicontainer.expect("TREE_PM has OGF_SWICONTAINER");
            assert!(
                (id as usize) < geom.swis.len(),
                "swicontainer id {id} out of {} SWI items",
                geom.swis.len()
            );
            assert!(sw.is_some(), "TREE_PM SWI window fits its container");
            // Full container is the stacked LOD set: the nearest window is
            // strictly smaller for the sampled visuals.
            let c = v.container.unwrap();
            let w = sw.unwrap();
            assert!(w.num_tris as u32 * 3 <= c.index.count);
            if checked_pm < 8 {
                check_tree_world_bbox(v, &geom, &t);
                checked_pm += 1;
            }
        } else {
            st += 1;
            assert!(v.ogf.swicontainer.is_none(), "TREE_ST has no SWICONTAINER");
            assert!(sw.is_none());
            if checked_st < 8 {
                check_tree_world_bbox(v, &geom, &t);
                checked_st += 1;
            }
        }
    }
    assert_eq!(st, 2044, "MT_TREE_ST visuals in factory");
    assert_eq!(pm, 1068, "MT_TREE_PM visuals in factory");
    assert!(!geom.swis.is_empty(), "factory level.geom has fsL_SWIS items");
    eprintln!(
        "factory: {st} TREE_ST + {pm} TREE_PM visuals, {} SWI items, {} bbox spot checks",
        geom.swis.len(),
        checked_st + checked_pm
    );
}

/// Applies the visual's `OGF_TREEDEF2` transform to the `level.geom` vertices
/// its active index range references and checks the world bbox against the
/// `OGF_HEADER` box (the level compiler placed the instance exactly there).
fn check_tree_world_bbox(
    visual: &gwe_assets_xray::LevelVisual,
    geom: &LevelGeom,
    t: &gwe_assets_xray::ogf::OgfTreeDef,
) {
    let c = visual.container.expect("tree container");
    let vb = &geom.vertex_buffers[c.vertex.id as usize];
    let ib = &geom.index_buffers[c.index.id as usize];
    let stride = vb.vertex_size as usize;
    assert_eq!(stride, 32, "factory tree VB stride");
    let (base, count) = visual.active_index_range_in(geom).expect("active range");
    let mut mn = [f32::INFINITY; 3];
    let mut mx = [f32::NEG_INFINITY; 3];
    let mut read = 0u32;
    for k in base as usize..(base + count) as usize {
        let idx = u16::from_le_bytes([ib.raw[k * 2], ib.raw[k * 2 + 1]]) as u32;
        if idx >= c.vertex.count {
            continue;
        }
        let vi = (c.vertex.base + idx) as usize;
        let o = vi * stride;
        let p = [
            f32::from_le_bytes(vb.raw[o..o + 4].try_into().unwrap()),
            f32::from_le_bytes(vb.raw[o + 4..o + 8].try_into().unwrap()),
            f32::from_le_bytes(vb.raw[o + 8..o + 12].try_into().unwrap()),
        ];
        let p = t.transform_point(p);
        for j in 0..3 {
            mn[j] = mn[j].min(p[j]);
            mx[j] = mx[j].max(p[j]);
        }
        read += 1;
    }
    assert!(read > 0, "tree visual references no vertices");
    let h = &visual.ogf.header;
    for j in 0..3 {
        assert!(
            (mn[j] - h.bbox_min[j]).abs() < 0.05,
            "transformed min[{j}] {:?} vs OGF_HEADER min {:?}",
            mn,
            h.bbox_min
        );
        assert!(
            (mx[j] - h.bbox_max[j]).abs() < 0.05,
            "transformed max[{j}] {:?} vs OGF_HEADER max {:?}",
            mx,
            h.bbox_max
        );
    }
}

// ---------------------------------------------------------------------------
// Plan 55 G2/G3: real CFORM levels — classification state, diagnostics and
// the vertex/triangle counts the loaders had before the hardening.
// ---------------------------------------------------------------------------

#[test]
fn cform_real_levels_classify_and_import_without_rejects() {
    use gwe_assets_xray::{
        build_cform_trimesh, classify_cform_detailed, duplicate_face_stats, ClassificationSource,
        MaterialTable,
    };
    let Some(root) = root() else {
        eprintln!("skip: {} not present", DATA_INSTALL);
        return;
    };
    // (level, vertices, faces, fallback foliage faces, solid tris, used verts,
    //  duplicate faces with reversed / same winding). factory numbers are the
    // plan 55 baseline (G2 28 223 excluded faces, G4 1 521 653 used vertices /
    // 2 746 316 triangles); labx8 duplicates 6 853 are also in plan 55 G3.
    let cases: [(&str, usize, usize, usize, usize, usize, usize, usize); 3] = [
        (
            "factory",
            1_542_147,
            2_774_539,
            28_223,
            2_746_316,
            1_521_653,
            88_405,
            75,
        ),
        ("labx8", 118_404, 197_331, 0, 197_331, 118_404, 6_853, 0),
        ("fake_start", 52, 82, 0, 82, 52, 0, 0),
    ];
    for (level, verts, faces, fol, solid_tris, used_verts, dup_rev, dup_same) in cases {
        let path = format!("levels/{level}/level.cform");
        let mesh = CformMesh::parse(&root.read(&path).unwrap()).unwrap();
        assert_eq!(mesh.version, 4, "{level} version");
        assert_eq!(mesh.vertices.len(), verts, "{level} vertices");
        assert_eq!(mesh.faces.len(), faces, "{level} faces");
        assert_eq!(mesh.trailing_bytes, 0, "{level} trailing bytes");
        assert!(mesh.aabb.iter().all(|v| v.is_finite()), "{level} aabb");

        // No `gamemtl.xr` in the tested root: the fallback state is reported.
        let veg = classify_cform_detailed(&mesh, MaterialTable::Absent);
        assert_eq!(veg.source, ClassificationSource::FallbackNoTable);
        assert!(veg.used_fallback);
        assert_eq!(veg.total_faces(), faces, "{level} classified faces");
        assert_eq!(veg.foliage_faces.len(), fol, "{level} foliage faces");
        assert_eq!(veg.solid_faces.len(), faces - fol, "{level} solid faces");
        assert_eq!(veg.stats.iter().map(|s| s.faces).sum::<usize>(), faces);
        assert!(veg.stats.iter().all(|s| s.solid + s.foliage == s.faces));
        assert!(veg.foliage_ids.contains(&37) || fol == 0, "{level} ids {:?}", veg.foliage_ids);

        // Every face imports: the real levels have no corrupt or degenerate
        // triangles, so the counts equal the pre-hardening ones.
        let all: Vec<u32> = (0..mesh.faces.len() as u32).collect();
        let full = build_cform_trimesh(&mesh, &all);
        assert!(full.rejected.is_empty(), "{level}: {:?}", full.rejected);
        assert_eq!(full.triangle_count(), faces);

        let solid = build_cform_trimesh(&mesh, &veg.solid_faces);
        assert!(solid.rejected.is_empty(), "{level}: {:?}", solid.rejected);
        assert_eq!(solid.triangle_count(), faces - fol, "{level} solid tris");
        assert_eq!(solid.surfaces.len(), solid.triangle_count());
        assert_eq!(solid.triangle_count(), solid_tris, "{level} solid tris baseline");
        assert_eq!(solid.vertices.len(), used_verts, "{level} used verts baseline");
        // The mapping from an output triangle back to the source face,
        // material and sector holds for the first, middle and last triangles.
        for i in [0usize, solid.triangle_count() / 2, solid.triangle_count() - 1] {
            let s = solid.surface_of_triangle(i).unwrap();
            let src = &mesh.faces[s.face as usize];
            assert_eq!(s.material, src.material, "{level} tri {i} material");
            assert_eq!(s.sector, src.sector, "{level} tri {i} sector");
            assert_eq!(s.suppress_shadows, src.suppress_shadows);
            assert_eq!(s.suppress_wm, src.suppress_wm);
            assert_eq!(solid.material_of_triangle(i), Some(src.material));
            assert_eq!(veg.foliage_faces.contains(&s.face), false);
            assert!(solid.triangle(i).is_some());
        }
        // Every foliage face also maps to its source surface.
        for &fi in veg.foliage_faces.iter().take(4) {
            let s = gwe_assets_xray::CformSurface::of_face(&mesh, fi).unwrap();
            assert_eq!(s.face, fi);
            assert_eq!(s.material, mesh.faces[fi as usize].material);
        }
        // Duplicates are counted, never removed.
        let dup = duplicate_face_stats(&mesh);
        assert_eq!(dup.duplicate_unordered, dup.reversed + dup.same_winding);
        assert_eq!(dup.reversed, dup_rev, "{level} reversed duplicates");
        assert_eq!(dup.same_winding, dup_same, "{level} same-winding duplicates");
        println!(
            "{level}: verts={} faces={} fallback_ids={:?} foliage={} solid_tris={} used_verts={} dup={} (rev {}, same {})",
            mesh.vertices.len(),
            mesh.faces.len(),
            veg.foliage_ids,
            veg.foliage_faces.len(),
            solid.triangle_count(),
            solid.vertices.len(),
            dup.duplicate_unordered,
            dup.reversed,
            dup.same_winding
        );
    }
}
