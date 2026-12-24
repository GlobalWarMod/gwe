//! Blender/shader-name inventory of the real level material tables
//! (`levels/<name>/level`, `fsL_SHADERS`): `factory` and `labx8`.

use std::path::PathBuf;

use gwe_assets::AssetRoot;
use gwe_assets_xray::level::LevelFile;
use gwe_assets_xray::shader_inventory::ShaderInventory;

const DATA_INSTALL: &str = r"D:\Games\GlobalWarRust";

fn root() -> Option<AssetRoot> {
    let p = PathBuf::from(DATA_INSTALL);
    if p.join("gamedata").is_dir() {
        AssetRoot::open(p).ok()
    } else {
        None
    }
}

fn inventory(root: &AssetRoot, level: &str) -> ShaderInventory {
    let bytes = root
        .read(&format!("levels/{level}/level"))
        .unwrap_or_else(|e| panic!("{level}: read level: {e}"));
    let lf = LevelFile::parse(&bytes).unwrap_or_else(|e| panic!("{level}: parse level: {e}"));
    ShaderInventory::from_level(level, &lf)
}

#[test]
fn real_factory_inventory() {
    let Some(root) = root() else {
        eprintln!("skip: {DATA_INSTALL} not present");
        return;
    };
    let inv = inventory(&root, "factory");
    assert_eq!(inv.table_entries, 1022, "fsL_SHADERS entries");
    assert_eq!(inv.material_entries, 1021, "non-empty entries");
    assert_eq!(inv.named_entries, 1021, "entries with a blender name");
    assert_eq!(inv.unnamed_entries, 0);
    assert_eq!(inv.unique(), 17, "unique blender names");
    assert_eq!(inv.total(), 1021);
    assert_eq!(inv.count("default"), Some(810));
    assert_eq!(inv.count("def_shaders\\def_vertex"), Some(111));
    assert_eq!(inv.count("def_shaders\\def_objects_lod"), Some(24));
    assert_eq!(inv.count("def_shaders\\def_trans"), Some(18));
    assert_eq!(inv.count("flora\\leaf_wave"), Some(13));
    assert_eq!(inv.count("def_shaders\\def_trans_v"), Some(11));
    assert_eq!(inv.count("flora\\trunk_wave"), Some(8));
    assert_eq!(inv.count("def_shaders\\def_aref"), Some(8));
    assert_eq!(inv.count("def_shaders\\def_aref_v"), Some(6));
    assert_eq!(inv.count("effects\\glow"), Some(3));
    assert_eq!(inv.count("effects\\lightplanes"), Some(2));
    assert_eq!(inv.count("selflight"), Some(2));
    assert_eq!(inv.count("details\\lod"), Some(1));
    assert_eq!(inv.count("effects\\water"), Some(1));
    assert_eq!(inv.count("levels\\la14_rostok_factory_asphalt"), Some(1));
    assert_eq!(inv.count("levels\\la14_rostok_factory_earth"), Some(1));
    assert_eq!(inv.count("levels\\la14_rostok_factory_grass"), Some(1));
    // Sorted view: descending counts, ties alphabetical.
    let sorted = inv.sorted_names();
    assert_eq!(sorted.len(), 17);
    assert_eq!(sorted[0].name, "default");
    assert_eq!(sorted[0].count, 810);
    assert_eq!(sorted[1].name, "def_shaders\\def_vertex");
    println!("factory: {} unique names, {} entries", inv.unique(), inv.total());
    for n in &sorted {
        println!("  {:>4} x {}", n.count, n.name);
    }
}

#[test]
fn real_labx8_inventory() {
    let Some(root) = root() else {
        eprintln!("skip: {DATA_INSTALL} not present");
        return;
    };
    let inv = inventory(&root, "labx8");
    assert_eq!(inv.table_entries, 155);
    assert_eq!(inv.material_entries, 154);
    assert_eq!(inv.named_entries, 154);
    assert_eq!(inv.unique(), 11);
    assert_eq!(inv.total(), 154);
    assert_eq!(inv.count("default"), Some(96));
    assert_eq!(inv.count("def_shaders\\def_vertex"), Some(38));
    assert_eq!(inv.count("effects\\lightplanes"), Some(4));
    assert_eq!(inv.count("effects\\glow"), Some(3));
    assert_eq!(inv.count("selflight"), Some(3));
    assert_eq!(inv.count("def_shaders\\def_aref"), Some(2));
    assert_eq!(inv.count("def_shaders\\def_aref_v"), Some(2));
    assert_eq!(inv.count("effects\\wallmarkblend"), Some(2));
    assert_eq!(inv.count("effects\\wallmarkmult"), Some(2));
    assert_eq!(inv.count("def_shaders\\def_trans"), Some(1));
    assert_eq!(inv.count("effects\\water"), Some(1));
    println!("labx8: {} unique names, {} entries", inv.unique(), inv.total());
    for n in &inv.sorted_names() {
        println!("  {:>4} x {}", n.count, n.name);
    }
}
