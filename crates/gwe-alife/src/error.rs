//! Errors of the ALife data readers and the offline simulation.

use thiserror::Error;

/// Error returned by a data reader or the ALife simulation setup.
#[derive(Debug, Error)]
pub enum AlifeError {
    /// Error from the asset layer (`gwe-assets`).
    #[error(transparent)]
    Asset(#[from] gwe_assets::AssetError),

    /// Error from the X-Ray format readers (`gwe-assets-xray`).
    #[error(transparent)]
    Xray(#[from] gwe_assets_xray::XrayError),

    /// The input ended before the structure was complete.
    #[error("unexpected end of data while reading {context}: need {needed} bytes, have {available}")]
    Truncated {
        /// What was being read.
        context: &'static str,
        /// Bytes required.
        needed: usize,
        /// Bytes available.
        available: usize,
    },

    /// The data is structurally wrong or inconsistent.
    #[error("invalid {context}: {reason}")]
    Invalid {
        /// What was being read.
        context: &'static str,
        /// Human readable reason.
        reason: String,
    },

    /// A required chunk is missing in a container file.
    #[error("missing chunk {chunk} in {context}")]
    MissingChunk {
        /// What was being read.
        context: &'static str,
        /// Chunk id that was not found.
        chunk: u32,
    },

    /// I/O error reading a game file.
    #[error("i/o error on '{path}': {source}")]
    Io {
        /// File path.
        path: String,
        /// Underlying error.
        #[source]
        source: std::io::Error,
    },
}

impl AlifeError {
    /// Build an invalid-data error.
    pub(crate) fn invalid(context: &'static str, reason: impl Into<String>) -> Self {
        Self::Invalid {
            context,
            reason: reason.into(),
        }
    }

    /// Build a truncated-data error.
    pub(crate) fn truncated(context: &'static str, needed: usize, available: usize) -> Self {
        Self::Truncated {
            context,
            needed,
            available,
        }
    }
}

/// Result alias of the crate.
pub type AlifeResult<T> = Result<T, AlifeError>;
