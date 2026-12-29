//! Plan 5D/5W. Export physical triggers independently of ALife graph edges.
use gwe_alife::{spawn::TriggerShape, GameGraph, SpawnFile};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::{BufWriter, Write},
    path::PathBuf,
};

fn csv(value: &str) -> String {
    format!("\"{}\"", value.replace('"', "\"\""))
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let root = PathBuf::from(std::env::var_os("GWE_ROOT").ok_or("missing GWE_ROOT")?);
    let path = root.join("gamedata/spawns/all.spawn");
    let mut output = PathBuf::from(std::env::args_os().nth(1).ok_or("missing output path")?);
    if output.is_dir() || output.extension().is_none() {
        fs::create_dir_all(&output)?;
        output.push("transitions.csv");
    }
    if output.extension().and_then(|v| v.to_str()) != Some("csv") {
        return Err("expected directory or .csv file".into());
    }
    let (graph, _) = GameGraph::load_from_spawn_file(&path)?;
    let spawn = SpawnFile::load_all_spawn_file(&path)?;
    let mut edges = BTreeSet::new();
    for (i, v) in graph.vertices().iter().enumerate() {
        for e in graph.neighbors(i as u32) {
            let next = graph.vertex(e.to).ok_or("bad graph edge")?;
            if v.level_id != next.level_id {
                edges.insert((v.level_id, next.level_id));
            }
        }
    }
    let mut objects = BTreeMap::new();
    for o in spawn.objects_in_section("level_changer") {
        if objects.insert(o.spawn_id, o).is_some() {
            return Err(format!("duplicate trigger {}", o.spawn_id).into());
        }
    }
    let mut file = BufWriter::new(fs::File::create(output)?);
    writeln!(file,"spawn_id,name,source_level,source_vertex,source_x,source_y,source_z,spheres,boxes,destination,marker,target_vertex,target_node,target_x,target_y,target_z,graph_validation,forward_level_edge,reverse_level_edge,exact_vertex_edge")?;
    let mut pairs = BTreeSet::new();
    let mut invalid = 0;
    for t in &spawn.transitions {
        let obj = objects
            .remove(&t.spawn_id)
            .ok_or("missing or duplicate trigger")?;
        let source = graph
            .vertex(t.source.into())
            .and_then(|v| graph.level(v.level_id))
            .map_or("", |l| l.name.as_str());
        let spheres = t
            .shapes
            .iter()
            .filter(|s| matches!(s, TriggerShape::Sphere(..)))
            .count();
        let boxes = t.shapes.len() - spheres;
        let [x, y, z] = obj.position;
        let [tx, ty, tz] = t.position;
        write!(
            file,
            "{},{},{},{},{x},{y},{z},{spheres},{boxes},{},{},{},{},{tx},{ty},{tz},",
            t.spawn_id,
            csv(&obj.name),
            csv(source),
            t.source,
            csv(&t.level),
            csv(&t.marker),
            t.target,
            t.node
        )?;
        match t.validate_graph(&graph) {
            Ok((a, b)) => {
                pairs.insert((a, b));
                let exact = graph
                    .neighbors(t.source.into())
                    .iter()
                    .any(|e| e.to == u32::from(t.target));
                writeln!(
                    file,
                    "ok,{},{},{exact}",
                    edges.contains(&(a, b)),
                    edges.contains(&(b, a))
                )?;
            }
            Err(e) => {
                invalid += 1;
                eprintln!("{e}");
                writeln!(file, "{},,,", csv(&e.to_string()))?;
            }
        }
    }
    file.flush()?;
    println!("triggers={} unsupported={} invalid={} valid_pairs={} graph_pairs={} trigger_only_pairs={} graph_only_pairs={}",spawn.transitions.len(),objects.len(),invalid,pairs.len(),edges.len(),pairs.difference(&edges).count(),edges.difference(&pairs).count());
    if !objects.is_empty() || invalid > 0 {
        return Err("unresolved level changers, inspect CSV".into());
    }
    Ok(())
}

#[test]
fn quote_marker() {
    assert_eq!(csv("a,\"b\""), "\"a,\"\"b\"\"\"");
}
