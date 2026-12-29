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
struct Branch {
    checks: Vec<Check>,
    outcome: Outcome,
    effects: Vec<Effect>,
}

#[derive(Clone, Default)]
pub(super) struct Definition {
    rules: Vec<Vec<Branch>>,
    pub(super) init: Vec<Effect>,
    pub(super) complete: Vec<Effect>,
    pub(super) fail: Vec<Effect>,
    pub(super) cancel: Vec<Effect>,
    pub(super) reverse: Vec<Effect>,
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
                "title"
                | "descr"
                | "target"
                | "icon"
                | "prior"
                | "storyline"
                | "dont_send_update_news" => {}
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
                    if rules.insert(index, alternatives(value)?).is_some() {
                        return None;
                    }
                }
                _ => return None,
            }
        }
        if rules.is_empty() || rules.keys().copied().ne(0..rules.len()) {
            return None;
        }
        def.rules = rules.into_values().collect();
        def.complete.extend(reward);
        def.complete.extend(reward_items);
        Some(def)
    }

    pub(super) fn matching(
        &self,
        infos: &BTreeSet<String>,
        inventory: &SharedInventory,
    ) -> Option<(Outcome, &[Effect])> {
        self.rules.iter().find_map(|alternatives| {
            let branch = alternatives
                .iter()
                .find(|branch| branch.checks.iter().all(|c| c.passes(infos, inventory)))?;
            Some((branch.outcome, branch.effects.as_slice()))
        })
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

fn alternatives(mut value: &str) -> Option<Vec<Branch>> {
    let mut branches = Vec::new();
    loop {
        value = value.trim();
        let checks = if let Some(rest) = value.strip_prefix('{') {
            let (conditions, rest) = rest.split_once('}')?;
            value = rest.trim_start();
            let items = tokens(conditions).map(check).collect::<Option<Vec<_>>>()?;
            if items.is_empty() {
                return None;
            }
            items
        } else {
            Vec::new()
        };

        let end = value
            .find(|c: char| c.is_ascii_whitespace() || c == '%' || c == ',')
            .unwrap_or(value.len());
        let outcome = match &value[..end] {
            "complete" => Outcome::Complete,
            "fail" => Outcome::Fail,
            "reversed" => Outcome::Reverse,
            _ => return None,
        };
        value = value[end..].trim_start();
        let actions = if let Some(rest) = value.strip_prefix('%') {
            let (body, rest) = rest.split_once('%')?;
            value = rest.trim_start();
            effect_tokens(body)?
        } else {
            Vec::new()
        };
        branches.push(Branch {
            checks,
            outcome,
            effects: actions,
        });
        if value.is_empty() {
            return Some(branches);
        }
        value = value.strip_prefix(',')?;
    }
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

fn effects(value: &str) -> Option<Vec<Effect>> {
    let value = value.trim();
    if value.is_empty() {
        return Some(Vec::new());
    }
    effect_tokens(value.strip_prefix('%')?.strip_suffix('%')?)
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
