//! Typed registry hub (plan 45 §4.1, rule 6): every domain crate owns its
//! registry type and registers the instance in the shared [`RegistryHub`];
//! other subsystems obtain a typed [`RegistryRef`] handle instead of walking
//! an `Any` map in hot paths.
//!
//! The hub is keyed by the Rust type of the registry (`TypeId`), so one
//! instance per registry type is stored. Access is guarded by a `RwLock`; the
//! returned [`RegistryRef`] is a cheap `Arc` clone usable from any thread.

use std::any::{type_name, Any, TypeId};
use std::collections::HashMap;
use std::fmt;
use std::sync::{Arc, RwLock, RwLockReadGuard, RwLockWriteGuard};

use crate::error::HubError;

struct HubSlot {
    name: String,
    type_name: &'static str,
    value: Box<dyn Any + Send + Sync>,
}

#[derive(Default)]
struct HubState {
    by_type: HashMap<TypeId, HubSlot>,
    order: Vec<TypeId>,
}

/// Hub of typed registries shared across subsystems (plan 45 §4.1).
#[derive(Default)]
pub struct RegistryHub {
    inner: RwLock<HubState>,
}

impl RegistryHub {
    /// Create an empty hub.
    pub fn new() -> Self {
        Self::default()
    }

    /// Register a registry instance of type `T`. Returns a typed handle.
    /// A second instance of the same Rust type is rejected with
    /// [`HubError::AlreadyRegistered`].
    pub fn insert<T: Any + Send + Sync>(
        &self,
        name: impl Into<String>,
        value: T,
    ) -> Result<RegistryRef<T>, HubError> {
        let name = name.into();
        if name.is_empty() {
            return Err(HubError::EmptyName);
        }
        let type_id = TypeId::of::<T>();
        let mut state = self.inner.write().unwrap_or_else(|e| e.into_inner());
        if let Some(slot) = state.by_type.get(&type_id) {
            return Err(HubError::AlreadyRegistered {
                existing: slot.name.clone(),
                incoming: name,
            });
        }
        let shared = Arc::new(RwLock::new(value));
        let boxed: Box<dyn Any + Send + Sync> = Box::new(Arc::clone(&shared));
        state.order.push(type_id);
        state.by_type.insert(
            type_id,
            HubSlot {
                name: name.clone(),
                type_name: type_name::<T>(),
                value: boxed,
            },
        );
        Ok(RegistryRef {
            inner: shared,
            name,
        })
    }

    /// Typed handle to the registry of type `T`, if registered.
    pub fn get<T: Any + Send + Sync>(&self) -> Option<RegistryRef<T>> {
        let state = self.inner.read().unwrap_or_else(|e| e.into_inner());
        let slot = state.by_type.get(&TypeId::of::<T>())?;
        let arc = slot.value.downcast_ref::<Arc<RwLock<T>>>()?;
        Some(RegistryRef {
            inner: Arc::clone(arc),
            name: slot.name.clone(),
        })
    }

    /// True when a registry of type `T` is registered.
    pub fn contains<T: Any + Send + Sync>(&self) -> bool {
        let state = self.inner.read().unwrap_or_else(|e| e.into_inner());
        state.by_type.contains_key(&TypeId::of::<T>())
    }

    /// Number of registered registries.
    pub fn len(&self) -> usize {
        let state = self.inner.read().unwrap_or_else(|e| e.into_inner());
        state.by_type.len()
    }

    /// True when the hub is empty.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Names and Rust type names of all registries in registration order
    /// (for `registry_list` diagnostics, plan 45 §4.1 rule 4).
    pub fn names(&self) -> Vec<(String, &'static str)> {
        let state = self.inner.read().unwrap_or_else(|e| e.into_inner());
        state
            .order
            .iter()
            .filter_map(|type_id| state.by_type.get(type_id))
            .map(|slot| (slot.name.clone(), slot.type_name))
            .collect()
    }
}

/// Cheap typed handle (`Arc` clone) to a registry stored in a [`RegistryHub`].
pub struct RegistryRef<T> {
    inner: Arc<RwLock<T>>,
    name: String,
}

impl<T> Clone for RegistryRef<T> {
    fn clone(&self) -> Self {
        Self {
            inner: Arc::clone(&self.inner),
            name: self.name.clone(),
        }
    }
}

impl<T> fmt::Debug for RegistryRef<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RegistryRef")
            .field("name", &self.name)
            .finish()
    }
}

impl<T> RegistryRef<T> {
    /// Registry name assigned in the hub.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Shared read access (poisoning is recovered: registries hold plain data
    /// and never panic while locked).
    pub fn read(&self) -> RwLockReadGuard<'_, T> {
        self.inner.read().unwrap_or_else(|e| e.into_inner())
    }

    /// Shared write access.
    pub fn write(&self) -> RwLockWriteGuard<'_, T> {
        self.inner.write().unwrap_or_else(|e| e.into_inner())
    }

    /// Number of strong references (the hub keeps one while registered).
    pub fn strong_count(&self) -> usize {
        Arc::strong_count(&self.inner)
    }
}
