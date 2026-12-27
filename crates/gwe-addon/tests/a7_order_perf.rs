//! Perf harness of plan 82 §3 A7 (resolver load ordering).
//!
//! Run with `cargo test -p gwe-addon --release --test a7_order_perf -- --ignored --nocapture`.
//! The graphs are generated in memory (64/256/1024 nodes, dense and chain).
//! The same harness is run against the old and the new implementation to get
//! the before/after numbers reported in plan 82 (status 82C).

use std::path::PathBuf;
use std::time::Instant;

use gwe_addon::discovery::{CandidateSource, DiscoveredAddon, Discovery};
use gwe_addon::parse::parse_manifest;
use gwe_addon::resolve::resolve;
use gwe_addon::AddonId;

struct GraphSpec {
    ids: Vec<String>,
    priorities: Vec<i32>,
    required: Vec<Vec<String>>,
    optional: Vec<Vec<String>>,
    load_after: Vec<Vec<String>>,
    load_before: Vec<Vec<String>>,
}

impl GraphSpec {
    fn new(n: usize) -> Self {
        Self {
            ids: (0..n).map(|i| format!("n{i}")).collect(),
            priorities: vec![0; n],
            required: vec![Vec::new(); n],
            optional: vec![Vec::new(); n],
            load_after: vec![Vec::new(); n],
            load_before: vec![Vec::new(); n],
        }
    }
}

struct Lcg(u64);

impl Lcg {
    fn next(&mut self) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        self.0 >> 33
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
}

fn toml_list(items: &[String]) -> String {
    items
        .iter()
        .map(|s| format!("\"{s}\""))
        .collect::<Vec<_>>()
        .join(", ")
}

fn discovery_of(spec: &GraphSpec) -> Discovery {
    let candidates = (0..spec.ids.len())
        .map(|i| {
            let id = &spec.ids[i];
            let mut text = format!(
                "schema = 1\n[addon]\nid = \"{id}\"\nname = \"{id}\"\nversion = \"1.0.0\"\nkind = \"library\"\nengine = \">=0.1\"\npriority = {}\n",
                spec.priorities[i]
            );
            let groups = [
                ("required", &spec.required[i]),
                ("optional", &spec.optional[i]),
                ("load_after", &spec.load_after[i]),
                ("load_before", &spec.load_before[i]),
            ];
            if groups.iter().any(|(_, items)| !items.is_empty()) {
                text.push_str("[dependencies]\n");
                for (key, items) in groups {
                    if !items.is_empty() {
                        text.push_str(&format!("{key} = [{}]\n", toml_list(items)));
                    }
                }
            }
            DiscoveredAddon {
                dir: PathBuf::from(format!("gwe-a7-perf/{id}")),
                dir_name: id.clone(),
                manifest: Some(parse_manifest(&text).manifest.expect("synthetic manifest")),
                diagnostics: Vec::new(),
                id: AddonId::parse(id).ok(),
                enabled: true,
                trust: None,
                priority_override: None,
                source: CandidateSource::AddonDir { dir_index: 0 },
                source_index: i,
                duplicate_of: None,
            }
        })
        .collect();
    Discovery {
        candidates,
        diagnostics: Vec::new(),
        profile: None,
    }
}

/// Dense acyclic graph: node `i` requires the next 8 nodes and has 4 soft
/// `load_after` edges to lower indices.
fn dense_spec(n: usize) -> GraphSpec {
    let mut spec = GraphSpec::new(n);
    let mut rng = Lcg(0x1234_5678_9abc_def0);
    for i in 0..n {
        spec.priorities[i] = (rng.below(8) as i32) - 4;
        for step in 1..=8 {
            let j = i + step;
            if j < n {
                spec.required[i].push(format!("n{j}"));
            }
        }
        for _ in 0..4 {
            spec.load_after[i].push(format!("n{}", rng.below(i.max(1))));
        }
    }
    spec
}

/// Dense graph with random soft edges (soft cycles are broken with warnings).
fn dense_cyclic_spec(n: usize) -> GraphSpec {
    let mut spec = GraphSpec::new(n);
    let mut rng = Lcg(0x1234_5678_9abc_def0);
    for i in 0..n {
        spec.priorities[i] = (rng.below(8) as i32) - 4;
        for step in 1..=8 {
            let j = i + step;
            if j < n {
                spec.required[i].push(format!("n{j}"));
            }
        }
        for _ in 0..4 {
            spec.load_after[i].push(format!("n{}", rng.below(n)));
        }
    }
    spec
}

/// Chain: node `i` requires node `i + 1` only.
fn chain_spec(n: usize) -> GraphSpec {
    let mut spec = GraphSpec::new(n);
    for i in 0..n {
        spec.priorities[i] = ((n - i) % 5) as i32;
        if i + 1 < n {
            spec.required[i].push(format!("n{}", i + 1));
        }
    }
    spec
}

/// Runs `f` `iters` times per sample, `runs` samples, returns (avg, median)
/// per call in milliseconds.
fn sample(mut f: impl FnMut(), iters: usize, runs: usize) -> (f64, f64) {
    for _ in 0..iters {
        f();
    }
    let mut samples: Vec<f64> = Vec::with_capacity(runs);
    for _ in 0..runs {
        let start = Instant::now();
        for _ in 0..iters {
            f();
        }
        samples.push(start.elapsed().as_secs_f64() * 1000.0 / iters as f64);
    }
    samples.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let avg = samples.iter().sum::<f64>() / samples.len() as f64;
    let median = samples[samples.len() / 2];
    (avg, median)
}

#[test]
#[ignore = "plan 82 A7 perf harness: run with --release -- --ignored --nocapture"]
fn a7_resolve_perf() {
    let specs: Vec<(&str, usize, GraphSpec)> = [64usize, 256, 1024]
        .into_iter()
        .flat_map(|n| {
            [
                ("dense", n, dense_spec(n)),
                ("dense_cyclic", n, dense_cyclic_spec(n)),
                ("chain", n, chain_spec(n)),
            ]
        })
        .collect();
    for (shape, n, spec) in specs {
        let discovery = discovery_of(&spec);
        let iters = match n {
            64 => 100,
            256 => 20,
            _ => 5,
        };
        let (avg, med) = sample(
            || {
                let resolution = resolve(&discovery);
                assert_eq!(resolution.active_order.len(), n, "all nodes stay active");
            },
            iters,
            7,
        );
        println!("a7 resolve {shape}/{n}: avg={avg:.3} ms med={med:.3} ms");
    }
}
