//! Persistent, level-bound caches. Selection precedes the transaction commit,
//! so rollback cannot consume a cache or reroll its contents.
use super::*;

const PREFIX: &str = "@gwe/stash/1/";

pub(in crate::dialogs) fn reward(host: &mut HostState<'_>, level: &str, seed: u64) -> bool {
    let pick = seed.wrapping_mul(0x9e3779b97f4a7c15).rotate_left(17);
    if pick % 100 >= 50 {
        return true;
    }
    let supplies = [
        "bandage",
        "medkit",
        "antirad",
        "energy_drink",
        "conserva",
        "bread",
    ];
    let item = supplies[(pick >> 8) as usize % supplies.len()];
    let bonus = if (pick >> 16) % 100 < 35 {
        match (pick >> 28) % 6 {
            0..=2 => "itm_repairkit_tier_1",
            3..=4 => "itm_repairkit_tier_2",
            _ => "itm_repairkit_tier_3",
        }
    } else {
        "-"
    };
    host.facts
        .insert(format!("{PREFIX}{level}|{seed}|{item}|{bonus}"))
}

fn pending<'a>(host: &'a HostState<'_>) -> Option<&'a String> {
    let level = &host.live.front()?.level;
    let prefix = format!("{PREFIX}{level}|");
    host.facts
        .range(prefix.clone()..)
        .next()
        .filter(|v| v.starts_with(&prefix))
}
pub(in crate::dialogs) fn predicate(
    host: &HostState<'_>,
    name: &str,
    args: &[&str],
) -> Option<bool> {
    (name == "gw_stash.available").then(|| args.is_empty() && pending(host).is_some())
}
pub(in crate::dialogs) fn handles(name: &str) -> bool {
    name == "gw_stash.claim"
}
pub(in crate::dialogs) fn apply(host: &mut HostState<'_>, name: &str, args: &[&str]) -> bool {
    if !handles(name) || !args.is_empty() {
        return false;
    }
    let Some(row) = pending(host).cloned() else {
        return false;
    };
    let mut parts = row.split('|').skip(2);
    let (Some(item), Some(bonus), None) = (parts.next(), parts.next(), parts.next()) else {
        return false;
    };
    host.give_item(item, 1) && (bonus == "-" || host.give_item(bonus, 1)) && host.facts.remove(&row)
}
