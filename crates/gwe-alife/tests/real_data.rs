//! Tests over the real GlobalWar content (`D:\Games\GlobalWarRust\gamedata`).
//!
//! The tests are skipped (early return with a message) when the content root
//! is not present on the machine.

use std::path::{Path, PathBuf};

use gwe_alife::{
    load_all_defs, load_level_terrains, load_squad_defs, AlifeConfig, GameGraph, GraphSource,
    LevelDataset, SpawnFile,
};
use gwe_assets::AssetRoot;

fn content_root() -> Option<PathBuf> {
    let p = PathBuf::from(r"D:\Games\GlobalWarRust");
    if p.join("gamedata").is_dir() {
        Some(p)
    } else {
        eprintln!("skipping real-data test: {} is not present", p.display());
        None
    }
}

fn open_root() -> Option<(PathBuf, AssetRoot)> {
    let root = content_root()?;
    let assets = AssetRoot::open(&root).expect("open asset root");
    Some((root, assets))
}

#[test]
fn game_graph_from_all_spawn_file() {
    let Some((root, _assets)) = open_root() else {
        return;
    };
    let spawn_path = root.join("gamedata").join("spawns").join("all.spawn");
    assert!(Path::new(&spawn_path).is_file(), "all.spawn is missing");
    let (graph, info) = GameGraph::load_from_spawn_file(&spawn_path).expect("load game graph");

    // Header of the embedded GlobalWar game graph (all.spawn chunk 4).
    assert_eq!(graph.version(), 10);
    assert_eq!(graph.vertex_count(), 5999);
    assert_eq!(graph.edge_count(), 14833);
    assert_eq!(graph.death_point_count(), 840_466);
    assert_eq!(graph.levels().len(), 35);
    // Only the graph part of the 96.5 MB chunk is read from disk.
    assert_eq!(info.chunk_offset, 12_664_736);
    assert_eq!(info.chunk_size, 96_577_570);
    assert_eq!(info.bytes_read, 342_716);
    assert_eq!(
        info.bytes_read as usize,
        graph.header().nodes_offset + graph.vertex_count() * 42 + graph.edge_count() * 6
    );

    // Level table.
    let labx8 = graph.level_by_name("labx8").expect("labx8 level in header");
    assert_eq!(labx8.id, 31);
    assert_eq!(labx8.section, "level31");
    assert!(graph.level(31).is_some());
    assert!(graph.level(255).is_none());

    // Every outgoing edge of every vertex is in range with a finite,
    // positive path distance; the total number of adjacency entries is the
    // declared edge count.
    let mut total = 0usize;
    for v in 0..graph.vertex_count() as u32 {
        let vertex = graph.vertex(v).expect("vertex");
        assert!(vertex.level_id >= 1 && vertex.level_id <= 35);
        let neighbors = graph.neighbors(v);
        assert_eq!(neighbors.len(), vertex.edge_count as usize);
        for e in neighbors {
            assert!((e.to as usize) < graph.vertex_count());
            assert!(e.distance.is_finite() && e.distance > 0.0);
            assert_eq!(graph.edge_distance(v, e.to), Some(e.distance));
        }
        total += neighbors.len();
    }
    assert_eq!(total, graph.edge_count());
    assert_eq!(graph.edges().len(), graph.edge_count());

    // Labx8 vertices: 41 vertices, positions from the game graph.
    let level_ids = graph.vertex_level_ids();
    assert_eq!(level_ids.len(), 35);
    let labx8_vertices: Vec<u32> = (0..graph.vertex_count() as u32)
        .filter(|&v| graph.vertex(v).map(|x| x.level_id) == Some(31))
        .collect();
    assert_eq!(labx8_vertices.len(), 41);
    let first = graph.vertex(labx8_vertices[0]).unwrap();
    assert!((first.level_point[0] + 97.20664).abs() < 1e-3);
    assert!((first.level_point[1] + 15.97210).abs() < 1e-3);
    assert!((first.level_point[2] - 79.83458).abs() < 1e-3);
    assert!(first.level_vertex_id > 0);

    // nearest_vertex returns the vertex itself for its own position.
    for &v in &labx8_vertices {
        let p = graph.vertex(v).unwrap().level_point;
        assert_eq!(graph.nearest_vertex(p, 31), Some(v));
    }
    assert_eq!(graph.nearest_vertex([0.0, 0.0, 0.0], 99), None);

    // shortest_path on the global graph: labx8 vertex 5315 has outgoing
    // edges on its level, so there is a reachable second labx8 vertex.
    let from = 5315u32;
    assert_eq!(graph.vertex(from).unwrap().level_id, 31);
    let path = graph
        .shortest_path(from, labx8_vertices[labx8_vertices.len() - 1])
        .expect("path between two labx8 vertices");
    assert_eq!(path.vertices[0], from);
    assert_eq!(*path.vertices.last().unwrap(), labx8_vertices[labx8_vertices.len() - 1]);
    assert!(path.distance > 0.0 && path.distance.is_finite());
    assert_eq!(graph.shortest_path_distance(from, from), Some(0.0));
    assert_eq!(graph.shortest_path(from, 0), graph.shortest_path(from, 0));
    assert!(graph.shortest_path(from, 100_000).is_none());
    assert!(graph.shortest_path(100_000, from).is_none());

    // Reusable scratch gives the same answer as the allocating entry point.
    let mut scratch = gwe_alife::PathScratch::new(graph.vertex_count(), graph.edge_count());
    graph.dijkstra(from, &mut scratch);
    let mut out = Vec::new();
    let d = graph
        .path_from_scratch(from, labx8_vertices[labx8_vertices.len() - 1], &scratch, &mut out)
        .expect("scratch path");
    assert_eq!(d, path.distance);
    assert_eq!(out, path.vertices);

    // Level sub-graph of labx8: 41 vertices, 84 intra-level edges (the one
    // outgoing cross-level edge is dropped).
    let (sub, global_ids) = graph.level_subgraph(31).expect("labx8 subgraph");
    assert_eq!(sub.vertex_count(), 41);
    assert_eq!(sub.edge_count(), 84);
    assert_eq!(global_ids.len(), 41);
    assert_eq!(sub.levels().len(), 1);
    assert_eq!(sub.levels()[0].id, 31);
    assert_eq!(sub.levels()[0].name, "labx8");
    for (local, &gid) in global_ids.iter().enumerate() {
        assert_eq!(sub.vertex(local as u32).unwrap().level_point, graph.vertex(gid).unwrap().level_point);
    }
    // Every vertex of the labx8 sub-graph can reach at least one other one,
    // and there is a path between the first and the last vertex.
    let last_local = sub.vertex_count() as u32 - 1;
    let sub_path = sub.shortest_path(0, last_local).expect("labx8 subgraph path");
    assert_eq!(sub_path.vertices[0], 0);
    assert_eq!(*sub_path.vertices.last().unwrap(), last_local);
    assert!(graph.level_subgraph(99).is_none());
}

#[test]
fn level_dataset_factory_and_labx8() {
    let Some((_root, assets)) = open_root() else {
        return;
    };

    // ---- labx8: real game graph sub-graph, 3 configured smart terrains ----
    let labx8 = LevelDataset::load(&assets, "labx8").expect("load labx8");
    assert_eq!(labx8.spawn.objects.len(), 367);
    assert_eq!(labx8.spawn.distinct_sections(), 80);
    assert_eq!(labx8.spawn.count_section("smart_terrain"), 3);
    assert_eq!(labx8.spawn.count_section("graph_point"), 41);
    assert!(labx8.spawn.warnings.is_empty(), "labx8 spawn warnings: {:?}", labx8.spawn.warnings);
    assert_eq!(labx8.patrol_paths.len(), 100);
    assert!(labx8.patrol_paths.iter().all(|p| !p.is_empty()));
    match labx8.graph_source {
        GraphSource::GlobalLevel {
            level_id,
            global_vertices,
            global_edges,
            global_levels,
        } => {
            assert_eq!(level_id, 31);
            assert_eq!(global_vertices, 5999);
            assert_eq!(global_edges, 14833);
            assert_eq!(global_levels, 35);
        }
        other => panic!("labx8 must use the real game graph sub-graph, got {other:?}"),
    }
    assert_eq!(labx8.graph.vertex_count(), 41);
    assert_eq!(labx8.graph.edge_count(), 84);
    let mut exits = 0;
    for local in 0..41 {
        let global = labx8.global_vertex_id(local).unwrap();
        assert_eq!(labx8.local_vertex_id(global), Some(local));
        let edges = labx8.global_game_graph.neighbors(global);
        assert_eq!(edges.len(), labx8.graph.neighbors(local).len() + labx8.exits(local).count());
        for edge in labx8.exits(local) {
            assert_eq!(labx8.local_vertex_id(edge.to), None);
            exits += 1;
        }
    }
    assert!(exits > 0);
    assert_eq!(labx8.global_vertex_id(41), None);
    assert_eq!(labx8.routing_level_id(), 31);
    // The 41 graph_point positions of level.spawn equal the 41 game graph
    // vertex positions of level labx8 (checked as sets of rounded triples).
    let mut gp: Vec<[i64; 3]> = labx8
        .graph_points()
        .into_iter()
        .map(|p| [ (p[0] * 1000.0).round() as i64, (p[1] * 1000.0).round() as i64, (p[2] * 1000.0).round() as i64 ])
        .collect();
    let mut gv: Vec<[i64; 3]> = labx8
        .graph
        .vertices()
        .iter()
        .map(|v| [ (v.level_point[0] * 1000.0).round() as i64, (v.level_point[1] * 1000.0).round() as i64, (v.level_point[2] * 1000.0).round() as i64 ])
        .collect();
    gp.sort_unstable();
    gv.sort_unstable();
    assert_eq!(gp, gv);

    let ls = labx8.terrain_stats;
    assert_eq!(ls.config_files, 3);
    assert_eq!(ls.matched_positions, 3);
    assert_eq!(ls.spawn_only, 0);
    assert_eq!(ls.config_only, 0);
    assert_eq!(labx8.smart_terrains.len(), 3);
    for def in &labx8.smart_terrains {
        assert!(def.has_config(), "{} has no config", def.name);
        assert_eq!(def.level, "labx8");
        assert!(def.position.is_some(), "{} has no spawn position", def.name);
        assert!(def.spawn_id.is_some());
        assert_eq!(def.max_population, 5);
        assert!(def.squad_id.is_some());
        assert!(def.position.unwrap().iter().all(|c| c.is_finite()));
    }
    let main_def = labx8
        .smart_terrains
        .iter()
        .find(|d| d.name == "lx8_smart_terrain")
        .expect("lx8_smart_terrain def");
    assert_eq!(main_def.respawn_params.as_deref(), Some("respawn@lx8_smart_terrain"));
    assert_eq!(main_def.respawn_idle, Some(60_000));
    assert_eq!(main_def.respawn_radius, Some(300.0));
    assert!(main_def.exclusive_count > 0);
    assert!(main_def.sections > 1);
    // Every smart terrain position maps to a vertex of the sub-graph.
    for def in &labx8.smart_terrains {
        assert!(labx8.graph.nearest_vertex(def.position.unwrap(), 31).is_some());
    }

    // ---- factory: no game graph level -> local graph from graph_point ----
    let factory = LevelDataset::load(&assets, "factory").expect("load factory");
    assert_eq!(factory.spawn.objects.len(), 358);
    assert_eq!(factory.spawn.distinct_sections(), 14);
    assert_eq!(factory.spawn.count_section("smart_terrain"), 16);
    assert_eq!(factory.spawn.count_section("graph_point"), 104);
    assert!(factory.spawn.warnings.is_empty(), "factory spawn warnings: {:?}", factory.spawn.warnings);
    assert_eq!(factory.patrol_paths.len(), 536);
    match factory.graph_source {
        GraphSource::LocalGraphPoints { points, neighbors } => {
            assert_eq!(points, 104);
            assert_eq!(neighbors, 4);
        }
        other => panic!("factory must use the local graph_point graph, got {other:?}"),
    }
    assert!(factory.graph_source.has_synthetic_edges());
    assert_eq!(factory.routing_level_id(), 0);
    assert_eq!(factory.graph.vertex_count(), 104);
    assert_eq!(factory.global_vertex_id(0), None);
    assert_eq!(factory.local_vertex_id(0), None);
    assert_eq!(factory.exits(0).count(), 0);
    assert_eq!(factory.graph.edge_count(), 536);
    // The local graph connects its points: every vertex has outgoing edges
    // and a path exists to a far vertex.
    for v in 0..factory.graph.vertex_count() as u32 {
        assert!(!factory.graph.neighbors(v).is_empty(), "vertex {v} isolated");
    }
    let from = 0u32;
    let far = factory
        .graph
        .vertices()
        .iter()
        .enumerate()
        .max_by(|a, b| {
            let da = dist2(a.1.level_point, factory.graph.vertex(0).unwrap().level_point);
            let db = dist2(b.1.level_point, factory.graph.vertex(0).unwrap().level_point);
            da.total_cmp(&db)
        })
        .map(|(i, _)| i as u32)
        .unwrap();
    let p = factory.graph.shortest_path(from, far).expect("path in local graph");
    assert!(p.distance > 0.0);
    assert_eq!(p.vertices[0], from);
    assert_eq!(*p.vertices.last().unwrap(), far);

    let fs = factory.terrain_stats;
    assert_eq!(fs.config_files, 0);
    assert_eq!(fs.matched_positions, 0);
    assert_eq!(fs.spawn_only, 16);
    assert_eq!(fs.config_only, 0);
    assert_eq!(factory.smart_terrains.len(), 16);
    for def in &factory.smart_terrains {
        assert!(!def.has_config());
        assert!(def.position.is_some());
        assert_eq!(def.max_population, 0);
        assert_eq!(def.capacity(8), 8);
        assert!(def.level == "factory");
    }
    let names: Vec<&str> = factory.smart_terrains.iter().map(|d| d.name.as_str()).collect();
    assert!(names.contains(&"mlz_blokpost"));
    assert!(names.contains(&"mlz_ugol"));
    // Defs are sorted by name for spawn-only terrains.
    let mut sorted = names.clone();
    sorted.sort_by_key(|s| s.to_ascii_lowercase());
    assert_eq!(names, sorted);

    // Squad templates are loaded for both levels.
    assert!(factory.squad_defs.len() > 1000);
    assert_eq!(factory.squad_defs.factions.len(), 48);
}

fn dist2(a: [f32; 3], b: [f32; 3]) -> f32 {
    let dx = a[0] - b[0];
    let dy = a[1] - b[1];
    let dz = a[2] - b[2];
    dx * dx + dy * dy + dz * dz
}

#[test]
fn spawn_files_real_data() {
    let Some((root, assets)) = open_root() else {
        return;
    };

    // Per-level spawn: every object has a section, a finite position and a
    // valid M_SPAWN packet (the parser errors otherwise).
    for (level, expected_objects) in [("factory", 358usize), ("labx8", 367usize), ("fake_start", 4usize)] {
        let bytes = assets
            .read(&format!("levels/{level}/level.spawn"))
            .expect("level.spawn");
        let spawn = SpawnFile::parse_level_spawn(&bytes).expect("parse level.spawn");
        assert_eq!(spawn.objects.len(), expected_objects, "{level}");
        assert!(spawn.header.is_none());
        for o in &spawn.objects {
            assert!(!o.section.is_empty());
            assert!(o.position.iter().all(|c| c.is_finite()));
            assert!(o.angle.iter().all(|c| c.is_finite()));
            assert!(o.spawn_id < expected_objects as u32);
        }
        let ids: Vec<u32> = spawn.objects.iter().map(|o| o.spawn_id).collect();
        assert_eq!(ids, (0..expected_objects as u32).collect::<Vec<_>>());
    }

    // fake_start has the actor and one level changer.
    let fs_bytes = assets.read("levels/fake_start/level.spawn").unwrap();
    let fs = SpawnFile::parse_level_spawn(&fs_bytes).unwrap();
    assert_eq!(fs.count_section("actor"), 1);
    assert_eq!(fs.count_section("level_changer"), 1);
    assert_eq!(fs.transitions.len(), 1);
    assert_eq!(fs.count_section("graph_point"), 2);
    let actor = fs.objects_in_section("actor").next().unwrap();
    assert_eq!(actor.section, "actor");
    assert_eq!(actor.parent, 0xFFFF);
    assert_eq!(actor.id, 0xFFFF); // the spawn id is the chunk index, not the packet id

    // Global all.spawn: header + 22 081 objects (streamed read of chunks 0-1).
    let spawn_path = root.join("gamedata").join("spawns").join("all.spawn");
    let all = SpawnFile::load_all_spawn_file(&spawn_path).expect("load all.spawn");
    let header = all.header.as_ref().expect("all.spawn header");
    assert_eq!(header.version, 10);
    assert_eq!(header.object_count, 22_081);
    assert_eq!(header.level_count, 35);
    assert_eq!(all.objects.len(), 22_081);
    assert_eq!(all.transitions.len(), 125);
    let (graph, _) = GameGraph::load_from_spawn_file(&spawn_path).unwrap();
    let mut broken = all.transitions[0].clone();
    broken.level = "missing_destination".into();
    assert!(broken.validate_graph(&graph).is_err());
    broken.target = u16::MAX;
    assert!(broken.validate_graph(&graph).is_err());
    assert!(all.transitions.iter().any(|t| t.shapes.len() == 3));
    assert!(all.transitions.iter().any(|t| t.validate_graph(&graph).is_ok()));
    assert_eq!(all.distinct_sections(), 239);
    assert_eq!(all.count_section("smart_terrain"), 569);
    assert_eq!(all.count_section("smart_cover"), 3_449);
    assert_eq!(all.count_section("actor"), 1);
    // Spawn ids are unique and dense.
    let ids: Vec<u32> = all.objects.iter().map(|o| o.spawn_id).collect();
    assert_eq!(ids.len(), 22_081);
    assert_eq!(ids.iter().copied().max(), Some(22_080));
    for o in &all.objects {
        assert!(!o.section.is_empty());
        assert!(o.position.iter().all(|c| c.is_finite()));
    }
    // Smart terrains carry meaningful names and positions.
    let st: Vec<_> = all.objects_in_section("smart_terrain").collect();
    assert_eq!(st.len(), 569);
    assert!(st.iter().all(|o| !o.name.is_empty()));
    assert!(st.iter().any(|o| o.name == "mar_fish_hutor"));
    let lx8: Vec<_> = st.iter().filter(|o| o.name.starts_with("lx8_")).collect();
    assert_eq!(lx8.len(), 3);
    assert!(lx8.iter().any(|o| o.name == "lx8_smart_terrain"));
    assert!(lx8.iter().any(|o| o.name == "lx8_s1"));
    assert!(lx8.iter().any(|o| o.name == "lx8_t1"));

    // The whole-buffer entry point agrees with the streamed reader.
    let bytes = std::fs::read(&spawn_path).expect("read all.spawn");
    let all_mem = SpawnFile::parse_all_spawn(&bytes).expect("parse all.spawn buffer");
    assert_eq!(all_mem.header.as_ref().unwrap().version, 10);
    assert_eq!(all_mem.objects.len(), all.objects.len());
    assert_eq!(all_mem.count_section("smart_terrain"), 569);
}

#[test]
fn smart_terrain_configs_real_data() {
    let Some((_root, assets)) = open_root() else {
        return;
    };
    // All configs of all levels: 575 files, every one has [smart_terrain]
    // with squad_id and max_population > 0.
    let defs = load_all_defs(&assets).expect("load all smart terrain defs");
    assert_eq!(defs.len(), 575);
    let mut levels: Vec<&str> = defs.iter().map(|d| d.level.as_str()).collect();
    levels.sort_unstable();
    levels.dedup();
    assert_eq!(levels.len(), 34);
    for d in &defs {
        assert!(d.has_config());
        assert!(d.config_path.as_ref().unwrap().ends_with(".ltx"));
        assert!(d.squad_id.is_some(), "{} has no squad_id", d.name);
        assert!(d.max_population > 0, "{} has max_population 0", d.name);
        assert!(d.position.is_none(), "positions are only attached per level");
        assert!(d.sections >= 1);
    }
    // 20 files carry a respawn script (respawn_params / respawn_idle).
    let respawn = defs.iter().filter(|d| d.respawn_params.is_some()).count();
    assert_eq!(respawn, 20);
    let with_exclusive = defs.iter().filter(|d| d.exclusive_count > 0).count();
    assert_eq!(with_exclusive, 297);

    // Per-level pairing for labx8 (3 configs + 3 spawn objects).
    let spawn_bytes = assets.read("levels/labx8/level.spawn").unwrap();
    let spawn = SpawnFile::parse_level_spawn(&spawn_bytes).unwrap();
    let (level_defs, stats) = load_level_terrains(&assets, "labx8", &spawn.objects).unwrap();
    assert_eq!(stats.config_files, 3);
    assert_eq!(stats.matched_positions, 3);
    assert_eq!(stats.spawn_only, 0);
    assert_eq!(stats.config_only, 0);
    assert_eq!(level_defs.len(), 3);
    let names: Vec<&str> = level_defs.iter().map(|d| d.name.as_str()).collect();
    assert_eq!(names, vec!["lx8_s1", "lx8_smart_terrain", "lx8_t1"]);
    for d in &level_defs {
        let pos = d.position.unwrap();
        let obj = spawn.smart_terrain(&d.name).expect("spawn object");
        assert_eq!(pos, obj.position);
        assert_eq!(d.spawn_id, Some(obj.spawn_id));
    }

    // Per-level pairing for a normal level: zaton has 63 smart configs and
    // its level.spawn has all the matching smart_terrain objects.
    let zspawn_bytes = assets.read("levels/zaton/level.spawn");
    if let Ok(bytes) = zspawn_bytes {
        let zspawn = SpawnFile::parse_level_spawn(&bytes).unwrap();
        let (zdefs, zstats) = load_level_terrains(&assets, "zaton", &zspawn.objects).unwrap();
        assert_eq!(zstats.config_files, 63);
        assert_eq!(zdefs.len(), zstats.config_files + zstats.spawn_only);
        assert!(zstats.matched_positions > 50, "zaton matched {}", zstats.matched_positions);
    }
}

#[test]
fn squad_descr_real_data() {
    let Some((_root, assets)) = open_root() else {
        return;
    };
    let defs = load_squad_defs(&assets).expect("load squad_descr");
    assert!(defs.len() >= 1400, "squad templates: {}", defs.len());
    assert_eq!(defs.factions.len(), 48);
    assert!(defs.factions.iter().any(|f| f == "stalker"));
    assert!(defs.factions.iter().any(|f| f == "monster"));
    assert!(defs.factions.iter().all(|f| !f.is_empty()));

    let wolf = defs
        .defs
        .iter()
        .find(|d| d.section == "esc_2_12_stalker_wolf_squad")
        .expect("esc_2_12_stalker_wolf_squad template");
    assert_eq!(wolf.faction, "stalker");
    assert_eq!(wolf.npc, vec!["esc_2_12_stalker_wolf".to_string()]);
    assert_eq!(wolf.story_id.as_deref(), Some("esc_2_12_stalker_wolf_squad"));
    assert_eq!(wolf.typical_members(), 1);

    let rybech = defs
        .defs
        .iter()
        .find(|d| d.section == "army_sim_squad_rybech")
        .expect("army_sim_squad_rybech template");
    assert_eq!(rybech.faction, "army");
    assert!(rybech.npc.is_empty());
    assert_eq!(rybech.npc_in_squad, Some((3, 3)));
    assert!(rybech.npc_random.len() > 1);
    assert_eq!(rybech.typical_members(), 3);

    // Most templates carry a member list or a size range.
    let with_members = defs
        .defs
        .iter()
        .filter(|d| !d.npc.is_empty() || d.npc_in_squad.is_some())
        .count();
    assert!(with_members > 800, "templates with members: {with_members}");
}

#[test]
fn world_from_real_level_data() {
    let Some((_root, assets)) = open_root() else {
        return;
    };
    // Build a small world on the real labx8 sub-graph and its 3 real terrains.
    let dataset = LevelDataset::load(&assets, "labx8").expect("load labx8");
    let level_id = dataset.routing_level_id();
    let mut specs = Vec::new();
    for def in dataset.positioned_terrains() {
        let pos = def.position.unwrap();
        let vertex = dataset.graph.nearest_vertex(pos, level_id).unwrap();
        specs.push(gwe_alife::TerrainSpec {
            name: def.name.clone(),
            position: pos,
            vertex,
            capacity: def.capacity(8),
            synthetic: false,
        });
    }
    assert_eq!(specs.len(), 3);
    let config = AlifeConfig { dwell_time: 5.0, ..AlifeConfig::default() };
    let mut world = gwe_alife::AlifeWorld::new(dataset.graph, config);
    for s in specs {
        world.add_terrain(s);
    }
    // One squad of 4 agents per real terrain; the total real capacity is 15.
    for i in 0..3u32 {
        world.add_squad(gwe_alife::SquadSpec {
            faction: "stalker".to_string(),
            member_count: 4,
            start_vertex: i % world.graph().vertex_count() as u32,
            speed: 4.0,
        });
    }
    for _ in 0..40 {
        world.tick(1.0);
    }
    let s = world.stats();
    assert_eq!(s.ticks, 40);
    assert!(s.movements_started >= 3, "all squads must pick a target");
    assert!(s.occupations >= 3, "all squads must occupy a real terrain");
    assert!(s.unreachable_targets == 0);
    // Capacity is never exceeded.
    for t in world.terrains() {
        assert!(t.occupants + t.reserved <= t.capacity, "terrain {} over capacity", t.name);
    }
}

#[test]
fn sim_board_from_all_spawn_real_data() {
    let Some((root, _assets)) = open_root() else {
        return;
    };
    // Wave 18C: the simulation board mirror built straight from the spawn file.
    let spawn_path = root.join("gamedata").join("spawns").join("all.spawn");
    let all = SpawnFile::load_all_spawn_file(&spawn_path).expect("load all.spawn");
    let board = gwe_alife::SimBoard::from_spawn(&all);
    let s = board.stats();
    assert_eq!(s.terrains, 569, "smart_terrain objects of all.spawn");
    assert_eq!(s.terrains, board.len());
    assert_eq!(s.capacity, 0, "a spawn-only board carries no capacity");
    assert_eq!(s.synthetic, 0);
    assert_eq!(s.trade + s.rest + s.outpost + s.generic, s.terrains);
    // Purpose derivation covers every terrain deterministically.
    for e in board.entries() {
        assert_eq!(e.purpose, gwe_alife::TerrainPurpose::from_name(&e.name));
        assert!(!e.name.is_empty());
    }
    let lx8 = board
        .entries()
        .iter()
        .filter(|e| e.name.starts_with("lx8_"))
        .count();
    assert_eq!(lx8, 3, "labx8 smart terrains in all.spawn");
    assert_eq!(board.purpose(0), board.entries()[0].purpose);
}
