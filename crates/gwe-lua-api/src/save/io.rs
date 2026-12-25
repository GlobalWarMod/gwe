//! Native writer/reader userdata behind `gwe.save` hooks.
//!
//! [`WriterHandle`] and [`ReaderHandle`] implement [`ScriptObject`], so Lua
//! reaches them through `gwe.save`'s writer/reader wrapper tables (see the
//! Lua prelude in [`super`]): `w:u32(v)` calls [`WriterHandle::call_method`]
//! with `"u32"`; the wrapper only adds the Lua-facing argument checks,
//! binary-string mapping and the pure-table codec.
//!
//! # Strings across the script boundary
//!
//! The `gwe-script` boundary carries UTF-8 [`ScriptValue::Str`] only, while
//! Lua strings are byte strings. `w:bytes(b)` / `r:bytes()` (and `w:raw()`)
//! therefore travel as *latin-1 mapped* text: byte `b` of the binary string
//! is the Unicode code point `U+0000..U+00FF`. The Lua wrapper converts
//! (`bin_to_safe` / `safe_to_bin` in the prelude), the Rust side converts
//! with [`latin1_from_bytes`] / [`bytes_from_latin1`]. `w:string(s)` and
//! `r:string()` stay plain UTF-8 and reject invalid UTF-8 with a clear error.
//!
//! # Limits and errors
//!
//! Every method validates its arguments and the buffer position and returns a
//! `ScriptError::Native` (a Lua error) — never a panic. A writer enforces the
//! block size limit (`limits.max_block_bytes`) on every append: the failing
//! append is rolled back and the writer stays usable. `u64`/`i64` accept a
//! decimal string for exact values beyond 2^53; `r:u64()` / `r:i64()` return
//! Lua numbers (doubles, exact up to 2^53) and `r:u64str()` / `r:i64str()`
//! return the exact decimal text.

use std::sync::Mutex;

use gwe_save::{Reader, SaveError, Writer};
use gwe_script::{ScriptError, ScriptObject, ScriptResult, ScriptValue};

/// Encodes `bytes` as latin-1 mapped text (each byte becomes `U+0000..U+00FF`).
pub(crate) fn latin1_from_bytes(bytes: &[u8]) -> String {
    bytes.iter().map(|&b| char::from(b)).collect()
}

/// Decodes latin-1 mapped text back to bytes; rejects characters above
/// `U+00FF` (which can only come from a bug or a hand-crafted call).
pub(crate) fn bytes_from_latin1(text: &str) -> Result<Vec<u8>, String> {
    let mut out = Vec::with_capacity(text.len());
    for c in text.chars() {
        let code = u32::from(c);
        if code > 0xFF {
            return Err(format!(
                "expected latin-1 mapped bytes, got character U+{code:04X}"
            ));
        }
        out.push(code as u8);
    }
    Ok(out)
}

fn native(message: impl Into<String>) -> ScriptError {
    ScriptError::native(message.into())
}

fn missing(role: &str, method: &str) -> ScriptError {
    native(format!("gwe.save: {role}:{method}: missing argument"))
}

fn arg<'a>(
    args: &'a [ScriptValue],
    index: usize,
    role: &str,
    method: &str,
) -> ScriptResult<&'a ScriptValue> {
    args.get(index)
        .ok_or_else(|| missing(role, method))
}

fn arg_str(args: &[ScriptValue], index: usize, role: &str, method: &str) -> ScriptResult<String> {
    match arg(args, index, role, method)? {
        ScriptValue::Str(text) => Ok(text.clone()),
        other => Err(native(format!(
            "gwe.save: {role}:{method}: expected a string, got {}",
            other.type_name()
        ))),
    }
}

fn arg_bool(args: &[ScriptValue], index: usize, role: &str, method: &str) -> ScriptResult<bool> {
    match arg(args, index, role, method)? {
        ScriptValue::Bool(value) => Ok(*value),
        other => Err(native(format!(
            "gwe.save: {role}:{method}: expected a boolean, got {}",
            other.type_name()
        ))),
    }
}

fn arg_f64(args: &[ScriptValue], index: usize, role: &str, method: &str) -> ScriptResult<f64> {
    match arg(args, index, role, method)? {
        ScriptValue::Int(value) => Ok(*value as f64),
        ScriptValue::Number(value) => Ok(*value),
        other => Err(native(format!(
            "gwe.save: {role}:{method}: expected a number, got {}",
            other.type_name()
        ))),
    }
}

/// Integer argument in `min..=max` (whole floats accepted).
fn arg_int(
    args: &[ScriptValue],
    index: usize,
    role: &str,
    method: &str,
    min: i64,
    max: i64,
) -> ScriptResult<i64> {
    let value = match arg(args, index, role, method)? {
        ScriptValue::Int(value) => *value,
        ScriptValue::Number(n) => {
            if !n.is_finite() || n.fract() != 0.0 {
                return Err(native(format!(
                    "gwe.save: {role}:{method}: expected an integer, got {n}"
                )));
            }
            // `min`/`max` are within the exact f64 integer range here
            // (|bound| <= 2^32), so the cast below is exact.
            if *n < min as f64 || *n > max as f64 {
                return Err(native(format!(
                    "gwe.save: {role}:{method}: value {n} out of range {min}..{max}"
                )));
            }
            *n as i64
        }
        other => {
            return Err(native(format!(
                "gwe.save: {role}:{method}: expected an integer, got {}",
                other.type_name()
            )))
        }
    };
    if value < min || value > max {
        return Err(native(format!(
            "gwe.save: {role}:{method}: value {value} out of range {min}..{max}"
        )));
    }
    Ok(value)
}

/// `i64` argument: an integer number or a decimal string (exact beyond 2^53).
fn arg_i64(args: &[ScriptValue], index: usize, role: &str, method: &str) -> ScriptResult<i64> {
    match arg(args, index, role, method)? {
        ScriptValue::Int(value) => Ok(*value),
        ScriptValue::Number(n) => {
            if !n.is_finite() || n.fract() != 0.0 {
                return Err(native(format!(
                    "gwe.save: {role}:{method}: expected an integer or decimal string, got {n}"
                )));
            }
            if *n < -9_223_372_036_854_775_808.0 || *n >= 9_223_372_036_854_775_808.0 {
                return Err(native(format!(
                    "gwe.save: {role}:{method}: value {n} out of i64 range (pass a decimal string for exact values)"
                )));
            }
            Ok(*n as i64)
        }
        ScriptValue::Str(text) => text.trim().parse::<i64>().map_err(|_| {
            native(format!(
                "gwe.save: {role}:{method}: `{text}` is not a decimal i64"
            ))
        }),
        other => Err(native(format!(
            "gwe.save: {role}:{method}: expected an integer or decimal string, got {}",
            other.type_name()
        ))),
    }
}

/// `u64` argument: a non-negative integer number or a decimal string.
fn arg_u64(args: &[ScriptValue], index: usize, role: &str, method: &str) -> ScriptResult<u64> {
    match arg(args, index, role, method)? {
        ScriptValue::Int(value) if *value >= 0 => Ok(*value as u64),
        ScriptValue::Int(value) => Err(native(format!(
            "gwe.save: {role}:{method}: value {value} out of range 0..18446744073709551615"
        ))),
        ScriptValue::Number(n) => {
            if !n.is_finite() || n.fract() != 0.0 {
                return Err(native(format!(
                    "gwe.save: {role}:{method}: expected a non-negative integer or decimal string, got {n}"
                )));
            }
            if *n < 0.0 || *n >= 18_446_744_073_709_551_616.0 {
                return Err(native(format!(
                    "gwe.save: {role}:{method}: value {n} out of range 0..18446744073709551615 (pass a decimal string for exact values)"
                )));
            }
            Ok(*n as u64)
        }
        ScriptValue::Str(text) => text.trim().parse::<u64>().map_err(|_| {
            native(format!(
                "gwe.save: {role}:{method}: `{text}` is not a decimal u64"
            ))
        }),
        other => Err(native(format!(
            "gwe.save: {role}:{method}: expected a non-negative integer or decimal string, got {}",
            other.type_name()
        ))),
    }
}

/// Native `gwe.save` writer: an append-only byte buffer capped at
/// `limit` bytes.
pub(crate) struct WriterHandle {
    buf: Mutex<Vec<u8>>,
    limit: usize,
    max_string: usize,
}

impl WriterHandle {
    pub(crate) fn new(limit: usize, max_string: usize) -> Self {
        Self {
            buf: Mutex::new(Vec::new()),
            limit,
            max_string,
        }
    }

    /// Copy of the bytes written so far.
    pub(crate) fn bytes(&self) -> Vec<u8> {
        self.buf
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    fn write_with(&self, method: &str, f: impl FnOnce(&mut Writer)) -> ScriptResult<ScriptValue> {
        let mut guard = self.buf.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let before = guard.len();
        let mut writer = Writer::from_vec(std::mem::take(&mut *guard));
        f(&mut writer);
        let len = writer.len();
        if len > self.limit {
            let mut bytes = writer.into_vec();
            bytes.truncate(before);
            *guard = bytes;
            return Err(native(format!(
                "gwe.save: writer:{method}: block size limit {} bytes exceeded (needs {len} bytes)",
                self.limit
            )));
        }
        *guard = writer.into_vec();
        Ok(ScriptValue::Nil)
    }

    fn check_string(&self, method: &str, len: usize) -> ScriptResult<()> {
        if len > self.max_string {
            return Err(native(format!(
                "gwe.save: writer:{method}: string is {len} bytes (limit {})",
                self.max_string
            )));
        }
        Ok(())
    }
}

impl ScriptObject for WriterHandle {
    fn type_name(&self) -> &str {
        "GweSaveWriter"
    }

    fn call_method(&self, name: &str, args: &[ScriptValue]) -> ScriptResult<ScriptValue> {
        match name {
            "u8" => {
                let v = arg_int(args, 0, "writer", name, 0, 255)?;
                self.write_with(name, |w| w.u8(v as u8))
            }
            "i8" => {
                let v = arg_int(args, 0, "writer", name, -128, 127)?;
                self.write_with(name, |w| w.i8(v as i8))
            }
            "u16" => {
                let v = arg_int(args, 0, "writer", name, 0, u16::MAX as i64)?;
                self.write_with(name, |w| w.u16(v as u16))
            }
            "i16" => {
                let v = arg_int(args, 0, "writer", name, i16::MIN as i64, i16::MAX as i64)?;
                self.write_with(name, |w| w.i16(v as i16))
            }
            "u32" => {
                let v = arg_int(args, 0, "writer", name, 0, u32::MAX as i64)?;
                self.write_with(name, |w| w.u32(v as u32))
            }
            "i32" => {
                let v = arg_int(args, 0, "writer", name, i32::MIN as i64, i32::MAX as i64)?;
                self.write_with(name, |w| w.i32(v as i32))
            }
            "u64" => {
                let v = arg_u64(args, 0, "writer", name)?;
                self.write_with(name, |w| w.u64(v))
            }
            "i64" => {
                let v = arg_i64(args, 0, "writer", name)?;
                self.write_with(name, |w| w.i64(v))
            }
            "f32" => {
                let v = arg_f64(args, 0, "writer", name)?;
                self.write_with(name, |w| w.f32(v as f32))
            }
            "f64" => {
                let v = arg_f64(args, 0, "writer", name)?;
                self.write_with(name, |w| w.f64(v))
            }
            "bool" => {
                let v = arg_bool(args, 0, "writer", name)?;
                self.write_with(name, |w| w.bool(v))
            }
            "utf8" => {
                let text = arg_str(args, 0, "writer", name)?;
                self.check_string(name, text.len())?;
                self.write_with(name, |w| w.bytes(text.as_bytes()))
            }
            "bin" => {
                let text = arg_str(args, 0, "writer", name)?;
                let bytes =
                    bytes_from_latin1(&text).map_err(|e| native(format!("gwe.save: writer:{name}: {e}")))?;
                self.check_string(name, bytes.len())?;
                self.write_with(name, |w| w.bytes(&bytes))
            }
            "vec2" => {
                let x = arg_f64(args, 0, "writer", name)?;
                let y = arg_f64(args, 1, "writer", name)?;
                self.write_with(name, |w| w.vec2(x, y))
            }
            "vec3" => {
                let x = arg_f64(args, 0, "writer", name)?;
                let y = arg_f64(args, 1, "writer", name)?;
                let z = arg_f64(args, 2, "writer", name)?;
                self.write_with(name, |w| w.vec3(x, y, z))
            }
            "len" => {
                let len = self
                    .buf
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .len();
                Ok(ScriptValue::Int(len as i64))
            }
            "raw" => Ok(ScriptValue::Str(latin1_from_bytes(&self.bytes()))),
            other => Err(native(format!(
                "gwe.save: writer has no method `{other}`"
            ))),
        }
    }
}

/// Native `gwe.save` reader: a bounds-checked cursor over one block.
pub(crate) struct ReaderHandle {
    data: Vec<u8>,
    pos: Mutex<usize>,
    max_string: usize,
}

impl ReaderHandle {
    pub(crate) fn new(data: Vec<u8>, max_string: usize) -> Self {
        Self {
            data,
            pos: Mutex::new(0),
            max_string,
        }
    }

    /// Bytes left unread.
    pub(crate) fn remaining(&self) -> usize {
        let pos = *self
            .pos
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        self.data.len().saturating_sub(pos)
    }

    fn with<T>(
        &self,
        method: &str,
        f: impl FnOnce(&mut Reader<'_>) -> Result<T, SaveError>,
    ) -> ScriptResult<T> {
        let mut pos = self.pos.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut reader = Reader::at(&self.data, *pos)
            .map_err(|error| native(format!("gwe.save: reader:{method}: {error}")))?;
        let value = f(&mut reader)
            .map_err(|error| native(format!("gwe.save: reader:{method}: {error}")))?;
        *pos = reader.position();
        Ok(value)
    }
}

impl ScriptObject for ReaderHandle {
    fn type_name(&self) -> &str {
        "GweSaveReader"
    }

    fn call_method(&self, name: &str, _args: &[ScriptValue]) -> ScriptResult<ScriptValue> {
        match name {
            "u8" => Ok(ScriptValue::Int(i64::from(self.with(name, |r| r.u8())?))),
            "i8" => Ok(ScriptValue::Int(i64::from(self.with(name, |r| r.i8())?))),
            "u16" => Ok(ScriptValue::Int(i64::from(self.with(name, |r| r.u16())?))),
            "i16" => Ok(ScriptValue::Int(i64::from(self.with(name, |r| r.i16())?))),
            "u32" => Ok(ScriptValue::Int(i64::from(self.with(name, |r| r.u32())?))),
            "i32" => Ok(ScriptValue::Int(i64::from(self.with(name, |r| r.i32())?))),
            "u64" => Ok(ScriptValue::Number(self.with(name, |r| r.u64())? as f64)),
            "i64" => Ok(ScriptValue::Int(self.with(name, |r| r.i64())?)),
            "u64str" => Ok(ScriptValue::Str(self.with(name, |r| r.u64())?.to_string())),
            "i64str" => Ok(ScriptValue::Str(self.with(name, |r| r.i64())?.to_string())),
            "f32" => Ok(ScriptValue::Number(f64::from(self.with(name, |r| r.f32())?))),
            "f64" => Ok(ScriptValue::Number(self.with(name, |r| r.f64())?)),
            "bool" => Ok(ScriptValue::Bool(self.with(name, |r| r.bool())?)),
            "utf8" => {
                let max = self.max_string;
                let text = self.with(name, |r| r.str_limited(max, "string").map(str::to_owned))?;
                Ok(ScriptValue::Str(text))
            }
            "bin" => {
                let max = self.max_string;
                let bytes = self.with(name, |r| r.bytes_limited(max, "bytes").map(<[u8]>::to_vec))?;
                Ok(ScriptValue::Str(latin1_from_bytes(&bytes)))
            }
            "vec2" => {
                let (x, y) = self.with(name, |r| r.vec2())?;
                Ok(ScriptValue::Table(vec![
                    (ScriptValue::Int(1), ScriptValue::Number(x)),
                    (ScriptValue::Int(2), ScriptValue::Number(y)),
                ]))
            }
            "vec3" => {
                let (x, y, z) = self.with(name, |r| r.vec3())?;
                Ok(ScriptValue::Table(vec![
                    (ScriptValue::Int(1), ScriptValue::Number(x)),
                    (ScriptValue::Int(2), ScriptValue::Number(y)),
                    (ScriptValue::Int(3), ScriptValue::Number(z)),
                ]))
            }
            "remaining" => Ok(ScriptValue::Int(self.remaining() as i64)),
            "eof" => Ok(ScriptValue::Bool(self.remaining() == 0)),
            other => Err(native(format!(
                "gwe.save: reader has no method `{other}`"
            ))),
        }
    }
}

/// Validates the stored limits shape (used by tests to keep the Lua and Rust
/// views of [`Limits`] in sync).
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn latin1_mapping_is_lossless() {
        let bytes: Vec<u8> = (0..=255u8).collect();
        let text = latin1_from_bytes(&bytes);
        assert!(text.chars().all(|c| u32::from(c) <= 0xFF));
        assert_eq!(bytes_from_latin1(&text).unwrap(), bytes);
        assert!(bytes_from_latin1("\u{100}").is_err());
        assert_eq!(latin1_from_bytes(b"abc\0"), "abc\0");
    }

    #[test]
    fn writer_handle_enforces_ranges_and_tracks_the_limit() {
        let handle = WriterHandle::new(8, 4);
        handle.call_method("u8", &[ScriptValue::Int(255)]).unwrap();
        handle.call_method("u8", &[ScriptValue::Int(0)]).unwrap();
        assert_eq!(handle.bytes(), vec![255, 0]);
        // Out of range: clear error, nothing written.
        let err = handle.call_method("u8", &[ScriptValue::Int(256)]).unwrap_err();
        assert!(err.to_string().contains("0..255"), "{err}");
        assert_eq!(handle.call_method("u8", &[]).unwrap_err().to_string().contains("missing"), true);
        assert!(handle.call_method("u16", &[ScriptValue::Number(1.5)]).is_err());
        assert!(handle.call_method("bool", &[ScriptValue::Int(1)]).is_err());
        assert!(handle.call_method("nope", &[]).is_err());
        assert_eq!(handle.bytes(), vec![255, 0]);
        // Writing past the limit fails and rolls back.
        let err = handle
            .call_method("f64", &[ScriptValue::Number(1.0)])
            .unwrap_err();
        assert!(err.to_string().contains("block size limit 8"), "{err}");
        assert_eq!(handle.bytes(), vec![255, 0]);
        // A write that fits after the rollback still works.
        handle.call_method("u32", &[ScriptValue::Int(7)]).unwrap();
        assert_eq!(handle.bytes().len(), 6);
        // String limit.
        let err = handle
            .call_method("utf8", &[ScriptValue::Str("12345".into())])
            .unwrap_err();
        assert!(err.to_string().contains("string is 5 bytes (limit 4)"), "{err}");
        // raw() returns the latin-1 text of the buffer.
        let raw = handle.call_method("raw", &[]).unwrap();
        assert_eq!(raw, ScriptValue::Str(latin1_from_bytes(&handle.bytes())));
    }

    #[test]
    fn reader_handle_is_bounds_checked_and_advances() {
        let mut w = Writer::new();
        w.u32(0xDEAD_BEEF);
        w.i64(-7);
        w.u64(u64::MAX);
        w.f32(1.5);
        w.bool(true);
        w.str("привет");
        w.bytes(&[0, 255]);
        w.vec2(1.0, 2.0);
        let bytes = w.into_vec();
        let handle = ReaderHandle::new(bytes.clone(), 1024);
        assert_eq!(handle.call_method("u32", &[]).unwrap(), ScriptValue::Int(0xDEAD_BEEF));
        assert_eq!(handle.call_method("i64str", &[]).unwrap(), ScriptValue::Str("-7".into()));
        assert_eq!(
            handle.call_method("u64str", &[]).unwrap(),
            ScriptValue::Str(u64::MAX.to_string())
        );
        // The numeric variants return Lua numbers (exact up to 2^53).
        let numeric = ReaderHandle::new(bytes, 1024);
        let _ = numeric.call_method("u32", &[]).unwrap();
        assert_eq!(numeric.call_method("i64", &[]).unwrap(), ScriptValue::Int(-7));
        assert_eq!(
            numeric.call_method("u64", &[]).unwrap(),
            ScriptValue::Number(u64::MAX as f64)
        );
        assert_eq!(handle.call_method("f32", &[]).unwrap(), ScriptValue::Number(1.5));
        assert_eq!(handle.call_method("bool", &[]).unwrap(), ScriptValue::Bool(true));
        assert_eq!(
            handle.call_method("utf8", &[]).unwrap(),
            ScriptValue::Str("привет".into())
        );
        assert_eq!(
            handle.call_method("bin", &[]).unwrap(),
            ScriptValue::Str(latin1_from_bytes(&[0, 255]))
        );
        let vec = handle.call_method("vec2", &[]).unwrap();
        assert_eq!(
            vec,
            ScriptValue::Table(vec![
                (ScriptValue::Int(1), ScriptValue::Number(1.0)),
                (ScriptValue::Int(2), ScriptValue::Number(2.0)),
            ])
        );
        assert_eq!(handle.call_method("eof", &[]).unwrap(), ScriptValue::Bool(true));
        assert_eq!(handle.call_method("remaining", &[]).unwrap(), ScriptValue::Int(0));
        // Reads past the end are Lua errors, not panics.
        let err = handle.call_method("u8", &[]).unwrap_err();
        assert!(err.to_string().contains("truncated"), "{err}");
        assert!(handle.call_method("vec3", &[]).is_err());
        // Invalid bool / invalid UTF-8 are rejected.
        let bad = ReaderHandle::new(vec![2], 16);
        assert!(bad.call_method("bool", &[]).unwrap_err().to_string().contains("boolean byte 2"));
        let mut w = Writer::new();
        w.u32(2);
        w.u8(0xFF);
        w.u8(0xFE);
        let bad = ReaderHandle::new(w.into_vec(), 16);
        assert!(bad.call_method("utf8", &[]).unwrap_err().to_string().contains("UTF-8"));
    }

    #[test]
    fn u64_i64_arguments_accept_exact_decimal_strings() {
        let handle = WriterHandle::new(64, 16);
        handle
            .call_method("u64", &[ScriptValue::Str("18446744073709551615".into())])
            .unwrap();
        handle
            .call_method("i64", &[ScriptValue::Str("-9223372036854775808".into())])
            .unwrap();
        let reader = ReaderHandle::new(handle.bytes(), 16);
        assert_eq!(
            reader.call_method("u64str", &[]).unwrap(),
            ScriptValue::Str("18446744073709551615".into())
        );
        assert_eq!(
            reader.call_method("i64str", &[]).unwrap(),
            ScriptValue::Str("-9223372036854775808".into())
        );
        // Numbers are accepted within range and rejected outside it.
        assert!(handle.call_method("u64", &[ScriptValue::Number(-1.0)]).is_err());
        assert!(handle
            .call_method("u64", &[ScriptValue::Number(18_446_744_073_709_551_616.0)])
            .is_err());
        assert!(handle
            .call_method("i64", &[ScriptValue::Number(9_223_372_036_854_775_808.0)])
            .is_err());
        assert!(handle
            .call_method("u64", &[ScriptValue::Str("nope".into())])
            .is_err());
        assert!(handle.call_method("u64", &[ScriptValue::Str("-1".into())]).is_err());
        // 2^60 is exact as a double and accepted.
        handle
            .call_method("u64", &[ScriptValue::Number(1_152_921_504_606_846_976.0)])
            .unwrap();
    }
}
