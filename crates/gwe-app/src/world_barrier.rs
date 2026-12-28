//! World identity, session binding and the world-change barrier (plan 62 §4 T3).
//!
//! # Why
//!
//! `gwe_net_session::net_app` registers a live session by the `ThreadId` of the
//! thread that created it, and `save_app::load::check_local_load_allowed`
//! checked "is a session active **on the calling thread**". That is only a
//! single-thread guard: as soon as the network session or the save load runs
//! on another thread (the world owner moved off the window thread, a loader
//! thread, a worker), the check answers "no session" and a local load replaces
//! the world under a live session. The global indicator "any session exists"
//! is also wrong with two worlds in one process: one world's session blocked
//! the other world's load.
//!
//! # What
//!
//! Every loaded world gets a [`WorldId`] and an [`Epoch`]. A live session is
//! bound to the **world it drives** together with its role ([`WorldRole`]) —
//! not to a thread. The local-load policy asks about the world, not the
//! caller: [`check_local_load_for`]. The thread-based legacy check of
//! `gwe_net_session` is kept as an additional refusal only (it can no longer
//! permit anything).
//!
//! # World-change barrier
//!
//! [`WorldSwitch`] is the explicit state machine of a world replacement (map
//! change, F9 load, `load <slot>` in the console, a new host session):
//!
//! 1. [`WorldSwitch::begin`] — closes command acceptance for the old epoch
//!    (every command carries the epoch; `accepts_command_epoch` turns false);
//! 2. [`WorldSwitch::drain`] — polls for acknowledgements from tasks of the
//!    old epoch at a safe point and reports what was finished/cancelled. It never
//!    joins a thread, waits for the VM or for disk;
//! 3. [`WorldSwitch::verify`] — confirms the exact slot revision and epoch the
//!    switch targets; the caller validates the decoded payload in a temporary
//!    state and hands the verified revision in;
//! 4. [`WorldSwitch::commit`] — the world owner atomically installs the new
//!    state, bumps the epoch and clears the old version pair / caches / timers
//!    (the caller's closure runs **outside** every lock);
//!    [`WorldSwitch::abort`] leaves the previous world alive at its old epoch.
//!
//! A late answer of an old slot (epoch mismatch) is rejected by
//! [`WorldSwitch::verify`] and revokes any previous verification.
//!
//! No lock is held while a closure or a step of the caller runs; the registry
//! lock only guards the short bookkeeping of the bindings.

#![allow(dead_code)] // the barrier API is exercised by the tests and wired incrementally

mod mailbox;

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};

/// Identity of one loaded world in this process.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct WorldId(pub u64);

/// Epoch of a world: bumped by every accepted world change (barrier commit).
pub type Epoch = u64;

/// Role of the session bound to a world.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WorldRole {
    /// No network session: local single-player world.
    Offline,
    /// Host session driving the authoritative world.
    Host,
    /// Client session predicting its own world.
    Client,
}

impl WorldRole {
    /// `true` when the role is a live network session.
    pub fn is_network(self) -> bool {
        matches!(self, Self::Host | Self::Client)
    }
}

/// Error text of a refused local load (same wording as the legacy check).
pub const LOAD_REFUSED_NETWORK_SESSION: &str =
    "local save loading is disabled while a network session is active (--host/--connect): stop the session before loading a save";

/// A live session bound to a world.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SessionBinding {
    /// World the session drives.
    pub world: WorldId,
    /// Role of the session in that world.
    pub role: WorldRole,
    /// Application-assigned session token (for diagnostics; `0` = unspecified).
    pub token: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Transition {
    Idle,
    Preparing,
    Installing,
}

#[derive(Clone, Copy, Debug)]
struct WorldEntry {
    transition: Transition,
    tasks: DrainReport,
    world: WorldId,
    epoch: Epoch,
    session: Option<SessionBinding>,
    /// `true` after the world was closed (its bindings are dropped).
    closed: bool,
}

#[derive(Default)]
struct RegistryState {
    worlds: Vec<WorldEntry>,
    active: Option<WorldId>,
}

impl RegistryState {
    // A close revokes the ID immediately. The last outstanding task or
    // switch owns the entry until its Drop, including unwinding callbacks.
    fn reclaim(&mut self, world: WorldId) {
        if let Some(i) = self.worlds.iter().position(|entry| {
            entry.world == world && entry.closed && entry.transition == Transition::Idle
                && entry.tasks.still_running == 0
        }) {
            self.worlds.swap_remove(i);
        }
    }
}

/// Process-wide registry of live worlds and their bound sessions.
static REGISTRY: OnceLock<Mutex<RegistryState>> = OnceLock::new();
static NEXT_WORLD: AtomicU64 = AtomicU64::new(1);
static NEXT_TOKEN: AtomicU64 = AtomicU64::new(1);

fn registry() -> &'static Mutex<RegistryState> {
    REGISTRY.get_or_init(|| Mutex::new(RegistryState::default()))
}

fn with_state<R>(f: impl FnOnce(&mut RegistryState) -> R) -> R {
    match registry().lock() {
        Ok(mut guard) => f(&mut guard),
        Err(poisoned) => f(&mut poisoned.into_inner()),
    }
}

/// Mounts a new world at epoch `1` and returns its identity. The application
/// marks the world it shows with [`set_active_world`] (a load does not set it:
/// the mount alone must not change which world the global load policy checks).
pub fn mount_world() -> WorldId {
    mount_world_at(1)
}

/// A command-line load can advance the simulation before the window mounts.
pub(crate) fn mount_world_at(epoch: Epoch) -> WorldId {
    let id = WorldId(NEXT_WORLD
        .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |id| id.checked_add(1))
        .expect("world IDs exhausted"));
    with_state(|state| {
        state.worlds.push(WorldEntry {
            transition: Transition::Idle,
            tasks: DrainReport::default(),
            world: id,
            epoch,
            session: None,
            closed: false,
        });
    });
    id
}

/// Marks `world` as the world the application currently shows (the mount of a
/// map, after the barrier commit).
pub fn set_active_world(world: WorldId) {
    with_state(|state| {
        if state.worlds.iter().any(|entry| entry.world == world && !entry.closed) {
            state.active = Some(world);
        }
    });
}

/// The world the application currently shows (`None` before the first mount).
pub fn active_world() -> Option<WorldId> {
    with_state(|state| state.active)
}

/// Binds a live session of `role` to `world` (replacing an old binding of the
/// same world). Returns the assigned session token, or zero when the world
/// is unavailable or already inside its atomic install callback.
pub fn bind_session(world: WorldId, role: WorldRole) -> u64 {
    with_state(|state| {
        let Some(entry) = state.worlds.iter_mut().find(|e| e.world == world && !e.closed) else {
            return 0;
        };
        if entry.transition == Transition::Installing {
            return 0;
        }
        let token = NEXT_TOKEN.fetch_add(1, Ordering::Relaxed);
        entry.session = Some(SessionBinding { world, role, token });
        token
    })
}

/// Drops the session binding of `world` (the session closed).
pub fn unbind_session(world: WorldId) {
    with_state(|state| {
        if let Some(entry) = state.worlds.iter_mut().find(|e| e.world == world) {
            entry.session = None;
        }
    });
}

/// The session currently bound to `world`, if any.
pub fn session_binding(world: WorldId) -> Option<SessionBinding> {
    with_state(|state| {
        state
            .worlds
            .iter()
            .find(|e| e.world == world)
            .and_then(|e| e.session)
    })
}

/// Closes `world` (its last owner is gone): the binding is dropped and a
/// subsequent local load against it is no longer refused by it.
pub fn close_world(world: WorldId) {
    with_state(|state| {
        if let Some(entry) = state.worlds.iter_mut().find(|e| e.world == world) {
            entry.session = None;
            entry.closed = true;
        }
        if state.active == Some(world) {
            state.active = None;
        }
        state.reclaim(world);
    });
}

/// Epoch of `world` (`None` for an unknown / closed world).
pub fn world_epoch(world: WorldId) -> Option<Epoch> {
    with_state(|state| {
        state
            .worlds
            .iter()
            .find(|e| e.world == world && !e.closed)
            .map(|e| e.epoch)
    })
}

/// Only one non-cloneable reservation can exist per world. Dropping the
/// switch or unwinding a callback must also release it.
#[derive(Debug)]
struct Reservation(WorldId);

impl Drop for Reservation {
    fn drop(&mut self) {
        with_state(|state| {
            if let Some(entry) = state.worlds.iter_mut().find(|e| e.world == self.0) {
                entry.transition = Transition::Idle;
            }
            state.reclaim(self.0);
        });
    }
}

/// Plan 62 §4 T3 local-load policy, bound to a world and its session role.
///
/// Refuses when `world` has a live network session bound to it (whatever
/// thread the load runs on, and whatever threads exist); an offline binding
/// does not block. Unknown/closed world: no refusal from the registry.
pub fn check_local_load_for(world: WorldId) -> Result<(), String> {
    match session_binding(world) {
        Some(session) if session.role.is_network() => Err(LOAD_REFUSED_NETWORK_SESSION.to_owned()),
        _ => Ok(()),
    }
}

/// The local-load policy for the application's active world: refuses when the
/// active world carries a live network session. `Ok` when no world is mounted
/// (startup before the first map).
pub fn check_local_load() -> Result<(), String> {
    match active_world() {
        Some(world) => check_local_load_for(world),
        None => Ok(()),
    }
}

// ---------------------------------------------------------------------------
// World-change barrier
// ---------------------------------------------------------------------------

/// Result of draining the tasks of the old epoch at the barrier.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DrainReport {
    /// Tasks that reached their completed state before the barrier.
    pub completed: u64,
    /// Tasks cancelled at a safe point (already stopped when this returns).
    pub cancelled: u64,
    /// Accepted tokens with no terminal acknowledgement yet.
    pub still_running: u32,
}

/// One admitted task that may outlive the dispatching frame. Scoped Rayon work
/// joins before the boundary and does not take this lock. The owner transfers
/// the token with the job. Success consumes it, cancellation or unwind drops it.
/// An epoch cannot advance until the last token has been returned.
#[derive(Debug)]
#[must_use]
pub(crate) struct WorldTask {
    world: WorldId,
    epoch: Epoch,
    completed: bool,
}

impl WorldTask {
    pub(crate) fn accept(world: WorldId, epoch: Epoch) -> Result<Self, SwitchError> {
        with_state(|state| {
            let entry = state.worlds.iter_mut()
                .find(|e| e.world == world && !e.closed)
                .ok_or(SwitchError::NoWorld(world))?;
            if entry.epoch != epoch {
                return Err(SwitchError::StaleEpoch { expected: entry.epoch, actual: epoch });
            }
            if entry.transition != Transition::Idle {
                return Err(SwitchError::Busy(world));
            }
            entry.tasks.still_running += 1;
            Ok(Self { world, epoch, completed: false })
        })
    }

    pub(crate) fn cancellation_requested(&self) -> bool {
        with_state(|state| !state.worlds.iter().any(|e| {
            e.world == self.world && !e.closed && e.epoch == self.epoch
                && e.transition == Transition::Idle
        }))
    }

    pub(crate) fn complete(mut self) {
        self.completed = true;
    }
}

impl Drop for WorldTask {
    fn drop(&mut self) {
        with_state(|state| {
            // Closed entries are retained until their owners have released them.
            let entry = state.worlds.iter_mut().find(|e| e.world == self.world)
                .expect("an admitted task retains its world");
            debug_assert_eq!(entry.epoch, self.epoch);
            entry.tasks.still_running -= 1;
            if self.completed {
                entry.tasks.completed += 1;
            } else {
                entry.tasks.cancelled += 1;
            }
            state.reclaim(self.world);
        });
    }
}

/// Error of a world-change barrier step. Every error leaves the previous world
/// alive at its old epoch.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SwitchError {
    Busy(WorldId),
    EpochExhausted(WorldId),
    MissingDrain,
    TasksRunning(u32),
    SessionChanged(WorldId),
    /// The step was called on a switch that already committed or aborted.
    Closed,
    /// The slot version / epoch the caller verified is not the one the switch
    /// targets (a late answer of an old slot).
    StaleEpoch { expected: Epoch, actual: Epoch },
    /// The slot does not hold the verified revision (replaced or failed).
    SlotMismatch { expected: u64, actual: u64 },
    /// The world is not mounted (closed).
    NoWorld(WorldId),
}

impl std::fmt::Display for SwitchError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::MissingDrain => write!(f, "world tasks have not been drained"),
            Self::TasksRunning(n) => write!(f, "{n} world tasks still running"),
            Self::EpochExhausted(world) => write!(f, "world {} has exhausted its epochs", world.0),
            Self::Busy(world) => write!(f, "world {} is already switching", world.0),
            Self::SessionChanged(world) => write!(f, "session changed for world {}", world.0),
            Self::Closed => write!(f, "world switch is already finished"),
            Self::StaleEpoch { expected, actual } => write!(
                f,
                "stale world epoch: the switch targets epoch {expected}, got {actual}"
            ),
            Self::SlotMismatch { expected, actual } => write!(
                f,
                "slot revision changed: expected {expected}, found {actual}"
            ),
            Self::NoWorld(world) => write!(f, "world {} is not mounted", world.0),
        }
    }
}

impl std::error::Error for SwitchError {}

/// Phase of a [`WorldSwitch`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SwitchPhase {
    /// The switch was opened: command acceptance for the old epoch is closed.
    Sealed,
    /// Verified the target slot revision.
    Verified { revision: u64 },
    /// The new world state is installed, the epoch is bumped.
    Committed { epoch: Epoch },
    /// The switch failed: the old world stays alive at its epoch.
    Aborted,
}

/// Explicit barrier of one world replacement (plan 62 §4 T3).
///
/// See the module docs for the order of the steps. The switch only holds the
/// world identity, the epochs and the verified revision — no lock is held
/// while the caller runs its own work (validation, commit closure, disk).
#[derive(Debug)]
pub struct WorldSwitch {
    reservation: Option<Reservation>,
    binding: Option<SessionBinding>,
    world: WorldId,
    from_epoch: Epoch,
    to_epoch: Epoch,
    phase: SwitchPhase,
    revision: Option<u64>,
    drain: Option<DrainReport>,
}

impl WorldSwitch {
    /// Opens the barrier for `world`: commands of `from_epoch` are no longer
    /// accepted, the target epoch is `from_epoch + 1`. `Err` when the world is
    /// not mounted.
    pub fn begin(world: WorldId) -> Result<Self, SwitchError> {
        let (epoch, to_epoch, binding) = with_state(|state| {
            let entry = state.worlds.iter_mut()
                .find(|e| e.world == world && !e.closed)
                .ok_or(SwitchError::NoWorld(world))?;
            if entry.transition != Transition::Idle {
                return Err(SwitchError::Busy(world));
            }
            let next = entry.epoch.checked_add(1).ok_or(SwitchError::EpochExhausted(world))?;
            entry.transition = Transition::Preparing;
            Ok((entry.epoch, next, entry.session))
        })?;
        Ok(Self {
            reservation: Some(Reservation(world)),
            binding,
            world,
            from_epoch: epoch,
            to_epoch,
            phase: SwitchPhase::Sealed,
            revision: None,
            drain: None,
        })
    }

    /// World being replaced.
    pub fn world(&self) -> WorldId {
        self.world
    }

    /// Epoch of the world being replaced.
    pub fn from_epoch(&self) -> Epoch {
        self.from_epoch
    }

    /// Epoch the world will have after a commit.
    pub fn to_epoch(&self) -> Epoch {
        self.to_epoch
    }

    /// Current phase.
    pub fn phase(&self) -> SwitchPhase {
        self.phase
    }

    /// `true` while the switch is open (commands are sealed).
    pub fn is_open(&self) -> bool {
        matches!(
            self.phase,
            SwitchPhase::Sealed | SwitchPhase::Verified { .. }
        )
    }

    /// Whether a command stamped with `epoch` may be accepted: the old epoch
    /// is refused from `begin` until `abort`, the new epoch only after commit.
    pub fn accepts_command_epoch(&self, epoch: Epoch) -> bool {
        let accepted = match self.phase {
            SwitchPhase::Committed { epoch } => epoch,
            SwitchPhase::Aborted => self.from_epoch,
            _ => return false,
        };
        accepted == epoch && with_state(|state| {
            state.worlds.iter().any(|e| {
                e.world == self.world && !e.closed && e.epoch == epoch
                    && e.transition == Transition::Idle
            })
        })
    }

    /// Step 2. Admission was sealed by begin. Only the mounted world's task
    /// tokens can acknowledge completion. Poll again after the workers return.
    pub fn drain(&mut self) -> Result<DrainReport, SwitchError> {
        if !self.is_open() {
            return Err(SwitchError::Closed);
        }
        let report = with_state(|state| {
            state.worlds.iter().find(|e| e.world == self.world && !e.closed)
                .map(|e| e.tasks).ok_or(SwitchError::NoWorld(self.world))
        })?;
        self.drain = Some(report);
        Ok(report)
    }

    /// Step 3. Every new verification supersedes the last one. A stale
    /// response cannot leave behind permission to install an older payload.
    pub fn verify(
        &mut self,
        result_epoch: Epoch,
        revision: u64,
        expected_revision: u64,
    ) -> Result<(), SwitchError> {
        if !self.is_open() {
            return Err(SwitchError::Closed);
        }
        self.phase = SwitchPhase::Sealed;
        self.revision = None;
        let pending = self.drain.ok_or(SwitchError::MissingDrain)?.still_running;
        if pending != 0 {
            return Err(SwitchError::TasksRunning(pending));
        }
        if result_epoch != self.from_epoch {
            return Err(SwitchError::StaleEpoch {
                expected: self.from_epoch,
                actual: result_epoch,
            });
        }
        if revision != expected_revision {
            return Err(SwitchError::SlotMismatch {
                expected: expected_revision,
                actual: revision,
            });
        }
        self.revision = Some(revision);
        self.phase = SwitchPhase::Verified { revision };
        Ok(())
    }

    /// Step 4: the world owner atomically installs the new state. `install`
    /// runs the caller's swap and is executed **before** the epoch is bumped,
    /// so a failed install leaves the epoch untouched; returning `Err` aborts
    /// the switch. No lock is held while `install` runs.
    ///
    /// On success the epoch of the world is bumped and returned; the caller
    /// then clears the old version pair / caches / timers of the old epoch.
    pub fn commit<E>(
        &mut self,
        install: impl FnOnce() -> Result<(), E>,
    ) -> Result<Epoch, CommitError<E>> {
        let permit = self.start_install().map_err(CommitError::Switch)?;
        install().map_err(CommitError::Install)?;
        Ok(permit.finish())
    }

    /// The save loader needs a scope across fallible apply steps. Early returns
    /// release the reservation and leave the old epoch intact.
    pub(crate) fn start_install(&mut self) -> Result<WorldInstall<'_>, SwitchError> {
        if !self.is_open() {
            return Err(SwitchError::Closed);
        }
        let SwitchPhase::Verified { revision: _ } = self.phase else {
            // A commit without a verified slot revision is a protocol error:
            // the old world stays alive.
            return Err(SwitchError::SlotMismatch {
                expected: 0,
                actual: self.revision.unwrap_or(0),
            });
        };
        // Linearize the swap against a host starting or a world closing.
        // Past this point, a close retires the world after the admitted swap.
        // The guard is local so even a caught unwind cannot replay the callback.
        let _reservation = self.reservation.take().expect("open switch owns a reservation");
        self.phase = SwitchPhase::Aborted;
        with_state(|state| {
            let entry = state.worlds.iter_mut()
                .find(|e| e.world == self.world && !e.closed)
                .ok_or(SwitchError::NoWorld(self.world))?;
            if entry.epoch != self.from_epoch {
                return Err(SwitchError::StaleEpoch {
                    expected: self.from_epoch,
                    actual: entry.epoch,
                });
            }
            if entry.session != self.binding {
                return Err(SwitchError::SessionChanged(self.world));
            }
            entry.transition = Transition::Installing;
            Ok(())
        })?;
        Ok(WorldInstall { owner: self, _reservation })
    }

    /// Aborts an open switch: the previous world stays alive at its old epoch
    /// and accepts its commands again.
    pub fn abort(&mut self) {
        if self.is_open() {
            self.reservation = None;
            self.phase = SwitchPhase::Aborted;
        }
    }

    /// The committed epoch (`None` unless committed).
    pub fn committed_epoch(&self) -> Option<Epoch> {
        match self.phase {
            SwitchPhase::Committed { epoch } => Some(epoch),
            _ => None,
        }
    }

    /// Drain report of step 2, when it ran.
    pub fn drain_report(&self) -> Option<DrainReport> {
        self.drain
    }
}

pub(crate) struct WorldInstall<'a> {
    owner: &'a mut WorldSwitch,
    _reservation: Reservation,
}

impl WorldInstall<'_> {
    pub(crate) fn finish(self) -> Epoch {
        let epoch = self.owner.to_epoch;
        with_state(|state| {
            // Closed entries are retained. Advancing the generation here
            // never reopens a world retired during the callback.
            let entry = state.worlds.iter_mut().find(|e| e.world == self.owner.world)
                .expect("reserved world must remain registered");
            debug_assert_eq!(entry.tasks.still_running, 0);
            entry.tasks = DrainReport::default();
            entry.epoch = epoch;
        });
        self.owner.phase = SwitchPhase::Committed { epoch };
        epoch
    }
}

/// Error of [`WorldSwitch::commit`]: either the switch protocol or the
/// caller's install closure.
#[derive(Debug, PartialEq, Eq)]
pub enum CommitError<E> {
    /// The barrier state refused the commit (old world stays alive).
    Switch(SwitchError),
    /// The caller's install failed (old world stays alive, epoch unchanged).
    Install(E),
}

impl<E: std::fmt::Display> std::fmt::Display for CommitError<E> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Switch(e) => write!(f, "{e}"),
            Self::Install(e) => write!(f, "world install failed: {e}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    #[test]
    fn closed_world_reclaimed_after_last_task_and_reservation() {
        let registered = |world| with_state(|s| s.worlds.iter().any(|e| e.world == world));
        let exhausted = mount_world_at(Epoch::MAX);
        assert!(matches!(WorldSwitch::begin(exhausted), Err(SwitchError::EpochExhausted(_))));
        close_world(exhausted);
        assert!(!registered(exhausted));
        let other = mount_world();
        let retiring = mount_world();
        let task = WorldTask::accept(retiring, 1).unwrap();
        let switch = WorldSwitch::begin(retiring).unwrap();
        close_world(retiring);
        assert!(task.cancellation_requested());
        assert_eq!(bind_session(retiring, WorldRole::Host), 0);
        set_active_world(retiring);
        assert_ne!(active_world(), Some(retiring));
        drop(task);
        assert!(registered(retiring));
        drop(switch);
        assert!(!registered(retiring));
        let last = mount_world();
        let task = WorldTask::accept(last, 1).unwrap();
        close_world(last);
        drop(task);
        assert!(!registered(last));
        for _ in 0..100_000 {
            let id = mount_world();
            close_world(id);
            close_world(id);
            assert!(!registered(id));
        }
        assert_eq!(world_epoch(other), Some(1));
        close_world(other);
    }

    #[test]
    fn two_independent_worlds_bind_their_own_sessions() {
        let a = mount_world();
        let b = mount_world();
        assert_ne!(a, b);
        assert!(check_local_load_for(a).is_ok(), "offline world loads");
        assert!(check_local_load_for(b).is_ok());

        bind_session(a, WorldRole::Host);
        let err = check_local_load_for(a).expect_err("world A carries a host session");
        assert!(err.contains("network session"), "{err}");
        assert!(
            check_local_load_for(b).is_ok(),
            "world B (offline) must not be blocked by world A's session"
        );

        // The check is bound to the world, not to the calling thread: a
        // different thread (a loader worker) still sees the refusal for A and
        // the permission for B, while the legacy thread registry sees nothing.
        let (tx, rx) = mpsc::channel();
        let handle = std::thread::spawn(move || {
            let in_thread = (
                check_local_load_for(a).is_err(),
                check_local_load_for(b).is_ok(),
                gwe_net_session::net_app::network_session_active(),
            );
            let _ = tx.send(in_thread);
        });
        handle.join().expect("thread");
        let (a_refused, b_allowed, legacy_thread_check) = rx.recv().expect("result");
        assert!(a_refused, "world A must refuse on another thread too");
        assert!(b_allowed, "world B must load on another thread too");
        assert!(
            !legacy_thread_check,
            "the thread-based registry cannot see world A's session from another thread"
        );

        bind_session(b, WorldRole::Client);
        assert!(check_local_load_for(b).is_err());
        unbind_session(a);
        assert!(check_local_load_for(a).is_ok(), "host closed: A loads again");
        assert!(check_local_load_for(b).is_err(), "B's client session is its own");
        close_world(b);
        assert!(check_local_load_for(b).is_ok());
        close_world(a);
    }

    #[test]
    fn the_active_world_selects_the_binding_checked_by_the_load_policy() {
        let w = mount_world();
        set_active_world(w);
        assert_eq!(active_world(), Some(w));
        assert!(check_local_load().is_ok());
        bind_session(w, WorldRole::Client);
        assert!(check_local_load().is_err());
        unbind_session(w);
        assert!(check_local_load().is_ok());
        close_world(w);
        assert_eq!(active_world(), None);
        assert!(check_local_load().is_ok());
    }

    #[test]
    fn a_refused_transition_keeps_the_previous_world_alive() {
        let world = mount_world();
        bind_session(world, WorldRole::Offline);
        let epoch = world_epoch(world).expect("mounted");
        let one = WorldTask::accept(world, epoch).unwrap();
        let two = WorldTask::accept(world, epoch).unwrap();
        let mut switch = WorldSwitch::begin(world).expect("begin");
        assert_eq!(switch.from_epoch(), epoch);
        assert_eq!(switch.to_epoch(), epoch + 1);
        assert!(switch.is_open());
        assert!(
            !switch.accepts_command_epoch(epoch),
            "commands of the old epoch are closed while the switch is open"
        );
        let report = switch.drain().expect("drain");
        assert_eq!(report.cancelled, 0);
        assert_eq!(report.still_running, 2);
        assert!(WorldTask::accept(world, epoch).is_err());
        assert_eq!(switch.verify(epoch, 7, 7), Err(SwitchError::TasksRunning(2)));
        drop((one, two));
        assert_eq!(switch.drain().unwrap().cancelled, 2);

        // The slot revision verified is not the one found (replaced/failed):
        // the switch is refused and the old world stays alive.
        let err = switch
            .verify(epoch, 9, 7)
            .expect_err("a newer revision must be refused");
        assert_eq!(
            err,
            SwitchError::SlotMismatch {
                expected: 7,
                actual: 9
            }
        );
        switch.abort();
        assert_eq!(switch.phase(), SwitchPhase::Aborted);
        assert_eq!(world_epoch(world), Some(epoch), "epoch unchanged");
        assert!(check_local_load_for(world).is_ok());
        // The old world's task set reopens and the world keeps its binding.
        WorldTask::accept(world, epoch).unwrap().complete();
        let mut switch = WorldSwitch::begin(world).expect("begin again");
        assert_eq!(switch.from_epoch(), epoch, "the old epoch is still current");
        assert!(
            switch.commit(|| Ok::<(), &str>(())).is_err(),
            "a commit without a verified revision is refused"
        );
        switch.abort();
        assert_eq!(world_epoch(world), Some(epoch));
        unbind_session(world);
        close_world(world);
    }

    #[test]
    fn a_late_answer_of_an_old_slot_is_rejected() {
        let world = mount_world();
        let epoch = world_epoch(world).expect("mounted");
        // First switch: succeeds, the epoch moves on.
        let mut first = WorldSwitch::begin(world).expect("begin");
        first.drain().unwrap();
        first.verify(epoch, 5, 5).expect("same revision");
        let committed = first.commit(|| Ok::<(), String>(())).expect("commit");
        assert_eq!(committed, epoch + 1);
        assert_eq!(first.committed_epoch(), Some(epoch + 1));
        assert!(first.accepts_command_epoch(epoch + 1));
        assert!(!first.accepts_command_epoch(epoch), "old epoch refused");

        // The late result of the first slot (epoch 1, revision 5) arrives
        // while a second switch is open on epoch 2: it is stale and rejected.
        let mut second = WorldSwitch::begin(world).expect("begin 2");
        assert_eq!(second.to_epoch(), epoch + 2);
        second.drain().unwrap();
        let err = second
            .verify(epoch, 5, 6)
            .expect_err("late answer of the old slot must be rejected");
        assert_eq!(
            err,
            SwitchError::StaleEpoch {
                expected: epoch + 1,
                actual: epoch
            }
        );
        assert!(second.is_open(), "the open switch is unchanged");
        assert_eq!(second.phase(), SwitchPhase::Sealed);
        // The same switch accepts its own result and commits the next epoch.
        second.verify(epoch + 1, 6, 6).expect("own result");
        assert_eq!(
            second.commit(|| Ok::<(), String>(())).expect("commit"),
            epoch + 2
        );
        // A finished switch refuses further steps.
        assert_eq!(second.verify(epoch + 2, 6, 6), Err(SwitchError::Closed));
        assert_eq!(
            first.drain(),
            Err(SwitchError::Closed)
        );
        close_world(world);
    }

    #[test]
    fn only_one_switch_can_own_a_world_even_across_threads() {
        let a = mount_world();
        let b = mount_world();
        let mut first = WorldSwitch::begin(a).unwrap();
        let other = std::thread::spawn(move || {
            assert!(WorldSwitch::begin(a).is_err());
            WorldSwitch::begin(b).unwrap()
        }).join().unwrap();
        first.abort();
        let next = WorldSwitch::begin(a).unwrap();
        drop(first);
        assert!(WorldSwitch::begin(a).is_err());
        drop(next);
        drop(other);
        assert!(WorldSwitch::begin(a).is_ok());
        assert!(WorldSwitch::begin(b).is_ok());
        close_world(a);
        close_world(b);
    }

    #[test]
    fn a_late_session_or_close_prevents_install_before_any_side_effect() {
        for close in [false, true] {
            let world = mount_world();
            let mut s = WorldSwitch::begin(world).unwrap();
            s.drain().unwrap();
            s.verify(1, 5, 5).unwrap();
            std::thread::spawn(move || {
                if close {
                    close_world(world);
                } else {
                    bind_session(world, WorldRole::Host);
                }
            }).join().unwrap();
            let mut installed = false;
            let result = s.commit(|| {
                installed = true;
                Ok::<(), ()>(())
            });
            assert!(!installed);
            assert!(result.is_err());
            assert_eq!(s.phase(), SwitchPhase::Aborted);
            assert_eq!(world_epoch(world), (!close).then_some(1));
            close_world(world);
        }
    }

    #[test]
    fn switch_reservation_survives_reentrant_callbacks_and_unwinds() {
        let world = mount_world();
        let mut s = WorldSwitch::begin(world).unwrap();
        s.drain().unwrap();
        s.verify(1, 3, 3).unwrap();
        let mut reached = false;
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _ = s.commit::<()>(|| {
                assert!(WorldSwitch::begin(world).is_err());
                assert_eq!(bind_session(world, WorldRole::Host), 0);
                assert!(session_binding(world).is_none());
                reached = true;
                panic!("interrupted install")
            });
        }));
        assert!(result.is_err());
        assert!(reached);
        assert_eq!(s.phase(), SwitchPhase::Aborted);
        assert_eq!(world_epoch(world), Some(1));
        assert!(WorldSwitch::begin(world).is_ok());
        close_world(world);
    }

    #[test]
    fn a_failed_install_aborts_and_keeps_the_epoch() {
        let world = mount_world();
        let epoch = world_epoch(world).expect("mounted");
        let mut switch = WorldSwitch::begin(world).expect("begin");
        switch.drain().unwrap();
        switch.verify(epoch, 3, 3).expect("verified");
        let result = switch.commit(|| Err::<(), &str>("decode failed"));
        assert_eq!(result, Err(CommitError::Install("decode failed")));
        assert_eq!(switch.phase(), SwitchPhase::Aborted);
        assert_eq!(world_epoch(world), Some(epoch), "epoch untouched on refusal");
        // No command of the new epoch is accepted after the abort.
        assert!(!switch.accepts_command_epoch(epoch + 1));
        assert!(switch.accepts_command_epoch(epoch));
        close_world(world);
    }

    #[test]
    fn a_second_switch_can_open_after_the_first_committed() {
        let world = mount_world();
        let epoch = world_epoch(world).expect("mounted");
        let mut switch = WorldSwitch::begin(world).expect("begin");
        switch.drain().unwrap();
        switch.verify(epoch, 1, 1).expect("verified");
        let mut installed = false;
        let committed = switch
            .commit(|| {
                installed = true;
                Ok::<(), String>(())
            })
            .expect("commit");
        assert!(installed);
        assert_eq!(committed, epoch + 1);
        assert_eq!(world_epoch(world), Some(epoch + 1));
        assert!(switch.accepts_command_epoch(epoch + 1));
        // Old tokens cannot be admitted into the next generation.
        assert!(matches!(
            WorldTask::accept(world, epoch),
            Err(SwitchError::StaleEpoch { expected, actual }) if expected == epoch + 1 && actual == epoch
        ));
        let mut next = WorldSwitch::begin(world).expect("begin next");
        assert!(!switch.accepts_command_epoch(epoch + 1));
        assert_eq!(next.from_epoch(), epoch + 1);
        assert_eq!(next.drain().unwrap(), DrainReport::default());
        next.abort();
        close_world(world);
    }

    #[test]
    fn verify_requires_drain_and_failed_recheck_revokes_install() {
        let world = mount_world();
        let mut switch = WorldSwitch::begin(world).unwrap();
        assert!(switch.verify(1, 3, 3).is_err(), "missing drain");
        switch.drain().unwrap();
        switch.verify(1, 3, 3).unwrap();
        assert!(switch.verify(1, 3, 4).is_err());
        assert!(switch.start_install().is_err(), "revision 3 was superseded");
        switch.abort();
        assert!(switch.accepts_command_epoch(1));
        close_world(world);
        assert!(!switch.accepts_command_epoch(1));
    }

    #[test]
    fn concurrent_drain_needs_a_terminal_ack_from_the_right_world() {
        let a = mount_world();
        let b = mount_world();
        let task = WorldTask::accept(a, 1).unwrap();
        let mut switch = WorldSwitch::begin(a).unwrap();
        assert!(task.cancellation_requested());
        assert!(WorldTask::accept(a, 1).is_err());
        let other = WorldTask::accept(b, 1).unwrap();
        assert!(!other.cancellation_requested());
        other.complete();
        let report = switch.drain().unwrap();
        assert_eq!(report.still_running, 1);
        assert_eq!(report.cancelled, 0);
        assert_eq!(report.completed, 0);
        assert!(switch.verify(1, 3, 3).is_err());
        assert!(switch.start_install().is_err());
        std::thread::spawn(move || drop(task)).join().unwrap();
        assert!(switch.verify(1, 3, 3).is_err(), "poll for an updated report first");
        let done = switch.drain().unwrap();
        assert_eq!(done.still_running, 0);
        assert_eq!(done.cancelled, 1);
        switch.verify(1, 3, 3).unwrap();
        assert_eq!(switch.commit(|| Ok::<_, ()>(())), Ok(2));
        assert!(WorldTask::accept(a, 1).is_err());
        WorldTask::accept(a, 2).unwrap().complete();
        close_world(a);
        close_world(b);
    }

    #[test]
    fn task_accounting_confirms_terminal_states_and_never_waits() {
        let world = mount_world();
        let task = || WorldTask::accept(world, 1).unwrap();
        task().complete();
        drop(task());
        let running = task();
        let mut switch = WorldSwitch::begin(world).unwrap();
        let report = switch.drain().unwrap();
        assert_eq!(report.completed, 1);
        assert_eq!(report.cancelled, 1);
        assert_eq!(report.still_running, 1);
        assert_eq!(switch.drain().unwrap(), report, "polling is idempotent");
        switch.abort();
        assert!(!running.cancellation_requested());
        let mut next = WorldSwitch::begin(world).unwrap();
        assert_eq!(next.drain().unwrap(), report, "abort retained the running job");
        running.complete();
        let report = next.drain().unwrap();
        assert_eq!(report.completed, 2);
        assert_eq!(report.cancelled, 1);
        assert_eq!(report.still_running, 0);
        next.abort();
        close_world(world);
    }

    #[test]
    fn the_registry_is_not_locked_while_the_install_closure_runs() {
        // If `commit` held the registry lock while calling `install`, the
        // queries inside the closure would deadlock the test.
        let world = mount_world();
        let epoch = world_epoch(world).expect("mounted");
        bind_session(world, WorldRole::Host);
        let mut switch = WorldSwitch::begin(world).expect("begin");
        switch.drain().unwrap();
        switch.verify(epoch, 2, 2).expect("verified");
        let committed = switch
            .commit(|| {
                // Re-enters the registry: must not deadlock and must see the
                // old epoch (the swap happens before the epoch bump).
                let inside_epoch = world_epoch(world);
                let bound = session_binding(world).is_some();
                assert_eq!(inside_epoch, Some(epoch));
                assert!(bound);
                Ok::<(), String>(())
            })
            .expect("commit");
        assert_eq!(committed, epoch + 1);
        assert_eq!(world_epoch(world), Some(committed));
        unbind_session(world);
        close_world(world);
    }
}
