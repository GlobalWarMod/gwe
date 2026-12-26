//! Compact copyable world state, preconditions and effects.
//!
//! A [`WorldState`] holds up to [`MAX_FACTS`] boolean facts packed into a
//! `[u64; 4]` bitset plus [`MAX_NUM_VARS`] numeric variables. It is `Copy`,
//! cheap to hash and is the key of the planner's visited set.

use std::hash::{BuildHasherDefault, Hash, Hasher};

/// Maximum number of boolean facts in a [`WorldState`] (indices `0..=255`).
pub const MAX_FACTS: usize = 256;
/// Number of `u64` words backing the boolean fact bitset.
pub const FACT_WORDS: usize = MAX_FACTS / 64;
/// Maximum number of numeric variables in a [`WorldState`].
pub const MAX_NUM_VARS: usize = 16;
/// Maximum number of numeric comparisons in a [`Condition`].
pub const MAX_NUM_CONDS: usize = 4;
/// Maximum number of numeric modifications in an [`Effect`].
pub const MAX_NUM_EFFECTS: usize = 4;

/// Boolean fact index (`0..=255`).
pub type Fact = u8;
/// Numeric variable slot index (`0..MAX_NUM_VARS`).
pub type NumSlot = u8;

/// Normalizes `-0.0` to `+0.0` and all NaN payloads to a single canonical NaN so
/// that bitwise equality and hashing stay consistent with `==`.
#[inline]
fn canonical_f32(v: f32) -> f32 {
    if v == 0.0 {
        0.0
    } else if v.is_nan() {
        f32::from_bits(0x7fc0_0000)
    } else {
        v
    }
}

/// Copyable snapshot of an agent's knowledge: boolean facts and numeric variables.
///
/// Equality and hashing are defined on the canonical bit patterns, so equal
/// states always have the same [`WorldState::fingerprint`].
#[derive(Clone, Copy, Debug)]
pub struct WorldState {
    bits: [u64; FACT_WORDS],
    vals: [f32; MAX_NUM_VARS],
}

impl Default for WorldState {
    #[inline]
    fn default() -> Self {
        Self::new()
    }
}

impl WorldState {
    /// Creates an empty state: all facts clear, all numeric variables `0.0`.
    #[inline]
    pub const fn new() -> Self {
        Self {
            bits: [0; FACT_WORDS],
            vals: [0.0; MAX_NUM_VARS],
        }
    }

    /// Returns whether a boolean fact is set.
    #[inline]
    pub fn get_fact(&self, fact: Fact) -> bool {
        let f = fact as usize;
        (self.bits[f >> 6] >> (f & 63)) & 1 != 0
    }

    /// Sets a boolean fact.
    #[inline]
    pub fn set_fact(&mut self, fact: Fact) {
        let f = fact as usize;
        self.bits[f >> 6] |= 1u64 << (f & 63);
    }

    /// Clears a boolean fact.
    #[inline]
    pub fn clear_fact(&mut self, fact: Fact) {
        let f = fact as usize;
        self.bits[f >> 6] &= !(1u64 << (f & 63));
    }

    /// Sets a boolean fact to `value`.
    #[inline]
    pub fn set_fact_to(&mut self, fact: Fact, value: bool) {
        if value {
            self.set_fact(fact);
        } else {
            self.clear_fact(fact);
        }
    }

    /// Returns the raw fact bitset words.
    #[inline]
    pub fn fact_words(&self) -> &[u64; FACT_WORDS] {
        &self.bits
    }

    /// Returns the value of a numeric variable.
    #[inline]
    pub fn num(&self, slot: NumSlot) -> f32 {
        self.vals[slot as usize]
    }

    /// Sets a numeric variable (NaN payloads and `-0.0` are canonicalized).
    #[inline]
    pub fn set_num(&mut self, slot: NumSlot, value: f32) {
        self.vals[slot as usize] = canonical_f32(value);
    }

    /// Adds `delta` to a numeric variable (result is canonicalized).
    #[inline]
    pub fn add_num(&mut self, slot: NumSlot, delta: f32) {
        let cur = self.vals[slot as usize];
        self.vals[slot as usize] = canonical_f32(cur + delta);
    }

    /// Returns the raw numeric variables.
    #[inline]
    pub fn num_vals(&self) -> &[f32; MAX_NUM_VARS] {
        &self.vals
    }

    /// Fast 64-bit fingerprint of the state (used for debugging, caches and
    /// bucketing; the planner's visited set uses the full state as key).
    #[inline]
    pub fn fingerprint(&self) -> u64 {
        let mut h = FxHasher::default();
        for w in &self.bits {
            h.write_u64(*w);
        }
        for v in &self.vals {
            h.write_u32(v.to_bits());
        }
        h.finish()
    }

    /// Returns a copy of this state with `fact` set.
    #[inline]
    pub fn with_fact(mut self, fact: Fact) -> Self {
        self.set_fact(fact);
        self
    }

    /// Returns a copy of this state with `fact` cleared.
    #[inline]
    pub fn with_fact_cleared(mut self, fact: Fact) -> Self {
        self.clear_fact(fact);
        self
    }

    /// Returns a copy of this state with numeric `slot` set to `value`.
    #[inline]
    pub fn with_num(mut self, slot: NumSlot, value: f32) -> Self {
        self.set_num(slot, value);
        self
    }
}

impl PartialEq for WorldState {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        self.bits == other.bits
            && self
                .vals
                .iter()
                .zip(other.vals.iter())
                .all(|(a, b)| a.to_bits() == b.to_bits())
    }
}

impl Eq for WorldState {}

impl Hash for WorldState {
    #[inline]
    fn hash<H: Hasher>(&self, state: &mut H) {
        for w in &self.bits {
            state.write_u64(*w);
        }
        for v in &self.vals {
            state.write_u32(v.to_bits());
        }
    }
}

/// Fast non-cryptographic hasher (FxHash-style) for internal maps.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct FxHasher {
    hash: u64,
}

impl FxHasher {
    const SEED: u64 = 0x51_7c_c1_b7_27_22_0a_95;

    #[inline]
    fn add(&mut self, word: u64) {
        self.hash = (self.hash.rotate_left(5) ^ word).wrapping_mul(Self::SEED);
    }
}

impl Hasher for FxHasher {
    #[inline]
    fn finish(&self) -> u64 {
        self.hash
    }

    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        let mut chunks = bytes.chunks_exact(8);
        for chunk in &mut chunks {
            let mut buf = [0u8; 8];
            buf.copy_from_slice(chunk);
            self.add(u64::from_le_bytes(buf));
        }
        let rem = chunks.remainder();
        if !rem.is_empty() {
            let mut buf = [0u8; 8];
            buf[..rem.len()].copy_from_slice(rem);
            self.add(u64::from_le_bytes(buf));
        }
    }

    #[inline]
    fn write_u32(&mut self, value: u32) {
        self.add(value as u64);
    }

    #[inline]
    fn write_u64(&mut self, value: u64) {
        self.add(value);
    }

    #[inline]
    fn write_usize(&mut self, value: usize) {
        self.add(value as u64);
    }
}

pub(crate) type FxBuildHasher = BuildHasherDefault<FxHasher>;

/// Numeric comparison operator for [`NumCond`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CmpOp {
    /// `a < b`
    Lt,
    /// `a <= b`
    Le,
    /// `a == b`
    Eq,
    /// `a != b`
    Ne,
    /// `a >= b`
    Ge,
    /// `a > b`
    Gt,
}

impl CmpOp {
    /// Evaluates the comparison on two values.
    #[inline]
    pub fn eval(self, a: f32, b: f32) -> bool {
        match self {
            CmpOp::Lt => a < b,
            CmpOp::Le => a <= b,
            CmpOp::Eq => a == b,
            CmpOp::Ne => a != b,
            CmpOp::Ge => a >= b,
            CmpOp::Gt => a > b,
        }
    }
}

/// A single numeric comparison inside a [`Condition`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct NumCond {
    /// Numeric variable slot.
    pub slot: NumSlot,
    /// Comparison operator.
    pub op: CmpOp,
    /// Right-hand side value.
    pub value: f32,
}

impl NumCond {
    /// Returns whether the comparison holds on `ws`.
    #[inline]
    pub fn is_satisfied(&self, ws: &WorldState) -> bool {
        self.op.eval(ws.num(self.slot), self.value)
    }
}

/// Precondition / goal condition: required facts, forbidden facts and up to
/// [`MAX_NUM_CONDS`] numeric comparisons (all must hold).
#[derive(Clone, Copy, Debug)]
pub struct Condition {
    req: [u64; FACT_WORDS],
    forbid: [u64; FACT_WORDS],
    num: [NumCond; MAX_NUM_CONDS],
    num_len: u8,
}

impl Default for Condition {
    fn default() -> Self {
        Self::new()
    }
}

impl PartialEq for Condition {
    fn eq(&self, other: &Self) -> bool {
        self.req == other.req
            && self.forbid == other.forbid
            && self.num_len == other.num_len
            && self.num[..self.num_len as usize] == other.num[..other.num_len as usize]
    }
}

impl Condition {
    /// Creates an always-satisfied condition.
    #[inline]
    pub const fn new() -> Self {
        Self {
            req: [0; FACT_WORDS],
            forbid: [0; FACT_WORDS],
            num: [NumCond {
                slot: 0,
                op: CmpOp::Eq,
                value: 0.0,
            }; MAX_NUM_CONDS],
            num_len: 0,
        }
    }

    /// Adds a required fact (must be set in the state).
    #[inline]
    pub fn require(mut self, fact: Fact) -> Self {
        let f = fact as usize;
        self.req[f >> 6] |= 1u64 << (f & 63);
        self
    }

    /// Adds a forbidden fact (must be clear in the state).
    #[inline]
    pub fn forbid(mut self, fact: Fact) -> Self {
        let f = fact as usize;
        self.forbid[f >> 6] |= 1u64 << (f & 63);
        self
    }

    /// Adds a numeric comparison (in place, panics if more than [`MAX_NUM_CONDS`]).
    pub fn num_mut(&mut self, slot: NumSlot, op: CmpOp, value: f32) -> &mut Self {
        let idx = self.num_len as usize;
        assert!(
            idx < MAX_NUM_CONDS,
            "Condition supports at most {MAX_NUM_CONDS} numeric comparisons"
        );
        self.num[idx] = NumCond { slot, op, value };
        self.num_len += 1;
        self
    }

    /// Builder variant of [`Condition::num_mut`].
    #[inline]
    pub fn num(mut self, slot: NumSlot, op: CmpOp, value: f32) -> Self {
        self.num_mut(slot, op, value);
        self
    }

    /// Convenience: `slot >= value`.
    #[inline]
    pub fn num_ge(self, slot: NumSlot, value: f32) -> Self {
        self.num(slot, CmpOp::Ge, value)
    }

    /// Convenience: `slot <= value`.
    #[inline]
    pub fn num_le(self, slot: NumSlot, value: f32) -> Self {
        self.num(slot, CmpOp::Le, value)
    }

    /// Convenience: `slot < value`.
    #[inline]
    pub fn num_lt(self, slot: NumSlot, value: f32) -> Self {
        self.num(slot, CmpOp::Lt, value)
    }

    /// Convenience: `slot > value`.
    #[inline]
    pub fn num_gt(self, slot: NumSlot, value: f32) -> Self {
        self.num(slot, CmpOp::Gt, value)
    }

    /// Returns whether `ws` satisfies all required, forbidden and numeric conditions.
    #[inline]
    pub fn is_satisfied(&self, ws: &WorldState) -> bool {
        for i in 0..FACT_WORDS {
            if (ws.bits[i] & self.req[i]) != self.req[i] {
                return false;
            }
            if (ws.bits[i] & self.forbid[i]) != 0 {
                return false;
            }
        }
        for c in &self.num[..self.num_len as usize] {
            if !c.is_satisfied(ws) {
                return false;
            }
        }
        true
    }

    /// Number of unsatisfied conditions of this set on `ws`.
    ///
    /// This is the admissible A* heuristic for unit-cost actions that satisfy
    /// at most one condition each (see `planner` module docs).
    #[inline]
    pub fn unsatisfied_count(&self, ws: &WorldState) -> u32 {
        let mut n = 0u32;
        for i in 0..FACT_WORDS {
            n += (self.req[i] & !ws.bits[i]).count_ones();
            n += (self.forbid[i] & ws.bits[i]).count_ones();
        }
        for c in &self.num[..self.num_len as usize] {
            if !c.is_satisfied(ws) {
                n += 1;
            }
        }
        n
    }

    /// Returns whether the condition contains no requirements at all.
    pub fn is_empty(&self) -> bool {
        self.num_len == 0 && self.req.iter().all(|&w| w == 0) && self.forbid.iter().all(|&w| w == 0)
    }

    /// Facts that must be set for the condition to hold (ascending index
    /// order). Used by registry validation and diagnostics.
    pub fn required_facts(&self) -> Vec<Fact> {
        collect_facts(&self.req)
    }

    /// Facts that must be cleared for the condition to hold (ascending index
    /// order).
    pub fn forbidden_facts(&self) -> Vec<Fact> {
        collect_facts(&self.forbid)
    }

    /// Numeric comparisons of the condition in insertion order.
    pub fn num_conditions(&self) -> &[NumCond] {
        &self.num[..self.num_len as usize]
    }
}

/// Collects the set bits of a fact mask as ascending [`Fact`] indices.
fn collect_facts(words: &[u64; FACT_WORDS]) -> Vec<Fact> {
    let mut out = Vec::new();
    for (word_index, word) in words.iter().enumerate() {
        let mut bits = *word;
        while bits != 0 {
            let bit = bits.trailing_zeros() as usize;
            out.push((word_index * 64 + bit) as Fact);
            bits &= bits - 1;
        }
    }
    out
}

/// Numeric modification applied by an [`Effect`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum NumOp {
    /// Adds a delta to the variable.
    Add(f32),
    /// Sets the variable to an absolute value.
    Set(f32),
}

/// A single numeric modification inside an [`Effect`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct NumEffect {
    /// Numeric variable slot.
    pub slot: NumSlot,
    /// Operation applied to the slot.
    pub op: NumOp,
}

/// Effect of an action: facts to set/clear and up to [`MAX_NUM_EFFECTS`]
/// numeric operations applied in order.
///
/// When a fact appears in both set and clear masks, the set wins (clears are
/// applied first).
#[derive(Clone, Copy, Debug)]
pub struct Effect {
    set: [u64; FACT_WORDS],
    clear: [u64; FACT_WORDS],
    num: [NumEffect; MAX_NUM_EFFECTS],
    num_len: u8,
}

impl Default for Effect {
    fn default() -> Self {
        Self::new()
    }
}

impl PartialEq for Effect {
    fn eq(&self, other: &Self) -> bool {
        self.set == other.set
            && self.clear == other.clear
            && self.num_len == other.num_len
            && self.num[..self.num_len as usize] == other.num[..other.num_len as usize]
    }
}

impl Effect {
    /// Creates an empty effect.
    #[inline]
    pub const fn new() -> Self {
        Self {
            set: [0; FACT_WORDS],
            clear: [0; FACT_WORDS],
            num: [NumEffect {
                slot: 0,
                op: NumOp::Add(0.0),
            }; MAX_NUM_EFFECTS],
            num_len: 0,
        }
    }

    /// Marks a fact to be set.
    #[inline]
    pub fn set(mut self, fact: Fact) -> Self {
        let f = fact as usize;
        self.set[f >> 6] |= 1u64 << (f & 63);
        self
    }

    /// Marks a fact to be cleared.
    #[inline]
    pub fn clear(mut self, fact: Fact) -> Self {
        let f = fact as usize;
        self.clear[f >> 6] |= 1u64 << (f & 63);
        self
    }

    /// Appends a numeric operation (in place, panics if more than [`MAX_NUM_EFFECTS`]).
    pub fn num_mut(&mut self, slot: NumSlot, op: NumOp) -> &mut Self {
        let idx = self.num_len as usize;
        assert!(
            idx < MAX_NUM_EFFECTS,
            "Effect supports at most {MAX_NUM_EFFECTS} numeric operations"
        );
        self.num[idx] = NumEffect { slot, op };
        self.num_len += 1;
        self
    }

    /// Schedules `slot += delta`.
    #[inline]
    pub fn add(mut self, slot: NumSlot, delta: f32) -> Self {
        self.num_mut(slot, NumOp::Add(delta));
        self
    }

    /// Schedules `slot = value`.
    #[inline]
    pub fn set_num(mut self, slot: NumSlot, value: f32) -> Self {
        self.num_mut(slot, NumOp::Set(value));
        self
    }

    /// Applies the effect to `ws` in place.
    #[inline]
    pub fn apply(&self, ws: &mut WorldState) {
        for i in 0..FACT_WORDS {
            ws.bits[i] = (ws.bits[i] & !self.clear[i]) | self.set[i];
        }
        for e in &self.num[..self.num_len as usize] {
            match e.op {
                NumOp::Add(d) => ws.add_num(e.slot, d),
                NumOp::Set(v) => ws.set_num(e.slot, v),
            }
        }
    }

    /// Returns a copy of `ws` with this effect applied.
    #[inline]
    pub fn apply_copy(&self, ws: &WorldState) -> WorldState {
        let mut out = *ws;
        self.apply(&mut out);
        out
    }

    /// Returns whether the effect writes (sets or clears) the given fact.
    #[inline]
    pub fn touches_fact(&self, fact: Fact) -> bool {
        let f = fact as usize;
        let mask = 1u64 << (f & 63);
        ((self.set[f >> 6] | self.clear[f >> 6]) & mask) != 0
    }

    /// Returns whether the effect modifies the given numeric slot.
    pub fn touches_num(&self, slot: NumSlot) -> bool {
        self.num[..self.num_len as usize]
            .iter()
            .any(|e| e.slot == slot)
    }

    /// Returns whether the effect changes nothing.
    pub fn is_empty(&self) -> bool {
        self.num_len == 0 && self.set.iter().all(|&w| w == 0) && self.clear.iter().all(|&w| w == 0)
    }

    /// Facts the effect sets (ascending index order).
    pub fn set_facts(&self) -> Vec<Fact> {
        collect_facts(&self.set)
    }

    /// Facts the effect clears (ascending index order).
    pub fn cleared_facts(&self) -> Vec<Fact> {
        collect_facts(&self.clear)
    }

    /// Numeric modifications of the effect in insertion order.
    pub fn num_effects(&self) -> &[NumEffect] {
        &self.num[..self.num_len as usize]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn facts_and_numeric_roundtrip() {
        let mut ws = WorldState::new();
        assert!(!ws.get_fact(0));
        ws.set_fact(0);
        ws.set_fact(255);
        assert!(ws.get_fact(0) && ws.get_fact(255) && !ws.get_fact(128));
        ws.clear_fact(0);
        assert!(!ws.get_fact(0) && ws.get_fact(255));

        ws.set_num(3, 12.5);
        ws.add_num(3, 0.5);
        assert_eq!(ws.num(3), 13.0);
        assert_eq!(ws.num(4), 0.0);
    }

    #[test]
    fn canonical_zero_and_nan() {
        let mut a = WorldState::new();
        let mut b = WorldState::new();
        a.set_num(0, -0.0);
        b.set_num(0, 0.0);
        assert_eq!(a, b);
        assert_eq!(a.fingerprint(), b.fingerprint());

        a.set_num(1, f32::NAN);
        b.set_num(1, -f32::NAN);
        assert_eq!(a, b);
        assert_eq!(a.fingerprint(), b.fingerprint());
    }

    #[test]
    fn condition_and_effect() {
        let cond = Condition::new()
            .require(1)
            .forbid(2)
            .num_ge(0, 10.0)
            .num_lt(1, 5.0);
        let mut ws = WorldState::new();
        assert_eq!(cond.unsatisfied_count(&ws), 2);
        assert!(!cond.is_satisfied(&ws));
        ws.set_fact(1);
        ws.set_num(0, 10.0);
        ws.set_num(1, 5.0);
        assert_eq!(cond.unsatisfied_count(&ws), 1);
        ws.set_num(1, 4.0);
        assert!(cond.is_satisfied(&ws));

        let eff = Effect::new()
            .clear(1)
            .set(2)
            .set(3)
            .clear(3)
            .add(1, 5.0)
            .set_num(0, 1.0);
        assert!(eff.touches_fact(1) && eff.touches_fact(3) && !eff.touches_fact(4));
        assert!(eff.touches_num(1) && !eff.touches_num(2));
        let ws2 = eff.apply_copy(&ws);
        assert!(!ws2.get_fact(1));
        assert!(ws2.get_fact(2));
        assert!(ws2.get_fact(3), "set wins over clear for the same fact");
        assert_eq!(ws2.num(1), 9.0);
        assert_eq!(ws2.num(0), 1.0);
        assert!(cond.is_satisfied(&ws));
    }
}
