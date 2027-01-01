//! Initial ALife equipment is derived from persistent member identity, never
//! from the transient online slot. Explicit equip events take precedence.
use super::*;
use gwe_configs::zone_tactics::{Mode, WeaponProfile};
use std::collections::BTreeMap;

#[derive(Default)]
pub(super) struct Armament {
    members: Vec<Option<(u32, usize)>>,
    weapons: Vec<(String, WeaponProfile)>,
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

impl WorldSim {
    pub(super) fn load_alife_armament(&mut self, root: &AssetRoot) {
        let Some(bridge) = &self.alife else { return };
        if !self
            .combat
            .zone_policy
            .is_some_and(|p| p.mode == Mode::Combat)
        {
            return;
        }
        let mut db = None;
        let mut by_faction = BTreeMap::new();
        let mut equipment = Armament::default();
        for squad in bridge.world.squads() {
            let faction = squad.faction.as_str();
            if !faction
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || c == b'_')
            {
                continue;
            }
            let table = by_faction.entry(faction).or_insert_with(|| {
                let mut table = Vec::new();
                let path = format!("configs/misc/armament/{faction}.ltx");
                let Ok(text) = root.read_text(&path) else {
                    return table;
                };
                let doc = gwe_assets::LtxDocument::parse_raw(&text);
                // Synthetic ALife has no individual rank yet.
                let Some(line) = doc.get("novice", "random_0") else {
                    return table;
                };
                for (name, weight) in choices(line) {
                    let configs = db.get_or_insert_with(|| {
                        gwe_configs::ConfigDb::load(std::path::Path::new(&self.config_root))
                    });
                    if configs.section(name).is_none() {
                        continue;
                    }
                    table.push((equipment.weapons.len(), weight));
                    equipment
                        .weapons
                        .push((name.into(), WeaponProfile::from_section(configs, name)));
                }
                table
            });
            let total: u64 = table.iter().map(|&(_, w)| u64::from(w)).sum();
            if total == 0 {
                continue;
            }
            for &member in &squad.members {
                let mut roll = u64::from(member.wrapping_mul(0x9e3779b9)) * total >> 32;
                for &(index, weight) in table.iter() {
                    if roll < u64::from(weight) {
                        let m = member as usize;
                        if m >= self.alife_member_slot.len() {
                            break;
                        }
                        if equipment.members.len() <= m {
                            equipment.members.resize(m + 1, None);
                        }
                        equipment.members[m] = Some((squad.id, index));
                        break;
                    }
                    roll -= u64::from(weight);
                }
            }
        }
        self.armament = equipment;
    }

    fn initial_armament(&self, slot: usize) -> Option<&(String, WeaponProfile)> {
        let member = *self.alife_slot_member.get(slot)? as usize;
        let (squad, index) = (*self.armament.members.get(member)?)?;
        let agent = self.agents.get(slot)?;
        if agent.removed
            || agent.squad != Some(squad)
            || self.alife_member_generation[member] != agent.generation
            || self.alife_member_slot[member] as usize != slot
        {
            return None;
        }
        self.armament.weapons.get(index)
    }

    pub(super) fn alife_weapon_profile(&self, slot: usize) -> Option<WeaponProfile> {
        self.initial_armament(slot).map(|(_, p)| *p)
    }
}

#[test]
fn armament_weights_ignore_attachments_and_invalid_pairs() {
    assert_eq!(
        choices("wpn_a|scope, 30, nope, 5, wpn_b, 0, wpn_c, 70, incomplete"),
        vec![("wpn_a", 30), ("wpn_c", 70)]
    );
}
