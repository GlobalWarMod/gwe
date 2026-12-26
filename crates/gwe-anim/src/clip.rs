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
//!
//! The motion definition (`CMotionDef`) is matched to its motion chunk by the
//! `motion` reference (`MotionDef::motion == MotionChunk::index`) and the
//! names of both are checked; a definition is never chosen by its position in
//! the definition array. The definition metadata is preserved on the clip as
//! explicit fields (plan 57/A4): [`AnimationClip::layer`] (partition the
//! motion was authored for), [`AnimationClip::end_mode`] (loop or hold the
//! last key, `esmStopAtEnd` independent of `esmFX`),
//! [`AnimationClip::speed`] (the authored speed multiplier) and
//! [`AnimationClip::events`] (motion-mark intervals in seconds of clip time).

use glam::{Quat, Vec3};
use gwe_assets_xray::ogf::OgfFile;
use gwe_assets_xray::omf::OmfFile;
use gwe_assets_xray::skeleton::{
    MotionChunk, MotionDef, MotionMark, MotionSet, SmParams, SmPart, ESM_FX, ESM_STOP_AT_END,
    FL_RKEY_ABSENT, FL_TKEY_PRESENT,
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

/// End-of-clip time rule of an [`AnimationClip`] (explicit metadata, plan
/// 57/A4).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ClipEndMode {
    /// Cycle: the clip time wraps at the duration and the last key
    /// interpolates back into the first one.
    Loop,
    /// One-shot: the clip time holds the last key (`esmStopAtEnd`, an effect
    /// motion `esmFX`, or a motion whose last key is its end).
    HoldLastKey,
}

impl ClipEndMode {
    /// `true` when the clip holds its last key instead of looping.
    pub const fn holds_last_key(self) -> bool {
        matches!(self, ClipEndMode::HoldLastKey)
    }
}

/// Body partition a motion was authored for (`CMotionDef::bone_or_part`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClipLayer {
    /// Whole-body motion (not bound to a partition).
    WholeBody,
    /// Motion of one body partition (`S_SMPARAMS` part index and name; the
    /// name is empty when the parts were not known at decode time).
    Part {
        /// Index in `S_SMPARAMS::parts`.
        index: u16,
        /// Lower-case partition name (`legs`, `torso`, `head`, ...).
        name: String,
    },
}

impl ClipLayer {
    /// Partition index (`None` for whole-body motions).
    pub fn part_index(&self) -> Option<u16> {
        match self {
            ClipLayer::WholeBody => None,
            ClipLayer::Part { index, .. } => Some(*index),
        }
    }

    /// Partition name (`None` for whole-body motions or when the parts were
    /// not available at decode time).
    pub fn part_name(&self) -> Option<&str> {
        match self {
            ClipLayer::WholeBody => None,
            ClipLayer::Part { name, .. } if name.is_empty() => None,
            ClipLayer::Part { name, .. } => Some(name.as_str()),
        }
    }

    /// `true` for a whole-body motion.
    pub fn is_whole_body(&self) -> bool {
        matches!(self, ClipLayer::WholeBody)
    }
}

/// One motion mark preserved as event ranges (seconds of clip time).
#[derive(Debug, Clone, PartialEq)]
pub struct ClipEventRange {
    /// Mark name as stored in the file (`Left foot`, `Right foot`, ...).
    pub name: String,
    /// Intervals `(start, end)` in seconds of the authored clip timeline.
    pub intervals: Vec<(f32, f32)>,
}

impl From<&MotionMark> for ClipEventRange {
    fn from(mark: &MotionMark) -> Self {
        Self {
            name: mark.name.clone(),
            intervals: mark.intervals.clone(),
        }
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
    /// Authoring speed multiplier from `MotionDef::speed` (`1.0` when the
    /// definition is unknown or the value is not a positive finite number).
    /// The sampler scales the clip time by this factor once, so two motions
    /// with the same keys but different speeds play at different paces at the
    /// same local time; ownership of the factor stays here and callers must
    /// not apply it a second time (plan 57/A4, L1 `v_ref`).
    pub speed: f32,
    /// End-of-clip rule derived from the flags (`esmStopAtEnd` or `esmFX`
    /// hold the last key, everything else loops).
    pub end_mode: ClipEndMode,
    /// Partition the motion was authored for.
    pub layer: ClipLayer,
    /// Motion marks (event ranges) from the definition.
    pub events: Vec<ClipEventRange>,
    /// Non-fatal diagnostics collected while decoding and resolving the
    /// motion definition against the motion chunk (name conflicts, missing
    /// definition for the `motion` reference).
    pub diagnostics: Vec<String>,
    /// Per-bone tracks in skeleton bone order; `None` = the bone keeps its
    /// bind pose (not driven by this motion).
    pub tracks: Vec<Option<BoneTrack>>,
}

impl AnimationClip {
    /// Build a clip from explicit per-bone tracks (procedural animation and
    /// tests). `key_len` is the frame count; `duration` follows from it.
    /// The clip loops at [`ClipEndMode::Loop`] and has speed `1.0`.
    pub fn from_tracks(name: impl Into<String>, key_len: u32, tracks: Vec<Option<BoneTrack>>) -> Self {
        Self {
            name: name.into().to_ascii_lowercase(),
            duration: key_len as f32 / SAMPLE_FPS,
            key_len,
            flags: 0,
            is_fx: false,
            speed: 1.0,
            end_mode: ClipEndMode::Loop,
            layer: ClipLayer::WholeBody,
            events: Vec::new(),
            diagnostics: Vec::new(),
            tracks,
        }
    }

    /// Replace the clip's event ranges (builder form, procedural clips/tests).
    pub fn with_events(mut self, events: Vec<ClipEventRange>) -> Self {
        self.events = events;
        self
    }

    /// Replace the clip's end-of-clip rule (builder form).
    pub fn with_end_mode(mut self, end_mode: ClipEndMode) -> Self {
        self.end_mode = end_mode;
        self
    }

    /// Replace the clip's authored speed multiplier (builder form; non-finite
    /// or non-positive values fall back to `1.0`).
    pub fn with_speed(mut self, speed: f32) -> Self {
        self.speed = sanitize_speed(speed);
        self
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
    /// `motion` reference, used for the flags, layer, speed and event marks
    /// and as a name fallback.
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
        Self::from_motion_chunk_inner(chunk, def, None, skeleton, Vec::new())
    }

    /// Decode one motion chunk with the full `S_SMPARAMS` of the resource:
    /// the definition is resolved by its `motion` reference (never by array
    /// position), its name is checked and conflicts are recorded in
    /// [`Self::diagnostics`]; the partition name of the layer is taken from
    /// `params.parts`.
    pub fn from_motion_chunk_with_params(
        chunk: &MotionChunk,
        params: Option<&SmParams>,
        skeleton: &Skeleton,
    ) -> Result<Self, AnimError> {
        let mut diagnostics = Vec::new();
        let def = params
            .map(|p| p.motion_defs.as_slice())
            .and_then(|defs| resolve_motion_def(chunk, defs, &mut diagnostics));
        let parts = params.map(|p| p.parts.as_slice());
        Self::from_motion_chunk_inner(chunk, def, parts, skeleton, diagnostics)
    }

    fn from_motion_chunk_inner(
        chunk: &MotionChunk,
        def: Option<&MotionDef>,
        parts: Option<&[SmPart]>,
        skeleton: &Skeleton,
        diagnostics: Vec<String>,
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
        let is_fx = flags & ESM_FX != 0;
        let end_mode = if is_fx || flags & ESM_STOP_AT_END != 0 {
            ClipEndMode::HoldLastKey
        } else {
            ClipEndMode::Loop
        };
        let speed = def.map_or(1.0, |d| sanitize_speed(d.speed));
        let layer = match (def, parts) {
            (Some(d), Some(parts)) => {
                let idx = d.bone_or_part as usize;
                match parts.get(idx) {
                    Some(part) => ClipLayer::Part {
                        index: d.bone_or_part,
                        name: part.name.to_ascii_lowercase(),
                    },
                    None => ClipLayer::WholeBody,
                }
            }
            (Some(d), None) if d.bone_or_part != u16::MAX => ClipLayer::Part {
                index: d.bone_or_part,
                name: String::new(),
            },
            _ => ClipLayer::WholeBody,
        };
        let events: Vec<ClipEventRange> = def
            .map(|d| d.marks.iter().map(ClipEventRange::from).collect())
            .unwrap_or_default();
        Ok(AnimationClip {
            name,
            duration: chunk.key_len as f32 / SAMPLE_FPS,
            key_len: chunk.key_len,
            flags,
            is_fx,
            speed,
            end_mode,
            layer,
            events,
            diagnostics,
            tracks,
        })
    }

    /// Decode every usable motion of a motion set (`OGF_S_MOTIONS`).
    ///
    /// Definitions are resolved by their `motion` reference
    /// ([`resolve_motion_def`]); matching names are verified and conflicts
    /// recorded on the decoded clip ([`Self::diagnostics`]).
    ///
    /// Motions whose key walk failed are skipped; `Err(NoClips)` when none
    /// could be built. `defs` are the `S_SMPARAMS` motion definitions,
    /// optional.
    pub fn from_motion_set(
        set: &MotionSet,
        skeleton: &Skeleton,
        defs: Option<&[MotionDef]>,
    ) -> Result<Vec<AnimationClip>, AnimError> {
        let mut out = Vec::with_capacity(set.motions.len());
        for m in &set.motions {
            let mut diagnostics = Vec::new();
            let def = defs.and_then(|d| resolve_motion_def(m, d, &mut diagnostics));
            if let Ok(clip) =
                AnimationClip::from_motion_chunk_inner(m, def, None, skeleton, diagnostics)
            {
                out.push(clip);
            }
        }
        if out.is_empty() {
            return Err(AnimError::NoClips);
        }
        Ok(out)
    }

    /// [`Self::from_motion_set`] with the full `S_SMPARAMS`: definitions are
    /// resolved by their `motion` reference and the layer names come from the
    /// partitions.
    pub fn from_motion_set_with_params(
        set: &MotionSet,
        skeleton: &Skeleton,
        params: Option<&SmParams>,
    ) -> Result<Vec<AnimationClip>, AnimError> {
        let defs = params.map(|p| p.motion_defs.as_slice());
        let parts = params.map(|p| p.parts.as_slice());
        let mut out = Vec::with_capacity(set.motions.len());
        for m in &set.motions {
            let mut diagnostics = Vec::new();
            let def = defs.and_then(|d| resolve_motion_def(m, d, &mut diagnostics));
            if let Ok(clip) =
                AnimationClip::from_motion_chunk_inner(m, def, parts, skeleton, diagnostics)
            {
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
        Self::from_motion_set_with_params(set, skeleton, omf.smparams.as_ref())
    }

    /// Decode the motions embedded in an animated OGF (`OGF_S_MOTIONS`).
    pub fn from_ogf_motions(ogf: &OgfFile, skeleton: &Skeleton) -> Result<Vec<AnimationClip>, AnimError> {
        let set = ogf.motions.as_ref().ok_or(AnimError::NoMotions)?;
        Self::from_motion_set_with_params(set, skeleton, ogf.smparams.as_ref())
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

    /// `true` when every driven track stores a single constant key, i.e. the
    /// clip is a static pose even if its header declares several frames
    /// (`norm_damage_0` in `stalker_animation.omf`: 11 frames, constant
    /// tracks). Such a clip is valid data, not a damaged record.
    pub fn is_static_pose(&self) -> bool {
        let mut any = false;
        for t in self.tracks.iter().flatten() {
            any = true;
            if t.rotations.len() > 1 || t.translations.len() > 1 || t.translation_animated {
                return false;
            }
        }
        any
    }

    /// `true` when the clip holds its last key instead of looping
    /// ([`ClipEndMode::HoldLastKey`]).
    pub fn holds_last_key(&self) -> bool {
        self.end_mode.holds_last_key()
    }

    /// Default time wrap of the clip: `HoldLastKey` clips clamp, cycles loop.
    pub fn wrap(&self) -> TimeWrap {
        if self.holds_last_key() {
            TimeWrap::Clamp
        } else {
            TimeWrap::Loop
        }
    }
}

/// Default speed multiplier: non-finite or non-positive authored speeds fall
/// back to `1.0`.
fn sanitize_speed(speed: f32) -> f32 {
    if speed.is_finite() && speed > 0.0 {
        speed
    } else {
        1.0
    }
}

/// Resolve the motion definition of `chunk` by the `motion` reference
/// (`MotionDef::motion == MotionChunk::index`) and verify the names.
///
/// A definition is never chosen by its position in the array. Conflicts are
/// reported through `diagnostics`:
///
/// * no definition references the chunk -> `None` and a diagnostic;
/// * one definition references it with a different name -> the definition is
///   still used (the reference is explicit) and the mismatch is recorded;
/// * several definitions reference the chunk -> the one whose name matches is
///   used, ambiguity is recorded; with no matching name the first one wins
///   and the conflict is recorded.
pub fn resolve_motion_def<'a>(
    chunk: &MotionChunk,
    defs: &'a [MotionDef],
    diagnostics: &mut Vec<String>,
) -> Option<&'a MotionDef> {
    let refs: Vec<&MotionDef> = defs
        .iter()
        .filter(|d| d.motion as u32 == chunk.index)
        .collect();
    match refs.len() {
        0 => {
            if !defs.is_empty() {
                diagnostics.push(format!(
                    "motion '{}' (index {}) has no motion definition referencing it",
                    chunk.name, chunk.index
                ));
            }
            None
        }
        1 => {
            let d = refs[0];
            if !chunk.name.is_empty()
                && !d.name.is_empty()
                && !d.name.eq_ignore_ascii_case(&chunk.name)
            {
                diagnostics.push(format!(
                    "motion '{}' (index {}) conflicts with definition '{}' (motion {})",
                    chunk.name, chunk.index, d.name, d.motion
                ));
            }
            Some(d)
        }
        n => {
            if let Some(d) = refs
                .iter()
                .copied()
                .find(|d| d.name.eq_ignore_ascii_case(&chunk.name))
            {
                if refs
                    .iter()
                    .any(|o| !o.name.eq_ignore_ascii_case(&chunk.name))
                {
                    diagnostics.push(format!(
                        "motion '{}' (index {}) is referenced by {n} definitions; using the name match",
                        chunk.name, chunk.index
                    ));
                }
                Some(d)
            } else {
                diagnostics.push(format!(
                    "motion '{}' (index {}) is referenced by {n} definitions with conflicting names; using '{}'",
                    chunk.name, chunk.index, refs[0].name
                ));
                Some(refs[0])
            }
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
