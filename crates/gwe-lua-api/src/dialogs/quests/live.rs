//! A live giver is a short-lived view binding. Only accepted terms are durable.
use super::*;

pub(in crate::dialogs) struct Offer {
    level: String,
    target: String,
    task: String,
    item: String,
    count: u32,
    reward: u32,
}

pub(super) fn requirement(condition: &str) -> Option<(&str, u32)> {
    let (item, count) = condition.rsplit_once(':')?;
    let count = count.parse().ok()?;
    (valid_key(item) && count > 0).then_some((item, count))
}

impl Offer {
    fn record(&self, stage: &str) -> String {
        format!(
            "{PREFIX}{}|{stage}|{}|{}|gw_fetch|{}:{}|{}",
            self.task, self.level, self.target, self.item, self.count, self.reward
        )
    }

    fn active(&self, facts: &BTreeSet<String>) -> bool {
        let mut records = matching_records(facts, &self.task);
        records.next() == Some(&self.record(ACTIVE)) && records.next().is_none()
    }
}

impl SharedDialogs {
    /// Bind the latest live speaker selected by the gameplay owner. Changing
    /// identity invalidates the displayed choices before any further exchange.
    pub fn set_live_speaker(&self, speaker: Option<(&str, u64, u64)>) {
        self.bind_supply_giver(speaker, "stalker");
    }

    /// Use the real squad community when the simulation has an ALife binding.
    pub fn bind_supply_giver(&self, speaker: Option<(&str, u64, u64)>, faction: &str) {
        let mut inner = self.lock();
        if let (Some((level, slot, generation)), Some(old)) = (speaker, inner.live.as_ref()) {
            if old.level == level && old.target == format!("npc:{slot}:{generation}") {
                return;
            }
        }
        if inner.active.as_ref().is_some_and(|a| a.id == "gwe_dynamic") {
            inner.active = None;
        }
        inner.live = None;
        let Some((level, slot, generation)) = speaker else {
            return;
        };
        if !valid_key(level) {
            return;
        }
        let target = format!("npc:{slot}:{generation}");
        if inner.supplies.is_none() {
            if let Some(root) = inner.root.as_deref() {
                match dynamic::Catalog::load(root) {
                    Ok(data) => inner.supplies = Some(data),
                    Err(e) => log::warn!("supplies catalog unavailable: {e}"),
                }
            }
        }
        let seed = slot.wrapping_mul(0x9e3779b97f4a7c15) ^ generation;
        // Restore the exact agreed terms, even if the current data pack changed.
        let saved = records(&inner.facts).find_map(|r| {
            let ([task, ACTIVE, home, giver, "gw_fetch", condition, reward], None) = fields(r)?
            else {
                return None;
            };
            if home != level || giver != target {
                return None;
            }
            let (item, count) = requirement(condition)?;
            Some(Offer {
                level: level.into(),
                target: target.clone(),
                task: task.into(),
                item: item.into(),
                count,
                reward: reward.parse().ok()?,
            })
        });
        if saved.is_some() {
            inner.live = saved;
            return;
        }
        let Some(catalog) = inner.supplies.as_ref() else {
            return;
        };
        let delivery = match catalog.resolve(seed, faction) {
            Ok(value) => value,
            Err(error) => {
                log::warn!("dynamic task unavailable: {error}");
                return;
            }
        };
        inner.live = Some(Offer {
            level: level.into(),
            target,
            task: delivery.task,
            item: delivery.item,
            count: delivery.count,
            reward: delivery.reward,
        });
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

    /// The current speaker's offer for the dialogue caption, before or after acceptance.
    pub fn live_delivery(&self) -> Option<(String, String, u32, u32, String)> {
        let inner = self.lock();
        let o = inner.live.as_ref()?;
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
    matches!(name, "gw_fetch.accept" | "gw_fetch.deliver")
}

pub(in crate::dialogs) fn predicate(
    host: &HostState<'_>,
    name: &str,
    args: &[&str],
) -> Option<bool> {
    if !matches!(name, "gw_fetch.available" | "gw_fetch.ready") {
        return None;
    }
    Some(
        args.is_empty()
            && host.live.is_some_and(|o| {
                if name == "gw_fetch.available" {
                    matching_records(host.facts, &o.task).next().is_none()
                } else {
                    o.active(host.facts) && host.item_count(&o.item) >= o.count
                }
            }),
    )
}

pub(in crate::dialogs) fn apply(host: &mut HostState<'_>, name: &str, args: &[&str]) -> bool {
    let Some(o) = host.live else {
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
        "gw_fetch.accept" => {
            matching_records(host.facts, &o.task).next().is_none()
                && host.facts.insert(o.record(ACTIVE))
        }
        "gw_fetch.deliver" => {
            o.active(host.facts)
                && host.take_item(&o.item, o.count)
                && host.add_money(o.reward.into())
                && host.facts.remove(&o.record(ACTIVE))
                && host.facts.insert(o.record("completed"))
        }
        _ => false,
    }
}
