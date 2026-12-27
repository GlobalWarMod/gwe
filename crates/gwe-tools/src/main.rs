//! `gwe-asset-dump` — spike S3 phase 0 asset reader dump.
//!
//! Opens an X-Ray / GlobalWar asset root (`--root`), then reports what the
//! new `gwe-assets` / `gwe-assets-xray` readers extract from the content:
//! LTX documents, level containers (`level.geom`, `level`, `level.cform`,
//! `level.ai`, `level.game`, `level.spawn`, `all.spawn`), OGF models, OMF
//! motion files, DDS textures and THM texture descriptions.
//!
//! Usage: `gwe-asset-dump --root <path> [--level <name>] [--samples N]`
//!
//! `--strict` selects the strict check (plan 81, V1/V2 skeleton) implemented
//! in `asset_dump/`: diagnostics counted per `(resource, stage, nested id,
//! code)`, a stage table, a delivery manifest, baseline exceptions, a JSON
//! report and exit codes 0/1/2. The informational dump below is unchanged.

mod asset_dump;

use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io::Read;
use std::process::ExitCode;
use std::time::Instant;

use gwe_assets::{AssetRoot, LtxDocument};
use gwe_assets_xray::dds::DdsFile;
use gwe_assets_xray::level::{
    is_lightmap_name, AllSpawnHeader, CformMesh, LevelAiHeader, LevelFile, LevelGeom, LevelGame,
    SpawnSummary,
};
use gwe_assets_xray::materials::{
    LevelTextureFile, LevelTextures, MaterialResolver, ResolvedMaterial,
};
use gwe_assets_xray::ogf::{mt_type_name, OgfFile};
use gwe_assets_xray::omf::OmfFile;
use gwe_assets_xray::thm::{self, ThmFile};

const USAGE: &str = "usage: gwe-asset-dump --root <path> [--level <name>] [--samples N]

  --root <path>   game directory containing gamedata/ (or the gamedata dir itself)
  --level <name>  level directory under gamedata/levels (default: factory)
  --samples N     number of detailed OGF/DDS samples to print (default: 8)
  --strict        strict check mode (see `gwe-asset-dump --strict --help`)
  --help          show this help
";

struct Args {
    root: String,
    level: String,
    samples: usize,
}

fn parse_args() -> Result<Option<Args>, String> {
    let mut root = None;
    let mut level = "factory".to_owned();
    let mut samples = 8usize;
    let mut it = std::env::args().skip(1);
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--help" | "-h" => return Ok(None),
            "--root" => {
                root = Some(it.next().ok_or("--root requires a value")?);
            }
            "--level" => {
                level = it.next().ok_or("--level requires a value")?;
            }
            "--samples" => {
                let v = it.next().ok_or("--samples requires a value")?;
                samples = v.parse().map_err(|_| format!("bad --samples value '{v}'"))?;
            }
            other => {
                if let Some(v) = other.strip_prefix("--root=") {
                    root = Some(v.to_owned());
                } else if let Some(v) = other.strip_prefix("--level=") {
                    level = v.to_owned();
                } else if let Some(v) = other.strip_prefix("--samples=") {
                    samples = v.parse().map_err(|_| format!("bad --samples value '{v}'"))?;
                } else {
                    return Err(format!("unknown argument '{other}'"));
                }
            }
        }
    }
    let root = root.ok_or("--root is required")?;
    Ok(Some(Args { root, level, samples }))
}

/// Recursively collect files with the given lowercase`.ext` suffix.
fn collect_files(root: &AssetRoot, dir: &str, ext: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_owned()];
    while let Some(d) = stack.pop() {
        let Ok(entries) = root.list_dir(&d) else { continue };
        for e in entries {
            let vp = if d.is_empty() { e.clone() } else { format!("{d}/{e}") };
            if e.ends_with('/') {
                stack.push(vp.trim_end_matches('/').to_owned());
            } else if e.to_ascii_lowercase().ends_with(ext) {
                out.push(vp);
            }
        }
    }
    out.sort();
    out
}

/// Read only the first `n` bytes of a virtual file.
fn read_prefix(root: &AssetRoot, vp: &str, n: usize) -> Option<Vec<u8>> {
    let p = root.find(vp).ok()?;
    let mut f = File::open(p).ok()?;
    let mut buf = vec![0u8; n];
    let mut got = 0usize;
    while got < n {
        match f.read(&mut buf[got..]) {
            Ok(0) => break,
            Ok(k) => got += k,
            Err(_) => break,
        }
    }
    buf.truncate(got);
    Some(buf)
}

/// Pick up to `n` evenly spread entries of a sorted list.
fn spread<'a>(list: &'a [String], n: usize) -> Vec<&'a String> {
    if n == 0 || list.is_empty() {
        return Vec::new();
    }
    if list.len() <= n {
        return list.iter().collect();
    }
    (0..n).map(|i| &list[i * list.len() / n]).collect()
}

struct Errors {
    items: Vec<String>,
    total: usize,
}

impl Errors {
    fn new() -> Self {
        Self {
            items: Vec::new(),
            total: 0,
        }
    }

    fn push(&mut self, msg: String) {
        self.total += 1;
        if self.items.len() < 40 {
            self.items.push(msg);
        }
    }
}

fn main() -> ExitCode {
    let raw: Vec<String> = std::env::args().skip(1).collect();
    if raw.iter().any(|a| a == "--strict" || a == "--strict=true") {
        return asset_dump::run(&raw);
    }
    let args = match parse_args() {
        Ok(Some(a)) => a,
        Ok(None) => {
            print!("{USAGE}");
            return ExitCode::SUCCESS;
        }
        Err(e) => {
            eprintln!("error: {e}\n\n{USAGE}");
            return ExitCode::from(2);
        }
    };
    let t0 = Instant::now();
    let root = match AssetRoot::open(&args.root) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("error: cannot open asset root: {e}");
            return ExitCode::from(1);
        }
    };
    println!("=== GWE asset dump ===");
    println!("requested root: {}", args.root);
    println!("opened root:    {}", root.root_path().display());

    let mut errors = Errors::new();

    dump_ltx(&root, &mut errors);
    dump_levels(&root, &args.level, args.samples, &mut errors);
    dump_ogf(&root, args.samples, &mut errors);
    dump_omf(&root, args.samples, &mut errors);
    dump_dds(&root, &args.level, args.samples, &mut errors);
    dump_thm(&root, args.samples, &mut errors);
    dump_materials(&root, &args.level, args.samples, &mut errors);

    println!();
    println!("=== errors / warnings ===");
    println!("total parse errors: {}", errors.total);
    for e in errors.items.iter().take(20) {
        println!("  ! {e}");
    }
    println!("elapsed: {:.2}s", t0.elapsed().as_secs_f64());
    ExitCode::SUCCESS
}

// ---------------------------------------------------------------------------
// LTX
// ---------------------------------------------------------------------------

fn dump_ltx(root: &AssetRoot, errors: &mut Errors) {
    println!();
    println!("=== LTX ===");
    // fsgame.ltx sits next to gamedata/ (flat `$alias$ = ...` list, no sections).
    if let Some(parent) = root.root_path().parent() {
        let fsgame = parent.join("fsgame.ltx");
        if let Ok(bytes) = std::fs::read(&fsgame) {
            let text = gwe_assets::decode_text(&bytes);
            let doc = LtxDocument::parse(&text);
            println!(
                "fsgame.ltx: {} bytes, sections={} items={} includes={} warnings={} (flat list, keys before any [section] are ignored like CInifile)",
                bytes.len(),
                doc.len(),
                doc.item_count(),
                doc.includes().len(),
                doc.warnings().len()
            );
        }
    }

    for vp in ["configs/game.ltx", "configs/fonts.ltx", "configs/defines.ltx"] {
        if !root.exists(vp) {
            println!("{vp}: missing");
            continue;
        }
        match LtxDocument::load(root, vp) {
            Ok(doc) => {
                println!(
                    "{}: sections={} items={} includes={} missing_includes={} warnings={}",
                    vp,
                    doc.len(),
                    doc.item_count(),
                    doc.includes().len(),
                    doc.missing_includes().len(),
                    doc.warnings().len()
                );
                if vp.ends_with("fonts.ltx") {
                    if let Some(s) = doc.section("font_letterica") {
                        println!(
                            "  [font_letterica]: base={:?} size={:?} name={:?} shader={:?}",
                            s.base,
                            s.get("size"),
                            s.get("name"),
                            s.get("shader")
                        );
                    }
                }
                for w in doc.warnings().iter().take(3) {
                    println!("  warning: {w}");
                }
                for m in doc.missing_includes().iter().take(3) {
                    println!("  missing include: {m}");
                }
            }
            Err(e) => {
                errors.push(format!("{vp}: {e}"));
                println!("{vp}: ERROR {e}");
            }
        }
    }

    // Sweep all configs/**/*.ltx.
    let ltx_files = collect_files(root, "configs", ".ltx");
    let start = Instant::now();
    let mut parsed = 0usize;
    let mut failed = 0usize;
    let mut sections = 0usize;
    let mut items = 0usize;
    let mut includes = 0usize;
    let mut missing = 0usize;
    let mut warnings = 0usize;
    let mut warning_kinds: BTreeMap<String, usize> = BTreeMap::new();
    let mut sample_warnings: Vec<String> = Vec::new();
    for vp in &ltx_files {
        match LtxDocument::load(root, vp) {
            Ok(doc) => {
                parsed += 1;
                sections += doc.len();
                items += doc.item_count();
                includes += doc.includes().len();
                missing += doc.missing_includes().len();
                warnings += doc.warnings().len();
                for w in doc.warnings() {
                    let key = match w.find("]: ") {
                        Some(pos) => w[pos + 3..].split('[').next().unwrap_or("").trim().to_owned(),
                        None => w.split('[').next().unwrap_or(w).trim().to_owned(),
                    };
                    *warning_kinds.entry(key).or_insert(0) += 1;
                    if sample_warnings.len() < 8 {
                        sample_warnings.push(format!("{vp}: {w}"));
                    }
                }
            }
            Err(e) => {
                failed += 1;
                if failed <= 5 {
                    errors.push(format!("{vp}: {e}"));
                }
            }
        }
    }
    println!(
        "configs sweep: files={} parsed={} failed={} sections={} items={} includes={} missing_includes={} warnings={} in {:.2}s",
        ltx_files.len(),
        parsed,
        failed,
        sections,
        items,
        includes,
        missing,
        warnings,
        start.elapsed().as_secs_f64()
    );
    if !warning_kinds.is_empty() {
        let mut kinds: Vec<_> = warning_kinds.into_iter().collect();
        kinds.sort_by(|a, b| b.1.cmp(&a.1));
        println!(
            "  top warnings: {}",
            kinds
                .iter()
                .take(6)
                .map(|(k, v)| format!("{k} x{v}"))
                .collect::<Vec<_>>()
                .join("; ")
        );
    }
    for w in &sample_warnings {
        println!("  sample warning: {w}");
    }
}

// ---------------------------------------------------------------------------
// Levels
// ---------------------------------------------------------------------------

fn dump_levels(root: &AssetRoot, level: &str, samples: usize, errors: &mut Errors) {
    println!();
    println!("=== Levels ===");
    let available = root.list_dir("levels").unwrap_or_default();
    println!(
        "levels/: {}",
        available
            .iter()
            .map(|s| s.trim_end_matches('/'))
            .collect::<Vec<_>>()
            .join(", ")
    );

    let dir = format!("levels/{level}");
    if !root.exists(&dir) {
        errors.push(format!("level '{level}' not found under levels/"));
        println!("level '{level}': not found");
        return;
    }

    // level.geom
    let geom_vp = format!("{dir}/level.geom");
    if root.exists(&geom_vp) {
        match root.read(&geom_vp).map_err(|e| e.to_string()).and_then(|d| {
            let size = d.len();
            LevelGeom::parse(&d).map(|g| (g, size)).map_err(|e| e.to_string())
        }) {
            Ok((geom, size)) => {
                let chunks: Vec<String> = geom
                    .chunks
                    .iter()
                    .map(|c| format!("{}={}", c.id, c.size))
                    .collect();
                println!(
                    "level.geom ({} bytes): chunks=[{}] header={:?} VB={} (verts={}) IB={} (indices={}) SWI_items={} windows={}",
                    size,
                    chunks.join(" "),
                    geom.header,
                    geom.vertex_buffers.len(),
                    geom.total_vertices(),
                    geom.index_buffers.len(),
                    geom.total_indices(),
                    geom.swis.len(),
                    geom.swis.iter().map(|s| s.sw.len()).sum::<usize>()
                );
                let vb_info: Vec<String> = geom
                    .vertex_buffers
                    .iter()
                    .take(6)
                    .map(|b| format!("{}v×{}B", b.vertex_count, b.vertex_size))
                    .collect();
                println!("  VB sizes: {}", vb_info.join(", "));
                if let Some(b) = geom.vertex_buffers.first() {
                    let decl: Vec<String> = b
                        .decl
                        .iter()
                        .filter(|e| !e.is_end())
                        .map(|e| format!("{}{}(t{})", e.usage_name(), e.usage_index, e.type_))
                        .collect();
                    println!("  VB[0] decl: {}", decl.join(", "));
                }
                for w in geom.warnings.iter().take(3) {
                    println!("  warning: {w}");
                }
            }
            Err(e) => {
                errors.push(format!("{geom_vp}: {e}"));
                println!("level.geom: ERROR {e}");
            }
        }
    }

    // level (shaders, visuals, sectors, portals, lights, glows)
    let level_vp = format!("{dir}/level");
    if root.exists(&level_vp) {
        match root.read(&level_vp).map_err(|e| e.to_string()).and_then(|d| {
            let size = d.len();
            LevelFile::parse(&d).map(|l| (l, size)).map_err(|e| e.to_string())
        }) {
            Ok((lf, size)) => {
                let mut by_type: BTreeMap<&'static str, usize> = BTreeMap::new();
                for v in &lf.visuals {
                    *by_type.entry(mt_type_name(v.vtype)).or_insert(0) += 1;
                }
                println!(
                    "level ({} bytes): chunks=[{}] header={:?} shaders={} visuals={} (verts={} indices={}) sectors={} portals_bytes={:?} lights_bytes={:?} glows_bytes={:?}",
                    size,
                    lf.chunks
                        .iter()
                        .map(|c| format!("{}={}", c.id, c.size))
                        .collect::<Vec<_>>()
                        .join(" "),
                    lf.header,
                    lf.shader_count,
                    lf.visuals.len(),
                    lf.total_vertices(),
                    lf.total_indices(),
                    lf.sectors.len(),
                    lf.portals_len,
                    lf.light_dynamic_len,
                    lf.glows_len
                );
                let types: Vec<String> = by_type.iter().map(|(k, v)| format!("{k}={v}")).collect();
                println!("  visuals by type: {}", types.join(", "));
                let with_container = lf.visuals.iter().filter(|v| v.container.is_some()).count();
                let max_v = lf.visuals.iter().map(|v| v.vertex_count).max().unwrap_or(0);
                let max_i = lf.visuals.iter().map(|v| v.index_count).max().unwrap_or(0);
                println!(
                    "  visuals with GCONTAINER: {} / {}; max verts/visual={} max indices/visual={}",
                    with_container,
                    lf.visuals.len(),
                    max_v,
                    max_i
                );
                for v in lf.visuals.iter().take(samples.min(3)) {
                    if let Some(c) = v.container {
                        println!(
                            "  visual sample: {} shader={} vb_id={} vbase={} vcount={} ib_id={} ibase={} icount={} swi={} tex={:?}",
                            v.type_name(),
                            v.shader_id,
                            c.vertex.id,
                            c.vertex.base,
                            c.vertex.count,
                            c.index.id,
                            c.index.base,
                            c.index.count,
                            v.swi_count,
                            v.ogf.texture_names()
                        );
                    }
                }
                if let Some(s0) = lf.sectors.first() {
                    println!(
                        "  sector[0]: root_visual={} portals={}",
                        s0.root_id,
                        s0.portal_ids.len()
                    );
                }
                for w in lf.warnings.iter().take(3) {
                    println!("  warning: {w}");
                }
            }
            Err(e) => {
                errors.push(format!("{level_vp}: {e}"));
                println!("level: ERROR {e}");
            }
        }
    }

    // level.geomx (alternate geometry: report container only)
    let geomx_vp = format!("{dir}/level.geomx");
    if root.exists(&geomx_vp) {
        match root.read(&geomx_vp) {
            Ok(d) => match gwe_assets_xray::chunk::read_chunks_lenient(&d) {
                (chunks, tail) => println!(
                    "level.geomx ({} bytes): chunks=[{}]{}",
                    d.len(),
                    chunks
                        .iter()
                        .map(|c| format!("{}={}", c.id, c.size))
                        .collect::<Vec<_>>()
                        .join(" "),
                    tail.map(|e| format!(" tail_error={e}")).unwrap_or_default()
                ),
            },
            Err(e) => errors.push(format!("{geomx_vp}: {e}")),
        }
    }

    // level.cform
    let cform_vp = format!("{dir}/level.cform");
    if root.exists(&cform_vp) {
        match root.read(&cform_vp).map_err(|e| e.to_string()).and_then(|d| {
            let size = d.len();
            CformMesh::parse(&d).map(|c| (c, size)).map_err(|e| e.to_string())
        }) {
            Ok((c, size)) => {
                println!(
                    "level.cform ({} bytes): version={} verts={} faces={} aabb=[{:.2}, {:.2}, {:.2}]..[{:.2}, {:.2}, {:.2}] trailing={}",
                    size,
                    c.version,
                    c.declared_verts,
                    c.declared_faces,
                    c.aabb[0],
                    c.aabb[1],
                    c.aabb[2],
                    c.aabb[3],
                    c.aabb[4],
                    c.aabb[5],
                    c.trailing_bytes
                );
                if let (Some(v), Some(f)) = (c.vertices.first(), c.faces.first()) {
                    println!(
                        "  vertex[0]=({:.3}, {:.3}, {:.3}) face[0]=({},{},{}) material={} sector={}",
                        v[0], v[1], v[2], f.v[0], f.v[1], f.v[2], f.material, f.sector
                    );
                }
            }
            Err(e) => {
                errors.push(format!("{cform_vp}: {e}"));
                println!("level.cform: ERROR {e}");
            }
        }
    }

    // level.ai
    let ai_vp = format!("{dir}/level.ai");
    if root.exists(&ai_vp) {
        match read_prefix(root, &ai_vp, 64).map(|p| LevelAiHeader::parse(&p)) {
            Some(Ok(h)) => println!(
                "level.ai: version={} nodes={} cell={:.3} cell_y={:.3} aabb=[{:.1}, {:.1}, {:.1}]..[{:.1}, {:.1}, {:.1}]",
                h.version,
                h.vertex_count,
                h.cell_size,
                h.cell_size_y,
                h.aabb[0],
                h.aabb[1],
                h.aabb[2],
                h.aabb[3],
                h.aabb[4],
                h.aabb[5]
            ),
            Some(Err(e)) => {
                errors.push(format!("{ai_vp}: {e}"));
                println!("level.ai: ERROR {e}");
            }
            None => {}
        }
    }

    // level.game
    let game_vp = format!("{dir}/level.game");
    if root.exists(&game_vp) {
        match root.read(&game_vp).map_err(|e| e.to_string()).and_then(|d| {
            let size = d.len();
            LevelGame::parse(&d).map(|g| (g, size)).map_err(|e| e.to_string())
        }) {
            Ok((g, size)) => {
                let names: Vec<&str> = g.patrol_paths.iter().take(3).map(|s| s.as_str()).collect();
                println!(
                    "level.game ({} bytes): chunks=[{}] patrol_paths={} (e.g. {:?}) rpoints_bytes={:?}",
                    size,
                    g.chunks
                        .iter()
                        .map(|c| format!("0x{:X}={}", c.id, c.size))
                        .collect::<Vec<_>>()
                        .join(" "),
                    g.patrol_paths.len(),
                    names,
                    g.rpoints_len
                );
            }
            Err(e) => {
                errors.push(format!("{game_vp}: {e}"));
                println!("level.game: ERROR {e}");
            }
        }
    }

    // level.spawn
    let spawn_vp = format!("{dir}/level.spawn");
    if root.exists(&spawn_vp) {
        match root.read(&spawn_vp).map_err(|e| e.to_string()).and_then(|d| {
            let size = d.len();
            SpawnSummary::parse(&d).map(|s| (s, size)).map_err(|e| e.to_string())
        }) {
            Ok((s, size)) => println!(
                "level.spawn ({} bytes): entities={} payload={} first_entity={:?} preview=\"{}\"",
                size, s.entity_count, s.payload_bytes, s.first_entity_size, s.first_entity_preview
            ),
            Err(e) => {
                errors.push(format!("{spawn_vp}: {e}"));
                println!("level.spawn: ERROR {e}");
            }
        }
    }

    // spawns/all.spawn (streamed prefix only: file can be 100+ MB)
    let all_vp = "spawns/all.spawn";
    if root.exists(all_vp) {
        match root.find(all_vp) {
            Ok(p) => match std::fs::metadata(&p) {
                Ok(meta) => {
                    let prefix = read_prefix(root, all_vp, 256 * 1024).unwrap_or_default();
                    let hdr = AllSpawnHeader::parse_prefix(&prefix);
                    let (all_chunks, _) = gwe_assets_xray::chunk::read_chunks_lenient(&prefix);
                    let first: Vec<String> = all_chunks
                        .iter()
                        .take(4)
                        .map(|c| format!("{}={}", c.id, c.size))
                        .collect();
                    println!(
                        "spawns/all.spawn ({} bytes): header version={:?} objects={:?} levels={:?}; leading chunks=[{}] (streamed, prefix {} bytes)",
                        meta.len(),
                        hdr.version,
                        hdr.object_count,
                        hdr.level_count,
                        first.join(" "),
                        prefix.len()
                    );
                }
                Err(e) => errors.push(format!("{all_vp}: {e}")),
            },
            Err(e) => errors.push(format!("{all_vp}: {e}")),
        }
    }
}

// ---------------------------------------------------------------------------
// OGF
// ---------------------------------------------------------------------------

fn dump_ogf(root: &AssetRoot, samples: usize, errors: &mut Errors) {
    println!();
    println!("=== OGF ===");
    let files = collect_files(root, "meshes", ".ogf");
    if files.is_empty() {
        println!("no .ogf files under meshes/");
        return;
    }
    let start = Instant::now();
    let mut ok = 0usize;
    let mut failed = 0usize;
    let mut total_verts = 0u64;
    let mut total_indices = 0u64;
    let mut by_type: BTreeMap<u8, usize> = BTreeMap::new();
    let mut by_version: BTreeMap<u8, usize> = BTreeMap::new();
    let mut chunk_hist: BTreeMap<u32, usize> = BTreeMap::new();
    let mut total_bones = 0usize;
    let mut max_bones = 0usize;
    let mut with_motion_refs = 0usize;
    let mut with_embedded_motions = 0usize;
    let mut with_unknown = 0usize;
    let mut warning_count = 0usize;
    let mut parsed: Vec<(String, OgfFile)> = Vec::new();

    for vp in &files {
        match root.read(vp).map_err(|e| e.to_string()).and_then(|d| OgfFile::parse(&d).map_err(|e| e.to_string())) {
            Ok(ogf) => {
                ok += 1;
                *by_type.entry(ogf.header.vtype).or_insert(0) += 1;
                *by_version.entry(ogf.header.format_version).or_insert(0) += 1;
                for c in &ogf.chunks {
                    *chunk_hist.entry(c.id).or_insert(0) += 1;
                }
                total_verts += ogf.total_vertex_count();
                total_indices += ogf.total_index_count();
                let bones = ogf.bone_count();
                total_bones += bones;
                max_bones = max_bones.max(bones);
                if !ogf.motion_refs.is_empty() {
                    with_motion_refs += 1;
                }
                if ogf.motions.is_some() {
                    with_embedded_motions += 1;
                }
                if !ogf.unknown_chunks.is_empty() {
                    with_unknown += 1;
                }
                warning_count += ogf.warnings.len();
                parsed.push((vp.clone(), ogf));
            }
            Err(e) => {
                failed += 1;
                if failed <= 5 {
                    errors.push(format!("{vp}: {e}"));
                }
            }
        }
    }
    println!(
        "meshes/**/*.ogf: files={} parsed={} failed={} in {:.2}s",
        files.len(),
        ok,
        failed,
        start.elapsed().as_secs_f64()
    );
    println!(
        "  versions: {}",
        by_version
            .iter()
            .map(|(k, v)| format!("v{k}={v}"))
            .collect::<Vec<_>>()
            .join(", ")
    );
    println!(
        "  types: {}",
        by_type
            .iter()
            .map(|(k, v)| format!("{}={v}", mt_type_name(*k)))
            .collect::<Vec<_>>()
            .join(", ")
    );
    println!(
        "  vertices={} indices={} bones_total={} bones_max={} with_motion_refs={} with_embedded_motions={} with_unknown_chunks={} warnings={}",
        total_verts, total_indices, total_bones, max_bones, with_motion_refs, with_embedded_motions, with_unknown, warning_count
    );
    println!(
        "  top-level chunk histogram: {}",
        chunk_hist
            .iter()
            .map(|(k, v)| format!("{k}:{v}"))
            .collect::<Vec<_>>()
            .join(" ")
    );

    println!("  samples ({}):", samples);
    for vp in spread(&files, samples) {
        if let Some((_, ogf)) = parsed.iter().find(|(p, _)| p == vp) {
            let chunk_ids: Vec<String> = ogf.chunks.iter().map(|c| c.id.to_string()).collect();
            println!(
                "  - {vp}: v{} {} shader_id={} bbox=[{:.2},{:.2},{:.2}]..[{:.2},{:.2},{:.2}]",
                ogf.header.format_version,
                ogf.header.type_name(),
                ogf.header.shader_id,
                ogf.header.bbox_min[0],
                ogf.header.bbox_min[1],
                ogf.header.bbox_min[2],
                ogf.header.bbox_max[0],
                ogf.header.bbox_max[1],
                ogf.header.bbox_max[2]
            );
            println!(
                "      chunks=[{}] shader={:?} textures={:?}",
                chunk_ids.join(","),
                ogf.shader_name().unwrap_or(""),
                ogf.texture_names()
            );
            match &ogf.vertices {
                Some(v) => println!(
                    "      verts={} fmt=0x{:X} ({}) stride={} raw={}B indices={} raw={}B",
                    v.count,
                    v.format,
                    v.format_name,
                    v.stride,
                    v.raw.len(),
                    ogf.index_count(),
                    ogf.indices.as_ref().map(|i| i.raw.len()).unwrap_or(0)
                ),
                None => match &ogf.container {
                    Some(c) => println!(
                        "      GCONTAINER vb={}@{}×{} ib={}@{}×{}",
                        c.vertex.id, c.vertex.base, c.vertex.count, c.index.id, c.index.base, c.index.count
                    ),
                    None => println!("      no inline vertices / container"),
                },
            }
            if let Some(swi) = &ogf.swi {
                println!("      SWI windows={} first=(offset={}, tris={}, verts={})", swi.sw.len(),
                    swi.sw.first().map(|s| s.offset).unwrap_or(0),
                    swi.sw.first().map(|s| s.num_tris).unwrap_or(0),
                    swi.sw.first().map(|s| s.num_verts).unwrap_or(0));
            }
            if let Some(desc) = &ogf.desc {
                println!("      desc: source={:?} build={:?} create={:?}", desc.source_file, desc.build_name, desc.create_name);
            }
            if !ogf.bones.is_empty() {
                let names: Vec<&str> = ogf.bones.iter().take(5).map(|b| b.name.as_str()).collect();
                println!(
                    "      bones={} root={:?} first={:?}{}",
                    ogf.bones.len(),
                    ogf.bones.iter().find(|b| b.parent.is_empty()).map(|b| b.name.as_str()),
                    names,
                    if ogf.bones.len() > 5 { " ..." } else { "" }
                );
            }
            if !ogf.motion_refs.is_empty() {
                println!("      motion_refs={:?}", ogf.motion_refs);
            }
            if let Some(lod) = &ogf.lod {
                println!("      lod={lod:?}");
            }
            if let Some(sp) = &ogf.smparams {
                println!(
                    "      smparams: version={} parts={} motion_defs={} slots={}",
                    sp.version, sp.parts.len(), sp.motion_defs.len(), sp.slot_count
                );
            }
            if let Some(m) = &ogf.motions {
                println!("      embedded motions: count={} chunks={}", m.count, m.motions.len());
            }
            if !ogf.children.is_empty() {
                let kids: Vec<String> = ogf.children
                    .iter()
                    .take(4)
                    .map(|c| format!("{}[{}v/{}i,{}bones]", mt_type_name(c.header.vtype), c.vertex_count(), c.index_count(), c.bone_count()))
                    .collect();
                println!("      children={} ({})", ogf.children.len(), kids.join(", "));
            }
            if !ogf.unknown_chunks.is_empty() {
                println!("      unknown_chunks={:?}", ogf.unknown_chunks);
            }
            if !ogf.warnings.is_empty() {
                println!("      warnings={:?}", ogf.warnings);
            }
        }
    }
}

// ---------------------------------------------------------------------------
// OMF
// ---------------------------------------------------------------------------

fn dump_omf(root: &AssetRoot, samples: usize, errors: &mut Errors) {
    println!();
    println!("=== OMF ===");
    let files = collect_files(root, "meshes", ".omf");
    println!("meshes/**/*.omf: files={}", files.len());
    if files.is_empty() {
        println!("  (no .omf in this root; OMF reader is covered by unit tests with synthetic S_SMPARAMS/S_MOTIONS)");
        return;
    }
    let mut ok = 0usize;
    let mut failed = 0usize;
    let mut total_defs = 0usize;
    let mut total_chunks = 0usize;
    for vp in &files {
        match root.read(vp).map_err(|e| e.to_string()).and_then(|d| OmfFile::parse(&d).map_err(|e| e.to_string())) {
            Ok(omf) => {
                ok += 1;
                total_defs += omf.motion_def_count();
                total_chunks += omf.motion_chunk_count();
            }
            Err(e) => {
                failed += 1;
                if failed <= 5 {
                    errors.push(format!("{vp}: {e}"));
                }
            }
        }
    }
    println!(
        "  parsed={ok} failed={failed} motion_defs={total_defs} motion_chunks={total_chunks}"
    );
    for vp in spread(&files, samples) {
        match root.read(vp).map_err(|e| e.to_string()).and_then(|d| OmfFile::parse(&d).map_err(|e| e.to_string())) {
            Ok(omf) => {
                let bones: usize = omf
                    .smparams
                    .as_ref()
                    .map(|p| p.parts.iter().map(|pt| pt.bones.len()).sum())
                    .unwrap_or(0);
                println!(
                    "  - {vp}: chunks={:?} parts={} bones={} motion_defs={} motion_chunks={}",
                    omf.chunks,
                    omf.smparams.as_ref().map(|p| p.parts.len()).unwrap_or(0),
                    bones,
                    omf.motion_def_count(),
                    omf.motion_chunk_count()
                );
                if let Some(ms) = &omf.motions {
                    for m in ms.motions.iter().take(3) {
                        println!(
                            "      motion '{}' keys={} ({:.2}s) channels={} walk_error={:?}",
                            m.name,
                            m.key_len,
                            m.duration_sec,
                            m.channels.len(),
                            m.walk_error
                        );
                    }
                }
            }
            Err(e) => errors.push(format!("{vp}: {e}")),
        }
    }
}

// ---------------------------------------------------------------------------
// DDS
// ---------------------------------------------------------------------------

fn dump_dds(root: &AssetRoot, level: &str, samples: usize, errors: &mut Errors) {
    println!();
    println!("=== DDS ===");
    let mut files = collect_files(root, "textures", ".dds");
    for extra in [format!("levels/{level}"), format!("meshes")] {
        files.extend(collect_files(root, &extra, ".dds"));
    }
    files.sort();
    files.dedup();
    if files.is_empty() {
        println!("no .dds files found");
        return;
    }
    let start = Instant::now();
    let mut formats: BTreeMap<String, usize> = BTreeMap::new();
    let mut classes: BTreeMap<String, usize> = BTreeMap::new();
    let mut dims: BTreeMap<(u32, u32), usize> = BTreeMap::new();
    let mut total_bytes = 0u128;
    let mut mip_count_gt1 = 0usize;
    let mut failed = 0usize;
    let mut header_ok = 0usize;
    let mut dxgi_formats: BTreeMap<u32, usize> = BTreeMap::new();

    for vp in &files {
        if let Ok(p) = root.find(vp) {
            if let Ok(meta) = std::fs::metadata(&p) {
                total_bytes += meta.len() as u128;
            }
        }
        let Some(prefix) = read_prefix(root, vp, 148) else {
            failed += 1;
            continue;
        };
        match DdsFile::parse_header(&prefix) {
            Ok(dds) => {
                header_ok += 1;
                *formats.entry(dds.format_desc.clone()).or_insert(0) += 1;
                *classes.entry(dds.format.name().to_owned()).or_insert(0) += 1;
                *dims.entry((dds.width(), dds.height())).or_insert(0) += 1;
                if dds.header.mipmap_count > 1 {
                    mip_count_gt1 += 1;
                }
                if let Some(dxgi) = dds.dxgi_format {
                    *dxgi_formats.entry(dxgi).or_insert(0) += 1;
                }
            }
            Err(e) => {
                failed += 1;
                if failed <= 5 {
                    errors.push(format!("{vp}: {e}"));
                }
            }
        }
    }
    println!(
        "*.dds: files={} header_ok={} failed={} bytes={} mip>1={} in {:.2}s",
        files.len(),
        header_ok,
        failed,
        total_bytes,
        mip_count_gt1,
        start.elapsed().as_secs_f64()
    );
    println!("  format classes: {}", classes.iter().map(|(k, v)| format!("{k}={v}")).collect::<Vec<_>>().join(", "));
    println!("  header formats:");
    for (k, v) in formats.iter().take(14) {
        println!("    {v:6} x {k}");
    }
    if !dxgi_formats.is_empty() {
        println!(
            "  DX10 dxgi formats: {}",
            dxgi_formats
                .iter()
                .map(|(k, v)| format!("{}({})×{v}", k, gwe_assets_xray::dds::dxgi_format_name(*k)))
                .collect::<Vec<_>>()
                .join(", ")
        );
    }
    let mut dims_vec: Vec<_> = dims.into_iter().collect();
    dims_vec.sort_by(|a, b| b.1.cmp(&a.1));
    println!(
        "  top dimensions: {}",
        dims_vec
            .iter()
            .take(6)
            .map(|((w, h), c)| format!("{w}x{h}×{c}"))
            .collect::<Vec<_>>()
            .join(", ")
    );

    println!("  full decode samples ({}):", samples);
    let mut decoded = 0usize;
    let mut decode_failed = 0usize;
    for vp in spread(&files, samples) {
        match root.read(vp).map_err(|e| e.to_string()).and_then(|d| DdsFile::parse(&d).map_err(|e| e.to_string())) {
            Ok(dds) => {
                match &dds.rgba8 {
                    Some(rgba) => {
                        decoded += 1;
                        let px = &rgba[0..4.min(rgba.len())];
                        println!(
                            "  - {vp}: {}x{} mips={} {} rgba8={}B first_px={:?}",
                            dds.width(),
                            dds.height(),
                            dds.header.mipmap_count,
                            dds.format_desc,
                            rgba.len(),
                            px
                        );
                    }
                    None => {
                        decode_failed += 1;
                        println!(
                            "  - {vp}: {}x{} {} -> NOT decoded ({})",
                            dds.width(),
                            dds.height(),
                            dds.format_desc,
                            dds.decode_note.as_deref().unwrap_or("unsupported format")
                        );
                    }
                }
            }
            Err(e) => {
                decode_failed += 1;
                errors.push(format!("{vp}: {e}"));
            }
        }
    }
    println!("  decode: ok={decoded} failed/unavailable={decode_failed}");
}

// ---------------------------------------------------------------------------
// THM
// ---------------------------------------------------------------------------

fn dump_thm(root: &AssetRoot, samples: usize, errors: &mut Errors) {
    println!();
    println!("=== THM ===");
    let files = collect_files(root, "textures", ".thm");
    if files.is_empty() {
        println!("no .thm files found under textures/");
        return;
    }
    let start = Instant::now();
    let mut ok = 0usize;
    let mut failed = 0usize;
    let mut versions: BTreeMap<u16, usize> = BTreeMap::new();
    let mut types: BTreeMap<&'static str, usize> = BTreeMap::new();
    let mut fmts: BTreeMap<&'static str, usize> = BTreeMap::new();
    let mut has_alpha = 0usize;
    let mut with_bump = 0usize;
    let mut with_detail = 0usize;
    let mut parsed: Vec<(String, ThmFile)> = Vec::new();

    for vp in &files {
        match root.read(vp).map_err(|e| e.to_string()).and_then(|d| ThmFile::parse(&d).map_err(|e| e.to_string())) {
            Ok(t) => {
                ok += 1;
                *versions.entry(t.version.unwrap_or(0)).or_insert(0) += 1;
                *types
                    .entry(thm::type_name(t.tex_type.unwrap_or(thm::texture_type::TT_IMAGE)))
                    .or_insert(0) += 1;
                *fmts.entry(thm::format_name(t.fmt)).or_insert(0) += 1;
                if t.has_alpha() {
                    has_alpha += 1;
                }
                if t.bump_name.as_deref().map(|s| !s.is_empty()).unwrap_or(false) {
                    with_bump += 1;
                }
                if t.detail_name.as_deref().map(|s| !s.is_empty()).unwrap_or(false) {
                    with_detail += 1;
                }
                parsed.push((vp.clone(), t));
            }
            Err(e) => {
                failed += 1;
                if failed <= 5 {
                    errors.push(format!("{vp}: {e}"));
                }
            }
        }
    }
    println!(
        "textures/**/*.thm: files={} parsed={} failed={} in {:.2}s",
        files.len(),
        ok,
        failed,
        start.elapsed().as_secs_f64()
    );
    println!(
        "  versions: {}",
        versions.iter().map(|(k, v)| format!("{k}={v}")).collect::<Vec<_>>().join(", ")
    );
    println!(
        "  types: {}",
        types.iter().map(|(k, v)| format!("{k}={v}")).collect::<Vec<_>>().join(", ")
    );
    println!(
        "  formats: {}",
        fmts.iter().map(|(k, v)| format!("{k}={v}")).collect::<Vec<_>>().join(", ")
    );
    println!("  has_alpha={has_alpha} with_bump={with_bump} with_detail={with_detail}");

    println!("  samples ({}):", samples);
    for vp in spread(&files, samples) {
        if let Some((_, t)) = parsed.iter().find(|(p, _)| p == vp) {
            println!(
                "  - {vp}: ver={:?} {}x{} fmt={}({}) type={}({}) flags=0x{:08X} alpha={} bump={:?} detail={:?}",
                t.version,
                t.width,
                t.height,
                t.fmt,
                thm::format_name(t.fmt),
                t.tex_type.unwrap_or(0),
                thm::type_name(t.tex_type.unwrap_or(0)),
                t.flags,
                t.has_alpha(),
                t.bump_name.as_deref(),
                t.detail_name.as_deref()
            );
        }
    }
}

// ---------------------------------------------------------------------------
// Materials (shader table, material groups, texture resolution, lightmaps)
// ---------------------------------------------------------------------------

fn pct(part: usize, total: usize) -> f64 {
    if total == 0 {
        100.0
    } else {
        part as f64 * 100.0 / total as f64
    }
}

fn non_empty(s: &str) -> &str {
    if s.is_empty() {
        "?"
    } else {
        s
    }
}

fn tex_desc(f: &LevelTextureFile) -> String {
    match &f.dds {
        Some(d) => format!(
            "{} ({} B, {}x{} {})",
            f.name, f.bytes, d.width, d.height, d.format_desc
        ),
        None => format!("{} ({} B)", f.name, f.bytes),
    }
}

fn print_material(m: &ResolvedMaterial, shader: Option<&str>) {
    let dds = match &m.dds {
        Some(d) => format!(
            "{}x{} {} ({} B, mips={})",
            d.width, d.height, d.format_desc, d.file_bytes, d.mipmaps
        ),
        None if m.exists => "unreadable header".to_owned(),
        None => "missing".to_owned(),
    };
    let thm = match &m.thm {
        Some(t) => format!(
            "type={} fmt={} {}x{} alpha={} bump={} ({:?}) detail={} normal={}",
            t.type_name,
            t.format_name,
            t.width,
            t.height,
            t.has_alpha,
            t.bump_name.as_deref().filter(|s| !s.is_empty()).unwrap_or("-"),
            t.bump_mode,
            t.detail_name.as_deref().filter(|s| !s.is_empty()).unwrap_or("-"),
            t.ext_normal_map_name.as_deref().filter(|s| !s.is_empty()).unwrap_or("-"),
        ),
        None if m.has_thm() => "unparsable".to_owned(),
        None => "none".to_owned(),
    };
    println!(
        "  - {} [shader={}]: DDS={} {{{}}} THM={} {{{}}}",
        m.name,
        shader.unwrap_or("-"),
        m.texture_path.as_deref().unwrap_or("-"),
        dds,
        m.thm_path.as_deref().unwrap_or("-"),
        thm
    );
}

fn dump_materials(root: &AssetRoot, level: &str, samples: usize, errors: &mut Errors) {
    println!();
    println!("=== Materials ===");
    let level_vp = format!("levels/{level}/level");
    if !root.exists(&level_vp) {
        println!("level '{level}': not found (materials skipped)");
        return;
    }
    let lf = match root
        .read(&level_vp)
        .map_err(|e| e.to_string())
        .and_then(|d| LevelFile::parse(&d).map_err(|e| e.to_string()))
    {
        Ok(l) => l,
        Err(e) => {
            errors.push(format!("{level_vp}: {e}"));
            println!("level: ERROR {e}");
            return;
        }
    };

    // --- shader table ---
    let valid = lf.valid_shader_count();
    let mut shader_names: BTreeMap<String, usize> = BTreeMap::new();
    let mut base_textures: BTreeSet<String> = BTreeSet::new();
    let mut lmap_names: BTreeSet<String> = BTreeSet::new();
    let mut without_texture = 0usize;
    let mut texture_shader: BTreeMap<String, String> = BTreeMap::new();
    for s in &lf.shader_entries {
        if s.is_empty() {
            continue;
        }
        *shader_names.entry(s.name.clone()).or_insert(0) += 1;
        if s.texture.is_empty() || is_lightmap_name(&s.texture) {
            without_texture += 1;
        }
        for t in &s.textures {
            let key = t.to_ascii_lowercase();
            if is_lightmap_name(t) {
                lmap_names.insert(key);
            } else {
                base_textures.insert(key.clone());
                texture_shader.entry(key).or_insert_with(|| s.name.clone());
            }
        }
    }
    let mut top_names: Vec<(&String, &usize)> = shader_names.iter().collect();
    top_names.sort_by(|a, b| b.1.cmp(a.1).then(a.0.cmp(b.0)));
    println!(
        "shader table: declared={} entries={} non_empty={} unique_shader_names={} unique_textures={} unique_lmap_refs={} without_texture={}",
        lf.shader_count,
        lf.shader_entries.len(),
        valid,
        shader_names.len(),
        base_textures.len(),
        lmap_names.len(),
        without_texture
    );
    println!(
        "  top shader names: {}",
        top_names
            .iter()
            .take(6)
            .map(|(k, v)| format!("{}={}", non_empty(k), v))
            .collect::<Vec<_>>()
            .join(", ")
    );

    // --- material groups ---
    let groups = lf.material_groups();
    let with_shader = groups.iter().filter(|g| g.has_shader()).count();
    let unknown = groups.iter().filter(|g| !g.has_shader()).count();
    let unknown_vis: usize = groups
        .iter()
        .filter(|g| !g.has_shader())
        .map(|g| g.visuals.len())
        .sum();
    let unknown_idx: u64 = groups
        .iter()
        .filter(|g| !g.has_shader())
        .map(|g| g.index_count)
        .sum();
    let unknown_ids: Vec<String> = groups
        .iter()
        .filter(|g| !g.has_shader())
        .map(|g| g.shader_id.to_string())
        .collect();
    let covered: usize = groups.iter().map(|g| g.visuals.len()).sum();
    let total_idx: u64 = groups.iter().map(|g| g.index_count).sum();
    let total_vtx: u64 = groups.iter().map(|g| g.vertex_count).sum();
    println!(
        "material groups: total={} with_shader={} unknown_groups={} (visuals={} indices={} ids=[{}]) visuals_covered={}/{} indices={} vertices={}",
        groups.len(),
        with_shader,
        unknown,
        unknown_vis,
        unknown_idx,
        unknown_ids.join(","),
        covered,
        lf.visuals.len(),
        total_idx,
        total_vtx
    );
    println!("  top material groups by indices:");
    for g in groups.iter().take(5) {
        println!(
            "  - shader_id={} shader={} tex={} visuals={} indices={} vertices={} tris={} ranges={}",
            g.shader_id,
            non_empty(&g.shader_name),
            non_empty(&g.texture),
            g.visuals.len(),
            g.index_count,
            g.vertex_count,
            g.triangle_count(),
            g.ranges.len()
        );
    }

    // --- resolve shader textures in the asset root ---
    let resolver = MaterialResolver::new(root);
    let resolved = resolver.resolve_base_textures(&lf, level);
    let dds_found = resolved.iter().filter(|m| m.exists).count();
    let dds_parsed = resolved.iter().filter(|m| m.dds.is_some()).count();
    let thm_found = resolved.iter().filter(|m| m.has_thm()).count();
    let thm_parsed = resolved.iter().filter(|m| m.thm.is_some()).count();
    let missing: Vec<&ResolvedMaterial> = resolved.iter().filter(|m| !m.exists).collect();
    println!(
        "resolve textures in root: unique={} dds_found={} ({:.1}%) dds_header_ok={} thm_found={} ({:.1}%) thm_parsed={} missing_dds={}",
        resolved.len(),
        dds_found,
        pct(dds_found, resolved.len()),
        dds_parsed,
        thm_found,
        pct(thm_found, resolved.len()),
        thm_parsed,
        missing.len()
    );
    if !missing.is_empty() {
        println!(
            "  missing sample: {}",
            missing
                .iter()
                .take(6)
                .map(|m| m.name.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        );
    }
    let mut lmap_resolved = 0usize;
    let mut lmap_missing: Vec<&str> = Vec::new();
    for name in &lmap_names {
        if resolver.resolve(name, level).exists {
            lmap_resolved += 1;
        } else {
            lmap_missing.push(name.as_str());
        }
    }
    println!(
        "resolve lmap refs: unique={} found={} missing={}",
        lmap_names.len(),
        lmap_resolved,
        lmap_missing.len()
    );

    // --- level directory textures (header-only scan) ---
    match LevelTextures::scan(root, level) {
        Ok(tex) => {
            let mut fmts: BTreeMap<String, usize> = BTreeMap::new();
            let mut dims: BTreeMap<(u32, u32), usize> = BTreeMap::new();
            for f in tex.dds_files() {
                if let Some(d) = &f.dds {
                    *fmts.entry(d.format_desc.clone()).or_insert(0) += 1;
                    *dims.entry((d.width, d.height)).or_insert(0) += 1;
                }
            }
            let lmap_bytes: u64 = tex.lmaps.iter().map(|f| f.bytes).sum();
            let keys = tex.lmap_keys();
            let sectors: BTreeSet<u32> = keys.iter().filter_map(|k| k.sector).collect();
            let unkeyed = keys.iter().filter(|k| k.sector.is_none()).count();
            println!(
                "level textures (levels/{}): lmaps={} bytes={} ({:.2} MiB) sectors={} ({}..={}) unkeyed={} formats=[{}] dims=[{}]",
                tex.level,
                tex.lmaps.len(),
                lmap_bytes,
                lmap_bytes as f64 / (1024.0 * 1024.0),
                sectors.len(),
                sectors.iter().next().copied().unwrap_or(0),
                sectors.iter().next_back().copied().unwrap_or(0),
                unkeyed,
                fmts.iter().map(|(k, v)| format!("{k}×{v}")).collect::<Vec<_>>().join(", "),
                dims.iter().map(|((w, h), v)| format!("{w}x{h}×{v}")).collect::<Vec<_>>().join(", ")
            );
            if let Some(first) = tex.lmaps.first() {
                println!("  first lmap: {}", tex_desc(first));
            }
            let lods = if tex.lods.is_empty() {
                "none".to_owned()
            } else {
                tex.lods.iter().map(tex_desc).collect::<Vec<_>>().join(", ")
            };
            let lods_nm = if tex.lods_normal.is_empty() {
                "none".to_owned()
            } else {
                tex.lods_normal.iter().map(tex_desc).collect::<Vec<_>>().join(", ")
            };
            println!("  lod textures: {lods}; normal maps: {lods_nm}");
            println!(
                "  build_details={} level_stat={} other_dds={} total={} B ({:.2} MiB)",
                tex.build_details.as_ref().map(tex_desc).unwrap_or_else(|| "none".to_owned()),
                tex.level_stat.as_ref().map(tex_desc).unwrap_or_else(|| "none".to_owned()),
                tex.other_dds.len(),
                tex.total_bytes(),
                tex.total_bytes() as f64 / (1024.0 * 1024.0)
            );
            for w in tex.warnings.iter().take(5) {
                errors.push(format!("levels/{level}: {w}"));
                println!("  warning: {w}");
            }
        }
        Err(e) => {
            errors.push(format!("levels/{level}: {e}"));
            println!("level textures: ERROR {e}");
        }
    }

    // --- sample materials ---
    let want = samples.clamp(1, 5);
    println!("  sample materials ({want}):");
    let mut printed = 0usize;
    for m in resolved.iter().filter(|m| m.exists || m.has_thm()) {
        if printed >= want {
            break;
        }
        let shader = texture_shader.get(&m.name.to_ascii_lowercase()).map(|s| s.as_str());
        print_material(m, shader);
        printed += 1;
    }
    for m in resolved.iter().filter(|m| !m.exists && !m.has_thm()) {
        if printed >= want {
            break;
        }
        let shader = texture_shader.get(&m.name.to_ascii_lowercase()).map(|s| s.as_str());
        print_material(m, shader);
        printed += 1;
    }
}
