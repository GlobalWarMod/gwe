use super::*;
use gwe_assets::ltx::LtxSection;
use std::path::Path;

#[derive(Debug, PartialEq, Eq)]
pub(super) struct Delivery {
    pub task: String,
    pub item: String,
    pub count: u32,
    pub reward: u32,
    pub repeat_secs: u64,
    pub stash: bool,
}

const SUPPLIES: &str = "setup_supplies_fetch_task";
const GENERIC: &str = "setup_generic_fetch_task";
const ARTEFACT: &str = "setup_artefact_fetch_task";
const WEAPON: &str = "setup_weapon_fetch_task";

pub(in crate::dialogs) struct Catalog {
    pub(super) tasks: LtxDocument,
    pools: BTreeMap<&'static str, Vec<String>>,
    items: BTreeMap<String, (Option<u32>, String)>,
}

impl Catalog {
    pub(super) fn load(path: &Path, stashes: &mut stash::Catalog) -> Result<Self, String> {
        let root = AssetRoot::open(path).map_err(|e| e.to_string())?;
        let tasks = LtxDocument::load(&root, "configs/misc/tasks/tm_dynamic.ltx")
            .map_err(|e| e.to_string())?;
        let source = root
            .read_text("scripts/xr_effects/main.lua")
            .map_err(|e| e.to_string())?;
        let system = LtxDocument::load(&root, "configs/system.ltx").map_err(|e| e.to_string())?;
        stashes.prepare_data(&root, &system);
        Ok(Self::from_sources(tasks, &source, &system))
    }

    fn from_sources(tasks: LtxDocument, source: &str, system: &LtxDocument) -> Self {
        let pools: BTreeMap<_, _> = [(SUPPLIES, "itms"), (ARTEFACT, "arts"), (WEAPON, "itm")]
            .into_iter()
            .map(|(function, list)| (function, lua_pool(source, function, list)))
            .collect();
        let generic_items = tasks.sections().iter().filter_map(|def| {
            let (function, _, args) = fetch(def)?;
            if function != GENERIC {
                return None;
            }
            let (_, items) = args.split_once(':')?;
            Some(items.split(':').map(str::trim))
        });
        let items = pools
            .values()
            .flatten()
            .map(String::as_str)
            .chain(generic_items.flatten())
            .chain(
                tasks
                    .sections()
                    .iter()
                    .filter_map(|def| def.get("reward_item"))
                    .flat_map(|list| list.split(':').map(str::trim)),
            )
            .filter(|item| valid_key(item))
            .filter_map(|item| {
                let section = system.section(item)?;
                let cost = section.get("cost").and_then(|v| v.parse().ok());
                let label = section.get("inv_name").unwrap_or(item);
                Some((item.to_owned(), (cost, label.to_owned())))
            })
            .collect();
        Self {
            tasks,
            pools,
            items,
        }
    }

    pub(super) fn label(&self, item: &str) -> Option<&str> {
        self.items.get(item).map(|p| p.1.as_str())
    }

    pub(super) fn resolve(&self, seed: u64, faction: &str) -> Result<Delivery, String> {
        self.deliveries(seed, faction, true)
            .next()
            .ok_or_else(|| format!("no supported supplies task for {faction}"))
    }

    pub(super) fn offers(&self, seed: u64, faction: &str) -> Vec<Delivery> {
        self.deliveries(seed, faction, true)
            .chain(self.deliveries(seed, faction, false))
            .collect()
    }

    fn deliveries<'a>(
        &'a self,
        seed: u64,
        faction: &'a str,
        supplies: bool,
    ) -> impl Iterator<Item = Delivery> + 'a {
        self.tasks.sections().iter().filter_map(move |def| {
            if def.get("precondition") != Some("true")
                || def.get("status_functor") != Some("actor_has_fetch_item")
                || !def
                    .get("sim_communities")
                    .is_some_and(|v| v.split(',').any(|f| f.trim().eq_ignore_ascii_case(faction)))
            {
                return None;
            }
            let (function, key, args) = fetch(def)?;
            if (function == SUPPLIES) != supplies {
                return None;
            }
            self.delivery(def, seed, function, key, args)
        })
    }

    fn delivery(
        &self,
        def: &LtxSection,
        seed: u64,
        function: &str,
        key: &str,
        args: &str,
    ) -> Option<Delivery> {
        let (min, max, candidates): (u32, u32, Vec<&str>) = match function {
            SUPPLIES => {
                let (min, max) = args.split_once(':')?;
                (
                    min.trim().parse().ok()?,
                    max.trim().parse().ok()?,
                    self.pools
                        .get(function)?
                        .iter()
                        .map(String::as_str)
                        .collect(),
                )
            }
            GENERIC => {
                let (count, items) = args.split_once(':')?;
                let count = count.trim().parse().ok()?;
                (count, count, items.split(':').map(str::trim).collect())
            }
            ARTEFACT | WEAPON if args.is_empty() => (
                1,
                1,
                self.pools
                    .get(function)?
                    .iter()
                    .map(String::as_str)
                    .collect(),
            ),
            _ => return None,
        };
        if min == 0 || max < min {
            return None;
        }
        let complete = def.get("on_complete")?;
        let payout = complete.split_once("=reward_item_cost_mult_and_remove(");
        let multiplier = match payout {
            Some((_, tail)) => {
                let (arguments, _) = tail.split_once(')')?;
                let mut arguments = arguments.split(':').map(str::trim);
                if arguments.next()? != key {
                    return None;
                }
                Some(arguments.next()?.parse::<f64>().ok()?)
            }
            None if function == ARTEFACT => None,
            None => return None,
        };
        let items: Vec<_> = candidates
            .into_iter()
            .filter_map(|item| {
                let cost = self.items.get(item)?.0;
                let reward = match multiplier {
                    Some(amount) => {
                        let reward = (amount * f64::from(cost?)).floor();
                        if !(1.0..=f64::from(i32::MAX)).contains(&reward) {
                            return None;
                        }
                        reward as u32
                    }
                    None => 0,
                };
                Some((item, reward))
            })
            .collect();
        if items.is_empty() {
            return None;
        }
        let (item, reward) = items[(seed % items.len() as u64) as usize];
        Some(Delivery {
            task: def.name.clone(),
            item: item.to_owned(),
            count: min + (seed >> 32) as u32 % (max - min + 1),
            reward,
            repeat_secs: def
                .get("repeat_timeout")
                .and_then(|v| v.parse().ok())
                .unwrap_or(0),
            stash: complete.contains("=reward_stash("),
        })
    }
}

fn lua_pool(source: &str, function: &str, list: &str) -> Vec<String> {
    let Some(body) = source
        .split_once(&format!("function {function}("))
        .map(|(_, rest)| rest)
    else {
        return Vec::new();
    };
    let body = body.split("\nfunction ").next().unwrap_or(body);
    let Some((list, _)) = body
        .split_once(&format!("local {list} = {{"))
        .and_then(|(_, rest)| rest.split_once('}'))
    else {
        return Vec::new();
    };
    list.split(',')
        .filter_map(|value| value.trim().strip_prefix('"')?.strip_suffix('"'))
        .filter(|item| valid_key(item))
        .map(str::to_owned)
        .collect()
}

fn fetch(def: &LtxSection) -> Option<(&str, &str, &str)> {
    let expression = def
        .get("fetch_func")?
        .strip_prefix("%=")?
        .strip_suffix(")%")?;
    let (function, arguments) = expression.split_once('(')?;
    let (key, args) = arguments.split_once(':').unwrap_or((arguments, ""));
    Some((function, key.trim(), args))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> Catalog {
        let tasks = LtxDocument::parse(
            r#"
[meat]
sim_communities = stalker, bandit
precondition = true
status_functor = actor_has_fetch_item
repeat_timeout = 86400
fetch_func = %=setup_generic_fetch_task(fetch_meat:6:missing:mutant_part_dog_meat)%
reward_item = ammo_bonus:ammo_bonus
on_complete = %=reward_item_cost_mult_and_remove(fetch_meat:6:6) =reward_stash(true)%

[supplies]
sim_communities = stalker
precondition = true
status_functor = actor_has_fetch_item
repeat_timeout = 86400
fetch_func = %=setup_supplies_fetch_task(fetch_supplies:1:4)%
on_complete = %=reward_item_cost_mult_and_remove(fetch_supplies:2.5) =remove_fetch_item(fetch_supplies)%

[artefact]
sim_communities = stalker
precondition = true
status_functor = actor_has_fetch_item
fetch_func = %=setup_artefact_fetch_task(fetch_artefact)%
on_complete = %=complete_task_inc_goodwill(50:stalker) =remove_fetch_item(fetch_artefact) =reward_stash(true)%

[weapon]
sim_communities = stalker
precondition = true
status_functor = actor_has_fetch_item
fetch_func = %=setup_weapon_fetch_task(fetch_weapon)%
on_complete = %=reward_item_cost_mult_and_remove(fetch_weapon:1.5) =reward_stash(true)%

[unavailable]:supplies
precondition = false

[bounty]:supplies
status_functor = bounty_task
"#,
        );
        let source = r#"
function setup_supplies_fetch_task(actor, npc, p)
    local itms = { "bandage" }
end
function setup_artefact_fetch_task(actor, npc, p)
    local arts = { "af_medusa" }
end
function setup_weapon_fetch_task(actor, npc, p)
    local itm = { "wpn_rg-6" }
end
"#;
        let system = LtxDocument::parse(
            r#"
[bandage]
cost = 11
inv_name = st_bandage
[ammo_bonus]
inv_name = ammo-bonus
[mutant_part_dog_meat]
cost = 20
[af_medusa]
inv_name = st_af_medusa
[wpn_rg-6]
cost = 101
inv_name = st_wpn_rg-6
"#,
        );
        Catalog::from_sources(tasks, source, &system)
    }

    #[test]
    fn offers_include_each_eligible_fetch_family_and_keep_supplies_first() {
        let catalog = fixture();
        assert_eq!(catalog.label("ammo_bonus"), Some("ammo-bonus"));
        let seed = 2 << 32;
        let offers = catalog.offers(seed, "Stalker");
        let terms: Vec<_> = offers
            .iter()
            .map(|o| {
                (
                    o.task.as_str(),
                    o.item.as_str(),
                    o.count,
                    o.reward,
                    o.repeat_secs,
                    o.stash,
                )
            })
            .collect();
        assert_eq!(
            terms,
            [
                ("supplies", "bandage", 3, 27, 86_400, false),
                ("meat", "mutant_part_dog_meat", 6, 120, 86_400, true),
                ("artefact", "af_medusa", 1, 0, 0, true),
                ("weapon", "wpn_rg-6", 1, 151, 0, true),
            ]
        );
        assert_eq!(catalog.resolve(seed, "stalker").as_ref(), Ok(&offers[0]));
        assert_eq!(catalog.label("af_medusa"), Some("st_af_medusa"));
        assert_eq!(catalog.label("wpn_rg-6"), Some("st_wpn_rg-6"));
    }

    #[test]
    fn a_faction_can_offer_fetch_jobs_without_a_supply_job() {
        let catalog = fixture();
        let offers = catalog.offers(0, "bandit");
        assert_eq!(offers.len(), 1);
        assert_eq!(offers[0].task, "meat");
        assert!(catalog.offers(0, "army").is_empty());
        assert!(catalog.resolve(0, "bandit").is_err());
    }
}
