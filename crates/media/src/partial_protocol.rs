//! Pure-Rust wire protocol and accumulator for progressive `PartialIndex` updates
//! streamed from the isolated verification helper's `stdout` pipe.
//!
//! Line format: `frames <start_idx> <pts0>:<0|1>,<pts1>:<0|1>,...`

#![forbid(unsafe_code)]

/// Prefix used for progressive frame-index lines on the helper's `stdout`.
pub const FRAMES_LINE_PREFIX: &str = "frames ";

#[inline]
fn fmt_u64(mut v: u64, buf: &mut [u8; 24]) -> &str {
    let mut i = buf.len();
    loop {
        i -= 1;
        #[allow(clippy::cast_possible_truncation)]
        {
            buf[i] = b'0' + (v % 10) as u8;
        }
        v /= 10;
        if v == 0 {
            break;
        }
    }
    std::str::from_utf8(&buf[i..]).unwrap_or("")
}

#[inline]
fn fmt_i64(v: i64, buf: &mut [u8; 24]) -> &str {
    let neg = v < 0;
    let mut u = v.unsigned_abs();
    let mut i = buf.len();
    loop {
        i -= 1;
        #[allow(clippy::cast_possible_truncation)]
        {
            buf[i] = b'0' + (u % 10) as u8;
        }
        u /= 10;
        if u == 0 {
            break;
        }
    }
    if neg {
        i -= 1;
        buf[i] = b'-';
    }
    std::str::from_utf8(&buf[i..]).unwrap_or("")
}

#[inline]
fn parse_i64_fast(bytes: &[u8]) -> Option<i64> {
    if bytes.is_empty() {
        return None;
    }
    let (neg, digits) = if bytes[0] == b'-' {
        (true, &bytes[1..])
    } else {
        (false, bytes)
    };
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
    if out.capacity() < needed {
        out.reserve(needed - out.capacity());
    }
    let mut tmp = [0u8; 24];
    out.push_str(FRAMES_LINE_PREFIX);
    out.push_str(fmt_u64(start_idx as u64, &mut tmp));
    if batch.is_empty() {
        return;
    }
    out.push(' ');
    for (i, &(pts, is_key)) in batch.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        out.push_str(fmt_i64(pts, &mut tmp));
        out.push_str(if is_key { ":1" } else { ":0" });
    }
}

/// Parses a `frames ...` line emitted by [`encode_frame_batch`].
#[must_use]
pub fn decode_frame_batch(line: &str) -> Option<(usize, Vec<(i64, bool)>)> {
    let rest = line.strip_prefix(FRAMES_LINE_PREFIX)?;
    let (idx_str, items_str) = match rest.split_once(' ') {
        Some((idx, items)) => (idx, items),
        None => (rest, ""),
    };
    let start_idx: usize = idx_str.parse().ok()?;
    if items_str.is_empty() {
        return Some((start_idx, Vec::new()));
    }
    let bytes = items_str.as_bytes();
    let mut out = Vec::with_capacity((bytes.len() / 8).clamp(16, 1024));
    for token in bytes.split(|&b| b == b',') {
        let len = token.len();
        if len < 3 || token[len - 2] != b':' {
            return None;
        }
        let is_key = match token[len - 1] {
            b'0' => false,
            b'1' => true,
            _ => return None,
        };
        let pts = parse_i64_fast(&token[..len - 2])?;
        out.push((pts, is_key));
    }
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
        let batch = [(0, true), (3_750, false), (7_500, false), (i64::MIN, false)];
        encode_frame_batch(12, &batch, &mut line);
        assert_eq!(decode_frame_batch(&line), Some((12, batch.to_vec())));

        encode_frame_batch(0, &[], &mut line);
        assert_eq!(decode_frame_batch(&line), Some((0, Vec::new())));

        assert_eq!(decode_frame_batch("progress 1 2"), None);
        assert_eq!(decode_frame_batch("frames bad 0:1"), None);
        assert_eq!(decode_frame_batch("frames 0 100:2"), None);
        assert_eq!(decode_frame_batch("frames 0 100"), None);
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
        assert!(acc.ingest(1, &[(40, false), (80, true), (120, false)]));
        assert_eq!(acc.pts(), &[0, 40, 80, 120]);
        assert_eq!(acc.keys(), &[0, 2]);

        // Fully duplicate batch is a no-op.
        assert!(!acc.ingest(0, &[(0, true), (40, false)]));
    }
}
