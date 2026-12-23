//! Errors of the skeletal animation pipeline.

use thiserror::Error;

/// Errors produced while building a [`crate::Skeleton`] or an
/// [`crate::AnimationClip`] from X-Ray assets.
#[derive(Debug, Error)]
pub enum AnimError {
    /// The visual has no `OGF_S_BONE_NAMES` chunk.
    #[error("visual has no bones (OGF_S_BONE_NAMES)")]
    NoBones,
    /// A motion chunk was parsed without key channels (the key walk failed).
    #[error("motion '{name}' has no key channels: {detail}")]
    NoChannels {
        /// Motion name as stored in the file.
        name: String,
        /// Walk diagnostic from `gwe-assets-xray`.
        detail: String,
    },
    /// A motion chunk declares zero frames.
    #[error("motion '{name}' has key_len 0")]
    EmptyClip {
        /// Motion name as stored in the file.
        name: String,
    },
    /// The motion set holds no motion that could be converted to a clip.
    #[error("the motion set contains no usable motion")]
    NoClips,
    /// The file has no `OGF_S_MOTIONS` chunk.
    #[error("no OGF_S_MOTIONS chunk in the file")]
    NoMotions,
}
