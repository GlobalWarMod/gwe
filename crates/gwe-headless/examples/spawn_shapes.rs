//! Audit level.spawn against the effective visual registry and OGF shape records.
//! Run with GWE_ROOT set and the level name as the first argument.
use gwe_alife::spawn::SpawnFile;
use gwe_assets::AssetRoot;
use gwe_assets_xray::ogf::{self, BonePrimitive, OgfFile};
use std::collections::{BTreeMap, HashMap};

fn inspect(root: &AssetRoot, path: &str) -> &'static str {
    let Ok(data) = root.read(path) else {
        return "missing_ogf";
    };
    let Ok(file) = OgfFile::parse(&data) else {
        return "invalid_ogf";
    };
    let raw = match gwe_assets_xray::chunk::chunk_data(&data, ogf::chunk_id::OGF_S_IKDATA, "spawn")
    {
        Ok(Some(data)) => data,
        Ok(None) => return "no_ik",
        Err(_) => return "invalid_ik",
    };
    let Ok(shapes) = ogf::bone_primitives(raw, file.bones.len()) else {
        return "invalid_ik";
    };
    if shapes.len() != file.ikdata.len()
        || file.ikdata.iter().any(|b| {
            !b.rest_rotate
                .iter()
                .chain(&b.rest_translate)
                .all(|x| x.is_finite())
        })
    {
        return "invalid_bind";
    }
    let mut count = 0;
    for (shape, _) in shapes {
        if !shape.valid() {
            eprintln!("rejected path={path} primitive={shape:?}");
            return "invalid_shape";
        }
        if shape != BonePrimitive::None {
            count += 1;
        }
    }
    if count == 0 { "no_shape" } else { "has_shape" }
}

fn main() -> Result<(), String> {
    let dir = std::env::var("GWE_ROOT").map_err(|_| "set GWE_ROOT")?;
    let level = std::env::args().nth(1).ok_or("missing level name")?;
    if level.is_empty()
        || !level
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-'))
    {
        return Err("invalid level name".into());
    }
    let root = AssetRoot::open(&dir).map_err(|e| e.to_string())?;
    let data = root
        .read(&format!("levels/{level}/level.spawn"))
        .map_err(|e| e.to_string())?;
    let spawn = SpawnFile::parse_level_spawn(&data).map_err(|e| e.to_string())?;
    let items = gwe_items::ItemRegistry::load(std::path::Path::new(&dir));
    let db = items
        .configs()
        .filter(|d| !d.is_empty())
        .ok_or("missing configs")?;
    let mut models = HashMap::new();
    let mut counts = BTreeMap::new();
    let start = std::time::Instant::now();
    let focus = std::env::args().nth(2);
    for o in &spawn.objects {
        let status = if !o.position.iter().chain(&o.angle).all(|x| x.is_finite()) {
            "invalid_pose"
        } else if o.parent != u16::MAX {
            "parented"
        } else if let Some(raw) = db.value(&o.section, "visual") {
            let name = raw
                .trim()
                .trim_matches('"')
                .replace('\\', "/")
                .to_ascii_lowercase();
            let mut path = format!("meshes/{}", name.trim_start_matches('/'));
            if !path.ends_with(".ogf") {
                path.push_str(".ogf");
            }
            *models
                .entry(path.clone())
                .or_insert_with(|| inspect(&root, &path))
        } else {
            "no_visual"
        };
        if focus
            .as_ref()
            .is_some_and(|pattern| o.name.contains(pattern))
        {
            eprintln!(
                "class={:?} visual={:?}",
                db.class_of(&o.section),
                db.value(&o.section, "visual")
            );
        }
        *counts.entry(status).or_insert(0usize) += 1;
        if status.starts_with("invalid")
            || focus
                .as_ref()
                .is_some_and(|pattern| o.name.contains(pattern))
        {
            println!(
                "spawn={} section={} name={} status={status}",
                o.spawn_id, o.section, o.name
            );
        }
    }
    println!(
        "{level} objects={} models={} scan_ms={:.2} {counts:?}",
        spawn.objects.len(),
        models.len(),
        start.elapsed().as_secs_f64() * 1000.
    );
    if counts.keys().any(|s| s.starts_with("invalid")) {
        return Err("invalid spawn records".into());
    }
    Ok(())
}
