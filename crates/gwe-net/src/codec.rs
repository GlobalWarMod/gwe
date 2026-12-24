//! Binary codec primitives for the network contract: LEB128 varints, zigzag signed ints, fixed
//! little-endian scalars, length-prefixed bytes/strings and game-value quantization (positions,
//! angles, axes, unit ranges).
//!
//! # Wire format
//!
//! | value | encoding | bytes |
//! |---|---|---|
//! | `u8` / `bool` | raw byte / `0` or `1` | 1 |
//! | `u16` | little-endian | 2 |
//! | `f32` / `f64` | IEEE-754 little-endian | 4 / 8 |
//! | `u32` | LEB128 varint | 1–5 |
//! | `u64` / `Tick` | LEB128 varint | 1–10 |
//! | `i32` / `i64` | zigzag + varint | 1–5 / 1–10 |
//! | bytes / string | varint `u32` length + payload | 1 + len |
//! | position component | zigzag varint of fixed-point `i32`, 1/128 m, ±1024 m | 1–3 |
//! | angle (yaw/pitch) | `u16` LE, full turn over 65536 steps | 2 |
//!
//! # Quantization numbers
//!
//! * Position: 128 units per meter (step 7.8 mm), range ±1024 m (`POS_MAX_QUANT` = ±131 072). Within
//!   the range the round-trip error is at most half a step = 1/256 m ≈ **3.9 mm** (≤ 1 cm, D27);
//!   values outside the range saturate at ±1024 m, `NaN` maps to `0`, `±∞` saturate.
//! * Angle: 65 536 steps per full turn (`2π/65536` ≈ 9.59e-5 rad ≈ 0.0055°), worst-case error
//!   ≈ **4.79e-5 rad** (≈ 0.0027°, ≈ 4.8 mm lateral at 100 m). Values wrap modulo a full turn,
//!   `NaN`/`±∞` map to `0`.
//! * Axis (`-1..=1`): 65 535 steps, error ≈ 2/65535 ≈ **3.1e-5**; `NaN` maps to the centre step
//!   `32768`.
//! * Unit range (`0..=1`, e.g. animation phase): 65 535 steps, error ≈ 1.5e-5.

use crate::error::NetError;

/// Maximum varint length of a `u32`.
pub const MAX_VARINT_U32_BYTES: usize = 5;
/// Maximum varint length of a `u64`.
pub const MAX_VARINT_U64_BYTES: usize = 10;

/// Fixed-point scale of the position quantizer: 128 units per meter (≈ 7.8 mm step).
pub const POS_SCALE: f32 = 128.0;
/// Largest position coordinate magnitude kept by the quantizer, in meters (±1024 m).
pub const POS_MAX_METERS: f32 = 1024.0;
/// Largest quantized position component (`POS_MAX_METERS * POS_SCALE`).
pub const POS_MAX_QUANT: i32 = 131_072;
/// Worst-case round-trip error of the position quantizer inside the range: half a step ≈ 3.9 mm.
pub const POS_MAX_ERROR_METERS: f32 = 0.5 / POS_SCALE;

/// Number of quantization steps of an angle over a full turn.
pub const ANGLE_STEPS: f32 = 65_536.0;
/// Angular resolution of the u16 angle quantizer: `2π / 65536` ≈ 9.59e-5 rad ≈ 0.0055°.
pub const ANGLE_STEP_RADIANS: f32 = std::f32::consts::TAU / ANGLE_STEPS;
/// Worst-case round-trip error of the angle quantizer: half a step ≈ 4.79e-5 rad.
pub const ANGLE_MAX_ERROR_RADIANS: f32 = ANGLE_STEP_RADIANS * 0.5;

/// Number of quantization steps of a `-1..=1` axis.
pub const AXIS_STEPS: f32 = 65_535.0;

// ---------------------------------------------------------------------------------------------
// Quantization helpers
// ---------------------------------------------------------------------------------------------

/// Quantizes one position component (meters) to a fixed-point `i32` (`1/128 m`, ±1024 m).
///
/// `NaN` maps to `0`; `±∞` and out-of-range values saturate to `±POS_MAX_QUANT`.
pub fn quantize_pos_component(meters: f32) -> i32 {
    if meters.is_nan() {
        return 0;
    }
    let max = POS_MAX_QUANT as f32;
    (meters * POS_SCALE).clamp(-max, max).round() as i32
}

/// Inverse of [`quantize_pos_component`].
pub fn dequantize_pos_component(quantized: i32) -> f32 {
    quantized as f32 / POS_SCALE
}

/// Quantizes an angle in radians to `u16` (full turn over [`ANGLE_STEPS`]).
///
/// Non-finite inputs map to `0`; finite inputs wrap modulo a full turn.
pub fn quantize_angle_u16(radians: f32) -> u16 {
    if !radians.is_finite() {
        return 0;
    }
    let turns = radians / std::f32::consts::TAU;
    let frac = turns.rem_euclid(1.0);
    let steps = (frac * ANGLE_STEPS).round() as i64;
    (steps as u32 & 0xFFFF) as u16
}

/// Inverse of [`quantize_angle_u16`]; the result is in `[-π, π)`.
pub fn dequantize_angle_u16(quantized: u16) -> f32 {
    let mut radians = (quantized as f32 / ANGLE_STEPS) * std::f32::consts::TAU;
    if radians >= std::f32::consts::PI {
        radians -= std::f32::consts::TAU;
    }
    radians
}

/// Quantizes a movement axis (`-1..=1`) to `u16` over [`AXIS_STEPS`] steps.
///
/// Values are clamped to `-1..=1`; `NaN` maps to the centre step `32768`.
pub fn quantize_axis(value: f32) -> u16 {
    if value.is_nan() {
        return 32_768;
    }
    ((value.clamp(-1.0, 1.0) + 1.0) * 0.5 * AXIS_STEPS).round() as u16
}

/// Inverse of [`quantize_axis`]; the result is in `-1..=1`.
pub fn dequantize_axis(quantized: u16) -> f32 {
    (quantized as f32 / AXIS_STEPS) * 2.0 - 1.0
}

/// Quantizes a unit value (`0..=1`, e.g. an animation phase) to `u16`.
///
/// Values are clamped to `0..=1`; `NaN` maps to `0`.
pub fn quantize_unit_u16(value: f32) -> u16 {
    if value.is_nan() {
        return 0;
    }
    (value.clamp(0.0, 1.0) * AXIS_STEPS).round() as u16
}

/// Inverse of [`quantize_unit_u16`].
pub fn dequantize_unit_u16(quantized: u16) -> f32 {
    quantized as f32 / AXIS_STEPS
}

/// Zigzag-encodes a signed `i32` into an unsigned `u32` (small magnitudes stay small).
pub const fn zigzag_encode_i32(value: i32) -> u32 {
    ((value << 1) ^ (value >> 31)) as u32
}

/// Inverse of [`zigzag_encode_i32`].
pub const fn zigzag_decode_i32(value: u32) -> i32 {
    ((value >> 1) as i32) ^ -((value & 1) as i32)
}

/// Zigzag-encodes a signed `i64` into an unsigned `u64`.
pub const fn zigzag_encode_i64(value: i64) -> u64 {
    ((value << 1) ^ (value >> 63)) as u64
}

/// Inverse of [`zigzag_encode_i64`].
pub const fn zigzag_decode_i64(value: u64) -> i64 {
    ((value >> 1) as i64) ^ -((value & 1) as i64)
}

// ---------------------------------------------------------------------------------------------
// Writer
// ---------------------------------------------------------------------------------------------

/// Growable binary writer; every method is infallible (the buffer grows as needed).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct NetWriter {
    buf: Vec<u8>,
}

impl NetWriter {
    /// Creates an empty writer.
    pub fn new() -> Self {
        Self { buf: Vec::new() }
    }

    /// Creates an empty writer with a preallocated buffer.
    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            buf: Vec::with_capacity(capacity),
        }
    }

    /// Drops the contents, keeping the allocation.
    pub fn clear(&mut self) {
        self.buf.clear();
    }

    /// Number of bytes written so far.
    pub fn len(&self) -> usize {
        self.buf.len()
    }

    /// `true` when nothing has been written.
    pub fn is_empty(&self) -> bool {
        self.buf.is_empty()
    }

    /// The written bytes.
    pub fn as_slice(&self) -> &[u8] {
        &self.buf
    }

    /// Consumes the writer and returns the bytes.
    pub fn into_vec(self) -> Vec<u8> {
        self.buf
    }

    /// Writes raw bytes without a length prefix.
    pub fn write_raw(&mut self, bytes: &[u8]) {
        self.buf.extend_from_slice(bytes);
    }

    /// Writes one byte.
    pub fn write_u8(&mut self, value: u8) {
        self.buf.push(value);
    }

    /// Writes a boolean as `0` or `1`.
    pub fn write_bool(&mut self, value: bool) {
        self.buf.push(u8::from(value));
    }

    /// Writes a little-endian `u16`.
    pub fn write_u16_le(&mut self, value: u16) {
        self.buf.extend_from_slice(&value.to_le_bytes());
    }

    /// Writes a little-endian `u32`.
    pub fn write_u32_le(&mut self, value: u32) {
        self.buf.extend_from_slice(&value.to_le_bytes());
    }

    /// Writes a little-endian `u64`.
    pub fn write_u64_le(&mut self, value: u64) {
        self.buf.extend_from_slice(&value.to_le_bytes());
    }

    /// Writes an IEEE-754 `f32` little-endian (4 bytes).
    pub fn write_f32(&mut self, value: f32) {
        self.buf.extend_from_slice(&value.to_le_bytes());
    }

    /// Writes an IEEE-754 `f64` little-endian (8 bytes).
    pub fn write_f64(&mut self, value: f64) {
        self.buf.extend_from_slice(&value.to_le_bytes());
    }

    /// Writes a `u32` as a LEB128 varint (1–5 bytes).
    pub fn write_varint_u32(&mut self, value: u32) {
        self.write_varint_u64(value as u64);
    }

    /// Writes a `u64` as a LEB128 varint (1–10 bytes).
    pub fn write_varint_u64(&mut self, mut value: u64) {
        loop {
            let byte = (value & 0x7F) as u8;
            value >>= 7;
            if value == 0 {
                self.buf.push(byte);
                return;
            }
            self.buf.push(byte | 0x80);
        }
    }

    /// Writes a signed `i32` as zigzag + varint.
    pub fn write_zigzag_i32(&mut self, value: i32) {
        self.write_varint_u32(zigzag_encode_i32(value));
    }

    /// Writes a signed `i64` as zigzag + varint.
    pub fn write_zigzag_i64(&mut self, value: i64) {
        self.write_varint_u64(zigzag_encode_i64(value));
    }

    /// Writes `bytes` as a varint `u32` length followed by the raw bytes.
    pub fn write_bytes(&mut self, bytes: &[u8]) {
        self.write_varint_u32(bytes.len() as u32);
        self.write_raw(bytes);
    }

    /// Writes a UTF-8 string as a varint length followed by the bytes.
    pub fn write_str(&mut self, text: &str) {
        self.write_bytes(text.as_bytes());
    }

    /// Writes a quantized position (3 × zigzag varint, `1/128 m`, ±1024 m, 1–9 bytes).
    pub fn write_pos(&mut self, position: [f32; 3]) {
        for component in position {
            self.write_zigzag_i32(quantize_pos_component(component));
        }
    }

    /// Writes a quantized angle as `u16` LE (full turn over 65536 steps).
    pub fn write_angle(&mut self, radians: f32) {
        self.write_u16_le(quantize_angle_u16(radians));
    }
}

// ---------------------------------------------------------------------------------------------
// Reader
// ---------------------------------------------------------------------------------------------

/// Bounds-checked reader over a byte slice; every failure is a typed [`NetError`].
#[derive(Clone, Debug)]
pub struct NetReader<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> NetReader<'a> {
    /// Creates a reader at the start of `buf`.
    pub const fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }

    /// Number of bytes consumed so far.
    pub fn position(&self) -> usize {
        self.pos
    }

    /// Number of bytes left.
    pub fn remaining(&self) -> usize {
        self.buf.len() - self.pos
    }

    /// `true` when every byte has been consumed.
    pub fn is_empty(&self) -> bool {
        self.remaining() == 0
    }

    /// Fails with [`NetError::TrailingBytes`] when bytes are left.
    pub fn finish(&self, _what: &'static str) -> Result<(), NetError> {
        let count = self.remaining();
        if count == 0 {
            Ok(())
        } else {
            Err(NetError::TrailingBytes { count })
        }
    }

    fn read_array<const N: usize>(&mut self) -> Result<[u8; N], NetError> {
        let available = self.remaining();
        if available < N {
            return Err(NetError::UnexpectedEof {
                needed: N,
                available,
            });
        }
        let mut out = [0u8; N];
        out.copy_from_slice(&self.buf[self.pos..self.pos + N]);
        self.pos += N;
        Ok(out)
    }

    /// Reads one byte.
    pub fn read_u8(&mut self) -> Result<u8, NetError> {
        let available = self.remaining();
        if available == 0 {
            return Err(NetError::UnexpectedEof {
                needed: 1,
                available,
            });
        }
        let byte = self.buf[self.pos];
        self.pos += 1;
        Ok(byte)
    }

    /// Reads a boolean byte; anything other than `0`/`1` is [`NetError::InvalidBool`].
    pub fn read_bool(&mut self) -> Result<bool, NetError> {
        match self.read_u8()? {
            0 => Ok(false),
            1 => Ok(true),
            other => Err(NetError::InvalidBool(other)),
        }
    }

    /// Reads a little-endian `u16`.
    pub fn read_u16_le(&mut self) -> Result<u16, NetError> {
        Ok(u16::from_le_bytes(self.read_array::<2>()?))
    }

    /// Reads a little-endian `u32`.
    pub fn read_u32_le(&mut self) -> Result<u32, NetError> {
        Ok(u32::from_le_bytes(self.read_array::<4>()?))
    }

    /// Reads a little-endian `u64`.
    pub fn read_u64_le(&mut self) -> Result<u64, NetError> {
        Ok(u64::from_le_bytes(self.read_array::<8>()?))
    }

    /// Reads an IEEE-754 `f32` (4 bytes LE).
    pub fn read_f32(&mut self) -> Result<f32, NetError> {
        Ok(f32::from_le_bytes(self.read_array::<4>()?))
    }

    /// Reads an IEEE-754 `f64` (8 bytes LE).
    pub fn read_f64(&mut self) -> Result<f64, NetError> {
        Ok(f64::from_le_bytes(self.read_array::<8>()?))
    }

    /// Reads a LEB128 varint `u32` (at most [`MAX_VARINT_U32_BYTES`] bytes).
    pub fn read_varint_u32(&mut self) -> Result<u32, NetError> {
        let mut result: u32 = 0;
        let mut shift: u32 = 0;
        for _ in 0..MAX_VARINT_U32_BYTES {
            let byte = self.read_u8()?;
            let low = (byte & 0x7F) as u32;
            if shift == 28 && low > 0x0F {
                return Err(NetError::VarintOverflow);
            }
            result |= low << shift;
            if byte & 0x80 == 0 {
                return Ok(result);
            }
            shift += 7;
        }
        Err(NetError::VarintOverflow)
    }

    /// Reads a LEB128 varint `u64` (at most [`MAX_VARINT_U64_BYTES`] bytes).
    pub fn read_varint_u64(&mut self) -> Result<u64, NetError> {
        let mut result: u64 = 0;
        let mut shift: u32 = 0;
        for _ in 0..MAX_VARINT_U64_BYTES {
            let byte = self.read_u8()?;
            let low = (byte & 0x7F) as u64;
            if shift == 63 && low > 1 {
                return Err(NetError::VarintOverflow);
            }
            result |= low << shift;
            if byte & 0x80 == 0 {
                return Ok(result);
            }
            shift += 7;
        }
        Err(NetError::VarintOverflow)
    }

    /// Reads a zigzag varint `i32`.
    pub fn read_zigzag_i32(&mut self) -> Result<i32, NetError> {
        Ok(zigzag_decode_i32(self.read_varint_u32()?))
    }

    /// Reads a zigzag varint `i64`.
    pub fn read_zigzag_i64(&mut self) -> Result<i64, NetError> {
        Ok(zigzag_decode_i64(self.read_varint_u64()?))
    }

    /// Reads a length-prefixed byte slice; a length above `max` is [`NetError::LengthLimit`].
    pub fn read_bytes(&mut self, what: &'static str, max: usize) -> Result<&'a [u8], NetError> {
        let len = self.read_varint_u32()? as usize;
        if len > max {
            return Err(NetError::LengthLimit { what, len, max });
        }
        let available = self.remaining();
        if len > available {
            return Err(NetError::UnexpectedEof {
                needed: len,
                available,
            });
        }
        let out = &self.buf[self.pos..self.pos + len];
        self.pos += len;
        Ok(out)
    }

    /// Reads a length-prefixed UTF-8 string; the byte length is capped at `max`.
    pub fn read_string(&mut self, what: &'static str, max: usize) -> Result<String, NetError> {
        let bytes = self.read_bytes(what, max)?;
        std::str::from_utf8(bytes)
            .map(str::to_owned)
            .map_err(|_| NetError::InvalidUtf8)
    }

    /// Reads a quantized position written by [`NetWriter::write_pos`].
    pub fn read_pos(&mut self) -> Result<[f32; 3], NetError> {
        Ok([
            dequantize_pos_component(self.read_zigzag_i32()?),
            dequantize_pos_component(self.read_zigzag_i32()?),
            dequantize_pos_component(self.read_zigzag_i32()?),
        ])
    }

    /// Reads a quantized angle written by [`NetWriter::write_angle`] (`[-π, π)`).
    pub fn read_angle(&mut self) -> Result<f32, NetError> {
        Ok(dequantize_angle_u16(self.read_u16_le()?))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn roundtrip_varint_u32(value: u32) -> usize {
        let mut w = NetWriter::new();
        w.write_varint_u32(value);
        let bytes = w.into_vec();
        let mut r = NetReader::new(&bytes);
        assert_eq!(r.read_varint_u32().unwrap(), value);
        assert_eq!(r.remaining(), 0);
        bytes.len()
    }

    fn roundtrip_varint_u64(value: u64) -> usize {
        let mut w = NetWriter::new();
        w.write_varint_u64(value);
        let bytes = w.into_vec();
        let mut r = NetReader::new(&bytes);
        assert_eq!(r.read_varint_u64().unwrap(), value);
        assert_eq!(r.remaining(), 0);
        bytes.len()
    }

    #[test]
    fn varint_u32_roundtrip_and_sizes() {
        assert_eq!(roundtrip_varint_u32(0), 1);
        assert_eq!(roundtrip_varint_u32(1), 1);
        assert_eq!(roundtrip_varint_u32(127), 1);
        assert_eq!(roundtrip_varint_u32(128), 2);
        assert_eq!(roundtrip_varint_u32(16_383), 2);
        assert_eq!(roundtrip_varint_u32(16_384), 3);
        assert_eq!(roundtrip_varint_u32(0x001F_FFFF), 3);
        assert_eq!(roundtrip_varint_u32(0x0020_0000), 4);
        assert_eq!(roundtrip_varint_u32(u32::MAX), 5);
        for value in [2u32, 300, 70_000, 1_000_000, 0x7FFF_FFFF, 0xDEAD_BEEF] {
            roundtrip_varint_u32(value);
        }
    }

    #[test]
    fn varint_u64_roundtrip_and_sizes() {
        assert_eq!(roundtrip_varint_u64(0), 1);
        assert_eq!(roundtrip_varint_u64(127), 1);
        assert_eq!(roundtrip_varint_u64(128), 2);
        assert_eq!(roundtrip_varint_u64(u32::MAX as u64), 5);
        assert_eq!(roundtrip_varint_u64(u32::MAX as u64 + 1), 5);
        assert_eq!(roundtrip_varint_u64(u64::MAX), 10);
        for value in [u64::MAX / 3, 0x1234_5678_9ABC_DEF0, 1 << 40] {
            roundtrip_varint_u64(value);
        }
    }

    #[test]
    fn zigzag_encoding_and_roundtrip() {
        assert_eq!(zigzag_encode_i32(0), 0);
        assert_eq!(zigzag_encode_i32(-1), 1);
        assert_eq!(zigzag_encode_i32(1), 2);
        assert_eq!(zigzag_encode_i32(-2), 3);
        assert_eq!(zigzag_encode_i32(i32::MIN), u32::MAX);
        assert_eq!(zigzag_encode_i32(i32::MAX), u32::MAX - 1);
        for value in [0i32, -1, 1, -2, 2, 12345, -12345, i32::MIN, i32::MAX] {
            assert_eq!(zigzag_decode_i32(zigzag_encode_i32(value)), value);
            let mut w = NetWriter::new();
            w.write_zigzag_i32(value);
            let bytes = w.into_vec();
            let mut r = NetReader::new(&bytes);
            assert_eq!(r.read_zigzag_i32().unwrap(), value);
        }
        assert_eq!(zigzag_encode_i64(-1), 1);
        assert_eq!(zigzag_encode_i64(i64::MIN), u64::MAX);
        assert_eq!(zigzag_encode_i64(i64::MAX), u64::MAX - 1);
        for value in [0i64, -1, 1, i64::MIN, i64::MAX, -987_654_321_012] {
            assert_eq!(zigzag_decode_i64(zigzag_encode_i64(value)), value);
            let mut w = NetWriter::new();
            w.write_zigzag_i64(value);
            let bytes = w.into_vec();
            let mut r = NetReader::new(&bytes);
            assert_eq!(r.read_zigzag_i64().unwrap(), value);
        }
    }

    #[test]
    fn varint_overflow_is_rejected() {
        // u32::MAX is the largest valid 5-byte varint.
        let ok = [0xFF, 0xFF, 0xFF, 0xFF, 0x0F];
        assert_eq!(
            NetReader::new(&ok).read_varint_u32().unwrap(),
            u32::MAX
        );
        // 5th byte carries more than 4 bits.
        let overflow = [0xFF, 0xFF, 0xFF, 0xFF, 0x10];
        assert_eq!(
            NetReader::new(&overflow).read_varint_u32(),
            Err(NetError::VarintOverflow)
        );
        // 6 continuation bytes: longer than any u32 varint.
        let long = [0x80; 6];
        assert_eq!(
            NetReader::new(&long).read_varint_u32(),
            Err(NetError::VarintOverflow)
        );
        // u64::MAX is the largest valid 10-byte varint.
        let mut max64 = [0xFFu8; 10];
        max64[9] = 0x01;
        assert_eq!(
            NetReader::new(&max64).read_varint_u64().unwrap(),
            u64::MAX
        );
        // 10th byte carries more than 1 bit.
        let mut over64 = [0xFFu8; 10];
        over64[9] = 0x02;
        assert_eq!(
            NetReader::new(&over64).read_varint_u64(),
            Err(NetError::VarintOverflow)
        );
        // 11 continuation bytes: longer than any u64 varint.
        let long64 = [0x80u8; 11];
        assert_eq!(
            NetReader::new(&long64).read_varint_u64(),
            Err(NetError::VarintOverflow)
        );
    }

    #[test]
    fn truncated_inputs_report_eof() {
        assert_eq!(
            NetReader::new(&[]).read_u8(),
            Err(NetError::UnexpectedEof {
                needed: 1,
                available: 0
            })
        );
        assert_eq!(
            NetReader::new(&[1, 2]).read_f32(),
            Err(NetError::UnexpectedEof {
                needed: 4,
                available: 2
            })
        );
        assert_eq!(
            NetReader::new(&[0x80]).read_varint_u64(),
            Err(NetError::UnexpectedEof {
                needed: 1,
                available: 0
            })
        );
        assert_eq!(
            NetReader::new(&[0x05, 1, 2]).read_bytes("payload", 100),
            Err(NetError::UnexpectedEof {
                needed: 5,
                available: 2
            })
        );
        assert_eq!(
            NetReader::new(&[]).read_string("name", 100),
            Err(NetError::UnexpectedEof {
                needed: 1,
                available: 0
            })
        );
        assert_eq!(
            NetReader::new(&[1, 2, 3]).finish("message"),
            Err(NetError::TrailingBytes { count: 3 })
        );
    }

    #[test]
    fn bools_floats_and_fixed_scalars_roundtrip() {
        let mut w = NetWriter::new();
        w.write_bool(true);
        w.write_bool(false);
        w.write_u16_le(0xABCD);
        w.write_u32_le(0xDEAD_BEEF);
        w.write_f32(-12.5);
        w.write_f64(std::f64::consts::PI);
        let bytes = w.into_vec();
        let mut r = NetReader::new(&bytes);
        assert!(r.read_bool().unwrap());
        assert!(!r.read_bool().unwrap());
        assert_eq!(r.read_u16_le().unwrap(), 0xABCD);
        assert_eq!(r.read_u32_le().unwrap(), 0xDEAD_BEEF);
        assert_eq!(r.read_f32().unwrap(), -12.5);
        assert_eq!(r.read_f64().unwrap(), std::f64::consts::PI);
        assert_eq!(r.remaining(), 0);
        // Invalid boolean bytes are rejected, trailing bytes are detected.
        assert_eq!(
            NetReader::new(&[2]).read_bool(),
            Err(NetError::InvalidBool(2))
        );
        assert_eq!(
            NetReader::new(&[1]).finish("x"),
            Err(NetError::TrailingBytes { count: 1 })
        );
    }

    #[test]
    fn float_bit_patterns_survive() {
        let patterns32 = [0.0f32, -0.0, 1.0, -1.5, f32::MIN_POSITIVE, f32::MAX, f32::INFINITY];
        let mut w = NetWriter::new();
        for value in patterns32 {
            w.write_f32(value);
        }
        let nan = f32::from_bits(0x7FC0_1234);
        w.write_f32(nan);
        let bytes = w.into_vec();
        let mut r = NetReader::new(&bytes);
        for value in patterns32 {
            assert_eq!(r.read_f32().unwrap().to_bits(), value.to_bits());
        }
        assert_eq!(r.read_f32().unwrap().to_bits(), nan.to_bits());

        let mut w = NetWriter::new();
        w.write_f64(-0.0);
        w.write_f64(1e300);
        let bytes = w.into_vec();
        let mut r = NetReader::new(&bytes);
        assert_eq!(r.read_f64().unwrap().to_bits(), (-0.0f64).to_bits());
        assert_eq!(r.read_f64().unwrap(), 1e300);
    }

    #[test]
    fn bytes_and_strings_roundtrip_with_limits() {
        let mut w = NetWriter::new();
        w.write_bytes(&[1, 2, 3]);
        w.write_str("hello");
        w.write_str("привет, мир");
        w.write_str("");
        let bytes = w.into_vec();
        let mut r = NetReader::new(&bytes);
        assert_eq!(r.read_bytes("payload", 16).unwrap(), &[1, 2, 3]);
        assert_eq!(r.read_string("name", 64).unwrap(), "hello");
        assert_eq!(r.read_string("name", 64).unwrap(), "привет, мир");
        assert_eq!(r.read_string("name", 64).unwrap(), "");
        assert_eq!(r.remaining(), 0);

        // Length limit.
        let mut w = NetWriter::new();
        w.write_bytes(&[0u8; 100]);
        let bytes = w.into_vec();
        assert_eq!(
            NetReader::new(&bytes).read_bytes("payload", 10),
            Err(NetError::LengthLimit {
                what: "payload",
                len: 100,
                max: 10
            })
        );
        // Invalid UTF-8.
        let mut w = NetWriter::new();
        w.write_bytes(&[0xFF, 0xFE]);
        let bytes = w.into_vec();
        assert_eq!(
            NetReader::new(&bytes).read_string("name", 10),
            Err(NetError::InvalidUtf8)
        );
    }

    #[test]
    fn position_quantization_accuracy_and_saturation() {
        assert_eq!(dequantize_pos_component(quantize_pos_component(0.0)), 0.0);
        assert_eq!(
            dequantize_pos_component(quantize_pos_component(1000.0)),
            1000.0
        );
        assert_eq!(
            dequantize_pos_component(quantize_pos_component(-1024.0)),
            -1024.0
        );
        // Worst-case error inside ±1 km is 1/256 m ≈ 3.9 mm (well under 1 cm).
        let mut worst = 0.0f32;
        let mut x = -1024.0f32;
        while x <= 1024.0 {
            let q = quantize_pos_component(x);
            let back = dequantize_pos_component(q);
            let err = (back - x).abs();
            if err > worst {
                worst = err;
            }
            assert!(err <= POS_MAX_ERROR_METERS + 1e-6, "x={x} err={err}");
            x += 0.37;
        }
        assert!(worst <= 0.01, "worst position error {worst} must be <= 1 cm");
        // Out-of-range values saturate at ±1024 m.
        assert_eq!(quantize_pos_component(5000.0), POS_MAX_QUANT);
        assert_eq!(quantize_pos_component(-5000.0), -POS_MAX_QUANT);
        assert_eq!(quantize_pos_component(f32::INFINITY), POS_MAX_QUANT);
        assert_eq!(quantize_pos_component(f32::NEG_INFINITY), -POS_MAX_QUANT);
        assert_eq!(dequantize_pos_component(POS_MAX_QUANT), POS_MAX_METERS);
        // NaN maps to zero.
        assert_eq!(quantize_pos_component(f32::NAN), 0);

        // Wire round-trip and size: 3 quantized components are at most 9 bytes.
        let mut w = NetWriter::new();
        let pos = [123.456f32, -987.654, 0.001];
        w.write_pos(pos);
        assert!(w.len() <= 9, "position must stay <= 9 bytes, got {}", w.len());
        let bytes = w.into_vec();
        let mut r = NetReader::new(&bytes);
        let back = r.read_pos().unwrap();
        assert_eq!(r.remaining(), 0);
        for (a, b) in pos.iter().zip(back.iter()) {
            assert!((a - b).abs() <= POS_MAX_ERROR_METERS + 1e-6, "{a} vs {b}");
        }
        // NaN / infinity positions round-trip through the wire as 0 / ±1024.
        let mut w = NetWriter::new();
        w.write_pos([f32::NAN, f32::INFINITY, f32::NEG_INFINITY]);
        let bytes = w.into_vec();
        let back = NetReader::new(&bytes).read_pos().unwrap();
        assert_eq!(back, [0.0, POS_MAX_METERS, -POS_MAX_METERS]);
    }

    #[test]
    fn angle_quantization_accuracy_and_full_roundtrip() {
        // Every u16 step round-trips exactly.
        for step in 0..=u16::MAX {
            let radians = dequantize_angle_u16(step);
            assert!(radians >= -std::f32::consts::PI && radians < std::f32::consts::PI);
            assert_eq!(quantize_angle_u16(radians), step, "step {step}");
        }
        // Error bound across the full turn.
        let mut worst = 0.0f32;
        let mut x = -std::f32::consts::PI;
        while x < std::f32::consts::PI {
            let back = dequantize_angle_u16(quantize_angle_u16(x));
            let mut diff = (back - x).abs();
            if diff > std::f32::consts::PI {
                diff = std::f32::consts::TAU - diff;
            }
            if diff > worst {
                worst = diff;
            }
            assert!(
                diff <= ANGLE_MAX_ERROR_RADIANS + 1e-6,
                "x={x} diff={diff}"
            );
            x += 0.013;
        }
        assert!(
            worst <= ANGLE_MAX_ERROR_RADIANS + 1e-6,
            "worst angle error {worst}"
        );
        // Wrapping and non-finite values.
        assert_eq!(
            quantize_angle_u16(0.01),
            quantize_angle_u16(0.01 + std::f32::consts::TAU)
        );
        assert_eq!(quantize_angle_u16(f32::NAN), 0);
        assert_eq!(quantize_angle_u16(f32::INFINITY), 0);
        assert_eq!(quantize_angle_u16(f32::NEG_INFINITY), 0);

        // Wire round-trip (2 bytes per angle).
        let mut w = NetWriter::new();
        let yaw = 1.2345f32;
        let pitch = -0.4321f32;
        w.write_angle(yaw);
        w.write_angle(pitch);
        assert_eq!(w.len(), 4);
        let bytes = w.into_vec();
        let mut r = NetReader::new(&bytes);
        assert!((r.read_angle().unwrap() - yaw).abs() <= ANGLE_MAX_ERROR_RADIANS + 1e-6);
        assert!((r.read_angle().unwrap() - pitch).abs() <= ANGLE_MAX_ERROR_RADIANS + 1e-6);
        assert_eq!(r.remaining(), 0);
    }

    #[test]
    fn axis_and_unit_quantization_roundtrip() {
        for step in 0..=u16::MAX {
            assert_eq!(quantize_axis(dequantize_axis(step)), step, "axis {step}");
            assert_eq!(
                quantize_unit_u16(dequantize_unit_u16(step)),
                step,
                "unit {step}"
            );
        }
        assert_eq!(dequantize_axis(0), -1.0);
        assert_eq!(dequantize_axis(u16::MAX), 1.0);
        assert_eq!(quantize_axis(-5.0), 0);
        assert_eq!(quantize_axis(5.0), u16::MAX);
        assert_eq!(quantize_axis(f32::NAN), 32_768);
        assert_eq!(dequantize_unit_u16(0), 0.0);
        assert_eq!(dequantize_unit_u16(u16::MAX), 1.0);
        assert_eq!(quantize_unit_u16(-1.0), 0);
        assert_eq!(quantize_unit_u16(2.0), u16::MAX);
        assert_eq!(quantize_unit_u16(f32::NAN), 0);
        // Mid-scale accuracy.
        for value in [-1.0f32, -0.5, 0.0, 0.25, 0.5, 1.0] {
            let back = dequantize_axis(quantize_axis(value));
            assert!((back - value).abs() <= 2.0 / 65_535.0 + 1e-6);
        }
    }

    #[test]
    fn writer_clear_and_capacity() {
        let mut w = NetWriter::with_capacity(16);
        assert!(w.is_empty());
        w.write_u8(1);
        w.write_str("abc");
        assert_eq!(w.len(), 5);
        assert_eq!(w.as_slice().len(), 5);
        w.clear();
        assert!(w.is_empty());
        w.write_u8(9);
        assert_eq!(w.as_slice(), &[9]);
    }
}
