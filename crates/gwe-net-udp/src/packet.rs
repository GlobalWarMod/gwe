//! Wire format: packet header, frames, encoding and decoding.
//!
//! See the crate docs for the byte layout. Decoding never panics on malformed input: every
//! structural problem is reported as a [`DecodeError`] and the datagram is counted as dropped.

use gwe_net::Channel;

use crate::config::{
    FRAGMENT_HEADER_EXTRA, FRAME_HEADER_LEN, MAX_DATAGRAM_LEN, MAX_FRAME_PAYLOAD, PACKET_HEADER_LEN,
    WIRE_MAGIC, WIRE_VERSION,
};

/// Frame flag: the frame carries one fragment of a larger message.
pub const FRAME_FLAG_FRAGMENTED: u8 = 0x01;
/// Maximum number of frames that can fit into a datagram (the frame header is 8 bytes).
pub const MAX_FRAMES_PER_PACKET: usize = (MAX_DATAGRAM_LEN - PACKET_HEADER_LEN) / FRAME_HEADER_LEN;

/// Packet kind stored in the low nibble of header byte 3.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PacketKind {
    /// Carries frames (`frame_count` frames follow the header).
    Data,
    /// Client → server handshake request.
    Connect,
    /// Server → client handshake response; the tail carries the assigned peer id (`u16` LE).
    ConnectAck,
    /// Idle keep-alive (no frames, refreshes the peer timeout).
    KeepAlive,
    /// Graceful disconnect (no frames).
    Disconnect,
}

impl PacketKind {
    /// Wire discriminant (`0..=4`).
    pub fn to_u8(self) -> u8 {
        match self {
            PacketKind::Data => 0,
            PacketKind::Connect => 1,
            PacketKind::ConnectAck => 2,
            PacketKind::KeepAlive => 3,
            PacketKind::Disconnect => 4,
        }
    }

    /// Parses a wire discriminant.
    pub fn from_u8(raw: u8) -> Option<Self> {
        match raw {
            0 => Some(PacketKind::Data),
            1 => Some(PacketKind::Connect),
            2 => Some(PacketKind::ConnectAck),
            3 => Some(PacketKind::KeepAlive),
            4 => Some(PacketKind::Disconnect),
            _ => None,
        }
    }
}

/// Decoded packet header (18 bytes on the wire).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Header {
    /// Packet kind.
    pub kind: PacketKind,
    /// Reserved header flags (high nibble of header byte 3; sent as `0`, ignored on decode).
    pub flags: u8,
    /// Per-direction datagram sequence number.
    pub seq: u32,
    /// Highest received sequence number from the remote side.
    pub ack: u32,
    /// Bit `i` is set when datagram `ack - 1 - i` was received (32-packet window).
    pub ack_bits: u32,
    /// Number of frames that follow the header (Data only).
    pub frame_count: u16,
}

/// One frame borrowed from a received datagram.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FrameSlice<'a> {
    /// Channel the frame belongs to.
    pub channel: Channel,
    /// Frame flags (`FRAME_FLAG_FRAGMENTED`).
    pub flags: u8,
    /// Per-channel message sequence number.
    pub message_id: u32,
    /// Fragment index (`0` when not fragmented).
    pub frag_index: u16,
    /// Fragment count (`1` when not fragmented).
    pub frag_count: u16,
    /// Payload bytes.
    pub payload: &'a [u8],
}

impl FrameSlice<'_> {
    /// `true` when the frame is one fragment of a larger message.
    pub fn is_fragmented(&self) -> bool {
        self.flags & FRAME_FLAG_FRAGMENTED != 0
    }
}

/// Result of a successful [`decode`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DecodedPacket<'a> {
    /// Parsed header.
    pub header: Header,
    /// Parsed frames (empty for non-Data packets).
    pub frames: Vec<FrameSlice<'a>>,
    /// Bytes after the frames (`ConnectAck`: assigned peer id, 2 bytes; otherwise empty).
    pub extra: &'a [u8],
}

/// Reason a datagram could not be parsed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DecodeError {
    /// Fewer bytes than the packet header.
    TooShort,
    /// The magic is not `GW`.
    BadMagic,
    /// The wire version differs from [`WIRE_VERSION`].
    UnsupportedVersion(u8),
    /// The kind nibble is not a known [`PacketKind`].
    UnknownKind(u8),
    /// The frame channel byte is not a known [`Channel`].
    BadChannel(u8),
    /// A frame has unknown flag bits.
    BadFrameFlags(u8),
    /// The frame count is impossible for the datagram or non-zero on a control packet.
    BadFrameCount,
    /// The fragment index/count pair is invalid (`count == 0` or `index >= count`).
    BadFragment,
    /// The datagram ends in the middle of a frame.
    Truncated,
    /// Extra bytes after a Data packet's frames.
    TrailingBytes,
}

/// Incrementally builds a Data packet up to [`MAX_DATAGRAM_LEN`] bytes.
pub struct PacketWriter {
    buf: Vec<u8>,
    frames: u16,
}

impl PacketWriter {
    /// Starts a new packet (the header is patched by [`PacketWriter::finish`]).
    pub fn new() -> Self {
        let mut buf = Vec::with_capacity(MAX_DATAGRAM_LEN);
        buf.resize(PACKET_HEADER_LEN, 0);
        Self { buf, frames: 0 }
    }

    /// Current packet length in bytes (header included).
    pub fn len(&self) -> usize {
        self.buf.len()
    }

    /// `true` when no frame has been added yet.
    #[cfg(test)]
    pub fn is_empty(&self) -> bool {
        self.frames == 0
    }

    /// Number of frames added so far.
    #[cfg(test)]
    pub fn frame_count(&self) -> u16 {
        self.frames
    }

    /// Appends one frame. The caller guarantees the result fits into [`MAX_DATAGRAM_LEN`].
    pub fn push_frame(&mut self, frame: &FrameSlice<'_>) {
        let fragmented = frame.is_fragmented();
        debug_assert!(
            self.buf.len() + frame_wire_len(frame.payload.len(), fragmented) <= MAX_DATAGRAM_LEN,
            "frame does not fit into the datagram budget"
        );
        self.buf.push(frame.channel.as_u8());
        self.buf.push(if fragmented { FRAME_FLAG_FRAGMENTED } else { 0 });
        self.buf.extend_from_slice(&frame.message_id.to_le_bytes());
        if fragmented {
            self.buf.extend_from_slice(&frame.frag_index.to_le_bytes());
            self.buf.extend_from_slice(&frame.frag_count.to_le_bytes());
        }
        self.buf
            .extend_from_slice(&(frame.payload.len() as u16).to_le_bytes());
        self.buf.extend_from_slice(frame.payload);
        self.frames += 1;
    }

    /// Patches the header and returns the datagram bytes.
    pub fn finish(mut self, kind: PacketKind, seq: u32, ack: u32, ack_bits: u32) -> Vec<u8> {
        write_header(&mut self.buf, kind, seq, ack, ack_bits, self.frames);
        self.buf
    }
}

impl Default for PacketWriter {
    fn default() -> Self {
        Self::new()
    }
}

/// Encodes a control packet (no frames) with an optional tail (`ConnectAck` peer id).
pub fn encode_control(
    kind: PacketKind,
    seq: u32,
    ack: u32,
    ack_bits: u32,
    extra: &[u8],
) -> Vec<u8> {
    let mut buf = Vec::with_capacity(PACKET_HEADER_LEN + extra.len());
    buf.resize(PACKET_HEADER_LEN, 0);
    write_header(&mut buf, kind, seq, ack, ack_bits, 0);
    buf.extend_from_slice(extra);
    buf
}

/// Wire size of a frame with `payload_len` payload bytes.
pub fn frame_wire_len(payload_len: usize, fragmented: bool) -> usize {
    FRAME_HEADER_LEN
        + if fragmented {
            FRAGMENT_HEADER_EXTRA
        } else {
            0
        }
        + payload_len
}

fn write_header(
    buf: &mut [u8],
    kind: PacketKind,
    seq: u32,
    ack: u32,
    ack_bits: u32,
    frame_count: u16,
) {
    buf[0..2].copy_from_slice(&WIRE_MAGIC);
    buf[2] = WIRE_VERSION;
    buf[3] = kind.to_u8() & 0x0F;
    buf[4..8].copy_from_slice(&seq.to_le_bytes());
    buf[8..12].copy_from_slice(&ack.to_le_bytes());
    buf[12..16].copy_from_slice(&ack_bits.to_le_bytes());
    buf[16..18].copy_from_slice(&frame_count.to_le_bytes());
}

/// Parses a datagram. Never panics; any structural problem is a [`DecodeError`].
pub fn decode(buf: &[u8]) -> Result<DecodedPacket<'_>, DecodeError> {
    if buf.len() < PACKET_HEADER_LEN {
        return Err(DecodeError::TooShort);
    }
    if buf[0..2] != WIRE_MAGIC {
        return Err(DecodeError::BadMagic);
    }
    if buf[2] != WIRE_VERSION {
        return Err(DecodeError::UnsupportedVersion(buf[2]));
    }
    let kind_byte = buf[3];
    let flags = kind_byte >> 4;
    let kind_raw = kind_byte & 0x0F;
    let kind = PacketKind::from_u8(kind_raw).ok_or(DecodeError::UnknownKind(kind_raw))?;
    let seq = read_u32(buf, 4);
    let ack = read_u32(buf, 8);
    let ack_bits = read_u32(buf, 12);
    let frame_count = u16::from_le_bytes([buf[16], buf[17]]);
    let header = Header {
        kind,
        flags,
        seq,
        ack,
        ack_bits,
        frame_count,
    };
    if kind != PacketKind::Data && frame_count != 0 {
        return Err(DecodeError::BadFrameCount);
    }
    if frame_count as usize > MAX_FRAMES_PER_PACKET {
        return Err(DecodeError::BadFrameCount);
    }
    let mut cursor = PACKET_HEADER_LEN;
    let mut frames = Vec::with_capacity(frame_count as usize);
    for _ in 0..frame_count {
        if cursor + FRAME_HEADER_LEN > buf.len() {
            return Err(DecodeError::Truncated);
        }
        let channel = Channel::from_u8(buf[cursor]).ok_or(DecodeError::BadChannel(buf[cursor]))?;
        let frame_flags = buf[cursor + 1];
        if frame_flags & !FRAME_FLAG_FRAGMENTED != 0 {
            return Err(DecodeError::BadFrameFlags(frame_flags));
        }
        let message_id = read_u32(buf, cursor + 2);
        cursor += 6;
        let fragmented = frame_flags & FRAME_FLAG_FRAGMENTED != 0;
        let (frag_index, frag_count) = if fragmented {
            if cursor + FRAGMENT_HEADER_EXTRA > buf.len() {
                return Err(DecodeError::Truncated);
            }
            let index = u16::from_le_bytes([buf[cursor], buf[cursor + 1]]);
            let count = u16::from_le_bytes([buf[cursor + 2], buf[cursor + 3]]);
            cursor += FRAGMENT_HEADER_EXTRA;
            if count == 0 || index >= count {
                return Err(DecodeError::BadFragment);
            }
            (index, count)
        } else {
            (0, 1)
        };
        if cursor + 2 > buf.len() {
            return Err(DecodeError::Truncated);
        }
        let len = u16::from_le_bytes([buf[cursor], buf[cursor + 1]]) as usize;
        cursor += 2;
        if cursor + len > buf.len() {
            return Err(DecodeError::Truncated);
        }
        if len > MAX_FRAME_PAYLOAD {
            return Err(DecodeError::Truncated);
        }
        let payload = &buf[cursor..cursor + len];
        cursor += len;
        frames.push(FrameSlice {
            channel,
            flags: frame_flags,
            message_id,
            frag_index,
            frag_count,
            payload,
        });
    }
    let extra = &buf[cursor..];
    if kind == PacketKind::Data && !extra.is_empty() {
        return Err(DecodeError::TrailingBytes);
    }
    Ok(DecodedPacket {
        header,
        frames,
        extra,
    })
}

fn read_u32(buf: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([buf[at], buf[at + 1], buf[at + 2], buf[at + 3]])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::MAX_FRAGMENT_PAYLOAD;

    fn frame<'a>(
        channel: Channel,
        message_id: u32,
        frag_index: u16,
        frag_count: u16,
        payload: &'a [u8],
    ) -> FrameSlice<'a> {
        FrameSlice {
            channel,
            flags: if frag_count > 1 {
                FRAME_FLAG_FRAGMENTED
            } else {
                0
            },
            message_id,
            frag_index,
            frag_count,
            payload,
        }
    }

    #[test]
    fn data_packet_roundtrip_with_multiple_frames() {
        let mut writer = PacketWriter::new();
        assert!(writer.is_empty());
        writer.push_frame(&frame(Channel::ReliableOrdered, 7, 0, 1, b"hello"));
        writer.push_frame(&frame(Channel::UnreliableSequenced, 9, 0, 1, b"world"));
        writer.push_frame(&frame(Channel::ReliableUnordered, 3, 1, 2, b"frag-one"));
        assert_eq!(writer.frame_count(), 3);
        let bytes = writer.finish(PacketKind::Data, 41, 40, 0x8000_0001);
        assert!(bytes.len() <= MAX_DATAGRAM_LEN);
        let decoded = decode(&bytes).unwrap();
        assert_eq!(decoded.header.kind, PacketKind::Data);
        assert_eq!(decoded.header.flags, 0);
        assert_eq!(decoded.header.seq, 41);
        assert_eq!(decoded.header.ack, 40);
        assert_eq!(decoded.header.ack_bits, 0x8000_0001);
        assert_eq!(decoded.header.frame_count, 3);
        assert_eq!(decoded.frames.len(), 3);
        assert_eq!(decoded.frames[0].channel, Channel::ReliableOrdered);
        assert_eq!(decoded.frames[0].message_id, 7);
        assert!(!decoded.frames[0].is_fragmented());
        assert_eq!(decoded.frames[0].frag_count, 1);
        assert_eq!(decoded.frames[0].payload, b"hello");
        assert_eq!(decoded.frames[1].channel, Channel::UnreliableSequenced);
        assert_eq!(decoded.frames[1].payload, b"world");
        assert_eq!(decoded.frames[2].channel, Channel::ReliableUnordered);
        assert!(decoded.frames[2].is_fragmented());
        assert_eq!(decoded.frames[2].frag_index, 1);
        assert_eq!(decoded.frames[2].frag_count, 2);
        assert_eq!(decoded.frames[2].payload, b"frag-one");
        assert!(decoded.extra.is_empty());
    }

    #[test]
    fn control_packets_roundtrip() {
        for kind in [
            PacketKind::Connect,
            PacketKind::ConnectAck,
            PacketKind::KeepAlive,
            PacketKind::Disconnect,
        ] {
            let extra: &[u8] = if kind == PacketKind::ConnectAck {
                &[5, 0]
            } else {
                &[]
            };
            let bytes = encode_control(kind, 12, 11, 0xFF, extra);
            let decoded = decode(&bytes).unwrap();
            assert_eq!(decoded.header.kind, kind);
            assert_eq!(decoded.header.seq, 12);
            assert_eq!(decoded.header.ack, 11);
            assert_eq!(decoded.header.ack_bits, 0xFF);
            assert_eq!(decoded.header.frame_count, 0);
            assert!(decoded.frames.is_empty());
            assert_eq!(decoded.extra, extra);
        }
    }

    #[test]
    fn maximum_fragment_fills_the_datagram_exactly() {
        let payload = vec![0xABu8; MAX_FRAGMENT_PAYLOAD];
        let mut writer = PacketWriter::new();
        writer.push_frame(&frame(Channel::ReliableOrdered, 1, 0, 2, &payload));
        let bytes = writer.finish(PacketKind::Data, 0, 0, 0);
        assert_eq!(bytes.len(), MAX_DATAGRAM_LEN);
        let decoded = decode(&bytes).unwrap();
        assert_eq!(decoded.frames[0].payload.len(), MAX_FRAGMENT_PAYLOAD);
    }

    #[test]
    fn malformed_inputs_are_rejected_without_panicking() {
        assert_eq!(decode(&[]), Err(DecodeError::TooShort));
        assert_eq!(decode(&[0u8; 17]), Err(DecodeError::TooShort));

        let valid = encode_control(PacketKind::KeepAlive, 1, 2, 3, &[]);
        let mut bad_magic = valid.clone();
        bad_magic[0] = b'X';
        assert_eq!(decode(&bad_magic), Err(DecodeError::BadMagic));

        let mut bad_version = valid.clone();
        bad_version[2] = 9;
        assert_eq!(decode(&bad_version), Err(DecodeError::UnsupportedVersion(9)));

        let mut bad_kind = valid.clone();
        bad_kind[3] = 9;
        assert_eq!(decode(&bad_kind), Err(DecodeError::UnknownKind(9)));

        let mut bad_count = valid.clone();
        bad_count[16..18].copy_from_slice(&1u16.to_le_bytes());
        assert_eq!(decode(&bad_count), Err(DecodeError::BadFrameCount));

        // Data packet whose only frame has an unknown channel.
        let mut data = PacketWriter::new();
        data.push_frame(&frame(Channel::Unreliable, 0, 0, 1, b"x"));
        let mut bytes = data.finish(PacketKind::Data, 0, 0, 0);
        bytes[PACKET_HEADER_LEN] = 9;
        assert_eq!(decode(&bytes), Err(DecodeError::BadChannel(9)));

        // Frame flags outside the known bit.
        let mut data = PacketWriter::new();
        data.push_frame(&frame(Channel::Unreliable, 0, 0, 1, b"x"));
        let mut bytes = data.finish(PacketKind::Data, 0, 0, 0);
        bytes[PACKET_HEADER_LEN + 1] = 0x80;
        assert_eq!(decode(&bytes), Err(DecodeError::BadFrameFlags(0x80)));

        // Truncated frame.
        let mut data = PacketWriter::new();
        data.push_frame(&frame(Channel::Unreliable, 0, 0, 1, b"payload"));
        let bytes = data.finish(PacketKind::Data, 0, 0, 0);
        assert_eq!(
            decode(&bytes[..bytes.len() - 2]),
            Err(DecodeError::Truncated)
        );

        // Trailing bytes after a Data packet.
        let mut data = PacketWriter::new();
        data.push_frame(&frame(Channel::Unreliable, 0, 0, 1, b"x"));
        let mut bytes = data.finish(PacketKind::Data, 0, 0, 0);
        bytes.push(0);
        assert_eq!(decode(&bytes), Err(DecodeError::TrailingBytes));

        // Fragment with index >= count.
        let mut data = PacketWriter::new();
        data.push_frame(&frame(Channel::ReliableOrdered, 0, 1, 2, b"x"));
        let mut bytes = data.finish(PacketKind::Data, 0, 0, 0);
        // frag_count sits right after frag_index in the frame header.
        let count_at = PACKET_HEADER_LEN + 8;
        bytes[count_at..count_at + 2].copy_from_slice(&1u16.to_le_bytes());
        assert_eq!(decode(&bytes), Err(DecodeError::BadFragment));

        // A huge frame count on a short buffer is rejected up front.
        let mut header_only = valid;
        header_only[3] = PacketKind::Data.to_u8();
        header_only[16..18].copy_from_slice(&60000u16.to_le_bytes());
        assert_eq!(decode(&header_only), Err(DecodeError::BadFrameCount));
    }

    #[test]
    fn frame_wire_len_matches_layout() {
        assert_eq!(frame_wire_len(0, false), FRAME_HEADER_LEN);
        assert_eq!(frame_wire_len(10, false), FRAME_HEADER_LEN + 10);
        assert_eq!(frame_wire_len(10, true), FRAME_HEADER_LEN + 4 + 10);
        assert_eq!(
            PACKET_HEADER_LEN + frame_wire_len(MAX_FRAME_PAYLOAD, false),
            MAX_DATAGRAM_LEN
        );
        assert_eq!(
            PACKET_HEADER_LEN + frame_wire_len(MAX_FRAGMENT_PAYLOAD, true),
            MAX_DATAGRAM_LEN
        );
    }
}
