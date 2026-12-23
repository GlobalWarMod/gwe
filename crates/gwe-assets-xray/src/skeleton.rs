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

use crate::chunk::{read_chunks_lenient, Cursor};
use crate::error::{XrayError, XrayResult};

/// Motion flag: effect (non-looping) motion (`esmFX`).
pub const ESM_FX: u32 = 1 << 0;
/// `flTKeyPresent`: translation keys are present.
pub const FL_TKEY_PRESENT: u8 = 1 << 0;
/// `flRKeyAbsent`: rotation is a single constant key.
pub const FL_RKEY_ABSENT: u8 = 1 << 1;
/// `flTKey16IsBit`: translation keys are 16-bit (`CKeyQT16`).
pub const FL_TKEY_16_IS_BIT: u8 = 1 << 2;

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
    pub fn is_fx(&self) -> bool {
        self.flags & ESM_FX != 0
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

/// Parse the `S_SMPARAMS` chunk payload.
pub fn parse_smparams(data: &[u8]) -> XrayResult<SmParams> {
    let mut cur = Cursor::new(data);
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
    let mut parts = Vec::with_capacity(part_count as usize);
    let mut max_slot: Option<u32> = None;
    for _ in 0..part_count {
        let name = cur.string_z()?.to_ascii_lowercase();
        let bone_count = cur.u16()?;
        let mut bones = Vec::with_capacity(bone_count as usize);
        for _ in 0..bone_count {
            let bname = cur.string_z()?.to_ascii_lowercase();
            let slot = cur.u32()?;
            max_slot = Some(max_slot.map_or(slot, |m| m.max(slot)));
            bones.push(SmBone { name: bname, slot });
        }
        parts.push(SmPart { name, bones });
    }

    let motion_count = cur.u16()?;
    let mut motion_defs = Vec::with_capacity(motion_count as usize);
    for _ in 0..motion_count {
        let name = cur.string_z()?.to_ascii_lowercase();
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
        slot_count: max_slot.map(|m| m as usize + 1).unwrap_or(0),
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
    let (chunks, _tail_err) = read_chunks_lenient(data);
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
        match cur.string_z() {
            Ok(name) => mc.name = name.to_ascii_lowercase(),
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
                set.total_keys += len as u64;
            }
            Err(e) => {
                mc.walk_error = Some(format!("key length: {e}"));
                set.motions.push(mc);
                continue;
            }
        }
        if let Some(slots) = slots {
            let mut channels = Vec::with_capacity(slots);
            for slot in 0..slots {
                match read_channel(&mut cur, slot, mc.key_len) {
                    Ok(ch) => channels.push(ch),
                    Err(e) => {
                        mc.walk_error = Some(format!("slot {slot}: {e}"));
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

fn read_channel(cur: &mut Cursor<'_>, slot: usize, key_len: u32) -> XrayResult<MotionChannel> {
    let flags = cur.u8()?;
    let mut ch = MotionChannel {
        slot,
        flags,
        ..Default::default()
    };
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
        let n = key_len as usize * 8;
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
            let b = cur.read_bytes(key_len as usize * 6)?;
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
            let b = cur.read_bytes(key_len as usize * 3)?;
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
    Ok(ch)
}
