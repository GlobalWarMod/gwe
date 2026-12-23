//! Synthetic + real-data tests for the level material layer:
//! `LevelShader` table, `LevelFile::material_groups`, `LevelTextures::scan`
//! and `MaterialResolver`.

use std::collections::BTreeSet;
use std::fs;
use std::path::PathBuf;

use gwe_assets::AssetRoot;
use gwe_assets_xray::dds::DdsFormatClass;
use gwe_assets_xray::level::{is_lightmap_name, level_chunk, LevelFile, LevelShader};
use gwe_assets_xray::materials::{
    parse_lmap_name, LmapKey, LevelTextures, MaterialResolver,
};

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
// Builders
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

/// Minimal 4x4 DXT1 DDS (128-byte header + one 8-byte block).
fn dds_dxt1_4x4() -> Vec<u8> {
    let mut v = Vec::new();
    v.extend_from_slice(b"DDS ");
    v.extend_from_slice(&124u32.to_le_bytes()); // header size
    v.extend_from_slice(&0x1u32.to_le_bytes()); // flags
    v.extend_from_slice(&4u32.to_le_bytes()); // height
    v.extend_from_slice(&4u32.to_le_bytes()); // width
    v.extend_from_slice(&0u32.to_le_bytes()); // pitch/linear
    v.extend_from_slice(&0u32.to_le_bytes()); // depth
    v.extend_from_slice(&1u32.to_le_bytes()); // mip count
    for _ in 0..11 {
        v.extend_from_slice(&0u32.to_le_bytes());
    }
    v.extend_from_slice(&32u32.to_le_bytes()); // pf.size
    v.extend_from_slice(&0x4u32.to_le_bytes()); // DDPF_FOURCC
    v.extend_from_slice(b"DXT1");
    v.extend_from_slice(&0u32.to_le_bytes());
    for _ in 0..4 {
        v.extend_from_slice(&0u32.to_le_bytes());
    }
    v.extend_from_slice(&0x1000u32.to_le_bytes()); // caps
    for _ in 0..4 {
        v.extend_from_slice(&0u32.to_le_bytes());
    }
    v.extend_from_slice(&0xF800u16.to_le_bytes());
    v.extend_from_slice(&0x001Fu16.to_le_bytes());
    v.extend_from_slice(&0u32.to_le_bytes());
    v
}

/// Minimal `.thm`: version + TEXTUREPARAM + TEXTURE_TYPE + BUMP + DETAIL.
fn thm_bytes() -> Vec<u8> {
    let mut tp = Vec::new();
    for v in [3u32, 0x0200_0001, 0, 0, 50, 14, 256, 128] {
        tp.extend_from_slice(&v.to_le_bytes());
    }
    let mut bump = Vec::new();
    bump.extend_from_slice(&0.05f32.to_le_bytes());
    bump.extend_from_slice(&2u32.to_le_bytes());
    bump.extend_from_slice(&z("crete\\crete_beton_0_bump"));
    let mut detail = z("detail\\detail_test");
    detail.extend_from_slice(&2.5f32.to_le_bytes());
    cfg(&[
        chunk(0x0810, &18u16.to_le_bytes()),
        chunk(0x0812, &tp),
        chunk(0x0814, &3u32.to_le_bytes()),
        chunk(0x0815, &detail),
        chunk(0x0817, &bump),
    ])
}

/// Synthetic `level` file with a shader table only.
fn level_with_shaders(shaders: &[&str]) -> Vec<u8> {
    let mut payload = Vec::new();
    payload.extend_from_slice(&(shaders.len() as u32).to_le_bytes());
    for s in shaders {
        payload.extend_from_slice(&z(s));
    }
    cfg(&[
        chunk(level_chunk::FS_L_HEADER, &[0x1Au8, 0, 0x0D, 0]),
        chunk(level_chunk::FS_L_SHADERS, &payload),
    ])
}

// ---------------------------------------------------------------------------
// Shader table parsing
// ---------------------------------------------------------------------------

#[test]
fn level_shader_parse_synthetic() {
    let s = LevelShader::parse(5, "def_shaders\\def_vertex/crete\\crete_beton_0,lmap#0_1,lmap#0_2");
    assert_eq!(s.id, 5);
    assert_eq!(s.name, "def_shaders\\def_vertex");
    assert_eq!(s.texture, "crete\\crete_beton_0");
    assert_eq!(
        s.textures,
        vec![
            "crete\\crete_beton_0".to_owned(),
            "lmap#0_1".to_owned(),
            "lmap#0_2".to_owned()
        ]
    );
    assert_eq!(s.lightmaps, vec!["lmap#0_1".to_owned(), "lmap#0_2".to_owned()]);
    assert!(s.extra_textures().is_empty());
    assert!(!s.is_empty());

    // Extra non-lmap slot goes to extra_textures, not to lightmaps.
    let s = LevelShader::parse(6, "default/mtl\\mtl_a,detail\\d1,lmap#3_1");
    assert_eq!(s.texture, "mtl\\mtl_a");
    assert_eq!(s.extra_textures(), vec!["detail\\d1"]);
    assert_eq!(s.lightmaps, vec!["lmap#3_1"]);

    // Reserved empty entry and entries without a slash.
    let e = LevelShader::parse(0, "");
    assert!(e.is_empty());
    assert!(e.name.is_empty() && e.texture.is_empty() && e.textures.is_empty());
    let bare = LevelShader::parse(7, "null");
    assert_eq!(bare.name, "null");
    assert!(bare.texture.is_empty());

    assert!(is_lightmap_name("lmap#1_1"));
    assert!(is_lightmap_name("LMAP#1_2"));
    assert!(!is_lightmap_name("crete\\crete_beton_0"));
    assert!(!is_lightmap_name("lma"));

    // Synthetic level file: ids are positions, `shader(0)` is the reserved entry.
    let data = level_with_shaders(&[
        "",
        "default/crete\\crete_beton_0,lmap#1_1,lmap#1_2",
        "def_shaders\\def_vertex/mtl\\mtl_wall",
    ]);
    let lf = LevelFile::parse(&data).unwrap();
    assert_eq!(lf.shader_count, 3);
    assert_eq!(lf.shader_entries.len(), 3);
    assert_eq!(lf.valid_shader_count(), 2);
    assert!(lf.shader(0).is_none());
    let s1 = lf.shader(1).unwrap();
    assert_eq!(s1.name, "default");
    assert_eq!(s1.texture, "crete\\crete_beton_0");
    assert_eq!(s1.lightmaps.len(), 2);
    assert_eq!(lf.shader(2).unwrap().name, "def_shaders\\def_vertex");
    assert!(lf.shader(3).is_none());
    // Raw string table is still there for the old callers.
    assert_eq!(lf.shaders.len(), 3);
    assert_eq!(lf.shaders[1], "default/crete\\crete_beton_0,lmap#1_1,lmap#1_2");
}

#[test]
fn level_shader_table_real_factory_and_labx8() {
    let Some(root) = root() else {
        eprintln!("skip: {} not present", DATA_INSTALL);
        return;
    };
    // labx8 first (small), then factory (1022 entries).
    let lab = LevelFile::parse(&root.read("levels/labx8/level").unwrap()).unwrap();
    assert_eq!(lab.shader_entries.len(), lab.shader_count as usize);
    assert!(lab.valid_shader_count() > 100);
    assert!(lab.shader(0).is_none());

    let lf = LevelFile::parse(&root.read("levels/factory/level").unwrap()).unwrap();
    assert_eq!(lf.shader_count, 1022, "factory shader table");
    assert_eq!(lf.shader_entries.len(), 1022);
    assert_eq!(lf.shader_entries[0].raw, "");
    let valid: Vec<&LevelShader> = lf.shader_entries.iter().filter(|s| !s.is_empty()).collect();
    assert_eq!(valid.len(), 1021);
    assert_eq!(lf.valid_shader_count(), 1021);
    // Names/textures are non-empty for the vast majority of the entries.
    let with_name = valid.iter().filter(|s| !s.name.is_empty()).count();
    let with_texture = valid.iter().filter(|s| !s.texture.is_empty()).count();
    assert!(with_name >= 1000, "names: {with_name}");
    assert!(with_texture >= 1000, "textures: {with_texture}");
    // Entry ids match their positions and `shader(id)` returns the same entry.
    for (i, s) in lf.shader_entries.iter().enumerate() {
        assert_eq!(s.id as usize, i);
        if !s.is_empty() {
            let got = lf.shader(s.id).expect("non-empty entry must resolve");
            assert_eq!(got, s);
        }
    }
    // A known material from the real table.
    let known = valid
        .iter()
        .find(|s| s.texture.eq_ignore_ascii_case("crete\\crete_beton_01d"))
        .expect("crete\\crete_beton_01d in the factory shader table");
    assert_eq!(known.name, "default");
    assert_eq!(known.lightmaps.len(), 2);
    assert!(known.lightmaps.iter().all(|l| is_lightmap_name(l)));
    // Lightmaps of the table all have the `lmap#<sector>_<n>` shape.
    let keys: Vec<LmapKey> = valid
        .iter()
        .flat_map(|s| s.lightmaps.iter())
        .filter_map(|l| parse_lmap_name(l))
        .collect();
    assert!(keys.len() > 1000, "factory shader table lightmap refs: {}", keys.len());
    assert!(keys.iter().all(|k| k.sector.is_some() && k.index.is_some()));

    // Unique base textures: most of the table names are shared by several entries.
    let unique: BTreeSet<String> = valid
        .iter()
        .filter(|s| !is_lightmap_name(&s.texture))
        .map(|s| s.texture.to_ascii_lowercase())
        .collect();
    assert!(unique.len() > 300 && unique.len() < valid.len());
}

// ---------------------------------------------------------------------------
// Material groups
// ---------------------------------------------------------------------------

#[test]
fn material_groups_real_are_consistent() {
    let Some(root) = root() else {
        eprintln!("skip: {} not present", DATA_INSTALL);
        return;
    };
    for (name, min_visuals) in [("labx8", 1000usize), ("factory", 12_000usize)] {
        let lf = LevelFile::parse(&root.read(&format!("levels/{name}/level")).unwrap()).unwrap();
        let groups = lf.material_groups();
        assert!(!groups.is_empty(), "{name}: no groups");
        assert!(lf.visuals.len() >= min_visuals, "{name}: {} visuals", lf.visuals.len());

        // Every visual belongs to exactly one group.
        let mut seen = vec![0usize; lf.visuals.len()];
        for g in &groups {
            for &vi in &g.visuals {
                seen[vi] += 1;
                assert_eq!(lf.visuals[vi].shader_id, g.shader_id);
            }
        }
        assert!(seen.iter().all(|&c| c == 1), "{name}: visual not in exactly one group");

        // Sums match the whole level.
        let vtx: u64 = groups.iter().map(|g| g.vertex_count).sum();
        let idx: u64 = groups.iter().map(|g| g.index_count).sum();
        assert_eq!(vtx, lf.total_vertices(), "{name}");
        assert_eq!(idx, lf.total_indices(), "{name}");
        for g in &groups {
            let gv: u64 = g.visuals.iter().map(|&i| lf.visuals[i].vertex_count as u64).sum();
            let gi: u64 = g.visuals.iter().map(|&i| lf.visuals[i].index_count as u64).sum();
            assert_eq!(g.vertex_count, gv, "{name}: group {}", g.shader_id);
            assert_eq!(g.index_count, gi, "{name}: group {}", g.shader_id);
            assert_eq!(g.visual_count(), g.visuals.len());
            assert_eq!(g.triangle_count(), g.index_count / 3);
            let with_container: Vec<usize> = g
                .visuals
                .iter()
                .copied()
                .filter(|&i| lf.visuals[i].container.is_some())
                .collect();
            let range_visuals: Vec<usize> = g.ranges.iter().map(|r| r.visual).collect();
            assert_eq!(range_visuals, with_container, "{name}: ranges of group {}", g.shader_id);
            for r in &g.ranges {
                assert_eq!(Some(r.container), lf.visuals[r.visual].container);
            }
        }

        // Sorted by descending index count, vertex count, then shader id.
        for w in groups.windows(2) {
            let ord = (w[0].index_count, w[0].vertex_count, std::cmp::Reverse(w[0].shader_id))
                .cmp(&(w[1].index_count, w[1].vertex_count, std::cmp::Reverse(w[1].shader_id)));
            assert_eq!(ord, std::cmp::Ordering::Greater, "{name}: groups not sorted");
        }
        assert_eq!(groups, lf.material_groups(), "{name}: material_groups must be deterministic");

        // Shader resolution: groups with a valid id carry the table entry.
        for g in &groups {
            match lf.shader(g.shader_id) {
                Some(s) => {
                    assert!(g.has_shader());
                    assert_eq!(g.shader.as_ref(), Some(s));
                    assert_eq!(g.shader_name, s.name);
                    assert_eq!(g.texture, s.texture);
                }
                None => {
                    assert!(!g.has_shader());
                    assert!(g.shader.is_none());
                    assert!(g.shader_name.is_empty() && g.texture.is_empty());
                }
            }
        }
        // Reserved id 0 (MT_HIERRARHY root visuals) has no geometry.
        if let Some(g0) = groups.iter().find(|g| g.shader_id == 0) {
            assert!(!g0.has_shader());
            assert_eq!(g0.index_count, 0, "{name}: reserved shader group draws geometry");
        }
        assert_eq!(groups.len(), lf.visuals.iter().map(|v| v.shader_id).collect::<BTreeSet<_>>().len());
    }
}

// ---------------------------------------------------------------------------
// Level directory textures
// ---------------------------------------------------------------------------

#[test]
fn parse_lmap_names() {
    assert_eq!(
        parse_lmap_name("lmap#1_2.dds"),
        Some(LmapKey {
            sector: Some(1),
            index: Some(2)
        })
    );
    assert_eq!(
        parse_lmap_name("levels/factory/lmap#30_1.dds"),
        Some(LmapKey {
            sector: Some(30),
            index: Some(1)
        })
    );
    assert_eq!(
        parse_lmap_name("lmap#.dds"),
        Some(LmapKey {
            sector: None,
            index: None
        })
    );
    assert_eq!(parse_lmap_name("lmap#x_y.dds").map(|k| (k.sector, k.index)), Some((None, None)));
    assert!(parse_lmap_name("level_lods.dds").is_none());
    assert!(parse_lmap_name("crete.dds").is_none());
}

#[test]
fn level_textures_real_factory_and_labx8() {
    let Some(root) = root() else {
        eprintln!("skip: {} not present", DATA_INSTALL);
        return;
    };
    // labx8: 4 lightmaps of 2 sectors, DXT5 1024x1024.
    let lab = LevelTextures::scan(&root, "labx8").unwrap();
    assert_eq!(lab.level, "labx8");
    assert_eq!(lab.dir, "levels/labx8");
    assert_eq!(lab.lmap_count(), 4);
    let keys: BTreeSet<(u32, u32)> = lab
        .lmap_keys()
        .iter()
        .map(|k| (k.sector.unwrap(), k.index.unwrap()))
        .collect();
    assert_eq!(keys, BTreeSet::from([(1, 1), (1, 2), (2, 1), (2, 2)]));
    for f in &lab.lmaps {
        let d = f.dds.as_ref().unwrap_or_else(|| panic!("{}: no DDS header", f.name));
        assert_eq!((d.width, d.height), (1024, 1024), "{}", f.name);
        assert_eq!(d.format_class, DdsFormatClass::Bc3, "{}", f.name);
        assert_eq!(f.bytes, 1_048_704, "{}", f.name);
        assert_eq!(d.file_bytes, f.bytes);
        assert_eq!(d.pixel_bytes(), f.bytes - d.data_offset as u64);
        assert!(f.virtual_path.starts_with("levels/labx8/"));
    }
    assert!(lab.lods.is_empty() && lab.lods_normal.is_empty());
    assert!(lab.build_details.is_none());
    assert_eq!(lab.level_stat.as_ref().map(|f| f.name.as_str()), Some("level_stat.tga"));
    assert!(lab.level_stat.as_ref().unwrap().dds.is_none());
    assert_eq!(lab.total_bytes(), 4 * 1_048_704 + 22_374);
    assert!(lab.warnings.is_empty());

    // factory: 30 sectors x 2 lightmaps + lods + normals + build details.
    let fac = LevelTextures::scan(&root, "factory").unwrap();
    assert_eq!(fac.lmap_count(), 60);
    let sectors: BTreeSet<u32> = fac.lmap_keys().iter().filter_map(|k| k.sector).collect();
    assert_eq!(sectors.len(), 30);
    assert_eq!(*sectors.iter().next().unwrap(), 1);
    assert_eq!(*sectors.iter().next_back().unwrap(), 30);
    assert!(fac.lmap_keys().iter().all(|k| k.index.is_some()));
    for f in &fac.lmaps {
        let d = f.dds.as_ref().unwrap_or_else(|| panic!("{}: no DDS header", f.name));
        assert!(d.width >= 1024 && d.height >= 1024, "{}: {}x{}", f.name, d.width, d.height);
        assert!(matches!(d.format_class, DdsFormatClass::Bc2 | DdsFormatClass::Bc3), "{}", f.name);
    }
    assert_eq!(fac.lods.len(), 1);
    assert_eq!(fac.lods[0].name, "level_lods.dds");
    assert_eq!(fac.lods_normal.len(), 1);
    assert_eq!(fac.lods_normal[0].name, "level_lods_nm.dds");
    let lods_dds = fac.lods[0].dds.as_ref().unwrap();
    assert_eq!((lods_dds.width, lods_dds.height), (2048, 2048));
    let bd = fac.build_details.as_ref().expect("build_details.dds");
    assert!(bd.dds.is_some());
    assert_eq!(fac.level_stat.as_ref().map(|f| f.name.as_str()), Some("level_stat.tga"));
    assert!(fac.warnings.is_empty(), "warnings: {:?}", fac.warnings);
    // `total_dds_bytes` == sum of every scanned DDS.
    let sum: u64 = fac.dds_files().map(|f| f.bytes).sum();
    assert_eq!(fac.total_dds_bytes(), sum);
    assert_eq!(fac.total_bytes(), sum + fac.level_stat.as_ref().unwrap().bytes);
    // Deterministic.
    assert_eq!(fac, LevelTextures::scan(&root, "factory").unwrap());

    // Missing level directory is an error, not a panic.
    assert!(LevelTextures::scan(&root, "no_such_level_xyz").is_err());
}

// ---------------------------------------------------------------------------
// Material resolution
// ---------------------------------------------------------------------------

#[test]
fn resolver_real_root_is_deterministic() {
    let Some(root) = root() else {
        eprintln!("skip: {} not present", DATA_INSTALL);
        return;
    };
    let resolver = MaterialResolver::new(&root);

    // Lightmaps resolve inside the level directory (before textures/).
    let m = resolver.resolve("lmap#1_1", "labx8");
    assert!(m.exists);
    assert_eq!(m.texture_path.as_deref(), Some("levels/labx8/lmap#1_1.dds"));
    let d = m.dds.as_ref().expect("lmap header");
    assert_eq!((d.width, d.height), (1024, 1024));
    assert_eq!(d.format_class, DdsFormatClass::Bc3);
    assert!(m.thm.is_none() && m.thm_path.is_none());

    // A known texture with both DDS and THM in the partial test root.
    let m = resolver.resolve("crete\\crete_beton_0", "factory");
    if m.exists {
        assert_eq!(m.texture_path.as_deref(), Some("textures/crete/crete_beton_0.dds"));
        let d = m.dds.as_ref().unwrap();
        assert!(d.width >= 64 && d.height >= 64);
        if let Some(t) = &m.thm {
            assert_eq!(t.width, d.width);
            assert_eq!(t.height, d.height);
        }
    }

    // The table of both real levels: some resolve, some are absent (the test
    // root ships only part of the texture folders), and the result is stable.
    for level in ["labx8", "factory"] {
        let lf = LevelFile::parse(&root.read(&format!("levels/{level}/level")).unwrap()).unwrap();
        let a = resolver.resolve_base_textures(&lf, level);
        let b = resolver.resolve_base_textures(&lf, level);
        assert_eq!(a, b, "{level}: resolution must be deterministic");
        let all = resolver.resolve_level(&lf, level);
        assert_eq!(all, resolver.resolve_level(&lf, level), "{level}: resolve_level deterministic");
        for m in &a {
            assert!(
                all.iter().any(|x| x.name.eq_ignore_ascii_case(&m.name)),
                "{level}: {} missing from resolve_level",
                m.name
            );
        }
        let found = a.iter().filter(|m| m.exists).count();
        assert!(found > 10, "{level}: resolved DDS {found}/{}", a.len());
        assert!(a.iter().any(|m| m.dds.is_some()));
        assert!(a.iter().any(|m| m.thm.is_some()));
        // Every resolved DDS has a valid header; every present `.thm` parsed.
        for m in a.iter().filter(|m| m.exists) {
            let d = m.dds.as_ref().unwrap_or_else(|| panic!("{level}: {} without header", m.name));
            assert!(d.width > 0 && d.height > 0);
            assert!(!d.format_desc.is_empty());
            assert!(m.texture_path.as_deref().unwrap().ends_with(".dds"));
        }
        // Unique names in the output.
        let unique: BTreeSet<String> = a.iter().map(|m| m.name.to_ascii_lowercase()).collect();
        assert_eq!(unique.len(), a.len(), "{level}: duplicate resolved names");
    }
}

#[test]
fn resolver_synthetic_root_resolves_everything() {
    // Build a self-contained asset root in the system temp dir.
    let base = std::env::temp_dir().join(format!("gwe_materials_test_{}", std::process::id()));
    let _ = fs::remove_dir_all(&base);
    let gamedata = base.join("gamedata");
    let level_dir = gamedata.join("levels").join("test1");
    let crete_dir = gamedata.join("textures").join("crete");
    let mtl_dir = gamedata.join("textures").join("MTL"); // different case on purpose
    fs::create_dir_all(&level_dir).unwrap();
    fs::create_dir_all(&crete_dir).unwrap();
    fs::create_dir_all(&mtl_dir).unwrap();

    let dds = dds_dxt1_4x4();
    let thm = thm_bytes();
    // Level-local lightmap (resolved before textures/).
    fs::write(level_dir.join("lmap#0_1.dds"), &dds).unwrap();
    // Base texture with THM.
    fs::write(crete_dir.join("crete_beton_0.dds"), &dds).unwrap();
    fs::write(crete_dir.join("crete_beton_0.thm"), &thm).unwrap();
    // Base texture with a case-mismatched folder, DDS only (no THM).
    fs::write(mtl_dir.join("mtl_wall.dds"), &dds).unwrap();
    // THM-only texture (parameters without an image).
    fs::write(crete_dir.join("crete_ghost.thm"), &thm).unwrap();
    // The level file itself.
    let level = level_with_shaders(&[
        "",
        "default/crete\\crete_beton_0,lmap#0_1",
        "def_shaders\\def_vertex/mtl\\mtl_wall",
        "default/crete\\crete_ghost",
        "default/crete\\crete_missing",
    ]);
    fs::write(level_dir.join("level"), &level).unwrap();

    let root = AssetRoot::open(&base).unwrap();
    let lf = LevelFile::parse(&fs::read(level_dir.join("level")).unwrap()).unwrap();
    let resolver = MaterialResolver::new(&root);

    // resolve_level: unique textures in table order (lightmaps included).
    let all = resolver.resolve_level(&lf, "test1");
    assert_eq!(all.len(), 5, "unique names: {:?}", all.iter().map(|m| &m.name).collect::<Vec<_>>());
    assert!(all
        .iter()
        .all(|m| m.exists || m.thm.is_some() || m.name.eq_ignore_ascii_case("crete\\crete_missing")));
    let light: Vec<_> = all.iter().filter(|m| is_lightmap_name(&m.name)).collect();
    assert_eq!(light.len(), 1);
    assert_eq!(light[0].texture_path.as_deref(), Some("levels/test1/lmap#0_1.dds"));

    // Base textures: 4 names, 3 with DDS (100% of DDS-backed ones resolve).
    let base_res = resolver.resolve_base_textures(&lf, "test1");
    assert_eq!(base_res.len(), 4);
    let by_name = |n: &str| base_res.iter().find(|m| m.name.eq_ignore_ascii_case(n)).unwrap();

    let beton = by_name("crete\\crete_beton_0");
    assert!(beton.exists);
    assert_eq!(beton.texture_path.as_deref(), Some("textures/crete/crete_beton_0.dds"));
    assert_eq!(beton.thm_path.as_deref(), Some("textures/crete/crete_beton_0.thm"));
    let d = beton.dds.as_ref().unwrap();
    assert_eq!((d.width, d.height), (4, 4));
    assert_eq!(d.format_class, DdsFormatClass::Bc1);
    assert_eq!(d.file_bytes, dds.len() as u64);
    let t = beton.thm.as_ref().expect("thm");
    assert_eq!(t.tex_type, Some(3));
    assert_eq!(t.type_name, "NormalMap");
    assert_eq!(t.format_name, "DXT5");
    assert_eq!((t.width, t.height), (256, 128));
    assert!(t.has_alpha && t.has_bump() && t.has_detail());
    assert_eq!(t.bump_name.as_deref(), Some("crete\\crete_beton_0_bump"));
    assert_eq!(t.bump_mode, Some(2));
    assert_eq!(t.detail_name.as_deref(), Some("detail\\detail_test"));
    assert_eq!(t.detail_scale, Some(2.5));

    // Case-insensitive lookup of the folder (`MTL` on disk, `mtl` in the table).
    let wall = by_name("mtl\\mtl_wall");
    assert!(wall.exists);
    assert_eq!(wall.texture_path.as_deref(), Some("textures/mtl/mtl_wall.dds"));
    assert!(wall.dds.is_some());
    assert!(wall.thm_path.is_none() && wall.thm.is_none() && !wall.has_thm());

    // THM-only and fully missing.
    let ghost = by_name("crete\\crete_ghost");
    assert!(!ghost.exists);
    assert!(ghost.texture_path.is_none() && ghost.dds.is_none());
    assert!(ghost.has_thm() && ghost.thm.is_some());
    let missing = by_name("crete\\crete_missing");
    assert!(!missing.exists && missing.texture_path.is_none() && !missing.has_thm());

    // DDS-backed names: 2 of 2 (100%) resolved in this root.
    let dds_backed = base_res.iter().filter(|m| m.exists).count();
    assert_eq!(dds_backed, 2);
    let backed_ok = base_res
        .iter()
        .filter(|m| {
            let n = m.name.to_ascii_lowercase();
            n != "crete\\crete_ghost" && n != "crete\\crete_missing"
        })
        .all(|m| m.exists && m.dds.is_some());
    assert!(backed_ok, "every texture with a DDS in the synthetic root must resolve");

    // Level scan sees the synthetic lightmap and nothing else it does not know.
    let tex = LevelTextures::scan(&root, "test1").unwrap();
    assert_eq!(tex.lmap_count(), 1);
    assert_eq!(tex.lmap_keys()[0].sector, Some(0));
    assert_eq!(tex.lmap_keys()[0].index, Some(1));
    assert_eq!(tex.lmaps[0].dds.as_ref().unwrap().width, 4);
    assert!(tex.lods.is_empty() && tex.level_stat.is_none());

    let _ = fs::remove_dir_all(&base);
}
