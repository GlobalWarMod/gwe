//! Typed hook points and the hook registry (plan 45 §5.3).
//!
//! A hook registry stores callbacks per hook point name (`on_damage_calc`,
//! `engine:on_trade_price`, ...) and runs them around an original
//! implementation:
//!
//! * `Before` — receives `&mut args`, may mutate them;
//! * `After` — receives `&mut args` and `&mut result`, may rewrite the result;
//! * `Around` — receives `&mut args` and a `next` continuation; may call it,
//!   skip it or call it with modified arguments;
//! * `Replace` — replaces the implementation; only the highest-priority
//!   `Replace` hook is used, the others are reported as conflicts.
//!
//! Execution order for each kind: `priority` descending, addon `rank`
//! descending, `seq` ascending (plan 45 §5.3). `Before` hooks run first, then
//! the `Around` chain around the base call (`Replace` hook or the original
//! implementation), then `After` hooks; all `After` hooks run in the same
//! priority order and see the final result of the base call.
//!
//! Every callback is protected with `catch_unwind` unless the host uses an
//! unprotected entry point; a panic is counted and treated as the safe default
//! ("as without the hook": mutated arguments/result are restored, the original
//! implementation runs). A hook callback never panics the engine.

use std::cell::Cell;
use std::collections::HashMap;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, RwLock};

use crate::error::HookError;
use crate::ids::Owner;
use crate::patch::Value;
use crate::scope::{detach_matching, discard_isolated, ScopeHandle};

/// Maximum length of a hook point name in bytes.
pub const MAX_HOOK_POINT_LEN: usize = 128;

/// Kind of a hook callback (plan 45 §5.3).
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum HookKind {
    /// Observe/mutate the arguments before the call.
    Before,
    /// Observe/mutate the result after the call.
    After,
    /// Wrap the call with a `next` continuation.
    Around,
    /// Replace the implementation (the highest-priority one wins).
    Replace,
}

impl HookKind {
    /// Name of the kind (`before`, `after`, `around`, `replace`).
    pub fn name(&self) -> &'static str {
        match self {
            HookKind::Before => "before",
            HookKind::After => "after",
            HookKind::Around => "around",
            HookKind::Replace => "replace",
        }
    }

    /// Parse a hook kind name.
    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "before" => HookKind::Before,
            "after" => HookKind::After,
            "around" => HookKind::Around,
            "replace" => HookKind::Replace,
            _ => return None,
        })
    }
}

/// Outcome of a hook callback.
#[derive(Clone, Debug, PartialEq)]
pub enum HookOutcome {
    /// Keep going (continue the chain / keep the current value).
    Continue,
    /// Stop the chain (skip the base call for `Before`, keep the current
    /// value for `After`/`Around`).
    Cancel,
    /// Use this value as the result (for `Before`: replacement arguments;
    /// for `After`/`Around`/`Replace`: replacement result).
    Value(Value),
}

/// `Before` callback: may mutate arguments.
pub type BeforeFn = Arc<dyn Fn(&mut Value) -> HookOutcome + Send + Sync>;

/// `After` callback: receives arguments and the mutable result.
pub type AfterFn = Arc<dyn Fn(&mut Value, &mut Value) -> HookOutcome + Send + Sync>;

/// `Around` callback: receives arguments and the `next` continuation.
pub type AroundFn = Arc<
    dyn Fn(&mut Value, &mut dyn FnMut(&mut Value) -> Value) -> HookOutcome + Send + Sync,
>;

/// `Replace` callback: returns the replacement result.
pub type ReplaceFn = Arc<dyn Fn(&mut Value) -> HookOutcome + Send + Sync>;

/// Type-erased hook callback; the variant must match the registered
/// [`HookKind`].
#[derive(Clone)]
pub enum HookFn {
    /// `Before` callback.
    Before(BeforeFn),
    /// `After` callback.
    After(AfterFn),
    /// `Around` callback.
    Around(AroundFn),
    /// `Replace` callback.
    Replace(ReplaceFn),
}

impl HookFn {
    /// Wrap a `Before` closure.
    pub fn before(f: impl Fn(&mut Value) -> HookOutcome + Send + Sync + 'static) -> Self {
        HookFn::Before(Arc::new(f))
    }

    /// Wrap an `After` closure.
    pub fn after(
        f: impl Fn(&mut Value, &mut Value) -> HookOutcome + Send + Sync + 'static,
    ) -> Self {
        HookFn::After(Arc::new(f))
    }

    /// Wrap an `Around` closure.
    pub fn around(
        f: impl Fn(&mut Value, &mut dyn FnMut(&mut Value) -> Value) -> HookOutcome
            + Send
            + Sync
            + 'static,
    ) -> Self {
        HookFn::Around(Arc::new(f))
    }

    /// Wrap a `Replace` closure.
    pub fn replace(f: impl Fn(&mut Value) -> HookOutcome + Send + Sync + 'static) -> Self {
        HookFn::Replace(Arc::new(f))
    }

    /// Kind of the wrapped callback.
    pub fn kind(&self) -> HookKind {
        match self {
            HookFn::Before(_) => HookKind::Before,
            HookFn::After(_) => HookKind::After,
            HookFn::Around(_) => HookKind::Around,
            HookFn::Replace(_) => HookKind::Replace,
        }
    }

    fn as_before(&self) -> Option<&BeforeFn> {
        match self {
            HookFn::Before(f) => Some(f),
            _ => None,
        }
    }

    fn as_after(&self) -> Option<&AfterFn> {
        match self {
            HookFn::After(f) => Some(f),
            _ => None,
        }
    }

    fn as_around(&self) -> Option<&AroundFn> {
        match self {
            HookFn::Around(f) => Some(f),
            _ => None,
        }
    }

    fn as_replace(&self) -> Option<&ReplaceFn> {
        match self {
            HookFn::Replace(f) => Some(f),
            _ => None,
        }
    }
}

/// Handle of a registered hook; idempotent for [`HookRegistry::unregister`].
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, PartialOrd, Ord)]
pub struct HookId(pub u64);

/// Diagnostics view of one registered hook.
#[derive(Clone, Debug, PartialEq)]
pub struct HookInfo {
    /// Hook handle.
    pub id: HookId,
    /// Hook point name.
    pub point: String,
    /// Callback kind.
    pub kind: HookKind,
    /// Priority (higher runs first).
    pub priority: i32,
    /// Addon load rank (higher runs first at equal priority).
    pub rank: u16,
    /// Registration sequence number.
    pub seq: u64,
    /// Owner of the hook.
    pub owner: Owner,
}

/// Conflict between two `Replace` hooks of one point: only the winner runs.
#[derive(Clone, Debug, PartialEq)]
pub struct HookConflict {
    /// Hook point name.
    pub point: String,
    /// Hook that won (highest priority).
    pub winner: HookId,
    /// Hook that was shadowed.
    pub loser: HookId,
    /// Owner of the winner.
    pub winner_owner: Owner,
    /// Owner of the loser.
    pub loser_owner: Owner,
}

/// Result of running a hook point.
#[derive(Clone, Debug, PartialEq)]
pub struct HookRun {
    /// Value returned by the chain.
    pub result: Value,
    /// Number of callbacks that completed (includes `Cancel`/`Value`).
    pub ran: usize,
    /// Number of callbacks that panicked (isolated).
    pub errors: usize,
    /// True when a callback returned [`HookOutcome::Cancel`].
    pub cancelled: bool,
    /// True when a `Replace` hook was used as the base implementation.
    pub used_replace: bool,
    /// `Replace` hooks that were shadowed by the winner.
    pub conflicts: Vec<HookConflict>,
}

#[derive(Clone)]
struct HookEntry {
    id: HookId,
    point: String,
    kind: HookKind,
    priority: i32,
    rank: u16,
    seq: u64,
    owner: Owner,
    func: HookFn,
}

impl HookEntry {
    fn info(&self) -> HookInfo {
        HookInfo {
            id: self.id,
            point: self.point.clone(),
            kind: self.kind,
            priority: self.priority,
            rank: self.rank,
            seq: self.seq,
            owner: self.owner.clone(),
        }
    }
}

#[derive(Default)]
struct HookStats {
    ran: Cell<usize>,
    errors: Cell<usize>,
    cancelled: Cell<bool>,
}

/// Registry of hook points shared by the engine and addons (plan 45 §5.3).
pub struct HookRegistry {
    points: RwLock<HashMap<String, Vec<HookEntry>>>,
    total: AtomicUsize,
    next_id: AtomicU64,
    errors: AtomicU64,
}

impl Default for HookRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl HookRegistry {
    /// Create an empty hook registry.
    pub fn new() -> Self {
        Self {
            points: RwLock::new(HashMap::new()),
            total: AtomicUsize::new(0),
            next_id: AtomicU64::new(1),
            errors: AtomicU64::new(0),
        }
    }

    /// Validate a hook point name: non-empty, at most [`MAX_HOOK_POINT_LEN`]
    /// bytes, characters `[A-Za-z0-9_.:-]`.
    pub fn validate_point(point: &str) -> Result<(), HookError> {
        if point.is_empty() || point.len() > MAX_HOOK_POINT_LEN {
            return Err(HookError::InvalidPoint(point.to_string()));
        }
        for ch in point.chars() {
            if !(ch.is_ascii_alphanumeric() || matches!(ch, '_' | '.' | ':' | '-')) {
                return Err(HookError::InvalidPoint(point.to_string()));
            }
        }
        Ok(())
    }

    /// Register a hook callback. `priority` and `rank` are descending, `seq`
    /// is assigned from the registration id (ascending).
    pub fn register(
        &self,
        point: &str,
        kind: HookKind,
        priority: i32,
        owner: Owner,
        rank: u16,
        func: HookFn,
    ) -> Result<HookId, HookError> {
        Self::validate_point(point)?;
        if func.kind() != kind {
            return Err(HookError::KindMismatch {
                function: func.kind().name(),
                requested: kind.name(),
            });
        }
        let id = HookId(self.next_id.fetch_add(1, Ordering::Relaxed));
        let entry = HookEntry {
            id,
            point: point.to_string(),
            kind,
            priority,
            rank,
            seq: id.0,
            owner,
            func,
        };
        let mut points = self.points.write().unwrap_or_else(|e| e.into_inner());
        points.entry(point.to_string()).or_default().push(entry);
        self.total.fetch_add(1, Ordering::Relaxed);
        Ok(id)
    }

    /// Build a scope handle that unregisters `id` when released.
    pub fn hook_handle(self: &Arc<Self>, id: HookId) -> ScopeHandle {
        let registry = Arc::clone(self);
        ScopeHandle::new(move || {
            registry.unregister(id);
        })
    }

    /// Unregister a hook by handle. Idempotent: returns true only when a hook
    /// was actually removed.
    ///
    /// The removed entry is detached under the write lock and destroyed only
    /// after the lock is released, so a callback owning the last [`ScopeHandle`]
    /// of another hook on this same registry can re-enter it from its
    /// destructor (plan 62 §7 Q3.1).
    pub fn unregister(&self, id: HookId) -> bool {
        let mut detached: Vec<HookEntry> = Vec::new();
        {
            let mut points = self.points.write().unwrap_or_else(|e| e.into_inner());
            for entries in points.values_mut() {
                if detach_matching(entries, &mut detached, |entry| entry.id == id) > 0 {
                    break;
                }
            }
        }
        let removed = detached.len();
        if removed > 0 {
            self.total.fetch_sub(removed, Ordering::Relaxed);
        }
        discard_isolated(detached, &self.errors);
        removed > 0
    }

    /// Remove every hook owned by `owner` (scope cleanup). Returns the number
    /// of removed hooks. Destructors run outside the lock (see
    /// [`HookRegistry::unregister`]).
    pub fn unregister_owner(&self, owner: &Owner) -> usize {
        let mut detached: Vec<HookEntry> = Vec::new();
        {
            let mut points = self.points.write().unwrap_or_else(|e| e.into_inner());
            for entries in points.values_mut() {
                detach_matching(entries, &mut detached, |entry| &entry.owner == owner);
            }
        }
        let removed = detached.len();
        if removed > 0 {
            self.total.fetch_sub(removed, Ordering::Relaxed);
        }
        discard_isolated(detached, &self.errors);
        removed
    }

    /// Total number of registered hooks.
    pub fn hook_count(&self) -> usize {
        self.total.load(Ordering::Relaxed)
    }

    /// True when no hooks are registered (fast path for P8).
    pub fn is_empty(&self) -> bool {
        self.hook_count() == 0
    }

    /// Number of hook points that have at least one hook.
    pub fn point_count(&self) -> usize {
        let points = self.points.read().unwrap_or_else(|e| e.into_inner());
        points.values().filter(|entries| !entries.is_empty()).count()
    }

    /// True when the point has at least one hook.
    pub fn has_hooks(&self, point: &str) -> bool {
        if self.total.load(Ordering::Relaxed) == 0 {
            return false;
        }
        let points = self.points.read().unwrap_or_else(|e| e.into_inner());
        points.get(point).map_or(false, |entries| !entries.is_empty())
    }

    /// All hook point names that have hooks, sorted.
    pub fn point_names(&self) -> Vec<String> {
        let points = self.points.read().unwrap_or_else(|e| e.into_inner());
        let mut names: Vec<String> = points
            .iter()
            .filter(|(_, entries)| !entries.is_empty())
            .map(|(name, _)| name.clone())
            .collect();
        names.sort();
        names
    }

    /// Hooks of one point in execution order (`priority` desc, `rank` desc,
    /// `seq` asc).
    pub fn hooks(&self, point: &str) -> Vec<HookInfo> {
        let entries = self.sorted_entries(point);
        entries.iter().map(|entry| entry.info()).collect()
    }

    /// Number of callbacks that panicked (isolated) across all runs, plus
    /// panicking destructors of removed hooks.
    pub fn error_count(&self) -> u64 {
        self.errors.load(Ordering::Relaxed)
    }

    fn sorted_entries(&self, point: &str) -> Vec<HookEntry> {
        let points = self.points.read().unwrap_or_else(|e| e.into_inner());
        let mut entries = points.get(point).cloned().unwrap_or_default();
        entries.sort_by(|a, b| {
            b.priority
                .cmp(&a.priority)
                .then_with(|| b.rank.cmp(&a.rank))
                .then_with(|| a.seq.cmp(&b.seq))
        });
        entries
    }

    /// Run the hook point around `original`. The callbacks are protected
    /// (panics are isolated, see the module docs).
    pub fn run(
        &self,
        point: &str,
        args: &mut Value,
        original: &mut dyn FnMut(&mut Value) -> Value,
    ) -> HookRun {
        if self.total.load(Ordering::Relaxed) == 0 {
            return HookRun {
                result: original(args),
                ran: 0,
                errors: 0,
                cancelled: false,
                used_replace: false,
                conflicts: Vec::new(),
            };
        }
        let entries = self.sorted_entries(point);
        if entries.is_empty() {
            return HookRun {
                result: original(args),
                ran: 0,
                errors: 0,
                cancelled: false,
                used_replace: false,
                conflicts: Vec::new(),
            };
        }

        let mut before: Vec<&HookEntry> = Vec::new();
        let mut after: Vec<&HookEntry> = Vec::new();
        let mut around: Vec<&HookEntry> = Vec::new();
        let mut replace: Vec<&HookEntry> = Vec::new();
        for entry in &entries {
            match entry.kind {
                HookKind::Before => before.push(entry),
                HookKind::After => after.push(entry),
                HookKind::Around => around.push(entry),
                HookKind::Replace => replace.push(entry),
            }
        }
        let mut conflicts = Vec::new();
        if replace.len() > 1 {
            let winner = replace[0];
            for loser in replace.iter().skip(1) {
                conflicts.push(HookConflict {
                    point: point.to_string(),
                    winner: winner.id,
                    loser: loser.id,
                    winner_owner: winner.owner.clone(),
                    loser_owner: loser.owner.clone(),
                });
            }
        }

        let stats = HookStats::default();

        // 1. Before hooks: may mutate arguments.
        for entry in &before {
            let callback = match entry.func.as_before() {
                Some(callback) => callback,
                None => continue,
            };
            let snapshot = args.clone();
            let outcome = catch_unwind(AssertUnwindSafe(|| callback(args)));
            match outcome {
                Ok(HookOutcome::Continue) => {
                    stats.ran.set(stats.ran.get() + 1);
                }
                Ok(HookOutcome::Value(value)) => {
                    *args = value;
                    stats.ran.set(stats.ran.get() + 1);
                }
                Ok(HookOutcome::Cancel) => {
                    stats.ran.set(stats.ran.get() + 1);
                    stats.cancelled.set(true);
                    break;
                }
                Err(_) => {
                    stats.errors.set(stats.errors.get() + 1);
                    self.errors.fetch_add(1, Ordering::Relaxed);
                    *args = snapshot;
                }
            }
        }

        let mut result = Value::Null;
        if !stats.cancelled.get() {
            // 2. Base call: replace hook (if any) else the original function,
            // wrapped by the Around chain. `base_panicked` distinguishes a
            // panic of the original implementation from a panic of a hook
            // callback: the former is never swallowed or retried.
            let error_counter = &self.errors;
            let base_panicked = Cell::new(false);
            let mut base = |call_args: &mut Value| -> Value {
                if let Some(rep) = replace.first() {
                    if let Some(callback) = rep.func.as_replace() {
                        let snapshot = call_args.clone();
                        match catch_unwind(AssertUnwindSafe(|| callback(call_args))) {
                            Ok(HookOutcome::Value(value)) => {
                                stats.ran.set(stats.ran.get() + 1);
                                return value;
                            }
                            Ok(HookOutcome::Continue) => {
                                stats.ran.set(stats.ran.get() + 1);
                                // Fall through to the original implementation.
                            }
                            Ok(HookOutcome::Cancel) => {
                                stats.ran.set(stats.ran.get() + 1);
                                stats.cancelled.set(true);
                                return Value::Null;
                            }
                            Err(_) => {
                                stats.errors.set(stats.errors.get() + 1);
                                error_counter.fetch_add(1, Ordering::Relaxed);
                                *call_args = snapshot;
                                // Fall through to the original implementation.
                            }
                        }
                    }
                }
                base_panicked.set(true);
                let value = original(call_args);
                base_panicked.set(false);
                value
            };
            if around.is_empty() {
                result = base(args);
            } else {
                result = run_around_chain(
                    &around,
                    0,
                    args,
                    &mut base,
                    &stats,
                    &self.errors,
                    &base_panicked,
                );
            }
        }

        // 3. After hooks: may rewrite the result.
        if !stats.cancelled.get() {
            for entry in &after {
                let callback = match entry.func.as_after() {
                    Some(callback) => callback,
                    None => continue,
                };
                let snapshot = result.clone();
                let outcome = catch_unwind(AssertUnwindSafe(|| callback(args, &mut result)));
                match outcome {
                    Ok(HookOutcome::Continue) => {
                        stats.ran.set(stats.ran.get() + 1);
                    }
                    Ok(HookOutcome::Value(value)) => {
                        result = value;
                        stats.ran.set(stats.ran.get() + 1);
                    }
                    Ok(HookOutcome::Cancel) => {
                        stats.ran.set(stats.ran.get() + 1);
                        stats.cancelled.set(true);
                        break;
                    }
                    Err(_) => {
                        stats.errors.set(stats.errors.get() + 1);
                        self.errors.fetch_add(1, Ordering::Relaxed);
                        result = snapshot;
                    }
                }
            }
        }

        HookRun {
            result,
            ran: stats.ran.get(),
            errors: stats.errors.get(),
            cancelled: stats.cancelled.get(),
            used_replace: !replace.is_empty(),
            conflicts,
        }
    }
}

/// Stage of the one-shot `next` continuation of an Around hook.
#[derive(Clone, Copy, PartialEq, Eq)]
enum NextStage {
    /// `next` has not been called yet: the hook may call it or fall through.
    Idle,
    /// The continuation is running right now.
    Running,
    /// The continuation completed and its result is saved.
    Done,
}

fn run_around_chain(
    chain: &[&HookEntry],
    pos: usize,
    args: &mut Value,
    base: &mut dyn FnMut(&mut Value) -> Value,
    stats: &HookStats,
    error_counter: &AtomicU64,
    base_panicked: &Cell<bool>,
) -> Value {
    if pos >= chain.len() {
        return base(args);
    }
    let entry = chain[pos];
    let callback = match entry.func.as_around() {
        Some(callback) => callback,
        None => {
            return run_around_chain(
                chain,
                pos + 1,
                args,
                base,
                stats,
                error_counter,
                base_panicked,
            )
        }
    };
    let snapshot = args.clone();
    // One-shot continuation (plan 82 R3): the side effect of the base call
    // runs at most once. A second `next` call is rejected with a panic that is
    // isolated and counted as a hook error.
    let mut stage = NextStage::Idle;
    let mut saved: Option<Value> = None;
    let outcome = {
        let mut next = |a: &mut Value| -> Value {
            match stage {
                NextStage::Idle => {
                    stage = NextStage::Running;
                    let value = run_around_chain(
                        chain,
                        pos + 1,
                        a,
                        base,
                        stats,
                        error_counter,
                        base_panicked,
                    );
                    stage = NextStage::Done;
                    saved = Some(value.clone());
                    value
                }
                NextStage::Running => {
                    panic!("hook `next` was called re-entrantly before returning")
                }
                NextStage::Done => panic!("hook `next` was called more than once"),
            }
        };
        catch_unwind(AssertUnwindSafe(|| callback(args, &mut next)))
    };
    let outcome = match outcome {
        Ok(outcome) => {
            stats.ran.set(stats.ran.get() + 1);
            outcome
        }
        Err(payload) => {
            if base_panicked.get() {
                // The original implementation panicked: that is its own error,
                // not a hook failure. Never retry the original action.
                std::panic::resume_unwind(payload);
            }
            stats.errors.set(stats.errors.get() + 1);
            error_counter.fetch_add(1, Ordering::Relaxed);
            *args = snapshot;
            return match stage {
                // The hook failed before touching the continuation: the rest
                // of the chain may still run once (reserve fallback).
                NextStage::Idle => run_around_chain(
                    chain,
                    pos + 1,
                    args,
                    base,
                    stats,
                    error_counter,
                    base_panicked,
                ),
                // The continuation already started: never run the base call a
                // second time; return what the completed call produced.
                NextStage::Running | NextStage::Done => saved.unwrap_or(Value::Null),
            };
        }
    };
    match outcome {
        HookOutcome::Value(value) => value,
        HookOutcome::Cancel => {
            stats.cancelled.set(true);
            saved.unwrap_or(Value::Null)
        }
        HookOutcome::Continue => match stage {
            NextStage::Done => saved.unwrap_or(Value::Null),
            NextStage::Idle | NextStage::Running => run_around_chain(
                chain,
                pos + 1,
                args,
                base,
                stats,
                error_counter,
                base_panicked,
            ),
        },
    }
}
