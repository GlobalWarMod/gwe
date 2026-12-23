//! Typed gameplay events (world -> Lua) and their mapping to [`EventBatch`].
//!
//! | [`GweEvent`] | Lua event name | `subject` | `int` | `number` | `text` |
//! |---|---|---|---|---|---|
//! | [`GweEvent::GoalReached`] | `goal_reached` | entity | `0` | `0.0` | goal name |
//! | [`GweEvent::EntityMoved`] | `entity_moved` | entity | `0` | `0.0` | — |
//! | [`GweEvent::Damage`] | `damage` | entity | `0` | amount | — |
//! | [`GweEvent::SimTick`] | `sim_tick` | `0` | tick | `0.0` | — |
//!
//! Positions are not part of the 5-slot event payload: emitting a
//! [`GweEvent::EntityMoved`] or [`GweEvent::GoalReached`] updates the shared
//! [`crate::WorldView`] snapshot instead (when enabled in
//! [`crate::LuaApiConfig::sync_world_view_from_events`]), and Lua reads the
//! position with `gwe.entity_pos(ev.subject)`.

use gwe_script::{EventBatch, Sym};
use gwe_script_lua::Vector;

use crate::world::WorldView;

/// Lua event name of [`GweEvent::GoalReached`].
pub const EVENT_GOAL_REACHED: &str = "goal_reached";
/// Lua event name of [`GweEvent::EntityMoved`].
pub const EVENT_ENTITY_MOVED: &str = "entity_moved";
/// Lua event name of [`GweEvent::Damage`].
pub const EVENT_DAMAGE: &str = "damage";
/// Lua event name of [`GweEvent::SimTick`].
pub const EVENT_SIM_TICK: &str = "sim_tick";

/// Typed, plain-old-data event produced by the simulation for Lua mods.
#[derive(Clone, Debug, PartialEq)]
pub enum GweEvent {
    /// An entity arrived at its goal (`goal_reached`).
    GoalReached {
        /// Entity that reached the goal.
        entity: u64,
        /// Goal name / id, delivered as the event's `text` field.
        goal: String,
        /// Arrival position; becomes the entity's snapshot position.
        pos: Vector,
    },
    /// An entity moved (`entity_moved`); `pos` becomes its snapshot position.
    EntityMoved {
        /// Entity that moved.
        entity: u64,
        /// New position.
        pos: Vector,
    },
    /// An entity took damage (`damage`); `amount` is delivered as `number`.
    Damage {
        /// Damaged entity.
        entity: u64,
        /// Damage amount.
        amount: f64,
    },
    /// One simulation tick passed (`sim_tick`); the tick number is `int`.
    SimTick {
        /// Simulation tick counter.
        tick: u64,
    },
}

impl GweEvent {
    /// Lua name of the event (`goal_reached`, `entity_moved`, `damage`, `sim_tick`).
    pub fn name(&self) -> &'static str {
        match self {
            Self::GoalReached { .. } => EVENT_GOAL_REACHED,
            Self::EntityMoved { .. } => EVENT_ENTITY_MOVED,
            Self::Damage { .. } => EVENT_DAMAGE,
            Self::SimTick { .. } => EVENT_SIM_TICK,
        }
    }
}

/// Interns the event names lazily so a batch with many events of one kind
/// looks every name up only once.
#[derive(Default)]
struct NameSyms {
    goal_reached: Option<Sym>,
    entity_moved: Option<Sym>,
    damage: Option<Sym>,
    sim_tick: Option<Sym>,
}

fn cached(slot: &mut Option<Sym>, batch: &mut EventBatch, name: &str) -> Sym {
    match slot {
        Some(sym) => *sym,
        None => {
            let sym = batch.symbols.intern(name);
            *slot = Some(sym);
            sym
        }
    }
}

/// Converts typed events into one contract [`EventBatch`].
///
/// When `view` is given, positions carried by `EntityMoved`/`GoalReached`
/// update the snapshot before the batch is returned (so Lua handlers woken by
/// the batch read fresh positions through `gwe.entity_pos`). Returns the batch
/// and the number of events pushed.
pub(crate) fn build_batch<I>(
    events: I,
    view: Option<&WorldView>,
) -> (EventBatch, usize)
where
    I: IntoIterator<Item = GweEvent>,
{
    let iter = events.into_iter();
    let (lower, _) = iter.size_hint();
    let mut batch = EventBatch::with_capacity(lower);
    let mut names = NameSyms::default();
    let mut count = 0usize;
    for event in iter {
        count += 1;
        match event {
            GweEvent::GoalReached { entity, goal, pos } => {
                if let Some(view) = view {
                    view.set_position(entity, pos);
                }
                let name = cached(&mut names.goal_reached, &mut batch, EVENT_GOAL_REACHED);
                let text = batch.symbols.intern(&goal);
                batch.push_named(name, entity, 0, 0.0, text);
            }
            GweEvent::EntityMoved { entity, pos } => {
                if let Some(view) = view {
                    view.set_position(entity, pos);
                }
                let name = cached(&mut names.entity_moved, &mut batch, EVENT_ENTITY_MOVED);
                batch.push_named(name, entity, 0, 0.0, Sym::EMPTY);
            }
            GweEvent::Damage { entity, amount } => {
                let name = cached(&mut names.damage, &mut batch, EVENT_DAMAGE);
                batch.push_named(name, entity, 0, amount, Sym::EMPTY);
            }
            GweEvent::SimTick { tick } => {
                let name = cached(&mut names.sim_tick, &mut batch, EVENT_SIM_TICK);
                batch.push_named(name, 0, tick as i64, 0.0, Sym::EMPTY);
            }
        }
    }
    (batch, count)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn name_of(batch: &EventBatch, index: usize) -> String {
        batch
            .symbols
            .get(batch.events[index].name)
            .unwrap_or("<none>")
            .to_owned()
    }

    #[test]
    fn maps_every_event_to_its_payload_slots() {
        let view = WorldView::new();
        let (batch, count) = build_batch(
            [
                GweEvent::GoalReached {
                    entity: 7,
                    goal: "patrol".into(),
                    pos: Vector::new(1.0, 2.0, 3.0),
                },
                GweEvent::EntityMoved {
                    entity: 8,
                    pos: Vector::new(4.0, 5.0, 6.0),
                },
                GweEvent::Damage {
                    entity: 9,
                    amount: 12.5,
                },
                GweEvent::SimTick { tick: 42 },
            ],
            Some(&view),
        );
        assert_eq!(count, 4);
        assert_eq!(batch.events.len(), 4);

        assert_eq!(name_of(&batch, 0), "goal_reached");
        assert_eq!(batch.events[0].subject, 7);
        assert_eq!(batch.symbols.get(batch.events[0].text), Some("patrol"));
        assert_eq!(view.position(7), Some(Vector::new(1.0, 2.0, 3.0)));

        assert_eq!(name_of(&batch, 1), "entity_moved");
        assert_eq!(batch.events[1].subject, 8);
        assert_eq!(view.position(8), Some(Vector::new(4.0, 5.0, 6.0)));

        assert_eq!(name_of(&batch, 2), "damage");
        assert_eq!(batch.events[2].subject, 9);
        assert_eq!(batch.events[2].number, 12.5);

        assert_eq!(name_of(&batch, 3), "sim_tick");
        assert_eq!(batch.events[3].int, 42);
        assert_eq!(batch.events[3].subject, 0);
    }

    #[test]
    fn names_are_interned_once_per_batch() {
        let events = vec![
            GweEvent::SimTick { tick: 1 },
            GweEvent::SimTick { tick: 2 },
            GweEvent::Damage {
                entity: 1,
                amount: 1.0,
            },
        ];
        let (batch, count) = build_batch(events, None);
        assert_eq!(count, 3);
        // "", "sim_tick", "damage" -> 3 strings for 3 events of 2 kinds.
        assert_eq!(batch.symbols.len(), 3);
        assert_eq!(batch.events[0].name, batch.events[1].name);
    }

    #[test]
    fn event_names_are_stable() {
        assert_eq!(
            GweEvent::GoalReached {
                entity: 0,
                goal: String::new(),
                pos: Vector::ZERO
            }
            .name(),
            "goal_reached"
        );
        assert_eq!(
            GweEvent::EntityMoved {
                entity: 0,
                pos: Vector::ZERO
            }
            .name(),
            "entity_moved"
        );
        assert_eq!(
            GweEvent::Damage {
                entity: 0,
                amount: 0.0
            }
            .name(),
            "damage"
        );
        assert_eq!(GweEvent::SimTick { tick: 0 }.name(), "sim_tick");
    }
}
