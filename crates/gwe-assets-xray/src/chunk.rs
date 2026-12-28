//! X-Ray chunk container and little-endian binary reader helpers.
//!
//! Chunks are stored as `u32 id`, `u32 size`, `size` payload bytes. The high
//! bit of the id (`0x8000_0000`, `CFS_CompressMark`) marks an LZ-compressed
//! payload. The GlobalWar test content has no compressed chunks in OGF /
//! level containers, so compressed payloads are reported as an error (the
//! reader never panics on them).

use crate::error::{XrayError, XrayResult};

/// `CFS_CompressMark` from `xrCore/FS.h`: bit 31 of the chunk id.
pub const CHUNK_COMPRESSED: u32 = 0x8000_0000;

/// Description of one chunk inside a chunk stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChunkInfo {
    /// Chunk id with the compressed mark cleared.
    pub id: u32,
    /// Offset of the payload, relative to the start of the slice being parsed.
    pub offset: usize,
    /// Payload size in bytes.
    pub size: usize,
    /// The compressed mark was set on the id.
    pub compressed: bool,
}

impl std::fmt::Display for ChunkInfo {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "chunk 0x{:X} ({} bytes at {}{})",
            self.id,
            self.size,
            self.offset,
            if self.compressed { ", compressed" } else { "" }
        )
    }
}

impl ChunkInfo {
    /// End offset (exclusive) of the payload.
    pub fn end(&self) -> usize {
        self.offset + self.size
    }
}

/// Parse a stream of chunks (strict: a malformed tail is an error).
pub fn read_chunks(data: &[u8]) -> XrayResult<Vec<ChunkInfo>> {
    read_chunks_bounded(data, 1_048_576)
}

/// Strict chunk stream with a caller-specific cap on descriptor allocations.
pub fn read_chunks_bounded(data: &[u8], limit: usize) -> XrayResult<Vec<ChunkInfo>> {
    let mut out = Vec::new();
    let mut pos = 0usize;
    while pos < data.len() {
        if out.len() == limit {
            return Err(XrayError::invalid("chunk stream", format!("more than {limit} chunks")));
        }
        if data.len() - pos < 8 {
            return Err(XrayError::truncated("chunk header", 8, data.len() - pos));
        }
        let id_raw = u32::from_le_bytes(data[pos..pos + 4].try_into().unwrap());
        let size = u32::from_le_bytes(data[pos + 4..pos + 8].try_into().unwrap()) as usize;
        let id = id_raw & !CHUNK_COMPRESSED;
        let compressed = id_raw & CHUNK_COMPRESSED != 0;
        let data_off = pos + 8;
        if size > data.len() - data_off {
            return Err(XrayError::truncated("chunk payload", size, data.len() - data_off));
        }
        out.push(ChunkInfo {
            id,
            offset: data_off,
            size,
            compressed,
        });
        pos = data_off + size;
    }
    Ok(out)
}

/// Parse a chunk stream leniently: stops at the first malformed chunk and
/// returns the chunks read so far along with an optional error description.
pub fn read_chunks_lenient(data: &[u8]) -> (Vec<ChunkInfo>, Option<String>) {
    let mut out = Vec::new();
    let mut pos = 0usize;
    while pos < data.len() {
        if out.len() == 1_048_576 {
            return (out, Some("chunk descriptor limit exceeded".to_owned()));
        }
        if data.len() - pos < 8 {
            return (
                out,
                Some(format!(
                    "trailing {} bytes do not form a chunk header",
                    data.len() - pos
                )),
            );
        }
        let id_raw = u32::from_le_bytes(data[pos..pos + 4].try_into().unwrap());
        let size = u32::from_le_bytes(data[pos + 4..pos + 8].try_into().unwrap()) as usize;
        let id = id_raw & !CHUNK_COMPRESSED;
        let compressed = id_raw & CHUNK_COMPRESSED != 0;
        let data_off = pos + 8;
        if size > data.len() - data_off {
            return (
                out,
                Some(format!(
                    "chunk 0x{id:X} declares {size} bytes, only {} available",
                    data.len() - data_off
                )),
            );
        }
        out.push(ChunkInfo {
            id,
            offset: data_off,
            size,
            compressed,
        });
        pos = data_off + size;
    }
    (out, None)
}

/// Find the first chunk with `id` in a chunk stream.
pub fn find_chunk(data: &[u8], id: u32) -> Option<ChunkInfo> {
    let (chunks, _) = read_chunks_lenient(data);
    chunks.into_iter().find(|c| c.id == id)
}

/// Payload bytes of a chunk, refusing compressed payloads.
pub fn chunk_payload<'a>(data: &'a [u8], chunk: ChunkInfo, context: &'static str) -> XrayResult<&'a [u8]> {
    if chunk.compressed {
        return Err(XrayError::CompressedChunk {
            context,
            id: chunk.id,
        });
    }
    Ok(&data[chunk.offset..chunk.offset + chunk.size])
}

/// Find a chunk and return its payload.
pub fn chunk_data<'a>(data: &'a [u8], id: u32, context: &'static str) -> XrayResult<Option<&'a [u8]>> {
    match find_chunk(data, id) {
        Some(c) => Ok(Some(chunk_payload(data, c, context)?)),
        None => Ok(None),
    }
}

/// Simple little-endian cursor over a byte slice.
#[derive(Debug, Clone)]
pub struct Cursor<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> Cursor<'a> {
    pub fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }

    pub fn position(&self) -> usize {
        self.pos
    }

    pub fn remaining(&self) -> usize {
        self.data.len().saturating_sub(self.pos)
    }

    pub fn is_empty(&self) -> bool {
        self.remaining() == 0
    }

    pub fn data(&self) -> &'a [u8] {
        self.data
    }

    pub fn rest(&self) -> &'a [u8] {
        &self.data[self.pos.min(self.data.len())..]
    }

    pub fn seek(&mut self, pos: usize) {
        self.pos = pos.min(self.data.len());
    }

    pub fn skip(&mut self, n: usize) -> XrayResult<()> {
        if self.remaining() < n {
            return Err(XrayError::truncated("skip", n, self.remaining()));
        }
        self.pos += n;
        Ok(())
    }

    pub fn read_bytes(&mut self, n: usize) -> XrayResult<&'a [u8]> {
        if self.remaining() < n {
            return Err(XrayError::truncated("bytes", n, self.remaining()));
        }
        let out = &self.data[self.pos..self.pos + n];
        self.pos += n;
        Ok(out)
    }

    pub fn u8(&mut self) -> XrayResult<u8> {
        Ok(self.read_bytes(1)?[0])
    }

    pub fn u16(&mut self) -> XrayResult<u16> {
        Ok(u16::from_le_bytes(self.read_bytes(2)?.try_into().unwrap()))
    }

    pub fn u32(&mut self) -> XrayResult<u32> {
        Ok(u32::from_le_bytes(self.read_bytes(4)?.try_into().unwrap()))
    }

    pub fn i32(&mut self) -> XrayResult<i32> {
        Ok(i32::from_le_bytes(self.read_bytes(4)?.try_into().unwrap()))
    }

    pub fn u64(&mut self) -> XrayResult<u64> {
        Ok(u64::from_le_bytes(self.read_bytes(8)?.try_into().unwrap()))
    }

    pub fn f32(&mut self) -> XrayResult<f32> {
        Ok(f32::from_le_bytes(self.read_bytes(4)?.try_into().unwrap()))
    }

    pub fn vec3(&mut self) -> XrayResult<[f32; 3]> {
        Ok([self.f32()?, self.f32()?, self.f32()?])
    }

    pub fn vec4(&mut self) -> XrayResult<[f32; 4]> {
        Ok([self.f32()?, self.f32()?, self.f32()?, self.f32()?])
    }

    /// Read a NUL-terminated string (Z-string).
    pub fn string_z(&mut self) -> XrayResult<String> {
        let start = self.pos;
        let Some(rel) = self.data[start..].iter().position(|&b| b == 0) else {
            return Err(XrayError::invalid("string_z", "missing NUL terminator"));
        };
        let bytes = &self.data[start..start + rel];
        self.pos = start + rel + 1;
        Ok(bytes_to_string(bytes))
    }

    /// Read a text line the way `IReader::r_string` does: up to `'\n'` (a
    /// trailing `'\r'` is dropped), up to a NUL terminator, or to the end of
    /// the buffer. Motion mark names (`motion_marks::Load`) are stored this
    /// way — `Left foot\r\n` — while the other names are Z-strings.
    pub fn string_line(&mut self) -> XrayResult<String> {
        let start = self.pos;
        let next_lf = self.data[start..].iter().position(|&b| b == b'\n');
        let next_nul = self.data[start..].iter().position(|&b| b == 0);
        match (next_lf, next_nul) {
            (Some(lf), Some(nul)) if nul < lf => {
                self.pos = start + nul + 1;
                Ok(bytes_to_string(&self.data[start..start + nul]))
            }
            (Some(lf), _) => {
                let mut end = start + lf;
                if end > start && self.data[end - 1] == b'\r' {
                    end -= 1;
                }
                self.pos = start + lf + 1;
                Ok(bytes_to_string(&self.data[start..end]))
            }
            (None, Some(nul)) => {
                self.pos = start + nul + 1;
                Ok(bytes_to_string(&self.data[start..start + nul]))
            }
            (None, None) => {
                self.pos = self.data.len();
                Ok(bytes_to_string(&self.data[start..]))
            }
        }
    }
}

/// Decode a name/value byte string (UTF-8 when valid, latin-1 fallback).
pub fn bytes_to_string(bytes: &[u8]) -> String {
    match std::str::from_utf8(bytes) {
        Ok(s) => s.to_owned(),
        Err(_) => bytes.iter().map(|&b| b as char).collect(),
    }
}
