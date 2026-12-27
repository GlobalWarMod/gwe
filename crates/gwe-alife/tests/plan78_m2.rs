//! Plan 78 M2: O(1) board id registration/lookup and the first-owner
//! duplicate table of `AlifeWorldState::validate`, checked against reference
//! implementations on small inputs.

use gwe_alife::{
    AlifeConfig, AlifeWorld, AlifeWorldState, GameGraph, SimBoard, SimBoardEntry, SimBoardStats,
    SquadSpec, TerrainId, TerrainPurpose, TerrainSpec,
};

// ---------------------------------------------------------------------------
// Reference board (the old linear scan implementation)
// ---------------------------------------------------------------------------

#[derive(Default)]
struct RefBoard {
    entries: Vec<SimBoardEntry>,
}

impl RefBoard {
    fn register(
        &mut self,
        terrain: TerrainId,
        name: &str,
        capacity: u32,
        synthetic: bool,
        purpose: TerrainPurpose,
    ) {
        let entry = SimBoardEntry {
            terrain,
            name: name.to_owned(),
            purpose,
            capacity,
            synthetic,
        };
        if let Some(slot) = self.entries.iter_mut().find(|e| e.terrain == terrain) {
            *slot = entry;
        } else {
            self.entries.push(entry);
        }
    }

    fn register_named(&mut self, terrain: TerrainId, name: &str, capacity: u32, synthetic: bool) {
        self.register(
            terrain,
            name,
            capacity,
            synthetic,
            TerrainPurpose::from_name(name),
        );
    }

    fn entry(&self, terrain: TerrainId) -> Option<&SimBoardEntry> {
        self.entries
            .get(terrain as usize)
            .filter(|e| e.terrain == terrain)
            .or_else(|| self.entries.iter().find(|e| e.terrain == terrain))
    }

    fn purpose(&self, terrain: TerrainId) -> TerrainPurpose {
        self.entry(terrain)
            .map_or(TerrainPurpose::Generic, |e| e.purpose)
    }

    fn set_purpose(&mut self, terrain: TerrainId, purpose: TerrainPurpose) -> bool {
        match self.entries.iter_mut().find(|e| e.terrain == terrain) {
            Some(e) => {
                e.purpose = purpose;
                true
            }
            None => false,
        }
    }

    fn stats(&self) -> SimBoardStats {
        let mut s = SimBoardStats {
            terrains: self.entries.len(),
            ..SimBoardStats::default()
        };
        for e in &self.entries {
            match e.purpose {
                TerrainPurpose::Generic => s.generic += 1,
                TerrainPurpose::Trade => s.trade += 1,
                TerrainPurpose::Rest => s.rest += 1,
                TerrainPurpose::Outpost => s.outpost += 1,
            }
            if e.synthetic {
                s.synthetic += 1;
            }
            s.capacity = s.capacity.saturating_add(e.capacity);
        }
        s
    }
}

#[test]
fn board_matches_the_linear_reference_on_mixed_registration() {
    let mut board = SimBoard::new();
    let mut reference = RefBoard::default();
    let mut seed = 0x1234_5678_9abc_def0u64;
    let mut next = || {
        seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
        seed >> 32
    };
    let names = ["esc_bar_base", "army_camp", "mlz_blokpost", "lx8_smart"];
    for step in 0..3000u64 {
        let r = next();
        let id: TerrainId = match r % 6 {
            0 => (r >> 8) as u32 % 64,
            1 => 900 + (r >> 8) as u32 % 128,
            2 => 50_000 + (r >> 8) as u32 % 20,
            3 => 0,
            4 => 15,
            _ => (r >> 8) as u32 % 16,
        };
        if r % 5 == 0 {
            let purpose = match (r >> 4) % 4 {
                0 => TerrainPurpose::Generic,
                1 => TerrainPurpose::Trade,
                2 => TerrainPurpose::Rest,
                _ => TerrainPurpose::Outpost,
            };
            assert_eq!(
                board.set_purpose(id, purpose),
                reference.set_purpose(id, purpose),
                "step {step} set_purpose {id}"
            );
        } else {
            let name = names[(r as usize / 7) % names.len()];
            let capacity = ((r >> 20) % 32) as u32;
            let synthetic = r % 2 == 0;
            board.register_named(id, name, capacity, synthetic);
            reference.register_named(id, name, capacity, synthetic);
        }
        assert_eq!(board.entries(), &reference.entries[..], "step {step}");
        assert_eq!(board.len(), reference.entries.len());
        assert_eq!(board.stats(), reference.stats());
        for probe in [0u32, 1, 15, 63, 900, 1027, 50_000, 50_019, 12_345] {
            assert_eq!(board.entry(probe), reference.entry(probe), "step {step} probe {probe}");
            assert_eq!(board.purpose(probe), reference.purpose(probe));
        }
    }
}

#[test]
fn board_updates_in_place_keeping_the_enumeration_order() {
    let mut board = SimBoard::new();
    board.register(7, "esc_bar_base", 4, false, TerrainPurpose::Trade);
    board.register(3, "army_camp", 6, false, TerrainPurpose::Rest);
    board.register(5, "lx8_point", 2, true, TerrainPurpose::Generic);
    let order: Vec<TerrainId> = board.entries().iter().map(|e| e.terrain).collect();
    assert_eq!(order, vec![7, 3, 5]);

    // Duplicate registration replaces the entry in its slot, never appends.
    board.register(3, "mlz_blokpost", 9, false, TerrainPurpose::Outpost);
    assert_eq!(board.len(), 3);
    let order_after: Vec<TerrainId> = board.entries().iter().map(|e| e.terrain).collect();
    assert_eq!(order_after, order);
    let updated = board.entry(3).unwrap();
    assert_eq!(updated.name, "mlz_blokpost");
    assert_eq!(updated.capacity, 9);
    assert_eq!(updated.purpose, TerrainPurpose::Outpost);
    assert_eq!(
        board.entries().iter().map(|e| e.name.as_str()).collect::<Vec<_>>(),
        vec!["esc_bar_base", "mlz_blokpost", "lx8_point"]
    );
}

#[test]
fn board_migrates_sparse_ids_into_the_dense_table() {
    let mut board = SimBoard::new();
    // Far id first (goes to the sparse fallback, dense table stays empty).
    board.register(2000, "army_camp", 5, false, TerrainPurpose::Rest);
    // Sequential dense registrations grow the dense table.
    for i in 0..1500u32 {
        board.register_named(i, "lx8_point", 1, false);
    }
    assert_eq!(board.len(), 1501);
    assert_eq!(board.entries()[0].terrain, 2000);
    assert_eq!(board.purpose(2000), TerrainPurpose::Rest);
    // A registration inside the dense slack grows the table past 2000: the
    // sparse id must migrate into the dense table (no second entry).
    board.register_named(2500, "lx8_point", 1, false);
    assert_eq!(board.len(), 1502);
    assert_eq!(board.entries().iter().filter(|e| e.terrain == 2000).count(), 1);
    // Updating the migrated id does not append a duplicate.
    board.register(2000, "esc_bar_base", 7, false, TerrainPurpose::Trade);
    assert_eq!(board.len(), 1502);
    assert_eq!(board.entry(2000).unwrap().purpose, TerrainPurpose::Trade);
    assert_eq!(board.entries().iter().filter(|e| e.terrain == 2000).count(), 1);
    // A huge sparse id never allocates a huge dense table.
    board.register_named(4_000_000, "mlz_blokpost", 3, true);
    assert_eq!(board.len(), 1503);
    assert_eq!(board.purpose(4_000_000), TerrainPurpose::Outpost);
    assert_eq!(board.entry(4_000_000).unwrap().capacity, 3);
    assert_eq!(board.entries().iter().filter(|e| e.terrain == 2000).count(), 1);
}

#[test]
fn board_from_dense_matches_sequential_registration() {
    let entries: Vec<SimBoardEntry> = (0..64u32)
        .map(|i| {
            let name = match i % 4 {
                0 => "esc_bar_base",
                1 => "army_camp",
                2 => "mlz_blokpost",
                _ => "lx8_point",
            };
            SimBoardEntry {
                terrain: i,
                name: name.to_owned(),
                purpose: TerrainPurpose::from_name(name),
                capacity: i % 7,
                synthetic: i % 3 == 0,
            }
        })
        .collect();
    let dense = SimBoard::from_dense(entries.clone());
    let mut registered = SimBoard::new();
    for e in &entries {
        registered.register(e.terrain, &e.name, e.capacity, e.synthetic, e.purpose);
    }
    assert_eq!(dense, registered);
    assert_eq!(dense.entries(), &entries[..]);
    assert_eq!(dense.stats(), registered.stats());
    for e in &entries {
        assert_eq!(dense.entry(e.terrain), Some(e));
        assert_eq!(dense.purpose(e.terrain), e.purpose);
    }
}

#[test]
fn board_from_dense_accepts_an_empty_board() {
    let board = SimBoard::from_dense(Vec::new());
    assert!(board.is_empty());
    assert_eq!(board.stats().terrains, 0);
    assert!(board.entry(0).is_none());
}

#[test]
#[should_panic(expected = "dense terrain ids in order")]
fn board_from_dense_rejects_non_dense_ids() {
    let _ = SimBoard::from_dense(vec![SimBoardEntry {
        terrain: 1,
        name: "esc_bar_base".to_owned(),
        purpose: TerrainPurpose::Trade,
        capacity: 0,
        synthetic: false,
    }]);
}

#[test]
#[should_panic(expected = "dense terrain ids in order")]
fn board_from_dense_rejects_duplicate_ids() {
    let mut entries: Vec<SimBoardEntry> = (0..2u32)
        .map(|i| SimBoardEntry {
            terrain: i,
            name: "lx8_point".to_owned(),
            purpose: TerrainPurpose::Generic,
            capacity: 0,
            synthetic: false,
        })
        .collect();
    entries[1].terrain = 0;
    let _ = SimBoard::from_dense(entries);
}

// ---------------------------------------------------------------------------
// validate: first-owner table vs the old prefix scan
// ---------------------------------------------------------------------------

/// Old quadratic duplicate rule: for each terrain list, the first repeated id.
fn reference_duplicate(lists: &[Vec<u32>]) -> Option<(usize, u32)> {
    for (i, list) in lists.iter().enumerate() {
        for (a, &ia) in list.iter().enumerate() {
            if list[..a].contains(&ia) {
                return Some((i, ia));
            }
        }
    }
    None
}

/// The new stamp table rule (same shape as `validate`).
fn table_duplicate(lists: &[Vec<u32>], squad_count: usize) -> Option<(usize, u32)> {
    let mut listed_by = vec![0u32; squad_count];
    for (i, list) in lists.iter().enumerate() {
        let stamp = i as u32 + 1;
        for &ia in list {
            if listed_by[ia as usize] == stamp {
                return Some((i, ia));
            }
            listed_by[ia as usize] = stamp;
        }
    }
    None
}

#[test]
fn duplicate_rule_matches_the_prefix_scan_exhaustively_on_small_lists() {
    // All lists of length 0..=3 over squad ids 0..4, two terrains.
    fn all_lists() -> Vec<Vec<u32>> {
        let mut out = vec![Vec::new()];
        let mut level = vec![Vec::new()];
        for _ in 0..3 {
            let mut next = Vec::new();
            for list in &level {
                for id in 0..4u32 {
                    let mut l = list.clone();
                    l.push(id);
                    next.push(l);
                }
            }
            out.extend(next.clone());
            level = next;
        }
        out
    }
    let lists = all_lists();
    // 85 lists per terrain; all pairs (85*85 = 7225) plus per-list checks.
    for a in &lists {
        for b in &lists {
            let pair = [a.clone(), b.clone()];
            assert_eq!(
                table_duplicate(&pair, 4),
                reference_duplicate(&pair),
                "{pair:?}"
            );
        }
    }
    // Matches the validator's own duplicate diagnostics on real states.
    for n in [2u32, 3, 4] {
        let world = world_with(n as usize, 1);
        let state = world.export_state();
        assert!(state.validate(world.graph()).is_ok());
        for victim in 0..n - 1 {
            let mut bad = state.clone();
            // Replace the last listed squad by an existing earlier one.
            bad.terrains[0].squads[n as usize - 1] = victim;
            let err = bad.validate(world.graph()).expect_err("duplicate must fail");
            let msg = format!("{err:?}");
            assert!(
                msg.contains(&format!("terrain 0 lists squad {victim} twice")),
                "n={n} victim={victim}: {msg}"
            );
            assert_eq!(
                reference_duplicate(&[bad.terrains[0].squads.clone()]),
                Some((0, victim))
            );
        }
        // Out-of-range squad id keeps its own error.
        let mut bad = state.clone();
        bad.terrains[0].squads[0] = 99;
        let err = bad.validate(world.graph()).expect_err("unknown squad must fail");
        let msg = format!("{err:?}");
        assert!(msg.contains("references squad 99"), "{msg}");
    }
}

#[test]
fn cross_terrain_listing_keeps_the_existing_occupancy_diagnostics() {
    // Two terrains, two squads occupying terrain 0 (one squad each? use 2
    // squads on terrain 0). Listing squad 0 in terrain 1 must still be
    // rejected by the unchanged occupancy checks, not silently accepted.
    let mut world = world_with(2, 2);
    let state = world.export_state();
    world.import_state(&state).unwrap();
    let mut bad = state.clone();
    bad.terrains[0].occupants = 4;
    bad.terrains[1].occupants = 4;
    bad.terrains[0].squads = vec![0, 1];
    bad.terrains[1].squads = vec![0];
    assert!(bad.validate(world.graph()).is_err());
}

// ---------------------------------------------------------------------------
// import_state / import_state_owned
// ---------------------------------------------------------------------------

fn world_with(squads: usize, terrains: usize) -> AlifeWorld {
    let g = GameGraph::from_edges(0, "test", &[[0.0; 3]], &[]).unwrap();
    let mut w = AlifeWorld::new(g, AlifeConfig::default());
    for t in 0..terrains {
        w.add_terrain(TerrainSpec {
            name: if t == 0 { "only".into() } else { "army_camp".into() },
            position: [0.0; 3],
            vertex: 0,
            capacity: squads as u32 * 4,
            synthetic: false,
        });
    }
    for i in 0..squads {
        w.add_squad(SquadSpec {
            faction: if i % 2 == 0 { "stalker" } else { "bandit" }.into(),
            start_vertex: 0,
            member_count: 2,
            speed: 2.0,
        });
    }
    w.tick(1.0);
    w.tick(1.0);
    assert_eq!(w.terrains()[0].squads.len(), squads);
    w
}

#[test]
fn import_state_owned_moves_state_and_rejects_invalid_without_mutation() {
    let mut world = world_with(3, 2);
    let state = world.export_state();
    let before = world.export_state();
    assert_eq!(before, state);

    // Invalid (duplicate squad in the terrain list) leaves the live world
    // untouched, including a runtime purpose override.
    assert!(world.set_terrain_purpose(0, TerrainPurpose::Rest));
    let mut bad = state.clone();
    bad.terrains[0].squads[2] = bad.terrains[0].squads[0];
    let err = world
        .import_state_owned(bad)
        .expect_err("duplicate must be rejected");
    assert!(format!("{err:?}").contains("lists squad"), "{err:?}");
    assert_eq!(world.board().purpose(0), TerrainPurpose::Rest);
    assert_eq!(world.export_state(), before);

    // A valid owned import replaces the state exactly like import_state.
    let mut by_ref = world.clone_for_test();
    world.import_state_owned(state.clone()).unwrap();
    by_ref.import_state(&state).unwrap();
    assert_eq!(world.export_state(), state);
    assert_eq!(by_ref.export_state(), state);
    assert_eq!(world.board().entries(), by_ref.board().entries());
    let board = world.board();
    for t in world.terrains() {
        let e = board.entry(t.id).unwrap();
        assert_eq!(e.name, t.name);
        assert_eq!(e.purpose, TerrainPurpose::from_name(&t.name));
        assert_eq!(e.capacity, t.capacity);
        assert_eq!(e.synthetic, t.synthetic);
    }
}

trait WorldTestExt {
    fn clone_for_test(&self) -> AlifeWorld;
}

impl WorldTestExt for AlifeWorld {
    fn clone_for_test(&self) -> AlifeWorld {
        let g = GameGraph::from_edges(0, "test", &[[0.0; 3]], &[]).unwrap();
        let mut w = AlifeWorld::new(g, self.config().clone());
        w.import_state(&self.export_state()).unwrap();
        w
    }
}

#[test]
fn validate_accepts_the_exported_world_state() {
    for n in [1usize, 4, 16, 64] {
        let world = world_with(n, 2);
        let state: AlifeWorldState = world.export_state();
        state.validate(world.graph()).expect("valid state");
    }
}
