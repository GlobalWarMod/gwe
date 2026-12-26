//! Animation clips decoded from X-Ray motions (`OGF_S_MOTIONS` chunks and
//! `.omf` files).
//!
//! One [`AnimationClip`] is one motion (`CMotion` chain over all bones). Its
//! [`BoneTrack`]s hold per-bone rotation and translation keys decoded the way
//! the engine does in `AnimationKeyCalculate.h`:
//!
//! * rotation keys are `CKeyQR` (`s16 x, y, z, w`), scaled by `1 / 32767`;
//! * translation keys are `CKeyQT8` / `CKeyQT16`, decoded as
//!   `key * _sizeT + _initT`; without translation keys the constant `_initT`
//!   is used (`Dequantize`);
//! * a bone the motion drives keeps no bind pose: the key is the complete
//!   local transform (`CKinematicsAnimated::LL_BoneMatrixBuild`).

use glam::{Quat, Vec3};
use gwe_assets_xray::ogf::OgfFile;
use gwe_assets_xray::omf::OmfFile;
use gwe_assets_xray::skeleton::{
    MotionChunk, MotionDef, MotionSet, FL_RKEY_ABSENT, FL_TKEY_PRESENT,
};

use crate::error::AnimError;
use crate::pose::TimeWrap;
use crate::skeleton::Skeleton;
use crate::SAMPLE_FPS;

/// Convert one `CKeyQR` (`[x, y, z, w]`, quantised by 32767) into a `glam`
/// rotation.
///
/// `Fmatrix::mk_xform(q, t)` (`utils/xrMiscMath/matrix.cpp`) stores the
/// standard quaternion rotation matrix `R(q)` as an X-Ray `Fmatrix`, whose
/// basis vectors sit in the **rows** and which transforms vectors as `v * M`.
/// The equivalent column-vector matrix is its transpose `R(q)^T = R(conj q)`,
/// so the `glam` quaternion is the conjugate of the stored key.
///
/// Degenerate (zero length) keys become the identity rotation.
pub fn quat_from_key(key: [f32; 4]) -> Quat {
    let q = Quat::from_xyzw(-key[0], -key[1], -key[2], key[3]);
    let len_sq = q.length_squared();
    if len_sq > 1e-12 {
        q * (1.0 / len_sq.sqrt())
    } else {
        Quat::IDENTITY
    }
}

/// Per-bone keys of an [`AnimationClip`].
#[derive(Debug, Clone)]
pub struct BoneTrack {
    /// Rotation keys in `glam` space: one key for a constant rotation, or
    /// `key_len` keys indexed by frame.
    pub rotations: Vec<Quat>,
    /// Translation keys in model units: one key for a constant translation,
    /// or `key_len` keys indexed by frame.
    pub translations: Vec<Vec3>,
    /// The track stores animated translation keys (the engine's
    /// `flTKeyPresent`); when `false` the translation is the constant rest
    /// offset (`_initT`).
    pub translation_animated: bool,
}

impl BoneTrack {
    /// A track with one constant key.
    pub fn constant(rotation: Quat, translation: Vec3) -> Self {
        Self {
            rotations: vec![rotation],
            translations: vec![translation],
            translation_animated: false,
        }
    }

    /// A track with explicit keys (one key = constant, `key_len` keys =
    /// animated).
    pub fn new(rotations: Vec<Quat>, translations: Vec<Vec3>) -> Self {
        let translation_animated = translations.len() > 1;
        Self {
            rotations,
            translations,
            translation_animated,
        }
    }

    /// Rotation key at `frame` (wraps, a single key repeats).
    pub fn rotation_at(&self, frame: usize) -> Quat {
        key_at(&self.rotations, frame).copied().unwrap_or(Quat::IDENTITY)
    }

    /// Translation key at `frame` (wraps, a single key repeats).
    pub fn translation_at(&self, frame: usize) -> Vec3 {
        key_at(&self.translations, frame).copied().unwrap_or(Vec3::ZERO)
    }
}

/// Key `frame` of a key array: a single key repeats, an empty array yields
/// `None`.
#[inline]
fn key_at<T>(keys: &[T], frame: usize) -> Option<&T> {
    if keys.is_empty() {
        None
    } else if keys.len() == 1 {
        keys.first()
    } else {
        keys.get(frame % keys.len())
    }
}

/// One X-Ray skeleton motion decoded into per-bone keys.
#[derive(Debug, Clone)]
pub struct AnimationClip {
    /// Motion name (`CMotionDef::name` / chunk name, lower case).
    pub name: String,
    /// Length in seconds: `key_len / 30` (`CMotion::GetLength`).
    pub duration: f32,
    /// Frame count (`CMotion::_count`, `dwLen` of the motion chunk).
    pub key_len: u32,
    /// `CMotionDef::flags` (`esmFX`, `esmStopAtEnd`, ...); 0 when unknown.
    pub flags: u32,
    /// `true` for effect motions (`esmFX`): they do not loop.
    pub is_fx: bool,
    /// Per-bone tracks in skeleton bone order; `None` = the bone keeps its
    /// bind pose (not driven by this motion).
    pub tracks: Vec<Option<BoneTrack>>,
}

impl AnimationClip {
    /// Build a clip from explicit per-bone tracks (procedural animation and
    /// tests). `key_len` is the frame count; `duration` follows from it.
    pub fn from_tracks(name: impl Into<String>, key_len: u32, tracks: Vec<Option<BoneTrack>>) -> Self {
        Self {
            name: name.into().to_ascii_lowercase(),
            duration: key_len as f32 / SAMPLE_FPS,
            key_len,
            flags: 0,
            is_fx: false,
            tracks,
        }
    }

    /// Decode one motion chunk (`OGF_S_MOTIONS` sub-chunk / `.omf` motion)
    /// into a clip for `skeleton`.
    ///
    /// The motion channels are stored per motion **slot**; slot → bone comes
    /// from `skeleton.slot_to_bone()` (the `S_SMPARAMS` map), so the
    /// skeleton must have been built with/updated from the matching
    /// `S_SMPARAMS` ([`Skeleton::apply_smparams`]). Channels of unmapped slots
    /// are dropped.
    pub fn from_motion_chunk(chunk: &MotionChunk, skeleton: &Skeleton) -> Result<Self, AnimError> {
        Self::from_motion_chunk_with_def(chunk, None, skeleton)
    }

    /// [`Self::from_motion_chunk`] with the motion definition of the same
    /// index (`S_SMPARAMS` motion defs), used for the flags and as a name
    /// fallback.
    ///
    /// A motion that was only partially read (`MotionChunk::walk_error`), a
    /// chunk that stores fewer slot channels than its `S_SMPARAMS` slot count
    /// or a channel whose key count disagrees with the motion header is
    /// rejected with [`AnimError::IncompleteMotion`] instead of yielding a
    /// usable-looking clip. A motion that drives no bone of the skeleton is
    /// rejected with [`AnimError::UnmappedMotion`].
    pub fn from_motion_chunk_with_def(
        chunk: &MotionChunk,
        def: Option<&MotionDef>,
        skeleton: &Skeleton,
    ) -> Result<Self, AnimError> {
        let name = if chunk.name.is_empty() {
            def.map(|d| d.name.clone()).unwrap_or_default()
        } else {
            chunk.name.clone()
        };
        if let Some(detail) = &chunk.walk_error {
            return Err(AnimError::IncompleteMotion {
                name,
                detail: detail.clone(),
            });
        }
        if chunk.channels.is_empty() {
            return Err(AnimError::NoChannels {
                name,
                detail: "no channels walked".to_owned(),
            });
        }
        if chunk.key_len == 0 {
            return Err(AnimError::EmptyClip { name });
        }
        let key_frames = chunk.key_len as usize;
        if chunk.channel_slots > 0 && chunk.channels.len() < chunk.channel_slots {
            return Err(AnimError::IncompleteMotion {
                name,
                detail: format!(
                    "{} of {} slot channels stored",
                    chunk.channels.len(),
                    chunk.channel_slots
                ),
            });
        }
        let mut tracks: Vec<Option<BoneTrack>> = vec![None; skeleton.bone_count()];
        let mut driven = 0usize;
        for ch in &chunk.channels {
            // Channel shape must match the motion header before decoding.
            let rotation_keys = if ch.flags & FL_RKEY_ABSENT != 0 {
                1
            } else {
                key_frames
            };
            if ch.rotation_raw.len() != rotation_keys {
                return Err(AnimError::IncompleteMotion {
                    name,
                    detail: format!(
                        "slot {}: {} rotation keys stored, header expects {rotation_keys}",
                        ch.slot,
                        ch.rotation_raw.len()
                    ),
                });
            }
            if ch.flags & FL_TKEY_PRESENT != 0 {
                if ch.size_t.is_none() || ch.translation_raw.len() != key_frames {
                    return Err(AnimError::IncompleteMotion {
                        name,
                        detail: format!(
                            "slot {}: {} translation keys stored, header expects {key_frames}",
                            ch.slot,
                            ch.translation_raw.len()
                        ),
                    });
                }
            } else if !ch.translation_raw.is_empty() {
                return Err(AnimError::IncompleteMotion {
                    name,
                    detail: format!(
                        "slot {}: {} translation keys without the present flag",
                        ch.slot,
                        ch.translation_raw.len()
                    ),
                });
            }
            let Some(bone) = skeleton.bone_for_slot(ch.slot) else {
                continue;
            };
            if bone >= tracks.len() {
                continue;
            }
            // Rotation: a single stored key when `FL_RKEY_ABSENT`, otherwise
            // one per frame.
            let rotations: Vec<Quat> = ch
                .rotation_raw
                .iter()
                .map(|k| {
                    const QUANT_I: f32 = 1.0 / 32767.0;
                    quat_from_key([
                        f32::from(k[0]) * QUANT_I,
                        f32::from(k[1]) * QUANT_I,
                        f32::from(k[2]) * QUANT_I,
                        f32::from(k[3]) * QUANT_I,
                    ])
                })
                .collect();
            // Translation: animated keys (`_sizeT * key + _initT`) or the
            // constant `_initT`.
            let translation_animated = !ch.translation_raw.is_empty() && ch.size_t.is_some();
            let translations: Vec<Vec3> = if translation_animated {
                (0..ch.translation_raw.len())
                    .map(|f| Vec3::from_array(ch.translation_key(f)))
                    .collect()
            } else {
                vec![Vec3::from_array(ch.init_t)]
            };
            tracks[bone] = Some(BoneTrack {
                rotations,
                translations,
                translation_animated,
            });
            driven += 1;
        }
        if driven == 0 {
            return Err(AnimError::UnmappedMotion { name });
        }
        let flags = def.map(|d| d.flags).unwrap_or(0);
        Ok(AnimationClip {
            name,
            duration: chunk.key_len as f32 / SAMPLE_FPS,
            key_len: chunk.key_len,
            flags,
            is_fx: flags & gwe_assets_xray::skeleton::ESM_FX != 0,
            tracks,
        })
    }

    /// Decode every usable motion of a motion set (`OGF_S_MOTIONS`).
    ///
    /// Motions whose key walk failed are skipped; `Err(NoClips)` when none
    /// could be built. `defs` are the `S_SMPARAMS` motion definitions (indexed
    /// by `MotionChunk::index`), optional.
    pub fn from_motion_set(
        set: &MotionSet,
        skeleton: &Skeleton,
        defs: Option<&[MotionDef]>,
    ) -> Result<Vec<AnimationClip>, AnimError> {
        let mut out = Vec::with_capacity(set.motions.len());
        for m in &set.motions {
            let def = defs.and_then(|d| d.get(m.index as usize));
            if let Ok(clip) = AnimationClip::from_motion_chunk_with_def(m, def, skeleton) {
                out.push(clip);
            }
        }
        if out.is_empty() {
            return Err(AnimError::NoClips);
        }
        Ok(out)
    }

    /// Decode all motions of an `.omf` file for `skeleton`.
    pub fn from_omf(omf: &OmfFile, skeleton: &Skeleton) -> Result<Vec<AnimationClip>, AnimError> {
        let set = omf.motions.as_ref().ok_or(AnimError::NoMotions)?;
        let defs = omf.smparams.as_ref().map(|s| s.motion_defs.as_slice());
        Self::from_motion_set(set, skeleton, defs)
    }

    /// Decode the motions embedded in an animated OGF (`OGF_S_MOTIONS`).
    pub fn from_ogf_motions(ogf: &OgfFile, skeleton: &Skeleton) -> Result<Vec<AnimationClip>, AnimError> {
        let set = ogf.motions.as_ref().ok_or(AnimError::NoMotions)?;
        let defs = ogf.smparams.as_ref().map(|s| s.motion_defs.as_slice());
        Self::from_motion_set(set, skeleton, defs)
    }

    /// Track of bone `bone` (`None` when the motion does not drive it).
    pub fn track(&self, bone: usize) -> Option<&BoneTrack> {
        self.tracks.get(bone).and_then(|t| t.as_ref())
    }

    /// Number of driven bones.
    pub fn track_count(&self) -> usize {
        self.tracks.iter().filter(|t| t.is_some()).count()
    }

    /// Total number of stored keys over all tracks (rotations + translations).
    pub fn key_count(&self) -> usize {
        self.tracks
            .iter()
            .flatten()
            .map(|t| t.rotations.len() + t.translations.len())
            .sum()
    }

    /// Number of tracks with animated translation keys.
    pub fn animated_translation_tracks(&self) -> usize {
        self.tracks
            .iter()
            .flatten()
            .filter(|t| t.translation_animated)
            .count()
    }

    /// Default time wrap of the clip: effect motions (`esmFX`) hold their last
    /// key, cycles loop.
    pub fn wrap(&self) -> TimeWrap {
        if self.is_fx {
            TimeWrap::Clamp
        } else {
            TimeWrap::Loop
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quat_from_key_conjugates_and_normalises() {
        // `(x, y, z, w) = (0, 0, 0.7071, 0.7071)` -> +90 deg about Z in
        // X-Ray, -90 deg in glam.
        let q = quat_from_key([0.0, 0.0, std::f32::consts::FRAC_1_SQRT_2, std::f32::consts::FRAC_1_SQRT_2]);
        let rotated = q * Vec3::X;
        assert!((rotated - Vec3::NEG_Y).length() < 1e-5, "x -> {rotated:?}");
        assert!((q.length() - 1.0).abs() < 1e-6);
        // Zero key falls back to identity.
        assert_eq!(quat_from_key([0.0; 4]), Quat::IDENTITY);
    }
}
