//! In-memory [`DialogHost`] used by tests and as a reference implementation
//! for the application/Lua bridge.
//!
//! `ScriptedHost` keeps the actor state (infos, money, relation, faction,
//! facts, inventory items) and a table of script predicate results / registered
//! script actions.  It records executed and unknown script actions so tests can
//! assert the action log.

use std::collections::{BTreeMap, BTreeSet};

use crate::engine::DialogHost;

/// Configurable in-memory dialog host (test double and reference host).
#[derive(Clone, Debug, Default)]
pub struct ScriptedHost {
    infos: BTreeSet<String>,
    money: i64,
    relation: i32,
    faction: Option<String>,
    facts: BTreeSet<String>,
    items: BTreeMap<String, u32>,
    predicates: BTreeMap<String, bool>,
    actions: BTreeSet<String>,
    executed_actions: Vec<String>,
    unknown_actions: Vec<String>,
}

impl ScriptedHost {
    /// Empty host: no infos, 0 money, relation 0, no faction, no items, no
    /// predicates and no registered actions.
    pub fn new() -> Self {
        ScriptedHost::default()
    }

    /// Set the actor money.
    pub fn with_money(mut self, money: i64) -> Self {
        self.money = money;
        self
    }

    /// Set the NPC relation to the actor.
    pub fn with_relation(mut self, relation: i32) -> Self {
        self.relation = relation;
        self
    }

    /// Set the faction id.
    pub fn with_faction(mut self, faction: &str) -> Self {
        self.faction = Some(faction.to_string());
        self
    }

    /// Give an info portion to the actor.
    pub fn with_info(mut self, info: &str) -> Self {
        self.infos.insert(info.to_string());
        self
    }

    /// Put `count` items of `section` into the actor inventory.
    pub fn with_item(mut self, section: &str, count: u32) -> Self {
        if count > 0 {
            *self.items.entry(section.to_ascii_lowercase()).or_insert(0) += count;
        }
        self
    }

    /// Set an actor fact / stat flag.
    pub fn with_fact(mut self, name: &str) -> Self {
        self.facts.insert(name.to_string());
        self
    }

    /// Register a script predicate (`module.func`) result.
    pub fn with_predicate(mut self, name: &str, value: bool) -> Self {
        self.predicates.insert(name.to_string(), value);
        self
    }

    /// Register a script action (`module.func`); unknown actions return `false`
    /// and are recorded in [`ScriptedHost::unknown_actions`].
    pub fn with_action(mut self, name: &str) -> Self {
        self.actions.insert(name.to_string());
        self
    }

    /// Give an info portion to the actor (mutating form).
    pub fn add_info(&mut self, info: &str) {
        self.infos.insert(info.to_string());
    }

    /// Remove an info portion from the actor.
    pub fn remove_info(&mut self, info: &str) {
        self.infos.remove(info);
    }

    /// Register a script predicate result (mutating form).
    pub fn set_predicate(&mut self, name: &str, value: bool) {
        self.predicates.insert(name.to_string(), value);
    }

    /// Register a script action (mutating form).
    pub fn register_action(&mut self, name: &str) {
        self.actions.insert(name.to_string());
    }

    /// Set the actor money (mutating form).
    pub fn set_money(&mut self, money: i64) {
        self.money = money;
    }

    /// Current money value.
    pub fn money_now(&self) -> i64 {
        self.money
    }

    /// Current relation value.
    pub fn relation_now(&self) -> i32 {
        self.relation
    }

    /// Current faction id.
    pub fn faction_now(&self) -> Option<&str> {
        self.faction.as_deref()
    }

    /// Whether the actor has the info portion.
    pub fn has_info_now(&self, id: &str) -> bool {
        self.infos.contains(id)
    }

    /// Whether the fact flag is set.
    pub fn fact_now(&self, name: &str) -> bool {
        self.facts.contains(name)
    }

    /// Number of items of the section in the actor inventory.
    pub fn item_count_now(&self, section: &str) -> u32 {
        self.items
            .get(&section.to_ascii_lowercase())
            .copied()
            .unwrap_or(0)
    }

    /// Infos currently held by the actor, sorted.
    pub fn infos(&self) -> impl Iterator<Item = &str> {
        self.infos.iter().map(String::as_str)
    }

    /// Inventory items `(section, count)`, sorted by section.
    pub fn items(&self) -> impl Iterator<Item = (&str, u32)> {
        self.items.iter().map(|(k, v)| (k.as_str(), *v))
    }

    /// Script actions that were invoked and registered, in call order.
    pub fn executed_actions(&self) -> &[String] {
        &self.executed_actions
    }

    /// Script actions invoked through the host that were not registered.
    pub fn unknown_actions(&self) -> &[String] {
        &self.unknown_actions
    }
}

impl DialogHost for ScriptedHost {
    fn has_info(&self, id: &str) -> bool {
        self.infos.contains(id)
    }

    fn set_info(&mut self, id: &str, enabled: bool) {
        if enabled {
            self.infos.insert(id.to_string());
        } else {
            self.infos.remove(id);
        }
    }

    fn money(&self) -> i64 {
        self.money
    }

    fn relation(&self) -> i32 {
        self.relation
    }

    fn faction(&self) -> Option<&str> {
        self.faction.as_deref()
    }

    fn fact(&self, name: &str) -> bool {
        self.facts.contains(name)
    }

    fn item_count(&self, section: &str) -> u32 {
        self.item_count_now(section)
    }

    fn add_money(&mut self, delta: i64) -> bool {
        // `checked_add`: a huge delta saturates/refuses instead of panicking
        // on overflow in debug builds.
        match self.money.checked_add(delta) {
            Some(next) if next >= 0 => {
                self.money = next;
                true
            }
            _ => false,
        }
    }

    fn give_item(&mut self, section: &str, count: u32) -> bool {
        *self.items.entry(section.to_ascii_lowercase()).or_insert(0) += count;
        true
    }

    fn take_item(&mut self, section: &str, count: u32) -> bool {
        let key = section.to_ascii_lowercase();
        let have = self.items.get(&key).copied().unwrap_or(0);
        if have < count {
            return false;
        }
        if have == count {
            self.items.remove(&key);
        } else {
            self.items.insert(key, have - count);
        }
        true
    }

    fn set_fact(&mut self, name: &str, value: bool) {
        if value {
            self.facts.insert(name.to_string());
        } else {
            self.facts.remove(name);
        }
    }

    fn change_relation(&mut self, delta: i32) {
        self.relation = self.relation.saturating_add(delta);
    }

    fn predicate(&mut self, name: &str, _args: &[&str]) -> Option<bool> {
        self.predicates.get(name).copied()
    }

    fn action(&mut self, name: &str, _args: &[&str]) -> bool {
        if self.actions.contains(name) {
            self.executed_actions.push(name.to_string());
            true
        } else {
            self.unknown_actions.push(name.to_string());
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_state_helpers() {
        let mut host = ScriptedHost::new()
            .with_money(100)
            .with_relation(20)
            .with_faction("stalker")
            .with_info("a")
            .with_item("Wpn_AK74", 2)
            .with_fact("f")
            .with_predicate("dialogs.check", true)
            .with_action("dialogs.act");
        assert_eq!(host.money(), 100);
        assert_eq!(host.item_count("wpn_ak74"), 2);
        assert!(host.has_info("a"));
        assert!(host.fact("f"));
        assert_eq!(host.faction(), Some("stalker"));
        assert_eq!(host.predicate("dialogs.check", &[]), Some(true));
        assert_eq!(host.predicate("dialogs.unknown", &[]), None);
        assert!(host.action("dialogs.act", &[]));
        assert!(!host.action("dialogs.nope", &[]));
        assert_eq!(host.executed_actions(), ["dialogs.act".to_string()]);
        assert_eq!(host.unknown_actions(), ["dialogs.nope".to_string()]);
        assert!(host.take_item("wpn_ak74", 2));
        assert_eq!(host.item_count("wpn_ak74"), 0);
        assert!(!host.take_item("wpn_ak74", 1));
        assert!(!host.add_money(-500));
        assert_eq!(host.money(), 100);
    }
}
