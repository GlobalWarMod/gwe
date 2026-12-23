//! Errors reported by scripting backends.

use std::fmt;

/// Result alias used across the scripting contract.
pub type ScriptResult<T> = Result<T, ScriptError>;

/// Everything that can go wrong at the host/script boundary.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ScriptError {
    /// Source text could not be compiled.
    Compile {
        /// Chunk/module name the source was compiled under.
        chunk: String,
        /// Compiler message.
        message: String,
    },
    /// An error raised while executing script code.
    Runtime {
        /// Error message (as reported by the VM).
        message: String,
        /// VM stack traceback, when the backend provides one.
        traceback: Option<String>,
    },
    /// Host binding failure: bad argument type, unknown field/method, ...
    Native(String),
    /// A module, function or event handler was not found.
    NotFound(String),
    /// An instruction or wall-clock budget was exhausted.
    BudgetExceeded(String),
    /// The VM is shut down, shutting down, or its thread died.
    Closed(String),
}

impl ScriptError {
    /// Shorthand for [`ScriptError::Native`].
    pub fn native(message: impl Into<String>) -> Self {
        Self::Native(message.into())
    }

    /// Shorthand for [`ScriptError::NotFound`].
    pub fn not_found(what: impl Into<String>) -> Self {
        Self::NotFound(what.into())
    }

    /// Shorthand for [`ScriptError::Closed`].
    pub fn closed(message: impl Into<String>) -> Self {
        Self::Closed(message.into())
    }

    /// `true` for [`ScriptError::BudgetExceeded`].
    pub fn is_budget_exceeded(&self) -> bool {
        matches!(self, Self::BudgetExceeded(_))
    }
}

impl fmt::Display for ScriptError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Compile { chunk, message } => {
                write!(f, "compile error in `{chunk}`: {message}")
            }
            Self::Runtime {
                message,
                traceback,
            } => match traceback {
                Some(tb) if !tb.is_empty() && !message.contains(tb.as_str()) => {
                    write!(f, "runtime error: {message}\n{tb}")
                }
                _ => write!(f, "runtime error: {message}"),
            },
            Self::Native(message) => write!(f, "native binding error: {message}"),
            Self::NotFound(what) => write!(f, "not found: {what}"),
            Self::BudgetExceeded(what) => write!(f, "script budget exceeded: {what}"),
            Self::Closed(message) => write!(f, "script VM closed: {message}"),
        }
    }
}

impl std::error::Error for ScriptError {}
