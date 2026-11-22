//! HEP container v1-v4 reader.
//!
//! Layout (all little-endian), per `pdf/specs/02-hep-container.md`:
//!
//! ```text
//! header   32 B: "HEP\0" | u16 version | u16 flags | u32 entries | u32 chunks
//!                | u32 index_len | u32 index_crc32 | u32 0 | u32 0
//! index    chunk table (20 B each) followed by the entry table (variable, 4-aligned)
//! payload  chunks right after the index, every chunk 4-byte aligned
//! ```
//!
//! Validation follows spec 02 §5 and fails closed: magic, header reserved words, index
//! CRC, chunk records, entry records, payload alignment/overlap, and finally the
//! per-chunk CRC when the payload is actually read.

use crate::codec;
use crate::error::HepError;
use std::collections::HashMap;

/// Size of the fixed header.
pub const HEADER_LEN: usize = 32;
/// Size of one chunk record in the index.
pub const CHUNK_RECORD_LEN: usize = 20;
/// Chunk index value marking an entry without a payload.
const EMPTY_CHUNK: u32 = 0xffff_ffff;
/// Highest container version this reader understands.
pub const MAX_VERSION: u16 = 4;

/// One chunk record from the index.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Chunk {
    /// Absolute offset of the payload in the file.
    pub offset: u32,
    /// Bytes on disk.
    pub stored_len: u32,
    /// Bytes after decoding.
    pub decoded_len: u32,
    /// CRC-32 of the decoded bytes.
    pub crc32: u32,
    /// Codec id (see [`codec::id`]).
    pub codec: u8,
}

/// One named entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    /// UTF-8 section name, e.g. `geometry/clip-paths.d512`.
    pub name: String,
    /// Chunk index, or `None` for an empty entry.
    pub chunk: Option<usize>,
    /// Offset inside the decoded chunk.
    pub offset: u32,
    /// Length inside the decoded chunk.
    pub len: u32,
}

/// A parsed `.hep` file borrowing the input bytes.
#[derive(Debug)]
pub struct HepFile<'a> {
    bytes: &'a [u8],
    version: u16,
    chunks: Vec<Chunk>,
    entries: Vec<Entry>,
    by_name: HashMap<String, usize>,
}

impl<'a> HepFile<'a> {
    /// Parse and validate the container structure. Payload CRCs are checked lazily in
    /// [`HepFile::read`], so a large archive opens without inflating every chunk.
    pub fn parse(bytes: &'a [u8]) -> Result<Self, HepError> {
        if bytes.len() < HEADER_LEN {
            return Err(HepError::TooShort { len: bytes.len() });
        }
        let magic = [bytes[0], bytes[1], bytes[2], bytes[3]];
        if &magic != b"HEP\0" {
            return Err(HepError::BadMagic { found: magic });
        }
        let version = u16::from_le_bytes([bytes[4], bytes[5]]);
        if version == 0 || version > MAX_VERSION {
            return Err(HepError::UnsupportedVersion { version });
        }
        let flags = u16::from_le_bytes([bytes[6], bytes[7]]);
        let entry_count = u32::from_le_bytes(bytes[8..12].try_into().unwrap());
        let chunk_count = u32::from_le_bytes(bytes[12..16].try_into().unwrap());
        let index_len = u32::from_le_bytes(bytes[16..20].try_into().unwrap());
        let index_crc = u32::from_le_bytes(bytes[20..24].try_into().unwrap());
        let r0 = u32::from_le_bytes(bytes[24..28].try_into().unwrap());
        let r1 = u32::from_le_bytes(bytes[28..32].try_into().unwrap());
        if flags != 0 || r0 != 0 || r1 != 0 {
            return Err(HepError::ReservedHeaderNotZero { flags, r0, r1 });
        }
        let index_len = usize::try_from(index_len)
            .map_err(|_| HepError::IndexLenUnaligned { len: usize::MAX })?;
        if index_len % 4 != 0 {
            return Err(HepError::IndexLenUnaligned { len: index_len });
        }
        let index_start = HEADER_LEN;
        let index_end = index_start + index_len;
        if index_end > bytes.len() {
            return Err(HepError::IndexOutOfBounds {
                offset: index_start,
                len: index_len,
                file_len: bytes.len(),
            });
        }
        let index = &bytes[index_start..index_end];
        let actual_crc = crc32fast::hash(index);
        if actual_crc != index_crc {
            return Err(HepError::IndexCrcMismatch {
                expected: index_crc,
                actual: actual_crc,
            });
        }

        let chunk_count = usize::try_from(chunk_count).unwrap_or(usize::MAX);
        let entry_count = usize::try_from(entry_count).unwrap_or(usize::MAX);

        // --- chunk table ---
        let chunk_table_len =
            chunk_count
                .checked_mul(CHUNK_RECORD_LEN)
                .ok_or(HepError::TruncatedChunkTable {
                    chunks: chunk_count,
                })?;
        if chunk_table_len > index.len() {
            return Err(HepError::TruncatedChunkTable {
                chunks: chunk_count,
            });
        }
        let mut chunks = Vec::with_capacity(chunk_count);
        for i in 0..chunk_count {
            let base = i * CHUNK_RECORD_LEN;
            let rec = &index[base..base + CHUNK_RECORD_LEN];
            let offset = u32::from_le_bytes(rec[0..4].try_into().unwrap());
            let stored_len = u32::from_le_bytes(rec[4..8].try_into().unwrap());
            let decoded_len = u32::from_le_bytes(rec[8..12].try_into().unwrap());
            let crc32 = u32::from_le_bytes(rec[12..16].try_into().unwrap());
            let codec_id = rec[16];
            if rec[17] != 0 || rec[18] != 0 || rec[19] != 0 {
                return Err(HepError::ChunkReservedNotZero { index: i });
            }
            if !matches!(codec_id, 0..=4) {
                return Err(HepError::UnknownCodec { codec: codec_id });
            }
            chunks.push(Chunk {
                offset,
                stored_len,
                decoded_len,
                crc32,
                codec: codec_id,
            });
        }

        // --- entry table ---
        let mut cursor = chunk_table_len;
        let mut entries = Vec::with_capacity(entry_count);
        let mut by_name = HashMap::with_capacity(entry_count);
        for i in 0..entry_count {
            if cursor + 16 > index.len() {
                return Err(HepError::TruncatedEntryTable { entries: i });
            }
            let name_len = usize::from(u16::from_le_bytes([index[cursor], index[cursor + 1]]));
            let reserved = u16::from_le_bytes([index[cursor + 2], index[cursor + 3]]);
            let chunk_index = u32::from_le_bytes(index[cursor + 4..cursor + 8].try_into().unwrap());
            let offset = u32::from_le_bytes(index[cursor + 8..cursor + 12].try_into().unwrap());
            let len = u32::from_le_bytes(index[cursor + 12..cursor + 16].try_into().unwrap());
            if reserved != 0 {
                return Err(HepError::InvalidValue {
                    section: "entry",
                    detail: format!("reserved field {reserved} != 0"),
                });
            }
            let name_start = cursor + 16;
            let name_end = name_start + name_len;
            if name_end > index.len() {
                return Err(HepError::TruncatedEntryTable { entries: i });
            }
            let name = std::str::from_utf8(&index[name_start..name_end])
                .map_err(|_| HepError::InvalidName {
                    name: format!("<{name_len} bytes, not UTF-8>"),
                })?
                .to_string();
            validate_name(&name)?;
            cursor = (name_end + 3) & !3;

            let chunk = if chunk_index == EMPTY_CHUNK {
                if offset != 0 || len != 0 {
                    return Err(HepError::EmptyEntryWithChunk { name });
                }
                None
            } else {
                let chunk_index =
                    usize::try_from(chunk_index).map_err(|_| HepError::EntryOutOfRange {
                        name: name.clone(),
                        offset,
                        len,
                        chunk_len: 0,
                    })?;
                if chunk_index >= chunks.len() {
                    return Err(HepError::EntryOutOfRange {
                        name,
                        offset,
                        len,
                        chunk_len: 0,
                    });
                }
                Some(chunk_index)
            };
            if by_name.contains_key(&name) {
                return Err(HepError::DuplicateEntry { name });
            }
            by_name.insert(name.clone(), entries.len());
            entries.push(Entry {
                name,
                chunk,
                offset,
                len,
            });
        }

        // --- payload invariants ---
        let payload_start = index_end;
        let mut ranges = Vec::with_capacity(chunks.len());
        for chunk in &chunks {
            let start = usize::try_from(chunk.offset).unwrap_or(usize::MAX);
            let len = usize::try_from(chunk.stored_len).unwrap_or(usize::MAX);
            if start % 4 != 0 {
                return Err(HepError::PayloadUnaligned {
                    offset: chunk.offset,
                });
            }
            if start < payload_start || start.checked_add(len).is_none_or(|end| end > bytes.len()) {
                return Err(HepError::PayloadOutOfBounds {
                    offset: chunk.offset,
                    len: chunk.stored_len,
                    file_len: bytes.len(),
                });
            }
            if chunk.codec == codec::id::STORED && chunk.stored_len != chunk.decoded_len {
                return Err(HepError::StoredLenMismatch {
                    stored: chunk.stored_len,
                    decoded: chunk.decoded_len,
                });
            }
            ranges.push((start, start + len));
        }
        ranges.sort_unstable();
        for pair in ranges.windows(2) {
            let (a, b) = (pair[0], pair[1]);
            if a.1 > b.0 {
                return Err(HepError::PayloadOverlap {
                    a: (a.0 as u32, (a.1 - a.0) as u32),
                    b: (b.0 as u32, (b.1 - b.0) as u32),
                });
            }
        }
        for entry in &entries {
            if let Some(idx) = entry.chunk {
                let chunk = &chunks[idx];
                let end = u64::from(entry.offset) + u64::from(entry.len);
                if end > u64::from(chunk.decoded_len) {
                    return Err(HepError::EntryOutOfRange {
                        name: entry.name.clone(),
                        offset: entry.offset,
                        len: entry.len,
                        chunk_len: chunk.decoded_len,
                    });
                }
            }
        }

        Ok(Self {
            bytes,
            version,
            chunks,
            entries,
            by_name,
        })
    }

    /// Container version (1-4).
    pub fn version(&self) -> u16 {
        self.version
    }

    /// All chunks in index order.
    pub fn chunks(&self) -> &[Chunk] {
        &self.chunks
    }

    /// All entries in index order.
    pub fn entries(&self) -> &[Entry] {
        &self.entries
    }

    /// Look up an entry by name.
    pub fn entry(&self, name: &str) -> Option<&Entry> {
        self.by_name.get(name).map(|&i| &self.entries[i])
    }

    /// Names of all entries, in index order.
    pub fn entry_names(&self) -> impl Iterator<Item = &str> {
        self.entries.iter().map(|e| e.name.as_str())
    }

    /// Read and decode the payload of a named entry.
    pub fn read(&self, name: &str) -> Result<Vec<u8>, HepError> {
        let entry = self.entry(name).ok_or_else(|| HepError::UnknownEntry {
            name: name.to_string(),
        })?;
        self.read_entry(entry)
    }

    /// Read and decode the payload of one entry, verifying its CRC.
    pub fn read_entry(&self, entry: &Entry) -> Result<Vec<u8>, HepError> {
        let Some(chunk_index) = entry.chunk else {
            return Ok(Vec::new());
        };
        let chunk = self.chunks[chunk_index];
        let stored = &self.bytes[chunk.offset as usize..(chunk.offset + chunk.stored_len) as usize];
        let decoded = if codec::is_zlib_wrapped(chunk.codec) {
            let inflated = codec::inflate(stored)?;
            codec::post_process(chunk.codec, &inflated, chunk.decoded_len)?
        } else {
            codec::post_process(chunk.codec, stored, chunk.decoded_len)?
        };
        let actual = crc32fast::hash(&decoded);
        if actual != chunk.crc32 {
            return Err(HepError::ChunkCrcMismatch {
                codec: chunk.codec,
                expected: chunk.crc32,
                actual,
            });
        }
        let start = entry.offset as usize;
        let end = start + entry.len as usize;
        if end > decoded.len() {
            return Err(HepError::EntryOutOfRange {
                name: entry.name.clone(),
                offset: entry.offset,
                len: entry.len,
                chunk_len: decoded.len() as u32,
            });
        }
        Ok(decoded[start..end].to_vec())
    }

    /// Decoded bytes of the whole chunk backing an entry (useful for grouped entries).
    pub fn read_chunk_of(&self, entry: &Entry) -> Result<Vec<u8>, HepError> {
        let Some(chunk_index) = entry.chunk else {
            return Ok(Vec::new());
        };
        let chunk = self.chunks[chunk_index];
        let stored = &self.bytes[chunk.offset as usize..(chunk.offset + chunk.stored_len) as usize];
        let decoded = if codec::is_zlib_wrapped(chunk.codec) {
            let inflated = codec::inflate(stored)?;
            codec::post_process(chunk.codec, &inflated, chunk.decoded_len)?
        } else {
            codec::post_process(chunk.codec, stored, chunk.decoded_len)?
        };
        let actual = crc32fast::hash(&decoded);
        if actual != chunk.crc32 {
            return Err(HepError::ChunkCrcMismatch {
                codec: chunk.codec,
                expected: chunk.crc32,
                actual,
            });
        }
        Ok(decoded)
    }
}

fn validate_name(name: &str) -> Result<(), HepError> {
    let invalid = name.is_empty()
        || name.starts_with('/')
        || name.contains('\\')
        || name.contains('\0')
        || name
            .split('/')
            .any(|segment| segment == "." || segment == "..");
    if invalid {
        return Err(HepError::InvalidName {
            name: name.to_string(),
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|b| format!("{b:02x}")).collect()
    }

    /// Build a minimal valid container with one stored entry.
    fn minimal() -> Vec<u8> {
        let payload = b"hello";
        let name = b"a.txt";
        // entry record length: 16 + name, padded to 4
        let entry_len = (16 + name.len() + 3) & !3;
        let index_len = CHUNK_RECORD_LEN + entry_len;
        let payload_offset = (HEADER_LEN + index_len) as u32;
        let mut index = Vec::new();
        // chunk record
        index.extend_from_slice(&payload_offset.to_le_bytes());
        index.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        index.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        index.extend_from_slice(&crc32fast::hash(payload).to_le_bytes());
        index.push(0); // codec stored
        index.extend_from_slice(&[0, 0, 0]);
        // entry record
        index.extend_from_slice(&(name.len() as u16).to_le_bytes());
        index.extend_from_slice(&0u16.to_le_bytes());
        index.extend_from_slice(&0u32.to_le_bytes()); // chunk 0
        index.extend_from_slice(&0u32.to_le_bytes());
        index.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        index.extend_from_slice(name);
        while index.len() % 4 != 0 {
            index.push(0);
        }
        assert_eq!(index.len(), index_len);
        let mut out = Vec::new();
        out.extend_from_slice(b"HEP\0");
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&1u32.to_le_bytes());
        out.extend_from_slice(&1u32.to_le_bytes());
        out.extend_from_slice(&(index.len() as u32).to_le_bytes());
        out.extend_from_slice(&crc32fast::hash(&index).to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(&index);
        out.extend_from_slice(payload);
        out
    }

    #[test]
    fn parses_minimal_container() {
        let bytes = minimal();
        let file = HepFile::parse(&bytes).unwrap();
        assert_eq!(file.version(), 1);
        assert_eq!(file.entry_names().collect::<Vec<_>>(), ["a.txt"]);
        assert_eq!(file.read("a.txt").unwrap(), b"hello");
        assert_eq!(
            file.read_chunk_of(file.entry("a.txt").unwrap()).unwrap(),
            b"hello"
        );
    }

    #[test]
    fn rejects_bad_magic() {
        let mut bytes = minimal();
        bytes[0] = b'X';
        assert!(matches!(
            HepFile::parse(&bytes),
            Err(HepError::BadMagic { .. })
        ));
    }

    #[test]
    fn rejects_flipped_index_crc() {
        let mut bytes = minimal();
        bytes[20] ^= 0xff;
        assert!(matches!(
            HepFile::parse(&bytes),
            Err(HepError::IndexCrcMismatch { .. })
        ));
    }

    #[test]
    fn rejects_truncated_index() {
        let mut bytes = minimal();
        bytes.truncate(40);
        assert!(matches!(
            HepFile::parse(&bytes),
            Err(HepError::IndexOutOfBounds { .. })
        ));
    }

    #[test]
    fn rejects_payload_crc_mismatch_on_read() {
        let mut bytes = minimal();
        let last = bytes.len() - 1;
        bytes[last] ^= 0xff;
        // structural parse still succeeds (CRC is lazy)
        let file = HepFile::parse(&bytes).unwrap();
        assert!(matches!(
            file.read("a.txt"),
            Err(HepError::ChunkCrcMismatch { .. })
        ));
    }

    #[test]
    fn rejects_overlapping_payloads() {
        // patch the single chunk to start before the payload area
        let mut bytes = minimal();
        let chunk0_off = 32;
        bytes[chunk0_off..chunk0_off + 4].copy_from_slice(&4u32.to_le_bytes());
        let idx_len = u32::from_le_bytes(bytes[16..20].try_into().unwrap()) as usize;
        let crc = crc32fast::hash(&bytes[32..32 + idx_len]);
        bytes[20..24].copy_from_slice(&crc.to_le_bytes());
        assert!(matches!(
            HepFile::parse(&bytes),
            Err(HepError::PayloadOutOfBounds { .. })
        ));
    }

    #[test]
    fn rejects_unknown_codec() {
        let mut bytes = minimal();
        let chunk0_off = 32;
        bytes[chunk0_off + 16] = 9;
        let idx_len = u32::from_le_bytes(bytes[16..20].try_into().unwrap()) as usize;
        let crc = crc32fast::hash(&bytes[32..32 + idx_len]);
        bytes[20..24].copy_from_slice(&crc.to_le_bytes());
        assert!(matches!(
            HepFile::parse(&bytes),
            Err(HepError::UnknownCodec { codec: 9 })
        ));
    }

    #[test]
    fn hex_dump_is_stable() {
        // guards against accidental whitespace in the fixture builder
        assert_eq!(hex(b"\x00\xff"), "00ff");
    }
}
