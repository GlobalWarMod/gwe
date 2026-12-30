//! Gameplay Lua API shared state (waves 15B/15C).
//!
//! * [`SharedItems`] — read-only item registry (`gwe.items.*`).
//! * [`SharedInventory`] — live inventory + money wallet (`gwe.inventory.*`).
//! * [`SharedActor`] — live actor vitals (`gwe.actor.*`); `money` is read
//!   from / written to the shared inventory so both APIs see one wallet.
//! * [`EventValue`] — payload value of named gameplay events dispatched to
//!   `gwe.events.on(name, fn)` handlers (`item_picked`, `player_damaged`,
//!   `money_changed`; also user events via `gwe.events.emit`).
//!
//! The handles are created by the application (`gwe-app`), passed through
//! [`crate::LuaApiConfig`] and shared with the VM natives through `Arc`s;
//! Lua never blocks the frame path (all accessors lock a small mutex).

pub(crate) mod actor;
pub(crate) mod equipment;
pub(crate) mod events;
pub(crate) mod inventory;
pub(crate) mod items;

pub use actor::{ActorSnapshot, ActorState, ConditionRates, SharedActor};
pub use equipment::SharedEquipment;
pub use events::EventValue;
pub use inventory::SharedInventory;
pub use items::SharedItems;

use std::sync::Arc;

use gwe_script::{NativeFn, ScriptHost, ScriptValue};

use crate::error::LuaApiError;

/// Wraps a closure as a contract-level [`NativeFn`].
pub(crate) fn native<F>(function: F) -> NativeFn
where
    F: Fn(&[ScriptValue]) -> gwe_script::ScriptResult<ScriptValue> + Send + Sync + 'static,
{
    Arc::new(function)
}

/// Builds a Lua table from named fields.
pub(crate) fn table(entries: Vec<(&str, ScriptValue)>) -> ScriptValue {
    ScriptValue::Table(
        entries
            .into_iter()
            .map(|(key, value)| (ScriptValue::Str(key.to_owned()), value))
            .collect(),
    )
}

/// Builds a 1-based Lua array from values.
pub(crate) fn array(values: Vec<ScriptValue>) -> ScriptValue {
    ScriptValue::Table(
        values
            .into_iter()
            .enumerate()
            .map(|(index, value)| (ScriptValue::Int(index as i64 + 1), value))
            .collect(),
    )
}

/// Registers every gameplay native (`gwe.items.*`, `gwe.inventory.*`,
/// `gwe.actor.*`, including the equipment / upgrade bindings) on the VM.
pub(crate) fn register_all(
    host: &Arc<dyn ScriptHost>,
    items: &SharedItems,
    inventory: &SharedInventory,
    actor: &SharedActor,
    equipment: &SharedEquipment,
) -> Result<(), LuaApiError> {
    items::register(host, items)?;
    inventory::register(host, inventory, items)?;
    actor::register(host, actor)?;
    equipment::register(host, equipment, inventory, items)?;
    Ok(())
}
