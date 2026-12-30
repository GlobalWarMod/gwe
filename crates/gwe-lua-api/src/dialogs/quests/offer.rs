//! XML offers run inside the same staged exchange as the rest of the reply.
//! Never re-enter SharedDialogs or invoke Lua while the locks are held.
use super::*;

const ACCEPT: &str = "gwe_offer.accept_item";
const RETURN: &str = "gwe_offer.deliver";

pub(in crate::dialogs) fn handles(name: &str) -> bool {
    matches!(name, ACCEPT | RETURN)
}

pub(in crate::dialogs) fn predicate(
    host: &HostState<'_>,
    name: &str,
    args: &[&str],
) -> Option<bool> {
    match (name, args) {
        ("gwe_offer.available", [id]) => {
            Some(valid_key(id) && matching_records(host.facts, id).next().is_none())
        }
        ("gwe_offer.missing", [id]) => {
            Some(active_item(host, id).is_some_and(|(_, item, _)| host.item_count(item) == 0))
        }
        ("gwe_offer.ready", [id]) => {
            Some(active_item(host, id).is_some_and(|(_, item, _)| host.item_count(item) > 0))
        }
        _ => None,
    }
}

// Timed and catalog tasks need additional checks in quest_finish.
fn active_item<'a>(host: &'a HostState<'_>, id: &str) -> Option<(&'a str, &'a str, &'a str)> {
    if !valid_key(id) {
        return None;
    }
    let mut records = matching_records(host.facts, id);
    let record = records.next()?;
    if records.next().is_some() {
        return None;
    }
    let ([_, ACTIVE, _, _, "item", item, reward], None) = fields(record)? else {
        return None;
    };
    Some((record, item, reward))
}

pub(in crate::dialogs) fn apply(host: &mut HostState<'_>, name: &str, args: &[&str]) -> bool {
    match (name, args) {
        (ACCEPT, [id, level, target, item, amount]) => {
            if !args[..4].iter().all(|v| valid_key(v))
                || matching_records(host.facts, id).next().is_some()
            {
                return false;
            }
            let Ok(reward) = amount.parse::<u32>() else {
                return false;
            };
            reward <= i32::MAX as u32
                && host.facts.insert(format!(
                    "{PREFIX}{id}|active|{level}|{target}|item|{item}|{reward}"
                ))
        }
        (RETURN, [id]) => {
            let Some((record, item, reward)) = active_item(host, id) else {
                return false;
            };
            let (record, item, reward) = (record.to_owned(), item.to_owned(), reward.to_owned());
            if settle(host, "item", &item, &reward).is_err() {
                return false;
            }
            host.facts.remove(&record);
            host.facts.insert(with_stage(&record, "completed"))
        }
        _ => false,
    }
}
