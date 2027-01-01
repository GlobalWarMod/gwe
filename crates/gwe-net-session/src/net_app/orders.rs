//! Only the simulation owner evaluates offers, distances and exchanges.
use super::*;
use gwe_lua_api::{SharedDialogs, SharedInventory};
use gwe_physics::{PhysicsWorld, Vec3};
use gwe_sim::sim::WorldSim;

fn near(sim: &WorldSim, eye: [f32; 3], index: usize) -> Option<f32> {
    if !sim.agent_alive(index) || sim.is_hostile_to_player(index) {
        return None;
    }
    let p = sim.agent_position(index)?;
    let d = (p.x - eye[0]).powi(2) + (p.y - eye[1]).powi(2) + (p.z - eye[2]).powi(2);
    (d <= 16.).then_some(d)
}

fn visible(sim: &WorldSim, eye: [f32; 3], [x, y, z]: [f32; 3]) -> bool {
    [0., 0.45, 0.9].into_iter().any(|dy| {
        let v = [x - eye[0], y + dy - eye[1], z - eye[2]];
        let len = v.iter().map(|n| n * n).sum::<f32>().sqrt();
        if len <= 0.001 {
            return true;
        }
        let hit = sim.physics.cast_ray_world(
            Vec3::new(eye[0], eye[1], eye[2]),
            Vec3::new(v[0], v[1], v[2]),
            len,
        );
        !hit.hit || hit.distance >= len - 0.05
    })
}

fn talk(sim: &WorldSim, book: &SharedDialogs, level: &str, eye: [f32; 3]) -> bool {
    let mut best = None;
    let mut distance = f32::INFINITY;
    for i in 0..sim.agent_count() {
        if let Some(d) = near(sim, eye, i) {
            if d < distance && sim.net_line_of_sight(eye, i) {
                best = Some(i);
                distance = d;
            }
        }
    }
    let Some(i) = best else {
        return false;
    };
    let Some((id, g)) = sim.agent_identity(i) else {
        return false;
    };
    let mut candidates = std::collections::BTreeMap::new();
    for j in 0..sim.agent_count() {
        if i == j || !sim.agent_alive(j) {
            continue;
        }
        if let Some(identity) = sim.agent_identity(j) {
            candidates
                .entry(sim.travel_faction(j).unwrap_or_else(|| "stalker".into()))
                .or_insert(identity);
        }
    }
    let list: Vec<_> = candidates
        .iter()
        .map(|(f, (idx, gen))| (f.as_str(), *idx, *gen))
        .collect();
    book.bind_campaign_giver(
        Some((level, id.into(), g.into())),
        sim.travel_faction(i).as_deref().unwrap_or("stalker"),
        &list,
    );
    book.live_delivery().is_some() && book.open("gwe_dynamic").is_ok()
}

impl NetSession {
    fn sync_order_bag(&self, peer: PeerId, inv: &SharedInventory) -> bool {
        let entries = self.authority().items().peer_inventory(peer);
        if inv.list() == entries {
            return true;
        }
        let next = SharedInventory::empty();
        next.set_money(inv.money());
        for (section, count) in entries {
            if next.try_add(section, *count).is_err() {
                return false;
            }
        }
        next.with_lock(|src| inv.with_lock(|dst| std::mem::swap(src, dst)));
        true
    }

    pub(super) fn tick_orders(&mut self, sim: &mut WorldSim) {
        for (old, new) in self.escort_changes.drain(..) {
            sim.rebind_companions(u32::from(old.raw()), new.map(|p| u32::from(p.raw())));
        }
        if self.order_books.is_empty() && self.order_requests.is_empty() {
            return;
        }
        let now = sim
            .campaign_time()
            .map(|t| u128::from(t.day) * 86_400_000 + u128::from(t.day_ms));
        let level = &self.identity.name;
        let mut changed = Vec::new();
        for (&peer, book) in &self.order_books {
            book.advance_quest_clock(now);
            if book.reconcile_order_actors(level, |id| {
                let i = id as usize;
                let (idx, g) = sim.agent_identity(i)?;
                (id == idx && !sim.agent_removed(i)).then(|| (g, sim.agent_alive(i)))
            }) {
                changed.push(peer);
            }
        }
        for peer in changed {
            self.publish_order(peer, false, true);
        }
        while let Some((peer, revision, action, spawn)) = self.order_requests.pop_front() {
            let valid = peer == PeerId::SERVER || self.clients.iter().any(|c| c.peer == peer);
            if !valid || self.order_root.is_empty() {
                continue;
            }
            let inv = self
                .order_inventories
                .entry(peer)
                .or_insert_with(SharedInventory::empty)
                .clone();
            let book = self
                .order_books
                .entry(peer)
                .or_insert_with(|| self.order_template.fork_order_book(inv.clone()))
                .clone();
            book.advance_quest_clock(now);
            let fresh = self.order_revisions.get(&peer).copied().unwrap_or_default() == revision;
            let position = self
                .server_players()
                .and_then(|s| s.state_of(peer))
                .map(|s| s.position);
            let alive = peer == PeerId::SERVER || self.authority().peer_can_act(peer);
            let mut ok = self.sync_order_bag(peer, &inv);
            // Lua permits more stacks than the dedicated save format. Keep a
            // rollback point only for exchanges which can grow the bag.
            let previous = if ok && fresh && matches!(action, 1 | 11) {
                match book.encode_order_view() {
                    Ok(bytes) => Some(bytes),
                    Err(_) => {
                        ok = false;
                        None
                    }
                }
            } else {
                None
            };
            if action != 12 && ok {
                ok = false;
                if let Some(pos) = position.filter(|p| alive && p.iter().all(|n| n.is_finite())) {
                    let eye = [pos[0], pos[1] + 1.5, pos[2]];
                    ok = match action {
                        10 => talk(sim, &book, &self.identity.name, eye),
                        13 if fresh => spawn.is_some_and(|spawn| {
                            let key = intents::ITEM_KEY_BASE + u64::from(spawn);
                            let items = self.authority().items();
                            let Some(item) = items.item(key) else {
                                return false;
                            };
                            let stacks = items.peer_inventory(peer);
                            if intents::is_grenade(&item.section)
                                || item.section.len() > server_save::MAX_SAVED_STRING_BYTES
                                || (stacks.len() >= server_save::MAX_SAVED_INVENTORY_ENTRIES
                                    && !stacks.iter().any(|(s, _)| s == &item.section))
                            {
                                return false;
                            }
                            if self
                                .wave22c
                                .authority
                                .pickup_item(peer, key, self.server_players.as_ref())
                                .is_err()
                            {
                                return false;
                            }
                            self.campaign_taken(spawn);
                            self.sync_order_bag(peer, &inv)
                        }),
                        11 if fresh => book
                            .collect_reachable_stash(&self.identity.name, pos, |p| {
                                visible(sim, eye, p)
                            })
                            .is_ok_and(|id| id.is_some()),
                        0..=4 | 14 | 15 if fresh => {
                            book.live_delivery().is_some_and(|(_, _, _, _, giver)| {
                                let Some((id, generation)) = giver
                                    .strip_prefix("npc:")
                                    .and_then(|s| s.split_once(':'))
                                    .and_then(|(i, g)| {
                                        Some((i.parse::<u32>().ok()?, g.parse::<u32>().ok()?))
                                    })
                                else {
                                    return false;
                                };
                                let i = id as usize;
                                if sim.agent_identity(i) != Some((id, generation))
                                    || near(sim, eye, i).is_none()
                                    || !sim.net_line_of_sight(eye, i)
                                {
                                    return false;
                                }
                                if action >= 14 {
                                    return sim.set_companion(
                                        u32::from(peer.raw()),
                                        i,
                                        generation,
                                        action == 14,
                                    );
                                }
                                book.select(action as usize)
                                    .is_ok_and(|step| step.actions.iter().all(|(_, ok)| *ok))
                            })
                        }
                        _ => false,
                    };
                }
            }
            if ok && matches!(action, 1 | 11) {
                let stacks = inv.list();
                if stacks.len() > server_save::MAX_SAVED_INVENTORY_ENTRIES
                    || stacks
                        .iter()
                        .any(|(s, _)| s.len() > server_save::MAX_SAVED_STRING_BYTES)
                {
                    ok = false;
                    if let Some(saved) = previous {
                        if let Err(e) = book.apply_order_view(&saved) {
                            log::error!("order rollback failed: {e}");
                        }
                    }
                } else {
                    self.authority_mut()
                        .items_mut()
                        .install_inventory(peer, stacks);
                }
            }
            let open = ok && matches!(action, 10 | 3 | 14 | 15);
            if !open {
                book.set_live_speaker(None);
            }
            let offer = if open {
                book.live_delivery()
                    .and_then(|(_, _, _, _, giver)| {
                        let (i, g) = giver.strip_prefix("npc:")?.split_once(':')?;
                        Some(sim.companion_offer(
                            u32::from(peer.raw()),
                            i.parse().ok()?,
                            g.parse().ok()?,
                        ))
                    })
                    .unwrap_or(0)
            } else {
                0
            };
            let rev = self.order_revisions.entry(peer).or_default();
            *rev = rev.wrapping_add(1);
            self.send_order_offer(peer, open, ok, offer);
        }
    }

    fn publish_order(&mut self, peer: PeerId, open: bool, ok: bool) {
        let rev = self.order_revisions.entry(peer).or_default();
        *rev = rev.wrapping_add(1);
        self.send_order_view(peer, open, ok);
    }
}
