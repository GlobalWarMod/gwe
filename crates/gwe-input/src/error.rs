//! Input errors of [`gwe-input`](crate).
//!
//! Every fallible entry point (binding parsing, LTX deserialization, file IO)
//! reports [`InputError`]; nothing in this crate panics on malformed data.

use std::fmt;

/// Error returned by binding parsing, LTX deserialization and file IO.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InputError {
    /// Syntax error in a binding string or an LTX line.
    Parse(String),
    /// `ActionId` name is not known (`--bind`, LTX, UI).
    UnknownAction(String),
    /// Binding text (key / mouse button / wheel) could not be parsed.
    UnknownBinding(String),
    /// Context name is not `gameplay` or `menu`.
    UnknownContext(String),
    /// `--bind` style `[context.]action=binding` specification is malformed.
    BadBindSpec(String),
    /// File system error while loading/saving `controls.ltx`.
    Io(String),
}

impl fmt::Display for InputError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            InputError::Parse(msg) => write!(f, "parse error: {msg}"),
            InputError::UnknownAction(name) => write!(f, "unknown action '{name}'"),
            InputError::UnknownBinding(name) => write!(f, "unknown key or button '{name}'"),
            InputError::UnknownContext(name) => write!(f, "unknown binding context '{name}'"),
            InputError::BadBindSpec(spec) => write!(f, "bad bind specification '{spec}'"),
            InputError::Io(msg) => write!(f, "io error: {msg}"),
        }
    }
}

impl std::error::Error for InputError {}
