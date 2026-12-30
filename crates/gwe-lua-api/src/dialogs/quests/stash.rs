//! Quest caches use the level spawn identity and durable inventory facts.
use super::*;
use gwe_alife::spawn::SpawnFile;

const LEGACY_PREFIX: &str = "@gwe/stash/1/";
const PREFIX: &str = "@gwe/stash/2/";
const REACH_SQUARED: f32 = 2.0 * 2.0;

#[derive(Default, Clone)]
pub(in crate::dialogs) struct Catalog {
    level: String,
    boxes: BTreeMap<u32, [f32; 3]>,
    data: Option<Arc<Data>>,
}

impl Catalog {
    // Reuse the expanded system.ltx while building dynamic offers.
    pub(super) fn prepare_data(&mut self, root: &AssetRoot, system: &LtxDocument) {
        if self.data.is_none() {
            match Data::load(root, system) {
                Ok(data) => self.data = Some(Arc::new(data)),
                Err(e) => log::warn!("quest stash data unavailable: {e}"),
            }
        }
    }

    pub(in crate::dialogs) fn invalidate_level(&mut self) {
        self.level.clear();
        self.boxes.clear();
    }
}

#[derive(Default)]
struct Data {
    box_classes: BTreeSet<String>,
    loot: Vec<Loot>,
    repair_kits: BTreeSet<String>,
}

struct Loot {
    section: String,
    cost: f32,
    consumable: bool,
    gear: bool,
    outfit: bool,
}

impl Data {
    fn load(root: &AssetRoot, ini: &LtxDocument) -> Result<Self, String> {
        let exclusions = LtxDocument::load(root, "configs/plugins/coc_treasure_manager.ltx")
            .map_err(|e| e.to_string())?;
        let exclusions = exclusions.section("ignore_sections");
        let mut data = Self::default();
        for section in ini.sections() {
            let item = &section.name;
            let class = section.get("class").unwrap_or("");
            if class == "S_INVBOX" || class == "O_INVBOX" {
                data.box_classes.insert(item.clone());
            }
            if matches!(
                item.as_str(),
                "itm_repairkit_tier_1" | "itm_repairkit_tier_2" | "itm_repairkit_tier_3"
            ) {
                data.repair_kits.insert(item.clone());
            }
            let Some(cost) = section.get("cost").and_then(|v| v.parse::<f32>().ok()) else {
                continue;
            };
            let enabled = |key, default| {
                section.get(key).map_or(default, |v| {
                    v == "1" || v.eq_ignore_ascii_case("true") || v.eq_ignore_ascii_case("on")
                })
            };
            if !cost.is_finite()
                || cost <= 0.0
                || !valid_key(item)
                || item.contains(':')
                || item.contains("mp_")
                || exclusions.is_some_and(|s| s.get(item).is_some())
                || section.get("cform").is_none()
                || !enabled("can_trade", true)
                || enabled("quest_item", false)
                || !section
                    .get("inv_name")
                    .is_some_and(|name| !name.is_empty() && name != "default")
            {
                continue;
            }
            let weapon = class.contains("WP_");
            let outfit =
                !weapon && matches!(class, "EQU_STLK" | "E_STLK" | "EQU_HLMET" | "E_HLMET");
            data.loot.push(Loot {
                section: item.clone(),
                cost,
                consumable: matches!(class, "S_FOOD" | "II_FOOD"),
                gear: weapon || outfit,
                outfit,
            });
        }
        data.loot
            .sort_by(|a, b| a.cost.total_cmp(&b.cost).then(a.section.cmp(&b.section)));
        Ok(data)
    }

    fn roll(&self, roll: &mut Roll) -> BTreeMap<&str, u32> {
        let mut loot = BTreeMap::new();
        if roll.next(100) < 35 {
            let kit = match roll.next(6) {
                0..=2 => "itm_repairkit_tier_1",
                3..=4 => "itm_repairkit_tier_2",
                _ => "itm_repairkit_tier_3",
            };
            if self.repair_kits.contains(kit) {
                loot.insert(kit, 1);
            }
        }
        let mut budget = 80 + roll.next(51) as i32;
        let reverse = roll.next(2) == 1;
        let mut gear = false;
        for index in 0..self.loot.len() {
            let entry = &self.loot[if reverse {
                self.loot.len() - index - 1
            } else {
                index
            }];
            // As in coc_treasure_manager, only the first gear entry gets a roll.
            if entry.gear && std::mem::replace(&mut gear, true) {
                continue;
            }
            let (chance, weight) = match entry.cost {
                cost if cost <= 500.0 => (25, 40),
                cost if cost <= 1_000.0 => (15, 50),
                cost if cost <= 3_000.0 => (10, if entry.outfit { 55 } else { 45 }),
                cost if cost <= 5_000.0 => (8, if entry.outfit { 60 } else { 50 }),
                cost if cost <= 10_000.0 => (1, 90),
                cost if cost <= 15_000.0 => (1, 100),
                cost if cost <= 20_000.0 => (1, 110),
                _ => (1, 120),
            };
            if budget >= weight {
                let attempts = if entry.consumable && entry.cost <= 1_000.0 {
                    1 + roll.next(4)
                } else {
                    1
                };
                for _ in 0..attempts {
                    if roll.next(100) < chance {
                        *loot.entry(entry.section.as_str()).or_default() += 1;
                        budget -= weight;
                    }
                }
            }
            if budget <= 0 {
                break;
            }
        }
        loot
    }
}

struct Roll(u64);

impl Roll {
    fn next(&mut self, bound: u64) -> u64 {
        self.0 = self.0.wrapping_add(0x9e3779b97f4a7c15);
        let mut value = self.0;
        value = (value ^ (value >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
        value = (value ^ (value >> 27)).wrapping_mul(0x94d049bb133111eb);
        (value ^ (value >> 31)) % bound
    }
}

fn rows<'a>(facts: &'a BTreeSet<String>, prefix: &'a str) -> impl Iterator<Item = &'a str> {
    facts
        .range(prefix.to_owned()..)
        .take_while(move |r| r.starts_with(prefix))
        .map(String::as_str)
}

fn entry_prefix(level: &str, spawn_id: u32) -> String {
    format!("{PREFIX}{level}|{spawn_id}|")
}

fn select_box(
    boxes: &BTreeMap<u32, [f32; 3]>,
    facts: &BTreeSet<String>,
    level: &str,
    roll: &mut Roll,
) -> Option<u32> {
    let free: Vec<_> = boxes
        .keys()
        .copied()
        .filter(|id| rows(facts, &entry_prefix(level, *id)).next().is_none())
        .collect();
    (!free.is_empty()).then(|| free[roll.next(free.len() as u64) as usize])
}

fn insert(facts: &mut BTreeSet<String>, level: &str, id: u32, loot: BTreeMap<&str, u32>) -> bool {
    let payload: Vec<_> = loot
        .into_iter()
        .map(|(item, count)| format!("{item}:{count}"))
        .collect();
    facts.insert(entry_prefix(level, id) + "pending|" + &payload.join("|"))
}

pub(in crate::dialogs) fn reward(host: &mut HostState<'_>, level: &str, seed: u64) -> bool {
    let pick = seed.wrapping_mul(0x9e3779b97f4a7c15).rotate_left(17);
    if pick % 100 >= 50 || host.stashes.level != level {
        return true;
    }
    let mut roll = Roll(pick);
    let Some(id) = select_box(&host.stashes.boxes, host.facts, level, &mut roll) else {
        return true;
    };
    let Some(data) = &host.stashes.data else {
        return true;
    };
    let loot = data.roll(&mut roll);
    loot.is_empty() || insert(host.facts, level, id, loot)
}

pub(in crate::dialogs) fn prepare(inner: &mut DialogInner, level: &str) {
    if inner.stashes.level == level || !valid_key(level) {
        return;
    }
    inner.stashes.level = level.to_owned();
    inner.stashes.boxes.clear();
    let Some(root) = inner.root.as_ref() else {
        return;
    };
    let result = (|| {
        let root = AssetRoot::open(root).map_err(|e| e.to_string())?;
        if inner.stashes.data.is_none() {
            let ini = LtxDocument::load(&root, "configs/system.ltx").map_err(|e| e.to_string())?;
            inner.stashes.data = Some(Arc::new(Data::load(&root, &ini)?));
        }
        let bytes = root
            .read(&format!("levels/{level}/level.spawn"))
            .map_err(|e| e.to_string())?;
        let spawn = SpawnFile::parse_level_spawn(&bytes).map_err(|e| e.to_string())?;
        let data = inner.stashes.data.as_ref().unwrap();
        inner.stashes.boxes = spawn
            .objects
            .into_iter()
            .filter(|o| {
                data.box_classes.contains(&o.section) && o.position.iter().all(|v| v.is_finite())
            })
            .map(|o| (o.spawn_id, o.position))
            .collect();
        Ok::<_, String>(())
    })();
    if let Err(error) = result {
        log::debug!("quest stashes on {level}: {error}");
    }
    migrate(inner, level);
}

// Old saves retain their exact loot and receive a physical location when the
// level is prepared. Leave unassigned rewards available for later migration.
fn migrate(inner: &mut DialogInner, level: &str) {
    let prefix = format!("{LEGACY_PREFIX}{level}|");
    let records: Vec<_> = rows(&inner.facts, &prefix).map(str::to_owned).collect();
    for record in records {
        let mut parts = record[prefix.len()..].split('|');
        let (Some(seed), Some(item), Some(bonus), None) =
            (parts.next(), parts.next(), parts.next(), parts.next())
        else {
            continue;
        };
        let Ok(seed) = seed.parse() else { continue };
        if !valid_key(item) || !valid_key(bonus) || item.contains(':') || bonus.contains(':') {
            continue;
        }
        let Some(id) = select_box(&inner.stashes.boxes, &inner.facts, level, &mut Roll(seed))
        else {
            break;
        };
        let mut loot = BTreeMap::from([(item, 1)]);
        if bonus != "-" {
            *loot.entry(bonus).or_default() += 1;
        }
        if insert(&mut inner.facts, level, id, loot) {
            inner.facts.remove(&record);
        }
    }
}

fn pending<'a>(facts: &'a BTreeSet<String>, level: &str, id: u32) -> Option<&'a str> {
    let prefix = entry_prefix(level, id);
    let mut matches = facts
        .range(prefix.clone()..)
        .take_while(|r| r.starts_with(&prefix));
    let record = matches.next()?;
    if matches.next().is_some() || !record[prefix.len()..].starts_with("pending|") {
        return None;
    }
    Some(record)
}

pub(in crate::dialogs) fn predicate(name: &str) -> Option<bool> {
    // Older installed dialogue XML must never grant the physical cache.
    (name == "gw_stash.available").then_some(false)
}

pub(in crate::dialogs) fn handles(name: &str) -> bool {
    name == "gw_stash.claim"
}

fn has_records(facts: &BTreeSet<String>, level: &str) -> bool {
    valid_key(level)
        && [PREFIX, LEGACY_PREFIX]
            .into_iter()
            .any(|version| rows(facts, &format!("{version}{level}|")).next().is_some())
}
impl SharedDialogs {
    /// Pending quest stash positions from the actual level spawn.
    pub fn pending_stashes(&self, level: &str) -> Vec<(u32, [f32; 3])> {
        let mut inner = self.lock();
        if !has_records(&inner.facts, level) {
            return Vec::new();
        }
        prepare(&mut inner, level);
        if inner.stashes.level != level {
            return Vec::new();
        }
        inner
            .stashes
            .boxes
            .iter()
            .filter(|(id, _)| pending(&inner.facts, level, **id).is_some())
            .map(|(id, pos)| (*id, *pos))
            .collect()
    }

    /// Collect from the nearest pending box within two metres on this level.
    /// The caller supplies the current local player's world position.
    pub fn collect_nearby_stash(
        &self,
        level: &str,
        position: [f32; 3],
    ) -> Result<Option<u32>, String> {
        self.collect_reachable_stash(level, position, |_| true)
    }

    /// Check world geometry only for reward boxes in reach. The predicate
    /// runs under the journal lock and must never call back into dialogs.
    pub fn collect_reachable_stash(
        &self,
        level: &str,
        position: [f32; 3],
        visible: impl Fn([f32; 3]) -> bool,
    ) -> Result<Option<u32>, String> {
        let mut inner = self.lock();
        if !has_records(&inner.facts, level) {
            return Ok(None);
        }
        prepare(&mut inner, level);
        if inner.stashes.level != level {
            return Ok(None);
        }
        let candidate = inner
            .stashes
            .boxes
            .iter()
            .filter_map(|(&id, pos)| {
                let distance: f32 = pos.iter().zip(position).map(|(a, b)| (a - b).powi(2)).sum();
                if !(distance <= REACH_SQUARED) {
                    return None;
                }
                let row = pending(&inner.facts, level, id)?;
                visible(*pos).then_some((distance, id, row))
            })
            .min_by(|a, b| a.0.total_cmp(&b.0).then(a.1.cmp(&b.1)));
        let Some((_, id, row)) = candidate else {
            return Ok(None);
        };
        let row = row.to_owned();
        inner.transact(None, &BTreeMap::new(), |host| {
            let prefix = entry_prefix(level, id);
            for item in row[prefix.len() + "pending|".len()..].split('|') {
                let (section, count) = live::requirement(item).ok_or("invalid stash loot")?;
                if !host.give_item(section, count) {
                    return Err(format!("could not collect {section} from stash {id}"));
                }
            }
            host.facts.remove(&row);
            host.facts.insert(prefix + "claimed");
            Ok(Some(id))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stash_claim_rolls_back_and_keeps_stable_spawn_id() {
        let dialogs = SharedDialogs::empty();
        let inventory = {
            let mut inner = dialogs.lock();
            inner.stashes.level = "factory".into();
            inner.stashes.boxes.insert(24, [10.0, 0.0, 20.0]);
            inner.stashes.boxes.insert(25, [100.0, 0.0, 20.0]);
            assert!(insert(
                &mut inner.facts,
                "factory",
                24,
                BTreeMap::from([("bandage", 2), ("medkit", 1)]),
            ));
            inner.inventory.clone()
        };
        assert_eq!(
            dialogs.collect_reachable_stash("factory", [10.0, 0.0, 20.0], |_| false).unwrap(),
            None
        );
        inventory.add("medkit", u32::MAX);
        assert!(dialogs
            .collect_nearby_stash("factory", [10.0, 0.0, 20.0])
            .is_err());
        assert_eq!(inventory.count("bandage"), 0);
        assert_eq!(
            dialogs.pending_stashes("factory"),
            [(24, [10.0, 0.0, 20.0])]
        );
        assert_eq!(
            dialogs
                .collect_nearby_stash("factory", [10.0, 2.01, 20.0])
                .unwrap(),
            None
        );
        assert_eq!(
            dialogs
                .collect_nearby_stash("factory", [100.0, 0.0, 20.0])
                .unwrap(),
            None
        );
        assert_eq!(
            dialogs
                .collect_nearby_stash("factory", [f32::NAN, 0.0, 20.0])
                .unwrap(),
            None
        );
        assert!(inventory.remove("medkit", 1));
        assert_eq!(
            dialogs
                .collect_nearby_stash("factory", [10.0, 2.0, 20.0])
                .unwrap(),
            Some(24)
        );
        assert_eq!(inventory.count("bandage"), 2);
        assert_eq!(inventory.count("medkit"), u32::MAX);
        assert!(dialogs.pending_stashes("factory").is_empty());
        let inner = dialogs.lock();
        assert_eq!(
            select_box(&inner.stashes.boxes, &inner.facts, "factory", &mut Roll(42)),
            Some(25),
        );
    }

    #[test]
    fn legacy_stash_keeps_exact_loot_when_assigned_a_box() {
        let dialogs = SharedDialogs::empty();
        {
            let mut inner = dialogs.lock();
            inner.stashes.level = "factory".into();
            inner.stashes.boxes.insert(24, [0.0; 3]);
            inner
                .facts
                .insert(format!("{LEGACY_PREFIX}factory|5|bandage|medkit"));
            migrate(&mut inner, "factory");
            assert!(inner
                .facts
                .contains(&format!("{PREFIX}factory|24|pending|bandage:1|medkit:1")));
            assert_eq!(inner.facts.len(), 1);
        }
        assert_eq!(
            dialogs.collect_nearby_stash("factory", [0.0; 3]).unwrap(),
            Some(24)
        );
    }
}
