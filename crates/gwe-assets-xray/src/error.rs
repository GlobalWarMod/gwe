//! Errors of the X-Ray / GlobalWar format readers.

use gwe_assets::AssetError;
use thiserror::Error;

/// Error returned by a format reader.
#[derive(Debug, Error)]
pub enum XrayError {
    #[error("unexpected end of data while reading {context}: need {needed} bytes, have {available}")]
    Truncated {
        context: &'static str,
        needed: usize,
        available: usize,
    },

    #[error("invalid data ({context}): {reason}")]
    Invalid { context: &'static str, reason: String },

    #[error("compressed chunk 0x{id:X} in {context} is not supported")]
    CompressedChunk { context: &'static str, id: u32 },

    #[error(transparent)]
    Asset(#[from] AssetError),

    #[error("i/o error: {0}")]
    Io(#[from] std::io::Error),
}

impl XrayError {
    pub(crate) fn invalid(context: &'static str, reason: impl Into<String>) -> Self {
        Self::Invalid {
            context,
            reason: reason.into(),
        }
    }

    pub(crate) fn truncated(context: &'static str, needed: usize, available: usize) -> Self {
        Self::Truncated {
            context,
            needed,
            available,
        }
    }

    pub(crate) fn compressed(context: &'static str) -> Self {
        Self::CompressedChunk { context, id: 0 }
    }
}

pub type XrayResult<T> = Result<T, XrayError>;
