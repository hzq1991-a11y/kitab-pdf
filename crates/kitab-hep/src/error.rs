//! Errors produced while reading a HEP container.
//!
//! The variants mirror the rejection rules in `pdf/specs/02-hep-container.md` §5:
//! a HEP reader must fail closed on any structural doubt instead of guessing.

use std::fmt;

/// A structural or integrity error in a `.hep` file.
#[allow(missing_docs)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HepError {
    /// Fewer bytes than the 32-byte header.
    TooShort { len: usize },
    /// The first four bytes are not `HEP\0`.
    BadMagic { found: [u8; 4] },
    /// Container version outside `1..=4`.
    UnsupportedVersion { version: u16 },
    /// `flags`, or either reserved header word, is non-zero.
    ReservedHeaderNotZero { flags: u16, r0: u32, r1: u32 },
    /// The index length is not a multiple of 4.
    IndexLenUnaligned { len: usize },
    /// The index bytes do not match the CRC stored in the header.
    IndexCrcMismatch { expected: u32, actual: u32 },
    /// The header claims more index bytes than the file holds.
    IndexOutOfBounds {
        offset: usize,
        len: usize,
        file_len: usize,
    },
    /// The chunk table runs past the end of the index.
    TruncatedChunkTable { chunks: usize },
    /// The entry table runs past the end of the index.
    TruncatedEntryTable { entries: usize },
    /// A chunk record names a codec this reader does not implement.
    UnknownCodec { codec: u8 },
    /// One of the three reserved bytes in a chunk record is non-zero.
    ChunkReservedNotZero { index: usize },
    /// A payload starts before the index ends, or ends after the file does.
    PayloadOutOfBounds {
        offset: u32,
        len: u32,
        file_len: usize,
    },
    /// A payload does not start on a 4-byte boundary.
    PayloadUnaligned { offset: u32 },
    /// Two payloads overlap.
    PayloadOverlap { a: (u32, u32), b: (u32, u32) },
    /// A `stored` (codec 0) chunk declares different stored and decoded lengths.
    StoredLenMismatch { stored: u32, decoded: u32 },
    /// An entry points outside its chunk.
    EntryOutOfRange {
        name: String,
        offset: u32,
        len: u32,
        chunk_len: u32,
    },
    /// An entry has a zero length but the chunk index is not the empty marker.
    EmptyEntryWithChunk { name: String },
    /// Two entries share a name.
    DuplicateEntry { name: String },
    /// A name is empty, contains NUL or a backslash, or starts with `/`.
    InvalidName { name: String },
    /// The decoded payload length differs from the recorded one.
    DecodedLenMismatch { expected: u32, actual: usize },
    /// The decoded payload does not match its recorded CRC-32.
    ChunkCrcMismatch {
        codec: u8,
        expected: u32,
        actual: u32,
    },
    /// zlib inflation failed.
    Zlib { detail: String },
    /// The payload body does not match the codec's documented layout.
    CodecLayout { codec: u8, detail: String },
    /// A codec that is documented but not implemented yet.
    UnsupportedCodec { codec: u8 },
    /// The requested entry name does not exist.
    UnknownEntry { name: String },
    /// A section payload was decoded but is truncated relative to its declared counts.
    TruncatedSection {
        section: &'static str,
        offset: usize,
        len: usize,
    },
    /// A varint is longer than 5 bytes, has a non-canonical encoding, or overflows u32.
    BadVarint {
        section: &'static str,
        offset: usize,
    },
    /// A scene section has a value outside its documented domain.
    InvalidValue {
        section: &'static str,
        detail: String,
    },
    /// `manifest.json` is missing, not UTF-8, or not valid JSON.
    Manifest { detail: String },
}

impl fmt::Display for HepError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TooShort { len } => {
                write!(f, "file is {len} bytes, shorter than the 32-byte header")
            }
            Self::BadMagic { found } => write!(f, "bad magic {found:02x?}, expected b\"HEP\\0\""),
            Self::UnsupportedVersion { version } => {
                write!(f, "unsupported container version {version}")
            }
            Self::ReservedHeaderNotZero { flags, r0, r1 } => {
                write!(
                    f,
                    "reserved header fields must be zero (flags={flags}, r0={r0}, r1={r1})"
                )
            }
            Self::IndexLenUnaligned { len } => {
                write!(f, "index length {len} is not 4-byte aligned")
            }
            Self::IndexCrcMismatch { expected, actual } => {
                write!(
                    f,
                    "index CRC mismatch: header {expected:#010x}, computed {actual:#010x}"
                )
            }
            Self::IndexOutOfBounds {
                offset,
                len,
                file_len,
            } => {
                write!(
                    f,
                    "index {offset}..{} is outside a {file_len}-byte file",
                    offset + len
                )
            }
            Self::TruncatedChunkTable { chunks } => {
                write!(f, "chunk table for {chunks} chunks is truncated")
            }
            Self::TruncatedEntryTable { entries } => {
                write!(f, "entry table for {entries} entries is truncated")
            }
            Self::UnknownCodec { codec } => write!(f, "unknown chunk codec {codec}"),
            Self::ChunkReservedNotZero { index } => {
                write!(f, "chunk {index} has non-zero reserved bytes")
            }
            Self::PayloadOutOfBounds {
                offset,
                len,
                file_len,
            } => {
                write!(
                    f,
                    "payload {offset}..{} is outside a {file_len}-byte file",
                    u64::from(*offset) + u64::from(*len)
                )
            }
            Self::PayloadUnaligned { offset } => {
                write!(f, "payload offset {offset} is not 4-byte aligned")
            }
            Self::PayloadOverlap { a, b } => write!(f, "payloads {a:?} and {b:?} overlap"),
            Self::StoredLenMismatch { stored, decoded } => {
                write!(
                    f,
                    "stored chunk has stored_len {stored} != decoded_len {decoded}"
                )
            }
            Self::EntryOutOfRange {
                name,
                offset,
                len,
                chunk_len,
            } => {
                write!(
                    f,
                    "entry {name:?} range {offset}..{} exceeds its {chunk_len}-byte chunk",
                    offset + len
                )
            }
            Self::EmptyEntryWithChunk { name } => {
                write!(f, "entry {name:?} has zero length but a chunk index")
            }
            Self::DuplicateEntry { name } => write!(f, "duplicate entry name {name:?}"),
            Self::InvalidName { name } => write!(f, "invalid entry name {name:?}"),
            Self::DecodedLenMismatch { expected, actual } => {
                write!(f, "decoded {actual} bytes, chunk declares {expected}")
            }
            Self::ChunkCrcMismatch {
                codec,
                expected,
                actual,
            } => {
                write!(
                    f,
                    "chunk CRC mismatch (codec {codec}): recorded {expected:#010x}, computed {actual:#010x}"
                )
            }
            Self::Zlib { detail } => write!(f, "zlib inflation failed: {detail}"),
            Self::CodecLayout { codec, detail } => {
                write!(f, "codec {codec} payload is malformed: {detail}")
            }
            Self::UnsupportedCodec { codec } => write!(f, "codec {codec} is not implemented yet"),
            Self::UnknownEntry { name } => write!(f, "no entry named {name:?}"),
            Self::TruncatedSection {
                section,
                offset,
                len,
            } => {
                write!(f, "{section}: truncated at offset {offset} of {len} bytes")
            }
            Self::BadVarint { section, offset } => {
                write!(f, "{section}: bad varint at offset {offset}")
            }
            Self::InvalidValue { section, detail } => write!(f, "{section}: {detail}"),
            Self::Manifest { detail } => write!(f, "manifest.json: {detail}"),
        }
    }
}

impl std::error::Error for HepError {}
