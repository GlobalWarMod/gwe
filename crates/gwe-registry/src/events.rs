//! Event bus: typed Rust events and named engine events with schemas
//! (plan 45 §5.2).
//!
//! * **Typed events** — Rust payloads keyed by `TypeId`
//!   ([`EventBus::subscribe_typed`] / [`EventBus::emit_typed`]): no
//!   serialization on the Rust path.
//! * **Named events** — `<namespace>.<name>` declared with an [`EventSchema`]
//!   (argument types and [`EventFlags`]); `emit` validates the argument count
//!   and types against the schema ([`EventBus::emit_named`]).
//!
//! Delivery order: `priority` descending, addon `rank` descending, `seq`
//! ascending (plan 45 §5.2). Every handler is isolated with `catch_unwind`: a
//! panic is counted in [`EventBus::error_count`] and treated as
//! [`EventReply::Continue`]; the bus never panics because of a handler.
//!
//! `emit` without subscribers is a fast path (atomic counter check, no
//! allocation of the subscriber list). Nested emits are allowed up to
//! [`MAX_EMIT_DEPTH`] levels; deeper nesting returns
//!
//! # Queue classes (plan 80A contract)
//!
//! [`EventBus`] is not a queue: `emit_named` / `emit_typed` call the listeners
//! synchronously on the emitting thread. The delivery class table of plan 80
//! §7 still applies to the events it carries, and the bus fixes three
//! properties of the delivery (80A records them, behaviour unchanged):
//!
//! | class | when full | restore |
//! |---|---|---|
//! | mandatory fact, confirmed command | reserve space before the action, refuse the command without room | recorded result / transition id, de-duplicated |
//! | last value wins | coalesce by key + generation, count the replacements | snapshot of the current value |
//! | control front, ownership change | check the context, keep releases, drop only pending actions of the old context | resync the physical state |
//! | frame effect | bounded age, evict by significance | never replay an old sound/effect |
//! | service (completion, unsubscribe, close) | own reserve, guaranteed exit without waiting on the same thread | check token and revision |
//!
//! * The listener list is **cloned under the read lock before the loop**
//!   (`emit_named` / `emit_typed`), so a subscription removed by a listener
//!   still receives the emit in flight: the snapshot is the delivery set
//!   (B2/B4 — the clone and the sort happen on every emit).
//! * A `once` subscription is detached by `remove_once` **after** the loop
//!   (B1): a nested emit inside the handler still sees it, so `once` can fire
//!   twice; a cancelled chain leaves it registered for the next emit.
//! * The last `Arc` of a listener can drop inside the loop (when the snapshot
//!   is the last owner); a panicking `Drop` there escapes the `catch_unwind`
//!   around the handler body and aborts the remaining listeners (B2).
//! * [`EventFlags::CRITICAL`] / [`EventFlags::BATCH`] are declared on the
//!   schema only — the delivery path does not read them yet (B3).

use std::any::{Any, TypeId};
use std::cell::Cell;
use std::collections::HashMap;
use std::fmt;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, RwLock};

use crate::error::EventError;
use crate::ids::Owner;
use crate::patch::Value;
use crate::scope::{detach_matching, discard_isolated, ScopeHandle};

/// Maximum length of an event name in bytes.
pub const MAX_EVENT_NAME_LEN: usize = 128;

/// Maximum nesting depth of `emit` calls on one thread.
pub const MAX_EMIT_DEPTH: usize = 8;

/// `EventFlags`: the event has a result value (`EventReply::Replace`).
pub const EVENT_FLAG_HAS_RESULT: u32 = 1 << 0;
/// `EventFlags`: the event may be batched per tick.
pub const EVENT_FLAG_BATCH: u32 = 1 << 1;
/// `EventFlags`: the event is critical (cannot be cancelled silently).
pub const EVENT_FLAG_CRITICAL: u32 = 1 << 2;

/// Validated event name `<namespace>.<name>`, e.g. `actor.on_before_hit` or
/// `addon:demo_addon.tick`.
#[derive(Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Debug)]
pub struct EventName(String);

impl EventName {
    /// Validate and build an event name.
    pub fn parse(s: &str) -> Result<Self, EventError> {
        validate_event_name(s)?;
        Ok(Self(s.to_string()))
    }

    /// Borrow the name.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for EventName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Validate an event name (plan 45 §3.2/§5.2): non-empty, at most
/// [`MAX_EVENT_NAME_LEN`] bytes, at least one `.` separator, no empty
/// segments, characters `[A-Za-z0-9_.:]` only.
pub fn validate_event_name(s: &str) -> Result<(), EventError> {
    let bad = || EventError::InvalidName(s.to_string());
    if s.is_empty() || s.len() > MAX_EVENT_NAME_LEN {
        return Err(bad());
    }
    if !s.contains('.') || s.starts_with('.') || s.ends_with('.') || s.contains("..") {
        return Err(bad());
    }
    for ch in s.chars() {
        if !(ch.is_ascii_alphanumeric() || matches!(ch, '_' | '.' | ':')) {
            return Err(bad());
        }
    }
    Ok(())
}

/// Argument type of a named event (plan 45 §5.2).
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum EventType {
    /// Boolean.
    Bool,
    /// Signed 64-bit integer.
    Int,
    /// 64-bit float.
    Float,
    /// UTF-8 string.
    Str,
    /// Entity id (stored as integer).
    Entity,
    /// Object id (stored as integer).
    Object,
    /// 3D vector (a list of 3 numbers).
    Vec3,
    /// Table (map).
    Table,
    /// Any value.
    Any,
}

impl EventType {
    /// Schema name of the type (`bool`, `int`, `float`, `str`, `entity`,
    /// `object`, `vec3`, `table`, `any`).
    pub fn name(&self) -> &'static str {
        match self {
            EventType::Bool => "bool",
            EventType::Int => "int",
            EventType::Float => "float",
            EventType::Str => "str",
            EventType::Entity => "entity",
            EventType::Object => "object",
            EventType::Vec3 => "vec3",
            EventType::Table => "table",
            EventType::Any => "any",
        }
    }

    /// Parse a schema type name.
    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "bool" => EventType::Bool,
            "int" => EventType::Int,
            "float" => EventType::Float,
            "str" => EventType::Str,
            "entity" => EventType::Entity,
            "object" => EventType::Object,
            "vec3" => EventType::Vec3,
            "table" => EventType::Table,
            "any" => EventType::Any,
            _ => return None,
        })
    }

    /// True when `value` matches this schema type.
    pub fn matches(&self, value: &Value) -> bool {
        match self {
            EventType::Bool => matches!(value, Value::Bool(_)),
            EventType::Int => matches!(value, Value::Int(_)),
            EventType::Float => matches!(value, Value::Float(_) | Value::Int(_)),
            EventType::Str => matches!(value, Value::Str(_)),
            EventType::Entity => matches!(value, Value::Int(_)),
            EventType::Object => matches!(value, Value::Int(_)),
            EventType::Vec3 => matches!(value, Value::List(items) if items.len() == 3),
            EventType::Table => matches!(value, Value::Map(_)),
            EventType::Any => true,
        }
    }
}

/// Bit flags of an event schema ([`EVENT_FLAG_HAS_RESULT`],
/// [`EVENT_FLAG_BATCH`], [`EVENT_FLAG_CRITICAL`]).
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct EventFlags(u32);

impl EventFlags {
    /// No flags.
    pub const EMPTY: Self = Self(0);
    /// `HAS_RESULT`: handlers may return [`EventReply::Replace`].
    pub const HAS_RESULT: Self = Self(EVENT_FLAG_HAS_RESULT);
    /// `BATCH`: the event may be batched per tick.
    pub const BATCH: Self = Self(EVENT_FLAG_BATCH);
    /// `CRITICAL`: the event is critical.
    pub const CRITICAL: Self = Self(EVENT_FLAG_CRITICAL);

    /// Raw bits.
    pub fn bits(&self) -> u32 {
        self.0
    }

    /// Build from raw bits.
    pub fn from_bits(bits: u32) -> Self {
        Self(bits)
    }

    /// True when all bits of `other` are set.
    pub fn contains(&self, other: EventFlags) -> bool {
        (self.0 & other.0) == other.0
    }

    /// Combine two flag sets.
    pub fn union(&self, other: EventFlags) -> Self {
        Self(self.0 | other.0)
    }

    /// True when `HAS_RESULT` is set.
    pub fn has_result(&self) -> bool {
        self.contains(EventFlags::HAS_RESULT)
    }

    /// True when `BATCH` is set.
    pub fn is_batched(&self) -> bool {
        self.contains(EventFlags::BATCH)
    }

    /// True when `CRITICAL` is set.
    pub fn is_critical(&self) -> bool {
        self.contains(EventFlags::CRITICAL)
    }
}

/// Schema of a named event: argument types and flags.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EventSchema {
    /// Event name.
    pub name: EventName,
    /// Argument types in positional order.
    pub args: Vec<EventType>,
    /// Event flags.
    pub flags: EventFlags,
}

impl EventSchema {
    /// Schema with no arguments and no flags.
    pub fn new(name: EventName) -> Self {
        Self {
            name,
            args: Vec::new(),
            flags: EventFlags::EMPTY,
        }
    }

    /// Append an argument type (adding an argument at the end is
    /// source-compatible, plan 45 §7.6).
    pub fn with_arg(mut self, ty: EventType) -> Self {
        self.args.push(ty);
        self
    }

    /// Set flags.
    pub fn with_flags(mut self, flags: EventFlags) -> Self {
        self.flags = flags;
        self
    }

    /// Mark the event as having a result (`HAS_RESULT`).
    pub fn with_result(mut self) -> Self {
        self.flags = self.flags.union(EventFlags::HAS_RESULT);
        self
    }

    /// True when `HAS_RESULT` is set.
    pub fn has_result(&self) -> bool {
        self.flags.has_result()
    }

    /// Validate the argument count and types of an `emit` call.
    pub fn check_args(&self, args: &[Value]) -> Result<(), EventError> {
        if args.len() != self.args.len() {
            return Err(EventError::ArgCount {
                name: self.name.to_string(),
                expected: self.args.len(),
                found: args.len(),
            });
        }
        for (index, (expected, value)) in self.args.iter().zip(args.iter()).enumerate() {
            if !expected.matches(value) {
                return Err(EventError::ArgType {
                    name: self.name.to_string(),
                    index,
                    expected: expected.name(),
                    found: value.type_name(),
                });
            }
        }
        Ok(())
    }
}

/// Reply of an event handler (plan 45 §5.2).
#[derive(Clone, Debug, PartialEq)]
pub enum EventReply {
    /// Continue delivering to the remaining handlers.
    Continue,
    /// Stop delivery immediately; the event is marked cancelled.
    Cancel,
    /// Provide a result value (for events with `HAS_RESULT`); the first
    /// `Replace` wins, delivery continues.
    Replace(Value),
}

/// Event call passed to named handlers.
#[derive(Clone, Debug, PartialEq)]
pub struct EventCall {
    /// Event name.
    pub name: EventName,
    /// Validated arguments.
    pub args: Vec<Value>,
}

/// Subscription options: priority (higher first), addon rank (higher first)
/// and `once` (auto-unsubscribe after the first delivery).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct SubOptions {
    /// Call priority; higher runs earlier (default 0).
    pub priority: i32,
    /// Addon load rank; higher runs earlier at equal priority (default 0).
    pub rank: u16,
    /// Remove the subscription after the first delivery.
    pub once: bool,
}

impl SubOptions {
    /// Default options.
    pub fn new() -> Self {
        Self::default()
    }

    /// Set the priority.
    pub fn with_priority(mut self, priority: i32) -> Self {
        self.priority = priority;
        self
    }

    /// Set the addon rank.
    pub fn with_rank(mut self, rank: u16) -> Self {
        self.rank = rank;
        self
    }

    /// Mark the subscription as one-shot.
    pub fn once(mut self) -> Self {
        self.once = true;
        self
    }
}

/// Subscription handle returned by `subscribe_*`; idempotent for
/// [`EventBus::unsubscribe`].
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, PartialOrd, Ord)]
pub struct SubscriptionId(pub u64);

/// Handler of a named event.
pub type NamedHandler = Arc<dyn Fn(&EventCall) -> EventReply + Send + Sync>;

/// Handler of a typed Rust event.
pub type TypedHandler<E> = Arc<dyn Fn(&E) -> EventReply + Send + Sync>;

#[derive(Clone)]
struct NamedSub {
    id: SubscriptionId,
    owner: Owner,
    priority: i32,
    rank: u16,
    seq: u64,
    once: bool,
    handler: NamedHandler,
}

#[derive(Clone)]
struct TypedSub {
    id: SubscriptionId,
    owner: Owner,
    priority: i32,
    rank: u16,
    seq: u64,
    once: bool,
    handler: Arc<dyn Any + Send + Sync>,
}

fn delivery_key(priority: i32, rank: u16, seq: u64) -> (std::cmp::Reverse<i32>, std::cmp::Reverse<u16>, u64) {
    (std::cmp::Reverse(priority), std::cmp::Reverse(rank), seq)
}

struct BusState {
    schemas: HashMap<String, EventSchema>,
    named: HashMap<String, Vec<NamedSub>>,
    typed: HashMap<TypeId, Vec<TypedSub>>,
}

/// Event bus shared by built-in subsystems and addons (plan 45 §5.2).
pub struct EventBus {
    state: RwLock<BusState>,
    next_id: AtomicU64,
    subscribers: AtomicUsize,
    errors: AtomicU64,
}

impl Default for EventBus {
    fn default() -> Self {
        Self::new()
    }
}

impl EventBus {
    /// Create an empty bus.
    pub fn new() -> Self {
        Self {
            state: RwLock::new(BusState {
                schemas: HashMap::new(),
                named: HashMap::new(),
                typed: HashMap::new(),
            }),
            next_id: AtomicU64::new(1),
            subscribers: AtomicUsize::new(0),
            errors: AtomicU64::new(0),
        }
    }

    fn next_subscription_id(&self) -> SubscriptionId {
        SubscriptionId(self.next_id.fetch_add(1, Ordering::Relaxed))
    }

    /// Declare a named event schema. Declaring the same schema twice is Ok;
    /// a different schema for the same name is an error.
    pub fn declare(&self, schema: EventSchema) -> Result<(), EventError> {
        let mut state = self.state.write().unwrap_or_else(|e| e.into_inner());
        let name = schema.name.to_string();
        if let Some(existing) = state.schemas.get(&name) {
            if *existing == schema {
                return Ok(());
            }
            return Err(EventError::AlreadyDeclared {
                name,
                detail: format!(
                    "args {:?} flags {:?} vs args {:?} flags {:?}",
                    existing.args, existing.flags, schema.args, schema.flags
                ),
            });
        }
        state.schemas.insert(name, schema);
        Ok(())
    }

    /// Schema of a declared named event.
    pub fn schema(&self, name: &str) -> Option<EventSchema> {
        let state = self.state.read().unwrap_or_else(|e| e.into_inner());
        state.schemas.get(name).cloned()
    }

    /// Names of all declared events, sorted.
    pub fn event_names(&self) -> Vec<String> {
        let state = self.state.read().unwrap_or_else(|e| e.into_inner());
        let mut names: Vec<String> = state.schemas.keys().cloned().collect();
        names.sort();
        names
    }

    /// Subscribe a named-event handler. The event must be declared first.
    pub fn subscribe_named(
        &self,
        name: &str,
        owner: Owner,
        opts: SubOptions,
        handler: NamedHandler,
    ) -> Result<SubscriptionId, EventError> {
        let mut state = self.state.write().unwrap_or_else(|e| e.into_inner());
        if !state.schemas.contains_key(name) {
            return Err(EventError::NotDeclared(name.to_string()));
        }
        let id = self.next_subscription_id();
        state.named.entry(name.to_string()).or_default().push(NamedSub {
            id,
            owner,
            priority: opts.priority,
            rank: opts.rank,
            seq: id.0,
            once: opts.once,
            handler,
        });
        self.subscribers.fetch_add(1, Ordering::Relaxed);
        Ok(id)
    }

    /// Subscribe a typed Rust event handler. Typed events need no declaration.
    pub fn subscribe_typed<E: 'static>(
        &self,
        owner: Owner,
        opts: SubOptions,
        handler: TypedHandler<E>,
    ) -> SubscriptionId {
        let mut state = self.state.write().unwrap_or_else(|e| e.into_inner());
        let id = self.next_subscription_id();
        let erased: Arc<dyn Any + Send + Sync> = Arc::new(handler);
        state
            .typed
            .entry(TypeId::of::<E>())
            .or_default()
            .push(TypedSub {
                id,
                owner,
                priority: opts.priority,
                rank: opts.rank,
                seq: id.0,
                once: opts.once,
                handler: erased,
            });
        self.subscribers.fetch_add(1, Ordering::Relaxed);
        id
    }

    /// Unsubscribe by handle. Idempotent: returns true only when a
    /// subscription was actually removed.
    ///
    /// The removed subscriptions are detached (and the index updated) under the
    /// write lock, but their destructors run only after the lock is released:
    /// a handler may own the last [`ScopeHandle`] of another subscription on
    /// this same bus, whose release re-enters [`EventBus::unsubscribe`]
    /// (plan 62 §7 Q3.1).
    pub fn unsubscribe(&self, id: SubscriptionId) -> bool {
        let mut named: Vec<NamedSub> = Vec::new();
        let mut typed: Vec<TypedSub> = Vec::new();
        {
            let mut state = self.state.write().unwrap_or_else(|e| e.into_inner());
            for subs in state.named.values_mut() {
                detach_matching(subs, &mut named, |sub| sub.id == id);
            }
            for subs in state.typed.values_mut() {
                detach_matching(subs, &mut typed, |sub| sub.id == id);
            }
        }
        let removed = named.len() + typed.len();
        if removed > 0 {
            self.subscribers.fetch_sub(removed, Ordering::Relaxed);
        }
        discard_isolated(named, &self.errors);
        discard_isolated(typed, &self.errors);
        removed > 0
    }

    /// Remove every subscription owned by `owner` (scope cleanup). Returns the
    /// number of removed subscriptions. Destructors run outside the lock (see
    /// [`EventBus::unsubscribe`]).
    pub fn unsubscribe_owner(&self, owner: &Owner) -> usize {
        let mut named: Vec<NamedSub> = Vec::new();
        let mut typed: Vec<TypedSub> = Vec::new();
        {
            let mut state = self.state.write().unwrap_or_else(|e| e.into_inner());
            for subs in state.named.values_mut() {
                detach_matching(subs, &mut named, |sub| &sub.owner == owner);
            }
            for subs in state.typed.values_mut() {
                detach_matching(subs, &mut typed, |sub| &sub.owner == owner);
            }
        }
        let removed = named.len() + typed.len();
        if removed > 0 {
            self.subscribers.fetch_sub(removed, Ordering::Relaxed);
        }
        discard_isolated(named, &self.errors);
        discard_isolated(typed, &self.errors);
        removed
    }

    /// Build a scope handle that unsubscribes `id` when released.
    pub fn subscription_handle(self: &Arc<Self>, id: SubscriptionId) -> ScopeHandle {
        let bus = Arc::clone(self);
        ScopeHandle::new(move || {
            bus.unsubscribe(id);
        })
    }

    /// Total number of active subscriptions (named + typed).
    pub fn subscriber_count(&self) -> usize {
        self.subscribers.load(Ordering::Relaxed)
    }

    /// Number of handler panics isolated by the bus (a panicking handler or a
    /// panicking destructor of a removed subscription).
    pub fn error_count(&self) -> u64 {
        self.errors.load(Ordering::Relaxed)
    }

    /// Fast path: true when the named event has at least one subscriber.
    pub fn has_subscribers(&self, name: &str) -> bool {
        if self.subscribers.load(Ordering::Relaxed) == 0 {
            return false;
        }
        let state = self.state.read().unwrap_or_else(|e| e.into_inner());
        state.named.get(name).map_or(false, |subs| !subs.is_empty())
    }

    /// Fast path: true when the typed event has at least one subscriber.
    pub fn has_typed_subscribers<E: 'static>(&self) -> bool {
        if self.subscribers.load(Ordering::Relaxed) == 0 {
            return false;
        }
        let state = self.state.read().unwrap_or_else(|e| e.into_inner());
        state
            .typed
            .get(&TypeId::of::<E>())
            .map_or(false, |subs| !subs.is_empty())
    }

    /// Emit a named event. Validates the arguments against the declared
    /// schema, then calls the handlers in delivery order.
    pub fn emit_named(&self, name: &str, args: Vec<Value>) -> Result<EventReply, EventError> {
        let _depth = EmitDepthGuard::enter()?;
        let (call, mut subs) = {
            let state = self.state.read().unwrap_or_else(|e| e.into_inner());
            let schema = state
                .schemas
                .get(name)
                .ok_or_else(|| EventError::NotDeclared(name.to_string()))?;
            schema.check_args(&args)?;
            let call = EventCall {
                name: schema.name.clone(),
                args,
            };
            let mut subs: Vec<NamedSub> = state.named.get(name).cloned().unwrap_or_default();
            subs.sort_by_key(|sub| delivery_key(sub.priority, sub.rank, sub.seq));
            (call, subs)
        };
        let mut result: Option<Value> = None;
        let mut cancelled = false;
        let mut invoked_once: Vec<SubscriptionId> = Vec::new();
        for sub in subs.drain(..) {
            if sub.once {
                invoked_once.push(sub.id);
            }
            let reply = match catch_unwind(AssertUnwindSafe(|| (sub.handler)(&call))) {
                Ok(reply) => reply,
                Err(_) => {
                    self.errors.fetch_add(1, Ordering::Relaxed);
                    continue;
                }
            };
            match reply {
                EventReply::Continue => {}
                EventReply::Cancel => {
                    cancelled = true;
                    break;
                }
                EventReply::Replace(value) => {
                    if result.is_none() {
                        result = Some(value);
                    }
                }
            }
        }
        self.remove_once(&invoked_once);
        if cancelled {
            Ok(EventReply::Cancel)
        } else {
            Ok(result.map(EventReply::Replace).unwrap_or(EventReply::Continue))
        }
    }

    /// Emit a typed Rust event. Returns `Ok(Continue)` immediately when there
    /// are no subscribers, without touching the subscriber map.
    pub fn emit_typed<E: 'static>(&self, event: &E) -> Result<EventReply, EventError> {
        let _depth = EmitDepthGuard::enter()?;
        if self.subscribers.load(Ordering::Relaxed) == 0 {
            return Ok(EventReply::Continue);
        }
        let mut subs = {
            let state = self.state.read().unwrap_or_else(|e| e.into_inner());
            let mut subs: Vec<TypedSub> = match state.typed.get(&TypeId::of::<E>()) {
                Some(subs) if !subs.is_empty() => subs.clone(),
                _ => return Ok(EventReply::Continue),
            };
            subs.sort_by_key(|sub| delivery_key(sub.priority, sub.rank, sub.seq));
            subs
        };
        let mut result: Option<Value> = None;
        let mut cancelled = false;
        let mut invoked_once: Vec<SubscriptionId> = Vec::new();
        for sub in subs.drain(..) {
            if sub.once {
                invoked_once.push(sub.id);
            }
            let handler = match sub.handler.downcast_ref::<TypedHandler<E>>() {
                Some(handler) => handler,
                None => {
                    self.errors.fetch_add(1, Ordering::Relaxed);
                    continue;
                }
            };
            let reply = match catch_unwind(AssertUnwindSafe(|| handler(event))) {
                Ok(reply) => reply,
                Err(_) => {
                    self.errors.fetch_add(1, Ordering::Relaxed);
                    continue;
                }
            };
            match reply {
                EventReply::Continue => {}
                EventReply::Cancel => {
                    cancelled = true;
                    break;
                }
                EventReply::Replace(value) => {
                    if result.is_none() {
                        result = Some(value);
                    }
                }
            }
        }
        self.remove_once(&invoked_once);
        if cancelled {
            Ok(EventReply::Cancel)
        } else {
            Ok(result.map(EventReply::Replace).unwrap_or(EventReply::Continue))
        }
    }

    fn remove_once(&self, once_ids: &[SubscriptionId]) {
        if once_ids.is_empty() {
            return;
        }
        let mut named: Vec<NamedSub> = Vec::new();
        let mut typed: Vec<TypedSub> = Vec::new();
        {
            let mut state = self.state.write().unwrap_or_else(|e| e.into_inner());
            for subs in state.named.values_mut() {
                detach_matching(subs, &mut named, |sub| {
                    sub.once && once_ids.contains(&sub.id)
                });
            }
            for subs in state.typed.values_mut() {
                detach_matching(subs, &mut typed, |sub| {
                    sub.once && once_ids.contains(&sub.id)
                });
            }
        }
        let removed = named.len() + typed.len();
        if removed > 0 {
            self.subscribers.fetch_sub(removed, Ordering::Relaxed);
        }
        discard_isolated(named, &self.errors);
        discard_isolated(typed, &self.errors);
    }
}

thread_local! {
    static EMIT_DEPTH: Cell<usize> = const { Cell::new(0) };
}

struct EmitDepthGuard;

impl EmitDepthGuard {
    fn enter() -> Result<Self, EventError> {
        EMIT_DEPTH.with(|depth| {
            let current = depth.get();
            if current >= MAX_EMIT_DEPTH {
                Err(EventError::RecursionLimit {
                    limit: MAX_EMIT_DEPTH,
                })
            } else {
                depth.set(current + 1);
                Ok(EmitDepthGuard)
            }
        })
    }
}

impl Drop for EmitDepthGuard {
    fn drop(&mut self) {
        EMIT_DEPTH.with(|depth| depth.set(depth.get().saturating_sub(1)));
    }
}
