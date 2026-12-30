//! A live giver is a short-lived view binding. Only accepted terms are durable.
use super::*;

use std::collections::VecDeque;

pub(in crate::dialogs) type Offers = VecDeque<Arc<Offer>>;

pub(in crate::dialogs) struct Offer {
    pub(super) level: String,
    target: String,
    task: String,
    item: String,
    count: u32,
    reward: u32,
    kind: &'static str,
    stash: bool,
    repeat_secs: u64,
    prizes: Vec<String>,
}

fn identity(value: &str) -> Option<(u32, u32)> {
    let (a, b) = value.strip_prefix("npc:")?.split_once(':')?;
    Some((a.parse().ok()?, b.parse().ok()?))
}

fn call<'a>(expr: &'a str, name: &str) -> Option<&'a str> {
    Some(expr.split_once(&format!("={name}("))?.1.split_once(')')?.0)
}

fn next_time(now: Option<u128>, seconds: u64) -> Option<u128> {
    now?.checked_add(u128::from(seconds) * 1000)
}

// Terminal records have no expiry effect. Their optional timestamp is the
// earliest campaign time at which this template may be accepted again.
pub(super) fn finish(facts: &mut BTreeSet<String>, record: &str, stage: &str, due: Option<u128>) {
    if !facts.remove(record) {
        return;
    }
    let mut result = with_stage(record, stage);
    if let Some(t) = due {
        result.push_str(&format!("|{t}"));
    }
    facts.insert(result);
}

fn available(facts: &BTreeSet<String>, task: &str, now: Option<u128>) -> bool {
    let mut rows = matching_records(facts, task);
    let Some(record) = rows.next() else {
        return true;
    };
    rows.next().is_none()
        && matches!(fields(record),
       Some(([_, "completed"|"failed"|"cancelled",_,_,"gw_fetch"|"gw_bounty",_,_],Some(due))) if now.is_some_and(|t|t>=due))
}

pub(super) fn requirement(condition: &str) -> Option<(&str, u32)> {
    let (item, count) = condition.rsplit_once(':')?;
    let count = count.parse().ok()?;
    (valid_key(item) && count > 0).then_some((item, count))
}

impl Offer {
    fn record(&self, stage: &str) -> String {
        let condition = if self.kind == "gw_bounty" {
            self.item.clone()
        } else {
            format!("{}:{}", self.item, self.count)
        };
        format!(
            "{PREFIX}{}|{stage}|{}|{}|{}|{condition}|{}",
            self.task, self.level, self.target, self.kind, self.reward
        )
    }

    fn ready(&self, host: &HostState<'_>) -> bool {
        self.active(host.facts)
            && if self.kind == "gw_bounty" {
                self.item.ends_with(":done")
            } else {
                host.item_count(&self.item) >= self.count
            }
    }

    fn active(&self, facts: &BTreeSet<String>) -> bool {
        let mut records = matching_records(facts, &self.task);
        records.next() == Some(&self.record(ACTIVE)) && records.next().is_none()
    }
}

impl SharedDialogs {
    /// Warm shared immutable resources before accepting multiplayer orders.
    pub fn warm_order_catalog(&self, level: &str) {
        self.load_db();
        let mut inner = self.lock();
        Self::prepare_orders(&mut inner, level);
        catalog(&mut inner);
    }

    fn prepare_orders(inner: &mut DialogInner, level: &str) {
        if inner.supplies.is_none() {
            if let Some(root) = inner.root.clone() {
                match dynamic::Catalog::load(&root, &mut inner.stashes) {
                    Ok(data) => inner.supplies = Some(Arc::new(data)),
                    Err(e) => log::warn!("supplies catalog unavailable: {e}"),
                }
            }
        }
        stash::prepare(inner, level);
    }

    /// Bind the latest live speaker selected by the gameplay owner. Changing
    /// identity invalidates the displayed choices before any further exchange.
    pub fn set_live_speaker(&self, speaker: Option<(&str, u64, u64)>) {
        self.bind_supply_giver(speaker, "stalker");
    }

    /// Use the real squad community when the simulation has an ALife binding.
    pub fn bind_supply_giver(&self, speaker: Option<(&str, u64, u64)>, faction: &str) {
        self.bind_campaign_giver(speaker, faction, &[]);
    }

    /// Candidates are living non-story actors from this level, grouped by community.
    pub fn bind_campaign_giver(
        &self,
        speaker: Option<(&str, u64, u64)>,
        faction: &str,
        candidates: &[(&str, u32, u32)],
    ) {
        let mut inner = self.lock();
        if inner.active.as_ref().is_some_and(|a| a.id == "gwe_dynamic") {
            inner.active = None;
        }
        inner.live.clear();
        let Some((level, slot, generation)) = speaker else {
            return;
        };
        if !valid_key(level) {
            return;
        }
        let target = format!("npc:{slot}:{generation}");
        Self::prepare_orders(&mut inner, level);
        // Keep the first offer stable through reopen. A completed cycle changes
        // the seed only when the player is allowed to accept another job.
        let cycle = records(&inner.facts)
            .filter_map(|row| {
                let ([_, _, home, giver, "gw_fetch" | "gw_bounty", _, _], Some(due)) = fields(row)?
                else {
                    return None;
                };
                (home == level
                    && giver == target
                    && inner.quest_timers.now.is_some_and(|now| now >= due))
                .then_some(due as u64)
            })
            .max()
            .unwrap_or_default();
        let seed = slot.wrapping_mul(0x9e3779b97f4a7c15)
            ^ generation
            ^ cycle.wrapping_mul(0x517cc1b727220a95);
        catalog(&mut inner);
        let Some(doc) = inner.quest_catalog.as_ref() else {
            return;
        };
        let mut list = Offers::new();
        // Recreate agreed conditions from the save, never reroll on load.
        for r in records(&inner.facts) {
            let Some(([task, ACTIVE, home, giver, kind, condition, amount], None)) = fields(r)
            else {
                continue;
            };
            if home != level || giver != target {
                continue;
            }
            let (kind, item, count) = match kind {
                "gw_fetch" => {
                    let Some((item, n)) = requirement(condition) else {
                        continue;
                    };
                    ("gw_fetch", item, n)
                }
                "gw_bounty" => ("gw_bounty", condition, 1),
                _ => continue,
            };
            let Ok(reward) = amount.parse() else { continue };
            let section = doc.section(task);
            list.push_back(Arc::new(Offer {
                level: level.into(),
                target: target.clone(),
                task: task.into(),
                kind,
                item: item.into(),
                count,
                reward,
                repeat_secs: section
                    .and_then(|s| s.get("repeat_timeout")?.parse().ok())
                    .unwrap_or(86400),
                stash: section.is_some_and(|s| {
                    s.get("on_complete")
                        .is_some_and(|v| v.contains("=reward_stash(true)"))
                }),
                prizes: section
                    .and_then(|s| s.get("reward_item"))
                    .into_iter()
                    .flat_map(|v| v.split(':'))
                    .map(str::to_owned)
                    .collect(),
            }));
        }
        let now = inner.quest_timers.now;
        let mut blocked = Offers::new();
        let mut add = |offer: Offer| {
            if list.iter().any(|o| o.task == offer.task) {
                return;
            }
            if available(&inner.facts, &offer.task, now) {
                list.push_back(Arc::new(offer));
            } else {
                blocked.push_back(Arc::new(offer));
            }
        };
        if let Some(data) = inner.supplies.as_ref() {
            for d in data.offers(seed, faction) {
                add(Offer {
                    level: level.into(),
                    target: target.clone(),
                    prizes: doc
                        .get(&d.task, "reward_item")
                        .into_iter()
                        .flat_map(|v| v.split(':'))
                        .map(str::to_owned)
                        .collect(),
                    task: d.task,
                    item: d.item,
                    count: d.count,
                    reward: d.reward,
                    kind: "gw_fetch",
                    repeat_secs: d.repeat_secs,
                    stash: d.stash,
                });
            }
        }
        for def in doc.sections().iter().filter(|s| {
            s.name.starts_with("simulation_task_")
                && s.get("status_functor") == Some("bounty_task")
                && s.get("precondition") == Some("true")
        }) {
            if !def
                .get("sim_communities")
                .is_some_and(|v| v.split(',').any(|f| f.trim() == faction))
            {
                continue;
            }
            let Some(args) = def
                .get("on_init")
                .and_then(|v| call(v, "on_init_bounty_hunt"))
            else {
                continue;
            };
            let Some((_, id, generation)) = candidates.iter().find(|(f, id, _)| {
                u64::from(*id) != slot && args.split(':').skip(1).any(|s| s == *f)
            }) else {
                continue;
            };
            let effects = def.get("on_complete").unwrap_or_default();
            let reward = match call(effects, "reward_random_money") {
                Some(range) => {
                    let Some((lo, hi)) = range
                        .split_once(':')
                        .and_then(|(a, b)| Some((a.parse::<u32>().ok()?, b.parse::<u32>().ok()?)))
                    else {
                        continue;
                    };
                    if hi < lo || hi > i32::MAX as u32 {
                        continue;
                    }
                    lo + (seed as u32) % (hi - lo + 1)
                }
                None => 0,
            };
            let prizes: Vec<_> = def
                .get("reward_item")
                .into_iter()
                .flat_map(|v| v.split(':'))
                .map(str::to_owned)
                .collect();
            if prizes.is_empty() && reward == 0 {
                continue;
            }
            add(Offer {
                level: level.into(),
                target: target.clone(),
                task: def.name.clone(),
                kind: "gw_bounty",
                item: format!("npc:{id}:{generation}"),
                count: 1,
                reward,
                prizes,
                stash: effects.contains("=reward_stash(true)"),
                repeat_secs: def
                    .get("repeat_timeout")
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(86400),
            });
        }
        if list.is_empty() {
            list = blocked;
        }
        inner.live = list;
    }

    /// Observe confirmed deaths only. Missing slots can be offline. A different
    /// generation is not proof of a kill and must never pay a bounty.
    pub fn observe_quest_actors(
        &self,
        level: &str,
        mut lookup: impl FnMut(u32) -> Option<(u32, bool)>,
    ) {
        self.update_quest_actors(level, |id, _| lookup(id));
    }

    /// Return whether a server must publish a new personal journal.
    pub fn reconcile_order_actors(
        &self,
        level: &str,
        mut lookup: impl FnMut(u32) -> Option<(u32, bool)>,
    ) -> bool {
        self.update_quest_actors(level, |id, _| lookup(id))
    }

    /// Apply confirmed deaths even if the slot has since been reused.
    pub fn observe_quest_actor_deaths(&self, level: &str, deaths: &[(u32, u32)]) {
        if !deaths.is_empty() {
            let deaths: std::collections::BTreeSet<_> = deaths.iter().copied().collect();
            self.update_quest_actors(level, |id, generation| {
                deaths.contains(&(id, generation)).then_some((generation, false))
            });
        }
    }

    fn update_quest_actors(
        &self,
        level: &str,
        mut lookup: impl FnMut(u32, u32) -> Option<(u32, bool)>,
    ) -> bool {
        let mut inner = self.lock();
        let mut changes = Vec::new();
        for r in records(&inner.facts) {
            let Some(([task, ACTIVE, home, giver, kind, condition, _], None)) = fields(r) else {
                continue;
            };
            if home != level || !matches!(kind, "gw_fetch" | "gw_bounty") {
                continue;
            }
            let Some((id, generation)) = identity(giver) else {
                continue;
            };
            let failed = lookup(id, generation).is_some_and(|(g, alive)| !alive || g != generation);
            let mut lost = failed;
            if !lost && kind == "gw_bounty" && !condition.ends_with(":done") {
                if let Some((id, generation)) = identity(condition) {
                    if let Some((g, alive)) = lookup(id, generation) {
                        lost = g != generation;
                        if !lost && !alive {
                            changes.push((
                                r.clone(),
                                Some(r.replace(
                                    &format!("|{condition}|"),
                                    &format!("|{condition}:done|"),
                                )),
                                0,
                            ));
                        }
                    }
                }
            }
            if lost {
                let secs = inner
                    .quest_catalog
                    .as_ref()
                    .and_then(|doc| doc.get(task, "repeat_timeout")?.parse().ok())
                    .unwrap_or(86400);
                changes.push((r.clone(), None, secs));
            }
        }
        if changes.is_empty() {
            return false;
        }
        let now = inner.quest_timers.now;
        for (old, new, secs) in changes {
            if let Some(row) = new {
                inner.facts.remove(&old);
                inner.facts.insert(row);
            } else {
                finish(&mut inner.facts, &old, "failed", next_time(now, secs));
            }
        }
        inner.live.clear();
        if inner.active.as_ref().is_some_and(|a| a.id == "gwe_dynamic") {
            inner.active = None;
        }
        true
    }

    /// Localization key from the original item section.
    pub fn supply_label(&self, item: &str) -> Option<String> {
        self.lock()
            .supplies
            .as_ref()?
            .label(item)
            .map(str::to_owned)
    }

    /// Return durable supply requirements without depending on an open panel.
    pub fn delivery_requirement(&self, id: &str) -> Option<(String, u32)> {
        let inner = self.lock();
        let mut rows = matching_records(&inner.facts, id);
        let ([_, _, _, _, "gw_fetch", value, _], _) = fields(rows.next()?)? else {
            return None;
        };
        if rows.next().is_some() {
            return None;
        }
        let (item, count) = requirement(value)?;
        Some((item.into(), count))
    }

    /// Item payouts of the currently displayed job.
    pub fn live_prizes(&self) -> Vec<String> {
        self.lock()
            .live
            .front()
            .map(|o| o.prizes.clone())
            .unwrap_or_default()
    }

    /// The current speaker's offer for the dialogue caption, before or after acceptance.
    pub fn live_delivery(&self) -> Option<(String, String, u32, u32, String)> {
        let inner = self.lock();
        let o = inner.live.front()?;
        Some((
            o.task.clone(),
            o.item.clone(),
            o.count,
            o.reward,
            o.target.clone(),
        ))
    }
}

pub(in crate::dialogs) fn handles(name: &str) -> bool {
    matches!(
        name,
        "gw_fetch.accept" | "gw_fetch.deliver" | "gw_fetch.next" | "gw_fetch.cancel"
    )
}
pub(in crate::dialogs) fn predicate(
    host: &HostState<'_>,
    name: &str,
    args: &[&str],
) -> Option<bool> {
    let o = host.live.front();
    let pass = match name {
        "gw_fetch.available" => o.is_some_and(|o| available(host.facts, &o.task, host.now)),
        "gw_fetch.ready" => o.is_some_and(|o| o.ready(host)),
        "gw_fetch.active" => o.is_some_and(|o| o.active(host.facts)),
        "gw_fetch.more" => host.live.len() > 1,
        _ => return None,
    };
    Some(args.is_empty() && pass)
}
pub(in crate::dialogs) fn apply(host: &mut HostState<'_>, name: &str, args: &[&str]) -> bool {
    let Some(o) = host.live.front().cloned() else {
        return false;
    };
    if !args.is_empty()
        || o.count == 0
        || o.reward > i32::MAX as u32
        || !valid_key(&o.task)
        || !valid_key(&o.item)
    {
        return false;
    }
    match name {
        "gw_fetch.next" if host.live.len() > 1 => {
            host.live.rotate_left(1);
            true
        }
        "gw_fetch.accept" if available(host.facts, &o.task, host.now) => {
            let old = matching_records(host.facts, &o.task).next().cloned();
            if let Some(old) = old {
                host.facts.remove(&old);
            }
            host.facts.insert(o.record(ACTIVE))
        }
        "gw_fetch.cancel" if o.active(host.facts) => {
            finish(
                host.facts,
                &o.record(ACTIVE),
                "cancelled",
                next_time(host.now, o.repeat_secs),
            );
            true
        }
        "gw_fetch.deliver" if o.ready(host) => {
            if o.kind == "gw_fetch" && !host.take_item(&o.item, o.count) {
                return false;
            }
            if !host.add_money(o.reward.into())
                || !o.prizes.iter().all(|item| host.give_item(item, 1))
            {
                return false;
            }
            let seed = o
                .task
                .bytes()
                .chain(o.target.bytes())
                .fold(host.now.unwrap_or_default() as u64, |acc, byte| {
                    acc.wrapping_mul(16777619) ^ u64::from(byte)
                });
            if o.stash && !stash::reward(host, &o.level, seed) {
                return false;
            }
            finish(
                host.facts,
                &o.record(ACTIVE),
                "completed",
                next_time(host.now, o.repeat_secs),
            );
            true
        }
        _ => false,
    }
}

include!("order_view.rs");
