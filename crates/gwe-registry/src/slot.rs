//! Provider slot (plan 45 §4.1 `ProviderSlot<T>`): exactly one active
//! implementation chosen among the registered providers of a subsystem
//! (menu, HUD theme, weather, world pack).
//!
//! Providers are registered with an owner and an [`Order`]. A profile may pin
//! an explicit selection ([`ProviderSlot::select`]); without a selection the
//! highest-order provider wins (the same "higher wins" rule as in registries,
//! plan 45 §3.3 Q3). A pinned provider that is later unregistered falls back
//! to automatic selection instead of failing.

use crate::error::RegistryError;
use crate::ids::{Ctx, Owner};
use crate::registry::{ConflictRecord, Entry, RegisterOutcome, Registry};

/// Slot of interchangeable providers of one subsystem (plan 45 §4.1).
#[derive(Clone, Debug)]
pub struct ProviderSlot<T> {
    slot: String,
    providers: Registry<String, T>,
    selected: Option<String>,
}

impl<T> ProviderSlot<T> {
    /// Create an empty slot with the given name (e.g. `world.weather`).
    pub fn new(slot: impl Into<String>) -> Self {
        let slot = slot.into();
        let providers = Registry::new(format!("slot:{slot}"));
        Self {
            slot,
            providers,
            selected: None,
        }
    }

    /// Slot name.
    pub fn name(&self) -> &str {
        &self.slot
    }

    /// Register a provider under `id` in the context scope.
    pub fn register(
        &mut self,
        id: &str,
        value: T,
        ctx: &mut Ctx,
    ) -> Result<RegisterOutcome, RegistryError> {
        self.providers.register_ordered(id.to_string(), value, 0, ctx)
    }

    /// Register a provider with an explicit `order`.
    pub fn register_ordered(
        &mut self,
        id: &str,
        value: T,
        order: i32,
        ctx: &mut Ctx,
    ) -> Result<RegisterOutcome, RegistryError> {
        self.providers
            .register_ordered(id.to_string(), value, order, ctx)
    }

    /// Remove a provider; clears the pinned selection if it pointed at it.
    pub fn unregister(
        &mut self,
        id: &str,
        ctx: &Ctx,
    ) -> Result<Option<Entry<String, T>>, RegistryError> {
        let removed = self.providers.remove(&id.to_string(), ctx)?;
        if removed.is_some() && self.selected.as_deref() == Some(id) {
            self.selected = None;
        }
        Ok(removed)
    }

    /// Pin the active provider (`Some(id)`) or return to automatic selection
    /// (`None`). Selecting an unknown provider is [`RegistryError::NotFound`].
    pub fn select(&mut self, id: Option<&str>) -> Result<(), RegistryError> {
        match id {
            None => {
                self.selected = None;
                Ok(())
            }
            Some(id) => {
                if !self.providers.contains(&id.to_string()) {
                    return Err(RegistryError::NotFound {
                        registry: self.slot.clone(),
                        key: id.to_string(),
                    });
                }
                self.selected = Some(id.to_string());
                Ok(())
            }
        }
    }

    /// Pinned provider id, if any.
    pub fn selected(&self) -> Option<&str> {
        self.selected.as_deref()
    }

    /// Id of the active provider: the pinned one if it is still registered,
    /// otherwise the highest-order registered provider.
    pub fn active_id(&self) -> Option<&str> {
        if let Some(id) = &self.selected {
            if let Some(entry) = self.providers.get_entry(id) {
                return Some(entry.id.as_str());
            }
        }
        self.providers.iter().last().map(|(key, _)| key.as_str())
    }

    /// Active provider value and id.
    pub fn active_provider(&self) -> Option<(&str, &T)> {
        let id = self.active_id()?.to_string();
        self.providers
            .get_entry(&id)
            .map(|entry| (entry.id.as_str(), &entry.value))
    }

    /// Registered provider value by id.
    pub fn get(&self, id: &str) -> Option<&T> {
        self.providers.get(&id.to_string())
    }

    /// All providers in ascending order (lowest first; the last one is the
    /// automatic winner).
    pub fn providers(&self) -> impl Iterator<Item = (&str, &Entry<String, T>)> + '_ {
        self.providers
            .iter()
            .map(|(key, entry)| (key.as_str(), entry))
    }

    /// Number of registered providers.
    pub fn len(&self) -> usize {
        self.providers.len()
    }

    /// True when no provider is registered.
    pub fn is_empty(&self) -> bool {
        self.providers.is_empty()
    }

    /// Monotonic version of the provider registry.
    pub fn version(&self) -> u64 {
        self.providers.version()
    }

    /// Conflicts recorded while registering providers.
    pub fn conflicts(&self) -> &[ConflictRecord] {
        self.providers.conflicts()
    }

    /// Remove every provider owned by `owner` (scope cleanup).
    pub fn remove_owner(&mut self, owner: &Owner) -> usize {
        let removed = self.providers.remove_owner(owner);
        if removed > 0 {
            if let Some(id) = &self.selected {
                if !self.providers.contains(id) {
                    self.selected = None;
                }
            }
        }
        removed
    }
}
