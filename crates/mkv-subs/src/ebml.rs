//! Low-level streaming EBML reader with buffered zero-allocation skipping.

use crate::MkvError;
use std::io::{Read, Seek, SeekFrom};

/// Matroska / EBML element IDs used by the subtitle extractor.
pub mod id {
    pub const EBML: u32 = 0x1A45_DFA3;
    pub const VOID: u32 = 0xEC;
    pub const CRC32: u32 = 0xBF;
    pub const SEGMENT: u32 = 0x1853_8067;

    // Top-level Segment children
    pub const SEEK_HEAD: u32 = 0x114D_9B74;
    pub const INFO: u32 = 0x1549_A966;
    pub const TRACKS: u32 = 0x1654_AE6B;
    pub const CLUSTER: u32 = 0x1F43_B675;
    pub const CUES: u32 = 0x1C53_BB6B;
    pub const ATTACHMENTS: u32 = 0x1941_A469;
    pub const CHAPTERS: u32 = 0x1043_A770;
    pub const TAGS: u32 = 0x1254_C367;

    // SeekHead
    pub const SEEK: u32 = 0x4DBB;
    pub const SEEK_ID: u32 = 0x53AB;
    pub const SEEK_POSITION: u32 = 0x53AC;

    // Info
    pub const TIMESTAMP_SCALE: u32 = 0x002A_D7B1;

    // Tracks
    pub const TRACK_ENTRY: u32 = 0xAE;
    pub const TRACK_NUMBER: u32 = 0xD7;
    pub const TRACK_TYPE: u32 = 0x83;
    pub const FLAG_DEFAULT: u32 = 0x88;
    pub const FLAG_FORCED: u32 = 0x55AA;
    pub const DEFAULT_DURATION: u32 = 0x0023_E383;
    pub const NAME: u32 = 0x536E;
    pub const LANGUAGE: u32 = 0x22_B59C;
    pub const LANGUAGE_BCP47: u32 = 0x22_B59D;
    pub const CODEC_ID: u32 = 0x86;
    pub const CODEC_PRIVATE: u32 = 0x63A2;
    pub const CONTENT_ENCODINGS: u32 = 0x6D80;
    pub const CONTENT_ENCODING: u32 = 0x6240;
    pub const CONTENT_ENCODING_ORDER: u32 = 0x5031;
    pub const CONTENT_ENCODING_SCOPE: u32 = 0x5032;
    pub const CONTENT_ENCODING_TYPE: u32 = 0x5033;
    pub const CONTENT_COMPRESSION: u32 = 0x5034;
    pub const CONTENT_COMP_ALGO: u32 = 0x4254;
    pub const CONTENT_COMP_SETTINGS: u32 = 0x4255;

    // Cluster
    pub const CLUSTER_TIMESTAMP: u32 = 0xE7;
    pub const SIMPLE_BLOCK: u32 = 0xA3;
    pub const BLOCK_GROUP: u32 = 0xA0;
    pub const BLOCK: u32 = 0xA1;
    pub const BLOCK_DURATION: u32 = 0x9B;

    // Cues
    pub const CUE_POINT: u32 = 0xBB;
    pub const CUE_TRACK_POSITIONS: u32 = 0xB7;
    pub const CUE_TRACK: u32 = 0xF7;
    pub const CUE_CLUSTER_POSITION: u32 = 0xF1;
}

/// Returns `true` if `element_id` is a top-level Matroska `Segment` child (used to detect the end
/// of unknown-size clusters).
#[must_use]
pub const fn is_segment_top_level_id(element_id: u32) -> bool {
    matches!(
        element_id,
        id::EBML
            | id::SEGMENT
            | id::SEEK_HEAD
            | id::INFO
            | id::TRACKS
            | id::CLUSTER
            | id::CUES
            | id::ATTACHMENTS
            | id::CHAPTERS
            | id::TAGS
    )
}

/// Decoded EBML element header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ElementHeader {
    /// Raw EBML element ID (including VINT marker bits, matching Matroska spec constants).
    pub id: u32,
    /// Data payload size (`None` means unknown/streaming size).
    pub size: Option<u64>,
    /// Byte offset where this element's header started.
    pub header_pos: u64,
    /// Byte offset where this element's data payload begins.
    pub data_pos: u64,
}

impl ElementHeader {
    /// Byte offset immediately after this element's payload, or `None` if unknown-size.
    #[must_use]
    pub fn end_pos(self) -> Option<u64> {
        self.size.and_then(|s| self.data_pos.checked_add(s))
    }
}

const BUF_CAP: usize = 4096;
/// Small refill window used immediately after a buffer-invalidating seek so skip-heavy streams
/// (e.g. 64 KiB video frames) do not copy 4 KiB just to inspect a 4-byte block header + track VINT.
const POST_SEEK_REFILL: usize = 128;

/// Buffered streaming EBML reader tracking exact byte position and stream length.
///
/// Uses an inline stack buffer (zero heap allocation on construction) with adaptive post-seek
/// refill sizing: sequential reads fill up to 4 KiB at a time, while reads immediately after a
/// buffer-invalidating seek refill only 128 bytes and ramp back to 4 KiB as soon as the small
/// window is consumed sequentially.
pub(crate) struct EbmlReader<R: Read + Seek> {
    inner: R,
    buf: [u8; BUF_CAP],
    buf_pos: usize,
    buf_len: usize,
    refill_cap: usize,
    start_pos: u64,
    pos: u64,
    len: u64,
}

impl<R: Read + Seek> EbmlReader<R> {
    /// Wraps `reader` with an inline 4 KiB buffer and records its starting offset and total byte length.
    ///
    /// # Errors
    /// Returns [`MkvError`] if seeking or determining stream length fails.
    pub fn new(mut reader: R) -> Result<Self, MkvError> {
        let start_pos = reader.stream_position()?;
        let len = reader.seek(SeekFrom::End(0))?;
        let pos = reader.seek(SeekFrom::Start(start_pos))?;
        Ok(Self {
            inner: reader,
            buf: [0u8; BUF_CAP],
            buf_pos: 0,
            buf_len: 0,
            refill_cap: BUF_CAP,
            start_pos,
            pos,
            len,
        })
    }

    /// Initial stream position when `EbmlReader` was constructed.
    #[inline]
    #[must_use]
    pub const fn start_pos(&self) -> u64 {
        self.start_pos
    }

    /// Current stream position in bytes.
    #[inline]
    #[must_use]
    pub const fn pos(&self) -> u64 {
        self.pos
    }

    /// Total byte length of the underlying stream.
    #[inline]
    #[must_use]
    pub const fn len(&self) -> u64 {
        self.len
    }

    #[inline]
    fn buffered(&self) -> &[u8] {
        &self.buf[self.buf_pos..self.buf_len]
    }

    #[inline]
    fn fill_buf(&mut self) -> Result<&[u8], MkvError> {
        if self.buf_pos >= self.buf_len {
            let cap = self.refill_cap;
            let n = self.inner.read(&mut self.buf[..cap])?;
            self.buf_pos = 0;
            self.buf_len = n;
            // If we read sequentially through the small post-seek window, ramp back up to 4 KiB.
            if cap < BUF_CAP {
                self.refill_cap = (cap * 4).min(BUF_CAP);
            }
        }
        Ok(&self.buf[self.buf_pos..self.buf_len])
    }

    /// Seeks to absolute byte offset `target`.
    ///
    /// # Errors
    /// Returns [`MkvError`] on I/O failure.
    #[inline]
    pub fn seek_to(&mut self, target: u64) -> Result<(), MkvError> {
        if target == self.pos {
            return Ok(());
        }
        if target > self.pos {
            let forward = target - self.pos;
            let avail = (self.buf_len - self.buf_pos) as u64;
            if forward <= avail {
                self.buf_pos += usize::try_from(forward).unwrap_or(0);
                self.pos = target;
                return Ok(());
            }
        } else {
            let backward = self.pos - target;
            if backward <= self.buf_pos as u64 {
                self.buf_pos -= usize::try_from(backward).unwrap_or(0);
                self.pos = target;
                return Ok(());
            }
        }
        self.buf_pos = 0;
        self.buf_len = 0;
        self.refill_cap = POST_SEEK_REFILL;
        self.inner.seek(SeekFrom::Start(target))?;
        self.pos = target;
        Ok(())
    }

    /// Skips `count` bytes forward without reading or allocating payload buffers.
    ///
    /// # Errors
    /// Returns [`MkvError`] on I/O failure or unexpected EOF.
    #[inline]
    pub fn skip(&mut self, count: u64) -> Result<(), MkvError> {
        if count == 0 {
            return Ok(());
        }
        let target = self.pos.checked_add(count).ok_or_else(|| {
            MkvError::MalformedEbml(format!("EBML skip overflow by {count} bytes"))
        })?;
        if target > self.len {
            return Err(MkvError::MalformedEbml(format!(
                "EBML skip of {count} bytes at offset {} exceeds stream length {}",
                self.pos, self.len
            )));
        }
        let avail = (self.buf_len - self.buf_pos) as u64;
        if count <= avail {
            self.buf_pos += usize::try_from(count).unwrap_or(0);
            self.pos = target;
            return Ok(());
        }
        self.buf_pos = 0;
        self.buf_len = 0;
        self.refill_cap = POST_SEEK_REFILL;
        self.inner.seek(SeekFrom::Start(target))?;
        self.pos = target;
        Ok(())
    }

    /// Reads exactly `buf.len()` bytes.
    ///
    /// # Errors
    /// Returns [`MkvError`] on I/O failure or unexpected EOF.
    #[inline]
    pub fn read_exact(&mut self, mut dst: &mut [u8]) -> Result<(), MkvError> {
        let avail = self.buf_len - self.buf_pos;
        if dst.len() <= avail {
            dst.copy_from_slice(&self.buf[self.buf_pos..self.buf_pos + dst.len()]);
            self.buf_pos += dst.len();
            self.pos = self.pos.saturating_add(dst.len() as u64);
            return Ok(());
        }
        let total = dst.len() as u64;
        if avail > 0 {
            dst[..avail].copy_from_slice(&self.buf[self.buf_pos..self.buf_len]);
            dst = &mut dst[avail..];
            self.buf_pos = 0;
            self.buf_len = 0;
        }
        if dst.len() >= BUF_CAP {
            self.inner.read_exact(dst)?;
            self.pos = self.pos.saturating_add(total);
            return Ok(());
        }
        while !dst.is_empty() {
            let chunk = self.fill_buf()?;
            if chunk.is_empty() {
                return Err(MkvError::Io(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "unexpected EOF reading EBML bytes",
                )));
            }
            let take = dst.len().min(chunk.len());
            dst[..take].copy_from_slice(&chunk[..take]);
            self.buf_pos += take;
            dst = &mut dst[take..];
        }
        self.pos = self.pos.saturating_add(total);
        Ok(())
    }

    /// Reads an EBML element header (ID + VINT size), returning `Ok(None)` at EOF or `limit`.
    ///
    /// # Errors
    /// Returns [`MkvError`] on malformed EBML element headers or I/O failure.
    #[inline]
    pub fn read_header(&mut self, limit: u64) -> Result<Option<ElementHeader>, MkvError> {
        if self.pos >= limit || self.pos >= self.len {
            return Ok(None);
        }
        let header_pos = self.pos;

        // Fast path: decode both 1..4-byte Element ID and 1..8-byte VINT size from the inline buffer.
        if self.buf_pos >= self.buf_len {
            let _ = self.fill_buf()?;
        }
        let avail = self.buffered();
        if avail.is_empty() {
            return Ok(None);
        }
        let id_first = avail[0];
        if id_first >= 0x80 && avail.len() >= 2 {
            let sz_first = avail[1];
            if sz_first >= 0x80 {
                let vint_data = id_first & 0x7f;
                if vint_data == 0 || vint_data == 0x7f {
                    return Err(MkvError::MalformedEbml(format!(
                        "reserved RFC 8794 EBML element ID 0x{id_first:X} at offset {header_pos}"
                    )));
                }
                let val = sz_first & 0x7f;
                let size = (val != 0x7f).then_some(u64::from(val));
                self.buf_pos += 2;
                let data_pos = header_pos + 2;
                self.pos = data_pos;
                if data_pos > limit {
                    return Err(MkvError::MalformedEbml(format!(
                        "EBML element header at offset {header_pos} exceeds parent limit {limit}"
                    )));
                }
                return Ok(Some(ElementHeader {
                    id: u32::from(id_first),
                    size,
                    header_pos,
                    data_pos,
                }));
            }
        }
        let id_lz = id_first.leading_zeros();
        if id_lz > 3 {
            return Err(MkvError::MalformedEbml(format!(
                "invalid EBML element ID leading byte 0x{id_first:02X} at offset {header_pos}"
            )));
        }
        let id_len = (id_lz as usize) + 1;
        if avail.len() > id_len {
            let sz_first = avail[id_len];
            let sz_lz = sz_first.leading_zeros();
            if sz_lz > 7 {
                return Err(MkvError::MalformedEbml(format!(
                    "invalid VINT byte 0x00 at offset {}",
                    header_pos + id_len as u64
                )));
            }
            let sz_len = (sz_lz as usize) + 1;
            let total_len = id_len + sz_len;
            if avail.len() >= total_len {
                let mut id = u32::from(id_first);
                for &b in &avail[1..id_len] {
                    id = (id << 8) | u32::from(b);
                }
                let data_mask = (1u32 << (7 * id_len)) - 1;
                let vint_data = id & data_mask;
                if vint_data == 0 || vint_data == data_mask {
                    return Err(MkvError::MalformedEbml(format!(
                        "reserved RFC 8794 EBML element ID 0x{id:X} at offset {header_pos}"
                    )));
                }

                let mask = if sz_lz == 7 {
                    0u8
                } else {
                    (1u8 << (7 - sz_lz)) - 1
                };
                let mut val = u64::from(sz_first & mask);
                for &b in &avail[id_len + 1..total_len] {
                    val = (val << 8) | u64::from(b);
                }
                let all_ones = (1u64 << (7 * sz_len)) - 1;
                let size = (val != all_ones).then_some(val);

                self.buf_pos += total_len;
                let data_pos = header_pos + total_len as u64;
                self.pos = data_pos;
                if data_pos > limit {
                    return Err(MkvError::MalformedEbml(format!(
                        "EBML element header at offset {header_pos} exceeds parent limit {limit}"
                    )));
                }
                return Ok(Some(ElementHeader {
                    id,
                    size,
                    header_pos,
                    data_pos,
                }));
            }
        }

        // Slow path: header straddles buffer boundary or EOF.
        self.read_header_slow(header_pos, limit)
    }

    #[cold]
    fn read_header_slow(
        &mut self,
        header_pos: u64,
        limit: u64,
    ) -> Result<Option<ElementHeader>, MkvError> {
        let Some(id) = self.read_element_id()? else {
            return Ok(None);
        };
        let size = self.read_vint_size()?;
        let data_pos = self.pos;
        if data_pos > limit {
            return Err(MkvError::MalformedEbml(format!(
                "EBML element header at offset {header_pos} exceeds parent limit {limit}"
            )));
        }
        Ok(Some(ElementHeader {
            id,
            size,
            header_pos,
            data_pos,
        }))
    }

    /// Reads a 1-to-4 byte EBML Element ID (keeping marker bits), rejecting RFC 8794 reserved
    /// all-zero or all-one `VINT_DATA` values.
    ///
    /// # Errors
    /// Returns [`MkvError`] on invalid EBML VINT ID or I/O failure.
    pub fn read_element_id(&mut self) -> Result<Option<u32>, MkvError> {
        if self.pos >= self.len {
            return Ok(None);
        }
        let avail = self.fill_buf()?;
        if avail.is_empty() {
            return Ok(None);
        }
        let first = avail[0];
        let leading_zeros = first.leading_zeros();
        if leading_zeros > 3 {
            return Err(MkvError::MalformedEbml(format!(
                "invalid EBML element ID leading byte 0x{first:02X} at offset {}",
                self.pos
            )));
        }
        let extra = leading_zeros as usize;
        let total_len = extra + 1;
        let id = if avail.len() >= total_len {
            let mut id = u32::from(first);
            for &b in &avail[1..total_len] {
                id = (id << 8) | u32::from(b);
            }
            self.buf_pos += total_len;
            self.pos += total_len as u64;
            id
        } else {
            let mut id = u32::from(first);
            self.buf_pos += 1;
            self.pos += 1;
            if extra > 0 {
                let mut rest = [0u8; 3];
                self.read_exact(&mut rest[..extra])?;
                for &b in &rest[..extra] {
                    id = (id << 8) | u32::from(b);
                }
            }
            id
        };

        let data_mask = (1u32 << (7 * total_len)) - 1;
        let vint_data = id & data_mask;
        if vint_data == 0 || vint_data == data_mask {
            return Err(MkvError::MalformedEbml(format!(
                "reserved RFC 8794 EBML element ID 0x{id:X} at offset {}",
                self.pos - total_len as u64
            )));
        }
        Ok(Some(id))
    }

    /// Reads a 1-to-8 byte EBML VINT, returning `(value, bytes_consumed, is_all_ones)`.
    #[inline]
    fn read_vint_raw(&mut self, eof_msg: &str) -> Result<(u64, u64, bool), MkvError> {
        let avail = self.fill_buf()?;
        if let Some(&first) = avail.first() {
            let leading_zeros = first.leading_zeros();
            if leading_zeros > 7 {
                return Err(MkvError::MalformedEbml(format!(
                    "invalid VINT byte 0x00 at offset {}",
                    self.pos
                )));
            }
            let extra = leading_zeros as usize;
            let len = extra + 1;
            let mask = if leading_zeros == 7 {
                0u8
            } else {
                (1u8 << (7 - leading_zeros)) - 1
            };
            if avail.len() >= len {
                let mut val = u64::from(first & mask);
                for &b in &avail[1..len] {
                    val = (val << 8) | u64::from(b);
                }
                self.buf_pos += len;
                self.pos += len as u64;
                let all_ones = (1u64 << (7 * len)) - 1;
                return Ok((val, len as u64, val == all_ones));
            }
            let mut val = u64::from(first & mask);
            self.buf_pos += 1;
            self.pos += 1;
            let mut rest = [0u8; 7];
            self.read_exact(&mut rest[..extra])?;
            for &b in &rest[..extra] {
                val = (val << 8) | u64::from(b);
            }
            let all_ones = (1u64 << (7 * len)) - 1;
            return Ok((val, len as u64, val == all_ones));
        }

        Err(MkvError::MalformedEbml(eof_msg.to_owned()))
    }

    /// Reads a 1-to-8 byte EBML VINT data size (`None` if unknown size — all data bits set to 1).
    ///
    /// # Errors
    /// Returns [`MkvError`] on invalid EBML VINT size or I/O failure.
    #[inline]
    pub fn read_vint_size(&mut self) -> Result<Option<u64>, MkvError> {
        let (val, _, is_all_ones) = self.read_vint_raw("unexpected EOF reading VINT size")?;
        Ok((!is_all_ones).then_some(val))
    }

    /// Reads an unsigned EBML VINT (used for track numbers inside `Block`/`SimpleBlock`),
    /// returning `(value, bytes_consumed)`.
    ///
    /// # Errors
    /// Returns [`MkvError`] on invalid EBML VINT integer or I/O failure.
    #[inline]
    pub fn read_vint_uint(&mut self) -> Result<(u64, u64), MkvError> {
        let (val, len, _) = self.read_vint_raw("unexpected EOF reading VINT uint")?;
        Ok((val, len))
    }

    /// Reads a big-endian unsigned integer of `size` bytes (`0..=8`).
    ///
    /// # Errors
    /// Returns [`MkvError`] if `size > 8` or on I/O failure.
    #[inline]
    pub fn read_uint(&mut self, size: u64) -> Result<u64, MkvError> {
        if size > 8 {
            return Err(MkvError::MalformedEbml(format!(
                "EBML uint size {size} exceeds 8 bytes"
            )));
        }
        let n = usize::try_from(size).unwrap_or(8);
        if n == 0 {
            return Ok(0);
        }
        let avail = self.buffered();
        if avail.len() >= n {
            let val = if n == 1 {
                u64::from(avail[0])
            } else {
                let mut acc = 0u64;
                for &b in &avail[..n] {
                    acc = (acc << 8) | u64::from(b);
                }
                acc
            };
            self.buf_pos += n;
            self.pos += size;
            return Ok(val);
        }
        let mut buf = [0u8; 8];
        self.read_exact(&mut buf[8 - n..])?;
        Ok(u64::from_be_bytes(buf))
    }

    /// Reads `size` bytes into a `Vec<u8>`.
    ///
    /// # Errors
    /// Returns [`MkvError`] if the element exceeds safety limits or on I/O failure.
    #[inline]
    pub fn read_bytes(&mut self, size: u64) -> Result<Vec<u8>, MkvError> {
        const MAX_ELEMENT_BYTES: u64 = 64 * 1024 * 1024;
        let remaining = self.len.saturating_sub(self.pos);
        if size > remaining || size > MAX_ELEMENT_BYTES {
            return Err(MkvError::MalformedEbml(format!(
                "payload size {size} exceeds remaining/safety limit ({remaining} bytes left)"
            )));
        }
        let n = usize::try_from(size)
            .map_err(|_| MkvError::MalformedEbml(format!("payload size {size} too large")))?;
        if n == 0 {
            return Ok(Vec::new());
        }
        let avail = self.buffered();
        if avail.len() >= n {
            let out = avail[..n].to_vec();
            self.buf_pos += n;
            self.pos += size;
            return Ok(out);
        }
        let mut buf = vec![0u8; n];
        self.read_exact(&mut buf)?;
        Ok(buf)
    }

    /// Reads `size` bytes as a UTF-8 string, trimming trailing NUL bytes per Matroska spec.
    ///
    /// # Errors
    /// Returns [`MkvError`] if the bytes are not valid UTF-8 or on I/O failure.
    #[inline]
    pub fn read_string(&mut self, size: u64) -> Result<String, MkvError> {
        const MAX_ELEMENT_BYTES: u64 = 64 * 1024 * 1024;
        let remaining = self.len.saturating_sub(self.pos);
        if size > remaining || size > MAX_ELEMENT_BYTES {
            return Err(MkvError::MalformedEbml(format!(
                "payload size {size} exceeds remaining/safety limit ({remaining} bytes left)"
            )));
        }
        let n = usize::try_from(size)
            .map_err(|_| MkvError::MalformedEbml(format!("payload size {size} too large")))?;
        if n == 0 {
            return Ok(String::new());
        }
        let avail = self.buffered();
        if avail.len() >= n {
            let mut slice = &avail[..n];
            while slice.last() == Some(&0) {
                slice = &slice[..slice.len() - 1];
            }
            let s = std::str::from_utf8(slice)
                .map_err(|e| MkvError::MalformedEbml(format!("invalid UTF-8 in EBML string: {e}")))?
                .to_owned();
            self.buf_pos += n;
            self.pos += size;
            return Ok(s);
        }
        let mut bytes = vec![0u8; n];
        self.read_exact(&mut bytes)?;
        while bytes.last() == Some(&0) {
            bytes.pop();
        }
        String::from_utf8(bytes)
            .map_err(|e| MkvError::MalformedEbml(format!("invalid UTF-8 in EBML string: {e}")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn skip_past_eof_returns_malformed_ebml_error() {
        let mut reader = EbmlReader::new(Cursor::new(vec![0u8; 16])).expect("new");
        let err = reader.skip(17).expect_err("skip past EOF must fail");
        assert!(matches!(err, MkvError::MalformedEbml(_)));
        assert_eq!(reader.pos(), 0);
        reader.skip(16).expect("exact EOF skip is valid");
        assert_eq!(reader.pos(), 16);
    }

    #[test]
    fn read_vint_fast_and_slow_paths_match_across_4kib_boundary() {
        // Place a 4-byte VINT (0x10 0x12 0x34 0x56 => value 0x0012_3456) straddling the 4096-byte
        // buffer boundary and compare against the fast path.
        let vint = [0x10u8, 0x12, 0x34, 0x56];
        let mut fast_buf = vec![0u8; 16];
        fast_buf[..4].copy_from_slice(&vint);
        let mut fast_reader = EbmlReader::new(Cursor::new(fast_buf)).expect("fast");
        let fast_val = fast_reader.read_vint_uint().expect("fast vint");

        for offset in 4090..=4096usize {
            let mut buf = vec![0u8; offset + 8];
            buf[offset..offset + 4].copy_from_slice(&vint);
            let mut reader = EbmlReader::new(Cursor::new(buf)).expect("slow");
            reader.read_bytes(offset as u64).expect("advance");
            let val = reader.read_vint_uint().expect("boundary vint");
            assert_eq!(val, fast_val, "mismatch at offset {offset}");
        }
    }

    #[test]
    fn read_header_uint_and_string_match_across_post_seek_and_4kib_boundaries() {
        // Element: ID 0x536E (NAME, 2 bytes), size 0x85 (5 bytes), payload b"hi\0\0\0"
        // followed by ID 0xD7 (TRACK_NUMBER, 1 byte), size 0x82 (2 bytes), payload 0x01 0x02 (= 258).
        let seq: [u8; 12] = [
            0x53, 0x6E, 0x85, b'h', b'i', 0, 0, 0, // NAME = "hi"
            0xD7, 0x82, 0x01, 0x02, // TRACK_NUMBER = 258
        ];
        // Test straddling both the 128-byte post-seek refill boundary and the 4096-byte boundary.
        for &base in &[0usize, 120, 124, 126, 127, 128, 4088, 4092, 4095, 4096] {
            let mut data = vec![0u8; base + seq.len() + 4];
            data[base..base + seq.len()].copy_from_slice(&seq);
            let limit = data.len() as u64;

            let mut reader = EbmlReader::new(Cursor::new(data)).expect("new");
            if (120..=128).contains(&base) {
                // Force a buffer-invalidating seek first to exercise POST_SEEK_REFILL = 128.
                reader.seek_to(4).expect("seek");
                reader.read_bytes((base - 4) as u64).expect("advance");
            } else {
                reader.read_bytes(base as u64).expect("advance");
            }
            let h1 = reader.read_header(limit).expect("h1").expect("some h1");
            assert_eq!(h1.id, id::NAME);
            assert_eq!(h1.size, Some(5));
            let s = reader.read_string(5).expect("name");
            assert_eq!(s, "hi");

            let h2 = reader.read_header(limit).expect("h2").expect("some h2");
            assert_eq!(h2.id, id::TRACK_NUMBER);
            assert_eq!(h2.size, Some(2));
            let u = reader.read_uint(2).expect("uint");
            assert_eq!(u, 258);
        }
    }
}
