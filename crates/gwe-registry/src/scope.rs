//! Owner scope handles and scope collection (plan 45 §5.5, P3/P7).
//!
//! Every registration/subscription/hook made by an addon is recorded in its
//! [`Scope`] as a [`ScopeHandle`] holding a release closure. Releasing the
//! scope unregisters everything in reverse registration order (deterministic
//! rollback), and every handle is idempotent: releasing twice (explicitly and
//! on drop) runs the closure at most once.
//!
//! The concrete "remove everything of an owner" operations live next to each
//! mechanism (`Registry::remove_owner`, `EventBus::unsubscribe_owner`,
//! `HookRegistry::unregister_owner`, `ListRegistry::remove_owner`,
//! `ProviderSlot::remove_owner`); a scope combines the per-handle ones.

use std::fmt;
use std::panic::{catch_unwind, resume_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicU64, Ordering};

use crate::ids::Owner;

static NEXT_HANDLE_ID: AtomicU64 = AtomicU64::new(1);

type ReleaseFn = Box<dyn FnOnce() + Send + Sync>;

/// Moves every element of `items` matching `pred` into `detached`, keeping the
/// relative order of the rest. The moved elements are only moved, never
/// dropped, so their destructors run after the caller releases its lock.
///
/// Returns the number of elements moved.
pub(crate) fn detach_matching<T>(
    items: &mut Vec<T>,
    detached: &mut Vec<T>,
    mut pred: impl FnMut(&T) -> bool,
) -> usize {
    let mut index = 0;
    while index < items.len() {
        if pred(&items[index]) {
            detached.push(items.remove(index));
        } else {
            index += 1;
        }
    }
    detached.len()
}

/// Drops detached entries one by one outside of any registry lock. A panic in a
/// destructor is isolated (counted in the registry error counter) so it neither
/// poisons the lock nor skips the destruction of the remaining entries
/// (plan 62 §7 Q3.1).
pub(crate) fn discard_isolated<T>(items: Vec<T>, errors: &AtomicU64) {
    for item in items {
        if catch_unwind(AssertUnwindSafe(move || drop(item))).is_err() {
            errors.fetch_add(1, Ordering::Relaxed);
        }
    }
}

/// Handle of one scoped registration. Runs its release closure on
/// [`ScopeHandle::release`] or on drop, whichever comes first, and never twice.
pub struct ScopeHandle {
    id: u64,
    release: Option<ReleaseFn>,
}

impl ScopeHandle {
    /// Wrap a release closure.
    pub fn new(release: impl FnOnce() + Send + Sync + 'static) -> Self {
        Self {
            id: NEXT_HANDLE_ID.fetch_add(1, Ordering::Relaxed),
            release: Some(Box::new(release)),
        }
    }

    /// A handle that does nothing.
    pub fn noop() -> Self {
        Self::new(|| {})
    }

    /// Unique handle id (useful for tests and diagnostics).
    pub fn id(&self) -> u64 {
        self.id
    }

    /// True once the release closure has run (or the handle is empty).
    pub fn is_released(&self) -> bool {
        self.release.is_none()
    }

    /// Run the release closure if it has not run yet. Idempotent.
    pub fn release(&mut self) {
        if let Some(release) = self.release.take() {
            release();
        }
    }
}

impl Drop for ScopeHandle {
    fn drop(&mut self) {
        self.release();
    }
}

impl fmt::Debug for ScopeHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ScopeHandle")
            .field("id", &self.id)
            .field("released", &self.is_released())
            .finish()
    }
}

/// Collection of handles of one owner; releasing the scope releases every
/// handle in reverse registration order (plan 45 §5.5).
#[derive(Debug)]
pub struct Scope {
    owner: Owner,
    handles: Vec<ScopeHandle>,
    released: bool,
}

impl Scope {
    /// Create an empty scope for `owner`.
    pub fn new(owner: Owner) -> Self {
        Self {
            owner,
            handles: Vec::new(),
            released: false,
        }
    }

    /// Owner of the scope.
    pub fn owner(&self) -> &Owner {
        &self.owner
    }

    /// Attach a handle. If the scope has already been released, the handle is
    /// released immediately.
    pub fn attach(&mut self, mut handle: ScopeHandle) {
        if self.released {
            handle.release();
        } else {
            self.handles.push(handle);
        }
    }

    /// Create and attach a handle from a release closure; returns the handle
    /// id.
    pub fn on_release(&mut self, release: impl FnOnce() + Send + Sync + 'static) -> u64 {
        let handle = ScopeHandle::new(release);
        let id = handle.id();
        self.attach(handle);
        id
    }

    /// Number of attached handles (including already released ones).
    pub fn len(&self) -> usize {
        self.handles.len()
    }

    /// True when no handles are attached.
    pub fn is_empty(&self) -> bool {
        self.handles.is_empty()
    }

    /// True after [`Scope::release`].
    pub fn is_released(&self) -> bool {
        self.released
    }

    /// Release every attached handle in reverse registration order. Idempotent.
    ///
    /// Every handle is released even when one release closure panics; the first
    /// panic is resumed afterwards, so a broken registration never leaves the
    /// rest of the addon registered (plan 62 §7 Q3.1).
    pub fn release(&mut self) {
        if self.released && self.handles.is_empty() {
            return;
        }
        self.released = true;
        let mut panic: Option<Box<dyn std::any::Any + Send>> = None;
        while let Some(mut handle) = self.handles.pop() {
            if let Err(payload) = catch_unwind(AssertUnwindSafe(move || handle.release())) {
                if panic.is_none() {
                    panic = Some(payload);
                }
            }
        }
        if let Some(payload) = panic {
            resume_unwind(payload);
        }
    }
}

impl Drop for Scope {
    fn drop(&mut self) {
        self.release();
    }
}
