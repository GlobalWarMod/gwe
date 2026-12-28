//! Input identity and allocation limits, plan 81A-3.

use gwe_assets_xray::{CformMesh, LevelFile, OgfFile};

fn chunk(id: u32, payload: &[u8]) -> Vec<u8> {
    let mut out = id.to_le_bytes().to_vec();
    out.extend((payload.len() as u32).to_le_bytes());
    out.extend(payload);
    out
}

fn visual(id: u32, shader: u16, link: Option<u32>) -> Vec<u8> {
    let mut header = [0u8; 44];
    header[0] = 4;
    header[2..4].copy_from_slice(&shader.to_le_bytes());
    let mut data = chunk(1, &header);
    if let Some(link) = link {
        let mut children = 1u32.to_le_bytes().to_vec();
        children.extend(link.to_le_bytes());
        data.extend(chunk(10, &children));
    }
    chunk(id, &data)
}

#[test]
fn visual_ids_are_sorted_or_refused_never_compacted() {
    let zero = visual(0, 7, None);
    let one = visual(1, 9, Some(0));
    let permuted = chunk(3, &[one.clone(), zero.clone()].concat());
    let level = LevelFile::parse(&permuted).unwrap();
    assert_eq!(level.visuals[0].shader_id, 7);
    assert_eq!(level.visuals[1].shader_id, 9);
    for stream in [
        one.clone(),
        [zero.clone(), zero.clone()].concat(),
        [zero.clone(), visual(2, 9, None)].concat(),
        [
            zero.clone(),
            visual(0x8000_0001, 8, None),
            visual(2, 9, None),
        ]
        .concat(),
        [zero.clone(), chunk(1, &[])].concat(),
        [zero, visual(0x7fff_ffff, 9, None)].concat(),
        visual(0, 0, Some(3)),
        [visual(0, 0, Some(1)), one].concat(),
    ] {
        let err = LevelFile::parse(&chunk(3, &stream)).unwrap_err();
        assert!(err.to_string().contains("level visuals"), "{err}");
    }
}

#[test]
fn truncated_cform_and_ogf_arrays_are_refused() {
    let mut cform = vec![0u8; 36 + 12];
    cform[0] = 4;
    cform[4] = 1;
    cform[8] = 1;
    let err = CformMesh::parse(&cform).unwrap_err();
    assert!(err.to_string().contains("cform faces"), "{err}");

    let mut ogf = visual(0, 0, None)[8..].to_vec();
    ogf.extend(chunk(4, &u32::MAX.to_le_bytes()));
    ogf.extend(chunk(10, &1_000_000u32.to_le_bytes()));
    let file = OgfFile::parse(&ogf).unwrap();
    assert!(file.indices.is_none());
    assert!(file.children_links.is_empty());
    assert!(file.warnings.iter().any(|w| w.contains("OGF_INDICES")));
    assert!(file.warnings.iter().any(|w| w.contains("OGF_CHILDREN_L")));
}

#[test]
fn k00_marsh_tree_containers_fit_the_selected_window() {
    use gwe_assets_xray::ogf::mt_type::{MT_TREE_PM, MT_TREE_ST};
    use gwe_assets_xray::LevelGeom;
    let Some(root) = std::env::var_os("GWE_GAMEDATA") else {
        eprintln!("set GWE_GAMEDATA to the complete GlobalWar gamedata tree");
        return;
    };
    let dir = std::path::Path::new(&root).join("levels/k00_marsh");
    let level = LevelFile::parse(&std::fs::read(dir.join("level")).unwrap()).unwrap();
    let geom = LevelGeom::parse(&std::fs::read(dir.join("level.geom")).unwrap()).unwrap();
    let mut trees = 0;
    for (id, visual) in level.visuals.iter().enumerate() {
        if !matches!(visual.vtype, MT_TREE_ST | MT_TREE_PM) {
            continue;
        }
        let Some(c) = visual.container else { continue };
        let range = visual
            .active_index_range_checked(&geom)
            .unwrap_or_else(|e| panic!("k00_marsh visual {id}: {e}"));
        let start = range.index_base as usize * 2;
        let end = start + range.index_count as usize * 2;
        assert!(geom.index_buffers[c.index.id as usize].raw[start..end]
            .chunks_exact(2)
            .all(|b| u32::from(u16::from_le_bytes([b[0], b[1]])) < range.vertex_count));
        trees += 1;
    }
    assert_eq!(trees, 8627);
}
