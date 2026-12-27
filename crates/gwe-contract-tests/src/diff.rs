//! First-divergence localisation (plan 93, D1 + D2).
//!
//! [`first_divergence`] compares two canonical states of the same tick and
//! reports the first differing field: world fields first (by name), then
//! agents in `(id, generation)` order with their fields by name. The order is
//! fixed so that the same pair of states always yields the same answer.
//!
//! [`first_run_divergence`] walks two recorded runs: equal ticks are skipped
//! by their digest first, and only the first tick whose digests differ is
//! expanded into a field-level [`Diff`].

use crate::hash::StateHash;
use crate::state::{AgentKey, AgentState, Field, Scalar, TickSnapshot};
use std::fmt;

/// First differing field of two states.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Diff {
    /// Tick the difference belongs to (`a.tick` when the ticks themselves
    /// disagree).
    pub tick: u64,
    /// Agent the field belongs to; `None` for a world-level field.
    pub agent: Option<AgentKey>,
    /// Field name (`"hp"`, `"position.x"`, `"counters.moved"`), or the special
    /// names `"tick"` (tick numbers disagree) and `"presence"` (the agent
    /// exists on one side only).
    pub field: String,
    /// Value in the reference run `a`.
    pub a: Scalar,
    /// Value in the compared run `b`.
    pub b: Scalar,
}

impl Diff {
    /// `true` when the difference is a world-level field.
    pub fn is_world(&self) -> bool {
        self.agent.is_none()
    }
}

impl fmt::Display for Diff {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.agent {
            Some((id, generation)) => write!(
                f,
                "tick {} agent(id={id}, gen={generation}).{}: A={} B={}",
                self.tick, self.field, self.a, self.b
            )?,
            None => write!(
                f,
                "tick {} world.{}: A={} B={}",
                self.tick, self.field, self.a, self.b
            )?,
        }
        Ok(())
    }
}

/// Compares two canonical states and returns the first differing field.
///
/// Returns `None` when both states are equal field by field (then their
/// [`TickSnapshot::hash`] digests are equal as well, provided both states are
/// canonical, see [`TickSnapshot::validate`]).
pub fn first_divergence(a: &TickSnapshot, b: &TickSnapshot) -> Option<Diff> {
    if a.tick != b.tick {
        return Some(Diff {
            tick: a.tick,
            agent: None,
            field: "tick".to_owned(),
            a: Scalar::U64(a.tick),
            b: Scalar::U64(b.tick),
        });
    }
    let tick = a.tick;

    let mut world_a: Vec<&Field> = a.world.iter().collect();
    world_a.sort_by(|x, y| x.name.cmp(&y.name));
    let mut world_b: Vec<&Field> = b.world.iter().collect();
    world_b.sort_by(|x, y| x.name.cmp(&y.name));
    if let Some(diff) = first_field_diff(tick, None, &world_a, &world_b) {
        return Some(diff);
    }

    let mut agents_a: Vec<&AgentState> = a.agents.iter().collect();
    agents_a.sort_by_key(|agent| agent.key);
    let mut agents_b: Vec<&AgentState> = b.agents.iter().collect();
    agents_b.sort_by_key(|agent| agent.key);

    let (mut i, mut j) = (0, 0);
    loop {
        let left = agents_a.get(i);
        let right = agents_b.get(j);
        match (left, right) {
            (None, None) => return None,
            (Some(x), Some(y)) if x.key == y.key => {
                let mut fields_a: Vec<&Field> = x.fields.iter().collect();
                fields_a.sort_by(|p, q| p.name.cmp(&q.name));
                let mut fields_b: Vec<&Field> = y.fields.iter().collect();
                fields_b.sort_by(|p, q| p.name.cmp(&q.name));
                if let Some(diff) = first_field_diff(tick, Some(x.key), &fields_a, &fields_b) {
                    return Some(diff);
                }
                i += 1;
                j += 1;
            }
            (Some(x), Some(y)) if x.key < y.key => return Some(presence(tick, x.key, true, false)),
            (Some(_), Some(y)) => return Some(presence(tick, y.key, false, true)),
            (Some(x), None) => return Some(presence(tick, x.key, true, false)),
            (None, Some(y)) => return Some(presence(tick, y.key, false, true)),
        }
    }
}

fn presence(tick: u64, key: AgentKey, in_a: bool, in_b: bool) -> Diff {
    Diff {
        tick,
        agent: Some(key),
        field: "presence".to_owned(),
        a: Scalar::Bool(in_a),
        b: Scalar::Bool(in_b),
    }
}

/// Two name-sorted field lists: returns the first difference (a missing field
/// counts as [`Scalar::Empty`]).
fn first_field_diff(
    tick: u64,
    agent: Option<AgentKey>,
    a: &[&Field],
    b: &[&Field],
) -> Option<Diff> {
    let (mut i, mut j) = (0, 0);
    loop {
        let left = a.get(i);
        let right = b.get(j);
        match (left, right) {
            (None, None) => return None,
            (Some(x), Some(y)) if x.name == y.name => {
                if x.value != y.value {
                    return Some(Diff {
                        tick,
                        agent,
                        field: x.name.clone(),
                        a: x.value.clone(),
                        b: y.value.clone(),
                    });
                }
                i += 1;
                j += 1;
            }
            (Some(x), Some(y)) if x.name < y.name => {
                return Some(Diff {
                    tick,
                    agent,
                    field: x.name.clone(),
                    a: x.value.clone(),
                    b: Scalar::Empty,
                })
            }
            (Some(_), Some(y)) | (None, Some(y)) => {
                return Some(Diff {
                    tick,
                    agent,
                    field: y.name.clone(),
                    a: Scalar::Empty,
                    b: y.value.clone(),
                })
            }
            (Some(x), None) => {
                return Some(Diff {
                    tick,
                    agent,
                    field: x.name.clone(),
                    a: x.value.clone(),
                    b: Scalar::Empty,
                })
            }
        }
    }
}

/// Which run holds a tick that the other one does not.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Side {
    A,
    B,
}

/// First divergence of two recorded runs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RunDivergence {
    /// The tick is present in one run only.
    MissingTick { tick: u64, present_in: Side },
    /// Digests differ at `tick`, but the canonical fields are equal (only
    /// possible for non-canonical input with duplicate keys or field names).
    HashOnly {
        tick: u64,
        a: StateHash,
        b: StateHash,
    },
    /// Same tick, different state: the first differing field.
    State(Diff),
}

impl RunDivergence {
    /// Tick of the first divergence.
    pub fn tick(&self) -> u64 {
        match self {
            RunDivergence::MissingTick { tick, .. } => *tick,
            RunDivergence::HashOnly { tick, .. } => *tick,
            RunDivergence::State(diff) => diff.tick,
        }
    }
}

/// Locates the first divergent tick of two runs (D2): ticks present on one
/// side only are reported first, equal ticks are skipped by digest, and the
/// first tick with different digests is expanded into a field-level diff.
pub fn first_run_divergence(a: &[TickSnapshot], b: &[TickSnapshot]) -> Option<RunDivergence> {
    let mut order_a: Vec<usize> = (0..a.len()).collect();
    order_a.sort_by_key(|&index| a[index].tick);
    let mut order_b: Vec<usize> = (0..b.len()).collect();
    order_b.sort_by_key(|&index| b[index].tick);

    let (mut p, mut q) = (0, 0);
    loop {
        let left = order_a.get(p);
        let right = order_b.get(q);
        match (left, right) {
            (None, None) => return None,
            (Some(&x), Some(&y)) => {
                let (tick_a, tick_b) = (a[x].tick, b[y].tick);
                if tick_a == tick_b {
                    let (hash_a, hash_b) = (a[x].hash(), b[y].hash());
                    if hash_a != hash_b {
                        return match first_divergence(&a[x], &b[y]) {
                            Some(diff) => Some(RunDivergence::State(diff)),
                            None => Some(RunDivergence::HashOnly {
                                tick: tick_a,
                                a: hash_a,
                                b: hash_b,
                            }),
                        };
                    }
                    p += 1;
                    q += 1;
                } else if tick_a < tick_b {
                    return Some(RunDivergence::MissingTick {
                        tick: tick_a,
                        present_in: Side::A,
                    });
                } else {
                    return Some(RunDivergence::MissingTick {
                        tick: tick_b,
                        present_in: Side::B,
                    });
                }
            }
            (Some(&x), None) => {
                return Some(RunDivergence::MissingTick {
                    tick: a[x].tick,
                    present_in: Side::A,
                })
            }
            (None, Some(&y)) => {
                return Some(RunDivergence::MissingTick {
                    tick: b[y].tick,
                    present_in: Side::B,
                })
            }
        }
    }
}

impl fmt::Display for RunDivergence {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            RunDivergence::MissingTick { tick, present_in } => {
                write!(f, "tick {tick}: missing in {}", match present_in {
                    Side::A => "B",
                    Side::B => "A",
                })
            }
            RunDivergence::HashOnly { tick, a, b } => {
                write!(f, "tick {tick}: hash A={a} B={b}")
            }
            RunDivergence::State(diff) => write!(f, "{diff}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::AgentState;

    fn base(tick: u64) -> TickSnapshot {
        let mut snap = TickSnapshot::new(tick);
        snap.set_world("counters.moved", 10u64);
        snap.set_world("contacts.candidates", 0u64);
        let mut first = AgentState::new((1, 0));
        first.push("ammo", 30u32);
        first.push("hp", 100.0f32);
        first.push("position.x", 1.0f32);
        let mut second = AgentState::new((2, 0));
        second.push("ammo", 10u32);
        second.push("hp", 50.0f32);
        second.push("position.x", 2.0f32);
        snap.push_agent(first);
        snap.push_agent(second);
        snap
    }

    #[test]
    fn identical_states_have_no_divergence() {
        let a = base(5);
        let mut b = base(5);
        b.canonicalize();
        assert_eq!(first_divergence(&a, &b), None);
        assert_eq!(a.hash(), b.hash());
    }

    #[test]
    fn tick_mismatch_is_reported_first() {
        let a = base(5);
        let b = base(6);
        let diff = first_divergence(&a, &b).expect("tick mismatch");
        assert_eq!(diff.tick, 5);
        assert_eq!(diff.agent, None);
        assert_eq!(diff.field, "tick");
        assert_eq!(diff.a, Scalar::U64(5));
        assert_eq!(diff.b, Scalar::U64(6));
    }

    #[test]
    fn world_field_difference_is_reported_before_agents() {
        let a = base(5);
        let mut b = base(5);
        b.agents[1].fields[1].value = Scalar::from(49.0f32);
        b.world[0].value = Scalar::U64(11);
        let diff = first_divergence(&a, &b).expect("world difference");
        assert_eq!(diff.agent, None);
        assert_eq!(diff.field, "counters.moved");
        assert_eq!(diff.a, Scalar::U64(10));
        assert_eq!(diff.b, Scalar::U64(11));
    }

    #[test]
    fn agent_and_field_are_localised() {
        let a = base(5);
        let mut b = base(5);
        b.agents[1].fields[1].value = Scalar::from(49.0f32);
        let diff = first_divergence(&a, &b).expect("agent difference");
        assert_eq!(diff.tick, 5);
        assert_eq!(diff.agent, Some((2, 0)));
        assert_eq!(diff.field, "hp");
        assert_eq!(diff.a, Scalar::F32(50.0f32.to_bits()));
        assert_eq!(diff.b, Scalar::F32(49.0f32.to_bits()));
        assert!(diff.to_string().contains("agent(id=2, gen=0).hp"));

        // Same value but different bit pattern is still a divergence.
        let mut c = base(5);
        c.agents[0].fields[2].value = Scalar::F32((-1.0f32).to_bits());
        let diff = first_divergence(&a, &c).expect("-0.0 vs 0.0 bits");
        assert_eq!(diff.agent, Some((1, 0)));
        assert_eq!(diff.field, "position.x");
    }

    #[test]
    fn missing_and_extra_fields_report_empty() {
        let a = base(5);
        let mut b = base(5);
        b.agents[0].fields.pop(); // drop "position.x"
        let diff = first_divergence(&a, &b).expect("dropped field");
        assert_eq!(diff.field, "position.x");
        assert_eq!(diff.a, Scalar::F32(1.0f32.to_bits()));
        assert_eq!(diff.b, Scalar::Empty);

        let mut c = base(5);
        c.world.push(Field::new("extra", 1u64));
        let diff = first_divergence(&a, &c).expect("extra world field");
        assert_eq!(diff.field, "extra");
        assert_eq!(diff.a, Scalar::Empty);
        assert_eq!(diff.b, Scalar::U64(1));
    }

    #[test]
    fn missing_agent_is_reported_as_presence() {
        let a = base(5);
        let mut b = base(5);
        b.agents.remove(0);
        let diff = first_divergence(&a, &b).expect("missing agent");
        assert_eq!(diff.agent, Some((1, 0)));
        assert_eq!(diff.field, "presence");
        assert_eq!(diff.a, Scalar::Bool(true));
        assert_eq!(diff.b, Scalar::Bool(false));

        let reverse = first_divergence(&b, &a).expect("missing agent reversed");
        assert_eq!(reverse.a, Scalar::Bool(false));
        assert_eq!(reverse.b, Scalar::Bool(true));
    }

    fn run(ticks: std::ops::RangeInclusive<u64>) -> Vec<TickSnapshot> {
        ticks.map(base).collect()
    }

    #[test]
    fn equal_runs_have_no_divergence() {
        assert_eq!(first_run_divergence(&run(1..=8), &run(1..=8)), None);
    }

    #[test]
    fn divergence_at_first_middle_and_last_tick() {
        for bad_tick in [1u64, 5, 8] {
            let mut b = run(1..=8);
            let index = (bad_tick - 1) as usize;
            b[index].agents[0].fields[1].value = Scalar::from(99.0f32);
            // A later tick also differs to prove the first tick wins.
            if bad_tick < 8 {
                b[7].world[0].value = Scalar::U64(999);
            }
            match first_run_divergence(&run(1..=8), &b) {
                Some(RunDivergence::State(diff)) => {
                    assert_eq!(diff.tick, bad_tick);
                    assert_eq!(diff.agent, Some((1, 0)));
                    assert_eq!(diff.field, "hp");
                }
                other => panic!("expected state divergence at tick {bad_tick}, got {other:?}"),
            }
        }
    }

    #[test]
    fn missing_tick_is_reported() {
        let full = run(1..=4);
        let mut short = run(1..=4);
        short.remove(1);
        match first_run_divergence(&full, &short) {
            Some(divergence) => {
                assert_eq!(
                    divergence,
                    RunDivergence::MissingTick {
                        tick: 2,
                        present_in: Side::A
                    }
                );
                assert_eq!(divergence.tick(), 2);
            }
            None => panic!("expected missing tick"),
        }
        let mut shifted = run(1..=4);
        shifted.push(base(5));
        assert_eq!(
            first_run_divergence(&full, &shifted),
            Some(RunDivergence::MissingTick {
                tick: 5,
                present_in: Side::B
            })
        );
    }
}
