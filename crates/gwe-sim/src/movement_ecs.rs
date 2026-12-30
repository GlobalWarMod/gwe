//! Write disjoint chunks of the ECS motion columns in the simulation pool.
use super::*;

pub(super) struct MotionBlock {
    stats: PhysicsTick,
    history: [u64; 4],
    skipped: [u64; CROWD_CHUNK.div_ceil(64)],
}

// The dense table has the same order as the batch only until an ECS
// move or a despawn swaps a row. Check the entire slice before writing.
// The general path handles missing components and reordered slots.
pub(super) fn store_dense<T: Send>(
    world: &mut World,
    entities: &[Entity],
    outcomes: &[CharacterMoveOutcome],
    writes: &mut [MotionWrite],
    pt: &mut PhysicsTick,
    pending: &mut Vec<usize>,
    partial: &mut Vec<MotionBlock>,
    agents: &mut [T],
    history: impl Fn(usize, &mut [T], &mut [MotionWrite]) -> [u64; 4] + Send + Sync,
) -> Option<[u64; 4]> {
    use bevy_ecs::change_detection::ContiguousMut;

    let n = outcomes.len();
    let mut query = world.query::<(Entity, &mut Position, &mut Velocity)>();
    let Ok(mut tables) = query.contiguous_iter_mut(world) else {
        return None;
    };
    let Some((ids, positions, velocities)) = tables.find(|(ids, _, _)| !ids.is_empty()) else {
        return None;
    };
    if agents.len() < n || ids.get(..n) != Some(&entities[..n]) {
        return None;
    }

    // Mark only successful grounded writes below. DerefMut on a whole
    // column would also mark failed and airborne moves as changed.
    let (positions, mut pos_ticks) = ContiguousMut::bypass_change_detection_split(positions);
    let (velocities, mut vel_ticks) = ContiguousMut::bypass_change_detection_split(velocities);
    positions[..n]
        .par_chunks_mut(CROWD_CHUNK)
        .zip(velocities[..n].par_chunks_mut(CROWD_CHUNK))
        .zip(outcomes.par_chunks(CROWD_CHUNK))
        .zip(writes[..n].par_chunks_mut(CROWD_CHUNK))
        .zip(agents[..n].par_chunks_mut(CROWD_CHUNK))
        .enumerate()
        .map(|(chunk, ((((positions, velocities), results), rows), agents))| {
            let _z = gwe_profiler::tracy_zone!(rayon, "worker/sim/movement_ecs");
            let mut stats = PhysicsTick::default();
            let mut skipped = [0u64; CROWD_CHUNK.div_ceil(64)];
            for (i, (((pos, vel), out), row)) in positions
                .iter_mut()
                .zip(velocities)
                .zip(results)
                .zip(&mut *rows)
                .enumerate()
            {
                if stats.record_grounded(out) {
                    let old = pos.0;
                    *row = MotionWrite::Written(Vec3::new(old.x, old.y, old.z));
                    pos.0 = cv(out.position);
                    vel.0 = cv(out.velocity);
                } else {
                    skipped[i / 64] |= 1 << (i % 64);
                }
            }
            drop(_z);
            // Commit history while the block's successful writes are hot.
            // No other block can read these slots until the batch joins.
            let history = history(chunk, agents, rows);
            MotionBlock { stats, skipped, history }
        })
        .collect_into_vec(partial);

    // Indexed collection keeps resnap order and the overflow sentinel
    // deterministic. A settled crowd normally has just one changed run.
    pending.clear();
    let mut start = 0;
    let mut mark = |end: usize| {
        if start < end {
            let range = start as u32..end as u32;
            pos_ticks
                .reborrow()
                .slice(range.clone())
                .mark_all_as_changed();
            vel_ticks.reborrow().slice(range).mark_all_as_changed();
        }
        start = end + 1;
    };
    let mut total = [0; 4];
    for (chunk, MotionBlock { stats, skipped, history }) in partial.drain(..).enumerate() {
        for (sum, count) in total.iter_mut().zip(history) {
            *sum += count;
        }
        pt.moved += stats.moved;
        pt.grounded += stats.grounded;
        pt.collisions += stats.collisions;
        pt.colliding += stats.colliding;
        for (word, mut bits) in skipped.into_iter().enumerate() {
            while bits != 0 {
                let i = chunk * CROWD_CHUNK + word * 64 + bits.trailing_zeros() as usize;
                bits &= bits - 1;
                mark(i);
                if outcomes[i].error.is_none() && pending.len() <= RESNAP_LIST_LIMIT {
                    pending.push(i);
                }
            }
        }
    }
    mark(n);
    Some(total)
}

#[cfg(test)]
mod tests {
    use super::*;
    use gwe_physics::PhysicsError;

    fn batch(n: usize) -> (World, Vec<Entity>, Vec<CharacterMoveOutcome>) {
        let mut world = World::new();
        let mut entities = Vec::new();
        let mut outcomes = Vec::new();
        for i in 0..n {
            entities.push(
                world
                    .spawn((Position(CVec3::new(i as f32, 0., 0.)), Velocity(CVEC_ZERO)))
                    .id(),
            );
            let mut out = CharacterMoveOutcome::failed(
                CharacterId(i as u32),
                Vec3::new(0., 2., i as f32),
                PhysicsError::InvalidArgument("test"),
            );
            if i % 127 != 0 {
                out.error = None;
            }
            out.velocity = Vec3::new(3., 0., 0.);
            out.translation = Vec3::new(0., 1., 0.);
            out.collision_count = (i % 3) as u32;
            out.grounded = i % 3 != 1;
            outcomes.push(out);
        }
        world.clear_trackers();
        (world, entities, outcomes)
    }

    #[test]
    fn dense_writes_match_ordered_stats_and_only_mark_grounded_rows() {
        let mut blocks = Vec::new();
        for n in [2 * CROWD_CHUNK + 65, 65, CROWD_CHUNK] {
            let (mut reference, slots, outcomes) = batch(n);
            let mut original = vec![MotionWrite::Deferred; n];
            let mut expected = PhysicsTick::default();
            let mut waiting = Vec::new();
            store_grounded(
                &mut reference,
                &slots,
                &outcomes,
                &mut original,
                &mut expected,
                &mut waiting,
            );
            assert!(waiting.len() <= RESNAP_LIST_LIMIT + 1);
            let (mut world, entities, _) = batch(n);
            let mut rows = vec![MotionWrite::Deferred; n];
            let mut stats = PhysicsTick::default();
            let mut pending = vec![usize::MAX];
            let mut visits = vec![0usize; n];
            let totals = store_dense(
                &mut world,
                &entities,
                &outcomes,
                &mut rows,
                &mut stats,
                &mut pending,
                &mut blocks,
                &mut visits,
                |chunk, visits, rows| {
                    for (i, v) in visits.iter_mut().enumerate() {
                        *v = chunk * CROWD_CHUNK + i + 1;
                    }
                    let ok = rows.iter().filter(|w| matches!(w, MotionWrite::Written(_))).count();
                    [ok as u64, visits.len() as u64, 1, 0]
                },
            );
            assert_eq!(totals, Some([stats.grounded, n as u64, n.div_ceil(CROWD_CHUNK) as u64, 0]));
            assert!(visits.into_iter().eq(1..=n));
            assert_eq!(waiting, pending);
            assert_eq!(stats.moved, expected.moved);
            assert_eq!(stats.grounded, expected.grounded);
            assert_eq!(stats.collisions, expected.collisions);
            assert_eq!(stats.colliding, expected.colliding);
            for (i, &id) in entities.iter().enumerate() {
                let entity = world.entity(id);
                let changed = outcomes[i].grounded && outcomes[i].error.is_none();
                assert_eq!(entity.get_ref::<Position>().unwrap().is_changed(), changed);
                assert_eq!(entity.get_ref::<Velocity>().unwrap().is_changed(), changed);
                assert_eq!(
                    entity.get::<Position>().unwrap().0,
                    reference.get::<Position>(slots[i]).unwrap().0
                );
                assert_eq!(
                    entity.get::<Velocity>().unwrap().0,
                    reference.get::<Velocity>(slots[i]).unwrap().0
                );
                match (original[i], rows[i]) {
                    (MotionWrite::Written(a), MotionWrite::Written(b)) => assert_eq!(a, b),
                    (MotionWrite::Deferred, MotionWrite::Deferred) => {}
                    _ => panic!("motion mismatch at {i}"),
                }
            }
        }
    }

    #[test]
    fn reordered_tail_falls_back_before_any_column_is_changed() {
        let n = CROWD_CHUNK + 3;
        let (mut world, mut entities, outcomes) = batch(n);
        entities.swap(n - 1, n - 2);
        let mut rows = vec![MotionWrite::Deferred; n];
        let mut pending = vec![123];
        assert!(store_dense(
            &mut world,
            &entities,
            &outcomes,
            &mut rows,
            &mut PhysicsTick::default(),
            &mut pending,
            &mut Vec::new(),
            &mut vec![(); n],
            |_, _, _| panic!("history must not run on a reordered table"),
        ).is_none());
        assert_eq!(pending, [123]);
        assert!(rows.iter().all(|r| matches!(r, MotionWrite::Deferred)));
        assert_eq!(
            world
                .query_filtered::<Entity, Changed<Position>>()
                .iter(&world)
                .count(),
            0
        );
        assert_eq!(
            world
                .query_filtered::<Entity, Changed<Velocity>>()
                .iter(&world)
                .count(),
            0
        );
    }
}
