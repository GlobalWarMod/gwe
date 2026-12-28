//! Optional delivery audit. Keep metadata only, never raw vertices or mip data.
//! The default strict survey remains header-only for DDS.
use super::model::{normalize_resource, Severity, Stage, Status, Store, STAGES};
use super::report::jstr;
use gwe_assets::AssetRoot;
use gwe_assets_xray::dds::DdsFile;
use gwe_assets_xray::ogf::{FSlideWindow, OgfFile};
use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, Read, Write};

#[derive(Clone, Debug, Default)]
pub(super) struct Inventory {
    pub hashes: BTreeMap<String, u64>,
    models: BTreeMap<String, Vec<Part>>,
    textures: BTreeMap<String, String>,
    level_refs: BTreeMap<String, BTreeMap<String, usize>>,
}

#[derive(Clone, Debug)]
struct Part {
    node: String,
    vertices: u32,
    indices: u32,
    stride: u32,
    shader: String,
    dds: Vec<String>,
    windows: Vec<[u32; 3]>,
}

fn window(w: &FSlideWindow, vertices: u32, indices: u32) -> Option<[u32; 3]> {
    let v = u32::from(w.num_verts);
    let tris = u32::from(w.num_tris);
    let end = w.offset.checked_add(tris * 3)?;
    (v > 0 && v <= vertices && tris > 0 && end <= indices).then_some([w.offset, v, tris])
}

fn texture_key(name: &str) -> String {
    let mut clean = normalize_resource(name).to_ascii_lowercase();
    for suffix in [".dds", ".tga", ".thm"] {
        if clean.ends_with(suffix) {
            clean.truncate(clean.len() - suffix.len());
            break;
        }
    }
    format!(
        "textures/{}.dds",
        clean.strip_prefix("textures/").unwrap_or(&clean)
    )
}

fn collect_parts(model: &OgfFile, path: &str, node: &str, st: &mut Store, parts: &mut Vec<Part>) {
    let vertices = model.vertex_count();
    let indices = model.index_count();
    if vertices != 0 || indices != 0 || model.texture.is_some() {
        let mut part = Part {
            node: node.to_owned(),
            vertices,
            indices,
            stride: model.vertices.as_ref().map_or(0, |v| v.stride),
            shader: model.shader_name().unwrap_or_default().to_owned(),
            dds: model
                .texture_names()
                .iter()
                .map(|n| texture_key(n))
                .collect(),
            windows: Vec::new(),
        };
        if let Some(swi) = &model.swi {
            for (i, w) in swi.sw.iter().enumerate() {
                if let Some(active) = window(w, vertices, indices) {
                    part.windows.push(active);
                } else {
                    st.report_at(
                        path,
                        Stage::Values,
                        &format!("{node}/{i}"),
                        "ogf.invalid_window",
                        Severity::Error,
                        format!(
                            "window {:?} exceeds {vertices} vertices or {indices} indices",
                            w
                        ),
                    );
                }
            }
        }
        parts.push(part);
    }
    for (i, child) in model.children.iter().enumerate() {
        collect_parts(child, path, &format!("{node}/{i}"), st, parts);
    }
}

pub(super) fn model(st: &mut Store, path: &str, ogf: &OgfFile) {
    if st.inventory.is_none() {
        return;
    }
    let mut parts = Vec::new();
    collect_parts(ogf, path, "root", st, &mut parts);
    st.inventory
        .as_mut()
        .unwrap()
        .models
        .insert(path.to_owned(), parts);
}

impl Inventory {
    pub fn texture(&mut self, path: &str, dds: &DdsFile, bytes: u64) {
        let chain = dds.mip_chain_for_len(bytes as usize);
        // File bytes and first-surface mip bytes differ for arrays, cubes and headers.
        self.textures.insert(path.to_owned(), format!(
            r#"{{"width":{},"height":{},"format":{},"mips":{},"surface_mip_bytes":{},"truncated":{}}}"#,
            dds.width(), dds.height(), jstr(dds.format.name()), chain.levels, chain.total_bytes, chain.truncated
        ));
    }

    pub fn reference(&mut self, path: &str, level: &str) {
        let levels = self
            .level_refs
            .entry(normalize_resource(path).to_ascii_lowercase())
            .or_default();
        *levels.entry(level.to_owned()).or_default() += 1;
    }

    pub fn finish(&mut self, root: &AssetRoot, st: &mut Store) {
        let mut keys = BTreeMap::<String, String>::new();
        let mut buffer = vec![0; 128 * 1024];
        let files = st
            .resources()
            .filter(|f| f.status(Stage::Discovered) != Some(Status::AbsentProfile))
            .map(|f| (f.path.clone(), f.bytes))
            .collect::<Vec<_>>();
        for (path, len) in files {
            if let Some(first) = keys.insert(path.to_ascii_lowercase(), path.clone()) {
                st.report_at(
                    &path,
                    Stage::Discovered,
                    "",
                    "delivery.case_collision",
                    Severity::Error,
                    format!("also matches '{first}' after path normalization"),
                );
            }
            if self.hashes.contains_key(&path) {
                continue;
            }
            match digest(root, &path, len, &mut buffer) {
                Ok(hash) => {
                    self.hashes.insert(path, hash);
                }
                Err(reason) => {
                    st.mark_incomplete();
                    st.report_at(
                        &path,
                        Stage::Read,
                        "",
                        "delivery.checksum",
                        Severity::Error,
                        reason,
                    );
                }
            }
        }
        for (path, parts) in &self.models {
            for part in parts {
                for key in &part.dds {
                    if !keys.contains_key(key) {
                        st.report_at(
                            path,
                            Stage::References,
                            &format!("{}/{}", part.node, key),
                            "ogf.dds_missing",
                            Severity::Warning,
                            format!("unresolved material texture '{key}'"),
                        );
                    }
                }
            }
        }
    }

    pub fn write(
        &self,
        out: &mut impl Write,
        st: &Store,
        id: &str,
        profile: &str,
        levels: &[String],
    ) -> io::Result<()> {
        writeln!(
            out,
            r#"{{"schema":"gwe-delivery/2","engine":{},"run_id":{},"profile":{},"levels":[{}],"layers":["gamedata"],"window_columns":["first_index","vertices","triangles"],"files":["#,
            jstr(env!("CARGO_PKG_VERSION")),
            jstr(id),
            jstr(profile),
            levels.iter().map(|l| jstr(l)).collect::<Vec<_>>().join(",")
        )?;
        let files = st
            .resources()
            .map(|f| (f.path.to_ascii_lowercase(), f.bytes))
            .collect::<BTreeMap<_, _>>();
        let mut refs = BTreeMap::<&str, usize>::new();
        for part in self.models.values().flatten() {
            for key in &part.dds {
                *refs.entry(key.as_str()).or_default() += 1;
            }
        }
        for (i, f) in st.resources().enumerate() {
            if i != 0 {
                writeln!(out, ",")?;
            }
            let key = f.path.to_ascii_lowercase();
            let stages = STAGES
                .iter()
                .map(|&s| {
                    format!(
                        "{}:{}",
                        jstr(s.as_str()),
                        jstr(f.status(s).unwrap_or(Status::NotChecked).as_str())
                    )
                })
                .collect::<Vec<_>>();
            let hash = self
                .hashes
                .get(&f.path)
                .map(|h| format!("\"{h:016x}\""))
                .unwrap_or_else(|| "null".into());
            write!(
                out,
                r#"{{"key":{},"source":{},"kind":{},"bytes":{},"fnv1a64":{},"stages":{{{}}}"#,
                jstr(&key),
                jstr(&f.path),
                jstr(f.kind.as_str()),
                f.bytes,
                hash,
                stages.join(",")
            )?;
            if let Some(texture) = self.textures.get(&f.path) {
                let maps = self
                    .level_refs
                    .get(&key)
                    .into_iter()
                    .flatten()
                    .map(|(level, n)| format!("{}:{n}", jstr(level)))
                    .collect::<Vec<_>>();
                write!(
                    out,
                    r#","dds":{},"material_refs":{},"map_refs":{{{}}}"#,
                    texture,
                    refs.get(key.as_str()).copied().unwrap_or(0),
                    maps.join(",")
                )?;
            }
            if let Some(parts) = self.models.get(&f.path) {
                let vertices: u64 = parts.iter().map(|p| u64::from(p.vertices)).sum();
                let unique = parts.iter().flat_map(|p| &p.dds).collect::<BTreeSet<_>>();
                let texture_bytes: u64 = unique.iter().filter_map(|p| files.get(*p)).sum();
                write!(
                    out,
                    r#","vertices":{},"unique_dds_file_bytes":{},"parts":["#,
                    vertices, texture_bytes
                )?;
                for (j, p) in parts.iter().enumerate() {
                    if j != 0 {
                        write!(out, ",")?;
                    }
                    write!(
                        out,
                        r#"{{"node":{},"vertices":{},"indices":{},"stride":{},"vertex_bytes":{},"index_bytes":{},"shader":{},"dds":[{}],"windows":{:?}}}"#,
                        jstr(&p.node),
                        p.vertices,
                        p.indices,
                        p.stride,
                        u64::from(p.vertices) * u64::from(p.stride),
                        u64::from(p.indices) * 2,
                        jstr(&p.shader),
                        p.dds
                            .iter()
                            .map(|key| jstr(key))
                            .collect::<Vec<_>>()
                            .join(","),
                        p.windows
                    )?;
                }
                write!(out, "]")?;
            }
            write!(out, "}}")?;
        }
        writeln!(out, "]}}")?;
        out.flush()
    }
}

// Read an immutable delivery tree. Never allocate a file-sized DDS buffer.
// A changed size or a failed read makes the run incomplete.
fn digest(root: &AssetRoot, path: &str, expected: u64, buf: &mut [u8]) -> Result<u64, String> {
    let source = root.find(path).map_err(|e| e.to_string())?;
    let mut file = std::fs::File::open(source)
        .map_err(|e| e.to_string())?
        .take(expected.saturating_add(1));
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    let mut read = 0;
    loop {
        let n = file.read(buf).map_err(|e| e.to_string())?;
        if n == 0 {
            break;
        }
        read += n as u64;
        for &byte in &buf[..n] {
            hash = (hash ^ u64::from(byte)).wrapping_mul(0x0000_0100_0000_01b3);
        }
    }
    if read != expected {
        return Err(format!("changed size {expected} -> {read}"));
    }
    Ok(hash)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn window_is_a_range_in_the_exported_part() {
        let mut w = FSlideWindow {
            offset: 3,
            num_verts: 4,
            num_tris: 2,
        };
        assert_eq!(window(&w, 4, 9), Some([3, 4, 2]));
        assert_eq!(window(&w, 3, 9), None);
        w.offset = u32::MAX;
        assert_eq!(window(&w, 4, 9), None);
        assert_eq!(texture_key("Textures\\FOO.TGA"), "textures/foo.dds");
    }
}
