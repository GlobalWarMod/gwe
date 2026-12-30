//! `gwe.inventory.*` — live inventory + money wallet bindings.
//!
//! | Lua | Meaning |
//! |---|---|
//! | `gwe.inventory.list()` | array `{ { section, count }, ... }` |
//! | `gwe.inventory.count(section)` | stack size (`0` when absent) |
//! | `gwe.inventory.weight()` | total weight in kg (from the item registry) |
//! | `gwe.inventory.money()` | wallet balance |
//! | `gwe.inventory.add(section, n)` | `true` or `nil, err` |
//! | `gwe.inventory.remove(section, n)` | `true` or `nil, err` |
//! | `gwe.inventory.add_money(n)` / `spend_money(n)` / `set_money(n)` | update the wallet and dispatch `money_changed { money }` |
//!
//! Mutation wrappers live in the Lua prelude ([`INVENTORY_PRELUDE`]) because
//! natives run on the VM thread and must not call back into Lua: the prelude
//! dispatches `money_changed` synchronously after a successful native call.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use gwe_items::Inventory;
use gwe_script::{NativeFn, ScriptHost, ScriptResult, ScriptValue};

use crate::error::LuaApiError;

use super::items::SharedItems;
use super::{array, native, table};

/// Live inventory + wallet shared between the application (`items_app`) and
/// the Lua `gwe.inventory.*` / `gwe.actor.*` APIs.
#[derive(Clone, Debug)]
pub struct SharedInventory {
    inner: Arc<Mutex<Inventory>>,
    /// Change counter bumped on every mutation: the HUD compares it once per
    /// frame instead of copying the stack list (`revision`).
    revision: Arc<AtomicU64>,
}

impl Default for SharedInventory {
    fn default() -> Self {
        Self::empty()
    }
}

impl SharedInventory {
    /// Wraps an inventory.
    pub fn new(inventory: Inventory) -> Self {
        Self {
            inner: Arc::new(Mutex::new(inventory)),
            revision: Arc::new(AtomicU64::new(0)),
        }
    }

    /// Empty inventory, zero money.
    pub fn empty() -> Self {
        Self::new(Inventory::new())
    }

    fn lock(&self) -> MutexGuard<'_, Inventory> {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Serialize a single local weapon tick with swaps and saves. The callback
    /// returns the number of confirmed rounds spent and must not re-enter inventory.
    pub fn equipped_shot_tick(&self, section: &str, step: impl FnOnce(u64, u16) -> u16) -> bool {
        let mut bag = self.lock();
        let equipped = bag.instances().find(|v| v.slot.is_some() && v.section == section)
            .map(|v| (v.id, v.magazine.as_ref().map_or(0, |(_, n, _)| *n)));
        let Some((id, rounds)) = equipped else { return false };
        let spent = step(id, rounds);
        if spent > 0 && bag.consume_equipped_rounds(id, spent) {
            self.bump();
        }
        true
    }

    /// Copy the stacks and wallet without bumping the live HUD revision.
    pub(crate) fn detached(&self) -> Self {
        Self::new(self.lock().clone())
    }

    /// Run only the built-in exchange against a private copy. Lua executes
    /// outside this scope. Failed staging leaves the wallet and revision intact.
    pub(crate) fn exchange<T>(&self, apply: impl FnOnce(Self) -> Result<T, String>) -> Result<T, String> {
        let mut live = self.lock();
        let staged = Self::new(live.clone());
        let result = apply(staged.clone())?;
        let mut next = staged.lock();
        if *next != *live {
            std::mem::swap(&mut *live, &mut *next);
            self.bump();
        }
        Ok(result)
    }

    /// Change counter of the live inventory: bumped on every mutation
    /// (`add`, `remove`, `add_money`, `spend_money`, `set_money`,
    /// `with_lock`). Read it once per frame to detect changes without
    /// copying the stack list.
    pub fn revision(&self) -> u64 {
        self.revision.load(Ordering::Relaxed)
    }

    fn bump(&self) -> u64 {
        self.revision.fetch_add(1, Ordering::Relaxed) + 1
    }

    /// Adds `count` items (`0` = ignored); returns the resulting stack size.
    ///
    /// Plan 74 S1: the section name obeys the same rule as the save writer
    /// and reader (non-empty, at most [`MAX_SECTION_BYTES`] bytes); an invalid
    /// name is refused with a log warning before the inventory is touched
    /// (the returned count is the current stack size, unchanged), so a bad
    /// item can never block later saves. Use [`Self::try_add`] when the
    /// caller needs the refusal reason.
    pub fn add(&self, section: &str, count: u32) -> u32 {
        match self.try_add(section, count) {
            Ok(total) => total,
            Err(err) => {
                log::warn!(target: "gwe_lua", "gwe.inventory.add: {err}");
                self.count(section)
            }
        }
    }

    /// Checked variant of [`Self::add`]: validates the section name before
    /// any mutation and returns `Err` with the source and the field instead
    /// of silently ignoring an invalid item (plan 74 S1).
    pub fn try_add(&self, section: &str, count: u32) -> Result<u32, String> {
        validate_section_name("gwe.inventory.add", section)?;
        let mut inv = self.lock();
        let old = inv.count(section);
        if count > 0 && old == 0 && inv.entries().len() >= MAX_SAVE_ENTRIES {
            return Err("inventory: stack limit reached".into());
        }
        let total = inv.add(section, count);
        self.bump();
        Ok(total)
    }

    /// Removes `count` items; `false` when fewer are held.
    pub fn remove(&self, section: &str, count: u32) -> bool {
        let removed = self.lock().remove(section, count);
        if removed {
            self.bump();
        }
        removed
    }

    /// Stack size of `section`.
    pub fn count(&self, section: &str) -> u32 {
        self.lock().count(section)
    }

    /// Reads the current inventory without changing its revision.
    pub fn with_read<R>(&self, f: impl FnOnce(&Inventory) -> R) -> R {
        f(&self.lock())
    }

    /// Runs `f` with exclusive access to the live inventory (used by the
    /// transactional `gwe.trade.*` / `gwe.actor.*` wrappers that need
    /// `&mut Inventory` under one lock). The change counter is bumped after
    /// `f` returns.
    pub fn with_lock<R>(&self, f: impl FnOnce(&mut Inventory) -> R) -> R {
        let result = {
            let mut guard = self.lock();
            f(&mut guard)
        };
        self.bump();
        result
    }




    /// `(section, count)` pairs in insertion order.
    pub fn list(&self) -> Vec<(String, u32)> {
        self.lock().list()
    }

    /// One row per identified bag item plus any anonymous stack remainder.
    pub fn bag_rows(&self) -> Vec<(String, u32, Option<(u64, u16)>)> {
        let inv = self.lock();
        let mut copies = std::collections::HashMap::<&str, Vec<(u64, u16)>>::new();
        for v in inv.instances().filter(|v| v.slot.is_none()) {
            copies.entry(&v.section).or_default().push((v.id, v.condition));
        }
        let mut rows = Vec::with_capacity(inv.entries().len());
        for stack in inv.entries() {
            let group = copies.remove(stack.section.as_str()).unwrap_or_default();
            let rest = stack.count.saturating_sub(group.len() as u32);
            for copy in group {
                rows.push((stack.section.clone(), 1, Some(copy)));
            }
            if rest > 0 {
                rows.push((stack.section.clone(), rest, None));
            }
        }
        rows
    }

    /// Total weight in kg against `registry`.
    pub fn weight(&self, registry: &gwe_items::ItemRegistry) -> f32 {
        self.lock().total_weight(registry)
    }

    /// Wallet balance.
    pub fn money(&self) -> i64 {
        self.lock().money()
    }

    /// Adds money; returns the new balance (never negative).
    pub fn add_money(&self, amount: i64) -> i64 {
        let balance = self.lock().add_money(amount);
        self.bump();
        balance
    }

    /// Spends money; `false` when the wallet holds less.
    pub fn spend_money(&self, amount: i64) -> bool {
        let spent = self.lock().spend_money(amount);
        if spent {
            self.bump();
        }
        spent
    }

    /// Sets the balance directly; returns the new balance.
    pub fn set_money(&self, amount: i64) -> i64 {
        let balance = self.lock().set_money(amount);
        self.bump();
        balance
    }

    /// Writes the live inventory (stacks in insertion order + wallet) to a
    /// save section payload (plan 44A; `gwe_save::Writer`, little-endian).
    ///
    /// Plan 67 F1: every stack section name is checked against the one byte
    /// limit the reader uses ([`MAX_SECTION_BYTES`]) and the stack count
    /// against [`MAX_SAVE_ENTRIES`] before a single byte is written, so the
    /// writer never emits a payload its own reader refuses (the save slot is
    /// left untouched on `Err`). Names are never truncated.
    pub fn encode_state(&self, w: &mut gwe_save::Writer) -> Result<(), String> {
        let inv = self.lock();
        let entries = inv.entries();
        if entries.len() > MAX_SAVE_ENTRIES {
            return Err(format!(
                "inventory: {} stacks exceed the limit of {MAX_SAVE_ENTRIES}",
                entries.len()
            ));
        }
        for (index, entry) in entries.iter().enumerate() {
            validate_stack_section(index, &entry.section)?;
        }
        w.u32(entries.len() as u32);
        for entry in entries {
            w.str(&entry.section);
            w.u32(entry.count);
        }
        w.i64(inv.money());
        inv.write_instances(w)?;
        Ok(())
    }

    /// Restores the live inventory from a save section payload written by
    /// [`Self::encode_state`]. All values are validated and built into a new
    /// `Inventory` before the live state is replaced, so a decode error leaves
    /// the current inventory untouched.
    pub fn decode_state(&self, r: &mut gwe_save::Reader<'_>) -> Result<(), String> {
        let count = r.u32().map_err(|e| format!("inventory: {e}"))? as usize;
        if count > MAX_SAVE_ENTRIES {
            return Err(format!(
                "inventory: {count} stacks exceed the limit of {MAX_SAVE_ENTRIES}"
            ));
        }
        let mut entries: Vec<(String, u32)> = Vec::with_capacity(count.min(1024));
        let mut seen_sections: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
        for index in 0..count {
            let section = r
                .str_limited(MAX_SECTION_BYTES, "inventory stack section")
                .map_err(|e| format!("inventory: stack {index}: {e}"))?
                .to_owned();
            validate_section_name(&format!("inventory: stack {index}"), &section)?;
            let key = section.trim().to_ascii_lowercase();
            if !seen_sections.insert(key.clone()) {
                return Err(format!(
                    "inventory: stack {index} repeats the section '{key}'"
                ));
            }
            let n = r.u32().map_err(|e| format!("inventory: stack {index}: {e}"))?;
            entries.push((section, n));
        }
        let money = r.i64().map_err(|e| format!("inventory: money: {e}"))?;
        let mut next = gwe_items::Inventory::new();
        for (section, n) in entries {
            next.add(&section, n);
        }
        next.set_money(money);
        next.read_instances(r)?;
        *self.lock() = next;
        self.bump();
        Ok(())
    }
}

/// Maximum item stacks in a save payload (bounds check before allocating).
const MAX_SAVE_ENTRIES: usize = 65_536;
/// Maximum byte length (UTF-8, never split) of an item section name in the
/// save payload, on input (`gwe.inventory.add` / `remove`) and on both the
/// writer and the reader (plan 67 F1: one unit for every direction).
pub const MAX_SECTION_BYTES: usize = 256;

/// Shared byte-length / emptiness rule of one stack section name on every
/// input path (`add`, `remove`, the save writer and the reader — plan 67 F1 /
/// 74 S1): the name is kept as-is (never truncated), must not be empty after
/// trimming and must fit in [`MAX_SECTION_BYTES`] bytes.
fn validate_section_name(what: &str, section: &str) -> Result<(), String> {
    if section.trim().is_empty() {
        return Err(format!("{what}: section must not be empty"));
    }
    if section.len() > MAX_SECTION_BYTES {
        return Err(format!(
            "{what}: section name is {} bytes (limit {MAX_SECTION_BYTES})",
            section.len()
        ));
    }
    Ok(())
}

/// Shared byte-length rule of one stack section name (plan 67 F1): the name
/// is kept as-is (never truncated) and a name over [`MAX_SECTION_BYTES`]
/// bytes is refused with its size before any state or payload is touched.
fn validate_stack_section(index: usize, section: &str) -> Result<(), String> {
    if section.len() > MAX_SECTION_BYTES {
        return Err(format!(
            "inventory: stack {index} section name is {} bytes (limit {MAX_SECTION_BYTES})",
            section.len()
        ));
    }
    if section.is_empty() {
        return Err(format!("inventory: stack {index} has an empty section"));
    }
    Ok(())
}

fn wrap<F>(host: &Arc<dyn ScriptHost>, name: &str, f: F) -> Result<(), LuaApiError>
where
    F: Fn(&[ScriptValue]) -> ScriptResult<ScriptValue> + Send + Sync + 'static,
{
    let native: NativeFn = native(f);
    host.register_fn(name, native)?;
    Ok(())
}

fn fail(message: &str) -> ScriptResult<ScriptValue> {
    Ok(table(vec![
        ("ok", ScriptValue::Bool(false)),
        ("err", ScriptValue::Str(message.to_owned())),
    ]))
}

fn ok_table(mut entries: Vec<(&str, ScriptValue)>) -> ScriptResult<ScriptValue> {
    entries.insert(0, ("ok", ScriptValue::Bool(true)));
    Ok(table(entries))
}

/// Parses `(section, count)` arguments; returns a Lua error table on failure.
fn section_count(
    args: &[ScriptValue],
    what: &str,
) -> Result<(String, u32), ScriptValue> {
    let Some(ScriptValue::Str(section)) = args.first() else {
        return Err(table(vec![
            ("ok", ScriptValue::Bool(false)),
            (
                "err",
                ScriptValue::Str(format!("gwe.inventory.{what}: expected a string section")),
            ),
        ]));
    };
    // Plan 67 F1 / 74 S1: the same rule the save writer/reader apply (not
    // empty after trimming, at most `MAX_SECTION_BYTES` bytes); the name is
    // refused (never truncated) before the inventory is mutated.
    if let Err(err) = validate_section_name(&format!("gwe.inventory.{what}"), section) {
        return Err(table(vec![
            ("ok", ScriptValue::Bool(false)),
            ("err", ScriptValue::Str(err)),
        ]));
    }
    let count = match args.get(1) {
        Some(ScriptValue::Int(n)) if *n > 0 => *n,
        Some(ScriptValue::Number(n)) if n.is_finite() && *n >= 1.0 && n.fract() == 0.0 => {
            *n as i64
        }
        _ => {
            return Err(table(vec![
                ("ok", ScriptValue::Bool(false)),
                (
                    "err",
                    ScriptValue::Str(format!(
                        "gwe.inventory.{what}: count must be a positive integer"
                    )),
                ),
            ]))
        }
    };
    let count = u32::try_from(count).unwrap_or(u32::MAX);
    Ok((section.clone(), count))
}

fn parse_amount(args: &[ScriptValue], what: &str) -> Result<i64, ScriptValue> {
    match args.first() {
        Some(ScriptValue::Int(n)) => Ok(*n),
        Some(ScriptValue::Number(n)) if n.is_finite() => Ok(n.round() as i64),
        _ => Err(table(vec![
            ("ok", ScriptValue::Bool(false)),
            (
                "err",
                ScriptValue::Str(format!("gwe.inventory.{what}: expected a number")),
            ),
        ])),
    }
}

pub(crate) fn register(
    host: &Arc<dyn ScriptHost>,
    inventory: &SharedInventory,
    items: &SharedItems,
) -> Result<(), LuaApiError> {
    let inv_list = inventory.clone();
    wrap(host, "gwe.inventory._list", move |_args| {
        let rows = inv_list
            .list()
            .into_iter()
            .map(|(section, count)| {
                table(vec![
                    ("section", ScriptValue::Str(section)),
                    ("count", ScriptValue::Int(i64::from(count))),
                ])
            })
            .collect();
        Ok(array(rows))
    })?;

    let inv_count = inventory.clone();
    wrap(host, "gwe.inventory._count", move |args| {
        let Some(ScriptValue::Str(section)) = args.first() else {
            return Ok(ScriptValue::Int(0));
        };
        Ok(ScriptValue::Int(i64::from(inv_count.count(section))))
    })?;

    let inv_weight = inventory.clone();
    let weight_items = items.clone();
    wrap(host, "gwe.inventory._weight", move |_args| {
        let weight = inv_weight.weight(weight_items.registry());
        Ok(ScriptValue::Number(f64::from(weight)))
    })?;

    let inv_money = inventory.clone();
    wrap(host, "gwe.inventory._money", move |_args| {
        Ok(ScriptValue::Int(inv_money.money()))
    })?;

    let inv_add = inventory.clone();
    wrap(host, "gwe.inventory._add", move |args| {
        let (section, count) = match section_count(args, "add") {
            Ok(v) => v,
            Err(err) => return Ok(err),
        };
        let total = inv_add.add(&section, count);
        ok_table(vec![("count", ScriptValue::Int(i64::from(total)))])
    })?;

    let inv_remove = inventory.clone();
    wrap(host, "gwe.inventory._remove", move |args| {
        let (section, count) = match section_count(args, "remove") {
            Ok(v) => v,
            Err(err) => return Ok(err),
        };
        if inv_remove.remove(&section, count) {
            ok_table(vec![])
        } else {
            fail("gwe.inventory.remove: not enough items or unknown section")
        }
    })?;

    let inv_add_money = inventory.clone();
    wrap(host, "gwe.inventory._add_money", move |args| {
        let amount = match parse_amount(args, "add_money") {
            Ok(v) => v,
            Err(err) => return Ok(err),
        };
        let money = inv_add_money.add_money(amount);
        ok_table(vec![("money", ScriptValue::Int(money))])
    })?;

    let inv_spend = inventory.clone();
    wrap(host, "gwe.inventory._spend_money", move |args| {
        let amount = match parse_amount(args, "spend_money") {
            Ok(v) => v,
            Err(err) => return Ok(err),
        };
        if inv_spend.spend_money(amount) {
            ok_table(vec![("money", ScriptValue::Int(inv_spend.money()))])
        } else {
            fail("gwe.inventory.spend_money: not enough money")
        }
    })?;

    let inv_set = inventory.clone();
    wrap(host, "gwe.inventory._set_money", move |args| {
        let amount = match parse_amount(args, "set_money") {
            Ok(v) => v,
            Err(err) => return Ok(err),
        };
        let money = inv_set.set_money(amount);
        ok_table(vec![("money", ScriptValue::Int(money))])
    })?;
    Ok(())
}

/// Lua prelude of `gwe.inventory.*` (evaluated once when the VM opens).
pub(crate) const INVENTORY_PRELUDE: &str = r#"
gwe = gwe or {}
gwe.inventory = gwe.inventory or {}

local inv = gwe.inventory

function inv.list()
    return inv._list()
end

function inv.count(section)
    return inv._count(section)
end

function inv.weight()
    return inv._weight()
end

function inv.money()
    return inv._money()
end

function inv.add(section, n)
    local res = inv._add(section, n)
    if type(res) == "table" and res.ok then
        return true
    end
    return nil, (type(res) == "table" and res.err) or "gwe.inventory.add failed"
end

function inv.remove(section, n)
    local res = inv._remove(section, n)
    if type(res) == "table" and res.ok then
        return true
    end
    return nil, (type(res) == "table" and res.err) or "gwe.inventory.remove failed"
end

function inv.add_money(n)
    local res = inv._add_money(n)
    if type(res) == "table" and res.ok then
        gwe.events._dispatch("money_changed", { money = res.money })
        return res.money
    end
    return nil, (type(res) == "table" and res.err) or "gwe.inventory.add_money failed"
end

function inv.spend_money(n)
    local res = inv._spend_money(n)
    if type(res) == "table" and res.ok then
        gwe.events._dispatch("money_changed", { money = res.money })
        return true
    end
    return nil, (type(res) == "table" and res.err) or "gwe.inventory.spend_money failed"
end

function inv.set_money(n)
    local res = inv._set_money(n)
    if type(res) == "table" and res.ok then
        gwe.events._dispatch("money_changed", { money = res.money })
        return res.money
    end
    return nil, (type(res) == "table" and res.err) or "gwe.inventory.set_money failed"
end
"#;

#[cfg(test)]
mod tests {
    use super::*;
    use gwe_save::{Reader, Writer};

    #[test]
    fn add_enforces_the_section_rule_before_mutation() {
        let inv = SharedInventory::empty();
        // 255 / 256 bytes accepted; 257 / 258 refused without mutation.
        assert_eq!(inv.add(&"a".repeat(255), 1), 1);
        assert_eq!(inv.add(&"b".repeat(256), 1), 1);
        let revision = inv.revision();
        for (name, len) in [("c".repeat(257), 257usize), ("d".repeat(258), 258)] {
            assert_eq!(inv.add(&name, 2), 0, "over-long name creates no stack");
            let err = inv.try_add(&name, 2).unwrap_err();
            assert!(
                err.contains("gwe.inventory.add") && err.contains(&len.to_string()),
                "{err}"
            );
            assert!(err.contains("limit 256"), "{err}");
        }
        // Cyrillic: 128 chars = 256 bytes ok, 129 chars = 258 bytes refused.
        assert_eq!(inv.add(&"я".repeat(128), 1), 1);
        let err = inv.try_add(&"я".repeat(129), 1).unwrap_err();
        assert!(err.contains("258"), "{err}");
        // Empty / whitespace-only names are refused.
        for name in ["", "   "] {
            let err = inv.try_add(name, 1).unwrap_err();
            assert!(err.contains("empty"), "{err}");
            assert_eq!(inv.add(name, 1), 0);
        }
        assert_eq!(
            inv.revision(),
            revision + 1,
            "only the accepted Cyrillic stack bumped the revision"
        );
        assert_eq!(inv.list().len(), 3, "no refused stack reached the inventory");
        // The live inventory still encodes and round-trips: a bad item can
        // never block a save (plan 74 S1).
        inv.set_money(123);
        let mut w = Writer::new();
        inv.encode_state(&mut w).expect("encode");
        let bytes = w.into_vec();
        let restored = SharedInventory::empty();
        restored
            .decode_state(&mut Reader::new(&bytes))
            .expect("decode");
        assert_eq!(restored.list(), inv.list());
        assert_eq!(restored.money(), inv.money());
    }

    #[test]
    fn decode_state_rejects_bad_sections_and_leaves_the_live_inventory() {
        let inv = SharedInventory::empty();
        inv.add("bread", 2);
        inv.set_money(50);
        let before = (inv.list(), inv.money());

        // 257-byte section name.
        let mut w = Writer::new();
        w.u32(1);
        w.str(&"s".repeat(257));
        w.u32(1);
        w.i64(0);
        let long = w.into_vec();
        let err = inv.decode_state(&mut Reader::new(&long)).unwrap_err();
        assert!(
            err.contains("inventory: stack 0") && err.contains("257"),
            "{err}"
        );

        // Whitespace-only section name.
        let mut w = Writer::new();
        w.u32(1);
        w.str("   ");
        w.u32(1);
        w.i64(0);
        let blank = w.into_vec();
        let err = inv.decode_state(&mut Reader::new(&blank)).unwrap_err();
        assert!(err.contains("stack 0") && err.contains("empty"), "{err}");

        // Duplicate normalized sections in the payload ("bread" / "Bread").
        let mut w = Writer::new();
        w.u32(2);
        w.str("bread");
        w.u32(1);
        w.str("Bread");
        w.u32(2);
        w.i64(10);
        let dup = w.into_vec();
        let err = inv.decode_state(&mut Reader::new(&dup)).unwrap_err();
        assert!(
            err.contains("stack 1") && err.contains("repeats the section"),
            "{err}"
        );

        assert_eq!((inv.list(), inv.money()), before);
    }
}
