//! Check actual ticket membership over a long factory battle (plan 62 MT4.3).
use super::*;

#[test]
#[ignore = "Requires GWE_ROOT with factory assets"]
fn factory_pending_navigation_stays_in_the_ticket_queue() {
    let mut world = WorldSim::new(&SimConfig {
        root: std::env::var("GWE_ROOT").unwrap(),
        level: "factory".into(),
        agents: 10_000,
        combat: true,
        hz: 60,
        nav_budget_us: 0,
        plan_budget_us: 0,
        ..Default::default()
    })
    .unwrap();
    let mut active = vec![0u8; world.agents.len()];
    let mut oldest = (0, 0, 0);
    let mut issued = vec![None; world.agents.len()];
    let mut current = vec![(0u64, 0u64); world.agents.len()];
    let mut oldest_ticket = 0;
    let mut longest_ready = 0;
    let mut changed_while_pending = 0;
    for tick in 0..3301 {
        world.tick();
        for q in &world.nav_queries {
            issued[q.agent] = Some(tick);
        }
        active.fill(0);
        for &(ticket, i) in &world.nav_tickets {
            if world.agents[i].nav_ticket == ticket {
                active[i] += 1;
            }
        }
        for (i, a) in world.agents.iter().enumerate() {
            if !a.nav_pending || a.removed || !a.combat.alive {
                current[i] = (0, 0);
                continue;
            }
            if current[i].0 != a.nav_ticket {
                changed_while_pending += usize::from(current[i].0 != 0);
                current[i] = (a.nav_ticket, tick);
            }
            let ticket_age = tick - current[i].1;
            oldest_ticket = oldest_ticket.max(ticket_age);
            let eligible_since = a.nav_retry_tick.max(current[i].1);
            longest_ready = longest_ready.max(tick.saturating_sub(eligible_since));
            assert_ne!(a.nav_ticket, 0, "agent {i} tick {tick}");
            assert_eq!(active[i], 1, "agent {i} tick {tick} ticket {} retry {} queued {} dest {:?} attempts {} last_issued {:?}",
                a.nav_ticket, a.nav_retry_tick, a.nav_queued_tick, a.dest_node, a.nav_attempts, issued[i]);
            assert!(a.nav_queued_tick <= tick);
            let age = tick - a.nav_queued_tick;
            if age > oldest.0 {
                oldest = (age, i, a.nav_ticket);
                if age % 100 == 0 {
                    println!(
                        "wait age {age} tick {tick} i {i} ticket {} ticket_age {ticket_age} issued {:?} retry {} attempts {} destination {:?} pos {} speed {} progress_tick {}",
                        a.nav_ticket, issued[i], a.nav_retry_tick, a.nav_attempts, a.dest_node,
                        world.pos_valid[i], a.cur_steps, a.nav_progress_tick
                    );
                }
            }
        }
    }
    println!("oldest age slot ticket {oldest:?}");
    println!("ticket age {oldest_ticket} eligible age {longest_ready} replacements {changed_while_pending}");
    assert!(issued.iter().flatten().any(|&t| t > 3000));
}
