//! `gwe.actor.*` — live actor vitals (`hp`, `stamina`, `ammo`, `money`).
//!
//! | Lua | Meaning |
//! |---|---|
//! | `gwe.actor.state()` | `{ hp, max_hp, stamina, max_stamina, ammo, max_ammo, money }` |
//! | `gwe.actor.apply_damage(amount)` | subtracts hp, dispatches `player_damaged { damage, hp, max_hp }`, returns the same table |
//! | `gwe.actor.heal(amount)` | adds hp (clamped to `max_hp`), returns the new hp |
//! | `gwe.actor.change_hp(delta)` | additive hp change (positive heals, negative hurts; X-Ray `ChangeHealth` semantics), clamped to `0..=max_hp`, returns the new hp |
//! | `gwe.actor.change_stamina(delta)` | additive stamina change (X-Ray `ChangePower` semantics), clamped to `0..=max_stamina`, returns the new stamina |
//! | `gwe.actor.set_hp(hp)` / `set_stamina(s)` / `set_ammo(n)` | clamps + stores, returns the stored value |
//! | `gwe.actor.reload_ammo()` | sets `ammo = max_ammo`, returns it |
//! | `gwe.actor.set_money(n)` | sets the shared inventory wallet, dispatches `money_changed { money }` |
//!
//! `money` is not stored in [`ActorState`]: it always reads the shared
//! inventory wallet (`gwe.inventory.money()`), so both APIs agree.

use std::sync::{Arc, Mutex, MutexGuard};

use gwe_script::{NativeFn, ScriptError, ScriptHost, ScriptResult, ScriptValue};

use crate::error::LuaApiError;

use super::inventory::SharedInventory;
use super::{native, table};

/// Actor vitals (health / stamina / ammunition).
#[derive(Clone, Debug, PartialEq)]
pub struct ActorState {
    /// Current health points (`0..=max_hp`).
    pub hp: f32,
    /// Maximum health points (`> 0`).
    pub max_hp: f32,
    /// Current stamina (`0..=max_stamina`).
    pub stamina: f32,
    /// Maximum stamina (`> 0`).
    pub max_stamina: f32,
    /// Loaded rounds.
    pub ammo: u32,
    /// Magazine capacity.
    pub max_ammo: u32,
}

impl Default for ActorState {
    fn default() -> Self {
        Self {
            hp: 100.0,
            max_hp: 100.0,
            stamina: 100.0,
            max_stamina: 100.0,
            ammo: 0,
            max_ammo: 30,
        }
    }
}

impl ActorState {
    fn validate(&self) -> Result<(), String> {
        let Self { hp, max_hp, stamina, max_stamina, ammo, max_ammo } = *self;
        for (what, value) in [
            ("hp", hp),
            ("max_hp", max_hp),
            ("stamina", stamina),
            ("max_stamina", max_stamina),
        ] {
            if !value.is_finite() {
                return Err(format!("actor: {what} is not finite ({value})"));
            }
        }
        if max_hp <= 0.0 || max_stamina <= 0.0 {
            return Err(format!(
                "actor: max_hp {max_hp} / max_stamina {max_stamina} must be positive"
            ));
        }
        if !(0.0..=max_hp).contains(&hp) {
            return Err(format!("actor: hp {hp} outside 0..={max_hp}"));
        }
        if !(0.0..=max_stamina).contains(&stamina) {
            return Err(format!("actor: stamina {stamina} outside 0..={max_stamina}"));
        }
        if ammo > max_ammo {
            return Err(format!("actor: ammo {ammo} exceeds max_ammo {max_ammo}"));
        }
        Ok(())
    }

    /// Applies `amount` damage (negative values are ignored); returns the
    /// damage actually dealt.
    pub fn apply_damage(&mut self, amount: f32) -> f32 {
        let amount = if amount.is_finite() { amount.max(0.0) } else { 0.0 };
        let before = self.hp;
        self.hp = (self.hp - amount).clamp(0.0, self.max_hp.max(0.0));
        (before - self.hp).max(0.0)
    }

    /// Heals `amount` (negative values are ignored); returns the new hp.
    pub fn heal(&mut self, amount: f32) -> f32 {
        let amount = if amount.is_finite() { amount.max(0.0) } else { 0.0 };
        self.hp = (self.hp + amount).clamp(0.0, self.max_hp.max(0.0));
        self.hp
    }

    /// Sets hp (clamped to `0..=max_hp`); returns the stored value.
    pub fn set_hp(&mut self, hp: f32) -> f32 {
        if !hp.is_finite() { return self.hp; }
        self.hp = hp.clamp(0.0, self.max_hp.max(0.0));
        self.hp
    }

    /// Applies a health delta (X-Ray `ChangeHealth` semantics: positive heals,
    /// negative hurts), clamped to `0..=max_hp`; returns the new hp.
    pub fn change_hp(&mut self, delta: f32) -> f32 {
        let delta = if delta.is_finite() { delta } else { 0.0 };
        self.hp = (self.hp + delta).clamp(0.0, self.max_hp.max(0.0));
        self.hp
    }

    /// Sets stamina (clamped to `0..=max_stamina`); returns the stored value.
    pub fn set_stamina(&mut self, stamina: f32) -> f32 {
        if !stamina.is_finite() { return self.stamina; }
        self.stamina = stamina.clamp(0.0, self.max_stamina.max(0.0));
        self.stamina
    }

    /// Applies a stamina delta (X-Ray `ChangePower` semantics), clamped to
    /// `0..=max_stamina`; returns the new stamina.
    pub fn change_stamina(&mut self, delta: f32) -> f32 {
        let delta = if delta.is_finite() { delta } else { 0.0 };
        self.stamina = (self.stamina + delta).clamp(0.0, self.max_stamina.max(0.0));
        self.stamina
    }

    /// Sets the loaded ammo (clamped to `max_ammo`); returns the stored value.
    pub fn set_ammo(&mut self, ammo: u32) -> u32 {
        self.ammo = ammo.min(self.max_ammo);
        self.ammo
    }

    /// Refills the magazine; returns the stored ammo.
    pub fn reload_ammo(&mut self) -> u32 {
        self.ammo = self.max_ammo;
        self.ammo
    }
}

/// Snapshot of [`SharedActor`] combined with the inventory wallet.
#[derive(Clone, Debug, PartialEq)]
pub struct ActorSnapshot {
    /// Current health.
    pub hp: f32,
    /// Maximum health.
    pub max_hp: f32,
    /// Current stamina.
    pub stamina: f32,
    /// Maximum stamina.
    pub max_stamina: f32,
    /// Loaded rounds.
    pub ammo: u32,
    /// Magazine capacity.
    pub max_ammo: u32,
    /// Wallet balance (from the shared inventory).
    pub money: i64,
}

const CONDITION_TAG: u32 = u32::from_le_bytes(*b"ACT2");
const CONDITION_KEYS: [&str; 4] = ["radiation", "bleeding", "satiety", "psy_health"];
const DEFAULT_CONDITIONS: [f64; 4] = [0.0, 0.0, 1.0, 1.0];

fn validate_fraction(name: &str, value: f64) -> Result<(), String> {
    if !(0.0..=1.0).contains(&value) {
        return Err(format!("actor: {name} outside 0..=1"));
    }
    Ok(())
}

#[derive(Clone, Debug)]
struct ActorData {
    vitals: ActorState,
    conditions: [f64; 4],
}

/// Live actor state shared between the application and the Lua `gwe.actor.*`
/// API; the wallet (`money`) is the shared inventory's.
#[derive(Clone, Debug)]
pub struct SharedActor {
    state: Arc<Mutex<ActorData>>,
    inventory: SharedInventory,
}

impl Default for SharedActor {
    fn default() -> Self {
        Self::new(ActorState::default(), SharedInventory::empty())
    }
}

impl SharedActor {
    /// Wraps actor vitals + the wallet inventory.
    pub fn new(state: ActorState, inventory: SharedInventory) -> Self {
        let vitals = match state.validate() {
            Ok(()) => state,
            Err(error) => {
                log::warn!("invalid actor profile, using defaults: {error}");
                ActorState::default()
            }
        };
        Self {
            state: Arc::new(Mutex::new(ActorData { vitals, conditions: DEFAULT_CONDITIONS })),
            inventory,
        }
    }

    /// Legacy snapshots had normalized fields in the actor mirror only.
    pub fn migrate_conditions(&self, fractions: [Option<f64>; 6]) -> Result<(), String> {
        let mut state = self.lock();
        let mut next = state.clone();
        let keys = ["health", "power", "radiation", "bleeding", "satiety", "psy_health"];
        for (index, value) in fractions.into_iter().enumerate() {
            let Some(value) = value else { continue };
            validate_fraction(keys[index], value)?;
            match index {
                0 => next.vitals.hp = value as f32 * next.vitals.max_hp,
                1 => next.vitals.stamina = value as f32 * next.vitals.max_stamina,
                _ => next.conditions[index - 2] = value,
            }
        }
        *state = next;
        Ok(())
    }

    /// Shared inventory used for the wallet (`money`).
    pub fn inventory(&self) -> &SharedInventory {
        &self.inventory
    }

    fn lock(&self) -> MutexGuard<'_, ActorData> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Startup UI code must see its own writes without borrowing the live wallet.
    pub(crate) fn detached(&self) -> Self {
        Self {
            state: Arc::new(Mutex::new(self.lock().clone())),
            inventory: self.inventory.detached(),
        }
    }

    /// Current vitals + wallet snapshot.
    pub fn snapshot(&self) -> ActorSnapshot {
        let s = &self.lock().vitals;
        ActorSnapshot {
            hp: s.hp,
            max_hp: s.max_hp,
            stamina: s.stamina,
            max_stamina: s.max_stamina,
            ammo: s.ammo,
            max_ammo: s.max_ammo,
            money: self.inventory.money(),
        }
    }

    /// Applies damage; returns `(dealt, hp, max_hp)`.
    pub fn apply_damage(&self, amount: f32) -> (f32, f32, f32) {
        let s = &mut self.lock().vitals;
        let dealt = s.apply_damage(amount);
        (dealt, s.hp, s.max_hp)
    }

    /// Heals; returns the new hp.
    pub fn heal(&self, amount: f32) -> f32 {
        self.lock().vitals.heal(amount)
    }

    /// Sets hp (clamped); returns the stored value.
    pub fn set_hp(&self, hp: f32) -> f32 {
        self.lock().vitals.set_hp(hp)
    }

    /// Applies a health delta (clamped); returns the new hp.
    pub fn change_hp(&self, delta: f32) -> f32 {
        self.lock().vitals.change_hp(delta)
    }

    /// Sets stamina (clamped); returns the stored value.
    pub fn set_stamina(&self, stamina: f32) -> f32 {
        self.lock().vitals.set_stamina(stamina)
    }

    /// Applies a stamina delta (clamped); returns the new stamina.
    pub fn change_stamina(&self, delta: f32) -> f32 {
        self.lock().vitals.change_stamina(delta)
    }

    /// Sets loaded ammo (clamped); returns the stored value.
    pub fn set_ammo(&self, ammo: u32) -> u32 {
        self.lock().vitals.set_ammo(ammo)
    }

    /// Refills the magazine; returns the stored ammo.
    pub fn reload_ammo(&self) -> u32 {
        self.lock().vitals.reload_ammo()
    }

    /// Writes the actor vitals (`hp`, `max_hp`, `stamina`, `max_stamina`,
    /// `ammo`, `max_ammo`) to a save section payload (plan 44A).
    pub fn encode_state(&self, w: &mut gwe_save::Writer) {
        let data = self.lock();
        let s = &data.vitals;
        w.f32(s.hp);
        w.f32(s.max_hp);
        w.f32(s.stamina);
        w.f32(s.max_stamina);
        w.u32(s.ammo);
        w.u32(s.max_ammo);
        w.u32(CONDITION_TAG);
        for value in data.conditions {
            w.f64(value);
        }
    }

    /// Restores the actor vitals from a save section payload written by
    /// [`Self::encode_state`]. Non-finite or inconsistent values are rejected
    /// (the current state stays untouched).
    pub fn decode_state(&self, r: &mut gwe_save::Reader<'_>) -> Result<(), String> {
        let hp = r.f32().map_err(|e| format!("actor: hp: {e}"))?;
        let max_hp = r.f32().map_err(|e| format!("actor: max_hp: {e}"))?;
        let stamina = r.f32().map_err(|e| format!("actor: stamina: {e}"))?;
        let max_stamina = r.f32().map_err(|e| format!("actor: max_stamina: {e}"))?;
        let ammo = r.u32().map_err(|e| format!("actor: ammo: {e}"))?;
        let max_ammo = r.u32().map_err(|e| format!("actor: max_ammo: {e}"))?;
        let vitals = ActorState { hp, max_hp, stamina, max_stamina, ammo, max_ammo };
        vitals.validate()?;
        let mut conditions = DEFAULT_CONDITIONS;
        if !r.is_empty() {
            if r.u32().map_err(|e| e.to_string())? != CONDITION_TAG {
                return Err("actor: unknown condition payload".into());
            }
            for (key, value) in CONDITION_KEYS.iter().zip(&mut conditions) {
                *value = r.f64().map_err(|e| format!("actor: {key}: {e}"))?;
                validate_fraction(key, *value)?;
            }
        }
        *self.lock() = ActorData { vitals, conditions };
        Ok(())
    }
}

fn wrap<F>(host: &Arc<dyn ScriptHost>, name: &str, f: F) -> Result<(), LuaApiError>
where
    F: Fn(&[ScriptValue]) -> ScriptResult<ScriptValue> + Send + Sync + 'static,
{
    let native: NativeFn = native(f);
    host.register_fn(name, native)?;
    Ok(())
}

fn number_arg(args: &[ScriptValue], what: &str) -> ScriptResult<f32> {
    match args.first() {
        Some(ScriptValue::Number(n)) if (*n as f32).is_finite() => Ok(*n as f32),
        Some(ScriptValue::Int(n)) => Ok(*n as f32),
        _ => Err(ScriptError::native(format!(
            "gwe.actor.{what}: expected a number"
        ))),
    }
}

fn count_arg(args: &[ScriptValue], what: &str) -> ScriptResult<u32> {
    match args.first() {
        Some(ScriptValue::Int(n)) if *n >= 0 => u32::try_from(*n)
            .map_err(|_| ScriptError::native(format!("gwe.actor.{what}: number out of range"))),
        Some(ScriptValue::Number(n)) if (0.0..=f64::from(u32::MAX)).contains(n) && n.fract() == 0.0 => {
            Ok(*n as u32)
        }
        _ => Err(ScriptError::native(format!(
            "gwe.actor.{what}: expected a non-negative integer"
        ))),
    }
}

pub(crate) fn register(
    host: &Arc<dyn ScriptHost>,
    actor: &SharedActor,
) -> Result<(), LuaApiError> {
    let vitals = actor.clone();
    wrap(host, "gwe.actor._vital", move |args| {
        let Some(ScriptValue::Str(key)) = args.first() else {
            return Err(ScriptError::native("expected actor vital name"));
        };
        let mut data = vitals.lock();
        let value = match key.as_str() {
            "health" => f64::from(data.vitals.hp) / f64::from(data.vitals.max_hp),
            "power" => f64::from(data.vitals.stamina) / f64::from(data.vitals.max_stamina),
            "hp" => f64::from(data.vitals.hp),
            "max_hp" => f64::from(data.vitals.max_hp),
            "stamina" => f64::from(data.vitals.stamina),
            "max_stamina" => f64::from(data.vitals.max_stamina),
            _ => {
                let index = CONDITION_KEYS.iter().position(|k| *k == key.as_str())
                    .ok_or_else(|| ScriptError::native("unknown actor condition"))?;
                if let Some(value) = args.get(1) {
                    let n = match value {
                        ScriptValue::Number(n) => *n,
                        ScriptValue::Int(n) => *n as f64,
                        _ => return Err(ScriptError::native("expected actor condition number")),
                    };
                    validate_fraction(key, n).map_err(ScriptError::native)?;
                    data.conditions[index] = n;
                }
                data.conditions[index]
            }
        };
        Ok(ScriptValue::Number(value))
    })?;

    let state_actor = actor.clone();
    wrap(host, "gwe.actor._state", move |_args| {
        let s = state_actor.snapshot();
        Ok(table(vec![
            ("hp", ScriptValue::Number(f64::from(s.hp))),
            ("max_hp", ScriptValue::Number(f64::from(s.max_hp))),
            ("stamina", ScriptValue::Number(f64::from(s.stamina))),
            ("max_stamina", ScriptValue::Number(f64::from(s.max_stamina))),
            ("ammo", ScriptValue::Int(i64::from(s.ammo))),
            ("max_ammo", ScriptValue::Int(i64::from(s.max_ammo))),
            ("money", ScriptValue::Int(s.money)),
        ]))
    })?;

    let damage_actor = actor.clone();
    wrap(host, "gwe.actor._apply_damage", move |args| {
        let amount = number_arg(args, "apply_damage")?;
        let (dealt, hp, max_hp) = damage_actor.apply_damage(amount);
        Ok(table(vec![
            ("damage", ScriptValue::Number(f64::from(dealt))),
            ("hp", ScriptValue::Number(f64::from(hp))),
            ("max_hp", ScriptValue::Number(f64::from(max_hp))),
        ]))
    })?;

    let heal_actor = actor.clone();
    wrap(host, "gwe.actor._heal", move |args| {
        let amount = number_arg(args, "heal")?;
        Ok(ScriptValue::Number(f64::from(heal_actor.heal(amount))))
    })?;

    let hp_actor = actor.clone();
    wrap(host, "gwe.actor._set_hp", move |args| {
        let hp = number_arg(args, "set_hp")?;
        Ok(ScriptValue::Number(f64::from(hp_actor.set_hp(hp))))
    })?;

    let change_hp_actor = actor.clone();
    wrap(host, "gwe.actor._change_hp", move |args| {
        let delta = number_arg(args, "change_hp")?;
        Ok(ScriptValue::Number(f64::from(
            change_hp_actor.change_hp(delta),
        )))
    })?;

    let stamina_actor = actor.clone();
    wrap(host, "gwe.actor._set_stamina", move |args| {
        let stamina = number_arg(args, "set_stamina")?;
        Ok(ScriptValue::Number(f64::from(
            stamina_actor.set_stamina(stamina),
        )))
    })?;

    let change_stamina_actor = actor.clone();
    wrap(host, "gwe.actor._change_stamina", move |args| {
        let delta = number_arg(args, "change_stamina")?;
        Ok(ScriptValue::Number(f64::from(
            change_stamina_actor.change_stamina(delta),
        )))
    })?;

    let ammo_actor = actor.clone();
    wrap(host, "gwe.actor._set_ammo", move |args| {
        let ammo = count_arg(args, "set_ammo")?;
        Ok(ScriptValue::Int(i64::from(ammo_actor.set_ammo(ammo))))
    })?;

    let reload_actor = actor.clone();
    wrap(host, "gwe.actor._reload_ammo", move |_args| {
        Ok(ScriptValue::Int(i64::from(reload_actor.reload_ammo())))
    })?;

    Ok(())
}

/// Lua prelude of `gwe.actor.*` (evaluated once when the VM opens).
pub(crate) const ACTOR_PRELUDE: &str = r#"
gwe = gwe or {}
gwe.actor = gwe.actor or {}

local actor = gwe.actor

function actor.state()
    return actor._state()
end

function actor.apply_damage(amount)
    local res = actor._apply_damage(amount)
    if res and res.damage > 0 then
        gwe.events._dispatch("player_damaged", res)
    end
    return res
end

function actor.heal(amount)
    return actor._heal(amount)
end

function actor.set_hp(hp)
    return actor._set_hp(hp)
end

function actor.change_hp(delta)
    return actor._change_hp(delta)
end

function actor.set_stamina(stamina)
    return actor._set_stamina(stamina)
end

function actor.change_stamina(delta)
    return actor._change_stamina(delta)
end

function actor.set_ammo(n)
    return actor._set_ammo(n)
end

function actor.reload_ammo()
    return actor._reload_ammo()
end

function actor.set_money(n)
    local res = gwe.inventory._set_money(n)
    if type(res) == "table" and res.ok then
        gwe.events._dispatch("money_changed", { money = res.money })
        return res.money
    end
    return nil, (type(res) == "table" and res.err) or "gwe.actor.set_money failed"
end
"#;
