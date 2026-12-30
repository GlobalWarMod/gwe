//! Inventory: item stacks plus money wallet (see [`Inventory`]).

/// One stack of items in an [`Inventory`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InvEntry {
    /// Item section (lower-case, as in the configs).
    pub section: String,
    /// Stack size (always `>= 1`).
    pub count: u32,
}

/// Player / container inventory: a list of item stacks and a money wallet.
///
/// Sections are stored lower-case (the LTX parser lower-cases section names),
/// lookups are case-insensitive.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Inventory {
    slots: Vec<InvEntry>,
    money: i64,
    pub(crate) serial: u64,
    pub(crate) instances: std::collections::BTreeMap<u64, ItemInstance>,
}

impl Inventory {
    /// Empty inventory with zero money.
    pub fn new() -> Self {
        Self::default()
    }

    fn key(section: &str) -> String {
        section.trim().to_ascii_lowercase()
    }

    fn slot(&self, section: &str) -> Option<&InvEntry> {
        let key = Self::key(section);
        self.slots.iter().find(|e| e.section == key)
    }

    /// Adds `count` items of `section` (an empty section or `count == 0` is
    /// ignored). Returns the resulting stack size of `section` (0 when
    /// ignored).
    ///
    /// The arithmetic is checked: a stack never exceeds `u32::MAX`. When the
    /// stack cannot hold `count` more items nothing changes and the current
    /// (unchanged) stack size is returned — use [`Inventory::try_add`] to
    /// tell a refusal from a successful add.
    pub fn add(&mut self, section: &str, count: u32) -> u32 {
        match self.try_add(section, count) {
            Some(total) => total,
            None => self.count(section),
        }
    }

    /// Checked variant of [`Inventory::add`]: adds `count` items and returns
    /// the new stack size, or `None` (and changes nothing) when the stack
    /// would exceed `u32::MAX`.
    pub fn try_add(&mut self, section: &str, count: u32) -> Option<u32> {
        let key = Self::key(section);
        if key.is_empty() || count == 0 {
            return Some(self.count(&key));
        }
        if let Some(entry) = self.slots.iter_mut().find(|e| e.section == key) {
            let next = entry.count.checked_add(count)?;
            entry.count = next;
            return Some(next);
        }
        self.slots.push(InvEntry { section: key, count });
        Some(count)
    }

    /// Removes `count` items of `section`. Returns `false` (and changes
    /// nothing) when the inventory holds fewer than `count`.
    pub fn remove(&mut self, section: &str, count: u32) -> bool {
        let key = Self::key(section);
        if count == 0 || key.is_empty() {
            return false;
        }
        let Some(pos) = self.slots.iter().position(|e| e.section == key) else {
            return false;
        };
        if self.slots[pos].count < count {
            return false;
        }
        let plain = self.slots[pos].count - self.instances.values().filter(|v| v.in_bag(&key)).count() as u32;
        // Generic consumers cannot silently destroy a modified item.
        if count > plain {
            return false;
        }
        self.slots[pos].count -= count;
        if self.slots[pos].count == 0 {
            self.slots.remove(pos);
        }
        true
    }

    /// Stack size of `section` (`0` when absent).
    pub fn count(&self, section: &str) -> u32 {
        self.slot(section).map_or(0, |e| e.count)
    }

    /// Number of distinct item stacks.
    pub fn len(&self) -> usize {
        self.slots.len()
    }

    /// Whether the inventory holds no items (money is not an item stack).
    pub fn is_empty(&self) -> bool {
        self.slots.is_empty()
    }

    /// Total number of items over all stacks (summed in `u64`: never
    /// overflows and never panics, whatever the per-stack counts are).
    pub fn total_count(&self) -> u64 {
        self.slots
            .iter()
            .fold(0u64, |acc, e| acc.saturating_add(u64::from(e.count)))
    }

    /// Items as `(section, count)` pairs in insertion order.
    pub fn list(&self) -> Vec<(String, u32)> {
        self.slots.iter().map(|e| (e.section.clone(), e.count)).collect()
    }

    /// All stacks (borrowed).
    pub fn entries(&self) -> &[InvEntry] {
        &self.slots
    }

    /// Total weight in kg: sum of `count * def.weight` over the stacks.
    /// Sections unknown to `registry` count as zero weight.
    pub fn total_weight(&self, registry: &crate::ItemRegistry) -> f32 {
        let mut total = 0.0f32;
        for entry in &self.slots {
            let weight = registry.get(&entry.section).map_or(0.0, |d| d.weight);
            total += weight * entry.count as f32;
        }
        for v in self.instances.values() {
            if v.slot.is_some() {
                total += registry.get(&v.section).map_or(0.0, |d| d.weight);
            }
            total += v.extra_weight(registry);
        }
        total
    }

    /// Money in the wallet.
    pub fn money(&self) -> i64 {
        self.money
    }

    /// Adds `amount` money (negative amounts are clamped at zero) and returns
    /// the new balance. A positive overflow saturates at `i64::MAX` (the
    /// wallet contract of the Lua `gwe.inventory.add_money` API); use
    /// [`Inventory::try_add_money`] to refuse an overflowing credit instead.
    pub fn add_money(&mut self, amount: i64) -> i64 {
        self.money = self.money.saturating_add(amount).max(0);
        self.money
    }

    /// Checked variant of [`Inventory::add_money`]: credits `amount` and
    /// returns the new balance, or `None` (and changes nothing) when a
    /// positive amount would exceed `i64::MAX`. Negative amounts are still
    /// clamped at zero.
    pub fn try_add_money(&mut self, amount: i64) -> Option<i64> {
        let next = if amount < 0 {
            self.money.saturating_add(amount).max(0)
        } else {
            self.money.checked_add(amount)?
        };
        self.money = next;
        Some(next)
    }

    /// Spends `amount` money when the wallet holds at least `amount`;
    /// returns `false` (and changes nothing) otherwise.
    pub fn spend_money(&mut self, amount: i64) -> bool {
        if amount < 0 || self.money < amount {
            return false;
        }
        self.money -= amount;
        true
    }

    /// Sets the balance directly (negative values clamp to zero); returns the
    /// resulting balance.
    pub fn set_money(&mut self, amount: i64) -> i64 {
        self.money = amount.max(0);
        self.money
    }
}

/// Singular property-bearing item. Bag stacks include bag instances in their count.
/// Rounds are individual cartridges, never boxes. Condition uses basis points.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ItemInstance {
    pub id: u64,
    pub section: String,
    pub slot: Option<u8>,
    pub condition: u16,
    pub upgrades: Vec<String>,
    pub upgrade_cost: i64,
    pub modules: Vec<String>,
    pub magazine: Option<(String, u16, u16)>, // ammo section, rounds, rounds per box
}

impl ItemInstance {
    pub(crate) fn in_bag(&self, section: &str) -> bool {
        self.slot.is_none() && self.section == section
    }

    pub(crate) fn extra_weight(&self, reg: &crate::ItemRegistry) -> f32 {
        let weight = |s: &str| reg.get(s).map_or(0.0, |v| v.weight);
        self.modules.iter().map(|m| weight(m)).sum::<f32>()
            + self
                .magazine
                .as_ref()
                .map_or(0.0, |(s, n, b)| weight(s) * f32::from(*n) / f32::from(*b))
    }

    pub(crate) fn cost(&self, reg: &crate::ItemRegistry) -> Result<i64, crate::TradeError> {
        let cost = |s: &str| {
            reg.get(s)
                .map(|v| v.cost)
                .ok_or_else(|| crate::TradeError::UnknownItem(s.into()))
        };
        let mut value = cost(&self.section)?.saturating_add(self.upgrade_cost);
        for module in &self.modules {
            value = value.saturating_add(cost(module)?);
        }
        if let Some((s, n, b)) = &self.magazine {
            value = value.saturating_add(cost(s)?.saturating_mul(i64::from(*n)) / i64::from(*b));
        }
        Ok(value)
    }

    pub(crate) fn write(&self, w: &mut gwe_save::Writer) -> Result<(), String> {
        let key = |w: &mut gwe_save::Writer, s: &str| -> Result<(), String> {
            crate::validate_trade_key("instance", s)?;
            w.str(s);
            Ok(())
        };
        w.u64(self.id);
        key(w, &self.section)?;
        w.u8(self.slot.unwrap_or(u8::MAX));
        w.u16(self.condition);
        w.i64(self.upgrade_cost);
        for list in [&self.upgrades, &self.modules] {
            w.u16(list.len().try_into().map_err(|_| "too many item parts")?);
            for s in list {
                key(w, s)?;
            }
        }
        w.bool(self.magazine.is_some());
        if let Some((s, n, b)) = &self.magazine {
            key(w, s)?;
            w.u16(*n);
            w.u16(*b);
        }
        Ok(())
    }

    pub(crate) fn read(r: &mut gwe_save::Reader<'_>) -> Result<Self, String> {
        fn key(r: &mut gwe_save::Reader<'_>) -> Result<String, String> {
            let s = r.str_limited(256, "instance").map_err(|e| e.to_string())?;
            crate::validate_trade_key("instance", s)?;
            Ok(s.into())
        }
        let id = r.u64().map_err(|e| e.to_string())?;
        let section = key(r)?;
        let slot = r.u8().map_err(|e| e.to_string())?;
        let slot = (slot != u8::MAX).then_some(slot);
        let condition = r.u16().map_err(|e| e.to_string())?;
        let upgrade_cost = r.i64().map_err(|e| e.to_string())?;
        if id == 0
            || condition > 10000
            || upgrade_cost < 0
            || slot.is_some_and(|s| !crate::equipment::valid_equipped_slot(s))
        {
            return Err("invalid instance".into());
        }
        let mut list = || -> Result<Vec<String>, String> {
            (0..r.u16().map_err(|e| e.to_string())?).map(|_| key(r)).collect()
        };
        let upgrades = list()?;
        let modules = list()?;
        let magazine = if r.bool().map_err(|e| e.to_string())? {
            let s = key(r)?;
            let n = r.u16().map_err(|e| e.to_string())?;
            let b = r.u16().map_err(|e| e.to_string())?;
            if b == 0 {
                return Err("empty ammo box".into());
            }
            Some((s, n, b))
        } else {
            None
        };
        Ok(Self {
            id,
            section,
            slot,
            condition,
            upgrade_cost,
            upgrades,
            modules,
            magazine,
        })
    }
}

impl Inventory {
    pub fn instances(&self) -> impl Iterator<Item = &ItemInstance> {
        self.instances.values()
    }

    /// Split one unmodified unit from a stack without changing ownership.
    pub fn identify(&mut self, section: &str) -> Option<u64> {
        let section = Self::key(section);
        if self.instances().filter(|v| v.in_bag(&section)).count() >= self.count(&section) as usize
            || self.instances.len() >= 65536
        {
            return None;
        }
        let id = self.serial.checked_add(1)?;
        self.serial = id;
        self.instances.insert(
            id,
            ItemInstance {
                id,
                section,
                slot: None,
                condition: 10000,
                upgrades: vec![],
                upgrade_cost: 0,
                modules: vec![],
                magazine: None,
            },
        );
        Some(id)
    }

    pub fn wear(&mut self, id: u64, loss: u16) -> Option<u16> {
        let v = self.instances.get_mut(&id)?;
        v.condition = v.condition.saturating_sub(loss);
        Some(v.condition)
    }

    pub fn write_instances(&self, w: &mut gwe_save::Writer) -> Result<(), String> {
        if self.serial == 0 {
            return Ok(());
        }
        w.u32(0x494e5301);
        w.u64(self.serial);
        w.u32(self.instances.len() as u32);
        for v in self.instances() {
            v.write(w)?;
        }
        Ok(())
    }

    pub fn read_instances(&mut self, r: &mut gwe_save::Reader<'_>) -> Result<(), String> {
        if r.remaining() == 0 {
            return Ok(());
        }
        // A legacy payload may omit the extension entirely, but any
        // extension must have room for its complete four-byte tag.
        if r.remaining() < 4 {
            return Err(format!(
                "section 'Inventory' has {} trailing byte(s): incomplete extension tag",
                r.remaining()
            ));
        }
        if r.u32().map_err(|e| e.to_string())? != 0x494e5301 {
            return Err("invalid inventory extension".into());
        }
        let serial = r.u64().map_err(|e| e.to_string())?;
        let n = r.u32().map_err(|e| e.to_string())?;
        if n > 65536 {
            return Err("too many instances".into());
        }
        let mut counts: std::collections::BTreeMap<_, _> = self.list().into_iter().collect();
        let mut slots = std::collections::BTreeSet::new();
        let mut items = std::collections::BTreeMap::new();
        for _ in 0..n {
            let v = ItemInstance::read(r)?;
            if let Some(s) = v.slot {
                if !slots.insert(s) {
                    return Err("duplicate slot".into());
                }
            } else {
                let c = counts.get_mut(&v.section).ok_or("missing instance stack")?;
                *c = c.checked_sub(1).ok_or("too many instances for stack")?;
            }
            if v.id > serial || items.insert(v.id, v).is_some() {
                return Err("invalid instance id".into());
            }
        }
        if r.remaining() != 0 {
            return Err("trailing instance data".into());
        }
        self.serial = serial;
        self.instances = items;
        Ok(())
    }
}

impl Inventory {
    /// Move one plain module after the attachment rules have accepted its slot.
    pub fn install_module(&mut self, id: u64, section: &str) -> bool {
        let key = Self::key(section);
        if !self
            .instances
            .get(&id)
            .is_some_and(|v| v.modules.len() < u16::MAX as usize && v.section != key)
            || crate::validate_trade_key("module", &key).is_err()
            || !self.remove(&key, 1)
        {
            return false;
        }
        self.instances.get_mut(&id).unwrap().modules.push(key);
        true
    }

    /// Consume confirmed shots from the equipped copy without touching other stacks.
    pub fn consume_equipped_rounds(&mut self, id: u64, count: u16) -> bool {
        let Some(copy) = self.instances.get_mut(&id).filter(|v| v.slot.is_some()) else {
            return false;
        };
        let Some((_, n, _)) = &mut copy.magazine else { return false };
        let Some(left) = n.checked_sub(count) else { return false };
        *n = left;
        if left == 0 {
            copy.magazine = None;
        }
        true
    }

    /// Transfer one whole box into a compatible magazine. No partial boxes are discarded.
    pub fn load_box(&mut self, reg: &crate::ItemRegistry, id: u64, section: &str, per_box: u16) -> bool {
        let key = Self::key(section);
        let Some(v) = self.instances.get(&id) else {
            return false;
        };
        let Some(weapon) = reg.get(&v.section).and_then(|d| d.weapon.as_ref()) else {
            return false;
        };
        let current = match &v.magazine {
            None => 0,
            Some((s, n, b)) if s == &key && *b == per_box => *n,
            _ => return false,
        };
        let Some(rounds) = current.checked_add(per_box) else {
            return false;
        };
        if per_box == 0
            || reg.get(&key).is_none()
            || !weapon.ammo_class.contains(&key)
            || u32::from(rounds) > weapon.mag_size.unwrap_or(0)
            || !self.remove(&key, 1)
        {
            return false;
        }
        self.instances.get_mut(&id).unwrap().magazine = Some((key, rounds, per_box));
        true
    }
}
