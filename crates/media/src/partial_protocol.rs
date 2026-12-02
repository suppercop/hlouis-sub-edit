//! Pure-Rust wire protocol and accumulator for progressive `PartialIndex` updates
//! streamed from the isolated verification helper's `stdout` pipe.
//!
//! Line format: `frames <start_idx> <pts0>:<0|1>,<pts1>:<0|1>,...`

#![forbid(unsafe_code)]

/// Prefix used for progressive frame-index lines on the helper's `stdout`.
pub const FRAMES_LINE_PREFIX: &str = "frames ";

/// Two-digit ASCII lookup table (`00`..`99`) to halve integer divisions during formatting.
const DEC_DIGITS_LUT: &[u8; 200] = b"\
0001020304050607080910111213141516171819\
2021222324252627282930313233343536373839\
4041424344454647484950515253545556575859\
6061626364656667686970717273747576777879\
8081828384858687888990919293949596979899";

/// Writes `v` as base-10 ASCII into `dst` (which must have at least 20 bytes free) and returns
/// the number of bytes written.
#[inline]
fn write_u64_ascii(mut v: u64, dst: &mut [u8]) -> usize {
    let mut tmp = [0u8; 20];
    let mut i = tmp.len();
    while v >= 100 {
        let rem = (v % 100) as usize * 2;
        v /= 100;
        i -= 2;
        tmp[i] = DEC_DIGITS_LUT[rem];
        tmp[i + 1] = DEC_DIGITS_LUT[rem + 1];
    }
    if v >= 10 {
        // v < 100 here; `% 100` keeps the value identical and lets clippy see the bound.
        let rem = (v % 100) as usize * 2;
        i -= 2;
        tmp[i] = DEC_DIGITS_LUT[rem];
        tmp[i + 1] = DEC_DIGITS_LUT[rem + 1];
    } else {
        i -= 1;
        #[allow(clippy::cast_possible_truncation)]
        {
            tmp[i] = b'0' + (v as u8);
        }
    }
    let len = tmp.len() - i;
    dst[..len].copy_from_slice(&tmp[i..]);
    len
}

#[inline]
fn write_i64_ascii(v: i64, dst: &mut [u8]) -> usize {
    if v < 0 {
        dst[0] = b'-';
        1 + write_u64_ascii(v.unsigned_abs(), &mut dst[1..])
    } else {
        write_u64_ascii(v.cast_unsigned(), dst)
    }
}

#[inline]
fn parse_usize_ascii(bytes: &[u8]) -> Option<usize> {
    if bytes.is_empty() {
        return None;
    }
    let mut acc: usize = 0;
    for &b in bytes {
        let d = b.wrapping_sub(b'0');
        if d > 9 {
            return None;
        }
        acc = acc.checked_mul(10)?.checked_add(usize::from(d))?;
    }
    Some(acc)
}

#[inline]
fn parse_i64_checked(neg: bool, digits: &[u8]) -> Option<i64> {
    if digits.is_empty() {
        return None;
    }
    let mut acc: u64 = 0;
    for &b in digits {
        let d = b.wrapping_sub(b'0');
        if d > 9 {
            return None;
        }
        acc = acc.checked_mul(10)?.checked_add(u64::from(d))?;
    }
    if neg {
        if acc == i64::MAX.cast_unsigned() + 1 {
            Some(i64::MIN)
        } else {
            i64::try_from(acc).ok().map(|v| -v)
        }
    } else {
        i64::try_from(acc).ok()
    }
}

/// Appends a single `frames ...` protocol line into `out` (without a trailing newline).
pub fn encode_frame_batch(start_idx: usize, batch: &[(i64, bool)], out: &mut String) {
    out.clear();
    let needed = FRAMES_LINE_PREFIX.len() + 21 + batch.len().saturating_mul(12);
    out.reserve(needed);

    // Stage ASCII bytes in a 4 KiB stack buffer so we validate UTF-8 and push to `out` once per
    // chunk rather than 2,000+ times per 512-frame batch.
    let mut chunk = [0u8; 4096];
    let prefix = FRAMES_LINE_PREFIX.as_bytes();
    chunk[..prefix.len()].copy_from_slice(prefix);
    let mut pos = prefix.len();
    pos += write_u64_ascii(start_idx as u64, &mut chunk[pos..]);
    if batch.is_empty() {
        if let Ok(s) = std::str::from_utf8(&chunk[..pos]) {
            out.push_str(s);
        }
        return;
    }
    chunk[pos] = b' ';
    pos += 1;

    for (i, &(pts, is_key)) in batch.iter().enumerate() {
        // Max bytes per item: ',' (1) + '-' (1) + 19 digits + ":0" (2) = 23 bytes.
        if pos + 24 > chunk.len() {
            if let Ok(s) = std::str::from_utf8(&chunk[..pos]) {
                out.push_str(s);
            }
            pos = 0;
        }
        if i > 0 {
            chunk[pos] = b',';
            pos += 1;
        }
        pos += write_i64_ascii(pts, &mut chunk[pos..]);
        chunk[pos] = b':';
        chunk[pos + 1] = if is_key { b'1' } else { b'0' };
        pos += 2;
    }
    if pos > 0
        && let Ok(s) = std::str::from_utf8(&chunk[..pos])
    {
        out.push_str(s);
    }
}

/// Parses a `frames ...` line emitted by [`encode_frame_batch`] into a reusable `out` buffer,
/// returning `start_idx` on success.
#[must_use]
pub fn decode_frame_batch_into(line: &str, out: &mut Vec<(i64, bool)>) -> Option<usize> {
    out.clear();
    let rest = line.strip_prefix(FRAMES_LINE_PREFIX)?.as_bytes();
    let (idx_bytes, items) = if let Some(sp) = rest.iter().position(|&b| b == b' ') {
        (&rest[..sp], &rest[sp + 1..])
    } else {
        (rest, &[][..])
    };
    let start_idx = parse_usize_ascii(idx_bytes)?;
    if items.is_empty() {
        return Some(start_idx);
    }
    out.reserve((items.len() / 6 + 1).min(2048));
    let mut pos = 0usize;
    let len = items.len();
    loop {
        if pos >= len {
            return None;
        }
        let neg = items[pos] == b'-';
        if neg {
            pos += 1;
        }
        let digit_start = pos;
        let mut acc: u64 = 0;
        while pos < len {
            let d = items[pos].wrapping_sub(b'0');
            if d <= 9 {
                acc = acc.wrapping_mul(10).wrapping_add(u64::from(d));
                pos += 1;
            } else {
                break;
            }
        }
        let digits = pos - digit_start;
        if digits == 0 || pos + 1 >= len || items[pos] != b':' {
            return None;
        }
        let pts = if digits <= 18 {
            #[allow(clippy::cast_possible_wrap)]
            let signed = acc as i64;
            if neg { -signed } else { signed }
        } else {
            parse_i64_checked(neg, &items[digit_start..pos])?
        };
        let is_key = match items[pos + 1] {
            b'0' => false,
            b'1' => true,
            _ => return None,
        };
        out.push((pts, is_key));
        pos += 2;
        if pos == len {
            break;
        }
        if items[pos] != b',' {
            return None;
        }
        pos += 1;
    }
    Some(start_idx)
}

/// Parses a `frames ...` line emitted by [`encode_frame_batch`].
#[must_use]
pub fn decode_frame_batch(line: &str) -> Option<(usize, Vec<(i64, bool)>)> {
    let mut out = Vec::new();
    let start_idx = decode_frame_batch_into(line, &mut out)?;
    Some((start_idx, out))
}

/// Accumulates progressive `(pts, is_key)` batches in frame order and flushes them
/// into a [`crate::PartialIndex`].
#[derive(Debug, Default, Clone)]
pub struct PartialBatchAccumulator {
    pts: Vec<i64>,
    keys: Vec<i64>,
}

impl PartialBatchAccumulator {
    /// Creates an empty accumulator.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            pts: Vec::new(),
            keys: Vec::new(),
        }
    }

    /// Number of contiguous frames accumulated from frame 0.
    #[must_use]
    pub const fn len(&self) -> usize {
        self.pts.len()
    }

    /// Whether no frames have been accumulated yet.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.pts.is_empty()
    }

    /// Accumulated frame PTS table.
    #[must_use]
    pub fn pts(&self) -> &[i64] {
        &self.pts
    }

    /// Accumulated keyframe indices.
    #[must_use]
    pub fn keys(&self) -> &[i64] {
        &self.keys
    }

    /// Ingests a batch starting at `start_idx`.
    ///
    /// Rejects non-contiguous gaps (`start_idx > self.len()`). Overlapping prefixes
    /// (`start_idx < self.len()`) skip already-ingested frames. Returns `true` when at
    /// least one new frame was appended.
    pub fn ingest(&mut self, start_idx: usize, batch: &[(i64, bool)]) -> bool {
        if start_idx > self.pts.len() {
            return false;
        }
        let skip = self.pts.len() - start_idx;
        if skip >= batch.len() {
            return false;
        }
        let mut appended = false;
        for &(pts, is_key) in &batch[skip..] {
            let idx = self.pts.len();
            self.pts.push(pts);
            if is_key && let Ok(key_idx) = i64::try_from(idx) {
                self.keys.push(key_idx);
            }
            appended = true;
        }
        appended
    }

    pub(crate) fn append_into(
        &self,
        partial: &crate::PartialIndex,
        start: usize,
    ) -> Result<(), crate::MediaError> {
        let start_key = i64::try_from(start).map_err(|_| crate::MediaError::InvalidMetadata)?;
        let key_start = self.keys.partition_point(|&key| key < start_key);
        partial.append(start, &self.pts[start..], &self.keys[key_start..])
    }

    /// Publishes the accumulated prefix into a native [`crate::PartialIndex`].
    pub fn flush_into(&self, partial: &crate::PartialIndex) -> Result<(), crate::MediaError> {
        partial.replace(&self.pts, &self.keys)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encode_decode_round_trip_and_invalid_inputs() {
        let mut line = String::new();
        let batch = [
            (0, true),
            (3_750, false),
            (7_500, false),
            (i64::MIN, false),
            (i64::MAX, true),
        ];
        encode_frame_batch(12, &batch, &mut line);
        assert_eq!(decode_frame_batch(&line), Some((12, batch.to_vec())));

        encode_frame_batch(0, &[], &mut line);
        assert_eq!(decode_frame_batch(&line), Some((0, Vec::new())));

        assert_eq!(decode_frame_batch("progress 1 2"), None);
        assert_eq!(decode_frame_batch("frames bad 0:1"), None);
        assert_eq!(decode_frame_batch("frames 0 100:2"), None);
        assert_eq!(decode_frame_batch("frames 0 100"), None);
        assert_eq!(decode_frame_batch("frames 0 100:1,"), None);
    }

    #[test]
    fn accumulator_handles_contiguous_overlap_and_rejects_gaps() {
        let mut acc = PartialBatchAccumulator::new();
        assert!(acc.ingest(0, &[(0, true), (40, false)]));
        assert_eq!(acc.pts(), &[0, 40]);
        assert_eq!(acc.keys(), &[0]);

        // Gap rejected.
        assert!(!acc.ingest(5, &[(200, true)]));
        assert_eq!(acc.len(), 2);

        // Overlap skips already-ingested frame 1 and appends frames 2 and 3.
        assert!(acc.ingest(1, &[(40, false), (80, false), (120, true)]));
        assert_eq!(acc.pts(), &[0, 40, 80, 120]);
        assert_eq!(acc.keys(), &[0, 3]);
    }
}
