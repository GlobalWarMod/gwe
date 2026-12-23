//! Errors of the `level.ai` graph reader.

use thiserror::Error;

/// Everything that can go wrong while reading a `level.ai` graph.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum NavError {
    /// The input is shorter than the `hdrNODES8` header.
    #[error("level.ai is truncated: header needs {needed} bytes, got {got}")]
    TooShort { needed: usize, got: usize },
    /// The header version is not one of the node layouts we know.
    #[error("unsupported level.ai version {0} (supported: 8..=13)")]
    UnsupportedVersion(u32),
    /// The header declares no vertices.
    #[error("level.ai declares zero vertices")]
    EmptyGraph,
    /// The header declares an absurd vertex count (corrupt file).
    #[error("level.ai declares too many vertices: {0}")]
    TooManyNodes(u32),
    /// The vertex array does not fit into the input.
    #[error("level.ai is truncated: {expected} bytes of nodes expected, {available} available")]
    TruncatedNodes { expected: usize, available: usize },
    /// A header field is unusable (cell size, AABB, ...).
    #[error("invalid level.ai header: {0}")]
    InvalidHeader(&'static str),
}
