//! Bounds-checked little-endian readers for HEP section payloads.
//!
//! Every HEP section starts with counts and lengths, so a hostile file can make any
//! offset point out of bounds. All reads go through [`Reader`] and return
//! [`HepError::TruncatedSection`] instead of panicking (spec 02 §5, spec 03 §9).

use crate::error::HepError;

/// A cursor over one decoded section payload.
#[derive(Debug, Clone)]
pub struct Reader<'a> {
    buf: &'a [u8],
    pos: usize,
    section: &'static str,
}

impl<'a> Reader<'a> {
    /// Start reading `buf`, tagging errors with `section`.
    pub fn new(buf: &'a [u8], section: &'static str) -> Self {
        Self {
            buf,
            pos: 0,
            section,
        }
    }

    /// Current offset.
    pub fn pos(&self) -> usize {
        self.pos
    }

    /// Remaining byte count.
    pub fn remaining(&self) -> usize {
        self.buf.len() - self.pos
    }

    /// Total length of the section.
    pub fn len(&self) -> usize {
        self.buf.len()
    }

    /// Whether the section is empty.
    pub fn is_empty(&self) -> bool {
        self.buf.is_empty()
    }

    fn truncated(&self) -> HepError {
        HepError::TruncatedSection {
            section: self.section,
            offset: self.pos,
            len: self.buf.len(),
        }
    }

    /// Read one byte.
    pub fn u8(&mut self) -> Result<u8, HepError> {
        let byte = *self.buf.get(self.pos).ok_or_else(|| self.truncated())?;
        self.pos += 1;
        Ok(byte)
    }

    /// Read a little-endian `u32`.
    pub fn u32(&mut self) -> Result<u32, HepError> {
        let bytes = self.bytes(4)?;
        Ok(u32::from_le_bytes(bytes.try_into().unwrap()))
    }

    /// Read a little-endian `f32`.
    pub fn f32(&mut self) -> Result<f32, HepError> {
        let bytes = self.bytes(4)?;
        Ok(f32::from_le_bytes(bytes.try_into().unwrap()))
    }

    /// Read a little-endian `f64`.
    pub fn f64(&mut self) -> Result<f64, HepError> {
        let bytes = self.bytes(8)?;
        Ok(f64::from_le_bytes(bytes.try_into().unwrap()))
    }

    /// Borrow `n` bytes.
    pub fn bytes(&mut self, n: usize) -> Result<&'a [u8], HepError> {
        let end = self.pos.checked_add(n).ok_or_else(|| self.truncated())?;
        let slice = self
            .buf
            .get(self.pos..end)
            .ok_or_else(|| self.truncated())?;
        self.pos = end;
        Ok(slice)
    }

    /// Read an unsigned LEB128 value that must fit in `u32`.
    pub fn varint(&mut self) -> Result<u32, HepError> {
        let start = self.pos;
        let (value, used) =
            crate::codec::read_varint(self.buf, self.pos).ok_or(HepError::BadVarint {
                section: self.section,
                offset: start,
            })?;
        self.pos += used;
        u32::try_from(value).map_err(|_| HepError::BadVarint {
            section: self.section,
            offset: start,
        })
    }

    /// Read a zigzag-encoded signed value.
    pub fn zigzag(&mut self) -> Result<i64, HepError> {
        let value = i64::from(self.varint()?);
        Ok((value >> 1) ^ -(value & 1))
    }

    /// Fail if any byte remains.
    pub fn expect_end(&self) -> Result<(), HepError> {
        if self.pos == self.buf.len() {
            Ok(())
        } else {
            Err(HepError::InvalidValue {
                section: self.section,
                detail: format!("{} trailing bytes after the last record", self.remaining()),
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_scalars_and_reports_overrun() {
        let mut r = Reader::new(&[1, 2, 3, 4, 5], "t");
        assert_eq!(r.u8().unwrap(), 1);
        assert_eq!(r.u32().unwrap(), 0x0504_0302);
        assert!(matches!(r.u8(), Err(HepError::TruncatedSection { .. })));
    }

    #[test]
    fn zigzag_roundtrip() {
        // 0->0, 1->-1, 2->1, 3->-2
        let buf = [0u8, 1, 2, 3];
        let mut r = Reader::new(&buf, "t");
        assert_eq!(r.zigzag().unwrap(), 0);
        assert_eq!(r.zigzag().unwrap(), -1);
        assert_eq!(r.zigzag().unwrap(), 1);
        assert_eq!(r.zigzag().unwrap(), -2);
    }

    #[test]
    fn expect_end_flags_trailing_bytes() {
        let mut r = Reader::new(&[1, 2], "t");
        r.u8().unwrap();
        assert!(matches!(r.expect_end(), Err(HepError::InvalidValue { .. })));
    }
}
