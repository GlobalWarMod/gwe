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
        self.slots.push(InvEntry {
            section: key,
            count,
        });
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
        self.slots
            .iter()
            .map(|e| (e.section.clone(), e.count))
            .collect()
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
