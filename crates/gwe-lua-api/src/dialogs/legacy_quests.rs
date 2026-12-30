use super::quests::valid_key;
use super::{BTreeMap, BTreeSet, DialogHost, HostState, SharedInventory};

#[derive(Clone, Debug)]
enum Check {
    Info(String, bool),
    Item(String, u32, bool),
}

impl Check {
    fn passes(&self, infos: &BTreeSet<String>, inventory: &SharedInventory) -> bool {
        match self {
            Self::Info(id, expected) => infos.contains(id) == *expected,
            Self::Item(section, count, expected) => {
                (inventory.count(section) >= *count) == *expected
            }
        }
    }
}

#[derive(Clone, Debug)]
pub(super) enum Effect {
    Info(String, bool),
    Money(i64),
    RemoveItem(String, u32),
    GiveItem(String, u32),
}

impl Effect {
    pub(super) fn apply(&self, host: &mut HostState<'_>) -> Result<(), String> {
        match self {
            Self::Info(id, on) => host.set_info(id, *on),
            Self::Money(amount) if host.add_money(*amount) => {}
            Self::RemoveItem(section, count) if host.take_item(section, *count) => {}
            Self::GiveItem(section, count) if host.give_item(section, *count) => {}
            _ => return Err(format!("quest effect refused: {self:?}")),
        }
        Ok(())
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Outcome {
    Complete,
    Fail,
    Reverse,
}

#[derive(Clone)]
struct Branch<T> {
    checks: Vec<Check>,
    value: T,
}

fn select<'a, T>(
    alternatives: &'a [Branch<T>],
    infos: &BTreeSet<String>,
    inventory: &SharedInventory,
) -> Option<&'a T> {
    alternatives
        .iter()
        .find(|branch| branch.checks.iter().all(|c| c.passes(infos, inventory)))
        .map(|branch| &branch.value)
}

#[derive(Clone, Default)]
pub(super) struct StageEffects(Vec<Branch<Vec<Effect>>>);

impl StageEffects {
    pub(super) fn apply(&self, host: &mut HostState<'_>) -> Result<(), String> {
        if let Some(effects) = select(&self.0, host.infos, host.inventory) {
            for effect in effects {
                effect.apply(host)?;
            }
        }
        Ok(())
    }
}

#[derive(Clone, Default)]
pub(super) struct Definition {
    rules: Vec<Vec<Branch<(Outcome, Vec<Effect>)>>>,
    pub(super) init: StageEffects,
    pub(super) complete: StageEffects,
    pub(super) fail: StageEffects,
    pub(super) cancel: StageEffects,
    pub(super) reverse: StageEffects,
    pub(super) rewards: Vec<Effect>,
    title: Vec<Branch<String>>,
    descr: Vec<Branch<String>>,
    target: Vec<Branch<String>>,
}

impl Definition {
    pub(super) fn parse(section: &gwe_assets::ltx::LtxSection) -> Option<Self> {
        if !valid_key(&section.name) {
            return None;
        }
        let mut def = Self::default();
        let mut rules = BTreeMap::new();
        let mut reward = None;
        let mut reward_items = Vec::new();
        for (key, value) in section.items() {
            match key.to_ascii_lowercase().as_str() {
                "title" => def.title = projection(value)?,
                "descr" => def.descr = projection(value)?,
                "target" => def.target = projection(value)?,
                "icon" | "prior" | "storyline" | "dont_send_update_news" => {}
                "on_init" => def.init = effects(value)?,
                "on_complete" => def.complete = effects(value)?,
                "on_fail" => def.fail = effects(value)?,
                "on_cancel" => def.cancel = effects(value)?,
                "on_reversed" => def.reverse = effects(value)?,
                "reward_money" => reward = Some(Effect::Money(money(value)?)),
                "reward_item" => {
                    for section in value.split(',') {
                        reward_items.push(Effect::GiveItem(id(section.trim())?.into(), 1));
                    }
                }
                name if name.starts_with("condlist_") => {
                    let index: usize = name.strip_prefix("condlist_")?.parse().ok()?;
                    if rules.insert(index, branches(value, status)?).is_some() {
                        return None;
                    }
                }
                _ => return None,
            }
        }
        if rules.is_empty()
            || rules.keys().copied().ne(0..rules.len())
            || rules.values().any(Vec::is_empty)
        {
            return None;
        }
        def.rules = rules.into_values().collect();
        def.rewards.extend(reward);
        def.rewards.extend(reward_items);
        Some(def)
    }

    pub(super) fn matching(
        &self,
        infos: &BTreeSet<String>,
        inventory: &SharedInventory,
    ) -> Option<(Outcome, &[Effect])> {
        self.rules.iter().find_map(|alternatives| {
            let (outcome, effects) = select(alternatives, infos, inventory)?;
            Some((*outcome, effects.as_slice()))
        })
    }

    pub(super) fn project(
        &self,
        field: &str,
        infos: &BTreeSet<String>,
        inventory: &SharedInventory,
    ) -> Option<&str> {
        let options = match field {
            "title" => &self.title,
            "descr" => &self.descr,
            "target" => &self.target,
            _ => return None,
        };
        select(options, infos, inventory)
            .map(String::as_str)
            .filter(|value| !matches!(*value, "nil" | "never"))
    }

    pub(super) fn has_target(&self) -> bool {
        !self.target.is_empty()
    }
}

// LtxDocument removes unquoted whitespace. A prefix starts the next
// flag or call, except within the argument list of the current call.
fn tokens(mut input: &str) -> impl Iterator<Item = &str> {
    std::iter::from_fn(move || {
        input = input.trim_start();
        if input.is_empty() {
            return None;
        }
        let mut inside = false;
        let mut end = input.len();
        for (i, c) in input.char_indices() {
            match c {
                '(' => inside = true,
                ')' => inside = false,
                '+' | '-' | '=' | '!' if !inside && i > 0 => {
                    end = i;
                    break;
                }
                _ => {}
            }
        }
        let (token, rest) = input.split_at(end);
        input = rest;
        Some(token.trim_end())
    })
}

fn branches<T>(
    value: &str,
    decode: impl Fn(&str, Option<&str>) -> Option<T>,
) -> Option<Vec<Branch<T>>> {
    let mut branches = Vec::new();
    if value.trim().is_empty() {
        return Some(branches);
    }
    let mut matched_unconditionally = false;
    for raw in value.split(',') {
        let mut raw = raw.trim();
        let conditions = if let Some(rest) = raw.strip_prefix('{') {
            let (conditions, rest) = rest.split_once('}')?;
            if conditions.trim().is_empty() {
                return None;
            }
            raw = rest.trim();
            Some(conditions)
        } else {
            None
        };
        let (result, actions) = if let Some((result, actions)) = raw.split_once('%') {
            (result.trim_end(), Some(actions.strip_suffix('%')?))
        } else {
            (raw, None)
        };
        // X-Ray returns after the first matching branch, even for an
        // effects-only branch. Later alternatives are unreachable.
        if !matched_unconditionally {
            let checks = match conditions {
                Some(conditions) => tokens(conditions).map(check).collect::<Option<Vec<_>>>()?,
                None => Vec::new(),
            };
            branches.push(Branch {
                checks,
                value: decode(result, actions)?,
            });
            matched_unconditionally = conditions.is_none();
        }
    }
    Some(branches)
}

fn status(result: &str, actions: Option<&str>) -> Option<(Outcome, Vec<Effect>)> {
    let outcome = match result {
        "complete" => Outcome::Complete,
        "fail" => Outcome::Fail,
        "reversed" => Outcome::Reverse,
        _ => return None,
    };
    Some((outcome, effect_tokens(actions.unwrap_or_default())?))
}

fn projection(value: &str) -> Option<Vec<Branch<String>>> {
    branches(value, |key, actions| {
        if actions.is_some() {
            return None;
        }
        Some(id(key)?.into())
    })
}

fn id(value: &str) -> Option<&str> {
    (valid_key(value)
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_'))
    .then_some(value)
}

fn flag(value: &str) -> Option<(String, bool)> {
    let (name, enabled) = value
        .strip_prefix('+')
        .map(|s| (s, true))
        .or_else(|| value.strip_prefix('-').map(|s| (s, false)))?;
    Some((id(name)?.into(), enabled))
}

fn call(value: &str) -> Option<(&str, &str)> {
    let (name, args) = value.split_once('(')?;
    Some((name, args.strip_suffix(')')?))
}

fn item(value: &str) -> Option<(String, u32)> {
    let (section, count) = match value.split_once(':') {
        Some((section, count)) => (section, count.parse().ok()?),
        None => (value, 1),
    };
    (count != 0).then_some((id(section)?.into(), count))
}

fn check(value: &str) -> Option<Check> {
    if let Some((id, expected)) = flag(value) {
        return Some(Check::Info(id, expected));
    }
    let (call_text, expected) = value
        .strip_prefix('=')
        .map(|s| (s, true))
        .or_else(|| value.strip_prefix('!').map(|s| (s, false)))?;
    let (name, args) = call(call_text)?;
    match name {
        "actor_has_item" if !args.contains(':') => {}
        "actor_has_item_count" if args.contains(':') => {}
        _ => return None,
    }
    let (section, count) = item(args)?;
    Some(Check::Item(section, count, expected))
}

fn money(value: &str) -> Option<i64> {
    let amount = value.trim().parse::<i32>().ok()?;
    (amount >= 0).then_some(i64::from(amount))
}

fn effects(value: &str) -> Option<StageEffects> {
    Some(StageEffects(branches(value, |result, body| {
        if !result.is_empty() {
            return None;
        }
        effect_tokens(body?)
    })?))
}

fn effect_tokens(body: &str) -> Option<Vec<Effect>> {
    tokens(body)
        .map(|value| {
            if let Some((id, enabled)) = flag(value) {
                return Some(Effect::Info(id, enabled));
            }
            let (name, args) = call(value.strip_prefix('=')?)?;
            match name {
                "reward_money" => Some(Effect::Money(money(args)?)),
                "remove_item" => {
                    let (section, count) = item(args)?;
                    Some(Effect::RemoveItem(section, count))
                }
                _ => None,
            }
        })
        .collect()
}
