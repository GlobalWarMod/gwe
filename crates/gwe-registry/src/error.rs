//! Errors of the extension-point primitives (`gwe-registry`, plan 45 API-0).
//!
//! Separate error types per mechanism keep the matching in callers explicit:
//! registries ([`RegistryError`]), data patches ([`PatchError`]), the event bus
//! ([`EventError`]), hook points ([`HookError`]) and the hub ([`HubError`]).
//! Every error is plain data, `Clone` and `Display`; none of the mechanisms
//! panics on malformed input or on a callback panic.

use std::fmt;

use crate::ids::Owner;
use crate::patch::PatchError;

/// Errors returned by [`crate::Registry`], [`crate::ListRegistry`] and
/// [`crate::ProviderSlot`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RegistryError {
    /// The key is already registered by another owner and the registry's
    /// conflict policy is `Deny`.
    Duplicate {
        /// Registry name.
        registry: String,
        /// Duplicated key.
        key: String,
        /// Owner of the existing entry.
        existing: Owner,
        /// Owner of the rejected registration.
        incoming: Owner,
    },
    /// The key is not present in the registry.
    NotFound {
        /// Registry name.
        registry: String,
        /// Requested key.
        key: String,
    },
    /// An owner tried to remove or replace an entry that belongs to someone
    /// else (only `Builtin`/`Base` owners may touch foreign entries).
    NotOwner {
        /// Registry name.
        registry: String,
        /// Entry key.
        key: String,
        /// Current owner of the entry.
        owner: Owner,
        /// Owner that attempted the operation.
        actor: Owner,
    },
    /// A patch operation failed; the entry was left untouched (rollback).
    Patch {
        /// Registry name.
        registry: String,
        /// Entry key.
        key: String,
        /// Underlying patch error.
        source: PatchError,
    },
}

impl fmt::Display for RegistryError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            RegistryError::Duplicate {
                registry,
                key,
                existing,
                incoming,
            } => write!(
                f,
                "registry '{registry}': key '{key}' is already owned by {} (rejected owner: {})",
                existing.label(),
                incoming.label()
            ),
            RegistryError::NotFound { registry, key } => {
                write!(f, "registry '{registry}': key '{key}' not found")
            }
            RegistryError::NotOwner {
                registry,
                key,
                owner,
                actor,
            } => write!(
                f,
                "registry '{registry}': key '{key}' belongs to {}, not to {}",
                owner.label(),
                actor.label()
            ),
            RegistryError::Patch {
                registry,
                key,
                source,
            } => write!(f, "registry '{registry}': patch of '{key}' failed: {source}"),
        }
    }
}

impl std::error::Error for RegistryError {}

/// Errors returned by [`crate::RegistryHub`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HubError {
    /// A registry of the same Rust type is already registered in the hub.
    AlreadyRegistered {
        /// Name of the existing registry.
        existing: String,
        /// Name of the rejected registry.
        incoming: String,
    },
    /// The registry name is empty.
    EmptyName,
}

impl fmt::Display for HubError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            HubError::AlreadyRegistered { existing, incoming } => write!(
                f,
                "registry hub: '{incoming}' conflicts with already registered '{existing}'"
            ),
            HubError::EmptyName => write!(f, "registry hub: registry name must not be empty"),
        }
    }
}

impl std::error::Error for HubError {}

/// Errors returned by the event bus.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EventError {
    /// The event name is empty, too long or contains a forbidden character.
    InvalidName(String),
    /// The event has not been declared with [`crate::EventBus::declare`].
    NotDeclared(String),
    /// The event was declared before with a different schema.
    AlreadyDeclared {
        /// Event name.
        name: String,
        /// Human-readable description of the schema difference.
        detail: String,
    },
    /// The declared event type name is not known.
    InvalidType(String),
    /// `emit` received a different number of arguments than the schema declares.
    ArgCount {
        /// Event name.
        name: String,
        /// Number of arguments declared by the schema.
        expected: usize,
        /// Number of arguments passed to `emit`.
        found: usize,
    },
    /// An argument does not match the declared schema type.
    ArgType {
        /// Event name.
        name: String,
        /// Zero-based argument index.
        index: usize,
        /// Expected schema type.
        expected: &'static str,
        /// Type of the passed value.
        found: &'static str,
    },
    /// Nested emits exceeded the recursion limit (8 levels).
    RecursionLimit {
        /// Configured limit.
        limit: usize,
    },
    /// A typed subscription was attempted with an event payload type that does
    /// not match the one it was declared for (currently unused; kept for
    /// forward compatibility of the error surface).
    TypeMismatch(String),
}

impl fmt::Display for EventError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            EventError::InvalidName(name) => write!(f, "invalid event name '{name}'"),
            EventError::NotDeclared(name) => write!(f, "event '{name}' is not declared"),
            EventError::AlreadyDeclared { name, detail } => {
                write!(f, "event '{name}' is already declared differently: {detail}")
            }
            EventError::InvalidType(ty) => write!(f, "unknown event argument type '{ty}'"),
            EventError::ArgCount {
                name,
                expected,
                found,
            } => write!(
                f,
                "event '{name}': expected {expected} argument(s), got {found}"
            ),
            EventError::ArgType {
                name,
                index,
                expected,
                found,
            } => write!(
                f,
                "event '{name}': argument #{index} must be {expected}, got {found}"
            ),
            EventError::RecursionLimit { limit } => {
                write!(f, "event recursion limit reached ({limit})")
            }
            EventError::TypeMismatch(detail) => write!(f, "event type mismatch: {detail}"),
        }
    }
}

impl std::error::Error for EventError {}

/// Errors returned by [`crate::HookRegistry`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HookError {
    /// Hook point name is empty or too long.
    InvalidPoint(String),
    /// The callback kind does not match the supplied hook function.
    KindMismatch {
        /// Kind declared by the function value.
        function: &'static str,
        /// Kind passed to `register`.
        requested: &'static str,
    },
}

impl fmt::Display for HookError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            HookError::InvalidPoint(point) => write!(f, "invalid hook point name '{point}'"),
            HookError::KindMismatch { function, requested } => write!(
                f,
                "hook callback is {function} but was registered as {requested}"
            ),
        }
    }
}

impl std::error::Error for HookError {}
