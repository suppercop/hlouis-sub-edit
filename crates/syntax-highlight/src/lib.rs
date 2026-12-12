//! Incremental ASS edit-box syntax tokenizer and Aegisub 3.5.1 grid tag-display formatter.
//!
//! Mirrors Aegisub:
//! - `libaegisub/ass/dialogue_parser.cpp` (`TokenizeDialogueBody` / `MarkDrawings`)
//! - `src/subs_edit_ctrl.cpp` (syntax highlighting token categories)
//! - `src/base_grid.cpp` (`Subtitle/Grid/Hide Overrides`: show / simplify / hide + truncation)
//!
//! Hot paths are zero-allocation when callers reuse the output `Vec<TokenSpan>` / `String`.

#![forbid(unsafe_code)]
#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]

/// Syntax token category matching Aegisub's edit-box highlighter.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TokenKind {
    /// Normal visible subtitle text.
    PlainText,
    /// `{` or `}` delimiter of an override block.
    OverrideBrace,
    /// Known ASS override tag name (e.g. `\pos`, `\fs`, `\1c`, `\an`).
    TagName,
    /// Parameter / value following a tag name (e.g. `(100,200)`, `48`, `&H00FFFFFF&`).
    TagValue,
    /// Karaoke timing tag (`\k`, `\K`, `\kf`, `\ko`, `\kt`).
    KaraokeTag,
    /// Special escape sequence in dialogue text (`\N`, `\n`, `\h`).
    Escape,
    /// Comment text inside `{...}` (text before any `\` tag or inside a pure comment block).
    Comment,
    /// Vector drawing commands/coordinates inside `\p1..` mode or vector `\clip`/`\iclip`.
    DrawingCommand,
    /// Syntax error (unclosed `{`, stray `}`, nested `{`, or unrecognized tag name).
    Error,
}

/// Byte-range token span produced by the tokenizer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TokenSpan {
    pub start: usize,
    pub end: usize,
    pub kind: TokenKind,
    /// Whether `\pN` (N > 0) drawing mode is active immediately *after* this token.
    /// Used by [`IncrementalTokenizer`] to re-lex only the edited region safely.
    pub drawing_after: bool,
}

/// Tokenizes a full ASS dialogue text string into `out` (clearing `out` first, reusing capacity).
pub fn tokenize_into(text: &str, out: &mut Vec<TokenSpan>) {
    out.clear();
    tokenize_slice_with_state(text, 0, false, out);
}

/// Convenience wrapper allocating a fresh `Vec<TokenSpan>`.
#[must_use]
pub fn tokenize(text: &str) -> Vec<TokenSpan> {
    let mut out = Vec::with_capacity(text.len() / 8 + 4);
    tokenize_into(text, &mut out);
    out
}

/// Stateful incremental tokenizer for the active edit-box line.
///
/// After a small edit (typing/deleting characters), [`Self::re_tokenize_edit`] re-lexes only the
/// enclosing override block / local text run and shifts trailing token byte offsets in place,
/// falling back to a full tail re-lex only if the edit toggled `\pN` drawing mode or broke a
/// `{...}` brace balance.
#[derive(Debug, Default, Clone)]
pub struct IncrementalTokenizer {
    tokens: Vec<TokenSpan>,
    scratch: Vec<TokenSpan>,
}

impl IncrementalTokenizer {
    /// Creates an empty incremental tokenizer.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns the current token slice.
    #[must_use]
    pub fn tokens(&self) -> &[TokenSpan] {
        &self.tokens
    }

    /// Full tokenization of `text` (resets state, reuses buffer).
    pub fn set_text(&mut self, text: &str) {
        tokenize_into(text, &mut self.tokens);
    }

    /// Incrementally updates tokens after `text[edit_start..old_end]` was replaced with
    /// `new_text[edit_start..new_end]`.
    pub fn re_tokenize_edit(
        &mut self,
        new_text: &str,
        edit_start: usize,
        old_end: usize,
        new_end: usize,
    ) {
        if self.tokens.is_empty()
            || edit_start > old_end
            || edit_start > new_end
            || new_end > new_text.len()
        {
            self.set_text(new_text);
            return;
        }

        let delta: isize = new_end.cast_signed() - old_end.cast_signed();

        // 1. Find the first token whose `end > edit_start` (binary search: O(log T)).
        let first_tok = self.tokens.partition_point(|t| t.end <= edit_start);

        // Fast path: edit stays inside a single `PlainText` token without introducing `{`, `}`,
        // `\`, creating an `\N`/`\n`/`\h` escape, or emptying the token.
        if let Some(&tok) = self.tokens.get(first_tok)
            && tok.kind == TokenKind::PlainText
            && tok.start <= edit_start
            && old_end <= tok.end
        {
            let new_tok_end = tok.end.wrapping_add(delta.cast_unsigned());
            let new_bytes = new_text.as_bytes();
            let inserted = &new_bytes[edit_start..new_end];
            let has_special = inserted
                .iter()
                .any(|&b| b == b'{' || b == b'}' || b == b'\\');
            let creates_escape = edit_start > tok.start
                && new_bytes[edit_start - 1] == b'\\'
                && edit_start < new_bytes.len()
                && matches!(new_bytes[edit_start], b'N' | b'n' | b'h');
            if !has_special
                && !creates_escape
                && new_tok_end > tok.start
                && new_tok_end <= new_bytes.len()
                && new_text.is_char_boundary(tok.start)
                && new_text.is_char_boundary(new_tok_end)
            {
                let old_last_end = self.tokens[self.tokens.len() - 1].end;
                if old_last_end.wrapping_add(delta.cast_unsigned()) == new_bytes.len() {
                    self.tokens[first_tok].end = new_tok_end;
                    if delta != 0 {
                        shift_token_spans(&mut self.tokens[first_tok + 1..], delta);
                    }
                    return;
                }
            }
        }

        self.re_tokenize_edit_slow(new_text, old_end, delta, first_tok);
    }

    #[cold]
    #[inline(never)]
    #[allow(clippy::too_many_lines)]
    fn re_tokenize_edit_slow(
        &mut self,
        new_text: &str,
        old_end: usize,
        delta: isize,
        mut first_tok: usize,
    ) {
        // Step back one token if the edit is adjacent to a PlainText/Escape (e.g. `\` + `N`),
        // but NEVER start re-lexing on a closing `}` without its matching `{`.
        if first_tok > 0 && self.tokens[first_tok - 1].kind != TokenKind::OverrideBrace {
            first_tok = first_tok.saturating_sub(1);
        }
        while first_tok > 0
            && first_tok < self.tokens.len()
            && is_inside_override_at(&self.tokens, first_tok)
        {
            first_tok = first_tok.saturating_sub(1);
        }
        if first_tok > 0
            && first_tok < self.tokens.len()
            && is_closing_override_brace(&self.tokens, first_tok)
        {
            while first_tok > 0 {
                first_tok -= 1;
                if self.tokens[first_tok].kind == TokenKind::OverrideBrace {
                    break;
                }
            }
        }

        let relex_start = self
            .tokens
            .get(first_tok)
            .map_or_else(|| self.tokens.last().map_or(0, |t| t.end), |t| t.start);
        let drawing_before = if first_tok > 0 {
            self.tokens[first_tok - 1].drawing_after
        } else {
            false
        };

        // 2. Find the first untouched token strictly after `old_end` at a safe top-level boundary
        // (PlainText / Escape / top-level DrawingCommand / opening `{`).
        let mut after_tok =
            first_tok + self.tokens[first_tok..].partition_point(|t| t.start <= old_end);
        while after_tok < self.tokens.len()
            && !is_safe_sync_start(new_text, &self.tokens, after_tok, delta)
        {
            after_tok += 1;
        }

        let relex_end_new = if after_tok < self.tokens.len() {
            self.tokens[after_tok]
                .start
                .saturating_add_signed(delta)
                .min(new_text.len())
        } else {
            new_text.len()
        };

        if relex_start > relex_end_new
            || !new_text.is_char_boundary(relex_start)
            || !new_text.is_char_boundary(relex_end_new)
        {
            self.set_text(new_text);
            return;
        }

        // 3. Re-lex only `new_text[relex_start..relex_end_new]`.
        self.scratch.clear();
        let end_drawing = tokenize_slice_with_state(
            &new_text[relex_start..relex_end_new],
            relex_start,
            drawing_before,
            &mut self.scratch,
        );

        // 4. Verify whether drawing state at sync point matches what `after_tok` expected.
        let expected_drawing = if after_tok > 0 {
            self.tokens[after_tok - 1].drawing_after
        } else {
            false
        };
        let unclosed_brace_tail = after_tok < self.tokens.len()
            && self
                .scratch
                .last()
                .is_some_and(|t| t.kind == TokenKind::Error);
        let mergeable_boundary = after_tok < self.tokens.len()
            && self.scratch.last().is_some_and(|last| {
                let next_kind = self.tokens[after_tok].kind;
                (matches!(last.kind, TokenKind::PlainText | TokenKind::DrawingCommand)
                    && last.kind == next_kind)
                    || new_text.as_bytes().get(last.end.saturating_sub(1)) == Some(&b'\\')
            });
        let sync_broken = (after_tok < self.tokens.len() && end_drawing != expected_drawing)
            || unclosed_brace_tail
            || mergeable_boundary;
        if sync_broken {
            // Re-lex the entire tail from `relex_start` to `new_text.len()`.
            self.scratch.clear();
            tokenize_slice_with_state(
                &new_text[relex_start..],
                relex_start,
                drawing_before,
                &mut self.scratch,
            );
            self.tokens.truncate(first_tok);
            self.tokens.extend_from_slice(&self.scratch);
            return;
        }

        // 5. Shift offsets of untouched trailing tokens and splice `scratch` in place.
        if delta != 0 {
            shift_token_spans(&mut self.tokens[after_tok..], delta);
        }
        if self.scratch.len() == after_tok - first_tok {
            self.tokens[first_tok..after_tok].copy_from_slice(&self.scratch);
        } else {
            self.tokens
                .splice(first_tok..after_tok, self.scratch.iter().copied());
        }
    }
}

#[inline]
fn shift_token_spans(tokens: &mut [TokenSpan], delta: isize) {
    let d = delta.cast_unsigned();
    if delta < 0 {
        let abs_d = delta.unsigned_abs();
        if tokens.first().is_some_and(|t| t.start < abs_d) {
            for tok in tokens {
                tok.start = tok.start.saturating_sub(abs_d);
                tok.end = tok.end.saturating_sub(abs_d);
            }
            return;
        }
    }
    for tok in tokens {
        tok.start = tok.start.wrapping_add(d);
        tok.end = tok.end.wrapping_add(d);
    }
}

#[inline]
const fn is_definite_inside_override(kind: TokenKind) -> Option<bool> {
    match kind {
        TokenKind::TagName | TokenKind::TagValue | TokenKind::KaraokeTag | TokenKind::Comment => {
            Some(true)
        }
        TokenKind::PlainText | TokenKind::Escape => Some(false),
        TokenKind::DrawingCommand | TokenKind::OverrideBrace | TokenKind::Error => None,
    }
}

#[inline]
fn is_closing_override_brace(tokens: &[TokenSpan], idx: usize) -> bool {
    if tokens[idx].kind != TokenKind::OverrideBrace {
        return false;
    }
    let mut j = idx;
    while j > 0 && tokens[j - 1].kind == TokenKind::OverrideBrace {
        j -= 1;
    }
    let offset = idx - j;
    if j == 0 {
        !offset.is_multiple_of(2)
    } else {
        inside_override_at_impl(tokens, j - 1, !offset.is_multiple_of(2))
    }
}

#[inline]
fn is_inside_override_at(tokens: &[TokenSpan], idx: usize) -> bool {
    inside_override_at_impl(tokens, idx, false)
}

fn inside_override_at_impl(tokens: &[TokenSpan], mut idx: usize, mut flip: bool) -> bool {
    loop {
        let kind = tokens[idx].kind;
        if let Some(inside) = is_definite_inside_override(kind) {
            return inside ^ flip;
        }
        if kind == TokenKind::DrawingCommand {
            // Vector `\clip`/`\iclip` payloads emit `DrawingCommand` immediately after `TagValue` (`(`).
            let inside = idx > 0 && tokens[idx - 1].kind == TokenKind::TagValue;
            return inside ^ flip;
        }
        if kind == TokenKind::OverrideBrace {
            return flip;
        }
        // `TokenKind::Error`: walk back past contiguous `Error` spans to distinguish an in-block
        // error (e.g. `\bogus` or nested `{` after an opening `{`) from a stray `}` outside `{}`.
        while idx > 0 && tokens[idx - 1].kind == TokenKind::Error {
            idx -= 1;
        }
        if idx == 0 {
            return flip;
        }
        let prev_kind = tokens[idx - 1].kind;
        if prev_kind == TokenKind::OverrideBrace {
            let mut j = idx - 1;
            while j > 0 && tokens[j - 1].kind == TokenKind::OverrideBrace {
                j -= 1;
            }
            let offset = (idx - 1) - j;
            flip ^= offset.is_multiple_of(2);
            if j == 0 {
                return flip;
            }
            idx = j - 1;
            continue;
        }
        if let Some(inside) = is_definite_inside_override(prev_kind) {
            return inside ^ flip;
        }
        let inside = prev_kind == TokenKind::DrawingCommand
            && idx >= 2
            && tokens[idx - 2].kind == TokenKind::TagValue;
        return inside ^ flip;
    }
}

#[inline]
fn is_safe_sync_start(new_text: &str, tokens: &[TokenSpan], idx: usize, delta: isize) -> bool {
    let tok = tokens[idx];
    let new_start = tok.start.saturating_add_signed(delta);
    if new_start >= new_text.len() {
        return false;
    }
    match tok.kind {
        TokenKind::OverrideBrace => new_text.as_bytes()[new_start] == b'{',
        TokenKind::PlainText | TokenKind::Escape => true,
        TokenKind::DrawingCommand => !(idx > 0 && tokens[idx - 1].kind == TokenKind::TagValue),
        _ => false,
    }
}

/// Safe SWAR (8-byte parallel) single-byte search.
#[inline]
fn find_byte(haystack: &[u8], needle: u8) -> Option<usize> {
    let splat = u64::from_ne_bytes([needle; 8]);
    let mut offset = 0usize;
    let (chunks, rem) = haystack.as_chunks::<8>();
    for chunk in chunks {
        let word = u64::from_ne_bytes(*chunk);
        let x = word ^ splat;
        let mask = x.wrapping_sub(0x0101_0101_0101_0101) & !x & 0x8080_8080_8080_8080;
        if mask != 0 {
            #[cfg(target_endian = "little")]
            let idx = (mask.trailing_zeros() >> 3) as usize;
            #[cfg(target_endian = "big")]
            let idx = (mask.leading_zeros() >> 3) as usize;
            return Some(offset + idx);
        }
        offset += 8;
    }
    for (j, &b) in rem.iter().enumerate() {
        if b == needle {
            return Some(offset + j);
        }
    }
    None
}

/// Safe SWAR search for the first occurrence of any of 2 bytes.
#[inline]
fn find_byte2(haystack: &[u8], a: u8, b: u8) -> Option<usize> {
    let sa = u64::from_ne_bytes([a; 8]);
    let sb = u64::from_ne_bytes([b; 8]);
    let mut offset = 0usize;
    let (chunks, rem) = haystack.as_chunks::<8>();
    for chunk in chunks {
        let word = u64::from_ne_bytes(*chunk);
        let xa = word ^ sa;
        let xb = word ^ sb;
        let ma = xa.wrapping_sub(0x0101_0101_0101_0101) & !xa & 0x8080_8080_8080_8080;
        let mb = xb.wrapping_sub(0x0101_0101_0101_0101) & !xb & 0x8080_8080_8080_8080;
        let mask = ma | mb;
        if mask != 0 {
            #[cfg(target_endian = "little")]
            let idx = (mask.trailing_zeros() >> 3) as usize;
            #[cfg(target_endian = "big")]
            let idx = (mask.leading_zeros() >> 3) as usize;
            return Some(offset + idx);
        }
        offset += 8;
    }
    for (j, &c) in rem.iter().enumerate() {
        if c == a || c == b {
            return Some(offset + j);
        }
    }
    None
}

/// Safe SWAR search for the first occurrence of any of 3 bytes (`{`, `}`, `\`).
#[inline]
fn find_byte3(haystack: &[u8], a: u8, b: u8, c: u8) -> Option<usize> {
    let sa = u64::from_ne_bytes([a; 8]);
    let sb = u64::from_ne_bytes([b; 8]);
    let sc = u64::from_ne_bytes([c; 8]);
    let mut offset = 0usize;
    let (chunks, rem) = haystack.as_chunks::<8>();
    for chunk in chunks {
        let word = u64::from_ne_bytes(*chunk);
        let xa = word ^ sa;
        let xb = word ^ sb;
        let xc = word ^ sc;
        let ma = xa.wrapping_sub(0x0101_0101_0101_0101) & !xa & 0x8080_8080_8080_8080;
        let mb = xb.wrapping_sub(0x0101_0101_0101_0101) & !xb & 0x8080_8080_8080_8080;
        let mc = xc.wrapping_sub(0x0101_0101_0101_0101) & !xc & 0x8080_8080_8080_8080;
        let mask = ma | mb | mc;
        if mask != 0 {
            #[cfg(target_endian = "little")]
            let idx = (mask.trailing_zeros() >> 3) as usize;
            #[cfg(target_endian = "big")]
            let idx = (mask.leading_zeros() >> 3) as usize;
            return Some(offset + idx);
        }
        offset += 8;
    }
    for (j, &ch) in rem.iter().enumerate() {
        if ch == a || ch == b || ch == c {
            return Some(offset + j);
        }
    }
    None
}

#[inline]
fn advance_transform_parens(body: &[u8], mut scan: usize) -> usize {
    let len = body.len();
    let mut depth = 1usize;
    while scan < len && depth > 0 {
        let Some(rel) = find_byte2(&body[scan..], b'(', b')') else {
            return len;
        };
        scan += rel;
        if body[scan] == b'(' {
            depth += 1;
        } else {
            depth -= 1;
        }
        scan += 1;
    }
    scan
}

#[inline]
fn advance_non_transform_parens(body: &[u8], mut scan: usize) -> (usize, bool) {
    let len = body.len();
    let mut depth = 1usize;
    while scan < len && depth > 0 {
        match body[scan] {
            b')' => {
                depth -= 1;
                scan += 1;
            }
            b'\\' | b'{' => return (scan, true),
            b'(' => {
                depth += 1;
                scan += 1;
            }
            _ => scan += 1,
        }
    }
    (scan, false)
}

/// Core single-pass zero-alloc ASS dialogue tokenizer. Returns final `in_drawing` state.
#[allow(clippy::too_many_lines)]
fn tokenize_slice_with_state(
    slice: &str,
    base_offset: usize,
    mut in_drawing: bool,
    out: &mut Vec<TokenSpan>,
) -> bool {
    let bytes = slice.as_bytes();
    let len = bytes.len();
    let mut pos = 0usize;

    while pos < len {
        let b = bytes[pos];

        if b == b'{' {
            // Find matching `}` (flagging nested `{` or unclosed `{` as Error).
            if let Some(rel_close) = find_byte(&bytes[pos + 1..], b'}') {
                let close_pos = pos + 1 + rel_close;
                out.push(TokenSpan {
                    start: base_offset + pos,
                    end: base_offset + pos + 1,
                    kind: TokenKind::OverrideBrace,
                    drawing_after: in_drawing,
                });
                tokenize_override_body(
                    &bytes[pos + 1..close_pos],
                    base_offset + pos + 1,
                    &mut in_drawing,
                    true,
                    0,
                    out,
                );
                out.push(TokenSpan {
                    start: base_offset + close_pos,
                    end: base_offset + close_pos + 1,
                    kind: TokenKind::OverrideBrace,
                    drawing_after: in_drawing,
                });
                pos = close_pos + 1;
            } else {
                // Unclosed `{` -> Error through end of slice.
                out.push(TokenSpan {
                    start: base_offset + pos,
                    end: base_offset + len,
                    kind: TokenKind::Error,
                    drawing_after: in_drawing,
                });
                break;
            }
            continue;
        }

        if b == b'}' {
            // Stray closing brace outside any override block.
            out.push(TokenSpan {
                start: base_offset + pos,
                end: base_offset + pos + 1,
                kind: TokenKind::Error,
                drawing_after: in_drawing,
            });
            pos += 1;
            continue;
        }

        if !in_drawing && b == b'\\' && pos + 1 < len {
            let next = bytes[pos + 1];
            if next == b'N' || next == b'n' || next == b'h' {
                out.push(TokenSpan {
                    start: base_offset + pos,
                    end: base_offset + pos + 2,
                    kind: TokenKind::Escape,
                    drawing_after: in_drawing,
                });
                pos += 2;
                continue;
            }
        }

        // Consume a maximal run of plain text (or drawing commands if `in_drawing`).
        let run_start = pos;
        pos += 1;
        if in_drawing {
            if let Some(rel) = find_byte2(&bytes[pos..], b'{', b'}') {
                pos += rel;
            } else {
                pos = len;
            }
        } else {
            while pos < len {
                let Some(rel) = find_byte3(&bytes[pos..], b'{', b'}', b'\\') else {
                    pos = len;
                    break;
                };
                pos += rel;
                let c = bytes[pos];
                if c == b'{' || c == b'}' {
                    break;
                }
                if pos + 1 < len {
                    let next = bytes[pos + 1];
                    if next == b'N' || next == b'n' || next == b'h' {
                        break;
                    }
                }
                pos += 1;
            }
        }
        out.push(TokenSpan {
            start: base_offset + run_start,
            end: base_offset + pos,
            kind: if in_drawing {
                TokenKind::DrawingCommand
            } else {
                TokenKind::PlainText
            },
            drawing_after: in_drawing,
        });
    }

    in_drawing
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TagSpecial {
    None,
    DrawingP,
    Reset,
    Clip,
    Transform,
}

const MAX_TRANSFORM_DEPTH: usize = 32;

#[allow(clippy::too_many_lines)]
fn tokenize_override_body(
    body: &[u8],
    base: usize,
    in_drawing: &mut bool,
    allow_drawing_toggle: bool,
    depth: usize,
    out: &mut Vec<TokenSpan>,
) {
    if depth >= MAX_TRANSFORM_DEPTH {
        if !body.is_empty() {
            out.push(TokenSpan {
                start: base,
                end: base + body.len(),
                kind: TokenKind::TagValue,
                drawing_after: *in_drawing,
            });
        }
        return;
    }
    let len = body.len();
    let mut pos = 0usize;

    while pos < len {
        if body[pos] != b'\\' {
            if body[pos] == b'{' {
                out.push(TokenSpan {
                    start: base + pos,
                    end: base + pos + 1,
                    kind: TokenKind::Error,
                    drawing_after: *in_drawing,
                });
                pos += 1;
            } else {
                // Comment text before next `\` or `{`.
                let start = pos;
                if let Some(rel) = find_byte2(&body[pos..], b'\\', b'{') {
                    pos += rel;
                } else {
                    pos = len;
                }
                out.push(TokenSpan {
                    start: base + start,
                    end: base + pos,
                    kind: TokenKind::Comment,
                    drawing_after: *in_drawing,
                });
            }
            continue;
        }

        // Starts with `\`: find end of this tag (next `\` or `{`, respecting balanced `(...)`
        // for `\t(...)` transforms only — non-`\t` tags with unclosed `(` still stop at `\` or `{`).
        let tag_start = pos;
        let mut scan = pos + 1;
        while scan < len {
            let Some(rel) = find_byte3(&body[scan..], b'\\', b'{', b'(') else {
                scan = len;
                break;
            };
            scan += rel;
            if body[scan] != b'(' {
                break;
            }
            let is_transform = body.get(tag_start + 1) == Some(&b't')
                && body[tag_start + 2..scan]
                    .iter()
                    .all(u8::is_ascii_whitespace);
            if is_transform {
                scan = advance_transform_parens(body, scan + 1);
                if scan < len && matches!(body[scan], b'\\' | b'{') {
                    break;
                }
            } else {
                let (next_scan, hit_break) = advance_non_transform_parens(body, scan + 1);
                scan = next_scan;
                if hit_break || (scan < len && matches!(body[scan], b'\\' | b'{')) {
                    break;
                }
            }
        }
        let tag_end = scan;
        let raw_tag = &body[tag_start + 1..tag_end];

        if let Some((name_len, kind, special)) = match_ass_tag(raw_tag) {
            let name_end = tag_start + 1 + name_len;
            if special == TagSpecial::DrawingP && allow_drawing_toggle {
                // Parse drawing level digits (skipping optional leading whitespace and `+` per libass).
                let mut val = 0u32;
                let mut k = name_end;
                while k < tag_end && body[k].is_ascii_whitespace() {
                    k += 1;
                }
                if k < tag_end && body[k] == b'+' {
                    k += 1;
                }
                for &d in &body[k..tag_end] {
                    if d.is_ascii_digit() {
                        val = val.saturating_mul(10).saturating_add(u32::from(d - b'0'));
                    } else {
                        break;
                    }
                }
                *in_drawing = val > 0;
            } else if special == TagSpecial::Reset && allow_drawing_toggle {
                *in_drawing = false;
            }

            out.push(TokenSpan {
                start: base + tag_start,
                end: base + name_end,
                kind,
                drawing_after: *in_drawing,
            });

            if name_end < tag_end {
                let arg_slice = &body[name_end..tag_end];
                if special == TagSpecial::Transform
                    && arg_slice.starts_with(b"(")
                    && arg_slice.ends_with(b")")
                {
                    // Recursively tokenize tags inside `\t([t1,t2,[accel,]]\tag1\tag2...)`.
                    let inner = &arg_slice[1..arg_slice.len() - 1];
                    let inner_base = base + name_end + 1;
                    if let Some(first_bs) = find_byte(inner, b'\\') {
                        // Emit `(` + timing/accel prefix up to first `\` as TagValue.
                        out.push(TokenSpan {
                            start: base + name_end,
                            end: inner_base + first_bs,
                            kind: TokenKind::TagValue,
                            drawing_after: *in_drawing,
                        });
                        // `\p` inside `\t(...)` does not toggle top-level drawing mode.
                        let mut local_drawing = *in_drawing;
                        tokenize_override_body(
                            &inner[first_bs..],
                            inner_base + first_bs,
                            &mut local_drawing,
                            false,
                            depth + 1,
                            out,
                        );
                        // Closing `)` as TagValue.
                        out.push(TokenSpan {
                            start: base + tag_end - 1,
                            end: base + tag_end,
                            kind: TokenKind::TagValue,
                            drawing_after: *in_drawing,
                        });
                    } else {
                        out.push(TokenSpan {
                            start: base + name_end,
                            end: base + tag_end,
                            kind: TokenKind::TagValue,
                            drawing_after: *in_drawing,
                        });
                    }
                } else if special == TagSpecial::Clip
                    && arg_slice.starts_with(b"(")
                    && arg_slice.ends_with(b")")
                    && is_vector_clip_arg(arg_slice)
                {
                    // Emit `(` (plus optional `scale,`) as TagValue, drawing payload as DrawingCommand, `)` as TagValue.
                    let inner = &arg_slice[1..arg_slice.len() - 1];
                    let draw_rel = find_byte(inner, b',').map_or(0, |c| c + 1);
                    out.push(TokenSpan {
                        start: base + name_end,
                        end: base + name_end + 1 + draw_rel,
                        kind: TokenKind::TagValue,
                        drawing_after: *in_drawing,
                    });
                    if 1 + draw_rel < arg_slice.len() - 1 {
                        out.push(TokenSpan {
                            start: base + name_end + 1 + draw_rel,
                            end: base + tag_end - 1,
                            kind: TokenKind::DrawingCommand,
                            drawing_after: *in_drawing,
                        });
                    }
                    out.push(TokenSpan {
                        start: base + tag_end - 1,
                        end: base + tag_end,
                        kind: TokenKind::TagValue,
                        drawing_after: *in_drawing,
                    });
                } else {
                    out.push(TokenSpan {
                        start: base + name_end,
                        end: base + tag_end,
                        kind: TokenKind::TagValue,
                        drawing_after: *in_drawing,
                    });
                }
            }
        } else {
            out.push(TokenSpan {
                start: base + tag_start,
                end: base + tag_end,
                kind: TokenKind::Error,
                drawing_after: *in_drawing,
            });
        }

        pos = tag_end;
    }
}

#[inline]
const fn boundary_ok(raw: &[u8], tag_len: usize) -> bool {
    tag_len == raw.len() || !raw[tag_len].is_ascii_alphabetic()
}

/// Matches a known ASS tag prefix (longest match first, matching libass / Aegisub) using O(1)
/// first-byte dispatch.
/// Returns `(name_len_without_backslash, TokenKind, TagSpecial)`.
#[inline]
#[allow(clippy::too_many_lines)]
fn match_ass_tag(raw: &[u8]) -> Option<(usize, TokenKind, TagSpecial)> {
    let &first = raw.first()?;
    match first {
        b'a' => {
            if raw.starts_with(b"alpha") && boundary_ok(raw, 5) {
                Some((5, TokenKind::TagName, TagSpecial::None))
            } else if raw.starts_with(b"an") && boundary_ok(raw, 2) {
                Some((2, TokenKind::TagName, TagSpecial::None))
            } else if boundary_ok(raw, 1) {
                Some((1, TokenKind::TagName, TagSpecial::None))
            } else {
                None
            }
        }
        b'b' => {
            if (raw.starts_with(b"blur") || raw.starts_with(b"bord")) && boundary_ok(raw, 4) {
                Some((4, TokenKind::TagName, TagSpecial::None))
            } else if raw.starts_with(b"be") && boundary_ok(raw, 2) {
                Some((2, TokenKind::TagName, TagSpecial::None))
            } else if boundary_ok(raw, 1) {
                Some((1, TokenKind::TagName, TagSpecial::None))
            } else {
                None
            }
        }
        b'c' => {
            if raw.starts_with(b"clip") && boundary_ok(raw, 4) {
                Some((4, TokenKind::TagName, TagSpecial::Clip))
            } else if boundary_ok(raw, 1) {
                Some((1, TokenKind::TagName, TagSpecial::None))
            } else {
                None
            }
        }
        b'f' => match raw.get(1).copied()? {
            b'a' => {
                if raw.starts_with(b"fade") && boundary_ok(raw, 4) {
                    Some((4, TokenKind::TagName, TagSpecial::None))
                } else if (raw.starts_with(b"fad")
                    || raw.starts_with(b"fax")
                    || raw.starts_with(b"fay"))
                    && boundary_ok(raw, 3)
                {
                    Some((3, TokenKind::TagName, TagSpecial::None))
                } else {
                    None
                }
            }
            b's' => {
                if (raw.starts_with(b"fscx") || raw.starts_with(b"fscy")) && boundary_ok(raw, 4) {
                    Some((4, TokenKind::TagName, TagSpecial::None))
                } else if (raw.starts_with(b"fsp") || raw.starts_with(b"fsc"))
                    && boundary_ok(raw, 3)
                {
                    Some((3, TokenKind::TagName, TagSpecial::None))
                } else if boundary_ok(raw, 2) {
                    Some((2, TokenKind::TagName, TagSpecial::None))
                } else {
                    None
                }
            }
            b'r' => {
                if (raw.starts_with(b"frx") || raw.starts_with(b"fry") || raw.starts_with(b"frz"))
                    && boundary_ok(raw, 3)
                {
                    Some((3, TokenKind::TagName, TagSpecial::None))
                } else if boundary_ok(raw, 2) {
                    Some((2, TokenKind::TagName, TagSpecial::None))
                } else {
                    None
                }
            }
            b'e' => boundary_ok(raw, 2).then_some((2, TokenKind::TagName, TagSpecial::None)),
            b'n' => Some((2, TokenKind::TagName, TagSpecial::None)), // `\fn` takes arbitrary text
            _ => None,
        },
        b'i' => {
            if raw.starts_with(b"iclip") && boundary_ok(raw, 5) {
                Some((5, TokenKind::TagName, TagSpecial::Clip))
            } else if boundary_ok(raw, 1) {
                Some((1, TokenKind::TagName, TagSpecial::None))
            } else {
                None
            }
        }
        b'k' => {
            if (raw.starts_with(b"kf") || raw.starts_with(b"ko") || raw.starts_with(b"kt"))
                && boundary_ok(raw, 2)
            {
                Some((2, TokenKind::KaraokeTag, TagSpecial::None))
            } else if boundary_ok(raw, 1) {
                Some((1, TokenKind::KaraokeTag, TagSpecial::None))
            } else {
                None
            }
        }
        b'K' => boundary_ok(raw, 1).then_some((1, TokenKind::KaraokeTag, TagSpecial::None)),
        b'm' => (raw.starts_with(b"move") && boundary_ok(raw, 4)).then_some((
            4,
            TokenKind::TagName,
            TagSpecial::None,
        )),
        b'o' => (raw.starts_with(b"org") && boundary_ok(raw, 3)).then_some((
            3,
            TokenKind::TagName,
            TagSpecial::None,
        )),
        b'p' => {
            if (raw.starts_with(b"pos") || raw.starts_with(b"pbo")) && boundary_ok(raw, 3) {
                Some((3, TokenKind::TagName, TagSpecial::None))
            } else if boundary_ok(raw, 1) {
                Some((1, TokenKind::TagName, TagSpecial::DrawingP))
            } else {
                None
            }
        }
        b't' => boundary_ok(raw, 1).then_some((1, TokenKind::TagName, TagSpecial::Transform)),
        b'q' | b'u' => boundary_ok(raw, 1).then_some((1, TokenKind::TagName, TagSpecial::None)),
        b'r' => {
            // VSFilterMod `\rnd` / `\rndx` / `\rndy` / `\rndz` takes numeric args;
            // otherwise `\r` resets style (arbitrary style name).
            let (name_len, special) = if raw.len() >= 3
                && (raw[1] | 0x20) == b'n'
                && (raw[2] | 0x20) == b'd'
                && (raw.len() == 3
                    || matches!(
                        raw[3],
                        b'x' | b'y' | b'z' | b'X' | b'Y' | b'Z' | b'0'..=b'9' | b'-' | b'+'
                    )) {
                if raw.len() >= 4 && matches!(raw[3], b'x' | b'y' | b'z' | b'X' | b'Y' | b'Z') {
                    (4, TagSpecial::None)
                } else {
                    (3, TagSpecial::None)
                }
            } else {
                (1, TagSpecial::Reset)
            };
            Some((name_len, TokenKind::TagName, special))
        }
        b's' => {
            if raw.starts_with(b"shad") && boundary_ok(raw, 4) {
                Some((4, TokenKind::TagName, TagSpecial::None))
            } else if boundary_ok(raw, 1) {
                Some((1, TokenKind::TagName, TagSpecial::None))
            } else {
                None
            }
        }
        b'x' => ((raw.starts_with(b"xbord") || raw.starts_with(b"xshad")) && boundary_ok(raw, 5))
            .then_some((5, TokenKind::TagName, TagSpecial::None)),
        b'y' => ((raw.starts_with(b"ybord") || raw.starts_with(b"yshad")) && boundary_ok(raw, 5))
            .then_some((5, TokenKind::TagName, TagSpecial::None)),
        b'1'..=b'4' => {
            let second = raw.get(1).copied()?;
            ((second == b'a' || second == b'c') && boundary_ok(raw, 2)).then_some((
                2,
                TokenKind::TagName,
                TagSpecial::None,
            ))
        }
        _ => None,
    }
}

#[inline]
fn is_vector_clip_arg(arg: &[u8]) -> bool {
    // Vector clip contains drawing command letters (`m`, `n`, `l`, `b`, `s`) inside `(...)`.
    arg.iter().any(|&c| {
        matches!(
            c,
            b'm' | b'M' | b'n' | b'N' | b'l' | b'L' | b'b' | b'B' | b's' | b'S'
        )
    })
}

/// Grid override-tag display mode (mirrors Aegisub `Subtitle/Grid/Hide Overrides`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TagDisplayMode {
    /// Show raw ASS override blocks verbatim (`0` in Aegisub).
    Show,
    /// Replace each `{...}` override block with `simplify_marker` (`1` in Aegisub).
    Simplify,
    /// Hide `{...}` override blocks completely (`2` in Aegisub).
    Hide,
}

/// Configuration for formatting a dialogue line for the subtitle grid.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GridDisplayConfig {
    pub mode: TagDisplayMode,
    /// Replacement character used in [`TagDisplayMode::Simplify`] (Aegisub default: `'★'` / `'◊'`).
    pub simplify_marker: char,
    /// Maximum visible characters before appending `ellipsis` (`None` = no truncation).
    pub max_chars: Option<usize>,
    /// Ellipsis suffix appended when truncated (default `"..."`).
    pub ellipsis: &'static str,
}

impl Default for GridDisplayConfig {
    fn default() -> Self {
        Self {
            mode: TagDisplayMode::Simplify,
            simplify_marker: '★',
            max_chars: Some(256),
            ellipsis: "...",
        }
    }
}

#[inline]
fn leading_extradata_prefix_len(text: &str) -> usize {
    let Some(after_open) = text.strip_prefix("{=") else {
        return 0;
    };
    let Some(close_idx) = after_open.find('}') else {
        return 0;
    };
    let inner = &after_open[..close_idx];
    let mut any_id = false;
    for part in inner.split('=') {
        if part.is_empty() {
            continue;
        }
        if part.parse::<u32>().is_err() {
            return 0;
        }
        any_id = true;
    }
    if any_id { 2 + close_idx + 1 } else { 0 }
}

/// Formats `raw` ASS event text into `out` according to `cfg` (reusing `out`'s allocation).
pub fn format_grid_text_into(raw: &str, cfg: &GridDisplayConfig, out: &mut String) {
    out.clear();
    let max_chars = cfg.max_chars.unwrap_or(usize::MAX);
    if max_chars == 0 {
        return;
    }
    let body = if raw.as_bytes().starts_with(b"{=") {
        &raw[leading_extradata_prefix_len(raw)..]
    } else {
        raw
    };

    match cfg.mode {
        TagDisplayMode::Show => {
            if body.len() <= max_chars {
                out.push_str(body);
            } else {
                append_truncated(body, max_chars, cfg.ellipsis, out);
            }
        }
        TagDisplayMode::Simplify | TagDisplayMode::Hide => {
            let bytes = body.as_bytes();
            let len = bytes.len();
            let simplify = cfg.mode == TagDisplayMode::Simplify;

            // Fast path: output char count can never exceed `body.len()` (every char >= 1 byte,
            // and every `{...}` block is >= 2 bytes -> 0 or 1 char). Skip all truncation / ASCII
            // checks completely when `len <= max_chars`.
            if len <= max_chars {
                let Some(first_open) = find_byte(bytes, b'{') else {
                    out.push_str(body);
                    return;
                };
                let mut marker_buf = [0u8; 4];
                let marker_str: &str = if simplify {
                    cfg.simplify_marker.encode_utf8(&mut marker_buf)
                } else {
                    ""
                };
                if first_open > 0 {
                    out.push_str(&body[..first_open]);
                }
                let mut pos = if let Some(rel_close) = find_byte(&bytes[first_open + 1..], b'}') {
                    if simplify {
                        out.push_str(marker_str);
                    }
                    first_open + rel_close + 2
                } else {
                    out.push_str(&body[first_open..]);
                    return;
                };
                while pos < len {
                    let Some(rel_open) = find_byte(&bytes[pos..], b'{') else {
                        out.push_str(&body[pos..]);
                        break;
                    };
                    let open_idx = pos + rel_open;
                    if open_idx > pos {
                        out.push_str(&body[pos..open_idx]);
                    }
                    if let Some(rel_close) = find_byte(&bytes[open_idx + 1..], b'}') {
                        if simplify {
                            out.push_str(marker_str);
                        }
                        pos = open_idx + rel_close + 2;
                    } else {
                        // Unclosed `{`: emit rest verbatim.
                        out.push_str(&body[open_idx..]);
                        break;
                    }
                }
                return;
            }

            let mut marker_buf = [0u8; 4];
            let marker_str: &str = if simplify {
                cfg.simplify_marker.encode_utf8(&mut marker_buf)
            } else {
                ""
            };
            format_grid_text_truncated(body, simplify, marker_str, max_chars, cfg.ellipsis, out);
        }
    }
}

#[inline]
fn format_grid_text_truncated(
    raw: &str,
    simplify: bool,
    marker_str: &str,
    max_chars: usize,
    ellipsis: &str,
    out: &mut String,
) {
    let bytes = raw.as_bytes();
    let len = bytes.len();
    let mut pos = 0usize;
    let mut emitted_chars = 0usize;
    let mut truncated = false;

    while pos < len {
        if bytes[pos] == b'{'
            && let Some(rel_close) = find_byte(&bytes[pos + 1..], b'}')
        {
            if simplify {
                if emitted_chars >= max_chars {
                    truncated = true;
                    break;
                }
                out.push_str(marker_str);
                emitted_chars += 1;
            }
            pos += rel_close + 2;
            continue;
        }

        // Find next `{` (or end of string) and copy plain segment with char-limit check.
        let seg_start = pos;
        let next_brace = find_byte(&bytes[pos + 1..], b'{').map_or(len, |r| pos + 1 + r);
        let seg = &raw[seg_start..next_brace];
        let rem = max_chars - emitted_chars;

        if rem == 0 {
            truncated = true;
            break;
        }

        // Single-slice copy for ASCII segments (both fitting and truncated).
        if seg.is_ascii() {
            if seg.len() <= rem {
                out.push_str(seg);
                emitted_chars += seg.len();
                pos = next_brace;
                continue;
            }
            out.push_str(&seg[..rem]);
            truncated = true;
            break;
        }

        // Multi-byte UTF-8 segment: copy prefix in a single slice without char-by-char push.
        let mut count = 0usize;
        let mut cut = None;
        for (byte_idx, _) in seg.char_indices() {
            if count == rem {
                cut = Some(byte_idx);
                break;
            }
            count += 1;
        }
        if let Some(byte_idx) = cut {
            out.push_str(&seg[..byte_idx]);
            truncated = true;
            break;
        }
        out.push_str(seg);
        emitted_chars += count;
        pos = next_brace;
    }

    if truncated {
        out.push_str(ellipsis);
    }
}

fn append_truncated(src: &str, max_chars: usize, ellipsis: &str, out: &mut String) {
    if src.is_ascii() {
        if src.len() <= max_chars {
            out.push_str(src);
        } else {
            out.push_str(&src[..max_chars]);
            out.push_str(ellipsis);
        }
        return;
    }
    for (count, (byte_idx, _)) in src.char_indices().enumerate() {
        if count == max_chars {
            out.push_str(&src[..byte_idx]);
            out.push_str(ellipsis);
            return;
        }
    }
    out.push_str(src);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokenizes_tags_karaoke_escapes_comments_drawings_and_errors() {
        let line = r"{comment\an8\kf45\pos(10,20)\clip(m 0 0 l 10 10)\bogus}Hi\N{\p1}m 0 0 l 5 5{\p0}ok{unclosed";
        let toks = tokenize(line);

        assert!(
            toks.iter()
                .any(|t| t.kind == TokenKind::Comment && &line[t.start..t.end] == "comment")
        );
        assert!(
            toks.iter()
                .any(|t| t.kind == TokenKind::TagName && &line[t.start..t.end] == r"\an")
        );
        assert!(
            toks.iter()
                .any(|t| t.kind == TokenKind::KaraokeTag && &line[t.start..t.end] == r"\kf")
        );
        assert!(
            toks.iter()
                .any(|t| t.kind == TokenKind::Escape && &line[t.start..t.end] == r"\N")
        );
        assert!(
            toks.iter()
                .any(|t| t.kind == TokenKind::DrawingCommand
                    && &line[t.start..t.end] == "m 0 0 l 5 5")
        );
        assert!(toks.iter().any(
            |t| t.kind == TokenKind::DrawingCommand && &line[t.start..t.end] == "m 0 0 l 10 10"
        ));
        assert!(
            toks.iter()
                .any(|t| t.kind == TokenKind::Error && &line[t.start..t.end] == r"\bogus")
        );
        assert!(
            toks.iter()
                .any(|t| t.kind == TokenKind::Error && &line[t.start..t.end] == "{unclosed")
        );
    }

    #[test]
    fn incremental_retokenize_matches_full_tokenize_after_edits() {
        let base = r"{\an8\pos(100,200)\fs48}Hello\N{\c&H00FF00&}World!{\p1}m 0 0{\p0}Done";
        let mut inc = IncrementalTokenizer::new();
        inc.set_text(base);

        // 1-char edit inside plain text ("Hello" -> "HellXo")
        let edit_pos = base.find("Hello").expect("find") + 4;
        let mut edited = base.to_owned();
        edited.insert(edit_pos, 'X');
        inc.re_tokenize_edit(&edited, edit_pos, edit_pos, edit_pos + 1);
        assert_eq!(inc.tokens(), tokenize(&edited).as_slice());

        // Edit toggling \p1 -> \p0 (must re-lex tail accurately!)
        let p1_pos = edited.find(r"\p1").expect("p1") + 2;
        let mut edited2 = edited.clone();
        edited2.replace_range(p1_pos..=p1_pos, "0");
        inc.re_tokenize_edit(&edited2, p1_pos, p1_pos + 1, p1_pos + 1);
        assert_eq!(inc.tokens(), tokenize(&edited2).as_slice());
    }

    #[test]
    fn tokenizes_tags_recursively_inside_t_transform() {
        let line = r"{\t(0,500,\fs60\1c&H00FF00&\clip(m 0 0 l 20 20))}Hi";
        let toks = tokenize(line);
        assert!(
            toks.iter()
                .any(|t| t.kind == TokenKind::TagName && &line[t.start..t.end] == r"\t")
        );
        assert!(
            toks.iter()
                .any(|t| t.kind == TokenKind::TagName && &line[t.start..t.end] == r"\fs")
        );
        assert!(
            toks.iter()
                .any(|t| t.kind == TokenKind::TagValue && &line[t.start..t.end] == "60")
        );
        assert!(
            toks.iter()
                .any(|t| t.kind == TokenKind::TagName && &line[t.start..t.end] == r"\1c")
        );
        assert!(toks.iter().any(
            |t| t.kind == TokenKind::DrawingCommand && &line[t.start..t.end] == "m 0 0 l 20 20"
        ));
    }

    #[test]
    fn grid_display_modes_and_truncation() {
        let raw = r"{\an8\pos(10,20)}Hello {\i1}world{\i0}!";
        let mut out = String::new();

        format_grid_text_into(
            raw,
            &GridDisplayConfig {
                mode: TagDisplayMode::Show,
                max_chars: None,
                ..GridDisplayConfig::default()
            },
            &mut out,
        );
        assert_eq!(out, raw);

        format_grid_text_into(
            raw,
            &GridDisplayConfig {
                mode: TagDisplayMode::Simplify,
                simplify_marker: '★',
                max_chars: None,
                ellipsis: "...",
            },
            &mut out,
        );
        assert_eq!(out, "★Hello ★world★!");

        format_grid_text_into(
            raw,
            &GridDisplayConfig {
                mode: TagDisplayMode::Hide,
                max_chars: Some(8),
                ..GridDisplayConfig::default()
            },
            &mut out,
        );
        assert_eq!(out, "Hello wo...");
    }

    #[test]
    fn incremental_re_tokenize_handles_trailing_brace_and_brace_or_escape_edits() {
        let mut inc = IncrementalTokenizer::new();
        // Append after trailing `}` must not panic.
        inc.set_text(r"{\b1}");
        inc.re_tokenize_edit(r"{\b1}a", 5, 5, 6);
        assert_eq!(inc.tokens(), tokenize(r"{\b1}a").as_slice());

        // Inserting `{` before an existing `{...}` block must match full tokenize().
        inc.set_text(r"Hello {\b1}World");
        inc.re_tokenize_edit(r"He{llo {\b1}World", 2, 2, 3);
        assert_eq!(inc.tokens(), tokenize(r"He{llo {\b1}World").as_slice());

        // Deleting `}` between two blocks must match full tokenize().
        inc.set_text(r"{\b1}Hello{\i1}World");
        inc.re_tokenize_edit(r"{\b1Hello{\i1}World", 4, 5, 4);
        assert_eq!(inc.tokens(), tokenize(r"{\b1Hello{\i1}World").as_slice());

        // Deleting `\` in `Hello\NWorld` must merge adjacent PlainText spans.
        inc.set_text(r"Hello\NWorld");
        inc.re_tokenize_edit("HelloNWorld", 5, 6, 5);
        assert_eq!(inc.tokens(), tokenize("HelloNWorld").as_slice());

        // Inserting `{` or replacing `}` at/around closing `}` must step back to opening `{`.
        inc.set_text("{}");
        inc.re_tokenize_edit("{{}", 1, 1, 2);
        assert_eq!(inc.tokens(), tokenize("{{}").as_slice());

        inc.set_text("{}");
        inc.re_tokenize_edit("{{", 1, 2, 2);
        assert_eq!(inc.tokens(), tokenize("{{").as_slice());

        inc.set_text("x{}{}y");
        inc.re_tokenize_edit("x{}{{}y", 4, 4, 5);
        assert_eq!(inc.tokens(), tokenize("x{}{{}y").as_slice());

        inc.set_text(r"{\b1}");
        inc.re_tokenize_edit(r"{\b1{", 4, 5, 5);
        assert_eq!(inc.tokens(), tokenize(r"{\b1{").as_slice());
    }

    #[test]
    fn regression_p_tag_whitespace_t_isolation_and_fsc_tag() {
        // Leading whitespace before `\p 1` enables drawing mode per libass.
        let line = r"{\p 1}m 0 0{\p0}Hi";
        let toks = tokenize(line);
        assert!(
            toks.iter()
                .any(|t| t.kind == TokenKind::DrawingCommand && &line[t.start..t.end] == "m 0 0")
        );

        // `\p1` inside `\t(...)` must not turn following dialogue text into DrawingCommand.
        let t_line = r"{\t(0,500,\p1)}Hello";
        let t_toks = tokenize(t_line);
        assert!(
            t_toks.iter().any(
                |t| t.kind == TokenKind::PlainText && &t_line[t.start..t_line.len()] == "Hello"
            )
        );

        // Bare `\fsc` reset tag is recognized as TagName (libass parity).
        let fsc_line = r"{\fscx120\fsc}Hi";
        let fsc_toks = tokenize(fsc_line);
        assert!(
            fsc_toks
                .iter()
                .any(|t| t.kind == TokenKind::TagName && &fsc_line[t.start..t.end] == r"\fsc")
        );
    }

    #[test]
    fn h10_rnd_disambiguation_and_unclosed_paren_still_highlights_following_tags() {
        let rnd_line = r"{\rnd10\b1}Hi";
        let rnd_toks = tokenize(rnd_line);
        let tag_slices: Vec<&str> = rnd_toks
            .iter()
            .filter(|t| t.kind == TokenKind::TagName)
            .map(|t| &rnd_line[t.start..t.end])
            .collect();
        assert_eq!(tag_slices, vec![r"\rnd", r"\b"]);

        let unclosed = r"{\pos(10,20\p1}m 0 0";
        let toks = tokenize(unclosed);
        assert!(
            toks.iter()
                .any(|t| t.kind == TokenKind::TagName && &unclosed[t.start..t.end] == r"\p")
        );
        assert!(
            toks.iter().any(
                |t| t.kind == TokenKind::DrawingCommand && &unclosed[t.start..t.end] == "m 0 0"
            )
        );
    }

    #[test]
    fn deeply_nested_transform_caps_recursion_depth_without_overflow_in_linear_time() {
        let mut line = String::with_capacity(40_005);
        line.push('{');
        for _ in 0..10_000 {
            line.push_str(r"\t(");
        }
        line.push_str(r"\fs48");
        for _ in 0..10_000 {
            line.push(')');
        }
        line.push('}');

        let _ = tokenize(&line);
        let min_ms = (0..3)
            .map(|_| {
                let t0 = std::time::Instant::now();
                let out = tokenize(&line);
                let dt = t0.elapsed().as_millis();
                assert_ne!(out.len(), 0);
                dt
            })
            .min()
            .unwrap_or_default();
        let budget_ms = if cfg!(debug_assertions) { 250 } else { 5 };
        assert!(
            min_ms < budget_ms,
            "10k nested \\t( min-of-3 took {min_ms}ms (budget < {budget_ms}ms)"
        );
        let toks = tokenize(&line);
        assert_eq!(toks.first().map(|t| t.start), Some(0));
        assert_eq!(toks.last().map(|t| t.end), Some(line.len()));
        assert!(toks.windows(2).all(|w| w[0].end == w[1].start));
    }

    #[test]
    fn incremental_retokenize_handles_stray_closing_brace_and_in_block_errors() {
        let cases = [
            ("}{}", "}{a}", 2usize, 2usize, 3usize),
            ("{?}{}", "{?}{a}", 4, 4, 5),
            (r"{\?}{}", r"{\?}{a}", 5, 5, 6),
            (r"{\?}}{}", r"{\?}}{a}", 6, 6, 7),
            ("}}{}", "}}{a}", 3, 3, 4),
            ("{}{}", "{?}{}", 1, 1, 2),
            ("}{?", "}{?a", 3, 3, 4),
            ("}{", "}{a", 2, 2, 3),
            ("{{}", "{{a}", 2, 2, 3),
        ];
        for (before, after, edit_start, old_end, new_end) in cases {
            let mut inc = IncrementalTokenizer::new();
            inc.set_text(before);
            inc.re_tokenize_edit(after, edit_start, old_end, new_end);
            assert_eq!(
                inc.tokens(),
                tokenize(after).as_slice(),
                "mismatch for {before:?} -> {after:?}"
            );
        }
    }

    #[test]
    fn opus_59_format_grid_text_strips_extradata_prefix_in_all_modes() {
        let mut out = String::new();
        for mode in [
            TagDisplayMode::Show,
            TagDisplayMode::Simplify,
            TagDisplayMode::Hide,
        ] {
            let cfg = GridDisplayConfig {
                mode,
                ..GridDisplayConfig::default()
            };
            format_grid_text_into("{=42}Hello", &cfg, &mut out);
            assert_eq!(out, "Hello", "mode={mode:?}");
        }

        let show = GridDisplayConfig {
            mode: TagDisplayMode::Show,
            max_chars: Some(12),
            ..GridDisplayConfig::default()
        };
        format_grid_text_into(r"{=1=23}{\b1}Hello world", &show, &mut out);
        assert_eq!(out, r"{\b1}Hello w...");

        let simp = GridDisplayConfig {
            mode: TagDisplayMode::Simplify,
            max_chars: Some(6),
            ..GridDisplayConfig::default()
        };
        format_grid_text_into(r"{=1=23}{\b1}Hello world", &simp, &mut out);
        assert_eq!(out, "★Hello...");
    }
}
