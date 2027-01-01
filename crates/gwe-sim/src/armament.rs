//! Resource-backed ranks and equipment for persistent ALife members.
use super::*;
use gwe_configs::zone_tactics::{Mode, WeaponProfile};
use std::collections::BTreeMap;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
#[repr(u8)]
pub(super) enum NpcRank {
    #[default]
    Novice,
    Trainee,
    Experienced,
    Professional,
    Veteran,
    Expert,
    Master,
    Legend,
}

impl NpcRank {
    const ALL: [Self; 8] = [
        Self::Novice,
        Self::Trainee,
        Self::Experienced,
        Self::Professional,
        Self::Veteran,
        Self::Expert,
        Self::Master,
        Self::Legend,
    ];

    pub(super) fn from_byte(byte: u8) -> Option<Self> {
        Self::ALL.get(byte as usize).copied()
    }

    fn from_spawn(name: &str) -> Option<Self> {
        // GW's generic spawn sections use the legacy name for this rank.
        let name = if name == "regular" { "trainee" } else { name };
        Self::ALL.into_iter().find(|r| r.name() == name)
    }

    fn name(self) -> &'static str {
        match self {
            Self::Novice => "novice",
            Self::Trainee => "trainee",
            Self::Experienced => "experienced",
            Self::Professional => "professional",
            Self::Veteran => "veteran",
            Self::Expert => "expert",
            Self::Master => "master",
            Self::Legend => "legend",
        }
    }
}

#[derive(Default)]
pub(super) struct Armament {
    pub(super) ranks: Vec<NpcRank>,
    pub(super) travellers: BTreeMap<usize, NpcRank>,
    members: Vec<Option<(u32, usize)>>,
    weapons: Vec<(String, Option<WeaponProfile>)>,
    tables: BTreeMap<String, BTreeMap<NpcRank, Vec<(usize, u32)>>>,
}

fn choices(line: &str) -> Vec<(&str, u32)> {
    let mut fields = line.split(',').map(str::trim);
    let mut out = Vec::new();
    while let (Some(item), Some(weight)) = (fields.next(), fields.next()) {
        let section = item.split('|').next().unwrap().trim();
        if let Ok(n @ 1..=100) = weight.parse::<u32>() {
            if section.starts_with("wpn_") {
                out.push((section, n));
            }
        }
    }
    out
}

fn rank_thresholds(root: &AssetRoot) -> Vec<(i32, NpcRank)> {
    let Ok(text) = root.read_text("configs/creatures/game_relations.ltx") else {
        return Vec::new();
    };
    let config = gwe_assets::LtxDocument::parse_raw(&text);
    let Some(rating) = config.get("game_relations", "rating") else {
        return Vec::new();
    };
    let mut fields = rating.split(',').map(str::trim);
    let mut out = Vec::new();
    let mut minimum = 0;
    while let Some(rank) = fields.next().and_then(NpcRank::from_spawn) {
        out.push((minimum, rank));
        let Some(next) = fields.next().and_then(|field| field.parse::<i32>().ok()) else {
            break;
        };
        if next <= minimum {
            break;
        }
        minimum = next;
    }
    out
}

fn profile_points(text: &str) -> BTreeMap<&str, i32> {
    fn element<'a>(block: &'a str, open: &str, close: &str) -> Option<&'a str> {
        Some(block.split_once(open)?.1.split_once(close)?.0.trim())
    }
    let mut profiles = BTreeMap::new();
    // These descriptions contain X-Ray #include directives. Read just the
    // two scalar elements from each specific_character record.
    for block in text.split("<specific_character ").skip(1) {
        let Some((block, _)) = block.split_once("</specific_character>") else {
            continue;
        };
        let Some(profile) = element(block, "<class>", "</class>") else {
            continue;
        };
        let Some(points) = element(block, "<rank>", "</rank>").and_then(|v| v.parse().ok()) else {
            continue;
        };
        profiles.entry(profile).or_insert(points);
    }
    profiles
}

fn spawn_ranks(root: &AssetRoot, faction: &str, thresholds: &[(i32, NpcRank)]) -> Vec<NpcRank> {
    let file = match faction {
        "army" => "military",
        "dolg" => "duty",
        name => name,
    };
    let path = format!("configs/creatures/spawn_sections/spawn_sections_sim_default_{file}.ltx");
    let Ok(text) = root.read_text(&path) else {
        return Vec::new();
    };
    let config = gwe_assets::LtxDocument::parse_raw(&text);
    let descriptions = root
        .read_text(&format!(
            "configs/gameplay/character_desc_general_{faction}.xml"
        ))
        .unwrap_or_default();
    let points = profile_points(&descriptions);
    let prefix = format!("sim_default_{file}_");
    config
        .sections()
        .iter()
        .filter_map(|section| {
            // Exclude named bosses, traders and other special profiles.
            let suffix = section.name.strip_prefix(&prefix)?;
            let number = suffix.strip_prefix("zelen_").unwrap_or(suffix);
            number.parse::<u32>().ok()?;
            section
                .get("character_profile")
                .and_then(|profile| points.get(profile))
                .and_then(|points| {
                    thresholds
                        .iter()
                        .rev()
                        .find(|(minimum, _)| points >= minimum)
                })
                .map(|&(_, rank)| rank)
                .or_else(|| NpcRank::from_spawn(section.get("spec_rank")?))
        })
        .collect()
}

impl WorldSim {
    pub(super) fn load_alife_armament(&mut self, root: &AssetRoot) {
        let Some(bridge) = &self.alife else { return };
        let combat = self
            .combat
            .zone_policy
            .is_some_and(|p| p.mode == Mode::Combat);
        let mut db = None;
        let mut pools = BTreeMap::new();
        let thresholds = rank_thresholds(root);
        self.armament.weapons.clear();
        self.armament.tables.clear();
        self.armament
            .ranks
            .resize(self.alife_member_slot.len(), NpcRank::Novice);
        for squad in bridge.world.squads() {
            let faction = squad.faction.as_str();
            if !faction
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || c == b'_')
            {
                continue;
            }
            let ranks = pools.entry(faction).or_insert_with(|| {
                let mut tables = BTreeMap::new();
                let path = format!("configs/misc/armament/{faction}.ltx");
                if let Ok(text) = root.read_text(&path) {
                    let doc = gwe_assets::LtxDocument::parse_raw(&text);
                    for rank in NpcRank::ALL {
                        let Some(line) = doc.get(rank.name(), "random_0") else {
                            continue;
                        };
                        let mut table = Vec::new();
                        for (name, weight) in choices(line) {
                            let profile = if combat {
                                let configs = db.get_or_insert_with(|| {
                                    gwe_configs::ConfigDb::load(std::path::Path::new(
                                        &self.config_root,
                                    ))
                                });
                                if configs.section(name).is_none() {
                                    continue;
                                }
                                Some(WeaponProfile::from_section(configs, name))
                            } else {
                                None
                            };
                            table.push((self.armament.weapons.len(), weight));
                            self.armament.weapons.push((name.into(), profile));
                        }
                        if !table.is_empty() {
                            tables.insert(rank, table);
                        }
                    }
                }
                self.armament.tables.insert(faction.into(), tables);
                spawn_ranks(root, faction, &thresholds)
            });
            if !ranks.is_empty() {
                for &member in &squad.members {
                    if let Some(rank) = self.armament.ranks.get_mut(member as usize) {
                        // Use a different multiplier from the weapon roll.
                        let roll = member.wrapping_add(1).wrapping_mul(0x85ebca6b);
                        *rank = ranks[(u64::from(roll) * ranks.len() as u64 >> 32) as usize];
                    }
                }
            }
        }
        self.rebuild_alife_armament();
    }

    pub(super) fn rebuild_alife_armament(&mut self) {
        self.armament.members.clear();
        let Some(bridge) = &self.alife else { return };
        for squad in bridge.world.squads() {
            let Some(tables) = self.armament.tables.get(&squad.faction) else {
                continue;
            };
            for &member in &squad.members {
                let m = member as usize;
                let Some(rank) = self.armament.ranks.get(m) else {
                    continue;
                };
                let Some(table) = tables.get(rank).or_else(|| tables.get(&NpcRank::Novice)) else {
                    continue;
                };
                let total: u64 = table.iter().map(|&(_, w)| u64::from(w)).sum();
                let mut roll = u64::from(member.wrapping_mul(0x9e3779b9)) * total >> 32;
                for &(index, weight) in table {
                    if roll < u64::from(weight) {
                        if self.armament.members.len() <= m {
                            self.armament.members.resize(m + 1, None);
                        }
                        self.armament.members[m] = Some((squad.id, index));
                        break;
                    }
                    roll -= u64::from(weight);
                }
            }
        }
    }

    fn bound_alife_member(&self, slot: usize) -> Option<usize> {
        let member = *self.alife_slot_member.get(slot)? as usize;
        let agent = self.agents.get(slot)?;
        if agent.removed
            || *self.alife_member_generation.get(member)? != agent.generation
            || *self.alife_member_slot.get(member)? as usize != slot
        {
            return None;
        }
        Some(member)
    }

    pub(super) fn npc_rank(&self, slot: usize) -> Option<NpcRank> {
        self.bound_alife_member(slot)
            .and_then(|member| self.armament.ranks.get(member).copied())
            .or_else(|| self.armament.travellers.get(&slot).copied())
    }

    fn initial_armament(&self, slot: usize) -> Option<&(String, Option<WeaponProfile>)> {
        let member = self.bound_alife_member(slot)?;
        let (squad, index) = (*self.armament.members.get(member)?)?;
        if self.agents[slot].squad != Some(squad) {
            return None;
        }
        self.armament.weapons.get(index)
    }

    pub(super) fn alife_weapon_profile(&self, slot: usize) -> Option<WeaponProfile> {
        self.initial_armament(slot).and_then(|(_, profile)| *profile)
    }

    /// Primary weapon section assigned by the faction armament table to a live ALife NPC.
    pub fn npc_weapon_section(&self, slot: usize) -> Option<&str> {
        let (section, _) = self.initial_armament(slot)?;
        self.alife_slot_live(slot).then_some(section.as_str())
    }
}

#[test]
fn armament_weights_ignore_attachments_and_invalid_pairs() {
    assert_eq!(
        choices("wpn_a|scope, 30, nope, 5, wpn_b, 0, wpn_c, 70, incomplete"),
        vec![("wpn_a", 30), ("wpn_c", 70)]
    );
}
