//! Steady-state allocation check: `AlifeWorld::tick` must not allocate on the
//! heap once scratch buffers and routes are warm.
//!
//! This test binary installs a counting global allocator and measures the
//! allocation count around a block of ticks that includes target selection,
//! movement, arrival, dwell expiry and re-selection.

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering};

use gwe_alife::{AlifeConfig, AlifeWorld, GameGraph, SquadSpec, SquadState, TerrainSpec};

struct CountingAlloc;

static ALLOCS: AtomicUsize = AtomicUsize::new(0);

unsafe impl GlobalAlloc for CountingAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        ALLOCS.fetch_add(1, Ordering::Relaxed);
        System.alloc(layout)
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        System.dealloc(ptr, layout)
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        ALLOCS.fetch_add(1, Ordering::Relaxed);
        System.alloc_zeroed(layout)
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        ALLOCS.fetch_add(1, Ordering::Relaxed);
        System.realloc(ptr, layout, new_size)
    }
}

#[global_allocator]
static GLOBAL: CountingAlloc = CountingAlloc;

fn alloc_count() -> usize {
    ALLOCS.load(Ordering::Relaxed)
}

fn line_graph() -> GameGraph {
    let positions = [
        [0.0, 0.0, 0.0],
        [10.0, 0.0, 0.0],
        [20.0, 0.0, 0.0],
        [30.0, 0.0, 0.0],
        [40.0, 0.0, 0.0],
        [50.0, 0.0, 0.0],
    ];
    let mut edges = Vec::new();
    for i in 0..5u32 {
        edges.push((i, i + 1, 10.0));
        edges.push((i + 1, i, 10.0));
    }
    GameGraph::from_edges(0, "line6", &positions, &edges).expect("line graph")
}

#[test]
fn tick_does_not_allocate_in_steady_state() {
    let config = AlifeConfig {
        dwell_time: 1.0,
        idle_retry_time: 1.0,
        default_speed: 10.0,
        online_radius: 25.0,
        path_capacity: 0, // graph vertex count: enough for any shortest path
    };
    let mut world = AlifeWorld::new(line_graph(), config);
    for i in 0..6u32 {
        world.add_terrain(TerrainSpec {
            name: format!("t{i}"),
            position: [i as f32 * 10.0, 0.0, 0.0],
            vertex: i,
            capacity: 8,
            synthetic: false,
        });
    }
    for i in 0..10usize {
        world.add_squad(SquadSpec {
            faction: "stalker".to_string(),
            member_count: 2 + (i as u32 % 3),
            start_vertex: (i % 6) as u32,
            speed: 10.0,
        });
    }
    world.set_online_center([25.0, 0.0, 0.0]);
    world.set_online_radius(25.0);

    // Warm up: first target selections grow the per-squad paths and fill the
    // Dijkstra heap; after this the buffers are warm.
    for _ in 0..12 {
        world.tick(0.25);
    }
    let s = world.stats();
    assert!(s.movements_started > 0);
    assert!(s.occupations > 0, "warmup must reach occupancy");

    // Measure a window with movement, dwell expiry and re-selection.
    let before = alloc_count();
    for _ in 0..60 {
        world.tick(0.25);
    }
    let after = alloc_count();
    let s = world.stats();
    // The measured window really exercised the state machine.
    assert!(s.departures > 0, "no dwell expiry in the measured window");
    assert!(
        s.movements_started > 10,
        "expected re-selections in the measured window, got {}",
        s.movements_started
    );
    assert!(
        s.occupations > 10,
        "expected arrivals in the measured window, got {}",
        s.occupations
    );
    assert_eq!(
        after - before,
        0,
        "AlifeWorld::tick allocated {} times in {} ticks (steady state)",
        after - before,
        60
    );
    // Every squad remains in a valid state.
    for sq in world.squads() {
        match sq.state {
            SquadState::Idle => assert!(sq.terrain.is_none()),
            SquadState::Moving => assert!(sq.target.is_some()),
            SquadState::Occupying => assert!(sq.terrain.is_some()),
        }
    }
}
