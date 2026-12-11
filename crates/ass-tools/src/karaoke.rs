//! Karaoke syllable parser, builder, and editing helpers (`\k`, `\K`, `\kf`, `\ko`, `\kt`).
//!
//! Parsing a line into [`KaraokeSyllable`]s and rebuilding it with [`rebuild_karaoke_line`]
//! reproduces the original ASS `Text` byte-for-byte when no syllable is mutated.

use crate::scan_override_block_fast;
use ass_core::{KaraokeKind, RawOverrideItem, parse_karaoke_tag};

#[derive(Debug, Clone, PartialEq, Eq)]
struct SyllableExtra {
    inline_tags: Vec<(usize, String)>,
    raw_original: Option<String>,
}

#[cold]
#[inline(never)]
// Intentionally returns a boxed cold payload so `KaraokeSyllable` keeps a single 64-byte cache line.
#[allow(clippy::unnecessary_box_returns)]
fn clone_syllable_extra(ext: &SyllableExtra) -> Box<SyllableExtra> {
    Box::new(ext.clone())
}

/// A single karaoke syllable (or leading untimed prefix) parsed from an ASS line.
#[derive(Debug, PartialEq, Eq)]
pub struct KaraokeSyllable {
    /// Karaoke tag kind (`None` for any leading text before the first karaoke tag).
    pub kind: Option<KaraokeKind>,
    /// Syllable duration in centiseconds.
    pub duration_cs: u32,
    /// Non-karaoke override tags belonging to the start of this syllable (e.g. `{\c&H00FFFF&}`).
    pub tags: String,
    /// Syllable dialogue text (including escapes like `\N` / `\h`).
    pub text: String,
    /// Mid-syllable overrides and/or exact raw original slice (cold-boxed to keep `KaraokeSyllable`
    /// in a single 64-byte cache line for fast cloning).
    extra: Option<Box<SyllableExtra>>,
}

impl Clone for KaraokeSyllable {
    #[inline]
    fn clone(&self) -> Self {
        Self {
            kind: self.kind,
            duration_cs: self.duration_cs,
            tags: self.tags.clone(),
            text: self.text.clone(),
            extra: self.extra.as_deref().map(clone_syllable_extra),
        }
    }
}

impl KaraokeSyllable {
    /// Constructs a new [`KaraokeSyllable`] directly without parsing.
    #[must_use]
    pub const fn new(
        kind: Option<KaraokeKind>,
        duration_cs: u32,
        tags: String,
        text: String,
    ) -> Self {
        Self {
            kind,
            duration_cs,
            tags,
            text,
            extra: None,
        }
    }

    #[cold]
    #[inline(never)]
    fn clear_raw_original_slow(&mut self) {
        if let Some(ref mut ext) = self.extra {
            if ext.inline_tags.is_empty() {
                self.extra = None;
            } else {
                ext.raw_original = None;
            }
        }
    }

    /// Updates the syllable's duration in centiseconds and invalidates cached raw text.
    #[inline]
    pub fn set_duration_cs(&mut self, duration_cs: u32) {
        self.duration_cs = duration_cs;
        if self.extra.is_some() {
            self.clear_raw_original_slow();
        }
    }

    /// Updates the syllable's text and drops cached raw text and inline tag offsets.
    #[inline]
    pub fn set_text(&mut self, text: impl Into<String>) {
        self.text = text.into();
        self.extra = None;
    }

    #[inline]
    pub(crate) fn has_inline_tags(&self) -> bool {
        self.extra
            .as_ref()
            .is_some_and(|e| !e.inline_tags.is_empty())
    }

    #[inline]
    pub(crate) fn inline_tags_byte_len(&self) -> usize {
        self.extra
            .as_ref()
            .map_or(0, |e| e.inline_tags.iter().map(|(_, t)| t.len()).sum())
    }

    #[inline]
    pub(crate) fn write_text_into(&self, out: &mut String) {
        if let Some(ref ext) = self.extra
            && !ext.inline_tags.is_empty()
        {
            write_text_with_inline_tags(out, &self.text, &ext.inline_tags);
        } else if !self.text.is_empty() {
            out.push_str(&self.text);
        }
    }
}

/// Parses an ASS event `Text` into karaoke syllables.
///
/// Rebuilding the returned slice with [`rebuild_karaoke_line`] without mutations yields the
/// exact original `text` byte-for-byte.
#[must_use]
pub fn parse_karaoke_syllables(text: &str) -> Vec<KaraokeSyllable> {
    let bytes = text.as_bytes();
    let est_syls = bytes.len().div_ceil(10).clamp(1, 32);
    let mut state = ParseAccum::new(text, est_syls);
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'{' {
            if let Some((kind, dur, next)) = try_parse_canonical_karaoke_block(bytes, i) {
                state.push_canonical_karaoke(i, next, kind, dur);
                i = next;
            } else {
                let start = i + 1;
                let mut has_karaoke = false;
                let (next, closed) = scan_override_block_fast(text, start, |item| {
                    if let RawOverrideItem::Tag { name, raw_args } = item
                        && parse_karaoke_tag(name, raw_args).is_some()
                    {
                        has_karaoke = true;
                    }
                });
                state.push_override(i, start, next, closed, has_karaoke);
                i = next;
            }
        } else {
            let mut end = i + 1;
            while end < bytes.len() && bytes[end] != b'{' {
                end += 1;
            }
            state.cur_text.push_span(text, i, end);
            state.push_raw_range(i, end);
            state.has_started = true;
            i = end;
        }
    }
    state.finish()
}

#[inline]
fn try_parse_canonical_karaoke_block(bytes: &[u8], i: usize) -> Option<(KaraokeKind, u32, usize)> {
    let len = bytes.len();
    if i + 4 > len || bytes[i] != b'{' || bytes[i + 1] != b'\\' {
        return None;
    }
    let (kind, mut p) = match (bytes[i + 2], bytes[i + 3]) {
        (b'k', b'f') => (KaraokeKind::Kf, i + 4),
        (b'k', b'o') => (KaraokeKind::Ko, i + 4),
        (b'k', b't') => (KaraokeKind::Kt, i + 4),
        (b'k', _) => (KaraokeKind::K, i + 3),
        (b'K', _) => (KaraokeKind::CapitalK, i + 3),
        _ => return None,
    };
    if p >= len || !bytes[p].is_ascii_digit() {
        return None;
    }
    if bytes[p] == b'0' {
        return (p + 1 < len && bytes[p + 1] == b'}').then_some((kind, 0, p + 2));
    }
    if p + 2 < len && bytes[p + 2] == b'}' && bytes[p + 1].is_ascii_digit() {
        let val = u32::from(bytes[p] - b'0') * 10 + u32::from(bytes[p + 1] - b'0');
        return Some((kind, val, p + 3));
    }
    let mut val = 0u64;
    while p < len && bytes[p].is_ascii_digit() {
        val = val * 10 + u64::from(bytes[p] - b'0');
        if val > u64::from(u32::MAX) {
            return None;
        }
        p += 1;
    }
    if p < len && bytes[p] == b'}' {
        #[allow(clippy::cast_possible_truncation)]
        Some((kind, val as u32, p + 1))
    } else {
        None
    }
}

/// Zero-allocation span accumulator that only allocates a `String` if non-contiguous segments
/// are pushed (e.g. synthesizing `{...}` around split non-karaoke tags).
#[derive(Default)]
struct SpanBuf {
    start: usize,
    end: usize,
    owned: String,
    is_owned: bool,
}

impl SpanBuf {
    #[inline]
    fn is_empty(&self) -> bool {
        self.start == self.end && (!self.is_owned || self.owned.is_empty())
    }

    #[inline]
    fn len(&self) -> usize {
        if self.is_owned {
            self.owned.len()
        } else {
            self.end.saturating_sub(self.start)
        }
    }

    #[inline]
    fn clear(&mut self) {
        self.start = 0;
        self.end = 0;
        self.owned.clear();
        self.is_owned = false;
    }

    #[inline]
    fn push_span(&mut self, src: &str, start: usize, end: usize) {
        if start >= end {
            return;
        }
        if self.is_owned {
            self.owned.push_str(&src[start..end]);
            return;
        }
        if self.start == self.end {
            self.start = start;
            self.end = end;
        } else if self.end == start {
            self.end = end;
        } else {
            let (a, b) = (self.start, self.end);
            self.owned.clear();
            self.owned.reserve((b - a) + (end - start));
            self.owned.push_str(&src[a..b]);
            self.owned.push_str(&src[start..end]);
            self.is_owned = true;
            self.start = 0;
            self.end = 0;
        }
    }

    fn push_char(&mut self, src: &str, ch: char) {
        if !self.is_owned {
            self.owned.clear();
            if self.start < self.end {
                let (a, b) = (self.start, self.end);
                self.owned.reserve((b - a) + 1);
                self.owned.push_str(&src[a..b]);
                self.start = 0;
                self.end = 0;
            }
            self.is_owned = true;
        }
        self.owned.push(ch);
    }

    #[inline]
    fn take_string(&mut self, src: &str) -> String {
        if self.is_owned {
            let s = self.owned.clone();
            self.clear();
            s
        } else if self.start < self.end {
            let (a, b) = (self.start, self.end);
            self.start = 0;
            self.end = 0;
            src[a..b].to_owned()
        } else {
            String::new()
        }
    }
}

struct ParseAccum<'a> {
    src: &'a str,
    out: Vec<KaraokeSyllable>,
    cur_kind: Option<KaraokeKind>,
    cur_dur: u32,
    cur_tags: SpanBuf,
    cur_text: SpanBuf,
    cur_inline_tags: Vec<(usize, String)>,
    raw_start: usize,
    raw_end: usize,
    has_raw: bool,
    has_started: bool,
    needs_raw: bool,
}

impl<'a> ParseAccum<'a> {
    fn new(src: &'a str, cap: usize) -> Self {
        Self {
            src,
            out: Vec::with_capacity(cap),
            cur_kind: None,
            cur_dur: 0,
            cur_tags: SpanBuf::default(),
            cur_text: SpanBuf::default(),
            cur_inline_tags: Vec::new(),
            raw_start: 0,
            raw_end: 0,
            has_raw: false,
            has_started: false,
            needs_raw: false,
        }
    }

    #[inline]
    fn push_raw_range(&mut self, start: usize, end: usize) {
        if start < end {
            if !self.has_raw {
                self.raw_start = start;
                self.has_raw = true;
            }
            self.raw_end = end;
        }
    }

    #[inline]
    fn flush_current(&mut self) {
        let raw_original = if self.needs_raw && self.has_raw {
            Some(self.src[self.raw_start..self.raw_end].to_owned())
        } else {
            None
        };
        self.has_raw = false;
        self.needs_raw = false;
        let extra = if self.cur_inline_tags.is_empty() && raw_original.is_none() {
            None
        } else {
            Some(Box::new(SyllableExtra {
                inline_tags: std::mem::take(&mut self.cur_inline_tags),
                raw_original,
            }))
        };
        let out = KaraokeSyllable {
            kind: self.cur_kind,
            duration_cs: self.cur_dur,
            tags: self.cur_tags.take_string(self.src),
            text: self.cur_text.take_string(self.src),
            extra,
        };
        self.out.push(out);
    }

    #[inline]
    fn push_canonical_karaoke(
        &mut self,
        brace_pos: usize,
        next: usize,
        kind: KaraokeKind,
        dur: u32,
    ) {
        if self.has_started {
            self.flush_current();
            self.raw_start = brace_pos;
            self.raw_end = next;
            self.has_raw = true;
            self.needs_raw = false;
        } else if self.has_raw {
            self.push_raw_range(brace_pos, next);
            self.needs_raw = true;
        } else {
            self.raw_start = brace_pos;
            self.raw_end = next;
            self.has_raw = true;
            self.needs_raw = false;
        }
        self.cur_kind = Some(kind);
        self.cur_dur = dur;
        self.has_started = true;
    }

    #[allow(clippy::too_many_lines)]
    fn push_override(
        &mut self,
        brace_pos: usize,
        start: usize,
        next: usize,
        closed: bool,
        has_karaoke: bool,
    ) {
        if !has_karaoke {
            if !closed {
                self.needs_raw = true;
            }
            if self.cur_text.is_empty() {
                self.cur_tags.push_span(self.src, brace_pos, next);
            } else {
                self.cur_inline_tags
                    .push((self.cur_text.len(), self.src[brace_pos..next].to_owned()));
            }
            self.push_raw_range(brace_pos, next);
            return;
        }

        if !self.has_started && self.has_raw {
            self.needs_raw = true;
        }

        let mut cursor = start;
        let mut open_brace = false;
        let mut karaoke_in_block = 0u32;
        let mut pending: Option<(usize, usize)> = None;
        let src = self.src;

        let _ = scan_override_block_fast(src, start, |item| {
            let item_len = match item {
                RawOverrideItem::Comment(c) => c.len(),
                RawOverrideItem::Tag { name, raw_args } => 1 + name.len() + raw_args.len(),
            };
            let item_start = cursor;
            let item_end = cursor + item_len;
            cursor = item_end;

            let (karaoke, non_canonical_num) = match item {
                RawOverrideItem::Tag { name, raw_args } => {
                    let k = parse_karaoke_tag(name, raw_args);
                    let non_canon = if k.is_some() {
                        let trimmed = raw_args.trim();
                        raw_args != trimmed
                            || trimmed.starts_with('-')
                            || trimmed.starts_with('+')
                            || (trimmed.len() > 1 && trimmed.starts_with('0'))
                    } else {
                        false
                    };
                    (k, non_canon)
                }
                RawOverrideItem::Comment(_) => (None, false),
            };

            if let Some((kind, duration_cs)) = karaoke {
                karaoke_in_block += 1;
                let multi_k = karaoke_in_block > 1;
                if self.has_started {
                    if multi_k {
                        // A multi-\k block cannot safely emit an unclosed raw prefix for its
                        // first syllable; rebuild from structured kind/dur/tags instead.
                        self.needs_raw = false;
                    }
                    // Flush the previous syllable *before* attaching pending tags from this block,
                    // so tags before `\k` stay with the new syllable instead of moving earlier.
                    self.flush_current();
                }

                if let Some((ps, pe)) = pending.take() {
                    self.cur_tags.push_char(src, '{');
                    self.cur_tags.push_span(src, ps, pe);
                    self.cur_tags.push_char(src, '}');
                    if !multi_k {
                        self.needs_raw = true;
                        if !open_brace {
                            self.push_raw_range(brace_pos, brace_pos + 1);
                            open_brace = true;
                        }
                        self.push_raw_range(ps, pe);
                    }
                }

                if non_canonical_num && !multi_k {
                    self.needs_raw = true;
                }
                if !multi_k && self.needs_raw {
                    if !open_brace {
                        self.push_raw_range(brace_pos, brace_pos + 1);
                        open_brace = true;
                    }
                    self.push_raw_range(item_start, item_end);
                }

                self.cur_kind = Some(kind);
                self.cur_dur = u32::try_from(duration_cs.max(0)).unwrap_or(u32::MAX);
                self.has_started = true;
            } else {
                pending = Some(match pending {
                    None => (item_start, item_end),
                    Some((ps, _)) => (ps, item_end),
                });
            }
        });

        let multi_k = karaoke_in_block > 1;
        if let Some((ps, pe)) = pending {
            self.cur_tags.push_char(src, '{');
            self.cur_tags.push_span(src, ps, pe);
            self.cur_tags.push_char(src, '}');
            if !multi_k {
                self.needs_raw = true;
                if !open_brace {
                    self.push_raw_range(brace_pos, brace_pos + 1);
                    open_brace = true;
                }
                self.push_raw_range(ps, pe);
            }
        }
        if !multi_k {
            if closed {
                self.push_raw_range(next - 1, next);
            } else {
                self.needs_raw = true;
                if !open_brace {
                    self.push_raw_range(brace_pos, next);
                }
            }
        }
    }

    fn finish(mut self) -> Vec<KaraokeSyllable> {
        if self.has_started || !self.cur_tags.is_empty() {
            self.flush_current();
        }
        self.out
    }
}

/// Rebuilds an ASS `Text` string from parsed or edited [`KaraokeSyllable`]s into `out`.
fn write_text_with_inline_tags(out: &mut String, text: &str, inline_tags: &[(usize, String)]) {
    let mut prev = 0usize;
    for (off, tag) in inline_tags {
        let mut clamped = (*off).min(text.len());
        while !text.is_char_boundary(clamped) {
            clamped -= 1;
        }
        if clamped > prev {
            out.push_str(&text[prev..clamped]);
            prev = clamped;
        }
        out.push_str(tag);
    }
    if prev < text.len() {
        out.push_str(&text[prev..]);
    }
}

/// Rebuilds an ASS `Text` string from parsed or edited [`KaraokeSyllable`]s into `out`.
pub fn rebuild_karaoke_line_into(syllables: &[KaraokeSyllable], out: &mut String) {
    out.clear();
    out.reserve(syllables.len().saturating_mul(12));
    if syllables.len() <= 4 {
        rebuild_karaoke_with_buf::<64>(syllables, out);
    } else if syllables.len() <= 8 {
        rebuild_karaoke_with_buf::<128>(syllables, out);
    } else if syllables.len() <= 32 {
        rebuild_karaoke_with_buf::<512>(syllables, out);
    } else {
        rebuild_karaoke_with_buf::<2048>(syllables, out);
    }
}

#[inline]
fn rebuild_karaoke_with_buf<const N: usize>(syllables: &[KaraokeSyllable], out: &mut String) {
    let mut buf = [0u8; N];
    let mut bpos = 0usize;
    for syl in syllables {
        if let Some(ref ext) = syl.extra
            && let Some(ref raw) = ext.raw_original
        {
            if bpos > 0 {
                if let Ok(s) = std::str::from_utf8(&buf[..bpos]) {
                    out.push_str(s);
                }
                bpos = 0;
            }
            out.push_str(raw);
            continue;
        }
        let est_len = 16 + syl.tags.len() + syl.text.len();
        if est_len <= buf.len() && !syl.has_inline_tags() {
            if bpos + est_len > buf.len() {
                if let Ok(s) = std::str::from_utf8(&buf[..bpos]) {
                    out.push_str(s);
                }
                bpos = 0;
            }
            if let Some(kind) = syl.kind {
                bpos += write_karaoke_block_buf(&mut buf[bpos..], kind, syl.duration_cs);
            }
            if !syl.tags.is_empty() {
                let tb = syl.tags.as_bytes();
                buf[bpos..bpos + tb.len()].copy_from_slice(tb);
                bpos += tb.len();
            }
            if !syl.text.is_empty() {
                let xb = syl.text.as_bytes();
                buf[bpos..bpos + xb.len()].copy_from_slice(xb);
                bpos += xb.len();
            }
        } else {
            if bpos > 0 {
                if let Ok(s) = std::str::from_utf8(&buf[..bpos]) {
                    out.push_str(s);
                }
                bpos = 0;
            }
            if let Some(kind) = syl.kind {
                write_karaoke_block(out, kind, syl.duration_cs);
            }
            if !syl.tags.is_empty() {
                out.push_str(&syl.tags);
            }
            syl.write_text_into(out);
        }
    }
    if bpos > 0
        && let Ok(s) = std::str::from_utf8(&buf[..bpos])
    {
        out.push_str(s);
    }
}

#[inline]
fn write_karaoke_block_buf(dst: &mut [u8], kind: KaraokeKind, mut val: u32) -> usize {
    dst[0] = b'{';
    dst[1] = b'\\';
    let mut pos;
    match kind {
        KaraokeKind::K => {
            dst[2] = b'k';
            pos = 3;
        }
        KaraokeKind::Kf => {
            dst[2] = b'k';
            dst[3] = b'f';
            pos = 4;
        }
        KaraokeKind::CapitalK => {
            dst[2] = b'K';
            pos = 3;
        }
        KaraokeKind::Ko => {
            dst[2] = b'k';
            dst[3] = b'o';
            pos = 4;
        }
        KaraokeKind::Kt => {
            dst[2] = b'k';
            dst[3] = b't';
            pos = 4;
        }
    }
    if val < 10 {
        #[allow(clippy::cast_possible_truncation)]
        {
            dst[pos] = b'0' + val as u8;
        }
        pos += 1;
    } else if val < 100 {
        let idx = (val as usize) * 2;
        dst[pos] = TWO_DIGITS[idx];
        dst[pos + 1] = TWO_DIGITS[idx + 1];
        pos += 2;
    } else {
        let mut tmp = [0u8; 12];
        let mut tpos = tmp.len();
        while val >= 100 {
            let rem = (val % 100) as usize * 2;
            val /= 100;
            tpos -= 2;
            tmp[tpos] = TWO_DIGITS[rem];
            tmp[tpos + 1] = TWO_DIGITS[rem + 1];
        }
        if val < 10 {
            tpos -= 1;
            #[allow(clippy::cast_possible_truncation)]
            {
                tmp[tpos] = b'0' + val as u8;
            }
        } else {
            let idx = (val as usize) * 2;
            tpos -= 2;
            tmp[tpos] = TWO_DIGITS[idx];
            tmp[tpos + 1] = TWO_DIGITS[idx + 1];
        }
        let n = tmp.len() - tpos;
        dst[pos..pos + n].copy_from_slice(&tmp[tpos..]);
        pos += n;
    }
    dst[pos] = b'}';
    pos + 1
}

/// Rebuilds an ASS `Text` string from parsed or edited [`KaraokeSyllable`]s.
#[must_use]
pub fn rebuild_karaoke_line(syllables: &[KaraokeSyllable]) -> String {
    let mut out = String::new();
    rebuild_karaoke_line_into(syllables, &mut out);
    out
}

const TWO_DIGITS: &[u8; 200] = b"\
0001020304050607080910111213141516171819\
2021222324252627282930313233343536373839\
4041424344454647484950515253545556575859\
6061626364656667686970717273747576777879\
8081828384858687888990919293949596979899";

#[inline]
fn write_karaoke_block(out: &mut String, kind: KaraokeKind, mut val: u32) {
    let mut buf = [0u8; 16];
    let mut pos = buf.len() - 1;
    buf[pos] = b'}';
    if val < 10 {
        pos -= 1;
        #[allow(clippy::cast_possible_truncation)]
        {
            buf[pos] = b'0' + val as u8;
        }
    } else if val < 100 {
        let idx = (val as usize) * 2;
        pos -= 2;
        buf[pos] = TWO_DIGITS[idx];
        buf[pos + 1] = TWO_DIGITS[idx + 1];
    } else {
        while val >= 100 {
            let rem = (val % 100) as usize * 2;
            val /= 100;
            pos -= 2;
            buf[pos] = TWO_DIGITS[rem];
            buf[pos + 1] = TWO_DIGITS[rem + 1];
        }
        if val < 10 {
            pos -= 1;
            #[allow(clippy::cast_possible_truncation)]
            {
                buf[pos] = b'0' + val as u8;
            }
        } else {
            let idx = (val as usize) * 2;
            pos -= 2;
            buf[pos] = TWO_DIGITS[idx];
            buf[pos + 1] = TWO_DIGITS[idx + 1];
        }
    }
    let kbytes = karaoke_kind_str(kind).as_bytes();
    pos -= kbytes.len();
    buf[pos..pos + kbytes.len()].copy_from_slice(kbytes);
    pos -= 2;
    buf[pos] = b'{';
    buf[pos + 1] = b'\\';
    if let Ok(s) = std::str::from_utf8(&buf[pos..]) {
        out.push_str(s);
    }
}

/// Sets the duration of syllable `idx` in centiseconds. Returns `false` if `idx` is out of range.
#[cfg(test)]
pub fn set_syllable_duration(
    syllables: &mut [KaraokeSyllable],
    idx: usize,
    duration_cs: u32,
) -> bool {
    let Some(syl) = syllables.get_mut(idx) else {
        return false;
    };
    syl.set_duration_cs(duration_cs);
    true
}

#[inline]
fn visible_text_char_count(text: &str) -> usize {
    let bytes = text.as_bytes();
    if !bytes.iter().any(|&b| b >= 0x80 || b == b'\\') {
        return bytes.len();
    }
    let len = bytes.len();
    let mut count = 0usize;
    let mut i = 0usize;
    while i < len {
        if bytes[i] == b'\\' && i + 1 < len && matches!(bytes[i + 1], b'N' | b'n' | b'h') {
            i += 2;
        } else if bytes[i] < 0x80 {
            count += 1;
            i += 1;
        } else {
            let ch_len = text[i..].chars().next().map_or(1, char::len_utf8);
            count += 1;
            i += ch_len;
        }
    }
    count
}

#[cold]
#[inline(never)]
fn split_inline_tags_cold(
    inline: &[(usize, String)],
    split_at: usize,
) -> (
    Option<Box<SyllableExtra>>,
    String,
    Option<Box<SyllableExtra>>,
) {
    let mut li = Vec::new();
    let mut rt = String::new();
    let mut ri = Vec::new();
    for (off, tag) in inline {
        if *off < split_at {
            li.push((*off, tag.clone()));
        } else if *off == split_at && ri.is_empty() {
            rt.push_str(tag);
        } else {
            ri.push((off - split_at, tag.clone()));
        }
    }
    (
        (!li.is_empty()).then(|| {
            Box::new(SyllableExtra {
                inline_tags: li,
                raw_original: None,
            })
        }),
        rt,
        (!ri.is_empty()).then(|| {
            Box::new(SyllableExtra {
                inline_tags: ri,
                raw_original: None,
            })
        }),
    )
}

#[cold]
#[inline(never)]
fn merge_kt_duration_cold(
    syllables: &[KaraokeSyllable],
    start_idx: usize,
    end_idx_inclusive: usize,
    kind: Option<KaraokeKind>,
) -> u32 {
    let mut cursor_cs = 0u32;
    for syl in &syllables[..start_idx] {
        if syl.kind == Some(KaraokeKind::Kt) {
            cursor_cs = syl.duration_cs;
        } else {
            cursor_cs = cursor_cs.saturating_add(syl.duration_cs);
        }
    }
    let start_cs = cursor_cs;
    for syl in &syllables[start_idx..=end_idx_inclusive] {
        if syl.kind == Some(KaraokeKind::Kt) {
            cursor_cs = syl.duration_cs;
        } else {
            cursor_cs = cursor_cs.saturating_add(syl.duration_cs);
        }
    }
    if kind == Some(KaraokeKind::Kt) {
        cursor_cs
    } else {
        cursor_cs.saturating_sub(start_cs)
    }
}

#[cold]
#[inline(never)]
fn push_merged_inline_tags_cold(
    dst: &mut Option<Box<SyllableExtra>>,
    base_off: usize,
    inline: &[(usize, String)],
) {
    let ext = dst.get_or_insert_with(|| {
        Box::new(SyllableExtra {
            inline_tags: Vec::with_capacity(inline.len()),
            raw_original: None,
        })
    });
    for (off, tag) in inline {
        ext.inline_tags.push((base_off + *off, tag.clone()));
    }
}

/// Splits syllable `idx` at UTF-8 byte offset `byte_offset` inside its `text`, dividing
/// `duration_cs` proportionally by visible character count (ignoring `\N`/`\n`/`\h`).
/// Returns `false` if unable to split.
pub fn split_syllable(
    syllables: &mut Vec<KaraokeSyllable>,
    idx: usize,
    byte_offset: usize,
) -> bool {
    let Some(syl) = syllables.get(idx) else {
        return false;
    };
    let mut split_at = byte_offset.min(syl.text.len());
    while split_at > 0 && !syl.text.is_char_boundary(split_at) {
        split_at -= 1;
    }
    if split_at == 0 || split_at == syl.text.len() {
        return false;
    }

    let left_text = syl.text[..split_at].to_owned();
    let right_text = syl.text[split_at..].to_owned();
    let left_chars = visible_text_char_count(&left_text) as u64;
    let total_chars = left_chars + (visible_text_char_count(&right_text) as u64);

    let (left_dur, right_dur, kind) = if syl.kind == Some(KaraokeKind::Kt) {
        let kt_left = syl.duration_cs;
        let span_cs = syllables
            .get(idx + 1)
            .filter(|next| next.kind == Some(KaraokeKind::Kt))
            .map_or(0, |next| next.duration_cs.saturating_sub(kt_left));
        let offset_cs = if span_cs == 0 {
            0
        } else {
            (u64::from(span_cs) * left_chars + total_chars / 2)
                .checked_div(total_chars)
                .map_or_else(
                    || span_cs.saturating_add(1) / 2,
                    |v| u32::try_from(v).unwrap_or(span_cs / 2),
                )
        };
        (
            kt_left,
            kt_left.saturating_add(offset_cs),
            Some(KaraokeKind::Kt),
        )
    } else {
        let total_dur = syl.duration_cs;
        let left_dur = (u64::from(total_dur) * left_chars + total_chars / 2)
            .checked_div(total_chars)
            .map_or_else(
                || total_dur.saturating_add(1) / 2,
                |v| u32::try_from(v).unwrap_or(total_dur / 2),
            );
        let right_dur = total_dur.saturating_sub(left_dur);
        (left_dur, right_dur, syl.kind.or(Some(KaraokeKind::K)))
    };

    let (left_extra, right_tags, right_extra) = match syl.extra.as_deref() {
        Some(ext) if !ext.inline_tags.is_empty() => {
            split_inline_tags_cold(&ext.inline_tags, split_at)
        }
        _ => (None, String::new(), None),
    };

    let left_syl = KaraokeSyllable {
        kind: syl.kind,
        duration_cs: left_dur,
        tags: syl.tags.clone(),
        text: left_text,
        extra: left_extra,
    };
    let right_syl = KaraokeSyllable {
        kind,
        duration_cs: right_dur,
        tags: right_tags,
        text: right_text,
        extra: right_extra,
    };

    syllables[idx] = left_syl;
    syllables.insert(idx + 1, right_syl);
    true
}

/// Merges syllables `start_idx..=end_idx_inclusive` into one syllable, summing relative durations
/// (or preserving absolute `\kt` end centiseconds) and preserving mid-word inline override positions.
/// Returns `false` if the range is invalid or contains fewer than 2 syllables.
pub fn merge_syllables(
    syllables: &mut Vec<KaraokeSyllable>,
    start_idx: usize,
    end_idx_inclusive: usize,
) -> bool {
    if start_idx >= end_idx_inclusive || end_idx_inclusive >= syllables.len() {
        return false;
    }

    let slice = &syllables[start_idx..=end_idx_inclusive];
    let mut total_dur = 0u32;
    let mut merged_text = String::new();
    let mut merged_tags = String::new();
    let mut merged_extra: Option<Box<SyllableExtra>> = None;
    let mut kind = slice[0].kind;
    let mut has_kt = kind == Some(KaraokeKind::Kt);

    for (offset, syl) in slice.iter().enumerate() {
        if kind.is_none() {
            kind = syl.kind;
        }
        if syl.kind == Some(KaraokeKind::Kt) {
            has_kt = true;
        }
        total_dur = total_dur.saturating_add(syl.duration_cs);
        if offset == 0 || (merged_text.is_empty() && merged_extra.is_none()) {
            if !syl.tags.is_empty() {
                merged_tags.push_str(&syl.tags);
            }
        } else if !syl.tags.is_empty() {
            merged_extra
                .get_or_insert_with(|| {
                    Box::new(SyllableExtra {
                        inline_tags: Vec::new(),
                        raw_original: None,
                    })
                })
                .inline_tags
                .push((merged_text.len(), syl.tags.clone()));
        }
        if let Some(ref ext) = syl.extra
            && !ext.inline_tags.is_empty()
        {
            push_merged_inline_tags_cold(&mut merged_extra, merged_text.len(), &ext.inline_tags);
        }
        merged_text.push_str(&syl.text);
    }

    if has_kt {
        total_dur = merge_kt_duration_cold(syllables, start_idx, end_idx_inclusive, kind);
    }

    syllables[start_idx] = KaraokeSyllable {
        kind,
        duration_cs: total_dur,
        tags: merged_tags,
        text: merged_text,
        extra: merged_extra,
    };
    syllables.drain((start_idx + 1)..=end_idx_inclusive);
    true
}

const fn karaoke_kind_str(kind: KaraokeKind) -> &'static str {
    match kind {
        KaraokeKind::K => "k",
        KaraokeKind::Kf => "kf",
        KaraokeKind::CapitalK => "K",
        KaraokeKind::Ko => "ko",
        KaraokeKind::Kt => "kt",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn karaoke_parse_and_rebuild_round_trip_exact() {
        let line = r"{\an8\k30}Ka{\kf45\c&H00FFFF&}ra{\K20}o{\ko15}ke\NLine";
        let syls = parse_karaoke_syllables(line);
        assert_eq!(syls.len(), 4);
        assert_eq!(syls[0].duration_cs, 30);
        assert_eq!(syls[0].text, "Ka");
        assert_eq!(syls[1].duration_cs, 45);
        assert_eq!(syls[1].text, "ra");
        assert_eq!(syls[2].duration_cs, 20);
        assert_eq!(syls[3].duration_cs, 15);
        assert_eq!(rebuild_karaoke_line(&syls), line);
    }

    #[test]
    fn set_duration_split_and_merge_syllables_work() {
        let mut syls = parse_karaoke_syllables(r"{\k40}Hell{\kf60}o!");
        assert!(set_syllable_duration(&mut syls, 0, 50));
        assert_eq!(rebuild_karaoke_line(&syls), r"{\k50}Hell{\kf60}o!");

        // Split "Hell" (50 cs) at byte 2 -> "He" (25 cs) + "ll" (25 cs).
        assert!(split_syllable(&mut syls, 0, 2));
        assert_eq!(syls.len(), 3);
        assert_eq!(syls[0].duration_cs, 25);
        assert_eq!(syls[0].text, "He");
        assert_eq!(syls[1].duration_cs, 25);
        assert_eq!(syls[1].text, "ll");

        // Merge back 0..=1 -> "Hell" (50 cs).
        assert!(merge_syllables(&mut syls, 0, 1));
        assert_eq!(syls.len(), 2);
        assert_eq!(syls[0].duration_cs, 50);
        assert_eq!(syls[0].text, "Hell");
    }

    #[test]
    fn pre_karaoke_tag_in_subsequent_block_keeps_balanced_braces_on_rebuild() {
        let mut syls = parse_karaoke_syllables(r"{\k30}Ka{\c&H00FF00&\k40}ra");
        assert!(set_syllable_duration(&mut syls, 0, 50));
        let rebuilt = rebuild_karaoke_line(&syls);
        assert_eq!(rebuilt.matches('{').count(), rebuilt.matches('}').count());
        assert!(!rebuilt.contains(r"}\c"));
        assert!(!rebuilt.contains(r"Ka\k"));
        assert_eq!(rebuilt, r"{\k50}Ka{\c&H00FF00&\k40}ra");
    }

    #[test]
    fn multi_k_with_preceding_tag_or_non_canonical_num_keeps_balanced_braces() {
        let s1 = parse_karaoke_syllables(r"{\c&H00FF00&\k30\k40}ra");
        let r1 = rebuild_karaoke_line(&s1);
        assert_eq!(r1.matches('{').count(), r1.matches('}').count(), "{r1}");
        assert_eq!(r1, r"{\k30}{\c&H00FF00&}{\k40}ra");

        let s2 = parse_karaoke_syllables(r"{\k05\k40}ra");
        let r2 = rebuild_karaoke_line(&s2);
        assert_eq!(r2.matches('{').count(), r2.matches('}').count(), "{r2}");
        assert_eq!(r2, r"{\k5}{\k40}ra");

        let unclosed = r"{\k40";
        let s3 = parse_karaoke_syllables(unclosed);
        assert_eq!(rebuild_karaoke_line(&s3), unclosed);
    }

    #[test]
    fn multi_k_and_non_karaoke_tag_does_not_duplicate_and_preserves_leading_zero_and_negative() {
        let multi = r"{\k30\k40\c&H00FF00&}ra";
        let syls = parse_karaoke_syllables(multi);
        assert_eq!(syls.len(), 2);
        assert_eq!(rebuild_karaoke_line(&syls), r"{\k30}{\k40}{\c&H00FF00&}ra");

        let zero_pad = r"{\k05}Ka{\k-10}ra";
        let syls_z = parse_karaoke_syllables(zero_pad);
        assert_eq!(rebuild_karaoke_line(&syls_z), zero_pad);

        let eof_k0 = r"{\k0}";
        let syls_e = parse_karaoke_syllables(eof_k0);
        assert_eq!(syls_e.len(), 1);
        assert_eq!(syls_e[0].duration_cs, 0);
        assert_eq!(rebuild_karaoke_line(&syls_e), eof_k0);
    }

    #[test]
    fn split_rounding_visible_chars_and_merge_untimed_with_timed() {
        let mut syls = parse_karaoke_syllables(r"{\k10}a\Nbc");
        // Visible chars: "a" (1) and "bc" (2), total 3; \N is 0 visible chars.
        // Splitting at byte 3 ("a\N" vs "bc") gives 10 * 1 / 3 = 3.33 -> 3, right = 7.
        assert!(split_syllable(&mut syls, 0, 3));
        assert_eq!(syls[0].duration_cs, 3);
        assert_eq!(syls[1].duration_cs, 7);

        let mut mixed = parse_karaoke_syllables(r"Hello{\k50\c&H00FF00&}world");
        assert!(merge_syllables(&mut mixed, 0, 1));
        assert_eq!(mixed.len(), 1);
        assert_eq!(mixed[0].kind, Some(KaraokeKind::K));
        assert_eq!(mixed[0].duration_cs, 50);
        assert_eq!(
            rebuild_karaoke_line(&mixed),
            r"{\k50}Hello{\c&H00FF00&}world"
        );
    }

    #[test]
    fn leading_non_karaoke_block_does_not_emit_phantom_zero_syllable_and_kt_splits_offset() {
        let syls = parse_karaoke_syllables(r"{\an8}{\k50}Hel{\k30}lo");
        assert_eq!(syls.len(), 2);
        assert_eq!(syls[0].kind, Some(KaraokeKind::K));
        assert_eq!(syls[0].duration_cs, 50);
        assert_eq!(syls[0].tags, r"{\an8}");
        assert_eq!(syls[0].text, "Hel");
        assert_eq!(rebuild_karaoke_line(&syls), r"{\an8}{\k50}Hel{\k30}lo");

        let syls_no_k = parse_karaoke_syllables(r"{\an8}Plain");
        assert_eq!(syls_no_k.len(), 1);
        assert_eq!(syls_no_k[0].tags, r"{\an8}");
        assert_eq!(syls_no_k[0].text, "Plain");

        let syls_only_tags = parse_karaoke_syllables(r"{\an8}");
        assert_eq!(syls_only_tags.len(), 1);
        assert_eq!(rebuild_karaoke_line(&syls_only_tags), r"{\an8}");

        // Splitting a `\kt` syllable preserves left `\kt` and advances right `\kt` proportionally.
        let mut kt_syls = parse_karaoke_syllables(r"{\kt100}abcd{\kt140}ef");
        assert!(split_syllable(&mut kt_syls, 0, 2));
        assert_eq!(kt_syls.len(), 3);
        assert_eq!(kt_syls[0].kind, Some(KaraokeKind::Kt));
        assert_eq!(kt_syls[0].duration_cs, 100);
        assert_eq!(kt_syls[1].kind, Some(KaraokeKind::Kt));
        assert_eq!(kt_syls[1].duration_cs, 120);
        assert_eq!(kt_syls[2].duration_cs, 140);
    }

    #[test]
    fn opus31_preserves_mid_word_inline_tags_across_edits_and_merges_kt_end_offset() {
        // 1) Modifying duration/splitting/merging keeps `{\b1}` between `ab` and `cd` intact.
        let mut syls = parse_karaoke_syllables(r"{\k80}ab{\b1}cd");
        assert_eq!(syls.len(), 1);
        assert!(set_syllable_duration(&mut syls, 0, 90));
        assert_eq!(rebuild_karaoke_line(&syls), r"{\k90}ab{\b1}cd");

        // Split before inline tag (offset 1 -> "a" | "b{\b1}cd"), then merge back.
        let mut split1 = parse_karaoke_syllables(r"{\k80}ab{\b1}cd");
        assert!(split_syllable(&mut split1, 0, 1));
        assert_eq!(rebuild_karaoke_line(&split1), r"{\k20}a{\k60}b{\b1}cd");
        assert!(merge_syllables(&mut split1, 0, 1));
        assert_eq!(rebuild_karaoke_line(&split1), r"{\k80}ab{\b1}cd");

        // Split directly at inline tag boundary (offset 2 -> "ab" | "{\b1}cd"), then merge back.
        let mut split2 = parse_karaoke_syllables(r"{\k80}ab{\b1}cd");
        assert!(split_syllable(&mut split2, 0, 2));
        assert_eq!(rebuild_karaoke_line(&split2), r"{\k40}ab{\k40}{\b1}cd");
        assert!(merge_syllables(&mut split2, 0, 1));
        assert_eq!(rebuild_karaoke_line(&split2), r"{\k80}ab{\b1}cd");

        // 2) Merging `\kt` syllables keeps final absolute centisecond offset rather than summing.
        let mut kt = parse_karaoke_syllables(r"{\kt30}A{\kt80}B");
        assert!(merge_syllables(&mut kt, 0, 1));
        assert_eq!(kt.len(), 1);
        assert_eq!(kt[0].kind, Some(KaraokeKind::Kt));
        assert_eq!(kt[0].duration_cs, 80);
        assert_eq!(rebuild_karaoke_line(&kt), r"{\kt80}AB");
    }
}
