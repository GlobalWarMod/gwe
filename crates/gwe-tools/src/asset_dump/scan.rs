//! Strict asset scan (`gwe-asset-dump --strict`): walks the same readers as
//! the informational dump and records every refusal in one [`Store`].
//!
//! Differences from the informational mode (plan 81, V1):
//! * every resource is read/parsed once and its outcome is folded into the
//!   stage table, no "first five failures" cut-off;
//! * a read failure and a logical refusal (chunk tail, unknown motion walk,
//!   missing reference) land in the same accounting;
//! * a successful OMF parse with `walk_error` is an error, not `ok`;
//! * DDS bodies are not decoded here (header only) — a format the reader
//!   cannot decode is `unsupported` at `values`, and `--samples` never changes
//!   the diagnostics.

use std::collections::BTreeSet;
use std::fs::File;
use std::io::Read;

use gwe_assets::{AssetError, AssetRoot, LtxDocument};
use gwe_assets_xray::chunk::read_chunks_lenient;
use gwe_assets_xray::dds::{DdsFile, DdsFormatClass};
use gwe_assets_xray::level::{
    is_lightmap_name, AllSpawnHeader, CformMesh, LevelAiHeader, LevelFile, LevelGeom, LevelGame,
    SpawnSummary,
};
use gwe_assets_xray::materials::{LevelTextures, MaterialResolver};
use gwe_assets_xray::ogf::OgfFile;
use gwe_assets_xray::omf::OmfFile;
use gwe_assets_xray::thm::ThmFile;

use super::model::{
    normalize_resource, DiagnosticKey, Kind, Severity, Stage, Status, Store,
};

/// Prefix cap of `spawns/all.spawn` (the file can be 100+ MB).
const ALL_SPAWN_PREFIX: usize = 256 * 1024;
/// DDS header prefix (`DDS_HEADER` + magic).
const DDS_HEADER_PREFIX: usize = 148;
/// `level.ai` header prefix.
const LEVEL_AI_PREFIX: usize = 64;

fn file_size(root: &AssetRoot, vp: &str) -> u64 {
    root.find(vp)
        .ok()
        .and_then(|p| std::fs::metadata(p).ok())
        .map(|m| m.len())
        .unwrap_or(0)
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

/// Recursively collect files with the given lowercase `ext` suffix. A missing
/// directory is simply empty; any other listing failure makes the survey
/// incomplete.
fn collect(root: &AssetRoot, dir: &str, ext: &str, st: &mut Store) -> Vec<String> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_owned()];
    while let Some(d) = stack.pop() {
        match root.list_dir(&d) {
            Ok(entries) => {
                for e in entries {
                    let vp = if d.is_empty() {
                        e.clone()
                    } else {
                        format!("{d}/{e}")
                    };
                    if e.ends_with('/') {
                        stack.push(vp.trim_end_matches('/').to_owned());
                    } else if e.to_ascii_lowercase().ends_with(ext) {
                        out.push(normalize_resource(&vp));
                    }
                }
            }
            Err(AssetError::NotFound(_))
            | Err(AssetError::RootNotFound(_))
            | Err(AssetError::InvalidPath(..)) => {}
            Err(e) => {
                let dir_vp = normalize_resource(&d);
                st.mark_incomplete();
                st.diag(
                    DiagnosticKey::new(&dir_vp, Stage::Discovered, "", "survey.list_error"),
                    Severity::Error,
                    format!("cannot list directory '{dir_vp}': {e}"),
                );
            }
        }
    }
    out.sort();
    out.dedup();
    out
}

fn is_read_error(e: &AssetError) -> bool {
    matches!(
        e,
        AssetError::Io { .. }
            | AssetError::NotFound(_)
            | AssetError::RootNotFound(_)
            | AssetError::InvalidPath(..)
    )
}

/// Full strict scan of the asset root for the requested level.
pub fn scan(root: &AssetRoot, level: &str) -> Store {
    let mut st = Store::new();
    scan_configs(root, &mut st);
    scan_level(root, level, &mut st);
    scan_ogf(root, &mut st);
    scan_omf(root, &mut st);
    scan_dds(root, level, &mut st);
    scan_thm(root, &mut st);
    st.fill_unchecked();
    st
}

// ---------------------------------------------------------------------------
// configs/**/*.ltx
// ---------------------------------------------------------------------------

fn scan_configs(root: &AssetRoot, st: &mut Store) {
    let files = collect(root, "configs", ".ltx", st);
    for vp in &files {
        st.register(vp, Kind::Ltx, file_size(root, vp));
        st.pass(vp, Stage::Discovered);
        match LtxDocument::load(root, vp) {
            Ok(doc) => {
                st.pass(vp, Stage::Read);
                st.pass(vp, Stage::Parsed);
                let mut refs_failed = false;
                for inc in doc.missing_includes() {
                    refs_failed = true;
                    st.report_at(
                        vp,
                        Stage::References,
                        inc,
                        "config.missing_include",
                        Severity::Error,
                        format!("missing include '{inc}'"),
                    );
                }
                if !refs_failed {
                    st.pass(vp, Stage::References);
                }
                for w in doc.warnings() {
                    st.report_at(
                        vp,
                        Stage::Parsed,
                        "",
                        "config.ltx_warning",
                        Severity::Warning,
                        w.clone(),
                    );
                }
            }
            Err(e) => {
                if is_read_error(&e) {
                    st.report_at(
                        vp,
                        Stage::Read,
                        "",
                        "config.read_error",
                        Severity::Error,
                        e.to_string(),
                    );
                } else {
                    st.pass(vp, Stage::Read);
                    st.report_at(
                        vp,
                        Stage::Parsed,
                        "",
                        "config.parse_error",
                        Severity::Error,
                        e.to_string(),
                    );
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// levels/<level>/*
// ---------------------------------------------------------------------------

/// Level container files. `level.geomx` and `level.ai` (plus the rest) are
/// optional map formats: a missing one is `absent_profile`, not a refusal.
const LEVEL_FILES: [&str; 7] = [
    "level.geom",
    "level",
    "level.geomx",
    "level.cform",
    "level.ai",
    "level.game",
    "level.spawn",
];

fn scan_level(root: &AssetRoot, level: &str, st: &mut Store) {
    let dir = format!("levels/{level}");
    if !root.exists(&dir) {
        st.diag(
            DiagnosticKey::new(&dir, Stage::Discovered, "", "level.not_found"),
            Severity::Error,
            format!("level directory '{dir}' not found under levels/"),
        );
        return;
    }

    let mut present: BTreeSet<&'static str> = BTreeSet::new();
    for name in LEVEL_FILES {
        let vp = format!("{dir}/{name}");
        if root.exists(&vp) {
            st.register(&vp, Kind::Level, file_size(root, &vp));
            st.pass(&vp, Stage::Discovered);
            present.insert(name);
        } else {
            st.register(&vp, Kind::Level, 0);
            st.stage(&vp, Stage::Discovered, Status::AbsentProfile);
        }
    }

    // level.geom
    if present.contains("level.geom") {
        let vp = format!("{dir}/level.geom");
        match root.read(&vp) {
            Err(e) => st.report_at(&vp, Stage::Read, "", "level.read_error", Severity::Error, e.to_string()),
            Ok(d) => {
                st.pass(&vp, Stage::Read);
                match LevelGeom::parse(&d) {
                    Ok(geom) => {
                        st.pass(&vp, Stage::Parsed);
                        for w in &geom.warnings {
                            st.report_at(&vp, Stage::Parsed, "", "level.warning", Severity::Warning, w.clone());
                        }
                    }
                    Err(e) => st.report_at(
                        &vp,
                        Stage::Parsed,
                        "",
                        "level.parse_error",
                        Severity::Error,
                        e.to_string(),
                    ),
                }
            }
        }
    }

    // level.geomx (alternate geometry; container only, offset table is separate)
    if present.contains("level.geomx") {
        let vp = format!("{dir}/level.geomx");
        match root.read(&vp) {
            Err(e) => st.report_at(&vp, Stage::Read, "", "level.read_error", Severity::Error, e.to_string()),
            Ok(d) => {
                st.pass(&vp, Stage::Read);
                let (_chunks, tail) = read_chunks_lenient(&d);
                match tail {
                    Some(e) => st.report_at(
                        &vp,
                        Stage::Parsed,
                        "",
                        "level.geomx_tail_error",
                        Severity::Error,
                        e,
                    ),
                    None => st.pass(&vp, Stage::Parsed),
                }
            }
        }
    }

    // level.cform
    if present.contains("level.cform") {
        let vp = format!("{dir}/level.cform");
        match root.read(&vp) {
            Err(e) => st.report_at(&vp, Stage::Read, "", "level.read_error", Severity::Error, e.to_string()),
            Ok(d) => {
                st.pass(&vp, Stage::Read);
                match CformMesh::parse(&d) {
                    Ok(_) => st.pass(&vp, Stage::Parsed),
                    Err(e) => st.report_at(
                        &vp,
                        Stage::Parsed,
                        "",
                        "level.parse_error",
                        Severity::Error,
                        e.to_string(),
                    ),
                }
            }
        }
    }

    // level.ai (header only: the node grid is not parsed by the readers yet)
    if present.contains("level.ai") {
        let vp = format!("{dir}/level.ai");
        match read_prefix(root, &vp, LEVEL_AI_PREFIX) {
            None => st.report_at(
                &vp,
                Stage::Read,
                "",
                "level.read_error",
                Severity::Error,
                "cannot read the level.ai header prefix",
            ),
            Some(prefix) => {
                st.stage(&vp, Stage::Read, Status::Partial);
                match LevelAiHeader::parse(&prefix) {
                    Ok(_) => st.pass(&vp, Stage::Parsed),
                    Err(e) => st.report_at(
                        &vp,
                        Stage::Parsed,
                        "",
                        "level.parse_error",
                        Severity::Error,
                        e.to_string(),
                    ),
                }
            }
        }
    }

    // level.game
    if present.contains("level.game") {
        let vp = format!("{dir}/level.game");
        match root.read(&vp) {
            Err(e) => st.report_at(&vp, Stage::Read, "", "level.read_error", Severity::Error, e.to_string()),
            Ok(d) => {
                st.pass(&vp, Stage::Read);
                match LevelGame::parse(&d) {
                    Ok(g) => {
                        st.pass(&vp, Stage::Parsed);
                        for w in &g.warnings {
                            st.report_at(&vp, Stage::Parsed, "", "level.warning", Severity::Warning, w.clone());
                        }
                    }
                    Err(e) => st.report_at(
                        &vp,
                        Stage::Parsed,
                        "",
                        "level.parse_error",
                        Severity::Error,
                        e.to_string(),
                    ),
                }
            }
        }
    }

    // level.spawn
    if present.contains("level.spawn") {
        let vp = format!("{dir}/level.spawn");
        match root.read(&vp) {
            Err(e) => st.report_at(&vp, Stage::Read, "", "level.read_error", Severity::Error, e.to_string()),
            Ok(d) => {
                st.pass(&vp, Stage::Read);
                match SpawnSummary::parse(&d) {
                    Ok(s) => {
                        st.pass(&vp, Stage::Parsed);
                        for w in &s.warnings {
                            st.report_at(&vp, Stage::Parsed, "", "level.warning", Severity::Warning, w.clone());
                        }
                    }
                    Err(e) => st.report_at(
                        &vp,
                        Stage::Parsed,
                        "",
                        "level.parse_error",
                        Severity::Error,
                        e.to_string(),
                    ),
                }
            }
        }
    }

    // level (shader table, visuals, sectors) + references it pulls in
    let level_vp = format!("{dir}/level");
    let mut parsed_level: Option<LevelFile> = None;
    if present.contains("level") {
        match root.read(&level_vp) {
            Err(e) => st.report_at(
                &level_vp,
                Stage::Read,
                "",
                "level.read_error",
                Severity::Error,
                e.to_string(),
            ),
            Ok(d) => {
                st.pass(&level_vp, Stage::Read);
                match LevelFile::parse(&d) {
                    Ok(lf) => {
                        st.pass(&level_vp, Stage::Parsed);
                        for w in &lf.warnings {
                            st.report_at(
                                &level_vp,
                                Stage::Parsed,
                                "",
                                "level.warning",
                                Severity::Warning,
                                w.clone(),
                            );
                        }
                        parsed_level = Some(lf);
                    }
                    Err(e) => st.report_at(
                        &level_vp,
                        Stage::Parsed,
                        "",
                        "level.parse_error",
                        Severity::Error,
                        e.to_string(),
                    ),
                }
            }
        }
    }

    if let Some(lf) = &parsed_level {
        let resolver = MaterialResolver::new(root);
        let mut refs_failed = false;
        for m in resolver.resolve_base_textures(lf, level) {
            if !m.exists {
                refs_failed = true;
                st.report_at(
                    &level_vp,
                    Stage::References,
                    &m.name,
                    "mat.texture_missing",
                    Severity::Error,
                    format!("base texture '{}' not found for level '{level}'", m.name),
                );
            }
        }
        let mut lmap_names: BTreeSet<String> = BTreeSet::new();
        for s in &lf.shader_entries {
            if s.is_empty() {
                continue;
            }
            if !s.texture.is_empty() && is_lightmap_name(&s.texture) {
                lmap_names.insert(s.texture.clone());
            }
            for t in &s.textures {
                if is_lightmap_name(t) {
                    lmap_names.insert(t.clone());
                }
            }
        }
        for name in &lmap_names {
            if !resolver.resolve(name, level).exists {
                refs_failed = true;
                st.report_at(
                    &level_vp,
                    Stage::References,
                    name,
                    "mat.lmap_missing",
                    Severity::Error,
                    format!("lightmap reference '{name}' not found for level '{level}'"),
                );
            }
        }
        match LevelTextures::scan(root, level) {
            Ok(tex) => {
                for w in &tex.warnings {
                    st.report_at(
                        &level_vp,
                        Stage::References,
                        "",
                        "level.texture_warning",
                        Severity::Warning,
                        w.clone(),
                    );
                }
            }
            Err(e) => {
                refs_failed = true;
                st.report_at(
                    &level_vp,
                    Stage::References,
                    "",
                    "level.textures_error",
                    Severity::Error,
                    e.to_string(),
                );
            }
        }
        if !refs_failed {
            st.pass(&level_vp, Stage::References);
        }
    }

    // spawns/all.spawn (streamed prefix only, the file can be 100+ MB)
    let all_vp = "spawns/all.spawn";
    if root.exists(all_vp) {
        let size = file_size(root, all_vp);
        st.register(all_vp, Kind::Spawn, size);
        st.pass(all_vp, Stage::Discovered);
        match read_prefix(root, all_vp, ALL_SPAWN_PREFIX) {
            None => st.report_at(
                all_vp,
                Stage::Read,
                "",
                "spawn.read_error",
                Severity::Error,
                "cannot read the spawns/all.spawn prefix",
            ),
            Some(prefix) => {
                let whole = size <= ALL_SPAWN_PREFIX as u64 && prefix.len() as u64 == size;
                let _hdr = AllSpawnHeader::parse_prefix(&prefix);
                let (_chunks, tail) = read_chunks_lenient(&prefix);
                if whole {
                    st.pass(all_vp, Stage::Read);
                    match tail {
                        Some(e) => st.report_at(
                            all_vp,
                            Stage::Parsed,
                            "",
                            "spawn.parse_error",
                            Severity::Error,
                            e,
                        ),
                        None => st.pass(all_vp, Stage::Parsed),
                    }
                } else {
                    // The file is bigger than the prefix cap: both stages are
                    // limited by the cap by design, not by a refusal.
                    st.stage(all_vp, Stage::Read, Status::SkippedLimit);
                    st.stage(all_vp, Stage::Parsed, Status::SkippedLimit);
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// meshes/**/*.ogf
// ---------------------------------------------------------------------------

fn scan_ogf(root: &AssetRoot, st: &mut Store) {
    let files = collect(root, "meshes", ".ogf", st);
    for vp in &files {
        st.register(vp, Kind::Ogf, file_size(root, vp));
        st.pass(vp, Stage::Discovered);
        match root.read(vp) {
            Err(e) => st.report_at(vp, Stage::Read, "", "ogf.read_error", Severity::Error, e.to_string()),
            Ok(d) => {
                st.pass(vp, Stage::Read);
                match OgfFile::parse(&d) {
                    Ok(ogf) => {
                        st.pass(vp, Stage::Parsed);
                        for w in &ogf.warnings {
                            st.report_at(
                                vp,
                                Stage::Parsed,
                                "",
                                "ogf.parse_warning",
                                Severity::Warning,
                                w.clone(),
                            );
                        }
                        for (id, _size) in &ogf.unknown_chunks {
                            st.report_at(
                                vp,
                                Stage::Parsed,
                                &format!("chunk:0x{id:X}"),
                                "ogf.unknown_chunk",
                                Severity::Warning,
                                format!("unknown OGF chunk 0x{id:X}"),
                            );
                        }
                    }
                    Err(e) => st.report_at(
                        vp,
                        Stage::Parsed,
                        "",
                        "ogf.parse_error",
                        Severity::Error,
                        e.to_string(),
                    ),
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// meshes/**/*.omf
// ---------------------------------------------------------------------------

fn scan_omf(root: &AssetRoot, st: &mut Store) {
    let files = collect(root, "meshes", ".omf", st);
    for vp in &files {
        st.register(vp, Kind::Omf, file_size(root, vp));
        st.pass(vp, Stage::Discovered);
        match root.read(vp) {
            Err(e) => st.report_at(vp, Stage::Read, "", "omf.read_error", Severity::Error, e.to_string()),
            Ok(d) => {
                st.pass(vp, Stage::Read);
                match OmfFile::parse(&d) {
                    Ok(omf) => {
                        st.pass(vp, Stage::Parsed);
                        for w in &omf.warnings {
                            st.report_at(
                                vp,
                                Stage::Parsed,
                                "",
                                "omf.parse_warning",
                                Severity::Warning,
                                w.clone(),
                            );
                        }
                        if let Some(ms) = &omf.motions {
                            for (i, m) in ms.motions.iter().enumerate() {
                                let Some(err) = &m.walk_error else { continue };
                                let nested = if m.name.is_empty() {
                                    format!("motion[{i}]")
                                } else {
                                    format!("motion[{i}]:{}", m.name)
                                };
                                st.report_at(
                                    vp,
                                    Stage::Parsed,
                                    &nested,
                                    "omf.motion_walk_error",
                                    Severity::Error,
                                    format!(
                                        "motion '{}' was parsed with a walk error: {err}",
                                        m.name
                                    ),
                                );
                            }
                        }
                    }
                    Err(e) => st.report_at(
                        vp,
                        Stage::Parsed,
                        "",
                        "omf.parse_error",
                        Severity::Error,
                        e.to_string(),
                    ),
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// textures/**/*.dds (+ levels/<level>/**, meshes/**)
// ---------------------------------------------------------------------------

fn scan_dds(root: &AssetRoot, level: &str, st: &mut Store) {
    let mut files = collect(root, "textures", ".dds", st);
    files.extend(collect(root, &format!("levels/{level}"), ".dds", st));
    files.extend(collect(root, "meshes", ".dds", st));
    files.sort();
    files.dedup();
    for vp in &files {
        let size = file_size(root, vp);
        st.register(vp, Kind::Dds, size);
        st.pass(vp, Stage::Discovered);
        let Some(prefix) = read_prefix(root, vp, DDS_HEADER_PREFIX) else {
            st.report_at(
                vp,
                Stage::Read,
                "",
                "dds.read_error",
                Severity::Error,
                "cannot read the DDS header prefix",
            );
            continue;
        };
        st.pass(vp, Stage::Read);
        match DdsFile::parse_header(&prefix) {
            Ok(dds) => {
                st.pass(vp, Stage::Parsed);
                if dds.format == DdsFormatClass::Unsupported {
                    st.stage(vp, Stage::Values, Status::Unsupported);
                } else {
                    let chain = dds.mip_chain_for_len(size as usize);
                    if chain.truncated {
                        st.report_at(
                            vp,
                            Stage::Values,
                            "",
                            "dds.mip_chain_truncated",
                            Severity::Warning,
                            format!(
                                "declared mip chain of {} level(s) does not fit the {} byte file",
                                chain.levels, size
                            ),
                        );
                    } else {
                        st.stage(vp, Stage::Values, Status::NotChecked);
                    }
                }
            }
            Err(e) => st.report_at(
                vp,
                Stage::Parsed,
                "",
                "dds.header_error",
                Severity::Error,
                e.to_string(),
            ),
        }
    }
}

// ---------------------------------------------------------------------------
// textures/**/*.thm
// ---------------------------------------------------------------------------

fn scan_thm(root: &AssetRoot, st: &mut Store) {
    let files = collect(root, "textures", ".thm", st);
    for vp in &files {
        st.register(vp, Kind::Thm, file_size(root, vp));
        st.pass(vp, Stage::Discovered);
        match root.read(vp) {
            Err(e) => st.report_at(vp, Stage::Read, "", "thm.read_error", Severity::Error, e.to_string()),
            Ok(d) => {
                st.pass(vp, Stage::Read);
                match ThmFile::parse(&d) {
                    Ok(t) => {
                        st.pass(vp, Stage::Parsed);
                        for w in &t.warnings {
                            st.report_at(
                                vp,
                                Stage::Parsed,
                                "",
                                "thm.parse_warning",
                                Severity::Warning,
                                w.clone(),
                            );
                        }
                    }
                    Err(e) => st.report_at(
                        vp,
                        Stage::Parsed,
                        "",
                        "thm.parse_error",
                        Severity::Error,
                        e.to_string(),
                    ),
                }
            }
        }
    }
}
