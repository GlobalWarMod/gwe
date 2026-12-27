//! Canonical state model and its per-tick digest (plan 93, D1 + D2).
//!
//! A [`TickSnapshot`] is a plain, self-contained tree of named scalar values:
//! world-level fields (`world`) plus one record per agent keyed by its logical
//! identity `(id, generation)`. Nothing here depends on working-crate types, so
//! synthetic states are cheap to build in unit tests and a working crate can
//! feed the model through a narrow adapter ([`crate::sim_adapter`]).
//!
//! Canonical form:
//! * world fields sorted by name;
//! * agents sorted by `(id, generation)`;
//! * per-agent fields sorted by name.
//!
//! [`TickSnapshot::hash`] applies that order on the fly, so the insertion order
//! of fields and agents never changes the digest. Duplicate field names or
//! duplicate agent keys are not canonical; [`TickSnapshot::validate`] reports
//! them.

use crate::hash::{Hasher, StateHash};
use std::fmt;

/// Stable logical identity of an agent: world id and respawn generation.
pub type AgentKey = (u32, u32);

/// One canonical scalar value of a state field.
///
/// Floats are stored as raw bit patterns: the comparison is bit-exact on the
/// authoritative machine (plan 93 D2 item 2), so `-0.0` vs `0.0` and distinct
/// `NaN` payloads are distinguished instead of being silently equal.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Scalar {
    /// Field is absent (an agent has no goal / no target / no brain, ...).
    Empty,
    Bool(bool),
    U32(u32),
    U64(u64),
    I32(i32),
    I64(i64),
    /// Raw `f32` bit pattern.
    F32(u32),
    /// Raw `f64` bit pattern.
    F64(u64),
    /// Static text (attitude class, speed source, schema tag).
    Text(&'static str),
    /// Ordered `u32` list (GOAP plan, per-squad counters).
    U32Seq(Vec<u32>),
    /// Ordered `u64` list (GOAP fact words).
    U64Seq(Vec<u64>),
    /// Ordered `f32` list as raw bit patterns (GOAP numeric slots).
    F32Seq(Vec<u32>),
}

impl Scalar {
    /// Feeds the canonical encoding of the value into `h`: a one-byte tag, then
    /// the payload (length-prefixed for dynamically sized variants).
    pub(crate) fn encode(&self, h: &mut Hasher) {
        match self {
            Scalar::Empty => h.u8(0),
            Scalar::Bool(v) => {
                h.u8(1);
                h.u8(u8::from(*v));
            }
            Scalar::U32(v) => {
                h.u8(2);
                h.u32(*v);
            }
            Scalar::U64(v) => {
                h.u8(3);
                h.u64(*v);
            }
            Scalar::I32(v) => {
                h.u8(4);
                h.i32(*v);
            }
            Scalar::I64(v) => {
                h.u8(5);
                h.i64(*v);
            }
            Scalar::F32(bits) => {
                h.u8(6);
                h.u32(*bits);
            }
            Scalar::F64(bits) => {
                h.u8(7);
                h.u64(*bits);
            }
            Scalar::Text(text) => {
                h.u8(8);
                h.text(text);
            }
            Scalar::U32Seq(values) => {
                h.u8(9);
                h.u64(values.len() as u64);
                for v in values {
                    h.u32(*v);
                }
            }
            Scalar::U64Seq(values) => {
                h.u8(10);
                h.u64(values.len() as u64);
                for v in values {
                    h.u64(*v);
                }
            }
            Scalar::F32Seq(values) => {
                h.u8(11);
                h.u64(values.len() as u64);
                for v in values {
                    h.u32(*v);
                }
            }
        }
    }
}

impl fmt::Display for Scalar {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Scalar::Empty => write!(f, "<empty>"),
            Scalar::Bool(v) => write!(f, "{v}"),
            Scalar::U32(v) => write!(f, "{v}"),
            Scalar::U64(v) => write!(f, "{v}"),
            Scalar::I32(v) => write!(f, "{v}"),
            Scalar::I64(v) => write!(f, "{v}"),
            Scalar::F32(bits) => write!(f, "{} [0x{bits:08x}]", f32::from_bits(*bits)),
            Scalar::F64(bits) => write!(f, "{} [0x{bits:016x}]", f64::from_bits(*bits)),
            Scalar::Text(text) => write!(f, "{text:?}"),
            Scalar::U32Seq(values) => write!(f, "{values:?}"),
            Scalar::U64Seq(values) => {
                write!(f, "[")?;
                for (i, v) in values.iter().enumerate() {
                    if i > 0 {
                        write!(f, ", ")?;
                    }
                    write!(f, "0x{v:016x}")?;
                }
                write!(f, "]")
            }
            Scalar::F32Seq(values) => {
                write!(f, "[")?;
                for (i, bits) in values.iter().enumerate() {
                    if i > 0 {
                        write!(f, ", ")?;
                    }
                    write!(f, "{} [0x{bits:08x}]", f32::from_bits(*bits))?;
                }
                write!(f, "]")
            }
        }
    }
}

impl From<bool> for Scalar {
    fn from(v: bool) -> Self {
        Scalar::Bool(v)
    }
}

impl From<u32> for Scalar {
    fn from(v: u32) -> Self {
        Scalar::U32(v)
    }
}

impl From<u64> for Scalar {
    fn from(v: u64) -> Self {
        Scalar::U64(v)
    }
}

impl From<i32> for Scalar {
    fn from(v: i32) -> Self {
        Scalar::I32(v)
    }
}

impl From<i64> for Scalar {
    fn from(v: i64) -> Self {
        Scalar::I64(v)
    }
}

impl From<f32> for Scalar {
    fn from(v: f32) -> Self {
        Scalar::F32(v.to_bits())
    }
}

impl From<f64> for Scalar {
    fn from(v: f64) -> Self {
        Scalar::F64(v.to_bits())
    }
}

impl From<&'static str> for Scalar {
    fn from(v: &'static str) -> Self {
        Scalar::Text(v)
    }
}

impl From<Option<u32>> for Scalar {
    fn from(v: Option<u32>) -> Self {
        v.map_or(Scalar::Empty, Scalar::U32)
    }
}

impl From<Option<u64>> for Scalar {
    fn from(v: Option<u64>) -> Self {
        v.map_or(Scalar::Empty, Scalar::U64)
    }
}

impl From<Option<bool>> for Scalar {
    fn from(v: Option<bool>) -> Self {
        v.map_or(Scalar::Empty, Scalar::Bool)
    }
}

impl From<Option<i32>> for Scalar {
    fn from(v: Option<i32>) -> Self {
        v.map_or(Scalar::Empty, Scalar::I32)
    }
}

impl From<Option<&'static str>> for Scalar {
    fn from(v: Option<&'static str>) -> Self {
        v.map_or(Scalar::Empty, Scalar::Text)
    }
}

impl From<Vec<u32>> for Scalar {
    fn from(v: Vec<u32>) -> Self {
        Scalar::U32Seq(v)
    }
}

impl From<Vec<u64>> for Scalar {
    fn from(v: Vec<u64>) -> Self {
        Scalar::U64Seq(v)
    }
}

/// One named canonical value.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Field {
    pub name: String,
    pub value: Scalar,
}

impl Field {
    pub fn new(name: impl Into<String>, value: impl Into<Scalar>) -> Self {
        Self {
            name: name.into(),
            value: value.into(),
        }
    }
}

/// Canonical state of one agent.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgentState {
    /// Logical identity `(id, generation)`.
    pub key: AgentKey,
    pub fields: Vec<Field>,
}

impl AgentState {
    pub fn new(key: AgentKey) -> Self {
        Self {
            key,
            fields: Vec::new(),
        }
    }

    /// Appends a field (insertion order is irrelevant for hashing/comparison).
    pub fn push(&mut self, name: impl Into<String>, value: impl Into<Scalar>) -> &mut Self {
        self.fields.push(Field::new(name, value));
        self
    }

    /// Sorts the agent's fields by name (canonical form).
    pub fn canonicalize(&mut self) {
        self.fields.sort_by(|a, b| a.name.cmp(&b.name));
    }
}

/// Canonical state of the world at one tick.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TickSnapshot {
    /// Logical tick the state was captured after.
    pub tick: u64,
    /// World-level fields (counters, workload, queues, physics characters).
    pub world: Vec<Field>,
    /// Per-agent records; canonical order is ascending [`AgentKey`].
    pub agents: Vec<AgentState>,
}

impl TickSnapshot {
    pub fn new(tick: u64) -> Self {
        Self {
            tick,
            world: Vec::new(),
            agents: Vec::new(),
        }
    }

    /// Appends a world-level field.
    pub fn set_world(&mut self, name: impl Into<String>, value: impl Into<Scalar>) -> &mut Self {
        self.world.push(Field::new(name, value));
        self
    }

    /// Appends a complete agent record.
    pub fn push_agent(&mut self, agent: AgentState) -> &mut Self {
        self.agents.push(agent);
        self
    }

    /// Sorts world fields and per-agent fields by name and agents by key.
    pub fn canonicalize(&mut self) {
        self.world.sort_by(|a, b| a.name.cmp(&b.name));
        self.agents.sort_by_key(|a| a.key);
        for agent in &mut self.agents {
            agent.canonicalize();
        }
    }

    /// Copy of the snapshot keeping only the fields for which `keep` returns
    /// `true` (`None` = world-level field, `Some(key)` = field of that agent;
    /// agents without remaining fields are dropped). Used to compare a
    /// projection of the state, e.g. the continuation state without
    /// run-accumulated aggregates (plan 93 §5 D2 item 3).
    pub fn filtered(&self, keep: impl Fn(Option<AgentKey>, &str) -> bool) -> TickSnapshot {
        let mut out = TickSnapshot::new(self.tick);
        out.world = self
            .world
            .iter()
            .filter(|field| keep(None, &field.name))
            .cloned()
            .collect();
        for agent in &self.agents {
            let fields: Vec<Field> = agent
                .fields
                .iter()
                .filter(|field| keep(Some(agent.key), &field.name))
                .cloned()
                .collect();
            if !fields.is_empty() {
                out.agents.push(AgentState {
                    key: agent.key,
                    fields,
                });
            }
        }
        out
    }

    /// Checks the canonical-form invariants that [`TickSnapshot::canonicalize`]
    /// cannot repair: unique agent keys and unique field names.
    pub fn validate(&self) -> Result<(), CanonicalError> {
        let mut names: Vec<&str> = self.world.iter().map(|f| f.name.as_str()).collect();
        names.sort_unstable();
        if let Some(pair) = names.windows(2).find(|pair| pair[0] == pair[1]) {
            return Err(CanonicalError::DuplicateWorldField(pair[0].to_owned()));
        }
        let mut keys: Vec<AgentKey> = self.agents.iter().map(|a| a.key).collect();
        keys.sort_unstable();
        if let Some(pair) = keys.windows(2).find(|pair| pair[0] == pair[1]) {
            return Err(CanonicalError::DuplicateAgent(pair[0]));
        }
        for agent in &self.agents {
            let mut names: Vec<&str> = agent.fields.iter().map(|f| f.name.as_str()).collect();
            names.sort_unstable();
            if let Some(pair) = names.windows(2).find(|pair| pair[0] == pair[1]) {
                return Err(CanonicalError::DuplicateAgentField {
                    key: agent.key,
                    field: pair[0].to_owned(),
                });
            }
        }
        Ok(())
    }

    /// Canonical digest of this tick (plan 93, D2).
    ///
    /// The stream is: tick, world field count, sorted world fields, agent
    /// count, then agents in key order with their fields sorted by name. Every
    /// field is its length-prefixed name followed by the tagged scalar
    /// encoding. Insertion order of fields/agents does not affect the digest.
    pub fn hash(&self) -> StateHash {
        let mut h = Hasher::new();
        h.u64(self.tick);

        let mut world: Vec<&Field> = self.world.iter().collect();
        world.sort_by(|a, b| a.name.cmp(&b.name));
        h.u64(world.len() as u64);
        for field in world {
            h.bytes(field.name.as_bytes());
            field.value.encode(&mut h);
        }

        let mut agents: Vec<&AgentState> = self.agents.iter().collect();
        agents.sort_by_key(|a| a.key);
        h.u64(agents.len() as u64);
        for agent in agents {
            h.u32(agent.key.0);
            h.u32(agent.key.1);
            let mut fields: Vec<&Field> = agent.fields.iter().collect();
            fields.sort_by(|a, b| a.name.cmp(&b.name));
            h.u64(fields.len() as u64);
            for field in fields {
                h.bytes(field.name.as_bytes());
                field.value.encode(&mut h);
            }
        }
        h.finish()
    }
}

/// Canonical-form violation reported by [`TickSnapshot::validate`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CanonicalError {
    DuplicateAgent(AgentKey),
    DuplicateWorldField(String),
    DuplicateAgentField { key: AgentKey, field: String },
}

impl fmt::Display for CanonicalError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CanonicalError::DuplicateAgent(key) => {
                write!(f, "duplicate agent key ({}, {})", key.0, key.1)
            }
            CanonicalError::DuplicateWorldField(name) => {
                write!(f, "duplicate world field {name:?}")
            }
            CanonicalError::DuplicateAgentField { key, field } => write!(
                f,
                "duplicate field {field:?} on agent ({}, {})",
                key.0, key.1
            ),
        }
    }
}

impl std::error::Error for CanonicalError {}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(tick: u64) -> TickSnapshot {
        let mut agent = AgentState::new((7, 1));
        agent.push("hp", 100.0f32);
        agent.push("ammo", 30u32);
        agent.push("plan", vec![1u32, 2, 3]);
        let mut snap = TickSnapshot::new(tick);
        snap.set_world("counters.moved", 4u64);
        snap.set_world("contacts.colliding", 0u64);
        snap.push_agent(agent);
        snap
    }

    #[test]
    fn hash_ignores_insertion_order() {
        let a = sample(12);

        let mut b = TickSnapshot::new(12);
        b.set_world("contacts.colliding", 0u64);
        b.set_world("counters.moved", 4u64);
        let mut agent = AgentState::new((7, 1));
        agent.push("plan", vec![1u32, 2, 3]);
        agent.push("ammo", 30u32);
        agent.push("hp", 100.0f32);
        b.push_agent(agent);

        assert_eq!(a.hash(), b.hash());

        let mut c = TickSnapshot::new(12);
        c.set_world("counters.moved", 4u64);
        c.set_world("contacts.colliding", 0u64);
        let mut second = AgentState::new((3, 4));
        second.push("hp", 50.0f32);
        let mut first = AgentState::new((2, 9));
        first.push("hp", 75.0f32);
        c.push_agent(second);
        c.push_agent(first);

        let mut d = TickSnapshot::new(12);
        d.set_world("contacts.colliding", 0u64);
        d.set_world("counters.moved", 4u64);
        let mut first = AgentState::new((2, 9));
        first.push("hp", 75.0f32);
        let mut second = AgentState::new((3, 4));
        second.push("hp", 50.0f32);
        d.push_agent(first);
        d.push_agent(second);

        assert_eq!(c.hash(), d.hash());
    }

    #[test]
    fn canonicalize_matches_hash_order() {
        let raw = {
            let mut s = TickSnapshot::new(3);
            s.set_world("b", 2u64);
            s.set_world("a", 1u64);
            let mut agent = AgentState::new((5, 2));
            agent.push("z", true);
            agent.push("a", false);
            s.push_agent(agent);
            s.push_agent(AgentState::new((1, 1)));
            s
        };
        let before = raw.hash();
        let mut canonical = raw.clone();
        canonical.canonicalize();
        assert_eq!(before, canonical.hash());
        assert_eq!(canonical.validate(), Ok(()));
    }

    #[test]
    fn hash_changes_with_tick_state_and_field_tags() {
        let base = sample(12);
        assert_ne!(base.hash(), sample(13).hash());
        let mut hp = base.clone();
        hp.agents[0].fields[0].value = Scalar::from(99.0f32);
        assert_ne!(base.hash(), hp.hash());

        // Same numeric bits under a different scalar type tag must not collide.
        let mut as_f32 = TickSnapshot::new(1);
        as_f32.set_world("v", Scalar::F32(1));
        let mut as_u32 = TickSnapshot::new(1);
        as_u32.set_world("v", Scalar::U32(1));
        assert_ne!(as_f32.hash(), as_u32.hash());
    }
    #[test]
    fn validate_reports_duplicates() {
        let mut snap = TickSnapshot::new(1);
        snap.set_world("a", 1u64);
        snap.set_world("a", 2u64);
        assert_eq!(
            snap.validate(),
            Err(CanonicalError::DuplicateWorldField("a".into()))
        );

        let mut snap = TickSnapshot::new(1);
        snap.push_agent(AgentState::new((1, 1)));
        snap.push_agent(AgentState::new((1, 1)));
        assert_eq!(snap.validate(), Err(CanonicalError::DuplicateAgent((1, 1))));

        let mut snap = TickSnapshot::new(1);
        let mut agent = AgentState::new((1, 1));
        agent.push("hp", 1.0f32);
        agent.push("hp", 2.0f32);
        snap.push_agent(agent);
        assert!(matches!(
            snap.validate(),
            Err(CanonicalError::DuplicateAgentField { .. })
        ));
    }

    #[test]
    fn scalar_display_is_diagnostic() {
        assert_eq!(Scalar::Empty.to_string(), "<empty>");
        assert_eq!(Scalar::F32(0.5f32.to_bits()).to_string(), "0.5 [0x3f000000]");
        assert_eq!(Scalar::U64(42).to_string(), "42");
    }
}
