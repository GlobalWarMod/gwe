//! GWE core: math, simulation clock, identifiers, typed event channels, logging and a lightweight
//! profiler.
//!
//! `gwe-core` is the shared foundation crate of the GlobalWar Engine. It has no game logic and no
//! platform dependencies; every other contract or engine crate may depend on it.

pub mod cvar_registry;
pub mod cvars;
pub mod event;
pub use cvars::{
    register_engine_cvars, CVarDef, CVarError, CVarFlags, CVarKind, CVarRow, CVars, CVarsSnapshot,
    SharedCVars, SetOutcome,
};
pub use cvar_registry::{cvar_value, ChangeHook, CVarRegistry};
pub mod id;
pub mod fixed_clock;
pub mod logging;
pub mod math;
pub mod object;
pub mod profile;
pub mod time;

pub use event::{channel, Channel, Receiver, Sender, TryIter};
pub use id::{EntityId, GenerationalIndex, Handle, SlotMap};
pub use logging::{debug, error, info, trace, warn};
pub use object::{ObjectId, ObjectIdError};
pub use math::{Mat4, Quat, Transform, Vec3};
pub use profile::{Profiler, ScopeTimer, Stat};
pub use time::{SimClock, Ticks, DEFAULT_TICK_HZ};
pub use fixed_clock::{fixed_step, interpolation_alpha, plan_fixed_steps, sanitize_remainder, StepPlan};
