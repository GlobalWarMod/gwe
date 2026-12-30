use super::*;
use std::path::Path;
pub(super) struct Delivery {
    pub task: String,
    pub item: String,
    pub count: u32,
    pub reward: u32,
}
pub(in crate::dialogs) struct Catalog {
    tasks: LtxDocument,
    items: Vec<String>,
    prices: BTreeMap<String, (u32, String)>,
}
impl Catalog {
    pub(super) fn load(path: &Path) -> Result<Self, String> {
        let root = AssetRoot::open(path).map_err(|e| e.to_string())?;
        let tasks = LtxDocument::load(&root, "configs/misc/tasks/tm_dynamic.ltx")
            .map_err(|e| e.to_string())?;
        let src = std::fs::read_to_string(path.join("gamedata/scripts/xr_effects/main.lua"))
            .map_err(|e| e.to_string())?;
        let list = src
            .split_once("function setup_supplies_fetch_task(")
            .and_then(|(_, v)| v.split_once("local itms = {"))
            .and_then(|(_, v)| v.split_once('}'))
            .ok_or("no supplies")?
            .0;
        let items: Vec<_> = list
            .split(',')
            .map(|s| s.trim().trim_matches('"'))
            .filter(|v| valid_key(v))
            .map(str::to_owned)
            .collect();
        if items.is_empty() {
            return Err("empty supplies".into());
        }
        let system = LtxDocument::load(&root, "configs/system.ltx").map_err(|e| e.to_string())?;
        let mut prices = BTreeMap::new();
        for item in &items {
            if let Some(section) = system.section(item) {
                if let Some(cost) = section
                    .get("cost")
                    .and_then(|v| v.parse::<u32>().ok())
                    .filter(|v| *v > 0)
                {
                    prices.insert(
                        item.clone(),
                        (cost, section.get("inv_name").unwrap_or(item).to_owned()),
                    );
                }
            }
        }
        let items: Vec<_> = items
            .into_iter()
            .filter(|item| prices.contains_key(item))
            .collect();
        if items.is_empty() {
            return Err("no priced supplies".into());
        }
        Ok(Self {
            tasks,
            items,
            prices,
        })
    }
    pub(super) fn label(&self, item: &str) -> Option<&str> {
        self.prices.get(item).map(|p| p.1.as_str())
    }
    pub(super) fn resolve(&self, seed: u64, faction: &str) -> Result<Delivery, String> {
        let def = self
            .tasks
            .sections()
            .iter()
            .find(|def| {
                def.get("sim_communities")
                    .is_some_and(|v| v.split(',').any(|f| f.trim().eq_ignore_ascii_case(faction)))
                    && def.get("precondition") == Some("true")
                    && def.get("status_functor") == Some("actor_has_fetch_item")
                    && def
                        .get("fetch_func")
                        .is_some_and(|f| f.starts_with("%=setup_supplies_fetch_task("))
            })
            .ok_or_else(|| format!("no supported supplies task for {faction}"))?;
        let task = &def.name;
        let args = def
            .get("fetch_func")
            .and_then(|v| v.strip_prefix("%=setup_supplies_fetch_task("))
            .and_then(|v| v.strip_suffix(")%"))
            .ok_or("bad fetch function")?;
        let mut args = args.split(':');
        let key = args.next().ok_or("missing variable")?;
        let min = args
            .next()
            .and_then(|v| v.parse::<u32>().ok())
            .ok_or("missing min")?;
        let max = args
            .next()
            .and_then(|v| v.parse::<u32>().ok())
            .ok_or("missing max")?;
        if min == 0 || max < min {
            return Err("invalid count".into());
        }
        let amount = def
            .get("on_complete")
            .and_then(|s| s.split_once(&format!("reward_item_cost_mult_and_remove({key}:")))
            .and_then(|(_, v)| v.split_once(')'))
            .and_then(|(v, _)| v.parse::<f64>().ok())
            .ok_or("missing payout")?;
        let item = &self.items[seed as usize % self.items.len()];
        let cost = self.prices.get(item).ok_or("missing price")?.0;
        let reward = (amount * f64::from(cost)).floor();
        if !(1.0..=f64::from(i32::MAX)).contains(&reward) {
            return Err("invalid payout".into());
        }
        Ok(Delivery {
            task: task.clone(),
            item: item.clone(),
            count: min + (seed >> 32) as u32 % (max - min + 1),
            reward: reward as u32,
        })
    }
}
