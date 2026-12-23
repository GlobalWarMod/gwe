//! Batched, POD script events and the per-batch symbol table.

use std::collections::HashMap;

/// Short string identifier, valid within one [`SymbolTable`].
///
/// Comparison and hashing are a single integer compare; the text lives in the
/// table that produced the symbol. [`Sym::EMPTY`] always resolves to `""`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Sym(u32);

impl Sym {
    /// The empty string (`""`), always present in every [`SymbolTable`].
    pub const EMPTY: Sym = Sym(0);

    /// Raw index inside the symbol table.
    pub const fn index(self) -> u32 {
        self.0
    }
}

/// String interner for one event batch (or any host-side POD payload).
///
/// Interning the same text twice returns the same [`Sym`] and performs no
/// allocation after the first insertion.
#[derive(Clone, Debug)]
pub struct SymbolTable {
    strings: Vec<String>,
    index: HashMap<String, Sym>,
}

impl Default for SymbolTable {
    fn default() -> Self {
        Self::new()
    }
}

impl SymbolTable {
    /// Creates a table that already contains [`Sym::EMPTY`] (`""`).
    pub fn new() -> Self {
        let mut table = Self {
            strings: Vec::new(),
            index: HashMap::new(),
        };
        table.intern("");
        table
    }

    /// Interns `text`, returning its symbol.
    pub fn intern(&mut self, text: &str) -> Sym {
        if let Some(sym) = self.index.get(text) {
            return *sym;
        }
        let sym = Sym(self.strings.len() as u32);
        self.strings.push(text.to_owned());
        self.index.insert(text.to_owned(), sym);
        sym
    }

    /// Resolves a symbol back to its text. `None` when the symbol is not from this table.
    pub fn get(&self, sym: Sym) -> Option<&str> {
        self.strings.get(sym.0 as usize).map(String::as_str)
    }

    /// Number of interned strings (including the empty one).
    pub fn len(&self) -> usize {
        self.strings.len()
    }

    /// `true` when no string besides the empty one is interned.
    pub fn is_empty(&self) -> bool {
        self.strings.len() <= 1
    }

    /// All interned strings in symbol order.
    pub fn strings(&self) -> &[String] {
        &self.strings
    }
}

/// One script event, plain old data (no allocations, `Copy`).
///
/// Fixed slots cover the common gameplay cases (`damage` → subject + amount,
/// `spawn` → subject + archetype name, ...). `name` and `text` are symbols of
/// the [`EventBatch::symbols`] table the event was pushed into.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ScriptEvent {
    /// Event name (`Sym::EMPTY` when unset).
    pub name: Sym,
    /// Host handle/id of the subject (entity, item, ...); `0` = none.
    pub subject: u64,
    /// Integer payload (count, id, flags).
    pub int: i64,
    /// Floating-point payload (damage, distance, time).
    pub number: f64,
    /// Text payload (`Sym::EMPTY` when unused).
    pub text: Sym,
}

impl ScriptEvent {
    /// Event without payload.
    pub const fn new(name: Sym) -> Self {
        Self {
            name,
            subject: 0,
            int: 0,
            number: 0.0,
            text: Sym::EMPTY,
        }
    }
}

/// A batch of events produced by one engine tick (or any other producer).
///
/// The batch owns its symbol table, so names/text strings are interned once
/// per batch and events stay `Copy` POD in the queue.
#[derive(Clone, Debug, Default)]
pub struct EventBatch {
    /// Strings referenced by [`Self::events`].
    pub symbols: SymbolTable,
    /// Events in delivery order.
    pub events: Vec<ScriptEvent>,
}

impl EventBatch {
    /// Empty batch with an initialised symbol table.
    pub fn new() -> Self {
        Self {
            symbols: SymbolTable::new(),
            events: Vec::new(),
        }
    }

    /// Empty batch with pre-reserved event capacity.
    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            symbols: SymbolTable::new(),
            events: Vec::with_capacity(capacity),
        }
    }

    /// Interns the event name, then pushes an event with the given payload.
    ///
    /// Prefer [`Self::push_named`] inside a loop over many events of one kind:
    /// it skips the name lookup entirely.
    pub fn push(
        &mut self,
        name: &str,
        subject: u64,
        int: i64,
        number: f64,
        text: &str,
    ) -> &mut Self {
        let name = self.symbols.intern(name);
        let text = self.symbols.intern(text);
        self.push_named(name, subject, int, number, text);
        self
    }

    /// Pushes an event whose name/text are already interned in [`Self::symbols`].
    pub fn push_named(&mut self, name: Sym, subject: u64, int: i64, number: f64, text: Sym) {
        self.events.push(ScriptEvent {
            name,
            subject,
            int,
            number,
            text,
        });
    }

    /// Number of events in the batch.
    pub fn len(&self) -> usize {
        self.events.len()
    }

    /// `true` when the batch carries no events.
    pub fn is_empty(&self) -> bool {
        self.events.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_symbol_is_always_index_zero() {
        let mut table = SymbolTable::new();
        assert_eq!(table.get(Sym::EMPTY), Some(""));
        let a = table.intern("damage");
        let b = table.intern("damage");
        let c = table.intern("hit");
        assert_eq!(a, b);
        assert_ne!(a, c);
        assert_eq!(table.get(a), Some("damage"));
        assert_eq!(table.get(c), Some("hit"));
        assert_eq!(table.len(), 3);
        assert_eq!(table.get(Sym(42)), None);
    }

    #[test]
    fn batch_interning_and_named_push() {
        let mut batch = EventBatch::with_capacity(4);
        batch.push("damage", 7, 1, 12.5, "hit");
        let dmg = batch.symbols.intern("damage");
        let hit = batch.symbols.intern("hit");
        assert_eq!(batch.events[0].name, dmg);
        assert_eq!(batch.events[0].text, hit);
        batch.push_named(dmg, 8, 2, 3.0, hit);
        assert_eq!(batch.len(), 2);
        assert_eq!(batch.events[1].subject, 8);
        assert_eq!(batch.symbols.len(), 3, "name/text deduplicated");
        // Events are POD: copying a batch copies plain data + the small table.
        let copy = batch.clone();
        assert_eq!(copy.events, batch.events);
    }
}
