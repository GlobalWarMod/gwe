//! Skeleton motion helpers shared by OGF (`OGF_S_SMPARAMS` / `OGF_S_MOTIONS`
//! chunks) and standalone OMF motion files.
//!
//! Mirrors `xrCore/Animation/SkeletonMotions.cpp`:
//!
//! * `OGF_S_SMPARAMS`: version, part list (part -> bones with motion slots),
//!   motion definitions (name, flags, bone/part, motion id, speed/power/
//!   accrue/falloff, optional motion marks).
//! * `OGF_S_MOTIONS`: a chunk stream — chunk 0 holds `u32` motion count,
//!   chunks `1..=count` hold per-motion data: name, key length, then per-bone
//!   key channels (rotation `CKeyQR`/`CKeyQT8`/`CKeyQT16` + translation).

use crate::chunk::{read_chunks_bounded, Cursor};
use crate::error::{XrayError, XrayResult};

/// Motion flag: effect (non-looping) motion (`esmFX`).
pub const ESM_FX: u32 = 1 << 0;
/// Motion flag: hold the last key instead of looping (`esmStopAtEnd`).
pub const ESM_STOP_AT_END: u32 = 1 << 1;
/// Motion flag: do not mix with other motions (`esmNoMix`).
pub const ESM_NO_MIX: u32 = 1 << 2;
/// Motion flag: synchronise by partition (`esmSyncPart`).
pub const ESM_SYNC_PART: u32 = 1 << 3;
/// Motion flag: the motion carries footstep marks (`esmUseFootSteps`).
pub const ESM_USE_FOOTSTEPS: u32 = 1 << 4;
/// Motion flag: the motion moves the actor root (`esmRootMover`).
pub const ESM_ROOT_MOVER: u32 = 1 << 5;
/// Motion flag: idle motion (`esmIdle`).
pub const ESM_IDLE: u32 = 1 << 6;
/// Motion flag: the motion uses the weapon bone (`esmUseWeaponBone`).
pub const ESM_USE_WEAPON_BONE: u32 = 1 << 7;
/// `flTKeyPresent`: translation keys are present.
pub const FL_TKEY_PRESENT: u8 = 1 << 0;
/// `flRKeyAbsent`: rotation is a single constant key.
pub const FL_RKEY_ABSENT: u8 = 1 << 1;
/// `flTKey16IsBit`: translation keys are 16-bit (`CKeyQT16`).
pub const FL_TKEY_16_IS_BIT: u8 = 1 << 2;
/// Largest motion slot index accepted from `S_SMPARAMS` (plus one for the
/// count). Slot maps are dense `slot_count`-entry arrays, so a corrupt slot
/// number (`0xffff_ffff`) must be rejected before it sizes any allocation.
/// Real rigs stay far below this; tools keep headroom without trusting files.
pub const MAX_MOTION_SLOTS: usize = 4096;
const MAX_CHANNELS: usize = 1_048_576;
const MAX_MOTION_BYTES: usize = 256 * 1024 * 1024;
const MAX_MOTION_FRAMES: u32 = 1_048_576;
const MAX_NAME_BYTES: usize = 4096;

fn motion_name(cur: &mut Cursor<'_>) -> XrayResult<String> {
    if !cur.rest().iter().take(MAX_NAME_BYTES + 1).any(|&b| b == 0) {
        return Err(XrayError::invalid("motion name", "missing NUL within 4096 bytes"));
    }
    Ok(cur.string_z()?.to_ascii_lowercase())
}

/// A bone reference inside a partition of `S_SMPARAMS`.
#[derive(Debug, Clone, Default)]
pub struct SmBone {
    pub name: String,
    /// Motion slot index (`m_idx` in `S_SMPARAMS`, maps to a model bone).
    pub slot: u32,
}

/// One partition of `S_SMPARAMS` (`MAX_PARTS` = 4 in the engine).
#[derive(Debug, Clone, Default)]
pub struct SmPart {
    pub name: String,
    pub bones: Vec<SmBone>,
}

/// Motion marks of a motion definition (`motion_marks::Load`).
#[derive(Debug, Clone, Default)]
pub struct MotionMark {
    pub name: String,
    pub intervals: Vec<(f32, f32)>,
}

/// One motion definition (`CMotionDef`).
#[derive(Debug, Clone, Default)]
pub struct MotionDef {
    pub name: String,
    pub flags: u32,
    pub bone_or_part: u16,
    pub motion: u16,
    pub speed: f32,
    pub power: f32,
    pub accrue: f32,
    pub falloff: f32,
    pub marks: Vec<MotionMark>,
}

impl MotionDef {
    /// `true` for effect motions (`esmFX`).
    pub fn is_fx(&self) -> bool {
        self.flags & ESM_FX != 0
    }

    /// `true` when the motion holds its last key (`esmStopAtEnd`),
    /// independent of [`Self::is_fx`].
    pub fn is_stop_at_end(&self) -> bool {
        self.flags & ESM_STOP_AT_END != 0
    }

    /// `true` when the definition is authored as a body partition
    /// (`bone_or_part` is an index below `parts.len()`).
    pub fn is_part(&self, part_count: usize) -> bool {
        (self.bone_or_part as usize) < part_count
    }
}

/// Parsed `OGF_S_SMPARAMS` chunk / OMF params.
#[derive(Debug, Clone, Default)]
pub struct SmParams {
    pub version: u16,
    pub parts: Vec<SmPart>,
    pub motion_defs: Vec<MotionDef>,
    /// Number of motion slots (`max slot + 1` over all bones), i.e. the bone
    /// count of the model this motion set belongs to.
    pub slot_count: usize,
}

impl SmParams {
    /// Name of the partition a `bone_or_part` field refers to (`None` for a
    /// whole-body reference: a bone id or `0xffff`).
    pub fn part_name(&self, bone_or_part: u16) -> Option<&str> {
        self.parts
            .get(bone_or_part as usize)
            .map(|p| p.name.as_str())
    }

    /// Definition whose `motion` reference points at motion chunk `index`
    /// (the `CMotionDef::motion` chunk id), `None` when no definition
    /// references that chunk.
    pub fn def_for_motion(&self, index: u32) -> Option<&MotionDef> {
        self.motion_defs
            .iter()
            .find(|d| d.motion as u32 == index)
    }
}

/// Parse the `S_SMPARAMS` chunk payload.
///
/// Limits are checked before each allocation: slot indices must stay below
/// [`MAX_MOTION_SLOTS`], a slot repeated with a different bone name is an
/// error, and every counted list must fit in the remaining payload bytes.
pub fn parse_smparams(data: &[u8]) -> XrayResult<SmParams> {
    let mut cur = Cursor::new(data);
    if data.len() > 16 * 1024 * 1024 {
        return Err(XrayError::invalid("smparams", "metadata exceeds 16 MiB"));
    }
    let version = cur.u16()?;
    if version == 0 || version > 4 {
        return Err(XrayError::invalid(
            "smparams",
            format!("unsupported S_SMPARAMS version {version}"),
        ));
    }
    let part_count = cur.u16()?;
    if part_count as usize > 64 {
        return Err(XrayError::invalid("smparams", format!("part_count {part_count} is too large")));
    }
    // Each part needs at least an empty name (NUL) and a u16 bone count.
    let min_parts = part_count as usize * 3;
    if cur.remaining() < min_parts {
        return Err(XrayError::truncated("smparams parts", min_parts, cur.remaining()));
    }
    let mut parts = Vec::with_capacity(part_count as usize);
    let mut slot_owners: Vec<(u32, String)> = Vec::new();
    let mut max_slot: Option<u32> = None;
    for _ in 0..part_count {
        let name = motion_name(&mut cur)?;
        let bone_count = cur.u16()?;
        // Each bone entry needs at least an empty name (NUL) and a u32 slot.
        let min_bones = bone_count as usize * 5;
        if cur.remaining() < min_bones {
            return Err(XrayError::truncated("smparams bones", min_bones, cur.remaining()));
        }
        if bone_count as usize > MAX_MOTION_SLOTS {
            return Err(XrayError::invalid("smparams", format!("part {name}: too many bones {bone_count}")));
        }
        let mut bones = Vec::with_capacity(bone_count as usize);
        for _ in 0..bone_count {
            let bname = motion_name(&mut cur)?;
            let slot = cur.u32()?;
            if slot as usize >= MAX_MOTION_SLOTS {
                return Err(XrayError::invalid(
                    "smparams",
                    format!(
                        "motion slot {slot} of bone '{bname}' exceeds the limit {MAX_MOTION_SLOTS}"
                    ),
                ));
            }
            match slot_owners.iter().find(|(s, _)| *s == slot) {
                Some((_, owner)) if *owner != bname => {
                    return Err(XrayError::invalid(
                        "smparams",
                        format!("motion slot {slot} is assigned to both '{owner}' and '{bname}'"),
                    ));
                }
                Some(_) => {}
                None => slot_owners.push((slot, bname.clone())),
            }
            max_slot = Some(max_slot.map_or(slot, |m| m.max(slot)));
            bones.push(SmBone { name: bname, slot });
        }
        parts.push(SmPart { name, bones });
    }

    let motion_count = cur.u16()?;
    // A motion definition stores name (NUL min 1) + flags/bone/motion (8) +
    // four floats (16), plus the u32 mark count from version 4 on.
    let per_def = if version >= 4 { 29usize } else { 25 };
    let min_defs = motion_count as usize * per_def;
    if cur.remaining() < min_defs {
        return Err(XrayError::truncated("smparams motion defs", min_defs, cur.remaining()));
    }
    let mut motion_defs = Vec::with_capacity(motion_count as usize);
    for _ in 0..motion_count {
        let name = motion_name(&mut cur)?;
        let flags = cur.u32()?;
        let bone_or_part = cur.u16()?;
        let motion = cur.u16()?;
        let speed = cur.f32()?;
        let power = cur.f32()?;
        let accrue = cur.f32()?;
        let falloff = cur.f32()?;
        let mut marks = Vec::new();
        if version >= 4 {
            let cnt = cur.u32()?;
            if cnt > 4096 {
                return Err(XrayError::invalid("smparams", format!("mark count {cnt} is too large")));
            }
            for _ in 0..cnt {
                // `motion_marks::Load` reads the name with `r_string`: a text
                // line terminated by `\r\n` (older files: NUL).
                let mname = cur.string_line()?;
                let icnt = cur.u32()?;
                if icnt > 1_000_000 {
                    return Err(XrayError::invalid("smparams", format!("mark interval count {icnt} is too large")));
                }
                let need = icnt as usize * 8;
                if cur.remaining() < need {
                    return Err(XrayError::truncated("smparams mark intervals", need, cur.remaining()));
                }
                let mut intervals = Vec::with_capacity(icnt as usize);
                for _ in 0..icnt {
                    let a = cur.f32()?;
                    let b = cur.f32()?;
                    intervals.push((a, b));
                }
                marks.push(MotionMark { name: mname, intervals });
            }
        }
        motion_defs.push(MotionDef {
            name,
            flags,
            bone_or_part,
            motion,
            speed,
            power,
            accrue,
            falloff,
            marks,
        });
    }

    Ok(SmParams {
        version,
        parts,
        motion_defs,
        slot_count: max_slot.map_or(0, |m| m as usize + 1),
    })
}
/// One per-bone key channel of a motion.
///
/// Mirrors `CMotion` (`SkeletonMotions.hpp`): rotation keys are `CKeyQR`
/// (`s16 x, y, z, w`, quantised by `KEY_Quant` = 32767), translation keys are
/// either `CKeyQT8` (`s8 x, y, z`) or `CKeyQT16` (`s16 x, y, z`) and are
/// decoded as `key * _sizeT + _initT` (`QT8_2T` / `QT16_2T` in
/// `AnimationKeyCalculate.h`).
#[derive(Debug, Clone, Default)]
pub struct MotionChannel {
    pub slot: usize,
    pub flags: u8,
    /// Number of rotation keys actually stored.
    pub rotation_keys: u32,
    /// Number of translation keys actually stored.
    pub translation_keys: u32,
    /// First rotation key (quantized quaternion, `CKeyQR`), if any.
    pub first_rotation: Option<[i16; 4]>,
    /// Translation size / init (`_sizeT`, `_initT`) when translation keys exist.
    pub size_t: Option<[f32; 3]>,
    pub init_t: [f32; 3],
    pub translation_is_16bit: bool,
    /// All stored rotation keys (`CKeyQR`: `[x, y, z, w]`): exactly one key
    /// when `FL_RKEY_ABSENT` is set (constant rotation), `key_len` keys
    /// otherwise.
    pub rotation_raw: Vec<[i16; 4]>,
    /// All stored translation keys, sign-extended to `[x, y, z]` (`CKeyQT8`
    /// or `CKeyQT16`); empty when the channel has no translation keys.
    pub translation_raw: Vec<[i16; 3]>,
}

impl MotionChannel {
    /// Rotation key `frame` as an un-normalised quaternion `[x, y, z, w]` in
    /// X-Ray space (`raw / KEY_Quant`), the way `QR2Quat` decodes it. A
    /// constant (`FL_RKEY_ABSENT`) channel repeats its single key.
    pub fn rotation_key(&self, frame: usize) -> Option<[f32; 4]> {
        let key = key_at(&self.rotation_raw, frame)?;
        const QUANT_I: f32 = 1.0 / 32767.0;
        Some([
            f32::from(key[0]) * QUANT_I,
            f32::from(key[1]) * QUANT_I,
            f32::from(key[2]) * QUANT_I,
            f32::from(key[3]) * QUANT_I,
        ])
    }

    /// Translation key `frame` in model units: `key * size_t + init_t`
    /// (`QT8_2T` / `QT16_2T`); the constant `init_t` when the channel stores
    /// no translation keys (or no `size_t`).
    pub fn translation_key(&self, frame: usize) -> [f32; 3] {
        let (Some(key), Some(size)) = (key_at(&self.translation_raw, frame), self.size_t) else {
            return self.init_t;
        };
        [
            f32::from(key[0]) * size[0] + self.init_t[0],
            f32::from(key[1]) * size[1] + self.init_t[1],
            f32::from(key[2]) * size[2] + self.init_t[2],
        ]
    }
}

/// Key `frame` of a channel key array: a single key is repeated, otherwise
/// the array wraps around (the engine's `frame %= count`).
fn key_at<T: Copy>(keys: &[T], frame: usize) -> Option<T> {
    if keys.is_empty() {
        None
    } else if keys.len() == 1 {
        Some(keys[0])
    } else {
        Some(keys[frame % keys.len()])
    }
}

#[derive(Debug, Clone, Default)]
pub struct MotionChunk {
    /// Motion name (lower-cased by the engine on load).
    pub name: String,
    /// Motion definition index (chunk id - 1).
    pub index: u32,
    /// Key length (`dwLen`): number of frames (30 FPS sampling).
    pub key_len: u32,
    /// Duration in seconds (`key_len / 30.0`).
    pub duration_sec: f32,
    /// Number of per-slot channels the motion declares (the slot count the
    /// key walk used; `0` when the keys were not walked).
    pub channel_slots: usize,
    /// Per-slot channels; empty when keys could not be walked (unknown bone count).
    pub channels: Vec<MotionChannel>,
    /// Error walking the key stream, if any (metadata is still valid).
    pub walk_error: Option<String>,
}

/// Parsed `OGF_S_MOTIONS` chunk / OMF motion list.
#[derive(Debug, Clone, Default)]
pub struct MotionSet {
    /// `u32` from chunk 0.
    pub count: u32,
    pub motions: Vec<MotionChunk>,
    /// Total number of keys (frames) over all motions.
    pub total_keys: u64,
    /// Total number of per-bone channels walked.
    pub total_channels: usize,
}

impl MotionSet {
    /// Count of motion chunks that are FX (`esmFX`), when definitions are known.
    pub fn fx_count(&self, defs: &[MotionDef]) -> usize {
        defs.iter().filter(|d| d.is_fx()).count()
    }
}

/// Parse an `OGF_S_MOTIONS` chunk payload.
///
/// `slots` is the number of key channels stored per motion (the bone count of
/// the model, from `S_SMPARAMS`). When `None` only the motion names and key
/// lengths are read and key walking is skipped.
pub fn parse_motions(data: &[u8], slots: Option<usize>) -> XrayResult<MotionSet> {
    if let Some(slots) = slots {
        if slots > MAX_MOTION_SLOTS {
            return Err(XrayError::invalid(
                "smotions",
                format!("slot count {slots} exceeds the limit {MAX_MOTION_SLOTS}"),
            ));
        }
    }
    if data.len() > MAX_MOTION_BYTES {
        return Err(XrayError::invalid("smotions", "motion stream exceeds 256 MiB"));
    }
    let chunks = read_chunks_bounded(data, 65_536)?;
    let mut key_budget = MAX_MOTION_BYTES;
    let mut name_budget = 8 * 1024 * 1024usize;
    if chunks.is_empty() {
        return Err(XrayError::invalid("smotions", "no chunks in OGF_S_MOTIONS"));
    }
    let mut set = MotionSet::default();

    // Chunk 0: motion count.
    if let Some(c0) = chunks.iter().find(|c| c.id == 0) {
        if c0.compressed {
            return Err(XrayError::compressed("smotions"));
        }
        let payload = &data[c0.offset..c0.end()];
        if payload.len() >= 4 {
            set.count = u32::from_le_bytes(payload[..4].try_into().unwrap());
        }
    } else {
        // Fallback: count chunks with id >= 1.
        set.count = chunks.iter().filter(|c| c.id >= 1).count() as u32;
    }

    let mut motion_chunks: Vec<_> = chunks.iter().filter(|c| c.id >= 1).copied().collect();
    motion_chunks.sort_by_key(|c| c.id);

    for ch in motion_chunks {
        let mut mc = MotionChunk {
            index: ch.id - 1,
            ..Default::default()
        };
        if ch.compressed {
            mc.walk_error = Some("compressed motion chunk is not supported".to_owned());
            set.motions.push(mc);
            continue;
        }
        let payload = &data[ch.offset..ch.end()];
        let mut cur = Cursor::new(payload);
        match motion_name(&mut cur) {
            Ok(name) => {
                name_budget = name_budget.checked_sub(name.len()).ok_or_else(|| {
                    XrayError::invalid("smotions", "motion names exceed 8 MiB")
                })?;
                mc.name = name;
            }
            Err(e) => {
                mc.walk_error = Some(format!("motion name: {e}"));
                set.motions.push(mc);
                continue;
            }
        }
        match cur.u32() {
            Ok(len) => {
                mc.key_len = len;
                mc.duration_sec = len as f32 / 30.0;
                set.total_keys = set.total_keys.saturating_add(len as u64);
            }
            Err(e) => {
                mc.walk_error = Some(format!("key length: {e}"));
                set.motions.push(mc);
                continue;
            }
        }
        if let Some(slots) = slots {
            mc.channel_slots = slots;
            if mc.key_len > MAX_MOTION_FRAMES {
                mc.walk_error = Some(format!("{}: frame count {} exceeds limit", mc.name, mc.key_len));
                set.motions.push(mc);
                continue;
            }
            // Never reserve all declared slots for a short clip. Only retain
            // complete channels and charge the decoded key widths (QT8 expands).
            let mut channels = Vec::new();
            for slot in 0..slots {
                let offset = ch.offset + cur.position();
                if set.total_channels + channels.len() == MAX_CHANNELS {
                    return Err(XrayError::invalid("smotions", format!("{}: channel budget exceeded at {offset}", mc.name)));
                }
                match read_channel(&mut cur, slot, mc.key_len, &mut key_budget) {
                    Ok(ch) => channels.push(ch),
                    Err(e) => {
                        mc.walk_error = Some(format!("{}: slot {slot} of {slots} at byte {offset}: {e}", mc.name));
                        break;
                    }
                }
            }
            set.total_channels += channels.len();
            mc.channels = channels;
        }
        set.motions.push(mc);
    }

    Ok(set)
}

/// Decode one `CKeyQR` (`s16 x, y, z, w`) from 8 bytes.
fn read_key_qr(b: &[u8]) -> [i16; 4] {
    [
        i16::from_le_bytes([b[0], b[1]]),
        i16::from_le_bytes([b[2], b[3]]),
        i16::from_le_bytes([b[4], b[5]]),
        i16::from_le_bytes([b[6], b[7]]),
    ]
}

/// Checked `count * width` byte length of a key array.
fn key_bytes(count: usize, width: usize, what: &str) -> XrayResult<usize> {
    count.checked_mul(width).ok_or_else(|| {
        XrayError::invalid(
            "smotions",
            format!("{what} length overflows: {count} keys x {width} bytes"),
        )
    })
}

fn read_channel(
    cur: &mut Cursor<'_>,
    slot: usize,
    key_len: u32,
    budget: &mut usize,
) -> XrayResult<MotionChannel> {
    let flags = cur.u8()?;
    let rotations = if flags & FL_RKEY_ABSENT != 0 { 1 } else { key_len };
    let translations = if flags & FL_TKEY_PRESENT != 0 { key_len } else { 0 };
    let bytes = rotations as usize * 8 + translations as usize * 6;
    let remaining = budget.checked_sub(bytes)
        .ok_or_else(|| XrayError::invalid("smotions", "decoded key budget exceeded"))?;
    let mut ch = MotionChannel {
        slot,
        flags,
        ..Default::default()
    };
    let frames = key_len as usize;
    if flags & FL_RKEY_ABSENT != 0 {
        // One constant rotation key, stored without a crc.
        let b = cur.read_bytes(8)?;
        let key = read_key_qr(b);
        ch.first_rotation = Some(key);
        ch.rotation_raw.push(key);
        // Single key is always present (count 1).
        ch.rotation_keys = 1;
    } else {
        let _crc = cur.u32()?;
        let n = key_bytes(frames, 8, "rotation keys")?;
        let b = cur.read_bytes(n)?;
        ch.rotation_keys = key_len;
        ch.first_rotation = (b.len() >= 8).then(|| read_key_qr(&b[..8]));
        ch.rotation_raw = b.chunks_exact(8).map(read_key_qr).collect();
    }
    if flags & FL_TKEY_PRESENT != 0 {
        let _crc = cur.u32()?;
        let is16 = flags & FL_TKEY_16_IS_BIT != 0;
        if is16 {
            // `CKeyQT16`: 3 x s16 per key.
            let n = key_bytes(frames, 6, "translation keys (16-bit)")?;
            let b = cur.read_bytes(n)?;
            ch.translation_raw = b
                .chunks_exact(6)
                .map(|c| {
                    [
                        i16::from_le_bytes([c[0], c[1]]),
                        i16::from_le_bytes([c[2], c[3]]),
                        i16::from_le_bytes([c[4], c[5]]),
                    ]
                })
                .collect();
        } else {
            // `CKeyQT8`: 3 x s8 per key, sign extended.
            let n = key_bytes(frames, 3, "translation keys (8-bit)")?;
            let b = cur.read_bytes(n)?;
            ch.translation_raw = b
                .chunks_exact(3)
                .map(|c| [i16::from(c[0] as i8), i16::from(c[1] as i8), i16::from(c[2] as i8)])
                .collect();
        }
        ch.translation_keys = key_len;
        ch.translation_is_16bit = is16;
        ch.size_t = Some(cur.vec3()?);
        ch.init_t = cur.vec3()?;
    } else {
        ch.init_t = cur.vec3()?;
    }
    *budget = remaining;
    Ok(ch)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn z(s: &str) -> Vec<u8> {
        let mut v = s.as_bytes().to_vec();
        v.push(0);
        v
    }

    /// `S_SMPARAMS` version 4 part with `bones`, no motion defs.
    fn smparams_manual(bones: &[(&str, u32)]) -> Vec<u8> {
        let mut p = Vec::new();
        p.extend_from_slice(&4u16.to_le_bytes());
        p.extend_from_slice(&1u16.to_le_bytes());
        p.extend_from_slice(&z("default"));
        p.extend_from_slice(&(bones.len() as u16).to_le_bytes());
        for (name, slot) in bones {
            p.extend_from_slice(&z(name));
            p.extend_from_slice(&slot.to_le_bytes());
        }
        p.extend_from_slice(&0u16.to_le_bytes());
        p
    }

    #[test]
    fn huge_slot_is_rejected_before_allocation() {
        // A single bone on an 18-byte payload: a dense `slot_count = 2^32`
        // allocation would abort long before this error.
        let data = smparams_manual(&[("root", u32::MAX)]);
        assert!(data.len() < 64, "payload stays tiny: {}", data.len());
        let err = parse_smparams(&data).expect_err("slot must be rejected");
        let msg = err.to_string();
        assert!(msg.contains("exceeds the limit"), "{msg}");
    }

    #[test]
    fn sparse_slots_within_limit_parse_and_size_the_map() {
        let data = smparams_manual(&[("root", 0), ("leaf", 100)]);
        let sp = parse_smparams(&data).expect("valid sparse smparams");
        assert_eq!(sp.slot_count, 101);
        assert_eq!(sp.parts[0].bones.len(), 2);
        // Slot 4095 is the last accepted index (count 4096).
        let edge = smparams_manual(&[("root", (MAX_MOTION_SLOTS - 1) as u32)]);
        let sp = parse_smparams(&edge).expect("limit-1 slot");
        assert_eq!(sp.slot_count, MAX_MOTION_SLOTS);
    }

    #[test]
    fn duplicate_slot_with_different_names_is_rejected() {
        let data = smparams_manual(&[("root", 1), ("other", 1)]);
        let err = parse_smparams(&data).expect_err("duplicate slot");
        assert!(err.to_string().contains("assigned to both"), "{err}");
        // The same name repeated for a slot is harmless.
        let ok = parse_smparams(&smparams_manual(&[("root", 1), ("root", 1)])).unwrap();
        assert_eq!(ok.slot_count, 2);
    }

    #[test]
    fn counted_lists_must_fit_the_payload() {
        // Declares 1000 bones but carries none.
        let mut p = Vec::new();
        p.extend_from_slice(&4u16.to_le_bytes());
        p.extend_from_slice(&1u16.to_le_bytes());
        p.extend_from_slice(&z("default"));
        p.extend_from_slice(&1000u16.to_le_bytes());
        let err = parse_smparams(&p).expect_err("short bone list");
        assert!(matches!(err, XrayError::Truncated { .. }), "{err:?}");

        // Declares 500 motion defs with no payload behind them.
        let mut p = smparams_manual(&[("root", 0)]);
        p.truncate(p.len() - 2); // drop the u16 motion count
        p.extend_from_slice(&500u16.to_le_bytes());
        let err = parse_smparams(&p).expect_err("short motion def list");
        assert!(matches!(err, XrayError::Truncated { .. }), "{err:?}");
    }

    #[test]
    fn parse_motions_rejects_excessive_slot_counts() {
        let err = parse_motions(&[], Some(MAX_MOTION_SLOTS + 1)).expect_err("slot limit");
        assert!(err.to_string().contains("exceeds the limit"), "{err}");
    }

    #[test]
    fn truncated_motion_keeps_metadata_and_walk_error() {
        // One motion, key_len 2, slot count 3, but only one channel stored.
        let mut motion = Vec::new();
        motion.extend_from_slice(&z("walk"));
        motion.extend_from_slice(&2u32.to_le_bytes());
        // Channel 0: constant rotation (flags 0x2 + 8-byte key) + init_t.
        motion.push(0x2);
        motion.extend_from_slice(&[0u8; 8]);
        motion.extend_from_slice(&[0u8; 12]);
        let mut stream = Vec::new();
        // Chunk 0: id 0, size 4, payload = one motion.
        stream.extend_from_slice(&0u32.to_le_bytes());
        stream.extend_from_slice(&4u32.to_le_bytes());
        stream.extend_from_slice(&1u32.to_le_bytes());
        // Chunk 1: id 1, size, payload = the truncated motion.
        stream.extend_from_slice(&1u32.to_le_bytes());
        stream.extend_from_slice(&(motion.len() as u32).to_le_bytes());
        stream.extend_from_slice(&motion);
        let set = parse_motions(&stream, Some(3)).expect("set parses leniently");
        let m = &set.motions[0];
        assert_eq!(m.name, "walk");
        assert_eq!(m.key_len, 2);
        assert_eq!(m.channel_slots, 3);
        assert_eq!(m.channels.len(), 1, "partial channels stay for diagnostics");
        let err = m.walk_error.as_ref().expect("walk error recorded");
        assert!(err.contains("slot 1 of 3"), "{err}");
    }

    #[test]
    fn short_clips_do_not_reserve_slot_arrays_and_later_motion_survives() {
        let mut stream = Vec::new();
        for id in 1u32..=4097 {
            let mut clip = z("short");
            clip.extend(1u32.to_le_bytes());
            if id == 4097 {
                clip.push(FL_RKEY_ABSENT);
                clip.extend([0u8; 20]);
            }
            stream.extend(id.to_le_bytes());
            stream.extend((clip.len() as u32).to_le_bytes());
            stream.extend(clip);
        }
        let set = parse_motions(&stream, Some(MAX_MOTION_SLOTS)).unwrap();
        assert!(set.motions[..4096].iter().all(|m| m.channels.capacity() == 0));
        assert!(set.motions[0].walk_error.as_ref().unwrap().contains("at byte"));
        let set = parse_motions(&stream, Some(1)).unwrap();
        assert!(set.motions.last().unwrap().walk_error.is_none());
        assert_eq!(set.total_channels, 1);
    }
}
